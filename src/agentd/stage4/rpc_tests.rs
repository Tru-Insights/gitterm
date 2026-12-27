//! Stage 4 services, called with the principals the local-owner listener
//! gives them (plan slice 2: `settings_principals`, two devices).

use std::sync::Arc;

use serde_json::json;
use tonic::{Code, Request};

use super::floor::Stage4Floor;
use super::host::{DesktopSource, Stage4Host};
use super::presentation::PresentationStore;
use super::rpc::{DevicePresentationRpc, HostSettingsRpc, Stage4Services};
use crate::agentd::device_identity::{DesktopIdentity, MemoryBinding, OsBinding, OwnerProof};
use crate::agentd::local_owner_server::LocalOwnerConnection;
use crate::agentd::protocol::v6 as pb;
use crate::agentd::protocol::v6::device_presentation_server::DevicePresentation;
use crate::agentd::protocol::v6::host_settings_server::HostSettings;
use gitterm_core::remote::local_owner::{device_proof, DEVICE_METADATA};

pub(in crate::agentd) struct Fixture {
    pub(in crate::agentd) _dir: tempfile::TempDir,
    pub(in crate::agentd) services: Arc<Stage4Services>,
    pub(in crate::agentd) proofs: Vec<String>,
}

async fn fixture() -> Fixture {
    fixture_with(
        br#"{"editor": "zed", "chat": {"default_model": "opus", "remember_last": true}}"#,
        false,
    )
    .await
}

/// `settings` as the desktop `settings.json`; with `default_gpui`, an empty
/// `gpui` directory beside the agent root is the agent's default GPUI root.
pub(in crate::agentd) async fn fixture_with(settings: &[u8], default_gpui: bool) -> Fixture {
    fixture_with_document(
        settings,
        default_gpui,
        |_| json!({"workspaces": [], "active_workspace": 0}),
    )
    .await
}

pub(in crate::agentd) async fn fixture_with_document(
    settings: &[u8],
    default_gpui: bool,
    document: impl FnOnce(&std::path::Path) -> serde_json::Value,
) -> Fixture {
    fixture_with_tasks(settings, default_gpui, document, None).await
}

async fn fixture_with_tasks(
    settings: &[u8],
    default_gpui: bool,
    document: impl FnOnce(&std::path::Path) -> serde_json::Value,
    tasks: Option<super::rpc::TaskOwner>,
) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let agent = base.join("agent");
    let source = base.join("desktop");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("settings.json"), settings).unwrap();
    let default_gpui_root = default_gpui.then(|| base.join("gpui"));
    if let Some(root) = &default_gpui_root {
        std::fs::create_dir_all(root).unwrap();
    }
    let host = Stage4Host::open(&agent, Arc::new(Stage4Floor::load(&agent))).unwrap();
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(&source).unwrap();
    host.activate_d(
        &DesktopSource {
            root: source,
            identity: Some((meta.dev(), meta.ino())),
        },
        &[],
    )
    .unwrap();
    let os = Arc::new(MemoryBinding::default());
    let identity = DesktopIdentity::new(&agent, os as Arc<dyn OsBinding>);
    let owner = OwnerProof::from_local_owner_connection();
    let proofs = [[1u8; 32], [2u8; 32]]
        .iter()
        .enumerate()
        .map(|(index, secret)| {
            let receipt = identity
                .enroll(&owner, &format!("enroll-{index}"), secret, "desk")
                .unwrap();
            device_proof(&receipt.device_id, secret)
        })
        .collect();
    let catalog_root = base.join("catalog");
    std::fs::create_dir_all(&catalog_root).unwrap();
    if default_gpui {
        // P reads the catalog's selection: activate it for the same source.
        let meta = std::fs::metadata(base.join("desktop")).unwrap();
        crate::agentd::workspace_catalog::initialize(
            &catalog_root,
            crate::agentd::workspace_catalog::Activation {
                source: base.join("desktop"),
                source_identity: Some((meta.dev(), meta.ino())),
                backup: None,
                source_file: None,
                replaces: None,
            },
            document(&base).as_object().unwrap().clone(),
        )
        .unwrap();
    }
    let catalog = crate::agentd::workspace_catalog::CatalogWriter::start(catalog_root)
        .await
        .unwrap();
    let services = Stage4Services::new(
        host,
        Arc::new(PresentationStore::open(&agent).unwrap()),
        Some(identity),
        catalog,
        default_gpui_root,
        tasks,
    )
    .unwrap();
    Fixture {
        _dir: dir,
        services,
        proofs,
    }
}

pub(in crate::agentd) fn request<T>(message: T, owner: bool, proof: Option<&str>) -> Request<T> {
    let mut request = Request::new(message);
    if owner {
        request.extensions_mut().insert(LocalOwnerConnection {
            peer: "127.0.0.1:9".parse().unwrap(),
            stores: Default::default(),
        });
    }
    if let Some(proof) = proof {
        request
            .metadata_mut()
            .insert(DEVICE_METADATA, proof.parse().unwrap());
    }
    request
}

fn editor_patch(request_id: &str, value: &str) -> pb::HostSettingsPatchRequest {
    pb::HostSettingsPatchRequest {
        request_id: request_id.into(),
        groups: vec![pb::HostSettingsGroupPatch {
            group: "editor".into(),
            expected_revision: 1,
            json: json!(value).to_string(),
        }],
    }
}

#[tokio::test]
async fn settings_principals() {
    let fixture = fixture().await;
    let rpc = HostSettingsRpc(fixture.services.clone());
    // No owner proof (the shared bearer, loopback or remote, or a phone):
    // denied. Owner proof without a device: denied.
    for (owner, proof) in [
        (false, None),
        (false, Some(fixture.proofs[0].as_str())),
        (true, None),
    ] {
        let status = rpc
            .patch(request(editor_patch("p-1", "vim"), owner, proof))
            .await
            .unwrap_err();
        assert_eq!(status.code(), Code::PermissionDenied, "owner {owner}");
    }
    // A forged device proof is an error, never a downgrade.
    let forged = device_proof("not-a-device", &[9; 32]);
    assert!(rpc
        .patch(request(editor_patch("p-1", "vim"), true, Some(&forged)))
        .await
        .is_err());
    // Reads need a verified device too (plan §3.2): owner-only is denied.
    for (owner, proof) in [(true, None), (false, Some(fixture.proofs[0].as_str()))] {
        assert_eq!(
            rpc.get(request(pb::HostSettingsGetRequest {}, owner, proof))
                .await
                .unwrap_err()
                .code(),
            Code::PermissionDenied
        );
        assert_eq!(
            rpc.watch(request(
                pb::HostSettingsWatchRequest::default(),
                owner,
                proof
            ))
            .await
            .err()
            .unwrap()
            .code(),
            Code::PermissionDenied
        );
    }
    let snapshot = rpc
        .get(request(
            pb::HostSettingsGetRequest {},
            true,
            Some(&fixture.proofs[0]),
        ))
        .await
        .unwrap()
        .into_inner();
    let editor = snapshot
        .groups
        .iter()
        .find(|group| group.name == "editor")
        .unwrap();
    assert_eq!(editor.json, "\"zed\"");
    // Positive control: the local owner plus a verified device.
    let receipt = rpc
        .patch(request(
            editor_patch("p-1", "vim"),
            true,
            Some(&fixture.proofs[0]),
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(receipt.groups[0].json, "\"vim\"");
    // A stale revision is ABORTED and writes nothing.
    let stale = rpc
        .patch(request(
            editor_patch("p-2", "emacs"),
            true,
            Some(&fixture.proofs[1]),
        ))
        .await
        .unwrap_err();
    assert_eq!(stale.code(), Code::Aborted);
    let pick = rpc
        .remember_chat_pick(request(
            pb::RememberChatPickRequest {
                request_id: "pick".into(),
                pick: Some(pb::remember_chat_pick_request::Pick::Model("sonnet".into())),
            },
            true,
            Some(&fixture.proofs[1]),
        ))
        .await
        .unwrap()
        .into_inner();
    let chat = pick
        .groups
        .iter()
        .find(|group| group.name == "chat")
        .unwrap();
    assert!(chat.json.contains("sonnet"), "{}", chat.json);
}

#[tokio::test]
async fn settings_watch_keeps_every_group_in_a_multi_group_patch() {
    use futures_util::StreamExt as _;
    use pb::host_settings_event::Event;

    let fixture = fixture().await;
    let rpc = HostSettingsRpc(fixture.services.clone());
    let proof = Some(fixture.proofs[0].as_str());
    let watch = |groups| {
        rpc.watch(request(
            pb::HostSettingsWatchRequest {
                from_revision: 0,
                groups,
            },
            true,
            proof,
        ))
    };
    let mut all = watch(Vec::new()).await.unwrap().into_inner();
    let mut speech = watch(vec!["stt_enabled".into()])
        .await
        .unwrap()
        .into_inner();
    let Some(Event::Snapshot(snapshot)) = all.next().await.unwrap().unwrap().event else {
        panic!("initial settings snapshot");
    };
    assert!(matches!(
        speech.next().await.unwrap().unwrap().event,
        Some(Event::Snapshot(_))
    ));
    assert!(snapshot.groups.iter().any(|group| group.name == "editor"));
    let mut patch = editor_patch("multiple-settings", "vim");
    patch.groups.push(pb::HostSettingsGroupPatch {
        group: "stt_enabled".into(),
        json: "false".into(),
        expected_revision: 0,
    });
    let revision = rpc
        .patch(request(patch, true, proof))
        .await
        .unwrap()
        .into_inner()
        .revision;
    for (events, names) in [
        (&mut all, &["editor", "stt_enabled"][..]),
        (&mut speech, &["stt_enabled"][..]),
    ] {
        for &name in names {
            let event = tokio::time::timeout(std::time::Duration::from_secs(2), events.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(event.revision, revision);
            let Some(Event::Delta(group)) = event.event else {
                panic!("settings delta")
            };
            assert_eq!(group.name, name);
            if name == "stt_enabled" {
                assert_eq!(group.json, "false");
            }
            assert_eq!(group.revision, revision);
        }
    }
}

#[tokio::test]
async fn presentation_needs_p_and_a_device() {
    let fixture = fixture().await;
    let rpc = DevicePresentationRpc(fixture.services.clone());
    // P is not active: presentation is refused, and not advertised.
    let status = rpc
        .get(request(
            pb::PresentationGetRequest {},
            true,
            Some(&fixture.proofs[0]),
        ))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::FailedPrecondition);
    // Review fix 3: Patch and Watch wait for P as well, and open no device
    // record (one opened now would never claim the seed).
    let patch = rpc
        .patch(request(
            pb::PresentationPatchRequest {
                request_id: "early".into(),
                shard: "global".into(),
                expected_revision: 0,
                fields_json: json!({"sidebar_width": 250.0}).to_string(),
            },
            true,
            Some(&fixture.proofs[0]),
        ))
        .await
        .unwrap_err();
    assert_eq!(patch.code(), Code::FailedPrecondition);
    let watch = rpc
        .watch(request(
            pb::PresentationWatchRequest {},
            true,
            Some(&fixture.proofs[0]),
        ))
        .await
        .err()
        .unwrap();
    assert_eq!(watch.code(), Code::FailedPrecondition);
    let devices = fixture
        .services
        .host
        .root()
        .join(super::presentation::DEVICES_DIR);
    assert!(std::fs::read_dir(&devices)
        .map(|entries| entries.flatten().all(|entry| !entry.path().is_dir()))
        .unwrap_or(true));
    let capabilities = fixture.services.capabilities();
    assert!(capabilities.contains(&gitterm_core::stage4::HOST_SETTINGS_CAPABILITY.to_owned()));
    assert!(capabilities.contains(&gitterm_core::stage4::ACTIVATION_CAPABILITY.to_owned()));
    assert!(
        !capabilities.contains(&gitterm_core::stage4::DEVICE_PRESENTATION_CAPABILITY.to_owned())
    );
}

#[tokio::test]
async fn two_devices_patch_their_own_shards_over_rpc() {
    let fixture = fixture().await;
    // Make P active with an empty seed (no GPUI layouts to import).
    let lock = gitterm_core::state_lock::StateLock::acquire_named_in_existing_root(
        fixture.services.host.root(),
        ".probe.lock",
    )
    .unwrap();
    fixture.services.host.floor().raise(&lock, "p").unwrap();
    std::fs::create_dir_all(
        fixture
            .services
            .host
            .root()
            .join(super::import_p::STORE_DIR)
            .join(super::import_p::SEED_DIR),
    )
    .unwrap();
    let rpc = DevicePresentationRpc(fixture.services.clone());
    // Owner without a device: denied.
    assert_eq!(
        rpc.get(request(pb::PresentationGetRequest {}, true, None))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    let patch = |id: &str, width: f64| pb::PresentationPatchRequest {
        request_id: id.into(),
        shard: "global".into(),
        expected_revision: 0,
        fields_json: json!({"sidebar_width": width}).to_string(),
    };
    rpc.patch(request(patch("a", 250.0), true, Some(&fixture.proofs[0])))
        .await
        .unwrap();
    rpc.patch(request(patch("a", 500.0), true, Some(&fixture.proofs[1])))
        .await
        .unwrap();
    let mut widths = vec![];
    for proof in &fixture.proofs {
        let snapshot = rpc
            .get(request(pb::PresentationGetRequest {}, true, Some(proof)))
            .await
            .unwrap()
            .into_inner();
        widths.push(snapshot.shards[0].json.clone());
    }
    assert_eq!(
        widths,
        vec![r#"{"sidebar_width":250.0}"#, r#"{"sidebar_width":500.0}"#]
    );
    // A shard key cannot name another device's record.
    let status = rpc
        .patch(request(
            pb::PresentationPatchRequest {
                shard: "../x/global".into(),
                ..patch("b", 1.0)
            },
            true,
            Some(&fixture.proofs[0]),
        ))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
}

/// Review finding 9: `ActivateDesktopState` checks the GPUI's file list
/// against what the agent reads itself; a mismatch is a retryable conflict
/// and imports nothing.
#[tokio::test]
async fn activation_checks_the_gpui_root_digests() {
    use crate::agentd::protocol::v6::stage4_activation_server::Stage4Activation;
    let fixture = fixture_with(br#"{"theme":"light"}"#, true).await;
    let gpui = fixture.services.host.root().parent().unwrap().join("gpui");
    std::fs::create_dir_all(&gpui).unwrap();
    std::fs::write(gpui.join("layout-a.json"), br#"{"version":1}"#).unwrap();
    let listed = |root: &std::path::Path| -> Vec<pb::Stage4SourceFile> {
        gitterm_core::stage4::gpui_source_files(root)
            .unwrap()
            .into_iter()
            .map(|file| pb::Stage4SourceFile {
                name: file.name,
                size: file.size,
                modified_unix_nanos: file.modified_unix_nanos,
                sha256: file.sha256,
            })
            .collect()
    };
    let rpc = super::rpc::Stage4ActivationRpc(fixture.services.clone());
    let activate = |files: Vec<pb::Stage4SourceFile>| {
        request(
            pb::ActivateDesktopStateRequest {
                gpui_root: gpui.to_string_lossy().into_owned(),
                files,
                confirmed: false,
            },
            true,
            Some(&fixture.proofs[0]),
        )
    };
    let stale = listed(&gpui);
    std::fs::write(gpui.join("layout-a.json"), br#"{"version":1,"x":1}"#).unwrap();
    let refused = rpc
        .activate_desktop_state(activate(stale))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Code::Aborted, "{refused:?}");
    let missing = rpc
        .activate_desktop_state(activate(vec![]))
        .await
        .unwrap_err();
    assert_eq!(missing.code(), Code::Aborted);
    assert!(!fixture
        .services
        .host
        .floor()
        .is_active(gitterm_core::stage4::HANDOFF_PRESENTATION));
    let current = rpc.activate_desktop_state(activate(listed(&gpui))).await;
    assert_ne!(
        current.map(|_| ()).map_err(|status| status.code()),
        Err(Code::Aborted)
    );
}

#[tokio::test]
async fn activate_desktop_state_fenced_by_agent() {
    use crate::agentd::protocol::v6::stage4_activation_server::Stage4Activation;
    use gitterm_core::state_lock::{StateLock, LOCK_FILE};
    use std::os::unix::fs::MetadataExt as _;

    let fixture = fixture_with(br#"{"theme":"light"}"#, true).await;
    let gpui = fixture.services.host.root().parent().unwrap().join("gpui");
    let rpc = super::rpc::Stage4ActivationRpc(fixture.services.clone());
    let activate = |confirmed| {
        request(
            pb::ActivateDesktopStateRequest {
                gpui_root: gpui.to_string_lossy().into_owned(),
                files: vec![],
                confirmed,
            },
            true,
            Some(&fixture.proofs[0]),
        )
    };
    let old = StateLock::acquire(&gpui).unwrap();
    let file = gpui.join(LOCK_FILE);
    let inode = std::fs::metadata(&file).unwrap().ino();
    for confirmed in [false, true] {
        let refused = rpc
            .activate_desktop_state(activate(confirmed))
            .await
            .unwrap_err();
        assert_eq!(refused.code(), Code::FailedPrecondition);
        assert_eq!(
            refused.message(),
            "An older GitTerm is still running; quit it and retry"
        );
    }
    drop(old);
    rpc.activate_desktop_state(activate(false)).await.unwrap();
    let held = StateLock::acquire(&gpui).unwrap();
    assert_eq!(std::fs::metadata(&file).unwrap().ino(), inode);

    // Active P has no reason to open this file. A linked lock file would
    // fail StateLock's single-link validation if the RPC tried opening it.
    std::fs::hard_link(&file, gpui.join("lock-inode-probe")).unwrap();
    rpc.activate_desktop_state(activate(false)).await.unwrap();
    drop(held);
}

/// Review fix 2: a Live GPUI's default root with no `layout-*.json` (a fresh
/// install or a new Mac) counts as supplied. P activates, seeded from the
/// settings' presentation keys, and a presentation edit is saved.
#[tokio::test]
async fn an_empty_default_gpui_root_activates_p() {
    use crate::agentd::protocol::v6::stage4_activation_server::Stage4Activation;
    let fixture = fixture_with(
        br#"{"theme": "light", "ui_font_size": 15.0, "sidebar_width": 280.0}"#,
        true,
    )
    .await;
    let gpui = fixture.services.host.root().parent().unwrap().join("gpui");
    assert!(gitterm_core::stage4::gpui_source_files(&gpui)
        .unwrap()
        .is_empty());
    let receipts = super::rpc::Stage4ActivationRpc(fixture.services.clone())
        .activate_desktop_state(request(
            pb::ActivateDesktopStateRequest {
                gpui_root: gpui.to_string_lossy().into_owned(),
                files: vec![],
                confirmed: false,
            },
            true,
            Some(&fixture.proofs[0]),
        ))
        .await
        .unwrap()
        .into_inner()
        .receipts;
    assert!(
        fixture
            .services
            .host
            .floor()
            .is_active(gitterm_core::stage4::HANDOFF_PRESENTATION),
        "{receipts:?}"
    );
    assert!(receipts.iter().any(|receipt| {
        receipt.handoff == gitterm_core::stage4::HANDOFF_CONNECTIONS && receipt.state == "active"
    }));
    let catalog = fixture.services.catalog.snapshot().unwrap();
    assert!(!catalog.document.contains_key("active_workspace"));
    assert!(catalog.phone_rows.is_ok());
    assert!(catalog.task_workspaces.is_ok());
    let rpc = DevicePresentationRpc(fixture.services.clone());
    let get = || async {
        let snapshot = rpc
            .get(request(
                pb::PresentationGetRequest {},
                true,
                Some(&fixture.proofs[0]),
            ))
            .await
            .unwrap()
            .into_inner();
        let global = snapshot
            .shards
            .into_iter()
            .find(|shard| shard.key == "global")
            .unwrap();
        let fields: serde_json::Value = serde_json::from_str(&global.json).unwrap();
        (global.revision, fields)
    };
    let (revision, global) = get().await;
    assert_eq!(global["theme"], "light");
    assert_eq!(global["ui_font_size"], 15.0);
    assert_eq!(global["sidebar_width"], 280.0);
    rpc.patch(request(
        pb::PresentationPatchRequest {
            request_id: "edit".into(),
            shard: "global".into(),
            expected_revision: revision,
            fields_json: json!({"theme": "dark"}).to_string(),
        },
        true,
        Some(&fixture.proofs[0]),
    ))
    .await
    .unwrap();
    assert_eq!(get().await.1["theme"], "dark");
}

#[tokio::test]
async fn combined_desktop_activation_drains_k_before_stage6() {
    use crate::agentd::protocol::v6::stage4_activation_server::Stage4Activation;
    use gitterm_core::stage4;
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };

    let attempted = Arc::new(AtomicBool::new(false));
    let transfer_attempted = attempted.clone();
    let fixture = fixture_with_tasks(
        b"{}",
        true,
        |_| json!({"workspaces": [], "active_workspace": 0}),
        Some(Arc::new(move || {
            transfer_attempted.store(true, Ordering::Release);
            None
        })),
    )
    .await;
    let host = &fixture.services.host;
    let gpui = host.root().parent().unwrap().join("gpui");
    let older = Arc::default();
    let mut headers = tonic::metadata::MetadataMap::new();
    headers.insert(stage4::STORES_HEADER, "d,p,n".parse().unwrap());
    host.floor().admit(&headers, Some(&older)).unwrap();
    let before_marks = Arc::default();
    headers.insert(stage4::STORES_HEADER, "d,p,n,k".parse().unwrap());
    host.floor().admit(&headers, Some(&before_marks)).unwrap();
    let mut request = request(
        pb::ActivateDesktopStateRequest {
            gpui_root: gpui.to_string_lossy().into_owned(),
            ..Default::default()
        },
        true,
        Some(&fixture.proofs[0]),
    );
    request.metadata_mut().insert(
        stage4::STORES_HEADER,
        stage4::stores_header_value(stage4::CLIENT_STORES)
            .parse()
            .unwrap(),
    );
    let rpc = super::rpc::Stage4ActivationRpc(fixture.services.clone());
    let activating = tokio::spawn(async move { rpc.activate_desktop_state(request).await });
    let receipt_path = super::receipt::receipt_path(host.root(), stage4::HANDOFF_WORK);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !receipt_path.is_file() {
            assert!(!activating.is_finished(), "activation skipped the K drain");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("K did not stage its receipt");
    assert!(!host.floor().is_active(stage4::HANDOFF_WORK));
    assert!(!attempted.load(Ordering::Acquire));
    drop(older);
    let receipt_path = super::receipt::receipt_path(host.root(), stage4::HANDOFF_REVIEW_MARKS);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !receipt_path.is_file() {
            assert!(!activating.is_finished(), "activation skipped the V drain");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("V did not stage its receipt");
    assert!(host.floor().is_active(stage4::HANDOFF_WORK));
    assert!(!host.floor().is_active(stage4::HANDOFF_REVIEW_MARKS));
    assert!(!attempted.load(Ordering::Acquire));
    drop(before_marks);
    let result = activating.await.unwrap().unwrap_err();
    assert_eq!(result.code(), Code::Unavailable);
    assert!(attempted.load(Ordering::Acquire));
    assert!(host.floor().is_active(stage4::HANDOFF_WORK));
    assert!(host.floor().is_active(stage4::HANDOFF_REVIEW_MARKS));
    fixture.services.shutdown_work().await;
}
