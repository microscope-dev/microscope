//! The page that runs visualizers. Its CSP sandboxes it into an opaque origin
//! with no network, cookies, or storage; each visualizer runs in a worker as a
//! zero-import WebAssembly module with a fresh instance per draw.

use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse as _, Response};

const FRAME: &str = include_str!("../../../../web/src/visualize/frame.js");

const SECTION: &str = include_str!("../../../../web/src/visualize/section.js");

const WORKER: &str = include_str!("../../../../web/src/visualize/worker.js");

/// Only the isolated frame and its workers compile WebAssembly visualizers.
const POLICY: &str = "sandbox allow-scripts; default-src 'none'; \
    script-src 'unsafe-inline' 'wasm-unsafe-eval'; worker-src blob:; \
    frame-ancestors 'self'; base-uri 'none'; form-action 'none'";

pub fn response() -> Response {
    let mut response = (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        page(),
    )
        .into_response();
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(POLICY),
    );
    response
}

fn worker_source() -> String {
    let mut out = String::with_capacity(SECTION.len() + WORKER.len() + 1);
    for line in SECTION.lines() {
        out.push_str(line.strip_prefix("export ").unwrap_or(line));
        out.push('\n');
    }
    out.push_str(WORKER);
    out
}

fn page() -> String {
    format!(
        "<!doctype html>\n<meta charset=\"utf-8\">\n<title>microscope renderers</title>\n\
         <script>\nconst WORKER_SOURCE = {};\n{FRAME}</script>\n",
        script_string(&worker_source())
    )
}

/// JS source as a JSON string, with `<` escaped so `</script>` cannot end the tag.
fn script_string(text: &str) -> String {
    // A JSON string always fits in one JS string literal (ES2019 allows U+2028 in them).
    serde_json::Value::from(text)
        .to_string()
        .replace('<', "\\u003c")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_frames_script_holds_nothing_that_ends_it() {
        let page = page();
        assert_eq!(page.matches("</script").count(), 1);
        assert!(!FRAME.contains('<'), "frame.js is inlined as it is");
        assert!(page.contains("WORKER_SOURCE = \""));
        assert!(
            !worker_source()
                .lines()
                .any(|line| line.starts_with("export ")),
            "classic worker script must not contain module export statements"
        );
    }

    #[test]
    fn a_script_string_reads_back_as_the_same_text() {
        let text = "a \"b\" \\ </script>\n\t\u{1}\u{2028}é";
        let quoted = script_string(text);
        assert!(!quoted.contains('<'));
        let back: String = serde_json::from_str(&quoted).expect("JSON reads a JS string");
        assert_eq!(back, text);
    }
}
