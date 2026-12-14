//! The PTY session leader owns drain authority, including after serve dies.
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        fs::OpenOptionsExt,
        io::{AsRawFd, FromRawFd},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use gitterm_core::{
    tasks::{WorkerExitDisposition, WorkerExitReceipt},
    worker_process::capture_identity,
};

const GRACE: Duration = Duration::from_secs(2);
const DRAIN_DEADLINE: Duration = Duration::from_secs(5);
// Include both drain phases and allow for receipt publication and PTY EOF.
pub(super) const STOP_DEADLINE: Duration = Duration::from_secs(8);
const POLL: Duration = Duration::from_millis(25);
const STOP: u8 = b's';
const GO: u8 = b'g';
pub const ENTRY: &str = "--internal-worker-guard";

static SIGNAL_STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop(_signal: libc::c_int) {
    SIGNAL_STOP.store(true, Ordering::Relaxed);
}

/// Handle the private guard entry point before starting any agent runtime.
pub fn run(mut args: impl Iterator<Item = String>) -> Result<i32, String> {
    let parent: libc::pid_t = args
        .next()
        .and_then(|arg| arg.parse().ok())
        .filter(|pid| *pid > 1)
        .ok_or("worker guard requires its original parent PID")?;
    let root = PathBuf::from(
        args.next()
            .ok_or("worker guard requires its receipt root")?,
    );
    let session = args
        .next()
        .ok_or("worker guard requires its task session ID")?;
    let receipt_path = super::worker_recovery::receipt_path(&root, &session);
    let program = args
        .next()
        .ok_or("worker guard requires its provider program")?;
    let identity = capture_identity(std::process::id())?;
    if unsafe { libc::getsid(0) } != identity.pid as libc::pid_t {
        return Err("worker guard is not the PTY session leader".into());
    }
    let (disposition, code) = guard_provider(parent, program, args);
    write_receipt(
        &receipt_path,
        &WorkerExitReceipt {
            session_id: session,
            leader: identity,
            disposition,
            code,
        },
    )?;
    Ok(code.unwrap_or(1))
}

fn guard_provider(
    parent: libc::pid_t,
    program: String,
    args: impl Iterator<Item = String>,
) -> (WorkerExitDisposition, Option<i32>) {
    use WorkerExitDisposition::{
        DrainFailed, Exited, GuardFailed, Interrupted, LaunchFailed, Stopped,
    };
    let mut input = io::stdin().lock();
    let admission = install_handlers().and_then(|()| command(&mut input, parent, -1));
    let mut provider = match admission {
        Ok(Control::Go) => match spawn_provider(program, args) {
            Ok(provider) => provider,
            Err(error) => {
                eprintln!("[worker guard] start worker provider: {error}");
                return (LaunchFailed, Some(1));
            }
        },
        Ok(Control::Stop { .. }) => return (Stopped, None),
        Ok(Control::ParentGone) => return (Interrupted, None),
        Ok(Control::Pending) => unreachable!("blocking admission wait returned Pending"),
        Err(error) => {
            eprintln!("[worker guard] {error}");
            return (GuardFailed, Some(1));
        }
    };
    let (disposition, commanded_stop) = match run_provider(&mut input, parent, &provider) {
        Ok(outcome) => outcome,
        Err(error) => {
            eprintln!("[worker guard] {error}");
            (GuardFailed, false)
        }
    };
    match drain(
        &mut provider,
        std::process::id() as libc::pid_t,
        disposition == Exited,
    ) {
        Ok(code)
            if matches!(disposition, Exited | Stopped)
                && !commanded_stop
                && unsafe { libc::getppid() } != parent =>
        {
            (Interrupted, code)
        }
        Ok(code) => (disposition, code),
        Err(error) => {
            eprintln!("[worker guard] drain worker session: {error}");
            (DrainFailed, Some(1))
        }
    }
}

fn install_handlers() -> Result<(), String> {
    // SAFETY: the handler only sets a lock-free flag. The provider resets
    // these dispositions before exec.
    unsafe {
        for signal in [libc::SIGHUP, libc::SIGTERM, libc::SIGINT] {
            if libc::signal(signal, stop as *const () as libc::sighandler_t) == libc::SIG_ERR {
                return Err(format!(
                    "install worker guard handler: {}",
                    io::Error::last_os_error()
                ));
            }
        }
        if libc::signal(libc::SIGTTOU, libc::SIG_IGN) == libc::SIG_ERR {
            return Err(format!(
                "ignore worker guard SIGTTOU: {}",
                io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

fn write_receipt(path: &Path, receipt: &WorkerExitReceipt) -> Result<(), String> {
    let bytes = serde_json::to_vec(receipt)
        .map_err(|error| format!("encode worker exit receipt {}: {error}", path.display()))?;
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let write = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)?;
        File::open(path.parent().expect("receipt has parent"))?.sync_all()
    })();
    if let Err(error) = write {
        let _ = std::fs::remove_file(temporary);
        return Err(format!(
            "write worker exit receipt {}: {error}",
            path.display()
        ));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Control {
    Pending,
    Go,
    Stop { commanded: bool },
    ParentGone,
}

/// A different parent triggers drain even when a concurrent spawn leaked
/// a copy of the pipe writer before it could be marked close-on-exec.
fn command(
    input: &mut io::StdinLock<'_>,
    parent: libc::pid_t,
    wait: i32,
) -> Result<Control, String> {
    loop {
        // SAFETY: getppid takes no pointers. Poll only reads/writes this slot.
        if unsafe { libc::getppid() } != parent {
            return Ok(Control::ParentGone);
        }
        if SIGNAL_STOP.load(Ordering::Relaxed) {
            return Ok(Control::Stop { commanded: false });
        }
        let mut fd = libc::pollfd {
            fd: input.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut fd, 1, if wait < 0 { 100 } else { wait }) };
        match ready {
            n if n > 0 => {
                let mut byte = [0];
                return match input.read(&mut byte) {
                    Ok(0) => Ok(Control::ParentGone),
                    Ok(1) if byte[0] == STOP => Ok(Control::Stop { commanded: true }),
                    Ok(1) if byte[0] == GO => Ok(Control::Go),
                    Ok(_) => Err("unrecognized worker guard command".into()),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => Err(format!("read worker guard control pipe: {error}")),
                };
            }
            0 if wait < 0 => {}
            0 => return Ok(Control::Pending),
            _ => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(format!("poll worker guard control pipe: {error}"));
                }
            }
        }
    }
}

fn spawn_provider(program: String, args: impl Iterator<Item = String>) -> io::Result<Child> {
    // The guard uses stdin for control. Its stdout is the read/write PTY slave.
    let fd = unsafe { libc::fcntl(libc::STDOUT_FILENO, libc::F_DUPFD_CLOEXEC, 3) };
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }
    let slave = unsafe { File::from_raw_fd(fd) };
    let mut child = Command::new(program);
    child.args(args).stdin(Stdio::from(slave));
    // SAFETY: only signal/setpgid/terminal ioctls, all without allocation
    // or locks, run in the forked child. Ignore TTOU until foreground handoff.
    unsafe {
        child.pre_exec(|| {
            if libc::setpgid(0, 0) == -1
                || libc::tcsetpgrp(libc::STDIN_FILENO, libc::getpid()) == -1
            {
                return Err(io::Error::last_os_error());
            }
            for signal in [libc::SIGHUP, libc::SIGTERM, libc::SIGINT, libc::SIGTTOU] {
                libc::signal(signal, libc::SIG_DFL);
            }
            Ok(())
        });
    }
    child.spawn()
}

fn run_provider(
    input: &mut io::StdinLock<'_>,
    parent: libc::pid_t,
    provider: &Child,
) -> Result<(WorkerExitDisposition, bool), String> {
    loop {
        if unsafe { libc::getppid() } != parent {
            return Ok((WorkerExitDisposition::Interrupted, false));
        }
        if super::worker_terminals::child_exited(provider.id())
            .map_err(|error| format!("observe provider exit: {error}"))?
        {
            return Ok((WorkerExitDisposition::Exited, false));
        }
        match command(input, parent, 100)? {
            Control::Stop { commanded } => {
                return Ok((WorkerExitDisposition::Stopped, commanded));
            }
            Control::ParentGone => return Ok((WorkerExitDisposition::Interrupted, false)),
            Control::Pending => (),
            Control::Go => return Err("worker provider already admitted".into()),
        }
    }
}

fn drain(provider: &mut Child, sid: libc::pid_t, already_exited: bool) -> io::Result<Option<i32>> {
    let owned_pgid = provider.id() as libc::pid_t;
    // Keep the owned child unreaped while sending to its process group.
    if !already_exited {
        send_group(owned_pgid, libc::SIGTERM)?;
        let deadline = Instant::now() + GRACE;
        while !super::worker_terminals::child_exited(provider.id()).map_err(io::Error::other)? {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(POLL.min(remaining));
        }
    }
    send_group(owned_pgid, libc::SIGKILL)?;
    // Every other group was created inside the guard's still-owned session.
    // Take a fresh snapshot after each sweep so forks during the sweep are seen.
    let deadline = Instant::now() + DRAIN_DEADLINE;
    let mut code = None;
    let mut clear = false;
    loop {
        if let Some(status) = provider.try_wait()? {
            use std::os::unix::process::ExitStatusExt;
            code = Some(
                status
                    .code()
                    .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
            );
        }
        let remaining = live_session_members(sid)?;
        let drained = remaining.is_empty() && code.is_some();
        if drained && clear {
            return Ok(code);
        }
        clear = drained;
        for (pid, pgid) in remaining {
            // Recheck membership before signaling the group seen in the snapshot.
            if unsafe { libc::getsid(pid) == sid && libc::getpgid(pid) == pgid } {
                if pgid == unsafe { libc::getpgrp() } {
                    if unsafe { libc::kill(pid, libc::SIGKILL) } == -1 {
                        let error = io::Error::last_os_error();
                        if error.raw_os_error() != Some(libc::ESRCH) {
                            return Err(error);
                        }
                    }
                } else {
                    send_group(pgid, libc::SIGKILL)?;
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("worker session still has live members"));
        }
        std::thread::sleep(POLL);
    }
}

fn send_group(group: libc::pid_t, signal: libc::c_int) -> io::Result<()> {
    if group <= 1 || group == unsafe { libc::getpgrp() } {
        return Err(io::Error::other(
            "refuse to signal the guard's process group",
        ));
    }
    if unsafe { libc::killpg(group, signal) } != 0 {
        let error = io::Error::last_os_error();
        // XNU reports EPERM for a group containing only a zombie. The
        // session scan still has to prove every member is gone or a zombie.
        if !matches!(error.raw_os_error(), Some(libc::ESRCH | libc::EPERM)) {
            return Err(error);
        }
    }
    Ok(())
}

// On both supported kernels, other processes cannot join an existing
// session. A descendant that creates a new session is outside this scope.
pub(super) fn session_has_live_members(sid: u32) -> Result<bool, String> {
    if sid <= 1 || sid > libc::pid_t::MAX as u32 {
        return Err(format!("invalid worker session ID {sid}"));
    }
    live_session_members(sid as libc::pid_t)
        .map(|members| !members.is_empty())
        .map_err(|error| format!("inspect worker session {sid}: {error}"))
}

fn live_session_members(sid: libc::pid_t) -> io::Result<Vec<(libc::pid_t, libc::pid_t)>> {
    let me = std::process::id() as libc::pid_t;
    let mut members = Vec::new();
    for pid in process_ids()? {
        if pid > 1 && pid != me && unsafe { libc::getsid(pid) } == sid {
            if let Some(pgid) = live_group(pid)? {
                members.push((pid, pgid));
            }
        }
    }
    Ok(members)
}

#[cfg(target_os = "macos")]
fn process_ids() -> io::Result<Vec<libc::pid_t>> {
    // PROC_ALL_PIDS from sys/proc_info.h. Result and capacity are byte counts.
    let mut pids = vec![0; 512];
    loop {
        let bytes = (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
        let written = unsafe { libc::proc_listpids(1, 0, pids.as_mut_ptr().cast(), bytes) };
        if written <= 0 {
            return Err(io::Error::last_os_error());
        }
        let count = written as usize / std::mem::size_of::<libc::pid_t>();
        if count < pids.len() {
            pids.truncate(count);
            return Ok(pids);
        }
        pids.resize(pids.len() * 2, 0);
    }
}

#[cfg(target_os = "macos")]
fn live_group(pid: libc::pid_t) -> io::Result<Option<libc::pid_t>> {
    Ok(gitterm_core::worker_process::macos::short_info(pid as u32)?
        .filter(|info| !info.is_zombie())
        .map(|info| info.pgid as libc::pid_t))
}

#[cfg(target_os = "linux")]
fn process_ids() -> io::Result<Vec<libc::pid_t>> {
    let mut pids = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        if let Some(pid) = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        {
            pids.push(pid);
        }
    }
    Ok(pids)
}

#[cfg(target_os = "linux")]
fn live_group(pid: libc::pid_t) -> io::Result<Option<libc::pid_t>> {
    let line = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(line) => line,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let fields = line
        .rsplit_once(") ")
        .ok_or_else(|| io::Error::other("invalid process stat"))?
        .1;
    let mut fields = fields.split_whitespace();
    if fields.next() == Some("Z") {
        return Ok(None);
    }
    fields
        .nth(1)
        .and_then(|group| group.parse().ok())
        .map(Some)
        .ok_or_else(|| io::Error::other("missing process group in stat"))
}
