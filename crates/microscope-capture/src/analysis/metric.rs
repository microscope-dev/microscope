//! Pure profile metric scaling (`time`, `cycles`, `instructions`) over
//! [`CallTree`] and [`Costs`].

use std::borrow::Cow;

use super::{CallTree, Costs, Source};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    Time,
    Cycles,
    Instructions,
}

#[derive(Debug, Clone)]
pub struct MetricScale<'a> {
    pub unit: Cow<'a, str>,
    pub numerator: u128,
    pub denominator: u128,
}

impl<'a> MetricScale<'a> {
    pub fn resolve(
        native: Cow<'a, str>,
        source: Source,
        requested: Option<Metric>,
        denominator: u64,
        pmu_cycles: Option<u64>,
        pmu_instructions: Option<u64>,
    ) -> Result<Self, String> {
        let Some(metric) = requested else {
            return Ok(Self {
                unit: native,
                numerator: 1,
                denominator: 1,
            });
        };
        if source == Source::Waits {
            if metric != Metric::Time {
                let name = match metric {
                    Metric::Time => "time",
                    Metric::Cycles => "cycles",
                    Metric::Instructions => "instructions",
                };
                return Err(format!("--metric {name} cannot be used with --waits"));
            }
            return Ok(Self {
                unit: Cow::Borrowed("nanoseconds"),
                numerator: 1,
                denominator: 1,
            });
        }
        match metric {
            Metric::Time => {
                if native == "nanoseconds" {
                    Ok(Self {
                        unit: Cow::Borrowed("nanoseconds"),
                        numerator: 1,
                        denominator: 1,
                    })
                } else {
                    Err(format!(
                        "--metric time requires a time-weighted profile (this profile was recorded in {native})"
                    ))
                }
            }
            Metric::Cycles => {
                if native == "cycles" {
                    return Ok(Self {
                        unit: Cow::Borrowed("cycles"),
                        numerator: 1,
                        denominator: 1,
                    });
                }
                if native != "nanoseconds" {
                    return Err(format!(
                        "--metric cycles requires a cycles or cpu-clock profile (this profile was recorded in {native})"
                    ));
                }
                let pmu = pmu_cycles.filter(|&c| c > 0).ok_or_else(|| {
                    "--metric cycles requires hardware cycle counters (no recorded PMU cycles in profile)".to_owned()
                })?;
                Ok(Self {
                    unit: Cow::Borrowed("cycles"),
                    numerator: u128::from(pmu),
                    denominator: u128::from(denominator),
                })
            }
            Metric::Instructions => {
                if native == "instructions" {
                    return Ok(Self {
                        unit: Cow::Borrowed("instructions"),
                        numerator: 1,
                        denominator: 1,
                    });
                }
                if native != "nanoseconds" {
                    return Err(format!(
                        "--metric instructions requires an instructions or cpu-clock profile (this profile was recorded in {native})"
                    ));
                }
                let pmu = pmu_instructions.filter(|&c| c > 0).ok_or_else(|| {
                    "--metric instructions requires hardware instruction counters (no recorded PMU instructions in profile)".to_owned()
                })?;
                Ok(Self {
                    unit: Cow::Borrowed("instructions"),
                    numerator: u128::from(pmu),
                    denominator: u128::from(denominator),
                })
            }
        }
    }

    #[must_use]
    pub const fn is_identity(&self) -> bool {
        self.numerator == self.denominator
    }

    #[must_use]
    pub fn scale(&self, value: u64) -> u64 {
        if self.is_identity() {
            return value;
        }
        if value == 0 || self.denominator == 0 {
            return 0;
        }
        let scaled = (u128::from(value)
            .saturating_mul(self.numerator)
            .saturating_add(self.denominator / 2))
            / self.denominator;
        u64::try_from(scaled).unwrap_or(u64::MAX)
    }

    pub fn scale_costs(&self, costs: &mut Costs) {
        if self.is_identity() {
            return;
        }
        costs.weight = self.scale(costs.weight);
        for row in &mut costs.rows {
            row.own = self.scale(row.own);
            row.total = self.scale(row.total);
        }
    }

    pub fn scale_tree(&self, tree: &mut CallTree) {
        if self.is_identity() {
            return;
        }
        tree.weight = self.scale(tree.weight);
        for own in &mut tree.own {
            *own = self.scale(*own);
        }
        for total in &mut tree.total {
            *total = self.scale(*total);
        }
    }
}
