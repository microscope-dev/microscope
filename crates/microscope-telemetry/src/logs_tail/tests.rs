use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use crate::normalizer::{RawSenderContext, TelemetryEvent};

use super::*;

#[test]
fn parses_pod_path_cri_docker_json_and_multiline_stack_traces() {
    let pod = parse_pod_log_path(Path::new(
        "/var/log/pods/shop_checkout-7f9b_uid123/checkout/0.log",
    ))
    .unwrap();
    assert_eq!(pod.namespace, "shop");
    assert_eq!(pod.pod, "checkout-7f9b");
    assert_eq!(pod.uid, "uid123");
    assert_eq!(pod.container, "checkout");

    let cri = parse_cri_line("2026-12-11T10:00:00.123456789Z stderr F boom!").unwrap();
    assert_eq!(cri.stream, "stderr");
    assert!(!cri.is_partial);
    assert_eq!(cri.message, "boom!");
    assert!(cri.ts_ns > 1_700_000_000_000_000_000);

    let dj = parse_docker_json_line(
        r#"{"log":"{\"level\":\"error\",\"msg\":\"db failed\",\"trace_id\":\"4bf92f3577b34da6a3ce929d0e0e4736\",\"user\":\"u1\"}\n","stream":"stdout","time":"2026-12-11T10:00:00Z"}"#,
    )
    .unwrap();
    assert!(!dj.is_partial);
    let raw = line_to_raw_log(
        dj.ts_ns,
        dj.stream,
        dj.message,
        &RawSenderContext::default(),
    );
    assert_eq!(raw.severity, 17);
    assert_eq!(raw.body, "db failed");
    assert_eq!(raw.attrs.get("user").map(String::as_str), Some("u1"));
    assert_ne!(raw.trace_id, [0; 16]);

    // Multi-line Java stack trace joins cleanly
    let mut ml = MultilineJoiner::default();
    assert!(
        ml.push(100, "stderr", "java.lang.NullPointerException: bad", 100)
            .is_none()
    );
    assert!(
        ml.push(101, "stderr", "\tat com.shop.Order.pay(Order.java:42)", 101)
            .is_none()
    );
    assert!(
        ml.push(102, "stderr", "Caused by: java.io.IOException", 102)
            .is_none()
    );
    let flushed = ml.push(103, "stderr", "INFO next request", 103).unwrap();
    assert!(flushed.2.contains("NullPointerException"));
    assert!(flushed.2.contains("Order.java:42"));
    assert!(flushed.2.contains("Caused by:"));
}

// --- Simulated-filesystem rotation, rename, truncation & restart torture test ---

#[derive(Default)]
struct SimFsState {
    next_ino: u64,
    paths: BTreeMap<PathBuf, u64>,
    inodes: BTreeMap<u64, Arc<Mutex<Vec<u8>>>>,
}

#[derive(Clone, Default)]
struct SimFs(Arc<Mutex<SimFsState>>);

struct SimHandle {
    ino: u64,
    data: Arc<Mutex<Vec<u8>>>,
}

impl TailHandle for SimHandle {
    fn file_id(&self) -> io::Result<FileId> {
        Ok(FileId {
            dev: 1,
            ino: self.ino,
        })
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.data.lock().unwrap().len() as u64)
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let data = self.data.lock().unwrap();
        let off = usize::try_from(offset).unwrap_or(usize::MAX);
        if off >= data.len() {
            drop(data);
            return Ok(0);
        }
        let n = buf.len().min(data.len() - off);
        buf[..n].copy_from_slice(&data[off..off + n]);
        drop(data);
        Ok(n)
    }
}

impl TailFs for SimFs {
    type Handle = SimHandle;

    fn stat_path(&self, path: &Path) -> io::Result<FileId> {
        let st = self.0.lock().unwrap();
        let ino = *st
            .paths
            .get(path)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        drop(st);
        Ok(FileId { dev: 1, ino })
    }

    fn open_confined(&self, path: &Path) -> io::Result<Self::Handle> {
        let st = self.0.lock().unwrap();
        let ino = *st
            .paths
            .get(path)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let data = Arc::clone(st.inodes.get(&ino).unwrap());
        drop(st);
        Ok(SimHandle { ino, data })
    }
}

impl SimFs {
    fn create(&self, path: &Path) {
        let mut st = self.0.lock().unwrap();
        st.next_ino += 1;
        let ino = st.next_ino;
        st.inodes.insert(ino, Arc::new(Mutex::new(Vec::new())));
        st.paths.insert(path.to_path_buf(), ino);
    }

    fn append(&self, path: &Path, bytes: &[u8]) {
        let data = {
            let st = self.0.lock().unwrap();
            let ino = *st.paths.get(path).unwrap();
            Arc::clone(st.inodes.get(&ino).unwrap())
        };
        data.lock().unwrap().extend_from_slice(bytes);
    }

    fn rotate_rename(&self, path: &Path, old_tail_extra: &[u8]) {
        // Write final bytes to old inode AFTER rename (race!) and create fresh inode at path.
        let old_data = {
            let mut st = self.0.lock().unwrap();
            let old_ino = *st.paths.get(path).unwrap();
            let old_data = Arc::clone(st.inodes.get(&old_ino).unwrap());
            st.next_ino += 1;
            let new_ino = st.next_ino;
            st.inodes.insert(new_ino, Arc::new(Mutex::new(Vec::new())));
            st.paths.insert(path.to_path_buf(), new_ino);
            old_data
        };
        old_data.lock().unwrap().extend_from_slice(old_tail_extra);
    }

    fn truncate(&self, path: &Path) {
        let data = {
            let st = self.0.lock().unwrap();
            let ino = *st.paths.get(path).unwrap();
            Arc::clone(st.inodes.get(&ino).unwrap())
        };
        data.lock().unwrap().clear();
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "deterministic state-machine torture test across rotation, truncation, and restart"
)]
fn rotation_rename_truncation_partial_and_restart_torture_loses_and_duplicates_zero_lines() {
    let scratch = crate::scratch::Scratch::new();
    let ckpt_path = scratch.path().join("log_offsets.bin");
    let sim = SimFs::default();
    let log_path = PathBuf::from("/var/log/pods/prod_api-0_u1/api/0.log");
    sim.create(&log_path);

    let mut tailer = LogTailer::new(sim.clone(), None);
    tailer
        .watch_path(
            log_path.clone(),
            LogFormat::Cri,
            RawSenderContext::default(),
        )
        .unwrap();

    let mut expected = Vec::new();
    let mut observed = Vec::new();
    let mut seq = 0_u64;
    let mut now_ns = 1_700_000_000_000_000_000_i64;
    // Deterministic LCG PRNG for reproducible torture sequence
    let mut rng = 0x5eed_cafe_1234_5678_u64;
    let mut next_u64 = || {
        rng = rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        rng
    };

    for step in 0..200_u64 {
        now_ns += 500_000_000;
        let op = next_u64() % 10;
        if op < 5 {
            // Normal write of 1..=4 complete CRI lines
            let n = (next_u64() % 4) + 1;
            for _ in 0..n {
                seq += 1;
                let msg = format!("line-{seq:05}");
                expected.push(msg.clone());
                let cri = format!("2026-12-11T10:00:00.000000001Z stdout F {msg}\n");
                sim.append(&log_path, cri.as_bytes());
            }
        } else if op == 5 {
            // Partial CRI line split RIGHT ACROSS a log rotation!
            seq += 1;
            let msg = format!("split-across-rotation-{seq:05}");
            expected.push(msg.clone());
            let (part1, part2) = msg.split_at(10);
            let p1 = format!("2026-12-11T10:00:00.000000001Z stdout P {part1}\n");
            let p2 = format!("2026-12-11T10:00:00.000000002Z stdout F {part2}\n");
            sim.rotate_rename(&log_path, p1.as_bytes());
            sim.append(&log_path, p2.as_bytes());
        } else if op == 6 {
            // Rename rotation with trailing line written to old inode after rename
            seq += 1;
            let old_last = format!("old-inode-last-{seq:05}");
            expected.push(old_last.clone());
            let extra = format!("2026-12-11T10:00:00.000000001Z stdout F {old_last}\n");
            sim.rotate_rename(&log_path, extra.as_bytes());
            seq += 1;
            let new_first = format!("new-inode-first-{seq:05}");
            expected.push(new_first.clone());
            let nf = format!("2026-12-11T10:00:00.000000002Z stdout F {new_first}\n");
            sim.append(&log_path, nf.as_bytes());
        } else if op == 7 {
            // Poll first (drain current), then copytruncate + write fresh line
            for ev in tailer.poll_all(now_ns, true) {
                if let TelemetryEvent::Log(l) = ev {
                    observed.push(l.body);
                }
            }
            sim.truncate(&log_path);
            seq += 1;
            let after_trunc = format!("after-trunc-{seq:05}");
            expected.push(after_trunc.clone());
            let line = format!("2026-12-11T10:00:00.000000001Z stdout F {after_trunc}\n");
            sim.append(&log_path, line.as_bytes());
        } else {
            // Simulate full agent restart: poll -> save checkpoint -> drop -> reload!
            for ev in tailer.poll_all(now_ns, true) {
                if let TelemetryEvent::Log(l) = ev {
                    observed.push(l.body);
                }
            }
            tailer.save_checkpoints(&ckpt_path).unwrap();
            let mut restarted = LogTailer::new(sim.clone(), None);
            restarted.load_checkpoints(&ckpt_path).unwrap();
            restarted
                .watch_path(
                    log_path.clone(),
                    LogFormat::Cri,
                    RawSenderContext::default(),
                )
                .unwrap();
            tailer = restarted;
            if step % 3 == 0 {
                seq += 1;
                let after_rs = format!("after-restart-{seq:05}");
                expected.push(after_rs.clone());
                let line = format!("2026-12-11T10:00:00.000000001Z stdout F {after_rs}\n");
                sim.append(&log_path, line.as_bytes());
            }
        }

        for ev in tailer.poll_all(now_ns, false) {
            if let TelemetryEvent::Log(l) = ev {
                observed.push(l.body);
            }
        }
    }
    // Final forced flush
    for ev in tailer.poll_all(now_ns + MULTILINE_IDLE_NS, true) {
        if let TelemetryEvent::Log(l) = ev {
            observed.push(l.body);
        }
    }

    assert_eq!(
        observed, expected,
        "torture test must lose zero lines and duplicate zero lines in exact order"
    );
}

#[test]
fn a_go_panic_is_one_record() {
    let stack = "goroutine 1 [running]:\n\
                 main.(*Store).Save(0x1, {0x2, 0x3})\n\
                 \t/srv/main.go:21 +0x6b\n\
                 panic({0x56e718?, 0x4aebf8?})\n\
                 \t/usr/lib/go/src/runtime/panic.go:859 +0x125\n\
                 ...12 frames elided...\n\
                 main.main()\n\
                 \t/srv/main.go:22 +0x176";
    let worker = "goroutine 10 gp=0x5886c0 m=0 mp=0x589480 [chan receive, 2 minutes] {job: resize}:\n\
                  main.work[...](...)\n\
                  \t/srv/main.go:40\n\
                  created by main.main in goroutine 1\n\
                  \t/srv/main.go:75 +0x9bf";

    for (header, report, severity) in [
        ("a panic", format!("panic: disk failed\n\n{stack}"), 21),
        (
            "a panic in a deferred function",
            format!("panic: first [recovered]\n\tpanic: again\n\tsecond line\n\n{stack}"),
            21,
        ),
        (
            "a nil pointer",
            format!("panic: runtime error: nil\n[signal SIGSEGV: code=0x1 pc=0xad]\n\n{stack}"),
            21,
        ),
        (
            "a crash with several goroutines",
            format!("fatal error: all goroutines are asleep - deadlock!\n\n{stack}\n\n{worker}"),
            21,
        ),
        (
            "SIGQUIT",
            format!(
                "SIGQUIT: quit\nPC=0x40d96e m=0 sigcode=0\n\n{worker}\n\nrax    0xca\nrip    0x40d96e"
            ),
            21,
        ),
        (
            "a panic in a handler",
            format!("2026/12/28 23:56:46 http: panic serving 127.0.0.1:57102: boom\n{stack}"),
            17,
        ),
        (
            "a panic that the program logs",
            format!("2026/12/28 23:57:17 panic: boom\n{stack}"),
            17,
        ),
        ("a stack on its own", stack.to_owned(), 0),
    ] {
        let mut joiner = MultilineJoiner::default();
        let mut records = Vec::new();
        let after = "2026/12/28 23:57:18 next (request)";
        let lines = std::iter::once("server started").chain(report.lines());
        for line in lines.chain([after, "saved (4 items)", "goroutine pool ready", ""]) {
            records.extend(joiner.push(1, "stderr", line, 1).map(|(.., body)| body));
        }

        assert_eq!(
            records,
            [
                "server started",
                &report,
                after,
                "saved (4 items)",
                "goroutine pool ready"
            ],
            "{header}"
        );
        let level = crate::logs_parse::parse_text_level(&report).map_or(0, |(level, _)| level);
        assert_eq!(level, severity, "{header}");
    }
}
