use std::path::{Path, PathBuf};
use std::process::Command;

use microscope::{
    BreakpointOptions, BreakpointSpec, ExceptionStops, ExitStatus, LineNumber, SourceLanguage,
    StepKind, StopReason,
};

use crate::session::{LINES, NodeSession};
use crate::support::{ScratchDir, node};

const SOURCE: &str = "maps/app.ts";

#[derive(Debug, Clone, Copy)]
enum Compiler {
    Tsx,

    Bundle,

    ModuleBundle,
}

const COMPILERS: [Compiler; 3] = [Compiler::Tsx, Compiler::Bundle, Compiler::ModuleBundle];

impl Compiler {
    fn script(self, scratch: &Path) -> (Vec<String>, PathBuf) {
        let bundle = |name: &str, format: &str| {
            let out = scratch.join(name);
            let status = Command::new(esbuild())
                .arg(node::fixture(SOURCE))
                .args([
                    "--bundle",
                    "--platform=node",
                    "--sourcemap",
                    "--log-level=warning",
                ])
                .arg(format!("--format={format}"))
                .arg(format!("--outfile={}", out.display()))
                .status()
                .expect("run esbuild");
            assert!(status.success(), "esbuild failed");
            (Vec::new(), out)
        };
        match self {
            Self::Tsx => (
                vec![
                    "--import".to_owned(),
                    tsx().join("dist/loader.mjs").display().to_string(),
                ],
                node::fixture(SOURCE),
            ),
            Self::Bundle => bundle("out.js", "cjs"),
            Self::ModuleBundle => bundle("out.mjs", "esm"),
        }
    }
}

fn tsx() -> PathBuf {
    std::env::var_os("MICROSCOPE_TSX")
        .expect("MICROSCOPE_TSX names tsx; run tests in the dev shell")
        .into()
}

fn esbuild() -> PathBuf {
    std::env::var_os("MICROSCOPE_ESBUILD")
        .expect("MICROSCOPE_ESBUILD names esbuild; run tests in the dev shell")
        .into()
}

fn line_of(marker: &str) -> u32 {
    let text = std::fs::read_to_string(node::fixture(SOURCE)).expect("read the source");
    let index = text
        .lines()
        .position(|line| line.contains(&format!("// {marker}")))
        .expect("a marked line");
    u32::try_from(index + 1).expect("a small line")
}

fn at(marker: &str) -> (BreakpointSpec, BreakpointOptions) {
    (
        BreakpointSpec::Source {
            path: node::fixture(SOURCE),
            line: LineNumber::new(u64::from(line_of(marker))).expect("a line"),
        },
        BreakpointOptions {
            pending: true,
            ..BreakpointOptions::default()
        },
    )
}

pub async fn where_stopped(
    session: &NodeSession,
    name: &str,
) -> (String, u32, SourceLanguage, String) {
    let scenario = &session.scenario;
    let snapshot = scenario
        .operation("snapshot", scenario.handle().snapshot())
        .await;
    let selected = snapshot.selected_frame.expect("a selected frame");
    let trace = scenario
        .operation("backtrace", scenario.handle().backtrace())
        .await;
    let frame = trace
        .frames
        .iter()
        .find(|frame| frame.id == selected)
        .expect("the selected frame is in the backtrace");
    let recorded = frame.recorded.as_ref().expect("a script frame");
    let (path, line) = recorded.place.as_ref().map_or_else(
        || (format!("no place: {:?}", recorded.problem), 0),
        |place| (place.path.to_string(), place.line),
    );
    let variables = scenario
        .operation("variables", scenario.handle().variables())
        .await;
    let value = variables
        .variables
        .iter()
        .find(|variable| &*variable.name == name)
        .map_or_else(
            || "absent".to_owned(),
            |variable| match &variable.state {
                microscope::VariableState::Available {
                    presentation: Some(presentation),
                    ..
                } => presentation.summary.to_string(),
                other => format!("{other:?}"),
            },
        );
    (path, line, recorded.language, value)
}

#[tokio::test]
async fn typescript_stops_at_its_own_lines_through_every_compiler() {
    let source = node::fixture(SOURCE).display().to_string();
    let mut lies = Vec::new();
    for entry in LINES {
        for compiler in COMPILERS {
            let scratch = ScratchDir::new("node-maps");
            let (arguments, script) = compiler.script(scratch.path());
            let arguments = arguments.iter().map(String::as_str).collect::<Vec<_>>();
            let script = script.display().to_string();
            let session = NodeSession::unlaunched_with_node(entry, &script, &arguments);
            let (mut session, reason, _events) =
                session.run_to_stop(vec![at("TOP"), at("NORM")]).await;
            let mut seen = Vec::new();
            let mut reason = reason;
            for (local, next) in [
                ("origin", None),
                ("p", Some(StepKind::OverSource)),
                ("squared", None),
            ] {
                if !matches!(
                    reason,
                    StopReason::Breakpoint { .. } | StopReason::Step { .. }
                ) {
                    break;
                }
                seen.push(where_stopped(&session, local).await);
                reason = match next {
                    None => session.scenario.resume_to_stop().await,
                    Some(kind) => session.scenario.step_to_stop(kind).await,
                };
            }
            let expected = vec![
                (
                    source.clone(),
                    line_of("TOP"),
                    SourceLanguage::TypeScript,
                    match compiler {
                        Compiler::Tsx => "Unavailable(Unbound)",
                        Compiler::Bundle => "undefined",
                        Compiler::ModuleBundle => "absent",
                    }
                    .to_owned(),
                ),
                (
                    source.clone(),
                    line_of("NORM"),
                    SourceLanguage::TypeScript,
                    "{ x: 3, y: 4 }".to_owned(),
                ),
                (
                    source.clone(),
                    line_of("RETURN"),
                    SourceLanguage::TypeScript,
                    "25".to_owned(),
                ),
            ];
            let output = session.output();
            if seen != expected
                || reason != StopReason::Exited(ExitStatus::Code(0))
                || !output.contains("NORM 5 1")
            {
                lies.push(format!(
                    "node {entry} {compiler:?}: saw {seen:#?}, then {reason:?}; output:\n{output}"
                ));
            }
            session.shutdown().await;
        }
    }
    assert!(lies.is_empty(), "{}", lies.join("\n"));
}

#[tokio::test]
async fn an_exception_stops_at_the_typescript_that_throws_it() {
    let source = node::fixture(SOURCE).display().to_string();
    let mut lies = Vec::new();
    for entry in LINES {
        let scratch = ScratchDir::new("node-maps");
        let (arguments, script) = Compiler::Bundle.script(scratch.path());
        assert!(arguments.is_empty());
        let script = script.display().to_string();
        let session = NodeSession::unlaunched_with_node(entry, &script, &[]);
        let stops = ExceptionStops::NONE
            .with("javascript-thrown", true)
            .expect("a filter");
        session
            .scenario
            .operation(
                "choose exceptions",
                session.scenario.handle().set_exception_stops(stops),
            )
            .await;
        let (mut session, reason, _events) = session.run_to_stop(Vec::new()).await;
        let stopped = where_stopped(&session, "reason").await;
        let expected = (
            source.clone(),
            line_of("THROW"),
            SourceLanguage::TypeScript,
            "'mapped'".to_owned(),
        );
        if !matches!(reason, StopReason::LanguageException(_)) || stopped != expected {
            lies.push(format!("node {entry}: {reason:?} at {stopped:?}"));
        }
        let end = session.scenario.resume_to_stop().await;
        if end != StopReason::Exited(ExitStatus::Code(0)) {
            lies.push(format!("node {entry}: then {end:?}"));
        }
        session.shutdown().await;
    }
    assert!(lies.is_empty(), "{}", lies.join("\n"));
}

#[tokio::test]
async fn an_unreadable_source_map_keeps_generated_breakpoints_and_steps() {
    let scratch = ScratchDir::new("node-missing-map");
    let script = scratch.path().join("app.js");
    std::fs::write(&script, "function run(n) {\n  const squared = n * n;\n  return squared + 1;\n}\nconsole.log(run(9));\n//# sourceMappingURL=missing.js.map\n")
        .expect("write the script");
    for entry in ["26"] {
        let pending = NodeSession::unlaunched_with_node(entry, &script.display().to_string(), &[]);
        let breakpoint = (
            BreakpointSpec::Source {
                path: script.clone(),
                line: LineNumber::new(2).expect("a line"),
            },
            BreakpointOptions {
                pending: true,
                ..BreakpointOptions::default()
            },
        );
        let (mut session, reason, _) = pending.run_to_stop(vec![breakpoint]).await;
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "{entry}: {reason:?}"
        );
        let place = where_stopped(&session, "n").await;
        assert_eq!(
            (place.0, place.1, place.3),
            (script.display().to_string(), 2, "9".to_owned())
        );
        assert!(matches!(
            session.scenario.step_to_stop(StepKind::OverSource).await,
            StopReason::Step { .. }
        ));
        let place = where_stopped(&session, "squared").await;
        assert_eq!(
            (place.0, place.1, place.3),
            (script.display().to_string(), 3, "81".to_owned())
        );
        assert_eq!(
            session.scenario.resume_to_stop().await,
            StopReason::Exited(ExitStatus::Code(0))
        );
        session.shutdown().await;
    }
}

#[tokio::test]
async fn webpack_url_source_map_binds_original_and_generated_breakpoints() {
    let scratch = ScratchDir::new("node-webpack-url-map");
    let src_dir = scratch.path().join("src");
    std::fs::create_dir_all(&src_dir).expect("create src dir");
    let original = src_dir.join("shapes.js");
    std::fs::write(
        &original,
        "// header\nfunction area(w, h) {\n  const scaled = w * 2;\n  const result = scaled * h;\n  return result;\n}\nconsole.log(area(3, 4));\n",
    )
    .expect("write shapes.js");

    let bundle = scratch.path().join("webpackmap.js");
    // Line 1: header comment
    // Line 2: function area(w, h) {
    // Line 3:   const scaled = w * 2;
    // Line 4:   const result = scaled * h;   <- maps to shapes.js line 4
    // Line 5:   return result;               <- maps to shapes.js line 5
    // Line 6: }
    // Line 7: const out = area(3, 4);        <- unmapped generated line
    // Line 8: console.log(out);
    std::fs::write(
        &bundle,
        "// webpack bundle\nfunction area(w, h) {\n  const scaled = w * 2;\n  const result = scaled * h;\n  return result;\n}\nconst out = area(3, 4);\nconsole.log(out);\n//# sourceMappingURL=webpackmap.js.map\n",
    )
    .expect("write webpackmap.js");

    // Mappings:
    // gen line 1 (0): empty
    // gen line 2 (1): col 0 -> source 0, orig line 1 (2), col 0  => AACA
    // gen line 3 (2): col 2 -> source 0, orig line 2 (3), col 2  => EACE
    // gen line 4 (3): col 2 -> source 0, orig line 3 (4), col 2  => EACA
    // gen line 5 (4): col 2 -> source 0, orig line 4 (5), col 2  => EACA
    // gen line 6 (5): col 0 -> source 0, orig line 5 (6), col 0  => AACA
    let map = serde_json::json!({
        "version": 3,
        "file": "webpackmap.js",
        "sources": ["webpack:///./src/shapes.js"],
        "names": [],
        "mappings": ";AACA;EACE;EACA;EACA;AACA"
    });
    std::fs::write(
        scratch.path().join("webpackmap.js.map"),
        serde_json::to_string(&map).expect("serialize map"),
    )
    .expect("write map");

    // 1. Breakpoint by relative original filename (`shapes.js:5`) stops in `shapes.js`.
    {
        let pending = NodeSession::unlaunched_with_node("26", &bundle.display().to_string(), &[]);
        let bp = (
            BreakpointSpec::Source {
                path: PathBuf::from("shapes.js"),
                line: LineNumber::new(5).expect("a line"),
            },
            BreakpointOptions {
                pending: true,
                ..BreakpointOptions::default()
            },
        );
        let (mut session, reason, _) = pending.run_to_stop(vec![bp]).await;
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "expected breakpoint stop for shapes.js:5, got {reason:?}"
        );
        let place = where_stopped(&session, "result").await;
        assert_eq!(
            (place.0, place.1, place.3),
            (original.display().to_string(), 5, "24".to_owned())
        );
        assert_eq!(
            session.scenario.resume_to_stop().await,
            StopReason::Exited(ExitStatus::Code(0))
        );
        session.shutdown().await;
    }

    // 2. Breakpoint on a line of the generated bundle itself (`webpackmap.js:8`) also stops.
    {
        let pending = NodeSession::unlaunched_with_node("26", &bundle.display().to_string(), &[]);
        let bp = (
            BreakpointSpec::Source {
                path: PathBuf::from("webpackmap.js"),
                line: LineNumber::new(8).expect("a line"),
            },
            BreakpointOptions {
                pending: true,
                ..BreakpointOptions::default()
            },
        );
        let (mut session, reason, _) = pending.run_to_stop(vec![bp]).await;
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "expected breakpoint stop on generated bundle webpackmap.js:8, got {reason:?}"
        );
        let place = where_stopped(&session, "out").await;
        assert_eq!(
            (place.0, place.1, place.3),
            (bundle.display().to_string(), 8, "24".to_owned())
        );
        assert_eq!(
            session.scenario.resume_to_stop().await,
            StopReason::Exited(ExitStatus::Code(0))
        );
        session.shutdown().await;
    }
}

#[tokio::test]
async fn webpack_bundle_sharing_filename_with_source_binds_full_path() {
    let scratch = ScratchDir::new("node-same-name-bundle");
    let dist = scratch.path().join("dist");
    std::fs::create_dir_all(&dist).expect("create dist");
    let source = scratch.path().join("server.js");
    let bundle = dist.join("server.js");
    let body = concat!(
        "// h\n",
        "function area(w, h) {\n",
        "  const s = w * 2;\n",
        "  const r = s * h;\n",
        "  return r;\n",
        "}\n",
        "console.log(area(3, 4));\n",
    );
    std::fs::write(&source, body).expect("write source");
    std::fs::write(
        &bundle,
        format!("{body}//# sourceMappingURL=server.js.map\n"),
    )
    .expect("write bundle");
    let map = serde_json::json!({
        "version": 3,
        "sources": ["webpack:///./server.js"],
        "names": [],
        "mappings": ";AACA;EACE;EACA;EACA;AACA"
    });
    std::fs::write(
        dist.join("server.js.map"),
        serde_json::to_string(&map).expect("serialize map"),
    )
    .expect("write map");

    let pending = NodeSession::unlaunched_with_node("26", &bundle.display().to_string(), &[]);
    let bp = (
        BreakpointSpec::Source {
            path: source.clone(),
            line: LineNumber::new(5).expect("a line"),
        },
        BreakpointOptions {
            pending: true,
            ..BreakpointOptions::default()
        },
    );
    let (mut session, reason, _) = pending.run_to_stop(vec![bp]).await;
    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "expected breakpoint stop for {}, got {reason:?}",
        source.display()
    );
    let place = where_stopped(&session, "r").await;
    assert_eq!(
        (place.0, place.1, place.3),
        (source.display().to_string(), 5, "24".to_owned())
    );
    assert_eq!(
        session.scenario.resume_to_stop().await,
        StopReason::Exited(ExitStatus::Code(0))
    );
    session.shutdown().await;
}
