use super::*;

fn parse(kind: FileKind, text: &str) -> Result<File, ConfigError> {
    File::parse(kind, PathBuf::from("/p/config.toml"), text.to_owned())
}

fn error(kind: FileKind, text: &str) -> String {
    parse(kind, text).expect_err("an invalid file").to_string()
}

#[test]
fn the_defaults_file_documents_exactly_the_defaults() {
    let parsed = parse(FileKind::User, DEFAULTS).expect("the defaults parse");
    let config: Config = parsed.table.try_into().expect("the defaults deserialize");
    assert_eq!(config, Config::default());

    let commented = parse(FileKind::User, &commented_defaults()).expect("comments parse");
    assert!(commented.table.is_empty(), "{:?}", commented.table);
}

#[test]
fn errors_name_their_position_and_suggest_the_nearest_key_or_value() {
    assert_eq!(
        error(
            FileKind::User,
            "[ui]\nprompt = \"> \"\ncolour = \"never\"\n"
        ),
        "/p/config.toml:3:1: unknown key 'colour' in [ui]; did you mean 'color'?"
    );
    assert_eq!(
        error(FileKind::User, "[uii]\n"),
        "/p/config.toml:1:2: unknown table or key 'uii'; did you mean 'ui'?"
    );
    assert_eq!(
        error(FileKind::User, "[ui]\ncolor = \"alwyas\"\n"),
        "/p/config.toml:2:9: unknown value 'alwyas' for ui.color; did you mean 'always'? \
         (expected auto, always, never)"
    );
    assert_eq!(
        error(FileKind::User, "[source]\ntab-width = 0\n"),
        "/p/config.toml:2:13: source.tab-width: 0 is out of range; expected 1 to 16"
    );
    assert_eq!(
        error(FileKind::User, "[print]\nwidth = \"wide\"\n"),
        "/p/config.toml:2:9: print.width: unknown value 'wide'; expected \"terminal\" or a column count"
    );
    assert_eq!(
        error(FileKind::User, "[theme]\nvalue = \"blod\"\n"),
        "/p/config.toml:2:9: theme.value: unknown style word 'blod'; use a color (red, \
         bright-red, 0-255, #rrggbb), bold, dim, italic, underline, reverse, or on COLOR"
    );
    assert_eq!(
        error(FileKind::User, "[signals]\nSIGUSR = \"nostop\"\n"),
        "/p/config.toml:2:1: unknown signal 'SIGUSR' in [signals]; did you mean 'SIGUSR1' or 'SIGUSR2'?"
    );
    assert_eq!(
        error(FileKind::User, "[aliases]\np = \"print\"\n"),
        "/p/config.toml:2:1: the alias 'p' would hide the command print"
    );
    assert_eq!(
        error(FileKind::Project, "[projects]\ntrust = \"always\"\n"),
        "/p/config.toml:1:2: [projects] may be set only in the user's file, so a project cannot trust itself"
    );
    assert_eq!(
        error(FileKind::User, "[ui\n"),
        "/p/config.toml:1:4: unclosed table, expected `]`"
    );
}

fn file(kind: FileKind, text: &str) -> File {
    let mut file = parse(kind, text).expect("a valid file");
    file.path = PathBuf::from(format!("/{}.toml", kind.name()));
    file
}

fn files(read: Vec<File>) -> Files {
    Files {
        root: PathBuf::from("/p"),
        user: None,
        project: PathBuf::from("/p/.microscope/config.toml"),
        local: PathBuf::from("/p/.microscope/config.local.toml"),
        enabled: true,
        read,
        overrides: Vec::new(),
    }
}

#[test]
fn layers_merge_key_by_key_startup_accumulates_and_launches_merge_by_name() {
    let files = files(vec![
        file(
            FileKind::User,
            "[print]\nstyle = \"pretty\"\nmax-depth = 8\n[startup]\ncommands = [\"handle SIGPIPE nostop\"]\n",
        ),
        file(
            FileKind::Project,
            "[print]\nstyle = \"compact\"\n[stop]\nshow = [\"source\", \"locals\"]\n\
             [startup]\ncommands = [\"break main\"]\n\
             [[launch]]\nname = \"server\"\nprogram = \"build/server\"\nargs = [\"--port\", \"80\"]\n\
             [[launch]]\nname = \"other\"\nprogram = \"build/other\"\n",
        ),
        file(
            FileKind::Local,
            "[stop]\nshow = [\"locals\"]\n[[launch]]\nname = \"server\"\nargs = [\"--port\", \"8080\"]\n",
        ),
    ]);
    let settings = files.settings(true).expect("valid settings");
    let config = &settings.config;
    assert_eq!(config.print.style, PrintStyle::Compact);
    assert_eq!(config.print.max_depth, 8);
    assert_eq!(config.stop.show, [Section::Locals]);
    assert_eq!(
        settings
            .startup
            .iter()
            .map(|command| command.text.as_str())
            .collect::<Vec<_>>(),
        ["handle SIGPIPE nostop", "break main"]
    );
    let server = settings.launch("server").expect("merged launch");
    assert_eq!(server.program.as_deref(), Some(Path::new("build/server")));
    assert_eq!(server.args, ["--port", "8080"]);
    assert!(settings.launch("other").is_ok());
    assert_eq!(
        settings.launch("sever").expect_err("a misspelling"),
        "no launch configuration is named 'sever'; did you mean 'server'?"
    );
    assert_eq!(
        settings.origin("print.max-depth").to_string(),
        "user /user.toml"
    );
    assert_eq!(
        settings.origin("launch.server.args").to_string(),
        "local /local.toml"
    );
    assert_eq!(
        settings.origin("launch.server.program").to_string(),
        "project /project.toml"
    );
    assert_eq!(settings.origin("ui.color"), Origin::Default);

    let untrusted = files.settings(false).expect("valid settings");
    assert_eq!(untrusted.startup.len(), 1);
    assert!(untrusted.config.launch.is_empty());
    assert_eq!(untrusted.config.stop.show, [Section::Locals]);
    assert!(
        files
            .acting()
            .is_some_and(|acting| acting.contains("break main"))
    );
}

#[test]
fn launch_configurations_must_name_one_coherent_target() {
    let refused = |text: &str| {
        files(vec![file(FileKind::Project, text)])
            .settings(true)
            .expect_err("an incoherent launch")
            .to_string()
    };

    assert_eq!(
        refused("[[launch]]\nname = \"a\"\nattach = 4\ncore = \"core\"\n"),
        "/project.toml: launch configuration 'a' sets both attach and core; choose one"
    );
    assert_eq!(
        refused("[[launch]]\nname = \"a\"\nattach = \"server\"\nargs = [\"x\"]\n"),
        "/project.toml: launch configuration 'a' sets args, which only a launched program takes"
    );
    assert_eq!(
        refused("[[launch]]\nname = \"a\"\n"),
        "/project.toml: launch configuration 'a' sets none of program, attach, and core"
    );
    assert_eq!(
        error(
            FileKind::Project,
            "[[launch]]\nname = \"a\"\nprogram = \"x\"\n[[launch]]\nname = \"a\"\nprogram = \"y\"\n"
        ),
        "/p/config.toml:4:1: two launch configurations are named 'a'"
    );
}

#[test]
fn set_takes_toml_values_and_plain_text_and_refuses_what_no_setting_takes() {
    let set = |text: &str| parse_override(text).map(|set| set.value);
    let refused = |text: &str| parse_override(text).expect_err("a refused --set");

    assert_eq!(
        set("record.stack-bytes=4096"),
        Ok(toml::Value::Integer(4096))
    );
    assert_eq!(set("disassembly.syntax=att"), Ok("att".into()));
    assert_eq!(set("ui.prompt=> "), Ok("> ".into()));

    // A number where text is wanted is read as the text.
    assert_eq!(set("record.segment=10"), Ok("10".into()));

    assert_eq!(
        refused("print.radix=7"),
        "unknown variant `7`, expected `decimal` or `hexadecimal`"
    );
    assert_eq!(
        refused("record.stack-bytes=70000"),
        "stack-bytes is at most 65528, the most stack perf copies per sample"
    );
    assert_eq!(
        refused("record.stack-bytes=abc"),
        "invalid type: string \"abc\", expected u32"
    );
    assert!(refused("nope.key=1").starts_with("unknown field `nope`"));
    assert!(refused("record.nope=1").starts_with("unknown field `nope`"));
    assert_eq!(
        refused("launch.name=x"),
        "[launch] is set in a settings file, not by --set"
    );
    assert!(refused("record.stack-bytes").starts_with("expected KEY=VALUE"));
}

#[test]
fn trust_asks_until_answered_and_end_of_input_declines() {
    let ask = |typed: &str| {
        let mut output = Vec::new();
        let answer = ask_trust(
            Path::new("/p"),
            "[project.startup]\ncommands = [\"run\"]\n",
            &mut typed.as_bytes(),
            &mut output,
        )
        .expect("in-memory streams");
        (answer, String::from_utf8(output).expect("UTF-8"))
    };

    let (answer, shown) = ask("maybe\nYes\n");
    assert_eq!(answer, Answer::Yes);
    assert!(shown.contains("    commands = [\"run\"]"), "{shown}");
    assert!(shown.contains("Answer yes, once, or no."), "{shown}");
    assert_eq!(ask("o\n").0, Answer::Once);
    assert_eq!(ask("\n").0, Answer::No);
    assert_eq!(ask("").0, Answer::No);
}
