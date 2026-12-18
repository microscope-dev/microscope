//! Integration and LLVM-oracle tests for Phase 3 Mach-O / `AArch64` debuginfo,
//! compact unwind, `N_OSO` debug maps, `.dSYM` bundles, `LC_CODE_SIGNATURE`,
//! and `dyld_shared_cache`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Command;

use microscope_core::{Architecture, ImageAddress, TargetOs};
#[cfg(target_os = "macos")]
use microscope_debuginfo::debug_info::macho::{CS_RUNTIME, parse_code_signature};
use microscope_debuginfo::debug_info::{DebugFileSearch, DebugInfo, load_program_static};
use microscope_debuginfo::unwind::compact;

fn macho_fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("build/test-programs/macho")
}

fn require_fixtures() -> Option<PathBuf> {
    let dir = macho_fixture_dir();
    if dir.join(".macho.stamp").is_file() {
        Some(dir)
    } else {
        None
    }
}

fn load_fixture(path: &Path) -> DebugInfo {
    let data = std::fs::read(path).expect("read Mach-O fixture");
    load_program_static(path, &data, &DebugFileSearch::default()).expect("load Mach-O fixture")
}

fn function_entries(info: &DebugInfo) -> BTreeMap<String, ImageAddress> {
    let mut out = BTreeMap::new();
    for inst in info.image.code_instances() {
        if let Some(func) = info.image.function(inst.function())
            && let Some(range) = inst.ranges().next()
        {
            out.entry(func.name().to_owned()).or_insert(range.start);
        }
    }
    out
}

fn symbol_names(info: &DebugInfo) -> BTreeSet<String> {
    info.image.symbols().map(|s| s.name().to_owned()).collect()
}

fn find_symbol_addr(info: &DebugInfo, name: &str) -> Option<ImageAddress> {
    info.image
        .symbols()
        .find(|s| s.name() == name)
        .map(microscope_debuginfo::Symbol::address)
}

fn source_file_name(info: &DebugInfo, addr: ImageAddress) -> Option<(String, u64)> {
    let loc = info.image.source_location(addr)?;
    let file = info
        .image
        .source_files()
        .iter()
        .find(|f| f.id == loc.file)
        .map(|f| f.path.to_string_lossy().into_owned())?;
    Some((file, loc.line.get()))
}

fn verify_compact_unwind_against_llvm(path: &Path, unwind_oracle: &str) {
    use object::{Object as _, ObjectSection as _, ObjectSegment as _};

    let raw = std::fs::read(path).expect("read binary");
    let slice =
        microscope_debuginfo::debug_info::macho::extract_macho_slice(&raw).expect("macho slice");
    let obj = object::File::parse(slice).expect("parse macho");
    let Some(section) = obj.section_by_name("__unwind_info") else {
        return;
    };
    let cu_bytes = section.data().expect("__unwind_info data");
    let text_base = obj
        .segments()
        .find(|s| s.name().ok().flatten() == Some("__TEXT"))
        .map_or(0x1_0000_0000, |s| s.address());

    // Parse every `[N]: function offset=0x..., encoding[...]=0x...` entry from llvm-objdump.
    let mut checked = 0usize;
    for line in unwind_oracle.lines() {
        let Some(off_pos) = line.find("function offset=0x") else {
            continue;
        };
        let Some(enc_pos) = line.find("encoding") else {
            continue;
        };
        let off_hex = &line[off_pos + "function offset=0x".len()..];
        let off_str = off_hex.split([',', ' ']).next().unwrap_or_default();
        let Some(eq_pos) = line[enc_pos..].find("=0x") else {
            continue;
        };
        let enc_hex = &line[enc_pos + eq_pos + 3..];
        let enc_str = enc_hex.split([',', ' ', '\t']).next().unwrap_or_default();
        let (Ok(offset), Ok(expected_encoding)) = (
            u64::from_str_radix(off_str, 16),
            u32::from_str_radix(enc_str, 16),
        ) else {
            continue;
        };
        let addr = ImageAddress::new(text_base + offset);
        let entry = compact::lookup(cu_bytes, text_base, addr).unwrap_or_else(|| {
            panic!(
                "{}: compact::lookup missed function offset {offset:#x}",
                path.display()
            )
        });
        assert_eq!(
            entry.encoding,
            expected_encoding,
            "{}: compact unwind encoding mismatch at {offset:#x}",
            path.display()
        );
        checked += 1;
    }
    assert!(
        checked > 0,
        "{}: expected at least 1 compact unwind oracle entry",
        path.display()
    );
}

#[test]
fn cross_platform_zig_go_and_fat_macho_fixtures_load_and_match_llvm_oracles() {
    let Some(dir) = require_fixtures() else {
        return;
    };

    // 1. Zig C arm64 O0 & O2
    for name in ["zig-c-o0", "zig-c-o2"] {
        let path = dir.join(name);
        let info = load_fixture(&path);
        assert_eq!(info.image.target().architecture, Architecture::Aarch64);
        assert_eq!(info.image.target().os, TargetOs::Macos);
        let syms = symbol_names(&info);
        assert!(syms.contains("leaf_sum"), "{name}: missing leaf_sum");
        assert!(
            syms.contains("middle_compute"),
            "{name}: missing middle_compute"
        );
        assert!(syms.contains("main"), "{name}: missing main");
        assert!(find_symbol_addr(&info, "leaf_sum").is_some());

        let unwind_oracle =
            std::fs::read_to_string(dir.join(format!("{name}.unwind.txt"))).expect("unwind oracle");
        verify_compact_unwind_against_llvm(&path, &unwind_oracle);
    }

    // 2. Universal / fat Mach-O selects arm64 slice automatically
    let fat_path = dir.join("fat-universal");
    let fat_info = load_fixture(&fat_path);
    assert_eq!(fat_info.image.target().architecture, Architecture::Aarch64);
    assert_eq!(fat_info.image.target().os, TargetOs::Macos);
    assert!(symbol_names(&fat_info).contains("leaf_sum"));

    // 3. Go Mach-O arm64 (both compressed __zdebug_* and uncompressed __debug_*)
    for name in ["go-arm64", "go-arm64-uncompressed"] {
        let path = dir.join(name);
        let info = load_fixture(&path);
        assert_eq!(info.image.target().architecture, Architecture::Aarch64);
        assert_eq!(info.image.target().os, TargetOs::Macos);
        let entries = function_entries(&info);
        let leaf_addr = entries
            .get("main.leafCompute")
            .copied()
            .unwrap_or_else(|| panic!("{name}: missing main.leafCompute in DWARF/gopclntab"));
        assert!(
            entries.contains_key("main.middleStep"),
            "{name}: missing main.middleStep"
        );
        let (file, line) = source_file_name(&info, leaf_addr)
            .unwrap_or_else(|| panic!("{name}: missing source line for main.leafCompute"));
        assert!(
            file.ends_with("sample.go") && line > 0,
            "{name}: unexpected source location {file}:{line}"
        );
    }

    let go_dwarf =
        std::fs::read_to_string(dir.join("go-arm64-uncompressed.dwarfdump.txt")).expect("oracle");
    assert!(go_dwarf.contains("main.leafCompute"));
    assert!(go_dwarf.contains("sample.go"));
}

#[cfg(target_os = "macos")]
#[test]
#[allow(clippy::too_many_lines)]
fn darwin_noso_debug_map_matches_dsym_for_clang_and_rust() {
    let Some(dir) = require_fixtures() else {
        return;
    };

    // 1. Clang C O0 & O2: N_OSO debug map vs .dSYM bundle equivalence + LLVM oracles
    for base in ["clang-c-o0", "clang-c-o2"] {
        let oso_info = load_fixture(&dir.join(base));
        let dsym_path = dir.join(format!("{base}-dsym"));
        let dsym_info = load_fixture(&dsym_path);

        let unwind_oracle =
            std::fs::read_to_string(dir.join(format!("{base}-dsym.unwind.txt"))).expect("oracle");
        verify_compact_unwind_against_llvm(&dsym_path, &unwind_oracle);

        let oso_entries = function_entries(&oso_info);
        let dsym_entries = function_entries(&dsym_info);
        assert_eq!(
            oso_entries, dsym_entries,
            "{base}: N_OSO and .dSYM function maps differ"
        );
        for expected in ["leaf_sum", "middle_compute", "main"] {
            let addr = oso_entries
                .get(expected)
                .copied()
                .unwrap_or_else(|| panic!("{base}: missing function {expected}"));
            let oso_line = source_file_name(&oso_info, addr);
            let dsym_line = source_file_name(&dsym_info, addr);
            assert_eq!(
                oso_line, dsym_line,
                "{base}:{expected}: source location mismatch between N_OSO and .dSYM"
            );

            // Verify llvm-symbolizer parity on the .dSYM binary.
            let addr_hex = format!("{:#x}", addr.get());
            if let Ok(output) = Command::new("llvm-symbolizer")
                .args([
                    "--no-inlines",
                    &format!("--obj={}", dsym_path.display()),
                    &addr_hex,
                ])
                .output()
                && output.status.success()
            {
                let text = String::from_utf8_lossy(&output.stdout);
                let mut lines = text.lines();
                let llvm_fn = lines.next().unwrap_or_default().trim();
                let llvm_loc = lines.next().unwrap_or_default().trim();
                assert_eq!(
                    llvm_fn, expected,
                    "{base}: llvm-symbolizer name mismatch at {addr_hex}"
                );
                if let Some((_, our_line)) = dsym_line {
                    assert!(
                        llvm_loc.contains(&format!(":{our_line}")),
                        "{base}:{expected}: llvm-symbolizer {llvm_loc:?} vs our line {our_line}"
                    );
                }
            }
        }

        // Verify types (struct Point) match between N_OSO and .dSYM.
        assert!(
            !oso_info.image.types_named("Point").is_empty(),
            "{base}: N_OSO missing type Point"
        );
        assert_eq!(
            oso_info.image.types_named("Point").len(),
            dsym_info.image.types_named("Point").len(),
            "{base}: N_OSO vs .dSYM type count for Point"
        );
    }

    // 2. Clang C++: leading-'_' stripping + C++ demangling
    let cpp_info = load_fixture(&dir.join("clang-cpp-o0"));
    let cpp_names: BTreeSet<String> = cpp_info
        .image
        .functions()
        .map(|f| f.name().to_owned())
        .collect();
    assert!(
        cpp_names.iter().any(|f| f.contains("combine")),
        "missing combine in C++ functions: {cpp_names:?}"
    );
    let cpp_syms = symbol_names(&cpp_info);
    assert!(
        cpp_syms.iter().any(|s| {
            microscope_core::demangle::demangle(s).is_some_and(|d| d.contains("demo::combine"))
        }),
        "expected demangled demo::combine from Mach-O symbol table"
    );

    // 3. Rust with .rlib archive member: N_OSO debug map vs .dSYM equivalence
    let rust_oso = load_fixture(&dir.join("rust-oso"));
    let rust_dsym_path = dir.join("rust-dsym");
    let rust_dsym = load_fixture(&rust_dsym_path);
    let rust_unwind_oracle =
        std::fs::read_to_string(dir.join("rust-dsym.unwind.txt")).expect("rust unwind oracle");
    verify_compact_unwind_against_llvm(&rust_dsym_path, &rust_unwind_oracle);

    let rust_oso_entries = function_entries(&rust_oso);
    let rust_dsym_entries = function_entries(&rust_dsym);
    for needle in ["leaf_eval", "middle_eval", "helper_scale"] {
        let (oso_name, oso_addr) = rust_oso_entries
            .iter()
            .find(|(name, _)| name.contains(needle))
            .unwrap_or_else(|| panic!("rust-oso missing function containing {needle}"));
        let (dsym_name, dsym_addr) = rust_dsym_entries
            .iter()
            .find(|(name, _)| name.contains(needle))
            .unwrap_or_else(|| panic!("rust-dsym missing function containing {needle}"));
        assert_eq!(oso_name, dsym_name, "rust {needle} name");
        assert_eq!(oso_addr, dsym_addr, "rust {needle} entry address");
        assert_eq!(
            source_file_name(&rust_oso, *oso_addr),
            source_file_name(&rust_dsym, *dsym_addr),
            "rust {needle} line mismatch between N_OSO (.rlib) and .dSYM"
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_code_signature_flags_and_entitlements_parse_accurately() {
    let Some(dir) = require_fixtures() else {
        return;
    };

    let plain = parse_code_signature(&std::fs::read(dir.join("signed-plain")).unwrap())
        .expect("signed-plain code signature");
    assert_eq!(plain.flags & CS_RUNTIME, 0);
    assert!(!plain.has_get_task_allow);
    assert!(!plain.has_cs_debugger);
    assert!(!plain.is_platform_binary);

    let hardened = parse_code_signature(&std::fs::read(dir.join("signed-hardened")).unwrap())
        .expect("signed-hardened code signature");
    assert_ne!(hardened.flags & CS_RUNTIME, 0);
    assert!(!hardened.has_get_task_allow);
    assert!(!hardened.is_platform_binary);

    let gta = parse_code_signature(&std::fs::read(dir.join("signed-get-task-allow")).unwrap())
        .expect("signed-get-task-allow code signature");
    assert_ne!(gta.flags & CS_RUNTIME, 0);
    assert!(gta.has_get_task_allow);
    assert!(!gta.is_platform_binary);

    let dbg = parse_code_signature(&std::fs::read(dir.join("signed-debugger")).unwrap())
        .expect("signed-debugger code signature");
    assert!(dbg.has_cs_debugger);
    assert!(!dbg.is_platform_binary);
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_system_dyld_shared_cache_opens_and_loads_libsystem_kernel() {
    use microscope_core::ModuleImageId;
    use microscope_debuginfo::debug_info::dyld_cache::SharedCache;

    let Some(cache) = SharedCache::open_system() else {
        return;
    };
    let kernel = cache
        .load_image(
            "/usr/lib/system/libsystem_kernel.dylib",
            ModuleImageId::new(1),
        )
        .expect("load libsystem_kernel.dylib from system dyld shared cache");
    assert_eq!(kernel.image.target().architecture, Architecture::Aarch64);
    assert_eq!(kernel.image.target().os, TargetOs::Macos);
    let syms = symbol_names(&kernel);
    assert!(
        syms.contains("mach_msg_trap")
            || syms.contains("mach_msg2_trap")
            || syms.contains("getpid")
            || syms.contains("__open"),
        "expected standard libsystem_kernel symbols, got {} symbols",
        syms.len()
    );
}
