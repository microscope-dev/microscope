//! Keep source metadata on a shared page within the same boundary as file reads.
use serde_json::Value;
use std::path::Path;

pub(super) fn in_scope(source: &Value, root: &Path) -> bool {
    source
        .get("path")
        .and_then(Value::as_str)
        .is_some_and(|path| {
            Path::new(path).is_absolute()
                && std::fs::canonicalize(path).is_ok_and(|real| real.starts_with(root))
        })
}

pub(super) fn viewer_frame(text: String, root: &Path) -> Option<String> {
    if !text.contains("\"source\"") && !text.contains("\"sources\"") {
        return Some(text);
    }
    let mut frame: Value = serde_json::from_str(&text).ok()?;
    let allowed = |source: &Value| in_scope(source, root);
    if frame.get("event").and_then(Value::as_str) == Some("loadedSource")
        && !frame.pointer("/body/source").is_some_and(allowed)
    {
        return None;
    }
    filter(&mut frame, &allowed);
    Some(frame.to_string())
}

fn filter(value: &mut Value, allowed: &impl Fn(&Value) -> bool) {
    match value {
        Value::Array(values) => {
            for v in values {
                filter(v, allowed);
            }
        }
        Value::Object(fields) => {
            if let Some(Value::Array(list)) = fields.get_mut("sources") {
                list.retain(allowed);
            }
            if let Some(Value::Array(lines)) = fields.get_mut("lines") {
                lines.retain(|line| line.get("source").is_none_or(allowed));
            }
            if fields.get("source").is_some_and(|s| !allowed(s)) {
                fields.remove("source");
            }
            for v in fields.values_mut() {
                filter(v, allowed);
            }
        }
        _ => {}
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn viewer_filters_lists_events_frames_and_shared_breakpoints() {
        let here = std::env::current_dir()
            .expect("cwd")
            .canonicalize()
            .expect("real");
        let source = json!({"path":here.join("Cargo.toml")});
        let outside = json!({"name":"secret","path":here.join("../Cargo.toml")});
        assert!(in_scope(&source, &here));
        assert!(!in_scope(&outside, &here));
        assert!(!in_scope(&json!({"path":"Cargo.toml"}), &here));
        let frame=json!({"body":{"sources":[source,outside],"stackFrames":[{"source":outside}],"lines":[{"source":outside}]}}).to_string();
        let result = viewer_frame(frame, &here).expect("frame");
        assert!(!result.contains("secret"));
        assert!(result.contains("Cargo.toml"));
        assert_eq!(
            viewer_frame(
                json!({"event":"loadedSource","body":{"source":outside}}).to_string(),
                &here
            ),
            None
        );
    }
}
