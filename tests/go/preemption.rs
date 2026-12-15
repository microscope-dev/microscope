use microscope::{
    BreakpointSpec, DebuggerEvent, LineNumber, SignalPolicy, StepKind, StopReason, VirtualAddress,
};
use tokio::sync::broadcast::{Receiver, error::TryRecvError};

use crate::support::{self, Scenario};

const BUILDS: [&str; 3] = ["spin-go-o0", "spin-go-o2", STRIPPED];

const STRIPPED: &str = "spin-go-stripped";

const DEFAULT_ROUNDS: usize = 20;
const STRESS_ROUNDS: usize = 100;

async fn spinning(fixture: &str) -> (Scenario, Receiver<DebuggerEvent>, VirtualAddress) {
    let mut scenario = if fixture == STRIPPED {
        Scenario::launch(fixture)
    } else {
        crate::invariants::checked(fixture)
    };

    scenario
        .operation(
            "report SIGURG",
            scenario.handle().set_signal_policy(
                urgent(),
                SignalPolicy {
                    stop: false,
                    print: true,
                    pass: true,
                },
            ),
        )
        .await;

    let line = support::source_line("tests/fixtures/go/spin/main.go", "// the loop");
    scenario
        .add_breakpoint_spec(BreakpointSpec::Source {
            path: "spin/main.go".into(),
            line: LineNumber::new(line).expect("one-based"),
        })
        .await;

    let events = scenario.handle().subscribe();
    let StopReason::Breakpoint {
        address: Some(address),
        ..
    } = scenario.run_to_stop().await
    else {
        panic!("{fixture}: no breakpoint stop");
    };

    (scenario, events, address)
}

fn urgent() -> u64 {
    microscope::signal_named("SIGURG").expect("SIGURG")
}

fn preemptions(events: &mut Receiver<DebuggerEvent>) -> u64 {
    let mut count = 0;
    loop {
        match events.try_recv() {
            Ok(DebuggerEvent::SignalReceived { exception, .. }) if exception.code == urgent() => {
                count += 1;
            }
            Ok(_) => {}
            Err(TryRecvError::Lagged(skipped)) => count += skipped,
            Err(_) => return count,
        }
    }
}

async fn run_preemption_steps_alone(min_rounds: usize) {
    for fixture in BUILDS {
        let (mut scenario, mut events, address) = spinning(fixture).await;
        let mut total_preemptions = 0;
        for round in 0..STRESS_ROUNDS.max(min_rounds) {
            let reason = scenario.resume_to_stop().await;
            assert!(
                matches!(reason, StopReason::Breakpoint { address: Some(hit), .. } if hit == address),
                "{fixture}: {reason:?}"
            );

            for kind in [StepKind::Instruction, StepKind::OverSource] {
                assert_eq!(
                    scenario.step_alone_to_stop(kind).await,
                    StopReason::Step { kind },
                    "{fixture}"
                );

                let location = scenario
                    .operation("location", scenario.handle().current_location())
                    .await;
                assert_eq!(
                    location
                        .image
                        .function
                        .map(|function| function.name.to_string()),
                    Some("main.spin".to_owned()),
                    "{fixture}"
                );
            }

            total_preemptions += preemptions(&mut events);
            if round + 1 >= min_rounds && total_preemptions > 0 {
                break;
            }
        }

        assert!(total_preemptions > 0, "{fixture}: no SIGURG arrived");
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn preemption_waits_while_a_thread_steps_alone() {
    run_preemption_steps_alone(DEFAULT_ROUNDS).await;
}

#[tokio::test]
#[ignore = "stress: run under just stress"]
async fn preemption_waits_while_a_thread_steps_alone_stress() {
    run_preemption_steps_alone(STRESS_ROUNDS).await;
}
