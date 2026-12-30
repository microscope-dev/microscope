//! Wasm ABI entry points (`reserve`, `draw`, `last_panic`) and native test runner.

use std::sync::{Mutex, MutexGuard, Once, PoisonError};

use crate::context::Control;
use crate::value::{HostContext, Value};
use crate::wire::Writer;
use crate::wire_spec::{answer_tag, control_tag};
use crate::{Context, Drawing, Input, Result};

static INPUT: Mutex<Vec<u8>> = Mutex::new(Vec::new());
static OUTPUT: Mutex<Vec<u8>> = Mutex::new(Vec::new());
static PANIC: Mutex<String> = Mutex::new(String::new());

fn hold<T>(cell: &Mutex<T>) -> MutexGuard<'_, T> {
    cell.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn reserve(bytes: usize) -> usize {
    let mut input = hold(&INPUT);
    *input = vec![0; bytes];
    input.as_mut_ptr() as usize
}

/// The message of a panic, which the host asks for after a trap.
pub fn last_panic() -> u64 {
    let message = hold(&PANIC);
    (message.as_ptr() as u64) << 32 | message.len() as u64
}

type Draw = for<'a, 'b> fn(&'b Input<'a>, &'b Context<'a>) -> Result<Vec<u8>>;

pub fn answer(all: &[Draw], which: usize) -> u64 {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            let said = info.payload_as_str().unwrap_or("it panicked");
            let at = info
                .location()
                .map(|at| format!("{}:{}: ", at.file(), at.line()));
            *hold(&PANIC) = format!("{}{said}", at.unwrap_or_default());
        }));
    });
    let input = hold(&INPUT);
    let mut output = hold(&OUTPUT);
    *output = draw(all, which, &input)
        .unwrap_or_else(|why| [&[answer_tag::ERROR], why.as_bytes()].concat());
    (output.as_ptr() as u64) << 32 | output.len() as u64
}

fn draw(all: &[Draw], which: usize, bytes: &[u8]) -> Result<Vec<u8>> {
    let message = Value::read(bytes)?;
    let draw = all.get(which).ok_or("no such visualizer")?;
    #[allow(clippy::redundant_closure)]
    with(&message, |input, context| draw(input, context))
}

fn with<T>(
    message: &Value<'_>,
    then: impl for<'a> FnOnce(&Input<'a>, &Context<'a>) -> Result<T>,
) -> Result<T> {
    let host = HostContext::read(message.get("context").ok_or("no context")?)?;
    let input = Input::root(message.get("input").unwrap_or(&Value::Null), &host);
    then(&input, &Context::new(&host, message.get("state")))
}

/// Runs a visualizer outside wasm, on a whole message from the host. For tests.
pub fn run_on(
    message: &Value<'_>,
    draw: impl for<'a> Fn(&Input<'a>, &Context<'a>) -> Result<Drawing>,
) -> Result<Vec<u8>> {
    with(message, |input, context| run(&draw, input, context))
}

/// Draws, and puts the controls it asked for in front of the drawing or error.
pub fn run(
    draw: impl for<'a> Fn(&Input<'a>, &Context<'a>) -> Result<Drawing>,
    input: &Input<'_>,
    context: &Context<'_>,
) -> Result<Vec<u8>> {
    let picture = draw(input, context).and_then(Drawing::encode);
    let asked = context.asked.take();
    let picture = asked.wrong.map_or(picture, Err);
    if asked.controls.is_empty() {
        return picture;
    }

    let mut w = Writer(vec![answer_tag::CONTROLS]);
    w.count(asked.controls.len());
    for (name, control) in asked.controls {
        w.str(&name);
        match control {
            Control::Slider { least, most, now } => {
                w.byte(control_tag::SLIDER);
                w.floats(&[least, most, now]);
            }
            Control::Toggle { now } => {
                w.byte(control_tag::TOGGLE);
                w.byte(u8::from(now));
            }
            Control::Choice { options, now } => {
                w.byte(control_tag::CHOICE);
                w.count(now);
                w.count(options.len());
                for option in options {
                    w.str(option);
                }
            }
        }
    }
    w.0.extend(picture.unwrap_or_else(|why| [&[answer_tag::ERROR], why.as_bytes()].concat()));
    Ok(w.0)
}
