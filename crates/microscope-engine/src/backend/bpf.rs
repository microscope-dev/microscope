//! OS-neutral seam for kernel lifecycle tracing and interpreted/thinning samplers.
//!
//! Linux wires into `backend::linux::bpf`; macOS wires interpreted sampling into
//! its userspace Mach `SamplerShared` and returns clean unsupported errors for
//! Linux-only eBPF features (`LifecycleBpf`, `Thin`). Any future host OS plugs
//! in here without cloning fake BPF stubs.

pub mod lifecycle {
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

    #[cfg(target_os = "linux")]
    pub use super::super::linux::bpf::lifecycle::LifecycleBpf;

    #[cfg(not(target_os = "linux"))]
    pub struct LifecycleBpf;

    #[cfg(not(target_os = "linux"))]
    impl LifecycleBpf {
        pub fn start() -> anyhow::Result<Self> {
            anyhow::bail!("Linux eBPF lifecycle tracing is not supported on this platform")
        }

        pub const fn drain(&mut self) -> Vec<LifecycleEvent> {
            Vec::new()
        }
    }
}

pub mod sampler {
    use super::super::perf;
    pub use crate::process_atlas::sampler_wire::{
        Gil, GoStack, Malformed, Moment, NO_OFFSET, PyStack, RawGoLayout, RawPyFrame, RawPyLayout,
        RawV8Frame, RawV8Layout, StackEnd, V8End, V8Isolate, V8Stack, decode, decode_go,
        decode_moment, decode_v8, go_layout, go_stacks, is_go, is_moment, is_v8, layout,
        process_layout, v8_layout,
    };

    /// What to record of each sample.
    #[derive(Debug, Clone, Copy)]
    pub struct Sampled {
        pub kernel: bool,
        pub stack_bytes: u32,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct Epoch(pub(crate) u32);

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

    #[cfg(target_os = "linux")]
    pub use super::super::linux::bpf::sampler::{
        Loaded, Sampler, Thin, check_namespace, unwalkable, verified_instructions,
        verified_thin_instructions,
    };

    #[cfg(not(target_os = "linux"))]
    #[derive(Debug)]
    pub struct Thin;

    #[cfg(not(target_os = "linux"))]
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

        pub const fn shared(&self, _epoch: Epoch) -> Result<Shared, SamplerError> {
            Ok(Shared { raised: 0, kept: 0 })
        }
    }

    #[cfg(target_os = "macos")]
    #[derive(Debug)]
    pub struct Loaded;

    #[cfg(target_os = "macos")]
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

    #[cfg(target_os = "macos")]
    #[derive(Debug)]
    pub struct Sampler {
        shared: std::sync::Arc<super::super::macos::sampler::SamplerShared>,
    }

    #[cfg(target_os = "macos")]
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
                vec![super::super::macos::sampler::INTERPRETED_EVENT_ID],
            ))
        }

        pub const fn thin(&mut self) -> Option<Thin> {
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

        pub const fn set_threads(
            &mut self,
            _tgid: u32,
            _threads: &[(u32, u64, u64)],
        ) -> Result<(), SamplerError> {
            Ok(())
        }

        pub fn forget(&mut self, tgid: u32) {
            self.shared.forget_walker(tgid);
        }

        pub const fn lost(&self) -> Result<u64, SamplerError> {
            Ok(0)
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub const fn check_namespace() -> Result<(), SamplerError> {
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    #[must_use]
    pub const fn unwalkable() -> Option<String> {
        None
    }
}
