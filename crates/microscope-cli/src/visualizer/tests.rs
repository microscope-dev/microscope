use std::fs;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::header;
use http_body::Body as _;
use serde_json::json;
use tokio::sync::broadcast;

use super::watch::{WatchSnapshot, WatchState, draw_summary, watch_events, watch_index};
use super::{BuildArgs, NewArgs, run_build, run_new};

fn scratch_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "microscope-vis-test-{label}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

#[test]
fn new_build_check_and_warm_rebuild_roundtrip_rust() {
    let dir = scratch_dir("rust");
    let sdk = repo_root().join("sdk/rust-visualizer");
    run_new(&NewArgs {
        name: "demo-bars".to_owned(),
        dir: dir.clone(),
        sdk: Some(sdk),
    })
    .expect("scaffold Rust visualizer");

    let crate_dir = dir.join("demo-bars");
    let out_wasm = dir.join("demo-bars.wasm");
    let first = run_build(&BuildArgs {
        path: crate_dir.clone(),
        out: Some(out_wasm.clone()),
        check: false,
    })
    .expect("first build");
    assert_eq!(first.names, vec!["demo-bars".to_owned()]);
    assert!(out_wasm.is_file());

    run_build(&BuildArgs {
        path: crate_dir.clone(),
        out: Some(out_wasm.clone()),
        check: true,
    })
    .expect("reproducible check passes");

    let summary = draw_summary(
        &first.bytes,
        None,
        &json!({ "values": [10, 80, 40] }),
        640,
        240,
    )
    .expect("draw summary");
    assert!(summary.contains("demo-bars:"), "{summary}");
    assert!(summary.contains("1 controls"), "{summary}");
    assert!(summary.contains("3 values"), "{summary}");

    let lib = crate_dir.join("src/lib.rs");
    let text = fs::read_to_string(&lib).expect("read lib.rs");
    fs::write(&lib, text.replace("values", "items")).expect("edit lib.rs");
    let warm = run_build(&BuildArgs {
        path: crate_dir,
        out: Some(out_wasm),
        check: false,
    })
    .expect("warm rebuild");
    assert!(
        warm.elapsed < Duration::from_secs(10),
        "warm rebuild took {:?}",
        warm.elapsed
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn scaffold_rust_validates_explicit_sdk_and_handles_missing_sdk() {
    let dir = scratch_dir("rust-sdk-check");
    let missing = run_new(&NewArgs {
        name: "bad-sdk".to_owned(),
        dir: dir.clone(),
        sdk: Some(dir.join("does-not-exist")),
    });
    assert!(missing.is_err(), "nonexistent --sdk should fail");

    let not_a_crate = dir.join("empty");
    fs::create_dir_all(&not_a_crate).expect("mkdir");
    let missing_toml = run_new(&NewArgs {
        name: "bad-sdk-2".to_owned(),
        dir: dir.clone(),
        sdk: Some(not_a_crate),
    });
    assert!(
        missing_toml.is_err(),
        "--sdk without Cargo.toml should fail"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn watch_index_escapes_html_and_events_stream_live_updates() {
    let (tx, _) = broadcast::channel::<String>(8);
    let initial = WatchSnapshot {
        summary: "<script>alert('xss')</script> & built ok".to_owned(),
        svg: Some("<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".to_owned()),
        controls: vec!["<b>Threshold</b>: 50".to_owned()],
        error: None,
        version: 1,
    };
    let state = WatchState {
        snapshot: Arc::new(Mutex::new(initial)),
        wasm: Arc::new(Mutex::new(Vec::new())),
        tx: tx.clone(),
    };

    let resp = watch_index(State(state.clone())).await;
    let csp = resp
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        csp.contains("img-src 'self' data:"),
        "watch_index CSP must allow inline PNG data URIs: {csp}"
    );
    let mut body = resp.into_body();
    let mut html_bytes = Vec::new();
    while let Some(frame) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
        if let Ok(data) = frame.expect("frame").into_data() {
            html_bytes.extend_from_slice(&data);
        }
    }
    let html = String::from_utf8(html_bytes).expect("utf8 html");
    assert!(
        !html.contains("<script>alert('xss')</script>"),
        "raw script tag leaked into HTML: {html}"
    );
    assert!(
        html.contains("&lt;script&gt;alert(&#39;xss&#39;)&lt;/script&gt; &amp; built ok"),
        "escaped summary missing: {html}"
    );
    assert!(
        html.contains("&lt;b&gt;Threshold&lt;/b&gt;: 50"),
        "escaped control badge missing: {html}"
    );

    let sse_resp = watch_events(State(state)).await;
    assert_eq!(
        sse_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/event-stream")
    );
    let mut sse_body = sse_resp.into_body();
    let first_frame = tokio::time::timeout(
        Duration::from_secs(2),
        std::future::poll_fn(|cx| Pin::new(&mut sse_body).poll_frame(cx)),
    )
    .await
    .expect("first frame timeout")
    .expect("first frame present")
    .expect("first frame ok")
    .into_data()
    .expect("data frame");
    let first_str = std::str::from_utf8(&first_frame).expect("utf8");
    assert!(first_str.starts_with("data: "), "{first_str}");
    assert!(first_str.contains("\"version\":1"), "{first_str}");

    let _ = tx.send(json!({ "summary": "rebuilt v2", "version": 2 }).to_string());
    let second_frame = tokio::time::timeout(
        Duration::from_secs(2),
        std::future::poll_fn(|cx| Pin::new(&mut sse_body).poll_frame(cx)),
    )
    .await
    .expect("second frame timeout")
    .expect("second frame present")
    .expect("second frame ok")
    .into_data()
    .expect("data frame");
    let second_str = std::str::from_utf8(&second_frame).expect("utf8");
    assert!(second_str.starts_with("data: "), "{second_str}");
    assert!(second_str.contains("rebuilt v2"), "{second_str}");
}

#[test]
fn draw_preview_emits_inherited_text_fill_and_png_images() {
    let preview = super::watch::draw_preview(
        microscope_visual::BUILT_IN_VISUALIZERS_WASM,
        Some("bar-chart"),
        &json!({ "values": [10, 40, 25] }),
        480,
        240,
    )
    .expect("bar-chart preview");
    let svg = preview.svg.expect("svg output");
    let text_tags: Vec<&str> = svg
        .split("<text")
        .skip(1)
        .filter_map(|rest| rest.split('>').next())
        .collect();
    assert!(!text_tags.is_empty(), "expected text labels in bar-chart");
    for tag in text_tags {
        assert!(
            !tag.contains("fill=\"none\""),
            "text mark must inherit palette ink rather than fill=none: <text{tag}>"
        );
    }

    // 65x65 heatmap (> 4,096 pixels) must emit a data:image/png;base64 image instead of gray rect.
    let grid: Vec<Vec<f64>> = (0_u16..65)
        .map(|r| (0_u16..65).map(|c| f64::from(r + c)).collect())
        .collect();
    let heat = super::watch::draw_preview(
        microscope_visual::BUILT_IN_VISUALIZERS_WASM,
        Some("heatmap"),
        &json!({ "values": grid }),
        480,
        240,
    )
    .expect("heatmap preview");
    let heat_svg = heat.svg.expect("heatmap svg");
    assert!(
        heat_svg.contains("href=\"data:image/png;base64,"),
        "large image mark (>4096 px) must render as base64 PNG: {heat_svg}"
    );
    assert!(
        !heat_svg.contains("fill=\"#e5e7eb\" stroke=\"#9ca3af\""),
        "legacy gray placeholder rect must not appear"
    );
}
