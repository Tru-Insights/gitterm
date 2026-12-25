use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gitterm_core::review::viewed::{ViewedMarks, VIEWED_FILE};
use gitterm_core::stage4::{self, HANDOFF_REVIEW_MARKS, STORES_HEADER};
use serde_json::json;
use tokio_stream::StreamExt;
use tonic::{Code, Request};

use super::floor::{SessionStores, Stage4Floor, QUIT_OLDER};
use super::host::DesktopSource;
use super::receipt::{self, ReceiptState};
use super::review_marks_rpc::ReviewMarksRpc;
use super::rpc_tests::{fixture_with_document, request, Fixture};
use crate::agentd::protocol::v6::{
    self as pb, git_term_agent_server::GitTermAgent, review_marks_server::ReviewMarks,
};
use crate::agentd::server::GitTermAgentService;
use crate::agentd::state_handoff;

fn fixture_path(fixture: &Fixture, name: &str) -> PathBuf {
    fixture._dir.path().canonicalize().unwrap().join(name)
}

async fn fixture() -> (Fixture, DesktopSource) {
    let f = fixture_with_document(b"{}", true, |root| {
        for name in ["checkout-a", "checkout-b", "unrelated", "checkout-a/pretend-remote"] {
            std::fs::create_dir(root.join(name)).unwrap();
        }
        std::os::unix::fs::symlink(root.join("unrelated"), root.join("checkout-a/escape")).unwrap();
        json!({"active_workspace": 0, "workspaces": [
            {"name": "A", "abbrev": "A", "color": "blue", "tabs": [], "workspace_uid": "a", "dir": root.join("checkout-a")},
            {"name": "B", "abbrev": "B", "color": "blue", "tabs": [], "workspace_uid": "b", "dir": root.join("checkout-b")},
            {"name": "Remote", "abbrev": "R", "color": "blue", "tabs": [], "workspace_uid": "r", "dir": root.join("checkout-a/pretend-remote"),
                "location": {"kind": "remote_agent", "remote_id": "mini", "workspace_id": "r", "root": root.join("checkout-a/pretend-remote")}}
        ]})
    }).await;
    f.services.activate(None, true).await.unwrap();
    // Headless P may remain pending. The fixture also exercises the full floor.
    f.services
        .activate(
            Some(super::host::GpuiRoot {
                path: fixture_path(&f, "gpui"),
                is_default: true,
                confirmed: true,
            }),
            true,
        )
        .await
        .unwrap();
    let catalog = f.services.catalog.snapshot().unwrap();
    let source = DesktopSource {
        root: catalog.activation.source.clone(),
        identity: catalog.activation.source_identity,
    };
    f.services.host.activate_k(&source, Duration::ZERO).unwrap();
    (f, source)
}

fn legacy(f: &Fixture) -> ViewedMarks {
    let key = |name| fixture_path(f, name).to_str().unwrap().to_owned();
    ViewedMarks {
        checkouts: [
            (
                key("checkout-a"),
                [("dir/deleted.rs".into(), "deleted:aaa".into())].into(),
            ),
            (
                key("checkout-b"),
                [("submodule".into(), "commit:bbb".into())].into(),
            ),
            (key("unrelated"), [("unknown".into(), "c".into())].into()),
            (
                key("checkout-a/pretend-remote"),
                [("remote".into(), "d".into())].into(),
            ),
        ]
        .into(),
    }
}

fn get(checkout: &Path, catalog_id: &str) -> pb::ReviewMarksRequest {
    pb::ReviewMarksRequest {
        checkout: checkout.to_str().unwrap().into(),
        catalog_id: catalog_id.into(),
    }
}

fn change(file: &str, previous: &str, next: &str) -> pb::ReviewMarkChange {
    pb::ReviewMarkChange {
        file: file.into(),
        previous_id: previous.into(),
        next: Some(pb::review_mark_change::Next::NextId(next.into())),
    }
}

fn patch(
    checkout: &Path,
    catalog_id: &str,
    edit: pb::ReviewMarkChange,
) -> pb::ReviewMarksPatchRequest {
    pb::ReviewMarksPatchRequest {
        request_id: "mark-req".into(),
        checkout: checkout.to_str().unwrap().into(),
        catalog_id: catalog_id.into(),
        changes: vec![edit],
    }
}

fn activate(f: &Fixture, source: &DesktopSource) -> super::receipt::HandoffReceipt {
    f.services
        .host
        .activate_v(source, &f.services.catalog, Duration::from_secs(1), |_| {
            Ok(false)
        })
        .unwrap()
}

#[tokio::test]
async fn import_v_checkout_keyed() {
    let (f, source) = fixture().await;
    let original = legacy(&f);
    let bytes = original.encode().unwrap();
    let file = source.root.join(VIEWED_FILE);
    std::fs::write(&file, &bytes).unwrap();
    std::fs::write(fixture_path(&f, "gpui").join(VIEWED_FILE), b"preview bytes").unwrap();
    let receipt = activate(&f, &source);
    assert_eq!(receipt.state, ReceiptState::Active);
    assert_eq!(receipt.files.len(), 1);
    let agent = f.services.host.root();
    let store = f.services.host.marks().expect("review marks active");
    let directory = agent.join("review-marks");
    let contents: Vec<_> = std::fs::read_dir(&directory)
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.unwrap();
            (entry.path().extension().is_some_and(|ext| ext == "json")).then_some(entry.path())
        })
        .collect();
    assert_eq!(contents.len(), 3, "two checkout shards and recovery");
    for (checkout, path, id) in [
        ("checkout-a", "dir/deleted.rs", "deleted:aaa"),
        ("checkout-b", "submodule", "commit:bbb"),
    ] {
        let checkout = fixture_path(&f, checkout);
        assert_eq!(
            store.get(checkout.to_str().unwrap()).unwrap().marks,
            [pb::ReviewMark {
                file: path.into(),
                content_id: id.into()
            },]
        );
    }
    let recovery: ViewedMarks =
        serde_json::from_slice(&std::fs::read(directory.join("recovery.json")).unwrap()).unwrap();
    for name in ["unrelated", "checkout-a/pretend-remote"] {
        let path = fixture_path(&f, name);
        assert_eq!(
            recovery.checkouts[path.to_str().unwrap()],
            original.checkouts[path.to_str().unwrap()]
        );
        assert!(store.get(path.to_str().unwrap()).unwrap().marks.is_empty());
    }
    assert_eq!(recovery.checkouts.len(), 2);
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
    let backup = agent.join("stage4-sources").join(format!(
        "{}.json",
        receipt.files[0].sha256.as_ref().unwrap()
    ));
    assert_eq!(std::fs::read(backup).unwrap(), bytes);
    std::fs::write(&file, b"invalid after activation").unwrap();
    assert_eq!(activate(&f, &source).id, receipt.id);
}

#[tokio::test]
async fn marks_shared_across_devices() {
    let (f, source) = fixture().await;
    activate(&f, &source);
    let rpc = ReviewMarksRpc {
        services: f.services.clone(),
        shared: false,
    };
    let a = fixture_path(&f, "checkout-a");
    let b = fixture_path(&f, "checkout-b");
    assert_eq!(
        rpc.get(request(get(&a, ""), true, None))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied,
    );
    let mut watch = rpc
        .watch(request(get(&a, ""), true, Some(&f.proofs[1])))
        .await
        .unwrap()
        .into_inner();
    use pb::review_marks_event::Event;
    let mut other = rpc
        .watch(request(get(&b, ""), true, Some(&f.proofs[1])))
        .await
        .unwrap()
        .into_inner();
    assert!(matches!(
        other.next().await.unwrap().unwrap().event,
        Some(Event::Snapshot(s)) if s.marks.is_empty()
    ));
    assert!(
        matches!(watch.next().await.unwrap().unwrap().event, Some(Event::Snapshot(s)) if s.marks.is_empty())
    );
    let change = patch(&a, "", change("file", "", "content"));
    let receipt = rpc
        .patch(request(change.clone(), true, Some(&f.proofs[0])))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(receipt.snapshot.as_ref().unwrap().revision, 1);
    assert_eq!(
        rpc.patch(request(change, true, Some(&f.proofs[0])))
            .await
            .unwrap()
            .into_inner(),
        receipt
    );
    let event = tokio::time::timeout(Duration::from_secs(3), watch.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(event.event, Some(Event::Delta(s)) if s.revision == 1 && s.marks[0].content_id == "content")
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(20), other.next())
            .await
            .is_err()
    );
    let from_b = |msg| request(msg, true, Some(&f.proofs[1]));
    assert_eq!(
        rpc.get(from_b(get(&a, "")))
            .await
            .unwrap()
            .into_inner()
            .marks[0]
            .content_id,
        "content"
    );
    assert!(rpc
        .get(from_b(get(&b, "")))
        .await
        .unwrap()
        .into_inner()
        .marks
        .is_empty());
    let conflict = rpc
        .patch(request(
            patch(&a, "", self::change("file", "", "stale")),
            true,
            Some(&f.proofs[1]),
        ))
        .await
        .unwrap_err();
    assert_eq!(conflict.code(), Code::Aborted);
}

#[tokio::test]
async fn marks_bearer_containment() {
    let (f, source) = fixture().await;
    activate(&f, &source);
    // Serve over the real bearer listener and use ephemeral loopback only.
    let service = GitTermAgentService::new("marks bearer fixture".into())
        .with_stage4_fixture(f.services.clone(), None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let token = "marks-fixture-bearer";
    let server = tokio::spawn(crate::agentd::server::serve_address(
        service,
        Arc::new(token.into()),
        Arc::new("owner-token".into()),
        address,
    ));
    let mut client = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(client) =
                pb::review_marks_client::ReviewMarksClient::connect(format!("http://{address}"))
                    .await
            {
                break client;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let catalog = f.services.catalog.snapshot().unwrap().catalog_id.clone();
    let a = fixture_path(&f, "checkout-a");
    let auth = |msg| {
        let mut request = Request::new(msg);
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        request
    };
    assert_eq!(
        client.get(get(&a, &catalog)).await.unwrap_err().code(),
        Code::Unauthenticated
    );
    client.get(auth(get(&a, &catalog))).await.unwrap();
    for (path, host) in [
        (fixture_path(&f, "unrelated"), catalog.as_str()),
        (a.join("escape"), catalog.as_str()),
        (
            fixture_path(&f, "checkout-a/pretend-remote"),
            catalog.as_str(),
        ),
        (a.clone(), "different-owning-host"),
    ] {
        assert_eq!(
            client.get(auth(get(&path, host))).await.unwrap_err().code(),
            Code::PermissionDenied
        );
    }
    let auth_patch = |msg| {
        let mut request = Request::new(msg);
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        request
    };
    let escaped = patch(&a, &catalog, change("escape/missing", "", "x"));
    assert_eq!(
        client.patch(auth_patch(escaped)).await.unwrap_err().code(),
        Code::PermissionDenied
    );
    client
        .patch(auth_patch(patch(
            &a,
            &catalog,
            change("missing/deleted", "", "deleted:a"),
        )))
        .await
        .unwrap();
    server.abort();
}

#[tokio::test]
async fn old_writers_fenced_v() {
    let (f, source) = fixture().await;
    let original = legacy(&f).encode().unwrap();
    let file = source.root.join(VIEWED_FILE);
    std::fs::write(&file, &original).unwrap();
    activate(&f, &source);
    let root = f.services.host.root();
    let service =
        GitTermAgentService::new("fixture".into()).with_stage4_floor(Stage4Floor::load(root));
    let refusal = service
        .handshake(super::tests::handshake(true, Some("d,p,n,k")))
        .await
        .unwrap_err();
    assert_eq!(refusal.code(), Code::FailedPrecondition);
    assert!(refusal.message().contains("missing: v"));
    assert_eq!(
        stage4::launcher_check(root, &["d", "p", "n", "k"]),
        stage4::LauncherFloor::UpdateApp {
            missing: vec!["v".into()]
        }
    );
    assert_eq!(
        stage4::launcher_check(root, stage4::CLIENT_STORES),
        stage4::LauncherFloor::Mount
    );
    assert_eq!(std::fs::read(file).unwrap(), original);
}

#[tokio::test]
async fn v_waits_for_old_sessions_and_disconnected_writers() {
    let (f, source) = fixture().await;
    let old = Arc::new(SessionStores::default());
    let floor = f.services.host.floor();
    let mut meta = tonic::metadata::MetadataMap::new();
    meta.insert(STORES_HEADER, "d,p,n,k".parse().unwrap());
    floor.admit(&meta, Some(&old)).unwrap();
    let original = legacy(&f).encode().unwrap();
    let file = source.root.join(VIEWED_FILE);
    std::fs::write(&file, &original).unwrap();
    let wait = Duration::from_millis(20);
    let attempt = |inventory: &[u8]| {
        f.services
            .host
            .activate_v(&source, &f.services.catalog, wait, |_| {
                assert_eq!(floor.check(&meta).unwrap_err().message(), QUIT_OLDER);
                Ok(crate::iced_retirement::old_gpui_lease_in_inventory(
                    inventory,
                    stage4::REVIEW_MARKS_CLIENT_LEASE,
                ))
            })
    };
    let start = std::time::Instant::now();
    assert_eq!(attempt(b"").unwrap_err().to_string(), QUIT_OLDER);
    assert!(start.elapsed() >= wait);
    drop(old);
    let older = b"p1\0\nf7\0n/private/tmp/custom/.task-host.lock\0\nf8\0n/private/tmp/custom/.stage4-n-client.lock\0";
    assert_eq!(attempt(older).unwrap_err().to_string(), QUIT_OLDER);
    assert!(!floor.is_active(HANDOFF_REVIEW_MARKS));
    assert!(f.services.host.marks().is_none());
    let staged: receipt::HandoffReceipt =
        state_handoff::read_optional(&receipt::receipt_path(f.services.host.root(), "v"))
            .unwrap()
            .unwrap();
    assert_eq!(staged.state, ReceiptState::Staged);
    assert!(staged.files.is_empty());
    assert_eq!(std::fs::read(&file).unwrap(), original);
    // The disconnected old process can still write before it drops its lease.
    let mut final_marks = legacy(&f);
    final_marks
        .checkouts
        .get_mut(fixture_path(&f, "checkout-a").to_str().unwrap())
        .unwrap()
        .insert("during-drain".into(), "last".into());
    std::fs::write(&file, final_marks.encode().unwrap()).unwrap();
    let current = b"p2\0\nf7\0n/private/tmp/custom/.task-host.lock\0\nf8\0n/private/tmp/custom/.stage4-v-client.lock\0";
    assert_eq!(attempt(current).unwrap().state, ReceiptState::Active);
    let marks = f
        .services
        .host
        .marks()
        .unwrap()
        .get(fixture_path(&f, "checkout-a").to_str().unwrap())
        .unwrap();
    assert!(marks
        .marks
        .iter()
        .any(|mark| mark.file == "during-drain" && mark.content_id == "last"));
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn v_resumes_after_a_restart_changed_the_device_number() {
    let (f, source) = fixture().await;
    let mut receipt = activate(&f, &source);
    let path = receipt::receipt_path(f.services.host.root(), HANDOFF_REVIEW_MARKS);
    let (device, inode) = source.identity.unwrap();
    for (saved, resumes) in [
        ((device + 2, inode), true),
        ((device + 2, inode + 1), false),
    ] {
        receipt.source_identity = Some(saved);
        std::fs::write(&path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        let resumed =
            f.services
                .host
                .activate_v(&source, &f.services.catalog, Duration::ZERO, |_| Ok(false));
        assert_eq!(resumed.is_ok(), resumes, "{resumed:?}");
    }
}
