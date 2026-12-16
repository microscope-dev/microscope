use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use microscope_engine::profiler::{Cuts, Profile, RecordOptions, Save, Watch};

#[derive(Default)]
pub struct Profiling {
    recording: Option<SessionRecording>,
    recorded: Option<Profile>,
}

struct SessionRecording {
    stop: Arc<AtomicBool>,
    trigger: Arc<AtomicBool>,
    saved: std::sync::mpsc::Receiver<Profile>,
    thread: std::thread::JoinHandle<Result<Profile, String>>,
}

impl SessionRecording {
    fn so_far(&self) -> Option<Profile> {
        self.trigger.store(true, Ordering::Relaxed);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);

        while std::time::Instant::now() < deadline && !self.thread.is_finished() {
            if let Ok(profile) = self.saved.recv_timeout(Duration::from_millis(10)) {
                return Some(profile);
            }
        }

        None
    }
}

impl Profiling {
    fn settle(&mut self) -> Result<()> {
        if self
            .recording
            .as_ref()
            .is_some_and(|recording| recording.thread.is_finished())
        {
            self.end()?;
        }

        Ok(())
    }

    fn end(&mut self) -> Result<()> {
        if let Some(recording) = self.recording.take() {
            recording.stop.store(true, Ordering::Relaxed);
            let profile = recording
                .thread
                .join()
                .map_err(|_| anyhow::anyhow!("the profiler panicked"))?
                .map_err(|error| anyhow::anyhow!("profiling failed: {error}"))?;
            self.recorded = Some(profile);
        }

        Ok(())
    }
}

impl super::super::CommandSession {
    pub(crate) async fn profile(&self, arguments: &[&str]) -> Result<String> {
        let live = if arguments.first() == Some(&"start") {
            self.live_process().await
        } else {
            None
        };

        self.profiling
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .command(arguments, live)
    }
}

impl Profiling {
    fn command(
        &mut self,
        arguments: &[&str],
        live: Option<microscope_engine::ProcessId>,
    ) -> Result<String> {
        self.settle()?;

        match arguments {
            ["start", window @ ..] if window.len() <= 1 => {
                anyhow::ensure!(
                    self.recording.is_none(),
                    "already profiling; `profile stop` ends it"
                );

                let Some(pid) = live else {
                    anyhow::bail!("no program is running to profile");
                };

                let pid = u32::try_from(pid.get()).context("the program's process id")?;

                let mut options = RecordOptions::default();
                let note: String = options
                    .resolve()?
                    .into_iter()
                    .flat_map(|note| [note.to_string(), "\n".to_owned()])
                    .collect();
                if let [seconds] = window {
                    let seconds: f64 = seconds.parse().context("a window in seconds")?;
                    options.cuts = Cuts::Window(
                        Duration::try_from_secs_f64(seconds).context("a window in seconds")?,
                    );
                }

                self.recording = Some(start_recording(pid, options)?);
                self.recorded = None;

                Ok(format!(
                    "{note}Profiling process {pid}{}.\n",
                    window
                        .first()
                        .map(|seconds| format!(", keeping the last {seconds} s"))
                        .unwrap_or_default()
                ))
            }
            ["stop"] => {
                anyhow::ensure!(
                    self.recording.is_some() || self.recorded.is_some(),
                    "not profiling; `profile start` begins"
                );

                self.end()?;
                let samples = self.recorded.as_ref().map_or(0, Profile::samples);
                Ok(format!("Profiled {samples} samples.\n"))
            }
            ["save", file] => {
                let profile = self.recording.as_ref().and_then(SessionRecording::so_far);
                self.settle()?;
                let Some(profile) = profile.or_else(|| self.recorded.clone()) else {
                    anyhow::bail!("nothing has been profiled; `profile start` begins");
                };

                profile
                    .write(std::path::Path::new(file))
                    .with_context(|| format!("writing {file}"))?;

                Ok(format!("Saved {} samples to {file}.\n", profile.samples()))
            }
            _ => anyhow::bail!("usage: profile start|stop|save [window-seconds|file]"),
        }
    }
}

fn start_recording(pid: u32, options: RecordOptions) -> Result<SessionRecording> {
    let stop = Arc::new(AtomicBool::new(false));
    let trigger = Arc::new(AtomicBool::new(false));
    let (send, saved) = std::sync::mpsc::channel();
    let (started, begun) = std::sync::mpsc::channel();

    let thread = std::thread::spawn({
        let (stop, trigger) = (Arc::clone(&stop), Arc::clone(&trigger));
        move || {
            let mut save = |profile| {
                let _ = send.send(profile);
            };

            microscope_engine::profiler::record_attached(
                pid,
                &options,
                &mut Watch {
                    every: Duration::MAX,
                    publish: &mut |_| {
                        let _ = started.send(());
                    },
                    stop: &stop,
                    save: Some(Save {
                        trigger: &trigger,
                        to: &mut save,
                    }),
                },
            )
            .map(|attachment| attachment.profile)
            .map_err(|error| error.to_string())
        }
    });

    if begun.recv().is_err() {
        let error = match thread.join() {
            Ok(Err(error)) => error,
            _ => "the profiler ended before it began".to_owned(),
        };
        anyhow::bail!("profiling failed: {error}");
    }

    Ok(SessionRecording {
        stop,
        trigger,
        saved,
        thread,
    })
}
