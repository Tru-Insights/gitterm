use super::*;
use crate::agentd::stage4::rpc_tests::{fixture_with_document, request as device_request};
use crate::agentd::workspace_catalog::fixture_disk_stamp;
use futures_util::FutureExt as _;
use gitterm_core::{
    find::{shared_local_index, watch::Domain},
    preview::service::ServiceContext,
    work::pr_watch::LivePrs,
};
use serde_json::{json, Value};
use std::{path::Path, sync::atomic::Ordering::Relaxed};
use tokio::time::{self, Instant as Clock};

const IDLE: Duration = Duration::from_secs(90);
const WORKSPACE: &str = "fixture-workspace-0";

#[derive(Clone, Copy, Debug)]
enum Demand {
    None,
    Local,
    CurrentRemote,
    OlderRemote,
}

impl Demand {
    fn client(self) -> bool {
        !matches!(self, Self::None)
    }

    fn remote(self) -> bool {
        matches!(self, Self::CurrentRemote | Self::OlderRemote)
    }
}

fn catalog(root: &Path) -> Value {
    let checkouts: Vec<_> = (0..8).map(|i| root.join(format!("checkout-{i}"))).collect();
    for checkout in &checkouts {
        std::fs::create_dir(checkout).unwrap();
        let result = std::process::Command::new("git")
            .args(["init", "-qb", "fixture"])
            .current_dir(checkout)
            .output()
            .unwrap();
        assert!(result.status.success(), "git init: {result:?}");
    }
    let workspaces: Vec<_> = (0..40)
        .map(|i| {
            let dir = &checkouts[i % checkouts.len()];
            let tabs: Vec<_> = (0..if i == 0 { 70 } else { 0 }).map(|tab| json!({
            "dir": checkouts[tab % checkouts.len()], "session_uid": format!("fixture-pane-{tab}"),
        })).collect();
            json!({
                "workspace_uid": format!("fixture-workspace-{i}"), "name": format!("Fixture {i}"),
                "abbrev": "F", "color": "blue", "dir": dir, "tabs": tabs,
                "repos": if i == 0 { checkouts.as_slice() } else { &[] },
            })
        })
        .collect();
    json!({ "workspaces": workspaces, "active_workspace": 0 })
}

// Keep Tokio from jumping over deadlines while the kernel completes a loopback
// RPC or the Git child exits. Scheduled work still runs on the paused clock.
async fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(Instant::now() < deadline, "waiting for {what}");
        tokio::task::yield_now().await;
    }
}

fn upstream_counts(upstream: &Upstream) -> std::collections::BTreeMap<String, usize> {
    let mut counts = std::collections::BTreeMap::new();
    for path in upstream.paths.lock().unwrap().iter() {
        *counts.entry(path.clone()).or_insert(0) += 1;
    }
    counts
}

async fn idle_case(demand: Demand) {
    let upstream = Upstream::start_kind(
        Duration::from_secs(1),
        matches!(demand, Demand::CurrentRemote),
    )
    .await;
    let remote = &upstream.0 .1;
    let fixture = fixture_with_document(b"{}", true, catalog).await;
    let catalog = Local::catalog(&fixture, true).await;
    let local = Local::with_catalog(upstream.0 .0, fixture, catalog).await;
    let (serving, services, agent) = local.serve_with_agent().await;
    let channel = proven(serving.0).await;
    let proof = Some(local.fixture.proofs[0].as_str());
    let mut attention = pb::attention_client::AttentionClient::new(channel.clone());
    let mut repo = pb::repo_client::RepoClient::new(channel);
    let writer = local.catalog.writer();
    let root = local.fixture.services.host.root().parent().unwrap();
    let catalog_root = root.join("relay-catalog");
    let catalog_writes = || {
        (
            writer.snapshot().unwrap().revision,
            fixture_disk_stamp(&catalog_root),
        )
    };
    let initial = writer.snapshot().unwrap();
    assert_eq!(initial.document["workspaces"].as_array().unwrap().len(), 40);
    assert_eq!(
        initial.document["workspaces"][0]["tabs"]
            .as_array()
            .unwrap()
            .len(),
        70
    );

    let feeds = agent.repo_feeds();
    let mut status = None;
    let mut local_watch = None;
    if demand.client() {
        let request = pb::RepoWatchCheckoutRequest {
            workspace_uid: WORKSPACE.into(),
            checkout: root.join("checkout-0").to_str().unwrap().into(),
            fields: vec![pb::RepoField::Status as i32],
            focused: false,
            from: None,
        };
        let mut stream = repo
            .watch_checkout(stage7(device_request(request, true, proof)))
            .await
            .unwrap()
            .into_inner();
        let first = stream.message().await.unwrap().unwrap();
        assert!(
            matches!(first.update, Some(pb::repo_checkout_event::Update::Snapshot(snapshot))
            if snapshot.status.as_ref().is_some_and(|status| status.is_git_repo && status.untracked.is_empty()))
        );
        status = Some(stream);
        let mut watch = attention
            .watch(stage7(device_request(attention_watch(), true, proof)))
            .await
            .unwrap()
            .into_inner();
        assert!(watch.message().await.unwrap().is_some());
        local_watch = Some(watch);
    }

    time::pause();
    if demand.client() {
        until("initial Repo completion", || {
            feeds.completed_status.load(Relaxed) == 1
        })
        .await;
        // An unchanged clean checkout moves from the 15 s hidden floor to
        // 30 s after its ninth identical completion. Exclude that warm-up.
        for expected in 2..=10 {
            time::advance(Duration::from_millis(15_001)).await;
            until(
                &format!("warm Repo completion {expected} ({demand:?})"),
                || feeds.completed_status.load(Relaxed) >= expected,
            )
            .await;
        }
        assert_eq!(feeds.completed_status.load(Relaxed), 10);
    }
    let mut remote_watch = None;
    if demand.remote() {
        // Let tonic establish the transport with its usual real-time
        // connection deadlines. The budget starts after the snapshot.
        time::resume();
        remote_watch = Some(
            time::timeout(Duration::from_secs(10), async {
                let mut watch = attention
                    .watch(stage7(selected(attention_watch(), proof)))
                    .await
                    .unwrap()
                    .into_inner();
                assert!(watch.message().await.unwrap().is_some());
                watch
            })
            .await
            .expect("initial remote Attention snapshot"),
        );
        time::pause();
    }
    let repo_before = feeds.collects.load(Relaxed);
    let attention_before = agent.attention_observation_passes();
    let catalog_before = catalog_writes();
    let mut expected_upstream = upstream_counts(remote);
    let older = matches!(demand, Demand::OlderRemote);
    assert_eq!(
        remote.calls("Watch"),
        usize::from(matches!(demand, Demand::CurrentRemote))
    );
    assert_eq!(remote.calls("ListClaudeChats"), usize::from(older));
    assert_eq!(remote.calls("ListWorkerSummaries"), usize::from(older));
    if !demand.remote() {
        assert!(expected_upstream.is_empty());
    }
    let started = Clock::now();
    for tick in 1..=30 {
        // Timer-wheel rounding can defer a deadline by up to 1 ms. Allow it
        // on each advance without crossing a 31st compatibility interval.
        time::advance(Duration::from_millis(3_001)).await;
        if older {
            until("legacy Attention chat and worker observations", || {
                remote.calls("ListClaudeChats") > tick && remote.calls("ListWorkerSummaries") > tick
            })
            .await;
        }
        if demand.client() && tick % 10 == 0 {
            let expected = repo_before + (tick / 10) as u64;
            until(
                &format!("steady Repo completion {expected} at tick {tick}: {demand:?}"),
                || feeds.completed_status.load(Relaxed) >= expected,
            )
            .await;
        }
    }
    assert!((IDLE..IDLE + Duration::from_secs(1)).contains(&started.elapsed()));
    if older {
        // These are the two RPCs in one compatibility Attention sample (§3.4).
        for method in ["ListClaudeChats", "ListWorkerSummaries"] {
            let path = format!("/{AGENT_SERVICE}/{method}");
            *expected_upstream.get_mut(&path).unwrap() += 30;
        }
    }
    assert_eq!(
        upstream_counts(remote),
        expected_upstream,
        "upstream RPCs: {demand:?}"
    );
    assert_eq!(
        feeds.collects.load(Relaxed) - repo_before,
        if demand.client() { 3 } else { 0 },
        "checkout status process launches: {demand:?}"
    );
    assert_eq!(
        catalog_writes(),
        catalog_before,
        "catalog writes: {demand:?}"
    );
    assert_eq!(
        agent.attention_observation_passes(),
        attention_before,
        "unchanged local Attention: {demand:?}"
    );
    assert!(local_watch
        .as_mut()
        .is_none_or(|watch| watch.next().now_or_never().is_none()));
    assert!(remote_watch
        .as_mut()
        .is_none_or(|watch| watch.next().now_or_never().is_none()));

    time::resume();
    if older {
        drop(remote_watch.take());
        wait_for_transport_release(&services.relay).await;
        time::pause();
        for _ in 0..30 {
            time::advance(Duration::from_secs(3)).await;
        }
        time::resume();
        // Give any late re-dial time to reach the upstream RPC counter.
        time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            upstream_counts(remote),
            expected_upstream,
            "legacy polling after the last close"
        );
    }
    drop((status, local_watch, remote_watch));
}

fn idle_index(root: &Path, document: Value) {
    use std::io::{BufWriter, Write as _};
    let home = root.join("home");
    let project = home.join(".claude/projects/fixture");
    for path in [
        &project,
        &home.join(".codex/sessions"),
        &home.join(".pi/agent/sessions"),
    ] {
        std::fs::create_dir_all(path).unwrap();
    }
    let event = json!({"type":"user", "cwd":root.join("checkout-0"),
        "timestamp":"2025-01-01T00:00:00Z", "message":{"role":"user","content":"fixture"}});
    for id in 0..10_000 {
        let mut transcript =
            BufWriter::new(std::fs::File::create(project.join(format!("{id}.jsonl"))).unwrap());
        for _ in 0..if id == 0 { 10_000 } else { 1 } {
            writeln!(transcript, "{event}").unwrap();
        }
        transcript.flush().unwrap();
    }
    let tasks = root.join("tasks.json");
    std::fs::write(
        &tasks,
        serde_json::to_vec(&gitterm_core::tasks::TaskStoreDocument::default()).unwrap(),
    )
    .unwrap();
    let catalog: Arc<gitterm_core::workspace_config::WorkspacesFile> =
        Arc::new(serde_json::from_value(document).unwrap());
    let live = LivePrs::new(
        root.to_owned(),
        tasks,
        Arc::new(ServiceContext::production(root, "fixture-idle-index").unwrap()),
        Some(home.clone()),
        Arc::new(|| Err("fixture has no GitHub client".into())),
    )
    .with_catalog_source(move || Ok(catalog.clone()));
    live.register_background().unwrap();
    let owner = shared_local_index(&home);
    let refresh = || {
        if let Err(error) = live.refresh_background() {
            assert_eq!(error, "fixture has no GitHub client");
        }
    };
    // The index counts its minute from the start of a walk, which lies between
    // the start and the end of the refresh that ran it.
    let mut walked = (Instant::now(), Instant::now());
    refresh();
    walked.1 = Instant::now();
    // FSEvents can deliver transcript writes from before registration. Start
    // measuring only after both the input and the walk count have settled.
    let interval = Duration::from_secs(5);
    let quiet = Duration::from_secs(15);
    let deadline = Instant::now() + Duration::from_secs(120);
    let activity = || (owner.passes_started(), owner.inputs.token(Domain::Index));
    let mut last = activity();
    let mut quiet_since = Instant::now();
    loop {
        let next = Instant::now() + interval;
        std::thread::sleep(next.min(deadline).saturating_duration_since(Instant::now()));
        assert!(
            Instant::now() < deadline,
            "native index setup never settled"
        );
        let refreshing = Instant::now();
        refresh();
        let now = Instant::now();
        let current = activity();
        if current.0 != last.0 {
            walked = (refreshing, now);
        }
        if current != last {
            last = current;
            quiet_since = now;
        } else if now.duration_since(quiet_since) >= quiet {
            break;
        }
    }
    let initial = owner.snapshot();
    let publication = live.find_publication();
    let published = publication.snapshot();
    let before = owner.passes_started();
    assert_eq!(initial.entries.len(), 10_000);
    assert_eq!(published.entries.len(), 10_000);
    let started = Instant::now();
    // The native controller and index gate use real time. Run the same
    // background ingress as the PR loop, without any client query or writes.
    for seconds in (5..=90).step_by(5) {
        std::thread::sleep(
            (started + Duration::from_secs(seconds)).saturating_duration_since(Instant::now()),
        );
        let refreshing = Instant::now();
        refresh();
        let walks = owner.passes_started() - before;
        let most = walked.0.elapsed().as_secs() / 60;
        assert!(
            walks <= most,
            "{walks} index walks at {seconds}s, {most} allowed"
        );
        if refreshing.duration_since(walked.1) >= Duration::from_secs(60) {
            assert!(walks >= 1, "no index safety walk at {seconds}s");
        }
        assert!(Arc::ptr_eq(&owner.snapshot().entries, &initial.entries));
        assert!(Arc::ptr_eq(&publication.snapshot(), &published));
    }
    assert_eq!(owner.counts().transcripts_parsed, 0);
    assert_eq!(owner.counts().git_calls, 0);
    assert_eq!(owner.counts().rows_materialized, 0);
    assert_eq!(owner.counts().full_sorts, 0);
}

#[tokio::test]
async fn agent_idle_cpu_budget() {
    let native_index = tokio::task::spawn_blocking(|| {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let document = catalog(&root);
        idle_index(&root, document);
    });
    for demand in [
        Demand::None,
        Demand::Local,
        Demand::CurrentRemote,
        Demand::OlderRemote,
    ] {
        idle_case(demand).await;
    }
    native_index.await.unwrap();
}
