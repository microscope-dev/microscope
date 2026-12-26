use std::cell::OnceCell;
use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::RecordedPlace;
use crate::debug_info::js_source_map::{
    Column, ColumnChoice, Line, Location, MAX_MAP_BYTES, MapReference, Position, SourceMap,
};

#[derive(Debug)]
pub(super) struct ScriptMap {
    script: Arc<str>,

    url: Arc<str>,
    decoded: OnceCell<std::result::Result<Arc<SourceMap>, Arc<str>>>,
}

impl ScriptMap {
    pub(super) const fn new(script: Arc<str>, url: Arc<str>) -> Self {
        Self {
            script,
            url,
            decoded: OnceCell::new(),
        }
    }

    pub(super) fn is(&self, url: &str) -> bool {
        *self.url == *url
    }

    pub(super) fn map(&self) -> std::result::Result<&SourceMap, Arc<str>> {
        self.decoded
            .get_or_init(|| decode(&self.script, &self.url))
            .as_deref()
            .map_err(Arc::clone)
    }

    pub(super) fn original(
        &self,
        generated: &RecordedPlace,
    ) -> std::result::Result<RecordedPlace, Arc<str>> {
        let map = self.map()?;
        let at = Position::new(
            Line::from_one_based(generated.line).ok_or("the frame has no line")?,
            Column::from_one_based(generated.column).unwrap_or(Column::from_zero_based(0)),
        );
        let original = map
            .original_at(at)
            .ok_or("the source map maps this generated code to no source")?;
        let source = map
            .source(original.source)
            .and_then(|source| match source.location.as_ref()? {
                Location::Path(path) => Some(path.to_string_lossy().into_owned()),
                Location::Url(url) => Some(
                    resolve_url_on_disk(Path::new(&*self.script), url)
                        .map_or_else(|| url.to_string(), |p| p.to_string_lossy().into_owned()),
                ),
            })
            .ok_or("the source map names no source here")?;
        Ok(RecordedPlace {
            path: source.into(),
            line: original
                .line
                .one_based()
                .ok_or("the original line is out of range")?,
            column: original
                .column
                .one_based()
                .ok_or("the original column is out of range")?,
        })
    }

    pub(super) fn has_source(&self, path: &Path) -> bool {
        let Ok(map) = self.map() else {
            return false;
        };
        let script = Path::new(&*self.script);
        map.sources().any(|(_, source)| {
            source
                .location
                .as_ref()
                .is_some_and(|location| matches_location(script, location, path))
        })
    }

    pub(super) fn local_sources(&self) -> Vec<Arc<str>> {
        let Ok(map) = self.map() else {
            return Vec::new();
        };
        let script = Path::new(&*self.script);
        map.sources()
            .filter_map(|(_, source)| match source.location.as_ref()? {
                Location::Path(path) if path.is_absolute() => {
                    Some(Arc::from(path.to_string_lossy().as_ref()))
                }
                Location::Url(url) => resolve_url_on_disk(script, url)
                    .map(|path| Arc::from(path.to_string_lossy().as_ref())),
                Location::Path(_) => None,
            })
            .collect()
    }

    pub(super) fn positions(&self, path: &Path, line: u32) -> Vec<Position> {
        let (Ok(map), Some(line)) = (self.map(), Line::from_one_based(line)) else {
            return Vec::new();
        };
        let script = Path::new(&*self.script);
        map.sources()
            .filter(|(_, source)| {
                source
                    .location
                    .as_ref()
                    .is_some_and(|location| matches_location(script, location, path))
            })
            .flat_map(|(id, _)| map.breakpoint_positions(id, line, ColumnChoice::LineStart))
            .collect()
    }
}

pub(super) fn names(source: &Path, path: &Path) -> bool {
    if path.is_absolute() {
        source == path
    } else {
        source.ends_with(path)
    }
}

fn matches_location(script: &Path, location: &Location, path: &Path) -> bool {
    match location {
        Location::Path(source) => names(source, path),
        Location::Url(url) => {
            let Some(normalized) = normalize_url_path(url) else {
                return false;
            };
            if normalized.is_absolute() {
                return names(&normalized, path);
            }
            if !path.is_absolute() {
                return normalized.ends_with(path);
            }
            if let Some(resolved) = resolve_normalized_on_disk(script, &normalized) {
                return resolved == path;
            }
            script
                .parent()
                .is_some_and(|dir| normalize_components(&dir.join(&normalized)) == path)
        }
    }
}

pub(super) fn resolve_url_on_disk(script: &Path, url: &str) -> Option<PathBuf> {
    let normalized = normalize_url_path(url)?;
    resolve_normalized_on_disk(script, &normalized)
}

fn resolve_normalized_on_disk(script: &Path, normalized: &Path) -> Option<PathBuf> {
    if normalized.is_absolute() {
        return normalized.is_file().then(|| normalized.to_path_buf());
    }
    let script_norm = normalize_components(script);
    let dir = script.parent()?;
    for ancestor in dir.ancestors() {
        // Avoid resolving a relative bundler URL like `webpack:///./etc/hosts` against `/`.
        if ancestor.parent().is_none() {
            break;
        }
        let candidate = normalize_components(&ancestor.join(normalized));
        if candidate != script_norm && candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Normalizes a bundler source-map URL (e.g. `webpack:///./src/shapes.js?hash`,
/// `webpack://my-app/./src/shapes.js`, `webpack://@scope/pkg/./src/shapes.js`) into a
/// clean relative or absolute path.
fn normalize_url_path(url: &str) -> Option<PathBuf> {
    let without_fragment = url.split_once('#').map_or(url, |(before, _)| before);
    let without_query = without_fragment
        .split_once('?')
        .map_or(without_fragment, |(before, _)| before);
    let (_, after_scheme) = without_query.split_once("://")?;

    let raw_path = if let Some(abs) = after_scheme.strip_prefix("//") {
        format!("/{abs}")
    } else if let Some(rel) = after_scheme.strip_prefix('/') {
        rel.to_owned()
    } else {
        let (host, rest) = after_scheme.split_once('/')?;
        let rest = if host.starts_with('@')
            && let Some((_, tail)) = rest.split_once('/')
            && (tail.contains('/') || tail.starts_with("./"))
        {
            tail
        } else {
            rest
        };
        rest.to_owned()
    };

    let decoded = percent_decode(&raw_path)?;
    let normalized = normalize_components(Path::new(&decoded));
    if normalized.as_os_str().is_empty() {
        return None;
    }
    Some(normalized)
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        if b == b'%'
            && let (Some(&hi), Some(&lo)) = (bytes.get(i + 1), bytes.get(i + 2))
            && let (Some(hi), Some(lo)) = (hex_value(hi), hex_value(lo))
        {
            let decoded = (hi << 4) | lo;
            if decoded == 0 {
                return None;
            }
            out.push(decoded);
            i += 3;
            continue;
        }
        if b == 0 {
            return None;
        }
        out.push(b);
        i += 1;
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

const fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn normalize_components(path: &Path) -> PathBuf {
    use std::path::Component;

    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir | Component::Prefix(_) => {}
            Component::RootDir => out.push(component.as_os_str()),
            Component::Normal(part) => out.push(part),
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.is_absolute() {
                    out.push("..");
                }
            }
        }
    }
    out
}

fn decode(script: &str, url: &str) -> std::result::Result<Arc<SourceMap>, Arc<str>> {
    let location = Location::Path(PathBuf::from(script));
    let error = |error: &dyn std::fmt::Display| Arc::<str>::from(format!("{error}"));
    let reference = MapReference::resolve(&location, url).map_err(|e| error(&e))?;
    let map = match &reference {
        MapReference::Inline(json) => SourceMap::parse(json, &location),
        MapReference::Document(Location::Path(path)) => {
            let json = read_map(path)?;
            SourceMap::parse(&json, reference.base(&location))
        }
        MapReference::Document(Location::Url(url)) => {
            return Err(format!(
                "microscope reads source maps from files and data: URLs, not {url}"
            )
            .into());
        }
    };
    let map = map.map_err(|e| error(&e))?;
    map.check_invariants();
    record!("decoded the source map of {script}");
    Ok(Arc::new(map))
}

fn read_map(path: &Path) -> std::result::Result<Vec<u8>, Arc<str>> {
    let cannot = |error: std::io::Error| {
        Arc::<str>::from(format!(
            "cannot read the source map {}: {error}",
            path.display()
        ))
    };
    let file = crate::backend::open_nonblock_read(path).map_err(cannot)?;
    let metadata = file.metadata().map_err(cannot)?;
    if !metadata.is_file() {
        return Err(format!("the source map {} is not a regular file", path.display()).into());
    }
    let size = metadata.len();
    let too_large = || {
        Arc::<str>::from(format!(
            "the source map {} is larger than microscope reads ({MAX_MAP_BYTES} bytes)",
            path.display()
        ))
    };
    if usize::try_from(size).map_or(true, |size| size > MAX_MAP_BYTES) {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(MAX_MAP_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(cannot)?;
    if bytes.len() > MAX_MAP_BYTES {
        return Err(too_large());
    }
    Ok(bytes)
}

pub(super) fn in_node_modules(path: &Path) -> bool {
    path.components()
        .any(|component| component.as_os_str() == "node_modules")
}

/// The URLs of the scripts the sentinel pauses in. V8 names a script by a bare path only if its
/// text does: `eval` and `new Function` take no file name.
pub(super) fn sentinel_pattern(files: bool, node_modules: bool) -> String {
    let files = if files { "(?:file://)?" } else { "" };
    let but = if node_modules {
        ""
    } else {
        "(?!.*/node_modules/)"
    };
    format!("^{files}/{but}")
}

pub(super) fn leaving_out(pattern: String, urls: &BTreeSet<Arc<str>>) -> String {
    if urls.is_empty() {
        return pattern;
    }
    let mut left_out = String::new();
    for url in urls {
        for character in url.chars() {
            if character.is_ascii_punctuation() {
                left_out.push('\\');
            }
            left_out.push(character);
        }
        left_out.push('|');
    }
    left_out.pop();
    format!("(?!(?:{left_out})$){pattern}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script_map() -> ScriptMap {
        let json = r#"{"version":3,"sources":["app.ts"],"names":[],"mappings":"AAEA,IAAI,MACJ,U"}"#;
        let url = format!("data:application/json;base64,{}", base64(json.as_bytes()));
        ScriptMap::new("/srv/dist/app.js".into(), url.into())
    }

    fn base64(bytes: &[u8]) -> String {
        const DIGITS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let word = chunk.iter().enumerate().fold(0u32, |word, (index, &byte)| {
                word | u32::from(byte) << (16 - 8 * index)
            });
            for index in 0..=chunk.len() {
                out.push(char::from(DIGITS[(word >> (18 - 6 * index) & 63) as usize]));
            }
        }
        while !out.len().is_multiple_of(4) {
            out.push('=');
        }
        out
    }

    fn place(path: &str, line: u32, column: u32) -> RecordedPlace {
        RecordedPlace {
            path: path.into(),
            line,
            column,
        }
    }

    #[test]
    fn a_frame_shows_the_original_place_its_segment_leads_to() {
        let map = script_map();
        assert_eq!(
            map.original(&place("/srv/dist/app.js", 1, 7)),
            Ok(place("/srv/dist/app.ts", 3, 5))
        );
        assert_eq!(
            map.original(&place("/srv/dist/app.js", 1, 11)),
            Ok(place("/srv/dist/app.ts", 4, 1))
        );
        assert!(
            map.original(&place("/srv/dist/app.js", 1, 31)).is_err(),
            "a segment without a source maps nowhere"
        );
        assert!(
            map.original(&place("/srv/dist/app.js", 2, 1)).is_err(),
            "a line without segments maps nowhere, even after a mapped one"
        );
    }

    #[test]
    fn a_breakpoint_is_set_where_its_lines_first_expression_starts() {
        let map = script_map();
        let at = |line, column| {
            Position::new(Line::from_zero_based(line), Column::from_zero_based(column))
        };
        assert_eq!(map.positions(Path::new("/srv/dist/app.ts"), 3), [at(0, 0)]);
        assert_eq!(map.positions(Path::new("app.ts"), 4), [at(0, 10)]);
        assert_eq!(map.positions(Path::new("/srv/dist/app.ts"), 2), []);
        assert_eq!(map.positions(Path::new("/srv/other/app.ts"), 3), []);
        assert_eq!(
            map.positions(Path::new("p.ts"), 3),
            [],
            "a name is matched whole"
        );
    }

    #[test]
    fn a_map_that_cannot_be_read_says_why() {
        let missing = ScriptMap::new("/nonexistent/app.js".into(), "app.js.map".into());
        let reason = missing.map().expect_err("no such file");
        assert!(reason.contains("/nonexistent/app.js.map"), "{reason}");
        let remote = ScriptMap::new(
            "/srv/app.js".into(),
            "https://example.com/app.js.map".into(),
        );
        assert!(
            remote
                .map()
                .is_err_and(|reason| reason.contains("https://example.com"))
        );
    }

    #[test]
    fn a_source_map_refuses_a_pipe_even_when_it_contains_valid_json() {
        use std::io::Write as _;
        use std::os::fd::AsRawFd as _;
        let (read, mut write) = std::io::pipe().expect("pipe");
        let json = br#"{"version":3,"sources":["app.ts"],"names":[],"mappings":"AAAA"}"#;
        write.write_all(json).expect("the map bytes");
        drop(write);
        let map = ScriptMap::new(
            "/srv/app.js".into(),
            format!("/dev/fd/{}", read.as_raw_fd()).into(),
        );
        let reason = map
            .map()
            .expect_err("a pipe may block the controller indefinitely");
        assert!(reason.contains("regular file"), "{reason}");
    }

    #[test]
    fn the_sentinel_leaves_out_the_scripts_it_need_not_pause_in() {
        assert!(!in_node_modules(Path::new("/srv/app.ts")));
        assert!(in_node_modules(Path::new("/srv/node_modules/lib/x.ts")));
        assert_eq!(
            sentinel_pattern(true, false),
            "^(?:file://)?/(?!.*/node_modules/)"
        );
        assert_eq!(sentinel_pattern(false, true), "^/");
        let urls = BTreeSet::from(["/a.js".into(), "/b.js".into()]);
        assert_eq!(
            leaving_out("^/".into(), &urls),
            r"(?!(?:\/a\.js|\/b\.js)$)^/"
        );
    }

    fn webpack_map(script: &str, source_url: &str) -> ScriptMap {
        let json = format!(
            r#"{{"version":3,"sources":[{}],"names":[],"mappings":"AAEA,IAAI,MACJ,U"}}"#,
            serde_json::Value::from(source_url)
        );
        let url = format!("data:application/json;base64,{}", base64(json.as_bytes()));
        ScriptMap::new(script.into(), url.into())
    }

    #[test]
    fn webpack_and_bundler_url_sources_bind_breakpoints() {
        let at = |line, column| {
            Position::new(Line::from_zero_based(line), Column::from_zero_based(column))
        };
        for url in [
            "webpack:///./src/shapes.js",
            "webpack://my-app/./src/shapes.js",
            "webpack://@acme/my-app/./src/shapes.js",
            "webpack:///./src/shapes.js?abcd",
            "webpack:///./src/shapes.js#line=1",
            "webpack:///./src/a/../shapes.js",
            "webpack:////srv/dist/src/shapes.js",
        ] {
            let map = webpack_map("/srv/dist/webpackmap.js", url);
            assert_eq!(
                map.positions(Path::new("shapes.js"), 3),
                [at(0, 0)],
                "{url}"
            );
            assert_eq!(
                map.positions(Path::new("src/shapes.js"), 4),
                [at(0, 10)],
                "{url}"
            );
            assert_eq!(
                map.positions(Path::new("/srv/dist/src/shapes.js"), 3),
                [at(0, 0)],
                "{url}"
            );
            assert_eq!(map.positions(Path::new("pes.js"), 3), [], "{url}");
            assert_eq!(map.positions(Path::new("other/shapes.js"), 3), [], "{url}");
            assert!(map.has_source(Path::new("shapes.js")), "{url}");
            assert!(!map.has_source(Path::new("webpackmap.js")), "{url}");
        }

        let encoded = webpack_map("/srv/dist/app.js", "webpack:///./src/my%20shapes.js?v=1");
        assert_eq!(encoded.positions(Path::new("my shapes.js"), 3), [at(0, 0)]);

        let bad_pct = webpack_map("/srv/dist/app.js", "webpack:///./src/bad%ZZ%2.js");
        assert_eq!(bad_pct.positions(Path::new("bad%ZZ%2.js"), 3), [at(0, 0)]);

        let nul_pct = webpack_map("/srv/dist/app.js", "webpack:///./src/nul%00.js");
        assert_eq!(nul_pct.positions(Path::new("nul.js"), 3), []);
    }

    #[test]
    fn webpack_url_resolves_against_project_folder_on_disk() {
        let dir = std::env::temp_dir().join(format!(
            "microscope-webpack-url-test-{}",
            std::process::id()
        ));
        let src_dir = dir.join("src");
        let dist_dir = dir.join("dist");
        std::fs::create_dir_all(&src_dir).expect("create src");
        std::fs::create_dir_all(&dist_dir).expect("create dist");
        let shapes = src_dir.join("shapes.js");
        std::fs::write(&shapes, "export function area() {}\n").expect("write shapes.js");
        let bundle = dist_dir.join("bundle.js");

        let map = webpack_map(
            &bundle.to_string_lossy(),
            "webpack:///./src/shapes.js?hash=123",
        );
        let at = Position::new(Line::from_zero_based(0), Column::from_zero_based(0));
        assert_eq!(map.positions(&shapes, 3), [at]);
        assert_eq!(
            map.original(&place(&bundle.to_string_lossy(), 1, 7)),
            Ok(place(&shapes.to_string_lossy(), 3, 5))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bundle_sharing_filename_with_source_resolves_to_source_not_bundle() {
        let dir = std::env::temp_dir().join(format!(
            "microscope-same-name-bundle-test-{}",
            std::process::id()
        ));
        let dist_dir = dir.join("dist");
        std::fs::create_dir_all(&dist_dir).expect("create dist");
        let source = dir.join("server.js");
        let bundle = dist_dir.join("server.js");
        std::fs::write(&source, "function area() {}\n").expect("write source");
        std::fs::write(&bundle, "function area() {}\n").expect("write bundle");

        let map = webpack_map(&bundle.to_string_lossy(), "webpack:///./server.js");
        let at = Position::new(Line::from_zero_based(0), Column::from_zero_based(0));
        assert_eq!(map.positions(&source, 3), [at]);
        assert_eq!(map.positions(&bundle, 3), []);
        assert_eq!(
            map.original(&place(&bundle.to_string_lossy(), 1, 7)),
            Ok(place(&source.to_string_lossy(), 3, 5))
        );
        assert_eq!(
            map.local_sources(),
            vec![Arc::<str>::from(source.to_string_lossy().as_ref())]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
