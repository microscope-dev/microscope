pub mod lifecycle;
pub mod sampler;

/// Returns `1` on kernels >= 5.17 where `bpf_loop` is available, letting BPF walkers avoid
/// bounded unrolled loops that bloat verifier complexity.
#[must_use]
pub fn loop_helper() -> u32 {
    use aya::util::KernelVersion;
    u32::from(KernelVersion::current().is_ok_and(|version| version >= KernelVersion::new(5, 17, 0)))
}

/// Loads a program again if a signal interrupted the kernel verifying it, which it
/// reports as `EAGAIN`.
pub fn uninterrupted<E: std::error::Error + 'static>(
    mut load: impl FnMut() -> Result<(), E>,
) -> Result<(), E> {
    const ATTEMPTS: usize = 5;
    let interrupted = |error: &E| {
        let source = std::error::Error::source(error);
        let system = source.and_then(|source| source.downcast_ref::<std::io::Error>());
        system.is_some_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)
    };

    for _ in 1..ATTEMPTS {
        match load() {
            Err(error) if interrupted(&error) => {}
            done => return done,
        }
    }
    load()
}

#[cfg(test)]
#[must_use]
pub fn btf_structs(object: &[u8]) -> std::collections::BTreeMap<String, (u32, Vec<(String, u32)>)> {
    use object::{Object as _, ObjectSection as _};
    let file = object::File::parse(object).expect("the object parses");
    let section = file.section_by_name(".BTF").expect("a .BTF section");
    let data = section.data().expect("its bytes");
    let u32_at = |at: usize| u32::from_le_bytes(data[at..at + 4].try_into().expect("4"));
    let header_len = u32_at(4) as usize;
    let (type_off, type_len) = (u32_at(8) as usize, u32_at(12) as usize);
    let str_off = u32_at(16) as usize;
    let types = header_len + type_off;
    let strings = header_len + str_off;
    let name = |offset: u32| {
        let start = strings + offset as usize;
        let end = start + data[start..].iter().position(|&b| b == 0).expect("NUL");
        String::from_utf8_lossy(&data[start..end]).into_owned()
    };

    let mut structs = std::collections::BTreeMap::new();
    let mut at = types;
    while at < types + type_len {
        let (name_off, info, size) = (u32_at(at), u32_at(at + 4), u32_at(at + 8));
        let kind = (info >> 24) & 0x1f;
        let vlen = (info & 0xffff) as usize;
        at += 12;

        let trailing = match kind {
            1 | 14 | 17 => 4,
            3 => 12,
            4 | 5 | 15 | 19 => 12 * vlen,
            6 | 13 => 8 * vlen,
            _ => 0,
        };

        if kind == 4 {
            let members = (0..vlen)
                .map(|index| {
                    let member = at + index * 12;
                    (name(u32_at(member)), (u32_at(member + 8) & 0x00ff_ffff) / 8)
                })
                .collect();
            structs.insert(name(name_off), (size, members));
        }

        at += trailing;
    }

    structs
}

/// Static safety audit run against compiled `.bpf.o` ELF objects during `just test`.
///
/// Rejects return-stack probes, spinlock-prone `LRU_HASH` maps, bare CO-RE `BPF_PROBE_MEM`
/// dereferences, `void`-returning global subprograms (rejected by Linux < 6.13 verifiers),
/// call-chain stack frames exceeding 384/512 bytes, and runaway section sizes.
#[cfg(test)]
#[expect(
    clippy::too_many_lines,
    reason = "verifies section kinds, BTF map types, CO-RE relocations, and call-graph stack bounds together"
)]
pub fn assert_object_safe(object_name: &str, bytes: &[u8]) {
    use object::{Object as _, ObjectSection as _, ObjectSymbol as _, SectionKind, SymbolKind};
    use std::collections::{BTreeMap, BTreeSet};

    const MAX_CALL_STACK_BYTES: u32 = 384;
    const MAX_SECTION_INSNS: usize = 8192;
    const BPF_MAP_TYPE_LRU_HASH: u32 = 9;
    const BPF_MAP_TYPE_LRU_PERCPU_HASH: u32 = 10;
    const BPF_LOOP_HELPER_ID: i32 = 181;

    #[derive(Clone)]
    struct FnInfo {
        name: String,
        own_stack: u32,
        calls: Vec<(usize, u64)>,
        uses_bpf_loop: bool,
    }

    fn stack_depth(
        loc: (usize, u64),
        fns: &BTreeMap<(usize, u64), FnInfo>,
        visiting: &mut BTreeSet<(usize, u64)>,
    ) -> u32 {
        let Some(info) = fns.get(&loc) else {
            return 0;
        };
        if !visiting.insert(loc) {
            return info.own_stack;
        }
        let sub = info
            .calls
            .iter()
            .map(|&callee| stack_depth(callee, fns, visiting))
            .max()
            .unwrap_or(0);
        visiting.remove(&loc);
        let loop_cb = if info.uses_bpf_loop { 32 } else { 0 };
        info.own_stack + sub.max(loop_cb)
    }

    let file = object::File::parse(bytes).expect("valid BPF ELF");

    for section in file.sections() {
        let Ok(name) = section.name() else {
            continue;
        };
        assert!(
            !name.contains("kretprobe") && !name.contains("uretprobe") && !name.contains("fprobe"),
            "{object_name} has forbidden return-stack probe section {name:?}"
        );
        if section.kind() == SectionKind::Text {
            let data = section.data().expect("text section bytes");
            assert_eq!(
                data.len() % 8,
                0,
                "{object_name}:{name} instruction alignment"
            );
            let insns = data.len() / 8;
            assert!(
                insns <= MAX_SECTION_INSNS,
                "{object_name}:{name} has {insns} instructions (> {MAX_SECTION_INSNS}); avoid inline/unroll bloat"
            );
        }
    }

    let btf = file
        .section_by_name(".BTF")
        .expect(".BTF section")
        .data()
        .expect(".BTF bytes");
    let u32_btf = |at: usize| u32::from_le_bytes(btf[at..at + 4].try_into().expect("4"));
    let hdr_len = u32_btf(4) as usize;
    let (type_off, type_len) = (u32_btf(8) as usize, u32_btf(12) as usize);
    let str_off = u32_btf(16) as usize;
    let str_at = |off: u32| -> String {
        let start = hdr_len + str_off + off as usize;
        let end = start + btf[start..].iter().position(|&b| b == 0).expect("NUL");
        String::from_utf8_lossy(&btf[start..end]).into_owned()
    };

    // Parse BTF types (1-based IDs) to inspect `.maps` definitions for forbidden map types.
    let mut btf_types: Vec<(u32, String, u32, usize, usize)> = vec![(0, String::new(), 0, 0, 0)];
    let mut cursor = hdr_len + type_off;
    while cursor < hdr_len + type_off + type_len {
        let (name_off, info, size_or_type) =
            (u32_btf(cursor), u32_btf(cursor + 4), u32_btf(cursor + 8));
        let kind = (info >> 24) & 0x1f;
        let vlen = (info & 0xffff) as usize;
        let body = cursor + 12;
        let trailing = match kind {
            1 | 14 | 17 => 4,
            3 => 12,
            4 | 5 | 15 | 19 => 12 * vlen,
            6 | 13 => 8 * vlen,
            _ => 0,
        };
        btf_types.push((kind, str_at(name_off), size_or_type, vlen, body));
        cursor += 12 + trailing;
    }

    let peel_type = |mut id: u32| -> u32 {
        while let Some(&(kind, _, target, _, _)) = btf_types.get(id as usize) {
            if matches!(kind, 8..=11 | 18) {
                id = target;
            } else {
                break;
            }
        }
        id
    };

    for &(kind, ref sec_name, sec_type, vlen, body) in &btf_types {
        // BTF_KIND_FUNC == 12, BTF_FUNC_GLOBAL == 1: Linux < 6.13 rejects global BPF
        // subprograms whose BTF prototype returns `void` ("Global function ...() doesn't
        // return scalar. Only those are supported.").
        if kind == 12 && vlen == 1 {
            let proto_id = peel_type(sec_type);
            let &(pkind, _, ret_type, _, _) = &btf_types[proto_id as usize];
            assert_eq!(
                pkind, 13,
                "{object_name} global function {sec_name:?} lacks FUNC_PROTO"
            );
            let ret_id = peel_type(ret_type);
            let ret_kind = btf_types.get(ret_id as usize).map_or(0, |t| t.0);
            assert!(
                ret_id != 0 && matches!(ret_kind, 1 | 6 | 19),
                "{object_name} global function {sec_name:?} returns non-scalar BTF kind {ret_kind} \
                 (type {ret_id}); Linux < 6.13 verifiers require global BPF functions to return a scalar"
            );
        }

        // BTF_KIND_DATASEC == 15
        if kind == 15 && sec_name == ".maps" {
            for idx in 0..vlen {
                let var_id = u32_btf(body + idx * 12);
                let &(_, ref map_name, var_type, _, _) = &btf_types[var_id as usize];
                let struct_id = peel_type(var_type);
                let &(skind, _, _, svlen, sbody) = &btf_types[struct_id as usize];
                if skind != 4 {
                    continue;
                }
                for m in 0..svlen {
                    let m_name = str_at(u32_btf(sbody + m * 12));
                    let m_type = peel_type(u32_btf(sbody + m * 12 + 4));
                    if m_name != "type" {
                        continue;
                    }
                    // `__uint(type, X)` encodes `X` as `int (*type)[X]` (PTR=2 -> ARRAY=3).
                    if let &(2, _, ptr_target, _, _) = &btf_types[m_type as usize] {
                        let arr_id = peel_type(ptr_target);
                        if let &(3, _, _, _, abody) = &btf_types[arr_id as usize] {
                            let map_type = u32_btf(abody + 8);
                            assert!(
                                map_type != BPF_MAP_TYPE_LRU_HASH
                                    && map_type != BPF_MAP_TYPE_LRU_PERCPU_HASH,
                                "{object_name} map {map_name:?} uses forbidden LRU hash map type {map_type}"
                            );
                        }
                    }
                }
            }
        }
    }

    // Forbid CO-RE field-offset relocations directly on BPF_LDX/STX/ST instructions (`BPF_PROBE_MEM`).
    if let Some(btf_ext_sec) = file.section_by_name(".BTF.ext") {
        let ext = btf_ext_sec.data().expect(".BTF.ext bytes");
        let u32_ext = |at: usize| u32::from_le_bytes(ext[at..at + 4].try_into().expect("4"));
        let ext_hdr = u32_ext(4) as usize;
        if ext_hdr >= 32 {
            let (relo_off, relo_len) = (u32_ext(24) as usize, u32_ext(28) as usize);
            if relo_len >= 4 {
                let start = ext_hdr + relo_off;
                let rec_size = u32_ext(start) as usize;
                let mut at = start + 4;
                while at < start + relo_len {
                    let sec_name = str_at(u32_ext(at));
                    let count = u32_ext(at + 4) as usize;
                    at += 8;
                    let sec_bytes = file
                        .section_by_name(&sec_name)
                        .and_then(|s| s.data().ok())
                        .unwrap_or(&[]);
                    for _ in 0..count {
                        let insn_off = u32_ext(at) as usize;
                        let relo_kind = u32_ext(at + 12);
                        at += rec_size;
                        // BPF_CORE_FIELD_BYTE_OFFSET == 0
                        if relo_kind == 0 && insn_off < sec_bytes.len() {
                            let opcode = sec_bytes[insn_off];
                            let class = opcode & 0x07;
                            assert!(
                                !matches!(class, 0x01..=0x03),
                                "{object_name}:{sec_name}+{insn_off:#x} has raw CO-RE memory access (opcode {opcode:#04x}); use BPF_CORE_READ / bpf_probe_read_kernel"
                            );
                        }
                    }
                }
            }
        }
    }

    // Build function table and call graph to bound worst-case stack frame usage below 512 bytes.
    let mut relocated_calls: BTreeMap<(usize, usize), (usize, u64)> = BTreeMap::new();
    for section in file.sections() {
        if section.kind() != SectionKind::Text {
            continue;
        }
        let sec_idx = section.index().0;
        let Ok(sec_data) = section.data() else {
            continue;
        };
        for (rel_off, rel) in section.relocations() {
            if let object::RelocationTarget::Symbol(sym_idx) = rel.target()
                && let Ok(target_sym) = file.symbol_by_index(sym_idx)
                && let Some(target_sec) = target_sym.section_index()
            {
                let insn_off = usize::try_from(rel_off).unwrap_or(usize::MAX);
                if insn_off + 8 <= sec_data.len() && sec_data[insn_off] == 0x85 {
                    let target_addr = if target_sym.kind() == SymbolKind::Section {
                        let imm = i32::from_le_bytes(
                            sec_data[insn_off + 4..insn_off + 8].try_into().expect("4"),
                        );
                        u64::try_from((i64::from(imm) + 1) * 8).unwrap_or(0)
                    } else {
                        target_sym.address()
                    };
                    relocated_calls.insert((sec_idx, insn_off), (target_sec.0, target_addr));
                }
            }
        }
    }

    let mut fns_by_loc: BTreeMap<(usize, u64), FnInfo> = BTreeMap::new();
    for sym in file.symbols() {
        if sym.kind() != SymbolKind::Text || sym.size() == 0 {
            continue;
        }
        let Some(sec_idx) = sym.section_index() else {
            continue;
        };
        let Ok(sec) = file.section_by_index(sec_idx) else {
            continue;
        };
        let Ok(sec_data) = sec.data() else {
            continue;
        };
        let start = usize::try_from(sym.address()).expect("offset");
        let end = start + usize::try_from(sym.size()).expect("size");
        if end > sec_data.len() {
            continue;
        }
        let mut max_fp_off: u32 = 0;
        let mut calls = Vec::new();
        let mut uses_bpf_loop = false;
        for (pc, insn) in sec_data[start..end].as_chunks::<8>().0.iter().enumerate() {
            let opcode = insn[0];
            let dst = insn[1] & 0x0f;
            let src = insn[1] >> 4;
            let off = i16::from_le_bytes([insn[2], insn[3]]);
            let imm = i32::from_le_bytes([insn[4], insn[5], insn[6], insn[7]]);
            if (dst == 10 || src == 10) && off < 0 {
                let used = u32::from(off.unsigned_abs()).next_multiple_of(8);
                max_fp_off = max_fp_off.max(used);
            }
            if opcode == 0x85 {
                let insn_off = start + pc * 8;
                if let Some(&target) = relocated_calls.get(&(sec_idx.0, insn_off)) {
                    calls.push(target);
                } else if src == 1 {
                    let cur_insn = i64::try_from(start / 8 + pc).expect("small");
                    let target_byte =
                        u64::try_from((cur_insn + 1 + i64::from(imm)) * 8).unwrap_or(0);
                    calls.push((sec_idx.0, target_byte));
                } else if src == 0 && imm == BPF_LOOP_HELPER_ID {
                    uses_bpf_loop = true;
                }
            }
        }
        fns_by_loc.insert(
            (sec_idx.0, sym.address()),
            FnInfo {
                name: sym.name().unwrap_or("?").to_owned(),
                own_stack: max_fp_off,
                calls,
                uses_bpf_loop,
            },
        );
    }

    for &loc in fns_by_loc.keys() {
        let mut visiting = BTreeSet::new();
        let depth = stack_depth(loc, &fns_by_loc, &mut visiting);
        let name = &fns_by_loc[&loc].name;
        assert!(
            depth <= MAX_CALL_STACK_BYTES,
            "{object_name}:{name} call-chain stack depth is {depth} bytes (> {MAX_CALL_STACK_BYTES} budget, 512 kernel limit)"
        );
    }
}

#[cfg(test)]
macro_rules! assert_mirrors {
    ($object:expr, $(($type:ty, $c:literal, [$($field:ident),* $(,)?])),* $(,)?) => {{
        let structs = $crate::backend::linux::bpf::btf_structs($object);
        $(
            let (c_size, c_fields) = structs
                .get($c)
                .unwrap_or_else(|| panic!("the object has no struct {}", $c));
            assert_eq!(*c_size as usize, size_of::<$type>(), "struct {}'s size", $c);
            let rust: Vec<(String, u32)> = vec![$(
                (
                    stringify!($field).to_owned(),
                    u32::try_from(std::mem::offset_of!($type, $field)).expect("small"),
                )
            ),*];
            assert_eq!(c_fields, &rust, "struct {}'s fields", $c);
        )*
    }};
}

#[cfg(test)]
pub(crate) use assert_mirrors;

#[cfg(test)]
mod tests {
    use object::{Object as _, ObjectSection as _};

    #[test]
    fn static_audit_rejects_void_returning_global_subprograms() {
        let mut mutated =
            aya::include_bytes_aligned!(concat!(env!("OUT_DIR"), "/syscalls.bpf.o")).to_vec();
        let file = object::File::parse(mutated.as_slice()).expect("valid BPF ELF");
        let section = file.section_by_name(".BTF").expect(".BTF section");
        let (sec_off, sec_len) = section.file_range().expect(".BTF file range");
        let btf_start = usize::try_from(sec_off).expect("offset");
        let btf_end = btf_start + usize::try_from(sec_len).expect("len");
        let btf = &mut mutated[btf_start..btf_end];

        let u32_at =
            |buf: &[u8], at: usize| u32::from_le_bytes(buf[at..at + 4].try_into().unwrap());
        let hdr_len = u32_at(btf, 4) as usize;
        let (type_off, type_len) = (u32_at(btf, 8) as usize, u32_at(btf, 12) as usize);
        let str_off = u32_at(btf, 16) as usize;

        let mut offsets = vec![0_usize];
        let mut cursor = hdr_len + type_off;
        let mut target_proto = None;
        while cursor < hdr_len + type_off + type_len {
            offsets.push(cursor);
            let (name_off, info, size_or_type) = (
                u32_at(btf, cursor),
                u32_at(btf, cursor + 4),
                u32_at(btf, cursor + 8),
            );
            let kind = (info >> 24) & 0x1f;
            let vlen = (info & 0xffff) as usize;
            if kind == 12 && vlen == 1 {
                let start = hdr_len + str_off + name_off as usize;
                let end = start + btf[start..].iter().position(|&b| b == 0).unwrap();
                if &btf[start..end] == b"count" {
                    target_proto = Some(size_or_type as usize);
                }
            }
            let trailing = match kind {
                1 | 14 | 17 => 4,
                3 => 12,
                4 | 5 | 15 | 19 => 12 * vlen,
                6 | 13 => 8 * vlen,
                _ => 0,
            };
            cursor += 12 + trailing;
        }

        let proto_off = offsets[target_proto.expect("global count() BTF entry")];
        // Overwrite `BTF_KIND_FUNC_PROTO.type` (return type) with 0 (`void`).
        btf[proto_off + 8..proto_off + 12].copy_from_slice(&0_u32.to_le_bytes());

        let caught = std::panic::catch_unwind(|| {
            super::assert_object_safe("mutated-syscalls.bpf.o", &mutated);
        });
        let err = caught.expect_err("void-returning global BPF subprogram must be rejected");
        let msg = err
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| err.downcast_ref::<&str>().copied())
            .unwrap_or("");
        assert!(
            msg.contains("count") && msg.contains("Linux < 6.13"),
            "unexpected panic message: {msg}"
        );
    }

    #[derive(Debug, thiserror::Error)]
    #[error("loading failed")]
    struct Failed(#[source] std::io::Error);

    #[test]
    fn a_load_is_repeated_only_while_signals_interrupt_it() {
        let loads = |errors: &[i32]| {
            let mut tried = 0;
            let loaded = super::uninterrupted(|| {
                tried += 1;
                errors.get(tried - 1).map_or(Ok(()), |&error| {
                    Err(Failed(std::io::Error::from_raw_os_error(error)))
                })
            });
            (loaded.is_ok(), tried)
        };
        let (again, invalid) = (nix::libc::EAGAIN, nix::libc::EINVAL);
        assert_eq!(loads(&[]), (true, 1));
        assert_eq!(loads(&[again, again]), (true, 3));
        assert_eq!(loads(&[again, invalid]), (false, 2));
        assert_eq!(loads(&[again; 9]), (false, 5));
    }
}
