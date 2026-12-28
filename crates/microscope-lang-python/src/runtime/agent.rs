pub const SOURCE: &str = concat!(
    include_str!("agent/01_state.py"),
    "\n",
    include_str!("agent/02_matching.py"),
    "\n",
    include_str!("agent/03_probes.py"),
    "\n",
    include_str!("agent/04_stepping.py"),
    "\n",
    include_str!("agent/05_exceptions.py"),
    "\n",
    include_str!("agent/06_callback.py"),
    "\n",
    include_str!("agent/07_transport.py"),
    "\n",
    include_str!("agent/08_lifecycle.py"),
);

pub const FILENAME_PREFIX: &str = "<microscope agent ";

#[must_use]
pub fn is_agent_filename(filename: &str) -> bool {
    filename.starts_with(FILENAME_PREFIX) && filename.ends_with('>')
}

pub const BOOTSTRAP_DIRECTORY_PREFIX: &str = ".microscope-python-";

pub fn is_bootstrap_filename(filename: &str) -> bool {
    filename
        .strip_suffix("/sitecustomize.py")
        .and_then(|directory| directory.rsplit_once('/'))
        .is_some_and(|(_, name)| name.starts_with(BOOTSTRAP_DIRECTORY_PREFIX))
}

pub const SCRIPT_DIRECTORY_PREFIX: &str = ".microscope-";

#[must_use]
pub fn script_name(generation: u64) -> String {
    format!("agent-{generation}.py")
}

#[must_use]
pub fn is_script_filename(filename: &str) -> bool {
    let rest = filename
        .strip_prefix("/tmp/")
        .or_else(|| filename.strip_prefix("/private/tmp/"))
        .or_else(|| {
            // Darwin per-user `$TMPDIR`: `/var/folders/<xx>/<yy>/T/<dir>/<file>`
            // (or canonicalized `/private/var/folders/<xx>/<yy>/T/<dir>/<file>`).
            let after_var = filename
                .strip_prefix("/private/var/folders/")
                .or_else(|| filename.strip_prefix("/var/folders/"))?;
            let (_, after_a) = after_var.split_once('/')?;
            let (_, after_b) = after_a.split_once('/')?;
            after_b.strip_prefix("T/")
        });
    let Some(rest) = rest else {
        return false;
    };
    let Some((directory, file)) = rest.split_once('/') else {
        return false;
    };
    let digits =
        |text: &str, digit: fn(&u8) -> bool| !text.is_empty() && text.as_bytes().iter().all(digit);

    directory
        .strip_prefix(SCRIPT_DIRECTORY_PREFIX)
        .is_some_and(|random| {
            random.len() == 32 && digits(random, |byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
        && file
            .strip_prefix("agent-")
            .and_then(|file| file.strip_suffix(".py"))
            .is_some_and(|generation| digits(generation, u8::is_ascii_digit))
}

pub fn bootstrap() -> Result<String, serde_json::Error> {
    let source = serde_json::to_string(SOURCE)?;
    let optimize = if cfg!(debug_assertions) { "0" } else { "1" };
    Ok(format!(
        r"import sys as _sys
import _thread as _thread
_candidate = type(_sys)('_microscope_agent')
_candidate._bootstrap_lock = _thread.RLock()
_agent = _sys.modules.setdefault('_microscope_agent', _candidate)
try:
    with _agent._bootstrap_lock:
        if '_microscope_loaded' not in _agent.__dict__:
            exec(compile({source}, '{FILENAME_PREFIX}' + __microscope_library + '>', 'exec', optimize={optimize}), _agent.__dict__)
        elif _agent._microscope_loaded != 2:
            raise RuntimeError('incompatible microscope agent transport')
    _agent.apply(__microscope_library, __microscope_generation, __microscope_probes,
                 globals().get('__microscope_step'), globals().get('__microscope_exceptions', 0))
except BaseException as _exc:
    # Write initialization failure using only built-in open() so frozen
    # binaries (e.g. PyInstaller without ctypes) report a clean message when
    # ctypes or the hook library cannot be loaded.
    if isinstance(_exc, Exception):
        try:
            _slash = __microscope_library.rfind('/')
            if _slash > 0:
                with open(__microscope_library[:_slash + 1] + 'init-error.txt', 'w') as _err_file:
                    _err_file.write(type(_exc).__name__ + ': ' + str(_exc) + '\n')
        except BaseException:
            pass
    # A consumed script must report initialization failure through its own
    # library, even if a previous agent owns the interpreter-local module.
    if _sys.version_info >= (3, 12):
        try:
            import ctypes as _ctypes
            _failure_library = _ctypes.PyDLL(__microscope_library)
            _failure_hook = _failure_library.microscope_python_hook
            _failure_hook.argtypes = (_ctypes.c_uint64,) * 3
            _failure_hook.restype = None
            _failure_hook(3, __microscope_generation, 4)
        except BaseException:
            pass  # No acknowledgement: the controller reads init-error.txt.
    raise
"
    ))
}

pub type ProbeHitCondition = (&'static str, u64);

pub type Probe<'a> = (
    &'a str,
    u8,
    u64,
    &'a str,
    u32,
    &'a str,
    Option<&'a str>,
    Option<ProbeHitCondition>,
    Option<&'a str>,
    u64,
);

pub type Step = (u64, u8, u64, u32, u64);

pub type Assignment = (u64, u64, u32, u64, String, serde_json::Value);

pub type Eval = (u64, u64, u32, u64, String);

pub const RAISED: u64 = 1;
pub const UNCAUGHT: u64 = 2;
pub const USER_UNCAUGHT: u64 = 4;

pub const INTO: u8 = 0;
pub const OVER: u8 = 1;
pub const OUT: u8 = 2;
pub const BACK: u8 = 3;
pub const NATIVE_INTO: u8 = 4;
pub const NATIVE_OVER: u8 = 5;
pub const NATIVE_OUT: u8 = 6;

const _: () = assert!(RAISED.is_power_of_two(), "the raised filter is one bit");
const _: () = assert!(UNCAUGHT.is_power_of_two(), "the uncaught filter is one bit");
const _: () = assert!(
    USER_UNCAUGHT.is_power_of_two(),
    "the user-uncaught filter is one bit"
);
const _: () = assert!(RAISED != UNCAUGHT, "the exception filters' bits differ");
const _: () = assert!(
    INTO != OVER && INTO != OUT && INTO != BACK && OVER != OUT && OVER != BACK && OUT != BACK,
    "the step kinds' numbers differ"
);

pub fn script(
    library: &str,
    generation: u64,
    probes: &[Probe<'_>],
    step: Option<Step>,
    exceptions: u64,
) -> Result<String, serde_json::Error> {
    script_with_filter(library, generation, probes, step, exceptions, None)
}

pub fn script_with_filter(
    library: &str,
    generation: u64,
    probes: &[Probe<'_>],
    step: Option<Step>,
    exceptions: u64,
    raised_filter: Option<&str>,
) -> Result<String, serde_json::Error> {
    debug_assert!(
        exceptions & !(RAISED | UNCAUGHT | USER_UNCAUGHT) == 0,
        "generation {generation}'s script stops at exceptions {exceptions:#b}, which no filter is"
    );
    debug_assert!(
        step.is_none_or(|(_, kind, ..)| matches!(
            kind,
            INTO | OVER | OUT | BACK | NATIVE_INTO | NATIVE_OVER | NATIVE_OUT
        )),
        "generation {generation}'s script steps by kind {:?}, which the agent has not",
        step.map(|(_, kind, ..)| kind)
    );
    debug_assert!(
        step.is_none_or(|(number, ..)| number != 0),
        "generation {generation}'s script steps under number 0, which the hook reserves"
    );
    debug_assert!(
        probes.iter().all(|&(_, _, number, ..)| number != 0),
        "generation {generation}'s script has a probe numbered 0, which the hook reserves"
    );
    let library = serde_json::to_string(library)?;
    let probes_json = serde_json::to_string(&serde_json::to_string(probes)?)?;
    let step = step.map_or_else(
        || Ok("None".to_owned()),
        |step| serde_json::to_string(&step),
    )?;
    let exc_expr = match raised_filter {
        Some(filter) => {
            let encoded = serde_json::to_string(&serde_json::to_string(&(exceptions, filter))?)?;
            format!("__import__('json').loads({encoded})")
        }
        None => exceptions.to_string(),
    };

    Ok(format!(
        "__microscope_library = {library}\n\
         __microscope_generation = {generation}\n\
         __microscope_probes = __import__('json').loads({probes_json})\n\
         __microscope_step = {step}\n\
         __microscope_exceptions = {exc_expr}\n{}",
        bootstrap()?
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Report {
    Armed {
        generation: u64,
    },
    Breakpoint {
        number: u64,
    },
    Breakpoints {
        count: usize,
        address: u64,
    },
    StepEnded {
        number: u64,
    },
    StepLost {
        number: u64,
        reason: StepLoss,
    },
    StepCalls {
        number: u64,
        callable: u64,
    },
    Exception {
        bit: u64,
        address: u64,
    },
    Failed {
        generation: u64,
        failure: Failure,
    },
    Assigned {
        number: u64,
        failure: Option<AssignmentFailure>,
    },
    Evaluated {
        len: usize,
        address: u64,
    },
    StepReturned {
        len: usize,
        address: u64,
    },
    LogBatch {
        len: usize,
        address: u64,
    },
    ManagedHits {
        len: usize,
        address: u64,
    },
    Bindings {
        len: usize,
        address: u64,
    },
    Paused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignmentFailure {
    Frame,
    Object,
    Refused,
}

impl AssignmentFailure {
    pub const fn description(self) -> &'static str {
        match self {
            Self::Frame => "the frame is no longer where microscope found it",
            Self::Object => "no name of the frame finds the value's object any more",
            Self::Refused => "the interpreter refused to store the value",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepLoss {
    Frame,
    Late,
}

impl StepLoss {
    pub const fn description(self) -> &'static str {
        match self {
            Self::Frame => "the stepping frame is not where microscope found it",
            Self::Late => "the stepping thread ran on before the step began",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    ToolExhausted,
    Configuration,
    Cleanup,
    Initialization,
    Reentry,
    Interrupted,
}

impl Failure {
    pub const fn description(self) -> &'static str {
        match self {
            Self::ToolExhausted => "all sys.monitoring tool IDs are in use",
            Self::Configuration => {
                "a monitoring callback or configuration failed; the agent is disarmed"
            }
            Self::Cleanup => "monitoring cleanup failed; its previous state is unconfirmed",
            Self::Initialization => {
                "agent initialization failed; any previous installation is unconfirmed"
            }
            Self::Reentry => {
                "user code reentered agent configuration; monitoring coverage is unconfirmed and the agent is disarmed"
            }
            Self::Interrupted => {
                "an exception interrupted the agent; the interruption is preserved and the agent is disarmed"
            }
        }
    }
}

pub const MAX_HITS: u64 = 4096;
pub const MAX_REPORT_BYTES: u64 = 256 * 1024;

const _: () = assert!(MAX_HITS >= 2, "a report of several hits can carry two");
const _: () = assert!(
    MAX_HITS <= usize::MAX as u64,
    "a report's count of hits fits a usize"
);

pub fn decode(event: u64, number: u64, argument: u64) -> Result<Report, std::sync::Arc<str>> {
    match (event, number, argument) {
        (0, generation, 0..=6) => Ok(Report::Armed { generation }),
        (1, number, 0) if number != 0 => Ok(Report::Breakpoint { number }),
        (1, count @ 2..=MAX_HITS, address) if address != 0 => Ok(Report::Breakpoints {
            count: usize::try_from(count).unwrap_or(usize::MAX),
            address,
        }),
        (2, number, 0) if number != 0 => Ok(Report::StepEnded { number }),
        (2, number, reason @ 1..=2) if number != 0 => Ok(Report::StepLost {
            number,
            reason: if reason == 1 {
                StepLoss::Frame
            } else {
                StepLoss::Late
            },
        }),
        (4, bit @ (RAISED | UNCAUGHT | USER_UNCAUGHT), address) if address != 0 => {
            Ok(Report::Exception { bit, address })
        }
        (5, number, callable) if number != 0 && callable != 0 => {
            Ok(Report::StepCalls { number, callable })
        }
        (6, number, status @ 0..=3) if number != 0 => Ok(Report::Assigned {
            number,
            failure: match status {
                0 => None,
                1 => Some(AssignmentFailure::Frame),
                2 => Some(AssignmentFailure::Object),
                _ => Some(AssignmentFailure::Refused),
            },
        }),
        (3, generation, 1..=6) => Ok(Report::Failed {
            generation,
            failure: match argument {
                1 => Failure::ToolExhausted,
                2 => Failure::Configuration,
                3 => Failure::Cleanup,
                4 => Failure::Initialization,
                5 => Failure::Reentry,
                _ => Failure::Interrupted,
            },
        }),
        (7, len @ 1..=MAX_REPORT_BYTES, address) if address != 0 => Ok(Report::Evaluated {
            len: usize::try_from(len).unwrap_or(usize::MAX),
            address,
        }),
        (8, len @ 1..=MAX_REPORT_BYTES, address) if address != 0 => Ok(Report::StepReturned {
            len: usize::try_from(len).unwrap_or(usize::MAX),
            address,
        }),
        (9, len @ 1..=MAX_REPORT_BYTES, address) if address != 0 => Ok(Report::LogBatch {
            len: usize::try_from(len).unwrap_or(usize::MAX),
            address,
        }),
        (10, len @ 1..=MAX_REPORT_BYTES, address) if address != 0 => Ok(Report::ManagedHits {
            len: usize::try_from(len).unwrap_or(usize::MAX),
            address,
        }),
        (11, len @ 1..=MAX_REPORT_BYTES, address) if address != 0 => Ok(Report::Bindings {
            len: usize::try_from(len).unwrap_or(usize::MAX),
            address,
        }),
        (12, 0, 0) => Ok(Report::Paused),
        _ => Err("invalid Python agent hook report".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::{Failure, Report, decode};

    #[test]
    fn a_whole_state_script_escapes_its_literals() {
        let library = "a\"\\\nb\u{1}\u{e9}'.so";
        let script = super::script(
            library,
            u64::MAX,
            &[(
                "LINE",
                1,
                42,
                "quoted\".py",
                7,
                "",
                Some("x == 1"),
                Some(("%", 2)),
                Some("hit {x}"),
                0,
            )],
            Some((5, super::OVER, 7, 2, 0x1000)),
            3,
        )
        .expect("serialize the complete state");
        let state = script
            .strip_suffix(&super::bootstrap().expect("the bootstrap"))
            .expect("the state comes before the bootstrap");

        let python = std::path::Path::new(
            &std::env::var_os("MICROSCOPE_CPYTHON")
                .expect("MICROSCOPE_CPYTHON names the interpreters; run tests in the dev shell"),
        )
        .join("3.14/python");
        let read = format!(
            "{state}import json\nprint(json.dumps([__microscope_library, \
             __microscope_generation, __microscope_probes, __microscope_step, \
             __microscope_exceptions]))"
        );
        let output = std::process::Command::new(python)
            .args(["-I", "-c", &read])
            .output()
            .expect("run the interpreter");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let read: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("the state as JSON");
        assert_eq!(
            read,
            serde_json::json!([
                library,
                u64::MAX,
                [[
                    "LINE",
                    1,
                    42,
                    "quoted\".py",
                    7,
                    "",
                    "x == 1",
                    ["%", 2],
                    "hit {x}",
                    0
                ]],
                [5, super::OVER, 7, 2, 0x1000],
                3
            ])
        );

        assert!(
            super::script("a.so", 1, &[], None, 0)
                .expect("serialize the state")
                .contains("__microscope_step = None\n")
        );
    }

    #[test]
    fn the_agent_numbers_assignments_as_the_runtime_does() {
        for (status, failure) in [
            (1, super::AssignmentFailure::Frame),
            (2, super::AssignmentFailure::Object),
            (3, super::AssignmentFailure::Refused),
        ] {
            assert_eq!(
                super::decode(6, 8, status),
                Ok(super::Report::Assigned {
                    number: 8,
                    failure: Some(failure)
                })
            );
        }
        assert!(super::decode(6, 8, 4).is_err());
        let assignment: super::Assignment = (
            1,
            2,
            0,
            3,
            "x".to_owned(),
            serde_json::json!(["int", "-12"]),
        );
        assert_eq!(
            serde_json::to_string(&assignment).ok().as_deref(),
            Some(r#"[1,2,0,3,"x",["int","-12"]]"#)
        );
    }

    #[test]
    fn only_the_agents_code_has_its_filename() {
        assert!(super::is_agent_filename(
            "<microscope agent /tmp/.microscope-1/hook.so>"
        ));
        for filename in [
            "<string>",
            "/srv/app.py",
            "<microscope agent /tmp/hook.so",
            "microscope agent /tmp/hook.so>",
            "/srv/<microscope agent x>.py",
        ] {
            assert!(!super::is_agent_filename(filename), "{filename}");
        }
    }

    #[test]
    fn only_a_script_the_debugger_wrote_is_its_scripts() {
        let directory = format!("{}{:032x}", super::SCRIPT_DIRECTORY_PREFIX, u128::MAX / 3);
        for generation in [1, 42, u64::MAX] {
            let name = super::script_name(generation);
            assert!(super::is_script_filename(&format!(
                "/tmp/{directory}/{name}"
            )));
        }
        for filename in [
            format!("/tmp/{directory}/agent-.py"),
            format!("/tmp/{directory}/agent-1.pyc"),
            format!("/tmp/{directory}/app.py"),
            format!("/srv/{directory}/agent-1.py"),
            format!("/tmp/{directory}x/agent-1.py"),
            format!("/tmp/{}/agent-1.py", &directory[..directory.len() - 1]),
            format!("/tmp/{}/agent-1.py", directory.to_uppercase()),
            "/tmp/.microscope-python-0123abcd/agent-1.py".to_owned(),
            "agent-1.py".to_owned(),
        ] {
            assert!(!super::is_script_filename(&filename), "{filename}");
        }
    }

    #[test]
    fn only_a_launch_bootstraps_sitecustomize_is_the_bootstraps() {
        assert!(super::is_bootstrap_filename(
            "/tmp/.microscope-python-0123abcd/sitecustomize.py"
        ));
        for filename in [
            "/srv/sitecustomize.py",
            "/tmp/.microscope-python-0123abcd/app.py",
            "/tmp/.microscope-python-0123abcd/sitecustomize.pyc",
            "sitecustomize.py",
            "/srv/.microscope-python-x/lib/sitecustomize.py",
        ] {
            assert!(!super::is_bootstrap_filename(filename), "{filename}");
        }
    }

    #[test]
    fn reports_are_exact_and_malformed_reports_are_visible() {
        assert_eq!(decode(0, 7, 6), Ok(Report::Armed { generation: 7 }));
        assert_eq!(decode(1, 42, 0), Ok(Report::Breakpoint { number: 42 }));
        assert_eq!(
            decode(1, 2, 0x1000),
            Ok(Report::Breakpoints {
                count: 2,
                address: 0x1000
            })
        );
        assert_eq!(
            decode(1, super::MAX_HITS, 0x1000),
            Ok(Report::Breakpoints {
                count: 4096,
                address: 0x1000
            })
        );
        assert_eq!(decode(2, 43, 0), Ok(Report::StepEnded { number: 43 }));
        assert_eq!(
            decode(2, 43, 1),
            Ok(Report::StepLost {
                number: 43,
                reason: super::StepLoss::Frame
            })
        );
        assert_eq!(
            decode(2, 43, 2),
            Ok(Report::StepLost {
                number: 43,
                reason: super::StepLoss::Late
            })
        );
        for bit in [super::RAISED, super::UNCAUGHT] {
            assert_eq!(
                decode(4, bit, 0x1000),
                Ok(Report::Exception {
                    bit,
                    address: 0x1000
                })
            );
        }
        for (argument, failure) in [
            (1, Failure::ToolExhausted),
            (2, Failure::Configuration),
            (3, Failure::Cleanup),
            (4, Failure::Initialization),
            (5, Failure::Reentry),
            (6, Failure::Interrupted),
        ] {
            assert_eq!(
                decode(3, 7, argument),
                Ok(Report::Failed {
                    generation: 7,
                    failure
                })
            );
            assert!(!failure.description().is_empty());
        }
        for (event, number, argument) in [
            (0, 1, 7),
            (1, 0, 0),
            (1, 1, 1),
            (1, 0, 0x1000),
            (1, super::MAX_HITS + 1, 0x1000),
            (2, 0, 0),
            (2, 0, 1),
            (2, 1, 3),
            (3, 1, 0),
            (3, 1, 7),
            (4, 0, 0x1000),
            (4, 3, 0x1000),
            (4, 1, 0),
            (5, 0, 0x7000),
            (5, 3, 0),
            (u64::MAX, 1, 0),
        ] {
            assert!(decode(event, number, argument).is_err());
        }
    }

    const FD_SETSIZE_DRIVER: &str = r#"
import os, resource, sys, threading, _thread

if sys.version_info < (3, 12):
    print("SKIP_OLD_PYTHON")
    sys.exit(0)

soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
if soft < 2048:
    resource.setrlimit(resource.RLIMIT_NOFILE, (min(2048, hard), hard))

# Open > 1024 dummy FDs so all subsequent pipes have fd >= 1024 (above FD_SETSIZE).
dummies = [os.open(os.devnull, os.O_RDONLY) for _ in range(1050)]
try:
    # 1. Verify agent.py _command_loop works with wake_fd & stop_r >= 1024 and runs _on_debugger_gone on fatal exit.
    ns = {'__name__': '__microscope_test__', '_bootstrap_lock': _thread.allocate_lock()}
    with open(sys.argv[1], 'rb') as f:
        exec(compile(f.read(), sys.argv[1], 'exec'), ns)

    wake_r, wake_w = os.pipe()
    stop_r, stop_w = os.pipe()
    assert wake_r >= 1024 and stop_r >= 1024, (wake_r, stop_r)
    os.set_blocking(wake_r, False)
    os.set_blocking(stop_r, False)

    got_wake = threading.Event()
    got_gone = threading.Event()
    received = []
    ns['_handle_wake_bytes'] = lambda owner, data: (received.append(data), got_wake.set())
    ns['_on_debugger_gone'] = lambda owner: got_gone.set()

    done = _thread.allocate_lock()
    done.acquire()
    started = _thread.allocate_lock()
    started.acquire()
    _thread.start_new_thread(ns['_command_loop'], (wake_r, stop_r, 'owner', done, started))
    started.acquire()

    os.write(wake_w, b'hi')
    assert got_wake.wait(2.0), "agent _command_loop died or missed wake on fd >= 1024"
    assert received == [b'hi'], received

    os.close(wake_w)
    assert got_gone.wait(2.0), "agent _command_loop did not call _on_debugger_gone on EOF"
    done.acquire()
    os.close(wake_r)
    os.close(stop_r)
    os.close(stop_w)

    # Fatal _wait_readable error must also invoke _on_debugger_gone.
    got_fatal = threading.Event()
    ns['_on_debugger_gone'] = lambda owner: got_fatal.set()
    orig_wait = ns['_wait_readable']
    def fail_wait(fds, timeout_ms):
        raise ValueError("simulated poll failure")
    ns['_wait_readable'] = fail_wait
    wake_r2, wake_w2 = os.pipe()
    stop_r2, stop_w2 = os.pipe()
    done2 = _thread.allocate_lock()
    done2.acquire()
    started2 = _thread.allocate_lock()
    started2.acquire()
    _thread.start_new_thread(ns['_command_loop'], (wake_r2, stop_r2, 'owner', done2, started2))
    started2.acquire()
    assert got_fatal.wait(2.0), "agent _command_loop must call _on_debugger_gone on fatal exit"
    done2.acquire()
    ns['_wait_readable'] = orig_wait
    for fd in (wake_r2, wake_w2, stop_r2, stop_w2):
        os.close(fd)

    # 2. Verify launch.py waiting() + watch_agent() survive channel/agent_fd/stop_r >= 1024.
    launch_dir = os.path.dirname(sys.argv[2])
    fifo = os.path.join(launch_dir, 'wake')
    os.mkfifo(fifo, 0o600)
    with open(os.path.join(launch_dir, 'pid'), 'wb') as f:
        f.write(str(os.getpid()).encode())
    fifo_w = os.open(fifo, os.O_RDWR | os.O_NONBLOCK)
    os.environ['MICROSCOPE_PYTHON_WAKE'] = fifo
    os.environ['MICROSCOPE_PYTHON_FOLLOW'] = '1'
    lns = {'__file__': sys.argv[2], '__name__': 'sitecustomize'}
    orig_vi = sys.version_info
    try:
        from collections import namedtuple
        _VI = namedtuple('version_info', 'major minor micro releaselevel serial')
        sys.version_info = _VI(3, 13, 0, 'final', 0)
        with open(sys.argv[2], 'rb') as f:
            exec(compile(f.read(), sys.argv[2], 'exec'), lns)
    finally:
        sys.version_info = orig_vi

    boot = sys.modules.get('_microscope_bootstrap')
    assert boot is not None, "launch.py did not initialize _microscope_bootstrap"
    agent_r, agent_w = os.pipe()
    assert agent_r >= 1024, agent_r
    os.set_blocking(agent_r, False)
    boot_wake = threading.Event()
    boot_eof = threading.Event()
    boot_data = []
    boot.watch_agent(agent_r, lambda d: (boot_data.append(d), boot_wake.set()), lambda: boot_eof.set())
    os.write(agent_w, b'go')
    assert boot_wake.wait(2.0), "launch.py waiter died or missed wake on fd >= 1024"
    assert boot_data == [b'go'], boot_data
    os.close(agent_w)
    assert boot_eof.wait(2.0), "launch.py waiter did not invoke on_eof"
    os.close(agent_r)
    os.close(fifo_w)
    print("FD_SETSIZE_OK")
finally:
    for fd in dummies:
        try:
            os.close(fd)
        except OSError:
            pass
"#;

    #[test]
    fn command_loop_and_launch_waiter_survive_fds_above_1024() {
        let dir =
            std::env::temp_dir().join(format!("microscope-py-fdsetsize-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let agent_path = dir.join("agent.py");
        let launch_path = dir.join("sitecustomize.py");
        std::fs::write(&agent_path, super::SOURCE).expect("write agent.py");
        std::fs::write(&launch_path, crate::LAUNCH_SCRIPT).expect("write launch.py");

        let output = std::process::Command::new("python3")
            .args(["-I", "-B", "-c", FD_SETSIZE_DRIVER])
            .arg(&agent_path)
            .arg(&launch_path)
            .output()
            .expect("invoke python3 for FD_SETSIZE regression test");
        let _ = std::fs::remove_dir_all(&dir);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "python3 FD_SETSIZE test failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
            output.status
        );
        assert!(
            stdout.contains("FD_SETSIZE_OK"),
            "expected FD_SETSIZE_OK (check python3 >= 3.12 in dev shell), got stdout={stdout:?} stderr={stderr:?}"
        );
    }
}
