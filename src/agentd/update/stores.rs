//! The self-check opens the candidate's store formats without starting their
//! owners. Its ephemeral loopback listener only serves Handshake.

use std::{
    collections::BTreeSet,
    fs,
    future::ready,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    sync::Arc,
    task::{Context as TaskContext, Poll},
};

use anyhow::{bail, Context, Result};
use gitterm_core::{loopback::ListenerBind, stage4 as contract, tasks::TaskStore};
use tonic::{
    body::BoxBody,
    codegen::{http, BoxFuture, Service},
    server::{Grpc, NamedService, UnaryService},
    transport::Server,
    Request, Response, Status,
};

use crate::agentd::{
    config::AGENT_VERSION,
    protocol::v6::{HandshakeRequest, HandshakeResponse},
    server::{is_authorized_metadata, PROTOCOL_VERSION},
    stage4::{
        host_settings::{self, HOST_SETTINGS_FILE},
        import_d, import_p, presentation,
        receipt::{self, HandoffReceipt, ReceiptState},
    },
    state_handoff::open_regular,
    task_store_handoff, workspace_catalog,
};

use super::receipt::read_json;

const TASKS: &str = "task-store:1";
const CATALOG: &str = "workspace-catalog:1";
const HANDOFF_PREFIX: &str = "handoff:";
pub(super) const SUPPORT_PREFIX: &str = "store-support:";

pub fn store_support() -> BTreeSet<String> {
    [TASKS.to_owned(), CATALOG.to_owned(), handoff("rfl")]
        .into_iter()
        .chain(
            contract::CLIENT_STORES
                .iter()
                .filter(|name| **name != contract::STAGE9_CLIENT)
                .map(|name| handoff(name)),
        )
        .collect()
}

fn handoff(name: &str) -> String {
    format!("{HANDOFF_PREFIX}{name}:1")
}

pub(super) fn required_store_support(root: &Path) -> Result<BTreeSet<String>> {
    let mut required = BTreeSet::new();
    if task_store_handoff::check_update_receipt(root)? {
        required.insert(TASKS.into());
    }
    if workspace_catalog::disk::check_update_catalog(root)? {
        required.insert(CATALOG.into());
    }
    for name in contract::read_floor(root).map_err(anyhow::Error::msg)? {
        required.insert(handoff(&name));
    }
    for entry in fs::read_dir(root).with_context(|| format!("open stores in {}", root.display()))? {
        let entry = entry?;
        let filename = entry.file_name();
        let Some(name) = filename
            .to_str()
            .and_then(|name| name.strip_prefix("stage4-receipt-"))
            .and_then(|name| name.strip_suffix(".json"))
        else {
            continue;
        };
        let saved: HandoffReceipt =
            read_json(&receipt::receipt_path(root, name))?.context("store receipt disappeared")?;
        if saved.handoff != name {
            bail!("{} names another store", entry.path().display());
        }
        if saved.state == ReceiptState::Active {
            required.insert(handoff(name));
        }
    }
    Ok(required)
}

pub(in crate::agentd) fn check_read_only(root: &Path) -> Result<BTreeSet<String>> {
    let required = required_store_support(root)?;
    let missing: Vec<_> = required.difference(&store_support()).cloned().collect();
    if !missing.is_empty() {
        bail!("this agent cannot open stores: {}", missing.join(", "));
    }

    let tasks = TaskStore::path_for_config_root(root);
    if required.contains(TASKS) {
        open_regular(&tasks)
            .with_context(|| format!("open active task store {}", tasks.display()))?;
    }
    TaskStore::load_read_only(tasks).map_err(|error| anyhow::anyhow!("{error}"))?;

    for (name, directory) in [
        ("p", import_p::STORE_DIR),
        ("n", "connections"),
        ("v", "review-marks"),
    ] {
        if required.contains(&handoff(name)) {
            let path = root.join(directory);
            fs::read_dir(&path).with_context(|| format!("open active store {}", path.display()))?;
        }
    }
    if required.contains(&handoff("d")) {
        host_settings::check_update_store(
            &root.join(import_d::STORE_DIR).join(HOST_SETTINGS_FILE),
        )?;
    }
    if required.contains(&handoff("p")) {
        let seed = root.join(import_p::STORE_DIR).join(import_p::CATALOG_TABS);
        read_json::<serde_json::Value>(&seed)?;
        let devices = root.join(presentation::DEVICES_DIR);
        if devices.try_exists()? {
            fs::read_dir(&devices)?;
        }
    }
    if required.contains(&handoff("n")) {
        super::super::stage4::check_update_connections(root)?;
    }
    if required.contains(&handoff("q")) {
        super::super::stage6::pane::check_update_ledger(root)?;
    }
    super::super::stage6::check_update_stores(
        root,
        required.contains(&handoff("rfl")),
        required.contains(&handoff("b")),
    )?;
    Ok(required)
}

pub(super) fn read_selfcheck_token(path: &Path) -> Result<String> {
    let file =
        open_regular(path).with_context(|| format!("open self-check token {}", path.display()))?;
    let metadata = file.metadata()?;
    // SAFETY: getuid has no preconditions.
    if metadata.uid() != unsafe { libc::getuid() }
        || metadata.mode() & 0o077 != 0
        || metadata.len() > 4096
    {
        bail!("self-check token file ownership, permissions or size are invalid");
    }
    let mut token = String::new();
    file.take(4096).read_to_string(&mut token)?;
    let token = token.trim().to_owned();
    if token.is_empty() {
        bail!("self-check token is empty");
    }
    Ok(token)
}

pub async fn selfcheck(root: &Path, token_file: &Path) -> Result<()> {
    let root = root.to_owned();
    let token_file = token_file.to_owned();
    let (required, token) = tokio::task::spawn_blocking(move || {
        if !root.is_absolute() || !token_file.is_absolute() {
            bail!("self-check requires absolute root and token paths");
        }
        Ok::<_, anyhow::Error>((check_read_only(&root)?, read_selfcheck_token(&token_file)?))
    })
    .await??;
    let listener = ListenerBind::LoopbackEphemeral.bind()?;
    listener.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let address = listener.local_addr()?;
    if matches!(address.port(), 8797..=8799) {
        bail!("self-check could not allocate an isolated port");
    }
    let finished = Arc::new(tokio::sync::Notify::new());
    let service = Selfcheck {
        token: Arc::new(token),
        required: Arc::new(
            required
                .into_iter()
                .map(|store| format!("{SUPPORT_PREFIX}{store}"))
                .collect(),
        ),
        finished: finished.clone(),
    };
    {
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "{address}")?;
        stdout.flush()?;
    }
    Server::builder()
        .add_service(service)
        .serve_with_incoming_shutdown(
            tokio_stream::wrappers::TcpListenerStream::new(listener),
            async move { finished.notified().await },
        )
        .await?;
    Ok(())
}

#[derive(Clone)]
struct Selfcheck {
    token: Arc<String>,
    required: Arc<Vec<String>>,
    finished: Arc<tokio::sync::Notify>,
}

impl NamedService for Selfcheck {
    const NAME: &'static str = "gitterm.agent.v6.GitTermAgent";
}

impl Service<http::Request<BoxBody>> for Selfcheck {
    type Response = http::Response<BoxBody>;
    type Error = std::convert::Infallible;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(&mut self, _: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<BoxBody>) -> Self::Future {
        if request.uri().path() != "/gitterm.agent.v6.GitTermAgent/Handshake" {
            return Box::pin(ready(Ok(Status::unimplemented(
                "self-check only serves Handshake",
            )
            .into_http())));
        }
        let service = self.clone();
        Box::pin(async move {
            Ok(Grpc::new(tonic::codec::ProstCodec::default())
                .unary(service, request)
                .await)
        })
    }
}

impl UnaryService<HandshakeRequest> for Selfcheck {
    type Response = HandshakeResponse;
    type Future = std::future::Ready<Result<Response<Self::Response>, Status>>;

    fn call(&mut self, request: Request<HandshakeRequest>) -> Self::Future {
        if !is_authorized_metadata(request.metadata(), &self.token) {
            return ready(Err(Status::unauthenticated("invalid self-check token")));
        }
        if request.get_ref().protocol_version != PROTOCOL_VERSION {
            return ready(Err(Status::failed_precondition(
                "wrong self-check protocol",
            )));
        }
        self.finished.notify_one();
        ready(Ok(Response::new(HandshakeResponse {
            agent_version: AGENT_VERSION.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            capabilities: self.required.as_ref().clone(),
            ..Default::default()
        })))
    }
}
