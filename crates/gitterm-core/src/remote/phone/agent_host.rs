//! Workspace-owned Claude phone discovery for the headless agent.
use super::{
    claude_chats::{Chat, ChatAttachment, ChatInfo, ClaudeChatRegistry},
    phone_http, PhoneHost,
};
use crate::{chats::ChatIndexEntry, workspace_config::WorkspaceConfig};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Read the same local workspace document used by ListWorkspaces. File order
/// preserves sidebar order within this Mac; remote machines own their catalogs.
pub fn local_workspaces(root: &Path) -> Result<Vec<WorkspaceConfig<String>>, String> {
    use crate::remote::config::WorkspaceLocationConfig;
    let path = root.join("workspaces.json");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let file: crate::workspace_config::WorkspacesFile<String> =
        serde_json::from_slice(&bytes).map_err(|e| format!("parse {}: {e}", path.display()))?;
    Ok(file
        .workspaces
        .into_iter()
        .filter(|workspace| {
            workspace.remote_session.is_none()
                && matches!(
                    workspace.location,
                    None | Some(WorkspaceLocationConfig::Local { .. })
                )
        })
        .collect())
}

pub struct AgentPhoneHost {
    chats: Arc<ClaudeChatRegistry>,
    recordings: PathBuf,
    workspace_root: PathBuf,
    transcript_home: PathBuf,
}

struct Catalog {
    running: Vec<ChatInfo>,
    ordered: Vec<Value>,
    by_session: HashMap<String, Value>,
    by_chat: HashMap<String, Value>,
}

impl AgentPhoneHost {
    pub fn new(
        chats: Arc<ClaudeChatRegistry>,
        recordings: PathBuf,
        workspace_root: PathBuf,
        transcript_home: PathBuf,
    ) -> Self {
        Self {
            chats,
            recordings,
            workspace_root,
            transcript_home,
        }
    }

    fn catalog(&self) -> Result<Catalog, String> {
        let workspaces = local_workspaces(&self.workspace_root)?;
        // A name is the agent protocol's workspace identity. Ambiguous names
        // cannot authorize sessions, just as they cannot authorize chat starts.
        let unique = |name: &str| workspaces.iter().filter(|w| w.name == name).count() == 1;
        let mut by_session = HashMap::new();
        let mut ordered = Vec::new();
        for workspace in &workspaces {
            if !unique(&workspace.name)
                || workspace
                    .extra
                    .get("run_chats_in_agent")
                    .and_then(Value::as_bool)
                    != Some(true)
            {
                continue;
            }
            let row = json!({"id": workspace.name, "name": workspace.name});
            ordered.push(row.clone());
            for tab in &workspace.tabs {
                if tab.extra.get("agent_local").and_then(Value::as_bool) == Some(true)
                    && tab.tab_kind.as_deref() == Some("agent")
                    && tab.agent_config.as_ref().is_some_and(|config| {
                        config.backend() == crate::chat::types::AgentBackend::Claude
                    })
                {
                    if let Some(id) = &tab.chat_session_id {
                        by_session.entry(id.clone()).or_insert_with(|| row.clone());
                    }
                }
            }
        }
        let mut by_chat = HashMap::new();
        let running: Vec<_> = self
            .chats
            .list()
            .into_iter()
            .filter(|chat| {
                let Some(workspace) = ordered.iter().find(|w| w["id"] == chat.workspace) else {
                    return false;
                };
                by_chat.insert(chat.chat_id.clone(), workspace.clone());
                if let Some(id) = &chat.claude_session_id {
                    // Runtime ownership wins over an older saved tab identity.
                    by_session.insert(id.clone(), workspace.clone());
                }
                true
            })
            .collect();
        Ok(Catalog {
            running,
            ordered,
            by_session,
            by_chat,
        })
    }

    fn index(&self, catalog: &Catalog) -> Vec<ChatIndexEntry> {
        crate::find::build_local_index(&self.transcript_home)
            .into_iter()
            .filter(|entry| {
                entry.backend == crate::chats::ChatBackend::Claude
                    && catalog.by_session.contains_key(&entry.id)
            })
            .collect()
    }
}

impl PhoneHost for AgentPhoneHost {
    fn recordings_dir(&self) -> Option<PathBuf> {
        Some(self.recordings.clone())
    }

    fn listing(&self) -> Result<Value, String> {
        let catalog = self.catalog()?;
        let index = self.index(&catalog);
        let (mut running, mut recent) =
            phone_http::chats_listing_from_index(catalog.running, &index);
        for row in &mut running {
            row["workspace"] =
                catalog.by_chat[row["chat_id"].as_str().ok_or("missing chat id")?].clone();
        }
        for row in &mut recent {
            row["workspace"] =
                catalog.by_session[row["session_id"].as_str().ok_or("missing session id")?].clone();
        }
        Ok(json!({"running": running, "recent": recent, "workspaces": catalog.ordered}))
    }

    fn list_chats(&self) -> Result<(Vec<Value>, Vec<Value>), String> {
        let listing = self.listing()?;
        Ok((
            listing["running"]
                .as_array()
                .ok_or("missing running chats")?
                .clone(),
            listing["recent"]
                .as_array()
                .ok_or("missing recent chats")?
                .clone(),
        ))
    }

    fn history(&self, id: &str) -> Result<Option<Vec<Value>>, String> {
        let catalog = self.catalog()?;
        let index = self.index(&catalog);
        let runtime = catalog
            .running
            .iter()
            .find(|chat| chat.chat_id == id || chat.claude_session_id.as_deref() == Some(id));
        let session = runtime
            .and_then(|chat| chat.claude_session_id.as_deref())
            .unwrap_or(id);
        // Match the app's bounded recent authority, while keeping running
        // sessions readable even when they are older than the recent window.
        let entry = index
            .iter()
            .take(if runtime.is_some() {
                usize::MAX
            } else {
                phone_http::RECENT_CHATS
            })
            .find(|entry| entry.id == session);
        let Some(entry) = entry else {
            return Ok(None);
        };
        phone_http::history_events_from_path(&entry.path).map(Some)
    }

    fn attach(&self, id: &str, after: Option<u64>) -> Option<ChatAttachment> {
        let chat = self.chats.get(id)?;
        if !self.chat_available(&chat) {
            return None;
        }
        chat.attach(after, true)
    }

    fn chat_available(&self, chat: &Chat) -> bool {
        // Retained attachments must still deliver a listed chat's final exit
        // event after the registry has removed it from the running list.
        self.catalog()
            .is_ok_and(|catalog| catalog.ordered.iter().any(|w| w["id"] == chat.workspace()))
    }
}

#[cfg(test)]
mod tests {
    use super::super::claude_chats::ChatMetadata;
    use super::*;
    use crate::{chat::types::HarnessCommand, harness::claude::ClaudeSessionConfig};

    #[tokio::test]
    async fn workspace_catalog_scopes_recent_and_history_by_session_ownership() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join(".claude/projects/fixture");
        std::fs::create_dir_all(&project).unwrap();
        for id in [
            "saved",
            "running",
            "terminal",
            "disabled",
            "foreign",
            "app-hosted",
            "mirror",
        ] {
            let transcript = format!(
                "{}\n{}\n",
                json!({"type":"user", "cwd":root.path(), "message":{"role":"user","content":format!("Prompt {id}")}}),
                json!({"type":"assistant", "message":{"role":"assistant","content":[{"type":"text","text":"Reply"}]}})
            );
            std::fs::write(project.join(format!("{id}.jsonl")), transcript).unwrap();
        }
        let tab = |id: &str| json!({"dir": root.path(), "tab_kind":"agent", "agent_config":{"backend":"claude", "model":"fixture"}, "chat_session_id":id, "agent_local":true});
        let mut app_tab = tab("app-hosted");
        app_tab["agent_local"] = json!(false);
        let mut mirror_tab = tab("mirror");
        mirror_tab["agent_local"] = json!(false);
        mirror_tab["agent_chat_session_id"] = json!("foreign-handle");
        let file = json!({"active_workspace":0, "workspaces":[
            {"name":"Second", "abbrev":"S", "color":"blue", "dir":root.path(), "run_chats_in_agent":true, "tabs":[]},
            {"name":"First", "abbrev":"F", "color":"blue", "dir":root.path(), "run_chats_in_agent":true, "tabs":[tab("saved"), app_tab, mirror_tab, {"dir":root.path(), "chat_session_id":"terminal"}]},
            {"name":"Disabled", "abbrev":"D", "color":"blue", "dir":root.path(), "tabs":[tab("disabled")]},
            {"name":"Remote", "abbrev":"R", "color":"blue", "dir":"/fixture", "run_chats_in_agent":true, "location":{"kind":"remote_agent", "remote_id":"elsewhere", "workspace_id":"remote", "root":"/fixture"}, "tabs":[tab("foreign")]}
        ]});
        let bytes = serde_json::to_vec(&file).unwrap();
        std::fs::write(root.path().join("workspaces.json"), &bytes).unwrap();
        let registry = ClaudeChatRegistry::with_parts(
            Default::default(),
            Arc::new(|_| panic!("discovery must not launch Claude")),
            Arc::new(std::time::SystemTime::now),
        );
        for (id, workspace) in [
            ("running", "Second"),
            ("unowned", ""),
            ("hidden", "Disabled"),
        ] {
            let config = ClaudeSessionConfig {
                cwd: root.path().into(),
                resume: Some(id.into()),
                snapshot_facts_dir: None,
                model: None,
                permission_mode: "default".into(),
                effort: None,
                wire_log_dir: None,
                mcp_servers: vec![],
                chrome: false,
                guidelines_file: None,
                guidelines_content: None,
            };
            registry
                .restore_lazy(
                    id.into(),
                    config,
                    ChatMetadata {
                        workspace: workspace.into(),
                        session_uid: id.into(),
                        persist: true,
                    },
                    false,
                )
                .unwrap();
        }
        let host = AgentPhoneHost::new(
            registry.clone(),
            root.path().join("recordings"),
            root.path().into(),
            root.path().into(),
        );
        let listing = host.listing().unwrap();
        assert_eq!(
            listing["workspaces"],
            json!([{"id":"Second", "name":"Second"}, {"id":"First", "name":"First"}])
        );
        assert_eq!(listing["running"].as_array().unwrap().len(), 1);
        assert_eq!(listing["running"][0]["workspace"], listing["workspaces"][0]);
        let recent = listing["recent"].as_array().unwrap();
        assert_eq!(recent.len(), 2);
        assert!(recent
            .iter()
            .any(|r| r["session_id"] == "saved" && r["workspace"]["id"] == "First"));
        assert!(recent
            .iter()
            .any(|r| r["session_id"] == "running" && r["workspace"]["id"] == "Second"));
        assert!(host.history("saved").unwrap().is_some());
        assert!(host.history("running").unwrap().is_some());
        for id in [
            "terminal",
            "disabled",
            "foreign",
            "unowned",
            "app-hosted",
            "mirror",
            "../saved",
        ] {
            assert!(host.history(id).unwrap().is_none(), "{id}");
        }
        assert_eq!(host.recordings_dir(), Some(root.path().join("recordings")));
        // Live changes are read afresh and never saved back by phone discovery.
        assert_eq!(
            std::fs::read(root.path().join("workspaces.json")).unwrap(),
            bytes
        );
        // The command path still targets the registry, rather than a composer.
        assert!(host
            .command(registry.get("running").unwrap(), HarnessCommand::Interrupt)
            .await
            .is_ok());
        std::fs::write(root.path().join("workspaces.json"), b"malformed").unwrap();
        assert!(host.listing().is_err());
        assert!(host.history("saved").is_err());
        assert!(!host.chat_available(&registry.get("running").unwrap()));
        assert!(host.attach("running", None).is_none());
    }
}
