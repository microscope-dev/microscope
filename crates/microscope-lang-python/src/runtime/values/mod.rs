mod format;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

use super::code::{CodeId, CodeTable};
use super::instances::Class;
use super::library::Library;
use super::objects::{Charge, Head, Problem, Reader, Record, malformed};
use crate::layout::{Constant, Field, PythonLayout};
use microscope_core::VirtualAddress;
use microscope_core::inspection::InspectionBudget;
use microscope_core::{InspectionExhaustion, VariableUnavailableReason};
use microscope_runtimes::runtime_model::{
    InterpretedChild, InterpretedKind, InterpretedLocal, InterpretedSlot, InterpretedValue,
};

pub(in crate::runtime) const SUMMARY_DEPTH: usize = 6;
pub(in crate::runtime) const SUMMARY_ITEMS: u64 = 64;

pub(in crate::runtime) const SUMMARY_OBJECTS: usize = 512;

const SUMMARY_TEXT: u64 = 1024;

pub(super) const MAX_INT_DIGITS: u64 = 1 << 10;

const MAX_DICT_ENTRIES: u64 = 1 << 20;

const DICT_ENTRIES_READ: u64 = 64;

const MAX_SET_SLOTS: u64 = 1 << 20;

#[derive(Debug, Clone, Copy)]
pub(super) struct Types {
    pub(super) none: VirtualAddress,
    pub(super) bool: VirtualAddress,
    pub(super) int: VirtualAddress,
    pub(super) float: VirtualAddress,
    pub(super) str: VirtualAddress,
    pub(super) bytes: VirtualAddress,
    pub(super) list: VirtualAddress,
    pub(super) tuple: VirtualAddress,
    pub(super) dict: VirtualAddress,
    pub(super) set: VirtualAddress,
    pub(super) frozenset: VirtualAddress,
    pub(super) cell: VirtualAddress,
    pub(super) module: VirtualAddress,
    pub(super) function: VirtualAddress,

    pub(super) builtin: VirtualAddress,

    pub(super) coroutine: VirtualAddress,
    pub(super) generator: VirtualAddress,
    pub(super) code: VirtualAddress,

    pub(super) class: VirtualAddress,

    pub(super) member: VirtualAddress,
    pub(super) wrapper: VirtualAddress,

    pub(super) method: VirtualAddress,

    pub(super) generic_getattr: VirtualAddress,
}

pub(super) struct Budget<'b>(RefCell<&'b mut InspectionBudget>);

impl<'b> Budget<'b> {
    pub(super) const fn new(budget: &'b mut InspectionBudget) -> Self {
        Self(RefCell::new(budget))
    }

    pub(super) fn exhaustion(&self) -> Option<InspectionExhaustion> {
        self.0.borrow().exhaustion()
    }
}

impl Charge for Budget<'_> {
    fn charge(&self, bytes: usize) -> Result<(), Problem> {
        self.0
            .borrow_mut()
            .consume_memory(bytes)
            .map_err(|exhaustion| {
                VariableUnavailableReason::InspectionLimit(exhaustion)
                    .to_string()
                    .into()
            })
    }
}

pub(super) enum Object {
    Nothing,
    Bool(bool),
    Int {
        negative: bool,
        digits: Vec<u32>,
    },

    LargeInt {
        digits: u64,
    },
    Float(f64),
    Str {
        points: Vec<u32>,
        length: u64,
    },
    Bytes {
        contents: Vec<u8>,
        length: u64,
    },
    List {
        items: VirtualAddress,
        length: u64,
    },
    Tuple {
        items: VirtualAddress,
        length: u64,
    },
    Dict(Dict),

    Set {
        frozen: bool,
        table: VirtualAddress,
        mask: u64,
        used: u64,
    },

    Class {
        this: Arc<Class>,
        meta: Arc<Class>,
    },

    Module {
        dict: VirtualAddress,
    },

    Function {
        name: Arc<str>,
    },

    Builtin {
        name: Arc<str>,
        bound: Option<(Arc<str>, VirtualAddress)>,
    },

    Code {
        name: Arc<str>,
        file: Arc<str>,
        line: i32,
    },

    Library {
        class: Arc<Class>,
        name: Arc<str>,
        value: Library,
    },

    Instance {
        class: Arc<Class>,
        base: Option<Box<Self>>,
    },
}

#[derive(Clone, Copy)]
pub(super) struct Dict {
    pub(super) object: VirtualAddress,
    pub(super) length: u64,

    pub(super) indices: VirtualAddress,
    pub(super) log2_size: u64,
    pub(super) index_width: u64,
    entries: VirtualAddress,
    pub(super) count: u64,

    size: u64,
    key: u64,
    value: u64,
    hash: Option<u64>,

    split: Option<Split>,
}

#[derive(Clone, Copy)]
pub(super) struct Split {
    values: VirtualAddress,
    capacity: u64,

    order: VirtualAddress,
    descending: bool,
    size: u64,
}

#[derive(Clone, Copy)]
pub(super) struct Entry {
    pub(super) key: VirtualAddress,
    pub(super) value: VirtualAddress,
    pub(super) hash: Option<i64>,
}

#[derive(Default)]
pub(super) struct Summary {
    pub(super) objects: usize,
    pub(super) within: Vec<VirtualAddress>,
    pub(super) problem: Option<Problem>,
}

pub(super) struct Values<'a, 'b> {
    pub(super) reader: Reader<'a>,
    pub(super) types: Types,
    pub(super) budget: &'a Budget<'b>,

    pub(super) secret: Option<VirtualAddress>,
    pub(super) hashing: std::cell::Cell<Option<bool>>,

    pub(super) runtime: VirtualAddress,
    pub(super) classes: RefCell<BTreeMap<VirtualAddress, Arc<Class>>>,
}

impl Values<'_, '_> {
    pub(super) fn locals(
        &self,
        table: &CodeTable,
        code: CodeId,
        frame: &Record<'_>,
    ) -> Result<Vec<InterpretedLocal>, Problem> {
        let layout = self.reader.layout;
        let locals = table.locals(code);
        let start = frame
            .address
            .wrapping_add(self.reader.offset(Field::FrameLocalsplus)?);
        let slots = self.reader.bytes(start, locals.len() as u64 * 8)?;
        let hidden = layout.constant(Constant::FastHidden);
        let shared = layout.constant(Constant::FastCell) | layout.constant(Constant::FastFree);
        let parameters = usize::try_from(table.row(code).parameters).unwrap_or(usize::MAX);
        let mut variables = Vec::with_capacity(locals.len());

        for (index, (local, slot)) in locals.iter().zip(slots.as_chunks::<8>().0).enumerate() {
            let is_hidden = local.kind & hidden != 0;
            let bits = u64::from_le_bytes(*slot);
            let slot = if local.kind & shared != 0 {
                match self.reference(bits).and_then(|object| self.cell(object)) {
                    Ok(Some(object)) => self.value(object),
                    Ok(None) => InterpretedSlot::Unbound,
                    Err(problem) => InterpretedSlot::Unreadable(problem),
                }
            } else {
                self.local(bits)
            };

            if is_hidden && matches!(slot, InterpretedSlot::Unbound) {
                continue;
            }

            variables.push(InterpretedLocal {
                name: Arc::clone(table.name(local.name)),
                kind: if !is_hidden && index < parameters {
                    microscope_core::VariableKind::Parameter
                } else {
                    microscope_core::VariableKind::Local
                },
                unnamed: None,
                slot,
            });
        }

        let locals_addr = if layout.has(Field::FrameLocals) {
            frame.pointer(Field::FrameLocals)?
        } else {
            None
        };
        let globals_addr = frame.pointer(Field::FrameGlobals)?;

        if let Some(locals_addr) = locals_addr
            && Some(locals_addr) != globals_addr
            && let Some(dict) = self.namespace_dict(locals_addr)?
        {
            self.entries(dict, 0..1024, |entry| {
                if self.budget.exhaustion().is_some() {
                    return Ok(());
                }
                let Some(name) = self.str_text(entry.key) else {
                    return Ok(());
                };
                if variables.iter().any(|existing| existing.name == name) {
                    return Ok(());
                }
                variables.push(InterpretedLocal {
                    name,
                    kind: microscope_core::VariableKind::Local,
                    unnamed: None,
                    slot: self.value(entry.value),
                });
                Ok(())
            })?;
        } else if locals.is_empty()
            && globals_addr.is_some()
            && (locals_addr.is_none() || locals_addr == globals_addr)
        {
            variables.extend(self.globals(frame)?);
        }

        Ok(variables)
    }

    pub(super) fn globals(&self, frame: &Record<'_>) -> Result<Vec<InterpretedLocal>, Problem> {
        let Some(globals_addr) = frame.pointer(Field::FrameGlobals)? else {
            return Ok(Vec::new());
        };
        let Some(dict) = self.namespace_dict(globals_addr)? else {
            return Ok(Vec::new());
        };
        let mut variables = Vec::new();
        self.entries(dict, 0..512, |entry| {
            if self.budget.exhaustion().is_some() {
                return Ok(());
            }
            let Some(name) = self.str_text(entry.key) else {
                return Ok(());
            };
            if name.starts_with("__") && name.ends_with("__") {
                return Ok(());
            }
            variables.push(InterpretedLocal {
                name,
                kind: microscope_core::VariableKind::Global,
                unnamed: None,
                slot: self.value(entry.value),
            });
            Ok(())
        })?;
        Ok(variables)
    }

    pub(super) fn namespace_dict(&self, address: VirtualAddress) -> Result<Option<Dict>, Problem> {
        Ok(match self.object(address)? {
            Object::Dict(dict) => Some(dict),
            Object::Library { value, .. } => value.dict(),
            Object::Instance {
                base: Some(base), ..
            } => match *base {
                Object::Dict(dict) => Some(dict),
                Object::Library { value, .. } => value.dict(),
                _ => None,
            },
            _ => None,
        })
    }

    fn local(&self, bits: u64) -> InterpretedSlot {
        match self.reference(bits) {
            Ok(Some(object)) => self.value(object),
            Ok(None) => InterpretedSlot::Unbound,
            Err(problem) => InterpretedSlot::Unreadable(problem),
        }
    }

    pub(super) fn cell(
        &self,
        object: Option<VirtualAddress>,
    ) -> Result<Option<VirtualAddress>, Problem> {
        let Some(object) = object else {
            return Ok(None);
        };

        if self.reader.field_word(object, Field::ObjectType)? != self.types.cell.get() {
            return Ok(Some(object));
        }

        let held = self.reader.field_word(object, Field::CellRef)?;
        Ok(Some(held)
            .filter(|held| *held != 0)
            .map(VirtualAddress::new))
    }

    pub(super) fn reference(&self, bits: u64) -> Result<Option<VirtualAddress>, Problem> {
        reference(self.reader.layout, bits)
    }

    pub(super) fn value(&self, object: VirtualAddress) -> InterpretedSlot {
        match self.presented(object) {
            Ok(value) => InterpretedSlot::Value(value),
            Err(problem) => self.failed(problem),
        }
    }

    pub(super) fn failed(&self, problem: Problem) -> InterpretedSlot {
        self.budget.exhaustion().map_or_else(
            || InterpretedSlot::Unreadable(problem),
            InterpretedSlot::Limit,
        )
    }

    fn presented(&self, address: VirtualAddress) -> Result<InterpretedValue, Problem> {
        let object = self.object(address)?;
        let class = VirtualAddress::new(self.reader.field_word(address, Field::ObjectType)?);
        let (module, type_name) = Self::type_name(&object);

        let (kind, attributes) = match &object {
            Object::Instance { class, base } => (
                base.as_deref()
                    .map_or(InterpretedKind::Instance, |base| self.kind(base)),
                self.attribute_count(address, class)?,
            ),
            Object::Library {
                value: Library::Stdlib(stdlib),
                ..
            } => (
                self.kind(&object),
                super::stdlib::stdlib_attribute_count(self, stdlib),
            ),
            object => (self.kind(object), 0),
        };

        let mut summary = Summary {
            objects: 1,
            within: vec![address],
            problem: None,
        };

        let text = self.text(address, &object, 0, &mut summary);

        let array = match &object {
            Object::Library {
                value: Library::Array(array),
                ..
            } => array.interpreted(),
            Object::Instance {
                base: Some(base), ..
            } => match &**base {
                Object::Library {
                    value: Library::Array(array),
                    ..
                } => array.interpreted(),
                _ => None,
            },
            _ => None,
        };

        Ok(InterpretedValue {
            object: super::handle(address),
            address: Some(address),
            class: super::handle(class),
            module,
            type_name,
            kind,
            attributes,
            summary: text.into(),
            detail: None,
            problem: summary.problem,
            part: Arc::from([]),
            array,
        })
    }

    fn kind(&self, object: &Object) -> InterpretedKind {
        match object {
            Object::Nothing => InterpretedKind::Nothing,
            Object::Bool(value) => InterpretedKind::Bool(*value),
            Object::Int { negative, digits } => {
                InterpretedKind::Int(exact(*negative, digits, self.shift()))
            }
            Object::LargeInt { .. } => InterpretedKind::Int(None),
            Object::Float(value) => InterpretedKind::Float(*value),
            Object::Str { .. } => InterpretedKind::Text,
            Object::Bytes { .. } => InterpretedKind::Bytes,
            Object::List { length, .. } | Object::Tuple { length, .. } => {
                InterpretedKind::Sequence { length: *length }
            }
            Object::Dict(dict) => InterpretedKind::Map {
                length: dict.length,
            },
            Object::Set { used, .. } => InterpretedKind::Sequence { length: *used },
            Object::Library { value, .. } => value.kind(),
            Object::Instance { .. } => InterpretedKind::Instance,
            Object::Class { .. }
            | Object::Module { .. }
            | Object::Function { .. }
            | Object::Builtin { .. }
            | Object::Code { .. } => InterpretedKind::Other,
        }
    }

    pub(super) fn children(
        &self,
        object: VirtualAddress,
        part: &[u64],
        range: std::ops::Range<u64>,
    ) -> Result<Vec<InterpretedChild>, Problem> {
        let read = self.object(object)?;
        if !part.is_empty() {
            let (class, array) = match &read {
                Object::Library {
                    class,
                    value: Library::Array(array),
                    ..
                } => (class, array),
                Object::Instance {
                    class,
                    base: Some(base),
                } => match &**base {
                    Object::Library {
                        value: Library::Array(array),
                        ..
                    } => (class, array),
                    _ => return Err(malformed(object, "object")),
                },
                _ => return Err(malformed(object, "object")),
            };
            return super::numpy::array_children(self, (object, class), array, part, range);
        }

        let (class, base) = match read {
            Object::Instance { class, base } => (class, base),
            read => return self.contents(object, &read, range),
        };

        let (mut children, elements) = match base {
            Some(base) => {
                if let Object::Tuple { items, length } = *base
                    && let Some(fields) = super::stdlib::namedtuple_fields(self, &class, length)
                {
                    let end = range.end.min(length);
                    let start = range.start.min(end);
                    let addrs = self.items(items, start, end)?;
                    let named = fields
                        .into_iter()
                        .skip(usize::try_from(start).unwrap_or(usize::MAX))
                        .zip(addrs)
                        .map(|(name, addr)| InterpretedChild::Attribute {
                            name,
                            value: self.value(addr),
                        })
                        .collect();
                    (named, length)
                } else {
                    let elements = match self.kind(&base) {
                        InterpretedKind::Sequence { length } | InterpretedKind::Map { length } => {
                            length
                        }
                        _ => 0,
                    };
                    let held = range.start.min(elements)..range.end.min(elements);
                    let children = if held.is_empty() {
                        Vec::new()
                    } else {
                        self.contents(object, &base, held)?
                    };
                    (children, elements)
                }
            }
            None => (Vec::new(), 0),
        };

        let attributes = range.start.saturating_sub(elements)..range.end.saturating_sub(elements);
        if !attributes.is_empty() {
            children.extend(
                self.attributes(object, &class, attributes)?
                    .into_iter()
                    .map(|(name, value)| InterpretedChild::Attribute {
                        name,
                        value: self.value(value),
                    }),
            );
        }

        Ok(children)
    }

    fn contents(
        &self,
        object: VirtualAddress,
        read: &Object,
        range: std::ops::Range<u64>,
    ) -> Result<Vec<InterpretedChild>, Problem> {
        match *read {
            Object::List { items, length } | Object::Tuple { items, length } => {
                let end = range.end.min(length);
                let start = range.start.min(end);
                let items = self.items(items, start, end)?;
                Ok(items
                    .into_iter()
                    .map(|item| InterpretedChild::Element(self.value(item)))
                    .collect())
            }
            Object::Dict(dict) => {
                let mut children = Vec::new();
                self.entries(dict, range, |entry| {
                    children.push(InterpretedChild::Entry {
                        key: self.value(entry.key),
                        value: self.value(entry.value),
                    });
                    Ok(())
                })?;
                Ok(children)
            }
            Object::Set {
                table, mask, used, ..
            } => {
                let mut children = Vec::new();
                self.set_items(object, table, mask, used, range, |item| {
                    children.push(InterpretedChild::Element(self.value(item)));
                    Ok(())
                })?;
                Ok(children)
            }
            Object::Library {
                value:
                    Library::Deque {
                        block,
                        index,
                        length,
                        ..
                    },
                ..
            } => Ok(self
                .deque_items((block, index, length), range)?
                .into_iter()
                .map(|item| InterpretedChild::Element(self.value(item)))
                .collect()),
            Object::Library {
                value: Library::DefaultDict { dict, .. },
                ..
            } => self.contents(object, &Object::Dict(dict), range),
            Object::Library {
                ref class,
                value: Library::Array(ref array),
                ..
            } => super::numpy::array_children(self, (object, class), array, &[], range),
            Object::Library {
                value: Library::OrderedDict { dict, first },
                ..
            } => {
                let mut children = Vec::new();
                self.linked_entries((dict, first), range, |entry| {
                    children.push(InterpretedChild::Entry {
                        key: self.value(entry.key),
                        value: self.value(entry.value),
                    });
                    Ok(())
                })?;
                Ok(children)
            }
            Object::Library {
                value: Library::Stdlib(ref stdlib),
                ..
            } => Ok(super::stdlib::stdlib_children(self, stdlib, range)),
            _ => Err(format!("the object at {object:#x} holds no items").into()),
        }
    }

    pub(super) fn object(&self, address: VirtualAddress) -> Result<Object, Problem> {
        if address == VirtualAddress::new(0) {
            return Err("the reference is NULL".into());
        }

        let head = self.reader.head(address)?;
        let ty = VirtualAddress::new(head.field_word(Field::ObjectType)?);
        if let Some(object) = self.built_in(&head, ty)? {
            return Ok(object);
        }

        if self.is_class(ty)? {
            return Ok(Object::Class {
                this: self.class(address)?,
                meta: self.class(ty)?,
            });
        }

        let class = self.class(ty)?;
        if let Some(object) = self.library(&head, &class, ty)? {
            return Ok(object);
        }
        if let Some(exception) = super::stdlib::try_exception(self, &head, &class)? {
            return Ok(exception);
        }

        let mut base = match self.static_base(&class)? {
            Some(base) => match self.built_in(&head, base)? {
                Some(base) => Some(base),
                None => self.library(&head, &self.class(base)?, ty)?,
            },
            None => None,
        };
        if let Some(Object::Library {
            value: Library::Array(array),
            ..
        }) = base.as_mut()
            && self.is_masked_array(&class)?
        {
            array.mask = Some(super::numpy::read_mask(self, address, &class, array)?);
        }
        Ok(Object::Instance {
            class,
            base: base.map(Box::new),
        })
    }

    fn built_in(&self, head: &Head<'_, '_>, ty: VirtualAddress) -> Result<Option<Object>, Problem> {
        let (address, reader, types) = (head.address(), &self.reader, &self.types);
        let object = if ty == types.none {
            Object::Nothing
        } else if ty == types.bool {
            let (negative, digits) = self.int(head)?;
            Object::Bool(!negative && digits.iter().any(|digit| *digit != 0))
        } else if ty == types.int {
            let tag = head.field_word(Field::LongTag)?;
            let count = tag >> reader.layout.constant(Constant::LongNonSizeBits);
            if count > MAX_INT_DIGITS {
                return Ok(Some(Object::LargeInt { digits: count }));
            }

            let (negative, digits) = self.int(head)?;
            Object::Int { negative, digits }
        } else if ty == types.float {
            Object::Float(f64::from_bits(head.field_word(Field::FloatValue)?))
        } else if ty == types.str {
            let (points, length) = head.code_points(SUMMARY_TEXT)?;
            Object::Str { points, length }
        } else if ty == types.bytes {
            let length = length(head.field_word(Field::BytesSize)?, address)?;
            let contents = head.field_bytes(Field::BytesData, length.min(SUMMARY_TEXT))?;
            Object::Bytes { contents, length }
        } else if ty == types.list {
            let length = length(head.field_word(Field::ListSize)?, address)?;
            let items = VirtualAddress::new(head.field_word(Field::ListItems)?);
            if length > 0 && items == VirtualAddress::new(0) {
                return Err(malformed(address, "list"));
            }

            Object::List { items, length }
        } else if ty == types.tuple {
            let length = length(head.field_word(Field::TupleSize)?, address)?;
            let items = address.wrapping_add(reader.offset(Field::TupleItems)?);
            Object::Tuple { items, length }
        } else if ty == types.dict {
            self.dict(head)?
        } else if ty == types.set || ty == types.frozenset {
            let used = length(head.field_word(Field::SetUsed)?, address)?;
            let mask = head.field_word(Field::SetMask)?;
            let table = VirtualAddress::new(head.field_word(Field::SetTable)?);
            if mask
                .checked_add(1)
                .is_none_or(|slots| !slots.is_power_of_two())
                || used > mask
            {
                return Err(malformed(address, "set"));
            }

            Object::Set {
                frozen: ty == types.frozenset,
                table,
                mask,
                used,
            }
        } else if ty == types.module {
            Object::Module {
                dict: VirtualAddress::new(head.field_word(Field::ModuleDict)?),
            }
        } else if ty == types.function {
            let name = VirtualAddress::new(head.field_word(Field::FunctionQualname)?);
            Object::Function {
                name: self.name_text(name, address, "function")?,
            }
        } else if ty == types.builtin {
            self.builtin(head)?
        } else if ty == types.code {
            let name = VirtualAddress::new(head.field_word(Field::CodeName)?);
            let file = VirtualAddress::new(head.field_word(Field::CodeFilename)?);
            let line = head.field_bytes(Field::CodeFirstlineno, 4)?;
            let line = i32::from_le_bytes(
                line.try_into()
                    .map_err(|_| malformed(address, "code object"))?,
            );
            Object::Code {
                name: self.name_text(name, address, "code object")?,
                file: self.name_text(file, address, "code object")?,
                line: if line == 0 { -1 } else { line },
            }
        } else {
            return Ok(None);
        };

        Ok(Some(object))
    }

    fn name_text(
        &self,
        name: VirtualAddress,
        owner: VirtualAddress,
        what: &str,
    ) -> Result<Arc<str>, Problem> {
        self.str_text(name).ok_or_else(|| malformed(owner, what))
    }

    fn builtin(&self, head: &Head<'_, '_>) -> Result<Object, Problem> {
        let reader = &self.reader;
        let method = VirtualAddress::new(head.field_word(Field::BuiltinMethod)?);
        let name = reader.c_string(VirtualAddress::new(
            reader.field_word(method, Field::MethodDefName)?,
        ))?;

        let bound = VirtualAddress::new(head.field_word(Field::BuiltinSelf)?);
        if bound == VirtualAddress::new(0) {
            return Ok(Object::Builtin { name, bound: None });
        }

        let ty = VirtualAddress::new(reader.field_word(bound, Field::ObjectType)?);
        if self.derives(ty, self.types.module)? {
            return Ok(Object::Builtin { name, bound: None });
        }

        let ty_name =
            reader.c_string(VirtualAddress::new(reader.field_word(ty, Field::TypeName)?))?;
        Ok(Object::Builtin {
            name,
            bound: Some((ty_name, bound)),
        })
    }

    pub(super) fn built_in_type(&self, object: &Object) -> Option<VirtualAddress> {
        let types = &self.types;
        Some(match object {
            Object::Nothing => types.none,
            Object::Bool(_) => types.bool,
            Object::Int { .. } | Object::LargeInt { .. } => types.int,
            Object::Float(_) => types.float,
            Object::Str { .. } => types.str,
            Object::Bytes { .. } => types.bytes,
            Object::List { .. } => types.list,
            Object::Tuple { .. } => types.tuple,
            Object::Dict(_) => types.dict,
            Object::Set { frozen: false, .. } => types.set,
            Object::Set { frozen: true, .. } => types.frozenset,
            Object::Module { .. } => types.module,
            Object::Function { .. } => types.function,
            Object::Builtin { .. } => types.builtin,
            Object::Code { .. } => types.code,
            Object::Library { class, .. } => class.address,
            Object::Class { .. } | Object::Instance { .. } => return None,
        })
    }

    fn int(&self, head: &Head<'_, '_>) -> Result<(bool, Vec<u32>), Problem> {
        let (address, reader) = (head.address(), &self.reader);
        let tag = head.field_word(Field::LongTag)?;
        let count = tag >> reader.layout.constant(Constant::LongNonSizeBits);
        let (negative, zero) = match tag & 3 {
            0 => (false, false),
            1 => (false, true),
            2 => (true, false),
            _ => return Err(malformed(address, "int")),
        };

        if zero != (count == 0) || count > MAX_INT_DIGITS {
            return Err(malformed(address, "int"));
        }

        let shift = self.shift();
        let width = if shift > 16 { 4 } else { 2 };
        let bytes = head.field_bytes(Field::LongDigits, count * width)?;

        let digits: Vec<u32> = if width == 4 {
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|digit| u32::from_le_bytes(*digit))
                .collect()
        } else {
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|digit| u32::from(u16::from_le_bytes(*digit)))
                .collect()
        };

        if digits.iter().any(|digit| digit >> shift != 0) {
            return Err(malformed(address, "int"));
        }

        Ok((negative, digits))
    }

    pub(super) fn shift(&self) -> u32 {
        u32::from(self.reader.layout.constant(Constant::LongShift))
    }

    pub(super) fn dict(&self, head: &Head<'_, '_>) -> Result<Object, Problem> {
        let address = head.address();
        let length = length(head.field_word(Field::DictUsed)?, address)?;
        let values = head.field_word(Field::DictValues)?;

        let split = if values == 0 {
            None
        } else {
            let (split, size) = self.split(VirtualAddress::new(values))?;
            if size != length {
                return Err(malformed(address, "dict"));
            }

            Some(split)
        };

        let keys = VirtualAddress::new(head.field_word(Field::DictKeys)?);
        self.table(address, keys, length, split).map(Object::Dict)
    }

    pub(super) fn split(&self, values: VirtualAddress) -> Result<(Split, u64), Problem> {
        let reader = &self.reader;
        let byte = |at: VirtualAddress| -> Result<u64, Problem> {
            Ok(u64::from(
                reader.bytes(at, 1)?.first().copied().unwrap_or(0),
            ))
        };

        let split = if reader.layout.has(Field::DictValuesCapacity) {
            let capacity = byte(values.wrapping_add(reader.offset(Field::DictValuesCapacity)?))?;
            let size = byte(values.wrapping_add(reader.offset(Field::DictValuesSize)?))?;
            let array = values.wrapping_add(reader.offset(Field::DictValuesValues)?);
            Split {
                values: array,
                capacity,
                order: array.wrapping_add(capacity * 8),
                descending: false,
                size,
            }
        } else {
            Split {
                values,
                capacity: u64::MAX,
                order: VirtualAddress::new(values.get().wrapping_sub(3)),
                descending: true,
                size: byte(VirtualAddress::new(values.get().wrapping_sub(2)))?,
            }
        };

        if split.size > split.capacity {
            return Err(malformed(values, "dict values"));
        }

        Ok((split, split.size))
    }

    pub(super) fn table(
        &self,
        owner: VirtualAddress,
        keys: VirtualAddress,
        length: u64,
        split: Option<Split>,
    ) -> Result<Dict, Problem> {
        let (address, reader) = (owner, &self.reader);
        let keys_head = reader.head(keys)?;
        let byte = |field| keys_head.field_byte(field).map(u64::from);
        let log2_size = byte(Field::DictKeysLog2Size)?;
        let log2_index_bytes = byte(Field::DictKeysLog2IndexBytes)?;
        let kind = byte(Field::DictKeysKind)?;
        let count = keys_head.field_word(Field::DictKeysNentries)?;
        let bad = || malformed(address, "dict");
        if log2_size >= 32 || log2_index_bytes < log2_size || log2_index_bytes > log2_size + 3 {
            return Err(bad());
        }

        if count.cast_signed() < 0 || count > 1 << log2_size || length > count {
            return Err(bad());
        }

        let layout = reader.layout;
        let (size, key, value, hash) =
            if kind == u64::from(layout.constant(Constant::DictKeysGeneral)) {
                (
                    reader.offset(Field::DictEntrySize)?,
                    reader.offset(Field::DictEntryKey)?,
                    reader.offset(Field::DictEntryValue)?,
                    layout.field(Field::DictEntryHash),
                )
            } else if kind == u64::from(layout.constant(Constant::DictKeysUnicode))
                || kind == u64::from(layout.constant(Constant::DictKeysSplit))
            {
                (
                    reader.offset(Field::DictUnicodeEntrySize)?,
                    reader.offset(Field::DictUnicodeEntryKey)?,
                    reader.offset(Field::DictUnicodeEntryValue)?,
                    None,
                )
            } else {
                return Err(bad());
            };

        if split.is_some() != (kind == u64::from(layout.constant(Constant::DictKeysSplit))) {
            return Err(bad());
        }

        let indices = keys.wrapping_add(reader.offset(Field::DictKeysIndices)?);
        Ok(Dict {
            object: address,
            length,
            indices,
            log2_size,
            index_width: 1 << (log2_index_bytes - log2_size),
            entries: indices.wrapping_add(1 << log2_index_bytes),
            count,
            size,
            key,
            value,
            hash,
            split,
        })
    }

    pub(super) fn entry(&self, dict: Dict, index: u64) -> Result<Entry, Problem> {
        if index >= dict.count {
            return Err(malformed(dict.object, "dict"));
        }

        let bytes = self
            .reader
            .bytes(dict.entries.wrapping_add(index * dict.size), dict.size)?;
        let word = |offset| {
            super::objects::read_le(&bytes, offset, 8).ok_or_else(|| malformed(dict.object, "dict"))
        };

        let value = match dict.split {
            Some(split) if index < split.capacity => {
                self.reader.word(split.values.wrapping_add(index * 8))?
            }
            Some(_) => 0,
            None => word(dict.value)?,
        };

        Ok(Entry {
            key: VirtualAddress::new(word(dict.key)?),
            value: VirtualAddress::new(value),
            hash: match dict.hash {
                Some(offset) => Some(word(offset)?.cast_signed()),
                None => None,
            },
        })
    }

    pub(super) fn entries(
        &self,
        dict: Dict,
        range: std::ops::Range<u64>,
        mut each: impl FnMut(Entry) -> Result<(), Problem>,
    ) -> Result<(), Problem> {
        debug_assert!(
            dict.length <= dict.count,
            "the dict at virtual {:#x} holds {} items in {} entries",
            dict.object,
            dict.length,
            dict.count,
        );
        if dict.count > MAX_DICT_ENTRIES {
            return Err(format!(
                "the dict at {:#x} has a table of {} entries, more than {MAX_DICT_ENTRIES} are read",
                dict.object, dict.count
            )
            .into());
        }

        if let Some(split) = dict.split {
            return self.split_entries(dict, split, range, each);
        }

        let pointer = |entry: &[u8], offset: u64| {
            super::objects::read_le(entry, offset, 8).map(VirtualAddress::new)
        };
        let mut item = 0;
        let mut first = 0;

        while first < dict.count && item < range.end {
            let take = DICT_ENTRIES_READ.min(dict.count - first);
            let bytes = self.reader.bytes(
                dict.entries.wrapping_add(first * dict.size),
                take * dict.size,
            )?;

            for entry in bytes.chunks_exact(usize::try_from(dict.size).unwrap_or(usize::MAX)) {
                let (Some(key), Some(value)) =
                    (pointer(entry, dict.key), pointer(entry, dict.value))
                else {
                    return Err(malformed(dict.object, "dict"));
                };

                if value == VirtualAddress::new(0) {
                    continue;
                }

                if key == VirtualAddress::new(0) {
                    return Err(malformed(dict.object, "dict"));
                }

                if range.contains(&item) {
                    let hash = match dict.hash {
                        Some(offset) => Some(
                            super::objects::read_le(entry, offset, 8)
                                .ok_or_else(|| malformed(dict.object, "dict"))?
                                .cast_signed(),
                        ),
                        None => None,
                    };
                    each(Entry { key, value, hash })?;
                }

                item += 1;
            }

            first += take;
        }

        if first == dict.count && item != dict.length {
            return Err(malformed(dict.object, "dict"));
        }

        Ok(())
    }

    fn split_entries(
        &self,
        dict: Dict,
        split: Split,
        range: std::ops::Range<u64>,
        mut each: impl FnMut(Entry) -> Result<(), Problem>,
    ) -> Result<(), Problem> {
        let order = if split.descending {
            let mut order = self.reader.bytes(
                VirtualAddress::new(split.order.get().wrapping_sub(split.size.saturating_sub(1))),
                split.size,
            )?;
            order.reverse();
            order
        } else {
            self.reader.bytes(split.order, split.size)?
        };

        if order.len() as u64 != dict.length {
            return Err(malformed(dict.object, "dict"));
        }

        let end = range.end.min(dict.length);
        let (Ok(start), Ok(end)) = (usize::try_from(range.start.min(end)), usize::try_from(end))
        else {
            return Err(malformed(dict.object, "dict"));
        };

        for &slot in order
            .get(start..end)
            .ok_or_else(|| malformed(dict.object, "dict"))?
        {
            let index = u64::from(slot);
            let entry = self.entry(dict, index)?;
            if entry.key == VirtualAddress::new(0) || entry.value == VirtualAddress::new(0) {
                return Err(malformed(dict.object, "dict"));
            }

            each(entry)?;
        }

        Ok(())
    }

    pub(super) fn set_items(
        &self,
        object: VirtualAddress,
        table: VirtualAddress,
        mask: u64,
        used: u64,
        range: std::ops::Range<u64>,
        mut each: impl FnMut(VirtualAddress) -> Result<(), Problem>,
    ) -> Result<(), Problem> {
        let reader = &self.reader;
        debug_assert!(
            mask.checked_add(1).is_some_and(u64::is_power_of_two),
            "the set at virtual {object:#x} has mask {mask:#x}, not a power of two slots",
        );
        debug_assert!(
            used <= mask,
            "the set at virtual {object:#x} fills {used} of {mask:#x}"
        );
        let slots = mask + 1;
        if slots > MAX_SET_SLOTS {
            return Err(format!(
                "the set at {object:#x} has a table of {slots} slots, more than the \
                 {MAX_SET_SLOTS} read"
            )
            .into());
        }

        let size = reader.offset(Field::SetEntrySize)?;
        let (key, hash) = (
            reader.offset(Field::SetEntryKey)?,
            reader.offset(Field::SetEntryHash)?,
        );
        let mut item = 0;
        let mut first = 0;

        while first < slots && item < range.end {
            let take = DICT_ENTRIES_READ.min(slots - first);
            let bytes = reader.bytes(table.wrapping_add(first * size), take * size)?;

            for entry in bytes.chunks_exact(usize::try_from(size).unwrap_or(usize::MAX)) {
                let (Some(entry_key), Some(entry_hash)) = (
                    super::objects::read_le(entry, key, 8),
                    super::objects::read_le(entry, hash, 8),
                ) else {
                    return Err(malformed(object, "set"));
                };

                if entry_key == 0 || entry_hash.cast_signed() == -1 {
                    continue;
                }

                if range.contains(&item) {
                    each(VirtualAddress::new(entry_key))?;
                }

                item += 1;
            }

            first += take;
        }

        if first == slots && item != used {
            return Err(malformed(object, "set"));
        }

        Ok(())
    }

    pub(super) fn items(
        &self,
        items: VirtualAddress,
        start: u64,
        end: u64,
    ) -> Result<Vec<VirtualAddress>, Problem> {
        debug_assert!(
            start <= end,
            "the items {start}..{end} at virtual {items:#x} are reversed"
        );
        let count = end - start;
        if count > super::objects::MAX_ITEMS {
            return Err(format!(
                "the {count} items at {items:#x} are more than the {} read",
                super::objects::MAX_ITEMS
            )
            .into());
        }

        let bytes = self
            .reader
            .bytes(items.wrapping_add(start * 8), count * 8)?;
        let read: Vec<VirtualAddress> = bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|item| VirtualAddress::new(u64::from_le_bytes(*item)))
            .collect();
        debug_assert_eq!(
            read.len() as u64,
            end - start,
            "the items read at virtual {items:#x} are not the {start}..{end} asked for",
        );
        Ok(read)
    }
}

pub(super) fn note(summary: &mut Summary, problem: String) {
    if summary.problem.is_none() {
        summary.problem = Some(problem.into());
    }
}

fn length(size: u64, address: VirtualAddress) -> Result<u64, Problem> {
    if size.cast_signed() < 0 {
        return Err(malformed(address, "object"));
    }

    Ok(size)
}

pub(super) fn exact(negative: bool, digits: &[u32], shift: u32) -> Option<i128> {
    let mut magnitude: u128 = 0;

    for &digit in digits.iter().rev() {
        magnitude = magnitude
            .checked_mul(1 << shift)?
            .checked_add(u128::from(digit))?;
    }

    if negative {
        0_i128.checked_sub_unsigned(magnitude)
    } else {
        i128::try_from(magnitude).ok()
    }
}

pub(super) fn reference(
    layout: &PythonLayout,
    bits: u64,
) -> Result<Option<VirtualAddress>, Problem> {
    if layout.constant(Constant::StackRefs) == 0 {
        return Ok(Some(bits)
            .filter(|bits| *bits != 0)
            .map(VirtualAddress::new));
    }

    if let Some(addr) = crate::untag_stack_ref(bits) {
        return Ok(Some(VirtualAddress::new(addr)));
    }
    match bits & 3 {
        0 | 1 => Ok(None),
        3 => Err("the variable holds a tagged integer, which only the interpreter uses".into()),
        _ => Err(format!("the variable holds {bits:#x}, which is no reference").into()),
    }
}
