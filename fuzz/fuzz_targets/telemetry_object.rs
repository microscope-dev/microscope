#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    microscope::object::telemetry::fuzz_telemetry_sections(data);
});
