include!("../sources_digest.rs");

fn main() {
    // Only inputs that affect cached image/debug-info serialization invalidate
    // the image cache digest.
    write_sources_digest(&[
        "Cargo.toml",
        "../microscope-core/Cargo.toml",
        "../microscope-core/src/demangle.rs",
        "../microscope-core/src/demangle",
        "../microscope-core/src/source_map.rs",
        "../microscope-core/src/type_identity.rs",
        "../microscope-core/src/type_identity",
        "../microscope-data/src/image",
        "src/cache.rs",
        "src/cache",
        "src/debug_info",
        "src/disassembly.rs",
        "src/disassembly",
        "src/image",
        "src/model",
        "src/symbolize_line.rs",
        "src/unwind",
    ]);
}
