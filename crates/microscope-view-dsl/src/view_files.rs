use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use crate::view::syntax::MAX_FILE_BYTES;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewFile {
    pub name: String,
    pub text: String,
    pub kernels: Vec<KernelFile>,
    pub renderers: Vec<RendererFile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RendererFile {
    pub name: String,
    pub path: String,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelFile {
    pub name: String,
    pub path: String,
    pub module: Vec<u8>,
}

#[must_use]
pub fn discover_user() -> (Vec<ViewFile>, Vec<String>) {
    user_directory()
        .as_deref()
        .map(read_directory)
        .unwrap_or_default()
}

#[must_use]
pub fn user_directory() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(config.join("microscope/views"))
}

pub fn read(path: &Path) -> Result<ViewFile, String> {
    read_with(path, read_at_most)
}

/// Resolve the view and all its sidecars through the same directory policy.
pub fn read_with(
    path: &Path,
    mut load: impl FnMut(&Path, usize) -> std::io::Result<Vec<u8>>,
) -> Result<ViewFile, String> {
    let name = path.display().to_string();
    let bytes = load(path, MAX_FILE_BYTES).map_err(|error| format!("{name}: {error}"))?;
    let text = String::from_utf8(bytes).map_err(|_| format!("{name}: the file is not UTF-8"))?;
    let file = crate::view::syntax::parse(&name, &text);
    let mut called = file
        .views
        .iter()
        .flat_map(|view| view.kernel_names())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    called.sort();
    called.dedup();

    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    let mut kernels = Vec::new();

    for kernel in called {
        let path = directory.join(format!("{kernel}.wasm"));
        let module = match load(&path, crate::view::kernel::MAX_MODULE_BYTES) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };

        kernels.push(KernelFile {
            name: kernel,
            path: path.display().to_string(),
            module,
        });
    }

    let mut drawn = file
        .views
        .iter()
        .flat_map(|view| view.renderer_names())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    drawn.sort();
    drawn.dedup();
    let mut renderers = Vec::new();

    for renderer in drawn {
        let path = directory.join(format!("{renderer}.js"));
        let source = match load(&path, crate::view::MAX_RENDERER_BYTES) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        let name = path.display().to_string();
        renderers.push(RendererFile {
            name: renderer,
            source: String::from_utf8(source)
                .map_err(|_| format!("{name}: the file is not UTF-8"))?,
            path: name,
        });
    }

    Ok(ViewFile {
        name,
        text,
        kernels,
        renderers,
    })
}

fn read_at_most(path: &Path, limit: usize) -> std::io::Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn read_directory(directory: &Path) -> (Vec<ViewFile>, Vec<String>) {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (Vec::new(), Vec::new());
        }
        Err(error) => {
            return (
                Vec::new(),
                vec![format!("{}: {error}", directory.display())],
            );
        }
    };

    let mut paths = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "views")
        })
        .collect::<Vec<_>>();
    paths.sort();
    let mut files = Vec::new();
    let mut errors = Vec::new();

    for path in paths {
        match read(&path) {
            Ok(file) => files.push(file),
            Err(error) => errors.push(error),
        }
    }

    (files, errors)
}
