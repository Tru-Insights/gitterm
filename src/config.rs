use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const APP_NAME: &str = "GitTerm V6";
pub const WINDOW_TITLE: &str = "GitTerm V6 Development";
#[cfg(test)]
pub use gitterm_core::config_paths::default_config_dir;
pub use gitterm_core::config_paths::{resolve_dir_override, CONFIG_DIR_ENV};
pub const INSTANCE_ID_ENV: &str = "GITTERM_V6_INSTANCE_ID";

/// The V5 runtime's config dir and its override variable. V6 only reads
/// them, once, to import V5 state on first launch (see `config_import`).
pub const V5_CONFIG_DIR_NAME: &str = "gitterm-v5";
pub const V5_CONFIG_DIR_ENV: &str = "GITTERM_V5_CONFIG_DIR";

// Global instance ID for this process
static INSTANCE_ID: OnceLock<String> = OnceLock::new();

// Config directory override, read once from GITTERM_V6_CONFIG_DIR
static CONFIG_DIR_OVERRIDE: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Get or generate the unique instance ID for this GitTerm process
pub fn instance_id() -> &'static str {
    INSTANCE_ID.get_or_init(|| {
        // Allow override via environment variable for testing
        std::env::var(INSTANCE_ID_ENV).unwrap_or_else(|_| std::process::id().to_string())
    })
}

/// The config directory override from GITTERM_V6_CONFIG_DIR, if set.
/// Dev/test instances set this so they can never read or write the
/// real ~/.config/gitterm-v6/* state of a running V6 instance.
pub fn config_dir_override() -> Option<&'static PathBuf> {
    CONFIG_DIR_OVERRIDE
        .get_or_init(|| resolve_config_dir_override(std::env::var_os(CONFIG_DIR_ENV)))
        .as_ref()
}

fn resolve_config_dir_override(raw: Option<std::ffi::OsString>) -> Option<PathBuf> {
    resolve_dir_override(CONFIG_DIR_ENV, raw)
}

/// Get the shared (non-instance-specific) config directory
pub fn global_config_dir() -> PathBuf {
    gitterm_core::config_paths::desktop_config_dir()
        .expect("resolve desktop state root at startup")
        .to_path_buf()
}

/// Get the base config directory for this instance
pub fn instance_config_dir() -> PathBuf {
    global_config_dir().join(format!("instance-{}", instance_id()))
}

/// The gh account each GitHub owner's repos run as (TRU-173), in the shared
/// config dir, not the per-instance `config.json`, so it survives restarts:
///
/// ```json
/// { "acme": "acme-dev", "acme-labs": "dev-personal" }
/// ```
///
/// The PR watch reads and the overview's Approve and Merge run with
/// `GH_TOKEN="$(gh auth token --user <user>)"` for that command only. An
/// owner with no entry uses gh's active account.
pub const GITHUB_ACCOUNTS_FILE: &str = "github-accounts.json";

pub fn load_github_accounts() -> BTreeMap<String, String> {
    load_github_accounts_from(&global_config_dir())
}

fn load_github_accounts_from(dir: &Path) -> BTreeMap<String, String> {
    let path = dir.join(GITHUB_ACCOUNTS_FILE);
    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return BTreeMap::new(),
        Err(error) => {
            eprintln!("[config] cannot read {}: {error}", path.display());
            return BTreeMap::new();
        }
    };
    serde_json::from_str(&contents).unwrap_or_else(|error| {
        eprintln!("[config] ignoring {}: {error}", path.display());
        BTreeMap::new()
    })
}

/// Print instance info on startup
pub fn print_instance_info() {
    eprintln!("{APP_NAME} instance: {}", instance_id());
    eprintln!("Config directory: {}", instance_config_dir().display());
    eprintln!("Settings: {}", Config::settings_path().display());
    if let Some(dir) = config_dir_override() {
        eprintln!("Config dir override ({CONFIG_DIR_ENV}): {}", dir.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_setting_defaults_and_round_trips() {
        let old = Config::default();
        let mut value = serde_json::to_value(&old).unwrap();
        value.as_object_mut().unwrap().remove("editor");
        let loaded: Config = serde_json::from_value(value).unwrap();
        assert_eq!(loaded.editor, "vscode");

        let mut configured = loaded;
        configured.editor = "cursor".into();
        let saved = serde_json::to_string(&configured).unwrap();
        let round_trip: Config = serde_json::from_str(&saved).unwrap();
        assert_eq!(round_trip.editor, "cursor");
    }

    #[test]
    fn github_accounts_file_parses_and_tolerates_absence() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_github_accounts_from(dir.path()).is_empty());
        std::fs::write(
            dir.path().join(GITHUB_ACCOUNTS_FILE),
            r#"{"acme":"acme-dev","acme-labs":"dev-personal"}"#,
        )
        .unwrap();
        let accounts = load_github_accounts_from(dir.path());
        assert_eq!(accounts.get("acme").map(String::as_str), Some("acme-dev"));
        assert_eq!(accounts.len(), 2);
        std::fs::write(dir.path().join(GITHUB_ACCOUNTS_FILE), "not json").unwrap();
        assert!(load_github_accounts_from(dir.path()).is_empty());
    }

    #[test]
    fn collapsed_issue_groups_default_per_workspace_and_survive_config_reload() {
        use gitterm::issue_titles::IssueGroup;
        let old = r#"{
            "name":"first", "abbrev":"F", "dir":"/tmp/first", "color":"blue", "tabs":[]
        }"#;
        let first: WorkspaceConfig = serde_json::from_str(old).unwrap();
        assert_eq!(first.collapsed_issue_groups, [IssueGroup::Done]);
        for group in [
            IssueGroup::InProgress,
            IssueGroup::InDevForTesting,
            IssueGroup::Backlog,
        ] {
            assert!(!first.collapsed_issue_groups.contains(&group));
        }
        let mut second = first.clone();
        second.name = "second".into();
        second.dir = "/tmp/second".into();
        let mut file: WorkspacesFile = serde_json::from_str(&format!(
            r#"{{"workspaces":[{old}], "active_workspace":0}}"#
        ))
        .unwrap();
        file.workspaces.push(second);
        // Collapse active work and expand Done in only the first workspace.
        file.workspaces[0].collapsed_issue_groups = vec![IssueGroup::InProgress];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspaces.json");
        std::fs::write(&path, serde_json::to_vec_pretty(&file).unwrap()).unwrap();
        let reloaded: WorkspacesFile =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(
            reloaded.workspaces[0].collapsed_issue_groups,
            [IssueGroup::InProgress]
        );
        assert_eq!(
            reloaded.workspaces[1].collapsed_issue_groups,
            [IssueGroup::Done]
        );
        // An explicitly empty list means all open, including Done.
        file.workspaces[0].collapsed_issue_groups.clear();
        let reloaded: WorkspacesFile =
            serde_json::from_str(&serde_json::to_string(&file).unwrap()).unwrap();
        assert!(reloaded.workspaces[0].collapsed_issue_groups.is_empty());
    }

    #[test]
    fn decisions_repo_is_additive_and_round_trips() {
        // An entry from before TRU-191 loads with none and writes no key.
        let old = r#"{
            "name": "example-work",
            "abbrev": "EW",
            "dir": "/tmp/work/example-work",
            "color": "blue",
            "tabs": [],
            "chats": ["s1"]
        }"#;
        let cfg: WorkspaceConfig = serde_json::from_str(old).unwrap();
        assert_eq!(cfg.decisions_repo, None);
        assert!(serde_json::to_value(&cfg)
            .unwrap()
            .get("decisions_repo")
            .is_none());
        let mut set = cfg.clone();
        set.decisions_repo = Some("/tmp/code/team-decisions".to_string());
        let back: WorkspaceConfig =
            serde_json::from_str(&serde_json::to_string(&set).unwrap()).unwrap();
        assert_eq!(
            back.decisions_repo.as_deref(),
            Some("/tmp/code/team-decisions")
        );
        // A whole workspaces.json from before it loads too.
        let file: WorkspacesFile = serde_json::from_str(&format!(
            r#"{{"workspaces": [{old}], "active_workspace": 0}}"#
        ))
        .unwrap();
        assert_eq!(file.workspaces[0].decisions_repo, None);
    }

    #[test]
    fn workspace_config_loads_old_entries_and_round_trips_parking() {
        // A workspace closed before parking existed: `active:false`, no
        // `parked` or `done_at`. It loads unchanged and lists as parked.
        let old = r#"{
            "name": "acme-portal",
            "abbrev": "AP",
            "dir": "/tmp/acme/portal",
            "color": "blue",
            "tabs": [],
            "active": false
        }"#;
        let cfg: WorkspaceConfig = serde_json::from_str(old).unwrap();
        assert!(!cfg.active);
        assert_eq!(cfg.parked, None);
        assert_eq!(cfg.done_at, None);
        assert!(cfg.is_parked());
        // Writing it back adds no new keys.
        let written = serde_json::to_value(&cfg).unwrap();
        assert!(written.get("parked").is_none());
        assert!(written.get("done_at").is_none());
        // Guidelines are on unless the workspace switched them off (TRU-174).
        assert!(!cfg.guidelines_off);
        assert!(written.get("guidelines_off").is_none());
        let off: WorkspaceConfig = serde_json::from_str(&old.replace(
            r#""active": false"#,
            r#""active": false, "guidelines_off": true"#,
        ))
        .unwrap();
        assert!(off.guidelines_off);
        assert_eq!(
            serde_json::to_value(&off).unwrap()["guidelines_off"],
            serde_json::json!(true)
        );
        // Claude in Chrome is off unless the workspace switched it on
        // (TRU-181); off writes nothing.
        assert!(!cfg.claude_in_chrome);
        assert!(written.get("claude_in_chrome").is_none());
        let chrome: WorkspaceConfig = serde_json::from_str(&old.replace(
            r#""active": false"#,
            r#""active": false, "claude_in_chrome": true"#,
        ))
        .unwrap();
        assert!(chrome.claude_in_chrome);
        let json = serde_json::to_string(&chrome).unwrap();
        let back: WorkspaceConfig = serde_json::from_str(&json).unwrap();
        assert!(back.claude_in_chrome);
        assert_eq!(
            serde_json::to_value(&back).unwrap()["claude_in_chrome"],
            serde_json::json!(true)
        );

        // An open workspace is never on the Parked list.
        let open: WorkspaceConfig =
            serde_json::from_str(&old.replace(r#""active": false"#, r#""active": true"#)).unwrap();
        assert!(!open.is_parked());

        // Parked with a note, then done: both fields survive a round trip.
        let mut parked = cfg.clone();
        parked.parked = Some(ParkedInfo {
            note: "Waiting on PRJ-101 review".to_string(),
            parked_at: "2026-10-30T09:00:00+00:00".to_string(),
        });
        let json = serde_json::to_string(&parked).unwrap();
        let back: WorkspaceConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.parked, parked.parked);
        assert!(back.is_parked());
        parked.done_at = Some("2026-10-31T09:00:00+00:00".to_string());
        let back: WorkspaceConfig =
            serde_json::from_str(&serde_json::to_string(&parked).unwrap()).unwrap();
        assert_eq!(back.done_at.as_deref(), Some("2026-10-31T09:00:00+00:00"));
        assert!(!back.is_parked());

        // A note-less parked entry (hand-edited) still loads.
        let bare: ParkedInfo =
            serde_json::from_str(r#"{"parked_at":"2026-10-30T09:00:00+00:00"}"#).unwrap();
        assert_eq!(bare.note, "");
    }

    /// Writes `instance-<id>/config.json` under `dir` with `contents`,
    /// modified `age_secs` seconds ago.
    fn write_instance_config(dir: &Path, id: &str, contents: &str, age_secs: u64) {
        let instance = dir.join(format!("instance-{id}"));
        std::fs::create_dir_all(&instance).unwrap();
        let path = instance.join(INSTANCE_CONFIG_FILE);
        std::fs::write(&path, contents).unwrap();
        let modified = std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    #[test]
    fn chat_font_defaults_clamps_and_round_trips_through_settings() {
        assert_eq!(Config::default().chat_font_size, 15.0);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(SETTINGS_FILE), r#"{"ui_font_size":13}"#).unwrap();
        assert_eq!(load_settings_from(dir.path()).config.chat_font_size, 15.0);
        for (size, expected) in [
            (15.0, 15.0),
            (11.0, 11.0),
            (22.0, 22.0),
            (1.0, 11.0),
            (99.0, 22.0),
        ] {
            let config = Config {
                chat_font_size: size,
                ..Config::default()
            };
            save_settings_to(dir.path(), &config).unwrap();
            let loaded = load_settings_from(dir.path());
            assert_eq!(loaded.refused, None);
            assert_eq!(loaded.config.chat_font_size, expected);
            save_settings_to(dir.path(), &loaded.config).unwrap();
            let raw: serde_json::Value =
                serde_json::from_slice(&std::fs::read(dir.path().join(SETTINGS_FILE)).unwrap())
                    .unwrap();
            assert_eq!(raw["chat_font_size"], expected);
        }
    }

    #[test]
    fn chat_width_defaults_and_round_trips_through_settings() {
        assert_eq!(Config::default().chat_width, ChatWidth::Medium);
        let legacy: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy.chat_width, ChatWidth::Medium);
        let dir = tempfile::tempdir().unwrap();
        for chat_width in ChatWidth::ALL {
            let config = Config {
                chat_width,
                ..Config::default()
            };
            save_settings_to(dir.path(), &config).unwrap();
            let loaded = load_settings_from(dir.path());
            assert_eq!(loaded.refused, None);
            assert_eq!(loaded.config.chat_width, chat_width);
            let raw: serde_json::Value =
                serde_json::from_slice(&std::fs::read(dir.path().join(SETTINGS_FILE)).unwrap())
                    .unwrap();
            assert_eq!(raw["chat_width"], chat_width.as_str());
        }
    }

    #[test]
    fn settings_round_trip_through_the_shared_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config {
            theme: "light".into(),
            terminal_font_size: 16.0,
            ..Config::default()
        };
        config.chat.default_model = "sonnet".into();
        config.chat.default_effort = Some("high".into());
        config.chat.remember_model("haiku");
        config.chat.antigravity_model = "gemini-test".into();
        config.notifications.needs_you = false;
        config.review.default_reviewer = ReviewerKind::Codex;
        save_settings_to(dir.path(), &config).unwrap();

        let path = dir.path().join(SETTINGS_FILE);
        assert!(path.is_file());
        // No temporary file is left beside it.
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, [SETTINGS_FILE]);

        let loaded = load_settings_from(dir.path());
        assert_eq!(loaded.refused, None);
        let back = loaded.config;
        assert_eq!(back.theme, "light");
        assert_eq!(back.terminal_font_size, 16.0);
        assert_eq!(back.chat, config.chat);
        assert_eq!(back.notifications, config.notifications);
        assert_eq!(back.review, config.review);
        assert_eq!(back.policy, config.policy);
        assert_eq!(back.usage, config.usage);
        // The default worktree root is not pinned in the shared file.
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(raw.get("task_worktree_root").is_none(), "{raw}");
        assert_eq!(back.task_worktree_root, default_task_worktree_root());

        // A hand-written file with only some settings loads with the rest
        // defaulted.
        std::fs::write(&path, r#"{"chat":{"default_model":"sonnet"}}"#).unwrap();
        let partial = load_settings_from(dir.path());
        assert_eq!(partial.refused, None);
        assert_eq!(partial.config.chat.default_model, "sonnet");
        assert_eq!(partial.config.theme, "dark");
        assert!(partial.config.notifications.needs_you);
    }

    #[test]
    fn carry_over_picks_the_newest_instance_with_settings_and_runs_once() {
        let dir = tempfile::tempdir().unwrap();
        // The newest file has no settings (an instance that wrote nothing
        // of them), the next is malformed; the older one with settings wins
        // over the oldest.
        write_instance_config(dir.path(), "400", r#"{"theme":"light"}"#, 10);
        write_instance_config(dir.path(), "300", "not json", 20);
        write_instance_config(
            dir.path(),
            "200",
            r#"{"theme":"light","chat":{"default_model":"sonnet"},"notifications":{"needs_you":false}}"#,
            30,
        );
        write_instance_config(
            dir.path(),
            "100",
            r#"{"theme":"dark","chat":{"default_model":"haiku"}}"#,
            40,
        );
        // Not an instance dir: ignored.
        std::fs::create_dir_all(dir.path().join("worktrees")).unwrap();
        std::fs::write(
            dir.path().join("worktrees").join(INSTANCE_CONFIG_FILE),
            r#"{"theme":"dark","chat":{"default_model":"opus"}}"#,
        )
        .unwrap();

        let first = load_settings_from(dir.path());
        assert_eq!(first.refused, None);
        assert_eq!(first.config.chat.default_model, "sonnet");
        assert_eq!(first.config.theme, "light");
        assert!(!first.config.notifications.needs_you);
        // The shared file now holds them.
        let path = dir.path().join(SETTINGS_FILE);
        let written: Config =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.chat.default_model, "sonnet");

        // A newer instance config appearing later does not run it again:
        // the shared file wins.
        write_instance_config(
            dir.path(),
            "500",
            r#"{"theme":"dark","chat":{"default_model":"haiku"}}"#,
            0,
        );
        let second = load_settings_from(dir.path());
        assert_eq!(second.config.chat.default_model, "sonnet");
        assert_eq!(second.config.theme, "light");
    }

    #[test]
    fn carry_over_without_earlier_settings_writes_the_defaults_once() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = load_settings_from(dir.path());
        assert_eq!(loaded.refused, None);
        assert_eq!(loaded.config.chat, ChatDefaults::default());
        assert!(dir.path().join(SETTINGS_FILE).is_file());
        // An instance config found afterwards is not carried over.
        write_instance_config(
            dir.path(),
            "100",
            r#"{"theme":"light","chat":{"default_model":"haiku"}}"#,
            0,
        );
        let again = load_settings_from(dir.path());
        assert_eq!(again.config.chat, ChatDefaults::default());
        assert_eq!(again.config.theme, "dark");
    }

    #[test]
    fn a_malformed_shared_file_is_refused_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS_FILE);
        let malformed = r#"{"chat": {"default_model": "sonnet",}"#;
        std::fs::write(&path, malformed).unwrap();
        // An instance config with settings is not carried over in its place.
        write_instance_config(
            dir.path(),
            "100",
            r#"{"theme":"light","chat":{"default_model":"haiku"}}"#,
            0,
        );

        let loaded = load_settings_from(dir.path());
        let reason = loaded.refused.expect("a malformed file is refused");
        assert!(reason.contains(SETTINGS_FILE), "{reason}");
        assert!(reason.contains("malformed"), "{reason}");
        // The run uses the defaults, not the instance config.
        assert_eq!(loaded.config.chat, ChatDefaults::default());
        assert_eq!(loaded.config.theme, "dark");
        // The file is untouched.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), malformed);

        // A well-formed file of the wrong shape is refused too.
        std::fs::write(&path, r#"{"chat": "sonnet"}"#).unwrap();
        assert!(load_settings_from(dir.path()).refused.is_some());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"chat": "sonnet"}"#
        );
    }

    #[test]
    fn test_instance_id_generation() {
        let id = instance_id();
        assert!(!id.is_empty());
        // Should be consistent across calls
        assert_eq!(instance_id(), id);
    }

    #[test]
    fn test_instance_config_dir() {
        let dir = instance_config_dir();
        assert!(dir.to_string_lossy().contains("instance-"));
        assert!(dir.to_string_lossy().contains(instance_id()));
    }

    #[test]
    fn default_config_dir_is_isolated_from_earlier_versions() {
        let home = PathBuf::from("/test-home");
        let path = default_config_dir(&home);
        assert_eq!(path, PathBuf::from("/test-home/.config/gitterm-v6"));
        assert_ne!(path, PathBuf::from("/test-home/.config/gitterm-v5"));
        assert_ne!(path, PathBuf::from("/test-home/.config/gitterm-v4"));
        assert_ne!(path, PathBuf::from("/test-home/.config/gitterm"));
    }

    #[test]
    fn runtime_identity_environment_is_v6_only() {
        assert_eq!(APP_NAME, "GitTerm V6");
        assert_eq!(WINDOW_TITLE, "GitTerm V6 Development");
        assert_eq!(CONFIG_DIR_ENV, "GITTERM_V6_CONFIG_DIR");
        assert_eq!(INSTANCE_ID_ENV, "GITTERM_V6_INSTANCE_ID");
        assert_ne!(CONFIG_DIR_ENV, V5_CONFIG_DIR_ENV);
        assert_ne!(INSTANCE_ID_ENV, "GITTERM_V5_INSTANCE_ID");
    }

    #[test]
    fn task_worktree_root_defaults_beneath_the_v6_config_root() {
        let root = PathBuf::from("/test-home/.config/gitterm-v6");
        assert_eq!(
            task_worktree_root_for_config_root(&root),
            PathBuf::from("/test-home/.config/gitterm-v6/worktrees")
        );

        let mut serialized = serde_json::to_value(Config::default()).unwrap();
        serialized
            .as_object_mut()
            .unwrap()
            .remove("task_worktree_root");
        let existing_config: Config = serde_json::from_value(serialized).unwrap();
        assert_eq!(
            existing_config.task_worktree_root,
            default_task_worktree_root()
        );
    }

    #[test]
    fn workspace_tab_task_link_is_optional_and_round_trips() {
        let existing: WorkspaceTabConfig =
            serde_json::from_value(serde_json::json!({ "dir": "/repo" })).unwrap();
        assert_eq!(existing.task_id, None);

        let linked: WorkspaceTabConfig = serde_json::from_value(serde_json::json!({
            "dir": "/worktrees/task-1",
            "task_id": "task-1"
        }))
        .unwrap();
        assert_eq!(linked.task_id.as_deref(), Some("task-1"));
        assert_eq!(linked.task_session_id, None);
        assert_eq!(
            serde_json::to_value(linked).unwrap()["task_id"],
            serde_json::json!("task-1")
        );

        let session: WorkspaceTabConfig = serde_json::from_value(serde_json::json!({
            "dir": "/worktrees/task-1",
            "task_id": "task-1",
            "task_session_id": "session-1"
        }))
        .unwrap();
        assert_eq!(session.task_session_id.as_deref(), Some("session-1"));
    }

    #[test]
    fn workspace_tab_session_uid_is_optional_and_round_trips() {
        let existing: WorkspaceTabConfig =
            serde_json::from_value(serde_json::json!({ "dir": "/repo" })).unwrap();
        assert_eq!(existing.session_uid, None);
        assert!(serde_json::to_value(&existing)
            .unwrap()
            .get("session_uid")
            .is_none());

        let tab: WorkspaceTabConfig = serde_json::from_value(serde_json::json!({
            "dir": "/repo",
            "session_uid": "7d1c2a4e-0b3f-4e8a-9c55-2f1e6d7a8b90"
        }))
        .unwrap();
        let encoded = serde_json::to_string(&tab).unwrap();
        let decoded: WorkspaceTabConfig = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            decoded.session_uid.as_deref(),
            Some("7d1c2a4e-0b3f-4e8a-9c55-2f1e6d7a8b90")
        );
    }

    /// A workspaces file as written before TRU-169: no `chats` anywhere.
    const OLD_WORKSPACES_JSON: &str = r#"{
      "workspaces": [
        {
          "name": "api-server",
          "abbrev": "AP",
          "dir": "/w/api-server",
          "color": "blue",
          "tabs": [{ "dir": "/w/api-server" }],
          "run_command": null,
          "bottom_terminals": [],
          "env": { "LINEAR_TEAM": "PRJ" }
        },
        {
          "name": "acme",
          "abbrev": "AC",
          "dir": "/w/acme",
          "color": "green",
          "tabs": [],
          "active": false
        }
      ],
      "active_workspace": 0
    }"#;

    #[test]
    fn workspace_owned_chats_are_additive_and_round_trip() {
        // An old file loads unchanged: no owned chats, other fields intact.
        let old: WorkspacesFile = serde_json::from_str(OLD_WORKSPACES_JSON).unwrap();
        assert_eq!(old.workspaces.len(), 2);
        assert!(old.workspaces.iter().all(|ws| ws.chats.is_empty()));
        assert!(old.workspaces.iter().all(|ws| !ws.claude_in_chrome));
        assert_eq!(old.workspaces[0].env["LINEAR_TEAM"], "PRJ");
        assert!(!old.workspaces[1].active);
        // Without chats nothing new is written.
        let encoded = serde_json::to_value(&old).unwrap();
        for ws in encoded["workspaces"].as_array().unwrap() {
            assert!(ws.get("chats").is_none(), "{ws}");
        }

        // With chats, through a file on disk and back.
        let mut owning = old.clone();
        owning.workspaces[1].name = "Cloud migration".into();
        owning.workspaces[1].chats = vec!["root-a".into(), "root-b".into()];
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("workspaces.json");
        std::fs::write(&path, serde_json::to_string_pretty(&owning).unwrap()).unwrap();
        let read: WorkspacesFile =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(read.workspaces[1].name, "Cloud migration");
        assert_eq!(read.workspaces[1].chats, ["root-a", "root-b"]);
        assert!(read.workspaces[0].chats.is_empty());
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(raw["workspaces"][0].get("chats").is_none());
        assert_eq!(raw["workspaces"][1]["chats"][1], "root-b");
    }

    #[test]
    fn an_old_file_loads_as_one_repo_per_workspace_and_round_trips() {
        let mut file: WorkspacesFile = serde_json::from_str(OLD_WORKSPACES_JSON).unwrap();
        assert!(file.repos.is_empty());
        file.normalize_repos();

        // Each workspace lists its dir as home and only repo; each home
        // gets a repo entry from the workspace's own fields.
        for ws in &file.workspaces {
            assert_eq!(ws.home.as_deref(), Some(ws.dir.as_str()));
            assert_eq!(ws.repos, std::slice::from_ref(&ws.dir));
            assert!(ws.env_overrides.is_empty());
        }
        assert_eq!(file.repos.len(), 2);
        let api = file
            .repo(&RepoKey::of_config("/w/api-server", None))
            .unwrap();
        assert_eq!(api.env["LINEAR_TEAM"], "PRJ");
        assert_eq!(api.run_command, None);
        // The env a tab gets is unchanged.
        assert_eq!(file.workspace_env("api-server", None)["LINEAR_TEAM"], "PRJ");
        assert!(file.workspace_env("acme", None).is_empty());
        assert!(file.workspace_env("unknown", None).is_empty());

        // Written and read back: the repo model survives, the old fields
        // are still there for an older build, and normalizing again
        // changes nothing.
        let json = serde_json::to_string_pretty(&file).unwrap();
        let raw: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(raw["repos"][0]["dir"], "/w/api-server");
        assert_eq!(raw["workspaces"][0]["env"]["LINEAR_TEAM"], "PRJ");
        assert_eq!(raw["workspaces"][0]["home"], "/w/api-server");
        let mut read: WorkspacesFile = serde_json::from_str(&json).unwrap();
        assert_eq!(read.repos, file.repos);
        read.normalize_repos();
        assert_eq!(read.repos, file.repos);
        assert_eq!(read.workspaces[0].repos, file.workspaces[0].repos);
        assert!(read.stale_env_copies().is_empty());

        // An older build reads the file, dropping what it doesn't know.
        let older: serde_json::Value = {
            let mut value = raw.clone();
            value.as_object_mut().unwrap().remove("repos");
            for ws in value["workspaces"].as_array_mut().unwrap() {
                let ws = ws.as_object_mut().unwrap();
                ws.remove("repos");
                ws.remove("home");
                ws.remove("env_overrides");
            }
            value
        };
        let mut again: WorkspacesFile = serde_json::from_value(older).unwrap();
        again.normalize_repos();
        assert_eq!(again.repos, file.repos);
    }

    #[test]
    fn workspaces_sharing_a_dir_in_an_old_file_share_one_repo() {
        let json = r#"{
          "workspaces": [
            { "name": "parked", "abbrev": "PA", "dir": "/w/shared", "color": "red",
              "tabs": [], "active": false, "run_command": "make parked",
              "env": { "TEAM": "PARKED" },
              "bottom_terminals": [{ "dir": "/w/shared/parked" }] },
            { "name": "first", "abbrev": "FI", "dir": "/w/shared", "color": "blue",
              "tabs": [], "run_command": "npm run dev",
              "env": { "TEAM": "PRJ", "ONLY_FIRST": "1" },
              "bottom_terminals": [{ "dir": "/w/shared" }] },
            { "name": "second", "abbrev": "SE", "dir": "/w/shared", "color": "green",
              "tabs": [], "run_command": "cargo run",
              "env": { "TEAM": "OPS" },
              "bottom_terminals": [{ "dir": "/w/shared/sub" }] }
          ],
          "active_workspace": 0
        }"#;
        let mut file: WorkspacesFile = serde_json::from_str(json).unwrap();
        file.normalize_repos();
        // One repo: the first open workspace wins its settings. Each
        // workspace keeps its own bottom terminals.
        assert_eq!(file.repos.len(), 1);
        let repo = &file.repos[0];
        assert_eq!(repo.run_command.as_deref(), Some("npm run dev"));
        assert!(repo.bottom_terminals.is_empty());
        let dirs = |idx: usize| -> Vec<&str> {
            file.workspaces[idx]
                .bottom_terminals
                .iter()
                .map(|bt| bt.dir.as_str())
                .collect()
        };
        assert_eq!(dirs(0), ["/w/shared/parked"]);
        assert_eq!(dirs(1), ["/w/shared"]);
        assert_eq!(dirs(2), ["/w/shared/sub"]);
        // The second's differing env became its overrides; each tab env
        // keeps what its workspace had (plus keys the repo adds).
        assert_eq!(file.workspaces[2].env_overrides["TEAM"], "OPS");
        assert_eq!(file.workspace_env("first", None)["TEAM"], "PRJ");
        assert_eq!(file.workspace_env("second", None)["TEAM"], "OPS");
        assert_eq!(file.workspace_env("parked", None)["TEAM"], "PARKED");
        assert_eq!(file.workspace_env("second", None)["ONLY_FIRST"], "1");
    }

    #[test]
    fn terminals_kept_on_repos_go_to_every_workspace_listing_them() {
        // As the build that kept bottom terminals on repos wrote it: each
        // workspace's own `bottom_terminals` is a copy of its home's.
        let json = r#"{
          "workspaces": [
            { "name": "one", "abbrev": "ON", "dir": "/w/shared", "color": "red",
              "tabs": [], "home": "/w/shared", "repos": ["/w/shared", "/w/api"],
              "bottom_terminals": [{ "dir": "/w/shared" }, { "dir": "/w/shared/sub" }] },
            { "name": "two", "abbrev": "TW", "dir": "/w/api", "color": "blue",
              "tabs": [], "home": "/w/api", "repos": ["/w/api", "/w/shared"],
              "bottom_terminals": [{ "dir": "/w/api" }] },
            { "name": "parked", "abbrev": "PA", "dir": "/w/shared", "color": "green",
              "tabs": [], "active": false, "home": "/w/shared", "repos": ["/w/shared"],
              "bottom_terminals": [{ "dir": "/w/shared" }, { "dir": "/w/shared/sub" }] },
            { "name": "solo", "abbrev": "SO", "dir": "/w/solo", "color": "teal",
              "tabs": [], "home": "/w/solo", "repos": ["/w/solo"],
              "bottom_terminals": [] }
          ],
          "repos": [
            { "dir": "/w/shared", "run_command": "npm run dev",
              "bottom_terminals": [{ "dir": "/w/shared" }, { "dir": "/w/shared/sub" }] },
            { "dir": "/w/api", "bottom_terminals": [{ "dir": "/w/api" }] },
            { "dir": "/w/solo", "bottom_terminals": [] }
          ],
          "active_workspace": 0
        }"#;
        let mut file: WorkspacesFile = serde_json::from_str(json).unwrap();
        file.normalize_repos();
        let dirs = |file: &WorkspacesFile, idx: usize| -> Vec<String> {
            file.workspaces[idx]
                .bottom_terminals
                .iter()
                .map(|bt| bt.dir.clone())
                .collect()
        };
        // Every terminal is kept; a repo listed by several workspaces gives
        // its terminals to each, home's first.
        assert_eq!(dirs(&file, 0), ["/w/shared", "/w/shared/sub", "/w/api"]);
        assert_eq!(dirs(&file, 1), ["/w/api", "/w/shared", "/w/shared/sub"]);
        assert_eq!(dirs(&file, 2), ["/w/shared", "/w/shared/sub"]);
        assert!(dirs(&file, 3).is_empty());
        // The repos keep their settings and no longer hold terminals.
        assert!(file
            .repos
            .iter()
            .all(|repo| repo.bottom_terminals.is_empty()));
        assert_eq!(file.repos[0].run_command.as_deref(), Some("npm run dev"));

        // Written back, terminals are only the workspaces'; loading that
        // again changes nothing.
        let json = serde_json::to_string_pretty(&file).unwrap();
        let raw: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(raw["repos"][0].get("bottom_terminals").is_none());
        assert_eq!(raw["workspaces"][1]["bottom_terminals"][0]["dir"], "/w/api");
        let mut read: WorkspacesFile = serde_json::from_str(&json).unwrap();
        read.normalize_repos();
        for idx in 0..4 {
            assert_eq!(dirs(&read, idx), dirs(&file, idx));
        }
    }

    #[test]
    fn a_tab_gets_the_env_of_the_repo_holding_its_cwd_then_overrides() {
        let json = r#"{
          "workspaces": [
            { "name": "work", "abbrev": "WO", "dir": "/w/work", "color": "blue",
              "tabs": [], "home": "/w/work",
              "repos": ["/w/work", "/w/org-a/api", "/w/org-b/web", "/w/new"],
              "env": { "GH_TOKEN": "fake-home" },
              "env_overrides": { "LINEAR_TEAM": "PRJ" },
              "repos_added": ["/w/new"],
              "repos_removed": ["/w/gone"] }
          ],
          "repos": [
            { "dir": "/w/work", "env": { "GH_TOKEN": "fake-home" } },
            { "dir": "/w/org-a/api", "env": { "GH_TOKEN": "fake-a" } },
            { "dir": "/w/org-b/web", "env": { "GH_TOKEN": "fake-b", "LINEAR_TEAM": "OPS" } }
          ],
          "active_workspace": 0
        }"#;
        let mut file: WorkspacesFile = serde_json::from_str(json).unwrap();
        file.normalize_repos();
        let env = |cwd: &str| file.workspace_env("work", Some(Path::new(cwd)));
        assert_eq!(env("/w/org-a/api/src")["GH_TOKEN"], "fake-a");
        assert_eq!(env("/w/org-b/web")["GH_TOKEN"], "fake-b");
        // Overrides apply on top of every repo.
        assert_eq!(env("/w/org-b/web")["LINEAR_TEAM"], "PRJ");
        // Outside every listed repo: the home repo's env, as before repos.
        assert_eq!(env("/elsewhere")["GH_TOKEN"], "fake-home");
        assert_eq!(env("/w/work/notes")["GH_TOKEN"], "fake-home");
        // A listed repo with nothing stored has only the overrides.
        assert!(!env("/w/new/x").contains_key("GH_TOKEN"));
        assert_eq!(env("/w/new/x")["LINEAR_TEAM"], "PRJ");

        // Manual adds and removes round trip.
        let read: WorkspacesFile =
            serde_json::from_str(&serde_json::to_string(&file).unwrap()).unwrap();
        assert_eq!(read.workspaces[0].repos_added, ["/w/new"]);
        assert_eq!(read.workspaces[0].repos_removed, ["/w/gone"]);
        assert_eq!(read.workspaces[0].repos[1], "/w/org-a/api");
    }

    #[test]
    fn env_layers_overrides_on_the_repo_env() {
        let env: HashMap<String, String> = [("A", "repo"), ("B", "repo")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let overrides: HashMap<String, String> = [("B", "ws"), ("C", "ws")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let layered = layered_env(&env, &overrides);
        assert_eq!(layered["A"], "repo");
        assert_eq!(layered["B"], "ws");
        assert_eq!(layered["C"], "ws");
        assert_eq!(env_difference(&layered, &env), overrides);
        assert!(env_difference(&env, &env).is_empty());
    }

    #[test]
    fn a_hand_edited_env_copy_is_reported_by_key() {
        let mut file: WorkspacesFile = serde_json::from_str(OLD_WORKSPACES_JSON).unwrap();
        file.normalize_repos();
        file.workspaces[0]
            .env
            .insert("FAKE_TOKEN".into(), "fake-value".into());
        assert_eq!(
            file.stale_env_copies(),
            [("api-server".to_string(), vec!["FAKE_TOKEN".to_string()])]
        );
        // The repo's env is what tabs get.
        assert!(!file
            .workspace_env("api-server", None)
            .contains_key("FAKE_TOKEN"));
    }

    #[test]
    fn remote_and_legacy_workspaces_key_their_repos_by_machine() {
        let remote = RepoKey::of_config(
            "/srv/app",
            Some(&WorkspaceLocationConfig::RemoteAgent {
                remote_id: "box".into(),
                workspace_id: "/srv/app".into(),
                root: "/srv/app".into(),
            }),
        );
        assert_ne!(remote, RepoKey::of_config("/srv/app", None));
        let legacy: WorkspaceConfig = serde_json::from_value(serde_json::json!({
            "name": "box:app", "abbrev": "BO", "dir": "/Users/me", "color": "blue",
            "tabs": [], "env": { "K": "v" },
            "remote_session": {
                "label": "box", "host_name": "box", "ssh_target": "box",
                "identity_file": "", "session_name": "app", "remote_dir": "/srv/app"
            }
        }))
        .unwrap();
        assert!(legacy.is_legacy_remote());
        let mut file = WorkspacesFile {
            extra: Default::default(),
            writer: Default::default(),
            workspaces: vec![legacy],
            active_workspace: 0,
            remote_sessions: Vec::new(),
            remote_agents: Vec::new(),
            collapsed_repo_groups: Vec::new(),
            repos: Vec::new(),
        };
        file.normalize_repos();
        // Never stored as a repo; its own env stays its source.
        assert!(file.repos.is_empty());
        assert_eq!(file.workspace_env("box:app", None)["K"], "v");
    }

    #[test]
    fn collapsed_repo_groups_are_additive_and_round_trip() {
        // An old file loads with every Repos zone expanded and writes
        // nothing new.
        let old: WorkspacesFile = serde_json::from_str(OLD_WORKSPACES_JSON).unwrap();
        assert!(old.collapsed_repo_groups.is_empty());
        let encoded = serde_json::to_value(&old).unwrap();
        assert!(encoded.get("collapsed_repo_groups").is_none(), "{encoded}");

        let mut collapsed = old.clone();
        collapsed.collapsed_repo_groups = vec!["local".into(), "agent:box-one".into()];
        let json = serde_json::to_string_pretty(&collapsed).unwrap();
        let read: WorkspacesFile = serde_json::from_str(&json).unwrap();
        assert_eq!(read.collapsed_repo_groups, ["local", "agent:box-one"]);
        assert_eq!(read.workspaces.len(), 2);
        assert_eq!(read.active_workspace, 0);
    }

    #[test]
    fn test_resolve_config_dir_override_unset() {
        assert_eq!(resolve_config_dir_override(None), None);
    }

    #[test]
    fn test_resolve_config_dir_override_empty_ignored() {
        assert_eq!(resolve_config_dir_override(Some("".into())), None);
    }

    #[test]
    fn test_resolve_config_dir_override_relative_ignored() {
        assert_eq!(resolve_config_dir_override(Some("rel/path".into())), None);
    }

    #[test]
    fn test_resolve_config_dir_override_absolute() {
        assert_eq!(
            resolve_config_dir_override(Some("/tmp/gitterm-dev".into())),
            Some(PathBuf::from("/tmp/gitterm-dev"))
        );
    }

    #[test]
    fn review_defaults_to_an_opus_claude_subagent_and_old_configs_load() {
        let mut serialized = serde_json::to_value(Config::default()).unwrap();
        assert_eq!(
            serialized["review"],
            serde_json::json!({
                "default_reviewer": "claude-subagent",
                "subagent_model": "opus",
                "max_concurrent_reviews": 2
            })
        );
        serialized.as_object_mut().unwrap().remove("review");
        let existing: Config = serde_json::from_value(serialized.clone()).unwrap();
        assert_eq!(existing.review, ReviewConfig::default());

        serialized["review"] = serde_json::json!({"default_reviewer": "codex"});
        let codex: Config = serde_json::from_value(serialized).unwrap();
        assert_eq!(codex.review.default_reviewer, ReviewerKind::Codex);
        assert_eq!(codex.review.subagent_model, "opus");
        assert_eq!(codex.review.codex_model, None);
        assert_eq!(codex.review.max_concurrent_reviews, 2);
    }

    #[test]
    fn the_worker_model_policy_is_seeded_and_old_configs_load() {
        let mut serialized = serde_json::to_value(Config::default()).unwrap();
        assert_eq!(
            serialized["policy"],
            serde_json::json!({
                "claude": {"coordinator": "opus", "scoped": "sonnet", "judgment": "opus", "specialist": "fable"},
                "codex": {"coordinator": "gpt-6.1-sol", "scoped": "gpt-6-luna", "judgment": "gpt-6.1-sol", "specialist": "gpt-6-astra"},
                "antigravity": {"coordinator": "gemini-4-argon-high", "scoped": "gemini-4-hydrogen-high", "judgment": "gemini-4-argon-high", "specialist": "gemini-4-argon-high"}
            })
        );
        serialized.as_object_mut().unwrap().remove("policy");
        let existing: Config = serde_json::from_value(serialized).unwrap();
        assert_eq!(existing.policy, gitterm::workers::ModelPolicy::default());
    }

    #[test]
    fn usage_price_overrides_load_and_survive_a_save() {
        // An older config without `usage` has no overrides.
        let config: Config = serde_json::from_str(r#"{"theme":"dark"}"#).unwrap();
        assert_eq!(config.usage, gitterm::usage::UsageConfig::default());
        let config: Config = serde_json::from_str(
            r#"{"theme":"dark","usage":{"pricing":{
                "gpt-6-astra":{"input":1.0,"output":8.0,"cache_read":0.1,"cache_write":0.0},
                "claude-haiku-5-5":null}}}"#,
        )
        .unwrap();
        let astra = config.usage.pricing["gpt-6-astra"].unwrap();
        assert_eq!((astra.input, astra.output), (1.0, 8.0));
        assert_eq!(config.usage.pricing["claude-haiku-5-5"], None);
        let saved: Config = serde_json::from_value(serde_json::to_value(&config).unwrap()).unwrap();
        assert_eq!(saved.usage, config.usage);
    }

    #[test]
    fn needs_you_notifications_default_on_and_can_be_switched_off() {
        // An older config without `notifications` notifies.
        let config: Config = serde_json::from_str(r#"{"theme":"dark"}"#).unwrap();
        assert!(config.notifications.needs_you);
        let config: Config =
            serde_json::from_str(r#"{"theme":"dark","notifications":{}}"#).unwrap();
        assert!(config.notifications.needs_you);
        let config: Config =
            serde_json::from_str(r#"{"theme":"dark","notifications":{"needs_you":false}}"#)
                .unwrap();
        assert!(!config.notifications.needs_you);
        assert!(Config::default().notifications.needs_you);
    }

    #[test]
    fn delegation_auto_tell_defaults_on_and_persists_the_off_setting() {
        let missing: Config = serde_json::from_str(r#"{}"#).unwrap();
        let empty: Config = serde_json::from_str(r#"{"delegations":{}}"#).unwrap();
        assert!(missing.delegations.auto_tell && empty.delegations.auto_tell);
        assert!(Config::default().delegations.auto_tell);
        let off: Config = serde_json::from_str(r#"{"delegations":{"auto_tell":false}}"#).unwrap();
        let dir = tempfile::tempdir().unwrap();
        save_settings_to(dir.path(), &off).unwrap();
        let saved: Config =
            serde_json::from_slice(&std::fs::read(dir.path().join(SETTINGS_FILE)).unwrap())
                .unwrap();
        assert!(!saved.delegations.auto_tell);
    }

    #[test]
    fn pr_watch_auto_tell_defaults_on_and_can_be_switched_off() {
        let config: Config = serde_json::from_str(r#"{"theme":"dark"}"#).unwrap();
        assert!(config.pr_watch.auto_tell);
        let config: Config = serde_json::from_str(r#"{"theme":"dark","pr_watch":{}}"#).unwrap();
        assert!(config.pr_watch.auto_tell);
        let config: Config =
            serde_json::from_str(r#"{"theme":"dark","pr_watch":{"auto_tell":false}}"#).unwrap();
        assert!(!config.pr_watch.auto_tell);
        assert!(Config::default().pr_watch.auto_tell);
    }

    #[test]
    fn work_notes_auto_commit_defaults_on_and_can_be_switched_off() {
        let config: Config = serde_json::from_str(r#"{"theme":"dark"}"#).unwrap();
        assert!(config.work_notes.auto_commit);
        let config: Config =
            serde_json::from_str(r#"{"theme":"dark","work_notes":{"auto_commit":false}}"#).unwrap();
        assert!(!config.work_notes.auto_commit);
        assert!(Config::default().work_notes.auto_commit);
    }

    #[test]
    fn new_chats_use_the_defaults_until_something_is_picked() {
        // An older config without `chat` gets the defaults.
        let config: Config = serde_json::from_str(r#"{"theme":"dark"}"#).unwrap();
        assert_eq!(config.chat, ChatDefaults::default());
        let mut chat = ChatDefaults {
            default_effort: Some("high".into()),
            ..ChatDefaults::default()
        };
        assert_eq!(
            chat.new_chat_selection(),
            ChatSelection {
                model: "opus".into(),
                effort: Some("high".into())
            }
        );
        // Picking a model keeps the effort a new chat would have had.
        chat.remember_model("sonnet");
        assert_eq!(
            chat.new_chat_selection(),
            ChatSelection {
                model: "sonnet".into(),
                effort: Some("high".into())
            }
        );
        chat.remember_effort(None);
        assert_eq!(
            chat.new_chat_selection(),
            ChatSelection {
                model: "sonnet".into(),
                effort: None
            }
        );
        // With remembering off, the configured defaults win again.
        chat.remember_last = false;
        assert_eq!(
            chat.new_chat_selection(),
            ChatSelection {
                model: "opus".into(),
                effort: Some("high".into())
            }
        );
        let json = serde_json::to_value(&chat).unwrap();
        assert_eq!(json["last"]["model"], "sonnet");
        let back: ChatDefaults = serde_json::from_value(json).unwrap();
        assert_eq!(back, chat);
    }

    #[test]
    fn acp_chat_models_default_and_parse() {
        let chat: ChatDefaults = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(chat.antigravity_model, "gemini-4-argon-medium");
        // The global Claude in Chrome switch of earlier builds is ignored
        // (it is per workspace now) and not written back.
        let earlier: ChatDefaults =
            serde_json::from_value(serde_json::json!({"claude_in_chrome": true})).unwrap();
        assert_eq!(earlier, ChatDefaults::default());
        assert!(serde_json::to_value(&earlier)
            .unwrap()
            .get("claude_in_chrome")
            .is_none());
        assert_eq!(chat.opencode_model, "");
        let chat: ChatDefaults = serde_json::from_value(serde_json::json!({
            "antigravity_model": "gemini-3.8-flash",
            "opencode_model": "openrouter/google/gemini-3.6-flash",
        }))
        .unwrap();
        assert_eq!(chat.antigravity_model, "gemini-3.8-flash");
        assert_eq!(chat.opencode_model, "openrouter/google/gemini-3.6-flash");
    }

    #[test]
    fn legacy_gemini_settings_load_without_selecting_the_old_model() {
        let old: ChatDefaults =
            serde_json::from_value(serde_json::json!({"gemini_model":"retired-model"})).unwrap();
        assert_eq!(old.antigravity_model, "gemini-4-argon-medium");
        let both: ChatDefaults = serde_json::from_value(serde_json::json!({"gemini_model":"retired-model", "antigravity_model":"new-model-high"})).unwrap();
        assert_eq!(both.antigravity_model, "new-model-high");
        assert!(serde_json::to_value(old)
            .unwrap()
            .get("gemini_model")
            .is_none());
    }

    #[test]
    fn only_exact_gemini_presets_migrate_on_deserialization() {
        let old = serde_json::json!({"agent_presets":[
            {"name":"Old", "command":"gemini", "resume_command":"gemini --resume", "icon":"G", "color":"blue"},
            {"name":"Custom", "command":"gemini --model custom", "icon":"G", "color":"blue"},
            {"name":"Existing", "command":"agy", "icon":"A", "color":"blue"}
        ]});
        let config: Config = serde_json::from_value(old).unwrap();
        assert_eq!(config.agent_presets[0].name, "Antigravity");
        assert_eq!(config.agent_presets[0].command, "agy");
        assert_eq!(
            config.agent_presets[0].resume_command.as_deref(),
            Some("agy --continue")
        );
        assert_eq!(config.agent_presets[1].command, "gemini --model custom");
        assert_eq!(config.agent_presets[2].name, "Existing");
        let saved = serde_json::to_value(&config).unwrap();
        let again: Config = serde_json::from_value(saved.clone()).unwrap();
        assert_eq!(serde_json::to_value(&again).unwrap(), saved);
    }

    #[test]
    fn gemini_presets_migrate_in_shared_and_carried_over_settings() {
        let json = r#"{"theme":"dark","agent_presets":[{"name":"Gemini","command":"gemini","icon":"G","color":"blue"}]}"#;
        let shared = tempfile::tempdir().unwrap();
        std::fs::write(shared.path().join(SETTINGS_FILE), json).unwrap();
        let loaded = load_settings_from(shared.path());
        assert!(loaded.refused.is_none());
        assert_eq!(loaded.config.agent_presets[0].command, "agy");
        let carried = tempfile::tempdir().unwrap();
        write_instance_config(carried.path(), "old", json, 1);
        let loaded = load_settings_from(carried.path());
        assert!(loaded.refused.is_none());
        assert_eq!(loaded.config.agent_presets[0].command, "agy");
        assert!(std::fs::read_to_string(carried.path().join(SETTINGS_FILE))
            .unwrap()
            .contains("agy --continue"));
    }

    #[test]
    fn terminal_log_mirroring_is_opt_in() {
        let mut serialized = serde_json::to_value(Config::default()).unwrap();
        let object = serialized.as_object_mut().unwrap();
        object.remove("terminal_log_mirroring_enabled");
        // The retired setting controlled the whole local content server. It
        // must not silently opt existing users into expensive history scans.
        object.insert("log_server_enabled".into(), serde_json::Value::Bool(true));

        let existing_config: Config = serde_json::from_value(serialized.clone()).unwrap();
        assert!(!existing_config.terminal_log_mirroring_enabled);

        serialized["terminal_log_mirroring_enabled"] = serde_json::Value::Bool(true);
        let explicitly_enabled: Config = serde_json::from_value(serialized).unwrap();
        assert!(explicitly_enabled.terminal_log_mirroring_enabled);
    }

    #[cfg(feature = "stt")]
    #[test]
    fn stt_defaults_enabled_for_existing_and_new_configs() {
        let mut serialized = serde_json::to_value(Config::default()).unwrap();
        serialized.as_object_mut().unwrap().remove("stt_enabled");

        let existing_config: Config = serde_json::from_value(serialized.clone()).unwrap();
        assert!(existing_config.stt_enabled);

        serialized["stt_enabled"] = serde_json::Value::Bool(false);
        let explicitly_disabled: Config = serde_json::from_value(serialized).unwrap();
        assert!(!explicitly_disabled.stt_enabled);
    }
}

/// Clean up this instance's config directory on exit
pub fn cleanup_instance_config() -> Result<(), String> {
    let instance_dir = instance_config_dir();
    if instance_dir.exists() && instance_dir.to_string_lossy().contains(instance_id()) {
        std::fs::remove_dir_all(&instance_dir).map_err(|error| {
            format!(
                "remove instance configuration {}: {error}",
                instance_dir.display()
            )
        })?;
        eprintln!(
            "{APP_NAME} instance {} cleaned up config: {}",
            instance_id(),
            instance_dir.display()
        );
    }
    Ok(())
}

// Preserve the facade names, including those currently used only by tests.
#[allow(unused_imports)]
pub use gitterm_core::settings::{
    ChatDefaults, ChatSelection, ChatWidth, DelegationsConfig, NotificationsConfig, PrWatchConfig,
    QuickCommand, ReviewConfig, ReviewerKind, WorkNotesConfig, DEFAULT_MAX_CONCURRENT_REVIEWS,
    MAX_CHAT_FONT_SIZE, MIN_CHAT_FONT_SIZE,
};
pub type AgentPreset = gitterm_core::settings::AgentPreset<WorkspaceColor>;

pub fn default_task_worktree_root() -> PathBuf {
    task_worktree_root_for_config_root(&global_config_dir())
}

pub fn task_worktree_root_for_config_root(config_root: &Path) -> PathBuf {
    config_root.join("worktrees")
}

pub fn default_remote_sessions() -> Vec<RemoteSessionConfig> {
    Vec::new()
}

pub fn default_remote_agents() -> Vec<RemoteAgentConfig> {
    Vec::new()
}

// Persistent configuration: the shared `settings.json` (TRU-181), see
// `SETTINGS_FILE`. Every field is a setting the user expects to keep.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "SettingsData", into = "SettingsData")]
pub struct Config {
    /// Editor used by "Open in editor"; custom values are argv templates.
    pub editor: String,
    pub terminal_font_size: f32,
    pub ui_font_size: f32,
    pub chat_font_size: f32,
    pub chat_width: ChatWidth,
    pub sidebar_width: f32,
    pub scrollback_lines: usize,
    // Legacy field for migration
    pub font_size: Option<f32>,
    /// Defaulted so a hand-written `settings.json` may leave it out.
    pub theme: String,
    pub show_hidden: bool,
    pub console_height: f32,
    pub console_expanded: bool,
    /// Whether full terminal scrollback is mirrored into the local HTTP viewer.
    /// This is intentionally opt-in because collecting long histories is expensive.
    pub terminal_log_mirroring_enabled: bool,
    #[cfg(feature = "stt")]
    pub stt_enabled: bool,
    #[cfg(feature = "stt")]
    pub stt_model_path: Option<String>,
    pub agent_presets: Vec<AgentPreset>,
    pub quick_commands: Vec<QuickCommand>,
    /// Written only when changed from the default: the shared
    /// `settings.json` must not pin one config dir's worktree root, so a
    /// copy of it in another (isolated) config dir keeps its own.
    pub task_worktree_root: PathBuf,
    /// How many local tasks may run agent sessions at once. Dispatching past
    /// the limit queues the task; capacity release starts the next in FIFO
    /// order. Zero is treated as 1 — a limit that can never start anything
    /// would strand every dispatch.
    pub max_concurrent_local_tasks: usize,
    /// Defaults for the chat tab's Review… button (TRU-142).
    pub review: ReviewConfig,
    /// Model and effort for new chats, and the last selection (TRU-143).
    pub chat: ChatDefaults,
    /// Which model each worker role runs on, per provider, for
    /// `delegate_task` (TRU-142 S6, TRU-144). Seeded with the routing table;
    /// see `gitterm::workers::ModelPolicy`.
    pub policy: gitterm::workers::ModelPolicy,
    /// Usage panel settings: per-model price overrides (TRU-145); see
    /// `gitterm::usage::UsageConfig`.
    pub usage: gitterm::usage::UsageConfig,
    /// macOS notifications (TRU-148).
    pub notifications: NotificationsConfig,
    /// The PR watch (TRU-197).
    pub pr_watch: PrWatchConfig,
    /// Automatic delegation results in chat (TRU-218).
    pub delegations: DelegationsConfig,
    /// ~/Work committing and pushing itself (TRU-201).
    pub work_notes: WorkNotesConfig,
}

// Keep host path resolution out of core while retaining its exact Serde default
// and skip policy (which use the global root, not the load/save directory).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
struct SettingsWorktreeRoot(PathBuf);

impl Default for SettingsWorktreeRoot {
    fn default() -> Self {
        Self(default_task_worktree_root())
    }
}

#[cfg(feature = "stt")]
type SettingsData = gitterm_core::settings::SettingsWithVoice<
    WorkspaceColor,
    gitterm::usage::UsageConfig,
    SettingsWorktreeRoot,
>;
#[cfg(not(feature = "stt"))]
type SettingsData = gitterm_core::settings::Settings<
    WorkspaceColor,
    gitterm::usage::UsageConfig,
    SettingsWorktreeRoot,
>;

impl From<SettingsData> for Config {
    fn from(data: SettingsData) -> Self {
        Self {
            editor: data.editor,
            terminal_font_size: data.terminal_font_size,
            ui_font_size: data.ui_font_size,
            chat_font_size: data.chat_font_size,
            chat_width: data.chat_width,
            sidebar_width: data.sidebar_width,
            scrollback_lines: data.scrollback_lines,
            font_size: data.font_size,
            theme: data.theme,
            show_hidden: data.show_hidden,
            console_height: data.console_height,
            console_expanded: data.console_expanded,
            terminal_log_mirroring_enabled: data.terminal_log_mirroring_enabled,
            #[cfg(feature = "stt")]
            stt_enabled: data.stt_enabled,
            #[cfg(feature = "stt")]
            stt_model_path: data.stt_model_path,
            agent_presets: data.agent_presets,
            quick_commands: data.quick_commands,
            task_worktree_root: data.task_worktree_root.0,
            max_concurrent_local_tasks: data.max_concurrent_local_tasks,
            review: data.review,
            chat: data.chat,
            policy: data.policy,
            usage: data.usage,
            notifications: data.notifications,
            pr_watch: data.pr_watch,
            delegations: data.delegations,
            work_notes: data.work_notes,
        }
    }
}

impl From<Config> for SettingsData {
    fn from(data: Config) -> Self {
        Self {
            editor: data.editor,
            terminal_font_size: data.terminal_font_size,
            ui_font_size: data.ui_font_size,
            chat_font_size: data.chat_font_size,
            chat_width: data.chat_width,
            sidebar_width: data.sidebar_width,
            scrollback_lines: data.scrollback_lines,
            font_size: data.font_size,
            theme: data.theme,
            show_hidden: data.show_hidden,
            console_height: data.console_height,
            console_expanded: data.console_expanded,
            terminal_log_mirroring_enabled: data.terminal_log_mirroring_enabled,
            #[cfg(feature = "stt")]
            stt_enabled: data.stt_enabled,
            #[cfg(feature = "stt")]
            stt_model_path: data.stt_model_path,
            agent_presets: data.agent_presets,
            quick_commands: data.quick_commands,
            task_worktree_root: SettingsWorktreeRoot(data.task_worktree_root),
            max_concurrent_local_tasks: data.max_concurrent_local_tasks,
            review: data.review,
            chat: data.chat,
            policy: data.policy,
            usage: data.usage,
            notifications: data.notifications,
            pr_watch: data.pr_watch,
            delegations: data.delegations,
            work_notes: data.work_notes,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        SettingsData::default().into()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceColor {
    Lavender,
    Blue,
    Green,
    Peach,
    Pink,
    Yellow,
    Red,
    Teal,
}

impl From<gitterm_core::settings::WorkspaceColor> for WorkspaceColor {
    fn from(color: gitterm_core::settings::WorkspaceColor) -> Self {
        match color {
            gitterm_core::settings::WorkspaceColor::Lavender => Self::Lavender,
            gitterm_core::settings::WorkspaceColor::Blue => Self::Blue,
            gitterm_core::settings::WorkspaceColor::Green => Self::Green,
            gitterm_core::settings::WorkspaceColor::Peach => Self::Peach,
            gitterm_core::settings::WorkspaceColor::Pink => Self::Pink,
            gitterm_core::settings::WorkspaceColor::Yellow => Self::Yellow,
            gitterm_core::settings::WorkspaceColor::Red => Self::Red,
            gitterm_core::settings::WorkspaceColor::Teal => Self::Teal,
        }
    }
}

impl WorkspaceColor {
    pub fn color(&self, theme: &crate::theme::AppTheme) -> iced::Color {
        use iced::color;
        match theme {
            crate::theme::AppTheme::Dark => match self {
                Self::Lavender => color!(0xb4befe),
                Self::Blue => color!(0x89b4fa),
                Self::Green => color!(0xa6e3a1),
                Self::Peach => color!(0xfab387),
                Self::Pink => color!(0xf5c2e7),
                Self::Yellow => color!(0xf9e2af),
                Self::Red => color!(0xf38ba8),
                Self::Teal => color!(0x94e2d5),
            },
            crate::theme::AppTheme::Light => match self {
                Self::Lavender => color!(0x7287fd),
                Self::Blue => color!(0x1e66f5),
                Self::Green => color!(0x40a02b),
                Self::Peach => color!(0xfe640b),
                Self::Pink => color!(0xea76cb),
                Self::Yellow => color!(0xdf8e1d),
                Self::Red => color!(0xd20f39),
                Self::Teal => color!(0x179299),
            },
        }
    }

    pub const ALL: [Self; 8] = [
        Self::Lavender,
        Self::Blue,
        Self::Green,
        Self::Peach,
        Self::Pink,
        Self::Yellow,
        Self::Red,
        Self::Teal,
    ];

    pub fn from_index(idx: usize) -> Self {
        Self::ALL[idx % Self::ALL.len()]
    }

    /// Pick the first color not already used by existing workspaces
    pub fn next_available(used: &[Self]) -> Self {
        Self::ALL
            .iter()
            .find(|c| !used.contains(c))
            .copied()
            .unwrap_or_else(|| Self::from_index(used.len()))
    }
}

/// The user's settings (TRU-181): every `Config` field, in the shared config
/// dir, so they survive restarts and every instance reads the same ones.
/// Before TRU-181 they lived in the per-instance `instance-<pid>/config.json`,
/// which starts empty on every launch; that file is no longer written (it
/// held no per-launch state). Follows the pattern of `github-accounts.json`
/// and `agent-guidelines.json`.
///
/// Carry-over: when this file is missing, it is built once from the newest
/// `instance-*/config.json` holding the settings (`CARRY_OVER_KEYS`), or
/// from the defaults when there is none, and written. This file wins after
/// that. A file that cannot be read or parsed is logged and never
/// overwritten: the run uses the defaults and saves are refused.
pub const SETTINGS_FILE: &str = "settings.json";

/// The per-instance config file settings lived in before TRU-181; read
/// only for the carry-over.
const INSTANCE_CONFIG_FILE: &str = "config.json";

/// The keys that mark an instance `config.json` as one a build with these
/// settings wrote; any one of them is enough.
const CARRY_OVER_KEYS: [&str; 5] = ["chat", "notifications", "usage", "policy", "agent_presets"];

fn settings_log(msg: &str) {
    eprintln!("[settings] {msg}");
}

/// The settings a run starts with, and whether it may write them back.
#[derive(Debug)]
pub struct LoadedSettings {
    pub config: Config,
    /// Set when `settings.json` exists but cannot be read or parsed: the
    /// run uses the defaults and must not write the file.
    pub refused: Option<String>,
}

impl Config {
    pub fn settings_path() -> PathBuf {
        global_config_dir().join(SETTINGS_FILE)
    }

    /// `settings.json` from the shared config dir, carried over from the
    /// newest instance config the first time it is missing.
    pub fn load() -> LoadedSettings {
        load_settings_from(&global_config_dir())
    }

    /// Write `settings.json` atomically.
    pub fn save(&self) -> Result<(), String> {
        save_settings_to(&global_config_dir(), self)
    }
}

fn load_settings_from(dir: &Path) -> LoadedSettings {
    let path = dir.join(SETTINGS_FILE);
    let refuse = |reason: String| {
        let reason = format!(
            "{reason}; using the default settings for this run and not writing {}. \
             Fix or remove the file and restart",
            path.display()
        );
        settings_log(&reason);
        LoadedSettings {
            config: Config::default(),
            refused: Some(reason),
        }
    };
    match std::fs::read_to_string(&path) {
        Ok(contents) => match serde_json::from_str::<Config>(&contents) {
            Ok(config) => LoadedSettings {
                config,
                refused: None,
            },
            Err(error) => refuse(format!("{} is malformed: {error}", path.display())),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => carry_over_settings(dir),
        Err(error) => refuse(format!("cannot read {}: {error}", path.display())),
    }
}

/// Builds `settings.json` the first time it is missing: from the newest
/// instance config holding the settings, else from the defaults. Writing
/// it makes this a one-time step; a failed write is logged and retried on
/// the next save.
fn carry_over_settings(dir: &Path) -> LoadedSettings {
    let config = match newest_instance_settings(dir) {
        Some((config, source)) => {
            settings_log(&format!(
                "carried the settings over from {}",
                source.display()
            ));
            config
        }
        None => {
            settings_log("no earlier settings found; starting from the defaults");
            Config::default()
        }
    };
    if let Err(error) = save_settings_to(dir, &config) {
        settings_log(&format!("cannot write the carried-over settings: {error}"));
    }
    LoadedSettings {
        config,
        refused: None,
    }
}

/// The settings in the most recently modified `instance-*/config.json`
/// under `dir` that holds any of `CARRY_OVER_KEYS`, with its path. Files
/// that cannot be read or parsed are logged and skipped.
fn newest_instance_settings(dir: &Path) -> Option<(Config, PathBuf)> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            settings_log(&format!(
                "cannot list {} for earlier settings: {error}",
                dir.display()
            ));
            return None;
        }
    };
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("instance-"))
        .map(|entry| entry.path().join(INSTANCE_CONFIG_FILE))
        .filter_map(|path| {
            let modified = std::fs::metadata(&path).ok()?.modified().ok()?;
            Some((modified, path))
        })
        .collect();
    // Newest first; the path breaks ties so the pick is stable.
    candidates.sort_by(|a, b| b.cmp(a));
    candidates.into_iter().find_map(|(_, path)| {
        let contents = std::fs::read_to_string(&path)
            .map_err(|error| settings_log(&format!("skipping {}: {error}", path.display())))
            .ok()?;
        let value: serde_json::Value = serde_json::from_str(&contents)
            .map_err(|error| settings_log(&format!("skipping {}: {error}", path.display())))
            .ok()?;
        let has_settings = value
            .as_object()
            .is_some_and(|object| CARRY_OVER_KEYS.iter().any(|key| object.contains_key(*key)));
        if !has_settings {
            return None;
        }
        let config = serde_json::from_value::<Config>(value)
            .map_err(|error| settings_log(&format!("skipping {}: {error}", path.display())))
            .ok()?;
        Some((config, path))
    })
}

fn save_settings_to(dir: &Path, config: &Config) -> Result<(), String> {
    gitterm_core::settings::save_to(dir, config)
}

// Workspace persistence
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspacesFile {
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
    #[serde(skip)]
    pub writer: std::sync::Arc<std::sync::Mutex<WorkspaceWriter>>,
    pub workspaces: Vec<WorkspaceConfig>,
    pub active_workspace: usize,
    #[serde(default = "default_remote_sessions")]
    pub remote_sessions: Vec<RemoteSessionConfig>,
    #[serde(
        default = "default_remote_agents",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub remote_agents: Vec<RemoteAgentConfig>,
    /// Machine group keys ("local", "agent:<id>", ...) whose `Repos` zone
    /// on the bottom bar is collapsed (TRU-175). Shared across instances
    /// and restarts; empty (every zone expanded) by default.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub collapsed_repo_groups: Vec<String>,
    /// The repos workspaces list (TRU-180): a checkout's run command and
    /// env, shared by every workspace listing it. Files written before
    /// TRU-180 have none; `normalize_repos` derives them from each
    /// workspace's own fields.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repos: Vec<RepoConfig>,
}

pub use gitterm_core::workspace_config::{env_difference, layered_env, RepoConfig, RepoKey};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RemoteSessionsFile {
    #[serde(default = "default_remote_sessions")]
    pub remote_sessions: Vec<RemoteSessionConfig>,
}

/// Shared with the GPUI preview, which reads it through the same type.
pub use gitterm_core::remote::config::RemoteAgentsFile;

pub use gitterm_core::workspace_config::RemoteSessionConfig;

// Used by app code; focused facade tests do not reference this re-export.
#[allow(unused_imports)]
pub use gitterm_core::remote::config::{
    RemoteAgentAuthConfig, RemoteAgentConfig, WorkspaceLocationConfig,
};

// Both desktop hosts now use the exact same wire records and parking updates.
pub type WorkspaceConfig = gitterm_core::workspace_config::WorkspaceConfig<WorkspaceColor>;
pub use gitterm_core::workspace_config::{BottomTerminalConfig, ParkedInfo, WorkspaceTabConfig};

type WorkspaceDocument = gitterm_core::workspace_config::WorkspacesFile<WorkspaceColor>;
pub type WorkspaceUidSlot = std::sync::Arc<OnceLock<String>>;

impl WorkspacesFile {
    pub fn file_path() -> PathBuf {
        global_config_dir().join(gitterm_core::workspace_document::LEGACY_WORKSPACES_FILE)
    }

    /// Fills in the repo model (TRU-180) for entries written without it:
    /// each workspace lists its `dir` as home and only repo, and a home
    /// with no `repos` entry gets one from the workspace's own fields.
    /// Open workspaces go first, in file order, so the first open one
    /// sharing a dir wins its run command and env; a later one's
    /// differing env becomes its overrides. Entries already in `repos`
    /// are left as stored.
    ///
    /// Bottom terminals are each workspace's own `bottom_terminals`. A
    /// file from the build that kept them on repos (`repos[].bottom_terminals`)
    /// gives each workspace the terminals of every repo it lists, home
    /// first: a repo's terminals shared by several workspaces go to each.
    pub fn normalize_repos(&mut self) {
        let repo_terminals: Vec<(RepoKey, Vec<BottomTerminalConfig>)> = self
            .repos
            .iter_mut()
            .map(|repo| (repo.key(), std::mem::take(&mut repo.bottom_terminals)))
            .collect();
        let terminals_on_repos = repo_terminals.iter().any(|(_, t)| !t.is_empty());
        let mut created: Vec<RepoKey> = Vec::new();
        let order: Vec<usize> = (0..self.workspaces.len())
            .filter(|&i| self.workspaces[i].active)
            .chain((0..self.workspaces.len()).filter(|&i| !self.workspaces[i].active))
            .collect();
        for idx in order {
            let ws = &mut self.workspaces[idx];
            let home = ws.home_dir().to_string();
            ws.home = Some(home.clone());
            ws.repos.retain(|dir| *dir != home);
            ws.repos.insert(0, home.clone());
            let Some(key) = ws.repo_key(&home) else {
                continue;
            };
            match self.repos.iter_mut().find(|repo| repo.key() == key) {
                None => {
                    self.repos.push(ws.own_home_repo());
                    created.push(key);
                }
                Some(repo) if created.contains(&key) => {
                    for (k, v) in env_difference(&ws.env, &repo.env) {
                        ws.env_overrides.entry(k).or_insert(v);
                    }
                }
                Some(_) => {}
            }
        }
        if !terminals_on_repos {
            return;
        }
        for ws in &mut self.workspaces {
            let stored = |dir: &String| {
                let key = ws.repo_key(dir)?;
                repo_terminals.iter().find(|(k, _)| *k == key)
            };
            // A home the repo section never held (a legacy remote, an entry
            // an older build added) keeps the workspace's own terminals.
            if ws.repos.first().and_then(stored).is_none() {
                continue;
            }
            let terminals: Vec<BottomTerminalConfig> = ws
                .repos
                .iter()
                .filter_map(stored)
                .flat_map(|(_, terminals)| terminals.iter().cloned())
                .collect();
            ws.bottom_terminals = terminals;
        }
    }

    /// The stored repo with `key`.
    pub fn repo(&self, key: &RepoKey) -> Option<&RepoConfig> {
        self.repos.iter().find(|repo| repo.key() == *key)
    }

    /// The env a tab or terminal of workspace `name` running in `cwd`
    /// gets (TRU-180): the env of the deepest repo it lists containing
    /// `cwd`, else of its home repo (every tab got the workspace's env
    /// before repos), with the workspace's overrides on top. A legacy
    /// remote workspace, or a home with no stored repo, uses the
    /// workspace's own `env`. An unknown workspace gets none, as before.
    pub fn workspace_env(&self, name: &str, cwd: Option<&Path>) -> HashMap<String, String> {
        let Some(ws) = self.workspaces.iter().find(|ws| ws.name == name) else {
            return HashMap::new();
        };
        let home = ws.home_dir();
        let dir = cwd
            .filter(|_| !ws.is_legacy_remote())
            .and_then(|cwd| {
                let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
                ws.repos
                    .iter()
                    .filter(|dir| {
                        let dir = Path::new(dir.as_str());
                        let canonical =
                            std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
                        cwd.starts_with(&canonical) || cwd.starts_with(dir)
                    })
                    .max_by_key(|dir| Path::new(dir.as_str()).components().count())
            })
            .map(String::as_str)
            .unwrap_or(home);
        let stored = |dir: &str| ws.repo_key(dir).and_then(|key| self.repo(&key));
        let base = match stored(dir) {
            Some(repo) => &repo.env,
            // A listed repo with nothing stored yet has no env of its own.
            None if dir != home => return ws.env_overrides.clone(),
            None => &ws.env,
        };
        layered_env(base, &ws.env_overrides)
    }

    /// Entries a TRU-180 build wrote whose `env` copy no longer matches
    /// what the repo model gives them (the copy was edited by hand), with
    /// the keys that differ. That copy is only for older builds: tabs get
    /// the repo's env and `env_overrides`, so edits belong there.
    pub fn stale_env_copies(&self) -> Vec<(String, Vec<String>)> {
        self.workspaces
            .iter()
            .filter(|ws| ws.home.is_some())
            .filter_map(|ws| {
                let repo = self.repo(&ws.repo_key(ws.home_dir())?)?;
                let layered = layered_env(&repo.env, &ws.env_overrides);
                let mut keys: Vec<String> = ws
                    .env
                    .keys()
                    .chain(layered.keys())
                    .filter(|key| ws.env.get(*key) != layered.get(*key))
                    .cloned()
                    .collect();
                keys.sort();
                keys.dedup();
                (!keys.is_empty()).then(|| (ws.name.clone(), keys))
            })
            .collect()
    }

    /// `workspaces.json` read fresh from disk with the repo model filled
    /// in; `None` when absent or unreadable, as `load`.
    pub fn load_normalized() -> Option<Self> {
        let mut file = Self::load()?;
        file.normalize_repos();
        Some(file)
    }

    pub fn load() -> Option<Self> {
        let bytes = std::fs::read(Self::file_path()).ok()?;
        let document = serde_json::from_slice(&bytes).ok()?;
        Some(Self::from_document(document))
    }

    pub fn load_for_startup(path: &Path) -> (Option<Self>, Option<String>) {
        let seed_warning = |error: &dyn std::fmt::Display| {
            format!(
                "Could not seed workspace UIDs in {}: {error}",
                path.display()
            )
        };
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return (None, None),
            Err(error) => return (None, Some(seed_warning(&error))),
        };
        let Ok(document) = serde_json::from_slice::<WorkspaceDocument>(&bytes) else {
            // The first runtime capture supplies the replacement for a damaged document.
            return (None, None);
        };
        // Old Iced builds drop config_extra on chat-workspace, remote-session,
        // and open-folder reopens. The next seed assigns those rows a new UID.
        let (document, warning) =
            match gitterm_core::workspace_document::commit(path, Some(&document), &document) {
                Ok(outcome) => {
                    if let Some(warning) = outcome.recovery_warning {
                        eprintln!("{warning}");
                    }
                    let warning = gitterm_core::workspace_document::startup_workspace_uid_warning(
                        path,
                        &outcome.document,
                    );
                    (outcome.document, warning)
                }
                Err(error) => (document, Some(seed_warning(&error))),
            };
        (Some(Self::from_document(document)), warning)
    }

    fn from_document(document: WorkspaceDocument) -> Self {
        Self {
            extra: document.extra.clone(),
            workspaces: document.workspaces.clone(),
            active_workspace: document.active_workspace,
            remote_sessions: document.remote_sessions.clone(),
            remote_agents: document.remote_agents.clone(),
            collapsed_repo_groups: document.collapsed_repo_groups.clone(),
            repos: document.repos.clone(),
            writer: std::sync::Arc::new(std::sync::Mutex::new(WorkspaceWriter {
                baseline: Some(document),
            })),
        }
    }

    #[cfg(test)]
    pub fn save(&self) {
        match self.try_save() {
            Ok(Some(warning)) | Err(warning) => eprintln!("{warning}"),
            Ok(None) => {}
        }
    }

    #[cfg(test)]
    pub fn try_save(&self) -> Result<Option<String>, String> {
        self.save_to(&Self::file_path(), false)
    }

    #[cfg(test)]
    pub fn save_to(&self, path: &Path, shutdown: bool) -> Result<Option<String>, String> {
        self.save_capture(path, shutdown, &[])
    }

    pub fn save_capture(
        &self,
        path: &Path,
        shutdown: bool,
        uid_slots: &[(usize, WorkspaceUidSlot)],
    ) -> Result<Option<String>, String> {
        self.writer
            .lock()
            .map_err(|_| "workspace writer poisoned".to_string())?
            .save(path, self, shutdown, uid_slots)
    }
}

fn save_shutdown_json(path: &Path, value: &impl serde::Serialize) -> Result<(), String> {
    let save = || -> Result<(), Box<dyn std::error::Error>> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(value)?;
        gitterm::merge_plan::write_atomically(path, &bytes)?;
        Ok(())
    };
    save().map_err(|error| format!("save {}: {error}", path.display()))
}

#[cfg(test)]
impl WorkspacesFile {
    pub fn save_for_shutdown(&self) -> Result<Option<String>, String> {
        self.save_to(&Self::file_path(), true)
    }
}

/// The last acknowledged capture, scoped to rows Iced owns. Unknown rows are
/// read fresh under the document lock on every save.
#[derive(Debug, Default)]
pub struct WorkspaceWriter {
    baseline: Option<WorkspaceDocument>,
}
impl WorkspaceWriter {
    fn save(
        &mut self,
        path: &Path,
        file: &WorkspacesFile,
        shutdown: bool,
        uid_slots: &[(usize, WorkspaceUidSlot)],
    ) -> Result<Option<String>, String> {
        use gitterm_core::workspace_document::{commit, commit_for_shutdown, repo_identity};
        let mut capture: WorkspaceDocument = serde_json::to_value(file)
            .and_then(serde_json::from_value)
            .map_err(|e| format!("encode workspace capture: {e}"))?;
        // A queued shutdown capture can precede the earlier save's acknowledgement.
        for (index, uid) in uid_slots {
            let row = &mut capture.workspaces[*index];
            if row.workspace_uid.is_none() {
                row.workspace_uid = uid.get().cloned();
            }
        }
        // Native repo capture rebuilds known settings. Preserve metadata from
        // the previously acknowledged records it owns.
        if let Some(baseline) = &self.baseline {
            let extras: HashMap<_, _> = baseline
                .repos
                .iter()
                .map(|repo| (repo_identity(repo), &repo.extra))
                .collect();
            for repo in &mut capture.repos {
                if let Some(extra) = extras.get(&repo_identity(repo)) {
                    for (key, value) in *extra {
                        repo.extra
                            .entry(key.clone())
                            .or_insert_with(|| value.clone());
                    }
                }
            }
        }
        if let Some(baseline) = &self.baseline {
            for (key, value) in &baseline.extra {
                capture
                    .extra
                    .entry(key.clone())
                    .or_insert_with(|| value.clone());
            }
        }
        let outcome = if shutdown {
            commit_for_shutdown(path, self.baseline.as_ref(), &capture)
        } else {
            commit(path, self.baseline.as_ref(), &capture)
        }
        .map_err(|e| e.to_string())?;
        let mut baseline = outcome.document;
        for (index, slot) in uid_slots {
            if slot.get().is_none() {
                if let Some(uid) = &baseline.workspaces[*index].workspace_uid {
                    let _ = slot.set(uid.clone());
                }
            }
        }
        // The merge appends unseen rows after the capture. Including those in
        // the next baseline would treat their absence as an intentional delete.
        baseline.workspaces.truncate(capture.workspaces.len());
        baseline.repos.truncate(capture.repos.len());
        self.baseline = Some(baseline);
        Ok(outcome.recovery_warning)
    }
}

impl RemoteSessionsFile {
    pub fn save_for_shutdown(&self) -> Result<(), String> {
        save_shutdown_json(&Self::file_path(), self)
    }

    pub fn file_path() -> PathBuf {
        global_config_dir().join("remotes.json")
    }

    pub fn load() -> Option<Self> {
        let path = Self::file_path();
        if path.exists() {
            let contents = std::fs::read_to_string(&path).ok()?;
            serde_json::from_str(&contents).ok()
        } else {
            None
        }
    }

    pub fn save(&self) {
        let path = Self::file_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, json);
        }
    }
}

/// Iced's read/write of the shared `RemoteAgentsFile` in its config dir.
pub trait RemoteAgentsFileStore: Sized {
    fn file_path() -> PathBuf;
    fn load() -> Option<Self>;
    fn save(&self);
    fn save_for_shutdown(&self) -> Result<(), String>;
}

impl RemoteAgentsFileStore for RemoteAgentsFile {
    fn save_for_shutdown(&self) -> Result<(), String> {
        gitterm_core::remote::connect::save_remote_agents(&global_config_dir(), self)
    }

    fn file_path() -> PathBuf {
        global_config_dir().join(gitterm_core::remote::config::REMOTE_AGENTS_FILE)
    }

    fn load() -> Option<Self> {
        let path = Self::file_path();
        if path.exists() {
            let contents = std::fs::read_to_string(&path).ok()?;
            serde_json::from_str(&contents).ok()
        } else {
            None
        }
    }

    fn save(&self) {
        if let Err(error) =
            gitterm_core::remote::connect::save_remote_agents(&global_config_dir(), self)
        {
            eprintln!("{error}");
        }
    }
}

#[cfg(test)]
#[path = "../tests/support/settings_characterization.rs"]
mod settings_characterization;

#[cfg(test)]
mod repo_action_compatibility {
    use super::*;
    use gitterm_core::{
        desktop_store::DesktopStore,
        workspace_config::{RepoEdit, WorkspaceTarget},
    };

    #[test]
    fn iced_reads_live_repo_edits_with_identical_bytes_and_writes_them_back() {
        if std::env::var_os("GITTERM_ICED_REPO_COMPAT_CHILD").is_none() {
            let temp = tempfile::tempdir().unwrap();
            let home = temp.path().canonicalize().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "config::repo_action_compatibility::iced_reads_live_repo_edits_with_identical_bytes_and_writes_them_back", "--nocapture"])
                .env("HOME", &home).env("GITTERM_V6_CONFIG_DIR", home.join("v6"))
                .env("GITTERM_ICED_REPO_COMPAT_CHILD", "1").env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", home.join("gitconfig"))
                .output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let root = global_config_dir();
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert!(root.is_absolute() && root.starts_with(&home));
        let main = home.join("repo");
        let extra = home.join("extra");
        for dir in [&main, &extra] {
            std::fs::create_dir_all(dir).unwrap();
            git2::Repository::init(dir).unwrap();
        }
        let mut iced: WorkspacesFile = serde_json::from_value(serde_json::json!({
            "active_workspace":0, "workspaces":[
                {"name":"Original","abbrev":"O","dir":main,"color":"blue","tabs":[],"env":{"ONE":"retained"}},
                {"name":"Closed","abbrev":"C","dir":home.join("closed"),"color":"red","tabs":[],"active":false}
            ]
        })).unwrap();
        iced.normalize_repos();
        iced.save_for_shutdown().unwrap();
        let mut iced = WorkspacesFile::load_normalized().unwrap();
        let store = DesktopStore::open(&root).unwrap();
        let apply = |iced: &WorkspacesFile, action: RepoEdit| {
            let core: gitterm_core::workspace_config::WorkspacesFile =
                serde_json::from_value(serde_json::to_value(iced).unwrap()).unwrap();
            let target = WorkspaceTarget::of(&core.workspaces[0]);
            store
                .try_edit_workspaces(move |file| file.edit_repo(&target, action))
                .wait()
                .unwrap();
        };
        let assert_bytes = |expected: &WorkspacesFile| {
            let bytes = std::fs::read(WorkspacesFile::file_path()).unwrap();
            // The actual Iced consumer, including its restore normalization.
            let loaded = WorkspacesFile::load_normalized().unwrap();
            assert_eq!(serde_json::to_vec_pretty(expected).unwrap(), bytes);
            assert_eq!(serde_json::to_vec_pretty(&loaded).unwrap(), bytes);
            loaded.save_for_shutdown().unwrap();
            assert_eq!(std::fs::read(WorkspacesFile::file_path()).unwrap(), bytes);
        };
        apply(&iced, RepoEdit::Rename("  Renamed  ".into()));
        iced.workspaces[0].name = "Renamed".into();
        assert_bytes(&iced);
        apply(
            &iced,
            RepoEdit::Add {
                dir: extra.clone(),
                detected_command: Some("cargo run".into()),
            },
        );
        iced.workspaces[0]
            .repos
            .push(extra.to_string_lossy().into_owned());
        iced.workspaces[0]
            .repos_added
            .push(extra.to_string_lossy().into_owned());
        iced.repos.insert(
            1,
            RepoConfig {
                extra: Default::default(),
                dir: extra.to_string_lossy().into_owned(),
                location: None,
                run_command: Some("cargo run".into()),
                env: HashMap::new(),
                bottom_terminals: vec![],
            },
        );
        assert_bytes(&iced);
        apply(
            &iced,
            RepoEdit::RunCommand {
                dir: main.clone(),
                draft: " npm run dev ".into(),
            },
        );
        iced.repos[0].run_command = Some("npm run dev".into());
        iced.workspaces[0].run_command = Some("npm run dev".into());
        assert_bytes(&iced);
        apply(&iced, RepoEdit::Remove(vec![extra.clone()]));
        iced.workspaces[0].repos.retain(|d| Path::new(d) != extra);
        iced.workspaces[0].repos_added.clear();
        iced.workspaces[0]
            .repos_removed
            .push(extra.to_string_lossy().into_owned());
        iced.repos.retain(|r| Path::new(&r.dir) != extra);
        assert_bytes(&iced);
        // Iced writes its own edit; a fresh GPUI owner reads that exact command.
        drop(store);
        iced.repos[0].run_command = Some("cargo test".into());
        iced.workspaces[0].run_command = Some("cargo test".into());
        iced.save_for_shutdown().unwrap();
        let store = DesktopStore::open(&root).unwrap();
        let gitterm_core::desktop_store::LoadState::Valid(file) =
            store.snapshot().wait().unwrap().workspaces.loaded
        else {
            panic!("GPUI reads Iced")
        };
        assert_eq!(file.repos[0].run_command.as_deref(), Some("cargo test"));
        let before = std::fs::read(WorkspacesFile::file_path()).unwrap();
        store.drain().wait().unwrap();
        assert_eq!(std::fs::read(WorkspacesFile::file_path()).unwrap(), before);
    }
}

#[cfg(test)]
mod stage_a_tests {
    use super::*;

    #[test]
    fn workspace_uid_iced_startup_reloads_the_committed_baseline() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        std::fs::write(
            &path,
            br#"{"active_workspace":0,"workspaces":[
                {"name":"Fixture","abbrev":"F","dir":"/fixture/repo","color":"blue","tabs":[]},
                {"name":"Closed","abbrev":"C","dir":"/fixture/repo","color":"blue","tabs":[],"active":false}
            ]}"#,
        )
        .unwrap();
        let (loaded, warning) = WorkspacesFile::load_for_startup(&path);
        assert_eq!(warning, None);
        let mut loaded = loaded.unwrap();
        let uid = loaded.workspaces[0].workspace_uid.clone().unwrap();
        let closed_uid = loaded.workspaces[1].workspace_uid.clone().unwrap();
        assert_ne!(uid, closed_uid);
        loaded.workspaces[0].name = "Renamed".into();
        loaded.save_to(&path, false).unwrap();
        let disk: WorkspaceDocument =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(disk.workspaces.len(), 2);
        assert_eq!(disk.workspaces[0].name, "Renamed");
        assert_eq!(
            disk.workspaces[0].workspace_uid.as_deref(),
            Some(uid.as_str())
        );
        assert_eq!(
            disk.workspaces[1].workspace_uid.as_deref(),
            Some(closed_uid.as_str())
        );
    }

    #[test]
    fn workspace_uid_iced_startup_keeps_unseeded_baseline_on_write_failure() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let bytes = br#"{"active_workspace":0,"workspaces":[
            {"name":"Fixture","abbrev":"F","dir":"/fixture/repo","color":"blue","tabs":[]}
        ]}"#;
        std::fs::write(&path, bytes).unwrap();
        let blocked_lock = root
            .path()
            .join(gitterm_core::workspace_document::LOCK_FILE);
        std::fs::create_dir(&blocked_lock).unwrap();

        let (file, warning) = WorkspacesFile::load_for_startup(&path);
        let warning = warning.unwrap();
        assert!(warning.contains("Could not seed workspace UIDs"));
        assert!(warning.contains("workspaces.json"));
        assert!(warning.contains("regular file"));
        let mut file = file.unwrap();
        assert!(file.workspaces[0].workspace_uid.is_none());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);

        std::fs::remove_dir(blocked_lock).unwrap();
        file.workspaces[0].name = "Renamed".into();
        assert_eq!(file.save_to(&path, false).unwrap(), None);
        let disk: WorkspaceDocument =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(disk.workspaces.len(), 1);
        assert_eq!(disk.workspaces[0].name, "Renamed");
        assert!(disk.workspaces[0].workspace_uid.is_some());
    }

    #[test]
    fn workspace_uid_iced_queued_capture_adopts_the_first_save_uid() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let first: WorkspacesFile = serde_json::from_str(
            r#"{"active_workspace":0,"workspaces":[
                {"name":"Fixture","abbrev":"F","dir":"/fixture/repo","color":"blue","tabs":[]}
            ]}"#,
        )
        .unwrap();
        let mut queued = first.clone();
        queued.workspaces[0].name = "Renamed".into();
        let slots = [(0, WorkspaceUidSlot::default())];
        first.save_capture(&path, false, &slots).unwrap();
        let uid = slots[0].1.get().unwrap();
        queued.save_capture(&path, true, &slots).unwrap();
        let disk: WorkspaceDocument =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(disk.workspaces.len(), 1);
        assert_eq!(disk.workspaces[0].name, "Renamed");
        assert_eq!(disk.workspaces[0].workspace_uid.as_ref(), Some(uid));
    }

    #[test]
    fn stage_a_iced_retains_unobserved_rows_and_extras() {
        if std::env::var_os("GITTERM_STAGE_A_CHILD").is_none() {
            let temp = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "config::stage_a_tests::stage_a_iced_retains_unobserved_rows_and_extras",
                    "--nocapture",
                ])
                .env("GITTERM_V6_CONFIG_DIR", temp.path().canonicalize().unwrap())
                .env("GITTERM_STAGE_A_CHILD", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let path = WorkspacesFile::file_path();
        let row = |name: &str| serde_json::json!({"name":name,"abbrev":"F","dir":format!("/fixture/{name}"),"color":"blue","tabs":[{"dir":"/fixture","session_uid":name,"future_tab":true}],"future_workspace":true,"bottom_terminals":[{"dir":"/fixture","future_bottom":true}]});
        let mut raw = serde_json::json!({"active_workspace":0,"future_document":true,"workspaces":[row("known"),row("deleted")]});
        std::fs::write(&path, raw.to_string()).unwrap();
        let mut writer = WorkspacesFile::load().unwrap();
        raw["workspaces"][0]["abbrev"] = "disk".into();
        raw["future_external_document"] = true.into();
        raw["workspaces"]
            .as_array_mut()
            .unwrap()
            .push(row("inserted"));
        raw["repos"] = serde_json::json!([{"dir":"/fixture/inserted","env":{"FIXTURE":"keep"},"future_repo":true}]);
        std::fs::write(&path, raw.to_string()).unwrap();
        writer.workspaces.remove(1);
        writer.workspaces[0].abbrev = "writer".into();
        writer.save_for_shutdown().unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["workspaces"].as_array().unwrap().len(), 2);
        assert_eq!(saved["future_document"], true);
        assert_eq!(saved["future_external_document"], true);
        assert_eq!(saved["workspaces"][1]["name"], "inserted");
        assert_eq!(saved["workspaces"][0]["abbrev"], "writer");
        assert_eq!(saved["workspaces"][0]["future_workspace"], true);
        assert_eq!(saved["workspaces"][0]["tabs"][0]["future_tab"], true);
        assert_eq!(
            saved["workspaces"][0]["bottom_terminals"][0]["future_bottom"],
            true
        );
        writer.try_save().unwrap();
        let again: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            again["workspaces"].as_array().unwrap().len(),
            2,
            "retained unmounted rows survive later captures"
        );
        assert_eq!(again["repos"][0]["future_repo"], true);
        assert_eq!(again["repos"][0]["env"]["FIXTURE"], "keep");
        let mut edited = again;
        edited["workspaces"][1]["abbrev"] = "other-writer".into();
        edited["repos"][0]["env"]["FIXTURE"] = "other-writer".into();
        std::fs::write(&path, edited.to_string()).unwrap();
        writer.try_save().unwrap();
        let mut edited: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(edited["workspaces"][1]["abbrev"], "other-writer");
        assert_eq!(edited["repos"][0]["env"]["FIXTURE"], "other-writer");

        edited["workspaces"].as_array_mut().unwrap().remove(1);
        edited["repos"].as_array_mut().unwrap().clear();
        std::fs::write(&path, edited.to_string()).unwrap();
        writer.try_save().unwrap();
        let saved = WorkspacesFile::load().unwrap();
        assert_eq!(saved.workspaces.len(), 1);
        assert!(saved.repos.is_empty());
    }
}

#[cfg(test)]
mod stage_a_lock_tests {
    use super::*;
    use gitterm_core::{state_lock::StateLock, workspace_document::LOCK_FILE};
    use std::time::{Duration, Instant};

    #[test]
    fn iced_timeout_keeps_baseline_and_next_save_and_shutdown_retry() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let mut file: WorkspacesFile =
            serde_json::from_value(serde_json::json!({"active_workspace":0,"workspaces":[]}))
                .unwrap();
        file.save_to(&path, false).unwrap();
        let before = std::fs::read(&path).unwrap();
        file.active_workspace = 5;
        let lock = StateLock::acquire_named(root.path(), LOCK_FILE).unwrap();
        let start = Instant::now();
        assert!(file.save_to(&path, false).unwrap_err().contains("busy"));
        assert!(start.elapsed() >= Duration::from_secs(2));
        assert!(start.elapsed() < Duration::from_secs(4));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(
            file.writer
                .lock()
                .unwrap()
                .baseline
                .as_ref()
                .unwrap()
                .active_workspace,
            0
        );
        drop(lock);
        file.save_to(&path, false).unwrap();
        assert_eq!(
            file.writer
                .lock()
                .unwrap()
                .baseline
                .as_ref()
                .unwrap()
                .active_workspace,
            5
        );
        file.active_workspace = 6;
        let lock = StateLock::acquire_named(root.path(), LOCK_FILE).unwrap();
        let path_copy = path.clone();
        let (sent, received) = std::sync::mpsc::channel();
        let join = std::thread::spawn(move || {
            sent.send(file.save_to(&path_copy, true)).unwrap();
        });
        assert!(received.recv_timeout(Duration::from_millis(2200)).is_err());
        drop(lock);
        received
            .recv_timeout(Duration::from_secs(4))
            .unwrap()
            .unwrap();
        join.join().unwrap();
        let disk: WorkspacesFile = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(disk.active_workspace, 6);
    }
}
