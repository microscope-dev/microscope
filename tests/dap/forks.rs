use serde_json::json;

use crate::dap::{Configuration, Dap, Profile, fixture};

fn fn_config(name: &str) -> Configuration {
    Configuration {
        functions: vec![name.to_owned()],
        ..Configuration::default()
    }
}

#[test]
fn followed_fork_serves_child_session_breakpoints_and_relayed_connect() {
    for relayed in [false, true] {
        let mut dap = Dap::start(if relayed {
            "relayed fork"
        } else {
            "followed fork"
        });
        if relayed {
            dap.follow_children_relayed(fn_config("shared_work"));
        } else {
            dap.follow_children(fn_config("shared_work"));
        }
        let started = dap.launch(
            if relayed {
                Profile::Neovim
            } else {
                Profile::VsCode
            },
            &fixture("fork"),
            json!({"follow": {"mode": "all", "stop": "process"}}),
            &fn_config("shared_work"),
        );
        let parent = dap.stopped(started.mark);
        assert_eq!(parent.reason, "function breakpoint");

        let (mut child, mark) = dap.child();
        if !relayed {
            assert_eq!(
                child.event(mark, "process", |_| true)["startMethod"],
                "attach"
            );
        }
        let stop = child.stopped(mark);
        assert_eq!(stop.reason, "function breakpoint");
        let frames = child.inspect_as(Profile::VsCode, &stop);
        assert_eq!(frames[0]["name"], "shared_work");
        if !relayed {
            let set = child.request(
                "setFunctionBreakpoints",
                json!({"breakpoints": [{"name": "shared_work"}]}),
            );
            assert_eq!(
                stop.body["hitBreakpointIds"],
                json!([set["breakpoints"][0]["id"]])
            );
        }

        let resumed = child.send("continue", json!({"threadId": stop.thread}));
        child.success(resumed);
        assert_eq!(child.event(resumed.mark, "exited", |_| true)["exitCode"], 0);
        child.finish();

        let resumed = dap.send("continue", json!({"threadId": parent.thread}));
        dap.success(resumed);
        assert_eq!(dap.event(resumed.mark, "exited", |_| true)["exitCode"], 0);
        dap.finish();
    }
}

#[test]
fn group_stop_pauses_parent_and_child_continue_resumes_both() {
    let mut dap = Dap::start("group stop");
    dap.follow_children(fn_config("child_work"));
    let started = dap.launch(
        Profile::VsCode,
        &fixture("process-tree"),
        json!({"args": ["1", "direct"], "follow": "all"}),
        &fn_config("child_work"),
    );

    let (mut child, mark) = dap.child();
    let stop = child.stopped(mark);
    assert_eq!(stop.reason, "function breakpoint");
    assert_eq!(
        child.inspect_as(Profile::VsCode, &stop)[0]["name"],
        "child_work"
    );
    assert_eq!(dap.stopped(started.mark).reason, "pause");

    let resumed = child.send("continue", json!({"threadId": stop.thread}));
    child.success(resumed);
    assert_eq!(child.event(resumed.mark, "exited", |_| true)["exitCode"], 0);
    child.finish();
    assert_eq!(dap.event(started.mark, "exited", |_| true)["exitCode"], 0);
    dap.finish();
}

#[test]
fn unshown_unrouted_and_unfollowed_members_degrade_cleanly() {
    for (profile, mode, expected) in [
        (
            Profile::Helix,
            "unsupported",
            "this client cannot start sessions",
        ),
        (
            Profile::VsCode,
            "refused",
            "the client did not start it: no sessions today",
        ),
        (Profile::VsCode, "unrouted", "no session shows it"),
    ] {
        let mut dap = Dap::start(format!("member {mode}"));
        match mode {
            "refused" => dap.refuse_children("no sessions today"),
            "unrouted" => dap.fail_children(),
            _ => {}
        }
        let started = dap.launch(
            profile,
            &fixture("fork"),
            json!({"follow": {"mode": "all", "stop": "process"}}),
            &fn_config("shared_work"),
        );
        if mode == "unrouted" {
            assert!(
                dap.child_failure()
                    .contains("must connect it to that socket")
            );
        }
        let told = dap.output_containing(started.mark, "important", expected);
        assert!(told.contains("no session shows it"), "{told}");
        assert_eq!(dap.stopped(started.mark).reason, "function breakpoint");
        dap.finish();
    }

    let mut dap = Dap::start("unfollowed");
    let started = dap.launch(
        Profile::VsCode,
        &fixture("fork"),
        json!({"follow": "none"}),
        &fn_config("shared_work"),
    );
    dap.output_containing(started.mark, "console", "which runs without microscope");
    let parent = dap.stopped(started.mark);
    let resumed = dap.send("continue", json!({"threadId": parent.thread}));
    dap.success(resumed);
    assert_eq!(dap.event(resumed.mark, "exited", |_| true)["exitCode"], 0);
    dap.finish();
}
