//! The built web app. Release builds embed `build/web`; other builds read it
//! from disk on each request, so `just web-build` shows without a rebuild.

use std::borrow::Cow;

#[cfg(not(debug_assertions))]
static EMBEDDED: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));

#[cfg(debug_assertions)]
const DIRECTORY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../build/web");

const UNBUILT: &str = "<!doctype html><head><meta charset=utf-8><title>microscope web</title>\
</head><body style=\"font:15px system-ui;padding:2em\"><h1>The web app is not built</h1>\
<p>Run <code>just web-build</code>, then reload.</p>";

#[derive(Debug)]
pub struct Asset {
    pub bytes: Cow<'static, [u8]>,
    pub media_type: &'static str,
    /// Vite names files under `assets/` by their content, so they never change.
    pub immutable: bool,
}

/// Finds what to serve at `path`: the app's page for `/` and every route
/// under `/app`, a file by name, or nothing.
pub fn find(path: &str) -> Option<Asset> {
    find_in(path, read)
}

fn find_in(path: &str, read: impl Fn(&str) -> Option<Cow<'static, [u8]>>) -> Option<Asset> {
    let page = path == "/" || path == "/app" || path.starts_with("/app/");
    let name = if page {
        "index.html"
    } else {
        let name = path.strip_prefix('/')?;
        if name.is_empty()
            || name
                .split('/')
                .any(|part| part.is_empty() || part == ".." || part.starts_with('.'))
        {
            return None;
        }
        name
    };

    let bytes = read(name).or_else(|| page.then_some(Cow::Borrowed(UNBUILT.as_bytes())))?;
    Some(Asset {
        bytes,
        media_type: media_type(name),
        immutable: name.starts_with("assets/"),
    })
}

#[cfg(debug_assertions)]
fn read(name: &str) -> Option<Cow<'static, [u8]>> {
    std::fs::read(std::path::Path::new(DIRECTORY).join(name))
        .ok()
        .map(Cow::Owned)
}

#[cfg(not(debug_assertions))]
fn read(name: &str) -> Option<Cow<'static, [u8]>> {
    EMBEDDED
        .iter()
        .find(|(embedded, _)| *embedded == name)
        .map(|(_, bytes)| Cow::Borrowed(*bytes))
}

fn media_type(name: &str) -> &'static str {
    match name.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("wasm") => "application/wasm",
        Some("json" | "map") => "application/json",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn built(name: &str) -> Option<Cow<'static, [u8]>> {
        match name {
            "index.html" => Some(Cow::Borrowed(b"<html>app</html>")),
            "assets/index-1.js" => Some(Cow::Borrowed(b"js")),
            "favicon.svg" => Some(Cow::Borrowed(b"<svg/>")),
            _ => None,
        }
    }

    #[test]
    fn routes_under_app_load_the_page_and_files_are_found_by_name() {
        for route in ["/", "/app", "/app/", "/app/debug/s/local", "/app/x.js"] {
            let page = find_in(route, built).expect(route);
            assert_eq!(&*page.bytes, b"<html>app</html>", "{route}");
            assert_eq!(page.media_type, "text/html; charset=utf-8");
            assert!(!page.immutable);
        }

        let script = find_in("/assets/index-1.js", built).expect("a script");
        assert_eq!(&*script.bytes, b"js");
        assert_eq!(script.media_type, "text/javascript; charset=utf-8");
        assert!(script.immutable);
        assert!(!find_in("/favicon.svg", built).expect("an icon").immutable);

        for missing in [
            "/missing.js",
            "/application",
            "/apps/x",
            "/api/local",
            "/index.html/",
            "/../Cargo.toml",
            "/assets/../../etc/passwd",
            "/.git/config",
            "//etc/passwd",
        ] {
            assert!(find_in(missing, built).is_none(), "{missing}");
        }
    }

    #[test]
    fn an_unbuilt_app_says_how_to_build_it_but_only_for_pages() {
        let page = find_in("/app/debug/start", |_| None).expect("a page");
        assert!(
            String::from_utf8_lossy(&page.bytes).contains("just web-build"),
            "{page:?}"
        );
        assert!(find_in("/assets/index-1.js", |_| None).is_none());
    }
}
