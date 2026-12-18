//! Tracks GNU IFUNC (`STT_GNU_IFUNC`) resolvers so function breakpoints land on
//! the implementation chosen at runtime rather than the resolver stub.
//!
//! Learns already-resolved targets from GOT slots when possible, and plants
//! temporary entry/return breakpoints on unresolved resolvers otherwise.

use std::collections::{BTreeMap, BTreeSet};

use crate::ThreadId as Pid;

use crate::protocol::BreakpointSpec;
use crate::{Error, GotTarget, ImageAddress, ModuleId, Result, SymbolKind, VirtualAddress};

use super::breakpoints::remove_breakpoint_owner_from;
use super::{BreakpointOwner, Controller};
use crate::target::traits::LiveTraceOps;

type Resolver = (ModuleId, ImageAddress);

#[derive(Debug, Default)]
pub(super) struct IndirectFunctions {
    chosen: BTreeMap<Resolver, ImageAddress>,

    entries: BTreeMap<VirtualAddress, Resolver>,

    calls: Vec<Call>,

    returns: BTreeSet<VirtualAddress>,
}

impl IndirectFunctions {
    pub(super) fn forget(&mut self, address: VirtualAddress) {
        self.entries.remove(&address);
        self.returns.remove(&address);
        self.calls.retain(|call| call.returns_to != address);
    }

    pub(super) fn planted(&self) -> BTreeSet<VirtualAddress> {
        self.entries.keys().chain(&self.returns).copied().collect()
    }
}

#[derive(Debug, Clone, Copy)]
struct Call {
    thread: Pid,
    resolver: Resolver,
    returns_to: VirtualAddress,

    stack: u64,
}

pub(super) fn chosen_implementation<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    module: ModuleId,
    resolver: ImageAddress,
) -> Option<ImageAddress> {
    let inferior = ctrl.session.inferior()?;
    inferior
        .steps
        .indirect
        .chosen
        .get(&(module, resolver))
        .copied()
}
fn wanted_resolvers<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    adding: Option<&BreakpointSpec>,
) -> BTreeSet<Resolver> {
    let Some(inferior) = ctrl.session.inferior() else {
        return BTreeSet::new();
    };

    let names = ctrl
        .traps
        .breakpoints
        .iter()
        .filter(|breakpoint| breakpoint.enabled)
        .map(|breakpoint| &breakpoint.spec)
        .chain(adding)
        .filter_map(|spec| match spec {
            BreakpointSpec::Function(name) if !crate::names_runtime_function(name) => {
                Some(name.as_str())
            }
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    let mut wanted = BTreeSet::new();

    for (&module, runtime) in &ctrl.modules.loaded {
        for name in &names {
            if !matches!(
                runtime.image.functions_located(name, None),
                Err(Error::FunctionNotFound(_))
            ) {
                continue;
            }

            wanted.extend(
                runtime
                    .image
                    .symbols_answering(name)
                    .filter(|symbol| {
                        symbol.kind() == SymbolKind::IndirectFunction && symbol.extent().is_some()
                    })
                    .map(|symbol| (module, symbol.address()))
                    .filter(|resolver| !inferior.steps.indirect.chosen.contains_key(resolver)),
            );
        }
    }

    wanted
}
pub(super) fn learn_from_got<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    adding: Option<&BreakpointSpec>,
) {
    let wanted = wanted_resolvers(ctrl, adding);
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return;
    };

    if wanted.is_empty() {
        return;
    }

    let pid = inferior.memory_thread();
    let mut learned = Vec::new();

    for &(module, resolver) in &wanted {
        let Some(defining) = ctrl.modules.loaded.get(&module) else {
            continue;
        };

        let names = defining
            .image
            .symbols()
            .filter(|symbol| symbol.address() == resolver && symbol.exported())
            .map(crate::image::symbols::Symbol::unversioned_name)
            .collect::<BTreeSet<_>>();

        let mut slots = Vec::new();

        for (&holder, runtime) in &ctrl.modules.loaded {
            for slot in runtime.image.got_slots() {
                let fills = match &slot.target {
                    GotTarget::Indirect(address) => holder == module && *address == resolver,
                    GotTarget::Import(name) => names.contains(&**name),
                };

                if fills && let Ok(address) = runtime.loaded.virtual_address(slot.address) {
                    slots.push(address);
                }
            }
        }

        for slot in slots {
            let Ok(value) = ctrl.ptrace.read_word(pid, slot.get()) else {
                continue;
            };

            if let Some(implementation) =
                implementation_in(defining, VirtualAddress::new(value), resolver)
            {
                learned.push(((module, resolver), implementation));
                break;
            }
        }
    }

    inferior.steps.indirect.chosen.extend(learned);
}
pub(super) fn sync_resolvers<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let wanted = wanted_resolvers(ctrl, None);
    let mut entries = BTreeMap::new();

    for &(module, resolver) in &wanted {
        if let Some(entry) = ctrl
            .modules
            .loaded
            .get(&module)
            .and_then(|runtime| runtime.loaded.virtual_address(resolver).ok())
        {
            entries.insert(entry, (module, resolver));
        }
    }

    let Some(inferior) = ctrl.session.inferior_mut() else {
        return Ok(());
    };

    let live = |pid: &Pid| inferior.threads.contains_key(pid);
    let calls = (inferior.steps.indirect.calls.iter())
        .filter(|call| wanted.contains(&call.resolver) && live(&call.thread))
        .copied()
        .collect::<Vec<_>>();
    let returns = calls
        .iter()
        .map(|call| call.returns_to)
        .collect::<BTreeSet<_>>();
    let planted = inferior.steps.indirect.planted();
    let needed = entries
        .keys()
        .chain(&returns)
        .copied()
        .collect::<BTreeSet<_>>();

    for &address in planted.difference(&needed) {
        remove_breakpoint_owner_from(&ctrl.ptrace, inferior, address, BreakpointOwner::Resolver)?;
        inferior.steps.indirect.entries.remove(&address);
        inferior.steps.indirect.returns.remove(&address);
    }

    let pid = inferior.memory_thread();
    for &address in needed.difference(&planted) {
        ctrl.ptrace.install_breakpoint(
            pid,
            &mut inferior.traps.breakpoints,
            address,
            BreakpointOwner::Resolver,
        )?;
        match entries.get(&address) {
            Some(&resolver) => {
                inferior.steps.indirect.entries.insert(address, resolver);
            }
            None => {
                inferior.steps.indirect.returns.insert(address);
            }
        }
    }

    inferior.steps.indirect.entries = entries;
    inferior.steps.indirect.calls = calls;
    inferior.steps.indirect.returns = returns;
    Ok(())
}
pub(super) fn note_resolver<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<()> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let indirect = &inferior.steps.indirect;
    if !indirect.entries.contains_key(&address) && !indirect.returns.contains(&address) {
        return Ok(());
    }

    let registers = ctrl.ptrace.registers(pid)?;

    if let Some(&resolver) = indirect.entries.get(&address) {
        let pending = registers.pending_return(|address| ctrl.ptrace.read_word(pid, address))?;
        let returns_to = pending.returns_to;
        record!("{pid} calls the resolver at {address}, returning to {returns_to}");
        let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
        inferior.steps.indirect.calls.push(Call {
            thread: pid,
            resolver,
            returns_to,
            stack: pending.stack,
        });

        return super::libraries::queue_module_refresh(ctrl);
    }

    let Some(index) = indirect.calls.iter().position(|call| {
        call.thread == pid && call.returns_to == address && call.stack == registers.stack_pointer()
    }) else {
        return Ok(());
    };

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let call = inferior.steps.indirect.calls.remove(index);
    let (module, resolver) = call.resolver;
    let chosen = ctrl.modules.loaded.get(&module).and_then(|defining| {
        implementation_in(
            defining,
            VirtualAddress::new(registers.return_value()),
            resolver,
        )
    });

    record!(
        "the resolver {resolver} in module {module} returned {:#x}, choosing {chosen:?}",
        registers.return_value()
    );
    if let Some(implementation) = chosen {
        let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
        inferior
            .steps
            .indirect
            .chosen
            .insert(call.resolver, implementation);
    }

    super::libraries::queue_module_refresh(ctrl)
}

fn implementation_in(
    defining: &super::RuntimeModule,
    address: VirtualAddress,
    resolver: ImageAddress,
) -> Option<ImageAddress> {
    let image_address = defining.loaded.image_address(address).ok()?;
    (image_address != resolver
        && defining.image.sections().iter().any(|section| {
            section.executable
                && section.range.contains(image_address)
                && !section.name.starts_with(".plt")
                && &*section.name != ".iplt"
        }))
    .then_some(image_address)
}
