use microscope::ThreadId;

use crate::locals::{Stop, assert_locals};
use crate::session::PythonSession;
use crate::stacks::{CodeLines, check_frames, reported_threads};

const PRIMARY: [&str; 2] = ["3.14", "3.14t"];

#[tokio::test]
async fn an_attached_process_shows_what_cpython_reports() {
    for interpreter in PRIMARY {
        let (mut session, truth) =
            PythonSession::attach_at(interpreter, "locals.py", "parked").await;
        let lines = CodeLines::of(&session.report());
        for (thread, printer, reported) in reported_threads(&truth) {
            let trace = session.backtrace(ThreadId::new(thread)).await;
            let context = format!("{} thread {thread}: {trace:#?}", session.context());

            let beneath = if printer { 2 } else { 0 };
            check_frames(&trace, &reported, beneath)
                .unwrap_or_else(|lie| panic!("{context}\n{lie}"));
            lines
                .check(&trace)
                .unwrap_or_else(|lie| panic!("{context}\n{lie}"));
        }

        let stop = Stop {
            id: session.stop().await,
            scenario: &session.scenario,
            context: session.context(),
        };
        assert_locals(&stop, &truth).await;
        session.shutdown().await;
    }
}
