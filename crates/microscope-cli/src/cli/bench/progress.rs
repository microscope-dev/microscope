//! Animated TTY progress reporter on `stderr` for `microscope bench`.
//!
//! Uses a lightweight 80ms background ticker thread so the spinner animates
//! smoothly even while a slow child process or follow-up profile is running.
//! Automatically stays silent when `stderr` is not a TTY or in `--json` mode.

use std::io::{IsTerminal as _, Write as _};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::present::terminal::{ColorChoice, Renderer, Role};

use super::report::fmt_ns;
use super::stats::PairOrder;

const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
const TICK_INTERVAL: Duration = Duration::from_millis(80);
const BAR_WIDTH: usize = 20;

#[derive(Clone)]
enum Phase {
    Idle,
    Calibrating {
        builds: usize,
        work: u64,
        target_ns: u64,
    },
    Warmup {
        round: u32,
        total: u32,
    },
    Pairs {
        done: usize,
        total: usize,
        order: PairOrder,
        running_median_pct: Option<f64>,
    },
    Profiling {
        label: String,
    },
}

struct SharedState {
    phase: Phase,
    title: String,
    prefix: Option<String>,
    started: Instant,
    phase_started: Instant,
    stopped: bool,
}

/// Live animated single-line progress bar on `stderr`.
pub struct Progress {
    active: bool,
    color: bool,
    state: Arc<(Mutex<SharedState>, Condvar)>,
    ticker: Option<JoinHandle<()>>,
}

impl Progress {
    /// Builds a compact progress title from baseline and candidate display names.
    #[must_use]
    pub fn short_title<'a>(
        baseline: &str,
        candidates: impl IntoIterator<Item = &'a str>,
    ) -> String {
        let shorten = |raw: &str| -> String {
            let base = std::path::Path::new(raw)
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(raw);
            if base.chars().count() > 24 {
                let truncated: String = base.chars().take(21).collect();
                format!("{truncated}...")
            } else {
                base.to_owned()
            }
        };
        let cands: Vec<String> = candidates.into_iter().map(shorten).collect();
        format!("{} vs {}", shorten(baseline), cands.join(", "))
    }

    #[must_use]
    pub fn detect(quiet: bool, color: Option<ColorChoice>, title: impl Into<String>) -> Self {
        let is_tty = std::io::stderr().is_terminal();
        let active = !quiet && is_tty;
        let use_color = match color.unwrap_or_default() {
            ColorChoice::Always => true,
            ColorChoice::Never => false,
            ColorChoice::Auto => is_tty && std::env::var_os("NO_COLOR").is_none(),
        };
        let now = Instant::now();
        let state = Arc::new((
            Mutex::new(SharedState {
                phase: Phase::Idle,
                title: title.into(),
                prefix: None,
                started: now,
                phase_started: now,
                stopped: !active,
            }),
            Condvar::new(),
        ));

        let ticker = if active {
            let shared = Arc::clone(&state);
            Some(std::thread::spawn(move || run_ticker(&shared, use_color)))
        } else {
            None
        };

        Self {
            active,
            color: use_color,
            state,
            ticker,
        }
    }

    /// Sets an optional prefix (such as `[2/4 n=400000]`) for parameter sweeps.
    pub fn set_prefix(&self, prefix: Option<String>) {
        if !self.active {
            return;
        }
        let (lock, cvar) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            guard.prefix = prefix;
            guard.started = Instant::now();
            guard.phase_started = Instant::now();
            cvar.notify_one();
        }
    }

    pub fn calibrating(&self, builds: usize, work: u64, target_ns: u64) {
        self.set_phase(Phase::Calibrating {
            builds,
            work,
            target_ns,
        });
    }

    pub fn warmup(&self, round: u32, total: u32) {
        self.set_phase(Phase::Warmup { round, total });
    }

    pub fn pair(
        &self,
        done: usize,
        total: usize,
        order: PairOrder,
        running_median_pct: Option<f64>,
    ) {
        if !self.active {
            return;
        }
        let (lock, cvar) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            if !matches!(guard.phase, Phase::Pairs { .. }) {
                guard.phase_started = Instant::now();
            }
            guard.phase = Phase::Pairs {
                done,
                total,
                order,
                running_median_pct,
            };
            cvar.notify_one();
        }
    }

    pub fn profiling(&self, label: &str) {
        self.set_phase(Phase::Profiling {
            label: label.to_owned(),
        });
    }

    /// Prints a permanent completed summary line (e.g. a finished `-L` sweep
    /// case) above the active progress bar.
    pub fn emit_completed_line(&self, line: &str) {
        if !self.active {
            return;
        }
        let (lock, cvar) = &*self.state;
        if let Ok(_guard) = lock.lock() {
            let mut err = std::io::stderr().lock();
            let _ = writeln!(err, "\r\x1b[2K{line}");
            let _ = err.flush();
            cvar.notify_one();
        }
    }

    fn set_phase(&self, phase: Phase) {
        if !self.active {
            return;
        }
        let (lock, cvar) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            guard.phase = phase;
            guard.phase_started = Instant::now();
            cvar.notify_one();
        }
    }

    #[must_use]
    pub const fn renderer(&self) -> Renderer<'static> {
        Renderer::new(self.color)
    }

    pub fn finish(&mut self) {
        if !self.active {
            return;
        }
        {
            let (lock, cvar) = &*self.state;
            if let Ok(mut guard) = lock.lock() {
                guard.stopped = true;
                cvar.notify_all();
            }
        }
        if let Some(handle) = self.ticker.take() {
            let _ = handle.join();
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

fn run_ticker(shared: &Arc<(Mutex<SharedState>, Condvar)>, use_color: bool) {
    let renderer = Renderer::new(use_color);
    let mut frame = 0usize;
    let (lock, cvar) = &**shared;
    let Ok(mut guard) = lock.lock() else {
        return;
    };
    loop {
        if guard.stopped {
            break;
        }
        if !matches!(guard.phase, Phase::Idle) {
            let spin = SPINNER.get(frame % SPINNER.len()).copied().unwrap_or('⠋');
            let line = format_progress_line(&guard, spin, &renderer);
            drop(guard);
            {
                let mut err = std::io::stderr().lock();
                let _ = write!(err, "\r\x1b[2K{line}");
                let _ = err.flush();
            }
            frame = frame.wrapping_add(1);
            let Ok(reacquired) = lock.lock() else {
                return;
            };
            guard = reacquired;
            if guard.stopped {
                break;
            }
        }
        let Ok((next_guard, _)) = cvar.wait_timeout(guard, TICK_INTERVAL) else {
            return;
        };
        guard = next_guard;
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "formats animated spinner, progress bar, running median, speedup ratio, and ETA per phase"
)]
fn format_progress_line(state: &SharedState, spin: char, renderer: &Renderer<'_>) -> String {
    let spinner = renderer.paint(Role::Command, spin.to_string());
    let prefix = state.prefix.as_deref().map_or_else(String::new, |p| {
        format!("{} ", renderer.paint(Role::Metadata, format!("[{p}]")))
    });
    let elapsed_s = state.phase_started.elapsed().as_secs_f64();

    match &state.phase {
        Phase::Idle => String::new(),
        Phase::Calibrating {
            builds,
            work,
            target_ns,
        } => {
            #[expect(clippy::cast_precision_loss, reason = "display nanoseconds")]
            let target = fmt_ns(*target_ns as f64);
            format!(
                "{spinner} {prefix}Calibrating {builds} builds (work={work}, target >= {target})  {}",
                renderer.paint(Role::Muted, format!("{elapsed_s:.1}s"))
            )
        }
        Phase::Warmup { round, total } => {
            let label = if state.title.is_empty() {
                String::new()
            } else {
                format!("  {}", renderer.paint(Role::Name, &state.title))
            };
            format!(
                "{spinner} {prefix}Warmup {round}/{total}{label}  {}",
                renderer.paint(Role::Muted, format!("{elapsed_s:.1}s"))
            )
        }
        Phase::Pairs {
            done,
            total,
            order,
            running_median_pct,
        } => {
            let frac = if *total == 0 {
                0.0
            } else {
                #[expect(clippy::cast_precision_loss, reason = "progress ratio")]
                let r = *done as f64 / *total as f64;
                r.clamp(0.0, 1.0)
            };
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss,
                reason = "bounded bar cells"
            )]
            let filled = (frac * BAR_WIDTH as f64).round() as usize;
            let bar_filled = "━".repeat(filled.min(BAR_WIDTH));
            let bar_empty = "░".repeat(BAR_WIDTH.saturating_sub(filled));
            let bar = format!(
                "{}{}",
                renderer.paint(Role::Command, bar_filled),
                renderer.paint(Role::Muted, bar_empty)
            );
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "bounded percentage 0..=100"
            )]
            let pct_done = (frac * 100.0).round() as usize;
            let order_tag = match order {
                PairOrder::AB => "AB",
                PairOrder::BA => "BA",
            };
            let title = if state.title.is_empty() {
                "Bench".to_owned()
            } else {
                format!("Bench {}", renderer.paint(Role::Name, &state.title))
            };
            let median_str = running_median_pct.map_or_else(String::new, |m| {
                let role = if m < -0.5 {
                    Role::Success
                } else if m > 0.5 {
                    Role::Error
                } else {
                    Role::Metadata
                };
                let ratio = super::export::format_speedup_short(m);
                let text = if ratio.is_empty() {
                    format!("{m:+.1}%")
                } else {
                    format!("{m:+.1}% ({ratio})")
                };
                format!("  median {}", renderer.paint(role, text))
            });
            let eta = if *done > 0 && *done < *total {
                let elapsed = state.phase_started.elapsed().as_secs_f64();
                #[expect(clippy::cast_precision_loss, reason = "ETA display seconds")]
                let rem = elapsed * (*total - *done) as f64 / *done as f64;
                let eta_text = if rem >= 60.0 {
                    format!("ETA {:.0}m{:.0}s", (rem / 60.0).floor(), rem % 60.0)
                } else {
                    format!("ETA {rem:.1}s")
                };
                format!("  {}", renderer.paint(Role::Muted, eta_text))
            } else {
                String::new()
            };
            format!(
                "{spinner} {prefix}{title}  {bar}  {done}/{total} ({pct_done}%) [{order_tag}]{median_str}{eta}"
            )
        }
        Phase::Profiling { label } => {
            format!(
                "{spinner} {prefix}Profiling {}  {}",
                renderer.paint(Role::Name, label),
                renderer.paint(Role::Muted, format!("{elapsed_s:.1}s"))
            )
        }
    }
}
