//! OS-neutral C-library classification, TLS module descriptors, and pure-Rust
//! ELF `glibc` / `musl` TLS traversal (used for live Linux targets and for
//! inspecting Linux ELF core dumps on any host OS).

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::Arc;

use object::Object;
use object::read::elf::ProgramHeader as _;

use crate::arch::Registers;
use crate::{LoadBias, ThreadId, VirtualAddress};

pub(crate) mod glibc;
pub(crate) mod musl;

pub fn target_thread_id(
    services: &dyn ProcessServices,
    thread: ThreadId,
    descriptor: u64,
) -> Option<crate::runtime_model::TargetThreadId> {
    crate::runtime_model::TargetThreadId::new(
        glibc::target_thread_id(services, thread, descriptor).ok()?,
    )
}

const MUSL_LOADER_PREFIX: &[u8] = b"ld-musl-";
const MUSL_COPY_TLS: &str = "__copy_tls";
const GLIBC_SETUP_TLS: &str = "__libc_setup_tls";
const DTV_POINTER_OFFSET: u64 = 8;

pub const DESCRIPTOR_SIZE: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CLibrary {
    Glibc,
    StaticGlibc,
    Musl,
    Darwin,
}

impl CLibrary {
    #[must_use]
    pub fn of_executable(data: &[u8]) -> Self {
        let Ok(object) = crate::debug_info::macho::parse_native_object(data) else {
            return Self::Glibc;
        };

        let interpreter = match &object {
            object::File::MachO64(_) | object::File::MachO32(_) => return Self::Darwin,
            object::File::Elf64(file) => {
                let endian = file.endian();
                file.elf_program_headers()
                    .iter()
                    .find_map(|segment| segment.interpreter(endian, data).ok().flatten())
            }
            _ => return Self::Glibc,
        };

        let musl_loader = |path: &[u8]| {
            path.rsplit(|&byte| byte == b'/')
                .next()
                .is_some_and(|name| name.starts_with(MUSL_LOADER_PREFIX))
        };

        match interpreter {
            Some(path) if musl_loader(path) => Self::Musl,
            None if object.symbol_by_name(MUSL_COPY_TLS).is_some() => Self::Musl,
            None if object.symbol_by_name(GLIBC_SETUP_TLS).is_some() => Self::StaticGlibc,
            _ => Self::Glibc,
        }
    }

    #[must_use]
    pub fn tls_modules(
        self,
        link_maps: &[(LoadBias, VirtualAddress)],
        main_load_bias: LoadBias,
        has_tls: &BTreeMap<LoadBias, bool>,
    ) -> BTreeMap<LoadBias, TlsModule> {
        match self {
            Self::Glibc => link_maps
                .iter()
                .map(|&(load_bias, link_map)| (load_bias, TlsModule::Glibc { link_map }))
                .collect(),
            Self::StaticGlibc => has_tls
                .get(&main_load_bias)
                .copied()
                .unwrap_or(false)
                .then_some((main_load_bias, TlsModule::StaticGlibc))
                .into_iter()
                .collect(),
            Self::Musl => {
                let order = if link_maps.is_empty() {
                    vec![main_load_bias]
                } else {
                    link_maps.iter().map(|&(load_bias, _)| load_bias).collect()
                };

                let mut modules = BTreeMap::new();
                let mut id = NonZeroU64::MIN;

                // `musl` assigns 1-based DTV module IDs sequentially only to loaded modules that
                // have a `PT_TLS` segment, so stop as soon as a module's TLS status is unknown.
                for load_bias in order {
                    match has_tls.get(&load_bias) {
                        None => break,
                        Some(false) => {}
                        Some(true) => {
                            modules.insert(load_bias, TlsModule::Musl { id });
                            let Some(next) = id.checked_add(1) else {
                                break;
                            };

                            id = next;
                        }
                    }
                }

                modules
            }
            Self::Darwin => has_tls
                .iter()
                .filter_map(|(&load_bias, &present)| {
                    present.then_some((load_bias, TlsModule::DarwinMachO { load_bias }))
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsModule {
    Glibc { link_map: VirtualAddress },
    StaticGlibc,
    Musl { id: NonZeroU64 },
    DarwinMachO { load_bias: LoadBias },
}

pub fn tls_address(
    services: &dyn ProcessServices,
    thread: ThreadId,
    module: TlsModule,
    offset: u64,
) -> Result<VirtualAddress, Arc<str>> {
    let address = match module {
        TlsModule::Glibc { link_map } => {
            glibc::tls_address(services, thread, link_map.get(), offset)
        }
        TlsModule::StaticGlibc => glibc::static_executable_tls_address(services, thread, offset),
        TlsModule::Musl { id } => musl::tls_address(services, thread, id, offset),
        TlsModule::DarwinMachO { load_bias } => {
            darwin_tlv_address(services, thread, load_bias, offset)
        }
    };

    address
        .map(VirtualAddress::new)
        .map_err(|error| error.to_string().into())
}

fn darwin_tlv_address(
    services: &dyn ProcessServices,
    thread: ThreadId,
    load_bias: LoadBias,
    descriptor_image_addr: u64,
) -> Result<u64, TlsError> {
    let regs = services
        .registers(thread)
        .ok_or_else(|| failed("could not read thread registers for Mach-O TLV lookup"))?;
    let tsd_base = regs.thread_pointer() & !7;
    if tsd_base == 0 {
        return Err(failed(
            "thread has no Darwin TSD base (TPIDRRO_EL0 is zero)",
        ));
    }
    let descriptor_va = load_bias
        .load(crate::ImageAddress::new(descriptor_image_addr))
        .ok_or_else(|| failed("Mach-O TLV descriptor address overflow"))?
        .get();
    let mut desc = [0_u8; 24];
    if !services.read(descriptor_va, &mut desc) {
        return Err(failed(format!(
            "Mach-O TLV descriptor at {descriptor_va:#x} is unreadable"
        )));
    }
    let read_le = |off: usize| -> u64 {
        desc.get(off..off + 8)
            .and_then(|s| <[u8; 8]>::try_from(s).ok())
            .map_or(0, u64::from_le_bytes)
    };
    let thunk = read_le(0);
    let word1 = read_le(8);
    let word2 = read_le(16);

    let stripped_thunk = thunk & 0x0000_7fff_ffff_ffff;
    let mut insn_bytes = [0_u8; 4];
    let compact_32 = stripped_thunk != 0
        && services.read(stripped_thunk, &mut insn_bytes)
        && (u32::from_le_bytes(insn_bytes) & 0xffff_ffe0) == 0xb940_0800;
    let (key, offset) = if compact_32 {
        (word1 & 0xffff_ffff, word1 >> 32)
    } else {
        (word1, word2)
    };

    let slot_addr = key
        .checked_mul(8)
        .and_then(|o| tsd_base.checked_add(o))
        .ok_or_else(|| failed("Mach-O TLV TSD slot overflow"))?;
    let mut block_bytes = [0_u8; 8];
    if !services.read(slot_addr, &mut block_bytes) {
        return Err(failed(format!(
            "Darwin TSD slot {key} at {slot_addr:#x} is unreadable"
        )));
    }
    let block_base = u64::from_le_bytes(block_bytes);
    if block_base == 0 {
        return Err(TlsError::Deferred);
    }
    block_base
        .checked_add(offset)
        .ok_or_else(|| failed("Mach-O TLV address overflow"))
}

pub(crate) fn thread_pointer(
    services: &dyn ProcessServices,
    thread: ThreadId,
) -> Result<u64, TlsError> {
    let thread_pointer = services
        .registers(thread)
        .ok_or_else(|| failed(format!("the registers of thread {thread} are unavailable")))?
        .thread_pointer();
    if thread_pointer == 0 {
        return Err(TlsError::Deferred);
    }

    // On `x86_64` (variant II TLS), `%fs:0` holds a self-pointer to the TCB; reject anything else.
    if read_word(services, Some(thread_pointer))? != thread_pointer {
        return Err(failed(format!(
            "the thread pointer {thread_pointer:#x} does not address a thread control block"
        )));
    }

    Ok(thread_pointer)
}

pub(crate) fn dtv(services: &dyn ProcessServices, thread_pointer: u64) -> Result<u64, TlsError> {
    read_word(services, thread_pointer.checked_add(DTV_POINTER_OFFSET))
}

pub(crate) fn read_word(
    services: &dyn ProcessServices,
    address: Option<u64>,
) -> Result<u64, TlsError> {
    let address = address.ok_or_else(|| failed("the C library's thread state overflows"))?;
    let mut bytes = [0; 8];
    if services.read(address, &mut bytes) {
        Ok(u64::from_le_bytes(bytes))
    } else {
        Err(failed(format!(
            "the C library's thread state at {address:#x} is unreadable"
        )))
    }
}

pub trait ProcessServices {
    fn read(&self, address: u64, output: &mut [u8]) -> bool;

    fn read_descriptor(&self, address: u64, output: &mut [u8; DESCRIPTOR_SIZE]) -> bool {
        self.read(address, output)
    }

    fn registers(&self, thread: ThreadId) -> Option<Registers>;

    fn lookup_symbol(&self, object: Option<&str>, symbol: &str) -> Option<u64>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TlsError {
    Deferred,
    NoTls,
    Failed(String),
}

impl std::fmt::Display for TlsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Deferred => {
                formatter.write_str("the thread has not allocated the module's TLS block")
            }
            Self::NoTls => formatter.write_str("the module has no TLS block"),
            Self::Failed(message) => formatter.write_str(message),
        }
    }
}

pub(crate) fn failed(message: impl Into<String>) -> TlsError {
    TlsError::Failed(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn musl(id: u64) -> TlsModule {
        TlsModule::Musl {
            id: NonZeroU64::new(id).expect("module numbers start at one"),
        }
    }

    #[test]
    fn each_c_library_identifies_its_modules_tls() {
        let link_maps = [
            LoadBias::new(0x1000),
            LoadBias::new(0x2000),
            LoadBias::new(0x3000),
            LoadBias::new(0x4000),
            LoadBias::new(0x5000),
        ]
        .map(|load_bias| (load_bias, VirtualAddress::new(load_bias.get() + 1)));

        let has_tls = BTreeMap::from([
            (LoadBias::new(0x1000), true),
            (LoadBias::new(0x2000), false),
            (LoadBias::new(0x3000), true),
            (LoadBias::new(0x5000), true),
        ]);
        assert_eq!(
            CLibrary::Musl.tls_modules(&link_maps, LoadBias::new(0x1000), &has_tls),
            BTreeMap::from([
                (LoadBias::new(0x1000), musl(1)),
                (LoadBias::new(0x3000), musl(2))
            ])
        );

        assert_eq!(
            CLibrary::Musl.tls_modules(&[], LoadBias::new(0x1000), &has_tls),
            BTreeMap::from([(LoadBias::new(0x1000), musl(1))])
        );
        assert_eq!(
            CLibrary::Musl.tls_modules(&link_maps[1..3], LoadBias::new(0x2000), &has_tls),
            BTreeMap::from([(LoadBias::new(0x3000), musl(1))])
        );

        assert_eq!(
            CLibrary::Glibc.tls_modules(&link_maps[..2], LoadBias::new(0x1000), &has_tls),
            BTreeMap::from([
                (
                    LoadBias::new(0x1000),
                    TlsModule::Glibc {
                        link_map: VirtualAddress::new(0x1001)
                    }
                ),
                (
                    LoadBias::new(0x2000),
                    TlsModule::Glibc {
                        link_map: VirtualAddress::new(0x2001)
                    }
                ),
            ])
        );

        assert_eq!(
            CLibrary::StaticGlibc.tls_modules(&link_maps[..3], LoadBias::new(0x1000), &has_tls),
            BTreeMap::from([(LoadBias::new(0x1000), TlsModule::StaticGlibc)])
        );
        assert_eq!(
            CLibrary::StaticGlibc.tls_modules(&[], LoadBias::new(0x2000), &has_tls),
            BTreeMap::new()
        );
        assert_eq!(
            CLibrary::Darwin.tls_modules(&[], LoadBias::new(0x1000), &has_tls),
            BTreeMap::from([
                (
                    LoadBias::new(0x1000),
                    TlsModule::DarwinMachO {
                        load_bias: LoadBias::new(0x1000)
                    }
                ),
                (
                    LoadBias::new(0x3000),
                    TlsModule::DarwinMachO {
                        load_bias: LoadBias::new(0x3000)
                    }
                ),
                (
                    LoadBias::new(0x5000),
                    TlsModule::DarwinMachO {
                        load_bias: LoadBias::new(0x5000)
                    }
                ),
            ])
        );
    }
}
