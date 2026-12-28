//! Live Linux `process_vm_readv` and `ptrace` adapters for [`crate::target::tls`].

use std::collections::{BTreeMap, BTreeSet};
use std::io::IoSliceMut;
use std::sync::Arc;

use nix::sys::ptrace;
use nix::sys::uio::{RemoteIoVec, process_vm_readv};
use nix::unistd::Pid;
use object::{Object, ObjectSymbol, SymbolKind};

use super::modules::{mapped_module_load_bias, module_mappings};
use crate::arch::Registers;
pub use crate::target::tls::{DESCRIPTOR_SIZE, ProcessServices, TlsModule};
use crate::target::tls::{TlsError, glibc, read_word};
use crate::{ImageAddress, LoadBias, ThreadId, VirtualAddress};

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

const MAX_THREADS: usize = 1 << 20;

/// Walks `glibc`'s `_dl_stack_user` (caller-supplied stacks) and `_dl_stack_used`
/// (`glibc`-allocated stacks) circular lists to collect `(tid, tcb_address)` for live threads.
fn thread_pointers(services: &dyn ProcessServices) -> Result<Vec<(u64, u64)>, TlsError> {
    let glibc = glibc::Glibc::new(services);
    let rtld_global = glibc.rtld_global()?.ok_or_else(|| {
        TlsError::Failed(
            "a statically linked glibc keeps its thread lists in variables microscope does not read"
                .into(),
        )
    })?;

    let next = glibc.field("_thread_db_list_t_next")?;
    let link = glibc.field("_thread_db_pthread_list")?;
    let id = glibc.field("_thread_db_pthread_tid")?;
    let mut threads = Vec::new();

    for list in [
        "_thread_db_rtld_global__dl_stack_user",
        "_thread_db_rtld_global__dl_stack_used",
    ] {
        let head = glibc.field(list)?.address(rtld_global, 0)?;
        let mut node = glibc.fetch(next, head, 0)?;
        let mut visited = BTreeSet::new();

        while node != head {
            if visited.len() == MAX_THREADS || !visited.insert(node) {
                return Err(TlsError::Failed(format!(
                    "{list} does not lead back to its head"
                )));
            }

            let descriptor = node
                .checked_add_signed(-i64::from(link.offset))
                .ok_or_else(|| {
                    TlsError::Failed(format!("a thread in {list} at {node:#x} overflows"))
                })?;

            let tid = glibc.fetch(id, descriptor, 0)?;
            if tid != 0 && tid <= u64::from(i32::MAX.cast_unsigned()) {
                threads.push((tid, descriptor));
            }

            node = glibc.fetch(next, node, 0)?;
        }
    }

    Ok(threads)
}

fn static_offset(services: &dyn ProcessServices, link_map: u64) -> Result<Option<u64>, TlsError> {
    let glibc = glibc::Glibc::new(services);
    let offset = glibc.fetch_named("_thread_db_link_map_l_tls_offset", link_map, 0)?;
    Ok(
        (offset != glibc::NO_TLS_OFFSET && offset != glibc::FORCED_DYNAMIC_TLS_OFFSET)
            .then_some(offset),
    )
}

pub(in crate::backend) fn running_thread_pointers(pid: Pid) -> Result<Vec<(u64, u64)>, String> {
    let process = LiveProcess { pid };
    let threads = thread_pointers(&process).map_err(|error| error.to_string())?;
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
        let below = static_offset(&services, link_map).ok().flatten();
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
    use proptest::prelude::*;
    use proptest::sample::{Index, subsequence};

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

    #[test]
    fn a_static_program_has_no_thread_list() {
        let mut static_library = glibc::tests::threaded(&[], &[]);
        static_library.symbols.remove("__nptl_rtld_global");
        assert!(thread_pointers(&static_library).is_err());
    }

    #[derive(Debug, Clone, Copy)]
    enum Links {
        Intact,
        Cycle { from: Index, to: Index },
        Broken { at: Index },
    }

    proptest! {
        #[test]
        fn thread_lists_give_their_live_threads(
            (given, allocated, links, damaged) in (0..5_usize, 0..5_usize).prop_flat_map(
                |(given, allocated)| {
                    let tid = prop_oneof![
                        1 => Just(0_u64),
                        4 => 1_u64..=u64::from(i32::MAX.cast_unsigned()),
                        1 => Just(u64::from(i32::MAX.cast_unsigned())),
                        1 => Just(1 << 31),
                        1 => Just(u64::from(u32::MAX)),
                    ];
                    let places = subsequence((0..16_u64).collect::<Vec<_>>(), given + allocated)
                        .prop_shuffle();
                    let links = prop_oneof![
                        2 => Just(Links::Intact),
                        1 => (any::<Index>(), any::<Index>())
                            .prop_map(|(from, to)| Links::Cycle { from, to }),
                        1 => any::<Index>().prop_map(|at| Links::Broken { at }),
                    ];
                    (
                        places,
                        proptest::collection::vec(tid, given + allocated),
                        links,
                        any::<bool>(),
                    )
                        .prop_map(move |(places, tids, links, second)| {
                            let threads = places
                                .into_iter()
                                .map(|place| 0x7100_0000 + place * 0x1000)
                                .zip(tids)
                                .collect::<Vec<_>>();
                            let (first, rest) = threads.split_at(given);
                            (first.to_vec(), rest.to_vec(), links, second)
                        })
                }
            )
        ) {
            const LIST: u64 = 0x2c0;
            let mut process = glibc::tests::threaded(&given, &allocated);
            let list = if damaged { &allocated } else { &given };
            let name = if damaged { "_dl_stack_used" } else { "_dl_stack_user" };

            let failure = match (links, list.is_empty()) {
                (Links::Intact, _) | (_, true) => None,
                (Links::Cycle { from, to }, false) => {
                    let from = from.index(list.len());
                    let to = to.index(from + 1);
                    process.word(list[from].0 + LIST, list[to].0 + LIST);
                    Some(format!("{name} does not lead back to its head"))
                }
                (Links::Broken { at }, false) => {
                    let at = at.index(list.len());
                    process.word(list[at].0 + LIST, 0x9900_0000);
                    Some("unreadable".to_owned())
                }
            };

            let threads = thread_pointers(&process);
            match failure {
                None => {
                    let live = given
                        .iter()
                        .chain(&allocated)
                        .filter(|(_, tid)| *tid != 0 && *tid <= u64::from(i32::MAX.cast_unsigned()))
                        .map(|&(descriptor, tid)| (tid, descriptor))
                        .collect::<Vec<_>>();
                    prop_assert_eq!(threads, Ok(live));
                }
                Some(reason) => match threads {
                    Err(TlsError::Failed(message)) => {
                        prop_assert!(message.contains(&reason), "{message}");
                    }
                    threads => prop_assert!(false, "expected {reason}, got {threads:?}"),
                },
            }
        }
    }
}
