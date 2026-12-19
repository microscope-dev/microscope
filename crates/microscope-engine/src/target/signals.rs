//! OS-neutral signal numbers, per-OS signal tables, and signal policies.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::TargetOs;
use crate::protocol::SignalPolicy;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Signal(i32);

impl Signal {
    // Signal numbers identical across POSIX (Linux and Darwin).
    pub const SIGHUP: Self = Self(1);
    pub const SIGINT: Self = Self(2);
    pub const SIGQUIT: Self = Self(3);
    pub const SIGILL: Self = Self(4);
    pub const SIGTRAP: Self = Self(5);
    pub const SIGABRT: Self = Self(6);
    pub const SIGFPE: Self = Self(8);
    pub const SIGKILL: Self = Self(9);
    pub const SIGSEGV: Self = Self(11);
    pub const SIGPIPE: Self = Self(13);
    pub const SIGALRM: Self = Self(14);
    pub const SIGTERM: Self = Self(15);

    // Linux signal constants (kept for Linux-target callers and cross-OS cores).
    pub const LINUX_SIGBUS: Self = Self(7);
    pub const LINUX_SIGUSR1: Self = Self(10);
    pub const LINUX_SIGUSR2: Self = Self(12);
    pub const LINUX_SIGCHLD: Self = Self(17);
    pub const LINUX_SIGCONT: Self = Self(18);
    pub const LINUX_SIGSTOP: Self = Self(19);
    pub const LINUX_SIGTSTP: Self = Self(20);
    pub const LINUX_SIGTTIN: Self = Self(21);
    pub const LINUX_SIGTTOU: Self = Self(22);
    pub const LINUX_SIGURG: Self = Self(23);
    pub const LINUX_MAX: i32 = 64;

    // Darwin / macOS signal constants.
    pub const MACOS_SIGBUS: Self = Self(10);
    pub const MACOS_SIGURG: Self = Self(16);
    pub const MACOS_SIGSTOP: Self = Self(17);
    pub const MACOS_SIGTSTP: Self = Self(18);
    pub const MACOS_SIGCONT: Self = Self(19);
    pub const MACOS_SIGCHLD: Self = Self(20);
    pub const MACOS_SIGTTIN: Self = Self(21);
    pub const MACOS_SIGTTOU: Self = Self(22);
    pub const MACOS_SIGUSR1: Self = Self(30);
    pub const MACOS_SIGUSR2: Self = Self(31);
    pub const MACOS_MAX: i32 = 31;

    // Default signal aliases matching Linux (used by Linux-only paths and tests).
    pub const SIGUSR1: Self = Self::for_host_usr1();
    pub const SIGSTOP: Self = Self::for_host_stop();
    pub const SIGTSTP: Self = Self::for_host_tstp();
    pub const SIGTTIN: Self = Self::for_host_ttin();
    pub const SIGTTOU: Self = Self::for_host_ttou();
    pub const SIGURG: Self = Self::for_host_urg();

    pub const MAX: i32 = Self::LINUX_MAX;

    const fn for_host_usr1() -> Self {
        Self::sigusr1(crate::backend::HOST_OS)
    }

    const fn for_host_stop() -> Self {
        Self::sigstop(crate::backend::HOST_OS)
    }

    const fn for_host_tstp() -> Self {
        Self::sigtstp(crate::backend::HOST_OS)
    }

    const fn for_host_ttin() -> Self {
        Self::sigttin(crate::backend::HOST_OS)
    }

    const fn for_host_ttou() -> Self {
        Self::sigttou(crate::backend::HOST_OS)
    }

    const fn for_host_urg() -> Self {
        Self::sigurg(crate::backend::HOST_OS)
    }

    #[must_use]
    pub const fn sigusr1(os: TargetOs) -> Self {
        match os {
            TargetOs::Linux => Self::LINUX_SIGUSR1,
            TargetOs::Macos => Self::MACOS_SIGUSR1,
        }
    }

    #[must_use]
    pub const fn sigstop(os: TargetOs) -> Self {
        match os {
            TargetOs::Linux => Self::LINUX_SIGSTOP,
            TargetOs::Macos => Self::MACOS_SIGSTOP,
        }
    }

    #[must_use]
    pub const fn sigtstp(os: TargetOs) -> Self {
        match os {
            TargetOs::Linux => Self::LINUX_SIGTSTP,
            TargetOs::Macos => Self::MACOS_SIGTSTP,
        }
    }

    #[must_use]
    pub const fn sigttin(os: TargetOs) -> Self {
        match os {
            TargetOs::Linux => Self::LINUX_SIGTTIN,
            TargetOs::Macos => Self::MACOS_SIGTTIN,
        }
    }

    #[must_use]
    pub const fn sigttou(os: TargetOs) -> Self {
        match os {
            TargetOs::Linux => Self::LINUX_SIGTTOU,
            TargetOs::Macos => Self::MACOS_SIGTTOU,
        }
    }

    #[must_use]
    pub const fn sigurg(os: TargetOs) -> Self {
        match os {
            TargetOs::Linux => Self::LINUX_SIGURG,
            TargetOs::Macos => Self::MACOS_SIGURG,
        }
    }

    #[must_use]
    pub const fn sigbus(os: TargetOs) -> Self {
        match os {
            TargetOs::Linux => Self::LINUX_SIGBUS,
            TargetOs::Macos => Self::MACOS_SIGBUS,
        }
    }

    #[must_use]
    pub const fn max_for(os: TargetOs) -> i32 {
        match os {
            TargetOs::Linux => Self::LINUX_MAX,
            TargetOs::Macos => Self::MACOS_MAX,
        }
    }

    #[must_use]
    pub const fn new(number: i32) -> Option<Self> {
        if number >= 1 && number <= Self::MAX {
            Some(Self(number))
        } else {
            None
        }
    }

    #[must_use]
    pub const fn new_for(os: TargetOs, number: i32) -> Option<Self> {
        if number >= 1 && number <= Self::max_for(os) {
            Some(Self(number))
        } else {
            None
        }
    }

    #[must_use]
    pub const fn number(self) -> i32 {
        self.0
    }

    #[must_use]
    pub const fn code(self) -> u64 {
        self.0.unsigned_abs() as u64
    }

    #[must_use]
    pub fn from_code(code: u64) -> Option<Self> {
        i32::try_from(code).ok().and_then(Self::new)
    }

    #[must_use]
    pub fn from_code_for(os: TargetOs, code: u64) -> Option<Self> {
        i32::try_from(code)
            .ok()
            .and_then(|number| Self::new_for(os, number))
    }

    pub fn all() -> impl Iterator<Item = Self> {
        Self::all_for(crate::backend::HOST_OS)
    }

    pub fn all_for(os: TargetOs) -> impl Iterator<Item = Self> {
        (1..=Self::max_for(os)).map(Self)
    }

    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        Self::named_for(crate::backend::HOST_OS, name)
    }

    #[must_use]
    pub fn named_for(os: TargetOs, name: &str) -> Option<Self> {
        if let Ok(number) = name.parse::<i32>() {
            return Self::new_for(os, number);
        }

        let upper = name.to_ascii_uppercase();
        let full = if upper.starts_with("SIG") {
            upper
        } else {
            format!("SIG{upper}")
        };

        let table = signal_table(os);
        if let Some(&(number, _)) = table.iter().find(|&&(_, n)| n == full) {
            return Some(Self(number));
        }

        match (os, full.as_str()) {
            (TargetOs::Linux, "SIGPOLL") => Some(Self(29)),
            (_, "SIGIOT") => Some(Self::SIGABRT),
            (TargetOs::Linux, "SIGCLD") => Some(Self::LINUX_SIGCHLD),
            (TargetOs::Macos, "SIGCLD") => Some(Self::MACOS_SIGCHLD),
            _ => full
                .strip_prefix("SIG")
                .and_then(|rest| rest.parse::<i32>().ok())
                .and_then(|number| Self::new_for(os, number)),
        }
    }

    #[must_use]
    pub fn name(self) -> String {
        self.name_for(crate::backend::HOST_OS)
    }

    #[must_use]
    pub fn name_for(self, os: TargetOs) -> String {
        signal_table(os)
            .iter()
            .find(|&&(number, _)| number == self.0)
            .map_or_else(|| format!("SIG{}", self.0), |&(_, name)| name.to_owned())
    }
}

const LINUX_SIGNALS: &[(i32, &str)] = &[
    (1, "SIGHUP"),
    (2, "SIGINT"),
    (3, "SIGQUIT"),
    (4, "SIGILL"),
    (5, "SIGTRAP"),
    (6, "SIGABRT"),
    (7, "SIGBUS"),
    (8, "SIGFPE"),
    (9, "SIGKILL"),
    (10, "SIGUSR1"),
    (11, "SIGSEGV"),
    (12, "SIGUSR2"),
    (13, "SIGPIPE"),
    (14, "SIGALRM"),
    (15, "SIGTERM"),
    (16, "SIGSTKFLT"),
    (17, "SIGCHLD"),
    (18, "SIGCONT"),
    (19, "SIGSTOP"),
    (20, "SIGTSTP"),
    (21, "SIGTTIN"),
    (22, "SIGTTOU"),
    (23, "SIGURG"),
    (24, "SIGXCPU"),
    (25, "SIGXFSZ"),
    (26, "SIGVTALRM"),
    (27, "SIGPROF"),
    (28, "SIGWINCH"),
    (29, "SIGIO"),
    (30, "SIGPWR"),
    (31, "SIGSYS"),
];

const MACOS_SIGNALS: &[(i32, &str)] = &[
    (1, "SIGHUP"),
    (2, "SIGINT"),
    (3, "SIGQUIT"),
    (4, "SIGILL"),
    (5, "SIGTRAP"),
    (6, "SIGABRT"),
    (7, "SIGEMT"),
    (8, "SIGFPE"),
    (9, "SIGKILL"),
    (10, "SIGBUS"),
    (11, "SIGSEGV"),
    (12, "SIGSYS"),
    (13, "SIGPIPE"),
    (14, "SIGALRM"),
    (15, "SIGTERM"),
    (16, "SIGURG"),
    (17, "SIGSTOP"),
    (18, "SIGTSTP"),
    (19, "SIGCONT"),
    (20, "SIGCHLD"),
    (21, "SIGTTIN"),
    (22, "SIGTTOU"),
    (23, "SIGIO"),
    (24, "SIGXCPU"),
    (25, "SIGXFSZ"),
    (26, "SIGVTALRM"),
    (27, "SIGPROF"),
    (28, "SIGWINCH"),
    (29, "SIGINFO"),
    (30, "SIGUSR1"),
    (31, "SIGUSR2"),
];

const fn signal_table(os: TargetOs) -> &'static [(i32, &'static str)] {
    match os {
        TargetOs::Linux => LINUX_SIGNALS,
        TargetOs::Macos => MACOS_SIGNALS,
    }
}

#[derive(Debug)]
pub struct SignalPolicies {
    os: TargetOs,
    changed: BTreeMap<Signal, SignalPolicy>,
    handled: BTreeSet<i32>,
}

impl Default for SignalPolicies {
    fn default() -> Self {
        Self::for_os(crate::backend::HOST_OS)
    }
}

impl SignalPolicies {
    #[must_use]
    pub const fn for_os(os: TargetOs) -> Self {
        Self {
            os,
            changed: BTreeMap::new(),
            handled: BTreeSet::new(),
        }
    }

    #[must_use]
    pub const fn os(&self) -> TargetOs {
        self.os
    }

    #[must_use]
    pub fn get(&self, signal: Signal) -> SignalPolicy {
        self.changed
            .get(&signal)
            .copied()
            .unwrap_or_else(|| self.default_policy(signal))
    }

    pub fn set(&mut self, signal: Signal, policy: SignalPolicy) -> SignalPolicy {
        let previous = self.get(signal);
        if policy == self.default_policy(signal) {
            self.changed.remove(&signal);
        } else {
            self.changed.insert(signal, policy);
        }

        previous
    }

    pub fn set_runtime_handled(&mut self, handled: impl IntoIterator<Item = i32>) {
        self.handled = handled.into_iter().collect();
    }

    fn default_policy(&self, signal: Signal) -> SignalPolicy {
        if self.handled.contains(&signal.0) {
            return QUIET_POLICY;
        }

        default_policy_for(self.os, signal)
    }
}

const QUIET_POLICY: SignalPolicy = SignalPolicy {
    stop: false,
    print: false,
    pass: true,
};

fn default_policy_for(os: TargetOs, signal: Signal) -> SignalPolicy {
    let quiet: &[i32] = match os {
        TargetOs::Linux => &[14, 23, 17, 28, 27, 26, 29, 30],
        TargetOs::Macos => &[14, 16, 20, 28, 27, 26, 23],
    };
    if quiet.contains(&signal.0) {
        QUIET_POLICY
    } else {
        SignalPolicy {
            stop: true,
            print: true,
            pass: signal != Signal::SIGINT,
        }
    }
}

#[must_use]
pub fn describe(
    name: &str,
    number: i32,
    code: i32,
    fault_address: Option<u64>,
    sender: Option<i32>,
) -> String {
    describe_for(
        crate::backend::HOST_OS,
        name,
        number,
        code,
        fault_address,
        sender,
    )
}

#[must_use]
pub fn describe_for(
    os: TargetOs,
    name: &str,
    number: i32,
    code: i32,
    fault_address: Option<u64>,
    sender: Option<i32>,
) -> String {
    let code =
        signal_code_name(os, number, code).map_or_else(|| format!("si_code {code}"), str::to_owned);
    match (fault_address, sender) {
        (Some(address), _) => format!("{name} ({code}) at {address:#x}"),
        (None, Some(sender)) if sender > 0 => format!("{name} ({code}) sent by process {sender}"),
        _ => format!("{name} ({code})"),
    }
}

fn signal_code_name(os: TargetOs, signal: i32, code: i32) -> Option<&'static str> {
    let generic = match (os, code) {
        (_, 0) | (TargetOs::Macos, 0x10001) => Some("SI_USER"),
        (_, 0x80) => Some("SI_KERNEL"),
        (_, -1) | (TargetOs::Macos, 0x10002) => Some("SI_QUEUE"),
        (_, -2) | (TargetOs::Macos, 0x10003) => Some("SI_TIMER"),
        (_, -3) | (TargetOs::Macos, 0x10005) => Some("SI_MESGQ"),
        (_, -4) | (TargetOs::Macos, 0x10004) => Some("SI_ASYNCIO"),
        (_, -5) => Some("SI_SIGIO"),
        (_, -6) => Some("SI_TKILL"),
        _ => None,
    };

    if generic.is_some() {
        return generic;
    }

    let sigbus = Signal::sigbus(os).number();
    let names: &[&str] = match os {
        TargetOs::Linux => {
            if signal == Signal::SIGSEGV.number() {
                &["SEGV_MAPERR", "SEGV_ACCERR", "SEGV_BNDERR", "SEGV_PKUERR"]
            } else if signal == sigbus {
                &[
                    "BUS_ADRALN",
                    "BUS_ADRERR",
                    "BUS_OBJERR",
                    "BUS_MCEERR_AR",
                    "BUS_MCEERR_AO",
                ]
            } else if signal == Signal::SIGILL.number() {
                &[
                    "ILL_ILLOPC",
                    "ILL_ILLOPN",
                    "ILL_ILLADR",
                    "ILL_ILLTRP",
                    "ILL_PRVOPC",
                    "ILL_PRVREG",
                    "ILL_COPROC",
                    "ILL_BADSTK",
                ]
            } else if signal == Signal::SIGFPE.number() {
                &[
                    "FPE_INTDIV",
                    "FPE_INTOVF",
                    "FPE_FLTDIV",
                    "FPE_FLTOVF",
                    "FPE_FLTUND",
                    "FPE_FLTRES",
                    "FPE_FLTINV",
                    "FPE_FLTSUB",
                ]
            } else if signal == Signal::SIGTRAP.number() {
                &["TRAP_BRKPT", "TRAP_TRACE", "TRAP_BRANCH", "TRAP_HWBKPT"]
            } else {
                &[]
            }
        }
        TargetOs::Macos => {
            if signal == Signal::SIGSEGV.number() {
                &["SEGV_MAPERR", "SEGV_ACCERR"]
            } else if signal == sigbus {
                &["BUS_ADRALN", "BUS_ADRERR", "BUS_OBJERR"]
            } else if signal == Signal::SIGILL.number() {
                &[
                    "ILL_ILLOPC",
                    "ILL_ILLTRP",
                    "ILL_PRVOPC",
                    "ILL_ILLOPN",
                    "ILL_ILLADR",
                    "ILL_PRVREG",
                    "ILL_COPROC",
                    "ILL_BADSTK",
                ]
            } else if signal == Signal::SIGFPE.number() {
                &[
                    "FPE_FLTDIV",
                    "FPE_FLTOVF",
                    "FPE_FLTUND",
                    "FPE_FLTRES",
                    "FPE_FLTINV",
                    "FPE_FLTSUB",
                    "FPE_INTDIV",
                    "FPE_INTOVF",
                ]
            } else if signal == Signal::SIGTRAP.number() {
                &["TRAP_BRKPT", "TRAP_TRACE", "TRAP_BRANCH", "TRAP_HWBKPT"]
            } else {
                &[]
            }
        }
    };

    usize::try_from(code)
        .ok()
        .and_then(|code| code.checked_sub(1))
        .and_then(|index| names.get(index).copied())
}

impl fmt::Debug for Signal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name())
    }
}

impl fmt::Display for Signal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_tables_match_linux_and_darwin_numbers() {
        assert_eq!(
            Signal::named_for(TargetOs::Linux, "SIGURG").map(Signal::number),
            Some(23)
        );
        assert_eq!(
            Signal::named_for(TargetOs::Macos, "SIGURG").map(Signal::number),
            Some(16)
        );
        assert_eq!(
            Signal::named_for(TargetOs::Linux, "SIGBUS").map(Signal::number),
            Some(7)
        );
        assert_eq!(
            Signal::named_for(TargetOs::Macos, "SIGBUS").map(Signal::number),
            Some(10)
        );
        assert_eq!(
            Signal::named_for(TargetOs::Linux, "SIGSTOP").map(Signal::number),
            Some(19)
        );
        assert_eq!(
            Signal::named_for(TargetOs::Macos, "SIGSTOP").map(Signal::number),
            Some(17)
        );
        assert_eq!(
            Signal::named_for(TargetOs::Macos, "USR1").map(Signal::number),
            Some(30)
        );
        assert_eq!(Signal::MACOS_SIGURG.name_for(TargetOs::Macos), "SIGURG");
        assert_eq!(Signal::LINUX_SIGURG.name_for(TargetOs::Linux), "SIGURG");
    }

    #[test]
    fn describe_for_uses_target_os_si_code_tables() {
        // SIGFPE code 1 is FPE_INTDIV on Linux, FPE_FLTDIV on Darwin.
        assert_eq!(
            describe_for(TargetOs::Linux, "SIGFPE", 8, 1, None, None),
            "SIGFPE (FPE_INTDIV)"
        );
        assert_eq!(
            describe_for(TargetOs::Macos, "SIGFPE", 8, 1, None, None),
            "SIGFPE (FPE_FLTDIV)"
        );
        assert_eq!(
            describe_for(TargetOs::Macos, "SIGFPE", 8, 7, None, None),
            "SIGFPE (FPE_INTDIV)"
        );
        // SIGILL code 2 is ILL_ILLOPN on Linux, ILL_ILLTRP on Darwin.
        assert_eq!(
            describe_for(TargetOs::Linux, "SIGILL", 4, 2, None, None),
            "SIGILL (ILL_ILLOPN)"
        );
        assert_eq!(
            describe_for(TargetOs::Macos, "SIGILL", 4, 2, None, None),
            "SIGILL (ILL_ILLTRP)"
        );
        // Darwin SIGBUS is 10, code 2 is BUS_ADRERR; Darwin SI_USER is 0x10001.
        assert_eq!(
            describe_for(TargetOs::Macos, "SIGBUS", 10, 2, Some(0x1000), None),
            "SIGBUS (BUS_ADRERR) at 0x1000"
        );
        assert_eq!(
            describe_for(TargetOs::Macos, "SIGTERM", 15, 0x10001, None, Some(42)),
            "SIGTERM (SI_USER) sent by process 42"
        );
        assert!(Signal::from_code_for(TargetOs::Linux, 34).is_some());
        assert!(Signal::from_code_for(TargetOs::Macos, 34).is_none());
    }
}
