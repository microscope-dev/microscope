//! Safe Rust loader and decoder for the always-on `lifecycle.bpf.c` program
//! (`sched_process_exec`, `sched_process_exit`, `oom_mark_victim` / `oom_kill_process`).

use anyhow::{Context as _, Result};
use aya::{
    Btf, Ebpf,
    maps::RingBuf,
    programs::{BtfTracePoint, KProbe},
};

/// Compiled BPF ELF object built by `build.rs` from `lifecycle.bpf.c`.
pub const LIFECYCLE_BPF_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lifecycle.bpf.o"));

pub const LIFECYCLE_RECORD_SIZE: usize = 176;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LifecycleKind {
    Exec,
    Exit,
    OomKill,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LifecycleEvent {
    pub ts_ns: u64,
    pub kind: LifecycleKind,
    pub pid: u32,
    pub tgid: u32,
    pub ppid: u32,
    pub exit_code: i32,
    pub comm: String,
    pub filename: String,
}

/// Decodes a raw ringbuf record from `lifecycle.bpf.c` safely (zero `unsafe`).
#[must_use]
pub fn decode_lifecycle_record(bytes: &[u8]) -> Option<LifecycleEvent> {
    if bytes.len() < LIFECYCLE_RECORD_SIZE {
        return None;
    }
    let ts_ns = u64::from_le_bytes(bytes.get(0..8)?.try_into().ok()?);
    let kind_raw = u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?);
    let kind = match kind_raw {
        1 => LifecycleKind::Exec,
        2 => LifecycleKind::Exit,
        3 => LifecycleKind::OomKill,
        _ => return None,
    };
    let pid = u32::from_le_bytes(bytes.get(12..16)?.try_into().ok()?);
    let tgid = u32::from_le_bytes(bytes.get(16..20)?.try_into().ok()?);
    let parent_pid = u32::from_le_bytes(bytes.get(20..24)?.try_into().ok()?);
    let exit_code = i32::from_le_bytes(bytes.get(24..28)?.try_into().ok()?);
    let comm = cstr_lossy(bytes.get(32..48)?);
    let filename = cstr_lossy(bytes.get(48..176)?);
    Some(LifecycleEvent {
        ts_ns,
        kind,
        pid,
        tgid,
        ppid: parent_pid,
        exit_code,
        comm,
        filename,
    })
}

fn cstr_lossy(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(buf.get(..end).unwrap_or_default()).into_owned()
}

/// Live handle to the attached `lifecycle.bpf.c` programs and ring buffer.
pub struct LifecycleBpf {
    _ebpf: Ebpf,
    ring: RingBuf<aya::maps::MapData>,
}

impl LifecycleBpf {
    /// Loads and attaches `sched_process_exec`, `sched_process_exit`, and
    /// `oom_mark_victim` (falling back to `kprobe/oom_kill_process`).
    pub fn start() -> Result<Self> {
        let mut ebpf = Ebpf::load(LIFECYCLE_BPF_BYTES).context("load lifecycle.bpf.o")?;
        let btf = Btf::from_sys_fs().context("read /sys/kernel/btf/vmlinux")?;

        let exec_prog: &mut BtfTracePoint = ebpf
            .program_mut("on_sched_process_exec")
            .context("missing on_sched_process_exec")?
            .try_into()?;
        super::uninterrupted(|| exec_prog.load("sched_process_exec", &btf))?;
        exec_prog.attach()?;

        let exit_prog: &mut BtfTracePoint = ebpf
            .program_mut("on_sched_process_exit")
            .context("missing on_sched_process_exit")?
            .try_into()?;
        super::uninterrupted(|| exit_prog.load("sched_process_exit", &btf))?;
        exit_prog.attach()?;

        // Prefer tp_btf/mark_victim; fall back to kprobe/oom_kill_process.
        let oom_attached = ebpf
            .program_mut("on_oom_mark_victim")
            .and_then(|p| TryInto::<&mut BtfTracePoint>::try_into(p).ok())
            .is_some_and(|prog| {
                super::uninterrupted(|| prog.load("mark_victim", &btf)).is_ok()
                    && prog.attach().is_ok()
            });

        if !oom_attached
            && let Some(p) = ebpf.program_mut("on_oom_kill_process_kprobe")
            && let Ok(kp) = TryInto::<&mut KProbe>::try_into(p)
            && super::uninterrupted(|| kp.load()).is_ok()
        {
            let _ = kp.attach("oom_kill_process", 0);
        }

        let map = ebpf
            .take_map("LIFECYCLE_EVENTS")
            .context("missing LIFECYCLE_EVENTS ringbuf")?;
        let ring = RingBuf::try_from(map)?;
        Ok(Self { _ebpf: ebpf, ring })
    }

    /// Drains all pending lifecycle events from the kernel ring buffer.
    pub fn drain(&mut self) -> Vec<LifecycleEvent> {
        let mut out = Vec::new();
        while let Some(item) = self.ring.next() {
            if let Some(ev) = decode_lifecycle_record(&item) {
                out.push(ev);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_bpf_object_is_embedded_and_decodes_records() {
        // Verify build.rs compiled lifecycle.bpf.c into a valid ELF object.
        assert!(LIFECYCLE_BPF_BYTES.starts_with(b"\x7fELF"));
        let mut raw = [0_u8; LIFECYCLE_RECORD_SIZE];
        raw[0..8].copy_from_slice(&123_456_u64.to_le_bytes());
        raw[8..12].copy_from_slice(&1_u32.to_le_bytes());
        raw[12..16].copy_from_slice(&42_u32.to_le_bytes());
        raw[16..20].copy_from_slice(&42_u32.to_le_bytes());
        raw[20..24].copy_from_slice(&1_u32.to_le_bytes());
        raw[32..36].copy_from_slice(b"curl");
        raw[48..61].copy_from_slice(b"/usr/bin/curl");

        let ev = decode_lifecycle_record(&raw).unwrap();
        assert_eq!(ev.kind, LifecycleKind::Exec);
        assert_eq!(ev.pid, 42);
        assert_eq!(ev.ppid, 1);
        assert_eq!(ev.comm, "curl");
        assert_eq!(ev.filename, "/usr/bin/curl");
    }

    #[test]
    fn lifecycle_bpf_embeds_oom_programs_with_victim_comm_and_pt_regs_parm1() {
        use object::{Object as _, ObjectSymbol as _};

        let elf = object::File::parse(LIFECYCLE_BPF_BYTES).expect("parse lifecycle.bpf.o ELF");
        assert!(
            elf.section_by_name("tp_btf/mark_victim").is_some(),
            "expected tp_btf/mark_victim section in lifecycle.bpf.o"
        );
        assert!(
            elf.section_by_name("kprobe/oom_kill_process").is_some(),
            "expected kprobe/oom_kill_process section in lifecycle.bpf.o"
        );
        assert!(
            elf.symbols()
                .any(|sym| sym.name() == Ok("on_oom_mark_victim"))
        );
        assert!(
            elf.symbols()
                .any(|sym| sym.name() == Ok("on_oom_kill_process_kprobe"))
        );

        let mut raw = [0_u8; LIFECYCLE_RECORD_SIZE];
        raw[0..8].copy_from_slice(&999_u64.to_le_bytes());
        raw[8..12].copy_from_slice(&3_u32.to_le_bytes()); // LIFECYCLE_OOM
        raw[12..16].copy_from_slice(&777_u32.to_le_bytes());
        raw[16..20].copy_from_slice(&777_u32.to_le_bytes());
        raw[20..24].copy_from_slice(&100_u32.to_le_bytes());
        raw[24..28].copy_from_slice(&9_i32.to_le_bytes());
        raw[32..38].copy_from_slice(b"victim");
        let ev = decode_lifecycle_record(&raw).unwrap();
        assert_eq!(ev.kind, LifecycleKind::OomKill);
        assert_eq!(ev.pid, 777);
        assert_eq!(ev.ppid, 100);
        assert_eq!(ev.exit_code, 9);
        assert_eq!(ev.comm, "victim");
    }
}
