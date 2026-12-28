use std::fs;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::header;
use http_body::Body as _;
use microscope_visual::VisualEngine;
use serde_json::json;
use tokio::sync::broadcast;

use super::watch::{
    WatchSnapshot, WatchState, draw_preview, draw_summary, watch_events, watch_index,
};
use super::{
    BuildArgs, EMBEDDED_C_SDK, Lang, NewArgs, TempBuildDir, build_c_with_clang, run_build, run_new,
};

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
        lang: Lang::Rust,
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
fn new_build_and_check_work_for_c_and_zig_outside_repo() {
    // Temp dir lives in /tmp with no ancestor `sdk/` directory — proves embedded SDK works anywhere.
    let dir = scratch_dir("c-zig-outside");
    for (lang, name, ext) in [(Lang::C, "c-bars", "c"), (Lang::Zig, "zig-bars", "zig")] {
        run_new(&NewArgs {
            name: name.to_owned(),
            lang,
            dir: dir.clone(),
            sdk: None,
        })
        .expect("scaffold");
        let src = dir.join(format!("{name}.{ext}"));
        let out_wasm = dir.join(format!("{name}.wasm"));
        let built = run_build(&BuildArgs {
            path: src.clone(),
            out: Some(out_wasm.clone()),
            check: false,
        })
        .expect("build");
        assert_eq!(built.names, vec![name.to_owned()]);
        assert!(out_wasm.is_file());

        run_build(&BuildArgs {
            path: src,
            out: Some(out_wasm),
            check: true,
        })
        .expect("check");

        let preview = draw_preview(
            &built.bytes,
            None,
            &json!({ "values": [10, 80, 40] }),
            640,
            240,
        )
        .expect("draw");
        assert!(preview.summary.contains(name), "{}", preview.summary);
        assert!(
            preview.summary.contains("4 marks"),
            "expected 3 bars + 1 title: {}",
            preview.summary
        );
        assert!(
            preview.summary.contains("1 controls"),
            "expected Threshold slider: {}",
            preview.summary
        );
        assert!(
            preview.summary.contains("3 values"),
            "expected caption: {}",
            preview.summary
        );
        let svg = preview.svg.expect("rendered svg");
        assert!(svg.starts_with("<svg ") && svg.ends_with("</svg>"));
        assert!(svg.contains("<rect "), "{svg}");
        assert!(svg.contains("<text "), "{svg}");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn build_c_with_clang_fallback_produces_valid_wasm() {
    let dir = scratch_dir("c-clang");
    run_new(&NewArgs {
        name: "clang-bars".to_owned(),
        lang: Lang::C,
        dir: dir.clone(),
        sdk: None,
    })
    .expect("scaffold C");
    let src = dir.join("clang-bars.c");
    let tmp = TempBuildDir::create("test-clang").expect("temp dir");
    let _hdr = tmp
        .write_exclusive("microscope_visualizer.h", EMBEDDED_C_SDK)
        .expect("write embedded header");
    let out_wasm = tmp.path().join("out.wasm");
    let bytes = build_c_with_clang(&src, tmp.path(), &out_wasm).expect("clang build");

    let engine = VisualEngine::new();
    let compiled = engine.compile(&bytes).expect("compile clang wasm");
    assert_eq!(compiled.names(), &["clang-bars".to_owned()]);
    let summary = draw_summary(&bytes, None, &json!({ "values": [20, 90] }), 400, 160)
        .expect("draw clang wasm");
    assert!(summary.contains("clang-bars:"), "{summary}");
    assert!(summary.contains("3 marks"), "{summary}");
    assert!(summary.contains("1 controls"), "{summary}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn scaffold_rust_validates_explicit_sdk_and_handles_missing_sdk() {
    let dir = scratch_dir("rust-sdk-check");
    let missing = run_new(&NewArgs {
        name: "bad-sdk".to_owned(),
        lang: Lang::Rust,
        dir: dir.clone(),
        sdk: Some(dir.join("does-not-exist")),
    });
    assert!(missing.is_err(), "nonexistent --sdk should fail");

    let not_a_crate = dir.join("empty");
    fs::create_dir_all(&not_a_crate).expect("mkdir");
    let missing_toml = run_new(&NewArgs {
        name: "bad-sdk-2".to_owned(),
        lang: Lang::Rust,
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
