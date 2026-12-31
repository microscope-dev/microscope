//! Pure, deterministic nonparametric statistics and verdict logic for paired
//! benchmark comparisons (`microscope bench`).
//!
//! No automatic outlier removal is performed; every raw pair observation is
//! preserved and auditable from `--json`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PairOrder {
    AB,
    BA,
}

impl PairOrder {
    pub fn parse(token: &str) -> Result<Self, String> {
        match token.trim() {
            "AB" | "ab" => Ok(Self::AB),
            "BA" | "ba" => Ok(Self::BA),
            other => Err(format!("invalid pair order {other:?}: expected AB or BA")),
        }
    }
}

/// Generates a balanced AB/BA order list of length `repeat`.
///
/// Both builds go first equally often; for odd `repeat`, the imbalance is at most 1.
#[must_use]
pub fn balanced_pair_order(repeat: u32, seed: Option<u64>) -> Vec<PairOrder> {
    let n = repeat as usize;
    let mut order = Vec::with_capacity(n);
    for idx in 0..n {
        order.push(if idx % 2 == 0 {
            PairOrder::AB
        } else {
            PairOrder::BA
        });
    }
    if let Some(mut state) = seed {
        // Deterministic SplitMix64 Fisher-Yates shuffle preserves exact AB/BA counts.
        let mut next_u64 = || -> u64 {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };
        for i in (1..order.len()).rev() {
            let j = usize::try_from(next_u64() % (i as u64 + 1)).unwrap_or(0);
            order.swap(i, j);
        }
    }
    order
}

pub fn parse_order_list(spec: &str) -> Result<Vec<PairOrder>, String> {
    let list: Result<Vec<PairOrder>, String> = spec
        .split(',')
        .filter(|s| !s.trim().is_empty())
        .map(PairOrder::parse)
        .collect();
    let list = list?;
    if list.is_empty() {
        return Err("--order must contain at least one AB or BA entry".to_owned());
    }
    Ok(list)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SideMeasurement {
    pub wall_ns: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_ns: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycles: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pmu_unavailable_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    pub timed_out: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_sha256: Option<String>,
    pub check_ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_detail: Option<String>,
}

impl SideMeasurement {
    #[must_use]
    pub fn succeeded(&self) -> bool {
        !self.timed_out
            && self.signal.is_none()
            && self.exit_code == Some(0)
            && self.check_ok
            && self.failure_detail.is_none()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairObservation {
    pub pair_index: u32,
    pub order: PairOrder,
    pub work_count: u64,
    pub baseline: SideMeasurement,
    pub candidate: SideMeasurement,
    pub usable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paired_wall_pct_change: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclusion_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricSummary {
    pub unit: String,
    pub count: usize,
    pub median: f64,
    pub iqr: f64,
    pub mad: f64,
    pub q25: f64,
    pub q75: f64,
    pub min: f64,
    pub max: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Faster,
    Slower,
    PracticallyEquivalent,
    Inconclusive,
    Invalid,
}

impl Verdict {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Faster => "Faster",
            Self::Slower => "Slower",
            Self::PracticallyEquivalent => "Practically equivalent",
            Self::Inconclusive => "Inconclusive",
            Self::Invalid => "Invalid",
        }
    }

    #[must_use]
    pub const fn exit_code(self) -> u8 {
        match self {
            Self::Faster | Self::PracticallyEquivalent => 0,
            Self::Invalid => 4,
            Self::Inconclusive => 5,
            Self::Slower => 6,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfidenceInterval {
    pub low_pct: f64,
    pub high_pct: f64,
    pub nominal_level: f64,
    pub achieved_coverage: f64,
    pub method: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedComparisonStats {
    pub primary_metric: String,
    pub primary_unit: String,
    pub estimator: String,
    pub interval_method: String,
    pub threshold_pct: f64,
    pub total_pairs: usize,
    pub usable_pairs: usize,
    pub invalid_pairs: usize,
    pub ab_pairs: usize,
    pub ba_pairs: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_wall: Option<MetricSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_wall: Option<MetricSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_cpu: Option<MetricSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_cpu: Option<MetricSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_cycles: Option<MetricSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_cycles: Option<MetricSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_instructions: Option<MetricSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_instructions: Option<MetricSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_ipc_median: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_ipc_median: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pmu_unavailable_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paired_wall_pct_median: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paired_wall_pct_iqr: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paired_wall_pct_ci: Option<ConfidenceInterval>,
    pub verdict: Verdict,
    pub verdict_reason: String,
    pub outlier_removal: &'static str,
}

/// Paired percentage change for elapsed time: `100 * (after / before - 1)`.
/// Returns `None` when `before == 0` (invalid denominator).
#[expect(
    clippy::cast_precision_loss,
    reason = "percentage ratio needs f64 precision"
)]
#[must_use]
pub fn paired_pct_change(before: u64, after: u64) -> Option<f64> {
    if before == 0 {
        return None;
    }
    Some(100.0 * (after as f64 / before as f64 - 1.0))
}

#[must_use]
pub fn quantile_sorted(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted.first().copied().unwrap_or(0.0);
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "sample counts fit cleanly in f64"
    )]
    let pos = p.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "pos is clamped to [0, len-1]"
    )]
    let lo = pos.floor() as usize;
    let hi = (lo + 1).min(sorted.len() - 1);
    #[expect(
        clippy::cast_precision_loss,
        reason = "sample indices fit cleanly in f64"
    )]
    let frac = pos - lo as f64;
    let a = sorted.get(lo).copied().unwrap_or(0.0);
    let b = sorted.get(hi).copied().unwrap_or(0.0);
    (b - a).mul_add(frac, a)
}

#[must_use]
pub fn summarize_metric(values: &[f64], unit: &str) -> Option<MetricSummary> {
    if values.is_empty() {
        return None;
    }
    let mut sorted: Vec<f64> = values.iter().copied().filter(|v| v.is_finite()).collect();
    if sorted.is_empty() {
        return None;
    }
    sorted.sort_by(f64::total_cmp);
    let median = quantile_sorted(&sorted, 0.5);
    let q25 = quantile_sorted(&sorted, 0.25);
    let q75 = quantile_sorted(&sorted, 0.75);
    let mut abs_devs: Vec<f64> = sorted.iter().map(|&v| (v - median).abs()).collect();
    abs_devs.sort_by(f64::total_cmp);
    let mad = quantile_sorted(&abs_devs, 0.5);
    Some(MetricSummary {
        unit: unit.to_owned(),
        count: sorted.len(),
        median,
        iqr: q75 - q25,
        mad,
        q25,
        q75,
        min: sorted.first().copied().unwrap_or(0.0),
        max: sorted.last().copied().unwrap_or(0.0),
    })
}

/// Exact distribution-free 95% confidence interval for the population median
/// using the binomial sign test on order statistics `[x_(k), x_(n-1-k)]`.
///
/// Requires `n >= 6` (for `n <= 5`, even `[min, max]` has coverage `1 - 2*(0.5)^n < 0.95`).
#[must_use]
pub fn median_confidence_interval_95(values: &[f64]) -> Option<ConfidenceInterval> {
    let mut sorted: Vec<f64> = values.iter().copied().filter(|v| v.is_finite()).collect();
    let n = sorted.len();
    if n < 6 {
        return None;
    }
    sorted.sort_by(f64::total_cmp);

    // Compute exact binomial lower tail P(Bin(n, 0.5) <= k) using log-space
    // recurrence so it stays exact for arbitrarily large n.
    let mut ln_total_fact = 0.0_f64;
    for i in 2..=n {
        #[expect(clippy::cast_precision_loss, reason = "factorial log fit")]
        {
            ln_total_fact += (i as f64).ln();
        }
    }
    #[expect(clippy::cast_precision_loss, reason = "sample count fits in f64")]
    let log_half_n = -(n as f64) * std::f64::consts::LN_2;

    let mut cumulative = 0.0_f64;
    let mut chosen_k = 0usize;
    let mut achieved_tail = 0.0_f64;
    let mut ln_chosen_fact = 0.0_f64;
    let mut ln_rem_fact = ln_total_fact;

    for k in 0..=n / 2 {
        if k > 0 {
            #[expect(clippy::cast_precision_loss, reason = "factorial log fit")]
            {
                ln_chosen_fact += (k as f64).ln();
                ln_rem_fact -= ((n - k + 1) as f64).ln();
            }
        }
        let pmf = (ln_total_fact - ln_chosen_fact - ln_rem_fact + log_half_n).exp();
        let next = cumulative + pmf;
        if next <= 0.025 {
            chosen_k = k + 1;
            achieved_tail = next;
            cumulative = next;
        } else {
            break;
        }
    }
    let lower_idx = chosen_k.min(n - 1);
    let upper_idx = (n - 1).saturating_sub(chosen_k);
    if lower_idx > upper_idx {
        return None;
    }
    let low_pct = sorted.get(lower_idx).copied()?;
    let high_pct = sorted.get(upper_idx).copied()?;
    Some(ConfidenceInterval {
        low_pct,
        high_pct,
        nominal_level: 0.95,
        achieved_coverage: 2.0_f64.mul_add(-achieved_tail, 1.0).clamp(0.0, 1.0),
        method: "exact_binomial_sign_test_95".to_owned(),
    })
}

/// Evaluates all paired observations into summary statistics, CI, and verdict.
#[expect(
    clippy::cast_precision_loss,
    clippy::too_many_lines,
    reason = "computes full paired metric summaries, nonparametric CI, and verdict classification"
)]
#[must_use]
pub fn evaluate_pairs(pairs: &[PairObservation], threshold_pct: f64) -> PairedComparisonStats {
    let total_pairs = pairs.len();
    let ab_pairs = pairs.iter().filter(|p| p.order == PairOrder::AB).count();
    let ba_pairs = pairs.iter().filter(|p| p.order == PairOrder::BA).count();
    let invalid_pairs = pairs.iter().filter(|p| !p.usable).count();
    let usable: Vec<&PairObservation> = pairs.iter().filter(|p| p.usable).collect();
    let usable_pairs = usable.len();

    let per_work = |val: u64, work: u64| val as f64 / work.max(1) as f64;
    let base_walls: Vec<f64> = usable
        .iter()
        .map(|p| per_work(p.baseline.wall_ns, p.work_count))
        .collect();
    let cand_walls: Vec<f64> = usable
        .iter()
        .map(|p| per_work(p.candidate.wall_ns, p.work_count))
        .collect();
    let base_cpus: Vec<f64> = usable
        .iter()
        .filter_map(|p| p.baseline.cpu_ns.map(|v| per_work(v, p.work_count)))
        .collect();
    let cand_cpus: Vec<f64> = usable
        .iter()
        .filter_map(|p| p.candidate.cpu_ns.map(|v| per_work(v, p.work_count)))
        .collect();
    let base_cycles: Vec<f64> = usable
        .iter()
        .filter_map(|p| p.baseline.cycles.map(|v| per_work(v, p.work_count)))
        .collect();
    let cand_cycles: Vec<f64> = usable
        .iter()
        .filter_map(|p| p.candidate.cycles.map(|v| per_work(v, p.work_count)))
        .collect();
    let base_insns: Vec<f64> = usable
        .iter()
        .filter_map(|p| p.baseline.instructions.map(|v| per_work(v, p.work_count)))
        .collect();
    let cand_insns: Vec<f64> = usable
        .iter()
        .filter_map(|p| p.candidate.instructions.map(|v| per_work(v, p.work_count)))
        .collect();

    let ipc_values = |pick: fn(&PairObservation) -> &SideMeasurement| -> Vec<f64> {
        usable
            .iter()
            .filter_map(|p| {
                let s = pick(p);
                let c = s.cycles.filter(|&c| c > 0)?;
                let i = s.instructions?;
                Some(i as f64 / c as f64)
            })
            .collect()
    };
    let base_ipc = summarize_metric(&ipc_values(|p| &p.baseline), "ipc").map(|m| m.median);
    let cand_ipc = summarize_metric(&ipc_values(|p| &p.candidate), "ipc").map(|m| m.median);

    let pmu_unavailable_reason = if base_cycles.is_empty() || cand_cycles.is_empty() {
        pairs
            .iter()
            .find_map(|p| {
                p.baseline
                    .pmu_unavailable_reason
                    .clone()
                    .or_else(|| p.candidate.pmu_unavailable_reason.clone())
            })
            .or_else(|| Some("hardware PMU counters were not recorded".to_owned()))
    } else {
        None
    };

    let paired_pcts: Vec<f64> = usable
        .iter()
        .filter_map(|p| p.paired_wall_pct_change)
        .collect();
    let paired_summary = summarize_metric(&paired_pcts, "percent");
    let paired_wall_pct_median = paired_summary.as_ref().map(|s| s.median);
    let paired_wall_pct_iqr = paired_summary.as_ref().map(|s| s.iqr);
    let paired_wall_pct_ci = median_confidence_interval_95(&paired_pcts);

    let (verdict, verdict_reason) = if invalid_pairs > 0 {
        let first_reason = pairs
            .iter()
            .find(|p| !p.usable)
            .and_then(|p| p.exclusion_reason.as_deref())
            .unwrap_or("execution or validation failure");
        (
            Verdict::Invalid,
            format!(
                "{invalid_pairs} of {total_pairs} pair(s) failed validity checks ({first_reason}); cannot claim a valid speedup"
            ),
        )
    } else if paired_pcts.len() < 6 {
        (
            Verdict::Inconclusive,
            format!(
                "only {} usable pair(s) with valid denominators (need at least 6 for a 95% nonparametric interval)",
                paired_pcts.len()
            ),
        )
    } else if let Some(ci) = &paired_wall_pct_ci {
        if ci.high_pct < -threshold_pct {
            (
                Verdict::Faster,
                format!(
                    "95% interval [{:.2}%, {:.2}%] lies entirely below -{threshold_pct:.1}% practical threshold",
                    ci.low_pct, ci.high_pct
                ),
            )
        } else if ci.low_pct > threshold_pct {
            (
                Verdict::Slower,
                format!(
                    "95% interval [{:.2}%, {:.2}%] lies entirely above +{threshold_pct:.1}% practical threshold",
                    ci.low_pct, ci.high_pct
                ),
            )
        } else if ci.low_pct >= -threshold_pct && ci.high_pct <= threshold_pct {
            (
                Verdict::PracticallyEquivalent,
                format!(
                    "95% interval [{:.2}%, {:.2}%] lies entirely within ±{threshold_pct:.1}% practical equivalence band",
                    ci.low_pct, ci.high_pct
                ),
            )
        } else {
            (
                Verdict::Inconclusive,
                format!(
                    "95% interval [{:.2}%, {:.2}%] crosses the ±{threshold_pct:.1}% threshold; run more pairs (--repeat) or reduce host noise",
                    ci.low_pct, ci.high_pct
                ),
            )
        }
    } else {
        (
            Verdict::Inconclusive,
            "unable to compute a 95% interval from the recorded pairs".to_owned(),
        )
    };

    PairedComparisonStats {
        primary_metric: "wall time per completed process".to_owned(),
        primary_unit: "nanoseconds".to_owned(),
        estimator: "median of paired percentage changes: 100 * (candidate / baseline - 1)"
            .to_owned(),
        interval_method: "exact binomial sign-test 95% order-statistic interval".to_owned(),
        threshold_pct,
        total_pairs,
        usable_pairs,
        invalid_pairs,
        ab_pairs,
        ba_pairs,
        baseline_wall: summarize_metric(&base_walls, "nanoseconds"),
        candidate_wall: summarize_metric(&cand_walls, "nanoseconds"),
        baseline_cpu: summarize_metric(&base_cpus, "nanoseconds"),
        candidate_cpu: summarize_metric(&cand_cpus, "nanoseconds"),
        baseline_cycles: summarize_metric(&base_cycles, "cycles"),
        candidate_cycles: summarize_metric(&cand_cycles, "cycles"),
        baseline_instructions: summarize_metric(&base_insns, "instructions"),
        candidate_instructions: summarize_metric(&cand_insns, "instructions"),
        baseline_ipc_median: base_ipc,
        candidate_ipc_median: cand_ipc,
        pmu_unavailable_reason,
        paired_wall_pct_median,
        paired_wall_pct_iqr,
        paired_wall_pct_ci,
        verdict,
        verdict_reason,
        outlier_removal: "none (all raw pairs retained)",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn ok_side(wall_ns: u64) -> SideMeasurement {
        SideMeasurement {
            wall_ns,
            cpu_ns: Some(wall_ns),
            cycles: None,
            instructions: None,
            pmu_unavailable_reason: Some("unavailable in synthetic test".to_owned()),
            exit_code: Some(0),
            signal: None,
            timed_out: false,
            output_sha256: None,
            check_ok: true,
            failure_detail: None,
        }
    }

    fn make_pair(index: u32, order: PairOrder, before: u64, after: u64) -> PairObservation {
        let pct = paired_pct_change(before, after);
        PairObservation {
            pair_index: index,
            order,
            work_count: 1,
            baseline: ok_side(before),
            candidate: ok_side(after),
            usable: pct.is_some(),
            paired_wall_pct_change: pct,
            exclusion_reason: pct
                .is_none()
                .then(|| "zero baseline denominator".to_owned()),
        }
    }

    #[test]
    fn trust_test_1_identical_and_noisy_self_comparisons() {
        // Identical synthetic pairs produce 0.0% change and PracticallyEquivalent.
        let order = balanced_pair_order(30, None);
        let identical: Vec<PairObservation> = order
            .iter()
            .enumerate()
            .map(|(i, &o)| make_pair(u32::try_from(i).unwrap() + 1, o, 100_000_000, 100_000_000))
            .collect();
        let stats = evaluate_pairs(&identical, 2.0);
        assert_eq!(stats.ab_pairs, 15);
        assert_eq!(stats.ba_pairs, 15);
        assert!(stats.paired_wall_pct_median.unwrap().abs() < 1e-12);
        let ci = stats.paired_wall_pct_ci.as_ref().unwrap();
        assert!(ci.low_pct.abs() < 1e-12);
        assert!(ci.high_pct.abs() < 1e-12);
        assert_eq!(stats.verdict, Verdict::PracticallyEquivalent);

        // Noisy alternating ±10% self-comparison is Inconclusive (exposes noise).
        let noisy: Vec<PairObservation> = order
            .iter()
            .enumerate()
            .map(|(i, &o)| {
                let after = if i % 2 == 0 { 110_000_000 } else { 90_000_000 };
                make_pair(u32::try_from(i).unwrap() + 1, o, 100_000_000, after)
            })
            .collect();
        let noisy_stats = evaluate_pairs(&noisy, 2.0);
        assert_eq!(noisy_stats.verdict, Verdict::Inconclusive);
        assert_eq!(noisy_stats.verdict.exit_code(), 5);
    }

    #[test]
    fn trust_test_2_100_to_80_and_label_swap_gives_minus_20_and_plus_25() {
        let order = balanced_pair_order(30, None);
        let faster: Vec<PairObservation> = order
            .iter()
            .enumerate()
            .map(|(i, &o)| make_pair(u32::try_from(i).unwrap() + 1, o, 100_000_000, 80_000_000))
            .collect();
        let s_fast = evaluate_pairs(&faster, 2.0);
        assert!((s_fast.paired_wall_pct_median.unwrap() - (-20.0)).abs() < 1e-9);
        assert_eq!(s_fast.verdict, Verdict::Faster);
        assert_eq!(s_fast.verdict.exit_code(), 0);

        // Swap baseline and candidate labels -> +25% and Slower (exit code 6).
        let slower: Vec<PairObservation> = order
            .iter()
            .enumerate()
            .map(|(i, &o)| make_pair(u32::try_from(i).unwrap() + 1, o, 80_000_000, 100_000_000))
            .collect();
        let s_slow = evaluate_pairs(&slower, 2.0);
        assert!((s_slow.paired_wall_pct_median.unwrap() - 25.0).abs() < 1e-9);
        assert_eq!(s_slow.verdict, Verdict::Slower);
        assert_eq!(s_slow.verdict.exit_code(), 6);
    }

    #[test]
    fn invalid_pair_prevents_speedup_verdict_and_zero_denominator_is_handled() {
        let order = balanced_pair_order(10, None);
        let mut pairs: Vec<PairObservation> = order
            .iter()
            .enumerate()
            .map(|(i, &o)| make_pair(u32::try_from(i).unwrap() + 1, o, 100_000_000, 50_000_000))
            .collect();
        pairs[4].usable = false;
        pairs[4].candidate.check_ok = false;
        pairs[4].exclusion_reason = Some("output checksum mismatch in pair 5".to_owned());
        let stats = evaluate_pairs(&pairs, 2.0);
        assert_eq!(stats.verdict, Verdict::Invalid);
        assert_eq!(stats.verdict.exit_code(), 4);
        assert!(stats.verdict_reason.contains("checksum mismatch"));

        // Zero denominator is never divided by zero.
        assert_eq!(paired_pct_change(0, 100), None);
        let too_few = vec![make_pair(1, PairOrder::AB, 100, 80)];
        let few_stats = evaluate_pairs(&too_few, 2.0);
        assert_eq!(few_stats.verdict, Verdict::Inconclusive);
        assert!(few_stats.verdict_reason.contains("at least 6"));
    }

    proptest! {
        #[test]
        fn balanced_order_always_balances_ab_and_ba(repeat in 1u32..200, seed in prop::option::of(any::<u64>())) {
            let order = balanced_pair_order(repeat, seed);
            prop_assert_eq!(order.len(), repeat as usize);
            let ab = order.iter().filter(|&&o| o == PairOrder::AB).count();
            let ba = order.iter().filter(|&&o| o == PairOrder::BA).count();
            prop_assert!(ab.abs_diff(ba) <= 1);
        }

        #[test]
        fn swapped_pairs_satisfy_exact_reciprocal_identity(a in 1u64..10_000_000, b in 1u64..10_000_000) {
            let fwd = paired_pct_change(a, b).unwrap();
            let rev = paired_pct_change(b, a).unwrap();
            let product = (1.0 + fwd / 100.0) * (1.0 + rev / 100.0);
            prop_assert!((product - 1.0).abs() < 1e-9);
        }
    }
}
