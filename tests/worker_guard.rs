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
        let root = tempfile::tempdir().unwrap();
        let session = uuid::Uuid::new_v4().to_string();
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
            master: Some(master),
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
