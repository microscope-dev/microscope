use std::cell::RefCell;
use std::collections::BTreeMap;

use super::super::access;
use super::super::frames;
use super::super::lookup::{self, Key};
use super::super::names;
use super::super::objects::{MAX_STRING, Object, Problem, Reader};
use super::super::own::{self, Held};
use super::super::properties;
use super::{MAX_EVALS, MAX_PROTOTYPES, Units, bytecode_position, position_info, push};
use crate::runtime_model::StopMemory;
use microscope_debuginfo::image::v8::{Constant, Field};

#[derive(Default)]
pub(super) struct Sources(RefCell<BTreeMap<u64, Units>>);

impl Sources {
    const BY_BLOCKS: u64 = 16 * 1024;

    pub(super) fn prefix(
        &self,
        reader: &Reader<'_>,
        source: Object,
        wanted: u64,
    ) -> Result<std::cell::Ref<'_, [u16]>, Problem> {
        {
            let mut kept = self.0.borrow_mut();
            let units = kept.entry(source.0).or_default();
            let have = units.len() as u64;
            if have < wanted {
                let piece = if wanted - have > Self::BY_BLOCKS {
                    wanted - have
                } else {
                    (StopMemory::BLOCK / 2) as u64
                };
                let mut at = have;
                while at < wanted {
                    let limit = piece.min(wanted - at);
                    let before = units.len();
                    reader.string_into(source, at, limit, 0, units)?;
                    if units.len() == before {
                        break;
                    }
                    at = units.len() as u64;
                }
            }
        }
        let wanted = usize::try_from(wanted).map_err(|_| "a source is too long")?;
        Ok(std::cell::Ref::map(self.0.borrow(), |kept| {
            kept.get(&source.0)
                .map_or(&[][..], |units| units.get(..wanted).unwrap_or(units))
        }))
    }
}

pub(super) const fn is_line_terminator_sequence(unit: u16, next: u16) -> bool {
    match unit {
        0x0a | 0x2028 | 0x2029 => true,
        0x0d => next != 0x0a,
        _ => false,
    }
}

pub(super) fn name_or_source_url(
    reader: &Reader<'_>,
    script: Object,
) -> Result<Option<Units>, Problem> {
    let url = reader.field(script, Field::ScriptSourceUrl)?;
    let word = if is_undefined(reader, url)? {
        reader.field(script, Field::ScriptName)?
    } else {
        url
    };
    match reader.object(word)? {
        Some(name) if is_string(reader, name)? => whole_string(reader, name).map(Some),
        _ => Ok(None),
    }
}

pub(super) fn has_source_url_comment(reader: &Reader<'_>, script: Object) -> Result<bool, Problem> {
    match reader.object(reader.field(script, Field::ScriptSourceUrl)?)? {
        Some(url) if is_string(reader, url)? => {
            Ok(reader.int32_field(url, Field::StringLength)? != 0)
        }
        _ => Ok(false),
    }
}

pub(super) fn is_eval(reader: &Reader<'_>, script: Object) -> Result<bool, Problem> {
    let flags = reader.smi_field(script, Field::ScriptFlags)?;
    let kind = properties::part(
        reader,
        flags,
        Constant::ScriptCompilationTypeMask,
        Some(Constant::ScriptCompilationTypeShift),
    )?;
    Ok(kind == reader.constant(Constant::ScriptCompilationTypeEval)?)
}

pub(super) fn eval_origin(
    reader: &Reader<'_>,
    sources: &Sources,
    script: Object,
    depth: usize,
) -> Result<Units, Problem> {
    if depth > MAX_EVALS {
        return Err("evals nest too deeply".into());
    }
    if let Some(name) = name_or_source_url(reader, script)? {
        return Ok(name);
    }
    let mut text = Units::new();
    push(&mut text, "eval at ");
    let Some(shared) = eval_from_shared(reader, script)? else {
        push(&mut text, "<anonymous>");
        return Ok(text);
    };
    let name = shared_debug_name(reader, shared)?;
    if name.is_empty() {
        push(&mut text, "<anonymous>");
    } else {
        text.extend(name);
    }
    let Some(outer) = frames::script(reader, shared)? else {
        return Ok(text);
    };
    push(&mut text, " (");
    if is_eval(reader, outer)? {
        text.extend(eval_origin(reader, sources, outer, depth + 1)?);
    } else if let Some(name) = reader
        .object(reader.field(outer, Field::ScriptName)?)?
        .filter(|name| is_string(reader, *name).unwrap_or(false))
    {
        text.extend(whole_string(reader, name)?);
        let at = position_info(
            reader,
            sources,
            outer,
            eval_position(reader, script)?,
            false,
        )?;
        if at.line >= 0 {
            push(&mut text, &format!(":{}:{}", at.line + 1, at.column + 1));
        }
    } else {
        push(&mut text, "unknown source");
    }
    push(&mut text, ")");
    Ok(text)
}

fn eval_from_shared(reader: &Reader<'_>, script: Object) -> Result<Option<Object>, Problem> {
    let word = reader.field(script, Field::ScriptEvalFromSharedOrWrappedArguments)?;
    Ok(reader.object(word)?.filter(|shared| {
        reader
            .is(*shared, Constant::SharedFunctionInfoType)
            .unwrap_or(false)
    }))
}

fn eval_position(reader: &Reader<'_>, script: Object) -> Result<i64, Problem> {
    let position = reader.smi_field(script, Field::ScriptEvalFromPosition)?;
    if position >= 0 {
        return Ok(position);
    }
    let Some(shared) = eval_from_shared(reader, script)? else {
        return Ok(0);
    };
    let bytecode = names::bytecode(reader, shared)?
        .ok_or("the eval's caller has no bytecode to find the eval's position in")?;
    bytecode_position(reader, bytecode, -position)
}

pub(super) fn debug_name(reader: &Reader<'_>, function: Object) -> Result<Units, Problem> {
    let shared = shared(reader, function)?;
    if let Some(name) = initializer_name(reader, shared)? {
        return Ok(name.encode_utf16().collect());
    }
    whole(&names::debug_name(reader, function, shared)?)
}

pub(super) fn shared_debug_name(reader: &Reader<'_>, shared: Object) -> Result<Units, Problem> {
    if let Some(name) = initializer_name(reader, shared)? {
        return Ok(name.encode_utf16().collect());
    }
    whole(&names::function_name(reader, shared)?)
}

pub(super) fn whole(name: &str) -> Result<Units, Problem> {
    let units: Units = name.encode_utf16().collect();
    if u64::try_from(units.len()).is_ok_and(|length| length < MAX_STRING) {
        return Ok(units);
    }
    Err("a function name too long to read in full".into())
}

pub(super) fn initializer_name(
    reader: &Reader<'_>,
    shared: Object,
) -> Result<Option<&'static str>, Problem> {
    let kind = function_kind(reader, shared)?;
    let first = reader.constant(Constant::FunctionKindClassMembersInitializerFunction)?;
    let instance = reader
        .constant(Constant::FunctionKindClassMembersInitializerFunctionPrecededByStatic)
        .unwrap_or(first);
    if !is_class_initializer(reader, shared)? {
        return Ok(None);
    }
    Ok(Some(if (first..=instance).contains(&kind) {
        "<instance_members_initializer>"
    } else {
        "<static_initializer>"
    }))
}

pub(super) fn is_class_initializer(reader: &Reader<'_>, shared: Object) -> Result<bool, Problem> {
    let kind = function_kind(reader, shared)?;
    let first = reader.constant(Constant::FunctionKindClassMembersInitializerFunction)?;
    let last = reader
        .constant(Constant::FunctionKindClassStaticInitializerFunctionPrecededByMember)
        .or_else(|_| reader.constant(Constant::FunctionKindClassStaticInitializerFunction))?;
    Ok((first..=last).contains(&kind))
}

pub(super) fn function_kind(reader: &Reader<'_>, shared: Object) -> Result<i64, Problem> {
    let flags = i64::from(reader.int32_field(shared, Field::SharedFunctionInfoFlags)?);
    properties::part(
        reader,
        flags,
        Constant::SfiFunctionKindMask,
        Some(Constant::SfiFunctionKindShift),
    )
}

pub(in crate::runtime_model::node) fn builtin_id(
    reader: &Reader<'_>,
    shared: Object,
) -> Result<Option<i64>, Problem> {
    let field = if reader
        .layout
        .has(Field::SharedFunctionInfoUntrustedFunctionData)
    {
        Field::SharedFunctionInfoUntrustedFunctionData
    } else {
        Field::SharedFunctionInfoFunctionData
    };
    Ok(reader
        .smi(reader.field(shared, field)?)?
        .filter(|id| *id >= 0))
}

const DATA_VIEW_METHODS: [&str; 22] = [
    "getBigInt64",
    "getBigUint64",
    "getFloat16",
    "getFloat32",
    "getFloat64",
    "getInt8",
    "getInt16",
    "getInt32",
    "getUint8",
    "getUint16",
    "getUint32",
    "setBigInt64",
    "setBigUint64",
    "setFloat16",
    "setFloat32",
    "setFloat64",
    "setInt8",
    "setInt16",
    "setInt32",
    "setUint8",
    "setUint16",
    "setUint32",
];

pub(super) fn name_for_stack_trace(
    reader: &Reader<'_>,
    function: Object,
    shared: Object,
    id: i64,
) -> Result<Option<String>, Problem> {
    let (Some(own), _) = names::shared_name(reader, shared)? else {
        return Ok(None);
    };
    let own = reader.string(own)?;
    let native = access::native_context(reader, reader.map(function)?)?;
    let slot = |index| -> Result<Object, Problem> {
        reader
            .object(access::slot(reader, native, index)?)?
            .ok_or_else(|| format!("the realm's {} is not an object", Constant::name(index)).into())
    };
    let data_view = || -> Result<Object, Problem> {
        match lookup::get(
            reader,
            slot(Constant::ContextDataViewFunctionIndex)?,
            Key::Name("prototype"),
        )? {
            Some(lookup::Value::Word(word)) => reader
                .object(word)?
                .ok_or_else(|| "DataView.prototype is not an object".into()),
            _ => Err("DataView has no prototype".into()),
        }
    };

    let (holder, key, getter, name) = if DATA_VIEW_METHODS.contains(&own.as_str()) {
        let name = format!("DataView.prototype.{own}");
        (data_view()?, own, false, name)
    } else if own == "get byteLength" {
        let name = "get DataView.prototype.byteLength".to_owned();
        (data_view()?, "byteLength".to_owned(), true, name)
    } else if ["toLocaleLowerCase", "indexOf", "toLowerCase"].contains(&own.as_str()) {
        let name = format!("String.{own}");
        (
            slot(Constant::ContextInitialStringPrototypeIndex)?,
            own,
            false,
            name,
        )
    } else {
        return Ok(None);
    };

    let installed = match lookup::own(reader, holder, Key::Name(&key))? {
        Some((Held::Data(word), _)) if !getter => reader.object(word)?,
        Some((Held::Accessor(pair), _))
            if getter && reader.is(pair, Constant::AccessorPairType)? =>
        {
            reader.object(reader.field(pair, Field::AccessorPairGetter)?)?
        }
        _ => None,
    };
    let installed = match installed {
        Some(installed) if is_function(reader, installed)? => {
            builtin_id(reader, self::shared(reader, installed)?)?
        }
        _ => None,
    };
    match installed {
        Some(installed) => Ok((installed == id).then_some(name)),
        None => Err(format!(
            "the realm's {} is not V8's builtin, so microscope cannot tell whether V8 names \
             this builtin {name}",
            name.trim_start_matches("get ")
        )
        .into()),
    }
}

pub(super) fn infer_method_name(
    reader: &Reader<'_>,
    receiver: Object,
    function: Object,
) -> Result<Option<Units>, Problem> {
    enum Inferred {
        Undefined,
        Null,
        Key(Units),
    }
    let mut name = Inferred::Undefined;
    let objects = reader.constant(Constant::FirstJSObjectType)?
        ..=reader.constant(Constant::LastJSObjectType)?;
    let mut current = receiver;
    for _ in 0..MAX_PROTOTYPES {
        if !objects.contains(&reader.instance_type(current)?) {
            break;
        }
        if reader.is(current, Constant::JSGlobalProxyType)? {
            return Err(
                "the receiver's prototypes include a global proxy, and microscope does not do \
                 access checks"
                    .into(),
            );
        }
        if access_check_needed(reader, current)? {
            break;
        }
        let properties = reader.field(current, Field::JSReceiverPropertiesOrHash)?;
        if let Some(table) = reader.object(properties)?
            && reader.is(table, Constant::SwissNameDictionaryType)?
        {
            return Err(
                "microscope does not read objects stored in a Swiss name dictionary".into(),
            );
        }
        for property in own::all_named(reader, current)? {
            if property.symbol || !property.enumerable {
                continue;
            }
            let holds = match property.held {
                Held::Data(word) => word == function.0,
                Held::Accessor(accessor) => pair_holds(reader, accessor, function)?,
                Held::Double { .. } => false,
            };
            if !holds {
                continue;
            }
            let key = whole_string(reader, property.key)?;
            name = match name {
                Inferred::Undefined => Inferred::Key(key),
                Inferred::Key(found) if found == key => Inferred::Key(found),
                Inferred::Key(_) | Inferred::Null => Inferred::Null,
            };
        }
        match reader.object(reader.field(reader.map(current)?, Field::MapPrototype)?)? {
            Some(next) if !reader.is(next, Constant::OddballType)? => current = next,
            _ => break,
        }
    }
    Ok(match name {
        Inferred::Key(key) => Some(key),
        Inferred::Undefined | Inferred::Null => None,
    })
}

pub(super) fn pair_holds(
    reader: &Reader<'_>,
    accessor: Object,
    function: Object,
) -> Result<bool, Problem> {
    if !reader.is(accessor, Constant::AccessorPairType)? {
        return Ok(false);
    }
    Ok(
        reader.field(accessor, Field::AccessorPairGetter)? == function.0
            || reader.field(accessor, Field::AccessorPairSetter)? == function.0,
    )
}

fn access_check_needed(reader: &Reader<'_>, object: Object) -> Result<bool, Problem> {
    let bits = i64::from(reader.byte_field(reader.map(object)?, Field::MapBitField)?);
    Ok(properties::part(
        reader,
        bits,
        Constant::MapIsAccessCheckNeededMask,
        Some(Constant::MapIsAccessCheckNeededShift),
    )? != 0)
}

pub(super) fn refuse_access_checks(reader: &Reader<'_>, object: Object) -> Result<(), Problem> {
    if reader.is(object, Constant::JSGlobalProxyType)? || access_check_needed(reader, object)? {
        return Err("the object needs an access check, and microscope does not do those".into());
    }
    Ok(())
}

pub(super) fn ends_with_method_name(subject: &[u16], pattern: &[u16]) -> bool {
    if subject == pattern {
        return true;
    }
    subject
        .strip_suffix(pattern)
        .and_then(<[u16]>::last)
        .is_some_and(|unit| [u16::from(b'.'), u16::from(b' ')].contains(unit))
}

pub(super) fn is_identifier(name: &[u16]) -> Result<bool, Problem> {
    let Some((first, rest)) = name.split_first() else {
        return Ok(false);
    };
    if name.iter().any(|unit| *unit > 0xff) {
        return Err(
            "the function name goes beyond Latin-1, and checking it needs ICU's tables".into(),
        );
    }
    let start = |unit: u16| {
        let Ok(byte) = u8::try_from(unit) else {
            return false;
        };
        byte.is_ascii_alphabetic()
            || [b'$', b'_', b'\\', 0xaa, 0xb5, 0xba].contains(&byte)
            || (0xc0..=0xff).contains(&byte) && byte != 0xd7 && byte != 0xf7
    };
    let part = |unit: u16| {
        start(unit) || u8::try_from(unit).is_ok_and(|byte| byte.is_ascii_digit() || byte == 0xb7)
    };
    Ok(start(*first) && rest.iter().all(|unit| part(*unit)))
}

pub(super) fn whole_string(reader: &Reader<'_>, string: Object) -> Result<Units, Problem> {
    let mut units = Units::new();
    reader.string_into(string, 0, u64::from(u32::MAX), 0, &mut units)?;
    Ok(units)
}

pub(super) fn shared(reader: &Reader<'_>, function: Object) -> Result<Object, Problem> {
    reader.typed_field(
        function,
        Field::JSFunctionSharedFunctionInfo,
        Constant::SharedFunctionInfoType,
    )
}

pub(super) fn is_function(reader: &Reader<'_>, object: Object) -> Result<bool, Problem> {
    let ty = reader.instance_type(object)?;
    Ok((reader.constant(Constant::FirstJSFunctionType)?
        ..=reader.constant(Constant::LastJSFunctionType)?)
        .contains(&ty))
}

pub(super) fn is_string(reader: &Reader<'_>, object: Object) -> Result<bool, Problem> {
    Ok(reader.instance_type(object)? < reader.constant(Constant::FirstNonstringType)?)
}

pub(super) fn is_receiver(reader: &Reader<'_>, object: Object) -> Result<bool, Problem> {
    let ty = reader.instance_type(object)?;
    Ok((reader.constant(Constant::FirstJSReceiverType)?
        ..=reader.constant(Constant::LastJSReceiverType)?)
        .contains(&ty))
}

pub(super) fn is_undefined(reader: &Reader<'_>, word: u64) -> Result<bool, Problem> {
    oddball_is(reader, word, &[Constant::OddballUndefined])
}

pub(super) fn is_null_or_undefined(reader: &Reader<'_>, word: u64) -> Result<bool, Problem> {
    oddball_is(
        reader,
        word,
        &[Constant::OddballUndefined, Constant::OddballNull],
    )
}

pub(super) fn oddball_is(
    reader: &Reader<'_>,
    word: u64,
    kinds: &[Constant],
) -> Result<bool, Problem> {
    let Some(object) = reader.object(word)? else {
        return Ok(false);
    };
    if !reader.is(object, Constant::OddballType)? {
        return Ok(false);
    }
    let kind = reader.smi_field(object, Field::OddballKind)?;
    Ok(kinds
        .iter()
        .any(|constant| reader.constant(*constant).ok() == Some(kind)))
}

#[cfg(test)]
mod tests {
    use super::{ends_with_method_name, is_identifier};

    fn units(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    #[test]
    fn a_method_name_ends_a_function_name_after_a_dot_or_a_space() {
        let ends = |subject, pattern| ends_with_method_name(&units(subject), &units(pattern));
        assert!(ends("m", "m"));
        assert!(ends("Module._compile", "_compile"));
        assert!(ends("get broken", "broken"));
        assert!(!ends("describeWidget", "describe"));
        assert!(!ends("xm", "m"));
        assert!(!ends("m", "xm"));
    }

    #[test]
    fn identifiers_are_told_by_v8s_latin1_table() {
        let identifier = |text: &str| is_identifier(&units(text)).unwrap();
        assert!(identifier("describeWidget"));
        assert!(identifier("$_\\x1"));
        assert!(identifier("caf\u{e9}"));
        assert!(identifier("a\u{b7}b"));
        assert!(!identifier("\u{b7}a"));
        assert!(!identifier("1a"));
        assert!(!identifier("get broken"));
        assert!(!identifier("Module._compile"));
        assert!(!identifier("<instance_members_initializer>"));
        assert!(!identifier("a\u{d7}"));
        assert!(!identifier(""));
        assert!(is_identifier(&units("\u{3c0}")).is_err());
    }
}
