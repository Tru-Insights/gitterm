//! The local app's round-2 task-host stream, shared by desktop and loopback tests.
use super::{
    client::{RemoteAgentBackend, RemoteAgentClientError},
    protocol::v6 as wire,
};
use std::path::PathBuf;
use tokio::sync::mpsc;

/// The agent keeps its remote bind and adds this loopback listener for its app.
/// Resolve it without ever forwarding the agent's own token to a remote address.
pub fn local_address(bind: std::net::SocketAddr) -> std::net::SocketAddr {
    if bind.ip().is_loopback() {
        bind
    } else if bind.is_ipv6() && bind.ip().is_unspecified() {
        // The wildcard listener need not accept IPv4-mapped connections.
        (std::net::Ipv6Addr::LOCALHOST, bind.port()).into()
    } else {
        ([127, 0, 0, 1], bind.port()).into()
    }
}

#[derive(Clone)]
pub struct Hello {
    pub task_mcp_url: String,
    pub task_mcp_token: String,
    pub browser_mcp_url: String,
    pub browser_mcp_token: String,
    pub app_pid: u32,
    pub app_version: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deliver {
    pub id: String,
    pub session_uid: String,
    pub prompt: String,
}
/// P3 link DTOs; pane delivery has the same idempotency contract as Deliver.
pub use wire::{acp_chat_binding::CheckoutBinding, AcpChatBinding, DeliverToPane};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneChat {
    pub session_uid: String,
    pub busy: bool,
    pub chat_session_id: Option<String>,
    pub workspace: String,
    pub cwd: PathBuf,
    pub home: PathBuf,
    pub repos: Vec<PathBuf>,
    pub remote: bool,
    pub target: Option<crate::session::Target>,
    pub workspace_uid: u64,
    /// Task-tool label (folder name once read, else title).
    pub label: String,
    /// The app shows this pane as active.
    pub active: bool,
}
/// Full replacement snapshot of app-owned panes, sent only after Ready.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneChats {
    pub chats: Vec<PaneChat>,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PaneDeliveryResult {
    pub id: String,
    /// delivered | held | failed, with P2's terminal/nonterminal semantics.
    pub status: String,
    pub detail: String,
}
impl From<PaneChats> for wire::PaneChats {
    fn from(value: PaneChats) -> Self {
        Self {
            chats: value
                .chats
                .into_iter()
                .map(|chat| wire::PaneChat {
                    session_uid: chat.session_uid,
                    busy: chat.busy,
                    chat_session_id: chat.chat_session_id,
                    workspace: chat.workspace,
                    cwd: chat.cwd.to_string_lossy().into_owned(),
                    home: chat.home.to_string_lossy().into_owned(),
                    repos: chat
                        .repos
                        .iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect(),
                    remote: chat.remote,
                    target: chat.target.map(|target| wire::PaneChatTarget {
                        tab_id: target.tab_id as u64,
                        workspace_uid: chat.workspace_uid,
                        task_id: target.task_id,
                        task_session_id: target.task_session_id,
                    }),
                    label: chat.label,
                    active: chat.active,
                })
                .collect(),
        }
    }
}
impl From<PaneDeliveryResult> for wire::PaneDeliveryResult {
    fn from(value: PaneDeliveryResult) -> Self {
        Self {
            id: value.id,
            status: value.status,
            detail: value.detail,
        }
    }
}

pub const BROWSER_PUSH_CAPABILITY: &str = "task_host_browser_push_v1";
pub const BROWSER_PUSH_VERSION: &str = "1";

/// Round-2 app-to-agent messages. Hello is supplied to `connect`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Ready,
    Ack { session_uid: String },
    Reject { session_uid: String, reason: String },
    Deliver(Deliver),
    PaneChats(PaneChats),
    PaneDeliveryResult(PaneDeliveryResult),
}
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// Terminal transport outcome, queued once before the event stream closes.
    Disconnected {
        reason: String,
    },
    ReplayDone {
        task_host_error: String,
        link_generation: String,
    },
    TaskRecoveryNotice(String),
    TaskHostErrorChanged(String),
    BrowserPushSupported,
    BrowserRevision(u64),
    /// Older agents carry the browser caller generation in the retired event.
    LegacyLinkGeneration(String),
    DeliverToPane(DeliverToPane),
    Registered {
        session_uid: String,
        agent_chat_id: String,
        claude_session_id: Option<String>,
        workspace: String,
        cwd: PathBuf,
        acp_binding: Option<AcpChatBinding>,
    },
    Unregistered {
        session_uid: String,
    },
    Closed {
        session_uid: String,
    },
    State {
        session_uid: String,
        busy: bool,
        turn_ended: bool,
        rate_limit_json: Option<String>,
        acp_awaiting_input: Option<bool>,
        acp_attention: Option<crate::attention::AttentionReason>,
    },
    DeliveryResult {
        id: String,
        status: String,
        detail: String,
    },
}

/// The pump belongs to the caller's runtime until either public half closes.
pub struct Connection {
    pub commands: mpsc::UnboundedSender<Command>,
    pub events: mpsc::UnboundedReceiver<Event>,
    pub completed: tokio::task::JoinHandle<()>,
}

pub async fn connect(
    backend: &RemoteAgentBackend,
    hello: Hello,
) -> Result<Connection, RemoteAgentClientError> {
    connect_with_browser_updates(backend, hello, false).await
}

pub async fn connect_with_browser_updates(
    backend: &RemoteAgentBackend,
    hello: Hello,
    browser_updates: bool,
) -> Result<Connection, RemoteAgentClientError> {
    // Validate before credential resolution or forwarding the app's MCP tokens.
    let endpoint = url::Url::parse(&backend.config().endpoint)
        .map_err(|_| RemoteAgentClientError::new("invalid local agent endpoint"))?;
    let local = endpoint
        .host_str()
        .and_then(|host| {
            host.trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .ok()
        })
        .is_some_and(|ip| ip.is_loopback());
    if endpoint.scheme() != "http"
        || !local
        || endpoint
            .port_or_known_default()
            .is_none_or(|port| port == 0)
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.path() != "/"
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
    {
        return Err(RemoteAgentClientError::new(
            "task-host link requires a loopback HTTP socket",
        ));
    }
    let handshake = backend.handshake().await?;
    if handshake.protocol_version != super::client::PROTOCOL_VERSION
        || !handshake.capabilities.iter().any(|cap| cap == "local_host")
    {
        return Err(RemoteAgentClientError::new(
            "local agent does not support task hosting",
        ));
    }
    let (outbound, input) = mpsc::unbounded_channel();
    outbound
        .send(wire::TaskHostRequest {
            message: Some(wire::task_host_request::Message::Hello(
                wire::TaskHostHello {
                    task_mcp_url: hello.task_mcp_url,
                    task_mcp_token: hello.task_mcp_token,
                    browser_mcp_url: hello.browser_mcp_url,
                    browser_mcp_token: hello.browser_mcp_token,
                    app_pid: hello.app_pid,
                    app_version: hello.app_version,
                },
            )),
        })
        .expect("new stream");
    let mut stream = backend
        .task_host_link_with_browser_updates(input, browser_updates)
        .await?;
    let (commands, mut command_rx) = mpsc::unbounded_channel();
    let (events, event_rx) = mpsc::unbounded_channel();
    if browser_updates
        && handshake
            .capabilities
            .iter()
            .any(|cap| cap == BROWSER_PUSH_CAPABILITY)
    {
        let _ = events.send(Event::BrowserPushSupported);
    }
    let completed = tokio::spawn(async move {
        let reason = loop {
            tokio::select! {
                _ = events.closed() => return,
                command = command_rx.recv() => {
                    let Some(command) = command else { break "command channel closed".into(); };
                    if outbound.send(encode(command)).is_err() { break "request stream closed".into(); }
                }
                event = stream.message() => {
                    match event {
                        Ok(Some(event)) => {
                            let Some(event) = decode(event) else { break "invalid agent link event".into(); };
                            if events.send(event).is_err() { return; }
                        }
                        Ok(None) => break "event stream closed".into(),
                        Err(error) => break format!("event stream error ({}): {}", error.code(), error.message()),
                    }
                }
            }
        };
        let _ = events.send(Event::Disconnected { reason });
        // Dropping the input stream and command receiver fences the app and
        // unregisters its endpoints, even when no messages are in flight.
    });
    Ok(Connection {
        commands,
        events: event_rx,
        completed,
    })
}
fn encode(command: Command) -> wire::TaskHostRequest {
    use wire::task_host_request::Message;
    let message = match command {
        Command::PaneChats(chats) => Message::PaneChats(chats.into()),
        Command::PaneDeliveryResult(result) => Message::PaneDeliveryResult(result.into()),
        Command::Ready => Message::Ready(wire::TaskHostReady {}),
        Command::Ack { session_uid } => Message::Ack(wire::TaskHostAck { session_uid }),
        Command::Reject {
            session_uid,
            reason,
        } => Message::Reject(wire::TaskHostReject {
            session_uid,
            reason,
        }),
        Command::Deliver(d) => Message::Deliver(wire::TaskHostDeliver {
            id: d.id,
            session_uid: d.session_uid,
            prompt: d.prompt,
        }),
    };
    wire::TaskHostRequest {
        message: Some(message),
    }
}
fn decode(event: wire::TaskHostEvent) -> Option<Event> {
    use wire::task_host_event::Message;
    Some(match event.message? {
        Message::DeliverToPane(delivery) => Event::DeliverToPane(delivery),
        Message::ReplayDone(m) => Event::ReplayDone {
            task_host_error: m.task_host_error,
            link_generation: m.link_generation,
        },
        Message::TaskRecoveryNotice(notice) => Event::TaskRecoveryNotice(notice),
        Message::TaskHostErrorChanged(error) => Event::TaskHostErrorChanged(error),
        Message::BrowserRevision(revision) => Event::BrowserRevision(revision),
        Message::TaskMcp(m) => Event::LegacyLinkGeneration(m.link_generation),
        Message::ChatRegistered(r) => Event::Registered {
            session_uid: r.session_uid,
            agent_chat_id: r.agent_chat_id,
            claude_session_id: r.claude_session_id,
            workspace: r.workspace,
            cwd: r.cwd.into(),
            acp_binding: r.acp_binding,
        },
        Message::ChatUnregistered(r) => Event::Unregistered {
            session_uid: r.session_uid,
        },
        Message::ChatClosed(r) => Event::Closed {
            session_uid: r.session_uid,
        },
        Message::ChatState(s) => {
            use crate::attention::AttentionReason;
            let acp_attention = match s.acp_attention() {
                wire::AcpAttention::Completed => Some(AttentionReason::CompletedUnread),
                wire::AcpAttention::Failed => Some(AttentionReason::AgentFailed),
                wire::AcpAttention::Unspecified => None,
            };
            Event::State {
                session_uid: s.session_uid,
                busy: s.busy,
                turn_ended: s.turn_ended,
                rate_limit_json: s.rate_limit_json,
                acp_awaiting_input: s.acp_awaiting_input,
                acp_attention,
            }
        }
        Message::DeliveryResult(r) => Event::DeliveryResult {
            id: r.id,
            status: r.status,
            detail: r.detail,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn requested_close_roundtrips_separately_from_unregister() {
        use prost::Message;
        let event = wire::TaskHostEvent {
            message: Some(wire::task_host_event::Message::ChatClosed(
                wire::ChatClosed {
                    session_uid: "10000000-0000-4000-8000-000000000001".into(),
                },
            )),
        };
        assert_eq!(
            decode(wire::TaskHostEvent::decode(event.encode_to_vec().as_slice()).unwrap()),
            Some(Event::Closed {
                session_uid: "10000000-0000-4000-8000-000000000001".into()
            })
        );
    }

    #[test]
    fn client_codec_discards_legacy_mcp_credentials() {
        use prost::Message;
        let event = wire::TaskHostEvent {
            message: Some(wire::task_host_event::Message::TaskMcp(wire::TaskMcp {
                url: "http://127.0.0.1:1/mcp".into(),
                token: "task-fixture".into(),
                browser_url: "http://127.0.0.1:2/mcp".into(),
                browser_token: "browser-fixture".into(),
                link_generation: "link-fixture".into(),
            })),
        };
        assert_eq!(
            decode(wire::TaskHostEvent::decode(event.encode_to_vec().as_slice()).unwrap()),
            Some(Event::LegacyLinkGeneration("link-fixture".into()))
        );
    }

    #[test]
    fn pane_link_messages_roundtrip_through_client_codec() {
        use prost::Message;
        for status in ["held", "delivered", "failed"] {
            let result = PaneDeliveryResult {
                id: "delivery-uuid".into(),
                status: status.into(),
                detail: "detail".into(),
            };
            let wire = encode(Command::PaneDeliveryResult(result.clone()));
            let decoded = wire::TaskHostRequest::decode(wire.encode_to_vec().as_slice()).unwrap();
            assert_eq!(
                decoded.message,
                Some(wire::task_host_request::Message::PaneDeliveryResult(
                    result.into()
                ))
            );
        }
        for chats in [
            vec![],
            vec![PaneChat {
                session_uid: "pane-uid".into(),
                busy: true,
                chat_session_id: Some("conversation".into()),
                workspace: "fixture".into(),
                cwd: "/fixture/repo".into(),
                home: "/fixture".into(),
                repos: vec!["/fixture/repo".into()],
                remote: false,
                target: Some(crate::session::Target {
                    tab_id: 17,
                    session_uid: "pane-uid".into(),
                    task_id: Some("task".into()),
                    task_session_id: Some("session".into()),
                }),
                workspace_uid: 23,
                label: "repo-folder".into(),
                active: true,
            }],
        ] {
            let wire = encode(Command::PaneChats(PaneChats {
                chats: chats.clone(),
            }));
            let decoded = wire::TaskHostRequest::decode(wire.encode_to_vec().as_slice()).unwrap();
            assert_eq!(
                decoded.message,
                Some(wire::task_host_request::Message::PaneChats(
                    PaneChats { chats }.into()
                ))
            );
        }
        let delivery = DeliverToPane {
            id: "delivery-uuid".into(),
            session_uid: "pane-uid".into(),
            prompt: "result\ntext".into(),
        };
        let event = wire::TaskHostEvent {
            message: Some(wire::task_host_event::Message::DeliverToPane(
                delivery.clone(),
            )),
        };
        assert_eq!(
            decode(wire::TaskHostEvent::decode(event.encode_to_vec().as_slice()).unwrap()),
            Some(Event::DeliverToPane(delivery))
        );
    }

    #[tokio::test]
    async fn task_host_link_validates_endpoint_before_resolving_credentials() {
        fn credentials(_: &str) -> Result<String, RemoteAgentClientError> {
            panic!("invalid endpoint resolved credentials");
        }
        for endpoint in [
            "http://0.0.0.0:8797",
            "http://example.org:8797",
            "http://127.0.0.1:0",
            "https://127.0.0.1:8797",
            "http://127.0.0.1:8797/other",
        ] {
            let backend = RemoteAgentBackend::new(
                super::super::client::RemoteAgentClientConfig {
                    remote_id: "fixture".into(),
                    name: "fixture".into(),
                    endpoint: endpoint.into(),
                    token_ref: "unused".into(),
                },
                credentials,
                "fixture",
            );
            assert!(
                connect(
                    &backend,
                    Hello {
                        task_mcp_url: String::new(),
                        task_mcp_token: String::new(),
                        browser_mcp_url: String::new(),
                        browser_mcp_token: String::new(),
                        app_pid: 1,
                        app_version: "fixture".into()
                    }
                )
                .await
                .is_err(),
                "{endpoint}"
            );
        }
    }
    #[test]
    fn task_host_rate_limit_json_is_not_reinterpreted() {
        let json = r#"{"observed_at":123,"info":{"utilization":0.5}}"#;
        assert_eq!(
            decode(wire::TaskHostEvent {
                message: Some(wire::task_host_event::Message::ChatState(wire::ChatState {
                    session_uid: "uid".into(),
                    busy: false,
                    turn_ended: true,
                    acp_attention: None,
                    acp_awaiting_input: None,
                    rate_limit_json: Some(json.into()),
                }))
            }),
            Some(Event::State {
                session_uid: "uid".into(),
                busy: false,
                turn_ended: true,
                acp_attention: None,
                acp_awaiting_input: None,
                rate_limit_json: Some(json.into())
            })
        );
    }
}
