//! Resolved debugging target and shared engine boot helper.
//!
//! Each surface (CLI flags/config, DAP JSON arguments, web content-sniffed target)
//! keeps its own external input schema and resolves into [`DebugTarget`] before
//! booting the engine via [`open_target`].

use std::path::PathBuf;

use anyhow::Result;
use microscope_engine::{
    CoreDumpOptions, DebugFileOptions, Debugger, DebuggerHandle, FollowPolicy, ProcessGroup,
    ProcessId, Program,
};

/// A fully resolved target ready to open in the debugger engine.
#[derive(Clone, Debug)]
pub enum DebugTarget {
    Program(PathBuf),
    Attach {
        process: ProcessId,
        executable: Option<PathBuf>,
    },
    Core(CoreDumpOptions),
}

impl DebugTarget {
    /// Human-readable progress title while loading or attaching.
    pub fn progress_title(&self) -> String {
        match self {
            Self::Program(program) => format!("Loading {}", program.display()),
            Self::Attach { process, .. } => format!("Attaching to process {process}"),
            Self::Core(options) => format!("Opening {}", options.core.display()),
        }
    }
}

/// An opened debugger session, either a single post-mortem/standalone debugger
/// or a multi-process [`ProcessGroup`].
pub enum OpenedTarget {
    Single(Debugger),
    Group(ProcessGroup),
}

impl OpenedTarget {
    pub fn handle(&self) -> DebuggerHandle {
        match self {
            Self::Single(debugger) => debugger.handle(),
            Self::Group(group) => group.root(),
        }
    }

    pub async fn shutdown(self) -> microscope_engine::Result<()> {
        match self {
            Self::Single(debugger) => debugger.shutdown().await,
            Self::Group(group) => group.shutdown().await,
        }
    }
}

/// Opens a resolved [`DebugTarget`] with the given follow policy and debug-file options.
///
/// Blocking ELF and core-dump loads run on Tokio's blocking pool so callers
/// (such as DAP progress reporting) remain responsive.
pub async fn open_target(
    target: &DebugTarget,
    follow: FollowPolicy,
    debug_files: &DebugFileOptions,
) -> Result<OpenedTarget> {
    match target {
        DebugTarget::Program(executable) => {
            let program_path = executable.clone();
            let debug_files = debug_files.clone();
            let program =
                tokio::task::spawn_blocking(move || Program::load(&program_path, &debug_files))
                    .await??;
            Ok(OpenedTarget::Group(ProcessGroup::new(program, follow)?))
        }
        DebugTarget::Attach {
            process,
            executable,
        } => {
            let group =
                ProcessGroup::attach(*process, executable.as_deref(), follow, debug_files).await?;
            Ok(OpenedTarget::Group(group))
        }
        DebugTarget::Core(options) => {
            let options = CoreDumpOptions {
                debug_files: debug_files.clone(),
                ..options.clone()
            };
            let debugger =
                tokio::task::spawn_blocking(move || Debugger::open_core(&options)).await??;
            Ok(OpenedTarget::Single(debugger))
        }
    }
}
