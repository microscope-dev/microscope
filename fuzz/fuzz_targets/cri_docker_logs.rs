#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    microscope::agent::telemetry::logs_tail::fuzz_cri_and_docker(data);
});
