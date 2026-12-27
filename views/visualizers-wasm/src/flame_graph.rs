use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;

use microscope_visualizer::{
    Anchor, Color, Context, Drawing, Input, Marks, Rect, Result, Stroke, Text, Theme, scale,
    text::{clip, len, num, precise},
    value::Value,
};

const ROW: f64 = 18.0;
const MOST_DEPTH: u32 = 48;

pub fn draw(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let raw = input.raw();
    let tree = Tree::of(&raw, ctx)?;
    let before = ctx
        .previous
        .as_ref()
        .and_then(|old| Tree::of(&old.raw(), ctx).ok())
        .map(|old| old.totals())
        .unwrap_or_default();
    let width = f64::from(ctx.width.clamp(320, 1600));
    let (left, right) = (4.0, width - 4.0);

    let mut flame = Flame {
        tree: &tree,
        before: &before,
        theme: &ctx.theme,
        room: right - left,
        whole: tree.total[tree.root].number(),
        marks: Marks::new(),
        hidden: 0,
        cut: 0,
        deepest: 0,
        changed: 0,
    };
    flame.frame(tree.root, left, 0, &tree.names[tree.root]);
    let Flame {
        marks,
        hidden,
        cut,
        deepest,
        changed,
        ..
    } = flame;

    let mut caption = vec![
        format!("{} frames", tree.names.len() - usize::from(tree.synthetic)),
        format!("{} in all", tree.total[tree.root]),
        "width = total".to_owned(),
    ];
    if hidden > 0 {
        caption.push(format!("{hidden} frames under 1 px (counted, not drawn)"));
    }
    if cut > 0 {
        caption.push(format!("{cut} frames deeper than {MOST_DEPTH} (not drawn)"));
    }
    if !before.is_empty() {
        caption.push(format!(
            "{changed} outlined: total changed since the stop before"
        ));
    }
    let height = (8.0 + f64::from(deepest + 1) * ROW).ceil().max(1.0) as u32;
    Ok(Drawing {
        width: width as u32,
        height,
        caption: Some(caption.join(", ")),
        marks,
    })
}

struct Flame<'t> {
    tree: &'t Tree,
    before: &'t HashMap<String, Count>,
    theme: &'t Theme,
    room: f64,
    whole: f64,
    marks: Marks,
    hidden: u32,
    cut: u32,
    deepest: u32,
    changed: u32,
}

impl Flame<'_> {
    fn frame(&mut self, node: usize, x: f64, depth: u32, key: &str) {
        let Self {
            tree,
            theme,
            room,
            whole,
            ..
        } = *self;
        let part = |node: usize| {
            if whole > 0.0 {
                tree.total[node].number() / whole
            } else {
                1.0
            }
        };
        let span = part(node) * room;
        if span < 1.0 {
            self.hidden += tree.frames[node];
            return;
        }
        if depth >= MOST_DEPTH {
            self.cut += tree.frames[node];
            return;
        }
        self.deepest = self.deepest.max(depth);

        let y = 4.0 + f64::from(depth) * ROW;
        let (name, total) = (&tree.names[node], tree.total[node]);
        let share = if whole > 0.0 {
            100.0 * total.number() / whole
        } else {
            100.0
        };
        let was = self.before.get(key).filter(|was| **was != total);
        let mut title = format!(
            "{name}\nself {}, total {total}, {}% of all",
            tree.own[node],
            num(precise(share, 3))
        );
        if let Some(was) = was {
            title += &format!("\nwas {was} at the stop before");
            self.changed += 1;
        }
        let x0 = x + 0.5;
        let w = (span - 1.0).max(0.5);
        let mut bar = Rect::new(x0..x0 + w, y..y + (ROW - 2.0))
            .rounded(2.0)
            .fill(tint(name, theme))
            .tooltip(title)
            .shows_path(tree.select(node));
        if was.is_some() {
            bar = bar.stroke(Stroke::new(theme.ink).width(1.5));
        }
        self.marks.add(bar);

        let fits = ((span - 8.0) / 6.2).floor();
        if fits >= 3.0 {
            let fits = fits as usize;
            let text = if len(name) > fits {
                format!("{}…", clip(name, fits - 1))
            } else {
                name.clone()
            };
            self.marks.add(
                Text::new([x + 4.0, y + ROW / 2.0 - 1.0], text)
                    .anchor(Anchor::Left)
                    .size(11.0)
                    .fill(theme.ink),
            );
        }

        let mut at = x;
        for &child in &tree.children[node] {
            self.frame(
                child,
                at,
                depth + 1,
                &format!("{key};{}", tree.names[child]),
            );
            at += if whole > 0.0 { part(child) * room } else { 0.0 };
        }
    }
}

struct Tree {
    names: Vec<String>,
    own: Vec<Count>,
    total: Vec<Count>,
    frames: Vec<u32>,
    children: Vec<Vec<usize>>,
    root: usize,
    synthetic: bool,
    path: Option<String>,
    given: usize,
}

impl Tree {
    fn of(input: &Value<'_>, ctx: &Context<'_>) -> Result<Self> {
        let (mut names, mut own, mut parents, mut path) =
            (Vec::new(), Vec::new(), Vec::new(), None);
        // `values` stands for either form.
        let records = input
            .list("values")
            .iter()
            .all(|v| matches!(v, Value::Record(_)))
            && matches!(input.get("values"), Some(Value::List(_)));
        let nodes = input.get("nodes").or_else(|| {
            input
                .get("values")
                .filter(|_| records && input.get("stacks").is_none())
        });

        if let Some(nodes) = nodes {
            path = ctx
                .host()
                .path(if input.get("nodes").is_some() {
                    "nodes"
                } else {
                    "values"
                })
                .map(str::to_owned);
            for (i, node) in nodes
                .items()
                .ok_or("`nodes` must be an array of records of name, value, and parent")?
                .iter()
                .enumerate()
            {
                let (Some(name), Some(value), Some(parent)) = (
                    node.member("name"),
                    node.member("value"),
                    node.member("parent"),
                ) else {
                    return Err(format!(
                        "`nodes[{i}]` must be a record of name, value, and parent"
                    ));
                };
                names.push(name.get("name").unwrap_or(name).text());
                own.push(Count::of(value, || format!("nodes[{i}].value"))?);
                // A null parent is node 0, as it is in JavaScript.
                parents.push(if matches!(parent, Value::Null) {
                    Some(0)
                } else {
                    parent
                        .number()
                        .filter(|p| p.fract() == 0.0 && *p >= 0.0)
                        .map(|p| p as usize)
                });
            }
        } else if let Some(stacks) = input.get("stacks").or_else(|| input.get("values")) {
            let pairs: Vec<(Value<'_>, Value<'_>)> = match stacks {
                Value::Map(entries) => entries.clone(),
                Value::Record(members) => members
                    .iter()
                    .map(|(k, v)| (Value::Str(k), v.clone()))
                    .collect(),
                _ => stacks
                    .items()
                    .ok_or("`stacks` must be a map or an array of folded text and counts")?
                    .iter()
                    .map(|pair| {
                        let part = |i: usize, name: &str| {
                            pair.item(i)
                                .or_else(|| pair.get(name).cloned())
                                .unwrap_or(Value::Null)
                        };
                        (part(0, "stack"), part(1, "count"))
                    })
                    .collect(),
            };
            let mut index: HashMap<String, usize> = HashMap::new();
            for (k, (stack, value)) in pairs.iter().enumerate() {
                let stack = stack.as_str().ok_or_else(|| {
                    format!("`stacks[{k}]` must pair \"a;b;c\" text with a count")
                })?;
                let (mut parent, mut key) = (None, String::new());
                for frame in stack.split(';') {
                    key = if key.is_empty() {
                        frame.to_owned()
                    } else {
                        format!("{key};{frame}")
                    };
                    parent = Some(*index.entry(key.clone()).or_insert_with(|| {
                        names.push(frame.to_owned());
                        own.push(Count::Float(0.0));
                        parents.push(parent);
                        names.len() - 1
                    }));
                }
                if let Some(leaf) = parent {
                    own[leaf] = own[leaf] + Count::of(value, || format!("stacks[{k}]"))?;
                }
            }
        } else {
            return Err("flame-graph takes `nodes`, records of name, value, and parent, or `stacks`, folded text with counts".to_owned());
        }

        let given = names.len();
        let mut children = vec![Vec::new(); given];
        let mut roots = Vec::new();
        for (i, parent) in parents.iter().enumerate() {
            match parent {
                Some(p) if *p < given && *p != i => children[*p].push(i),
                _ => roots.push(i),
            }
        }
        let synthetic = roots.len() != 1;
        let root = if synthetic {
            names.push("all".to_owned());
            own.push(Count::Float(0.0));
            children.push(roots);
            given
        } else {
            roots[0]
        };

        let (mut order, mut stack) = (Vec::new(), vec![root]);
        while let Some(node) = stack.pop() {
            order.push(node);
            stack.extend(&children[node]);
        }
        if order.len() < names.len() {
            return Err("some nodes' parents form a cycle, which no root reaches".to_owned());
        }
        let (mut total, mut frames) = (own.clone(), vec![1; names.len()]);
        for &node in order.iter().rev() {
            for &child in &children[node] {
                total[node] = total[node] + total[child];
                frames[node] += frames[child];
            }
        }
        for list in &mut children {
            list.sort_by(|&a, &b| {
                total[b]
                    .number()
                    .partial_cmp(&total[a].number())
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| names[a].cmp(&names[b]))
            });
        }
        Ok(Self {
            names,
            own,
            total,
            frames,
            children,
            root,
            synthetic,
            path,
            given,
        })
    }

    fn select(&self, node: usize) -> Option<String> {
        self.path
            .as_ref()
            .filter(|_| node < self.given)
            .map(|path| format!("{path}[{node}]"))
    }

    /// Each stack's total, by its frames' names.
    fn totals(&self) -> HashMap<String, Count> {
        let (mut found, mut pending) = (
            HashMap::new(),
            vec![(self.root, self.names[self.root].clone())],
        );
        while let Some((node, key)) = pending.pop() {
            pending.extend(
                self.children[node]
                    .iter()
                    .map(|&child| (child, format!("{key};{}", self.names[child]))),
            );
            found.insert(key, self.total[node]);
        }
        found
    }
}

/// A count as the program holds it. Integers stay exact.
#[derive(Clone, Copy, PartialEq)]
enum Count {
    Float(f64),
    Whole(i128),
}

impl Count {
    fn of(value: &Value<'_>, what: impl Fn() -> String) -> Result<Self> {
        match value {
            Value::Int(v) => Ok(Self::Whole(*v)),
            Value::Num(v) if v.is_finite() && *v >= 0.0 => Ok(Self::Float(*v)),
            _ => Err(format!(
                "`{}` must be a count, not {}",
                what(),
                value.text()
            )),
        }
    }
    fn number(self) -> f64 {
        match self {
            Self::Float(v) => v,
            Self::Whole(v) => v as f64,
        }
    }
}

impl std::ops::Add for Count {
    type Output = Self;
    fn add(self, other: Self) -> Self {
        let whole = |c: Self| match c {
            Self::Whole(v) => Some(v),
            Self::Float(v) => (v.fract() == 0.0).then_some(v as i128),
        };
        match (self, other) {
            (Self::Float(a), Self::Float(b)) => Self::Float(a + b),
            _ => whole(self)
                .zip(whole(other))
                .map_or(Self::Float(self.number() + other.number()), |(a, b)| {
                    Self::Whole(a.saturating_add(b))
                }),
        }
    }
}

impl fmt::Display for Count {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Float(v) => f.write_str(&num(*v)),
            Self::Whole(v) => write!(f, "{v}"),
        }
    }
}

/// One hue per crate, package or directory.
fn tint(name: &str, theme: &Theme) -> Color {
    let name = name.trim_start_matches(['(', '*', '&']);
    let b = name.as_bytes();
    let end = (0..b.len())
        .find(|&i| match b[i] {
            b':' => b.get(i + 1) == Some(&b':'),
            b'.' => b
                .get(i + 1)
                .is_some_and(|c| c.is_ascii_alphabetic() || b"_(*".contains(c)),
            c => c == b'/',
        })
        .unwrap_or(b.len());
    let hash = name[..end]
        .encode_utf16()
        .fold(2_166_136_261u32, |h, unit| {
            (h ^ u32::from(unit)).wrapping_mul(16_777_619)
        });
    let palette = theme.series_palette();
    let color = if palette.is_empty() {
        theme.accent
    } else {
        palette[hash as usize % palette.len()]
    };
    scale(0.55, theme.surface, color)
}
