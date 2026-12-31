//! `microscope/renderers`, `microscope/renderer`, and `microscope/draw`: the
//! requests a client that draws values sends, as `microscope web` does.
//!
//! A drawing's inputs are encoded directly as a `microscope_visual_v1` binary
//! [`HostValue::Record`] in the answer's `"data"` binary frame, accompanied by
//! lightweight JSON metadata (input names, program paths, and slice offsets).

pub use microscope_visual::{ArrayKind, HostValue, decode_value};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::protocol::{Binary, ErrorBody};
use super::session::{Answer, Session, error, parse};
use crate::present::value::draw::{PrepareDrawError, prepare_draw_inputs};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DrawArguments {
    frame_id: i64,
    expression: String,
    renderer: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RendererArguments {
    digest: String,
}

#[derive(Debug, Clone, Serialize)]
struct RendererInfo {
    name: String,
    origin: String,
    digest: String,
}

impl Session {
    pub(super) async fn renderers(&self) -> Result<Value, ErrorBody> {
        let handle = self.target_handle()?;
        let mut list = Vec::<RendererInfo>::new();
        for renderer in handle.renderers().await.map_err(error)?.iter() {
            if !list.iter().any(|seen| *seen.name == *renderer.name) {
                list.push(info(renderer));
            }
        }

        Ok(json!({"renderers": list}))
    }

    pub(super) async fn renderer(&self, arguments: Value) -> Result<Answer, ErrorBody> {
        let arguments = parse::<RendererArguments>(arguments, "microscope/renderer arguments")?;
        let handle = self.target_handle()?;
        let renderers = handle.renderers().await.map_err(error)?;
        let renderer = renderers
            .iter()
            .find(|renderer| *renderer.digest == *arguments.digest)
            .ok_or_else(|| {
                ErrorBody::new("no renderer has that digest any longer; the views were reloaded")
            })?;

        Ok(Answer {
            body: json!({"renderer": info(renderer)}),
            binary: Some(Binary {
                field: "wasm",
                bytes: renderer.wasm.to_vec(),
            }),
        })
    }

    pub(super) async fn draw(&self, arguments: Value) -> Result<Answer, ErrorBody> {
        let arguments = parse::<DrawArguments>(arguments, "microscope/draw arguments")?;
        let context = self.frame_context(arguments.frame_id)?;
        let handle = self.target_handle()?;

        let prepared = prepare_draw_inputs(
            &handle,
            context,
            &arguments.expression,
            Some(&arguments.renderer),
        )
        .await
        .map_err(map_prepare_error)?;

        let (meta, problem, bytes) = match prepared.inputs {
            Ok(inputs) => {
                let bytes = inputs.encode();
                (Some(inputs.meta), None, bytes)
            }
            Err(reason) => (None, Some(reason), Vec::new()),
        };

        Ok(Answer {
            body: json!({
                "renderer": info(&prepared.renderer),
                "offered": prepared.offered,
                "inputs": meta,
                "problem": problem,
            }),
            binary: Some(Binary {
                field: "data",
                bytes,
            }),
        })
    }
}

fn map_prepare_error(err: PrepareDrawError) -> ErrorBody {
    match err {
        PrepareDrawError::Expression(e) | PrepareDrawError::Engine(e) => error(e),
        other => ErrorBody::new(other.to_string()),
    }
}

fn info(renderer: &microscope_engine::Renderer) -> RendererInfo {
    RendererInfo {
        name: renderer.name.to_string(),
        origin: renderer.origin.to_string(),
        digest: renderer.digest.to_string(),
    }
}
