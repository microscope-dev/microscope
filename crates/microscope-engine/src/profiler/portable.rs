//! Portable offline disassembly (`--self-contained`) and relocated executable
//! resolution (`--binary <PATH>`) with cryptographic digest and build-ID checks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::Profile;
use super::annotate::{
    CodeLine, Disassembly, InstructionWeights, TextSymbolSpan, collect_text_symbol_spans,
    decode_symbol_block, move_weight_back, place_lines_file, read_symbol_code, target_for_object,
};
use crate::capture::CaptureBuilder;
use crate::capture::records::{FrameKind, NONE};
use crate::disassembly::{AssemblySyntax, ControlFlow, decoder_for};
use crate::{Architecture, ByteOrder, PointerWidth, TargetDescription, TargetOs};

pub const PORTABLE_MANIFEST_SETTING: &str = "portable manifest";
pub const PORTABLE_CODE_SETTING: &str = "portable code";
pub const PORTABLE_SOURCE_SETTING: &str = "portable source";
const MAX_SOURCE_FILE_BYTES: usize = 512 * 1024;
const MAX_TOTAL_SOURCE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortableModuleSummary {
    pub path: String,
    pub build_id: Option<String>,
    pub digest: String,
    pub spans: usize,
    pub code_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortableOmittedModule {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortableManifest {
    pub included: Vec<PortableModuleSummary>,
    pub omitted: Vec<PortableOmittedModule>,
    pub total_code_bytes: usize,
    pub source_text_included: bool,
    pub source_files_included: usize,
    pub total_source_bytes: usize,
}

impl PortableManifest {
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "included": self.included.iter().map(|m| serde_json::json!({
                "path": m.path,
                "build_id": m.build_id,
                "digest": m.digest,
                "spans": m.spans,
                "code_bytes": m.code_bytes,
            })).collect::<Vec<_>>(),
            "omitted": self.omitted.iter().map(|m| serde_json::json!({
                "path": m.path,
                "reason": m.reason,
            })).collect::<Vec<_>>(),
            "total_code_bytes": self.total_code_bytes,
            "source_text_included": self.source_text_included,
            "source_files_included": self.source_files_included,
            "total_source_bytes": self.total_source_bytes,
        })
    }
}

struct PortableSpan {
    symbol: String,
    start: u64,
    bytes: Vec<u8>,
    lines: BTreeMap<u64, Vec<CodeLine>>,
    targets: BTreeMap<u64, String>,
}

struct PortableModule {
    path: String,
    build_id: Option<String>,
    digest: String,
    arch: String,
    os: String,
    spans: Vec<PortableSpan>,
}

fn hex_bytes(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn decode_hex_bytes(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    let raw = hex.as_bytes();
    let mut idx = 0;
    while idx < raw.len() {
        let pair = std::str::from_utf8(raw.get(idx..idx + 2)?).ok()?;
        let byte = u8::from_str_radix(pair, 16).ok()?;
        out.push(byte);
        idx += 2;
    }
    Some(out)
}

fn identity_tag(digest: [u8; 16], build_id: Option<&str>) -> String {
    let hex_digest = hex_bytes(&digest);
    match build_id {
        Some(bid) if !bid.is_empty() => format!("digest {hex_digest}, build-id {bid}"),
        _ => format!("digest {hex_digest}"),
    }
}

fn file_build_id(file: &std::fs::File, len: u64) -> Option<String> {
    let cache = crate::debug_info::elf_file::read_cache(file, len);
    let parsed = crate::debug_info::macho::parse_native_read_ref(&cache).ok()?;
    crate::process_atlas::image_map::object_build_id(&parsed)
}

fn collect_candidate_files(inputs: &[PathBuf]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for input in inputs {
        if input.is_file() {
            files.push(input.clone());
            continue;
        }
        if input.is_dir()
            && let Ok(entries) = std::fs::read_dir(input)
        {
            for entry in entries.flatten().take(512) {
                let path = entry.path();
                if path.is_file() {
                    files.push(path);
                } else if path.is_dir()
                    && let Ok(sub) = std::fs::read_dir(&path)
                {
                    for child in sub.flatten().take(256) {
                        let cp = child.path();
                        if cp.is_file() {
                            files.push(cp);
                        }
                    }
                }
            }
        }
    }
    files
}

/// Resolves an on-disk binary for a recorded module, checking user-supplied
/// `--binary` paths first (by digest or build ID) and then the original path.
pub(super) fn resolve_module_binary(
    recorded_path: &str,
    expected_build_id: Option<&str>,
    expected_digest: [u8; 16],
    symbol: &str,
    binaries: &[PathBuf],
) -> Result<(String, std::fs::File, u64, [u8; 16]), String> {
    let expected_desc = identity_tag(expected_digest, expected_build_id);

    if !binaries.is_empty() {
        let mut seen_identities = Vec::new();
        for candidate in collect_candidate_files(binaries) {
            let Ok((file, len)) = crate::debug_info::elf_file::open_checked(&candidate) else {
                continue;
            };
            let Ok(actual_digest) = crate::debug_info::elf_file::streaming_digest(&file, len)
            else {
                continue;
            };
            if actual_digest == expected_digest {
                return Ok((
                    candidate.to_string_lossy().into_owned(),
                    file,
                    len,
                    actual_digest,
                ));
            }
            let actual_bid = file_build_id(&file, len);
            if let (Some(expected), Some(actual)) = (expected_build_id, actual_bid.as_deref())
                && expected.eq_ignore_ascii_case(actual)
            {
                return Ok((
                    candidate.to_string_lossy().into_owned(),
                    file,
                    len,
                    actual_digest,
                ));
            }
            seen_identities.push(format!(
                "{} ({})",
                candidate.display(),
                identity_tag(actual_digest, actual_bid.as_deref())
            ));
        }

        let found_desc = if seen_identities.is_empty() {
            "none of the supplied --binary paths were readable files".to_owned()
        } else {
            format!(
                "supplied binaries did not match: {}",
                seen_identities.join("; ")
            )
        };
        return Err(format!(
            "cannot locate {recorded_path} (expected {expected_desc}): {found_desc}"
        ));
    }

    let path = Path::new(recorded_path);
    match crate::debug_info::elf_file::open_checked(path) {
        Ok((file, len)) => {
            let actual_digest = crate::debug_info::elf_file::streaming_digest(&file, len)
                .map_err(|error| format!("{recorded_path} cannot be read: {error}"))?;
            if actual_digest != expected_digest {
                let actual_bid = file_build_id(&file, len);
                let actual_desc = identity_tag(actual_digest, actual_bid.as_deref());
                return Err(format!(
                    "{recorded_path} has changed since it was recorded \
                     (expected {expected_desc}, found {actual_desc}); \
                     pass --binary <PATH> pointing to the recorded build"
                ));
            }
            Ok((recorded_path.to_owned(), file, len, actual_digest))
        }
        Err(error) => Err(format!(
            "{recorded_path} cannot be read ({error}); expected {expected_desc}. \
             Recover offline with: microscope profile <FILE> --binary <PATH> --disassemble {symbol}"
        )),
    }
}

fn portable_module_to_json(module: &PortableModule) -> serde_json::Value {
    serde_json::json!({
        "path": module.path,
        "build_id": module.build_id,
        "digest": module.digest,
        "arch": module.arch,
        "os": module.os,
        "spans": module.spans.iter().map(|s| {
            let lines: serde_json::Map<String, serde_json::Value> = s.lines.iter().map(|(addr, entries)| {
                let arr = entries.iter().map(|l| serde_json::json!({
                    "function": l.function,
                    "file": l.file,
                    "line": l.line,
                })).collect();
                (addr.to_string(), serde_json::Value::Array(arr))
            }).collect();
            let targets: serde_json::Map<String, serde_json::Value> = s.targets.iter().map(|(addr, name)| {
                (addr.to_string(), serde_json::Value::String(name.clone()))
            }).collect();
            serde_json::json!({
                "symbol": s.symbol,
                "start": s.start,
                "bytes": hex_bytes(&s.bytes),
                "lines": lines,
                "targets": targets,
            })
        }).collect::<Vec<_>>(),
    })
}

fn portable_module_from_json(value: &serde_json::Value) -> Option<PortableModule> {
    let obj = value.as_object()?;
    let spans = obj
        .get("spans")?
        .as_array()?
        .iter()
        .filter_map(|item| {
            let o = item.as_object()?;
            let symbol = o.get("symbol")?.as_str()?.to_owned();
            let start = o.get("start")?.as_u64()?;
            let bytes = decode_hex_bytes(o.get("bytes")?.as_str()?)?;
            let mut lines = BTreeMap::new();
            if let Some(line_map) = o.get("lines").and_then(serde_json::Value::as_object) {
                for (k, v) in line_map {
                    let Ok(addr) = k.parse::<u64>() else { continue };
                    let entries: Vec<CodeLine> = v
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|entry| {
                            let eo = entry.as_object()?;
                            Some(CodeLine {
                                function: eo.get("function")?.as_str()?.to_owned(),
                                file: eo
                                    .get("file")
                                    .and_then(serde_json::Value::as_str)
                                    .map(str::to_owned),
                                line: u32::try_from(eo.get("line")?.as_u64()?).ok()?,
                            })
                        })
                        .collect();
                    if !entries.is_empty() {
                        lines.insert(addr, entries);
                    }
                }
            }
            let mut targets = BTreeMap::new();
            if let Some(tmap) = o.get("targets").and_then(serde_json::Value::as_object) {
                for (k, v) in tmap {
                    if let (Ok(addr), Some(name)) = (k.parse::<u64>(), v.as_str()) {
                        targets.insert(addr, name.to_owned());
                    }
                }
            }
            Some(PortableSpan {
                symbol,
                start,
                bytes,
                lines,
                targets,
            })
        })
        .collect();
    Some(PortableModule {
        path: obj.get("path")?.as_str()?.to_owned(),
        build_id: obj
            .get("build_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        digest: obj.get("digest")?.as_str()?.to_owned(),
        arch: obj.get("arch")?.as_str()?.to_owned(),
        os: obj.get("os")?.as_str()?.to_owned(),
        spans,
    })
}

fn target_from_portable(arch: &str, os: &str) -> TargetDescription {
    let target_os = if os == "macos" {
        TargetOs::Macos
    } else {
        TargetOs::Linux
    };
    if arch == "aarch64" {
        TargetDescription {
            architecture: Architecture::Aarch64,
            os: target_os,
            byte_order: ByteOrder::Little,
            pointer_width: PointerWidth::Bits64,
        }
    } else {
        TargetDescription {
            os: target_os,
            ..TargetDescription::X86_64
        }
    }
}

/// Decodes a function's annotated disassembly directly from portable embedded
/// module data stored inside a `--self-contained` capture.
pub(super) fn decode_portable_module(
    profile: &Profile,
    module_path: &str,
    expected_digest: [u8; 16],
    mut addresses: BTreeMap<u64, (u64, u64)>,
    syntax: AssemblySyntax,
    weights: InstructionWeights,
) -> Option<Result<(Disassembly, Option<String>), String>> {
    let raw = profile.setting(PORTABLE_CODE_SETTING)?;
    let arr = serde_json::from_str::<serde_json::Value>(raw).ok()?;
    let expected_hex = hex_bytes(&expected_digest);
    let module = arr
        .as_array()?
        .iter()
        .filter_map(portable_module_from_json)
        .find(|m| m.digest == expected_hex || m.path == module_path)?;

    let target = target_from_portable(&module.arch, &module.os);
    let mut decoder = match decoder_for(target, syntax) {
        Ok(d) => d,
        Err(error) => return Some(Err(error.to_string())),
    };

    let mut blocks = Vec::new();
    let mut all_flows: Vec<Vec<ControlFlow>> = Vec::new();
    let mut pending_targets: Vec<(usize, usize, u64)> = Vec::new();
    let mut merged_targets: BTreeMap<u64, String> = BTreeMap::new();

    for span in &module.spans {
        let end = span.start.saturating_add(span.bytes.len() as u64);
        if addresses.range(span.start..end).next().is_none() {
            continue;
        }
        let dummy_span = TextSymbolSpan {
            start: span.start,
            size: span.bytes.len() as u64,
            section_index: object::SectionIndex(0),
            name: &span.symbol,
        };
        let block_idx = blocks.len();
        let (mut block, flows) = match decode_symbol_block(
            &dummy_span,
            &span.bytes,
            &mut *decoder,
            block_idx,
            &mut addresses,
            &mut pending_targets,
        ) {
            Ok(pair) => pair,
            Err(error) => return Some(Err(error)),
        };
        for instr in &mut block.instructions {
            if let Some(lines) = span.lines.get(&instr.address) {
                instr.lines.clone_from(lines);
            }
        }
        for (&addr, name) in &span.targets {
            merged_targets.entry(addr).or_insert_with(|| name.clone());
        }
        blocks.push(block);
        all_flows.push(flows);
    }

    let target_set: BTreeSet<u64> = pending_targets.iter().map(|&(_, _, addr)| addr).collect();
    for (block_idx, instr_idx, target_addr) in pending_targets {
        if let Some(block) = blocks.get_mut(block_idx)
            && let Some(instr) = block.instructions.get_mut(instr_idx)
        {
            instr.target = merged_targets.get(&target_addr).cloned();
        }
    }
    if weights == InstructionWeights::Previous {
        for (block, flows) in blocks.iter_mut().zip(&all_flows) {
            move_weight_back(&mut block.instructions, flows, &target_set);
        }
    }

    let unplaced = addresses
        .into_iter()
        .map(|(addr, (own, total))| (addr, own, total))
        .collect();
    Some(Ok((
        Disassembly {
            weight: 0,
            module: module.path,
            blocks,
            unplaced,
            unlined: None,
            inlined_into: None,
            weights,
        },
        None,
    )))
}

/// Returns the parsed JSON portable manifest if this profile was recorded
/// with `--self-contained`.
#[must_use]
pub(super) fn portable_manifest(profile: &Profile) -> Option<serde_json::Value> {
    let raw = profile.setting(PORTABLE_MANIFEST_SETTING)?;
    serde_json::from_str(raw).ok()
}

/// Bundles machine code and line annotations for every sampled native
/// function into the capture so annotated disassembly works offline after
/// the recording machine disappears. Source file text is only embedded
/// when `include_source` is explicitly `true`.
#[expect(
    clippy::too_many_lines,
    reason = "extracts sampled module spans, DWARF lines, branch targets, and optional source text"
)]
pub(super) fn bundle_portable_code(
    profile: &mut Profile,
    include_source: bool,
) -> PortableManifest {
    let capture = &profile.capture;
    let mut by_module: BTreeMap<u32, BTreeSet<u64>> = BTreeMap::new();
    for frame in &capture.frames {
        if frame.kind == FrameKind::Native as u8 && frame.module != NONE {
            by_module
                .entry(frame.module)
                .or_default()
                .insert(frame.address);
        }
    }

    let mut included = Vec::new();
    let mut omitted = Vec::new();
    let mut bundled_modules = Vec::new();
    let mut total_code_bytes = 0usize;
    let mut referenced_sources: BTreeSet<String> = BTreeSet::new();

    for (module_idx, sampled_addrs) in by_module {
        let Some(record) = capture.modules.get(module_idx as usize) else {
            continue;
        };
        let path = capture.string(record.path).to_owned();
        if path.starts_with('[') {
            omitted.push(PortableOmittedModule {
                path,
                reason: "synthetic or kernel pseudo-mapping".to_owned(),
            });
            continue;
        }
        if record.digest == [0; 16] {
            omitted.push(PortableOmittedModule {
                path,
                reason: "no on-disk file digest recorded".to_owned(),
            });
            continue;
        }
        let build_id =
            (record.build_id != NONE).then(|| capture.string(record.build_id).to_owned());
        let Ok((opened, len)) = crate::debug_info::elf_file::open_checked(Path::new(&path)) else {
            omitted.push(PortableOmittedModule {
                path,
                reason: "file unreadable at bundle time".to_owned(),
            });
            continue;
        };
        let Ok(digest) = crate::debug_info::elf_file::streaming_digest(&opened, len) else {
            omitted.push(PortableOmittedModule {
                path,
                reason: "digest unreadable at bundle time".to_owned(),
            });
            continue;
        };
        if digest != record.digest {
            omitted.push(PortableOmittedModule {
                path,
                reason: "file changed on disk before bundling".to_owned(),
            });
            continue;
        }

        let cache = crate::debug_info::elf_file::read_cache(&opened, len);
        let Ok(file) = crate::debug_info::macho::parse_native_read_ref(&cache) else {
            omitted.push(PortableOmittedModule {
                path,
                reason: "object format could not be parsed".to_owned(),
            });
            continue;
        };

        let target = target_for_object(&file);
        let Ok(mut decoder) = decoder_for(target, AssemblySyntax::Intel) else {
            omitted.push(PortableOmittedModule {
                path,
                reason: "unsupported architecture for disassembly".to_owned(),
            });
            continue;
        };

        let all_spans = collect_text_symbol_spans(&file);
        let mut chosen: Vec<&TextSymbolSpan<'_>> = Vec::new();
        let mut seen_starts: BTreeSet<u64> = BTreeSet::new();
        for span in &all_spans {
            let end = span.start.saturating_add(span.size);
            if sampled_addrs.range(span.start..end).next().is_some()
                && seen_starts.insert(span.start)
            {
                chosen.push(span);
            }
        }
        if chosen.is_empty() {
            omitted.push(PortableOmittedModule {
                path,
                reason: "no text symbol spans matched sampled addresses".to_owned(),
            });
            continue;
        }

        let mut temp_blocks = Vec::new();
        let mut span_bytes: Vec<(&TextSymbolSpan<'_>, Vec<u8>)> = Vec::new();
        let mut pending_targets = Vec::new();
        for span in chosen {
            let Some(code) = read_symbol_code(&file, span) else {
                continue;
            };
            let mut dummy_addrs = BTreeMap::new();
            let block_idx = temp_blocks.len();
            if let Ok((block, _)) = decode_symbol_block(
                span,
                &code,
                &mut *decoder,
                block_idx,
                &mut dummy_addrs,
                &mut pending_targets,
            ) {
                temp_blocks.push(block);
                span_bytes.push((span, code));
            }
        }

        // Resolve branch targets & DWARF line info while the file is still on disk.
        super::annotate::resolve_branch_targets_pub(&all_spans, &mut temp_blocks, pending_targets);
        let mut temp_disasm = Disassembly {
            weight: 0,
            module: path.clone(),
            blocks: temp_blocks,
            unplaced: Vec::new(),
            unlined: None,
            inlined_into: None,
            weights: InstructionWeights::Sampled,
        };
        let _ = place_lines_file(&path, &opened, len, digest, &mut temp_disasm);

        let mut module_code_bytes = 0usize;
        let mut portable_spans = Vec::with_capacity(span_bytes.len());
        for ((span, code), block) in span_bytes.into_iter().zip(temp_disasm.blocks) {
            module_code_bytes = module_code_bytes.saturating_add(code.len());
            let mut lines = BTreeMap::new();
            let mut targets = BTreeMap::new();
            for instr in block.instructions {
                if !instr.lines.is_empty() {
                    for l in &instr.lines {
                        if let Some(f) = &l.file {
                            referenced_sources.insert(f.clone());
                        }
                    }
                    lines.insert(instr.address, instr.lines);
                }
                if let Some(t) = instr.target {
                    targets.insert(instr.address, t);
                }
            }
            portable_spans.push(PortableSpan {
                symbol: span.name.to_owned(),
                start: span.start,
                bytes: code,
                lines,
                targets,
            });
        }

        total_code_bytes = total_code_bytes.saturating_add(module_code_bytes);
        let digest_hex = hex_bytes(&digest);
        included.push(PortableModuleSummary {
            path: path.clone(),
            build_id: build_id.clone(),
            digest: digest_hex.clone(),
            spans: portable_spans.len(),
            code_bytes: module_code_bytes,
        });
        bundled_modules.push(PortableModule {
            path,
            build_id,
            digest: digest_hex,
            arch: match target.architecture {
                Architecture::Aarch64 => "aarch64".to_owned(),
                Architecture::X86_64 => "x86_64".to_owned(),
            },
            os: match target.os {
                TargetOs::Macos => "macos".to_owned(),
                TargetOs::Linux => "linux".to_owned(),
            },
            spans: portable_spans,
        });
    }

    let mut source_map: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
    let mut total_source_bytes = 0usize;
    if include_source {
        for src_path in referenced_sources {
            if total_source_bytes >= MAX_TOTAL_SOURCE_BYTES {
                break;
            }
            if let Ok(text) = std::fs::read_to_string(&src_path)
                && text.len() <= MAX_SOURCE_FILE_BYTES
                && total_source_bytes.saturating_add(text.len()) <= MAX_TOTAL_SOURCE_BYTES
            {
                total_source_bytes = total_source_bytes.saturating_add(text.len());
                source_map.insert(src_path, serde_json::Value::String(text));
            }
        }
    }

    let manifest = PortableManifest {
        included,
        omitted,
        total_code_bytes,
        source_text_included: include_source,
        source_files_included: source_map.len(),
        total_source_bytes,
    };

    let mut builder = CaptureBuilder::new();
    builder.absorb(&profile.capture);
    if let Ok(manifest_json) = serde_json::to_string(&manifest.to_json()) {
        builder.setting(PORTABLE_MANIFEST_SETTING, &manifest_json);
    }
    let code_json_val = serde_json::Value::Array(
        bundled_modules
            .iter()
            .map(portable_module_to_json)
            .collect(),
    );
    if let Ok(code_json) = serde_json::to_string(&code_json_val) {
        builder.setting(PORTABLE_CODE_SETTING, &code_json);
    }
    if include_source
        && !source_map.is_empty()
        && let Ok(src_json) = serde_json::to_string(&serde_json::Value::Object(source_map))
    {
        builder.setting(PORTABLE_SOURCE_SETTING, &src_json);
    }
    profile.capture = std::sync::Arc::new(builder.finish());
    manifest
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::builder::LineInput;
    use crate::capture::records::role_number;
    use crate::model::{CodeRole, Pid, Tid};

    fn make_profile_for_binary(binary_path: &Path) -> (Profile, String) {
        let (file, len) =
            crate::debug_info::elf_file::open_checked(binary_path).expect("open test binary");
        let digest =
            crate::debug_info::elf_file::streaming_digest(&file, len).expect("digest test binary");
        let build_id = file_build_id(&file, len);
        let cache = crate::debug_info::elf_file::read_cache(&file, len);
        let parsed =
            crate::debug_info::macho::parse_native_read_ref(&cache).expect("parse test binary");
        let spans = collect_text_symbol_spans(&parsed);
        let span = spans
            .into_iter()
            .find(|s| s.size >= 8 && s.size <= 4096 && !s.name.contains('\0'))
            .expect("at least one text symbol in test binary");
        let display =
            crate::demangle::qualified_name(span.name).unwrap_or_else(|| span.name.to_owned());

        let mut builder = CaptureBuilder::new();
        builder.setting("weight", "nanoseconds");
        let thread = builder.thread(Pid::new(100), Tid::new(100), 0);
        let module = builder.module(
            &binary_path.to_string_lossy(),
            build_id.as_deref(),
            digest,
            len,
        );
        let frame = builder.frame(FrameKind::Native, module, span.start, 0);
        builder.symbolize(
            frame,
            module,
            &[LineInput {
                function: &display,
                file: Some("portable_test.rs"),
                line: 1,
                column: 0,
                declared: None,
                role: role_number(CodeRole::Ordinary),
            }],
        );
        let stack = builder.stack(&[frame]);
        builder.sample(thread, 1_000, 500_000_000, stack, NONE);
        (Profile::from_capture(builder.finish()), display)
    }

    #[test]
    fn self_contained_bundle_disassembles_offline_after_binary_is_deleted() {
        let dir = std::env::temp_dir().join(format!(
            "microscope-portable-self-contained-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let exe = std::env::current_exe().expect("current test exe");
        let copied = dir.join("ephemeral_workload");
        std::fs::copy(&exe, &copied).expect("copy test exe");

        let (mut profile, symbol) = make_profile_for_binary(&copied);
        let manifest = profile.bundle_portable_code(false);
        assert_eq!(manifest.included.len(), 1);
        assert!(manifest.total_code_bytes > 0);
        assert!(!manifest.source_text_included);

        // Save to disk, destroy the original binary, then reload offline.
        let usprof = dir.join("portable.usprof");
        profile.write(&usprof).expect("write portable usprof");
        std::fs::remove_file(&copied).expect("delete original binary");
        assert!(!copied.exists());

        let reloaded = Profile::read(&usprof)
            .expect("read portable usprof")
            .profile;
        assert!(reloaded.portable_manifest().is_some());
        let query = crate::analysis::Query::default();
        let intel = reloaded
            .disassemble_with_binaries(&query, &symbol, AssemblySyntax::Intel, false, &[])
            .expect("offline Intel disassembly succeeds");
        assert!(!intel.blocks.is_empty());
        assert!(!intel.blocks[0].instructions.is_empty());
        assert_eq!(intel.weight, 500_000_000);

        let att = reloaded
            .disassemble_with_binaries(&query, &symbol, AssemblySyntax::Att, false, &[])
            .expect("offline AT&T disassembly succeeds");
        assert!(!att.blocks.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn relocated_binary_matches_by_identity_and_rejects_mismatched_original() {
        let dir = std::env::temp_dir().join(format!(
            "microscope-portable-relocated-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("artifacts")).unwrap();

        let exe = std::env::current_exe().expect("current test exe");
        let original = dir.join("original_bin");
        let relocated = dir.join("artifacts/relocated_bin");
        std::fs::copy(&exe, &original).expect("copy test exe");

        let (profile, symbol) = make_profile_for_binary(&original);
        std::fs::rename(&original, &relocated).expect("relocate binary");
        let query = crate::analysis::Query::default();

        // Missing file error names module, expected identity, and recovery command.
        let missing_err = profile
            .disassemble_with_binaries(&query, &symbol, AssemblySyntax::Intel, false, &[])
            .expect_err("missing binary should fail");
        assert!(
            missing_err.contains("original_bin")
                && missing_err.contains("expected digest")
                && missing_err.contains("--binary"),
            "{missing_err}"
        );

        // Relocated file (direct path and containing directory) succeeds.
        let via_file = profile
            .disassemble_with_binaries(
                &query,
                &symbol,
                AssemblySyntax::Intel,
                false,
                std::slice::from_ref(&relocated),
            )
            .expect("relocated file matches");
        assert!(!via_file.blocks.is_empty());

        let via_dir = profile
            .disassemble_with_binaries(
                &query,
                &symbol,
                AssemblySyntax::Intel,
                false,
                &[dir.join("artifacts")],
            )
            .expect("relocated directory matches");
        assert!(!via_dir.blocks.is_empty());

        // Different build placed at original path is rejected with identity mismatch.
        std::fs::write(&original, b"different build bytes").expect("write decoy file");
        let mismatch_err = profile
            .disassemble_with_binaries(&query, &symbol, AssemblySyntax::Intel, false, &[])
            .expect_err("mismatched file at original path must be rejected");
        assert!(
            mismatch_err.contains("has changed since it was recorded")
                && mismatch_err.contains("expected digest")
                && mismatch_err.contains("found digest"),
            "{mismatch_err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn text_symbol_spans_stay_within_section_bounds_and_skip_macho_header() {
        use object::{Object as _, ObjectSection as _};

        let exe = std::env::current_exe().expect("current test exe");
        let (file, len) = crate::debug_info::elf_file::open_checked(&exe).expect("open test exe");
        let cache = crate::debug_info::elf_file::read_cache(&file, len);
        let parsed =
            crate::debug_info::macho::parse_native_read_ref(&cache).expect("parse test exe");
        let spans = collect_text_symbol_spans(&parsed);
        assert!(!spans.is_empty(), "expected text symbol spans in test exe");

        for span in &spans {
            assert!(
                span.name != "_mh_execute_header" && span.name != "__mh_execute_header",
                "Mach-O header symbol must not appear in text spans: {} @ {:#x}",
                span.name,
                span.start
            );
            let sec = parsed
                .section_by_index(span.section_index)
                .expect("span section must exist");
            let sec_start = sec.address();
            let sec_end = sec_start.saturating_add(sec.size());
            assert!(
                span.start >= sec_start && span.start.saturating_add(span.size) <= sec_end,
                "span {} [{:#x}..{:#x}) outside section [{:#x}..{:#x})",
                span.name,
                span.start,
                span.start.saturating_add(span.size),
                sec_start,
                sec_end,
            );
        }

        // Confirm the first several spans actually read code bytes cleanly.
        for span in spans.iter().take(16) {
            assert!(
                read_symbol_code(&parsed, span).is_some(),
                "expected readable code bytes for span {}",
                span.name
            );
        }
    }
}
