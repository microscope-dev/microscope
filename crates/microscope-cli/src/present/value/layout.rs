//! Layout options and pretty/compact document rendering for expanded values.

use super::{BoundedOutput, OUTPUT_LIMIT};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub lines: Lines,

    pub width: usize,

    pub indent: usize,

    pub hexadecimal: bool,

    pub raw: bool,

    pub max_depth: u64,

    pub max_elements: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lines {
    One,
    Runtime,
    Pretty,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Doc {
    Text(String),
    Group {
        open: String,
        items: Vec<Vec<Self>>,
        close: String,
    },
}

#[derive(Default)]
pub(super) struct Builder {
    root: Vec<Doc>,
    frames: Vec<(String, Vec<Vec<Doc>>, Vec<Doc>)>,
    bytes: usize,
}

impl Builder {
    fn current(&mut self) -> &mut Vec<Doc> {
        match self.frames.last_mut() {
            Some((_, _, item)) => item,
            None => &mut self.root,
        }
    }

    pub(super) fn text(&mut self, text: String) {
        self.bytes += text.len();
        self.current().push(Doc::Text(text));
    }

    pub(super) fn open(&mut self, open: String) {
        self.bytes += open.len();
        self.frames.push((open, Vec::new(), Vec::new()));
    }

    pub(super) fn separate(&mut self) {
        self.bytes += 2;
        if let Some((_, items, item)) = self.frames.last_mut() {
            items.push(std::mem::take(item));
        }
    }

    pub(super) fn close(&mut self, close: String) {
        self.bytes += close.len();
        let Some((open, mut items, item)) = self.frames.pop() else {
            return;
        };

        if !item.is_empty() {
            items.push(item);
        }

        self.current().push(Doc::Group { open, items, close });
    }

    pub(super) const fn full(&self) -> bool {
        self.bytes > OUTPUT_LIMIT
    }

    pub(super) fn finish(mut self) -> Vec<Doc> {
        while !self.frames.is_empty() {
            self.close(String::new());
        }

        self.root
    }
}

fn flat_width(docs: &[Doc]) -> usize {
    docs.iter()
        .map(|doc| match doc {
            Doc::Text(text) => text.chars().count(),
            Doc::Group { open, items, close } => {
                open.chars().count()
                    + items.iter().map(|item| flat_width(item)).sum::<usize>()
                    + 2 * items.len().saturating_sub(1)
                    + close.chars().count()
            }
        })
        .sum()
}

pub(super) fn compact(docs: &[Doc], output: &mut BoundedOutput) {
    for doc in docs {
        if output.is_truncated() {
            return;
        }

        match doc {
            Doc::Text(text) => output.push_str(text),
            Doc::Group { open, items, close } => {
                output.push_str(open);
                for (index, item) in items.iter().enumerate() {
                    if index != 0 {
                        output.push_str(", ");
                    }

                    compact(item, output);
                }

                output.push_str(close);
            }
        }
    }
}

pub(super) fn pretty(
    docs: &[Doc],
    layout: Layout,
    indent: usize,
    trailing: usize,
    column: &mut usize,
    output: &mut BoundedOutput,
) {
    for (index, doc) in docs.iter().enumerate() {
        if output.is_truncated() {
            return;
        }

        let after = flat_width(docs.get(index + 1..).unwrap_or_default()) + trailing;

        match doc {
            Doc::Text(text) => {
                output.push_str(text);
                *column += text.chars().count();
            }

            Doc::Group { items, .. }
                if items.is_empty()
                    || *column + flat_width(std::slice::from_ref(doc)) + after <= layout.width =>
            {
                compact(std::slice::from_ref(doc), output);
                *column += flat_width(std::slice::from_ref(doc));
            }
            Doc::Group { open, items, close } => {
                output.push_str(open);
                let inner = indent + layout.indent;

                let fill = open.ends_with('[')
                    && items
                        .iter()
                        .all(|item| item.iter().all(|doc| matches!(doc, Doc::Text(_))));

                for (index, item) in items.iter().enumerate() {
                    let item_width = flat_width(item) + 1;
                    if !fill || index == 0 || *column + 1 + item_width > layout.width {
                        output.push_str("\n");
                        output.push_str(&" ".repeat(inner));
                        *column = inner;
                    } else {
                        output.push_str(" ");
                        *column += 1;
                    }

                    pretty(item, layout, inner, 1, column, output);
                    output.push_str(",");
                    *column += 1;
                }

                output.push_str("\n");
                output.push_str(&" ".repeat(indent));
                output.push_str(close);
                *column = indent + close.chars().count();
            }
        }
    }
}
