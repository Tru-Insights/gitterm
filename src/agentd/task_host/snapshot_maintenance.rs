use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

use gitterm_core::{
    chats::ChatBackend,
    remote::config::WorkspaceLocationConfig,
    turn_snapshots::{self, MaintenanceControl, SnapshotRoots},
    workspace_config::{WorkspaceConfig, WorkspaceTabConfig, WorkspacesFile},
};

use crate::agentd::protocol::v6::{snapshot_maintenance_action::Scope, SnapshotMaintenanceAction};

use super::AgentTaskHost;

fn local(workspace: &WorkspaceConfig) -> bool {
    !workspace.is_legacy_remote()
        && matches!(
            workspace.location,
            None | Some(WorkspaceLocationConfig::Local { .. })
        )
}

fn tab_checkout(tab: &WorkspaceTabConfig) -> PathBuf {
    PathBuf::from(tab.repo_dir.as_ref().unwrap_or(&tab.dir))
}

fn tab_chat(tab: &WorkspaceTabConfig) -> Option<&str> {
    tab.chat_session_id.as_deref().or_else(|| {
        matches!(
            tab.agent_config,
            Some(gitterm_core::chat::types::AgentBackendConfig::Pi { .. })
        )
        .then_some(tab.session_uid.as_deref())
        .flatten()
    })
}

impl AgentTaskHost {
    pub(super) async fn snapshot_maintenance(
        &self,
        action: &SnapshotMaintenanceAction,
    ) -> Result<(), String> {
        let scope = action
            .scope
            .as_ref()
            .ok_or("Snapshot maintenance needs a scope")?;
        let local_host = self.local.upgrade().ok_or("Local workspace host stopped")?;
        let snapshot = local_host
            .workspace_catalog()
            .ok_or("Workspace catalog unavailable")?
            .snapshot()
            .map_err(|error| {
                crate::agentd::workspace_catalog::rpc::status(error)
                    .message()
                    .to_owned()
            })?;
        let files = snapshot.task_workspaces.clone().map_err(|error| {
            crate::agentd::workspace_catalog::rpc::status(error)
                .message()
                .to_owned()
        })?;
        let facts = self.chat_facts_dir();
        let root = snapshot.activation.source.clone();
        let stopped = self.stopped.clone();
        let request = tokio_util::sync::CancellationToken::new();
        let _cancel_on_drop = request.clone().drop_guard();
        let control = MaintenanceControl {
            cancelled: Arc::new(move || stopped.is_cancelled() || request.is_cancelled()),
        };
        let scope = scope.clone();
        // The shared maintenance implementation holds file locks and sweeps
        // private snapshot artifacts synchronously. Its own executor keeps
        // that work off the agent's RPC and stream workers.
        tokio::task::spawn_blocking(move || {
            if matches!(&scope, Scope::ChatId(id) if local_host.has_live_snapshot_chat(id)) {
                return Err("Chat must be closed before snapshot cleanup".into());
            }
            maintain(&root, &files, facts, scope, control)
        })
        .await
        .map_err(|error| format!("Run snapshot maintenance: {error}"))?
    }
}

fn maintain(
    root: &std::path::Path,
    file: &WorkspacesFile,
    facts: PathBuf,
    scope: Scope,
    control: MaintenanceControl,
) -> Result<(), String> {
    let (mut dirs, chats): (BTreeSet<_>, Option<Vec<_>>) = match scope {
        Scope::Sweep(true) => {
            let dirs = file
                .workspaces
                .iter()
                .filter(|workspace| local(workspace) && workspace.active)
                .flat_map(|workspace| workspace.tabs.iter().map(tab_checkout))
                .collect();
            (dirs, None)
        }
        Scope::Sweep(false) => return Err("Invalid snapshot sweep".into()),
        Scope::WorkspaceUid(uid) => {
            let workspace = file
                .workspaces
                .iter()
                .find(|workspace| {
                    local(workspace) && workspace.workspace_uid.as_ref() == Some(&uid)
                })
                .ok_or("Saved local workspace not found")?;
            if workspace.done_at.is_none() {
                return Err("Workspace must be marked done before snapshot cleanup".into());
            }
            let chats = workspace
                .chats
                .iter()
                .cloned()
                .chain(
                    workspace
                        .tabs
                        .iter()
                        .filter_map(tab_chat)
                        .map(str::to_owned),
                )
                .collect();
            (
                workspace.tabs.iter().map(tab_checkout).collect(),
                Some(chats),
            )
        }
        Scope::ChatId(id) => {
            // A close may commit before the cleanup reaches the agent. The
            // chat's own saved facts also name its former checkouts.
            let dirs = file
                .workspaces
                .iter()
                .filter(|workspace| local(workspace))
                .flat_map(|workspace| workspace.tabs.iter())
                .filter(|tab| tab_chat(tab) == Some(id.as_str()))
                .map(tab_checkout)
                .collect();
            (dirs, Some(vec![id]))
        }
    };
    let roots = SnapshotRoots::new(root.join("turn-snapshots"), std::env::temp_dir())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("Start snapshot maintenance runtime: {error}"))?;
    if let Some(chats) = chats {
        for id in &chats {
            if (control.cancelled)() {
                return Err("Snapshot maintenance was cancelled".into());
            }
            for backend in ChatBackend::ALL {
                let path = gitterm_core::chat_facts::facts_path(&facts, backend, id)?;
                if let Some(facts) = gitterm_core::chat_facts::load_facts(&path)? {
                    dirs.extend(
                        facts
                            .checkouts
                            .into_iter()
                            .flat_map(|checkout| [checkout.dir, checkout.repo]),
                    );
                }
            }
        }
        runtime.block_on(turn_snapshots::maintain_projected_cancellable(
            &roots,
            dirs,
            Some(chats),
            control,
        ))
    } else {
        runtime.block_on(turn_snapshots::maintain_cancellable(
            &roots, facts, dirs, None, control,
        ))
    }
}
