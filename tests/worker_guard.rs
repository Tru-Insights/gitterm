#![cfg(target_os = "macos")]

use std::{
    fs::File,
    io::{self, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use gitterm_core::tasks::{WorkerExitDisposition, WorkerExitReceipt};

struct Fixture {
    root: tempfile::TempDir,
    session: String,
    master: Option<File>,
    guard: Child,
}

impl Fixture {
    fn start(program: &str, args: &[&str]) -> Self {
        let (master, slave) = Self::pty();
        Self::start_in(
            tempfile::tempdir().unwrap(),
            program,
            args,
            Some(master),
            slave,
        )
    }

    fn pty() -> (File, File) {
        let mut master = -1;
        let mut slave = -1;
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0,
            "{}",
            io::Error::last_os_error()
        );
        // Both fresh descriptors are immediately owned and close on exec.
        let master = unsafe { File::from_raw_fd(master) };
        let slave = unsafe { File::from_raw_fd(slave) };
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            assert_eq!(
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
        }
        (master, slave)
    }

    fn start_in(
        root: tempfile::TempDir,
        program: &str,
        args: &[&str],
        master: Option<File>,
        slave: File,
    ) -> Self {
        let session = uuid::Uuid::new_v4().to_string();
        let cwd = root.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_gitterm-v6-agent"));
        command
            .arg("--internal-worker-guard")
            .arg(std::process::id().to_string())
            .arg(cwd)
            .arg(&session)
            .arg(program)
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave);
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1
                    || libc::ioctl(libc::STDOUT_FILENO, libc::TIOCSCTTY as _, 0) == -1
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let guard = command.spawn().unwrap();
        Self {
            root,
            session,
            master,
            guard,
        }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn stop_and_receipt(&mut self) -> WorkerExitReceipt {
        until(|| self.guard.try_wait().unwrap());
        let mut receipts = std::fs::read_dir(self.root.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"));
        let path = receipts.next().expect("guard receipt");
        assert!(receipts.next().is_none());
        let bytes = std::fs::read(&path)
            .unwrap_or_else(|error| panic!("read guard receipt {}: {error}", path.display()));
        let receipt: WorkerExitReceipt = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(self.guard.id(), receipt.leader.pid);
        assert_eq!(self.session, receipt.session_id);
        receipt
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        drop(self.guard.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(7);
        while self.guard.try_wait().is_ok_and(|exit| exit.is_none()) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        if self.guard.try_wait().is_ok_and(|exit| exit.is_none()) {
            let _ = self.guard.kill();
            let _ = self.guard.wait();
        }
    }
}

fn until<T>(mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        if let Some(value) = f() {
            return value;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("scratch guard did not reach its expected state");
}

fn read_pid(file: &Path) -> Option<i32> {
    std::fs::read_to_string(file).ok()?.parse().ok()
}

#[test]
fn guard_does_not_execute_without_go() {
    let mut fixture = Fixture::start("/bin/sh", &["-c", "touch started"]);
    drop(fixture.guard.stdin.take());
    let receipt = fixture.stop_and_receipt();
    assert_eq!(receipt.disposition, WorkerExitDisposition::Interrupted);
    assert_eq!(receipt.code, None);
    assert!(!fixture.file("started").exists());
}

#[test]
fn normal_exit_proves_drain_with_an_unrelated_checkout_occupant() {
    let mut fixture = Fixture::start("/usr/bin/true", &[]);
    let mut occupant = Command::new("/bin/sleep")
        .arg("30")
        .current_dir(fixture.root.path())
        .env_remove("GITTERM_V6_WORKER_ATTEMPT")
        .spawn()
        .unwrap();
    fixture
        .guard
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"g")
        .unwrap();
    let receipt = fixture.stop_and_receipt();
    let occupant_alive = occupant.try_wait().unwrap().is_none();
    if occupant_alive {
        occupant.kill().unwrap();
        occupant.wait().unwrap();
    }
    assert!(occupant_alive);
    assert_eq!(receipt.disposition, WorkerExitDisposition::Exited);
    assert_eq!(receipt.code, Some(0));
    assert!(!receipt.tracking_failed && !receipt.checkout_busy);
}

fn bsd_info_errno(pid: i32) -> Option<i32> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as libc::c_int;
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    (read != size).then(|| io::Error::last_os_error().raw_os_error().unwrap_or(0))
}

/// Rehearsal #5 case C: Claude Code runs the setuid `/bin/ps` while it works,
/// then finishes and is stopped, with an unrelated process in the checkout.
#[test]
fn stop_after_a_setuid_descendant_proves_drain_with_an_unrelated_checkout_occupant() {
    let mut fixture = Fixture::start(
        "/bin/sh",
        &[
            "-c",
            "/usr/bin/top -l 30 -s 1 >/dev/null & printf '%s' \"$!\" > descendant; wait",
        ],
    );
    let mut occupant = Command::new("/bin/sleep");
    occupant
        .arg("30")
        .current_dir(fixture.root.path())
        .env_remove("GITTERM_V6_WORKER_ATTEMPT");
    unsafe {
        occupant.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut occupant = occupant.spawn().unwrap();
    fixture
        .guard
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"g")
        .unwrap();
    let descendant = until(|| read_pid(&fixture.file("descendant")));
    // libproc refuses the setuid descendant's BSD info.
    until(|| (bsd_info_errno(descendant) == Some(libc::EPERM)).then_some(()));
    // Let the guard's once-a-second scan see it at least twice.
    thread::sleep(Duration::from_millis(2500));
    fixture
        .guard
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"s")
        .unwrap();
    let receipt = fixture.stop_and_receipt();
    let occupant_alive = occupant.try_wait().unwrap().is_none();
    occupant.kill().unwrap();
    occupant.wait().unwrap();
    // libproc answers ESRCH for a zombie as for a reaped PID.
    let descendant_gone = bsd_info_errno(descendant) == Some(libc::ESRCH);
    if !descendant_gone {
        unsafe { libc::kill(descendant, libc::SIGKILL) };
    }
    assert!(occupant_alive);
    assert!(descendant_gone, "the guard left its setuid descendant");
    assert!(!receipt.tracking_failed, "{receipt:?}");
    assert_eq!(receipt.disposition, WorkerExitDisposition::Stopped);
    assert!(receipt.disposition.proves_drain() && !receipt.checkout_busy);
    assert!(receipt.tracking.unwrap().groups.is_empty());
}

#[test]
fn killed_guard_leaves_the_marker_and_group_birth() {
    use gitterm_core::worker_process::{capture_identity, recorded_launch_matches};

    let mut fixture = Fixture::start(
        "/bin/sh",
        &["-c", "printf '%s' \"$$\" > provider; exec /bin/sleep 10"],
    );
    fixture
        .guard
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"g")
        .unwrap();
    let pid = until(|| read_pid(&fixture.file("provider"))) as u32;
    let identity = capture_identity(pid).unwrap();
    let birth = identity.birth.parse().unwrap();
    until(|| {
        let receipt = std::fs::read_dir(fixture.root.path())
            .ok()?
            .filter_map(Result::ok)
            .find(|file| file.path().extension().is_some_and(|ext| ext == "json"))?;
        let receipt: WorkerExitReceipt =
            serde_json::from_slice(&std::fs::read(receipt.path()).ok()?).ok()?;
        (receipt.tracking?.groups.get(&pid) == Some(&Some(birth))).then_some(())
    });
    fixture.guard.kill().unwrap();
    let receipt = fixture.stop_and_receipt();
    if recorded_launch_matches(&identity) == Ok(Some(true)) {
        // The fixture's recorded provider may already have received PTY HUP.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }
    assert_eq!(receipt.disposition, WorkerExitDisposition::DrainFailed);
    assert_eq!(receipt.code, None);
    let tracking = receipt.tracking.unwrap();
    assert!(uuid::Uuid::parse_str(&tracking.marker).is_ok());
    assert_eq!(tracking.groups.get(&pid), Some(&Some(birth)));
}

#[test]
fn guard_drains_a_separate_group_after_pty_master_closes() {
    // The child ignores HUP and TERM and is in a different process group
    // from the provider, while remaining in the guard's session.
    let mut fixture = Fixture::start(
        "/usr/bin/python3",
        &[
            "-c",
            r#"
import os, signal
child = os.fork()
if child == 0:
    os.setpgid(0, 0)
    signal.signal(signal.SIGHUP, signal.SIG_IGN)
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    with open('descendant', 'w') as report:
        report.write(str(os.getpid()))
    while True:
        signal.pause()
else:
    while True:
        signal.pause()
"#,
        ],
    );
    fixture
        .guard
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"g")
        .unwrap();
    let child = until(|| read_pid(&fixture.file("descendant")));
    assert_eq!(unsafe { libc::getpgid(child) }, child);
    assert_eq!(unsafe { libc::getsid(child) }, fixture.guard.id() as i32);
    drop(fixture.master.take());
    let receipt = fixture.stop_and_receipt();
    assert!(matches!(
        receipt.disposition,
        WorkerExitDisposition::Exited | WorkerExitDisposition::Stopped
    ));
    until(|| {
        let status = unsafe { libc::killpg(child, 0) };
        (status == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
            .then_some(())
    });
}

#[test]
fn guarded_stop_skips_the_rest_of_grace_after_the_provider_exits() {
    let mut fixture = Fixture::start("/bin/sh", &["-c", "touch started; exec /bin/sleep 60"]);
    fixture
        .guard
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"g")
        .unwrap();
    until(|| fixture.file("started").exists().then_some(()));
    let started = Instant::now();
    fixture
        .guard
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"s")
        .unwrap();
    let receipt = fixture.stop_and_receipt();
    assert_eq!(receipt.disposition, WorkerExitDisposition::Stopped);
    assert!(
        started.elapsed() < Duration::from_millis(1250),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn provider_spawn_and_invalid_control_write_distinct_receipts() {
    for (command, disposition) in [
        (b"g", WorkerExitDisposition::LaunchFailed),
        (b"?", WorkerExitDisposition::GuardFailed),
    ] {
        let mut fixture = Fixture::start("/nonexistent-stage5-fixture-provider", &[]);
        fixture
            .guard
            .stdin
            .as_mut()
            .unwrap()
            .write_all(command)
            .unwrap();
        let receipt = fixture.stop_and_receipt();
        assert_eq!(receipt.disposition, disposition);
        assert_eq!(receipt.code, Some(1));
    }
}

#[test]
fn owner_killed_before_commit_cannot_start_the_provider() {
    let root = tempfile::tempdir().unwrap();
    // Keep the PTY open in the outer test. Closing the master during the
    // crash can deliver HUP before the guard has installed its handler.
    let (_master, slave) = Fixture::pty();
    let mut owner = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "guard_owner_waiting_to_commit"])
        .env("GITTERM_STAGE5_UNPUBLISHED", root.path())
        .stdin(Stdio::from(slave))
        .spawn()
        .unwrap();
    let guard_path = std::fs::read_to_string(root.path().join("guard-path"));
    let guard_path = guard_path
        .ok()
        .unwrap_or_else(|| until(|| std::fs::read_to_string(root.path().join("guard-path")).ok()));
    let guard_path = Path::new(&guard_path);
    let pid = read_pid(&guard_path.join("guard-pid")).unwrap();
    assert_eq!(unsafe { libc::getsid(pid) }, pid);
    owner.kill().unwrap();
    assert!(!owner.wait().unwrap().success());
    let receipt: WorkerExitReceipt = until(|| {
        std::fs::read_dir(guard_path)
            .ok()?
            .filter_map(Result::ok)
            .find(|file| file.path().extension().is_some_and(|ext| ext == "json"))
            .and_then(|file| {
                serde_json::from_slice::<WorkerExitReceipt>(&std::fs::read(file.path()).ok()?).ok()
            })
            .filter(|receipt| receipt.disposition == WorkerExitDisposition::Interrupted)
    });
    assert_eq!(receipt.leader.pid, pid as u32);
    assert_eq!(receipt.disposition, WorkerExitDisposition::Interrupted);
    assert!(!guard_path.join("started").exists());
}

#[test]
fn guard_owner_waiting_to_commit() {
    let Some(root) = std::env::var_os("GITTERM_STAGE5_UNPUBLISHED") else {
        return;
    };
    let root = PathBuf::from(root);
    let guard_root = tempfile::tempdir_in(&root).unwrap();
    // The outer fixture owns the master and supplies the slave as stdin.
    let slave = unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_DUPFD_CLOEXEC, 3) };
    assert_ne!(slave, -1, "{}", io::Error::last_os_error());
    let slave = unsafe { File::from_raw_fd(slave) };
    let fixture = Fixture::start_in(guard_root, "/bin/sh", &["-c", "touch started"], None, slave);
    std::fs::write(fixture.file("guard-pid"), fixture.guard.id().to_string()).unwrap();
    std::fs::write(
        root.join("guard-path.tmp"),
        fixture.root.path().to_str().unwrap(),
    )
    .unwrap();
    std::fs::rename(root.join("guard-path.tmp"), root.join("guard-path")).unwrap();
    // Keep the guard's admission pipe open. There is no published row.
    thread::sleep(Duration::from_secs(15));
    drop(fixture);
}
