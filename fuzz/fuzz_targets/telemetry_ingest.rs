#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&selector, rest)) = data.split_first() else {
        return;
    };
    match selector % 9 {
        0 => microscope_telemetry::otlp::fuzz_otlp_proto(rest),
        1 => microscope_telemetry::otlp::fuzz_otlp_json(rest),
        2 => microscope_telemetry::prometheus::fuzz_prom_remote_write(rest),
        3 => microscope_telemetry::prometheus::fuzz_prom_text(rest),
        4 => microscope_telemetry::statsd::fuzz_statsd_packet(rest),
        5 => microscope_telemetry::logs_tail::fuzz_cri_and_docker(rest),
        6 => microscope_telemetry::journald::fuzz_journal_file(rest),
        7 => microscope_telemetry::kmsg::fuzz_kmsg(rest),
        _ => microscope::object::telemetry::fuzz_telemetry_sections(rest),
    }
});
