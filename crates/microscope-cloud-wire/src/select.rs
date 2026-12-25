//! Pure selection-rule types and glob matching shared by `microscope-telemetry`
//! and `microscope-agent`.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleKind {
    Process,
    Container,
    Image,
    Unit,
}

impl RuleKind {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Process => "process",
            Self::Container => "container",
            Self::Image => "image",
            Self::Unit => "unit",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "process" => Some(Self::Process),
            "container" => Some(Self::Container),
            "image" => Some(Self::Image),
            "unit" => Some(Self::Unit),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleAction {
    Record,
    Exclude,
}

impl RuleAction {
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "record" | "include" => Some(Self::Record),
            "exclude" | "ignore" => Some(Self::Exclude),
            _ => None,
        }
    }
}

/// Signal allow-set bitmask for a recording rule (defaults to all four signals).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignalSet(u8);

impl Default for SignalSet {
    fn default() -> Self {
        Self::ALL
    }
}

impl SignalSet {
    pub const PROFILES: u8 = 1 << 0;
    pub const METRICS: u8 = 1 << 1;
    pub const LOGS: u8 = 1 << 2;
    pub const TRACES: u8 = 1 << 3;
    pub const ALL: Self = Self(Self::PROFILES | Self::METRICS | Self::LOGS | Self::TRACES);

    #[must_use]
    pub const fn contains(self, bit: u8) -> bool {
        (self.0 & bit) != 0
    }

    #[must_use]
    pub fn parse_list(names: &[String]) -> Option<Self> {
        if names.is_empty() {
            return Some(Self::ALL);
        }
        let mut bits = 0_u8;
        for raw in names {
            match raw.trim().to_ascii_lowercase().as_str() {
                "profile" | "profiles" => bits |= Self::PROFILES,
                "metric" | "metrics" => bits |= Self::METRICS,
                "log" | "logs" => bits |= Self::LOGS,
                "trace" | "traces" | "span" | "spans" => bits |= Self::TRACES,
                _ => return None,
            }
        }
        Some(Self(bits))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionRule {
    pub kind: RuleKind,
    pub pattern: String,
    pub action: RuleAction,
    pub project: Option<String>,
    pub service: Option<String>,
    pub signals: SignalSet,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcessMetadata {
    pub pid: u32,
    pub ns_pid: Option<u32>,
    pub ppid: Option<u32>,
    pub comm: String,
    pub exe_path: Option<String>,
    pub exe_name: Option<String>,
    pub command_args: Vec<String>,
    pub build_id: Option<String>,
    pub systemd_unit: Option<String>,
    pub container_id: Option<String>,
    pub container_name: Option<String>,
    pub container_image: Option<String>,
    pub k8s_pod_name: Option<String>,
    pub k8s_pod_uid: Option<String>,
    pub k8s_namespace: Option<String>,
    pub pod_record: Option<bool>,
    pub pod_project: Option<String>,
    pub pod_service: Option<String>,
    pub env_record: Option<bool>,
    pub env_project: Option<String>,
    pub env_service: Option<String>,
    pub env_service_version: Option<String>,
}

impl ProcessMetadata {
    #[must_use]
    pub fn program_name(&self) -> &str {
        self.exe_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.comm)
    }
}

#[must_use]
pub fn glob_matches(pattern: &str, text: &str) -> bool {
    if pattern.is_ascii() && text.is_ascii() {
        return glob_matches_slice(pattern.as_bytes(), text.as_bytes(), b'?', b'*');
    }
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    glob_matches_slice(&p, &t, '?', '*')
}

fn glob_matches_slice<T: Copy + PartialEq>(p: &[T], t: &[T], single: T, star: T) -> bool {
    let (mut pi, mut ti) = (0_usize, 0_usize);
    let mut star_pattern: Option<usize> = None;
    let mut star_text = 0_usize;

    while let Some(&tc) = t.get(ti) {
        if p.get(pi).is_some_and(|&pc| pc == single || pc == tc) {
            pi += 1;
            ti += 1;
        } else if p.get(pi) == Some(&star) {
            star_pattern = Some(pi);
            pi += 1;
            star_text = ti;
        } else if let Some(sp) = star_pattern {
            pi = sp + 1;
            star_text += 1;
            ti = star_text;
        } else {
            return false;
        }
    }
    while p.get(pi) == Some(&star) {
        pi += 1;
    }
    pi == p.len()
}

#[must_use]
pub fn rule_matches(rule: &SelectionRule, meta: &ProcessMetadata, signal: u8) -> bool {
    if !rule.signals.contains(signal) {
        return false;
    }
    match rule.kind {
        RuleKind::Process => {
            meta.exe_name
                .as_deref()
                .is_some_and(|n| glob_matches(&rule.pattern, n))
                || (!meta.comm.is_empty() && glob_matches(&rule.pattern, &meta.comm))
        }
        RuleKind::Container => meta
            .container_name
            .as_deref()
            .is_some_and(|c| glob_matches(&rule.pattern, c)),
        RuleKind::Image => meta
            .container_image
            .as_deref()
            .is_some_and(|img| glob_matches(&rule.pattern, img)),
        RuleKind::Unit => meta
            .systemd_unit
            .as_deref()
            .is_some_and(|u| glob_matches(&rule.pattern, u)),
    }
}
