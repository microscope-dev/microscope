//! Controller-only filesystem work. A scan never runs on the DAP thread.
use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{App, Role, json_response, plain};
use anyhow::{Result, ensure};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, Method, StatusCode},
    response::Response,
};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub(super) enum Request {
    Discover {
        paths: Vec<PathBuf>,
        folder: Option<PathBuf>,
    },
    Search {
        paths: Vec<PathBuf>,
        query: String,
        #[serde(default)]
        symbols: bool,
    },
    Resolve {
        path: PathBuf,
        line: u32,
        column: u32,
        references: bool,
        trusted: bool,
    },
}

pub(super) async fn handle(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Json(request): Json<Request>,
) -> Response {
    if app.role(&headers) != Some(Role::Control) || !app.can_read_dashboard(&Method::POST, &headers)
    {
        return plain(
            StatusCode::FORBIDDEN,
            "Only a controller can browse project folders",
        );
    }
    let Ok(permit) = app.search_slots.clone().try_acquire_owned() else {
        return plain(
            StatusCode::TOO_MANY_REQUESTS,
            "Navigation is busy. Try again.",
        );
    };
    let servers = app.servers.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        match request {
            Request::Discover { paths, folder } => discover(&paths, folder.as_deref()),
            Request::Search {
                paths,
                query,
                symbols,
            } => search(&paths, &query, symbols),
            Request::Resolve {
                path,
                line,
                column,
                references,
                trusted,
            } => servers.resolve(&path, line, column, references, trusted),
        }
    })
    .await;
    match result {
        Ok(Ok(body)) => json_response(StatusCode::OK, &body),
        Ok(Err(error)) => plain(StatusCode::BAD_REQUEST, &error.to_string()),
        Err(_) => plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not complete navigation",
        ),
    }
}

fn safe_root(path: &Path) -> bool {
    path.is_absolute()
        && path.parent().is_some()
        && !std::env::var_os("HOME").is_some_and(|home| Path::new(&home).starts_with(path))
}
pub(super) fn project(path: &Path) -> Option<PathBuf> {
    let mut package = None;
    for dir in path.parent()?.ancestors() {
        if !safe_root(dir) {
            break;
        }
        if dir.join(".git").exists() {
            return Some(dir.to_owned());
        }
        if package.is_none()
            && [
                "Cargo.toml",
                "go.mod",
                "package.json",
                "pyproject.toml",
                "build.zig",
                "compile_commands.json",
                "CMakeLists.txt",
                "tsconfig.json",
            ]
            .iter()
            .any(|name| dir.join(name).is_file())
        {
            package = Some(dir.to_owned());
        }
    }
    package
}

fn discover(paths: &[PathBuf], folder: Option<&Path>) -> Result<Value> {
    let root = if let Some(path) = folder {
        ensure!(path.is_absolute(), "Enter an absolute directory path");
        let real = path.canonicalize()?;
        ensure!(
            real.is_dir() && safe_root(&real),
            "Choose a project directory below your home or filesystem root"
        );
        Some(real)
    } else {
        let dirs = paths
            .iter()
            .filter(|p| p.is_absolute() && p.is_file())
            .filter_map(|p| {
                p.canonicalize()
                    .ok()
                    .and_then(|p| p.parent().map(Path::to_path_buf))
            })
            .collect::<BTreeSet<_>>();
        let roots = dirs
            .iter()
            .take(256)
            .filter_map(|p| project(&p.join("_")))
            .collect::<BTreeSet<_>>();
        roots.first().filter(|_| roots.len() == 1).cloned()
    };
    let mut files = Vec::new();
    let mut remaining = 100_000;
    if let Some(dir) = &root {
        walk(dir, dir, &mut Vec::new(), &mut files, &mut remaining);
    }
    files.sort_unstable();
    Ok(json!({"files":files,"root":root,"limited":remaining==0}))
}

struct Rule {
    pattern: Regex,
    include: bool,
    directory: bool,
}
fn rule(base: &str, line: &str) -> Option<Rule> {
    let line = line.trim_end();
    let include = line.starts_with('!');
    let line = line.strip_prefix('!').unwrap_or(line);
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let directory = line.ends_with('/');
    let line = line.trim_end_matches('/');
    let mut pattern = format!("^{}", regex::escape(base));
    if !line.contains('/') {
        pattern.push_str("(?:.*/)?");
    }
    let mut chars = line.trim_start_matches('/').chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '*' if chars.next_if_eq(&'*').is_some() => {
                pattern.push_str(if chars.next_if_eq(&'/').is_some() {
                    "(?:.*/)?"
                } else {
                    ".*"
                });
            }
            '*' => pattern.push_str("[^/]*"),
            '?' => pattern.push_str("[^/]"),
            '\\' => pattern.push_str(&regex::escape(&chars.next()?.to_string())),
            '[' => {
                pattern.push('[');
                if chars.next_if_eq(&'!').is_some() {
                    pattern.push('^');
                }
                for c in chars.by_ref() {
                    pattern.push(c);
                    if c == ']' {
                        break;
                    }
                }
            }
            _ => pattern.push_str(&regex::escape(&ch.to_string())),
        }
    }
    pattern.push('$');
    Some(Rule {
        pattern: Regex::new(&pattern).ok()?,
        include,
        directory,
    })
}

fn walk(
    root: &Path,
    dir: &Path,
    rules: &mut Vec<Rule>,
    files: &mut Vec<PathBuf>,
    remaining: &mut usize,
) {
    let Ok(entries) = dir.read_dir() else {
        return;
    };
    let Ok(relative) = dir.strip_prefix(root) else {
        return;
    };
    if relative.components().count() > 40 {
        return;
    }
    let start = rules.len();
    let base = if dir == root {
        String::new()
    } else {
        format!("{}/", relative.display())
    };
    for file in [".gitignore", ".ignore"] {
        let path = dir.join(file);
        if !path.is_symlink()
            && let Some(text) = read_text(&path, 64 * 1024)
        {
            rules.extend(text.lines().take(512).filter_map(|line| rule(&base, line)));
        }
    }
    for entry in entries.flatten() {
        if *remaining == 0 || files.len() >= 30_000 {
            *remaining = 0;
            break;
        }
        *remaining -= 1;
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with('.')
            || kind.is_symlink()
            || (kind.is_dir()
                && matches!(
                    name,
                    "target"
                        | "dist"
                        | "build"
                        | "node_modules"
                        | "zig-out"
                        | "__pycache__"
                        | "vendor"
                        | "out"
                        | "venv"
                ))
        {
            continue;
        }
        let rel = format!("{base}{name}");
        if rules
            .iter()
            .rev()
            .find(|r| (!r.directory || kind.is_dir()) && r.pattern.is_match(&rel))
            .is_some_and(|r| !r.include)
        {
            continue;
        }
        let path = entry.path();
        if kind.is_dir() {
            walk(root, &path, rules, files, remaining);
        } else if kind.is_file() && supported(&path) {
            files.push(path);
        }
    }
    rules.truncate(start);
}

pub(super) fn read_text(path: &Path, max: u64) -> Option<String> {
    // Relative build paths must first be resolved by the debug adapter.
    if !path.is_absolute() {
        return None;
    }
    let meta = path.metadata().ok()?;
    if !meta.is_file() || meta.len() > max {
        return None;
    }
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(max + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() as u64 <= max && !text.contains('\0')).then_some(text)
}

pub(super) fn snippet(text: &str) -> String {
    text.trim().chars().take(240).collect()
}

fn search(paths: &[PathBuf], query: &str, symbols: bool) -> Result<Value> {
    ensure!(
        query.len() <= 512 && (symbols || !query.is_empty()),
        "Enter a shorter search"
    );
    let mut hits = Vec::new();
    let mut bytes = 0;
    let mut skipped = 0;
    let declaration = Regex::new(
        r"^\s*(?:(?:pub(?:\([^)]*\))?|async|export|default|static|const|virtual|inline|extern|unsafe|public|private|protected|override)\s+)*(?:(?:struct|class|interface|enum|type|trait|fn|function|def|func(?:\s*\([^)]*\))?)\s+([a-zA-Z_$][\w$]*)|(?:[\w:*&<>]+\s+)+[*&]?([a-zA-Z_$][\w$]*)\s*\()",
    )?;
    let needle = query.to_lowercase();
    'files: for path in paths {
        if bytes > 128 * 1024 * 1024 {
            break;
        }
        let Some(text) = read_text(path, 2 * 1024 * 1024) else {
            skipped += 1;
            continue;
        };
        bytes += text.len();
        for (index, line) in text.lines().enumerate() {
            if symbols {
                if line.trim_start().starts_with("return ") {
                    continue;
                }
                if let Some(name) = declaration
                    .captures(line)
                    .and_then(|c| c.get(1).or_else(|| c.get(2)))
                    && name.as_str().to_lowercase().contains(&needle)
                {
                    hits.push(json!({"path":path,"line":index+1,"name":name.as_str(),"text":snippet(line)}));
                }
            } else if let Some(at) = line.find(query) {
                hits.push(json!({"path":path,"line":index+1,"column":line.get(..at).unwrap_or_default().encode_utf16().count(),"text":snippet(line)}));
            }
            if hits.len() >= 500 {
                break 'files;
            }
        }
    }
    Ok(json!({"hits":hits,"limited":hits.len()>=500 || bytes>128*1024*1024,"skipped":skipped}))
}

fn supported(path: &Path) -> bool {
    path.extension().and_then(|x| x.to_str()).is_some_and(|x| {
        matches!(
            x,
            "rs" | "go"
                | "zig"
                | "c"
                | "cpp"
                | "cxx"
                | "cc"
                | "C"
                | "m"
                | "mm"
                | "h"
                | "hpp"
                | "hh"
                | "hxx"
                | "inc"
                | "js"
                | "jsx"
                | "cjs"
                | "mjs"
                | "ts"
                | "tsx"
                | "cts"
                | "mts"
                | "py"
                | "pyi"
                | "pyw"
                | "s"
                | "S"
                | "asm"
                | "cu"
                | "swift"
                | "java"
                | "rb"
                | "lua"
                | "sh"
                | "toml"
                | "json"
                | "yaml"
                | "yml"
                | "md"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ignore_rules_are_relative_and_support_negation() {
        let r = rule("src/", "**/temp?.rs").expect("rule");
        assert!(r.pattern.is_match("src/a/temp1.rs"));
        assert!(r.pattern.is_match("src/temp1.rs"));
        assert!(!r.pattern.is_match("temp1.rs"));
        assert!(rule("", "!/src/lib.rs").expect("rule").include);
        assert!(!safe_root(Path::new("/")));
    }
    #[test]
    fn project_search_is_literal_and_outlines_are_separate() {
        assert!(read_text(Path::new("Cargo.toml"), 1024 * 1024).is_none());
        let paths = [PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/web/navigation.rs")];
        let found = search(&paths, "fn discover(", false).expect("query");
        assert_eq!(
            found
                .pointer("/hits/0/text")
                .and_then(Value::as_str)
                .map(|s| s.starts_with("fn discover(")),
            Some(true)
        );
        assert_eq!(
            search(&paths, "discover", true)
                .expect("outline")
                .pointer("/hits/0/name"),
            Some(&json!("discover"))
        );
    }
}
