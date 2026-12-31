//! Browser MCP lifetime follows task ownership, independently of desktop links.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};

use gitterm_browser::browser_mcp::{
    BrowserCallerAdmission, BrowserMcpConnection, BrowserMcpServer,
};
use gitterm_core::task_host::exec::CallerFacts;

use super::{
    local_host::LocalHost,
    task_host::{AgentCallerFacts, AgentExecutor},
};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Grant {
    Worker,
    Terminal(u64),
    Chat { runtime: usize, workspace: u64 },
}

impl Grant {
    fn key(self) -> u64 {
        use std::hash::{DefaultHasher, Hash, Hasher};
        match self {
            Self::Worker => 0,
            Self::Terminal(token) => token,
            chat => {
                let mut hash = DefaultHasher::new();
                chat.hash(&mut hash);
                hash.finish()
            }
        }
    }

    fn chat(caller: &gitterm_core::delegation_state::Caller) -> Self {
        Self::Chat {
            runtime: caller.target.tab_id,
            workspace: caller.workspace_uid,
        }
    }
}

pub(super) struct BrowserHost {
    pub connection: Arc<BrowserMcpConnection>,
    server: tokio::task::JoinHandle<()>,
    cleanup: Mutex<Option<tokio::task::JoinHandle<()>>>,
    updates: Mutex<Option<tokio::task::JoinHandle<()>>>,
    stop: tokio_util::sync::CancellationToken,
}
impl BrowserHost {
    pub fn start(
        executor: Weak<tokio::sync::Mutex<AgentExecutor>>,
        callers: Arc<AgentCallerFacts>,
        local: Weak<LocalHost>,
        prepared: (BrowserMcpConnection, BrowserMcpServer),
        status: impl Fn(Result<(), String>) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let active = Arc::new(Mutex::new(HashMap::<String, Grant>::new()));
        let grants = active.clone();
        let (connection, server) = prepared;
        let status_local = local.clone();
        let cleanup_local = local.clone();
        let cleanup_executor = executor.clone();
        #[cfg(target_os = "macos")]
        let cleanup_callers = callers.clone();
        let admission: BrowserCallerAdmission = Arc::new(move |uid, expected| {
            let grants = grants.clone();
            let (executor, callers, local) = (executor.clone(), callers.clone(), local.clone());
            Box::pin(async move {
                let executor = executor.upgrade().ok_or("browser owner stopped")?;
                let exec = executor.lock().await;
                let worker = exec
                    .workers
                    .session_states()
                    .iter()
                    .any(|s| s.target.session_uid == uid);
                if worker {
                    exec.host.require_issued_caller(Some(&uid), "browser")?;
                }
                drop(exec);
                let grant = if worker {
                    Grant::Worker
                } else {
                    let local = local.upgrade().ok_or("browser owner stopped")?;
                    match local.browser_terminal_generation(&uid) {
                        Some(generation) => Grant::Terminal(generation),
                        None => Grant::chat(&callers.authorize_caller(&uid).await?),
                    }
                };
                let generation = grant.key();
                if expected.is_some_and(|old| old != generation) {
                    return Err("browser caller authorization changed while queued".into());
                }
                grants.lock().unwrap().insert(uid, grant);
                Ok(generation)
            })
        });
        let engine = connection.engine();
        let stop = tokio_util::sync::CancellationToken::new();
        let stopped = stop.clone();
        let cleanup = tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
            #[cfg(target_os = "macos")]
            let mut publication = None;
            loop {
                tokio::select! { _ = stopped.cancelled() => break, _ = tick.tick() => {} }
                let owners = active.lock().unwrap().clone();
                if owners.is_empty() {
                    continue;
                }
                let (Some(local), Some(executor)) =
                    (cleanup_local.upgrade(), cleanup_executor.upgrade())
                else {
                    break;
                };
                let workers = {
                    let exec = executor.lock().await;
                    exec.workers
                        .session_states()
                        .into_iter()
                        .filter_map(|state| {
                            let uid = state.target.session_uid;
                            exec.host
                                .require_issued_caller(Some(&uid), "browser")
                                .is_ok()
                                .then_some(uid)
                        })
                        .collect::<std::collections::HashSet<_>>()
                };
                #[cfg(target_os = "macos")]
                let refreshed = {
                    let current = local
                        .workspace_catalog()
                        .and_then(|writer| writer.snapshot().ok())
                        .map(|snapshot| (snapshot.catalog_id.clone(), snapshot.revision));
                    if publication.as_ref() != Some(&current) {
                        publication = Some(current.clone());
                        let uids = owners
                            .iter()
                            .filter(|(_, grant)| matches!(grant, Grant::Chat { .. }))
                            .map(|(uid, _)| uid.clone())
                            .collect::<std::collections::HashSet<_>>();
                        if uids.is_empty() {
                            None
                        } else {
                            let callers = cleanup_callers.clone();
                            let checked = tokio::task::spawn_blocking(move || {
                                callers
                                    .browser_catalog_callers(&uids)
                                    .into_iter()
                                    .map(|caller| {
                                        (caller.tab.session_uid.clone(), Grant::chat(&caller))
                                    })
                                    .collect::<HashMap<_, _>>()
                            })
                            .await
                            .unwrap_or_default();
                            let latest = local
                                .workspace_catalog()
                                .and_then(|writer| writer.snapshot().ok())
                                .map(|snapshot| (snapshot.catalog_id.clone(), snapshot.revision));
                            if latest != current {
                                publication = None;
                                continue;
                            }
                            Some(checked)
                        }
                    } else {
                        None
                    }
                };
                #[cfg(target_os = "macos")]
                let mut legacy = None;
                for (uid, grant) in owners {
                    let valid = match grant {
                        Grant::Worker => workers.contains(&uid),
                        Grant::Terminal(token) => {
                            local.browser_terminal_generation(&uid) == Some(token)
                        }
                        Grant::Chat { runtime, .. } => {
                            #[cfg(target_os = "macos")]
                            if let Some(refreshed) = &refreshed {
                                refreshed.get(&uid) == Some(&grant)
                            } else {
                                match local.live_acp_caller(&uid) {
                                    Ok(Some((chat, generation))) => {
                                        AgentCallerFacts::chat_runtime_id(
                                            &chat.chat_id,
                                            Some(&generation),
                                        ) == runtime
                                    }
                                    Ok(None) => {
                                        legacy
                                            .get_or_insert_with(|| {
                                                local
                                                    .agent_chats()
                                                    .into_iter()
                                                    .filter(|chat| !chat.is_acp)
                                                    .map(|chat| {
                                                        (
                                                            chat.session_uid,
                                                            AgentCallerFacts::chat_runtime_id(
                                                                &chat.chat_id,
                                                                None,
                                                            ),
                                                        )
                                                    })
                                                    .collect::<HashMap<_, _>>()
                                            })
                                            .get(&uid)
                                            == Some(&runtime)
                                    }
                                    Err(_) => false,
                                }
                            }
                            #[cfg(not(target_os = "macos"))]
                            {
                                let _ = runtime;
                                false
                            }
                        }
                    };
                    if valid || active.lock().unwrap().get(&uid) != Some(&grant) {
                        continue;
                    }
                    match engine
                        .release_owners(&[uid.clone()].into_iter().collect())
                        .await
                    {
                        Ok(()) => {
                            let mut active = active.lock().unwrap();
                            if active.get(&uid) == Some(&grant) {
                                active.remove(&uid);
                            }
                        }
                        Err(error) => eprintln!("[agent] release closed browser caller: {error}"),
                    }
                }
            }
        });
        let stopped = stop.clone();
        let service = connection.browser();
        let mut telemetry = service.telemetry_changes();
        let updates = tokio::spawn(async move {
            let publish = || {
                if let Some(local) = status_local.upgrade() {
                    local.browser_ui_changed();
                }
            };
            let watch = service.watch_status(stopped.clone(), publish);
            tokio::pin!(watch);
            loop {
                tokio::select! {
                    result = &mut watch => {
                        if let Err(error) = result {
                            eprintln!("[agent] watch browser status: {error}");
                        }
                        break;
                    }
                    result = telemetry.changed() => {
                        if result.is_err() { break; }
                        publish();
                    }
                }
            }
        });
        let server = server.with_caller_admission(admission);
        let server = tokio::spawn(async move {
            if let Err(error) = server.run_when_ready(|| status(Ok(()))).await {
                eprintln!("[agent] browser MCP stopped: {error}");
                status(Err(error));
            }
        });
        Ok(Self {
            connection: Arc::new(connection),
            server,
            cleanup: Mutex::new(Some(cleanup)),
            updates: Mutex::new(Some(updates)),
            stop,
        })
    }
    pub async fn shutdown(&self) -> Result<(), String> {
        self.stop.cancel();
        let updates = self.updates.lock().unwrap().take();
        if let Some(updates) = updates {
            updates.abort();
        }
        let cleanup = self.cleanup.lock().unwrap().take();
        if let Some(cleanup) = cleanup {
            cleanup
                .await
                .map_err(|e| format!("join browser caller cleanup: {e}"))?;
        }
        self.connection.shutdown().await
    }
}
impl Drop for BrowserHost {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(cleanup) = self.cleanup.get_mut().unwrap().take() {
            cleanup.abort();
        }
        if let Some(updates) = self.updates.get_mut().unwrap().take() {
            updates.abort();
        }
        self.server.abort();
    }
}

#[cfg(test)]
pub(super) async fn reap_callers<F, Fut>(
    active: &Mutex<HashMap<String, u64>>,
    check: &BrowserCallerAdmission,
    mut release: F,
) where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let owners = active.lock().unwrap().clone();
    for (uid, generation) in owners {
        if check(uid.clone(), Some(generation)).await.is_ok() {
            continue;
        }
        match release(uid.clone()).await {
            Ok(()) => {
                let mut active = active.lock().unwrap();
                // Admission can install a fresh generation while release awaits CDP.
                if active.get(&uid) == Some(&generation) {
                    active.remove(&uid);
                }
            }
            Err(error) => eprintln!("[agent] release closed browser caller: {error}"),
        }
    }
}
