//! A small, made-up web shop to profile. Every value comes from a fixed seed, so the files
//! are the same on every machine, and the shapes are chosen for the web UI's tests: the first
//! second parses JSON and the second renders pages, so brushing either half changes the
//! flamegraph; the head build renders twice as slowly and hashes faster than the base.

use microscope_data::capture::Capture;
use microscope_data::capture::builder::{CaptureBuilder, LineInput};
use microscope_data::capture::records::{FrameKind, NONE, Syscall, Zone};
use microscope_data::model::{Pid, Tid};
use microscope_probes::abi::{SITE_PLOT, SITE_ZONE};
use zerocopy::FromZeros as _;

/// Where the fixture's source lives: under the directory microscope web runs in, since it
/// reads source paths itself. Each test runs microscope web in its own directory, so tests
/// can write this file at the same time without sharing one copy.
pub const SOURCE: &str = "/proc/self/cwd/src/shop.rs";
/// A source path no test ever writes, to show what a missing file looks like.
pub const MISSING: &str = "/proc/self/cwd/src/gone.rs";

/// One second, in the capture's nanoseconds.
const SECOND: i64 = 1_000_000_000;
/// 2025-11-24, so times read like a real recording.
const START: i64 = 1_764_000_000 * SECOND;
const MILLI: i64 = 1_000_000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Build {
    Base,
    Head,
}

struct Rng(u64);

impl Rng {
    const fn next(&mut self) -> u64 {
        // xorshift64*: tiny, and the same everywhere.
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    const fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// (function, file, line, first line of the function)
const FUNCTIONS: [(&str, &str, u32, u32); 12] = [
    ("main", SOURCE, 8, 6),
    ("serve", SOURCE, 14, 12),
    ("handle_request", SOURCE, 21, 19),
    ("parse_json", SOURCE, 28, 26),
    ("decode_utf8", SOURCE, 33, 32),
    ("hash_key", SOURCE, 38, 37),
    ("render_page", SOURCE, 44, 42),
    ("write_response", SOURCE, 50, 49),
    ("alloc", MISSING, 7, 5),
    ("compress", MISSING, 19, 15),
    ("idle_wait", SOURCE, 55, 54),
    ("shop::cache::Lru<K,V>::get", SOURCE, 60, 59),
];

const MAIN: usize = 0;
const SERVE: usize = 1;
const HANDLE: usize = 2;
const PARSE: usize = 3;
const DECODE: usize = 4;
const HASH: usize = 5;
const RENDER: usize = 6;
const WRITE: usize = 7;
const ALLOC: usize = 8;
const COMPRESS: usize = 9;
const IDLE: usize = 10;
const CACHE: usize = 11;

/// Leaf-last call paths a sample can take below `main;serve;handle_request`, with weights
/// for the first second and the second second.
const PATHS: [(&[usize], u64, u64); 9] = [
    (&[PARSE], 30, 4),
    (&[PARSE, DECODE], 20, 2),
    (&[PARSE, ALLOC], 6, 1),
    (&[HASH], 12, 6),
    (&[CACHE, HASH], 6, 3),
    (&[RENDER], 4, 30),
    (&[RENDER, ALLOC], 2, 10),
    (&[RENDER, COMPRESS], 2, 12),
    (&[WRITE], 6, 8),
];

// The base half of a line's samples land on its first line, the rest one line on, so the
// source view has two hot lines per function.
fn symbolize(
    builder: &mut CaptureBuilder,
    module: u32,
    address: u64,
    function: usize,
    shift: u32,
) -> u32 {
    let (name, file, line, declared) = FUNCTIONS[function];
    let frame = builder.frame(FrameKind::Native, module, address, 0);
    builder.symbolize(
        frame,
        NONE,
        &[LineInput {
            function: name,
            file: Some(file),
            line: line + shift,
            column: 1,
            declared: Some((file, declared)),
            role: 0,
        }],
    );
    frame
}

/// The small fixture the tests commit.
pub fn capture(build: Build) -> Capture {
    scaled(build, 400, 2)
}

/// `ticks` samples on each of `workers` threads, spread evenly over the same two seconds.
pub fn scaled(build: Build, ticks: i64, workers: usize) -> Capture {
    let mut builder = CaptureBuilder::new();
    let end = START + 2 * SECOND + 50 * MILLI;
    builder.setting("program", "/srv/shop/bin/shop");
    builder.setting("start", &START.to_string());
    builder.setting("end", &end.to_string());
    builder.setting("weight", "nanoseconds");
    builder.setting("arguments 0", r#"["/srv/shop/bin/shop","--port","8080"]"#);
    builder.setting("command 0", "/srv/shop/bin/shop --port 8080");
    builder.setting("syscall engine", "bpf");

    let module = builder.module("/srv/shop/bin/shop", Some("5f0c9a1e"), [7; 16], 1 << 20);
    // Two addresses per function, one for each of its hot lines.
    let mut frames = Vec::new();
    for function in 0..FUNCTIONS.len() {
        let mut pair = [0; 2];
        for (shift, slot) in pair.iter_mut().enumerate() {
            let address = 0x1000 + 0x100 * function as u64 + 0x10 * shift as u64;
            *slot = symbolize(
                &mut builder,
                module,
                address,
                function,
                u32::try_from(shift).unwrap(),
            );
        }
        frames.push(pair);
    }

    let process = Pid::new(4242);
    let mut threads = vec![builder.thread(process, Tid::new(4242), START)];
    builder.thread_name(threads[0], "shop");
    for worker in 1..=workers {
        let tid = Tid::new(4242 + u32::try_from(worker).unwrap());
        let thread = builder.thread(process, tid, START);
        builder.thread_name(thread, &format!("worker-{worker}"));
        threads.push(thread);
    }
    let step = 2 * SECOND / ticks;

    let mut rng = Rng(match build {
        Build::Base => 0x5eed_0001,
        Build::Head => 0x5eed_0002,
    });

    // The main thread mostly waits.
    let idle = builder.stack(&[frames[IDLE][0], frames[SERVE][0], frames[MAIN][0]]);
    for tick in 0..40 {
        builder.sample(threads[0], START + tick * 50 * MILLI, 1_000_000, idle, NONE);
    }

    let mut stacks = std::collections::BTreeMap::new();
    for (index, &thread) in threads[1..].iter().enumerate() {
        let offset = i64::try_from(index).unwrap() * 3 * MILLI;
        for tick in 0..ticks {
            let time = START + offset + tick * step;
            let late = time >= START + SECOND;
            let total: u64 = PATHS
                .iter()
                .map(|(path, early, later)| weight(build, path, if late { *later } else { *early }))
                .sum();
            let mut pick = rng.below(total);
            let mut chosen = PATHS[0].0;
            for (path, early, later) in PATHS {
                let w = weight(build, path, if late { later } else { early });
                if pick < w {
                    chosen = path;
                    break;
                }
                pick -= w;
            }
            let shift = usize::from(rng.below(3) == 0);
            let key = (chosen, shift);
            let stack = *stacks.entry(key).or_insert_with(|| {
                let mut leaf_first: Vec<u32> =
                    chosen.iter().rev().map(|&f| frames[f][shift]).collect();
                leaf_first.extend([frames[HANDLE][0], frames[SERVE][0], frames[MAIN][0]]);
                builder.stack(&leaf_first)
            });
            builder.sample(thread, time, u64::try_from(step).unwrap(), stack, NONE);
        }

        // Each worker blocks on the network now and then.
        for wait in 0..12 {
            let time = START + offset + wait * 150 * MILLI + 2 * MILLI;
            builder.off_cpu(thread, time, 4_000_000, wait % 3 == 0, 0);
        }
    }

    zones_and_plots(&mut builder, module, &threads);
    let read_stack = *stacks
        .values()
        .next()
        .expect("the workers sampled at least one stack");
    syscalls(&mut builder, &threads, read_stack);

    builder.finish()
}

/// Request and query zones on each worker, and a queue depth plot on the main thread.
fn zones_and_plots(builder: &mut CaptureBuilder, module: u32, threads: &[u32]) {
    let request = builder.site("request", SOURCE, 19, module, SITE_ZONE);
    let query = builder.site("db_query", SOURCE, 23, module, SITE_ZONE);
    let queue = builder.site("queue_depth", SOURCE, 15, module, SITE_PLOT);
    for (index, &thread) in threads[1..].iter().enumerate() {
        let offset = i64::try_from(index).unwrap() * 7 * MILLI;
        for at in 0..20 {
            let start = START + offset + at * 95 * MILLI;
            let long = if at % 7 == 3 { 60 } else { 30 };
            builder.zone(thread, zone(start, start + long * MILLI, request));
            builder.zone(thread, zone(start + 5 * MILLI, start + 15 * MILLI, query));
        }
    }
    for at in 0..50 {
        let value = f64::from(i32::try_from((at * 7) % 23).unwrap());
        builder.plot(threads[0], queue, START + at * 40 * MILLI, value);
    }
}

/// A steady mix of openat, read, write, futex, and close on each worker; some openat calls
/// fail, and futex waits grow slow in the second half.
fn syscalls(builder: &mut CaptureBuilder, threads: &[u32], read_stack: u32) {
    for (index, &thread) in threads[1..].iter().enumerate() {
        let offset = i64::try_from(index).unwrap() * 2 * MILLI;
        for at in 0..60 {
            let time = START + offset + at * 33 * MILLI;
            let (number, ret, slow) = match at % 6 {
                0 => (257, if at % 4 == 0 { -2 } else { 7 }, 20_000),
                1 | 2 => (0, 512, 40_000 + 3_000 * (at % 5)),
                3 => (1, 1024, 15_000),
                4 => (202, 0, if at > 30 { 2_000_000 } else { 300_000 }),
                _ => (3, 0, 5_000),
            };
            let mut call = Syscall::new_zeroed();
            call.thread = thread.into();
            call.entered = time.into();
            call.exited = (time + slow).into();
            call.number = number.into();
            call.ret = ret.into();
            call.args[0] = (if number == 257 { u64::MAX - 99 } else { 7 }).into();
            call.stack = read_stack.into();
            call.outcome = u8::from(ret < 0);
            builder.syscall(call, &[]);
        }
    }
}

const fn weight(build: Build, path: &[usize], weight: u64) -> u64 {
    match (build, path.first()) {
        (Build::Head, Some(&RENDER)) => weight * 2,
        (Build::Head, Some(&HASH)) => weight / 2,
        _ => weight,
    }
}

fn zone(start: i64, end: i64, site: u32) -> Zone {
    let mut zone = Zone::new_zeroed();
    zone.start = start.into();
    zone.end = end.into();
    zone.site = site.into();
    zone
}
