//! Walks `_PyRuntime` interpreters and their `PyThreadState` lists out of process.
//!
//! Accounts for the `cframe` indirection used before `CPython` 3.13 vs direct `current_frame`
//! pointers on newer versions.

use std::collections::HashSet;

use super::objects::{Problem, Reader};
use microscope_core::VirtualAddress;
use microscope_debuginfo::image::python::Field;

const MAX_INTERPRETERS: usize = 256;
const MAX_THREAD_STATES: usize = 1 << 14;

pub(super) use crate::runtime_model::thread_ids::ThreadIds;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ThreadState {
    pub(super) address: VirtualAddress,

    pub(super) interpreter_state: VirtualAddress,
    pub(super) interpreter: i64,

    pub(super) native: u64,

    pub(super) frame: Option<VirtualAddress>,
    pub(super) base: Option<VirtualAddress>,
}

pub(super) fn thread_states(
    reader: &Reader<'_>,
    runtime: VirtualAddress,
) -> Result<(Vec<ThreadState>, Vec<Problem>), Problem> {
    let mut states = Vec::new();
    let mut gaps = Vec::new();
    let mut interpreters = HashSet::new();
    let mut next = Some(reader.field_word(runtime, Field::RuntimeInterpretersHead)?)
        .filter(|address| *address != 0)
        .map(VirtualAddress::new);

    while let Some(interpreter) = next {
        if !interpreters.insert(interpreter) {
            gaps.push("CPython's list of interpreters loops".into());
            break;
        }

        if interpreters.len() > MAX_INTERPRETERS {
            gaps.push(format!("CPython runs more than {MAX_INTERPRETERS} interpreters").into());
            break;
        }

        let id = match reader.field_word(interpreter, Field::InterpreterId) {
            Ok(id) => id.cast_signed(),
            Err(problem) => {
                gaps.push(problem);
                break;
            }
        };

        if let Err(problem) = interpreter_threads(reader, interpreter, id, &mut states) {
            gaps.push(problem);
        }

        next = match reader.field_word(interpreter, Field::InterpreterNext) {
            Ok(next) => Some(next)
                .filter(|address| *address != 0)
                .map(VirtualAddress::new),
            Err(problem) => {
                gaps.push(problem);
                break;
            }
        };
    }

    Ok((states, gaps))
}

fn interpreter_threads(
    reader: &Reader<'_>,
    interpreter: VirtualAddress,
    id: i64,
    states: &mut Vec<ThreadState>,
) -> Result<(), Problem> {
    let mut seen = HashSet::new();
    let mut next = Some(reader.field_word(interpreter, Field::InterpreterThreadsHead)?)
        .filter(|address| *address != 0)
        .map(VirtualAddress::new);

    while let Some(address) = next {
        if !seen.insert(address) {
            return Err(format!("interpreter {id}'s list of threads loops").into());
        }

        if seen.len() > MAX_THREAD_STATES {
            return Err(
                format!("interpreter {id} has more than {MAX_THREAD_STATES} threads").into(),
            );
        }

        let state = reader.record(address, Field::ThreadSize)?;
        let frame = match reader.layout.field(Field::CframeCurrentFrame) {
            Some(offset) => match state.pointer(Field::ThreadCurrentFrame)? {
                Some(cframe) => Some(reader.word(cframe.wrapping_add(offset))?),
                None => None,
            }
            .filter(|frame| *frame != 0)
            .map(VirtualAddress::new),
            None => state.pointer(Field::ThreadCurrentFrame)?,
        };

        let base = if reader.layout.has(Field::ThreadBaseFrame) {
            state.pointer(Field::ThreadBaseFrame)?
        } else {
            None
        };

        states.push(ThreadState {
            address,
            interpreter_state: interpreter,
            interpreter: id,
            native: state.word(Field::ThreadNativeId)?,
            frame,
            base,
        });
        next = state.pointer(Field::ThreadNext)?;
    }

    Ok(())
}
