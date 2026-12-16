//! Rust standard library runtime model.
//!
//! Detects `rustc`-built binaries, hooks Rust panic entry points to decode
//! `PanicPayload` trait objects via their vtable's first method symbol, and
//! classifies standard library frames and source paths.

use std::collections::BTreeSet;
use std::path::{Component, Path};
use std::sync::Arc;

use super::{
    Crossing, Partial, RuntimeException, RuntimeHook, RuntimeImage, RuntimeModel, RuntimeSignals,
    RuntimeStop, StartedTask, StoredValue, TaskContext, TaskPage, TaskRef, TaskStarter,
    ThreadActivity,
};

use microscope_core::{
    ExceptionFilter, ImageAddress, LanguageExceptionKind, StackSegment, ThreadId, VirtualAddress,
};
use microscope_debuginfo::unwind::{ARGUMENTS, RegisterFile};

pub const EXCEPTION_FILTERS: [ExceptionFilter; 1] = [PANIC];

const PANIC: ExceptionFilter = ExceptionFilter {
    id: "rust-panic",
    language: "Rust",
    kind: LanguageExceptionKind::Raised,
    label: "Rust panics",
    description: "Stop wherever a panic begins, before anything catches it, with the frame that \
                  panicked selected",
    default: true,
};

const VTABLE_SIZE: u64 = 8;
const VTABLE_FIRST_METHOD: u64 = 24;

/// Sentinel `String` capacity used by `FormatStringPayload` before a panic
/// hook formats the message.
const NO_STRING: u64 = 1 << 63;

const MAX_MESSAGE: u64 = 1 << 16;

pub fn has_panic_hook(image: &microscope_debuginfo::ModuleImage) -> bool {
    microscope_core::rust_names::RUST_PANIC.iter().any(|name| {
        image.functions_located(name, None).is_ok()
            || image.symbols_answering(name).next().is_some()
    })
}

pub fn detect(image: &Arc<dyn RuntimeImage + Send + Sync>) -> Option<Arc<dyn RuntimeModel>> {
    let rust = image
        .producers()
        .iter()
        .any(|producer| producer.contains("rustc version "));
    if !rust {
        return None;
    }

    let (panic, abi) = microscope_core::rust_names::RUST_PANIC
        .iter()
        .find_map(|&name| Some((image.function_answering(name)?, PanicAbi::for_symbol(name))))?;
    Some(Arc::new(RustRuntime {
        image: Arc::clone(image),
        hooks: [RuntimeHook {
            filter: &PANIC,
            address: panic.address,
        }],
        abi,
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanicAbi {
    BoxedPayload,
    CorePanicFmt,
    BeginUnwind,
}

impl PanicAbi {
    fn for_symbol(name: &str) -> Self {
        match name {
            "core::panicking::panic_fmt" => Self::CorePanicFmt,
            "__rustc::rust_begin_unwind" | "rust_begin_unwind" => Self::BeginUnwind,
            _ => Self::BoxedPayload,
        }
    }
}

#[derive(Debug)]
struct RustRuntime {
    image: Arc<dyn RuntimeImage + Send + Sync>,
    hooks: [RuntimeHook; 1],
    abi: PanicAbi,
}

struct Payload<'a> {
    stop: &'a dyn RuntimeStop,
    image: &'a (dyn RuntimeImage + Send + Sync),
}

impl Payload<'_> {
    fn word(&self, address: u64) -> Result<u64, Arc<str>> {
        let mut bytes = [0; 8];
        self.stop
            .read(VirtualAddress::new(address), &mut bytes)
            .then(|| u64::from_le_bytes(bytes))
            .ok_or_else(|| format!("the panic's memory at {address:#x} is unreadable").into())
    }

    fn implementer(&self, vtable: u64, slot: u64) -> Result<String, Arc<str>> {
        let method = self.word(past(vtable, slot)?)?;
        let address = self
            .stop
            .load_bias()
            .unload(VirtualAddress::new(method))
            .ok_or("the panic's vtable points outside the program")?;
        let symbol = self.image.symbol_at(address).ok_or_else(|| {
            Arc::<str>::from(format!("no symbol names the method at {method:#x}"))
        })?;
        let implementer = implementer(&symbol).ok_or_else(|| format!("the panic's `{symbol}`"))?;

        let mut generics = self.image.function_generics(address);
        if generics.is_empty() {
            generics = named_generics(implementer, self.image.function_name(address).as_deref());
        }

        Ok(substituted(implementer, &generics))
    }

    fn text(&self, pointer: u64, length: u64) -> Result<String, Arc<str>> {
        if length > MAX_MESSAGE {
            return Err(format!("the message is {length} bytes long").into());
        }

        let mut bytes = vec![0; usize::try_from(length).map_err(|_| "a long message")?];
        if !self.stop.read(VirtualAddress::new(pointer), &mut bytes) {
            return Err(format!("the message at {pointer:#x} is unreadable").into());
        }

        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn str(&self, at: u64) -> Result<String, Arc<str>> {
        self.text(self.word(at)?, self.word(past(at, 8)?)?)
    }

    fn string(&self, at: u64) -> Result<Option<String>, Arc<str>> {
        let capacity = self.word(at)?;
        if capacity == NO_STRING {
            return Ok(None);
        }

        self.text(self.word(past(at, 8)?)?, self.word(past(at, 16)?)?)
            .map(Some)
    }

    fn message(&self, ty: &str, at: u64) -> Result<Option<String>, Arc<str>> {
        match ty {
            "&str" => self.str(at).map(Some),
            "alloc::string::String" => self.string(at),
            _ => Ok(None),
        }
    }

    /// Identifies the concrete `PanicPayload` type from the vtable's first
    /// method symbol and reads its message or value expression from `data`.
    ///
    /// Legacy Rust symbol mangling omits concrete generic arguments on trait
    /// impls, so generic parameters are substituted from DWARF or the function
    /// name before matching.
    fn report(&self, data: u64, vtable: u64) -> Result<RuntimeException, Arc<str>> {
        let ty = self.implementer(vtable, VTABLE_FIRST_METHOD)?;
        let ty = ty.as_str();
        let message = |text: String| RuntimeException {
            message: format!("panicked: {text}").into(),
            value: None,
        };

        let path = ty.split('<').next().unwrap_or(ty);
        match path.rsplit("::").next() {
            Some("FormatStringPayload") => self
                .string(data)?
                .map(message)
                .ok_or_else(|| "no panic hook formatted the message".into()),
            Some("StaticStrPayload") => self.str(data).map(message),
            Some("Payload") => {
                let held = argument(ty).ok_or_else(|| format!("the payload is a `{ty}`"))?;

                Ok(self.message(held, data)?.map_or_else(
                    || RuntimeException {
                        message: format!("panicked with a value of type {held}").into(),
                        value: Some(format!("(*({}*){data:#x}).inner", quoted(ty)).into()),
                    },
                    message,
                ))
            }
            Some("RewrapBox") => {
                let (inner, any) = (self.word(data)?, self.word(past(data, 8)?)?);
                let held = self.implementer(any, VTABLE_FIRST_METHOD)?;
                let held = held.as_str();
                Ok(RuntimeException {
                    message: self
                        .message(held, inner)?
                        .map_or_else(
                            || format!("panic resumed with a value of type {held}"),
                            |text| format!("panic resumed: {text}"),
                        )
                        .into(),
                    value: None,
                })
            }
            _ => Err(format!("its payload is a `{ty}`, which microscope does not read").into()),
        }
    }
}

fn past(address: u64, offset: u64) -> Result<u64, Arc<str>> {
    address.checked_add(offset).ok_or_else(|| {
        format!("the panic's memory at {address:#x} + {offset} is past the address space").into()
    })
}

fn implementer(method: &str) -> Option<&str> {
    let inner = method.strip_prefix('<')?;
    let mut depth = 0_usize;
    for (at, character) in inner.char_indices() {
        match character {
            '<' => depth += 1,
            '>' => depth = depth.checked_sub(1)?,
            ' ' if depth == 0 && inner[at..].starts_with(" as ") => return Some(&inner[..at]),
            _ => {}
        }
    }

    None
}

fn substituted(ty: &str, generics: &[(Arc<str>, String)]) -> String {
    let mut out = String::with_capacity(ty.len());
    let mut rest = ty;
    while let Some(start) = rest.find(|c: char| c.is_alphanumeric() || c == '_') {
        out.push_str(&rest[..start]);
        let word = &rest[start..];
        let end = word
            .find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(word.len());
        let (word, after) = word.split_at(end);
        let qualified = out.ends_with("::") || after.starts_with("::");
        match generics.iter().find(|(name, _)| **name == *word) {
            Some((_, argument)) if !qualified => out.push_str(argument),
            _ => out.push_str(word),
        }

        rest = after;
    }

    out.push_str(rest);
    out
}

fn named_generics(ty: &str, name: Option<&str>) -> Vec<(Arc<str>, String)> {
    let mut parameters = BTreeSet::new();
    let mut rest = ty;
    while let Some(start) = rest.find(|c: char| c.is_alphanumeric() || c == '_') {
        let before = &rest[..start];
        let word = &rest[start..];
        let end = word
            .find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(word.len());
        let (word, after) = word.split_at(end);
        let qualified = before.ends_with("::") || after.starts_with("::");
        if !qualified && word.starts_with(|c: char| c.is_ascii_uppercase()) {
            parameters.insert(word);
        }
        rest = after;
    }

    let arguments = name.and_then(argument).filter(|arguments| {
        let mut depth = 0_usize;
        arguments.chars().all(|c| {
            match c {
                '<' | '(' | '[' => depth += 1,
                '>' | ')' | ']' => depth = depth.saturating_sub(1),
                _ => {}
            }
            !(c == ',' && depth == 0)
        })
    });

    match (parameters.len(), parameters.first(), arguments) {
        (1, Some(parameter), Some(argument)) => {
            vec![(Arc::from(*parameter), argument.to_owned())]
        }
        _ => Vec::new(),
    }
}

fn quoted(ty: &str) -> String {
    let generic = ty.find('<').unwrap_or(ty.len());
    let last = ty[..generic].rfind("::").map_or(0, |at| at + 2);
    format!("{}`{}`", &ty[..last], &ty[last..])
}

fn argument(ty: &str) -> Option<&str> {
    let (_, rest) = ty.split_once('<')?;
    rest.strip_suffix('>')
}

impl RuntimeModel for RustRuntime {
    fn tasks(
        &self,
        _stop: &dyn RuntimeStop,
        _start: u64,
        _limit: usize,
        _program_only: bool,
    ) -> Partial<TaskPage> {
        Partial {
            value: TaskPage {
                tasks: Vec::new(),
                next: None,
            },
            gaps: Vec::new(),
        }
    }

    fn thread_activity(&self, _stop: &dyn RuntimeStop, _thread: ThreadId) -> ThreadActivity {
        ThreadActivity::Outside
    }

    fn task_context(
        &self,
        _stop: &dyn RuntimeStop,
        _task: TaskRef,
    ) -> Result<Option<TaskContext>, Arc<str>> {
        Ok(None)
    }

    fn thread_stacks(
        &self,
        _stop: &dyn RuntimeStop,
        _thread: ThreadId,
    ) -> Result<Vec<(std::ops::Range<u64>, StackSegment)>, Arc<str>> {
        Ok(Vec::new())
    }

    fn cross(
        &self,
        _stop: &dyn RuntimeStop,
        _thread: ThreadId,
        _frame: &RegisterFile,
        _after_call: bool,
    ) -> Result<Crossing, Arc<str>> {
        Ok(Crossing::Stay)
    }

    fn signals(&self) -> RuntimeSignals {
        RuntimeSignals::default()
    }

    fn hooks(&self) -> &[RuntimeHook] {
        &self.hooks
    }

    fn exception(
        &self,
        stop: &dyn RuntimeStop,
        _hook: ImageAddress,
        registers: &RegisterFile,
    ) -> Result<RuntimeException, Arc<str>> {
        match self.abi {
            PanicAbi::BeginUnwind => Ok(RuntimeException {
                message: "panicked".into(),
                value: None,
            }),
            PanicAbi::CorePanicFmt => {
                if let (Some(ptr), Some(tagged_len)) =
                    (registers.get(ARGUMENTS[0]), registers.get(ARGUMENTS[1]))
                    && (tagged_len & 1) == 1
                {
                    let len = tagged_len >> 1;
                    if len <= MAX_MESSAGE
                        && stop.load_bias().unload(VirtualAddress::new(ptr)).is_some()
                        && let Ok(byte_len) = usize::try_from(len)
                    {
                        let mut bytes = vec![0; byte_len];
                        if stop.read(VirtualAddress::new(ptr), &mut bytes)
                            && let Ok(text) = std::str::from_utf8(&bytes)
                        {
                            return Ok(RuntimeException {
                                message: format!("panicked: {text}").into(),
                                value: None,
                            });
                        }
                    }
                }
                Ok(RuntimeException {
                    message: "panicked".into(),
                    value: None,
                })
            }
            PanicAbi::BoxedPayload => {
                let argument = |register| {
                    registers
                        .get(register)
                        .ok_or_else(|| Arc::<str>::from("the panic's payload is unavailable"))
                };

                let payload = Payload {
                    stop,
                    image: self.image.as_ref(),
                };

                let (data, vtable) = (argument(ARGUMENTS[0])?, argument(ARGUMENTS[1])?);

                let size = payload.word(past(vtable, VTABLE_SIZE)?)?;
                if size > 1 << 12 {
                    return Err(format!("the payload claims to be {size} bytes").into());
                }

                payload.report(data, vtable)
            }
        }
    }

    fn dynamic_value(
        &self,
        _stop: &dyn RuntimeStop,
        _representation: &str,
        _value: StoredValue<'_>,
    ) -> Option<Result<super::DynamicValue, Arc<str>>> {
        None
    }

    fn stack_mover(&self) -> Option<ImageAddress> {
        None
    }

    fn moving_task(
        &self,
        _stop: &dyn RuntimeStop,
        _registers: &RegisterFile,
    ) -> Result<u64, Arc<str>> {
        Err("Rust's standard library moves no task".into())
    }

    fn task_stack(
        &self,
        _stop: &dyn RuntimeStop,
        _task: TaskRef,
    ) -> Result<Option<std::ops::Range<u64>>, Arc<str>> {
        Ok(None)
    }

    fn call_out(
        &self,
        _entry: ImageAddress,
        _registers: &RegisterFile,
    ) -> Option<Result<VirtualAddress, Arc<str>>> {
        None
    }

    fn task_starters(&self) -> Vec<TaskStarter> {
        Vec::new()
    }

    fn started_task(
        &self,
        _stop: &dyn RuntimeStop,
        _starter: ImageAddress,
        _registers: &RegisterFile,
    ) -> Result<Option<StartedTask>, Arc<str>> {
        Err("Rust's standard library starts no task".into())
    }

    fn task_noun(&self) -> &'static str {
        "task"
    }

    fn own_source(&self, path: &Path) -> bool {
        standard_library(path)
    }
}

/// Returns whether a demangled Rust symbol belongs entirely to `std`, `core`,
/// or `alloc`.
///
/// For trait impls (`<Self as Trait>::method`), both `Self` and `Trait` must
/// be standard library types so user impls of standard traits are not hidden.
#[must_use]
pub fn standard_library_function(name: &str) -> bool {
    let standard = |path: &str| {
        let path = path.trim_start_matches('&');
        let path = path.strip_prefix("mut ").unwrap_or(path);
        let path = path.strip_prefix("dyn ").unwrap_or(path);
        ["std::", "core::", "alloc::"]
            .iter()
            .any(|krate| path.starts_with(krate))
    };
    let Some(inner) = name.strip_prefix('<') else {
        return standard(name);
    };

    let mut depth = 0_usize;
    let mut trait_at = None;
    let mut end = inner.len();
    for (at, byte) in inner.bytes().enumerate() {
        match byte {
            b'<' => depth += 1,
            b'>' if depth == 0 => {
                end = at;
                break;
            }
            b'>' => depth -= 1,
            b' ' if depth == 0 && trait_at.is_none() && inner[at..].starts_with(" as ") => {
                trait_at = Some(at);
            }
            _ => {}
        }
    }

    trait_at.map_or_else(
        || standard(&inner[..end]),
        |at| standard(&inner[..at]) && standard(&inner[at + 4..end]),
    )
}

#[must_use]
pub fn standard_library(path: &Path) -> bool {
    let parts = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>();
    parts.iter().enumerate().any(|(at, part)| {
        let toolchain = match at.checked_sub(3).and_then(|start| parts.get(start..at)) {
            Some([_, "rustc", commit]) => commit.len() == 40,
            Some(["rustlib", "src", "rust"]) => true,
            _ => at == 2 && matches!(parts.as_slice(), ["rustc", commit, ..] if commit.len() == 40),
        };
        *part == "library"
            && toolchain
            && parts.get(at + 1).is_some_and(|krate| {
                matches!(
                    *krate,
                    "core" | "alloc" | "std" | "panic_unwind" | "panic_abort"
                )
            })
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use proptest::prelude::*;

    use super::*;
    use crate::runtime_model::{ImageSymbol, Member};
    use crate::test_strategies::hostile_address;
    use microscope_core::IntegerValue;

    const DATA: u64 = 0x1000;
    const VTABLE: u64 = 0x2000;
    const ANY_VTABLE: u64 = 0x3000;
    const STRING: u64 = 0x4000;
    const TEXT: u64 = 0x5000;

    const METHODS: [(u64, &str); 3] = [
        (
            0x10_0000,
            "<std::panicking::begin_panic_handler::FormatStringPayload as \
             core::panic::PanicPayload>::fmt",
        ),
        (
            0x10_0100,
            "<std::panicking::begin_panic_handler::StaticStrPayload as \
             core::panic::PanicPayload>::fmt",
        ),
        (
            0x10_0200,
            "<std::panicking::resume_unwind::RewrapBox as core::panic::PanicPayload>::fmt",
        ),
    ];
    const STRING_TYPE_ID: (u64, &str) = (
        0x10_0300,
        "<alloc::string::String as core::any::Any>::type_id",
    );

    #[derive(Debug)]
    struct Symbols;

    impl RuntimeImage for Symbols {
        fn producers(&self) -> Vec<&str> {
            Vec::new()
        }

        fn constant(&self, _name: &str) -> Option<IntegerValue> {
            None
        }

        fn symbol(&self, _name: &str) -> Option<ImageSymbol> {
            None
        }

        fn function_answering(&self, _name: &str) -> Option<ImageSymbol> {
            None
        }

        fn symbol_at(&self, address: ImageAddress) -> Option<Arc<str>> {
            METHODS
                .into_iter()
                .chain([STRING_TYPE_ID])
                .find(|(at, _)| *at == address.get())
                .map(|(_, symbol)| symbol.into())
        }

        fn has_function(&self, _name: &str) -> bool {
            false
        }

        fn function_body(&self, _name: &str) -> Option<ImageAddress> {
            None
        }

        fn member(&self, _type_name: &str, _path: &[&str]) -> Option<Member> {
            None
        }

        fn function_name(&self, _address: ImageAddress) -> Option<Arc<str>> {
            None
        }

        fn thread_local(
            &self,
            _name: &str,
        ) -> Option<Result<microscope_debuginfo::ThreadLocal, Arc<str>>> {
            None
        }
    }

    #[derive(Default)]
    struct Memory(BTreeMap<u64, u8>);

    impl Memory {
        fn word(&mut self, address: u64, value: u64) {
            self.bytes(address, &value.to_le_bytes());
        }

        fn bytes(&mut self, address: u64, bytes: &[u8]) {
            for (at, byte) in (address..).zip(bytes) {
                self.0.insert(at, *byte);
            }
        }
    }

    impl RuntimeStop for Memory {
        fn read(&self, address: VirtualAddress, bytes: &mut [u8]) -> bool {
            for (index, byte) in (0..).zip(bytes.iter_mut()) {
                let Some(read) = address
                    .get()
                    .checked_add(index)
                    .and_then(|at| self.0.get(&at))
                else {
                    return false;
                };
                *byte = *read;
            }

            true
        }

        fn thread_pointer(&self, _thread: ThreadId) -> Option<u64> {
            None
        }

        fn instruction(&self, _thread: ThreadId) -> Option<VirtualAddress> {
            None
        }

        fn load_bias(&self) -> microscope_core::LoadBias {
            microscope_core::LoadBias::default()
        }

        fn threads(&self) -> Vec<ThreadId> {
            Vec::new()
        }
    }

    fn reported(memory: &Memory, data: u64, vtable: u64) -> Result<RuntimeException, Arc<str>> {
        let runtime = RustRuntime {
            image: Arc::new(Symbols),
            hooks: [RuntimeHook {
                filter: &PANIC,
                address: ImageAddress::new(0),
            }],
            abi: PanicAbi::BoxedPayload,
        };
        let registers = RegisterFile::new([(ARGUMENTS[0], data), (ARGUMENTS[1], vtable)]);
        runtime.exception(memory, ImageAddress::new(0), &registers)
    }

    fn payload(kind: usize, text: u64, string: u64, any: u64) -> Memory {
        let mut memory = Memory::default();
        memory.word(VTABLE + VTABLE_SIZE, 24);
        memory.word(VTABLE + VTABLE_FIRST_METHOD, METHODS[kind].0);
        memory.word(ANY_VTABLE + VTABLE_FIRST_METHOD, STRING_TYPE_ID.0);
        memory.bytes(TEXT, b"boom");
        match kind {
            0 => [5, text, 4].iter().zip(0..).for_each(|(word, index)| {
                memory.word(DATA + 8 * index, *word);
            }),
            1 => [text, 4].iter().zip(0..).for_each(|(word, index)| {
                memory.word(DATA + 8 * index, *word);
            }),
            _ => {
                memory.word(DATA, string);
                memory.word(DATA + 8, any);
                [5, text, 4].iter().zip(0..).for_each(|(word, index)| {
                    memory.word(STRING + 8 * index, *word);
                });
            }
        }

        memory
    }

    #[test]
    fn a_payload_at_the_top_of_memory_is_unreadable() {
        let memory = payload(0, TEXT, STRING, ANY_VTABLE);
        assert!(reported(&memory, DATA, u64::MAX).is_err());
        assert!(reported(&memory, DATA, u64::MAX - 3).is_err());
        assert!(reported(&memory, u64::MAX - 3, VTABLE).is_err());
    }

    #[test]
    fn core_panic_fmt_and_begin_unwind_report_cleanly_without_vtable() {
        let mut memory = Memory::default();
        memory.bytes(TEXT, b"no_std boom");

        let core_runtime = RustRuntime {
            image: Arc::new(Symbols),
            hooks: [RuntimeHook {
                filter: &PANIC,
                address: ImageAddress::new(0),
            }],
            abi: PanicAbi::CorePanicFmt,
        };
        let static_regs =
            RegisterFile::new([(ARGUMENTS[0], TEXT), (ARGUMENTS[1], (11_u64 << 1) | 1)]);
        assert_eq!(
            core_runtime
                .exception(&memory, ImageAddress::new(0), &static_regs)
                .map(|e| e.message),
            Ok("panicked: no_std boom".into())
        );

        let fmt_regs = RegisterFile::new([(ARGUMENTS[0], TEXT), (ARGUMENTS[1], 0x20_0000)]);
        assert_eq!(
            core_runtime
                .exception(&memory, ImageAddress::new(0), &fmt_regs)
                .map(|e| e.message),
            Ok("panicked".into())
        );

        let unwind_runtime = RustRuntime {
            image: Arc::new(Symbols),
            hooks: [RuntimeHook {
                filter: &PANIC,
                address: ImageAddress::new(0),
            }],
            abi: PanicAbi::BeginUnwind,
        };
        assert_eq!(
            unwind_runtime
                .exception(&memory, ImageAddress::new(0), &fmt_regs)
                .map(|e| e.message),
            Ok("panicked".into())
        );
    }

    proptest! {
        /// Each kind of payload reads as its message where its pointers
        /// are where the payload says, and wherever a pointer from the
        /// target leads otherwise, the report is a message or a reason,
        /// never a panic of microscope's own.
        #[test]
        fn any_payload_pointers_give_a_report_or_a_reason(
            kind in 0..METHODS.len(),
            data in hostile_address(vec![DATA]),
            vtable in hostile_address(vec![VTABLE]),
            text in hostile_address(vec![TEXT]),
            string in hostile_address(vec![STRING]),
            any in hostile_address(vec![ANY_VTABLE]),
        ) {
            let memory = payload(kind, text, string, any);
            let report = reported(&memory, data, vtable);

            let rewrapped = kind == 2;
            let laid_out = data == DATA
                && vtable == VTABLE
                && text == TEXT
                && (!rewrapped || (string == STRING && any == ANY_VTABLE));
            if laid_out {
                let expected = if rewrapped { "panic resumed: boom" } else { "panicked: boom" };
                prop_assert_eq!(report.map(|report| report.message), Ok(expected.into()));
            } else if let Ok(report) = report {
                prop_assert!(report.message.starts_with("panic"), "{}", report.message);
            }
        }
    }

    #[test]
    fn methods_name_the_types_they_implement_for() {
        assert_eq!(
            implementer(
                "<std::panicking::begin_panic::Payload<&str> as core::panic::PanicPayload>::get"
            ),
            Some("std::panicking::begin_panic::Payload<&str>")
        );
        assert_eq!(
            implementer("<alloc::string::String as core::any::Any>::type_id"),
            Some("alloc::string::String")
        );
        assert_eq!(implementer("core::fmt::write"), None);
        assert_eq!(
            argument("std::panicking::begin_panic::Payload<i32>"),
            Some("i32")
        );
        assert_eq!(
            quoted("std::panicking::begin_panic::Payload<alloc::string::String>"),
            "std::panicking::begin_panic::`Payload<alloc::string::String>`"
        );
    }

    #[test]
    fn a_lone_parameter_takes_the_argument_its_function_is_named_with() {
        let pairs = |found: Vec<(Arc<str>, String)>| {
            found
                .into_iter()
                .map(|(name, argument)| (name.to_string(), argument))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            pairs(named_generics("T", Some("type_id<alloc::string::String>"))),
            [("T".to_owned(), "alloc::string::String".to_owned())]
        );
        assert_eq!(
            pairs(named_generics(
                "std::panicking::begin_panic::Payload<A>",
                Some("fmt<alloc::vec::Vec<(u8, u16)>>")
            )),
            [("A".to_owned(), "alloc::vec::Vec<(u8, u16)>".to_owned())]
        );

        assert!(named_generics("T", Some("f<u8, u16>")).is_empty());
        assert!(named_generics("Pair<A, B>", Some("f<u8>")).is_empty());
        assert!(named_generics("T", Some("type_id")).is_empty());
        assert!(named_generics("T", None).is_empty());
        assert!(named_generics("alloc::string::String", Some("f<u8>")).is_empty());
    }

    #[test]
    fn a_legacy_symbols_parameters_are_their_arguments() {
        let generics = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(name, argument)| (Arc::from(*name), (*argument).to_owned()))
                .collect::<Vec<_>>()
        };

        let string = generics(&[("T", "alloc::string::String")]);
        assert_eq!(substituted("T", &string), "alloc::string::String");
        assert_eq!(
            substituted(
                "std::panicking::begin_panic::Payload<A>",
                &generics(&[("A", "i32")])
            ),
            "std::panicking::begin_panic::Payload<i32>"
        );

        let concrete = "alloc::boxed::Box<T::A, Tail>";
        assert_eq!(substituted(concrete, &string), concrete);
        assert_eq!(substituted("a::T", &string), "a::T");
        assert_eq!(
            substituted("&[T; 2]", &string),
            "&[alloc::string::String; 2]"
        );
        assert_eq!(substituted("T", &[]), "T");
    }

    #[test]
    fn the_standard_library_is_its_items_and_its_types_methods_by_name() {
        for name in [
            "std::rt::lang_start_internal",
            "<std::fs::File>::open::<&str>",
            "<&std::fs::File as std::io::Read>::read",
            "<&dyn core::ops::function::Fn<()> as core::ops::function::FnOnce<()>>::call_once",
            "alloc::raw_vec::finish_grow",
            "<alloc::vec::Vec<app::Row> as core::fmt::Debug>::fmt",
        ] {
            assert!(super::standard_library_function(name), "{name}");
        }
        for name in [
            "<app::Config as core::fmt::Debug>::fmt",
            "<std::fs::File as app::Settings>::load",
            "<std::collections::HashMap<u8, Vec<u8>> as app::Store<u8>>::save",
            "app::load::<std::fs::File>",
            "<fn() as core::ops::function::FnOnce<()>>::call_once",
            "main",
        ] {
            assert!(!super::standard_library_function(name), "{name}");
        }
    }

    #[test]
    fn the_standard_library_is_its_sources_under_the_toolchain() {
        let runtime = |path: &str| standard_library(Path::new(path));
        assert!(runtime(
            "/rustc/375b1431b7d89d1c2e2bc168c011848ae12b7d14/library/core/src/option.rs"
        ));
        assert!(runtime(
            "/nix/store/x-rust-default/lib/rustlib/src/rust/library/std/src/panicking.rs"
        ));
        assert!(!runtime("/home/me/project/library/core/src/main.rs"));
        assert!(!runtime("tests/fixtures/rust/tokio/panics/src/main.rs"));
    }
}
