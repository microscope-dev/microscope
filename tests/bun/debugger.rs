use std::path::PathBuf;

use microscope::{BreakpointOptions, BreakpointSpec, Debugger, LineNumber};

fn bun_150() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("MICROSCOPE_BUN_LATEST") {
        let path = PathBuf::from(p);
        if path.is_file() {
            return Some(path);
        }
    }
    let root = PathBuf::from(std::env::var_os("MICROSCOPE_BUN")?);
    let path = root.join("1.5.0").join("bun");
    path.is_file().then_some(path)
}

#[tokio::test]
async fn bun_refuses_javascript_breakpoints_instead_of_leaving_pending() {
    let Some(bun) = bun_150() else {
        return;
    };
    let debugger = Debugger::new(&bun).expect("open bun binary");
    let handle = debugger.handle();

    for spec in [
        BreakpointSpec::Function("js:leafHash".to_owned()),
        BreakpointSpec::Source {
            path: PathBuf::from("work.ts"),
            line: LineNumber::new(10).expect("line 10"),
        },
        BreakpointSpec::Source {
            path: PathBuf::from("app.js"),
            line: LineNumber::new(5).expect("line 5"),
        },
    ] {
        let err = handle
            .add_breakpoint_with(
                spec.clone(),
                BreakpointOptions {
                    pending: true,
                    ..BreakpointOptions::default()
                },
            )
            .await
            .expect_err("JS breakpoint on Bun must be refused even with pending=true");
        let msg = err.to_string();
        assert!(
            msg.contains("Bun") && msg.contains("not supported"),
            "expected clear Bun refusal for {spec:?}, got: {msg}"
        );
    }
}
