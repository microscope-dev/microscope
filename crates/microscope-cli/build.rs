use std::fmt::Write as _;
use std::path::{Path, PathBuf};

mod freshness {
    include!("web_freshness.rs");
}

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=web_freshness.rs");
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets it"));
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets it"));
    web_assets(&manifest, &out);
    if std::env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|env| env == "musl") {
        println!("cargo::rustc-link-lib=static:+whole-archive=duckdb_static_extension_loader");
        println!("cargo::rustc-link-lib=static=stdc++");
    }
    println!("cargo::rerun-if-env-changed=DUCKDB_STATIC");
    if std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "macos")
        && std::env::var_os("DUCKDB_STATIC").is_some()
    {
        println!("cargo::rustc-link-lib=static:+whole-archive=duckdb_static_extension_loader");
        println!("cargo::rustc-link-lib=c++");
    }
}

/// Builds without debug assertions embed `build/web`, the built web app; the
/// others read it from disk, so they get an empty table. src/web/assets.rs
/// keys on the same cfg.
fn web_assets(manifest: &Path, out: &Path) {
    let root = manifest.join("../../build/web");
    let web_dir = manifest.join("../../web");
    let mut files = Vec::new();
    if std::env::var_os("CARGO_CFG_DEBUG_ASSERTIONS").is_none() {
        println!("cargo::rerun-if-changed={}", root.display());
        for input in ["src", "index.html", "package.json", "vite.config.ts"] {
            println!("cargo::rerun-if-changed={}", web_dir.join(input).display());
        }
        if let Some(warning) = freshness::stale_web_source(&web_dir, &root) {
            println!("cargo::warning={warning}");
        }
        collect(&root, &root, &mut files);
        files.sort();
    }

    let mut table = String::from("&[\n");
    for (name, path) in files {
        writeln!(
            table,
            "    ({name:?}, include_bytes!({path:?}).as_slice()),"
        )
        .expect("writing to a string");
    }

    table.push(']');
    std::fs::write(out.join("web_assets.rs"), table).expect("write the asset table");
}

fn collect(root: &Path, directory: &Path, files: &mut Vec<(String, String)>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        // Source maps are over 6 MB, and builds that read from disk still have them.
        if path.extension().is_some_and(|extension| extension == "map") {
            continue;
        }

        if path.is_dir() {
            collect(root, &path, files);
        } else if let Ok(relative) = path.strip_prefix(root) {
            files.push((
                relative.to_string_lossy().into_owned(),
                path.to_string_lossy().into_owned(),
            ));
        }
    }
}
