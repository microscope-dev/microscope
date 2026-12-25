use std::collections::BTreeMap;
use std::path::PathBuf;

use super::*;
use crate::unwind::{UnwindStep, x86_64};
use microscope_core::{
    AddressRange, LoadedModule, ModuleId, ModuleImageId, SymbolBinding, SymbolExtent,
    SymbolExtentProvenance, SymbolId, SymbolInfo, SymbolKind,
};

struct MapMemory(BTreeMap<u64, u64>);

impl MemoryReader for MapMemory {
    fn read_u64(&mut self, address: VirtualAddress) -> Option<u64> {
        self.0.get(&address.get()).copied()
    }
}

struct RangeUnwind {
    entries: Vec<(u64, u64, u64, u64)>, // (start, end, caller_pc, cfa_delta)
}

impl crate::debug_info::UnwindInfo for RangeUnwind {
    fn cfa(
        &self,
        address: ImageAddress,
        registers: &RegisterFile,
        _memory: &mut dyn MemoryReader,
    ) -> Result<VirtualAddress, UnwindTermination> {
        let addr = address.get();
        let Some(&(_, _, _, delta)) = self
            .entries
            .iter()
            .find(|&&(start, end, _, _)| start <= addr && addr < end)
        else {
            return Err(UnwindTermination::NoUnwindInfo {
                address: VirtualAddress::new(addr),
            });
        };
        Ok(VirtualAddress::new(
            registers.get(x86_64::RSP).unwrap_or(0) + delta,
        ))
    }

    fn unwind(
        &self,
        address: ImageAddress,
        registers: &RegisterFile,
        _memory: &mut dyn MemoryReader,
    ) -> Result<UnwindStep, UnwindTermination> {
        let addr = address.get();
        let Some(&(_, _, caller_pc, delta)) = self
            .entries
            .iter()
            .find(|&&(start, end, _, _)| start <= addr && addr < end)
        else {
            return Err(UnwindTermination::NoUnwindInfo {
                address: VirtualAddress::new(addr),
            });
        };
        let mut caller = registers.clone();
        let cfa = VirtualAddress::new(registers.get(x86_64::RSP).unwrap_or(0) + delta);
        caller.set(x86_64::RSP, cfa.get());
        caller.set(x86_64::RIP, caller_pc);
        Ok(UnwindStep {
            registers: caller,
            cfa,
            signal_frame: false,
        })
    }

    fn frame_pointer_rule(&self, address: ImageAddress) -> FramePointerRule {
        let addr = address.get();
        if self
            .entries
            .iter()
            .any(|&(start, end, _, _)| start <= addr && addr < end)
        {
            FramePointerRule::Kept
        } else {
            FramePointerRule::NoUnwindInfo
        }
    }
}

fn make_sym(id: u32, name: &str, start: u64, len: u64, role: CodeRole) -> SymbolInfo {
    SymbolInfo {
        id: SymbolId::new(id),
        name: name.into(),
        kind: SymbolKind::Function,
        binding: SymbolBinding::Global,
        exported: true,
        address: ImageAddress::new(start),
        extent: Some(SymbolExtent {
            range: AddressRange {
                start: ImageAddress::new(start),
                end: ImageAddress::new(start + len),
            },
            provenance: SymbolExtentProvenance::Declared,
        }),
        storage: None,
        role,
    }
}

#[test]
fn deopt_return_address_at_builtin_entry_falls_back_from_pc_minus_1_to_pc() {
    // Layout:
    //   0x1000..0x1020: leaf -> returns to exact entry of builtin (0x2000)
    //   0x1ff0..0x2000: int3 padding (NO FDE / unwind info)
    //   0x2000..0x2040: Builtins_InterpreterEnterAtNextBytecode -> returns to outer (0x3010)
    //   0x3000..0x3040: _start (Outermost)
    let image = crate::ModuleImage::new(
        PathBuf::from("/usr/bin/node"),
        TargetDescription::X86_64,
        AddressRange {
            start: ImageAddress::new(0x1000),
            end: ImageAddress::new(0x4000),
        },
        crate::model::ModuleMetadata {
            symbols: vec![
                make_sym(0, "leaf", 0x1000, 0x20, CodeRole::Ordinary),
                make_sym(
                    1,
                    "Builtins_InterpreterEnterAtNextBytecode",
                    0x2000,
                    0x40,
                    CodeRole::Ordinary,
                ),
                make_sym(2, "_start", 0x3000, 0x40, CodeRole::Outermost),
            ],
            ..crate::model::ModuleMetadata::default()
        },
    );
    let unwind = RangeUnwind {
        entries: vec![
            (0x1000, 0x1020, 0x2000, 16),
            (0x2000, 0x2040, 0x3010, 16),
            (0x3000, 0x3040, 0, 16),
        ],
    };
    let modules = [UnwindModule {
        loaded: LoadedModule {
            id: ModuleId::new(1),
            image: ModuleImageId::new(1),
            load_bias: microscope_core::LoadBias::default(),
            window: None,
        },
        image: &image,
        unwind: &unwind,
    }];
    let regs = [(x86_64::RIP, 0x1004), (x86_64::RSP, 0x7000_0000)];
    let mut memory = MapMemory(BTreeMap::new());
    let (frames, end) = unwind_memory(
        &modules[..],
        TargetDescription::X86_64,
        &regs,
        &mut memory,
        16,
    );

    assert_eq!(end, StackEnd::Complete);
    let pcs: Vec<u64> = frames.iter().map(|f| f.address.get()).collect();
    assert_eq!(pcs, vec![0x1004, 0x2000, 0x300f]);
    assert_eq!(
        image.symbolize(ImageAddress::new(pcs[1])).map(|s| s.name),
        Some("Builtins_InterpreterEnterAtNextBytecode".into())
    );
}

#[test]
fn noreturn_call_at_function_boundary_still_resolves_via_pc_minus_1_to_caller() {
    // Layout:
    //   0x1000..0x1020: abort -> returns to 0x2040 (exact first byte of adjacent `func_b`)
    //   0x2000..0x2040: func_a (ends with `call abort` at 0x203b..0x2040) -> returns to _start (0x3010)
    //   0x2040..0x2080: func_b (adjacent function; would unwind to bogus 0x9999 if mistakenly chosen)
    //   0x3000..0x3040: _start (Outermost)
    let image = crate::ModuleImage::new(
        PathBuf::from("/usr/bin/app"),
        TargetDescription::X86_64,
        AddressRange {
            start: ImageAddress::new(0x1000),
            end: ImageAddress::new(0x4000),
        },
        crate::model::ModuleMetadata {
            symbols: vec![
                make_sym(0, "abort", 0x1000, 0x20, CodeRole::Ordinary),
                make_sym(1, "func_a", 0x2000, 0x40, CodeRole::Ordinary),
                make_sym(2, "func_b", 0x2040, 0x40, CodeRole::Ordinary),
                make_sym(3, "_start", 0x3000, 0x40, CodeRole::Outermost),
            ],
            ..crate::model::ModuleMetadata::default()
        },
    );
    let unwind = RangeUnwind {
        entries: vec![
            (0x1000, 0x1020, 0x2040, 16),
            (0x2000, 0x2040, 0x3010, 16),
            (0x2040, 0x2080, 0x9999, 16),
            (0x3000, 0x3040, 0, 16),
        ],
    };
    let modules = [UnwindModule {
        loaded: LoadedModule {
            id: ModuleId::new(1),
            image: ModuleImageId::new(1),
            load_bias: microscope_core::LoadBias::default(),
            window: None,
        },
        image: &image,
        unwind: &unwind,
    }];
    let regs = [(x86_64::RIP, 0x1008), (x86_64::RSP, 0x7000_0000)];
    let mut memory = MapMemory(BTreeMap::new());
    let (frames, end) = unwind_memory(
        &modules[..],
        TargetDescription::X86_64,
        &regs,
        &mut memory,
        16,
    );

    assert_eq!(end, StackEnd::Complete);
    let pcs: Vec<u64> = frames.iter().map(|f| f.address.get()).collect();
    // 0x2040 - 1 = 0x203f belongs to func_a, NOT func_b.
    assert_eq!(pcs, vec![0x1008, 0x203f, 0x300f]);
    assert_eq!(
        image.symbolize(ImageAddress::new(pcs[1])).map(|s| s.name),
        Some("func_a".into())
    );
}
