use std::ffi::OsString;
use std::hash::Hasher as _;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets it"));
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets it"));
    match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("linux") => bpf_programs(&manifest, &out),
        Ok("macos") => macos_preload(&manifest, &out),
        _ => {}
    }
}

fn macos_preload(manifest: &Path, out: &Path) {
    let source = manifest.join("src/backend/macos/preload.c");
    println!("cargo::rerun-if-changed={}", source.display());
    println!("cargo::rerun-if-env-changed=APPLE_DEVELOPER_ID_APP");
    let contents = std::fs::read(&source).expect("read preload.c");
    let dev_id = std::env::var("APPLE_DEVELOPER_ID_APP")
        .ok()
        .filter(|v| !v.is_empty());

    let mut digest = std::hash::DefaultHasher::new();
    digest.write(&contents);
    if let Some(ref id) = dev_id {
        digest.write(id.as_bytes());
    }
    let inputs = format!("{:016x}", digest.finish());

    let dylib = out.join("libmicroscope_preload.dylib");
    let stamp = out.join("macos-preload-inputs");
    if std::fs::read_to_string(&stamp).is_ok_and(|built| built == inputs) && dylib.exists() {
        return;
    }

    if stamp.exists() {
        std::fs::remove_file(&stamp).expect("remove preload stamp");
    }

    let status = std::process::Command::new("clang")
        .args([
            "-dynamiclib",
            "-arch",
            "arm64",
            "-mmacosx-version-min=14.0",
            "-O2",
            "-Wall",
            "-Werror",
            "-install_name",
            "@loader_path/libmicroscope_preload.dylib",
        ])
        .arg(&source)
        .arg("-o")
        .arg(&dylib)
        .status()
        .expect("invoke clang for libmicroscope_preload.dylib");
    assert!(status.success(), "compiling preload.c failed");

    if let Some(identity) = dev_id {
        let signed = std::process::Command::new("/usr/bin/codesign")
            .args([
                "--force",
                "--options",
                "runtime",
                "--timestamp",
                "--sign",
                &identity,
            ])
            .arg(&dylib)
            .status()
            .expect("invoke /usr/bin/codesign for libmicroscope_preload.dylib");
        assert!(
            signed.success(),
            "Developer ID signing libmicroscope_preload.dylib failed"
        );
    } else {
        let signed = std::process::Command::new("rcodesign")
            .arg("sign")
            .arg(&dylib)
            .status()
            .expect("invoke rcodesign for libmicroscope_preload.dylib");
        assert!(
            signed.success(),
            "ad-hoc signing libmicroscope_preload.dylib failed"
        );
    }

    std::fs::write(&stamp, inputs).expect("write preload stamp");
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
    let target_arch_define = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "-D__TARGET_ARCH_arm64",
        Ok("riscv64") => "-D__TARGET_ARCH_riscv",
        _ => "-D__TARGET_ARCH_x86",
    };
    let mut flags: Vec<OsString> = [
        "-target",
        "bpf",
        "-mcpu=v3",
        "-O2",
        "-g",
        "-Wall",
        "-Werror",
        "-nostdinc",
        target_arch_define,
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
        println!("cargo::rerun-if-changed={}", path.display());
        let contents = std::fs::read(path).expect("read a BPF source");
        let name = path.file_name().expect("a file");
        digest.write_usize(name.len());
        digest.write(name.as_encoded_bytes());
        digest.write_usize(contents.len());
        digest.write(&contents);
    }

    let inputs = format!("{:016x}", digest.finish());
    let sources: Vec<(&PathBuf, PathBuf)> = files
        .iter()
        .filter(|path| path.to_string_lossy().ends_with(".bpf.c"))
        .map(|source| {
            let name = source.file_name().expect("a file").to_string_lossy();
            (source, out.join(name.replace(".bpf.c", ".bpf.o")))
        })
        .collect();
    let stamp = out.join("bpf-inputs");
    let built = std::fs::read_to_string(&stamp).is_ok_and(|built| built == inputs);
    if built && sources.iter().all(|(_, object)| object.exists()) {
        return;
    }

    if stamp.exists() {
        std::fs::remove_file(&stamp).expect("remove the BPF stamp");
    }

    for (source, object) in sources {
        let status = std::process::Command::new(&clang)
            .args(&flags)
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
