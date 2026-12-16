//! Exception landing pads from a function's language-specific data area (LSDA).
//!
//! The LSDA is the `.gcc_except_table` record that the Itanium C++ ABI
//! personality routines in libstdc++ and libc++abi, and Rust's, read to find
//! cleanups and handlers.

use gimli::{EndianSlice, LittleEndian, Reader};

use microscope_core::ImageAddress;

/// Bytes enough for any LSDA header: two encodings, an encoded landing pad
/// base, and two ULEB128 lengths.
pub const LSDA_HEADER_BYTES: usize = 32;

const OMIT: u8 = 0xff;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lsda {
    pub address: ImageAddress,

    /// The start of the FDE's range, which call sites and landing pads are
    /// relative to unless the LSDA names another base.
    pub function_start: ImageAddress,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LsdaError {
    #[error("the LSDA's call-site table ends {0} bytes in")]
    Truncated(usize),
    #[error("the LSDA is malformed: {0}")]
    Malformed(&'static str),
}

impl Lsda {
    /// The landing pads the call sites in `bytes`, read at the LSDA's address,
    /// send exceptions to, sorted and without duplicates.
    pub fn landing_pads(self, bytes: &[u8]) -> Result<Vec<ImageAddress>, LsdaError> {
        let truncated = |_| short_header(bytes);
        let mut reader = EndianSlice::new(bytes, LittleEndian);
        let base_encoding = reader.read_u8().map_err(truncated)?;
        let base = if base_encoding == OMIT {
            self.function_start.get()
        } else {
            let field = self
                .address
                .get()
                .wrapping_add(read_offset(bytes, &reader) as u64);
            encoded(&mut reader, base_encoding, Some(field))
                .map_err(|error| error.unwrap_or_else(|| short_header(bytes)))?
        };

        let type_encoding = reader.read_u8().map_err(truncated)?;
        if type_encoding != OMIT {
            reader.read_uleb128().map_err(truncated)?;
        }

        let call_site_encoding = reader.read_u8().map_err(truncated)?;
        let length = reader.read_uleb128().map_err(truncated)?;
        let header = read_offset(bytes, &reader);
        let end = usize::try_from(length)
            .ok()
            .and_then(|length| length.checked_add(header))
            .ok_or(LsdaError::Malformed("the call-site table is too long"))?;
        let table = bytes.get(..end).ok_or(LsdaError::Truncated(end))?;

        let mut reader = EndianSlice::new(table, LittleEndian);
        reader.skip(header).map_err(truncated)?;
        let entry = |reader: &mut EndianSlice<'_, LittleEndian>| {
            encoded(reader, call_site_encoding, None)
                .map_err(|error| error.unwrap_or(LsdaError::Malformed("a call site is cut short")))
        };

        let mut pads = Vec::new();
        while !reader.is_empty() {
            let _start = entry(&mut reader)?;
            let _length = entry(&mut reader)?;
            let pad = entry(&mut reader)?;
            reader
                .read_uleb128()
                .map_err(|_| LsdaError::Malformed("a call site's action is cut short"))?;
            if pad != 0 {
                pads.push(ImageAddress::new(base.wrapping_add(pad)));
            }
        }

        pads.sort_unstable();
        pads.dedup();
        Ok(pads)
    }
}

const fn short_header(bytes: &[u8]) -> LsdaError {
    if bytes.len() < LSDA_HEADER_BYTES {
        LsdaError::Truncated(LSDA_HEADER_BYTES)
    } else {
        LsdaError::Malformed("the header runs past its end")
    }
}

fn read_offset(bytes: &[u8], reader: &EndianSlice<'_, LittleEndian>) -> usize {
    bytes.len() - reader.len()
}

/// Reads a `DW_EH_PE` encoded value. `field` is the value's own address, for
/// pc-relative values; LSDAs use no other base. `Err(None)` means the value
/// runs past the end of the bytes.
fn encoded(
    reader: &mut EndianSlice<'_, LittleEndian>,
    encoding: u8,
    field: Option<u64>,
) -> Result<u64, Option<LsdaError>> {
    if encoding & 0x80 != 0 {
        return Err(Some(LsdaError::Malformed("an indirect value")));
    }

    let value = match encoding & 0x0f {
        0x00 | 0x04 => reader.read_u64(),
        0x01 => reader.read_uleb128(),
        0x02 => reader.read_u16().map(u64::from),
        0x03 => reader.read_u32().map(u64::from),
        0x09 => reader.read_sleb128().map(i64::cast_unsigned),
        0x0a => reader
            .read_i16()
            .map(|value| i64::from(value).cast_unsigned()),
        0x0b => reader
            .read_i32()
            .map(|value| i64::from(value).cast_unsigned()),
        0x0c => reader.read_i64().map(i64::cast_unsigned),
        _ => return Err(Some(LsdaError::Malformed("an unknown value format"))),
    }
    .map_err(|_| None)?;

    match (encoding & 0x70, field) {
        (0x00, _) => Ok(value),
        (0x10, Some(field)) => Ok(field.wrapping_add(value)),
        _ => Err(Some(LsdaError::Malformed("an unsupported value base"))),
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const START: u64 = 0x1000;

    fn lsda(address: u64) -> Lsda {
        Lsda {
            address: ImageAddress::new(address),
            function_start: ImageAddress::new(START),
        }
    }

    fn pads(addresses: &[u64]) -> Vec<ImageAddress> {
        addresses.iter().copied().map(ImageAddress::new).collect()
    }

    /// GCC's shape: udata4 call sites, a type table, and a site with no pad.
    #[test]
    fn udata4_call_sites_land_relative_to_the_function() {
        let mut bytes = vec![OMIT, 0x9b, 0x0d, 0x03, 39];
        for (start, length, pad, action) in [
            (0x10_u32, 0x5_u32, 0x40_u32, 1_u8),
            (0x20, 0x8, 0, 0),
            (0x30, 0x4, 0x60, 0),
        ] {
            for field in [start, length, pad] {
                bytes.extend(field.to_le_bytes());
            }
            bytes.push(action);
        }
        bytes.extend([0; 16]);

        assert_eq!(
            lsda(0x9000).landing_pads(&bytes),
            Ok(pads(&[0x1040, 0x1060]))
        );
    }

    /// Clang's shape since LLVM 16: ULEB128 call sites, here with multi-byte values.
    #[test]
    fn uleb128_call_sites_are_decoded_whole() {
        let bytes = [
            OMIT, OMIT, 0x01, 6, 0x05, 0x80, 0x01, 0x90, 0x02, 0x00, 0xaa, 0xbb,
        ];
        assert_eq!(
            lsda(0x9000).landing_pads(&bytes),
            Ok(pads(&[START + 0x110]))
        );
    }

    #[test]
    fn a_pc_relative_base_is_relative_to_its_own_field() {
        let mut bytes = vec![0x1b];
        bytes.extend((-0x100_i32).to_le_bytes());
        bytes.extend([OMIT, 0x01, 4, 0x00, 0x04, 0x08, 0x00]);
        assert_eq!(
            lsda(0x9000).landing_pads(&bytes),
            Ok(pads(&[0x9001 - 0x100 + 0x08]))
        );
    }

    #[test]
    fn a_call_site_table_past_the_bytes_asks_for_more() {
        let bytes = [OMIT, OMIT, 0x01, 40, 0x00];
        assert_eq!(
            lsda(0x9000).landing_pads(&bytes),
            Err(LsdaError::Truncated(44))
        );
    }

    #[test]
    fn a_short_header_asks_for_a_whole_one() {
        assert_eq!(
            lsda(0x9000).landing_pads(&[OMIT, OMIT]),
            Err(LsdaError::Truncated(LSDA_HEADER_BYTES))
        );
    }

    #[test]
    fn malformed_tables_are_refused() {
        for bytes in [
            &[OMIT, OMIT, 0x01, 2, 0x00, 0x00][..],
            &[OMIT, OMIT, 0x83, 3, 0x00, 0x00, 0x00][..],
            &[OMIT, OMIT, 0x31, 3, 0x00, 0x00, 0x00, 0x00][..],
            &[OMIT, OMIT, 0x07, 3, 0x00, 0x00, 0x00, 0x00][..],
        ] {
            let mut padded = bytes.to_vec();
            padded.resize(LSDA_HEADER_BYTES, 0);
            assert!(
                matches!(
                    lsda(0x9000).landing_pads(&padded),
                    Err(LsdaError::Malformed(_))
                ),
                "{bytes:?}"
            );
        }
    }

    /// Header bytes a real LSDA could start with, so that most cases reach the
    /// call-site table.
    fn header() -> impl Strategy<Value = Vec<u8>> {
        (
            prop::sample::select(vec![OMIT, 0x00, 0x03, 0x1b]),
            prop::sample::select(vec![OMIT, 0x9b, 0x03]),
            prop::sample::select(vec![0x01, 0x03, 0x0b, 0x1b, 0x04]),
            0_u8..48,
        )
            .prop_map(|(base, types, sites, length)| {
                let mut bytes = vec![base];
                if base != OMIT {
                    bytes.extend([0; 4]);
                }
                bytes.push(types);
                if types != OMIT {
                    bytes.push(0x0d);
                }
                bytes.extend([sites, length]);
                bytes
            })
    }

    proptest! {
        /// The engine reads `LSDA_HEADER_BYTES`, then as many as `Truncated`
        /// asks for. Whatever follows the table must not change the result.
        #[test]
        fn bytes_past_what_is_asked_for_change_nothing(
            head in prop_oneof![header(), Just(Vec::new())],
            tail in proptest::collection::vec(any::<u8>(), 0..96),
        ) {
            let mut memory = head;
            memory.extend_from_slice(&tail);
            let lsda = lsda(0x9000);
            let read = |size: usize| &memory[..size.min(memory.len())];

            let whole = lsda.landing_pads(&memory);
            let staged = match lsda.landing_pads(read(LSDA_HEADER_BYTES)) {
                Err(LsdaError::Truncated(needed)) => {
                    prop_assert!(needed > LSDA_HEADER_BYTES.min(memory.len()));
                    lsda.landing_pads(read(needed))
                }
                parsed => parsed,
            };

            match staged {
                Err(LsdaError::Truncated(needed)) => prop_assert!(needed > memory.len()),
                staged => prop_assert_eq!(staged, whole),
            }
        }
    }
}
