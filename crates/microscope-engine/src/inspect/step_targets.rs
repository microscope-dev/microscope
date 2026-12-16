use crate::inspect::{ProcessView, TargetView};
use std::sync::Arc;

use nix::unistd::Pid;

use crate::disassembly::{AssemblySyntax, ControlFlow, InstructionReferenceKind, RawDecode};
use crate::protocol::{StepTarget, StopId};
use crate::{AddressRange, Error, ImageAddress, Result, VirtualAddress};

use super::frames::{
    describe_address, selected_code_instance, source_for_code_instance, source_line_changed,
};

use super::memory::read_logical_memory;
use crate::backend::linux::native::InspectionOps;

const MOST_LINE_BYTES: u64 = 64 * 1024;

pub fn step_targets<P: InspectionOps>(
    view: &TargetView<'_, P>,
    stop_id: StopId,
    pid: Pid,
) -> Result<Arc<[StepTarget]>> {
    let process = view.stopped_inferior(stop_id, pid)?;
    let registers = view.ptrace.registers(pid)?;
    let pc = registers.program_counter();
    let Some(location) = locate(view, process, pc) else {
        return Ok(Arc::from([]));
    };

    let presentation = crate::inspect::frames::presentation_for_stopped_thread(view, pid)?;
    let Some(instance_id) = selected_code_instance(&location, &presentation)? else {
        return Ok(Arc::from([]));
    };

    let Some(source) = source_for_code_instance(&view.main.image, &location, instance_id) else {
        return Ok(Arc::from([]));
    };

    let Some(instance) = view.main.image.code_instance(instance_id) else {
        return Ok(Arc::from([]));
    };

    let mut ranges = Vec::<AddressRange<ImageAddress>>::new();
    for line in view.main.image.line_entries_in(instance) {
        if line.range.end <= location.address {
            continue;
        }

        let at = view.main.image.locate(line.range.start);
        if source_for_code_instance(&view.main.image, &at, instance_id)
            .is_some_and(|candidate| !source_line_changed(Some(&source), Some(&candidate)))
        {
            ranges.push(AddressRange {
                start: line.range.start.max(location.address),
                end: line.range.end,
            });
        }
    }

    ranges.sort_unstable_by_key(|range| range.start);

    let mut decoder =
        crate::disassembly::decoder_for(view.main.image.target(), AssemblySyntax::Intel)?;
    let modules = view.unwind_modules(process);
    let mut targets = Vec::new();
    let mut read_bytes = 0;
    for range in ranges {
        let start = process.loaded_module.virtual_address(range.start)?;
        let length = range.end.get().saturating_sub(range.start.get());
        read_bytes += length;
        if read_bytes > MOST_LINE_BYTES {
            break;
        }

        let read = read_logical_memory(
            view.ptrace,
            pid,
            process.breakpoints,
            start,
            usize::try_from(length).map_err(|_| Error::AddressOverflow)?,
        )?;
        let mut offset = 0;
        while let Some(rest) = read.bytes.get(offset..).filter(|rest| !rest.is_empty()) {
            let address = start.get() + offset as u64;
            let RawDecode::Instruction {
                length,
                flow,
                references,
                ..
            } = decoder.decode(address, rest, None)
            else {
                break;
            };

            if matches!(flow, ControlFlow::Call | ControlFlow::IndirectCall) {
                let target = (flow == ControlFlow::Call)
                    .then(|| {
                        references
                            .iter()
                            .find(|(kind, _)| *kind == InstructionReferenceKind::BranchTarget)
                            .map(|(_, target)| VirtualAddress::new(*target))
                    })
                    .flatten();
                targets.push(StepTarget {
                    call: VirtualAddress::new(address),
                    target,
                    callee: target.and_then(|target| callee_name(view, process, &modules, target)),
                });
            }

            offset += length;
        }
    }

    Ok(targets.into())
}

fn callee_name<'a, P: InspectionOps>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    modules: &[super::frames::UnwindModule<'_>],
    target: VirtualAddress,
) -> Option<Arc<str>> {
    if let Some(function) = locate(view, process, target).and_then(|location| location.function) {
        return Some(function.name);
    }

    let symbol = describe_address(modules, target).module?.image.symbol?;
    if symbol.offset != 0 {
        return None;
    }

    let name = crate::demangle::demangle(&symbol.name).unwrap_or_else(|| symbol.name.to_string());
    Some(name.strip_suffix("@plt").unwrap_or(&name).into())
}

fn locate<P: InspectionOps>(
    view: &TargetView<'_, P>,
    process: &ProcessView<'_>,
    address: VirtualAddress,
) -> Option<crate::ImageLocation> {
    let image = process.loaded_module.image_address(address).ok()?;
    Some(view.main.image.locate(image))
}
