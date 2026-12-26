//! Pure symbolization, ELF file location, and interpreted-stack decoding helpers
//! shared by the profiler and syscall stack unwinder.

use std::path::PathBuf;
use std::sync::Arc;

pub use microscope_debuginfo::symbolize_line::{OwnedLine, symbolize_lines};

use crate::capture::builder::{InterpretedPlace, LineInput};
use crate::debug_info::{DebugFileSearch, DebugInfo};
use crate::process_atlas::sampler_wire::{self as sampler, NO_OFFSET, PyStack, StackEnd};
use crate::runtime_model::{self, InterpretedFrame, RuntimeModel, SampledCode, SampledFrame};
use crate::{ModuleImageId, VirtualAddress};

use super::memory::LiveStop;

/// An interpreted frame paired with its native frame pointer and code address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacedFrame {
    pub frame_pointer: u64,
    pub address: VirtualAddress,
    pub functions: Vec<crate::RecordedFrame>,
}

const UNREADABLE_FRAME: &str = "[an interpreted frame whose code could not be read]";

/// Encodes `bytes` as lowercase hexadecimal.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// Decodes a non-empty even-length hexadecimal string.
#[must_use]
pub fn unhex(text: &str) -> Option<Vec<u8>> {
    (text.len().is_multiple_of(2) && !text.is_empty()).then_some(())?;
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect()
}

/// Converts a symbolized [`OwnedLine`] into a [`LineInput`] for `CaptureBuilder`.
#[must_use]
pub fn line_input(line: &OwnedLine) -> LineInput<'_> {
    LineInput {
        function: line.function(),
        file: line.file(),
        line: line.line(),
        column: line.column(),
        declared: line.declared(),
        role: crate::capture::records::role_number(line.role()),
    }
}

/// Locates and loads full [`DebugInfo`] for a previously recorded module by path/digest
/// or build-id fallback via `search`.
pub fn locate(
    path: &str,
    build_id: Option<&str>,
    digest: [u8; 16],
    id: ModuleImageId,
    search: &DebugFileSearch,
) -> Result<(PathBuf, DebugInfo), String> {
    let path = PathBuf::from(path);
    let mut why = match crate::image::backing::read_input(&path) {
        Ok((data, _)) if twox_hash::XxHash3_128::oneshot(&data).to_le_bytes() == digest => {
            return crate::debug_info::load_module_bytes(&path, &data, id, search)
                .map(|info| (path, info))
                .map_err(|error| error.to_string());
        }
        Ok(_) => "its file has changed since it was recorded".to_owned(),
        Err(_) => "its file is gone".to_owned(),
    };

    let Some(build_id) = build_id.and_then(unhex) else {
        why.push_str(", and it has no build id");
        return Err(why);
    };

    let Some(file) = search.with_build_id(&build_id) else {
        why.push_str(", and no debug directory or server has its build id");
        return Err(why);
    };

    crate::debug_info::load_module_bytes(&file.path, &file.data, id, search)
        .map(|info| (file.path, info))
        .map_err(|error| error.to_string())
}

/// An interpreted frame captured in a wait/syscall/profiler stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterpretedWait {
    pub function: Arc<str>,
    pub file: Option<Arc<str>>,
    pub line: u32,
    pub first_line: Option<u32>,
    pub declared_in: Option<Arc<str>>,
}

impl InterpretedWait {
    #[must_use]
    pub fn of(recorded: Option<&crate::RecordedFrame>) -> Self {
        recorded.map_or_else(Self::unreadable, |recorded| Self {
            function: Arc::clone(&recorded.function),
            file: recorded.place.as_ref().map(|place| Arc::clone(&place.path)),
            line: recorded.place.as_ref().map_or(0, |place| place.line),
            first_line: recorded.first_line,
            declared_in: recorded.declared_in.clone(),
        })
    }

    #[must_use]
    pub fn of_frame(frame: &runtime_model::InterpretedFrame) -> Self {
        frame
            .function
            .as_ref()
            .map_or_else(Self::unreadable, |function| Self {
                function: Arc::clone(function),
                file: frame.place.as_ref().map(|place| Arc::clone(&place.path)),
                line: frame.place.as_ref().map_or(0, |place| place.line),
                first_line: frame.first_line,
                declared_in: None,
            })
    }

    fn unreadable() -> Self {
        Self {
            function: UNREADABLE_FRAME.into(),
            file: None,
            line: 0,
            first_line: None,
            declared_in: None,
        }
    }

    #[must_use]
    pub fn place(&self) -> InterpretedPlace<'_> {
        InterpretedPlace {
            function: &self.function,
            file: self.file.as_deref(),
            line: self.line,
            declared: self
                .file
                .as_deref()
                .or(self.declared_in.as_deref())
                .zip(self.first_line),
        }
    }
}

/// Decoded BPF-sampled interpreted stack.
#[derive(Debug, PartialEq, Eq)]
pub enum Sampled {
    None,
    Unknown,
    Frames {
        frames: Vec<InterpretedFrame>,
        ended: bool,
    },
    Placed {
        frames: Vec<PlacedFrame>,
        ended: bool,
        unreadable: bool,
    },
}

/// Converts raw BPF-walked Python/V8 stack frames into `runtime_model::SampledFrame`s.
#[must_use]
pub fn sampled_frames(stack: &PyStack<'_>) -> Vec<SampledFrame> {
    stack
        .frames
        .iter()
        .map(|frame| SampledFrame {
            code: VirtualAddress::new(frame.code),
            proof: SampledCode {
                qualname: frame.qualname,
                linetable: frame.linetable,
                first_line: frame.first_line,
            },
            offset: (frame.offset != NO_OFFSET).then_some(i64::from(frame.offset)),
            owner: frame.owner,
            function: (frame.function != 0).then_some(frame.function),
        })
        .collect()
}

/// Decodes a BPF-sampled interpreted stack record using a caller-supplied frame resolver.
pub fn read_record_with(
    sampled_frames_fn: impl FnOnce(
        &LiveStop<'_>,
        &[SampledFrame],
    ) -> (Vec<InterpretedFrame>, Option<Arc<str>>),
    stop: &LiveStop<'_>,
    record: Option<&[u8]>,
) -> Sampled {
    let Some(stack) = record.and_then(|bytes| sampler::decode(bytes).ok()) else {
        return Sampled::Unknown;
    };

    let ended = match stack.end {
        StackEnd::NoLayout | StackEnd::NoThread | StackEnd::Stale => return Sampled::Unknown,
        StackEnd::Complete => false,
        StackEnd::Bounded | StackEnd::Unreadable | StackEnd::BeforeBase => true,
    };

    let (frames, end) = sampled_frames_fn(stop, &sampled_frames(&stack));
    Sampled::Frames {
        frames,
        ended: ended || end.is_some(),
    }
}

/// Decodes a BPF-sampled interpreted stack record through `model`.
#[must_use]
pub fn read_record(
    model: &dyn RuntimeModel,
    stop: &LiveStop<'_>,
    record: Option<&[u8]>,
) -> Sampled {
    read_record_with(
        |stop, frames| {
            model.interpreted_runtime().map_or_else(
                || {
                    (
                        Vec::new(),
                        Some("the runtime reads no sampled frames".into()),
                    )
                },
                |interp| interp.sampled_frames(stop, frames),
            )
        },
        stop,
        record,
    )
}

/// Matches walked `(fp, ip)` interpreted frames to indices in a native `(ip, fp)` stack.
#[must_use]
pub fn positions(
    natives: &[(VirtualAddress, Option<u64>)],
    frames: &[(u64, VirtualAddress)],
) -> Vec<usize> {
    let mut next = 0;
    frames
        .iter()
        .map(|&(fp, address)| {
            let found = natives
                .iter()
                .enumerate()
                .skip(next)
                .find(|(_, (native, pointer))| {
                    (*native == address
                        || *native == VirtualAddress::new(address.get().wrapping_add(1)))
                        && pointer.is_none_or(|pointer| pointer == fp)
                })
                .map(|(index, _)| index);
            found.map_or(natives.len(), |index| {
                next = index + 1;
                index
            })
        })
        .collect()
}

/// Classification of a native frame with respect to V8 execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeV8 {
    /// Not V8 JIT or builtins code (e.g. C++ runtime, libc, `_start`).
    None,
    /// V8 C++-to-JS entry trampoline or microtask/promise-job dispatcher
    /// (`Builtins_JSEntry*`, `Builtins_JSConstructEntry*`,
    /// `Builtins_JSRunMicrotasksEntry`, `Builtins_RunMicrotasks*`,
    /// `Builtins_Promise*Job`, `Builtins_Async*Await*Closure`) that legitimately
    /// sits outer to the outermost JS frame.
    Entry,
    /// Active V8 JavaScript or non-entry builtin frame (JIT code, Ignition trampoline, etc.).
    Active,
}

/// Returns `true` for V8 builtins that enter JavaScript from C++ (or dispatch
/// microtasks and promise/async reaction jobs from C++ into JS) and therefore
/// legitimately sit outer to the outermost walked JS frame.
#[must_use]
pub fn is_v8_entry_builtin(name: &str) -> bool {
    matches!(
        name,
        "Builtins_JSEntry"
            | "Builtins_JSEntryTrampoline"
            | "Builtins_JSConstructEntry"
            | "Builtins_JSConstructEntryTrampoline"
            | "Builtins_JSRunMicrotasksEntry"
            | "Builtins_RunMicrotasks"
            | "Builtins_RunMicrotasksTrampoline"
            | "Builtins_PromiseFulfillReactionJob"
            | "Builtins_PromiseRejectReactionJob"
            | "Builtins_PromiseResolveThenableJob"
            | "Builtins_AsyncFunctionAwaitResolveClosure"
            | "Builtins_AsyncFunctionAwaitRejectClosure"
            | "Builtins_AsyncGeneratorAwaitResolveClosure"
            | "Builtins_AsyncGeneratorAwaitRejectClosure"
            | "Builtins_AsyncGeneratorYieldWithAwaitResolveClosure"
    )
}

/// Cross-checks a `V8_END_UNREADABLE` walk against the DWARF-unwound native stack.
///
/// On distributions whose libc is built without frame pointers (e.g. Debian/Alpine),
/// `v8_walk` walks all JS frames cleanly and only hits `V8_END_UNREADABLE` above `main`.
/// When the native stack reached `StackEnd::Complete` and no active V8 frames remain
/// outer to the outermost walked JS frame, the JS walk is complete and not truncated.
///
/// Genuine mid-JS truncation, broken re-entrant JS->C++->JS walks, `INTERRUPTED_ENTERING`,
/// and incomplete native stacks remain marked truncated.
#[must_use]
pub fn v8_unreadable_truncated(
    native_complete: bool,
    natives: &[(VirtualAddress, Option<u64>, NativeV8)],
    walked: &[(u64, VirtualAddress)],
) -> bool {
    let runs_v8 = natives.iter().any(|(_, _, kind)| *kind != NativeV8::None);
    if !runs_v8 {
        return false;
    }
    if !native_complete {
        return true;
    }
    if walked.is_empty() {
        return natives.iter().any(|(_, _, kind)| *kind == NativeV8::Active);
    }

    let native_pairs: Vec<_> = natives.iter().map(|&(addr, fp, _)| (addr, fp)).collect();
    let matched = positions(&native_pairs, walked);
    let matched_idx = matched.last().copied().filter(|&idx| idx < natives.len());
    // A leaf builtin prologue/epilogue (such as `Builtins_CEntry_*` after
    // `leave` and before `ret`) can share its caller's `%rbp`. Advance to the
    // outermost native frame with that exact frame pointer so the caller frame
    // already represented by `walked.last()` is not mistaken for an unwalked
    // outer V8 frame.
    let fp_idx = walked
        .last()
        .map(|&(fp, _)| fp)
        .filter(|&fp| fp != 0)
        .and_then(|fp| natives.iter().rposition(|&(_, nfp, _)| nfp == Some(fp)));
    let Some(last_idx) = matched_idx.max(fp_idx) else {
        return true;
    };

    natives
        .get(last_idx + 1..)
        .unwrap_or_default()
        .iter()
        .any(|(_, _, kind)| *kind == NativeV8::Active)
}
