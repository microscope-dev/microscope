//! Projection enum, column-role fitting, and binding validation.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::tree::{LEVEL_HEIGHT, MAX_FRAMES, ProfileMark, ProfileTree};
use crate::{Error, HostValue};

pub const ROW_HEIGHT: f64 = 24.0;
pub const MAX_MARKS: usize = 32_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Projection {
    Table,
    Stat,
    Line,
    Bars,
    Latency,
    Ranked,
    Breakdown,
    Histogram,
    Heatmap,
    Logs,
    Traces,
    Timeline,
    Waterfall,
    Flame,
    Differential,
    Tree,
    Functions,
    Comparison,
}

impl Projection {
    pub const ALL: [Self; 18] = [
        Self::Table,
        Self::Stat,
        Self::Line,
        Self::Bars,
        Self::Latency,
        Self::Ranked,
        Self::Breakdown,
        Self::Histogram,
        Self::Heatmap,
        Self::Logs,
        Self::Traces,
        Self::Timeline,
        Self::Waterfall,
        Self::Flame,
        Self::Differential,
        Self::Tree,
        Self::Functions,
        Self::Comparison,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Table => "table",
            Self::Stat => "stat",
            Self::Line => "line",
            Self::Bars => "bars",
            Self::Latency => "latency",
            Self::Ranked => "ranked",
            Self::Breakdown => "breakdown",
            Self::Histogram => "histogram",
            Self::Heatmap => "heatmap",
            Self::Logs => "logs",
            Self::Traces => "traces",
            Self::Timeline => "timeline",
            Self::Waterfall => "waterfall",
            Self::Flame => "flame",
            Self::Differential => "differential",
            Self::Tree => "tree",
            Self::Functions => "functions",
            Self::Comparison => "comparison",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "table" => Some(Self::Table),
            "stat" => Some(Self::Stat),
            "line" => Some(Self::Line),
            "bars" => Some(Self::Bars),
            "latency" => Some(Self::Latency),
            "ranked" => Some(Self::Ranked),
            "breakdown" => Some(Self::Breakdown),
            "histogram" => Some(Self::Histogram),
            "heatmap" => Some(Self::Heatmap),
            "logs" => Some(Self::Logs),
            "traces" => Some(Self::Traces),
            "timeline" => Some(Self::Timeline),
            "waterfall" => Some(Self::Waterfall),
            "flame" => Some(Self::Flame),
            "differential" => Some(Self::Differential),
            "tree" => Some(Self::Tree),
            "functions" => Some(Self::Functions),
            "comparison" => Some(Self::Comparison),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_flame(self) -> bool {
        matches!(self, Self::Flame | Self::Differential)
    }

    #[must_use]
    pub const fn as_profile_mark(self) -> Option<ProfileMark> {
        match self {
            Self::Flame => Some(ProfileMark::Flame),
            Self::Differential => Some(ProfileMark::Differential),
            Self::Tree => Some(ProfileMark::Tree),
            Self::Functions => Some(ProfileMark::Functions),
            Self::Comparison => Some(ProfileMark::Comparison),
            _ => None,
        }
    }

    /// Role specifications for SQL-row projections, or `None` for profile-tree marks.
    #[must_use]
    pub const fn roles(self) -> Option<&'static [&'static str]> {
        match self {
            Self::Table => Some(&[]),
            Self::Stat => Some(&["value"]),
            Self::Line | Self::Bars | Self::Latency => Some(&["time", "value"]),
            Self::Ranked | Self::Breakdown => Some(&["label", "value"]),
            Self::Histogram => Some(&["bucket", "count"]),
            Self::Heatmap => Some(&["time", "bucket", "count"]),
            Self::Logs => Some(&["time", "severity", "message", "service?", "trace?"]),
            Self::Traces => Some(&["time", "trace", "duration", "service?", "label?"]),
            Self::Timeline => Some(&["time", "duration", "label", "service?", "status?"]),
            Self::Waterfall => Some(&[
                "time", "duration", "label", "span?", "parent?", "trace?", "service?", "status?",
            ]),
            Self::Flame | Self::Differential | Self::Tree | Self::Functions | Self::Comparison => {
                None
            }
        }
    }

    #[must_use]
    pub const fn scroll_step(self) -> f64 {
        if self.roles().is_none() {
            return LEVEL_HEIGHT;
        }
        match self {
            Self::Logs
            | Self::Table
            | Self::Traces
            | Self::Waterfall
            | Self::Timeline
            | Self::Ranked
            | Self::Breakdown => ROW_HEIGHT,
            _ => 0.0,
        }
    }

    #[must_use]
    pub fn scroll_block(self, width: f64, height: f64) -> f64 {
        let step = self.scroll_step();
        if step == 0.0 {
            return 0.0;
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "MAX_FRAMES is 48_000 and fits exactly in f64"
        )]
        let max_frames_f = MAX_FRAMES as f64;
        let rows = if self.is_flame() {
            48.0_f64.min((max_frames_f / (3.0 * width)).floor())
        } else {
            48.0
        };
        step * (height / step).ceil().max(rows)
    }

    /// Which built-in export inside `views/visualizers-wasm` renders this projection.
    #[must_use]
    pub const fn wasm_name(self) -> &'static str {
        match self {
            Self::Line | Self::Bars | Self::Histogram | Self::Heatmap => "series",
            Self::Latency => "latency-budget",
            Self::Logs | Self::Traces | Self::Timeline | Self::Waterfall => "events",
            Self::Flame | Self::Differential | Self::Tree | Self::Functions | Self::Comparison => {
                "profile"
            }
            Self::Stat | Self::Table | Self::Ranked | Self::Breakdown => "summary",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FitProblem {
    Missing,
    Ambiguous,
    Numeric,
    Timestamp,
    Ms,
}

impl FitProblem {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Ambiguous => "ambiguous",
            Self::Numeric => "numeric",
            Self::Timestamp => "timestamp",
            Self::Ms => "ms",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FitResult {
    pub role: String,
    pub optional: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<FitProblem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnSpec {
    pub name: String,
    #[serde(rename = "type")]
    pub col_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowsData {
    pub columns: Vec<ColumnSpec>,
    pub rows: Vec<Vec<serde_json::Value>>,
    #[serde(default, rename = "fromNs", skip_serializing_if = "Option::is_none")]
    pub from_ns: Option<String>,
    #[serde(default, rename = "toNs", skip_serializing_if = "Option::is_none")]
    pub to_ns: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum DataResult {
    Rows(RowsData),
    Tree(ProfileTree),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectedSlice {
    pub indices: Vec<usize>,
    pub input: HostValue,
    pub total_height: f64,
    pub row_count: usize,
    pub times_ns: Vec<i128>,
}

fn is_numeric_type(ty: &str) -> bool {
    matches!(
        ty,
        "int" | "float" | "number" | "duration" | "integer" | "double" | "u64" | "i64" | "f64"
    )
}

fn role_aliases(role: &str) -> &'static [&'static str] {
    match role {
        "time" => &["ts", "timestamp", "t", "ts_ns", "start_ns", "start"],
        "message" => &["body"],
        "label" => &["name", "thread", "function"],
        "duration" => &["duration_ns"],
        "span" => &["span_id"],
        "parent" => &["parent_id", "parent_span_id"],
        "trace" => &["trace_id"],
        "bucket" => &["upper", "bound", "le", "bucket_ms"],
        "count" => &["n"],
        _ => &[],
    }
}

fn unit_of(col: &ColumnSpec) -> String {
    if let Some(u) = &col.unit {
        return u.clone();
    }
    if col.col_type == "duration" || col.col_type == "timestamp" || col.name.ends_with("_ns") {
        return "ns".to_owned();
    }
    if col.name == "ms" || col.name.ends_with("_ms") {
        return "ms".to_owned();
    }
    String::new()
}

/// Matches each role of `mark` to one result column, reporting problems cleanly.
#[must_use]
pub fn fit(
    mark: Projection,
    fields: &BTreeMap<String, String>,
    columns: &[ColumnSpec],
) -> Vec<FitResult> {
    let Some(specs) = mark.roles() else {
        return Vec::new();
    };
    let mut bound: Vec<usize> = Vec::new();
    let mut out = Vec::with_capacity(specs.len());
    for &spec in specs {
        let (role, optional) = spec
            .strip_suffix('?')
            .map_or((spec, false), |stripped| (stripped, true));
        let mapped = fields.get(role).map(String::as_str);
        let mut candidates = Vec::new();
        for (i, col) in columns.iter().enumerate() {
            let matched = mapped.map_or_else(
                || {
                    if role == "value" {
                        is_numeric_type(&col.col_type) && !bound.contains(&i)
                    } else {
                        col.name == role
                            || role_aliases(role).contains(&col.name.as_str())
                            || (role == "time" && col.col_type == "timestamp")
                            || (role == "label"
                                && matches!(mark, Projection::Ranked | Projection::Breakdown)
                                && col.col_type == "string")
                    }
                },
                |target| col.name == target,
            );
            if matched {
                candidates.push(i);
            }
        }
        let Some(&i) = candidates.first() else {
            let problem = if optional && mapped.is_none() {
                None
            } else {
                Some(FitProblem::Missing)
            };
            out.push(FitResult {
                role: role.to_owned(),
                optional,
                column: None,
                problem,
            });
            continue;
        };
        if candidates.len() != 1 {
            out.push(FitResult {
                role: role.to_owned(),
                optional,
                column: None,
                problem: Some(FitProblem::Ambiguous),
            });
            continue;
        }
        let col = &columns[i];
        if matches!(role, "value" | "count" | "duration" | "bucket")
            && !is_numeric_type(&col.col_type)
        {
            out.push(FitResult {
                role: role.to_owned(),
                optional,
                column: Some(i),
                problem: Some(FitProblem::Numeric),
            });
            continue;
        }
        if role == "time" && col.col_type != "timestamp" && !is_numeric_type(&col.col_type) {
            out.push(FitResult {
                role: role.to_owned(),
                optional,
                column: Some(i),
                problem: Some(FitProblem::Timestamp),
            });
            continue;
        }
        if mark == Projection::Latency && role == "value" && unit_of(col) != "ms" {
            out.push(FitResult {
                role: role.to_owned(),
                optional,
                column: Some(i),
                problem: Some(FitProblem::Ms),
            });
            continue;
        }
        bound.push(i);
        out.push(FitResult {
            role: role.to_owned(),
            optional,
            column: Some(i),
            problem: None,
        });
    }
    out
}

pub(super) type RoleBindings = (BTreeMap<String, usize>, BTreeMap<String, String>);

pub(super) fn bind(
    mark: Projection,
    requested: &[&str],
    fields: &BTreeMap<String, String>,
    columns: &[ColumnSpec],
) -> Result<RoleBindings, Error> {
    for role in fields.keys() {
        let with_q = format!("{role}?");
        if role.ends_with('?')
            || (!requested.contains(&role.as_str()) && !requested.contains(&with_q.as_str()))
        {
            return Err(Error::Invalid(format!(
                "{}: unknown field {role}",
                mark.as_str()
            )));
        }
    }
    let mut bindings = BTreeMap::new();
    let mut units = BTreeMap::new();
    for item in fit(mark, fields, columns) {
        let col = item.column.and_then(|i| columns.get(i));
        if let Some(problem) = item.problem {
            let msg = match problem {
                FitProblem::Numeric => format!(
                    "{}: {} must be numeric for {}",
                    mark.as_str(),
                    col.map_or("", |c| c.name.as_str()),
                    item.role
                ),
                FitProblem::Timestamp => format!(
                    "{}: {} must be a timestamp",
                    mark.as_str(),
                    col.map_or("", |c| c.name.as_str())
                ),
                FitProblem::Ms => format!("{}: {} must be in ms", mark.as_str(), item.role),
                FitProblem::Missing | FitProblem::Ambiguous => {
                    let target = fields
                        .get(&item.role)
                        .map_or(item.role.as_str(), String::as_str);
                    format!(
                        "{}: {} {target}; map fields.{}",
                        mark.as_str(),
                        problem.as_str(),
                        item.role
                    )
                }
            };
            return Err(Error::Invalid(msg));
        }
        if let (Some(i), Some(col)) = (item.column, col) {
            units.insert(item.role.clone(), unit_of(col));
            bindings.insert(item.role, i);
        }
    }
    Ok((bindings, units))
}
