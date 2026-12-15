#![no_main]

use libfuzzer_sys::fuzz_target;
use microscope::sql::{PlanOptions, check, duckdb, format_query, parse, plan};

fuzz_target!(|data: &[u8]| {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };
    let Ok(q) = parse(s) else {
        return;
    };
    let printed = format_query(&q);
    let reparsed = parse(&printed)
        .unwrap_or_else(|e| panic!("printed SQL failed to reparse: {printed:?}: {e}"));
    assert_eq!(format_query(&reparsed), printed);
    if let Ok(checked) = check(q)
        && let Ok(planned) = plan(
            checked,
            PlanOptions {
                now_ns: 1_765_454_400_000_000_000,
                window: None,
                enforce_raw_retention: false,
            },
        )
    {
        let _ = duckdb::translate(&planned);
    }
});
