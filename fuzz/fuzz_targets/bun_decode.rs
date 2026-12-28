#![no_main]

use libfuzzer_sys::fuzz_target;
use microscope_lang_bun::decode::{code_origin, expression_info, pc_map, source_map};

fuzz_target!(|data: &[u8]| {
    if data.is_empty() {
        return;
    }
    let selector = data[0] & 3;
    let body = &data[1..];
    match selector {
        0 => {
            if let Some(hdr) = expression_info::parse_cached_header(body) {
                if let Some(payload) = body.get(hdr.payload_offset..) {
                    let _ = expression_info::find_entry(
                        payload,
                        hdr.chapters,
                        hdr.encoded_count,
                        hdr.extensions_count,
                        u32::from(data.get(1).copied().unwrap_or(0)),
                    );
                }
            }
            let _ = expression_info::find_entry(body, 0, (body.len() / 4) as u32, 0, 16);
        }
        1 => {
            if body.len() >= 9 {
                let word = u64::from_le_bytes(body[..8].try_into().unwrap_or([0; 8]));
                let _ = code_origin::decode_composite(word, u64::from(body[8]));
            }
            let _ = code_origin::decode_out_of_line(body);
        }
        2 => {
            if body.len() >= 18 {
                let start = u64::from_le_bytes(body[..8].try_into().unwrap_or([0; 8]));
                let end = u64::from_le_bytes(body[8..16].try_into().unwrap_or([0; 8]));
                let mid = 16 + (body.len() - 16) / 2;
                let pc = start.saturating_add(u64::from(body[16]));
                let _ = pc_map::find_pc(start, end, &body[16..mid], &body[mid..], pc);
            }
        }
        _ => {
            let _ = source_map::validate_header(body);
            let _ = source_map::find(body, 0, 0);
            let _ = source_map::bun_wyhash(body);
        }
    }
});
