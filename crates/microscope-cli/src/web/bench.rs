//! HTTP endpoints serving `microscope bench --web` and `microscope web <bench.json>`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path as RoutePath, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use microscope_engine::profiler::{Disassembly, Look, Profile, Query, Source};
use serde::Serialize;
use serde_json::{Value, json};

use crate::cli::bench::report::{BenchArtifact, BenchReport, ProfileExplanation};
use crate::cli::bench::show::load_artifact;

use super::{App, Target, json_response, plain};

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/api/bench", get(get_bench))
        .route(
            "/api/bench/captures/{case_idx}/{cand_idx}/{side}",
            get(get_capture),
        )
        .route("/api/bench/disassemble", get(get_disassembly))
}

fn bench_report_path(app: &App) -> Option<&Path> {
    match &app.target {
        Target::Bench { report_path } => Some(report_path.as_path()),
        _ => None,
    }
}

fn select_case(artifact: &BenchArtifact, case_idx: usize) -> Option<&BenchReport> {
    match artifact {
        BenchArtifact::Single(rep) => (case_idx == 0).then_some(rep.as_ref()),
        BenchArtifact::Sweep(sw) => sw.cases.get(case_idx).map(|c| &c.report),
    }
}

fn select_explanation(
    artifact: &BenchArtifact,
    case_idx: usize,
    cand_idx: usize,
) -> Option<&ProfileExplanation> {
    let report = select_case(artifact, case_idx)?;
    let cand = report
        .candidates
        .iter()
        .find(|c| c.candidate_index == cand_idx)?;
    cand.profile_explanation
        .as_ref()
        .filter(|exp| exp.available)
}

async fn get_bench(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if !app.can_read_dashboard(&Method::GET, &headers) {
        return plain(StatusCode::FORBIDDEN, "open the link Microscope printed");
    }
    let Some(path) = bench_report_path(&app).map(Path::to_path_buf) else {
        return plain(StatusCode::NOT_FOUND, "not serving a benchmark report");
    };
    let loaded = tokio::task::spawn_blocking(move || load_artifact(&path)).await;
    match loaded {
        Ok(Ok(artifact)) => match serde_json::to_value(&artifact) {
            Ok(val) => json_response(StatusCode::OK, &val),
            Err(err) => plain(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
        },
        Ok(Err(err)) => plain(StatusCode::INTERNAL_SERVER_ERROR, &format!("{err:#}")),
        Err(err) => plain(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

async fn get_capture(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    RoutePath((case_idx, cand_idx, side)): RoutePath<(usize, usize, String)>,
) -> Response {
    if !app.can_read_dashboard(&Method::GET, &headers) {
        return plain(StatusCode::FORBIDDEN, "open the link Microscope printed");
    }
    let Some(report_path) = bench_report_path(&app).map(Path::to_path_buf) else {
        return plain(StatusCode::NOT_FOUND, "not serving a benchmark report");
    };
    let capture_path =
        tokio::task::spawn_blocking(move || -> Result<PathBuf, (StatusCode, String)> {
            let artifact = load_artifact(&report_path)
                .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")))?;
            let Some(exp) = select_explanation(&artifact, case_idx, cand_idx) else {
                return Err((
                    StatusCode::NOT_FOUND,
                    "no follow-up profile available for this candidate".to_owned(),
                ));
            };
            let raw = match side.as_str() {
                "baseline" => exp.baseline_profile.as_deref(),
                "candidate" => exp.candidate_profile.as_deref(),
                _ => {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "side must be 'baseline' or 'candidate'".to_owned(),
                    ));
                }
            };
            let Some(raw) = raw else {
                return Err((
                    StatusCode::NOT_FOUND,
                    format!("no {side} profile path recorded"),
                ));
            };
            Ok(PathBuf::from(raw))
        })
        .await;

    let path = match capture_path {
        Ok(Ok(p)) => p,
        Ok(Err((status, msg))) => return plain(status, &msg),
        Err(err) => return plain(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    };

    match tokio::fs::read(&path).await {
        Ok(bytes) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "application/octet-stream"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            Body::from(bytes),
        )
            .into_response(),
        Err(err) => plain(
            StatusCode::NOT_FOUND,
            &format!("cannot read {}: {err}", path.display()),
        ),
    }
}

struct DisasmParams {
    case: usize,
    candidate: usize,
    symbol: String,
    base_symbol: Option<String>,
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes.get(i).copied() {
            Some(b'+') => {
                out.push(b' ');
                i += 1;
            }
            Some(b'%') if i + 2 < bytes.len() => {
                let hex = raw.get(i + 1..i + 3).unwrap_or("");
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    out.push(byte);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            Some(b) => {
                out.push(b);
                i += 1;
            }
            None => break,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_disasm_query(uri: &Uri) -> DisasmParams {
    let mut case = 0usize;
    let mut candidate = 1usize;
    let mut symbol = String::new();
    let mut base_symbol = None;
    for pair in uri.query().unwrap_or("").split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        let val = percent_decode(v);
        match k {
            "case" => {
                if let Ok(parsed) = val.parse::<usize>() {
                    case = parsed;
                }
            }
            "candidate" => {
                if let Ok(parsed) = val.parse::<usize>() {
                    candidate = parsed;
                }
            }
            "symbol" => symbol = val,
            "base_symbol" if !val.is_empty() => base_symbol = Some(val),
            _ => {}
        }
    }
    DisasmParams {
        case,
        candidate,
        symbol,
        base_symbol,
    }
}

#[derive(Debug, Serialize)]
struct DisasmInstructionJson {
    address: String,
    text: String,
    own: u64,
    total: u64,
    share_pct: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<u32>,
}

#[derive(Debug, Serialize)]
struct DisasmSideJson {
    module: String,
    weight: u64,
    instructions: Vec<DisasmInstructionJson>,
}

#[expect(clippy::cast_precision_loss, reason = "display percentage")]
fn serialize_disassembly(dis: &Disassembly) -> DisasmSideJson {
    let total_weight = dis.weight.max(1) as f64;
    let mut instructions = Vec::new();
    for block in &dis.blocks {
        for inst in &block.instructions {
            let loc = inst.lines.first();
            instructions.push(DisasmInstructionJson {
                address: format!("0x{:x}", inst.address),
                text: inst.text(),
                own: inst.own,
                total: inst.total,
                share_pct: inst.own as f64 * 100.0 / total_weight,
                file: loc.and_then(|l| l.file.clone()),
                line: loc.and_then(|l| (l.line > 0).then_some(l.line)),
            });
        }
    }
    DisasmSideJson {
        module: dis.module.clone(),
        weight: dis.weight,
        instructions,
    }
}

fn disassemble_side(path: &Path, symbol: &str) -> Result<DisasmSideJson, String> {
    let profile = Profile::read(path)
        .map_err(|err| format!("opening {}: {err}", path.display()))?
        .profile;
    let query = Query {
        source: Source::Samples,
        look: Look::Code,
        ..Query::default()
    };
    let dis = profile.disassemble(&query, symbol)?;
    Ok(serialize_disassembly(&dis))
}

async fn get_disassembly(State(app): State<Arc<App>>, headers: HeaderMap, uri: Uri) -> Response {
    if !app.can_read_dashboard(&Method::GET, &headers) {
        return plain(StatusCode::FORBIDDEN, "open the link Microscope printed");
    }
    let Some(report_path) = bench_report_path(&app).map(Path::to_path_buf) else {
        return plain(StatusCode::NOT_FOUND, "not serving a benchmark report");
    };
    let params = parse_disasm_query(&uri);
    if params.symbol.trim().is_empty() {
        return plain(
            StatusCode::BAD_REQUEST,
            "symbol query parameter is required",
        );
    }

    let res = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let artifact = load_artifact(&report_path)
            .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")))?;
        let Some(exp) = select_explanation(&artifact, params.case, params.candidate) else {
            return Err((
                StatusCode::NOT_FOUND,
                "no follow-up profiles available for disassembly".to_owned(),
            ));
        };
        let base_sym = params.base_symbol.as_deref().unwrap_or(&params.symbol);
        let (before, before_error) = exp.baseline_profile.as_deref().map_or_else(
            || (None, Some("baseline profile path not recorded".to_owned())),
            |p| match disassemble_side(Path::new(p), base_sym) {
                Ok(d) => (Some(d), None),
                Err(e) => (None, Some(e)),
            },
        );
        let (after, after_error) = exp.candidate_profile.as_deref().map_or_else(
            || (None, Some("candidate profile path not recorded".to_owned())),
            |p| match disassemble_side(Path::new(p), &params.symbol) {
                Ok(d) => (Some(d), None),
                Err(e) => (None, Some(e)),
            },
        );
        Ok(json!({
            "symbol": params.symbol,
            "base_symbol": base_sym,
            "before": before,
            "after": after,
            "before_error": before_error,
            "after_error": after_error,
        }))
    })
    .await;

    match res {
        Ok(Ok(val)) => json_response(StatusCode::OK, &val),
        Ok(Err((status, msg))) => plain(status, &msg),
        Err(err) => plain(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}
