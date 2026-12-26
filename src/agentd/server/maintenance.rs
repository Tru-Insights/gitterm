//! One hourly tick for launchd logs and legacy-root turn snapshots.
use std::{collections::BTreeSet, path::PathBuf, sync::Arc, time::Duration};

use gitterm_core::turn_snapshots::{self, MaintenanceControl, SnapshotRoots};
use tokio::sync::mpsc;
use tokio::time::{self, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use super::GitTermAgentService;

#[cfg(test)]
mod tests;

const PERIOD: Duration = Duration::from_secs(3600);

pub(in crate::agentd) struct ClosedChat {
    pub id: String,
    pub checkout: PathBuf,
}

pub(super) fn spawn(
    service: GitTermAgentService,
    desktop: PathBuf,
    #[cfg(target_os = "macos")] logs: Option<Arc<super::super::agent_logs::AgentLogs>>,
    stopping: CancellationToken,
    closed: mpsc::UnboundedReceiver<ClosedChat>,
) -> tokio::task::JoinHandle<std::io::Result<()>> {
    // Core's sweep mixes async Git with synchronous directory and lock work.
    // Keep that work and its child tasks on a dedicated blocking thread.
    tokio::task::spawn_blocking(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(run(
                service,
                desktop,
                #[cfg(target_os = "macos")]
                logs,
                stopping,
                closed,
            ));
        Ok(())
    })
}

async fn run(
    service: GitTermAgentService,
    desktop: PathBuf,
    #[cfg(target_os = "macos")] logs: Option<Arc<super::super::agent_logs::AgentLogs>>,
    stopping: CancellationToken,
    mut closed: mpsc::UnboundedReceiver<ClosedChat>,
) {
    let roots = match SnapshotRoots::new(desktop.join("turn-snapshots"), std::env::temp_dir()) {
        Ok(roots) => roots,
        Err(error) => {
            eprintln!("[turns] initialize maintenance: {error}");
            return;
        }
    };
    let mut tick = time::interval(PERIOD);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    #[cfg(target_os = "macos")]
    let mut rotated_at_start = true;
    loop {
        let mut chats = Vec::new();
        let mut dirs = BTreeSet::new();
        tokio::select! {
            biased;
            () = stopping.cancelled() => return,
            _ = tick.tick() => {}
            Some(chat) = closed.recv() => {
                let mut capture = |chat: ClosedChat| {
                    dirs.insert(chat.checkout);
                    chats.push(chat.id);
                };
                capture(chat);
                while let Ok(chat) = closed.try_recv() {
                    capture(chat);
                }
                chats.sort_unstable();
                chats.dedup();
                let cancel = stopping.clone();
                let control = MaintenanceControl {
                    cancelled: Arc::new(move || cancel.is_cancelled()),
                };
                if let Err(error) = turn_snapshots::maintain_projected_cancellable(
                    &roots, dirs, Some(chats), control,
                ).await {
                    if !stopping.is_cancelled() {
                        eprintln!("[turns] close snapshot maintenance: {error}");
                    }
                }
                continue;
            }
        };
        #[cfg(target_os = "macos")]
        if let Some(logs) = logs
            .as_ref()
            .filter(|_| !std::mem::take(&mut rotated_at_start))
        {
            let logs = logs.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || logs.rotate()).await {
                eprintln!("[agent] rotate launchd logs: {error}");
            }
        }
        if let Err(error) = sweep(&service, &desktop, &roots, stopping.clone()).await {
            if !stopping.is_cancelled() {
                eprintln!("[turns] agent maintenance: {error}");
            }
        }
    }
}

async fn sweep(
    service: &GitTermAgentService,
    desktop: &std::path::Path,
    roots: &SnapshotRoots,
    stopping: CancellationToken,
) -> Result<(), String> {
    let snapshot_service = service.clone();
    let dirs = tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "macos")]
        if snapshot_service.catalog.is_none() {
            return Ok(BTreeSet::new());
        }
        let workspaces = match snapshot_service.local_workspaces() {
            Ok(rows) => rows,
            Err(error) if error.code() == tonic::Code::FailedPrecondition => {
                return Ok(BTreeSet::new())
            }
            Err(error) => return Err(error.to_string()),
        };
        Ok(workspaces
            .iter()
            .flat_map(|workspace| {
                workspace
                    .tabs
                    .iter()
                    .map(|tab| PathBuf::from(tab.repo_dir.as_ref().unwrap_or(&tab.dir)))
            })
            .collect())
    })
    .await
    .map_err(|error| format!("load snapshot checkout grants: {error}"))??;
    let facts = service.task_host().map_or_else(
        || gitterm_core::chat_facts::facts_dir(desktop),
        |owner| owner.chat_facts_dir(),
    );
    let control = MaintenanceControl {
        cancelled: Arc::new(move || stopping.is_cancelled()),
    };
    turn_snapshots::maintain_cancellable(roots, facts, dirs, None, control).await
}
