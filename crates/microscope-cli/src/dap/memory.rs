use microscope_engine::{InstructionContent, MemoryReadCompletion, StopContext, VirtualAddress};
use serde_json::{Map, Value, json};

use crate::present::disassembly::{self, DisassemblyWindow as Decoded, WindowError};

use super::protocol::{
    self, Binary, DisassembleArguments, ErrorBody, ReadMemoryArguments, WriteMemoryArguments,
};

use super::session::{Answer, Session, error, parse};

const MAX_READ: u64 = 1024 * 1024;

const READ_CHUNK: u64 = 64 * 1024;

const MAX_INSTRUCTIONS: i64 = 16 * 1024;

impl Session {
    #[expect(
        clippy::indexing_slicing,
        reason = "the body is a JSON object built here, and indexing an object by key inserts"
    )]
    pub(super) async fn read_memory(&self, arguments: Value) -> Result<Answer, ErrorBody> {
        let arguments = parse::<ReadMemoryArguments>(arguments, "readMemory arguments")?;
        self.current_stop()?;
        let address = reference(&arguments.memory_reference, arguments.offset)?;
        let requested = u64::try_from(arguments.count)
            .map_err(|_| ErrorBody::new("the byte count must not be negative"))?
            .min(MAX_READ);
        let handle = self.target_handle()?;
        let mut bytes = Vec::new();
        let mut unreadable = 0;

        while (bytes.len() as u64) < requested {
            let next = address.saturating_add(bytes.len() as u64);
            let count = (requested - bytes.len() as u64).min(READ_CHUNK);
            let read = handle
                .read_memory(VirtualAddress::new(next), count)
                .await
                .map_err(error)?;
            bytes.extend_from_slice(&read.bytes);
            if let MemoryReadCompletion::Incomplete { next_address, .. } = read.completion {
                let page_size = microscope_engine::target_page_size(handle.target());
                let page_end = (next_address.get() / page_size + 1) * page_size;
                unreadable = (page_end - next_address.get()).min(requested - bytes.len() as u64);
                break;
            }
        }

        let mut body = json!({"address": format!("{address:#x}")});
        if unreadable != 0 {
            body["unreadableBytes"] = unreadable.into();
        }

        Ok(Answer {
            body,
            binary: Some(Binary {
                field: "data",
                bytes,
            }),
        })
    }

    pub(super) async fn write_memory(&mut self, arguments: Value) -> Result<Value, ErrorBody> {
        let arguments = parse::<WriteMemoryArguments>(arguments, "writeMemory arguments")?;
        self.current_stop()?;
        let address = reference(&arguments.memory_reference, arguments.offset)?;
        let bytes =
            unbase64(&arguments.data).ok_or_else(|| ErrorBody::new("the data is not base64"))?;
        let handle = self.target_handle()?;
        let written = handle
            .write_memory(VirtualAddress::new(address), &bytes)
            .await
            .map_err(error)?;
        if written != bytes.len() as u64 && arguments.allow_partial != Some(true) {
            return Err(ErrorBody::new(format!(
                "only {written} of {} bytes could be written at {address:#x}",
                bytes.len()
            )));
        }

        self.forget_reads();

        if self.support().memory_events {
            self.client
                .event(
                    "memory",
                    json!({"memoryReference": format!("{address:#x}"), "offset": 0, "count": written}),
                )
                .await?;
        }

        self.invalidate_values().await;
        Ok(json!({"offset": 0, "bytesWritten": written}))
    }

    pub(super) async fn disassemble(&mut self, arguments: Value) -> Result<Value, ErrorBody> {
        let arguments = parse::<DisassembleArguments>(arguments, "disassemble arguments")?;
        let stop = self.current_stop()?;
        let anchor = reference(&arguments.memory_reference, arguments.offset)?;
        if !(0..=MAX_INSTRUCTIONS).contains(&arguments.instruction_count) {
            return Err(ErrorBody::new(format!(
                "the instruction count must be between 0 and {MAX_INSTRUCTIONS}"
            )));
        }

        if arguments.instruction_count == 0 {
            return Ok(json!({"instructions": []}));
        }

        let first = arguments.instruction_offset.unwrap_or(0);
        let plan = Plan::new(first, arguments.instruction_count);
        let context = stop.innermost();
        let handle = self.target_handle()?;
        let instructions = self.decode(context, anchor, plan).await?;
        let modules = handle.loaded_modules().await.map_err(error)?;
        let program_counter = self.program_counter(context).await;
        let mut rows = Vec::with_capacity(plan.count);
        let mut previous_file = None;

        for row in plan.rows(&instructions) {
            let instruction = match row {
                Row::Padding(address) => {
                    rows.push(json!({
                        "address": format!("{address:#x}"),
                        "instruction": "??",
                        "presentationHint": "invalid",
                    }));
                    previous_file = None;
                    continue;
                }
                Row::Instruction(instruction) => instruction,
            };

            let row = self
                .instruction_row(instruction, program_counter, &modules, &mut previous_file)
                .await;
            rows.push(row);
        }

        Ok(json!({"instructions": rows}))
    }

    async fn instruction_row(
        &mut self,
        instruction: &microscope_engine::DisassembledInstruction,
        program_counter: Option<VirtualAddress>,
        modules: &microscope_engine::LoadedModuleSnapshot,
        previous_file: &mut Option<(microscope_engine::ModuleId, microscope_engine::SourceFileId)>,
    ) -> Value {
        let module = instruction
            .location
            .module
            .as_ref()
            .map(|module| module.module);
        let mut body = Map::new();
        body.insert(
            "address".to_owned(),
            format!("{:#x}", instruction.address.get()).into(),
        );
        body.insert(
            "instructionBytes".to_owned(),
            disassembly::instruction_bytes(&instruction.bytes).into(),
        );
        let text = disassembly::instruction_content_text(
            &instruction.content,
            Some(instruction.address) == program_counter,
            module,
            modules,
            crate::present::terminal::Renderer::new(false),
            "(truncated)",
        );

        if !matches!(instruction.content, InstructionContent::Decoded(_)) {
            body.insert("presentationHint".to_owned(), "invalid".into());
        }

        body.insert("instruction".to_owned(), text.into());

        if let Some(name) = disassembly::instruction_symbol_name(instruction) {
            body.insert("symbol".to_owned(), name.into());
        }

        if let (Some(source), Some(module)) = (&instruction.source, module)
            && let Some(image) = self.image(module).await
            && let Some(file) = image.source_file(source.file)
        {
            if *previous_file != Some((module, source.file)) {
                body.insert(
                    "location".to_owned(),
                    super::sources::source_json(&self.local_path(&file.path)),
                );
                *previous_file = Some((module, source.file));
            }

            body.insert(
                "line".to_owned(),
                self.line_to_client(source.line.get()).into(),
            );
            if let Some(column) = source.column {
                body.insert(
                    "column".to_owned(),
                    self.column_to_client(column.get()).into(),
                );
            }
        } else {
            *previous_file = None;
        }

        Value::Object(body)
    }

    async fn decode(
        &self,
        context: StopContext,
        anchor: u64,
        plan: Plan,
    ) -> Result<Decoded, ErrorBody> {
        let handle = self.target_handle()?;
        let view = handle.at(context);
        disassembly::decode_window(
            &view,
            VirtualAddress::new(anchor),
            plan.before,
            plan.after,
            self.syntax(),
        )
        .await
        .map_err(|err| match err {
            WindowError::Debugger(err) => error(err),
            WindowError::NotAWindow => ErrorBody::new(err.to_string()),
        })
    }

    async fn program_counter(&mut self, context: StopContext) -> Option<VirtualAddress> {
        let stop = self.current_stop().ok()?;
        let trace = self.backtrace(&stop, context.execution).await.ok()?;
        trace.frames.first().and_then(|frame| frame.instruction)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Plan {
    first: i64,
    count: usize,

    before: usize,
    after: usize,
}

enum Row<'a> {
    Instruction(&'a microscope_engine::DisassembledInstruction),

    Padding(u64),
}

impl Plan {
    fn new(first: i64, count: i64) -> Self {
        let reach = i128::from(MAX_INSTRUCTIONS);
        let end = i128::from(first) + i128::from(count);
        Self {
            first,
            count: usize::try_from(count).unwrap_or(0),
            before: usize::try_from((-i128::from(first)).clamp(0, reach)).unwrap_or(0),
            after: usize::try_from(end.clamp(0, reach)).unwrap_or(0),
        }
    }

    fn rows<'a>(&self, decoded: &'a Decoded) -> impl Iterator<Item = Row<'a>> + 'a {
        let instructions = &decoded.instructions;
        let anchor = i128::try_from(decoded.anchor).unwrap_or(i128::MAX);
        let length = i128::try_from(instructions.len()).unwrap_or(i128::MAX);
        let first = i128::from(self.first);
        (0..self.count).map(move |row| {
            let index = anchor + first + i128::try_from(row).unwrap_or(i128::MAX);
            if let Some(instruction) = usize::try_from(index)
                .ok()
                .and_then(|index| instructions.get(index))
            {
                return Row::Instruction(instruction);
            }

            Row::Padding(padding_address(
                instructions,
                index,
                length,
                decoded.address,
            ))
        })
    }
}

fn padding_address(
    instructions: &[microscope_engine::DisassembledInstruction],
    index: i128,
    length: i128,
    anchor: u64,
) -> u64 {
    let distance = |distance: u128| u64::try_from(distance).unwrap_or(u64::MAX);
    match (instructions.first(), instructions.last()) {
        (Some(first), _) if index < 0 => first
            .address
            .get()
            .saturating_sub(distance(index.unsigned_abs())),
        (_, Some(last)) => last
            .end()
            .get()
            .saturating_add(distance(u128::try_from(index - length).unwrap_or(0))),
        _ if index < 0 => anchor.saturating_sub(distance(index.unsigned_abs())),
        _ => anchor.saturating_add(distance(index.unsigned_abs())),
    }
}

fn reference(reference: &str, offset: Option<i64>) -> Result<u64, ErrorBody> {
    protocol::address(reference)
        .and_then(|address| protocol::offset(address, offset))
        .ok_or_else(|| {
            ErrorBody::new(format!(
                "invalid memory reference '{reference}' with offset {}",
                offset.unwrap_or(0)
            ))
        })
}

fn unbase64(text: &str) -> Option<Vec<u8>> {
    let value = |byte: u8| match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };

    let digits = text.trim().trim_end_matches('=').as_bytes();
    let mut bytes = Vec::with_capacity(digits.len() * 3 / 4);

    for chunk in digits.chunks(4) {
        if chunk.len() == 1 {
            return None;
        }

        let word = chunk
            .iter()
            .enumerate()
            .try_fold(0_u32, |word, (index, digit)| {
                Some(word | u32::from(value(*digit)?) << (18 - 6 * index))
            })?;
        let decoded = word.to_be_bytes();
        bytes.extend_from_slice(decoded.get(1..chunk.len())?);
    }

    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::super::protocol::base64;
    use super::*;
    use proptest::prelude::*;

    fn offset() -> impl Strategy<Value = i64> {
        prop_oneof![
            prop::sample::select(vec![
                i64::MIN,
                i64::MIN + 1,
                i64::MAX,
                i64::MAX - 1,
                0,
                -1,
                1
            ]),
            -100..100_i64,
            any::<i64>(),
        ]
    }

    fn decoded() -> impl Strategy<Value = Decoded> {
        (
            prop_oneof![Just(0_u64), 0..1_u64 << 48],
            prop::collection::vec(1..16_u64, 0..40),
        )
            .prop_flat_map(|(base, lengths)| {
                let count = lengths.len();
                (Just(base), Just(lengths), 0..=count)
            })
            .prop_map(|(base, lengths, anchor)| {
                let mut address = base;
                let instructions = lengths
                    .iter()
                    .map(|&length| {
                        let instruction = microscope_engine::DisassembledInstruction {
                            address: VirtualAddress::new(address),
                            bytes: vec![0x90; usize::try_from(length).expect("small")].into(),
                            content: InstructionContent::Invalid,
                            location: microscope_engine::AddressDescription {
                                address: VirtualAddress::new(address),
                                module: None,
                            },
                            source: None,
                        };
                        address += length;
                        instruction
                    })
                    .collect::<Vec<_>>();
                let anchor_address = instructions
                    .get(anchor)
                    .map_or(address, |instruction| instruction.address.get());
                Decoded {
                    address: anchor_address,
                    instructions,
                    anchor,
                }
            })
    }

    proptest! {
        /// A plan gives exactly `count` rows in address order, each the
        /// instruction its offset from the anchor names or padding, and
        /// asks for instructions it can show, but no more than a request
        /// may.
        #[test]
        fn disassembly_plans_give_each_row_its_instruction(
            first in offset(),
            count in 0..=64_i64,
            decoded in decoded(),
        ) {
            let plan = Plan::new(first, count);
            let cap = usize::try_from(MAX_INSTRUCTIONS).expect("small");
            prop_assert!(plan.before <= cap && plan.after <= cap, "{plan:?}");
            for row in 0..count {
                let offset = i128::from(first) + i128::from(row);
                let wanted = if offset < 0 { usize::try_from(-offset).ok().map(|o| o <= plan.before) } else { usize::try_from(offset).ok().map(|o| o < plan.after) };
                if offset.unsigned_abs() < cap as u128 {
                    prop_assert_eq!(wanted, Some(true), "{:?} misses offset {}", plan, offset);
                }
            }

            let rows = plan.rows(&decoded).collect::<Vec<_>>();
            prop_assert_eq!(rows.len(), usize::try_from(count).expect("small"));

            let mut previous = 0;
            for (row, shown) in rows.iter().enumerate() {
                let index = i128::try_from(decoded.anchor).expect("small") + i128::from(first) + i128::try_from(row).expect("small");
                let expected = usize::try_from(index).ok().and_then(|index| decoded.instructions.get(index));
                let address = match (shown, expected) {
                    (Row::Instruction(instruction), Some(expected)) => {
                        prop_assert_eq!(instruction.address, expected.address);
                        instruction.address.get()
                    }
                    (Row::Padding(address), None) => *address,
                    _ => {
                        prop_assert!(false, "row {} at index {} is the wrong kind", row, index);
                        0
                    }
                };

                prop_assert!(address >= previous, "row {} at {:#x} is before {:#x}", row, address, previous);
                previous = address;
            }
        }
    }

    #[test]
    fn far_offsets_give_padding_without_decoding_without_bound() {
        let instruction = microscope_engine::DisassembledInstruction {
            address: VirtualAddress::new(0),
            bytes: vec![0x90].into(),
            content: InstructionContent::Invalid,
            location: microscope_engine::AddressDescription {
                address: VirtualAddress::new(0),
                module: None,
            },
            source: None,
        };
        let decoded = Decoded {
            address: 1,
            instructions: vec![instruction],
            anchor: 1,
        };

        let plan = Plan::new(i64::MAX, 1);
        assert_eq!((plan.before, plan.after), (0, 16 * 1024));
        let rows = plan.rows(&decoded).collect::<Vec<_>>();
        assert!(matches!(rows[..], [Row::Padding(0x8000_0000_0000_0000)]));

        let plan = Plan::new(i64::MIN, 2);
        assert_eq!((plan.before, plan.after), (16 * 1024, 0));
        let rows = plan.rows(&decoded).collect::<Vec<_>>();
        assert!(matches!(rows[..], [Row::Padding(0), Row::Padding(0)]));
    }

    #[test]
    fn base64_matches_the_standard_encoding_and_rejects_malformed_text() {
        for (bytes, text) in [
            (&b""[..], ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"\xff\x00\xfe", "/wD+"),
        ] {
            assert_eq!(base64(bytes), text);
            assert_eq!(unbase64(text).as_deref(), Some(bytes));
        }

        assert_eq!(unbase64("Zg"), Some(b"f".to_vec()));
        assert_eq!(unbase64("Z"), None);
        assert_eq!(unbase64("Zm9v!"), None);
    }
}
