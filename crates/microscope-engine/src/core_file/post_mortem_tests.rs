use super::*;

#[test]
fn unproven_candidates_follow_the_identity_policy_in_order_of_usability() {
    let candidate = |path: &str, rejection| Rejected {
        path: PathBuf::from(path),
        rejection,
    };

    let unplaced = || Rejection::Unplaced("unplaced".to_owned());
    let mismatch = |file| Rejection::Mismatch(file, format!("{file} differs"));
    let mixed = || {
        vec![
            candidate("/a", unplaced()),
            candidate("/b", mismatch("b")),
            candidate("/c", Rejection::Unverifiable("c")),
            candidate("/d", Rejection::Unverifiable("d")),
        ]
    };

    let mismatched = || {
        vec![
            candidate("/a", unplaced()),
            candidate("/b", mismatch("b")),
            candidate("/c", mismatch("c")),
        ]
    };

    let only_unplaced = || vec![candidate("/a", unplaced())];

    assert!(matches!(choose_unproven::<()>(Vec::new(), false), Ok(None)));
    assert!(matches!(choose_unproven::<()>(Vec::new(), true), Ok(None)));

    assert!(matches!(
        choose_unproven(mixed(), true),
        Ok(Some(("c", ModuleIdentity::Unverified)))
    ));
    assert!(matches!(
        choose_unproven(mismatched(), true),
        Ok(Some(("b", ModuleIdentity::Mismatched { detail }))) if &*detail == "b differs"
    ));
    assert!(matches!(
        choose_unproven(only_unplaced(), true),
        Err(Error::CoreModuleUnplaceable { path, .. }) if path == Path::new("/a")
    ));

    assert!(matches!(
        choose_unproven(mixed(), false),
        Err(Error::CoreModuleUnverified { path }) if path == Path::new("/c")
    ));
    assert!(matches!(
        choose_unproven(mismatched(), false),
        Err(Error::CoreModuleMismatch { path, detail })
            if path == Path::new("/b") && detail == "b differs"
    ));
    assert!(matches!(
        choose_unproven(only_unplaced(), false),
        Err(Error::CoreModuleMismatch { path, detail })
            if path == Path::new("/a") && detail == "unplaced"
    ));
}

#[test]
fn post_mortem_rejects_launch_by_exec() {
    let (reply, mut receiver) = tokio::sync::oneshot::channel();
    crate::protocol::ControlRequest::LaunchByExec {
        process_id: crate::ProcessId::new(1),
        stop_at_entry: false,
        release: Box::new(|| {}),
        reply,
    }
    .reject_post_mortem();
    assert!(matches!(
        receiver.try_recv(),
        Ok(Err(Error::PostMortemTarget))
    ));
}

#[test]
fn elf_core_architecture_check_is_independent_of_host_arch() {
    assert!(
        crate::debug_info::check_architecture_for(
            crate::TargetDescription::X86_64,
            crate::Architecture::X86_64,
        )
        .is_ok()
    );
    assert!(
        crate::debug_info::check_architecture_for(
            crate::TargetDescription::AARCH64_MACOS,
            crate::Architecture::X86_64,
        )
        .is_err()
    );
}
