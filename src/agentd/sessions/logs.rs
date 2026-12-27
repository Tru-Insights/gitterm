use super::{OutputHistory, SessionHandle, SessionManager, LIVE_BYTES, REPLAY_BYTES};
use crate::agentd::{
    protocol::v6::{TerminalArea, TerminalPlacement},
    terminal_logs::render::{Replay, Resize, LOG_BYTES},
};
use alacritty_terminal::term::TermMode;
use std::{
    collections::VecDeque,
    path::Path,
    sync::{atomic::Ordering, Arc},
};
use tokio::sync::Semaphore;

const MAX_RESIZES: usize = 64;
const MAX_TITLE_CHARS: usize = 256;

pub(super) enum LogKind {
    Catalog,
    Worker,
    Other,
}

#[derive(Default)]
pub(super) struct LogBuffer {
    title: Option<String>,
    enabled: bool,
    start_offset: u64,
    sizes: VecDeque<Resize>,
    alternate_on_exit: bool,
}

impl LogBuffer {
    pub(super) fn new(cols: u16, rows: u16) -> Self {
        Self {
            sizes: VecDeque::from([Resize {
                offset: 0,
                cols,
                rows,
            }]),
            ..Self::default()
        }
    }

    pub(super) fn retained(&self) -> bool {
        self.enabled && self.title.is_some()
    }

    pub(super) fn resized(&mut self, start: u64, end: u64, cols: u16, rows: u16) {
        self.trim_sizes(start);
        if self
            .sizes
            .back()
            .is_some_and(|mark| mark.cols == cols && mark.rows == rows)
        {
            return;
        }
        if self.sizes.back().is_some_and(|mark| mark.offset == end) {
            self.sizes.pop_back();
        }
        if self.sizes.len() == MAX_RESIZES {
            self.sizes.pop_front();
        }
        self.sizes.push_back(Resize {
            offset: end,
            cols,
            rows,
        });
    }

    pub(super) fn trim_sizes(&mut self, start: u64) {
        // The final resize at or before the ring head supplies its geometry.
        while self.sizes.get(1).is_some_and(|mark| mark.offset <= start) {
            self.sizes.pop_front();
        }
    }

    pub(super) fn finish(&mut self, mode: TermMode) {
        self.alternate_on_exit = mode.contains(TermMode::ALT_SCREEN);
    }
}

impl OutputHistory {
    pub(super) fn offset(&self) -> u64 {
        self.end - self.bytes.len() as u64
    }

    pub(super) fn set_log_mirroring(&mut self, enabled: bool) {
        if self.logs.enabled == enabled {
            return;
        }
        self.logs.enabled = enabled;
        if self.logs.retained() {
            self.logs.start_offset = self.end.saturating_sub(REPLAY_BYTES as u64);
        }
    }

    pub(super) fn use_default_capacity(&mut self) {
        let capacity = if self.attachments.is_empty() {
            REPLAY_BYTES
        } else {
            LIVE_BYTES
        };
        let excess = self.bytes.len().saturating_sub(capacity);
        self.bytes.drain(..excess);
        if self.bytes.capacity() > capacity {
            self.bytes.shrink_to(capacity);
        }
        let start = self.offset();
        self.logs.trim_sizes(start);
    }
}

impl SessionHandle {
    fn log_title(&self) -> Option<String> {
        let history = self
            .output
            .history
            .lock()
            .expect("terminal output poisoned");
        if history.logs.retained() {
            history.logs.title.clone()
        } else {
            None
        }
    }

    pub(in crate::agentd) fn log_render_lane(&self) -> Arc<Semaphore> {
        self.log_render
            .get_or_init(|| Arc::new(Semaphore::new(1)))
            .clone()
    }

    pub(in crate::agentd) fn log_replay(&self) -> Option<(String, Replay)> {
        let history = self
            .output
            .history
            .lock()
            .expect("terminal output poisoned");
        if !history.logs.retained() {
            return None;
        }
        let title = history.logs.title.clone()?;
        let end = history.end;
        let ring_head = history.offset();
        let offset = ring_head.max(history.logs.start_offset);
        let data = history.copy((offset - ring_head) as usize, (end - offset) as usize);
        let alternate = history
            .emulator
            .as_ref()
            .map_or(history.logs.alternate_on_exit, |(_, modes)| {
                modes.0.mode().contains(TermMode::ALT_SCREEN)
            });
        Some((
            title,
            Replay {
                bytes: data,
                offset,
                resize: history.logs.sizes.iter().copied().collect(),
                alternate,
            },
        ))
    }

    pub(in crate::agentd) fn set_log_placement(&self, placement: TerminalPlacement) {
        if matches!(self.log_kind, LogKind::Other) {
            return;
        }
        let mut history = self
            .output
            .history
            .lock()
            .expect("terminal output poisoned");
        let previously_retained = history.logs.retained();
        history.logs.title = (placement.area == TerminalArea::Main as i32).then(|| {
            let fallback = if placement.tab_title.is_empty() {
                "Terminal"
            } else {
                &placement.tab_title
            };
            let folder = matches!(self.log_kind, LogKind::Worker)
                .then(|| Path::new(&self.info.cwd).file_name())
                .flatten()
                .map(|name| name.to_string_lossy());
            folder
                .as_deref()
                .unwrap_or(fallback)
                .chars()
                .take(MAX_TITLE_CHARS)
                .collect()
        });
        match (previously_retained, history.logs.retained()) {
            (true, false) => history.use_default_capacity(),
            (false, true) => {
                history.logs.start_offset = history.end.saturating_sub(REPLAY_BYTES as u64);
            }
            _ => {}
        }
    }
}

impl SessionManager {
    pub(in crate::agentd) fn set_log_mirroring(&self, enabled: bool) {
        let sessions = self.sessions.lock().expect("session registry poisoned");
        if self.log_mirroring.swap(enabled, Ordering::Relaxed) == enabled {
            return;
        }
        for handle in sessions.values() {
            let mut history = handle
                .output
                .history
                .lock()
                .expect("terminal output poisoned");
            history.set_log_mirroring(enabled);
            if !enabled {
                history.use_default_capacity();
            }
        }
    }

    pub(in crate::agentd) fn log_session(&self, id: &str) -> Option<Arc<SessionHandle>> {
        self.sessions
            .lock()
            .expect("session registry poisoned")
            .get(id)
            .filter(|handle| {
                handle
                    .output
                    .history
                    .lock()
                    .expect("terminal output poisoned")
                    .logs
                    .retained()
            })
            .cloned()
    }

    pub(in crate::agentd) fn log_index(&self) -> Vec<(String, String)> {
        let sessions = self.sessions.lock().expect("session registry poisoned");
        let mut names: Vec<_> = sessions
            .iter()
            .filter_map(|(id, handle)| handle.log_title().map(|title| (id.clone(), title)))
            .collect();
        drop(sessions);
        names.sort_unstable_by(|(a_id, a_title), (b_id, b_title)| {
            (a_title, a_id).cmp(&(b_title, b_id))
        });
        names
    }
}

pub(super) fn capacity(history: &OutputHistory, default: usize) -> usize {
    if history.logs.retained() {
        LOG_BYTES
    } else {
        default
    }
}

#[cfg(test)]
impl SessionManager {
    pub(in crate::agentd) fn log_test_session(
        &self,
        id: &str,
        placement: TerminalPlacement,
        catalog: bool,
        worker: bool,
    ) -> Arc<SessionHandle> {
        let output = Arc::new(super::OutputBuffer::new());
        output.history.lock().unwrap().logs = LogBuffer::new(80, 24);
        let handle = Arc::new(SessionHandle {
            info: super::SessionInfo {
                session_id: id.into(),
                workspace_id: if catalog {
                    "fixture-workspace".into()
                } else {
                    String::new()
                },
                kind: "shell".into(),
                command: "fixture".into(),
                git_root: None,
                cwd: if worker {
                    "/tmp/fixture-task-folder".into()
                } else {
                    "/tmp/fixture-checkout".into()
                },
                running: true,
                exit_code: 0,
                created_unix_secs: 0,
            },
            managed_launch: None,
            instructions: std::sync::Mutex::new(None),
            folder: None,
            worker: None,
            title_source: None,
            writer: Default::default(),
            master: Default::default(),
            killer: Default::default(),
            output,
            closing: Default::default(),
            registry: Arc::downgrade(&self.sessions),
            runtime: None,
            workspace_catalog: None,
            group: None,
            nonblocking_fd: None,
            log_kind: if worker {
                LogKind::Worker
            } else if catalog {
                LogKind::Catalog
            } else {
                LogKind::Other
            },
            log_render: Default::default(),
        });
        let mut sessions = self.sessions.lock().unwrap();
        handle
            .output
            .history
            .lock()
            .unwrap()
            .set_log_mirroring(self.log_mirroring.load(Ordering::Relaxed));
        handle.set_log_placement(placement);
        sessions.insert(id.into(), handle.clone());
        handle
    }
}

#[cfg(test)]
impl SessionHandle {
    pub(in crate::agentd) fn log_test_write(&self, bytes: &[u8]) {
        self.output.push(bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resize_overflow_keeps_the_bytes_before_the_oldest_mark() {
        let sessions = SessionManager::default();
        sessions.set_log_mirroring(true);
        let terminal = sessions.log_test_session(
            "fixture",
            TerminalPlacement {
                area: TerminalArea::Main.into(),
                tab_title: "Fixture".into(),
            },
            true,
            false,
        );
        terminal.log_test_write(b"old output\r\n");
        for i in 0..MAX_RESIZES as u16 {
            terminal.log_test_write(b"x");
            let mut history = terminal.output.history.lock().unwrap();
            let (start, end) = (history.offset(), history.end);
            history.logs.resized(start, end, 20 + i, 24);
        }
        let (_, replay) = terminal.log_replay().unwrap();
        assert_eq!(replay.resize.len(), MAX_RESIZES);
        assert_eq!(replay.resize[0].cols, 20);
        assert!(replay.resize[0].offset > 0);
        assert_eq!(replay.offset, 0);
        assert!(replay.bytes.starts_with(b"old output\r\n"));
    }

    #[test]
    fn enabling_logs_keeps_the_live_backlog_private_to_attached_readers() {
        let sessions = SessionManager::default();
        let terminal = sessions.log_test_session(
            "fixture",
            TerminalPlacement {
                area: TerminalArea::Main.into(),
                tab_title: "Fixture".into(),
            },
            true,
            false,
        );
        let mut live = terminal.output.attach(false).output_rx;
        let already_live = REPLAY_BYTES + 64 * 1024;
        for _ in 0..already_live / 1024 {
            terminal.log_test_write(&[b'x'; 1024]);
        }

        sessions.set_log_mirroring(true);
        let replay = terminal.log_replay().unwrap().1;
        assert_eq!(replay.bytes.len(), REPLAY_BYTES);
        assert_eq!(replay.offset, (already_live - REPLAY_BYTES) as u64);
        let mut delivered = 0;
        while let Some(super::super::SessionOutput::Data(chunk)) = live.try_recv().unwrap() {
            delivered += chunk.len();
        }
        assert_eq!(delivered, already_live);
    }

    #[test]
    fn mirror_keeps_extra_bytes_without_changing_reattach_or_backpressure() {
        let sessions = SessionManager::default();
        let terminal = sessions.log_test_session(
            "fixture",
            TerminalPlacement {
                area: TerminalArea::Main.into(),
                tab_title: "Fixture".into(),
            },
            true,
            false,
        );
        let mut phrase = vec![b'x'; 7_000];
        phrase.extend(b"\r\n");
        for _ in 0..300 {
            terminal.log_test_write(&phrase);
        }
        assert_eq!(
            terminal.output.history.lock().unwrap().bytes.len(),
            REPLAY_BYTES
        );
        sessions.set_log_mirroring(true);
        assert_eq!(terminal.log_replay().unwrap().1.bytes.len(), REPLAY_BYTES);
        for _ in 0..400 {
            terminal.log_test_write(&phrase);
        }
        {
            let history = terminal.output.history.lock().unwrap();
            assert_eq!(history.bytes.len(), LOG_BYTES);
            assert!(history.bytes.capacity() <= LOG_BYTES);
        }
        let mut fast = terminal.output.attach(true);
        assert_eq!(fast.replay.len(), REPLAY_BYTES);
        let mut slow = terminal.output.attach(false);
        let frames = 1 + LIVE_BYTES / phrase.len();
        for _ in 0..frames {
            terminal.log_test_write(&phrase);
            assert!(fast.output_rx.try_recv().unwrap().is_some());
        }
        assert!(
            slow.output_rx.try_recv().is_err(),
            "a lagging live reader still has a 1 MiB budget"
        );
        assert_eq!(slow.output_rx.reset_to_replay().0.len(), REPLAY_BYTES);
        drop(slow);
        drop(fast);
        assert_eq!(
            terminal.output.history.lock().unwrap().bytes.len(),
            LOG_BYTES
        );
        sessions.set_log_mirroring(false);
        assert!(terminal.log_replay().is_none());
        let history = terminal.output.history.lock().unwrap();
        assert_eq!(history.bytes.len(), REPLAY_BYTES);
        assert!(history.bytes.capacity() <= REPLAY_BYTES);
    }
}
