use std::{collections::HashMap, time::Duration};

use gitterm_core::{
    chats::{ChatRef, ChatScope},
    find::state::{Filter, Machine},
    remote::{client::RemoteAgentBackend, find::Keystrokes, protocol::v6 as pb, repo::Code},
};
use gpui::{App, Context, Task, Window};

use super::agent;
use crate::Shell;

#[derive(Default)]
pub(crate) struct Searches {
    hosts: HashMap<Machine, Search>,
    next_generation: u64,
    remote_access: HashMap<String, RemoteFindAccess>,
    pub(super) access_watch: Option<Task<()>>,
    pub(super) access_query: Option<Task<()>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RemoteFindAccess {
    Connecting { exact: bool },
    Connected { find: bool, exact: bool },
    Unreachable,
}

impl RemoteFindAccess {
    fn exact(self) -> bool {
        matches!(
            self,
            Self::Connecting { exact: true } | Self::Connected { exact: true, .. }
        )
    }
}

pub(crate) struct RemoteFindChanged;
impl gpui::EventEmitter<RemoteFindChanged> for Shell {}

struct Search {
    scope: pb::FindScope,
    count_only: bool,
    watch_host: bool,
    generation: u64,
    pending_revision: Option<pb::FindRevision>,
    shown_revision: Option<pb::FindRevision>,
    filter: Option<Filter>,
    links: Vec<Link>,
    cursor: Option<pb::FindCursor>,
    pages: usize,
    stale: bool,
    keystrokes: Keystrokes,
    query: Option<Task<()>>,
    query_version: u64,
    watch: Option<Task<()>>,
}

pub(super) struct Link {
    pub(super) chat_id: String,
    pub(super) workspace_uid: Option<String>,
}

pub(crate) struct ExactAccess(pub(crate) Result<RemoteAgentBackend, String>);

impl gpui::Global for ExactAccess {}

pub(super) fn set_exact_access(cx: &mut App, access: Result<RemoteAgentBackend, String>) {
    if cx
        .try_global::<ExactAccess>()
        .is_none_or(|old| !same_access(&old.0, &access))
    {
        cx.set_global(ExactAccess(access));
    }
}

pub(crate) fn same_access(
    previous: &Result<RemoteAgentBackend, String>,
    next: &Result<RemoteAgentBackend, String>,
) -> bool {
    match (previous, next) {
        (Err(previous), Err(next)) => previous == next,
        (Ok(previous), Ok(next)) => same_backend(previous, next),
        _ => false,
    }
}

pub(crate) fn same_backend(previous: &RemoteAgentBackend, next: &RemoteAgentBackend) -> bool {
    // The enrolled local route lasts for the lifetime of this desktop.
    let previous = previous.config();
    let next = next.config();
    previous.remote_id == next.remote_id && previous.endpoint == next.endpoint
}

pub(crate) const UNAVAILABLE: &str = "This Mac's agent is unavailable";

pub(crate) fn backend(cx: &App, machine: &Machine) -> Result<RemoteAgentBackend, String> {
    if machine.is_none()
        && let Some(capable) = cx.try_global::<ExactAccess>()
    {
        return capable.0.clone();
    }
    #[cfg(test)]
    if let Some(fixture) = cx.try_global::<crate::repo_client::FixtureScope>() {
        return Ok(fixture.0.backend.clone());
    }
    let session = cx
        .try_global::<crate::stage4_live::Stage4Live>()
        .and_then(crate::stage4_live::Stage4Live::agent_session)
        .ok_or(UNAVAILABLE)?;
    if machine.is_none() && !session.has_capability(gitterm_core::remote::find::EXACT_CAPABILITY) {
        return Err("Update agent".into());
    }
    Ok(session.stage7_backend(machine.clone()))
}

impl Searches {
    #[cfg(test)]
    pub(super) fn local_revision(&self) -> Option<&pb::FindRevision> {
        self.hosts.get(&None)?.shown_revision.as_ref()
    }

    #[cfg(test)]
    pub(super) fn watch_generation(&self, machine: &Machine) -> u64 {
        self.hosts[machine].generation
    }

    pub(super) fn route(&self, id: &ChatRef) -> Option<&Link> {
        self.hosts
            .get(&id.remote_id)?
            .links
            .iter()
            .find(|link| link.chat_id == id.id)
    }

    #[cfg(test)]
    pub(super) fn watch_count(&self) -> usize {
        self.hosts
            .values()
            .filter(|search| search.watch.is_some())
            .count()
    }
}

impl Shell {
    pub(crate) fn note_find_remote_connection(&mut self, id: &str, cx: &mut Context<Self>) {
        use crate::remote_shell::Connection;
        use gitterm_core::remote::find::{CAPABILITY, EXACT_CAPABILITY};
        let previous = self.find_searches.remote_access.get(id).copied();
        let access = match self.remote.connections.get(id) {
            Some(Connection::Connecting) => RemoteFindAccess::Connecting {
                exact: previous.is_some_and(RemoteFindAccess::exact),
            },
            Some(Connection::Connected { capabilities }) => RemoteFindAccess::Connected {
                find: capabilities.iter().any(|cap| cap == CAPABILITY),
                exact: capabilities.iter().any(|cap| cap == EXACT_CAPABILITY),
            },
            Some(Connection::Unreachable | Connection::UpdateAgent) | None => {
                RemoteFindAccess::Unreachable
            }
        };
        if previous != Some(access) {
            self.find_searches.remote_access.insert(id.into(), access);
            cx.emit(RemoteFindChanged);
        }
    }

    pub(crate) fn find_backend(
        &self,
        cx: &App,
        machine: &Machine,
    ) -> Result<RemoteAgentBackend, String> {
        if let Some(host) = machine {
            match self.remote.connections.get(host) {
                Some(crate::remote_shell::Connection::Connected { capabilities })
                    if capabilities
                        .iter()
                        .any(|cap| cap == gitterm_core::remote::find::EXACT_CAPABILITY) => {}
                Some(crate::remote_shell::Connection::Connected { .. }) => {
                    return Err("Update agent".into());
                }
                Some(crate::remote_shell::Connection::UpdateAgent) => {
                    return Err(crate::remote_shell::UPDATE_LOCAL_AGENT.into());
                }
                Some(crate::remote_shell::Connection::Connecting)
                    if self
                        .find_searches
                        .remote_access
                        .get(host)
                        .copied()
                        .is_some_and(RemoteFindAccess::exact) => {}
                _ => return Err("Agent unavailable".into()),
            }
        }
        backend(cx, machine)
    }

    pub(crate) fn find_visible(&self, cx: &App) -> bool {
        self.active_workspace(cx).is_some_and(|id| {
            let regions = &self.workspace(id).store.regions;
            regions.sidebar_mode == crate::SidebarMode::Find
                && !regions.sidebar_collapsed
                && !self.usage_open
                && !self.plans_open
        })
    }

    pub(super) fn sync_find_searches(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.find_visible(cx) {
            for search in self.find_searches.hosts.values_mut() {
                search.watch = None;
                if search.query.take().is_some() {
                    search.shown_revision = None;
                    search.query_version += 1;
                }
            }
            return;
        }
        let Some(executor) = self.owner.read(cx).repo_executor() else {
            return;
        };
        let filter = self.find_state.borrow().filter().clone();
        let mut targets = Vec::new();
        let count_wider = !filter.query.is_empty() && filter.scope != ChatScope::Everywhere;
        match filter.scope {
            ChatScope::Workspace => {
                let workspace = self.active(cx).workspace.id;
                let saved = self.owner.read(cx).iced_workspace(workspace);
                let uid = saved.as_ref().and_then(|saved| match &saved.location {
                    Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent {
                        workspace_id,
                        ..
                    }) => Some(workspace_id.clone()),
                    _ => saved.workspace_uid.clone(),
                });
                if let Some(uid) = uid {
                    targets.push((filter.machine.clone(), agent::workspace_scope(uid), false));
                } else if let Some(root) = &filter.workspace_root {
                    targets.push((
                        filter.machine.clone(),
                        pb::FindScope {
                            partition: Some(pb::find_scope::Partition::Checkout(
                                root.to_string_lossy().into_owned(),
                            )),
                        },
                        false,
                    ));
                }
            }
            ChatScope::Machine => {
                targets.push((filter.machine.clone(), agent::host_scope(), false))
            }
            ChatScope::Everywhere => {
                targets.push((None, agent::host_scope(), false));
                targets.extend(
                    self.configured_remotes()
                        .iter()
                        .map(|remote| (Some(remote.id.clone()), agent::host_scope(), false)),
                );
            }
        }
        if count_wider {
            let machines = std::iter::once(None).chain(
                self.configured_remotes()
                    .iter()
                    .map(|host| Some(host.id.clone())),
            );
            targets.extend(
                machines
                    .filter(|machine| *machine != filter.machine)
                    .map(|machine| (machine, agent::host_scope(), true)),
            );
        }
        self.find_searches.hosts.retain(|machine, search| {
            targets.iter().any(|(target, scope, count_only)| {
                machine == target
                    && *scope == search.scope
                    && search.count_only == *count_only
                    && search.watch_host == count_wider
            })
        });
        for (machine, scope, count_only) in targets {
            let backend = match self.find_backend(cx, &machine) {
                Ok(backend) => backend,
                Err(error) => {
                    self.find_searches.hosts.remove(&machine);
                    if !count_only
                        && self
                            .find_state
                            .borrow_mut()
                            .set_agent_results(machine, Err(stale_message(error)))
                    {
                        self.notify_find_result(cx);
                    }
                    continue;
                }
            };
            if self
                .find_searches
                .hosts
                .get(&machine)
                .is_none_or(|search| search.watch.is_none())
            {
                self.start_find_watch(
                    machine.clone(),
                    scope,
                    (count_only, count_wider),
                    backend,
                    &executor,
                    window,
                    cx,
                );
            }
            if self
                .find_searches
                .hosts
                .get(&machine)
                .and_then(|search| search.filter.as_ref())
                != Some(&filter)
            {
                self.start_find_query(machine, filter.clone(), false, window, cx);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_find_watch(
        &mut self,
        machine: Machine,
        scope: pb::FindScope,
        (count_only, watch_host): (bool, bool),
        backend: RemoteAgentBackend,
        executor: &tokio::runtime::Runtime,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.find_searches.next_generation += 1;
        let generation = self.find_searches.next_generation;
        let watch_scope = if watch_host {
            agent::host_scope()
        } else {
            scope.clone()
        };
        let (watch, mut updates) = agent::stream(executor.handle(), move || {
            agent::watch(backend.clone(), watch_scope.clone())
        });
        let host = machine.clone();
        let delivery = cx.spawn_in(window, async move |shell, cx| {
            let _watch = watch;
            while let Some(update) = updates.recv().await {
                if shell
                    .update_in(cx, |shell, window, cx| {
                        shell.find_watch_updated(&host, generation, update, window, cx)
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        let search = self
            .find_searches
            .hosts
            .entry(machine)
            .or_insert_with(|| Search {
                scope,
                count_only,
                watch_host,
                generation,
                pending_revision: None,
                shown_revision: None,
                filter: None,
                links: vec![],
                cursor: None,
                pages: 1,
                stale: false,
                keystrokes: Keystrokes::default(),
                query: None,
                query_version: 0,
                watch: None,
            });
        search.generation = generation;
        search.watch = Some(delivery);
    }

    fn find_watch_updated(
        &mut self,
        machine: &Machine,
        generation: u64,
        update: Result<pb::FindWatchEvent, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(search) = self
            .find_searches
            .hosts
            .get_mut(machine)
            .filter(|search| search.generation == generation && search.watch.is_some())
        else {
            return;
        };
        match update {
            Ok(event) if search.stale || search.shown_revision != event.revision => {
                search.pending_revision = event.revision;
                if search.query.is_none() {
                    let filter = self.find_state.borrow().filter().clone();
                    self.start_find_query(machine.clone(), filter, false, window, cx);
                }
            }
            Ok(_) => {}
            Err(error) => {
                search.stale = true;
                if !search.count_only
                    && self
                        .find_state
                        .borrow_mut()
                        .set_agent_results(machine.clone(), Err(stale_message(error)))
                {
                    self.notify_find_result(cx);
                }
            }
        }
    }

    fn start_find_query(
        &mut self,
        machine: Machine,
        filter: Filter,
        more: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Ok(backend) = self.find_backend(cx, &machine) else {
            return;
        };
        let Some(search) = self.find_searches.hosts.get_mut(&machine) else {
            return;
        };
        let changed = search.filter.as_ref() != Some(&filter);
        let typed = search
            .filter
            .as_ref()
            .is_some_and(|previous| previous.query != filter.query);
        if changed {
            search.pages = 1;
            search.cursor = None;
            search.pending_revision = None;
        }
        let cursor = if more { search.cursor.clone() } else { None };
        if more && (cursor.is_none() || search.query.is_some() || search.stale) {
            return;
        }
        let pages = if more { 1 } else { search.pages };
        search.filter = Some(filter.clone());
        let generation = search.generation;
        search.query_version += 1;
        let query_version = search.query_version;
        let delay = if machine.is_some() && typed && !more {
            search.keystrokes.delay(std::time::Instant::now())
        } else {
            Duration::ZERO
        };
        let request = pb::FindQueryRequest {
            scope: Some(search.scope.clone()),
            text: filter.query.clone(),
            backends: filter
                .backend
                .map(|backend| backend.label().into())
                .into_iter()
                .collect(),
            page_size: if search.count_only {
                1
            } else {
                agent::PAGE_SIZE
            },
            count_wider: !more && search.watch_host,
            cursor,
            ..Default::default()
        };
        let Some(executor) = self.owner.read(cx).repo_executor() else {
            return;
        };
        // Drop the previous delivery before starting the next one, which
        // aborts its tonic call and sends cancellation through the relay.
        search.query.take();
        let job = agent::Job(executor.spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            agent::query(&backend, request, pages).await
        }));
        search.query = Some(cx.spawn_in(window, async move |shell, cx| {
            let mut job = job;
            let Ok(result) = (&mut job.0).await else {
                return;
            };
            _ = shell.update_in(cx, |shell, window, cx| {
                shell.find_query_finished(
                    machine,
                    (generation, query_version),
                    filter,
                    more,
                    result,
                    window,
                    cx,
                );
            });
        }));
    }

    #[allow(clippy::too_many_arguments)]
    fn find_query_finished(
        &mut self,
        machine: Machine,
        (generation, query_version): (u64, u64),
        filter: Filter,
        more: bool,
        result: Result<agent::QueryPage, Box<gitterm_core::remote::repo::Status>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(search) = self.find_searches.hosts.get_mut(&machine).filter(|search| {
            search.generation == generation && search.query_version == query_version
        }) else {
            return;
        };
        search.query = None;
        if *self.find_state.borrow().filter() != filter {
            search.filter = None;
            return;
        }
        let mut counts_changed = false;
        let result = match result {
            Ok(page) => {
                search.stale = false;
                search.cursor = if search.count_only { None } else { page.next };
                search.shown_revision = page.revision;
                if !more {
                    counts_changed = self.find_state.borrow_mut().set_agent_match_counts(
                        machine.clone(),
                        page.counts.map(|counts| (counts.in_scope, counts.on_host)),
                    );
                }
                if search.count_only {
                    None
                } else {
                    if !more {
                        search.links.clear();
                    }
                    let rows = page
                        .rows
                        .into_iter()
                        .map(|row| {
                            search.links.push(Link {
                                chat_id: row.chat.id.clone(),
                                workspace_uid: row.workspace_uid,
                            });
                            row.chat
                        })
                        .collect();
                    if more {
                        search.pages += 1;
                        self.find_state
                            .borrow_mut()
                            .append_agent_results(&machine, rows);
                        None
                    } else {
                        Some(Ok((filter.clone(), rows)))
                    }
                }
            }
            Err(error)
                if error.code() == Code::Unavailable
                    && error.message() == gitterm_core::remote::find::UNPUBLISHED
                    && !self.find_state.borrow().has_agent_results(&machine) =>
            {
                None
            }
            Err(error) if error.code() == Code::Aborted && more => {
                self.start_find_query(machine, filter, false, window, cx);
                return;
            }
            Err(error) => {
                search.stale = true;
                (!search.count_only)
                    .then(|| Err(stale_message(gitterm_core::remote::repo::message(*error))))
            }
        };
        let follow = search.pending_revision.take().is_some_and(|pending| {
            search.shown_revision.as_ref().is_none_or(|shown| {
                shown.agent_epoch != pending.agent_epoch || shown.seq < pending.seq
            })
        });
        let changed = result.is_some_and(|result| {
            self.find_state
                .borrow_mut()
                .set_agent_results(machine.clone(), result)
        });
        if changed || more || counts_changed {
            self.notify_find_result(cx);
        }
        if follow {
            self.start_find_query(machine, filter, false, window, cx);
        }
    }

    pub(super) fn find_next_page(
        &mut self,
        machine: Machine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let filter = self.find_state.borrow().filter().clone();
        self.start_find_query(machine, filter, true, window, cx);
    }

    fn notify_find_result(&self, cx: &mut Context<Self>) {
        let Some(views) = self.find_views.get(&self.find_owner(cx)) else {
            return;
        };
        let ranking_target = self
            .find_searches
            .hosts
            .get(&None)
            .filter(|search| !search.count_only && !search.stale)
            .map(|search| (search.scope.clone(), search.shown_revision.clone()));
        let more = self
            .find_searches
            .hosts
            .iter()
            .filter(|(_, search)| !search.stale && search.cursor.is_some())
            .map(|(machine, _)| machine.clone())
            .collect();
        views.sidebar.update(cx, |sidebar, cx| {
            sidebar.agent_results_changed(more, ranking_target, cx)
        });
    }
}

pub(super) fn stale_message(error: String) -> String {
    if error == "Update agent" {
        error
    } else {
        format!("Find results are stale · {error}")
    }
}
