#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data)
        && let Ok(expr) = microscope::Expression::parse(text)
    {
        let rendered = expr.to_string();
        let reparsed = microscope::Expression::parse(&rendered).unwrap_or_else(|e| {
            panic!("formatted expression failed to reparse: {rendered:?}: {e}")
        });
        assert_eq!(reparsed.to_string(), rendered);
    }
});
