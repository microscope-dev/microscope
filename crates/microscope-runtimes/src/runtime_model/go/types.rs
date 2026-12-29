//! Resolves Go interface values (`runtime.eface` and `runtime.iface`) to their
//! concrete `internal/abi.Type` descriptor and data location.

use std::sync::Arc;

use super::layout::{Missing, constant, offset, symbol};
use super::{read_unsigned, word};
use crate::runtime_model::{DynamicValue, HeldPlace, RuntimeImage, RuntimeStop, StoredValue};
use microscope_core::{ImageAddress, VirtualAddress};

const MAX_MODULES: usize = 256;

const EMPTY: &str = "runtime.eface";
const METHODS: &str = "runtime.iface";

/// `reflect.String`, and the bits of `Kind_` that are the kind.
const STRING: u64 = 24;
const KIND_MASK: u64 = 0x1f;

const MOST_COMPARED: u64 = 1 << 16;

fn read(stop: &dyn RuntimeStop, at: u64, size: usize, what: &str) -> Result<u64, Arc<str>> {
    read_unsigned(stop, VirtualAddress::new(at), size)
        .ok_or_else(|| format!("{what} is unreadable").into())
}

/// A word of an interface.
fn field(
    stop: &dyn RuntimeStop,
    value: StoredValue<'_>,
    offset: u64,
    what: &str,
) -> Result<u64, Arc<str>> {
    match value {
        StoredValue::Memory(address) => read(stop, address.get().wrapping_add(offset), 8, what),
        StoredValue::Bytes(bytes) => usize::try_from(offset)
            .ok()
            .and_then(|offset| bytes.get(offset..)?.first_chunk::<8>().copied())
            .map(u64::from_le_bytes)
            .ok_or_else(|| format!("{what} is past the interface's bytes").into()),
    }
}

fn same_bytes(stop: &dyn RuntimeStop, left: u64, right: u64, size: u64) -> Result<bool, Arc<str>> {
    if size == 0 || left == right {
        return Ok(true);
    }

    let bytes = |at: u64| {
        let mut bytes = vec![0; usize::try_from(size).ok()?];
        stop.read(VirtualAddress::new(at), &mut bytes)
            .then_some(bytes)
    };
    if size > MOST_COMPARED {
        return Err(format!("both hold {size} bytes, too many to compare").into());
    }
    match (bytes(left), bytes(right)) {
        (Some(left), Some(right)) => Ok(left == right),
        _ => Err("what the interfaces hold is unreadable".into()),
    }
}

/// Walks Go's `runtime.firstmoduledata` list to find the `types..etypes` base
/// address for a type descriptor, needed to decode relative `abi.Name` and type
/// offsets.
#[derive(Debug, Clone)]
pub struct TypeTables {
    first_module: ImageAddress,
    types: u64,
    end_types: u64,
    next_module: u64,
}

impl TypeTables {
    pub fn bind(image: &dyn RuntimeImage) -> Result<Self, Missing> {
        const MODULE: &str = "runtime.moduledata";
        Ok(Self {
            first_module: symbol(image, "runtime.firstmoduledata")?,
            types: offset(image, MODULE, &["types"], 8)?,
            end_types: offset(image, MODULE, &["etypes"], 8)?,
            next_module: offset(image, MODULE, &["next"], 8)?,
        })
    }

    pub fn base(&self, stop: &dyn RuntimeStop, ty: u64) -> Result<u64, Arc<str>> {
        let read = |address: u64| {
            word(stop, VirtualAddress::new(address))
                .ok_or_else(|| Arc::<str>::from("a module's type table is unreadable"))
        };

        let mut module = stop.load_bias().wrapping_load(self.first_module).get();
        for _ in 0..MAX_MODULES {
            if module == 0 {
                break;
            }

            let types = read(module.wrapping_add(self.types))?;
            let end = read(module.wrapping_add(self.end_types))?;
            if (types..end).contains(&ty) {
                return Ok(types);
            }

            module = read(module.wrapping_add(self.next_module))?;
        }

        Err(format!("the type at {ty:#x} is in no module's types").into())
    }
}

#[derive(Debug, Clone)]
pub struct Interfaces {
    tables: TypeTables,

    empty_type: u64,
    empty_data: u64,
    methods_table: u64,
    methods_data: u64,

    table_type: u64,

    direct: u64,
    direct_bit: u64,

    size: u64,
    kind: u64,
    equal: u64,
    flags: u64,

    /// Set for a type whose values are equal when their bytes are.
    plain_bit: u64,
}

impl Interfaces {
    pub fn bind(image: &dyn RuntimeImage) -> Result<Self, Missing> {
        const TYPE: &str = "internal/abi.Type";
        let (direct, direct_bit) = match constant(image, "internal/abi.TFlagDirectIface") {
            Ok(bit) => (offset(image, TYPE, &["TFlag"], 1)?, bit),
            Err(_) => (
                offset(image, TYPE, &["Kind_"], 1)?,
                constant(image, "internal/abi.KindDirectIface")?,
            ),
        };

        let table_type = offset(image, "internal/abi.ITab", &["Type"], 8)
            .or_else(|_| offset(image, "runtime.itab", &["_type"], 8))?;

        Ok(Self {
            tables: TypeTables::bind(image)?,
            empty_type: offset(image, EMPTY, &["_type"], 8)?,
            empty_data: offset(image, EMPTY, &["data"], 8)?,
            methods_table: offset(image, METHODS, &["tab"], 8)?,
            methods_data: offset(image, METHODS, &["data"], 8)?,
            table_type,
            direct,
            direct_bit,
            size: offset(image, TYPE, &["Size_"], 8)?,
            kind: offset(image, TYPE, &["Kind_"], 1)?,
            equal: offset(image, TYPE, &["Equal"], 8)?,
            flags: offset(image, TYPE, &["TFlag"], 1)?,
            plain_bit: constant(image, "internal/abi.TFlagRegularMemory")?,
        })
    }

    /// The type an interface holds, or 0, and where in it the data word is.
    fn held(
        &self,
        stop: &dyn RuntimeStop,
        representation: &str,
        value: StoredValue<'_>,
    ) -> Option<Result<(u64, u64), Arc<str>>> {
        Some(match representation {
            EMPTY => field(stop, value, self.empty_type, "an interface's type")
                .map(|descriptor| (descriptor, self.empty_data)),
            METHODS => field(
                stop,
                value,
                self.methods_table,
                "an interface's method table",
            )
            .and_then(|table| {
                if table == 0 {
                    return Ok(0);
                }
                let at = table.wrapping_add(self.table_type);
                read(stop, at, 8, "a method table's type")
            })
            .map(|descriptor| (descriptor, self.methods_data)),
            _ => return None,
        })
    }

    /// Whether a type's values are in an interface's data word themselves, which
    /// for pointers they are.
    fn is_direct(&self, stop: &dyn RuntimeStop, descriptor: u64) -> Result<bool, Arc<str>> {
        let at = descriptor.wrapping_add(self.direct);
        Ok(read(stop, at, 1, "a type's flags")? & self.direct_bit != 0)
    }

    /// What `==` gives in Go. It calls a function of the type for a value with a
    /// float or a string in it, and only the program can do that.
    pub fn equal(
        &self,
        stop: &dyn RuntimeStop,
        left: (&str, StoredValue<'_>),
        right: (&str, StoredValue<'_>),
    ) -> Option<Result<bool, Arc<str>>> {
        let left_held = self.held(stop, left.0, left.1)?;
        let right_held = self.held(stop, right.0, right.1)?;

        Some((|| {
            let ((ty, left_data), (right_type, right_data)) = (left_held?, right_held?);
            if ty != right_type {
                return Ok(false);
            }
            if ty == 0 {
                return Ok(true);
            }

            if read(stop, ty.wrapping_add(self.equal), 8, "a type's equality")? == 0 {
                return Err("Go cannot compare values of the type that both hold".into());
            }

            let left = field(stop, left.1, left_data, "an interface's data")?;
            let right = field(stop, right.1, right_data, "an interface's data")?;
            if self.is_direct(stop, ty)? {
                return Ok(left == right);
            }

            let flags = read(stop, ty.wrapping_add(self.flags), 1, "a type's flags")?;
            if flags & self.plain_bit != 0 {
                let size = read(stop, ty.wrapping_add(self.size), 8, "a type's size")?;
                return same_bytes(stop, left, right, size);
            }

            let kind = read(stop, ty.wrapping_add(self.kind), 1, "a type's kind")?;
            if kind & KIND_MASK == STRING {
                let length = |at: u64| read(stop, at.wrapping_add(8), 8, "a string's length");
                let size = length(left)?;
                return Ok(size == length(right)?
                    && same_bytes(
                        stop,
                        read(stop, left, 8, "a string")?,
                        read(stop, right, 8, "a string")?,
                        size,
                    )?);
            }

            Err("both hold the same type, and only the program can compare its values".into())
        })())
    }

    pub fn value(
        &self,
        stop: &dyn RuntimeStop,
        representation: &str,
        value: StoredValue<'_>,
    ) -> Option<Result<DynamicValue, Arc<str>>> {
        let held = self.held(stop, representation, value)?;
        Some((|| {
            let (descriptor, data) = held?;
            if descriptor == 0 {
                return Ok(DynamicValue::Nil);
            }

            let base = self.tables.base(stop, descriptor)?;
            // Direct-interface types (pointer-shaped values) are stored inline
            // in the interface's `data` word rather than behind an extra
            // heap indirection.
            let place = match (self.is_direct(stop, descriptor)?, value) {
                (true, StoredValue::Memory(address)) => {
                    HeldPlace::Memory(VirtualAddress::new(address.get().wrapping_add(data)))
                }
                (true, StoredValue::Bytes(_)) => HeldPlace::Within(data),
                (false, _) => HeldPlace::Memory(VirtualAddress::new(field(
                    stop,
                    value,
                    data,
                    "an interface's data",
                )?)),
            };

            Ok(DynamicValue::Held {
                descriptor: VirtualAddress::new(descriptor),
                offset: descriptor - base,
                place,
            })
        })())
    }
}
