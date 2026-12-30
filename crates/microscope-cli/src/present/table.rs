//! Shared ASCII column-aligned table renderer for CLI, profile, and telemetry output.

use super::terminal::plain;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
}

#[derive(Debug, Clone)]
pub struct Column {
    pub heading: String,
    pub align: Align,
    pub min_width: usize,
    pub max_width: Option<usize>,
}

impl Column {
    #[must_use]
    pub fn left(heading: impl Into<String>) -> Self {
        Self {
            heading: heading.into(),
            align: Align::Left,
            min_width: 0,
            max_width: None,
        }
    }

    #[must_use]
    pub fn right(heading: impl Into<String>) -> Self {
        Self {
            heading: heading.into(),
            align: Align::Right,
            min_width: 0,
            max_width: None,
        }
    }

    #[must_use]
    pub const fn min_width(mut self, width: usize) -> Self {
        self.min_width = width;
        self
    }

    #[must_use]
    pub const fn max_width(mut self, width: usize) -> Self {
        self.max_width = Some(width);
        self
    }
}

#[derive(Debug, Default)]
pub struct Table {
    columns: Vec<Column>,
    rows: Vec<(Vec<String>, Vec<String>)>,
    drop_empty_last: bool,
    beneath_column: usize,
}

impl Table {
    #[must_use]
    pub const fn new(columns: Vec<Column>) -> Self {
        Self {
            columns,
            rows: Vec::new(),
            drop_empty_last: false,
            beneath_column: 0,
        }
    }

    #[must_use]
    pub const fn drop_empty_last(mut self, drop: bool) -> Self {
        self.drop_empty_last = drop;
        self
    }

    #[must_use]
    pub const fn beneath_column(mut self, column: usize) -> Self {
        self.beneath_column = column;
        self
    }

    pub fn row(&mut self, cells: Vec<String>) {
        self.rows.push((cells, Vec::new()));
    }

    pub fn row_with_beneath(&mut self, cells: Vec<String>, beneath: Vec<String>) {
        self.rows.push((cells, beneath));
    }

    #[must_use]
    pub fn render(&self) -> String {
        let total = self.columns.len();
        let shown = if self.drop_empty_last
            && total > 0
            && self
                .rows
                .iter()
                .all(|(cells, _)| cells.get(total - 1).is_none_or(|c| plain(c).is_empty()))
        {
            total - 1
        } else {
            total
        };
        let widths: Vec<usize> = self
            .columns
            .iter()
            .take(shown)
            .enumerate()
            .map(|(col, spec)| {
                self.rows
                    .iter()
                    .filter_map(|(cells, _)| cells.get(col))
                    .map(|c| {
                        let w = plain(c).chars().count();
                        spec.max_width.map_or(w, |cap| w.min(cap))
                    })
                    .fold(
                        spec.min_width.max(plain(&spec.heading).chars().count()),
                        usize::max,
                    )
            })
            .collect();
        let indent: usize = widths.iter().take(self.beneath_column).map(|w| w + 2).sum();
        let format_line = |cells: &[String]| {
            let mut line = String::new();
            for (col, ((cell, &width), spec)) in
                cells.iter().zip(&widths).zip(&self.columns).enumerate()
            {
                if col > 0 {
                    line.push_str("  ");
                }
                let pad = " ".repeat(width.saturating_sub(plain(cell).chars().count()));
                if spec.align == Align::Right {
                    line.push_str(&pad);
                    line.push_str(cell);
                } else {
                    line.push_str(cell);
                    if col + 1 < shown {
                        line.push_str(&pad);
                    }
                }
            }
            line.trim_end().to_owned()
        };
        let headings: Vec<String> = self
            .columns
            .iter()
            .take(shown)
            .map(|c| c.heading.clone())
            .collect();
        let mut lines = Vec::with_capacity(self.rows.len() + 1);
        lines.push(format_line(&headings));
        for (cells, under) in &self.rows {
            lines.push(format_line(cells));
            lines.extend(under.iter().map(|t| format!("{}{t}", " ".repeat(indent))));
        }
        lines.join("\n")
    }
}
