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
    AddressValue, ArrayDimension, ArrayOrdering, BaseType, BaseTypeEncoding, ByteOrder,
    DereferenceState, EnumerationOrigin, Enumerator, FloatValue, InspectedValue,
    InspectionCompletion, InspectionUsage, IntegerValue, ModuleImageId, NamedTypeRelationship,
    OptimizedOutReason, RecordKind, RecordMember, RecordMemberLayout, ScalarValue, SliceWords,
    TextCompletion, TextSummary, TypeArgument, TypeId, TypeInfo, TypeKind, TypeModifier,
    TypeReference, ValueAccessUnavailableReason, ValueChildren, VariableState,
    VariableUnavailableReason, VariableValue, VariableValueSource, VariantDiscriminant,
    VirtualAddress,
};

const IMAGE: ModuleImageId = ModuleImageId::new(1);

#[derive(Debug, Clone)]
enum Storage {
    Memory(u64),
    Register {
        name: &'static str,
        bytes: Vec<u8>,
    },
    OptimizedOut,

    /// A value of a dynamic type, by its index in [`World::dynamic`].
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
            Self::Dynamic(_) => panic!("a value of a dynamic type has no static type"),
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

impl World {
    #[must_use]
    pub fn new() -> Self {
        Self {
            next: 0x1000,
            ..Self::default()
        }
    }

    fn add(&mut self, name: &str, byte_size: Option<u64>, kind: TypeKind) -> TypeReference {
        let reference = TypeReference {
            image: IMAGE,
            id: TypeId::new(u32::try_from(self.types.len()).expect("few types")),
        };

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
        &self.types[usize::try_from(ty.id.get()).expect("small ids")]
    }

    pub fn base(
        &mut self,
        name: &str,
        encoding: BaseTypeEncoding,
        byte_size: u64,
    ) -> TypeReference {
        self.add(
            name,
            Some(byte_size),
            TypeKind::Base(BaseType {
                name: name.into(),
                base_name: name.into(),
                encoding,
                byte_size,
                bit_size: None,
            }),
        )
    }

    fn info_mut(&mut self, ty: TypeReference) -> &mut TypeInfo {
        &mut self.types[usize::try_from(ty.id.get()).expect("small ids")]
    }

    pub fn record(
        &mut self,
        name: &str,
        byte_size: u64,
        members: &[(&str, TypeReference, u64)],
    ) -> TypeReference {
        let record = self.add(
            name,
            Some(byte_size),
            TypeKind::Record {
                kind: RecordKind::Struct,
                members: Arc::from([]),
                bases: Arc::from([]),
                incomplete: false,
            },
        );
        self.set_members(record, members);
        record
    }

    pub fn set_bases(&mut self, record: TypeReference, bases: &[(TypeReference, u64)]) {
        let bases: Vec<microscope_core::BaseClass> = bases
            .iter()
            .map(|(ty, offset)| microscope_core::BaseClass {
                type_ref: *ty,
                layout: RecordMemberLayout::ByteOffset(*offset),
                accessibility: microscope_core::Accessibility::Public,
                virtuality: microscope_core::BaseClassVirtuality::None,
            })
            .collect();
        let TypeKind::Record {
            bases: existing, ..
        } = &mut self.info_mut(record).kind
        else {
            panic!("only records have bases");
        };
        *existing = bases.into();
    }

    fn base_offsets(&self, from: TypeReference, target: TypeReference, at: u64) -> Vec<u64> {
        let TypeKind::Record { bases, .. } = &self.info(from).kind else {
            return Vec::new();
        };

        let mut found = Vec::new();
        for base in bases.iter() {
            let RecordMemberLayout::ByteOffset(offset) = base.layout else {
                panic!("the world lays bases out at byte offsets");
            };

            if base.type_ref == target {
                found.push(at + offset);
            } else {
                found.extend(self.base_offsets(base.type_ref, target, at + offset));
            }
        }

        found
    }

    pub fn set_members(&mut self, record: TypeReference, members: &[(&str, TypeReference, u64)]) {
        let members: Vec<RecordMember> = members
            .iter()
            .map(|(member, ty, offset)| RecordMember {
                name: Some((*member).into()),
                type_ref: *ty,
                layout: RecordMemberLayout::ByteOffset(*offset),
                accessibility: microscope_core::Accessibility::Public,
                artificial: false,
                embedded: false,
                declaration: None,
            })
            .collect();
        let TypeKind::Record {
            members: existing, ..
        } = &mut self.info_mut(record).kind
        else {
            panic!("only records have members");
        };
        *existing = members.into();
    }

    pub fn function(&mut self, address: u64, generics: &[(&str, TypeReference)]) {
        self.functions.insert(
            address,
            generics
                .iter()
                .map(|(name, ty)| (Arc::from(*name), *ty))
                .collect(),
        );
    }

    pub fn variant(
        &mut self,
        name: &str,
        byte_size: u64,
        variants: &[(&str, TypeReference, u64)],
    ) -> TypeReference {
        let tag = self.base("u8", BaseTypeEncoding::Unsigned, 1);
        let member = |name: Option<&str>, ty, offset| RecordMember {
            name: name.map(Into::into),
            type_ref: ty,
            layout: RecordMemberLayout::ByteOffset(offset),
            accessibility: microscope_core::Accessibility::Public,
            artificial: name.is_none(),
            embedded: false,
            declaration: None,
        };

        let variants: Vec<microscope_core::Variant> = variants
            .iter()
            .zip(0_u128..)
            .map(|((variant, ty, offset), index)| microscope_core::Variant {
                name: None,
                selection: microscope_core::VariantSelection::Selectors(Arc::from([
                    microscope_core::VariantSelector::Value(IntegerValue::Unsigned(index)),
                ])),
                members: Arc::from([member(Some(variant), *ty, *offset)]),
            })
            .collect();
        self.add(
            name,
            Some(byte_size),
            TypeKind::Variant {
                storage: microscope_core::VariantStorageKind::Struct,
                common_members: Arc::from([]),
                bases: Arc::from([]),
                discriminant: Box::new(VariantDiscriminant::Stored(member(None, tag, 0))),
                variants: variants.into(),
                incomplete: false,
            },
        )
    }

    pub fn pointer(&mut self, target: Option<TypeReference>) -> TypeReference {
        let name = target.map_or_else(
            || "void*".to_owned(),
            |target| format!("{}*", self.info(target).name),
        );
        self.add(
            &name,
            Some(8),
            TypeKind::Pointer {
                target,
                address_class: 0,
            },
        )
    }

    pub fn reference(&mut self, target: TypeReference) -> TypeReference {
        let name = format!("{}&", self.info(target).name);
        self.add(
            &name,
            Some(8),
            TypeKind::Reference {
                kind: microscope_core::ReferenceKind::Lvalue,
                target,
                address_class: 0,
            },
        )
    }

    pub fn array(&mut self, element: TypeReference, counts: &[u64]) -> TypeReference {
        let size =
            self.info(element).byte_size.unwrap_or_default() * counts.iter().product::<u64>();
        let name = format!(
            "{}{}",
            self.info(element).name,
            counts.iter().fold(String::new(), |mut name, count| {
                use std::fmt::Write as _;
                let _ = write!(name, "[{count}]");
                name
            })
        );
        let dimensions: Vec<ArrayDimension> = counts
            .iter()
            .map(|&count| ArrayDimension {
                lower_bound: 0,
                count,
            })
            .collect();
        self.add(
            &name,
            Some(size),
            TypeKind::Array {
                element,
                dimensions: dimensions.into(),
                ordering: ArrayOrdering::RowMajor,
            },
        )
    }

    pub fn slice(&mut self, element: TypeReference) -> TypeReference {
        let name = format!("[]{}", self.info(element).name);
        self.add(
            &name,
            Some(16),
            TypeKind::Slice {
                element,
                words: SliceWords::POINTER_LENGTH,
                text: false,
            },
        )
    }

    pub fn slice_with_capacity(&mut self, element: TypeReference) -> TypeReference {
        let name = format!("[]{} with room", self.info(element).name);
        self.add(
            &name,
            Some(24),
            TypeKind::Slice {
                element,
                words: SliceWords::POINTER_LENGTH_CAPACITY,
                text: false,
            },
        )
    }

    pub fn map_type(
        &mut self,
        name: &str,
        key: TypeReference,
        value: TypeReference,
    ) -> TypeReference {
        let u64 = self.base("u64", BaseTypeEncoding::Unsigned, 8);
        let keys = self.pointer(Some(key));
        let values = self.pointer(Some(value));
        let map = self.record(
            name,
            24,
            &[("keys", keys, 0), ("values", values, 8), ("n", u64, 16)],
        );
        self.maps.push((map, key, value));
        map
    }

    pub fn shared_type(&mut self, name: &str, value: TypeReference) -> TypeReference {
        let u64 = self.base("u64", BaseTypeEncoding::Unsigned, 8);
        let pointer = self.pointer(Some(value));
        let shared = self.record(name, 16, &[("count", u64, 0), ("value", pointer, 8)]);
        self.shared.push((shared, value));
        shared
    }

    pub fn map_bytes(&mut self, keys: &[u8], values: &[u8], count: u64) -> Vec<u8> {
        let keys = self.allocate(keys);
        let values = self.allocate(values);
        let mut bytes = keys.to_le_bytes().to_vec();
        bytes.extend(values.to_le_bytes());
        bytes.extend(count.to_le_bytes());
        bytes
    }

    pub fn enumeration(
        &mut self,
        name: &str,
        representation: TypeReference,
        values: &[(&str, i128)],
    ) -> TypeReference {
        let TypeKind::Base(base) = self.info(representation).kind.clone() else {
            panic!("an enumeration's representation is a base type");
        };

        let enumerators: Vec<Enumerator> = values
            .iter()
            .map(|(enumerator, value)| Enumerator {
                name: (*enumerator).into(),
                value: if matches!(
                    base.encoding,
                    BaseTypeEncoding::Signed | BaseTypeEncoding::SignedCharacter
                ) {
                    IntegerValue::Signed(*value)
                } else {
                    IntegerValue::Unsigned(value.cast_unsigned())
                },
            })
            .collect();
        let size = base.byte_size;
        self.add(
            name,
            Some(size),
            TypeKind::Enumeration {
                representation: base,
                underlying: Some(representation),
                enumerators: enumerators.into(),
                origin: EnumerationOrigin::Language,
                scoped: false,
            },
        )
    }

    pub fn identify(
        &mut self,
        ty: TypeReference,
        language: microscope_core::SourceLanguage,
        path: &[&str],
        base: &str,
        arguments: Vec<microscope_core::TypeArgument>,
    ) {
        self.info_mut(ty).identity = Some(Arc::new(microscope_core::TypeIdentity {
            language,
            path: path.iter().map(|segment| Arc::from(*segment)).collect(),
            inline_namespaces: Arc::default(),
            base: base.into(),
            origin: if arguments.is_empty() {
                microscope_core::ArgumentOrigin::None
            } else {
                microscope_core::ArgumentOrigin::Dwarf
            },
            arguments: arguments.into(),
            pack: None,
            go: None,
        }));
    }

    pub fn pack(&mut self, ty: TypeReference, start: usize) {
        let identity = self
            .info_mut(ty)
            .identity
            .as_mut()
            .expect("an identified type");
        Arc::make_mut(identity).pack = Some(start);
    }

    pub fn typedef(&mut self, name: &str, target: TypeReference) -> TypeReference {
        let size = self.info(target).byte_size;
        self.add(
            name,
            size,
            TypeKind::Named {
                target: Some(target),
                relationship: NamedTypeRelationship::Synonym,
            },
        )
    }

    pub fn constant(&mut self, target: TypeReference) -> TypeReference {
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

    pub fn register_variable(
        &mut self,
        name: &str,
        ty: TypeReference,
        register: &'static str,
        bytes: &[u8],
    ) {
        self.objects.push(Object {
            name: name.to_owned(),
            ty,
            storage: Storage::Register {
                name: register,
                bytes: bytes.to_vec(),
            },
        });
    }

    pub fn optimized_out(&mut self, name: &str, ty: TypeReference) {
        self.objects.push(Object {
            name: name.to_owned(),
            ty,
            storage: Storage::OptimizedOut,
        });
    }

    pub fn set_register(&mut self, name: &'static str, value: u128) {
        self.registers.insert(name, Some(value));
    }

    pub fn write_register(&mut self, register: &Register, bytes: &[u8]) {
        let value = self
            .registers
            .values_mut()
            .nth(usize::from(register.number))
            .expect("a register the scope named");
        let mut wide = [0_u8; 16];
        wide[..bytes.len()].copy_from_slice(bytes);
        *value = Some(u128::from_le_bytes(wide));
    }

    pub fn lost_register(&mut self, name: &'static str) {
        self.registers.insert(name, None);
    }

    pub fn set(&mut self, name: &str, bytes: &[u8]) {
        let address = self.address_of(name);
        let region = self.memory.get_mut(&address).expect("a mapped variable");
        region[..bytes.len()].copy_from_slice(bytes);
    }

    pub fn write(&mut self, at: &Place, bytes: &[u8]) {
        match at {
            Place::Memory { address, .. } => {
                let (start, region) = self
                    .memory
                    .range_mut(..=*address)
                    .next_back()
                    .expect("a mapped place");
                let offset = usize::try_from(address - start).expect("small offsets");
                region[offset..offset + bytes.len()].copy_from_slice(bytes);
            }
            Place::Dynamic(_) => panic!("a value of a dynamic type is not written"),
            Place::Register { name, .. } => {
                for object in &mut self.objects {
                    if let Storage::Register {
                        name: register,
                        bytes: stored,
                    } = &mut object.storage
                        && register == name
                    {
                        stored[..bytes.len()].copy_from_slice(bytes);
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
            .find(|object| object.name == name)
            .map_or_else(|| panic!("no variable `{name}`"), |object| object.ty)
    }

    #[must_use]
    pub fn address_of(&self, name: &str) -> u64 {
        match self
            .objects
            .iter()
            .find(|object| object.name == name)
            .map(|object| &object.storage)
        {
            Some(Storage::Memory(address)) => *address,
            _ => panic!("`{name}` is not in memory"),
        }
    }

    fn representation(&self, mut ty: TypeReference) -> &TypeInfo {
        loop {
            match &self.info(ty).kind {
                TypeKind::Named {
                    target: Some(target),
                    ..
                }
                | TypeKind::Modified { target, .. } => {
                    ty = *target;
                }
                _ => return self.info(ty),
            }
        }
    }

    fn size(&self, ty: TypeReference) -> usize {
        usize::try_from(self.info(ty).byte_size.unwrap_or_default()).expect("small sizes")
    }

    fn read_memory(&mut self, address: u64, size: usize) -> Result<Vec<u8>, Stop> {
        let end = address.saturating_add(size as u64);
        if let Some((start, stop)) = self
            .poisoned
            .iter()
            .find(|(start, stop)| address < *stop && *start < end)
        {
            panic!("read {address:#x}..{end:#x} overlaps poisoned memory {start:#x}..{stop:#x}");
        }

        self.reads.push((address, size));
        let region = self
            .memory
            .range(..=address)
            .next_back()
            .filter(|(start, bytes)| end <= **start + bytes.len() as u64);
        let Some((start, bytes)) = region else {
            return Err(Stop::missing(VariableState::Unavailable(
                VariableUnavailableReason::MemoryInaccessible {
                    address: VirtualAddress::new(address),
                    requested: size as u64,
                    completed: 0,
                    next_address: VirtualAddress::new(address),
                },
            )));
        };

        let offset = usize::try_from(address - start).expect("small offsets");
        Ok(bytes[offset..offset + size].to_vec())
    }

    fn bytes(&mut self, place: &Place) -> Result<Vec<u8>, Stop> {
        let size = self.size(place.ty());
        match place {
            Place::Memory { address, .. } => self.read_memory(*address, size),
            Place::Register { bytes, .. } => Ok(bytes[..size.min(bytes.len())].to_vec()),
            Place::Dynamic(_) => panic!("a value of a dynamic type has no bytes"),
        }
    }

    fn decode(&self, ty: TypeReference, bytes: &[u8]) -> VariableValue {
        let mut wide = [0_u8; 16];
        wide[..bytes.len().min(16)].copy_from_slice(&bytes[..bytes.len().min(16)]);
        let raw = u128::from_le_bytes(wide);
        let signed = |size: usize| {
            let shift = 128 - size * 8;
            (raw.cast_signed() << shift) >> shift
        };

        match &self.representation(ty).kind {
            TypeKind::Base(base) => VariableValue::Scalar(match base.encoding {
                BaseTypeEncoding::Boolean => ScalarValue::Boolean(raw != 0),
                BaseTypeEncoding::Signed | BaseTypeEncoding::SignedCharacter => {
                    ScalarValue::Signed(signed(bytes.len()))
                }
                BaseTypeEncoding::Unsigned | BaseTypeEncoding::UnsignedCharacter => {
                    ScalarValue::Unsigned(raw)
                }
                BaseTypeEncoding::ComplexFloating => {
                    unreachable!("the fake program has no complex numbers")
                }
                BaseTypeEncoding::Floating => ScalarValue::Floating(match bytes.len() {
                    4 => FloatValue::Binary32(u32::try_from(raw).expect("four bytes")),
                    8 => FloatValue::Binary64(u64::try_from(raw).expect("eight bytes")),
                    _ => FloatValue::X87Extended {
                        significand: u64::try_from(raw & u128::from(u64::MAX))
                            .expect("eight bytes"),
                        sign_exponent: u16::try_from((raw >> 64) & 0xffff).expect("two bytes"),
                    },
                }),
            }),
            TypeKind::Enumeration {
                representation,
                enumerators,
                ..
            } => {
                let value = if matches!(
                    representation.encoding,
                    BaseTypeEncoding::Signed | BaseTypeEncoding::SignedCharacter
                ) {
                    IntegerValue::Signed(signed(bytes.len()))
                } else {
                    IntegerValue::Unsigned(raw)
                };

                let matches: Vec<Enumerator> = enumerators
                    .iter()
                    .filter(|enumerator| enumerator.value == value)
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
                    address: VirtualAddress::new(u64::try_from(raw).expect("eight bytes")),
                })
            }
            TypeKind::Array { dimensions, .. } => VariableValue::Array {
                dimensions: Arc::clone(dimensions),
            },
            TypeKind::Slice { words, .. } if bytes.len() as u64 >= words.span() * 8 => {
                let word = |at: u8| {
                    let at = usize::from(at) * 8;
                    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("eight bytes"))
                };

                VariableValue::Slice {
                    length: word(words.length),
                    capacity: words.capacity.map(word),
                }
            }
            _ => VariableValue::Record,
        }
    }

    fn available(
        &self,
        ty: TypeReference,
        source: VariableValueSource,
        bytes: Vec<u8>,
    ) -> VariableState {
        VariableState::Available {
            source,
            value: self.decode(ty, &bytes),
            raw: Some(bytes.into()),
            dereference: DereferenceState::NotApplicable,
            children: ValueChildren::NotApplicable,
            text: None,
            presentation: None,
        }
    }

    fn inspected(&self, ty: TypeReference, state: VariableState) -> InspectedValue {
        InspectedValue {
            type_info: Some(self.info(ty).clone()),
            state,
            completion: InspectionCompletion::Complete,
            usage: InspectionUsage::default(),
        }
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
        for offset in 0..limit {
            let at = address.wrapping_add(offset as u64);
            match self.read_memory(at, 1) {
                Ok(byte) if byte[0] == 0 => {
                    return TextSummary {
                        extent: None,
                        bytes: bytes.into(),
                        completion: TextCompletion::Complete,
                    };
                }
                Ok(byte) => bytes.push(byte[0]),
                Err(_) => {
                    return TextSummary {
                        extent: None,
                        bytes: bytes.into(),
                        completion: TextCompletion::Unreadable {
                            address: VirtualAddress::new(at),
                        },
                    };
                }
            }
        }

        TextSummary {
            extent: None,
            bytes: bytes.into(),
            completion: TextCompletion::Truncated { length: None },
        }
    }
}

impl World {
    fn plan_presented(&self, info: &TypeInfo) -> Result<Planned<Step>, Refusal> {
        let (_, value) = self
            .shared
            .iter()
            .find(|(shared, _)| *shared == info.reference)
            .ok_or_else(|| type_error(format!("`{}` is no pointer", info.name)))?;
        Ok(Planned {
            step: Step::Presented(*value),
            result: Some(*value),
            consumed: 0,
        })
    }

    fn plan_variant_member(
        info: &TypeInfo,
        variants: &[microscope_core::Variant],
        name: &str,
    ) -> Result<Planned<Step>, Refusal> {
        let (tag, member) = variants
            .iter()
            .zip(0_u8..)
            .find_map(|(variant, tag)| {
                let member = variant.members.first()?;
                (member.name.as_deref() == Some(name)).then_some((tag, member))
            })
            .ok_or_else(|| type_error(format!("`{}` has no member `{name}`", info.name)))?;
        let RecordMemberLayout::ByteOffset(offset) = member.layout else {
            panic!("the world lays members out at byte offsets");
        };

        Ok(Planned {
            step: Step::VariantMember {
                tag,
                name: name.into(),
                offset,
                ty: member.type_ref,
            },
            result: Some(member.type_ref),
            consumed: 0,
        })
    }

    fn plan_entry(&self, info: &TypeInfo) -> Result<Planned<Step>, Refusal> {
        let (_, key, value) = self
            .maps
            .iter()
            .find(|(map, ..)| *map == info.reference)
            .ok_or_else(|| type_error(format!("`{}` is no map", info.name)))?;
        Ok(Planned {
            step: Step::Entry {
                key: *key,
                value: *value,
            },
            result: Some(*value),
            consumed: 1,
        })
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

    fn target(&self) -> microscope_core::TargetDescription {
        microscope_core::TargetDescription::X86_64
    }

    fn c_base_type(&self, ty: microscope_core::CBaseType) -> Option<microscope_core::BaseType> {
        microscope_core::model::c_base_type(self.target(), ty)
    }

    fn same_type(&self, left: TypeReference, right: TypeReference) -> bool {
        if left == right {
            return true;
        }

        let (Some(left), Some(right)) = (
            self.info(left).identity.as_deref(),
            self.info(right).identity.as_deref(),
        ) else {
            return false;
        };

        left.language == right.language
            && left.path == right.path
            && left.base == right.base
            && left.arguments.len() == right.arguments.len()
            && left
                .arguments
                .iter()
                .zip(right.arguments.iter())
                .all(|pair| match pair {
                    (TypeArgument::Type(left), TypeArgument::Type(right)) => {
                        self.same_type(*left, *right)
                    }
                    (left, right) => left == right,
                })
    }
}

fn type_error(message: impl Into<String>) -> Refusal {
    Refusal::new(ErrorKind::Type, message)
}

impl Scope for World {
    type Object = usize;
    type Step = Step;

    fn lookup(&self, name: &str, _outermost: bool) -> Result<Lookup<usize>, Refusal> {
        let objects: Vec<usize> = (0..self.objects.len())
            .filter(|&index| self.objects[index].name == name)
            .collect();
        match objects.as_slice() {
            [index] if matches!(self.objects[*index].storage, Storage::Dynamic(_)) => {
                return Ok(Lookup::Dynamic(*index));
            }
            [index] => {
                return Ok(Lookup::Object {
                    object: *index,
                    ty: Ok(self.objects[*index].ty),
                });
            }
            [_, ..] => {
                return Ok(Lookup::Ambiguous(
                    (0..objects.len())
                        .map(|copy| format!("unit{copy}.c::{name}"))
                        .collect(),
                ));
            }
            [] => {}
        }

        let mut found = Vec::new();
        for info in &self.types {
            if let TypeKind::Enumeration { enumerators, .. } = &info.kind {
                for enumerator in enumerators.iter() {
                    let qualified = format!("{}::{}", info.name, enumerator.name);
                    if enumerator.name.as_ref() == name || qualified == name {
                        found.push((qualified, Exact::from(enumerator.value), info.reference));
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
            _ => Lookup::Ambiguous(found.into_iter().map(|(qualified, ..)| qualified).collect()),
        })
    }

    fn lookup_type(&self, query: &TypeQuery) -> TypeLookup {
        let found: Vec<TypeReference> = self
            .types
            .iter()
            .filter(|info| {
                !matches!(
                    info.kind,
                    TypeKind::Pointer { .. } | TypeKind::Array { .. } | TypeKind::Reference { .. }
                )
            })
            .filter(|info| {
                info.name.as_ref() == query.name
                    || c_type_key_of_name(&info.name).is_some_and(|key| key == query.name)
            })
            .map(|info| info.reference)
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
        let planned = |step, result: TypeReference, consumed| Planned {
            step,
            result: Some(result),
            consumed,
        };

        match (step, &info.kind) {
            (
                StepKind::Deref,
                TypeKind::Pointer {
                    target: Some(target),
                    ..
                }
                | TypeKind::Reference { target, .. },
            ) => Ok(planned(Step::Deref(*target), *target, 0)),
            (StepKind::Member(name), TypeKind::Record { members, .. }) => {
                let member = members
                    .iter()
                    .find(|member| member.name.as_deref() == Some(name))
                    .ok_or_else(|| type_error(format!("`{}` has no member `{name}`", info.name)))?;
                let RecordMemberLayout::ByteOffset(offset) = member.layout else {
                    panic!("the world lays members out at byte offsets");
                };

                Ok(planned(
                    Step::Member {
                        offset,
                        ty: member.type_ref,
                    },
                    member.type_ref,
                    0,
                ))
            }
            (StepKind::Member(name), TypeKind::Variant { variants, .. }) => {
                Self::plan_variant_member(info, variants, name)
            }

            (
                StepKind::Index { available },
                TypeKind::Array {
                    element,
                    dimensions,
                    ..
                },
            ) => {
                if available < dimensions.len() {
                    return Err(type_error(format!(
                        "`{}` takes {} indices",
                        info.name,
                        dimensions.len()
                    )));
                }

                Ok(planned(
                    Step::Array {
                        dimensions: Arc::clone(dimensions),
                        element_size: self.info(*element).byte_size.unwrap_or_default(),
                        ty: *element,
                    },
                    *element,
                    dimensions.len(),
                ))
            }
            (StepKind::Index { .. }, TypeKind::Slice { element, .. }) => Ok(planned(
                Step::Slice {
                    element_size: self.info(*element).byte_size.unwrap_or_default(),
                    ty: *element,
                },
                *element,
                1,
            )),
            (StepKind::Base(target), TypeKind::Record { .. }) => {
                match self.base_offsets(from, target, 0).as_slice() {
                    [offset] => Ok(planned(
                        Step::Member {
                            offset: *offset,
                            ty: target,
                        },
                        target,
                        0,
                    )),
                    [] => Err(type_error(format!(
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
            (StepKind::Entry, TypeKind::Record { .. }) => self.plan_entry(info),
            (StepKind::Deref, TypeKind::Record { .. }) => self.plan_presented(info),
            (step, _) => Err(type_error(format!(
                "`{}` does not take {step:?}",
                info.name
            ))),
        }
    }

    fn plan_dynamic(&self, step: StepKind<'_>) -> Result<Step, Refusal> {
        match step {
            StepKind::Member(name) => Ok(Step::Attribute(name.into())),
            StepKind::Entry => Ok(Step::Item),
            _ => Err(type_error("a dynamic value takes attributes and items")),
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

        let number = self
            .registers
            .keys()
            .position(|register| *register == name)?;
        Some(Register {
            number: u16::try_from(number).ok()?,
            width: 64,
        })
    }

    fn types_with_base(&self, base: &str) -> Vec<TypeReference> {
        self.types
            .iter()
            .filter(|info| {
                info.identity
                    .as_deref()
                    .is_some_and(|identity| identity.base.as_ref() == base)
            })
            .map(|info| info.reference)
            .collect()
    }

    fn global_step(&self, name: &str) -> Result<Option<(Step, TypeReference)>, Refusal> {
        let mut objects = (0..self.objects.len()).filter(|&index| self.objects[index].name == name);
        match (objects.next(), objects.next()) {
            (Some(index), None) => Ok(Some((Step::Global(index), self.objects[index].ty))),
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
