//! Recovers a Tokio task's concrete `Future` address and type from its
//! type-erased `Header` via the monomorphized `poll` function in its vtable.

use std::sync::Arc;

use super::{TokioRuntime, records};
use crate::runtime_model::futures::{self, AsyncFrameKind};
use crate::runtime_model::records::Sum;
use crate::runtime_model::{RuntimeImage, RuntimeStop};
use microscope_core::{ImageAddress, TypeReference, VirtualAddress};

#[derive(Debug, Clone)]
pub(super) struct FutureLayout {
    stage: u64,
    stages: Sum,

    future: u64,
    ty: TypeReference,
}

impl FutureLayout {
    /// Binds `Cell<T, S>` offsets by extracting the generic arguments from the
    /// vtable's `poll<T, S>` symbol, bridging from the type-erased `Header`
    /// back to the concrete future stored in `Stage::Running`.
    fn bind(image: &dyn RuntimeImage, poll: ImageAddress) -> Result<Self, Arc<str>> {
        let name = image
            .function_name(poll)
            .ok_or("the debug information names no function that polls the task")?;
        let arguments = name
            .strip_prefix("poll")
            .filter(|arguments| arguments.starts_with('<'))
            .ok_or_else(|| format!("{name} polls no task"))?;
        let cell = records::named(
            image,
            &format!("tokio::runtime::task::core::Cell{arguments}"),
        )?;
        let header = records::field(image, cell, &["header"])?;
        let stage = records::field(image, cell, &["core", "stage", "stage", "__0", "value"])?;
        let stages = records::sum(image, stage.ty)?;
        let running = stages.variant("Running")?.payload;
        let future = records::field(image, running.ty, &["__0"])?;

        Ok(Self {
            stage: stage
                .offset
                .checked_sub(header.offset)
                .ok_or("a task's stage lies before its header")?,
            future: records::within(running.offset, future.offset)?,
            stages,
            ty: future.ty,
        })
    }
}

const DRIVERS: [(&str, &str); 3] = [
    (
        "tokio::runtime::scheduler::current_thread::CoreGuard::block_on::{closure#0}",
        "future",
    ),
    ("tokio::runtime::park::CachedParkThread::block_on", "f"),
    (
        "tokio::runtime::scheduler::current_thread::CurrentThread::block_on",
        "future",
    ),
];

const POLLER: (&str, &str) = (
    "tokio::runtime::task::core::Core::poll::{closure#0}",
    "future",
);

pub(super) fn driven_future(frame: &microscope_core::StackFrame) -> Option<&'static str> {
    let path = frame_path(frame)?;
    DRIVERS
        .iter()
        .find(|(driver, _)| *driver == path)
        .map(|(_, variable)| *variable)
}

pub(super) fn polled_future(frame: &microscope_core::StackFrame) -> Option<&'static str> {
    let (poller, variable) = POLLER;
    (frame_path(frame)? == poller).then_some(variable)
}

pub(super) fn frame_path(frame: &microscope_core::StackFrame) -> Option<String> {
    let function = frame.function.as_ref()?;
    let demangled = microscope_core::demangle::demangle(function.linkage_name.as_deref()?)?;
    let path = microscope_core::demangle::rust_path(&demangled)?;
    let Some(within) = path.strip_suffix("::{{closure}}") else {
        return Some(path);
    };

    let own = function.name.split('<').next()?;
    (own.starts_with("{closure#") && own.ends_with('}')).then(|| format!("{within}::{own}"))
}

pub(super) enum Stage {
    Running {
        future: VirtualAddress,
        ty: TypeReference,
    },

    Ended(&'static str),
}

impl TokioRuntime {
    pub(super) fn future(
        &self,
        stop: &dyn RuntimeStop,
        header: VirtualAddress,
    ) -> Result<(VirtualAddress, TypeReference), Arc<str>> {
        match self.stage(stop, header)? {
            Stage::Running { future, ty } => Ok((future, ty)),
            Stage::Ended(why) => Err(why.into()),
        }
    }

    pub(super) fn stage(
        &self,
        stop: &dyn RuntimeStop,
        header: VirtualAddress,
    ) -> Result<Stage, Arc<str>> {
        let tasks = self.task_layout()?;
        let unreadable = || Arc::<str>::from(format!("the task at {header:#x} is unreadable"));

        let vtable =
            records::pointer(stop, header.wrapping_add(tasks.vtable)).ok_or_else(unreadable)?;
        let poll =
            records::pointer(stop, vtable.wrapping_add(tasks.poll)).ok_or_else(unreadable)?;
        let poll = stop.load_bias().wrapping_unload(poll);

        let layout = self
            .futures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(poll)
            .or_insert_with(|| FutureLayout::bind(self.image.as_ref(), poll))
            .clone()?;

        let stage = header.wrapping_add(layout.stage);
        let variant = layout.stages.active(stop, stage)?;
        Ok(match &*variant.name {
            "Running" => Stage::Running {
                future: stage.wrapping_add(layout.future),
                ty: layout.ty,
            },
            "Finished" => Stage::Ended("the task has finished, and holds its output"),
            _ => Stage::Ended("the task's output has been taken"),
        })
    }

    pub(super) fn entry(
        &self,
        stop: &dyn RuntimeStop,
        header: VirtualAddress,
    ) -> Option<VirtualAddress> {
        let (future, ty) = self.future(stop, header).ok()?;
        let chain = futures::walk(self.image.as_ref(), stop, future, ty);
        let outermost = chain.frames.last()?;
        let AsyncFrameKind::Coroutine { .. } = outermost.kind else {
            return None;
        };

        let body = *self
            .bodies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(outermost.ty)
            .or_insert_with(|| self.image.coroutine_body(outermost.ty))
            .as_ref()?;
        Some(stop.load_bias().wrapping_load(body))
    }
}
