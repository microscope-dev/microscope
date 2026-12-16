//! Capture queries for the browser. A page's Web Worker opens `.usprof` files here and asks
//! them the same questions `microscope web` and services answer with `CaptureView`, so a
//! capture looks the same whether the browser or a server reads it.
//!
//! The engine is plain Rust so native tests can drive it; `exports` wraps it in the functions
//! the wasm32 build exports to JavaScript.

#![cfg_attr(
    not(test),
    deny(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]

#[cfg(target_arch = "wasm32")]
mod exports;

use std::collections::BTreeMap;
use std::sync::Arc;

use microscope_data::capture::file::read_budgeted;
use microscope_data::view::protocol::ProfileFile;
use microscope_data::view::{AnswerOptions, CaptureView, ViewError};
use serde::Deserialize;
use serde_json::Value;

/// The most a capture may decompress to, the same budget services gives an uploaded one.
pub const DECODE_BUDGET_BYTES: usize = 256 * 1024 * 1024;

/// Most captures a page holds open at once: a capture and the base it is compared with,
/// with room for a page that reopens one while the old copy closes.
pub const MOST_OPEN: usize = 8;

/// Where the page keeps an open capture. The page picks slots, so it never waits on the
/// engine to learn one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Slot(pub u32);

/// How a call went, as the number the wasm exports return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Status {
    Ok = 0,
    /// The request was wrong: unknown method, bad parameters, or no capture in the slot.
    Invalid = 1,
    /// The capture could not be read or the query could not be answered.
    Failed = 2,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct EngineError {
    pub status: Status,
    pub message: String,
}

impl EngineError {
    fn invalid(message: impl Into<String>) -> Self {
        Self {
            status: Status::Invalid,
            message: message.into(),
        }
    }

    fn failed(message: impl Into<String>) -> Self {
        Self {
            status: Status::Failed,
            message: message.into(),
        }
    }
}

impl From<ViewError> for EngineError {
    fn from(error: ViewError) -> Self {
        match error {
            ViewError::Invalid(message) => Self::invalid(message),
            ViewError::Failed(message) => Self::failed(message),
        }
    }
}

/// A query's answer: JSON text, and the binary columns some answers carry, such as a call
/// tree's weights.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub json: Vec<u8>,
    pub binary: Vec<u8>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenMeta {
    /// What queries call this capture, such as when another capture diffs against it.
    id: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    method: String,
    #[serde(default)]
    params: Value,
}

struct Open {
    id: String,
    view: Arc<CaptureView>,
}

#[derive(Default)]
pub struct Engine {
    open: BTreeMap<Slot, Open>,
}

impl Engine {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.open.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.open.is_empty()
    }

    /// Reads a capture into `slot`, replacing what was there. `meta` is JSON naming it:
    /// `{"id": .., "name": ..}`. Answers with the file's chunk count and whether it was cut
    /// short, since a truncated capture still opens up to its last whole chunk.
    pub fn open(&mut self, slot: Slot, meta: &[u8], bytes: &[u8]) -> Result<Answer, EngineError> {
        let meta: OpenMeta = serde_json::from_slice(meta)
            .map_err(|error| EngineError::invalid(format!("bad capture name: {error}")))?;
        if meta.id.is_empty() {
            return Err(EngineError::invalid("a capture needs an id"));
        }
        if self
            .open
            .iter()
            .any(|(other, open)| *other != slot && open.id == meta.id)
        {
            return Err(EngineError::invalid(format!(
                "another slot already holds {}",
                meta.id
            )));
        }
        if !self.open.contains_key(&slot) && self.open.len() >= MOST_OPEN {
            return Err(EngineError::invalid(format!(
                "at most {MOST_OPEN} captures can be open"
            )));
        }

        let read = read_budgeted(bytes, DECODE_BUDGET_BYTES)
            .map_err(|error| EngineError::failed(error.to_string()))?;
        let file = ProfileFile {
            bytes: u64::try_from(bytes.len()).ok(),
            chunks: u64::try_from(read.chunks).unwrap_or(u64::MAX),
            truncated: read.truncated,
        };
        let json = serde_json::to_vec(&file)
            .map_err(|error| EngineError::failed(format!("encode file: {error}")))?;
        let view = CaptureView::new(
            Arc::new(read.capture),
            meta.id.clone(),
            meta.name,
            Some(file),
        );
        self.open.insert(
            slot,
            Open {
                id: meta.id,
                view: Arc::new(view),
            },
        );
        debug_assert!(self.open.len() <= MOST_OPEN, "too many captures open");
        Ok(Answer {
            json,
            binary: Vec::new(),
        })
    }

    pub fn close(&mut self, slot: Slot) -> bool {
        self.open.remove(&slot).is_some()
    }

    /// Answers `{"method": .., "params": ..}` about the capture in `slot`, exactly as
    /// services answers POST /api/captures/:id/query. A diff's base names another open
    /// capture by its id. The static SQL catalog needs no capture.
    pub fn query(&self, slot: Slot, request: &[u8]) -> Result<Answer, EngineError> {
        let request: Request = serde_json::from_slice(request)
            .map_err(|error| EngineError::invalid(format!("bad query: {error}")))?;
        if request.method == "sqlCatalog" {
            let schema = microscope_primitives::catalog::schema_output::<Value>(None, Vec::new());
            let json = serde_json::to_vec(&schema)
                .map_err(|error| EngineError::failed(format!("encode catalog: {error}")))?;
            return Ok(Answer {
                json,
                binary: Vec::new(),
            });
        }
        let open = self.open.get(&slot).ok_or_else(|| {
            EngineError::invalid(format!("no capture is open in slot {}", slot.0))
        })?;

        let base = |id: &str| {
            self.open
                .values()
                .find(|other| other.id == id)
                .map(|other| Arc::clone(&other.view))
        };
        let options = AnswerOptions {
            base: Some(&base),
            ..AnswerOptions::hosted()
        };
        let (value, binary) = open.view.answer(&request.method, request.params, options)?;
        let json = serde_json::to_vec(&value)
            .map_err(|error| EngineError::failed(format!("encode answer: {error}")))?;
        Ok(Answer { json, binary })
    }
}

#[cfg(test)]
mod tests;
