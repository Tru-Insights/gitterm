//! Desktop endpoint of the agent's bidirectional terminal stream.
use crate::events::{EventProxy, SessionState};
use crate::session::IoControl;
use alacritty_terminal::{
    event::{Event, EventListener, WindowSize},
    grid::{Dimensions, Grid},
    index::Line,
    sync::FairMutex,
    term::{Term, TermMode, cell::Cell},
    vte::ansi::{Handler, NamedPrivateMode, PrivateMode, Processor},
};
use gitterm_core::remote::{
    client::{RemoteAgentBackend, TerminalAttachment, TerminalChannels, TerminalRecv},
    launch::{AgentSessionLaunch, managed_terminal_id},
    protocol::v6::{TerminalLaunchIdentity, TerminalOutputPosition},
};
use gitterm_core::task_host::RestoredStartup;
use std::{
    future, io,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio_stream::StreamExt;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const PARSE_CHUNK: usize = 64 * 1024;

pub enum AgentTerminalSource {
    /// A saved Claude launch waiting for the owning agent to resolve its ID.
    Restoring {
        launch: tokio::sync::oneshot::Receiver<Result<(Self, RestoredStartup), String>>,
        notice: tokio::sync::watch::Receiver<Option<String>>,
    },
    Start {
        workspace: String,
        catalog_workspace: bool,
        launch: Box<AgentSessionLaunch>,
        terminal_uid: String,
        reattach: bool,
    },
    Attach {
        session_id: String,
        stop_on_close: bool,
    },
}

pub struct AgentTerminal {
    pub backend: Box<dyn FnOnce() -> Result<RemoteAgentBackend, String> + Send>,
    pub source: AgentTerminalSource,
    pub log_placement: Option<gitterm_core::remote::protocol::v6::TerminalPlacement>,
}

pub(crate) fn runtime() -> io::Result<&'static tokio::runtime::Runtime> {
    static RUNTIME: OnceLock<Result<tokio::runtime::Runtime, String>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                // Leave reactor capacity while several streams parse concurrently.
                .worker_threads(6)
                .thread_name("GitTerm terminal stream")
                .enable_all()
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|error| io::Error::other(error.clone()))
}

impl AgentTerminal {
    pub(crate) async fn run(
        self,
        term: Arc<FairMutex<Term<EventProxy>>>,
        events: &EventProxy,
        io: &IoControl,
        size: WindowSize,
        scrollback: usize,
    ) -> Result<(), String> {
        let (source, restored_startup) = match self.source {
            AgentTerminalSource::Restoring {
                mut launch,
                mut notice,
            } => {
                events.set_restoring(true);
                let (source, startup) = loop {
                    events.set_restore_notice(notice.borrow_and_update().clone());
                    tokio::select! {
                        _ = stopped(io) => return Ok(()),
                        result = &mut launch => break result.map_err(|_| "Terminal restore ended".to_owned())??,
                        changed = notice.changed() => {
                            if changed.is_err() {
                                break launch.await.map_err(|_| "Terminal restore ended".to_owned())??;
                            }
                        }
                    }
                };
                events.set_restoring(false);
                (source, Some(startup))
            }
            source => (source, None),
        };
        let placement = self.log_placement;
        let backend = tokio::task::spawn_blocking(self.backend)
            .await
            .map_err(|error| format!("Resolve terminal agent: {error}"))??;
        let (session_id, stop_on_close, start) = match source {
            AgentTerminalSource::Restoring { .. } => return Err("Nested terminal restore".into()),
            AgentTerminalSource::Start {
                workspace,
                catalog_workspace,
                launch,
                terminal_uid,
                reattach,
            } => (
                managed_terminal_id(&terminal_uid)?,
                true,
                Some((workspace, launch, terminal_uid, reattach, catalog_workspace)),
            ),
            AgentTerminalSource::Attach {
                session_id,
                stop_on_close,
            } => (session_id, stop_on_close, None),
        };
        // A positional UID can belong to a different legacy row. Only a
        // verified attachment or an accepted start authorizes its stop.
        let mut owns_session = start.is_none();
        let result: Result<(), String> = async {
            if io.stopped() {
                return Ok(());
            }
            let mut fresh_start = None;
            let mut expected_launch = None;
            if let Some((workspace, launch, uid, reattach, catalog_workspace)) = start {
                let positional_uid = uid.starts_with("bottom-") || uid.starts_with("remote-");
                if reattach && positional_uid {
                    expected_launch = Some(TerminalLaunchIdentity {
                        workspace_id: workspace.clone(),
                        cwd: launch.cwd.clone(),
                        command: launch.command.clone(),
                        kind: launch.kind.clone(),
                    });
                }
                fresh_start = Some((workspace, launch, uid, reattach, catalog_workspace));
            }

            let mut output_state = OutputState::default();
            let mut attachment = if fresh_start.as_ref().is_none_or(|start| start.3) {
                attach_with_retry(
                    &backend,
                    &session_id,
                    expected_launch.as_ref(),
                    false,
                    placement.as_ref(),
                    io,
                )
                .await?
            } else {
                Attachment::Missing(None)
            };

            owns_session |= expected_launch.is_none() && matches!(attachment, Attachment::Live(_));
            if io.stopped() {
                return Ok(());
            }
            if matches!(attachment, Attachment::Missing(_))
                && let Some((workspace, launch, uid, reattach, catalog_workspace)) = fresh_start
                && !reattach
            {
                let launch = AgentSessionLaunch {
                    cols: size.num_cols,
                    rows: size.num_lines,
                    ..*launch
                };
                if uid.starts_with("pty-") {
                    owns_session = true;
                }
                let info = tokio::time::timeout(
                    CONNECT_TIMEOUT,
                    backend.start_managed_terminal_placed(
                        workspace,
                        launch,
                        uid,
                        catalog_workspace,
                        placement.clone(),
                    ),
                )
                .await
                .map_err(|_| "Timed out starting agent terminal".to_string())?
                .map_err(|error| error.to_string())?;
                if let Some(history) = info.read_only {
                    owns_session = false;
                    show_read_only(&term, events, history);
                    return Ok(());
                }
                debug_assert_eq!(info.session_id, session_id);
                events.report_launch_location(info.cwd, info.git_root);
                if let Some(startup) = restored_startup {
                    events.report_restored_startup(startup);
                }
                owns_session = true;
                attachment =
                    attach_with_retry(&backend, &session_id, None, true, placement.as_ref(), io)
                        .await?;
            }

            while !io.stopped() {
                let stream = match attachment {
                    Attachment::Live(stream) => stream,
                    Attachment::Missing(current) => {
                        owns_session = false;
                        let restarted = output_state
                            .instance
                            .as_ref()
                            .zip(current.as_ref())
                            .is_some_and(|(previous, current)| previous != current);
                        events.set_state(if restarted {
                            SessionState::AgentRestarted
                        } else {
                            SessionState::TerminalEnded
                        });
                        break;
                    }
                    Attachment::Stopped => break,
                };
                let retry = drive(
                    stream,
                    &term,
                    events,
                    io,
                    &mut output_state,
                    scrollback,
                    expected_launch.is_some(),
                )
                .await;
                if expected_launch.is_some() {
                    owns_session = output_state.instance.is_some() && retry.is_ok();
                }
                if !retry? {
                    break;
                }
                if io.wait_or_stop(Duration::from_millis(150)).await {
                    break;
                }
                attachment = match attach_with_retry(
                    &backend,
                    &session_id,
                    expected_launch.as_ref(),
                    false,
                    placement.as_ref(),
                    io,
                )
                .await
                {
                    Ok(attachment) => attachment,
                    Err(error) => {
                        owns_session &= expected_launch.is_none();
                        return Err(error);
                    }
                };
            }
            Ok(())
        }
        .await;
        if let Err(error) = &result {
            events.record_agent_error(error.clone());
        }
        // An exited view remains explicitly closable until the app detaches it.
        // This lets Close delete its replay immediately instead of waiting for expiry.
        stopped(io).await;
        if stop_on_close && owns_session && io.close_requested() {
            match tokio::time::timeout(CONNECT_TIMEOUT, backend.stop_session(session_id)).await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) if error.is_not_found() => {}
                Ok(Err(error)) => return Err(error.to_string()),
                Err(_) => return Err("Timed out closing agent terminal".into()),
            }
        }
        result
    }
}

pub(crate) fn terminal_channels() -> &'static TerminalChannels {
    static CHANNELS: OnceLock<TerminalChannels> = OnceLock::new();
    CHANNELS.get_or_init(TerminalChannels::default)
}

enum Attachment {
    Live(TerminalAttachment),
    Missing(Option<String>),
    Stopped,
}

async fn attach_with_retry(
    backend: &RemoteAgentBackend,
    session_id: &str,
    expected_launch: Option<&TerminalLaunchIdentity>,
    live_from_start: bool,
    placement: Option<&gitterm_core::remote::protocol::v6::TerminalPlacement>,
    io: &IoControl,
) -> Result<Attachment, String> {
    let channels = terminal_channels();
    let mut missing = 0;
    let mut delay = Duration::from_millis(100);
    loop {
        let connect = backend.attach_terminal_replay_placed(
            channels,
            session_id.to_owned(),
            expected_launch.cloned(),
            live_from_start,
            placement.cloned(),
            true,
        );
        let result = tokio::select! {
            _ = stopped(io) => return Ok(Attachment::Stopped),
            result = tokio::time::timeout(CONNECT_TIMEOUT, connect) => result,
        };
        match result {
            Ok(Ok(stream)) => return Ok(Attachment::Live(stream)),
            Ok(Err(error)) if error.is_not_found() => {
                missing += 1;
                if missing == 2 {
                    return Ok(Attachment::Missing(
                        error.terminal_instance().map(str::to_owned),
                    ));
                }
            }
            Ok(Err(error)) if !error.is_transport_unavailable() => return Err(error.to_string()),
            _ => missing = 0,
        }
        if io.wait_or_stop(delay).await {
            return Ok(Attachment::Stopped);
        }
        delay = (delay * 2).min(Duration::from_secs(2));
    }
}

fn show_read_only(
    term: &FairMutex<Term<EventProxy>>,
    events: &EventProxy,
    read_only: gitterm_core::remote::client::TerminalReadOnly,
) {
    let mut text = String::new();
    for message in read_only.history {
        text.push_str(if message.is_user {
            "You\r\n"
        } else {
            "Codex\r\n"
        });
        for ch in message.text.chars() {
            match ch {
                '\n' => text.push_str("\r\n"),
                '\t' => text.push_str("    "),
                // Transcript text is data. Never let it issue terminal controls.
                ch if !ch.is_control() => text.push(ch),
                _ => {}
            }
        }
        text.push_str("\r\n\r\n");
    }
    let mut parser: Processor = Processor::new();
    let mut terminal = term.lock();
    parser.advance(&mut *terminal, text.as_bytes());
    events.record_output();
    events.invalidate();
    events.send_event(Event::Wakeup);
    events.set_state(SessionState::ReadOnly(read_only.notice));
}

async fn stopped(io: &IoControl) {
    while !io.stopped() {
        io.changed().await;
    }
}

#[derive(Default)]
struct ReplayScreen(Option<bool>);

impl Handler for ReplayScreen {
    fn set_private_mode(&mut self, mode: PrivateMode) {
        if mode == NamedPrivateMode::SwapScreenAndSetRestoreCursor.into() {
            self.0.get_or_insert(false);
        }
    }

    fn unset_private_mode(&mut self, mode: PrivateMode) {
        if mode == NamedPrivateMode::SwapScreenAndSetRestoreCursor.into() {
            self.0.get_or_insert(true);
        }
    }

    fn reset_state(&mut self) {
        self.0.get_or_insert(false);
    }
}

fn restore_history(terminal: &mut Term<EventProxy>, mut primary: Grid<Cell>) {
    let alternate = terminal.mode().contains(TermMode::ALT_SCREEN);
    let alternate_grid = alternate.then(|| {
        let grid = terminal.grid_mut();
        let blank = Grid::new(grid.screen_lines(), grid.columns(), 0);
        let alternate_grid = std::mem::replace(grid, blank);
        terminal.swap_alt();
        alternate_grid
    });
    let recovered = terminal.grid_mut();
    let lines = recovered.screen_lines();
    primary.resize(true, lines, recovered.columns());
    // Preserve the old viewport as history as well. Only rows from this
    // bounded replay are copied. The old history keeps its allocation.
    primary.clear_viewport();
    let bottom = Line(lines as i32 - 1);
    let region = Line(0)..Line(lines as i32);
    for index in recovered.topmost_line().0..0 {
        primary[bottom].clone_from(&recovered[Line(index)]);
        primary.scroll_up(&region, 1);
    }
    for index in 0..lines as i32 {
        let line = Line(index);
        primary[line].clone_from(&recovered[line]);
    }
    primary.cursor = recovered.cursor.clone();
    primary.saved_cursor = recovered.saved_cursor.clone();
    *recovered = primary;
    if let Some(alternate_grid) = alternate_grid {
        terminal.swap_alt();
        *terminal.grid_mut() = alternate_grid;
    }
}

#[derive(Default)]
struct OutputState {
    run_url_seen: bool,
    instance: Option<String>,
    position: Option<TerminalOutputPosition>,
    parser: Processor,
    reports: crate::reports::Reports,
}

impl OutputState {
    async fn replay(
        &mut self,
        term: &FairMutex<Term<EventProxy>>,
        events: &EventProxy,
        io: &IoControl,
        (data, modes): (&[u8], &[u8]),
        position: Option<TerminalOutputPosition>,
        scrollback: usize,
    ) {
        // A replay is a suffix of the PTY byte stream. If it covers our
        // cursor, continue the emulator from the first unseen byte.
        let overlap = self
            .position
            .as_ref()
            .zip(position.as_ref())
            .and_then(|(old, new)| {
                let start = new.end.checked_sub(data.len() as u64)?;
                (old.stream_id == new.stream_id && (start..=new.end).contains(&old.end))
                    .then(|| (old.end - start) as usize)
            });
        self.position = position;
        if let Some(overlap) = overlap {
            let data = &data[overlap..];
            if !data.is_empty() {
                parse_replay(term, events, io, data, &mut self.parser, &mut self.reports).await;
                let mut terminal = term.lock();
                events.set_replaying(true);
                self.parser.stop_sync(&mut *terminal);
                events.set_replaying(false);
                events.record_output();
                events.invalidate();
                events.send_event(Event::Wakeup);
                // A partial escape in replay must not finish against live input.
                self.parser = Processor::new();
                self.reports = crate::reports::Reports::default();
            }
        } else {
            apply_replay(term, events, io, data, modes, scrollback).await;
            self.parser = Processor::new();
            self.reports = crate::reports::Reports::default();
        }
    }
}

async fn parse_replay(
    term: &FairMutex<Term<EventProxy>>,
    events: &EventProxy,
    io: &IoControl,
    data: &[u8],
    parser: &mut Processor,
    reports: &mut crate::reports::Reports,
) {
    for chunk in data.chunks(PARSE_CHUNK) {
        if io.stopped() {
            return;
        }
        {
            let mut terminal = term.lock();
            events.set_replaying(true);
            parser.advance(&mut *terminal, chunk);
            reports.advance(chunk, events);
            events.set_replaying(false);
        }
        if data.len() > PARSE_CHUNK {
            tokio::task::yield_now().await;
        }
    }
}

async fn apply_replay(
    term: &FairMutex<Term<EventProxy>>,
    events: &EventProxy,
    io: &IoControl,
    data: &[u8],
    modes: &[u8],
    scrollback: usize,
) {
    // The first screen switch determines where the retained prefix belongs.
    // If neither screen switch survived, the final mode identifies it.
    let mut screen = ReplayScreen::default();
    let mut screen_parser: Processor = Processor::new();
    screen_parser.advance(&mut screen, data);
    screen_parser.stop_sync(&mut screen);
    let starts_alternate = screen
        .0
        .unwrap_or_else(|| modes.starts_with(b"\x1b[?1049h"));
    // Keep this parser separate from live output. A partial query or OSC 52
    // at the end of history must never complete against the live client.
    let mut parser: Processor = Processor::new();
    let mut reports = crate::reports::Reports::default();
    let history = {
        let mut terminal = term.lock();
        events.set_replaying(true);
        let history = (events.output_revision() != 0).then(|| {
            if terminal.mode().contains(TermMode::ALT_SCREEN) {
                terminal.swap_alt();
            }
            let grid = terminal.grid_mut();
            let scratch = Grid::new(grid.screen_lines(), grid.columns(), scrollback);
            std::mem::replace(grid, scratch)
        });
        terminal.reset_state();
        if starts_alternate {
            terminal.set_private_mode(NamedPrivateMode::SwapScreenAndSetRestoreCursor.into());
        }
        events.set_replaying(false);
        history
    };
    parse_replay(term, events, io, data, &mut parser, &mut reports).await;
    if io.stopped() {
        return;
    }
    {
        let mut terminal = term.lock();
        events.set_replaying(true);
        parser.stop_sync(&mut *terminal);
        // A separate parser ensures the modes are applied even if
        // the ring's last bytes are part of an unfinished control.
        let mut mode_parser: Processor = Processor::new();
        let cursor = terminal.grid().cursor.clone();
        let alternate = terminal.mode().contains(TermMode::ALT_SCREEN);
        mode_parser.advance(&mut *terminal, modes);
        if alternate == terminal.mode().contains(TermMode::ALT_SCREEN) {
            terminal.grid_mut().cursor = cursor;
        }
        if let Some(history) = history {
            restore_history(&mut terminal, history);
        }
        events.set_replaying(false);
        if !data.is_empty() {
            events.record_output();
            events.invalidate();
            events.send_event(Event::Wakeup);
        }
    }
}

// Returns true on a broken stream so the caller can reset from a fresh replay.
async fn drive(
    (input, mut output): TerminalAttachment,
    term: &FairMutex<Term<EventProxy>>,
    events: &EventProxy,
    io: &IoControl,
    state: &mut OutputState,
    scrollback: usize,
    require_launch_proof: bool,
) -> Result<bool, String> {
    let first = tokio::select! {
        _ = stopped(io) => return Ok(false),
        first = tokio::time::timeout(CONNECT_TIMEOUT, output.next()) => first,
    };
    match first {
        Ok(Some(Ok(TerminalRecv::Replay {
            data,
            modes,
            agent_instance,
            position,
        }))) => {
            if require_launch_proof && agent_instance.is_empty() {
                state.instance = None;
                return Err("Update the GitTerm agent to verify the saved terminal launch".into());
            }
            state.instance = (!agent_instance.is_empty()).then_some(agent_instance);
            state
                .replay(term, events, io, (&data, &modes), position, scrollback)
                .await;
            io.resend_size();
        }
        Ok(Some(Ok(_))) => return Err("Update the GitTerm agent for safe terminal replay".into()),
        _ => return Ok(true),
    }
    // Empty input leaves the queue untouched while bulk output arrives.
    let mut pending_input = true;
    while !io.stopped() {
        let sync_until = state.parser.sync_timeout().sync_timeout();
        tokio::select! {
            _ = io.changed() => pending_input = true,
            permit = input.reserve(), if pending_input => {
                let Ok(permit) = permit else { return Ok(true) };
                if let Some(message) = io.next_send() {
                    permit.send(message);
                } else {
                    pending_input = false;
                }
            }
            frame = output.next() => match frame {
                Some(Ok(TerminalRecv::Data(bytes))) => {
                    for chunk in bytes.chunks(PARSE_CHUNK) {
                        if io.stopped() { return Ok(false); }
                        {
                            let mut terminal = term.try_lock_unfair().unwrap_or_else(|| term.lock());
                            state.parser.advance(&mut *terminal, chunk);
                            state.reports.advance(chunk, events);
                            events.record_output();
                            events.invalidate();
                            if state.parser.sync_bytes_count() < chunk.len() {
                                events.send_event(Event::Wakeup);
                            }
                        }
                        if bytes.len() > PARSE_CHUNK { tokio::task::yield_now().await; }
                    }
                    if let Some(position) = &mut state.position {
                        if let Some(end) = position.end.checked_add(bytes.len() as u64) {
                            position.end = end;
                        } else {
                            state.position = None;
                        }
                    }
                }
                Some(Ok(TerminalRecv::Folder(folder))) => {
                    if folder.initial {
                        events.report_launch_location(folder.cwd, folder.git_root);
                    } else {
                        events.report_cwd(folder.cwd.into());
                    }
                }
                Some(Ok(TerminalRecv::RunUrl(url))) => {
                    if !std::mem::replace(&mut state.run_url_seen, true) {
                        events.report_run_url(url);
                    }
                }
                Some(Ok(TerminalRecv::Exited(code))) => {
                    events.set_state(SessionState::Exited(Some(code)));
                    return Ok(false);
                }
                Some(Ok(TerminalRecv::Replay { data, modes, position, .. })) => {
                    state.replay(term, events, io, (&data, &modes), position, scrollback).await;
                }
                Some(Err(_)) | None => return Ok(true),
            },
            _ = async {
                match sync_until {
                    Some(until) => tokio::time::sleep_until(until.into()).await,
                    None => future::pending::<()>().await,
                }
            } => {
                let mut terminal = term.lock();
                state.parser.stop_sync(&mut *terminal);
                events.invalidate();
                events.send_event(Event::Wakeup);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::{
        index::Column,
        term::{Config, test::TermSize},
    };

    #[test]
    fn replay_adds_only_lines_beyond_the_rendered_byte_position() {
        let events = EventProxy::default();
        let scrollback = 32;
        let term = FairMutex::new(Term::new(
            Config {
                scrolling_history: scrollback,
                ..Config::default()
            },
            &TermSize::new(40, 4),
            events.clone(),
        ));
        let mut state = OutputState::default();
        let replay = |data: &'static [u8], end, initial: bool| TerminalRecv::Replay {
            data: data.into(),
            modes: Default::default(),
            position: Some(TerminalOutputPosition {
                stream_id: "fixture".into(),
                end,
            }),
            agent_instance: if initial {
                "fixture".into()
            } else {
                String::new()
            },
        };
        let io = IoControl::agent();
        runtime().unwrap().block_on(async {
            let (input, _receiver) = tokio::sync::mpsc::channel(4);
            let first = tokio_stream::iter([
                Ok(replay(b"1\r\n2\r\n", 6, true)),
                Ok(TerminalRecv::Data(
                    b"3\r\n4\r\n5\r\n6\r\n".as_slice().into(),
                )),
            ]);
            assert!(
                drive(
                    (input.clone(), Box::pin(first)),
                    &term,
                    &events,
                    &io,
                    &mut state,
                    scrollback,
                    true
                )
                .await
                .unwrap()
            );
            let second = tokio_stream::iter([
                Ok(replay(b"3\r\n4\r\n5\r\n6\r\n7\r\n", 21, true)),
                Ok(replay(b"5\r\n6\r\n7\r\n8\r\n", 24, false)),
                Ok(TerminalRecv::Exited(0)),
            ]);
            assert!(
                !drive(
                    (input, Box::pin(second)),
                    &term,
                    &events,
                    &io,
                    &mut state,
                    scrollback,
                    true
                )
                .await
                .unwrap()
            );
        });
        let terminal = term.lock();
        let grid = terminal.grid();
        assert_eq!(grid.total_lines(), 9);
        let rows: Vec<_> = (grid.topmost_line().0..grid.screen_lines() as i32)
            .map(|line| grid[Line(line)][Column(0)].c)
            .collect();
        assert_eq!(rows, ['1', '2', '3', '4', '5', '6', '7', '8', ' ']);
    }

    #[test]
    fn replay_reset_keeps_primary_history_when_the_retained_ring_starts_in_alt_screen() {
        let events = EventProxy::default();
        let scrollback = 32;
        let mut initial = Term::new(
            Config {
                scrolling_history: scrollback,
                ..Config::default()
            },
            &TermSize::new(40, 4),
            events.clone(),
        );
        let mut parser: Processor = Processor::new();
        parser.advance(&mut initial, b"earliest\r\n2\r\n3\r\n4\r\n5\r\n\x1b[?1049h");
        events.record_output();
        let term = FairMutex::new(initial);
        runtime().unwrap().block_on(apply_replay(
            &term,
            &events,
            &IoControl::agent(),
            b"alternate\r\n\x1b[?1049l\x1b[3Jafter",
            b"\x1b[?1049l",
            scrollback,
        ));
        let terminal = term.lock();
        assert!(!terminal.mode().contains(TermMode::ALT_SCREEN));
        let grid = terminal.grid();
        let scrollback: String = (grid.topmost_line().0..grid.screen_lines() as i32)
            .flat_map(|line| {
                (0..grid.columns()).map(move |column| grid[Line(line)][Column(column)].c)
            })
            .collect();
        assert!(scrollback.contains("earliest"));
        assert!(scrollback.contains("after"));
        assert!(!scrollback.contains("alternate"));
    }
}
