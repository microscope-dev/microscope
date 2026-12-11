#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    microscope::agent::telemetry::kmsg::fuzz_kmsg(data);
});
