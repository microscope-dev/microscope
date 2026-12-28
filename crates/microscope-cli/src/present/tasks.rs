use std::sync::Arc;

use microscope_engine::{DebuggerHandle, ExecutionContext, TaskSnapshot};

pub const TASK_PAGE: usize = 1024;

#[derive(Debug, Default)]
pub struct TaskListing {
    pub tasks: Vec<TaskSnapshot>,
    pub gaps: Vec<Arc<str>>,
    pub notes: Vec<Arc<str>>,
}

/// Paginates all tasks from `handle`, collecting tasks, gaps, and notes.
///
/// When `program_only` is true, requests user-program tasks only via
/// [`DebuggerHandle::program_tasks`]; otherwise fetches all tasks including
/// runtime-internal ones.
pub async fn list_tasks(
    handle: &DebuggerHandle,
    program_only: bool,
) -> microscope_engine::Result<TaskListing> {
    let mut listing = TaskListing::default();
    let mut from = None;

    loop {
        let page = if program_only {
            handle.program_tasks(from, TASK_PAGE).await?
        } else {
            handle.tasks(from, TASK_PAGE).await?
        };
        listing.tasks.extend(page.tasks.iter().cloned());
        listing.gaps.extend(page.gaps.iter().cloned());
        listing.notes.extend(page.notes.iter().cloned());
        match page.next {
            Some(next) => from = Some(next),
            None => return Ok(listing),
        }
    }
}

/// Returns whether a task should be shown under the given visibility settings.
#[must_use]
pub fn is_visible(
    task: &TaskSnapshot,
    include_internal: bool,
    focused: Option<ExecutionContext>,
) -> bool {
    include_internal || !task.internal || focused == Some(ExecutionContext::Task(task.id))
}

/// Orders execution contexts for display: focused first, then running on a
/// thread, then user tasks, then runtime-internal tasks.
#[must_use]
pub fn context_rank(
    context: ExecutionContext,
    focused: ExecutionContext,
    on_thread: bool,
    internal: bool,
) -> u8 {
    if context == focused {
        0
    } else if on_thread {
        1
    } else if internal {
        3
    } else {
        2
    }
}

#[cfg(test)]
mod tests {
    use microscope_engine::{RuntimeId, TaskId, ThreadId};

    use super::*;

    #[test]
    fn context_rank_orders_focused_running_user_then_internal() {
        let focused = ExecutionContext::Task(TaskId {
            runtime: RuntimeId::new(1),
            number: 1,
        });
        let other = ExecutionContext::Task(TaskId {
            runtime: RuntimeId::new(1),
            number: 2,
        });
        let thread = ExecutionContext::Thread(ThreadId::new(7));

        assert_eq!(context_rank(focused, focused, false, true), 0);
        assert_eq!(context_rank(other, focused, true, true), 1);
        assert_eq!(context_rank(thread, focused, true, false), 1);
        assert_eq!(context_rank(other, focused, false, false), 2);
        assert_eq!(context_rank(other, focused, false, true), 3);
    }
}
