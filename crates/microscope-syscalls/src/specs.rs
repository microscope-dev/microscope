//! Declarative syscall argument/return specifications and `strace`-compatible class tags.
//!
//! Drives user-memory capture, filter matching, file descriptor tracking, and
//! formatted output from a single table.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use super::model::{Abi, SyscallId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arg {
    Int,

    Long,

    Uint,

    Size,
    Hex,
    Octal,
    Ptr,
    Fd,
    DirFd,
    Pid,
    Uid,
    Gid,
    Signal,
    Mode,
    Flags(&'static str),
    Enum(&'static str),
    Path,
    Str,
    StrArray,

    Mem {
        direction: Direction,
        kind: MemKind,
        count: Count,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    In,

    Out,

    InOut,
}

impl Direction {
    #[must_use]
    pub const fn reads(self) -> bool {
        matches!(self, Self::In | Self::InOut)
    }

    #[must_use]
    pub const fn writes(self) -> bool {
        matches!(self, Self::Out | Self::InOut)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemKind {
    Bytes,

    Struct(Struct),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Count {
    One,
    Arg(u8),
    Return,

    PointedBy(u8),
}

macro_rules! define_structs {
    ($( $variant:ident => ($name:literal, $size:expr), )*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum Struct {
            $( $variant, )*
        }

        impl Struct {
            #[must_use]
            pub const fn size(self) -> u32 {
                match self {
                    $( Self::$variant => $size, )*
                }
            }

            fn named(name: &str) -> Option<Self> {
                Some(match name {
                    $( $name => Self::$variant, )*
                    _ => return None,
                })
            }
        }
    };
}

define_structs! {
    Stat => ("stat", 144),
    Statx => ("statx", 256),
    Statfs => ("statfs", 120),
    Timespec => ("timespec", 16),
    Timespec2 => ("timespec2", 32),
    Timeval => ("timeval", 16),
    Timeval2 => ("timeval2", 32),
    Itimerval => ("itimerval", 16),
    Itimerspec => ("itimerspec", 32),
    Timezone => ("timezone", 8),
    Rlimit => ("rlimit", 16),
    Rusage => ("rusage", 144),
    Utsname => ("utsname", 390),
    Sysinfo => ("sysinfo", 112),
    Sigaction => ("sigaction", 32),
    Sigset => ("sigset", 8),
    Pollfd => ("pollfd", 8),
    EpollEvent => ("epoll_event", 12),
    Iovec => ("iovec", 16),
    Msghdr => ("msghdr", 56),
    Mmsghdr => ("mmsghdr", 64),
    Sockaddr => ("sockaddr", 128),
    Int => ("int", 8),
    U64 => ("u64", 8),
    Fds2 => ("fds2", 8),
    Siginfo => ("siginfo", 128),
    CloneArgs => ("clone_args", 88),
    OpenHow => ("open_how", 24),
    Sigaltstack => ("sigaltstack", 24),
    SchedParam => ("sched_param", 8),
    Utimbuf => ("utimbuf", 16),
    FdSet => ("fd_set", 128),
    Dirents => ("dirents", 0),
    Tms => ("tms", 32),
    Rseq => ("rseq", 32),
    WaitStatus => ("wstatus", 8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ret {
    Int,
    Uint,
    Hex,
    Octal,
    Fd,
    Pid,

    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Class {
    File,
    Desc,
    Net,
    Process,
    Signal,
    Ipc,
    Memory,
    Creds,
    Clock,
    Stat,
    Lstat,
    Fstat,
    Statfs,
    Fstatfs,
    Pure,
}

impl Class {
    pub const ALL: [Self; 15] = [
        Self::File,
        Self::Desc,
        Self::Net,
        Self::Process,
        Self::Signal,
        Self::Ipc,
        Self::Memory,
        Self::Creds,
        Self::Clock,
        Self::Stat,
        Self::Lstat,
        Self::Fstat,
        Self::Statfs,
        Self::Fstatfs,
        Self::Pure,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Desc => "desc",
            Self::Net => "net",
            Self::Process => "process",
            Self::Signal => "signal",
            Self::Ipc => "ipc",
            Self::Memory => "memory",
            Self::Creds => "creds",
            Self::Clock => "clock",
            Self::Stat => "stat",
            Self::Lstat => "lstat",
            Self::Fstat => "fstat",
            Self::Statfs => "statfs",
            Self::Fstatfs => "fstatfs",
            Self::Pure => "pure",
        }
    }

    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        match name {
            "network" => Some(Self::Net),
            _ => Self::ALL.into_iter().find(|class| class.name() == name),
        }
    }

    const fn bit(self) -> u16 {
        1 << self as u16
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Classes(u16);

impl Classes {
    #[must_use]
    pub const fn contains(self, class: Class) -> bool {
        self.0 & class.bit() != 0
    }

    pub const fn insert(&mut self, class: Class) {
        self.0 |= class.bit();
    }

    pub fn iter(self) -> impl Iterator<Item = Class> {
        Class::ALL
            .into_iter()
            .filter(move |&class| self.contains(class))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    pub args: Vec<Arg>,
    pub ret: Ret,
    pub classes: Classes,
}

impl Spec {
    pub fn memory(&self) -> impl Iterator<Item = (u8, Direction, MemKind, Count)> + '_ {
        self.args
            .iter()
            .enumerate()
            .filter_map(|(index, arg)| match *arg {
                #[expect(clippy::cast_possible_truncation, reason = "six arguments at most")]
                Arg::Mem {
                    direction,
                    kind,
                    count,
                } => Some((index as u8, direction, kind, count)),
                _ => None,
            })
    }
}

const SIGNATURES: &str = "
read | fd=fd buf=>buf:ret count=z -> i
write | fd=fd buf=<buf:a2 count=z -> i
open | filename=path flags=F:open mode=mode -> fd
close | fd=fd -> i
stat | filename=path statbuf=>stat -> i | stat
fstat | fd=fd statbuf=>stat -> i | fstat
lstat | filename=path statbuf=>stat -> i | lstat
poll | ufds=<>pollfd:a1 nfds=u timeout=i -> i | desc
lseek | fd=fd offset=l whence=E:whence -> i
mmap | addr=p length=u prot=F:mmap_prot flags=F:mmap_flags fd=fd offset=x -> x | memory
mprotect | start=p len=z prot=F:mmap_prot -> i | memory
munmap | addr=p len=z -> i | memory
brk | brk=p -> x | memory
rt_sigaction | signum=sig act=<sigaction oldact=>sigaction sigsetsize=z -> i | signal
rt_sigprocmask | how=E:sigprocmask set=<sigset oset=>sigset sigsetsize=u -> i | signal
rt_sigreturn |  -> none | signal
ioctl | fd=fd cmd=E:ioctl arg=x -> i
pread64 | fd=fd buf=>buf:ret count=z pos=l -> i
pwrite64 | fd=fd buf=<buf:a2 count=z pos=l -> i
readv | fd=fd vec=>iovec:a2 vlen=z -> i
writev | fd=fd vec=<iovec:a2 vlen=z -> i
access | filename=path mode=F:access -> i
pipe | fildes=>fds2 -> i
select | n=i inp=<>fd_set outp=<>fd_set exp=<>fd_set tvp=<>timeval -> i | desc
sched_yield |  -> i
mremap | addr=p old_len=z new_len=z flags=F:mremap new_addr=p -> x | memory
msync | start=p len=z flags=F:msync -> i | memory
mincore | start=p len=z vec=p -> i | memory
madvise | start=p len=z behavior=E:madvise -> i | memory
shmget | key=i size=z flag=x -> i | ipc
shmat | shmid=i shmaddr=p shmflg=x -> x | ipc memory
shmctl | shmid=i cmd=i buf=p -> i | ipc
dup | fildes=fd -> fd
dup2 | oldfd=fd newfd=fd -> fd
pause |  -> i | signal
nanosleep | rqtp=<timespec rmtp=>timespec -> i
getitimer | which=i value=>itimerval -> i
alarm | seconds=u -> u
setitimer | which=i value=<itimerval ovalue=>itimerval -> i
getpid |  -> pid | pure
sendfile | out_fd=fd in_fd=fd offset=<>u64 count=z -> i | net desc
socket | domain=E:af type=F:sock_type protocol=E:ipproto -> fd | net
connect | sockfd=fd addr=<sockaddr:a2 addrlen=u -> i | net
accept | sockfd=fd addr=>sockaddr:*a2 addrlen=<>int -> fd | net
sendto | sockfd=fd buf=<buf:a2 len=z flags=F:msg dest_addr=<sockaddr:a5 addrlen=u -> i | net
recvfrom | sockfd=fd buf=>buf:ret len=u flags=F:msg src_addr=>sockaddr:*a5 addrlen=<>int -> i | net
sendmsg | fd=fd msg=<msghdr flags=F:msg -> i | net
recvmsg | fd=fd msg=<>msghdr flags=F:msg -> i | net
shutdown | sockfd=fd how=E:shutdown -> i | net
bind | sockfd=fd addr=<sockaddr:a2 addrlen=u -> i | net
listen | sockfd=fd backlog=i -> i | net
getsockname | sockfd=fd addr=>sockaddr:*a2 addrlen=<>int -> i | net
getpeername | sockfd=fd addr=>sockaddr:*a2 addrlen=<>int -> i | net
socketpair | domain=E:af type=F:sock_type protocol=E:ipproto sv=>fds2 -> i | net
setsockopt | fd=fd level=E:sol optname=i optval=<buf:a4 optlen=u -> i | net
getsockopt | fd=fd level=E:sol optname=i optval=>buf:*a4 optlen=<>int -> i | net
clone | flags=F:clone stack=p parent_tid=p child_tid=p tls=x -> pid | process
fork |  -> pid | process
vfork |  -> pid | process
execve | filename=path argv=strv envp=strv -> i | process
exit | error_code=i -> none | process
wait4 | pid=pid stat_addr=>wstatus options=F:wait ru=>rusage -> pid | process
kill | pid=pid sig=sig -> i | signal process
uname | name=>utsname -> i
semget | key=i nsems=i semflg=x -> i | ipc
semop | semid=i sops=p nsops=u -> i | ipc
semctl | semid=i semnum=i cmd=i arg=x -> i | ipc
shmdt | shmaddr=p -> i | ipc memory
msgget | key=i msgflg=x -> i | ipc
msgsnd | msqid=i msgp=p msgsz=z msgflg=x -> i | ipc
msgrcv | msqid=i msgp=p msgsz=z msgtyp=l msgflg=x -> i | ipc
msgctl | msqid=i cmd=i buf=p -> i | ipc
fcntl | fd=fd cmd=E:fcntl arg=x -> i
flock | fd=fd cmd=F:flock -> i
fsync | fd=fd -> i
fdatasync | fd=fd -> i
truncate | path=path length=l -> i
ftruncate | fd=fd length=l -> i
getdents | fd=fd dirent=>dirents:ret count=u -> i
getcwd | buf=>buf:ret size=z -> i | file
chdir | filename=path -> i
fchdir | fd=fd -> i
rename | oldname=path newname=path -> i
mkdir | pathname=path mode=mode -> i
rmdir | pathname=path -> i
creat | pathname=path mode=mode -> fd
link | oldname=path newname=path -> i
unlink | pathname=path -> i
symlink | old=path new=path -> i
readlink | path=path buf=>buf:ret bufsiz=u -> i
chmod | filename=path mode=mode -> i
fchmod | fd=fd mode=mode -> i
chown | filename=path user=uid group=gid -> i
fchown | fd=fd user=uid group=gid -> i
lchown | filename=path user=uid group=gid -> i
umask | mask=o -> o
gettimeofday | tv=>timeval tz=>timezone -> i | clock
getrlimit | resource=E:rlimit rlim=>rlimit -> i
getrusage | who=E:rusage ru=>rusage -> i
sysinfo | info=>sysinfo -> i
times | tbuf=>tms -> i
ptrace | request=E:ptrace pid=pid addr=x data=x -> i
getuid |  -> u | creds pure
syslog | type=i buf=>buf:ret len=i -> i
getgid |  -> u | creds pure
setuid | uid=uid -> i | creds
setgid | gid=gid -> i | creds
geteuid |  -> u | creds pure
getegid |  -> u | creds pure
setpgid | pid=pid pgid=pid -> i
getppid |  -> pid | pure
getpgrp |  -> pid | pure
setsid |  -> pid
setreuid | ruid=uid euid=uid -> i | creds
setregid | rgid=gid egid=gid -> i | creds
getgroups | gidsetsize=i grouplist=p -> i | creds
setgroups | gidsetsize=i grouplist=p -> i | creds
setresuid | ruid=uid euid=uid suid=uid -> i | creds
getresuid | ruid=>int euid=>int suid=>int -> i | creds
setresgid | rgid=gid egid=gid sgid=gid -> i | creds
getresgid | rgid=>int egid=>int sgid=>int -> i | creds
getpgid | pid=pid -> pid
setfsuid | uid=uid -> i | creds
setfsgid | gid=gid -> i | creds
getsid | pid=pid -> pid
capget | header=p dataptr=p -> i | creds
capset | header=p data=p -> i | creds
rt_sigpending | set=>sigset sigsetsize=z -> i | signal
rt_sigtimedwait | uthese=<sigset uinfo=>siginfo uts=<timespec sigsetsize=u -> i | signal
rt_sigqueueinfo | pid=pid sig=sig uinfo=<siginfo -> i | signal process
rt_sigsuspend | unewset=<sigset sigsetsize=z -> i | signal
sigaltstack | uss=<sigaltstack uoss=>sigaltstack -> i | signal
utime | filename=path times=<utimbuf -> i
mknod | filename=path mode=mode dev=x -> i
uselib | library=path -> i
personality | personality=x -> x
ustat | dev=x ubuf=p -> i
statfs | path=path buf=>statfs -> i | statfs
fstatfs | fd=fd buf=>statfs -> i | fstatfs
sysfs | option=i arg1=x arg2=x -> i
getpriority | which=E:prio who=i -> i
setpriority | which=E:prio who=i niceval=i -> i
sched_setparam | pid=pid param=<sched_param -> i
sched_getparam | pid=pid param=>sched_param -> i
sched_setscheduler | pid=pid policy=E:sched_policy param=<sched_param -> i
sched_getscheduler | pid=pid -> i
sched_get_priority_max | policy=E:sched_policy -> i
sched_get_priority_min | policy=E:sched_policy -> i
sched_rr_get_interval | pid=pid interval=>timespec -> i
mlock | start=p len=z -> i | memory
munlock | start=p len=z -> i | memory
mlockall | flags=F:mlockall -> i | memory
munlockall |  -> i | memory
vhangup |  -> i
modify_ldt | func=i ptr=p bytecount=u -> i
pivot_root | new_root=path put_old=path -> i
_sysctl | p -> i
prctl | option=E:prctl arg2=x arg3=x arg4=x arg5=x -> i | creds
arch_prctl | code=E:arch_prctl addr=x -> i
adjtimex | txc_p=p -> i | clock
setrlimit | resource=E:rlimit rlim=<rlimit -> i
chroot | filename=path -> i
sync |  -> i
acct | name=path -> i
settimeofday | tv=<timeval tz=<timezone -> i | clock
mount | dev_name=str dir_name=path type=str flags=F:mount data=p -> i
umount2 | name=path flags=F:umount -> i
swapon | specialfile=path swap_flags=x -> i
swapoff | specialfile=path -> i
reboot | magic1=x magic2=x cmd=x arg=p -> i
sethostname | name=<buf:a1 len=u -> i
setdomainname | name=<buf:a1 len=u -> i
iopl | level=i -> i
ioperm | from=x num=x on=i -> i
create_module | str u -> i
init_module | umod=p len=z uargs=str -> i
delete_module | name_user=str flags=x -> i
get_kernel_syms | p -> i
query_module | str i p u p -> i
quotactl | cmd=x special=path id=i addr=p -> i
nfsservctl | i p p -> i
getpmsg | x x x x x -> i | net
putpmsg | x x x x x -> i | net
afs_syscall | x x x x x -> i
tuxcall | x x x -> i
security | x x x -> i
gettid |  -> pid | pure
readahead | fd=fd offset=l count=z -> i
setxattr | path=path name=str value=<buf:a3 size=z flags=F:xattr -> i
lsetxattr | path=path name=str value=<buf:a3 size=z flags=F:xattr -> i
fsetxattr | fd=fd name=str value=<buf:a3 size=z flags=F:xattr -> i
getxattr | path=path name=str value=>buf:ret size=z -> i
lgetxattr | path=path name=str value=>buf:ret size=z -> i
fgetxattr | fd=fd name=str value=>buf:ret size=z -> i
listxattr | path=path list=>buf:ret size=z -> i
llistxattr | path=path list=>buf:ret size=z -> i
flistxattr | fd=fd list=>buf:ret size=z -> i
removexattr | path=path name=str -> i
lremovexattr | path=path name=str -> i
fremovexattr | fd=fd name=str -> i
tkill | pid=pid sig=sig -> i | signal process
time | tloc=>u64 -> i | clock
futex | uaddr=p op=E:futex val=u utime=<timespec uaddr2=p val3=u -> i
sched_setaffinity | pid=pid len=u user_mask_ptr=p -> i
sched_getaffinity | pid=pid len=u user_mask_ptr=p -> i
set_thread_area | u_info=p -> i
io_setup | nr_reqs=u ctx=p -> i | memory
io_destroy | ctx=x -> i | memory
io_getevents | ctx_id=x min_nr=l nr=l events=p timeout=<timespec -> i
io_submit | ctx_id=x nr=l iocbpp=p -> i
io_cancel | ctx_id=x iocb=p result=p -> i
get_thread_area | u_info=p -> i
lookup_dcookie | x >buf:ret u -> i
epoll_create | size=i -> fd
epoll_ctl_old | x x x x -> i
epoll_wait_old | x x x -> i
remap_file_pages | start=p size=u prot=F:mmap_prot pgoff=u flags=F:mmap_flags -> i | memory
getdents64 | fd=fd dirent=>dirents:ret count=u -> i
set_tid_address | tidptr=p -> pid
restart_syscall |  -> i
semtimedop | semid=i sops=p nsops=u timeout=<timespec -> i | ipc
fadvise64 | fd=fd offset=l len=l advice=E:fadvise -> i
timer_create | which_clock=E:clock timer_event_spec=p created_timer_id=p -> i
timer_settime | timer_id=i flags=F:timer new_setting=<itimerspec old_setting=>itimerspec -> i
timer_gettime | timer_id=i setting=>itimerspec -> i
timer_getoverrun | timer_id=i -> i
timer_delete | timer_id=i -> i
clock_settime | which_clock=E:clock tp=<timespec -> i | clock
clock_gettime | which_clock=E:clock tp=>timespec -> i | clock
clock_getres | which_clock=E:clock tp=>timespec -> i | clock
clock_nanosleep | which_clock=E:clock flags=F:timer rqtp=<timespec rmtp=>timespec -> i
exit_group | error_code=i -> none | process
epoll_wait | epfd=fd events=>epoll_event:ret maxevents=i timeout=i -> i
epoll_ctl | epfd=fd op=E:epoll_ctl fd=fd event=<epoll_event -> i
tgkill | tgid=pid pid=pid sig=sig -> i | signal process
utimes | filename=path utimes=<timeval2 -> i
vserver | x x x x x -> i
mbind | start=p len=z mode=x nmask=p maxnode=z flags=x -> i | memory
set_mempolicy | mode=x nmask=p maxnode=z -> i | memory
get_mempolicy | policy=>int nmask=p maxnode=z addr=p flags=x -> i | memory
mq_open | name=str oflag=F:open mode=mode attr=p -> fd
mq_unlink | name=str -> i
mq_timedsend | mqdes=fd msg_ptr=<buf:a2 msg_len=z msg_prio=u abs_timeout=<timespec -> i
mq_timedreceive | mqdes=fd msg_ptr=>buf:ret msg_len=z msg_prio=p abs_timeout=<timespec -> i
mq_notify | mqdes=fd notification=p -> i
mq_getsetattr | mqdes=fd mqstat=p omqstat=p -> i
kexec_load | entry=x nr_segments=z segments=p flags=x -> i
waitid | which=E:idtype pid=pid infop=>siginfo options=F:wait ru=>rusage -> i | process
add_key | _type=str _description=str _payload=<buf:a3 plen=z destringid=l -> i
request_key | _type=str _description=str _callout_info=str destringid=l -> i
keyctl | cmd=i arg2=x arg3=x arg4=x arg5=x -> i
ioprio_set | which=i who=i ioprio=x -> i
ioprio_get | which=i who=i -> i
inotify_init |  -> fd
inotify_add_watch | fd=fd path=path mask=x -> i
inotify_rm_watch | fd=fd wd=i -> i
migrate_pages | pid=pid maxnode=z from=p to=p -> i | memory
openat | dfd=dfd filename=path flags=F:open mode=mode -> fd
mkdirat | dfd=dfd pathname=path mode=mode -> i
mknodat | dfd=dfd filename=path mode=mode dev=x -> i
fchownat | dfd=dfd filename=path user=uid group=gid flag=F:at -> i
futimesat | dfd=dfd filename=path utimes=<timeval2 -> i
newfstatat | dfd=dfd filename=path statbuf=>stat flag=F:at -> i | fstat
unlinkat | dfd=dfd pathname=path flag=F:at -> i
renameat | olddfd=dfd oldname=path newdfd=dfd newname=path -> i
linkat | olddfd=dfd oldname=path newdfd=dfd newname=path flags=F:at -> i
symlinkat | oldname=path newdfd=dfd newname=path -> i
readlinkat | dfd=dfd path=path buf=>buf:ret bufsiz=u -> i
fchmodat | dfd=dfd filename=path mode=mode -> i
faccessat | dfd=dfd filename=path mode=F:access -> i
pselect6 | nfds=i readfds=<>fd_set writefds=<>fd_set exceptfds=<>fd_set timeout=<>timespec sigmask=p -> i | desc
ppoll | fds=<>pollfd:a1 nfds=u tmo_p=<timespec sigmask=<sigset sigsetsize=z -> i | desc
unshare | unshare_flags=F:clone -> i
set_robust_list | head=p len=z -> i
get_robust_list | pid=pid head_ptr=p len_ptr=p -> i
splice | fd_in=fd off_in=<>u64 fd_out=fd off_out=<>u64 len=z flags=F:splice -> i
tee | fdin=fd fdout=fd len=z flags=F:splice -> i
sync_file_range | fd=fd offset=l nbytes=l flags=x -> i
vmsplice | fd=fd iov=<iovec:a2 nr_segs=z flags=F:splice -> i
move_pages | pid=pid nr_pages=z pages=p nodes=p status=p flags=F:mpol -> i | memory
utimensat | dfd=dfd filename=path utimes=<timespec2 flags=F:at -> i
epoll_pwait | epfd=fd events=>epoll_event:ret maxevents=i timeout=i sigmask=<sigset sigsetsize=z -> i
signalfd | ufd=fd user_mask=<sigset sizemask=z -> fd | signal
timerfd_create | clockid=E:clock flags=F:open -> fd
eventfd | count=u -> fd
fallocate | fd=fd mode=F:fallocate offset=l len=l -> i
timerfd_settime | ufd=fd flags=F:timer utmr=<itimerspec otmr=>itimerspec -> i
timerfd_gettime | ufd=fd otmr=>itimerspec -> i
accept4 | sockfd=fd addr=>sockaddr:*a2 addrlen=<>int flags=F:sock_type -> fd | net
signalfd4 | ufd=fd user_mask=<sigset sizemask=z flags=F:open -> fd | signal
eventfd2 | count=u flags=F:efd -> fd
epoll_create1 | flags=F:open -> fd
dup3 | oldfd=fd newfd=fd flags=F:oflags -> fd
pipe2 | fildes=>fds2 flags=F:oflags -> i
inotify_init1 | flags=F:in_init -> fd
preadv | fd=fd vec=>iovec:a2 vlen=z pos_l=z pos_h=z -> i
pwritev | fd=fd vec=<iovec:a2 vlen=z pos_l=z pos_h=z -> i
rt_tgsigqueueinfo | tgid=pid pid=pid sig=sig uinfo=<siginfo -> i | signal process
perf_event_open | attr_uptr=p pid=pid cpu=i group_fd=fd flags=x -> fd
recvmmsg | fd=fd msg=p vlen=u flags=F:msg timeout=<timespec -> i | net
fanotify_init | flags=x event_f_flags=x -> fd
fanotify_mark | fanotify_fd=fd flags=x mask_1=x mask_2=x dfd=dfd pathname=path -> i
prlimit64 | pid=pid resource=E:rlimit new_rlim=<rlimit old_rlim=>rlimit -> i
name_to_handle_at | dfd=dfd name=path handle=p mnt_id=p flag=F:at -> i
open_by_handle_at | mountdirfd=fd handle=p flags=F:open -> fd
clock_adjtime | which_clock=E:clock tx=p -> i | clock
syncfs | fd=fd -> i
sendmmsg | fd=fd msg=p vlen=u flags=F:msg -> i | net
setns | fd=fd nstype=F:clone -> i
getcpu | cpu=>int node=>int cache=p -> i
process_vm_readv | pid=pid lvec=p liovcnt=z rvec=p riovcnt=z flags=x -> i
process_vm_writev | pid=pid lvec=p liovcnt=z rvec=p riovcnt=z flags=x -> i
kcmp | pid1=pid pid2=pid type=i idx1=x idx2=x -> i
finit_module | fd=fd uargs=str flags=x -> i
sched_setattr | pid=pid attr=p flags=x -> i
sched_getattr | pid=pid attr=p size=u flags=x -> i
renameat2 | olddfd=dfd oldname=path newdfd=dfd newname=path flags=F:rename -> i
seccomp | op=i flags=x uargs=p -> i
getrandom | buf=>buf:ret count=z flags=F:getrandom -> i
memfd_create | uname_ptr=str flags=F:memfd -> fd
kexec_file_load | kernel_fd=fd initrd_fd=fd cmdline_len=z cmdline_ptr=str flags=x -> i
bpf | cmd=E:bpf attr=p size=u attr_common=p size_common=u -> i | desc
execveat | dfd=dfd filename=path argv=strv envp=strv flags=F:at -> i | process
userfaultfd | flags=F:open -> fd
membarrier | cmd=i flags=x cpu_id=i -> i
mlock2 | start=p len=z flags=x -> i | memory
copy_file_range | fd_in=fd off_in=<>u64 fd_out=fd off_out=<>u64 len=z flags=x -> i
preadv2 | fd=fd vec=>iovec:a2 vlen=z pos_l=z pos_h=z flags=x -> i
pwritev2 | fd=fd vec=<iovec:a2 vlen=z pos_l=z pos_h=z flags=x -> i
pkey_mprotect | start=p len=z prot=F:mmap_prot pkey=i -> i | memory
pkey_alloc | flags=x init_val=x -> i
pkey_free | pkey=i -> i
statx | dfd=dfd path=path flags=F:at mask=x buffer=>statx -> i | fstat
io_pgetevents | ctx_id=x min_nr=l nr=l events=p timeout=<timespec sig=p -> i
rseq | rseq=<rseq:a1 rseq_len=u flags=F:rseq sig=x -> i
uretprobe |  -> i
uprobe |  -> i
pidfd_send_signal | pidfd=fd sig=sig info=<siginfo flags=x -> i | signal process
io_uring_setup | entries=u p=p -> fd
io_uring_enter | fd=fd to_submit=u min_complete=u flags=x argp=p argsz=z -> i | signal
io_uring_register | fd=fd op=u arg=p nr_args=u -> i | memory
open_tree | dfd=dfd path=path flags=x -> fd
move_mount | from_dfd=dfd from_path=path to_dfd=dfd to_path=path ms_flags=x -> i
fsopen | fs_name=str flags=x -> fd
fsconfig | fs_fd=fd cmd=u key=str value=p aux=i -> i | file
fsmount | fs_fd=fd flags=x ms_flags=x -> fd
fspick | dfd=dfd path=path flags=x -> fd
pidfd_open | pid=pid flags=x -> fd
clone3 | uargs=<clone_args size=z -> pid | process
close_range | fd=fd max_fd=fd flags=F:close_range -> i | -desc
openat2 | dfd=dfd filename=path how=<open_how size=z -> fd
pidfd_getfd | pidfd=fd fd=i flags=x -> fd
faccessat2 | dfd=dfd filename=path mode=F:access flags=F:at -> i
process_madvise | pidfd=fd vec=p vlen=z behavior=E:madvise flags=x -> i
epoll_pwait2 | epfd=fd events=>epoll_event:ret maxevents=i timeout=<timespec sigmask=<sigset sigsetsize=u -> i
mount_setattr | dfd=dfd path=path flags=F:at uattr=p usize=z -> i
quotactl_fd | fd=fd cmd=x id=i addr=p -> i
landlock_create_ruleset | attr=p size=z flags=x -> fd
landlock_add_rule | ruleset_fd=fd rule_type=i rule_attr=p flags=x -> i
landlock_restrict_self | ruleset_fd=fd flags=x -> i
memfd_secret | flags=x -> fd
process_mrelease | pidfd=fd flags=x -> i
futex_waitv | waiters=p nr_futexes=u flags=x timeout=<timespec clockid=E:clock -> i
set_mempolicy_home_node | start=p len=z home_node=x flags=x -> i | memory
cachestat | fd=fd cstat_range=p cstat=p flags=x -> i
fchmodat2 | dfd=dfd filename=path mode=mode flags=F:at -> i
map_shadow_stack | addr=p size=z flags=x -> x | memory
futex_wake | uaddr=p mask=x nr=i flags=x -> i
futex_wait | uaddr=p val=x mask=x flags=x timespec=<timespec clockid=E:clock -> i
futex_requeue | waiters=p flags=x nr_wake=i nr_requeue=i -> i
statmount | req=p buf=p bufsize=z flags=x -> i
listmount | req=p mnt_ids=p nr_mnt_ids=z flags=x -> i
lsm_get_self_attr | attr=u ctx=p size=p flags=x -> i
lsm_set_self_attr | attr=u ctx=p size=u flags=x -> i
lsm_list_modules | ids=p size=p flags=x -> i
mseal | start=p len=z flags=x -> i | memory
setxattrat | dfd=dfd path=path at_flags=F:at name=str args=p size=z -> i
getxattrat | dfd=dfd path=path at_flags=F:at name=str args=p size=z -> i
listxattrat | dfd=dfd path=path at_flags=F:at list=>buf:ret size=z -> i
removexattrat | dfd=dfd path=path at_flags=F:at name=str -> i
open_tree_attr | dfd=dfd path=path flags=x uattr=p usize=z -> fd
file_getattr | dfd=dfd filename=path attr=p usize=z at_flags=F:at -> i
file_setattr | dfd=dfd filename=path attr=p usize=z at_flags=F:at -> i
listns | req=p ns_ids=p nr_ns_ids=z flags=x -> i
rseq_slice_yield |  -> i
";

fn signature_rows() -> impl Iterator<Item = (&'static str, &'static str, &'static str)> {
    SIGNATURES.lines().filter_map(|line| {
        let line = line.trim();
        if line.is_empty() {
            return None;
        }
        let mut parts = line.split('|');
        let name = parts.next()?.trim();
        let signature = parts.next()?.trim();
        let classes = parts.next().map_or("", str::trim);
        Some((name, signature, classes))
    })
}

const I386_DIFFERS: &[&str] = &[
    "mmap",
    "pread64",
    "pwrite64",
    "truncate64",
    "ftruncate64",
    "fallocate",
    "fadvise64",
    "fadvise64_64",
    "sync_file_range",
    "readahead",
    "lookup_dcookie",
    "preadv",
    "pwritev",
    "preadv2",
    "pwritev2",
    "select",
    "ipc",
    "socketcall",
    "clone",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError(pub String);

fn count(text: &str) -> Result<Count, ParseError> {
    let number = |digits: &str| {
        digits
            .parse::<u8>()
            .ok()
            .filter(|&index| index < 6)
            .ok_or_else(|| ParseError(format!("bad argument number in {text:?}")))
    };

    if text == "ret" {
        Ok(Count::Return)
    } else if let Some(digits) = text.strip_prefix("*a") {
        Ok(Count::PointedBy(number(digits)?))
    } else if let Some(digits) = text.strip_prefix('a') {
        Ok(Count::Arg(number(digits)?))
    } else {
        Err(ParseError(format!("bad count {text:?}")))
    }
}

fn arg(token: &'static str) -> Result<Arg, ParseError> {
    Ok(match token {
        "i" => Arg::Int,
        "l" => Arg::Long,
        "u" => Arg::Uint,
        "z" => Arg::Size,
        "x" => Arg::Hex,
        "o" => Arg::Octal,
        "p" => Arg::Ptr,
        "fd" => Arg::Fd,
        "dfd" => Arg::DirFd,
        "pid" => Arg::Pid,
        "uid" => Arg::Uid,
        "gid" => Arg::Gid,
        "sig" => Arg::Signal,
        "mode" => Arg::Mode,
        "path" => Arg::Path,
        "str" => Arg::Str,
        "strv" => Arg::StrArray,
        _ => {
            if let Some(set) = token.strip_prefix("F:") {
                return Ok(Arg::Flags(set));
            }

            if let Some(set) = token.strip_prefix("E:") {
                return Ok(Arg::Enum(set));
            }

            let (direction, rest) = if let Some(rest) = token.strip_prefix("<>") {
                (Direction::InOut, rest)
            } else if let Some(rest) = token.strip_prefix('<') {
                (Direction::In, rest)
            } else if let Some(rest) = token.strip_prefix('>') {
                (Direction::Out, rest)
            } else {
                return Err(ParseError(format!("unknown argument {token:?}")));
            };

            let (name, count_text) = rest
                .split_once(':')
                .map_or((rest, None), |(n, c)| (n, Some(c)));
            let kind = if name == "buf" {
                MemKind::Bytes
            } else {
                MemKind::Struct(
                    Struct::named(name)
                        .ok_or_else(|| ParseError(format!("unknown structure {name:?}")))?,
                )
            };

            let count = match (kind, count_text) {
                (MemKind::Bytes, None) => {
                    return Err(ParseError(format!("{token:?} needs a length")));
                }
                (_, None) => Count::One,
                (_, Some(text)) => count(text)?,
            };

            Arg::Mem {
                direction,
                kind,
                count,
            }
        }
    })
}

fn parse_with_names(
    signature: &'static str,
    classes: &str,
) -> Result<(Spec, Option<Vec<&'static str>>), ParseError> {
    let (raw_args, ret) = signature
        .split_once("->")
        .ok_or_else(|| ParseError(format!("{signature:?} has no result")))?;
    let mut args = Vec::new();
    let mut names = Vec::new();
    let mut saw_named = false;
    let mut saw_unnamed = false;
    for token in raw_args.split_whitespace() {
        let ty_token = if let Some((name, ty)) = token.split_once('=') {
            saw_named = true;
            names.push(name);
            ty
        } else {
            saw_unnamed = true;
            token
        };
        args.push(arg(ty_token)?);
    }
    if saw_named && saw_unnamed {
        return Err(ParseError(format!(
            "{signature:?} mixes named and unnamed arguments"
        )));
    }
    let arg_names = if args.is_empty() || saw_named {
        Some(names)
    } else {
        None
    };
    if args.len() > 6 {
        return Err(ParseError(format!(
            "{signature:?} has more than six arguments"
        )));
    }

    let ret = match ret.trim() {
        "i" => Ret::Int,
        "u" => Ret::Uint,
        "x" => Ret::Hex,
        "o" => Ret::Octal,
        "fd" => Ret::Fd,
        "pid" => Ret::Pid,
        "none" => Ret::None,
        other => return Err(ParseError(format!("unknown result {other:?}"))),
    };

    let mut set = Classes::default();

    let mut not_desc = false;

    for name in classes.split_whitespace() {
        if name == "-desc" {
            not_desc = true;
            continue;
        }

        set.insert(
            Class::named(name).ok_or_else(|| ParseError(format!("unknown class {name:?}")))?,
        );
    }

    if args.iter().any(|arg| matches!(arg, Arg::Path)) {
        set.insert(Class::File);
    }

    let makes = |arg: &Arg| {
        matches!(
            arg,
            Arg::Mem {
                kind: MemKind::Struct(Struct::Fds2),
                ..
            }
        )
    };

    let takes = |arg: &Arg| matches!(arg, Arg::Fd | Arg::DirFd);
    if !not_desc
        && !set.contains(Class::Net)
        && (ret == Ret::Fd || args.iter().any(|arg| takes(arg) || makes(arg)))
    {
        set.insert(Class::Desc);
    }

    Ok((
        Spec {
            args,
            ret,
            classes: set,
        },
        arg_names,
    ))
}

pub fn parse(signature: &'static str, classes: &str) -> Result<Spec, ParseError> {
    parse_with_names(signature, classes).map(|(spec, _)| spec)
}

struct SpecEntry {
    spec: Spec,
    arg_names: Option<Vec<&'static str>>,
}

static SPECS: LazyLock<BTreeMap<&'static str, SpecEntry>> = LazyLock::new(|| {
    signature_rows()
        .filter_map(|(name, signature, classes)| {
            let parsed = parse_with_names(signature, classes);
            debug_assert!(parsed.is_ok(), "{name}: {parsed:?}");
            let (spec, arg_names) = parsed.ok()?;
            Some((name, SpecEntry { spec, arg_names }))
        })
        .collect()
});

fn darwin_spec_alias(name: &str) -> Option<&str> {
    if let Some(base) = name.strip_suffix("_nocancel") {
        return Some(base);
    }
    match name {
        "stat64" => Some("stat"),
        "lstat64" => Some("lstat"),
        "fstat64" => Some("fstat"),
        "fstatat64" => Some("newfstatat"),
        "open_dprotected_np" => Some("open"),
        _ => None,
    }
}

static DARWIN_OVERRIDE_SPECS: LazyLock<BTreeMap<&'static str, Spec>> = LazyLock::new(|| {
    // Darwin BSD `pipe(void)` takes zero pointer arguments in the kernel (returning
    // `(read_fd, write_fd)` in `(x0, x1)`), unlike Linux `pipe(int pipefd[2])`.
    std::iter::once(("pipe", " -> fd", "desc"))
        .filter_map(|(name, sig, classes)| Some((name, parse(sig, classes).ok()?)))
        .collect()
});

static BY_CALL: LazyLock<[Vec<Known>; Abi::COUNT]> = LazyLock::new(|| {
    Abi::ALL.map(|abi| {
        super::table::calls(abi)
            .iter()
            .map(|&(_, name)| {
                if abi == Abi::DarwinBsd
                    && let Some(override_spec) = DARWIN_OVERRIDE_SPECS.get(name)
                {
                    return Known {
                        spec: Some(override_spec),
                        arg_names: Some(&[]),
                    };
                }
                let lookup_name = if abi == Abi::DarwinBsd && !SPECS.contains_key(name) {
                    darwin_spec_alias(name).unwrap_or(name)
                } else {
                    name
                };
                let entry = SPECS.get(lookup_name);
                Known {
                    spec: (abi != Abi::X86_32 || !I386_DIFFERS.contains(&name))
                        .then(|| entry.map(|e| &e.spec))
                        .flatten(),
                    arg_names: arg_names_named(name).or_else(|| {
                        (lookup_name != name)
                            .then(|| arg_names_named(lookup_name))
                            .flatten()
                    }),
                }
            })
            .collect()
    })
});

#[derive(Clone, Copy)]
struct Known {
    spec: Option<&'static Spec>,
    arg_names: Option<&'static [&'static str]>,
}

fn known(id: SyscallId) -> Option<Known> {
    let index = super::table::index(id)?;
    id.abi.of(&BY_CALL).get(index).copied()
}

#[must_use]
pub fn spec(id: SyscallId) -> Option<&'static Spec> {
    known(id)?.spec
}

#[must_use]
pub fn spec_named(name: &str) -> Option<&'static Spec> {
    SPECS
        .get(name)
        .or_else(|| darwin_spec_alias(name).and_then(|alias| SPECS.get(alias)))
        .map(|entry| &entry.spec)
}

#[must_use]
pub fn arg_names(id: SyscallId) -> Option<&'static [&'static str]> {
    known(id)?.arg_names
}

fn arg_names_named(name: &str) -> Option<&'static [&'static str]> {
    SPECS.get(name)?.arg_names.as_deref()
}

pub fn sets() -> impl Iterator<Item = &'static str> {
    SPECS.values().flat_map(|entry| {
        entry.spec.args.iter().filter_map(|arg| match *arg {
            Arg::Flags(set) | Arg::Enum(set) => Some(set),
            _ => None,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table;

    #[test]
    fn every_signature_parses_and_names_a_64_bit_call() {
        let mut names = std::collections::BTreeSet::new();

        for (name, signature, classes) in signature_rows() {
            parse(signature, classes).unwrap_or_else(|error| panic!("{name}: {error:?}"));
            assert!(names.insert(name), "{name} is listed twice");
            assert!(
                SyscallId::named(Abi::X86_64, name).is_some(),
                "{name} is not a 64-bit call"
            );
        }

        for &(_, name) in table::calls(Abi::X86_64) {
            assert!(names.contains(name), "{name} has no spec");
            let arity = spec_named(name).expect("a spec").args.len();
            if let Some(arg_names) = arg_names_named(name) {
                assert_eq!(arg_names.len(), arity, "{name}'s argument names");
            }
        }
    }

    #[test]
    fn classes_are_derived_and_written() {
        let openat = spec_named("openat").expect("openat");
        assert!(openat.classes.contains(Class::File) && openat.classes.contains(Class::Desc));
        let connect = spec_named("connect").expect("connect");
        assert!(connect.classes.contains(Class::Net) && !connect.classes.contains(Class::File));
        assert_eq!(
            spec_named("read")
                .expect("read")
                .memory()
                .collect::<Vec<_>>(),
            [(1, Direction::Out, MemKind::Bytes, Count::Return)]
        );
        assert!(spec(SyscallId::named(Abi::X86_32, "pread64").expect("pread64")).is_none());
        assert!(spec(SyscallId::named(Abi::X86_32, "openat").expect("openat")).is_some());
    }
}
