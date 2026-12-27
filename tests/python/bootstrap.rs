use microscope::{BreakpointSpec, CodeRole, LineNumber, StopReason};

use crate::session::PythonSession;
use crate::support::python;

const FIXTURE: &str = "bootstrap.py";

#[test]
fn launch_sitecustomize_does_not_fail_when_interpreter_has_no_own_sitecustomize() {
    let dir = std::env::temp_dir().join(format!(
        "microscope-sitecustomize-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    std::fs::write(
        dir.join("sitecustomize.py"),
        include_str!("../../crates/microscope-lang-python/src/runtime/launch.py"),
    )
    .expect("write sitecustomize");

    // standalone-3.14 has no distro sitecustomize.py, matching uv's builds.
    let python = python::interpreter("standalone-3.14");
    let output = std::process::Command::new(&python)
        .env("PYTHONPATH", &dir)
        .args(["-c", "import sys; print(sys.version_info[:2])"])
        .output()
        .expect("run standalone python");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        output.status.success(),
        "status={:?} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("KeyError") && !stderr.contains("Error in sitecustomize"),
        "unexpected sitecustomize error on stderr: {stderr}"
    );
}

#[tokio::test]
async fn a_launch_bootstrap_is_invisible_and_takes_breakpoints_as_the_program_runs() {
    for interpreter in ["3.12", "3.13"] {
        launch_bootstrap_is_invisible_and_takes_breakpoints(interpreter).await;
    }
}

async fn launch_bootstrap_is_invisible_and_takes_breakpoints(interpreter: &str) {
    let site = python::fixture("site");
    let site = site.to_str().expect("a UTF-8 fixture path");
    let mut session =
        PythonSession::launch_with(interpreter, FIXTURE, &[], &[("PYTHONPATH", site)]).await;
    session.wait_for_output("READY").await;
    let context = session.context();
    let output = session.output();

    for expected in [
        "SITE 1".to_owned(),
        format!("SEES {site} [] False"),
        "THREADS 1".to_owned(),
        format!("CHILD {site} [] False"),
    ] {
        assert!(
            output.lines().any(|line| line == expected),
            "{context}: no {expected:?} in:\n{output}"
        );
    }

    let text = std::fs::read_to_string(python::fixture(FIXTURE)).expect("read the fixture");
    let line = text
        .lines()
        .position(|line| line.ends_with("# LOOP_LINE"))
        .expect("a marked line");

    session
        .scenario
        .operation(
            "break in the loop",
            session
                .scenario
                .handle()
                .add_breakpoint(BreakpointSpec::Source {
                    path: python::fixture(FIXTURE),
                    line: LineNumber::new(line as u64 + 1).expect("a one-based line"),
                }),
        )
        .await;
    let reason = session.finish_run().await;
    assert!(
        matches!(reason, StopReason::Breakpoint { address: None, .. }),
        "{context}: {reason:?}: {}",
        session.output()
    );
    assert!(session.integer("count").await >= 1, "{context}");

    let snapshot = session.scenario.snapshot().await;
    let ours = snapshot
        .threads
        .iter()
        .filter(|thread| thread.name.as_deref() == Some("microscope"))
        .collect::<Vec<_>>();
    assert_eq!(ours.len(), 1, "{context}: {:?}", snapshot.threads);
    let trace = session.backtrace(ours[0].id).await;
    let python = trace
        .frames
        .iter()
        .filter(|frame| frame.recorded.is_some())
        .collect::<Vec<_>>();
    assert!(!python.is_empty(), "{context}: {trace:?}");

    for frame in python {
        assert_eq!(frame.role, CodeRole::Interpreter, "{context}: {frame:?}");
    }

    session.shutdown().await;
}

#[test]
fn cpython_312_and_313_stop_through_wrapper_launches_and_warn_on_isolated_flags() {
    let scratch = crate::support::ScratchDir::new("python-launch-wrappers");
    let script = scratch.path().join("target.py");
    std::fs::write(
        &script,
        "\
def compute(n):
    answer = n * 2
    return answer

print(compute(21))
",
    )
    .expect("write target script");

    let run = |args: &[&str], extra_path: Option<&std::path::Path>| {
        let mut cmd = std::process::Command::new(crate::support::microscope_bin());
        cmd.env_remove(crate::support::python::SYSCONFIGDATA_NAME);
        if let Some(dir) = extra_path {
            let current = std::env::var_os("PATH").unwrap_or_default();
            let mut path = dir.as_os_str().to_owned();
            path.push(":");
            path.push(current);
            cmd.env("PATH", path);
        }
        cmd.args([
            "debug",
            "--batch",
            "-e",
            "break target.py:3",
            "-e",
            "run",
            "-e",
            "print answer",
        ])
        .args(args)
        .output()
        .expect("run microscope debug")
    };

    for interpreter in ["3.12", "3.13"] {
        let py = crate::support::python::interpreter(interpreter);
        let py_dir = py.parent().expect("interpreter dir");
        let py_str = py.to_str().expect("UTF-8 interpreter path");
        let script_str = script.to_str().expect("UTF-8 script path");

        // 1. Wrapper via /usr/bin/env (execs python with same PID).
        let env_out = run(&["/usr/bin/env", "--", "python", script_str], Some(py_dir));
        let env_text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&env_out.stdout),
            String::from_utf8_lossy(&env_out.stderr)
        );
        assert!(
            env_text.contains("stopped at breakpoint 1") && env_text.contains("answer = 42"),
            "{interpreter} via /usr/bin/env:\n{env_text}"
        );

        // 2. Wrapper via /bin/sh -c "exec python ..."
        let exec_cmd = format!("exec '{py_str}' '{script_str}'");
        let sh_exec_out = run(&["/bin/sh", "--", "-c", &exec_cmd], None);
        let sh_exec_text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&sh_exec_out.stdout),
            String::from_utf8_lossy(&sh_exec_out.stderr)
        );
        assert!(
            sh_exec_text.contains("stopped at breakpoint 1")
                && sh_exec_text.contains("answer = 42"),
            "{interpreter} via sh -c exec:\n{sh_exec_text}"
        );

        // 3. Wrapper via /bin/sh -c "python ...; true" (forked child followed by default).
        let child_cmd = format!("'{py_str}' '{script_str}'; true");
        let sh_child_out = run(&["/bin/sh", "--", "-c", &child_cmd], None);
        let sh_child_text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&sh_child_out.stdout),
            String::from_utf8_lossy(&sh_child_out.stderr)
        );
        assert!(
            sh_child_text.contains("stopped at breakpoint 1")
                && sh_child_text.contains("answer = 42"),
            "{interpreter} via sh -c child:\n{sh_child_text}"
        );

        // 4. Isolated/no-env/no-site flags (-I, -E, -S) must explain clearly why bootstrap did not run.
        for flag in ["-I", "-E", "-S"] {
            let out = run(&[py_str, "--", flag, script_str], None);
            let text = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                text.contains(&format!("started with {flag}"))
                    && text.contains("sitecustomize from PYTHONPATH"),
                "{interpreter} with {flag} should warn clearly:\n{text}"
            );
        }
    }
}
