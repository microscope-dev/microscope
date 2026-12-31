//! Targets opened in the browser UI: a debugger session (from `debug --web`),
//! one or two `.usprof` captures, or a local `microscope run`.

use std::ffi::OsString;
use std::io::Read as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use microscope_engine::object::OBJECT_MAGIC;
use microscope_engine::symbols::{SniffedObjectKind, sniff_object_kind};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Nothing yet: the page chooses what to debug.
    Launcher,
    Launch(Launch),
    Attach(u64),
    Core {
        core: PathBuf,
        executable: Option<PathBuf>,
    },
    /// One capture, or a baseline and a capture to compare with it.
    Captures(Vec<PathBuf>),
    Run {
        directory: PathBuf,
        dashboard: Option<serde_json::Value>,
    },
    /// A saved `microscope bench` report (single comparison or `-L` sweep).
    Bench {
        report_path: PathBuf,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub program: PathBuf,
    pub arguments: Vec<OsString>,
    pub cwd: Option<PathBuf>,
    pub environment: Vec<(OsString, OsString)>,
    pub stop_at_entry: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Kind {
    Program,
    Core,
    Capture,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct TargetError(String);

impl Target {
    pub fn bench(path: &Path) -> Result<Self, TargetError> {
        let resolved = if path.is_dir() {
            let inside = path.join("bench.json");
            if !inside.is_file() {
                return Err(TargetError(format!(
                    "directory {} does not contain a bench.json report",
                    path.display()
                )));
            }
            inside
        } else {
            path.to_path_buf()
        };
        let report_path = resolved
            .canonicalize()
            .map_err(|e| TargetError(format!("{}: {e}", resolved.display())))?;
        // Validate that the file parses as a valid bench report or sweep.
        crate::cli::bench::show::load_artifact(&report_path)
            .map_err(|e| TargetError(format!("{e:#}")))?;
        Ok(Self::Bench { report_path })
    }

    pub fn run(run: &Path, dashboard: Option<PathBuf>) -> Result<Self, TargetError> {
        let directory = run
            .canonicalize()
            .map_err(|e| TargetError(format!("{}: {e}", run.display())))?;
        crate::telemetry_cli::target_for_run_dir(directory.clone())
            .map_err(|e| TargetError(e.to_string()))?;
        let dashboard = dashboard
            .map(|path| {
                let bytes = std::fs::read(&path)
                    .map_err(|e| TargetError(format!("{}: {e}", path.display())))?;
                let board: serde_json::Value = serde_json::from_slice(&bytes)
                    .map_err(|e| TargetError(format!("{}: {e}", path.display())))?;
                if !board.is_object() {
                    return Err(TargetError("--dashboard needs a JSON object".to_owned()));
                }
                Ok(board)
            })
            .transpose()?;
        Ok(Self::Run {
            directory,
            dashboard,
        })
    }

    /// Validates one or two `.usprof` captures for `microscope web` or `record --web`.
    pub fn captures(base: Option<PathBuf>, paths: Vec<PathBuf>) -> Result<Self, TargetError> {
        let mut ordered = Vec::with_capacity(usize::from(base.is_some()) + paths.len());
        if let Some(base) = base {
            ordered.push(base);
        }
        ordered.extend(paths);
        if ordered.is_empty() {
            return Err(TargetError(
                "expected at least one .usprof capture".to_owned(),
            ));
        }
        if ordered.len() > 2 {
            return Err(TargetError(format!(
                "microscope web compares two captures at most, and was given {}",
                ordered.len()
            )));
        }
        for path in &ordered {
            match kind(path)? {
                Kind::Capture => {}
                Kind::Program => {
                    return Err(TargetError(format!(
                        "{} is a program, not a .usprof capture; `microscope web` views captures and runs — use `microscope debug --web {}` to debug it in the browser, or `microscope run --web -- {}` to observe it",
                        path.display(),
                        path.display(),
                        path.display(),
                    )));
                }
                Kind::Core => {
                    return Err(TargetError(format!(
                        "{} is a core dump, not a .usprof capture; use `microscope debug --web --core {}` to inspect it in the browser",
                        path.display(),
                        path.display(),
                    )));
                }
            }
        }
        Ok(Self::Captures(ordered))
    }

    /// Validates a `microscope debug --web` target (launcher, launch, attach, or core dump).
    pub fn debug(
        executable: Option<PathBuf>,
        arguments: Vec<OsString>,
        pid: Option<u64>,
        core: Option<PathBuf>,
        cwd: Option<PathBuf>,
        environment: Vec<(OsString, OsString)>,
        stop_at_entry: bool,
    ) -> Result<Self, TargetError> {
        let launch_only = [
            (cwd.is_some(), "--cwd"),
            (!environment.is_empty(), "--env"),
            (stop_at_entry, "--stop-at-entry"),
        ];
        let refuse_launch_options = |what: &str| match launch_only.iter().find(|(set, _)| *set) {
            Some((_, flag)) => Err(TargetError(format!(
                "{flag} applies to a program microscope launches, not {what}"
            ))),
            None => Ok(()),
        };

        if let Some(core) = core {
            refuse_launch_options("a core dump")?;
            if pid.is_some() {
                return Err(TargetError(
                    "--core cannot be combined with --attach".to_owned(),
                ));
            }
            if kind(&core)? != Kind::Core {
                return Err(TargetError(format!(
                    "{} is not a core dump",
                    core.display()
                )));
            }
            if let Some(exe) = &executable
                && kind(exe)? != Kind::Program
            {
                return Err(TargetError(format!(
                    "{} is not the executable that wrote {}",
                    exe.display(),
                    core.display()
                )));
            }
            return Ok(Self::Core { core, executable });
        }

        if let Some(pid) = pid {
            if pid == 0 {
                return Err(TargetError("-p needs a positive process id".to_owned()));
            }
            refuse_launch_options("a process it attaches to")?;
            if let Some(exe) = executable {
                return Err(TargetError(format!(
                    "-p attaches to a running process, so {} has nothing to do; give one or the other",
                    exe.display()
                )));
            }
            return Ok(Self::Attach(pid));
        }

        let (program, mut args) = if let Some(program) = executable {
            (program, arguments)
        } else {
            let mut iter = arguments.into_iter();
            let Some(first) = iter.next() else {
                refuse_launch_options("the launcher page")?;
                return Ok(Self::Launcher);
            };
            (PathBuf::from(first), iter.collect())
        };
        let program = crate::cli::session::resolve_python_script(program, &mut args)
            .map_err(|error| TargetError(format!("{error:#}")))?;

        if kind(&program)? != Kind::Program {
            return Err(TargetError(format!(
                "{} is not an executable program",
                program.display()
            )));
        }
        Ok(Self::Launch(Launch {
            program,
            arguments: args,
            cwd,
            environment,
            stop_at_entry,
        }))
    }

    /// What the page calls this kind of target.
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Launcher => "launcher",
            Self::Launch(_) => "launch",
            Self::Attach(_) => "attach",
            Self::Core { .. } => "core",
            Self::Captures(_) => "captures",
            Self::Run { .. } => "run",
            Self::Bench { .. } => "bench",
        }
    }

    /// The page to open for this target.
    pub const fn page(&self) -> &'static str {
        match self {
            Self::Launcher => "/app/debug/start",
            Self::Launch(_) | Self::Attach(_) | Self::Core { .. } => "/app/debug/s/local",
            Self::Captures(_) | Self::Run { .. } => "/app/dashboards/local",
            Self::Bench { .. } => "/app/bench",
        }
    }
}

/// Decides by content, not by name, except that a `.usprof` file too short
/// to read as one still counts as a capture so its error says so later.
fn kind(path: &Path) -> Result<Kind, TargetError> {
    let metadata = std::fs::metadata(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => TargetError(format!("{} does not exist", path.display())),
        _ => TargetError(format!("cannot read {}: {error}", path.display())),
    })?;
    if !metadata.is_file() {
        return Err(TargetError(format!(
            "{} is not a file; give a program, a core dump, or a .usprof capture",
            path.display()
        )));
    }

    let mut head = [0_u8; 64];
    let mut file = std::fs::File::open(path)
        .map_err(|error| TargetError(format!("cannot read {}: {error}", path.display())))?;
    let mut read = 0;
    while read < head.len() {
        match file.read(head.get_mut(read..).unwrap_or_default()) {
            Ok(0) => break,
            Ok(count) => read += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => {
                return Err(TargetError(format!(
                    "cannot read {}: {error}",
                    path.display()
                )));
            }
        }
    }
    let head = head.get(..read).unwrap_or_default();

    if head.starts_with(&OBJECT_MAGIC)
        || path
            .extension()
            .is_some_and(|extension| extension == "usprof")
    {
        return Ok(Kind::Capture);
    }

    match sniff_object_kind(head) {
        Some(SniffedObjectKind::CoreDump(_)) => return Ok(Kind::Core),
        Some(SniffedObjectKind::ExecutableOrLibrary(_)) => return Ok(Kind::Program),
        Some(SniffedObjectKind::Truncated(fmt)) => {
            return Err(TargetError(format!(
                "{} is a truncated {fmt} file",
                path.display()
            )));
        }
        None => {}
    }

    if metadata.permissions().mode() & 0o111 != 0 {
        return Ok(Kind::Program);
    }

    Err(TargetError(format!(
        "{} is not a program, a core dump, or a .usprof capture",
        path.display()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Files(PathBuf);

    impl Files {
        fn new(name: &str) -> Self {
            let directory = std::env::temp_dir().join(format!(
                "microscope-web-target-{name}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&directory);
            std::fs::create_dir_all(&directory).expect("create a scratch directory");
            Self(directory)
        }

        fn write(&self, name: &str, bytes: &[u8], mode: u32) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, bytes).expect("write a scratch file");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
                .expect("set its mode");
            path
        }
    }

    impl Drop for Files {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn elf(kind: u16, big_endian: bool) -> Vec<u8> {
        let mut bytes = vec![0_u8; 64];
        bytes[..4].copy_from_slice(b"\x7fELF");
        bytes[4] = 2;
        bytes[5] = if big_endian { 2 } else { 1 };
        let kind = if big_endian {
            kind.to_be_bytes()
        } else {
            kind.to_le_bytes()
        };
        bytes[16..18].copy_from_slice(&kind);
        bytes
    }

    #[test]
    fn every_kind_of_target_is_told_apart_by_its_content() {
        let files = Files::new("kinds");
        // A program need not be executable to be launched by an ELF header, and
        // ET_CORE (4) must not be mistaken for ET_DYN (3) or the reverse.
        let program = files.write("app", &elf(3, false), 0o644);
        let big = files.write("app-be", &elf(2, true), 0o644);
        let core = files.write("core.1234", &elf(4, false), 0o600);
        let big_core = files.write("core.be", &elf(4, true), 0o600);
        let script = files.write("run.sh", b"#!/bin/sh\n", 0o755);
        let mut capture_bytes = OBJECT_MAGIC.to_vec();
        capture_bytes.extend([0; 32]);
        let capture = files.write("trace", &capture_bytes, 0o644);
        let named = files.write("short.usprof", b"", 0o644);

        assert_eq!(
            Target::debug(None, vec![], None, None, None, vec![], false),
            Ok(Target::Launcher)
        );
        assert_eq!(
            Target::debug(None, vec![], Some(1234), None, None, vec![], false),
            Ok(Target::Attach(1234))
        );

        let launched = Target::debug(
            Some(program.clone()),
            vec!["--flag".into(), "x".into()],
            None,
            None,
            Some("/tmp".into()),
            vec![("A".into(), "1".into())],
            true,
        );
        assert_eq!(
            launched,
            Ok(Target::Launch(Launch {
                program: program.clone(),
                arguments: vec!["--flag".into(), "x".into()],
                cwd: Some("/tmp".into()),
                environment: vec![("A".into(), "1".into())],
                stop_at_entry: true,
            }))
        );
        assert!(matches!(
            Target::debug(Some(big), vec![], None, None, None, vec![], false),
            Ok(Target::Launch(_))
        ));
        assert!(matches!(
            Target::debug(None, vec![script.into()], None, None, None, vec![], false),
            Ok(Target::Launch(_))
        ));

        assert_eq!(
            Target::debug(
                Some(program.clone()),
                vec![],
                None,
                Some(core.clone()),
                None,
                vec![],
                false
            ),
            Ok(Target::Core {
                core,
                executable: Some(program),
            })
        );
        assert_eq!(
            Target::debug(
                None,
                vec![],
                None,
                Some(big_core.clone()),
                None,
                vec![],
                false
            ),
            Ok(Target::Core {
                core: big_core,
                executable: None,
            })
        );

        assert_eq!(
            Target::captures(None, vec![capture.clone(), named.clone()]),
            Ok(Target::Captures(vec![capture.clone(), named.clone()]))
        );
        assert_eq!(
            Target::captures(Some(capture.clone()), vec![named.clone()]),
            Ok(Target::Captures(vec![capture.clone(), named]))
        );

        let pages = [
            (Target::Launcher, "/app/debug/start"),
            (Target::Attach(1), "/app/debug/s/local"),
            (Target::Captures(vec![capture]), "/app/dashboards/local"),
        ];
        for (target, page) in pages {
            assert_eq!(target.page(), page);
        }
    }

    #[test]
    fn mistakes_get_errors_that_name_the_problem() {
        let files = Files::new("mistakes");
        let program = files.write("app", &elf(2, false), 0o755);
        let core = files.write("core", &elf(4, false), 0o600);
        let capture = files.write("a.usprof", b"", 0o644);
        let text = files.write("notes.txt", b"hello", 0o644);
        let missing = files.0.join("missing");

        let says = |result: Result<Target, TargetError>, needle: &str| {
            let text = result.expect_err("an error").to_string();
            assert!(text.contains(needle), "{text:?} lacks {needle:?}");
        };

        says(
            Target::captures(None, vec![missing]),
            "missing does not exist",
        );
        says(
            Target::captures(None, vec![files.0.clone()]),
            "is not a file",
        );
        says(
            Target::captures(None, vec![text]),
            "is not a program, a core dump, or a .usprof capture",
        );
        says(
            Target::captures(None, vec![program.clone()]),
            "use `microscope debug --web",
        );
        says(
            Target::captures(None, vec![core.clone()]),
            "use `microscope debug --web --core",
        );
        says(
            Target::captures(
                None,
                vec![capture.clone(), capture.clone(), capture.clone()],
            ),
            "compares two captures at most",
        );
        says(
            Target::debug(
                Some(capture),
                vec![],
                None,
                Some(core.clone()),
                None,
                vec![],
                false,
            ),
            "is not the executable that wrote",
        );
        says(
            Target::debug(None, vec![], Some(0), None, None, vec![], false),
            "positive process id",
        );
        says(
            Target::debug(Some(program), vec![], Some(5), None, None, vec![], false),
            "give one or the other",
        );
        says(
            Target::debug(
                None,
                vec![],
                None,
                Some(core),
                Some("/".into()),
                vec![],
                false,
            ),
            "--cwd applies to a program microscope launches, not a core dump",
        );
        says(
            Target::debug(None, vec![], Some(5), None, None, vec![], true),
            "--stop-at-entry applies",
        );
        says(
            Target::debug(None, vec![], None, None, None, vec![], true),
            "not the launcher page",
        );
    }

    #[test]
    fn macho_executables_fat_binaries_and_cores_are_told_apart() {
        let files = Files::new("macho-kinds");

        // 64-bit little-endian Mach-O executable (MH_MAGIC_64, MH_EXECUTE = 2).
        let mut macho_exec = [0_u8; 32];
        macho_exec[..4].copy_from_slice(&0xfeed_facf_u32.to_le_bytes());
        macho_exec[12..16].copy_from_slice(&2_u32.to_le_bytes());
        let exec_path = files.write("macho_exec", &macho_exec, 0o755);

        // 64-bit little-endian Mach-O core dump (MH_MAGIC_64, MH_CORE = 4).
        let mut macho_core = [0_u8; 32];
        macho_core[..4].copy_from_slice(&0xfeed_facf_u32.to_le_bytes());
        macho_core[12..16].copy_from_slice(&4_u32.to_le_bytes());
        let core_path = files.write("macho_core", &macho_core, 0o600);

        // Universal / fat Mach-O binary (FAT_MAGIC big-endian 0xcafebabe, nfat_arch = 1,
        // non-executable permissions 0o644 so magic header sniffing itself is exercised).
        let mut fat_bin = [0_u8; 32];
        fat_bin[..4].copy_from_slice(&[0xca, 0xfe, 0xba, 0xbe]);
        fat_bin[4..8].copy_from_slice(&1_u32.to_be_bytes());
        let fat_path = files.write("fat_bin", &fat_bin, 0o644);

        // Java `.class` file (0xCAFEBABE + minor=0, major=55) must NOT be treated as fat Mach-O.
        let mut java_class = [0_u8; 32];
        java_class[..4].copy_from_slice(&[0xca, 0xfe, 0xba, 0xbe]);
        java_class[6..8].copy_from_slice(&55_u16.to_be_bytes());
        let java_path = files.write("App.class", &java_class, 0o644);

        assert_eq!(kind(&exec_path), Ok(Kind::Program));
        assert_eq!(kind(&core_path), Ok(Kind::Core));
        assert_eq!(kind(&fat_path), Ok(Kind::Program));
        assert!(kind(&java_path).is_err());
    }
}
