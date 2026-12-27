use std::collections::{BTreeMap, BTreeSet};

use microscope_visualizer::{
    Anchor, Circle, Context, Drawing, Group, Input, Line, Marks, Result, Stroke, Text,
};

const GAP: f64 = 34.0;
const LEVEL: f64 = 46.0;
const RADIUS: f64 = 13.0;

fn draw(input: &Input<'_>, ctx: &Context<'_>) -> Result<Drawing> {
    let nodes = input.list("nodes")?;
    let root = input.number("root")? as i64;
    let count = nodes.len();
    let mut order = Vec::new();
    let mut depth = BTreeMap::new();
    let mut stack = Vec::new();
    let mut seen = BTreeSet::new();
    let mut at = root;
    let mut level = 0usize;

    while at >= 0 || !stack.is_empty() {
        while at >= 0 {
            let idx = at as usize;
            if !seen.insert(idx) {
                return Err(format!(
                    "node {idx} is reached twice: the children form a cycle"
                ));
            }
            if idx >= count {
                return Err(format!("a child index, {idx}, is past the {count} nodes"));
            }
            depth.insert(idx, level);
            stack.push((idx, level));
            at = nodes[idx].number("left")? as i64;
            level += 1;
        }
        if let Some((node, node_level)) = stack.pop() {
            order.push(node);
            at = nodes[node].number("right")? as i64;
            level = node_level + 1;
        }
    }

    let previous_count = ctx
        .previous
        .as_ref()
        .and_then(|p| p.list("nodes").ok())
        .map(|l| l.len());
    let added: BTreeSet<usize> = match previous_count {
        Some(prev) => order.iter().copied().filter(|&n| n >= prev).collect(),
        None => BTreeSet::new(),
    };
    let deepest = depth.values().copied().max().unwrap_or(0);
    let spacing = (f64::from(ctx.width) / (order.len() + 1) as f64).clamp(GAP, GAP * 1.5);
    let width = (order.len() + 1) as f64 * spacing;
    let height = 24.0 + (deepest + 1) as f64 * LEVEL;

    let place: BTreeMap<usize, [f64; 2]> = order
        .iter()
        .enumerate()
        .map(|(k, &node)| {
            let y = 24.0 + depth.get(&node).copied().unwrap_or(0) as f64 * LEVEL;
            (node, [spacing * (k + 1) as f64, y])
        })
        .collect();

    let mut marks = Marks::new();
    for &node in &order {
        let from = place[&node];
        for side in ["left", "right"] {
            let child = nodes[node].number(side)? as i64;
            if child >= 0
                && let Some(&to) = place.get(&(child as usize))
            {
                marks.add(Line::new(from, to).stroke(Stroke::new(ctx.theme.ink3).width(1.5)));
            }
        }
    }
    for &node in &order {
        let pos = place[&node];
        let is_new = added.contains(&node);
        let key = nodes[node]
            .get("key")
            .ok_or_else(|| "node has no `key`".to_owned())?
            .raw()
            .text();
        let node_depth = depth.get(&node).copied().unwrap_or(0);
        let mut inner = Marks::new();
        inner.add(
            Circle::new([0.0, 0.0], RADIUS)
                .fill(ctx.theme.surface)
                .stroke(
                    Stroke::new(if is_new {
                        ctx.theme.changed
                    } else {
                        ctx.theme.series(0)
                    })
                    .width(if is_new { 3.0 } else { 2.0 }),
                ),
        );
        inner.add(
            Text::new([0.0, 0.0], key.clone())
                .size(11.0)
                .anchor(Anchor::Center)
                .fill(ctx.theme.ink),
        );
        marks.add(
            Group::new(pos, inner)
                .tooltip(format!("{key}: node {node}, depth {node_depth}"))
                .shows(&nodes[node]),
        );
    }

    let unreached = count.saturating_sub(order.len());
    let mut caption = vec![format!("{count} nodes"), format!("depth {}", deepest + 1)];
    if unreached > 0 {
        caption.push(format!("{unreached} not reached from the root"));
    }
    if !added.is_empty() {
        caption.push(format!("{} added since the stop before", added.len()));
    }
    Ok(Drawing {
        width: width.ceil().max(1.0) as u32,
        height: height.ceil().max(1.0) as u32,
        marks,
        caption: Some(caption.join(", ")),
    })
}

microscope_visualizer::visualizers! {
    "tree" => draw,
}
