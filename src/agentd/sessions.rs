//! Agent-owned PTY sessions.
//!
//! The agent is the durable process host: sessions keep running while
//! desktops connect and disconnect. Each session owns a PTY child, a
//! bounded ring buffer of recent output (replayed on attach so a fresh
//! desktop sees scrollback) also used to batch live output.
//! Sessions do not survive an agent restart; tmux-behind-agent is the
//! documented upgrade path if that ever matters.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
#[cfg(unix)]
use std::{fs::File, io, os::fd::BorrowedFd};

use gitterm_core::remote::launch::{managed_terminal_id, AgentSessionLaunch};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize};
use tokio::sync::Notify;

use super::worker_terminals::{spawn_worker_child, WorkerLaunch, WorkerSession};

/// Bytes of recent output kept per session for reattach replay.
const REPLAY_BYTES: usize = 256 * 1024;
/// Live readers have independent cursors and can fall behind by this much
/// before they must reconnect. This bound is independent of PTY read sizes.
const LIVE_BYTES: usize = 1024 * 1024;
const OUTPUT_FRAME_BYTES: usize = 64 * 1024;
const BULK_FRAME_BYTES: u64 = 16 * 1024;

#[derive(Debug, Clone)]
pub enum SessionOutput {
    Data(prost::bytes::Bytes),
    Exited(i32),
}

struct OutputBuffer {
    history: Mutex<OutputHistory>,
    changed: Notify,
}

#[derive(Default)]
struct OutputHistory {
    bytes: VecDeque<u8>,
    end: u64,
    exit: Option<i32>,
    attachments: usize,
    // When only one attachment exists, it can ask for a particular offset
    // before the next wake. During HTTP/2 backpressure it leaves this empty.
    wake_after: Option<u64>,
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
}

impl OutputBuffer {
    fn new() -> Self {
        Self {
            history: Mutex::default(),
            changed: Notify::new(),
        }
    }

    fn push(&self, bytes: &[u8]) {
        let mut history = self.history.lock().expect("terminal output poisoned");
        let attached = history.attachments != 0;
        let capacity = if attached { LIVE_BYTES } else { REPLAY_BYTES };
        debug_assert!(bytes.len() <= capacity);
        let excess = (history.bytes.len() + bytes.len()).saturating_sub(capacity);
        history.bytes.drain(..excess);
        history.bytes.extend(bytes);
        history.end += bytes.len() as u64;
        let wake = history.attachments > 1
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

    fn finish(&self, code: i32) {
        self.history.lock().expect("terminal output poisoned").exit = Some(code);
        self.changed.notify_waiters();
    }

    fn exit_code(&self) -> Option<i32> {
        self.history.lock().expect("terminal output poisoned").exit
    }

    fn attach(self: &Arc<Self>) -> AttachHandles {
        let mut history = self.history.lock().expect("terminal output poisoned");
        history.attachments += 1;
        let replay_len = history.bytes.len().min(REPLAY_BYTES);
        AttachHandles {
            replay: history.copy(history.bytes.len() - replay_len, replay_len),
            output_rx: OutputReceiver {
                output: self.clone(),
                cursor: history.end,
                finished: false,
            },
            already_exited: history.exit,
        }
    }
}

pub struct OutputReceiver {
    output: Arc<OutputBuffer>,
    cursor: u64,
    finished: bool,
}

#[derive(Debug)]
pub struct OutputLagged;

enum OutputRead {
    Ready(SessionOutput),
    Empty,
    Batch,
}

impl OutputReceiver {
    #[cfg(test)]
    pub fn try_recv(&mut self) -> Result<Option<SessionOutput>, OutputLagged> {
        match Self::read(&self.output, &mut self.cursor, &mut self.finished, false)? {
            OutputRead::Ready(output) => Ok(Some(output)),
            OutputRead::Empty | OutputRead::Batch => Ok(None),
        }
    }

    fn read(
        output: &OutputBuffer,
        cursor: &mut u64,
        finished: &mut bool,
        can_batch: bool,
    ) -> Result<OutputRead, OutputLagged> {
        let mut history = output.history.lock().expect("terminal output poisoned");
        let pending = history.end - *cursor;
        history.wake_after = None;
        if pending > history.bytes.len() as u64 {
            return Err(OutputLagged);
        }
        if pending != 0 {
            // Interactive replies go straight out. Moderate bursts have one
            // short opportunity to collect more bytes into the gRPC frame
            // while the PTY reader continues draining into the buffer.
            if can_batch
                && history.attachments == 1
                && history.exit.is_none()
                && (1024..BULK_FRAME_BYTES).contains(&pending)
            {
                history.wake_after = Some(*cursor + BULK_FRAME_BYTES);
                return Ok(OutputRead::Batch);
            }
            let offset = history.bytes.len() - pending as usize;
            let len = (pending as usize).min(OUTPUT_FRAME_BYTES);
            *cursor += len as u64;
            return Ok(OutputRead::Ready(SessionOutput::Data(
                history.copy(offset, len).into(),
            )));
        }
        let exit = history.exit.filter(|_| !*finished);
        *finished |= exit.is_some();
        if history.attachments == 1 && history.exit.is_none() {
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
                &mut self.cursor,
                &mut self.finished,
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
        history.attachments -= 1;
        if history.attachments == 0 {
            history.wake_after = None;
            let excess = history.bytes.len().saturating_sub(REPLAY_BYTES);
            history.bytes.drain(..excess);
            history.bytes.shrink_to(REPLAY_BYTES);
        } else if history.attachments == 1 {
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
    worker: Option<Arc<WorkerSession>>,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    killer: Mutex<Option<Box<dyn ChildKiller + Send + Sync>>>,
    output: Arc<OutputBuffer>,
    #[cfg(unix)]
    nonblocking_fd: Option<i32>,
}

#[derive(Default)]
pub struct SessionManager {
    sessions: Mutex<HashMap<String, Arc<SessionHandle>>>,
    pending_terminals: Mutex<HashSet<String>>,
    #[cfg(all(test, unix))]
    worker_start_delay: Option<std::time::Duration>,
}

pub struct AttachHandles {
    pub replay: Vec<u8>,
    pub output_rx: OutputReceiver,
    pub already_exited: Option<i32>,
}

impl SessionManager {
    pub(crate) fn start_managed_terminal(
        &self,
        workspace_id: String,
        mut launch: AgentSessionLaunch,
        uid: &str,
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
                return Ok(info);
            }
            if !pending.insert(id.clone()) {
                return Err("Desktop terminal is still starting; reopen it to attach".into());
            }
        }
        let result = self.spawn_session(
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
        );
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
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_session(
        &self,
        workspace_id: String,
        cwd: String,
        kind: String,
        argv: Vec<String>,
        env: Vec<(String, String)>,
        cols: u16,
        rows: u16,
        worker_launch: Option<WorkerLaunch>,
        id: String,
        managed_launch: Option<AgentSessionLaunch>,
    ) -> Result<SessionInfo, String> {
        if argv.is_empty() || argv[0].trim().is_empty() {
            return Err("command must not be empty".to_string());
        }
        let cwd_path = std::path::Path::new(&cwd);
        if !cwd_path.is_absolute() {
            return Err("cwd must be absolute".to_string());
        }
        let cwd_canonical = std::fs::canonicalize(cwd_path)
            .map_err(|err| format!("could not resolve cwd {cwd}: {err}"))?;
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

        let mut cmd = CommandBuilder::new(&argv[0]);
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
        let (worker, ordinary_child, killer) = if worker_launch.is_some() {
            let child = spawn_worker_child(&*pty.master, &argv, &env, &cwd_canonical)?;
            let killer = portable_pty::ChildKiller::clone_killer(&child);
            (
                Some(Arc::new(WorkerSession::new(child, cols, rows))),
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
        let mut slave_guard = Some(pty.slave);
        if worker.is_none() {
            drop(slave_guard.take());
        }

        let created_unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let info = SessionInfo {
            session_id: id.clone(),
            workspace_id,
            kind,
            command: argv.join(" "),
            cwd: cwd_canonical.to_string_lossy().to_string(),
            running: true,
            exit_code: 0,
            created_unix_secs,
        };

        let output = Arc::new(OutputBuffer::new());
        #[cfg(unix)]
        let reader_fd = pty.master.as_raw_fd();
        #[cfg(not(unix))]
        let reader_fd = None;

        let handle = Arc::new(SessionHandle {
            info: info.clone(),
            managed_launch,
            worker: worker.clone(),
            writer: Mutex::new(Some(writer)),
            master: Mutex::new(Some(pty.master)),
            killer: Mutex::new(Some(killer)),
            output: output.clone(),
            #[cfg(unix)]
            nonblocking_fd,
        });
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
                    if let Err(error) = read_ready_pty(&reader, &output).await {
                        eprintln!(
                            "[agent] read PTY output for {}: {error}",
                            read_handle.info.session_id
                        );
                    }
                    drop(reader);
                    let code = tokio::task::spawn_blocking(move || {
                        child
                            .wait()
                            .map(|status| status.exit_code() as i32)
                            .unwrap_or(-1)
                    })
                    .await
                    .unwrap_or(-1);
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
                                            drop(slave_guard.take());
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
                                    if let Some(screen) = &screen {
                                        parser.advance(
                                            &mut *screen.lock().expect("worker screen poisoned"),
                                            chunk,
                                        );
                                    }
                                    output.push(chunk);
                                }
                            }
                        }
                        drop(reader);
                        drop(slave_guard);
                        if let Some(mut child) = ordinary_child {
                            let code = child
                                .wait()
                                .map(|status| status.exit_code() as i32)
                                .unwrap_or(-1);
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
        self.sessions
            .lock()
            .expect("session registry poisoned")
            .insert(id, handle);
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
        let handle = {
            let sessions = self.sessions.lock().expect("session registry poisoned");
            sessions.get(session_id).cloned()
        };
        let Some(handle) = handle else {
            return Err(format!("unknown session {session_id}"));
        };
        if handle.output.exit_code().is_some() {
            return Ok(false);
        }
        if let Some(worker) = &handle.worker {
            worker.signal_kill()?;
            return Ok(true);
        }
        let mut killer = handle.killer.lock().expect("killer poisoned");
        let Some(killer) = killer.as_mut() else {
            return Ok(false);
        };
        killer
            .kill()
            .map_err(|err| format!("could not stop {session_id}: {err}"))?;
        Ok(true)
    }

    /// Remove exited sessions from the registry (list keeps them visible
    /// until then so exit codes can be observed).
    pub fn remove_session(&self, session_id: &str) -> bool {
        self.sessions
            .lock()
            .expect("session registry poisoned")
            .remove(session_id)
            .is_some()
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
        self.session(session_id)?.attach(cols, rows)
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
    fn finish(&self, code: i32) {
        self.output.finish(code);
        // Retain replay and exit status, but return the kernel PTY as soon as
        // the reader and child are gone. A later attach only reads the replay.
        drop(self.killer.lock().expect("killer poisoned").take());
        drop(self.writer.lock().expect("writer poisoned").take());
        drop(self.master.lock().expect("master poisoned").take());
    }

    pub(crate) fn attach(&self, cols: u16, rows: u16) -> Result<AttachHandles, String> {
        // Snapshot replay, the live cursor and exit status under one lock.
        let attached = self.output.attach();
        if attached.already_exited.is_none() && cols > 0 && rows > 0 {
            self.resize(cols, rows)
                .or_else(|error| match self.output.exit_code() {
                    Some(_) => Ok(()),
                    None => Err(error),
                })?;
        }
        Ok(attached)
    }

    pub(crate) fn write_input(&self, data: &[u8]) -> Result<(), String> {
        let mut writer = self.writer.lock().expect("writer poisoned");
        let writer = writer.as_mut().ok_or("terminal PTY has exited")?;
        #[cfg(unix)]
        let write = if let Some(fd) = self.nonblocking_fd {
            write_pty_all(writer.as_mut(), fd, data)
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
    tokio::io::unix::AsyncFd::with_interest(File::from(owned), tokio::io::Interest::READABLE)
        .map(PtyReader::Ready)
}

#[cfg(unix)]
async fn read_ready_pty(
    reader: &tokio::io::unix::AsyncFd<File>,
    output: &OutputBuffer,
) -> io::Result<()> {
    let mut buffer = vec![0; OUTPUT_FRAME_BYTES];
    loop {
        let mut ready = reader.readable().await?;
        let mut len = 0;
        let end = loop {
            match ready.try_io(|descriptor| {
                let mut file = descriptor.get_ref();
                file.read(&mut buffer[len..])
            }) {
                Err(_) => break None,
                Ok(Ok(0)) => break Some(Ok(())),
                Ok(Ok(count)) => {
                    len += count;
                    if len == buffer.len() {
                        break None;
                    }
                }
                Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => continue,
                Ok(Err(error)) if error.raw_os_error() == Some(libc::EIO) => break Some(Ok(())),
                Ok(Err(error)) => break Some(Err(error)),
            }
        };
        if len != 0 {
            output.push(&buffer[..len]);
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
fn write_pty_all(writer: &mut dyn Write, fd: i32, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        match writer.write(data) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(len) => data = &data[len..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if poll_pty(fd, libc::POLLOUT, -1)? & (libc::POLLHUP | libc::POLLERR) != 0 {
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

    #[test]
    fn terminal_output_keeps_order_and_replay_when_a_reader_falls_behind() {
        let output = Arc::new(OutputBuffer::new());
        output.push(b"start");
        let mut paused = output.attach();
        let mut fast = output.attach().output_rx;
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
        let recovery = output.attach();
        assert_eq!(recovery.replay.len(), REPLAY_BYTES);
        assert!(recovery.replay.ends_with(b"end"));
        assert_eq!(recovery.already_exited, Some(7));
    }

    #[tokio::test]
    async fn terminal_reader_still_wakes_after_a_second_attachment_closes() {
        let output = Arc::new(OutputBuffer::new());
        let mut first = output.attach().output_rx;
        let second = output.attach().output_rx;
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
        };
        let uid = "pty-placeholder";
        let started = manager
            .start_managed_terminal("ws".into(), launch.clone(), uid)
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
            )
            .unwrap();
        assert_eq!(retry.session_id, started.session_id);
        assert_eq!(manager.list_sessions("ws").len(), 1);
        assert!(manager
            .start_managed_terminal("another workspace".into(), launch.clone(), uid)
            .is_err());
        assert!(manager
            .start_managed_terminal(
                "ws".into(),
                AgentSessionLaunch {
                    command: vec!["/bin/false".into()],
                    ..launch.clone()
                },
                uid
            )
            .is_err());

        let session_id = managed_terminal_id(uid).unwrap();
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
                .start_managed_terminal("ws".into(), launch, uid)
                .unwrap()
                .running
        );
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

        assert!(manager.stop_session(&info.session_id).unwrap());
        let code = wait_for_exit(&manager, &info.session_id);
        assert_ne!(code, 0);
        assert!(manager.remove_session(&info.session_id));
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
            while handle.output.history.lock().unwrap().attachments == 0 {
                assert!(Instant::now() < deadline, "attach did not subscribe");
                std::thread::sleep(Duration::from_millis(1));
            }
            manager
                .write_input(&info.session_id, b"finished\n")
                .unwrap();
            assert_eq!(wait_for_exit(&manager, &info.session_id), 0);
            drop(master);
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
        let mut attachment = session.attach(80, 24).unwrap();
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
