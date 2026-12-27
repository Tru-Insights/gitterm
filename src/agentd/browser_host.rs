//! Browser MCP lifetime follows task ownership, independently of desktop links.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};

use gitterm_browser::browser_mcp::{
    BrowserCallerAdmission, BrowserMcpConnection, BrowserMcpServer,
};
use gitterm_core::task_host::exec::CallerFacts;

use super::{local_host::LocalHost, task_host::AgentExecutor};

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
        callers: Arc<dyn CallerFacts>,
        local: Weak<LocalHost>,
        prepared: (BrowserMcpConnection, BrowserMcpServer),
        status: impl Fn(Result<(), String>) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let active = Arc::new(Mutex::new(HashMap::<String, u64>::new()));
        let grants = active.clone();
        let (connection, server) = prepared;
        let status_local = local.clone();
        let admission: BrowserCallerAdmission = Arc::new(move |uid, expected| {
            let grants = grants.clone();
            let (executor, callers, local) = (executor.clone(), callers.clone(), local.clone());
            Box::pin(async move {
                let executor = executor.upgrade().ok_or("browser owner stopped")?;
                let exec = executor.lock().await;
                // Worker authority comes from a live launch, never saved task rows.
                let worker = exec
                    .workers
                    .session_states()
                    .iter()
                    .any(|s| s.target.session_uid == uid);
                let generation = if worker {
                    exec.host.require_issued_caller(Some(&uid), "browser")?;
                    0
                } else {
                    let local = local.upgrade().ok_or("browser owner stopped")?;
                    if let Some(generation) = local.browser_terminal_generation(&uid) {
                        generation
                    } else {
                        callers.caller(&uid)?;
                        local.browser_caller_generation(&uid)
                    }
                };
                if expected.is_some_and(|old| old != generation) {
                    return Err("browser caller authorization changed while queued".into());
                }
                grants.lock().unwrap().insert(uid, generation);
                Ok(generation)
            })
        });
        let engine = connection.engine();
        let check = admission.clone();
        let stop = tokio_util::sync::CancellationToken::new();
        let stopped = stop.clone();
        let cleanup = tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
            loop {
                tokio::select! { _ = stopped.cancelled() => break, _ = tick.tick() => {} }
                reap_callers(&active, &check, |uid| {
                    let engine = engine.clone();
                    async move {
                        engine
                            .release_owners(&[uid].into_iter().collect())
                            .await
                            .map_err(|e| e.to_string())
                    }
                })
                .await;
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
