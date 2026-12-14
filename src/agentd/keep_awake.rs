//! One agent-owned idle-sleep assertion, independent of desktop/task ownership.
use std::{sync::Arc, time::Duration};

use super::{claude_chats::ClaudeChatRegistry, task_host::AgentTaskHost};
use gitterm_core::remote::phone::claude_chats::ChatActivity;

pub(super) async fn maintain(
    chats: Arc<ClaudeChatRegistry>,
    tasks: impl Fn() -> Option<Arc<AgentTaskHost>>,
    phone_serving: Option<Arc<std::sync::atomic::AtomicBool>>,
) {
    let mut awake = KeepAwake { assertion: None };
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    loop {
        tick.tick().await;
        let phone_serving = phone_serving
            .as_ref()
            .is_some_and(|value| value.load(std::sync::atomic::Ordering::Relaxed));
        let hosted_chats = chats.list_with_acp();
        let chat_busy = hosted_chats
            .iter()
            .any(|chat| chat.activity != ChatActivity::Idle);
        let active_work = if !phone_serving && !chat_busy {
            match tasks() {
                Some(tasks) => tasks.has_active_work().await,
                None => false,
            }
        } else {
            false
        };
        awake.update(
            hosted_chats.iter().map(|chat| chat.activity),
            active_work,
            phone_serving,
            Assertion::start,
        );
    }
}

struct KeepAwake<A> {
    assertion: Option<A>,
}
impl<A> KeepAwake<A> {
    fn update(
        &mut self,
        mut chats: impl Iterator<Item = ChatActivity>,
        active_work: bool,
        phone_serving: bool,
        launch: impl FnOnce() -> Option<A>,
    ) {
        let needed = active_work || phone_serving || chats.any(|s| s != ChatActivity::Idle);
        if needed && self.assertion.is_none() {
            self.assertion = launch();
        } else if !needed {
            self.assertion = None;
        }
    }
}

struct Assertion {
    child: std::process::Child,
    identity: gitterm_core::worker_process::LaunchIdentity,
}
impl Assertion {
    fn start() -> Option<Self> {
        if cfg!(test) || !cfg!(target_os = "macos") {
            return None;
        }
        let result = (|| {
            let mut child = std::process::Command::new("/usr/bin/caffeinate")
                .args(["-i", "-w", &std::process::id().to_string()])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|e| format!("launch caffeinate: {e}"))?;
            let identity = match gitterm_core::worker_process::capture_identity(child.id()) {
                Ok(identity) => identity,
                Err(error) => {
                    // The unreaped Child still pins this just-launched PID. Do
                    // not leak an assertion and spawn another on every tick.
                    child
                        .kill()
                        .map_err(|e| format!("{error}; stop untracked caffeinate: {e}"))?;
                    child
                        .wait()
                        .map_err(|e| format!("{error}; reap untracked caffeinate: {e}"))?;
                    return Err(error);
                }
            };
            Ok::<_, String>(Self { child, identity })
        })();
        match result {
            Ok(assertion) => Some(assertion),
            Err(error) => {
                eprintln!("[agent] keep awake: {error}");
                None
            }
        }
    }
}
impl Assertion {
    fn stop(&mut self) -> Result<(), String> {
        if self.child.try_wait().map_err(|e| e.to_string())?.is_some() {
            return Ok(());
        }
        // Never signal a PID after reaping or after its birth identity changed.
        gitterm_core::worker_process::verify_identity(&self.identity)?;
        self.child
            .kill()
            .map_err(|e| format!("stop caffeinate: {e}"))?;
        self.child
            .wait()
            .map_err(|e| format!("reap caffeinate: {e}"))?;
        Ok(())
    }
}
impl Drop for Assertion {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            eprintln!("[agent] release keep awake: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeAssertion(Arc<AtomicUsize>);
    impl Drop for FakeAssertion {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    #[cfg(unix)]
    #[test]
    fn stop_checks_child_birth_and_reaps_only_its_owned_child() {
        let child = std::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let identity = gitterm_core::worker_process::capture_identity(child.id()).unwrap();
        let mut assertion = Assertion {
            child,
            identity: identity.clone(),
        };
        assertion.identity.birth = "mismatched-birth".into();
        assert!(assertion.stop().is_err());
        assert!(assertion.child.try_wait().unwrap().is_none());
        assertion.identity = identity;
        assertion.stop().unwrap();
        assert!(assertion.child.try_wait().unwrap().is_some());
        assertion.stop().unwrap();
    }

    #[test]
    fn chat_worker_run_and_phone_share_one_assertion_until_all_idle() {
        let starts = AtomicUsize::new(0);
        let stops = Arc::new(AtomicUsize::new(0));
        let mut awake = KeepAwake { assertion: None };
        let mut update = |chat, work, phone| {
            awake.update(std::iter::once(chat), work, phone, || {
                starts.fetch_add(1, Ordering::SeqCst);
                Some(FakeAssertion(stops.clone()))
            });
        };
        update(ChatActivity::Idle, false, false);
        assert_eq!(starts.load(Ordering::SeqCst), 0);
        update(ChatActivity::TurnRunning, false, false);
        update(ChatActivity::AwaitingInput, false, false);
        update(ChatActivity::TurnRunning, true, false);
        update(ChatActivity::Idle, true, false);
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert_eq!(stops.load(Ordering::SeqCst), 0);
        update(ChatActivity::Idle, false, false);
        assert_eq!(stops.load(Ordering::SeqCst), 1);
        update(ChatActivity::Idle, false, true);
        update(ChatActivity::TurnRunning, true, true);
        update(ChatActivity::Idle, false, true);
        assert_eq!(starts.load(Ordering::SeqCst), 2);
        assert_eq!(stops.load(Ordering::SeqCst), 1);
        update(ChatActivity::Idle, false, false);
        assert_eq!(stops.load(Ordering::SeqCst), 2);
    }
}
