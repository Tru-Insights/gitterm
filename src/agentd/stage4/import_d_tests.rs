//! Handoff D regressions (plan slice 2): the split, a second run, an
//! interrupted run, the desktop fence and the agent-side readers.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gitterm_core::state_lock::{self, StateLock};
use serde_json::{json, Value};

use super::floor::Stage4Floor;
use super::host::{DesktopSource, Stage4Host, DESKTOP_BUSY};
use super::host_settings::{ChatPick, HOST_SETTINGS_FILE};
use super::import_d::{CatalogFolder, PRESENTATION_PART, STAGING_DIR, STORE_DIR};
use super::receipt::{self, ReceiptState};
use super::store::GroupPatch;

struct Fixture {
    _dir: tempfile::TempDir,
    agent: PathBuf,
    source: PathBuf,
    workspace: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let agent = base.join("agent");
    let source = base.join("desktop");
    let workspace = base.join("work/repo");
    for path in [&agent, &source, &workspace] {
        std::fs::create_dir_all(path).unwrap();
    }
    Fixture {
        _dir: dir,
        agent,
        source,
        workspace,
    }
}

fn source(fixture: &Fixture) -> DesktopSource {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(&fixture.source).unwrap();
    DesktopSource {
        root: fixture.source.clone(),
        identity: Some((meta.dev(), meta.ino())),
    }
}

fn catalog(fixture: &Fixture) -> Vec<CatalogFolder> {
    vec![CatalogFolder {
        dir: fixture.workspace.clone(),
        workspace_uid: "ws-1".into(),
    }]
}

fn host(fixture: &Fixture) -> Arc<Stage4Host> {
    let floor = Arc::new(Stage4Floor::load(&fixture.agent));
    Stage4Host::open(&fixture.agent, floor).unwrap()
}

fn write_json(path: &Path, value: &Value) {
    std::fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
}

fn full_settings(fixture: &Fixture) {
    write_json(
        &fixture.source.join("settings.json"),
        &json!({
            "font_size": 16.0,
            "terminal_font_size": 15.0,
            "ui_font_size": 12.0,
            "chat_font_size": 14.0,
            "theme": "light",
            "chat_width": "wide",
            "sidebar_width": 300.0,
            "show_hidden": false,
            "console_height": 180.0,
            "console_expanded": false,
            "editor": "zed",
            "scrollback_lines": 5000,
            "terminal_log_mirroring_enabled": true,
            "stt_enabled": false,
            "max_concurrent_local_tasks": 3,
            "chat": {"default_model": "opus", "last": {"model": "sonnet", "effort": "high"},
                     "future_chat_key": 7},
            "pr_watch": {"auto_tell": false},
            "future_top_level": {"kept": true},
        }),
    );
    write_json(
        &fixture.source.join("agent-guidelines.json"),
        &json!({"enabled": false, "off_repos": ["/x"]}),
    );
    write_json(
        &fixture.source.join("profiles.json"),
        &json!({"work": {"env": {"A": "1"}}}),
    );
    let mut focus = serde_json::Map::new();
    focus.insert(
        fixture.workspace.to_string_lossy().into_owned(),
        json!("all"),
    );
    focus.insert("/nowhere/else".into(), json!({"coordinator": "c-1"}));
    write_json(
        &fixture.source.join("overview-focus.json"),
        &Value::Object(focus),
    );
}

fn read(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
fn import_d_split() {
    let fixture = fixture();
    full_settings(&fixture);
    let host = host(&fixture);
    let receipt = host
        .activate_d(&source(&fixture), &catalog(&fixture))
        .unwrap();
    assert_eq!(receipt.state, ReceiptState::Active);
    assert!(receipt
        .notes
        .iter()
        .any(|note| note == "settings: settings.json"));

    let store = fixture.agent.join(STORE_DIR);
    let settings = read(&store.join(HOST_SETTINGS_FILE));
    // chat.last lands in group chat; the unknown nested key is kept aside.
    assert_eq!(
        settings["chat"]["last"],
        json!({"model": "sonnet", "effort": "high"})
    );
    assert_eq!(settings["chat"]["$extra"], json!({"future_chat_key": 7}));
    assert_eq!(
        settings["$extra"],
        json!({"future_top_level": {"kept": true}})
    );
    assert_eq!(settings["editor"], "zed");
    assert_eq!(settings["stt_enabled"], false);
    assert_eq!(
        settings["guidelines"],
        json!({"enabled": false, "off_repos": ["/x"]})
    );
    assert_eq!(settings["profiles"], json!({"work": {"env": {"A": "1"}}}));
    // No presentation key reaches host settings.
    for key in [
        "font_size",
        "terminal_font_size",
        "theme",
        "sidebar_width",
        "show_hidden",
    ] {
        assert!(
            settings.get(key).is_none(),
            "{key} leaked into host settings"
        );
    }
    // Presentation: legacy scalar and split fonts both kept as inputs, and
    // the focus pick resolved to the workspace UID.
    let part = read(&store.join(PRESENTATION_PART));
    assert_eq!(part["font_size"], 16.0);
    assert_eq!(part["terminal_font_size"], 15.0);
    assert_eq!(part["theme"], "light");
    assert_eq!(part["overview_focus"], json!({"ws-1": "all"}));
    let recovery = read(&store.join(super::import_d::FOCUS_RECOVERY));
    assert_eq!(recovery, json!({"/nowhere/else": {"coordinator": "c-1"}}));
    // Exact source bytes are kept, 0600.
    use std::os::unix::fs::PermissionsExt;
    let bytes = std::fs::read(fixture.source.join("settings.json")).unwrap();
    let copy = fixture
        .agent
        .join(super::import_d::SOURCES_DIR)
        .join(format!(
            "{}.json",
            crate::agentd::state_handoff::sha256_hex(&bytes)
        ));
    assert_eq!(std::fs::read(&copy).unwrap(), bytes);
    assert_eq!(
        std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // The floor names D.
    assert!(host.floor().is_active("d"));
}

#[test]
fn import_d_carries_over_the_newest_instance_config() {
    let fixture = fixture();
    let old = fixture.source.join("instance-1");
    let new = fixture.source.join("instance-2");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::create_dir_all(&new).unwrap();
    write_json(
        &old.join("config.json"),
        &json!({"chat": {"default_model": "old"}}),
    );
    std::thread::sleep(std::time::Duration::from_millis(20));
    write_json(
        &new.join("config.json"),
        &json!({"chat": {"default_model": "new"}, "workspaces": []}),
    );
    let host = host(&fixture);
    let receipt = host.activate_d(&source(&fixture), &[]).unwrap();
    assert!(receipt
        .notes
        .iter()
        .any(|note| note.contains("carried over") && note.contains("instance-2")));
    let settings = read(&fixture.agent.join(STORE_DIR).join(HOST_SETTINGS_FILE));
    assert_eq!(settings["chat"]["default_model"], "new");
    // Instance-only keys never become settings.
    assert!(settings.get("workspaces").is_none());
}

#[test]
fn malformed_settings_block_d_with_the_location() {
    let fixture = fixture();
    std::fs::write(fixture.source.join("settings.json"), b"{\n  \"editor\": ").unwrap();
    let host = host(&fixture);
    let error = host.activate_d(&source(&fixture), &[]).unwrap_err();
    assert!(error.to_string().contains("line 2"), "{error}");
    assert!(!fixture.agent.join(STORE_DIR).exists());
    assert!(receipt::load(
        &StateLock::acquire_named_in_existing_root(&fixture.agent, ".probe.lock").unwrap(),
        "d"
    )
    .unwrap()
    .is_none());
    // The desktop root is released again: nothing activated.
    assert!(
        StateLock::try_acquire(&fixture.source, state_lock::LOCK_FILE)
            .unwrap()
            .is_some()
    );
}

#[test]
fn import_d_second_run_noop() {
    let fixture = fixture();
    full_settings(&fixture);
    let first = host(&fixture)
        .activate_d(&source(&fixture), &catalog(&fixture))
        .unwrap();
    let store = fixture.agent.join(STORE_DIR);
    let before = std::fs::read(store.join(HOST_SETTINGS_FILE)).unwrap();
    // A later run never reads the historical files.
    use std::os::unix::fs::PermissionsExt;
    for name in ["settings.json", "profiles.json", "agent-guidelines.json"] {
        std::fs::set_permissions(
            fixture.source.join(name),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
    }
    let host = host(&fixture);
    host.resume(&source(&fixture)).unwrap();
    let second = host
        .activate_d(&source(&fixture), &catalog(&fixture))
        .unwrap();
    assert_eq!(first, second);
    assert_eq!(
        std::fs::read(store.join(HOST_SETTINGS_FILE)).unwrap(),
        before
    );
    for name in ["settings.json", "profiles.json", "agent-guidelines.json"] {
        std::fs::set_permissions(
            fixture.source.join(name),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
}

#[test]
fn a_different_source_is_refused_after_activation() {
    let fixture = fixture();
    host(&fixture).activate_d(&source(&fixture), &[]).unwrap();
    let other = fixture.agent.parent().unwrap().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let error = host(&fixture)
        .activate_d(
            &DesktopSource {
                root: other,
                identity: None,
            },
            &[],
        )
        .unwrap_err();
    assert!(error.to_string().contains("recorded for"), "{error}");
}

fn staged_then_crash(fixture: &Fixture, after_rename: bool) {
    // Run D to the staged receipt, then undo what came after it, as a
    // crash before (or right after) the rename leaves it.
    let host = host(fixture);
    let receipt = host
        .activate_d(&source(fixture), &catalog(fixture))
        .unwrap();
    drop(host);
    let lock = StateLock::acquire_named_in_existing_root(&fixture.agent, ".probe.lock").unwrap();
    let mut staged = receipt.clone();
    staged.state = ReceiptState::Staged;
    receipt::save(&lock, &staged).unwrap();
    std::fs::remove_file(fixture.agent.join(gitterm_core::stage4::FLOOR_FILE)).unwrap();
    if !after_rename {
        let staging = fixture
            .agent
            .join(STAGING_DIR)
            .join(format!("d-{}", receipt.id));
        std::fs::rename(fixture.agent.join(STORE_DIR), staging).unwrap();
    }
}

#[test]
fn import_d_interrupted() {
    for after_rename in [false, true] {
        let fixture = fixture();
        full_settings(&fixture);
        staged_then_crash(&fixture, after_rename);
        // Inactive: no floor, so a Stage 3 desktop is still admitted.
        let restarted = host(&fixture);
        assert!(!restarted.floor().is_active("d"));
        restarted.resume(&source(&fixture)).unwrap();
        assert!(restarted.host_settings().is_none());
        // A retry resumes from the receipt without re-reading the sources.
        std::fs::remove_file(fixture.source.join("settings.json")).unwrap();
        let receipt = restarted
            .activate_d(&source(&fixture), &catalog(&fixture))
            .unwrap();
        assert_eq!(receipt.state, ReceiptState::Active);
        assert!(restarted.floor().is_active("d"));
        let settings = read(&fixture.agent.join(STORE_DIR).join(HOST_SETTINGS_FILE));
        assert_eq!(settings["editor"], "zed", "after_rename = {after_rename}");
    }
}

#[test]
fn old_writers_fenced_desktop_lock() {
    let fixture = fixture();
    full_settings(&fixture);
    // A running Stage 3 desktop (or Iced) holds the desktop root: D waits.
    let desktop = StateLock::acquire(&fixture.source).unwrap();
    let host = host(&fixture);
    let error = host.activate_d(&source(&fixture), &[]).unwrap_err();
    assert_eq!(error.to_string(), DESKTOP_BUSY);
    assert!(!fixture.agent.join(STORE_DIR).exists());
    assert!(!host.floor().is_active("d"));
    drop(desktop);
    // Once it quits, D activates and the agent keeps the lock: a new Iced
    // or older desktop gets its busy-lock error, and the historical file is
    // unchanged.
    let before = std::fs::read(fixture.source.join("settings.json")).unwrap();
    host.activate_d(&source(&fixture), &[]).unwrap();
    assert!(
        StateLock::try_acquire(&fixture.source, state_lock::LOCK_FILE)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        std::fs::read(fixture.source.join("settings.json")).unwrap(),
        before
    );
    // A local desktop that does not name D is refused.
    let metadata = tonic::metadata::MetadataMap::new();
    assert_eq!(
        host.floor().check(&metadata).unwrap_err().code(),
        tonic::Code::FailedPrecondition
    );
}

#[test]
fn agent_reads_active_settings() {
    let fixture = fixture();
    full_settings(&fixture);
    let host = host(&fixture);
    host.activate_d(&source(&fixture), &[]).unwrap();
    // Editing the historical file changes no agent reader.
    write_json(
        &fixture.source.join("settings.json"),
        &json!({"editor": "vim", "chat": {"default_model": "haiku"},
                "task_worktree_root": "/elsewhere", "pr_watch": {"auto_tell": true}}),
    );
    write_json(
        &fixture.source.join("agent-guidelines.json"),
        &json!({"enabled": true}),
    );
    let task = crate::agentd::task_executor::read_settings(&fixture.source).unwrap();
    assert_eq!(task.editor, "zed");
    assert!(!task.pr_watch.auto_tell);
    match gitterm_core::desktop_store::read_settings(&fixture.source) {
        gitterm_core::desktop_store::LoadState::Valid(settings) => {
            assert_eq!(settings.chat.default_model, "opus")
        }
        _ => panic!("agent-held settings must be valid"),
    }
    assert_eq!(
        gitterm_core::task_host::saved_task_worktree_root(&fixture.source).unwrap(),
        fixture.source.join("worktrees")
    );
    assert!(!gitterm_core::guidelines::load_settings(&fixture.source).enabled);
}

#[test]
fn chat_last_host_level() {
    let fixture = fixture();
    write_json(
        &fixture.source.join("settings.json"),
        &json!({"chat": {"default_model": "opus", "remember_last": true}}),
    );
    let host = host(&fixture);
    host.activate_d(&source(&fixture), &[]).unwrap();
    let chat = |host: &Stage4Host| {
        host.host_settings()
            .unwrap()
            .snapshot()
            .settings
            .chat
            .clone()
    };
    // A desktop pick is what the next start on this host uses (phones read
    // the same view through desktop_store::read_settings).
    host.remember_chat_pick("pick-1", ChatPick::Model("sonnet".into()))
        .unwrap();
    let defaults = match gitterm_core::desktop_store::read_settings(&fixture.source) {
        gitterm_core::desktop_store::LoadState::Valid(settings) => settings.chat,
        _ => panic!("valid"),
    };
    assert_eq!(
        defaults.new_chat_selection().model,
        "sonnet",
        "a phone start after a desktop pick uses the pick"
    );
    // A defaults edit racing a pick keeps both.
    let revision = host
        .host_settings()
        .unwrap()
        .snapshot()
        .groups
        .iter()
        .find(|group| group.name == "chat")
        .unwrap()
        .revision;
    host.remember_chat_pick("pick-2", ChatPick::Effort(Some("high".into())))
        .unwrap();
    let stale = host.patch_settings(
        "edit-1",
        &[GroupPatch {
            group: "chat".into(),
            expected_revision: revision,
            value: json!({"default_model": "fable", "remember_last": true}),
        }],
    );
    let current = match stale {
        Err(super::store::PatchError::Conflict(groups)) => groups[0].clone(),
        other => panic!("a stale defaults edit must conflict, got {other:?}"),
    };
    let mut value = current.value.clone();
    value["default_model"] = json!("fable");
    host.patch_settings(
        "edit-1",
        &[GroupPatch {
            group: "chat".into(),
            expected_revision: current.revision,
            value,
        }],
    )
    .unwrap();
    let chat_now = chat(&host);
    assert_eq!(chat_now.default_model, "fable");
    assert_eq!(chat_now.last.as_ref().unwrap().model, "sonnet");
    assert_eq!(
        chat_now.last.as_ref().unwrap().effort.as_deref(),
        Some("high")
    );
    // With remember_last off, a new chat starts from the default.
    let current = host
        .host_settings()
        .unwrap()
        .snapshot()
        .groups
        .iter()
        .find(|group| group.name == "chat")
        .unwrap()
        .clone();
    let mut value = current.value.clone();
    value["remember_last"] = json!(false);
    host.patch_settings(
        "edit-2",
        &[GroupPatch {
            group: "chat".into(),
            expected_revision: current.revision,
            value,
        }],
    )
    .unwrap();
    assert_eq!(chat(&host).new_chat_selection().model, "fable");
}

#[test]
fn profiles_are_read_only_and_retries_return_the_receipt() {
    let fixture = fixture();
    full_settings(&fixture);
    let host = host(&fixture);
    host.activate_d(&source(&fixture), &[]).unwrap();
    let refused = host.patch_settings(
        "p-1",
        &[GroupPatch {
            group: "profiles".into(),
            expected_revision: 1,
            value: json!({}),
        }],
    );
    assert!(matches!(refused, Err(super::store::PatchError::Invalid(_))));
    let patch = GroupPatch {
        group: "editor".into(),
        expected_revision: 1,
        value: json!("vim"),
    };
    let first = host
        .patch_settings("e-1", std::slice::from_ref(&patch))
        .unwrap();
    // The same request again (a lost reply) returns the original receipt.
    assert_eq!(host.patch_settings("e-1", &[patch]).unwrap(), first);
    // A value the typed readers cannot decode is refused before writing.
    let bad = host.patch_settings(
        "e-2",
        &[GroupPatch {
            group: "scrollback_lines".into(),
            expected_revision: 1,
            value: json!("lots"),
        }],
    );
    assert!(matches!(bad, Err(super::store::PatchError::Invalid(_))));
}

#[test]
fn only_a_fenced_root_exempts_the_agent_from_the_legacy_writer_scan() {
    let fixture = fixture();
    full_settings(&fixture);
    assert!(!crate::agentd::state_handoff::agent_fences(&fixture.source));
    let host = host(&fixture);
    host.activate_d(&source(&fixture), &[]).unwrap();
    assert!(crate::agentd::state_handoff::agent_fences(&fixture.source));
    drop(host);
    assert!(!crate::agentd::state_handoff::agent_fences(&fixture.source));
}

/// Review fix 7: a crash between raising the floor and saving the active
/// receipt is finished on the next start, never left on historical files.
#[test]
fn staged_d_with_a_raised_floor_finishes_on_resume() {
    let fixture = fixture();
    full_settings(&fixture);
    let first = host(&fixture);
    let receipt = first
        .activate_d(&source(&fixture), &catalog(&fixture))
        .unwrap();
    drop(first);
    let lock = StateLock::acquire_named_in_existing_root(&fixture.agent, ".probe.lock").unwrap();
    let mut staged = receipt.clone();
    staged.state = ReceiptState::Staged;
    receipt::save(&lock, &staged).unwrap();
    let restarted = host(&fixture);
    assert!(restarted.floor().is_active("d"));
    restarted.resume(&source(&fixture)).unwrap();
    assert!(restarted.host_settings().is_some());
    assert_eq!(
        receipt::load(&lock, "d").unwrap().unwrap().state,
        ReceiptState::Active
    );
}

/// Review fix 6: an unreadable host settings file falls back to the last
/// one that opened; without one the error names the recovery command.
#[test]
fn unreadable_host_settings_fall_back_to_the_last_good_copy() {
    let fixture = fixture();
    full_settings(&fixture);
    let first = host(&fixture);
    first
        .activate_d(&source(&fixture), &catalog(&fixture))
        .unwrap();
    drop(first);
    let store = fixture.agent.join(STORE_DIR);
    assert!(store.join(super::host::LAST_GOOD_FILE).exists());
    std::fs::write(store.join(HOST_SETTINGS_FILE), b"{").unwrap();
    let restarted = host(&fixture);
    restarted.resume(&source(&fixture)).unwrap();
    assert_eq!(
        restarted
            .host_settings()
            .unwrap()
            .snapshot()
            .settings
            .editor,
        "zed"
    );
    assert!(std::fs::read_dir(&store)
        .unwrap()
        .flatten()
        .any(|entry| entry
            .file_name()
            .to_string_lossy()
            .starts_with("host-settings.unreadable-")));
    drop(restarted);
    std::fs::remove_file(store.join(super::host::LAST_GOOD_FILE)).unwrap();
    std::fs::write(store.join(HOST_SETTINGS_FILE), b"{").unwrap();
    let error = host(&fixture).resume(&source(&fixture)).unwrap_err();
    assert!(error.to_string().contains("--repair"), "{error}");
}

/// Review fix 6: `state-activate --repair` rebuilds a missing D store from
/// the desktop root, setting the broken state aside.
#[test]
fn repair_rebuilds_a_missing_d_store() {
    let fixture = fixture();
    full_settings(&fixture);
    let first = host(&fixture);
    first
        .activate_d(&source(&fixture), &catalog(&fixture))
        .unwrap();
    drop(first);
    std::fs::remove_dir_all(fixture.agent.join(STORE_DIR)).unwrap();
    assert!(host(&fixture).resume(&source(&fixture)).is_err());
    let message = super::cli::repair(&fixture.agent, None).unwrap();
    assert!(message.contains("active"), "{message}");
    let restarted = host(&fixture);
    restarted.resume(&source(&fixture)).unwrap();
    assert!(restarted.host_settings().is_some());
    drop(restarted);
    // A lost receipt needs the desktop root named.
    std::fs::remove_file(super::receipt::receipt_path(&fixture.agent, "d")).unwrap();
    std::fs::remove_dir_all(fixture.agent.join(STORE_DIR)).unwrap();
    let error = super::cli::repair(&fixture.agent, None).unwrap_err();
    assert!(error.contains("--desktop-root"), "{error}");
    super::cli::repair(&fixture.agent, Some(&fixture.source)).unwrap();
    // A running agent (holding the writer lock) is not repaired under it.
    let running = host(&fixture);
    assert!(super::cli::repair(&fixture.agent, None)
        .unwrap_err()
        .contains("stop the agent"));
    drop(running);
}

/// Review fix 7: without a catalog snapshot, starting is fatal once any
/// handoff is active, and harmless before.
#[test]
fn resume_source_needs_the_catalog_once_a_handoff_is_active() {
    let missing = || Err("inactive".to_owned());
    assert!(
        super::host::resume_source(&Stage4Floor::with_active(&[]), missing())
            .unwrap()
            .is_none()
    );
    assert!(super::host::resume_source(&Stage4Floor::with_active(&["d"]), missing()).is_err());
}
