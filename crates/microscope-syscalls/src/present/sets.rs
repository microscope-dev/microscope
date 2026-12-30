//! Linux flag and enum constant sets for syscall argument presentation.
//!
//! Each set declares its constants once via [`define_flag_set!`], generating
//! both the `wasm32`-compatible lookup tables and native `nix::libc` parity tests.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Flags,
    Enum,
}

#[derive(Debug, Clone, Copy)]
pub struct Set {
    pub shape: Shape,
    pub narrow: bool,
    pub names: &'static [(u64, &'static str)],
}

const fn flags(names: &'static [(u64, &'static str)]) -> Set {
    Set {
        shape: Shape::Flags,
        narrow: true,
        names,
    }
}

const fn wide_flags(names: &'static [(u64, &'static str)]) -> Set {
    Set {
        shape: Shape::Flags,
        narrow: false,
        names,
    }
}

const fn values(names: &'static [(u64, &'static str)]) -> Set {
    Set {
        shape: Shape::Enum,
        narrow: true,
        names,
    }
}

#[expect(
    clippy::cast_sign_loss,
    reason = "C constants use two's-complement bit patterns"
)]
const fn c_i32(value: i32) -> u64 {
    value as u32 as u64
}

#[expect(
    clippy::cast_sign_loss,
    reason = "C constants use two's-complement bit patterns"
)]
const fn c_i16(value: i16) -> u64 {
    value as u16 as u64
}

const fn c_u32(value: u32) -> u64 {
    value as u64
}

const fn c_u64(value: u64) -> u64 {
    value
}

macro_rules! flag_entry_val {
    (i32, $v:expr) => {
        c_i32($v)
    };
    (i16, $v:expr) => {
        c_i16($v)
    };
    (u32, $v:expr) => {
        c_u32($v)
    };
    (u64, $v:expr) => {
        c_u64($v)
    };
}

macro_rules! flag_entries {
    (@acc $ty:ident; [ $($out:expr,)* ]; ) => {
        &[ $($out,)* ]
    };
    (@acc $ty:ident; [ $($out:expr,)* ]; @raw $val:expr => $label:literal $(, $($rest:tt)*)?) => {
        flag_entries!(@acc $ty; [ $($out,)* ($val, $label), ]; $($($rest)*)?)
    };
    (@acc $ty:ident; [ $($out:expr,)* ]; $cname:ident = $val:expr => $label:literal $(, $($rest:tt)*)?) => {
        flag_entries!(@acc $ty; [ $($out,)* (flag_entry_val!($ty, $val), $label), ]; $($($rest)*)?)
    };
    (@acc $ty:ident; [ $($out:expr,)* ]; $cname:ident = $val:expr $(, $($rest:tt)*)?) => {
        flag_entries!(@acc $ty; [ $($out,)* (flag_entry_val!($ty, $val), stringify!($cname)), ]; $($($rest)*)?)
    };
}

#[cfg(all(test, target_arch = "x86_64", target_os = "linux"))]
macro_rules! assert_libc_entries {
    ($ty:ident; ) => {};
    ($ty:ident; @raw $val:expr => $label:literal $(, $($rest:tt)*)?) => {
        assert_libc_entries!($ty; $($($rest)*)?);
    };
    ($ty:ident; $cname:ident = $val:expr => $label:literal $(, $($rest:tt)*)?) => {
        assert_eq!($val as $ty, nix::libc::$cname, stringify!($cname));
        assert_libc_entries!($ty; $($($rest)*)?);
    };
    ($ty:ident; $cname:ident = $val:expr $(, $($rest:tt)*)?) => {
        assert_eq!($val as $ty, nix::libc::$cname, stringify!($cname));
        assert_libc_entries!($ty; $($($rest)*)?);
    };
}

macro_rules! define_flag_set {
    (
        $(
            $vis:vis $name:ident $( [ $( $key:literal )|+ : $ctor:ident ] )? ($ty:ident) {
                $($entries:tt)*
            }
        )*
    ) => {
        $(
            $vis const $name: &[(u64, &str)] = flag_entries!(@acc $ty; []; $($entries)*);
        )*

        #[must_use]
        pub fn set(name: &str) -> Option<Set> {
            Some(match name {
                $(
                    $(
                        $( $key )|+ => $ctor($name),
                    )?
                )*
                _ => return None,
            })
        }

        #[cfg(all(test, target_arch = "x86_64", target_os = "linux"))]
        #[test]
        fn flag_set_constants_match_libc() {
            $(
                assert_libc_entries!($ty; $($entries)*);
            )*
        }
    };
}

define_flag_set! {
    pub ACCESS_MODES (i32) {
        O_RDONLY = 0,
        O_WRONLY = 1,
        O_RDWR = 2,
    }
    OPEN ["open" | "oflags": flags] (i32) {
        O_CREAT = 64,
        O_EXCL = 128,
        O_NOCTTY = 256,
        O_TRUNC = 512,
        O_APPEND = 1024,
        O_NONBLOCK = 2048,
        O_DSYNC = 4096,
        @raw 0o20_000 => "FASYNC",
        O_DIRECT = 16384,
        O_LARGEFILE = 0,
        O_DIRECTORY = 65536,
        O_NOFOLLOW = 131_072,
        O_NOATIME = 262_144,
        O_CLOEXEC = 524_288,
        @raw 0o4_000_000 => "__O_SYNC",
        O_PATH = 2_097_152,
        @raw 0o20_000_000 => "__O_TMPFILE",
    }
    EFD ["efd": flags] (i32) {
        @raw 1 => "EFD_SEMAPHORE",
        O_NONBLOCK = 2048 => "EFD_NONBLOCK",
        O_CLOEXEC = 524_288 => "EFD_CLOEXEC",
    }
    IN_INIT ["in_init": flags] (i32) {
        O_NONBLOCK = 2048 => "IN_NONBLOCK",
        O_CLOEXEC = 524_288 => "IN_CLOEXEC",
    }
    MMAP_PROT ["mmap_prot": flags] (i32) {
        PROT_READ = 1,
        PROT_WRITE = 2,
        PROT_EXEC = 4,
        PROT_GROWSDOWN = 16_777_216,
        PROT_GROWSUP = 33_554_432,
    }
    pub MAP_TYPES (i32) {
        MAP_SHARED = 1,
        MAP_PRIVATE = 2,
        MAP_SHARED_VALIDATE = 3,
    }
    MMAP_FLAGS ["mmap_flags": flags] (i32) {
        MAP_FIXED = 16,
        MAP_ANONYMOUS = 32,
        MAP_32BIT = 64,
        MAP_GROWSDOWN = 256,
        MAP_DENYWRITE = 2048,
        MAP_EXECUTABLE = 4096,
        MAP_LOCKED = 8192,
        MAP_NORESERVE = 16384,
        MAP_POPULATE = 32768,
        MAP_NONBLOCK = 65536,
        MAP_STACK = 131_072,
        MAP_HUGETLB = 262_144,
        MAP_SYNC = 524_288,
        MAP_FIXED_NOREPLACE = 1_048_576,
    }
    WHENCE ["whence": values] (i32) {
        SEEK_SET = 0,
        SEEK_CUR = 1,
        SEEK_END = 2,
        SEEK_DATA = 3,
        SEEK_HOLE = 4,
    }
    SIGPROCMASK ["sigprocmask": values] (i32) {
        SIG_BLOCK = 0,
        SIG_UNBLOCK = 1,
        SIG_SETMASK = 2,
    }
    IOCTL ["ioctl": values] (raw) {
        @raw 0x5401 => "TCGETS",
        @raw 0x5402 => "TCSETS",
        @raw 0x5403 => "TCSETSW",
        @raw 0x5404 => "TCSETSF",
        @raw 0x5413 => "TIOCGWINSZ",
        @raw 0x5414 => "TIOCSWINSZ",
        @raw 0x540f => "TIOCGPGRP",
        @raw 0x5410 => "TIOCSPGRP",
        @raw 0x540e => "TIOCSCTTY",
        @raw 0x5422 => "TIOCNOTTY",
        @raw 0x8004_5430 => "TIOCGPTN",
        @raw 0x4004_5431 => "TIOCSPTLCK",
        @raw 0x541b => "FIONREAD",
        @raw 0x5421 => "FIONBIO",
        @raw 0x5451 => "FIOCLEX",
        @raw 0x5450 => "FIONCLEX",
        @raw 0x5452 => "FIOASYNC",
        @raw 0x8008_6601 => "FS_IOC_GETFLAGS",
        @raw 0x4008_6602 => "FS_IOC_SETFLAGS",
    }
    ACCESS ["access": flags] (i32) {
        R_OK = 4,
        W_OK = 2,
        X_OK = 1,
    }
    MREMAP ["mremap": flags] (i32) {
        MREMAP_MAYMOVE = 1,
        MREMAP_FIXED = 2,
        @raw 4 => "MREMAP_DONTUNMAP",
    }
    MSYNC ["msync": flags] (i32) {
        MS_ASYNC = 1,
        MS_INVALIDATE = 2,
        MS_SYNC = 4,
    }
    MADVISE ["madvise": values] (i32) {
        MADV_NORMAL = 0,
        MADV_RANDOM = 1,
        MADV_SEQUENTIAL = 2,
        MADV_WILLNEED = 3,
        MADV_DONTNEED = 4,
        MADV_FREE = 8,
        MADV_REMOVE = 9,
        MADV_DONTFORK = 10,
        MADV_DOFORK = 11,
        MADV_MERGEABLE = 12,
        MADV_UNMERGEABLE = 13,
        MADV_HUGEPAGE = 14,
        MADV_NOHUGEPAGE = 15,
        MADV_DONTDUMP = 16,
        MADV_DODUMP = 17,
        MADV_WIPEONFORK = 18,
        MADV_KEEPONFORK = 19,
        MADV_COLD = 20,
        MADV_PAGEOUT = 21,
        MADV_POPULATE_READ = 22,
        MADV_POPULATE_WRITE = 23,
        MADV_HWPOISON = 100,
        @raw 25 => "MADV_COLLAPSE",
    }
    AF ["af": values] (i32) {
        AF_UNSPEC = 0,
        AF_UNIX = 1,
        AF_INET = 2,
        AF_INET6 = 10,
        AF_NETLINK = 16,
        AF_PACKET = 17,
        AF_VSOCK = 40,
        AF_ALG = 38,
        AF_BLUETOOTH = 31,
        AF_XDP = 44,
    }
    pub SOCK_TYPES (i32) {
        SOCK_STREAM = 1,
        SOCK_DGRAM = 2,
        SOCK_RAW = 3,
        SOCK_RDM = 4,
        SOCK_SEQPACKET = 5,
        @raw 10 => "SOCK_PACKET",
    }
    SOCK_FLAGS ["sock_type": flags] (i32) {
        SOCK_CLOEXEC = 524_288,
        SOCK_NONBLOCK = 2048,
    }
    IPPROTO ["ipproto": values] (raw) {
        @raw 0 => "IPPROTO_IP",
        @raw 1 => "IPPROTO_ICMP",
        @raw 6 => "IPPROTO_TCP",
        @raw 17 => "IPPROTO_UDP",
        @raw 41 => "IPPROTO_IPV6",
        @raw 58 => "IPPROTO_ICMPV6",
        @raw 132 => "IPPROTO_SCTP",
        @raw 136 => "IPPROTO_UDPLITE",
        @raw 255 => "IPPROTO_RAW",
        @raw 262 => "IPPROTO_MPTCP",
    }
    MSG ["msg": flags] (i32) {
        MSG_OOB = 1,
        MSG_PEEK = 2,
        MSG_DONTROUTE = 4,
        MSG_CTRUNC = 8,
        MSG_TRUNC = 32,
        MSG_DONTWAIT = 64,
        MSG_EOR = 128,
        MSG_WAITALL = 256,
        MSG_CONFIRM = 2048,
        MSG_ERRQUEUE = 8192,
        MSG_NOSIGNAL = 16384,
        MSG_MORE = 32768,
        MSG_WAITFORONE = 65536,
        MSG_FASTOPEN = 536_870_912,
        MSG_CMSG_CLOEXEC = 1_073_741_824,
    }
    SHUTDOWN ["shutdown": values] (i32) {
        SHUT_RD = 0,
        SHUT_WR = 1,
        SHUT_RDWR = 2,
    }
    SOL ["sol": values] (i32) {
        SOL_SOCKET = 1,
        IPPROTO_IP = 0 => "SOL_IP",
        IPPROTO_TCP = 6 => "SOL_TCP",
        IPPROTO_UDP = 17 => "SOL_UDP",
        IPPROTO_IPV6 = 41 => "SOL_IPV6",
        SOL_NETLINK = 270,
    }
    CLONE ["clone": wide_flags] (i32) {
        CLONE_VM = 256,
        CLONE_FS = 512,
        CLONE_FILES = 1024,
        CLONE_SIGHAND = 2048,
        CLONE_PIDFD = 4096,
        CLONE_PTRACE = 8192,
        CLONE_VFORK = 16384,
        CLONE_PARENT = 32768,
        CLONE_THREAD = 65536,
        CLONE_NEWNS = 131_072,
        CLONE_SYSVSEM = 262_144,
        CLONE_SETTLS = 524_288,
        CLONE_PARENT_SETTID = 1_048_576,
        CLONE_CHILD_CLEARTID = 2_097_152,
        CLONE_DETACHED = 4_194_304,
        CLONE_UNTRACED = 8_388_608,
        CLONE_CHILD_SETTID = 16_777_216,
        CLONE_NEWCGROUP = 33_554_432,
        CLONE_NEWUTS = 67_108_864,
        CLONE_NEWIPC = 134_217_728,
        CLONE_NEWUSER = 268_435_456,
        CLONE_NEWPID = 536_870_912,
        CLONE_NEWNET = 1_073_741_824,
        CLONE_IO = -2_147_483_648,
    }
    WAIT ["wait": flags] (i32) {
        WNOHANG = 1,
        WUNTRACED = 2 => "WSTOPPED",
        WEXITED = 4,
        WCONTINUED = 8,
        WNOWAIT = 16_777_216,
        @raw 0x2000_0000 => "__WNOTHREAD",
        @raw 0x4000_0000 => "__WALL",
        @raw 0x8000_0000 => "__WCLONE",
    }
    FCNTL ["fcntl": values] (i32) {
        F_DUPFD = 0,
        F_GETFD = 1,
        F_SETFD = 2,
        F_GETFL = 3,
        F_SETFL = 4,
        F_GETLK = 5,
        F_SETLK = 6,
        F_SETLKW = 7,
        F_SETOWN = 8,
        F_GETOWN = 9,
        @raw 10 => "F_SETSIG",
        @raw 11 => "F_GETSIG",
        F_OFD_GETLK = 36,
        F_OFD_SETLK = 37,
        F_OFD_SETLKW = 38,
        F_SETLEASE = 1024,
        F_GETLEASE = 1025,
        F_NOTIFY = 1026,
        F_DUPFD_CLOEXEC = 1030,
        F_SETPIPE_SZ = 1031,
        F_GETPIPE_SZ = 1032,
        F_ADD_SEALS = 1033,
        F_GET_SEALS = 1034,
    }
    FLOCK ["flock": flags] (i32) {
        LOCK_SH = 1,
        LOCK_EX = 2,
        LOCK_NB = 4,
        LOCK_UN = 8,
    }
    RLIMIT ["rlimit": values] (u32) {
        RLIMIT_CPU = 0,
        RLIMIT_FSIZE = 1,
        RLIMIT_DATA = 2,
        RLIMIT_STACK = 3,
        RLIMIT_CORE = 4,
        RLIMIT_RSS = 5,
        RLIMIT_NPROC = 6,
        RLIMIT_NOFILE = 7,
        RLIMIT_MEMLOCK = 8,
        RLIMIT_AS = 9,
        RLIMIT_LOCKS = 10,
        RLIMIT_SIGPENDING = 11,
        RLIMIT_MSGQUEUE = 12,
        RLIMIT_NICE = 13,
        RLIMIT_RTPRIO = 14,
        RLIMIT_RTTIME = 15,
    }
    RUSAGE ["rusage": values] (i32) {
        RUSAGE_SELF = 0,
        RUSAGE_CHILDREN = -1,
        RUSAGE_THREAD = 1,
    }
    PTRACE ["ptrace": values] (u32) {
        PTRACE_TRACEME = 0,
        PTRACE_PEEKTEXT = 1,
        PTRACE_PEEKDATA = 2,
        PTRACE_PEEKUSER = 3,
        PTRACE_POKETEXT = 4,
        PTRACE_POKEDATA = 5,
        PTRACE_POKEUSER = 6,
        PTRACE_CONT = 7,
        PTRACE_KILL = 8,
        PTRACE_SINGLESTEP = 9,
        PTRACE_GETREGS = 12,
        PTRACE_SETREGS = 13,
        PTRACE_ATTACH = 16,
        PTRACE_DETACH = 17,
        PTRACE_SYSCALL = 24,
        PTRACE_SETOPTIONS = 16896,
        PTRACE_GETEVENTMSG = 16897,
        PTRACE_GETSIGINFO = 16898,
        PTRACE_SETSIGINFO = 16899,
        PTRACE_GETREGSET = 16900,
        PTRACE_SETREGSET = 16901,
        PTRACE_SEIZE = 16902,
        PTRACE_INTERRUPT = 16903,
        PTRACE_LISTEN = 16904,
        @raw 0x420e => "PTRACE_GET_SYSCALL_INFO",
    }
    PRIO ["prio": values] (raw) {
        @raw 0 => "PRIO_PROCESS",
        @raw 1 => "PRIO_PGRP",
        @raw 2 => "PRIO_USER",
    }
    SCHED_POLICY ["sched_policy": values] (i32) {
        SCHED_OTHER = 0,
        SCHED_FIFO = 1,
        SCHED_RR = 2,
        SCHED_BATCH = 3,
        SCHED_IDLE = 5,
        @raw 6 => "SCHED_DEADLINE",
    }
    MLOCKALL ["mlockall": flags] (i32) {
        MCL_CURRENT = 1,
        MCL_FUTURE = 2,
        MCL_ONFAULT = 4,
    }
    PRCTL ["prctl": values] (i32) {
        PR_SET_PDEATHSIG = 1,
        PR_GET_PDEATHSIG = 2,
        PR_GET_DUMPABLE = 3,
        PR_SET_DUMPABLE = 4,
        PR_SET_NAME = 15,
        PR_GET_NAME = 16,
        PR_SET_SECCOMP = 22,
        PR_GET_SECCOMP = 21,
        PR_CAPBSET_READ = 23,
        PR_SET_TIMERSLACK = 29,
        PR_SET_CHILD_SUBREAPER = 36,
        PR_GET_CHILD_SUBREAPER = 37,
        PR_SET_NO_NEW_PRIVS = 38,
        PR_GET_NO_NEW_PRIVS = 39,
        PR_SET_THP_DISABLE = 41,
        PR_CAP_AMBIENT = 47,
        PR_SET_VMA = 1_398_164_801,
        PR_SET_PTRACER = 1_499_557_217,
        PR_SET_MM = 35,
    }
    ARCH_PRCTL ["arch_prctl": values] (raw) {
        @raw 0x1001 => "ARCH_SET_GS",
        @raw 0x1002 => "ARCH_SET_FS",
        @raw 0x1003 => "ARCH_GET_FS",
        @raw 0x1004 => "ARCH_GET_GS",
        @raw 0x1011 => "ARCH_GET_CPUID",
        @raw 0x1012 => "ARCH_SET_CPUID",
        @raw 0x1021 => "ARCH_GET_XCOMP_SUPP",
        @raw 0x1022 => "ARCH_GET_XCOMP_PERM",
        @raw 0x1023 => "ARCH_REQ_XCOMP_PERM",
        @raw 0x5001 => "ARCH_SHSTK_ENABLE",
        @raw 0x5002 => "ARCH_SHSTK_DISABLE",
        @raw 0x5003 => "ARCH_SHSTK_LOCK",
        @raw 0x5005 => "ARCH_SHSTK_STATUS",
    }
    MOUNT ["mount": wide_flags] (u64) {
        MS_RDONLY = 1,
        MS_NOSUID = 2,
        MS_NODEV = 4,
        MS_NOEXEC = 8,
        MS_SYNCHRONOUS = 16,
        MS_REMOUNT = 32,
        MS_MANDLOCK = 64,
        MS_DIRSYNC = 128,
        MS_NOATIME = 1024,
        MS_NODIRATIME = 2048,
        MS_BIND = 4096,
        MS_MOVE = 8192,
        MS_REC = 16384,
        MS_SILENT = 32768,
        MS_UNBINDABLE = 131_072,
        MS_PRIVATE = 262_144,
        MS_SLAVE = 524_288,
        MS_SHARED = 1_048_576,
        MS_RELATIME = 2_097_152,
        MS_STRICTATIME = 16_777_216,
        MS_LAZYTIME = 33_554_432,
    }
    UMOUNT ["umount": flags] (i32) {
        MNT_FORCE = 1,
        MNT_DETACH = 2,
        MNT_EXPIRE = 4,
        UMOUNT_NOFOLLOW = 8,
    }
    XATTR ["xattr": flags] (raw) {
        @raw 1 => "XATTR_CREATE",
        @raw 2 => "XATTR_REPLACE",
    }
    pub FUTEX_OPS ["futex": values] (raw) {
        @raw 0 => "FUTEX_WAIT",
        @raw 1 => "FUTEX_WAKE",
        @raw 2 => "FUTEX_FD",
        @raw 3 => "FUTEX_REQUEUE",
        @raw 4 => "FUTEX_CMP_REQUEUE",
        @raw 5 => "FUTEX_WAKE_OP",
        @raw 6 => "FUTEX_LOCK_PI",
        @raw 7 => "FUTEX_UNLOCK_PI",
        @raw 8 => "FUTEX_TRYLOCK_PI",
        @raw 9 => "FUTEX_WAIT_BITSET",
        @raw 10 => "FUTEX_WAKE_BITSET",
        @raw 11 => "FUTEX_WAIT_REQUEUE_PI",
        @raw 12 => "FUTEX_CMP_REQUEUE_PI",
        @raw 13 => "FUTEX_LOCK_PI2",
    }
    FADVISE ["fadvise": values] (i32) {
        POSIX_FADV_NORMAL = 0,
        POSIX_FADV_RANDOM = 1,
        POSIX_FADV_SEQUENTIAL = 2,
        POSIX_FADV_WILLNEED = 3,
        POSIX_FADV_DONTNEED = 4,
        POSIX_FADV_NOREUSE = 5,
    }
    CLOCK ["clock": values] (i32) {
        CLOCK_REALTIME = 0,
        CLOCK_MONOTONIC = 1,
        CLOCK_PROCESS_CPUTIME_ID = 2,
        CLOCK_THREAD_CPUTIME_ID = 3,
        CLOCK_MONOTONIC_RAW = 4,
        CLOCK_REALTIME_COARSE = 5,
        CLOCK_MONOTONIC_COARSE = 6,
        CLOCK_BOOTTIME = 7,
        CLOCK_REALTIME_ALARM = 8,
        CLOCK_BOOTTIME_ALARM = 9,
        CLOCK_TAI = 11,
    }
    TIMER ["timer": flags] (i32) {
        TIMER_ABSTIME = 1,
    }
    EPOLL_CTL ["epoll_ctl": values] (i32) {
        EPOLL_CTL_ADD = 1,
        EPOLL_CTL_DEL = 2,
        EPOLL_CTL_MOD = 3,
    }
    pub EPOLL_EVENTS (i32) {
        EPOLLIN = 1,
        EPOLLPRI = 2,
        EPOLLOUT = 4,
        EPOLLERR = 8,
        EPOLLHUP = 16,
        EPOLLRDNORM = 64,
        EPOLLRDBAND = 128,
        EPOLLWRNORM = 256,
        EPOLLWRBAND = 512,
        EPOLLMSG = 1024,
        EPOLLRDHUP = 8192,
        EPOLLEXCLUSIVE = 268_435_456,
        EPOLLWAKEUP = 536_870_912,
        EPOLLONESHOT = 1_073_741_824,
        EPOLLET = -2_147_483_648,
    }
    pub POLL_EVENTS (i16) {
        POLLIN = 1,
        POLLPRI = 2,
        POLLOUT = 4,
        POLLERR = 8,
        POLLHUP = 16,
        POLLNVAL = 32,
        POLLRDNORM = 64,
        POLLRDBAND = 128,
        POLLWRNORM = 256,
        POLLWRBAND = 512,
        @raw 0x2000 => "POLLRDHUP",
    }
    IDTYPE ["idtype": values] (raw) {
        @raw 0 => "P_ALL",
        @raw 1 => "P_PID",
        @raw 2 => "P_PGID",
        @raw 3 => "P_PIDFD",
    }
    AT ["at": flags] (i32) {
        AT_SYMLINK_NOFOLLOW = 256,
        AT_REMOVEDIR = 512,
        AT_SYMLINK_FOLLOW = 1024,
        AT_NO_AUTOMOUNT = 2048,
        AT_EMPTY_PATH = 4096,
        @raw 0x2000 => "AT_STATX_FORCE_SYNC",
        @raw 0x4000 => "AT_STATX_DONT_SYNC",
        AT_RECURSIVE = 32768,
    }
    SPLICE ["splice": flags] (raw) {
        @raw 1 => "SPLICE_F_MOVE",
        @raw 2 => "SPLICE_F_NONBLOCK",
        @raw 4 => "SPLICE_F_MORE",
        @raw 8 => "SPLICE_F_GIFT",
    }
    MPOL ["mpol": flags] (raw) {
        @raw 2 => "MPOL_MF_MOVE",
        @raw 4 => "MPOL_MF_MOVE_ALL",
    }
    FALLOCATE ["fallocate": flags] (i32) {
        FALLOC_FL_KEEP_SIZE = 1,
        FALLOC_FL_PUNCH_HOLE = 2,
        FALLOC_FL_COLLAPSE_RANGE = 8,
        FALLOC_FL_ZERO_RANGE = 16,
        FALLOC_FL_INSERT_RANGE = 32,
        FALLOC_FL_UNSHARE_RANGE = 64,
    }
    RENAME ["rename": flags] (raw) {
        @raw 1 => "RENAME_NOREPLACE",
        @raw 2 => "RENAME_EXCHANGE",
        @raw 4 => "RENAME_WHITEOUT",
    }
    GETRANDOM ["getrandom": flags] (raw) {
        @raw 1 => "GRND_NONBLOCK",
        @raw 2 => "GRND_RANDOM",
        @raw 4 => "GRND_INSECURE",
    }
    RSEQ ["rseq": flags] (raw) {
        @raw 1 => "RSEQ_FLAG_UNREGISTER",
    }
    MEMFD ["memfd": flags] (raw) {
        @raw 1 => "MFD_CLOEXEC",
        @raw 2 => "MFD_ALLOW_SEALING",
        @raw 4 => "MFD_HUGETLB",
        @raw 8 => "MFD_NOEXEC_SEAL",
        @raw 16 => "MFD_EXEC",
    }
    BPF ["bpf": values] (raw) {
        @raw 0 => "BPF_MAP_CREATE",
        @raw 1 => "BPF_MAP_LOOKUP_ELEM",
        @raw 2 => "BPF_MAP_UPDATE_ELEM",
        @raw 3 => "BPF_MAP_DELETE_ELEM",
        @raw 4 => "BPF_MAP_GET_NEXT_KEY",
        @raw 5 => "BPF_PROG_LOAD",
        @raw 6 => "BPF_OBJ_PIN",
        @raw 7 => "BPF_OBJ_GET",
        @raw 8 => "BPF_PROG_ATTACH",
        @raw 9 => "BPF_PROG_DETACH",
        @raw 10 => "BPF_PROG_TEST_RUN",
        @raw 11 => "BPF_PROG_GET_NEXT_ID",
        @raw 12 => "BPF_MAP_GET_NEXT_ID",
        @raw 13 => "BPF_PROG_GET_FD_BY_ID",
        @raw 14 => "BPF_MAP_GET_FD_BY_ID",
        @raw 15 => "BPF_OBJ_GET_INFO_BY_FD",
        @raw 16 => "BPF_PROG_QUERY",
        @raw 17 => "BPF_RAW_TRACEPOINT_OPEN",
        @raw 18 => "BPF_BTF_LOAD",
        @raw 19 => "BPF_BTF_GET_FD_BY_ID",
        @raw 20 => "BPF_TASK_FD_QUERY",
        @raw 21 => "BPF_MAP_LOOKUP_AND_DELETE_ELEM",
        @raw 22 => "BPF_MAP_FREEZE",
        @raw 23 => "BPF_BTF_GET_NEXT_ID",
        @raw 24 => "BPF_MAP_LOOKUP_BATCH",
        @raw 25 => "BPF_MAP_LOOKUP_AND_DELETE_BATCH",
        @raw 26 => "BPF_MAP_UPDATE_BATCH",
        @raw 27 => "BPF_MAP_DELETE_BATCH",
        @raw 28 => "BPF_LINK_CREATE",
        @raw 29 => "BPF_LINK_UPDATE",
        @raw 30 => "BPF_LINK_GET_FD_BY_ID",
        @raw 31 => "BPF_LINK_GET_NEXT_ID",
        @raw 32 => "BPF_ENABLE_STATS",
        @raw 33 => "BPF_ITER_CREATE",
        @raw 34 => "BPF_LINK_DETACH",
        @raw 35 => "BPF_PROG_BIND_MAP",
        @raw 36 => "BPF_TOKEN_CREATE",
    }
    CLOSE_RANGE ["close_range": flags] (raw) {
        @raw 2 => "CLOSE_RANGE_UNSHARE",
        @raw 4 => "CLOSE_RANGE_CLOEXEC",
    }
}

#[must_use]
pub fn set_for(abi: crate::Abi, name: &str) -> Option<Set> {
    if abi.is_darwin() {
        match name {
            "open" => return Some(flags(super::darwin::OPEN_FLAGS)),
            "mmap_flags" => return Some(flags(super::darwin::MMAP_FLAGS)),
            "fcntl" => return Some(values(super::darwin::FCNTL_CMDS)),
            "af" => return Some(values(super::darwin::AF_FAMILIES)),
            "sol" => return Some(values(super::darwin::SOL_LEVELS)),
            _ => {}
        }
    }
    set(name)
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_set_a_spec_names_is_known() {
        for name in crate::specs::sets() {
            assert!(
                super::set(name).is_some(),
                "the specs name the unknown set {name:?}"
            );
        }
    }
}
