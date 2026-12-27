#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = microscope_visual::decode_answer(data, None);
    let _ = microscope_visual::decode_answer(data, Some(100));
    let _ = microscope_visual::visualizer_names(data);
});
