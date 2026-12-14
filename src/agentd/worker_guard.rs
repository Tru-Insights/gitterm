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
    tasks::{WorkerExitDisposition, WorkerExitReceipt, WorkerProcessTracking},
    worker_process::capture_identity,
};

const GRACE: Duration = Duration::from_secs(2);
const DRAIN_DEADLINE: Duration = Duration::from_secs(5);
// Include both drain phases and allow for receipt publication and PTY EOF.
pub(super) const STOP_DEADLINE: Duration = Duration::from_secs(8);
const SCAN_INTERVAL: Duration = Duration::from_secs(1);
const EXIT_POLL: Duration = Duration::from_millis(25);
const STOP: u8 = b's';
const GO: u8 = b'g';
pub const ENTRY: &str = "--internal-worker-guard";

mod processes;
#[cfg(target_os = "macos")]
pub(super) use processes::checkout_process;
pub(super) use processes::{marker_has_live_members, session_has_live_members};
use processes::{Snapshot, TrackedGroups, MARKER_ENV};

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
    let mut guard = Guard {
        tracked: TrackedGroups::new(identity.pid as libc::pid_t),
        path: receipt_path,
        receipt: WorkerExitReceipt {
            session_id: session,
            leader: identity,
            // Until the final write, recovery must prove drain independently.
            disposition: WorkerExitDisposition::DrainFailed,
            code: None,
            tracking_failed: false,
            groups: None,
            tracking: Some(WorkerProcessTracking {
                marker: uuid::Uuid::new_v4().to_string(),
                groups: Default::default(),
            }),
            checkout_busy: false,
        },
    };
    // Recovery needs the marker even if SIGKILL arrives before the first scan.
    write_receipt(&guard.path, &guard.receipt)?;
    let (disposition, code) = guard_provider(parent, program, args, &mut guard);
    guard.receipt.disposition = disposition;
    guard.receipt.code = code;
    #[cfg(target_os = "macos")]
    {
        guard.receipt.checkout_busy = match std::env::current_dir()
            .and_then(|checkout| checkout_process(&checkout, Some(guard.receipt.leader.pid)))
        {
            Ok(process) => process.is_some(),
            Err(error) => {
                log(format_args!(
                    "[worker guard] check worker checkout: {error}"
                ));
                true
            }
        };
    }
    guard.receipt.tracking_failed = guard.tracked.tracking_failed;
    guard.receipt.tracking.as_mut().unwrap().groups = guard.tracked.groups;
    write_receipt(&guard.path, &guard.receipt)?;
    Ok(code.unwrap_or(1))
}

struct Guard {
    path: PathBuf,
    receipt: WorkerExitReceipt,
    tracked: TrackedGroups,
}

impl Guard {
    fn marker(&self) -> &str {
        &self.receipt.tracking.as_ref().unwrap().marker
    }

    fn scan(&mut self, provider: libc::pid_t, draining: bool) -> io::Result<Snapshot> {
        let marker = draining.then(|| self.receipt.tracking.as_ref().unwrap().marker.as_str());
        let result = self.tracked.scan(provider, marker);
        let tracking = self.receipt.tracking.as_mut().unwrap();
        if tracking.groups != self.tracked.groups
            || self.receipt.tracking_failed != self.tracked.tracking_failed
        {
            let mut changed = self.receipt.clone();
            changed.tracking_failed = self.tracked.tracking_failed;
            changed
                .tracking
                .as_mut()
                .unwrap()
                .groups
                .clone_from(&self.tracked.groups);
            match write_receipt(&self.path, &changed) {
                Ok(()) => self.receipt = changed,
                Err(error) => {
                    self.tracked.tracking_failed = true;
                    log(format_args!("[worker guard] {error}"));
                }
            }
        }
        result
    }
}

fn guard_provider(
    parent: libc::pid_t,
    program: String,
    args: impl Iterator<Item = String>,
    guard: &mut Guard,
) -> (WorkerExitDisposition, Option<i32>) {
    use WorkerExitDisposition::{
        DrainFailed, Exited, GuardFailed, Interrupted, LaunchFailed, Stopped,
    };
    let mut input = io::stdin().lock();
    let admission = install_handlers().and_then(|()| command(&mut input, parent, -1));
    let mut provider = match admission {
        Ok(Control::Go) => match spawn_provider(program, args, guard.marker()) {
            Ok(provider) => provider,
            Err(error) => {
                log(format_args!(
                    "[worker guard] start worker provider: {error}"
                ));
                return (LaunchFailed, Some(1));
            }
        },
        Ok(Control::Stop { .. }) => return (Stopped, None),
        Ok(Control::ParentGone) => return (Interrupted, None),
        Ok(Control::Pending) => unreachable!("blocking admission wait returned Pending"),
        Err(error) => {
            log(format_args!("[worker guard] {error}"));
            return (GuardFailed, Some(1));
        }
    };
    let (disposition, commanded_stop) = match run_provider(&mut input, parent, &provider, guard) {
        Ok(outcome) => outcome,
        Err(error) => {
            log(format_args!("[worker guard] {error}"));
            (GuardFailed, false)
        }
    };
    match drain(&mut provider, guard) {
        Ok(code)
            if !guard.tracked.tracking_failed
                && matches!(disposition, Exited | Stopped)
                && !commanded_stop
                && unsafe { libc::getppid() } != parent =>
        {
            (Interrupted, code)
        }
        Ok(code) if guard.tracked.tracking_failed => (DrainFailed, code),
        Ok(code) => (disposition, code),
        Err(error) => {
            log(format_args!("[worker guard] drain worker session: {error}"));
            (DrainFailed, Some(1))
        }
    }
}

fn install_handlers() -> Result<(), String> {
    // Adopt Linux orphans even if they were reparented between snapshots.
    #[cfg(target_os = "linux")]
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } == -1 {
        return Err(format!(
            "become worker subreaper: {}",
            io::Error::last_os_error()
        ));
    }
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

fn spawn_provider(
    program: String,
    args: impl Iterator<Item = String>,
    marker: &str,
) -> io::Result<Child> {
    // The guard uses stdin for control. Its stdout is the read/write PTY slave.
    let fd = unsafe { libc::fcntl(libc::STDOUT_FILENO, libc::F_DUPFD_CLOEXEC, 3) };
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }
    let slave = unsafe { File::from_raw_fd(fd) };
    let mut child = Command::new(program);
    child
        .args(args)
        .env(MARKER_ENV, marker)
        .stdin(Stdio::from(slave));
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
    guard: &mut Guard,
) -> Result<(WorkerExitDisposition, bool), String> {
    let mut next_scan = Instant::now();
    loop {
        if unsafe { libc::getppid() } != parent {
            return Ok((WorkerExitDisposition::Interrupted, false));
        }
        if super::worker_terminals::child_exited(provider.id())
            .map_err(|error| format!("observe provider exit: {error}"))?
        {
            return Ok((WorkerExitDisposition::Exited, false));
        }
        if Instant::now() >= next_scan {
            let had_failed = guard.tracked.tracking_failed;
            if let Err(error) = guard.scan(provider.id() as libc::pid_t, false) {
                if !had_failed {
                    log(format_args!(
                        "[worker guard] inspect worker descendants: {error}"
                    ));
                }
            }
            next_scan = Instant::now() + SCAN_INTERVAL;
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

fn drain(provider: &mut Child, guard: &mut Guard) -> io::Result<Option<i32>> {
    let provider_pid = provider.id() as libc::pid_t;
    let force_at = Instant::now() + GRACE;
    let deadline = force_at + DRAIN_DEADLINE;
    let mut code = None;
    let mut next_scan = Instant::now();
    let mut was_clear = false;
    loop {
        // Enumerate immediately on drain, then sweep once per second so a
        // process that forks during TERM or KILL cannot leave a known group live.
        if Instant::now() >= next_scan {
            match guard.scan(provider_pid, true) {
                Ok(snapshot) if snapshot.clear && code.is_some() => {
                    if was_clear {
                        return Ok(code);
                    }
                    // A fork can cross the first enumeration as its parent exits.
                    was_clear = true;
                    next_scan = Instant::now() + EXIT_POLL;
                }
                Ok(snapshot) => {
                    was_clear = false;
                    let signal = if Instant::now() >= force_at {
                        libc::SIGKILL
                    } else {
                        libc::SIGTERM
                    };
                    if let Err(error) = snapshot.signal(guard.tracked.guard, signal) {
                        log(format_args!(
                            "[worker guard] signal worker descendants: {error}"
                        ));
                    }
                    next_scan = Instant::now() + SCAN_INTERVAL;
                }
                Err(error) => {
                    was_clear = false;
                    log(format_args!(
                        "[worker guard] inspect draining worker descendants: {error}"
                    ));
                    next_scan = Instant::now() + SCAN_INTERVAL;
                }
            }
        }
        if code.is_none() {
            if let Some(status) = provider.try_wait()? {
                use std::os::unix::process::ExitStatusExt;
                code = Some(
                    status
                        .code()
                        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
                );
                // A clean provider exit can finish drain early. Recheck once
                // at that transition instead of waiting out its TERM grace.
                next_scan = Instant::now();
                continue;
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::other(
                "could not verify that all worker groups drained",
            ));
        }
        let poll = if code.is_some() {
            SCAN_INTERVAL
        } else {
            EXIT_POLL
        };
        std::thread::sleep(
            poll.min(remaining)
                .min(next_scan.saturating_duration_since(Instant::now())),
        );
    }
}

// The PTY master can be gone by the time a guard diagnoses a drain error.
fn log(message: std::fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr().lock(), "{message}");
}
