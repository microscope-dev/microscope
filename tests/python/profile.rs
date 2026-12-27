use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use microscope::profiler::{
    Granularity, Look, Profile, Query, RecordError, RecordOptions, Source, StackEnding, Walk,
    record,
};

use crate::support::profile::Snapshotting;
use crate::support::python;

const PROFILED: [&str; 5] = ["3.12", "3.14", "3.14t", "3.15", "standalone-3.14"];

use crate::support::released::READY_DEADLINE;

const EVERY: Duration = Duration::from_millis(20);

fn lines() -> BTreeMap<String, u32> {
    let source = std::fs::read_to_string(python::fixture("profiled.py")).expect("read the fixture");
    source
        .lines()
        .zip(1..)
        .filter_map(|(text, number)| {
            let (_, mark) = text.split_once("# LINE ")?;
            Some((mark.trim().to_owned(), number))
        })
        .collect()
}

fn python_paths(profile: &Profile) -> BTreeMap<Vec<String>, u64> {
    paths(profile, Source::Waits, Look::Code)
}

fn paths(profile: &Profile, source: Source, look: Look) -> BTreeMap<Vec<String>, u64> {
    let keys = profile.keys(Granularity::Line);
    let tree = keys.aggregate(&Query {
        source,
        look,
        ..Query::default()
    });

    (0..tree.len())
        .filter(|node| tree.own[*node] > 0)
        .map(|node| {
            let mut path = Vec::new();
            let mut at = u32::try_from(node).expect("a node");
            while let Some(&key) = tree.key.get(at as usize) {
                path.push(keys.name(key));
                at = tree.parent[at as usize];
            }

            path.reverse();
            (path, tree.own[node])
        })
        .collect()
}

const DATACLASS_METHODS: [&str; 2] = ["Point.__init__", "Line.__init__"];

fn names_dataclass_methods<'a>(frames: impl IntoIterator<Item = &'a String>) -> bool {
    let frames: Vec<_> = frames.into_iter().collect();
    DATACLASS_METHODS
        .iter()
        .all(|method| frames.iter().any(|frame| frame.starts_with(method)))
}

fn assert_bad_kernel_names(interpreter: &str, profile: &Profile) {
    let kept = String::from_utf8_lossy(&"🧬🧬🧬🧬".as_bytes()[..15]).into_owned();
    let threads = profile.threads();
    let named = threads
        .iter()
        .filter(|thread| thread.name.as_deref() == Some(kept.as_str()))
        .count();
    assert!(
        named >= 3,
        "{interpreter}: {named} threads named {kept:?}: {:?}",
        threads
            .iter()
            .map(|thread| &thread.name)
            .collect::<Vec<_>>()
    );
}

fn spins(path: &[String], lines: &BTreeMap<String, u32>) -> bool {
    let spin = format!("spin profiled.py:{}", lines["spin"]);
    let work = ["work-loop", "work-add"].map(|mark| format!("work profiled.py:{}", lines[mark]));
    path.windows(2).enumerate().any(|(at, pair)| {
        pair[0] == spin
            && work.contains(&pair[1])
            && path[at + 2..].iter().all(|frame| !frame.contains(".py:"))
    })
}

fn naps(path: &[String], lines: &BTreeMap<String, u32>) -> bool {
    let nap = format!("nap profiled.py:{}", lines["nap"]);
    path.contains(&nap)
}

fn bodies() -> BTreeMap<String, RangeInclusive<u32>> {
    let source = std::fs::read_to_string(python::fixture("profiled.py")).expect("read the fixture");
    let mut bodies = BTreeMap::new();
    let mut open: Option<(String, u32)> = None;
    let mut last = 0;
    for (text, number) in source.lines().zip(1..) {
        let top = !text.is_empty() && !text.starts_with([' ', '#']);
        if top {
            if let Some((name, start)) = open.take() {
                bodies.insert(name, start..=last);
            }
            if let Some(name) = text
                .strip_prefix("def ")
                .and_then(|rest| rest.split_once('('))
            {
                open = Some((name.0.to_owned(), number));
            }
        }
        if !text.trim().is_empty() {
            last = number;
        }
    }
    if let Some((name, start)) = open {
        bodies.insert(name, start..=last);
    }
    bodies
}

fn misplaced(
    path: &[String],
    lines: &BTreeMap<String, u32>,
    bodies: &BTreeMap<String, RangeInclusive<u32>>,
) -> Option<String> {
    let spin = format!("spin profiled.py:{}", lines["spin"]);
    path.iter().enumerate().find_map(|(at, frame)| {
        let (function, line) = frame.split_once(" profiled.py:")?;
        let line: u32 = line.parse().ok()?;
        let placed = if function == "<module>" {
            !bodies.values().any(|body| body.contains(&line))
        } else {
            bodies
                .get(function)
                .is_some_and(|body| body.contains(&line))
        };
        let called =
            function != "work" || at.checked_sub(1).is_some_and(|caller| path[caller] == spin);
        (!placed || !called).then(|| frame.clone())
    })
}

const UNREADABLE: &str = "[an interpreted frame whose code could not be read]";

fn evaluates(function: &str) -> bool {
    function.starts_with("_PyEval_EvalFrame") || function.starts_with("_TAIL_CALL_")
}

fn gil_values(profile: &Profile) -> Vec<String> {
    let mut values: Vec<String> = profile
        .zones()
        .into_iter()
        .filter(|zone| zone.name == "gil")
        .filter_map(|zone| zone.value)
        .collect();
    values.sort();
    values.dedup();
    values
}

fn record_until_with_args(
    interpreter: &str,
    engine: Snapshotting,
    fixture: &str,
    arguments: &[&str],
    ready: impl FnMut(&Profile) -> bool,
) -> Profile {
    let mut command = python::command(interpreter);
    command
        .args(["-I", "-B"])
        .arg(python::fixture(fixture))
        .args(arguments)
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let options = RecordOptions {
        debug_directories: python::debug_directory(interpreter).into_iter().collect(),
        ..engine.options()
    };

    let recording = crate::support::released::record_released(
        command,
        &options,
        crate::support::released::when_snapshotted(ready),
    );

    assert!(
        recording.status.success(),
        "{interpreter}: {}",
        recording.status
    );

    recording.profile
}

fn stopped_snapshots_find_each_python_thread_by_line_and_who_holds_the_gil(interpreter: &str) {
    let lines = lines();
    let free_threaded = interpreter.ends_with('t');
    let wanted: &[&str] = match interpreter {
        _ if free_threaded => &[],
        "3.15" => &["held", "waiting"],
        _ => &["held"],
    };
    let bad_names = interpreter == "3.14";
    let arguments: &[&str] = if bad_names {
        &["--dataclasses", "--bad-names"]
    } else {
        &["--dataclasses"]
    };

    let ready = |profile: &Profile| {
        let paths = python_paths(profile);
        paths.keys().any(|path| spins(path, &lines))
            && paths.keys().any(|path| naps(path, &lines))
            && names_dataclass_methods(paths.keys().flatten())
            && gil_values(profile) == wanted
    };

    let profile = record_until_with_args(
        interpreter,
        Snapshotting::Stopped(EVERY),
        "profiled.py",
        arguments,
        ready,
    );
    let (taken, paused, _) = profile.task_snapshots();
    assert!(taken > 0 && paused > 0, "{interpreter}: {taken} {paused}");

    let problems = profile.task_snapshot_problems();
    assert!(problems.is_empty(), "{interpreter}: {problems:?}");

    let paths = python_paths(&profile);
    assert!(
        paths.keys().any(|path| spins(path, &lines)),
        "{interpreter}: no spinner in {paths:#?}"
    );
    assert!(
        paths.keys().any(|path| naps(path, &lines)),
        "{interpreter}: no napper in {paths:#?}"
    );
    assert!(
        names_dataclass_methods(paths.keys().flatten()),
        "{interpreter}: missing dataclass methods in {paths:#?}"
    );
    if bad_names {
        assert_bad_kernel_names(interpreter, &profile);
    }

    let bodies = bodies();
    for path in paths.keys() {
        assert!(
            !path.iter().any(|step| evaluates(step)),
            "{interpreter}: the Python look shows the interpreter: {path:?}"
        );
        assert_eq!(
            misplaced(path, &lines, &bodies),
            None,
            "{interpreter}: a frame the fixture could not have run in {path:?}"
        );
    }

    let mixed = profile.task_waits().into_iter().any(|wait| {
        wait.noun == "thread"
            && wait.functions.iter().any(|function| function == "work")
            && wait.functions.iter().any(|function| evaluates(function))
    });
    assert!(mixed, "{interpreter}: no mixed stack of work");
    assert_eq!(gil_values(&profile), wanted, "{interpreter}");
}

#[test]
fn stopped_snapshots_find_each_python_thread_by_line_and_who_holds_the_gil_on_3_12() {
    stopped_snapshots_find_each_python_thread_by_line_and_who_holds_the_gil("3.12");
}

#[test]
fn stopped_snapshots_find_each_python_thread_by_line_and_who_holds_the_gil_on_3_14() {
    stopped_snapshots_find_each_python_thread_by_line_and_who_holds_the_gil("3.14");
}

#[test]
fn stopped_snapshots_find_each_python_thread_by_line_and_who_holds_the_gil_on_3_14t() {
    stopped_snapshots_find_each_python_thread_by_line_and_who_holds_the_gil("3.14t");
}

#[test]
fn stopped_snapshots_find_each_python_thread_by_line_and_who_holds_the_gil_on_3_15() {
    stopped_snapshots_find_each_python_thread_by_line_and_who_holds_the_gil("3.15");
}

#[test]
fn stopped_snapshots_find_each_python_thread_by_line_and_who_holds_the_gil_on_standalone_3_14() {
    stopped_snapshots_find_each_python_thread_by_line_and_who_holds_the_gil("standalone-3.14");
}

fn live_snapshots_read_each_python_thread_as_it_runs(interpreter: &str) {
    let lines = lines();
    let bad_names = interpreter == "3.14";
    let arguments: &[&str] = if bad_names {
        &["--dataclasses", "--bad-names"]
    } else {
        &["--dataclasses"]
    };
    let ready = |profile: &Profile| {
        let paths = python_paths(profile);
        paths.keys().any(|path| spins(path, &lines))
            && paths.keys().any(|path| naps(path, &lines))
            && names_dataclass_methods(paths.keys().flatten())
    };

    let profile = record_until_with_args(
        interpreter,
        Snapshotting::Live(EVERY),
        "profiled.py",
        arguments,
        ready,
    );
    let (taken, paused, _) = profile.task_snapshots();
    let (live, _, _) = profile.live_snapshots();
    assert!(taken > 0, "{interpreter}");
    assert_eq!(
        (live, paused),
        (taken, 0),
        "{interpreter}: it never stops the program"
    );

    let paths = python_paths(&profile);
    assert!(
        paths.keys().any(|path| spins(path, &lines)),
        "{interpreter}: no spinner in {paths:#?}"
    );

    assert!(
        paths.keys().any(|path| naps(path, &lines)),
        "{interpreter}: no napper in {paths:#?}"
    );
    assert!(
        names_dataclass_methods(paths.keys().flatten()),
        "{interpreter}: missing dataclass methods in {paths:#?}"
    );
    if bad_names {
        assert_bad_kernel_names(interpreter, &profile);
    }

    let bodies = bodies();
    for path in paths.keys() {
        assert_eq!(
            misplaced(path, &lines, &bodies),
            None,
            "{interpreter}: a frame the fixture could not have run in {path:?}"
        );
    }

    for wait in profile.task_waits() {
        assert_eq!(wait.noun, "thread");
        assert!(
            !wait.functions.iter().any(|function| evaluates(function)),
            "{interpreter}: a live stack with native frames: {wait:?}"
        );
    }
}

#[test]
fn live_snapshots_read_each_python_thread_as_it_runs_on_3_12() {
    live_snapshots_read_each_python_thread_as_it_runs("3.12");
}

#[test]
fn live_snapshots_read_each_python_thread_as_it_runs_on_3_14() {
    live_snapshots_read_each_python_thread_as_it_runs("3.14");
}

#[test]
fn live_snapshots_read_each_python_thread_as_it_runs_on_3_14t() {
    live_snapshots_read_each_python_thread_as_it_runs("3.14t");
}

#[test]
fn live_snapshots_read_each_python_thread_as_it_runs_on_3_15() {
    live_snapshots_read_each_python_thread_as_it_runs("3.15");
}

#[test]
fn live_snapshots_read_each_python_thread_as_it_runs_on_standalone_3_14() {
    live_snapshots_read_each_python_thread_as_it_runs("standalone-3.14");
}

#[test]
fn the_python_package_records_what_the_program_marks() {
    let mut command = python::command("3.14");
    command
        .args(["-I", "-B"])
        .arg(python::fixture("probes.py"))
        .env(
            "MICROSCOPE_PROBES_LIBRARY",
            crate::support::Scenario::fixture("libmicroscope_probes_c.so"),
        )
        .stdout(Stdio::null());
    let profile =
        crate::support::released::record_probed(command, &RecordOptions::default()).profile;
    let counts = profile.probe_counts();
    assert!(!counts.lost() && counts.malformed == 0, "{counts:?}");

    let zones = profile.zones();
    let named = |name: &str| {
        zones
            .iter()
            .filter(|zone| zone.name == name)
            .collect::<Vec<_>>()
    };
    let rounds = named("round");
    assert_eq!(
        rounds
            .iter()
            .map(|zone| zone.value.as_deref())
            .collect::<Vec<_>>(),
        [Some("0"), Some("1"), Some("2")],
        "{zones:?}"
    );

    let (load, parse) = (named("load"), named("parse"));
    assert_eq!((load.len(), parse.len()), (3, 3), "{zones:?}");

    for ((round, load), parse) in rounds.iter().zip(&load).zip(&parse) {
        assert!(
            round.depth < load.depth && load.depth < parse.depth,
            "{zones:?}"
        );
        assert!(
            load.start <= parse.start && parse.end <= load.end,
            "{zones:?}"
        );
    }

    let fib = named("__main__.fib");
    let mut depths = fib.iter().map(|zone| zone.depth).collect::<Vec<_>>();
    depths.sort_unstable();
    assert_eq!(depths.len(), 3, "{zones:?}");
    assert!(depths[0] < depths[1] && depths[1] == depths[2], "{zones:?}");
    assert_eq!(named("__main__.numbers").len(), 3, "{zones:?}");
    assert!(named("coroutine").is_empty(), "{zones:?}");

    assert!(zones.iter().all(|zone| zone.flags == 0), "{zones:?}");

    assert_eq!(named("__main__.traced.work").len(), 1, "{zones:?}");
    assert_eq!(named("elsewhere.work").len(), 1, "{zones:?}");

    let plotted = profile
        .plots()
        .into_iter()
        .map(|plot| (plot.name, plot.value))
        .collect::<Vec<_>>();
    assert_eq!(
        plotted,
        [1.0, 2.0, 3.0].map(|value| ("rows".to_owned(), value))
    );

    let said = profile
        .program_markers()
        .into_iter()
        .filter_map(|marker| marker.text)
        .collect::<Vec<_>>();
    assert_eq!(said, ["round 0", "round 1", "round 2"]);

    let problems = profile.probe_problems();
    assert!(
        problems
            .iter()
            .any(|(_, problem)| problem.contains("all 4096 of its run-time sites")),
        "{problems:?}"
    );
}

#[test]
fn a_zone_the_program_begins_at_once_is_recorded() {
    let sdk = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("sdk/python");
    let script = r"
import subprocess, sys, time
sys.path.insert(0, sys.argv[1])
import microscope
for name in ('first', 'second'):
    with microscope.zone(name):
        end = time.monotonic() + 0.02
        while time.monotonic() < end:
            pass
child = 'import sys; sys.path.insert(0, sys.argv[1]); import microscope; print(microscope.listening())'
listened = subprocess.run([sys.executable, '-c', child, sys.argv[1]], capture_output=True, text=True)
assert listened.stdout == 'False\n', listened
# The zones are recorded already, but read only once microscope finds the
# program, which can take seconds under load: it waits to be read as it
# exits only if microscope read it within the last one.
sys.stdin.readline()
";
    let mut command = python::command("3.14");
    command.args(["-I", "-B", "-c", script]).arg(sdk).env(
        "MICROSCOPE_PROBES_LIBRARY",
        crate::support::Scenario::fixture("libmicroscope_probes_c.so"),
    );
    let recording = crate::support::released::record_probed(command, &RecordOptions::default());
    let zones = recording.profile.zones();
    for name in ["first", "second"] {
        let zone = zones.iter().find(|zone| zone.name == name);
        assert!(
            zone.is_some_and(|zone| zone.flags == 0 && zone.end - zone.start >= 20_000_000),
            "{name}: {zones:?}"
        );
    }
}

#[test]
fn traced_calls_cost_no_callbacks_while_their_sites_are_off() {
    let sdk = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("sdk/python");
    let script = r"
import sys, time
sys.path.insert(0, sys.argv[1])
import microscope
monitoring = sys.monitoring
tool, events = monitoring.PROFILER_ID, monitoring.events

def traced():
    return 1

microscope.trace_calls('__main__')
calls = 0
def counting(callback):
    def counted(code, *arguments):
        global calls
        calls += code is traced.__code__
        return callback(code, *arguments)
    return counted
for event in (events.PY_START, events.PY_RETURN):
    monitoring.register_callback(tool, event, counting(monitoring.register_callback(tool, event, None)))

def until(more):
    deadline = time.monotonic() + 30
    while not more():
        assert time.monotonic() < deadline, calls
        traced()
        time.sleep(0.001)  # sleep-ok: poll

for _ in range(1000):
    traced()
assert not microscope.listening() and calls == 2, calls

# A recording switches the site on.
index, state = microscope._traced.sites[id(traced.__code__)]
microscope._traced.states[state] = 1
until(lambda: calls > 2)
for _ in range(1000):
    traced()
assert calls > 2000, calls

microscope._traced.states[state] = 0
traced()
off = calls
for _ in range(1000):
    traced()
assert calls == off, (calls, off)
print('TRACE CALLS OK')
";

    let output = python::command("3.14")
        .args(["-I", "-B", "-c", script])
        .arg(sdk)
        .env(
            "MICROSCOPE_PROBES_LIBRARY",
            crate::support::Scenario::fixture("libmicroscope_probes_c.so"),
        )
        .output()
        .expect("run the interpreter");
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && printed.contains("TRACE CALLS OK"),
        "{printed}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn blocked_after_sdk_wait(profile: &Profile, sdk_tid: u32, report: &str) -> u64 {
    let intervals = profile.off_cpu();
    let sdk_wait_start = intervals
        .iter()
        .filter(|interval| interval.tid == sdk_tid)
        .max_by_key(|interval| interval.duration)
        .map_or_else(
            || panic!("no off-CPU interval for microscope-sdk\n{report}"),
            |interval| interval.time,
        );
    let blocked: u64 = intervals
        .iter()
        .filter(|interval| interval.tid != sdk_tid && !interval.preempted)
        .map(|interval| {
            let end = interval.time.saturating_add_unsigned(interval.duration);
            let start = interval.time.max(sdk_wait_start);
            end.saturating_sub(start).max(0).cast_unsigned()
        })
        .sum();
    assert!(
        blocked < 100_000_000,
        "blocked {blocked} ns while computing (sdk wait began at {sdk_wait_start}):\n\
         {intervals:?}\n{report}"
    );
    blocked
}

#[test]
fn the_sdk_threads_waiting_is_counted_apart() {
    let scratch = crate::support::ScratchDir::new("python-sdk-thread");
    let output = scratch.path().join("sdk.usprof");
    let sdk = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("sdk/python");
    let script = r"
import sys, time
sys.path.insert(0, sys.argv[1])
import microscope
microscope.trace_calls('__main__')
end = time.monotonic() + 0.4
while time.monotonic() < end:
    pass
";
    let microscope = |args: &[&std::ffi::OsStr]| {
        let output = Command::new(crate::support::microscope_bin())
            .args(args)
            .env_remove(python::SYSCONFIGDATA_NAME)
            .env(
                "MICROSCOPE_PROBES_LIBRARY",
                crate::support::Scenario::fixture("libmicroscope_probes_c.so"),
            )
            .stdin(Stdio::null())
            .output()
            .expect("run microscope");
        assert!(output.status.success(), "{output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let interpreter = python::interpreter("3.14");
    microscope(&[
        "record".as_ref(),
        "--off-cpu".as_ref(),
        "on".as_ref(),
        "-o".as_ref(),
        output.as_os_str(),
        "--".as_ref(),
        interpreter.as_os_str(),
        "-I".as_ref(),
        "-B".as_ref(),
        "-c".as_ref(),
        script.as_ref(),
        sdk.as_os_str(),
    ]);
    let report = microscope(&["profile".as_ref(), output.as_os_str()]);
    let profile = Profile::read(&output).expect("read the profile").profile;
    let threads = profile.threads();
    let sdk_thread = threads
        .iter()
        .find(|thread| thread.name.as_deref() == Some("microscope-sdk"))
        .unwrap_or_else(|| panic!("no microscope-sdk thread in {threads:?}\n{report}"));
    let program_blocked: u64 = threads
        .iter()
        .filter(|thread| thread.tid != sdk_thread.tid)
        .map(|thread| thread.blocked)
        .sum();

    let seconds = |prefix: &str| {
        report
            .lines()
            .find_map(|line| line.strip_prefix(prefix))
            .and_then(|rest| rest.split(' ').next())
            .and_then(|seconds| seconds.parse::<f64>().ok())
            .unwrap_or_else(|| panic!("no {prefix:?} in {report}"))
    };
    // Under a millisecond, the report has no such line.
    let blocked = report
        .lines()
        .find(|line| {
            !line.starts_with("microscope's")
                && (line.contains(" were off their CPUs for ")
                    || line.contains(" was off its CPU for "))
        })
        .map_or(0.0, |line| {
            assert!(line.starts_with("1 thread "), "{report}");
            line.split(": ")
                .nth(1)
                .and_then(|rest| rest.split(' ').next())
                .and_then(|seconds| seconds.parse::<f64>().ok())
                .unwrap_or_else(|| panic!("no blocked time in {report}"))
        });
    let report_ms = (blocked * 1_000.0).round();
    let profile_ms = f64::from(u32::try_from(program_blocked / 1_000_000).expect("milliseconds"));
    assert!((report_ms - profile_ms).abs() <= 2.0, "{report}");

    let _ = blocked_after_sdk_wait(&profile, sdk_thread.tid, &report);
    assert!(
        seconds("microscope's SDK thread was off its CPU for ") > 0.3,
        "{report}"
    );
}

#[test]
fn the_python_package_without_its_library_does_nothing_and_says_why() {
    let sdk = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("sdk/python");
    let script = r"
import sys
sys.path.insert(0, sys.argv[1])
import microscope
assert 'could not be loaded' in microscope.problem, microscope.problem
@microscope.zone('load')
def load():
    return 1
assert load() == 1 and not microscope.listening()
with microscope.zone('block'), microscope.label('key', 1):
    microscope.plot('rows', 1)
    microscope.message('said', 'text')
    microscope.frame()
    microscope.trigger('why')
microscope.trace_calls('__main__')
assert sys.monitoring.get_tool(sys.monitoring.PROFILER_ID) is None
assert load() == 1
print('NO LIBRARY OK')
";

    let output = python::command("3.14")
        .args(["-I", "-B", "-c", script])
        .arg(sdk)
        .env(
            "MICROSCOPE_PROBES_LIBRARY",
            "/nonexistent/libmicroscope_probes.so",
        )
        .output()
        .expect("run the interpreter");
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && printed.contains("NO LIBRARY OK"),
        "{printed}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn privileged() -> bool {
    const CAP_SYS_ADMIN: u32 = 21;
    const CAP_PERFMON: u32 = 38;
    const CAP_BPF: u32 = 39;
    let status = std::fs::read_to_string("/proc/self/status").expect("read the status");
    let effective = status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:"))
        .and_then(|bits| u64::from_str_radix(bits.trim(), 16).ok())
        .expect("CapEff");

    let has = |capability: u32| effective & (1 << capability) != 0;

    has(CAP_SYS_ADMIN) || (has(CAP_BPF) && has(CAP_PERFMON))
}

#[test]
fn the_bpf_engine_names_the_missing_requirement_and_starts_nothing() {
    if privileged() {
        return;
    }

    let marker =
        std::env::temp_dir().join(format!("microscope-bpf-refused-{}", std::process::id()));
    let mut command = python::command("3.14");
    command
        .args([
            "-I",
            "-c",
            "import pathlib, sys; pathlib.Path(sys.argv[1]).touch()",
        ])
        .arg(&marker);

    let options = RecordOptions {
        walk: Walk::Always,
        ..RecordOptions::default()
    };

    let Err(RecordError::Python(why)) = record(command, &options) else {
        panic!("the BPF engine ran without its privileges");
    };

    let initial = std::fs::read_link("/proc/self/ns/pid")
        .is_ok_and(|link| link == std::path::Path::new("pid:[4026531836]"));
    assert!(
        why.contains(if initial {
            "needs CAP_BPF and CAP_PERFMON"
        } else {
            "initial PID namespace"
        }),
        "{why}"
    );
    assert!(!why.contains("--snapshots 10ms"), "{why}");
    assert!(!marker.exists(), "the program started");
}

#[test]
fn a_namespaced_recorder_records_python_unnamed_and_says_why() {
    struct Reaped(std::process::Child);
    impl Drop for Reaped {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let scratch = crate::support::ScratchDir::new("bpf-recorder-namespace");
    let marker = scratch.path().join("started");
    let output = scratch.path().join("stderr");
    let errors = std::fs::File::create(&output).expect("record stderr");

    let mut child = Reaped(
        Command::new("unshare")
            .args([
                "--user",
                "--map-root-user",
                "--pid",
                "--fork",
                "--kill-child=KILL",
                "--mount-proc",
            ])
            .arg(crate::support::microscope_bin())
            .args(["record", "--output"])
            .arg(scratch.path().join("capture.usprof"))
            .env_remove(python::SYSCONFIGDATA_NAME)
            .arg("--")
            .arg(python::interpreter("3.14"))
            .args([
                "-I",
                "-c",
                "import pathlib, sys; pathlib.Path(sys.argv[1]).touch()",
            ])
            .arg(&marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(errors)
            .spawn()
            .expect("start namespaced recorder"),
    );

    let deadline = Instant::now() + READY_DEADLINE;

    let status = loop {
        if let Some(status) = child.0.try_wait().expect("poll recorder") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "namespaced recorder did not finish"
        );
        std::thread::sleep(Duration::from_millis(10)); // sleep-ok: poll
    };

    let error = std::fs::read_to_string(output).expect("read recorder error");
    assert!(
        !error.trim_start().starts_with("unshare:"),
        "namespace test setup needs unprivileged user, PID and mount namespaces: {error}"
    );
    assert!(status.success(), "{error}");
    assert!(
        error.contains("Python and JavaScript functions are unnamed"),
        "{error}"
    );
    assert!(error.contains("initial PID namespace"), "{error}");
    assert!(!error.contains("--snapshots 10ms"), "{error}");
    assert!(marker.exists(), "the target never ran");
}

mod bpf {
    use super::*;
    use crate::support::held;

    fn program(
        interpreter: &str,
        fixture: &str,
        environment: &[(&str, &std::ffi::OsStr)],
    ) -> Command {
        let mut program = python::command(interpreter);
        program
            .args(if environment.is_empty() {
                ["-I", "-B"].as_slice()
            } else {
                ["-s", "-B"].as_slice()
            })
            .arg(python::fixture(fixture))
            .envs(environment.iter().copied());
        program
    }

    fn recorded_until(
        program: &Command,
        release: usize,
        lines: impl FnMut(&Profile) -> usize,
    ) -> Profile {
        held::recorded_until(held::bpf(), program, &[], release, lines).0
    }
    fn recorded_when(program: &Command, mut ready: impl FnMut(&Profile) -> bool) -> Profile {
        recorded_until(program, 1, |window| usize::from(ready(window)))
    }

    #[test]
    #[ignore = "needs CAP_BPF and CAP_PERFMON: run with `just test-bpf`"]
    fn the_bpf_engine_names_dataclass_methods_by_their_class() {
        for interpreter in PROFILED {
            let methods = |profile: &Profile| {
                let python = paths(profile, Source::Samples, Look::Code);
                names_dataclass_methods(python.keys().flatten())
            };
            let profile =
                recorded_when(&program(interpreter, "dataclass_methods.py", &[]), methods);
            let python = paths(&profile, Source::Samples, Look::Code);
            assert!(
                names_dataclass_methods(python.keys().flatten()),
                "{interpreter}: {python:#?}"
            );
        }
    }

    fn workers(
        stacks: &[microscope::profiler::SampledStack],
    ) -> Vec<&microscope::profiler::SampledStack> {
        stacks
            .iter()
            .filter(|stack| {
                stack
                    .functions
                    .iter()
                    .any(|function| function == "gomp_thread_start")
            })
            .collect()
    }

    #[test]
    #[ignore = "needs CAP_BPF and CAP_PERFMON: run with `just test-bpf`"]
    fn threads_that_run_no_python_have_no_unknown_frames() {
        let site = python::interpreter("3.14").with_file_name("site");
        let environment = [
            ("PYTHONPATH", site.as_os_str()),
            ("OMP_NUM_THREADS", std::ffi::OsStr::new("2")),
        ];

        let program = program("3.14", "workers.py", &environment);
        recorded_when(&program, |profile| !workers(&profile.stacks()).is_empty());

        let profile = recorded_when(&program, |profile| workers(&profile.stacks()).len() >= 100);
        let stacks = profile.stacks();
        let workers = workers(&stacks);
        assert!(!workers.is_empty(), "no samples on workers: {stacks:#?}");

        let unknown = workers
            .iter()
            .filter(|stack| {
                stack.ending == StackEnding::Truncated("interpreted frames unknown".into())
            })
            .count();

        assert_eq!(
            unknown,
            0,
            "{unknown} of {} workers' samples",
            workers.len()
        );
    }

    #[test]
    #[ignore = "needs CAP_BPF and CAP_PERFMON: run with `just test-bpf`"]
    fn a_short_program_has_its_python_frames_from_the_start() {
        let scratch = crate::support::ScratchDir::new("python-bpf-short");
        for interpreter in PROFILED {
            let output = scratch.path().join(format!("{interpreter}.usprof"));
            let finished = Command::new(held::launcher())
                .arg(crate::support::microscope_bin())
                .args(["record", "--output"])
                .arg(&output)
                .env_remove(python::SYSCONFIGDATA_NAME)
                .arg("--")
                .arg(python::interpreter(interpreter))
                .args(["-I", "-B", "-c"])
                .arg("import json, email.parser, http.client, asyncio, decimal, argparse")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .expect("run microscope");
            assert!(
                finished.status.success(),
                "{interpreter}: {}",
                String::from_utf8_lossy(&finished.stderr)
            );

            let stacks = Profile::read(&output)
                .expect("read the profile")
                .profile
                .stacks();
            let unknown = stacks
                .iter()
                .filter(|stack| {
                    stack.ending == StackEnding::Truncated("interpreted frames unknown".into())
                })
                .count();
            assert!(
                unknown * 10 < stacks.len(),
                "{interpreter}: {unknown} of {} samples have unknown frames",
                stacks.len()
            );
        }
    }

    #[test]
    #[ignore = "needs CAP_BPF and CAP_PERFMON: run with `just test-bpf`"]
    fn a_program_an_exec_replaces_is_read_by_its_own_interpreter() {
        let lines = lines();
        let mut exec = program("3.12", "exec_profiled.py", &[]);
        exec.arg(python::interpreter("3.14"));
        let spinning = |profile: &Profile| {
            paths(profile, Source::Samples, Look::Code)
                .iter()
                .any(|(path, _)| spins(path, &lines))
        };
        let profile = recorded_until(&exec, 2, |profile| {
            if spinning(profile) {
                2
            } else {
                usize::from(profile.interpreted())
            }
        });
        let python = paths(&profile, Source::Samples, Look::Code);
        let spinning: u64 = python
            .iter()
            .filter(|(path, _)| spins(path, &lines))
            .map(|(_, weight)| weight)
            .sum();

        assert!(spinning > 0, "no sample through work: {python:#?}");
    }

    fn work_started(stacks: &[microscope::profiler::SampledStack], fallback: i64) -> i64 {
        stacks
            .iter()
            .filter(|stack| stack.functions.iter().any(|f| f == "work"))
            .map(|stack| stack.time)
            .min()
            .unwrap_or(fallback)
    }

    fn assert_readable_middle(
        interpreter: &str,
        stacks: &[microscope::profiler::SampledStack],
        first: i64,
        last: i64,
        ends: i64,
    ) {
        // Measure steady-state readability once `profiled.py` finishes its
        // startup imports (`ctypes`, `dataclasses`, `make_dataclass`) and
        // enters `work`, rather than assuming startup completes inside 100 ms
        // on slower VMs where ephemeral `<module>`/`class` code objects are
        // still being created and freed in <1 ms.
        let started_work = work_started(stacks, first + ends);
        let unreadable: Vec<_> = stacks
            .iter()
            .filter(|stack| stack.time >= started_work && stack.time + ends < last)
            .filter(|stack| stack.functions.iter().any(|f| f == UNREADABLE))
            .collect();
        assert!(
            unreadable.len() * 200 < stacks.len(),
            "{interpreter}: {} of {} samples, after work began ({} ms) and away from the last \
             100 ms, have frames that could not be read (span={} ms); first samples: {:?}",
            unreadable.len(),
            stacks.len(),
            (started_work - first) / 1_000_000,
            (last - first) / 1_000_000,
            unreadable
                .iter()
                .take(5)
                .map(|s| (
                    (s.time - first) / 1_000_000,
                    (last - s.time) / 1_000_000,
                    s.tid,
                    &s.functions
                ))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    #[ignore = "needs CAP_BPF and CAP_PERFMON: run with `just test-bpf`"]
    fn samples_hold_each_threads_python_frames_by_line() {
        let lines = lines();
        for interpreter in PROFILED {
            let spinning = |profile: &Profile| {
                let python = paths(profile, Source::Samples, Look::Code);
                let spinning: u64 = python
                    .iter()
                    .filter(|(path, _)| spins(path, &lines))
                    .map(|(_, weight)| weight)
                    .sum();
                profile.stacks().len() >= 1000 && spinning * 2 > python.values().sum()
            };
            let profile = recorded_when(&program(interpreter, "profiled.py", &[]), spinning);
            let python = paths(&profile, Source::Samples, Look::Code);
            let spinning: u64 = python
                .iter()
                .filter(|(path, _)| spins(path, &lines))
                .map(|(_, weight)| weight)
                .sum();

            let total: u64 = python.values().sum();
            assert!(
                spinning * 2 > total,
                "{interpreter}: {spinning} of {total} through work: {python:#?}"
            );
            for path in python.keys() {
                assert!(
                    path.first().is_some_and(|end| end.starts_with('['))
                        || !path.iter().any(|step| evaluates(step)),
                    "{interpreter}: the Python look shows the interpreter: {path:?}"
                );
            }

            let stacks = profile.stacks();
            let mixed = stacks.iter().any(|stack| {
                stack.functions.iter().any(|function| function == "work")
                    && stack.functions.iter().any(|function| evaluates(function))
            });
            assert!(mixed, "{interpreter}: no mixed stack of work");

            let python_look = Query {
                look: Look::Code,
                ..Query::default()
            };
            let code = profile.disassemble(&python_look, "work");
            assert!(
                code.as_ref()
                    .is_err_and(|why| why.contains("Python or JavaScript")),
                "{interpreter}: {:?}",
                code.map(|code| code.blocks.len())
            );

            let samples = stacks.len();
            let ending = |reason: &str| {
                stacks
                    .iter()
                    .filter(|stack| stack.ending == StackEnding::Truncated(reason.into()))
                    .count()
            };

            let unknown = ending("interpreted frames unknown");
            assert!(
                unknown * 10 < samples,
                "{interpreter}: {unknown} of {samples} samples have unknown frames"
            );

            let unplaced = ending("interpreted frames not placed among the native ones");
            assert!(
                unplaced * 10 < samples,
                "{interpreter}: {unplaced} of {samples} samples do not place their frames"
            );

            let cut = ending("invalid caller");
            assert!(
                cut * 100 < samples,
                "{interpreter}: {cut} of {samples} samples have an invalid caller"
            );

            let first = stacks.iter().map(|stack| stack.time).min().unwrap_or(0);
            let last = stacks.iter().map(|stack| stack.time).max().unwrap_or(0);
            let ends = 100_000_000;
            assert_readable_middle(interpreter, &stacks, first, last, ends);

            if interpreter.ends_with('t') {
                let started_work = work_started(&stacks, first + ends);
                let spun: Vec<_> = profile
                    .zones()
                    .into_iter()
                    .filter(|zone| zone.name == "gil" && zone.start >= started_work)
                    .collect();
                assert!(spun.is_empty(), "{interpreter}: {spun:?}");
            } else {
                let gil = gil_values(&profile);
                assert!(gil.contains(&"held".to_owned()), "{interpreter}: {gil:?}");
            }
        }
    }

    #[test]
    #[ignore = "needs CAP_BPF and CAP_PERFMON: run with `just test-bpf`"]
    fn spliced_stacks_keep_innermost_python_leaf_and_never_place_python_above_start() {
        let scratch = crate::support::ScratchDir::new("python-bpf-splice");

        // 1. Deep recursion through C (`sorted(key=...)`): the native stack
        // truncates while Python frames continue. `spin` must still receive
        // the dominant inclusive time rather than `list_sort_impl` taking it.
        let deep_out = scratch.path().join("deep.usprof");
        let deep_script = r"
import sys, time
sys.setrecursionlimit(100000)
def spin(until):
    x = 0
    while time.thread_time() < until:
        for i in range(2000):
            x = (x * 31 + i) & 0xFFFF
    return x
def down_c(n, s):
    if n == 0:
        return spin(time.thread_time() + s)
    return sorted([n], key=lambda _: down_c(n - 1, s) or 0)
end = time.process_time() + 0.6
while time.process_time() < end:
    down_c(40, 0.05)
";
        let finished = Command::new(held::launcher())
            .arg(crate::support::microscope_bin())
            .args(["record", "--syscalls", "off", "--output"])
            .arg(&deep_out)
            .env_remove(python::SYSCONFIGDATA_NAME)
            .arg("--")
            .arg(python::interpreter("3.14"))
            .args(["-I", "-B", "-c", deep_script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .expect("run microscope for deep recursion");
        assert!(
            finished.status.success(),
            "deep recursion record failed: {}",
            String::from_utf8_lossy(&finished.stderr)
        );
        let deep = Profile::read(&deep_out).expect("read deep profile").profile;
        let deep_paths = paths(&deep, Source::Samples, Look::Code);
        let deep_total: u64 = deep_paths.values().sum();
        let spin_incl: u64 = deep_paths
            .iter()
            .filter(|(path, _)| path.iter().any(|frame| frame.starts_with("spin ")))
            .map(|(_, weight)| *weight)
            .sum();
        assert!(
            deep_total > 0 && spin_incl * 10 > deep_total * 6,
            "expected spin to hold >60% inclusive time in deep C recursion, got {spin_incl}/{deep_total}: {deep_paths:#?}"
        );

        // 2. Frequent short Python callbacks from C (`map`, `sorted`, `__hash__`):
        // samples during frame entry/exit must never place Python frames above `_start`.
        let window_out = scratch.path().join("window.usprof");
        let window_script = r"
import time
class A:
    def __init__(self, x): self.x = x
class H:
    def __hash__(self): return 1
    def __eq__(self, o): return True
def key(x): return -x
def loop(n):
    r = range(n); h = H(); s = {h}
    for _ in map(A, r): pass
    sorted(r, key=key)
    for _ in r: h in s
end = time.process_time() + 0.6
while time.process_time() < end:
    loop(10000)
";
        let finished = Command::new(held::launcher())
            .arg(crate::support::microscope_bin())
            .args(["record", "--syscalls", "off", "--output"])
            .arg(&window_out)
            .env_remove(python::SYSCONFIGDATA_NAME)
            .arg("--")
            .arg(python::interpreter("3.14"))
            .args(["-I", "-B", "-c", window_script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .expect("run microscope for callback window");
        assert!(
            finished.status.success(),
            "callback window record failed: {}",
            String::from_utf8_lossy(&finished.stderr)
        );
        let window = Profile::read(&window_out)
            .expect("read window profile")
            .profile;
        for stack in window.stacks() {
            if let Some(start_idx) = stack.functions.iter().position(|f| f == "_start") {
                let above_start = &stack.functions[start_idx + 1..];
                assert!(
                    !above_start.iter().any(|f| f == "loop" || f == "<module>"),
                    "Python frame placed above `_start`: {:?}",
                    stack.functions
                );
            }
        }
    }

    #[test]
    #[ignore = "needs CAP_BPF and CAP_PERFMON: run with `just test-bpf`"]
    #[expect(clippy::cast_precision_loss)]
    fn kernel_time_is_attributed_by_default_and_not_stretched_without_kernel_stacks() {
        let scratch = crate::support::ScratchDir::new("python-bpf-kernel-time");
        let script = r"
import time
cpu = time.thread_time
def alloc(s):
    end = cpu() + s
    while cpu() < end:
        bytearray(40_000_000)
def compute(s):
    end = cpu() + s
    x = 0
    while cpu() < end:
        for i in range(2000):
            x = (x * 31 + i) & 0xFFFF
alloc(0.5)
compute(0.5)
";

        // 1. Default record with BPF rights samples kernel stacks by default:
        // alloc() (mostly kernel page faults) and compute() (pure user) each
        // get ~50% inclusive CPU time.
        let default_out = scratch.path().join("default.usprof");
        let finished = Command::new(held::launcher())
            .arg(crate::support::microscope_bin())
            .args(["record", "--syscalls", "off", "--output"])
            .arg(&default_out)
            .env_remove(python::SYSCONFIGDATA_NAME)
            .arg("--")
            .arg(python::interpreter("3.14"))
            .args(["-I", "-B", "-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .expect("run default record");
        assert!(
            finished.status.success(),
            "default record failed: {}",
            String::from_utf8_lossy(&finished.stderr)
        );
        let default = Profile::read(&default_out)
            .expect("read default profile")
            .profile;
        assert_eq!(default.setting("kernel stacks"), Some("on"));
        let default_paths = paths(&default, Source::Samples, Look::Code);
        let total: u64 = default_paths.values().sum();
        let incl = |paths_map: &BTreeMap<Vec<String>, u64>, name: &str| -> u64 {
            paths_map
                .iter()
                .filter(|(path, _)| path.iter().any(|frame| frame.starts_with(name)))
                .map(|(_, weight)| *weight)
                .sum()
        };
        let alloc_share = incl(&default_paths, "alloc ") as f64 / total as f64;
        let compute_share = incl(&default_paths, "compute ") as f64 / total as f64;
        assert!(
            (0.35..=0.65).contains(&alloc_share) && (0.35..=0.65).contains(&compute_share),
            "expected ~50/50 split with default kernel sampling, got alloc={alloc_share:.2} compute={compute_share:.2}"
        );

        // 2. Without kernel stacks (--no-kernel-stacks), compute() must NOT be
        // stretched over alloc()'s missing kernel time; the missing time goes
        // to `[kernel, not sampled]`.
        let no_kern_out = scratch.path().join("no-kernel.usprof");
        let finished = Command::new(held::launcher())
            .arg(crate::support::microscope_bin())
            .args([
                "record",
                "--no-kernel-stacks",
                "--syscalls",
                "off",
                "--output",
            ])
            .arg(&no_kern_out)
            .env_remove(python::SYSCONFIGDATA_NAME)
            .arg("--")
            .arg(python::interpreter("3.14"))
            .args(["-I", "-B", "-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .expect("run --no-kernel-stacks record");
        assert!(
            finished.status.success(),
            "no-kernel-stacks record failed: {}",
            String::from_utf8_lossy(&finished.stderr)
        );
        let no_kern = Profile::read(&no_kern_out)
            .expect("read no-kernel profile")
            .profile;
        assert_eq!(no_kern.setting("kernel stacks"), Some("off"));
        let no_kern_paths = paths(&no_kern, Source::Samples, Look::Code);
        let nk_total: u64 = no_kern_paths.values().sum();
        let nk_compute = incl(&no_kern_paths, "compute ") as f64 / nk_total as f64;
        let nk_unsampled = incl(&no_kern_paths, "[kernel, not sampled]") as f64 / nk_total as f64;
        assert!(
            (0.35..=0.65).contains(&nk_compute),
            "compute() was stretched over missing kernel time: compute={nk_compute:.2} unsampled={nk_unsampled:.2}"
        );
        assert!(
            nk_unsampled >= 0.25,
            "expected >=25% in [kernel, not sampled], got {nk_unsampled:.2}"
        );
    }

    #[test]
    #[ignore = "needs CAP_BPF and CAP_PERFMON: run with `just test-bpf`"]
    #[expect(clippy::too_many_lines)]
    fn short_forked_children_and_attached_forks_keep_python_names_from_the_start() {
        use std::io::Read as _;

        let scratch = crate::support::ScratchDir::new("python-bpf-forks");

        // 1. 40 short-lived forked children, each burning 20 ms in `job()`.
        // Without BPF sched_process_fork layout inheritance, nearly every
        // child sample loses Python names.
        let short_out = scratch.path().join("short_forks.usprof");
        let short_script = r"
import os, time
def job(ms):
    end = time.process_time() + ms / 1000
    x = 0
    while time.process_time() < end:
        for i in range(300):
            x = (x * 31 + i) & 0xFFFF
for _ in range(40):
    pid = os.fork()
    if not pid:
        job(20)
        os._exit(0)
    os.waitpid(pid, 0)
";
        let finished = Command::new(held::launcher())
            .arg(crate::support::microscope_bin())
            .args(["record", "--syscalls", "off", "--output"])
            .arg(&short_out)
            .env_remove(python::SYSCONFIGDATA_NAME)
            .arg("--")
            .arg(python::interpreter("3.14"))
            .args(["-I", "-B", "-c", short_script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .expect("run short_forks record");
        assert!(
            finished.status.success(),
            "short_forks record failed: {}",
            String::from_utf8_lossy(&finished.stderr)
        );
        let short_prof = Profile::read(&short_out)
            .expect("read short_forks profile")
            .profile;
        let stacks = short_prof.stacks();
        let unknown = stacks
            .iter()
            .filter(|s| s.ending == StackEnding::Truncated("interpreted frames unknown".into()))
            .count();
        assert!(
            !stacks.is_empty() && unknown * 20 < stacks.len(),
            "expected <5% unknown frames across 40x20ms forked children, got {unknown}/{}",
            stacks.len()
        );
        let short_paths = paths(&short_prof, Source::Samples, Look::Code);
        let total: u64 = short_paths.values().sum();
        let job_weight: u64 = short_paths
            .iter()
            .filter(|(p, _)| p.iter().any(|f| f.starts_with("job ")))
            .map(|(_, w)| *w)
            .sum();
        assert!(
            total > 0 && job_weight * 2 > total,
            "expected job() to account for >50% of CPU across 40x20ms forks, got {job_weight}/{total}"
        );

        // 2. Attach to a sleeping parent that forks 60 ms after record starts.
        let attach_out = scratch.path().join("attach_fork.usprof");
        let attach_script = r#"
import os, sys, time
def spin(ms):
    end = time.thread_time() + ms / 1000
    while time.thread_time() < end:
        sum(range(200))
print("ready", flush=True)
time.sleep(0.06)  # sleep-ok: workload
pid = os.fork()
if pid == 0:
    spin(400)
    os._exit(0)
os.waitpid(pid, 0)
time.sleep(0.1)  # sleep-ok: workload
"#;
        let mut child = Command::new(python::interpreter("3.14"))
            .env_remove(python::SYSCONFIGDATA_NAME)
            .args(["-I", "-B", "-c", attach_script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn parent for attach fork");
        let mut ready = [0u8; 6];
        child
            .stdout
            .as_mut()
            .expect("stdout")
            .read_exact(&mut ready)
            .expect("wait for ready");
        let pid_str = child.id().to_string();
        let attached = Command::new(held::launcher())
            .arg(crate::support::microscope_bin())
            .args([
                "record",
                "-p",
                &pid_str,
                "--duration",
                "900ms",
                "--syscalls",
                "off",
                "--output",
            ])
            .arg(&attach_out)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .expect("attach record");
        let _ = child.wait();
        assert!(
            attached.status.success(),
            "attach fork record failed: {}",
            String::from_utf8_lossy(&attached.stderr)
        );
        let attach_prof = Profile::read(&attach_out)
            .expect("read attach_fork profile")
            .profile;
        let attach_stacks = attach_prof.stacks();
        let attach_unknown = attach_stacks
            .iter()
            .filter(|s| s.ending == StackEnding::Truncated("interpreted frames unknown".into()))
            .count();
        assert!(
            !attach_stacks.is_empty() && attach_unknown * 20 < attach_stacks.len(),
            "expected <5% unknown frames on attached fork, got {attach_unknown}/{}",
            attach_stacks.len()
        );
        let attach_paths = paths(&attach_prof, Source::Samples, Look::Code);
        let spin_weight: u64 = attach_paths
            .iter()
            .filter(|(p, _)| p.iter().any(|f| f.starts_with("spin ")))
            .map(|(_, w)| *w)
            .sum();
        assert!(
            spin_weight > 0,
            "expected spin() named in attached fork profile: {attach_paths:#?}"
        );
    }

    #[test]
    #[ignore = "needs CAP_BPF and CAP_PERFMON: run with `just test-bpf`"]
    fn snapshots_populate_thread_waits_even_with_bpf_walking_enabled() {
        let scratch = crate::support::ScratchDir::new("python-bpf-waits");
        let output = scratch.path().join("waits.usprof");
        let script = r"
import threading, time
lock = threading.Lock()
def hold():
    time.sleep(0.01)  # sleep-ok: workload
def work_locked():
    with lock:
        hold()
def worker(end):
    while time.monotonic() < end:
        work_locked()
end = time.monotonic() + 0.5
threads = [threading.Thread(target=worker, args=(end,)) for _ in range(4)]
for t in threads:
    t.start()
for t in threads:
    t.join()
";
        let finished = Command::new(held::launcher())
            .arg(crate::support::microscope_bin())
            .args([
                "record",
                "--snapshots",
                "10ms",
                "--syscalls",
                "off",
                "--output",
            ])
            .arg(&output)
            .env_remove(python::SYSCONFIGDATA_NAME)
            .arg("--")
            .arg(python::interpreter("3.14"))
            .args(["-I", "-B", "-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .expect("run waits record");
        assert!(
            finished.status.success(),
            "waits record failed: {}",
            String::from_utf8_lossy(&finished.stderr)
        );
        let profile = Profile::read(&output).expect("read waits profile").profile;
        let waits = paths(&profile, Source::Waits, Look::Code);
        assert!(
            !waits.is_empty(),
            "profile --waits must not be empty when --snapshots is used with BPF walking"
        );
        let locked: u64 = waits
            .iter()
            .filter(|(p, _)| p.iter().any(|f| f.starts_with("work_locked ")))
            .map(|(_, w)| *w)
            .sum();
        let held_w: u64 = waits
            .iter()
            .filter(|(p, _)| p.iter().any(|f| f.starts_with("hold ")))
            .map(|(_, w)| *w)
            .sum();
        assert!(
            locked > 0 && held_w > 0,
            "expected waits in both work_locked and hold: {waits:#?}"
        );
    }

    #[test]
    #[ignore = "needs CAP_BPF and CAP_PERFMON: run with `just test-bpf`"]
    fn closures_with_lineless_bytecode_merge_into_one_function() {
        let scratch = crate::support::ScratchDir::new("python-bpf-noline");
        let script_path = scratch.path().join("noline.py");
        let output = scratch.path().join("noline.usprof");
        std::fs::write(
            &script_path,
            r#"import time
def closure():
    z = 1
    def inner(a):
        return z + a
    return inner
inner = closure()
def loop(n):
    for i in range(n):
        inner(i)
end = time.process_time() + 0.4
while time.process_time() < end:
    loop(20000)
"#,
        )
        .expect("write noline.py");
        let finished = Command::new(held::launcher())
            .arg(crate::support::microscope_bin())
            .args(["record", "--syscalls", "off", "--output"])
            .arg(&output)
            .env_remove(python::SYSCONFIGDATA_NAME)
            .arg("--")
            .arg(python::interpreter("3.14"))
            .args(["-I", "-B"])
            .arg(&script_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .expect("run noline record");
        assert!(
            finished.status.success(),
            "noline record failed: {}",
            String::from_utf8_lossy(&finished.stderr)
        );
        let profile = Profile::read(&output).expect("read noline profile").profile;
        let keys = profile.keys(microscope::profiler::Granularity::Function);
        let costs = keys.functions(&microscope::profiler::Query {
            look: Look::Code,
            ..microscope::profiler::Query::default()
        });
        let inner_rows: Vec<(String, Option<(&str, u32)>)> = costs
            .rows
            .iter()
            .filter(|row| row.total > 0 && keys.name(row.key).contains("inner"))
            .map(|row| (keys.exact_name(row.key), keys.location(row.key)))
            .collect();
        let sample_names: Vec<String> = costs
            .rows
            .iter()
            .take(15)
            .map(|row| keys.exact_name(row.key))
            .collect();
        assert_eq!(
            inner_rows.len(),
            1,
            "expected closure.<locals>.inner as a single row without lineless duplicate: {inner_rows:?}; top={sample_names:?}"
        );
        assert!(
            inner_rows[0]
                .1
                .is_some_and(|(file, line)| file.ends_with("noline.py") && line > 0),
            "expected noline.py location on closure.<locals>.inner: {inner_rows:?}"
        );
    }

    #[test]
    #[ignore = "needs CAP_BPF and CAP_PERFMON: run with `just test-bpf`"]
    fn deep_python_recursion_walks_200_frames_and_warns_past_256() {
        let scratch = crate::support::ScratchDir::new("python-bpf-deep");
        let script_path = scratch.path().join("deep.py");
        std::fs::write(
            &script_path,
            r#"import sys, time
sys.setrecursionlimit(5000)
def burn(s):
    end = time.thread_time() + s
    x = 0
    while time.thread_time() < end:
        for i in range(500):
            x = (x * 31 + i) & 0xffff
def rec(n):
    if n == 0:
        return burn(0.02)
    return rec(n - 1)
def outer(depth):
    rec(depth)
depth = int(sys.argv[1])
end = time.process_time() + 0.4
while time.process_time() < end:
    outer(depth)
"#,
        )
        .expect("write deep.py");

        let run = |depth: &str| -> (Profile, String) {
            let out = scratch.path().join(format!("deep-{depth}.usprof"));
            let finished = Command::new(held::launcher())
                .arg(crate::support::microscope_bin())
                .args(["record", "--syscalls", "off", "--output"])
                .arg(&out)
                .env_remove(python::SYSCONFIGDATA_NAME)
                .arg("--")
                .arg(python::interpreter("3.14"))
                .args(["-I", "-B"])
                .arg(&script_path)
                .arg(depth)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .expect("run deep record");
            assert!(
                finished.status.success(),
                "deep {depth} record failed: {}",
                String::from_utf8_lossy(&finished.stderr)
            );
            (
                Profile::read(&out).expect("read deep profile").profile,
                String::from_utf8_lossy(&finished.stderr).into_owned(),
            )
        };

        // 200-deep recursion fits within PY_FRAMES=256: outer() holds almost all CPU,
        // and no interpreted-truncation warning fires.
        let (prof200, err200) = run("200");
        assert!(
            !err200.contains("hit the interpreted stack frame limit"),
            "unexpected truncation warning at depth 200:\n{err200}"
        );
        let paths200 = paths(&prof200, Source::Samples, Look::Code);
        let total200: u64 = paths200.values().sum();
        let outer200: u64 = paths200
            .iter()
            .filter(|(p, _)| p.iter().any(|f| f.starts_with("outer ")))
            .map(|(_, w)| *w)
            .sum();
        assert!(
            total200 > 0 && outer200 * 10 > total200 * 7,
            "expected outer() to hold >70% of CPU at depth 200, got {outer200}/{total200}"
        );

        // 300-deep recursion exceeds PY_FRAMES=256 and warns clearly.
        let (_prof300, err300) = run("300");
        assert!(
            err300.contains("hit the interpreted stack frame limit"),
            "expected truncation warning at depth 300:\n{err300}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
#[expect(clippy::too_many_lines)]
fn record_and_profile_json_report_why_python_cannot_be_read() {
    use object::{Object as _, ObjectSection as _, ObjectSymbol as _};
    use std::os::unix::fs::PermissionsExt as _;

    // Create a hermetic copy of standalone-3.14 whose embedded `_Py_DebugOffsets`
    // advertises an unsupported version (3.11.4), exercising the full
    // `microscope record` -> `.usprof` -> `microscope profile --json` pipeline.
    let scratch = crate::support::ScratchDir::new("python-unreadable-record");
    let src = std::fs::canonicalize(python::interpreter("standalone-3.14"))
        .expect("canonicalize standalone-3.14");
    let src_root = src
        .parent()
        .and_then(std::path::Path::parent)
        .expect("python root");
    let dst_root = scratch.path().join("py");
    std::fs::create_dir_all(dst_root.join("bin")).expect("create bin");
    for entry in ["lib", "include"] {
        let from = src_root.join(entry);
        if from.exists() {
            std::os::unix::fs::symlink(&from, dst_root.join(entry)).expect("symlink support dir");
        }
    }
    let copied = dst_root.join("bin/python3.11");
    std::fs::copy(&src, &copied).expect("copy python binary");
    std::fs::set_permissions(&copied, std::fs::Permissions::from_mode(0o755)).expect("chmod");

    let mut elf = std::fs::read(&copied).expect("read copied python");
    let (pyruntime_off, py_version_off) = {
        let object = object::File::parse(elf.as_slice()).expect("parse ELF");
        let pyruntime = object
            .section_by_name(".PyRuntime")
            .and_then(|s| s.file_range())
            .map(|(off, _)| usize::try_from(off).unwrap())
            .expect("standalone-3.14 has .PyRuntime");
        let py_version = object
            .dynamic_symbols()
            .chain(object.symbols())
            .find(|s| matches!(s.name(), Ok("Py_Version")))
            .and_then(|sym| {
                let section = object.section_by_index(sym.section_index()?).ok()?;
                let (file_off, _) = section.file_range()?;
                let within = sym.address().checked_sub(section.address())?;
                usize::try_from(file_off + within).ok()
            });
        (pyruntime, py_version)
    };
    assert_eq!(&elf[pyruntime_off..pyruntime_off + 8], b"xdebugpy");
    let old_ver = u64::from_le_bytes(
        elf[pyruntime_off + 8..pyruntime_off + 16]
            .try_into()
            .unwrap(),
    );
    let old_ver32 = u32::try_from(old_ver).unwrap().to_le_bytes();
    let new_ver32 = 0x030b_04f0_u32.to_le_bytes();
    elf[pyruntime_off + 8..pyruntime_off + 16].copy_from_slice(&0x030b_04f0_u64.to_le_bytes());
    if let Some(offset) = py_version_off
        && elf.get(offset..offset + 4) == Some(old_ver32.as_slice())
    {
        elf[offset..offset + 4].copy_from_slice(&new_ver32);
    }
    std::fs::write(&copied, &elf).expect("write patched python");

    let out_prof = scratch.path().join("unreadable.usprof");
    let cache = scratch.path().join("cache");
    let rec = std::process::Command::new(crate::support::microscope_bin())
        .env_remove(python::SYSCONFIGDATA_NAME)
        .env("MICROSCOPE_CACHE_DIR", &cache)
        .args(["record", "-o"])
        .arg(&out_prof)
        .arg("--")
        .arg(&copied)
        .args(["-c", "sum(i * i for i in range(400000))"])
        .output()
        .expect("run microscope record");
    let rec_stderr = String::from_utf8_lossy(&rec.stderr);
    assert!(
        rec.status.success(),
        "record failed: status={:?}\n{rec_stderr}",
        rec.status
    );
    assert!(
        rec_stderr.contains("CPython 3.11.4 is not supported")
            && rec_stderr.contains("% of samples have no Python names"),
        "expected clear one-line unsupported Python warning at end of record, got:\n{rec_stderr}"
    );

    let json_out = std::process::Command::new(crate::support::microscope_bin())
        .env_remove(python::SYSCONFIGDATA_NAME)
        .args(["profile", "--json"])
        .arg(&out_prof)
        .output()
        .expect("run microscope profile --json");
    assert!(
        json_out.status.success(),
        "profile --json failed: {}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&json_out.stdout).expect("valid JSON report");
    let warnings = parsed["warnings"]
        .as_array()
        .expect("warnings array in JSON report");
    assert!(
        warnings.iter().any(|w| {
            w.as_str().is_some_and(|s| {
                s.contains("CPython 3.11.4 is not supported")
                    && s.contains("% of samples have no Python names")
            })
        }),
        "expected unsupported Python reason in profile --json warnings, got: {warnings:?}"
    );
}
