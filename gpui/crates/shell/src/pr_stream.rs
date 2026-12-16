use super::{LivePrs, Snapshot};
use crate::local_agent::LocalAgentLink;
use gitterm_core::{
    merge_plan::MergePlan,
    prs::WatchedPr,
    remote::client::{PrRevision, WatchPrsEvent, pr_change::Change},
    work::pr_watch::PullRequestGroup,
};
use std::{collections::HashMap, sync::Arc, time::Duration};

type Positions = HashMap<String, HashMap<String, Vec<(usize, usize)>>>;

#[derive(Default)]
struct Projection {
    positions: Positions,
}

enum Update {
    Row(String, Option<Box<WatchedPr>>),
    Workspace(String, Vec<(String, String, Vec<String>)>),
    Plan(String, Option<MergePlan>),
    Account(String, Option<String>),
    Status(Option<String>, Option<String>),
}

impl Projection {
    fn apply(
        &mut self,
        snapshot: &mut Snapshot,
        events: Vec<WatchPrsEvent>,
        replace: bool,
    ) -> Result<bool, String> {
        let mut updates = Vec::new();
        for change in events.into_iter().flat_map(|event| event.changes) {
            let update = match change.change {
                Some(Change::Pr(row)) => Update::Row(
                    row.id,
                    row.row_json
                        .as_deref()
                        .map(serde_json::from_str)
                        .transpose()
                        .map_err(|error| format!("Read PR row: {error}"))?,
                ),
                Some(Change::Workspace(row)) => Update::Workspace(
                    row.layout_key,
                    row.groups
                        .into_iter()
                        .map(|group| (group.root, group.title, group.pr_ids))
                        .collect(),
                ),
                Some(Change::Plan(row)) => Update::Plan(
                    row.root,
                    row.plan_json
                        .as_deref()
                        .map(serde_json::from_str)
                        .transpose()
                        .map_err(|error| format!("Read merge plan: {error}"))?,
                ),
                Some(Change::Account(row)) => Update::Account(row.owner, row.login),
                Some(Change::Status(row)) => Update::Status(row.active_login, row.error),
                Some(Change::FactsChanged(_)) | None => continue,
            };
            updates.push(update);
        }
        if replace {
            *snapshot = Snapshot::default();
            self.positions.clear();
        }
        let changed = replace || !updates.is_empty();
        for update in updates {
            match update {
                Update::Row(id, Some(pr)) => {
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
                    snapshot.watch.prs.remove(&id);
                }
                Update::Workspace(workspace, groups) => {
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
                Update::Plan(root, Some(plan)) => {
                    snapshot.plans.insert(root, plan);
                }
                Update::Plan(root, None) => {
                    snapshot.plans.remove(&root);
                }
                Update::Account(owner, Some(login)) => {
                    snapshot.accounts.insert(owner, login);
                }
                Update::Account(owner, None) => {
                    snapshot.accounts.remove(&owner);
                }
                Update::Status(login, error) => {
                    snapshot.logins.clear();
                    snapshot.logins.extend(login.map(|login| (None, login)));
                    snapshot.error = error;
                }
            }
        }
        Ok(changed)
    }
}

pub(super) fn start(live: LivePrs, link: Arc<dyn LocalAgentLink>, cx: &gpui::App) {
    let executor = cx.background_executor().clone();
    cx.background_executor()
        .spawn(async move {
            let mut projection = Projection::default();
            let mut cursor: Option<PrRevision> = None;
            let mut delay = Duration::from_secs(1);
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
                            let mut snapshot =
                                crate::lock(&live.snapshot, "Publish agent PR state")?;
                            let changed = projection
                                .apply(&mut snapshot, std::mem::take(&mut pages), replace)
                                .inspect_err(|_| cursor = None)?;
                            cursor = Some(revision);
                            delay = Duration::from_secs(1);
                            if changed {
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
        let mut snapshot = Snapshot::default();
        let placement = Change::Workspace(PrWorkspace {
            layout_key: "work".into(),
            groups: vec![PrRootGroup {
                root: "root".into(),
                title: "Root chat".into(),
                pr_ids: vec![later.key.id(), first.key.id()],
            }],
        });
        projection
            .apply(
                &mut snapshot,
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
        assert_eq!(snapshot.groups["work"][0].root, "root");
        assert_eq!(
            snapshot.groups["work"][0].prs,
            [later.clone(), first.clone()]
        );
        assert_eq!(snapshot.logins[&None], "reviewer");
        let mut revised = first.clone();
        revised.error = Some("offline".into());
        projection
            .apply(&mut snapshot, vec![event(vec![row(&revised)])], false)
            .unwrap();
        assert_eq!(snapshot.groups["work"][0].prs, [later, revised]);
    }
}
