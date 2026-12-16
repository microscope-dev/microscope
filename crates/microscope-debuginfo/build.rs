use std::hash::Hasher as _;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets it"));
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets it"));
    sources_digest(&manifest, &out);
}

fn sources_digest(manifest: &Path, out: &Path) {
    let mut files = Vec::new();
    // Only inputs that affect cached image/debug-info serialization invalidate
    // the image cache digest.
    let roots = [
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
    ];

    for root in roots {
        let path = manifest.join(root);
        if !path.exists() {
            continue;
        }
        println!("cargo::rerun-if-changed={root}");
        if path.is_dir() {
            collect(manifest, &path, &mut files);
        } else {
            files.push((root.to_owned(), path.to_string_lossy().into_owned()));
        }
    }

    files.sort();

    let mut digest = std::hash::DefaultHasher::new();
    for (name, path) in files {
        let contents = std::fs::read(&path).expect("read a source file");
        digest.write(name.as_bytes());
        digest.write_usize(contents.len());
        digest.write(&contents);
    }

    let rendered = format!("{:016x}", digest.finish());
    let dest = out.join("sources_digest.txt");
    if std::fs::read_to_string(&dest).ok().as_deref() != Some(rendered.as_str()) {
        std::fs::write(&dest, &rendered).expect("write sources digest");
    }
}

fn collect(root: &Path, directory: &Path, files: &mut Vec<(String, String)>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(relative) = path.strip_prefix(root) {
            println!("cargo::rerun-if-changed={}", relative.display());
            if path.is_dir() {
                collect(root, &path, files);
            } else {
                files.push((
                    relative.to_string_lossy().into_owned(),
                    path.to_string_lossy().into_owned(),
                ));
            }
        }
    }
}
