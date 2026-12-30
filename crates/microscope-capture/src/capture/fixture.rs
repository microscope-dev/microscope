//! Compact fluent capture builder for concise unit, property, and integration tests.

use microscope_primitives::{Pid, Tid};

use super::builder::LineInput;
use super::records::{
    AccountKind, CallOutcome, FrameKind, GapReason, Mapping, MarkerKind, NONE, NoteKind,
    OFF_CPU_BEGAN_UNSEEN, Syscall, SyscallErrno, SyscallNote, SyscallStat, UNSEEN, Zone,
};
use super::{Capture, CaptureBuilder};

/// Fluent wrapper around [`CaptureBuilder`] with sensible defaults so tests
/// can build valid, symbolized captures in a few lines.
pub struct CaptureFixture {
    builder: CaptureBuilder,
    default_module: u32,
    default_process: u32,
    default_thread: u32,
    next_addr: u64,
    next_time: i64,
}

impl Default for CaptureFixture {
    fn default() -> Self {
        Self::new()
    }
}

impl CaptureFixture {
    #[must_use]
    pub fn new() -> Self {
        let mut builder = CaptureBuilder::new();
        builder.setting("start", "1000000000");
        builder.setting("end", "1005000000");
        builder.setting("weight", "nanoseconds");
        let default_module = builder.module("/usr/bin/app", Some("deadbeef"), [1; 16], 4096);
        let default_process = builder.process(Pid::new(100), 1_000_000_000);
        builder.process_name(default_process, "app");
        let default_thread = builder.thread(Pid::new(100), Tid::new(100), 1_000_000_000);
        builder.thread_name(default_thread, "main");
        builder.mapping(Mapping {
            process: default_process,
            module: default_module,
            start: 0x40_0000,
            end: 0x50_0000,
            file_offset: 0,
            bias: 0x40_0000,
            time: 1_000_000_000,
        });
        Self {
            builder,
            default_module,
            default_process,
            default_thread,
            next_addr: 0x100,
            next_time: 1_000_001_000,
        }
    }

    /// Starts an empty fixture with no pre-populated settings, modules, processes, or threads.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            builder: CaptureBuilder::new(),
            default_module: NONE,
            default_process: NONE,
            default_thread: NONE,
            next_addr: 0x100,
            next_time: 1_000,
        }
    }

    pub fn setting(&mut self, key: &str, value: &str) -> &mut Self {
        self.builder.setting(key, value);
        self
    }

    pub const fn builder_mut(&mut self) -> &mut CaptureBuilder {
        &mut self.builder
    }

    #[must_use]
    pub const fn default_module(&self) -> u32 {
        self.default_module
    }

    #[must_use]
    pub const fn default_process(&self) -> u32 {
        self.default_process
    }

    #[must_use]
    pub const fn default_thread(&self) -> u32 {
        self.default_thread
    }

    pub fn module(
        &mut self,
        path: &str,
        build_id: Option<&str>,
        digest: [u8; 16],
        size: u64,
    ) -> u32 {
        self.builder.module(path, build_id, digest, size)
    }

    pub fn process(&mut self, pid: u32, name: Option<&str>, start: i64) -> u32 {
        let id = self.builder.process(Pid::new(pid), start);
        if let Some(name) = name {
            self.builder.process_name(id, name);
        }
        id
    }

    pub fn thread(&mut self, pid: u32, tid: u32, name: Option<&str>, start: i64) -> u32 {
        let id = self.builder.thread(Pid::new(pid), Tid::new(tid), start);
        if let Some(name) = name {
            self.builder.thread_name(id, name);
        }
        id
    }

    /// Creates a symbolized native frame in the default module.
    pub fn frame(&mut self, function: &str, file: Option<&str>, line: u32) -> u32 {
        self.frame_in(self.default_module, function, file, line, None)
    }

    /// Creates a symbolized native frame in `module`.
    pub fn frame_in(
        &mut self,
        module: u32,
        function: &str,
        file: Option<&str>,
        line: u32,
        declared: Option<(&str, u32)>,
    ) -> u32 {
        self.frame_with_role(module, function, file, line, declared, 0)
    }

    /// Creates a symbolized native frame in `module` with an explicit code role.
    pub fn frame_with_role(
        &mut self,
        module: u32,
        function: &str,
        file: Option<&str>,
        line: u32,
        declared: Option<(&str, u32)>,
        role: u8,
    ) -> u32 {
        let addr = self.next_addr;
        self.next_addr += 0x10;
        let frame = self.builder.frame(FrameKind::Native, module, addr, role);
        self.builder.symbolize(
            frame,
            module,
            &[LineInput {
                function,
                file,
                line,
                column: 0,
                declared,
                role,
            }],
        );
        frame
    }

    pub fn stack(&mut self, frames: &[u32]) -> u32 {
        self.builder.stack(frames)
    }

    /// Adds a sample with a freshly built stack of function names (leaf-first).
    pub fn sample_stack(&mut self, functions: &[&str], weight: u64) -> &mut Self {
        let frames: Vec<u32> = functions
            .iter()
            .map(|f| self.frame(f, Some("src/main.rs"), 10))
            .collect();
        let stack = self.builder.stack(&frames);
        let t = self.next_time;
        self.next_time += 1_000_000;
        self.builder
            .sample(self.default_thread, t, weight, stack, NONE);
        self.builder.count(AccountKind::KeptSamples as u32, 1);
        self
    }

    /// Adds a sample on a specific thread using an existing stack id.
    pub fn sample(&mut self, thread: u32, time: i64, weight: u64, stack: u32) -> &mut Self {
        self.builder.sample(thread, time, weight, stack, NONE);
        self
    }

    /// Adds a sample with an explicit event index on a specific thread.
    pub fn sample_with_event(
        &mut self,
        thread: u32,
        time: i64,
        weight: u64,
        stack: u32,
        event: u32,
    ) -> &mut Self {
        self.builder
            .sample_with_event(thread, time, weight, stack, NONE, event);
        self
    }

    /// Encodes a single captured syscall argument blob (`[arg, kind, 0, 0, offset, len, payload...]`).
    #[must_use]
    pub fn syscall_blob(arg: u8, kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut blob = Vec::with_capacity(12 + payload.len());
        blob.extend_from_slice(&[arg, kind, 0, 0]);
        blob.extend_from_slice(&0_u32.to_le_bytes());
        blob.extend_from_slice(
            &u32::try_from(payload.len())
                .unwrap_or(u32::MAX)
                .to_le_bytes(),
        );
        blob.extend_from_slice(payload);
        blob
    }

    /// Builds a rich multi-table capture exercising every capture table and planted secrets.
    #[must_use]
    pub fn rich() -> Capture {
        let mut f = Self::empty();
        f.setting("start", "1000000000")
            .setting("end", "1005000000")
            .setting("arguments", "/usr/bin/demo --token=supersecret123")
            .setting("weight", "nanoseconds");

        let module = f.module("/usr/bin/demo", Some("deadbeef"), [7; 16], 4096);
        let proc_id = f.process(42, Some("demo"), 1_000_000_123);
        let t1 = f.thread(42, 42, Some("main"), 1_000_000_123);
        let t2 = f.thread(42, 43, Some("worker"), 1_000_001_456);
        f.builder_mut().mapping(Mapping {
            process: proc_id,
            module,
            start: 0x40_0000,
            end: 0x40_4000,
            file_offset: 0,
            bias: 0x40_0000,
            time: 1_000_000_123,
        });

        let f1 = f.frame_in(
            module,
            "hot_loop",
            Some("/src/demo.c"),
            12,
            Some(("/src/demo.c", 10)),
        );
        let f2 = f.frame_in(module, "main", Some("/src/demo.c"), 24, None);
        let stack = f.stack(&[f1, f2]);
        let b = f.builder_mut();
        let task = b.task("tokio", 99, 1_000_002_000);
        b.describe_task(task, f2, Some("req=1"));
        b.sample(t1, 1_000_005_321, 20_000_000, stack, task);
        b.sample(t1, 1_000_025_789, 20_000_000, stack, NONE);
        b.sample(t2, 1_000_015_111, 20_000_000, stack, NONE);
        b.off_cpu(t1, 1_000_030_000, 5_000_432, true, OFF_CPU_BEGAN_UNSEEN);
        b.off_cpu(t1, 1_000_040_000, 2_500_000, false, 0);

        let site = b.site("handle_request", "/src/demo.c", 30, module, 1);
        let zone_val = b.string("https://user:hunter2@db.internal/orders");
        b.zone(
            t1,
            Zone {
                start: 1_000_006_000,
                end: 1_000_020_000,
                site,
                flags: 0,
                value: zone_val,
            },
        );
        b.plot(t1, site, 1_000_010_000, 42.5);
        b.thread_marker(
            (t1, site),
            1_000_011_000,
            MarkerKind::Message,
            Some("Bearer tok_secret_abc1234567890"),
        );
        b.task_wait(task, 1_000_012_000, 1_000_000, stack, "poll");
        b.gap(1_000_050_000, 1_000_055_000, GapReason::Behind);
        b.count(AccountKind::KeptSamples as u32, 3);

        let payload = b"AKIAIOSFODNN7EXAMPLE secret payload";
        Self::populate_rich_syscalls(b, proc_id, t1, t2, stack, payload);
        f.finish()
    }

    fn populate_rich_syscalls(
        b: &mut CaptureBuilder,
        proc_id: u32,
        t1: u32,
        t2: u32,
        stack: u32,
        payload: &[u8],
    ) {
        let read_blob = Self::syscall_blob(1, 1, payload);
        b.syscall(
            Syscall {
                entered: 1_000_006_100,
                exited: 1_000_006_950,
                ret: i64::try_from(payload.len()).unwrap_or(0),
                args: [3, 0x7fff_0000_1000, 4096, 0, 0, 0],
                thread: t1,
                number: 0,
                stack,
                captures: NONE,
                captures_len: 0,
                abi: 0,
                outcome: CallOutcome::Returned as u8,
                flags: 0,
            },
            &read_blob,
        );
        let ts_blob = Self::syscall_blob(0, 0, &[1, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0]);
        b.syscall(
            Syscall {
                entered: UNSEEN,
                exited: 1_000_008_200,
                ret: 0,
                args: [0x7fff_0000_2000, 0, 0, 0, 0, 0],
                thread: t2,
                number: 35,
                stack,
                captures: NONE,
                captures_len: 0,
                abi: 0,
                outcome: CallOutcome::Returned as u8,
                flags: 1,
            },
            &ts_blob,
        );

        let note_text = b.string("/tmp/secret?password=my_db_password");
        b.syscall_note(
            SyscallNote {
                time: 1_000_009_000,
                value: 3,
                extra: 0,
                thread: t1,
                process: proc_id,
                text: note_text,
                stack,
                blob: NONE,
                blob_len: 0,
                calls: 0,
                kind: NoteKind::Descriptor as u8,
                flags: 0,
            },
            b"note-bytes",
        );

        let mut log2_ns = [0_u64; crate::syscalls::stats::BUCKETS];
        log2_ns[10] = 5;
        b.syscall_stat(
            SyscallStat {
                calls: 5,
                errors: 1,
                timed: 5,
                total_ns: 4500,
                min_ns: 500,
                max_ns: 1500,
                bytes: 128,
                log2_ns,
                process: proc_id,
                thread: t1,
                number: 0,
                errnos: 0,
                errno_count: 0,
                abi: 0,
            },
            &[SyscallErrno {
                count: 1,
                errno: 11,
            }],
        );
    }

    #[must_use]
    pub fn finish(self) -> Capture {
        self.builder.finish()
    }
}
