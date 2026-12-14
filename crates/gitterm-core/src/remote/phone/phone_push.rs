//! Agent-side phone notifications (protocol 1). Only original chat ingestion
//! enters the watcher; attachments and history cannot produce notifications.
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::attention_notifications::{NeedsYouNotifier, NeedsYouObservation, INPUT_REQUIRED};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use ring::{
    rand::SystemRandom,
    signature::{EcdsaKeyPair, ECDSA_P256_SHA256_FIXED_SIGNING},
};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_rustls::{rustls, TlsConnector};

use super::claude_chats::ChatEventWatcher;
use super::phones::{PhoneRegistry, PushEnvironment, PushKind, PushRegistration};
use super::ApnsConfig;
use crate::chat::types::{HarnessEvent, RuntimeRequestKind, TurnStatus};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushNotice {
    pub chat_id: String,
    pub kind: PushKind,
    pub request: Option<PushRequest>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushRequest {
    pub request_id: String,
    pub category: &'static str,
}

impl PushNotice {
    /// Deliberately accepts no chat content, errors, prompts or repository data.
    pub fn payload(&self) -> Value {
        let title = match self.kind {
            PushKind::NeedsYou => "GitTerm needs your input",
            PushKind::Finished => "GitTerm turn finished",
            PushKind::Failed => "GitTerm turn failed",
            PushKind::Stopped => "GitTerm chat stopped",
        };
        let mut payload = json!({
            "aps": {"alert": {"title": title}, "mutable-content": 1, "thread-id": self.chat_id},
            "chat_id": self.chat_id, "kind": self.kind
        });
        if let (PushKind::NeedsYou, Some(request)) = (self.kind, &self.request) {
            payload["request_id"] = json!(request.request_id);
            payload["aps"]["category"] = json!(request.category);
        }
        payload
    }
}

pub type PushFuture<'a> = Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;

/// Network effects are injectable; tests never need APNs or credentials.
pub trait PushSender: Send + Sync {
    fn send<'a>(
        &'a self,
        registration: &'a PushRegistration,
        notice: &'a PushNotice,
    ) -> PushFuture<'a>;
}

#[derive(Default)]
struct WatchedChat {
    requests: Vec<PushRequest>,
    ended: bool,
}

struct Policy {
    chats: HashMap<String, WatchedChat>,
    needs_you: NeedsYouNotifier<String>,
}

pub struct PhonePushWatcher {
    policy: Mutex<Policy>,
    clock: Arc<dyn Fn() -> Instant + Send + Sync>,
    notices: mpsc::UnboundedSender<PushNotice>,
}

impl PhonePushWatcher {
    pub fn new(
        started: Instant,
        clock: Arc<dyn Fn() -> Instant + Send + Sync>,
        notices: mpsc::UnboundedSender<PushNotice>,
    ) -> Self {
        Self {
            policy: Mutex::new(Policy {
                chats: HashMap::new(),
                needs_you: NeedsYouNotifier::new(started),
            }),
            clock,
            notices,
        }
    }
}

impl ChatEventWatcher for PhonePushWatcher {
    fn observe(&self, chat_id: &str, event: &HarnessEvent) {
        // Text/item/delta events have no effect on notification state.
        if !matches!(
            event,
            HarnessEvent::RuntimeRequest { .. }
                | HarnessEvent::RuntimeRequestResolved { .. }
                | HarnessEvent::TurnStarted { .. }
                | HarnessEvent::TurnCompleted { .. }
                | HarnessEvent::ProcessExited { .. }
        ) {
            return;
        }
        let mut policy = self.policy.lock().expect("phone push policy poisoned");
        let chat = policy.chats.entry(chat_id.to_string()).or_default();
        let kind = match event {
            HarnessEvent::RuntimeRequest {
                request_id, kind, ..
            } => {
                if !chat
                    .requests
                    .iter()
                    .any(|request| request.request_id == *request_id)
                {
                    chat.requests.push(PushRequest {
                        request_id: request_id.clone(),
                        category: match kind {
                            RuntimeRequestKind::Permission { .. } => "GT_PERMISSION",
                            RuntimeRequestKind::Question { .. } => "GT_QUESTION",
                        },
                    });
                }
                None
            }
            HarnessEvent::RuntimeRequestResolved { request_id } => {
                chat.requests
                    .retain(|request| request.request_id != *request_id);
                None
            }
            HarnessEvent::TurnStarted { .. } => {
                chat.ended = false;
                None
            }
            HarnessEvent::TurnCompleted { status, .. } => {
                chat.requests.clear();
                let fresh = !chat.ended;
                chat.ended = true;
                match status {
                    TurnStatus::Completed if fresh => Some(PushKind::Finished),
                    TurnStatus::Failed(_) if fresh => Some(PushKind::Failed),
                    _ => None, // Interrupted is intentional; it never pushes.
                }
            }
            HarnessEvent::ProcessExited { .. } => {
                policy.chats.remove(chat_id);
                Some(PushKind::Stopped)
            }
            _ => unreachable!(),
        };
        let observations: Vec<_> = policy
            .chats
            .iter()
            .map(|(target, chat)| NeedsYouObservation {
                target: target.clone(),
                needs_you: (!chat.requests.is_empty()).then_some(INPUT_REQUIRED),
                running: false,
                front: false,
                requires_work: false,
            })
            .collect();
        let nudges = policy.needs_you.observe((self.clock)(), true, observations);
        for nudge in nudges {
            let _ = self.notices.send(PushNotice {
                request: Some(
                    policy.chats[&nudge.target]
                        .requests
                        .first()
                        .expect("needs-you transition requires a pending request")
                        .clone(),
                ),
                chat_id: nudge.target,
                kind: PushKind::NeedsYou,
            });
        }
        if let Some(kind) = kind {
            let _ = self.notices.send(PushNotice {
                chat_id: chat_id.to_string(),
                kind,
                request: None,
            });
        }
    }
}

/// One delivery loop for all hosted chats; registrations are resolved at delivery.
pub fn start(phones: Arc<PhoneRegistry>, sender: Arc<dyn PushSender>) -> Arc<PhonePushWatcher> {
    let (tx, mut rx) = mpsc::unbounded_channel::<PushNotice>();
    tokio::spawn(async move {
        while let Some(notice) = rx.recv().await {
            if !phones.migration_complete() {
                continue;
            }
            for (id, registration) in phones.push_targets(notice.kind) {
                let revoked = phones.revocation(&id);
                tokio::select! {
                    biased;
                    _ = revoked.cancelled() => {},
                    result = sender.send(&registration, &notice) => {
                        if result.is_err() {
                            // No Apple response body, token, signing data or chat content in logs.
                            eprintln!("[phone] APNs delivery failed");
                        }
                    }
                }
            }
        }
    });
    Arc::new(PhonePushWatcher::new(
        Instant::now(),
        Arc::new(Instant::now),
        tx,
    ))
}

const TOKEN_REFRESH: Duration = Duration::from_secs(30 * 60);
const SEND_TIMEOUT: Duration = Duration::from_secs(15);

struct ProviderToken {
    jwt: String,
    issued: u64,
}

pub struct ApnsSender {
    config: ApnsConfig,
    key: EcdsaKeyPair,
    token: Mutex<Option<ProviderToken>>,
    tls: Arc<rustls::ClientConfig>,
}

impl ApnsSender {
    pub fn new(config: ApnsConfig) -> Result<Self, String> {
        for value in [&config.key_id, &config.team_id, &config.bundle_id] {
            if value.is_empty()
                || value.len() > 255
                || !value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
            {
                return Err("APNs identifiers must be nonempty ASCII identifiers".into());
            }
        }
        let mut file =
            std::fs::File::open(&config.p8_path).map_err(|_| "could not open APNs .p8 file")?;
        let metadata = file
            .metadata()
            .map_err(|_| "could not inspect APNs .p8 file")?;
        if !metadata.is_file() || metadata.len() > 16 * 1024 {
            return Err("APNs .p8 must be a small regular file".into());
        }
        validate_key_permissions(&metadata)?;
        let mut pem = String::new();
        std::io::Read::read_to_string(&mut file, &mut pem)
            .map_err(|_| "could not read APNs .p8 file")?;
        let encoded = pem
            .trim()
            .strip_prefix("-----BEGIN PRIVATE KEY-----")
            .and_then(|s| s.strip_suffix("-----END PRIVATE KEY-----"))
            .ok_or("APNs .p8 must contain a PKCS#8 private key")?;
        let der = STANDARD
            .decode(encoded.split_whitespace().collect::<String>())
            .map_err(|_| "invalid APNs .p8 encoding")?;
        let key =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &der, &SystemRandom::new())
                .map_err(|_| "APNs .p8 must contain an ES256 private key")?;
        let loaded = rustls_native_certs::load_native_certs();
        let mut roots = rustls::RootCertStore::empty();
        let (added, _) = roots.add_parsable_certificates(loaded.certs);
        if added == 0 {
            return Err("no usable system roots for APNs TLS".into());
        }
        let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|_| "could not configure APNs TLS")?
        .with_root_certificates(roots)
        .with_no_client_auth();
        tls.alpn_protocols = vec![b"h2".to_vec()];
        Ok(Self {
            config,
            key,
            token: Mutex::new(None),
            tls: Arc::new(tls),
        })
    }

    /// Reuse the provider JWT for 30 minutes, then refresh before the next send.
    /// Clock rollback invalidates it; no token survives a process restart.
    fn provider_token(&self, now: u64) -> Result<String, String> {
        let mut token = self.token.lock().expect("APNs token poisoned");
        if let Some(current) = token.as_ref() {
            if now >= current.issued && now - current.issued < TOKEN_REFRESH.as_secs() {
                return Ok(current.jwt.clone());
            }
        }
        let header =
            URL_SAFE_NO_PAD.encode(json!({"alg":"ES256", "kid":self.config.key_id}).to_string());
        let claims =
            URL_SAFE_NO_PAD.encode(json!({"iss":self.config.team_id, "iat":now}).to_string());
        let signing = format!("{header}.{claims}");
        let signature = self
            .key
            .sign(&SystemRandom::new(), signing.as_bytes())
            .map_err(|_| "could not sign APNs provider token")?;
        let jwt = format!("{signing}.{}", URL_SAFE_NO_PAD.encode(signature.as_ref()));
        *token = Some(ProviderToken {
            jwt: jwt.clone(),
            issued: now,
        });
        Ok(jwt)
    }

    async fn deliver(
        &self,
        registration: &PushRegistration,
        notice: &PushNotice,
    ) -> Result<(), String> {
        registration.validate()?;
        let host = match registration.environment {
            PushEnvironment::Sandbox => "api.sandbox.push.apple.com",
            PushEnvironment::Production => "api.push.apple.com",
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "APNs requires a valid system clock")?
            .as_secs();
        let jwt = self.provider_token(now)?;
        let mut authorization = hyper::header::HeaderValue::from_str(&format!("bearer {jwt}"))
            .map_err(|_| "invalid APNs authorization")?;
        authorization.set_sensitive(true);
        let request = hyper::Request::post(format!(
            "https://{host}/3/device/{}",
            registration.apns_token
        ))
        .version(hyper::Version::HTTP_2)
        .header(hyper::header::AUTHORIZATION, authorization)
        .header("apns-topic", &self.config.bundle_id)
        .header("apns-push-type", "alert")
        .header("apns-priority", "10")
        .header("apns-expiration", "0")
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .body(hyper::Body::from(notice.payload().to_string()))
        .map_err(|_| "could not build APNs request")?;
        let tcp = tokio::net::TcpStream::connect((host, 443))
            .await
            .map_err(|_| "APNs connection failed")?;
        let name =
            rustls::pki_types::ServerName::try_from(host).map_err(|_| "invalid APNs TLS name")?;
        let tls = TlsConnector::from(self.tls.clone())
            .connect(name, tcp)
            .await
            .map_err(|_| "APNs TLS failed")?;
        if tls.get_ref().1.alpn_protocol() != Some(b"h2") {
            return Err("APNs did not negotiate HTTP/2".into());
        }
        let (mut sender, connection) = hyper::client::conn::Builder::new()
            .http2_only(true)
            .handshake(tls)
            .await
            .map_err(|_| "APNs HTTP/2 handshake failed")?;
        // Cancellation/timeout also closes the connection task, never leaving it detached.
        struct Connection(tokio::task::JoinHandle<()>);
        impl Drop for Connection {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _connection = Connection(tokio::spawn(async move {
            let _ = connection.await;
        }));
        let response = sender
            .send_request(request)
            .await
            .map_err(|_| "APNs request failed")?;
        if !response.status().is_success() {
            return Err(format!("APNs returned HTTP {}", response.status().as_u16()));
        }
        Ok(())
    }
}

#[cfg(unix)]
fn validate_key_permissions(metadata: &std::fs::Metadata) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    if metadata.permissions().mode() & 0o7777 != 0o600 {
        return Err("APNs .p8 file must have mode 0600".into());
    }
    Ok(())
}

#[cfg(not(unix))]
fn validate_key_permissions(_metadata: &std::fs::Metadata) -> Result<(), String> {
    Err("APNs .p8 permission validation requires Unix".into())
}

impl PushSender for ApnsSender {
    fn send<'a>(
        &'a self,
        registration: &'a PushRegistration,
        notice: &'a PushNotice,
    ) -> PushFuture<'a> {
        Box::pin(async move {
            tokio::time::timeout(SEND_TIMEOUT, self.deliver(registration, notice))
                .await
                .map_err(|_| "APNs delivery timed out")?
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(id: &str, question: bool) -> HarnessEvent {
        HarnessEvent::RuntimeRequest {
            request_id: id.into(),
            tool_use_id: "tool".into(),
            kind: if question {
                RuntimeRequestKind::Question {
                    questions: json!([{"question":"private question"}]),
                }
            } else {
                RuntimeRequestKind::Permission {
                    tool_name: "PrivateTool".into(),
                    input: json!({"text":"private content"}),
                    suggestions: vec![],
                    decision_reason: None,
                }
            },
        }
    }
    fn end(status: TurnStatus) -> HarnessEvent {
        HarnessEvent::TurnCompleted {
            status,
            usage: Value::Null,
            cost_usd: None,
            rate_limit: None,
        }
    }
    fn started() -> HarnessEvent {
        HarnessEvent::TurnStarted {
            session_id: None,
            model: None,
        }
    }

    #[test]
    fn watcher_inherits_launch_grace_and_reraise_suppression() {
        let start = Instant::now();
        let now = Arc::new(Mutex::new(start));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let clock = {
            let now = now.clone();
            Arc::new(move || *now.lock().unwrap())
        };
        let watcher = PhonePushWatcher::new(start, clock, tx);
        let at = |seconds| *now.lock().unwrap() = start + Duration::from_secs(seconds);
        watcher.observe("one", &request("permission", false));
        at(5);
        watcher.observe("one", &request("permission", false)); // Standing state stays silent after grace.
        assert!(rx.try_recv().is_err());
        watcher.observe(
            "one",
            &HarnessEvent::RuntimeRequestResolved {
                request_id: "permission".into(),
            },
        );
        watcher.observe("one", &request("question", true));
        assert_eq!(
            rx.try_recv().unwrap(),
            PushNotice {
                chat_id: "one".into(),
                kind: PushKind::NeedsYou,
                request: Some(PushRequest {
                    request_id: "question".into(),
                    category: "GT_QUESTION"
                }),
            }
        );
        watcher.observe("two", &request("permission", false));
        assert_eq!(
            rx.try_recv().unwrap(),
            PushNotice {
                chat_id: "two".into(),
                kind: PushKind::NeedsYou,
                request: Some(PushRequest {
                    request_id: "permission".into(),
                    category: "GT_PERMISSION"
                }),
            }
        );
        // Observing another chat must not clear this chat's raised state.
        watcher.observe("one", &request("question", true));
        assert!(rx.try_recv().is_err());
        watcher.observe(
            "one",
            &HarnessEvent::RuntimeRequestResolved {
                request_id: "question".into(),
            },
        );
        at(64);
        watcher.observe("one", &request("again", false));
        assert!(rx.try_recv().is_err());
        watcher.observe(
            "one",
            &HarnessEvent::RuntimeRequestResolved {
                request_id: "again".into(),
            },
        );
        at(65);
        watcher.observe("one", &request("fresh", false));
        assert_eq!(rx.try_recv().unwrap().kind, PushKind::NeedsYou);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn terminal_transitions_fire_once_and_interrupted_never_pushes() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let watcher = PhonePushWatcher::new(Instant::now(), Arc::new(Instant::now), tx);
        watcher.observe("chat", &started());
        watcher.observe("chat", &end(TurnStatus::Interrupted));
        assert!(rx.try_recv().is_err());
        watcher.observe("chat", &started());
        watcher.observe("chat", &end(TurnStatus::Completed));
        watcher.observe("chat", &end(TurnStatus::Completed));
        assert_eq!(rx.try_recv().unwrap().kind, PushKind::Finished);
        assert!(rx.try_recv().is_err());
        watcher.observe("chat", &started());
        watcher.observe(
            "chat",
            &end(TurnStatus::Failed("private error text".into())),
        );
        watcher.observe(
            "chat",
            &end(TurnStatus::Failed("private error text".into())),
        );
        assert_eq!(rx.try_recv().unwrap().kind, PushKind::Failed);
        watcher.observe("chat", &HarnessEvent::ProcessExited { code: Some(1) });
        assert_eq!(rx.try_recv().unwrap().kind, PushKind::Stopped);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn payload_pins_exact_private_json_for_each_kind() {
        for (kind, request, expected) in [
            (
                PushKind::NeedsYou,
                Some(PushRequest {
                    request_id: "permission-1".into(),
                    category: "GT_PERMISSION",
                }),
                json!({"chat_id":"chat-1","kind":"needs_you","request_id":"permission-1","aps":{"alert":{"title":"GitTerm needs your input"},"mutable-content":1,"thread-id":"chat-1","category":"GT_PERMISSION"}}),
            ),
            (
                PushKind::NeedsYou,
                Some(PushRequest {
                    request_id: "question-1".into(),
                    category: "GT_QUESTION",
                }),
                json!({"chat_id":"chat-1","kind":"needs_you","request_id":"question-1","aps":{"alert":{"title":"GitTerm needs your input"},"mutable-content":1,"thread-id":"chat-1","category":"GT_QUESTION"}}),
            ),
            (
                PushKind::Finished,
                None,
                json!({"chat_id":"chat-1","kind":"finished","aps":{"alert":{"title":"GitTerm turn finished"},"mutable-content":1,"thread-id":"chat-1"}}),
            ),
            (
                PushKind::Failed,
                None,
                json!({"chat_id":"chat-1","kind":"failed","aps":{"alert":{"title":"GitTerm turn failed"},"mutable-content":1,"thread-id":"chat-1"}}),
            ),
            (
                PushKind::Stopped,
                None,
                json!({"chat_id":"chat-1","kind":"stopped","aps":{"alert":{"title":"GitTerm chat stopped"},"mutable-content":1,"thread-id":"chat-1"}}),
            ),
        ] {
            assert_eq!(
                PushNotice {
                    chat_id: "chat-1".into(),
                    kind,
                    request
                }
                .payload(),
                expected
            );
        }
    }

    struct FakeSender(mpsc::UnboundedSender<PushNotice>);
    impl PushSender for FakeSender {
        fn send<'a>(&'a self, _: &'a PushRegistration, notice: &'a PushNotice) -> PushFuture<'a> {
            Box::pin(async move {
                self.0.send(notice.clone()).unwrap();
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn delivery_uses_fake_sender_and_respects_preferences_and_revoke() {
        let dir = tempfile::tempdir().unwrap();
        let phones = PhoneRegistry::load(dir.path()).unwrap();
        phones.import_desktop(&dir.path().join("desktop")).unwrap();
        let paired = phones
            .redeem(
                &phones
                    .create_pairing("phone", super::super::phones::PhoneScope::View)
                    .unwrap()
                    .code,
            )
            .unwrap();
        phones
            .register_push(
                &paired.phone.id,
                PushRegistration {
                    apns_token: "ab".repeat(32),
                    environment: PushEnvironment::Sandbox,
                    notify: vec![PushKind::Finished],
                },
            )
            .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let watcher = start(phones.clone(), Arc::new(FakeSender(tx)));
        watcher.observe("chat", &end(TurnStatus::Completed));
        let notice = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(notice.kind, PushKind::Finished);
        watcher.observe("chat", &started());
        watcher.observe("chat", &end(TurnStatus::Failed("private text".into())));
        phones.revoke(&paired.phone.id).unwrap();
        watcher.observe("chat", &started());
        watcher.observe("chat", &end(TurnStatus::Completed));
        drop(watcher);
        assert!(tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn revoke_cancels_a_pending_send() {
        struct PendingSender(mpsc::UnboundedSender<()>, mpsc::UnboundedSender<()>);
        impl PushSender for PendingSender {
            fn send<'a>(&'a self, _: &'a PushRegistration, _: &'a PushNotice) -> PushFuture<'a> {
                struct Cancelled(mpsc::UnboundedSender<()>);
                impl Drop for Cancelled {
                    fn drop(&mut self) {
                        let _ = self.0.send(());
                    }
                }
                Box::pin(async move {
                    let _cancelled = Cancelled(self.1.clone());
                    self.0.send(()).unwrap();
                    std::future::pending::<Result<(), String>>().await
                })
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let phones = PhoneRegistry::load(dir.path()).unwrap();
        phones.import_desktop(&dir.path().join("desktop")).unwrap();
        let paired = phones
            .redeem(
                &phones
                    .create_pairing("phone", super::super::phones::PhoneScope::View)
                    .unwrap()
                    .code,
            )
            .unwrap();
        phones
            .register_push(
                &paired.phone.id,
                PushRegistration {
                    apns_token: "ab".repeat(32),
                    environment: PushEnvironment::Sandbox,
                    notify: vec![PushKind::Finished],
                },
            )
            .unwrap();
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let (cancelled_tx, mut cancelled_rx) = mpsc::unbounded_channel();
        let watcher = start(
            phones.clone(),
            Arc::new(PendingSender(started_tx, cancelled_tx)),
        );
        watcher.observe("chat", &end(TurnStatus::Completed));
        tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
            .await
            .unwrap()
            .unwrap();
        phones.revoke(&paired.phone.id).unwrap();
        tokio::time::timeout(Duration::from_secs(2), cancelled_rx.recv())
            .await
            .unwrap()
            .unwrap();
    }

    fn config(path: std::path::PathBuf) -> ApnsConfig {
        ApnsConfig {
            p8_path: path,
            key_id: "fixture".into(),
            team_id: "fixture".into(),
            bundle_id: "invalid.fixture".into(),
        }
    }

    #[test]
    fn provider_token_is_es256_and_refreshes_at_thirty_minutes() {
        use ring::signature::{KeyPair, UnparsedPublicKey, ECDSA_P256_SHA256_FIXED};
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap();
        let public_key = key.public_key().as_ref().to_vec();
        let sender = ApnsSender {
            config: config("unused.p8".into()),
            key,
            token: Mutex::new(None),
            tls: Arc::new(
                rustls::ClientConfig::builder_with_provider(Arc::new(
                    rustls::crypto::ring::default_provider(),
                ))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(rustls::RootCertStore::empty())
                .with_no_client_auth(),
            ),
        };
        let jwt = sender.provider_token(10000).unwrap();
        assert_eq!(jwt, sender.provider_token(11799).unwrap());
        let pieces: Vec<_> = jwt.split('.').collect();
        assert_eq!(
            serde_json::from_slice::<Value>(&URL_SAFE_NO_PAD.decode(pieces[0]).unwrap()).unwrap(),
            json!({"alg":"ES256","kid":"fixture"})
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&URL_SAFE_NO_PAD.decode(pieces[1]).unwrap()).unwrap(),
            json!({"iss":"fixture","iat":10000})
        );
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, public_key)
            .verify(
                format!("{}.{}", pieces[0], pieces[1]).as_bytes(),
                &URL_SAFE_NO_PAD.decode(pieces[2]).unwrap(),
            )
            .unwrap();
        assert_ne!(jwt, sender.provider_token(11800).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn p8_permissions_are_checked_before_key_parsing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.p8");
        std::fs::write(&path, "not a key").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(ApnsSender::new(config(path.clone()))
            .map(drop)
            .unwrap_err()
            .contains("0600"));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(ApnsSender::new(config(path.clone()))
            .map(drop)
            .unwrap_err()
            .contains("PKCS#8"));
        let generated =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
                .unwrap();
        std::fs::write(
            &path,
            format!(
                "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
                STANDARD.encode(generated.as_ref())
            ),
        )
        .unwrap();
        let sender = ApnsSender::new(config(path)).unwrap();
        assert_eq!(sender.tls.alpn_protocols, vec![b"h2".to_vec()]);
        assert!(sender.provider_token(10000).is_ok());
    }
}
