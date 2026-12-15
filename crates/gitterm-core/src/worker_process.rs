//! Per-launch ownership of a task terminal's agent and its descendants.
//! The terminal crate exposes no child PID; the launch command runs the agent
//! in a forked subshell and records that subshell in a private directory. The
//! terminal's interactive shell is never recorded, so once the agent exits the
//! identity is gone and nothing the user runs next can match it. Shutdown
//! never selects processes by name.
use std::path::PathBuf;
use std::time::Duration;

pub const PID_FILE_ENV: &str = "GITTERM_V6_WORKER_PID_FILE";
pub const RECORD_LAUNCH_ARG: &str = "--record-worker-launch";

pub use crate::tasks::model::LaunchIdentity;

/// Capture immediately after spawning, before the child can be reaped.
pub fn capture_identity(pid: u32) -> Result<LaunchIdentity, String> {
    if pid <= 1 || pid > i32::MAX as u32 {
        return Err(format!("refuse invalid child PID {pid}"));
    }
    let process = SystemProcesses
        .current(pid)?
        .ok_or_else(|| format!("child process {pid} vanished before identity capture"))?;
    Ok(LaunchIdentity {
        pid,
        birth: process.birth,
    })
}

/// A missing leader can still have live processes in its group or session.
/// A birth mismatch proves the recorded leader's numeric ID was reused.
pub fn recorded_launch_matches(identity: &LaunchIdentity) -> Result<Option<bool>, String> {
    if identity.pid == 0
        || identity.pid > i32::MAX as u32
        || identity
            .birth
            .parse::<u64>()
            .map_or(true, |birth| birth == 0)
    {
        return Err(format!(
            "invalid recorded worker identity for PID {}",
            identity.pid
        ));
    }
    #[cfg(target_os = "macos")]
    {
        macos::recorded_launch_matches(identity.pid, &identity.birth)
    }
    #[cfg(target_os = "linux")]
    {
        Ok(
            linux_process_stat(identity.pid)?.and_then(|(process, zombie)| {
                let matches = process.birth == identity.birth;
                (!matches || !zombie).then_some(matches)
            }),
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Ok(SystemProcesses
            .current(identity.pid)?
            .map(|process| process.birth == identity.birth))
    }
}

/// Checks restart evidence without accepting an inspection error as an exit.
pub fn recorded_launch_is_live(identity: &LaunchIdentity) -> Result<bool, String> {
    if let Some(matches) = recorded_launch_matches(identity)? {
        return Ok(identity.pid > 1 && matches);
    }
    #[cfg(unix)]
    if identity.pid > 1 {
        // Agent worker children start a new process group. A surviving group
        // can keep working in the checkout after its original leader exits.
        return recorded_group_is_live(identity.pid);
    }
    Ok(false)
}

#[cfg(unix)]
pub fn recorded_group_is_live(pgid: u32) -> Result<bool, String> {
    if pgid <= 1 || pgid > i32::MAX as u32 {
        return Err(format!("invalid worker process group {pgid}"));
    }
    if unsafe { libc::killpg(pgid as i32, 0) } != 0 {
        return vanished_leader_group(pgid, std::io::Error::last_os_error());
    }
    // Linux also reports success for a group containing only zombies. macOS
    // reports EPERM for that case. Re-listing there would add a handoff race.
    #[cfg(target_os = "linux")]
    return recorded_group_has_live_members(pgid);
    #[cfg(not(target_os = "linux"))]
    Ok(true)
}

#[cfg(unix)]
fn vanished_leader_group(pid: u32, error: std::io::Error) -> Result<bool, String> {
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(false),
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Some(libc::EPERM) => recorded_group_has_live_members(pid),
        _ => Err(format!("inspect worker group {pid}: {error}")),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn recorded_group_has_live_members(pgid: u32) -> Result<bool, String> {
    let uid = unsafe { libc::geteuid() };
    #[cfg(target_os = "macos")]
    let result = macos::group_has_live_members(pgid, Some(uid));
    #[cfg(target_os = "linux")]
    let result = linux_group_has_live_members(pgid, uid);
    result.map_err(|error| format!("inspect worker group {pgid}: {error}"))
}

#[cfg(target_os = "linux")]
fn linux_group_has_live_members(pgid: u32, uid: libc::uid_t) -> std::io::Result<bool> {
    use std::io::{ErrorKind, Result};
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        if unsafe { libc::getpgid(pid) } != pgid as libc::pid_t {
            continue;
        }
        let status = match std::fs::read(entry.path().join("status")) {
            Ok(status) => status,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let status = String::from_utf8_lossy(&status);
        let field = |key| -> Result<_> {
            status
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .ok_or_else(|| std::io::Error::other(format!("missing {key} for PID {pid}")))
        };
        let state = field("State:")?.trim_start();
        let mut uids = field("Uid:")?
            .split_whitespace()
            .map(str::parse::<libc::uid_t>);
        let ids = (uids.next(), uids.next());
        let (Some(Ok(real)), Some(Ok(effective))) = ids else {
            return Err(std::io::Error::other(format!("invalid Uid for PID {pid}")));
        };
        if !state.starts_with(['Z', 'X'])
            && (real == uid || effective == uid)
            && unsafe { libc::getpgid(pid) } == pgid as libc::pid_t
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A process identity that can survive an agent crash and a machine reboot.
#[cfg(feature = "acp-host")]
pub fn capture_recoverable_child(pid: u32) -> Result<LaunchIdentity, String> {
    recoverable_child(pid)?
        .ok_or_else(|| format!("child process {pid} vanished before registration"))
}

#[cfg(feature = "acp-host")]
fn recoverable_child(pid: u32) -> Result<Option<LaunchIdentity>, String> {
    if pid <= 1 || pid > i32::MAX as u32 {
        return Err(format!("refuse invalid child PID {pid}"));
    }
    #[cfg(target_os = "macos")]
    let birth = macos::recorded_launch_info(pid)?.map(|process| process.start_us.to_string());
    #[cfg(target_os = "linux")]
    let birth = linux_process(pid)?
        .map(|process| {
            std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
                .map(|boot| format!("{}:{}", boot.trim(), process.birth))
                .map_err(|error| format!("read kernel boot identity: {error}"))
        })
        .transpose()?;
    #[cfg(windows)]
    let birth = windows_child::inspect(pid, None)?;
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    let birth = SystemProcesses.current(pid)?.map(|process| process.birth);
    Ok(birth.map(|birth| LaunchIdentity { pid, birth }))
}

/// Recover an ACP child after the host lost its own wait handle. A stale PID
/// never grants authority to signal an unrelated process.
#[cfg(feature = "acp-host")]
pub fn reap_recorded_child(child: &LaunchIdentity, grouped: bool) -> Result<(), String> {
    if recoverable_child(child.pid)?.as_ref() != Some(child) {
        return Ok(());
    }
    #[cfg(unix)]
    if grouped {
        let pid = child.pid as libc::pid_t;
        // SAFETY: this is the validated positive PID of the recorded leader.
        let pgid = unsafe { libc::getpgid(pid) };
        if recoverable_child(child.pid)?.as_ref() != Some(child) {
            return Ok(());
        }
        if pgid != pid {
            return Err(format!("ACP child {pid} no longer leads its process group"));
        }
        // SAFETY: the recorded child still leads the process group created at spawn.
        if unsafe { libc::killpg(pid, libc::SIGKILL) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(format!("kill ACP child group {pid}: {error}"));
            }
        }
    } else {
        signal_unix(child.pid, Signal::Kill)?;
    }
    #[cfg(not(unix))]
    let _ = grouped;
    #[cfg(windows)]
    windows_child::inspect(child.pid, Some(&child.birth))?;
    let until = std::time::Instant::now() + Duration::from_secs(2);
    while recoverable_child(child.pid)?.as_ref() == Some(child) {
        if std::time::Instant::now() >= until {
            return Err(format!("ACP child {} has not exited", child.pid));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

#[cfg(all(feature = "acp-host", windows))]
mod windows_child;
/// A missing or reused PID never grants signal authority.
pub fn verify_identity(identity: &LaunchIdentity) -> Result<(), String> {
    let current = capture_identity(identity.pid)?;
    if current != *identity {
        return Err(format!(
            "refuse signal: birth identity for PID {} no longer matches",
            identity.pid
        ));
    }
    Ok(())
}

#[cfg(unix)]
pub fn kill_owned_process(identity: &LaunchIdentity) -> Result<(), String> {
    verify_identity(identity)?;
    signal_unix(identity.pid, Signal::Kill)
}

/// Only the group led by this verified launch may be signalled.
#[cfg(unix)]
pub fn kill_owned_group(identity: &LaunchIdentity) -> Result<(), String> {
    verify_identity(identity)?;
    let pid = identity.pid as libc::pid_t;
    // SAFETY: getpgid inspects a validated positive PID.
    if unsafe { libc::getpgid(pid) } != pid {
        return Err(format!(
            "refuse signal: child {pid} no longer leads its process group"
        ));
    }
    // Recheck birth after inspecting group leadership, immediately before signalling.
    verify_identity(identity)?;
    // SAFETY: the captured child still leads this group.
    if unsafe { libc::killpg(pid, libc::SIGKILL) } == 0 {
        Ok(())
    } else {
        Err(format!(
            "kill child group {pid}: {}",
            std::io::Error::last_os_error()
        ))
    }
}

/// An owned, unreaped child pins its PID, and thus its process-group ID.
/// All waits and signals share this lock; after reaping, even a retained
/// handle has no signal authority. Unlike a birth lookup this works for
/// zombie leaders on macOS. Never expose the child for outside reaping.
#[cfg(unix)]
#[derive(Debug)]
pub struct OwnedProcessGroup<C> {
    state: std::sync::Mutex<GroupState<C>>,
    pid: u32,
}

#[cfg(unix)]
#[derive(Debug)]
struct GroupState<C> {
    child: C,
    grouped: bool,
    status: Option<std::process::ExitStatus>,
}

#[cfg(unix)]
mod child_handle {
    pub trait Sealed {}
    impl Sealed for std::process::Child {}
    impl Sealed for tokio::process::Child {}
}

#[cfg(unix)]
pub trait GroupChild: child_handle::Sealed {
    fn pid(&self) -> u32;
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>>;
}

#[cfg(unix)]
impl GroupChild for std::process::Child {
    fn pid(&self) -> u32 {
        self.id()
    }
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.try_wait()
    }
}

#[cfg(unix)]
impl GroupChild for tokio::process::Child {
    fn pid(&self) -> u32 {
        self.id().expect("new child has not been reaped")
    }
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.try_wait()
    }
}

#[cfg(unix)]
impl<C: GroupChild> OwnedProcessGroup<C> {
    /// `grouped` records spawn provenance: true only when the successful
    /// spawn requested a new group (`process_group(0)`, `setpgid(0, 0)`, or
    /// `setsid`). Never infer it from a leader that may already have exited:
    /// macOS cannot look up a zombie's group, but its PID is still reserved.
    /// Children spawned into an inherited group must pass false.
    pub fn new(child: C, grouped: bool) -> Self {
        let pid = child.pid();
        Self {
            state: std::sync::Mutex::new(GroupState {
                child,
                grouped,
                status: None,
            }),
            pid,
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, GroupState<C>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn kill(&self) -> std::io::Result<()> {
        let state = self.lock();
        self.kill_locked(&state)
    }

    /// Keep the PID reserved through the birth check and single-child signal.
    pub fn kill_child(&self, identity: &LaunchIdentity) -> Result<(), String> {
        let state = self.lock();
        if state.status.is_some() || identity.pid != self.pid {
            return Err("refuse signal: child already reaped or identity PID differs".into());
        }
        verify_identity(identity)?;
        signal_unix(self.pid, Signal::Kill)
    }

    fn kill_locked(&self, state: &GroupState<C>) -> std::io::Result<()> {
        if !state.grouped || state.status.is_some() {
            return Err(std::io::Error::other(
                "refuse signal: no owned unreaped group leader",
            ));
        }
        child_exit_status(self.pid)?;
        // No wait can run under this lock. The unreaped child prevents PID
        // and PGID reuse even when its birth identity is no longer readable.
        if unsafe { libc::killpg(self.pid as i32, libc::SIGKILL) } == 0 {
            Ok(())
        } else {
            let error = std::io::Error::last_os_error();
            #[cfg(target_os = "macos")]
            if error.raw_os_error() == Some(libc::EPERM)
                && child_exit_status(self.pid)?.is_some()
                && matches!(macos::group_has_live_members(self.pid, None), Ok(false))
            {
                // Darwin can refuse a kill for a zombie-only group.
                return Ok(());
            }
            if error.raw_os_error() == Some(libc::ESRCH) {
                Ok(())
            } else {
                Err(error)
            }
        }
    }

    /// Observe an exit without freeing its PID. No SIGCHLD hook reaps here.
    pub fn exit_status(&self) -> std::io::Result<Option<std::process::ExitStatus>> {
        let state = self.lock();
        if let Some(status) = state.status {
            return Ok(Some(status));
        }
        child_exit_status(self.pid)
    }

    pub fn try_wait(&self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.reap(true)
    }

    fn reap(&self, stop_group: bool) -> std::io::Result<Option<std::process::ExitStatus>> {
        let mut state = self.lock();
        if let Some(status) = state.status {
            return Ok(Some(status));
        }
        if child_exit_status(self.pid)?.is_none() {
            return Ok(None);
        }
        // End surviving descendants before releasing our PGID reservation.
        if stop_group && state.grouped {
            if let Err(error) = self.kill_locked(&state) {
                // A signal failure must not leak a zombie. Reaping also
                // retires the handle, so no later stop can target a reused ID.
                eprintln!(
                    "[process-group] stop group {} before reap: {error}",
                    self.pid
                );
            }
        }
        let status = state.child.try_wait()?;
        state.status = status;
        Ok(status)
    }

    pub fn wait(&self) -> std::io::Result<std::process::ExitStatus> {
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(status);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The runner has finished reading all output, or already sent its stop.
    /// Preserve normal runner completion: reaping alone never kills a group.
    pub async fn wait_async(&self) -> std::io::Result<std::process::ExitStatus> {
        loop {
            if let Some(status) = self.reap(false)? {
                return Ok(status);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

#[cfg(unix)]
impl OwnedProcessGroup<tokio::process::Child> {
    pub fn take_stdin(&self) -> Option<tokio::process::ChildStdin> {
        self.lock().child.stdin.take()
    }
    pub fn take_stdout(&self) -> Option<tokio::process::ChildStdout> {
        self.lock().child.stdout.take()
    }
    pub fn take_stderr(&self) -> Option<tokio::process::ChildStderr> {
        self.lock().child.stderr.take()
    }
}

#[cfg(unix)]
fn child_exit_status(pid: u32) -> std::io::Result<Option<std::process::ExitStatus>> {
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
            break;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    if unsafe { info.si_pid() } == 0 {
        return Ok(None);
    }
    use std::os::unix::process::ExitStatusExt;
    let code = unsafe { info.si_status() };
    let raw = if info.si_code == libc::CLD_EXITED {
        code << 8
    } else if info.si_code == libc::CLD_DUMPED {
        code | 0x80
    } else {
        code
    };
    Ok(Some(std::process::ExitStatus::from_raw(raw)))
}

pub struct WorkerProcess {
    dir: PathBuf,
    pub persisted_identity: Option<LaunchIdentity>,
}

impl WorkerProcess {
    #[cfg(any(feature = "agent-host", test))]
    pub fn new() -> Result<Self, String> {
        let dir = std::env::temp_dir().join(format!("gitterm-v6-worker-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir)
            .map_err(|e| format!("create worker process directory {}: {e}", dir.display()))?;
        Ok(Self {
            dir,
            persisted_identity: None,
        })
    }

    pub fn pid_file(&self) -> PathBuf {
        self.dir.join("launch.json")
    }

    pub fn launch_identity(&self) -> Result<Option<LaunchIdentity>, String> {
        let path = self.pid_file();
        let contents = match std::fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(format!(
                    "read worker launch identity {}: {e}",
                    path.display()
                ))
            }
        };
        serde_json::from_str(&contents)
            .map(Some)
            .map_err(|e| format!("decode worker launch identity {}: {e}", path.display()))
    }

    /// Revoke an unpublished launch before its terminal is dropped. Moving
    /// the recorder directory closes the startup race: a late recorder cannot
    /// rename its record, so record_shell's `&&` never starts the harness.
    /// Capture descendants while ancestry is intact; shutdown then uses the
    /// same birth-checked TERM/grace/KILL path as a published worker.
    pub fn discard_unpublished(
        mut self,
    ) -> Result<Option<std::thread::JoinHandle<Result<(), String>>>, String> {
        let revoked = self.dir.with_extension("revoked");
        std::fs::rename(&self.dir, &revoked)
            .map_err(|e| format!("revoke worker recorder {}: {e}", self.dir.display()))?;
        self.dir = revoked;
        let Some(identity) = self.launch_identity()? else {
            eprintln!("DIAG no launch identity");
            return Ok(None);
        };
        let tree = owned_tree(&SystemProcesses, Some(&identity))?;
        eprintln!(
            "DIAG {:?} identity {:?} tree {:?}",
            std::time::SystemTime::now(),
            identity,
            tree
        );
        let stop = std::thread::Builder::new()
            .name("unpublished-worker-stop".into())
            .spawn(move || {
                let _record = self;
                stop_captured_tree(&SystemProcesses, &tree)
            })
            .map_err(|e| format!("start unpublished worker shutdown: {e}"))?;
        Ok(Some(stop))
    }

    pub fn stop(self) -> Result<(), String> {
        stop_on_platform(
            &SystemProcesses,
            self.persisted_identity.as_ref(),
            cfg!(windows),
        )
    }
}

/// Runs before app initialization, from inside the subshell that will run
/// the harness. Records that subshell (the recorder's parent), never the
/// terminal's interactive shell: a parent equal to `terminal_shell` means no
/// subshell was forked, and the launch is refused before the agent starts.
pub fn record_launch(path: &std::path::Path, terminal_shell: u32) -> Result<(), String> {
    let launch = SystemProcesses
        .current(std::process::id())?
        .ok_or("worker launch recorder process is missing")?
        .parent;
    if launch == terminal_shell {
        return Err(format!(
            "refuse worker launch: the agent would run in the terminal shell {terminal_shell}, not a subshell of its own"
        ));
    }
    record_process(path, launch)
}

/// Persists `pid`'s native birth identity; the agent waits for this record.
pub fn record_process(path: &std::path::Path, pid: u32) -> Result<(), String> {
    let control = SystemProcesses;
    let process = control
        .current(pid)?
        .ok_or_else(|| format!("worker launch process {pid} is missing"))?;
    let identity = LaunchIdentity {
        pid,
        birth: process.birth,
    };
    let bytes =
        serde_json::to_vec(&identity).map_err(|e| format!("encode worker launch identity: {e}"))?;
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, bytes)
        .and_then(|()| std::fs::rename(&temporary, path))
        .map_err(|e| format!("persist worker launch identity {}: {e}", path.display()))
}

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.dir) {
            eprintln!(
                "[tasks] remove worker process directory {}: {e}",
                self.dir.display()
            );
        }
    }
}

/// Called after provider-specific MCP configuration, so the wrapper never
/// changes harness detection or the persisted resume command.
pub fn record_shell(command: &str, path: &str) -> Result<String, String> {
    // shortcut: Windows records nothing and its finished workers are never
    // stopped automatically (see `stop_on_platform`); revisit with job objects.
    if cfg!(windows) {
        return Ok(command.to_string());
    }
    let executable =
        std::env::current_exe().map_err(|e| format!("locate worker launch recorder: {e}"))?;
    Ok(record_shell_with_executable(
        command,
        path,
        &executable.to_string_lossy(),
    ))
}

/// zsh and bash (the only shells that run a startup command) fork `( ... )`,
/// so the recorder's parent is the subshell that runs the agent and exits
/// with it. `$$` stays the interactive shell's PID inside the subshell.
fn record_shell_with_executable(command: &str, path: &str, executable: &str) -> String {
    let path = format!("'{}'", path.replace('\'', "'\\''"));
    let executable = format!("'{}'", executable.replace('\'', "'\\''"));
    format!("( {executable} {RECORD_LAUNCH_ARG} {path} \"$$\" && {{\n{command}\n}} )")
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Process {
    pid: u32,
    parent: u32,
    birth: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Signal {
    Terminate,
    Kill,
}

trait ProcessControl {
    fn snapshot(&self) -> Result<Vec<Process>, String>;
    fn current(&self, pid: u32) -> Result<Option<Process>, String>;
    fn signal(&self, pid: u32, signal: Signal) -> Result<(), String>;
    fn grace(&self) {
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Windows refuses before inspecting anything: `ParentProcessId` survives its
/// creator's exit, so a reused PID would adopt unrelated processes. The
/// caller keeps the tab open when this refuses.
fn stop_on_platform(
    control: &impl ProcessControl,
    identity: Option<&LaunchIdentity>,
    windows: bool,
) -> Result<(), String> {
    if windows {
        return Err(
            "refuse worker shutdown: automatic shutdown is not supported on Windows".into(),
        );
    }
    stop_tree(control, identity)
}

fn stop_tree(
    control: &impl ProcessControl,
    identity: Option<&LaunchIdentity>,
) -> Result<(), String> {
    let tree = owned_tree(control, identity)?;
    stop_captured_tree(control, &tree)
}

fn owned_tree(
    control: &impl ProcessControl,
    identity: Option<&LaunchIdentity>,
) -> Result<Vec<Process>, String> {
    let identity = identity.ok_or("refuse worker shutdown: missing persisted launch identity")?;
    let root = identity.pid;
    let snapshot = control.snapshot()?;
    if !snapshot
        .iter()
        .any(|p| p.pid == root && p.birth == identity.birth)
    {
        return Err(format!(
            "refuse worker shutdown: launch identity for PID {root} no longer matches"
        ));
    }
    // Check ancestry without granting authority to any sibling session.
    let mut owned = vec![std::process::id()];
    let mut tree = Vec::new();
    let mut seen = std::collections::HashSet::new();
    while let Some(parent) = owned.pop() {
        if !seen.insert(parent) {
            continue;
        }
        for child in snapshot.iter().filter(|p| p.parent == parent) {
            if child.pid == root || tree.iter().any(|p: &Process| p.pid == parent) {
                tree.push(child.clone());
            }
            owned.push(child.pid);
        }
    }
    if !tree.iter().any(|p| p.pid == root) {
        return Err(format!(
            "refuse worker shutdown: PID {root} is no longer owned by this GitTerm"
        ));
    }
    if control
        .current(root)?
        .is_none_or(|p| p.birth != identity.birth)
    {
        return Err(format!(
            "refuse worker shutdown: launch identity for PID {root} changed during inspection"
        ));
    }
    Ok(tree)
}

fn stop_captured_tree(control: &impl ProcessControl, tree: &[Process]) -> Result<(), String> {
    let mut errors = Vec::new();
    for signal in [Signal::Terminate, Signal::Kill] {
        for process in tree.iter().rev() {
            match control.current(process.pid) {
                Ok(Some(current)) if current.birth == process.birth => {
                    eprintln!(
                        "DIAG {:?} signal {:?} {}",
                        std::time::SystemTime::now(),
                        signal,
                        process.pid
                    );
                    if let Err(e) = control.signal(process.pid, signal) {
                        errors.push(e);
                    }
                }
                Ok(other) => eprintln!(
                    "DIAG skip {:?} {} {:?}",
                    signal,
                    process.pid,
                    other.map(|p| p.birth)
                ),
                Err(e) => errors.push(e),
            }
        }
        if signal == Signal::Terminate {
            control.grace();
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

struct SystemProcesses;

#[cfg(target_os = "macos")]
impl ProcessControl for SystemProcesses {
    fn snapshot(&self) -> Result<Vec<Process>, String> {
        macos::descendants(std::process::id()).map(|all| {
            all.into_iter()
                .map(|p| Process {
                    pid: p.pid,
                    parent: p.ppid,
                    birth: p.start_us.to_string(),
                })
                .collect()
        })
    }
    fn current(&self, pid: u32) -> Result<Option<Process>, String> {
        macos::info(pid).map(|p| {
            p.map(|p| Process {
                pid: p.pid,
                parent: p.ppid,
                birth: p.start_us.to_string(),
            })
        })
    }
    fn signal(&self, pid: u32, signal: Signal) -> Result<(), String> {
        signal_unix(pid, signal)
    }
}

#[cfg(unix)]
fn signal_unix(pid: u32, signal: Signal) -> Result<(), String> {
    if pid <= 1 || pid > i32::MAX as u32 {
        return Err(format!("refuse invalid worker PID {pid}"));
    }
    let number = match signal {
        Signal::Terminate => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
    };
    // SAFETY: positive, owned PID, checked against its captured birth identity.
    if unsafe { libc::kill(pid as libc::pid_t, number) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(format!("signal worker {pid} ({signal:?}): {error}"))
    }
}

#[cfg(not(target_os = "macos"))]
impl ProcessControl for SystemProcesses {
    fn snapshot(&self) -> Result<Vec<Process>, String> {
        #[cfg(target_os = "linux")]
        {
            let mut processes = Vec::new();
            for entry in std::fs::read_dir("/proc")
                .map_err(|e| format!("list worker processes in /proc: {e}"))?
            {
                let entry = entry.map_err(|e| format!("read worker process directory: {e}"))?;
                if let Some(pid) = entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.parse::<u32>().ok())
                {
                    if let Some(process) = linux_process(pid)? {
                        processes.push(process);
                    }
                }
            }
            Ok(processes)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err("worker process inspection is unsupported on this platform".into())
        }
    }
    fn current(&self, pid: u32) -> Result<Option<Process>, String> {
        #[cfg(target_os = "linux")]
        {
            linux_process(pid)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(format!(
                "worker process inspection of PID {pid} is unsupported on this platform"
            ))
        }
    }
    fn signal(&self, pid: u32, signal: Signal) -> Result<(), String> {
        #[cfg(unix)]
        {
            signal_unix(pid, signal)
        }
        #[cfg(not(unix))]
        {
            Err(format!(
                "refuse to signal worker {pid} ({signal:?}): unsupported on this platform"
            ))
        }
    }
}

#[cfg(target_os = "linux")]
fn linux_process(pid: u32) -> Result<Option<Process>, String> {
    Ok(linux_process_stat(pid)?.map(|(process, _)| process))
}

#[cfg(target_os = "linux")]
fn linux_process_stat(pid: u32) -> Result<Option<(Process, bool)>, String> {
    let path = format!("/proc/{pid}/stat");
    match std::fs::read_to_string(&path) {
        Ok(stat) => parse_linux_process(pid, &stat).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("read worker identity {path}: {e}")),
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_process(pid: u32, stat: &str) -> Result<(Process, bool), String> {
    // proc_pid_stat(5): comm can contain spaces and parentheses; fields 4
    // and 22 are ppid and native start ticks, never the rounded ps time.
    let fields = stat
        .rsplit_once(") ")
        .ok_or_else(|| format!("invalid worker stat for PID {pid}"))?
        .1
        .split_whitespace()
        .collect::<Vec<_>>();
    let parent = fields
        .get(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("missing worker parent for PID {pid}"))?;
    let birth = fields
        .get(19)
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| format!("missing worker start ticks for PID {pid}"))?
        .to_string();
    let zombie = fields[0] == "Z";
    Ok((Process { pid, parent, birth }, zombie))
}

/// A process as discovery sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcInfo {
    pub pid: u32,
    pub ppid: u32,
    /// The kernel's short name (`p_comm`, 16 bytes).
    pub comm: String,
    pub start_us: i64,
}

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(test)]
#[path = "../../../src/worker_process/tests.rs"]
mod tests;

/// Persist only an identity captured by this launch's recorder.
pub fn persist_identity_record(
    store: &mut crate::tasks::TaskStore,
    task: &str,
    session: &str,
    identity: &LaunchIdentity,
) -> Result<(), String> {
    let mut record = store
        .get(task)
        .and_then(|task| task.sessions.iter().find(|s| s.task_session_id == session))
        .cloned()
        .ok_or_else(|| format!("worker session {session} is missing from task {task}"))?;
    record.launch_identity = Some(identity.clone());
    store
        .upsert_session(task, record, &chrono::Utc::now().to_rfc3339())
        .map_err(|error| error.to_string())
}

/// Early executable hook: the recorder must run before any app/state setup.
pub fn handle_recorder(args: &[std::ffi::OsString]) {
    if args.first().map(|arg| arg.as_os_str()) != Some(std::ffi::OsStr::new(RECORD_LAUNCH_ARG)) {
        return;
    }
    let result = (|| {
        let path = args.get(1).ok_or("missing worker launch record path")?;
        let terminal_shell = args
            .get(2)
            .ok_or("missing worker terminal shell PID")?
            .to_string_lossy()
            .parse::<u32>()
            .map_err(|error| format!("invalid worker terminal shell PID: {error}"))?;
        record_launch(std::path::Path::new(path), terminal_shell)
    })();
    if let Err(error) = result {
        eprintln!("[tasks] {error}");
        std::process::exit(1);
    }
    std::process::exit(0);
}
