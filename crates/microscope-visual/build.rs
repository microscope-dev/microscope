use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-env-changed=MICROSCOPE_VISUALIZERS_WASM");

    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("wasm32") {
        return;
    }

    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets it"));
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets it"));
    let dest = out.join("visualizers.wasm");

    if let Some(prebuilt) = std::env::var_os("MICROSCOPE_VISUALIZERS_WASM")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
    {
        println!("cargo::rerun-if-changed={}", prebuilt.display());
        let bytes = std::fs::read(&prebuilt).unwrap_or_else(|error| {
            panic!(
                "read MICROSCOPE_VISUALIZERS_WASM ({}): {error}",
                prebuilt.display()
            )
        });
        write_if_changed(&dest, &bytes);
        return;
    }

    let repo = manifest
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let sdk_dir = repo.join("sdk/rust-visualizer");
    let builtins_dir = repo.join("views/visualizers-wasm");

    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let release = std::env::var_os("CARGO_CFG_DEBUG_ASSERTIONS").is_none();
    let expected = inputs_digest(
        &rustc,
        release,
        repo,
        &[&sdk_dir.join("src"), &builtins_dir.join("src")],
    );

    let stamp = out.join("visualizers.wasm.stamp");
    if std::fs::read_to_string(&stamp).ok().as_deref() == Some(expected.as_str()) && dest.exists() {
        return;
    }

    compile_visualizers_wasm(&rustc, release, repo, &sdk_dir, &builtins_dir, &out, &dest);
    std::fs::write(&stamp, expected).expect("write visualizers.wasm stamp");
}

fn inputs_digest(rustc: &OsStr, release: bool, repo: &Path, dirs: &[&Path]) -> String {
    let mut inputs = Vec::new();
    for &dir in dirs {
        println!("cargo::rerun-if-changed={}", dir.display());
        collect_rs(repo, dir, &mut inputs);
    }
    inputs.sort_by(|left, right| left.0.cmp(&right.0));

    let version = Command::new(rustc)
        .arg("--version")
        .output()
        .expect("query rustc --version");
    assert!(version.status.success(), "rustc --version failed");

    let mut digest = Fnv1a64::new();
    digest.write(&version.stdout);
    digest.write(&[u8::from(release)]);
    for (name, path) in &inputs {
        let contents = std::fs::read(path).expect("read visualizer source");
        digest.write(name.as_bytes());
        digest.write(&[0]);
        digest.write(&(contents.len() as u64).to_le_bytes());
        digest.write(&contents);
    }
    format!("{:016x}", digest.finish())
}

fn compile_visualizers_wasm(
    rustc: &OsStr,
    release: bool,
    repo: &Path,
    sdk_dir: &Path,
    builtins_dir: &Path,
    out: &Path,
    dest: &Path,
) {
    let remap = format!("--remap-path-prefix={}=/microscope", repo.display());
    let sdk_rlib = out.join("libmicroscope_visualizer.rlib");

    let opt_flag = if release {
        "opt-level=3"
    } else {
        "opt-level=s"
    };
    let sdk_status = Command::new(rustc)
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .args([
            "--edition=2024",
            "--target",
            "wasm32-unknown-unknown",
            "--crate-type",
            "rlib",
            "--crate-name",
            "microscope_visualizer",
            "-C",
            opt_flag,
            "-C",
            "panic=abort",
        ])
        .arg(&remap)
        .arg(sdk_dir.join("src/lib.rs"))
        .arg("-o")
        .arg(&sdk_rlib)
        .status()
        .expect("invoke rustc for microscope-visualizer");
    assert!(
        sdk_status.success(),
        "building microscope-visualizer for wasm32-unknown-unknown failed"
    );

    let tmp = out.join("visualizers.wasm.tmp");
    let mut wasm_cmd = Command::new(rustc);
    wasm_cmd
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .args([
            "--edition=2024",
            "--target",
            "wasm32-unknown-unknown",
            "--crate-type",
            "cdylib",
            "--crate-name",
            "microscope_builtins_wasm",
            "-C",
            opt_flag,
            "-C",
            "panic=abort",
            "-C",
            "strip=symbols",
        ]);
    if release {
        wasm_cmd.args(["-C", "lto=fat", "-C", "codegen-units=1"]);
    }
    let mut extern_arg = std::ffi::OsString::from("microscope_visualizer=");
    extern_arg.push(&sdk_rlib);
    let wasm_status = wasm_cmd
        .arg("--extern")
        .arg(&extern_arg)
        .arg(&remap)
        .arg(builtins_dir.join("src/lib.rs"))
        .arg("-o")
        .arg(&tmp)
        .status()
        .expect("invoke rustc for microscope_builtins_wasm");
    assert!(
        wasm_status.success(),
        "building views/visualizers-wasm for wasm32-unknown-unknown failed"
    );

    let bytes = std::fs::read(&tmp).expect("read built visualizers.wasm");
    let _ = std::fs::remove_file(&tmp);
    write_if_changed(dest, &bytes);
}

fn write_if_changed(dest: &Path, bytes: &[u8]) {
    if std::fs::read(dest).ok().as_deref() != Some(bytes) {
        std::fs::write(dest, bytes).expect("write visualizers.wasm");
    }
}

fn collect_rs(root: &Path, dir: &Path, files: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs(root, &path, files);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            println!("cargo::rerun-if-changed={}", path.display());
            if let Ok(rel) = path.strip_prefix(root) {
                let normalized = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                files.push((normalized, path));
            }
        }
    }
}

struct Fnv1a64(u64);

impl Fnv1a64 {
    const fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    const fn finish(self) -> u64 {
        self.0
    }
}
