//! Extracts Bun version, `WebKit` commit, AOT code region, `__jsc_opcodes`
//! section, debug archive filename, and matching JSC struct layout from a
//! Bun binary or `bun build --compile` executable.

#[path = "layouts.gen.rs"]
mod layouts_gen;

use memchr::memmem;
use microscope_core::{AddressRange, ImageAddress};
use object::{Architecture, BinaryFormat, Object, ObjectSection, ObjectSegment, ObjectSymbol};

use crate::layout::{
    Arch, BunLayout, BunVersion, Constant, Field, read_str, read_u8, read_u64, write_str,
};

struct Generated {
    version: &'static str,
    webkit_commit: &'static str,
    arch: Arch,
    base: Option<(&'static str, Arch)>,
    fields: &'static [(Field, usize)],
    constants: &'static [(Constant, u64)],
}

const fn bytes_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        #[expect(
            clippy::indexing_slicing,
            reason = "index is strictly less than equal slice lengths inside const fn"
        )]
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

#[expect(
    clippy::indexing_slicing,
    reason = "const verification fails the build on out-of-bounds index"
)]
const _: () = {
    let mut at = 0;
    while at < layouts_gen::GENERATED.len() {
        let entry = &layouts_gen::GENERATED[at];
        if let Some((base_ver, base_arch)) = entry.base {
            let mut found = false;
            let mut prev = 0;
            while prev < at {
                let cand = &layouts_gen::GENERATED[prev];
                if cand.arch as u8 == base_arch as u8
                    && bytes_eq(cand.version.as_bytes(), base_ver.as_bytes())
                {
                    found = true;
                    break;
                }
                prev += 1;
            }
            assert!(
                found,
                "a generated Bun layout's base must name an earlier entry in GENERATED"
            );
        }
        at += 1;
    }
};

impl Generated {
    fn layout(&self) -> Option<BunLayout> {
        let Some((base_ver, base_arch)) = self.base else {
            return BunLayout::from_generated(
                self.version,
                self.webkit_commit,
                self.arch,
                self.fields,
                self.constants,
            );
        };
        let mut layout = layouts_gen::GENERATED
            .iter()
            .find(|e| e.version == base_ver && e.arch == base_arch)?
            .layout()?;
        layout.apply_overrides(
            self.version,
            self.webkit_commit,
            self.arch,
            self.fields,
            self.constants,
        )?;
        Some(layout)
    }
}

const RUNTIME_MAGIC: &[u8; 4] = b"BNR1";

/// Target OS inferred from the Bun binary format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum TargetOs {
    Linux = 1,
    MacOs = 2,
    Other = 3,
}

impl TargetOs {
    const fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Linux),
            2 => Some(Self::MacOs),
            3 => Some(Self::Other),
            _ => None,
        }
    }
}

/// Bun runtime metadata extracted from the binary and stored in `USCOPEIM`.
#[allow(
    clippy::struct_excessive_bools,
    reason = "records independent binary metadata flags (musl, baseline, AOT symbols, native debug info)"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BunRuntime {
    pub version: Option<BunVersion>,
    pub version_string: Option<String>,
    pub webkit_commit: Option<String>,
    pub arch: Arch,
    pub os: TargetOs,
    pub is_musl: bool,
    pub is_baseline: bool,
    pub opcodes_section: Option<AddressRange<ImageAddress>>,
    pub llint_code_ranges: Vec<AddressRange<ImageAddress>>,
    pub aot_code_range: Option<AddressRange<ImageAddress>>,
    pub has_aot_symbols: bool,
    pub has_debug_info: bool,
    pub layout: Option<BunLayout>,
}

impl BunRuntime {
    /// Returns the exact official Bun `-profile.zip` debug archive name for
    /// this binary (for example `bun-linux-x64-profile.zip` or
    /// `bun-darwin-aarch64-profile.zip`).
    #[must_use]
    pub fn debug_archive_name(&self) -> Option<String> {
        let name = match (self.os, self.arch, self.is_musl, self.is_baseline) {
            (TargetOs::Linux, Arch::X86_64, false, false) => "bun-linux-x64-profile.zip",
            (TargetOs::Linux, Arch::X86_64, false, true) => "bun-linux-x64-baseline-profile.zip",
            (TargetOs::Linux, Arch::X86_64, true, false) => "bun-linux-x64-musl-profile.zip",
            (TargetOs::Linux, Arch::X86_64, true, true) => {
                "bun-linux-x64-musl-baseline-profile.zip"
            }
            (TargetOs::Linux, Arch::Aarch64, false, _) => "bun-linux-aarch64-profile.zip",
            (TargetOs::Linux, Arch::Aarch64, true, _) => "bun-linux-aarch64-musl-profile.zip",
            (TargetOs::MacOs, Arch::Aarch64, _, _) => "bun-darwin-aarch64-profile.zip",
            (TargetOs::MacOs, Arch::X86_64, _, false) => "bun-darwin-x64-profile.zip",
            (TargetOs::MacOs, Arch::X86_64, _, true) => "bun-darwin-x64-baseline-profile.zip",
            (TargetOs::Other, ..) => return None,
        };
        Some(name.to_owned())
    }

    /// Returns the official release tag string (for example `"bun-v1.5.0"`), if known.
    #[must_use]
    pub fn release_tag(&self) -> Option<String> {
        self.version.map(|v| format!("bun-v{v}"))
    }

    /// Returns a concise human-readable description of why no exact layout matched,
    /// when `self.layout.is_none()`.
    #[must_use]
    pub fn unsupported_reason(&self) -> Option<String> {
        if self.layout.is_some() {
            return None;
        }
        let supported = supported_versions(self.arch);
        let ver = self
            .version
            .map(|v| format!("Bun {v}"))
            .or_else(|| self.version_string.as_ref().map(|s| format!("Bun {s}")))
            .unwrap_or_else(|| "unknown Bun version".to_owned());
        if supported.is_empty() {
            Some(format!(
                "{ver} has no compiled layout for this architecture in this build of microscope"
            ))
        } else {
            Some(format!(
                "{ver} has no exact layout in this build of microscope (known: {supported})"
            ))
        }
    }

    /// Encodes this runtime descriptor for storage inside a `USCOPEIM` extension.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(512);
        out.extend_from_slice(RUNTIME_MAGIC);
        match self.version {
            Some(v) => {
                out.push(1);
                out.extend_from_slice(&v.major.to_le_bytes());
                out.extend_from_slice(&v.minor.to_le_bytes());
                out.extend_from_slice(&v.patch.to_le_bytes());
            }
            None => out.push(0),
        }
        encode_opt_str(&mut out, self.version_string.as_deref());
        encode_opt_str(&mut out, self.webkit_commit.as_deref());
        out.push(self.arch as u8);
        out.push(self.os as u8);
        let flags = u8::from(self.is_musl)
            | (u8::from(self.is_baseline) << 1)
            | (u8::from(self.has_aot_symbols) << 2)
            | (u8::from(self.has_debug_info) << 3);
        out.push(flags);
        encode_opt_range(&mut out, self.opcodes_section);
        encode_opt_range(&mut out, self.aot_code_range);
        match &self.layout {
            Some(layout) => {
                out.push(1);
                layout.encode_into(&mut out);
            }
            None => out.push(0),
        }
        let llint_count = u16::try_from(self.llint_code_ranges.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&llint_count.to_le_bytes());
        for range in self.llint_code_ranges.iter().take(usize::from(llint_count)) {
            out.extend_from_slice(&range.start.get().to_le_bytes());
            out.extend_from_slice(&range.end.get().to_le_bytes());
        }
        out
    }

    /// Decodes a runtime descriptor previously produced by [`Self::encode`].
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.get(..4) != Some(RUNTIME_MAGIC) {
            return None;
        }
        let mut pos = 4_usize;
        let version = match read_u8(bytes, &mut pos)? {
            0 => None,
            1 => {
                let major = crate::layout::read_u16(bytes, &mut pos)?;
                let minor = crate::layout::read_u16(bytes, &mut pos)?;
                let patch = crate::layout::read_u16(bytes, &mut pos)?;
                Some(BunVersion {
                    major,
                    minor,
                    patch,
                })
            }
            _ => return None,
        };
        let version_string = decode_opt_str(bytes, &mut pos)?;
        let webkit_commit = decode_opt_str(bytes, &mut pos)?;
        let arch = Arch::from_u8(read_u8(bytes, &mut pos)?)?;
        let os = TargetOs::from_u8(read_u8(bytes, &mut pos)?)?;
        let flags = read_u8(bytes, &mut pos)?;
        let is_musl = (flags & 1) != 0;
        let is_baseline = (flags & 2) != 0;
        let has_aot_symbols = (flags & 4) != 0;
        let has_debug_info = (flags & 8) != 0;
        let opcodes_section = decode_opt_range(bytes, &mut pos)?;
        let aot_code_range = decode_opt_range(bytes, &mut pos)?;
        let layout = match read_u8(bytes, &mut pos)? {
            0 => None,
            1 => Some(BunLayout::decode_from(bytes, &mut pos)?),
            _ => return None,
        };
        let mut llint_code_ranges = Vec::new();
        if pos < bytes.len() {
            let count = usize::from(crate::layout::read_u16(bytes, &mut pos)?);
            llint_code_ranges.reserve(count.min(16));
            for _ in 0..count {
                let start = crate::layout::read_u64(bytes, &mut pos)?;
                let end = crate::layout::read_u64(bytes, &mut pos)?;
                llint_code_ranges.push(AddressRange {
                    start: ImageAddress::new(start),
                    end: ImageAddress::new(end),
                });
            }
        }
        Some(Self {
            version,
            version_string,
            webkit_commit,
            arch,
            os,
            is_musl,
            is_baseline,
            opcodes_section,
            llint_code_ranges,
            aot_code_range,
            has_aot_symbols,
            has_debug_info,
            layout,
        })
    }
}

fn encode_opt_str(out: &mut Vec<u8>, value: Option<&str>) {
    match value {
        Some(s) => {
            out.push(1);
            write_str(out, s);
        }
        None => out.push(0),
    }
}

#[allow(
    clippy::option_option,
    reason = "outer Option signals decode error, inner Option represents encoded optional string"
)]
fn decode_opt_str(bytes: &[u8], pos: &mut usize) -> Option<Option<String>> {
    match read_u8(bytes, pos)? {
        0 => Some(None),
        1 => Some(Some(read_str(bytes, pos)?)),
        _ => None,
    }
}

fn encode_opt_range(out: &mut Vec<u8>, range: Option<AddressRange<ImageAddress>>) {
    match range {
        Some(r) => {
            out.push(1);
            out.extend_from_slice(&r.start.get().to_le_bytes());
            out.extend_from_slice(&r.end.get().to_le_bytes());
        }
        None => out.push(0),
    }
}

#[allow(
    clippy::option_option,
    reason = "outer Option signals decode error, inner Option represents encoded optional address range"
)]
fn decode_opt_range(bytes: &[u8], pos: &mut usize) -> Option<Option<AddressRange<ImageAddress>>> {
    match read_u8(bytes, pos)? {
        0 => Some(None),
        1 => {
            let start = read_u64(bytes, pos)?;
            let end = read_u64(bytes, pos)?;
            Some(Some(AddressRange {
                start: ImageAddress::new(start),
                end: ImageAddress::new(end),
            }))
        }
        _ => None,
    }
}

/// Returns `true` when `object` contains Bun runtime markers (sections present
/// in Bun binaries and `bun build --compile` executables across Linux and macOS).
#[must_use]
pub fn carries_runtime(object: &object::File<'_>) -> bool {
    object.sections().any(|section| {
        let Ok(name) = section.name() else {
            return false;
        };
        matches!(
            name,
            ".note.bun"
                | ".bun"
                | ".bun_builtins"
                | "__bun_builtins"
                | "__DATA,__jsc_opcodes"
                | "__jsc_opcodes"
        ) || (name == "__bun"
            && section
                .segment_name()
                .ok()
                .flatten()
                .is_some_and(|seg| seg == "__BUN"))
    })
}

/// Returns all compiled-in layouts for `arch`, ordered newest Bun release first.
#[must_use]
pub fn candidate_layouts(arch: Arch) -> Vec<BunLayout> {
    let mut out: Vec<(Option<BunVersion>, BunLayout)> = layouts_gen::GENERATED
        .iter()
        .filter(|entry| entry.arch == arch)
        .filter_map(|entry| Some((BunVersion::parse(entry.version), entry.layout()?)))
        .collect();
    out.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    out.into_iter().map(|(_, layout)| layout).collect()
}

/// Looks up an exact layout matching `webkit_commit` (preferred) or `version`.
#[must_use]
pub fn lookup_layout(
    version: Option<BunVersion>,
    webkit_commit: Option<&str>,
    arch: Arch,
) -> Option<BunLayout> {
    if let Some(commit) = webkit_commit
        && let Some(entry) = layouts_gen::GENERATED
            .iter()
            .find(|e| e.arch == arch && e.webkit_commit.eq_ignore_ascii_case(commit))
    {
        return entry.layout();
    }
    if let Some(ver) = version
        && let Some(entry) = layouts_gen::GENERATED
            .iter()
            .find(|e| e.arch == arch && BunVersion::parse(e.version) == Some(ver))
    {
        return entry.layout();
    }
    None
}

fn supported_versions(arch: Arch) -> String {
    let mut versions: Vec<&str> = layouts_gen::GENERATED
        .iter()
        .filter(|entry| entry.arch == arch)
        .map(|entry| entry.version)
        .collect();
    versions.sort_unstable();
    versions.dedup();
    versions.join(", ")
}

/// Extracts [`BunRuntime`] metadata from `object` (and optional companion debug object).
#[must_use]
pub fn runtime(
    object: &object::File<'_>,
    debug_object: Option<&object::File<'_>>,
) -> Option<BunRuntime> {
    if !carries_runtime(object) {
        return None;
    }

    let arch = match object.architecture() {
        Architecture::X86_64 => Arch::X86_64,
        Architecture::Aarch64 => Arch::Aarch64,
        _ => return None,
    };
    let os = match object.format() {
        BinaryFormat::Elf => TargetOs::Linux,
        BinaryFormat::MachO => TargetOs::MacOs,
        _ => TargetOs::Other,
    };

    let opcodes_section = find_opcodes_section(object);
    let llint_code_ranges = find_llint_code_ranges(object);
    let aot_code_range = find_aot_code_range(object);
    let has_aot_symbols = aot_code_range.is_some_and(|range| {
        has_symbols_in_range(object, range)
            || debug_object.is_some_and(|dbg| has_symbols_in_range(dbg, range))
    });
    let has_debug_info =
        has_native_debug_info(object) || debug_object.is_some_and(has_native_debug_info);

    let is_musl = object
        .section_by_name(".interp")
        .and_then(|s| s.data().ok())
        .is_some_and(|bytes| memmem::find(bytes, b"musl").is_some());

    let (version, version_string, webkit_commit, is_baseline) = scan_rodata_metadata(object, arch);
    let layout = lookup_layout(version, webkit_commit.as_deref(), arch);

    Some(BunRuntime {
        version,
        version_string,
        webkit_commit,
        arch,
        os,
        is_musl,
        is_baseline,
        opcodes_section,
        llint_code_ranges,
        aot_code_range,
        has_aot_symbols,
        has_debug_info,
        layout,
    })
}

fn find_opcodes_section(object: &object::File<'_>) -> Option<AddressRange<ImageAddress>> {
    for section in object.sections() {
        let Ok(name) = section.name() else {
            continue;
        };
        if matches!(name, "__DATA,__jsc_opcodes" | "__jsc_opcodes") && section.size() > 0 {
            let start = section.address();
            let end = start.checked_add(section.size())?;
            return Some(AddressRange {
                start: ImageAddress::new(start),
                end: ImageAddress::new(end),
            });
        }
    }
    None
}

fn find_llint_code_ranges(object: &object::File<'_>) -> Vec<AddressRange<ImageAddress>> {
    let mut ranges = Vec::new();
    for section in object.sections() {
        let Ok(name) = section.name() else {
            continue;
        };
        if matches!(
            name,
            "__jsc_int" | "__TEXT,__jsc_int" | "__jsc_bytecode" | "__TEXT,__jsc_bytecode"
        ) && section.size() > 0
            && let Some(end) = section.address().checked_add(section.size())
        {
            ranges.push(AddressRange {
                start: ImageAddress::new(section.address()),
                end: ImageAddress::new(end),
            });
        }
    }
    ranges.sort_by_key(|r| r.start.get());
    ranges
}

fn find_aot_code_range(object: &object::File<'_>) -> Option<AddressRange<ImageAddress>> {
    // Bun's AOT compiler places machine code inside the `.bun` section.
    // With `--aot-symbols`, `.bun` has `SHF_EXECINSTR` set directly (and on
    // Mach-O, `__BUN,__bun` or an executable segment overlaps it). Without
    // `--aot-symbols`, `.bun` is still mapped executable at runtime via `mmap`
    // and its payload lacks the plain-bundle `// @bun` JS prefix (starting with
    // an AOT header whose first 8 bytes equal `section_size - 8` followed by
    // zeroed header slots rather than JS source text).
    let bun_section = object.sections().find(|section| {
        let Ok(name) = section.name() else {
            return false;
        };
        name == ".bun"
            || (name == "__bun"
                && section
                    .segment_name()
                    .ok()
                    .flatten()
                    .is_some_and(|seg| seg == "__BUN"))
    })?;
    let sec_start = bun_section.address();
    let sec_size = bun_section.size();
    let sec_end = sec_start.checked_add(sec_size)?;
    if sec_start >= sec_end || sec_size <= 64 {
        return None;
    }

    let section_exec = match bun_section.flags() {
        object::SectionFlags::Elf { sh_flags } => (sh_flags & 4) != 0, // SHF_EXECINSTR
        object::SectionFlags::MachO { flags } => (flags & 0x8000_0000) != 0,
        _ => false,
    };
    if section_exec {
        return Some(AddressRange {
            start: ImageAddress::new(sec_start),
            end: ImageAddress::new(sec_end),
        });
    }

    for segment in object.segments() {
        let is_exec = match segment.flags() {
            object::SegmentFlags::Elf { p_flags } => (p_flags & 1) != 0,
            object::SegmentFlags::MachO { initprot, .. } => (initprot & 4) != 0,
            _ => false,
        };
        if !is_exec {
            continue;
        }
        let load_start = segment.address();
        let Some(load_end) = load_start.checked_add(segment.size()) else {
            continue;
        };
        let overlap_start = sec_start.max(load_start);
        let overlap_end = sec_end.min(load_end);
        if overlap_start < overlap_end {
            return Some(AddressRange {
                start: ImageAddress::new(overlap_start),
                end: ImageAddress::new(overlap_end),
            });
        }
    }

    // Plain `bun compile` (without `--aot-symbols`) leaves `.bun` non-exec in
    // ELF headers and `mmap`s the code pages `PROT_READ|PROT_EXEC` at startup.
    // Its `.bun` payload begins with `[len: u64][0_u64; 3]` (with non-zero
    // payload length) and ends with Bun's standalone trailer, distinguishing
    // it from zero-padded `__BUN,__bun` placeholder sections on macOS.
    if let Ok(data) = bun_section.data()
        && data.len() >= 4096
        && data.get(8..32) == Some(&[0_u8; 24])
        && data.ends_with(b"\n---- Bun! ----\n")
        && let Some(len_bytes) = data.get(..8).and_then(|s| <[u8; 8]>::try_from(s).ok())
    {
        let payload_len = u64::from_le_bytes(len_bytes);
        if payload_len >= 4096 && payload_len <= data.len() as u64 {
            return Some(AddressRange {
                start: ImageAddress::new(sec_start),
                end: ImageAddress::new(sec_end),
            });
        }
    }
    None
}

fn has_symbols_in_range(object: &object::File<'_>, range: AddressRange<ImageAddress>) -> bool {
    object.symbols().any(|sym| {
        let addr = sym.address();
        addr >= range.start.get()
            && addr < range.end.get()
            && sym.name().is_ok_and(|n| !n.is_empty())
    })
}

fn has_native_debug_info(object: &object::File<'_>) -> bool {
    object.sections().any(|section| {
        section
            .name()
            .is_ok_and(|name| matches!(name, ".debug_info" | "__debug_info" | ".zdebug_info"))
            && section.size() > 0
    })
}

fn scan_rodata_metadata(
    object: &object::File<'_>,
    arch: Arch,
) -> (Option<BunVersion>, Option<String>, Option<String>, bool) {
    let mut version: Option<BunVersion> = None;
    let mut version_string: Option<String> = None;
    let mut webkit_commit: Option<String> = None;
    let mut is_baseline = false;

    for section in object.sections() {
        let Ok(name) = section.name() else {
            continue;
        };
        if !matches!(
            name,
            ".rodata" | "__cstring" | "__const" | ".data.rel.ro" | ".note.bun"
        ) {
            continue;
        }
        let Ok(data) = section.data() else {
            continue;
        };

        if !is_baseline
            && (memmem::find(data, b"x64 baseline").is_some()
                || memmem::find(data, b"x64-baseline").is_some())
        {
            is_baseline = true;
        }

        if version.is_none()
            && let Some((parsed, raw)) = find_bun_version(data)
        {
            version = Some(parsed);
            version_string = Some(raw);
        }

        if webkit_commit.is_none() {
            webkit_commit = find_webkit_commit(data, arch);
        }
    }

    (version, version_string, webkit_commit, is_baseline)
}

fn find_bun_version(data: &[u8]) -> Option<(BunVersion, String)> {
    // Bun embeds strings like "Bun v1.5.0 (" and "bun-v1.5.0" in `.rodata` / `__cstring`.
    for needle in [b"Bun v".as_slice(), b"bun-v".as_slice(), b"Bun/".as_slice()] {
        for idx in memmem::find_iter(data, needle) {
            let start = idx + needle.len();
            let tail = data.get(start..start.saturating_add(32).min(data.len()))?;
            let len = tail
                .iter()
                .take_while(|&&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
                .count();
            if let Some(raw) = tail.get(..len).and_then(|s| std::str::from_utf8(s).ok())
                && let Some(ver) = BunVersion::parse(raw)
                && ver.major >= 1
                && ver.major < 10
            {
                return Some((ver, raw.to_owned()));
            }
        }
    }
    None
}

fn find_webkit_commit(data: &[u8], arch: Arch) -> Option<String> {
    // Fast exact match against known WebKit commits embedded in Bun's version banner.
    for entry in layouts_gen::GENERATED.iter().filter(|e| e.arch == arch) {
        if memmem::find(data, entry.webkit_commit.as_bytes()).is_some() {
            return Some(entry.webkit_commit.to_owned());
        }
    }
    // Generic fallback: look for `webkit-` followed by a 40-char lowercase hex SHA.
    for idx in memmem::find_iter(data, b"webkit-") {
        let start = idx + b"webkit-".len();
        if let Some(cand) = data.get(start..start + 40)
            && cand.iter().all(u8::is_ascii_hexdigit)
            && let Ok(s) = std::str::from_utf8(cand)
        {
            return Some(s.to_ascii_lowercase());
        }
    }
    None
}

/// Parsed Bun AOT `--aot-symbols` entry (`leafSpin path/to/file.ts:12` or `(module) app.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AotSymbol<'a> {
    pub function: &'a str,
    pub file: &'a str,
    pub line: u32,
}

/// Parses a Bun AOT symbol produced by `bun compile --aot-symbols`.
///
/// Returns `None` for AOT runtime stubs (such as `ThrowAtFault` or `PollAtLoop`)
/// which carry no source file path.
#[must_use]
pub fn parse_aot_symbol(raw: &str) -> Option<AotSymbol<'_>> {
    let trimmed = raw.trim();
    let (function, location) = trimmed.rsplit_once(' ')?;
    if function.is_empty() || location.is_empty() {
        return None;
    }
    let (file, line) = match location.rsplit_once(':') {
        Some((path, line_str)) if !path.is_empty() && !line_str.is_empty() => line_str
            .parse::<u32>()
            .map_or((location, 0), |line| (path, line)),
        _ => (location, 0),
    };
    if !looks_like_js_source(file) {
        return None;
    }
    Some(AotSymbol {
        function,
        file,
        line,
    })
}

fn looks_like_js_source(path: &str) -> bool {
    if path.starts_with("/$bunfs/") {
        return true;
    }
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|s| s.to_str());
    ext.is_some_and(|e| {
        e.eq_ignore_ascii_case("js")
            || e.eq_ignore_ascii_case("mjs")
            || e.eq_ignore_ascii_case("cjs")
            || e.eq_ignore_ascii_case("jsx")
            || e.eq_ignore_ascii_case("ts")
            || e.eq_ignore_ascii_case("mts")
            || e.eq_ignore_ascii_case("cts")
            || e.eq_ignore_ascii_case("tsx")
    })
}

/// Parsed JSC jitdump symbol name (`JSC-FTL: scoreAll#DkuXb9`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitDumpSymbol<'a> {
    pub function: &'a str,
    pub tier: &'a str,
}

/// Strips JSC's jitdump tier prefix and `#hash` suffix so one `JavaScript`
/// function appears as a single row across `LLInt`, Baseline, DFG, and FTL.
///
/// Returns `None` for non-JS entries (Wasm, `RegExp`, thunks, or plain native names).
#[must_use]
pub fn parse_jitdump_symbol(raw: &str) -> Option<JitDumpSymbol<'_>> {
    let (tier, rest) = [
        ("FTL", "JSC-FTL: "),
        ("DFG", "JSC-DFG: "),
        ("Baseline", "JSC-Baseline: "),
        ("LLInt", "JSC-LLInt: "),
        ("FTL", "FTL: "),
        ("DFG", "DFG: "),
        ("Baseline", "Baseline: "),
        ("LLInt", "LLInt: "),
    ]
    .into_iter()
    .find_map(|(tier, prefix)| raw.strip_prefix(prefix).map(|rest| (tier, rest)))?;

    let mut name = rest.trim();
    if let Some((before_hash, hash)) = name.rsplit_once('#')
        && !before_hash.is_empty()
        && hash.len() == 6
        && hash.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        name = before_hash;
    }
    if name.is_empty()
        || name.starts_with("cti_")
        || name.starts_with("llint_")
        || name.starts_with("wasm_")
    {
        return None;
    }
    Some(JitDumpSymbol {
        function: name,
        tier,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_layouts_are_complete_and_valid() {
        let layouts = candidate_layouts(Arch::X86_64);
        assert!(
            layouts.len() >= 2,
            "expected at least 1.4.5 and 1.5.0 x86_64 layouts"
        );
        // Sorted newest first.
        assert_eq!(layouts[0].version, "1.5.0");
        assert_eq!(layouts[1].version, "1.4.5");
        assert_ne!(
            layouts[0].field(Field::BaselineJitCodePcMap),
            layouts[1].field(Field::BaselineJitCodePcMap)
        );
    }

    #[test]
    fn bun_runtime_round_trips_binary_encoding() {
        let layout = lookup_layout(
            Some(BunVersion {
                major: 1,
                minor: 5,
                patch: 0,
            }),
            None,
            Arch::X86_64,
        )
        .expect("1.5.0 layout");
        let rt = BunRuntime {
            version: Some(BunVersion {
                major: 1,
                minor: 5,
                patch: 0,
            }),
            version_string: Some("1.5.0".to_owned()),
            webkit_commit: Some(layout.webkit_commit.clone()),
            arch: Arch::X86_64,
            os: TargetOs::Linux,
            is_musl: false,
            is_baseline: false,
            opcodes_section: Some(AddressRange {
                start: ImageAddress::new(0x1000),
                end: ImageAddress::new(0x3000),
            }),
            llint_code_ranges: vec![AddressRange {
                start: ImageAddress::new(0x1_073a_27c8),
                end: ImageAddress::new(0x1_073f_35f8),
            }],
            aot_code_range: Some(AddressRange {
                start: ImageAddress::new(0x9c00_0000),
                end: ImageAddress::new(0x9c04_0000),
            }),
            has_aot_symbols: true,
            has_debug_info: false,
            layout: Some(layout),
        };
        let encoded = rt.encode();
        let decoded = BunRuntime::decode(&encoded).expect("decode");
        assert_eq!(rt, decoded);
        assert_eq!(
            decoded.debug_archive_name().as_deref(),
            Some("bun-linux-x64-profile.zip")
        );
    }

    #[test]
    fn parses_aot_and_jitdump_symbols() {
        assert_eq!(
            parse_aot_symbol("leafSpin ../../../tmp/cpuaot.ts:1"),
            Some(AotSymbol {
                function: "leafSpin",
                file: "../../../tmp/cpuaot.ts",
                line: 1,
            })
        );
        assert_eq!(
            parse_aot_symbol("(module) app.ts"),
            Some(AotSymbol {
                function: "(module)",
                file: "app.ts",
                line: 0,
            })
        );
        assert_eq!(parse_aot_symbol("ThrowAtFault"), None);
        assert_eq!(parse_aot_symbol("PollAtLoop"), None);

        assert_eq!(
            parse_jitdump_symbol("JSC-FTL: scoreAll#DkuXb9"),
            Some(JitDumpSymbol {
                function: "scoreAll",
                tier: "FTL",
            })
        );
        assert_eq!(
            parse_jitdump_symbol("JSC-Baseline: (anonymous)#Ab12Cd"),
            Some(JitDumpSymbol {
                function: "(anonymous)",
                tier: "Baseline",
            })
        );
        assert_eq!(parse_jitdump_symbol("JSC-RegExp: foo"), None);
        assert_eq!(parse_jitdump_symbol("JSC-FTL: llint_op_call#Ab12Cd"), None);
    }

    #[test]
    fn debug_archive_names_match_official_bun_releases() {
        let base = BunRuntime {
            version: Some(BunVersion {
                major: 1,
                minor: 5,
                patch: 0,
            }),
            version_string: Some("1.5.0".to_owned()),
            webkit_commit: None,
            arch: Arch::X86_64,
            os: TargetOs::Linux,
            is_musl: false,
            is_baseline: false,
            opcodes_section: None,
            llint_code_ranges: Vec::new(),
            aot_code_range: None,
            has_aot_symbols: false,
            has_debug_info: false,
            layout: None,
        };
        assert_eq!(
            base.debug_archive_name().as_deref(),
            Some("bun-linux-x64-profile.zip")
        );
        assert_eq!(
            BunRuntime {
                is_musl: true,
                is_baseline: true,
                ..base.clone()
            }
            .debug_archive_name()
            .as_deref(),
            Some("bun-linux-x64-musl-baseline-profile.zip")
        );
        assert_eq!(
            BunRuntime {
                os: TargetOs::MacOs,
                arch: Arch::Aarch64,
                ..base
            }
            .debug_archive_name()
            .as_deref(),
            Some("bun-darwin-aarch64-profile.zip")
        );
    }

    #[test]
    fn extracts_metadata_from_pinned_bun_binaries() {
        let Some(root) = std::env::var_os("MICROSCOPE_BUN") else {
            return;
        };
        for ver in ["1.4.5", "1.5.0"] {
            let path = std::path::PathBuf::from(&root).join(ver).join("bun");
            if !path.is_file() {
                continue;
            }
            let bytes = std::fs::read(&path).expect("read pinned bun");
            let file = object::File::parse(bytes.as_slice()).expect("parse bun binary");
            assert!(carries_runtime(&file), "carries_runtime failed for {ver}");
            let rt = runtime(&file, None).expect("extract BunRuntime");
            assert_eq!(
                rt.version,
                BunVersion::parse(ver),
                "version mismatch for {ver}: {rt:?}"
            );
            assert!(
                rt.opcodes_section.is_some(),
                "missing __jsc_opcodes section for {ver}"
            );
            assert!(
                rt.aot_code_range.is_none(),
                "plain bun {ver} should not report AOT code"
            );
            assert!(
                rt.layout.is_some(),
                "missing exact layout for {ver} ({:?})",
                rt.arch
            );
        }
    }
}
