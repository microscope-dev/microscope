//! Kernel capability probing, attachment selection (`fentry` vs `tp_btf`), and `fdinfo` helpers.

use crate::syscalls::{Abi, SyscallId};

#[derive(Debug, thiserror::Error)]
pub enum BpfError {
    #[error("{0}")]
    Unavailable(String),

    #[error("process {0} does not exist")]
    NoProcess(u32),

    #[error("loading the BPF programs failed: {0}")]
    Load(String),

    #[error("tracing failed: {0}")]
    System(#[from] nix::errno::Errno),

    #[error("following what the program maps, for its stacks, failed: {0}")]
    Mappings(super::super::super::perf::OpenError),
}

/// Formats the `sudo setcap` command for the running binary.
#[must_use]
pub fn setcap_command() -> String {
    setcap_command_for(std::env::current_exe().ok().as_deref())
}

pub(super) fn setcap_command_for(exe: Option<&std::path::Path>) -> String {
    let path = exe.map_or_else(
        || "microscope".to_owned(),
        |path| shell_quote(&path.to_string_lossy()),
    );
    format!("sudo setcap cap_bpf,cap_perfmon+ep {path}")
}

fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'+' | b'@' | b':')
        })
    {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn privilege_remedy() -> String {
    let setcap = setcap_command();
    format!(
        "  Grant capabilities once:\n    \
         {setcap}\n  \
         Or run in a unit with AmbientCapabilities=CAP_BPF CAP_PERFMON, or pass \
         --allow-stopping to trace with ptrace (stops the program; never in production)."
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Missing {
    Kernel(String),
    Btf,

    Privileges(&'static str),
    UserNamespace,
    Lockdown,
}

impl std::fmt::Display for Missing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Kernel(release) => {
                write!(f, "Linux 5.15 or newer is needed, and this is {release}")
            }
            Self::Btf => write!(f, "the kernel's BTF, /sys/kernel/btf/vmlinux, is missing"),
            Self::Privileges(missing) => write!(f, "this process {missing}"),
            Self::UserNamespace => write!(
                f,
                "this process runs in a user namespace, whose capabilities do not reach the \
                 kernel's BPF"
            ),
            Self::Lockdown => write!(f, "the kernel is locked down for confidentiality"),
        }
    }
}

fn delegating_bpffs() -> Option<std::path::PathBuf> {
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    mounts.lines().find_map(|line| {
        let (mount, rest) = line.split_once(" - ")?;
        let mut kind = rest.split(' ');
        let delegates = kind.next() == Some("bpf")
            && kind
                .nth(1)
                .is_some_and(|options| options.contains("delegate_cmds"));

        delegates.then(|| mount.split(' ').nth(4).map(std::path::PathBuf::from))?
    })
}

pub(super) const CAP_SYS_ADMIN: u32 = 21;
pub(super) const CAP_PERFMON: u32 = 38;
pub(super) const CAP_BPF: u32 = 39;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    pub release: String,

    pub version: Option<(u32, u32)>,
    pub btf: bool,

    pub capabilities: u64,

    pub lockdown: Option<String>,

    pub token: Option<std::path::PathBuf>,

    pub user_namespace: bool,
}

impl Probe {
    #[must_use]
    pub fn read() -> Self {
        let release = nix::sys::utsname::uname()
            .map(|name| name.release().to_string_lossy().into_owned())
            .unwrap_or_default();
        let capabilities = super::super::super::proc_status::read_path("/proc/self/status")
            .ok()
            .and_then(|status| super::super::super::proc_status::hex_field(&status, b"CapEff:"))
            .unwrap_or(0);
        let lockdown = std::fs::read_to_string("/sys/kernel/security/lockdown")
            .ok()
            .and_then(|modes| {
                let start = modes.find('[')?;
                let end = modes[start..].find(']')?;
                Some(modes[start + 1..start + end].to_owned())
            });

        Self {
            version: version(&release),
            release,
            btf: std::path::Path::new("/sys/kernel/btf/vmlinux").exists(),
            capabilities,
            lockdown,
            token: delegating_bpffs(),
            user_namespace: std::fs::read_to_string("/proc/self/uid_map").is_ok_and(|map| {
                map.split_whitespace().collect::<Vec<_>>() != ["0", "0", "4294967295"]
            }),
        }
    }

    const fn has(&self, capability: u32) -> bool {
        self.capabilities & (1 << capability) != 0
    }

    #[must_use]
    pub const fn lacks_privileges(&self) -> Option<&'static str> {
        let bpf = self.has(CAP_BPF) || self.has(CAP_SYS_ADMIN);
        let perfmon = self.has(CAP_PERFMON) || self.has(CAP_SYS_ADMIN);
        match (bpf, perfmon) {
            (true, true) => None,
            (false, false) => Some("has neither CAP_BPF nor CAP_PERFMON"),
            (false, true) => Some("lacks CAP_BPF"),
            (true, false) => Some("lacks CAP_PERFMON"),
        }
    }

    #[must_use]
    pub fn missing(&self) -> Option<Missing> {
        if self.version.is_none_or(|version| version < (5, 15)) {
            return Some(Missing::Kernel(self.release.clone()));
        }

        if !self.btf {
            return Some(Missing::Btf);
        }

        if let Some(missing) = self.lacks_privileges() {
            return Some(Missing::Privileges(missing));
        }

        if self.user_namespace {
            return Some(Missing::UserNamespace);
        }

        (self.lockdown.as_deref() == Some("confidentiality")).then_some(Missing::Lockdown)
    }

    pub fn check(&self) -> Result<(), BpfError> {
        let Some(missing) = self.missing() else {
            return Ok(());
        };

        let fix = match &missing {
            Missing::Kernel(_) => {
                "\n  Record with --allow-stopping to trace them with ptrace instead.".to_owned()
            }
            Missing::Btf => "\n  Build the kernel with CONFIG_DEBUG_INFO_BTF=y, or record with \
                             --allow-stopping to trace them with ptrace."
                .to_owned(),
            Missing::Privileges(_) | Missing::UserNamespace => {
                let token = self.token.as_ref().map_or_else(String::new, |path| {
                    format!(
                        "\n  {} offers a BPF token, which microscope cannot use: aya, which loads \
                         its programs, has no way to pass one to the kernel.",
                        path.display()
                    )
                });
                format!("\n{}{token}", privilege_remedy())
            }
            Missing::Lockdown => "\n  BPF programs may not read kernel memory. Boot with \
                                  lockdown=integrity or none, or record with --allow-stopping \
                                  to trace them with ptrace."
                .to_owned(),
        };

        Err(BpfError::Unavailable(format!(
            "system calls need the BPF engine, and {missing}.{fix}"
        )))
    }
}

pub(super) fn version(release: &str) -> Option<(u32, u32)> {
    let mut parts = release.split(|c: char| !c.is_ascii_digit());
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

const FUNCTION_SLOTS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub functions: Vec<String>,
    pub reason: String,
}

impl Attachment {
    #[must_use]
    pub const fn name(&self) -> &'static str {
        if self.functions.is_empty() {
            "tp_btf"
        } else {
            "fentry"
        }
    }
}

fn function_of(call: SyscallId, has: &impl Fn(&str) -> bool) -> Option<String> {
    call.kernel_function().filter(|function| has(function))
}

pub(super) fn attachment(
    all: bool,
    chosen: &[SyscallId],
    x32: impl FnOnce() -> bool,
    has: &impl Fn(&str) -> bool,
) -> Attachment {
    let tracepoints = |reason: String| Attachment {
        functions: Vec::new(),
        reason,
    };

    let why = if all {
        "every call is traced".to_owned()
    } else {
        let x32 = x32();
        let mut functions: Vec<String> = Vec::new();
        let mut missing = None;
        for &call in chosen.iter().filter(|call| x32 || call.abi != Abi::X32) {
            match function_of(call, has) {
                Some(function) if !functions.contains(&function) => functions.push(function),
                Some(_) => {}
                None => {
                    missing.get_or_insert(call);
                }
            }
        }

        match missing {
            Some(call) => format!(
                "{} has no kernel function that BTF describes",
                call.display_name()
            ),
            None if functions.len() > FUNCTION_SLOTS => format!(
                "the calls enter through {} kernel functions, more than {FUNCTION_SLOTS}",
                functions.len()
            ),
            None => {
                return Attachment {
                    reason: format!(
                        "{} calls enter through {} kernel functions",
                        chosen.len(),
                        functions.len()
                    ),
                    functions,
                };
            }
        }
    };

    tracepoints(why)
}

pub(super) fn has_x32(has: &impl Fn(&str) -> bool) -> bool {
    if has("x64_sys_call") {
        return has("x32_sys_call");
    }
    std::fs::read_to_string("/proc/kallsyms").is_ok_and(|symbols| {
        symbols.lines().any(|line| {
            line.rsplit_once(' ')
                .is_some_and(|(_, name)| name == "x32_sys_call" || name == "x32_sys_call_table")
        })
    })
}

#[must_use]
pub fn fdinfo(fd: std::os::fd::BorrowedFd<'_>, field: &str) -> Option<u64> {
    use std::os::fd::AsRawFd as _;
    std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix(field))
        .and_then(|count| count.trim().parse().ok())
}
