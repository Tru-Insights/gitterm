//! Headless task workers hosted by the agent's ordinary attachable PTY sessions.
use std::{
    collections::HashSet,
    io::Write,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use alacritty_terminal::{
    grid::Dimensions,
    index::{Column, Point},
    term::{test::TermSize, Term},
};
#[cfg(unix)]
use gitterm_core::worker_process::verify_identity;
use gitterm_core::{
    task_host::{
        command::TerminalCommand,
        exec::{
            ExecFuture, WorkerExit, WorkerId, WorkerState, WorkerTerminals, WORKER_COLS,
            WORKER_ROWS,
        },
    },
    tasks::model::LaunchIdentity,
    worker_process::capture_identity,
};
use tokio::sync::mpsc;

use super::sessions::{SessionManager, TerminalTitleListener};

/// Construct with the same manager the agent's attach service uses. No workers
/// or runtime tasks start until `spawn`; S5 owns this adapter's lifetime.
pub struct AgentWorkerTerminals {
    sessions: Arc<SessionManager>,
    workers: Arc<Mutex<WorkerRegistry>>,
    exit_tx: mpsc::UnboundedSender<WorkerExit>,
    exit_rx: Mutex<Option<mpsc::UnboundedReceiver<WorkerExit>>>,
    receipt_dir: Option<PathBuf>,
    progress: Option<Arc<super::task_host::progress::Inbox>>,
}

#[derive(Default)]
struct WorkerRegistry {
    ids: HashSet<WorkerId>,
    stopped: bool,
    guard_shutdown_deadline: Option<Instant>,
}

impl AgentWorkerTerminals {
    pub(super) fn receipt_dir(&self) -> Option<&std::path::Path> {
        self.receipt_dir.as_deref()
    }

    pub fn new(sessions: Arc<SessionManager>) -> Self {
        let (exit_tx, exit_rx) = mpsc::unbounded_channel();
        Self {
            sessions,
            workers: Arc::new(Mutex::new(WorkerRegistry::default())),
            exit_tx,
            exit_rx: Mutex::new(Some(exit_rx)),
            receipt_dir: None,
            progress: None,
        }
    }

    pub(super) fn install_progress(&mut self, progress: Arc<super::task_host::progress::Inbox>) {
        self.progress = Some(progress);
    }

    #[cfg(not(test))]
    pub(super) fn with_guard(
        sessions: Arc<SessionManager>,
        agent_root: &std::path::Path,
    ) -> Result<Self, String> {
        let mut terminals = Self::new(sessions);
        let path = agent_root.join("worker-exit-receipts");
        let mut directory = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            directory.mode(0o700);
        }
        match directory.create(&path) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(error) => {
                return Err(format!(
                    "create worker receipt directory {}: {error}",
                    path.display()
                ))
            }
        }
        let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
            format!(
                "inspect worker receipt directory {}: {error}",
                path.display()
            )
        })?;
        if !metadata.is_dir() {
            return Err(format!(
                "worker receipt directory is not a directory: {}",
                path.display()
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
                return Err(format!(
                    "worker receipt directory must belong to the agent with mode 0700: {}",
                    path.display()
                ));
            }
        }
        terminals.receipt_dir = Some(path);
        Ok(terminals)
    }

    pub(super) fn ids(&self) -> Vec<WorkerId> {
        self.workers
            .lock()
            .expect("workers poisoned")
            .ids
            .iter()
            .cloned()
            .collect()
    }

    /// Fence new launches before waiting for every owned child to be reaped.
    pub(super) async fn shutdown(&self) -> Result<(), String> {
        let guard_deadline = {
            let mut workers = self.workers.lock().expect("workers poisoned");
            workers.stopped = true;
            // Both the driver and the host can join shutdown.
            self.guard_stop_budget().map(|budget| {
                *workers
                    .guard_shutdown_deadline
                    .get_or_insert_with(|| Instant::now() + budget)
            })
        };
        let mut errors = Vec::new();
        let ids = self.ids();
        if guard_deadline.is_some() {
            // Signal all guards before joining. Their grace periods overlap.
            for id in &ids {
                if let Ok(worker) = self.worker(id) {
                    worker.interrupt_guard();
                }
            }
        }
        for id in ids {
            match self.child_identity(&id) {
                Ok(Some(identity)) => {
                    let result = match self.termination(
                        &id,
                        &identity,
                        Duration::from_secs(2),
                        guard_deadline,
                    ) {
                        Ok(wait) => wait.await,
                        Err(error) => Err(error),
                    };
                    if let Err(error) = result {
                        errors.push(format!("stop worker {id}: {error}"));
                    }
                }
                Ok(None) => {}
                Err(error) => errors.push(error),
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    fn guard_stop_budget(&self) -> Option<Duration> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if self.receipt_dir.is_some() {
            return Some(super::worker_guard::STOP_DEADLINE);
        }
        None
    }

    fn termination(
        &self,
        id: &str,
        expected: &LaunchIdentity,
        grace: Duration,
        shared_deadline: Option<Instant>,
    ) -> Result<ExecFuture<'static, ()>, String> {
        let worker = self.worker(id)?;
        let sessions = self.sessions.clone();
        let expected = expected.clone();
        let id = id.to_owned();
        let budget = self
            .guard_stop_budget()
            .unwrap_or(grace + Duration::from_secs(5));
        let deadline = shared_deadline.unwrap_or_else(|| Instant::now() + budget);
        Ok(Box::pin(async move {
            let wait = async {
                tokio::task::spawn_blocking(move || worker.terminate(&expected, grace, deadline))
                    .await
                    .map_err(|error| format!("terminate worker task: {error}"))??;
                // The reaper publishes only after the reader drains the final screen.
                while sessions.worker_exit(&id)?.is_none() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Ok(())
            };
            tokio::time::timeout_at(deadline.into(), wait)
                .await
                .map_err(|_| format!("worker {id} did not shut down within {budget:?}"))?
        }))
    }

    fn worker(&self, id: &str) -> Result<Arc<WorkerSession>, String> {
        if !self
            .workers
            .lock()
            .expect("workers poisoned")
            .ids
            .contains(id)
        {
            return Err(format!("unknown worker {id}"));
        }
        self.sessions.worker(id)
    }
}

impl WorkerTerminals for AgentWorkerTerminals {
    fn spawn(&self, command: TerminalCommand, session_id: String) -> ExecFuture<'_, WorkerId> {
        Box::pin(async move {
            if self
                .exit_rx
                .lock()
                .expect("exit receiver poisoned")
                .is_some()
            {
                return Err("take worker exit events before spawning".into());
            }
            // Group ownership is currently implemented only for Unix PTYs.
            if !cfg!(unix) {
                return Err("headless workers require Unix process-group ownership".into());
            }
            let sessions = self.sessions.clone();
            let launch = WorkerLaunch {
                expected_checkout: command.cwd.clone(),
                session_id,
                exit_tx: self.exit_tx.clone(),
                receipt_dir: self.receipt_dir.clone(),
                progress: self.progress.clone(),
            };
            let workers = self.workers.clone();
            tokio::task::spawn_blocking(move || {
                // Register inside the blocking job, even if its awaiter is
                // cancelled. Never hold the registry across spawning/PTY IO.
                if workers.lock().expect("workers poisoned").stopped {
                    return Err("worker owner stopped".into());
                }
                let mut argv = vec![command.program];
                argv.extend(command.args);
                let cwd = command
                    .cwd
                    .into_os_string()
                    .into_string()
                    .map_err(|_| "worker cwd is not valid UTF-8".to_string())?;
                let id = sessions
                    .start_inner(
                        String::new(),
                        cwd,
                        "worker".into(),
                        argv,
                        command.env.into_iter().collect(),
                        WORKER_COLS,
                        WORKER_ROWS,
                        Some(launch),
                    )
                    .map(|info| info.session_id)?;
                let mut workers = workers.lock().expect("workers poisoned");
                workers.ids.insert(id.clone());
                if workers.stopped {
                    sessions.worker(&id)?.stop_now();
                }
                Ok(id)
            })
            .await
            .map_err(|error| format!("start worker task: {error}"))?
        })
    }

    fn screen_text(&self, id: &str) -> Result<String, String> {
        let worker = self.worker(id)?;
        let term = worker.screen.lock().expect("worker screen poisoned");
        // Same export as the app: includes the first history cell and handles
        // wrapping, wide characters, combining characters and tab spacers.
        Ok(term.bounds_to_string(
            Point::new(term.topmost_line(), Column(0)),
            Point::new(term.bottommost_line(), term.last_column()),
        ))
    }

    fn state(&self, id: &str) -> Result<WorkerState, String> {
        let worker = self.worker(id)?;
        Ok(match self.sessions.worker_exit(id)? {
            Some(_) => WorkerState::Exited {
                code: worker.child.lock().expect("worker child poisoned").code,
            },
            None => WorkerState::Running,
        })
    }

    fn uses_worker_guard(&self) -> bool {
        self.receipt_dir.is_some()
    }

    fn admit_provider(&self, id: &str) -> Result<(), String> {
        let worker = self.worker(id)?;
        let mut state = worker.child.lock().expect("worker child poisoned");
        if let Some(guard) = &mut state.guard {
            if guard.started {
                return Ok(());
            }
            guard
                .pipe
                .as_mut()
                .ok_or("worker guard already stopped")?
                .write_all(b"g")
                .map_err(|error| format!("admit provider for {id}: {error}"))?;
            guard.started = true;
        }
        Ok(())
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn guarded_exit_receipt(
        &self,
        session: &str,
    ) -> Result<Option<gitterm_core::tasks::WorkerExitReceipt>, String> {
        let Some(root) = &self.receipt_dir else {
            return Ok(None);
        };
        let path = super::worker_recovery::receipt_path(root, session);
        match std::fs::read(&path) {
            Ok(bytes) => {
                let receipt: gitterm_core::tasks::WorkerExitReceipt =
                    serde_json::from_slice(&bytes).map_err(|error| {
                        format!("decode worker receipt {}: {error}", path.display())
                    })?;
                if receipt.session_id != session {
                    return Err(format!(
                        "worker receipt names another session: {}",
                        path.display()
                    ));
                }
                if receipt.tracking_failed || super::worker_recovery::receipt_groups_live(&receipt)?
                {
                    return Err(format!(
                        "worker receipt has unverified process groups: {}",
                        path.display()
                    ));
                }
                Ok(Some(receipt))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("read worker receipt {}: {error}", path.display())),
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn consume_guarded_exit(&self, session: &str) -> Result<(), String> {
        let Some(root) = &self.receipt_dir else {
            return Ok(());
        };
        let path = super::worker_recovery::receipt_path(root, session);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("remove worker receipt {}: {error}", path.display())),
        }
    }

    fn child_identity(&self, id: &str) -> Result<Option<LaunchIdentity>, String> {
        let worker = self.worker(id)?;
        let state = worker.child.lock().expect("worker child poisoned");
        Ok(state.child.as_ref().and(state.identity.clone()))
    }

    fn paste<'a>(&'a self, id: &'a str, text: &'a str) -> ExecFuture<'a, ()> {
        Box::pin(async move {
            let worker = self.worker(id)?;
            let sessions = self.sessions.clone();
            let id = id.to_owned();
            let text = text.to_owned();
            tokio::task::spawn_blocking(move || {
                if worker
                    .child
                    .lock()
                    .expect("worker child poisoned")
                    .child
                    .is_none()
                {
                    return Err(format!("cannot paste to exited worker {id}"));
                }
                // Programmatic task input uses the pane's raw input path; the
                // caller owns Enter and any bracketed-paste framing.
                sessions.write_input(&id, text.as_bytes())
            })
            .await
            .map_err(|error| format!("paste worker task: {error}"))?
        })
    }

    fn terminate<'a>(
        &'a self,
        id: &'a str,
        expected: &'a LaunchIdentity,
        grace: Duration,
    ) -> ExecFuture<'a, ()> {
        match self.termination(id, expected, grace, None) {
            Ok(wait) => wait,
            Err(error) => Box::pin(async move { Err(error) }),
        }
    }

    fn guarded_stop(
        &self,
        id: &str,
        expected: &LaunchIdentity,
    ) -> Result<ExecFuture<'static, ()>, String> {
        self.termination(id, expected, Duration::from_secs(2), None)
    }

    fn take_exit_events(&self) -> Result<mpsc::UnboundedReceiver<WorkerExit>, String> {
        self.exit_rx
            .lock()
            .expect("exit receiver poisoned")
            .take()
            .ok_or_else(|| "worker exit events already taken".into())
    }
}

impl Drop for AgentWorkerTerminals {
    fn drop(&mut self) {
        let mut workers = self.workers.lock().expect("workers poisoned");
        workers.stopped = true;
        for id in &workers.ids {
            if let Ok(worker) = self.sessions.worker(id) {
                if self.receipt_dir.is_some() {
                    worker.interrupt_guard();
                } else {
                    worker.stop_now();
                }
            }
        }
    }
}

/// Keep the session manager's portable-pty allocation, IO and attach bridge.
/// Its CommandBuilder always injects SHELL, even after env_clear(), so only
/// worker child launch uses std::process::Command to preserve the exact env.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn spawn_worker_child(
    master: &dyn portable_pty::MasterPty,
    argv: &[String],
    env: &[(String, String)],
    cwd: &std::path::Path,
    launch: &WorkerLaunch,
) -> Result<std::process::Child, String> {
    use std::{
        ffi::CStr,
        os::unix::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawFd, process::CommandExt},
    };
    let fd = master
        .as_raw_fd()
        .ok_or("worker PTY has no master descriptor")?;
    let mut path: [libc::c_char; 1024] = [0; 1024];
    #[cfg(target_os = "macos")]
    // TIOCPTYGNAME writes a 128-byte NUL-terminated slave name.
    let result = unsafe { libc::ioctl(fd, libc::TIOCPTYGNAME as _, path.as_mut_ptr()) };
    #[cfg(target_os = "linux")]
    let result = unsafe { libc::ptsname_r(fd, path.as_mut_ptr(), path.len()) };
    if result != 0 {
        #[cfg(target_os = "macos")]
        let error = std::io::Error::last_os_error();
        #[cfg(target_os = "linux")]
        let error = std::io::Error::from_raw_os_error(result);
        return Err(format!("resolve worker PTY slave: {error}"));
    }
    // SAFETY: the zero-filled buffer contains the OS-provided slave name.
    let path = unsafe { CStr::from_ptr(path.as_ptr()) };
    let slave = std::fs::OpenOptions::new()
        .custom_flags(libc::O_NOCTTY)
        .read(true)
        .write(true)
        .open(std::ffi::OsStr::from_bytes(path.to_bytes()))
        .map_err(|error| format!("open worker PTY slave: {error}"))?;
    use std::process::{Command, Stdio};
    let guarded = launch.receipt_dir.is_some();
    let mut command = if let Some(receipts) = &launch.receipt_dir {
        let executable = std::env::current_exe()
            .map_err(|error| format!("locate agent worker guard: {error}"))?;
        let mut guard = Command::new(executable);
        guard
            .arg(super::worker_guard::ENTRY)
            .arg(std::process::id().to_string())
            .arg(receipts)
            .arg(&launch.session_id)
            .args(argv)
            .stdin(Stdio::piped());
        guard
    } else {
        let mut provider = Command::new(&argv[0]);
        provider.args(&argv[1..]).stdin(
            slave
                .try_clone()
                .map_err(|error| format!("clone worker stdin: {error}"))?,
        );
        provider
    };
    command
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().cloned())
        .stdout(
            slave
                .try_clone()
                .map_err(|error| format!("clone worker stdout: {error}"))?,
        )
        .stderr(slave);
    // Match portable-pty's launch provenance. All descriptors are CLOEXEC;
    // only async-signal-safe operations run between fork and exec.
    unsafe {
        command.pre_exec(move || {
            for signal in [
                libc::SIGCHLD,
                libc::SIGHUP,
                libc::SIGINT,
                libc::SIGQUIT,
                libc::SIGTERM,
                libc::SIGALRM,
            ] {
                libc::signal(signal, libc::SIG_DFL);
            }
            let terminal = if guarded {
                libc::STDOUT_FILENO
            } else {
                libc::STDIN_FILENO
            };
            if libc::setsid() == -1 || libc::ioctl(terminal, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    launch.check_checkout(cwd)?;
    let mut child = command
        .spawn()
        .map_err(|error| format!("spawn worker {}: {error}", argv[0]))?;
    if let Some(input) = &child.stdin {
        let fd = input.as_raw_fd();
        // libstd prepares the pipe before exec. Keep this invariant explicit
        // for the serving process's writer as well.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            let error = std::io::Error::last_os_error();
            drop(child.stdin.take());
            // This is before admission, so the guard cannot have started a provider.
            let _ = child.wait();
            return Err(format!("make worker guard pipe close-on-exec: {error}"));
        }
    }
    Ok(child)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn spawn_worker_child(
    _master: &dyn portable_pty::MasterPty,
    _argv: &[String],
    _env: &[(String, String)],
    _cwd: &std::path::Path,
    _launch: &WorkerLaunch,
) -> Result<std::process::Child, String> {
    Err("worker PTY launch is supported on macOS and Linux".into())
}

pub(crate) struct WorkerLaunch {
    pub expected_checkout: PathBuf,
    pub session_id: String,
    pub exit_tx: mpsc::UnboundedSender<WorkerExit>,
    pub receipt_dir: Option<PathBuf>,
    pub(super) progress: Option<Arc<super::task_host::progress::Inbox>>,
}

impl WorkerLaunch {
    pub(crate) fn check_checkout(&self, cwd: &std::path::Path) -> Result<(), String> {
        let actual = cwd.canonicalize().map_err(|error| {
            format!(
                "Could not resolve worker checkout {}: {error}",
                cwd.display()
            )
        })?;
        if actual != self.expected_checkout {
            return Err(format!(
                "Worker checkout {} changed to {}",
                self.expected_checkout.display(),
                actual.display(),
            ));
        }
        Ok(())
    }
}

pub(crate) struct WorkerSession {
    pub screen: Arc<Mutex<Term<TerminalTitleListener>>>,
    child: Mutex<ChildState>,
}

struct ChildState {
    child: Option<std::process::Child>,
    code: Option<i32>,
    pid: u32,
    identity: Option<LaunchIdentity>,
    terminating_until: Option<Instant>,
    guard: Option<GuardControl>,
}

struct GuardControl {
    pipe: Option<std::process::ChildStdin>,
    started: bool,
}

impl WorkerSession {
    pub(crate) fn reaped(&self) -> bool {
        self.child
            .lock()
            .expect("worker child poisoned")
            .child
            .is_none()
    }

    pub fn new(
        mut child: std::process::Child,
        cols: u16,
        rows: u16,
        titles: TerminalTitleListener,
    ) -> Self {
        let pid = child.id();
        let guard = child.stdin.take().map(|pipe| GuardControl {
            pipe: Some(pipe),
            started: false,
        });
        let state = ChildState {
            child: Some(child),
            code: None,
            pid,
            identity: None,
            terminating_until: None,
            guard,
        };
        Self {
            screen: Arc::new(Mutex::new(Term::new(
                Default::default(),
                &TermSize::new(cols as usize, rows as usize),
                titles,
            ))),
            child: Mutex::new(state),
        }
    }

    pub(crate) fn initialize_identity(&self) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let error = {
                let mut state = self.child.lock().expect("worker child poisoned");
                match capture_identity(state.pid) {
                    Ok(identity) => {
                        state.identity = Some(identity);
                        return Ok(());
                    }
                    // A child in kernel exit may have no BSD info yet still
                    // wait for PTY drainage. The reader is already running;
                    // keep the unreaped child private until birth or exit is known.
                    Err(_) if child_exited(state.pid)? => return Ok(()),
                    Err(error) => error,
                }
            };
            if Instant::now() >= deadline {
                return Err(error);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub(crate) fn discard_unpublished(&self) {
        #[cfg(unix)]
        {
            let mut state = self.child.lock().expect("worker child poisoned");
            // Only startup uses this, before an id escapes. Our fresh unreaped
            // child and setsid provenance reserve this group even if birth
            // capture failed. Published termination still requires its birth.
            if !state.request_guard_stop()
                && state.child.is_some()
                && unsafe { libc::killpg(state.pid as i32, libc::SIGKILL) } != 0
            {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    eprintln!("[worker] stop unpublished group {}: {error}", state.pid);
                }
            }
        }
        self.wait_reap();
    }

    fn terminate(
        &self,
        expected: &LaunchIdentity,
        grace: Duration,
        deadline: Instant,
    ) -> Result<(), String> {
        {
            let mut state = self.child.lock().expect("worker child poisoned");
            if state.child.is_none() {
                return Ok(());
            }
            if state.identity.as_ref() != Some(expected) {
                return Err("refuse worker termination: launch identity mismatch".into());
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "worker PID {} stop expired before dispatch",
                    expected.pid
                ));
            }
            if !state.request_guard_stop() {
                state
                    .signal(libc_signal_term())
                    .map_err(|e| format!("send worker TERM: {e}"))?;
                state.terminating_until = Some(Instant::now() + grace);
            }
        }
        loop {
            {
                let mut state = self.child.lock().expect("worker child poisoned");
                if state.child.is_none() {
                    return Ok(());
                }
                if state
                    .terminating_until
                    .is_some_and(|deadline| Instant::now() >= deadline)
                {
                    state
                        .signal(libc_signal_kill())
                        .map_err(|e| format!("escalate worker KILL: {e}"))?;
                    state.terminating_until = None;
                }
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "worker PID {} did not shut down before its deadline",
                    expected.pid
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn signal_kill(&self) -> Result<(), String> {
        let mut state = self.child.lock().expect("worker child poisoned");
        if state.child.is_none() {
            return Ok(());
        }
        if !state.request_guard_stop() {
            state.signal(libc_signal_kill())?;
        }
        state.terminating_until = None;
        Ok(())
    }

    pub fn stop_now(&self) {
        if let Err(error) = self.signal_kill() {
            eprintln!("[worker] shutdown: {error}");
        }
    }

    fn interrupt_guard(&self) {
        let mut state = self.child.lock().expect("worker child poisoned");
        if let Some(guard) = &mut state.guard {
            // EOF without an explicit stop byte means the owner is leaving.
            drop(guard.pipe.take());
        }
    }

    pub fn wait_reap(&self) -> Option<i32> {
        loop {
            {
                let mut state = self.child.lock().expect("worker child poisoned");
                match child_exited(state.pid) {
                    Ok(true)
                        if state
                            .terminating_until
                            .is_none_or(|deadline| Instant::now() >= deadline) =>
                    {
                        // End descendants before releasing the PGID reservation,
                        // even if they kept the PTY open after the leader exited.
                        if state.guard.is_none() {
                            if let Err(error) = state.signal(libc_signal_kill()) {
                                eprintln!("[worker] clean up group {}: {error}", state.pid);
                            }
                        }
                        let code = state
                            .child
                            .as_mut()
                            .expect("unreaped child")
                            .wait()
                            .map(|status| status.code())
                            .unwrap_or_else(|error| {
                                eprintln!("[worker] reap {}: {error}", state.pid);
                                None
                            });
                        state.code = code;
                        state.child = None;
                        return code;
                    }
                    Err(error) => {
                        eprintln!("[worker] observe {}: {error}", state.pid);
                        // Do not publish a fabricated exit while a child lives.
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl ChildState {
    fn request_guard_stop(&mut self) -> bool {
        let Some(guard) = &mut self.guard else {
            return false;
        };
        if let Some(mut pipe) = guard.pipe.take() {
            // Close the writer even when the guard already exited.
            let _ = pipe.write_all(b"s");
        }
        true
    }

    #[cfg(unix)]
    fn signal(&self, signal: i32) -> Result<(), String> {
        if self.child.is_none() {
            return Ok(());
        }
        // waitid(WNOWAIT) and signals are serialized with wait() by this mutex.
        // An exited, unreaped leader pins its PID/PGID even when the OS cannot
        // read its birth; no PID-only authority is ever accepted from callers.
        if !child_exited(self.pid)? {
            let identity = self
                .identity
                .as_ref()
                .ok_or("missing live worker identity")?;
            self.verify_live_or_exited(identity)?;
            if unsafe { libc::getpgid(self.pid as i32) } != self.pid as i32
                && !child_exited(self.pid)?
            {
                return Err("refuse worker signal: child no longer leads its process group".into());
            }
            self.verify_live_or_exited(identity)?;
        }
        // Our worker launcher calls setsid(), making this child the new group
        // leader. The owned unreaped child prevents group ID reuse.
        if unsafe { libc::killpg(self.pid as i32, signal) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        #[cfg(target_os = "macos")]
        if error.raw_os_error() == Some(libc::EPERM)
            && child_exited(self.pid)?
            && !gitterm_core::worker_process::macos::group_has_live_members(self.pid, None)
                .map_err(|error| format!("inspect worker group {}: {error}", self.pid))?
        {
            // Darwin can report EPERM for an unreaped, zombie-only group.
            // The child still reserves its PGID. Prove no live member remains;
            // a permission/inspection error on any other member still fails.
            return Ok(());
        }
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(format!("signal worker group {}: {error}", self.pid))
        }
    }

    #[cfg(unix)]
    fn verify_live_or_exited(&self, identity: &LaunchIdentity) -> Result<(), String> {
        match verify_identity(identity) {
            Ok(()) => Ok(()),
            // The leader may exit between waitid and the birth lookup. Keep
            // using its unreaped reservation rather than misreporting reuse.
            Err(_) if child_exited(self.pid)? => Ok(()),
            Err(error) => Err(error),
        }
    }

    #[cfg(not(unix))]
    fn signal(&self, _signal: i32) -> Result<(), String> {
        Err("worker group signalling is unsupported on this platform".into())
    }
}

impl Drop for ChildState {
    fn drop(&mut self) {
        if self.child.is_some() {
            if !self.request_guard_stop() {
                if let Err(error) = self.signal(libc_signal_kill()) {
                    eprintln!("[worker] clean up partial launch {}: {error}", self.pid);
                    // Spawn provenance and this unreaped child reserve the group
                    // even when identity capture itself failed during setup.
                    #[cfg(unix)]
                    unsafe {
                        libc::killpg(self.pid as i32, libc::SIGKILL);
                    }
                }
            }
            if let Some(child) = &mut self.child {
                if let Err(error) = child.wait() {
                    eprintln!("[worker] reap partial launch {}: {error}", self.pid);
                }
            }
        }
    }
}

#[cfg(unix)]
pub(super) fn child_exited(pid: u32) -> Result<bool, String> {
    let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
    loop {
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result == 0 {
            return Ok(unsafe { info.si_pid() } != 0);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(format!("inspect worker {pid} without reaping: {error}"));
        }
    }
}
#[cfg(not(unix))]
fn child_exited(_pid: u32) -> Result<bool, String> {
    Err("worker groups require Unix".into())
}
#[cfg(unix)]
fn libc_signal_term() -> i32 {
    libc::SIGTERM
}
#[cfg(not(unix))]
fn libc_signal_term() -> i32 {
    0
}
#[cfg(unix)]
fn libc_signal_kill() -> i32 {
    libc::SIGKILL
}
#[cfg(not(unix))]
fn libc_signal_kill() -> i32 {
    0
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::sessions::SessionOutput;
    use super::*;

    fn command(script: &str) -> TerminalCommand {
        TerminalCommand {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            env: [
                ("TERM".into(), "xterm-256color".into()),
                ("PATH".into(), "/usr/bin:/bin".into()),
            ]
            .into(),
            cwd: std::env::temp_dir().canonicalize().unwrap(),
        }
    }

    #[test]
    fn worker_child_refuses_a_redirect_after_terminal_preparation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let checkout = root.join("checkout");
        let sibling = root.join("sibling");
        std::fs::create_dir(&checkout).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        let pty = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let (exit_tx, _) = mpsc::unbounded_channel();
        let launch = WorkerLaunch {
            expected_checkout: checkout.clone(),
            session_id: "fixture-worker".into(),
            exit_tx,
            receipt_dir: None,
            progress: None,
        };
        std::fs::rename(&checkout, root.join("displaced")).unwrap();
        std::os::unix::fs::symlink(&sibling, &checkout).unwrap();
        let error = spawn_worker_child(
            &*pty.master,
            &[
                "/bin/sh".into(),
                "-c".into(),
                "echo spawned > child-marker".into(),
            ],
            &[],
            &checkout,
            &launch,
        )
        .unwrap_err();
        assert!(error.contains("Worker checkout") && error.contains("changed"));
        assert!(!sibling.join("child-marker").exists());
    }

    async fn screen_contains(workers: &AgentWorkerTerminals, id: &str, needle: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let text = workers.screen_text(id).unwrap();
            if text.contains(needle) {
                return text;
            }
            assert!(Instant::now() < deadline, "missing {needle:?} in {text:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn exit(rx: &mut mpsc::UnboundedReceiver<WorkerExit>) -> WorkerExit {
        tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn rendered_history_raw_paste_and_attach_share_a_real_pty() {
        let sessions = Arc::new(SessionManager::default());
        let workers = AgentWorkerTerminals::new(sessions.clone());
        let mut exits = workers.take_exit_events().unwrap();
        assert!(workers.take_exit_events().is_err());
        let temp = tempfile::tempdir().unwrap();
        let mut cmd = command(
            r#"
            stty size
            printf '%s\n' "$WORKER_MARKER"
            test -f cwd-marker || exit 91
            i=0; while [ "$i" -lt 120 ]; do printf 'line-%s\n' "$i"; i=$((i + 1)); done
            printf '\033[31mold\r\033[2Krendered-ready\033[0m\n'
            IFS= read -r line
            printf 'received:<%s>\n' "$line"
            exit 7
        "#,
        );
        std::fs::write(temp.path().join("cwd-marker"), "fixture").unwrap();
        cmd.cwd = temp.path().canonicalize().unwrap();
        cmd.env.insert(
            "WORKER_MARKER".into(),
            "literal $value; no expansion".into(),
        );
        let id = workers.spawn(cmd, "task-session".into()).await.unwrap();
        let text = screen_contains(&workers, &id, "rendered-ready").await;
        assert!(text.contains("50 200"), "{text:?}");
        assert!(text.contains("literal $value; no expansion"));
        assert!(text.contains("line-0\n") && text.contains("line-119\n"));
        assert!(!text.contains('\x1b') && !text.contains("old"));
        assert_eq!(workers.state(&id).unwrap(), WorkerState::Running);
        let identity = workers.child_identity(&id).unwrap().unwrap();
        assert!(identity.pid > 1 && !identity.birth.is_empty());
        let mut attach = sessions.attach(&id, 81, 25).unwrap();
        assert!(String::from_utf8_lossy(&attach.replay).contains("line-0"));
        assert_eq!(
            workers
                .worker(&id)
                .unwrap()
                .screen
                .lock()
                .unwrap()
                .columns(),
            81
        );
        sessions.resize(&id, 100, 30).unwrap();
        assert_eq!(
            workers
                .worker(&id)
                .unwrap()
                .screen
                .lock()
                .unwrap()
                .screen_lines(),
            30
        );
        // No newline is supplied until the second write: no implicit Enter.
        workers.paste(&id, "literal $value; ").await.unwrap();
        screen_contains(&workers, &id, "literal $value; ").await;
        assert_eq!(workers.state(&id).unwrap(), WorkerState::Running);
        workers.paste(&id, "tail\r").await.unwrap();
        let event = exit(&mut exits).await;
        assert_eq!(
            event,
            WorkerExit {
                id: id.clone(),
                session_id: "task-session".into(),
                code: Some(7)
            }
        );
        assert_eq!(
            workers.state(&id).unwrap(),
            WorkerState::Exited { code: Some(7) }
        );
        assert!(workers.child_identity(&id).unwrap().is_none());
        assert!(workers
            .screen_text(&id)
            .unwrap()
            .contains("received:<literal $value; tail>"));
        assert!(workers.paste(&id, "late").await.is_err());
        let mut live = Vec::new();
        while let Ok(Some(output)) = attach.output_rx.try_recv() {
            if let SessionOutput::Data(data) = output {
                live.extend(data);
            }
        }
        assert!(String::from_utf8_lossy(&live).contains("received:<literal $value; tail>"));
        assert_eq!(sessions.attach(&id, 0, 0).unwrap().already_exited, Some(7));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), exits.recv())
                .await
                .is_err()
        );
        // Already reaped is success and never sends another signal/event.
        workers
            .terminate(&id, &identity, Duration::ZERO)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn termination_checks_identity_and_kills_grandchildren_after_grace() {
        let sessions = Arc::new(SessionManager::default());
        let workers = AgentWorkerTerminals::new(sessions);
        let mut exits = workers.take_exit_events().unwrap();
        let id = workers
            .spawn(
                command(
                    r#"
            trap '' TERM
            /bin/sh -c 'trap "" TERM; sleep 60 & printf "grandchild:%s\n" "$!"; wait' &
            printf 'child:%s\n' "$!"
            wait
        "#,
                ),
                "group-session".into(),
            )
            .await
            .unwrap();
        let text = screen_contains(&workers, &id, "grandchild:").await;
        let pids: Vec<u32> = text
            .lines()
            .filter_map(|line| {
                line.strip_prefix("grandchild:")
                    .or_else(|| line.strip_prefix("child:"))?
                    .trim()
                    .parse()
                    .ok()
            })
            .collect();
        assert_eq!(pids.len(), 2, "{text:?}");
        let identity = workers.child_identity(&id).unwrap().unwrap();
        #[cfg(target_os = "macos")]
        assert!(
            gitterm_core::worker_process::macos::group_has_live_members(identity.pid, None)
                .unwrap()
        );
        for pid in &pids {
            assert_eq!(unsafe { libc::getpgid(*pid as i32) }, identity.pid as i32);
        }
        let mut wrong = identity.clone();
        wrong.birth.push_str("-wrong");
        assert!(workers
            .terminate(&id, &wrong, Duration::ZERO)
            .await
            .unwrap_err()
            .contains("mismatch"));
        wrong = identity.clone();
        wrong.pid += 1;
        assert!(workers
            .terminate(&id, &wrong, Duration::ZERO)
            .await
            .is_err());
        assert_eq!(workers.state(&id).unwrap(), WorkerState::Running);
        let start = Instant::now();
        workers
            .terminate(&id, &identity, Duration::from_millis(100))
            .await
            .unwrap();
        assert!(start.elapsed() >= Duration::from_millis(100));
        assert_eq!(exit(&mut exits).await.code, None);
        for pid in pids {
            assert_process_stopped(pid).await;
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(50), exits.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn escalation_keeps_exited_leaders_group_reserved() {
        let workers = AgentWorkerTerminals::new(Arc::new(SessionManager::default()));
        let mut exits = workers.take_exit_events().unwrap();
        let id = workers
            .spawn(
                command(
                    r#"
            trap 'exit 0' TERM
            /bin/sh -c 'trap "" TERM HUP; sleep 60 & printf "grandchild:%s\n" "$!"; wait' &
            wait
        "#,
                ),
                "term-leader".into(),
            )
            .await
            .unwrap();
        let text = screen_contains(&workers, &id, "grandchild:").await;
        let pid = text
            .lines()
            .find_map(|line| line.strip_prefix("grandchild:")?.trim().parse().ok())
            .unwrap();
        let identity = workers.child_identity(&id).unwrap().unwrap();
        workers
            .terminate(&id, &identity, Duration::from_millis(100))
            .await
            .unwrap();
        assert_eq!(exit(&mut exits).await.code, Some(0));
        assert_process_stopped(pid).await;
    }

    async fn assert_process_stopped(pid: u32) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            // Orphaned zombies are already dead, awaiting the system reaper.
            let output = std::process::Command::new("/bin/ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            let state = String::from_utf8_lossy(&output.stdout);
            if state.trim().is_empty() || state.trim().starts_with('Z') {
                return;
            }
            assert!(Instant::now() < deadline, "process {pid} remains {state}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn exited_leader_does_not_leave_a_pty_holding_descendant() {
        let workers = AgentWorkerTerminals::new(Arc::new(SessionManager::default()));
        let mut exits = workers.take_exit_events().unwrap();
        let id = workers
            .spawn(
                command("trap '' HUP; sleep 60 & printf 'descendant:%s\\n' \"$!\"; exit 3"),
                "short-leader".into(),
            )
            .await
            .unwrap();
        assert_eq!(exit(&mut exits).await.code, Some(3));
        let text = workers.screen_text(&id).unwrap();
        let pid = text
            .lines()
            .find_map(|line| line.strip_prefix("descendant:")?.trim().parse().ok())
            .unwrap();
        assert_process_stopped(pid).await;
    }

    #[tokio::test]
    async fn command_environment_is_exact_and_argv_is_not_interpolated() {
        for _ in 0..32 {
            let workers = AgentWorkerTerminals::new(Arc::new(SessionManager::default()));
            let mut exits = workers.take_exit_events().unwrap();
            let mut cmd = command("");
            cmd.program = "/usr/bin/env".into();
            cmd.args.clear();
            cmd.env = [("ONLY_VARIABLE".into(), "literal $value; untouched".into())].into();
            let id = workers.spawn(cmd, "env".into()).await.unwrap();
            assert_eq!(exit(&mut exits).await.code, Some(0));
            assert_eq!(
                workers.screen_text(&id).unwrap().trim(),
                "ONLY_VARIABLE=literal $value; untouched"
            );
            let mut cmd = command("");
            cmd.program = "/usr/bin/printf".into();
            cmd.args = vec!["%s".into(), "$(exit 99); $SHELL".into()];
            let id = workers.spawn(cmd, "argv".into()).await.unwrap();
            assert_eq!(exit(&mut exits).await.code, Some(0));
            assert_eq!(
                workers.screen_text(&id).unwrap().trim(),
                "$(exit 99); $SHELL"
            );
        }
    }

    #[tokio::test]
    async fn child_exit_before_reader_start_retains_output() {
        let workers = AgentWorkerTerminals::new(Arc::new(SessionManager::with_worker_start_delay(
            Duration::from_millis(100),
        )));
        let mut exits = workers.take_exit_events().unwrap();
        let mut cmd = command("");
        cmd.program = "/usr/bin/printf".into();
        cmd.args = vec!["%s".into(), "before-reader-output".into()];
        let id = workers.spawn(cmd, "before-reader".into()).await.unwrap();
        assert_eq!(exit(&mut exits).await.code, Some(0));
        assert_eq!(
            workers.screen_text(&id).unwrap().trim(),
            "before-reader-output"
        );
    }

    #[tokio::test]
    async fn fast_exits_are_lossless_and_unknown_ids_are_errors() {
        let workers = AgentWorkerTerminals::new(Arc::new(SessionManager::default()));
        assert!(workers
            .spawn(command("exit 0"), "not-subscribed".into())
            .await
            .is_err());
        let mut exits = workers.take_exit_events().unwrap();
        let mut ids = HashSet::new();
        for index in 0..12 {
            ids.insert(
                workers
                    .spawn(
                        command("printf 'first-cell'; exit 0"),
                        format!("fast-{index}"),
                    )
                    .await
                    .unwrap(),
            );
        }
        for _ in 0..12 {
            let event = exit(&mut exits).await;
            assert!(ids.remove(&event.id), "duplicate exit {event:?}");
            assert_eq!(event.code, Some(0));
            assert!(workers
                .screen_text(&event.id)
                .unwrap()
                .starts_with("first-cell"));
        }
        assert!(ids.is_empty());
        assert!(workers.state("missing").is_err());
        assert!(workers.screen_text("missing").is_err());
        assert!(workers.child_identity("missing").is_err());
        assert!(workers.paste("missing", "text").await.is_err());
        let invalid = TerminalCommand {
            program: "/nonexistent-worker-program".into(),
            ..command("")
        };
        assert!(workers.spawn(invalid, "failed".into()).await.is_err());
        assert!(
            tokio::time::timeout(Duration::from_millis(50), exits.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    async fn stuck_guards_share_one_shutdown_deadline() {
        let mut workers = AgentWorkerTerminals::new(Arc::new(SessionManager::default()));
        let mut exits = workers.take_exit_events().unwrap();
        let mut ids = Vec::new();
        for session in ["stuck-one", "stuck-two"] {
            let id = workers
                .spawn(command("exec sleep 60"), session.into())
                .await
                .unwrap();
            let worker = workers.worker(&id).unwrap();
            worker.child.lock().unwrap().guard = Some(GuardControl {
                pipe: None,
                started: true,
            });
            ids.push(id);
        }
        let root = tempfile::tempdir().unwrap();
        workers.receipt_dir = Some(root.path().into());

        let result = tokio::time::timeout(
            super::super::worker_guard::STOP_DEADLINE + Duration::from_secs(4),
            async { (workers.shutdown().await, workers.shutdown().await) },
        )
        .await;

        for id in &ids {
            let worker = workers.worker(id).unwrap();
            let mut state = worker.child.lock().unwrap();
            state.child.as_mut().unwrap().kill().unwrap();
        }
        exit(&mut exits).await;
        exit(&mut exits).await;
        let (driver, host) = result.expect("shutdown must finish within one budget");
        for errors in [driver.unwrap_err(), host.unwrap_err()] {
            for id in &ids {
                assert!(errors.contains(&format!("stop worker {id}:")), "{errors}");
            }
        }
    }

    #[tokio::test]
    async fn dropping_owner_stops_workers_and_closes_exit_channel() {
        let workers = AgentWorkerTerminals::new(Arc::new(SessionManager::default()));
        let mut exits = workers.take_exit_events().unwrap();
        let id = workers
            .spawn(
                command("printf 'ready\\n'; exec sleep 60"),
                "owner-drop".into(),
            )
            .await
            .unwrap();
        screen_contains(&workers, &id, "ready").await;
        let pid = workers.child_identity(&id).unwrap().unwrap().pid;
        drop(workers);
        assert_eq!(exit(&mut exits).await.id, id);
        assert!(tokio::time::timeout(Duration::from_secs(5), exits.recv())
            .await
            .unwrap()
            .is_none());
        assert_process_stopped(pid).await;
    }
}
