//! Thread enumeration and arm64 register/debug-state helpers over [`MacosTask`].

#![allow(dead_code)]

use crate::arch::aarch64;
use crate::arch::{FloatingRegisters, Registers};
use crate::{Error, Result};

use super::sys::{self, ArmDebugState64, SendRight, ThreadBasicInfo};
use super::task::MacosTask;
use super::wire::ArmThreadState64;

#[derive(Debug)]
pub struct MacosThread {
    pub port: SendRight,
    /// Stable 64-bit Darwin thread ID (`THREAD_IDENTIFIER_INFO.thread_id`).
    pub thread_id: u64,
    /// `TPIDRRO_EL0 & !7` (`THREAD_IDENTIFIER_INFO.thread_handle`, pointer to TSD slot 0).
    pub tsd_base: u64,
    pub name: Option<String>,
}

/// Enumerates all live Mach threads in `task` with their 64-bit Darwin thread
/// IDs, TSD base addresses, and optional pthread names.
pub fn list_threads(task: &MacosTask) -> Result<Vec<MacosThread>> {
    let ports = task
        .with_port(sys::task_threads)?
        .map_err(|e| Error::internal(format!("task_threads failed for pid {}: {e}", task.pid())))?;

    let mut out = Vec::with_capacity(ports.len());
    for port in ports {
        let Ok((thread_id, handle)) = sys::thread_identifier_info(&port) else {
            continue;
        };
        let name = sys::thread_extended_name(&port);
        out.push(MacosThread {
            port,
            thread_id,
            tsd_base: handle & !7,
            name,
        });
    }
    Ok(out)
}

pub fn read_registers(port: &SendRight) -> Result<Registers> {
    let state = sys::thread_get_state64(port).map_err(|e| {
        Error::internal(format!("thread_get_state(ARM_THREAD_STATE64) failed: {e}"))
    })?;
    let tsd_base = sys::thread_identifier_info(port).map_or(0, |(_, h)| h & !7);
    Ok(Registers::Aarch64(state.to_registers(tsd_base)))
}

pub fn write_registers(port: &SendRight, registers: &Registers) -> Result<()> {
    let Some(arm) = registers.as_aarch64() else {
        return Err(Error::internal(
            "cannot write non-AArch64 registers to a macOS arm64 thread",
        ));
    };
    let state = ArmThreadState64::from_registers(arm);
    sys::thread_set_state64(port, &state)
        .map_err(|e| Error::internal(format!("thread_set_state(ARM_THREAD_STATE64) failed: {e}")))
}

pub fn read_floating_registers(port: &SendRight) -> Result<FloatingRegisters> {
    let raw = sys::thread_get_neon_state64(port)
        .map_err(|e| Error::internal(format!("thread_get_state(ARM_NEON_STATE64) failed: {e}")))?;
    let mut v = [[0_u8; 16]; 32];
    for (idx, dst) in v.iter_mut().enumerate() {
        let off = idx * 16;
        if let Some(src) = raw.get(off..off + 16) {
            dst.copy_from_slice(src);
        }
    }
    let status_reg = raw
        .get(512..516)
        .and_then(|s| <[u8; 4]>::try_from(s).ok())
        .map_or(0, u32::from_le_bytes);
    let control_reg = raw
        .get(516..520)
        .and_then(|s| <[u8; 4]>::try_from(s).ok())
        .map_or(0, u32::from_le_bytes);
    Ok(FloatingRegisters::Aarch64(aarch64::FloatingRegisters {
        v,
        fpsr: status_reg,
        fpcr: control_reg,
    }))
}

pub fn read_debug_state(port: &SendRight) -> Result<ArmDebugState64> {
    sys::thread_get_debug_state64(port)
        .map_err(|e| Error::internal(format!("thread_get_state(ARM_DEBUG_STATE64) failed: {e}")))
}

pub fn write_debug_state(port: &SendRight, state: &ArmDebugState64) -> Result<()> {
    sys::thread_set_debug_state64(port, state)
        .map_err(|e| Error::internal(format!("thread_set_state(ARM_DEBUG_STATE64) failed: {e}")))
}

pub fn read_basic_info(port: &SendRight) -> Result<ThreadBasicInfo> {
    sys::thread_basic_info(port)
        .map_err(|e| Error::internal(format!("thread_info(THREAD_BASIC_INFO) failed: {e}")))
}
