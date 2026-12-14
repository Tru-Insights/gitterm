//! Desktop endpoint of the agent's bidirectional terminal stream.
use crate::events::{EventProxy, SessionState};
use crate::session::IoControl;
use alacritty_terminal::{
    event::{Event, EventListener, WindowSize},
    sync::FairMutex,
    term::Term,
    vte::ansi::Processor,
};
use gitterm_core::remote::{
    client::{RemoteAgentBackend, TerminalAttachment, TerminalRecv},
    launch::{AgentSessionLaunch, managed_terminal_id},
};
use std::{
    future, io,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio_stream::StreamExt;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const PARSE_CHUNK: usize = 64 * 1024;

pub enum AgentTerminalSource {
    Start {
        workspace: String,
        launch: AgentSessionLaunch,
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
    ) -> Result<(), String> {
        let backend = tokio::task::spawn_blocking(self.backend)
            .await
            .map_err(|error| format!("Resolve terminal agent: {error}"))??;
        let attach = |session_id| {
            tokio::time::timeout(
                CONNECT_TIMEOUT,
                backend.attach_terminal(session_id, size.num_cols, size.num_lines),
            )
        };
        let (session_id, stop_on_close, attachment) = match self.source {
            AgentTerminalSource::Start {
                workspace,
                launch,
                terminal_uid,
                reattach,
            } => {
                if io.stopped() {
                    return Ok(());
                }
                let session_id = managed_terminal_id(&terminal_uid)?;
                let attachment = if reattach {
                    match attach(session_id.clone()).await {
                        Ok(Ok(attachment)) => Some(attachment),
                        Ok(Err(error)) if error.is_not_found() => None,
                        Ok(Err(error)) => return Err(error.to_string()),
                        Err(_) => return Err("Timed out attaching agent terminal".into()),
                    }
                } else {
                    None
                };
                if attachment.is_none() {
                    if io.stopped() {
                        return Ok(());
                    }
                    let launch = AgentSessionLaunch {
                        cols: size.num_cols,
                        rows: size.num_lines,
                        ..launch
                    };
                    let info = tokio::time::timeout(
                        CONNECT_TIMEOUT,
                        backend.start_managed_terminal(workspace, launch, terminal_uid),
                    )
                    .await
                    .map_err(|_| "Timed out starting agent terminal".to_string())?
                    .map_err(|error| error.to_string())?;
                    if let Some(history) = info.read_only {
                        show_read_only(&term, events, history);
                        return Ok(());
                    }
                    debug_assert_eq!(info.session_id, session_id);
                }
                (session_id, true, attachment)
            }
            AgentTerminalSource::Attach {
                session_id,
                stop_on_close,
            } => (session_id, stop_on_close, None),
        };
        let result = async {
            if io.stopped() {
                return Ok(());
            }
            let attachment = match attachment {
                Some(attachment) => attachment,
                None => tokio::select! {
                    _ = stopped(io) => return Ok(()),
                    result = attach(session_id.clone()) => result
                        .map_err(|_| "Timed out attaching agent terminal".to_string())?
                        .map_err(|error| error.to_string())?,
                },
            };
            drive(attachment, &term, events, io).await
        }
        .await;
        if stop_on_close && io.close_requested() {
            tokio::time::timeout(CONNECT_TIMEOUT, backend.stop_session(session_id))
                .await
                .map_err(|_| "Timed out closing agent terminal".to_string())?
                .map_err(|error| error.to_string())?;
        }
        result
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

async fn drive(
    (input, mut output): TerminalAttachment,
    term: &FairMutex<Term<EventProxy>>,
    events: &EventProxy,
    io: &IoControl,
) -> Result<(), String> {
    let mut parser: Processor = Processor::new();
    let mut reports = crate::reports::Reports::default();
    // Drain input already queued during attach. Once empty, only the input
    // notification re-arms it, so output frames never probe the input mutex.
    let mut pending_input = true;
    while !io.stopped() {
        let sync_until = parser.sync_timeout().sync_timeout();
        tokio::select! {
            _ = io.changed() => pending_input = true,
            permit = input.reserve(), if pending_input => {
                if let Some(message) = io.next_send() {
                    permit.map_err(|_| "Agent terminal input stream closed".to_string())?.send(message);
                } else {
                    pending_input = false;
                }
            }
            frame = output.next() => match frame {
                Some(Ok(TerminalRecv::Data(bytes))) => {
                    for chunk in bytes.chunks(PARSE_CHUNK) {
                        if io.stopped() { return Ok(()); }
                        {
                            let mut terminal = term.try_lock_unfair().unwrap_or_else(|| term.lock());
                            parser.advance(&mut *terminal, chunk);
                            reports.advance(chunk, events);
                            events.record_output();
                            events.invalidate();
                            if parser.sync_bytes_count() < chunk.len() {
                                events.send_event(Event::Wakeup);
                            }
                        }
                        if bytes.len() > PARSE_CHUNK { tokio::task::yield_now().await; }
                    }
                }
                Some(Ok(TerminalRecv::Exited(code))) => {
                    events.set_state(SessionState::Exited(Some(code)));
                    return Ok(());
                }
                Some(Err(error)) => return Err(error.to_string()),
                None => return Err("Agent terminal detached before reporting its exit".into()),
            },
            _ = async {
                match sync_until {
                    Some(until) => tokio::time::sleep_until(until.into()).await,
                    None => future::pending::<()>().await,
                }
            } => {
                let mut terminal = term.lock();
                parser.stop_sync(&mut *terminal);
                events.invalidate();
                events.send_event(Event::Wakeup);
            }
        }
    }
    Ok(())
}
