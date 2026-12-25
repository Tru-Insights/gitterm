use super::*;
use notify::event::{AccessMode, DataChange, ModifyKind};

fn layout(home: &Path, config: &Path) {
    for path in [
        home.join(".claude/projects"),
        home.join(".codex/sessions"),
        home.join(".pi/agent/sessions"),
        config.join("chat-meta"),
        config.join("merge-plans"),
    ] {
        std::fs::create_dir_all(path).unwrap();
    }
    for name in [
        "tasks.json",
        "workspaces.json",
        "github-accounts.json",
        "pr-watch.json",
    ] {
        std::fs::write(config.join(name), "{}").unwrap();
    }
}
fn changed(path: &Path) -> Event {
    Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content))).add_path(path.into())
}
fn wait_for(mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !predicate() {
        assert!(Instant::now() < deadline, "native event deadline");
        std::thread::sleep(Duration::from_millis(5));
    }
}
#[test]
fn access_open_and_close_read_are_dropped_before_intake() {
    let epochs = Epochs::default();
    for kind in [
        AccessKind::Read,
        AccessKind::Open(AccessMode::Read),
        AccessKind::Close(AccessMode::Read),
    ] {
        handle_event(&epochs, &[], Ok(Event::new(EventKind::Access(kind))));
    }
    assert_eq!(epochs.callbacks.load(SeqCst), 0);
    assert_eq!(epochs.token(Domain::Index), Token::default());
    handle_event(
        &epochs,
        &[],
        Ok(Event::new(EventKind::Access(AccessKind::Close(
            AccessMode::Write,
        )))),
    );
    assert_ne!(epochs.token(Domain::Index), Token::default());
}
#[test]
fn loss_pathless_unknown_and_rescan_dirty_every_domain() {
    let epochs = Epochs::default();
    let events = [
        Err(notify::Error::generic("injected backend loss")),
        Ok(Event::new(EventKind::Other)),
        Ok(Event::new(EventKind::Modify(ModifyKind::Any))),
        Ok(changed(Path::new("unknown")).set_flag(notify::event::Flag::Rescan)),
    ];
    for event in events {
        let before = epochs.token(Domain::Workers);
        handle_event(&epochs, &[], event);
        assert_ne!(epochs.token(Domain::Workers), before);
    }
}
#[test]
fn file_and_leaf_domains_stay_independent_and_project_noise_is_counted() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config");
    layout(&home, &config);
    let epochs = Epochs::default();
    let mut slots = source_slots(&home);
    slots.extend(config_slots(&config, true));
    slots.push(task_store_slot(&config.join("tasks.json")));
    let roots = read_roots(&slots, &epochs);
    handle_event(&epochs, &roots, Ok(changed(&config.join("pr-watch.json"))));
    assert_eq!(epochs.token(Domain::Index), Token::default());
    assert_eq!(epochs.token(Domain::Discovery), Token::default());
    assert_ne!(epochs.token(Domain::WatchFile), Token::default());
    handle_event(&epochs, &roots, Ok(changed(&config.join("tasks.json"))));
    assert_ne!(epochs.token(Domain::Workers), Token::default());
    assert_eq!(epochs.token(Domain::Index), Token::default());
    handle_event(
        &epochs,
        &roots,
        Ok(changed(
            &home.join(".claude/projects/example/tool-results/output.txt"),
        )),
    );
    assert_ne!(epochs.token(Domain::Index), Token::default());
    assert_eq!(epochs.non_transcript.load(SeqCst), 1);
}

#[test]
fn real_task_and_desktop_writer_receipts_invalidate_exact_inputs_without_native_delivery() {
    use crate::tasks::*;
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config");
    layout(&home, &config);
    let inputs = Inputs::new(home);
    // Keep real atomic writers and routing, with native intake unavailable.
    inputs.epochs.timed_out.store(true, SeqCst);
    inputs.register(&config).unwrap();
    let index = inputs.token(Domain::Index);
    let path = config.join("tasks.json");
    std::fs::remove_file(&path).unwrap();
    let cache = Arc::new(crate::file_read_cache::ReadCache::default());
    let initial = cache.scope(|| TaskStore::load_shared(&path)).unwrap();
    let mut store = TaskStore::load(&path).unwrap();
    let id = TaskRecord::fresh_id();
    let task = TaskRecord::new_draft(
        NewTaskRecord {
            task_id: id.clone(),
            title: "Input fixture".into(),
            objective: "Verify commit receipt".into(),
            workspace: WorkspaceIdentity {
                name: "Example".into(),
                location: WorkspaceLocationIdentity::Local {
                    directory: config.clone(),
                },
            },
            repository: RepositoryIdentity {
                common_dir: config.join(".git"),
                remote_url: None,
            },
            issue: None,
            base: GitBase {
                reference: "v6".into(),
                commit: "a".repeat(40),
            },
            branch: "task/input-fixture".into(),
            executor: ExecutorTarget::Local,
            harness: None,
            stopping_boundary: StoppingBoundary::ImplementUntilTestsPass,
        },
        "2026-12-08T00:00:00Z",
    );
    let workers = inputs.token(Domain::Workers);
    store.insert(task).unwrap();
    assert_eq!(inputs.token(Domain::Workers).local, workers.local + 1);
    let current = cache.scope(|| TaskStore::load_shared(&path)).unwrap();
    assert!(initial.tasks().is_empty());
    assert!(current.get(&id).is_some());
    let file: crate::workspace_config::WorkspacesFile = Default::default();
    std::fs::write(
        config.join("workspaces.json"),
        serde_json::to_vec(&file).unwrap(),
    )
    .unwrap();
    let desktop = crate::desktop_store::DesktopStore::open(&config).unwrap();
    let discovery = inputs.token(Domain::Discovery);
    let workers = inputs.token(Domain::Workers);
    desktop
        .edit_workspaces(|file| {
            file.extra
                .insert("fixture_epoch".into(), serde_json::json!(1));
        })
        .wait()
        .unwrap();
    assert_eq!(inputs.token(Domain::Discovery).local, discovery.local + 1);
    assert_eq!(inputs.token(Domain::Workers).local, workers.local + 1);
    assert_eq!(inputs.token(Domain::Index), index);
    assert_eq!(inputs.counts().callbacks, 0);
    assert!(!inputs.registered());
}
#[test]
fn continuous_native_epochs_at_two_hundred_ms_admit_one_bulk_pass_per_floor() {
    let mut gate = Gate::default();
    let at = Instant::now();
    let wall = SystemTime::now();
    let steps = (INPUT_FLOOR * 4).as_millis() / 200;
    let mut operations = Vec::new();
    for step in 0..steps {
        let elapsed = Duration::from_millis(step as u64 * 200);
        let token = Token {
            native: step as u64 + 1,
            local: 0,
        };
        if gate.due(token, at + elapsed, wall + elapsed, false) {
            operations.push(elapsed);
            gate.begin(token, at + elapsed, wall + elapsed);
            gate.complete(token);
        }
    }
    assert_eq!(operations.len(), 4);
    assert!(operations.windows(2).all(|w| w[1] - w[0] >= INPUT_FLOOR));
    let local = Token {
        native: steps as u64,
        local: 1,
    };
    assert!(gate.due(local, at + INPUT_FLOOR * 3, wall + INPUT_FLOOR * 3, false));
    assert!(gate.due(Token::default(), at, wall, true));
}
#[test]
fn safety_failure_sleep_rollback_and_captured_epoch_have_one_deadline() {
    let mut gate = Gate::default();
    let at = Instant::now();
    let wall = SystemTime::now();
    let token = Token::default();
    gate.begin(token, at, wall);
    assert!(
        !gate.clean(token, at, wall),
        "failed work was not acknowledged"
    );
    assert!(!gate.due(token, at + INPUT_FLOOR, wall + INPUT_FLOOR, false));
    assert!(gate.due(token, at + INPUT_SAFETY_INTERVAL, wall, false));
    assert!(
        gate.due(token, at, wall + INPUT_SAFETY_INTERVAL, false),
        "sleep"
    );
    assert!(
        gate.due(token, at, wall - Duration::from_secs(1), false),
        "rollback"
    );
    let newer = Token {
        native: 1,
        local: 0,
    };
    gate.complete(token);
    assert!(!gate.clean(newer, at, wall));
    assert!(gate.due(newer, at + INPUT_FLOOR, wall + INPUT_FLOOR, false));
    gate.begin(
        newer,
        at + INPUT_SAFETY_INTERVAL * 3,
        wall + INPUT_SAFETY_INTERVAL * 3,
    );
    gate.complete(newer);
    assert!(
        !gate.due(
            newer,
            at + INPUT_SAFETY_INTERVAL * 3,
            wall + INPUT_SAFETY_INTERVAL * 3,
            false
        ),
        "no catch-up burst"
    );
}
#[test]
fn timeout_disables_all_later_commands_and_native_intake() {
    let home = tempfile::tempdir().unwrap();
    let inputs = Inputs::new(home.path().into());
    let (sender, receiver) = mpsc::sync_channel(1);
    let (release, held) = mpsc::channel::<()>();
    let controller = std::thread::spawn(move || {
        let command: Command = receiver.recv().unwrap();
        command.started();
        // Execution intentionally never completes, as for stuck setup/drop.
        let _ = held.recv();
    });
    let before = Instant::now();
    inputs.command_with_timeout(
        &sender,
        |ack| Command::Probe(Instant::now(), ack),
        Duration::from_millis(10),
    );
    assert!(before.elapsed() < COMMAND_TIMEOUT + Duration::from_secs(1));
    assert!(inputs.counts().timed_out);
    assert_eq!(inputs.counts().degraded_domains, ALL);
    let token = inputs.token(Domain::Index);
    handle_event(&inputs.epochs, &[], Ok(Event::new(EventKind::Any)));
    assert_eq!(token, inputs.token(Domain::Index));
    let again = Instant::now();
    inputs.command_with_timeout(
        &sender,
        |ack| Command::Probe(Instant::now(), ack),
        Duration::from_millis(10),
    );
    inputs.register(&home.path().join("config")).unwrap();
    inputs.probe(Instant::now()).unwrap();
    assert!(again.elapsed() < Duration::from_millis(100));
    assert_eq!(inputs.counts().stream_starts, 0);
    drop(release);
    controller.join().unwrap();
    assert!(inputs.stop().is_err());
}
#[test]
fn zero_existing_paths_never_establish_native_coverage_and_stop_is_prompt() {
    let root = tempfile::tempdir().unwrap();
    let inputs = Inputs::new(root.path().join("absent-home"));
    inputs.register(&root.path().join("absent-config")).unwrap();
    let counts = inputs.counts();
    assert_eq!(counts.paths, 0);
    assert_eq!(counts.stream_starts, 0);
    assert_eq!(counts.degraded_domains, ALL);
    let start = Instant::now();
    inputs.stop().unwrap();
    assert!(start.elapsed() < COMMAND_TIMEOUT);
    assert!(inputs.probe(Instant::now()).is_err());
    assert!(inputs.register(root.path()).is_err());
}
#[test]
fn native_new_populated_project_and_missing_root_converge_without_ancestor_watches() {
    if !supported() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config");
    let inputs = Inputs::new(home.clone());
    inputs.register(&config).unwrap();
    assert_eq!(inputs.counts().paths, 0);
    layout(&home, &config);
    let project = home.join(".claude/projects/new");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("parent.jsonl"), "{}").unwrap();
    inputs.probe(Instant::now()).unwrap();
    assert_eq!(inputs.counts().paths, 9);
    let before = inputs.token(Domain::Index);
    let nested = home.join(".codex/sessions/2026/12/08");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("rollout.jsonl"), "{}").unwrap();
    wait_for(|| inputs.token(Domain::Index) != before);
    inputs.stop().unwrap();
}
#[cfg(target_os = "macos")]
#[test]
fn repeated_atomic_config_saves_never_restart_stream_or_dirty_unrelated_domains() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config");
    layout(&home, &config);
    let inputs = Inputs::new(home);
    inputs.register(&config).unwrap();
    let starts = inputs.counts().stream_starts;
    // macOS can still deliver the layout's own events; wait until they stop.
    let mut index = inputs.token(Domain::Index);
    let mut quiet = Instant::now();
    wait_for(|| {
        let now = inputs.token(Domain::Index);
        if now != index {
            index = now;
            quiet = Instant::now();
        }
        quiet.elapsed() >= Duration::from_millis(500)
    });
    for n in 0..5 {
        crate::atomic_file::write_atomically(
            &config.join("tasks.json"),
            format!("{{\"n\":{n}}}").as_bytes(),
        )
        .unwrap();
        *inputs.probe_at.lock().unwrap() = None;
        inputs.probe(Instant::now()).unwrap();
        assert_eq!(inputs.counts().stream_starts, starts);
        assert_eq!(inputs.token(Domain::Index), index);
    }
    let before = inputs.token(Domain::Workers);
    std::fs::write(config.join("tasks.json"), "{\"external\":true}").unwrap();
    wait_for(|| inputs.token(Domain::Workers) != before);
    assert_eq!(inputs.counts().stream_starts, starts);
    assert_eq!(inputs.token(Domain::Index), index);
    inputs.stop().unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn root_and_config_absence_recreation_rebuild_full_set_and_reconcile_all_domains() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config");
    layout(&home, &config);
    let inputs = Inputs::new(home.clone());
    inputs.register(&config).unwrap();
    let leaf = home.join(".claude/projects");
    let saved = home.join("old-projects");
    std::fs::rename(&leaf, &saved).unwrap();
    std::fs::remove_file(config.join("tasks.json")).unwrap();
    let starts = inputs.counts().stream_starts;
    let workers = inputs.token(Domain::Workers);
    inputs.probe(Instant::now()).unwrap();
    assert!(inputs.counts().stream_starts > starts);
    assert_ne!(inputs.token(Domain::Workers), workers);
    assert_eq!(inputs.counts().paths, 7);
    assert_ne!(inputs.counts().degraded_domains & bit(Domain::Index), 0);
    std::fs::create_dir_all(leaf.join("populated/subagents")).unwrap();
    std::fs::write(leaf.join("populated/chat.jsonl"), "{}").unwrap();
    std::fs::write(config.join("tasks.json"), "{\"new\":true}").unwrap();
    *inputs.probe_at.lock().unwrap() = None;
    let starts = inputs.counts().stream_starts;
    let discovery = inputs.token(Domain::Discovery);
    inputs.probe(Instant::now()).unwrap();
    assert!(inputs.counts().stream_starts > starts);
    assert_ne!(inputs.token(Domain::Discovery), discovery);
    assert_eq!(inputs.counts().paths, 9);
    assert_eq!(inputs.counts().degraded_domains, 0);
    inputs.stop().unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn native_second_process_observer() {
    let Some(root) = std::env::var_os("GITTERM_V6_TRU150_OBSERVER_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let owner = super::super::shared_local_index(&root.join("home"));
    owner.register_background(&root.join("config")).unwrap();
    assert!(owner.refresh().unwrap().entries.is_empty());
    let before = owner.inputs.token(Domain::Index);
    std::fs::write(root.join("ready"), "ready").unwrap();
    wait_for(|| owner.inputs.token(Domain::Index) != before);
    assert_eq!(owner.refresh().unwrap().entries[0].id, "external");
    std::fs::write(root.join("observed"), "observed").unwrap();
    owner.release_background().unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn two_processes_observe_external_write_without_writing_transcripts_back() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config");
    layout(&home, &config);
    let project = home.join(".claude/projects/new");
    std::fs::create_dir_all(&project).unwrap();
    let owner = super::super::shared_local_index(&home);
    owner.register_background(&config).unwrap();
    assert!(owner.refresh().unwrap().entries.is_empty());
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "find::watch::tests::native_second_process_observer",
            "--nocapture",
        ])
        .env("GITTERM_V6_TRU150_OBSERVER_ROOT", root.path())
        .spawn()
        .unwrap();
    wait_for(|| root.path().join("ready").exists());
    let before = owner.inputs.token(Domain::Index);
    let transcript = project.join("external.jsonl");
    let bytes = serde_json::json!({"type":"user","cwd":home,"message":{"role":"user","content":"External write"}}).to_string().into_bytes();
    let staging = root.path().join("staging");
    std::fs::write(&staging, &bytes).unwrap();
    std::fs::rename(staging, &transcript).unwrap();
    wait_for(|| owner.inputs.token(Domain::Index) != before);
    assert_eq!(owner.refresh().unwrap().entries[0].id, "external");
    wait_for(|| root.path().join("observed").exists());
    assert!(child.wait().unwrap().success());
    assert_eq!(std::fs::read(transcript).unwrap(), bytes);
    owner.release_background().unwrap();
}
#[cfg(unix)]
#[test]
fn root_symlink_retarget_duplicate_dangling_and_broad_target_coverage() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config");
    layout(&home, &config);
    let leaf = home.join(".claude/projects");
    std::fs::remove_dir(&leaf).unwrap();
    let target = root.path().join("leaf");
    std::fs::create_dir(&target).unwrap();
    symlink(&target, &leaf).unwrap();
    let inputs = Inputs::new(home.clone());
    inputs.register(&config).unwrap();
    let first = inputs.counts().stream_starts;
    assert_eq!(inputs.counts().paths, 9);
    std::fs::remove_file(&leaf).unwrap();
    symlink(home.join(".codex/sessions"), &leaf).unwrap();
    inputs.probe(Instant::now()).unwrap();
    assert!(inputs.counts().stream_starts > first);
    assert_eq!(
        inputs.counts().paths,
        8,
        "physical duplicate registered once"
    );
    std::fs::remove_file(&leaf).unwrap();
    symlink(&home, &leaf).unwrap();
    *inputs.probe_at.lock().unwrap() = None;
    inputs.probe(Instant::now()).unwrap();
    assert_ne!(inputs.counts().degraded_domains & bit(Domain::Index), 0);
    assert_eq!(inputs.counts().paths, 8, "home is never watched");
    std::fs::remove_file(&leaf).unwrap();
    symlink(root.path().join("not-yet"), &leaf).unwrap();
    *inputs.probe_at.lock().unwrap() = None;
    inputs.probe(Instant::now()).unwrap();
    assert_ne!(inputs.counts().degraded_domains & bit(Domain::Index), 0);
    std::fs::remove_file(&leaf).unwrap();
    symlink(&leaf, &leaf).unwrap();
    *inputs.probe_at.lock().unwrap() = None;
    inputs.probe(Instant::now()).unwrap();
    assert_ne!(inputs.counts().degraded_domains & bit(Domain::Index), 0);
    inputs.stop().unwrap();
}
#[test]
fn unrelated_build_and_profile_shaped_writes_produce_no_native_callbacks() {
    if !supported() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config");
    layout(&home, &config);
    let inputs = Inputs::new(home);
    inputs.register(&config).unwrap();
    let before = inputs.counts().callbacks;
    for dir in [
        config.join("worktrees/build/target/debug"),
        config.join("browser-profile/Default/Cache"),
    ] {
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..100 {
            std::fs::write(dir.join(format!("file-{i}")), "noise").unwrap();
        }
    }
    // Ask for an in-scope sentinel and wait for delivery, rather than sleeping.
    let before_index = inputs.token(Domain::Index);
    std::fs::write(config.join("tasks.json"), "{\"sentinel\":1}").unwrap();
    wait_for(|| inputs.counts().callbacks > before);
    assert_eq!(inputs.token(Domain::Index), before_index);
    assert_eq!(inputs.counts().non_transcript_events, 0);
    inputs.stop().unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn full_set_replacement_marks_global_gap_before_construction_and_drops_on_controller() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config");
    layout(&home, &config);
    let inputs = Inputs::new(home.clone());
    let epochs = inputs.epochs.clone();
    let (sender, receiver) = mpsc::sync_channel(1);
    *inputs.controller.lock().unwrap() = Some(Controller {
        sender: sender.clone(),
    });
    let trace = Arc::new(Mutex::new(Vec::new()));
    struct Backend(usize, Arc<Mutex<Vec<(String, std::thread::ThreadId)>>>);
    impl Drop for Backend {
        fn drop(&mut self) {
            self.1
                .lock()
                .unwrap()
                .push((format!("drop{}", self.0), std::thread::current().id()));
        }
    }
    let recorded = trace.clone();
    let source = home.join(".claude/projects/project/new.jsonl");
    let written = source.clone();
    let controller_home = home.clone();
    let controller = std::thread::spawn(move || {
        let mut builds = 0;
        controller_run_with(
            controller_home,
            epochs,
            receiver,
            move |_, slots, epochs| {
                builds += 1;
                recorded
                    .lock()
                    .unwrap()
                    .push((format!("build{builds}"), std::thread::current().id()));
                if builds == 2 {
                    assert_eq!(slots.len(), 15, "full logical set supplied to replacement");
                    std::fs::create_dir_all(written.parent().unwrap()).unwrap();
                    std::fs::write(&written, serde_json::json!({"type":"user","cwd":root.path(),"message":{"role":"user","content":"gap write"}}).to_string()).unwrap();
                }
                epochs.starts.fetch_add(1, SeqCst);
                (Some(Backend(builds, recorded.clone())), false)
            },
        );
    });
    inputs.register(&config).unwrap();
    let captured = inputs.token(Domain::Index);
    let mut index = crate::find::index::LocalIndex::default();
    assert!(index.refresh(&home).is_empty());
    inputs
        .register(&config.with_file_name("other-config"))
        .unwrap();
    assert_ne!(inputs.token(Domain::Index), captured);
    assert_eq!(
        index.refresh(&home).len(),
        1,
        "unrelated gap write is reconciled"
    );
    inputs.stop().unwrap();
    drop(sender);
    controller.join().unwrap();
    let trace = trace.lock().unwrap();
    assert_eq!(
        trace
            .iter()
            .map(|(event, _)| event.as_str())
            .collect::<Vec<_>>(),
        ["build1", "build2", "drop1", "drop2"]
    );
    assert!(trace.iter().all(|(_, thread)| *thread == trace[0].1));
    assert_ne!(trace[0].1, std::thread::current().id());
}

#[test]
fn stuck_native_drop_bounds_requester_and_leaves_barrier_work_visible() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config");
    layout(&home, &config);
    let inputs = Inputs::new(home.clone());
    let epochs = inputs.epochs.clone();
    let (sender, receiver) = mpsc::sync_channel(1);
    *inputs.controller.lock().unwrap() = Some(Controller {
        sender: sender.clone(),
    });
    let (release, blocked) = mpsc::channel();
    struct Backend(Option<mpsc::Receiver<()>>);
    impl Drop for Backend {
        fn drop(&mut self) {
            self.0.take().unwrap().recv().unwrap();
        }
    }
    let controller = std::thread::spawn(move || {
        let mut release = Some(blocked);
        controller_run_with(home, epochs, receiver, move |_, _, _| {
            (Some(Backend(release.take())), false)
        });
    });
    inputs.register(&config).unwrap();
    inputs.command_with_timeout(&sender, Command::Stop, Duration::from_millis(10));
    assert!(inputs.counts().timed_out);
    assert!(crate::shutdown::operations()
        .unfinished()
        .iter()
        .any(|name| name == "local input native controller"));
    release.send(()).unwrap();
    drop(sender);
    controller.join().unwrap();
}

#[test]
fn partial_add_error_and_vanished_slot_are_degraded_and_absence_is_never_added() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config");
    layout(&home, &config);
    let epochs = Epochs::default();
    let mut slots = config_slots(&config, true);
    slots.push(task_store_slot(&config.join("tasks.json")));
    let roots = read_roots(&slots, &epochs);
    std::fs::remove_file(config.join("github-accounts.json")).unwrap();
    let mut added = Vec::new();
    let (covered, degraded, retry) = register_paths(&home, &roots, |path, _| {
        added.push(path.file_name().unwrap().to_owned());
        if path.ends_with("tasks.json") {
            Err(notify::Error::generic("injected add failure"))
        } else {
            Ok(())
        }
    });
    assert_eq!(covered, 4);
    assert!(retry);
    assert_ne!(degraded & bit(Domain::Workers), 0);
    assert_ne!(degraded & bit(Domain::Discovery), 0);
    assert!(!added.iter().any(|path| path == "github-accounts.json"));
}

#[test]
fn setup_failure_recovers_only_when_existing_loop_requests_safety_probe() {
    let root = tempfile::tempdir().unwrap();
    let inputs = Inputs::new(root.path().join("home"));
    let epochs = inputs.epochs.clone();
    let (sender, receiver) = mpsc::sync_channel(1);
    *inputs.controller.lock().unwrap() = Some(Controller {
        sender: sender.clone(),
    });
    let builds = Arc::new(AtomicU64::new(0));
    let count = builds.clone();
    let home = inputs.home.clone();
    let controller = std::thread::spawn(move || {
        controller_run_with(home, epochs, receiver, |_, _, epochs| {
            let n = count.fetch_add(1, SeqCst);
            epochs.degraded.store(if n == 0 { ALL } else { 0 }, SeqCst);
            (Some(()), n == 0)
        })
    });
    inputs.register(&root.path().join("config")).unwrap();
    let now = Instant::now();
    inputs.probe(now + INPUT_SAFETY_INTERVAL / 2).unwrap();
    assert_eq!(builds.load(SeqCst), 1);
    inputs.probe(now + INPUT_SAFETY_INTERVAL).unwrap();
    assert_eq!(builds.load(SeqCst), 2);
    assert_eq!(inputs.counts().degraded_domains, 0);
    inputs.stop().unwrap();
    drop(sender);
    controller.join().unwrap();
}

#[test]
fn repeated_backend_errors_degrade_once_without_a_busy_reconciliation_loop() {
    let epochs = Epochs::default();
    handle_event(
        &epochs,
        &[],
        Err(notify::Error::generic("first read failure")),
    );
    let token = epochs.token(Domain::Index);
    for _ in 0..100 {
        handle_event(
            &epochs,
            &[],
            Err(notify::Error::generic("repeated read failure")),
        );
    }
    assert_eq!(epochs.token(Domain::Index), token);
    assert!(epochs.failed.load(SeqCst));
    assert_eq!(epochs.degraded.load(SeqCst), ALL);
    assert!(epochs.error_notice.load(SeqCst));
}

#[test]
fn configure_marks_post_start_gap_and_failed_rebuild_keeps_old_backend() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config");
    layout(&home, &config);
    let inputs = Inputs::new(home.clone());
    let epochs = inputs.epochs.clone();
    let (sender, receiver) = mpsc::sync_channel(1);
    *inputs.controller.lock().unwrap() = Some(Controller {
        sender: sender.clone(),
    });
    let captured = Arc::new(Mutex::new(None));
    let building = captured.clone();
    let drops = Arc::new(AtomicU64::new(0));
    let dropped = drops.clone();
    struct Backend(Arc<AtomicU64>);
    impl Drop for Backend {
        fn drop(&mut self) {
            self.0.fetch_add(1, SeqCst);
        }
    }
    let controller = std::thread::spawn(move || {
        let mut builds = 0;
        controller_run_with(home, epochs, receiver, move |_, _, epochs| {
            builds += 1;
            *building.lock().unwrap() = Some(epochs.token(Domain::Index));
            if builds == 1 {
                (Some(Backend(dropped.clone())), false)
            } else {
                (None, true)
            }
        });
    });
    inputs.register(&config).unwrap();
    assert_ne!(
        Some(inputs.token(Domain::Index)),
        *captured.lock().unwrap(),
        "tokens captured during setup cannot acknowledge its gap"
    );
    inputs
        .register(&config.with_file_name("other-config"))
        .unwrap();
    assert_eq!(
        drops.load(SeqCst),
        0,
        "failed replacement must retain old native coverage"
    );
    inputs.stop().unwrap();
    drop(sender);
    controller.join().unwrap();
    assert_eq!(drops.load(SeqCst), 1);
}

#[test]
fn configure_budget_covers_full_set_restarts_without_false_probe_timeout() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config");
    layout(&home, &config);
    let inputs = Arc::new(Inputs::new(home.clone()));
    let epochs = inputs.epochs.clone();
    let (sender, receiver) = mpsc::sync_channel(1);
    *inputs.controller.lock().unwrap() = Some(Controller {
        sender: sender.clone(),
    });
    let (entered, begun) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let controller = std::thread::spawn(move || {
        controller_run_with(home, epochs, receiver, |_, roots, _| {
            assert_eq!(roots.len(), 9);
            entered.send(()).unwrap();
            blocked.recv().unwrap();
            (Some(()), false)
        });
    });
    let registering = inputs.clone();
    let (done, completed) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        done.send(registering.register(&config)).unwrap();
    });
    begun.recv_timeout(COMMAND_TIMEOUT).unwrap();
    assert!(
        completed
            .recv_timeout(COMMAND_TIMEOUT + Duration::from_millis(100))
            .is_err(),
        "configure must allow more than one probe timeout for nine restarts"
    );
    release.send(()).unwrap();
    completed.recv_timeout(COMMAND_TIMEOUT).unwrap().unwrap();
    assert!(!inputs.counts().timed_out);
    thread.join().unwrap();
    inputs.stop().unwrap();
    drop(sender);
    controller.join().unwrap();
}

#[test]
fn probe_queued_behind_slow_configure_gets_its_own_execution_budget() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config");
    layout(&home, &config);
    let inputs = Arc::new(Inputs::new(home.clone()));
    let epochs = inputs.epochs.clone();
    let (sender, receiver) = mpsc::sync_channel(1);
    *inputs.controller.lock().unwrap() = Some(Controller {
        sender: sender.clone(),
    });
    let (entered, begun) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let controller = std::thread::spawn(move || {
        controller_run_with(home, epochs, receiver, |_, _, _| {
            entered.send(()).unwrap();
            blocked.recv().unwrap();
            (Some(()), false)
        });
    });
    let registering = inputs.clone();
    let configure = std::thread::spawn(move || registering.register(&config));
    begun.recv_timeout(COMMAND_TIMEOUT).unwrap();
    let probing = inputs.clone();
    let (queued, pending) = mpsc::channel();
    let (done, completed) = mpsc::channel();
    let probe_budget = Duration::from_millis(20);
    let probe = std::thread::spawn(move || {
        probing.command_with_timeout(
            &sender,
            |ack| {
                queued.send(()).unwrap();
                Command::Probe(Instant::now(), ack)
            },
            probe_budget,
        );
        done.send(()).unwrap();
    });
    pending.recv_timeout(COMMAND_TIMEOUT).unwrap();
    assert!(
        completed.recv_timeout(probe_budget * 3).is_err(),
        "queueing must not consume the Probe execution budget"
    );
    assert!(!inputs.counts().timed_out);
    release.send(()).unwrap();
    configure.join().unwrap().unwrap();
    completed.recv_timeout(COMMAND_TIMEOUT).unwrap();
    probe.join().unwrap();
    assert!(!inputs.counts().timed_out);
    assert!(inputs.counts().probes > 0, "queued Probe must execute");
    inputs.stop().unwrap();
    controller.join().unwrap();
}

#[test]
fn catalog_config_watch_excludes_the_historical_workspace_file() {
    let root = Path::new("/fixture");
    let legacy = config_slots(root, true);
    let current = config_slots(root, false);
    assert!(legacy
        .iter()
        .any(|slot| slot.logical == root.join("workspaces.json")));
    assert!(!current
        .iter()
        .any(|slot| slot.logical == root.join("workspaces.json")));
}

#[test]
fn agent_task_store_changes_invalidate_pr_inputs_without_watching_legacy_tasks() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let desktop = root.path().join("desktop");
    layout(&home, &desktop);
    let agent = root.path().join("agent");
    std::fs::create_dir(&agent).unwrap();
    let store = agent.join("tasks.json");
    std::fs::write(&store, b"{}").unwrap();
    let inputs = Inputs::new(home);
    inputs
        .register_task_store(&desktop, Some(&store), false)
        .unwrap();

    let workers = inputs.token(Domain::Workers).local;
    let discovery = inputs.token(Domain::Discovery).local;
    let index = inputs.token(Domain::Index).local;
    crate::atomic_file::write_atomically(&desktop.join("tasks.json"), b"{\"old\":true}").unwrap();
    assert_eq!(inputs.token(Domain::Workers).local, workers);
    assert_eq!(inputs.token(Domain::Discovery).local, discovery);
    crate::atomic_file::write_atomically(&store, b"{\"agent\":true}").unwrap();
    assert_ne!(inputs.token(Domain::Workers).local, workers);
    assert_ne!(inputs.token(Domain::Discovery).local, discovery);
    assert_eq!(inputs.token(Domain::Index).local, index);
    inputs.stop().unwrap();
}
