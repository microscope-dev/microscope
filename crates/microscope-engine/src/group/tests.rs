use super::driver::Internal;
use super::*;
use crate::backend::GroupNotice;
use crate::{DebuggerEvent, ExceptionDisposition, InferiorState, ResumeScope};

fn attaching(state: MemberState) -> Shared {
    Shared {
        members: Mutex::new(vec![Member {
            number: 1,
            process: None,
            parent: None,
            executed: None,
            command: String::new(),
            state,
        }]),
        handles: Mutex::default(),
        copies: Mutex::default(),
        unfollowed: AtomicBool::default(),
        unmirrored: AtomicBool::default(),
        last_stop: Mutex::default(),
    }
}

#[tokio::test]
async fn a_group_keeps_what_it_could_not_follow() {
    let (mut driver, _received) = driver(StopScope::Group);
    let handle = GroupHandle {
        shared: Arc::clone(&driver.shared),
        commands: mpsc::unbounded_channel().0,
        events: driver.events.clone(),
        root: driver.root.clone(),
        stops: StopScope::Group,
    };
    assert!(!handle.missed_a_process() && !handle.missed_a_breakpoint_change());

    driver
        .notice(GroupNotice::Unfollowed {
            process: ProcessId::new(4321),
            program: PathBuf::from("/bin/elsewhere"),
            reason: "not an executable it can load".into(),
        })
        .await;
    assert!(handle.missed_a_process());
    assert!(!handle.missed_a_breakpoint_change());

    driver.emit(GroupEvent::BreakpointNotMirrored {
        member: 2,
        breakpoint: BreakpointId::new(1),
        reason: "the member ended".to_owned(),
    });
    assert!(handle.missed_a_breakpoint_change());
}

async fn attach_answer(
    events: &mut broadcast::Receiver<GroupEvent>,
    root: MemberState,
) -> Result<()> {
    let hour = std::time::Duration::from_secs(3600);
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        attach_seen(events, &attaching(root), hour),
    )
    .await
    .expect("the attach is answered at once")
}

#[tokio::test]
async fn an_attach_ends_at_the_group_stop_and_fails_if_the_process_ends() {
    let cases = [
        (
            GroupEvent::GroupStopped {
                member: 1,
                stop: crate::StopId::new(1),
                execution: None,
                reason: StopReason::Pause,
            },
            true,
        ),
        (GroupEvent::GroupExited, false),
        (GroupEvent::MemberLost { member: 1 }, false),
    ];
    for (event, done) in cases {
        let (sender, mut events) = broadcast::channel(4);
        sender.send(event.clone()).expect("send the event");
        let attached = attach_answer(&mut events, MemberState::Running).await;
        assert_eq!(attached.is_ok(), done, "{event:?}: {attached:?}");
        if !done {
            assert!(
                matches!(attached, Err(Error::AttachFailed(_))),
                "{attached:?}"
            );
        }
    }
}

#[tokio::test]
async fn an_attach_whose_events_fell_behind_reads_the_roots_state() {
    let cases = [
        (MemberState::Stopped(StopReason::Pause), true),
        (MemberState::Exited(crate::ExitStatus::Code(0)), false),
        (MemberState::Lost, false),
    ];
    for (state, done) in cases {
        let (sender, mut events) = broadcast::channel(1);
        for member in [2, 3] {
            sender
                .send(GroupEvent::MemberDetached { member })
                .expect("send the event");
        }
        let attached = attach_answer(&mut events, state.clone()).await;
        assert_eq!(attached.is_ok(), done, "{state:?}: {attached:?}");
    }
}

#[tokio::test]
async fn an_attach_the_group_never_sees_stop_times_out() {
    for lagged in [false, true] {
        let (sender, mut events) = broadcast::channel(1);
        if lagged {
            for member in [2, 3] {
                sender
                    .send(GroupEvent::MemberDetached { member })
                    .expect("send the event");
            }
        }
        let attached = attach_seen(
            &mut events,
            &attaching(MemberState::Running),
            std::time::Duration::from_millis(20),
        )
        .await;
        assert!(
            matches!(attached, Err(Error::AttachFailed(_))),
            "lagged {lagged}: {attached:?}"
        );
        drop(sender);
    }
}

fn driver(scope: StopScope) -> (Driver, broadcast::Receiver<GroupEvent>) {
    driver_of("fork", scope)
}

fn driver_of(program: &str, scope: StopScope) -> (Driver, broadcast::Receiver<GroupEvent>) {
    let root = Debugger::new(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs")
            .join(program),
    )
    .expect("make the root session");
    let shared = Arc::new(Shared {
        members: Mutex::default(),
        handles: Mutex::default(),
        copies: Mutex::default(),
        unfollowed: AtomicBool::default(),
        unmirrored: AtomicBool::default(),
        last_stop: Mutex::default(),
    });
    let (events, received) = broadcast::channel(crate::event_capacity());
    (Driver::new(shared, events, root, scope), received)
}

async fn next_group_stop(
    driver: &mut Driver,
    received: &mut broadcast::Receiver<GroupEvent>,
) -> GroupEvent {
    let served = async {
        loop {
            while let Ok(event) = received.try_recv() {
                if matches!(
                    event,
                    GroupEvent::GroupStopped { .. } | GroupEvent::GroupExited
                ) {
                    return event;
                }
            }
            match driver.internal.1.recv().await.expect("the members' events") {
                Internal::Event(member, event) => driver.event(member, event).await,
                Internal::PauseFailed(member) => driver.paused(member, None),
                Internal::Lagged(member) => driver.resync(member).await,
                Internal::Ended(member) => driver.ended(member),
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), served)
        .await
        .expect("the group stops in time")
}

fn at(member: MemberNumber, stop: u64, reason: StopReason) -> MemberStop {
    MemberStop {
        member,
        stop: crate::StopId::new(stop),
        reason,
    }
}

fn breakpoint_stop() -> StopReason {
    StopReason::Breakpoint {
        address: Some(crate::VirtualAddress::new(0x1234)),
        hits: Arc::from([crate::BreakpointHit {
            breakpoint: BreakpointId::new(1),
            hit_count: 1,
        }]),
    }
}

#[tokio::test]
async fn a_resume_while_the_group_stops_waits_for_the_pauses_under_way() {
    let (mut driver, mut received) = driver(StopScope::Group);
    driver.stops.phase = Phase::Stopping {
        first: Some(at(2, 1, breakpoint_stop())),
        waiting: BTreeSet::from([1]),
        paused: vec![(2, crate::StopId::new(1))],
        was_stopped: false,
    };
    let (reply, resumed) = oneshot::channel();

    driver.resume(Command::ResumeAll(None, reply)).await;
    driver.stopped(at(1, 1, StopReason::Pause));
    driver.after_internal().await;

    assert_eq!(
        received.try_recv().expect("the group stop"),
        GroupEvent::GroupStopped {
            member: 2,
            stop: crate::StopId::new(1),
            execution: None,
            reason: breakpoint_stop(),
        }
    );
    assert!(
        received.try_recv().is_err(),
        "the pause under way stops nothing more"
    );
    assert!(resumed.await.is_ok(), "the resume is answered");
    assert!(driver.stops.is_running(), "the group runs");
    tokio::time::timeout(std::time::Duration::from_secs(5), driver.shutdown())
        .await
        .expect("end the root session in time")
        .expect("end the root session");
}

#[tokio::test]
async fn a_continue_leaves_a_stop_the_group_has_not_seen() {
    let (mut driver, mut received) = driver_of("basic", StopScope::Group);
    let root = driver.root.clone();
    let breakpoint = root
        .add_breakpoint(crate::BreakpointSpec::Function(
            "breakpoint_target".to_owned(),
        ))
        .await
        .expect("add the breakpoint");
    root.launch_with(crate::LaunchOptions::default())
        .await
        .expect("launch the root");
    next_group_stop(&mut driver, &mut received).await;

    let InferiorState::Stopped {
        process_id,
        thread_id,
        stop_id: shown,
        ..
    } = root.snapshot().await.expect("the root's state").inferior
    else {
        panic!("the root is not at its breakpoint");
    };
    root.remove_breakpoint(breakpoint.id)
        .await
        .expect("remove the breakpoint");

    let mut own = root.subscribe();
    root.start_step(
        shown,
        thread_id,
        crate::StackFrameId::INNERMOST,
        crate::StepKind::Instruction,
        ResumeScope::Process(process_id),
        ExceptionDisposition::Pass,
    )
    .await
    .expect("step the root");
    let stepped = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Ok(DebuggerEvent::InferiorStopped { stop_id, .. }) = own.recv().await {
                return stop_id;
            }
        }
    })
    .await
    .expect("the step stops in time");
    let _ = driver.continue_all(None).await;

    assert_eq!(
        next_group_stop(&mut driver, &mut received).await,
        GroupEvent::GroupStopped {
            member: 1,
            stop: stepped,
            execution: None,
            reason: StopReason::Step {
                kind: crate::StepKind::Instruction,
            },
        }
    );
    let now = root.snapshot().await.expect("the root's state").inferior;
    assert!(
        matches!(now, InferiorState::Stopped { stop_id, .. } if stop_id == stepped),
        "the group reports the step's stop {stepped:?}, and the root is {now:?}"
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), driver.shutdown())
        .await
        .expect("end the root session in time")
        .expect("end the root session");
}

#[tokio::test]
async fn a_continue_drops_a_queued_stop_its_member_has_left() {
    let (mut driver, mut received) = driver_of("basic", StopScope::Group);
    let root = driver.root.clone();
    let breakpoint = root
        .add_breakpoint(crate::BreakpointSpec::Function(
            "breakpoint_target".to_owned(),
        ))
        .await
        .expect("add the breakpoint");
    root.launch_with(crate::LaunchOptions::default())
        .await
        .expect("launch the root");
    let GroupEvent::GroupStopped { reason: hit, .. } =
        next_group_stop(&mut driver, &mut received).await
    else {
        panic!("the root did not stop");
    };
    let InferiorState::Stopped {
        process_id,
        thread_id,
        stop_id: shown,
        ..
    } = root.snapshot().await.expect("the root's state").inferior
    else {
        panic!("the root is not at its breakpoint");
    };
    root.remove_breakpoint(breakpoint.id)
        .await
        .expect("remove the breakpoint");

    driver.stops.pending.push_back(MemberStop {
        member: 1,
        stop: shown,
        reason: hit,
    });

    root.start_step(
        shown,
        thread_id,
        crate::StackFrameId::INNERMOST,
        crate::StepKind::Instruction,
        ResumeScope::Process(process_id),
        ExceptionDisposition::Pass,
    )
    .await
    .expect("step the root");
    let stepped = next_group_stop(&mut driver, &mut received).await;
    assert!(
        matches!(
            stepped,
            GroupEvent::GroupStopped {
                member: 1,
                stop,
                execution: None,
                reason: StopReason::Step {
                    kind: crate::StepKind::Instruction,
                },
            } if stop != shown
        ),
        "{stepped:?}"
    );

    driver.continue_all(None).await.expect("continue the group");
    assert_eq!(
        next_group_stop(&mut driver, &mut received).await,
        GroupEvent::GroupExited,
        "the queued breakpoint stop was reported though the root left it"
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), driver.shutdown())
        .await
        .expect("end the root session in time")
        .expect("end the root session");
}

#[tokio::test]
async fn a_resume_leaves_every_earlier_stop_behind() {
    let (mut driver, mut received) = driver_of("basic", StopScope::Group);
    let root = driver.root.clone();
    root.add_breakpoint(crate::BreakpointSpec::Function(
        "breakpoint_target".to_owned(),
    ))
    .await
    .expect("add the breakpoint");
    let mut own = root.subscribe();
    root.launch_with(crate::LaunchOptions::default())
        .await
        .expect("launch the root");

    loop {
        let Internal::Event(member, event) =
            driver.internal.1.recv().await.expect("the root's events")
        else {
            panic!("the root's session ended");
        };
        let launched = matches!(event, DebuggerEvent::InferiorLaunched { .. });
        assert!(
            !matches!(event, DebuggerEvent::InferiorStopped { .. }),
            "the root stopped before it launched"
        );
        driver.event(member, event).await;
        if launched {
            break;
        }
    }

    for _ in 0..2 {
        let stop = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(DebuggerEvent::InferiorStopped { stop_id, .. }) = own.recv().await {
                    return stop_id;
                }
            }
        })
        .await
        .expect("the root stops in time");
        let (reply, resumed) = oneshot::channel();
        driver
            .resume(Command::ResumeAll(Some((1, stop)), reply))
            .await;
        resumed
            .await
            .expect("the resume is answered")
            .expect("resume the root");
    }

    assert_eq!(
        next_group_stop(&mut driver, &mut received).await,
        GroupEvent::GroupExited,
        "the root ran to its exit"
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), driver.shutdown())
        .await
        .expect("end the root session in time")
        .expect("end the root session");
}

#[test]
fn a_pause_of_members_that_stop_alone_ends_with_their_stops() {
    let mut stops = Stops::new(StopScope::Process);
    assert_eq!(stops.pause_all(None, BTreeSet::from([1, 2])), None);
    assert_eq!(
        stops.stopped(at(1, 1, StopReason::Pause)),
        Some(StopAction::Report(at(1, 1, StopReason::Pause)))
    );
    assert_eq!(stops.paused(2, None), None, "member 2 never stopped");
    assert_eq!(
        stops.defer("continue"),
        Some("continue"),
        "a continue is served"
    );

    let mut stops = Stops::new(StopScope::Process);
    assert_eq!(stops.defer("continue"), Some("continue"));
    assert_eq!(stops.pause_all(None, BTreeSet::from([1])), None);
    assert_eq!(stops.paused(1, None), None, "member 1 never stopped");
}

#[test]
fn a_pause_of_the_group_names_a_member_that_stopped() {
    let mut stops = Stops::<()>::new(StopScope::Group);
    assert_eq!(stops.pause_all(None, BTreeSet::from([1, 2])), None);
    assert_eq!(stops.paused(1, None), None, "member 1's pause failed");
    assert_eq!(
        stops.stopped(at(2, 1, StopReason::Pause)),
        Some(StopAction::Report(at(2, 1, StopReason::Pause)))
    );

    let mut stops = Stops::<()>::new(StopScope::Group);
    assert_eq!(stops.pause_all(None, BTreeSet::from([1])), None);
    assert_eq!(stops.paused(1, None), None, "member 1's pause failed");
    assert!(stops.is_running(), "nothing stopped the group");
}

#[tokio::test]
async fn a_member_continued_alone_ends_a_pause_of_members_that_stop_alone() {
    let (mut driver, _received) = driver(StopScope::Process);
    driver.stops.phase = Phase::Stopped;

    driver
        .event(
            1,
            DebuggerEvent::InferiorContinued {
                revision: 1,
                process_id: ProcessId::new(2),
                execution_id: crate::ExecutionId::new(1),
                resumed: ResumeScope::Process(ProcessId::new(2)),
            },
        )
        .await;
    assert!(driver.stops.is_running(), "the group runs");
    tokio::time::timeout(std::time::Duration::from_secs(5), driver.shutdown())
        .await
        .expect("end the root session in time")
        .expect("end the root session");
}

#[test]
fn a_pause_during_a_group_stop_keeps_the_stop_it_is_for() {
    let mut stops = Stops::<()>::new(StopScope::Group);
    let breakpoint = at(1, 1, breakpoint_stop());
    assert_eq!(
        stops.stopped(breakpoint.clone()),
        Some(StopAction::PauseOthers(breakpoint.clone()))
    );
    assert_eq!(
        stops.pause_all(Some(breakpoint.clone()), BTreeSet::from([2, 4])),
        None
    );
    assert_eq!(stops.pause_all(None, BTreeSet::from([2, 4])), None);
    assert_eq!(stops.stopped(at(2, 1, StopReason::Pause)), None);
    assert_eq!(
        stops.stopped(at(4, 1, StopReason::Pause)),
        Some(StopAction::Report(breakpoint))
    );
}

#[tokio::test]
async fn a_stop_arriving_after_a_pause_failure_is_still_reported() {
    let (mut driver, mut received) = driver_of("basic", StopScope::Group);
    let root = driver.root.clone();
    root.add_breakpoint(crate::BreakpointSpec::Function(
        "breakpoint_target".to_owned(),
    ))
    .await
    .expect("add the breakpoint");
    driver.stops.phase = Phase::Stopping {
        first: Some(at(2, 1, StopReason::Pause)),
        waiting: BTreeSet::from([1, 3]),
        paused: vec![(2, crate::StopId::new(1))],
        was_stopped: false,
    };

    driver.paused(1, None);
    root.launch_with(crate::LaunchOptions::default())
        .await
        .expect("launch the root");
    loop {
        let Internal::Event(member, event) =
            driver.internal.1.recv().await.expect("the root's events")
        else {
            panic!("the root's session ended");
        };
        let stopped = matches!(event, DebuggerEvent::InferiorStopped { .. });
        driver.event(member, event).await;
        if stopped {
            break;
        }
    }
    driver.paused(3, None);
    assert_eq!(
        received.try_recv().expect("the first group stop"),
        GroupEvent::GroupStopped {
            member: 2,
            stop: crate::StopId::new(1),
            execution: None,
            reason: StopReason::Pause,
        }
    );

    tokio::time::timeout(std::time::Duration::from_secs(5), driver.continue_all(None))
        .await
        .expect("report the queued stop in time")
        .expect("report the queued stop");
    let coincident = received.try_recv().expect("the coincident breakpoint");
    assert!(
        matches!(
            coincident,
            GroupEvent::GroupStopped {
                member: 1,
                reason: StopReason::Breakpoint { .. },
                ..
            }
        ),
        "{coincident:?}"
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), driver.shutdown())
        .await
        .expect("end the root session in time")
        .expect("end the root session");
}
