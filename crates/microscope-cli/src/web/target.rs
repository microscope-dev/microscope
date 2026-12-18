//! Works out what `microscope web` was given: nothing, a program to launch,
//! a process to attach to, a core dump, a local run, or one or two captures.

use std::ffi::OsString;
use std::io::Read as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use microscope_engine::object::OBJECT_MAGIC;

const ELF_MAGIC: &[u8; 4] = b"\x7fELF";

/// `e_type` of an ELF core dump.
const ET_CORE: u16 = 4;

/// Mach-O 64-bit / 32-bit / universal (fat) magics and `MH_CORE` file type.
const MH_MAGIC_64: u32 = 0xfeed_facf;
const MH_CIGAM_64: u32 = 0xcffa_edfe;
const MH_MAGIC: u32 = 0xfeed_face;
const MH_CIGAM: u32 = 0xcefa_edfe;
const FAT_MAGIC: u32 = 0xcafe_babe;
const FAT_CIGAM: u32 = 0xbeba_feca;
const FAT_MAGIC_64: u32 = 0xcafe_babf;
const FAT_CIGAM_64: u32 = 0xbfba_feca;
const MH_CORE: u32 = 4;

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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub program: PathBuf,
    pub arguments: Vec<OsString>,
    pub cwd: Option<PathBuf>,
    pub environment: Vec<(OsString, OsString)>,
    pub stop_at_entry: bool,
}

/// The parts of the command line that decide the target.
#[derive(Debug, Default)]
pub struct Given {
    pub run: Option<PathBuf>,
    pub dashboard: Option<PathBuf>,
    pub target: Vec<OsString>,
    pub pid: Option<u64>,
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

impl Target {
    fn run(run: &Path, dashboard: Option<PathBuf>) -> Result<Self, String> {
        let directory = run
            .canonicalize()
            .map_err(|e| format!("{}: {e}", run.display()))?;
        crate::telemetry_cli::target_for_run_dir(directory.clone()).map_err(|e| e.to_string())?;
        let dashboard = dashboard
            .map(|path| {
                let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                let board: serde_json::Value = serde_json::from_slice(&bytes)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                if !board.is_object() {
                    return Err("--dashboard needs a JSON object".to_owned());
                }
                Ok(board)
            })
            .transpose()?;
        Ok(Self::Run {
            directory,
            dashboard,
        })
    }

    pub fn detect(given: Given) -> Result<Self, String> {
        let launch_only = [
            (given.cwd.is_some(), "--cwd"),
            (!given.environment.is_empty(), "--env"),
            (given.stop_at_entry, "--stop-at-entry"),
        ];
        let refuse_launch_options = |what: &str| match launch_only.iter().find(|(set, _)| *set) {
            Some((_, flag)) => Err(format!(
                "{flag} applies to a program microscope launches, not {what}"
            )),
            None => Ok(()),
        };

        if let Some(run) = given.run {
            refuse_launch_options("a run")?;
            if given.pid.is_some() || !given.target.is_empty() {
                return Err("--run cannot be combined with -p or a positional target".into());
            }
            return Self::run(&run, given.dashboard);
        }
        if given.dashboard.is_some() {
            return Err("--dashboard requires --run DIR".into());
        }
        let mut target = given.target.into_iter();
        let Some(first) = target.next() else {
            return match given.pid {
                Some(0) => Err("-p needs a positive process id".to_owned()),
                Some(pid) => {
                    refuse_launch_options("a process it attaches to")?;
                    Ok(Self::Attach(pid))
                }
                None => {
                    refuse_launch_options("the launcher page")?;
                    Ok(Self::Launcher)
                }
            };
        };

        if given.pid.is_some() {
            return Err(format!(
                "-p attaches to a running process, so {} has nothing to do; give one or the other",
                Path::new(&first).display()
            ));
        }

        let first = PathBuf::from(first);
        let rest = target.collect::<Vec<_>>();
        match kind(&first)? {
            Kind::Program => Ok(Self::Launch(Launch {
                program: first,
                arguments: rest.strip_prefix(&["--".into()]).unwrap_or(&rest).to_vec(),
                cwd: given.cwd,
                environment: given.environment,
                stop_at_entry: given.stop_at_entry,
            })),
            Kind::Core => {
                refuse_launch_options("a core dump")?;
                let mut rest = rest.into_iter().map(PathBuf::from);
                let executable = rest.next();
                if let Some(extra) = rest.next() {
                    return Err(format!(
                        "a core dump takes at most the executable that wrote it; {} is one too many",
                        extra.display()
                    ));
                }

                if let Some(executable) = &executable
                    && kind(executable)? != Kind::Program
                {
                    return Err(format!(
                        "{} is not the executable that wrote {}",
                        executable.display(),
                        first.display()
                    ));
                }

                Ok(Self::Core {
                    core: first,
                    executable,
                })
            }
            Kind::Capture => {
                refuse_launch_options("a capture")?;
                let mut captures = Vec::new();
                for path in rest.into_iter().map(PathBuf::from) {
                    if kind(&path)? != Kind::Capture {
                        return Err(format!(
                            "{} is not a capture to compare with {}",
                            path.display(),
                            first.display()
                        ));
                    }
                    captures.push(path);
                }
                captures.insert(0, first);

                if captures.len() > 2 {
                    return Err(format!(
                        "microscope web compares two captures at most, and was given {}",
                        captures.len()
                    ));
                }

                Ok(Self::Captures(captures))
            }
        }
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
        }
    }

    /// The page to open for this target.
    pub const fn page(&self) -> &'static str {
        match self {
            Self::Launcher => "/app/debug/start",
            Self::Launch(_) | Self::Attach(_) | Self::Core { .. } => "/app/debug/s/local",
            Self::Captures(_) | Self::Run { .. } => "/app/dashboards/local",
        }
    }
}

/// Decides by content, not by name, except that a `.usprof` file too short
/// to read as one still counts as a capture so its error says so later.
fn kind(path: &Path) -> Result<Kind, String> {
    let metadata = std::fs::metadata(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => format!("{} does not exist", path.display()),
        _ => format!("cannot read {}: {error}", path.display()),
    })?;
    if !metadata.is_file() {
        return Err(format!(
            "{} is not a file; give a program, a core dump, or a .usprof capture",
            path.display()
        ));
    }

    let mut head = [0_u8; 18];
    let mut file = std::fs::File::open(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let mut read = 0;
    while read < head.len() {
        match file.read(head.get_mut(read..).unwrap_or_default()) {
            Ok(0) => break,
            Ok(count) => read += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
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

    if head.starts_with(ELF_MAGIC) {
        // e_type sits at offset 16, in the byte order EI_DATA (offset 5) names.
        let kind = match (head.get(5), head.get(16..18)) {
            (Some(1), Some(&[a, b])) => u16::from_le_bytes([a, b]),
            (Some(2), Some(&[a, b])) => u16::from_be_bytes([a, b]),
            _ => return Err(format!("{} is a truncated ELF file", path.display())),
        };
        return Ok(if kind == ET_CORE {
            Kind::Core
        } else {
            Kind::Program
        });
    }

    if let Some(&[a, b, c, d]) = head.get(..4) {
        let magic_be = u32::from_be_bytes([a, b, c, d]);
        if matches!(magic_be, MH_MAGIC_64 | MH_CIGAM_64 | MH_MAGIC | MH_CIGAM) {
            let little = matches!(magic_be, MH_CIGAM_64 | MH_CIGAM);
            let Some(&[f0, f1, f2, f3]) = head.get(12..16) else {
                return Err(format!("{} is a truncated Mach-O file", path.display()));
            };
            let filetype = if little {
                u32::from_le_bytes([f0, f1, f2, f3])
            } else {
                u32::from_be_bytes([f0, f1, f2, f3])
            };
            return Ok(if filetype == MH_CORE {
                Kind::Core
            } else {
                Kind::Program
            });
        }
        if matches!(
            magic_be,
            FAT_MAGIC | FAT_CIGAM | FAT_MAGIC_64 | FAT_CIGAM_64
        ) && let Some(&[n0, n1, n2, n3]) = head.get(4..8)
        {
            // Distinguish Mach-O universal binaries (small nfat_arch) from Java class files
            // (0xCAFEBABE followed by minor/major bytecode version >= 45).
            let nfat = if matches!(magic_be, FAT_MAGIC | FAT_MAGIC_64) {
                u32::from_be_bytes([n0, n1, n2, n3])
            } else {
                u32::from_le_bytes([n0, n1, n2, n3])
            };
            if (1..=32).contains(&nfat) {
                return Ok(Kind::Program);
            }
        }
    }

    if metadata.permissions().mode() & 0o111 != 0 {
        return Ok(Kind::Program);
    }

    Err(format!(
        "{} is not a program, a core dump, or a .usprof capture",
        path.display()
    ))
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
        bytes[..4].copy_from_slice(ELF_MAGIC);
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

    fn given(target: &[&Path]) -> Given {
        Given {
            target: target
                .iter()
                .map(|path| path.as_os_str().to_owned())
                .collect(),
            ..Given::default()
        }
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

        assert_eq!(Target::detect(Given::default()), Ok(Target::Launcher));
        assert_eq!(
            Target::detect(Given {
                pid: Some(1234),
                ..Given::default()
            }),
            Ok(Target::Attach(1234))
        );

        let launched = Target::detect(Given {
            target: vec![
                program.clone().into(),
                "--".into(),
                "--flag".into(),
                "x".into(),
            ],
            cwd: Some("/tmp".into()),
            environment: vec![("A".into(), "1".into())],
            stop_at_entry: true,
            ..Given::default()
        });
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
            Target::detect(given(&[&big])),
            Ok(Target::Launch(_))
        ));
        assert!(matches!(
            Target::detect(given(&[&script])),
            Ok(Target::Launch(_))
        ));

        assert_eq!(
            Target::detect(given(&[&core, &program])),
            Ok(Target::Core {
                core: core.clone(),
                executable: Some(program.clone()),
            })
        );
        assert_eq!(
            Target::detect(given(&[&big_core])),
            Ok(Target::Core {
                core: big_core,
                executable: None,
            })
        );

        assert_eq!(
            Target::detect(given(&[&capture, &named])),
            Ok(Target::Captures(vec![capture.clone(), named.clone()]))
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

        let error = |given| Target::detect(given).expect_err("an error");
        let says = |given: Given, needle: &str| {
            let text = error(given);
            assert!(text.contains(needle), "{text:?} lacks {needle:?}");
        };

        says(given(&[&missing]), "missing does not exist");
        says(given(&[&files.0]), "is not a file");
        says(
            given(&[&text]),
            "is not a program, a core dump, or a .usprof capture",
        );
        says(given(&[&core, &program, &program]), "one too many");
        says(
            given(&[&core, &capture]),
            "is not the executable that wrote",
        );
        says(
            given(&[&capture, &program]),
            "is not a capture to compare with",
        );
        says(
            given(&[&capture, &capture, &capture]),
            "compares two captures at most",
        );
        says(
            Given {
                pid: Some(0),
                ..Given::default()
            },
            "positive process id",
        );
        says(
            Given {
                pid: Some(5),
                ..given(&[&program])
            },
            "give one or the other",
        );
        for (flagged, flag) in [
            (
                Given {
                    cwd: Some("/".into()),
                    ..given(&[&core])
                },
                "--cwd applies to a program microscope launches, not a core dump",
            ),
            (
                Given {
                    stop_at_entry: true,
                    pid: Some(5),
                    ..Given::default()
                },
                "--stop-at-entry applies",
            ),
            (
                Given {
                    environment: vec![("A".into(), "1".into())],
                    ..given(&[&capture])
                },
                "--env applies",
            ),
            (
                Given {
                    stop_at_entry: true,
                    ..Given::default()
                },
                "not the launcher page",
            ),
        ] {
            says(flagged, flag);
        }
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

        // Universal / fat Mach-O binary (FAT_MAGIC big-endian 0xcafebabe).
        let mut fat_bin = [0_u8; 32];
        fat_bin[..4].copy_from_slice(&[0xca, 0xfe, 0xba, 0xbe]);
        let fat_path = files.write("fat_bin", &fat_bin, 0o755);

        assert_eq!(kind(&exec_path), Ok(Kind::Program));
        assert_eq!(kind(&core_path), Ok(Kind::Core));
        assert_eq!(kind(&fat_path), Ok(Kind::Program));
    }
}
