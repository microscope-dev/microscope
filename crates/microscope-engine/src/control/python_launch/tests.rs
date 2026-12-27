use super::*;

#[test]
fn requests_wait_until_taken_or_withdrawn_and_the_directory_is_private() {
    let launch = PythonLaunch::create().expect("create the bootstrap");
    let directory = launch.directory.clone();
    let stat = std::fs::metadata(&directory).expect("the directory");
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&stat.permissions()) & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::read_to_string(directory.join("sitecustomize.py")).expect("the bootstrap"),
        SITECUSTOMIZE
    );

    launch
        .launched(ProcessId::new(42))
        .expect("name the process");
    assert_eq!(
        std::fs::read_to_string(directory.join("pid")).expect("the pid"),
        "42"
    );

    launch.request("/tmp/a.py").expect("request");
    launch.request("/tmp/b.py").expect("request");
    assert!(launch.withdraw("/tmp/b.py").expect("withdraw"));
    assert!(
        !launch.withdraw("/tmp/b.py").expect("withdraw again"),
        "a withdrawn request is gone"
    );
    assert!(launch.request("relative.py").is_err());
    assert!(launch.request("/tmp/two\nlines.py").is_err());

    let long = format!("/{}", "x".repeat(4000));
    let refused = (0..64).find_map(|_| launch.request(&long).err());
    assert!(
        refused.is_some_and(|reason| reason.contains("has not read")),
        "a full FIFO is refused"
    );

    drop(launch);
    assert!(!directory.exists(), "the directory goes with its owner");
}

#[test]
fn bootstrap_environment_is_prepared_on_every_launch() {
    let mut environment = vec![("PYTHONPATH".into(), Some("/mine".into()))];
    let launch = PythonLaunch::prepare(Path::new("/usr/bin/env"), &mut environment, false)
        .expect("prepare")
        .expect("a bootstrap for any launched executable");

    let value = |name: &str| {
        environment
            .iter()
            .rev()
            .find(|(set, _)| set == name)
            .and_then(|(_, value)| value.clone())
    };

    let mut path = launch.directory.as_os_str().to_owned();
    path.push(":/mine");
    assert_eq!(value("PYTHONPATH"), Some(path));
    assert_eq!(value(ORIGINAL_PATH), Some("1/mine".into()));
    assert_eq!(
        value(WAKE),
        Some(launch.directory.join("wake").into_os_string())
    );
    assert_eq!(value(FOLLOW), None);

    launch.request("/tmp/a.py").expect("request");
    launch.drain();
    assert!(
        !launch.withdraw("/tmp/a.py").expect("withdraw after drain"),
        "drain clears unread bootstrap requests across exec"
    );
}

#[test]
fn detects_cpython_flags_that_prevent_sitecustomize_bootstrap() {
    let encode = |args: &[&str]| {
        let mut bytes = Vec::new();
        for arg in args {
            bytes.extend_from_slice(arg.as_bytes());
            bytes.push(0);
        }
        bytes
    };

    assert_eq!(
        blocking_flag_in_cmdline(&encode(&["python3", "app.py"])),
        None
    );
    assert_eq!(
        blocking_flag_in_cmdline(&encode(&["python3", "-I", "app.py"])),
        Some('I')
    );
    assert_eq!(
        blocking_flag_in_cmdline(&encode(&["python3", "-E", "-m", "pkg"])),
        Some('E')
    );
    assert_eq!(
        blocking_flag_in_cmdline(&encode(&["python3", "-uS", "app.py"])),
        Some('S')
    );
    assert_eq!(
        blocking_flag_in_cmdline(&encode(&["python3", "-X", "dev", "-I", "app.py"])),
        Some('I')
    );
    assert_eq!(
        blocking_flag_in_cmdline(&encode(&["python3", "-W", "ignore", "-S", "app.py"])),
        Some('S')
    );
    assert_eq!(
        blocking_flag_in_cmdline(&encode(&["python3", "-Xdev", "app.py", "-I"])),
        None
    );
    assert_eq!(
        blocking_flag_in_cmdline(&encode(&["python3", "-c", "print('-I')"])),
        None
    );
    assert_eq!(
        blocking_flag_in_cmdline(&encode(&["python3", "-m", "pkg", "-E"])),
        None
    );
    assert_eq!(
        blocking_flag_in_cmdline(&encode(&["python3", "-W", "E", "app.py"])),
        None
    );
}
