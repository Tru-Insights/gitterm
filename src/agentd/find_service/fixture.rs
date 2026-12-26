//! In-process GPUI fixture using the same publication and gRPC service as the agent.
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        Arc, Mutex,
    },
};

use gitterm_core::{
    preview::service::ServiceContext,
    remote::client::{RemoteAgentBackend, RemoteAgentClientConfig},
    work::pr_watch::LivePrs,
    workspace_config::WorkspacesFile,
};
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::Server;

use super::{pb, CancellationToken, FindService, GitTermAgentService};

#[derive(Default)]
pub(super) struct Controls {
    held: Mutex<HashMap<String, Arc<HeldQuery>>>,
    unchecked_ids: Mutex<HashSet<String>>,
}

#[derive(Default)]
pub struct HeldQuery {
    started: AtomicBool,
    cancelled: AtomicBool,
}

impl HeldQuery {
    pub fn started(&self) -> bool {
        self.started.load(Relaxed)
    }

    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Relaxed)
    }
}

impl Controls {
    pub(super) fn unchecked(&self, request: &pb::FindQueryRequest) -> bool {
        let unchecked_ids = self.unchecked_ids.lock().unwrap();
        matches!(request.ids.as_slice(), [id] if unchecked_ids.contains(id))
    }

    pub(super) async fn wait_if_held(&self, text: &str) {
        let held = self.held.lock().unwrap().remove(text);
        let Some(held) = held else { return };
        struct UntilCancelled(Arc<HeldQuery>);
        impl Drop for UntilCancelled {
            fn drop(&mut self) {
                self.0.cancelled.store(true, Relaxed);
            }
        }
        let _pending = UntilCancelled(held.clone());
        held.started.store(true, Relaxed);
        std::future::pending::<()>().await;
    }
}

pub struct FindFixture {
    live: LivePrs,
    server: tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
    stopped: CancellationToken,
    controls: Arc<Controls>,
    pub backend: RemoteAgentBackend,
}

impl FindFixture {
    pub fn start(
        executor: &tokio::runtime::Runtime,
        state: &Path,
        home: &Path,
        catalog: WorkspacesFile,
    ) -> Self {
        std::fs::create_dir_all(state).unwrap();
        std::fs::create_dir_all(home.join(".claude/projects")).unwrap();
        let tasks = state.join("tasks.json");
        std::fs::write(
            &tasks,
            serde_json::to_vec(&gitterm_core::tasks::TaskStoreDocument::default()).unwrap(),
        )
        .unwrap();
        let catalog = Arc::new(catalog);
        let live = LivePrs::new(
            state.to_owned(),
            tasks,
            Arc::new(ServiceContext::production(state, "shell-find-fixture").unwrap()),
            Some(home.to_owned()),
            Arc::new(|| Err("the fixture has no GitHub client".into())),
        )
        .with_catalog_source(move || Ok(catalog.clone()));
        live.register_background().unwrap();

        let stopped = CancellationToken::new();
        let publication = live.find_publication();
        let agent = GitTermAgentService::new("Find fixture".into())
            .with_transcript_fixture_home(home.to_owned());
        let source = {
            let stopped = stopped.clone();
            Arc::new(move || Some((publication.clone(), stopped.clone())))
        };
        let controls = Arc::new(Controls::default());
        let (address, server) = executor.block_on(async {
            let listener = loop {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                if !(8797..=8799).contains(&listener.local_addr().unwrap().port()) {
                    break listener;
                }
            };
            let address = listener.local_addr().unwrap();
            let service = FindService {
                agent: agent.clone(),
                shared: true,
                source,
                controls: Some(controls.clone()),
            };
            let server = tokio::spawn(
                Server::builder()
                    .add_service(pb::find_server::FindServer::new(service))
                    .add_service(pb::git_term_agent_server::GitTermAgentServer::new(agent))
                    .serve_with_incoming(TcpListenerStream::new(listener)),
            );
            (address, server)
        });
        let backend = RemoteAgentBackend::new(
            RemoteAgentClientConfig {
                remote_id: "fixture".into(),
                name: "Find fixture".into(),
                endpoint: format!("http://{address}"),
                token_ref: String::new(),
            },
            |_| Ok("fixture".into()),
            env!("CARGO_PKG_VERSION"),
        );
        Self {
            live,
            server,
            stopped,
            controls,
            backend,
        }
    }

    pub fn hold_query(&self, text: &str) -> Arc<HeldQuery> {
        let held = Arc::new(HeldQuery::default());
        let previous = self
            .controls
            .held
            .lock()
            .unwrap()
            .insert(text.into(), held.clone());
        assert!(previous.is_none());
        held
    }

    pub fn omit_checked_id(&self, id: &str) {
        self.controls
            .unchecked_ids
            .lock()
            .unwrap()
            .insert(id.into());
    }

    pub fn index_older_chats(&self) -> gitterm_core::chat_facts::runtime::BackfillReport {
        let report = self.live.index_older_chats(Default::default()).unwrap();
        self.publish();
        report
    }

    pub fn publish(&self) {
        self.live.request_refresh();
        if let Err(error) = self.live.refresh_background() {
            assert_eq!(error, "the fixture has no GitHub client");
        }
        assert_ne!(self.live.find_publication().snapshot().seq, 0);
    }
}

impl Drop for FindFixture {
    fn drop(&mut self) {
        self.stopped.cancel();
        self.server.abort();
        let _ = self.live.finish();
    }
}
