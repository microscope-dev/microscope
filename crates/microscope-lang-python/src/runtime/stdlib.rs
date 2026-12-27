//! Out-of-process decoders for common Python standard-library objects and
//! exceptions: `complex`, `range`, `BaseException`/`OSError`, `re.Match`,
//! `collections.namedtuple`, and `pathlib.PurePath`/`Path`.
//!
//! All struct offsets are relative to `PyObject_HEAD` (`Field::ObjectSize`) and
//! match CPython 3.12 through 3.15t on 64-bit LP64 platforms (Linux and macOS).

use std::sync::Arc;

use super::handle;
use super::instances::Class;
use super::numpy_extra::format_complex;
use super::objects::{Head, Problem, malformed};
use super::text;
use super::values::{Object, SUMMARY_ITEMS, Summary, Values, exact, note};
use crate::layout::Field;
use microscope_core::{ExpressionErrorKind as ErrorKind, VirtualAddress};
use microscope_runtimes::runtime_model::{
    InterpretedChild, InterpretedComputed, InterpretedFailure, InterpretedKey, InterpretedKind,
    InterpretedSlot, InterpretedStepOutcome, InterpretedValue,
};

pub(super) const COMPLEX_PAYLOAD: u64 = 16;
pub(super) const RANGE_PAYLOAD: u64 = 32;
pub(super) const BASE_EXCEPTION_PAYLOAD: u64 = 56;
pub(super) const OS_ERROR_PAYLOAD: u64 = 96;
pub(super) const RE_MATCH_PAYLOAD: u64 = 72;

const MAX_EXCEPTION_BASES: usize = 64;
const MAX_MATCH_TEXT: u64 = 1024;
const MAX_NAMEDTUPLE_FIELDS: u64 = 64;

#[derive(Debug, Clone, Copy)]
pub(super) struct OsErrorFields {
    pub(super) errno: Option<VirtualAddress>,
    pub(super) strerror: Option<VirtualAddress>,
    pub(super) filename: Option<VirtualAddress>,
    pub(super) filename2: Option<VirtualAddress>,
}

#[derive(Debug, Clone)]
pub(super) enum Stdlib {
    Complex {
        real: f64,
        imag: f64,
    },
    Range {
        start: VirtualAddress,
        stop: VirtualAddress,
        step: VirtualAddress,
        length: VirtualAddress,
    },
    Exception {
        args: Option<VirtualAddress>,
        dict: Option<VirtualAddress>,
        os: Option<OsErrorFields>,
    },
    Match {
        string: VirtualAddress,
        pattern: VirtualAddress,
        start: i64,
        end: i64,
    },
}

fn read_opt_ptr(
    values: &Values<'_, '_>,
    base: VirtualAddress,
    offset: u64,
) -> Result<Option<VirtualAddress>, Problem> {
    let word = values.reader.word(base.wrapping_add(offset))?;
    Ok((word != 0).then(|| VirtualAddress::new(word)))
}

pub(super) fn read_complex(
    values: &Values<'_, '_>,
    head: &Head<'_, '_>,
) -> Result<Stdlib, Problem> {
    let address = head.address();
    let header = values.reader.offset(Field::ObjectSize)?;
    let bad = || malformed(address, "complex");
    let bytes = head.bytes(address.wrapping_add(header), 16)?;
    let (r, i) = bytes.split_at(8);
    Ok(Stdlib::Complex {
        real: f64::from_le_bytes(r.try_into().map_err(|_| bad())?),
        imag: f64::from_le_bytes(i.try_into().map_err(|_| bad())?),
    })
}

pub(super) fn read_range(values: &Values<'_, '_>, head: &Head<'_, '_>) -> Result<Stdlib, Problem> {
    let address = head.address();
    let header = values.reader.offset(Field::ObjectSize)?;
    let bad = || malformed(address, "range");
    let ptr = |off: u64| -> Result<VirtualAddress, Problem> {
        let word = values.reader.word(address.wrapping_add(header + off))?;
        if word == 0 {
            Err(bad())
        } else {
            Ok(VirtualAddress::new(word))
        }
    };
    Ok(Stdlib::Range {
        start: ptr(0)?,
        stop: ptr(8)?,
        step: ptr(16)?,
        length: ptr(24)?,
    })
}

pub(super) fn read_match(values: &Values<'_, '_>, head: &Head<'_, '_>) -> Result<Stdlib, Problem> {
    let address = head.address();
    let header = values.reader.offset(Field::ObjectSize)?;
    let bad = || malformed(address, "re.Match");
    let base = address.wrapping_add(header);
    let string = read_opt_ptr(values, base, 8)?.ok_or_else(bad)?;
    let pattern = read_opt_ptr(values, base, 24)?.ok_or_else(bad)?;
    let start = values.reader.word(base.wrapping_add(64))?.cast_signed();
    let end = values.reader.word(base.wrapping_add(72))?.cast_signed();
    Ok(Stdlib::Match {
        string,
        pattern,
        start,
        end,
    })
}

pub(super) fn try_exception(
    values: &Values<'_, '_>,
    head: &Head<'_, '_>,
    class: &Arc<Class>,
) -> Result<Option<Object>, Problem> {
    let reader = &values.reader;
    let mut is_exception = false;
    let mut is_os_error = false;
    let mut ty = class.address;

    for _ in 0..MAX_EXCEPTION_BASES {
        let current = values.class(ty)?;
        if current.module.as_deref() == Some("builtins") {
            match &*current.name {
                "BaseException" => {
                    is_exception = true;
                    break;
                }
                "OSError" => is_os_error = true,
                _ => {}
            }
        }
        let next = reader.field_word(ty, Field::TypeBase)?;
        if next == 0 || next == ty.get() {
            break;
        }
        ty = VirtualAddress::new(next);
    }

    if !is_exception {
        return Ok(None);
    }

    let header = reader.offset(Field::ObjectSize)?;
    let basicsize = reader.field_word(class.address, Field::TypeBasicsize)?;
    if basicsize < header.saturating_add(BASE_EXCEPTION_PAYLOAD) {
        return Ok(None);
    }

    let base = head.address().wrapping_add(header);
    let dict = read_opt_ptr(values, base, 0)?;
    let args = read_opt_ptr(values, base, 8)?;
    let os = if is_os_error && basicsize >= header.saturating_add(OS_ERROR_PAYLOAD) {
        Some(OsErrorFields {
            errno: read_opt_ptr(values, base, 56)?,
            strerror: read_opt_ptr(values, base, 64)?,
            filename: read_opt_ptr(values, base, 72)?,
            filename2: read_opt_ptr(values, base, 80)?,
        })
    } else {
        None
    };

    Ok(Some(Object::Library {
        class: Arc::clone(class),
        name: class.qualified().into(),
        value: super::library::Library::Stdlib(Stdlib::Exception { args, dict, os }),
    }))
}

pub(super) fn stdlib_text(
    values: &Values<'_, '_>,
    class: &Class,
    stdlib: &Stdlib,
    depth: usize,
    summary: &mut Summary,
) -> String {
    match stdlib {
        Stdlib::Complex { real, imag } => format_complex(*real, *imag),
        Stdlib::Range {
            start, stop, step, ..
        } => {
            let s = values.item_text(*start, depth + 1, summary);
            let e = values.item_text(*stop, depth + 1, summary);
            let st = values.item_text(*step, depth + 1, summary);
            if st == "1" {
                format!("range({s}, {e})")
            } else {
                format!("range({s}, {e}, {st})")
            }
        }
        Stdlib::Exception { args, os, .. } => {
            exception_text(values, class, *args, *os, depth, summary)
        }
        Stdlib::Match {
            string, start, end, ..
        } => match_text(values, *string, *start, *end, summary),
    }
}

fn exception_text(
    values: &Values<'_, '_>,
    class: &Class,
    args: Option<VirtualAddress>,
    os: Option<OsErrorFields>,
    depth: usize,
    summary: &mut Summary,
) -> String {
    let short = class.name.as_ref();
    if let Some(os) = os
        && (os.errno.is_some() || os.strerror.is_some() || os.filename.is_some())
    {
        let mut parts = Vec::new();
        for addr in [os.errno, os.strerror, os.filename, os.filename2]
            .into_iter()
            .flatten()
        {
            parts.push(values.item_text(addr, depth + 1, summary));
        }
        return format!("{short}({})", parts.join(", "));
    }

    let Some(args_addr) = args else {
        return format!("{short}()");
    };
    let Ok(Object::Tuple { items, length }) = values.object(args_addr) else {
        return format!(
            "{short}({})",
            values.item_text(args_addr, depth + 1, summary)
        );
    };
    let shown = length.min(SUMMARY_ITEMS);
    let Ok(addrs) = values.items(items, 0, shown) else {
        return format!("{short}(...)");
    };
    let mut parts: Vec<String> = addrs
        .into_iter()
        .map(|addr| values.item_text(addr, depth + 1, summary))
        .collect();
    if shown < length {
        parts.push("...".to_owned());
    }
    format!("{short}({})", parts.join(", "))
}

fn match_text(
    values: &Values<'_, '_>,
    string: VirtualAddress,
    start: i64,
    end: i64,
    summary: &mut Summary,
) -> String {
    let matched = match_slice_text(values, string, start, end).unwrap_or_else(|| {
        note(
            summary,
            "the re.Match target string could not be sliced".to_owned(),
        );
        "...".to_owned()
    });
    format!("<re.Match object; span=({start}, {end}), match={matched}>")
}

fn match_slice_text(
    values: &Values<'_, '_>,
    string: VirtualAddress,
    start: i64,
    end: i64,
) -> Option<String> {
    let start = usize::try_from(start).ok()?;
    let end = usize::try_from(end).ok()?;
    if start > end {
        return None;
    }
    let head = values.reader.head(string).ok()?;
    let ty = VirtualAddress::new(head.field_word(Field::ObjectType).ok()?);
    if ty == values.types.str {
        let cap = (end as u64).min(MAX_MATCH_TEXT);
        let (points, _) = head.code_points(cap).ok()?;
        let slice = points.get(start..end.min(points.len()))?;
        let mut out = text::string(slice);
        if end as u64 > MAX_MATCH_TEXT {
            out.push_str("...");
        }
        return Some(out);
    }
    if ty == values.types.bytes {
        let length = u64::try_from(head.field_word(Field::BytesSize).ok()?.cast_signed()).ok()?;
        let cap = (end as u64).min(length).min(MAX_MATCH_TEXT);
        let contents = head.field_bytes(Field::BytesData, cap).ok()?;
        let slice = contents.get(start..end.min(contents.len()))?;
        let mut out = text::bytes(slice);
        if end as u64 > MAX_MATCH_TEXT {
            out.push_str("...");
        }
        return Some(out);
    }
    None
}

pub(super) fn stdlib_attribute_count(values: &Values<'_, '_>, stdlib: &Stdlib) -> u64 {
    match stdlib {
        Stdlib::Complex { .. } => 2,
        Stdlib::Range { .. } | Stdlib::Match { .. } => 3,
        Stdlib::Exception { args, dict, os } => {
            let mut count = u64::from(args.is_some());
            if let Some(os) = os {
                count += u64::from(os.errno.is_some())
                    + u64::from(os.strerror.is_some())
                    + u64::from(os.filename.is_some())
                    + u64::from(os.filename2.is_some());
            }
            if let Some(dict_addr) = dict
                && let Ok(Object::Dict(d)) = values.object(*dict_addr)
            {
                count = count.saturating_add(d.length);
            }
            count
        }
    }
}

fn synthetic_slot(type_name: &str, kind: InterpretedKind, summary: String) -> InterpretedSlot {
    InterpretedSlot::Value(InterpretedValue {
        object: handle(VirtualAddress::new(0)),
        address: None,
        class: handle(VirtualAddress::new(0)),
        module: Some("builtins".into()),
        type_name: type_name.into(),
        kind,
        attributes: 0,
        summary: summary.into(),
        detail: None,
        problem: None,
        part: Arc::from([]),
        array: None,
    })
}

pub(super) fn stdlib_children(
    values: &Values<'_, '_>,
    stdlib: &Stdlib,
    range: std::ops::Range<u64>,
) -> Vec<InterpretedChild> {
    let mut all: Vec<InterpretedChild> = Vec::new();
    let push_attr = |out: &mut Vec<InterpretedChild>, name: &str, slot: InterpretedSlot| {
        out.push(InterpretedChild::Attribute {
            name: Arc::from(name),
            value: slot,
        });
    };

    match stdlib {
        Stdlib::Complex { real, imag } => {
            push_attr(
                &mut all,
                "real",
                synthetic_slot("float", InterpretedKind::Float(*real), text::float(*real)),
            );
            push_attr(
                &mut all,
                "imag",
                synthetic_slot("float", InterpretedKind::Float(*imag), text::float(*imag)),
            );
        }
        Stdlib::Range {
            start, stop, step, ..
        } => {
            push_attr(&mut all, "start", values.value(*start));
            push_attr(&mut all, "stop", values.value(*stop));
            push_attr(&mut all, "step", values.value(*step));
        }
        Stdlib::Match {
            string, start, end, ..
        } => {
            push_attr(
                &mut all,
                "span",
                synthetic_slot("tuple", InterpretedKind::Other, format!("({start}, {end})")),
            );
            let matched =
                match_slice_text(values, *string, *start, *end).unwrap_or_else(|| "...".to_owned());
            push_attr(
                &mut all,
                "match",
                synthetic_slot("str", InterpretedKind::Text, matched),
            );
            push_attr(&mut all, "string", values.value(*string));
        }
        Stdlib::Exception { args, dict, os } => {
            if let Some(addr) = args {
                push_attr(&mut all, "args", values.value(*addr));
            }
            if let Some(os) = os {
                for (name, field) in [
                    ("errno", os.errno),
                    ("strerror", os.strerror),
                    ("filename", os.filename),
                    ("filename2", os.filename2),
                ] {
                    if let Some(addr) = field {
                        push_attr(&mut all, name, values.value(addr));
                    }
                }
            }
            if let Some(dict_addr) = dict
                && let Ok(Object::Dict(d)) = values.object(*dict_addr)
            {
                let _ = values.entries(d, 0..SUMMARY_ITEMS, |entry| {
                    if let Some(name) = values.str_text(entry.key) {
                        all.push(InterpretedChild::Attribute {
                            name,
                            value: values.value(entry.value),
                        });
                    }
                    Ok(())
                });
            }
        }
    }

    let start = usize::try_from(range.start).unwrap_or(usize::MAX);
    let end = usize::try_from(range.end)
        .unwrap_or(usize::MAX)
        .min(all.len());
    all.get(start.min(end)..end).unwrap_or_default().to_vec()
}

pub(super) fn stdlib_attribute(
    values: &Values<'_, '_>,
    stdlib: &Stdlib,
    name: &str,
) -> Option<Result<InterpretedStepOutcome, InterpretedFailure>> {
    let none = || {
        Ok(InterpretedStepOutcome::Computed(
            InterpretedComputed::Other {
                module: Some("builtins".into()),
                type_name: "NoneType".into(),
                summary: "None".into(),
            },
        ))
    };
    let opt = |ptr: Option<VirtualAddress>| {
        ptr.map_or_else(none, |addr| {
            Ok(InterpretedStepOutcome::Object(handle(addr)))
        })
    };

    match stdlib {
        Stdlib::Complex { real, imag } => match name {
            "real" => Some(Ok(InterpretedStepOutcome::Computed(
                InterpretedComputed::Float(*real),
            ))),
            "imag" => Some(Ok(InterpretedStepOutcome::Computed(
                InterpretedComputed::Float(*imag),
            ))),
            _ => None,
        },
        Stdlib::Range {
            start, stop, step, ..
        } => match name {
            "start" => Some(Ok(InterpretedStepOutcome::Object(handle(*start)))),
            "stop" => Some(Ok(InterpretedStepOutcome::Object(handle(*stop)))),
            "step" => Some(Ok(InterpretedStepOutcome::Object(handle(*step)))),
            _ => None,
        },
        Stdlib::Match {
            string, pattern, ..
        } => match name {
            "string" => Some(Ok(InterpretedStepOutcome::Object(handle(*string)))),
            "re" => Some(Ok(InterpretedStepOutcome::Object(handle(*pattern)))),
            _ => None,
        },
        Stdlib::Exception { args, dict, os } => {
            match name {
                "args" => return Some(opt(*args)),
                "errno" if os.is_some() => return Some(opt(os.and_then(|f| f.errno))),
                "strerror" if os.is_some() => return Some(opt(os.and_then(|f| f.strerror))),
                "filename" if os.is_some() => return Some(opt(os.and_then(|f| f.filename))),
                "filename2" if os.is_some() => return Some(opt(os.and_then(|f| f.filename2))),
                _ => {}
            }
            if let Some(dict_addr) = dict
                && let Ok(Object::Dict(d)) = values.object(*dict_addr)
            {
                let key = InterpretedKey::Text(name.as_bytes().to_vec());
                match values.lookup(d, &key) {
                    Ok(Some(found)) => {
                        return Some(Ok(InterpretedStepOutcome::Object(handle(found))));
                    }
                    Ok(None) => {}
                    Err(err) => return Some(Err(err)),
                }
            }
            None
        }
    }
}

pub(super) fn stdlib_length(
    values: &Values<'_, '_>,
    stdlib: &Stdlib,
) -> Option<Result<u64, InterpretedFailure>> {
    let Stdlib::Range { length, .. } = stdlib else {
        return None;
    };
    let read = match values.object(*length) {
        Ok(obj) => obj,
        Err(problem) => return Some(Err(values.unavailable(problem))),
    };
    match read {
        Object::Int { negative, digits } => exact(negative, &digits, values.shift())
            .and_then(|v| u64::try_from(v).ok())
            .map_or_else(
                || {
                    Some(Err(InterpretedFailure::Refused(
                        ErrorKind::Arithmetic,
                        "the range length does not fit in 64 bits".into(),
                    )))
                },
                |len| Some(Ok(len)),
            ),
        _ => Some(Err(values.unavailable(malformed(*length, "range")))),
    }
}

pub(super) fn namedtuple_fields(
    values: &Values<'_, '_>,
    class: &Class,
    length: u64,
) -> Option<Vec<Arc<str>>> {
    if length > MAX_NAMEDTUPLE_FIELDS {
        return None;
    }
    let fields_addr = values.type_class_attr(class, "_fields")?;
    let Ok(Object::Tuple {
        items,
        length: field_count,
    }) = values.object(fields_addr)
    else {
        return None;
    };
    if field_count != length {
        return None;
    }
    let addrs = values.items(items, 0, field_count).ok()?;
    let mut names = Vec::with_capacity(addrs.len());
    for addr in addrs {
        names.push(values.str_text(addr)?);
    }
    Some(names)
}

pub(super) fn namedtuple_text(
    values: &Values<'_, '_>,
    class: &Class,
    items: VirtualAddress,
    fields: &[Arc<str>],
    depth: usize,
    summary: &mut Summary,
) -> String {
    let length = fields.len() as u64;
    let Ok(addrs) = values.items(items, 0, length) else {
        return format!("{}(...)", class.name);
    };
    let parts: Vec<String> = fields
        .iter()
        .zip(addrs)
        .map(|(field, addr)| {
            let val = values.item_text(addr, depth + 1, summary);
            format!("{field}={val}")
        })
        .collect();
    format!("{}({})", class.name, parts.join(", "))
}

pub(super) fn namedtuple_attribute(
    values: &Values<'_, '_>,
    class: &Class,
    items: VirtualAddress,
    length: u64,
    name: &str,
) -> Option<Result<InterpretedStepOutcome, InterpretedFailure>> {
    let fields = namedtuple_fields(values, class, length)?;
    let index = fields.iter().position(|f| &**f == name)?;
    let pos = index as u64;
    match values.items(items, pos, pos + 1) {
        Ok(found) => found
            .first()
            .copied()
            .map(|addr| Ok(InterpretedStepOutcome::Object(handle(addr)))),
        Err(problem) => Some(Err(values.unavailable(problem))),
    }
}

pub(super) fn path_summary(
    values: &Values<'_, '_>,
    address: VirtualAddress,
    class: &Class,
) -> Option<String> {
    let mro = values.mro(class).ok()?;
    let mut is_path = false;
    let mut is_windows = false;
    for ty in mro {
        let ancestor = values.class(ty).ok()?;
        let is_pathlib = ancestor
            .module
            .as_deref()
            .is_some_and(|m| m == "pathlib" || m.starts_with("pathlib."));
        if is_pathlib && matches!(&*ancestor.name, "PurePath" | "Path") {
            is_path = true;
        }
        if is_pathlib && matches!(&*ancestor.name, "PureWindowsPath" | "WindowsPath") {
            is_windows = true;
        }
    }
    if !is_path {
        return None;
    }

    let attrs = values.attributes(address, class, 0..32).ok()?;
    let find = |wanted: &str| {
        attrs
            .iter()
            .find(|(name, _)| &**name == wanted)
            .map(|(_, addr)| *addr)
    };

    if let Some(addr) = find("_str").or_else(|| find("_raw_path"))
        && let Some(s) = values.str_text(addr)
    {
        let points: Vec<u32> = s.chars().map(u32::from).collect();
        return Some(text::string(&points));
    }

    let raw_paths_addr = find("_raw_paths")?;
    let Ok(Object::List { items, length }) = values.object(raw_paths_addr) else {
        return None;
    };
    let addrs = values.items(items, 0, length.min(64)).ok()?;
    let sep = if is_windows { '\\' } else { '/' };
    let mut joined = String::new();
    for addr in addrs {
        let part = values.str_text(addr)?;
        if part.is_empty() {
            continue;
        }
        if part.starts_with(sep) || (!is_windows && part.starts_with('/')) {
            joined.clear();
        } else if !joined.is_empty() && !joined.ends_with(sep) {
            joined.push(sep);
        }
        joined.push_str(&part);
    }
    if joined.is_empty() {
        joined.push('.');
    }
    let points: Vec<u32> = joined.chars().map(u32::from).collect();
    Some(text::string(&points))
}
