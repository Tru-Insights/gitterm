//! Agent-owned PTY sessions.
//!
//! The agent is the durable process host: sessions keep running while
//! desktops connect and disconnect. Each session owns a PTY child, a
//! bounded ring buffer of recent output (replayed on attach so a fresh
//! desktop sees scrollback) also used to batch live output.
//! Sessions do not survive an agent restart; tmux-behind-agent is the
//! documented upgrade path if that ever matters.

mod title_folder;

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Condvar, Mutex, Weak,
};
use std::time::Duration;

use alacritty_terminal::{
    event::VoidListener,
    term::{test::TermSize, Config, TermMode},
    vte::ansi::{
        Handler, KeyboardModes, KeyboardModesApplyBehavior, LineClearMode, Mode, PrivateMode,
        Processor,
    },
    Term,
};
use std::time::{SystemTime, UNIX_EPOCH};
#[cfg(unix)]
use std::{fs::File, io, os::fd::BorrowedFd};

use gitterm_core::remote::launch::{managed_terminal_id, AgentSessionLaunch};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize};
use tokio::sync::Notify;

use super::protocol::v6::TerminalPlacement;
use super::run_url;
use super::worker_terminals::{spawn_worker_child, WorkerLaunch, WorkerSession};

#[cfg(target_os = "macos")]
mod logs;

/// Bytes of recent output kept per session for reattach replay.
const REPLAY_BYTES: usize = 256 * 1024;
/// A sole live reader back-pressures the PTY at this bound. With competing
/// readers, only lagging attachments lose bytes.
const LIVE_BYTES: usize = 1024 * 1024;
const OUTPUT_FRAME_BYTES: usize = 64 * 1024;
const BULK_FRAME_BYTES: u64 = 16 * 1024;
const EXIT_REPLAY_TTL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub enum SessionOutput {
    Data(prost::bytes::Bytes),
    Exited(i32),
    RunUrl(Arc<str>),
}

struct OutputBuffer {
    stream_id: uuid::Uuid,
    history: Mutex<OutputHistory>,
    changed: Notify,
    space: Notify,
    blocking_space: Condvar,
    run_runtime: Option<tokio::runtime::Handle>,
}

#[derive(Default)]
struct OutputHistory {
    bytes: VecDeque<u8>,
    end: u64,
    exit: Option<i32>,
    health: Option<super::lifecycle::PtyActivity>,
    attachments: Vec<Arc<AtomicU64>>,
    writer_blocked: bool,
    stopped: bool,
    attached_once: bool,
    // When only one attachment exists, it can ask for a particular offset
    // before the next wake. During HTTP/2 backpressure it leaves this empty.
    wake_after: Option<u64>,
    emulator: Option<(Processor, TerminalModes)>,
    exited_modes: Vec<u8>,
    #[cfg(target_os = "macos")]
    logs: logs::LogBuffer,
    run_url: Option<Arc<str>>,
    settle_at: Option<tokio::time::Instant>,
}

/// Worker Term emits title changes from its existing parser. The ordinary
/// mode-only parser calls the same tracker directly.
#[derive(Default)]
pub(crate) struct TerminalTitleListener {
    progress: Option<Arc<WorkerProgress>>,
    #[cfg(target_os = "macos")]
    source: Option<Arc<TerminalTitleSource>>,
    last: std::cell::RefCell<Option<String>>,
    folders: Option<title_folder::Candidates>,
}

struct WorkerProgress {
    inbox: Arc<super::task_host::progress::Inbox>,
    session: String,
}

#[cfg(target_os = "macos")]
struct TerminalTitleSource {
    hub: Arc<super::attention_service::AttentionHub>,
    session: String,
    workspace: Option<String>,
    fallback: String,
    closed: Mutex<bool>,
}

#[cfg(target_os = "macos")]
impl TerminalTitleSource {
    fn title(&self, title: Option<String>) {
        let closed = self.closed.lock().expect("terminal title source poisoned");
        if !*closed {
            self.hub.terminal_title(
                &self.session,
                self.workspace.as_deref(),
                &self.fallback,
                title,
            );
        }
    }

    fn close(&self, worker: bool) {
        let mut closed = self.closed.lock().expect("terminal title source poisoned");
        if !std::mem::replace(&mut *closed, true) {
            self.hub.terminal_closed(&self.session, worker);
        }
    }
}

impl TerminalTitleListener {
    #[cfg(target_os = "macos")]
    fn new(source: Option<Arc<TerminalTitleSource>>) -> Self {
        Self {
            source,
            ..Self::default()
        }
    }

    fn set_title(&self, title: Option<String>) {
        #[cfg(target_os = "macos")]
        let attention = self.source.as_ref();
        #[cfg(target_os = "macos")]
        let observed = attention.is_some() || self.progress.is_some() || self.folders.is_some();
        #[cfg(not(target_os = "macos"))]
        let observed = self.progress.is_some() || self.folders.is_some();
        if !observed {
            return;
        }
        let mut last = self.last.borrow_mut();
        if *last == title {
            return;
        }
        last.clone_from(&title);
        if let Some(folders) = &self.folders {
            folders.title(title.as_deref());
        }
        if let Some((progress, title)) = self.progress.as_ref().zip(title.as_deref()) {
            progress.inbox.title(&progress.session, title);
        }
        #[cfg(target_os = "macos")]
        if let Some(source) = attention {
            source.title(title);
        }
    }
}

impl alacritty_terminal::event::EventListener for TerminalTitleListener {
    fn send_event(&self, event: alacritty_terminal::event::Event) {
        match event {
            alacritty_terminal::event::Event::Title(title) => self.set_title(Some(title)),
            alacritty_terminal::event::Event::ResetTitle => self.set_title(None),
            _ => {}
        }
    }
}

/// The replay ring carries the screen text. Keep only the emulator's mode
/// transitions on the agent so bulk text never needs a second grid update.
struct TerminalModes(
    Term<VoidListener>,
    Option<Box<run_url::Scanner>>,
    TerminalTitleListener,
);

impl Handler for TerminalModes {
    fn input(&mut self, c: char) {
        if let Some(scanner) = &mut self.1 {
            scanner.write(c);
        }
    }

    fn linefeed(&mut self) {
        if let Some(scanner) = &mut self.1 {
            scanner.finish_line();
        }
    }

    fn newline(&mut self) {
        self.linefeed();
    }

    fn carriage_return(&mut self) {
        self.goto_col(0);
    }

    fn goto_col(&mut self, col: usize) {
        if let Some(scanner) = &mut self.1 {
            scanner.set_column(col);
        }
    }

    fn backspace(&mut self) {
        self.move_backward(1);
    }

    fn move_backward(&mut self, count: usize) {
        if let Some(scanner) = &mut self.1 {
            scanner.backward(count);
        }
    }

    fn move_forward(&mut self, count: usize) {
        if let Some(scanner) = &mut self.1 {
            scanner.forward(count);
        }
    }

    fn put_tab(&mut self, count: u16) {
        if let Some(scanner) = &mut self.1 {
            scanner.tab(count);
        }
    }

    fn clear_line(&mut self, mode: LineClearMode) {
        if let Some(scanner) = &mut self.1 {
            scanner.clear_line(mode);
        }
    }

    fn set_mode(&mut self, mode: Mode) {
        self.0.set_mode(mode);
    }

    fn unset_mode(&mut self, mode: Mode) {
        self.0.unset_mode(mode);
    }

    fn set_private_mode(&mut self, mode: PrivateMode) {
        self.0.set_private_mode(mode);
    }

    fn unset_private_mode(&mut self, mode: PrivateMode) {
        self.0.unset_private_mode(mode);
    }

    fn set_keypad_application_mode(&mut self) {
        self.0.set_keypad_application_mode();
    }

    fn unset_keypad_application_mode(&mut self) {
        self.0.unset_keypad_application_mode();
    }

    fn push_keyboard_mode(&mut self, mode: KeyboardModes) {
        self.0.push_keyboard_mode(mode);
    }

    fn pop_keyboard_modes(&mut self, count: u16) {
        self.0.pop_keyboard_modes(count);
    }

    fn set_keyboard_mode(&mut self, mode: KeyboardModes, behavior: KeyboardModesApplyBehavior) {
        self.0.set_keyboard_mode(mode, behavior);
    }

    fn set_title(&mut self, title: Option<String>) {
        self.2.set_title(title);
    }

    fn reset_state(&mut self) {
        self.0.reset_state();
        if let Some(scanner) = &mut self.1 {
            scanner.clear_line(LineClearMode::All);
            scanner.set_column(0);
        }
        self.2.set_title(None);
    }
}

impl OutputHistory {
    fn copy(&self, offset: usize, len: usize) -> Vec<u8> {
        let (front, back) = self.bytes.as_slices();
        let end = offset + len;
        let mut bytes = Vec::with_capacity(len);
        bytes.extend_from_slice(&front[offset.min(front.len())..end.min(front.len())]);
        bytes.extend_from_slice(
            &back[offset.saturating_sub(front.len())..end.saturating_sub(front.len())],
        );
        bytes
    }

    fn replay(&mut self) -> (Vec<u8>, Vec<u8>) {
        let len = self.bytes.len().min(REPLAY_BYTES);
        let data = self.copy(self.bytes.len() - len, len);
        let modes = self.emulator.as_mut().map_or_else(
            || self.exited_modes.clone(),
            |(parser, terminal)| {
                // Synchronized output may contain mode changes.
                parser.stop_sync(terminal);
                mode_preamble(*terminal.0.mode())
            },
        );
        (data, modes)
    }
}

#[cfg(all(test, target_os = "macos"))]
pub(super) fn attention_bench_parser(
    hub: Option<Arc<super::attention_service::AttentionHub>>,
) -> impl FnMut(&[u8]) + Send {
    let source = hub.map(|hub| {
        Arc::new(TerminalTitleSource {
            hub,
            session: "fixture-terminal".into(),
            workspace: Some("fixture-workspace".into()),
            fallback: "Fixture".into(),
            closed: Mutex::default(),
        })
    });
    let output = Arc::new(OutputBuffer::with_title(
        false,
        TerminalTitleListener::new(source),
    ));
    move |chunk| output.push(chunk)
}

#[cfg(all(test, target_os = "macos"))]
pub(super) fn test_attention_parsers(
    hub: Arc<super::attention_service::AttentionHub>,
    mut check: impl FnMut(&str),
) {
    const WORKSPACE: &str = "fixture-workspace";
    const ORDINARY: &str = "fixture-terminal";
    const WORKER: &str = "fixture-worker";
    let frames = [
        "\x1b]0;◐ Fixture\x07",
        "\x1b]0;◐ Fixture\x07",
        "\x1b]2;✳ Fixture\x1b\\",
        "\x1bc",
    ];
    let mut ordinary = attention_bench_parser(Some(hub.clone()));
    for frame in frames {
        ordinary(frame.as_bytes());
    }
    check(ORDINARY);

    hub.test_bind_worker(WORKER, WORKSPACE);
    let source = Arc::new(TerminalTitleSource {
        hub,
        session: WORKER.into(),
        workspace: None,
        fallback: "Fixture".into(),
        closed: Mutex::default(),
    });
    let mut worker = Term::new(
        Config::default(),
        &TermSize::new(80, 25),
        TerminalTitleListener::new(Some(source)),
    );
    let mut parser: Processor = Processor::new();
    // Alacritty emits ResetTitle when the saved default title is restored.
    parser.advance(&mut worker, b"\x1b[22;0t");
    for frame in &frames[..3] {
        parser.advance(&mut worker, frame.as_bytes());
    }
    parser.advance(&mut worker, b"\x1b[23;0t");
    check(WORKER);
}

impl OutputBuffer {
    #[cfg(test)]
    fn new() -> Self {
        Self::with_title(false, TerminalTitleListener::default())
    }

    fn with_title(run: bool, title: TerminalTitleListener) -> Self {
        let config = Config {
            scrolling_history: 0,
            kitty_keyboard: true,
            ..Config::default()
        };
        let emulator = (
            Processor::new(),
            TerminalModes(
                Term::new(config, &TermSize::new(2, 2), VoidListener),
                run.then(Box::default),
                title,
            ),
        );
        Self {
            stream_id: uuid::Uuid::new_v4(),
            history: Mutex::new(OutputHistory {
                emulator: Some(emulator),
                ..Default::default()
            }),
            changed: Notify::new(),
            space: Notify::new(),
            blocking_space: Condvar::new(),
            run_runtime: run
                .then(tokio::runtime::Handle::try_current)
                .and_then(Result::ok),
        }
    }

    fn has_space(history: &mut OutputHistory, len: usize) -> bool {
        let full = !history.stopped
            && matches!(history.attachments.as_slice(), [cursor]
                if history.end - cursor.load(Ordering::Relaxed) + len as u64 > LIVE_BYTES as u64);
        history.writer_blocked = full;
        !full
    }

    fn wake_writer(&self) {
        self.space.notify_one();
        self.blocking_space.notify_one();
    }

    fn stop_waiting(&self) {
        let mut history = self.history.lock().expect("terminal output poisoned");
        history.stopped = true;
        if history.writer_blocked {
            self.wake_writer();
        }
    }

    #[cfg(unix)]
    async fn push_async(self: &Arc<Self>, bytes: &[u8]) {
        loop {
            let space = self.space.notified();
            {
                let mut history = self.history.lock().expect("terminal output poisoned");
                if Self::has_space(&mut history, bytes.len()) {
                    self.append(history, bytes);
                    return;
                }
            }
            space.await;
        }
    }

    fn push_blocking(self: &Arc<Self>, bytes: &[u8], lossless: bool) {
        let mut history = self.history.lock().expect("terminal output poisoned");
        if lossless {
            history = self
                .blocking_space
                .wait_while(history, |history| !Self::has_space(history, bytes.len()))
                .expect("terminal output poisoned");
        }
        self.append(history, bytes);
    }

    #[cfg(test)]
    fn push(self: &Arc<Self>, bytes: &[u8]) {
        self.push_blocking(bytes, false);
    }

    fn append(
        self: &Arc<Self>,
        mut history: std::sync::MutexGuard<'_, OutputHistory>,
        bytes: &[u8],
    ) {
        let capacity = if history.attachments.is_empty() {
            REPLAY_BYTES
        } else {
            LIVE_BYTES
        };
        debug_assert!(bytes.len() <= capacity);
        #[cfg(target_os = "macos")]
        let capacity = logs::capacity(&history, capacity);
        let excess = (history.bytes.len() + bytes.len()).saturating_sub(capacity);
        history.bytes.drain(..excess);
        #[cfg(target_os = "macos")]
        if history.logs.retained() {
            let current = history.bytes.capacity();
            let needed = history.bytes.len() + bytes.len();
            if needed > current {
                let target = needed.max(current.saturating_mul(2)).min(capacity);
                let additional = target - history.bytes.len();
                history.bytes.reserve_exact(additional);
            }
        }
        history.bytes.extend(bytes);
        let mut wake_url = false;
        if let Some((parser, terminal)) = &mut history.emulator {
            parser.advance(terminal, bytes);
            if let Some(scanner) = &mut terminal.1 {
                if let Some(url) = scanner.take_delimited() {
                    terminal.1 = None;
                    history.run_url = Some(url.into());
                    history.settle_at = None;
                    wake_url = true;
                } else if scanner.needs_settle() {
                    self.schedule_run_url(&mut history);
                }
            }
        }
        history.end += bytes.len() as u64;
        #[cfg(target_os = "macos")]
        if history.logs.retained() {
            let offset = history.offset();
            history.logs.trim_sizes(offset);
        }
        let wake = wake_url
            || history.attachments.len() > 1
            || history
                .wake_after
                .is_some_and(|offset| offset <= history.end);
        if wake {
            history.wake_after = None;
        }
        drop(history);
        if wake {
            self.changed.notify_waiters();
        }
    }

    fn schedule_run_url(self: &Arc<Self>, history: &mut OutputHistory) {
        let Some(runtime) = &self.run_runtime else {
            return;
        };
        let deadline = tokio::time::Instant::now() + Duration::from_millis(150);
        if history.settle_at.replace(deadline).is_none() {
            let weak = Arc::downgrade(self);
            runtime.spawn(async move {
                let mut deadline = deadline;
                loop {
                    tokio::time::sleep_until(deadline).await;
                    let Some(output) = weak.upgrade() else {
                        return;
                    };
                    let mut history = output.history.lock().expect("terminal output poisoned");
                    let Some(current) = history.settle_at else {
                        return;
                    };
                    if deadline < current {
                        deadline = current;
                        continue;
                    }
                    history.settle_at = None;
                    if let Some((_, terminal)) = &mut history.emulator {
                        if let Some(url) = terminal.1.as_mut().and_then(|scanner| scanner.settle())
                        {
                            terminal.1 = None;
                            history.run_url = Some(url.into());
                            drop(history);
                            output.changed.notify_waiters();
                        }
                    }
                    return;
                }
            });
        }
    }

    fn finish(&self, code: i32) {
        let mut history = self.history.lock().expect("terminal output poisoned");
        history.exit = Some(code);
        drop(history.health.take());
        if let Some((mut parser, mut terminal)) = history.emulator.take() {
            parser.stop_sync(&mut terminal);
            #[cfg(target_os = "macos")]
            history.logs.finish(*terminal.0.mode());
            if let Some(url) = terminal.1.as_mut().and_then(|scanner| scanner.settle()) {
                history.run_url = Some(url.into());
            }
            history.exited_modes = mode_preamble(*terminal.0.mode());
        }
        history.settle_at = None;
        drop(history);
        self.changed.notify_waiters();
    }

    fn publish_live(&self, activity: &super::lifecycle::Activity, worker: bool) {
        let mut history = self.history.lock().expect("terminal output poisoned");
        // A short-lived process can exit before its handle is published.
        if history.exit.is_none() {
            history.health = Some(activity.pty_started(worker));
        }
    }

    fn exit_code(&self) -> Option<i32> {
        self.history.lock().expect("terminal output poisoned").exit
    }

    fn report_agent_restart(self: &Arc<Self>) {
        let history = self.history.lock().expect("terminal output poisoned");
        if history.exit.is_none() {
            self.append(history, b"\r\n[agent restarted]\r\n");
        }
    }

    fn attach(self: &Arc<Self>, live_from_start: bool) -> AttachHandles {
        let mut history = self.history.lock().expect("terminal output poisoned");
        let first_live = live_from_start
            && !history.attached_once
            && history.exit.is_none()
            && history.end == history.bytes.len() as u64
            && history.end <= REPLAY_BYTES as u64;
        history.attached_once = true;
        let cursor = Arc::new(AtomicU64::new(if first_live { 0 } else { history.end }));
        history.attachments.push(cursor.clone());
        if history.writer_blocked {
            self.wake_writer();
        }
        if first_live {
            return AttachHandles {
                replay: Vec::new(),
                modes: Vec::new(),
                output_rx: OutputReceiver {
                    output: self.clone(),
                    cursor,
                    finished: false,
                    run_url_pending: false,
                },
                already_exited: None,
            };
        }
        let (replay, modes) = history.replay();
        AttachHandles {
            replay,
            modes,
            output_rx: OutputReceiver {
                output: self.clone(),
                cursor,
                finished: false,
                run_url_pending: false,
            },
            already_exited: history.exit,
        }
    }
}

fn mode_preamble(mode: TermMode) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (flag, code) in [
        // The client checks the screen selector before painting replay.
        (TermMode::ALT_SCREEN, 1049),
        (TermMode::APP_CURSOR, 1),
        (TermMode::ORIGIN, 6),
        (TermMode::LINE_WRAP, 7),
        (TermMode::SHOW_CURSOR, 25),
        (TermMode::MOUSE_REPORT_CLICK, 1000),
        (TermMode::MOUSE_DRAG, 1002),
        (TermMode::MOUSE_MOTION, 1003),
        (TermMode::FOCUS_IN_OUT, 1004),
        (TermMode::UTF8_MOUSE, 1005),
        (TermMode::SGR_MOUSE, 1006),
        (TermMode::ALTERNATE_SCROLL, 1007),
        (TermMode::URGENCY_HINTS, 1042),
        (TermMode::BRACKETED_PASTE, 2004),
    ] {
        let command = if mode.contains(flag) { 'h' } else { 'l' };
        write!(bytes, "\x1b[?{code}{command}").expect("write terminal mode");
    }
    for (flag, code) in [(TermMode::INSERT, 4), (TermMode::LINE_FEED_NEW_LINE, 20)] {
        let command = if mode.contains(flag) { 'h' } else { 'l' };
        write!(bytes, "\x1b[{code}{command}").expect("write terminal mode");
    }
    bytes.extend_from_slice(if mode.contains(TermMode::APP_KEYPAD) {
        b"\x1b="
    } else {
        b"\x1b>"
    });
    let mut keyboard = 0u8;
    for (index, flag) in [
        TermMode::DISAMBIGUATE_ESC_CODES,
        TermMode::REPORT_EVENT_TYPES,
        TermMode::REPORT_ALTERNATE_KEYS,
        TermMode::REPORT_ALL_KEYS_AS_ESC,
        TermMode::REPORT_ASSOCIATED_TEXT,
    ]
    .into_iter()
    .enumerate()
    {
        keyboard |= u8::from(mode.contains(flag)) << index;
    }
    write!(bytes, "\x1b[={keyboard}u").expect("write terminal keyboard mode");
    bytes
}

pub struct OutputReceiver {
    output: Arc<OutputBuffer>,
    cursor: Arc<AtomicU64>,
    finished: bool,
    run_url_pending: bool,
}

#[derive(Debug)]
pub struct OutputLagged;

enum OutputRead {
    Ready(SessionOutput),
    Empty,
    Batch,
}

impl OutputReceiver {
    pub(crate) fn include_run_url(&mut self) {
        self.run_url_pending = self.output.run_runtime.is_some();
    }

    pub(crate) fn take_run_url(&mut self) -> Option<Arc<str>> {
        if !self.run_url_pending {
            return None;
        }
        let history = self
            .output
            .history
            .lock()
            .expect("terminal output poisoned");
        let url = history.run_url.clone()?;
        self.run_url_pending = false;
        Some(url)
    }

    pub(crate) fn position(&self) -> gitterm_core::remote::protocol::v6::TerminalOutputPosition {
        gitterm_core::remote::protocol::v6::TerminalOutputPosition {
            stream_id: self.output.stream_id.to_string(),
            end: self.cursor.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn reset_to_replay(&mut self) -> (Vec<u8>, Vec<u8>) {
        let mut history = self
            .output
            .history
            .lock()
            .expect("terminal output poisoned");
        self.cursor.store(history.end, Ordering::Relaxed);
        if history.writer_blocked {
            self.output.wake_writer();
        }
        history.replay()
    }

    #[cfg(test)]
    pub fn try_recv(&mut self) -> Result<Option<SessionOutput>, OutputLagged> {
        match Self::read(
            &self.output,
            &self.cursor,
            &mut self.finished,
            &mut self.run_url_pending,
            false,
        )? {
            OutputRead::Ready(output) => Ok(Some(output)),
            OutputRead::Empty | OutputRead::Batch => Ok(None),
        }
    }

    fn read(
        output: &OutputBuffer,
        cursor: &AtomicU64,
        finished: &mut bool,
        run_url_pending: &mut bool,
        can_batch: bool,
    ) -> Result<OutputRead, OutputLagged> {
        let mut history = output.history.lock().expect("terminal output poisoned");
        let position = cursor.load(Ordering::Relaxed);
        let pending = history.end - position;
        history.wake_after = None;
        if pending > LIVE_BYTES as u64 || pending > history.bytes.len() as u64 {
            return Err(OutputLagged);
        }
        if pending != 0 {
            // Interactive replies go straight out. Moderate bursts have one
            // short opportunity to collect more bytes into the gRPC frame
            // while the PTY reader continues draining into the buffer.
            if can_batch
                && history.attachments.len() == 1
                && history.exit.is_none()
                && (1024..BULK_FRAME_BYTES).contains(&pending)
            {
                history.wake_after = Some(position + BULK_FRAME_BYTES);
                return Ok(OutputRead::Batch);
            }
            let offset = history.bytes.len() - pending as usize;
            let len = (pending as usize).min(OUTPUT_FRAME_BYTES);
            cursor.store(position + len as u64, Ordering::Relaxed);
            if history.writer_blocked {
                output.wake_writer();
            }
            return Ok(OutputRead::Ready(SessionOutput::Data(
                history.copy(offset, len).into(),
            )));
        }
        if let Some(url) = history.run_url.as_ref().filter(|_| *run_url_pending) {
            *run_url_pending = false;
            return Ok(OutputRead::Ready(SessionOutput::RunUrl(url.clone())));
        }
        let exit = history.exit.filter(|_| !*finished);
        *finished |= exit.is_some();
        if history.attachments.len() == 1 && history.exit.is_none() {
            history.wake_after = Some(history.end + 1);
        }
        Ok(exit.map_or(OutputRead::Empty, |code| {
            OutputRead::Ready(SessionOutput::Exited(code))
        }))
    }

    pub async fn recv(&mut self) -> Result<SessionOutput, OutputLagged> {
        let mut can_batch = true;
        loop {
            // Register before reading so a writer racing an empty read wakes
            // this future even if it publishes before the await.
            let changed = self.output.changed.notified();
            match Self::read(
                &self.output,
                &self.cursor,
                &mut self.finished,
                &mut self.run_url_pending,
                can_batch,
            )? {
                OutputRead::Ready(output) => return Ok(output),
                OutputRead::Empty => changed.await,
                OutputRead::Batch => {
                    can_batch = false;
                    tokio::select! {
                        _ = changed => {}
                        _ = tokio::time::sleep(std::time::Duration::from_micros(250)) => {}
                    }
                }
            }
        }
    }
}

impl Drop for OutputReceiver {
    fn drop(&mut self) {
        let mut history = self
            .output
            .history
            .lock()
            .expect("terminal output poisoned");
        history
            .attachments
            .retain(|cursor| !Arc::ptr_eq(cursor, &self.cursor));
        if history.writer_blocked {
            self.output.wake_writer();
        }
        if history.attachments.is_empty() {
            history.wake_after = None;
            #[cfg(target_os = "macos")]
            let capacity = logs::capacity(&history, REPLAY_BYTES);
            #[cfg(not(target_os = "macos"))]
            let capacity = REPLAY_BYTES;
            let excess = history.bytes.len().saturating_sub(capacity);
            history.bytes.drain(..excess);
            history.bytes.shrink_to(capacity);
            #[cfg(target_os = "macos")]
            {
                let offset = history.offset();
                history.logs.trim_sizes(offset);
            }
        } else if history.attachments.len() == 1 {
            // The remaining reader might have parked when there were two.
            history.wake_after = Some(history.end + 1);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub session_id: String,
    pub workspace_id: String,
    pub kind: String,
    pub command: String,
    pub cwd: String,
    pub git_root: Option<String>,
    pub running: bool,
    pub exit_code: i32,
    pub created_unix_secs: u64,
}

enum PtyReader {
    Blocking(Box<dyn Read + Send>),
    #[cfg(unix)]
    Ready(tokio::io::unix::AsyncFd<File>),
}

pub(crate) struct SessionHandle {
    info: SessionInfo,
    managed_launch: Option<AgentSessionLaunch>,
    instructions: Mutex<Option<tempfile::TempDir>>,
    folder: Option<tokio::sync::watch::Receiver<Arc<str>>>,
    worker: Option<Arc<WorkerSession>>,
    #[cfg(target_os = "macos")]
    title_source: Option<Arc<TerminalTitleSource>>,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    killer: Mutex<Option<Box<dyn ChildKiller + Send + Sync>>>,
    output: Arc<OutputBuffer>,
    closing: AtomicBool,
    registry: Weak<Mutex<HashMap<String, Arc<SessionHandle>>>>,
    runtime: Option<tokio::runtime::Handle>,
    #[cfg(target_os = "macos")]
    workspace_catalog: Option<super::workspace_catalog::CatalogWriter>,
    #[cfg(unix)]
    group: Option<i32>,
    #[cfg(unix)]
    nonblocking_fd: Option<i32>,
    #[cfg(target_os = "macos")]
    log_kind: logs::LogKind,
    #[cfg(target_os = "macos")]
    log_render: std::sync::OnceLock<Arc<tokio::sync::Semaphore>>,
}

#[derive(Default)]
pub struct SessionManager {
    pub(super) activity: super::lifecycle::Activity,
    #[cfg(target_os = "macos")]
    attention: std::sync::OnceLock<Arc<super::attention_service::AttentionHub>>,
    sessions: Arc<Mutex<HashMap<String, Arc<SessionHandle>>>>,
    pending_terminals: Mutex<HashSet<String>>,
    shutting_down: AtomicBool,
    #[cfg(target_os = "macos")]
    log_mirroring: AtomicBool,
    #[cfg(target_os = "macos")]
    workspace_catalog: std::sync::OnceLock<super::workspace_catalog::CatalogWriter>,
    #[cfg(all(test, unix))]
    worker_start_delay: Option<std::time::Duration>,
}

pub struct AttachHandles {
    pub replay: Vec<u8>,
    pub modes: Vec<u8>,
    pub output_rx: OutputReceiver,
    pub already_exited: Option<i32>,
}

impl SessionManager {
    #[cfg(target_os = "macos")]
    pub(super) fn install_attention(&self, attention: Arc<super::attention_service::AttentionHub>) {
        assert!(
            self.attention.set(attention).is_ok(),
            "Attention already installed"
        );
    }

    #[cfg(target_os = "macos")]
    pub(super) fn install_workspace_catalog(
        &self,
        catalog: super::workspace_catalog::CatalogWriter,
    ) {
        let _ = self.workspace_catalog.set(catalog);
    }

    pub(super) fn local_browser_terminal_live_or_starting(&self, uid: &str) -> bool {
        let Ok(id) = managed_terminal_id(uid) else {
            return false;
        };
        let pending = self
            .pending_terminals
            .lock()
            .expect("terminal reservations poisoned");
        pending.contains(&id)
            || self
                .sessions
                .lock()
                .expect("session registry poisoned")
                .get(&id)
                .is_some_and(|handle| {
                    handle
                        .managed_launch
                        .as_ref()
                        .is_some_and(|launch| launch.local_browser)
                        && handle.output.exit_code().is_none()
                })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_managed_terminal(
        &self,
        workspace_id: String,
        mut launch: AgentSessionLaunch,
        uid: &str,
        catalog_workspace: bool,
        browser_env: Option<[(String, String); 2]>,
        placement: Option<TerminalPlacement>,
        prepare: impl FnOnce(&str, &mut AgentSessionLaunch) -> Result<Option<tempfile::TempDir>, String>,
    ) -> Result<SessionInfo, String> {
        let id = managed_terminal_id(uid)?;
        let cwd = std::path::Path::new(&launch.cwd);
        if !cwd.is_absolute() {
            return Err("cwd must be absolute".into());
        }
        let cwd = std::fs::canonicalize(cwd)
            .map_err(|err| format!("could not resolve cwd {}: {err}", launch.cwd))?;
        launch.cwd = cwd
            .into_os_string()
            .into_string()
            .map_err(|_| "Terminal cwd must be UTF-8")?;
        // A request can be retried with new viewport dimensions, but never
        // replace the command, environment, or checkout for a known UID.
        launch.env.sort_by(|(left, _), (right, _)| left.cmp(right));
        let spec = AgentSessionLaunch {
            cols: 0,
            rows: 0,
            ..launch.clone()
        };
        {
            let mut pending = self
                .pending_terminals
                .lock()
                .expect("terminal reservations poisoned");
            if let Some(handle) = self
                .sessions
                .lock()
                .expect("session registry poisoned")
                .get(&id)
            {
                if handle.info.workspace_id != workspace_id
                    || handle.managed_launch.as_ref() != Some(&spec)
                {
                    return Err("Desktop terminal UID is already bound to another launch".into());
                }
                let mut info = handle.info.clone();
                if let Some(code) = handle.output.exit_code() {
                    info.running = false;
                    info.exit_code = code;
                }
                #[cfg(target_os = "macos")]
                if let Some(placement) = placement {
                    handle.set_log_placement(placement);
                }
                return Ok(info);
            }
            if !pending.insert(id.clone()) {
                return Err("Desktop terminal is still starting; reopen it to attach".into());
            }
        }
        let result = (|| {
            let instructions = prepare(&workspace_id, &mut launch)?;
            if let Some([url, token]) = browser_env {
                for (name, value) in &mut launch.env {
                    if name == "GITTERM_STARTUP_CMD" {
                        *value =
                            gitterm_browser::browser_mcp::configure_browser_command(value, &url.1);
                    }
                }
                launch
                    .env
                    .retain(|(name, _)| name != &url.0 && name != &token.0);
                launch.env.extend([url, token]);
            }
            self.spawn_session(
                workspace_id,
                launch.cwd,
                launch.kind,
                launch.command,
                launch.env,
                launch.cols,
                launch.rows,
                None,
                id.clone(),
                Some(spec),
                catalog_workspace,
                placement,
                instructions,
            )
        })();
        self.pending_terminals
            .lock()
            .expect("terminal reservations poisoned")
            .remove(&id);
        result
    }

    #[cfg(all(test, unix))]
    pub(crate) fn with_worker_start_delay(delay: std::time::Duration) -> Self {
        Self {
            worker_start_delay: Some(delay),
            ..Default::default()
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_session(
        &self,
        workspace_id: String,
        cwd: String,
        kind: String,
        argv: Vec<String>,
        env: Vec<(String, String)>,
        cols: u16,
        rows: u16,
    ) -> Result<SessionInfo, String> {
        self.start_inner(workspace_id, cwd, kind, argv, env, cols, rows, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_inner(
        &self,
        workspace_id: String,
        cwd: String,
        kind: String,
        argv: Vec<String>,
        env: Vec<(String, String)>,
        cols: u16,
        rows: u16,
        worker_launch: Option<WorkerLaunch>,
    ) -> Result<SessionInfo, String> {
        let id = format!("sess-{}", uuid::Uuid::new_v4());
        self.spawn_session(
            workspace_id,
            cwd,
            kind,
            argv,
            env,
            cols,
            rows,
            worker_launch,
            id,
            None,
            false,
            None,
            None,
        )
    }

    pub(crate) fn start_catalog_terminal(
        &self,
        workspace_id: String,
        launch: AgentSessionLaunch,
        placement: Option<TerminalPlacement>,
    ) -> Result<SessionInfo, String> {
        self.spawn_session(
            workspace_id,
            launch.cwd,
            launch.kind,
            launch.command,
            launch.env,
            launch.cols,
            launch.rows,
            None,
            format!("sess-{}", uuid::Uuid::new_v4()),
            None,
            true,
            placement,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_session(
        &self,
        workspace_id: String,
        cwd: String,
        kind: String,
        argv: Vec<String>,
        mut env: Vec<(String, String)>,
        cols: u16,
        rows: u16,
        worker_launch: Option<WorkerLaunch>,
        id: String,
        managed_launch: Option<AgentSessionLaunch>,
        _catalog_workspace: bool,
        _placement: Option<TerminalPlacement>,
        instructions: Option<tempfile::TempDir>,
    ) -> Result<SessionInfo, String> {
        if worker_launch.is_none() && self.shutting_down.load(Ordering::Acquire) {
            return Err("Terminal host is shutting down".into());
        }
        if argv.is_empty() || argv[0].trim().is_empty() {
            return Err("command must not be empty".to_string());
        }
        let cwd_path = std::path::Path::new(&cwd);
        if !cwd_path.is_absolute() {
            return Err("cwd must be absolute".to_string());
        }
        let cwd_canonical = std::fs::canonicalize(cwd_path)
            .map_err(|err| format!("could not resolve cwd {cwd}: {err}"))?;
        if let Some(launch) = &worker_launch {
            launch.check_checkout(&cwd_canonical)?;
        }
        if !cwd_canonical.is_dir() {
            return Err(format!(
                "cwd {} is not a directory",
                cwd_canonical.display()
            ));
        }

        let pty = portable_pty::native_pty_system()
            .openpty(PtySize {
                rows: rows.max(2),
                cols: cols.max(2),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| format!("could not open pty: {err}"))?;

        #[cfg(unix)]
        let nonblocking_fd = if worker_launch.is_none() {
            let fd = pty
                .master
                .as_raw_fd()
                .ok_or("PTY has no master descriptor")?;
            set_pty_nonblocking(fd).map_err(|error| format!("set PTY nonblocking: {error}"))?;
            Some(fd)
        } else {
            None
        };

        // Run attribution belongs to Claude's children, including when the
        // agent itself was started inside a chat's Bash tool.
        let run_marker = gitterm_core::codex_exec::CHAT_RUN_ENV;
        env.retain(|(name, _)| name != run_marker);
        let mut cmd = CommandBuilder::new(&argv[0]);
        cmd.env_remove(run_marker);
        cmd.args(&argv[1..]);
        cmd.cwd(&cwd_canonical);
        cmd.env("TERM", "xterm-256color");
        if worker_launch.is_some() {
            cmd.env_clear();
        }
        // Worker environments are the complete TerminalCommand environment.
        // Ordinary interactive sessions retain their inherited environment.
        for (name, value) in &env {
            cmd.env(name, value);
        }
        let blocking_reader = || {
            pty.master
                .try_clone_reader()
                .map(PtyReader::Blocking)
                .map_err(|err| format!("could not open pty reader: {err}"))
        };
        #[cfg(unix)]
        let reader = match nonblocking_fd {
            Some(fd) if tokio::runtime::Handle::try_current().is_ok() => {
                register_pty_reader(fd).map_err(|error| format!("register PTY reader: {error}"))?
            }
            _ => blocking_reader()?,
        };
        #[cfg(not(unix))]
        let reader = blocking_reader()?;
        let writer = pty
            .master
            .take_writer()
            .map_err(|err| format!("could not open pty writer: {err}"))?;
        #[cfg(target_os = "macos")]
        let title_source = self.attention.get().and_then(|hub| {
            if let Some(launch) = &worker_launch {
                Some(Arc::new(TerminalTitleSource {
                    hub: hub.clone(),
                    session: launch.session_id.clone(),
                    workspace: None,
                    fallback: String::new(),
                    closed: Mutex::default(),
                }))
            } else if _catalog_workspace {
                Some(Arc::new(TerminalTitleSource {
                    hub: hub.clone(),
                    session: managed_launch
                        .as_ref()
                        .and_then(|_| id.strip_prefix("term-"))
                        .unwrap_or(&id)
                        .into(),
                    workspace: Some(workspace_id.clone()),
                    fallback: cwd_canonical
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("Terminal")
                        .into(),
                    closed: Mutex::default(),
                }))
            } else {
                None
            }
        });
        let initial_cwd = cwd_canonical.to_string_lossy().into_owned();
        let (folders, folder) = title_folder::track(&initial_cwd).unzip();
        let worker_progress = worker_launch.as_ref().and_then(|launch| {
            launch.progress.as_ref().map(|inbox| {
                Arc::new(WorkerProgress {
                    inbox: inbox.clone(),
                    session: launch.session_id.clone(),
                })
            })
        });
        let (worker, ordinary_child, killer) = if let Some(launch) = &worker_launch {
            let child = spawn_worker_child(&*pty.master, &argv, &env, &cwd_canonical, launch)?;
            let killer = portable_pty::ChildKiller::clone_killer(&child);
            (
                Some(Arc::new(WorkerSession::new(
                    child,
                    cols,
                    rows,
                    #[cfg(target_os = "macos")]
                    TerminalTitleListener {
                        progress: worker_progress.clone(),
                        folders: folders.clone(),
                        ..TerminalTitleListener::new(title_source.clone())
                    },
                    #[cfg(not(target_os = "macos"))]
                    TerminalTitleListener {
                        progress: worker_progress.clone(),
                        folders: folders.clone(),
                        ..TerminalTitleListener::default()
                    },
                ))),
                None,
                killer,
            )
        } else {
            let child = pty
                .slave
                .spawn_command(cmd)
                .map_err(|err| format!("could not spawn {}: {err}", argv[0]))?;
            let killer = child.clone_killer();
            (None, Some(child), killer)
        };
        #[cfg(all(test, unix))]
        if worker_launch.is_some() {
            if let Some(delay) = self.worker_start_delay {
                std::thread::sleep(delay);
            }
        }
        // Darwin can discard unread output when the last slave descriptor
        // closes. Keep ours until the child is reaped and the reader is dry.
        let slave_guard = worker.is_some().then_some(pty.slave);

        let created_unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let info = SessionInfo {
            session_id: id.clone(),
            workspace_id,
            kind,
            command: argv.join(" "),
            git_root: super::server::folder_facts::nearest_git_root(&cwd_canonical)
                .and_then(|path| path.to_str())
                .map(str::to_owned),
            cwd: initial_cwd,
            running: true,
            exit_code: 0,
            created_unix_secs,
        };

        let output = Arc::new(OutputBuffer::with_title(
            info.kind == "run" && worker.is_none(),
            TerminalTitleListener {
                folders: folders.filter(|_| worker.is_none()),
                #[cfg(target_os = "macos")]
                source: title_source.clone().filter(|_| worker.is_none()),
                ..TerminalTitleListener::default()
            },
        ));
        #[cfg(unix)]
        let group = ordinary_child
            .as_ref()
            .and_then(|child| child.process_id())
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|&pid| pid > 1);
        #[cfg(unix)]
        let reader_fd = pty.master.as_raw_fd();
        #[cfg(not(unix))]
        let reader_fd = None;

        let handle = Arc::new(SessionHandle {
            info: info.clone(),
            managed_launch,
            instructions: Mutex::new(instructions),
            folder,
            worker: worker.clone(),
            #[cfg(target_os = "macos")]
            title_source,
            writer: Mutex::new(Some(writer)),
            master: Mutex::new(Some(pty.master)),
            killer: Mutex::new(Some(killer)),
            output: output.clone(),
            closing: AtomicBool::new(false),
            registry: Arc::downgrade(&self.sessions),
            runtime: tokio::runtime::Handle::try_current().ok(),
            #[cfg(target_os = "macos")]
            workspace_catalog: self
                .workspace_catalog
                .get()
                .filter(|_| _catalog_workspace && worker.is_none())
                .cloned(),
            #[cfg(unix)]
            group,
            #[cfg(unix)]
            nonblocking_fd,
            #[cfg(target_os = "macos")]
            log_kind: if worker.is_some() {
                logs::LogKind::Worker
            } else if _catalog_workspace {
                logs::LogKind::Catalog
            } else {
                logs::LogKind::Other
            },
            #[cfg(target_os = "macos")]
            log_render: Default::default(),
        });
        #[cfg(target_os = "macos")]
        {
            let mut history = output.history.lock().expect("terminal output poisoned");
            history.logs = logs::LogBuffer::new(cols.max(2), rows.max(2));
            history.set_log_mirroring(self.log_mirroring.load(Ordering::Relaxed));
            drop(history);
            if let Some(placement) = _placement {
                handle.set_log_placement(placement);
            }
        }
        // One reader feeds attach replay/live output and the worker emulator.
        // Workers reap independently: a descendant can keep the PTY open.
        let screen = worker.as_ref().map(|worker| worker.screen.clone());
        let read_worker = worker.clone();
        // Pins the master descriptor used by poll until this reader finishes.
        let read_handle = handle.clone();
        let read_thread = match reader {
            #[cfg(unix)]
            PtyReader::Ready(reader) => {
                let mut child = ordinary_child.expect("ordinary PTY child");
                tokio::spawn(async move {
                    let wait_handle = read_handle.clone();
                    let mut exited =
                        tokio::task::spawn_blocking(move || wait_handle.reap_ordinary(&mut *child));
                    let code = match read_ready_pty(&reader, &output, &mut exited).await {
                        Ok(Some(code)) => code,
                        read => {
                            if let Err(error) = read {
                                eprintln!(
                                    "[agent] read PTY output for {}: {error}",
                                    read_handle.info.session_id
                                );
                            }
                            exited.await.unwrap_or(-1)
                        }
                    };
                    drop(reader);
                    read_handle.finish(code);
                });
                None
            }
            PtyReader::Blocking(mut reader) => Some(
                std::thread::Builder::new()
                    .name(format!("pty-read-{id}"))
                    .spawn(move || {
                        let mut parser: alacritty_terminal::vte::ansi::Processor =
                            Default::default();
                        let mut buf = [0u8; OUTPUT_FRAME_BYTES];
                        loop {
                            if slave_guard.is_some() {
                                match worker_output_ready(reader_fd) {
                                    Ok(true) => {}
                                    Ok(false) => {
                                        if read_worker.as_ref().expect("worker reader").reaped() {
                                            break;
                                        }
                                        continue;
                                    }
                                    Err(error) => {
                                        eprintln!("[worker] poll PTY output: {error}");
                                        break;
                                    }
                                }
                            }
                            #[cfg(unix)]
                            let read = if let Some(fd) = nonblocking_fd {
                                read_pty_burst(reader.as_mut(), fd, &mut buf)
                            } else {
                                reader.read(&mut buf)
                            };
                            #[cfg(not(unix))]
                            let read = reader.read(&mut buf);
                            match read {
                                Ok(0) => break,
                                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                                    continue
                                }
                                Err(error) => {
                                    eprintln!("[agent] read PTY output: {error}");
                                    break;
                                }
                                Ok(n) => {
                                    let chunk = &buf[..n];
                                    if let Some(progress) = &worker_progress {
                                        progress.inbox.output(&progress.session);
                                    }
                                    if let Some(screen) = &screen {
                                        parser.advance(
                                            &mut *screen.lock().expect("worker screen poisoned"),
                                            chunk,
                                        );
                                    }
                                    output.push_blocking(chunk, read_worker.is_none());
                                }
                            }
                        }
                        drop(reader);
                        drop(slave_guard);
                        if let Some(mut child) = ordinary_child {
                            let code = read_handle.reap_ordinary(&mut *child);
                            read_handle.finish(code);
                        }
                    })
                    .map_err(|err| {
                        if let Some(worker) = &worker {
                            worker.stop_now();
                        } else if let Some(killer) =
                            handle.killer.lock().expect("killer poisoned").as_mut()
                        {
                            let _ = killer.kill();
                        }
                        format!("could not spawn reader thread: {err}")
                    })?,
            ),
        };
        if let Some(launch) = worker_launch {
            let read_thread = read_thread.expect("workers use a blocking PTY reader");
            let worker = worker.as_ref().expect("worker configured").clone();
            // A short child can be in kernel exit waiting for PTY drainage.
            // Capture birth only once the reader exists, before publication.
            if let Err(error) = worker.initialize_identity() {
                worker.discard_unpublished();
                if read_thread.join().is_err() {
                    eprintln!("[worker] unpublished PTY reader panicked");
                }
                return Err(error);
            }
            let reaper = worker.clone();
            let worker_id = id.clone();
            let reaped_handle = handle.clone();
            std::thread::Builder::new()
                .name(format!("worker-wait-{id}"))
                .spawn(move || {
                    let code = reaper.wait_reap();
                    // Drain final PTY bytes before publishing the final screen/exit.
                    if read_thread.join().is_err() {
                        eprintln!("[worker] PTY reader {worker_id} panicked");
                    }
                    reaped_handle.finish(code.unwrap_or(-1));
                    let _ = launch
                        .exit_tx
                        .send(gitterm_core::task_host::exec::WorkerExit {
                            id: worker_id,
                            session_id: launch.session_id,
                            code,
                        });
                })
                .map_err(|err| {
                    worker.stop_now();
                    worker.wait_reap();
                    format!("could not spawn worker reaper: {err}")
                })?;
        }
        let mut sessions = self.sessions.lock().expect("session registry poisoned");
        if handle.worker.is_none() && self.shutting_down.load(Ordering::Acquire) {
            handle.stop()?;
            return Err("Terminal host is shutting down".into());
        }
        handle
            .output
            .publish_live(&self.activity, handle.worker.is_some());
        #[cfg(target_os = "macos")]
        {
            let mut history = handle
                .output
                .history
                .lock()
                .expect("terminal output poisoned");
            let enabled = self.log_mirroring.load(Ordering::Relaxed);
            let previously_retained = history.logs.retained();
            history.set_log_mirroring(enabled);
            if previously_retained && !enabled {
                history.use_default_capacity();
            }
        }
        sessions.insert(id, handle);
        Ok(info)
    }

    pub(crate) fn worker(&self, id: &str) -> Result<Arc<WorkerSession>, String> {
        self.sessions
            .lock()
            .expect("session registry poisoned")
            .get(id)
            .and_then(|handle| handle.worker.clone())
            .ok_or_else(|| format!("unknown worker {id}"))
    }

    pub(crate) fn worker_exit(&self, id: &str) -> Result<Option<i32>, String> {
        let sessions = self.sessions.lock().expect("session registry poisoned");
        let handle = sessions
            .get(id)
            .filter(|handle| handle.worker.is_some())
            .ok_or_else(|| format!("unknown worker {id}"))?;
        let code = handle.output.exit_code();
        Ok(code)
    }

    pub fn list_sessions(&self, workspace_id: &str) -> Vec<SessionInfo> {
        let sessions = self.sessions.lock().expect("session registry poisoned");
        let mut infos: Vec<SessionInfo> = sessions
            .values()
            .filter(|handle| workspace_id.is_empty() || handle.info.workspace_id == workspace_id)
            .map(|handle| {
                let mut info = handle.info.clone();
                if let Some(code) = handle.output.exit_code() {
                    info.running = false;
                    info.exit_code = code;
                }
                info
            })
            .collect();
        infos.sort_by_key(|info| info.created_unix_secs);
        infos
    }

    pub fn stop_session(&self, session_id: &str) -> Result<bool, String> {
        let mut sessions = self.sessions.lock().expect("session registry poisoned");
        let handle = sessions
            .get(session_id)
            .ok_or_else(|| format!("unknown session {session_id}"))?;
        if let Some(worker) = &handle.worker {
            if handle.output.exit_code().is_some() {
                return Ok(false);
            }
            worker.signal_kill()?;
            return Ok(true);
        }

        let signalled = handle.stop()?;
        #[cfg(target_os = "macos")]
        if let Some(source) = &handle.title_source {
            // Fence the old source before another start can claim this UID.
            source.close(false);
        }
        sessions.remove(session_id);
        Ok(signalled)
    }

    pub(crate) fn shutdown_terminals(&self, restarting_for_update: bool) {
        self.shutting_down.store(true, Ordering::Release);
        let mut sessions = self.sessions.lock().expect("session registry poisoned");
        sessions.retain(|_, session| {
            if session.worker.is_some() {
                return true;
            }
            if restarting_for_update {
                session.output.report_agent_restart();
            }
            if let Err(error) = session.stop() {
                eprintln!("[agent] shut down terminal: {error}");
            }
            false
        });
    }

    pub(crate) fn session(&self, session_id: &str) -> Result<Arc<SessionHandle>, String> {
        self.sessions
            .lock()
            .expect("session registry poisoned")
            .get(session_id)
            .cloned()
            .ok_or_else(|| format!("unknown session {session_id}"))
    }

    #[cfg(test)]
    pub fn attach(&self, session_id: &str, cols: u16, rows: u16) -> Result<AttachHandles, String> {
        self.session(session_id)?.attach(cols, rows, false)
    }

    pub fn write_input(&self, session_id: &str, data: &[u8]) -> Result<(), String> {
        self.session(session_id)?.write_input(data)
    }

    #[cfg(test)]
    pub fn resize(&self, session_id: &str, cols: u16, rows: u16) -> Result<(), String> {
        self.session(session_id)?.resize(cols, rows)
    }
}

impl SessionHandle {
    pub(super) fn terminal_folder(
        &self,
    ) -> (
        super::protocol::v6::TerminalFolder,
        Option<tokio::sync::watch::Receiver<Arc<str>>>,
    ) {
        let mut watcher = self.folder.clone();
        let cwd = watcher.as_mut().map_or_else(
            || self.info.cwd.clone(),
            |watcher| watcher.borrow_and_update().to_string(),
        );
        (
            super::protocol::v6::TerminalFolder {
                cwd,
                git_root: self.info.git_root.clone(),
                initial: true,
            },
            watcher,
        )
    }

    #[cfg(test)]
    pub(super) fn has_exited(&self) -> bool {
        self.output.exit_code().is_some()
    }

    fn reap_ordinary(&self, child: &mut dyn portable_pty::Child) -> i32 {
        #[cfg(unix)]
        if let Some(group) = self.group {
            // Observe without reaping. Holding the killer lock across the
            // reap prevents an explicit Close from signalling a reused PGID.
            let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
            loop {
                let waited = unsafe {
                    libc::waitid(
                        libc::P_PID,
                        group as libc::id_t,
                        info.as_mut_ptr(),
                        libc::WEXITED | libc::WNOWAIT,
                    )
                };
                if waited == 0 {
                    break;
                }
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::Interrupted {
                    eprintln!("[agent] observe exit for {}: {error}", self.info.session_id);
                    return -1;
                }
            }
        }
        #[cfg(unix)]
        let status = if self.group.is_some() {
            let mut killer = self.killer.lock().expect("killer poisoned");
            let status = child.wait();
            killer.take();
            status
        } else {
            let status = child.wait();
            self.killer.lock().expect("killer poisoned").take();
            status
        };
        #[cfg(not(unix))]
        let status = {
            let status = child.wait();
            self.killer.lock().expect("killer poisoned").take();
            status
        };
        status
            .map(|status| status.exit_code() as i32)
            .unwrap_or_else(|error| {
                eprintln!(
                    "[agent] reap PTY child for {}: {error}",
                    self.info.session_id
                );
                -1
            })
    }

    fn stop(&self) -> Result<bool, String> {
        let mut killer = self.killer.lock().expect("killer poisoned");
        let Some(killer) = killer.as_mut() else {
            self.output.stop_waiting();
            return Ok(false);
        };
        let result = self.signal_group(killer);
        let signalled = match result {
            Ok(()) => true,
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => false,
            Err(error) => return Err(format!("could not stop {}: {error}", self.info.session_id)),
        };
        self.closing.store(true, Ordering::Release);
        self.output.stop_waiting();
        Ok(signalled)
    }

    fn signal_group(&self, killer: &mut Box<dyn ChildKiller + Send + Sync>) -> std::io::Result<()> {
        #[cfg(unix)]
        if let Some(group) = self.group {
            // portable_pty's child is a session leader. Signal its original
            // group while the unreaped leader still reserves its PID.
            if unsafe { libc::killpg(group, libc::SIGKILL) } == 0 {
                return Ok(());
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EPERM) {
                return Err(error);
            }
            #[cfg(target_os = "macos")]
            if super::worker_terminals::child_exited(group as u32).unwrap_or(false)
                && matches!(
                    gitterm_core::worker_process::macos::group_has_live_members(group as u32, None),
                    Ok(false)
                )
            {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            // The group signal can be denied even when the unreaped leader
            // can still be signalled directly.
            if unsafe { libc::kill(group, libc::SIGKILL) } == 0 {
                return Ok(());
            }
            return Err(io::Error::last_os_error());
        }
        killer.kill()
    }

    fn finish(&self, code: i32) {
        self.closing.store(true, Ordering::Release);
        drop(self.killer.lock().expect("killer poisoned").take());
        drop(self.writer.lock().expect("writer poisoned").take());
        drop(self.master.lock().expect("master poisoned").take());
        if let (None, Some(runtime)) = (&self.worker, &self.runtime) {
            let registry = self.registry.clone();
            let id = self.info.session_id.clone();
            let output = Arc::downgrade(&self.output);
            let deadline = tokio::time::Instant::now() + EXIT_REPLAY_TTL;
            runtime.spawn(async move {
                tokio::time::sleep_until(deadline).await;
                if let (Some(registry), Some(output)) = (registry.upgrade(), output.upgrade()) {
                    let mut sessions = registry.lock().expect("session registry poisoned");
                    if sessions
                        .get(&id)
                        .is_some_and(|session| Arc::ptr_eq(&session.output, &output))
                    {
                        sessions.remove(&id);
                    }
                }
            });
        }
        if let Some(instructions) = self
            .instructions
            .lock()
            .expect("instructions poisoned")
            .take()
        {
            if let Some(runtime) = &self.runtime {
                runtime.spawn_blocking(move || drop(instructions));
            } else {
                drop(instructions);
            }
        }
        self.output.finish(code);
        #[cfg(target_os = "macos")]
        if let Some(source) = &self.title_source {
            source.close(self.worker.is_some());
        }
        #[cfg(target_os = "macos")]
        if let Some((catalog, runtime)) = self.workspace_catalog.as_ref().zip(self.runtime.as_ref())
        {
            let _entered = runtime.enter();
            catalog.wake_parked_session(
                &self.info.workspace_id,
                self.managed_launch
                    .as_ref()
                    .and_then(|_| self.info.session_id.strip_prefix("term-"))
                    .unwrap_or(&self.info.session_id),
                if code == 0 {
                    gitterm_core::park::WakeReason::Finished
                } else {
                    gitterm_core::park::WakeReason::Failed
                },
                self.title_source.as_ref().map(|source| source.hub.clone()),
            );
        }
    }

    pub(crate) fn local_only(&self) -> bool {
        self.managed_launch
            .as_ref()
            .is_some_and(|launch| launch.local_browser)
    }

    pub(crate) fn matches_launch(
        &self,
        expected: &gitterm_core::remote::protocol::v6::TerminalLaunchIdentity,
    ) -> Result<(), String> {
        let cwd = std::path::Path::new(&expected.cwd);
        let same = self.info.workspace_id == expected.workspace_id
            && self.managed_launch.as_ref().is_some_and(|launch| {
                launch.kind == expected.kind
                    && launch.command == expected.command
                    && cwd.is_absolute()
                    && std::fs::canonicalize(cwd)
                        .is_ok_and(|cwd| cwd == std::path::Path::new(&launch.cwd))
            });
        if same {
            Ok(())
        } else {
            Err("Saved terminal launch differs from the agent session".into())
        }
    }

    pub(crate) fn attach(
        &self,
        cols: u16,
        rows: u16,
        live_from_start: bool,
    ) -> Result<AttachHandles, String> {
        // Snapshot replay, the live cursor and exit status under one lock.
        let attached = self.output.attach(live_from_start);
        if attached.already_exited.is_none() && cols > 0 && rows > 0 {
            self.resize(cols, rows).or_else(|error| {
                if self.closing.load(Ordering::Acquire) {
                    Ok(())
                } else {
                    Err(error)
                }
            })?;
        }
        Ok(attached)
    }

    pub(crate) fn write_input(&self, data: &[u8]) -> Result<(), String> {
        let mut writer = self.writer.lock().expect("writer poisoned");
        let writer = writer.as_mut().ok_or("terminal PTY has exited")?;
        #[cfg(unix)]
        let write = if let Some(fd) = self.nonblocking_fd {
            write_pty_all(writer.as_mut(), fd, data, &self.closing)
        } else {
            writer.write_all(data)
        };
        #[cfg(not(unix))]
        let write = writer.write_all(data);
        write
            .and_then(|_| writer.flush())
            .map_err(|err| format!("write to {} failed: {err}", self.info.session_id))
    }

    #[cfg(unix)]
    pub(crate) fn try_write_key(&self, key: u8) -> io::Result<bool> {
        if self.nonblocking_fd.is_none() {
            return Ok(false);
        }
        let mut writer = match self.writer.try_lock() {
            Ok(writer) => writer,
            Err(std::sync::TryLockError::WouldBlock) => return Ok(false),
            Err(std::sync::TryLockError::Poisoned(_)) => panic!("writer poisoned"),
        };
        let writer = writer.as_mut().ok_or(io::ErrorKind::BrokenPipe)?;
        match writer.write(&[key]) {
            Ok(written) => Ok(written == 1),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
        let mut screen = self
            .worker
            .as_ref()
            .map(|worker| worker.screen.lock().expect("worker screen poisoned"));
        let result = self
            .master
            .lock()
            .expect("master poisoned")
            .as_ref()
            .ok_or("terminal PTY has exited")?
            .resize(PtySize {
                rows: rows.max(2),
                cols: cols.max(2),
                pixel_width: 0,
                pixel_height: 0,
            });
        result.map_err(|err| format!("resize of {} failed: {err}", self.info.session_id))?;
        #[cfg(target_os = "macos")]
        {
            let mut history = self
                .output
                .history
                .lock()
                .expect("terminal output poisoned");
            let (start, end) = (history.offset(), history.end);
            history.logs.resized(start, end, cols.max(2), rows.max(2));
        }
        if let Some(screen) = &mut screen {
            screen.resize(alacritty_terminal::term::test::TermSize::new(
                cols.max(2) as usize,
                rows.max(2) as usize,
            ));
        }
        Ok(())
    }
}

#[cfg(unix)]
fn register_pty_reader(fd: i32) -> io::Result<PtyReader> {
    // The session's master is owned by the caller until we finish duplicating it.
    let owned = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?;
    // The fixture also builds against GPUI's newer Tokio. This file owns
    // the duplicate exclusively, and the agent's Tokio has no register API.
    #[allow(deprecated)]
    let reader =
        tokio::io::unix::AsyncFd::with_interest(File::from(owned), tokio::io::Interest::READABLE);
    reader.map(PtyReader::Ready)
}

#[cfg(unix)]
async fn read_ready_pty(
    reader: &tokio::io::unix::AsyncFd<File>,
    output: &Arc<OutputBuffer>,
    exited: &mut tokio::task::JoinHandle<i32>,
) -> io::Result<Option<i32>> {
    let mut buffer = vec![0; OUTPUT_FRAME_BYTES];
    loop {
        let mut ready = tokio::select! {
            code = &mut *exited => {
                // The child has exited, but descendants can keep the slave
                // open. Drain available output without waiting for EOF.
                if let Err(error) = drain_ready_pty_tail(reader, output, &mut buffer).await {
                    eprintln!("[agent] drain PTY output: {error}");
                }
                return Ok(Some(code.unwrap_or(-1)));
            }
            ready = reader.readable() => ready?,
        };
        let mut len = 0;
        let end = loop {
            match ready.try_io(|descriptor| {
                let mut file = descriptor.get_ref();
                file.read(&mut buffer[len..])
            }) {
                Err(_) => break None,
                Ok(Ok(0)) => break Some(Ok(None)),
                Ok(Ok(count)) => {
                    len += count;
                    if len == buffer.len() {
                        break None;
                    }
                }
                Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => continue,
                Ok(Err(error)) if error.raw_os_error() == Some(libc::EIO) => break Some(Ok(None)),
                Ok(Err(error)) => break Some(Err(error)),
            }
        };
        if len != 0 {
            output.push_async(&buffer[..len]).await;
        }
        if let Some(end) = end {
            return end;
        }
        if len == buffer.len() {
            tokio::task::yield_now().await;
        }
    }
}

#[cfg(unix)]
async fn drain_ready_pty_tail(
    reader: &tokio::io::unix::AsyncFd<File>,
    output: &Arc<OutputBuffer>,
    buffer: &mut [u8],
) -> io::Result<()> {
    let mut file = reader.get_ref();
    let mut drained = 0;
    while drained < LIVE_BYTES {
        match file.read(buffer) {
            Ok(0) => break,
            Ok(len) => {
                drained += len;
                output.push_async(&buffer[..len]).await;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.raw_os_error() == Some(libc::EIO) =>
            {
                break;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn set_pty_nonblocking(fd: i32) -> io::Result<()> {
    // The reader and writer duplicate this descriptor, so they share its flags.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
fn read_pty_burst(reader: &mut dyn Read, fd: i32, buffer: &mut [u8]) -> io::Result<usize> {
    let mut len = 0;
    let mut hangup = false;
    loop {
        match reader.read(&mut buffer[len..]) {
            Ok(0) => return Ok(len),
            Ok(count) => {
                len += count;
                if len == buffer.len() {
                    return Ok(len);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if len != 0 || hangup {
                    return Ok(len);
                }
                hangup = poll_pty(fd, libc::POLLIN, -1)? & (libc::POLLHUP | libc::POLLERR) != 0;
            }
            Err(_) if len != 0 => return Ok(len),
            Err(error) => return Err(error),
        }
    }
}

#[cfg(unix)]
fn write_pty_all(
    writer: &mut dyn Write,
    fd: i32,
    mut data: &[u8],
    closing: &AtomicBool,
) -> io::Result<()> {
    while !data.is_empty() {
        if closing.load(Ordering::Acquire) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        match writer.write(data) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(len) => data = &data[len..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if poll_pty(fd, libc::POLLOUT, 100)? & (libc::POLLHUP | libc::POLLERR) != 0 {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

// Only workers retain a slave guard. Poll avoids a permanently blocking read
// when that guard is the sole open slave and the child produced no output.
#[cfg(unix)]
fn worker_output_ready(fd: Option<i32>) -> std::io::Result<bool> {
    let fd = fd.ok_or_else(|| std::io::Error::other("worker PTY has no descriptor"))?;
    poll_pty(fd, libc::POLLIN, 50).map(|events| events != 0)
}

#[cfg(unix)]
fn poll_pty(fd: i32, events: i16, timeout_ms: i32) -> io::Result<i16> {
    let mut poll = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    loop {
        let result = unsafe { libc::poll(&mut poll, 1, timeout_ms) };
        if result >= 0 {
            if poll.revents & libc::POLLNVAL != 0 {
                return Err(io::Error::from_raw_os_error(libc::EBADF));
            }
            return Ok(poll.revents);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}
#[cfg(not(unix))]
fn worker_output_ready(_: Option<i32>) -> std::io::Result<bool> {
    Err(std::io::Error::other("worker PTYs require Unix"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn run_url_uses_pty_event_without_scanning_panes() {
        let output = Arc::new(OutputBuffer::with_title(
            true,
            TerminalTitleListener::default(),
        ));
        let ordinary = Arc::new(OutputBuffer::new());
        ordinary.push(b"http://localhost:3000\r\n");
        assert!(ordinary.attach(false).output_rx.take_run_url().is_none());

        let mut live = output.attach(false).output_rx;
        live.include_run_url();
        output.push(b"http://discard\r\x1b[2Kprefix \xe2\x98");
        output.push(b"\x83 \x1b[32mht");
        output.push(b"tp://localhost:4\x1b[0m");
        output.push(b"567");
        let url = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match live.recv().await.unwrap() {
                    SessionOutput::RunUrl(url) => break url,
                    SessionOutput::Data(_) => {}
                    SessionOutput::Exited(_) => panic!("unexpected exit"),
                }
            }
        })
        .await
        .expect("undelimited URL settles without more output");
        assert_eq!(&*url, "http://localhost:4567");

        for _ in 0..2 {
            let mut viewer = output.attach(false).output_rx;
            viewer.include_run_url();
            assert_eq!(viewer.take_run_url().as_deref(), Some(&*url));
            assert!(viewer.take_run_url().is_none());
        }
        let history = output.history.lock().unwrap();
        assert!(history.emulator.as_ref().unwrap().1 .1.is_none());
        assert!(history.settle_at.is_none());
    }

    #[test]
    fn update_now_interrupts_once() {
        let output = Arc::new(OutputBuffer::new());
        let mut attached = output.attach(false).output_rx;
        output.report_agent_restart();
        output.finish(0);
        output.report_agent_restart();
        assert!(matches!(
            attached.try_recv(),
            Ok(Some(SessionOutput::Data(data))) if data.as_ref() == b"\r\n[agent restarted]\r\n"
        ));
        assert!(matches!(
            attached.try_recv(),
            Ok(Some(SessionOutput::Exited(0)))
        ));
        assert!(matches!(attached.try_recv(), Ok(None)));
    }

    #[test]
    fn terminal_output_keeps_order_and_replay_when_a_reader_falls_behind() {
        let output = Arc::new(OutputBuffer::new());
        output.push(b"start");
        let mut paused = output.attach(false);
        let mut fast = output.attach(false).output_rx;
        assert_eq!(paused.replay, b"start");
        for value in 0..=LIVE_BYTES / OUTPUT_FRAME_BYTES {
            let frame = [value as u8; OUTPUT_FRAME_BYTES];
            for chunk in frame.chunks(1024) {
                output.push(chunk);
            }
            assert!(
                matches!(fast.try_recv(), Ok(Some(SessionOutput::Data(data))) if data.as_ref() == frame)
            );
        }
        assert!(matches!(paused.output_rx.try_recv(), Err(OutputLagged)));
        output.push(b"end");
        output.finish(7);
        assert!(
            matches!(fast.try_recv(), Ok(Some(SessionOutput::Data(data))) if data.as_ref() == b"end")
        );
        assert!(matches!(
            fast.try_recv(),
            Ok(Some(SessionOutput::Exited(7)))
        ));
        assert!(matches!(fast.try_recv(), Ok(None)));
        drop((fast, paused));
        assert_eq!(output.history.lock().unwrap().bytes.len(), REPLAY_BYTES);
        let recovery = output.attach(false);
        assert_eq!(recovery.replay.len(), REPLAY_BYTES);
        assert!(recovery.replay.ends_with(b"end"));
        assert_eq!(recovery.already_exited, Some(7));
    }

    #[tokio::test]
    async fn terminal_reader_still_wakes_after_a_second_attachment_closes() {
        let output = Arc::new(OutputBuffer::new());
        let mut first = output.attach(false).output_rx;
        let second = output.attach(false).output_rx;
        let read = first.recv();
        tokio::pin!(read);
        assert!(futures_util::poll!(&mut read).is_pending());
        drop(second);
        output.push(b"ready");
        let arrived = tokio::time::timeout(Duration::from_secs(1), read)
            .await
            .unwrap();
        assert!(matches!(arrived, Ok(SessionOutput::Data(data)) if data.as_ref() == b"ready"));
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn reports_child_exit_even_if_a_descendant_holds_the_slave() {
        let manager = SessionManager::default();
        let info = manager
            .start_session(
                "ws".into(),
                std::env::temp_dir().to_str().unwrap().into(),
                "shell".into(),
                vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "trap '' HUP; sleep 6 & printf 'tail'; exit 17".into(),
                ],
                Vec::new(),
                80,
                24,
            )
            .unwrap();
        let mut attachment = manager.attach(&info.session_id, 0, 0).unwrap();
        let mut data = std::mem::take(&mut attachment.replay);
        if let Some(code) = attachment.already_exited {
            assert_eq!(code, 17);
        } else {
            let code = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    match attachment.output_rx.recv().await.unwrap() {
                        SessionOutput::Data(bytes) => data.extend(bytes),
                        SessionOutput::Exited(code) => break code,
                        SessionOutput::RunUrl(_) => panic!("unexpected run URL"),
                    }
                }
            })
            .await
            .expect("leader exit does not require EOF");
            assert_eq!(code, 17);
        }
        assert_eq!(data, b"tail");
    }

    #[tokio::test]
    #[cfg(target_os = "macos")]
    async fn sixty_six_terminal_descriptors_return_to_baseline() {
        const CHILD: &str = "GITTERM_TEST_PTY_DESCRIPTOR_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "agentd::sessions::tests::sixty_six_terminal_descriptors_return_to_baseline",
                    "--nocapture",
                ])
                .env_clear()
                .env(CHILD, "1")
                .env("HOME", root.path())
                .env("TMPDIR", root.path())
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&result.stdout);
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(
                result.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{stderr}"
            );
            eprint!("{stderr}");
            return;
        }
        fn usage() -> (usize, usize) {
            let fds: Vec<_> = std::fs::read_dir("/dev/fd")
                .unwrap()
                .map(|entry| {
                    entry
                        .unwrap()
                        .file_name()
                        .to_str()
                        .unwrap()
                        .parse::<i32>()
                        .unwrap()
                })
                .collect();
            let mut ptys = HashSet::new();
            for fd in &fds {
                let mut name = [0u8; 128];
                if unsafe { libc::ioctl(*fd, libc::TIOCPTYGNAME.into(), name.as_mut_ptr()) } == 0 {
                    ptys.insert(name);
                }
            }
            (fds.len().saturating_sub(1), ptys.len())
        }

        gitterm_core::raise_open_file_limit().unwrap();
        let before = usage();
        let manager = SessionManager::default();
        let cwd = std::env::temp_dir().to_str().unwrap().to_string();
        let terminals: Vec<_> = (0..66)
            .map(|_| {
                let info = manager
                    .start_session(
                        "scale".into(),
                        cwd.clone(),
                        "shell".into(),
                        vec!["/bin/cat".into()],
                        Vec::new(),
                        80,
                        24,
                    )
                    .unwrap();
                manager.session(&info.session_id).unwrap()
            })
            .collect();
        let open = usage();
        assert_eq!(open.1, before.1 + 66);
        for terminal in &terminals {
            manager.stop_session(&terminal.info.session_id).unwrap();
        }
        assert!(manager.list_sessions("scale").is_empty());
        tokio::time::timeout(Duration::from_secs(15), async {
            while terminals
                .iter()
                .any(|terminal| terminal.output.exit_code().is_none())
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let after = usage();
        eprintln!("66-terminal lifecycle: descriptors and PTYs {before:?} → {open:?} → {after:?}");
        assert_eq!(after, before);
    }

    #[tokio::test(start_paused = true)]
    #[cfg(unix)]
    async fn exited_terminal_evicts_after_five_minutes_of_replay() {
        let manager = SessionManager::default();
        let session = manager
            .start_session(
                "ws".into(),
                std::env::temp_dir().to_string_lossy().into_owned(),
                "shell".into(),
                vec!["/bin/sh".into(), "-c".into(), "printf ended".into()],
                Vec::new(),
                80,
                24,
            )
            .unwrap();
        let id = &session.session_id;
        let wall_deadline = Instant::now() + Duration::from_secs(5);
        while manager.session(id).unwrap().output.exit_code().is_none() {
            assert!(Instant::now() < wall_deadline, "child did not exit");
            tokio::task::yield_now().await;
        }
        let replay = manager.attach(id, 0, 0).unwrap();
        assert_eq!(replay.replay, b"ended");
        assert_eq!(replay.already_exited, Some(0));
        tokio::time::advance(Duration::from_secs(299)).await;
        assert!(manager.session(id).is_ok());
        tokio::time::advance(Duration::from_secs(1)).await;
        // Tokio's timer wheel rounds sub-millisecond deadlines up.
        tokio::time::advance(Duration::from_millis(1)).await;
        while manager.session(id).is_ok() {
            assert!(Instant::now() < wall_deadline, "exit replay did not expire");
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    async fn stop_kills_a_hup_ignoring_descendant_in_the_pty_group() {
        let manager = SessionManager::default();
        let root = tempfile::tempdir().unwrap();
        let session = manager
            .start_session(
                "ws".into(),
                root.path().to_string_lossy().into_owned(),
                "shell".into(),
                vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    r#"trap '' HUP; /bin/sleep 10 & printf '%s\n' "$!"; wait"#.into(),
                ],
                Vec::new(),
                80,
                24,
            )
            .unwrap();
        let handle = manager.session(&session.session_id).unwrap();
        let mut attached = manager.attach(&session.session_id, 0, 0).unwrap();
        let mut line = std::mem::take(&mut attached.replay);
        tokio::time::timeout(Duration::from_secs(3), async {
            while !line.ends_with(b"\n") {
                let SessionOutput::Data(bytes) = attached.output_rx.recv().await.unwrap() else {
                    panic!("group leader exited before the test could stop it");
                };
                line.extend(bytes);
            }
        })
        .await
        .unwrap();
        let descendant: i32 = std::str::from_utf8(&line).unwrap().trim().parse().unwrap();
        assert_eq!(unsafe { libc::getpgid(descendant) }, handle.group.unwrap());
        assert!(manager.stop_session(&session.session_id).unwrap());
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                #[cfg(target_os = "macos")]
                let alive = gitterm_core::worker_process::macos::info(descendant as u32)
                    .unwrap()
                    .is_some();
                #[cfg(target_os = "linux")]
                let alive = std::fs::read_to_string(format!("/proc/{descendant}/stat"))
                    .ok()
                    .and_then(|stat| {
                        stat.rsplit_once(") ")
                            .map(|(_, tail)| !tail.starts_with('Z'))
                    })
                    .unwrap_or(false);
                if !alive {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("Stop must terminate the same-group descendant");
    }

    fn wait_for_exit(manager: &SessionManager, id: &str) -> i32 {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let infos = manager.list_sessions("");
            let info = infos
                .iter()
                .find(|i| i.session_id == id)
                .expect("session listed");
            if !info.running {
                return info.exit_code;
            }
            assert!(Instant::now() < deadline, "session did not exit in time");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    #[cfg(unix)]
    fn desktop_terminal_uid_retries_attach_to_the_same_pty_and_preserve_exit() {
        let cwd = tempfile::tempdir().unwrap();
        let manager = SessionManager::default();
        let launch = AgentSessionLaunch {
            cwd: cwd.path().to_str().unwrap().into(),
            kind: "codex".into(),
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                "stty -echo; printf 'started\\n'; IFS= read -r line; stty size; printf '%s' \"$line\"; exit 7".into(),
            ],
            env: vec![],
            cols: 80,
            rows: 24,
            adopt_codex_session_id: None,
            local_browser: false,
            ensure_workspace_docs: false,
            preparation: None,
        };
        let uid = "pty-placeholder";
        let started = manager
            .start_managed_terminal(
                "ws".into(),
                launch.clone(),
                uid,
                false,
                None,
                None,
                |_, _| Ok(None),
            )
            .unwrap();
        let attach = manager.attach(&started.session_id, 80, 24).unwrap();
        drop(attach);
        let retry = manager
            .start_managed_terminal(
                "ws".into(),
                AgentSessionLaunch {
                    cols: 104,
                    ..launch.clone()
                },
                uid,
                false,
                None,
                None,
                |_, _| Ok(None),
            )
            .unwrap();
        assert_eq!(retry.session_id, started.session_id);
        assert_eq!(manager.list_sessions("ws").len(), 1);
        assert!(manager
            .start_managed_terminal(
                "another workspace".into(),
                launch.clone(),
                uid,
                false,
                None,
                None,
                |_, _| Ok(None),
            )
            .is_err());
        assert!(manager
            .start_managed_terminal(
                "ws".into(),
                AgentSessionLaunch {
                    command: vec!["/bin/false".into()],
                    ..launch.clone()
                },
                uid,
                false,
                None,
                None,
                |_, _| Ok(None),
            )
            .is_err());

        let session_id = managed_terminal_id(uid).unwrap();
        let handle = manager.session(&session_id).unwrap();
        let mut expected = gitterm_core::remote::protocol::v6::TerminalLaunchIdentity {
            workspace_id: "ws".into(),
            cwd: launch.cwd.clone(),
            kind: launch.kind.clone(),
            command: launch.command.clone(),
        };
        assert!(handle.matches_launch(&expected).is_ok());
        expected.command = vec!["/bin/false".into()];
        assert!(handle.matches_launch(&expected).is_err());
        let attach = manager.attach(&session_id, 104, 35).unwrap();
        manager.write_input(&session_id, b"finished\n").unwrap();
        assert_eq!(wait_for_exit(&manager, &session_id), 7);
        let handle = manager.session(&session_id).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while handle.master.lock().unwrap().is_some() {
            assert!(
                Instant::now() < deadline,
                "exited terminal retained its PTY"
            );
            std::thread::yield_now();
        }
        assert!(handle.writer.lock().unwrap().is_none());
        assert!(handle.killer.lock().unwrap().is_none());
        drop(attach);
        let replay = manager.attach(&session_id, 0, 0).unwrap();
        assert_eq!(replay.already_exited, Some(7));
        let output = String::from_utf8(replay.replay).unwrap();
        assert_eq!(output.matches("started").count(), 1, "{output:?}");
        assert!(output.contains("35 104\r\nfinished"), "{output:?}");
        assert!(
            !manager
                .start_managed_terminal("ws".into(), launch, uid, false, None, None, |_, _| Ok(
                    None
                ))
                .unwrap()
                .running
        );
    }

    #[test]
    #[cfg(unix)]
    fn stage6_terminal_browser_credentials_stay_in_the_child_environment() {
        use gitterm_browser::browser_mcp::{BROWSER_MCP_TOKEN_ENV, BROWSER_MCP_URL_ENV};
        let manager = SessionManager::default();
        let root = tempfile::tempdir().unwrap();
        let uid = "pty-browser-fixture";
        let browser_url = format!("http://127.0.0.1:1/mcp?caller={uid}");
        let launch = AgentSessionLaunch {
            kind: "shell".into(),
            cwd: root
                .path()
                .canonicalize()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                format!(
                    r#"test -n "${BROWSER_MCP_TOKEN_ENV}" && test "${BROWSER_MCP_URL_ENV}" = '{browser_url}'"#
                ),
            ],
            env: Vec::new(),
            cols: 80,
            rows: 24,
            adopt_codex_session_id: None,
            local_browser: true,
            ensure_workspace_docs: false,
            preparation: None,
        };
        let info = manager
            .start_managed_terminal(
                "ws".into(),
                launch.clone(),
                uid,
                false,
                Some([
                    (BROWSER_MCP_URL_ENV.into(), browser_url),
                    (BROWSER_MCP_TOKEN_ENV.into(), "fixture-secret".into()),
                ]),
                None,
                |_, _| Ok(None),
            )
            .unwrap();
        assert_eq!(wait_for_exit(&manager, &info.session_id), 0);
        let handle = manager.session(&info.session_id).unwrap();
        assert!(handle.local_only());
        assert_eq!(
            handle.managed_launch.as_ref(),
            Some(&AgentSessionLaunch {
                cols: 0,
                rows: 0,
                ..launch
            })
        );
        assert!(!info.command.contains("fixture-secret"));
    }

    #[test]
    fn session_runs_and_output_is_replayable() {
        let manager = SessionManager::default();
        let info = manager
            .start_session(
                "ws".to_string(),
                std::env::temp_dir().to_string_lossy().to_string(),
                "shell".to_string(),
                vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "printf remote-hello".to_string(),
                ],
                Vec::new(),
                80,
                24,
            )
            .unwrap();
        assert!(info.running);

        let code = wait_for_exit(&manager, &info.session_id);
        assert_eq!(code, 0);

        let attach = manager.attach(&info.session_id, 0, 0).unwrap();
        let replay = String::from_utf8_lossy(&attach.replay).to_string();
        assert!(replay.contains("remote-hello"), "replay: {replay:?}");
        assert_eq!(attach.already_exited, Some(0));
    }

    #[test]
    fn stop_kills_long_running_session() {
        let manager = SessionManager::default();
        let info = manager
            .start_session(
                "ws".to_string(),
                std::env::temp_dir().to_string_lossy().to_string(),
                "shell".to_string(),
                vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "sleep 60".to_string(),
                ],
                Vec::new(),
                80,
                24,
            )
            .unwrap();

        let handle = manager.session(&info.session_id).unwrap();
        assert!(manager.stop_session(&info.session_id).unwrap());
        let deadline = Instant::now() + Duration::from_secs(10);
        let code = loop {
            if let Some(code) = handle.output.exit_code() {
                break code;
            }
            assert!(Instant::now() < deadline, "terminal did not exit");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_ne!(code, 0);
        assert!(manager.session(&info.session_id).is_err());
        assert!(manager.list_sessions("").is_empty());
    }

    #[test]
    fn input_reaches_the_child() {
        let manager = SessionManager::default();
        let info = manager
            .start_session(
                "ws".to_string(),
                std::env::temp_dir().to_string_lossy().to_string(),
                "shell".to_string(),
                vec!["/bin/cat".to_string()],
                Vec::new(),
                80,
                24,
            )
            .unwrap();

        let mut rx = manager.attach(&info.session_id, 0, 0).unwrap().output_rx;
        manager.write_input(&info.session_id, b"ping\n").unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = String::new();
        while Instant::now() < deadline && !seen.contains("ping") {
            match rx.try_recv() {
                Ok(Some(SessionOutput::Data(chunk))) => {
                    seen.push_str(&String::from_utf8_lossy(&chunk));
                }
                Ok(Some(SessionOutput::Exited(_))) => break,
                Ok(Some(SessionOutput::RunUrl(_))) => panic!("unexpected run URL"),
                Ok(None) => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(_) => break,
            }
        }
        assert!(seen.contains("ping"), "echoed output: {seen:?}");

        let _ = manager.stop_session(&info.session_id);
    }

    #[test]
    #[cfg(unix)]
    fn a_saved_terminal_id_cannot_attach_to_a_replacement_agent_session() {
        fn open_first_terminal(manager: &SessionManager) -> String {
            let session = manager
                .start_session(
                    "ws".into(),
                    std::env::temp_dir().to_string_lossy().into_owned(),
                    "shell".into(),
                    vec!["/bin/sh".into(), "-c".into(), "exit 0".into()],
                    Vec::new(),
                    80,
                    24,
                )
                .unwrap();
            assert_eq!(wait_for_exit(manager, &session.session_id), 0);
            session.session_id
        }

        let saved_id = open_first_terminal(&SessionManager::default());
        let replacement_agent = SessionManager::default();
        let fresh_id = open_first_terminal(&replacement_agent);
        assert_ne!(saved_id, fresh_id);
        assert!(replacement_agent.attach(&saved_id, 0, 0).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn attach_preserves_the_output_and_exit_that_arrive_during_its_resize() {
        let manager = SessionManager::default();
        let info = manager
            .start_session(
                "ws".into(),
                std::env::temp_dir().to_string_lossy().into_owned(),
                "shell".into(),
                vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "IFS= read -r line; printf 'tail:%s' \"$line\"".into(),
                ],
                Vec::new(),
                80,
                24,
            )
            .unwrap();
        let handle = manager.sessions.lock().unwrap()[&info.session_id].clone();
        let master = handle.master.lock().unwrap();
        let attach = std::thread::scope(|scope| {
            let attach = scope.spawn(|| manager.attach(&info.session_id, 100, 30));
            let deadline = Instant::now() + Duration::from_secs(10);
            while handle.output.history.lock().unwrap().attachments.is_empty() {
                assert!(Instant::now() < deadline, "attach did not subscribe");
                std::thread::sleep(Duration::from_millis(1));
            }
            manager
                .write_input(&info.session_id, b"finished\n")
                .unwrap();
            while !handle.closing.load(Ordering::Acquire) {
                assert!(Instant::now() < deadline, "terminal did not begin closing");
                std::thread::sleep(Duration::from_millis(1));
            }
            drop(master);
            assert_eq!(wait_for_exit(&manager, &info.session_id), 0);
            attach.join().unwrap().unwrap()
        });

        let mut received = attach.replay;
        let mut code = attach.already_exited;
        let mut live = attach.output_rx;
        let deadline = Instant::now() + Duration::from_secs(10);
        while code.is_none() {
            match live.try_recv() {
                Ok(Some(SessionOutput::Data(chunk))) => received.extend(chunk),
                Ok(Some(SessionOutput::Exited(exit))) => code = Some(exit),
                Ok(Some(SessionOutput::RunUrl(_))) => panic!("unexpected run URL"),
                Ok(None) => {
                    assert!(Instant::now() < deadline, "attached stream missed the exit");
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("attached stream: {error:?}"),
            }
        }
        assert_eq!(code, Some(0));
        assert!(
            String::from_utf8_lossy(&received).contains("tail:finished"),
            "the attach skipped output before exit: {received:?}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn attached_input_does_not_wait_for_the_session_registry() {
        let manager = SessionManager::default();
        let info = manager
            .start_session(
                "ws".into(),
                std::env::temp_dir().to_string_lossy().into_owned(),
                "shell".into(),
                vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "IFS= read -r line; printf 'echo:%s' \"$line\"".into(),
                ],
                Vec::new(),
                80,
                24,
            )
            .unwrap();
        let session = manager.session(&info.session_id).unwrap();
        let mut attachment = session.attach(80, 24, false).unwrap();
        let not_blocked = std::thread::scope(|scope| {
            let registry = manager.sessions.lock().unwrap();
            let (sent, received) = std::sync::mpsc::channel();
            let write = scope.spawn(move || {
                assert!(session.try_write_key(b'i').unwrap());
                sent.send(session.write_input(b"nput\n")).unwrap();
            });
            let result = received.recv_timeout(Duration::from_millis(300));
            drop(registry);
            write.join().unwrap();
            result
        });
        assert!(
            matches!(not_blocked, Ok(Ok(()))),
            "attached input waited for the registry"
        );
        assert_eq!(wait_for_exit(&manager, &info.session_id), 0);
        while let Ok(Some(SessionOutput::Data(data))) = attachment.output_rx.try_recv() {
            attachment.replay.extend(data);
        }
        assert!(String::from_utf8_lossy(&attachment.replay).contains("echo:input"));
    }

    #[test]
    fn rejects_empty_command_and_bad_cwd() {
        let manager = SessionManager::default();
        assert!(manager
            .start_session(
                "ws".into(),
                "/tmp".into(),
                "shell".into(),
                vec![],
                Vec::new(),
                80,
                24
            )
            .is_err());
        assert!(manager
            .start_session(
                "ws".into(),
                "not-absolute".into(),
                "shell".into(),
                vec!["/bin/sh".into()],
                Vec::new(),
                80,
                24
            )
            .is_err());
    }
}
