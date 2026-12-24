//! Out-of-process inspection of `Node.js`'s C++ inspector (`Agent` and `InspectorIoDelegate`).
//!
//! Reads the active loopback server endpoint and target UUID, checks startup `uv_async_t`
//! readiness, and matches incoming or dispatched CDP messages directly in target memory.

use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use microscope_core::VirtualAddress;

use super::RuntimeStop;
use crate::layout::NodeInspector;

/// C++ `std::string` memory layout ABI used by the target Node.js binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CppStringAbi {
    /// GCC `libstdc++` (`std::__cxx11::basic_string<char>`, 32 bytes):
    /// `data` pointer at `+0`, `size` (`u64`) at `+8`, inline buffer / cap at `+16`.
    Libstdcxx,
    /// Standard LLVM `libc++` ABI v1 on little-endian (`std::__1::basic_string<char>`,
    /// 24 bytes, LSB-tagged): `raw[0] & 1 == 0` -> short inline `raw[1..1 + (raw[0] >> 1)]`;
    /// `raw[0] & 1 != 0` -> long `cap_marked@0, size@8, data@16`.
    LibcxxLsb,
    /// Apple `arm64` LLVM `libc++` (`_LIBCPP_ABI_ALTERNATE_STRING_LAYOUT`,
    /// 24 bytes, MSB-tagged): `raw[23] & 0x80 == 0` -> short inline `raw[0..raw[23]]`;
    /// `raw[23] & 0x80 != 0` -> long `data@0, size@8, cap_marked@16`.
    LibcxxAltMsb,
}

pub(super) struct Server {
    pub agent: microscope_core::VirtualAddress,
    pub address: SocketAddr,
    pub target: Arc<str>,
}

pub(super) fn target(
    layout: &NodeInspector,
    stop: &dyn RuntimeStop,
    caller: microscope_core::VirtualAddress,
    delegate: microscope_core::VirtualAddress,
    string_abi: CppStringAbi,
) -> Result<Option<Arc<str>>, Arc<str>> {
    let caller = stop.load_bias().wrapping_unload(caller);
    if caller == layout.targets.upgrade {
        return Ok(None);
    }
    if !layout.targets.hidden.contains(&caller) {
        return Err("Node's inspector target caller is not a proven listing or upgrade".into());
    }
    let id = string(
        stop,
        checked(delegate.get(), layout.targets.source)?,
        36,
        string_abi,
    )?;
    if id.len() != 36
        || !id.bytes().enumerate().all(|(at, byte)| {
            if matches!(at, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
    {
        return Err("Node's inspector target is not a UUID".into());
    }
    Ok(Some(id.into()))
}

pub(super) fn startup_pending(
    layout: &NodeInspector,
    stop: &dyn RuntimeStop,
    agent: microscope_core::VirtualAddress,
) -> Result<bool, Arc<str>> {
    let startup = layout
        .startup
        .ok_or("Node's startup async layout is unavailable")?;
    let handle = if layout.vector {
        word(stop, checked(agent.get(), startup.async_offset)?)?
    } else {
        stop.load_bias().wrapping_load(layout.registry).get()
    };
    if handle == 0 || word(stop, handle)? != agent.get() {
        return Err("Node's startup async handle no longer belongs to the created agent".into());
    }
    let mut bytes = [0; 4];
    if !stop.read(
        microscope_core::VirtualAddress::new(checked(handle, 120)?),
        &mut bytes,
    ) {
        return Err("Node's startup async pending flag is unreadable".into());
    }
    match u32::from_le_bytes(bytes) {
        0 => Ok(false),
        // libuv <= 1.50 uses 1; libuv >= 1.51 atomic bitfield uses bit 0 (pending) | bit 1 (busy) = 1 or 3.
        1 | 3 => Ok(true),
        _ => Err("Node's startup async pending flag is invalid".into()),
    }
}

pub(super) fn endpoint(
    layout: &NodeInspector,
    stop: &dyn RuntimeStop,
    string_abi: CppStringAbi,
) -> Result<Option<(SocketAddr, Arc<str>)>, Arc<str>> {
    server(layout, stop, string_abi)
        .map(|server| server.map(|server| (server.address, server.target)))
}

pub(super) fn server(
    layout: &NodeInspector,
    stop: &dyn RuntimeStop,
    string_abi: CppStringAbi,
) -> Result<Option<Server>, Arc<str>> {
    let registry = stop.load_bias().wrapping_load(layout.registry).get();
    let agents = if layout.vector {
        let begin = word(stop, registry)?;
        let end = word(stop, checked(registry, 8)?)?;
        let length = end
            .checked_sub(begin)
            .ok_or("Node's agent registry is reversed")?;
        if length % 8 != 0 || length > 64 * 8 {
            return Err("Node's agent registry is not a bounded vector of pointers".into());
        }
        (0..length / 8)
            .map(|index| word(stop, checked(begin, index * 8)?))
            .collect::<Result<Vec<_>, _>>()?
    } else {
        vec![word(stop, registry)?]
    };
    let mut found = None;
    for agent in agents.into_iter().filter(|agent| *agent != 0) {
        let io = word(stop, checked(agent, layout.io)?)?;
        if io == 0 {
            continue;
        }
        let host_port = word(stop, checked(io, layout.host_port)?)?;
        let host = string(stop, checked(host_port, layout.host)?, 64, string_abi)?;
        let ip: IpAddr = host
            .parse()
            .map_err(|_| "Node's inspector host is not a numeric IP address")?;
        if !ip.is_loopback() {
            return Err("Node's inspector does not listen on a loopback address".into());
        }
        let mut port = [0; 2];
        if !stop.read(
            microscope_core::VirtualAddress::new(checked(host_port, layout.port)?),
            &mut port,
        ) {
            return Err("Node's inspector port is unreadable".into());
        }
        let port = u16::from_le_bytes(port);
        if port == 0 {
            return Err("Node's inspector has not published its listening port".into());
        }
        let id = string(stop, checked(io, layout.id)?, 36, string_abi)?;
        if id.len() != 36
            || !id.bytes().enumerate().all(|(at, byte)| {
                if matches!(at, 8 | 13 | 18 | 23) {
                    byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            })
        {
            return Err("Node's inspector target is not a UUID".into());
        }
        if found
            .replace(Server {
                agent: microscope_core::VirtualAddress::new(agent),
                address: SocketAddr::new(ip, port),
                target: id.into(),
            })
            .is_some()
        {
            return Err("more than one native inspector server belongs to this Node image".into());
        }
    }
    Ok(found)
}

pub(super) fn message_matches(
    stop: &dyn RuntimeStop,
    view: microscope_core::VirtualAddress,
    expected: &[u8],
) -> Result<bool, Arc<str>> {
    let mut is8 = [0];
    if !stop.read(view, &mut is8) {
        return Err("the inspector dispatch's StringView is unreadable".into());
    }
    let length = word(stop, checked(view.get(), 8)?)?;
    if length != u64::try_from(expected.len()).map_err(|_| "cleanup message is too large")? {
        return Ok(false);
    }
    let data = word(stop, checked(view.get(), 16)?)?;
    let width = match is8[0] {
        0 => 2,
        1 => 1,
        _ => return Err("the inspector dispatch's StringView has an invalid encoding".into()),
    };
    let mut bytes = vec![0; expected.len() * width];
    if !stop.read(microscope_core::VirtualAddress::new(data), &mut bytes) {
        return Err("the inspector dispatch's message is unreadable".into());
    }
    Ok(if width == 1 {
        bytes == expected
    } else {
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .zip(expected)
            .all(|(unit, byte)| *unit == [*byte, 0])
    })
}

pub(super) fn received_matches(
    stop: &dyn RuntimeStop,
    message: microscope_core::VirtualAddress,
    expected: &[u8],
    string_abi: CppStringAbi,
) -> Result<bool, Arc<str>> {
    match string_abi {
        CppStringAbi::LibcxxAltMsb => {
            let mut raw = [0_u8; 24];
            if !stop.read(message, &mut raw) {
                return Err("the message Node's inspector received is unreadable".into());
            }
            let is_long = (raw[23] & 0x80) != 0;
            if !is_long {
                let len = usize::from(raw[23] & 0x7f);
                return Ok(len == expected.len() && raw.get(..len) == Some(expected));
            }
            let length = u64::from_le_bytes(raw[8..16].try_into().unwrap_or([0; 8]));
            if length != u64::try_from(expected.len()).map_err(|_| "the message is too large")? {
                return Ok(false);
            }
            let data = u64::from_le_bytes(raw[0..8].try_into().unwrap_or([0; 8]));
            let mut bytes = vec![0; expected.len()];
            if !stop.read(microscope_core::VirtualAddress::new(data), &mut bytes) {
                return Err("the message Node's inspector received is unreadable".into());
            }
            Ok(bytes == expected)
        }
        CppStringAbi::LibcxxLsb => {
            let mut raw = [0_u8; 24];
            if !stop.read(message, &mut raw) {
                return Err("the message Node's inspector received is unreadable".into());
            }
            let is_long = (raw[0] & 1) != 0;
            if !is_long {
                let len = usize::from(raw[0] >> 1);
                return Ok(len <= 22
                    && len == expected.len()
                    && raw.get(1..1 + len) == Some(expected));
            }
            let length = u64::from_le_bytes(raw[8..16].try_into().unwrap_or([0; 8]));
            if length != u64::try_from(expected.len()).map_err(|_| "the message is too large")? {
                return Ok(false);
            }
            let data = u64::from_le_bytes(raw[16..24].try_into().unwrap_or([0; 8]));
            let mut bytes = vec![0; expected.len()];
            if !stop.read(microscope_core::VirtualAddress::new(data), &mut bytes) {
                return Err("the message Node's inspector received is unreadable".into());
            }
            Ok(bytes == expected)
        }
        CppStringAbi::Libstdcxx => {
            let length = word(stop, checked(message.get(), 8)?)?;
            if length != u64::try_from(expected.len()).map_err(|_| "the message is too large")? {
                return Ok(false);
            }
            let data = word(stop, message.get())?;
            let mut bytes = vec![0; expected.len()];
            if !stop.read(microscope_core::VirtualAddress::new(data), &mut bytes) {
                return Err("the message Node's inspector received is unreadable".into());
            }
            Ok(bytes == expected)
        }
    }
}

/// Where an isolate points to the object that keeps its id, and where the id is in that object. V8
/// 12 keeps it with its inspector, and later versions with their debugger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct IdPlace {
    pointer: u64,
    id: u64,
}

impl IdPlace {
    fn read(self, stop: &dyn RuntimeStop, isolate: u64) -> Result<i64, Arc<str>> {
        let object = word(stop, checked(isolate, self.pointer)?)?;
        word(stop, checked(object, self.id)?).map(u64::cast_signed)
    }

    /// The places in what the isolate points to that hold `id`.
    fn all(stop: &dyn RuntimeStop, isolate: u64, id: i64) -> Vec<Self> {
        // The pointer is at 0xf1f0 in V8 12.4 and at 0x10358 in V8 14.6. This ends before the pointer
        // of another isolate that follows this one.
        const SEARCHED: std::ops::Range<u64> = 0xc000..0x1_4000;
        const PAGE: usize = 4096;

        let mut found = Vec::new();
        let mut page = [0; PAGE];
        for start in SEARCHED.step_by(PAGE) {
            if !stop.read(VirtualAddress::new(isolate.wrapping_add(start)), &mut page) {
                break;
            }
            for (pointer, object) in (start..).step_by(8).zip(words(&page)) {
                let mut bytes = [0; 512];
                if object != 0
                    && object.is_multiple_of(8)
                    && stop.read(VirtualAddress::new(object), &mut bytes)
                {
                    let held = (0..).step_by(8).zip(words(&bytes));
                    let held = held.filter(|&(_, word)| word.cast_signed() == id);
                    found.extend(held.map(|(id, _)| Self { pointer, id }));
                }
            }
        }
        found
    }
}

fn words(bytes: &[u8]) -> impl Iterator<Item = u64> {
    (bytes.as_chunks::<8>().0.iter()).map(|word| u64::from_le_bytes(*word))
}

/// The isolate that V8's inspector calls `id`, a random number. The search for the first one finds
/// the `place` of the id, which is the same in the others.
pub(super) fn isolate(
    stop: &dyn RuntimeStop,
    isolates: &BTreeSet<u64>,
    id: i64,
    place: &mut Option<IdPlace>,
) -> Option<u64> {
    if let Some(place) = place
        && let Some(&found) =
            (isolates.iter()).find(|&&isolate| place.read(stop, isolate) == Ok(id))
    {
        return Some(found);
    }
    // Another isolate's object may lie just before the one with the id, which is then the nearer.
    let (isolate, found) = (isolates.iter())
        .flat_map(|&isolate| {
            IdPlace::all(stop, isolate, id)
                .into_iter()
                .map(move |at| (isolate, at))
        })
        .min_by_key(|(_, place)| place.id)?;
    *place = Some(found);
    Some(isolate)
}

fn checked(base: u64, offset: u64) -> Result<u64, Arc<str>> {
    base.checked_add(offset)
        .ok_or_else(|| "Node's inspector address overflows".into())
}

fn word(stop: &dyn RuntimeStop, address: u64) -> Result<u64, Arc<str>> {
    let mut bytes = [0; 8];
    if !stop.read(microscope_core::VirtualAddress::new(address), &mut bytes) {
        return Err("Node's native inspector state is unreadable".into());
    }
    Ok(u64::from_le_bytes(bytes))
}

/// Reads a `std::string` from target memory using the binary's [`CppStringAbi`].
fn string(
    stop: &dyn RuntimeStop,
    address: u64,
    maximum: usize,
    string_abi: CppStringAbi,
) -> Result<String, Arc<str>> {
    let (data, length) = match string_abi {
        CppStringAbi::LibcxxAltMsb => {
            let mut raw = [0_u8; 24];
            if !stop.read(microscope_core::VirtualAddress::new(address), &mut raw) {
                return Err("Node's inspector string is unreadable".into());
            }
            let is_long = (raw[23] & 0x80) != 0;
            if !is_long {
                let length = usize::from(raw[23] & 0x7f);
                if length == 0 || length > 22 || length > maximum {
                    return Err("Node's inspector string has an unsupported length".into());
                }
                let slice = raw
                    .get(..length)
                    .ok_or("Node's inspector string has an unsupported length")?;
                return String::from_utf8(slice.to_vec())
                    .map_err(|_| "Node's inspector string is not UTF-8".into());
            }
            let data = u64::from_le_bytes(raw[0..8].try_into().unwrap_or([0; 8]));
            let length =
                usize::try_from(u64::from_le_bytes(raw[8..16].try_into().unwrap_or([0; 8])))
                    .map_err(|_| "Node's inspector string length overflows")?;
            (data, length)
        }
        CppStringAbi::LibcxxLsb => {
            let mut raw = [0_u8; 24];
            if !stop.read(microscope_core::VirtualAddress::new(address), &mut raw) {
                return Err("Node's inspector string is unreadable".into());
            }
            let is_long = (raw[0] & 1) != 0;
            if !is_long {
                let length = usize::from(raw[0] >> 1);
                if length == 0 || length > 22 || length > maximum {
                    return Err("Node's inspector string has an unsupported length".into());
                }
                let slice = raw
                    .get(1..1 + length)
                    .ok_or("Node's inspector string has an unsupported length")?;
                return String::from_utf8(slice.to_vec())
                    .map_err(|_| "Node's inspector string is not UTF-8".into());
            }
            let length =
                usize::try_from(u64::from_le_bytes(raw[8..16].try_into().unwrap_or([0; 8])))
                    .map_err(|_| "Node's inspector string length overflows")?;
            let data = u64::from_le_bytes(raw[16..24].try_into().unwrap_or([0; 8]));
            (data, length)
        }
        CppStringAbi::Libstdcxx => {
            let data = word(stop, address)?;
            let length = usize::try_from(word(stop, checked(address, 8)?)?)
                .map_err(|_| "Node's inspector string length overflows")?;
            (data, length)
        }
    };

    if length == 0 || length > maximum {
        return Err("Node's inspector string has an unsupported length".into());
    }
    let mut bytes = vec![0; length];
    if !stop.read(microscope_core::VirtualAddress::new(data), &mut bytes) {
        return Err("Node's inspector string is unreadable".into());
    }
    String::from_utf8(bytes).map_err(|_| "Node's inspector string is not UTF-8".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use microscope_core::{LoadBias, ThreadId, VirtualAddress};

    struct Heap(Vec<u8>);

    impl RuntimeStop for Heap {
        fn read(&self, address: VirtualAddress, bytes: &mut [u8]) -> bool {
            let Ok(at) = usize::try_from(address.get()) else {
                return false;
            };
            let Some(data) = self.0.get(at..at.saturating_add(bytes.len())) else {
                return false;
            };
            bytes.copy_from_slice(data);
            true
        }
        fn thread_pointer(&self, _: ThreadId) -> Option<u64> {
            None
        }
        fn instruction(&self, _: ThreadId) -> Option<VirtualAddress> {
            None
        }
        fn load_bias(&self) -> LoadBias {
            LoadBias::default()
        }
        fn threads(&self) -> Vec<ThreadId> {
            Vec::new()
        }
    }

    fn layout() -> NodeInspector {
        NodeInspector {
            registry: microscope_core::ImageAddress::new(128),
            signal_handler: microscope_core::ImageAddress::new(1),
            vector: false,
            io: 0,
            host_port: 0,
            host: 0,
            port: 0,
            id: 0,
            close: None,
            startup: Some(crate::layout::InspectorStartup {
                before_wait: microscope_core::ImageAddress::new(1),
                after_wait: microscope_core::ImageAddress::new(2),
                check: microscope_core::ImageAddress::new(3),
                async_offset: 8,
            }),
            targets: crate::layout::InspectorTargets {
                entry: microscope_core::ImageAddress::new(4),
                source: 8,
                hidden: [5, 6, 7].map(microscope_core::ImageAddress::new),
                upgrade: microscope_core::ImageAddress::new(8),
            },
        }
    }

    #[test]
    fn target_privacy_requires_a_known_caller_and_reads_the_unpublished_delegates_uuid() {
        let mut layout = layout();
        let mut heap = Heap(vec![0; 128]);
        let delegate = VirtualAddress::new(16);
        let id = b"01234567-89ab-4def-8123-0123456789ab";
        heap.0[24..32].copy_from_slice(&64u64.to_le_bytes());
        heap.0[32..40].copy_from_slice(&36u64.to_le_bytes());
        heap.0[64..100].copy_from_slice(id);
        for caller in layout.targets.hidden {
            let target = target(
                &layout,
                &heap,
                VirtualAddress::new(caller.get()),
                delegate,
                CppStringAbi::Libstdcxx,
            )
            .unwrap();
            assert_eq!(target.unwrap().as_bytes(), id);
        }
        assert!(
            target(
                &layout,
                &Heap(Vec::new()),
                VirtualAddress::new(8),
                delegate,
                CppStringAbi::Libstdcxx,
            )
            .unwrap()
            .is_none()
        );
        assert!(
            target(
                &layout,
                &heap,
                VirtualAddress::new(9),
                delegate,
                CppStringAbi::Libstdcxx,
            )
            .is_err()
        );
        layout.targets.source = 16;
        assert!(
            target(
                &layout,
                &heap,
                VirtualAddress::new(5),
                delegate,
                CppStringAbi::Libstdcxx,
            )
            .is_err()
        );
        layout.targets.source = 8;
        heap.0[64] = b'!';
        assert!(
            target(
                &layout,
                &heap,
                VirtualAddress::new(5),
                delegate,
                CppStringAbi::Libstdcxx,
            )
            .is_err()
        );
    }

    #[test]
    fn reads_darwin_alt_msb_and_standard_lsb_libcxx_sso_strings() {
        let mut heap = Heap(vec![0; 320]);
        // 1. Apple arm64 MSB-tagged `libc++` (`LibcxxAltMsb`):
        // Short SSO string "127.0.0.1" (9 bytes, byte[23] = 9, bit 7 = 0) at offset 16.
        let short = b"127.0.0.1";
        heap.0[16..16 + short.len()].copy_from_slice(short);
        heap.0[16 + 23] = u8::try_from(short.len()).unwrap();
        assert_eq!(
            string(&heap, 16, 64, CppStringAbi::LibcxxAltMsb).unwrap(),
            "127.0.0.1"
        );

        // Long heap string UUID (36 bytes, ptr@0 = 128, len@8 = 36, byte[23] = 0x80) at offset 64.
        let uuid = b"01234567-89ab-4def-8123-0123456789ab";
        heap.0[64..72].copy_from_slice(&128u64.to_le_bytes());
        heap.0[72..80].copy_from_slice(&36u64.to_le_bytes());
        heap.0[64 + 23] = 0x80;
        heap.0[128..164].copy_from_slice(uuid);
        assert_eq!(
            string(&heap, 64, 36, CppStringAbi::LibcxxAltMsb)
                .unwrap()
                .as_bytes(),
            uuid.as_slice()
        );
        assert!(
            received_matches(
                &heap,
                VirtualAddress::new(16),
                short,
                CppStringAbi::LibcxxAltMsb
            )
            .unwrap()
        );
        assert!(
            received_matches(
                &heap,
                VirtualAddress::new(64),
                uuid,
                CppStringAbi::LibcxxAltMsb
            )
            .unwrap()
        );

        // 2. Standard LLVM `libc++` LSB-tagged (`LibcxxLsb`, e.g. Linux `libc++` or macOS x86_64):
        // Short SSO string "127.0.0.1" (byte[0] = len << 1, bytes at 1..1+len) at offset 192.
        heap.0[192] = u8::try_from(short.len() << 1).unwrap();
        heap.0[193..193 + short.len()].copy_from_slice(short);
        assert_eq!(
            string(&heap, 192, 64, CppStringAbi::LibcxxLsb).unwrap(),
            "127.0.0.1"
        );
        assert!(
            received_matches(
                &heap,
                VirtualAddress::new(192),
                short,
                CppStringAbi::LibcxxLsb
            )
            .unwrap()
        );

        // Long heap string UUID (`cap_marked` LSB=1 at +0, `size` at +8, `data` at +16) at offset 240.
        heap.0[240..248].copy_from_slice(&(64u64 | 1).to_le_bytes());
        heap.0[248..256].copy_from_slice(&36u64.to_le_bytes());
        heap.0[256..264].copy_from_slice(&128u64.to_le_bytes());
        assert_eq!(
            string(&heap, 240, 36, CppStringAbi::LibcxxLsb)
                .unwrap()
                .as_bytes(),
            uuid.as_slice()
        );
        assert!(
            received_matches(
                &heap,
                VirtualAddress::new(240),
                uuid,
                CppStringAbi::LibcxxLsb
            )
            .unwrap()
        );
    }

    #[test]
    fn an_isolate_is_found_by_its_id() {
        const POINTER: u64 = 0xf010;
        const FIRST: i64 = 7;
        const SECOND: i64 = -8_997_058_185_396_981_010;
        let mut heap = Heap(vec![0; 0x3_0000]);
        let mut put = |at: u64, word: u64| {
            let at = usize::try_from(at).unwrap();
            heap.0[at..at + 8].copy_from_slice(&word.to_le_bytes());
        };
        let isolates = BTreeSet::from([0x8000, 0x1_8000]);
        for (isolate, object, id) in [(0x8000, 0x1000, FIRST), (0x1_8000, 0x2000, SECOND)] {
            put(isolate + POINTER, object);
            put(object + 0xf8, id.cast_unsigned());
        }
        // An object of the first isolate, just before the one with the second's id.
        put(0x8000 + 0xf020, 0x1f80);

        let mut place = None;
        assert_eq!(isolate(&heap, &isolates, 8, &mut place), None);
        assert_eq!(place, None);
        assert_eq!(
            isolate(&heap, &isolates, SECOND, &mut place),
            Some(0x1_8000)
        );
        let found = IdPlace {
            pointer: POINTER,
            id: 0xf8,
        };
        assert_eq!(place, Some(found));
        assert_eq!(isolate(&heap, &isolates, FIRST, &mut place), Some(0x8000));

        // A place without the id is looked for again.
        place = Some(IdPlace { id: 0x40, ..found });
        assert_eq!(isolate(&heap, &isolates, FIRST, &mut place), Some(0x8000));
        assert_eq!(place, Some(found));
    }

    #[test]
    fn startup_pending_checks_the_handle_owner_encoding_and_bounds() {
        for vector in [false, true] {
            let mut heap = Heap(vec![0; 512]);
            let mut layout = layout();
            layout.vector = vector;
            let agent = VirtualAddress::new(16);
            heap.0[24..32].copy_from_slice(&128u64.to_le_bytes());
            heap.0[128..136].copy_from_slice(&agent.get().to_le_bytes());
            assert!(!startup_pending(&layout, &heap, agent).unwrap());
            heap.0[248] = 1;
            assert!(startup_pending(&layout, &heap, agent).unwrap());
            heap.0[248] = 2;
            assert!(startup_pending(&layout, &heap, agent).is_err());
            heap.0[248] = 0;
            heap.0[128] ^= 1;
            assert!(startup_pending(&layout, &heap, agent).is_err());
            heap.0[128] ^= 1;
            if vector {
                layout.startup.as_mut().unwrap().async_offset = 16;
                assert!(startup_pending(&layout, &heap, agent).is_err());
            }
            heap.0.truncate(250);
            assert!(startup_pending(&layout, &heap, agent).is_err());
            layout.startup = None;
            assert!(startup_pending(&layout, &heap, agent).is_err());
        }
    }

    #[test]
    fn dispatch_string_view_matches_only_the_exact_narrow_or_wide_nonce() {
        let expected = br#"{"id":42,"method":"Runtime.getIsolateId"}"#;
        for wide in [false, true] {
            let mut heap = Heap(vec![0; 512]);
            heap.0[0] = u8::from(!wide);
            heap.0[8..16].copy_from_slice(&(expected.len() as u64).to_le_bytes());
            heap.0[16..24].copy_from_slice(&32u64.to_le_bytes());
            for (index, byte) in expected.iter().enumerate() {
                heap.0[32 + index * if wide { 2 } else { 1 }] = *byte;
            }
            assert!(message_matches(&heap, VirtualAddress::new(0), expected).unwrap());
            heap.0[32] ^= 1;
            assert!(!message_matches(&heap, VirtualAddress::new(0), expected).unwrap());
            heap.0[0] = 2;
            assert!(message_matches(&heap, VirtualAddress::new(0), expected).is_err());
            heap.0[0] = u8::from(!wide);
            heap.0[16..24].copy_from_slice(&500u64.to_le_bytes());
            assert!(message_matches(&heap, VirtualAddress::new(0), expected).is_err());
        }
    }

    #[test]
    fn string_view_layout_matches_every_pinned_header_with_both_compilers() {
        for version in ["12.4", "13.6", "14.6"] {
            for compiler in ["g++", "clang++"] {
                let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../..")
                    .join("build/test-programs")
                    .join(format!("inspector-string-view-{version}-{compiler}"));
                assert!(
                    std::process::Command::new(fixture)
                        .status()
                        .unwrap()
                        .success()
                );
            }
        }
    }
}
