//! Live debugger and core-file session lifecycle (`Program` and `Debugger`).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::timeout;

#[cfg(debug_assertions)]
use crate::flight_recorder;
use crate::{
    CoreDumpInfo, CoreDumpOptions, DebugFileOptions, DebuggerEvent, DebuggerHandle, Error,
    ExecutionId, FollowPolicy, ModuleImage, ProcessId, Result, StopReason, backend, debug_info,
    protocol, runtime_extensions,
};
use backend::ControllerMessage;
use protocol::Request;

const REQUEST_CAPACITY: usize = 32;
/// Holds a full initial dyld shared-cache library load burst (300–600+ dylibs
/// on macOS) and logpoint bursts without dropping events before the client polls.
const EVENT_CAPACITY: usize = 4096;
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

pub fn event_capacity() -> usize {
    std::env::var("MICROSCOPE_EVENT_CAPACITY")
        .ok()
        .and_then(|capacity| capacity.parse().ok())
        .filter(|capacity| *capacity != 0)
        .unwrap_or(EVENT_CAPACITY)
}

pub fn execution_end(event: DebuggerEvent, execution: ExecutionId) -> Option<Result<StopReason>> {
    match event {
        DebuggerEvent::InferiorStopped {
            execution_id: Some(event_execution),
            reason,
            ..
        } if event_execution == execution => Some(Ok(reason)),
        DebuggerEvent::InferiorExited {
            execution_id: Some(event_execution),
            status,
            ..
        } if event_execution == execution => Some(Ok(StopReason::Exited(status))),
        DebuggerEvent::InferiorDetached { .. } => Some(Err(Error::RequestCancelled)),
        _ => None,
    }
}

/// Owns a live debug session and its backend controller thread.
///
/// Holds a reserved `shutdown_permit` on the request channel so shutdown and
/// `Drop` can always deliver a stop message even if the queue is full.
pub struct Debugger {
    handle: DebuggerHandle,
    controller: Option<backend::ControllerJoin>,
    shutdown_permit: Option<mpsc::OwnedPermit<ControllerMessage>>,
}

#[derive(Clone)]
pub struct Program {
    executable: backend::Executable,
    debug_info: debug_info::DebugInfo,
}

impl Program {
    pub fn load(executable: impl AsRef<Path>, debug_files: &DebugFileOptions) -> Result<Self> {
        let mut executable = backend::executable_source(executable.as_ref())?;
        executable.debug_files = runtime_extensions::with_default_extensions(
            debug_info::DebugFileSearch::new(debug_files),
        );
        Self::from_executable_source(executable)
    }

    pub(crate) async fn of_process(
        process: ProcessId,
        executable: Option<&Path>,
        debug_files: &DebugFileOptions,
    ) -> Result<Self> {
        let executable = executable.map(Path::to_owned);
        let debug_files = runtime_extensions::with_default_extensions(
            debug_info::DebugFileSearch::new(debug_files),
        );
        tokio::task::spawn_blocking(move || {
            let mut source = match executable {
                Some(executable) => backend::executable_source(&executable)?,
                None => backend::process_executable_source(process)?,
            };
            source.debug_files = debug_files;
            Self::from_executable_source(source)
        })
        .await
        .map_err(|_| Error::internal("reading the program to attach to panicked"))?
    }

    #[must_use]
    pub fn keeping_modules(mut self) -> Self {
        self.executable.kept = Some(backend::KeptModules::default());
        self
    }

    fn from_executable_source(executable: backend::ExecutableSource) -> Result<Self> {
        let debug_info = debug_info::load_program_static(
            &executable.display_path,
            &executable.data,
            &executable.debug_files,
        )?;

        Ok(Self {
            executable: executable.described(),
            debug_info,
        })
    }
}

impl Debugger {
    pub fn new(executable: impl AsRef<Path>) -> Result<Self> {
        Self::new_with(executable, &DebugFileOptions::default())
    }

    pub fn new_with(executable: impl AsRef<Path>, debug_files: &DebugFileOptions) -> Result<Self> {
        Self::for_program(Program::load(executable, debug_files)?)
    }

    pub fn for_program(program: Program) -> Result<Self> {
        let Program {
            executable,
            debug_info,
        } = program;

        let launched = Arc::clone(&executable.launch_path);
        Self::start(launched, |channels| {
            let (program, controller) =
                backend::spawn_controller(executable, debug_info, channels)?;
            Ok((program, None, controller))
        })
    }

    pub(crate) fn for_group(
        program: Program,
        policy: FollowPolicy,
    ) -> Result<(Self, backend::GroupBackend)> {
        let Program {
            executable,
            debug_info,
        } = program;

        let launched = Arc::clone(&executable.launch_path);
        let mut group = None;
        let debugger = Self::start(launched, |channels| {
            let (program, controller, backend) = backend::spawn_group(
                executable,
                debug_info,
                channels,
                policy,
                backend::Capacity {
                    requests: REQUEST_CAPACITY,
                    events: event_capacity(),
                },
            )?;
            group = Some(backend);
            Ok((program, None, controller))
        })?;

        let group = group.ok_or_else(|| Error::internal("a group's tracer started"))?;
        Ok((debugger, group))
    }

    pub(crate) fn joined(joined: backend::Joined) -> Result<(Self, backend::Started)> {
        let backend::Joined {
            requests,
            events,
            program,
            launched,
            controller,
            started,
            ..
        } = joined;
        let shutdown_permit = requests
            .clone()
            .try_reserve_owned()
            .map_err(|_| Error::internal("a new request channel has no shutdown capacity"))?;

        Ok((
            Self {
                handle: DebuggerHandle {
                    program,
                    launched,
                    core_dump: None,
                    source_paths: Arc::default(),
                    requests,
                    events,
                },
                controller: Some(controller),
                shutdown_permit: Some(shutdown_permit),
            },
            started,
        ))
    }

    pub async fn attach(process: ProcessId) -> Result<Self> {
        Self::attach_with(process, None, &DebugFileOptions::default()).await
    }

    pub async fn attach_with_executable(
        process: ProcessId,
        executable: impl AsRef<Path>,
    ) -> Result<Self> {
        Self::attach_with(
            process,
            Some(executable.as_ref()),
            &DebugFileOptions::default(),
        )
        .await
    }

    pub async fn attach_with(
        process: ProcessId,
        executable: Option<&Path>,
        debug_files: &DebugFileOptions,
    ) -> Result<Self> {
        let program = Program::of_process(process, executable, debug_files).await?;
        let debugger = Self::for_program(program)?;
        let attached = debugger
            .handle
            .request(|reply| {
                Request::Control(protocol::ControlRequest::Attach {
                    process_id: process,
                    observe: false,
                    reply,
                })
            })
            .await;
        if let Err(error) = attached {
            let _ = debugger.shutdown().await;
            return Err(error);
        }

        Ok(debugger)
    }

    pub fn open_core(options: &CoreDumpOptions) -> Result<Self> {
        Self::start(Arc::new(options.core.clone()), |channels| {
            let session = backend::open_core(options, channels)?;
            let (_, program) = watch::channel(session.image);
            Ok((
                program,
                Some(session.info),
                backend::ControllerJoin::Thread(session.controller),
            ))
        })
    }

    pub(crate) fn start(
        launched: Arc<PathBuf>,
        spawn: impl FnOnce(
            backend::ControllerChannels,
        ) -> Result<(
            watch::Receiver<Arc<ModuleImage>>,
            Option<Arc<CoreDumpInfo>>,
            backend::ControllerJoin,
        )>,
    ) -> Result<Self> {
        #[cfg(debug_assertions)]
        flight_recorder::record_panics();

        let (requests, receiver) = mpsc::channel(REQUEST_CAPACITY);
        let shutdown_permit = requests
            .clone()
            .try_reserve_owned()
            .map_err(|_| Error::internal("a new request channel has no shutdown capacity"))?;
        let (events, _) = broadcast::channel(event_capacity());
        let (program, core_dump, controller) = spawn(backend::ControllerChannels {
            sender: requests.clone(),
            receiver,
            events: events.clone().into(),
        })?;

        Ok(Self {
            handle: DebuggerHandle {
                program,
                launched,
                core_dump,
                source_paths: Arc::default(),
                requests,
                events,
            },
            controller: Some(controller),
            shutdown_permit: Some(shutdown_permit),
        })
    }

    #[must_use]
    pub fn handle(&self) -> DebuggerHandle {
        self.handle.clone()
    }

    pub async fn shutdown(mut self) -> Result<()> {
        let (send, mut receive) = oneshot::channel();
        self.shutdown_permit
            .take()
            .ok_or_else(|| Error::internal("the shutdown permit is present"))?
            .send(ControllerMessage::Request(Request::Shutdown {
                reply: send,
            }));

        let replied = timeout(SHUTDOWN_TIMEOUT, async {
            tokio::select! {
                biased;
                replied = &mut receive => Some(replied.ok()),
                () = self.handle.requests.closed() => None,
            }
        })
        .await
        .map_err(|_| Error::ShutdownTimedOut)?;

        if let Some(controller) = self.controller.take() {
            tokio::task::spawn_blocking(move || controller.join())
                .await
                .map_err(|_| Error::BackendThreadPanicked)??;
        }

        replied
            .unwrap_or_else(|| receive.try_recv().ok())
            .unwrap_or(Err(Error::RequestCancelled))
    }
}

impl Drop for Debugger {
    fn drop(&mut self) {
        if let Some(permit) = self.shutdown_permit.take() {
            let (reply, _) = oneshot::channel();
            permit.send(ControllerMessage::Request(Request::Shutdown { reply }));
        }
    }
}

#[cfg(test)]
mod shutdown_tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};

    use tokio::sync::{mpsc, watch};

    use super::{ControllerMessage, Debugger, Error, Request, backend};

    fn debugger(
        start: impl FnOnce(mpsc::Receiver<ControllerMessage>) -> JoinHandle<()>,
    ) -> Debugger {
        Debugger::start(Arc::new(PathBuf::from("/test")), |channels| {
            let image = crate::ModuleImage::new(
                PathBuf::from("/test"),
                crate::TargetDescription::X86_64,
                crate::AddressRange {
                    start: crate::ImageAddress::new(0),
                    end: crate::ImageAddress::new(0x100),
                },
                crate::model::ModuleMetadata::default(),
            );
            let (_, program) = watch::channel(Arc::new(image));
            let controller = backend::ControllerJoin::Thread(start(channels.receiver));
            Ok((program, None, controller))
        })
        .expect("start the debugger")
    }

    #[tokio::test]
    async fn a_shutdown_answered_after_its_queue_closed_succeeds() {
        let debugger = debugger(|mut queue| {
            thread::spawn(move || {
                queue.close();
                while let Some(message) = queue.blocking_recv() {
                    if let ControllerMessage::Request(Request::Shutdown { reply }) = message {
                        let _ = reply.send(Ok(()));
                    }
                }
            })
        });
        assert!(matches!(debugger.shutdown().await, Ok(())));
    }

    #[tokio::test]
    async fn a_shutdown_dropped_unanswered_is_cancelled() {
        let debugger = debugger(|mut queue| thread::spawn(move || drop(queue.blocking_recv())));
        assert!(matches!(
            debugger.shutdown().await,
            Err(Error::RequestCancelled)
        ));
    }

    #[tokio::test]
    async fn a_shutdown_after_the_controller_panicked_says_so() {
        let debugger = debugger(|queue| {
            drop(queue);
            thread::spawn(|| panic!("the controller panics"))
        });
        assert!(matches!(
            debugger.shutdown().await,
            Err(Error::BackendThreadPanicked)
        ));
    }

    #[test]
    fn unsupported_v8_layout_surfaces_supported_node_versions() {
        let plain = crate::ModuleImage::new(
            PathBuf::from("/usr/bin/true"),
            crate::TargetDescription::X86_64,
            crate::AddressRange {
                start: crate::ImageAddress::new(0),
                end: crate::ImageAddress::new(0x100),
            },
            crate::model::ModuleMetadata::default(),
        );
        assert_eq!(crate::unsupported_v8_layout(&plain), None);

        let reason =
            "V8 10.2 has no layout in this build of microscope (supported: Node 22, 24, 26)";
        let runtime = microscope_lang_node::V8Runtime {
            version: microscope_lang_node::V8Version {
                major: 10,
                minor: 2,
                build: 154,
                patch: 26,
            },
            node: Err("no node version".into()),
            flags: 0,
            dispatch_table: Ok(None),
            embedded_blob: Err("no blob".into()),
            layout: Err(reason.into()),
            inspector: Err("no inspector".into()),
            tasks: Err("no tasks".into()),
            entry_stack: Err("no entry stack".into()),
        };
        let encoded = runtime.encode().expect("encode V8Runtime");
        let image = crate::ModuleImage::new(
            PathBuf::from("/usr/bin/node18"),
            crate::TargetDescription::X86_64,
            crate::AddressRange {
                start: crate::ImageAddress::new(0),
                end: crate::ImageAddress::new(0x100),
            },
            crate::model::ModuleMetadata {
                extensions: vec![(microscope_lang_node::EXTENSION_TAG, encoded)],
                ..crate::model::ModuleMetadata::default()
            },
        );
        assert_eq!(
            crate::unsupported_v8_layout(&image).as_deref(),
            Some(reason)
        );
    }

    #[test]
    fn default_event_capacity_absorbs_macos_startup_module_burst() {
        // macOS Python processes load 300+ system dylibs before the first stop;
        // the default broadcast capacity must absorb a 512-event burst without lagging.
        let (tx, mut rx) = tokio::sync::broadcast::channel::<u32>(super::EVENT_CAPACITY);
        for i in 0..512_u32 {
            let _ = tx.send(i);
        }
        assert_eq!(rx.try_recv(), Ok(0));
    }
}
