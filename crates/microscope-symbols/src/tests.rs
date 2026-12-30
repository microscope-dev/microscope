#[cfg(target_os = "linux")]
use std::process::Command;

use proptest::prelude::*;

#[cfg(target_os = "linux")]
use super::extract_build_id;
use super::{
    BuildId, ParseBudget, SymbolError, SymbolIndex, demangle_symbol, is_public_system_path,
    parse_elf, strip_to_debug_elf,
};

#[test]
fn build_id_validation_and_roundtrip() {
    let valid = BuildId::parse("AbCdEf0123456789").unwrap();
    assert_eq!(valid.as_str(), "abcdef0123456789");
    let bytes = valid.to_bytes();
    assert_eq!(bytes, [0xab, 0xcd, 0xef, 0x01, 0x23, 0x45, 0x67, 0x89]);
    assert_eq!(BuildId::from_bytes(&bytes).unwrap(), valid);

    for bad in ["", "a", "abc", "zzzz", "01 23", &"a".repeat(130)] {
        assert!(matches!(
            BuildId::parse(bad),
            Err(SymbolError::InvalidBuildId)
        ));
    }
}

#[test]
fn public_system_paths_classify_correctly() {
    assert!(is_public_system_path("/usr/lib/x86_64-linux-gnu/libc.so.6"));
    assert!(is_public_system_path("/lib64/ld-linux-x86-64.so.2"));
    assert!(is_public_system_path("/nix/store/abc-glibc/lib/libc.so.6"));
    assert!(!is_public_system_path("/srv/app/checkout-api"));
    assert!(!is_public_system_path("/home/dev/target/release/server"));
    assert!(!is_public_system_path("relative/lib/foo.so"));
    assert!(!is_public_system_path("[vdso]"));
}

#[test]
fn demangling_covers_rust_cpp_and_plain() {
    assert_eq!(
        demangle_symbol("_RNvCsdHzz05DFzbQ_5crash9crash_now"),
        "crash::crash_now"
    );
    assert_eq!(
        demangle_symbol("_ZNSt6thread6detachEv"),
        "std::thread::detach()"
    );
    assert_eq!(demangle_symbol("plain_c_function"), "plain_c_function");
}

#[cfg(target_os = "linux")]
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end fixture compiling C with inlining, verifying DWARF file/line/inline metadata, and testing strip_to_debug_elf"
)]
fn compiled_c_fixture_with_inline_and_strip_to_debug() {
    let cc = ["cc", "gcc", "clang"].into_iter().find(|bin| {
        Command::new(bin)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    });
    let cc = cc.expect("the dev shell provides a C compiler");

    let dir = std::env::temp_dir().join(format!(
        "microscope-sym-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("fixture.c");
    let bin = dir.join("fixture");
    std::fs::write(
        &src,
        r"
static inline __attribute__((always_inline)) int inner_work(volatile int *p) {
    int sum = 0;
    for (int i = 0; i < 64; i++) {
        sum += (*p) + i;
    }
    return sum;
}

__attribute__((noinline)) int outer_work(volatile int *p) {
    return inner_work(p) + 1;
}

int main(void) {
    volatile int x = 7;
    return outer_work(&x) & 1;
}
",
    )
    .unwrap();

    let status = Command::new(cc)
        .args(["-O2", "-g", "-Wl,--build-id=sha1", "-o"])
        .arg(&bin)
        .arg(&src)
        .status()
        .unwrap();
    assert!(status.success(), "failed to compile C fixture");

    let elf_bytes = std::fs::read(&bin).unwrap();
    let bid = extract_build_id(&elf_bytes).unwrap();
    assert_eq!(
        super::read_elf_build_id_from_file(&bin).unwrap().as_ref(),
        Some(&bid)
    );
    let (index, meta) = parse_elf(&elf_bytes, &ParseBudget::SERVER).unwrap();
    assert_eq!(meta.build_id, bid);
    assert!(meta.has_dwarf);
    assert!(index.contains_function("outer_work"));
    assert!(index.contains_function("inner_work"));

    let probes: Vec<u64> = index
        .spans()
        .iter()
        .flat_map(|s| [s.start, s.end - 1, s.end])
        .chain(index.line_spans().iter().flat_map(|s| [s.start, s.end - 1]))
        .collect();
    for target in [1, 3, 16] {
        assert_shards_agree(&index, target, &probes);
    }

    let mut saw_inline_chain = false;
    for span in index.spans() {
        let frames = index.lookup(span.start);
        let names: Vec<&str> = frames.iter().map(|f| f.name.as_str()).collect();
        if names.contains(&"inner_work") && names.contains(&"outer_work") {
            assert_eq!(names[0], "inner_work");
            assert!(
                frames[0]
                    .file
                    .as_deref()
                    .unwrap_or("")
                    .ends_with("fixture.c")
            );
            assert!(frames[0].line > 0);
            assert!(
                frames[0]
                    .declared_file
                    .as_deref()
                    .unwrap_or("")
                    .ends_with("fixture.c"),
                "inlined callee must carry declared_file: {:?}",
                frames[0]
            );
            assert!(
                frames[1]
                    .file
                    .as_deref()
                    .unwrap_or("")
                    .ends_with("fixture.c"),
                "inline caller must carry call-site file: {:?}",
                frames[1]
            );
            assert!(frames[1].line > 0);
            saw_inline_chain = true;
            break;
        }
    }
    assert!(
        saw_inline_chain,
        "expected inline chain inner_work -> outer_work"
    );

    let stripped_debug = strip_to_debug_elf(&elf_bytes).unwrap();
    assert_eq!(extract_build_id(&stripped_debug).unwrap(), bid);
    let (stripped_index, stripped_meta) = parse_elf(&stripped_debug, &ParseBudget::SERVER).unwrap();
    assert_eq!(stripped_meta.build_id, bid);
    assert!(stripped_meta.has_dwarf);
    assert!(stripped_index.contains_function("outer_work"));
    assert!(stripped_index.contains_function("inner_work"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_os = "linux")]
#[test]
fn zlib_compressed_dwarf_larger_than_one_mebibyte_resolves_lines() {
    use object::{Object as _, ObjectSection as _};

    let dir = std::env::temp_dir().join(format!(
        "microscope-sym-zlib-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("large.c");
    let bin = dir.join("large");

    let structs =
        (0..25_000).map(|i| format!("struct s{i} {{ int a; long b; char c[4]; double d; }};\n"));
    let source: String = std::iter::once("int main(void) { return 0; }\n".to_owned())
        .chain(structs)
        .collect();
    std::fs::write(&src, source).unwrap();

    let status = Command::new("cc")
        .args([
            "-O0",
            "-g",
            "-gz=zlib",
            "-fno-eliminate-unused-debug-types",
            "-Wl,--build-id=sha1",
            "-o",
        ])
        .arg(&bin)
        .arg(&src)
        .status()
        .expect("the dev shell provides cc");
    assert!(status.success(), "failed to compile large C fixture");
    let elf_bytes = std::fs::read(&bin).unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    let file = object::File::parse(elf_bytes.as_slice()).unwrap();
    let debug_info = file
        .section_by_name(".debug_info")
        .unwrap()
        .compressed_data()
        .unwrap();
    assert_eq!(debug_info.format, object::CompressionFormat::Zlib);
    assert!(
        debug_info.uncompressed_size > 1024 * 1024,
        "fixture .debug_info must decompress past 1 MiB, got {}",
        debug_info.uncompressed_size
    );

    let (index, meta) = parse_elf(&elf_bytes, &ParseBudget::SERVER).unwrap();
    assert!(meta.has_dwarf);
    let main = index
        .find_function_address("main")
        .expect("main must be indexed");
    let frames = index.lookup(main);
    assert_eq!(frames[0].name, "main");
    assert!(
        frames[0].file.as_deref().unwrap_or("").ends_with("large.c"),
        "main must resolve to its source file: {frames:?}"
    );
    assert_eq!(frames[0].line, 1);
}

#[cfg(target_os = "linux")]
#[test]
fn symtab_only_c_fixture_survives_strip_to_debug_elf() {
    #[cfg(target_os = "linux")]
    use std::process::Command;

    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_owned());
    let dir = std::env::temp_dir().join(format!("microscope-symtab-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let src = dir.join("symtab.c");
    let bin = dir.join("symtab");
    std::fs::write(
        &src,
        r"
#include <stdint.h>
static volatile uint64_t sink = 0;
__attribute__((noinline)) uint64_t symtab_target_fn(uint64_t n) {
    uint64_t acc = 0;
    for (uint64_t i = 0; i < n; i++) {
        acc += i * 3ULL + 1ULL;
    }
    sink = acc;
    return acc;
}
int main(void) { return (int)(symtab_target_fn(10) & 0xff); }
",
    )
    .unwrap();
    let status = Command::new(cc)
        .args(["-O2", "-g0", "-Wl,--build-id=sha1", "-o"])
        .arg(&bin)
        .arg(&src)
        .status()
        .unwrap();
    assert!(status.success(), "failed compiling -g0 C fixture");

    let raw = std::fs::read(&bin).unwrap();
    let repacked = strip_to_debug_elf(&raw).unwrap();
    assert!(repacked.len() < raw.len());

    let (index, meta) = parse_elf(&repacked, &ParseBudget::SERVER).unwrap();
    assert!(meta.has_symtab);
    assert!(meta.range_count > 0);
    let addr = index
        .find_function_address("symtab_target_fn")
        .expect("symtab_target_fn must survive strip_to_debug_elf");
    let resolved = index.lookup(addr + 2);
    assert!(
        resolved.iter().any(|f| f.name == "symtab_target_fn"),
        "expected symtab_target_fn at {addr:#x}, got {resolved:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_os = "linux")]
#[test]
fn stripped_go_binary_resolves_main_inside_executable_text() {
    use object::{Object as _, ObjectSection as _};
    #[cfg(target_os = "linux")]
    use std::process::Command;

    let dir = std::env::temp_dir().join(format!("microscope-go-sym-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let src = dir.join("main.go");
    let secret = b"MICROSCOPE_SECRET_NOPTRDATA_CANARY_9876543210";
    std::fs::write(
        &src,
        r#"package main
import "fmt"
var canary = [45]byte{'M','I','C','R','O','S','C','O','P','E','_','S','E','C','R','E','T','_','N','O','P','T','R','D','A','T','A','_','C','A','N','A','R','Y','_','9','8','7','6','5','4','3','2','1','0'}
func main() { fmt.Println("hello", canary[0]) }
"#,
    )
    .unwrap();

    let cases: &[(&str, &[&str], &str)] = &[
        (
            "goapp",
            &[
                "build",
                "-ldflags=-s -w -B 0x0123456789abcdef0123456789abcdef01234567",
            ],
            "0",
        ),
        (
            "goapp-pie-ext",
            &[
                "build",
                "-buildmode=pie",
                "-ldflags=-linkmode=external -s -w -B 0x0123456789abcdef0123456789abcdef01234567",
            ],
            "1",
        ),
    ];

    for (name, args, cgo) in cases {
        let bin = dir.join(name);
        let status = Command::new("go")
            .args(*args)
            .arg("-o")
            .arg(&bin)
            .arg(&src)
            .env("CGO_ENABLED", cgo)
            .env(
                "GOCACHE",
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/go-cache"),
            )
            .status()
            .expect("the dev shell provides go");
        assert!(
            status.success(),
            "failed compiling stripped Go fixture {name}"
        );
        let raw = std::fs::read(&bin).unwrap();
        let parsed_obj = object::File::parse(raw.as_slice()).unwrap();
        let text = parsed_obj.section_by_name(".text").unwrap();
        let text_start = text.address();
        let text_end = text_start + text.size();
        assert_eq!(
            extract_build_id(&raw).unwrap().as_str(),
            "0123456789abcdef0123456789abcdef01234567"
        );

        let (raw_index, raw_meta) = parse_elf(&raw, &ParseBudget::SERVER).unwrap();
        assert!(raw_meta.has_gopclntab);
        let raw_addr = raw_index
            .find_function_address("main.main")
            .expect("main.main must be indexed from raw .gopclntab");
        assert!(raw_addr >= text_start && raw_addr < text_end);

        let repacked = strip_to_debug_elf(&raw).unwrap();
        assert!(
            !repacked.windows(secret.len()).any(|w| w == secret),
            "repacked ELF for {name} must not retain initialized application data from .noptrdata"
        );
        let (repacked_index, repacked_meta) = parse_elf(&repacked, &ParseBudget::SERVER).unwrap();
        assert!(repacked_meta.has_gopclntab);
        let repacked_addr = repacked_index
            .find_function_address("main.main")
            .expect("main.main must be indexed from repacked .gopclntab");
        assert_eq!(
            repacked_addr, raw_addr,
            "repacked main.main address for {name} must match original ELF exactly"
        );
        let frames = repacked_index.lookup(repacked_addr);
        assert!(
            frames.iter().any(|f| f.name == "main.main"),
            "lookup({repacked_addr:#x}) must resolve main.main, got {frames:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_os = "linux")]
fn elf_with_dwarf(dwarf: &mut gimli::write::DwarfUnit) -> Vec<u8> {
    let mut sections =
        gimli::write::Sections::new(gimli::write::EndianVec::new(gimli::LittleEndian));
    dwarf.write(&mut sections).unwrap();
    let mut debug = Vec::new();
    sections
        .for_each(|id, data| -> Result<(), ()> {
            debug.push((id.name(), data.slice().to_vec()));
            Ok(())
        })
        .unwrap();
    elf_with_debug_sections(&debug)
}

fn elf_with_debug_sections(debug: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut build_id = Vec::new();
    build_id.extend_from_slice(&4_u32.to_le_bytes());
    build_id.extend_from_slice(&20_u32.to_le_bytes());
    build_id.extend_from_slice(&object::elf::NT_GNU_BUILD_ID.to_le_bytes());
    build_id.extend_from_slice(b"GNU\0");
    build_id.extend_from_slice(&[0xab; 20]);

    let mut sections: Vec<RawElfSection<'_>> = vec![
        (
            b".text",
            object::elf::SHT_PROGBITS,
            u64::from(object::elf::SHF_ALLOC | object::elf::SHF_EXECINSTR),
            0x1000,
            16,
            &[0xc3; 16],
        ),
        (
            b".note.gnu.build-id",
            object::elf::SHT_NOTE,
            u64::from(object::elf::SHF_ALLOC),
            0x2000,
            4,
            &build_id,
        ),
    ];
    for (name, data) in debug.iter().filter(|(_, data)| !data.is_empty()) {
        sections.push((
            name.as_bytes(),
            object::elf::SHT_PROGBITS,
            0,
            0,
            1,
            data.as_slice(),
        ));
    }
    elf_with_raw_sections(0, &sections)
}

fn uleb128(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

#[test]
fn abbreviation_tables_cannot_multiply_parse_cost() {
    const ENTRIES: u64 = 300_000;
    const UNITS: usize = 200;

    let mut abbrev = Vec::new();
    uleb128(&mut abbrev, 1);
    uleb128(&mut abbrev, gimli::DW_TAG_compile_unit.0.into());
    abbrev.extend_from_slice(&[gimli::DW_CHILDREN_no.0, 0, 0]);
    for code in 2..ENTRIES {
        uleb128(&mut abbrev, code);
        uleb128(&mut abbrev, gimli::DW_TAG_subprogram.0.into());
        abbrev.push(gimli::DW_CHILDREN_no.0);
        for _ in 0..6 {
            uleb128(&mut abbrev, gimli::DW_AT_name.0.into());
            uleb128(&mut abbrev, gimli::DW_FORM_string.0.into());
        }
        abbrev.extend_from_slice(&[0, 0]);
    }
    abbrev.push(0);
    assert!(abbrev.len() < ParseBudget::SERVER.max_abbrev_bytes);

    let mut info = Vec::new();
    for _ in 0..UNITS {
        info.extend_from_slice(&8_u32.to_le_bytes());
        info.extend_from_slice(&4_u16.to_le_bytes());
        info.extend_from_slice(&0_u32.to_le_bytes());
        info.extend_from_slice(&[8, 1]);
    }

    let budget = ParseBudget {
        max_parse_time: std::time::Duration::from_millis(250),
        ..ParseBudget::SERVER
    };
    let shared_table = parse_elf(
        &elf_with_debug_sections(&[(".debug_abbrev", abbrev), (".debug_info", info.clone())]),
        &budget,
    );
    assert!(
        matches!(shared_table, Err(SymbolError::BudgetExceeded(_))),
        "{UNITS} units sharing one {ENTRIES}-entry abbreviation table: {:?}",
        shared_table.map(|(_, meta)| meta)
    );

    let oversized = vec![0_u8; ParseBudget::SERVER.max_abbrev_bytes + 1];
    let oversized = parse_elf(
        &elf_with_debug_sections(&[(".debug_abbrev", oversized), (".debug_info", info)]),
        &ParseBudget::SERVER,
    );
    assert!(
        matches!(oversized, Err(SymbolError::BudgetExceeded(_))),
        "{:?}",
        oversized.map(|(_, meta)| meta)
    );
}

#[cfg(target_os = "linux")]
fn peak_rss_bytes() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let kib: u64 = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|rest| rest.trim().strip_suffix("kB"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    kib * 1024
}

#[cfg(target_os = "linux")]
#[test]
fn many_ranges_under_deep_inlining_cost_memory_per_range_not_per_frame() {
    use gimli::write::{Address, AttributeValue, DwarfUnit, Range, RangeList};

    const RANGES: u64 = 300_000;
    const DEPTH: usize = 64;
    const ISOLATED: &str = "MICROSCOPE_SYMBOLS_ISOLATED_MEMORY_TEST";

    if std::env::var_os(ISOLATED).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::many_ranges_under_deep_inlining_cost_memory_per_range_not_per_frame",
                "--nocapture",
            ])
            .env(ISOLATED, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }

    let mut dwarf = DwarfUnit::new(gimli::Encoding {
        format: gimli::Format::Dwarf32,
        version: 5,
        address_size: 8,
    });
    let mut parent = dwarf.unit.root();
    for level in 0..DEPTH {
        let tag = if level == 0 {
            gimli::DW_TAG_subprogram
        } else {
            gimli::DW_TAG_inlined_subroutine
        };
        let die = dwarf.unit.add(parent, tag);
        dwarf.unit.get_mut(die).set(
            gimli::DW_AT_name,
            AttributeValue::String(format!("f{level}").into_bytes()),
        );
        parent = die;
    }
    let ranges = RangeList(
        (0..RANGES)
            .map(|i| Range::StartLength {
                begin: Address::Constant(0x1000 + 2 * i),
                length: 1,
            })
            .collect(),
    );
    let ranges = dwarf.unit.ranges.add(ranges);
    dwarf
        .unit
        .get_mut(parent)
        .set(gimli::DW_AT_ranges, AttributeValue::RangeListRef(ranges));
    let elf = elf_with_dwarf(&mut dwarf);
    drop(dwarf);

    std::fs::write("/proc/self/clear_refs", "5").unwrap();
    let before = peak_rss_bytes();
    let (index, _) = parse_elf(&elf, &ParseBudget::SERVER).unwrap();
    let used = peak_rss_bytes() - before;

    let frames = index.lookup(0x1000 + 2 * (RANGES - 1));
    let names: Vec<String> = frames.into_iter().map(|f| f.name).collect();
    let expected: Vec<String> = (0..DEPTH).rev().map(|level| format!("f{level}")).collect();
    assert_eq!(names, expected);
    assert_eq!(index.spans().len(), usize::try_from(RANGES).unwrap());

    assert!(
        used < 96 << 20,
        "parsing {RANGES} ranges at inline depth {DEPTH} raised peak RSS by {} MiB",
        used >> 20
    );
}

#[test]
fn strip_to_debug_elf_rejects_oversized_elf_header_without_panicking() {
    let mut elf = vec![0_u8; 256];
    elf[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
    elf[4] = 2;
    elf[5] = 1;
    elf[40..48].copy_from_slice(&64_u64.to_le_bytes());
    elf[52..54].copy_from_slice(&65344_u16.to_le_bytes());
    elf[58..60].copy_from_slice(&64_u16.to_le_bytes());
    elf[60..62].copy_from_slice(&1_u16.to_le_bytes());
    elf[62..64].copy_from_slice(&0_u16.to_le_bytes());
    assert!(strip_to_debug_elf(&elf).is_err());
}

proptest! {
    #[test]
    fn symbol_index_round_trips_and_lookup_matches_spans(
        span_specs in proptest::collection::vec(
            (1_u64..1024, 1_u64..256, 1_u32..500, "[a-z_]{1,12}", "[a-z_/]{1,12}"),
            1..24
        )
    ) {
        let mut strings = Vec::new();
        let mut files = Vec::new();
        let mut functions = Vec::new();
        let mut inlines = Vec::new();
        let mut spans = Vec::new();
        let mut line_spans = Vec::new();
        let mut symtab_spans = Vec::new();
        let mut cursor = 0x1000_u64;

        for (gap, len, line, fname, file_name) in span_specs {
            cursor = cursor.saturating_add(gap);
            let end = cursor.saturating_add(len);
            let name_id = u32::try_from(strings.len()).unwrap();
            strings.push(fname);
            let file_str_id = u32::try_from(strings.len()).unwrap();
            strings.push(file_name);
            let file_id = u32::try_from(files.len()).unwrap();
            files.push(file_str_id);
            let fn_id = u32::try_from(functions.len()).unwrap();
            functions.push(super::index::SymbolFunction {
                name: name_id,
                file: file_id,
                decl_line: line,
            });
            let inline_start = u32::try_from(inlines.len()).unwrap();
            inlines.push(super::index::InlineFrame {
                function: fn_id,
                call_file: super::index::NO_INDEX,
                call_line: 0,
            });
            spans.push(super::index::SymbolSpan {
                start: cursor,
                end,
                inline_start,
                inline_count: 1,
            });
            line_spans.push(super::index::LineSpan {
                start: cursor,
                end,
                file: file_id,
                line,
                column: 1,
            });
            symtab_spans.push(super::index::SymtabSpan {
                start: cursor,
                end,
                function: fn_id,
            });
            cursor = end;
        }

        let mut string_data = String::new();
        let mut string_offsets = Vec::with_capacity(strings.len() + 1);
        string_offsets.push(0_u32);
        for s in &strings {
            string_data.push_str(s);
            string_offsets.push(u32::try_from(string_data.len()).unwrap());
        }
        let index = SymbolIndex {
            build_id: BuildId::parse("0123456789abcdef").unwrap(),
            arch: "x86_64".to_owned(),
            has_dwarf: true,
            has_symtab: true,
            has_gopclntab: false,
            string_data,
            string_offsets,
            files,
            functions,
            inlines,
            spans: spans.clone(),
            line_spans,
            symtab_spans,
        };
        let encoded = index.encode();
        let decoded = SymbolIndex::decode(&encoded, &ParseBudget::SERVER).expect("decode");
        prop_assert_eq!(&decoded, &index);

        for span in &spans {
            let frames = decoded.lookup(span.start);
            prop_assert_eq!(frames.len(), 1);
            let frames_end = decoded.lookup(span.end - 1);
            prop_assert_eq!(frames_end.len(), 1);
        }
        prop_assert!(decoded.lookup(0).is_empty());

        for offset in 0..32 {
            let mut tampered = encoded.clone();
            tampered[offset] ^= 0x01;
            prop_assert!(SymbolIndex::decode(&tampered, &ParseBudget::SERVER).is_err());
        }
    }
}

/// Checks every probe address resolves in its shard exactly as in the whole index, and that
/// shards survive encoding.
fn assert_shards_agree(index: &SymbolIndex, target_spans: usize, probes: &[u64]) {
    let shards = index.shards(target_spans);
    assert_eq!(shards.first().map(|(lo, _)| *lo), Some(0));
    assert!(shards.windows(2).all(|w| w[0].0 < w[1].0));
    let decoded: Vec<(u64, SymbolIndex)> = shards
        .iter()
        .map(|(lo, shard)| {
            let bytes = shard.encode();
            let back = SymbolIndex::decode(&bytes, &ParseBudget::SERVER).expect("shard decodes");
            assert_eq!(&back, shard);
            (*lo, back)
        })
        .collect();
    for &address in probes {
        let owner = decoded.partition_point(|(lo, _)| *lo <= address) - 1;
        assert_eq!(
            decoded[owner].1.lookup(address),
            index.lookup(address),
            "address {address:#x} in shard {owner} of {}",
            decoded.len()
        );
    }
}

/// An index whose three span tables are laid out independently, with gaps, inline chains,
/// call files, and spans that share an inline chain.
#[expect(
    clippy::too_many_lines,
    reason = "lays out three independent span tables with their strings, files, and inlines"
)]
fn random_index(
    seed_spans: &[(u64, u64, u8, u8, u32)],
    names: &[String],
) -> (SymbolIndex, Vec<u64>) {
    use super::index::{InlineFrame, LineSpan, SymbolFunction, SymbolSpan, SymtabSpan};

    let mut string_data = String::new();
    let mut string_offsets = vec![0_u32];
    for name in names {
        string_data.push_str(name);
        string_offsets.push(u32::try_from(string_data.len()).unwrap());
    }
    let n = u32::try_from(names.len()).unwrap();
    let files: Vec<u32> = (0..n).rev().collect();
    let functions: Vec<SymbolFunction> = (0..n)
        .map(|i| SymbolFunction {
            name: i,
            file: if i % 3 == 0 {
                super::index::NO_INDEX
            } else {
                (i * 7) % n
            },
            decl_line: i + 1,
        })
        .collect();

    let mut inlines = Vec::new();
    let mut spans: Vec<SymbolSpan> = Vec::new();
    let mut line_spans = Vec::new();
    let mut symtab_spans = Vec::new();
    let mut probes = vec![0, u64::MAX];
    let (mut dwarf_at, mut line_at, mut sym_at) = (0x1000_u64, 0x1000_u64, 0x1000_u64);
    for (i, &(gap, len, depth, table, line)) in seed_spans.iter().enumerate() {
        let i = u32::try_from(i).unwrap();
        let start = dwarf_at.saturating_add(gap);
        let end = start.saturating_add(len);
        if table & 1 != 0 {
            // Every fourth span reuses the previous span's chain.
            let reuse = i % 4 == 3 && spans.last().is_some();
            let (inline_start, inline_count) = if reuse {
                let prev = spans.last().unwrap();
                (prev.inline_start, prev.inline_count)
            } else {
                let at = u32::try_from(inlines.len()).unwrap();
                for d in 0..u32::from(depth) {
                    inlines.push(InlineFrame {
                        function: (i + d) % n,
                        call_file: if d % 2 == 0 {
                            (i + d) % n
                        } else {
                            super::index::NO_INDEX
                        },
                        call_line: line + d,
                    });
                }
                (at, u32::from(depth))
            };
            spans.push(SymbolSpan {
                start,
                end,
                inline_start,
                inline_count,
            });
            dwarf_at = end;
        }
        if table & 2 != 0 {
            let l_start = line_at.max(start.saturating_sub(len / 2));
            let l_end = l_start.saturating_add(len.max(1));
            line_spans.push(LineSpan {
                start: l_start,
                end: l_end,
                file: (i * 5) % n,
                line,
                column: i % 9,
            });
            line_at = l_end;
            probes.extend([l_start, l_end - 1, l_end]);
        }
        if table & 4 != 0 || table == 0 {
            let s_start = sym_at.max(start.saturating_add(len / 3));
            let s_end = s_start.saturating_add(len.max(2));
            symtab_spans.push(SymtabSpan {
                start: s_start,
                end: s_end,
                function: (i * 3) % n,
            });
            sym_at = s_end;
            probes.extend([s_start, s_end - 1, s_end]);
        }
        dwarf_at = dwarf_at.max(start.saturating_add(1));
        probes.extend([
            start.saturating_sub(1),
            start,
            end - 1,
            end,
            start + len / 2,
        ]);
    }

    let index = SymbolIndex {
        build_id: BuildId::parse("0123456789abcdef").unwrap(),
        arch: "x86_64".to_owned(),
        has_dwarf: !spans.is_empty(),
        has_symtab: !symtab_spans.is_empty(),
        has_gopclntab: false,
        string_data,
        string_offsets,
        files,
        functions,
        inlines,
        spans,
        line_spans,
        symtab_spans,
    };
    (index, probes)
}

proptest! {
    #[test]
    fn shards_resolve_every_address_as_the_whole_index(
        seed_spans in proptest::collection::vec(
            (0_u64..64, 1_u64..96, 1_u8..4, 0_u8..8, 1_u32..400),
            0..160,
        ),
        names in proptest::collection::vec("[a-z_]{1,10}", 1..40),
        target in 1_usize..40,
    ) {
        let (index, probes) = random_index(&seed_spans, &names);
        assert_shards_agree(&index, target, &probes);
        assert_shards_agree(&index, usize::MAX, &probes);
        prop_assert_eq!(index.shards(usize::MAX).len(), 1);
    }
}

#[test]
fn public_system_paths_reject_traversal_and_nul() {
    assert!(!is_public_system_path("/usr/lib/../../etc/passwd"));
    assert!(!is_public_system_path("/lib/foo/../bar"));
    assert!(!is_public_system_path("/nix/store/../secret/app"));
    assert!(!is_public_system_path("/usr/lib/libc.so\0/srv/app"));
}

/// Builds a minimal valid 64-bit Mach-O binary (`MH_EXECUTE` or `MH_DSYM`) with
/// `LC_UUID`, `__TEXT,__text` (pure instructions), and a symtab containing
/// `(name, offset_in_text)` entries so Mach-O tests run identically on Linux and macOS.
fn build_synthetic_macho64(
    cputype: u32,
    filetype: u32,
    uuid: [u8; 16],
    text_addr: u64,
    text_size: u64,
    symbols: &[(&str, u64)],
) -> Vec<u8> {
    use object::macho;

    // Layout:
    //   0..32: mach_header_64
    //   32..:  LC_UUID (24 bytes)
    //          LC_SEGMENT_64 "__TEXT" (72 + 80 = 152 bytes) with 1 section "__text"
    //          LC_SYMTAB (24 bytes)
    //   aligned to 8: text bytes, nlist_64 table, string table
    let header_size = 32_usize;
    let uuid_cmd_size = 24_usize;
    let seg_cmd_size = 72_usize + 80_usize;
    let symtab_cmd_size = 24_usize;
    let sizeofcmds = uuid_cmd_size + seg_cmd_size + symtab_cmd_size;
    let text_off = (header_size + sizeofcmds + 7) & !7;
    let symoff = (text_off + usize::try_from(text_size).unwrap() + 7) & !7;

    let mut strtab = vec![0_u8];
    let mut name_offsets = Vec::with_capacity(symbols.len());
    for &(name, _) in symbols {
        name_offsets.push(u32::try_from(strtab.len()).unwrap());
        strtab.extend_from_slice(name.as_bytes());
        strtab.push(0);
    }
    let stroff = symoff + symbols.len() * 16;
    let total_size = stroff + strtab.len();

    let mut buf = vec![0_u8; total_size];
    let put_u32 = |buf: &mut [u8], at: usize, v: u32| {
        buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
    };
    let put_u64 = |buf: &mut [u8], at: usize, v: u64| {
        buf[at..at + 8].copy_from_slice(&v.to_le_bytes());
    };
    let put_name16 = |buf: &mut [u8], at: usize, s: &str| {
        let bytes = s.as_bytes();
        buf[at..at + bytes.len()].copy_from_slice(bytes);
    };

    // mach_header_64
    put_u32(&mut buf, 0, macho::MH_MAGIC_64);
    put_u32(&mut buf, 4, cputype);
    put_u32(&mut buf, 8, 0); // cpusubtype
    put_u32(&mut buf, 12, filetype);
    put_u32(&mut buf, 16, 3); // ncmds
    put_u32(&mut buf, 20, u32::try_from(sizeofcmds).unwrap());
    put_u32(&mut buf, 24, 0); // flags
    put_u32(&mut buf, 28, 0); // reserved

    // LC_UUID
    let mut pos = header_size;
    put_u32(&mut buf, pos, macho::LC_UUID);
    put_u32(&mut buf, pos + 4, u32::try_from(uuid_cmd_size).unwrap());
    buf[pos + 8..pos + 24].copy_from_slice(&uuid);
    pos += uuid_cmd_size;

    // LC_SEGMENT_64 "__TEXT" + section_64 "__text"
    put_u32(&mut buf, pos, macho::LC_SEGMENT_64);
    put_u32(&mut buf, pos + 4, u32::try_from(seg_cmd_size).unwrap());
    put_name16(&mut buf, pos + 8, "__TEXT");
    put_u64(&mut buf, pos + 24, text_addr); // vmaddr
    put_u64(&mut buf, pos + 32, text_size + text_off as u64); // vmsize
    put_u64(&mut buf, pos + 40, 0); // fileoff
    put_u64(&mut buf, pos + 48, (text_off as u64) + text_size); // filesize
    put_u32(&mut buf, pos + 56, 5); // maxprot (r-x)
    put_u32(&mut buf, pos + 60, 5); // initprot (r-x)
    put_u32(&mut buf, pos + 64, 1); // nsects
    put_u32(&mut buf, pos + 68, 0); // flags

    let sec = pos + 72;
    put_name16(&mut buf, sec, "__text");
    put_name16(&mut buf, sec + 16, "__TEXT");
    put_u64(&mut buf, sec + 32, text_addr + text_off as u64); // addr
    put_u64(&mut buf, sec + 40, text_size); // size
    put_u32(&mut buf, sec + 48, u32::try_from(text_off).unwrap()); // offset
    put_u32(&mut buf, sec + 52, 2); // align (2^2 = 4)
    put_u32(
        &mut buf,
        sec + 64,
        macho::S_ATTR_PURE_INSTRUCTIONS | macho::S_ATTR_SOME_INSTRUCTIONS,
    );
    pos += seg_cmd_size;

    // LC_SYMTAB
    put_u32(&mut buf, pos, macho::LC_SYMTAB);
    put_u32(&mut buf, pos + 4, u32::try_from(symtab_cmd_size).unwrap());
    put_u32(&mut buf, pos + 8, u32::try_from(symoff).unwrap());
    put_u32(&mut buf, pos + 12, u32::try_from(symbols.len()).unwrap());
    put_u32(&mut buf, pos + 16, u32::try_from(stroff).unwrap());
    put_u32(&mut buf, pos + 20, u32::try_from(strtab.len()).unwrap());

    // nlist_64 entries
    for (idx, (&(_, off), &strx)) in symbols.iter().zip(name_offsets.iter()).enumerate() {
        let at = symoff + idx * 16;
        put_u32(&mut buf, at, strx);
        buf[at + 4] = macho::N_SECT | macho::N_EXT; // n_type
        buf[at + 5] = 1; // n_sect (1-indexed: __text)
        // n_desc = 0
        put_u64(&mut buf, at + 8, text_addr + text_off as u64 + off);
    }

    buf[stroff..].copy_from_slice(&strtab);
    buf
}

fn wrap_fat32(slices: &[(u32, &[u8])]) -> Vec<u8> {
    use object::macho;
    let header_len = 8 + slices.len() * 20;
    let mut out = vec![0_u8; header_len];
    out[0..4].copy_from_slice(&macho::FAT_MAGIC.to_be_bytes());
    out[4..8].copy_from_slice(&u32::try_from(slices.len()).unwrap().to_be_bytes());
    for (idx, &(cputype, data)) in slices.iter().enumerate() {
        while !out.len().is_multiple_of(16) {
            out.push(0);
        }
        let off = u32::try_from(out.len()).unwrap();
        let size = u32::try_from(data.len()).unwrap();
        out.extend_from_slice(data);
        let at = 8 + idx * 20;
        out[at..at + 4].copy_from_slice(&cputype.to_be_bytes());
        out[at + 4..at + 8].copy_from_slice(&0_u32.to_be_bytes());
        out[at + 8..at + 12].copy_from_slice(&off.to_be_bytes());
        out[at + 12..at + 16].copy_from_slice(&size.to_be_bytes());
        out[at + 16..at + 20].copy_from_slice(&4_u32.to_be_bytes());
    }
    out
}

#[test]
fn demangling_handles_macho_leading_underscore_prefixes() {
    assert_eq!(
        demangle_symbol("__RNvCsdHzz05DFzbQ_5crash9crash_now"),
        "crash::crash_now"
    );
    assert_eq!(
        demangle_symbol("__ZNSt6thread6detachEv"),
        "std::thread::detach()"
    );
    assert_eq!(demangle_symbol("__Dmain"), "D main");
    assert_eq!(
        demangle_symbol("_D2rt6dmain212_d_run_main2UAAamPUQgZiZ6runAllMFZv"),
        "rt.dmain2._d_run_main2.runAll"
    );
    assert_eq!(
        demangle_symbol("__D2rt6dmain212_d_run_main2UAAamPUQgZiZ6runAllMFZv"),
        "rt.dmain2._d_run_main2.runAll"
    );
    assert_eq!(demangle_symbol("_D3std"), "_D3std");
    assert_eq!(demangle_symbol("_plain_c"), "_plain_c");
}

#[test]
fn gopclntab_supports_go118_magic_in_addition_to_go120() {
    let mut pclntab = vec![0_u8; 256];
    pclntab[0..4].copy_from_slice(&crate::gopclntab::GO118_MAGIC.to_le_bytes());
    pclntab[6] = 1; // quantum
    pclntab[7] = 8; // ptrSize
    pclntab[8..16].copy_from_slice(&1_u64.to_le_bytes()); // nfunc
    pclntab[24..32].copy_from_slice(&0x40_1000_u64.to_le_bytes()); // textStart
    pclntab[32..40].copy_from_slice(&72_u64.to_le_bytes()); // funcnameOffset
    pclntab[64..72].copy_from_slice(&96_u64.to_le_bytes()); // pclnOffset
    pclntab[72..82].copy_from_slice(b"main.main\0");
    // ftab: entry 0 (entryoff=0, funcoff=16), sentinel (entryoff=0x20)
    pclntab[96..100].copy_from_slice(&0_u32.to_le_bytes());
    pclntab[100..104].copy_from_slice(&16_u32.to_le_bytes());
    pclntab[104..108].copy_from_slice(&0x20_u32.to_le_bytes());
    // _func at pclnOffset + 16 = 112: entryoff=0, nameoff=0
    pclntab[112..116].copy_from_slice(&0_u32.to_le_bytes());
    pclntab[116..120].copy_from_slice(&0_u32.to_le_bytes());

    let mut build_note = Vec::new();
    build_note.extend_from_slice(&4_u32.to_le_bytes());
    build_note.extend_from_slice(&4_u32.to_le_bytes());
    build_note.extend_from_slice(&object::elf::NT_GNU_BUILD_ID.to_le_bytes());
    build_note.extend_from_slice(b"GNU\0");
    build_note.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);

    let raw = elf_with_raw_sections(
        0x40_1000,
        &[
            (
                b".text",
                object::elf::SHT_PROGBITS,
                u64::from(object::elf::SHF_ALLOC | object::elf::SHF_EXECINSTR),
                0x40_1000,
                16,
                &[0x90; 0x40],
            ),
            (
                b".note.gnu.build-id",
                object::elf::SHT_NOTE,
                u64::from(object::elf::SHF_ALLOC),
                0x40_2000,
                4,
                &build_note,
            ),
            (
                b".gopclntab",
                object::elf::SHT_PROGBITS,
                u64::from(object::elf::SHF_ALLOC),
                0x40_3000,
                8,
                &pclntab,
            ),
        ],
    );

    let (index, meta) = crate::parse_object(&raw, &ParseBudget::SERVER).expect("parse Go 1.18 ELF");
    assert!(meta.has_gopclntab);
    let resolved = index.lookup(0x40_1008);
    assert_eq!(resolved.first().map(|f| f.name.as_str()), Some("main.main"));
}

type RawElfSection<'a> = (&'a [u8], u32, u64, u64, usize, &'a [u8]);

fn elf_with_raw_sections(entry: u64, sections: &[RawElfSection<'_>]) -> Vec<u8> {
    let mut raw = Vec::new();
    let mut writer = object::write::elf::Writer::new(object::Endianness::Little, true, &mut raw);
    let names: Vec<_> = sections
        .iter()
        .map(|(name, ..)| writer.add_section_name(name))
        .collect();
    writer.reserve_file_header();
    writer.reserve_null_section_index();
    let offsets: Vec<_> = sections
        .iter()
        .map(|(_, _, _, _, align, data)| {
            writer.reserve_section_index();
            writer.reserve(data.len(), *align)
        })
        .collect();
    writer.reserve_shstrtab_section_index();
    writer.reserve_shstrtab();
    writer.reserve_section_headers();
    writer
        .write_file_header(&object::write::elf::FileHeader {
            os_abi: 0,
            abi_version: 0,
            e_type: object::elf::ET_EXEC,
            e_machine: object::elf::EM_X86_64,
            e_entry: entry,
            e_flags: 0,
        })
        .unwrap();
    for (_, _, _, _, align, data) in sections {
        writer.write_align(*align);
        writer.write(data);
    }
    writer.write_shstrtab();
    writer.write_null_section_header();
    for ((name, &(_, sh_type, sh_flags, sh_addr, align, data)), offset) in
        names.into_iter().zip(sections).zip(offsets)
    {
        writer.write_section_header(&object::write::elf::SectionHeader {
            name: Some(name),
            sh_type,
            sh_flags,
            sh_addr,
            sh_offset: offset as u64,
            sh_size: data.len() as u64,
            sh_link: 0,
            sh_info: 0,
            sh_addralign: align as u64,
            sh_entsize: 0,
        });
    }
    writer.write_shstrtab_section_header();
    raw
}

#[test]
fn parse_object_handles_synthetic_arm64_macho_dsym_and_fat_slices() {
    use object::macho;

    let arm64_uuid = [
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff,
        0x00,
    ];
    let x86_uuid = [0xaa; 16];

    let arm64_exe = build_synthetic_macho64(
        macho::CPU_TYPE_ARM64,
        macho::MH_EXECUTE,
        arm64_uuid,
        0x1_0000_0000,
        0x100,
        &[
            ("_main", 0x00),
            ("__ZNSt6thread6detachEv", 0x40),
            ("__RNvCsdHzz05DFzbQ_5crash9crash_now", 0x80),
        ],
    );
    let arm64_dsym = build_synthetic_macho64(
        macho::CPU_TYPE_ARM64,
        macho::MH_DSYM,
        arm64_uuid,
        0x1_0000_0000,
        0x100,
        &[("_helper_sym", 0x00)],
    );
    let x86_exe = build_synthetic_macho64(
        macho::CPU_TYPE_X86_64,
        macho::MH_EXECUTE,
        x86_uuid,
        0x1_0000_0000,
        0x80,
        &[("_x86_only", 0x00)],
    );
    let fat = wrap_fat32(&[
        (macho::CPU_TYPE_X86_64, &x86_exe),
        (macho::CPU_TYPE_ARM64, &arm64_exe),
    ]);

    // parse_elf stays ELF-only for backward compatibility.
    assert!(matches!(
        parse_elf(&arm64_exe, &ParseBudget::SERVER),
        Err(SymbolError::NotElf(_))
    ));

    let expected_bid = BuildId::from_bytes(&arm64_uuid).unwrap();
    assert_eq!(super::extract_build_id(&arm64_exe).unwrap(), expected_bid);
    assert_eq!(super::extract_build_id(&arm64_dsym).unwrap(), expected_bid);
    assert_eq!(super::extract_build_id(&fat).unwrap(), expected_bid);

    // Streaming reader handles thin Mach-O and fat arm64 Mach-O.
    assert_eq!(
        super::read_object_build_id_from_reader(&mut std::io::Cursor::new(&arm64_exe)).unwrap(),
        Some(expected_bid.clone())
    );
    assert_eq!(
        super::read_object_build_id_from_reader(&mut std::io::Cursor::new(&fat)).unwrap(),
        Some(expected_bid.clone())
    );
    assert!(super::has_debug_or_symtab(&arm64_exe));
    assert!(super::has_debug_or_symtab(&fat));
    assert!(!super::has_dwarf_sections(&arm64_exe));

    // parse_object indexes symbols with Mach-O leading '_' stripped and demangled.
    let (index, meta) = super::parse_object(&fat, &ParseBudget::SERVER).unwrap();
    assert_eq!(meta.build_id, expected_bid);
    assert_eq!(meta.arch, "aarch64");
    assert!(meta.has_symtab);
    assert!(index.contains_function("main"));
    assert!(index.contains_function("std::thread::detach()"));
    assert!(index.contains_function("crash::crash_now"));
    assert!(!index.contains_function("x86_only"));

    // Round-trip through SymbolIndex binary encoding under ParseBudget::SERVER.
    let encoded = index.encode();
    let decoded = SymbolIndex::decode(&encoded, &ParseBudget::SERVER).unwrap();
    assert_eq!(decoded.build_id(), &expected_bid);
    assert!(decoded.contains_function("main"));

    // MH_DSYM also parses cleanly.
    let (dsym_idx, dsym_meta) = super::parse_object(&arm64_dsym, &ParseBudget::SERVER).unwrap();
    assert_eq!(dsym_meta.build_id, expected_bid);
    assert!(dsym_idx.contains_function("helper_sym"));

    // Fuzz entrypoint stays safe on Mach-O and truncated fat inputs.
    super::fuzz_symbol_input(&fat);
    super::fuzz_symbol_input(&fat[..24]);
}

#[test]
fn macho_aliased_zero_size_symbols_do_not_wipe_out_subsequent_functions() {
    use object::{Object as _, ObjectSection as _, macho};

    let uuid = [0x42; 16];
    let text_vaddr = 0x1_0000_0000_u64;
    let exe = build_synthetic_macho64(
        macho::CPU_TYPE_ARM64,
        macho::MH_EXECUTE,
        uuid,
        text_vaddr,
        0x100,
        &[
            ("_ctor_alias_a", 0x00),
            ("_ctor_alias_b", 0x00),
            ("_after_first", 0x20),
            ("_after_second", 0x40),
        ],
    );

    let (index, _) = super::parse_object(&exe, &ParseBudget::SERVER).expect("parse_object");
    let obj = object::File::parse(exe.as_slice()).expect("parse macho");
    let text_start = obj
        .sections()
        .find(|s| s.name() == Ok("__text"))
        .expect("__text")
        .address();

    let at_alias = index.lookup(text_start + 0x04);
    assert_eq!(at_alias.len(), 1);
    assert!(
        matches!(
            at_alias[0].name.as_str(),
            "_ctor_alias_a" | "ctor_alias_a" | "_ctor_alias_b" | "ctor_alias_b"
        ),
        "unexpected alias lookup: {:?}",
        at_alias[0].name
    );

    let at_first = index.lookup(text_start + 0x24);
    assert_eq!(at_first.len(), 1);
    assert!(matches!(
        at_first[0].name.as_str(),
        "after_first" | "_after_first"
    ));

    let at_second = index.lookup(text_start + 0x44);
    assert_eq!(at_second.len(), 1);
    assert!(matches!(
        at_second[0].name.as_str(),
        "after_second" | "_after_second"
    ));
}

#[test]
fn fat_macho_prefers_arm64_all_over_preceding_arm64e_slice() {
    use object::macho;

    let ptrauth_uuid = [0xee; 16];
    let plain_uuid = [0x64; 16];
    let ptrauth_exe = build_synthetic_macho64(
        macho::CPU_TYPE_ARM64,
        macho::MH_EXECUTE,
        ptrauth_uuid,
        0x1_0000_0000,
        0x80,
        &[("_arm64e_fn", 0x00)],
    );
    let plain_exe = build_synthetic_macho64(
        macho::CPU_TYPE_ARM64,
        macho::MH_EXECUTE,
        plain_uuid,
        0x1_0000_0000,
        0x80,
        &[("_arm64_fn", 0x00)],
    );

    let mut fat = wrap_fat32(&[
        (macho::CPU_TYPE_ARM64, &ptrauth_exe),
        (macho::CPU_TYPE_ARM64, &plain_exe),
    ]);
    // Set slice 0's cpusubtype to ARM64E (2 | 0x8000_0000) and slice 1's to ARM64_ALL (0).
    let ptrauth_subtype = macho::CPU_SUBTYPE_ARM64E | macho::CPU_SUBTYPE_PTRAUTH_ABI;
    fat[12..16].copy_from_slice(&ptrauth_subtype.to_be_bytes());
    fat[32..36].copy_from_slice(&macho::CPU_SUBTYPE_ARM64_ALL.to_be_bytes());

    let expected = BuildId::from_bytes(&plain_uuid).expect("uuid");
    assert_eq!(super::extract_build_id(&fat).expect("build_id"), expected);
    assert_eq!(
        super::read_object_build_id_from_reader(&mut std::io::Cursor::new(&fat))
            .expect("reader")
            .expect("some"),
        expected
    );
    let (index, _) = super::parse_object(&fat, &ParseBudget::SERVER).expect("parse_object");
    assert!(index.contains_function("arm64_fn"));
    assert!(!index.contains_function("arm64e_fn"));
}

#[cfg(target_os = "macos")]
#[test]
fn compiled_macos_arm64_binary_and_dsym_parse_via_parse_object() {
    use std::process::Command;

    let dir = std::env::temp_dir().join(format!(
        "microscope-sym-macos-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("fixture.c");
    let bin = dir.join("fixture");
    let dsym = dir.join("fixture.dSYM");
    std::fs::write(
        &src,
        r"
static inline __attribute__((always_inline)) int inner_work(volatile int *p) {
    int sum = 0;
    for (int i = 0; i < 64; i++) {
        sum += (*p) + i;
    }
    return sum;
}

__attribute__((noinline)) int outer_work(volatile int *p) {
    return inner_work(p) + 1;
}

int main(void) {
    volatile int x = 7;
    return outer_work(&x) & 1;
}
",
    )
    .unwrap();

    let obj = dir.join("fixture.o");
    let status = Command::new("clang")
        .args(["-O2", "-g", "-c", "-o"])
        .arg(&obj)
        .arg(&src)
        .status()
        .unwrap();
    assert!(status.success(), "clang -c failed");

    let status = Command::new("clang")
        .arg("-o")
        .arg(&bin)
        .arg(&obj)
        .status()
        .unwrap();
    assert!(status.success(), "clang link failed");

    let status = Command::new("dsymutil")
        .arg(&bin)
        .arg("-o")
        .arg(&dsym)
        .status()
        .unwrap();
    assert!(status.success(), "dsymutil failed");

    let dsym_dwarf = dsym.join("Contents/Resources/DWARF/fixture");
    let bin_bytes = std::fs::read(&bin).unwrap();
    let dsym_bytes = std::fs::read(&dsym_dwarf).unwrap();

    let bin_bid = super::extract_build_id(&bin_bytes).unwrap();
    let dsym_bid = super::extract_build_id(&dsym_bytes).unwrap();
    assert_eq!(bin_bid, dsym_bid);
    assert_eq!(
        super::read_object_build_id_from_file(&bin).unwrap(),
        Some(bin_bid.clone())
    );
    assert_eq!(
        super::read_object_build_id_from_file(&dsym_dwarf).unwrap(),
        Some(dsym_bid)
    );

    assert!(super::has_debug_or_symtab(&bin_bytes));
    assert!(super::has_dwarf_sections(&dsym_bytes));

    let (bin_index, bin_meta) = super::parse_object(&bin_bytes, &ParseBudget::SERVER).unwrap();
    assert_eq!(bin_meta.build_id, bin_bid);
    assert_eq!(bin_meta.arch, "aarch64");
    assert!(bin_index.contains_function("outer_work"));

    let (dsym_index, dsym_meta) = super::parse_object(&dsym_bytes, &ParseBudget::SERVER).unwrap();
    assert_eq!(dsym_meta.build_id, bin_bid);
    assert!(dsym_meta.has_dwarf);
    assert!(dsym_index.contains_function("outer_work"));
    assert!(dsym_index.contains_function("inner_work"));

    let _ = std::fs::remove_dir_all(&dir);
}
