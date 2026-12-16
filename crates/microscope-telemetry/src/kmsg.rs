//! Non-blocking `/dev/kmsg` kernel ring buffer reader and structured kernel
//! event classifier (`oom_kill`, `kernel_error`).

use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read as _},
    os::unix::fs::OpenOptionsExt as _,
    path::Path,
};

use super::{
    journald::syslog_priority_to_otel,
    normalizer::{RawLog, RawSenderContext, TelemetryEvent, unix_now_ns},
};

/// Parsed `/dev/kmsg` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KmsgRecord {
    pub priority: u8,
    pub facility: u8,
    pub seq: u64,
    pub monotonic_us: u64,
    pub message: String,
    pub extra: BTreeMap<String, String>,
}

/// Parses one `/dev/kmsg` read buffer (`<prio>,<seq>,<mono_us>,<flags>;<msg>\n[ k=v\n...]`).
#[must_use]
pub fn parse_kmsg_record(raw: &str) -> Option<KmsgRecord> {
    let mut lines = raw.lines();
    let first = lines.next()?;
    let (header, message) = first.split_once(';')?;
    let mut fields = header.split(',');
    let prio_fac: u8 = fields.next()?.trim().parse().ok()?;
    let seq: u64 = fields.next()?.trim().parse().ok()?;
    let monotonic_us: u64 = fields.next()?.trim().parse().ok()?;
    let priority = prio_fac & 0x07;
    let facility = prio_fac >> 3;

    let mut extra = BTreeMap::new();
    for cont in lines {
        let trimmed = cont.trim();
        if let Some((k, v)) = trimmed.split_once('=')
            && !k.is_empty()
        {
            extra.insert(k.to_owned(), v.to_owned());
        }
    }

    Some(KmsgRecord {
        priority,
        facility,
        seq,
        monotonic_us,
        message: message.to_owned(),
        extra,
    })
}

/// Classifies known kernel problem patterns into structured Microscope event names.
#[must_use]
pub fn classify_kmsg_event(message: &str) -> (&'static str, Option<u32>) {
    if let Some(pid) = parse_oom_victim_pid(message) {
        return ("oom_kill", Some(pid));
    }
    if message.contains("Out of memory: Killed process") || message.contains("oom-kill:constraint=")
    {
        return ("oom_kill", None);
    }
    if (message.contains("blocked for more than") && message.contains("seconds"))
        || message.contains("EXT4-fs error")
        || (message.contains("XFS (") && message.contains("error"))
        || message.contains("I/O error, dev ")
        || message.contains("BUG: soft lockup")
        || message.contains("BUG: hard LOCKUP")
    {
        return ("kernel_error", None);
    }
    ("", None)
}

fn parse_oom_victim_pid(msg: &str) -> Option<u32> {
    // Format: "Out of memory: Killed process 12345 (myproc) total-vm:..."
    let rest = msg.split_once("Killed process ")?.1;
    let pid_str = rest.split_whitespace().next()?;
    pid_str.parse::<u32>().ok()
}

/// Converts a parsed `KmsgRecord` into a `TelemetryEvent::Log`.
#[must_use]
pub fn kmsg_to_event(rec: KmsgRecord, default_project: Option<&str>) -> TelemetryEvent {
    let (event, oom_pid) = classify_kmsg_event(&rec.message);
    let (base_sev, base_txt) = syslog_priority_to_otel(rec.priority);
    let (severity, severity_text) = if event == "oom_kill" {
        (21, "FATAL")
    } else if event == "kernel_error" {
        (17, "ERROR")
    } else {
        (base_sev, base_txt)
    };
    let mut attrs = rec.extra;
    attrs.insert("kmsg.seq".to_owned(), rec.seq.to_string());
    attrs.insert("kmsg.monotonic_us".to_owned(), rec.monotonic_us.to_string());
    attrs.insert("kmsg.facility".to_owned(), rec.facility.to_string());

    let now_ns = unix_now_ns();
    TelemetryEvent::Log(RawLog {
        ts_ns: now_ns,
        observed_ts_ns: now_ns,
        trace_id: [0; 16],
        span_id: 0,
        severity,
        severity_text: severity_text.to_owned(),
        event: event.to_owned(),
        body: rec.message,
        scope: "kmsg".to_owned(),
        attrs,
        sender: RawSenderContext {
            project: default_project.map(str::to_owned),
            service: "kernel".to_owned(),
            pid: oom_pid,
            ..RawSenderContext::default()
        },
    })
}

/// Opens `/dev/kmsg` with `O_RDONLY | O_NONBLOCK | O_CLOEXEC`.
pub fn open_kmsg(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits() | nix::fcntl::OFlag::O_CLOEXEC.bits())
        .open(path)
}

/// Reads one available record from an open non-blocking `/dev/kmsg` file.
/// Returns `Ok(None)` on `WouldBlock` or `BrokenPipe` (ring overrun).
pub fn read_kmsg_once(file: &mut File, buf: &mut [u8]) -> io::Result<Option<KmsgRecord>> {
    match file.read(buf) {
        Ok(0) => Ok(None),
        Ok(n) => {
            let text = String::from_utf8_lossy(&buf[..n]);
            Ok(parse_kmsg_record(&text))
        }
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(None),
        Err(e) => Err(e),
    }
}

pub(super) fn run(src: &super::Source) -> anyhow::Result<()> {
    let mut file = open_kmsg(Path::new("/dev/kmsg"))?;
    let mut buf = vec![0; 64 * 1024];
    while src.running() {
        if let Some(record) = read_kmsg_once(&mut file, &mut buf)? {
            src.send("kmsg", kmsg_to_event(record, src.project.as_deref()));
        } else {
            std::thread::park_timeout(std::time::Duration::from_millis(200));
        }
    }
    Ok(())
}

/// Fuzz entry point for `/dev/kmsg` parsing and event classification.
pub fn fuzz_kmsg(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    if let Some(rec) = parse_kmsg_record(&text) {
        let _ = kmsg_to_event(rec, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kmsg_and_classifies_oom_and_kernel_errors() {
        let oom = "3,412,987654321,-;Out of memory: Killed process 9876 (python3) total-vm:1048576kB\n SUBSYSTEM=oom\n";
        let rec = parse_kmsg_record(oom).unwrap();
        assert_eq!(rec.priority, 3);
        assert_eq!(rec.seq, 412);
        assert_eq!(rec.extra.get("SUBSYSTEM").map(String::as_str), Some("oom"));
        match kmsg_to_event(rec, Some("infra")) {
            TelemetryEvent::Log(l) => {
                assert_eq!(l.event, "oom_kill");
                assert_eq!(l.severity, 21);
                assert_eq!(l.sender.pid, Some(9876));
            }
            _ => panic!("expected log"),
        }

        let hung = "3,413,987654999,-;INFO: task kworker/0:1:42 blocked for more than 120 seconds.";
        let rec2 = parse_kmsg_record(hung).unwrap();
        assert_eq!(classify_kmsg_event(&rec2.message), ("kernel_error", None));

        let ext4 = "2,414,987655000,-;EXT4-fs error (device nvme0n1p1): ext4_find_entry: reading directory";
        let rec3 = parse_kmsg_record(ext4).unwrap();
        assert_eq!(classify_kmsg_event(&rec3.message), ("kernel_error", None));

        let lockup = "0,415,987655500,-;watchdog: BUG: soft lockup - CPU#3 stuck for 23s!";
        let rec4 = parse_kmsg_record(lockup).unwrap();
        assert_eq!(classify_kmsg_event(&rec4.message), ("kernel_error", None));
    }
}
