use std::collections::BTreeMap;

use super::{Profile, StackEnding};
use crate::analysis::recorded_syscalls as analysis_syscalls;
pub use crate::analysis::recorded_syscalls::{
    RecordedEvent, RecordedSyscalls, SyscallFrame, SyscallPlace,
};
use crate::syscalls::Losses;
use crate::syscalls::stats::SyscallStats;

impl Profile {
    #[must_use]
    pub fn has_syscalls(&self) -> bool {
        analysis_syscalls::has_syscalls(&self.capture)
    }

    #[must_use]
    pub fn syscalls_lost(&self) -> Losses {
        analysis_syscalls::syscalls_lost(&self.capture)
    }

    #[must_use]
    pub fn syscall_count(&self) -> u64 {
        analysis_syscalls::syscall_count(&self.capture)
    }

    #[must_use]
    pub fn syscalls(&self) -> RecordedSyscalls {
        analysis_syscalls::extract_syscalls(&self.capture)
    }

    #[must_use]
    pub fn syscall_name(&self, row: u32) -> String {
        analysis_syscalls::syscall_name(&self.capture, row)
    }

    #[must_use]
    pub fn syscall_site_name(&self, row: u32) -> String {
        analysis_syscalls::syscall_site_name(&self.capture, row)
    }

    #[must_use]
    pub fn syscall_sites(&self, syscalls: &RecordedSyscalls) -> BTreeMap<String, SyscallStats> {
        analysis_syscalls::syscall_sites(&self.capture, syscalls)
    }

    #[must_use]
    pub fn syscall_stack(&self, row: u32) -> (Vec<String>, StackEnding) {
        self.names(row)
    }

    #[must_use]
    pub fn syscall_frames(&self, row: u32) -> Vec<SyscallFrame> {
        analysis_syscalls::syscall_frames(&self.capture, row)
    }

    #[must_use]
    pub fn syscall_site(&self, row: u32) -> Option<String> {
        analysis_syscalls::syscall_site(&self.capture, row)
    }

    #[must_use]
    pub fn syscall_place(&self, row: u32) -> Option<SyscallPlace<'_>> {
        analysis_syscalls::syscall_place(&self.capture, row)
    }
}

#[cfg(test)]
mod tests {
    use super::super::syscall_trace::capture::SyscallCapture;
    use super::*;
    use crate::capture::records::NONE;
    use crate::syscalls::stats::Folded;
    use crate::syscalls::{
        Abi, Capture, CaptureState, Device, Errno, EventFlags, Loss, Outcome, Pid, ProcessEnd,
        ReadAt, SyscallEvent, SyscallId, Tid, TraceEvent,
    };

    fn call(thread: u32, number: u32, outcome: Outcome, at: u64) -> TraceEvent {
        TraceEvent::Call(SyscallEvent {
            thread: Tid::new(thread),
            process: Pid::new(10),
            call: SyscallId {
                abi: Abi::X86_32,
                number,
            },
            args: [1, 2, 3, 4, 5, u64::MAX],
            captured: vec![
                Capture {
                    arg: 1,
                    when: ReadAt::Entry,
                    state: CaptureState::Truncated { wanted: 40 },
                    bytes: b"/etc/pas".as_slice().into(),
                },
                Capture {
                    arg: 2,
                    when: ReadAt::Exit,
                    state: CaptureState::Unreadable,
                    bytes: [].as_slice().into(),
                },
            ],
            outcome,
            entered: Some(at - 5),
            exited: (outcome != Outcome::Unfinished).then_some(at),
            stack: None,
            flags: EventFlags::SPANNED_STOP,
        })
    }

    fn trace() -> Vec<TraceEvent> {
        vec![
            TraceEvent::Exec {
                thread: Tid::new(10),
                process: Pid::new(10),
                time: 100,
                path: "/bin/app".into(),
            },
            TraceEvent::Descriptor {
                process: Pid::new(10),
                fd: 3,
                time: 300,
                text: "/etc/passwd".into(),
                cloexec: true,
                device: Some(Device {
                    block: true,
                    major: 8,
                    minor: 1,
                }),
                made: true,
            },
            call(10, 257, Outcome::Returned(3), 200),
            TraceEvent::Spawn {
                parent_thread: Tid::new(10),
                parent: Pid::new(10),
                child: Tid::new(11),
                thread: true,
                time: 210,
            },
            call(11, 0, Outcome::Failed(Errno(4)), 220),
            TraceEvent::Signal {
                thread: Tid::new(11),
                process: Pid::new(10),
                time: 230,
                signal: 10,
                code: Some(-6),
                sender: Some(Pid::new(10)),
                info: Some([7; 128].as_slice().into()),
                stack: None,
            },
            TraceEvent::Lost {
                time: 240,
                count: 3,
                why: Loss::Capped,
            },
            TraceEvent::Lost {
                time: 245,
                count: 5,
                why: Loss::Overflowed,
            },
            TraceEvent::ThreadExit {
                thread: Tid::new(11),
                process: Pid::new(10),
                time: 250,
                end: ProcessEnd::Exited(0),
            },
            call(10, 231, Outcome::ProcessExited, 260),
            TraceEvent::Exit {
                process: Pid::new(10),
                time: 270,
                end: ProcessEnd::Killed {
                    signal: 9,
                    core: true,
                },
            },
            call(10, 7, Outcome::Unfinished, 268),
        ]
    }

    fn events(profile: &Profile) -> Vec<TraceEvent> {
        let syscalls = profile.syscalls();
        syscalls
            .events
            .into_iter()
            .map(|event| event.event)
            .collect()
    }

    #[test]
    fn a_trace_reads_back_from_its_file_as_it_was_reported() {
        let mut recorder = SyscallCapture::new(None);

        for event in trace() {
            recorder.event(&event);
        }

        let mut counted = Folded::default();

        for event in trace() {
            if let TraceEvent::Call(call) = event {
                counted.add(&call);
            }
        }

        recorder.counted(&counted);
        let bytes = Profile::from_capture(recorder.finish()).to_bytes().unwrap();
        let read = Profile::from_bytes(&bytes).expect("the file reads").profile;
        assert_eq!(events(&read), trace());
        let syscalls = read.syscalls();
        let lost = Losses {
            capped: 3,
            overflowed: 5,
            ..Losses::default()
        };
        assert_eq!((syscalls.lost, &syscalls.counted), (lost, &counted));

        let mut builder = crate::capture::builder::CaptureBuilder::new();
        builder.absorb(&read.capture);
        builder.forget_before(215);
        let windowed = Profile::from_capture(builder.finish());
        let kept: Vec<TraceEvent> = trace()
            .into_iter()
            .filter(|event| event.time() >= 215)
            .collect();
        assert_eq!(events(&windowed), kept);

        assert_eq!(windowed.capture.syscall_blobs.len(), 3 * (24 + 8) + 128);
    }

    #[test]
    fn samples_and_calls_of_one_thread_merge_into_its_one_row() {
        let mut samples = crate::capture::builder::CaptureBuilder::new();

        for (tid, start) in [(10, 50), (11, 205)] {
            let thread = samples.thread(Pid::new(10), Tid::new(tid), start);
            samples.sample(thread, start + 1, 1, NONE, NONE);
        }

        samples.process_exit(Pid::new(10), 400);
        let mut recorder = SyscallCapture::new(None);

        for event in trace() {
            recorder.event(&event);
        }

        let mut builder = crate::capture::builder::CaptureBuilder::new();
        builder.absorb(&samples.finish());
        builder.absorb(&recorder.finish());
        let merged = Profile::from_capture(builder.finish());
        let threads: Vec<(u32, u32, u64)> = merged
            .threads()
            .iter()
            .map(|thread| (thread.pid, thread.tid, thread.samples))
            .collect();
        assert_eq!(threads, [(10, 10, 1), (10, 11, 1)]);
        let rows = &merged.capture;
        assert_eq!((rows.processes.len(), rows.threads.len()), (1, 2));
        assert_eq!(events(&merged), trace());
    }
}
