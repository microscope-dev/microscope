//! Drains in-process instrumentation probe rings from a target process via
//! [`ProcessAccess`] and maintains the liveness heartbeat that keeps probes enabled.

use std::collections::BTreeMap;
use std::sync::Arc;

use foldhash::HashMap;
use microscope_probes::abi;

use super::probes::{self, Anchors, Decoder, Event, RingHeader, Table};
use super::record::Processor;
use crate::capture::records::AccountKind;
use crate::model::{Pid, Tid};
use crate::process_atlas::ProcessAccess;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ProbeSelection {
    Off,

    #[default]
    All,

    Named(Vec<String>),
}

impl ProbeSelection {
    fn selects(&self, name: &str) -> bool {
        match self {
            Self::Off => false,
            Self::All => true,
            Self::Named(names) => names.iter().any(|wanted| {
                wanted
                    .strip_suffix('*')
                    .map_or(wanted == name, |prefix| name.starts_with(prefix))
            }),
        }
    }
}

impl std::fmt::Display for ProbeSelection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Off => formatter.write_str("off"),
            Self::All => formatter.write_str("all"),
            Self::Named(names) => formatter.write_str(&names.join(",")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Found {
    pub module: u32,
    pub path: Arc<str>,
    pub bias: crate::LoadBias,
    pub table: Arc<Table>,
}

#[derive(Debug, Default)]
pub struct FoundProbes {
    pub executed: bool,

    pub skipped: Vec<Found>,

    pub found: Vec<Found>,
}

#[derive(Debug, Clone, Copy, Default)]
struct Ring {
    tail: u64,

    thread: Option<(Tid, u32)>,
    interrupted: u64,

    before: bool,

    broken: bool,
}

struct Instance {
    control: u64,
    module: u32,
    path: Arc<str>,

    defines: bool,

    defined: u32,

    full: bool,

    on: bool,

    sites: HashMap<u32, u32>,

    states: Vec<u64>,
    rings: BTreeMap<u64, Ring>,
    dropped: u64,

    read_at: Option<u64>,
}

pub struct Collector {
    access: ProcessAccess,
    selection: ProbeSelection,
    timeout: u32,
    instances: Vec<Instance>,
    anchors: Anchors,
    clock: u16,
    decoder: Decoder,
    buffer: Vec<u8>,

    gone: bool,

    finishing: bool,

    heartbeat: Heartbeat,
}

const HEARTBEAT_EVERY: std::time::Duration = std::time::Duration::from_millis(100);

/// Background thread that stamps the monotonic clock into each control block
/// every `HEARTBEAT_EVERY`.
///
/// If the recorder stalls past the configured timeout, the target disables its
/// own probes to bound overhead.
struct Heartbeat {
    controls: Arc<std::sync::Mutex<Vec<u64>>>,
    beating: Option<(std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>)>,
}

impl Heartbeat {
    fn new() -> Self {
        Self {
            controls: Arc::default(),
            beating: None,
        }
    }

    fn keep_alive(&mut self, access: ProcessAccess, control: u64) {
        let mut controls = self
            .controls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !controls.contains(&control) {
            controls.push(control);
        }
        drop(controls);

        if self.beating.is_some() {
            return;
        }
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let controls = Arc::clone(&self.controls);
        let spawned = std::thread::Builder::new()
            .name("microscope-beat".into())
            .spawn(move || {
                while stopped.recv_timeout(HEARTBEAT_EVERY)
                    == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                {
                    let now = monotonic().to_le_bytes();
                    let controls = controls
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    for control in controls {
                        let _ = access.write_memory(control + 24, &now);
                    }
                }
            });
        if let Ok(thread) = spawned {
            self.beating = Some((stop, thread));
        }
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        if let Some((stop, thread)) = self.beating.take() {
            drop(stop);
            let _ = thread.join();
        }
    }
}

impl Collector {
    #[cfg(test)]
    pub fn new(pid: u32, selection: ProbeSelection, timeout: std::time::Duration) -> Self {
        Self::with_access(ProcessAccess::from_pid(pid), selection, timeout)
    }

    pub fn with_access(
        access: ProcessAccess,
        selection: ProbeSelection,
        timeout: std::time::Duration,
    ) -> Self {
        Self {
            access,
            selection,
            timeout: u32::try_from(timeout.as_millis())
                .unwrap_or(u32::MAX)
                .max(1),
            instances: Vec::new(),
            finishing: false,
            anchors: Anchors::new(crate::backend::tsc_anchor()),
            clock: if crate::backend::tsc_is_the_clock() {
                abi::CLOCK_TSC
            } else {
                abi::CLOCK_MONOTONIC
            },
            decoder: Decoder::default(),
            buffer: Vec::new(),
            gone: false,
            heartbeat: Heartbeat::new(),
        }
    }

    const fn pid(&self) -> u32 {
        self.access.pid()
    }

    pub fn drain(&mut self, processor: &mut Processor) {
        let FoundProbes {
            executed,
            skipped,
            found,
        } = processor.found_probes(Pid::new(self.pid()));
        for skipped in &skipped {
            self.unread(processor, &skipped.path, &skipped.table, EXECUTED);
        }
        if executed {
            self.executed(processor);
        }

        for found in found {
            #[cfg(debug_assertions)]
            super::record::test_hold(std::path::Path::new(&*found.path), ".read");
            self.adopt(processor, &found);
        }

        if self.gone {
            return;
        }

        self.anchors.push(crate::backend::tsc_anchor());
        let now = monotonic();
        let heartbeat = now.to_le_bytes();

        for index in 0..self.instances.len() {
            if self.at(index).defines {
                self.define(processor, index);
            }
            if !self.at(index).on && self.wants_on(index) {
                self.switch_on(index);
            }
            if self.gone {
                return;
            }
            let instance = self.at(index);
            if !instance.on {
                continue;
            }
            let _span = crate::span!("probes drain");
            if self
                .access
                .write_memory(instance.control + 24, &heartbeat)
                .is_err()
                || !self.read_instance(processor, index)
            {
                self.gone = true;
                return;
            }
            if instance_mut(&mut self.instances, index)
                .read_at
                .replace(now)
                .is_none()
            {
                processor.builder().count(AccountKind::ProbesRead as u32, 1);
            }
        }
    }

    pub fn finish(&mut self, processor: &mut Processor, alive: bool) {
        if !alive || self.gone {
            self.ended_unread(processor);
            return;
        }

        self.finishing = true;
        for instance in &self.instances {
            if instance.on {
                let _ = self
                    .access
                    .write_memory(instance.control + 12, &0_u32.to_le_bytes());
            }

            for &state in &instance.states {
                let _ = self.access.write_memory(state, &[0]);
            }
        }

        let known: Vec<usize> = self
            .instances
            .iter()
            .map(|instance| instance.states.len())
            .collect();
        self.drain(processor);
        if self.gone {
            self.ended_unread(processor);
            return;
        }

        for (instance, known) in self.instances.iter().zip(known) {
            for &state in instance.states.iter().skip(known) {
                let _ = self.access.write_memory(state, &[0]);
            }
        }
    }

    fn executed(&mut self, processor: &mut Processor) {
        record!("probes: the process executed a program");
        let pid = self.pid();
        for instance in std::mem::take(&mut self.instances) {
            if instance.read_at.is_none() {
                let text = format!("{}: pid {pid} {EXECUTED}", instance.path);
                processor.probes_unread(&text);
            }
            for ring in instance.rings.values() {
                if let Some((_, row)) = ring.thread {
                    processor.probe_thread_ended(row);
                }
            }
        }

        self.gone = false;
    }

    fn adopt(&mut self, processor: &mut Processor, found: &Found) {
        let image = |address| crate::ImageAddress::new(address);
        let control = found.bias.wrapping_load(image(found.table.control)).get();
        let mut instance = Instance {
            control,
            module: found.module,
            path: Arc::clone(&found.path),
            defines: found.table.abi >= 2,
            defined: 0,
            full: false,
            on: false,
            sites: HashMap::default(),
            states: Vec::new(),
            rings: BTreeMap::new(),
            dropped: 0,
            read_at: None,
        };

        for site in &found.table.sites {
            let row = processor.probe_site(found.module, site);
            instance.sites.insert(site.key, row);
            if self.selection.selects(&site.name) {
                instance
                    .states
                    .push(found.bias.wrapping_load(image(site.state)).get());
            }
        }

        let defines = instance.defines && self.selection != ProbeSelection::Off;
        if instance.states.is_empty() && !defines {
            return;
        }

        self.instances.push(instance);
        let index = self.instances.len() - 1;
        if self
            .instances
            .last()
            .is_some_and(|instance| instance.defines)
        {
            self.define(processor, index);
        }
        if self.wants_on(index) {
            self.switch_on(index);
        }
    }

    fn ended_unread(&mut self, processor: &mut Processor) {
        let pid = self.pid();
        let FoundProbes { skipped, found, .. } = processor.found_probes(Pid::new(pid));
        for skipped in &skipped {
            self.unread(processor, &skipped.path, &skipped.table, EXECUTED);
        }
        for found in &found {
            self.unread(processor, &found.path, &found.table, EXITED);
        }

        let exited = processor.exited_at(Pid::new(pid));
        for instance in std::mem::take(&mut self.instances) {
            let text = match (instance.read_at, exited) {
                (None, _) => format!("{}: pid {pid} {EXITED}", instance.path),
                (Some(read), Some(exited))
                    if exited.saturating_sub(read) >= abi::FRESH_NANOSECONDS =>
                {
                    format!(
                        "{}: pid {pid} exited {} ms after microscope last read its \
                         instrumentation, so what it wrote after that is unread",
                        instance.path,
                        (exited - read) / 1_000_000
                    )
                }
                _ => continue,
            };
            processor.probes_unread(&text);
        }
    }

    fn unread(&self, processor: &mut Processor, path: &str, table: &Table, why: &str) {
        let records = table.abi >= 2
            || table
                .sites
                .iter()
                .any(|site| self.selection.selects(&site.name));
        if records && self.selection != ProbeSelection::Off {
            processor.probes_unread(&format!("{path}: pid {} {why}", self.pid()));
        }
    }

    fn wants_on(&self, index: usize) -> bool {
        let instance = self.at(index);
        !self.finishing
            && (!instance.states.is_empty()
                || (instance.defines && self.selection == ProbeSelection::All))
    }

    fn define(&mut self, processor: &mut Processor, index: usize) {
        let control = self.at(index).control;
        let mut block = [0; abi::CONTROL_SIZE];
        let table = match self.access.read_memory(control, &mut block) {
            Ok(read) => probes::control(filled(&block, read)).map_or(0, |block| block.sites),
            Err(error) => {
                self.gone |= gone(&error);
                return;
            }
        };
        if table == 0 {
            return;
        }

        let mut header = [0; abi::SITES_HEADER];
        let count = match self.access.read_memory(table, &mut header) {
            Ok(read) => probes::runtime_sites(filled(&header, read)),
            Err(error) => {
                self.gone |= gone(&error);
                return;
            }
        };
        let count = match count {
            Ok(count) => count,
            Err(problem) => {
                note_malformed_probe(processor, self.at(index).module, problem);
                instance_mut(&mut self.instances, index).defines = false;
                return;
            }
        };

        let most = u32::try_from(abi::MOST_RUNTIME_SITES).unwrap_or(u32::MAX);
        if count >= most && !self.at(index).full {
            instance_mut(&mut self.instances, index).full = true;
            let text = format!(
                "{}: the program defined all {most} of its run-time sites, so the sites \
                 it defines after them record nothing",
                self.at(index).path
            );
            processor.probe_problem(&text);
        }

        let access = self.access.clone();
        let vanished = std::cell::Cell::new(false);
        let text = |address: u64, length: u32| {
            let mut bytes = vec![0; length as usize];
            match access.read_memory(address, &mut bytes) {
                Ok(read) => (read == bytes.len()).then_some(bytes),
                Err(error) => {
                    vanished.set(vanished.get() || gone(&error));
                    None
                }
            }
        };

        let mut switched = Vec::new();

        while self.at(index).defined < count {
            let site = self.at(index).defined;
            instance_mut(&mut self.instances, index).defined += 1;
            let mut record = [0; abi::RUNTIME_SITE_SIZE];
            let address = probes::runtime_site_address(table, site);
            let read = match access.read_memory(address, &mut record) {
                Ok(read) => probes::runtime_site(table, site, filled(&record, read), text),
                Err(error) if gone(&error) => {
                    self.gone = true;
                    return;
                }
                Err(error) => Err(error.to_string()),
            };

            let site = match read {
                Ok(site) => site,
                Err(_) if vanished.get() => {
                    self.gone = true;
                    return;
                }
                Err(problem) => {
                    note_malformed_probe(processor, self.at(index).module, problem);
                    continue;
                }
            };

            let instance = instance_mut(&mut self.instances, index);
            let row = processor.probe_site(instance.module, &site);
            instance.sites.insert(site.key, row);
            if self.selection.selects(&site.name) {
                instance.states.push(site.state);
                switched.push(site.state);
            }
        }

        if self.at(index).on
            && !self.finishing
            && !switched
                .iter()
                .all(|&state| access.write_memory(state, &[1]).is_ok())
        {
            self.gone = true;
        }
    }

    /// Enables a probe instance in the target process.
    ///
    /// Writes clock, heartbeat, timeout, and per-site state bytes before setting
    /// the control block's enable word so the target never observes an enabled
    /// control block with uninitialized fields.
    fn switch_on(&mut self, index: usize) {
        let control = self.at(index).control;
        let Some(registry) = self.registry(control) else {
            self.gone = true;
            return;
        };

        let mut rings = BTreeMap::new();

        let armed = registry.0.armed;
        for address in registry.1 {
            if let Ok(Some(header)) = self.header(address) {
                if header.state == abi::RING_RETIRED && !armed {
                    let _ = self
                        .access
                        .write_memory(address + 12, &abi::RING_FREE.to_le_bytes());
                }

                rings.insert(
                    address,
                    Ring {
                        tail: if armed { 0 } else { header.head },
                        thread: None,
                        interrupted: if armed { 0 } else { header.interrupted },
                        before: !armed,
                        broken: false,
                    },
                );
            }
        }

        let writes = [
            (control + 10, self.clock.to_le_bytes().to_vec()),
            (control + 24, monotonic().to_le_bytes().to_vec()),
            (control + 48, 0_u32.to_le_bytes().to_vec()),
            (control + 52, self.timeout.to_le_bytes().to_vec()),
        ];

        let enable = if self.selection == ProbeSelection::All {
            abi::ENABLED | abi::ENABLE_DEFINED
        } else {
            abi::ENABLED
        };

        let instance = instance_mut(&mut self.instances, index);
        instance.dropped = if armed { 0 } else { registry.0.dropped };
        instance.rings = rings;
        let on = writes
            .iter()
            .all(|(address, bytes)| self.access.write_memory(*address, bytes).is_ok())
            && instance
                .states
                .iter()
                .all(|&state| self.access.write_memory(state, &[1]).is_ok())
            && self
                .access
                .write_memory(control + 12, &enable.to_le_bytes())
                .is_ok();
        record!(
            "probes: switched on {} sites of module {} at {control:#x}: {on}",
            instance.states.len(),
            instance.module
        );
        instance.on = on;
        if on {
            self.heartbeat.keep_alive(self.access.clone(), control);
        } else {
            self.gone = true;
        }
    }

    fn registry(&mut self, control: u64) -> Option<(probes::Control, Vec<u64>)> {
        self.buffer
            .resize(abi::CONTROL_SIZE + abi::MOST_RINGS * 8, 0);
        let read = self
            .access
            .read_memory(control, self.buffer.get_mut(..abi::CONTROL_SIZE)?)
            .ok()?;
        let block = probes::control(self.buffer.get(..read)?).ok()?;
        let length = block.rings as usize * 8;
        let slots = self
            .buffer
            .get_mut(abi::CONTROL_SIZE..abi::CONTROL_SIZE + length)?;
        let read = self
            .access
            .read_memory(control + abi::CONTROL_SIZE as u64, slots)
            .ok()?;
        let rings = slots
            .get(..read)?
            .as_chunks::<8>()
            .0
            .iter()
            .map(|slot| u64::from_le_bytes(*slot))
            .filter(|&address| address != 0)
            .collect();
        Some((block, rings))
    }

    fn header(&self, address: u64) -> Result<Option<RingHeader>, Gone> {
        let mut bytes = [0; abi::RING_HEADER];
        match self.access.read_memory(address, &mut bytes) {
            Ok(read) => Ok(probes::ring_header(filled(&bytes, read)).ok()),
            Err(error) if gone(&error) => Err(Gone),
            Err(_) => Ok(None),
        }
    }

    fn read_instance(&mut self, processor: &mut Processor, index: usize) -> bool {
        let control = self.at(index).control;
        let Some((block, rings)) = self.registry(control) else {
            return false;
        };

        let instance = instance_mut(&mut self.instances, index);
        if block.enable == 0 && !self.finishing {
            instance.on = false;
            let text = format!(
                "{}: the program switched its sites off when microscope went more than {} ms \
                 without reading them, and they recorded nothing until they were switched on again",
                instance.path, self.timeout
            );
            processor.probe_problem(&text);
        }

        if block.exiting && instance.defines {
            self.define(processor, index);
            if self.gone {
                return false;
            }
        }

        let instance = instance_mut(&mut self.instances, index);
        let dropped = block.dropped.saturating_sub(instance.dropped);
        instance.dropped = instance.dropped.max(block.dropped);
        processor
            .builder()
            .count(AccountKind::ProbeNoRing as u32, dropped);

        for address in rings {
            self.read_ring(processor, index, address);
            if self.gone {
                return false;
            }
        }

        if block.exiting {
            record!("probes: the program is exiting; every ring is read");
            let _ = self.access.write_memory(control + 48, &1_u32.to_le_bytes());
        }

        true
    }

    fn read_ring(&mut self, processor: &mut Processor, index: usize, address: u64) {
        let access = self.access.clone();
        let Ok(header) = self.header(address) else {
            self.gone = true;
            return;
        };

        let ring = instance_mut(&mut self.instances, index)
            .rings
            .entry(address)
            .or_default();
        let Some(header) = header else {
            if !std::mem::replace(&mut ring.broken, true) {
                processor
                    .builder()
                    .count(AccountKind::ProbeMalformed as u32, 1);
            }

            return;
        };

        if !matches!(header.state, abi::RING_ACTIVE | abi::RING_RETIRED) {
            ring.tail = header.head;
            return;
        }

        if let Some((tid, row)) = ring.thread
            && tid != header.thread
        {
            processor.probe_thread_ended(row);
            ring.thread = None;
        }

        processor.builder().count(
            AccountKind::ProbeInterrupted as u32,
            header.interrupted.saturating_sub(ring.interrupted),
        );
        ring.interrupted = ring.interrupted.max(header.interrupted);

        let (span, mut overwritten) = probes::copy_span(ring.tail, header);
        let mut records = std::mem::take(&mut self.buffer);
        records.clear();
        records.resize(probes::record_bytes(span.end - span.start), 0);
        let mut copied = 0;
        let base = address + abi::RING_HEADER as u64;

        for slots in probes::slots(&span, header.size) {
            let length = slots.len();
            if length == 0 {
                continue;
            }

            let Some(into) = records.get_mut(copied..copied + length) else {
                continue;
            };
            match access.read_memory(base + slots.start as u64, into) {
                Ok(read) if read == length => copied += length,
                Err(error) if gone(&error) => {
                    self.buffer = records;
                    self.gone = true;
                    return;
                }
                _ => {}
            }
        }

        // Re-read `head` after copying to detect wraparound overwrites that raced
        // with `read_memory`, discarding any leading slots the writer may have clobbered.
        let mut head = [0; 8];
        let moved = access
            .read_memory(address + 64, &mut head)
            .map_or(header.head, |_| u64::from_le_bytes(head));
        let first = probes::first_whole(moved, header.size).max(span.start);
        let skipped = first.min(span.end) - span.start;
        overwritten += skipped;
        let skip = probes::record_bytes(skipped);
        let ring = instance_mut(&mut self.instances, index)
            .rings
            .entry(address)
            .or_default();
        ring.tail = span.end;
        ring.before |= overwritten > 0;

        if copied < records.len() {
            processor
                .builder()
                .count(AccountKind::ProbeMalformed as u32, 1);
        } else {
            processor
                .builder()
                .count(AccountKind::ProbeOverwritten as u32, overwritten);
            self.decoder.clear();
            self.decoder.decode(records.get(skip..).unwrap_or_default());
            self.apply(processor, index, address, header);
        }

        self.buffer = records;
        if header.state == abi::RING_RETIRED {
            let _ = access.write_memory(address + 12, &abi::RING_FREE.to_le_bytes());
            if let Some(ring) = instance_mut(&mut self.instances, index)
                .rings
                .get_mut(&address)
            {
                if let Some((_, thread)) = ring.thread.take() {
                    processor.probe_thread_ended(thread);
                }
                ring.before = false;
            }
        }
    }

    fn apply(&mut self, processor: &mut Processor, index: usize, address: u64, header: RingHeader) {
        let instance = self.at(index);
        if instance.defines
            && self
                .decoder
                .events
                .iter()
                .any(|decoded| !instance.sites.contains_key(&decoded.key))
        {
            self.define(processor, index);
        }

        let decoder = &mut self.decoder;
        let builder = processor.builder();
        builder.count(AccountKind::ProbeMalformed as u32, decoder.malformed);
        builder.count(AccountKind::ProbeOverwritten as u32, decoder.orphaned);
        (decoder.malformed, decoder.orphaned) = (0, 0);
        let mut unknown = 0;
        let instance = instance_mut(&mut self.instances, index);
        let ring = instance.rings.entry(address).or_default();

        for decoded in &decoder.events {
            let Some(&site) = instance.sites.get(&decoded.key) else {
                unknown += 1;
                continue;
            };

            let time = if header.clock == abi::CLOCK_TSC {
                self.anchors.monotonic(decoded.time)
            } else {
                decoded.time
            }
            .cast_signed();

            let (_, thread) = *ring.thread.get_or_insert_with(|| {
                (
                    header.thread,
                    processor.probe_thread(Pid::new(self.access.pid()), header.thread, time),
                )
            });
            if std::mem::take(&mut ring.before) {
                processor.probe_lost(thread);
            }

            processor.probe_event(
                thread,
                &Event {
                    time,
                    site,
                    kind: decoded.kind,
                    value: decoded.value,
                    text: decoder.text(decoded),
                },
            );
        }

        processor
            .builder()
            .count(AccountKind::ProbeMalformed as u32, unknown);
        processor.builder().count(
            AccountKind::ProbeEvents as u32,
            decoder.events.len() as u64 - unknown,
        );
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "indexes come from 0..len() or the last push, and no caller removes instances"
    )]
    fn at(&self, index: usize) -> &Instance {
        debug_assert!(
            index < self.instances.len(),
            "instance {index} of {}",
            self.instances.len()
        );
        &self.instances[index]
    }
}

#[cfg_attr(
    not(debug_assertions),
    expect(
        unused_variables,
        reason = "module and problem are only logged via debug-only record! macro"
    )
)]
fn note_malformed_probe(processor: &mut Processor, module: u32, problem: impl std::fmt::Display) {
    record!("probes: module {module}: {problem}");
    processor
        .builder()
        .count(AccountKind::ProbeMalformed as u32, 1);
}

#[expect(
    clippy::indexing_slicing,
    reason = "indexes come from 0..len() or the last push, and no caller removes instances"
)]
fn instance_mut(instances: &mut [Instance], index: usize) -> &mut Instance {
    debug_assert!(
        index < instances.len(),
        "instance {index} of {}",
        instances.len()
    );
    &mut instances[index]
}

fn filled(bytes: &[u8], read: usize) -> &[u8] {
    bytes.get(..read).unwrap_or_default()
}

struct Gone;

const EXITED: &str = "exited before microscope read its instrumentation";
const EXECUTED: &str = "executed another program before microscope read its instrumentation";

fn gone(error: &std::io::Error) -> bool {
    crate::backend::is_esrch(error)
}

fn monotonic() -> u64 {
    crate::backend::monotonic_ns()
}

#[cfg(test)]
#[path = "collector_tests.rs"]
mod tests;
