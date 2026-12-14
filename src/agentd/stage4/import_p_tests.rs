//! Handoff P and device presentation regressions (plan slice 2).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gitterm_core::remote::config::WorkspaceLocationConfig;
use serde_json::{json, Map, Value};

use super::floor::Stage4Floor;
use super::host::{DesktopSource, GpuiRoot, Stage4Host};
use super::import_p::{self, LocalTabs, CATALOG_TABS, HOST_TAB_IMPORTS, RECOVERY_DIR, SEED_DIR};
use super::presentation::{PresentationStore, CLAIM_MARKER, GLOBAL_SHARD};
use super::receipt::ReceiptState;

struct Fixture {
    _dir: tempfile::TempDir,
    agent: PathBuf,
    source: PathBuf,
    gpui: PathBuf,
    repo: PathBuf,
    other: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let fixture = Fixture {
        agent: base.join("agent"),
        source: base.join("desktop"),
        gpui: base.join("gpui"),
        repo: base.join("work/repo"),
        other: base.join("work/other"),
        _dir: dir,
    };
    for path in [
        &fixture.agent,
        &fixture.source,
        &fixture.gpui,
        &fixture.repo,
        &fixture.other,
    ] {
        std::fs::create_dir_all(path).unwrap();
    }
    std::fs::create_dir_all(fixture.repo.join("sub")).unwrap();
    fixture
}

fn source(fixture: &Fixture) -> DesktopSource {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(&fixture.source).unwrap();
    DesktopSource {
        root: fixture.source.clone(),
        identity: Some((meta.dev(), meta.ino())),
    }
}

fn write(path: &Path, value: &Value) {
    std::fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
}

fn key(name: &str, dir: &str, location: Option<WorkspaceLocationConfig>) -> String {
    let identity = serde_json::to_string(&(name, dir, &location)).unwrap();
    let mut hash = 0xcbf29ce484222325u64;
    for byte in identity.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("workspace-{hash:016x}")
}

fn catalog(fixture: &Fixture) -> Map<String, Value> {
    json!({
        "active_workspace": 1,
        "collapsed_repo_groups": ["local"],
        "workspaces": [
            {"workspace_uid": "ws-repo", "name": "Repo", "dir": fixture.repo, "active": true,
             "active_tab": 0, "collapsed_issue_groups": ["done"],
             "tabs": [{"dir": fixture.repo, "session_uid": "known"}]},
            {"workspace_uid": "ws-other", "name": "Other", "dir": fixture.other, "active": true,
             "tabs": []},
        ],
    })
    .as_object()
    .unwrap()
    .clone()
}

fn layout(terminals: Value, bottom: &[u64], sidebar: f64) -> Value {
    let panels: Vec<Value> = bottom
        .iter()
        .map(|id| json!({"panel_name": "Session", "children": [], "info": {"panel": format!("session-{id}")}}))
        .collect();
    json!({
        "version": 1,
        "center": {"panel_name": "Stack", "children": [], "info": {"stack": {"sizes": [], "axis": 0}}},
        "bottom_dock": {"panel": {"panel_name": "Tabs", "children": panels, "info": {"tabs": {"active_index": 0}}},
                        "placement": "Bottom", "size": 200.0, "open": true},
        "regions": {"sidebar_width": sidebar, "fonts": {"ui": 13.0, "terminal": 14.0}, "bottom_height": 200.0},
        "terminal_sessions": terminals,
    })
}

fn host(fixture: &Fixture) -> Arc<Stage4Host> {
    let floor = Arc::new(Stage4Floor::load(&fixture.agent));
    Stage4Host::open(&fixture.agent, floor).unwrap()
}

fn gpui(fixture: &Fixture) -> GpuiRoot {
    GpuiRoot {
        path: fixture.gpui.clone(),
        is_default: true,
        confirmed: false,
    }
}

fn read(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

type Applied = RefCell<Vec<(String, Vec<LocalTabs>)>>;

fn recorder(
    applied: &Applied,
) -> impl Fn(&str, &[LocalTabs]) -> super::super::state_handoff::Result<import_p::AppliedTabs> + '_
{
    move |id, tabs| {
        applied.borrow_mut().push((id.to_owned(), tabs.to_vec()));
        Ok(import_p::AppliedTabs {
            catalog_receipt: Some("catalog-revision-7".into()),
            rejected: vec![],
        })
    }
}

fn shard(fixture: &Fixture, key: &str) -> Value {
    read(
        &fixture
            .agent
            .join(import_p::STORE_DIR)
            .join(SEED_DIR)
            .join(format!("{key}.json")),
    )
}

#[test]
fn import_p_layouts() {
    let fixture = fixture();
    write(
        &fixture.source.join("settings.json"),
        &json!({"sidebar_width": 280.0, "font_size": 15.0}),
    );
    let repo_key = key("Repo", fixture.repo.to_str().unwrap(), None);
    // Live root: settings geometry wins over the layout's.
    write(
        &fixture.gpui.join("live-activation.json"),
        &json!({"root": fixture.source, "app_version": "x", "backup": null}),
    );
    write(
        &fixture.gpui.join(format!("layout-{repo_key}.json")),
        &layout(
            json!([
                {"id": 1, "cwd": fixture.repo, "session_uid": "known"},
                {"id": 2, "cwd": fixture.repo.join("sub"), "startup_command": "make", "session_uid": "orphan"},
                {"id": 3, "cwd": fixture.repo, "task_id": "t-1"},
            ]),
            &[3],
            444.0,
        ),
    );
    // A renamed workspace finds its layout through the alias.
    let renamed = key("Other", fixture.other.to_str().unwrap(), None);
    write(
        &fixture.gpui.join("workspace-identities.json"),
        &json!({renamed.clone(): "workspace-00000000000000aa"}),
    );
    write(
        &fixture.gpui.join("layout-workspace-00000000000000aa.json"),
        &layout(json!([]), &[], 300.0),
    );
    // Ambiguous: a saved terminal outside every workspace.
    write(
        &fixture.gpui.join("layout-workspace-00000000000000bb.json"),
        &layout(json!([{"id": 1, "cwd": "/"}]), &[], 300.0),
    );
    let host = host(&fixture);
    host.activate_d(&source(&fixture), &[]).unwrap();
    let applied = Applied::default();
    let receipt = host
        .activate_p(
            &source(&fixture),
            Some(&gpui(&fixture)),
            &catalog(&fixture),
            &recorder(&applied),
        )
        .unwrap();
    assert_eq!(receipt.state, ReceiptState::Active);
    assert_eq!(
        receipt.catalog_receipt.as_deref(),
        Some("catalog-revision-7")
    );
    assert!(host.floor().is_active("p"));

    // One tab and one bottom terminal added for the orphans; the known
    // session is dropped. Nothing else launches (the closure is the only
    // effect).
    let applied = applied.into_inner();
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0].0, receipt.id);
    let tabs = &applied[0].1;
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].workspace_uid, "ws-repo");
    assert_eq!(
        tabs[0].tabs,
        vec![
            json!({"dir": fixture.repo.join("sub"), "startup_command": "make", "session_uid": "orphan"})
        ]
    );
    assert_eq!(
        tabs[0].bottom_terminals,
        vec![json!({"dir": fixture.repo, "task_id": "t-1"})]
    );

    let repo = shard(&fixture, "ws-ws-repo");
    assert!(repo["dock"]["center"].is_object());
    assert!(repo["dock"].get("terminal_sessions").is_none());
    // Live: the layout's fonts and divider give way to settings.
    assert!(repo["regions"].get("sidebar_width").is_none());
    assert!(repo["regions"].get("fonts").is_none());
    assert_eq!(repo["regions"]["bottom_height"], 200.0);
    assert!(shard(&fixture, "ws-ws-other")["dock"].is_object());
    let global = shard(&fixture, GLOBAL_SHARD);
    assert_eq!(global["sidebar_width"], 280.0);
    assert_eq!(global["font_size"], 15.0);
    assert_eq!(
        global["selected_workspace"],
        json!({"workspace_uid": "ws-other"})
    );
    assert_eq!(global["active_tabs"], json!({"ws-repo": 0}));
    assert_eq!(
        global["collapsed_issue_groups"],
        json!({"ws-repo": ["done"]})
    );
    assert_eq!(global["collapsed_repo_groups"], json!(["local"]));
    // The ambiguous layout is kept whole.
    let recovered = fixture
        .agent
        .join(import_p::STORE_DIR)
        .join(SEED_DIR)
        .join(RECOVERY_DIR)
        .join("layout-workspace-00000000000000bb.json");
    assert_eq!(
        std::fs::read(&recovered).unwrap(),
        std::fs::read(fixture.gpui.join("layout-workspace-00000000000000bb.json")).unwrap()
    );
}

#[test]
fn isolated_preview_keeps_the_newest_divider() {
    let fixture = fixture();
    write(
        &fixture.source.join("settings.json"),
        &json!({"sidebar_width": 280.0}),
    );
    let repo_key = key("Repo", fixture.repo.to_str().unwrap(), None);
    write(
        &fixture.gpui.join(format!("layout-{repo_key}.json")),
        &layout(json!([]), &[], 410.0),
    );
    let host = host(&fixture);
    host.activate_d(&source(&fixture), &[]).unwrap();
    let applied = Applied::default();
    host.activate_p(
        &source(&fixture),
        Some(&gpui(&fixture)),
        &catalog(&fixture),
        &recorder(&applied),
    )
    .unwrap();
    assert_eq!(shard(&fixture, GLOBAL_SHARD)["sidebar_width"], 410.0);
    assert_eq!(
        shard(&fixture, "ws-ws-repo")["regions"]["sidebar_width"],
        410.0
    );
}

#[test]
fn a_live_record_for_another_source_blocks_p() {
    let fixture = fixture();
    write(
        &fixture.gpui.join("live-source.json"),
        &json!(fixture.other),
    );
    write(&fixture.gpui.join("layout-1.json"), &json!({}));
    let host = host(&fixture);
    host.activate_d(&source(&fixture), &[]).unwrap();
    let applied = Applied::default();
    let error = host
        .activate_p(
            &source(&fixture),
            Some(&gpui(&fixture)),
            &catalog(&fixture),
            &recorder(&applied),
        )
        .unwrap_err();
    assert!(
        error.to_string().contains("not the desktop source"),
        "{error}"
    );
    assert!(!host.floor().is_active("p"));
}

#[test]
fn import_p_remote_layout() {
    let fixture = fixture();
    write(
        &fixture.gpui.join("remote-workspace-views.json"),
        &json!({"views": [{"key": {"host": "mini", "workspace_uid": "rw-1"}, "name": "Remote", "open": true}],
                "selected": {"host": "mini", "workspace_uid": "rw-1"}}),
    );
    let remote_key = key(
        "Remote",
        "",
        Some(WorkspaceLocationConfig::RemoteAgent {
            remote_id: "mini".into(),
            workspace_id: "rw-1".into(),
            root: String::new(),
        }),
    );
    write(
        &fixture.gpui.join(format!("layout-{remote_key}.json")),
        &layout(
            json!([{"id": 4, "cwd": "/srv/remote/repo", "session_uid": "far"}]),
            &[],
            300.0,
        ),
    );
    let host = host(&fixture);
    host.activate_d(&source(&fixture), &[]).unwrap();
    let applied = Applied::default();
    let receipt = host
        .activate_p(
            &source(&fixture),
            Some(&gpui(&fixture)),
            &catalog(&fixture),
            &recorder(&applied),
        )
        .unwrap();
    // No local catalog tab for a remote workspace (HOST-OWNS-TABS).
    assert!(applied.borrow().is_empty());
    assert!(shard(&fixture, "remote-mini-rw-1")["dock"].is_object());
    let import = read(
        &fixture
            .agent
            .join(import_p::STORE_DIR)
            .join(SEED_DIR)
            .join(HOST_TAB_IMPORTS)
            .join("mini/rw-1.json"),
    );
    // The Stage 3 catalog-import-legacy format, with the handoff ID.
    assert_eq!(
        import,
        json!({"import_id": receipt.id, "settings": {}, "bottom_terminals": [],
               "tabs": [{"dir": "/srv/remote/repo", "session_uid": "far"}]})
    );
    let global = shard(&fixture, GLOBAL_SHARD);
    assert_eq!(
        global["selected_workspace"],
        json!({"remote": {"host": "mini", "workspace_uid": "rw-1"}})
    );
    assert_eq!(global["remote_views"][0]["name"], "Remote");
}

#[test]
fn headless_d_then_p() {
    let fixture = fixture();
    let host = host(&fixture);
    host.activate_d(&source(&fixture), &[]).unwrap();
    let applied = Applied::default();
    // No GPUI root: P waits, and no seed is claimable.
    let pending = host
        .activate_p(
            &source(&fixture),
            None,
            &catalog(&fixture),
            &recorder(&applied),
        )
        .unwrap();
    assert_eq!(pending.state, ReceiptState::Pending);
    assert!(host.presentation_seed().unwrap().is_none());
    // An unconfirmed other root, even one holding layouts, still waits.
    let other = GpuiRoot {
        path: fixture.other.clone(),
        is_default: false,
        confirmed: false,
    };
    write(&fixture.other.join("layout-1.json"), &json!({}));
    assert_eq!(
        host.activate_p(
            &source(&fixture),
            Some(&other),
            &catalog(&fixture),
            &recorder(&applied)
        )
        .unwrap()
        .state,
        ReceiptState::Pending
    );
    assert!(!fixture.agent.join(import_p::STORE_DIR).exists());
    // Later the default root holds layouts: P activates and imports them.
    let repo_key = key("Repo", fixture.repo.to_str().unwrap(), None);
    write(
        &fixture.gpui.join(format!("layout-{repo_key}.json")),
        &layout(json!([]), &[], 300.0),
    );
    let active = host
        .activate_p(
            &source(&fixture),
            Some(&gpui(&fixture)),
            &catalog(&fixture),
            &recorder(&applied),
        )
        .unwrap();
    assert_eq!(active.state, ReceiptState::Active);
    assert_eq!(active.id, pending.id, "the pending receipt's ID carries on");
    assert!(host
        .presentation_seed()
        .unwrap()
        .unwrap()
        .contains_key("ws-ws-repo"));
}

/// Review fix 2: the default GPUI root counts as supplied with no P source
/// file in it (a fresh install or a new Mac). P activates, seeded from the
/// settings' presentation keys and the catalog selection; layouts start at
/// defaults.
#[test]
fn an_empty_default_root_activates_p_from_settings() {
    let fixture = fixture();
    write(
        &fixture.source.join("settings.json"),
        &json!({"theme": "light", "terminal_font_size": 15.0, "sidebar_width": 280.0}),
    );
    assert!(gitterm_core::stage4::gpui_source_files(&fixture.gpui)
        .unwrap()
        .is_empty());
    let host = host(&fixture);
    host.activate_d(&source(&fixture), &[]).unwrap();
    let applied = Applied::default();
    let receipt = host
        .activate_p(
            &source(&fixture),
            Some(&gpui(&fixture)),
            &catalog(&fixture),
            &recorder(&applied),
        )
        .unwrap();
    assert_eq!(receipt.state, ReceiptState::Active);
    assert!(host.floor().is_active("p"));
    let global = shard(&fixture, GLOBAL_SHARD);
    assert_eq!(global["theme"], "light");
    assert_eq!(global["terminal_font_size"], 15.0);
    assert_eq!(global["sidebar_width"], 280.0);
    assert_eq!(
        global["selected_workspace"],
        json!({"workspace_uid": "ws-other"})
    );
    assert!(!fixture
        .agent
        .join(import_p::STORE_DIR)
        .join(SEED_DIR)
        .join("ws-ws-repo.json")
        .exists());
}

#[test]
fn p_needs_d() {
    let fixture = fixture();
    let applied = Applied::default();
    let error = host(&fixture)
        .activate_p(
            &source(&fixture),
            Some(&gpui(&fixture)),
            &catalog(&fixture),
            &recorder(&applied),
        )
        .unwrap_err();
    assert!(error.to_string().contains("settings move first"), "{error}");
}

#[test]
fn import_p_interrupted() {
    for after_rename in [false, true] {
        let fixture = fixture();
        let repo_key = key("Repo", fixture.repo.to_str().unwrap(), None);
        write(
            &fixture.gpui.join(format!("layout-{repo_key}.json")),
            &layout(json!([{"id": 2, "cwd": fixture.repo}]), &[], 300.0),
        );
        let host = host(&fixture);
        host.activate_d(&source(&fixture), &[]).unwrap();
        // The catalog write fails once: the receipt stays staged.
        let failing = |_: &str,
                       _: &[LocalTabs]|
         -> super::super::state_handoff::Result<import_p::AppliedTabs> {
            Err(super::super::state_handoff::HandoffError::Io(
                "agent stopped".into(),
            ))
        };
        host.activate_p(
            &source(&fixture),
            Some(&gpui(&fixture)),
            &catalog(&fixture),
            &failing,
        )
        .unwrap_err();
        assert!(!host.floor().is_active("p"));
        let receipt_path = super::receipt::receipt_path(&fixture.agent, "p");
        let staged: super::receipt::HandoffReceipt =
            serde_json::from_value(read(&receipt_path)).unwrap();
        assert_eq!(staged.state, ReceiptState::Staged);
        if after_rename {
            std::fs::rename(
                fixture
                    .agent
                    .join(super::import_d::STAGING_DIR)
                    .join(format!("p-{}", staged.id)),
                fixture.agent.join(import_p::STORE_DIR),
            )
            .unwrap();
        }
        // The retry reads no source: the layouts are gone.
        for entry in std::fs::read_dir(&fixture.gpui).unwrap() {
            std::fs::remove_file(entry.unwrap().path()).unwrap();
        }
        let applied = Applied::default();
        let receipt = host
            .activate_p(
                &source(&fixture),
                Some(&gpui(&fixture)),
                &catalog(&fixture),
                &recorder(&applied),
            )
            .unwrap();
        assert_eq!(receipt.state, ReceiptState::Active);
        assert_eq!(receipt.id, staged.id);
        // The same handoff ID again, so the Stage 3 writer applies it once.
        assert_eq!(applied.borrow()[0].0, staged.id);
        assert!(fixture
            .agent
            .join(import_p::STORE_DIR)
            .join(CATALOG_TABS)
            .exists());
    }
}

fn device_ids() -> (String, String) {
    (
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    )
}

#[test]
fn seed_is_claimed_once() {
    let fixture = fixture();
    let store = PresentationStore::open(&fixture.agent).unwrap();
    let mut seed = super::presentation::Seed::new();
    seed.insert(
        GLOBAL_SHARD.into(),
        json!({"sidebar_width": 320.0}).as_object().unwrap().clone(),
    );
    let (first, second) = device_ids();
    let claimed = store.device(&first, Some(&seed)).unwrap();
    assert!(claimed.seeded);
    assert_eq!(claimed.shards[0].fields["sidebar_width"], 320.0);
    // A second device, even an eligible one, starts from defaults.
    let later = store.device(&second, Some(&seed)).unwrap();
    assert!(!later.seeded);
    assert!(later.shards.is_empty());
    // A restart keeps the claim with the first device.
    drop(store);
    let store = PresentationStore::open(&fixture.agent).unwrap();
    let third = uuid::Uuid::new_v4().to_string();
    assert!(!store.device(&third, Some(&seed)).unwrap().seeded);
    assert!(store.device(&first, None).unwrap().seeded);
    assert!(fixture
        .agent
        .join(super::presentation::DEVICES_DIR)
        .join(&first)
        .join(CLAIM_MARKER)
        .exists());
}

#[test]
fn two_devices_independent() {
    let fixture = fixture();
    let store = PresentationStore::open(&fixture.agent).unwrap();
    let (laptop, desk) = device_ids();
    store.device(&laptop, None).unwrap();
    store.device(&desk, None).unwrap();
    let mut fields = Map::new();
    fields.insert("sidebar_width".into(), json!(250.0));
    store
        .patch(&laptop, "r-1", GLOBAL_SHARD, 0, fields.clone())
        .unwrap();
    fields.insert("sidebar_width".into(), json!(500.0));
    store.patch(&desk, "r-1", GLOBAL_SHARD, 0, fields).unwrap();
    assert_eq!(
        store.device(&laptop, None).unwrap().shards[0].fields["sidebar_width"],
        250.0
    );
    assert_eq!(
        store.device(&desk, None).unwrap().shards[0].fields["sidebar_width"],
        500.0
    );
    // A shard key never selects another device or escapes the record.
    for bad in [
        format!("../{desk}/global"),
        "global/../../x".to_owned(),
        "ws-".to_owned(),
        "other".to_owned(),
    ] {
        assert!(matches!(
            store.patch(&laptop, "r-2", &bad, 0, Map::new()),
            Err(super::store::PatchError::Invalid(_))
        ));
    }
    assert!(store.device("../escape", None).is_err());
}

#[test]
fn presentation_patch_conflicts_and_retries() {
    let fixture = fixture();
    let store = PresentationStore::open(&fixture.agent).unwrap();
    let device = uuid::Uuid::new_v4().to_string();
    store.device(&device, None).unwrap();
    let mut fields = Map::new();
    fields.insert("dock".into(), json!({"version": 1}));
    let first = store
        .patch(&device, "a", "ws-1", 0, fields.clone())
        .unwrap();
    assert_eq!(
        store
            .patch(&device, "a", "ws-1", 0, fields.clone())
            .unwrap(),
        first
    );
    assert!(matches!(
        store.patch(&device, "b", "ws-1", 0, fields),
        Err(super::store::PatchError::Conflict(_))
    ));
}

/// Review fix 2: a layout matched by key whose terminal lies outside the
/// workspace's roots goes to recovery at staging (the catalog would refuse
/// the whole intent and leave P staged for good).
#[test]
fn key_match_outside_roots_goes_to_recovery() {
    let fixture = fixture();
    let repo_key = key("Repo", fixture.repo.to_str().unwrap(), None);
    let name = format!("layout-{repo_key}.json");
    write(
        &fixture.gpui.join(&name),
        &layout(json!([{"id": 1, "cwd": fixture.other}]), &[], 300.0),
    );
    let host = host(&fixture);
    host.activate_d(&source(&fixture), &[]).unwrap();
    let applied = Applied::default();
    let receipt = host
        .activate_p(
            &source(&fixture),
            Some(&gpui(&fixture)),
            &catalog(&fixture),
            &recorder(&applied),
        )
        .unwrap();
    assert_eq!(receipt.state, ReceiptState::Active);
    assert!(applied.borrow().is_empty(), "no catalog intent is sent");
    assert!(fixture
        .agent
        .join(import_p::STORE_DIR)
        .join(SEED_DIR)
        .join(RECOVERY_DIR)
        .join(&name)
        .exists());
}

/// Review fix 2: a workspace the catalog refuses at finish (removed since
/// staging) goes to recovery and P still activates.
#[test]
fn refused_workspace_at_finish_goes_to_recovery() {
    let fixture = fixture();
    let repo_key = key("Repo", fixture.repo.to_str().unwrap(), None);
    write(
        &fixture.gpui.join(format!("layout-{repo_key}.json")),
        &layout(json!([{"id": 2, "cwd": fixture.repo}]), &[], 300.0),
    );
    let host = host(&fixture);
    host.activate_d(&source(&fixture), &[]).unwrap();
    let refusing = |_: &str,
                    tabs: &[LocalTabs]|
     -> super::super::state_handoff::Result<import_p::AppliedTabs> {
        Ok(import_p::AppliedTabs {
            catalog_receipt: None,
            rejected: tabs
                .iter()
                .map(|tabs| (tabs.clone(), "Target".into()))
                .collect(),
        })
    };
    let receipt = host
        .activate_p(
            &source(&fixture),
            Some(&gpui(&fixture)),
            &catalog(&fixture),
            &refusing,
        )
        .unwrap();
    assert_eq!(receipt.state, ReceiptState::Active);
    assert!(host.floor().is_active("p"));
    let kept = read(
        &fixture
            .agent
            .join(import_p::STORE_DIR)
            .join(SEED_DIR)
            .join(RECOVERY_DIR)
            .join("catalog-tabs-ws-repo.json"),
    );
    assert_eq!(kept["reason"], "Target");
    assert_eq!(kept["tabs"][0]["dir"], json!(fixture.repo));
}

/// Review fix 5: a stage that stopped part way (its staging directory left
/// behind, the receipt still pending) and a crashed run's directory do not
/// stop the retry with "File exists".
#[test]
fn p_retry_after_partial_stage() {
    let fixture = fixture();
    let host = host(&fixture);
    host.activate_d(&source(&fixture), &[]).unwrap();
    let applied = Applied::default();
    let pending = host
        .activate_p(
            &source(&fixture),
            None,
            &catalog(&fixture),
            &recorder(&applied),
        )
        .unwrap();
    let staging = fixture.agent.join(super::import_d::STAGING_DIR);
    let partial = staging.join(format!("p-{}", pending.id));
    std::fs::create_dir_all(partial.join(SEED_DIR)).unwrap();
    let crashed = staging.join("p-crashed-run");
    std::fs::create_dir_all(&crashed).unwrap();
    let repo_key = key("Repo", fixture.repo.to_str().unwrap(), None);
    write(
        &fixture.gpui.join(format!("layout-{repo_key}.json")),
        &layout(json!([]), &[], 300.0),
    );
    let active = host
        .activate_p(
            &source(&fixture),
            Some(&gpui(&fixture)),
            &catalog(&fixture),
            &recorder(&applied),
        )
        .unwrap();
    assert_eq!(active.state, ReceiptState::Active);
    assert!(!crashed.exists(), "a crashed run's staging is cleaned up");
}

/// Review finding 12: damaged alias, view and Live records go to recovery
/// whole and P still activates (and still imports its layouts).
#[test]
fn corrupt_p_records_go_to_recovery() {
    let fixture = fixture();
    let corrupt = [
        "workspace-identities.json",
        "remote-workspace-views.json",
        "live-source.json",
        "live-activation.json",
    ];
    for name in corrupt {
        std::fs::write(fixture.gpui.join(name), b"{\"truncated\":").unwrap();
    }
    let repo_key = key("Repo", fixture.repo.to_str().unwrap(), None);
    write(
        &fixture.gpui.join(format!("layout-{repo_key}.json")),
        &layout(
            json!([{"id": 1, "cwd": fixture.repo, "session_uid": "known"}]),
            &[],
            300.0,
        ),
    );
    let host = host(&fixture);
    host.activate_d(&source(&fixture), &[]).unwrap();
    let applied = Applied::default();
    let receipt = host
        .activate_p(
            &source(&fixture),
            Some(&gpui(&fixture)),
            &catalog(&fixture),
            &recorder(&applied),
        )
        .unwrap();
    assert_eq!(receipt.state, ReceiptState::Active);
    let recovery = fixture
        .agent
        .join(import_p::STORE_DIR)
        .join(SEED_DIR)
        .join(RECOVERY_DIR);
    for name in corrupt {
        assert_eq!(
            std::fs::read(recovery.join(name)).unwrap(),
            b"{\"truncated\":",
            "{name}"
        );
    }
    assert!(shard(&fixture, "ws-ws-repo").get("dock").is_some());
}
