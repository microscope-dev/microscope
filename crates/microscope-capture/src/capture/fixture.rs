//! Compact fluent capture builder for concise unit, property, and integration tests.

use microscope_primitives::{Pid, Tid};

use super::builder::LineInput;
use super::records::{AccountKind, FrameKind, Mapping, NONE};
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

    /// Creates a symbolized native frame in the default module.
    pub fn frame(&mut self, function: &str, file: Option<&str>, line: u32) -> u32 {
        let addr = self.next_addr;
        self.next_addr += 0x10;
        let frame = self
            .builder
            .frame(FrameKind::Native, self.default_module, addr, 0);
        self.builder.symbolize(
            frame,
            self.default_module,
            &[LineInput {
                function,
                file,
                line,
                column: 0,
                declared: None,
                role: 0,
            }],
        );
        frame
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

    #[must_use]
    pub fn finish(self) -> Capture {
        self.builder.finish()
    }
}
