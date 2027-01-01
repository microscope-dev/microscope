use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use clap::Parser as _;
use microscope_visual::ThemeMode;
use proptest::prelude::*;
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};

use super::{
    APC_CHUNK_RAW_BYTES, EngineEvent, HIGH_BYTE_ID_MAX, HIGH_BYTE_ID_MIN, KeyEvent, KittyFormat,
    MouseEvent, MouseKind, PROBE_PNG_1X1, PROBE_TIMEOUT_MS, ProbeOutcome, ProtocolEngine,
    TermEvent, TerminalParser, clamp_inline_rows, encode_inline_frame, encode_inline_park_below,
    encode_transmit_apc, sanitize_terminal_text,
};

/// Minimal simulated terminal decoding Kitty APC chunks (`f=100` PNG or `f=32,o=z` zlib)
/// to verify exact inflated RGBA8 pixels and foreign-ID isolation.
#[derive(Clone, Debug, Default)]
struct SimTerminal {
    foreign_ids: Vec<u32>,
    images: BTreeMap<u32, SimImage>,
    pending_id: Option<u32>,
    pending_format: Option<u32>,
    pending_zlib: bool,
    pending_dims: (u32, u32),
    pending_grid: (u16, u16),
    pending_b64: Vec<u8>,
}

#[derive(Clone, Debug)]
struct SimImage {
    width: u32,
    height: u32,
    cols: u16,
    rows: u16,
    rgba: Vec<u8>,
}

impl SimTerminal {
    fn new_with_foreign(ids: Vec<u32>) -> Self {
        let mut t = Self::default();
        for id in ids {
            t.foreign_ids.push(id);
            t.images.insert(
                id,
                SimImage {
                    width: 1,
                    height: 1,
                    cols: 1,
                    rows: 1,
                    rgba: vec![1, 2, 3, 4],
                },
            );
        }
        t
    }

    fn feed_wire(&mut self, wire: &[u8]) -> Vec<u32> {
        let mut acked = Vec::new();
        let mut pos = 0;
        while pos < wire.len() {
            let Some(rel) = wire[pos..].windows(3).position(|w| w == b"\x1b_G") else {
                break;
            };
            let start = pos + rel + 3;
            let Some(end_rel) = wire[start..].windows(2).position(|w| w == b"\x1b\\") else {
                break;
            };
            let apc = &wire[start..start + end_rel];
            pos = start + end_rel + 2;
            if let Some(id) = self.process_apc(apc) {
                acked.push(id);
            }
        }
        acked
    }

    fn process_apc(&mut self, apc: &[u8]) -> Option<u32> {
        let text = std::str::from_utf8(apc).ok()?;
        let (meta, payload) = text.split_once(';').unwrap_or((text, ""));
        let mut action = None;
        let mut id = None;
        let mut format = None;
        let mut zlib = false;
        let mut more = false;
        let mut width = 0u32;
        let mut height = 0u32;
        let mut cols = 0u16;
        let mut rows = 0u16;
        let mut delete_sel = None;

        for kv in meta.split(',') {
            if let Some((k, v)) = kv.split_once('=') {
                match k {
                    "a" => action = Some(v),
                    "i" => id = v.parse::<u32>().ok(),
                    "f" => format = v.parse::<u32>().ok(),
                    "o" => zlib = v == "z",
                    "m" => more = v == "1",
                    "s" => width = v.parse::<u32>().unwrap_or(0),
                    "v" => height = v.parse::<u32>().unwrap_or(0),
                    "c" => cols = v.parse::<u16>().unwrap_or(0),
                    "r" => rows = v.parse::<u16>().unwrap_or(0),
                    "d" => delete_sel = Some(v),
                    _ => {}
                }
            }
        }

        if action == Some("d") {
            if delete_sel == Some("I")
                && let Some(del_id) = id
            {
                self.images.remove(&del_id);
            }
            return None;
        }
        if action == Some("q") {
            return id;
        }

        if self.pending_id.is_none() {
            assert_eq!(action, Some("T"), "chunk 0 must specify a=T");
            assert!(
                cols > 0 && rows > 0,
                "chunk 0 must pass c= and r= for point-scaled terminals"
            );
            self.pending_id = id;
            self.pending_format = format;
            self.pending_zlib = zlib;
            self.pending_dims = (width, height);
            self.pending_grid = (cols, rows);
            self.pending_b64.clear();
        } else {
            // Subsequent chunks MUST carry ONLY m=1 or m=0.
            assert!(
                meta == "m=1" || meta == "m=0",
                "continuation chunk must only carry m=0/1, got {meta:?}"
            );
        }

        assert!(
            payload.len() <= 4_096,
            "APC chunk base64 payload {} exceeds 4096",
            payload.len()
        );
        self.pending_b64.extend_from_slice(payload.as_bytes());

        if more {
            return None;
        }

        let finished_id = self.pending_id.take()?;
        let raw = BASE64
            .decode(&self.pending_b64)
            .expect("valid base64 across APC chunks");
        self.pending_b64.clear();

        let (rgba, w, h) = if self.pending_format == Some(100) {
            let (w, h, rgba) = microscope_visual::decode_rgba_png(&raw).expect("valid PNG");
            (rgba, w, h)
        } else if self.pending_format == Some(32) && self.pending_zlib {
            let out = microscope_visual::decode_rgba_zlib(&raw, 64 * 1024 * 1024)
                .expect("valid zlib RGBA8");
            (out, self.pending_dims.0, self.pending_dims.1)
        } else {
            panic!("unexpected format {:?}", self.pending_format);
        };

        self.images.insert(
            finished_id,
            SimImage {
                width: w,
                height: h,
                cols: self.pending_grid.0,
                rows: self.pending_grid.1,
                rgba,
            },
        );
        Some(finished_id)
    }
}

#[derive(Clone, Copy, Debug)]
enum Personality {
    GhosttyPng,
    ITermZlibOnly,
    SilentTimeout,
    Refusal,
    StaleDa1ThenGhostty,
    WrongIdNoiseThenPng,
}

#[derive(Clone, Debug)]
enum Transition {
    DeliverReplyChunk(usize),
    AdvanceClock(u64),
    SendFrame {
        width: u32,
        height: u32,
        cols: u16,
        rows: u16,
        ws_row: u16,
        seed: u8,
        foreign_ack_noise: bool,
    },
    DeleteAllOwned,
}

#[derive(Clone, Debug)]
struct RefState {
    personality: Personality,
    probe_done: bool,
    supported: bool,
    now_ms: u64,
    reply_len: usize,
    reply_cursor: usize,
    owned_count: usize,
}

fn reply_wire_for(personality: Personality, rgb_id: u32, png_id: u32) -> Vec<u8> {
    match personality {
        Personality::GhosttyPng => format!(
            "\x1b_Gi={rgb_id};OK\x1b\\\x1b_Gi={png_id};OK\x1b\\\x1b[?1016;2$y\x1b[6;36;18t\x1b[?997;1n\x1b[?0u\x1b[?62;22c"
        )
        .into_bytes(),
        Personality::ITermZlibOnly => format!(
            "\x1b_Gi={rgb_id};OK\x1b\\\x1b_Gi={png_id};EINVAL:unsupported\x1b\\\x1b[?997;2n\x1b[?62c"
        )
        .into_bytes(),
        Personality::SilentTimeout => Vec::new(),
        Personality::Refusal => format!(
            "\x1b_Gi={rgb_id};EINVAL:disabled\x1b\\\x1b_Gi={png_id};EINVAL:disabled\x1b\\\x1b[?62c"
        )
        .into_bytes(),
        Personality::StaleDa1ThenGhostty => format!(
            "\x1b[?62c\x1b_Gi={rgb_id};OK\x1b\\\x1b_Gi={png_id};OK\x1b\\\x1b[?62c"
        )
        .into_bytes(),
        Personality::WrongIdNoiseThenPng => format!(
            "\x1b_Gi=42;EINVAL:foreign\x1b\\\x1b_Gi={rgb_id};OK\x1b\\\x1b_Gi={png_id};OK\x1b\\\x1b[?62c"
        )
        .into_bytes(),
    }
}

struct ProtocolRefMachine;

impl ReferenceStateMachine for ProtocolRefMachine {
    type State = RefState;
    type Transition = Transition;

    fn init_state() -> BoxedStrategy<Self::State> {
        // Compute exact deterministic reply length matching `ProtocolSut::init_test`.
        let mut probe_engine = ProtocolEngine::with_deterministic_seed(0x1234_5678);
        let probe_wire = probe_engine.start_probe(0);
        let mut sim = SimTerminal::default();
        let ids = sim.feed_wire(&probe_wire);
        let (rgb_id, png_id) = (ids[0], ids[1]);

        prop_oneof![
            Just(Personality::GhosttyPng),
            Just(Personality::ITermZlibOnly),
            Just(Personality::SilentTimeout),
            Just(Personality::Refusal),
            Just(Personality::StaleDa1ThenGhostty),
            Just(Personality::WrongIdNoiseThenPng),
        ]
        .prop_map(move |personality| {
            let reply_len = reply_wire_for(personality, rgb_id, png_id).len();
            RefState {
                personality,
                probe_done: false,
                supported: false,
                now_ms: 0,
                reply_len,
                reply_cursor: 0,
                owned_count: 0,
            }
        })
        .boxed()
    }

    fn transitions(state: &Self::State) -> BoxedStrategy<Self::Transition> {
        if !state.probe_done {
            if state.reply_len == 0 {
                (1u64..=160).prop_map(Transition::AdvanceClock).boxed()
            } else {
                prop_oneof![
                    // Include small 1..16 byte splits and large 1..4097 byte splits.
                    (1usize..=16).prop_map(Transition::DeliverReplyChunk),
                    (1usize..=4_097).prop_map(Transition::DeliverReplyChunk),
                    (1u64..=30).prop_map(Transition::AdvanceClock),
                ]
                .boxed()
            }
        } else if state.supported {
            prop_oneof![
                (
                    // Include wide varied frames crossing the 3,072-byte multi-chunk boundary.
                    prop_oneof![1u32..=64, 96u32..=160],
                    prop_oneof![1u32..=48, 48u32..=80],
                    10u16..=120,
                    1u16..=30,
                    2u16..=40,
                    any::<u8>(),
                    any::<bool>(),
                )
                    .prop_map(
                        |(width, height, cols, rows, ws_row, seed, foreign_ack_noise)| {
                            Transition::SendFrame {
                                width,
                                height,
                                cols,
                                rows,
                                ws_row,
                                seed,
                                foreign_ack_noise,
                            }
                        }
                    ),
                Just(Transition::DeleteAllOwned),
            ]
            .boxed()
        } else {
            Just(Transition::DeleteAllOwned).boxed()
        }
    }

    fn apply(mut state: Self::State, transition: &Self::Transition) -> Self::State {
        match *transition {
            Transition::AdvanceClock(dt) => {
                state.now_ms += dt;
                if !state.probe_done && state.now_ms >= PROBE_TIMEOUT_MS {
                    state.probe_done = true;
                    state.supported = false;
                }
            }
            Transition::DeliverReplyChunk(chunk_size) => {
                if !state.probe_done && state.reply_cursor < state.reply_len {
                    state.reply_cursor = (state.reply_cursor + chunk_size).min(state.reply_len);
                    if state.reply_cursor == state.reply_len {
                        state.probe_done = true;
                        state.supported = !matches!(
                            state.personality,
                            Personality::SilentTimeout | Personality::Refusal
                        );
                    }
                }
            }
            Transition::SendFrame { .. } => {
                if state.supported {
                    state.owned_count += 1;
                }
            }
            Transition::DeleteAllOwned => {
                state.owned_count = 0;
            }
        }
        state
    }
}

struct ProtocolSut {
    engine: ProtocolEngine,
    sim: SimTerminal,
    now_ms: u64,
    reply_queue: Vec<u8>,
    reply_cursor: usize,
    frames_sent: usize,
}

impl StateMachineTest for ProtocolSut {
    type SystemUnderTest = Self;
    type Reference = ProtocolRefMachine;

    fn init_test(ref_state: &<Self::Reference as ReferenceStateMachine>::State) -> Self {
        let mut engine = ProtocolEngine::with_deterministic_seed(0x1234_5678);
        let probe_wire = engine.start_probe(0);
        assert!(
            engine.owned_ids().is_empty(),
            "a=q query IDs must not be registered as stored owned_ids"
        );
        let mut sim = SimTerminal::new_with_foreign(vec![1, 42, 999]);
        let probe_ids = sim.feed_wire(&probe_wire);
        assert_eq!(probe_ids.len(), 2, "probe must emit rgb_id and png_id");
        let (rgb_id, png_id) = (probe_ids[0], probe_ids[1]);
        assert!((HIGH_BYTE_ID_MIN..=HIGH_BYTE_ID_MAX).contains(&rgb_id));
        assert!((HIGH_BYTE_ID_MIN..=HIGH_BYTE_ID_MAX).contains(&png_id));

        let reply_queue = reply_wire_for(ref_state.personality, rgb_id, png_id);

        Self {
            engine,
            sim,
            now_ms: 0,
            reply_queue,
            reply_cursor: 0,
            frames_sent: 0,
        }
    }

    fn apply(
        mut state: Self,
        ref_state: &<Self::Reference as ReferenceStateMachine>::State,
        transition: Transition,
    ) -> Self {
        match transition {
            Transition::DeliverReplyChunk(chunk_size) => {
                state.deliver_reply_chunk(ref_state.personality, chunk_size);
            }
            Transition::AdvanceClock(dt) => {
                state.now_ms += dt;
                let _ = state.engine.tick(state.now_ms);
                if matches!(ref_state.personality, Personality::SilentTimeout)
                    && state.now_ms >= PROBE_TIMEOUT_MS
                {
                    assert!(state.engine.capabilities().is_none());
                }
            }
            Transition::SendFrame {
                width,
                height,
                cols,
                rows,
                ws_row,
                seed,
                foreign_ack_noise,
            } => state.send_and_verify_frame(
                width,
                height,
                cols,
                rows,
                ws_row,
                seed,
                foreign_ack_noise,
            ),
            Transition::DeleteAllOwned => {
                let del_wire = state.engine.delete_all_owned();
                let _ = state.sim.feed_wire(&del_wire);
                assert!(state.engine.owned_ids().is_empty());
                for &fid in &[1u32, 42, 999] {
                    assert!(
                        state.sim.images.contains_key(&fid),
                        "foreign image ID {fid} was deleted!"
                    );
                }
            }
        }
        state
    }
}

impl ProtocolSut {
    fn deliver_reply_chunk(&mut self, personality: Personality, chunk_size: usize) {
        if self.reply_cursor >= self.reply_queue.len() {
            return;
        }
        let end = (self.reply_cursor + chunk_size).min(self.reply_queue.len());
        let slice = &self.reply_queue[self.reply_cursor..end];
        self.reply_cursor = end;
        for ev in self.engine.feed(slice, self.now_ms) {
            if let EngineEvent::ProbeFinished(outcome) = ev {
                match personality {
                    Personality::GhosttyPng
                    | Personality::StaleDa1ThenGhostty
                    | Personality::WrongIdNoiseThenPng => {
                        let ProbeOutcome::Supported(caps) = outcome else {
                            panic!("expected Supported for {personality:?}");
                        };
                        assert_eq!(caps.format, KittyFormat::Png);
                    }
                    Personality::ITermZlibOnly => {
                        let ProbeOutcome::Supported(caps) = outcome else {
                            panic!("expected Supported zlib fallback for iTerm2");
                        };
                        assert_eq!(caps.format, KittyFormat::ZlibRgba);
                        assert_eq!(caps.theme, ThemeMode::Light);
                    }
                    Personality::SilentTimeout | Personality::Refusal => {
                        assert_eq!(outcome, ProbeOutcome::Unsupported);
                    }
                }
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "proptest frame transition helper"
    )]
    fn send_and_verify_frame(
        &mut self,
        width: u32,
        height: u32,
        cols: u16,
        rows: u16,
        ws_row: u16,
        seed: u8,
        foreign_ack_noise: bool,
    ) {
        let Some(_caps) = self.engine.capabilities() else {
            return;
        };
        let mut rgba = vec![255u8; (width as usize) * (height as usize) * 4];
        for (i, px) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = seed.wrapping_add(u8::try_from((i.wrapping_mul(37)) % 251).unwrap_or(0));
            px[1] = seed
                .wrapping_mul(3)
                .wrapping_add(u8::try_from((i.wrapping_mul(17) / 3) % 256).unwrap_or(0));
            px[2] = seed ^ u8::try_from((i.wrapping_mul(53)) % 199).unwrap_or(0);
            px[3] = 255;
        }
        let prepared = self
            .engine
            .prepare_inline_frame(&rgba, width, height, cols, rows, ws_row)
            .expect("encode frame");
        let (id, placed_rows, wire) = prepared.expect("ws_row >= 2 must place");
        assert!(placed_rows <= ws_row.saturating_sub(1));
        assert!((HIGH_BYTE_ID_MIN..=HIGH_BYTE_ID_MAX).contains(&id));

        let acked = self.sim.feed_wire(&wire);
        assert_eq!(acked, vec![id]);
        let decoded = self.sim.images.get(&id).expect("decoded image stored");
        assert_eq!((decoded.width, decoded.height), (width, height));
        assert_eq!((decoded.cols, decoded.rows), (cols, placed_rows));
        assert_eq!(
            decoded.rgba, rgba,
            "inflated RGBA8 must match input byte-for-byte"
        );

        // Interleave foreign-ID error replies before our real ACK to ensure strict ID correlation.
        if foreign_ack_noise {
            let foreign_evs = self
                .engine
                .feed(b"\x1b_Gi=42;EINVAL:foreign\x1b\\", self.now_ms);
            assert!(
                foreign_evs.is_empty(),
                "foreign FrameAck must be ignored while awaiting id={id}"
            );
            assert_eq!(self.engine.inflight_id(), Some(id));
        }

        let reply = format!("\x1b_Gi={id};OK\x1b\\");
        let evs = self.engine.feed(reply.as_bytes(), self.now_ms);
        assert!(evs.iter().any(|e| matches!(
            e,
            EngineEvent::FrameAck {
                id: ack_id,
                ok: true,
                ..
            } if *ack_id == id
        )));
        self.frames_sent += 1;
    }
}

prop_state_machine! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn prop_protocol_engine_adversarial_terminals(sequential 1..12 => ProtocolSut);
}

#[test]
fn fit_drawing_in_device_pixels_and_pad_partial_cells() {
    let mut scene = microscope_visual::ResolvedScene {
        width: 320.0,
        height: 320.0,
        background: microscope_visual::Color::Rgb(0, 0, 0),
        caption: None,
        time_axis: None,
        bands: None,
        shapes: Vec::new(),
    };
    for (cols, rows, cell, expected, pixels) in [
        (112, 13, (13.0, 24.0), (24, 13), 312.0),
        (112, 13, (26.0, 48.0), (24, 13), 624.0),
        (16, 20, (9.0, 18.0), (16, 8), 144.0),
        (80, 1, (9.0, 18.0), (2, 1), 18.0),
    ] {
        let (w, h, scale) = super::fit_scene(&mut scene, cols, rows, cell);
        assert_eq!((w, h), expected);
        assert!(scale.mul_add(320.0, -pixels).abs() < 0.01);
    }

    // A 98px flame graph needs six 18px rows without stretching the text.
    scene.width = 612.0;
    scene.height = 98.0;
    let (cols, rows, scale) = super::fit_scene(&mut scene, 68, 17, (9.0, 18.0));
    assert_eq!((cols, rows), (68, 6));
    let image = microscope_visual::rasterize_scene(
        &scene,
        microscope_visual::RasterOptions {
            scale,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!((image.width, image.height), (612, 108));
}

#[test]
fn apc_chunk_boundaries_ws_row_clamping_and_sanitization_table() {
    // 1. APC chunk boundary table: 0, 1, 3071, 3072, 3073, 6144 raw bytes
    let chunk_cases: &[(usize, usize)] = &[
        (0, 1),
        (1, 1),
        (APC_CHUNK_RAW_BYTES - 1, 1),
        (APC_CHUNK_RAW_BYTES, 1),
        (APC_CHUNK_RAW_BYTES + 1, 2),
        (APC_CHUNK_RAW_BYTES * 2, 2),
        (APC_CHUNK_RAW_BYTES * 2 + 1, 3),
    ];
    for &(raw_len, expected_chunks) in chunk_cases {
        let payload: Vec<u8> = (0..raw_len)
            .map(|i| u8::try_from(i % 251).unwrap_or(0))
            .collect();
        let wire = encode_transmit_apc(0x0100_0042, KittyFormat::Png, 10, 10, 80, 20, &payload);
        let chunks: Vec<&str> = std::str::from_utf8(&wire)
            .expect("ascii wire")
            .split("\x1b_G")
            .skip(1)
            .map(|c| c.strip_suffix("\x1b\\").expect("ST terminator"))
            .collect();
        assert_eq!(chunks.len(), expected_chunks, "raw_len={raw_len}");
        let mut reassembled = Vec::new();
        for (idx, chunk) in chunks.iter().enumerate() {
            let (meta, b64) = chunk.split_once(';').expect("meta;b64");
            assert!(b64.len() <= 4_096, "chunk {idx} exceeded 4096 base64 chars");
            let is_last = idx + 1 == chunks.len();
            if idx == 0 {
                assert!(meta.contains("a=T,t=d,C=1,i=16777282,f=100,c=80,r=20"));
                assert!(meta.ends_with(if is_last { ",m=0" } else { ",m=1" }));
            } else {
                assert_eq!(meta, if is_last { "m=0" } else { "m=1" });
            }
            reassembled.extend_from_slice(&BASE64.decode(b64).expect("decode chunk"));
        }
        assert_eq!(
            reassembled, payload,
            "roundtrip mismatch for raw_len={raw_len}"
        );
    }

    // 2. ws_row inline clamping table: 0, 1, 2, 10, 50 rows
    let clamp_cases: &[(u16, u16, Option<u16>)] = &[
        (10, 0, None),
        (10, 1, None),
        (0, 20, None),
        (10, 2, Some(1)),
        (10, 10, Some(9)),
        (10, 50, Some(10)),
        (50, 24, Some(23)),
    ];
    for &(desired, ws_row, expected) in clamp_cases {
        assert_eq!(
            clamp_inline_rows(desired, ws_row),
            expected,
            "desired={desired}, ws_row={ws_row}"
        );
    }

    // 3. Inline frame emits exact \n * rows + CSI <rows> A\r prefix; park omits trailing \n.
    let frame = encode_inline_frame(0x0100_0001, KittyFormat::Png, 1, 1, 80, 5, &[1, 2, 3]);
    assert!(frame.starts_with(b"\n\n\n\n\n\x1b[5A\r\x1b_G"));
    assert_eq!(encode_inline_park_below(23), b"\x1b[23B\r");

    // 4. PROBE_PNG_1X1 decodes to exact 1x1 opaque black RGBA8 pixel.
    assert_eq!(
        microscope_visual::decode_rgba_png(PROBE_PNG_1X1).expect("valid PROBE_PNG_1X1"),
        (1, 1, vec![0, 0, 0, 255])
    );

    // 5. Control-byte sanitization table (C0, ESC, DEL, C1)
    assert_eq!(
        sanitize_terminal_text("main\x1b_Ga=d\x1b\\\x00\x07\u{009B}31m_ok\x7f\u{0394}"),
        "main_Ga=d\\31m_ok\u{0394}"
    );
}

#[test]
fn streaming_parser_handles_1_byte_splits_and_all_event_types() {
    let stream = concat!(
        "\x1b_Gi=16777216;OK\x1b\\",
        "\x1b[?1016;2$y",
        "\x1b[6;32;16t",
        "\x1b[4;768;1280t",
        "\x1b[?997;2n",
        "\x1b[?1u",
        "\x1b[?62;22c",
        "\x1b[<0;120;45M",
        "\x1b[<64;10;20M",
        "\x1b[A\x1b[B\x1b[H\x1b[5~\x1b[6~",
        "\x1b[113;5u", // Ctrl-Q in Kitty keyboard protocol
        "\x1b[200~hello\x1b[201~",
        "\u{0394}", // 2-byte UTF-8 Delta split byte-by-byte
    );

    let mut parser = TerminalParser::new();
    let mut events = Vec::new();
    for b in stream.as_bytes() {
        parser.feed(&[*b], &mut events);
    }

    assert_eq!(
        events,
        vec![
            TermEvent::KittyReply {
                id: Some(16_777_216),
                ok: true,
                message: "OK".to_owned(),
            },
            TermEvent::Decrqm {
                mode: 1016,
                value: 2,
            },
            TermEvent::CellPixelSize {
                height_px: 32,
                width_px: 16,
            },
            TermEvent::AreaPixelSize {
                height_px: 768,
                width_px: 1280,
            },
            TermEvent::ColorScheme { dark: false },
            TermEvent::KittyKeyboardFlags(1),
            TermEvent::Da1,
            TermEvent::Mouse(MouseEvent {
                kind: MouseKind::Press(0),
                x: 120,
                y: 45,
                modifiers: 0,
            }),
            TermEvent::Mouse(MouseEvent {
                kind: MouseKind::WheelUp,
                x: 10,
                y: 20,
                modifiers: 0,
            }),
            TermEvent::Key(KeyEvent::Up),
            TermEvent::Key(KeyEvent::Down),
            TermEvent::Key(KeyEvent::Home),
            TermEvent::Key(KeyEvent::PageUp),
            TermEvent::Key(KeyEvent::PageDown),
            TermEvent::Key(KeyEvent::Ctrl('q')),
            TermEvent::Paste("hello".to_owned()),
            TermEvent::Key(KeyEvent::Char('\u{0394}')),
        ]
    );

    // Regression: aborted APC followed immediately by DA1 (`ESC [ ? 62 c`) must emit Da1,
    // and an overflowed APC (> MAX_SEQ_BYTES) must be dropped cleanly on ST.
    let mut parser = TerminalParser::new();
    let mut recovery = Vec::new();
    parser.feed(b"\x1b_Gtruncated_without_st\x1b[?62c", &mut recovery);
    assert_eq!(recovery, vec![TermEvent::Da1]);

    recovery.clear();
    let mut huge_apc = b"\x1b_Gi=16777216;OK".to_vec();
    huge_apc.resize(super::MAX_SEQ_BYTES + 64, b'x');
    huge_apc.extend_from_slice(b"\x1b\\");
    parser.feed(&huge_apc, &mut recovery);
    assert!(recovery.is_empty(), "overflowed APC must be discarded");
}

#[test]
fn report_args_visual_flag_conflict_table() {
    #[derive(clap::Parser)]
    struct Wrapper {
        #[command(flatten)]
        report: crate::cli::profile::ReportArgs,
    }

    // Happy paths: --visual=inline with profile flags (--base, --focus, --tree, --invert, --waits)
    let ok_cases: &[&[&str]] = &[
        &["prog", "a.usprof", "--visual=inline"],
        &["prog", "a.usprof", "--visual=inline", "--base", "b.usprof"],
        &["prog", "a.usprof", "--visual=inline", "--focus", "work"],
        &["prog", "a.usprof", "--visual=inline", "--tree", "--invert"],
        &["prog", "a.usprof", "--visual=inline", "--waits"],
    ];
    for argv in ok_cases {
        Wrapper::try_parse_from(*argv)
            .unwrap_or_else(|e| panic!("expected valid argv {argv:?}: {e}"));
    }

    // Sad paths: --visual conflicts with json, pprof, runs, syscalls, syscall_filter, summary, disassemble
    let conflict_cases: &[&[&str]] = &[
        &["prog", "a.usprof", "--visual=inline", "--json"],
        &[
            "prog",
            "a.usprof",
            "--visual=inline",
            "--pprof",
            "out.pb.gz",
        ],
        &["prog", "a.usprof", "--visual=inline", "--runs"],
        &["prog", "a.usprof", "--visual=inline", "--syscalls"],
        &[
            "prog",
            "a.usprof",
            "--visual=inline",
            "--syscall-filter",
            "openat",
        ],
        &["prog", "a.usprof", "--visual=inline", "--summary"],
        &[
            "prog",
            "a.usprof",
            "--visual=inline",
            "--disassemble",
            "main",
        ],
    ];
    for argv in conflict_cases {
        assert!(
            Wrapper::try_parse_from(*argv).is_err(),
            "expected clap conflict for argv {argv:?}"
        );
    }
}

#[test]
fn record_args_visual_flag_conflict_table() {
    #[derive(clap::Parser)]
    struct Wrapper {
        #[command(flatten)]
        record: crate::cli::profile::RecordArgs,
    }

    // Happy paths: --visual=inline / interactive with normal record flags
    let ok_cases: &[&[&str]] = &[
        &["prog", "--visual=inline", "--", "./app"],
        &[
            "prog",
            "--visual=interactive",
            "-o",
            "out.usprof",
            "--syscalls",
            "off",
            "--off-cpu",
            "off",
            "--hw-counters",
            "off",
            "--",
            "./app",
        ],
    ];
    for argv in ok_cases {
        Wrapper::try_parse_from(*argv)
            .unwrap_or_else(|e| panic!("expected valid record argv {argv:?}: {e}"));
    }

    // Sad paths: --visual conflicts with --continuous, --web, --report
    let conflict_cases: &[&[&str]] = &[
        &[
            "prog",
            "--visual=interactive",
            "--continuous",
            "dir/",
            "--",
            "./app",
        ],
        &["prog", "--visual=interactive", "--web", "--", "./app"],
        &["prog", "--visual=inline", "--report", "--", "./app"],
    ];
    for argv in conflict_cases {
        assert!(
            Wrapper::try_parse_from(*argv).is_err(),
            "expected clap conflict for record argv {argv:?}"
        );
    }
}

#[test]
fn kitty_keyboard_and_legacy_csi_key_event_table() {
    let cases: &[(&str, &[TermEvent])] = &[
        // Kitty CSI u press (`:1` or omitted) and repeat (`:2`) accepted; release (`:3`) filtered
        ("\x1b[113u", &[TermEvent::Key(KeyEvent::Char('q'))]),
        ("\x1b[113;1:1u", &[TermEvent::Key(KeyEvent::Char('q'))]),
        ("\x1b[113;1:2u", &[TermEvent::Key(KeyEvent::Char('q'))]),
        ("\x1b[113;1:3u", &[]),
        // Shifted Kitty CSI u (explicit shifted codepoint and fallback uppercase)
        ("\x1b[97:65;2u", &[TermEvent::Key(KeyEvent::Char('A'))]),
        ("\x1b[97;2u", &[TermEvent::Key(KeyEvent::Char('A'))]),
        // Ctrl modifiers in Kitty CSI u
        ("\x1b[99;5u", &[TermEvent::Key(KeyEvent::Ctrl('c'))]),
        ("\x1b[122;5u", &[TermEvent::Key(KeyEvent::Ctrl('z'))]),
        // Special keys in Kitty CSI u
        ("\x1b[13u", &[TermEvent::Key(KeyEvent::Enter)]),
        ("\x1b[57414u", &[TermEvent::Key(KeyEvent::Enter)]),
        ("\x1b[27u", &[TermEvent::Key(KeyEvent::Esc)]),
        ("\x1b[127u", &[TermEvent::Key(KeyEvent::Backspace)]),
        ("\x1b[9u", &[TermEvent::Key(KeyEvent::Tab)]),
        // Alt/Super-modified CSI u and unmapped Kitty PUA keycodes must not leak as text
        ("\x1b[97;3u", &[]),
        ("\x1b[97;9u", &[]),
        ("\x1b[57344u", &[]),
        // Vertical SGR wheel buttons accepted; horizontal wheel (66/67) ignored
        (
            "\x1b[<64;10;20M",
            &[TermEvent::Mouse(MouseEvent {
                kind: MouseKind::WheelUp,
                x: 10,
                y: 20,
                modifiers: 0,
            })],
        ),
        (
            "\x1b[<65;10;20M",
            &[TermEvent::Mouse(MouseEvent {
                kind: MouseKind::WheelDown,
                x: 10,
                y: 20,
                modifiers: 0,
            })],
        ),
        ("\x1b[<66;10;20M", &[]),
        ("\x1b[<67;10;20M", &[]),
        // Legacy CSI + modified CSI + Kitty release filtering on nav keys
        ("\x1b[A", &[TermEvent::Key(KeyEvent::Up)]),
        ("\x1b[1;1:2B", &[TermEvent::Key(KeyEvent::Down)]),
        ("\x1b[1;1:3B", &[]),
        ("\x1b[1;2C", &[TermEvent::Key(KeyEvent::Right)]),
        ("\x1b[D", &[TermEvent::Key(KeyEvent::Left)]),
        ("\x1b[H", &[TermEvent::Key(KeyEvent::Home)]),
        ("\x1b[5~", &[TermEvent::Key(KeyEvent::PageUp)]),
        ("\x1b[5;1:3~", &[]),
        ("\x1b[6~", &[TermEvent::Key(KeyEvent::PageDown)]),
        // SS3 application-cursor keys
        ("\x1bOA", &[TermEvent::Key(KeyEvent::Up)]),
        ("\x1bOB", &[TermEvent::Key(KeyEvent::Down)]),
        ("\x1bOC", &[TermEvent::Key(KeyEvent::Right)]),
        ("\x1bOD", &[TermEvent::Key(KeyEvent::Left)]),
        ("\x1bOH", &[TermEvent::Key(KeyEvent::Home)]),
        ("\x1bOF", &[TermEvent::Key(KeyEvent::End)]),
    ];

    for &(seq, expected) in cases {
        let mut parser = TerminalParser::new();
        let mut got = Vec::new();
        for &b in seq.as_bytes() {
            parser.feed(&[b], &mut got);
        }
        assert_eq!(got, expected, "sequence {seq:?}");
    }
}

#[test]
fn mouse_coordinate_mapping_and_alt_mode_reverse_teardown_table() {
    let key_2x = super::RenderKey {
        data_rev: 1,
        cols: 100,
        chart_rows: 20,
        cell_w_px: 18,
        cell_h_px: 36,
        scale_x10: 20,
        theme: ThemeMode::Dark,
    };
    // 1. SGR-Pixel (?1016) at 2x Retina: (1, 1) -> (0, 0), midpoint -> (450, 180), status row rejected.
    let ev = |x, y| MouseEvent {
        kind: MouseKind::Move(0),
        x,
        y,
        modifiers: 0,
    };
    assert_eq!(
        super::map_mouse_to_logical(ev(1, 1), true, key_2x),
        Some((0.0, 0.0))
    );
    let mid = super::map_mouse_to_logical(ev(901, 361), true, key_2x).expect("inside chart");
    assert!((mid.0 - 450.0).abs() < 1e-6 && (mid.1 - 180.0).abs() < 1e-6);
    assert_eq!(
        super::map_mouse_to_logical(ev(100, 721), true, key_2x),
        None,
        "pointer on bottom status strip must return None"
    );

    // 2. Standard SGR cell coordinates (?1006) at 1x: cell (1, 1) maps to center of cell 0.
    let key_1x = super::RenderKey {
        data_rev: 1,
        cols: 80,
        chart_rows: 20,
        cell_w_px: 9,
        cell_h_px: 18,
        scale_x10: 10,
        theme: ThemeMode::Light,
    };
    assert_eq!(
        super::map_mouse_to_logical(ev(1, 1), false, key_1x),
        Some((4.5, 9.0))
    );
    assert_eq!(super::map_mouse_to_logical(ev(1, 21), false, key_1x), None);

    // 3. Clamped ultra-wide viewport: dev_x at right edge must map proportionally into logical_w (4096).
    let key_wide = super::RenderKey {
        data_rev: 1,
        cols: 600,
        chart_rows: 20,
        cell_w_px: 10,
        cell_h_px: 20,
        scale_x10: 10,
        theme: ThemeMode::Dark,
    };
    let right = super::map_mouse_to_logical(ev(5999, 10), true, key_wide).expect("inside wide");
    assert!(right.0 > 4090.0 && right.0 < 4096.0);

    // 4. Alt-screen enter/leave must emit every mode and tear them down in exact reverse order.
    let enter = String::from_utf8(super::encode_enter_alt_modes(true, true)).expect("utf8");
    let leave =
        String::from_utf8(super::encode_leave_alt_modes(true, true, &[0x0100_0005])).expect("utf8");
    let enter_tokens = [
        "\x1b[?1049h",
        "\x1b[?25l",
        "\x1b[?2004h",
        "\x1b[?1004h",
        "\x1b[?2031h",
        "\x1b[?1003h",
        "\x1b[?1006h",
        "\x1b[?1016h",
        "\x1b[>1u",
    ];
    let mut prev = 0;
    for tok in enter_tokens {
        let pos = enter.find(tok).unwrap_or_else(|| panic!("missing {tok:?}"));
        assert!(pos >= prev, "enter token {tok:?} out of order");
        prev = pos + tok.len();
    }
    let leave_tokens = [
        "\x1b_Ga=d,d=I,i=16777221\x1b\\",
        "\x1b[<u",
        "\x1b[?1016l",
        "\x1b[?1006l",
        "\x1b[?1003l",
        "\x1b[?2031l",
        "\x1b[?1004l",
        "\x1b[?2004l",
        "\x1b[?25h",
        "\x1b[?1049l",
    ];
    prev = 0;
    for tok in leave_tokens {
        let pos = leave.find(tok).unwrap_or_else(|| panic!("missing {tok:?}"));
        assert!(pos >= prev, "leave token {tok:?} out of reverse order");
        prev = pos + tok.len();
    }
}

#[derive(Clone, Debug)]
enum PresenterTransition {
    RequestRender {
        data_rev: u64,
        cols: u16,
        rows: u16,
        scale_2x: bool,
    },
    CompleteWorkerAndTransmit,
    DeliverAck {
        ok: bool,
    },
    SuspendAndResume,
    RenderHostileStatus(String),
}

#[derive(Clone, Debug, Default)]
struct PresenterRefState {
    worker_busy: bool,
    has_inflight: bool,
    pending_key: Option<super::RenderKey>,
    last_submitted_key: Option<super::RenderKey>,
}

fn presenter_key_for(data_rev: u64, cols: u16, rows: u16, scale_2x: bool) -> super::RenderKey {
    super::RenderKey {
        data_rev,
        cols,
        chart_rows: rows.saturating_sub(super::STATUS_ROWS).max(2),
        cell_w_px: if scale_2x { 18 } else { 9 },
        cell_h_px: if scale_2x { 36 } else { 18 },
        scale_x10: if scale_2x { 20 } else { 10 },
        theme: ThemeMode::Dark,
    }
}

struct PresenterRefMachine;

impl ReferenceStateMachine for PresenterRefMachine {
    type State = PresenterRefState;
    type Transition = PresenterTransition;

    fn init_state() -> BoxedStrategy<Self::State> {
        Just(PresenterRefState::default()).boxed()
    }

    fn preconditions(state: &Self::State, transition: &Self::Transition) -> bool {
        match transition {
            PresenterTransition::CompleteWorkerAndTransmit => state.worker_busy,
            PresenterTransition::DeliverAck { .. } => state.has_inflight,
            PresenterTransition::RequestRender { .. }
            | PresenterTransition::SuspendAndResume
            | PresenterTransition::RenderHostileStatus(_) => true,
        }
    }

    fn transitions(state: &Self::State) -> BoxedStrategy<Self::Transition> {
        let hostile = prop_oneof![
            Just("sym\x1b_Ga=d\x1b\\\x07\u{009B}31m_bad".to_owned()),
            Just("normal_frame\x00\x1b[2J\x7f".to_owned()),
            "[a-zA-Z0-9_:<>]{1,40}".prop_map(|s| format!("{s}\x1b_Gi=1;OK\x1b\\")),
        ];
        let mut choices: Vec<BoxedStrategy<PresenterTransition>> = vec![
            (1u64..=8, 40u16..=120, 10u16..=40, any::<bool>())
                .prop_map(
                    |(data_rev, cols, rows, scale_2x)| PresenterTransition::RequestRender {
                        data_rev,
                        cols,
                        rows,
                        scale_2x,
                    },
                )
                .boxed(),
            Just(PresenterTransition::SuspendAndResume).boxed(),
            hostile
                .prop_map(PresenterTransition::RenderHostileStatus)
                .boxed(),
        ];
        if state.worker_busy {
            choices.push(Just(PresenterTransition::CompleteWorkerAndTransmit).boxed());
        }
        if state.has_inflight {
            choices.push(
                any::<bool>()
                    .prop_map(|ok| PresenterTransition::DeliverAck { ok })
                    .boxed(),
            );
        }
        proptest::strategy::Union::new(choices).boxed()
    }

    fn apply(mut state: Self::State, transition: &Self::Transition) -> Self::State {
        match *transition {
            PresenterTransition::RequestRender {
                data_rev,
                cols,
                rows,
                scale_2x,
            } => {
                let key = presenter_key_for(data_rev, cols, rows, scale_2x);
                if state.last_submitted_key == Some(key) && state.pending_key.is_none() {
                    return state;
                }
                if !state.worker_busy && !state.has_inflight {
                    state.worker_busy = true;
                    state.last_submitted_key = Some(key);
                } else {
                    state.pending_key = Some(key);
                }
            }
            PresenterTransition::CompleteWorkerAndTransmit => {
                state.worker_busy = false;
                state.has_inflight = true;
            }
            PresenterTransition::DeliverAck { .. } => {
                state.has_inflight = false;
                if let Some(next) = state.pending_key.take() {
                    state.worker_busy = true;
                    state.last_submitted_key = Some(next);
                }
            }
            PresenterTransition::SuspendAndResume => {
                state.worker_busy = false;
                state.has_inflight = false;
                state.pending_key = None;
                state.last_submitted_key = None;
            }
            PresenterTransition::RenderHostileStatus(_) => {}
        }
        state
    }
}

struct PresenterSut {
    presenter: super::InteractivePresenter,
    sim: SimTerminal,
    pending_worker_key: Option<super::RenderKey>,
    now_ms: u64,
}

impl StateMachineTest for PresenterSut {
    type SystemUnderTest = Self;
    type Reference = PresenterRefMachine;

    fn init_test(_ref_state: &<Self::Reference as ReferenceStateMachine>::State) -> Self {
        let mut engine = ProtocolEngine::with_deterministic_seed(0xCAFE_BABE);
        let probe = engine.start_probe(0);
        let mut sim = SimTerminal::new_with_foreign(vec![7, 77, 777]);
        let ids = sim.feed_wire(&probe);
        let reply = format!(
            "\x1b_Gi={};OK\x1b\\\x1b_Gi={};OK\x1b\\\x1b[?1016;2$y\x1b[6;36;18t\x1b[?997;1n\x1b[?1u\x1b[?62;22c",
            ids[0], ids[1]
        );
        let _ = engine.feed(reply.as_bytes(), 10);
        let caps = engine.capabilities().expect("probed caps");
        Self {
            presenter: super::InteractivePresenter::new(engine, caps),
            sim,
            pending_worker_key: None,
            now_ms: 10,
        }
    }

    fn apply(
        mut state: Self,
        ref_state: &<Self::Reference as ReferenceStateMachine>::State,
        transition: PresenterTransition,
    ) -> Self {
        match transition {
            PresenterTransition::RequestRender {
                data_rev,
                cols,
                rows,
                scale_2x,
            } => {
                let key = presenter_key_for(data_rev, cols, rows, scale_2x);
                if let Some(dispatch) = state.presenter.request_render(key) {
                    state.pending_worker_key = Some(dispatch);
                }
            }
            PresenterTransition::CompleteWorkerAndTransmit => {
                if let Some(key) = state.pending_worker_key.take() {
                    let rgba = vec![42u8; 4 * 4 * 4];
                    let (_id, wire) = state
                        .presenter
                        .transmit_rgba_frame(key, 4, 4, &rgba)
                        .expect("encode alt frame")
                        .expect("worker completion must transmit when no frame is in flight");
                    let _ = state.sim.feed_wire(&wire);
                }
            }
            PresenterTransition::DeliverAck { ok } => {
                if let Some(id) = state.presenter.inflight_id() {
                    state.now_ms += 5;
                    let ack = if ok {
                        format!("\x1b_Gi={id};OK\x1b\\")
                    } else {
                        format!("\x1b_Gi={id};EINVAL:busy\x1b\\")
                    };
                    let (cleanup, next_job, _) =
                        state.presenter.feed_pty(ack.as_bytes(), state.now_ms);
                    let _ = state.sim.feed_wire(&cleanup);
                    if let Some(next_key) = next_job {
                        state.pending_worker_key = Some(next_key);
                    }
                }
            }
            PresenterTransition::SuspendAndResume => {
                let leave = state.presenter.on_suspend();
                let _ = state.sim.feed_wire(&leave);
                state.pending_worker_key = None;
                assert!(
                    state.presenter.owned_ids().is_empty(),
                    "suspend must retire all owned image IDs"
                );
                assert!(
                    state.presenter.pending_key().is_none(),
                    "suspend must clear stale pending render key"
                );
            }
            PresenterTransition::RenderHostileStatus(sym) => {
                let bytes =
                    super::InteractivePresenter::status_strip_bytes(20, 80, &sym, Some("hint"));
                let text = std::str::from_utf8(&bytes).expect("valid utf8 status strip");
                // Status strip may contain ONLY our own CSI positioning/SGR/autowrap escapes,
                // never injected APC (`\x1b_G`), clear-screen (`\x1b[2J`), BEL, NUL, DEL, or C1!
                assert!(
                    !text.contains("\x1b_G"),
                    "injected APC leaked into status strip"
                );
                assert!(
                    !text.contains("\x1b[2J"),
                    "injected CSI 2J leaked into status strip"
                );
                assert!(!text.contains('\x07'), "BEL leaked into status strip");
                assert!(!text.contains('\x00'), "NUL leaked into status strip");
                assert!(!text.contains('\x7f'), "DEL leaked into status strip");
                assert!(
                    !text.chars().any(|c| (0x80..=0x9F).contains(&u32::from(c))),
                    "C1 control leaked into status strip"
                );
            }
        }

        // Core invariants after EVERY transition:
        // 1. State machine matches reference model (strictly <= 1 in-flight, <= 1 pending).
        assert_eq!(state.presenter.is_worker_busy(), ref_state.worker_busy);
        assert_eq!(
            state.presenter.inflight_id().is_some(),
            ref_state.has_inflight
        );
        assert_eq!(state.presenter.pending_key(), ref_state.pending_key);
        // 2. At most 1 in-flight + 1 displayed owned ID (<= 2 owned, <= 5 total incl. 3 foreign).
        assert!(
            state.presenter.owned_ids().len() <= 2,
            "leaked owned image IDs: {:?}",
            state.presenter.owned_ids()
        );
        assert!(
            state.sim.images.len() <= 5,
            "terminal leaked un-deleted images: {:?}",
            state.sim.images.keys().collect::<Vec<_>>()
        );
        // 3. Foreign IDs (7, 77, 777) are NEVER touched or deleted.
        for &fid in &[7u32, 77, 777] {
            assert!(
                state.sim.images.contains_key(&fid),
                "foreign image ID {fid} was deleted!"
            );
        }
        state
    }
}

prop_state_machine! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn prop_interactive_presenter_flow_control_and_sanitization(sequential 1..20 => PresenterSut);
}
