//! Agent adapter and retrying owner for the shared protocol-1 phone server.
pub use gitterm_core::remote::phone::{
    agent_host::AgentPhoneHost,
    phone_http::{phone_chat_html, routes, spawn, PhoneServerConfig, PhoneState},
};
use gitterm_core::remote::phone::{
    host_config::{interface_addresses, Config},
    phone_http::{spawn_owned_on_listener, Server},
    phones::PhoneRegistry,
    PhoneHost,
};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

pub use gitterm_core::remote::client::PHONE_HOST_CAPABILITY;

const POLICY_FILE: &str = "phone-host.json";
const PHONE_LEASE_FILE: &str = ".phone-host.lock";
const IMPORT_RETRY: Duration = Duration::from_millis(250);

#[derive(Clone, serde::Deserialize, serde::Serialize)]
struct Policy {
    settings: Config,
    address: Option<SocketAddr>,
}

impl Policy {
    fn read(root: &std::path::Path) -> Result<Self, String> {
        let path = root.join(POLICY_FILE);
        let file = gitterm_core::state_lock::checked_state_file(&path)
            .map_err(|error| format!("Open agent phone policy {}: {error}", path.display()))?;
        let policy: Self = serde_json::from_reader(file)
            .map_err(|error| format!("Read agent phone policy {}: {error}", path.display()))?;
        if policy.settings.port == 0 && policy.address.is_none() {
            return Err("Phone port must be nonzero".into());
        }
        Ok(policy)
    }

    fn save(&self, root: &std::path::Path) -> Result<(), String> {
        let path = root.join(POLICY_FILE);
        let bytes =
            serde_json::to_vec(self).map_err(|error| format!("Encode phone policy: {error}"))?;
        super::local_host::atomic_write(&path, &bytes)?;
        #[cfg(unix)]
        std::fs::File::open(root)
            .and_then(|dir| dir.sync_all())
            .map_err(|error| format!("Sync phone policy {}: {error}", path.display()))?;
        Ok(())
    }

    fn import(desktop: &std::path::Path, address: Option<SocketAddr>) -> Result<Self, String> {
        let settings = match address {
            Some(address) => Config {
                enabled: true,
                port: address.port(),
            },
            None => Config::load(desktop)?,
        };
        Ok(Self { settings, address })
    }
}

fn legacy_listener(
    agent: &std::path::Path,
    fixture_address: Option<SocketAddr>,
) -> Result<(bool, Option<SocketAddr>), String> {
    if let Some(address) = fixture_address {
        return Ok((true, Some(address)));
    }
    let path = agent.join("config.json");
    let file = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<LegacyPhoneConfig>(&bytes)
            .map_err(|error| format!("Read legacy phone policy {}: {error}", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => LegacyPhoneConfig::default(),
        Err(error) => {
            return Err(format!(
                "Read legacy phone policy {}: {error}",
                path.display()
            ))
        }
    };
    let legacy = std::env::var("GITTERM_V6_AGENT_PHONE_ADDR")
        .ok()
        .or(file.phone_addr);
    match legacy.as_deref().map(str::trim) {
        None | Some("off") => Ok((false, None)),
        Some("app") => Ok((true, None)),
        Some(address) => address
            .parse::<SocketAddr>()
            .map(|address| (true, Some(address)))
            .map_err(|error| format!("Invalid legacy phone bind address: {error}")),
    }
}

#[derive(Default, serde::Deserialize)]
struct LegacyPhoneConfig {
    phone_addr: Option<String>,
}

struct State {
    policy: Option<Policy>,
    server: Option<Server>,
    status: String,
    next_attempt: Instant,
    backoff: Duration,
    logged: bool,
}

/// Holds the agent listener lease through policy and credential migration,
/// retries, and shutdown.
pub struct AgentPhoneController {
    pub phones: Arc<PhoneRegistry>,
    pub serving: Arc<AtomicBool>,
    desktop: PathBuf,
    lease: gitterm_core::state_lock::StateLock,
    fixture_address: Option<SocketAddr>,
    agent_name: String,
    host: Arc<dyn PhoneHost>,
    state: Mutex<State>,
    readiness: tokio::sync::watch::Sender<super::protocol::v6::SubsystemStatus>,
}
impl AgentPhoneController {
    pub fn new(
        config: &PhoneServerConfig,
        root: PathBuf,
        agent_name: String,
        host: Arc<dyn PhoneHost>,
    ) -> Result<Arc<Self>, String> {
        let agent = gitterm_core::state_lock::separate_agent_root(&config.store_dir, &root)
            .map_err(|e| e.to_string())?;
        let lease = gitterm_core::state_lock::StateLock::acquire_named(&agent, PHONE_LEASE_FILE)
            .map_err(|e| format!("Acquire agent phone listener: {e}"))?;
        let phones = PhoneRegistry::load(lease.root())?;
        Ok(Arc::new(Self {
            phones,
            serving: Arc::new(AtomicBool::new(false)),
            desktop: root,
            lease,
            fixture_address: config.app_config_root.is_none().then_some(config.bind_addr),
            agent_name,
            host,
            readiness: tokio::sync::watch::channel(super::task_host::subsystem(
                "phone",
                "unavailable",
                "Phone access is off",
            ))
            .0,
            state: Mutex::new(State {
                policy: None,
                server: None,
                status: "Phone access is off".into(),
                next_attempt: Instant::now(),
                backoff: Duration::from_secs(1),
                logged: false,
            }),
        }))
    }

    pub fn status(
        &self,
        enabled: Option<bool>,
    ) -> Result<super::protocol::v6::PhoneHostResponse, String> {
        let mut state = self.state.lock().expect("phone controller poisoned");
        self.tick(&mut state);
        if let Some(enabled) = enabled {
            let mut policy = state.policy.clone().ok_or_else(|| state.status.clone())?;
            policy.settings.enabled = enabled;
            policy.save(self.lease.root())?;
            state.policy = Some(policy);
            state.server = None;
            self.serving.store(false, Ordering::Relaxed);
            state.next_attempt = Instant::now();
            state.backoff = Duration::from_secs(1);
            state.logged = false;
            self.tick(&mut state);
        }
        self.publish_readiness(&state);
        Ok(super::protocol::v6::PhoneHostResponse {
            enabled: state
                .policy
                .as_ref()
                .is_some_and(|policy| policy.settings.enabled),
            address: state
                .server
                .as_ref()
                .map(|s| s.address.to_string())
                .unwrap_or_default(),
            status: state.status.clone(),
        })
    }

    pub(super) fn readiness(
        &self,
    ) -> tokio::sync::watch::Receiver<super::protocol::v6::SubsystemStatus> {
        self.readiness.subscribe()
    }

    fn publish_readiness(&self, state: &State) {
        let status = if state.server.is_some() {
            super::task_host::subsystem("phone", "", "")
        } else {
            super::task_host::subsystem("phone", "unavailable", &state.status)
        };
        self.readiness.send_if_modified(|current| {
            if *current == status {
                return false;
            }
            *current = status;
            true
        });
    }

    fn tick(&self, state: &mut State) {
        if state.server.is_some() || Instant::now() < state.next_attempt {
            return;
        }
        let result = (|| {
            if state.policy.is_none() {
                state.policy = Some(self.load_policy()?);
            }
            let policy = state.policy.as_ref().expect("imported phone policy");
            if !policy.settings.enabled {
                return Ok(None);
            }
            let address = match policy.address {
                Some(address) => address,
                None => policy.settings.address(interface_addresses()?)?,
            };
            let listener = std::net::TcpListener::bind(address)
                .map_err(|error| format!("could not listen on {address}: {error}"))?;
            let phone = PhoneState::new(
                self.agent_name.clone(),
                self.phones.clone(),
                self.host.clone(),
            )?;
            spawn_owned_on_listener(phone, listener).map(Some)
        })();
        match result {
            Ok(None) => {
                state.status = "Phone access is off".into();
            }
            Ok(Some(server)) => {
                eprintln!(
                    "[phone] serving agent Claude chats on http://{}",
                    server.address
                );
                state.status = "Phone access is on".into();
                state.server = Some(server);
                self.serving.store(true, Ordering::Relaxed);
                state.logged = false;
            }
            Err(error) => {
                if !state.logged {
                    eprintln!("[phone] {error}; retrying");
                    state.logged = true;
                }
                state.status = format!("Waiting for phone access: {error}");
                if state.policy.is_none() {
                    state.next_attempt = Instant::now() + IMPORT_RETRY;
                } else {
                    state.next_attempt = Instant::now() + state.backoff;
                    state.backoff = (state.backoff * 2).min(Duration::from_secs(30));
                }
            }
        }
    }

    fn load_policy(&self) -> Result<Policy, String> {
        let agent = self.lease.root();
        if self.phones.migration_complete() {
            return Policy::read(agent);
        }
        let (agent_was_serving, address) = legacy_listener(agent, self.fixture_address)?;
        if agent_was_serving && self.phones.legacy_desktop_imported() {
            let policy = Policy::import(&self.desktop, address)?;
            policy.save(agent)?;
            self.phones.finish_legacy_agent_import()?;
            return Ok(policy);
        }
        let source =
            gitterm_core::state_lock::StateLock::acquire(&self.desktop).map_err(|error| {
                format!("Quit the previous GPUI before importing phone access: {error}")
            })?;
        let policy = Policy::import(source.root(), address)?;
        // Policy is durable before the registry receipt activates it.
        policy.save(agent)?;
        self.phones.import_desktop(source.root())?;
        Ok(policy)
    }

    pub async fn run(&self) {
        let mut tick = tokio::time::interval(IMPORT_RETRY);
        loop {
            tick.tick().await;
            let mut state = self.state.lock().expect("phone controller poisoned");
            self.tick(&mut state);
            self.publish_readiness(&state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitterm_core::remote::phone::{claude_chats::ClaudeChatRegistry, phones::PhoneScope};
    use gitterm_core::workspace_config::WorkspaceConfig;

    fn controller(root: &std::path::Path, addr: SocketAddr) -> Arc<AgentPhoneController> {
        controller_at(root, Some(addr))
    }

    fn controller_at(
        root: &std::path::Path,
        addr: Option<SocketAddr>,
    ) -> Arc<AgentPhoneController> {
        #[allow(clippy::result_large_err)] // The phone catalog reader uses tonic Status.
        fn empty_catalog() -> Result<Arc<[WorkspaceConfig<String>]>, tonic::Status> {
            Ok(Arc::from([]))
        }

        let desktop = root.join("desktop");
        let config = PhoneServerConfig {
            bind_addr: addr.unwrap_or_else(|| "127.0.0.1:0".parse().unwrap()),
            store_dir: root.join("agent"),
            required: true,
            apns: None,
            app_config_root: addr.is_none().then(|| desktop.clone()),
        };
        let host = Arc::new(
            AgentPhoneHost::new(
                ClaudeChatRegistry::with_parts(
                    Default::default(),
                    Arc::new(|_| panic!("fixture must not launch Claude")),
                    Arc::new(std::time::SystemTime::now),
                ),
                root.join("recordings"),
                desktop.clone(),
                root.join("home"),
            )
            .with_catalog_workspaces(empty_catalog, |_| None),
        );
        AgentPhoneController::new(&config, desktop, "fixture".into(), host).unwrap()
    }

    #[tokio::test]
    async fn active_legacy_agent_policy_finishes_cutover_while_desktop_is_locked() {
        for mode in ["app", "127.0.0.1:0"] {
            let root = tempfile::tempdir().unwrap();
            let desktop = root.path().join("desktop");
            let agent = root.path().join("agent");
            let phones = PhoneRegistry::load(&agent).unwrap();
            let paired = phones
                .redeem(
                    &phones
                        .create_pairing("legacy agent", PhoneScope::View)
                        .unwrap()
                        .code,
                )
                .unwrap();
            let mut document: serde_json::Value =
                serde_json::from_slice(&std::fs::read(phones.path()).unwrap()).unwrap();
            document["desktop_imported"] = true.into();
            document["phones"][0]
                .as_object_mut()
                .unwrap()
                .remove("issued_here");
            std::fs::write(phones.path(), serde_json::to_vec(&document).unwrap()).unwrap();
            std::fs::write(
                agent.join("config.json"),
                serde_json::json!({"phone_addr": mode}).to_string(),
            )
            .unwrap();
            let _desktop_lock = gitterm_core::state_lock::StateLock::acquire(&desktop).unwrap();
            let controller = controller_at(root.path(), None);
            let status = controller.status(None).unwrap();
            assert!(controller.phones.migration_complete(), "{}", status.status);
            assert!(controller.phones.authenticate(&paired.token).is_some());
            if mode != "app" {
                assert!(!status.address.is_empty(), "{}", status.status);
            }
        }
    }

    #[tokio::test]
    async fn corrupt_agent_phone_policy_is_a_recoverable_status_error() {
        let root = tempfile::tempdir().unwrap();
        let addr = "127.0.0.1:0".parse().unwrap();
        let first = controller(root.path(), addr);
        assert!(!first.status(None).unwrap().address.is_empty());
        drop(first);
        let policy = root.path().join("agent").join(POLICY_FILE);
        let original = std::fs::read(&policy).unwrap();
        std::fs::write(&policy, b"malformed").unwrap();

        let controller = controller(root.path(), addr);
        let status = controller.status(None).unwrap();
        assert!(status.status.contains("Read agent phone policy"));
        assert!(status.address.is_empty());
        assert_eq!(std::fs::read(&policy).unwrap(), b"malformed");
        std::fs::write(&policy, original).unwrap();
        tokio::time::sleep(IMPORT_RETRY + Duration::from_millis(20)).await;
        assert!(!controller.status(None).unwrap().address.is_empty());
    }

    #[tokio::test]
    async fn occupied_address_retries_with_backoff_and_stops_on_disable() {
        let dir = tempfile::tempdir().unwrap();
        let occupied = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = occupied.local_addr().unwrap();
        let host = controller(dir.path(), address);
        let status = host.status(None).unwrap();
        assert!(status.enabled);
        assert!(status.address.is_empty());
        let retry = host.state.lock().unwrap().next_attempt;
        assert!(retry > Instant::now());
        drop(occupied);
        // No busy-loop retry even though binding is now possible.
        assert!(host.status(None).unwrap().address.is_empty());
        assert_eq!(host.state.lock().unwrap().next_attempt, retry);
        tokio::time::sleep(Duration::from_millis(1050)).await;
        assert_eq!(host.status(None).unwrap().address, address.to_string());
        assert!(host.serving.load(Ordering::Relaxed));
        assert!(!host.status(Some(false)).unwrap().enabled);
        assert!(!host.serving.load(Ordering::Relaxed));
        assert!(host.status(None).unwrap().address.is_empty());
        assert!(!Config::load(&dir.path().join("desktop")).unwrap().enabled);
        // Aborting the accept task only closes its listener once Tokio polls it.
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match std::net::TcpListener::bind(address) {
                    Ok(_) => break,
                    Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(error) => panic!("rebind the disabled phone listener: {error}"),
                }
            }
        })
        .await
        .expect("disabled phone listener did not release its port");
    }

    #[tokio::test]
    async fn first_bind_imports_the_final_desktop_registry() {
        let dir = tempfile::tempdir().unwrap();
        let desktop = dir.path().join("desktop");
        let phones = PhoneRegistry::load(&desktop).unwrap();
        let desktop_owner = gitterm_core::state_lock::StateLock::acquire(&desktop).unwrap();
        let pairing = phones.create_pairing("revoked", PhoneScope::Act).unwrap();
        let revoked = phones.redeem(&pairing.code).unwrap();
        let pairing = phones.create_pairing("late", PhoneScope::View).unwrap();
        let controller = controller(dir.path(), "127.0.0.1:0".parse().unwrap());
        assert!(controller.status(None).unwrap().address.is_empty());
        assert!(!controller.phones.migration_complete());
        phones.revoke(&revoked.phone.id).unwrap();
        let late = phones.redeem(&pairing.code).unwrap();
        let before = std::fs::read(phones.path()).unwrap();
        drop(desktop_owner);
        tokio::time::sleep(IMPORT_RETRY + Duration::from_millis(20)).await;
        assert!(!controller.status(None).unwrap().address.is_empty());
        assert!(controller.phones.authenticate(&revoked.token).is_none());
        assert!(controller.phones.authenticate(&late.token).is_some());
        assert_eq!(std::fs::read(phones.path()).unwrap(), before);
        // The successful snapshot remains one-shot after disable/re-enable.
        controller.phones.revoke(&late.phone.id).unwrap();
        controller.status(Some(false)).unwrap();
        tokio::task::yield_now().await;
        controller.status(Some(true)).unwrap();
        assert!(controller.phones.authenticate(&late.token).is_none());
    }

    #[tokio::test]
    async fn imported_token_authenticates_over_agent_http() {
        let dir = tempfile::tempdir().unwrap();
        let desktop = dir.path().join("desktop");
        let phones = PhoneRegistry::load(&desktop).unwrap();
        let pairing = phones.create_pairing("fixture", PhoneScope::Act).unwrap();
        let paired = phones.redeem(&pairing.code).unwrap();
        let before = std::fs::read(phones.path()).unwrap();
        let controller = controller(dir.path(), "127.0.0.1:0".parse().unwrap());
        let status = controller.status(None).unwrap();
        let client = hyper::Client::new();
        let request = hyper::Request::builder()
            .uri(format!("http://{}/api/chats", status.address))
            .header("authorization", format!("Bearer {}", paired.token))
            .body(hyper::Body::empty())
            .unwrap();
        assert_eq!(
            client.request(request).await.unwrap().status(),
            hyper::StatusCode::OK
        );
        controller.phones.revoke(&paired.phone.id).unwrap();
        let request = hyper::Request::builder()
            .uri(format!("http://{}/api/chats", status.address))
            .header("authorization", format!("Bearer {}", paired.token))
            .body(hyper::Body::empty())
            .unwrap();
        assert_eq!(
            client.request(request).await.unwrap().status(),
            hyper::StatusCode::UNAUTHORIZED
        );
        assert_eq!(std::fs::read(phones.path()).unwrap(), before);
    }

    #[tokio::test]
    async fn app_config_disabled_does_not_attempt_a_bind() {
        let dir = tempfile::tempdir().unwrap();
        let config = PhoneServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            store_dir: dir.path().join("agent"),
            required: true,
            apns: None,
            app_config_root: Some(dir.path().join("desktop")),
        };
        let host = Arc::new(AgentPhoneHost::new(
            ClaudeChatRegistry::with_parts(
                Default::default(),
                Arc::new(|_| panic!("fixture must not launch Claude")),
                Arc::new(std::time::SystemTime::now),
            ),
            dir.path().join("recordings"),
            dir.path().join("desktop"),
            dir.path().join("home"),
        ));
        let controller =
            AgentPhoneController::new(&config, dir.path().join("desktop"), "fixture".into(), host)
                .unwrap();
        let status = controller.status(None).unwrap();
        assert!(!status.enabled);
        assert!(status.address.is_empty());
        assert!(!controller.state.lock().unwrap().logged);
    }
}
