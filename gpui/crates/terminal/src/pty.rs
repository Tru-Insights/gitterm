//! Unix launch setup adapted from alacritty_terminal 0.25.1 tty/unix.rs
//! (Apache-2.0, see licenses/Alacritty-Apache-2.0). Own the child here because
//! Alacritty's Pty::drop unconditionally sends HUP, even after reaping it.
use alacritty_terminal::{
    event::{OnResize, WindowSize},
    tty::{self, EventedPty},
};
#[cfg(test)]
use gitterm_core::worker_process::kill_owned_process;
use gitterm_core::worker_process::{LaunchIdentity, OwnedProcessGroup, capture_identity};
use polling::{Event, PollMode, Poller};
use rustix_openpty::{
    openpty,
    rustix::termios::{self, InputModes, OptionalActions, Winsize},
};
use std::{
    env,
    ffi::CStr,
    fs::File,
    io,
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::{Child, Command},
    sync::Arc,
};

pub(crate) struct OwnedPty {
    pub(crate) child: Arc<OwnedProcessGroup<Child>>,
    file: File,
    pub(crate) identity: Option<LaunchIdentity>,
    exited: bool,
}
impl OwnedPty {
    pub fn new(
        config: &crate::BackendSettings,
        size: WindowSize,
        window_id: u64,
    ) -> io::Result<Self> {
        Self::new_with(config, size, window_id, Command::spawn)
    }

    fn new_with(
        config: &crate::BackendSettings,
        size: WindowSize,
        window_id: u64,
        spawn: impl FnOnce(&mut Command) -> io::Result<Child>,
    ) -> io::Result<Self> {
        let winsize = Winsize {
            ws_row: size.num_lines,
            ws_col: size.num_cols,
            ws_xpixel: size.num_cols.saturating_mul(size.cell_width),
            ws_ypixel: size.num_lines.saturating_mul(size.cell_height),
        };
        let pty = openpty(None, Some(&winsize))?;
        let (master, slave) = (pty.controller, pty.user);
        let master_fd = master.as_raw_fd();
        let slave_fd = slave.as_raw_fd();
        if let Ok(mut attrs) = termios::tcgetattr(&master) {
            attrs.input_modes.set(InputModes::IUTF8, true);
            let _ = termios::tcsetattr(&master, OptionalActions::Now, &attrs);
        }
        let (user, home) = shell_user()?;
        let mut command = Command::new(&config.program);
        command
            .args(&config.args)
            .stdin(slave.try_clone()?)
            .stderr(slave.try_clone()?)
            .stdout(slave)
            .env("ALACRITTY_WINDOW_ID", window_id.to_string())
            .env("WINDOWID", window_id.to_string())
            .env("USER", user)
            .env("HOME", home)
            .envs(&config.env)
            .env_remove("XDG_ACTIVATION_TOKEN")
            .env_remove("DESKTOP_STARTUP_ID");
        let cwd = config.working_directory.clone();
        // SAFETY: only async-signal-safe platform operations run after fork;
        // cwd and descriptors are prepared before spawning, as in Alacritty.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                if let Some(cwd) = &cwd {
                    let _ = env::set_current_dir(cwd);
                }
                if libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                libc::close(slave_fd);
                libc::close(master_fd);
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
                Ok(())
            });
        }
        // Set nonblocking before spawn so a setup error cannot strand a child.
        if unsafe {
            libc::fcntl(
                master_fd,
                libc::F_SETFL,
                libc::fcntl(master_fd, libc::F_GETFL, 0) | libc::O_NONBLOCK,
            )
        } == -1
        {
            return Err(io::Error::last_os_error());
        }
        let child = spawn(&mut command)
            .map_err(|e| io::Error::new(e.kind(), format!("spawn PTY {}: {e}", config.program)))?;
        let identity = match capture_identity(child.id()) {
            Ok(identity) => Some(identity),
            Err(error) => {
                // A very short-lived child may already be a zombie (macOS
                // does not expose its birth). Single-child signals are refused;
                // the owned group remains reserved until cleanup reaps it.
                eprintln!("[terminal] child identity unavailable; no single-child signal: {error}");
                None
            }
        };
        // Successful spawn confirms the pre_exec setsid created our group.
        Ok(Self {
            child: Arc::new(OwnedProcessGroup::new(child, true)),
            file: File::from(master),
            identity,
            exited: false,
        })
    }
    pub fn child_pid(&self) -> u32 {
        self.child.pid()
    }
}
impl OwnedPty {
    fn teardown_with(&mut self, spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> io::Result<()>) {
        let child = self.child.clone();
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(error) => {
                eprintln!(
                    "[terminal] inspect child {} before teardown: {error}",
                    child.pid()
                );
            }
        }
        // Retain GPUI's bounded cancellation for HUP-ignoring shells. Final
        // workers already received core's TERM/2s/KILL before closing this PTY.
        let killed = self
            .identity
            .as_ref()
            .ok_or_else(|| "missing launch identity".to_string())
            .and_then(|identity| child.kill_child(identity));
        if let Err(error) = killed {
            eprintln!("[terminal] refuse child teardown signal: {error}");
            // A host group kill may still be in flight. A nonblocking wait
            // can miss that exit, while blocking here could strand the reader
            // on a genuinely live, unverified child. Retain ownership in a
            // reaper that waits for the leader to exit before group cleanup.
            reap_child(child, spawn);
            return;
        }
        if let Err(error) = child.wait() {
            eprintln!("[terminal] reap child {}: {error}", child.pid());
        }
    }
}
impl Drop for OwnedPty {
    fn drop(&mut self) {
        self.teardown_with(|work| {
            std::thread::Builder::new()
                .name("terminal child reap".into())
                .spawn(work)
                .map(|_| ())
        });
    }
}

// Keep a second owner until thread startup succeeds. On failure the closure
// is dropped, but the child remains ours and must be waited here.
fn reap_child(
    child: Arc<OwnedProcessGroup<Child>>,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> io::Result<()>,
) {
    let pending = child.clone();
    if let Err(error) = spawn(Box::new(move || {
        if let Err(error) = pending.wait() {
            eprintln!("[terminal] reap child {}: {error}", pending.pid());
        }
    })) {
        eprintln!("[terminal] start child reaper, waiting synchronously: {error}");
        if let Err(error) = child.wait() {
            eprintln!("[terminal] reap child {}: {error}", child.pid());
        }
    }
}

impl tty::EventedReadWrite for OwnedPty {
    type Reader = File;
    type Writer = File;
    unsafe fn register(
        &mut self,
        poll: &Arc<Poller>,
        event: Event,
        mode: PollMode,
    ) -> io::Result<()> {
        // The I/O loop checks child exit every bounded tick; no SIGCHLD hook.
        unsafe { poll.add_with_mode(&self.file, event, mode) }
    }
    fn reregister(&mut self, poll: &Arc<Poller>, event: Event, mode: PollMode) -> io::Result<()> {
        poll.modify_with_mode(&self.file, event, mode)
    }
    fn deregister(&mut self, poll: &Arc<Poller>) -> io::Result<()> {
        poll.delete(&self.file)
    }
    fn reader(&mut self) -> &mut File {
        &mut self.file
    }
    fn writer(&mut self) -> &mut File {
        &mut self.file
    }
}
impl EventedPty for OwnedPty {
    fn next_child_event(&mut self) -> Option<tty::ChildEvent> {
        if self.exited {
            return None;
        }
        match self.child.exit_status() {
            Ok(Some(status)) => {
                self.exited = true;
                Some(tty::ChildEvent::Exited(status.code()))
            }
            Ok(None) => None,
            Err(error) => {
                eprintln!(
                    "[terminal] inspect child {} exit: {error}",
                    self.child_pid()
                );
                None
            }
        }
    }
}
impl OnResize for OwnedPty {
    fn on_resize(&mut self, size: WindowSize) {
        let win = Winsize {
            ws_row: size.num_lines,
            ws_col: size.num_cols,
            ws_xpixel: size.num_cols.saturating_mul(size.cell_width),
            ws_ypixel: size.num_lines.saturating_mul(size.cell_height),
        };
        if unsafe { libc::ioctl(self.file.as_raw_fd(), libc::TIOCSWINSZ, &win as *const _) } == -1 {
            eprintln!("[terminal] resize PTY: {}", io::Error::last_os_error());
        }
    }
}

/// Preserve Alacritty's USER/HOME overlay and passwd fallback.
fn shell_user() -> io::Result<(String, String)> {
    if let (Ok(user), Ok(home)) = (env::var("USER"), env::var("HOME")) {
        return Ok((user, home));
    }
    let mut buf = [0u8; 4096];
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut result = std::ptr::null_mut();
    // SAFETY: the supplied buffers stay alive until both strings are copied.
    let status = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            entry.as_mut_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            &mut result,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status));
    }
    if result.is_null() {
        return Err(io::Error::other("PTY user not found"));
    }
    let entry = unsafe { entry.assume_init() };
    let user = env::var("USER").unwrap_or_else(|_| {
        unsafe { CStr::from_ptr(entry.pw_name) }
            .to_string_lossy()
            .into_owned()
    });
    let home = env::var("HOME").unwrap_or_else(|_| {
        unsafe { CStr::from_ptr(entry.pw_dir) }
            .to_string_lossy()
            .into_owned()
    });
    Ok((user, home))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f1_pty_cleanup_stops_descendant_when_leader_exits_before_capture() {
        let dir = tempfile::tempdir().unwrap();
        struct Descendant(LaunchIdentity);
        impl Drop for Descendant {
            fn drop(&mut self) {
                let _ = kill_owned_process(&self.0);
            }
        }
        let mut descendant = None;
        let pty = OwnedPty::new_with(
            &crate::BackendSettings {
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "trap '' HUP; /bin/sleep 30 & echo $! > sleep.pid; exit 0".into(),
                ],
                working_directory: Some(dir.path().into()),
                ..Default::default()
            },
            WindowSize {
                num_lines: 24,
                num_cols: 80,
                cell_width: 1,
                cell_height: 1,
            },
            287,
            |command| {
                let child = command.spawn()?;
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                loop {
                    let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
                    assert_eq!(
                        unsafe {
                            libc::waitid(
                                libc::P_PID,
                                child.id(),
                                &mut info,
                                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                            )
                        },
                        0
                    );
                    if unsafe { info.si_pid() } != 0 {
                        break;
                    }
                    assert!(std::time::Instant::now() < deadline, "leader exit deadline");
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                let pid = std::fs::read_to_string(dir.path().join("sleep.pid"))
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                descendant = Some(Descendant(capture_identity(pid).unwrap()));
                #[cfg(target_os = "macos")]
                assert_eq!(unsafe { libc::getpgid(child.id() as i32) }, -1);
                Ok(child)
            },
        )
        .unwrap();
        let pid = descendant.as_ref().unwrap().0.pid;
        assert!(pty.child.exit_status().unwrap().is_some());
        #[cfg(target_os = "macos")]
        assert!(pty.identity.is_none(), "leader exited before birth capture");
        assert_eq!(unsafe { libc::kill(pid as i32, 0) }, 0);
        drop(pty);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while unsafe { libc::kill(pid as i32, 0) } == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "descendant survived cleanup after leader exited before capture"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn refused_teardown_reaps_child_when_it_exits_without_signalling() {
        let dir = tempfile::tempdir().unwrap();
        let mut pty = OwnedPty::new(
            &crate::BackendSettings {
                program: "/usr/bin/python3".into(),
                args: vec![
                    "-c".into(),
                    r#"import os, signal, time
signal.signal(signal.SIGHUP, signal.SIG_IGN)
open('ready', 'w').close()
deadline = time.monotonic() + 10
while not os.path.exists('finish') and time.monotonic() < deadline:
    time.sleep(0.01)
"#
                    .into(),
                ],
                working_directory: Some(dir.path().into()),
                ..Default::default()
            },
            WindowSize {
                num_lines: 24,
                num_cols: 80,
                cell_width: 1,
                cell_height: 1,
            },
            285,
        )
        .unwrap();
        crate::test_support::wait(|| dir.path().join("ready").exists());
        let pid = pty.child_pid();
        pty.identity.as_mut().unwrap().birth.push_str("-stale");
        drop(pty);
        assert_eq!(unsafe { libc::kill(pid as i32, 0) }, 0);
        std::fs::write(dir.path().join("finish"), "placeholder").unwrap();
        crate::test_support::wait(|| unsafe { libc::kill(pid as i32, 0) } == -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
    }

    #[test]
    fn f2_reaper_spawn_failure_still_reaps_refused_child() {
        let dir = tempfile::tempdir().unwrap();
        let mut pty = OwnedPty::new(
            &crate::BackendSettings {
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "trap '' HUP; echo ready > ready; while [ ! -f finish ]; do /bin/sleep 0.01; done".into(),
                ],
                working_directory: Some(dir.path().into()),
                ..Default::default()
            },
            WindowSize {
                num_lines: 24,
                num_cols: 80,
                cell_width: 1,
                cell_height: 1,
            },
            286,
        )
        .unwrap();
        crate::test_support::wait(|| dir.path().join("ready").exists());
        let pid = pty.child_pid();
        pty.identity.as_mut().unwrap().birth.push_str("-stale");
        assert!(kill_owned_process(pty.identity.as_ref().unwrap()).is_err());
        let mut attempted = false;
        pty.teardown_with(|work| {
            attempted = true;
            std::fs::write(dir.path().join("finish"), "placeholder").unwrap();
            drop(work);
            Err(io::Error::from_raw_os_error(libc::EAGAIN))
        });
        assert!(attempted, "must exercise failed reaper startup");
        assert_eq!(
            unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        drop(pty);
    }

    #[test]
    fn stale_terminal_identity_drops_pty_without_signalling_live_child() {
        let dir = tempfile::tempdir().unwrap();
        let mut pty = OwnedPty::new(
            &crate::BackendSettings {
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "trap '' HUP; echo ready > ready; exec /bin/sleep 30".into(),
                ],
                working_directory: Some(dir.path().into()),
                ..Default::default()
            },
            WindowSize {
                num_lines: 24,
                num_cols: 80,
                cell_width: 1,
                cell_height: 1,
            },
            284,
        )
        .unwrap();
        let identity = pty.identity.clone().unwrap();
        // This guard owns only the test's spawned child, even if an assertion fails.
        struct Reap(LaunchIdentity);
        impl Drop for Reap {
            fn drop(&mut self) {
                let _ = kill_owned_process(&self.0);
                unsafe {
                    libc::waitpid(self.0.pid as i32, std::ptr::null_mut(), 0);
                }
            }
        }
        let _reap = Reap(identity.clone());
        crate::test_support::wait(|| dir.path().join("ready").exists());
        pty.identity.as_mut().unwrap().birth.push_str("-stale");
        drop(pty);
        // HUP is ignored: the only way teardown can kill this child is an
        // explicit signal, which must have been refused for the stale birth.
        gitterm_core::worker_process::verify_identity(&identity).unwrap();
    }
}
