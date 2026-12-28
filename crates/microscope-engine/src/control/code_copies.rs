//! Detects executable mappings that are verbatim copies of code from a loaded
//! module (e.g. V8 remapping embedded builtins, into anonymous memory or from
//! the file again) or JIT-generated code.
//!
//! V8 calls its builtins with pc-relative calls, which reach 2 GiB. When its
//! code range lands out of reach of the binary, it maps the builtins' pages
//! again beside the code range. Where the range lands varies by machine, so
//! one machine shows copies and another none.
//!
//! When a runtime copies a code page that already has a software breakpoint
//! installed, this module scrubs the copied trap byte and rewinds any thread
//! that hits a copied trap before refresh runs.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

use crate::ThreadId as Pid;

use super::memory::read_logical_block;
use super::trap::Trap;
use super::{Controller, RuntimeModule};
use crate::protocol::DebuggerEvent;
use crate::target::traits::AnonymousCode;
use crate::target::traits::{LiveTraceOps, TargetRead};
use crate::unwind::code_copies as copies;
use crate::{AddressRange, ImageAddress, LoadBias, LoadedModule, ModuleId, VirtualAddress};

const CHUNK: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Copy {
    Of { module: ModuleId, source: ModuleId },

    Runtime { module: ModuleId },

    None,
}

struct Proven {
    source: ModuleId,
    image_start: ImageAddress,
    length: u64,

    traps: Vec<CopiedTrap>,
}

pub struct CopiedTrap {
    pub(super) address: u64,
    pub(super) original: u8,
}

pub(super) fn observe_code_copies<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    anonymous: &[AnonymousCode],
    file_code: &[Range<u64>],
) -> bool {
    let Some(inferior) = ctrl.session.inferior() else {
        return false;
    };
    let stored = stored_code_in(&ctrl.target_view(), &ctrl.process_view(inferior), pid);
    let breakpoints = inferior.traps.breakpoints.clone();
    let (added, removed) = {
        let ptrace = &ctrl.ptrace;
        observe_code_copies_in(
            ptrace,
            pid,
            &breakpoints,
            &mut CopyTables {
                modules: &mut ctrl.modules.loaded,
                code_copies: &mut ctrl.modules.code_copies,
                next_module_id: &mut ctrl.modules.next_module_id,
                next_image_id: &mut ctrl.modules.next_image_id,
            },
            &stored,
            anonymous,
            file_code,
            |traps| restore_copied_traps_with(ptrace, pid, traps),
        )
    };
    let changed = !added.is_empty() || !removed.is_empty();
    for module in removed {
        super::modules::unregister_module(ctrl, module);
    }
    for module in added {
        add_module(ctrl, module);
    }
    changed
}
pub(super) fn rewind_copied_trap<P: LiveTraceOps>(ctrl: &Controller<P>, pid: Pid) -> bool {
    let rewind = || {
        let inferior = ctrl.session.inferior()?;
        let mut registers = ctrl.ptrace.registers(pid).ok()?;
        let address = registers.breakpoint_address()?.get();
        let memory = inferior.memory_thread();
        let mappings = ctrl.ptrace.module_mappings(memory).ok()?;
        let mapping = &mappings
            .anonymous_code
            .iter()
            .find(|mapping| !mapping.writable && mapping.range.contains(&address))?
            .range;
        if matches!(
            ctrl.modules.code_copies.get(&(mapping.start, mapping.end)),
            Some(Copy::Of { .. })
        ) {
            return None;
        }
        let stored = stored_code_in(&ctrl.target_view(), &ctrl.process_view(inferior), memory);
        prove_copy_in(
            &ctrl.ptrace,
            &ctrl.modules.loaded,
            &inferior.traps.breakpoints,
            memory,
            mapping,
            &stored,
        )?
        .traps
        .iter()
        .any(|trap| trap.address == address)
        .then_some(())?;
        registers.set_program_counter(VirtualAddress::new(address));
        ctrl.ptrace.set_registers(pid, registers).ok()
    };
    rewind().is_some()
}
pub(super) fn forget_copy_at<P: LiveTraceOps>(ctrl: &mut Controller<P>, address: u64) {
    let mut known = std::mem::take(&mut ctrl.modules.code_copies);
    known.retain(|mapping, copy| {
        if !(mapping.0..mapping.1).contains(&address) {
            return true;
        }
        match *copy {
            Copy::Of { .. } => true,
            Copy::Runtime { module } => {
                super::modules::unregister_module(ctrl, module);
                false
            }
            Copy::None => false,
        }
    });
    ctrl.modules.code_copies = known;
}

pub(super) fn anonymous_code_modules<P: TargetRead>(ctrl: &Controller<P>) -> BTreeSet<ModuleId> {
    ctrl.modules.anonymous_code_modules()
}
pub(super) fn generated_code_modules<P: TargetRead>(ctrl: &Controller<P>) -> BTreeSet<ModuleId> {
    ctrl.modules.generated_code_modules()
}
fn add_module<P: TargetRead>(ctrl: &mut Controller<P>, module: RuntimeModule) {
    let path = Arc::new(module.image.path().to_owned());
    let loaded = module.loaded;
    ctrl.modules.loaded.insert(loaded.id, module);
    ctrl.bump_revision();
    let _ = ctrl.events.send(DebuggerEvent::ModuleLoaded {
        revision: ctrl.revision,
        module: crate::LoadedModuleRecord {
            module: loaded,
            path,
        },
    });
}

pub struct CopyTables<'a> {
    pub modules: &'a mut BTreeMap<ModuleId, RuntimeModule>,
    pub code_copies: &'a mut BTreeMap<(u64, u64), Copy>,
    pub next_module_id: &'a mut u32,
    pub next_image_id: &'a mut u32,
}

pub fn stored_code_in<P: TargetRead>(
    view: &crate::inspect::TargetView<'_, P>,
    process: &crate::inspect::ProcessView<'_>,
    pid: Pid,
) -> Vec<(ModuleId, ImageAddress, ImageAddress)> {
    let runtimes = crate::inspect::runtimes::runtimes(view, process);
    crate::inspect::runtimes::runtime_process_code(view, process, &runtimes, pid)
        .into_iter()
        .zip(&runtimes)
        .flat_map(|(code, runtime)| {
            let module = runtime.module.id;
            code.into_iter()
                .filter_map(move |code| Some((module, code.image?.1)))
        })
        .map(|(module, range)| (module, range.start, range.end))
        .collect()
}

fn restore_copied_traps_with<P: LiveTraceOps>(
    ptrace: &P,
    pid: Pid,
    traps: &[CopiedTrap],
) -> Option<()> {
    for trap in traps {
        super::memory::patch_byte(
            VirtualAddress::new(trap.address),
            trap.original,
            |word| ptrace.read_word(pid, word),
            |word, value| ptrace.write_word(pid, word, value),
        )
        .ok()?;
    }
    Some(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared by both live controller and post-mortem core dump initialization"
)]
pub fn observe_code_copies_in<P: TargetRead>(
    ptrace: &P,
    pid: Pid,
    breakpoints: &BTreeMap<VirtualAddress, super::BreakpointSite>,
    tables: &mut CopyTables<'_>,
    stored: &[(ModuleId, ImageAddress, ImageAddress)],
    anonymous: &[AnonymousCode],
    file_code: &[Range<u64>],
    scrub: impl Fn(&[CopiedTrap]) -> Option<()>,
) -> (Vec<RuntimeModule>, Vec<ModuleId>) {
    // A file's code mapped where no module places it is a copy, such as
    // V8's remapped builtins. It holds the file's bytes, so it never
    // carries a copied trap.
    let file_copies = file_code
        .iter()
        .filter(|range| !placed_in_module(tables.modules, range.start))
        .cloned()
        .map(|range| AnonymousCode {
            range,
            writable: false,
        })
        .collect::<Vec<_>>();
    let mut known = std::mem::take(tables.code_copies);
    let mut removed = Vec::new();
    known.retain(|mapping, copy| {
        let current = anonymous
            .iter()
            .chain(&file_copies)
            .any(|code| code.range == (mapping.0..mapping.1));
        match *copy {
            Copy::Of { module, source } => {
                let kept = current && tables.modules.contains_key(&source);
                if !kept {
                    removed.push(module);
                }
                kept
            }
            Copy::Runtime { module } => {
                if !current {
                    removed.push(module);
                }
                current
            }
            Copy::None => current,
        }
    });

    let runtime = tables.modules.values().any(|module| {
        microscope_lang_node::is_v8(&module.image)
            || crate::debug_info::elf::is_bun_file(module.image.path())
    });
    let mut added = Vec::new();
    let codes = anonymous
        .iter()
        .map(|code| (code, true))
        .chain(file_copies.iter().map(|code| (code, false)));
    for (code, anonymous) in codes {
        let mapping = &code.range;
        if known.contains_key(&(mapping.start, mapping.end)) {
            continue;
        }
        let copy = (!code.writable)
            .then(|| prove_copy_in(ptrace, tables.modules, breakpoints, pid, mapping, stored))
            .flatten()
            .and_then(|proven| {
                scrub(&proven.traps)?;
                let module = build_copy_module(tables, mapping, &proven)?;
                let id = module.loaded.id;
                added.push(module);
                Some(Copy::Of {
                    module: id,
                    source: proven.source,
                })
            })
            // Only anonymous memory can hold V8's generated code. A file
            // mapping that is no copy is some other file's code.
            .or_else(|| {
                (runtime && anonymous)
                    .then(|| build_runtime_code_module(tables, mapping, ptrace.target()))
                    .flatten()
                    .map(|module| {
                        let id = module.loaded.id;
                        added.push(module);
                        Copy::Runtime { module: id }
                    })
            })
            .unwrap_or(Copy::None);
        known.insert((mapping.start, mapping.end), copy);
    }

    *tables.code_copies = known;
    (added, removed)
}

fn placed_in_module(modules: &BTreeMap<ModuleId, RuntimeModule>, address: u64) -> bool {
    modules.values().any(|module| {
        module.loaded.window.is_none()
            && module
                .loaded
                .image_address(VirtualAddress::new(address))
                .is_ok_and(|image| module.image.contains_address(image))
    })
}

fn build_runtime_code_module(
    tables: &mut CopyTables<'_>,
    mapping: &Range<u64>,
    target: crate::TargetDescription,
) -> Option<RuntimeModule> {
    let id = ModuleId::new(*tables.next_module_id);
    let image_id = crate::ModuleImageId::new(*tables.next_image_id);
    let path = std::path::PathBuf::from(format!("[V8 code {:#x}]", mapping.start));
    let range = AddressRange {
        start: ImageAddress::new(mapping.start),
        end: ImageAddress::new(mapping.end),
    };
    let debug = crate::debug_info::runtime_code::load_for(&path, image_id, range, target).ok()?;
    *tables.next_module_id = tables.next_module_id.checked_add(1)?;
    *tables.next_image_id = tables.next_image_id.checked_add(1)?;
    let loaded = LoadedModule {
        id,
        image: image_id,
        load_bias: LoadBias::new(0),
        window: None,
    };
    Some(RuntimeModule {
        loaded,
        image: debug.image,
        unwind: debug.unwind,
        variables: debug.variables,
        tls: None,
    })
}

fn prove_copy_in<P: TargetRead>(
    ptrace: &P,
    modules: &BTreeMap<ModuleId, RuntimeModule>,
    sites: &BTreeMap<VirtualAddress, super::BreakpointSite>,
    pid: Pid,
    mapping: &Range<u64>,
    stored: &[(ModuleId, ImageAddress, ImageAddress)],
) -> Option<Proven> {
    let sources: Vec<copies::Source<'_, ModuleId>> = modules
        .values()
        .map(|module| copies::Source {
            key: module.loaded.id,
            image: &module.image,
            loaded: module.loaded,
            stored: stored
                .iter()
                .filter(|(source, ..)| *source == module.loaded.id)
                .map(|&(_, start, end)| (start, end))
                .collect(),
        })
        .collect();
    let mut probe = |address| {
        raw_block(ptrace, pid, address, copies::PROBE)?
            .try_into()
            .ok()
    };
    let mut compare = |source, copy, limit| compare_in(ptrace, sites, pid, source, copy, limit);
    copies::prove(mapping, &sources, &mut probe, &mut compare).map(|proven| Proven {
        source: proven.source,
        image_start: proven.image_start,
        length: proven.length,
        traps: proven.found,
    })
}

fn compare_in<P: TargetRead>(
    ptrace: &P,
    sites: &BTreeMap<VirtualAddress, super::BreakpointSite>,
    pid: Pid,
    source: u64,
    copy: u64,
    limit: u64,
) -> (u64, Vec<CopiedTrap>) {
    let mut traps = Vec::new();
    let mut length = 0;
    while length < limit {
        let size = usize::try_from((limit - length).min(CHUNK as u64)).unwrap_or(CHUNK);
        let at = VirtualAddress::new(source + length);
        let (Some(original), Some(copied)) = (
            read_logical_block(ptrace, pid, sites, at, size)
                .ok()
                .map(|read| read.bytes),
            raw_block(ptrace, pid, copy + length, size),
        ) else {
            return (length, traps);
        };
        let trap = crate::arch::SavedTrap::trap_for(ptrace.target().architecture);
        for (offset, (original, copied)) in original.iter().zip(&copied).enumerate() {
            let offset = offset as u64;
            if original != copied {
                let target_addr = source + length + offset;
                let covering = sites
                    .range(
                        VirtualAddress::new(target_addr.saturating_sub(3))
                            ..=VirtualAddress::new(target_addr),
                    )
                    .find(|&(&site_addr, site)| {
                        site.trap == Trap::Installed
                            && target_addr < site_addr.get().saturating_add(site.saved.len_u64())
                    });
                let expected = covering.and_then(|(&site_addr, _)| {
                    usize::try_from(target_addr - site_addr.get())
                        .ok()
                        .and_then(|idx| trap.get_byte(idx))
                });
                if Some(*copied) != expected {
                    return (length + offset, traps);
                }
                traps.push(CopiedTrap {
                    address: copy + length + offset,
                    original: *original,
                });
            }
        }
        length += original.len().min(copied.len()) as u64;
        if original.len() < size || copied.len() < size {
            return (length, traps);
        }
    }
    (length, traps)
}

fn build_copy_module(
    tables: &mut CopyTables<'_>,
    mapping: &Range<u64>,
    proven: &Proven,
) -> Option<RuntimeModule> {
    let source = tables.modules.get(&proven.source)?;
    let image_end = proven.image_start.get().checked_add(proven.length)?;
    let id = ModuleId::new(*tables.next_module_id);
    *tables.next_module_id += 1;
    let loaded = LoadedModule {
        id,
        image: source.loaded.image,
        load_bias: LoadBias::between(proven.image_start, VirtualAddress::new(mapping.start)),
        window: Some(AddressRange {
            start: proven.image_start,
            end: ImageAddress::new(image_end),
        }),
    };
    Some(RuntimeModule {
        loaded,
        image: Arc::clone(&source.image),
        unwind: Arc::clone(&source.unwind),
        variables: Arc::clone(&source.variables),
        tls: None,
    })
}

fn raw_block(ptrace: &impl TargetRead, pid: Pid, address: u64, size: usize) -> Option<Vec<u8>> {
    let read = read_logical_block(
        ptrace,
        pid,
        &BTreeMap::new(),
        VirtualAddress::new(address),
        size,
    )
    .ok()?;
    (read.bytes.len() == size).then_some(read.bytes)
}
