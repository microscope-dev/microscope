use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;

// The dev shell's own Python exports this. It names the wrong ABI for the free-threaded builds.
pub const SYSCONFIGDATA_NAME: &str = "_PYTHON_SYSCONFIGDATA_NAME";

pub fn interpreter(name: &str) -> PathBuf {
    let root = std::env::var_os("MICROSCOPE_CPYTHON")
        .expect("MICROSCOPE_CPYTHON names the interpreters; run tests in the dev shell");
    PathBuf::from(root).join(name).join("python")
}

pub fn command(name: &str) -> Command {
    let mut command = Command::new(interpreter(name));
    command.env_remove(SYSCONFIGDATA_NAME);
    command
}

pub fn environment() -> Vec<(OsString, Option<OsString>)> {
    vec![(SYSCONFIGDATA_NAME.into(), None)]
}

pub fn debug_directory(name: &str) -> Option<PathBuf> {
    let directory = interpreter(name).with_file_name("debug").join("lib/debug");
    directory.is_dir().then_some(directory)
}

pub fn fixture(name: &str) -> PathBuf {
    super::manifest_dir()
        .join("tests/fixtures/python")
        .join(name)
}
