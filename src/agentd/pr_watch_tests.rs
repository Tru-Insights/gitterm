use super::*;
use gitterm_core::{merge_plan, prs, work::pr_live::Github};

struct FakeGh;
impl Github for FakeGh {
    type Credential = String;
    fn identity(&mut self, _: Option<&str>) -> Result<(String, String), String> {
        Ok(("fixture".into(), "reviewer".into()))
    }
    fn fetch(
        &mut self,
        _: &merge_plan::PrKey,
        _: &prs::PrSnapshot,
        _: &std::collections::BTreeMap<String, String>,
        _: &String,
    ) -> Result<prs::Fetched, String> {
        Ok(prs::Fetched {
            snapshot: prs::PrSnapshot {
                core: Some(prs::PullCore {
                    head_sha: "head-one".into(),
                    state: Some(merge_plan::PrState::Open),
                    mergeable: Some(false),
                    mergeable_state: "dirty".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            etags: Default::default(),
        })
    }
    fn run(
        &mut self,
        _: &gitterm_core::work::pr_actions::RunPrAction,
        _: &str,
        _: &String,
    ) -> Result<String, String> {
        panic!("watch must not write GitHub")
    }
}
pub(crate) fn live(root: &std::path::Path, chat: &str) -> Arc<LivePrs> {
    std::fs::write(root.join("workspaces.json"), serde_json::json!({"active_workspace":0,"workspaces":[{"name":"Example","dir":root,"abbrev":"E","color":"blue","tabs":[],"chats":[chat]}]}).to_string()).unwrap();
    let plan: merge_plan::MergePlan = serde_json::from_value(serde_json::json!({"root_chat_id":chat,"entries":[{"repo":"owner/repo","number":53,"step":1}]})).unwrap();
    merge_plan::write_plan(&merge_plan::plans_dir(root), &plan).unwrap();
    let fixture = root.join("workspaces.json");
    Arc::new(
        LivePrs::new(
            root.into(),
            gitterm_core::tasks::TaskStore::path_for_config_root(root),
            Arc::new(
                gitterm_core::preview::service::ServiceContext::production(root, "pr-watch-test")
                    .unwrap(),
            ),
            None,
            Arc::new(|| Ok(Box::new(FakeGh))),
        )
        .with_catalog_source(move || {
            let bytes = std::fs::read(&fixture).map_err(|error| error.to_string())?;
            serde_json::from_slice(&bytes)
                .map(Arc::new)
                .map_err(|error| error.to_string())
        }),
    )
}
pub(crate) fn seed_news(live: &LivePrs) {
    live.refresh().unwrap();
    let path = prs::WatchFile::path_in(&live.root);
    let mut watch = prs::WatchFile::load(&path);
    watch.prs.get_mut("owner/repo#53").unwrap().news = vec![prs::NewsItem {
        key: "conflicting:head-one".into(),
        kind: prs::NewsKind::Conflicting,
        text: "conflicts".into(),
        at: chrono::Utc::now().to_rfc3339(),
        dismissed: false,
        told: false,
        approvals_only: false,
    }];
    watch.save(&path).unwrap();
    live.refresh().unwrap();
}
#[tokio::test]
async fn stage6_legacy_pr_watch_json_and_deltas() {
    let dir = tempfile::tempdir().unwrap();
    let live = live(dir.path(), "coordinator");
    let stopped = tokio_util::sync::CancellationToken::new();
    let (send, mut snapshots) = tokio::sync::watch::channel(None);
    let stream = Arc::new(super::super::pr_stream::PrStream::default());
    let mut deltas = stream.watch(Default::default(), stopped.clone());
    let task = tokio::spawn(run(
        live,
        Weak::new(),
        send,
        stopped.clone(),
        dir.path().into(),
        stream,
    ));
    tokio::time::timeout(Duration::from_secs(10), snapshots.changed())
        .await
        .unwrap()
        .unwrap();
    let snapshot: gitterm_core::work::pr_watch::Snapshot =
        serde_json::from_str(snapshots.borrow().as_deref().unwrap()).unwrap();
    use super::super::protocol::v6::pr_change::Change;
    use tokio_stream::StreamExt;
    let row = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(Ok(event)) = deltas.next().await {
            if event
                .changes
                .into_iter()
                .any(|x| matches!(x.change, Some(Change::Pr(_))))
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap();
    assert!(row);
    assert_eq!(
        snapshot.watch.prs["owner/repo#53"]
            .snapshot
            .core
            .as_ref()
            .unwrap()
            .head_sha,
        "head-one"
    );
    assert!(prs::WatchFile::path_in(dir.path()).is_file());
    stopped.cancel();
    task.await.unwrap().unwrap();
}
