//! Phase 2 placeholder for BPF modules on macOS (macOS does not support Linux eBPF).

#![allow(clippy::missing_const_for_fn, clippy::unused_self)]

pub mod lifecycle {
    use anyhow::Result;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum LifecycleKind {
        Exec,
        Exit,
        OomKill,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct LifecycleEvent {
        pub ts_ns: u64,
        pub kind: LifecycleKind,
        pub pid: u32,
        pub tgid: u32,
        pub ppid: u32,
        pub exit_code: i32,
        pub comm: String,
        pub filename: String,
    }

    pub struct LifecycleBpf;

    impl LifecycleBpf {
        pub fn start() -> Result<Self> {
            anyhow::bail!("Linux eBPF lifecycle tracing is not supported on macOS")
        }

        pub fn drain(&mut self) -> Vec<LifecycleEvent> {
            Vec::new()
        }
    }
}

pub mod sampler {
    use super::super::perf;
    pub use crate::process_atlas::sampler_wire::{
        Gil, GoStack, Malformed, NO_OFFSET, PyStack, RawGoLayout, RawPyFrame, RawPyLayout,
        RawV8Frame, RawV8Layout, StackEnd, V8End, V8Isolate, V8Stack, decode, decode_go,
        decode_moment, decode_v8, go_layout, go_stacks, is_go, is_moment, is_v8, layout,
        process_layout, v8_layout,
    };

    #[derive(Debug, Clone, Copy)]
    pub struct Sampled {
        pub kernel: bool,
        pub stack_bytes: u32,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct Epoch(u32);

    impl Epoch {
        #[must_use]
        pub const fn next(self) -> Self {
            Self(self.0 ^ 1)
        }

        #[must_use]
        pub const fn odd(self) -> bool {
            self.0 == 1
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct Shared {
        pub raised: u64,
        pub kept: u64,
    }

    #[derive(Debug, thiserror::Error)]
    pub enum SamplerError {
        #[error("{0}")]
        Unavailable(String),
        #[error("loading the BPF sampling program failed: {0}")]
        Load(String),
        #[error(transparent)]
        Events(#[from] perf::OpenError),
        #[error("attaching the BPF sampling program to the perf events failed: {0}")]
        Attach(#[source] std::io::Error),
    }

    #[derive(Debug)]
    pub struct Thin;

    impl Thin {
        #[must_use]
        pub fn unavailable() -> Option<String> {
            Some("keeping a share of samples requires Linux eBPF".to_owned())
        }

        pub fn load(_events: &perf::Events) -> Result<Self, SamplerError> {
            Err(SamplerError::Unavailable(
                "keeping a share of samples requires Linux eBPF".to_owned(),
            ))
        }

        pub fn keep(&mut self, _share: f64) -> Result<(), SamplerError> {
            Err(SamplerError::Unavailable(
                "keeping a share of samples requires Linux eBPF".to_owned(),
            ))
        }

        pub fn close(
            &mut self,
            _epoch: Epoch,
            _boundary: u64,
            _guard: u64,
        ) -> Result<(), SamplerError> {
            Err(SamplerError::Unavailable(
                "keeping a share of samples requires Linux eBPF".to_owned(),
            ))
        }

        pub fn shared(&self, _epoch: Epoch) -> Result<Shared, SamplerError> {
            Ok(Shared::default())
        }
    }

    #[derive(Debug)]
    pub struct Sampler {
        shared: std::sync::Arc<super::super::sampler::SamplerShared>,
    }

    #[derive(Debug)]
    pub struct Loaded;

    impl Loaded {
        /// The samples themselves hold the native stacks here.
        #[must_use]
        pub const fn copies_stacks(&self) -> bool {
            false
        }

        #[must_use]
        pub const fn program_fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
            None
        }
    }

    impl Sampler {
        pub fn load(sampled: Sampled) -> Result<Loaded, SamplerError> {
            if sampled.kernel {
                return Err(SamplerError::Unavailable(
                    "kernel stack walking requires Linux eBPF".to_owned(),
                ));
            }
            Ok(Loaded)
        }

        pub fn attach(
            _loaded: Loaded,
            events: &perf::Events,
        ) -> Result<(Self, Vec<u64>), SamplerError> {
            Ok((
                Self {
                    shared: events.shared(),
                },
                vec![super::super::sampler::INTERPRETED_EVENT_ID],
            ))
        }

        pub fn thin(&mut self) -> Option<Thin> {
            None
        }

        pub fn set_layout(&mut self, tgid: u32, layout: &RawPyLayout) -> Result<(), SamplerError> {
            self.shared.set_py_layout(tgid, *layout);
            Ok(())
        }

        pub fn set_v8_layout(
            &mut self,
            tgid: u32,
            layout: &RawV8Layout,
        ) -> Result<(), SamplerError> {
            self.shared.set_v8_layout(tgid, *layout);
            Ok(())
        }

        pub fn set_go_layout(
            &mut self,
            tgid: u32,
            layout: &RawGoLayout,
        ) -> Result<(), SamplerError> {
            self.shared.set_go_layout(tgid, *layout);
            Ok(())
        }

        pub const fn preserve_first_exec(&mut self, _tgid: u32) {}

        pub fn set_threads(
            &mut self,
            _tgid: u32,
            _threads: &[(u32, u64, u64)],
        ) -> Result<(), SamplerError> {
            // macOS userspace walker resolves `PyThreadState*` directly via
            // `pthread_threadid_np` and caches it per thread in `SamplerSession`.
            Ok(())
        }

        pub fn forget(&mut self, tgid: u32) {
            self.shared.forget_walker(tgid);
        }

        pub fn lost(&self) -> Result<u64, SamplerError> {
            Ok(0)
        }
    }

    pub fn check_namespace() -> Result<(), SamplerError> {
        Ok(())
    }

    #[must_use]
    pub fn unwalkable() -> Option<String> {
        None
    }
}
