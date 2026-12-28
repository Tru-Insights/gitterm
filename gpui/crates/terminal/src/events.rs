use crate::session::IoControl;
use alacritty_terminal::event::{Event, EventListener};
use parking_lot::Mutex;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
};

#[derive(Clone, Default)]
pub enum Action {
    Shutdown,
    ChangeTitle(String),
    ClipboardStore(String),
    ClipboardLoad(Arc<dyn Fn(&str) -> String + Sync + Send>),
    OpenUrl(String),
    #[default]
    Ignore,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchLocation {
    pub cwd: std::path::PathBuf,
    pub git_root: Option<std::path::PathBuf>,
}

/// One slot per UI effect. No output bytes or growing event backlog live here.
#[derive(Default)]
pub struct PendingEvents {
    pub title: Option<String>,
    pub run_url: Option<String>,
    pub cwd: Option<std::path::PathBuf>,
    pub launch_location: Option<LaunchLocation>,
    pub clipboard_store: Option<String>,
    pub bell: bool,
    pub exited: bool,
    pub error: Option<String>,
    pub restored_startup: Option<gitterm_core::task_host::RestoredStartup>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SessionState {
    #[default]
    Running,
    Exited(Option<i32>),
    AgentRestarted,
    TerminalEnded,
    Error(String),
    ReadOnly(String),
    Cancelled,
}
impl SessionState {
    pub fn message(&self) -> Option<String> {
        match self {
            Self::Running => None,
            Self::Exited(Some(code)) => Some(format!("Shell exited (status {code})")),
            Self::Exited(None) => Some("Shell exited (signal / status unavailable)".into()),
            Self::TerminalEnded => Some("Terminal ended".into()),
            Self::AgentRestarted => Some("Terminal exited: agent restarted".into()),
            Self::Error(error) => {
                Some(format!("Terminal error: {error} (exit status unavailable)"))
            }
            Self::ReadOnly(notice) => Some(notice.clone()),
            Self::Cancelled => Some("Session closed".into()),
        }
    }
}

const NOTIFICATION_PENDING: u8 = 1 << 0;
const VIEW_HIDDEN: u8 = 1 << 1;

#[derive(Default)]
struct Shared {
    control: OnceLock<Arc<IoControl>>,
    state: Mutex<SessionState>,
    input_rejected: AtomicBool,
    restoring: AtomicBool,
    restore_notice: Mutex<Option<String>>,
    dirty: AtomicBool,
    notification: AtomicU8,
    view_wake: tokio::sync::Notify,
    effects_dirty: AtomicBool,
    replaying: AtomicBool,
    output_ready: AtomicBool,
    revision: AtomicU64,
    output_revision: AtomicU64,
    pending: Mutex<PendingEvents>,
    startup: Mutex<(bool, Option<Vec<u8>>)>,
}

#[derive(Clone, Default)]
pub(crate) struct EventProxy(Arc<Shared>);

impl EventProxy {
    pub(crate) fn report_run_url(&self, url: String) {
        self.queue_effect(|pending| pending.run_url = Some(url));
        self.mark_dirty();
    }

    pub(crate) fn report_launch_location(&self, cwd: String, git_root: Option<String>) {
        self.queue_effect(|pending| {
            pending.launch_location = Some(LaunchLocation {
                cwd: cwd.into(),
                git_root: git_root.map(Into::into),
            });
        });
        self.mark_dirty();
    }

    pub fn report_cwd(&self, cwd: std::path::PathBuf) {
        self.queue_effect(|pending| pending.cwd = Some(cwd));
        self.mark_dirty();
    }
    #[cfg(any(test, feature = "test-local-pty"))]
    pub fn set_startup(&self, command: String) {
        let mut startup = self.0.startup.lock();
        let mut bytes = command
            .replace("\r\n", "\n")
            .replace('\n', "\r")
            .into_bytes();
        bytes.push(b'\r');
        startup.1 = Some(bytes);
        self.send_startup(&mut startup);
    }
    pub fn prompt_ready(&self) {
        let mut startup = self.0.startup.lock();
        startup.0 = true;
        self.send_startup(&mut startup);
    }
    fn send_startup(&self, startup: &mut (bool, Option<Vec<u8>>)) {
        if startup.0
            && let Some(bytes) = startup.1.take()
            && !self
                .0
                .control
                .get()
                .is_some_and(|control| control.input(bytes.into(), false))
        {
            self.record_error("startup command input admission failed".into());
        }
    }
    pub fn set_control(&self, control: Arc<IoControl>) {
        let _ = self.0.control.set(control);
    }
    pub fn state(&self) -> SessionState {
        let state = self.0.state.lock().clone();
        if state == SessionState::Running && self.0.restoring.load(Ordering::Acquire) {
            SessionState::ReadOnly(self.0.restore_notice.lock().clone().unwrap_or_else(|| {
                "Waiting for this Mac’s agent to restore the saved chat…".into()
            }))
        } else {
            state
        }
    }
    pub(crate) fn set_restoring(&self, restoring: bool) {
        if self.0.restoring.swap(restoring, Ordering::AcqRel) != restoring {
            self.mark_dirty();
        }
    }
    pub(crate) fn set_restore_notice(&self, notice: Option<String>) {
        let mut current = self.0.restore_notice.lock();
        if *current != notice {
            *current = notice;
            drop(current);
            self.mark_dirty();
        }
    }

    pub(crate) fn report_restored_startup(
        &self,
        startup: gitterm_core::task_host::RestoredStartup,
    ) {
        self.queue_effect(|pending| pending.restored_startup = Some(startup));
        self.mark_dirty();
    }
    pub fn set_state(&self, state: SessionState) {
        if self.transition_state(state) {
            self.queue_effect(|pending| pending.exited = true);
            self.mark_dirty();
        }
    }
    fn transition_state(&self, state: SessionState) -> bool {
        let mut current = self.0.state.lock();
        if *current != SessionState::Running {
            return false;
        }
        *current = state;
        true
    }
    pub fn reject_input(&self, rejected: bool) {
        if self.0.input_rejected.swap(rejected, Ordering::AcqRel) != rejected {
            self.mark_dirty();
        }
    }
    pub fn input_rejected(&self) -> bool {
        self.0.input_rejected.load(Ordering::Acquire)
    }
    pub fn is_dirty(&self) -> bool {
        self.0.dirty.load(Ordering::Acquire) || self.0.effects_dirty.load(Ordering::Acquire)
    }
    pub fn clear_dirty(&self) {
        self.0.dirty.store(false, Ordering::Release);
    }
    pub fn output_ready(&self) -> bool {
        self.0.output_ready.load(Ordering::Acquire)
    }
    pub fn output_revision(&self) -> u64 {
        self.0.output_revision.load(Ordering::Acquire)
    }
    pub fn record_output(&self) {
        self.0.output_revision.fetch_add(1, Ordering::AcqRel);
    }
    pub fn revision(&self) -> u64 {
        self.0.revision.load(Ordering::Acquire)
    }
    /// Advance under the terminal lock whenever grid text/coordinates can change.
    /// Keep paint notification separate, including during deferred startup.
    pub fn invalidate(&self) {
        self.0.revision.fetch_add(1, Ordering::AcqRel);
    }
    pub fn mark_dirty(&self) {
        self.mark_snapshot_dirty();
        if self
            .0
            .notification
            .fetch_or(NOTIFICATION_PENDING, Ordering::AcqRel)
            == 0
        {
            self.wake_view();
        }
    }

    pub fn mark_snapshot_dirty(&self) {
        self.0.dirty.store(true, Ordering::Release);
    }
    pub async fn view_woken(&self) {
        self.0.view_wake.notified().await;
    }

    pub fn wake_view(&self) {
        self.0.view_wake.notify_one();
    }

    pub fn set_view_visible(&self, visible: bool) {
        if visible {
            // The reader and the show callback publish through the same word.
            // Output on either side of this transition therefore has a wake.
            let previous = self
                .0
                .notification
                .fetch_and(!VIEW_HIDDEN, Ordering::AcqRel);
            if previous == VIEW_HIDDEN | NOTIFICATION_PENDING {
                self.wake_view();
            }
        } else {
            self.0.notification.fetch_or(VIEW_HIDDEN, Ordering::AcqRel);
        }
    }

    pub fn visible_notification_pending(&self) -> bool {
        self.0.notification.load(Ordering::Acquire) == NOTIFICATION_PENDING
    }

    pub fn effects_pending(&self) -> bool {
        self.0.effects_dirty.load(Ordering::Acquire)
    }

    /// Only a visible terminal can consume the paint notification.
    pub fn take_notification(&self) -> bool {
        self.0
            .notification
            .compare_exchange(NOTIFICATION_PENDING, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
    pub fn record_error(&self, error: String) {
        self.set_state(SessionState::Error(error.clone()));
        self.record_failure(error);
    }
    pub(crate) fn record_agent_error(&self, error: String) {
        // An RPC failure can leave a live session for Close to stop.
        self.set_state(SessionState::Error(error.clone()));
        self.queue_effect(|pending| pending.error = Some(error));
        self.mark_dirty();
    }
    pub(crate) fn set_replaying(&self, replaying: bool) {
        self.0.replaying.store(replaying, Ordering::Relaxed);
    }
    fn record_failure(&self, error: String) {
        if let Some(control) = self.0.control.get() {
            control.stop();
        }
        self.queue_effect(|pending| pending.error = Some(error));
        self.mark_dirty();
    }
    fn queue_effect(&self, update: impl FnOnce(&mut PendingEvents)) {
        let mut pending = self.0.pending.lock();
        update(&mut pending);
        let first = !self.0.effects_dirty.swap(true, Ordering::AcqRel);
        drop(pending);
        if first {
            self.wake_view();
        }
    }
    pub fn take(&self) -> PendingEvents {
        let mut pending = self.0.pending.lock();
        self.0.effects_dirty.store(false, Ordering::Release);
        std::mem::take(&mut *pending)
    }
}

impl EventListener for EventProxy {
    fn send_event(&self, event: Event) {
        // Called under the terminal lock, including on the parser thread. Replies
        // bypass UI delivery entirely, so hiding/pausing the view cannot lose them.
        match event {
            Event::PtyWrite(_) | Event::Bell | Event::ClipboardStore(..)
                if self.0.replaying.load(Ordering::Relaxed) =>
            {
                return;
            }
            Event::PtyWrite(text) => {
                if let Some(control) = self.0.control.get() {
                    if !control.input(text.into_bytes().into(), true)
                        && !control.is_closed()
                        && self.state() == SessionState::Running
                    {
                        self.record_error("terminal reply queue exhausted".into());
                    }
                } else {
                    self.record_error("terminal reply before PTY initialization".into());
                }
            }
            Event::Title(title) => self.queue_effect(|pending| pending.title = Some(title)),
            Event::ResetTitle => self.queue_effect(|pending| pending.title = Some(String::new())),
            Event::Bell => self.queue_effect(|pending| pending.bell = true),
            Event::ClipboardStore(_, text) => {
                self.queue_effect(|pending| pending.clipboard_store = Some(text))
            }
            Event::ChildExit(code) => self.set_state(SessionState::Exited(Some(code))),
            Event::Exit => self.set_state(SessionState::Exited(None)),
            Event::Wakeup => self.0.output_ready.store(true, Ordering::Release),
            // Config keeps Alacritty's copy-only OSC52 policy. No clipboard reads.
            Event::ClipboardLoad(..) => {}
            _ => {}
        }
        self.mark_dirty();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn notifications_are_consumed_independently_of_snapshots_and_effects() {
        let proxy = EventProxy::default();
        proxy.send_event(Event::Title("Placeholder".into()));
        assert!(proxy.take_notification());
        assert!(!proxy.take_notification());
        assert!(proxy.is_dirty(), "hidden snapshot still needs syncing");
        assert_eq!(proxy.take().title.as_deref(), Some("Placeholder"));
        // A new change between notification and paint must publish again.
        proxy.mark_dirty();
        proxy.clear_dirty();
        assert!(proxy.take_notification());
        assert!(!proxy.take_notification());
    }
    #[test]
    fn ui_effects_coalesce_and_survive_snapshot_dirty_reset() {
        let proxy = EventProxy::default();
        for i in 0..10_000 {
            proxy.send_event(Event::Title(i.to_string()));
        }
        proxy.send_event(Event::Bell);
        // A title can arrive between view event delivery and snapshot sync.
        proxy.clear_dirty();
        assert!(proxy.is_dirty());
        let pending = proxy.take();
        assert_eq!(pending.title.as_deref(), Some("9999"));
        assert!(pending.bell);
        assert!(!proxy.is_dirty());
    }
}

#[cfg(test)]
#[test]
fn pending_restore_can_switch_back_to_running_without_an_exit_event() {
    let proxy = EventProxy::default();
    proxy.set_restoring(true);
    assert!(matches!(proxy.state(), SessionState::ReadOnly(_)));
    assert!(!proxy.take().exited);
    proxy.set_restoring(false);
    assert_eq!(proxy.state(), SessionState::Running);
    assert!(!proxy.take().exited);
}
