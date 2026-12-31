//! `microscope/renderers`, `microscope/renderer`, and `microscope/draw`: the
//! requests a client that draws values sends, as `microscope web` does.
//!
//! A drawing's inputs are encoded directly as a `microscope_visual_v1` binary
//! [`HostValue::Record`] in the answer's `"data"` binary frame, accompanied by
//! lightweight JSON metadata (input names, program paths, and slice offsets).

use std::sync::Arc;

use microscope_engine::{Evaluation, EvaluationMode, Expression, VariableState};
pub use microscope_visual::{ArrayKind, HostValue, decode_value};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::protocol::{Binary, ErrorBody};
use super::session::{Answer, Session, error, parse};
use crate::present::value::host_value::{Walk, WalkedInput, input_limits, pointee_with_drawings};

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

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DrawInput {
    name: String,
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path_offset: Option<u64>,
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
        let expression = Expression::parse(&arguments.expression)
            .map_err(|failure| error(microscope_engine::Error::Expression(failure)))?;
        let evaluation = handle
            .at(context)
            .evaluate_with(&expression, EvaluationMode::Read, input_limits())
            .await
            .map_err(error)?;
        let Evaluation::Value { value, .. } = evaluation else {
            return Err(ErrorBody::new(
                "a range of elements is drawn one element at a time",
            ));
        };

        let value = pointee_with_drawings(&handle, context, &arguments.expression, value).await;
        let offered = match &value.state {
            VariableState::Available {
                presentation: Some(presentation),
                ..
            } => presentation
                .visualizers
                .iter()
                .find(|visualizer| *visualizer.renderer.name == *arguments.renderer)
                .cloned(),
            _ => None,
        };

        let is_offered = offered.is_some();
        let mut walk = Walk::new(&handle);

        let (renderer, inputs) = if let Some(visualizer) = offered {
            let inputs = handle
                .visualizer_inputs(Arc::clone(&visualizer.inputs), input_limits())
                .await
                .map_err(error)?;
            (Arc::clone(&visualizer.renderer), walk.inputs(&inputs).await)
        } else {
            let renderer = handle
                .renderers()
                .await
                .map_err(error)?
                .iter()
                .find(|renderer| *renderer.name == *arguments.renderer)
                .cloned()
                .ok_or_else(|| {
                    ErrorBody::new(format!("no renderer is named `{}`", arguments.renderer))
                })?;
            let walked = walk
                .value(value.type_info.as_ref(), &value.state, "values", 0)
                .await;

            (
                renderer,
                vec![WalkedInput {
                    name: "values".to_owned(),
                    value: walked,
                    path: Some(String::new()),
                    path_offset: None,
                }],
            )
        };

        let mut problem = None;
        let mut meta = Vec::new();
        let mut record = Vec::new();
        for input in inputs {
            match input.value {
                Ok(value) => {
                    meta.push(DrawInput {
                        name: input.name.clone(),
                        path: input.path,
                        path_offset: input.path_offset,
                    });
                    record.push((input.name, value));
                }
                Err(reason) => {
                    problem = Some(reason);
                    break;
                }
            }
        }

        let bytes = if problem.is_some() {
            Vec::new()
        } else {
            microscope_visual::encode_value(&HostValue::Record(record))
        };

        Ok(Answer {
            body: json!({
                "renderer": info(&renderer),
                "offered": is_offered,
                "inputs": problem.is_none().then_some(meta),
                "problem": problem,
            }),
            binary: Some(Binary {
                field: "data",
                bytes,
            }),
        })
    }
}

fn info(renderer: &microscope_engine::Renderer) -> RendererInfo {
    RendererInfo {
        name: renderer.name.to_string(),
        origin: renderer.origin.to_string(),
        digest: renderer.digest.to_string(),
    }
}
