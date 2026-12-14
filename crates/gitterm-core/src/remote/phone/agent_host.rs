//! Workspace-owned Claude phone discovery for the headless agent.
use super::{
    claude_chats::{Chat, ChatAttachment, ChatInfo, ClaudeChatRegistry},
    phone_http, PhoneHost,
};
use crate::{
    chat::types::AgentBackendConfig,
    chats::ChatIndexEntry,
    harness::remote_chat::RemoteClaudeChatStart,
    workspace_config::{WorkspaceConfig, WorkspaceTabConfig},
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tonic::Status;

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

/// Legacy name-addressed workspace links require an unambiguous local row.
pub fn workspace_exposure(workspaces: &[WorkspaceConfig<String>]) -> HashMap<&str, bool> {
    let mut exposure = HashMap::new();
    for workspace in workspaces {
        exposure
            .entry(workspace.name.as_str())
            .and_modify(|unique| *unique = false)
            .or_insert(true);
    }
    exposure
}

fn agent_workspaces(
    workspaces: &[WorkspaceConfig<String>],
) -> impl Iterator<Item = &WorkspaceConfig<String>> {
    let exposure = workspace_exposure(workspaces);
    workspaces
        .iter()
        .filter(move |workspace| exposure[workspace.name.as_str()])
}

fn is_registered_claude_tab(tab: &WorkspaceTabConfig) -> bool {
    tab.extra.get("agent_local").and_then(Value::as_bool) != Some(false)
        && (tab
            .extra
            .get("agent_chat_session_id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty())
            || tab.extra.get("agent_chat_ended").and_then(Value::as_bool) == Some(true))
}

fn is_agent_claude_tab(tab: &WorkspaceTabConfig) -> bool {
    (tab.extra.get("agent_local").and_then(Value::as_bool) == Some(true)
        || is_registered_claude_tab(tab))
        && tab.tab_kind.as_deref() == Some("agent")
        && matches!(tab.agent_config, Some(AgentBackendConfig::Claude { .. }))
}

#[allow(clippy::result_large_err)]
pub fn canonical_dir(path: &str, label: &str) -> Result<PathBuf, Status> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err(Status::invalid_argument(format!(
            "{label} must be absolute"
        )));
    }
    let canonical = std::fs::canonicalize(path)
        .map_err(|err| Status::not_found(format!("could not resolve {label}: {err}")))?;
    if !canonical.is_dir() {
        return Err(Status::invalid_argument(format!(
            "{label} is not a directory"
        )));
    }
    Ok(canonical)
}

/// Resolve a launch directory within the host workspace's directory or repos.
#[allow(clippy::result_large_err)]
pub fn workspace_cwd(cwd: &str, dir: &str, repos: &[String]) -> Result<String, Status> {
    let cwd = canonical_dir(cwd, "cwd")?;
    let contained = std::iter::once(dir)
        .chain(repos.iter().map(String::as_str))
        .filter_map(|root| std::fs::canonicalize(root).ok())
        .any(|root| root.is_dir() && cwd.starts_with(root));
    if !contained {
        return Err(Status::permission_denied(
            "cwd is outside workspace dir and repos",
        ));
    }
    cwd.into_os_string()
        .into_string()
        .map_err(|_| Status::invalid_argument("canonical cwd must be UTF-8"))
}

/// Resolve recent phone opens against the same host-owned tabs as discovery.
#[allow(clippy::result_large_err)]
pub fn saved_claude_start(
    root: &Path,
    session: &str,
) -> Result<Option<RemoteClaudeChatStart>, Status> {
    let workspaces = local_workspaces(root).map_err(Status::internal)?;
    let mut matches = agent_workspaces(&workspaces).flat_map(|workspace| {
        workspace.tabs.iter().filter_map(move |tab| {
            (tab.chat_session_id.as_deref() == Some(session) && is_agent_claude_tab(tab))
                .then_some((workspace, tab))
        })
    });
    let Some((workspace, tab)) = matches.next() else {
        return Ok(None);
    };
    if matches.any(|(other_workspace, other_tab)| {
        other_workspace.name != workspace.name || other_tab.session_uid != tab.session_uid
    }) {
        return Err(Status::already_exists(format!(
            "Claude session {session} has conflicting saved workspace identities"
        )));
    }
    let session_uid = tab.session_uid.clone().ok_or_else(|| {
        Status::failed_precondition(format!("saved Claude session {session} has no session_uid"))
    })?;
    let Some(AgentBackendConfig::Claude {
        model,
        permission_mode,
        effort,
    }) = &tab.agent_config
    else {
        unreachable!("filtered to Claude tabs");
    };
    let model = model.trim();
    let cwd = workspace_cwd(&tab.dir, &workspace.dir, &workspace.repos)?;
    let guidelines = crate::guidelines::for_launch(
        root,
        Path::new(&cwd),
        workspace.guidelines_off,
        crate::guidelines::InstructionFile::Unknown,
    )
    .map(|guidelines| guidelines.text);
    Ok(Some(RemoteClaudeChatStart {
        cwd,
        workspace: workspace.name.clone(),
        workspace_uid: if is_registered_claude_tab(tab) {
            workspace.workspace_uid.clone()
        } else {
            None
        },
        session_uid,
        gitterm_tools: true,
        persist: true,
        allowed_tools: Vec::new(),
        model: (!model.is_empty() && model != "default").then(|| model.to_owned()),
        permission_mode: permission_mode.clone().unwrap_or_else(|| "default".into()),
        effort: effort.clone(),
        resume: Some(session.into()),
        chrome: workspace.claude_in_chrome,
        guidelines,
    }))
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
        let mut by_session = HashMap::new();
        let mut ordered = Vec::new();
        let mut admitted = HashMap::new();
        for workspace in agent_workspaces(&workspaces) {
            let row = json!({"id": workspace.name, "name": workspace.name});
            ordered.push(row.clone());
            admitted.insert(workspace.name.as_str(), (workspace, row.clone()));
            for tab in &workspace.tabs {
                let Some(id) = &tab.chat_session_id else {
                    continue;
                };
                if is_agent_claude_tab(tab)
                    && tab.session_uid.as_ref().is_some_and(|uid| !uid.is_empty())
                    && workspace_cwd(&tab.dir, &workspace.dir, &workspace.repos).is_ok()
                {
                    by_session.entry(id.clone()).or_insert_with(|| row.clone());
                }
            }
        }
        let mut by_chat = HashMap::new();
        let running: Vec<_> = self
            .chats
            .list()
            .into_iter()
            .filter(|chat| {
                let Some((workspace, row)) = admitted.get(chat.workspace.as_str()) else {
                    return false;
                };
                if workspace_cwd(&chat.cwd, &workspace.dir, &workspace.repos).is_err() {
                    return false;
                }
                by_chat.insert(chat.chat_id.clone(), row.clone());
                if let Some(id) = &chat.claude_session_id {
                    // Runtime ownership wins over an older saved tab identity.
                    by_session.insert(id.clone(), row.clone());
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

    fn index(&self, catalog: &Catalog) -> Result<Vec<ChatIndexEntry>, String> {
        let entries: Vec<_> = crate::find::shared_local_index(&self.transcript_home)
            .refresh()?
            .entries
            .iter()
            .filter(|entry| {
                entry.backend == crate::chats::ChatBackend::Claude
                    && catalog.by_session.contains_key(&entry.id)
            })
            .cloned()
            .collect();
        for entry in entries.iter().rev() {
            self.chats
                .record_transcript_path(&entry.id, entry.path.clone());
        }
        Ok(entries)
    }
}

// Filename-matched fallback for a running session not resolved by an index yet.
// Parse only candidates, preserving the index's message-recency ordering.
fn locate_transcript(home: &Path, session: &str) -> Result<Option<PathBuf>, String> {
    if session.is_empty()
        || !session
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("invalid session id".into());
    }
    let projects = home.join(".claude/projects");
    let dirs = match std::fs::read_dir(&projects) {
        Ok(dirs) => dirs,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("read transcript projects: {e}")),
    };
    let mut candidates = Vec::new();
    for dir in dirs {
        let dir = dir
            .map_err(|e| format!("read transcript project: {e}"))?
            .path();
        if dir.is_dir() {
            candidates.push(dir.join(format!("{session}.jsonl")));
        }
    }
    candidates.reverse();
    candidates.insert(0, projects.join(format!("{session}.jsonl")));
    let mut newest = None;
    for path in candidates {
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() => {
                if let Some(entry) = crate::find::index::claude_session_entry(&path) {
                    if newest
                        .as_ref()
                        .is_none_or(|(mtime, _)| entry.mtime > *mtime)
                    {
                        newest = Some((entry.mtime, path));
                    }
                }
            }
            Ok(_) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(format!("stat transcript: {e}")),
        }
    }
    Ok(newest.map(|(_, path)| path))
}

impl PhoneHost for AgentPhoneHost {
    fn recordings_dir(&self) -> Option<PathBuf> {
        Some(self.recordings.clone())
    }

    fn listing(&self) -> Result<Value, String> {
        let catalog = self.catalog()?;
        let index = self.index(&catalog)?;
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
        let runtime = catalog
            .running
            .iter()
            .find(|chat| chat.chat_id == id || chat.claude_session_id.as_deref() == Some(id));
        let session = runtime
            .and_then(|chat| chat.claude_session_id.as_deref())
            .unwrap_or(id);
        if runtime.is_some() {
            let owner = crate::find::shared_local_index(&self.transcript_home);
            // A published index path takes precedence over an older registry
            // entry, including duplicate IDs whose newest transcript changed.
            let path = owner
                .claude_session_path(session)
                .or_else(|| self.chats.transcript_path(session));
            let path = match path {
                Some(path) if path.is_file() => Some(path),
                _ => locate_transcript(&self.transcript_home, session)?,
            };
            if let Some(path) = path {
                self.chats.record_transcript_path(session, path.clone());
                return phone_http::history_events_from_path(&path).map(Some);
            }
            return Ok(None);
        }
        let index = self.index(&catalog)?;
        // Match the app's bounded recent authority, while keeping running
        // sessions readable even when they are older than the recent window.
        let entry = index
            .iter()
            .take(phone_http::RECENT_CHATS)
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
        let Ok(workspaces) = local_workspaces(&self.workspace_root) else {
            return false;
        };
        let mut matching = workspaces
            .iter()
            .filter(|workspace| workspace.name == chat.workspace());
        matching.next().is_some_and(|workspace| {
            matching.next().is_none()
                && chat
                    .cwd()
                    .to_str()
                    .is_some_and(|cwd| workspace_cwd(cwd, &workspace.dir, &workspace.repos).is_ok())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::claude_chats::ChatMetadata;
    use super::*;
    use crate::{chat::types::HarnessCommand, harness::claude::ClaudeSessionConfig};

    #[test]
    fn running_locator_chooses_newest_duplicate_and_rejects_traversal() {
        let home = tempfile::tempdir().unwrap();
        let old = home.path().join(".claude/projects/old/session.jsonl");
        let new = home.path().join(".claude/projects/new/session.jsonl");
        for path in [&old, &new] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, json!({"type":"user","cwd":home.path(),"message":{"role":"user","content":"fixture"}}).to_string()).unwrap();
        }
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        assert_eq!(
            locate_transcript(home.path(), "session").unwrap(),
            Some(new.clone())
        );
        assert!(locate_transcript(home.path(), "../session").is_err());
        // Filesystem recency can differ from the index's message recency.
        for (path, timestamp) in [
            (&old, "2026-02-01T00:00:00Z"),
            (&new, "2026-01-01T00:00:00Z"),
        ] {
            std::fs::write(path, json!({"type":"user","cwd":home.path(),"timestamp":timestamp,"message":{"role":"user","content":"fixture"}}).to_string()).unwrap();
        }
        let snapshot = crate::find::shared_local_index(home.path())
            .refresh()
            .unwrap();
        assert_eq!(
            locate_transcript(home.path(), "session").unwrap().as_ref(),
            Some(&snapshot.entries[0].path)
        );
        assert_eq!(snapshot.entries[0].path, old);
    }

    #[tokio::test]
    async fn workspace_catalog_scopes_recent_and_history_by_session_ownership() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let outside_tab_dir = {
            let link = root.path().join("outside");
            std::os::unix::fs::symlink(outside.path(), &link).unwrap();
            link
        };
        #[cfg(not(unix))]
        let outside_tab_dir = outside.path().to_path_buf();
        let project = root.path().join(".claude/projects/fixture");
        std::fs::create_dir_all(&project).unwrap();
        for id in [
            "saved",
            "missing-uid",
            "outside-root",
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
        let tab = |id: &str| json!({"dir": root.path(), "tab_kind":"agent", "agent_config":{"backend":"claude", "model":"fixture"}, "chat_session_id":id, "agent_local":true, "session_uid":uuid::Uuid::new_v4().to_string()});
        let mut registered = tab("saved");
        registered.as_object_mut().unwrap().remove("agent_local");
        registered["agent_chat_session_id"] = json!("registered-handle");
        let mut missing_uid = tab("missing-uid");
        missing_uid.as_object_mut().unwrap().remove("session_uid");
        let mut outside_tab = tab("outside-root");
        outside_tab["dir"] = json!(outside_tab_dir);
        let mut app_tab = tab("app-hosted");
        app_tab["agent_local"] = json!(false);
        let mut mirror_tab = tab("mirror");
        mirror_tab["agent_local"] = json!(false);
        mirror_tab["agent_chat_session_id"] = json!("foreign-handle");
        let file = json!({"active_workspace":0, "workspaces":[
            {"name":"Second", "abbrev":"S", "color":"blue", "dir":root.path(), "run_chats_in_agent":true, "tabs":[]},
            {"name":"First", "abbrev":"F", "color":"blue", "dir":root.path(), "run_chats_in_agent":true, "tabs":[registered, missing_uid, outside_tab, app_tab, mirror_tab, {"dir":root.path(), "chat_session_id":"terminal"}]},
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
            ("owner-outside", "First"),
        ] {
            let config = ClaudeSessionConfig {
                cwd: if id == "owner-outside" {
                    outside.path().into()
                } else {
                    root.path().into()
                },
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
        let host = Arc::new(AgentPhoneHost::new(
            registry.clone(),
            root.path().join("recordings"),
            root.path().into(),
            root.path().into(),
        ));
        let listing = host.listing().unwrap();
        assert_eq!(
            listing["workspaces"],
            json!([{"id":"Second", "name":"Second"}, {"id":"First", "name":"First"}, {"id":"Disabled", "name":"Disabled"}])
        );
        let running = listing["running"].as_array().unwrap();
        assert_eq!(running.len(), 2);
        assert!(host.attach("owner-outside", None).is_none());
        for (chat, workspace) in [("running", "Second"), ("hidden", "Disabled")] {
            assert!(running
                .iter()
                .any(|row| { row["chat_id"] == chat && row["workspace"]["id"] == workspace }));
        }
        let recent = listing["recent"].as_array().unwrap();
        assert!(recent.iter().all(|r| r["session_id"] != "missing-uid"));
        assert!(recent.iter().all(|r| r["session_id"] != "outside-root"));
        assert_eq!(recent.len(), 3);
        assert!(host.history("disabled").unwrap().is_some());
        assert!(recent
            .iter()
            .any(|r| r["session_id"] == "saved" && r["workspace"]["id"] == "First"));
        assert!(recent
            .iter()
            .any(|r| r["session_id"] == "running" && r["workspace"]["id"] == "Second"));
        assert!(host.history("saved").unwrap().is_some());
        let owner = crate::find::shared_local_index(root.path());
        let before = owner.refresh().unwrap().generation;
        let full = host.history("running").unwrap().unwrap();
        let expected =
            phone_http::history_events_from_path(&project.join("running.jsonl")).unwrap();
        assert_eq!(
            full, expected,
            "running history retains the full wire payload"
        );
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let slow = owner.clone();
        let walking = std::thread::spawn(move || slow.test_refresh_paused(started_tx, release_rx));
        started_rx.recv().unwrap();
        let passes = owner.passes_started();
        let reader = host.clone();
        let (history_tx, history_rx) = std::sync::mpsc::channel();
        let history =
            std::thread::spawn(move || history_tx.send(reader.history("running")).unwrap());
        let result = history_rx.recv_timeout(std::time::Duration::from_secs(1));
        // Always release the fixture worker, including on a regression.
        release_tx.send(()).unwrap();
        walking.join().unwrap();
        history.join().unwrap();
        assert_eq!(
            result
                .expect("known running history must not wait for an unrelated walk")
                .unwrap()
                .unwrap(),
            expected
        );
        assert_eq!(
            owner.passes_started(),
            passes,
            "history starts no index pass"
        );
        assert!(registry.transcript_path("running").is_some());
        assert_eq!(owner.refresh().unwrap().generation, before);
        for id in [
            "missing-uid",
            "outside-root",
            "terminal",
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
