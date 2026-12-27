//! In-process runtime agent injection and control protocol.
//!
//! Interpreted runtimes that support managed breakpoints or stepping bootstrap
//! an in-process helper library via a script request, then accept generation-stamped
//! [`Arming`] updates through memory writes.

use std::num::NonZeroU32;
use std::sync::Arc;

use super::{Arming, HookEvent, HookPlace, RuntimeStop, RuntimeWrite};
use microscope_core::{ImageAddress, ThreadId, VirtualAddress};
use microscope_debuginfo::unwind::RegisterFile;

/// Process ID as observed inside the target's PID namespace.
///
/// Restricted to positive `i32` values because Linux PIDs are signed 32-bit
/// integers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetProcessId(NonZeroU32);

impl TargetProcessId {
    #[must_use]
    pub fn new(value: u64) -> Option<Self> {
        let value = u32::try_from(value).ok()?;
        i32::try_from(value)
            .is_ok()
            .then_some(Self(NonZeroU32::new(value)?))
    }

    #[must_use]
    pub const fn get(self) -> NonZeroU32 {
        self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentFailure {
    #[error("the interpreter has not finished initialization")]
    Initializing,
    #[error("no thread is running interpreted code")]
    NoThread,
    #[error("the interpreter thread already has a pending remote-debugging request")]
    PendingRequest,
    #[error("the remote-debugging script slot at {address} has not been cleared")]
    UnclearedSlot { address: VirtualAddress },
    #[error("{0}")]
    ReadLimit(Arc<str>),
    #[error("{0}")]
    Unavailable(Arc<str>),
    #[error("{0}")]
    Refused(Arc<str>),
}

impl From<Arc<str>> for AgentFailure {
    fn from(reason: Arc<str>) -> Self {
        Self::Unavailable(reason)
    }
}

impl From<&'static str> for AgentFailure {
    fn from(reason: &'static str) -> Self {
        Self::Refused(reason.into())
    }
}

/// Evidence of how an in-flight agent injection request ended, required before
/// clearing or reusing target memory slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentRetirementProof {
    Acknowledged,
    Unresumed,
    Cancel,
}

#[derive(Debug)]
pub enum AgentRetirement {
    Retired(Vec<RuntimeWrite>),
    Unconfirmed,
}

/// Handle representing an injected remote-debugging request that must be
/// retired before another request can overwrite the target's request slot.
pub trait AgentRequestTicket: std::fmt::Debug + Send + Sync {
    fn retire(
        &self,
        stop: &dyn RuntimeStop,
        proof: AgentRetirementProof,
    ) -> Result<AgentRetirement, Arc<str>>;
}

#[derive(Debug)]
pub struct PreparedAgentRequest {
    pub writes: Vec<RuntimeWrite>,
    pub ticket: Arc<dyn AgentRequestTicket>,

    pub bootstrapped: bool,
}

#[derive(Debug)]
pub struct BootstrapTicket;

impl AgentRequestTicket for BootstrapTicket {
    fn retire(
        &self,
        _stop: &dyn RuntimeStop,
        _proof: AgentRetirementProof,
    ) -> Result<AgentRetirement, Arc<str>> {
        Ok(AgentRetirement::Retired(Vec::new()))
    }
}

/// Two-phase control interface for an in-process runtime debugging agent.
///
/// Phase one bootstraps the agent library via [`Self::script`] and
/// [`Self::inject`]; once the agent's [`Self::control_symbol`] is loaded,
/// subsequent state changes go directly through [`Self::command`] memory writes.
pub trait RuntimeAgent: std::fmt::Debug + Send + Sync {
    fn library(&self) -> Vec<u8>;
    fn control_symbol(&self) -> &'static str;
    fn entries(&self) -> &[ImageAddress];

    fn eligible_thread(
        &self,
        stop: &dyn RuntimeStop,
        preferred: Option<ThreadId>,
        arming: &Arming<'_>,
    ) -> Result<ThreadId, AgentFailure>;

    fn script(
        &self,
        stop: &dyn RuntimeStop,
        library: &str,
        generation: u64,
        process: TargetProcessId,
        arming: &Arming<'_>,
    ) -> Result<String, Arc<str>>;

    fn inject(
        &self,
        stop: &dyn RuntimeStop,
        script: &str,
        thread: ThreadId,
        arming: &Arming<'_>,
    ) -> Result<PreparedAgentRequest, AgentFailure>;

    fn command(
        &self,
        stop: &dyn RuntimeStop,
        control: VirtualAddress,
        previous: u64,
        generation: u64,
        arming: &Arming<'_>,
    ) -> Result<Vec<RuntimeWrite>, Arc<str>>;

    fn process_scope_required(&self) -> bool;

    fn assignments_refused(&self) -> Option<&'static str> {
        None
    }

    fn reports_bindings(&self) -> bool {
        false
    }

    fn steps_from_native(&self) -> bool {
        false
    }

    fn wanted(&self, arming: &Arming<'_>) -> bool {
        !arming.breakpoints.is_empty() || arming.step.is_some()
    }

    fn internal_hooks(&self) -> &[HookPlace] {
        &[]
    }

    fn hook_event(
        &self,
        _stop: &dyn RuntimeStop,
        _hook: HookPlace,
        _registers: &RegisterFile,
    ) -> Result<HookEvent, Arc<str>> {
        Err("the runtime has no internal hooks".into())
    }
}
