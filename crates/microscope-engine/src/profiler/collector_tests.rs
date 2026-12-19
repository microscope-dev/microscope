use super::*;
use crate::debug_info::DebugFileSearch;
use crate::profiler::probes::SiteRecord;
use crate::profiler::record;

#[test]
fn zones_read_after_a_workers_exit_keep_its_name() {
    for clock in [abi::CLOCK_MONOTONIC, abi::CLOCK_TSC] {
        for exited in [false, true] {
            let pid = Pid::new(std::process::id());
            let tid = Tid::new(7);
            let mut processor = Processor::new(DebugFileSearch::default(), 64);
            let comm = |tid: Tid, time: u64| {
                let mut bytes = [0; 64];
                bytes[..4].copy_from_slice(&3_u32.to_le_bytes());
                bytes[6..8].copy_from_slice(&64_u16.to_le_bytes());
                bytes[8..12].copy_from_slice(&pid.get().to_le_bytes());
                bytes[12..16].copy_from_slice(&tid.get().to_le_bytes());
                bytes[16..23].copy_from_slice(b"worker\0");
                bytes[40..48].copy_from_slice(&time.to_le_bytes());
                bytes
            };
            processor.ingest(&comm(tid, 1_000), None);
            if exited {
                let mut exit = comm(tid, 2_000);
                exit[..4].copy_from_slice(&4_u32.to_le_bytes());
                exit[16..20].copy_from_slice(&tid.get().to_le_bytes());
                processor.ingest(&exit, None);
            }
            processor.ingest(&comm(pid.leader(), 3_000), None);
            let site = processor.builder().site(
                "work",
                "",
                0,
                crate::capture::records::NONE,
                abi::SITE_ZONE,
            );

            let mut bytes = vec![0; abi::RING_HEADER + (1 << abi::LEAST_RING_SIZE) * abi::RECORD];
            bytes[..4].copy_from_slice(&abi::RING_MAGIC.to_le_bytes());
            bytes[4] = abi::RING_VERSION;
            bytes[5] = u8::try_from(abi::LEAST_RING_SIZE).unwrap();
            bytes[6] = u8::try_from(clock).unwrap();
            bytes[8..12].copy_from_slice(&tid.get().to_le_bytes());
            bytes[12..16].copy_from_slice(&abi::RING_ACTIVE.to_le_bytes());
            let address = bytes.as_ptr() as u64;
            let mut collector = Collector::new(
                pid.get(),
                ProbeSelection::All,
                std::time::Duration::from_secs(1),
            );
            collector.anchors = Anchors::new((10_000, 1_000));
            collector.anchors.push((20_000, 2_000));
            collector.instances.push(Instance {
                control: 0,
                module: 0,
                path: "probes".into(),
                defines: false,
                defined: 0,
                full: false,
                on: true,
                sites: HashMap::from_iter([(1, site)]),
                states: Vec::new(),
                rings: BTreeMap::new(),
                dropped: 0,
                read_at: None,
            });

            collector.read_ring(&mut processor, 0, address);
            for (index, (time, kind)) in [(1_100_u64, abi::ZONE_BEGIN), (1_900, abi::ZONE_END)]
                .into_iter()
                .enumerate()
            {
                let time = if clock == abi::CLOCK_TSC {
                    time * 10
                } else {
                    time
                };
                let offset = abi::RING_HEADER + index * abi::RECORD;
                bytes[offset..offset + 8].copy_from_slice(&time.to_le_bytes());
                bytes[offset + 8..offset + 12].copy_from_slice(&1_u32.to_le_bytes());
                bytes[offset + 12] = kind;
            }
            bytes[64..72].copy_from_slice(&2_u64.to_le_bytes());
            bytes[12..16].copy_from_slice(&abi::RING_RETIRED.to_le_bytes());
            collector.read_ring(&mut processor, 0, address);

            let profile = crate::profiler::Profile::from_capture(processor.finish());
            let profile = crate::profiler::Profile::from_bytes(&profile.to_bytes().unwrap())
                .unwrap()
                .profile;
            let threads = profile.threads();
            assert_eq!(threads.len(), 1, "clock={clock}, exited={exited}");
            assert_eq!(threads[0].tid, tid.get());
            assert_eq!(
                threads[0].name.as_deref(),
                Some("worker"),
                "clock={clock}, exited={exited}"
            );
            let zones = profile.zones();
            assert_eq!(zones.len(), 1);
            assert_eq!((zones[0].start, zones[0].end), (1_100, 1_900));
            assert_eq!(zones[0].flags, 0);
        }
    }
}

#[cfg(target_os = "linux")]
fn found(pid: u32, program: &std::path::Path, processor: &mut Processor) -> Found {
    use object::{Object as _, ObjectSegment as _};

    let bytes = std::fs::read(program).expect("run `just build-test-programs`");
    let file = object::File::parse(bytes.as_slice()).expect("an ELF file");
    let table = probes::table(&file)
        .expect("its instrumentation")
        .expect("the probes SDK's control block");
    let first = file
        .segments()
        .map(|segment| segment.address())
        .min()
        .expect("a segment");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let bias = loop {
        let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).expect("its mappings");
        let start = maps.lines().find_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            (fields.len() == 6
                && fields[2] == "00000000"
                && std::path::Path::new(fields[5]) == program)
                .then(|| fields[0].split_once('-'))
                .flatten()
                .and_then(|(start, _)| u64::from_str_radix(start, 16).ok())
        });
        if let Some(start) = start {
            let bias = crate::LoadBias::between(
                crate::ImageAddress::new(first & !0xfff),
                crate::VirtualAddress::new(start),
            );
            let control = bias.wrapping_load(crate::ImageAddress::new(table.control));
            let mut block = [0; abi::CONTROL_SIZE];
            if crate::backend::read_process_memory(pid, control.get(), &mut block)
                .is_ok_and(|read| probes::control(&block[..read]).is_ok())
            {
                break bias;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the mapping of the program's probe control block"
        );
        std::thread::sleep(std::time::Duration::from_millis(1)); // sleep-ok: poll
    };
    Found {
        module: processor.builder().module("probes", None, [0; 16], 0),
        path: "probes".into(),
        bias,
        table: Arc::new(table),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_site_defined_as_a_recording_ends_is_off_once_it_has() {
    use std::io::{BufRead as _, Write as _};

    let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("build/test-programs/probes")
        .canonicalize()
        .expect("run `just build-test-programs`");
    let mut child = std::process::Command::new(&program)
        .arg("defines")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("the program");
    let pid = child.id();
    let mut names = child.stdin.take().expect("its input");
    let mut lines = std::io::BufReader::new(child.stdout.take().expect("its output")).lines();
    let mut define = |name: &str| {
        writeln!(names, "{name}").expect("name a site");
        let line = lines.next().expect("a site").expect("its line");
        let address = line.strip_prefix("SITE 0x").expect("a site's address");
        u64::from_str_radix(address, 16).expect("an address")
    };
    let state = |address: u64| {
        let mut byte = [0];
        crate::backend::read_process_memory(pid, address, &mut byte).expect("its state");
        byte[0]
    };

    let early = define("early");
    let mut processor = record::Processor::new(DebugFileSearch::default(), 64);
    let mut collector = Collector::new(
        pid,
        ProbeSelection::All,
        std::time::Duration::from_secs(600),
    );
    let found = found(pid, &program, &mut processor);
    collector.adopt(&mut processor, &found);
    collector.drain(&mut processor);
    assert_eq!(state(early), 1);

    let late = define("late");
    assert_eq!(
        state(late),
        1,
        "recording every site, a site is on from its definition"
    );
    collector.finish(&mut processor, true);
    let states = (state(early), state(late));
    drop(names);
    child.wait().expect("its exit");
    assert_eq!(states, (0, 0), "a site is left on");
}

#[cfg(target_os = "linux")]
#[test]
fn sites_that_switched_themselves_off_are_switched_on_again() {
    use std::io::{BufRead as _, Write as _};

    let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("build/test-programs/probes")
        .canonicalize()
        .expect("run `just build-test-programs`");
    let mut child = std::process::Command::new(&program)
        .arg("defines")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("the program");
    let pid = child.id();
    let mut names = child.stdin.take().expect("its input");
    let mut lines = std::io::BufReader::new(child.stdout.take().expect("its output")).lines();
    writeln!(names, "work").expect("name a site");
    let line = lines.next().expect("a site").expect("its line");
    let site = u64::from_str_radix(line.strip_prefix("SITE 0x").expect("an address"), 16)
        .expect("an address");
    let state = || {
        let mut byte = [0];
        crate::backend::read_process_memory(pid, site, &mut byte).expect("its state");
        byte[0]
    };

    let mut processor = record::Processor::new(DebugFileSearch::default(), 64);
    let found = found(pid, &program, &mut processor);
    let control = found
        .bias
        .wrapping_load(crate::ImageAddress::new(found.table.control));
    let mut collector = Collector::new(
        pid,
        ProbeSelection::All,
        std::time::Duration::from_secs(600),
    );
    collector.adopt(&mut processor, &found);
    assert_eq!(state(), 1);

    crate::backend::write_process_memory(pid, control.get() + 12, &0_u32.to_le_bytes())
        .expect("disable");
    crate::backend::write_process_memory(pid, site, &[0]).expect("switch the site off");
    collector.drain(&mut processor);
    collector.drain(&mut processor);
    let on = state();
    drop(names);
    child.wait().expect("its exit");
    assert_eq!(on, 1, "the site stays off");
    assert_eq!(
        processor.builder().account(AccountKind::ProbesRead as u32),
        1,
        "a module is counted read at its first read alone"
    );
    let problems = processor.snapshot().markers;
    assert_eq!(problems.len(), 1, "{problems:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_site_defined_as_the_program_exits_is_read_with_its_records() {
    use std::io::{BufRead as _, Write as _};

    let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("build/test-programs/probes")
        .canonicalize()
        .expect("run `just build-test-programs`");
    let mut child = std::process::Command::new(&program)
        .arg("exiting")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("the program");
    let pid = child.id();
    let mut processor = record::Processor::new(DebugFileSearch::default(), 64);
    let found = found(pid, &program, &mut processor);
    let control = found
        .bias
        .wrapping_load(crate::ImageAddress::new(found.table.control))
        .get();
    let mut collector = Collector::new(
        pid,
        ProbeSelection::All,
        std::time::Duration::from_secs(600),
    );
    collector.adopt(&mut processor, &found);
    collector.drain(&mut processor);
    let mut lines = std::io::BufReader::new(child.stdout.take().expect("its output")).lines();
    assert_eq!(
        lines.next().expect("a line").expect("its text"),
        "LISTENING"
    );

    writeln!(child.stdin.take().expect("its input")).expect("let it go");
    assert_eq!(lines.next().expect("a line").expect("its text"), "DONE");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let mut word = [0; 4];
        crate::backend::read_process_memory(pid, control + 44, &mut word)
            .expect("its control block");
        if word != [0; 4] {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the program never exited"
        );
        std::thread::yield_now();
    }
    assert!(collector.read_instance(&mut processor, 0));
    child.wait().expect("its exit");

    let builder = processor.builder();
    assert_eq!(builder.account(AccountKind::ProbeMalformed as u32), 0);
    assert_eq!(builder.account(AccountKind::ProbeEvents as u32), 2);
}

#[cfg(target_os = "linux")]
#[test]
fn a_site_defined_between_the_reads_of_definitions_and_rings_is_read_with_its_records() {
    use std::io::{BufRead as _, Write as _};

    let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("build/test-programs/probes")
        .canonicalize()
        .expect("run `just build-test-programs`");
    let mut child = std::process::Command::new(&program)
        .arg("records")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("the program");
    let pid = child.id();
    let mut processor = record::Processor::new(DebugFileSearch::default(), 64);
    let found = found(pid, &program, &mut processor);
    let mut collector = Collector::new(
        pid,
        ProbeSelection::All,
        std::time::Duration::from_secs(600),
    );
    collector.adopt(&mut processor, &found);
    collector.drain(&mut processor);

    let mut names = child.stdin.take().expect("its input");
    let mut lines = std::io::BufReader::new(child.stdout.take().expect("its output")).lines();
    writeln!(names, "late").expect("name a site");
    assert_eq!(lines.next().expect("a line").expect("its text"), "RECORDED");
    let read = collector.read_instance(&mut processor, 0);
    let events = processor.builder().account(AccountKind::ProbeEvents as u32);
    drop(names);
    while child.try_wait().expect("its state").is_none() {
        collector.drain(&mut processor);
    }

    assert!(read);
    assert_eq!(events, 2);
    let builder = processor.builder();
    assert_eq!(builder.account(AccountKind::ProbeMalformed as u32), 0);
    assert_eq!(builder.account(AccountKind::ProbeEvents as u32), 2);
}

#[test]
fn the_rings_of_a_process_that_has_gone_are_not_malformed() {
    let mut child = std::process::Command::new("true")
        .spawn()
        .expect("a process");
    let pid = child.id();
    child.wait().expect("its exit");
    let mut processor = record::Processor::new(DebugFileSearch::default(), 64);
    let mut collector = Collector::new(pid, ProbeSelection::All, std::time::Duration::from_secs(1));
    collector.instances.push(Instance {
        control: 0x1000,
        module: 0,
        path: "probes".into(),
        defines: false,
        defined: 0,
        full: false,
        on: true,
        sites: HashMap::default(),
        states: Vec::new(),
        rings: BTreeMap::from([(0x2000, Ring::default()), (0x3000, Ring::default())]),
        dropped: 0,
        read_at: None,
    });
    for ring in [0x2000, 0x3000] {
        collector.read_ring(&mut processor, 0, ring);
    }

    assert!(collector.gone);
    assert_eq!(
        processor
            .builder()
            .account(AccountKind::ProbeMalformed as u32),
        0
    );
}

fn collector_of(pid: u32, reads: &[Option<u64>]) -> Collector {
    let mut collector = Collector::new(pid, ProbeSelection::All, std::time::Duration::from_secs(1));
    for (module, &read_at) in reads.iter().enumerate() {
        collector.instances.push(Instance {
            control: 0x1000,
            module: u32::try_from(module).expect("a few modules"),
            path: format!("/m{module}").into(),
            defines: false,
            defined: 0,
            full: false,
            on: read_at.is_some(),
            sites: HashMap::default(),
            states: vec![0x2000],
            rings: BTreeMap::new(),
            dropped: 0,
            read_at,
        });
    }

    collector
}

fn exited_pid() -> u32 {
    let mut child = std::process::Command::new("true")
        .spawn()
        .expect("a process");
    child.wait().expect("its exit");
    child.id()
}

fn problems(processor: Processor) -> Vec<String> {
    let profile = crate::profiler::Profile::from_capture(processor.finish());
    profile
        .probe_problems()
        .into_iter()
        .map(|(_, text)| text)
        .collect()
}

#[test]
fn instrumentation_goes_unread_once_its_exit_no_longer_waits() {
    let pid = exited_pid();
    let exit = 10_000_000_000_u64;
    let second = abi::FRESH_NANOSECONDS;
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    let process = Pid::new(pid);
    processor.builder().process(process, 1_000);
    processor
        .builder()
        .process_exit(process, exit.cast_signed());

    let mut collector = collector_of(pid, &[Some(exit - second + 1), Some(exit - second), None]);
    collector.finish(&mut processor, false);

    assert_eq!(
        processor
            .builder()
            .account(AccountKind::ProbesUnread as u32),
        2
    );
    assert_eq!(
        problems(processor),
        [
            format!(
                "/m1: pid {pid} exited 1000 ms after microscope last read its \
                 instrumentation, so what it wrote after that is unread"
            ),
            format!("/m2: pid {pid} exited before microscope read its instrumentation"),
        ]
    );
}

#[test]
fn a_read_module_is_not_unread_when_its_exit_time_is_unknown() {
    let pid = exited_pid();
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    let mut collector = collector_of(pid, &[Some(1), None]);
    collector.finish(&mut processor, false);

    assert_eq!(
        problems(processor),
        [format!(
            "/m1: pid {pid} exited before microscope read its instrumentation"
        )]
    );
}

#[test]
fn a_module_never_read_before_an_exec_is_unread() {
    let pid = exited_pid();
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    let mut collector = collector_of(pid, &[Some(1), None]);
    collector.executed(&mut processor);

    assert!(collector.instances.is_empty());
    assert_eq!(
        processor
            .builder()
            .account(AccountKind::ProbesUnread as u32),
        1
    );
    assert_eq!(
        problems(processor),
        [format!(
            "/m1: pid {pid} executed another program before microscope read its \
             instrumentation"
        )]
    );
}

#[test]
fn a_module_the_recording_reads_nothing_of_is_not_unread() {
    let site = SiteRecord {
        key: 1,
        kind: abi::SITE_ZONE,
        line: 1,
        name: "other".into(),
        file: "app.rs".into(),
        state: 0x10,
    };
    let table = |abi| Table {
        control: 0,
        abi,
        sites: vec![site.clone()],
    };
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    let named = Collector::new(
        1,
        ProbeSelection::Named(vec!["zone*".into()]),
        std::time::Duration::from_secs(1),
    );
    named.unread(&mut processor, "/static", &table(1), EXITED);
    named.unread(&mut processor, "/defines", &table(2), EXITED);
    let all = Collector::new(1, ProbeSelection::All, std::time::Duration::from_secs(1));
    all.unread(&mut processor, "/all", &table(1), EXITED);

    assert_eq!(
        problems(processor),
        [
            format!("/defines: pid 1 {EXITED}"),
            format!("/all: pid 1 {EXITED}"),
        ]
    );
}
