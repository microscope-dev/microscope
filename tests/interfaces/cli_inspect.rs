use std::fs;
use std::io::Write as _;
use std::process::Stdio;

use crate::cli::{
    BASIC, SEGV_CORE, assert_in_order, assert_no_sgr, assert_success, batch, batch_output,
    batch_with_settings, fixture, microscope, microscope_command, piped,
};
use crate::support;

#[test]
fn command_errors_show_the_usage_or_the_reason() {
    let (stdout, stderr) = piped(
        &[BASIC],
        &[
            "run ignored",
            "break",
            "info symbol",
            "info view",
            "info breakpoints 0x10",
            "info core",
            "handle SIGNOPE nostop",
            "handle SIGUSR1 sometimes",
            "handle",
            "clear",
            "cls",
        ],
    );

    let info =
        "usage: info breakpoints|watchpoints|signals|modules|calls|core|symbol|view [argument...]";
    let clear = "cannot clear screen: stdout is not an ANSI terminal";
    assert_in_order(
        &stderr,
        &[
            "usage: run\n",
            "no frame is selected to take a line from (the inferior has not been launched); \
             give a location",
            info,
            info,
            info,
            "no core dump is open",
            "unknown signal 'SIGNOPE'",
            "unknown signal action 'sometimes'",
            "usage: handle <signal> [action] [action] [action]",
            clear,
            clear,
        ],
    );
    assert!(!stdout.contains("\x1b[2J\x1b[H"), "{stdout:?}");
}

#[test]
fn help_lists_every_command_and_details_one_by_name_or_alias() {
    let stdout = batch(
        &[BASIC],
        &[
            "help",
            "help clear",
            "help del",
            "help fin",
            "help break",
            "help where",
            "help continue",
        ],
    );
    for expected in [
        "  Clear and redraw the terminal\n  aliases: cls",
        "delete <ids...>",
        "aliases: del, d",
        "  Run until the selected frame returns to its caller\n  aliases: fin, f",
        "  aliases: b\n  usage: break [location] [if condition...] [hits hit-condition] [log message] [disabled]",
        "  Show the selected frame's execution location",
        "  Continue execution\n  aliases: c",
    ] {
        assert!(stdout.contains(expected), "{expected:?} in:\n{stdout}");
    }

    let (overview, _) = stdout
        .split_once("Use `help <command>` for aliases and usage.")
        .expect("the overview's last line");
    assert!(!overview.contains("<function"), "{overview}");
    for absent in [
        "break\n  Set a breakpoint",
        "finish\n  Run until the selected frame returns",
        "usage: where",
        "  Show the selected frame's execution location\n  aliases:",
        "usage: continue",
    ] {
        assert!(!stdout.contains(absent), "{absent:?} in:\n{stdout}");
    }
}

#[test]
fn unique_prefixes_run_their_command_and_aliases_win() {
    let directory = support::ScratchDir::new("cli-prefixes");
    let path = directory.path().join("config.toml");
    std::fs::write(&path, "[aliases]\nfini = \"info breakpoints\"\n").expect("write the settings");
    let mut child = microscope_command()
        .env("MICROSCOPE_CONFIG", &path)
        .args(["debug", BASIC])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start microscope");
    let mut stdin = child.stdin.take().expect("microscope's stdin");
    for command in ["break main", "fini", "watchp", "dis", "undisp all"] {
        writeln!(stdin, "{command}").expect("write a command");
    }

    drop(stdin);
    let output = child.wait_with_output().expect("wait for microscope");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let stdout = assert_success(output);
    assert_in_order(
        &stdout,
        &[
            "breakpoint 1 set",
            "Id  On",
            "no watchpoints",
            "removed 0 displays",
        ],
    );
    assert!(
        stderr.contains("ambiguous command 'dis': disable, disassemble, display"),
        "{stderr}"
    );
}

#[test]
fn pp_lays_values_out_to_the_width_and_print_formats_combine() {
    let records = ["build/test-programs/records-c-gcc-o0"];
    let commands = ["break inspect_records", "run", "pp *records", "up", "pp"];
    let wide = batch(&records, &commands);
    assert!(
        wide.contains(
            "(outer_record[2]) *records = [\n\
             \x20 {inner = {signed_value = 1, unsigned_value = 2}, values = [3, 4]},\n\
             \x20 {inner = {signed_value = 5, unsigned_value = 6}, values = [43, 44]},\n\
             ]\n"
        ),
        "{wide}"
    );

    assert!(
        wide.contains("(bit_fields) bits = {negative = -3, first = 5, second = 42}\n"),
        "{wide}"
    );
    let narrow = batch_with_settings("[print]\nwidth = 40\n", &records, &commands);
    assert!(
        narrow.contains(
            "(outer_record[2]) *records = [\n\
             \x20 {\n\
             \x20   inner = {\n\
             \x20     signed_value = 1,\n\
             \x20     unsigned_value = 2,\n\
             \x20   },\n\
             \x20   values = [3, 4],\n\
             \x20 },\n"
        ),
        "{narrow}"
    );

    let (stdout, stderr) = piped(
        &records,
        &[
            "break inspect_records",
            "run",
            "print/x *record",
            "pp/x record->values",
            "print/pl *record",
            "print/q *record",
        ],
    );
    assert_in_order(
        &stdout,
        &[
            "(outer_record) *record = {inner = {signed_value = 0xfffffff9, unsigned_value = 0x9}, \
             values = [0x14, 0x16]}\n",
            "(int32_t[2]) record->values = [0x14, 0x16]\n",
        ],
    );
    assert_in_order(
        &stderr,
        &[
            "/p prints a value laid out and /l on one line; choose one",
            "unknown format '/q'; print takes /x, /d, /r, /p, and /l",
        ],
    );

    let configured = batch_with_settings(
        "[print]\nstyle = \"pretty\"\nradix = \"hexadecimal\"\nwidth = 40\n",
        &records,
        &[
            "break inspect_records",
            "run",
            "print record->inner",
            "print/l record->inner",
            "print/d record->values",
        ],
    );
    assert_in_order(
        &configured,
        &[
            "(inner_record) record->inner = {\n  signed_value = 0xfffffff9,\n  unsigned_value = 0x9,\n}\n",
            "(inner_record) record->inner = {signed_value = 0xfffffff9, unsigned_value = 0x9}\n",
            "(int32_t[2]) record->values = [20, 22]\n",
        ],
    );
}

#[test]
fn a_stop_prints_the_sections_its_settings_name_and_context_prints_them_again() {
    let settings = "[ui]\nunicode = \"never\"\n[stop]\n\
        show = [\"source\", \"locals\", \"displays\", \"registers\", \"disassembly\", \
        \"backtrace\", \"threads\"]\n\
        backtrace-frames = 1\n\
        disassembly-instructions = 2\n";
    let stdout = batch_with_settings(
        settings,
        &["build/test-programs/hit-counts-gcc-o0"],
        &[
            "break caller",
            "display/x call",
            "display missing + 1",
            "display",
            "run",
            "undisplay 2",
            "context",
        ],
    );
    let stop = [
        "stopped at breakpoint 1 (hit 1) in caller at tests/fixtures/c/hit-counts.c:17\n",
        "    16 | __attribute__((noinline)) void caller(uint64_t call) {\n\
         +=> 17 |     counted(call);\n",
        "(uint64_t) call = 1\n",
        "1: (uint64_t) call = 0x1\n",
        "2: missing + 1: ",
        "\nrip ",
        "=> 0x",
        "#0  ",
        " more frames; `bt` shows every one\n",
        "* ",
    ];

    let mut expected = vec![
        "breakpoint 1 set at caller at tests/fixtures/c/hit-counts.c:17\n",
        "display 1: /x call\n",
        "1: /x call\n2: missing + 1\n",
    ];
    expected.extend(stop);
    expected.extend([
        "removed 1 display\n",
        "tests/fixtures/c/hit-counts.c:17\n    14 | }\n",
        "(uint64_t) call = 1\n",
        "1: (uint64_t) call = 0x1\n",
        "\nrip ",
    ]);

    assert_in_order(&stdout, &expected);
    assert_eq!(stdout.matches("2: missing + 1:").count(), 1, "{stdout}");
}

#[test]
fn edit_opens_the_editor_at_the_selected_line() {
    let stdout = batch_with_settings(
        "[ui]\neditor = \"echo editing {path} at {line}\"\n",
        &["build/test-programs/hit-counts-gcc-o0"],
        &["break counted", "run", "edit", "up", "edit"],
    );
    let source = format!(
        "{}/tests/fixtures/c/hit-counts.c",
        env!("CARGO_MANIFEST_DIR")
    );
    assert_in_order(
        &stdout,
        &[
            &format!("editing {source} at 9\n"),
            &format!("editing {source} at 17\n"),
        ],
    );
}

#[test]
fn saved_breakpoint_commands_recreate_the_breakpoints() {
    let directory = support::ScratchDir::new("cli-save-breakpoints");
    let file = directory.path().join("breakpoints.microscope");
    let file_name = file.to_str().expect("a UTF-8 path");
    let stdout = batch(
        &["build/test-programs/hit-counts-gcc-o0"],
        &[
            "break counted hits ==3 if call > 1",
            r#"break shared log "total \"{shared_total}\"" disabled"#,
            "tbreak caller",
            &format!("save breakpoints {file_name}"),
        ],
    );
    assert!(
        stdout.contains(&format!("saved 3 breakpoints to {file_name}")),
        "{stdout}"
    );
    let text = std::fs::read_to_string(&file).expect("the file was written");
    assert_eq!(
        text,
        "break counted hits ==3 if call > 1\n\
         break shared log \"total \\\"{shared_total}\\\"\" disabled\n\
         tbreak caller\n"
    );

    let table = |stdout: String| stdout[stdout.find("Id  On").expect("a table")..].to_owned();
    let program = "build/test-programs/hit-counts-gcc-o0";
    let restored = table(batch(&["-s", file_name, program], &["breakpoints"]));
    let mut commands = text.lines().collect::<Vec<_>>();
    commands.push("breakpoints");
    assert_eq!(restored, table(batch(&[program], &commands)));
    assert!(
        restored.contains("2   -      0  shared, 2 locations"),
        "{restored}"
    );
}

#[test]
fn rbreak_breaks_at_matching_functions_and_misspelled_names_suggest_near_ones() {
    let (stdout, stderr) = piped(
        &["build/test-programs/hit-counts-gcc-o0"],
        &[
            "rbreak ^(counted|caller)$",
            "rbreak ^zzz",
            "rbreak (",
            "break countd",
            "break hit-count.c:11",
            "run",
            "rbreak .",
            "breakpoints",
        ],
    );
    assert_in_order(
        &stdout,
        &[
            "breakpoint 1 set at caller at tests/fixtures/c/hit-counts.c:17\n",
            "breakpoint 2 set at counted at tests/fixtures/c/hit-counts.c:9\n",
            "stopped at breakpoint 1 (hit 1) in ",
        ],
    );
    assert!(!stdout.contains("breakpoint 3 set"), "{stdout}");
    assert_in_order(
        &stderr,
        &[
            "no function matches '^zzz'",
            "invalid pattern '(': ",
            "no function named 'countd' was found; did you mean 'counted'?",
            "no source file matching 'hit-count.c' was found; did you mean 'hit-counts.c'?",
            "'.' matches ",
            " functions; rbreak sets at most 200, so narrow the pattern",
        ],
    );
}

#[test]
fn breakpoint_and_watchpoint_tables_show_each_ones_state_place_and_options() {
    let stdout = batch(
        &["build/test-programs/hit-counts-gcc-o0"],
        &[
            "break counted hits ==3 if call > 1",
            "break shared log \"total {shared_total}\"",
            "break caller",
            "tbreak counted",
            "disable 2",
            "run",
            "watch last_call if last_call > 5",
            "disable w1",
            "breakpoints",
            "watchpoints",
        ],
    );
    let (_, tables) = stdout
        .split_once("disabled watchpoint 1\n")
        .expect("tables");
    let path = "tests/fixtures/c/hit-counts.c";
    let lines = tables.lines().collect::<Vec<_>>();
    assert_eq!(
        lines[..3],
        [
            "Id  On  Hits  Where                                       Options",
            &format!("1   +      0  counted at {path}:9  hits ==3  if call > 1"),
            "2   -      0  shared, 2 locations                         log \"total {shared_total}\"",
        ],
        "{tables}"
    );

    assert!(lines[3].starts_with("              |- 0x"), "{tables}");
    assert!(
        lines[3].ends_with(&format!("  shared at {path}:13")),
        "{tables}"
    );
    assert!(lines[4].starts_with("              `- 0x"), "{tables}");
    assert_eq!(
        lines[5..7],
        [
            format!("3   +      1  caller at {path}:17"),
            format!("4   +      0  counted at {path}:9  temporary"),
        ],
        "{tables}"
    );
    assert_eq!(
        lines[7], "Id  On  Hits  Watching   Where                      Options",
        "{tables}"
    );
    assert!(
        lines[8].starts_with("1   -      0  last_call  8 bytes at 0x"),
        "{tables}"
    );
    assert!(lines[8].ends_with("  change  if last_call > 5"), "{tables}");
}

#[test]
fn breakpoints_take_options_inline_and_lines_from_the_selected_frame() {
    let (stdout, stderr) = piped(
        &["build/test-programs/hit-counts-gcc-o0"],
        &[
            "break counted hits ==3 if call > 1",
            "run",
            "break",
            "break +1",
            "break 17",
            "break counted if",
            "break +x",
            "break 0",
            "delete 9 2",
            "delete 2-3 4",
            "watch last_call",
            "watch shared_total",
            "unwatch 1-2",
            "break caller hits ==5 log \"caller {call} of {last_call}\"",
            "continue",
        ],
    );
    assert_in_order(
        &stdout,
        &[
            "breakpoint 1 set at ",
            ", stops at hits ==3 where call > 1\n",
            "stopped at breakpoint 1 (hit 3) in ",
            "breakpoint 2 set at counted at tests/fixtures/c/hit-counts.c:9\n",
            "breakpoint 3 set at counted at tests/fixtures/c/hit-counts.c:10\n",
            "breakpoint 4 set at caller at tests/fixtures/c/hit-counts.c:17\n",
            "deleted breakpoints 2, 3, 4\n",
            "deleted watchpoints 1, 2\n",
            "breakpoint 5 set at ",
            ", stops at hits ==5, logs \"caller {call} of {last_call}\"\n",
            "caller 8 of 7\n",
            "inferior exited with status 0\n",
        ],
    );
    assert_in_order(
        &stderr,
        &[
            "usage: break [location] [if condition...] [hits hit-condition] [log message] [disabled]",
            "invalid line offset '+x'",
            "source line numbers are one-based",
            "breakpoint 9 was not found",
        ],
    );
}

#[test]
fn watchpoint_condition_commands_explain_rejected_input() {
    let (_, stderr) = piped(
        &["build/test-programs/hit-counts-gcc-o0"],
        &[
            "break caller",
            "run",
            "condition w9 x > 1",
            "hits w9 >=2",
            "ignore w9 2",
            "hits wx >=2",
            "watch last_call if",
            "watch last_call when call > 2",
            "watch last_call if call = 3",
        ],
    );
    assert_in_order(
        &stderr,
        &[
            "watchpoint 9 was not found",
            "watchpoint 9 was not found",
            "watchpoint 9 was not found",
            "usage: hits <id> <hit-condition|always>",
            "usage: watch [-w] <expression|0xaddress:byte-count> [if condition...]",
            "usage: watch [-w] <expression|0xaddress:byte-count> [if condition...]",
            "invalid condition: conditions and log messages cannot assign; compare with `==`",
        ],
    );
}

#[test]
fn hit_condition_commands_explain_rejected_input() {
    let (stdout, stderr) = piped(
        &["build/test-programs/hit-counts-gcc-o0"],
        &[
            "hits 1 always",
            "ignore 1 2",
            "condition 4 x > 1",
            "condition",
            "break counted 5",
            "break counted =<5",
            "break counted",
            "hits 1 ==0",
            "ignore 1 many",
            "hits one >=2",
            "condition 1 call = 3",
            "hits 1 ==9",
            "ignore 1 0",
            "run",
        ],
    );
    assert_in_order(
        &stderr,
        &[
            "breakpoint 1 was not found",
            "breakpoint 1 was not found",
            "breakpoint 4 was not found",
            "usage: condition <id> [expression...]",
            "invalid hit condition: a bare count is ambiguous; write ==5 to stop only at that \
             hit or >=5 to stop at it and every later hit",
            "invalid hit condition: '=<5' is not an operator",
            "invalid hit condition: no hit can satisfy ==0",
            "usage: ignore <id> <count>",
            "usage: hits <id> <hit-condition|always>",
            "invalid condition: conditions and log messages cannot assign; compare with `==`",
        ],
    );
    assert_in_order(
        &stdout,
        &[
            "breakpoint 1 stops at its next hit\n",
            "stopped at breakpoint 1 (hit 1) in ",
        ],
    );
}

#[test]
fn watch_commands_explain_rejected_input() {
    let usage = "usage: watch [-w] <expression|0xaddress:byte-count>";
    let (_, stderr) = piped(
        &["build/test-programs/watch-gcc-o0"],
        &[
            "watch",
            "watch -w",
            "break scalar_stores",
            "run",
            "rwatch watch_i32",
            "watch 0x1000:many",
            "watch -x watch_i32",
            "watch watch_array[0..2]",
        ],
    );

    assert_in_order(
        &stderr,
        &[
            usage,
            usage,
            "read watchpoints are unsupported by this target's debug hardware",
            usage,
            usage,
            "a range cannot be watched; watch one element",
        ],
    );
}

#[test]
fn views_check_and_explain_a_programs_types_without_a_process() {
    let directory = support::ScratchDir::new("cli-views-check");
    let views = directory.path().join("app.views");
    fs::write(
        &views,
        "microscope-views 1\nview c point {\n    show value(z)\n}\nview c widget {\n    show empty(\"w\")\n}\n",
    )
    .expect("write the views to check");
    let program = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/build/test-programs/embedded-views"
    );
    let run = |arguments: &[&std::ffi::OsStr]| {
        microscope_command()
            .current_dir(directory.path())
            .env("XDG_CONFIG_HOME", directory.path().join("config"))
            .args(["debug", "views"])
            .args(arguments)
            .stdin(Stdio::null())
            .output()
            .expect("run microscope views")
    };

    let clean = run(&["check".as_ref(), program.as_ref()]);
    assert_in_order(
        &assert_success(clean),
        &[
            "presented:",
            "intvec by embedded-views.views[0]:3 `c intvec`",
        ],
    );
    let failed = run(&[
        "check".as_ref(),
        program.as_ref(),
        "--views".as_ref(),
        views.as_os_str(),
    ]);
    assert!(!failed.status.success(), "{failed:?}");
    let report = String::from_utf8_lossy(&failed.stdout).into_owned();
    assert_in_order(
        &report,
        &[
            "not presented, though views match them:",
            "point",
            "app.views:2 `c point`: line 3: `z`: `z` is neither a member",
            "views not tried for any type (absent or shadowed):",
            "app.views:5 `c widget`",
            "views that match types but bind none:",
            "app.views:2 `c point`",
        ],
    );

    let broken = directory.path().join("broken.views");
    fs::write(
        &broken,
        "microscope-views 1\nview c intvec {\n    show nothing\n}\n",
    )
    .expect("write a broken view file");
    let refused = run(&[
        "explain".as_ref(),
        program.as_ref(),
        "intvec".as_ref(),
        "--views".as_ref(),
        broken.as_os_str(),
    ]);
    assert!(!refused.status.success(), "{refused:?}");
    let explained = run(&["explain".as_ref(), program.as_ref(), "intvec".as_ref()]);
    assert_in_order(
        &assert_success(explained),
        &[
            "intvec in ",
            "presented by embedded-views.views[0]:3 `c intvec`",
            "views tried, in order:",
            "embedded-views.views[0]:3 `c intvec`: binds",
        ],
    );
}

#[test]
fn kernels_beside_view_files_present_values_and_their_runs_replay() {
    let directory = support::ScratchDir::new("cli-kernels");
    let root = env!("CARGO_MANIFEST_DIR");
    let views = directory.path().join("forest.views");
    fs::write(
        &views,
        "microscope-views 1\nview c tree {\n    show sequence(count) for at in kernel(\"preorder\", root, offsetof(node, child), offsetof(node, sibling))\n        => ((node *)at)->value * 10\n}\n",
    )
    .expect("write the views");
    fs::copy(
        format!("{root}/build/test-programs/tutorial-tree.wasm"),
        directory.path().join("preorder.wasm"),
    )
    .expect("put the kernel beside the views");
    let junk = directory.path().join("junk.views");
    fs::write(
        &junk,
        "microscope-views 1\nview c intvec {\n    show sequence(n) for at in kernel(\"junk\") => at\n}\n",
    )
    .expect("write views that call a broken kernel");
    fs::write(directory.path().join("junk.wasm"), b"\0asm junk").expect("write a broken kernel");
    let runs = directory.path().join("family.runs");
    let record = format!("views record {} family", runs.display());
    let load_junk = format!("views load {}", junk.display());
    let program = format!("{root}/build/test-programs/tutorial");
    let output = microscope_command()
        .current_dir(root)
        .env("XDG_CONFIG_HOME", directory.path().join("config"))
        .args(["debug", "--batch"])
        .arg("--views")
        .arg(&views)
        .args(["-e", "break barrier", "-e", "run", "-e", "up"])
        .args([
            "-e",
            "print family",
            "-e",
            &record,
            "-e",
            "info view family",
        ])
        .args(["-e", &load_junk])
        .arg(&program)
        .stdin(Stdio::null())
        .output()
        .expect("run microscope");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let stdout = assert_success(output);
    assert_in_order(
        &stdout,
        &[
            "family = len=5 [10, 20, 30, 40, 50]",
            "recorded 2 kernel runs to",
            "presented by ",
            "forest.views:2 `c tree`",
        ],
    );
    assert!(
        stderr.contains("junk.wasm:0:0: kernel `junk`: it is not a module a kernel may be"),
        "{stderr}"
    );
    let replay = |arguments: &[&std::ffi::OsStr]| {
        microscope_command()
            .args(["debug", "views", "replay"])
            .arg(&runs)
            .args(arguments)
            .stdin(Stdio::null())
            .output()
            .expect("run microscope views replay")
    };

    let kernel = directory.path().join("preorder.wasm");
    assert_in_order(
        &assert_success(replay(&["--kernel".as_ref(), kernel.as_os_str()])),
        &[
            "run 1: kernel `preorder` reproduced",
            "run 2: kernel `preorder` reproduced",
        ],
    );

    let unknown = replay(&[]);
    assert!(!unknown.status.success(), "{unknown:?}");
    assert!(
        String::from_utf8_lossy(&unknown.stderr).contains("no built-in kernel is named `preorder`"),
        "{unknown:?}"
    );
    let other = replay(&[
        "--kernel".as_ref(),
        format!("{root}/views/kernels/rust-btree.wasm").as_ref(),
    ]);
    assert!(!other.status.success(), "{other:?}");
    assert!(
        String::from_utf8_lossy(&other.stdout).contains("differs"),
        "{other:?}"
    );
    let check = microscope(&["debug", "views", "check", "build/test-programs/tutorial"]);
    assert_in_order(
        &assert_success(check),
        &[
            "kernels, and what they are built from:",
            "  tree (tutorial.views[1]):",
            "    // The values of a tree whose nodes keep their children in a list, each",
        ],
    );
}

#[test]
fn core_dumps_are_inspected_in_batch_mode_without_executing() {
    let output = batch_output(
        &["--core", SEGV_CORE],
        &[
            "where",
            "bt",
            "threads",
            "print depth",
            "print crash_library_tls",
            "info core",
        ],
    );
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = assert_success(output);
    assert!(stdout.starts_with("crash_segv at "), "{stdout}");
    assert!(stdout.contains("#1 "), "{stdout}");
    assert!(stdout.contains("in main at "), "{stdout}");
    assert!(!stdout.contains("unwind stopped"), "{stdout}");
    assert_eq!(
        stdout
            .matches("process terminated by SIGSEGV (SEGV_MAPERR) at 0x0 (0xb)")
            .count(),
        1,
        "only the faulting thread carries the reason: {stdout}"
    );
    assert!(stdout.contains("(int32_t) depth = 3"), "{stdout}");
    assert!(stdout.contains("crash_library_tls = 654"), "{stdout}");
    assert!(
        stdout.contains("signal: SIGSEGV (SEGV_MAPERR) at 0x0"),
        "{stdout}"
    );
    assert!(
        stdout.contains("crash-gcc-o0 module 0 verified by build-id"),
        "{stdout}"
    );
    assert_no_sgr(&stdout);

    let commands = [
        "run",
        "continue",
        "step",
        "next",
        "finish",
        "stepi",
        "break main",
    ];
    let (_, stderr) = piped(&["--core", SEGV_CORE], &commands);
    assert_eq!(
        stderr
            .matches("a core dump cannot run, be changed, or have breakpoints")
            .count(),
        commands.len(),
        "{stderr}"
    );
}

#[test]
fn core_banner_reports_the_signal_and_every_unproven_module() {
    let stdout = assert_success(microscope(&["debug", "--core", SEGV_CORE]));
    let mut lines = stdout.lines();
    let banner = lines.next().unwrap_or_default();
    assert!(
        banner.starts_with("opened core dump ") && banner.contains("of crash-gcc-o0 (process "),
        "{stdout}"
    );
    assert_eq!(
        lines.next(),
        Some("process terminated by SIGSEGV (SEGV_MAPERR) at 0x0 (0xb)")
    );
    assert!(!stdout.contains("warning"), "{stdout}");

    let missing = microscope(&[
        "debug",
        "--core",
        "build/test-programs/core-missing-library/crash.core",
    ]);
    let stderr = String::from_utf8_lossy(&missing.stderr).into_owned();
    assert!(
        stderr.contains("core-missing-library/libcrash.so is missing; its frames and unsaved memory are unavailable"),
        "{stderr}"
    );
    assert!(!assert_success(missing).contains("warning"));
    let batch = microscope(&[
        "debug",
        "--core",
        "build/test-programs/core-missing-library/crash.core",
        "--batch",
    ]);
    assert!(String::from_utf8_lossy(&batch.stderr).contains("libcrash.so is missing"));
    assert_eq!(assert_success(batch), "");
}

#[test]
fn static_inspection_and_inlined_disassembly_work_without_run() {
    let stacks = fixture("build/test-programs/profile-stacks-gcc-o0");
    let stacks = stacks.to_string_lossy();
    let static_disas = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &stacks,
        "-e",
        "address leaf",
        "-e",
        "disassemble leaf",
    ]));
    assert!(static_disas.contains("leaf: 0x"), "{static_disas}");
    assert!(
        static_disas.contains("function leaf in profile-stacks-gcc-o0:"),
        "{static_disas}"
    );
    assert!(static_disas.contains("profile-stacks.c:"), "{static_disas}");

    let types = fixture("build/test-programs/function-types-gcc-o0");
    let types = types.to_string_lossy();
    let static_types = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &types,
        "-e",
        "ptype struct callbacks",
        "-e",
        "whatis callbacks",
    ]));
    assert!(
        static_types.contains("struct callbacks {"),
        "{static_types}"
    );
    assert!(static_types.contains("on_event"), "{static_types}");
    assert!(static_types.contains("type = callbacks"), "{static_types}");

    let inline = fixture("build/test-programs/inline-gcc-o2");
    let inline = inline.to_string_lossy();
    let static_inlined = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &inline,
        "-e",
        "disassemble branchy",
    ]));
    assert!(
        static_inlined.contains("function branchy (inlined into caller) in inline-gcc-o2:"),
        "{static_inlined}"
    );

    let live_inlined = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &inline,
        "-e",
        "tbreak main",
        "-e",
        "run",
        "-e",
        "disassemble branchy",
    ]));
    assert!(
        live_inlined.contains("function branchy (inlined into caller) in inline-gcc-o2:"),
        "{live_inlined}"
    );
}

#[test]
fn ptype_layout_star_address_breakpoints_and_filtered_registers() {
    // 7A: ptype/o and ptype /o show byte offsets, sizes, padding holes, and total size.
    let vars = fixture("build/test-programs/expressions-c-gcc-o0-pie");
    let vars = vars.to_string_lossy();
    let layout = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &vars,
        "-e",
        "ptype/o struct inner",
        "-e",
        "ptype /o struct inner",
    ]));
    assert!(layout.contains("/* 0x00 (2) */ short int s;"), "{layout}");
    assert!(layout.contains("/* 0x02 (6) */  /* padding */"), "{layout}");
    assert!(
        layout.contains("/* 0x08 (8) */ long long int ll;"),
        "{layout}"
    );
    assert!(layout.contains("/* total size: 16 */"), "{layout}");

    // 7B & 7C: tbreak *0xADDR and registers <name...> / groups.
    let stacks = fixture("build/test-programs/profile-stacks-gcc-o0");
    let stacks = stacks.to_string_lossy();
    let addr_out = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &stacks,
        "-e",
        "tbreak main",
        "-e",
        "run",
        "-e",
        "address leaf",
    ]));
    let leaf_addr = addr_out
        .lines()
        .find_map(|line| line.strip_prefix("leaf: "))
        .expect("leaf address")
        .trim();

    let star_and_regs = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &stacks,
        "-e",
        "tbreak main",
        "-e",
        "run",
        "-e",
        &format!("tbreak *{leaf_addr}"),
        "-e",
        "registers rax rdx",
        "-e",
        "registers gp",
        "-e",
        "registers all",
    ]));
    assert!(
        star_and_regs.contains("temporary breakpoint 2 set at leaf"),
        "{star_and_regs}"
    );
    let reg_count = star_and_regs
        .lines()
        .filter(|line| line.starts_with("rax ") || line.starts_with("rdx "))
        .count();
    assert!(reg_count >= 2, "{star_and_regs}");
    assert!(star_and_regs.contains("rip "), "{star_and_regs}");
}

/// `select!` and `join!` put their own code into the function that waits.
#[test]
fn a_task_that_waits_in_a_macro_shows_a_line_of_its_function() {
    let source = "tests/fixtures/rust/tokio/cancel/src/main.rs";
    let line = |text: &str| support::source_line(source, text);
    let stop = format!("break {source}:{}", line("// STOP: macros"));

    for build in ["tokio-cancel-o0", "tokio-cancel-o3"] {
        let program = format!("build/test-programs/{build}");
        let stdout = batch(&["--", &program, "macros"], &[&stop, "run", "tasks"]);
        for (function, line) in [
            ("selecting", line("async fn selecting(")),
            ("joining", line("async fn joining(")),
            ("waiting", line("// AWAIT: waiting")),
        ] {
            let place = format!("{function} at {source}:{line} — ");
            assert!(stdout.contains(&place), "{build}: {place}{stdout}");
        }
    }
}

#[test]
fn a_go_program_that_starts_others_takes_breakpoints_for_them() {
    let stdout = batch(
        &["build/test-programs/exec-go-o0"],
        &["break in_the_next_program"],
    );
    assert_in_order(
        &stdout,
        &["breakpoint 1 set, pending", "may execute one that does"],
    );

    let output = batch_output(
        &["build/test-programs/steps-go-o0"],
        &["break in_the_next_program"],
    );
    assert!(!output.status.success(), "a program that starts none");
}

#[test]
fn a_backtrace_folds_the_library_that_calls_the_program_back() {
    let source = "tests/fixtures/go/library/main.go";
    let line = support::source_line(source, "// INTO: sort.Slice");
    let stdout = batch(
        &["build/test-programs/library-go-o0"],
        &[&format!("break {source}:{line}"), "run", "backtrace"],
    );
    assert_in_order(
        &stdout,
        &[
            "in main.main.func1",
            "3 frames of the library; `bt -r` shows them",
            "in main.main ",
        ],
    );
}

#[test]
fn go_run_bare_main_go_breakpoint_does_not_match_go_toolchain_main_go() {
    let scratch = support::ScratchDir::new("cli-go-run-main");
    std::fs::write(
        scratch.path().join("go.mod"),
        "module example.com/hello\n\ngo 1.26\n",
    )
    .expect("write go.mod");
    std::fs::write(
        scratch.path().join("main.go"),
        "\
package main

import \"fmt\"

func main() {
\tfmt.Println(42)
}
",
    )
    .expect("write main.go");

    let output = std::process::Command::new(support::microscope_bin())
        .current_dir(scratch.path())
        .args([
            "debug",
            "--batch",
            "--no-config",
            "-e",
            "break main.go:6",
            "-e",
            "quit",
            "--",
            "go",
            "run",
            ".",
        ])
        .output()
        .expect("run microscope debug go run .");
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success(),
        "break main.go:6 with `go run .` must not fail against cmd/go/main.go:\n{combined}"
    );
    assert!(
        combined.contains("pending"),
        "expected breakpoint on ./main.go to stay pending for the launched program:\n{combined}"
    );
    assert!(
        !combined.contains("has no code"),
        "must not match cmd/go/main.go:\n{combined}"
    );

    let follow = std::process::Command::new(support::microscope_bin())
        .current_dir(scratch.path())
        .args([
            "debug",
            "--batch",
            "--no-config",
            "--follow=children",
            "-e",
            "break main.go:6",
            "-e",
            "run",
            "-e",
            "where",
            "-e",
            "continue",
            "--",
            "go",
            "run",
            ".",
        ])
        .output()
        .expect("run microscope debug --follow=children go run .");
    let follow_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&follow.stdout),
        String::from_utf8_lossy(&follow.stderr)
    );
    assert!(
        follow.status.success()
            && follow_combined.contains("main.go:6")
            && follow_combined.contains("42"),
        "expected --follow=children with `go run .` to bind and hit ./main.go:6:\n{follow_combined}"
    );
}
