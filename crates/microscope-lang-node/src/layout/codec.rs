//! Self-contained binary codec and validation for [`V8Runtime`] extension payloads.

use std::sync::Arc;

use microscope_core::ImageAddress;
use zerocopy::little_endian::{I64, U16, U32, U64};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

use super::{
    Constant, DYNAMIC_SYMBOLS, DispatchTable, EmbeddedBlob, Field, NodeInspector, NodeRelease,
    NodeTasks, TooLarge, V8Layout, V8Runtime, V8Version,
};

const MAGIC: [u8; 4] = *b"V8RT";
const NONE: u32 = u32::MAX;

const DISPATCH_NONE: u16 = 0;
const DISPATCH_ISOLATE: u16 = 1;
const DISPATCH_GROUP: u16 = 2;

const _: () = assert!(
    DISPATCH_NONE != DISPATCH_ISOLATE
        && DISPATCH_NONE != DISPATCH_GROUP
        && DISPATCH_ISOLATE != DISPATCH_GROUP,
    "two kinds of dispatch table share a number",
);

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
struct V8RuntimeRecord {
    pub major: U32,
    pub minor: U32,
    pub build: U32,
    pub patch: U32,
    pub flags: U16,
    pub reserved: U16,

    pub problem: U32,

    pub dispatch_kind: U16,
    pub dispatch_reserved: U16,
    pub dispatch_problem: U32,
    pub dispatch_address: U64,
    pub dispatch_offset: U64,

    pub blob_problem: U32,
    pub blob: [U64; 4],

    pub node_problem: U32,
    pub node: [U32; 3],
    pub inspector_problem: U32,
    pub inspector: [U64; 20],

    pub tasks_problem: U32,
    pub tasks: [U64; NodeTasks::WORDS],

    pub entry_stack_problem: U32,
    pub entry_stack: U64,
    pub offsets: [U32; Field::COUNT],
    pub constants: [I64; Constant::COUNT],
}

impl V8Runtime {
    /// Serializes this runtime into a self-contained binary blob suitable for
    /// `ModuleImage` extension storage.
    pub fn encode(&self) -> Result<Vec<u8>, TooLarge> {
        let mut strings: Vec<&str> = Vec::new();
        let record = encode_record(&mut strings, self)?;
        let mut out =
            Vec::with_capacity(MAGIC.len() + size_of::<V8RuntimeRecord>() + 4 + strings.len() * 32);
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(record.as_bytes());
        let count = u32::try_from(strings.len()).map_err(|_| TooLarge)?;
        out.extend_from_slice(&count.to_le_bytes());
        for text in strings {
            let len = u32::try_from(text.len()).map_err(|_| TooLarge)?;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(text.as_bytes());
        }
        Ok(out)
    }

    /// Validates and decodes a [`V8Runtime`] payload previously created by
    /// [`V8Runtime::encode`].
    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        let Some(rest) = bytes.strip_prefix(&MAGIC) else {
            return Err("the V8 runtime payload has an unknown header".to_owned());
        };
        let (record, mut tail) = V8RuntimeRecord::ref_from_prefix(rest)
            .map_err(|_| "the V8 runtime payload is truncated".to_owned())?;
        let count_bytes: [u8; 4] = tail
            .get(..4)
            .and_then(|slice| slice.try_into().ok())
            .ok_or_else(|| "the V8 runtime payload is missing its string count".to_owned())?;
        tail = tail.get(4..).unwrap_or_default();
        let count = u32::from_le_bytes(count_bytes) as usize;
        if count > 16 {
            return Err(format!("the V8 runtime payload carries {count} strings"));
        }
        let mut strings: Vec<Arc<str>> = Vec::with_capacity(count);
        for _ in 0..count {
            let len_bytes: [u8; 4] = tail
                .get(..4)
                .and_then(|slice| slice.try_into().ok())
                .ok_or_else(|| "the V8 runtime string table is truncated".to_owned())?;
            tail = tail.get(4..).unwrap_or_default();
            let len = u32::from_le_bytes(len_bytes) as usize;
            let raw = tail
                .get(..len)
                .ok_or_else(|| "the V8 runtime string is truncated".to_owned())?;
            tail = tail.get(len..).unwrap_or_default();
            let text = std::str::from_utf8(raw)
                .map_err(|_| "the V8 runtime string is not UTF-8".to_owned())?;
            strings.push(Arc::from(text));
        }
        if !tail.is_empty() {
            return Err("the V8 runtime payload has trailing bytes".to_owned());
        }
        validate_record(record, strings.len())?;
        Ok(decode_record(record, &strings))
    }
}

fn encode_record<'a>(
    strings: &mut Vec<&'a str>,
    runtime: &'a V8Runtime,
) -> Result<V8RuntimeRecord, TooLarge> {
    let mut problem = |text: &'a str| -> Result<u32, TooLarge> {
        let id = u32::try_from(strings.len()).map_err(|_| TooLarge)?;
        if id == NONE {
            return Err(TooLarge);
        }
        strings.push(text);
        Ok(id)
    };
    let (layout, layout_problem) = match &runtime.layout {
        Ok(layout) => (layout.clone(), NONE),
        Err(error) => (V8Layout::default(), problem(error)?),
    };
    let (dispatch_kind, dispatch_address, dispatch_offset, dispatch_problem) =
        match &runtime.dispatch_table {
            Ok(None) => (DISPATCH_NONE, 0, 0, NONE),
            Ok(Some(DispatchTable::Isolate { offset })) => (DISPATCH_ISOLATE, 0, *offset, NONE),
            Ok(Some(DispatchTable::Group { group, offset })) => {
                (DISPATCH_GROUP, group.get(), *offset, NONE)
            }
            Err(error) => (DISPATCH_NONE, 0, 0, problem(error)?),
        };
    let (blob, blob_problem) = match &runtime.embedded_blob {
        Ok(blob) => (
            [blob.code, blob.code_size, blob.data, blob.data_size].map(|at| U64::new(at.get())),
            NONE,
        ),
        Err(error) => ([U64::new(0); 4], problem(error)?),
    };
    let (node, node_problem) = match &runtime.node {
        Ok(release) => (
            [release.major, release.minor, release.patch].map(U32::new),
            NONE,
        ),
        Err(error) => ([U32::new(0); 3], problem(error)?),
    };
    let (inspector, inspector_problem) = match &runtime.inspector {
        Ok(layout) => (
            [
                layout.registry.get(),
                u64::from(layout.vector),
                layout.io,
                layout.host_port,
                layout.host,
                layout.port,
                layout.id,
                layout.signal_handler.get(),
                layout.close.map_or(0, |(dispatch, _)| dispatch.get()),
                layout.close.map_or(0, |(_, stop)| stop.get()),
                layout
                    .startup
                    .map_or(0, |startup| startup.before_wait.get()),
                layout.startup.map_or(0, |startup| startup.after_wait.get()),
                layout.startup.map_or(0, |startup| startup.check.get()),
                layout.startup.map_or(0, |startup| startup.async_offset),
                layout.targets.entry.get(),
                layout.targets.source,
                layout.targets.hidden[0].get(),
                layout.targets.hidden[1].get(),
                layout.targets.hidden[2].get(),
                layout.targets.upgrade.get(),
            ]
            .map(U64::new),
            NONE,
        ),
        Err(error) => ([U64::new(0); 20], problem(error)?),
    };
    let (tasks, tasks_problem) = match &runtime.tasks {
        Ok(tasks) => (tasks.encode().map(U64::new), NONE),
        Err(error) => ([U64::new(0); NodeTasks::WORDS], problem(error)?),
    };
    let (entry_stack, entry_stack_problem) = match &runtime.entry_stack {
        Ok(offset) => (*offset, NONE),
        Err(error) => (0, problem(error)?),
    };

    Ok(V8RuntimeRecord {
        major: runtime.version.major.into(),
        minor: runtime.version.minor.into(),
        build: runtime.version.build.into(),
        patch: runtime.version.patch.into(),
        flags: runtime.flags.into(),
        reserved: 0.into(),
        problem: layout_problem.into(),
        dispatch_kind: dispatch_kind.into(),
        dispatch_reserved: 0.into(),
        dispatch_problem: dispatch_problem.into(),
        dispatch_address: dispatch_address.into(),
        dispatch_offset: dispatch_offset.into(),
        blob_problem: blob_problem.into(),
        blob,
        node_problem: node_problem.into(),
        node,
        inspector_problem: inspector_problem.into(),
        inspector,
        tasks_problem: tasks_problem.into(),
        tasks,
        entry_stack_problem: entry_stack_problem.into(),
        entry_stack: entry_stack.into(),
        offsets: layout.offsets.map(U32::new),
        constants: layout.constants.map(I64::new),
    })
}

fn validate_record(record: &V8RuntimeRecord, string_count: usize) -> Result<(), String> {
    if record.flags.get() & !DYNAMIC_SYMBOLS != 0
        || record.reserved.get() != 0
        || record.dispatch_reserved.get() != 0
    {
        return Err("the V8 runtime sets flags it does not define".to_owned());
    }

    for problem in [
        record.problem.get(),
        record.dispatch_problem.get(),
        record.blob_problem.get(),
        record.node_problem.get(),
        record.inspector_problem.get(),
        record.tasks_problem.get(),
        record.entry_stack_problem.get(),
    ] {
        if problem != NONE && (problem as usize) >= string_count {
            return Err(format!("the V8 runtime's problem {problem} is no string"));
        }
    }

    let inspector = &record.inspector;
    let mut target_sites = [
        inspector[14].get(),
        inspector[16].get(),
        inspector[17].get(),
        inspector[18].get(),
        inspector[19].get(),
    ];
    target_sites.sort_unstable();
    if record.inspector[1].get() > 1
        || (record.inspector[8].get() == 0) != (record.inspector[9].get() == 0)
        || (record.inspector[10].get() == 0
            && record.inspector[11..14]
                .iter()
                .any(|value| value.get() != 0))
        || (record.inspector_problem.get() == NONE
            && (record.inspector[15].get() > 4096
                || target_sites[0] == 0
                || target_sites
                    .windows(2)
                    .any(|pair| matches!(pair, [a, b] if a == b))))
        || (record.inspector_problem.get() != NONE
            && record.inspector.iter().any(|value| value.get() != 0))
    {
        return Err("the V8 runtime has an invalid Node inspector layout".to_owned());
    }

    let kind = record.dispatch_kind.get();
    let address = record.dispatch_address.get();
    let offset = record.dispatch_offset.get();
    let dispatch_valid = match kind {
        DISPATCH_NONE => address == 0 && offset == 0,
        DISPATCH_ISOLATE => address == 0 && record.dispatch_problem.get() == NONE,
        DISPATCH_GROUP => record.dispatch_problem.get() == NONE,
        _ => false,
    };
    if !dispatch_valid {
        return Err(format!(
            "the V8 runtime's dispatch table of kind {kind} at {address:#x}+{offset:#x} \
             is not one this format defines"
        ));
    }

    if record.blob_problem.get() != NONE && record.blob.iter().any(|at| at.get() != 0) {
        return Err("the V8 runtime places its embedded blob and says it cannot".to_owned());
    }

    if record.entry_stack_problem.get() != NONE && record.entry_stack.get() != 0 {
        return Err("the V8 runtime places its isolates' entries and says it cannot".to_owned());
    }

    if record.node_problem.get() != NONE && record.node.iter().any(|number| number.get() != 0) {
        return Err("the V8 runtime gives a Node release and says it cannot".to_owned());
    }

    let tasks = record.tasks.map(U64::get);
    if (record.tasks_problem.get() != NONE && tasks.iter().any(|word| *word != 0))
        || tasks[10] > 1
        || (tasks[10] == 0 && tasks[11..16].iter().any(|word| *word != 0))
    {
        return Err("the V8 runtime has an invalid Node task layout".to_owned());
    }

    Ok(())
}

fn decode_record(record: &V8RuntimeRecord, strings: &[Arc<str>]) -> V8Runtime {
    let problem = |id: u32| -> Arc<str> {
        debug_assert!(
            (id as usize) < strings.len(),
            "validation checked the V8 runtime's problem {id} names a string",
        );
        strings
            .get(id as usize)
            .cloned()
            .unwrap_or_else(|| Arc::from(""))
    };
    let layout = match record.problem.get() {
        NONE => Ok(V8Layout {
            offsets: record.offsets.map(U32::get),
            constants: record.constants.map(I64::get),
        }),
        id => Err(problem(id)),
    };
    let offset = record.dispatch_offset.get();
    let dispatch_table = match (record.dispatch_problem.get(), record.dispatch_kind.get()) {
        (NONE, DISPATCH_ISOLATE) => Ok(Some(DispatchTable::Isolate { offset })),
        (NONE, DISPATCH_GROUP) => Ok(Some(DispatchTable::Group {
            group: ImageAddress::new(record.dispatch_address.get()),
            offset,
        })),
        (NONE, kind) => {
            debug_assert_eq!(
                kind, DISPATCH_NONE,
                "validation checked the V8 runtime's dispatch table kind {kind} is defined",
            );
            Ok(None)
        }
        (id, kind) => {
            debug_assert_eq!(
                kind, DISPATCH_NONE,
                "validation checked a dispatch table of kind {kind} has no problem {id}",
            );
            Err(problem(id))
        }
    };
    let [code, code_size, data, data_size] = record.blob.map(|at| ImageAddress::new(at.get()));
    let embedded_blob = match record.blob_problem.get() {
        NONE => Ok(EmbeddedBlob {
            code,
            code_size,
            data,
            data_size,
        }),
        id => Err(problem(id)),
    };
    let [major, minor, patch] = record.node.map(U32::get);
    let node = match record.node_problem.get() {
        NONE => Ok(NodeRelease {
            major,
            minor,
            patch,
        }),
        id => Err(problem(id)),
    };
    let inspector = match record.inspector_problem.get() {
        NONE => Ok(NodeInspector::decode(record.inspector.map(U64::get))),
        id => Err(problem(id)),
    };
    let tasks = match record.tasks_problem.get() {
        NONE => Ok(NodeTasks::decode(record.tasks.map(U64::get))),
        id => Err(problem(id)),
    };
    let entry_stack = match record.entry_stack_problem.get() {
        NONE => Ok(record.entry_stack.get()),
        id => Err(problem(id)),
    };

    V8Runtime {
        version: V8Version {
            major: record.major.get(),
            minor: record.minor.get(),
            build: record.build.get(),
            patch: record.patch.get(),
        },
        flags: record.flags.get(),
        layout,
        dispatch_table,
        embedded_blob,
        node,
        inspector,
        tasks,
        entry_stack,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{InspectorStartup, InspectorTargets, UvPool};

    fn pack(record: &V8RuntimeRecord, strings: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(record.as_bytes());
        out.extend_from_slice(&u32::try_from(strings.len()).unwrap().to_le_bytes());
        for text in strings {
            out.extend_from_slice(&u32::try_from(text.len()).unwrap().to_le_bytes());
            out.extend_from_slice(text.as_bytes());
        }
        out
    }

    fn encoded_inspector() -> (V8RuntimeRecord, Vec<&'static str>) {
        let runtime = V8Runtime {
            version: V8Version::default(),
            flags: 0,
            layout: Err("no layout".into()),
            dispatch_table: Ok(None),
            embedded_blob: Err("no blob".into()),
            node: Err("no release".into()),
            inspector: Ok(NodeInspector {
                registry: ImageAddress::new(0x10),
                signal_handler: ImageAddress::new(0x20),
                vector: false,
                io: 8,
                host_port: 16,
                host: 0,
                port: 32,
                id: 40,
                close: None,
                startup: None,
                targets: InspectorTargets {
                    entry: ImageAddress::new(0x30),
                    source: 160,
                    hidden: [0x40, 0x50, 0x60].map(ImageAddress::new),
                    upgrade: ImageAddress::new(0x70),
                },
            }),
            tasks: Err("no tasks".into()),
            entry_stack: Err("no entry stack".into()),
        };
        let mut owned = Vec::new();
        let record = encode_record(&mut owned, &runtime).unwrap();
        let strings: Vec<&'static str> = vec![
            "no layout",
            "no blob",
            "no release",
            "no tasks",
            "no entry stack",
        ];
        (record, strings)
    }

    #[test]
    fn validation_rejects_an_inspector_startup_without_its_first_wait() {
        let (record, strings) = encoded_inspector();
        assert!(V8Runtime::decode(&pack(&record, &strings)).is_ok());

        for word in 11..14 {
            let (mut record, strings) = encoded_inspector();
            record.inspector[word] = 0x80.into();
            let refusal = V8Runtime::decode(&pack(&record, &strings)).unwrap_err();
            assert!(
                refusal.contains("invalid Node inspector layout"),
                "inspector word {word}: {refusal}",
            );
        }
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one round trip for each part of a runtime"
    )]
    fn a_v8_runtime_reads_back_with_its_layout_or_its_problem() {
        let mut layout = V8Layout::default();
        layout.set_field(Field::JSFunctionSharedFunctionInfo, 32);
        layout.set_field(Field::ScriptSource, 0x1_0000_0000);
        layout.set_constant(Constant::OffFpFunction, -16);
        layout.set_constant(Constant::ScriptType, 166);
        let runtime = V8Runtime {
            version: V8Version {
                major: 14,
                minor: 6,
                build: 202,
                patch: 33,
            },
            flags: DYNAMIC_SYMBOLS,
            layout: Ok(layout),
            dispatch_table: Ok(Some(DispatchTable::Group {
                group: ImageAddress::new(0x6bb_c928),
                offset: 0x3270,
            })),
            embedded_blob: Ok(EmbeddedBlob {
                code: ImageAddress::new(0x10),
                code_size: ImageAddress::new(0x18),
                data: ImageAddress::new(0x20),
                data_size: ImageAddress::new(0x28),
            }),
            node: Ok(NodeRelease {
                major: 26,
                minor: 12,
                patch: 1,
            }),
            inspector: Err("the fixture has no native inspector".into()),
            tasks: Err("the fixture has no Node tasks".into()),
            entry_stack: Ok(0xffe0),
        };
        let round_trip = |rt: &V8Runtime| V8Runtime::decode(&rt.encode().unwrap()).unwrap();

        let read = round_trip(&runtime);
        assert_eq!(read, runtime);
        assert_eq!(read.version.to_string(), "14.6.202.33");
        let layout = read.layout.unwrap();
        assert_eq!(layout.field(Field::JSFunctionSharedFunctionInfo), Some(32));
        assert_eq!(layout.field(Field::ScriptSource), None, "past a u32");
        assert_eq!(layout.field(Field::JSFunctionCode), None);
        assert_eq!(layout.constant(Constant::OffFpFunction), Some(-16));
        assert_eq!(layout.constant(Constant::ScriptType), Some(166));
        assert_eq!(layout.constant(Constant::FrameTurbofan), None);

        let refused = V8Runtime {
            layout: Err("V8 12.3 has no layout in this build of microscope".into()),
            dispatch_table: Err("names no js_dispatch_table_address".into()),
            embedded_blob: Err("names no GetEmbeddedCodeRange".into()),
            node: Err("names no napi_get_node_version".into()),
            inspector: Err("names no native inspector registry".into()),
            tasks: Err("names no GetCurrentContext".into()),
            entry_stack: Err("names no v8::Isolate::IsInUse".into()),
            ..runtime
        };
        assert_eq!(round_trip(&refused), refused);
        for dispatch_table in [Ok(None), Ok(Some(DispatchTable::Isolate { offset: 0x268 }))] {
            let other = V8Runtime {
                dispatch_table,
                ..runtime.clone()
            };
            assert_eq!(round_trip(&other), other);
        }
        for close in [
            None,
            Some((ImageAddress::new(0x100), ImageAddress::new(0x200))),
        ] {
            let other = V8Runtime {
                inspector: Ok(NodeInspector {
                    registry: ImageAddress::new(0x300),
                    signal_handler: ImageAddress::new(0x400),
                    vector: true,
                    io: 24,
                    host_port: 32,
                    host: 40,
                    port: 72,
                    id: 184,
                    close,
                    startup: Some(InspectorStartup {
                        before_wait: ImageAddress::new(0x500),
                        after_wait: ImageAddress::new(0x505),
                        check: ImageAddress::new(0x600),
                        async_offset: 192,
                    }),
                    targets: InspectorTargets {
                        entry: ImageAddress::new(0x700),
                        source: 160,
                        hidden: [0x800, 0x900, 0xa00].map(ImageAddress::new),
                        upgrade: ImageAddress::new(0xb00),
                    },
                }),
                ..runtime.clone()
            };
            assert_eq!(round_trip(&other), other);
        }
        for pool in [
            None,
            Some(UvPool {
                threads: ImageAddress::new(0xc00),
                nthreads: ImageAddress::new(0xc08),
                idle_threads: ImageAddress::new(0xc10),
                cond: ImageAddress::new(0xc18),
                mutex: ImageAddress::new(0xc20),
            }),
        ] {
            let other = V8Runtime {
                tasks: Ok(NodeTasks {
                    current_context: 0x158,
                    environment_slot: 0x10f,
                    tag_slot: 0x147,
                    context_tag: ImageAddress::new(0xd00),
                    principal_realm: 0xbc8,
                    timers_callback: 0x288,
                    provider_type: 0x30,
                    provider_names: ImageAddress::new(0xe00),
                    async_id: 0x38,
                    object_wrapper: 0x28,
                    nodedbg: std::array::from_fn(|at| ImageAddress::new(0xf00 + 8 * at as u64)),
                    pool,
                }),
                ..runtime.clone()
            };
            assert_eq!(round_trip(&other), other);
        }
    }

    #[test]
    fn validation_rejects_a_v8_runtime_that_names_nothing() {
        let record = |problem: u32| V8RuntimeRecord {
            major: 14.into(),
            minor: 6.into(),
            build: 0.into(),
            patch: 0.into(),
            flags: 0.into(),
            reserved: 0.into(),
            problem: problem.into(),
            dispatch_kind: 0.into(),
            dispatch_reserved: 0.into(),
            dispatch_problem: u32::MAX.into(),
            dispatch_address: 0.into(),
            dispatch_offset: 0.into(),
            blob_problem: u32::MAX.into(),
            blob: [0.into(); 4],
            node_problem: u32::MAX.into(),
            node: [0.into(); 3],
            inspector_problem: u32::MAX.into(),
            inspector: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 160, 2, 3, 4, 5]
                .map(Into::into),
            tasks_problem: u32::MAX.into(),
            tasks: [0.into(); NodeTasks::WORDS],
            entry_stack_problem: u32::MAX.into(),
            entry_stack: 0.into(),
            offsets: [u32::MAX.into(); Field::COUNT],
            constants: [i64::MIN.into(); Constant::COUNT],
        };

        let refusal = |rec: V8RuntimeRecord, strings: &[&str]| {
            V8Runtime::decode(&pack(&rec, strings)).unwrap_err()
        };

        assert!(refusal(record(7), &[]).contains("is no string"));
        let mut flagged = record(u32::MAX);
        flagged.flags = 2.into();
        assert!(refusal(flagged, &[]).contains("flags it does not define"));
        let mut bad_inspector = record(u32::MAX);
        bad_inspector.inspector[8] = 8.into();
        assert!(refusal(bad_inspector, &[]).contains("invalid Node inspector layout"));
        let mut bad_kind = record(u32::MAX);
        bad_kind.dispatch_kind = 3.into();
        assert!(refusal(bad_kind, &[]).contains("dispatch table of kind 3"));

        let mut both = record(u32::MAX);
        both.blob = [8.into(); 4];
        both.blob_problem = 0.into();
        let refused = refusal(both, &["no accessor"]);
        assert!(
            refused.contains("places its embedded blob and says it cannot"),
            "{refused}"
        );
    }
}
