use super::{
    AddressValue, Arc, BaseTypeEncoding, Dynamic, ErrorKind, Exact, Float, FloatValue,
    InspectedValue, InspectionCompletion, InspectionUsage, Key, Loaded, LoadedValue, Machine,
    Object, OptimizedOutReason, Place, Presentation, Register, Rules, ScalarValue, Step, Stop,
    Storage, TextCompletion, TextSpan, TextSummary, TypeInfo, TypeKind, TypeReference,
    ValueAccessUnavailableReason, ValueChildren, VariableState, VariableUnavailableReason,
    VariableValue, VariableValueSource, VirtualAddress, World, available_state, byte_offset,
    le_u64, refuse, text_summary, type_err, unavail,
};

impl Machine for World {
    type Object = usize;
    type Step = Step;
    type Place = Place;

    fn charge(&mut self) -> Result<(), Stop> {
        match &mut self.work {
            Some(0) => Err(unavail(VariableUnavailableReason::InspectionLimit(
                microscope_core::InspectionExhaustion {
                    resource: microscope_core::InspectionLimit::ExpressionWork,
                    limit: 0,
                    used: 0,
                    requested: 1,
                },
            ))),
            Some(work) => {
                *work -= 1;
                Ok(())
            }
            None => Ok(()),
        }
    }

    fn locate(&mut self, object: &usize) -> Result<Place, Stop> {
        let obj = &self.objects[*object];
        match &obj.storage {
            Storage::Memory(address) => Ok(Place::Memory {
                address: *address,
                ty: obj.ty,
            }),
            Storage::Register { name, bytes } => Ok(Place::Register {
                name,
                bytes: bytes.clone(),
                ty: obj.ty,
            }),
            Storage::OptimizedOut => Err(unavail(VariableUnavailableReason::OptimizedOut(
                OptimizedOutReason::NoLocation,
            ))),
            Storage::Dynamic(i) => Ok(Place::Dynamic(*i)),
        }
    }

    fn check_indices(&self, step: &Step, indices: &[i128]) -> Result<(), Stop> {
        if let Step::Array { dimensions, .. } = step {
            for (idx, dim) in indices.iter().zip(dimensions.iter()) {
                if *idx < dim.lower_bound || *idx >= dim.lower_bound + i128::from(dim.count) {
                    return Err(refuse(
                        ErrorKind::Bounds,
                        format!("the index {idx} is outside 0..{}", dim.count),
                    ));
                }
            }
        }
        Ok(())
    }

    fn step(&mut self, from: &Place, step: &Step, indices: &[i128]) -> Result<Place, Stop> {
        if let (Place::Dynamic(i), Step::Attribute(name)) = (from, step) {
            return self.attribute(*i, name);
        }
        let offset_place = |offset: u64, ty| match from {
            Place::Memory { address, .. } => Place::Memory {
                address: address.wrapping_add(offset),
                ty,
            },
            Place::Register { name, bytes, .. } => Place::Register {
                name,
                bytes: bytes[usize::try_from(offset).expect("off")..].to_vec(),
                ty,
            },
            Place::Dynamic(_) => panic!("dynamic values step by attribute"),
        };

        match step {
            Step::Entry { .. } | Step::Item => {
                Err(refuse(ErrorKind::Type, "a map's entries are found by key"))
            }
            Step::Attribute(_) => panic!("only dynamic values have attributes"),
            Step::Global(obj) => self.locate(obj),
            Step::Presented(target) => Ok(Place::Memory {
                address: le_u64(&self.bytes(from)?, 8),
                ty: *target,
            }),
            Step::Deref(target) => {
                let bytes = self.bytes(from)?;
                let VariableValue::Address(addr) = self.decode(from.ty(), &bytes) else {
                    panic!("deref pointers only");
                };
                if addr.address.get() == 0 {
                    return Err(unavail(VariableUnavailableReason::ValueAccess(
                        ValueAccessUnavailableReason::NullPointer,
                    )));
                }
                Ok(Place::Memory {
                    address: addr.address.get(),
                    ty: *target,
                })
            }
            Step::Member { offset, ty } => Ok(offset_place(*offset, *ty)),
            Step::VariantMember {
                tag,
                name,
                offset,
                ty,
            } => {
                if self.bytes(from)?.first() != Some(tag) {
                    return Err(unavail(VariableUnavailableReason::ValueAccess(
                        ValueAccessUnavailableReason::InactiveVariant(Some(Arc::clone(name))),
                    )));
                }
                Ok(offset_place(*offset, *ty))
            }
            Step::Array {
                dimensions,
                element_size,
                ty,
            } => {
                let linear = indices
                    .iter()
                    .zip(dimensions.iter())
                    .fold(0_u64, |acc, (i, d)| {
                        acc * d.count + u64::try_from(i - d.lower_bound).expect("checked")
                    });
                Ok(offset_place(linear * element_size, *ty))
            }
            Step::Slice { element_size, ty } => {
                let desc = self.bytes(from)?;
                let (data, count) = (le_u64(&desc, 0), le_u64(&desc, 8));
                let index = indices[0];
                if index < 0 || index >= i128::from(count) {
                    return Err(unavail(VariableUnavailableReason::IndexOutOfBounds {
                        index,
                        lower_bound: 0,
                        count,
                    }));
                }
                let off = u64::try_from(index)
                    .expect("checked")
                    .wrapping_mul(*element_size);
                Ok(Place::Memory {
                    address: data.wrapping_add(off),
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
            Place::Register { name, .. } => Err(refuse(
                ErrorKind::NotAnLvalue,
                format!("register {name} has no address"),
            )),
            Place::Dynamic(i) => Ok(dynamic_address(*i)),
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
        if let Some((_, summary)) = self.char_ptr_text(at)? {
            return Ok(Some(summary));
        }
        if let TypeKind::Array { element, .. } = self.representation(at.ty()).kind
            && self.is_char(element)
        {
            let bytes = self.bytes(at)?;
            let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
            return Ok(Some(text_summary(&bytes[..end], TextCompletion::Complete)));
        }
        Ok(None)
    }

    fn length(&mut self, at: &Place) -> Result<u64, Stop> {
        Ok(le_u64(&self.bytes(at)?, 8))
    }
    fn capacity(&mut self, at: &Place) -> Result<u64, Stop> {
        Ok(le_u64(&self.bytes(at)?, 16))
    }

    fn text_span(&mut self, at: &Place) -> Result<Option<TextSpan>, Stop> {
        Ok(self.char_ptr_text(at)?.map(|(address, s)| TextSpan {
            address,
            length: s.bytes.len() as u64,
        }))
    }

    fn entry(&mut self, from: &Place, step: &Step, key: &Key) -> Result<Option<Place>, Stop> {
        if let Place::Dynamic(i) = from {
            return self.item(*i, key).map(Some);
        }
        let Step::Entry { key: key_ty, value } = step else {
            panic!("entry steps only")
        };
        let bytes = self.bytes(from)?;
        let (keys, values, count) = (le_u64(&bytes, 0), le_u64(&bytes, 8), le_u64(&bytes, 16));
        let (k_sz, v_sz) = (self.size(*key_ty) as u64, self.size(*value) as u64);
        for i in 0..count {
            let place = Place::Memory {
                address: keys + i * k_sz,
                ty: *key_ty,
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
                    address: values + i * v_sz,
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
                .map(|m| Place::Memory {
                    address: address + byte_offset(&m.layout),
                    ty: m.type_ref,
                })
                .collect(),
        ))
    }

    fn function_generics(&mut self, address: u64) -> Result<Vec<(Arc<str>, TypeReference)>, Stop> {
        self.functions.get(&address).cloned().ok_or_else(|| {
            refuse(
                ErrorKind::Unsupported,
                format!("no function the debug information describes has its code at {address:#x}"),
            )
        })
    }

    fn task(&mut self) -> Result<u64, Stop> {
        self.task
            .ok_or_else(|| refuse(ErrorKind::Unsupported, "the program has no tasks"))
    }

    fn register(&mut self, register: &Register) -> Result<u128, Stop> {
        let (name, val) = self
            .registers
            .iter()
            .nth(usize::from(register.number))
            .expect("register");
        val.ok_or_else(|| unavail(VariableUnavailableReason::RegisterNotSaved((*name).into())))
    }

    fn present(&mut self, at: &Place) -> Result<InspectedValue, Stop> {
        let source = match at {
            Place::Memory { address, .. } => {
                VariableValueSource::Memory(VirtualAddress::new(*address))
            }
            Place::Register { .. } => VariableValueSource::Computed,
            Place::Dynamic(i) => return Ok(self.present_dynamic(*i)),
        };
        let bytes = match &self.representation(at.ty()).kind {
            TypeKind::Record { .. } => Vec::new(),
            _ => self.bytes(at)?,
        };
        Ok(self.inspected(at.ty(), source, bytes))
    }

    fn present_stored(&mut self, at: &Place) -> Result<InspectedValue, Stop> {
        self.present(at)
    }

    fn present_bytes(&mut self, ty: TypeReference, bytes: &[u8]) -> Result<InspectedValue, Stop> {
        Ok(self.inspected(ty, VariableValueSource::Computed, bytes.to_vec()))
    }

    fn present_pointer(
        &mut self,
        address: u64,
        _pointee: Option<TypeReference>,
        type_info: TypeInfo,
    ) -> Result<InspectedValue, Stop> {
        let val = VariableValue::Address(AddressValue {
            function: None,
            address: VirtualAddress::new(address),
        });
        Ok(self.finish(
            Some(type_info),
            available_state(
                VariableValueSource::Computed,
                val,
                Some(address.to_le_bytes().to_vec()),
                None,
            ),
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
        assert_eq!(ty, "py", "dynamic casts target `py` only");
        (0..self.dynamic.len())
            .find(|&i| dynamic_address(i) == address)
            .map(Place::Dynamic)
            .ok_or_else(|| {
                unavail(VariableUnavailableReason::Interpreted(
                    format!("no object at {address:#x}").into(),
                ))
            })
    }

    fn load_dynamic(&mut self, at: &Place) -> Result<Loaded, Stop> {
        let Place::Dynamic(i) = at else {
            panic!("only dynamic places load dynamically")
        };
        let value = &self.dynamic[*i];
        let loaded = match value {
            Dynamic::Nothing => LoadedValue::Nothing,
            Dynamic::Bool(b) => LoadedValue::Bool(*b),
            Dynamic::Int(n) => LoadedValue::Int(Exact::from(*n)),
            Dynamic::BigInt(_) => return Err(refuse(ErrorKind::Arithmetic, "int beyond 128 bits")),
            Dynamic::Float(f) => LoadedValue::Float(Float::from_f64(*f)),
            Dynamic::Str(s) => {
                LoadedValue::Text(text_summary(s.as_bytes(), TextCompletion::Complete))
            }
            Dynamic::Bytes(b) => LoadedValue::Bytes(text_summary(b, TextCompletion::Complete)),
            Dynamic::List(v) | Dynamic::Tuple(v) => LoadedValue::Collection {
                length: v.len() as u64,
            },
            Dynamic::Dict(e) => LoadedValue::Collection {
                length: e.len() as u64,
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
        let Place::Dynamic(i) = at else {
            return Ok(None);
        };
        let value = &self.dynamic[*i];
        let len = match value {
            Dynamic::Str(s) => s.chars().count(),
            Dynamic::Bytes(b) => b.len(),
            Dynamic::List(v) | Dynamic::Tuple(v) => v.len(),
            Dynamic::Dict(e) => e.len(),
            _ => {
                return Err(Stop::Refused(type_err(format!(
                    "`{}` has no length",
                    value.type_name()
                ))));
            }
        };
        Ok(Some(len as u64))
    }
}

const fn dynamic_address(index: usize) -> u64 {
    0x7f00_0000 + index as u64 * 0x40
}

impl World {
    fn char_ptr_text(&mut self, at: &Place) -> Result<Option<(u64, TextSummary)>, Stop> {
        let TypeKind::Pointer {
            target: Some(target),
            ..
        } = self.representation(at.ty()).kind
        else {
            return Ok(None);
        };
        if !self.is_char(target) {
            return Ok(None);
        }
        let VariableValue::Address(addr) = self.load(at)? else {
            unreachable!("pointer address")
        };
        let address = addr.address.get();
        Ok(Some((
            address,
            self.c_string(address, TextSummary::MAX_BYTES),
        )))
    }

    pub fn dynamic(&mut self, value: Dynamic) -> usize {
        self.dynamic.push(value);
        self.dynamic.len() - 1
    }

    #[must_use]
    pub fn dynamic_index(&self, name: &str) -> Option<usize> {
        self.objects
            .iter()
            .find(|o| o.name == name)
            .and_then(|o| match o.storage {
                Storage::Dynamic(i) => Some(i),
                _ => None,
            })
    }

    #[must_use]
    pub fn lineage(&self, index: usize) -> Vec<String> {
        let (own, bases) = match &self.dynamic[index] {
            Dynamic::Instance {
                type_name, bases, ..
            } => ((*type_name).to_owned(), bases.as_slice()),
            val => (format!("builtins.{}", val.type_name()), &[][..]),
        };
        std::iter::once(own)
            .chain(bases.iter().map(|b| (*b).to_owned()))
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
        let i = self.dynamic_index(name).expect("dynamic variable");
        self.dynamic[i] = value;
    }

    fn attribute(&self, index: usize, name: &str) -> Result<Place, Stop> {
        let val = &self.dynamic[index];
        let Dynamic::Instance { attributes, .. } = val else {
            return Err(refuse(
                ErrorKind::Unsupported,
                format!("no attributes on `{}`", val.type_name()),
            ));
        };
        attributes
            .iter()
            .find(|(a, _)| *a == name)
            .map(|(_, i)| Place::Dynamic(*i))
            .ok_or_else(|| {
                refuse(
                    ErrorKind::MissingKey,
                    format!("the `{}` has no attribute `{name}`", val.type_name()),
                )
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
            .find(|&i| dynamic_address(i) == address)
            .expect("world object")
    }

    fn as_key(&self, index: usize) -> Result<Key, Stop> {
        Ok(match &self.dynamic[index] {
            Dynamic::Nothing => Key::Nothing,
            Dynamic::Bool(b) => Key::Bool(*b),
            Dynamic::Int(n) => Key::Integer(Exact::from(*n)),
            Dynamic::Float(f) => Key::Float(Float::from_f64(*f)),
            Dynamic::Str(s) => Key::Text(s.as_bytes().to_vec()),
            Dynamic::Tuple(xs) => Key::Tuple(
                xs.iter()
                    .map(|&i| self.as_key(i))
                    .collect::<Result<Vec<_>, _>>()?,
            ),
            other => {
                return Err(refuse(
                    ErrorKind::Unsupported,
                    format!("unhashable `{}`", other.type_name()),
                ));
            }
        })
    }

    fn resolve_key(&self, key: &Key) -> Result<Key, Stop> {
        match key {
            Key::Object(addr) => self.as_key(self.dynamic_at_address(*addr)),
            Key::Tuple(xs) => xs
                .iter()
                .map(|k| self.resolve_key(k))
                .collect::<Result<Vec<_>, _>>()
                .map(Key::Tuple),
            other => Ok(other.clone()),
        }
    }

    fn item(&self, index: usize, key: &Key) -> Result<Place, Stop> {
        let value = &self.dynamic[index];
        let key = &self.resolve_key(key)?;
        match value {
            Dynamic::List(items) | Dynamic::Tuple(items) => {
                let pos = match key {
                    Key::Integer(n) => n.to_i128(),
                    Key::Bool(b) => Some(i128::from(*b)),
                    _ => {
                        return Err(Stop::Refused(type_err(format!(
                            "`{}` takes integer index",
                            value.type_name()
                        ))));
                    }
                };
                let len = items.len() as i128;
                pos.map(|p| if p < 0 { p + len } else { p })
                    .filter(|p| (0..len).contains(p))
                    .and_then(|p| usize::try_from(p).ok())
                    .map(|p| Place::Dynamic(items[p]))
                    .ok_or_else(|| {
                        refuse(
                            ErrorKind::Bounds,
                            format!("index {key} out of range 0..{len}"),
                        )
                    })
            }
            Dynamic::Dict(entries) => entries
                .iter()
                .find(|(k, _)| self.equals(*k, key))
                .map(|(_, v)| Place::Dynamic(*v))
                .ok_or_else(|| refuse(ErrorKind::MissingKey, format!("missing key {key}"))),
            Dynamic::Str(_) => Err(refuse(ErrorKind::Unsupported, "str indexing unsupported")),
            _ => Err(Stop::Refused(type_err(format!(
                "`{}` has no items",
                value.type_name()
            )))),
        }
    }

    fn equals(&self, entry: usize, key: &Key) -> bool {
        match (&self.dynamic[entry], key) {
            (Dynamic::Tuple(xs), Key::Tuple(ys)) => {
                xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| self.equals(*x, y))
            }
            (Dynamic::Str(s), Key::Text(b)) => b == s.as_bytes(),
            (Dynamic::Nothing, Key::Nothing) => true,
            (val, key) => {
                #[expect(clippy::cast_precision_loss, reason = "small ints")]
                let lhs = match val {
                    Dynamic::Bool(b) => f64::from(u8::from(*b)),
                    Dynamic::Int(n) => *n as f64,
                    Dynamic::Float(f) => *f,
                    _ => return false,
                };
                #[expect(clippy::float_cmp, clippy::cast_precision_loss, reason = "small ints")]
                match key {
                    Key::Integer(v) => v.to_i128().is_some_and(|n| lhs == n as f64),
                    Key::Bool(b) => lhs == f64::from(u8::from(*b)),
                    Key::Float(f) => {
                        Float::from_f64(lhs).compare(*f) == Some(std::cmp::Ordering::Equal)
                    }
                    _ => false,
                }
            }
        }
    }

    fn present_dynamic(&self, index: usize) -> InspectedValue {
        let value = &self.dynamic[index];
        let address = VirtualAddress::new(dynamic_address(index));
        let val = match value {
            Dynamic::Bool(b) => VariableValue::Scalar(ScalarValue::Boolean(*b)),
            Dynamic::Int(n) => VariableValue::Scalar(ScalarValue::Signed(*n)),
            Dynamic::Float(f) => {
                VariableValue::Scalar(ScalarValue::Floating(FloatValue::Binary64(f.to_bits())))
            }
            _ => VariableValue::Address(AddressValue {
                function: None,
                address,
            }),
        };
        let pres = Arc::new(Presentation {
            view: Arc::new(microscope_core::ViewName {
                source: "world".into(),
                line: 0,
                header: "dynamic".into(),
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
        });
        let info = TypeInfo {
            reference: super::super::types::UNIDENTIFIED,
            name: value.type_name().into(),
            byte_size: None,
            kind: TypeKind::Opaque {
                description: "dynamic".into(),
            },
            identity: None,
        };
        self.finish(
            Some(info),
            available_state(VariableValueSource::Memory(address), val, None, Some(pres)),
        )
    }

    fn repr(&self, index: usize) -> String {
        let join = |xs: &[usize]| {
            xs.iter()
                .map(|&i| self.repr(i))
                .collect::<Vec<_>>()
                .join(", ")
        };
        match &self.dynamic[index] {
            Dynamic::Nothing => "None".to_owned(),
            Dynamic::Bool(true) => "True".to_owned(),
            Dynamic::Bool(false) => "False".to_owned(),
            Dynamic::Int(n) => n.to_string(),
            Dynamic::BigInt(d) => (*d).to_owned(),
            Dynamic::Float(f) => format!("{f:?}"),
            Dynamic::Str(s) => format!("'{s}'"),
            Dynamic::Bytes(b) => format!("b{:?}", String::from_utf8_lossy(b)),
            Dynamic::List(v) => format!("[{}]", join(v)),
            Dynamic::Tuple(v) if v.len() == 1 => format!("({},)", join(v)),
            Dynamic::Tuple(v) => format!("({})", join(v)),
            Dynamic::Dict(e) => {
                let body = e
                    .iter()
                    .map(|&(k, v)| format!("{}: {}", self.repr(k), self.repr(v)))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{{{body}}}")
            }
            Dynamic::Instance { type_name, .. } => format!("<{type_name} object>"),
        }
    }
}

enum Py<'a> {
    None,
    Bool(bool),
    Int(i128),
    Big(&'static str),
    Float(f64),
    Str(&'static str),
    Bytes(&'static [u8]),
    List(&'a [Self]),
    Tuple(&'a [Self]),
    Dict(&'a [(Self, Self)]),
    Obj(&'static str, &'a [(&'static str, Self)]),
}

impl World {
    fn py(&mut self, value: &Py<'_>) -> usize {
        let dyn_val = match value {
            Py::None => Dynamic::Nothing,
            Py::Bool(b) => Dynamic::Bool(*b),
            Py::Int(n) => Dynamic::Int(*n),
            Py::Big(s) => Dynamic::BigInt(s),
            Py::Float(f) => Dynamic::Float(*f),
            Py::Str(s) => Dynamic::Str(s),
            Py::Bytes(b) => Dynamic::Bytes(b),
            Py::List(xs) => Dynamic::List(xs.iter().map(|x| self.py(x)).collect()),
            Py::Tuple(xs) => Dynamic::Tuple(xs.iter().map(|x| self.py(x)).collect()),
            Py::Dict(es) => {
                Dynamic::Dict(es.iter().map(|(k, v)| (self.py(k), self.py(v))).collect())
            }
            Py::Obj(ty, attrs) => Dynamic::Instance {
                type_name: ty,
                bases: Vec::new(),
                attributes: attrs.iter().map(|(k, v)| (*k, self.py(v))).collect(),
            },
        };
        self.dynamic(dyn_val)
    }

    fn py_var(&mut self, name: &str, value: &Py<'_>) -> usize {
        let idx = self.py(value);
        self.dynamic_variable(name, idx);
        idx
    }

    fn map_var(
        &mut self,
        name: &str,
        type_name: &str,
        (k_ty, v_ty): (TypeReference, TypeReference),
        (keys, values, count): (&[u8], &[u8], u64),
    ) {
        let ty = self.map_type(type_name, k_ty, v_ty);
        let (k_addr, v_addr) = (self.allocate(keys), self.allocate(values));
        self.variable(name, ty, &pack_u64s(&[k_addr, v_addr, count]));
    }
}

fn pack_i32s(xs: &[i32]) -> Vec<u8> {
    xs.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn pack_u64s(xs: &[u64]) -> Vec<u8> {
    xs.iter().flat_map(|v| v.to_le_bytes()).collect()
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
    use Py::{Big, Bool, Bytes, Dict, Float, Int, List, None, Obj, Str, Tuple};
    let mut w = World::new();
    // Keep `None`, `True`, `False`, `count` at indices 0..=3 (`&count == 0x7f0000c0`).
    let none = w.py_var("None", &None);
    w.dynamic_variable("nothing", none);
    for (name, val) in [
        ("True", Bool(true)),
        ("False", Bool(false)),
        ("count", Int(7)),
        ("ratio", Float(0.5)),
        ("name", Str("ann")),
        ("data", Bytes(b"ab")),
        ("big", Big("1361129467683753853853498429727072845824")),
        ("numbers", List(&[Int(10), Int(20), Int(30)])),
        ("empty", List(&[])),
        ("pair", Tuple(&[Int(1), Str("two")])),
        (
            "ages",
            Dict(&[(Str("ann"), Int(30)), (Str("bob"), Int(41))]),
        ),
        (
            "squares",
            Dict(&[(Int(1), Int(1)), (Int(2), Int(4)), (Int(3), Int(9))]),
        ),
        ("labels", Dict(&[(Int(1), Str("one")), (None, Str("none"))])),
        (
            "grid",
            Dict(&[
                (Tuple(&[Int(1), Int(2)]), Str("a")),
                (Tuple(&[Int(1), Tuple(&[Int(2), Int(3)])]), Str("b")),
                (Tuple(&[Str("ann"), Int(3)]), Str("c")),
                (Tuple(&[]), Str("d")),
                (Tuple(&[Int(1)]), Str("e")),
            ]),
        ),
        ("cell", Tuple(&[Int(1), Int(2)])),
        ("point", Obj("Point", &[("x", Int(3)), ("y", Int(4))])),
    ] {
        w.py_var(name, &val);
    }
    w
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
    let mut w = World::new();
    let t = [
        ("unsigned char", E::UnsignedCharacter, 1),
        ("signed char", E::SignedCharacter, 1),
        ("short int", E::Signed, 2),
        ("int", E::Signed, 4),
        ("unsigned int", E::Unsigned, 4),
        ("long int", E::Signed, 8),
        ("long unsigned int", E::Unsigned, 8),
        ("short unsigned int", E::Unsigned, 2),
        ("long long unsigned int", E::Unsigned, 8),
        ("float", E::Floating, 4),
        ("double", E::Floating, 8),
        ("long double", E::Floating, 16),
        ("_Bool", E::Boolean, 1),
    ]
    .map(|(n, e, s)| w.base(n, e, s));

    let mut ld = [0_u8; 16];
    ld[..8].copy_from_slice(&0xa000_0000_0000_0000_u64.to_le_bytes());
    ld[8..10].copy_from_slice(&0x3fff_u16.to_le_bytes());
    for (name, ty, bytes) in [
        ("uc", t[0], [250_u8].as_slice()),
        ("sc", t[1], &(-7_i8).to_le_bytes()),
        ("u32v", t[4], &4_000_000_000_u32.to_le_bytes()),
        ("i32v", t[3], &(-123_456_i32).to_le_bytes()),
        ("i64v", t[5], &(-100_i64).to_le_bytes()),
        ("u16v", t[7], &u16::MAX.to_le_bytes()),
        ("u64v", t[8], &u64::MAX.to_le_bytes()),
        ("f", t[9], &1.5_f32.to_le_bytes()),
        ("d", t[10], &10.0_f64.to_le_bytes()),
        ("ld", t[11], &ld),
        ("flag", t[12], &[1]),
    ] {
        w.variable(name, ty, bytes);
    }
    w
}

#[must_use]
pub fn memory() -> World {
    use BaseTypeEncoding as E;
    let mut w = World::new();
    let [int, long, char_ty, uint, uchar, u256] = [
        ("int", E::Signed, 4),
        ("long int", E::Signed, 8),
        ("char", E::SignedCharacter, 1),
        ("unsigned int", E::Unsigned, 4),
        ("unsigned char", E::UnsignedCharacter, 1),
        ("u256", E::Unsigned, 32),
    ]
    .map(|(n, e, s)| w.base(n, e, s));
    let record = w.record("S", 16, &[("a", int, 0), ("b", long, 8)]);
    let rec_ptr = w.pointer(Some(record));
    let int_arr = w.array(int, &[4]);
    let int_ptr = w.pointer(Some(int));
    let matrix = w.array(int, &[2, 3]);
    let char_ptr = w.pointer(Some(char_ty));
    let char_arr = w.array(char_ty, &[8]);
    let color = w.enumeration("Color", uint, &[("RED", 0), ("GREEN", 1), ("BLUE", 2)]);
    let sign = w.enumeration("Sign", int, &[("NEGATIVE", -1), ("POSITIVE", 1)]);
    w.enumeration("Small", uchar, &[("ONE", 1), ("TWO", 2), ("HIGH", 0x80)]);
    let void_ptr = w.pointer(None);
    let empty = w.record("Empty", 0, &[]);
    let empty_ptr = w.pointer(Some(empty));

    let s = pack_u64s(&[5, 7]);
    let s_addr = w.variable("s", record, &s);
    let arr_addr = w.variable("arr", int_arr, &pack_i32s(&[11, 22, 33, 44]));
    let hello = w.allocate(b"hello\0");
    let cut = w.allocate(b"hel");
    for (name, ty, bytes) in [
        ("ptr", rec_ptr, s_addr.to_le_bytes().as_slice()),
        ("null_ptr", rec_ptr, &0_u64.to_le_bytes()),
        ("ip", int_ptr, &(arr_addr + 4).to_le_bytes()),
        ("m", matrix, &pack_i32s(&[1, 2, 3, 4, 5, 6])),
        ("name", char_ptr, &hello.to_le_bytes()),
        ("partial", char_ptr, &cut.to_le_bytes()),
        ("buf", char_arr, b"abc\0\0\0\0\0"),
        ("color", color, &2_u32.to_le_bytes()),
        ("wide", u256, &[0; 32]),
        ("sign", sign, &(-1_i32).to_le_bytes()),
        ("vp", void_ptr, &s_addr.to_le_bytes()),
        ("ep", empty_ptr, &s_addr.to_le_bytes()),
        ("$future", record, &s),
    ] {
        w.variable(name, ty, bytes);
    }

    let counter = w.typedef("counter_t", long);
    let constant = w.constant(int);
    let int_ref = w.reference(int);
    w.variable("count", counter, &12_i64.to_le_bytes());
    w.variable("limit", constant, &100_i32.to_le_bytes());
    w.variable("first", int_ref, &arr_addr.to_le_bytes());
    w.objects.push(Object {
        name: "r".to_owned(),
        ty: int,
        storage: Storage::Register {
            name: "rbx",
            bytes: 9_i32.to_le_bytes().to_vec(),
        },
    });
    w.objects.push(Object {
        name: "gone".to_owned(),
        ty: int,
        storage: Storage::OptimizedOut,
    });
    w.registers.extend([
        ("rip", Some(0x40_1000)),
        ("rsp", Some(0x7ffe_0000)),
        ("rbp", None),
    ]);
    memory_extras(&mut w, int, long, uint, char_ptr);
    w.task = Some(7);
    w
}

fn memory_extras(
    w: &mut World,
    int: TypeReference,
    long: TypeReference,
    uint: TypeReference,
    char_ptr: TypeReference,
) {
    let slice = w.slice_kind(int, false);
    let items_addr = w.allocate(&pack_i32s(&[10, 20, 30]));
    w.variable("items", slice, &pack_u64s(&[items_addr, 3]));
    let spare = w.slice_kind(int, true);
    let room_addr = w.allocate(&pack_i32s(&[1, 2, 3, 0, 0]));
    w.variable("spare", spare, &pack_u64s(&[room_addr, 3, 5]));

    w.variable("twice", int, &1_i32.to_le_bytes());
    w.variable("twice", int, &2_i32.to_le_bytes());
    let light = w.enumeration("Light", uint, &[("RED", 10), ("AMBER", 11)]);
    w.variable("light", light, &11_u32.to_le_bytes());
    w.variable("long", int, &3_i32.to_le_bytes());
    let words = w.record("Words", 8, &[("int", int, 0), ("class", int, 4)]);
    w.variable("words", words, &pack_i32s(&[4, 6]));

    let shape = w.record("Shape", 4, &[("id", int, 0)]);
    let named = w.record("Named", 8, &[("tag", long, 0)]);
    let tile = w.record("Tile", 16, &[("row", int, 12)]);
    w.set_bases(tile, &[(named, 0), (shape, 8)]);
    let twice = w.record("Twice", 24, &[]);
    w.set_bases(twice, &[(shape, 0), (tile, 8)]);
    let tile_bytes = [2_i64.to_le_bytes().as_slice(), &pack_i32s(&[7, 9])].concat();
    w.variable("tile", tile, &tile_bytes);
    w.variable(
        "twice_shaped",
        twice,
        &[&pack_u64s(&[1]), tile_bytes.as_slice()].concat(),
    );

    let some = w.record("Some", 8, &[("__0", int, 4)]);
    let none = w.record("None", 0, &[]);
    let option = w.variant("Option<i32>", 8, &[("None", none, 0), ("Some", some, 0)]);
    w.variable("maybe", option, &pack_i32s(&[1, 5]));
    w.variable("nothing", option, &[0; 8]);

    w.map_var(
        "squares",
        "Squares",
        (int, int),
        (&pack_i32s(&[1, 2, 3]), &pack_i32s(&[1, 4, 9]), 3),
    );
    let age_addrs = [w.allocate(b"ann\0"), w.allocate(b"bob\0")];
    w.map_var(
        "ages",
        "Ages",
        (char_ptr, int),
        (&pack_u64s(&age_addrs), &pack_i32s(&[30, 41]), 2),
    );
    let pair = w.record("(int, int)", 8, &[("__0", int, 0), ("__1", int, 4)]);
    let grid_keys = pack_i32s(&[1, 2, 2, 3]);
    w.map_var(
        "grid",
        "Grid",
        (pair, int),
        (&grid_keys, &pack_i32s(&[12, 23]), 2),
    );
    w.variable("cell", pair, &pack_i32s(&[2, 3]));
    let point = w.record("Point", 8, &[("x", int, 0), ("y", int, 4)]);
    w.map_var(
        "spots",
        "Spots",
        (point, int),
        (&grid_keys[..8], &7_i32.to_le_bytes(), 1),
    );

    let shared = w.shared_type("Shared", int);
    let val_addr = w.allocate(&22_i32.to_le_bytes());
    w.variable("shared", shared, &pack_u64s(&[2, val_addr]));
}
