//! Historical `workspaces.json` shapes the Iced desktop wrote, pinned as byte
//! goldens (stage 2(c)). The goldens under
//! `tests/fixtures/core/persistence/iced-saved/` are Iced DTO output, proven
//! against the Iced writer before it was deleted. Core is now the only
//! decoder and writer, so it must keep reading and re-saving them unchanged.
use gitterm_core::desktop_store::{DesktopStore, LoadState};
use gitterm_core::park::{self, Key};
use gitterm_core::settings::DesktopSettings;
use gitterm_core::workspace_config::{
    BottomTerminalConfig, DesktopSessionEdit, ParkedInfo, WorkspaceConfig, WorkspaceTabConfig,
    WorkspaceTarget, WorkspacesFile,
};
use gitterm_core::workspace_settings::{Edit, EnvEdit};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

mod support {
    pub mod ordered_json;
}
use support::ordered_json::assert_same_json;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

fn read_fixture(name: &str) -> Vec<u8> {
    std::fs::read(fixtures().join(name)).unwrap_or_else(|e| panic!("read {name}: {e}"))
}

fn golden(name: &str) -> Vec<u8> {
    read_fixture(&format!("core/persistence/iced-saved/{name}"))
}

/// Same bytes as the Iced golden, apart from `HashMap` entry order.
fn assert_golden(actual: &[u8], name: &str) {
    let expected = golden(name);
    assert_eq!(actual.len(), expected.len(), "{name}: length");
    assert_same_json(actual, &expected, name);
}

fn core_file(store: &DesktopStore) -> WorkspacesFile {
    match store.snapshot().wait().unwrap().workspaces.loaded {
        LoadState::Valid(file) => file,
        other => panic!("expected valid: {other:?}"),
    }
}

/// An owner over a temporary root holding Iced's complete document and
/// Iced's settings bytes.
fn complete_root() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("workspaces.json"),
        golden("complete.pretty.json"),
    )
    .unwrap();
    std::fs::write(
        temp.path().join("settings.json"),
        read_fixture("stage45/settings/full.json"),
    )
    .unwrap();
    temp
}

#[test]
fn named_work_workspace_bytes_and_roots_are_pinned() {
    let old =
        r#"{"name":"Cloud migration","abbrev":"CL","dir":"/work/cloud","color":"blue","tabs":[]}"#;
    let mut cfg: WorkspaceConfig = serde_json::from_str(old).unwrap();
    let baseline = serde_json::to_string(&cfg).unwrap();
    assert_eq!(
        baseline,
        r#"{"collapsed_issue_groups":["done"],"name":"Cloud migration","abbrev":"CL","dir":"/work/cloud","color":"blue","tabs":[],"run_command":null,"bottom_terminals":[],"active":true}"#
    );
    let file: WorkspacesFile =
        serde_json::from_str(&format!(r#"{{"workspaces":[{old}],"active_workspace":0}}"#)).unwrap();
    let file_bytes = serde_json::to_string(&file).unwrap();
    assert_eq!(
        file_bytes,
        format!(r#"{{"workspaces":[{baseline}],"active_workspace":0,"remote_sessions":[]}}"#)
    );
    let file_back: WorkspacesFile = serde_json::from_str(&file_bytes).unwrap();
    assert_eq!(serde_json::to_string(&file_back).unwrap(), file_bytes);
    for active in [false, true] {
        for done_at in [None, Some("invalid but present".to_string())] {
            cfg.active = active;
            cfg.done_at = done_at;
            assert_eq!(cfg.is_parked(), !cfg.active && cfg.done_at.is_none());
        }
    }
    cfg.done_at = None;
    for home in [None, Some(String::new()), Some("/repo/api".into())] {
        cfg.home = home;
        assert_eq!(cfg.home_dir(), cfg.home.as_deref().unwrap_or(&cfg.dir));
    }
    cfg.home = Some("/repo/api".into());
    cfg.repos = vec!["/repo/api".into()];
    cfg.chats = vec!["root-chat".into()];
    cfg.decisions_repo = Some("/repo/api".into());
    cfg.active = false;
    assert!(cfg.is_parked());
    cfg.done_at = Some("2026-11-01T00:00:00Z".into());
    assert!(!cfg.is_parked());
    assert_eq!(cfg.home_dir(), "/repo/api");
    let bytes = serde_json::to_vec(&cfg).unwrap();
    let back: WorkspaceConfig = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(serde_json::to_vec(&back).unwrap(), bytes);
    assert!(!String::from_utf8(bytes)
        .unwrap()
        .contains("claims_new_chats"));
}

#[test]
fn old_and_new_files_save_with_iced_bytes() {
    for (input, saved) in [
        ("core/persistence/old.workspaces.json", "old.compact.json"),
        ("core/persistence/new.workspaces.json", "new.compact.json"),
    ] {
        let core: WorkspacesFile = serde_json::from_slice(&read_fixture(input)).unwrap();
        assert_golden(&serde_json::to_vec(&core).unwrap(), saved);
        // Iced's own output reads back and saves unchanged.
        let again: WorkspacesFile = serde_json::from_slice(&golden(saved)).unwrap();
        assert_golden(&serde_json::to_vec(&again).unwrap(), saved);
    }
    let input = String::from_utf8(read_fixture("stage45/sessions/workspaces.saved.json")).unwrap();
    let input = input.trim();
    let core: Vec<WorkspaceConfig> = serde_json::from_str(input).unwrap();
    assert_eq!(serde_json::to_string(&core).unwrap(), input);
}

#[test]
fn park_helpers_keep_iced_bytes() {
    let fixture = r#"{"name":"Old Iced work","abbrev":"OI","dir":"/fixture/work","color":"blue","tabs":[{"dir":"/fixture/repo","session_uid":"caller","startup_command":"echo preserved"}],"chats":["chat"],"env":{"KEEP":"value"}}"#;
    let config: WorkspaceConfig = serde_json::from_str(fixture).unwrap();
    let key = Key {
        name: config.name.clone(),
        dir: config.dir.clone(),
    };
    let info = ParkedInfo {
        note: "keep this note".into(),
        parked_at: "2026-11-27T00:00:00Z".into(),
    };
    let mut configs = vec![park::parked_config(config, info)];
    assert_golden(
        &serde_json::to_vec(&configs[0]).unwrap(),
        "park.parked.json",
    );
    assert!(park::finish_parked(&mut configs, &key, "done-stamp".into()));
    assert_golden(&serde_json::to_vec(&configs[0]).unwrap(), "park.done.json");
    assert!(park::reopen_done(&mut configs, &key));
    assert_golden(
        &serde_json::to_vec(&configs[0]).unwrap(),
        "park.reopened.json",
    );
}

#[test]
fn legacy_remote_env_edits_save_iced_runtime_bytes() {
    let root = tempfile::tempdir().unwrap();
    let input = json!({"active_workspace":0,"workspaces":[{
        "name":"Remote fixture","workspace_uid":"fixture-remote","abbrev":"RF","color":"blue","dir":root.path().join("stand-in"),"tabs":[],
        "remote_session":{"label":"fixture","host_name":"fixture.invalid","ssh_target":"fixture.invalid",
            "identity_file":"","session_name":"fixture","remote_dir":"/fixture"},
        "env":{"KEY":"old"},"env_overrides":{"KEY":"old"}
    }]});
    let initial: WorkspacesFile = serde_json::from_value(input.clone()).unwrap();
    let target = WorkspaceTarget::of(&initial.workspaces[0]);
    std::fs::write(root.path().join("workspaces.json"), input.to_string()).unwrap();
    let store = DesktopStore::open(root.path()).unwrap();
    let root_text = root.path().display().to_string();
    for (value, saved) in [
        (Some("new"), "remote-env.set.pretty.json"),
        (None, "remote-env.removed.pretty.json"),
    ] {
        store
            .edit_workspace_settings(
                target.clone(),
                Edit::Env(EnvEdit::Set {
                    key: "KEY".into(),
                    value: value.map(str::to_owned),
                }),
            )
            .wait()
            .unwrap();
        let bytes = std::fs::read_to_string(root.path().join("workspaces.json")).unwrap();
        assert_golden(bytes.replace(&root_text, "@ROOT@").as_bytes(), saved);
    }
}

#[test]
fn complete_dtos_keep_iced_field_order_and_omission_rules() {
    let core: WorkspacesFile = serde_json::from_slice(&golden("complete.pretty.json")).unwrap();
    assert_golden(
        &serde_json::to_vec_pretty(&core).unwrap(),
        "complete.pretty.json",
    );
}

#[test]
fn no_edit_saves_are_byte_identical_including_multikey_environment_maps() {
    let temp = complete_root();
    let owner = DesktopStore::open(temp.path()).unwrap();
    owner.save_workspaces().wait().unwrap();
    owner.save_settings().wait().unwrap();
    owner.drain().wait().unwrap();
    assert_eq!(
        std::fs::read(temp.path().join("workspaces.json")).unwrap(),
        golden("complete.pretty.json")
    );
    assert_eq!(
        std::fs::read(temp.path().join("settings.json")).unwrap(),
        read_fixture("stage45/settings/full.json")
    );
}

#[test]
fn edits_preserve_the_full_iced_document() {
    let temp = complete_root();
    let mut expected: Value = serde_json::from_slice(&golden("complete.pretty.json")).unwrap();
    expected["workspaces"][2]["parked"]["note"] = json!("Edited parked note");
    expected["workspaces"][0]["tabs"][1]["session_uid"] = json!("edited-session");
    let mut expected_settings: Value =
        serde_json::from_slice(&read_fixture("stage45/settings/full.json")).unwrap();
    expected_settings["theme"] = json!("dark");
    let owner = DesktopStore::open(temp.path()).unwrap();
    owner
        .edit_workspaces(|file| {
            file.workspaces[2].parked.as_mut().unwrap().note = "Edited parked note".into();
            file.workspaces[0].tabs[1].session_uid = Some("edited-session".into());
        })
        .wait()
        .unwrap();
    owner
        .edit_settings(|file| file.theme = "dark".into())
        .wait()
        .unwrap();
    owner.drain().wait().unwrap();
    drop(owner);
    let saved: Value =
        serde_json::from_slice(&std::fs::read(temp.path().join("workspaces.json")).unwrap())
            .unwrap();
    assert_eq!(saved, expected);
    assert_eq!(saved["workspaces"].as_array().unwrap().len(), 7);
    assert_eq!(saved["active_workspace"], 1);
    let settings: Value =
        serde_json::from_slice(&std::fs::read(temp.path().join("settings.json")).unwrap()).unwrap();
    assert_eq!(settings, expected_settings);
    let owner = DesktopStore::open(temp.path()).unwrap();
    assert_eq!(serde_json::to_value(core_file(&owner)).unwrap(), expected);
}

#[test]
fn normalization_is_explicit_and_matches_iced_without_filtering_or_reordering() {
    let temp = complete_root();
    let owner = DesktopStore::open(temp.path()).unwrap();
    let raw = core_file(&owner);
    assert!(raw.workspaces[2].home.is_none());
    let mut normalized = raw.clone();
    normalized.normalize_repos();
    assert_golden(
        &serde_json::to_vec_pretty(&normalized).unwrap(),
        "complete.normalized.pretty.json",
    );
    assert_eq!(raw.active_workspace, normalized.active_workspace);
    assert_eq!(
        raw.workspaces.iter().map(|w| &w.name).collect::<Vec<_>>(),
        normalized
            .workspaces
            .iter()
            .map(|w| &w.name)
            .collect::<Vec<_>>()
    );
    assert!(normalized
        .repos
        .iter()
        .all(|r| r.bottom_terminals.is_empty()));
    assert_eq!(normalized.workspaces[0].bottom_terminals.len(), 2);
    // Loading is raw; a caller normalizes explicitly inside its mutation.
    owner
        .edit_workspaces(|file| file.normalize_repos())
        .wait()
        .unwrap();
    assert_golden(
        &serde_json::to_vec_pretty(&core_file(&owner)).unwrap(),
        "complete.normalized.pretty.json",
    );
}

#[test]
fn unknown_fields_survive_live_mutation_at_every_level() {
    let temp = tempfile::tempdir().unwrap();
    let mut value: Value = serde_json::from_slice(&golden("complete.pretty.json")).unwrap();
    value["future_top"] = json!("unknown");
    value["workspaces"][2]["future_workspace"] = json!(true);
    value["workspaces"][0]["tabs"][0]["future_tab"] = json!(42);
    std::fs::write(
        temp.path().join("workspaces.json"),
        serde_json::to_vec_pretty(&value).unwrap(),
    )
    .unwrap();
    let owner = DesktopStore::open(temp.path()).unwrap();
    owner.edit_workspaces(|_| {}).wait().unwrap();
    let saved: Value =
        serde_json::from_slice(&std::fs::read(temp.path().join("workspaces.json")).unwrap())
            .unwrap();
    // Iced kept workspace and tab fields (shared core types) and dropped its
    // own top-level unknowns; a core save keeps those too.
    let expected: Value = serde_json::from_slice(&golden("complete.unknown.json")).unwrap();
    assert_eq!(saved, expected);

    // Bottom-terminal and repo entries keep unknown fields as well.
    let mut value = saved;
    value["workspaces"][0]["bottom_terminals"][0]["future_bottom"] = json!("kept");
    value["repos"][0]["future_repo"] = json!([1]);
    std::fs::write(
        temp.path().join("workspaces.json"),
        serde_json::to_vec_pretty(&value).unwrap(),
    )
    .unwrap();
    drop(owner);
    let owner = DesktopStore::open(temp.path()).unwrap();
    owner.edit_workspaces(|_| {}).wait().unwrap();
    let saved: Value =
        serde_json::from_slice(&std::fs::read(temp.path().join("workspaces.json")).unwrap())
            .unwrap();
    assert_eq!(saved, value);
}

#[test]
fn worktree_root_omission_is_relative_to_the_explicit_owner_root() {
    let temp = tempfile::tempdir().unwrap();
    let owner = DesktopStore::open(temp.path()).unwrap();
    let default = owner.root().join("worktrees");
    owner
        .edit_settings(move |file| file.task_worktree_root.0 = Some(default))
        .wait()
        .unwrap();
    let path = temp.path().join("settings.json");
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(saved.get("task_worktree_root").is_none());
    owner
        .edit_settings(|file| file.task_worktree_root.0 = Some("/fixture/custom-worktrees".into()))
        .wait()
        .unwrap();
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["task_worktree_root"], "/fixture/custom-worktrees");
    for input in [r#"{"task_worktree_root":null}"#, r#"{"stt_enabled":null}"#] {
        assert!(serde_json::from_str::<DesktopSettings>(input).is_err());
    }
}

#[test]
fn tru274_live_local_sessions_and_selection_save_iced_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("workspaces.json");
    std::fs::write(&path, golden("tru274.initial.pretty.json")).unwrap();
    let initial: WorkspacesFile =
        serde_json::from_slice(&golden("tru274.initial.pretty.json")).unwrap();
    let store = DesktopStore::open(temp.path()).unwrap();
    let target = WorkspaceTarget::of(&initial.workspaces[0]);
    let tab = WorkspaceTabConfig::from_terminal(
        Path::new("/fixture/first/sub"),
        Path::new("/fixture/first/sub"),
        Some("placeholder-cli --example"),
        &gitterm_core::session::Target {
            tab_id: 9,
            session_uid: "new-terminal".into(),
            task_id: None,
            task_session_id: None,
        },
        Some("placeholder-chat".into()),
        false,
    );
    store
        .try_edit_workspaces(move |file| {
            file.edit_desktop_sessions(&target, DesktopSessionEdit::OpenTabs(vec![tab]))
        })
        .wait()
        .unwrap();
    assert_golden(&std::fs::read(&path).unwrap(), "tru274.tabs.pretty.json");
    let target = WorkspaceTarget::of(&initial.workspaces[0]);
    store
        .try_edit_workspaces(move |file| {
            file.edit_desktop_sessions(
                &target,
                DesktopSessionEdit::OpenBottom {
                    terminal: BottomTerminalConfig {
                        extra: Default::default(),
                        dir: "/fixture/first".into(),
                    },
                    initial_tabs: vec![],
                },
            )
        })
        .wait()
        .unwrap();
    assert_golden(&std::fs::read(&path).unwrap(), "tru274.bottom.pretty.json");
    let target = WorkspaceTarget::of(&initial.workspaces[1]);
    store
        .try_edit_workspaces(move |file| {
            file.edit_desktop_sessions(&target, DesktopSessionEdit::Select(Some(0)))
        })
        .wait()
        .unwrap();
    assert_golden(&std::fs::read(&path).unwrap(), "tru274.select.pretty.json");
}
