//! Diagnostic errors and Levenshtein "did you mean" helpers for Microscope SQL.

use std::fmt;

use crate::ast::Span;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlError {
    pub span: Option<Span>,
    pub message: String,
    pub hint: Option<String>,
}

impl SqlError {
    #[must_use]
    pub fn new(span: Option<Span>, message: impl Into<String>) -> Self {
        Self {
            span,
            message: message.into(),
            hint: None,
        }
    }

    #[must_use]
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

impl fmt::Display for SqlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(span) = self.span {
            write!(f, "error at {}:{}: {}", span.line, span.col, self.message)?;
        } else {
            write!(f, "error: {}", self.message)?;
        }
        if let Some(ref hint) = self.hint {
            write!(f, "\n  hint: {hint}")?;
        }
        Ok(())
    }
}

impl std::error::Error for SqlError {}

/// Standard Levenshtein edit distance (ASCII/Unicode char-level).
#[must_use]
pub fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0_usize; b.len() + 1];

    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

/// Finds the closest candidate to `needle` within edit distance `max_dist`.
#[must_use]
pub fn did_you_mean<'a>(needle: &str, candidates: &[&'a str]) -> Option<&'a str> {
    let lower = needle.to_ascii_lowercase();
    let max_dist = if lower.len() <= 3 { 1 } else { 3 };
    let mut best: Option<(&'a str, usize)> = None;
    for &cand in candidates {
        let dist = levenshtein(&lower, &cand.to_ascii_lowercase());
        if dist <= max_dist && best.is_none_or(|(_, d)| dist < d) {
            best = Some((cand, dist));
        }
    }
    best.map(|(c, _)| c)
}
