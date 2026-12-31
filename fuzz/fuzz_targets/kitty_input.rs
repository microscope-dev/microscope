#![no_main]

use libfuzzer_sys::fuzz_target;
use microscope_cli::kitty_protocol::{ProtocolEngine, TerminalParser};

fuzz_target!(|data: &[u8]| {
    // 1. Feed entire buffer at once into TerminalParser.
    let mut parser = TerminalParser::new();
    let mut events = Vec::new();
    parser.feed(data, &mut events);
    parser.flush_pending_esc(&mut events);

    // 2. Feed byte-by-byte through ProtocolEngine across probe + post-probe phases.
    let mut engine = ProtocolEngine::with_deterministic_seed(0x0102_0304);
    let _ = engine.start_probe(0);
    let mut now = 0u64;
    for (idx, chunk) in data
        .chunks(1 + (data.first().copied().unwrap_or(0) as usize % 17))
        .enumerate()
    {
        now = now.saturating_add((idx as u64) % 5);
        let _ = engine.feed(chunk, now);
    }
    let _ = engine.tick(now.saturating_add(200));
    let _ = engine.flush_pending_esc();
});
