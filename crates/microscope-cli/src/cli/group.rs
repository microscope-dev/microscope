use std::time::Instant;

use anyhow::{Result, anyhow, bail};
use microscope_engine::{
    ExitStatus, GroupEvent, GroupExecutionId, GroupHandle, GroupStop, InferiorState, MemberNumber,
    MemberState, SourcePathMap, StopReason,
};
use tokio::sync::broadcast::{self, error::RecvError, error::TryRecvError};

use super::commands::{RunLines, join_lines};
use super::terminal::Role;
use super::{Cli, CommandSession, Selected, format};

pub struct Group {
    pub handle: GroupHandle,
    source_paths: SourcePathMap,

    #[expect(clippy::disallowed_types, reason = "held only across a receive")]
    events: tokio::sync::Mutex<broadcast::Receiver<GroupEvent>>,
}

impl Group {
    pub fn new(handle: GroupHandle, source_paths: SourcePathMap) -> Self {
        #[expect(clippy::disallowed_types, reason = "held only across a receive")]
        let events = tokio::sync::Mutex::new(handle.subscribe());
        Self {
            handle,
            source_paths,
            events,
        }
    }
}

pub enum Start {
    Launch,
    Continue,
}

impl CommandSession {
    pub(super) fn select_member(&self, number: MemberNumber) -> Result<()> {
        let group = self
            .group
            .as_ref()
            .ok_or_else(|| anyhow!("the session debugs one process"))?;
        let handle = group
            .handle
            .member(number)
            .ok_or_else(|| anyhow!("no process is member [{number}]"))?
            .with_source_paths(group.source_paths.clone());
        *self
            .selected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Selected {
            member: number,
            handle,
        };
        Ok(())
    }

    pub(super) fn processes(&self) -> Result<String> {
        let group = self
            .group
            .as_ref()
            .ok_or_else(|| anyhow!("the session debugs one process"))?;
        Ok(format::processes(
            &group.handle.members(),
            self.selected_member(),
            self.renderers.stdout(),
        ))
    }

    pub(super) async fn process(&self, argument: &str) -> Result<String> {
        let number = parse_member(argument)?;
        self.select_member(number)?;
        let renderer = self.renderers.stdout();
        let selected = format!(
            "{} {}",
            renderer.paint(Role::Success, "selected"),
            renderer.paint(Role::Metadata, format!("[{number}]"))
        );
        let place = self.describe_location(false).await.unwrap_or_default();
        Ok(join_lines(&selected, &place))
    }

    pub(super) async fn detach_sole_process(&self) -> Result<String> {
        if let Some(group) = &self.group {
            let live_count = group
                .handle
                .members()
                .iter()
                .filter(|member| live(&member.state))
                .count();
            if live_count > 1 {
                bail!("multiple processes are attached; specify `detach process <number>`");
            }
        }

        let snapshot = self.debugger().snapshot().await?;
        match snapshot.inferior {
            InferiorState::Stopped { .. } | InferiorState::Running { .. } => {}
            InferiorState::NotStarted => bail!("no process is running"),
            InferiorState::Exited { .. } => bail!("the process has already exited"),
            InferiorState::Detached { .. } => bail!("the process is already detached"),
        }

        self.debugger().release_on_shutdown().await?;
        let renderer = self.renderers.stdout();
        Ok(renderer.paint(Role::Success, "detached").to_string())
    }

    pub(super) async fn detach_member(
        &self,
        arguments: &[&str],
        spec: &super::commands::CommandSpec,
    ) -> Result<String> {
        let ["process", argument] = arguments else {
            return Err(spec.usage_error());
        };
        let number = parse_member(argument)?;
        let group = self
            .group
            .as_ref()
            .ok_or_else(|| anyhow!("the session debugs one process"))?;
        group.handle.detach(number).await?;
        if self.selected_member() == number {
            self.select_member(1)?;
        }

        let renderer = self.renderers.stdout();
        Ok(format!(
            "{} {}",
            renderer.paint(Role::Success, "detached"),
            renderer.paint(Role::Metadata, format!("[{number}]"))
        ))
    }

    /// Waits until the group event stream catches up to a single-member stop or exit.
    ///
    /// This ensures sibling notices emitted before the stop are printed in order, and
    /// recovers by inspecting `GroupHandle` state if the broadcast channel lagged.
    pub(super) async fn member_execution_end(
        &self,
        reason: &StopReason,
        lines: &mut RunLines,
    ) -> Result<()> {
        let Some(group) = &self.group else {
            return Ok(());
        };
        let member = self.selected_member();

        let stop = match self.debugger().snapshot().await?.inferior {
            InferiorState::Stopped { stop_id, .. } if !matches!(reason, StopReason::Exited(_)) => {
                Some(stop_id)
            }
            _ => None,
        };

        let mut events = group.events.lock().await;
        loop {
            let event = match events.recv().await {
                Ok(event) => event,

                Err(RecvError::Lagged(missed)) => {
                    lines.push(missed_warning(missed, self.renderers.stdout()));
                    let members = group.handle.members();
                    let state = members
                        .iter()
                        .find(|candidate| candidate.number == member)
                        .map(|member| &member.state);
                    if state == Some(&MemberState::Lost) {
                        bail!(
                            "the session of [{member}] failed, so its process was released or killed"
                        );
                    }
                    let stopped = group
                        .handle
                        .last_stop()
                        .is_some_and(|last| last.member == member && Some(last.stop) == stop);
                    let ended = matches!(
                        state,
                        Some(MemberState::Exited(_) | MemberState::Watched(_))
                    );
                    if stopped || ended || !members.iter().any(|member| live(&member.state)) {
                        break;
                    }
                    continue;
                }
                Err(RecvError::Closed) => bail!("the group ended"),
            };
            match event {
                GroupEvent::GroupStopped {
                    member: stopped,
                    stop: reported,
                    ..
                } if stopped == member && Some(reported) == stop => break,
                GroupEvent::MemberExited { member: ended, .. }
                | GroupEvent::MemberWatched { member: ended, .. }
                    if ended == member =>
                {
                    if group
                        .handle
                        .members()
                        .iter()
                        .any(|member| live(&member.state))
                    {
                        break;
                    }
                }
                GroupEvent::GroupExited => break,
                GroupEvent::MemberLost { member: lost } if lost == member => {
                    bail!(
                        "the session of [{member}] failed, so its process was released or killed"
                    );
                }
                event => {
                    if let Some(line) = self.group_notice(&event) {
                        lines.push(line);
                    }
                }
            }
        }
        drop(events);
        Ok(())
    }

    fn earlier_notices(&self, events: &mut broadcast::Receiver<GroupEvent>, lines: &mut RunLines) {
        loop {
            match events.try_recv() {
                Ok(event) => {
                    if let Some(line) = self.group_notice(&event) {
                        lines.push(line);
                    }
                }
                Err(TryRecvError::Lagged(missed)) => {
                    lines.push(missed_warning(missed, self.renderers.stdout()));
                }
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            }
        }
    }

    pub(super) async fn next_group_notice(&self) -> Option<String> {
        let Some(group) = self.group.as_ref() else {
            return std::future::pending().await;
        };
        let mut events = group.events.lock().await;
        match events.recv().await {
            Ok(event) => self.group_notice(&event),
            Err(RecvError::Lagged(missed)) => Some(missed_warning(missed, self.renderers.stdout())),
            Err(RecvError::Closed) => std::future::pending().await,
        }
    }

    pub(super) fn group_notice(&self, event: &GroupEvent) -> Option<String> {
        let group = self.group.as_ref()?;
        format::group_event(event, &group.handle.members(), self.renderers.stdout())
    }
}

impl Cli {
    pub(super) fn prompt(&self) -> String {
        let prompt = &self.session.settings.config.ui.prompt;
        let Some(group) = &self.session.group else {
            return prompt.clone();
        };
        if group.handle.members().len() < 2 {
            return prompt.clone();
        }

        let member = format!("[{}]", self.session.selected_member());
        prompt.trim_end().strip_suffix(')').map_or_else(
            || format!("{member} {prompt}"),
            |start| format!("{start} {member}){}", &prompt[prompt.trim_end().len()..]),
        )
    }

    pub(super) async fn run_program(&self, start: Start) -> Result<String> {
        if self.session.group.is_some() {
            return Box::pin(self.run_group(start)).await;
        }
        let debugger = self.debugger();
        match start {
            Start::Launch => {
                self.session
                    .execute_until_stop(debugger.run_with(self.ui.launch.options()), Some(&self.ui))
                    .await
            }
            Start::Continue => {
                self.session
                    .execute_until_stop(debugger.resume(), Some(&self.ui))
                    .await
            }
        }
    }

    pub(super) async fn run_group(&self, start: Start) -> Result<String> {
        let group = self
            .session
            .group
            .as_ref()
            .ok_or_else(|| anyhow!("the session debugs one process"))?;
        let mut events = group.events.lock().await;
        let renderer = self.session.renderers.stdout();
        let mut lines = RunLines::default();
        self.session.earlier_notices(&mut events, &mut lines);
        let mut member_events = MemberEvents::of(&group.handle);

        let before = group.handle.last_stop();
        let lost_before = lost(&group.handle);
        let started = Instant::now();

        let execution = match start {
            Start::Launch => {
                group
                    .handle
                    .root()
                    .launch_with(self.ui.launch.options())
                    .await?;
                None
            }
            Start::Continue => Some(group.handle.continue_all().await?),
        };

        #[cfg(debug_assertions)]
        panic_if_asked();

        let mut root_exit = None;
        let (member, reason) = loop {
            let received = tokio::select! {
                biased;
                Some((debugger, event)) = member_events.received.recv() => {
                    lines.record(&debugger, event, renderer);
                    continue;
                }
                received = events.recv() => received,
            };
            let event = match received {
                Ok(event) => event,
                Err(RecvError::Lagged(missed)) => {
                    lines.push(missed_warning(missed, renderer));
                    member_events.catch_up(&group.handle);
                    match run_end(&group.handle, before.as_ref(), &lost_before, execution)? {
                        Some(end) => break end,
                        None => continue,
                    }
                }
                Err(RecvError::Closed) => bail!("the group ended"),
            };

            match event {
                GroupEvent::GroupStopped {
                    member,
                    execution: ended,
                    reason,
                    ..
                } if execution.is_none() || ended == execution => break (member, reason),
                GroupEvent::MemberLost { member } => {
                    bail!(
                        "the session of [{member}] failed, so its process was released or killed"
                    );
                }
                GroupEvent::GroupExited => break group_exit(&group.handle),
                GroupEvent::MemberExited { member: 1, .. } => {
                    root_exit = format::group_event(&event, &group.handle.members(), renderer);
                }
                event => {
                    if let Some(line) = root_exit.take() {
                        lines.push(line);
                    }
                    if let GroupEvent::MemberJoined { member, .. } = &event
                        && let Some(debugger) = group.handle.member(*member)
                    {
                        member_events.watch(*member, debugger);
                    }
                    if let Some(line) =
                        format::group_event(&event, &group.handle.members(), renderer)
                    {
                        lines.push(line);
                    }
                }
            }
        };

        drop(events);
        let elapsed = started.elapsed();
        if let Some(line) = root_exit
            && !matches!(reason, StopReason::Exited(_))
        {
            lines.push(line);
        }
        member_events.finish(&mut lines, renderer).await;
        let lines = lines.finish(renderer).await;
        let stop = self
            .group_stop(&group.handle, member, reason, elapsed)
            .await?;
        Ok(join_lines(&lines, &stop))
    }

    async fn group_stop(
        &self,
        group: &GroupHandle,
        member: MemberNumber,
        reason: StopReason,
        elapsed: std::time::Duration,
    ) -> Result<String> {
        let renderer = self.session.renderers.stdout();
        self.session.select_member(member)?;
        let reason = group_reason(group, member, reason);
        let stop = self
            .session
            .stop_report(&reason, elapsed, Some(&self.ui))
            .await;
        let members = group.members();
        let stop = match members.iter().find(|candidate| candidate.number == member) {
            Some(stopped) if members.len() > 1 && !matches!(reason, StopReason::Exited(_)) => {
                join_lines(&format!("in {}", format::member(stopped, renderer)), &stop)
            }
            _ => stop,
        };
        Ok(stop)
    }
}

const fn live(state: &MemberState) -> bool {
    matches!(
        state,
        MemberState::NotStarted | MemberState::Running | MemberState::Stopped(_)
    )
}

fn lost(group: &GroupHandle) -> Vec<MemberNumber> {
    group
        .members()
        .iter()
        .filter(|member| member.state == MemberState::Lost)
        .map(|member| member.number)
        .collect()
}

#[cfg(debug_assertions)]
fn panic_if_asked() {
    const PANIC_WHILE_RUNNING: &str = "MICROSCOPE_TEST_CLI_PANIC";
    assert!(
        std::env::var_os(PANIC_WHILE_RUNNING).is_none(),
        "a panic injected by {PANIC_WHILE_RUNNING}"
    );
}

fn run_end(
    group: &GroupHandle,
    before: Option<&GroupStop>,
    lost_before: &[MemberNumber],
    execution: Option<GroupExecutionId>,
) -> Result<Option<(MemberNumber, StopReason)>> {
    if let Some(member) = lost(group)
        .into_iter()
        .find(|member| !lost_before.contains(member))
    {
        bail!("the session of [{member}] failed, so its process was released or killed");
    }
    if let Some(stop) = group.last_stop()
        && Some(&stop) != before
        && (execution.is_none() || stop.execution == execution)
    {
        return Ok(Some((stop.member, stop.reason)));
    }
    if !group.members().iter().any(|member| live(&member.state)) {
        return Ok(Some(group_exit(group)));
    }
    Ok(None)
}

fn group_exit(group: &GroupHandle) -> (MemberNumber, StopReason) {
    let status = match group.members().first().map(|member| &member.state) {
        Some(MemberState::Exited(status)) => status.clone(),
        _ => ExitStatus::Code(0),
    };
    (1, StopReason::Exited(status))
}

fn missed_warning(missed: u64, renderer: super::terminal::Renderer<'_>) -> String {
    format!(
        "{}: missed {missed} events of the group, so lines about its processes may be missing",
        renderer.paint(Role::Warning, "warning"),
    )
}

fn group_reason(group: &GroupHandle, member: MemberNumber, reason: StopReason) -> StopReason {
    match reason {
        StopReason::Breakpoint { address, hits } => StopReason::Breakpoint {
            address,
            hits: hits
                .iter()
                .map(|hit| microscope_engine::BreakpointHit {
                    breakpoint: group
                        .group_breakpoint(member, hit.breakpoint)
                        .unwrap_or(hit.breakpoint),
                    hit_count: hit.hit_count,
                })
                .collect(),
        },
        reason => reason,
    }
}

fn parse_member(argument: &str) -> Result<MemberNumber> {
    argument
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse()
        .map_err(|_| anyhow!("invalid process number: {argument}"))
}

type MemberEvent = (
    microscope_engine::DebuggerHandle,
    Result<microscope_engine::DebuggerEvent, RecvError>,
);

struct MemberEvents {
    forward: tokio::sync::mpsc::UnboundedSender<MemberEvent>,
    received: tokio::sync::mpsc::UnboundedReceiver<MemberEvent>,

    forwarders: tokio::task::JoinSet<()>,

    stop: tokio::sync::watch::Sender<bool>,

    watched: std::collections::BTreeSet<MemberNumber>,
}

impl MemberEvents {
    fn of(group: &GroupHandle) -> Self {
        let (forward, received) = tokio::sync::mpsc::unbounded_channel();
        let mut events = Self {
            forward,
            received,
            forwarders: tokio::task::JoinSet::new(),
            stop: tokio::sync::watch::Sender::new(false),
            watched: std::collections::BTreeSet::new(),
        };
        events.catch_up(group);
        events
    }

    fn catch_up(&mut self, group: &GroupHandle) {
        for member in group.members() {
            if let Some(debugger) = group.member(member.number) {
                self.watch(member.number, debugger);
            }
        }
    }

    fn watch(&mut self, number: MemberNumber, debugger: microscope_engine::DebuggerHandle) {
        if !self.watched.insert(number) {
            return;
        }
        let mut events = debugger.subscribe();
        let forward = self.forward.clone();
        let mut stop = self.stop.subscribe();
        self.forwarders.spawn(async move {
            loop {
                let event = tokio::select! {
                    biased;
                    event = events.recv() => event,
                    _ = stop.changed() => break,
                };
                if matches!(event, Err(RecvError::Closed))
                    || forward.send((debugger.clone(), event)).is_err()
                {
                    return;
                }
            }

            loop {
                let event = match events.try_recv() {
                    Ok(event) => Ok(event),
                    Err(TryRecvError::Lagged(missed)) => Err(RecvError::Lagged(missed)),
                    Err(TryRecvError::Empty | TryRecvError::Closed) => return,
                };
                if forward.send((debugger.clone(), event)).is_err() {
                    return;
                }
            }
        });
    }

    async fn finish(mut self, lines: &mut RunLines, renderer: super::terminal::Renderer<'_>) {
        let _ = self.stop.send(true);
        while self.forwarders.join_next().await.is_some() {}
        while let Ok((debugger, event)) = self.received.try_recv() {
            lines.record(&debugger, event, renderer);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use microscope_engine::{
        DebugFileOptions, FollowPolicy, GroupEvent, InferiorState, ProcessGroup, Program,
    };
    use tokio::sync::{broadcast, watch};

    use super::super::{Cli, LaunchSettings, Renderers, config::Settings};

    struct Session {
        cli: Cli,
        group: ProcessGroup,
        sender: broadcast::Sender<GroupEvent>,
        forwarded: watch::Receiver<usize>,
        slipped: Arc<Mutex<Option<GroupEvent>>>,
        flood: Arc<AtomicBool>,
    }

    const CAPACITY: usize = 64;

    fn ends_a_run(event: &GroupEvent) -> bool {
        matches!(
            event,
            GroupEvent::GroupStopped { .. } | GroupEvent::GroupExited
        )
    }

    impl Session {
        fn of(program: &str) -> Self {
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let program = Program::load(
                root.join("build/test-programs").join(program),
                &DebugFileOptions::default(),
            )
            .expect("load the program");
            let group =
                ProcessGroup::new(program, FollowPolicy::default()).expect("make the group");
            let mut cli = Cli::new(
                group.handle().root(),
                Renderers::console(false, root.clone()),
                Settings::defaults(root),
                LaunchSettings::default(),
            )
            .with_group(group.handle(), microscope_engine::SourcePathMap::default());

            let (sender, received) = broadcast::channel(CAPACITY);
            let (count, forwarded) = watch::channel(0);
            let slipped = Arc::new(Mutex::new(None));
            let mut events = group.handle().subscribe();
            let forward = sender.clone();
            let slip = Arc::clone(&slipped);
            let flood = Arc::new(AtomicBool::new(false));
            let flooding = Arc::clone(&flood);
            tokio::spawn(async move {
                while let Ok(event) = events.recv().await {
                    let ends = ends_a_run(&event);
                    if ends && let Some(early) = slip.lock().expect("the slipped event").take() {
                        let _ = forward.send(early);
                    }
                    let _ = forward.send(event);
                    if ends && flooding.swap(false, Ordering::Relaxed) {
                        for _ in 0..CAPACITY {
                            let _ = forward.send(GroupEvent::MemberDetached { member: 99 });
                        }
                    }
                    if ends {
                        count.send_modify(|count| *count += 1);
                    }
                }
            });
            #[expect(clippy::disallowed_types, reason = "held only across a receive")]
            let received = tokio::sync::Mutex::new(received);
            cli.session.group.as_mut().expect("a group session").events = received;

            Self {
                cli,
                group,
                sender,
                forwarded,
                slipped,
                flood,
            }
        }

        async fn run(&self, line: &str) -> String {
            let control = tokio::time::timeout(Duration::from_secs(10), self.cli.execute(line))
                .await
                .unwrap_or_else(|_| panic!("`{line}` did not finish"))
                .unwrap_or_else(|error| panic!("`{line}` failed: {error:#}"));
            match control {
                super::super::Control::Continue(output) => output,
                _ => String::new(),
            }
        }

        async fn forwarded(&mut self, count: usize) {
            tokio::time::timeout(
                Duration::from_secs(10),
                self.forwarded.wait_for(|&forwarded| forwarded >= count),
            )
            .await
            .expect("the group's stops reach the session")
            .expect("the group runs");
        }

        async fn unread_stops(&self) -> Vec<GroupEvent> {
            let group = self.cli.session.group.as_ref().expect("a group session");
            let mut events = group.events.lock().await;
            std::iter::from_fn(|| events.try_recv().ok())
                .filter(ends_a_run)
                .collect()
        }

        async fn stale_root_stop(&self) -> GroupEvent {
            let InferiorState::Stopped {
                stop_id, reason, ..
            } = self
                .group
                .handle()
                .root()
                .snapshot()
                .await
                .expect("the root's state")
                .inferior
            else {
                panic!("the root is not stopped");
            };
            GroupEvent::GroupStopped {
                member: 1,
                stop: stop_id,
                execution: None,
                reason,
            }
        }

        async fn end(self) {
            drop(self.cli);
            tokio::time::timeout(Duration::from_secs(10), self.group.shutdown())
                .await
                .expect("end the group in time")
                .expect("end the group");
        }
    }

    #[tokio::test]
    async fn a_step_ends_at_its_own_group_stop_not_an_older_one() {
        let mut session = Session::of("basic");
        session.run("break breakpoint_target").await;
        session.run("run").await;
        session.forwarded(1).await;
        assert_eq!(session.unread_stops().await, [], "the run read its stop");

        let stale = session.stale_root_stop().await;
        session.sender.send(stale).expect("send the stale stop");

        session.run("stepi").await;
        session.forwarded(2).await;
        assert_eq!(
            session.unread_stops().await,
            [],
            "the step ended at the old stop and left its own unread"
        );

        session.end().await;
    }

    #[tokio::test]
    async fn a_continue_ends_at_its_own_end_not_an_older_stop() {
        let mut session = Session::of("basic");
        session.run("break breakpoint_target").await;
        session.run("run").await;
        session.forwarded(1).await;

        let stale = session.stale_root_stop().await;
        *session.slipped.lock().expect("the slipped event") = Some(stale);
        session.run("continue").await;
        session.forwarded(2).await;
        assert_eq!(
            session.unread_stops().await,
            [],
            "the continue ended at the old stop and left its own end unread"
        );

        session.end().await;
    }

    #[tokio::test]
    async fn a_continue_prints_an_older_loss_without_failing() {
        let mut session = Session::of("basic");
        session.run("break breakpoint_target").await;
        session.run("run").await;
        session.forwarded(1).await;

        let lost = GroupEvent::MemberLost { member: 2 };
        session.sender.send(lost).expect("send the old loss");
        let output = session.run("continue").await;
        let (failure, stop) = output.split_once('\n').unwrap_or((&output, ""));
        assert_eq!(
            failure, "error: the session of [2] failed, so its process was released or killed",
            "{output}"
        );
        assert!(
            stop.starts_with("stopped at breakpoint 1 (hit 2) in breakpoint_target"),
            "{output}"
        );
        session.forwarded(2).await;

        session.end().await;
    }

    #[tokio::test]
    async fn a_step_whose_group_stop_was_lost_ends_at_it() {
        let mut session = Session::of("basic");
        session.run("break breakpoint_target").await;
        session.run("run").await;
        session.forwarded(1).await;

        session.flood.store(true, Ordering::Relaxed);
        let stepped = session.run("stepi").await;
        session.forwarded(2).await;
        assert!(stepped.contains("missed"), "{stepped}");
        assert!(session.unread_stops().await.is_empty());

        session.end().await;
    }

    #[tokio::test]
    async fn a_continue_whose_end_was_lost_ends_at_it() {
        let mut session = Session::of("basic");
        session.run("break breakpoint_target").await;
        session.run("run").await;
        session.forwarded(1).await;

        session.flood.store(true, Ordering::Relaxed);
        let stopped = session.run("continue").await;
        session.forwarded(2).await;
        assert!(stopped.contains("breakpoint 1"), "{stopped}");

        session.run("delete 1").await;
        session.flood.store(true, Ordering::Relaxed);
        let exited = session.run("continue").await;
        session.forwarded(3).await;
        assert!(exited.contains("exited"), "{exited}");

        session.end().await;
    }

    #[tokio::test]
    async fn the_prompt_says_it_missed_group_events() {
        let session = Session::of("basic");
        for _ in 0..2 * CAPACITY {
            session
                .sender
                .send(GroupEvent::MemberDetached { member: 99 })
                .expect("send an event");
        }

        let notice = tokio::time::timeout(
            Duration::from_secs(5),
            session.cli.session.next_group_notice(),
        )
        .await
        .expect("a notice");
        assert!(
            notice.as_ref().is_some_and(|line| line.contains("missed")),
            "{notice:?}"
        );

        session.end().await;
    }
}
