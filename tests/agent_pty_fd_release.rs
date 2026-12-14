//! Finished agent PTY sessions must close their PTY masters.
//!
//! This binary holds one test so the process-wide descriptor count is not
//! disturbed by other tests opening PTYs in parallel.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::sync::Arc;
use std::time::{Duration, Instant};

use gitterm::agentd::{sessions::SessionManager, worker_terminals::AgentWorkerTerminals};
use gitterm_core::task_host::{command::TerminalCommand, exec::WorkerTerminals};

const SESSIONS: usize = 8;

fn fd_path(fd: i32) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let mut buf = [0 as libc::c_char; libc::PATH_MAX as usize];
        if unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) } == -1 {
            return None;
        }
        let path = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
        Some(path.to_string_lossy().into_owned())
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/self/fd/{fd}"))
            .ok()
            .map(|path| path.to_string_lossy().into_owned())
    }
}

/// This process's open PTY master descriptors.
fn open_ptmx_fds() -> usize {
    let max = unsafe { libc::getdtablesize() };
    (0..max)
        .filter(|&fd| unsafe { libc::fcntl(fd, libc::F_GETFD) } != -1)
        .filter(|&fd| fd_path(fd).is_some_and(|path| path.ends_with("ptmx")))
        .count()
}

fn shell(script: &str) -> Vec<String> {
    vec!["/bin/sh".into(), "-c".into(), script.into()]
}

fn wait_until_exited(manager: &SessionManager, id: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while manager
        .list_sessions("")
        .iter()
        .any(|info| info.session_id == id && info.running)
    {
        assert!(Instant::now() < deadline, "session {id} did not exit");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn finished_terminals_and_workers_close_their_pty_masters() {
    let baseline = open_ptmx_fds();
    let sessions = Arc::new(SessionManager::default());
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();

    // Terminals that exit on their own, and ones the user stops.
    for index in 0..SESSIONS {
        let script = if index % 2 == 0 {
            "printf done"
        } else {
            "sleep 60"
        };
        let info = sessions
            .start_session(
                "ws".into(),
                cwd.clone(),
                "shell".into(),
                shell(script),
                Vec::new(),
                80,
                24,
            )
            .unwrap();
        if index % 2 == 1 {
            assert!(sessions.stop_session(&info.session_id).unwrap());
        }
        wait_until_exited(&sessions, &info.session_id);
    }

    // Headless task workers on the same manager.
    let workers = AgentWorkerTerminals::new(sessions.clone());
    let mut exits = workers.take_exit_events().unwrap();
    for index in 0..SESSIONS {
        let command = TerminalCommand {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "printf worker-done".into()],
            env: [("PATH".into(), "/usr/bin:/bin".into())].into(),
            cwd: std::env::temp_dir(),
        };
        workers
            .spawn(command, format!("worker-{index}"))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), exits.recv())
            .await
            .expect("worker exit in time")
            .expect("worker exit event");
    }

    assert_eq!(
        open_ptmx_fds(),
        baseline,
        "{} finished PTY sessions still hold PTY master descriptors",
        SESSIONS * 2
    );

    // Finished sessions stay listed with their exit codes and replay.
    let infos = sessions.list_sessions("");
    assert_eq!(infos.len(), SESSIONS * 2);
    assert!(infos.iter().all(|info| !info.running));
    let first = &infos
        .iter()
        .find(|info| info.command.ends_with("printf done"))
        .expect("finished terminal listed")
        .session_id;
    let attach = sessions.attach(first, 100, 30).unwrap();
    assert!(String::from_utf8_lossy(&attach.replay).contains("done"));
    assert!(sessions.write_input(first, b"x").is_err());
}
