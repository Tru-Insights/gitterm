use super::{browser, work};
use crate::agentd::{
    stage4::{
        floor::Stage4Floor,
        host::DesktopSource,
        receipt::{self, ReceiptState},
    },
    state_handoff,
};
use gitterm_core::state_lock::StateLock;
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    time::{Duration, Instant},
};

struct Fixture {
    _temp: tempfile::TempDir,
    source: DesktopSource,
    lock: StateLock,
    floor: Stage4Floor,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let source = root.join("desktop");
        let agent = root.join("agent");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&agent).unwrap();
        let source = DesktopSource {
            identity: state_handoff::source_identity(&source).unwrap(),
            root: source,
        };
        let floor = Stage4Floor::load(&agent);
        let lock = StateLock::acquire_named_in_existing_root(&agent, ".stage4-state.lock").unwrap();
        Self {
            _temp: temp,
            source,
            lock,
            floor,
        }
    }

    fn source(&self, name: &str) -> PathBuf {
        self.source.root.join(name)
    }

    fn destination(&self, name: &str) -> PathBuf {
        self.lock.root().join(name)
    }
}

#[test]
fn import_r_archives_sources() {
    let fixture = Fixture::new();
    let watch = br#"{"prs":{},"unknown":{"entry":true}}"#;
    fs::write(fixture.source("pr-watch.json"), watch).unwrap();
    let prepared = work::Pending::precopy(&fixture.lock, &fixture.source).unwrap();
    assert!(!fixture.destination("pr-watch.json").exists());
    let active = prepared
        .activate(&fixture.lock, &fixture.source, &fixture.floor)
        .unwrap();
    assert!(fixture.source("pr-watch.json").exists());
    work::archive(&fixture.lock, active.clone()).unwrap();
    let archived = fixture
        .source("stage6-archive")
        .join(&active.id)
        .join("pr-watch.json");
    assert_eq!(fs::read(archived).unwrap(), watch);
    assert_eq!(
        fs::read(fixture.destination("pr-watch.json")).unwrap(),
        watch
    );
    assert!(!fixture.source("pr-watch.json").exists());
    assert!(
        fixture.floor.is_active("r")
            && fixture.floor.is_active("f")
            && fixture.floor.is_active("l")
    );
}

#[cfg(target_os = "macos")]
#[test]
fn stage6_resumes_after_a_restart_changed_the_device_number() {
    let fixture = Fixture::new();
    let watch = br#"{"prs":{}}"#;
    fs::write(fixture.source("pr-watch.json"), watch).unwrap();
    let mut active = work::Pending::precopy(&fixture.lock, &fixture.source)
        .unwrap()
        .activate(&fixture.lock, &fixture.source, &fixture.floor)
        .unwrap();
    let (device, inode) = fixture.source.identity.unwrap();
    active.source_identity = Some((device + 2, inode + 1));
    receipt::save(&fixture.lock, &active).unwrap();
    assert!(super::startup_roots(&fixture.source.root, fixture.lock.root()).is_err());
    assert!(work::archive(&fixture.lock, active.clone()).is_err());
    assert_eq!(fs::read(fixture.source("pr-watch.json")).unwrap(), watch);

    active.source_identity = Some((device + 2, inode));
    receipt::save(&fixture.lock, &active).unwrap();
    let (root, _) = super::startup_roots(&fixture.source.root, fixture.lock.root()).unwrap();
    assert_eq!(root, fixture.lock.root());
    work::archive(&fixture.lock, active.clone()).unwrap();
    let archive = fixture.source("stage6-archive").join(&active.id);
    assert_eq!(fs::read(archive.join("pr-watch.json")).unwrap(), watch);
    assert!(!fixture.source("pr-watch.json").exists());
}

#[test]
fn rfl_waits_for_f() {
    let fixture = Fixture::new();
    fs::write(fixture.source("pr-watch.json"), b"{}").unwrap();
    std::os::unix::fs::symlink(fixture.source("missing"), fixture.source("chat-meta")).unwrap();
    assert!(work::Pending::precopy(&fixture.lock, &fixture.source).is_err());
    assert_eq!(
        receipt::load(&fixture.lock, "r").unwrap().unwrap().state,
        ReceiptState::Staged
    );
    assert!(work::active(fixture.lock.root(), "rfl", &fixture.source)
        .unwrap()
        .is_none());
    assert!(fixture.source("pr-watch.json").exists());
    fs::remove_file(fixture.source("chat-meta")).unwrap();
    work::Pending::precopy(&fixture.lock, &fixture.source)
        .unwrap()
        .activate(&fixture.lock, &fixture.source, &fixture.floor)
        .unwrap();
    assert!(work::active(fixture.lock.root(), "rfl", &fixture.source)
        .unwrap()
        .is_some());
}

#[test]
fn rfl_crash_points() {
    let fixture = Fixture::new();
    fs::write(fixture.source("pr-watch.json"), b"before").unwrap();
    work::Pending::precopy(&fixture.lock, &fixture.source).unwrap();
    let staged = receipt::load(&fixture.lock, "r").unwrap().unwrap();
    let stage = work::stage_directory(&fixture.lock, "r", &staged.id).unwrap();
    work::rename(
        &stage.join("pr-watch.json"),
        &fixture.destination("pr-watch.json"),
    )
    .unwrap();
    fixture
        .floor
        .raise_all(&fixture.lock, &["r", "f", "l"])
        .unwrap();
    assert!(work::active(fixture.lock.root(), "rfl", &fixture.source)
        .unwrap()
        .is_none());
    let (root, _) = super::startup_roots(&fixture.source.root, fixture.lock.root()).unwrap();
    assert_eq!(root, fixture.source.root);
    assert_eq!(
        fs::read(fixture.source("pr-watch.json")).unwrap(),
        b"before"
    );
    fs::write(fixture.source("pr-watch.json"), b"after").unwrap();
    work::Pending::precopy(&fixture.lock, &fixture.source)
        .unwrap()
        .activate(&fixture.lock, &fixture.source, &fixture.floor)
        .unwrap();
    let active = work::active(fixture.lock.root(), "rfl", &fixture.source)
        .unwrap()
        .unwrap();
    let (root, _) = super::startup_roots(&fixture.source.root, fixture.lock.root()).unwrap();
    assert_eq!(root, fixture.lock.root());
    assert_eq!(
        fs::read(fixture.destination("pr-watch.json")).unwrap(),
        b"after"
    );
    assert!(fixture.source("pr-watch.json").exists());
    work::archive(&fixture.lock, active.clone()).unwrap();
    work::archive(&fixture.lock, active.clone()).unwrap();
    assert!(!fixture.source("pr-watch.json").exists());
}

#[test]
fn stage6_restarts_after_each_work_and_browser_publication() {
    fn finish(lock: &StateLock, source: &DesktopSource) -> state_handoff::Result<()> {
        let floor = Stage4Floor::load(lock.root());
        let active = match work::active(lock.root(), "rfl", source)? {
            Some(active) => active,
            None => work::Pending::precopy(lock, source)?.activate(lock, source, &floor)?,
        };
        work::archive(lock, active)?;
        browser::activate_after_release(lock, source, &floor, |_| Ok(()))?;
        Ok(())
    }

    let files = [
        ("pr-watch.json", r#"{"prs":{},"fixture":1}"#),
        ("pr-actions.json", r#"{"fixture":2}"#),
        ("pr-deliveries.json", r#"{"fixture":3}"#),
        ("github-accounts.json", r#"{"example":"fixture"}"#),
        (
            "merge-plans/fixture.json",
            r#"{"root_chat_id":"fixture","entries":[]}"#,
        ),
        ("chat-meta/claude-fixture.json", r#"{"fixture":4}"#),
        ("worker-pr-scans/fixture", ""),
        ("plan-limits.json", r#"{"fixture":5}"#),
        ("browser.json", r#"{"fixture":6}"#),
        ("browser-profile/sample", "profile"),
        ("recordings/sample", "recording"),
    ];
    // Each run stops at a later publication from the same production path.
    // The first uninterrupted run establishes the end of the sequence.
    for number in 1..=100 {
        let Fixture {
            _temp,
            source,
            lock,
            floor: _,
        } = Fixture::new();
        let agent = lock.root().to_path_buf();
        for (name, bytes) in files {
            let path = source.root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        let attempted = super::test_write::after(number, || finish(&lock, &source));
        let interrupted = match attempted {
            Err(state_handoff::HandoffError::Uncertain(message))
                if message.starts_with("fixture stopped after publishing") =>
            {
                true
            }
            Ok(()) => false,
            other => panic!("publication {number}: {other:?}"),
        };
        drop(lock);
        let roots = super::startup_roots(&source.root, &agent).unwrap();
        for (name, committed, selected) in [
            (
                "rfl",
                work::active(&agent, "rfl", &source).unwrap().is_some(),
                roots.0,
            ),
            (
                "b",
                work::active(&agent, "b", &source).unwrap().is_some(),
                roots.1,
            ),
        ] {
            assert_eq!(
                selected.as_path(),
                if committed {
                    agent.as_path()
                } else {
                    source.root.as_path()
                },
                "{name}, publication {number}"
            );
        }
        let lock = StateLock::acquire_named_in_existing_root(&agent, ".stage4-state.lock").unwrap();
        finish(&lock, &source)
            .unwrap_or_else(|error| panic!("restart after publication {number}: {error}"));
        assert_eq!(
            super::startup_roots(&source.root, &agent).unwrap(),
            (agent.clone(), agent.clone())
        );
        for (name, bytes) in files {
            assert_eq!(
                fs::read(agent.join(name)).unwrap(),
                bytes.as_bytes(),
                "{name}, publication {number}"
            );
        }
        let receipt = work::active(&agent, "rfl", &source).unwrap().unwrap();
        assert_eq!(receipt.extra["archived"], true);
        for (name, bytes) in &files[..5] {
            assert_eq!(
                fs::read(
                    source
                        .root
                        .join("stage6-archive")
                        .join(&receipt.id)
                        .join(name)
                )
                .unwrap(),
                bytes.as_bytes()
            );
            assert!(!source.root.join(name).exists());
        }
        if !interrupted {
            assert!(
                number > 30,
                "the fixture must cover staging, installs, floor, commits and archive"
            );
            return;
        }
    }
    panic!("publication sequence did not end");
}

#[test]
fn stage6_second_run_noop() {
    use std::os::unix::fs::PermissionsExt as _;
    let fixture = Fixture::new();
    fs::write(fixture.source("pr-watch.json"), b"{}\n").unwrap();
    let active = work::Pending::precopy(&fixture.lock, &fixture.source)
        .unwrap()
        .activate(&fixture.lock, &fixture.source, &fixture.floor)
        .unwrap();
    work::archive(&fixture.lock, active).unwrap();
    fs::set_permissions(&fixture.source.root, fs::Permissions::from_mode(0o000)).unwrap();
    let active = work::active(fixture.lock.root(), "rfl", &fixture.source)
        .unwrap()
        .unwrap();
    work::archive(&fixture.lock, active).unwrap();
    assert_eq!(
        fs::read(fixture.destination("pr-watch.json")).unwrap(),
        b"{}\n"
    );
    fs::set_permissions(&fixture.source.root, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn f_hold_copies_only_changes() {
    move_601_facts();
}

// Every file is synced, so the parallel suite's own disk writes count here.
#[test]
#[ignore = "end-to-end ceiling: run alone in the release gate"]
fn f_move_stays_under_the_ceiling() {
    let all = move_601_facts();
    eprintln!("601-file move: {all:?}");
    assert!(all < Duration::from_secs(10), "{all:?}");
}

/// Moves 601 facts, editing one while they are held, and returns the time from
/// the start of the pre-copy to the end of the move.
fn move_601_facts() -> Duration {
    let fixture = Fixture::new();
    let facts = fixture.source("chat-meta");
    fs::create_dir(&facts).unwrap();
    for index in 0..601 {
        fs::write(facts.join(format!("claude-{index}.json")), b"{}").unwrap();
    }
    let all = Instant::now();
    let prepared = work::Pending::precopy(&fixture.lock, &fixture.source).unwrap();
    let f = receipt::load(&fixture.lock, "f").unwrap().unwrap();
    let stage = work::stage_directory(&fixture.lock, "f", &f.id)
        .unwrap()
        .join("chat-meta");
    let before: Vec<_> = (0..601)
        .map(|index| {
            fs::metadata(stage.join(format!("claude-{index}.json")))
                .unwrap()
                .ino()
        })
        .collect();
    fs::write(facts.join("claude-42.json"), br#"{"new":true}"#).unwrap();
    let held = Instant::now();
    prepared
        .activate(&fixture.lock, &fixture.source, &fixture.floor)
        .unwrap();
    assert!(
        held.elapsed() < Duration::from_secs(2),
        "{:?}",
        held.elapsed()
    );
    let all = all.elapsed();
    for (index, inode) in before.into_iter().enumerate() {
        let path = fixture
            .destination("chat-meta")
            .join(format!("claude-{index}.json"));
        assert_eq!(fs::metadata(&path).unwrap().ino() == inode, index != 42);
    }
    all
}

#[test]
fn accounts_edit_conflict() {
    let fixture = Fixture::new();
    fs::write(fixture.source("github-accounts.json"), b"{}").unwrap();
    let prepared = work::Pending::precopy(&fixture.lock, &fixture.source).unwrap();
    fs::write(
        fixture.source("github-accounts.json"),
        br#"{"repo":"owner"}"#,
    )
    .unwrap();
    assert!(prepared
        .activate(&fixture.lock, &fixture.source, &fixture.floor)
        .is_err());
    assert!(!fixture.floor.is_active("r"));
    let prepared = work::Pending::precopy(&fixture.lock, &fixture.source).unwrap();
    prepared
        .activate(&fixture.lock, &fixture.source, &fixture.floor)
        .unwrap();
    assert_eq!(
        fs::read(fixture.destination("github-accounts.json")).unwrap(),
        br#"{"repo":"owner"}"#
    );
}

#[test]
fn import_f_keeps_unknown_and_corrupt_and_imports_l() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.source("chat-meta")).unwrap();
    let mut fact = serde_json::to_value(gitterm_core::chat_facts::ChatFacts::default()).unwrap();
    fact["future"] = serde_json::json!({"unknown":true});
    let encoded = serde_json::to_vec(&fact).unwrap();
    fs::write(fixture.source("chat-meta/claude-first.json"), &encoded).unwrap();
    fs::write(fixture.source("chat-meta/claude-corrupt.json"), b"corrupt").unwrap();
    fs::write(
        fixture.source("plan-limits.json"),
        br#"{"pin":null,"unknown":{"key":"value"}}"#,
    )
    .unwrap();
    fs::create_dir(fixture.source("chat-meta.bak-issue-keys-test")).unwrap();
    fs::write(
        fixture.source("chat-meta.bak-issue-keys-test/backup"),
        b"historical",
    )
    .unwrap();
    work::Pending::precopy(&fixture.lock, &fixture.source)
        .unwrap()
        .activate(&fixture.lock, &fixture.source, &fixture.floor)
        .unwrap();
    assert_eq!(
        fs::read(fixture.destination("chat-meta/claude-first.json")).unwrap(),
        encoded
    );
    assert_eq!(
        fs::read(fixture.destination("chat-meta/claude-corrupt.json")).unwrap(),
        b"corrupt"
    );
    let f = receipt::load(&fixture.lock, "f").unwrap().unwrap();
    assert!(f
        .notes
        .iter()
        .any(|note| note.ends_with("claude-corrupt.json")));
    assert_eq!(
        fs::read(fixture.destination("plan-limits.json")).unwrap(),
        fs::read(fixture.source("plan-limits.json")).unwrap()
    );
    assert_eq!(
        fs::read(fixture.destination("stage6-recovery/chat-meta.bak-issue-keys-test/backup"))
            .unwrap(),
        b"historical"
    );
}

#[test]
fn import_f_keeps_worker_pr_scan_markers() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.source("worker-pr-scans")).unwrap();
    fs::write(fixture.source("worker-pr-scans/finished"), b"").unwrap();
    let pending = work::Pending::precopy(&fixture.lock, &fixture.source).unwrap();
    fs::write(fixture.source("worker-pr-scans/finished-during-copy"), b"").unwrap();
    pending
        .activate(&fixture.lock, &fixture.source, &fixture.floor)
        .unwrap();
    for name in ["finished", "finished-during-copy"] {
        let marker = format!("worker-pr-scans/{name}");
        assert_eq!(fs::read(fixture.destination(&marker)).unwrap(), b"");
        assert!(fixture.source(&marker).is_file());
    }
}

#[test]
#[ignore = "manual Stage 6 pre-copy timing on the host filesystem"]
fn precopy_920_small_files() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.source("chat-meta")).unwrap();
    fs::create_dir(fixture.source("worker-pr-scans")).unwrap();
    let fact = serde_json::to_vec(&gitterm_core::chat_facts::ChatFacts::default()).unwrap();
    for id in 0..900 {
        fs::write(
            fixture.source(&format!("chat-meta/claude-{id}.json")),
            &fact,
        )
        .unwrap();
    }
    for id in 0..20 {
        fs::write(fixture.source(&format!("worker-pr-scans/{id}")), b"").unwrap();
    }
    let start = Instant::now();
    work::Pending::precopy(&fixture.lock, &fixture.source).unwrap();
    eprintln!(
        "Stage 6 pre-copy of 920 files: {:.3}s",
        start.elapsed().as_secs_f64()
    );
}

#[test]
fn import_b_rename() {
    let fixture = Fixture::new();
    let profile = fixture.source("browser-profile");
    let recordings = fixture.source("recordings");
    fs::create_dir(&profile).unwrap();
    fs::create_dir(&recordings).unwrap();
    fs::write(fixture.source("browser.json"), b"{}").unwrap();
    let profile_inode = fs::metadata(&profile).unwrap().ino();
    let recordings_inode = fs::metadata(&recordings).unwrap().ino();
    let first = browser::activate(&fixture.lock, &fixture.source, &fixture.floor).unwrap();
    assert_eq!(
        fs::metadata(fixture.destination("browser-profile"))
            .unwrap()
            .ino(),
        profile_inode
    );
    assert_eq!(
        fs::metadata(fixture.destination("recordings"))
            .unwrap()
            .ino(),
        recordings_inode
    );
    assert_eq!(
        fs::read(fixture.destination("browser.json")).unwrap(),
        b"{}"
    );
    assert!(!profile.exists() && !recordings.exists());
    assert!(fixture.source("browser.json").is_file());
    assert_eq!(
        browser::activate(&fixture.lock, &fixture.source, &fixture.floor).unwrap(),
        first
    );
}

#[test]
fn import_b_waits_for_chrome_and_resumes_after_rename() {
    let fixture = Fixture::new();
    let profile = fixture.source("browser-profile");
    fs::create_dir(&profile).unwrap();
    let inode = fs::metadata(&profile).unwrap().ino();
    let refusal =
        browser::activate_after_release(&fixture.lock, &fixture.source, &fixture.floor, |path| {
            assert_eq!(path, profile);
            Err(work::bad("Close the GitTerm browser to finish moving it"))
        })
        .unwrap_err();
    assert!(refusal.to_string().contains("Close the GitTerm browser"));
    assert!(super::browser_is_staged(fixture.lock.root()).unwrap());
    assert!(!fixture.floor.is_active("b"));
    let installed = fixture.destination("browser-profile");
    fs::rename(&profile, &installed).unwrap();
    browser::activate_after_release(&fixture.lock, &fixture.source, &fixture.floor, |path| {
        assert_eq!(path, installed);
        Ok(())
    })
    .unwrap();
    assert_eq!(fs::metadata(&installed).unwrap().ino(), inode);
    assert!(fixture.floor.is_active("b"));
}

#[test]
fn import_b_resumes_with_renumbered_devices_and_refuses_replacement() {
    let fixture = Fixture::new();
    let profile = fixture.source("browser-profile");
    let installed = fixture.destination("browser-profile");
    let recordings = fixture.source("recordings");
    fs::create_dir(&profile).unwrap();
    fs::create_dir(&recordings).unwrap();
    browser::activate_after_release(&fixture.lock, &fixture.source, &fixture.floor, |_| {
        Err(work::bad("profile busy"))
    })
    .unwrap_err();
    let mut saved = receipt::load(&fixture.lock, "b").unwrap().unwrap();
    let profile_info = fs::metadata(&profile).unwrap();
    let recordings_info = fs::metadata(&recordings).unwrap();
    saved.extra.insert(
        "moves".into(),
        serde_json::json!({
            "browser-profile": [profile_info.dev() + 1, profile_info.ino()],
            "recordings": [recordings_info.dev() + 1, recordings_info.ino()],
        }),
    );
    receipt::save(&fixture.lock, &saved).unwrap();
    fs::rename(&profile, &installed).unwrap();
    // Keep the original directory allocated so the replacement has a
    // different inode, even on a filesystem that reuses freed inodes.
    let original = fixture.source("original-recordings");
    fs::rename(&recordings, &original).unwrap();
    fs::create_dir(&recordings).unwrap();
    let error =
        browser::activate_after_release(&fixture.lock, &fixture.source, &fixture.floor, |_| Ok(()))
            .unwrap_err();
    assert!(error.to_string().contains("recordings"), "{error}");
    assert!(!fixture.floor.is_active("b"));
    fs::remove_dir(&recordings).unwrap();
    fs::rename(&original, &recordings).unwrap();
    browser::activate_after_release(&fixture.lock, &fixture.source, &fixture.floor, |_| Ok(()))
        .unwrap();
    assert_eq!(fs::metadata(&installed).unwrap().ino(), profile_info.ino());
    assert_eq!(
        fs::metadata(fixture.destination("recordings"))
            .unwrap()
            .ino(),
        recordings_info.ino()
    );
    assert!(fixture.floor.is_active("b"));
}

#[tokio::test]
async fn root_switch_atomic_and_task_commands_continue() {
    use crate::agentd::{
        claude_chats::ClaudeChatRegistry, local_host::LocalHost, sessions::SessionManager,
        stage4::host::Stage4Host, task_host::AgentTaskHost,
    };
    use gitterm_core::{
        chats::ChatBackend,
        plan_limits::{PlanLimitsFile, Provider, RoutingPin},
        remote::protocol::v6::{
            host_action_request::Action, HostActionRequest, SetRoutingPinAction,
        },
        task_mcp::{ListTasksRequest, TaskControlOperation},
    };
    use std::sync::Arc;
    let fixture = Fixture::new();
    drop(fixture.lock);
    let root = fixture._temp.path().canonicalize().unwrap().join("agent");
    let floor = Arc::new(Stage4Floor::load(&root));
    let stage4 = Stage4Host::open(&root, floor.clone()).unwrap();
    let chats = ClaudeChatRegistry::new(Default::default());
    let local = LocalHost::new(&chats, &root, "transfer fixture".into()).unwrap();
    let owner = AgentTaskHost::start(
        &fixture.source.root,
        &root,
        Arc::new(SessionManager::default()),
        &local,
    )
    .unwrap();
    assert_eq!(
        owner.chat_facts_dir(),
        fixture.source.root.join("chat-meta")
    );
    let until = chrono::Utc::now().timestamp() + 3600;
    let action = |provider| HostActionRequest {
        action: Some(Action::SetRoutingPin(SetRoutingPinAction {
            pin_json: serde_json::to_string(&RoutingPin { provider, until }).unwrap(),
        })),
    };
    owner.action(action(Provider::Claude)).await.unwrap();
    let (activation, listed) = tokio::join!(
        owner.activate_work(stage4, fixture.source.clone()),
        owner.control(
            None,
            TaskControlOperation::List(ListTasksRequest {
                include_archived: false
            })
        ),
    );
    activation.unwrap();
    listed.unwrap();
    owner.action(action(Provider::Codex)).await.unwrap();
    assert_eq!(
        PlanLimitsFile::load(&fixture.source.root.join("plan-limits.json")).pin,
        Some(RoutingPin {
            provider: Provider::Claude,
            until
        })
    );
    assert_eq!(
        PlanLimitsFile::load(&root.join("plan-limits.json"))
            .pin
            .unwrap()
            .provider,
        Provider::Codex
    );
    let fact =
        gitterm_core::chat_facts::facts_path(&owner.chat_facts_dir(), ChatBackend::Claude, "new")
            .unwrap();
    assert!(fact.starts_with(&root));
    assert!(floor.is_active("r"));
    owner.shutdown().await.unwrap();
}
