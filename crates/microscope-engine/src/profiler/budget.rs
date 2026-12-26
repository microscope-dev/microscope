//! Closed-loop CPU budget controller for production profiling.
//!
//! Learns per-sample processing cost over time and adjusts the kept sample share
//! while paying back prior overspend (`owed`) over subsequent periods.

use std::fmt;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Budget {
    pub cpu: f64,

    pub period: Duration,
}

impl Budget {
    pub const PRODUCTION: Self = Self {
        cpu: 0.01,
        period: Duration::from_secs(1),
    };
}

pub const WARM_UP: u32 = 4;

pub const FEWEST_SHARE: f64 = 1.0 / 1_048_576.0;

const HEADROOM: f64 = 0.9;

/// Maximum fraction of the target budget (`budget.cpu * HEADROOM`) that fixed
/// non-sampling overhead may subtract from the sampling allowance.
///
/// When fixed overhead fits within this share (typical standalone recording),
/// total CPU (`fixed + sampling`) stays inside `budget.cpu`. When fixed
/// overhead alone exceeds it (for example, OTLP telemetry or non-sampling host
/// work in the fleet agent), sampling keeps its own bounded allowance instead
/// of being crushed to `FEWEST_KEPT_A_SECOND` while saving almost nothing.
const MAX_FIXED_BUDGET_SHARE: f64 = 0.5;

const FEWEST_KEPT_A_SECOND: f64 = 10.0;

const MOST_OWED: u32 = 4;

const FEWEST_COSTED: u64 = 64;

pub const UNFILTERED_SAMPLE_COST: Duration = Duration::from_micros(16);

/// Prefix used by [`OverBudget`] warning markers so the fleet agent can surface
/// them to stderr without repeating normal pacing markers.
pub const OVER_BUDGET_WARNING_PREFIX: &str = "warning: recording stayed over its ";

/// How long total CPU must stay over `budget.cpu` before emitting a warning.
pub const OVER_BUDGET_SUSTAINED: Duration = Duration::from_secs(5);

/// Minimum interval between consecutive over-budget warnings.
pub const OVER_BUDGET_WARN_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverBudget {
    pub used: f64,
    pub fixed: f64,
    pub sampling: f64,
    pub budget: f64,
    pub sustained: Duration,
}

impl fmt::Display for OverBudget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{OVER_BUDGET_WARNING_PREFIX}{:.2}% CPU budget for {} s: used {:.2}% of a CPU \
             (fixed {:.2}%, sampling {:.2}%)",
            self.budget * 100.0,
            self.sustained.as_secs(),
            self.used * 100.0,
            self.fixed * 100.0,
            self.sampling * 100.0,
        )
    }
}

#[must_use]
pub fn unfiltered_rate(budget: Budget, cpus: usize) -> u32 {
    let affordable = budget.cpu * HEADROOM / UNFILTERED_SAMPLE_COST.as_secs_f64();
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "a rate is a small positive number of samples a second"
    )]
    let rate = (affordable / cpus.max(1) as f64).floor().max(1.0) as u32;
    rate
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observation {
    pub period: Duration,

    pub cpu: Duration,

    pub processing: Duration,

    pub raised: u64,

    pub kept: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Model {
    share: f64,

    cost: Option<Duration>,

    owed: Duration,

    over_budget_for: Duration,

    over_budget_cpu_secs: f64,

    over_budget_fixed_secs: f64,

    over_budget_sampling_secs: f64,

    warn_cooldown: Duration,

    pending_warning: Option<OverBudget>,
}

impl Model {
    #[must_use]
    pub fn new(budget: Budget, rate: Option<u32>, cpus: usize) -> Self {
        let share = rate.map_or(1.0, |rate| {
            #[expect(clippy::cast_precision_loss, reason = "a count of CPUs")]
            let worst = UNFILTERED_SAMPLE_COST.as_secs_f64() * f64::from(rate) * cpus.max(1) as f64;
            (budget.cpu * HEADROOM / worst).clamp(FEWEST_SHARE, 1.0)
        });
        Self {
            share,
            cost: None,
            owed: Duration::ZERO,
            over_budget_for: Duration::ZERO,
            over_budget_cpu_secs: 0.0,
            over_budget_fixed_secs: 0.0,
            over_budget_sampling_secs: 0.0,
            warn_cooldown: Duration::ZERO,
            pending_warning: None,
        }
    }

    #[must_use]
    pub const fn share(&self) -> f64 {
        self.share
    }

    #[must_use]
    pub const fn cost(&self) -> Option<Duration> {
        self.cost
    }

    pub const fn forgive(&mut self) {
        self.owed = Duration::ZERO;
    }

    /// Takes the next rate-limited over-budget warning, if total CPU stayed
    /// above `budget.cpu` for at least [`OVER_BUDGET_SUSTAINED`].
    #[must_use]
    pub const fn take_over_budget_warning(&mut self) -> Option<OverBudget> {
        self.pending_warning.take()
    }

    /// Updates the kept sample share from one observation period.
    ///
    /// Targets `HEADROOM` (90%) of `budget.cpu` minus bounded fixed overhead
    /// and sampling debt, while clamping to at least `FEWEST_KEPT_A_SECOND` so
    /// visibility never drops to zero even when per-sample cost is very high.
    #[expect(
        clippy::cast_precision_loss,
        reason = "sample counts and seconds need no more precision than f64's"
    )]
    pub fn step(&mut self, budget: Budget, observed: Observation) -> f64 {
        debug_assert!(budget.cpu > 0.0, "a budget of {} of a CPU", budget.cpu);
        debug_assert!(
            observed.kept <= observed.raised,
            "kept {} of {} samples",
            observed.kept,
            observed.raised
        );
        if observed.period.is_zero() {
            return self.share;
        }

        if observed.kept >= FEWEST_COSTED {
            let measured = observed.processing / u32::try_from(observed.kept).unwrap_or(u32::MAX);
            self.cost = Some(self.cost.map_or(measured, |before| (before + measured) / 2));
        }

        let cost = self.cost.unwrap_or(UNFILTERED_SAMPLE_COST);
        let seconds = observed.period.as_secs_f64();
        let cpu_seconds = observed.cpu.as_secs_f64();
        let used = cpu_seconds / seconds;
        let sampling_seconds = (cost.as_secs_f64() * observed.kept as f64).min(cpu_seconds);
        let sampling = sampling_seconds / seconds;
        let fixed = (cpu_seconds - sampling_seconds).max(0.0) / seconds;

        self.warn_cooldown = self.warn_cooldown.saturating_sub(observed.period);
        if used > budget.cpu {
            let fixed_seconds = (cpu_seconds - sampling_seconds).max(0.0);
            self.over_budget_for = self.over_budget_for.saturating_add(observed.period);
            self.over_budget_cpu_secs += cpu_seconds;
            self.over_budget_fixed_secs += fixed_seconds;
            self.over_budget_sampling_secs += sampling_seconds;
            if self.over_budget_for >= OVER_BUDGET_SUSTAINED && self.warn_cooldown.is_zero() {
                let window_secs = self.over_budget_for.as_secs_f64();
                self.pending_warning = Some(OverBudget {
                    used: self.over_budget_cpu_secs / window_secs,
                    fixed: self.over_budget_fixed_secs / window_secs,
                    sampling: self.over_budget_sampling_secs / window_secs,
                    budget: budget.cpu,
                    sustained: self.over_budget_for,
                });
                self.warn_cooldown = OVER_BUDGET_WARN_INTERVAL;
            }
        } else {
            self.over_budget_for = Duration::ZERO;
            self.over_budget_cpu_secs = 0.0;
            self.over_budget_fixed_secs = 0.0;
            self.over_budget_sampling_secs = 0.0;
        }

        let target = budget.cpu * HEADROOM;
        let controllable_fixed = fixed.min(target * MAX_FIXED_BUDGET_SHARE);
        let chargeable = observed
            .period
            .mul_f64((controllable_fixed + sampling).max(0.0))
            .min(observed.cpu);
        let allowed = observed.period.mul_f64(budget.cpu);
        self.owed = (self.owed + chargeable)
            .saturating_sub(allowed)
            .min(budget.period.mul_f64(budget.cpu) * MOST_OWED);

        if cost.is_zero() || observed.raised == 0 {
            return self.share;
        }

        let owed = self.owed.as_secs_f64() / budget.period.as_secs_f64();
        let room = target - controllable_fixed - owed;
        let raised = observed.raised as f64 / seconds;

        let fewest = (FEWEST_KEPT_A_SECOND / raised).clamp(FEWEST_SHARE, 1.0);
        self.share = (room / (cost.as_secs_f64() * raised)).clamp(fewest, 1.0);
        self.share
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUDGET: Budget = Budget::PRODUCTION;

    struct Recorder {
        fixed: f64,
        cost: f64,
    }

    impl Recorder {
        fn run(&self, model: &mut Model, raised: u64, share: f64) -> (Observation, f64) {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss,
                reason = "an expected count of samples"
            )]
            let kept = (raised as f64 * share).round() as u64;
            #[expect(clippy::cast_precision_loss, reason = "a count of samples")]
            let processing = self.cost * kept as f64;
            let observed = Observation {
                period: Duration::from_secs(1),
                cpu: Duration::from_secs_f64(self.fixed + processing),
                processing: Duration::from_secs_f64(processing),
                raised,
                kept,
            };
            let next = model.step(BUDGET, observed);
            (observed, next)
        }
    }

    #[test]
    fn the_share_holds_spending_to_the_budget_from_the_second_period() {
        for (raised, fixed) in [
            (500, 0.002),
            (1_600, 0.002),
            (49 * 32, 0.003),
            (999 * 192, 0.004),
            (9_999 * 64, 0.0),
        ] {
            let recorder = Recorder { fixed, cost: 11e-6 };
            let mut model = Model::new(BUDGET, None, 1);
            let mut share = 1.0;
            let mut spent = Vec::new();
            for _ in 0..10 {
                let (observed, next) = recorder.run(&mut model, raised, share);
                spent.push(observed.cpu.as_secs_f64());
                share = next;
            }

            let affordable = 0.01_f64.mul_add(HEADROOM, -fixed) / 11e-6;
            #[expect(clippy::cast_precision_loss, reason = "a count of samples")]
            let expected = (affordable / raised as f64).min(1.0);
            assert!(
                (share - expected).abs() < 1e-3 * expected,
                "{raised} raised: share {share}, expected {expected}"
            );
            assert!(
                spent[1..].iter().all(|cpu| *cpu <= 0.01 + 1e-9),
                "{raised} raised overspent: {spent:?}"
            );
        }
    }

    #[test]
    fn an_affordable_program_keeps_every_sample() {
        let recorder = Recorder {
            fixed: 0.001,
            cost: 11e-6,
        };
        let mut model = Model::new(BUDGET, None, 1);
        let (_, share) = recorder.run(&mut model, 300, 1.0);
        assert!((share - 1.0).abs() < f64::EPSILON, "share {share}");
    }

    #[test]
    fn overspending_is_paid_back_and_then_forgotten() {
        let recorder = Recorder {
            fixed: 0.002,
            cost: 11e-6,
        };
        let mut model = Model::new(BUDGET, None, 1);
        let (_, first) = recorder.run(&mut model, 10_000, 1.0);
        let steady = 0.01_f64.mul_add(HEADROOM, -0.002) / 11e-6 / 10_000.0;
        assert!(first < steady, "the first share {first} did not pay back");

        let mut share = first;
        for _ in 0..MOST_OWED * 4 {
            share = recorder.run(&mut model, 10_000, share).1;
        }
        assert!((share - steady).abs() < 1e-3 * steady, "share {share}");
    }

    #[test]
    fn high_fixed_overhead_does_not_crush_sampling_to_the_floor() {
        for fixed in [0.02, 0.20] {
            let recorder = Recorder { fixed, cost: 11e-6 };
            let mut model = Model::new(BUDGET, Some(999), 1);
            let mut share = model.share();
            for _ in 0..8 {
                share = recorder.run(&mut model, 1_000, share).1;
            }
            let expected_room = BUDGET.cpu * HEADROOM * (1.0 - MAX_FIXED_BUDGET_SHARE);
            let expected_kept = expected_room / 11e-6;
            let kept = share * 1_000.0;
            assert!(
                kept > 300.0,
                "fixed {fixed}: expected bounded sampling (~{expected_kept:.0}/s), not 10/s floor; got {kept:.1}/s"
            );
            assert!(
                (kept - expected_kept).abs() < 1e-2 * expected_kept,
                "fixed {fixed}: kept {kept:.1}/s, expected {expected_kept:.1}/s"
            );

            // A huge burst of raised samples is still paced cleanly to the
            // sampling allowance and respects FEWEST_SHARE at extreme rates.
            let (_, share) = recorder.run(&mut model, 100_000, share);
            assert!(
                share * 100_000.0 * 11e-6 <= BUDGET.cpu,
                "sampling cost exceeded budget under burst: share {share}"
            );
            let (_, share) = recorder.run(&mut model, 1 << 30, share);
            assert!((share - FEWEST_SHARE).abs() < f64::EPSILON, "share {share}");
        }
    }

    #[test]
    fn sampling_overspend_under_high_fixed_overhead_pays_back_and_recovers() {
        let recorder = Recorder {
            fixed: 0.20,
            cost: 11e-6,
        };
        let mut model = Model::new(BUDGET, None, 1);
        let (_, first) = recorder.run(&mut model, 10_000, 1.0);
        // The initial 11% sampling spike exceeds budget and cuts to the floor
        // to pay back sampling debt.
        assert!(
            (first * 10_000.0 / FEWEST_KEPT_A_SECOND - 1.0).abs() < 1e-6,
            "first share {first}"
        );

        let mut share = first;
        for _ in 0..MOST_OWED * 4 {
            share = recorder.run(&mut model, 10_000, share).1;
        }
        let expected_kept = BUDGET.cpu * HEADROOM * (1.0 - MAX_FIXED_BUDGET_SHARE) / 11e-6;
        let kept = share * 10_000.0;
        assert!(
            (kept - expected_kept).abs() < 1e-2 * expected_kept,
            "recovered kept {kept:.1}/s, expected {expected_kept:.1}/s"
        );
    }

    #[test]
    fn expensive_samples_still_keep_ten_samples_a_second() {
        let recorder = Recorder {
            fixed: 0.0,
            cost: 1e-3,
        };
        let mut model = Model::new(BUDGET, None, 1);
        let (_, share) = recorder.run(&mut model, 10_000, 1.0);
        assert!(
            (share * 10_000.0 / FEWEST_KEPT_A_SECOND - 1.0).abs() < 1e-6,
            "share {share}"
        );
        let (_, share) = recorder.run(&mut model, 1 << 30, share);
        assert!((share - FEWEST_SHARE).abs() < f64::EPSILON, "share {share}");
    }

    #[test]
    fn over_budget_warning_requires_sustained_overspend_and_is_rate_limited() {
        let over = Recorder {
            fixed: 0.20,
            cost: 11e-6,
        };
        let under = Recorder {
            fixed: 0.001,
            cost: 11e-6,
        };
        let mut model = Model::new(BUDGET, Some(400), 1);
        let mut share = model.share();

        // Short spike below OVER_BUDGET_SUSTAINED must not warn.
        for _ in 0..4 {
            share = over.run(&mut model, 400, share).1;
            assert_eq!(model.take_over_budget_warning(), None);
        }
        // Returning under budget resets the sustained timer.
        share = under.run(&mut model, 400, share).1;
        assert_eq!(model.take_over_budget_warning(), None);

        // Five consecutive over-budget seconds trigger one clear warning.
        for _ in 0..4 {
            share = over.run(&mut model, 400, share).1;
            assert_eq!(model.take_over_budget_warning(), None);
        }
        share = over.run(&mut model, 400, share).1;
        let warning = model
            .take_over_budget_warning()
            .expect("warning after 5 consecutive over-budget seconds");
        assert_eq!(warning.sustained, OVER_BUDGET_SUSTAINED);
        assert!(warning.used > BUDGET.cpu);
        assert!(warning.fixed >= 0.19);
        assert!(warning.sampling <= BUDGET.cpu);
        let message = warning.to_string();
        assert!(
            message.starts_with(OVER_BUDGET_WARNING_PREFIX),
            "unexpected warning message: {message}"
        );
        assert!(message.contains("fixed 20.00%"), "message: {message}");

        // Cooldown suppresses repeated warnings even while staying over budget
        // or flapping under/over budget.
        for second in 1..60 {
            if second == 20 {
                share = under.run(&mut model, 400, share).1;
            } else {
                share = over.run(&mut model, 400, share).1;
            }
            assert_eq!(
                model.take_over_budget_warning(),
                None,
                "unexpected warning during cooldown at second {second}"
            );
        }

        // After OVER_BUDGET_WARN_INTERVAL elapses, another sustained warning fires.
        let _ = over.run(&mut model, 400, share);
        let again = model
            .take_over_budget_warning()
            .expect("warning after cooldown elapsed");
        assert!(again.sustained >= OVER_BUDGET_SUSTAINED);
    }

    #[test]
    fn over_budget_warning_reports_window_average_not_final_second_spike() {
        let steady = Recorder {
            fixed: 0.20,
            cost: 11e-6,
        };
        let spike = Recorder {
            fixed: 0.55,
            cost: 11e-6,
        };
        let mut model = Model::new(BUDGET, Some(400), 1);
        let mut share = model.share();

        // 4 steady seconds at 20% + 1 spike second at 55% -> 5 s average fixed = 27%, not 55%.
        for _ in 0..4 {
            share = steady.run(&mut model, 400, share).1;
        }
        share = spike.run(&mut model, 400, share).1;
        let first = model.take_over_budget_warning().expect("warning after 5 s");
        assert_eq!(first.sustained, Duration::from_secs(5));
        assert!(
            (first.fixed - 0.27).abs() < 0.005,
            "expected ~27% window average fixed CPU, got {:.4}",
            first.fixed
        );

        // Continue 59 more steady seconds at 20%, then 1 spike second at 55% (65 s total).
        for _ in 0..59 {
            share = steady.run(&mut model, 400, share).1;
            assert_eq!(model.take_over_budget_warning(), None);
        }
        let _ = spike.run(&mut model, 400, share);
        let second = model
            .take_over_budget_warning()
            .expect("warning after 65 s");
        assert_eq!(second.sustained, Duration::from_secs(65));
        let expected_fixed = 2.0_f64.mul_add(0.55, 63.0 * 0.20) / 65.0;
        assert!(
            (second.fixed - expected_fixed).abs() < 0.005,
            "expected ~{:.2}% window average fixed CPU, got {:.2}%",
            expected_fixed * 100.0,
            second.fixed * 100.0
        );
    }

    #[test]
    fn a_cost_is_learned_only_from_enough_kept_samples() {
        let mut model = Model::new(BUDGET, None, 1);
        let few = Observation {
            period: BUDGET.period,
            cpu: Duration::from_millis(5),
            processing: Duration::from_millis(4),
            raised: FEWEST_COSTED - 1,
            kept: FEWEST_COSTED - 1,
        };
        model.step(BUDGET, few);
        assert_eq!(model.cost(), None);

        let enough = Observation {
            raised: FEWEST_COSTED,
            kept: FEWEST_COSTED,
            ..few
        };
        model.step(BUDGET, enough);
        assert_eq!(model.cost(), Some(Duration::from_millis(4) / 64));
    }

    #[test]
    fn the_first_period_fits_the_budget_with_every_cpu_busy() {
        let model = Model::new(BUDGET, Some(9_999), 32);
        let worst = model.share() * 9_999.0 * 32.0 * UNFILTERED_SAMPLE_COST.as_secs_f64();
        assert!(
            BUDGET.cpu.mul_add(-HEADROOM, worst).abs() < 1e-9,
            "the first share {} costs {worst}",
            model.share()
        );
        assert!((Model::new(BUDGET, Some(49), 4).share() - 1.0).abs() < f64::EPSILON);
        assert!((Model::new(BUDGET, None, 32).share() - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn without_a_filter_the_rate_fits_every_cpu_busy_at_once() {
        let rate = unfiltered_rate(BUDGET, 32);
        let worst = f64::from(rate) * 32.0 * UNFILTERED_SAMPLE_COST.as_secs_f64();
        assert!(worst <= BUDGET.cpu, "{rate} Hz on 32 CPUs costs {worst}");
        assert!(
            f64::from(rate + 1) * 32.0 * UNFILTERED_SAMPLE_COST.as_secs_f64() > BUDGET.cpu * 0.9
        );
        assert_eq!(unfiltered_rate(BUDGET, 100_000), 1);
    }
}
