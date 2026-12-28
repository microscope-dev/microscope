use std::path::{Path, PathBuf};

fn write_sources_digest(roots: &[&str]) {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=../sources_digest.rs");
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets it"));
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets it"));

    let mut files = Vec::new();
    for &root in roots {
        let path = manifest.join(root);
        if !path.exists() {
            continue;
        }
        println!("cargo::rerun-if-changed={root}");
        if path.is_dir() {
            collect(&manifest, &path, &mut files);
        } else {
            files.push((root.to_owned(), path));
        }
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));

    let mut digest = Fnv1a64::new();
    for (name, path) in files {
        let contents = std::fs::read(&path).expect("read a source file");
        digest.write(name.as_bytes());
        digest.write(&[0]);
        digest.write(&(contents.len() as u64).to_le_bytes());
        digest.write(&contents);
    }

    let rendered = format!("{:016x}", digest.finish());
    let dest = out.join("sources_digest.txt");
    if std::fs::read_to_string(&dest).ok().as_deref() != Some(rendered.as_str()) {
        std::fs::write(&dest, &rendered).expect("write sources digest");
    }
}

fn collect(root: &Path, directory: &Path, files: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(relative) = path.strip_prefix(root) {
            let normalized = normalize_relative(relative);
            println!("cargo::rerun-if-changed={normalized}");
            if path.is_dir() {
                collect(root, &path, files);
            } else {
                files.push((normalized, path));
            }
        }
    }
}

fn normalize_relative(relative: &Path) -> String {
    relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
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
