//! Exact quantile math shared by the reference interpreter, `DuckDB`, and `ClickHouse` backends.

use std::collections::BTreeMap;

/// Sentinel `scale` value indicating an explicit-bucket histogram rather than exponential.
pub const EXPLICIT_HISTOGRAM_SCALE: i8 = -128;

/// Linear-interpolation continuous quantile matching `DuckDB` `quantile_cont` and
/// `ClickHouse` `quantileExactInclusive`.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "0 < q < 1 bounds pos in [0, len - 1] for continuous quantile interpolation"
)]
#[must_use]
pub fn exact_quantile_cont(values: &mut [f64], q: f64) -> Option<f64> {
    if values.is_empty() || !(0.0 < q && q < 1.0) {
        return None;
    }
    values.sort_by(f64::total_cmp);
    if values.len() == 1 {
        return Some(values[0]);
    }
    let pos = q * (values.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    let frac = pos - lo as f64;
    Some(values[lo] + frac * (values[hi] - values[lo]))
}

/// Prometheus linear bucket interpolation over explicit-bucket histograms.
///
/// `bounds` holds `k` sorted finite upper bounds; `counts` holds `k + 1` per-bucket counts
/// (the final bucket is `(+Inf)`).
#[expect(
    clippy::cast_precision_loss,
    reason = "floating-point bucket interpolation over u64 histogram counts"
)]
#[must_use]
pub fn explicit_histogram_quantile(bounds: &[f64], counts: &[u64], q: f64) -> Option<f64> {
    if !(0.0 < q && q < 1.0) || counts.is_empty() {
        return None;
    }
    let total: u64 = counts.iter().copied().sum();
    if total == 0 {
        return None;
    }
    let rank = q * total as f64;
    let mut cumulative = 0_u64;
    for (idx, &bucket_count) in counts.iter().enumerate() {
        let prev_cum = cumulative;
        cumulative = cumulative.saturating_add(bucket_count);
        if (cumulative as f64) >= rank && bucket_count > 0 {
            if idx == 0 {
                // First bucket [0, bounds[0]] (or bounds[0] if bounds is empty).
                let upper = bounds.first().copied()?;
                if upper <= 0.0 {
                    return Some(upper);
                }
                let frac = rank / bucket_count as f64;
                return Some(upper * frac);
            }
            if idx >= bounds.len() {
                // +Inf overflow bucket: return highest finite upper bound per Prometheus convention.
                return bounds.last().copied();
            }
            let lower = bounds[idx - 1];
            let upper = bounds[idx];
            let frac = (rank - prev_cum as f64) / bucket_count as f64;
            return Some((upper - lower).mul_add(frac, lower));
        }
    }
    bounds.last().copied()
}

/// Downscales exponential histogram buckets from `from_scale` to `to_scale` (`to_scale <= from_scale`).
#[must_use]
pub fn downscale_exp_buckets(
    buckets: &BTreeMap<i32, u64>,
    from_scale: i8,
    to_scale: i8,
) -> BTreeMap<i32, u64> {
    assert!(
        to_scale <= from_scale,
        "cannot upscale exponential histogram from {from_scale} to {to_scale}"
    );
    if from_scale == to_scale {
        return buckets.clone();
    }
    let shift = i32::from(from_scale) - i32::from(to_scale);
    let mut out = BTreeMap::new();
    for (&idx, &count) in buckets {
        if count == 0 {
            continue;
        }
        let new_idx = idx >> shift;
        *out.entry(new_idx).or_insert(0) += count;
    }
    out
}

/// Exponential histogram bucket boundary `base^index`, where `base = 2^(2^(-scale))`.
#[must_use]
pub fn exp_bucket_lower(scale: i8, index: i32) -> f64 {
    let factor = 2.0_f64.powi(-i32::from(scale));
    (f64::from(index) * factor).exp2()
}

/// Exponential bucket midpoint interpolation over merged `(neg_buckets, zero_count, pos_buckets)`
/// at a single common `scale`.
#[expect(
    clippy::cast_precision_loss,
    reason = "floating-point bucket interpolation over u64 histogram counts"
)]
#[must_use]
pub fn exponential_histogram_quantile(
    scale: i8,
    zero_count: u64,
    pos_buckets: &BTreeMap<i32, u64>,
    neg_buckets: &BTreeMap<i32, u64>,
    q: f64,
) -> Option<f64> {
    if !(0.0 < q && q < 1.0) {
        return None;
    }
    let neg_total: u64 = neg_buckets.values().copied().sum();
    let pos_total: u64 = pos_buckets.values().copied().sum();
    let total = neg_total
        .saturating_add(zero_count)
        .saturating_add(pos_total);
    if total == 0 {
        return None;
    }

    let rank = q * total as f64;
    let mut cumulative = 0_u64;

    // Negative values in ascending order correspond to descending negative bucket index.
    for (&idx, &count) in neg_buckets.iter().rev() {
        if count == 0 {
            continue;
        }
        let prev = cumulative;
        cumulative = cumulative.saturating_add(count);
        if (cumulative as f64) >= rank {
            let lower = -exp_bucket_lower(scale, idx + 1);
            let upper = -exp_bucket_lower(scale, idx);
            let frac = (rank - prev as f64) / count as f64;
            return Some((upper - lower).mul_add(frac, lower));
        }
    }

    // Zero bucket.
    if zero_count > 0 {
        cumulative = cumulative.saturating_add(zero_count);
        if (cumulative as f64) >= rank {
            return Some(0.0);
        }
    }

    // Positive buckets in ascending order.
    for (&idx, &count) in pos_buckets {
        if count == 0 {
            continue;
        }
        let prev = cumulative;
        cumulative = cumulative.saturating_add(count);
        if (cumulative as f64) >= rank {
            let lower = exp_bucket_lower(scale, idx);
            let upper = exp_bucket_lower(scale, idx + 1);
            let frac = (rank - prev as f64) / count as f64;
            return Some((upper - lower).mul_add(frac, lower));
        }
    }

    None
}

/// Quantile interpolation for `ClickHouse` `span_stats_{1m,1h}` log2 histograms where
/// bucket key `k = floor(log2(greatest(duration_ns, 1)) * 8)`.
#[expect(
    clippy::cast_precision_loss,
    reason = "floating-point bucket interpolation over u64 histogram counts"
)]
#[must_use]
pub fn log2_span_hist_quantile(buckets: &BTreeMap<u16, u64>, q: f64) -> Option<f64> {
    if !(0.0 < q && q < 1.0) {
        return None;
    }
    let total: u64 = buckets.values().copied().sum();
    if total == 0 {
        return None;
    }
    let rank = q * total as f64;
    let mut cumulative = 0_u64;
    for (&k, &count) in buckets {
        if count == 0 {
            continue;
        }
        let prev = cumulative;
        cumulative = cumulative.saturating_add(count);
        if (cumulative as f64) >= rank {
            let lower = (f64::from(k) / 8.0).exp2();
            let upper = (f64::from(k + 1) / 8.0).exp2();
            let frac = (rank - prev as f64) / count as f64;
            return Some((upper - lower).mul_add(frac, lower));
        }
    }
    None
}
