use super::{LivePrs, SavedFactsChange, Snapshot};
use crate::local_agent::LocalAgentLink;
use gitterm_core::{
    merge_plan::MergePlan,
    prs::WatchedPr,
    remote::client::{PrRevision, WatchPrsEvent, pr_change::Change},
    work::pr_watch::PullRequestGroup,
};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

type Positions = HashMap<String, HashMap<String, Vec<(usize, usize)>>>;

#[derive(Default)]
struct Projection {
    positions: Positions,
    row_json: HashMap<String, String>,
    plan_json: HashMap<String, String>,
}

enum Update {
    Row(String, Option<(String, Box<WatchedPr>)>),
    Workspace(String, Vec<(String, String, Vec<String>)>),
    Plan(String, Option<(String, MergePlan)>),
    Account(String, Option<String>),
    Status(Option<String>, Option<String>),
    Fact(gitterm_core::chats::ChatBackend, String),
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Publication {
    #[default]
    Unchanged,
    CheckTime,
    Rendered,
}

fn rendered_pr_eq(pr: &WatchedPr, other: &WatchedPr) -> bool {
    let WatchedPr {
        key,
        snapshot,
        etags,
        reported,
        news,
        unseen_comments,
        checked_at: _,
        error,
    } = pr;
    *key == other.key
        && *snapshot == other.snapshot
        && *etags == other.etags
        && *reported == other.reported
        && *news == other.news
        && *unseen_comments == other.unseen_comments
        && *error == other.error
}

fn compare_snapshot(next: &Snapshot, previous: &Snapshot) -> Publication {
    if next == previous {
        return Publication::Unchanged;
    }
    let same_rows = next.watch.prs.len() == previous.watch.prs.len()
        && next.watch.prs.iter().all(|(id, pr)| {
            previous
                .watch
                .prs
                .get(id)
                .is_some_and(|old| rendered_pr_eq(pr, old))
        });
    let same_groups = next.groups.len() == previous.groups.len()
        && next.groups.iter().all(|(id, groups)| {
            previous.groups.get(id).is_some_and(|old| {
                groups.len() == old.len()
                    && groups.iter().zip(old).all(|(group, old)| {
                        group.root == old.root
                            && group.title == old.title
                            && group
                                .prs
                                .iter()
                                .map(|pr| &pr.key)
                                .eq(old.prs.iter().map(|pr| &pr.key))
                    })
            })
        });
    if same_rows
        && same_groups
        && next.plans == previous.plans
        && next.accounts == previous.accounts
        && next.logins == previous.logins
        && next.error == previous.error
        && next.offline == previous.offline
    {
        Publication::CheckTime
    } else {
        Publication::Rendered
    }
}

fn decode<T: serde::de::DeserializeOwned>(
    json: String,
    label: &str,
) -> Result<(String, T), String> {
    #[cfg(test)]
    crate::roster_sync_tests::PR_PARSES.set(crate::roster_sync_tests::PR_PARSES.get() + 1);
    let value = serde_json::from_str(&json).map_err(|error| format!("Read {label}: {error}"))?;
    Ok((json, value))
}

impl Projection {
    fn prepare(&self, events: Vec<WatchPrsEvent>) -> Result<Vec<Update>, String> {
        let mut updates = Vec::new();
        for change in events.into_iter().flat_map(|event| event.changes) {
            let update = match change.change {
                Some(Change::Pr(row)) => {
                    if row.row_json.as_ref() == self.row_json.get(&row.id) {
                        continue;
                    }
                    Update::Row(
                        row.id,
                        row.row_json
                            .map(|json| decode(json, "PR row"))
                            .transpose()?,
                    )
                }
                Some(Change::Workspace(row)) => Update::Workspace(
                    row.layout_key,
                    row.groups
                        .into_iter()
                        .map(|group| (group.root, group.title, group.pr_ids))
                        .collect(),
                ),
                Some(Change::Plan(row)) => {
                    if row.plan_json.as_ref() == self.plan_json.get(&row.root) {
                        continue;
                    }
                    Update::Plan(
                        row.root,
                        row.plan_json
                            .map(|json| decode(json, "merge plan"))
                            .transpose()?,
                    )
                }
                Some(Change::Account(row)) => Update::Account(row.owner, row.login),
                Some(Change::Status(row)) => Update::Status(row.active_login, row.error),
                Some(Change::FactsChanged(id)) => {
                    let backend = gitterm_core::chats::ChatBackend::from_label(&id.provider)
                        .ok_or("PR stream sent an unknown chat fact provider")?;
                    Update::Fact(backend, id.conversation_id)
                }
                None => continue,
            };
            updates.push(update);
        }
        Ok(updates)
    }

    fn apply(&mut self, snapshot: &mut Snapshot, updates: Vec<Update>) -> Publication {
        let mut changed = Publication::Unchanged;
        for update in updates {
            match update {
                Update::Row(id, Some((json, pr))) => {
                    self.row_json.insert(id.clone(), json);
                    if let Some(old) = snapshot.watch.prs.get(&id) {
                        if *pr == *old {
                            continue;
                        }
                        if rendered_pr_eq(&pr, old) {
                            changed = changed.max(Publication::CheckTime);
                        } else {
                            changed = Publication::Rendered;
                        }
                    } else {
                        changed = Publication::Rendered;
                    }
                    for (workspace, positions) in self.positions.get(&id).into_iter().flatten() {
                        if let Some(groups) = snapshot.groups.get_mut(workspace) {
                            for &(group, row) in positions {
                                groups[group].prs[row] = (*pr).clone();
                            }
                        }
                    }
                    snapshot.watch.prs.insert(id, *pr);
                }
                Update::Row(id, None) => {
                    self.row_json.remove(&id);
                    snapshot.watch.prs.remove(&id);
                    changed = Publication::Rendered;
                }
                Update::Workspace(workspace, groups) => {
                    let prior = snapshot
                        .groups
                        .get(&workspace)
                        .map_or(&[][..], Vec::as_slice);
                    if groups.len() == prior.len()
                        && groups.iter().zip(prior).all(|((root, title, ids), old)| {
                            old.root == *root
                                && old.title == *title
                                && ids
                                    .iter()
                                    .filter_map(|id| snapshot.watch.prs.get(id).map(|pr| &pr.key))
                                    .eq(old.prs.iter().map(|pr| &pr.key))
                        })
                    {
                        continue;
                    }
                    changed = Publication::Rendered;
                    if let Some(previous) = snapshot.groups.remove(&workspace) {
                        for pr in previous.iter().flat_map(|group| &group.prs) {
                            let id = pr.key.id();
                            if let Some(workspaces) = self.positions.get_mut(&id) {
                                workspaces.remove(&workspace);
                                if workspaces.is_empty() {
                                    self.positions.remove(&id);
                                }
                            }
                        }
                    }
                    let groups: Vec<_> = groups
                        .into_iter()
                        .enumerate()
                        .map(|(group, (root, title, ids))| {
                            let mut prs = Vec::new();
                            for id in ids {
                                if let Some(pr) = snapshot.watch.prs.get(&id) {
                                    self.positions
                                        .entry(id)
                                        .or_default()
                                        .entry(workspace.clone())
                                        .or_default()
                                        .push((group, prs.len()));
                                    prs.push(pr.clone());
                                }
                            }
                            PullRequestGroup { root, title, prs }
                        })
                        .collect();
                    if !groups.is_empty() {
                        snapshot.groups.insert(workspace, groups);
                    }
                }
                Update::Plan(root, Some((json, plan))) => {
                    self.plan_json.insert(root.clone(), json);
                    if snapshot.plans.get(&root) != Some(&plan) {
                        snapshot.plans.insert(root, plan);
                        changed = Publication::Rendered;
                    }
                }
                Update::Plan(root, None) => {
                    self.plan_json.remove(&root);
                    snapshot.plans.remove(&root);
                    changed = Publication::Rendered;
                }
                Update::Account(owner, Some(login)) => {
                    if snapshot.accounts.get(&owner) != Some(&login) {
                        snapshot.accounts.insert(owner, login);
                        changed = Publication::Rendered;
                    }
                }
                Update::Account(owner, None) => {
                    if snapshot.accounts.remove(&owner).is_some() {
                        changed = Publication::Rendered;
                    }
                }
                Update::Status(login, error) => {
                    if snapshot.logins.get(&None) != login.as_ref() || snapshot.error != error {
                        snapshot.logins.clear();
                        snapshot.logins.extend(login.map(|login| (None, login)));
                        snapshot.error = error;
                        changed = Publication::Rendered;
                    }
                }
                Update::Fact(..) => {}
            }
        }
        changed
    }

    fn publish(
        &mut self,
        live: &LivePrs,
        events: Vec<WatchPrsEvent>,
        replace: bool,
    ) -> Result<Publication, String> {
        // Decode before taking the lock the Work sidebar uses to read its view.
        if replace {
            let mut replacement = Self::default();
            let mut snapshot = Snapshot::default();
            let updates = replacement.prepare(events)?;
            replacement.apply(&mut snapshot, updates);
            *self = replacement;
            let mut previous = crate::lock(&live.snapshot, "Publish agent PR state")?;
            let changes = compare_snapshot(&snapshot, &previous);
            *previous = snapshot;
            Ok(changes)
        } else {
            let updates = self.prepare(events)?;
            if updates.is_empty() {
                return Ok(Publication::Unchanged);
            }
            let mut facts = SavedFactsChange::default();
            let changed = {
                let mut snapshot = crate::lock(&live.snapshot, "Publish agent PR state")?;
                for update in &updates {
                    match update {
                        Update::Row(id, row) => {
                            let prior = snapshot.watch.prs.get(id);
                            if match (row, prior) {
                                (Some((_, row)), Some(prior)) => !rendered_pr_eq(row, prior),
                                (None, None) => false,
                                _ => true,
                            } {
                                facts.prs.insert(id.clone());
                            }
                        }
                        Update::Plan(root, _) => {
                            facts.plans.insert(root.clone());
                        }
                        Update::Fact(backend, id) => {
                            facts.facts.insert((*backend, id.clone()));
                        }
                        _ => {}
                    }
                }
                self.apply(&mut snapshot, updates)
            };
            if !facts.is_empty() {
                let _ = live.facts_changes.send(Arc::new(facts));
            }
            Ok(changed)
        }
    }
}

pub(super) fn start(live: LivePrs, link: Arc<dyn LocalAgentLink>, cx: &gpui::App) {
    let executor = cx.background_executor().clone();
    cx.background_executor()
        .spawn(async move {
            let mut projection = Projection::default();
            let mut cursor: Option<PrRevision> = None;
            let mut delay = Duration::from_secs(1);
            let mut last_refresh: Option<Instant> = None;
            loop {
                let result = async {
                    let mut stream = link.watch_prs(cursor.clone())?;
                    let mut pages = Vec::new();
                    while let Some(event) = stream.recv().await {
                        let event = event?;
                        let replace = event.snapshot;
                        let complete = !replace || event.last_page;
                        let revision = event
                            .revision
                            .clone()
                            .ok_or("PR stream omitted its revision")?;
                        pages.push(event);
                        if complete {
                            let changed =
                                projection.publish(&live, std::mem::take(&mut pages), replace)?;
                            if replace {
                                let _ = live.facts_changes.send(Arc::new(SavedFactsChange {
                                    reset: true,
                                    ..Default::default()
                                }));
                            }
                            cursor = Some(revision);
                            delay = Duration::from_secs(1);
                            let now = executor.now();
                            if changed == Publication::Rendered
                                || (changed == Publication::CheckTime
                                    && last_refresh.is_none_or(|last| {
                                        now.duration_since(last) >= Duration::from_secs(60)
                                    }))
                            {
                                last_refresh = Some(now);
                                live.changed();
                            }
                        }
                    }
                    Err::<(), String>("Agent PR stream ended".into())
                }
                .await;
                if let Err(error) = result {
                    cursor = None;
                    live.mirror_unavailable(error);
                }
                executor.timer(delay).await;
                delay = (delay * 2).min(Duration::from_secs(30));
            }
        })
        .detach();
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitterm_core::{
        merge_plan::PrKey,
        remote::protocol::v6::{PrChange, PrRootGroup, PrRow, PrWatchStatus, PrWorkspace},
    };

    #[test]
    fn stage6_work_projection_uses_agent_order_login_and_row_deltas() {
        let first = WatchedPr::new(PrKey::new("example/project", 1));
        let later = WatchedPr::new(PrKey::new("example/project", 2));
        let row = |pr: &WatchedPr| {
            Change::Pr(PrRow {
                repo: pr.key.repo.clone(),
                id: pr.key.id(),
                row_json: Some(serde_json::to_string(pr).unwrap()),
            })
        };
        let event = |changes: Vec<Change>| WatchPrsEvent {
            changes: changes
                .into_iter()
                .map(|change| PrChange {
                    change: Some(change),
                })
                .collect(),
            ..Default::default()
        };
        let mut projection = Projection::default();
        let live = LivePrs::from_snapshot(Snapshot::default());
        let placement = Change::Workspace(PrWorkspace {
            layout_key: "work".into(),
            groups: vec![PrRootGroup {
                root: "root".into(),
                title: "Root chat".into(),
                pr_ids: vec![later.key.id(), first.key.id()],
            }],
        });
        projection
            .publish(
                &live,
                vec![
                    event(vec![row(&first), row(&later)]),
                    event(vec![
                        placement,
                        Change::Status(PrWatchStatus {
                            active_login: Some("reviewer".into()),
                            error: None,
                        }),
                    ]),
                ],
                true,
            )
            .unwrap();
        live.read(|snapshot| {
            assert_eq!(snapshot.groups["work"][0].root, "root");
            assert_eq!(
                snapshot.groups["work"][0].prs,
                [later.clone(), first.clone()]
            );
            assert_eq!(snapshot.logins[&None], "reviewer");
        });
        let mut revised = first.clone();
        revised.error = Some("offline".into());
        projection
            .publish(&live, vec![event(vec![row(&revised)])], false)
            .unwrap();
        live.read(|snapshot| assert_eq!(snapshot.groups["work"][0].prs, [later, revised]));
    }
}
