//! Linear-memory exports for `visual-host.wasm`.
//!
//! Mirrors `crates/microscope-wasm/src/exports.rs`: JavaScript allocates and
//! fills `input` via `vh_input`, calls an entrypoint, and reads `output` /
//! `binary` before the next call.
//!
//! `#[no_mangle]` is the only unsafe code: it is how a function becomes a wasm export.
#![allow(
    unsafe_code,
    reason = "#[no_mangle] is how a wasm32 function is exported"
)]

use std::cell::RefCell;
use std::collections::VecDeque;

use microscope_visual::DataResult;

use super::{
    Response, Status, handle_decimate, handle_encode_value, handle_fit, handle_prepare,
    parse_result,
};

const MAX_CACHED_RESULTS: usize = 16;

#[derive(Default)]
struct State {
    input: Vec<u8>,
    output: Vec<u8>,
    binary: Vec<u8>,
    results: VecDeque<(u32, DataResult)>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn offset(buffer: &mut Vec<u8>) -> u32 {
    let at = buffer.as_mut_ptr().expose_provenance();
    let at = u32::try_from(at);
    debug_assert!(at.is_ok(), "wasm32 memory offsets fit in u32");
    at.unwrap_or(0)
}

fn length(buffer: &[u8]) -> u32 {
    u32::try_from(buffer.len()).unwrap_or(u32::MAX)
}

fn finish(state: &mut State, result: Result<Response, String>) -> u32 {
    match result {
        Ok(resp) => {
            state.output = resp.json;
            state.binary = resp.binary;
            Status::Ok as u32
        }
        Err(message) => {
            state.output = message.into_bytes();
            state.binary.clear();
            Status::Invalid as u32
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vh_input(len: u32) -> u32 {
    STATE.with_borrow_mut(|state| {
        state.input.clear();
        state.input.resize(len as usize, 0);
        offset(&mut state.input)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn vh_fit() -> u32 {
    STATE.with_borrow_mut(|state| {
        let input = std::mem::take(&mut state.input);
        let result = handle_fit(&input);
        drop(input);
        finish(state, result)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn vh_put_result(id: u32) -> u32 {
    STATE.with_borrow_mut(|state| {
        let input = std::mem::take(&mut state.input);
        let parsed = parse_result(&input);
        drop(input);
        match parsed {
            Ok(data) => {
                state.results.retain(|(existing, _)| *existing != id);
                if state.results.len() >= MAX_CACHED_RESULTS {
                    state.results.pop_front();
                }
                state.results.push_back((id, data));
                finish(state, Ok(Response::default()))
            }
            Err(err) => finish(state, Err(err)),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn vh_prepare() -> u32 {
    STATE.with_borrow_mut(|state| {
        let input = std::mem::take(&mut state.input);
        let result = handle_prepare(&input, |id| {
            state
                .results
                .iter()
                .rev()
                .find(|(k, _)| *k == id)
                .map(|(_, v)| v)
        });
        drop(input);
        finish(state, result)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn vh_decimate() -> u32 {
    STATE.with_borrow_mut(|state| {
        let input = std::mem::take(&mut state.input);
        let result = handle_decimate(&input);
        drop(input);
        finish(state, result)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn vh_encode_value(json_len: u32) -> u32 {
    STATE.with_borrow_mut(|state| {
        let input = std::mem::take(&mut state.input);
        let result = match input.split_at_checked(json_len as usize) {
            Some((json_bytes, tail)) => handle_encode_value(json_bytes, tail),
            None => Err("encode_value JSON length runs past input".to_owned()),
        };
        drop(input);
        finish(state, result)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn vh_output() -> u32 {
    STATE.with_borrow_mut(|state| offset(&mut state.output))
}

#[unsafe(no_mangle)]
pub extern "C" fn vh_output_len() -> u32 {
    STATE.with_borrow(|state| length(&state.output))
}

#[unsafe(no_mangle)]
pub extern "C" fn vh_binary() -> u32 {
    STATE.with_borrow_mut(|state| offset(&mut state.binary))
}

#[unsafe(no_mangle)]
pub extern "C" fn vh_binary_len() -> u32 {
    STATE.with_borrow(|state| length(&state.binary))
}
