//! Loaded BPF object lifecycle, map state, ring buffers, and RCU-fenced session resets.

use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::AsFd as _;

use aya::maps::{
    Array, ArrayOfMaps, HashMap, MapData, PerCpuArray, PerCpuHashMap, PerCpuValues, ProgramArray,
    RingBuf,
};
use aya::programs::{BtfTracePoint, FEntry, FExit, Iter, KProbe, RawTracePoint};
use aya::{Btf, Ebpf, EbpfLoader};
use aya_obj::btf::BtfKind;

use crate::backend::linux::bpf::uninterrupted;
use zerocopy::{FromBytes as _, IntoBytes as _};

use super::super::super::bpf::sampler::{self, GoLayouts, PythonLayouts, V8Layouts};
use super::super::ptrace::{TraceOptions, monotonic};
use super::abi::{
    BpfOptions, Bytes, CALL_STACK_LOST, CAPPED_BYTES, CAPPED_ELEMENTS, CONFIG_BYTES,
    CONFIG_GENERATION, CONFIG_STACK_COPY, CONFIG_STACKS, CONFIG_STREAM, DEFAULT_RING, DIRTY_BYTES,
    ERRNO_KEY_BYTES, RawCallSpec, RawConfig, RawDirtyHalf, RawErrnoKey, RawInFlightRecord,
    RawStatKey, RawStatValue, SAMPLED_EVERY, SLOTS, SMALLEST_RING, SPEC_BYTES, STACK_COPY_RING,
    STAT_BYTES, STAT_KEY_BYTES, Shed, abi_of, call_of, call_spec, per_call,
};
use super::decode::{CALL_EVENT_FLAGS, fold, lost_stack};
use super::probe::{Attachment, BpfError, Probe, attachment, fdinfo, has_x32};
use crate::syscalls::captures::Limits;
use crate::syscalls::filter::CallSet;
use crate::syscalls::stats::Folded;
use crate::syscalls::{EventFlags, InFlight, Outcome, Pid, SyscallEvent, SyscallId, Tid};

pub(super) static OBJECT: &[u8] =
    aya::include_bytes_aligned!(concat!(env!("OUT_DIR"), "/syscalls.bpf.o"));

const RAW_PROGRAMS: [(&str, &str); 3] = [
    ("sys_enter", "sys_enter"),
    ("sys_exit", "sys_exit"),
    ("signal_deliver", "signal_deliver"),
];

const BTF_PROGRAMS: [(&str, &str); 2] = [
    ("process_fork", "sched_process_fork"),
    ("process_exec", "sched_process_exec"),
];

const TAIL_WALK_STACK: u32 = 0;
const TAIL_EXIT_FINISH: u32 = 1;

pub(super) const PID_LIMIT: u32 = 1 << 22;

fn format_error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut out = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if !out.contains(&text) {
            out.push_str(": ");
            out.push_str(&text);
        }
        source = cause.source();
    }
    out
}

fn load_error(error: impl std::error::Error + 'static) -> BpfError {
    BpfError::Load(format_error_chain(&error))
}

fn load_error_in(context: &str, error: impl std::error::Error + 'static) -> BpfError {
    BpfError::Load(format!("{context}: {}", format_error_chain(&error)))
}

fn missing(name: &str) -> BpfError {
    BpfError::Load(format!("the BPF object has no {name}"))
}

fn load_object(btf: &Btf, rows: u32) -> Result<Ebpf, BpfError> {
    let cpus = u32::try_from(aya::util::nr_cpus().map_err(|(_, error)| load_error(error))?)
        .unwrap_or(u32::MAX);
    let faults = u32::from(std::env::var_os("MICROSCOPE_BPF_FAULTS").is_some());
    EbpfLoader::new()
        .btf(Some(btf))
        .map_max_entries("EVENTS", cpus)
        .map_max_entries("STATS", rows * 2)
        .override_global(
            "loop_helper",
            &crate::backend::linux::bpf::loop_helper(),
            true,
        )
        .override_global("enable_faults", &faults, true)
        .allow_unsupported_maps()
        .load(OBJECT)
        .map_err(load_error)
}

pub(super) fn desired_ring_bytes(engine: BpfOptions) -> u32 {
    let mut bytes = if engine.count_only {
        SMALLEST_RING
    } else if engine.stack_copy {
        STACK_COPY_RING
    } else {
        DEFAULT_RING
    };
    if let Some(cap) = engine.max_ring_bytes {
        let cap_pow2 = if cap == 0 {
            SMALLEST_RING
        } else {
            (1_u32 << (u32::BITS - 1 - cap.leading_zeros())).max(SMALLEST_RING)
        };
        bytes = bytes.min(cap_pow2);
    }
    bytes
}

fn rings(
    ebpf: &mut Ebpf,
    engine: BpfOptions,
) -> Result<(Vec<RingBuf<MapData>>, u32, u32), BpfError> {
    let mut events: ArrayOfMaps<&mut MapData, MapData> =
        ArrayOfMaps::try_from(ebpf.map_mut("EVENTS").ok_or_else(|| missing("EVENTS"))?)
            .map_err(load_error)?;
    let cpus = aya::util::nr_cpus().map_err(|(_, error)| load_error(error))?;
    let requested = desired_ring_bytes(engine);
    let mut bytes = requested;

    'sizes: loop {
        let mut rings = Vec::with_capacity(cpus);
        for cpu in (0_u32..).take(cpus) {
            let ring = aya_obj::Map::new_from_params(
                aya_obj::generated::bpf_map_type::BPF_MAP_TYPE_RINGBUF as u32,
                0,
                0,
                bytes,
                0,
            );
            let ring = match MapData::create(ring, &format!("EVENTS_{cpu}"), None) {
                Ok(ring) => ring,
                Err(aya::maps::MapError::CreateError { io_error, .. })
                    if bytes > SMALLEST_RING
                        && io_error.raw_os_error() == Some(nix::libc::ENOMEM) =>
                {
                    record!("syscalls bpf: no memory for rings of {bytes} bytes");
                    bytes /= 2;
                    continue 'sizes;
                }
                Err(error) => return Err(load_error(error)),
            };

            events.set(cpu, &ring, 0).map_err(load_error)?;
            rings.push(RingBuf::try_from(aya::maps::Map::RingBuf(ring)).map_err(load_error)?);
        }

        return Ok((rings, bytes, requested));
    }
}

pub(super) struct Targets(Array<MapData, u64>);

impl Targets {
    pub(super) const fn valid_pid(process: u32) -> bool {
        process > 0 && process < PID_LIMIT
    }

    fn word(&self, process: u32) -> Option<u64> {
        Self::valid_pid(process).then(|| self.0.get(&(process / 64), 0).unwrap_or(0))
    }

    pub(super) fn holds(&self, process: u32) -> bool {
        self.word(process)
            .is_some_and(|word| (word >> (process % 64)) & 1 == 1)
    }

    pub(super) fn add(&mut self, process: u32) -> Result<(), BpfError> {
        let Some(word) = self.word(process) else {
            return Err(BpfError::NoProcess(process));
        };
        self.0
            .set(process / 64, word | (1_u64 << (process % 64)), 0)
            .map_err(load_error)
    }

    pub(super) fn clear_many(&mut self, processes: &BTreeSet<u32>) -> Result<(), BpfError> {
        let mut masks: BTreeMap<u32, u64> = BTreeMap::new();
        for &process in processes {
            if Self::valid_pid(process) {
                *masks.entry(process / 64).or_insert(0) |= 1_u64 << (process % 64);
            }
        }
        for (word_index, mask) in masks {
            let word = self.0.get(&word_index, 0).unwrap_or(0);
            let cleared = word & !mask;
            if cleared != word {
                self.0.set(word_index, cleared, 0).map_err(load_error)?;
            }
        }
        Ok(())
    }
}

pub(super) struct Loaded {
    ebpf: Ebpf,
    pub(super) targets: Targets,
    _tail_calls: ProgramArray<MapData>,

    pub(super) rings: Vec<RingBuf<MapData>>,
    pub(super) layouts: Option<PythonLayouts>,
    pub(super) v8_layouts: Option<V8Layouts>,
    pub(super) go_layouts: Option<GoLayouts>,

    slots: Vec<(u32, SyscallId)>,
    rows: Vec<SyscallId>,
    pub(super) traced_calls: CallSet,
    pub(super) stack_copy: bool,
    pub(super) ring_bytes: u32,
    pub(super) requested_ring_bytes: u32,

    fence: (
        ArrayOfMaps<MapData, Array<MapData, u32>>,
        Array<MapData, u32>,
    ),

    unexeced: Array<MapData, u32>,

    generation: u32,
    pub(super) session: u32,
    pub(super) attachment: Attachment,

    pub(super) base: RawConfig,
    specs: Vec<(u32, RawCallSpec)>,
    pub(super) shedding: Shed,

    runs: u64,
    flushed_runs: u64,
    estimated: u64,
}

impl Loaded {
    #[expect(
        clippy::too_many_lines,
        reason = "loads BPF object, rings, maps, tail calls, and attachment handles together"
    )]
    pub(super) fn load(
        options: &TraceOptions,
        engine: BpfOptions,
        launch: bool,
    ) -> Result<Self, BpfError> {
        let _span = crate::span!("syscalls bpf load");
        let all = options.calls.is_all();
        let chosen: Vec<(u32, SyscallId)> = (0..SLOTS)
            .filter_map(|slot| Some((slot, call_of(slot)?)))
            .filter(|&(_, call)| all || options.calls.contains(call))
            .collect();
        let rows = u32::try_from(chosen.len().max(1)).unwrap_or(u32::MAX);
        let btf = Btf::from_sys_fs().map_err(load_error)?;
        let calls: Vec<SyscallId> = chosen.iter().map(|&(_, call)| call).collect();
        let has = |name: &str| btf.id_by_type_name_kind(name, BtfKind::Func).is_ok();
        if !has("do_notify_parent") {
            return Err(BpfError::Unavailable(
                "the kernel's BTF has no do_notify_parent hook for complete process exits".into(),
            ));
        }
        let attachment = attachment(all, &calls, || has_x32(&has), &has);
        let terminal: BTreeSet<_> = calls
            .iter()
            .filter(|call| matches!(call.name(), Some("exit" | "exit_group")))
            .filter_map(|&call| call.kernel_function())
            .filter(|function| !function.starts_with("__ia32_") || has(function))
            .collect();
        record!(
            "syscalls bpf: attach {} ({}): {:?}",
            attachment.name(),
            attachment.reason,
            attachment.functions
        );

        let mut ebpf = load_object(&btf, rows)?;
        let (rings, ring_bytes, requested_ring_bytes) = rings(&mut ebpf, engine)?;
        let mut specs = Vec::with_capacity(chosen.len());
        let session = 1;
        let base;
        {
            let mut calls_map: Array<_, Bytes<SPEC_BYTES>> =
                Array::try_from(ebpf.map_mut("CALLS").ok_or_else(|| missing("CALLS"))?)
                    .map_err(load_error)?;
            for (row, &(slot, call)) in chosen.iter().enumerate() {
                let mut spec = call_spec(call, options);
                spec.stat = u16::try_from(row).unwrap_or(u16::MAX);
                specs.push((slot, spec));
                let mut value = [0; SPEC_BYTES];
                value.copy_from_slice(spec.as_bytes());
                calls_map.set(slot, value, 0).map_err(load_error)?;
            }
        }
        {
            let mut config: Array<_, Bytes<CONFIG_BYTES>> =
                Array::try_from(ebpf.map_mut("CONFIG").ok_or_else(|| missing("CONFIG"))?)
                    .map_err(load_error)?;
            let raw = RawConfig::new(options, engine, launch, rows, session, ring_bytes);
            base = raw;
            let mut value = [0; CONFIG_BYTES];
            value.copy_from_slice(raw.as_bytes());
            config.set(0, value, 0).map_err(load_error)?;
        }

        let tail_calls = {
            let _span = crate::span!("syscalls bpf attach");
            attach(&mut ebpf, &btf, &attachment, &terminal)?
        };

        let targets = Targets(
            Array::try_from(ebpf.take_map("TARGETS").ok_or_else(|| missing("TARGETS"))?)
                .map_err(load_error)?,
        );
        let fence = (
            ArrayOfMaps::try_from(ebpf.take_map("FENCE").ok_or_else(|| missing("FENCE"))?)
                .map_err(load_error)?,
            Array::try_from(
                ebpf.take_map("FENCE_TOKEN")
                    .ok_or_else(|| missing("FENCE_TOKEN"))?,
            )
            .map_err(load_error)?,
        );
        let unexeced = Array::try_from(
            ebpf.take_map("UNEXECED")
                .ok_or_else(|| missing("UNEXECED"))?,
        )
        .map_err(load_error)?;
        let (layouts, v8_layouts, go_layouts) = if sampler::check_namespace().is_ok() {
            (
                Some(PythonLayouts::take(&mut ebpf).map_err(load_error)?),
                Some(V8Layouts::take(&mut ebpf).map_err(load_error)?),
                Some(GoLayouts::take(&mut ebpf).map_err(load_error)?),
            )
        } else {
            (None, None, None)
        };
        record!("syscalls bpf: loaded and attached");

        Ok(Self {
            ebpf,
            targets,
            _tail_calls: tail_calls,
            rings,
            layouts,
            v8_layouts,
            go_layouts,
            slots: chosen,
            rows: calls,
            traced_calls: options.calls.clone(),
            stack_copy: engine.stack_copy,
            ring_bytes,
            requested_ring_bytes,
            fence,
            unexeced,
            generation: 0,
            session,
            attachment,
            base,
            specs,
            shedding: Shed::default(),
            runs: 0,
            flushed_runs: 0,
            estimated: 0,
        })
    }

    pub(super) fn reconfigure(
        &mut self,
        options: &TraceOptions,
        engine: BpfOptions,
        launch: bool,
    ) -> Result<(), BpfError> {
        let rows = u32::try_from(self.rows.len().max(1)).unwrap_or(u32::MAX);
        self.session = self.session.wrapping_add(1).max(1);
        let mut raw = RawConfig::new(options, engine, launch, rows, self.session, self.ring_bytes);
        if self.generation == 1 {
            raw.flags |= CONFIG_GENERATION;
        }
        {
            let mut calls_map: Array<_, Bytes<SPEC_BYTES>> =
                Array::try_from(self.ebpf.map_mut("CALLS").ok_or_else(|| missing("CALLS"))?)
                    .map_err(load_error)?;
            self.specs.clear();
            for (row, &(slot, call)) in self.slots.iter().enumerate() {
                let mut spec = call_spec(call, options);
                spec.stat = u16::try_from(row).unwrap_or(u16::MAX);
                self.specs.push((slot, spec));
                let mut value = [0; SPEC_BYTES];
                value.copy_from_slice(spec.as_bytes());
                calls_map.set(slot, value, 0).map_err(load_error)?;
            }
        }
        {
            let mut config: Array<_, Bytes<CONFIG_BYTES>> = Array::try_from(
                self.ebpf
                    .map_mut("CONFIG")
                    .ok_or_else(|| missing("CONFIG"))?,
            )
            .map_err(load_error)?;
            let mut value = [0; CONFIG_BYTES];
            value.copy_from_slice(raw.as_bytes());
            config.set(0, value, 0).map_err(load_error)?;
        }

        self.base = raw;
        self.shedding = Shed::default();
        self.runs = self.runs();
        self.estimated = 0;
        Ok(())
    }

    pub(super) fn activate(&mut self, single_tgid: u32) -> Result<(), BpfError> {
        self.base.active = 1;
        self.base.single_tgid = single_tgid;
        self.configure(|config| {
            config.active = 1;
            config.single_tgid = single_tgid;
        })
    }

    pub(super) fn reset(
        &mut self,
        traced: &BTreeSet<u32>,
        laid_out: &BTreeSet<Pid>,
    ) -> Result<(), BpfError> {
        // Deactivate probes and advance `session` before fencing so no in-flight or new hook
        // writes into maps while we clear state, and `KEPT` / `EXAMPLES` invalidate in O(1).
        self.session = self.session.wrapping_add(1).max(1);
        self.base.active = 0;
        self.base.single_tgid = 0;
        self.base.session = self.session;
        let next_session = self.session;
        self.configure(|config| {
            config.active = 0;
            config.single_tgid = 0;
            config.session = next_session;
        })?;
        let _ = self.unexeced.set(0, 0, 0);
        self.targets.clear_many(traced)?;
        let (fence, token) = &mut self.fence;
        fence.set(0, token, 0).map_err(load_error)?;

        for ring in &mut self.rings {
            while ring.next().is_some() {}
        }

        for &pid in laid_out {
            if let Some(layouts) = &mut self.layouts {
                layouts.forget(pid.get());
            }
            if let Some(layouts) = &mut self.v8_layouts {
                layouts.forget(pid.get());
            }
            if let Some(layouts) = &mut self.go_layouts {
                layouts.forget(pid.get());
            }
        }

        self.clear_dirty_stats(0)?;
        self.clear_dirty_stats(1)?;

        if let Some(map) = self.ebpf.map_mut("THREAD_STATS") {
            let mut threads = HashMap::<_, Bytes<STAT_KEY_BYTES>, Bytes<STAT_BYTES>>::try_from(map)
                .map_err(load_error)?;
            let keys: Vec<_> = threads.keys().flatten().collect();
            for key in keys {
                let _ = threads.remove(&key);
            }
        }

        if let Some(map) = self.ebpf.map_mut("ERRNOS") {
            let mut errnos = PerCpuHashMap::<_, Bytes<ERRNO_KEY_BYTES>, u64>::try_from(map)
                .map_err(load_error)?;
            let keys: Vec<_> = errnos.keys().flatten().collect();
            for key in keys {
                let _ = errnos.remove(&key);
            }
        }

        self.flushed_runs = self.runs();
        Ok(())
    }

    fn dirty_rows(&self, half: u32) -> Vec<u32> {
        let rows = u32::try_from(self.rows.len().max(1)).unwrap_or(u32::MAX);
        let Some(dirty) = self
            .ebpf
            .map("DIRTY_STATS")
            .and_then(|map| Array::<_, Bytes<DIRTY_BYTES>>::try_from(map).ok())
            .and_then(|map| map.get(&half, 0).ok())
            .and_then(|bytes| RawDirtyHalf::read_from_bytes(&bytes).ok())
        else {
            return (0..rows).collect();
        };

        let mut touched = Vec::new();
        for (word_idx, &word) in dirty.words.iter().enumerate() {
            if word == 0 {
                continue;
            }
            let base = u32::try_from(word_idx * 64).unwrap_or(u32::MAX);
            let mut bits = word;
            while bits != 0 {
                let bit = bits.trailing_zeros();
                let row = base + bit;
                if row < rows {
                    touched.push(row);
                }
                bits &= bits - 1;
            }
        }
        touched
    }

    fn clear_dirty_rows(&mut self, half: u32, rows_to_zero: &[u32]) -> Result<(), BpfError> {
        if rows_to_zero.is_empty() {
            return Ok(());
        }
        let rows = u32::try_from(self.rows.len().max(1)).unwrap_or(u32::MAX);
        if let Some(map) = self.ebpf.map_mut("STATS") {
            let mut stats =
                PerCpuArray::<_, Bytes<STAT_BYTES>>::try_from(map).map_err(load_error)?;
            let cpus = aya::util::nr_cpus().map_err(|(_, error)| load_error(error))?;
            for &row in rows_to_zero {
                let zeros =
                    PerCpuValues::try_from(vec![[0; STAT_BYTES]; cpus]).map_err(load_error)?;
                stats.set(half * rows + row, zeros, 0).map_err(load_error)?;
            }
        }
        if let Some(map) = self.ebpf.map_mut("DIRTY_STATS") {
            let mut dirty = Array::<_, Bytes<DIRTY_BYTES>>::try_from(map).map_err(load_error)?;
            dirty.set(half, [0; DIRTY_BYTES], 0).map_err(load_error)?;
        }
        Ok(())
    }

    fn clear_dirty_stats(&mut self, half: u32) -> Result<(), BpfError> {
        let touched = self.dirty_rows(half);
        self.clear_dirty_rows(half, &touched)
    }

    fn configure(&mut self, change: impl FnOnce(&mut RawConfig)) -> Result<(), BpfError> {
        let mut config: Array<_, Bytes<CONFIG_BYTES>> = Array::try_from(
            self.ebpf
                .map_mut("CONFIG")
                .ok_or_else(|| missing("CONFIG"))?,
        )
        .map_err(load_error)?;
        let mut raw = RawConfig::read_from_bytes(&config.get(&0, 0).map_err(load_error)?)
            .map_err(|_| BpfError::Load("the CONFIG map's value has another size".into()))?;
        change(&mut raw);
        let mut value = [0; CONFIG_BYTES];
        value.copy_from_slice(raw.as_bytes());
        config.set(0, value, 0).map_err(load_error)
    }

    pub(super) fn shed(&mut self, shed: Shed) -> Result<(), BpfError> {
        record!("syscalls bpf: shed {shed:?}");
        let base = self.base;
        self.configure(|config| {
            let mut flags = base.flags | (config.flags & CONFIG_GENERATION);
            if shed.has(Shed::STACKS) {
                flags &= !(CONFIG_STACKS | CONFIG_STACK_COPY);
            }

            if shed.has(Shed::STREAM) {
                flags &= !CONFIG_STREAM;
            }

            *config = RawConfig {
                flags,
                sample: if shed.has(Shed::SAMPLED) {
                    SAMPLED_EVERY
                } else {
                    0
                },
                elements: if shed.has(Shed::STRINGS) {
                    base.elements.min(CAPPED_ELEMENTS)
                } else {
                    base.elements
                },
                active: config.active,
                single_tgid: config.single_tgid,
                ..base
            };
        })?;

        if shed.has(Shed::STRINGS) != self.shedding.has(Shed::STRINGS) {
            let mut calls: Array<_, Bytes<SPEC_BYTES>> =
                Array::try_from(self.ebpf.map_mut("CALLS").ok_or_else(|| missing("CALLS"))?)
                    .map_err(load_error)?;
            for &(slot, base) in &self.specs {
                let mut spec = base;
                if shed.has(Shed::STRINGS) {
                    for arg in &mut spec.args {
                        if matches!(arg.kind, 2 | 3 | 5 | 6) {
                            arg.limit = arg.limit.min(CAPPED_BYTES);
                        }
                    }
                }

                let mut value = [0; SPEC_BYTES];
                value.copy_from_slice(spec.as_bytes());
                calls.set(slot, value, 0).map_err(load_error)?;
            }
        }

        self.shedding = shed;
        Ok(())
    }

    pub(super) fn runs(&self) -> u64 {
        self.ebpf
            .map("RUNS")
            .and_then(|map| PerCpuArray::<_, u64>::try_from(map).ok())
            .and_then(|runs| runs.get(&0, 0).ok())
            .map_or(0, |values| values.iter().sum())
    }

    pub(super) const fn kernel_cost(&mut self, runs: u64) -> u64 {
        self.estimated += runs.saturating_sub(self.runs) * per_call(self.base.flags, self.shedding);
        self.runs = runs;
        self.estimated
    }

    pub(super) fn target(&mut self, process: u32) -> Result<(), BpfError> {
        record!("syscalls bpf: trace {process}");
        self.targets.add(process)
    }

    pub(super) fn target_from_exec(&mut self, process: u32) -> Result<(), BpfError> {
        if !Targets::valid_pid(process) {
            return Err(BpfError::NoProcess(process));
        }
        self.unexeced.set(0, process, 0).map_err(load_error)?;
        self.target(process)
    }

    pub(super) fn also_target(&mut self, process: u32) -> Result<(), BpfError> {
        record!("syscalls bpf: also trace {process}");
        self.targets.add(process)
    }

    pub(super) fn in_flight(&mut self, after: u64) -> Vec<InFlight> {
        self.in_flight_stacked(after)
            .into_iter()
            .map(|(call, _, _)| call)
            .collect()
    }

    fn in_flight_stacked(&mut self, after: u64) -> Vec<(InFlight, bool, u8)> {
        let listed = match self.list_in_flight() {
            Ok(listed) => listed,
            #[cfg_attr(
                not(debug_assertions),
                expect(
                    unused_variables,
                    reason = "error is only logged via debug-only record! macro"
                )
            )]
            Err(error) => {
                record!("syscalls bpf: the in-flight scan failed: {error}");
                Vec::new()
            }
        };

        let now = monotonic();
        let mut calls: Vec<(InFlight, bool, u8)> = listed
            .as_chunks::<{ size_of::<RawInFlightRecord>() }>()
            .0
            .iter()
            .filter_map(|bytes| {
                let record = RawInFlightRecord::read_from_bytes(bytes).ok()?;
                let entry = record.entry;
                if entry.session != self.session {
                    return None;
                }
                let call = InFlight {
                    thread: Tid::new(record.tid),
                    process: Pid::new(entry.tgid),
                    call: SyscallId::new(abi_of(entry.abi)?, entry.nr),
                    args: entry.args,
                    entered: entry.entered,
                };
                let pending_stack = entry.stacked != 0 && (entry.flags & CALL_STACK_LOST == 0);
                (now.saturating_sub(entry.entered) >= after).then_some((
                    call,
                    pending_stack,
                    entry.flags,
                ))
            })
            .collect();
        calls.sort_by_key(|(call, _, _)| (call.entered, call.thread));

        calls
    }

    fn list_in_flight(&mut self) -> Result<Vec<u8>, BpfError> {
        use std::io::Read as _;
        let program: &mut Iter = self
            .ebpf
            .program_mut("in_flight")
            .ok_or_else(|| missing("in_flight"))?
            .try_into()
            .map_err(load_error)?;
        let link = program.attach().map_err(load_error)?;
        let link = program.take_link(link).map_err(load_error)?;
        let mut file = link.into_file().map_err(load_error)?;
        let mut listed = Vec::new();
        file.read_to_end(&mut listed).map_err(load_error)?;

        Ok(listed)
    }

    pub(super) fn unfinished(&mut self) -> Vec<(SyscallEvent, bool)> {
        self.in_flight_stacked(0)
            .into_iter()
            .map(|(call, stacked, flags)| {
                (
                    SyscallEvent {
                        thread: call.thread,
                        process: call.process,
                        call: call.call,
                        args: call.args,
                        captured: Vec::new(),
                        outcome: Outcome::Unfinished,
                        entered: Some(call.entered),
                        exited: None,
                        stack: (flags & CALL_STACK_LOST != 0).then(lost_stack),
                        flags: EventFlags(flags & CALL_EVENT_FLAGS),
                    },
                    stacked,
                )
            })
            .collect()
    }

    pub(super) fn lost(&self) -> [u64; 5] {
        let mut lost = [0; 5];
        if let Some(map) = self.ebpf.map("LOST")
            && let Ok(counts) = PerCpuArray::<_, u64>::try_from(map)
        {
            for (index, count) in (0..4).zip(&mut lost) {
                *count = counts
                    .get(&index, 0)
                    .map_or(0, |values| values.iter().sum());
            }
        }

        lost[4] = self.fdinfo_sum("recursion_misses:", |_| true);
        lost
    }

    fn fdinfo_sum(&self, field: &str, chosen: impl Fn(&str) -> bool) -> u64 {
        self.ebpf
            .programs()
            .filter(|(name, _)| chosen(name))
            .filter_map(|(_, program)| fdinfo(program.fd().ok()?.as_fd(), field))
            .sum()
    }

    fn verified(&self) -> Vec<(String, u64)> {
        self.ebpf
            .programs()
            .filter_map(|(name, program)| {
                let verified = fdinfo(program.fd().ok()?.as_fd(), "verified_insns:")?;
                Some((name.to_owned(), verified))
            })
            .collect()
    }

    pub(super) fn counted(&self, process: Pid) -> Folded {
        self.half(self.generation, process).0
    }

    pub(super) fn take_counted(&mut self, process: Pid) -> Result<Folded, BpfError> {
        let current_runs = self.runs();
        if current_runs == self.flushed_runs {
            return Ok(Folded::default());
        }
        let old = self.generation;
        self.configure(|config| config.flags ^= CONFIG_GENERATION)?;
        self.generation ^= 1;
        let (fence, token) = &mut self.fence;
        fence.set(0, token, 0).map_err(load_error)?;
        let (folded, touched_rows) = self.half(old, process);
        self.flushed_runs = current_runs;
        self.clear_dirty_rows(old, &touched_rows)?;

        let rows = u32::try_from(self.rows.len().max(1)).unwrap_or(u32::MAX);
        if let Some(map) = self.ebpf.map_mut("THREAD_STATS") {
            let mut threads = HashMap::<_, Bytes<STAT_KEY_BYTES>, Bytes<STAT_BYTES>>::try_from(map)
                .map_err(load_error)?;
            let keys: Vec<_> = threads
                .keys()
                .flatten()
                .filter(|key| {
                    RawStatKey::read_from_bytes(key).is_ok_and(|key| key.row / rows == old)
                })
                .collect();
            for key in keys {
                let _ = threads.remove(&key);
            }
        }

        if let Some(map) = self.ebpf.map_mut("ERRNOS") {
            let mut errnos = PerCpuHashMap::<_, Bytes<ERRNO_KEY_BYTES>, u64>::try_from(map)
                .map_err(load_error)?;
            let keys: Vec<_> = errnos
                .keys()
                .flatten()
                .filter(|key| {
                    RawErrnoKey::read_from_bytes(key).is_ok_and(|key| key.slot >> 31 == old)
                })
                .collect();
            for key in keys {
                let _ = errnos.remove(&key);
            }
        }

        Ok(folded)
    }

    fn half(&self, half: u32, process: Pid) -> (Folded, Vec<u32>) {
        let rows = u32::try_from(self.rows.len().max(1)).unwrap_or(u32::MAX);
        let mut stats = Vec::new();
        let touched_rows = self.dirty_rows(half);
        if let Some(map) = self.ebpf.map("THREAD_STATS")
            && let Ok(map) = HashMap::<_, Bytes<STAT_KEY_BYTES>, Bytes<STAT_BYTES>>::try_from(map)
        {
            for (key, value) in map.iter().flatten() {
                let (Ok(key), Ok(value)) = (
                    RawStatKey::read_from_bytes(&key),
                    RawStatValue::read_from_bytes(&value),
                ) else {
                    continue;
                };

                let call = key
                    .row
                    .checked_sub(half * rows)
                    .filter(|&row| row < rows)
                    .and_then(|row| self.rows.get(row as usize));
                if let Some(&call) = call {
                    stats.push((key.tgid, key.tid, call, value));
                }
            }
        }

        if !touched_rows.is_empty()
            && let Some(map) = self.ebpf.map("STATS")
            && let Ok(map) = PerCpuArray::<_, Bytes<STAT_BYTES>>::try_from(map)
        {
            for &row in &touched_rows {
                let Some(&call) = self.rows.get(row as usize) else {
                    continue;
                };
                let Ok(values) = map.get(&(half * rows + row), 0) else {
                    continue;
                };
                for value in values.iter() {
                    if let Ok(value) = RawStatValue::read_from_bytes(value)
                        && value.calls > 0
                    {
                        stats.push((0, 0, call, value));
                    }
                }
            }
        }

        let errnos = self
            .ebpf
            .map("ERRNOS")
            .and_then(|map| PerCpuHashMap::<_, Bytes<ERRNO_KEY_BYTES>, u64>::try_from(map).ok())
            .map(|map| {
                map.iter()
                    .flatten()
                    .filter_map(|(key, values)| {
                        let mut key = RawErrnoKey::read_from_bytes(&key).ok()?;
                        (key.slot >> 31 == half).then_some(())?;
                        key.slot &= !(1 << 31);
                        Some((key, values.iter().sum::<u64>()))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        (fold(process, stats, errnos), touched_rows)
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "populates tail-call array and attaches raw_tp, tp_btf, kprobe, fentry, and iter hooks"
)]
fn attach(
    ebpf: &mut Ebpf,
    btf: &Btf,
    attachment: &Attachment,
    terminal: &BTreeSet<String>,
) -> Result<ProgramArray<MapData>, BpfError> {
    let mut tail_calls = ProgramArray::try_from(
        ebpf.take_map("TAIL_CALLS")
            .ok_or_else(|| missing("TAIL_CALLS"))?,
    )
    .map_err(load_error)?;

    {
        let walk: &mut RawTracePoint = ebpf
            .program_mut("walk_stack")
            .ok_or_else(|| missing("walk_stack"))?
            .try_into()
            .map_err(load_error)?;
        uninterrupted(|| walk.load()).map_err(load_error)?;
        let fd = walk.fd().map_err(load_error)?;
        tail_calls.set(TAIL_WALK_STACK, fd, 0).map_err(load_error)?;
    }

    if attachment.functions.is_empty() {
        let finish: &mut RawTracePoint = ebpf
            .program_mut("exit_finish")
            .ok_or_else(|| missing("exit_finish"))?
            .try_into()
            .map_err(load_error)?;
        uninterrupted(|| finish.load()).map_err(load_error)?;
        let fd = finish.fd().map_err(load_error)?;
        tail_calls
            .set(TAIL_EXIT_FINISH, fd, 0)
            .map_err(load_error)?;
    }

    for (name, tracepoint) in RAW_PROGRAMS {
        if !attachment.functions.is_empty() && matches!(name, "sys_enter" | "sys_exit") {
            continue;
        }

        let program: &mut RawTracePoint = ebpf
            .program_mut(name)
            .ok_or_else(|| missing(name))?
            .try_into()
            .map_err(load_error)?;
        program
            .load()
            .map_err(|error| load_error_in(&format!("loading raw_tp/{tracepoint}"), error))?;
        program
            .attach(tracepoint)
            .map_err(|error| load_error_in(&format!("attaching raw_tp/{tracepoint}"), error))?;
    }

    for (name, tracepoint) in BTF_PROGRAMS {
        let program: &mut BtfTracePoint = ebpf
            .program_mut(name)
            .ok_or_else(|| missing(name))?
            .try_into()
            .map_err(load_error)?;
        uninterrupted(|| program.load(tracepoint, btf))
            .map_err(|error| load_error_in(&format!("loading tp_btf/{tracepoint}"), error))?;
        program
            .attach()
            .map_err(|error| load_error_in(&format!("attaching tp_btf/{tracepoint}"), error))?;
    }

    let exit: &mut KProbe = ebpf
        .program_mut("process_exit")
        .ok_or_else(|| missing("process_exit"))?
        .try_into()
        .map_err(load_error)?;
    exit.load()
        .map_err(|error| load_error_in("loading kprobe/do_exit", error))?;
    exit.attach("do_exit", 0)
        .map_err(|error| load_error_in("attaching kprobe/do_exit", error))?;

    if !terminal.is_empty() {
        let enter: &mut KProbe = ebpf
            .program_mut("terminal_enter")
            .ok_or_else(|| missing("terminal_enter"))?
            .try_into()
            .map_err(load_error)?;
        enter
            .load()
            .map_err(|error| load_error_in("loading kprobe/terminal_enter", error))?;
        for function in terminal {
            enter
                .attach(function, 0)
                .map_err(|error| load_error_in(&format!("attaching kprobe/{function}"), error))?;
        }
    }

    let end: &mut FEntry = ebpf
        .program_mut("process_end")
        .ok_or_else(|| missing("process_end"))?
        .try_into()
        .map_err(load_error)?;
    uninterrupted(|| end.load("do_notify_parent", btf))
        .map_err(|error| load_error_in("loading fentry/do_notify_parent", error))?;
    end.attach()
        .map_err(|error| load_error_in("attaching fentry/do_notify_parent", error))?;

    for (slot, function) in attachment.functions.iter().enumerate() {
        if terminal.contains(function) {
            continue;
        }
        let enter = format!("enter_{slot}");
        let program: &mut FEntry = ebpf
            .program_mut(&enter)
            .ok_or_else(|| missing(&enter))?
            .try_into()
            .map_err(load_error)?;
        uninterrupted(|| program.load(function, btf))
            .map_err(|error| load_error_in(&format!("loading fentry/{function}"), error))?;
        program
            .attach()
            .map_err(|error| load_error_in(&format!("attaching fentry/{function}"), error))?;
        let exit = format!("exit_{slot}");
        let program: &mut FExit = ebpf
            .program_mut(&exit)
            .ok_or_else(|| missing(&exit))?
            .try_into()
            .map_err(load_error)?;
        uninterrupted(|| program.load(function, btf))
            .map_err(|error| load_error_in(&format!("loading fexit/{function}"), error))?;
        program
            .attach()
            .map_err(|error| load_error_in(&format!("attaching fexit/{function}"), error))?;
    }

    let iterator: &mut Iter = ebpf
        .program_mut("in_flight")
        .ok_or_else(|| missing("in_flight"))?
        .try_into()
        .map_err(load_error)?;
    uninterrupted(|| iterator.load("task", btf))
        .map_err(|error| load_error_in("loading iter/task", error))?;

    Ok(tail_calls)
}

pub fn verified_instructions(calls: CallSet) -> Result<Vec<(String, u64)>, BpfError> {
    Probe::read().check()?;
    let options = TraceOptions {
        calls,
        limits: Limits::default(),
        verbose: false,
        follow: true,
        stacks: None,
        kept_per_second: None,
    };
    let loaded = Loaded::load(&options, BpfOptions::default(), false)?;
    Ok(loaded.verified())
}
