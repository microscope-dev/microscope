//! The functions the wasm32 build exports. JavaScript and Rust share bytes through three
//! buffers Rust owns: JavaScript sizes `input` with `ms_input` and writes into it, makes a
//! call, then copies the answer out of `output` and `binary` before the next call. Buffers
//! are addressed by their offset in linear memory, so no pointer crosses back into Rust.
//!
//! `#[no_mangle]` is the only unsafe code: it is how a function becomes a wasm export.
#![allow(
    unsafe_code,
    reason = "#[no_mangle] is how a wasm32 function is exported"
)]

use std::cell::RefCell;

use super::{Answer, Engine, EngineError, Slot, Status};

#[derive(Default)]
struct State {
    engine: Engine,
    input: Vec<u8>,
    output: Vec<u8>,
    binary: Vec<u8>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// A buffer's offset in linear memory. Exposing its provenance lets JavaScript write
/// through it.
fn offset(buffer: &mut Vec<u8>) -> u32 {
    let at = buffer.as_mut_ptr().expose_provenance();
    let at = u32::try_from(at);
    debug_assert!(at.is_ok(), "wasm32 memory offsets fit in u32");
    at.unwrap_or(0)
}

fn length(buffer: &[u8]) -> u32 {
    u32::try_from(buffer.len()).unwrap_or(u32::MAX)
}

fn finish(state: &mut State, result: Result<Answer, EngineError>) -> u32 {
    let (status, answer) = match result {
        Ok(answer) => (Status::Ok, answer),
        Err(error) => (
            error.status,
            Answer {
                json: error.message.into_bytes(),
                binary: Vec::new(),
            },
        ),
    };
    state.output = answer.json;
    state.binary = answer.binary;
    status as u32
}

/// Sizes the input buffer to `len` zeroed bytes and returns its offset.
#[unsafe(no_mangle)]
pub extern "C" fn ms_input(len: u32) -> u32 {
    STATE.with_borrow_mut(|state| {
        state.input.clear();
        state.input.resize(len as usize, 0);
        offset(&mut state.input)
    })
}

/// Opens the capture in the input buffer: `meta_len` bytes of JSON metadata, then the file.
#[unsafe(no_mangle)]
pub extern "C" fn ms_open(slot: u32, meta_len: u32) -> u32 {
    STATE.with_borrow_mut(|state| {
        let input = std::mem::take(&mut state.input);
        let result = match input.split_at_checked(meta_len as usize) {
            Some((meta, bytes)) => state.engine.open(Slot(slot), meta, bytes),
            None => Err(EngineError {
                status: Status::Invalid,
                message: "the capture's metadata runs past its input".to_owned(),
            }),
        };
        // The file can be large; free it rather than keep it as the next input.
        drop(input);
        finish(state, result)
    })
}

/// Answers the JSON query in the input buffer about the capture in `slot`.
#[unsafe(no_mangle)]
pub extern "C" fn ms_query(slot: u32) -> u32 {
    STATE.with_borrow_mut(|state| {
        let result = state.engine.query(Slot(slot), &state.input);
        finish(state, result)
    })
}

/// Validates the JSON dashboard in the input buffer without opening a capture.
#[unsafe(no_mangle)]
pub extern "C" fn ms_validate_dashboard() -> u32 {
    STATE.with_borrow_mut(|state| {
        let result = serde_json::from_slice(&state.input)
            .map_err(|error| EngineError::invalid(error.to_string()))
            .and_then(|file| {
                microscope_data::view::validate_dashboard(&file).map_err(EngineError::invalid)
            })
            .map(|()| Answer {
                json: Vec::new(),
                binary: Vec::new(),
            });
        finish(state, result)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ms_close(slot: u32) -> u32 {
    STATE.with_borrow_mut(|state| u32::from(state.engine.close(Slot(slot))))
}

#[unsafe(no_mangle)]
pub extern "C" fn ms_output() -> u32 {
    STATE.with_borrow_mut(|state| offset(&mut state.output))
}

#[unsafe(no_mangle)]
pub extern "C" fn ms_output_len() -> u32 {
    STATE.with_borrow(|state| length(&state.output))
}

#[unsafe(no_mangle)]
pub extern "C" fn ms_binary() -> u32 {
    STATE.with_borrow_mut(|state| offset(&mut state.binary))
}

#[unsafe(no_mangle)]
pub extern "C" fn ms_binary_len() -> u32 {
    STATE.with_borrow(|state| length(&state.binary))
}
