#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    microscope::agent::telemetry::prometheus::fuzz_prom_remote_write(data);
});
