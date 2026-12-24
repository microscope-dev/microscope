//! What a breakpoint that waits for its code costs a Node program that loads many files.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

const NODES: [&str; 3] = ["22", "24", "26"];

const KINDS: [&str; 4] = ["plain", "mapped", "functions", "modules"];

#[derive(Debug, Clone)]
pub struct Options {
    pub microscope: PathBuf,

    pub files: usize,

    pub runs: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub node: String,
    pub kind: String,
    pub alone_ms: Vec<f64>,

    /// With a breakpoint on a line, and with one in a function.
    pub line_ms: Vec<f64>,
    pub function_ms: Vec<f64>,
}

/// How many times longer than alone a load may take with a breakpoint. A slow computer slows both
/// down. A load takes up to 5 times longer, even on one busy CPU, and 60 to 100 times longer if V8
/// pauses for each file.
const LIMIT: f64 = 20.0;

impl Run {
    /// The breakpoints that make the load take much longer than it should.
    #[must_use]
    pub fn too_slow(&self) -> Vec<String> {
        let alone = fastest(&self.alone_ms);
        // V8 has to pause for microscope to read each source map, so that load has no limit.
        let line = (self.kind != "mapped").then_some(("line", &self.line_ms));
        (line.into_iter().chain([("function", &self.function_ms)]))
            .map(|(breakpoint, times)| (breakpoint, fastest(times) / alone))
            .filter(|&(_, slower)| slower > LIMIT)
            .map(|(breakpoint, slower)| {
                format!(
                    "node {}, {} files, {breakpoint} breakpoint: {slower:.0} times longer than alone, over {LIMIT}",
                    self.node, self.kind
                )
            })
            .collect()
    }
}

pub fn measure(options: &Options, each: impl FnMut(&Run)) -> Result<Vec<Run>> {
    let root = std::env::var_os("MICROSCOPE_NODE")
        .map(PathBuf::from)
        .context("MICROSCOPE_NODE names the Node builds; run in the dev shell")?;
    let scratch = std::env::temp_dir().join(format!("microscope-node-load-{}", std::process::id()));
    std::fs::create_dir_all(&scratch)?;

    let runs = measure_in(&scratch, &root, options, each);
    std::fs::remove_dir_all(&scratch)?;
    runs
}

fn measure_in(
    scratch: &Path,
    root: &Path,
    options: &Options,
    mut each: impl FnMut(&Run),
) -> Result<Vec<Run>> {
    let mut runs = Vec::new();
    for node in NODES {
        for kind in KINDS {
            let program = root.join(node).join("node");
            let mut run = Run {
                node: node.to_owned(),
                kind: kind.to_owned(),
                alone_ms: Vec::new(),
                line_ms: Vec::new(),
                function_ms: Vec::new(),
            };
            for _ in 0..options.runs.max(1) {
                let alone = Command::new(&program);
                run.alone_ms
                    .push(load(alone, scratch, options.files, kind)?);

                for (breakpoint, times) in [
                    ("break never-loaded.ts:1", &mut run.line_ms),
                    ("break js:neverLoaded", &mut run.function_ms),
                ] {
                    let mut debugged = Command::new(&options.microscope);
                    debugged
                        .args(["debug", "--no-config", "--batch"])
                        .args(["-e", breakpoint, "-e", "run"])
                        .arg(&program)
                        .arg("--");
                    times.push(load(debugged, scratch, options.files, kind)?);
                }
            }
            each(&run);
            runs.push(run);
        }
    }
    Ok(runs)
}

fn load(mut command: Command, scratch: &Path, files: usize, kind: &str) -> Result<f64> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/node/many.cjs");
    let output = command
        .arg(fixture)
        .arg(scratch)
        .args([&files.to_string(), kind])
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("starting {command:?}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("loaded in ")?.strip_suffix(" ms"))
        .and_then(|time| time.parse().ok())
        .with_context(|| format!("{command:?} printed no time: {output:?}"))
}

/// The fastest, which a busy computer slows down least.
fn fastest(times: &[f64]) -> f64 {
    times.iter().copied().fold(f64::INFINITY, f64::min)
}

/// The median, which one slow run does not move.
#[must_use]
pub fn median(times: &[f64]) -> f64 {
    let mut times = times.to_vec();
    times.sort_by(f64::total_cmp);
    times.get(times.len() / 2).copied().unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_load_is_too_slow_only_when_its_fastest_run_is() {
        let run = |kind: &str, line: &[f64], function: &[f64]| Run {
            node: "26".to_owned(),
            kind: kind.to_owned(),
            alone_ms: vec![90.0, 10.0],
            line_ms: line.to_vec(),
            function_ms: function.to_vec(),
        };
        let slow = [201.0, 5000.0];
        let busy = [5000.0, 199.0];

        assert_eq!(run("plain", &busy, &busy).too_slow(), [""; 0]);
        assert_eq!(run("mapped", &slow, &busy).too_slow(), [""; 0]);
        assert_eq!(run("mapped", &slow, &slow).too_slow().len(), 1);
        assert_eq!(run("plain", &slow, &slow).too_slow().len(), 2);
    }
}
