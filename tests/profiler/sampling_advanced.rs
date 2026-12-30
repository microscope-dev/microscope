use crate::sampling::calls_of;
use crate::support;

use std::io::Write as _;
use std::os::unix::process::ExitStatusExt as _;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use microscope::profiler::{
    Attachment, Cuts, MarkerKind, ProbeSelection, Profile, RecordError, RecordOptions,
    SMALL_STACK_COPY, SampledStack, Save, StackCopy, StackEnding, Watch, ZONE_BEGAN_UNSEEN,
    ZONE_ENDED_UNSEEN, record, record_attached, record_watched,
};
use nix::sys::time::TimeValLike as _;
use support::Scenario;
use support::profile::Snapshotting;

#[test]
fn a_watched_recording_publishes_as_it_goes_and_stops_when_asked() {
    let stop = Arc::new(AtomicBool::new(false));
    let (published, snapshots) = std::sync::mpsc::channel();
    let recording = std::thread::spawn({
        let stop = Arc::clone(&stop);
        move || {
            let mut command = Command::new(Scenario::fixture("spin"));
            command.stdout(Stdio::null());
            record_watched(
                command,
                &RecordOptions::default(),
                &mut Watch {
                    every: std::time::Duration::ZERO,
                    publish: &mut |profile| {
                        let pid = profile.setting("pid").map(str::to_owned);
                        let _ = published.send((profile.samples(), pid));
                    },
                    stop: &stop,
                    save: None,
                },
            )
        }
    });

    let deadline = support::DEADLINE;
    let (first, pid) = snapshots.recv_timeout(deadline).expect("the first profile");
    assert_eq!(first, 0);
    let pid = pid.expect("the program's pid");
    let mut seen = 0;
    while seen == 0 {
        seen = snapshots
            .recv_timeout(deadline)
            .expect("a profile with samples")
            .0;
    }

    stop.store(true, Ordering::Relaxed);
    let recording = recording.join().expect("the recording").expect("record");
    assert_eq!(
        recording.status.signal(),
        Some(15),
        "{:?}",
        recording.status
    );
    assert!(recording.profile.samples() >= seen);
    assert!(
        !std::path::Path::new(&format!("/proc/{pid}")).exists(),
        "the program is gone"
    );
}

#[test]
fn a_threads_time_off_its_cpu_is_each_sleep_and_each_preemption() {
    let mut command = Command::new(Scenario::fixture("c-profile-o0"));
    command
        .arg("offcpu")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let options = RecordOptions {
        stack: StackCopy::Bytes(SMALL_STACK_COPY),
        ..RecordOptions::default()
    };

    let recording = record(command, &options).expect("record");
    assert!(recording.status.success(), "{}", recording.status);
    let profile = &recording.profile;
    support::profile::assert_loss_explained(profile);
    let named = |name: &str| -> Vec<u32> {
        profile
            .threads()
            .iter()
            .filter(|thread| thread.name.as_deref() == Some(name))
            .map(|thread| thread.tid)
            .collect()
    };

    let (sleeper, spinners) = (named("sleeper"), named("spinner"));
    assert_eq!(
        (sleeper.len(), spinners.len()),
        (1, 2),
        "{:?}",
        profile.threads()
    );
    let intervals = profile.off_cpu();

    let naps = intervals
        .iter()
        .filter(|interval| {
            interval.tid == sleeper[0] && !interval.preempted && interval.duration >= 19_000_000
        })
        .count();
    if profile.lost_records() == 0 {
        assert!(naps >= 5, "{naps} naps of the sleeper's 5: {intervals:?}");
        for spinner in spinners {
            assert!(
                intervals
                    .iter()
                    .any(|interval| interval.tid == spinner && interval.preempted),
                "spinner {spinner} was never preempted: {intervals:?}"
            );
        }
    }

    let stacks = profile.stacks();

    for interval in &intervals {
        let end = interval.time + i64::try_from(interval.duration).expect("short");
        let inside = stacks.iter().find(|stack| {
            stack.tid == interval.tid && stack.time > interval.time && stack.time < end
        });
        assert!(
            inside.is_none(),
            "{inside:?} was sampled during {interval:?}"
        );
    }

    for pair in intervals.windows(2) {
        if pair[0].tid == pair[1].tid {
            let end = pair[0].time + i64::try_from(pair[0].duration).expect("short");
            assert!(end <= pair[1].time, "{pair:?} overlap");
        }
    }
}

fn on_stacks(profile: &Profile) -> std::collections::BTreeSet<String> {
    profile
        .stacks()
        .into_iter()
        .flat_map(|stack| stack.functions)
        .collect()
}

fn assert_cpu_accounting(profile: &Profile) {
    let (start, end) = profile.span();
    assert!(start <= end, "{start}..{end}");
    support::profile::assert_loss_explained(profile);
    let (weight, counted, lost) = (
        profile.total_weight(),
        profile.counted(),
        profile.lost_samples(),
    );
    let error = if lost == 0 {
        weight.abs_diff(counted)
    } else {
        weight.saturating_sub(counted)
    };
    assert!(
        error < 20_000_000,
        "{start}..{end}: weight {weight} differs from counted {counted} by {error} ns, \
         with {lost} samples lost"
    );
}

#[test]
fn a_rolling_window_saves_on_a_trigger_and_keeps_only_its_last_span() {
    let (reader, mut writer) = std::io::pipe().expect("pipe");
    let mut command = Command::new(Scenario::fixture("c-profile-o0"));
    command
        .arg("phases")
        .stdin(reader)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let window = Duration::from_millis(100);
    let options = RecordOptions {
        cuts: Cuts::Window(window),
        stack: StackCopy::Bytes(SMALL_STACK_COPY),
        ..RecordOptions::default()
    };

    let (trigger, stop) = (AtomicBool::new(false), AtomicBool::new(false));
    let mut saved = Vec::new();
    let recording = record_watched(
        command,
        &options,
        &mut Watch {
            every: Duration::from_millis(20),
            publish: &mut |profile| {
                if on_stacks(&profile).contains("first") {
                    trigger.store(true, Ordering::Relaxed);
                }
            },
            stop: &stop,
            save: Some(Save {
                trigger: &trigger,
                to: &mut |profile| {
                    if saved.is_empty() {
                        writer.write_all(b"x").expect("release the program");
                    }

                    saved.push(profile);
                },
            }),
        },
    )
    .expect("record");
    assert!(recording.status.success(), "{}", recording.status);

    let (during, after) = (on_stacks(&saved[0]), on_stacks(&recording.profile));
    assert!(
        during.contains("first") && !during.contains("second"),
        "{during:?}"
    );
    assert!(
        after.contains("second") && !after.contains("first"),
        "{after:?}"
    );

    let profile = &recording.profile;
    let (start, end) = profile.span();
    let span = u64::try_from(end - start).expect("ordered");
    assert!(span >= u64::try_from(window.as_nanos()).expect("short"));
    assert!(profile.stacks().iter().all(|stack| stack.time >= start));

    assert!(
        profile.counted() > 0 && profile.counted() <= span + 50_000_000,
        "counted {} in {span}",
        profile.counted()
    );
    assert_cpu_accounting(profile);
}

fn helper_waits(profile: &Profile) -> bool {
    profile
        .off_cpu()
        .iter()
        .any(|interval| !interval.preempted && interval.tid != interval.pid)
}

#[test]
fn segments_tile_a_recording_and_read_back_as_one() {
    let process_cpu = || {
        nix::time::clock_gettime(nix::time::ClockId::CLOCK_PROCESS_CPUTIME_ID)
            .expect("process CPU clock")
            .num_nanoseconds()
    };
    let (reader, mut writer) = std::io::pipe().expect("pipe");
    let mut command = Command::new(Scenario::fixture("c-profile-o0"));
    command
        .arg("phases")
        .stdin(reader)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let options = RecordOptions {
        cuts: Cuts::Segments(Duration::from_millis(40)),
        stack: StackCopy::Bytes(SMALL_STACK_COPY),
        ..RecordOptions::default()
    };

    let (trigger, stop) = (AtomicBool::new(false), AtomicBool::new(false));
    let mut segments: Vec<Profile> = Vec::new();

    let mut blocked = None;
    let began = process_cpu();
    let recording = record_watched(
        command,
        &options,
        &mut Watch {
            every: Duration::MAX,
            publish: &mut |_| {},
            stop: &stop,
            save: Some(Save {
                trigger: &trigger,
                to: &mut |profile| {
                    if blocked.is_none() && helper_waits(&profile) {
                        blocked = Some(segments.len());
                    }

                    if blocked.is_some_and(|first| segments.len() == first + 3) {
                        writer.write_all(b"x").expect("release the program");
                    }

                    segments.push(profile);
                },
            }),
        },
    )
    .expect("record");
    let spent = u64::try_from(process_cpu() - began).expect("ordered CPU clock");
    assert!(recording.status.success(), "{}", recording.status);
    segments.push(recording.profile);
    assert!(segments.len() > 4, "{}", segments.len());

    let scratch = support::ScratchDir::new("profiler-segments");
    for (number, segment) in segments.iter().enumerate() {
        let (start, end) = segment.span();
        assert!(start < end, "segment {number} spans {start}..{end}");
        assert_cpu_accounting(segment);
        if let Some(next) = segments.get(number + 1) {
            assert_eq!(
                end,
                next.span().0,
                "segment {number} ends where the next starts"
            );
        }

        let last = number + 1 == segments.len();
        let within = |time: i64| start <= time && (time < end || last && time == end);
        assert!(segment.stacks().iter().all(|stack| within(stack.time)));
        assert!(segment.off_cpu().iter().all(|interval| {
            within(interval.time)
                && interval.time + i64::try_from(interval.duration).expect("short") <= end
        }));
        segment
            .write_segment(scratch.path(), Duration::from_hours(1))
            .expect("write the segment");
    }

    let first = blocked.expect("a segment saw the helper thread wait");
    assert!(segments[first..=first + 3].iter().all(helper_waits));

    let all = Profile::read(scratch.path())
        .expect("read the directory")
        .profile;

    let sum = |measure: fn(&Profile) -> u64| segments.iter().map(measure).sum::<u64>();
    assert_eq!(
        all.samples() as u64,
        sum(|profile| profile.samples() as u64)
    );
    assert_eq!(all.counted(), sum(Profile::counted));

    let recorder = sum(|profile| profile.recorder_cpu().0);
    assert!(recorder > 0 && recorder <= spent, "{recorder} / {spent}");
    assert_eq!(all.recorder_cpu().0, recorder);

    let off_cpu = |profile: &Profile| {
        profile
            .off_cpu()
            .iter()
            .map(|interval| interval.duration)
            .sum::<u64>()
    };

    assert_eq!(off_cpu(&all), sum(off_cpu));
    assert_eq!(
        all.span(),
        (segments[0].span().0, segments[segments.len() - 1].span().1)
    );

    let functions = on_stacks(&all);
    assert!(functions.contains("first"), "{functions:?}");
    assert!(functions.contains("second"), "{functions:?}");
}

#[test]
fn a_whole_recording_takes_a_save_asked_for_at_once_and_records_on() {
    save_asked_for_at_once(Cuts::Whole, "all", "off");
}

#[test]
fn a_window_takes_a_save_asked_for_at_once_and_records_on() {
    save_asked_for_at_once(
        Cuts::Window(Duration::from_secs(10)),
        "the last 10.000 s",
        "off",
    );
}

#[test]
fn segments_take_a_save_asked_for_at_once_and_record_on() {
    save_asked_for_at_once(
        Cuts::Segments(Duration::from_secs(10)),
        "all",
        "every 10.000 s",
    );
}

fn save_asked_for_at_once(cuts: Cuts, window: &str, segments: &str) {
    let (reader, mut writer) = std::io::pipe().expect("pipe");
    let mut command = Command::new(Scenario::fixture("c-profile-o0"));
    command
        .arg("phases")
        .stdin(reader)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let options = RecordOptions {
        cuts,
        stack: StackCopy::Bytes(SMALL_STACK_COPY),
        ..RecordOptions::default()
    };

    let (trigger, stop) = (AtomicBool::new(true), AtomicBool::new(false));
    let mut saved = Vec::new();
    let recording = record_watched(
        command,
        &options,
        &mut Watch {
            every: Duration::MAX,
            publish: &mut |_| {},
            stop: &stop,
            save: Some(Save {
                trigger: &trigger,
                to: &mut |profile| {
                    writer.write_all(b"x").expect("release the program");
                    saved.push(profile);
                },
            }),
        },
    )
    .expect("record");
    assert!(recording.status.success(), "{}", recording.status);

    let profile = &recording.profile;
    assert_eq!(profile.setting("window"), Some(window));
    assert_eq!(profile.setting("segments"), Some(segments));
    assert_eq!(saved.len(), 1);
    assert_cpu_accounting(&saved[0]);
    assert_cpu_accounting(profile);
    assert!(on_stacks(profile).contains("second"));

    assert!(!on_stacks(&saved[0]).contains("second"));

    let (early, all) = (saved[0].span(), profile.span());
    let times = |profile: &Profile| {
        profile
            .stacks()
            .iter()
            .map(|stack| stack.time)
            .collect::<std::collections::BTreeSet<_>>()
    };
    let (saved_times, all_times) = (times(&saved[0]), times(profile));
    if let Cuts::Segments(_) = cuts {
        assert_eq!(early.1, all.0, "the recording begins at the cut");
        assert!(all_times.iter().all(|&time| time >= all.0));
        assert!(
            saved_times.is_disjoint(&all_times),
            "a sample in both segments"
        );
    } else {
        // The immediate save can fire and release the program before `first`
        // runs long enough to be sampled, so only `second` (checked above) is
        // guaranteed to appear on stacks.
        assert!(early == (0, 0) || early.0 == all.0, "{early:?} {all:?}");
        assert!(
            saved_times.is_subset(&all_times),
            "the recording lost what it saved"
        );
    }
}

#[test]
fn a_segment_deletes_only_segments_older_than_kept() {
    let scratch = support::ScratchDir::new("profiler-keep");
    let old = scratch.path().join("0000000000000001.usprof");
    let other = scratch.path().join("notes.txt");
    std::fs::write(&old, b"").expect("an old segment");
    std::fs::write(&other, b"").expect("another file");
    let profile = Profile::of_stacks(
        "nanoseconds",
        &[(&[("main", "main.c", 1), ("work", "main.c", 2)], 3)],
    );

    let written = profile
        .write_segment(scratch.path(), Duration::from_hours(1))
        .expect("write the segment");

    assert!(!old.exists() && other.exists() && written.exists());

    let read = Profile::read(scratch.path())
        .expect("read the directory")
        .profile;
    assert_eq!(read.samples(), profile.samples());
}

#[test]
fn timed_cuts_keep_exact_function_counts_including_inherited_threads() {
    for segmented in [false, true] {
        let options = RecordOptions {
            cuts: if segmented {
                Cuts::Segments(Duration::from_millis(20))
            } else {
                Cuts::Window(Duration::from_secs(10))
            },
            ..calls_of("leaf")
        };
        let (reader, mut writer) = std::io::pipe().expect("pipe");
        let mut command = Command::new(Scenario::fixture("profile-attach-gcc-o0"));
        command.stdin(reader).stdout(Stdio::null());
        if !segmented {
            writer.write_all(b"\n").expect("release the program");
        }
        let (trigger, stop) = (AtomicBool::new(false), AtomicBool::new(false));
        let mut parts = Vec::new();
        let deadline = std::time::Instant::now() + support::released::READY_DEADLINE;
        let recording = record_watched(
            command,
            &options,
            &mut Watch {
                every: Duration::from_millis(20),
                publish: &mut |_| {
                    if std::time::Instant::now() >= deadline {
                        stop.store(true, Ordering::Relaxed);
                    }
                },
                stop: &stop,
                save: Some(Save {
                    trigger: &trigger,
                    to: &mut |profile| {
                        parts.push(profile);
                        if segmented && parts.len() == 2 {
                            writer.write_all(b"\n").expect("release after two cuts");
                        }
                    },
                }),
            },
        )
        .expect("record calls across cuts");
        assert!(recording.status.success());
        parts.push(recording.profile);
        assert_eq!(parts.iter().map(Profile::counted).sum::<u64>(), 9);
        assert_eq!(
            parts
                .iter()
                .map(|profile| profile.samples() as u64 + profile.lost_samples())
                .sum::<u64>(),
            9
        );
        if segmented {
            assert!(parts.len() > 2, "two cuts must precede the calls");
            for profile in &parts[..2] {
                assert_eq!(profile.counted(), 0);
                assert_eq!(profile.samples(), 0);
            }
        }
    }
}

fn attach_and_release(
    process: &mut support::ExternalProcess,
    options: &RecordOptions,
    stopping: bool,
) -> Result<Attachment, RecordError> {
    let pid = u32::try_from(process.process_id().get()).expect("a pid");
    let stop = std::sync::atomic::AtomicBool::new(false);
    let (attached, opened) = std::sync::mpsc::channel();

    std::thread::scope(|scope| {
        let recording = scope.spawn(|| {
            let attached = attached;
            let mut publish = |_| {
                let _ = attached.send(());
            };

            let mut watch = Watch {
                every: std::time::Duration::MAX,
                publish: &mut publish,
                stop: &stop,
                save: None,
            };

            record_attached(pid, options, &mut watch)
        });

        if opened.recv().is_ok() {
            if stopping {
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
            } else {
                process.release();
            }
        }

        recording.join().expect("the recording")
    })
}

#[test]
fn an_attach_follows_threads_that_began_before_it_and_after() {
    let scratch = support::ScratchDir::new("profiler-attach");
    for (variant, deleted) in [("gcc-o0", false), ("clang-o2-nofp", true)] {
        let mut program = Scenario::fixture(&format!("profile-attach-{variant}"));
        if deleted {
            let copy = scratch.path().join(variant);
            std::fs::copy(&program, &copy).expect("copy the program");
            program = copy;
        }

        let mut process = support::ExternalProcess::spawn(&program);
        if deleted {
            std::fs::remove_file(&program).expect("delete the program");
        }

        let attachment =
            attach_and_release(&mut process, &calls_of("leaf"), false).expect("attach");
        assert!(attachment.exited, "{variant}");
        assert!(process.wait().success(), "{variant}");
        let mut stacks: Vec<Vec<String>> = support::profile::accounted(&attachment.profile, 9)
            .into_iter()
            .map(|stack| {
                assert_eq!(stack.ending, StackEnding::Complete, "{variant}: {stack:?}");
                stack.functions
            })
            .collect();
        stacks.sort();

        let main = [
            "leaf",
            "middle",
            "outer",
            "main",
            "__libc_start_call_main",
            "__libc_start_main",
            "_start",
        ];
        let worker = [
            "leaf",
            "middle",
            "outer",
            "worker",
            "start_thread",
            "__GI___clone3",
        ];

        let profile = &attachment.profile;
        let mut threads = std::collections::BTreeMap::<u32, usize>::new();
        for stack in profile.stacks() {
            *threads.entry(stack.tid).or_default() += 1;
        }
        let context = format!(
            "{variant}: lost {}, throttled {}, samples by thread {threads:?}: {stacks:#?}",
            profile.lost_samples(),
            profile.throttles(),
        );
        let on = |shape: &[&str]| stacks.iter().filter(|stack| *stack == shape).count();
        assert_eq!(on(&main) + on(&worker), stacks.len(), "{context}");
        assert!(on(&main) <= 3 && on(&worker) <= 6, "{context}");
    }
}

#[test]
fn an_attach_reads_a_contained_programs_library_through_its_root() {
    let scratch = support::ScratchDir::new("profiler-container");
    let copy = scratch.path().join("libc.so.6");
    let mut process = support::ExternalProcess::spawn_command(
        Command::new("unshare")
            .args(["--user", "--map-root-user", "--mount", "sh", "-c"])
            .arg(concat!(
                r#"library=$(ldd "$2" | sed -n 's/.*libc\.so\.6 => \([^ ]*\).*/\1/p') && "#,
                r#"cp "$library" "$1" && mount --bind "$1" "$library" && exec "$2""#,
            ))
            .arg("sh")
            .arg(&copy)
            .arg(Scenario::fixture("profile-attach-gcc-o0")),
    );
    let maps = std::fs::read_to_string(format!("/proc/{}/maps", process.process_id().get()))
        .expect("the program's maps");

    let mapped = maps
        .lines()
        .find(|line| line.ends_with("/libc.so.6"))
        .expect("the program maps a C library")
        .split_whitespace()
        .collect::<Vec<_>>();

    let host = std::fs::metadata(mapped[5]).expect("the host's file at that path");
    assert_ne!(
        std::os::unix::fs::MetadataExt::ino(&host).to_string(),
        mapped[4],
        "the program maps the host's library"
    );

    let attachment = attach_and_release(&mut process, &calls_of("leaf"), false).expect("attach");
    assert!(process.wait().success());

    let mut stacks: Vec<Vec<String>> = support::profile::accounted(&attachment.profile, 9)
        .into_iter()
        .map(|stack| {
            assert_eq!(stack.ending, StackEnding::Complete, "{stack:?}");
            stack.functions
        })
        .collect();
    stacks.sort();
    stacks.dedup();

    let named =
        |names: &[&str]| -> Vec<String> { names.iter().map(|name| (*name).to_owned()).collect() };

    let shapes = [
        named(&[
            "leaf",
            "middle",
            "outer",
            "main",
            "__libc_start_call_main",
            "__libc_start_main",
            "_start",
        ]),
        named(&[
            "leaf",
            "middle",
            "outer",
            "worker",
            "start_thread",
            "__GI___clone3",
        ]),
    ];
    assert!(
        stacks.iter().all(|stack| shapes.contains(stack)),
        "{stacks:#?}"
    );
}

#[test]
fn an_attach_follows_child_processes_that_began_before_it() {
    let mut process = support::ExternalProcess::spawn_args(
        &Scenario::fixture("c-profile-o0"),
        &["attach-children"],
    );
    let parent = u32::try_from(process.process_id().get()).expect("a pid");

    let attachment = attach_and_release(&mut process, &calls_of("leaf"), false).expect("attach");
    assert!(attachment.exited);
    assert!(process.wait().success());

    let mut processes = std::collections::BTreeMap::<u32, usize>::new();
    for stack in attachment.profile.stacks() {
        *processes.entry(stack.pid).or_default() += 1;
    }
    assert_eq!(processes.len(), 2, "{processes:?}");
    assert!(processes.contains_key(&parent), "{processes:?}");
    assert!(processes.values().all(|&calls| calls <= 3), "{processes:?}");
}

#[test]
fn an_attach_past_its_event_budget_is_refused_with_the_count() {
    let mut process = support::ExternalProcess::spawn(&Scenario::fixture("profile-attach-gcc-o0"));
    let options = RecordOptions {
        max_events: 1,
        ..RecordOptions::default()
    };

    let error = attach_and_release(&mut process, &options, false).expect_err("over budget");
    let message = error.to_string();
    assert!(message.contains("more than the budget of 1"), "{message}");

    process.release();
    assert!(process.wait().success());
}

#[test]
fn a_stopped_attach_leaves_its_program_running() {
    let mut process = support::ExternalProcess::spawn(&Scenario::fixture("profile-attach-gcc-o0"));
    let attachment = attach_and_release(&mut process, &calls_of("leaf"), true).expect("attach");
    assert!(!attachment.exited);

    assert_eq!(attachment.profile.samples(), 0);
    process.release();
    assert!(process.wait().success());
}

#[test]
fn task_snapshots_find_each_goroutine_where_it_waits_or_runs() {
    let mut labeled = None;
    let recording = snapshot_until(
        Command::new(Scenario::fixture("profile-go-waits")),
        false,
        |profile| {
            let found = receiving(profile).len();
            if labeled.is_none() && spins_labeled(profile) {
                labeled = Some(found);
            }

            labeled.is_some_and(|seen| found >= 2.max(seen + 1))
        },
    );

    let profile = &recording;
    let (taken, paused, failed) = profile.task_snapshots();
    assert!(
        taken >= 2 && paused > 0 && failed == 0,
        "{taken} {paused} {failed}"
    );
    assert!(receiving(profile).len() >= 2, "{:#?}", profile.task_waits());
    assert_receivers_wait(profile);

    let gaps = profile.gaps();
    let inside = |time: i64| gaps.iter().any(|(start, end)| *start < time && time < *end);
    if let Some(stack) = profile.stacks().iter().find(|stack| inside(stack.time)) {
        panic!("{stack:?} was sampled in a snapshot's pause: {gaps:?}");
    }

    let found = receiving(profile);
    let (first, last) = (found[0], found[found.len() - 1]);
    let spun: Vec<SampledStack> = profile
        .stacks()
        .into_iter()
        .filter(|stack| {
            first < stack.time
                && stack.time < last
                && stack
                    .functions
                    .iter()
                    .any(|function| function == "main.spin")
        })
        .collect();
    let (spinner, running) = spinner_of(&spun);

    let receivers: Vec<u64> = profile
        .task_waits()
        .iter()
        .filter(|wait| {
            wait.functions
                .iter()
                .any(|function| function == "main.receive")
        })
        .map(|wait| wait.task)
        .collect();
    assert!(!receivers.contains(&spinner), "{spinner} {receivers:?}");

    let task = profile
        .tasks()
        .into_iter()
        .find(|task| task.number == spinner)
        .expect("the spinner's row");
    assert_eq!(task.labels, [("phase".to_owned(), "spin".to_owned())]);
    assert!(profile.task_samples() >= running as u64);
}

fn spinner_of(spun: &[SampledStack]) -> (u64, usize) {
    let own_code = |stack: &&SampledStack| {
        stack
            .functions
            .iter()
            .take_while(|function| *function != "main.spin")
            .all(|function| !function.starts_with("runtime."))
    };

    let running: Vec<&SampledStack> = spun.iter().filter(own_code).collect();
    assert!(!running.is_empty(), "{spun:?}");
    let spinner = running[0].task.expect("the spinner's task");
    assert!(
        running.iter().all(|stack| stack.task == Some(spinner)),
        "{running:?}"
    );
    assert!(
        spun.iter()
            .all(|stack| stack.task.is_none_or(|task| task == spinner)),
        "{spun:?}"
    );
    (spinner, running.len())
}

#[test]
fn samples_of_the_runtime_on_a_goroutines_thread_name_no_task() {
    let sample = |time, preempted: bool, task| SampledStack {
        pid: 1,
        tid: 2,
        time,
        weight: 1_001_001,
        functions: [
            &["runtime.sigtramp", "runtime.sigreturn__sigaction"][..usize::from(preempted) * 2],
            &[
                "sync/atomic.(*Bool).Load",
                "main.spin",
                "main.main.gowrap2",
                "runtime.goexit",
            ],
        ]
        .concat()
        .into_iter()
        .map(str::to_owned)
        .collect(),
        ending: StackEnding::Complete,
        task,
    };

    let mut spun: Vec<SampledStack> = (0..9).map(|time| sample(time, false, Some(22))).collect();
    spun.insert(3, sample(3, true, None));
    assert_eq!(spinner_of(&spun), (22, 9));

    let mut other = spun.clone();
    other[3].task = Some(7);
    assert!(std::panic::catch_unwind(|| spinner_of(&other)).is_err());

    let mut unnamed = spun.clone();
    unnamed[4].task = None;
    assert!(std::panic::catch_unwind(|| spinner_of(&unnamed)).is_err());
}

fn assert_receivers_wait(profile: &Profile) {
    for wait in profile.task_waits() {
        if wait
            .functions
            .iter()
            .any(|function| function == "main.receive")
        {
            assert_eq!(wait.state, "chan receive", "{wait:?}");
            let ends = (wait.functions.first(), wait.functions.last());
            assert_eq!(
                ends,
                (
                    Some(&"runtime.gopark".into()),
                    Some(&"runtime.goexit".into())
                ),
                "{wait:?}"
            );
            assert!(wait.weight > 0, "{wait:?}");
            assert_eq!(wait.ending, StackEnding::Complete, "{wait:?}");
        }
    }
}

#[test]
fn live_task_snapshots_find_goroutines_waiting_without_a_pause() {
    let profile = snapshot_until(
        Command::new(Scenario::fixture("profile-go-waits")),
        true,
        |profile| receiving(profile).len() >= 2,
    );
    let (taken, paused, failed) = profile.task_snapshots();
    assert!(
        taken >= 2 && paused == 0 && failed == 0,
        "{taken} {paused} {failed}: {:?}",
        profile.task_snapshot_problems()
    );
    assert!(profile.gaps().is_empty(), "{:?}", profile.gaps());
    assert_eq!(profile.live_snapshots().0, taken);
    assert_receivers_wait(&profile);
}

#[test]
fn live_task_snapshots_read_a_runtime_in_a_library() {
    let waiting = |profile: &Profile| {
        profile.task_waits().iter().any(|wait| {
            wait.functions
                .iter()
                .any(|function| function == "main.waiting")
        })
    };

    let profile = snapshot_until(Command::new(Scenario::fixture("go-host")), true, waiting);
    let (taken, paused, failed) = profile.task_snapshots();
    assert!(
        paused == 0 && failed == 0,
        "{taken} {paused} {failed}: {:?}",
        profile.task_snapshot_problems()
    );

    assert_eq!(profile.live_snapshots().0, taken);
    assert!(
        waiting(&profile),
        "no live snapshot found the library's goroutine: {:?}",
        profile.task_snapshot_problems()
    );
}

#[test]
fn a_program_that_exits_around_a_snapshot_keeps_its_status() {
    let options = Snapshotting::Stopped(Duration::from_millis(1)).options();

    for _ in 0..10 {
        let (reader, mut writer) = std::io::pipe().expect("pipe");
        let mut command = support::python::command("3.15");
        command
            .args(["-I", "-c", "import sys; sys.stdin.readline()"])
            .stdin(reader);
        let stop = AtomicBool::new(false);
        let mut released = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let recording = record_watched(
            command,
            &options,
            &mut Watch {
                every: Duration::from_millis(5),
                publish: &mut |profile| {
                    let taken = profile.task_snapshots().0 > 0;
                    if !released && (taken || std::time::Instant::now() > deadline) {
                        writer.write_all(b"\n").expect("release the program");
                        released = true;
                    }
                },
                stop: &stop,
                save: None,
            },
        )
        .expect("record");
        assert_eq!(recording.status.code(), Some(0), "{}", recording.status);

        let (taken, _, failed) = recording.profile.task_snapshots();
        assert!(taken > 0, "no snapshot was taken");
        assert_eq!(
            failed,
            0,
            "{:?}",
            recording.profile.task_snapshot_problems()
        );
    }
}

fn snapshot_until(
    mut command: Command,
    live: bool,
    ready: impl FnMut(&Profile) -> bool,
) -> Profile {
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let options = if live {
        Snapshotting::Live(Duration::from_millis(50))
    } else {
        Snapshotting::Stopped(Duration::from_millis(50))
    }
    .options();

    let recording =
        support::released::record_released(command, &options, support::released::when(ready));
    assert!(recording.status.success(), "{}", recording.status);

    recording.profile
}

fn spins_labeled(profile: &Profile) -> bool {
    profile
        .tasks()
        .iter()
        .any(|task| task.labels == [("phase".to_owned(), "spin".to_owned())])
}

fn receiving(profile: &Profile) -> Vec<i64> {
    let mut found: std::collections::BTreeMap<i64, std::collections::BTreeSet<u64>> =
        std::collections::BTreeMap::new();
    for wait in profile.task_waits() {
        if wait
            .functions
            .iter()
            .any(|function| function == "main.receive")
        {
            found.entry(wait.time).or_default().insert(wait.task);
        }
    }

    found
        .into_iter()
        .filter(|(_, tasks)| tasks.len() == 3)
        .map(|(time, _)| time)
        .collect()
}

#[test]
fn task_snapshots_follow_a_tokio_tasks_awaits() {
    for live in [false, true] {
        follows_a_tokio_tasks_awaits(live);
    }
}

fn follows_a_tokio_tasks_awaits(live: bool) {
    let at_gate = |profile: &Profile| {
        profile
            .task_waits()
            .into_iter()
            .filter(|wait| {
                wait.functions
                    .iter()
                    .any(|function| function == "cancel::waiting")
            })
            .collect::<Vec<_>>()
    };

    let mut command = Command::new(Scenario::fixture("tokio-cancel-o0"));
    command.arg("hold");

    let profile = snapshot_until(command, live, |profile| !at_gate(profile).is_empty());
    let (taken, _, failed) = profile.task_snapshots();
    let (read_live, _, _) = profile.live_snapshots();
    assert_eq!(failed, 0, "{:?}", profile.task_snapshot_problems());
    assert_eq!(
        read_live,
        if live { taken } else { 0 },
        "a live recording never stops the program"
    );
    let waits = at_gate(&profile);
    assert!(!waits.is_empty());
    for wait in waits {
        assert_eq!(
            wait.functions,
            [
                "awaiting tokio::sync::oneshot::Receiver<u64>",
                "cancel::waiting",
                "cancel::alone",
            ],
            "{wait:?}"
        );
        assert_eq!(wait.ending, StackEnding::Complete, "{wait:?}");
        assert!(wait.weight > 0, "{wait:?}");
    }
}

fn record_probes(arguments: &[&str], options: &RecordOptions) -> (Profile, String) {
    let (mut reader, writer) = std::io::pipe().expect("pipe");
    let mut command = Command::new(Scenario::fixture("probes"));
    command.args(arguments).stdout(writer).stderr(Stdio::null());
    let recording = support::released::record_probed(command, options);
    let mut printed = String::new();
    std::io::Read::read_to_string(&mut reader, &mut printed).expect("read what it printed");

    (recording.profile, printed)
}

fn zone_depths(profile: &Profile, tid: u32) -> Vec<Vec<String>> {
    let mut depths: Vec<Vec<String>> = Vec::new();
    for zone in profile.zones().into_iter().filter(|zone| zone.tid == tid) {
        let depth = zone.depth as usize;
        depths.resize_with(depths.len().max(depth + 1), Vec::new);
        depths[depth].push(match zone.value {
            Some(value) => format!("{}={value}", zone.name),
            None => zone.name,
        });
    }

    depths
}

#[test]
fn instrumented_zones_nest_exactly_as_the_program_ran_them() {
    let (profile, _) = record_probes(&["zones"], &RecordOptions::default());
    let counts = profile.probe_counts();
    assert!(!counts.lost(), "{counts:?}");
    let zones = profile.zones();
    let tid = |name: &str| {
        zones
            .iter()
            .find(|zone| zone.name == name)
            .map(|zone| zone.tid)
            .expect("its zone")
    };

    assert_eq!(
        zone_depths(&profile, tid("outer")),
        [
            vec!["round=0", "round=1", "round=2"],
            vec!["outer"; 3],
            ["a", "b"].repeat(3),
            vec!["leaf"; 3],
        ]
    );
    assert_eq!(
        zone_depths(&profile, tid("work")),
        [vec!["work"], vec!["step"; 2]]
    );
    assert_ne!(tid("outer"), tid("work"));

    let (start, end) = profile.span();
    for zone in &zones {
        assert_eq!(zone.flags, 0, "{zone:?}");
        assert!(
            start <= zone.start && zone.end <= end,
            "{zone:?} beyond {start}..{end}"
        );
        if zone.depth > 0 {
            assert!(
                zones.iter().any(|parent| parent.tid == zone.tid
                    && parent.depth + 1 == zone.depth
                    && parent.start <= zone.start
                    && zone.end <= parent.end),
                "{zone:?} lies in no zone"
            );
        }
    }

    let plotted: Vec<f64> = profile.plots().iter().map(|plot| plot.value).collect();
    assert_eq!(plotted, [0.0, 1.0, 2.0]);
    let markers = profile.program_markers();
    let messages: Vec<&str> = markers
        .iter()
        .filter_map(|marker| marker.text.as_deref())
        .collect();

    assert_eq!(messages, ["round 0 of 3", "round 1 of 3", "round 2 of 3"]);

    let frames = markers
        .iter()
        .filter(|marker| marker.kind == MarkerKind::Frame && marker.name == "frame")
        .count();
    assert_eq!(frames, 3);

    assert!(markers.iter().all(|marker| marker.tid == tid("outer")));
}

#[test]
fn every_instrumentation_record_is_read_or_counted_lost() {
    let options = RecordOptions {
        off_cpu: false,
        ..RecordOptions::default()
    };

    let (profile, _) = record_probes(&["burst", "200000"], &options);
    let counts = profile.probe_counts();
    assert_eq!(counts.events + counts.overwritten, 400_000, "{counts:?}");
    assert_eq!(
        (counts.no_ring, counts.interrupted, counts.malformed),
        (0, 0, 0)
    );

    let zones = profile.zones();
    let ends: u64 = zones
        .iter()
        .map(|zone| {
            u64::from(zone.flags & ZONE_BEGAN_UNSEEN == 0)
                + u64::from(zone.flags & ZONE_ENDED_UNSEEN == 0)
        })
        .sum();
    assert_eq!(ends, counts.events, "{counts:?}");
    assert!(zones.iter().all(|zone| zone.name == "tick"));
}

#[test]
fn threads_that_come_and_go_each_keep_their_zones() {
    let options = RecordOptions {
        off_cpu: false,
        ..RecordOptions::default()
    };

    let (profile, _) = record_probes(&["churn", "2000"], &options);
    let counts = profile.probe_counts();
    let lives: Vec<_> = profile
        .zones()
        .into_iter()
        .filter(|zone| zone.name == "life")
        .collect();

    assert!(lives.iter().all(|zone| zone.flags == 0 && zone.depth == 0));
    let threads: std::collections::BTreeSet<u32> = lives.iter().map(|zone| zone.tid).collect();
    assert_eq!(threads.len(), lives.len());
    assert_eq!(lives.len() as u64 + counts.no_ring / 2, 2000, "{counts:?}");
    assert_eq!((counts.overwritten, counts.malformed), (0, 0));
}

#[test]
fn a_forked_child_writes_no_instrumentation() {
    let (profile, printed) = record_probes(&["fork"], &RecordOptions::default());
    assert_eq!(printed, "child listening: false\n");
    let zones = profile.zones();
    let names: Vec<&str> = zones.iter().map(|zone| zone.name.as_str()).collect();
    assert_eq!(names, ["parent"]);
    assert_eq!(zones[0].flags, 0);
    assert!(!profile.probe_counts().lost());
}

#[test]
fn a_program_that_executes_itself_is_listened_to_again() {
    let (profile, _) = record_probes(&["exec"], &RecordOptions::default());
    let zones = profile.zones();
    let names: Vec<&str> = zones.iter().map(|zone| zone.name.as_str()).collect();
    assert_eq!(names, ["after"]);
    assert_eq!(zones[0].flags, 0);
    assert!(!profile.probe_counts().lost());
}

#[test]
fn a_programs_trigger_saves_the_window() {
    let mut command = Command::new(Scenario::fixture("probes"));
    command
        .arg("zones")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let options = RecordOptions {
        cuts: Cuts::Window(Duration::from_secs(10)),
        ..RecordOptions::default()
    };

    let trigger = AtomicBool::new(false);
    let mut saved = Vec::new();
    let recording = support::released::record_released_saving(
        command,
        &options,
        support::released::each_read(),
        Some(Save {
            trigger: &trigger,
            to: &mut |profile| saved.push(profile),
        }),
    );
    assert!(recording.status.success(), "{}", recording.status);
    support::assert_probes_read(&recording.profile);
    assert_eq!(saved.len(), 1);
    let markers = saved[0].program_markers();
    let triggers: Vec<&str> = markers
        .iter()
        .filter(|marker| marker.kind == MarkerKind::Trigger)
        .map(|marker| marker.name.as_str())
        .collect();
    assert_eq!(triggers, ["done"]);

    let outer = saved[0]
        .zones()
        .into_iter()
        .filter(|zone| zone.name == "outer")
        .count();
    assert_eq!(outer, 3);
}

#[test]
fn a_recording_switches_on_only_the_sites_it_names() {
    let options = RecordOptions {
        probes: ProbeSelection::Named(vec!["outer".into(), "le*".into()]),
        ..RecordOptions::default()
    };

    let (profile, _) = record_probes(&["zones"], &options);
    let names: std::collections::BTreeSet<String> =
        profile.zones().into_iter().map(|zone| zone.name).collect();
    assert_eq!(names, ["leaf".to_owned(), "outer".to_owned()].into());
    assert!(profile.plots().is_empty() && profile.program_markers().is_empty());
}

#[test]
fn sites_a_program_defines_as_it_runs_are_recorded_as_selected() {
    let options = RecordOptions {
        probes: ProbeSelection::Named(vec!["dynamic.*".into()]),
        ..RecordOptions::default()
    };

    let (profile, _) = record_probes(&["defined"], &options);
    let counts = profile.probe_counts();
    assert!(!counts.lost(), "{counts:?}");
    let zones = profile.zones();
    assert!(
        zones.iter().all(|zone| zone.name == "dynamic.load"),
        "{zones:?}"
    );
    assert_eq!(zones.len(), 3, "{zones:?}");
    let plotted = profile
        .plots()
        .into_iter()
        .map(|plot| (plot.name, plot.value))
        .collect::<Vec<_>>();

    assert_eq!(
        plotted,
        [0.0, 1.0, 2.0].map(|value| ("dynamic.rows".to_owned(), value))
    );

    let said = profile
        .program_markers()
        .into_iter()
        .map(|marker| (marker.name, marker.text))
        .collect::<Vec<_>>();
    assert_eq!(
        said,
        [("dynamic.late".to_owned(), Some("defined late".to_owned()))]
    );
}

#[test]
fn attached_frame_pointer_detection_distinguishes_fp_on_and_dynamic_fp_off() {
    let musl_fp = Scenario::fixture("profile-stacks-musl");
    let clang_nofp = Scenario::fixture("profile-stacks-clang-o2-nofp");
    let dir = crate::support::ScratchDir::new("fp-attach");

    for (tag, binary, expected_bytes, expected_substr) in [
        (
            "attach_fp_on",
            &musl_fp,
            "512",
            "keeps the frame-pointer chain",
        ),
        (
            "attach_dyn_fp_off",
            &clang_nofp,
            "32768",
            "without keeping the frame-pointer chain",
        ),
    ] {
        let child = crate::support::Reaped(
            Command::new(binary)
                .arg("1000000000000")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn target for attach"),
        );
        let pid = child.0.id().to_string();
        let out = dir.path().join(format!("{tag}.usprof"));

        let record = Command::new(crate::support::microscope_bin())
            .args([
                "record",
                "--preset",
                "prod",
                "--duration",
                "300ms",
                "--syscalls",
                "off",
                "-p",
                &pid,
                "-o",
            ])
            .arg(&out)
            .output()
            .expect("run microscope record -p");

        drop(child);

        assert!(
            record.status.success(),
            "attach record ({tag}) failed: {}",
            String::from_utf8_lossy(&record.stderr)
        );

        let read = Profile::read(&out).expect("read attached capture");
        assert_eq!(
            read.profile.setting("stack bytes"),
            Some(expected_bytes),
            "{tag}"
        );
        let reason = read.profile.setting("stack copy").unwrap_or_default();
        assert!(
            reason.contains(expected_substr),
            "{tag}: expected stack copy reason containing {expected_substr:?}, got {reason:?}"
        );
    }
}

mod bpf {
    use super::*;
    use microscope::syscalls::TraceEvent;

    #[test]
    #[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
    fn go_cgo_samples_and_syscalls_unwind_across_g0_to_goroutine_callers() {
        let launcher = std::env::var_os("MICROSCOPE_BPF_LAUNCHER").expect("the BPF launcher");
        let dir = crate::support::ScratchDir::new("go-cgo-bpf");

        for fixture in ["cgo-go-omitfp", "cgo-go-pie"] {
            let out = dir.path().join(format!("{fixture}.usprof"));
            let output = Command::new(&launcher)
                .arg(crate::support::microscope_bin())
                .args([
                    "record",
                    "--preset",
                    "dev",
                    "--syscall-filter",
                    "trace=getppid",
                    "-o",
                ])
                .arg(&out)
                .arg("--")
                .arg(Scenario::fixture(fixture))
                .args(["spin", "60000"])
                .output()
                .expect("run microscope record through BPF launcher");

            assert!(
                output.status.success(),
                "{fixture} record failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );

            let profile = Profile::read(&out).expect("read recorded profile").profile;
            assert_eq!(profile.setting("stack reader"), Some("BPF"));

            let mut spin_samples = 0_usize;
            let mut unstitched = Vec::new();
            let mut cgo_truncations = Vec::new();
            for stack in profile.stacks() {
                let names = &stack.functions;
                if names.iter().any(|name| name.contains("asmcgocall"))
                    && matches!(&stack.ending, StackEnding::Truncated(reason) if reason.contains("stack switch"))
                {
                    cgo_truncations.push((stack.ending.clone(), names.clone()));
                    continue;
                }
                // The recorder shortens stack copies when it falls behind.
                let shortened = matches!(&stack.ending, StackEnding::Truncated(reason) if reason.starts_with("stack copy shortened"));
                if names.iter().any(|name| name == "spin_leaf") && !shortened {
                    spin_samples += 1;
                    if stack.ending == StackEnding::Complete
                        && names.iter().any(|name| name.contains("asmcgocall"))
                        && names.iter().any(|name| name == "main.runCgoWork")
                        && names.iter().any(|name| name == "main.main")
                        && names.iter().any(|name| name == "runtime.goexit")
                    {
                        continue;
                    }
                    unstitched.push((stack.ending.clone(), names.clone()));
                }
            }

            assert!(
                spin_samples > 0,
                "{fixture}: expected CPU samples in spin_leaf"
            );
            // A full ring loses the goroutine's stack, and counts it.
            assert!(
                cgo_truncations.len() as u64 <= profile.runtime_stacks_lost(),
                "{fixture}: {} stacks end at asmcgocall, and {} were lost: {cgo_truncations:?}",
                cgo_truncations.len(),
                profile.runtime_stacks_lost()
            );
            assert!(
                unstitched.is_empty(),
                "{fixture}: expected every spin_leaf sample ({spin_samples}) to unwind across asmcgocall to Go callers, {} did not: {unstitched:?}",
                unstitched.len()
            );

            let mut getppid_stacks = 0_usize;
            let mut getppid_stitched = 0_usize;
            for event in profile.syscalls().events {
                let (TraceEvent::Call(call), Some(stack)) = (&event.event, event.stack) else {
                    continue;
                };
                if call.call.name() != Some("getppid") {
                    continue;
                }
                getppid_stacks += 1;
                let (names, ending) = profile.syscall_stack(stack);
                if ending == StackEnding::Complete
                    && names.iter().any(|name| name == "spin_leaf")
                    && names.iter().any(|name| name.contains("asmcgocall"))
                    && names.iter().any(|name| name == "main.runCgoWork")
                    && names.iter().any(|name| name == "main.main")
                    && names.iter().any(|name| name == "runtime.goexit")
                {
                    getppid_stitched += 1;
                }
            }

            assert!(
                getppid_stacks > 0,
                "{fixture}: expected getppid syscall stacks"
            );
            assert_eq!(
                getppid_stitched, getppid_stacks,
                "{fixture}: expected every getppid syscall stack ({getppid_stacks}) to unwind across asmcgocall to Go callers, only {getppid_stitched} did"
            );
        }
    }
}
