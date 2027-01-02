use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Arc,
};

use gitterm_core::{
    find::{
        chat_pages::Page,
        publication::{Scope, Snapshot},
    },
    remote::phone::agent_host::workspace_checkout_dirs,
    workspace_config::fold_worktree_checkout_path,
};
use tokio_util::sync::CancellationToken;

use super::{
    native::{Chat, History, Provider},
    Catalog, LocalHost,
};
use crate::agentd::workspace_catalog;

const MAX_PARENTS: usize = 16;
const CANNOT_READ: &str = "History index is unavailable or its query budget was reached";
const NOT_FOUND: &str = "Chat was not found in the selected workspace";

pub(super) struct NativeScope<'a> {
    local: &'a LocalHost,
    find: &'a Snapshot,
    catalog: &'a Catalog<'a>,
    revision: &'a Arc<workspace_catalog::Snapshot>,
    workspace: &'a str,
    roots: Vec<PathBuf>,
}

#[derive(Default)]
pub(super) struct Recent {
    pub chats: Vec<(Chat, Option<String>)>,
    pub capped: bool,
    pub transcript_unavailable: bool,
}

impl<'a> NativeScope<'a> {
    pub(super) fn new(
        local: &'a LocalHost,
        find: &'a Snapshot,
        catalog: &'a Catalog<'a>,
        revision: &'a Arc<workspace_catalog::Snapshot>,
        scope: &'a Scope,
    ) -> Option<Self> {
        let Scope::Workspace(uid) = scope else {
            return None;
        };
        let workspace = catalog.workspace(uid).ok()?;
        Some(Self {
            local,
            find,
            catalog,
            revision,
            workspace: uid,
            roots: workspace_checkout_dirs(&workspace.dir, &workspace.repos).collect(),
        })
    }

    pub(super) fn recent(
        &self,
        provider: Provider,
        stopped: &CancellationToken,
    ) -> Result<Recent, &'static str> {
        let Some(history) = History::open(&self.find.transcript_home, provider, stopped)? else {
            return Ok(Recent::default());
        };
        let (rows, capped) = history.recent().map_err(|_| CANNOT_READ)?;
        let mut visible = Vec::new();
        let mut transcript_unavailable = false;
        for chat in rows {
            if stopped.is_cancelled() {
                return Err("Chat history is unavailable on this agent");
            }
            let Ok(Some(session)) = self.visible(&history, &chat) else {
                continue;
            };
            match history.transcript(&chat.id) {
                Ok(_) => visible.push((chat, session)),
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(_) => transcript_unavailable = true,
            }
        }
        self.verify(&history)?;
        Ok(Recent {
            chats: visible,
            capped,
            transcript_unavailable,
        })
    }

    pub(super) fn read(
        &self,
        history: &History,
        id: &str,
        cursor: Option<u64>,
        size: usize,
        stopped: &CancellationToken,
    ) -> Result<(Chat, Page), &'static str> {
        let chat = history
            .chat(id)
            .map_err(|_| CANNOT_READ)?
            .ok_or(NOT_FOUND)?;
        if self.visible(history, &chat).ok().flatten().is_none() {
            return Err(NOT_FOUND);
        }
        self.verify(history)?;
        let page = history.read(id, cursor, size)?;
        if stopped.is_cancelled() {
            return Err("Chat history is unavailable on this agent");
        }
        if self.visible(history, &chat).ok().flatten().is_none() {
            return Err(NOT_FOUND);
        }
        self.verify(history)?;
        Ok((chat, page))
    }

    fn verify(&self, history: &History) -> Result<(), &'static str> {
        if !self.local.acp_catalog_current(self.revision) {
            return Err("Workspace catalog changed during the history read. Retry the request.");
        }
        history.verify()
    }

    // Some(None) is visible by folder or by an owner with no running tab.
    fn visible(
        &self,
        history: &History,
        chat: &Chat,
    ) -> Result<Option<Option<String>>, &'static str> {
        let claim = self
            .catalog
            .history_claim(self.local, history.provider.acp(), &chat.id)?;
        let session = claim.as_ref().and_then(|claim| claim.session_uid.clone());
        let listed = self.revision.listed_chat_owner(&chat.id);
        let direct_owner =
            listed.or_else(|| claim.as_ref().map(|claim| claim.workspace_uid.as_str()));
        let inherited = if direct_owner.is_none() {
            self.parent_owner(history, chat.parent.clone())?
        } else {
            None
        };
        let owner = direct_owner.or(inherited.as_deref());
        Ok(in_workspace(owner, self.workspace, &chat.folders, &self.roots).then_some(session))
    }

    fn parent_owner(
        &self,
        history: &History,
        mut parent: Option<String>,
    ) -> Result<Option<String>, &'static str> {
        // Parent links are provider metadata. Never treat a missing parent
        // or an unresolvable chain as evidence that a conversation is unowned.
        for _ in 0..MAX_PARENTS {
            let Some(id) = parent else { return Ok(None) };
            if !history.provider.valid_id(&id) {
                return Err("Invalid history parent identity");
            }
            if let Some(uid) = self.revision.listed_chat_owner(&id) {
                return Ok(Some(uid.to_owned()));
            }
            if let Some(claim) =
                self.catalog
                    .history_claim(self.local, history.provider.acp(), &id)?
            {
                return Ok(Some(claim.workspace_uid));
            }
            parent = history
                .chat(&id)
                .map_err(|_| CANNOT_READ)?
                .ok_or("History parent metadata is unavailable")?
                .parent;
        }
        Err("History parent limit reached")
    }
}

fn in_workspace(owner: Option<&str>, uid: &str, folders: &[PathBuf], roots: &[PathBuf]) -> bool {
    if let Some(owner) = owner {
        return owner == uid;
    }
    !folders.is_empty()
        && folders.iter().all(|folder| {
            let Some(dir) = canonical_folder(folder) else {
                return false;
            };
            roots.iter().any(|root| dir.starts_with(root)) || {
                let main_checkout = fold_worktree_checkout_path(&dir);
                roots.iter().any(|root| main_checkout.starts_with(root))
            }
        })
}

fn canonical_folder(folder: &Path) -> Option<PathBuf> {
    if !folder.is_absolute() {
        return None;
    }
    let dir = fs::canonicalize(folder).ok()?;
    dir.is_dir().then_some(dir)
}
