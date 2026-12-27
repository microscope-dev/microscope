//! Out-of-process `asyncio.Task` enumeration and suspended await-chain reconstruction.
//!
//! Discovers tasks from both live per-thread and interpreter exited-thread doubly-linked lists,
//! and walks suspended coroutine stacks by reading the awaited object from each frame's stack slot.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use super::frames::Walk;
use super::objects::{Problem, malformed};
use super::threads::ThreadState;
use super::values::{Object, Values, exact};
use crate::layout::{Constant, Field};
use microscope_core::TaskState;
use microscope_core::{ThreadId, VirtualAddress};
use microscope_runtimes::runtime_model::{InterpretedFrame, RuntimeTask, TaskLabels};

const MAX_TASKS: usize = 1 << 16;

const MAX_AWAITS: usize = 1 << 10;

const MAX_AWAITERS: u64 = 64;

const MAX_STACK: u64 = 1 << 16;

pub(super) struct Tasks {
    pub(super) all: Vec<VirtualAddress>,

    pub(super) running: BTreeMap<VirtualAddress, Result<ThreadId, Problem>>,

    pub(super) gaps: Vec<Problem>,
}

pub(super) struct Awaits {
    pub(super) frames: Vec<InterpretedFrame>,
    pub(super) end: Option<Problem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Coroutine {
    Resting,

    Awaiting,
    Running,
    Finished,
}

impl Values<'_, '_> {
    pub(super) fn asyncio_tasks(&self, states: &[ThreadState]) -> Tasks {
        let mut found = Tasks {
            all: Vec::new(),
            running: BTreeMap::new(),
            gaps: Vec::new(),
        };

        found.running = self.running_tasks(states, &mut found.gaps);
        let mut interpreters = Vec::new();
        let mut listed = HashSet::new();

        for state in states {
            if !interpreters.contains(&(state.interpreter_state, state.interpreter)) {
                interpreters.push((state.interpreter_state, state.interpreter));
            }

            let whose = format!("Python native thread {}", state.native);
            self.task_list(
                (state.address, Field::ThreadAsyncioTasksHead),
                &whose,
                &mut listed,
                &mut found,
            );
        }

        for (interpreter, id) in interpreters {
            let whose = format!("interpreter {id}'s exited threads");
            self.task_list(
                (interpreter, Field::InterpreterAsyncioTasksHead),
                &whose,
                &mut listed,
                &mut found,
            );
        }

        found
    }

    pub(super) fn running_tasks(
        &self,
        states: &[ThreadState],
        gaps: &mut Vec<Problem>,
    ) -> BTreeMap<VirtualAddress, Result<ThreadId, Problem>> {
        let mut running = BTreeMap::new();
        let mut ids = None;

        for state in states {
            match self.running_task(state) {
                Ok(Some(task)) => {
                    let ids = ids.get_or_insert_with(|| {
                        let ids = super::threads::ThreadIds::new(self.reader.stop);
                        if let Err(problem) = &ids {
                            gaps.push(Arc::clone(problem));
                        }
                        ids
                    });

                    let thread = ids
                        .as_ref()
                        .map_err(Arc::clone)
                        .and_then(|ids| ids.resolve(state.native));
                    if ids.is_ok()
                        && let Err(problem) = &thread
                    {
                        gaps.push(Arc::clone(problem));
                    }

                    if let std::collections::btree_map::Entry::Vacant(slot) = running.entry(task) {
                        slot.insert(thread);
                    } else {
                        let problem: Problem =
                            "asyncio reports one task running in multiple thread states".into();
                        running.insert(task, Err(Arc::clone(&problem)));
                        gaps.push(problem);
                    }
                }
                Ok(None) => {}
                Err(problem) => gaps.push(problem),
            }
        }

        debug_assert!(
            running.len() <= states.len(),
            "{} tasks run on {} thread states",
            running.len(),
            states.len(),
        );
        running
    }

    pub(super) fn is_listed_task(&self, task: VirtualAddress) -> Result<bool, Problem> {
        let reader = &self.reader;
        if !self.is_task(task)? {
            return Ok(false);
        }

        let next = reader.offset(Field::LlistNext)?;
        let prev = reader.offset(Field::LlistPrev)?;
        let node = task.wrapping_add(reader.offset(Field::TaskNode)?);
        let after = VirtualAddress::new(reader.word(node.wrapping_add(next))?);
        let before = VirtualAddress::new(reader.word(node.wrapping_add(prev))?);
        if after == VirtualAddress::new(0) && before == VirtualAddress::new(0) {
            return Ok(false);
        }

        let back = reader.word(after.wrapping_add(prev))?;
        let forth = reader.word(before.wrapping_add(next))?;
        if back != node.get() || forth != node.get() {
            return Err(format!(
                "the task at {task:#x} lies in a list whose neighbors do not link back to it"
            )
            .into());
        }

        Ok(true)
    }

    pub(super) fn running_task(
        &self,
        state: &ThreadState,
    ) -> Result<Option<VirtualAddress>, Problem> {
        let task = self
            .reader
            .field_word(state.address, Field::ThreadAsyncioRunningTask)?;
        if task == 0 {
            return Ok(None);
        }

        let task = VirtualAddress::new(task);
        if !self.is_task(task)? {
            return Err(format!(
                "Python native thread {} runs the task at {task:#x}, which is no asyncio.Task",
                state.native
            )
            .into());
        }

        Ok(Some(task))
    }

    fn task_list(
        &self,
        (owner, field): (VirtualAddress, Field),
        whose: &str,
        listed: &mut HashSet<VirtualAddress>,
        found: &mut Tasks,
    ) {
        let mut tasks = Vec::new();
        if let Err(problem) = self.each_task((owner, field), whose, &mut tasks) {
            found.gaps.push(problem);
        }

        for task in tasks {
            if listed.insert(task) {
                found.all.push(task);
            } else {
                found.gaps.push(
                    format!("the list of {whose} tasks holds {task:#x}, which another list holds")
                        .into(),
                );
            }
        }
    }

    fn each_task(
        &self,
        (owner, field): (VirtualAddress, Field),
        whose: &str,
        tasks: &mut Vec<VirtualAddress>,
    ) -> Result<(), Problem> {
        let reader = &self.reader;
        let head = owner.wrapping_add(reader.offset(field)?);
        let next = reader.offset(Field::LlistNext)?;
        let node_offset = reader.offset(Field::TaskNode)?;
        let mut seen = HashSet::new();
        let before = tasks.len();
        let mut node = VirtualAddress::new(reader.word(head.wrapping_add(next))?);

        while node != head {
            if node == VirtualAddress::new(0) {
                return Err(format!("the list of {whose} tasks is broken").into());
            }

            if !seen.insert(node) {
                return Err(format!("the list of {whose} tasks loops").into());
            }

            if seen.len() > MAX_TASKS {
                return Err(format!("{whose} has more than {MAX_TASKS} tasks").into());
            }

            let task = VirtualAddress::new(node.get().wrapping_sub(node_offset));
            if !self.is_task(task)? {
                return Err(format!(
                    "the list of {whose} tasks holds {task:#x}, which is no asyncio.Task"
                )
                .into());
            }

            let after = VirtualAddress::new(reader.word(node.wrapping_add(next))?);
            if after == VirtualAddress::new(0) {
                return Err(format!("the list of {whose} tasks is broken").into());
            }

            tasks.push(task);
            node = after;
        }

        debug_assert_eq!(
            tasks.len() - before,
            seen.len(),
            "the list of {whose} tasks at virtual {head:#x} lists other than the nodes walked",
        );
        Ok(())
    }

    pub(super) fn is_task(&self, object: VirtualAddress) -> Result<bool, Problem> {
        let reader = &self.reader;
        let ty = VirtualAddress::new(reader.field_word(object, Field::ObjectType)?);
        let class = self.class(ty)?;
        let laid_out = match self.static_base(&class)? {
            Some(base) => self.class(base)?,
            None => class,
        };
        if laid_out.module.as_deref() != Some("_asyncio") || &*laid_out.name != "Task" {
            return Ok(false);
        }

        let size = reader.field_word(laid_out.address, Field::TypeBasicsize)?;
        Ok(reader.layout.field(Field::TaskObjectSize) == Some(size))
    }

    pub(super) fn task(
        &self,
        task: VirtualAddress,
        running: Option<&Result<ThreadId, Problem>>,
    ) -> RuntimeTask {
        let (state, detail) = match running {
            Some(Ok(_)) => (TaskState::Running, None),
            Some(Err(problem)) => (TaskState::Running, Some(Arc::clone(problem))),
            None => match self.waiting(task) {
                Ok(state) => state,
                Err(problem) => (TaskState::Unknown(problem), None),
            },
        };

        let mut labels = TaskLabels::new();
        match self.task_name(task) {
            Ok(name) => labels.push(("name".into(), name.into())),
            Err(problem) => labels.push(("name".into(), format!("<{problem}>").into())),
        }

        let parent = match self.awaiters(task) {
            Ok((awaiters, parent)) => {
                if !awaiters.is_empty() {
                    labels.push(("awaited_by".into(), awaiters.join(", ").into()));
                }
                parent.map(VirtualAddress::get)
            }
            Err(problem) => {
                labels.push(("awaited_by".into(), format!("<{problem}>").into()));
                None
            }
        };

        RuntimeTask {
            number: task.get(),
            locator: task.get(),
            state,
            detail,
            thread: running.and_then(|thread| thread.as_ref().ok().copied()),
            resume: None,
            creation: None,
            spawned: None,
            entry: None,
            parent,
            internal: false,
            labels,
            callback: None,
            stackless: false,
        }
    }

    fn waiting(&self, task: VirtualAddress) -> Result<(TaskState, Option<Arc<str>>), Problem> {
        let reader = &self.reader;
        let layout = reader.layout;
        let state = reader.field_bytes(task, Field::TaskState, 4)?;
        let state = u32::from_le_bytes(
            state
                .try_into()
                .map_err(|_| malformed(task, "asyncio.Task"))?,
        );
        let is = |constant| state == u32::from(layout.constant(constant));
        if is(Constant::FutureCancelled) || is(Constant::FutureFinished) {
            return Ok((TaskState::Exited, None));
        }

        if !is(Constant::FuturePending) {
            return Err(format!(
                "the task at {task:#x} is in future state {state}, which asyncio does not define"
            )
            .into());
        }

        let waiter = reader.field_word(task, Field::TaskFutWaiter)?;
        if waiter == 0 {
            return Ok((TaskState::Runnable, None));
        }

        let waiter = VirtualAddress::new(waiter);
        let detail = if self.is_task(waiter)? {
            format!("awaits task {}", self.task_name(waiter)?)
        } else {
            let ty = VirtualAddress::new(reader.field_word(waiter, Field::ObjectType)?);
            format!("awaits {}", self.class(ty)?.qualified())
        };
        Ok((TaskState::Blocked, Some(detail.into())))
    }

    pub(super) fn task_name(&self, task: VirtualAddress) -> Result<String, Problem> {
        let name = VirtualAddress::new(self.reader.field_word(task, Field::TaskName)?);
        match self.object(name)? {
            Object::Int { negative, digits } => exact(negative, &digits, self.shift())
                .map(|number| format!("Task-{number}"))
                .ok_or_else(|| malformed(task, "asyncio.Task")),
            Object::Str { .. } => self
                .str_text(name)
                .map(|name| name.to_string())
                .ok_or_else(|| malformed(task, "asyncio.Task")),
            _ => Err(malformed(task, "asyncio.Task")),
        }
    }

    fn awaiters(
        &self,
        task: VirtualAddress,
    ) -> Result<(Vec<String>, Option<VirtualAddress>), Problem> {
        let reader = &self.reader;
        let awaited_by = reader.field_word(task, Field::TaskAwaitedBy)?;
        if awaited_by == 0 {
            return Ok((Vec::new(), None));
        }

        let awaited_by = VirtualAddress::new(awaited_by);
        let is_set = reader.field_bytes(task, Field::TaskAwaitedByIsSet, 1)?;
        let mut awaiters = Vec::new();
        if is_set.first() == Some(&0) {
            let parent = if self.is_task(awaited_by)? {
                awaiters.push(self.task_name(awaited_by)?);
                Some(awaited_by)
            } else {
                None
            };

            return Ok((awaiters, parent));
        }

        let Object::Set {
            table, mask, used, ..
        } = self.object(awaited_by)?
        else {
            return Err(malformed(task, "asyncio.Task"));
        };

        let mut single_parent = None;
        let mut parent_count = 0_u64;
        self.set_items(
            awaited_by,
            table,
            mask,
            used,
            0..used.min(MAX_AWAITERS),
            |awaiter| {
                if self.is_task(awaiter)? {
                    awaiters.push(self.task_name(awaiter)?);
                    parent_count += 1;
                    if parent_count == 1 {
                        single_parent = Some(awaiter);
                    } else {
                        single_parent = None;
                    }
                }

                Ok(())
            },
        )?;
        if used > MAX_AWAITERS {
            single_parent = None;
            awaiters.push(format!("and {} more entries not read", used - MAX_AWAITERS));
        }

        debug_assert!(
            awaiters.len() as u64 <= MAX_AWAITERS + 1,
            "the task at virtual {task:#x} names {} awaiters",
            awaiters.len(),
        );
        Ok((awaiters, single_parent))
    }

    pub(super) fn awaits(&self, walk: &mut Walk<'_, '_>, task: VirtualAddress) -> Awaits {
        let mut frames = Vec::new();
        let end = self.each_await(walk, task, &mut frames).err();
        frames.reverse();
        if let Some(outermost) = frames.last_mut() {
            outermost.outermost = true;
        }

        Awaits { frames, end }
    }

    fn each_await(
        &self,
        walk: &mut Walk<'_, '_>,
        task: VirtualAddress,
        frames: &mut Vec<InterpretedFrame>,
    ) -> Result<(), Problem> {
        let reader = &self.reader;
        let mut seen = HashSet::new();
        let mut next = VirtualAddress::new(reader.field_word(task, Field::TaskCoro)?);

        loop {
            if !seen.insert(next) {
                return Err("the task's coroutines await each other in a loop".into());
            }

            if seen.len() > MAX_AWAITS {
                return Err(format!("the task awaits more than {MAX_AWAITS} coroutines").into());
            }

            let ty = VirtualAddress::new(reader.field_word(next, Field::ObjectType)?);
            if ty != self.types.coroutine && ty != self.types.generator {
                if frames.is_empty() {
                    return Err(format!(
                        "the task runs a `{}`, which is no coroutine",
                        self.class(ty)?.qualified()
                    )
                    .into());
                }

                return Ok(());
            }

            let frame = next.wrapping_add(reader.offset(Field::GenFrame)?);
            let state = self.coroutine(next)?;

            match state {
                Coroutine::Finished => {
                    return Err(format!("the coroutine at {next:#x} has finished").into());
                }
                Coroutine::Running => {
                    return Err(format!(
                        "the coroutine at {next:#x} is running, on no thread asyncio names"
                    )
                    .into());
                }
                Coroutine::Resting | Coroutine::Awaiting => {
                    frames.extend(walk.frame(&reader.record(frame, Field::FrameSize)?));
                }
            }

            if state == Coroutine::Resting {
                return Ok(());
            }

            next = self.awaited(frame)?;
        }
    }

    fn coroutine(&self, generator: VirtualAddress) -> Result<Coroutine, Problem> {
        let layout = self.reader.layout;
        let state = self
            .reader
            .field_bytes(generator, Field::GenFrameState, 1)?
            .first()
            .copied()
            .ok_or_else(|| malformed(generator, "coroutine"))?;
        let is = |constant| state == layout.constant(constant);
        Ok(
            if is(Constant::GeneratorYieldFrom) || is(Constant::GeneratorYieldFromLocked) {
                Coroutine::Awaiting
            } else if is(Constant::GeneratorCreated) || is(Constant::GeneratorSuspended) {
                Coroutine::Resting
            } else if is(Constant::GeneratorExecuting) {
                Coroutine::Running
            } else if is(Constant::GeneratorCompleted) || is(Constant::GeneratorCleared) {
                Coroutine::Finished
            } else {
                return Err(format!(
                    "the coroutine at {generator:#x} is in state {state}, which CPython does not define"
                )
                .into());
            },
        )
    }

    fn awaited(&self, frame: VirtualAddress) -> Result<VirtualAddress, Problem> {
        let reader = &self.reader;
        let values = frame.wrapping_add(reader.offset(Field::FrameLocalsplus)?);
        let top = reader.field_word(frame, Field::FrameStackpointer)?;
        let below = 8 * u64::from(reader.layout.constant(Constant::GeneratorAwaitedDepth));
        let bad = || -> Problem {
            format!("the frame at {frame:#x} has its stack pointer at {top:#x}, outside its stack")
                .into()
        };
        let depth = top.checked_sub(values.get()).ok_or_else(bad)?;
        if depth < below || below == 0 || !depth.is_multiple_of(8) || depth > 8 * MAX_STACK {
            return Err(bad());
        }

        debug_assert!(
            top - below >= values.get(),
            "the awaited slot of the frame at virtual {frame:#x} lies below its stack",
        );
        let bits = reader.word(VirtualAddress::new(top - below))?;
        self.reference(bits)?
            .ok_or_else(|| format!("the frame at {frame:#x} awaits nothing").into())
    }
}
