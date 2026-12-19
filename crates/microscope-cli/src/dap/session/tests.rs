use microscope_engine::VirtualAddress;

use super::super::breakpoints::State;
use super::types::*;
use super::*;

fn request(seq: u64, command: &str, arguments: Value) -> Inbound {
    Inbound::Request {
        seq: seq.into(),
        command: command.to_owned(),
        arguments,
    }
}

#[tokio::test]
async fn a_reverse_request_after_the_connection_closed_fails_at_once() {
    let (outgoing, _messages) = mpsc::channel(8);
    let client = Client::new(outgoing);
    client.responses().lock().expect("responses").close();
    let request = client.request("runInTerminal", json!({}));
    let result = tokio::time::timeout(std::time::Duration::from_secs(1), request)
        .await
        .expect("the request fails without waiting for an answer");
    assert!(result.is_err());
}

#[tokio::test]
async fn a_resolved_runtime_location_is_pending_until_arming_recovers() {
    let (outgoing, _messages) = mpsc::channel(8);
    let mut session = Session::new(Client::new(outgoing), Cancelled::default());
    let location =
        microscope_engine::BreakpointLocation::Managed(microscope_engine::ManagedLocation {
            runtime: microscope_engine::RuntimeId::new(1),
            place: microscope_engine::ManagedPlace::Line {
                path: "app.scripted".into(),
                line: 3,
            },
        });
    let mut breakpoint = microscope_engine::Breakpoint {
        id: microscope_engine::BreakpointId::new(1),
        spec: microscope_engine::BreakpointSpec::Function("managed".into()),
        locations: Arc::from([microscope_engine::ResolvedBreakpointLocation {
            location: location.clone(),
            code_instances: Arc::from([]),
            library: None,
        }]),
        pending_locations: Arc::from([microscope_engine::PendingBreakpointLocation {
            location,
            reason: "waiting for a runtime acknowledgement".into(),
        }]),
        pending_reason: None,
        hit_condition: None,
        condition: None,
        log_message: None,
        hit_count: 0,
        enabled: true,
        temporary: false,
    };
    assert!(
        matches!(super::traps::state_of(&mut session, &breakpoint).await,
        State::Pending { message, .. } if message.contains("runtime acknowledgement"))
    );
    breakpoint.enabled = false;
    assert!(matches!(
        super::traps::state_of(&mut session, &breakpoint).await,
        State::Disabled { .. }
    ));
    breakpoint.enabled = true;
    let mut locations = breakpoint.locations.to_vec();
    locations.push(microscope_engine::ResolvedBreakpointLocation {
        location: microscope_engine::BreakpointLocation::Virtual(VirtualAddress::new(0x1234)),
        code_instances: Arc::from([]),
        library: None,
    });
    breakpoint.locations = locations.into();
    assert!(matches!(
        super::traps::state_of(&mut session, &breakpoint).await,
        State::Resolved { message: Some(message), .. } if message.contains("some locations pending") && message.contains("runtime acknowledgement")
    ));
    breakpoint.pending_locations = Arc::from([]);
    assert!(matches!(
        super::traps::state_of(&mut session, &breakpoint).await,
        State::Resolved { .. }
    ));
}

#[test]
fn resuming_cancels_queued_inspections_but_not_console_commands() {
    let (outgoing, _messages) = mpsc::channel(8);
    let mut session = Session::new(Client::new(outgoing), Cancelled::default());
    session.queue.extend([
        request(2, "stackTrace", json!({"threadId": 1})),
        request(
            3,
            "evaluate",
            json!({"expression": "break f", "context": "repl"}),
        ),
        request(
            4,
            "evaluate",
            json!({"expression": "x", "context": "hover"}),
        ),
        request(5, "setBreakpoints", json!({})),
        request(6, "variables", json!({"variablesReference": 7})),
    ]);
    session.cancel_inspections();
    let kinds = session
        .queue
        .iter()
        .map(|message| match message {
            Inbound::Request { seq, .. } => format!("keep {seq}"),
            Inbound::Cancelled { seq, command } => format!("cancel {seq} {command}"),
            Inbound::Malformed { .. } => "malformed".to_owned(),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        [
            "cancel 2 stackTrace",
            "keep 3",
            "cancel 4 evaluate",
            "keep 5",
            "cancel 6 variables",
        ]
    );

    session
        .cancelled
        .lock()
        .expect("lock")
        .insert("9".to_owned());
    assert!(!session.take_cancellation(&json!("9")));
    assert!(session.take_cancellation(&json!(9)));
    assert!(!session.take_cancellation(&json!(9)));
}

#[test]
fn try_recv_past_lag_preserves_retained_tail_events_after_overflow() {
    let (tx, mut rx) = broadcast::channel::<u32>(4);
    for seq in 1..=7 {
        let _ = tx.send(seq);
    }
    let drained: Vec<u32> = std::iter::from_fn(|| try_recv_past_lag(&mut rx)).collect();
    assert_eq!(drained, vec![4, 5, 6, 7]);
}
