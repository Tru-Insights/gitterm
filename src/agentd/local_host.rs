//! Local app link, persisted launch policy and delivery receipts.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use super::claude_chats::{ChatActivity, ChatAttachment, ClaudeChatRegistry};
use super::mcp_proxy::{validate_hello, AppLink, McpProxy};
use super::protocol::v6::{
    task_host_event, ChatRegistered, ChatState, ChatUnregistered, DeliveryResult, TaskHostDeliver,
    TaskHostEvent, TaskHostHello,
};
use crate::harness::{claude::RemoteClaudeChatStart, HarnessEvent};
use gitterm_core::chat::runtime::DeliveryOutcome;
use gitterm_core::harness::claude::{ClaudeMcpServer, ClaudeSessionConfig};
use gitterm_core::remote::phone::claude_chats::{ChatEventWatcher, ChatMetadata};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tonic::Status;

type LinkSender = mpsc::UnboundedSender<Result<TaskHostEvent, Status>>;
#[derive(Clone, Serialize, Deserialize)]
struct Record {
    chat_id: String,
    start: RemoteClaudeChatStart,
    confirmed: bool,
}
#[derive(Default)]
struct LinkState {
    sender: Option<LinkSender>,
    // IDs are an agent-lifetime delivery ledger. Never retry an uncertain write.
    deliveries: HashMap<String, (TaskHostDeliver, DeliveryResult)>,
}

pub struct LocalHost {
    chats: Weak<ClaudeChatRegistry>,
    pub proxy: McpProxy,
    app: Arc<AppLink>,
    link: Mutex<LinkState>,
    records: Mutex<HashMap<String, Record>>,
    path: PathBuf,
}

pub struct LinkGuard(Arc<LocalHost>);
impl Drop for LinkGuard {
    fn drop(&mut self) {
        self.0.link.lock().expect("task link poisoned").sender = None;
        *self.0.app.hello.lock().expect("app link poisoned") = None;
    }
}

impl LocalHost {
    pub fn new(
        chats: &Arc<ClaudeChatRegistry>,
        root: &Path,
        machine: String,
    ) -> Result<Arc<Self>, String> {
        let path = root.join("chats.json");
        let records: Vec<Record> = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
                format!(
                    "read registry {}: invalid JSON at {}:{}",
                    path.display(),
                    e.line(),
                    e.column()
                )
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("read registry {}: {e}", path.display())),
        };
        let app = Arc::new(AppLink::default());
        let proxy = McpProxy::start(machine, app.clone())?;
        let host = Arc::new(Self {
            chats: Arc::downgrade(chats),
            proxy,
            app,
            link: Mutex::default(),
            records: Mutex::default(),
            path,
        });
        for record in records {
            super::server::validate_claude_session_id(&record.chat_id)
                .map_err(|e| e.message().to_owned())?;
            validate_start(&record.start, true).map_err(|e| e.message().to_owned())?;
            if !record.start.persist || record.start.resume.is_none() {
                return Err("registry contains a non-resumable chat".into());
            }
            let config = host
                .config(&record.start)
                .map_err(|e| e.message().to_owned())?;
            chats.restore_lazy(record.chat_id.clone(), config, metadata(&record.start))?;
            host.records
                .lock()
                .expect("registry poisoned")
                .insert(record.chat_id.clone(), record);
        }
        host.save()?;
        Ok(host)
    }

    // Preserve the gRPC status code for the RPC boundary.
    #[allow(clippy::result_large_err)]
    pub fn config(&self, start: &RemoteClaudeChatStart) -> Result<ClaudeSessionConfig, Status> {
        let cwd = super::server::canonical_dir(&start.cwd, "cwd")?;
        let mut config = start.clone().into_config(cwd);
        if start.gitterm_tools {
            let caller: String =
                url::form_urlencoded::byte_serialize(start.session_uid.as_bytes()).collect();
            config.mcp_servers.push(ClaudeMcpServer {
                config: serde_json::json!({"mcpServers":{
                    "gitterm_tasks":{"type":"http","url":format!("{}/tasks/mcp?caller={caller}",self.proxy.endpoint),"headers":{"Authorization":"Bearer ${GITTERM_V6_AGENT_MCP_TOKEN}"}},
                    "gitterm_browser":{"type":"http","url":format!("{}/browser/mcp?caller={caller}",self.proxy.endpoint),"headers":{"Authorization":"Bearer ${GITTERM_V6_AGENT_MCP_TOKEN}"}}
                }}),
                allowed_tools: start.allowed_tools.clone(),
                env: vec![("GITTERM_V6_AGENT_MCP_TOKEN".into(), self.proxy.token.clone())],
                public_env: Vec::new(),
            });
        }
        Ok(config)
    }

    // Preserve the gRPC status code for the RPC boundary.
    #[allow(clippy::result_large_err)]
    pub fn start(
        &self,
        start: RemoteClaudeChatStart,
        after: Option<u64>,
    ) -> Result<ChatAttachment, Status> {
        let chats = self
            .chats
            .upgrade()
            .ok_or_else(|| Status::unavailable("agent shutting down"))?;
        self.restore_by_resume(start.resume.as_deref())?;
        // A fast resumed process may report Ready on another runtime thread.
        // Reserve its record before the event watcher can observe that report.
        let mut records = self.records.lock().expect("registry poisoned");
        let attachment = chats
            .start_local(self.config(&start)?, metadata(&start), after)
            .map_err(Status::already_exists)?;
        let chat_id = attachment.opened.chat_id.clone();
        records.entry(chat_id.clone()).or_insert(Record {
            chat_id: chat_id.clone(),
            start,
            confirmed: false,
        });
        drop(records);
        self.registered(&chat_id);
        Ok(attachment)
    }

    // Preserve the gRPC status code for the RPC boundary.
    #[allow(clippy::result_large_err)]
    pub fn restore_missing(&self, chat_id: &str) -> Result<(), Status> {
        let chats = self
            .chats
            .upgrade()
            .ok_or_else(|| Status::unavailable("agent shutting down"))?;
        if chats.get(chat_id).is_some() {
            return Ok(());
        }
        let record = self
            .records
            .lock()
            .expect("registry poisoned")
            .get(chat_id)
            .cloned();
        if let Some(record) = record {
            if record.start.persist && record.start.resume.is_some() {
                chats
                    .restore_lazy(
                        record.chat_id,
                        self.config(&record.start)?,
                        metadata(&record.start),
                    )
                    .map_err(Status::internal)?;
            }
        }
        Ok(())
    }
    // Preserve the gRPC status code for the RPC boundary.
    #[allow(clippy::result_large_err)]
    pub fn restore_by_resume(&self, resume: Option<&str>) -> Result<(), Status> {
        let Some(resume) = resume else {
            return Ok(());
        };
        let id = self
            .records
            .lock()
            .expect("registry poisoned")
            .values()
            .find(|r| r.start.resume.as_deref() == Some(resume))
            .map(|r| r.chat_id.clone());
        if let Some(id) = id {
            self.restore_missing(&id)?;
        }
        Ok(())
    }

    // Preserve the gRPC status code for the RPC boundary.
    #[allow(clippy::result_large_err)]
    pub fn register(
        self: &Arc<Self>,
        hello: TaskHostHello,
        sender: LinkSender,
    ) -> Result<LinkGuard, Status> {
        validate_hello(&hello)?;
        let mut link = self.link.lock().expect("task link poisoned");
        if link.sender.is_some() {
            return Err(Status::already_exists("another GitTerm app is linked"));
        }
        *self.app.hello.lock().expect("app link poisoned") = Some(hello);
        link.sender = Some(sender);
        drop(link);
        Ok(LinkGuard(self.clone()))
    }
    pub fn snapshot(&self) {
        let ids: Vec<_> = self
            .records
            .lock()
            .expect("registry poisoned")
            .keys()
            .cloned()
            .collect();
        for id in ids {
            self.registered(&id);
        }
        let results: Vec<_> = self
            .link
            .lock()
            .expect("task link poisoned")
            .deliveries
            .values()
            .map(|(_, result)| result.clone())
            .collect();
        for result in results {
            self.emit(task_host_event::Message::DeliveryResult(result));
        }
    }
    fn emit(&self, message: task_host_event::Message) {
        let sender = self.link.lock().expect("task link poisoned").sender.clone();
        if let Some(sender) = sender {
            let _ = sender.send(Ok(TaskHostEvent {
                message: Some(message),
            }));
        }
    }
    fn registered(&self, chat_id: &str) {
        let Some(info) = self
            .chats
            .upgrade()
            .and_then(|chats| chats.get(chat_id))
            .and_then(|chat| chat.info())
        else {
            return;
        };
        if info.session_uid.is_empty() {
            return;
        }
        self.emit(task_host_event::Message::ChatRegistered(ChatRegistered {
            session_uid: info.session_uid.clone(),
            chat_session_id: info.claude_session_id.unwrap_or_default(),
            workspace: info.workspace,
            cwd: info.cwd,
        }));
        self.emit(task_host_event::Message::ChatState(ChatState {
            session_uid: info.session_uid,
            busy: info.activity != ChatActivity::Idle,
            turn_ended: false,
        }));
    }
    // Preserve the gRPC status code for the RPC boundary.
    #[allow(clippy::result_large_err)]
    pub fn deliver(self: &Arc<Self>, request: TaskHostDeliver) -> Result<(), Status> {
        if request.id.is_empty() || request.session_uid.is_empty() || request.prompt.is_empty() {
            return Err(Status::invalid_argument(
                "Deliver requires id, session_uid and prompt",
            ));
        }
        let mut link = self.link.lock().expect("task link poisoned");
        if let Some((original, result)) = link.deliveries.get(&request.id) {
            if original != &request {
                return Err(Status::invalid_argument(
                    "delivery id was reused with different contents",
                ));
            }
            let result = result.clone();
            drop(link);
            self.emit(task_host_event::Message::DeliveryResult(result));
            return Ok(());
        }
        // Fail closed if an app exhausts the ledger; dropping old IDs permits duplicate writes.
        if link.deliveries.len() >= 4096 {
            return Err(Status::resource_exhausted(
                "agent delivery ledger is full; reconnecting will not retry writes",
            ));
        }
        let held = DeliveryResult {
            id: request.id.clone(),
            status: "held".into(),
            detail: "awaiting chat admission or write receipt".into(),
        };
        link.deliveries
            .insert(request.id.clone(), (request.clone(), held));
        drop(link);
        let host = self.clone();
        tokio::spawn(async move {
            let result = host.deliver_inner(&request).await;
            host.link
                .lock()
                .expect("task link poisoned")
                .deliveries
                .get_mut(&request.id)
                .expect("delivery ledger entry")
                .1 = result.clone();
            host.emit(task_host_event::Message::DeliveryResult(result));
        });
        Ok(())
    }
    async fn deliver_inner(&self, request: &TaskHostDeliver) -> DeliveryResult {
        let failure = |detail: String| DeliveryResult {
            id: request.id.clone(),
            status: "failed".into(),
            detail,
        };
        let Some(chats) = self.chats.upgrade() else {
            return failure("agent shutting down".into());
        };
        let id = self
            .records
            .lock()
            .expect("registry poisoned")
            .values()
            .find(|r| r.start.session_uid == request.session_uid)
            .map(|r| r.chat_id.clone());
        let Some(id) = id else {
            return failure("unknown agent chat session_uid".into());
        };
        if let Err(e) = self.restore_missing(&id) {
            return failure(e.message().into());
        }
        let Some(chat) = chats.get(&id) else {
            return failure("chat is not running".into());
        };
        let (held, receipt) = chat.deliver(crate::harness::UserPrompt {
            text: request.prompt.clone(),
            images: vec![],
            id: Some(request.id.clone()),
        });
        if held {
            self.emit(task_host_event::Message::DeliveryResult(DeliveryResult {
                id: request.id.clone(),
                status: "held".into(),
                detail: "chat is busy; waiting for turn end".into(),
            }));
        }
        match receipt.await {
            Ok(DeliveryOutcome::Written) => DeliveryResult {
                id: request.id.clone(),
                status: "delivered".into(),
                detail: String::new(),
            },
            Ok(DeliveryOutcome::Rejected(error)) => failure(error),
            Ok(DeliveryOutcome::Uncertain(error)) => failure(format!(
                "write uncertain; do not retry automatically: {error}"
            )),
            Err(_) => failure("write receipt lost; do not retry automatically".into()),
        }
    }
    fn save(&self) -> Result<(), String> {
        let records = self.records.lock().expect("registry poisoned");
        self.write_records(&records)
    }
    fn write_records(&self, records: &HashMap<String, Record>) -> Result<(), String> {
        let rows: Vec<_> = records
            .values()
            .filter(|r| r.start.persist && r.confirmed && r.start.resume.is_some())
            .collect();
        let bytes =
            serde_json::to_vec_pretty(&rows).map_err(|e| format!("encode chat registry: {e}"))?;
        atomic_write(&self.path, &bytes)
    }
}
fn metadata(start: &RemoteClaudeChatStart) -> ChatMetadata {
    ChatMetadata {
        workspace: start.workspace.clone(),
        session_uid: start.session_uid.clone(),
        persist: start.persist,
    }
}
impl ChatEventWatcher for LocalHost {
    fn observe(&self, chat_id: &str, event: &HarnessEvent) {
        let mut rows = self.records.lock().expect("registry poisoned");
        let Some(record) = rows.get_mut(chat_id) else {
            return;
        };
        let mut changed = false;
        match event {
            HarnessEvent::Ready {
                session_id: Some(id),
                ..
            }
            | HarnessEvent::TurnStarted {
                session_id: Some(id),
                ..
            } => {
                record.start.resume = Some(id.clone());
                record.confirmed = true;
                changed = true;
            }
            HarnessEvent::ModelChanged(model) => {
                record.start.model = Some(model.clone());
                changed = true;
            }
            HarnessEvent::PermissionModeChanged(mode) => {
                record.start.permission_mode = mode.clone();
                changed = true;
            }
            HarnessEvent::EffortChanged { effort, .. } => {
                record.start.effort = effort.clone();
                changed = true;
            }
            _ => {}
        }
        let uid = record.start.session_uid.clone();
        if matches!(event, HarnessEvent::ProcessExited { .. }) && !record.start.persist {
            rows.remove(chat_id);
        }
        let write_error = if changed {
            self.write_records(&rows).err()
        } else {
            None
        };
        drop(rows);
        if let Some(error) = write_error {
            eprintln!("[agent] {error}");
            if let Some(chat) = self.chats.upgrade().and_then(|chats| chats.get(chat_id)) {
                chat.ingest(&HarnessEvent::Error(error));
            }
        }
        if matches!(
            event,
            HarnessEvent::Ready { .. } | HarnessEvent::TurnStarted { .. }
        ) {
            self.registered(chat_id);
        }
        if matches!(
            event,
            HarnessEvent::TurnStarted { .. }
                | HarnessEvent::UserMessageEcho { .. }
                | HarnessEvent::TurnCompleted { .. }
                | HarnessEvent::RuntimeRequest { .. }
                | HarnessEvent::RuntimeRequestResolved { .. }
        ) {
            let busy = self
                .chats
                .upgrade()
                .and_then(|chats| chats.get(chat_id))
                .and_then(|chat| chat.info())
                .is_some_and(|info| info.activity != ChatActivity::Idle);
            self.emit(task_host_event::Message::ChatState(ChatState {
                session_uid: uid.clone(),
                busy,
                turn_ended: matches!(event, HarnessEvent::TurnCompleted { .. }),
            }));
        }
        if matches!(event, HarnessEvent::ProcessExited { .. }) {
            self.emit(task_host_event::Message::ChatUnregistered(
                ChatUnregistered { session_uid: uid },
            ));
        }
    }
    fn stopping(&self, chat_id: &str) -> Result<(), String> {
        let mut rows = self.records.lock().expect("registry poisoned");
        let Some(record) = rows.remove(chat_id) else {
            return Ok(());
        };
        if let Err(error) = self.write_records(&rows) {
            rows.insert(chat_id.into(), record);
            return Err(error);
        }
        drop(rows);
        self.emit(task_host_event::Message::ChatUnregistered(
            ChatUnregistered {
                session_uid: record.start.session_uid,
            },
        ));
        Ok(())
    }
}

#[allow(clippy::result_large_err)]
pub fn validate_start(start: &RemoteClaudeChatStart, local: bool) -> Result<(), Status> {
    if (start.gitterm_tools || start.persist) && !local {
        return Err(Status::permission_denied(
            "gitterm_tools and persist require loopback plus the agent's own token file",
        ));
    }
    if (start.gitterm_tools || start.persist)
        && (start.session_uid.is_empty() || start.workspace.is_empty())
    {
        return Err(Status::invalid_argument(
            "local host chat requires workspace and session_uid",
        ));
    }
    if start.session_uid.len() > 256 {
        return Err(Status::invalid_argument("session_uid is too long"));
    }
    if start.permission_mode.trim().is_empty() {
        return Err(Status::invalid_argument(
            "permission_mode must not be empty",
        ));
    }
    if let Some(id) = &start.resume {
        super::server::validate_claude_session_id(id)?;
    }
    Ok(())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)?;
        Ok::<_, std::io::Error>(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(|e| format!("write chat registry {}: {e}", path.display()))
}

pub fn own_token(root: &Path) -> Result<String, String> {
    std::fs::create_dir_all(root)
        .map_err(|e| format!("create agent root {}: {e}", root.display()))?;
    let path = root.join("token");
    match std::fs::symlink_metadata(&path) {
        Ok(meta) => {
            if !meta.is_file() {
                return Err("agent token is not a regular file".into());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                if meta.uid() != unsafe { libc::geteuid() }
                    || meta.permissions().mode() & 0o077 != 0
                {
                    return Err("agent token must be owned by this user and private (0600)".into());
                }
            }
            let token =
                std::fs::read_to_string(&path).map_err(|e| format!("read agent token: {e}"))?;
            if token.trim().is_empty() {
                return Err("agent token file is empty".into());
            }
            Ok(token.trim().into())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            use std::io::Write;
            let token = format!(
                "{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            );
            let mut options = std::fs::OpenOptions::new();
            options.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options
                .open(path)
                .map_err(|e| format!("create agent token: {e}"))?;
            file.write_all(token.as_bytes())
                .and_then(|_| file.sync_all())
                .map_err(|e| format!("write agent token: {e}"))?;
            Ok(token)
        }
        Err(e) => Err(format!("inspect agent token: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::HarnessCommand;
    use gitterm_core::chat::runtime::{CommandCorrelation, RuntimeEvent};
    use gitterm_core::remote::phone::claude_chats::{ChatLimits, ChatProcess, ChatSpawner};
    use serde_json::json;
    use std::time::{Duration, SystemTime};

    #[derive(Default)]
    struct Spawned {
        configs: Vec<ClaudeSessionConfig>,
        commands: Vec<HarnessCommand>,
        events: Vec<mpsc::UnboundedSender<RuntimeEvent>>,
        outcome: Option<DeliveryOutcome>,
    }
    struct Fake {
        state: Arc<Mutex<Spawned>>,
        events: mpsc::UnboundedSender<RuntimeEvent>,
    }
    impl ChatProcess for Fake {
        fn send(&self, command: HarnessCommand) -> Result<(), String> {
            self.state.lock().unwrap().commands.push(command);
            Ok(())
        }
        fn send_answer(
            &self,
            command: HarnessCommand,
            correlation: CommandCorrelation,
        ) -> Result<(), String> {
            self.send(command)?;
            self.events
                .send(RuntimeEvent::CommandOutcome {
                    correlation,
                    outcome: self
                        .state
                        .lock()
                        .unwrap()
                        .outcome
                        .clone()
                        .unwrap_or(DeliveryOutcome::Written),
                })
                .map_err(|e| e.to_string())
        }
    }
    fn registry(state: &Arc<Mutex<Spawned>>) -> Arc<ClaudeChatRegistry> {
        let state = state.clone();
        let spawner: ChatSpawner = Arc::new(move |config| {
            let (tx, rx) = mpsc::unbounded_channel();
            {
                let mut state = state.lock().unwrap();
                state.configs.push(config);
                state.events.push(tx.clone());
            }
            (
                Box::new(Fake {
                    state: state.clone(),
                    events: tx,
                }),
                rx,
            )
        });
        ClaudeChatRegistry::with_parts(
            ChatLimits {
                idle_timeout: Duration::ZERO,
                ..Default::default()
            },
            spawner,
            Arc::new(SystemTime::now),
        )
    }
    fn start(root: &Path) -> RemoteClaudeChatStart {
        serde_json::from_value(json!({"cwd":root,"workspace":"fixture","session_uid":"session/uid","gitterm_tools":true,"persist":true,"allowed_tools":["mcp__gitterm_tasks__task_get"],"permission_mode":"default","chrome":false})).unwrap()
    }
    fn hello() -> TaskHostHello {
        TaskHostHello {
            task_mcp_url: "http://127.0.0.1:1/mcp".into(),
            task_mcp_token: "tasks".into(),
            browser_mcp_url: "http://127.0.0.1:2/mcp".into(),
            browser_mcp_token: "browser".into(),
            ..Default::default()
        }
    }
    async fn settle() {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }
    fn event(state: &Arc<Mutex<Spawned>>, event: HarnessEvent) {
        state
            .lock()
            .unwrap()
            .events
            .last()
            .unwrap()
            .send(RuntimeEvent::Harness(event))
            .unwrap();
    }
    fn turn_end() -> HarnessEvent {
        HarnessEvent::TurnCompleted {
            status: gitterm_core::chat::types::TurnStatus::Completed,
            usage: json!({}),
            cost_usd: None,
            rate_limit: None,
        }
    }

    #[tokio::test]
    async fn local_start_uses_proxy_env_allowlist_and_remote_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        let start = start(root.path());
        assert_eq!(
            validate_start(&start, false).unwrap_err().code(),
            tonic::Code::PermissionDenied
        );
        assert!(validate_start(&start, true).is_ok());
        let config = host.config(&start).unwrap();
        let args = config.args().join(" ");
        assert!(args.contains(&host.proxy.endpoint));
        assert!(args.contains("caller=session%2Fuid"));
        assert!(args.contains("--allowedTools=mcp__gitterm_tasks__task_get"));
        assert!(args.contains("${GITTERM_V6_AGENT_MCP_TOKEN}"));
        assert!(!args.contains(&host.proxy.token));
        let environment = gitterm_core::harness::local_launch::child_environment(
            Vec::new(),
            "/usr/bin".into(),
            &config.mcp_servers,
        );
        assert!(environment
            .iter()
            .any(|(key, value)| key == "GITTERM_V6_AGENT_MCP_TOKEN"
                && value == host.proxy.token.as_str()));
        assert!(!args.contains("backend-secret"));
    }

    #[tokio::test]
    async fn link_refuses_second_hello_holds_delivery_until_turn_end_and_deduplicates() {
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        chats.add_watcher(host.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let guard = host.register(hello(), tx.clone()).unwrap();
        assert_eq!(
            host.register(hello(), tx).err().unwrap().message(),
            "another GitTerm app is linked"
        );
        let attachment = host.start(start(root.path()), None).unwrap();
        event(
            &state,
            HarnessEvent::TurnStarted {
                session_id: Some("claude-id".into()),
                model: None,
            },
        );
        settle().await;
        let request = TaskHostDeliver {
            id: "delivery-one".into(),
            session_uid: "session/uid".into(),
            prompt: "worker result".into(),
        };
        host.deliver(request.clone()).unwrap();
        settle().await;
        assert!(state.lock().unwrap().commands.is_empty());
        assert!(std::iter::from_fn(|| rx.try_recv().ok()).any(|event| matches!(event.unwrap().message, Some(task_host_event::Message::DeliveryResult(result)) if result.status == "held")));
        event(&state, turn_end());
        let delivered = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let message = rx.recv().await.unwrap().unwrap().message.unwrap();
                if let task_host_event::Message::DeliveryResult(result) = message {
                    if result.status != "held" {
                        break result;
                    }
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(delivered.status, "delivered");
        assert_eq!(state.lock().unwrap().commands.len(), 1);
        host.deliver(request).unwrap();
        settle().await;
        assert_eq!(state.lock().unwrap().commands.len(), 1);
        drop(guard);
        assert!(host.register(hello(), mpsc::unbounded_channel().0).is_ok());
        drop(attachment);
    }

    #[tokio::test]
    async fn registry_reloads_lazily_preserves_tools_is_not_reaped_and_stop_removes() {
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        chats.add_watcher(host.clone());
        let attachment = host.start(start(root.path()), None).unwrap();
        let id = attachment.opened.chat_id.clone();
        assert_eq!(
            std::fs::read_to_string(root.path().join("chats.json")).unwrap(),
            "[]"
        );
        event(
            &state,
            HarnessEvent::TurnStarted {
                session_id: Some("claude-session".into()),
                model: None,
            },
        );
        settle().await;
        event(&state, turn_end());
        settle().await;
        drop(attachment);
        assert!(chats.reap_idle().is_empty());
        let saved = std::fs::read_to_string(root.path().join("chats.json")).unwrap();
        assert!(saved.contains("claude-session") && saved.contains("mcp__gitterm_tasks__task_get"));
        assert!(!saved.contains(&host.proxy.token));
        // A new registry/host models the agent restarting, with a fresh proxy token.
        let restarted_state = Arc::new(Mutex::new(Spawned::default()));
        let restarted_chats = registry(&restarted_state);
        let restarted_host =
            LocalHost::new(&restarted_chats, root.path(), "fixture".into()).unwrap();
        restarted_chats.add_watcher(restarted_host.clone());
        assert!(restarted_state.lock().unwrap().configs.is_empty());
        assert_eq!(restarted_chats.list()[0].workspace, "fixture");
        assert!(restarted_chats.reap_idle().is_empty());
        let attached = restarted_chats.attach(&id, None).unwrap();
        let config = restarted_state.lock().unwrap().configs[0].clone();
        assert!(config.args().contains(&"--resume=claude-session".into()));
        assert_eq!(
            config.mcp_servers[0].allowed_tools,
            ["mcp__gitterm_tasks__task_get"]
        );
        assert_ne!(host.proxy.token, restarted_host.proxy.token);
        attached.chat.send(HarnessCommand::Shutdown).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join("chats.json")).unwrap(),
            "[]"
        );
        let third = registry(&Arc::new(Mutex::new(Spawned::default())));
        LocalHost::new(&third, root.path(), "fixture".into()).unwrap();
        assert!(third.list().is_empty());
    }

    #[tokio::test]
    async fn admission_gap_holds_and_uncertain_writes_are_not_retried() {
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        chats.add_watcher(host.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _guard = host.register(hello(), tx).unwrap();
        let attachment = host.start(start(root.path()), None).unwrap();
        attachment
            .chat
            .send(HarnessCommand::SendUserMessage("first prompt".into()))
            .unwrap();
        state.lock().unwrap().outcome =
            Some(DeliveryOutcome::Uncertain("partial stdin write".into()));
        let request = TaskHostDeliver {
            id: "uncertain-id".into(),
            session_uid: "session/uid".into(),
            prompt: "result".into(),
        };
        host.deliver(request.clone()).unwrap();
        settle().await;
        assert_eq!(
            state.lock().unwrap().commands.len(),
            1,
            "no result admitted before TurnStarted"
        );
        event(&state, turn_end());
        let result = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(task_host_event::Message::DeliveryResult(result)) =
                    rx.recv().await.unwrap().unwrap().message
                {
                    if result.status == "failed" {
                        break result;
                    }
                }
            }
        })
        .await
        .unwrap();
        assert!(result.detail.contains("uncertain"));
        host.deliver(request).unwrap();
        settle().await;
        assert_eq!(
            state.lock().unwrap().commands.len(),
            2,
            "uncertain writes must not be duplicated"
        );
    }

    #[tokio::test]
    async fn exited_nonpersistent_chats_release_their_caller_identity() {
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        chats.add_watcher(host.clone());
        let mut options = start(root.path());
        options.persist = false;
        let first = host.start(options.clone(), None).unwrap();
        event(&state, HarnessEvent::ProcessExited { code: Some(0) });
        settle().await;
        assert!(!host
            .records
            .lock()
            .unwrap()
            .contains_key(&first.opened.chat_id));
        let second = host.start(options, None).unwrap();
        assert_ne!(first.opened.chat_id, second.opened.chat_id);
        assert_eq!(host.records.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn malformed_registry_is_reported_and_never_overwritten() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chats.json");
        std::fs::write(&path, "malformed registry").unwrap();
        let chats = registry(&Arc::new(Mutex::new(Spawned::default())));
        assert!(LocalHost::new(&chats, root.path(), "fixture".into())
            .err()
            .unwrap()
            .contains("invalid JSON"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "malformed registry");
    }

    #[test]
    fn token_is_private_and_stable() {
        let root = tempfile::tempdir().unwrap();
        let first = own_token(root.path()).unwrap();
        assert_eq!(own_token(root.path()).unwrap(), first);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(root.path().join("token"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }
}
