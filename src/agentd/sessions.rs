//! Agent-owned PTY sessions.
//!
//! The agent is the durable process host: sessions keep running while
//! desktops connect and disconnect. Each session owns a PTY child, a
//! bounded ring buffer of recent output (replayed on attach so a fresh
//! desktop sees scrollback), and a broadcast channel for live output.
//! Sessions do not survive an agent restart; tmux-behind-agent is the
//! documented upgrade path if that ever matters.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use gitterm_core::remote::launch::{managed_terminal_id, AgentSessionLaunch};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize};
use tokio::sync::broadcast;

use super::worker_terminals::{spawn_worker_child, WorkerLaunch, WorkerSession};

/// Bytes of recent output kept per session for reattach replay.
const RING_CAPACITY: usize = 256 * 1024;
/// Broadcast depth; slow receivers drop old chunks (they already got the
/// replay, and terminals tolerate gaps far better than blocking the PTY).
const BROADCAST_CAPACITY: usize = 512;

#[derive(Debug, Clone)]
pub enum SessionOutput {
    Data(Vec<u8>),
    Exited(i32),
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

struct SessionHandle {
    info: SessionInfo,
    managed_launch: Option<AgentSessionLaunch>,
    worker: Option<Arc<WorkerSession>>,
    writer: Mutex<Box<dyn Write + Send>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    ring: Arc<Mutex<VecDeque<u8>>>,
    output_tx: broadcast::Sender<SessionOutput>,
    exit: Arc<Mutex<Option<i32>>>,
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
    pub output_rx: broadcast::Receiver<SessionOutput>,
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
                if let Some(code) = *handle.exit.lock().expect("exit slot poisoned") {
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
        let mut reader = pty
            .master
            .try_clone_reader()
            .map_err(|err| format!("could not open pty reader: {err}"))?;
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

        let (output_tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        let ring = Arc::new(Mutex::new(VecDeque::with_capacity(RING_CAPACITY / 4)));
        let exit = Arc::new(Mutex::new(None));

        let handle = Arc::new(SessionHandle {
            info: info.clone(),
            managed_launch,
            worker: worker.clone(),
            writer: Mutex::new(writer),
            master: Mutex::new(pty.master),
            killer: Mutex::new(killer),
            ring: ring.clone(),
            output_tx: output_tx.clone(),
            exit: exit.clone(),
        });
        // One reader feeds attach replay/live output and the worker emulator.
        // Workers reap independently: a descendant can keep the PTY open.
        let screen = worker.as_ref().map(|worker| worker.screen.clone());
        let read_exit = exit.clone();
        let read_output = output_tx.clone();
        let read_worker = worker.clone();
        // Pins the master descriptor used by poll until this reader finishes.
        let read_handle = worker.as_ref().map(|_| handle.clone());
        let read_thread = std::thread::Builder::new()
            .name(format!("pty-read-{id}"))
            .spawn(move || {
                #[cfg(unix)]
                let reader_fd = read_handle
                    .as_ref()
                    .and_then(|handle| handle.master.lock().expect("master poisoned").as_raw_fd());
                #[cfg(not(unix))]
                let reader_fd = None;
                let mut parser: alacritty_terminal::vte::ansi::Processor = Default::default();
                let mut buf = [0u8; 8192];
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
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(error) => {
                            eprintln!("[agent] read PTY output: {error}");
                            break;
                        }
                        Ok(n) => {
                            let chunk = buf[..n].to_vec();
                            if let Some(screen) = &screen {
                                parser.advance(
                                    &mut *screen.lock().expect("worker screen poisoned"),
                                    &chunk,
                                );
                            }
                            {
                                let mut ring = ring.lock().expect("ring poisoned");
                                ring.extend(chunk.iter().copied());
                                while ring.len() > RING_CAPACITY {
                                    ring.pop_front();
                                }
                                let _ = read_output.send(SessionOutput::Data(chunk));
                            }
                        }
                    }
                }
                drop(read_handle);
                if let Some(mut child) = ordinary_child {
                    let code = child
                        .wait()
                        .map(|status| status.exit_code() as i32)
                        .unwrap_or(-1);
                    *read_exit.lock().expect("exit slot poisoned") = Some(code);
                    let _ = read_output.send(SessionOutput::Exited(code));
                }
            })
            .map_err(|err| {
                if let Some(worker) = &worker {
                    worker.stop_now();
                } else {
                    let _ = handle.killer.lock().expect("killer poisoned").kill();
                }
                format!("could not spawn reader thread: {err}")
            })?;
        if let Some(launch) = worker_launch {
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
            std::thread::Builder::new()
                .name(format!("worker-wait-{id}"))
                .spawn(move || {
                    let code = reaper.wait_reap();
                    // Drain final PTY bytes before publishing the final screen/exit.
                    if read_thread.join().is_err() {
                        eprintln!("[worker] PTY reader {worker_id} panicked");
                    }
                    *exit.lock().expect("exit slot poisoned") = Some(code.unwrap_or(-1));
                    let _ = output_tx.send(SessionOutput::Exited(code.unwrap_or(-1)));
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
        let code = *handle.exit.lock().expect("exit slot poisoned");
        Ok(code)
    }

    pub fn list_sessions(&self, workspace_id: &str) -> Vec<SessionInfo> {
        let sessions = self.sessions.lock().expect("session registry poisoned");
        let mut infos: Vec<SessionInfo> = sessions
            .values()
            .filter(|handle| workspace_id.is_empty() || handle.info.workspace_id == workspace_id)
            .map(|handle| {
                let mut info = handle.info.clone();
                if let Some(code) = *handle.exit.lock().expect("exit slot poisoned") {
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
        if handle.exit.lock().expect("exit slot poisoned").is_some() {
            return Ok(false);
        }
        if let Some(worker) = &handle.worker {
            worker.signal_kill()?;
            return Ok(true);
        }
        handle
            .killer
            .lock()
            .expect("killer poisoned")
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

    pub fn attach(&self, session_id: &str, cols: u16, rows: u16) -> Result<AttachHandles, String> {
        let handle = {
            let sessions = self.sessions.lock().expect("session registry poisoned");
            sessions.get(session_id).cloned()
        };
        let Some(handle) = handle else {
            return Err(format!("unknown session {session_id}"));
        };
        // The reader publishes all output before recording exit. Read the exit
        // slot after subscribing and while the replay snapshot is pinned, so a
        // concurrent exit cannot skip live output queued after the snapshot.
        let (output_rx, replay, already_exited) = {
            let ring = handle.ring.lock().expect("ring poisoned");
            let output_rx = handle.output_tx.subscribe();
            let already_exited = *handle.exit.lock().expect("exit slot poisoned");
            (output_rx, ring.iter().copied().collect(), already_exited)
        };
        if already_exited.is_none() && cols > 0 && rows > 0 {
            self.resize(session_id, cols, rows).or_else(|error| {
                match *handle.exit.lock().expect("exit slot poisoned") {
                    Some(_) => Ok(()),
                    None => Err(error),
                }
            })?;
        }
        Ok(AttachHandles {
            replay,
            output_rx,
            already_exited,
        })
    }

    pub fn write_input(&self, session_id: &str, data: &[u8]) -> Result<(), String> {
        let handle = {
            let sessions = self.sessions.lock().expect("session registry poisoned");
            sessions.get(session_id).cloned()
        };
        let Some(handle) = handle else {
            return Err(format!("unknown session {session_id}"));
        };
        let mut writer = handle.writer.lock().expect("writer poisoned");
        writer
            .write_all(data)
            .and_then(|_| writer.flush())
            .map_err(|err| format!("write to {session_id} failed: {err}"))
    }

    pub fn resize(&self, session_id: &str, cols: u16, rows: u16) -> Result<(), String> {
        let handle = {
            let sessions = self.sessions.lock().expect("session registry poisoned");
            sessions.get(session_id).cloned()
        };
        let Some(handle) = handle else {
            return Err(format!("unknown session {session_id}"));
        };
        let mut screen = handle
            .worker
            .as_ref()
            .map(|worker| worker.screen.lock().expect("worker screen poisoned"));
        let result = handle
            .master
            .lock()
            .expect("master poisoned")
            .resize(PtySize {
                rows: rows.max(2),
                cols: cols.max(2),
                pixel_width: 0,
                pixel_height: 0,
            });
        result.map_err(|err| format!("resize of {session_id} failed: {err}"))?;
        if let Some(screen) = &mut screen {
            screen.resize(alacritty_terminal::term::test::TermSize::new(
                cols.max(2) as usize,
                rows.max(2) as usize,
            ));
        }
        Ok(())
    }
}

// Only workers retain a slave guard. Poll avoids a permanently blocking read
// when that guard is the sole open slave and the child produced no output.
#[cfg(unix)]
fn worker_output_ready(fd: Option<i32>) -> std::io::Result<bool> {
    let fd = fd.ok_or_else(|| std::io::Error::other("worker PTY has no descriptor"))?;
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let result = unsafe { libc::poll(&mut poll, 1, 50) };
        if result >= 0 {
            return Ok(result > 0);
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
                Ok(SessionOutput::Data(chunk)) => {
                    seen.push_str(&String::from_utf8_lossy(&chunk));
                }
                Ok(SessionOutput::Exited(_)) => break,
                Err(broadcast::error::TryRecvError::Empty) => {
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
            while handle.output_tx.receiver_count() == 0 {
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
                Ok(SessionOutput::Data(chunk)) => received.extend(chunk),
                Ok(SessionOutput::Exited(exit)) => code = Some(exit),
                Err(broadcast::error::TryRecvError::Empty) => {
                    assert!(Instant::now() < deadline, "attached stream missed the exit");
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("attached stream: {error}"),
            }
        }
        assert_eq!(code, Some(0));
        assert!(
            String::from_utf8_lossy(&received).contains("tail:finished"),
            "the attach skipped output before exit: {received:?}"
        );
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
