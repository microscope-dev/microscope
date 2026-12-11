#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    microscope::agent::telemetry::otlp::fuzz_otlp_proto(data);
});
