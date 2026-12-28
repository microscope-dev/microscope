//! Tracks anonymous executable mappings, incremental `/tmp/perf-<pid>.map` reads,
//! and GDB JIT descriptors, rebuilding symbol chunks (`CHUNK`) only for address
//! ranges touched by samples.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::SystemTime;

use crate::debug_info::gdb_jit::{self, Registered};
use crate::debug_info::jitdump::{self, DebugLine, Header, HeaderParse};
use crate::debug_info::perf_map::{self, Jitted};
use crate::process_atlas::ProcessAccess;
use crate::profiler::perf_types::{MapError, ProcessIdentity};

const CODE_READ: u64 = 64 * 1024;

const MAP_READ: u64 = 16 << 20;

const CODES_READ: u64 = 64 << 20;

const OBJECTS_READ: u64 = 64 << 20;

const QUIET: u64 = 20_000_000;

const CHUNK: u64 = 1 << 18;

#[derive(Debug, Clone, Default)]
struct Range {
    end: u64,

    built: BTreeMap<u64, (u64, u64)>,
}

#[derive(Debug, Default)]
struct JitDumpFile {
    header: Option<Header>,
    offset: u64,
    read_to_end: u64,
    corrupt: bool,
}

#[derive(Debug, Clone, Copy, Default)]
enum IdentityState {
    #[default]
    Unchecked,
    Known(ProcessIdentity),
    Unavailable,
}

impl IdentityState {
    const fn get(self) -> Option<ProcessIdentity> {
        match self {
            Self::Known(id) => Some(id),
            Self::Unchecked | Self::Unavailable => None,
        }
    }
}

#[derive(Debug, Default)]
pub struct Jit {
    ranges: BTreeMap<u64, Range>,

    functions: BTreeMap<u64, Named>,

    debug_lines: BTreeMap<u64, Vec<DebugLine>>,

    read: u64,
    path: Option<String>,

    read_to_end: u64,

    identity: IdentityState,
    recorded_since: Option<SystemTime>,

    jitdumps: BTreeMap<String, JitDumpFile>,
    checked_fallback_jitdump: bool,
    jitdump_code_bytes: u64,
    from_jitdump: bool,
    scratch_addresses: Vec<u64>,

    objects: BTreeMap<u64, JitCode>,
    descriptors: Option<Vec<u64>>,

    images: BTreeMap<u64, (u64, Vec<u8>)>,
    headers: Vec<u8>,

    pub names_only: bool,

    problem: Option<String>,

    quiet: u64,
}

#[derive(Debug)]
struct Named {
    function: Jitted,
    read: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JitCode {
    pub start: u64,
    pub end: u64,

    pub path: String,
    pub bytes: Arc<[u8]>,
}

pub struct Stale {
    pub start: u64,
    pub end: u64,

    pub range: u64,
    pub path: String,
    pub functions: Vec<Jitted>,
    pub lines: Vec<DebugLine>,
    pub from_jitdump: bool,
}

#[derive(Default)]
pub struct Refreshed {
    pub stale: Vec<Stale>,
    pub objects: Vec<JitCode>,
}

impl Jit {
    pub fn mapped(&mut self, start: u64, end: u64, anonymous: bool, time: u64) {
        let overlapped: Vec<(u64, u64)> = self
            .ranges
            .range(..end)
            .rev()
            .take_while(|(_, held)| held.end > start)
            .map(|(&range, held)| (range, held.end))
            .collect();

        for (range, held) in overlapped {
            self.ranges.remove(&range);
            let remnants = [(range, start.min(held)), (end.max(range), held)];

            for (remnant, until) in remnants {
                if remnant < until {
                    self.ranges.insert(
                        remnant,
                        Range {
                            end: until,
                            ..Range::default()
                        },
                    );
                }
            }
        }

        self.functions.retain(|&function, named| {
            named.function.entry.end <= start || function >= end || named.read > time
        });
        self.debug_lines
            .retain(|&addr, _| self.functions.contains_key(&addr));

        let objects = self.objects.len();
        self.objects
            .retain(|_, object| object.end <= start || object.start >= end);
        if self.objects.len() != objects {
            self.headers.clear();
        }
        if !anonymous {
            self.descriptors = None;
        }
        self.quiet = 0;

        if anonymous {
            self.ranges.insert(
                start,
                Range {
                    end,
                    ..Range::default()
                },
            );
        }
    }

    pub const fn set_recorded_since(&mut self, since: SystemTime) {
        if self.recorded_since.is_none() {
            self.recorded_since = Some(since);
        }
    }

    pub fn identify_if_needed(&mut self, pid: u32) {
        if matches!(self.identity, IdentityState::Unchecked) && pid != u32::MAX {
            self.identity = crate::backend::jit_identify(pid)
                .map_or(IdentityState::Unavailable, IdentityState::Known);
        }
    }

    pub fn exec(&mut self) {
        *self = Self {
            read: self.read,
            path: self.path.take(),
            identity: self.identity,
            recorded_since: self.recorded_since,
            ..Self::default()
        };
    }

    pub fn register_jitdump(&mut self, path: String) {
        self.jitdumps.entry(path).or_default();
        self.quiet = 0;
    }

    pub fn note_exited(&mut self) {
        self.read_to_end = 0;
        self.quiet = 0;
        for dump in self.jitdumps.values_mut() {
            dump.read_to_end = 0;
        }
    }

    pub fn has_state(&self) -> bool {
        !self.jitdumps.is_empty()
            || !self.ranges.is_empty()
            || !self.functions.is_empty()
            || self.path.is_some()
    }

    /// Reads any trailing buffered bytes from registered `jitdump` files and
    /// `/tmp/perf-<pid>.map` after the target process has exited and flushed
    /// stdio buffers.
    pub fn drain_after_exit(&mut self, pid: u32) {
        self.note_exited();
        let now = super::session::monotonic().max(1);
        // Drain jitdumps in bounded chunks until EOF (in case > MAP_READ bytes remain).
        for _ in 0..8 {
            if !self.read_jitdumps(pid, now) {
                break;
            }
        }
        let prev = self.names_only;
        self.names_only = true;
        let _ = self.read_on_within_mode(&ProcessAccess::from_pid(pid), MAP_READ, 0, true);
        self.names_only = prev;
    }

    /// Resolves `address` against all known JIT functions and optional debug
    /// source-line entries.
    #[must_use]
    pub fn lookup(&self, address: u64) -> Option<(&str, Option<(&str, u32)>)> {
        let (&start, named) = self
            .functions
            .range(..=address)
            .next_back()
            .filter(|(_, named)| address < named.function.entry.end)?;
        let line = self.debug_lines.get(&start).and_then(|lines| {
            let idx = lines.partition_point(|entry| entry.address <= address);
            let entry = idx.checked_sub(1).and_then(|i| lines.get(i))?;
            Some((entry.file.as_ref(), entry.line))
        });
        Some((named.function.entry.name.as_ref(), line))
    }

    pub fn needs(&self, address: u64) -> bool {
        self.range(address).is_some_and(|(start, range)| {
            let (chunk, end) = self.chunk(start, range.end, address);
            let built = range
                .built
                .get(&chunk)
                .filter(|(built, _)| *built == end)
                .map(|&(_, read)| read);
            let named = self
                .functions
                .range(..=address)
                .next_back()
                .filter(|(_, named)| address < named.function.entry.end);
            match named {
                Some((_, named)) => built.is_none_or(|built| named.read > built),
                None => !self.covers(address),
            }
        })
    }

    /// Aligns a rebuild window to `CHUNK` boundaries without splitting a known
    /// function across two chunks, bounding re-indexing to the touched region.
    fn chunk(&self, start: u64, end: u64, address: u64) -> (u64, u64) {
        let cut = |boundary: u64| {
            if boundary <= start {
                return start;
            }
            if boundary >= end {
                return end;
            }
            self.functions
                .range(start..boundary)
                .next_back()
                .map_or(boundary, |(_, named)| {
                    named.function.entry.end.clamp(boundary, end)
                })
        };

        let mut lower = address & !(CHUNK - 1);
        while cut(lower) > address {
            lower -= CHUNK;
        }
        let mut upper = lower.saturating_add(CHUNK);
        while cut(upper) <= address {
            upper = upper.saturating_add(CHUNK);
        }
        (cut(lower), cut(upper))
    }

    pub fn unseen(&self, address: u64, time: u64) -> bool {
        self.range(address).is_none() && !self.covers(address) && time >= self.quiet
    }

    fn range(&self, address: u64) -> Option<(u64, &Range)> {
        self.ranges
            .range(..=address)
            .next_back()
            .filter(|(_, range)| address < range.end)
            .map(|(&start, range)| (start, range))
    }

    fn covers(&self, address: u64) -> bool {
        let function = self
            .functions
            .range(..=address)
            .next_back()
            .is_some_and(|(_, named)| address < named.function.entry.end);
        function
            || self
                .objects
                .range(..=address)
                .next_back()
                .is_some_and(|(_, object)| address < object.end)
    }

    #[cfg(test)]
    pub fn refresh(
        &mut self,
        pid: u32,
        time: u64,
        addresses: impl IntoIterator<Item = u64>,
        descriptors: impl FnOnce() -> Vec<u64>,
    ) -> Refreshed {
        self.refresh_with_access(&ProcessAccess::from_pid(pid), time, addresses, descriptors)
    }

    pub fn refresh_with_access(
        &mut self,
        access: &ProcessAccess,
        time: u64,
        addresses: impl IntoIterator<Item = u64>,
        descriptors: impl FnOnce() -> Vec<u64>,
    ) -> Refreshed {
        let pid = access.pid();
        if self.recorded_since.is_none() {
            self.recorded_since = Some(SystemTime::now());
        }
        self.identify_if_needed(pid);

        let mut sample_addresses = std::mem::take(&mut self.scratch_addresses);
        sample_addresses.clear();
        sample_addresses.extend(addresses);
        let mut uncovered = false;
        let mut needed = BTreeSet::new();
        let mut unknown = false;
        for &address in &sample_addresses {
            if self.needs(address) {
                needed.extend(self.range(address).map(|(start, _)| (start, address)));
                uncovered |= !self.covers(address);
            } else {
                unknown |= self.range(address).is_none() && !self.covers(address);
            }
        }

        let mut refreshed = Refreshed::default();
        if (uncovered || unknown) && time >= self.quiet {
            let dump_lines = self.read_jitdumps(pid, time);
            let read_map = uncovered && time > self.read_to_end;
            let map_lines = read_map && self.read_on(access);
            let lines = dump_lines || map_lines;
            let descriptors = self.descriptors.get_or_insert_with(descriptors).clone();
            if !descriptors.is_empty() {
                refreshed.objects = self.read_objects(access, &descriptors);
            }
            if !lines && refreshed.objects.is_empty() && (read_map || !uncovered) {
                self.quiet = time.saturating_add(QUIET);
            }

            // Re-scan addresses in case newly read jitdump/perf-map entries
            // cover an address whose anonymous mmap wasn't recorded yet.
            if lines {
                self.collect_newly_covered(&sample_addresses, &mut needed);
            }
        }
        self.scratch_addresses = sample_addresses;

        let chunks: BTreeSet<(u64, u64, u64)> = needed
            .into_iter()
            .filter_map(|(range, address)| {
                let end = self.ranges.get(&range)?.end;
                let (start, end) = self.chunk(range, end, address);
                Some((range, start, end))
            })
            .collect();
        for (range, start, end) in chunks {
            let Some(held) = self.ranges.get_mut(&range) else {
                continue;
            };
            let newest = self
                .functions
                .range(start..end)
                .map(|(_, named)| named.read)
                .max()
                .unwrap_or(0);
            if held.built.get(&start) == Some(&(end, newest)) {
                continue;
            }

            let objects = self
                .objects
                .range(..end)
                .next_back()
                .is_some_and(|(_, object)| object.end > start);
            let functions: Vec<Jitted> = match &self.path {
                Some(_) if !objects => self
                    .functions
                    .range(start..end)
                    .map(|(_, named)| named.function.clone())
                    .collect(),
                _ => Vec::new(),
            };
            let lines: Vec<DebugLine> = if functions.is_empty() {
                Vec::new()
            } else {
                self.debug_lines
                    .range(start..end)
                    .flat_map(|(_, entries)| entries.iter().cloned())
                    .collect()
            };
            held.built
                .retain(|&other, &mut (until, _)| until <= start || other >= end);
            held.built.insert(start, (end, newest));
            if let (false, Some(path)) = (functions.is_empty(), &self.path) {
                refreshed.stale.push(Stale {
                    start,
                    end,
                    range,
                    path: path.clone(),
                    functions,
                    lines,
                    from_jitdump: self.from_jitdump,
                });
            }
        }

        refreshed
    }

    fn read_objects(&mut self, access: &ProcessAccess, descriptors: &[u64]) -> Vec<JitCode> {
        let read = |address: u64, size: usize| {
            let mut bytes = vec![0; size];
            let read = access.read_memory(address, &mut bytes).ok()?;
            (read == size).then_some(bytes)
        };
        let mut headers = Vec::new();

        for &descriptor in descriptors {
            gdb_jit::witness(descriptor, read, &mut headers);
        }

        if headers == self.headers {
            return Vec::new();
        }

        let mut registered = Registered {
            known: self
                .images
                .iter()
                .filter(|(_, (start, _))| self.objects.contains_key(start))
                .map(|(&image, (_, outline))| (image, outline.clone()))
                .collect(),
            ..Registered::default()
        };
        let mut budget = OBJECTS_READ;

        for &descriptor in descriptors {
            gdb_jit::registered(descriptor, &mut budget, read, &mut registered);
        }

        if let Some(problem) = registered.problems.first() {
            self.problem = Some(problem.clone());
        }

        let mut objects = BTreeMap::new();
        let mut images = BTreeMap::new();
        let mut new = Vec::new();
        for image in registered.kept {
            if let Some(kept) = self.images.remove(&image) {
                if let Some(object) = self.objects.get(&kept.0) {
                    objects.insert(kept.0, object.clone());
                }
                images.insert(image, kept);
            }
        }

        for object in registered.objects {
            let path = object.name().to_string_lossy().into_owned();
            let Some(code) = object.code() else {
                self.problem
                    .get_or_insert_with(|| format!("registered object {path} places no code"));
                continue;
            };
            let size = object.bytes.len() as u64;
            let outline = gdb_jit::outline(size, |at, length| {
                let at = usize::try_from(at).ok()?;
                object
                    .bytes
                    .get(at..at.checked_add(length)?)
                    .map(<[u8]>::to_vec)
            })
            .unwrap_or_default();
            let code = JitCode {
                start: code.start,
                end: code.end,
                path,
                bytes: object.bytes.into(),
            };
            if self.objects.get(&code.start) != Some(&code) {
                new.push(code.clone());
            }
            images.insert(object.address, (code.start, outline));
            objects.insert(code.start, code);
        }

        self.objects = objects;
        self.images = images;
        self.headers = headers;
        new
    }

    pub const fn take_problem(&mut self) -> Option<String> {
        self.problem.take()
    }

    fn collect_newly_covered(
        &mut self,
        sample_addresses: &[u64],
        needed: &mut BTreeSet<(u64, u64)>,
    ) {
        for &address in sample_addresses {
            if self.range(address).is_none()
                && let Some((&fn_start, named)) = self
                    .functions
                    .range(..=address)
                    .next_back()
                    .filter(|(_, named)| address < named.function.entry.end)
            {
                let fn_end = named.function.entry.end;
                let overlaps_prev = self
                    .ranges
                    .range(..fn_end)
                    .next_back()
                    .is_some_and(|(_, range)| range.end > fn_start);
                if !overlaps_prev && fn_end > fn_start {
                    self.ranges.insert(
                        fn_start,
                        Range {
                            end: fn_end,
                            ..Range::default()
                        },
                    );
                }
            }
            if self.needs(address) {
                needed.extend(self.range(address).map(|(start, _)| (start, address)));
            }
        }
    }

    fn apply_jitdump_event(&mut self, event: jitdump::Event, now: u64) {
        match event {
            jitdump::Event::Load(mut jitted) => {
                if self.names_only {
                    jitted.code = None;
                } else if let Some(code) = &jitted.code {
                    let len = code.len() as u64;
                    if self.jitdump_code_bytes.saturating_add(len) <= CODES_READ {
                        self.jitdump_code_bytes += len;
                    } else {
                        jitted.code = None;
                    }
                }
                self.from_jitdump = true;
                self.name(jitted, now);
            }
            jitdump::Event::Move {
                old_start,
                new_start,
                size,
            } => {
                if let Some(mut moved) = self.functions.remove(&old_start) {
                    moved.function.entry.start = new_start;
                    moved.function.entry.end = new_start.saturating_add(size);
                    self.name(moved.function, now);
                }
                if let Some(mut lines) = self.debug_lines.remove(&old_start) {
                    let delta = new_start.wrapping_sub(old_start);
                    for line in &mut lines {
                        line.address = line.address.wrapping_add(delta);
                    }
                    self.debug_lines.insert(new_start, lines);
                }
            }
            jitdump::Event::DebugInfo { code_addr, lines } => {
                self.debug_lines.insert(code_addr, lines);
            }
        }
    }

    fn read_jitdumps(&mut self, pid: u32, time: u64) -> bool {
        if self.jitdumps.is_empty() && !self.checked_fallback_jitdump && pid != u32::MAX {
            self.checked_fallback_jitdump = true;
            for fallback in crate::backend::jit_fallback_jitdump_paths(pid, self.identity.get()) {
                self.jitdumps.entry(fallback).or_default();
            }
        }
        if self.jitdumps.is_empty() {
            return false;
        }

        let paths: Vec<String> = self.jitdumps.keys().cloned().collect();
        let mut any = false;
        for path in paths {
            let (header, offset, should_read) = match self.jitdumps.get(&path) {
                Some(state) if !state.corrupt => {
                    (state.header, state.offset, time > state.read_to_end)
                }
                _ => continue,
            };
            if !should_read {
                continue;
            }

            let bytes = match crate::backend::jit_read_jitdump(
                pid,
                self.identity.get(),
                self.recorded_since,
                &path,
                offset,
                MAP_READ,
            ) {
                Ok(bytes) => bytes,
                Err(MapError::Absent) => continue,
                Err(problem) => {
                    self.problem = Some(problem.to_string());
                    continue;
                }
            };
            if bytes.is_empty() {
                if let Some(state) = self.jitdumps.get_mut(&path) {
                    state.read_to_end = super::session::monotonic();
                }
                continue;
            }

            let (header, record_bytes, base_advance) = match header {
                Some(header) => (header, bytes.as_slice(), 0_usize),
                None => match jitdump::parse_header(&bytes) {
                    HeaderParse::Incomplete => continue,
                    HeaderParse::Invalid => {
                        if let Some(state) = self.jitdumps.get_mut(&path) {
                            state.corrupt = true;
                        }
                        continue;
                    }
                    HeaderParse::Parsed(parsed) => {
                        if let Some(id) = self.identity.get()
                            && parsed.pid != 0
                            && parsed.pid != id.own_pid
                        {
                            if let Some(state) = self.jitdumps.get_mut(&path) {
                                state.corrupt = true;
                            }
                            continue;
                        }
                        if let Some(state) = self.jitdumps.get_mut(&path) {
                            state.header = Some(parsed);
                        }
                        let rest = bytes.get(parsed.size..).unwrap_or_default();
                        (parsed, rest, parsed.size)
                    }
                },
            };

            let (events, consumed, corrupt) = jitdump::parse_records(record_bytes, header);
            let now = super::session::monotonic();
            if let Some(state) = self.jitdumps.get_mut(&path) {
                state.offset = state
                    .offset
                    .saturating_add((base_advance + consumed) as u64);
                if (bytes.len() as u64) < MAP_READ {
                    state.read_to_end = now;
                }
                if corrupt {
                    state.corrupt = true;
                }
            }

            if !events.is_empty() {
                self.path.get_or_insert_with(|| path.clone());
                any = true;
            }
            for event in events {
                self.apply_jitdump_event(event, now);
            }
        }

        any
    }

    fn read_on(&mut self, access: &ProcessAccess) -> bool {
        self.read_on_within_mode(access, MAP_READ, CODES_READ, self.names_only)
    }

    #[cfg(test)]
    fn read_on_within(&mut self, pid: u32, limit: u64, codes: u64) -> bool {
        self.read_on_within_mode(&ProcessAccess::from_pid(pid), limit, codes, self.names_only)
    }

    fn read_on_within_mode(
        &mut self,
        access: &ProcessAccess,
        limit: u64,
        mut codes: u64,
        allow_post_exit: bool,
    ) -> bool {
        let pid = access.pid();
        let (path, bytes) = match crate::backend::jit_read_map_with_identity(
            pid,
            allow_post_exit.then(|| self.identity.get()).flatten(),
            allow_post_exit.then_some(self.recorded_since).flatten(),
            self.read,
            limit,
        ) {
            Ok(read) => read,
            Err(MapError::Absent) => return false,
            Err(problem) => {
                self.problem = Some(problem.to_string());
                return false;
            }
        };

        self.path = Some(path);
        let read = super::session::monotonic();
        let (entries, used) = perf_map::parse(&bytes);
        if used == 0 && bytes.len() as u64 == limit {
            self.problem = Some(format!("a line of it is longer than {limit} bytes"));
        }
        if (bytes.len() as u64) < limit {
            self.read_to_end = read;
        }

        self.read += used as u64;
        let any = !entries.is_empty();
        let mut unread = 0_usize;

        for entry in entries {
            let length = (entry.end - entry.start).min(CODE_READ);
            let code = if self.names_only {
                None
            } else if length <= codes {
                codes -= length;
                let mut code = vec![0; usize::try_from(length).unwrap_or(0)];
                access
                    .read_memory(entry.start, &mut code)
                    .ok()
                    .and_then(|read| code.get(..read.min(code.len())).map(Arc::from))
            } else {
                unread += 1;
                None
            };

            self.name(Jitted { entry, code }, read);
        }

        if unread > 0 {
            self.problem.get_or_insert_with(|| {
                format!("the code of {unread} of its functions was past what one read takes")
            });
        }

        any
    }

    fn name(&mut self, mut function: Jitted, read: u64) {
        let entry = &function.entry;
        if function.code.is_none()
            && let Some(existing) = self.functions.get(&entry.start)
            && existing.function.entry.end == entry.end
        {
            function.code.clone_from(&existing.function.code);
        }
        let entry = &function.entry;
        let overlapped: Vec<u64> = self
            .functions
            .range(..entry.end)
            .rev()
            .take_while(|(_, earlier)| earlier.function.entry.end > entry.start)
            .map(|(&start, _)| start)
            .collect();

        for start in overlapped {
            self.functions.remove(&start);
            self.debug_lines.remove(&start);
        }

        self.functions
            .insert(function.entry.start, Named { function, read });
    }
}

#[cfg(test)]
#[path = "jit_tests.rs"]
pub(super) mod tests;
