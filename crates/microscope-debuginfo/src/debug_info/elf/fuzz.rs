use super::*;

#[allow(
    clippy::expect_used,
    reason = "a fuzz harness reports a bug by panicking"
)]
pub(in crate::debug_info) fn fuzz(data: &[u8]) {
    let (bytes, unwind) = if data.starts_with(b"\x7fELF") {
        (data.to_vec(), Vec::new())
    } else {
        fuzz_object(data)
    };

    let Ok(object) = object::File::parse(bytes.as_slice()) else {
        return;
    };

    let table = load_symbols(&object, None, &unwind);
    let sections = image_sections(&object, is_code);
    let storage_sections = image_sections(&object, holds_storage);

    for (index, symbol) in table.symbols.iter().enumerate() {
        assert_eq!(
            symbol.id,
            SymbolId::new(u32::try_from(index).expect("count"))
        );
        let _ = microscope_core::demangle::demangle(&symbol.name);

        if let Some(storage) = symbol.storage {
            assert_eq!(symbol.kind, SymbolKind::Data);
            assert_eq!(storage.start, symbol.address);
            assert!(storage.start <= storage.end);
            assert!(storage_sections.iter().any(|section| {
                section.start <= storage.start.get() && storage.end.get() <= section.end
            }));
        }

        let Some(extent) = symbol.extent else {
            continue;
        };

        assert!(
            matches!(
                symbol.kind,
                SymbolKind::Function | SymbolKind::IndirectFunction
            ) || symbol.role == microscope_core::CodeRole::Outermost
        );
        assert_eq!(extent.range.start, symbol.address);
        assert!(extent.range.start < extent.range.end);
        assert!(sections.iter().any(|section| {
            section.start <= extent.range.start.get() && extent.range.end.get() <= section.end
        }));
    }

    assert!(
        table.symbols.windows(2).all(|pair| {
            matches!(pair, [first, second] if {
                let left = (first.address, &first.name);
                let right = (second.address, &second.name);
                left < right || (left == right && first.name.contains(char::REPLACEMENT_CHARACTER))
            })
        }),
        "the catalog is ordered and only lossily spelled names repeat"
    );

    let symbols = table.symbols.clone();
    let image = crate::ModuleImage::new(
        std::path::PathBuf::from("/fuzz"),
        microscope_core::TargetDescription {
            architecture: microscope_core::Architecture::X86_64,
            byte_order: microscope_core::ByteOrder::Little,
            pointer_width: microscope_core::PointerWidth::Bits64,
        },
        AddressRange {
            start: ImageAddress::new(0),
            end: ImageAddress::new(u64::MAX),
        },
        crate::model::ModuleMetadata {
            symbols: table.symbols,
            symbol_sources: table.sources,
            got_slots: table.got_slots,
            sections: load_sections(&object),
            thread_local_storage: has_thread_local_storage(&object),
            thread_locals: load_thread_locals(&object),
            ..crate::model::ModuleMetadata::default()
        },
    );

    fuzz_lookups(&image, &symbols, data);
}

#[allow(
    clippy::expect_used,
    reason = "a fuzz harness reports a bug by panicking"
)]
fn fuzz_lookups(image: &crate::ModuleImage, symbols: &[SymbolInfo], data: &[u8]) {
    let probes = symbols
        .iter()
        .filter_map(|symbol| symbol.extent)
        .flat_map(|extent| {
            let (start, end) = (extent.range.start.get(), extent.range.end.get());
            [start, end - 1, end, start.wrapping_sub(1)]
        })
        .chain(
            data.as_chunks::<8>()
                .0
                .iter()
                .take(64)
                .map(|chunk| u64::from_le_bytes(*chunk) % 0x200),
        );

    for address in probes {
        let address = ImageAddress::new(address);
        let containing = symbols
            .iter()
            .filter(|symbol| {
                symbol
                    .extent
                    .is_some_and(|extent| extent.range.contains(address))
            })
            .collect::<Vec<_>>();

        assert_description(image, symbols, address);
        let Some(found) = image.symbolize(address) else {
            assert!(containing.is_empty(), "an extent contains {address:#x}");
            continue;
        };

        let found = image
            .symbol(found.symbol)
            .expect("found symbols are cataloged");
        let extent = found.extent().expect("found symbols name code");
        assert!(extent.range.contains(address));

        for other in containing {
            let other = other.extent.expect("containing");
            assert!(
                (extent.provenance, std::cmp::Reverse(extent.range.start))
                    <= (other.provenance, std::cmp::Reverse(other.range.start)),
                "{found:?} outranks {other:?} at {address:#x}"
            );
        }
    }
}

#[allow(
    clippy::expect_used,
    reason = "a fuzz harness reports a bug by panicking"
)]
fn assert_description(image: &crate::ModuleImage, symbols: &[SymbolInfo], address: ImageAddress) {
    let description = image.describe(address);
    assert_eq!(description.address, address);
    if let Some(section) = &description.section {
        let info = image.section(section.section).expect("cataloged section");
        assert!(info.range.contains(address));
        assert_eq!(section.offset, address.get() - info.range.start.get());
    } else {
        assert!(
            image
                .sections()
                .iter()
                .all(|section| !section.range.contains(address))
        );
    }

    let code = image.symbolize(address);
    let names = |symbol: &SymbolInfo| {
        symbol.storage.is_some_and(|storage| {
            storage.contains(address) || (storage.is_empty() && storage.start == address)
        })
    };

    match &description.symbol {
        Some(symbol) if code.is_none() => {
            let symbol = image.symbol(symbol.symbol).expect("cataloged symbol");
            assert!(names(&symbol.info()));
        }
        Some(symbol) => assert_eq!(Some(symbol), code.as_ref()),
        None => assert!(code.is_none() && !symbols.iter().any(names)),
    }
}

#[expect(
    clippy::indexing_slicing,
    reason = "a fuzz harness reports a bug by panicking"
)]
pub(super) fn fuzz_object(data: &[u8]) -> (Vec<u8>, Vec<AddressRange<ImageAddress>>) {
    use object::write;

    const NAMES: [&[u8]; 8] = [
        b"a",
        b"b",
        b"_a",
        b"__b",
        b"main",
        b"_ZN3foo3barEv",
        b"\xffa",
        b"\xfea",
    ];
    let mut object = write::Object::new(
        object::BinaryFormat::Elf,
        object::Architecture::X86_64,
        object::Endianness::Little,
    );
    let text = object.add_section(Vec::new(), b".text".to_vec(), object::SectionKind::Text);
    let data_section = object.add_section(Vec::new(), b".data".to_vec(), object::SectionKind::Data);
    let text_size = usize::from(data.first().copied().unwrap_or(0)) * 2;
    object.append_section_data(text, &vec![0xcc; text_size], 1);
    object.append_section_data(data_section, &[0; 16], 1);

    let mut unwind = Vec::new();

    for record in data.get(1..).unwrap_or_default().as_chunks::<6>().0 {
        let value = u64::from(u16::from_le_bytes([record[2], record[3]]) % 0x200);
        let size = u64::from(record[4]) % 0x40;

        if record[0] & 0x80 != 0 {
            if let Some(end) = value.checked_add(size) {
                unwind.push(AddressRange {
                    start: ImageAddress::new(value),
                    end: ImageAddress::new(end),
                });
            }

            continue;
        }

        let st_type = [
            elf::STT_FUNC,
            elf::STT_GNU_IFUNC,
            elf::STT_OBJECT,
            elf::STT_NOTYPE,
            elf::STT_TLS,
        ][usize::from(record[1] % 5)];
        let st_bind =
            [elf::STB_GLOBAL, elf::STB_WEAK, elf::STB_LOCAL][usize::from(record[1] / 5 % 3)];
        let section = match record[0] % 4 {
            0 | 1 => write::SymbolSection::Section(text),
            2 => write::SymbolSection::Section(data_section),
            _ => write::SymbolSection::Absolute,
        };

        object.add_symbol(write::Symbol {
            name: NAMES[usize::from(record[5]) % NAMES.len()].to_vec(),
            value,
            size: if record[0] & 0x40 != 0 {
                u64::MAX - size
            } else {
                size
            },
            kind: object::SymbolKind::Unknown,
            scope: if st_bind == elf::STB_LOCAL {
                object::SymbolScope::Compilation
            } else {
                object::SymbolScope::Dynamic
            },
            weak: st_bind == elf::STB_WEAK,
            section,
            flags: object::SymbolFlags::Elf {
                st_info: (st_bind << 4) | st_type,
                st_other: 0,
            },
        });
    }

    (object.write().unwrap_or_default(), unwind)
}
