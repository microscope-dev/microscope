//! Live Linux `process_vm_readv` and `ptrace` adapters for [`crate::target::tls`].

use std::collections::{BTreeMap, BTreeSet};
use std::io::IoSliceMut;
use std::sync::Arc;

use nix::sys::ptrace;
use nix::sys::uio::{RemoteIoVec, process_vm_readv};
use nix::unistd::Pid;
use object::{Object, ObjectSymbol, SymbolKind};

use super::{mapped_module_load_bias, module_mappings};
use crate::arch::Registers;
pub use crate::target::tls::{CLibrary, DESCRIPTOR_SIZE, ProcessServices, TlsModule};
use crate::target::tls::{glibc, read_word};
use crate::{ImageAddress, LoadBias, ThreadId, VirtualAddress};

pub fn target_thread_id(
    services: &dyn ProcessServices,
    thread: Pid,
    descriptor: u64,
) -> Option<crate::runtime_model::TargetThreadId> {
    crate::target::tls::target_thread_id(
        services,
        ThreadId::new(u64::from(thread.as_raw().unsigned_abs())),
        descriptor,
    )
}

pub fn tls_address(
    services: &dyn ProcessServices,
    thread: Pid,
    module: TlsModule,
    offset: u64,
) -> Result<VirtualAddress, Arc<str>> {
    crate::target::tls::tls_address(
        services,
        ThreadId::new(u64::from(thread.as_raw().unsigned_abs())),
        module,
        offset,
    )
}

pub(in crate::backend) fn running_thread_pointers(pid: Pid) -> Result<Vec<(u64, u64)>, String> {
    let process = LiveProcess { pid };
    let threads = glibc::thread_pointers(&process).map_err(|error| error.to_string())?;
    Ok(threads
        .into_iter()
        .filter(|&(_, pointer)| read_word(&process, Some(pointer)) == Ok(pointer))
        .collect())
}

/// Resolves `glibc` `TLS` addresses in a running process via `process_vm_readv`.
///
/// Caches `_thread_db` descriptors, `link_map` addresses, and verified static `TLS` offsets,
/// flushing all caches and retrying once on lookup failure (e.g. after `dlopen`/`dlclose`).
pub struct RunningTls {
    pid: Pid,
    symbols: std::cell::RefCell<BTreeMap<SymbolKey, Option<u64>>>,
    descriptors: std::cell::RefCell<BTreeMap<u64, [u8; DESCRIPTOR_SIZE]>>,
    link_maps: std::cell::RefCell<BTreeMap<u64, u64>>,
    static_offsets: std::cell::RefCell<BTreeSet<(u64, u64)>>,
}

type SymbolKey = (Option<String>, String);

const MAX_LINK_MAPS: usize = 1 << 12;

const R_MAP: u64 = 8;
const L_ADDR: u64 = 0;
const L_NEXT: u64 = 24;

impl RunningTls {
    #[must_use]
    pub fn new(pid: u32) -> Self {
        Self {
            pid: Pid::from_raw(i32::try_from(pid).unwrap_or(0)),
            symbols: std::cell::RefCell::default(),
            descriptors: std::cell::RefCell::default(),
            link_maps: std::cell::RefCell::default(),
            static_offsets: std::cell::RefCell::default(),
        }
    }

    pub fn address(&self, thread_pointer: u64, bias: LoadBias, offset: u64) -> Result<u64, String> {
        self.try_address(thread_pointer, bias, offset).or_else(|_| {
            self.symbols.borrow_mut().clear();
            self.descriptors.borrow_mut().clear();
            self.link_maps.borrow_mut().clear();
            self.static_offsets.borrow_mut().clear();
            self.try_address(thread_pointer, bias, offset)
        })
    }

    fn try_address(&self, thread_pointer: u64, bias: LoadBias, offset: u64) -> Result<u64, String> {
        if self.pid.as_raw() <= 0 {
            return Err(format!("process {} has no Linux id", self.pid));
        }
        let services = RunningThread {
            tls: self,
            thread_pointer,
        };
        let link_map = self.link_map(&services, bias)?;
        let below = glibc::static_offset(&services, link_map).ok().flatten();
        let at = |below: u64| {
            thread_pointer
                .checked_sub(below)
                .and_then(|block| block.checked_add(offset))
        };
        if let Some(below) = below
            && self.static_offsets.borrow().contains(&(link_map, below))
        {
            return at(below).ok_or_else(|| format!("static TLS offset {below:#x} overflows"));
        }

        let thread = ThreadId::new(u64::from(self.pid.as_raw().unsigned_abs()));
        let address = glibc::tls_address(&services, thread, link_map, offset)
            .map_err(|error| error.to_string())?;
        if let Some(below) = below
            && at(below) == Some(address)
        {
            self.static_offsets.borrow_mut().insert((link_map, below));
        }
        Ok(address)
    }

    fn link_map(&self, services: &RunningThread<'_>, bias: LoadBias) -> Result<u64, String> {
        let word =
            |address: u64| read_word(services, Some(address)).map_err(|error| error.to_string());
        if let Some(&kept) = self.link_maps.borrow().get(&bias.get())
            && word(kept.wrapping_add(L_ADDR)) == Ok(bias.get())
        {
            return Ok(kept);
        }

        let r_debug = services
            .lookup_symbol(Some("ld-linux"), "_r_debug")
            .ok_or("the loader names no _r_debug")?;
        let mut map = word(r_debug.wrapping_add(R_MAP))?;
        let mut visited = BTreeSet::new();
        while map != 0 {
            if visited.len() == MAX_LINK_MAPS || !visited.insert(map) {
                return Err("the loader's list of modules does not end".to_owned());
            }
            if word(map.wrapping_add(L_ADDR))? == bias.get() {
                self.link_maps.borrow_mut().insert(bias.get(), map);
                return Ok(map);
            }
            map = word(map.wrapping_add(L_NEXT))?;
        }
        Err(format!(
            "the loader lists no module loaded with the bias {:#x}",
            bias.get()
        ))
    }
}

struct RunningThread<'a> {
    tls: &'a RunningTls,
    thread_pointer: u64,
}

impl ProcessServices for RunningThread<'_> {
    fn read(&self, address: u64, output: &mut [u8]) -> bool {
        usize::try_from(address).is_ok_and(|address| read_process(self.tls.pid, address, output))
    }

    fn registers(&self, _thread: ThreadId) -> Option<Registers> {
        let mut registers =
            Registers::from_general_registers([0; crate::arch::x86_64::GENERAL_REGISTER_COUNT]);
        registers.set_thread_pointer(self.thread_pointer);
        Some(registers)
    }

    fn read_descriptor(&self, address: u64, output: &mut [u8; DESCRIPTOR_SIZE]) -> bool {
        if let Some(kept) = self.tls.descriptors.borrow().get(&address) {
            *output = *kept;
            return true;
        }
        let read = self.read(address, output);
        if read {
            self.tls.descriptors.borrow_mut().insert(address, *output);
        }
        read
    }

    fn lookup_symbol(&self, object: Option<&str>, symbol: &str) -> Option<u64> {
        let key = (object.map(str::to_owned), symbol.to_owned());
        if let Some(&kept) = self.tls.symbols.borrow().get(&key) {
            return kept;
        }
        let found = lookup_symbol(self.tls.pid, object, symbol);
        self.tls.symbols.borrow_mut().insert(key, found);
        found
    }
}

pub struct LiveProcess {
    pub pid: Pid,
}

impl ProcessServices for LiveProcess {
    fn read(&self, address: u64, output: &mut [u8]) -> bool {
        usize::try_from(address).is_ok_and(|address| read_process(self.pid, address, output))
    }

    fn registers(&self, thread: ThreadId) -> Option<Registers> {
        let lwp = i32::try_from(thread.get()).ok().map(Pid::from_raw)?;
        ptrace::getregs(lwp)
            .ok()
            .map(super::arch::registers_from_native)
    }

    fn lookup_symbol(&self, object: Option<&str>, symbol: &str) -> Option<u64> {
        lookup_symbol(self.pid, object, symbol)
    }
}

fn read_process(pid: Pid, address: usize, output: &mut [u8]) -> bool {
    let size = output.len();
    let mut local = [IoSliceMut::new(output)];
    let remote = [RemoteIoVec {
        base: address,
        len: size,
    }];
    process_vm_readv(pid, &mut local, &remote).is_ok_and(|read| read == size)
}

fn lookup_symbol(pid: Pid, requested_object: Option<&str>, requested_symbol: &str) -> Option<u64> {
    let mappings = module_mappings(pid).ok()?;
    let mut fallback = None;

    for mapping in mappings {
        let Some(file_name) = mapping.path.file_name() else {
            continue;
        };

        let file_name = file_name.to_string_lossy();
        let preferred = requested_object.is_some_and(|object| file_name.starts_with(object));
        let Ok(bias) = mapped_module_load_bias(&mapping) else {
            continue;
        };

        let Ok(data) = std::fs::read(&mapping.path) else {
            continue;
        };

        let Ok(object) = object::File::parse(data.as_slice()) else {
            continue;
        };

        let Some(symbol) = object
            .dynamic_symbols()
            .chain(object.symbols())
            .find(|symbol| {
                symbol.is_definition()
                    && symbol.kind() != SymbolKind::Tls
                    && symbol.name().ok() == Some(requested_symbol)
            })
        else {
            continue;
        };

        let Some(address) = bias.load(ImageAddress::new(symbol.address())) else {
            continue;
        };

        let address = address.get();

        if preferred {
            return Some(address);
        }

        fallback.get_or_insert(address);
    }

    fallback
}

#[cfg(test)]
mod tests {
    use super::*;

    fn errno_place() -> (LoadBias, u64) {
        let pid = nix::unistd::getpid();
        let mapping = module_mappings(pid)
            .unwrap()
            .into_iter()
            .find(|mapping| {
                mapping
                    .path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("libc.so"))
            })
            .expect("this process maps glibc");
        let bias = mapped_module_load_bias(&mapping).unwrap();
        let data = std::fs::read(&mapping.path).unwrap();
        let object = object::File::parse(data.as_slice()).unwrap();
        let errno = object
            .dynamic_symbols()
            .find(|symbol| symbol.kind() == SymbolKind::Tls && symbol.name() == Ok("errno"))
            .expect("glibc exports errno");
        (bias, errno.address())
    }

    #[test]
    fn a_running_threads_thread_local_storage_is_found_from_memory() {
        let pid = u32::try_from(nix::unistd::getpid().as_raw()).unwrap();
        let (bias, offset) = errno_place();
        let tls = RunningTls::new(pid);
        let read_errno = |tid: u32| {
            let pointers = running_thread_pointers(Pid::from_raw(pid.cast_signed())).unwrap();
            let (_, pointer) = pointers
                .into_iter()
                .find(|&(listed, _)| listed == u64::from(tid))
                .expect("glibc lists the thread");
            let address = tls.address(pointer, bias, offset).unwrap();
            let mut value = [0; 4];
            assert!(read_process(
                Pid::from_raw(pid.cast_signed()),
                usize::try_from(address).unwrap(),
                &mut value
            ));
            i32::from_le_bytes(value)
        };

        let (ready, parked) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let other = std::thread::spawn(move || {
            nix::errno::Errno::set_raw(4321);
            let tid = u32::try_from(nix::unistd::gettid().as_raw()).unwrap();
            ready.send(tid).unwrap();
            wait.recv().ok();
        });
        let other_tid = parked
            .recv_timeout(std::time::Duration::from_secs(20))
            .unwrap();

        let own = u32::try_from(nix::unistd::gettid().as_raw()).unwrap();
        nix::errno::Errno::set_raw(1234);
        assert_eq!(read_errno(own), 1234);
        assert_eq!(read_errno(other_tid), 4321);
        nix::errno::Errno::set_raw(77);
        assert_eq!(read_errno(own), 77, "the same address read again");

        let refused = tls
            .address(0, LoadBias::new(bias.get() ^ 0x1000), offset)
            .unwrap_err();
        assert!(refused.contains("lists no module"), "{refused}");

        release.send(()).unwrap();
        other.join().unwrap();
    }
}
