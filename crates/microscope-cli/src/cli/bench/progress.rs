//! Live single-line TTY progress reporter on `stderr` for `microscope bench`.

use std::io::{IsTerminal as _, Write as _};
use std::time::{Duration, Instant};

use super::report::fmt_ns;
use super::stats::PairOrder;

/// Streams compact progress updates to `stderr` when attached to an interactive
/// terminal (never emits anything when piped or in `--json` stdout mode).
pub struct Progress {
    active: bool,
    started: Instant,
    last_draw: Option<Instant>,
}

impl Progress {
    #[must_use]
    pub fn detect(quiet: bool) -> Self {
        Self {
            active: !quiet && std::io::stderr().is_terminal(),
            started: Instant::now(),
            last_draw: None,
        }
    }

    fn write_line(&mut self, line: &str, force: bool) {
        if !self.active {
            return;
        }
        let now = Instant::now();
        if !force
            && self
                .last_draw
                .is_some_and(|prev| now.duration_since(prev) < Duration::from_millis(60))
        {
            return;
        }
        self.last_draw = Some(now);
        let mut err = std::io::stderr().lock();
        let _ = write!(err, "\r\x1b[2K{line}");
        let _ = err.flush();
    }

    pub fn calibrating(&mut self, builds: usize, work: u64, target_ns: u64) {
        #[expect(clippy::cast_precision_loss, reason = "display nanoseconds")]
        let target = fmt_ns(target_ns as f64);
        self.write_line(
            &format!(
                "microscope bench: calibrating {builds} builds (work={work}, target >= {target})..."
            ),
            true,
        );
    }

    pub fn warmup(&mut self, round: u32, total: u32) {
        self.write_line(
            &format!("microscope bench: warmup {round}/{total}..."),
            true,
        );
    }

    pub fn pair(
        &mut self,
        done: usize,
        total: usize,
        order: PairOrder,
        running_median_pct: Option<f64>,
    ) {
        let order_str = match order {
            PairOrder::AB => "AB",
            PairOrder::BA => "BA",
        };
        let eta = if done > 0 && done < total {
            let elapsed = self.started.elapsed().as_secs_f64();
            #[expect(clippy::cast_precision_loss, reason = "ETA display seconds")]
            let rem = elapsed * (total - done) as f64 / done as f64;
            if rem >= 60.0 {
                format!("  ETA {:.0}m{:.0}s", (rem / 60.0).floor(), rem % 60.0)
            } else {
                format!("  ETA {rem:.1}s")
            }
        } else {
            String::new()
        };
        let median_str =
            running_median_pct.map_or_else(String::new, |m| format!("  running median {m:+.2}%"));
        self.write_line(
            &format!("microscope bench: pair {done}/{total} [{order_str}]{median_str}{eta}"),
            done == total,
        );
    }

    pub fn profiling(&mut self, label: &str) {
        self.write_line(
            &format!("microscope bench: recording follow-up profile for {label}..."),
            true,
        );
    }

    pub fn finish(&mut self) {
        if !self.active {
            return;
        }
        let mut err = std::io::stderr().lock();
        let _ = write!(err, "\r\x1b[2K");
        let _ = err.flush();
        self.active = false;
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.finish();
    }
}
