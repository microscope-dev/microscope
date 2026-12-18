//! Repository views and their sidecars. Never follow a link supplied by the project.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read as _};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context as _, Result, bail};
use microscope_engine::{view, view_files};
#[cfg(target_os = "linux")]
use nix::fcntl::{AT_FDCWD, OFlag, OpenHow, ResolveFlag, openat2};
#[cfg(not(target_os = "linux"))]
use nix::fcntl::{OFlag, openat};
#[cfg(not(target_os = "linux"))]
use nix::sys::stat::Mode;
use serde_json::{Value, json};

const MAX_ENTRIES: usize = 1024;
const MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ViewsDir(PathBuf);

/// What changes when any file in the directory does.
pub type Fingerprint = Vec<(OsString, u64, Option<SystemTime>)>;

impl ViewsDir {
    pub fn project(root: &Path) -> Self {
        Self(root.join(".microscope/views"))
    }

    pub fn open(path: &Path) -> Result<Self> {
        let real = std::fs::canonicalize(path)
            .with_context(|| format!("--views-dir {}", path.display()))?;
        if !real.is_dir() {
            bail!("--views-dir {} is not a directory", path.display());
        }
        Ok(Self(real))
    }

    fn scan(&self) -> io::Result<(File, Fingerprint)> {
        #[cfg(target_os = "linux")]
        let (directory, entries) = {
            let directory = File::from(openat2(
                AT_FDCWD,
                &self.0,
                OpenHow::new()
                    .flags(OFlag::O_DIRECTORY | OFlag::O_CLOEXEC)
                    .resolve(ResolveFlag::RESOLVE_NO_SYMLINKS),
            )?);
            let entries = std::fs::read_dir(format!("/proc/self/fd/{}", directory.as_raw_fd()))?;
            (directory, entries)
        };
        #[cfg(not(target_os = "linux"))]
        let (directory, entries) = {
            let meta = std::fs::symlink_metadata(&self.0)?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::other(
                    "views directory is a symlink or not a directory",
                ));
            }
            let fd = nix::fcntl::open(
                &self.0,
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            )?;
            let directory = File::from(fd);
            let entries = std::fs::read_dir(&self.0)?;
            (directory, entries)
        };
        let mut found = entries
            .take(MAX_ENTRIES)
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let metadata = entry.metadata().ok()?;
                metadata
                    .is_file()
                    .then(|| (entry.file_name(), metadata.len(), metadata.modified().ok()))
            })
            .collect::<Fingerprint>();
        found.sort();
        Ok((directory, found))
    }

    pub fn fingerprint(&self) -> Fingerprint {
        self.scan().map(|(_, files)| files).unwrap_or_default()
    }

    pub fn discover(&self) -> (Vec<view_files::ViewFile>, Vec<String>) {
        let (directory, entries) = match self.scan() {
            Ok(scan) => scan,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Default::default(),
            Err(error) => return (Vec::new(), vec![format!("{}: {error}", self.0.display())]),
        };
        let mut remaining = MAX_BYTES;
        let mut files = Vec::new();
        let mut warnings = Vec::new();
        for (name, _, _) in entries {
            let path = self.0.join(name);
            if path
                .extension()
                .is_some_and(|extension| extension == "views")
            {
                match view_files::read_with(&path, |path, limit| {
                    let name = path.strip_prefix(&self.0).map_err(io::Error::other)?;
                    read(&directory, name, limit, &mut remaining)
                }) {
                    Ok(file) => files.push(file),
                    Err(error) => warnings.push(error),
                }
            }
        }
        (files, warnings)
    }

    pub fn visualizers(&self) -> Value {
        let Ok((directory, entries)) = self.scan() else {
            return json!([]);
        };
        let mut remaining = MAX_BYTES;
        let sources = entries
            .into_iter()
            .filter_map(|(file, _, _)| {
                let path = Path::new(&file);
                if path.extension()? != "js" {
                    return None;
                }
                let name = path.file_stem()?.to_str()?;
                let bytes =
                    read(&directory, path, view::MAX_RENDERER_BYTES, &mut remaining).ok()?;
                let source = String::from_utf8(bytes).ok()?;
                source.strip_prefix("// microscope:")?;
                Some(json!({"name": name, "source": source}))
            })
            .collect();
        Value::Array(sources)
    }
}

/// Applies already-read `.views` files and their sidecars to a debugger handle.
pub async fn apply_to(
    debugger: &microscope_engine::DebuggerHandle,
    sources: &[view_files::ViewFile],
) -> Vec<String> {
    let mut kernels = Vec::<view_files::KernelFile>::new();
    for kernel in sources.iter().flat_map(|file| &file.kernels) {
        if !kernels.iter().any(|loaded| loaded.path == kernel.path) {
            kernels.push(kernel.clone());
        }
    }

    let files = sources
        .iter()
        .map(|file| (file.name.as_str(), file.text.as_str()))
        .collect::<Vec<_>>();

    let mut renderers = Vec::<view_files::RendererFile>::new();
    for renderer in sources.iter().flat_map(|file| &file.renderers) {
        if !renderers.iter().any(|loaded| loaded.path == renderer.path) {
            renderers.push(renderer.clone());
        }
    }

    match debugger.load_views(&files, &kernels, &renderers).await {
        Ok(errors) => errors.iter().map(ToString::to_string).collect(),
        Err(error) => vec![error.to_string()],
    }
}

/// Discovers project, user, and explicit `.views` files, loads them into
/// `debugger`, and returns `(session_files, discovered_files, warnings)`.
pub async fn load_into(
    debugger: &microscope_engine::DebuggerHandle,
    directory: &ViewsDir,
    paths: &[PathBuf],
) -> (
    Vec<view_files::ViewFile>,
    Vec<view_files::ViewFile>,
    Vec<String>,
) {
    let (mut discovered, mut warnings) = directory.discover();
    let (user, errors) = view_files::discover_user();
    discovered.extend(user);
    warnings.extend(errors);

    let mut session = Vec::new();
    for path in paths {
        match view_files::read(path) {
            Ok(file) => session.insert(0, file),
            Err(error) => warnings.push(error),
        }
    }

    let sources = session
        .iter()
        .chain(&discovered)
        .cloned()
        .collect::<Vec<_>>();
    warnings.extend(apply_to(debugger, &sources).await);
    warnings.extend(
        microscope_engine::embedded_view_errors(&debugger.module_image())
            .into_iter()
            .map(|error| error.to_string()),
    );

    (session, discovered, warnings)
}

fn read(directory: &File, name: &Path, limit: usize, remaining: &mut usize) -> io::Result<Vec<u8>> {
    if name.file_name() != Some(name.as_os_str()) || *remaining == 0 {
        return Err(io::Error::other(
            "invalid view name or view read budget exhausted",
        ));
    }
    // Pin the inode before opening it for I/O: a FIFO or device must never be read.
    #[cfg(target_os = "linux")]
    let file = {
        let fd = File::from(openat2(
            directory,
            name,
            OpenHow::new()
                .flags(OFlag::O_PATH | OFlag::O_CLOEXEC)
                .resolve(ResolveFlag::RESOLVE_NO_SYMLINKS | ResolveFlag::RESOLVE_BENEATH),
        )?);
        let metadata = fd.metadata()?;
        if !metadata.is_file() || metadata.len() > limit.min(*remaining) as u64 {
            return Err(io::Error::other(
                "not a regular file or exceeds view size limit",
            ));
        }
        File::open(format!("/proc/self/fd/{}", fd.as_raw_fd()))?
    };
    #[cfg(not(target_os = "linux"))]
    let file = {
        let fd = openat(
            directory,
            name,
            OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        let file = File::from(fd);
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() > limit.min(*remaining) as u64 {
            return Err(io::Error::other(
                "not a regular file or exceeds view size limit",
            ));
        }
        file
    };
    let mut bytes = Vec::new();
    file.take(limit.min(*remaining) as u64 + 1)
        .read_to_end(&mut bytes)?;
    let over = bytes.len() > limit.min(*remaining);
    *remaining = remaining.saturating_sub(bytes.len());
    if over {
        return Err(io::Error::other("exceeds view size limit"));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_views_files_are_loaded_and_any_change_shows() {
        let directory = std::env::temp_dir().join(format!(
            "microscope-views-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&directory).expect("a scratch directory");
        std::fs::write(directory.join("b.views"), "b").expect("write");
        std::fs::write(directory.join("a.views"), "a").expect("write");
        std::fs::write(directory.join("a.js"), "js").expect("write");

        let views = ViewsDir::open(&directory).expect("a directory");
        assert_eq!(
            views
                .discover()
                .0
                .iter()
                .map(|file| PathBuf::from(&file.name))
                .collect::<Vec<_>>(),
            [views.0.join("a.views"), views.0.join("b.views")]
        );

        let before = views.fingerprint();
        std::fs::write(directory.join("a.js"), "longer js").expect("write");
        assert_ne!(views.fingerprint(), before);

        assert!(ViewsDir::open(&directory.join("a.js")).is_err());
        assert!(ViewsDir::open(&directory.join("missing")).is_err());
        std::fs::remove_dir_all(&directory).expect("clean up");
    }
}
