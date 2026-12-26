use super::*;
use std::path::Path;

fn git(root: &Path, args: &[&str], date: Option<&str>) -> String {
    let mut process = crate::agentd::git::git_command();
    process.current_dir(root).args([
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
    ]);
    if let Some(date) = date {
        process
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date);
    }
    let output = process.args(args).output().unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

async fn wait_for_removed(store: &Path, reference: &str) {
    time::timeout(Duration::from_secs(15), async {
        loop {
            if git(
                store,
                &["for-each-ref", "--format=%(refname)", reference],
                None,
            )
            .is_empty()
            {
                break;
            }
            time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{reference} was not removed"));
}

#[tokio::test]
async fn turn_snapshots_maintained_without_clients() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = temp.path().canonicalize().unwrap();
    let desktop = fixture.join("desktop");
    let checkout = fixture.join("checkout");
    std::fs::create_dir(&desktop).unwrap();
    std::fs::create_dir(&checkout).unwrap();
    git(&checkout, &["init", "-q"], None);
    git(
        &checkout,
        &["commit", "-qm", "baseline", "--allow-empty"],
        None,
    );
    let roots = SnapshotRoots::new(desktop.join("turn-snapshots"), std::env::temp_dir()).unwrap();
    let store = turn_snapshots::store_path(&roots, &checkout).await.unwrap();
    std::fs::create_dir_all(&store).unwrap();
    git(&store, &["init", "-q", "--bare"], None);
    let tree = git(&store, &["mktree"], None);
    let old = git(
        &store,
        &["commit-tree", &tree, "-m", "old"],
        Some("2001-01-01T00:00:00Z"),
    );
    let fresh = git(&store, &["commit-tree", &tree, "-m", "fresh"], None);
    let old_ref = "refs/gitterm/turns/expired/1/start";
    let close_ref = "refs/gitterm/turns/close-me/1/start";
    let other_ref = "refs/gitterm/turns/other/1/start";
    for reference in [close_ref, other_ref] {
        git(&store, &["update-ref", reference, &fresh], None);
    }
    git(&store, &["update-ref", old_ref, &old], None);

    let service =
        GitTermAgentService::new("fixture".into()).with_workspace_config_root(desktop.clone());
    let stopping = CancellationToken::new();
    let (send, closed) = mpsc::unbounded_channel();
    let job = tokio::spawn(run(
        service,
        desktop,
        #[cfg(target_os = "macos")]
        None,
        stopping.clone(),
        closed,
    ));
    wait_for_removed(&store, old_ref).await;
    assert_eq!(git(&store, &["rev-parse", close_ref], None), fresh);
    assert_eq!(git(&store, &["rev-parse", other_ref], None), fresh);

    // Use a second expired ref to prove the sweep also runs at the hourly
    // boundary, without serving a single RPC.
    let old = git(
        &store,
        &["commit-tree", &tree, "-m", "second old"],
        Some("2001-01-01T00:00:00Z"),
    );
    git(&store, &["update-ref", old_ref, &old], None);
    time::pause();
    time::advance(PERIOD).await;
    time::resume();
    wait_for_removed(&store, old_ref).await;

    send.send(ClosedChat {
        id: "close-me".into(),
        checkout,
    })
    .unwrap();
    wait_for_removed(&store, close_ref).await;
    assert_eq!(git(&store, &["rev-parse", other_ref], None), fresh);
    stopping.cancel();
    job.await.unwrap();
}
