use std::ffi::OsString;
use std::fmt::Write as _;
use std::hash::Hasher as _;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets it"));
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets it"));
    sources_digest(&manifest, &out);
    bpf_programs(&manifest, &out);
    web_assets(&manifest, &out);
}

/// Builds without debug assertions embed `build/web`, the built web app; the
/// others read it from disk, so they get an empty table. src/web/assets.rs
/// keys on the same cfg.
fn web_assets(manifest: &Path, out: &Path) {
    let root = manifest.join("build/web");
    let mut files = Vec::new();
    if std::env::var_os("CARGO_CFG_DEBUG_ASSERTIONS").is_none() {
        println!("cargo::rerun-if-changed={}", root.display());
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

fn sources_digest(manifest: &Path, out: &Path) {
    let mut files = Vec::new();
    // Only inputs that affect cached image/debug-info serialization invalidate
    // the image cache digest. Hashing unrelated modules (cli, eval, agent, sim,
    // backend, profiler) previously forced a full rebuild and invalidated the
    // 16 GiB image cache on every edit.
    let roots = [
        "Cargo.lock",
        "src/cache.rs",
        "src/cache",
        "src/debug_info",
        "src/demangle.rs",
        "src/demangle",
        "src/disassembly.rs",
        "src/disassembly",
        "src/image",
        "src/runtime_model",
        "src/source_map.rs",
        "src/type_identity.rs",
        "src/type_identity",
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

fn bpf_programs(manifest: &Path, out: &Path) {
    let directory = manifest.join("src/backend/linux/bpf");
    println!("cargo::rerun-if-changed={}", directory.display());
    let variable = |name: &str| {
        println!("cargo::rerun-if-env-changed={name}");
        std::env::var_os(name).unwrap_or_else(|| {
            panic!(
                "{name} is not set: build microscope inside its dev shell (`just dev`), \
                 which names the clang and headers the BPF programs are built with"
            )
        })
    };

    let clang = variable("MICROSCOPE_BPF_CLANG");
    let include = variable("MICROSCOPE_BPF_INCLUDE");
    let mut flags: Vec<OsString> = [
        "-target",
        "bpf",
        "-O2",
        "-g",
        "-Wall",
        "-Werror",
        "-nostdinc",
    ]
    .map(OsString::from)
    .into();
    flags.push(format!("-fdebug-prefix-map={}=.", manifest.display()).into());

    for path in std::env::split_paths(&include) {
        flags.push("-I".into());
        flags.push(path.into());
    }

    let mut files: Vec<PathBuf> = std::fs::read_dir(&directory)
        .expect("read the BPF sources")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_none_or(|extension| extension != "rs"))
        .collect();
    files.sort();

    let mut digest = std::hash::DefaultHasher::new();
    for part in std::iter::once(&clang).chain(&flags) {
        digest.write_usize(part.len());
        digest.write(part.as_encoded_bytes());
    }

    for path in &files {
        let contents = std::fs::read(path).expect("read a BPF source");
        let name = path.file_name().expect("a file");
        digest.write_usize(name.len());
        digest.write(name.as_encoded_bytes());
        digest.write_usize(contents.len());
        digest.write(&contents);
    }

    let timing = std::env::var_os("CARGO_FEATURE_BPF_WALK_TIMING").is_some();
    digest.write_u8(u8::from(timing));

    let faults = std::env::var_os("CARGO_FEATURE_BPF_FAULTS").is_some();
    digest.write_u8(u8::from(faults));

    let inputs = format!("{:016x}", digest.finish());
    let mut sources: Vec<(&PathBuf, PathBuf, &[&str])> = files
        .iter()
        .filter(|path| path.to_string_lossy().ends_with(".bpf.c"))
        .map(|source| {
            let name = source.file_name().expect("a file").to_string_lossy();
            (source, out.join(name.replace(".bpf.c", ".bpf.o")), &[][..])
        })
        .collect();
    if timing && let Some(sampler) = files.iter().find(|path| path.ends_with("sampler.bpf.c")) {
        sources.push((
            sampler,
            out.join("sampler-timed.bpf.o"),
            &["-DMICROSCOPE_WALK_TIMING"][..],
        ));
    }
    if faults && let Some(syscalls) = files.iter().find(|path| path.ends_with("syscalls.bpf.c")) {
        sources.push((
            syscalls,
            out.join("syscalls-faults.bpf.o"),
            &["-DMICROSCOPE_FAULTS"][..],
        ));
    }
    let stamp = out.join("bpf-inputs");
    let built = std::fs::read_to_string(&stamp).is_ok_and(|built| built == inputs);
    if built && sources.iter().all(|(_, object, _)| object.exists()) {
        return;
    }

    if stamp.exists() {
        std::fs::remove_file(&stamp).expect("remove the BPF stamp");
    }

    for (source, object, defines) in sources {
        let status = std::process::Command::new(&clang)
            .args(&flags)
            .args(defines)
            .arg("-c")
            .arg(source)
            .arg("-o")
            .arg(&object)
            .status()
            .unwrap_or_else(|error| panic!("run {}: {error}", Path::new(&clang).display()));
        assert!(status.success(), "compiling {} failed", source.display());
    }

    std::fs::write(&stamp, inputs).expect("write the BPF stamp");
}

fn collect(root: &Path, directory: &Path, files: &mut Vec<(String, String)>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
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
