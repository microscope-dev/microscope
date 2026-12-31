//! Spike-preserving min-max decimation for line charts.
//!
//! Points in the visible window are bucketed by pixel column, keeping first,
//! min, max, and last in x order. `NaN` values act as gap markers so missing
//! samples break the line cleanly.

/// Result of decimating `(xs, ys)` across a viewport of pixel columns.
#[derive(Clone, Debug, PartialEq)]
pub struct Decimated {
    /// Pixel column of each kept point, or raw `x` when `merged == false`.
    pub xs: Vec<f64>,
    pub ys: Vec<f64>,
    pub indices: Vec<usize>,
    pub merged: bool,
}

/// First index whose value is `>= target` in sorted `xs`.
#[must_use]
pub fn lower_bound(xs: &[f64], target: f64) -> usize {
    let mut lo = 0;
    let mut hi = xs.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if xs[mid] < target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

/// First index whose value is `> target` in sorted `xs`.
#[must_use]
pub fn upper_bound(xs: &[f64], target: f64) -> usize {
    let mut lo = 0;
    let mut hi = xs.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if xs[mid] <= target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

/// Decimates sorted `xs` and matching `ys` over `[x0, x1]` across `columns`
/// pixel columns, preserving one point outside each edge when present.
#[expect(
    clippy::too_many_lines,
    reason = "single-pass min-max column bucketing with NaN gap handling"
)]
#[must_use]
pub fn decimate(xs: &[f64], ys: &[f64], x0: f64, x1: f64, columns: f64) -> Decimated {
    let len = xs.len().min(ys.len());
    let xs = &xs[..len];
    let ys = &ys[..len];

    let start = lower_bound(xs, x0).saturating_sub(1);
    let end = upper_bound(xs, x1).saturating_add(1).min(len);
    let count = end.saturating_sub(start);
    let width_f = columns.floor().max(1.0);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped positive width fits usize for any viewport"
    )]
    let width = width_f.min(1_000_000.0) as usize;

    if count.saturating_mul(2) <= width || x1 <= x0 {
        let mut out_x = Vec::with_capacity(count);
        let mut out_y = Vec::with_capacity(count);
        let mut indices = Vec::with_capacity(count);
        for index in start..end {
            out_x.push(xs[index]);
            out_y.push(ys[index]);
            indices.push(index);
        }
        return Decimated {
            xs: out_x,
            ys: out_y,
            indices,
            merged: false,
        };
    }

    let cap = width.saturating_mul(4).saturating_add(8).min(count);
    let mut out_x = Vec::with_capacity(cap);
    let mut out_y = Vec::with_capacity(cap);
    let mut indices = Vec::with_capacity(cap);

    let push = |out_x: &mut Vec<f64>,
                out_y: &mut Vec<f64>,
                indices: &mut Vec<usize>,
                column: f64,
                index: usize| {
        out_x.push(column);
        out_y.push(ys[index]);
        indices.push(index);
    };

    let scale = width_f / (x1 - x0);
    let mut column = f64::NAN;
    let mut first = 0_usize;
    let mut last = 0_usize;
    let mut min_idx = 0_usize;
    let mut max_idx = 0_usize;
    let mut min_y = 0.0_f64;
    let mut max_y = 0.0_f64;
    let mut open = false;

    let flush = |out_x: &mut Vec<f64>,
                 out_y: &mut Vec<f64>,
                 indices: &mut Vec<usize>,
                 open: &mut bool,
                 column: f64,
                 first: usize,
                 min_idx: usize,
                 max_idx: usize,
                 last: usize| {
        if !*open {
            return;
        }
        push(out_x, out_y, indices, column, first);
        let early = min_idx.min(max_idx);
        let late = min_idx.max(max_idx);
        if early != first {
            push(out_x, out_y, indices, column, early);
        }
        if late != early && late != first {
            push(out_x, out_y, indices, column, late);
        }
        if last != late && last != early && last != first {
            push(out_x, out_y, indices, column, last);
        }
        *open = false;
    };

    for index in start..end {
        let x = xs[index];
        let y = ys[index];
        let at = ((x - x0) * scale).floor().clamp(-1.0, width_f);
        if y.is_nan() {
            flush(
                &mut out_x,
                &mut out_y,
                &mut indices,
                &mut open,
                column,
                first,
                min_idx,
                max_idx,
                last,
            );
            if out_y.last().is_none_or(|last_y| !last_y.is_nan()) {
                push(&mut out_x, &mut out_y, &mut indices, at, index);
            }
            column = f64::NAN;
            continue;
        }
        if !open || at.to_bits() != column.to_bits() {
            flush(
                &mut out_x,
                &mut out_y,
                &mut indices,
                &mut open,
                column,
                first,
                min_idx,
                max_idx,
                last,
            );
            column = at;
            first = index;
            last = index;
            min_idx = index;
            max_idx = index;
            min_y = y;
            max_y = y;
            open = true;
            continue;
        }
        last = index;
        if y < min_y {
            min_idx = index;
            min_y = y;
        }
        if y > max_y {
            max_idx = index;
            max_y = y;
        }
    }
    flush(
        &mut out_x,
        &mut out_y,
        &mut indices,
        &mut open,
        column,
        first,
        min_idx,
        max_idx,
        last,
    );

    Decimated {
        xs: out_x,
        ys: out_y,
        indices,
        merged: true,
    }
}
