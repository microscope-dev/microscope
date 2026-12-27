use std::collections::BTreeSet;

use serde_json::Value;

/// Validate a portable dashboard without resolving plugins or running queries.
/// Errors start with the JSON pointer to the offending field.
pub fn validate_dashboard(file: &Value) -> Result<(), String> {
    check_keys(file, "", &["version", "title", "panels"])?;
    if !matches!(file["version"].as_f64(), Some(1.0)) {
        return Err("/version: expected dashboard version 1".into());
    }
    text(&file["title"], "/title")?;
    let panels = file["panels"]
        .as_array()
        .ok_or("/panels: expected an array")?;
    let mut ids = BTreeSet::new();
    for (index, panel) in panels.iter().enumerate() {
        let path = format!("/panels/{index}");
        check_keys(
            panel,
            &path,
            &["id", "title", "width", "sql", "profile", "view"],
        )?;
        let id = text(&panel["id"], &format!("{path}/id"))?;
        if !id.starts_with(|c: char| c.is_ascii_lowercase())
            || !id
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        {
            return Err(format!(
                "{path}/id: expected a slug matching [a-z][a-z0-9-]*"
            ));
        }
        if !ids.insert(id) {
            return Err(format!("{path}/id: duplicate panel ID"));
        }
        text(&panel["title"], &format!("{path}/title"))?;
        if !panel["width"]
            .as_f64()
            .is_some_and(|n| (1.0..=12.0).contains(&n) && n.fract() == 0.0)
        {
            return Err(format!("{path}/width: expected an integer from 1 to 12"));
        }
        match (panel.get("sql"), panel.get("profile")) {
            (Some(sql), None) => {
                text(sql, &format!("{path}/sql"))?;
            }
            (None, Some(profile)) => {
                if profile != "cpu" {
                    return Err(format!("{path}/profile: expected cpu"));
                }
            }
            _ => return Err(format!("{path}: expected exactly one of sql or profile")),
        }
        validate_view(&panel["view"], &format!("{path}/view"))?;
    }
    Ok(())
}

fn check_keys(value: &Value, path: &str, allowed: &[&str]) -> Result<(), String> {
    let object = value
        .as_object()
        .ok_or_else(|| format!("{path}: expected an object"))?;
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("{path}/{}: unknown field", escape(key)));
        }
    }
    Ok(())
}

fn escape(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

fn text<'a>(value: &'a Value, path: &str) -> Result<&'a str, String> {
    value
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("{path}: expected a nonblank string"))
}

fn is_visualizer_part(part: &str) -> bool {
    !part.is_empty()
        && part.len() <= 64
        && part
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && part
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

fn is_visualizer_mark(mark: &str) -> bool {
    if mark.is_empty() || mark.len() > 128 {
        return false;
    }
    match mark.split_once('/') {
        Some((ns, name)) => {
            !name.contains('/') && is_visualizer_part(ns) && is_visualizer_part(name)
        }
        None => is_visualizer_part(mark),
    }
}

fn validate_view(view: &Value, path: &str) -> Result<(), String> {
    if !view.is_object() {
        let mark = text(view, path)?;
        if !is_visualizer_mark(mark) {
            return Err(format!("{path}: invalid visualizer name"));
        }
        return Ok(());
    }

    let mark = text(&view["mark"], &format!("{path}/mark"))?;
    if !is_visualizer_mark(mark) {
        return Err(format!(
            "{path}/mark: expected a visualizer name like line or team/chart"
        ));
    }
    if let Some(digest) = view.get("digest") {
        let hash = digest.as_str().and_then(|s| s.strip_prefix("sha256:"));
        if !hash.is_some_and(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit())) {
            return Err(format!("{path}/digest: expected a SHA-256 digest"));
        }
    }
    if let Some(fields) = view.get("fields") {
        let roles = fields
            .as_object()
            .ok_or_else(|| format!("{path}/fields: expected an object"))?;
        for (role, alias) in roles {
            if role.trim().is_empty() {
                return Err(format!("{path}/fields: expected a nonblank role"));
            }
            text(alias, &format!("{path}/fields/{}", escape(role)))?;
        }
    }
    Ok(())
}

#[test]
fn dashboard_corpus() {
    let cases: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../web/src/dashboards/validation.json"
    ))
    .unwrap();
    for case in cases {
        let result = validate_dashboard(&case["file"]);
        match &case["error"] {
            Value::Null => assert_eq!(result, Ok(()), "{case}"),
            path => assert!(
                result
                    .unwrap_err()
                    .starts_with(&format!("{}: ", path.as_str().unwrap())),
                "{case}"
            ),
        }
    }
}
