//! Cross-language type name parsing and canonicalization (C/C++, Rust, Go,
//! Zig, Odin, and D) for type lookups and visualizer matching.

pub mod functions;

use std::cell::RefCell;
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::Arc;

use foldhash::{HashMap, HashMapExt};
use rayon::prelude::*;

use crate::c_type_key_of_name;
use crate::{
    ArrayOrdering, IntegerValue, ModuleImageId, SourceLanguage, TypeArgument, TypeId, TypeIdentity,
    TypeInfo, TypeKind, TypeModifier, TypeNode, TypeReference,
};

pub const ANONYMOUS_NAMESPACE: &str = "(anonymous namespace)";

const MAX_ARGUMENT_DEPTH: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameSyntax {
    Angle,

    Go,

    Zig,

    Odin,

    D,
}

impl NameSyntax {
    const ALL: [Self; 5] = [Self::Angle, Self::Go, Self::Zig, Self::Odin, Self::D];

    #[must_use]
    pub const fn of(language: SourceLanguage) -> Self {
        match language {
            SourceLanguage::Go => Self::Go,
            SourceLanguage::Zig => Self::Zig,
            SourceLanguage::Odin => Self::Odin,
            SourceLanguage::D => Self::D,
            _ => Self::Angle,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeName<'a> {
    pub path: Vec<&'a str>,

    pub base: &'a str,

    pub arguments: Option<Vec<&'a str>>,
}

impl<'a> TypeName<'a> {
    #[must_use]
    pub fn parse(name: &'a str, syntax: NameSyntax) -> Self {
        let name = name.trim();
        let parsed = match syntax {
            NameSyntax::Angle => parse_angle(name),
            NameSyntax::Go => parse_go(name),
            NameSyntax::Zig => parse_zig(name),
            NameSyntax::Odin => parse_odin(name),
            NameSyntax::D => parse_d(name),
        };

        parsed.unwrap_or(Self {
            path: Vec::new(),
            base: name,
            arguments: None,
        })
    }
}

fn parse_angle(name: &str) -> Option<TypeName<'_>> {
    let name = name.strip_prefix("::").unwrap_or(name);
    let mut segments = split_top_level(name, "::", NameSyntax::Angle)?;
    let last = segments.pop()?;
    let (base, arguments) = split_arguments(last, '<', '>', NameSyntax::Angle)?;
    let base = base.trim_end();
    let named = is_identifier(base) || is_braced_scope(base);

    (named && segments.iter().all(|segment| is_angle_segment(segment))).then_some(TypeName {
        path: segments,
        base,
        arguments,
    })
}

fn is_braced_scope(text: &str) -> bool {
    text.starts_with('{') && text.ends_with('}')
}

fn parse_go(name: &str) -> Option<TypeName<'_>> {
    if !name.starts_with(is_identifier_start)
        || [
            "map[",
            "chan ",
            "chan<-",
            "func(",
            "struct {",
            "struct{",
            "interface {",
            "interface{",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
    {
        return None;
    }

    let (qualified, arguments) = split_arguments(name, '[', ']', NameSyntax::Go)?;
    if qualified.contains(char::is_whitespace) {
        return None;
    }

    let after_slash = qualified.rfind('/').map_or(0, |slash| slash + 1);
    let (path, base) = match qualified[after_slash..].find('.') {
        Some(dot) => {
            let dot = after_slash + dot;
            (vec![&qualified[..dot]], &qualified[dot + 1..])
        }
        None if after_slash == 0 => (Vec::new(), qualified),
        None => return None,
    };

    (!base.is_empty()).then_some(TypeName {
        path,
        base,
        arguments,
    })
}

fn parse_zig(name: &str) -> Option<TypeName<'_>> {
    if !name.starts_with(is_identifier_start) {
        return None;
    }

    let mut segments = split_top_level(name, ".", NameSyntax::Zig)?;
    let (base, arguments) = split_arguments(segments.pop()?, '(', ')', NameSyntax::Zig)?;
    let is_segment = |segment: &&str| {
        split_arguments(segment, '(', ')', NameSyntax::Zig)
            .is_some_and(|(base, _)| is_identifier(base))
    };

    (is_identifier(base) && segments.iter().all(is_segment)).then_some(TypeName {
        path: segments,
        base,
        arguments,
    })
}

fn parse_odin(name: &str) -> Option<TypeName<'_>> {
    if let Some(rest) = name.strip_prefix("map[") {
        let close = top_level_position(rest, ']', NameSyntax::Odin)?;
        let (key, value) = (&rest[..close], &rest[close + 1..]);

        return (!key.is_empty() && !value.is_empty()).then(|| TypeName {
            path: Vec::new(),
            base: "map",
            arguments: Some(vec![key, value]),
        });
    }

    if !name.starts_with(is_identifier_start) || name.starts_with("proc") {
        return None;
    }

    let (qualified, arguments) = split_arguments(name, '(', ')', NameSyntax::Odin)?;
    let mut segments = split_top_level(qualified, "::", NameSyntax::Odin)?;
    let base = segments.pop()?;

    let arguments = arguments
        .map(|arguments| {
            arguments
                .into_iter()
                .map(|argument| {
                    let (_, value) = argument.split_once(':')?;
                    let value = value.trim_start_matches('$');
                    (!value.is_empty()).then_some(value)
                })
                .collect::<Option<Vec<_>>>()
        })
        .map_or(Some(None), |arguments| arguments.map(Some))?;

    (is_identifier(base) && segments.iter().all(|segment| is_identifier(segment))).then_some(
        TypeName {
            path: segments,
            base,
            arguments,
        },
    )
}

fn parse_d(name: &str) -> Option<TypeName<'_>> {
    let Some(bang) = top_level_position(name, '!', NameSyntax::D) else {
        return is_identifier(name).then_some(TypeName {
            path: Vec::new(),
            base: name,
            arguments: None,
        });
    };

    let (base, argument) = (&name[..bang], &name[bang + 1..]);
    let arguments = match split_arguments(argument, '(', ')', NameSyntax::D)? {
        ("", Some(arguments)) => arguments,
        (argument, None) if !argument.is_empty() => vec![argument],
        _ => return None,
    };

    is_identifier(base).then_some(TypeName {
        path: Vec::new(),
        base,
        arguments: Some(arguments),
    })
}

const fn is_identifier_start(character: char) -> bool {
    character.is_ascii_alphabetic() || character == '_'
}

fn is_identifier(text: &str) -> bool {
    text.starts_with(is_identifier_start)
        && text
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '$'))
}

fn is_angle_segment(segment: &str) -> bool {
    segment == ANONYMOUS_NAMESPACE
        || is_braced_scope(segment)
        || split_arguments(segment, '<', '>', NameSyntax::Angle)
            .is_some_and(|(base, _)| is_identifier(base.trim_end()))
}

fn split_arguments(
    text: &str,
    open: char,
    close: char,
    syntax: NameSyntax,
) -> Option<(&str, Option<Vec<&str>>)> {
    let Some(start) = top_level_position(text, open, syntax) else {
        return Some((text, None));
    };

    let inner = text[start + open.len_utf8()..].strip_suffix(close)?;

    if top_level_position(inner, close, syntax).is_some() {
        return None;
    }

    let arguments = if inner.trim().is_empty() {
        Vec::new()
    } else {
        split_top_level(inner, ",", syntax)?
            .into_iter()
            .map(str::trim)
            .collect()
    };

    Some((&text[..start], Some(arguments)))
}

fn split_top_level<'a>(text: &'a str, separator: &str, syntax: NameSyntax) -> Option<Vec<&'a str>> {
    let mut parts = Vec::new();
    let mut stack = Vec::new();
    let mut start = 0;
    let mut previous = None;
    let first = separator.chars().next();
    let mut characters = text.char_indices().peekable();

    while let Some((index, character)) = characters.next() {
        if stack.is_empty() && Some(character) == first && text[index..].starts_with(separator) {
            parts.push(&text[start..index]);
            start = index + separator.len();

            while characters.peek().is_some_and(|(next, _)| *next < start) {
                characters.next();
            }

            previous = None;
            continue;
        }

        step(&mut stack, character, previous, syntax)?;
        previous = Some(character);
    }

    stack.is_empty().then(|| {
        parts.push(&text[start..]);
        parts
    })
}

fn top_level_position(text: &str, target: char, syntax: NameSyntax) -> Option<usize> {
    let mut stack = Vec::new();
    let mut previous = None;
    for (index, character) in text.char_indices() {
        if stack.is_empty() && character == target && !(target == '>' && previous == Some('-')) {
            return Some(index);
        }

        step(&mut stack, character, previous, syntax)?;
        previous = Some(character);
    }

    None
}

fn step(
    stack: &mut Vec<char>,
    character: char,
    previous: Option<char>,
    syntax: NameSyntax,
) -> Option<()> {
    let angles = syntax == NameSyntax::Angle && stack.last().is_none_or(|top| *top == '<');
    match character {
        '(' | '[' | '{' => stack.push(character),
        '<' if angles => stack.push(character),
        ')' | ']' | '}' => {
            let open = match character {
                ')' => '(',
                ']' => '[',
                _ => '{',
            };

            if stack.pop() != Some(open) {
                return None;
            }
        }
        '>' if angles && previous != Some('-') && stack.pop() != Some('<') => return None,
        _ => {}
    }

    Some(())
}

#[must_use]
pub fn parse_integer(text: &str) -> Option<IntegerValue> {
    let text = text.trim();

    match text {
        "false" => return Some(IntegerValue::Unsigned(0)),
        "true" => return Some(IntegerValue::Unsigned(1)),
        _ => {}
    }

    let (negative, digits) = text
        .strip_prefix('-')
        .map_or((false, text), |rest| (true, rest));
    let (radix, digits) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
        .map_or((10, digits), |hex| (16, hex));
    let end = digits
        .find(|character: char| !character.is_digit(radix) && character != '_')
        .unwrap_or(digits.len());
    let (number, suffix) = digits.split_at(end);
    let suffix_valid = suffix.is_empty()
        || suffix
            .chars()
            .all(|character| matches!(character, 'u' | 'U' | 'l' | 'L'))
        || matches!(
            suffix,
            "i8" | "i16"
                | "i32"
                | "i64"
                | "i128"
                | "isize"
                | "u8"
                | "u16"
                | "u32"
                | "u64"
                | "u128"
                | "usize"
        );

    if number.is_empty() || !suffix_valid {
        return None;
    }

    let magnitude = u128::from_str_radix(&number.replace('_', ""), radix).ok()?;

    if negative {
        Some(IntegerValue::Signed(
            0_i128.checked_sub_unsigned(magnitude)?,
        ))
    } else {
        Some(IntegerValue::Unsigned(magnitude))
    }
}

#[must_use]
pub fn same_integer(left: IntegerValue, right: IntegerValue) -> bool {
    match (left, right) {
        (IntegerValue::Signed(left), IntegerValue::Signed(right)) => left == right,
        (IntegerValue::Unsigned(left), IntegerValue::Unsigned(right)) => left == right,
        (IntegerValue::Signed(signed), IntegerValue::Unsigned(unsigned))
        | (IntegerValue::Unsigned(unsigned), IntegerValue::Signed(signed)) => {
            u128::try_from(signed).is_ok_and(|signed| signed == unsigned)
        }
    }
}

pub trait TypeLookup {
    fn type_info(&self, reference: TypeReference) -> Option<&TypeInfo>;
}

struct Parses<'t> {
    syntax: NameSyntax,
    parsed: RefCell<HashMap<&'t str, Rc<TypeName<'t>>>>,
}

impl<'t> Parses<'t> {
    fn new(syntax: NameSyntax) -> Self {
        Self {
            syntax,
            parsed: RefCell::default(),
        }
    }

    fn parse(&self, text: &'t str) -> Rc<TypeName<'t>> {
        if let Some(parsed) = self.parsed.borrow().get(text) {
            return Rc::clone(parsed);
        }

        let parsed = Rc::new(TypeName::parse(text, self.syntax));
        self.parsed.borrow_mut().insert(text, Rc::clone(&parsed));
        parsed
    }
}

fn names_type<'t>(
    pattern: &TypeName<'t>,
    parses: &Parses<'t>,
    info: &TypeInfo,
    types: &dyn TypeLookup,
    exact: bool,
    depth: usize,
) -> bool {
    let syntax = parses.syntax;
    let Some(identity) = info.identity.as_deref() else {
        return false;
    };

    if depth > MAX_ARGUMENT_DEPTH || NameSyntax::of(identity.language) != syntax {
        return false;
    }

    let same_base = identity.base.as_ref() == pattern.base
        || c_type_key_of_name(&identity.base)
            .is_some_and(|key| c_type_key_of_name(pattern.base).is_some_and(|other| other == key));
    if !same_base {
        return false;
    }

    let path = || {
        pattern.path.iter().filter(|segment| {
            !identity
                .inline_namespaces
                .iter()
                .any(|inline| inline.as_ref() == **segment)
        })
    };

    let length = path().count();
    let tail_matches = identity
        .path
        .len()
        .checked_sub(length)
        .and_then(|start| identity.path.get(start..))
        .is_some_and(|tail| {
            tail.iter()
                .zip(path())
                .all(|(have, want)| have.as_ref() == *want)
        });
    if !tail_matches {
        return false;
    }

    let Some(arguments) = &pattern.arguments else {
        return true;
    };

    if arguments.len() > identity.arguments.len()
        || exact && arguments.len() != identity.arguments.len()
    {
        return false;
    }

    arguments
        .iter()
        .zip(identity.arguments.iter())
        .all(|(text, argument)| argument_matches(text, argument, parses, types, depth + 1))
}

fn argument_matches<'t>(
    text: &'t str,
    argument: &TypeArgument,
    parses: &Parses<'t>,
    types: &dyn TypeLookup,
    depth: usize,
) -> bool {
    match argument {
        TypeArgument::Value(value) => {
            parse_integer(text).is_some_and(|parsed| same_integer(parsed, *value))
        }
        TypeArgument::Unknown(spelled) => spelled.as_ref() == text,
        TypeArgument::Type(reference) => types.type_info(*reference).is_some_and(|info| {
            if info.name.as_ref() == text {
                return true;
            }

            if let TypeKind::Modified { modifier, target } = &info.kind
                && let Some(word) = match modifier {
                    TypeModifier::Const => Some("const"),
                    TypeModifier::Volatile => Some("volatile"),
                    _ => None,
                }
            {
                let rest = text
                    .strip_prefix(word)
                    .filter(|rest| rest.starts_with(' '))
                    .or_else(|| text.strip_suffix(word).filter(|rest| rest.ends_with(' ')));
                return rest.is_some_and(|rest| {
                    argument_matches(
                        rest.trim(),
                        &TypeArgument::Type(*target),
                        parses,
                        types,
                        depth + 1,
                    )
                });
            }

            names_type(&parses.parse(text), parses, info, types, true, depth)
        }),
    }
}

#[derive(Debug, Default)]
pub struct TypeIndex {
    image: Option<ModuleImageId>,

    by_base: HashMap<Arc<str>, BaseTypes>,

    by_name: HashMap<Arc<str>, Vec<TypeId>>,

    keys: Vec<Arc<str>>,
}

/// The types with one base name, also kept by the last segment of their path,
/// so that a qualified search reads only the types its path could name.
#[derive(Debug, Default)]
struct BaseTypes {
    all: Vec<TypeId>,

    by_last_segment: HashMap<Arc<str>, Vec<TypeId>>,

    /// Types with inline namespaces, which a search's path may leave out, so
    /// every qualified search reads them.
    inline: Vec<TypeId>,
}

impl BaseTypes {
    fn add(&mut self, id: TypeId, identity: &TypeIdentity) {
        self.all.push(id);
        if !identity.inline_namespaces.is_empty() {
            self.inline.push(id);
        } else if let Some(last) = identity.path.last() {
            self.by_last_segment
                .entry(Arc::clone(last))
                .or_default()
                .push(id);
        }
    }
}

impl TypeIndex {
    #[must_use]
    pub fn build<'a>(
        image: Option<ModuleImageId>,
        count: usize,
        info: impl Fn(usize) -> Option<&'a TypeInfo> + Sync,
    ) -> Self {
        Self::build_searching(image, count, |_| true, info)
    }

    pub fn build_searching<'a>(
        image: Option<ModuleImageId>,
        count: usize,
        searchable: impl Fn(usize) -> bool + Sync,
        info: impl Fn(usize) -> Option<&'a TypeInfo> + Sync,
    ) -> Self {
        let ((by_base, by_name), keys) = if rayon::current_thread_index().is_some() {
            rayon::join(
                || names_by_base(count, &searchable, &info),
                || canonical_keys(count, &info),
            )
        } else {
            (
                names_by_base(count, &searchable, &info),
                canonical_keys(count, &info),
            )
        };

        Self {
            image,
            by_base,
            by_name,
            keys,
        }
    }

    pub fn free_in_parallel(self) {
        let Self {
            by_base,
            by_name,
            keys,
            ..
        } = self;
        if rayon::current_thread_index().is_some() {
            rayon::join(
                || keys.into_par_iter().with_min_len(1 << 14).for_each(drop),
                || rayon::join(|| drop(by_base), || drop(by_name)),
            );
        } else {
            drop((keys, by_base, by_name));
        }
    }

    #[must_use]
    pub fn key(&self, reference: TypeReference) -> Option<&Arc<str>> {
        if self.image != Some(reference.image) {
            return None;
        }

        self.keys.get(reference.id.index())
    }

    #[must_use]
    pub fn same_type(&self, left: TypeReference, right: TypeReference) -> bool {
        left == right
            || self.image == Some(left.image)
                && self.image == Some(right.image)
                && self
                    .keys
                    .get(left.id.index())
                    .zip(self.keys.get(right.id.index()))
                    .is_some_and(|(left, right)| left == right)
    }
}

impl NameIndex for TypeIndex {
    fn image(&self) -> Option<ModuleImageId> {
        self.image
    }

    fn by_name(&self, name: &str) -> Vec<TypeId> {
        self.by_name.get(name).cloned().unwrap_or_default()
    }

    fn by_base(&self, base: &str) -> Vec<TypeId> {
        self.by_base
            .get(base)
            .map(|types| types.all.clone())
            .unwrap_or_default()
    }

    /// A type without inline namespaces is named under a nonempty `path` only
    /// if its own path ends with the same segment, so only those are read.
    fn by_base_under(&self, base: &str, path: &[&str]) -> Vec<TypeId> {
        let Some(types) = self.by_base.get(base) else {
            return Vec::new();
        };

        let Some(last) = path.last() else {
            return types.all.clone();
        };

        let mut found = types.inline.clone();
        if let Some(ids) = types.by_last_segment.get(*last) {
            found.extend_from_slice(ids);
        }

        found
    }
}

pub trait NameIndex {
    fn image(&self) -> Option<ModuleImageId>;

    fn by_name(&self, name: &str) -> Vec<TypeId>;

    fn by_base(&self, base: &str) -> Vec<TypeId>;

    /// The types `by_base` finds, less some that `path` cannot name.
    fn by_base_under(&self, base: &str, _path: &[&str]) -> Vec<TypeId> {
        self.by_base(base)
    }

    fn reference(&self, id: TypeId) -> Option<TypeReference> {
        self.image().map(|image| TypeReference { image, id })
    }

    fn instances(
        &self,
        language: SourceLanguage,
        path: &[&str],
        base: &str,
        types: &dyn TypeLookup,
    ) -> Vec<TypeReference> {
        self.by_base(base)
            .into_iter()
            .filter_map(|id| self.reference(id))
            .filter(|reference| {
                types
                    .type_info(*reference)
                    .and_then(|info| info.identity.as_deref())
                    .is_some_and(|identity| {
                        identity.language == language
                            && identity.base.as_ref() == base
                            && identity.path.len() == path.len()
                            && identity
                                .path
                                .iter()
                                .zip(path)
                                .all(|(have, want)| have.as_ref() == *want)
                    })
            })
            .collect()
    }

    fn with_base(&self, base: &str) -> Vec<TypeReference> {
        self.by_base(base)
            .into_iter()
            .filter_map(|id| self.reference(id))
            .collect()
    }

    fn named(&self, text: &str, exact: bool, types: &dyn TypeLookup) -> Vec<TypeReference> {
        let mut found = self.by_name(text);

        for syntax in NameSyntax::ALL {
            let parses = Parses::new(syntax);
            let pattern = TypeName::parse(text, syntax);
            let key = c_type_key_of_name(pattern.base);
            let mut candidates = self.by_base_under(pattern.base, &pattern.path);
            if let Some(key) = key.as_deref() {
                candidates.extend(self.by_base_under(key, &pattern.path));
            }

            microscope_primitives::count!("type_name_candidates", candidates.len());
            for id in candidates {
                let Some(reference) = self.reference(id) else {
                    continue;
                };

                if types
                    .type_info(reference)
                    .is_some_and(|info| names_type(&pattern, &parses, info, types, exact, 0))
                {
                    found.push(id);
                }
            }
        }

        found.sort_unstable();
        found.dedup();
        found
            .into_iter()
            .filter_map(|id| self.reference(id))
            .collect()
    }
}

#[expect(clippy::type_complexity, reason = "the two indexes a TypeIndex keeps")]
fn names_by_base<'a>(
    count: usize,
    searchable: &impl Fn(usize) -> bool,
    info: &impl Fn(usize) -> Option<&'a TypeInfo>,
) -> (HashMap<Arc<str>, BaseTypes>, HashMap<Arc<str>, Vec<TypeId>>) {
    let mut by_base = HashMap::<Arc<str>, BaseTypes>::new();
    let mut by_name = HashMap::<Arc<str>, Vec<TypeId>>::new();

    for index in 0..count {
        let Some(type_info) = info(index).filter(|_| searchable(index)) else {
            continue;
        };

        let id = type_info.reference.id;

        by_name
            .entry(Arc::clone(&type_info.name))
            .or_default()
            .push(id);
        if let Some(identity) = &type_info.identity {
            by_base
                .entry(Arc::clone(&identity.base))
                .or_default()
                .add(id, identity);

            if let Some(key) = c_type_key_of_name(&identity.base)
                && key != identity.base.as_ref()
            {
                by_base.entry(Arc::from(key)).or_default().add(id, identity);
            }
        }
    }

    (by_base, by_name)
}

pub fn canonical_keys<'a>(
    count: usize,
    info: impl Fn(usize) -> Option<&'a TypeInfo>,
) -> Vec<Arc<str>> {
    let mut walk = KeyWalk {
        memo: vec![None; count],
        visiting: vec![false; count],
        depth: 0,
    };

    (0..count)
        .map(|index| canonical_key(index, &info, &mut walk))
        .collect()
}

#[expect(
    clippy::indexing_slicing,
    reason = "memo and visiting are resized to hold index before either is indexed"
)]
fn canonical_key<'a>(
    index: usize,
    info: &impl Fn(usize) -> Option<&'a TypeInfo>,
    walk: &mut KeyWalk,
) -> Arc<str> {
    if let Some(Some(key)) = walk.memo.get(index) {
        return Arc::clone(key);
    }

    let Some(type_info) = info(index) else {
        return Arc::from(format!("<malformed #{index}>"));
    };

    if index >= walk.memo.len() {
        walk.memo.resize(index + 1, None);
        walk.visiting.resize(index + 1, false);
    }

    if walk.depth > MAX_ARGUMENT_DEPTH * 4 || walk.visiting[index] {
        return Arc::from(format!("<cycle #{index}>"));
    }

    walk.visiting[index] = true;
    walk.depth += 1;
    let mut key_of = |reference: TypeReference| canonical_key(reference.id.index(), info, walk);
    let key = if let Some(identity) = &type_info.identity {
        let mut key = format!("{:?}|", identity.language);
        if identity
            .path
            .iter()
            .any(|segment| segment.as_ref() == ANONYMOUS_NAMESPACE)
        {
            let _ = write!(key, "#{index}|");
        }

        for segment in identity.path.iter() {
            let _ = write!(key, "{segment}::");
        }

        key.push_str(&identity.base);
        if !identity.arguments.is_empty() {
            key.push('<');
            for (position, argument) in identity.arguments.iter().enumerate() {
                if position > 0 {
                    key.push(',');
                }

                match argument {
                    TypeArgument::Type(reference) => key.push_str(&key_of(*reference)),
                    TypeArgument::Value(IntegerValue::Signed(value)) => {
                        let _ = write!(key, "{value}");
                    }
                    TypeArgument::Value(IntegerValue::Unsigned(value)) => {
                        let _ = write!(key, "{value}");
                    }
                    TypeArgument::Unknown(text) => {
                        let _ = write!(key, "?{text}");
                    }
                }
            }

            key.push('>');
        }

        key
    } else {
        match &type_info.kind {
            TypeKind::Pointer { target: None, .. } => "*void".to_owned(),
            TypeKind::Pointer {
                target: Some(target),
                ..
            } => format!("*{}", key_of(*target)),
            TypeKind::Reference { kind, target, .. } => format!("&{kind:?} {}", key_of(*target)),
            TypeKind::Modified { modifier, target } => format!("{modifier:?} {}", key_of(*target)),
            TypeKind::Array {
                element,
                dimensions,
                ordering,
            } => {
                let mut key = String::new();
                if *ordering == ArrayOrdering::ColumnMajor {
                    key.push_str("column-major ");
                }

                for dimension in dimensions.iter() {
                    let _ = write!(key, "[{}]", dimension.count);
                }

                key.push_str(&key_of(*element));
                key
            }
            _ => format!("#{}", type_info.name),
        }
    };

    walk.visiting[index] = false;
    walk.depth -= 1;
    let key: Arc<str> = key.into();
    walk.memo[index] = Some(Arc::clone(&key));
    key
}

struct KeyWalk {
    memo: Vec<Option<Arc<str>>>,
    visiting: Vec<bool>,
    depth: usize,
}

impl TypeLookup for &[TypeNode] {
    fn type_info(&self, reference: TypeReference) -> Option<&TypeInfo> {
        match self.get(reference.id.index())? {
            TypeNode::Resolved(info) if info.reference == reference => Some(info),
            _ => None,
        }
    }
}

#[cfg(test)]
#[path = "type_identity_tests.rs"]
mod tests;
