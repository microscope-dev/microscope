use std::path::{Path, PathBuf};
use std::time::SystemTime;

fn newest_mtime(path: &Path, skip_maps: bool) -> Option<(SystemTime, PathBuf)> {
    let metadata = std::fs::metadata(path).ok()?;
    if metadata.is_file() {
        if skip_maps && path.extension().is_some_and(|ext| ext == "map") {
            return None;
        }
        return metadata.modified().ok().map(|time| (time, path.to_path_buf()));
    }
    let entries = std::fs::read_dir(path).ok()?;
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let candidate = newest_mtime(&entry.path(), skip_maps);
        if let Some((time, file)) = candidate
            && best.as_ref().is_none_or(|(current, _)| time > *current)
        {
            best = Some((time, file));
        }
    }
    best
}

/// Returns a human-readable warning when `built_dir` (`build/web`) is missing
/// or older than any source under `web_dir` (`web/src` and top-level build inputs).
pub fn stale_web_source(web_dir: &Path, built_dir: &Path) -> Option<String> {
    let Some((built_time, _)) = newest_mtime(built_dir, true) else {
        return Some(
            "build/web is missing or empty; run `just web-build` before building a release binary"
                .to_owned(),
        );
    };

    let inputs = [
        web_dir.join("src"),
        web_dir.join("index.html"),
        web_dir.join("package.json"),
        web_dir.join("vite.config.ts"),
    ];
    let mut newest_src: Option<(SystemTime, PathBuf)> = None;
    for input in &inputs {
        if let Some((time, file)) = newest_mtime(input, false)
            && newest_src.as_ref().is_none_or(|(current, _)| time > *current)
        {
            newest_src = Some((time, file));
        }
    }

    let (src_time, src_file) = newest_src?;
    if src_time > built_time {
        let shown = src_file
            .strip_prefix(web_dir)
            .map_or_else(|_| src_file.display().to_string(), |rel| format!("web/{}", rel.display()));
        return Some(format!(
            "build/web is older than {shown}; run `just web-build` before building a release \
             binary so embedded assets are not stale"
        ));
    }

    None
}
