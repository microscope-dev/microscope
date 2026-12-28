#![allow(unsafe_code, reason = "perf events are system calls and shared memory")]

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

use nix::libc;

pub use microscope_infra::ring::{DATA_HEAD, DATA_TAIL, HEAP_DATA, RingMemory};

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Attr {
    pub kind: u32,
    pub size: u32,
    pub config: u64,
    pub sample_period: u64,
    pub sample_type: u64,
    pub read_format: u64,
    pub flags: u64,
    pub wakeup_watermark: u32,
    pub bp_type: u32,
    pub bp_addr: u64,
    pub bp_len: u64,
    pub branch_sample_type: u64,
    pub sample_regs_user: u64,
    pub sample_stack_user: u32,
    pub clockid: i32,
    pub sample_regs_intr: u64,
    pub aux_watermark: u32,
    pub sample_max_stack: u16,
    pub reserved_2: u16,
    pub aux_sample_size: u32,
    pub aux_action: u32,
    pub sig_data: u64,
    pub config3: u64,
}

pub const ATTR_SIZE: u32 = 136;
const _: () = assert!(std::mem::size_of::<Attr>() == ATTR_SIZE as usize);

impl Attr {
    /// Sets a single bit in `config`, `config1` (`bp_addr` union slot), or
    /// `config2` (`bp_len` union slot) as named by sysfs `format/*` files.
    pub const fn set_config_bit(&mut self, field: super::precision::ConfigField, bit: u32) {
        if bit >= 64 {
            return;
        }
        let mask = 1_u64 << bit;
        match field {
            super::precision::ConfigField::Config => self.config |= mask,
            super::precision::ConfigField::Config1 => self.bp_addr |= mask,
            super::precision::ConfigField::Config2 => self.bp_len |= mask,
        }
    }
}

pub const TYPE_HARDWARE: u32 = 0;

pub const TYPE_SOFTWARE: u32 = 1;

pub const TYPE_RAW: u32 = 4;

pub const TYPE_BREAKPOINT: u32 = 5;

pub const COUNT_HW_CPU_CYCLES: u64 = 0;

pub const COUNT_HW_INSTRUCTIONS: u64 = 1;

pub const COUNT_HW_CACHE_REFERENCES: u64 = 2;

pub const COUNT_HW_CACHE_MISSES: u64 = 3;

pub const COUNT_HW_BRANCH_INSTRUCTIONS: u64 = 4;

pub const COUNT_HW_BRANCH_MISSES: u64 = 5;

pub const COUNT_SW_CPU_CLOCK: u64 = 0;

pub const COUNT_SW_TASK_CLOCK: u64 = 1;

pub const COUNT_SW_PAGE_FAULTS: u64 = 2;

pub const COUNT_SW_PAGE_FAULTS_MIN: u64 = 5;

pub const COUNT_SW_PAGE_FAULTS_MAJ: u64 = 6;

pub const COUNT_SW_DUMMY: u64 = 9;

pub const COUNT_SW_BPF_OUTPUT: u64 = 10;

pub const BREAKPOINT_WRITE: u32 = 2;

pub const BREAKPOINT_EXECUTE: u32 = 4;

pub mod flag {
    pub const DISABLED: u64 = 1 << 0;

    pub const INHERIT: u64 = 1 << 1;

    pub const PINNED: u64 = 1 << 2;

    pub const EXCLUDE_KERNEL: u64 = 1 << 5;

    pub const EXCLUDE_HV: u64 = 1 << 6;

    pub const MMAP: u64 = 1 << 8;

    pub const COMM: u64 = 1 << 9;

    pub const FREQ: u64 = 1 << 10;

    pub const ENABLE_ON_EXEC: u64 = 1 << 12;

    pub const TASK: u64 = 1 << 13;

    pub const WATERMARK: u64 = 1 << 14;

    pub const PRECISE_IP_SHIFT: u64 = 15;
    pub const PRECISE_IP_MASK: u64 = 3 << PRECISE_IP_SHIFT;

    pub const SAMPLE_ID_ALL: u64 = 1 << 18;

    pub const EXCLUDE_CALLCHAIN_KERNEL: u64 = 1 << 21;

    pub const MMAP2: u64 = 1 << 23;

    pub const COMM_EXEC: u64 = 1 << 24;

    pub const USE_CLOCKID: u64 = 1 << 25;

    pub const CONTEXT_SWITCH: u64 = 1 << 26;

    pub const INHERIT_THREAD: u64 = 1 << 35;
}

pub mod sample {
    pub const IP: u64 = 1 << 0;

    pub const TID: u64 = 1 << 1;

    pub const TIME: u64 = 1 << 2;

    pub const CALLCHAIN: u64 = 1 << 5;

    pub const CPU: u64 = 1 << 7;

    pub const PERIOD: u64 = 1 << 8;

    pub const RAW: u64 = 1 << 10;

    pub const REGS_USER: u64 = 1 << 12;

    pub const STACK_USER: u64 = 1 << 13;

    pub const IDENTIFIER: u64 = 1 << 16;
}

const FLAG_FD_CLOEXEC: libc::c_ulong = 1 << 3;
const IOC_ENABLE: libc::Ioctl = 0x2400;
const IOC_DISABLE: libc::Ioctl = 0x2401;
const IOC_REFRESH: libc::Ioctl = 0x2402;
const IOC_SET_OUTPUT: libc::Ioctl = 0x2405;

const IOC_ID: libc::Ioctl = 0x8008_2407_u32 as libc::Ioctl;

const IOC_SET_BPF: libc::Ioctl = 0x4004_2408;

const BPF_MAP_UPDATE_ELEM: libc::c_long = 2;

pub const FORMAT_TOTAL_TIME_ENABLED: u64 = 1 << 0;
pub const FORMAT_TOTAL_TIME_RUNNING: u64 = 1 << 1;
pub const FORMAT_LOST: u64 = 1 << 4;
pub const COUNTS_FORMAT: u64 = FORMAT_TOTAL_TIME_RUNNING | FORMAT_LOST;

/// What an event opened with [`COUNTS_FORMAT`] reads as.
#[derive(Debug, Clone, Copy)]
pub struct EventCounts {
    pub count: u64,
    /// How long it had a counter, in nanoseconds.
    pub ran: u64,
    pub lost: u64,
}

pub fn counts(fd: &OwnedFd) -> std::io::Result<EventCounts> {
    let mut words = [[0_u8; 8]; 3];
    let read = rustix::io::read(fd, words.as_flattened_mut())?;
    if read != words.as_flattened().len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!("a perf event's counts read {read} of 24 bytes"),
        ));
    }

    let [count, ran, lost] = words.map(u64::from_ne_bytes);
    Ok(EventCounts { count, ran, lost })
}

pub fn open(attr: &Attr, pid: i32, cpu: i32) -> std::io::Result<OwnedFd> {
    open_in_group(attr, pid, cpu, -1)
}

/// Opens an event. The kernel refuses a frequency above its limit, which it lowers whenever
/// samples take it too long, so one that no longer fits is lowered too.
pub fn open_in_group(attr: &Attr, pid: i32, cpu: i32, group_fd: i32) -> std::io::Result<OwnedFd> {
    let mut attr = *attr;
    loop {
        let error = match open_as_asked(attr, pid, cpu, group_fd) {
            Err(error) if error.raw_os_error() == Some(libc::EINVAL) => error,
            opened => return opened,
        };

        match max_sample_rate().map(u64::from) {
            Some(limit) if attr.flags & flag::FREQ != 0 && attr.sample_period > limit => {
                attr.sample_period = limit;
            }
            _ => return Err(error),
        }
    }
}

/// The most samples a second the kernel now allows an event to ask for.
#[must_use]
pub fn max_sample_rate() -> Option<u32> {
    let limit = std::fs::read_to_string("/proc/sys/kernel/perf_event_max_sample_rate").ok()?;
    limit.trim().parse().ok().filter(|&limit| limit > 0)
}

fn open_as_asked(mut attr: Attr, pid: i32, cpu: i32, group_fd: i32) -> std::io::Result<OwnedFd> {
    record!(
        "perf open: type {} flags {:#x} pid {pid} cpu {cpu}",
        attr.kind,
        attr.flags
    );

    // SAFETY: `attr` is a valid, initialized perf_event_attr of the size
    // it declares, which the call may write and which outlives it. The
    // integers are passed as the `long`s the variadic call reads.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_perf_event_open,
            std::ptr::from_mut(&mut attr),
            libc::c_long::from(pid),
            libc::c_long::from(cpu),
            libc::c_long::from(group_fd),
            FLAG_FD_CLOEXEC,
        )
    };

    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }

    let fd = i32::try_from(fd).map_err(|_| std::io::Error::from_raw_os_error(libc::EBADF))?;

    // SAFETY: the kernel just returned this descriptor, which nothing else
    // owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub fn open_counter(
    pid: u32,
    kind: u32,
    config: u64,
    enable_on_exec: bool,
    exclude_kernel: bool,
) -> std::io::Result<OwnedFd> {
    open_counter_in_group(pid, kind, config, -1, enable_on_exec, exclude_kernel)
}

pub fn open_counter_in_group(
    pid: u32,
    kind: u32,
    config: u64,
    group_fd: i32,
    enable_on_exec: bool,
    exclude_kernel: bool,
) -> std::io::Result<OwnedFd> {
    let mut flags = flag::INHERIT | flag::EXCLUDE_HV;
    if exclude_kernel {
        flags |= flag::EXCLUDE_KERNEL;
    }
    if enable_on_exec && group_fd < 0 {
        flags |= flag::DISABLED | flag::ENABLE_ON_EXEC;
    }
    let attr = Attr {
        kind,
        size: ATTR_SIZE,
        config,
        read_format: FORMAT_TOTAL_TIME_ENABLED | FORMAT_TOTAL_TIME_RUNNING,
        flags,
        ..Attr::default()
    };
    let pid = i32::try_from(pid).map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    open_in_group(&attr, pid, -1, group_fd)
}

pub fn read_counter(fd: &OwnedFd) -> std::io::Result<u64> {
    let mut bytes = [0_u8; 24];
    let read = rustix::io::read(fd, &mut bytes[..])?;
    if read != bytes.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!("a perf counter read {read} of 24 bytes"),
        ));
    }
    let raw = u64::from_ne_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]);
    let enabled = u64::from_ne_bytes([
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    ]);
    let running = u64::from_ne_bytes([
        bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22], bytes[23],
    ]);
    if enabled > 0 && running == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "perf counter was never scheduled",
        ));
    }
    if running == 0 || running >= enabled {
        return Ok(raw);
    }
    // Scale multiplexed counter reads by enabled / running using u128 to avoid overflow.
    let scaled = (u128::from(raw)
        .saturating_mul(u128::from(enabled))
        .saturating_add(u128::from(running) / 2))
        / u128::from(running);
    Ok(u64::try_from(scaled).unwrap_or(u64::MAX))
}

#[repr(C)]
#[derive(Debug, Default)]
struct ProcmapQuery {
    size: u64,
    query_flags: u64,
    query_addr: u64,
    vma_start: u64,
    vma_end: u64,
    vma_flags: u64,
    vma_page_size: u64,
    vma_offset: u64,
    inode: u64,
    dev_major: u32,
    dev_minor: u32,
    vma_name_size: u32,
    build_id_size: u32,
    vma_name_addr: u64,
    build_id_addr: u64,
}

const PROCMAP_QUERY: libc::Ioctl = 0xC068_6611_u32 as libc::Ioctl;

const VMA_WRITABLE: u64 = 0x02;
const VMA_EXECUTABLE: u64 = 0x04;

pub struct Vma {
    pub start: u64,
    pub end: u64,
    pub offset: u64,
    pub inode: u64,
    pub writable: bool,

    pub name: Vec<u8>,
}

pub fn executable_vma(maps: &std::fs::File, address: u64) -> std::io::Result<Option<Vma>> {
    let mut name = vec![0_u8; 4096];
    let mut query = ProcmapQuery {
        size: std::mem::size_of::<ProcmapQuery>() as u64,
        query_flags: VMA_EXECUTABLE,
        query_addr: address,
        vma_name_size: u32::try_from(name.len()).unwrap_or(u32::MAX),
        vma_name_addr: name.as_mut_ptr() as u64,
        ..ProcmapQuery::default()
    };

    // SAFETY: the request reads and writes `query`, which is the kernel's
    // struct and says its own size, and writes at most `vma_name_size`
    // bytes to `name`, which outlives the call.
    let result = unsafe { libc::ioctl(maps.as_raw_fd(), PROCMAP_QUERY, &raw mut query) };
    if result < 0 {
        let error = std::io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ENOENT) => Ok(None),
            _ => Err(error),
        };
    }

    name.truncate(query.vma_name_size.saturating_sub(1) as usize);
    Ok(Some(Vma {
        start: query.vma_start,
        end: query.vma_end,
        offset: query.vma_offset,
        inode: query.inode,
        writable: query.vma_flags & VMA_WRITABLE != 0,
        name,
    }))
}

fn ioctl_int(fd: &OwnedFd, request: libc::Ioctl, arg: libc::c_int) -> std::io::Result<()> {
    // SAFETY: the request takes an integer argument, and the descriptor is
    // a perf event this process owns.
    let result = unsafe { libc::ioctl(fd.as_raw_fd(), request, arg) };
    if result < 0 {
        return Err(std::io::Error::last_os_error());
    }

    Ok(())
}

pub fn enable(fd: &OwnedFd, enabled: bool) -> std::io::Result<()> {
    ioctl_int(fd, if enabled { IOC_ENABLE } else { IOC_DISABLE }, 0)
}

pub fn refresh(fd: &OwnedFd, count: i32) -> std::io::Result<()> {
    ioctl_int(fd, IOC_REFRESH, count)
}

pub fn set_output(fd: &OwnedFd, ring: &OwnedFd) -> std::io::Result<()> {
    // SAFETY: the request takes the descriptor of another perf event, and
    // both descriptors are perf events this process owns.
    let result = unsafe { libc::ioctl(fd.as_raw_fd(), IOC_SET_OUTPUT, ring.as_raw_fd()) };
    if result < 0 {
        return Err(std::io::Error::last_os_error());
    }

    Ok(())
}

pub fn id(fd: &OwnedFd) -> std::io::Result<u64> {
    let mut id = 0_u64;

    // SAFETY: the request writes one u64 through the pointer, which points
    // at a u64 that outlives the call; the descriptor is a perf event this
    // process owns.
    let result = unsafe { libc::ioctl(fd.as_raw_fd(), IOC_ID, std::ptr::from_mut(&mut id)) };
    if result < 0 {
        return Err(std::io::Error::last_os_error());
    }

    Ok(id)
}

pub fn set_bpf(fd: &OwnedFd, program: BorrowedFd<'_>) -> std::io::Result<()> {
    // SAFETY: the request takes a program's descriptor as an integer, and
    // both descriptors are open and this process's.
    let result = unsafe { libc::ioctl(fd.as_raw_fd(), IOC_SET_BPF, program.as_raw_fd()) };
    if result < 0 {
        return Err(std::io::Error::last_os_error());
    }

    Ok(())
}

#[repr(C)]
struct MapUpdate {
    map_fd: u32,
    pad: u32,
    key: u64,
    value: u64,
    flags: u64,
}

pub fn set_output_slot(map: BorrowedFd<'_>, slot: u32, event: &OwnedFd) -> std::io::Result<()> {
    let value = u32::try_from(event.as_raw_fd()).map_err(|_| std::io::Error::other("fd"))?;
    let attr = MapUpdate {
        map_fd: u32::try_from(map.as_raw_fd()).map_err(|_| std::io::Error::other("fd"))?,
        pad: 0,
        key: std::ptr::from_ref(&slot) as u64,
        value: std::ptr::from_ref(&value) as u64,
        flags: 0,
    };

    // SAFETY: `attr` is the update the call reads, of the size given, and
    // its key and value point at u32s, as a perf event array's are, that
    // outlive the call. The kernel only reads them.
    let result = unsafe {
        libc::syscall(
            libc::SYS_bpf,
            BPF_MAP_UPDATE_ELEM,
            std::ptr::from_ref(&attr),
            std::mem::size_of::<MapUpdate>(),
        )
    };

    if result < 0 {
        return Err(std::io::Error::last_os_error());
    }

    Ok(())
}

#[derive(Debug)]
pub struct Ring {
    fd: OwnedFd,
    memory: std::sync::Mutex<RingMemory>,
}

fn ring_mapping_sizes(page: usize, pages: usize) -> std::io::Result<(usize, usize)> {
    if !page.is_power_of_two() || !pages.is_power_of_two() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("perf ring page size ({page}) and pages ({pages}) must be powers of two"),
        ));
    }
    let data_size = pages.checked_mul(page).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "perf ring data size overflow",
        )
    })?;
    let length = pages
        .checked_add(1)
        .and_then(|total| total.checked_mul(page))
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "perf ring mapping length overflow",
            )
        })?;
    Ok((data_size, length))
}

impl Ring {
    pub fn map(fd: OwnedFd, pages: usize) -> std::io::Result<Self> {
        let page = page_size();
        let (data_size, length) = ring_mapping_sizes(page, pages)?;

        // SAFETY: a fresh shared mapping of the event's descriptor, which
        // the kernel sizes and owns; nothing else refers to it.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };

        if base == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }

        let base = std::ptr::NonNull::new(base.cast::<u8>())
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::ENOMEM))?;

        Ok(Self {
            fd,
            // SAFETY: `base` came from `mmap` of `fd` with `length = (pages + 1) * page`,
            // `data_size = pages * page` is validated above as a non-overflowing power of two,
            // and `RingMemory` owns unmapping it.
            memory: std::sync::Mutex::new(unsafe {
                RingMemory::from_mapping(base, page, data_size, length)
            }),
        })
    }

    pub const fn fd(&self) -> &OwnedFd {
        &self.fd
    }

    #[cfg(test)]
    pub fn size(&self) -> usize {
        self.memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .size()
    }

    pub fn drain(&self, out: &mut Vec<u8>) -> usize {
        self.memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(out)
    }

    #[cfg(test)]
    pub fn unread(&self) -> u64 {
        self.memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .unread()
    }

    pub fn untrusted(&self) -> u64 {
        self.memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .untrusted()
    }
}

#[must_use]
pub fn page_size() -> usize {
    rustix::param::page_size()
}

#[must_use]
pub fn monotonic() -> u64 {
    nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC).map_or(0, |time| {
        u64::try_from(time.tv_sec()).unwrap_or(0) * 1_000_000_000
            + u64::try_from(time.tv_nsec()).unwrap_or(0)
    })
}

#[must_use]
pub fn thread_cpu() -> std::time::Duration {
    cpu_clock(nix::time::ClockId::CLOCK_THREAD_CPUTIME_ID)
}

#[must_use]
pub fn process_cpu() -> std::time::Duration {
    cpu_clock(nix::time::ClockId::CLOCK_PROCESS_CPUTIME_ID)
}

fn cpu_clock(clock: nix::time::ClockId) -> std::time::Duration {
    nix::time::clock_gettime(clock).map_or(std::time::Duration::ZERO, |time| {
        std::time::Duration::new(
            u64::try_from(time.tv_sec()).unwrap_or(0),
            u32::try_from(time.tv_nsec()).unwrap_or(0),
        )
    })
}

pub fn readable(fd: impl AsFd, timeout: std::time::Duration) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec};
    let mut fds = [PollFd::new(&fd, PollFlags::IN)];
    let timeout = Timespec::try_from(timeout).ok();

    rustix::event::poll(&mut fds, timeout.as_ref()).is_ok_and(|ready| ready > 0)
        && fds[0].revents().contains(PollFlags::IN)
}

pub fn wait_readable(fd: &OwnedFd) {
    use rustix::event::{PollFd, PollFlags};
    let mut fds = [PollFd::new(fd, PollFlags::IN)];
    while rustix::event::poll(&mut fds, None) == Err(rustix::io::Errno::INTR) {}
}

/// Waits up to `timeout` for `fd` to become readable, retrying on `EINTR`
/// without busy-polling or sleeping past readability.
#[must_use]
pub fn wait_readable_timeout(fd: &OwnedFd, timeout: std::time::Duration) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec};

    let deadline = std::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let ts = Timespec::try_from(remaining).ok();
        let mut fds = [PollFd::new(fd, PollFlags::IN)];
        match rustix::event::poll(&mut fds, ts.as_ref()) {
            Ok(ready) if ready > 0 => return fds[0].revents().contains(PollFlags::IN),
            Err(rustix::io::Errno::INTR) => {
                if std::time::Instant::now() >= deadline {
                    return false;
                }
            }
            Ok(_) | Err(_) => return false,
        }
    }
}

pub fn poll<'a>(fds: impl IntoIterator<Item = BorrowedFd<'a>>, timeout: std::time::Duration) {
    use rustix::event::{PollFd, PollFlags, Timespec};
    let mut fds: Vec<PollFd<'_>> = fds
        .into_iter()
        .map(|fd| PollFd::from_borrowed_fd(fd, PollFlags::IN))
        .collect();
    let timeout = Timespec::try_from(timeout).ok();
    let _ = rustix::event::poll(&mut fds, timeout.as_ref());
}

pub fn handoff() -> std::io::Result<OwnedFd> {
    use rustix::event::{EventfdFlags, eventfd};
    Ok(eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?)
}

pub fn signal(handoff: &OwnedFd) {
    let _ = rustix::io::write(handoff, &1u64.to_ne_bytes());
}

pub fn clear(handoff: &OwnedFd) {
    let _ = rustix::io::read(handoff, &mut [0; 8]);
}

pub struct Poller {
    epoll: OwnedFd,
    wake: OwnedFd,
}

const WAKE: u64 = u64::MAX;

impl Poller {
    pub fn new(rings: &[Ring]) -> std::io::Result<Self> {
        use rustix::event::{EventfdFlags, epoll, eventfd};
        let fd = epoll::create(epoll::CreateFlags::CLOEXEC)?;
        let wake = eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?;
        let indexed = rings.iter().map(|ring| &ring.fd).zip(0..);
        for (source, data) in indexed.chain([(&wake, WAKE)]) {
            epoll::add(
                &fd,
                source,
                epoll::EventData::new_u64(data),
                epoll::EventFlags::IN,
            )?;
        }
        Ok(Self { epoll: fd, wake })
    }

    pub fn wake(&self) {
        let _ = rustix::io::write(&self.wake, &1u64.to_ne_bytes());
    }

    pub fn wait(&self, rings: &[Ring], timeout: std::time::Duration) {
        use rustix::event::{Timespec, epoll};
        let mut ready = [std::mem::MaybeUninit::<epoll::Event>::uninit(); 8];
        let timeout = Timespec::try_from(timeout).ok();
        let Ok((ready, _)) = epoll::wait(&self.epoll, &mut ready, timeout.as_ref()) else {
            return;
        };

        let ended = epoll::EventFlags::HUP | epoll::EventFlags::ERR;
        for &epoll::Event { flags, data } in ready.iter() {
            let ring = usize::try_from(data.u64())
                .ok()
                .and_then(|index| rings.get(index));
            if flags.intersects(ended)
                && let Some(ring) = ring
            {
                // Detach hung-up rings (exited tasks) so `epoll_wait` does not busy-spin on `EPOLLHUP`.
                let _ = epoll::delete(&self.epoll, &ring.fd);
            }
        }
    }
}

#[must_use]
pub fn tsc() -> u64 {
    // SAFETY: RDTSC reads no memory. Every x86-64 processor has it; a
    // process that `PR_SET_TSC` forbade it faults, which microscope never
    // asks for and is not undefined behavior.
    unsafe { core::arch::x86_64::_rdtsc() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_mapping_sizes_rejects_non_power_of_two_and_overflow() {
        assert_eq!(ring_mapping_sizes(4096, 1).unwrap(), (4096, 8192));
        assert_eq!(
            ring_mapping_sizes(4096, 16).unwrap(),
            (16 * 4096, 17 * 4096)
        );
        for bad_pages in [0, 3, 5, 6, 7, 9, usize::MAX] {
            let err = ring_mapping_sizes(4096, bad_pages)
                .expect_err("must reject non-power-of-two pages");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        }
        let overflow_pages = 1_usize << (usize::BITS - 2);
        let err = ring_mapping_sizes(4096, overflow_pages)
            .expect_err("must reject data_size/length overflow");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        let err = ring_mapping_sizes(0, 4).expect_err("must reject zero page size");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn ring_map_rejects_non_power_of_two_before_mmap() {
        let file = std::fs::File::open("/dev/null").expect("open /dev/null");
        let err = Ring::map(OwnedFd::from(file), 3).expect_err("pages=3 must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }
}
