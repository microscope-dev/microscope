//! `--views DIR`: view files and their renderers, read again whenever a file
//! in DIR changes, so editing a renderer redraws every page that uses it.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result, bail};

use super::hub::Hub;

/// How often DIR is checked. Polling a handful of files costs nothing and
/// needs no file-watching dependency.
const POLL: Duration = Duration::from_millis(200);

/// A directory that existed when `microscope web` started.
#[derive(Debug, Clone)]
pub struct ViewsDir(PathBuf);

/// What changes when any file in the directory does.
type Fingerprint = Vec<(OsString, u64, Option<SystemTime>)>;

impl ViewsDir {
    pub fn open(path: &Path) -> Result<Self> {
        let real =
            std::fs::canonicalize(path).with_context(|| format!("--views {}", path.display()))?;
        if !real.is_dir() {
            bail!("--views {} is not a directory", path.display());
        }
        Ok(Self(real))
    }

    /// Its `.views` files, by name. Renderers sit beside them as NAME.js.
    pub fn files(&self) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(&self.0) else {
            return Vec::new();
        };
        let mut files = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "views")
            })
            .collect::<Vec<_>>();
        files.sort();
        files
    }

    fn fingerprint(&self) -> Fingerprint {
        let Ok(entries) = std::fs::read_dir(&self.0) else {
            return Vec::new();
        };
        let mut found = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let metadata = entry.metadata().ok()?;
                Some((entry.file_name(), metadata.len(), metadata.modified().ok()))
            })
            .collect::<Fingerprint>();
        found.sort();
        found
    }
}

/// Reloads the session's views each time the directory changes. Runs until
/// the server stops.
pub async fn watch(views: ViewsDir, hub: Hub) {
    let read = |views: ViewsDir| async move {
        tokio::task::spawn_blocking(move || views.fingerprint())
            .await
            .unwrap_or_default()
    };
    let mut seen = read(views.clone()).await;
    loop {
        tokio::time::sleep(POLL).await;
        let now = read(views.clone()).await;
        if now != seen {
            seen = now;
            let files = views.clone();
            let files = tokio::task::spawn_blocking(move || files.files())
                .await
                .unwrap_or_default();
            hub.reload_views(files).await;
        }
    }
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
            views.files(),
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
