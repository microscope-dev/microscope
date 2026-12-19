use super::{
    AddressValue, Arc, BaseTypeEncoding, DereferenceState, Dynamic, ErrorKind, Exact, Float,
    FloatValue, InspectedValue, InspectionCompletion, InspectionUsage, Key, Loaded, LoadedValue,
    Machine, Object, OptimizedOutReason, Place, RecordMemberLayout, Refusal, Register, Rules,
    ScalarValue, Step, Stop, Storage, TextCompletion, TextSpan, TextSummary, TypeInfo, TypeKind,
    TypeReference, ValueAccessUnavailableReason, ValueChildren, VariableState,
    VariableUnavailableReason, VariableValue, VariableValueSource, VirtualAddress, World,
    type_error,
};

impl Machine for World {
    type Object = usize;
    type Step = Step;
    type Place = Place;

    fn charge(&mut self) -> Result<(), Stop> {
        match &mut self.work {
            Some(0) => Err(Stop::missing(VariableState::Unavailable(
                VariableUnavailableReason::InspectionLimit(microscope_core::InspectionExhaustion {
                    resource: microscope_core::InspectionLimit::ExpressionWork,
                    limit: 0,
                    used: 0,
                    requested: 1,
                }),
            ))),
            Some(work) => {
                *work -= 1;
                Ok(())
            }
            None => Ok(()),
        }
    }

    fn locate(&mut self, object: &usize) -> Result<Place, Stop> {
        let object = &self.objects[*object];
        match &object.storage {
            Storage::Memory(address) => Ok(Place::Memory {
                address: *address,
                ty: object.ty,
            }),
            Storage::Register { name, bytes } => Ok(Place::Register {
                name,
                bytes: bytes.clone(),
                ty: object.ty,
            }),
            Storage::OptimizedOut => Err(Stop::missing(VariableState::Unavailable(
                VariableUnavailableReason::OptimizedOut(OptimizedOutReason::NoLocation),
            ))),
            Storage::Dynamic(index) => Ok(Place::Dynamic(*index)),
        }
    }

    fn check_indices(&self, step: &Step, indices: &[i128]) -> Result<(), Stop> {
        if let Step::Array { dimensions, .. } = step {
            for (index, dimension) in indices.iter().zip(dimensions.iter()) {
                if *index < dimension.lower_bound
                    || *index >= dimension.lower_bound + i128::from(dimension.count)
                {
                    return Err(Stop::Refused(Refusal::new(
                        ErrorKind::Bounds,
                        format!("the index {index} is outside 0..{}", dimension.count),
                    )));
                }
            }
        }

        Ok(())
    }

    fn step(&mut self, from: &Place, step: &Step, indices: &[i128]) -> Result<Place, Stop> {
        if let (Place::Dynamic(index), Step::Attribute(name)) = (from, step) {
            return self.attribute(*index, name);
        }

        let offset_place = |place: &Place, offset: u64, ty| match place {
            Place::Memory { address, .. } => Place::Memory {
                address: address.wrapping_add(offset),
                ty,
            },
            Place::Register { name, bytes, .. } => Place::Register {
                name,
                bytes: bytes[usize::try_from(offset).expect("small")..].to_vec(),
                ty,
            },
            Place::Dynamic(_) => panic!("a value of a dynamic type is stepped by attribute"),
        };

        match step {
            Step::Entry { .. } | Step::Item => Err(Stop::Refused(Refusal::new(
                ErrorKind::Type,
                "a map's entries are found by key",
            ))),
            Step::Attribute(_) => panic!("only a value of a dynamic type has attributes"),
            Step::Global(object) => self.locate(object),
            Step::Presented(target) => {
                let bytes = self.bytes(from)?;
                let address = u64::from_le_bytes(bytes[8..16].try_into().expect("a word"));
                Ok(Place::Memory {
                    address,
                    ty: *target,
                })
            }
            Step::Deref(target) => {
                let bytes = self.bytes(from)?;
                let address = match self.decode(from.ty(), &bytes) {
                    VariableValue::Address(address) => address.address.get(),
                    _ => panic!("the world dereferences pointers only"),
                };

                if address == 0 {
                    return Err(Stop::missing(VariableState::Unavailable(
                        VariableUnavailableReason::ValueAccess(
                            ValueAccessUnavailableReason::NullPointer,
                        ),
                    )));
                }

                Ok(Place::Memory {
                    address,
                    ty: *target,
                })
            }
            Step::Member { offset, ty } => Ok(offset_place(from, *offset, *ty)),
            Step::VariantMember {
                tag,
                name,
                offset,
                ty,
            } => {
                if self.bytes(from)?.first() != Some(tag) {
                    return Err(Stop::missing(VariableState::Unavailable(
                        VariableUnavailableReason::ValueAccess(
                            ValueAccessUnavailableReason::InactiveVariant(Some(Arc::clone(name))),
                        ),
                    )));
                }

                Ok(offset_place(from, *offset, *ty))
            }

            Step::Array {
                dimensions,
                element_size,
                ty,
            } => {
                let mut linear = 0_u64;
                for (index, dimension) in indices.iter().zip(dimensions.iter()) {
                    linear = linear * dimension.count
                        + u64::try_from(index - dimension.lower_bound).expect("checked");
                }

                Ok(offset_place(from, linear * element_size, *ty))
            }
            Step::Slice { element_size, ty } => {
                let descriptor = self.bytes(from)?;
                let data = u64::from_le_bytes(descriptor[..8].try_into().expect("eight bytes"));
                let length = u64::from_le_bytes(descriptor[8..16].try_into().expect("eight bytes"));
                let index = indices[0];
                if index < 0 || index >= i128::from(length) {
                    return Err(Stop::missing(VariableState::Unavailable(
                        VariableUnavailableReason::IndexOutOfBounds {
                            index,
                            lower_bound: 0,
                            count: length,
                        },
                    )));
                }

                Ok(Place::Memory {
                    address: data.wrapping_add(
                        u64::try_from(index)
                            .expect("checked")
                            .wrapping_mul(*element_size),
                    ),
                    ty: *ty,
                })
            }
        }
    }

    fn place_at(&mut self, address: u64, ty: TypeReference) -> Result<Place, Stop> {
        Ok(Place::Memory { address, ty })
    }

    fn address(&self, at: &Place) -> Result<u64, Stop> {
        match at {
            Place::Memory { address, .. } => Ok(*address),
            Place::Register { name, .. } => Err(Stop::Refused(Refusal::new(
                ErrorKind::NotAnLvalue,
                format!("the value is in register {name}, which has no address"),
            ))),
            Place::Dynamic(index) => Ok(dynamic_address(*index)),
        }
    }

    fn load(&mut self, at: &Place) -> Result<VariableValue, Stop> {
        let bytes = self.bytes(at)?;
        Ok(self.decode(at.ty(), &bytes))
    }

    fn read(&mut self, address: u64, size: usize) -> Result<Vec<u8>, Stop> {
        self.read_memory(address, size)
    }

    fn text(&mut self, at: &Place) -> Result<Option<TextSummary>, Stop> {
        match self.representation(at.ty()).kind.clone() {
            TypeKind::Pointer {
                target: Some(target),
                ..
            } if self.is_char(target) => {
                let VariableValue::Address(address) = self.load(at)? else {
                    unreachable!("pointers decode to addresses")
                };

                Ok(Some(
                    self.c_string(address.address.get(), TextSummary::MAX_BYTES),
                ))
            }
            TypeKind::Array { element, .. } if self.is_char(element) => {
                let bytes = self.bytes(at)?;
                let end = bytes
                    .iter()
                    .position(|&byte| byte == 0)
                    .unwrap_or(bytes.len());
                Ok(Some(TextSummary {
                    extent: None,
                    bytes: bytes[..end].to_vec().into(),
                    completion: TextCompletion::Complete,
                }))
            }
            _ => Ok(None),
        }
    }

    fn length(&mut self, at: &Place) -> Result<u64, Stop> {
        let descriptor = self.bytes(at)?;
        Ok(u64::from_le_bytes(
            descriptor[8..16].try_into().expect("eight bytes"),
        ))
    }

    fn capacity(&mut self, at: &Place) -> Result<u64, Stop> {
        let descriptor = self.bytes(at)?;
        Ok(u64::from_le_bytes(
            descriptor[16..24].try_into().expect("eight bytes"),
        ))
    }

    fn text_span(&mut self, at: &Place) -> Result<Option<TextSpan>, Stop> {
        let TypeKind::Pointer {
            target: Some(target),
            ..
        } = self.representation(at.ty()).kind.clone()
        else {
            return Ok(None);
        };

        if !self.is_char(target) {
            return Ok(None);
        }

        let VariableValue::Address(address) = self.load(at)? else {
            unreachable!("pointers decode to addresses")
        };

        let address = address.address.get();
        let text = self.c_string(address, TextSummary::MAX_BYTES);
        Ok(Some(TextSpan {
            address,
            length: text.bytes.len() as u64,
        }))
    }

    fn entry(&mut self, from: &Place, step: &Step, key: &Key) -> Result<Option<Place>, Stop> {
        if let Place::Dynamic(index) = from {
            return self.item(*index, key).map(Some);
        }

        let Step::Entry {
            key: key_type,
            value,
        } = step
        else {
            panic!("the world finds entries through entry steps");
        };

        let bytes = self.bytes(from)?;
        let word = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().expect("a word"));
        let (keys, values, count) = (word(0), word(8), word(16));
        let (key_size, value_size) = (self.size(*key_type) as u64, self.size(*value) as u64);
        for index in 0..count {
            let place = Place::Memory {
                address: keys + index * key_size,
                ty: *key_type,
            };

            let matched = match key {
                Key::Tuple(items) => super::super::target::tuple_matches(
                    items,
                    &place,
                    self,
                    &mut Self::presented_key,
                )?,
                key => key.matches(&self.presented_key(&place)?)?,
            };

            if matched {
                return Ok(Some(Place::Memory {
                    address: values + index * value_size,
                    ty: *value,
                }));
            }
        }

        Ok(None)
    }

    fn tuple_elements(&mut self, at: &Place) -> Result<Option<Vec<Place>>, Stop> {
        let Place::Memory { address, ty } = at else {
            return Ok(None);
        };

        let info = self.representation(*ty);
        let TypeKind::Record { members, .. } = &info.kind else {
            return Ok(None);
        };

        if !info.name.starts_with('(') {
            return Ok(None);
        }

        Ok(Some(
            members
                .iter()
                .map(|member| {
                    let RecordMemberLayout::ByteOffset(offset) = member.layout else {
                        panic!("the world's members are at byte offsets");
                    };

                    Place::Memory {
                        address: address + offset,
                        ty: member.type_ref,
                    }
                })
                .collect(),
        ))
    }

    fn function_generics(&mut self, address: u64) -> Result<Vec<(Arc<str>, TypeReference)>, Stop> {
        self.functions.get(&address).cloned().ok_or_else(|| {
            Stop::Refused(Refusal::new(
                ErrorKind::Unsupported,
                format!("no function the debug information describes has its code at {address:#x}"),
            ))
        })
    }

    fn task(&mut self) -> Result<u64, Stop> {
        self.task.ok_or_else(|| {
            Stop::Refused(Refusal::new(
                ErrorKind::Unsupported,
                "the program has no tasks",
            ))
        })
    }

    fn register(&mut self, register: &Register) -> Result<u128, Stop> {
        let (name, value) = self
            .registers
            .iter()
            .nth(usize::from(register.number))
            .expect("a register the scope named");
        value.ok_or_else(|| {
            Stop::missing(VariableState::Unavailable(
                VariableUnavailableReason::RegisterNotSaved((*name).into()),
            ))
        })
    }

    fn present(&mut self, at: &Place) -> Result<InspectedValue, Stop> {
        let source = match at {
            Place::Memory { address, .. } => {
                VariableValueSource::Memory(VirtualAddress::new(*address))
            }
            Place::Register { .. } => VariableValueSource::Computed,
            Place::Dynamic(index) => return Ok(self.present_dynamic(*index)),
        };

        let bytes = match &self.representation(at.ty()).kind {
            TypeKind::Record { .. } => Vec::new(),
            _ => self.bytes(at)?,
        };

        let state = self.available(at.ty(), source, bytes);
        Ok(self.inspected(at.ty(), state))
    }

    fn present_stored(&mut self, at: &Place) -> Result<InspectedValue, Stop> {
        self.present(at)
    }

    fn present_bytes(&mut self, ty: TypeReference, bytes: &[u8]) -> Result<InspectedValue, Stop> {
        let state = self.available(ty, VariableValueSource::Computed, bytes.to_vec());
        Ok(self.inspected(ty, state))
    }

    fn present_pointer(
        &mut self,
        address: u64,
        _pointee: Option<TypeReference>,
        type_info: TypeInfo,
    ) -> Result<InspectedValue, Stop> {
        Ok(self.finish(
            Some(type_info),
            VariableState::Available {
                source: VariableValueSource::Computed,
                raw: Some(address.to_le_bytes().to_vec().into()),
                value: VariableValue::Address(AddressValue {
                    function: None,
                    address: VirtualAddress::new(address),
                }),
                dereference: DereferenceState::NotApplicable,
                children: ValueChildren::NotApplicable,
                text: None,
                presentation: None,
            },
        ))
    }

    fn finish(&self, type_info: Option<TypeInfo>, state: VariableState) -> InspectedValue {
        InspectedValue {
            type_info,
            state,
            completion: InspectionCompletion::Complete,
            usage: InspectionUsage::default(),
        }
    }

    fn dynamic_at(&mut self, ty: &str, address: u64) -> Result<Place, Stop> {
        assert_eq!(
            ty, "py",
            "the binder casts only to the world's dynamic type"
        );
        (0..self.dynamic.len())
            .find(|index| dynamic_address(*index) == address)
            .map(Place::Dynamic)
            .ok_or_else(|| {
                Stop::missing(VariableState::Unavailable(
                    VariableUnavailableReason::Interpreted(
                        format!("no object is at {address:#x}").into(),
                    ),
                ))
            })
    }

    fn load_dynamic(&mut self, at: &Place) -> Result<Loaded, Stop> {
        let Place::Dynamic(index) = at else {
            panic!("only a value of a dynamic type is loaded as one");
        };

        let complete = |bytes: &[u8]| TextSummary {
            extent: None,
            bytes: bytes.into(),
            completion: TextCompletion::Complete,
        };
        let value = &self.dynamic[*index];
        let loaded = match value {
            Dynamic::Nothing => LoadedValue::Nothing,
            Dynamic::Bool(value) => LoadedValue::Bool(*value),
            Dynamic::Int(value) => LoadedValue::Int(Exact::from(*value)),
            Dynamic::BigInt(_) => {
                return Err(Stop::Refused(Refusal::new(
                    ErrorKind::Arithmetic,
                    "the int is beyond the 128 bits microscope computes with",
                )));
            }
            Dynamic::Float(value) => LoadedValue::Float(Float::from_f64(*value)),
            Dynamic::Str(text) => LoadedValue::Text(complete(text.as_bytes())),
            Dynamic::Bytes(bytes) => LoadedValue::Bytes(complete(bytes)),
            Dynamic::List(items) | Dynamic::Tuple(items) => LoadedValue::Collection {
                length: items.len() as u64,
            },
            Dynamic::Dict(entries) => LoadedValue::Collection {
                length: entries.len() as u64,
            },
            Dynamic::Instance { .. } => LoadedValue::Object,
        };

        Ok(Loaded {
            type_name: value.type_name().into(),
            language: Some(Rules::Python),
            value: loaded,
        })
    }

    fn presented_length(&mut self, at: &Place) -> Result<Option<u64>, Stop> {
        let Place::Dynamic(index) = at else {
            return Ok(None);
        };

        let value = &self.dynamic[*index];
        let length = match value {
            Dynamic::Str(text) => text.chars().count(),
            Dynamic::Bytes(bytes) => bytes.len(),
            Dynamic::List(items) | Dynamic::Tuple(items) => items.len(),
            Dynamic::Dict(entries) => entries.len(),
            _ => {
                return Err(Stop::Refused(type_error(format!(
                    "a `{}` has no length microscope reads",
                    value.type_name()
                ))));
            }
        };

        Ok(Some(length as u64))
    }
}

const fn dynamic_address(index: usize) -> u64 {
    0x7f00_0000 + index as u64 * 0x40
}

impl World {
    pub fn dynamic(&mut self, value: Dynamic) -> usize {
        self.dynamic.push(value);
        self.dynamic.len() - 1
    }

    #[must_use]
    pub fn dynamic_index(&self, name: &str) -> Option<usize> {
        self.objects
            .iter()
            .find(|object| object.name == name)
            .and_then(|object| match object.storage {
                Storage::Dynamic(index) => Some(index),
                _ => None,
            })
    }

    #[must_use]
    pub fn lineage(&self, index: usize) -> Vec<String> {
        let value = &self.dynamic[index];
        let bases = match value {
            Dynamic::Instance { bases, .. } => {
                bases.iter().map(|base| (*base).to_owned()).collect()
            }
            _ => Vec::new(),
        };
        let own = match value {
            Dynamic::Instance { type_name, .. } => (*type_name).to_owned(),
            value => format!("builtins.{}", value.type_name()),
        };

        std::iter::once(own)
            .chain(bases)
            .chain(std::iter::once("builtins.object".to_owned()))
            .collect()
    }

    pub fn dynamic_variable(&mut self, name: &str, index: usize) {
        self.objects.push(Object {
            name: name.to_owned(),
            ty: super::super::types::UNIDENTIFIED,
            storage: Storage::Dynamic(index),
        });
    }

    pub fn replace_dynamic(&mut self, name: &str, value: Dynamic) {
        let object = self
            .objects
            .iter()
            .find(|object| object.name == name)
            .expect("a variable of a dynamic type");
        let Storage::Dynamic(index) = object.storage else {
            panic!("`{name}` has a static type");
        };

        self.dynamic[index] = value;
    }

    fn attribute(&self, index: usize, name: &str) -> Result<Place, Stop> {
        let value = &self.dynamic[index];
        let Dynamic::Instance { attributes, .. } = value else {
            return Err(Stop::Refused(Refusal::new(
                ErrorKind::Unsupported,
                format!(
                    "microscope reads no attributes of a `{}`",
                    value.type_name()
                ),
            )));
        };

        attributes
            .iter()
            .find(|(attribute, _)| *attribute == name)
            .map(|(_, index)| Place::Dynamic(*index))
            .ok_or_else(|| {
                Stop::Refused(Refusal::new(
                    ErrorKind::MissingKey,
                    format!("the `{}` has no attribute `{name}`", value.type_name()),
                ))
            })
    }

    fn presented_key(&mut self, place: &Place) -> Result<InspectedValue, Stop> {
        let mut candidate = self.present(place)?;
        let read = self.text(place)?;
        if let VariableState::Available { text, .. } = &mut candidate.state {
            *text = read.map(Arc::new);
        }

        Ok(candidate)
    }

    fn dynamic_at_address(&self, address: u64) -> usize {
        (0..self.dynamic.len())
            .find(|index| dynamic_address(*index) == address)
            .expect("an object of the world's")
    }

    fn as_key(&self, index: usize) -> Result<Key, Stop> {
        Ok(match &self.dynamic[index] {
            Dynamic::Nothing => Key::Nothing,
            Dynamic::Bool(value) => Key::Bool(*value),
            Dynamic::Int(value) => Key::Integer(Exact::from(*value)),
            Dynamic::Float(value) => Key::Float(Float::from_f64(*value)),
            Dynamic::Str(text) => Key::Text(text.as_bytes().to_vec()),
            Dynamic::Tuple(items) => Key::Tuple(
                items
                    .iter()
                    .map(|item| Key::Object(dynamic_address(*item)))
                    .collect(),
            ),
            other => {
                return Err(Stop::Refused(Refusal::new(
                    ErrorKind::Unsupported,
                    format!("a `{}` is no key the world compares", other.type_name()),
                )));
            }
        })
    }

    fn item(&self, index: usize, key: &Key) -> Result<Place, Stop> {
        let value = &self.dynamic[index];
        let held = match key {
            Key::Object(address) => Some(self.dynamic_at_address(*address)),
            _ => None,
        };

        let key = &match key {
            Key::Object(address) => self.as_key(self.dynamic_at_address(*address))?,
            key => key.clone(),
        };

        match value {
            Dynamic::List(items) | Dynamic::Tuple(items) => {
                let position = match key {
                    Key::Integer(position) => position.to_i128(),
                    Key::Bool(value) => Some(i128::from(*value)),
                    _ => {
                        return Err(Stop::Refused(type_error(format!(
                            "a `{}` is indexed by integers",
                            value.type_name()
                        ))));
                    }
                };

                let length = items.len() as i128;
                position
                    .map(|position| {
                        if position < 0 {
                            position + length
                        } else {
                            position
                        }
                    })
                    .filter(|position| (0..length).contains(position))
                    .and_then(|position| usize::try_from(position).ok())
                    .map(|position| Place::Dynamic(items[position]))
                    .ok_or_else(|| {
                        Stop::Refused(Refusal::new(
                            ErrorKind::Bounds,
                            format!(
                                "the `{}` has {length} items, and {key} indexes none",
                                value.type_name()
                            ),
                        ))
                    })
            }
            Dynamic::Dict(entries) => entries
                .iter()
                .find(|(entry, _)| self.equals(*entry, key, held))
                .map(|(_, value)| Place::Dynamic(*value))
                .ok_or_else(|| {
                    Stop::Refused(Refusal::new(
                        ErrorKind::MissingKey,
                        format!("the `dict` holds no key {key}"),
                    ))
                }),
            Dynamic::Str(_) => Err(Stop::Refused(Refusal::new(
                ErrorKind::Unsupported,
                "an item of a `str` is a new `str`, which microscope does not make",
            ))),
            _ => Err(Stop::Refused(type_error(format!(
                "a `{}` has no items",
                value.type_name()
            )))),
        }
    }

    fn equals(&self, entry: usize, key: &Key, held: Option<usize>) -> bool {
        if held == Some(entry) {
            return true;
        }

        let number = match &self.dynamic[entry] {
            Dynamic::Tuple(items) => {
                return matches!(key, Key::Tuple(wanted)
                if wanted.len() == items.len()
                    && items.iter().zip(wanted).all(|(item, wanted)| {
                        match wanted {
                            Key::Object(address) => {
                                let object = self.dynamic_at_address(*address);
                                self.as_key(object)
                                    .is_ok_and(|key| self.equals(*item, &key, Some(object)))
                            }
                            wanted => self.equals(*item, wanted, None),
                        }
                    }));
            }
            Dynamic::Bool(value) => Some(f64::from(u8::from(*value))),
            #[expect(clippy::cast_precision_loss, reason = "the world's ints are small")]
            Dynamic::Int(value) => Some(*value as f64),
            Dynamic::Float(value) => Some(*value),
            Dynamic::Str(text) => {
                return matches!(key, Key::Text(bytes) if bytes == text.as_bytes());
            }
            Dynamic::Nothing => return *key == Key::Nothing,
            _ => return false,
        };

        #[expect(
            clippy::float_cmp,
            clippy::cast_precision_loss,
            reason = "Python compares numbers exactly, and the world's ints are small"
        )]
        match (number, key) {
            (Some(number), Key::Integer(value)) => {
                value.to_i128().is_some_and(|value| number == value as f64)
            }
            (Some(number), Key::Bool(value)) => number == f64::from(u8::from(*value)),
            (Some(number), Key::Float(value)) => {
                Float::from_f64(number).compare(*value) == Some(std::cmp::Ordering::Equal)
            }
            _ => false,
        }
    }

    fn present_dynamic(&self, index: usize) -> InspectedValue {
        let value = &self.dynamic[index];
        let scalar = match value {
            Dynamic::Bool(value) => Some(ScalarValue::Boolean(*value)),
            Dynamic::Int(value) => Some(ScalarValue::Signed(*value)),
            Dynamic::Float(value) => {
                Some(ScalarValue::Floating(FloatValue::Binary64(value.to_bits())))
            }
            _ => None,
        };

        let presentation = microscope_core::Presentation {
            view: Arc::new(microscope_core::ViewName {
                source: "world".into(),
                line: 0,
                header: "dynamic values".into(),
                extend: false,
            }),
            shape: microscope_core::PresentedShape::Value,
            count: None,
            summary: self.repr(index).into(),
            detail: None,
            children: ValueChildren::NotApplicable,
            problem: None,
            number: None,
            presented: None,
            visualizers: Arc::from([]),
        };

        let address = VirtualAddress::new(dynamic_address(index));
        self.finish(
            Some(TypeInfo {
                reference: super::super::types::UNIDENTIFIED,
                name: value.type_name().into(),
                byte_size: None,
                kind: TypeKind::Opaque {
                    description: "a dynamic value".into(),
                },
                identity: None,
            }),
            VariableState::Available {
                source: VariableValueSource::Memory(address),
                raw: None,
                value: scalar.map_or(
                    VariableValue::Address(AddressValue {
                        function: None,
                        address,
                    }),
                    VariableValue::Scalar,
                ),
                dereference: DereferenceState::NotApplicable,
                children: ValueChildren::NotApplicable,
                text: None,
                presentation: Some(Arc::new(presentation)),
            },
        )
    }

    fn repr(&self, index: usize) -> String {
        let items = |items: &[usize]| {
            items
                .iter()
                .map(|item| self.repr(*item))
                .collect::<Vec<_>>()
                .join(", ")
        };

        match &self.dynamic[index] {
            Dynamic::Nothing => "None".to_owned(),
            Dynamic::Bool(true) => "True".to_owned(),
            Dynamic::Bool(false) => "False".to_owned(),
            Dynamic::Int(value) => value.to_string(),
            Dynamic::BigInt(digits) => (*digits).to_owned(),
            Dynamic::Float(value) => format!("{value:?}"),
            Dynamic::Str(text) => format!("'{text}'"),
            Dynamic::Bytes(bytes) => format!("b{:?}", String::from_utf8_lossy(bytes)),
            Dynamic::List(values) => format!("[{}]", items(values)),
            Dynamic::Tuple(values) if values.len() == 1 => format!("({},)", items(values)),
            Dynamic::Tuple(values) => format!("({})", items(values)),
            Dynamic::Dict(entries) => format!(
                "{{{}}}",
                entries
                    .iter()
                    .map(|(key, value)| format!("{}: {}", self.repr(*key), self.repr(*value)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Dynamic::Instance { type_name, .. } => format!("<{type_name} object>"),
        }
    }
}

#[must_use]
pub fn world(name: &str) -> World {
    match name {
        "scalars" => scalars(),
        "memory" => memory(),
        "syscall" => syscall(),
        "python" => python(),
        other => panic!("no world named {other}"),
    }
}

#[must_use]
pub fn python() -> World {
    let mut world = World::new();
    let variable = |world: &mut World, name: &str, value: Dynamic| {
        let index = world.dynamic(value);
        world.dynamic_variable(name, index);
        index
    };

    let none = variable(&mut world, "None", Dynamic::Nothing);
    world.dynamic_variable("nothing", none);
    variable(&mut world, "True", Dynamic::Bool(true));
    variable(&mut world, "False", Dynamic::Bool(false));
    variable(&mut world, "count", Dynamic::Int(7));
    variable(&mut world, "ratio", Dynamic::Float(0.5));
    variable(&mut world, "name", Dynamic::Str("ann"));
    variable(&mut world, "data", Dynamic::Bytes(b"ab"));
    variable(
        &mut world,
        "big",
        Dynamic::BigInt("1361129467683753853853498429727072845824"),
    );
    let ten = world.dynamic(Dynamic::Int(10));
    let twenty = world.dynamic(Dynamic::Int(20));
    let thirty = world.dynamic(Dynamic::Int(30));
    variable(
        &mut world,
        "numbers",
        Dynamic::List(vec![ten, twenty, thirty]),
    );
    variable(&mut world, "empty", Dynamic::List(Vec::new()));
    let one = world.dynamic(Dynamic::Int(1));
    let two = world.dynamic(Dynamic::Str("two"));
    variable(&mut world, "pair", Dynamic::Tuple(vec![one, two]));
    let ann = world.dynamic(Dynamic::Str("ann"));
    let bob = world.dynamic(Dynamic::Str("bob"));
    let thirty_one = world.dynamic(Dynamic::Int(30));
    let forty_one = world.dynamic(Dynamic::Int(41));
    variable(
        &mut world,
        "ages",
        Dynamic::Dict(vec![(ann, thirty_one), (bob, forty_one)]),
    );
    let squares: Vec<(usize, usize)> = [(1, 1), (2, 4), (3, 9)]
        .into_iter()
        .map(|(key, value)| {
            (
                world.dynamic(Dynamic::Int(key)),
                world.dynamic(Dynamic::Int(value)),
            )
        })
        .collect();
    variable(&mut world, "squares", Dynamic::Dict(squares));
    let one_text = world.dynamic(Dynamic::Str("one"));
    let none_text = world.dynamic(Dynamic::Str("none"));
    variable(
        &mut world,
        "labels",
        Dynamic::Dict(vec![(one, one_text), (none, none_text)]),
    );

    let tuple = |world: &mut World, items: &[Dynamic]| {
        let items = items
            .iter()
            .map(|item| world.dynamic(item.clone()))
            .collect();
        world.dynamic(Dynamic::Tuple(items))
    };
    let one_two = tuple(&mut world, &[Dynamic::Int(1), Dynamic::Int(2)]);
    let two_three = tuple(&mut world, &[Dynamic::Int(2), Dynamic::Int(3)]);
    let one = world.dynamic(Dynamic::Int(1));
    let nested = world.dynamic(Dynamic::Tuple(vec![one, two_three]));
    let ann_three = tuple(&mut world, &[Dynamic::Str("ann"), Dynamic::Int(3)]);
    let empty_tuple = tuple(&mut world, &[]);
    let single = tuple(&mut world, &[Dynamic::Int(1)]);
    let entries = [one_two, nested, ann_three, empty_tuple, single]
        .into_iter()
        .zip(["a", "b", "c", "d", "e"])
        .map(|(key, value)| (key, world.dynamic(Dynamic::Str(value))))
        .collect();
    variable(&mut world, "grid", Dynamic::Dict(entries));
    let cell = tuple(&mut world, &[Dynamic::Int(1), Dynamic::Int(2)]);
    world.dynamic_variable("cell", cell);

    let x = world.dynamic(Dynamic::Int(3));
    let y = world.dynamic(Dynamic::Int(4));
    variable(
        &mut world,
        "point",
        Dynamic::Instance {
            type_name: "Point",
            bases: Vec::new(),
            attributes: vec![("x", x), ("y", y)],
        },
    );
    world
}

#[must_use]
pub fn syscall() -> World {
    World {
        call: Some(super::super::target::CallValues {
            args: [(-100_i64).cast_unsigned(), 0x7ffd_0000, 0, 0, 0, 0],
            returned: Some(-2),
            path: Some(b"/etc/hosts".to_vec()),
        }),
        ..World::new()
    }
}

#[must_use]
pub fn scalars() -> World {
    use BaseTypeEncoding as E;
    let mut world = World::new();
    let uchar = world.base("unsigned char", E::UnsignedCharacter, 1);
    let schar = world.base("signed char", E::SignedCharacter, 1);
    world.base("short int", E::Signed, 2);
    let int = world.base("int", E::Signed, 4);
    let uint = world.base("unsigned int", E::Unsigned, 4);
    let long = world.base("long int", E::Signed, 8);
    world.base("long unsigned int", E::Unsigned, 8);
    let ushort = world.base("short unsigned int", E::Unsigned, 2);
    let ulonglong = world.base("long long unsigned int", E::Unsigned, 8);
    let float = world.base("float", E::Floating, 4);
    let double = world.base("double", E::Floating, 8);
    let long_double = world.base("long double", E::Floating, 16);
    let boolean = world.base("_Bool", E::Boolean, 1);
    world.variable("uc", uchar, &[250]);
    world.variable("sc", schar, &(-7_i8).to_le_bytes());
    world.variable("u32v", uint, &4_000_000_000_u32.to_le_bytes());
    world.variable("i32v", int, &(-123_456_i32).to_le_bytes());
    world.variable("i64v", long, &(-100_i64).to_le_bytes());
    world.variable("u16v", ushort, &u16::MAX.to_le_bytes());
    world.variable("u64v", ulonglong, &u64::MAX.to_le_bytes());
    world.variable("f", float, &1.5_f32.to_le_bytes());
    world.variable("d", double, &10.0_f64.to_le_bytes());

    let mut extended = 0xa000_0000_0000_0000_u64.to_le_bytes().to_vec();
    extended.extend_from_slice(&0x3fff_u16.to_le_bytes());
    extended.resize(16, 0);
    world.variable("ld", long_double, &extended);
    world.variable("flag", boolean, &[1]);
    world
}

pub fn memory() -> World {
    use BaseTypeEncoding as E;
    let mut world = World::new();
    let int = world.base("int", E::Signed, 4);
    let long = world.base("long int", E::Signed, 8);
    let char = world.base("char", E::SignedCharacter, 1);
    let uint = world.base("unsigned int", E::Unsigned, 4);
    let record = world.record("S", 16, &[("a", int, 0), ("b", long, 8)]);
    let record_pointer = world.pointer(Some(record));
    let int_array = world.array(int, &[4]);
    let int_pointer = world.pointer(Some(int));
    let matrix = world.array(int, &[2, 3]);
    let char_pointer = world.pointer(Some(char));
    let char_array = world.array(char, &[8]);
    let color = world.enumeration("Color", uint, &[("RED", 0), ("GREEN", 1), ("BLUE", 2)]);
    let sign = world.enumeration("Sign", int, &[("NEGATIVE", -1), ("POSITIVE", 1)]);
    let uchar = world.base("unsigned char", E::UnsignedCharacter, 1);
    world.enumeration("Small", uchar, &[("ONE", 1), ("TWO", 2), ("HIGH", 0x80)]);
    let void_pointer = world.pointer(None);
    let slice = world.slice(int);
    let empty = world.record("Empty", 0, &[]);
    let empty_pointer = world.pointer(Some(empty));

    let mut s = 5_i32.to_le_bytes().to_vec();
    s.extend_from_slice(&[0; 4]);
    s.extend_from_slice(&7_i64.to_le_bytes());
    let s_address = world.variable("s", record, &s);
    world.variable("ptr", record_pointer, &s_address.to_le_bytes());
    world.variable("null_ptr", record_pointer, &0_u64.to_le_bytes());
    let arr: Vec<u8> = [11_i32, 22, 33, 44]
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    let arr_address = world.variable("arr", int_array, &arr);
    world.variable("ip", int_pointer, &(arr_address + 4).to_le_bytes());
    let m: Vec<u8> = (1..=6_i32).flat_map(i32::to_le_bytes).collect();
    world.variable("m", matrix, &m);
    let hello = world.allocate(b"hello\0");
    world.variable("name", char_pointer, &hello.to_le_bytes());
    world.variable("buf", char_array, b"abc\0\0\0\0\0");
    world.variable("color", color, &2_u32.to_le_bytes());
    let u256 = world.base("u256", E::Unsigned, 32);
    world.variable("wide", u256, &[0; 32]);
    world.variable("sign", sign, &(-1_i32).to_le_bytes());
    world.variable("vp", void_pointer, &s_address.to_le_bytes());
    world.variable("ep", empty_pointer, &s_address.to_le_bytes());
    let items: Vec<u8> = [10_i32, 20, 30]
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    let items_address = world.allocate(&items);
    let mut descriptor = items_address.to_le_bytes().to_vec();
    descriptor.extend_from_slice(&3_u64.to_le_bytes());
    world.variable("items", slice, &descriptor);
    let counter = world.typedef("counter_t", long);
    world.variable("count", counter, &12_i64.to_le_bytes());
    let constant = world.constant(int);
    world.variable("limit", constant, &100_i32.to_le_bytes());
    let int_reference = world.reference(int);
    world.variable("first", int_reference, &arr_address.to_le_bytes());
    world.variable("$future", record, &s);
    world.register_variable("r", int, "rbx", &9_i32.to_le_bytes());
    world.optimized_out("gone", int);
    world.set_register("rip", 0x40_1000);
    world.set_register("rsp", 0x7ffe_0000);
    world.lost_register("rbp");

    let cut = world.allocate(b"hel");
    world.variable("partial", char_pointer, &cut.to_le_bytes());

    world.variable("twice", int, &1_i32.to_le_bytes());
    world.variable("twice", int, &2_i32.to_le_bytes());
    let light = world.enumeration("Light", uint, &[("RED", 10), ("AMBER", 11)]);
    world.variable("light", light, &11_u32.to_le_bytes());

    world.variable("long", int, &3_i32.to_le_bytes());
    let words = world.record("Words", 8, &[("int", int, 0), ("class", int, 4)]);
    let mut words_bytes = 4_i32.to_le_bytes().to_vec();
    words_bytes.extend(6_i32.to_le_bytes());
    world.variable("words", words, &words_bytes);

    let shape = world.record("Shape", 4, &[("id", int, 0)]);
    let named = world.record("Named", 8, &[("tag", long, 0)]);
    let tile = world.record("Tile", 16, &[("row", int, 12)]);
    world.set_bases(tile, &[(named, 0), (shape, 8)]);
    let twice = world.record("Twice", 24, &[]);
    world.set_bases(twice, &[(shape, 0), (tile, 8)]);
    let mut bytes = 2_i64.to_le_bytes().to_vec();
    bytes.extend(7_i32.to_le_bytes());
    bytes.extend(9_i32.to_le_bytes());
    world.variable("tile", tile, &bytes);
    let mut twice_bytes = 1_i32.to_le_bytes().to_vec();
    twice_bytes.resize(8, 0);
    twice_bytes.extend(bytes);
    world.variable("twice_shaped", twice, &twice_bytes);

    let some = world.record("Some", 8, &[("__0", int, 4)]);
    let none = world.record("None", 0, &[]);
    let option = world.variant("Option<i32>", 8, &[("None", none, 0), ("Some", some, 0)]);
    let mut held = vec![1, 0, 0, 0];
    held.extend(5_i32.to_le_bytes());
    world.variable("maybe", option, &held);
    world.variable("nothing", option, &[0; 8]);

    containers(&mut world, int, char_pointer);
    world.task = Some(7);
    world
}

fn containers(world: &mut World, int: TypeReference, char_pointer: TypeReference) {
    let spare = world.slice_with_capacity(int);
    let room: Vec<u8> = [1_i32, 2, 3, 0, 0]
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    let room = world.allocate(&room);
    let mut descriptor = room.to_le_bytes().to_vec();
    descriptor.extend_from_slice(&3_u64.to_le_bytes());
    descriptor.extend_from_slice(&5_u64.to_le_bytes());
    world.variable("spare", spare, &descriptor);
    let squares = world.map_type("Squares", int, int);
    let keys: Vec<u8> = [1_i32, 2, 3]
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    let values: Vec<u8> = [1_i32, 4, 9]
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    let bytes = world.map_bytes(&keys, &values, 3);
    world.variable("squares", squares, &bytes);
    let ages = world.map_type("Ages", char_pointer, int);
    let ann = world.allocate(b"ann\0");
    let bob = world.allocate(b"bob\0");
    let keys: Vec<u8> = [ann, bob]
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    let values: Vec<u8> = [30_i32, 41]
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    let bytes = world.map_bytes(&keys, &values, 2);
    world.variable("ages", ages, &bytes);

    let pair = world.record("(int, int)", 8, &[("__0", int, 0), ("__1", int, 4)]);
    let grid = world.map_type("Grid", pair, int);
    let keys: Vec<u8> = [1_i32, 2, 2, 3]
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    let values: Vec<u8> = [12_i32, 23]
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    let bytes = world.map_bytes(&keys, &values, 2);
    world.variable("grid", grid, &bytes);
    let cell: Vec<u8> = [2_i32, 3]
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    world.variable("cell", pair, &cell);
    let point = world.record("Point", 8, &[("x", int, 0), ("y", int, 4)]);
    let spots = world.map_type("Spots", point, int);
    let values = 7_i32.to_le_bytes();
    let bytes = world.map_bytes(&keys[..8], &values, 1);
    world.variable("spots", spots, &bytes);

    let shared = world.shared_type("Shared", int);
    let value = world.allocate(&22_i32.to_le_bytes());
    let mut bytes = 2_u64.to_le_bytes().to_vec();
    bytes.extend(value.to_le_bytes());
    world.variable("shared", shared, &bytes);
}
