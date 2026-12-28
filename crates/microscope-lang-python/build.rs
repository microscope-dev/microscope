include!("../sources_digest.rs");

fn main() {
    write_sources_digest(&["Cargo.toml", "src/extract", "src/layout.rs", "src/roles.rs"]);
}
