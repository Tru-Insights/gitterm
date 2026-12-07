//! Local service maintenance, separate from P2's reconnecting app link.
use gitterm_core::remote::client::RunningClaudeChatState;
use gpui::{
    App, BorrowAppContext as _, Context, Global, ParentElement as _, Styled as _, div, px, rgb,
};
use gpui_component::{Disableable as _, Sizable as _, button::Button};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Status {
    pub version: Option<String>,
    pub running: bool,
    pub address: String,
    pub chats: usize,
    pub busy: usize,
    pub workers: u64,
    pub offer: Option<&'static str>,
    pub detail: String,
    attempted: bool,
}
impl Status {
    fn is_busy(&self) -> bool {
        self.busy > 0 || self.workers > 0
    }

    pub(crate) fn summary(&self) -> String {
        format!(
            "GitTerm agent · {} · version {} · {} · {} chats hosted",
            if self.running {
                "running"
            } else {
                "not running"
            },
            self.version.as_deref().unwrap_or("unknown"),
            self.address,
            self.chats
        )
    }
}
#[derive(Default)]
pub(crate) struct State {
    pub status: Status,
    requested: bool,
    checking: bool,
}
impl Global for State {}

trait Platform {
    fn probe(&self) -> Result<Status, String>;
    fn bundled_version(&self) -> Result<String, String>;
    fn install(&self) -> Result<(), String>;
}
struct System {
    home: PathBuf,
    binary: PathBuf,
}
impl System {
    fn new() -> Result<Self, String> {
        let home = dirs::home_dir().ok_or("Agent home is unavailable")?;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        Ok(Self {
            home,
            binary: exe
                .parent()
                .ok_or("App bundle path is unavailable")?
                .join("gitterm-v6-agent"),
        })
    }
}
impl Platform for System {
    fn probe(&self) -> Result<Status, String> {
        let agent = super::agent_under(&self.home)?;
        let address = agent.endpoint.clone();
        if !self.home.join(".config/gitterm-v6-agent/token").exists() {
            return Ok(Status {
                address,
                offer: Some("Install the GitTerm agent"),
                detail: "The agent is not installed on this Mac.".into(),
                ..Default::default()
            });
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let result = runtime.block_on(async {
            let backend = crate::remote_client::PreviewSourceHost::backend_local(agent);
            tokio::time::timeout(Duration::from_secs(5), async {
                let (handshake, workers) = backend
                    .handshake_with_task_activity()
                    .await
                    .map_err(|e| e.to_string())?;
                if handshake.protocol_version != gitterm_core::remote::client::PROTOCOL_VERSION {
                    return Err("Local agent protocol is incompatible with this app".into());
                }
                // An authenticated listing verifies health and includes chats without an app link.
                let chats = backend
                    .list_claude_chats()
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(Status {
                    version: Some(handshake.agent_version),
                    running: true,
                    address: address.clone(),
                    chats: chats.len(),
                    workers,
                    busy: chats
                        .iter()
                        .filter(|chat| chat.state != RunningClaudeChatState::Idle)
                        .count(),
                    ..Default::default()
                })
            })
            .await
            .map_err(|_| "Local agent health check timed out".to_string())?
        });
        match result {
            Ok(status) => Ok(status),
            Err(error) => Ok(Status {
                address,
                detail: error,
                offer: Some("Repair the GitTerm agent"),
                ..Default::default()
            }),
        }
    }
    fn bundled_version(&self) -> Result<String, String> {
        let output = std::process::Command::new(&self.binary)
            .arg("--version")
            .output()
            .map_err(|e| format!("Read bundled agent version: {e}"))?;
        if !output.status.success() {
            return Err("Bundled agent version check failed".into());
        }
        let version = String::from_utf8(output.stdout)
            .map_err(|_| "Invalid bundled agent version")?
            .trim()
            .to_string();
        version_key(&version).ok_or("Invalid bundled agent version")?;
        Ok(version)
    }
    fn install(&self) -> Result<(), String> {
        install_binary(&self.binary, &self.home)
    }
}
fn install_binary(binary: &Path, home: &Path) -> Result<(), String> {
    let output = std::process::Command::new(binary)
        .arg("install")
        .env("HOME", home)
        .output()
        .map_err(|e| format!("Install GitTerm agent: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        // Installer diagnostics contain paths/launchctl errors, never token contents.
        Err(format!(
            "Install GitTerm agent failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

// Bundle versions use package+source_epoch.hash; equal source revisions never restart.
fn version_key(version: &str) -> Option<(u64, u64, u64, u64)> {
    let (release, build) = version.split_once('+').unwrap_or((version, "0"));
    let mut parts = release.split('.');
    let key = (
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        build.split('.').next()?.parse().ok()?,
    );
    if parts.next().is_some() {
        return None;
    }
    Some(key)
}
fn older_than(status: &Status, bundled: &str) -> bool {
    status.running
        && status
            .version
            .as_deref()
            .and_then(version_key)
            .zip(version_key(bundled))
            .is_some_and(|(installed, bundled)| installed < bundled)
}
fn check(live: bool, approved: bool, automatic: bool, platform: &dyn Platform) -> Status {
    if !live {
        return Status {
            detail: "Preview never installs or updates the agent.".into(),
            ..Default::default()
        };
    }
    let mut status = match platform.probe() {
        Ok(status) => status,
        Err(error) => Status {
            detail: error,
            offer: Some("Repair the GitTerm agent"),
            ..Default::default()
        },
    };
    let bundled = match platform.bundled_version() {
        Ok(version) => version,
        Err(error) => {
            status.detail = error;
            status.offer = None;
            return status;
        }
    };
    let older = older_than(&status, &bundled);
    if older {
        status.offer = Some("Update the GitTerm agent (restart chats and workers)");
        status.detail = format!(
            "Bundled version {bundled} is available. {} chats and {} workers are busy.",
            status.busy, status.workers
        );
    }
    if (approved && status.offer.is_some()) || (automatic && older && !status.is_busy()) {
        // Recheck immediately before an automatic restart; a stale idle snapshot is insufficient.
        if !approved {
            match platform.probe() {
                Ok(fresh) if !older_than(&fresh, &bundled) => return fresh,
                Ok(fresh) if !fresh.is_busy() => {}
                Ok(fresh) => {
                    return Status {
                        offer: status.offer,
                        detail: format!(
                            "Update available. {} chats and {} workers are busy; waiting until idle.",
                            fresh.busy, fresh.workers
                        ),
                        ..fresh
                    };
                }
                Err(error) => {
                    status.detail = error;
                    return status;
                }
            }
        }
        status.attempted = true;
        match platform.install() {
            Ok(()) => {
                status.running = false;
                status.offer = None;
                status.detail = "Agent installed; waiting for launchd to start it…".into();
            }
            Err(error) => {
                status.detail = error;
            }
        }
    }
    status
}

pub(crate) fn request(cx: &mut App) {
    if !crate::chat::policy::is_live(cx) || crate::safe_mode::active(cx) {
        return;
    }
    if let Some(state) = cx.try_global::<State>()
        && state.status.offer.is_some()
        && !state.checking
    {
        cx.update_global::<State, _>(|state, _| {
            state.requested = true;
            state.status.offer = None;
            state.status.detail = "Installing the GitTerm agent…".into();
        });
    }
}

/// Isolated Live launches and test hosts must never maintain the user's real service.
pub(crate) fn manages_root(root: &Path, home: Option<&Path>) -> bool {
    home.is_some_and(|home| root == home.join(".config/gitterm-v6"))
}

pub(crate) fn start(cx: &mut Context<crate::task_host::TaskHostOwner>) -> gpui::Task<()> {
    cx.set_global(State::default());
    cx.spawn(async move |owner, cx| {
        let mut automatic = true;
        loop {
            let Ok(Some(approved)) = owner.update(cx, |owner, cx| {
                if !owner.is_live() || owner.is_shut_down() || crate::safe_mode::active(cx) {
                    return None;
                }
                Some(cx.update_global::<State, _>(|state, _| {
                    state.checking = true;
                    std::mem::take(&mut state.requested)
                }))
            }) else {
                break;
            };
            let status = cx
                .background_executor()
                .spawn(async move {
                    match System::new() {
                        Ok(system) => check(true, approved, automatic, &system),
                        Err(error) => Status {
                            detail: error,
                            ..Default::default()
                        },
                    }
                })
                .await;
            if status.attempted {
                automatic = false;
            }
            if owner
                .update(cx, |_, cx| {
                    cx.update_global::<State, _>(|state, _| {
                        state.status = status;
                        state.checking = false;
                    });
                })
                .is_err()
            {
                break;
            }
            // Foreground timers never register a GPUI waker on a Tokio sender.
            for _ in 0..20 {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                if owner
                    .update(cx, |_, cx| cx.global::<State>().requested)
                    .unwrap_or(false)
                {
                    break;
                }
            }
        }
    })
}

pub(crate) fn panel(cx: &App, settings: bool) -> Option<gpui::Div> {
    if !crate::chat::policy::is_live(cx) || crate::safe_mode::active(cx) {
        return None;
    }
    let state = cx.try_global::<State>()?;
    if !settings && state.status.offer.is_none() && state.status.detail.is_empty() {
        return None;
    }
    let palette = crate::theme::Palette::current(cx);
    let mut panel = div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .px(px(8.))
        .py(px(6.))
        .text_size(px(11.))
        .text_color(rgb(palette.subtext0));
    if settings {
        panel = panel.child(state.status.summary());
    }
    if !state.status.detail.is_empty() {
        panel = panel.child(state.status.detail.clone());
    }
    if let Some(label) = state.status.offer {
        panel = panel.child(
            Button::new(if settings {
                "settings-agent-install"
            } else {
                "agent-install"
            })
            .small()
            .disabled(state.checking)
            .label(label)
            .on_click(|_, _, cx| request(cx)),
        );
    }
    Some(panel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        collections::VecDeque,
    };
    struct Fake {
        snapshots: RefCell<VecDeque<Status>>,
        probes: Cell<usize>,
        installs: Cell<usize>,
    }
    impl Fake {
        fn new(snapshots: Vec<Status>) -> Self {
            Self {
                snapshots: RefCell::new(snapshots.into()),
                probes: Cell::new(0),
                installs: Cell::new(0),
            }
        }
    }
    impl Platform for Fake {
        fn probe(&self) -> Result<Status, String> {
            self.probes.set(self.probes.get() + 1);
            Ok(self
                .snapshots
                .borrow_mut()
                .pop_front()
                .expect("unexpected probe"))
        }
        fn bundled_version(&self) -> Result<String, String> {
            Ok("6.0.0+200.abcdef".into())
        }
        fn install(&self) -> Result<(), String> {
            self.installs.set(self.installs.get() + 1);
            Ok(())
        }
    }
    fn running(busy: usize) -> Status {
        Status {
            version: Some("6.0.0".into()),
            running: true,
            address: "http://127.0.0.1:8797".into(),
            chats: 3,
            busy,
            ..Default::default()
        }
    }
    #[test]
    fn isolated_live_instances_do_not_manage_the_user_service() {
        assert!(manages_root(
            Path::new("/fixture/.config/gitterm-v6"),
            Some(Path::new("/fixture"))
        ));
        assert!(!manages_root(
            Path::new("/fixture/test-config"),
            Some(Path::new("/fixture"))
        ));
        assert!(!manages_root(
            Path::new("/fixture/.config/gitterm-v6"),
            None
        ));
    }
    #[gpui::test]
    fn preview_hides_status_and_ignores_install_clicks(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(State {
                status: Status {
                    offer: Some("Install the GitTerm agent"),
                    ..Default::default()
                },
                ..Default::default()
            });
            request(cx);
            assert!(!cx.global::<State>().requested);
            assert!(panel(cx, true).is_none());
            assert!(panel(cx, false).is_none());
        });
    }
    #[gpui::test]
    fn live_settings_and_startup_offer_share_status_and_install_action(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(gpui_component::init);
        let temp = tempfile::tempdir().unwrap();
        let services = gitterm_core::preview::service::ServiceContext::production(
            temp.path(),
            "agent-lifecycle-test",
        )
        .unwrap();
        cx.update(|cx| {
            crate::chat::policy::install_live(services, cx).unwrap();
            cx.set_global(State {
                status: Status {
                    offer: Some("Install the GitTerm agent"),
                    ..running(0)
                },
                ..Default::default()
            });
            assert!(panel(cx, true).is_some());
            assert!(panel(cx, false).is_some());
            request(cx);
            assert!(cx.global::<State>().requested);
            assert!(cx.global::<State>().status.offer.is_none());
        });
    }
    #[test]
    fn missing_agent_offers_install_and_needs_a_click() {
        let missing = Status {
            offer: Some("Install the GitTerm agent"),
            ..Default::default()
        };
        let fake = Fake::new(vec![missing.clone(), missing]);
        let status = check(true, false, true, &fake);
        assert_eq!(status.offer, Some("Install the GitTerm agent"));
        assert_eq!(fake.installs.get(), 0);
        assert!(check(true, true, true, &fake).attempted);
        assert_eq!(fake.installs.get(), 1);
    }
    #[test]
    fn automatic_update_requires_two_idle_health_checks() {
        let fake = Fake::new(vec![running(0), running(0)]);
        assert!(check(true, false, true, &fake).attempted);
        assert_eq!(fake.probes.get(), 2);
        assert_eq!(fake.installs.get(), 1);
        let fake = Fake::new(vec![running(0), running(1)]);
        assert!(!check(true, false, true, &fake).attempted);
        assert_eq!(fake.installs.get(), 0);
    }
    #[test]
    fn task_activity_blocks_both_automatic_checks_but_not_approval() {
        let busy = Status {
            workers: 3,
            ..running(0)
        };
        let fake = Fake::new(vec![busy.clone()]);
        let status = check(true, false, true, &fake);
        assert!(!status.attempted);
        assert!(status.detail.contains("0 chats and 3 workers are busy"));
        assert_eq!(fake.installs.get(), 0);

        let fake = Fake::new(vec![running(0), busy.clone()]);
        let status = check(true, false, true, &fake);
        assert!(!status.attempted);
        assert!(status.detail.contains("0 chats and 3 workers are busy"));
        assert_eq!(fake.installs.get(), 0);

        let fake = Fake::new(vec![running(0), running(0)]);
        assert!(check(true, false, true, &fake).attempted);
        assert_eq!(fake.installs.get(), 1);

        let fake = Fake::new(vec![busy]);
        assert!(check(true, true, true, &fake).attempted);
        assert_eq!(fake.probes.get(), 1);
        assert_eq!(fake.installs.get(), 1);
    }
    #[test]
    fn agent_replaced_between_checks_is_never_downgraded() {
        let fake = Fake::new(vec![
            running(0),
            Status {
                version: Some("6.1.0".into()),
                ..running(0)
            },
        ]);
        assert!(!check(true, false, true, &fake).attempted);
        assert_eq!(fake.installs.get(), 0);
    }
    #[test]
    fn busy_and_awaiting_input_chats_offer_update_until_idle_or_approved() {
        let fake = Fake::new(vec![running(1), running(1)]);
        assert!(
            check(true, false, true, &fake)
                .offer
                .unwrap()
                .contains("Update")
        );
        assert_eq!(fake.installs.get(), 0);
        check(true, true, true, &fake);
        assert_eq!(fake.installs.get(), 1);
    }
    #[test]
    fn preview_never_probes_installs_or_updates_even_with_approval() {
        let fake = Fake::new(vec![]);
        let status = check(false, true, true, &fake);
        assert!(status.offer.is_none());
        assert_eq!(fake.probes.get(), 0);
        assert_eq!(fake.installs.get(), 0);
    }
    #[test]
    fn current_or_newer_agents_are_never_downgraded_and_retry_is_explicit() {
        for version in [
            "6.0.0+200.abcdef",
            "6.0.0+201.newer",
            "6.1.0",
            "unrecognized",
        ] {
            let fake = Fake::new(vec![Status {
                version: Some(version.into()),
                ..running(0)
            }]);
            check(true, false, true, &fake);
            assert_eq!(fake.installs.get(), 0, "{version}");
        }
        let fake = Fake::new(vec![running(0)]);
        assert!(!check(true, false, false, &fake).attempted);
    }
    #[test]
    fn settings_status_contains_version_running_address_and_chat_count() {
        let summary = running(0).summary();
        for text in [
            "running",
            "version 6.0.0",
            "127.0.0.1:8797",
            "3 chats hosted",
        ] {
            assert!(summary.contains(text), "{summary}");
        }
    }
}
