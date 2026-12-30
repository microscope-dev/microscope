#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    reason = "a test double reports misuse by panicking"
)]
#![expect(
    clippy::indexing_slicing,
    reason = "a test double reports misuse by panicking"
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use super::error::ErrorKind;
use super::number::{Exact, Float};
use super::target::{
    Key, Loaded, LoadedValue, Lookup, Machine, Planned, Refusal, Register, Rules, Scope, StepKind,
    Stop, TextSpan, TypeLookup, TypeQuery,
};
use super::types::{TypeSource, c_type_key_of_name};
use microscope_core::{
    Accessibility, AddressValue, ArgumentOrigin, ArrayDimension, ArrayOrdering, BaseClass,
    BaseClassVirtuality, BaseType, BaseTypeEncoding, ByteOrder, CBaseType, DereferenceState,
    EnumerationOrigin, Enumerator, FloatValue, InspectedValue, InspectionCompletion,
    InspectionUsage, IntegerValue, ModuleImageId, NamedTypeRelationship, OptimizedOutReason,
    Presentation, RecordKind, RecordMember, RecordMemberLayout, ReferenceKind, ScalarValue,
    SliceWords, SourceLanguage, TargetDescription, TextCompletion, TextSummary, TypeArgument,
    TypeId, TypeIdentity, TypeInfo, TypeKind, TypeModifier, TypeReference,
    ValueAccessUnavailableReason, ValueChildren, VariableState, VariableUnavailableReason,
    VariableValue, VariableValueSource, Variant, VariantDiscriminant, VariantSelection,
    VariantSelector, VariantStorageKind, VirtualAddress,
};

const IMAGE: ModuleImageId = ModuleImageId::new(1);

#[derive(Debug, Clone)]
enum Storage {
    Memory(u64),
    Register { name: &'static str, bytes: Vec<u8> },
    OptimizedOut,
    Dynamic(usize),
}

#[derive(Debug, Clone)]
struct Object {
    name: String,
    ty: TypeReference,
    storage: Storage,
}

#[derive(Debug, Clone)]
pub enum Place {
    Memory {
        address: u64,
        ty: TypeReference,
    },
    Register {
        name: &'static str,
        bytes: Vec<u8>,
        ty: TypeReference,
    },
    Dynamic(usize),
}

impl Place {
    const fn ty(&self) -> TypeReference {
        match self {
            Self::Memory { ty, .. } | Self::Register { ty, .. } => *ty,
            Self::Dynamic(_) => panic!("a dynamic value has no static type"),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Step {
    Deref(TypeReference),
    Member {
        offset: u64,
        ty: TypeReference,
    },
    VariantMember {
        tag: u8,
        name: Arc<str>,
        offset: u64,
        ty: TypeReference,
    },
    Array {
        dimensions: Arc<[ArrayDimension]>,
        element_size: u64,
        ty: TypeReference,
    },
    Slice {
        element_size: u64,
        ty: TypeReference,
    },
    Global(usize),
    Entry {
        key: TypeReference,
        value: TypeReference,
    },
    Presented(TypeReference),
    Attribute(Arc<str>),
    Item,
}

#[derive(Debug, Clone, Default)]
pub struct World {
    types: Vec<TypeInfo>,
    objects: Vec<Object>,
    memory: BTreeMap<u64, Vec<u8>>,
    poisoned: Vec<(u64, u64)>,
    registers: BTreeMap<&'static str, Option<u128>>,
    next: u64,
    pub reads: Vec<(u64, usize)>,
    pub work: Option<u64>,
    maps: Vec<(TypeReference, TypeReference, TypeReference)>,
    shared: Vec<(TypeReference, TypeReference)>,
    pub task: Option<u64>,
    pub call: Option<super::target::CallValues>,
    functions: BTreeMap<u64, Vec<(Arc<str>, TypeReference)>>,
    dynamic: Vec<Dynamic>,
}

#[derive(Debug, Clone)]
pub enum Dynamic {
    Nothing,
    Bool(bool),
    Int(i128),
    BigInt(&'static str),
    Float(f64),
    Str(&'static str),
    Bytes(&'static [u8]),
    List(Vec<usize>),
    Tuple(Vec<usize>),
    Dict(Vec<(usize, usize)>),
    Instance {
        type_name: &'static str,
        bases: Vec<&'static str>,
        attributes: Vec<(&'static str, usize)>,
    },
}

impl Dynamic {
    const fn type_name(&self) -> &'static str {
        match self {
            Self::Nothing => "NoneType",
            Self::Bool(_) => "bool",
            Self::Int(_) | Self::BigInt(_) => "int",
            Self::Float(_) => "float",
            Self::Str(_) => "str",
            Self::Bytes(_) => "bytes",
            Self::List(_) => "list",
            Self::Tuple(_) => "tuple",
            Self::Dict(_) => "dict",
            Self::Instance { type_name, .. } => type_name,
        }
    }
}

fn field(name: Option<&str>, type_ref: TypeReference, offset: u64) -> RecordMember {
    RecordMember {
        name: name.map(Into::into),
        type_ref,
        layout: RecordMemberLayout::ByteOffset(offset),
        accessibility: Accessibility::Public,
        artificial: name.is_none(),
        embedded: false,
        declaration: None,
    }
}

fn type_err(msg: impl Into<String>) -> Refusal {
    Refusal::new(ErrorKind::Type, msg)
}

fn refuse(kind: ErrorKind, msg: impl Into<String>) -> Stop {
    Stop::Refused(Refusal::new(kind, msg))
}

fn unavail(reason: VariableUnavailableReason) -> Stop {
    Stop::missing(VariableState::Unavailable(reason))
}

fn text_summary(bytes: &[u8], completion: TextCompletion) -> TextSummary {
    TextSummary {
        extent: None,
        bytes: bytes.into(),
        completion,
    }
}

fn available_state(
    source: VariableValueSource,
    value: VariableValue,
    raw: Option<Vec<u8>>,
    presentation: Option<Arc<Presentation>>,
) -> VariableState {
    VariableState::Available {
        source,
        value,
        raw: raw.map(Into::into),
        dereference: DereferenceState::NotApplicable,
        children: ValueChildren::NotApplicable,
        text: None,
        presentation,
    }
}

fn le_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().expect("8 bytes"))
}

const fn is_signed(enc: BaseTypeEncoding) -> bool {
    matches!(
        enc,
        BaseTypeEncoding::Signed | BaseTypeEncoding::SignedCharacter
    )
}

const fn byte_offset(layout: &RecordMemberLayout) -> u64 {
    match *layout {
        RecordMemberLayout::ByteOffset(offset) => offset,
        _ => panic!("byte offsets only"),
    }
}

impl World {
    #[must_use]
    pub fn new() -> Self {
        Self {
            next: 0x1000,
            ..Self::default()
        }
    }

    fn add(&mut self, name: &str, byte_size: Option<u64>, kind: TypeKind) -> TypeReference {
        let id = TypeId::new(u32::try_from(self.types.len()).expect("few types"));
        let reference = TypeReference { image: IMAGE, id };
        self.types.push(TypeInfo {
            reference,
            name: name.into(),
            byte_size,
            kind,
            identity: None,
        });
        reference
    }

    fn info(&self, ty: TypeReference) -> &TypeInfo {
        &self.types[ty.id.get() as usize]
    }

    fn info_mut(&mut self, ty: TypeReference) -> &mut TypeInfo {
        &mut self.types[ty.id.get() as usize]
    }

    pub fn base(
        &mut self,
        name: &str,
        encoding: BaseTypeEncoding,
        byte_size: u64,
    ) -> TypeReference {
        let kind = TypeKind::Base(BaseType {
            name: name.into(),
            base_name: name.into(),
            encoding,
            byte_size,
            bit_size: None,
        });
        self.add(name, Some(byte_size), kind)
    }

    pub fn record(
        &mut self,
        name: &str,
        size: u64,
        members: &[(&str, TypeReference, u64)],
    ) -> TypeReference {
        let kind = TypeKind::Record {
            kind: RecordKind::Struct,
            members: Arc::from([]),
            bases: Arc::from([]),
            incomplete: false,
        };
        let ty = self.add(name, Some(size), kind);
        self.set_members(ty, members);
        ty
    }

    pub fn set_members(&mut self, record: TypeReference, members: &[(&str, TypeReference, u64)]) {
        let list: Vec<_> = members
            .iter()
            .map(|&(n, ty, off)| field(Some(n), ty, off))
            .collect();
        let TypeKind::Record { members: dst, .. } = &mut self.info_mut(record).kind else {
            panic!("only records have members");
        };
        *dst = list.into();
    }

    fn set_bases(&mut self, record: TypeReference, bases: &[(TypeReference, u64)]) {
        let list: Vec<_> = bases
            .iter()
            .map(|&(type_ref, off)| BaseClass {
                type_ref,
                layout: RecordMemberLayout::ByteOffset(off),
                accessibility: Accessibility::Public,
                virtuality: BaseClassVirtuality::None,
            })
            .collect();
        let TypeKind::Record { bases: dst, .. } = &mut self.info_mut(record).kind else {
            panic!("only records have bases");
        };
        *dst = list.into();
    }

    fn base_offsets(&self, from: TypeReference, target: TypeReference, at: u64) -> Vec<u64> {
        let TypeKind::Record { bases, .. } = &self.info(from).kind else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for base in bases.iter() {
            let off = at + byte_offset(&base.layout);
            if base.type_ref == target {
                found.push(off);
            } else {
                found.extend(self.base_offsets(base.type_ref, target, off));
            }
        }
        found
    }

    pub fn function(&mut self, address: u64, generics: &[(&str, TypeReference)]) {
        let list = generics.iter().map(|&(n, ty)| (Arc::from(n), ty)).collect();
        self.functions.insert(address, list);
    }

    fn variant(
        &mut self,
        name: &str,
        size: u64,
        variants: &[(&str, TypeReference, u64)],
    ) -> TypeReference {
        let tag = self.base("u8", BaseTypeEncoding::Unsigned, 1);
        let list: Vec<_> = variants
            .iter()
            .zip(0_u128..)
            .map(|(&(v, ty, off), i)| Variant {
                name: None,
                selection: VariantSelection::Selectors(Arc::from([VariantSelector::Value(
                    IntegerValue::Unsigned(i),
                )])),
                members: Arc::from([field(Some(v), ty, off)]),
            })
            .collect();
        let kind = TypeKind::Variant {
            storage: VariantStorageKind::Struct,
            common_members: Arc::from([]),
            bases: Arc::from([]),
            discriminant: Box::new(VariantDiscriminant::Stored(field(None, tag, 0))),
            variants: list.into(),
            incomplete: false,
        };
        self.add(name, Some(size), kind)
    }

    pub fn pointer(&mut self, target: Option<TypeReference>) -> TypeReference {
        let name = target.map_or_else(|| "void*".to_owned(), |t| format!("{}*", self.info(t).name));
        self.add(
            &name,
            Some(8),
            TypeKind::Pointer {
                target,
                address_class: 0,
            },
        )
    }

    fn reference(&mut self, target: TypeReference) -> TypeReference {
        let name = format!("{}&", self.info(target).name);
        let kind = TypeKind::Reference {
            kind: ReferenceKind::Lvalue,
            target,
            address_class: 0,
        };
        self.add(&name, Some(8), kind)
    }

    pub fn array(&mut self, element: TypeReference, counts: &[u64]) -> TypeReference {
        use std::fmt::Write as _;
        let size =
            self.info(element).byte_size.unwrap_or_default() * counts.iter().product::<u64>();
        let mut name = self.info(element).name.to_string();
        for &count in counts {
            let _ = write!(name, "[{count}]");
        }
        let dimensions: Vec<_> = counts
            .iter()
            .map(|&count| ArrayDimension {
                lower_bound: 0,
                count,
            })
            .collect();
        let kind = TypeKind::Array {
            element,
            dimensions: dimensions.into(),
            ordering: ArrayOrdering::RowMajor,
        };
        self.add(&name, Some(size), kind)
    }

    fn slice_kind(&mut self, element: TypeReference, cap: bool) -> TypeReference {
        let name = if cap {
            format!("[]{} with room", self.info(element).name)
        } else {
            format!("[]{}", self.info(element).name)
        };
        let words = if cap {
            SliceWords::POINTER_LENGTH_CAPACITY
        } else {
            SliceWords::POINTER_LENGTH
        };
        self.add(
            &name,
            Some(if cap { 24 } else { 16 }),
            TypeKind::Slice {
                element,
                words,
                text: false,
            },
        )
    }

    fn map_type(&mut self, name: &str, key: TypeReference, value: TypeReference) -> TypeReference {
        let (u64_ty, ks, vs) = (
            self.base("u64", BaseTypeEncoding::Unsigned, 8),
            self.pointer(Some(key)),
            self.pointer(Some(value)),
        );
        let map = self.record(
            name,
            24,
            &[("keys", ks, 0), ("values", vs, 8), ("n", u64_ty, 16)],
        );
        self.maps.push((map, key, value));
        map
    }

    fn shared_type(&mut self, name: &str, value: TypeReference) -> TypeReference {
        let (u64_ty, ptr) = (
            self.base("u64", BaseTypeEncoding::Unsigned, 8),
            self.pointer(Some(value)),
        );
        let shared = self.record(name, 16, &[("count", u64_ty, 0), ("value", ptr, 8)]);
        self.shared.push((shared, value));
        shared
    }

    pub fn enumeration(
        &mut self,
        name: &str,
        repr: TypeReference,
        values: &[(&str, i128)],
    ) -> TypeReference {
        let TypeKind::Base(base) = self.info(repr).kind.clone() else {
            panic!("enum representation must be a base type");
        };
        let signed = is_signed(base.encoding);
        let enumerators: Vec<_> = values
            .iter()
            .map(|&(label, v)| Enumerator {
                name: label.into(),
                value: if signed {
                    IntegerValue::Signed(v)
                } else {
                    IntegerValue::Unsigned(v.cast_unsigned())
                },
            })
            .collect();
        let size = base.byte_size;
        let kind = TypeKind::Enumeration {
            representation: base,
            underlying: Some(repr),
            enumerators: enumerators.into(),
            origin: EnumerationOrigin::Language,
            scoped: false,
        };
        self.add(name, Some(size), kind)
    }

    pub fn identify(
        &mut self,
        ty: TypeReference,
        language: SourceLanguage,
        path: &[&str],
        base: &str,
        arguments: Vec<TypeArgument>,
    ) {
        let origin = if arguments.is_empty() {
            ArgumentOrigin::None
        } else {
            ArgumentOrigin::Dwarf
        };
        self.info_mut(ty).identity = Some(Arc::new(TypeIdentity {
            language,
            path: path.iter().map(|s| Arc::from(*s)).collect(),
            inline_namespaces: Arc::default(),
            base: base.into(),
            origin,
            arguments: arguments.into(),
            pack: None,
            go: None,
        }));
    }

    pub fn pack(&mut self, ty: TypeReference, start: usize) {
        Arc::make_mut(self.info_mut(ty).identity.as_mut().expect("identified")).pack = Some(start);
    }

    pub fn typedef(&mut self, name: &str, target: TypeReference) -> TypeReference {
        let size = self.info(target).byte_size;
        let kind = TypeKind::Named {
            target: Some(target),
            relationship: NamedTypeRelationship::Synonym,
        };
        self.add(name, size, kind)
    }

    fn constant(&mut self, target: TypeReference) -> TypeReference {
        let name = format!("const {}", self.info(target).name);
        let size = self.info(target).byte_size;
        self.add(
            &name,
            size,
            TypeKind::Modified {
                modifier: TypeModifier::Const,
                target,
            },
        )
    }

    pub fn allocate(&mut self, bytes: &[u8]) -> u64 {
        let address = self.next;
        self.memory.insert(address, bytes.to_vec());
        self.next += (bytes.len() as u64).div_ceil(16) * 16 + 16;
        address
    }

    pub fn map(&mut self, address: u64, bytes: &[u8]) {
        self.memory.insert(address, bytes.to_vec());
    }

    pub fn variable(&mut self, name: &str, ty: TypeReference, bytes: &[u8]) -> u64 {
        let address = self.allocate(bytes);
        self.objects.push(Object {
            name: name.to_owned(),
            ty,
            storage: Storage::Memory(address),
        });
        address
    }

    pub fn write_register(&mut self, register: &Register, bytes: &[u8]) {
        let slot = self
            .registers
            .values_mut()
            .nth(usize::from(register.number))
            .expect("register");
        let mut wide = [0_u8; 16];
        wide[..bytes.len()].copy_from_slice(bytes);
        *slot = Some(u128::from_le_bytes(wide));
    }

    pub fn set(&mut self, name: &str, bytes: &[u8]) {
        let address = self.address_of(name);
        self.memory.get_mut(&address).expect("mapped")[..bytes.len()].copy_from_slice(bytes);
    }

    pub fn write(&mut self, at: &Place, bytes: &[u8]) {
        match at {
            Place::Memory { address, .. } => {
                let (start, region) = self
                    .memory
                    .range_mut(..=*address)
                    .next_back()
                    .expect("mapped");
                let off = usize::try_from(address - start).expect("offset");
                region[off..off + bytes.len()].copy_from_slice(bytes);
            }
            Place::Dynamic(_) => panic!("dynamic value is not written"),
            Place::Register { name, .. } => {
                for obj in &mut self.objects {
                    if let Storage::Register {
                        name: reg,
                        bytes: dst,
                    } = &mut obj.storage
                        && reg == name
                    {
                        dst[..bytes.len()].copy_from_slice(bytes);
                    }
                }
            }
        }
    }

    pub fn poison(&mut self, address: u64, size: u64) {
        self.poisoned.push((address, address + size));
    }

    #[must_use]
    pub fn type_of(&self, name: &str) -> TypeReference {
        self.objects
            .iter()
            .find(|o| o.name == name)
            .map_or_else(|| panic!("no `{name}`"), |o| o.ty)
    }

    #[must_use]
    pub fn address_of(&self, name: &str) -> u64 {
        match self
            .objects
            .iter()
            .find(|o| o.name == name)
            .map(|o| &o.storage)
        {
            Some(Storage::Memory(address)) => *address,
            _ => panic!("`{name}` is not in memory"),
        }
    }

    fn representation(&self, mut ty: TypeReference) -> &TypeInfo {
        loop {
            match &self.info(ty).kind {
                TypeKind::Named {
                    target: Some(t), ..
                }
                | TypeKind::Modified { target: t, .. } => ty = *t,
                _ => return self.info(ty),
            }
        }
    }

    fn size(&self, ty: TypeReference) -> usize {
        usize::try_from(self.info(ty).byte_size.unwrap_or_default()).expect("size")
    }

    fn read_memory(&mut self, address: u64, size: usize) -> Result<Vec<u8>, Stop> {
        let end = address.saturating_add(size as u64);
        if let Some((lo, hi)) = self
            .poisoned
            .iter()
            .find(|(lo, hi)| address < *hi && *lo < end)
        {
            panic!("read {address:#x}..{end:#x} overlaps poisoned {lo:#x}..{hi:#x}");
        }
        self.reads.push((address, size));
        let Some((start, bytes)) = self
            .memory
            .range(..=address)
            .next_back()
            .filter(|(start, bytes)| end <= **start + bytes.len() as u64)
        else {
            return Err(unavail(VariableUnavailableReason::MemoryInaccessible {
                address: VirtualAddress::new(address),
                requested: size as u64,
                completed: 0,
                next_address: VirtualAddress::new(address),
            }));
        };
        let off = usize::try_from(address - start).expect("offset");
        Ok(bytes[off..off + size].to_vec())
    }

    fn bytes(&mut self, place: &Place) -> Result<Vec<u8>, Stop> {
        let size = self.size(place.ty());
        match place {
            Place::Memory { address, .. } => self.read_memory(*address, size),
            Place::Register { bytes, .. } => Ok(bytes[..size.min(bytes.len())].to_vec()),
            Place::Dynamic(_) => panic!("dynamic value has no bytes"),
        }
    }

    fn decode(&self, ty: TypeReference, bytes: &[u8]) -> VariableValue {
        let mut wide = [0_u8; 16];
        let copy = bytes.len().min(16);
        wide[..copy].copy_from_slice(&bytes[..copy]);
        let raw = u128::from_le_bytes(wide);
        let signed = || (raw.cast_signed() << (128 - bytes.len() * 8)) >> (128 - bytes.len() * 8);

        match &self.representation(ty).kind {
            TypeKind::Base(base) => VariableValue::Scalar(match base.encoding {
                BaseTypeEncoding::Boolean => ScalarValue::Boolean(raw != 0),
                BaseTypeEncoding::Signed | BaseTypeEncoding::SignedCharacter => {
                    ScalarValue::Signed(signed())
                }
                BaseTypeEncoding::Unsigned | BaseTypeEncoding::UnsignedCharacter => {
                    ScalarValue::Unsigned(raw)
                }
                BaseTypeEncoding::ComplexFloating => unreachable!("no complex numbers"),
                BaseTypeEncoding::Floating => ScalarValue::Floating(match bytes.len() {
                    4 => FloatValue::Binary32(u32::try_from(raw).expect("4 bytes")),
                    8 => FloatValue::Binary64(u64::try_from(raw).expect("8 bytes")),
                    _ => FloatValue::X87Extended {
                        significand: u64::try_from(raw & u128::from(u64::MAX)).expect("8 bytes"),
                        sign_exponent: u16::try_from((raw >> 64) & 0xffff).expect("2 bytes"),
                    },
                }),
            }),
            TypeKind::Enumeration {
                representation,
                enumerators,
                ..
            } => {
                let value = if is_signed(representation.encoding) {
                    IntegerValue::Signed(signed())
                } else {
                    IntegerValue::Unsigned(raw)
                };
                let matches: Vec<_> = enumerators
                    .iter()
                    .filter(|e| e.value == value)
                    .cloned()
                    .collect();
                VariableValue::Enumeration {
                    value,
                    matches: matches.into(),
                }
            }
            TypeKind::Pointer { .. } | TypeKind::Reference { .. } => {
                VariableValue::Address(AddressValue {
                    function: None,
                    address: VirtualAddress::new(u64::try_from(raw).expect("8 bytes")),
                })
            }
            TypeKind::Array { dimensions, .. } => VariableValue::Array {
                dimensions: Arc::clone(dimensions),
            },
            TypeKind::Slice { words, .. } if bytes.len() as u64 >= words.span() * 8 => {
                VariableValue::Slice {
                    length: le_u64(bytes, usize::from(words.length) * 8),
                    capacity: words.capacity.map(|at| le_u64(bytes, usize::from(at) * 8)),
                }
            }
            _ => VariableValue::Record,
        }
    }

    fn inspected(
        &self,
        ty: TypeReference,
        source: VariableValueSource,
        bytes: Vec<u8>,
    ) -> InspectedValue {
        let state = available_state(source, self.decode(ty, &bytes), Some(bytes), None);
        self.finish(Some(self.info(ty).clone()), state)
    }

    fn is_char(&self, ty: TypeReference) -> bool {
        matches!(
            &self.representation(ty).kind,
            TypeKind::Base(BaseType {
                encoding: BaseTypeEncoding::SignedCharacter | BaseTypeEncoding::UnsignedCharacter,
                ..
            })
        )
    }

    fn c_string(&mut self, address: u64, limit: usize) -> TextSummary {
        let mut bytes = Vec::new();
        for off in 0..limit {
            let at = address.wrapping_add(off as u64);
            match self.read_memory(at, 1) {
                Ok(b) if b[0] == 0 => return text_summary(&bytes, TextCompletion::Complete),
                Ok(b) => bytes.push(b[0]),
                Err(_) => {
                    return text_summary(
                        &bytes,
                        TextCompletion::Unreadable {
                            address: VirtualAddress::new(at),
                        },
                    );
                }
            }
        }
        text_summary(&bytes, TextCompletion::Truncated { length: None })
    }

    fn plan_member(info: &TypeInfo, name: &str) -> Result<Planned<Step>, Refusal> {
        match &info.kind {
            TypeKind::Record { members, .. } => {
                let m = members
                    .iter()
                    .find(|m| m.name.as_deref() == Some(name))
                    .ok_or_else(|| type_err(format!("`{}` has no member `{name}`", info.name)))?;
                Ok(Planned {
                    step: Step::Member {
                        offset: byte_offset(&m.layout),
                        ty: m.type_ref,
                    },
                    result: Some(m.type_ref),
                    consumed: 0,
                })
            }
            TypeKind::Variant { variants, .. } => {
                let (tag, m) = variants
                    .iter()
                    .zip(0_u8..)
                    .find_map(|(v, tag)| {
                        let m = v.members.first()?;
                        (m.name.as_deref() == Some(name)).then_some((tag, m))
                    })
                    .ok_or_else(|| type_err(format!("`{}` has no member `{name}`", info.name)))?;
                Ok(Planned {
                    step: Step::VariantMember {
                        tag,
                        name: name.into(),
                        offset: byte_offset(&m.layout),
                        ty: m.type_ref,
                    },
                    result: Some(m.type_ref),
                    consumed: 0,
                })
            }
            _ => Err(type_err(format!(
                "`{}` does not take member `{name}`",
                info.name
            ))),
        }
    }
}

impl TypeSource for World {
    fn type_info(&self, ty: TypeReference) -> Option<&TypeInfo> {
        (ty.image == IMAGE).then(|| self.info(ty))
    }

    fn pointer_size(&self) -> u8 {
        8
    }
    fn byte_order(&self) -> ByteOrder {
        ByteOrder::Little
    }
    fn target(&self) -> TargetDescription {
        TargetDescription::X86_64
    }

    fn c_base_type(&self, ty: CBaseType) -> Option<BaseType> {
        microscope_core::model::c_base_type(self.target(), ty)
    }

    fn same_type(&self, left: TypeReference, right: TypeReference) -> bool {
        if left == right {
            return true;
        }
        let (Some(l), Some(r)) = (
            self.info(left).identity.as_deref(),
            self.info(right).identity.as_deref(),
        ) else {
            return false;
        };
        l.language == r.language
            && l.path == r.path
            && l.base == r.base
            && l.arguments.len() == r.arguments.len()
            && l.arguments
                .iter()
                .zip(r.arguments.iter())
                .all(|pair| match pair {
                    (TypeArgument::Type(a), TypeArgument::Type(b)) => self.same_type(*a, *b),
                    (a, b) => a == b,
                })
    }
}

impl Scope for World {
    type Object = usize;
    type Step = Step;

    fn lookup(&self, name: &str, _outermost: bool) -> Result<Lookup<usize>, Refusal> {
        let objs: Vec<_> = (0..self.objects.len())
            .filter(|&i| self.objects[i].name == name)
            .collect();
        match objs.as_slice() {
            [i] if matches!(self.objects[*i].storage, Storage::Dynamic(_)) => {
                return Ok(Lookup::Dynamic(*i));
            }
            [i] => {
                return Ok(Lookup::Object {
                    object: *i,
                    ty: Ok(self.objects[*i].ty),
                });
            }
            [_, ..] => {
                return Ok(Lookup::Ambiguous(
                    (0..objs.len())
                        .map(|c| format!("unit{c}.c::{name}"))
                        .collect(),
                ));
            }
            [] => {}
        }
        let mut found = Vec::new();
        for info in &self.types {
            if let TypeKind::Enumeration { enumerators, .. } = &info.kind {
                for e in enumerators.iter() {
                    let qual = format!("{}::{}", info.name, e.name);
                    if e.name.as_ref() == name || qual == name {
                        found.push((qual, Exact::from(e.value), info.reference));
                    }
                }
            }
        }
        Ok(match found.as_slice() {
            [] => Lookup::NotFound,
            [(_, value, ty)] => Lookup::Enumerator {
                value: *value,
                ty: *ty,
            },
            _ => Lookup::Ambiguous(found.into_iter().map(|(q, ..)| q).collect()),
        })
    }

    fn lookup_type(&self, query: &TypeQuery) -> TypeLookup {
        let found: Vec<_> = self
            .types
            .iter()
            .filter(|i| {
                !matches!(
                    i.kind,
                    TypeKind::Pointer { .. } | TypeKind::Array { .. } | TypeKind::Reference { .. }
                ) && (i.name.as_ref() == query.name
                    || c_type_key_of_name(&i.name).is_some_and(|k| k == query.name))
            })
            .map(|i| i.reference)
            .collect();
        match found.as_slice() {
            [] => TypeLookup::NotFound,
            [ty] => TypeLookup::Found(*ty),
            _ => TypeLookup::Ambiguous(
                found
                    .iter()
                    .map(|ty| self.info(*ty).name.to_string())
                    .collect(),
            ),
        }
    }

    fn plan(&self, from: TypeReference, step: StepKind<'_>) -> Result<Planned<Step>, Refusal> {
        let info = self.representation(from);
        let ok = |step, result, consumed| Planned {
            step,
            result: Some(result),
            consumed,
        };
        match (step, &info.kind) {
            (StepKind::Member(name), _) => Self::plan_member(info, name),
            (
                StepKind::Deref,
                TypeKind::Pointer {
                    target: Some(t), ..
                }
                | TypeKind::Reference { target: t, .. },
            ) => Ok(ok(Step::Deref(*t), *t, 0)),
            (
                StepKind::Index { available },
                TypeKind::Array {
                    element,
                    dimensions,
                    ..
                },
            ) => {
                if available < dimensions.len() {
                    return Err(type_err(format!(
                        "`{}` takes {} indices",
                        info.name,
                        dimensions.len()
                    )));
                }
                let element_size = self.info(*element).byte_size.unwrap_or_default();
                Ok(ok(
                    Step::Array {
                        dimensions: Arc::clone(dimensions),
                        element_size,
                        ty: *element,
                    },
                    *element,
                    dimensions.len(),
                ))
            }
            (StepKind::Index { .. }, TypeKind::Slice { element, .. }) => {
                let element_size = self.info(*element).byte_size.unwrap_or_default();
                Ok(ok(
                    Step::Slice {
                        element_size,
                        ty: *element,
                    },
                    *element,
                    1,
                ))
            }
            (StepKind::Base(target), TypeKind::Record { .. }) => {
                match self.base_offsets(from, target, 0).as_slice() {
                    [offset] => Ok(ok(
                        Step::Member {
                            offset: *offset,
                            ty: target,
                        },
                        target,
                        0,
                    )),
                    [] => Err(type_err(format!(
                        "`{}` is not a base class of `{}`",
                        self.info(target).name,
                        info.name
                    ))),
                    _ => Err(Refusal::new(
                        ErrorKind::AmbiguousName,
                        format!(
                            "`{}` has several `{}` base class subobjects",
                            info.name,
                            self.info(target).name
                        ),
                    )),
                }
            }
            (StepKind::Entry, TypeKind::Record { .. }) => {
                let &(_, key, value) = self
                    .maps
                    .iter()
                    .find(|(m, ..)| *m == info.reference)
                    .ok_or_else(|| type_err(format!("`{}` is no map", info.name)))?;
                Ok(ok(Step::Entry { key, value }, value, 1))
            }
            (StepKind::Deref, TypeKind::Record { .. }) => {
                let &(_, value) = self
                    .shared
                    .iter()
                    .find(|(s, _)| *s == info.reference)
                    .ok_or_else(|| type_err(format!("`{}` is no pointer", info.name)))?;
                Ok(ok(Step::Presented(value), value, 0))
            }
            (step, _) => Err(type_err(format!("`{}` does not take {step:?}", info.name))),
        }
    }

    fn plan_dynamic(&self, step: StepKind<'_>) -> Result<Step, Refusal> {
        match step {
            StepKind::Member(name) => Ok(Step::Attribute(name.into())),
            StepKind::Entry => Ok(Step::Item),
            _ => Err(type_err("a dynamic value takes attributes and items")),
        }
    }

    fn dynamic_type(&self, name: &str) -> bool {
        name == "py" && !self.dynamic.is_empty()
    }
    fn call_values(&self) -> Option<&super::target::CallValues> {
        self.call.as_ref()
    }

    fn register(&self, name: &str) -> Option<Register> {
        let name = match name {
            "pc" => "rip",
            "sp" => "rsp",
            "fp" => "rbp",
            other => other,
        };
        let number = self.registers.keys().position(|r| *r == name)?;
        Some(Register {
            number: u16::try_from(number).ok()?,
            width: 64,
        })
    }

    fn types_with_base(&self, base: &str) -> Vec<TypeReference> {
        self.types
            .iter()
            .filter(|i| {
                i.identity
                    .as_deref()
                    .is_some_and(|id| id.base.as_ref() == base)
            })
            .map(|i| i.reference)
            .collect()
    }

    fn global_step(&self, name: &str) -> Result<Option<(Step, TypeReference)>, Refusal> {
        let mut objs = (0..self.objects.len()).filter(|&i| self.objects[i].name == name);
        match (objs.next(), objs.next()) {
            (Some(i), None) => Ok(Some((Step::Global(i), self.objects[i].ty))),
            (None, _) => Ok(None),
            (Some(_), Some(_)) => Err(Refusal::new(
                ErrorKind::AmbiguousName,
                format!("several variables are named `{name}`"),
            )),
        }
    }
}

mod machine;
pub use machine::{memory, python, scalars, syscall, world};
