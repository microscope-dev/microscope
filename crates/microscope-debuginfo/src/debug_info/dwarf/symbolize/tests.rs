use std::path::PathBuf;

use super::*;
use crate::debug_info::DebugFileSearch;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("workspace root")
        .join("build/test-programs")
        .join(name)
}

fn search(dirs: &[&str]) -> DebugFileSearch {
    DebugFileSearch::new(&microscope_core::DebugFileOptions {
        directories: dirs.iter().map(|dir| fixture(dir)).collect(),
        ..microscope_core::DebugFileOptions::default()
    })
}

#[test]
fn lazy_symbolization_matches_full_image_across_fixtures() {
    let cases: &[(&str, &[&str])] = &[
        ("variables-cpp-clang-o2", &[]),
        ("basic-split-dwarf", &[]),
        ("dwz/gcc-o2/split/shapes", &["dwz/gcc-o2/debug-root"]),
        ("dwz/clang-o2/dwz/shapes", &[]),
        ("callers-go-stripped", &[]),
        ("assembly-after-code", &[]),
        ("split/basic-build-id", &["split/debug-root"]),
    ];

    for &(name, dirs) in cases {
        let path = fixture(name);
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let search = search(dirs);
        let full = super::super::load_bytes(&path, &bytes, ModuleImageId::new(0), &search)
            .expect("full load");
        let (profile, _) =
            super::super::load_profile_bytes(&path, &bytes, ModuleImageId::new(0), &search)
                .expect("profile load");

        let obj = parse_object(&bytes).expect("parse ELF");
        let ranges = super::super::super::elf::executable_ranges(&obj);
        let mut pcs = Vec::new();
        for range in &ranges {
            let len = range.end.get().saturating_sub(range.start.get());
            let step = (len / 32).max(1);
            let mut addr = range.start.get();
            while addr < range.end.get() && pcs.len() < 128 {
                pcs.push(ImageAddress::new(addr));
                addr = addr.saturating_add(step);
            }
        }
        // Also include function symbol starts and interior offsets (+1, +4).
        for sym in full.image.symbols() {
            if sym.kind() == SymbolKind::Function && sym.extent().is_some() && pcs.len() < 256 {
                pcs.push(sym.address());
                if let Some(ext) = sym.extent()
                    && ext.range.end.get() > sym.address().get() + 4
                {
                    pcs.push(ImageAddress::new(sym.address().get() + 4));
                }
            }
        }
        pcs.sort_unstable();
        pcs.dedup();
        assert!(!pcs.is_empty(), "{name}: no executable PCs");

        // Without a cache, so the lazy path runs instead of reading the full image back.
        let lazy_with_existing =
            symbolize_bytes_with_cache(&path, &bytes, &pcs, Some(&profile.image), &search, None)
                .expect("lazy with existing");
        let lazy_standalone = symbolize_bytes_with_cache(&path, &bytes, &pcs, None, &search, None)
            .expect("lazy standalone");

        for &pc in &pcs {
            let expected = crate::profiler::symbolize_lines(&full.image, pc);
            let got_existing = lazy_with_existing
                .lines
                .get(&pc)
                .cloned()
                .unwrap_or_default();
            let got_standalone = lazy_standalone.lines.get(&pc).cloned().unwrap_or_default();
            assert_eq!(
                got_existing, expected,
                "{name} (with existing) mismatch at {pc:?}"
            );
            assert_eq!(
                got_standalone, expected,
                "{name} (standalone) mismatch at {pc:?}"
            );
        }
    }
}

#[test]
fn cu_header_filter_handles_raw_sec_offset_ranges_in_dwarf4_and_dwarf5() {
    use gimli::write::{
        Address, AttributeValue, Dwarf, EndianVec, LineProgram, Range, RangeList, Sections, Unit,
    };
    use gimli::{Encoding, Format, LittleEndian};

    for version in [4u16, 5u16] {
        let encoding = Encoding {
            format: Format::Dwarf32,
            version,
            address_size: 8,
        };
        let mut dwarf = Dwarf::new();
        let cu = dwarf.units.add(Unit::new(encoding, LineProgram::none()));
        let unit = dwarf.units.get_mut(cu);
        let ranges = unit.ranges.add(RangeList(vec![Range::StartLength {
            begin: Address::Constant(0x4000),
            length: 0x100,
        }]));
        let root = unit.root();
        unit.get_mut(root)
            .set(gimli::DW_AT_ranges, AttributeValue::RangeListRef(ranges));

        let mut sections = Sections::new(EndianVec::new(LittleEndian));
        dwarf.write(&mut sections).expect("write DWARF");
        let read_sections = gimli::DwarfSections::load(|id| {
            Ok::<_, gimli::Error>(
                sections
                    .get(id)
                    .map_or_else(Vec::new, |sec| sec.slice().to_vec()),
            )
        })
        .expect("load sections");
        let read_dwarf =
            read_sections.borrow(|sec| EndianSlice::new(sec.as_slice(), RunTimeEndian::Little));
        let mut units = read_dwarf.units();
        let header = units.next().expect("header").expect("one unit");

        assert!(
            cu_header_matches_pcs(&read_dwarf, &header, &[ImageAddress::new(0x4050)])
                .expect("hot pc"),
            "DWARF v{version}: hot PC inside DW_AT_ranges must match"
        );
        assert!(
            !cu_header_matches_pcs(&read_dwarf, &header, &[ImageAddress::new(0x9000)])
                .expect("cold pc"),
            "DWARF v{version}: cold PC outside DW_AT_ranges must NOT match"
        );
    }

    // A code-less CU (has DW_AT_stmt_list and child DIEs, but no DW_AT_ranges
    // or DW_AT_low_pc/DW_AT_high_pc — common in ThinLTO/Rust) must NOT match wave 0.
    let encoding = Encoding {
        format: Format::Dwarf32,
        version: 5,
        address_size: 8,
    };
    let mut dwarf = Dwarf::new();
    let cu = dwarf.units.add(Unit::new(encoding, LineProgram::none()));
    let unit = dwarf.units.get_mut(cu);
    let root = unit.root();
    unit.get_mut(root)
        .set(gimli::DW_AT_stmt_list, AttributeValue::LineProgramRef);
    let child = unit.add(root, gimli::DW_TAG_subprogram);
    unit.get_mut(child).set(
        gimli::DW_AT_name,
        AttributeValue::String(b"abstract_only".to_vec()),
    );
    let mut sections = Sections::new(EndianVec::new(LittleEndian));
    dwarf.write(&mut sections).expect("write DWARF");
    let read_sections = gimli::DwarfSections::load(|id| {
        Ok::<_, gimli::Error>(
            sections
                .get(id)
                .map_or_else(Vec::new, |sec| sec.slice().to_vec()),
        )
    })
    .expect("load sections");
    let read_dwarf =
        read_sections.borrow(|sec| EndianSlice::new(sec.as_slice(), RunTimeEndian::Little));
    let mut units = read_dwarf.units();
    let header = units.next().expect("header").expect("one unit");
    assert!(
        !cu_header_matches_pcs(&read_dwarf, &header, &[ImageAddress::new(0x4050)])
            .expect("codeless cu"),
        "code-less ThinLTO CU must not match wave 0"
    );
}

#[test]
fn lazy_symbol_cache_hits_merges_partial_misses_and_respects_no_cache() {
    let path = fixture("profile-stacks-gcc-o0");
    let bytes = std::fs::read(&path).expect("fixture");
    let s = search(&[]);
    let full =
        super::super::load_bytes(&path, &bytes, ModuleImageId::new(0), &s).expect("full image");

    let mut pcs = Vec::new();
    for symbol in full.image.symbols() {
        if let Some(extent) = symbol.extent() {
            pcs.push(extent.range.start);
        }
    }
    pcs.sort_unstable();
    pcs.dedup();
    assert!(pcs.len() >= 4, "fixture must have at least 4 symbols");
    let first_half = &pcs[..2];
    let all_four = &pcs[..4];

    let dir =
        std::env::temp_dir().join(format!("microscope-lazy-sym-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cache =
        crate::cache::ImageCache::open(&dir, crate::cache::DEFAULT_CAPACITY).expect("cache");

    // None (--no-cache) neither reads nor writes cache files.
    let uncached =
        symbolize_bytes_with_cache(&path, &bytes, first_half, None, &s, None).expect("uncached");
    assert!(
        std::fs::read_dir(&dir).expect("dir").next().is_none(),
        "--no-cache must not write symbol cache files"
    );

    // Cold miss populates the `.symbols` cache file.
    let cold = symbolize_bytes_with_cache(&path, &bytes, first_half, None, &s, Some(&cache))
        .expect("cold");
    assert_eq!(cold.lines, uncached.lines);
    let files: Vec<String> = std::fs::read_dir(&dir)
        .expect("dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(files.len(), 1);
    assert!(
        files[0].ends_with(".symbols"),
        "expected .symbols file: {files:?}"
    );

    // Warm hit returns exact cached results.
    let warm = symbolize_bytes_with_cache(&path, &bytes, first_half, None, &s, Some(&cache))
        .expect("warm");
    assert_eq!(warm.lines, cold.lines);

    // Partial hit merges cached PCs with newly symbolized PCs and updates the cache.
    let partial = symbolize_bytes_with_cache(&path, &bytes, all_four, None, &s, Some(&cache))
        .expect("partial");
    let expected_all =
        symbolize_bytes_with_cache(&path, &bytes, all_four, None, &s, None).expect("expected all");
    assert_eq!(partial.lines, expected_all.lines);

    let digest = twox_hash::XxHash3_128::oneshot(&bytes).to_le_bytes();
    let key = symbol_cache_key(
        &path,
        &digest,
        None,
        None,
        &super::super::Supplementary::None,
    );
    let stored = cache.get_symbols(key).expect("updated cache");
    for &pc in all_four {
        assert!(stored.get(pc).is_some(), "missing merged pc {pc:?}");
    }

    // Interval caching: symbolizing just the first byte of `main` caches every
    // subsequent instruction address in `main` with 100% parity to ModuleImage::locate.
    let main_ext = full
        .image
        .symbols()
        .find(|sym| sym.name() == "main")
        .and_then(crate::image::symbols::Symbol::extent)
        .expect("main extent");
    assert!(main_ext.range.end.get() > main_ext.range.start.get() + 8);
    let _ = symbolize_bytes_with_cache(
        &path,
        &bytes,
        &[main_ext.range.start],
        None,
        &s,
        Some(&cache),
    )
    .expect("populate main intervals");
    let after_main = cache.get_symbols(key).expect("cache with main intervals");
    for offset in 0..(main_ext.range.end.get() - main_ext.range.start.get()).min(64) {
        let pc = ImageAddress::new(main_ext.range.start.get() + offset);
        let cached = after_main
            .get(pc)
            .unwrap_or_else(|| panic!("expected interval hit at main+{offset:#x}"));
        let expected = crate::profiler::symbolize_lines(&full.image, pc);
        assert_eq!(
            cached,
            expected.as_slice(),
            "interval cache mismatch at main+{offset:#x}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lazy_symbolize_skips_unwind_load_when_dwarf_covers_pcs() {
    let path = fixture("profile-stacks-gcc-o0");
    let bytes = std::fs::read(&path).expect("fixture");
    let s = search(&[]);
    let full =
        super::super::load_bytes(&path, &bytes, ModuleImageId::new(0), &s).expect("full image");

    // Pick PCs inside real DWARF-described functions (e.g. `main`).
    let pcs: Vec<ImageAddress> = full
        .image
        .symbols()
        .filter(|sym| sym.name() == "main")
        .filter_map(|sym| sym.extent().map(|ext| ext.range.start))
        .collect();
    assert!(!pcs.is_empty(), "fixture should contain main");

    let before = TEST_LAZY_UNWIND_LOADS.with(std::cell::Cell::get);
    let symbolized =
        symbolize_bytes_with_cache(&path, &bytes, &pcs, None, &s, None).expect("symbolize");
    let after = TEST_LAZY_UNWIND_LOADS.with(std::cell::Cell::get);
    assert_eq!(
        after, before,
        "DWARF-covered PCs must not trigger eager load_unwind_info"
    );
    assert!(
        symbolized
            .lines
            .get(&pcs[0])
            .is_some_and(|lines| lines.iter().any(|l| l.function() == "main"))
    );
}

#[test]
fn symbolize_file_matches_symbolize_bytes_and_shares_cache() {
    let path = fixture("profile-stacks-gcc-o0");
    let bytes = std::fs::read(&path).expect("fixture");
    let (file, len) = super::super::super::elf_file::open_checked(&path).expect("open");
    let digest = super::super::super::elf_file::streaming_digest(&file, len).expect("digest");
    let s = search(&[]);
    let full =
        super::super::load_bytes(&path, &bytes, ModuleImageId::new(0), &s).expect("full image");

    let pcs: Vec<ImageAddress> = full
        .image
        .symbols()
        .filter_map(|sym| sym.extent().map(|ext| ext.range.start))
        .take(8)
        .collect();
    assert!(!pcs.is_empty());

    let from_bytes =
        symbolize_bytes_with_cache(&path, &bytes, &pcs, None, &s, None).expect("bytes");
    let from_file = symbolize_source_with_cache(
        &path,
        ElfSource::File(&file, len),
        Some(digest),
        &pcs,
        None,
        &s,
        None,
    )
    .expect("file");
    assert_eq!(from_file.lines, from_bytes.lines);
    assert_eq!(from_file.incomplete, from_bytes.incomplete);

    // Cache populated via `symbolize_file` hits cleanly via `symbolize_bytes` and vice versa.
    let dir = std::env::temp_dir().join(format!(
        "microscope-symfile-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let _ = std::fs::create_dir_all(&dir);
    let cache = crate::cache::ImageCache::open(&dir, 64 << 20).expect("open cache");
    let warm_file = symbolize_source_with_cache(
        &path,
        ElfSource::File(&file, len),
        Some(digest),
        &pcs,
        None,
        &s,
        Some(&cache),
    )
    .expect("populate via file");
    let warm_bytes =
        symbolize_bytes_with_cache(&path, &bytes, &pcs, None, &s, Some(&cache)).expect("hit");
    assert_eq!(warm_file.lines, warm_bytes.lines);
    let _ = std::fs::remove_dir_all(&dir);
}
