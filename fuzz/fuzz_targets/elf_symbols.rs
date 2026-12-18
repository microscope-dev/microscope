#![no_main]

use libfuzzer_sys::fuzz_target;
use microscope_data::symbols::{ParseBudget, parse_object};

fuzz_target!(|data: &[u8]| {
    microscope::fuzz_elf_symbols(data);
    let _ = parse_object(data, &ParseBudget::FUZZ);
});
