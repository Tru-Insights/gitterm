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

struct State {
    config: Config,
    server: Option<Server>,
    status: String,
    next_attempt: Instant,
    backoff: Duration,
    logged: bool,
}

/// Ownership exists before bind, so the app releases its listener even when the
/// interface is late or the old listener still occupies the port.
pub struct AgentPhoneController {
    pub phones: Arc<PhoneRegistry>,
    pub serving: Arc<AtomicBool>,
    root: PathBuf,
    address: Option<SocketAddr>,
    agent_name: String,
    host: Arc<dyn PhoneHost>,
    state: Mutex<State>,
}
impl AgentPhoneController {
    pub fn new(
        config: &PhoneServerConfig,
        root: PathBuf,
        agent_name: String,
        host: Arc<dyn PhoneHost>,
    ) -> Result<Arc<Self>, String> {
        let settings = if config.app_config_root.is_some() {
            Config::load(&root)?
        } else {
            Config {
                enabled: true,
                port: config.bind_addr.port(),
            }
        };
        let phones = PhoneRegistry::load(&config.store_dir)?;
        Ok(Arc::new(Self {
            phones,
            serving: Arc::new(AtomicBool::new(false)),
            root,
            address: config.app_config_root.is_none().then_some(config.bind_addr),
            agent_name,
            host,
            state: Mutex::new(State {
                config: settings,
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
        if let Some(enabled) = enabled {
            let config = Config {
                enabled,
                ..state.config.clone()
            };
            config.save(&self.root)?;
            state.config = config;
            state.server = None;
            self.serving.store(false, Ordering::Relaxed);
            state.next_attempt = Instant::now();
            state.backoff = Duration::from_secs(1);
            state.logged = false;
        }
        self.tick(&mut state);
        Ok(super::protocol::v6::PhoneHostResponse {
            enabled: state.config.enabled,
            address: state
                .server
                .as_ref()
                .map(|s| s.address.to_string())
                .unwrap_or_default(),
            status: state.status.clone(),
        })
    }

    fn tick(&self, state: &mut State) {
        if !state.config.enabled {
            state.status = "Phone access is off".into();
            return;
        }
        if state.server.is_some() || Instant::now() < state.next_attempt {
            return;
        }
        let result = (|| {
            let address = match self.address {
                Some(address) => address,
                None => state.config.address(interface_addresses()?)?,
            };
            let listener = std::net::TcpListener::bind(address)
                .map_err(|error| format!("could not listen on {address}: {error}"))?;
            // A successful bind means NativeHost has relinquished the port and
            // its registry is final. Fail closed without changing the source.
            self.phones.import_desktop(&self.root)?;
            let phone = PhoneState::new(
                self.agent_name.clone(),
                self.phones.clone(),
                self.host.clone(),
            )?;
            spawn_owned_on_listener(phone, listener)
        })();
        match result {
            Ok(server) => {
                eprintln!(
                    "[phone] serving agent Claude chats on http://{}",
                    server.address
                );
                state.status = "Phone access is on · agent Claude chats only".into();
                state.server = Some(server);
                self.serving.store(true, Ordering::Relaxed);
                state.logged = false;
            }
            Err(error) => {
                if !state.logged {
                    eprintln!("[phone] {error}; retrying with backoff");
                    state.logged = true;
                }
                state.status = format!("Waiting for phone access: {error}");
                state.next_attempt = Instant::now() + state.backoff;
                state.backoff = (state.backoff * 2).min(Duration::from_secs(30));
            }
        }
    }

    pub async fn run(&self) {
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        loop {
            tick.tick().await;
            let mut state = self.state.lock().expect("phone controller poisoned");
            self.tick(&mut state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitterm_core::remote::phone::{claude_chats::ClaudeChatRegistry, phones::PhoneScope};

    fn controller(root: &std::path::Path, addr: SocketAddr) -> Arc<AgentPhoneController> {
        let desktop = root.join("desktop");
        let config = PhoneServerConfig {
            bind_addr: addr,
            store_dir: root.join("agent"),
            required: true,
            apns: None,
            app_config_root: None,
        };
        let host = Arc::new(AgentPhoneHost::new(
            ClaudeChatRegistry::with_parts(
                Default::default(),
                Arc::new(|_| panic!("fixture must not launch Claude")),
                Arc::new(std::time::SystemTime::now),
            ),
            root.join("recordings"),
            desktop.clone(),
            root.join("home"),
        ));
        AgentPhoneController::new(&config, desktop, "fixture".into(), host).unwrap()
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
        let pairing = phones.create_pairing("revoked", PhoneScope::Act).unwrap();
        let revoked = phones.redeem(&pairing.code).unwrap();
        let pairing = phones.create_pairing("late", PhoneScope::View).unwrap();
        let occupied = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = occupied.local_addr().unwrap();
        let controller = controller(dir.path(), address);
        assert!(controller.status(None).unwrap().address.is_empty());
        phones.revoke(&revoked.phone.id).unwrap();
        let late = phones.redeem(&pairing.code).unwrap();
        let before = std::fs::read(phones.path()).unwrap();
        drop(occupied);
        controller.state.lock().unwrap().next_attempt = Instant::now();
        assert_eq!(
            controller.status(None).unwrap().address,
            address.to_string()
        );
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
