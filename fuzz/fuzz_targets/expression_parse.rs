#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data)
        && let Ok(expr) = microscope::Expression::parse(text)
    {
        let rendered = expr.to_string();
        let reparsed = match microscope::Expression::parse(&rendered) {
            Ok(reparsed) => reparsed,
            // Escapes can make the rendered text longer than the parser accepts.
            Err(error) if error.kind == microscope::ExpressionErrorKind::Limit => return,
            Err(error) => panic!("formatted expression failed to reparse: {rendered:?}: {error}"),
        };
        assert_eq!(reparsed.to_string(), rendered);
    }
});
