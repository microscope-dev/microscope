use super::super::Controller;
use super::super::cdp::{Connection, Session};
use super::super::native::LinuxTraceOps;
use super::{Isolate, PauseRequest, send};
use crate::Result;
use crate::runtime_model::inspector_protocol;

impl<P: LinuxTraceOps> Controller<P> {
    pub(in crate::backend::linux) fn interrupt_javascript(&mut self) -> bool {
        let Some(inferior) = self.session.inferior_mut() else {
            return false;
        };
        if inferior.runtimes.inspectors.end_interrupt() {
            return false;
        }
        let mut asked = false;
        for inspector in inferior.runtimes.inspectors.records.values_mut() {
            let Some((link, isolates)) = inspector.status.connected_mut() else {
                continue;
            };
            for (session, isolate) in isolates {
                asked |= ask_pause(&link.connection, session, isolate);
            }
        }
        if asked {
            inferior.runtimes.inspectors.interrupt =
                Some(std::time::Instant::now() + INTERRUPT_WAIT);
        }
        asked
    }

    pub(in crate::backend::linux) fn interrupt_expired(
        &mut self,
        now: std::time::Instant,
    ) -> Result<()> {
        let Some(inferior) = self.session.inferior_mut() else {
            return Ok(());
        };
        if inferior
            .runtimes
            .inspectors
            .interrupt
            .is_none_or(|deadline| deadline > now)
        {
            return Ok(());
        }
        inferior.runtimes.inspectors.end_interrupt();
        record!("V8 did not pause in time; every thread stops natively");
        if inferior.run.execution().is_none() {
            return Ok(());
        }
        self.pause_natively()
    }
}

pub(super) fn ask_pause(connection: &Connection, session: &Session, isolate: &mut Isolate) -> bool {
    if isolate.resuming {
        isolate.pause = PauseRequest::Deferred;
        return true;
    }
    let sent = send(
        connection,
        session,
        inspector_protocol::PAUSE,
        serde_json::json!({}),
    )
    .is_ok();
    if sent {
        isolate.pause = PauseRequest::Sent;
    }
    sent
}

const INTERRUPT_WAIT: std::time::Duration = std::time::Duration::from_millis(50);
