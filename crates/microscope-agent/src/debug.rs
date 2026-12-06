//! Remote debugging on this host, which is off unless the operator opts in.
//!
//! services names a session in a poll answer. The poll thread checks the opt-in, ptrace rights,
//! and the target, then hands the session to the [`Launcher`] the `microscope` binary gives,
//! which attaches and serves the tunnel until services ends it. Refusals go back to services
//! with their reason, so the person who asked sees why and the audit log records it.

pub mod wire;

#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeSet, VecDeque},
    num::NonZeroU32,
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use serde::Serialize;

use self::wire::{Directive, Down, Up};
use super::{
    client::{Client, TunnelReply},
    host::{self, Root},
};

/// Sessions remembered as handled, so a repeated directive does not start one twice.
const REMEMBERED: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Ptrace {
    /// The agent has `CAP_SYS_PTRACE` and may attach to any process.
    Capability,
    /// Yama allows classic ptrace, so the agent may attach to its own user's processes.
    SameUser,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Readiness {
    Off,
    Blocked(&'static str),
    Ready(Ptrace),
}

pub const OFF: &str =
    "remote debugging is off on this machine; set debug.allow = true in the agent config";
const BLOCKED_YAMA: &str = "the agent cannot ptrace here: kernel.yama.ptrace_scope is above 0 and the agent lacks CAP_SYS_PTRACE";

/// Whether this agent may attach a debugger, read fresh each time since capabilities and Yama
/// can change while it runs.
#[must_use]
pub fn readiness(allow: bool, root: &Root) -> Readiness {
    if !allow {
        return Readiness::Off;
    }
    if host::capabilities(root).is_some_and(|caps| caps.contains(&"sys_ptrace")) {
        return Readiness::Ready(Ptrace::Capability);
    }
    // Without Yama the kernel's classic rule applies: the same user may trace.
    match root.read("/proc/sys/kernel/yama/ptrace_scope").as_deref() {
        None | Some("0") => Readiness::Ready(Ptrace::SameUser),
        Some(_) => Readiness::Blocked(BLOCKED_YAMA),
    }
}

/// How the inventory reports readiness to services, which offers remote debugging only when
/// `ready` is true.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Inventory {
    pub ready: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ptrace: Option<Ptrace>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

impl From<Readiness> for Inventory {
    fn from(readiness: Readiness) -> Self {
        match readiness {
            Readiness::Off => Self {
                ready: false,
                ptrace: None,
                reason: Some(OFF),
            },
            Readiness::Blocked(reason) => Self {
                ready: false,
                ptrace: None,
                reason: Some(reason),
            },
            Readiness::Ready(ptrace) => Self {
                ready: true,
                ptrace: Some(ptrace),
                reason: None,
            },
        }
    }
}

/// A process the agent may attach to: not init, not the agent, and a user process that exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetPid(NonZeroU32);

impl TargetPid {
    pub fn check(pid: u32, root: &Root) -> Result<Self, &'static str> {
        let pid = NonZeroU32::new(pid).ok_or("there is no process 0")?;
        if pid.get() == 1 {
            return Err("microscope does not attach to init");
        }
        if pid.get() == std::process::id() {
            return Err("microscope does not attach to its own agent");
        }
        let status = root
            .read(&format!("/proc/{pid}/status"))
            .ok_or("no such process on this machine")?;
        // Kernel threads have no memory map to debug, and stopping one can hang the machine.
        if root.read(&format!("/proc/{pid}/maps")).is_none() {
            return Err("that is a kernel thread, which microscope does not attach to");
        }
        if status.lines().any(|line| {
            line.starts_with("TracerPid:") && line.split_whitespace().nth(1) != Some("0")
        }) {
            return Err("another debugger is already attached to that process");
        }
        Ok(Self(pid))
    }

    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

/// Gives a session to whoever attaches; the `microscope` binary supplies it.
pub type Launcher = Arc<dyn Fn(Session) + Send + Sync>;

/// Where the poll thread's current agent token comes from.
pub type Token = Arc<dyn Fn() -> Option<String> + Send + Sync>;

#[derive(Default)]
struct RegistryState {
    live: BTreeSet<u64>,
    handled: VecDeque<u64>,
    stopping: bool,
}

/// The sessions running on this agent, and the flag that tells them to detach.
#[derive(Clone, Default)]
pub struct Registry(Arc<(Mutex<RegistryState>, Condvar)>);

impl Registry {
    fn lock(&self) -> std::sync::MutexGuard<'_, RegistryState> {
        self.0.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// True the first time a session id is seen.
    fn first_sight(&self, session: u64) -> bool {
        let mut state = self.lock();
        if state.handled.contains(&session) {
            return false;
        }
        if state.handled.len() >= REMEMBERED {
            state.handled.pop_front();
        }
        state.handled.push_back(session);
        true
    }

    #[must_use]
    pub fn live(&self) -> usize {
        self.lock().live.len()
    }

    /// Tells every session to detach, waits up to `limit` for them, and refuses new ones until
    /// [`Self::resume`]. True when all of them detached in time.
    pub fn stop_all(&self, limit: Duration) -> bool {
        let (_, changed) = &*self.0;
        let mut state = self.lock();
        state.stopping = true;
        let deadline = std::time::Instant::now() + limit;
        while !state.live.is_empty() {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                drop(state);
                return false;
            }
            state = changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        drop(state);
        true
    }

    pub fn resume(&self) {
        self.lock().stopping = false;
    }
}

/// One session, handed to the [`Launcher`]. Dropping it lets the agent stop.
pub struct Session {
    pub id: u64,
    pub pid: TargetPid,
    client: Arc<Client>,
    token: Token,
    registry: Registry,
}

impl Session {
    /// Whether the agent is stopping or the operator turned remote debugging off.
    #[must_use]
    pub fn should_stop(&self) -> bool {
        self.registry.lock().stopping
    }

    /// The session's tunnel alone, for threads that may outlive the session's slot.
    #[must_use]
    pub fn tunnel(&self) -> Tunnel {
        Tunnel {
            id: self.id,
            client: Arc::clone(&self.client),
            token: Arc::clone(&self.token),
        }
    }

    #[must_use]
    pub fn down(&self) -> TunnelReply<Vec<Down>> {
        self.tunnel().down()
    }

    #[must_use]
    pub fn up(&self, ups: &[Up]) -> TunnelReply<()> {
        self.tunnel().up(ups)
    }
}

/// Talks to services about one session.
#[derive(Clone)]
pub struct Tunnel {
    id: u64,
    client: Arc<Client>,
    token: Token,
}

impl Tunnel {
    #[must_use]
    pub fn down(&self) -> TunnelReply<Vec<Down>> {
        (self.token)().map_or_else(
            || TunnelReply::Retry("waiting for a token".to_owned()),
            |token| self.client.debug_down(&token, self.id),
        )
    }

    #[must_use]
    pub fn up(&self, ups: &[Up]) -> TunnelReply<()> {
        (self.token)().map_or_else(
            || TunnelReply::Retry("waiting for a token".to_owned()),
            |token| self.client.debug_up(&token, self.id, ups),
        )
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let mut state = self.registry.lock();
        let removed = state.live.remove(&self.id);
        assert!(removed, "a session left the registry twice");
        drop(state);
        self.registry.0.1.notify_all();
    }
}

/// What the poll thread needs to act on debug directives.
pub struct Debugging {
    pub allow: Arc<AtomicBool>,
    pub launcher: Option<Launcher>,
    pub registry: Registry,
    pub client: Arc<Client>,
    pub token: Token,
    pub root: Root,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    /// Already handled.
    Skip,
    Refuse(&'static str),
    Start(TargetPid),
}

impl Debugging {
    /// Decides what to do with one directive, taking a slot in the registry when it starts.
    #[must_use]
    pub fn decide(&self, directive: Directive) -> Decision {
        if !self.registry.first_sight(directive.session) {
            return Decision::Skip;
        }
        match readiness(self.allow.load(Ordering::Relaxed), &self.root) {
            Readiness::Off => return Decision::Refuse(OFF),
            Readiness::Blocked(reason) => return Decision::Refuse(reason),
            Readiness::Ready(_) => {}
        }
        if self.launcher.is_none() {
            return Decision::Refuse("this agent was built without the debugger");
        }
        let pid = match TargetPid::check(directive.pid, &self.root) {
            Ok(pid) => pid,
            Err(reason) => return Decision::Refuse(reason),
        };
        let mut state = self.registry.lock();
        let refused = if state.stopping {
            Some("the agent is stopping")
        } else if !state.live.is_empty() {
            Some("this machine is already in a debug session")
        } else {
            state.live.insert(directive.session);
            None
        };
        drop(state);
        refused.map_or(Decision::Start(pid), Decision::Refuse)
    }

    /// Acts on the directives in a poll answer.
    pub fn handle(&self, directives: &[Directive]) {
        for directive in directives {
            match self.decide(*directive) {
                Decision::Skip => {}
                Decision::Refuse(reason) => {
                    super::log(format_args!(
                        "refused remote debug session {}: {reason}",
                        directive.session
                    ));
                    if let Some(token) = (self.token)() {
                        let ended = Up::Ended {
                            reason: reason.to_owned(),
                        };
                        let _ = self.client.debug_up(&token, directive.session, &[ended]);
                    }
                }
                Decision::Start(pid) => {
                    super::log(format_args!(
                        "attaching to pid {} for remote debug session {}",
                        pid.get(),
                        directive.session
                    ));
                    let session = Session {
                        id: directive.session,
                        pid,
                        client: Arc::clone(&self.client),
                        token: Arc::clone(&self.token),
                        registry: self.registry.clone(),
                    };
                    if let Some(launcher) = &self.launcher {
                        launcher(session);
                    }
                }
            }
        }
    }
}
