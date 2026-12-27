//! Headless quit fixtures; no provider CLI or native application is started.
use super::*;
use crate::lifetime::Lifetime;
use gitterm_core::chat_facts::runtime as facts;
use std::sync::atomic::{AtomicBool, Ordering};

#[gpui::test]
fn quit_with_missing_or_non_repository_chat_clears_marker(cx: &mut gpui::TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    cx.update(gpui_component::init);
    for kind in ["missing", "plain", "invalid-git"] {
        let (dir, preview) = super::super::tests::fixture();
        let config = dir.path().join("live");
        std::fs::create_dir(&config).unwrap();
        let lifetime = Lifetime::check_live(&config).unwrap().publish().unwrap();
        let shutdown = RuntimeShutdown::new();
        let drain = shutdown.clone();
        lifetime
            .barrier
            .register("chat-runtimes", move || drain.drain());
        let cwd = dir.path().join(kind);
        if kind != "missing" {
            std::fs::create_dir(&cwd).unwrap();
        }
        if kind == "invalid-git" {
            std::fs::create_dir(cwd.join(".git")).unwrap();
        }
        let (pane, window_cx) = cx.add_window_view(|window, cx| {
            ChatPane::history(
                shutdown.clone(),
                SavedChat {
                    uid: "placeholder".into(),
                    cwd: cwd.clone(),
                    provider: preview.provider(),
                    session_id: None,
                    records: vec![],
                },
                window,
                cx,
            )
        });
        let maintenance_root = config.clone();
        let job = move |control: SnapshotControl| {
            use gitterm_core::turn_snapshots::{self, MaintenanceControl, SnapshotRoots};
            let roots = SnapshotRoots::new(
                maintenance_root.join("turn-snapshots"),
                std::env::temp_dir(),
            )?;
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?
                .block_on(turn_snapshots::maintain_projected_cancellable(
                    &roots,
                    [cwd].into(),
                    None,
                    MaintenanceControl {
                        cancelled: control.cancelled,
                    },
                ))
        };
        let (send, receive) = std::sync::mpsc::channel();
        shutdown
            .enqueue_snapshot_maintenance(Box::new(move |control| {
                let result = job(control);
                send.send(result.clone()).unwrap();
                result
            }))
            .unwrap();
        let result = receive.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(result.is_err(), kind == "invalid-git", "{result:?}");
        shutdown.drain().unwrap();
        shutdown.begin_quit();
        let started = Instant::now();
        pane.update(window_cx, |pane, cx| {
            assert!(!pane.controller.chat_facts.has_pending());
            pane.quit_runtime(cx);
        });
        lifetime.finish().unwrap();
        eprintln!("placeholder {kind} chat quit: {:?}", started.elapsed());
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!config.join(".gpui-shutdown-pending").exists());
        assert!(
            !facts::facts_dir(&config).exists(),
            "quit invented a catch-up"
        );
    }
}

#[test]
fn quit_abandons_periodic_wait_but_keeps_required_saves() {
    let dir = tempfile::tempdir().unwrap();
    let lifetime = Lifetime::check_live(dir.path()).unwrap().publish().unwrap();
    let shutdown = RuntimeShutdown::new();
    let drain = shutdown.clone();
    lifetime
        .barrier
        .register("chat-runtimes", move || drain.drain());
    let (started, running) = std::sync::mpsc::channel();
    let (release, gate) = std::sync::mpsc::channel();
    let (finished, done) = std::sync::mpsc::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    let observed = cancelled.clone();
    shutdown
        .enqueue_snapshot_maintenance(Box::new(move |control| {
            started.send(()).unwrap();
            gate.recv().unwrap();
            observed.store((control.cancelled)(), Ordering::SeqCst);
            finished.send(()).unwrap();
            Ok(())
        }))
        .unwrap();
    running.recv_timeout(Duration::from_secs(5)).unwrap();
    let saved = dir.path().join("saved-facts");
    let destination = saved.clone();
    shutdown
        .sender
        .send(ShutdownCommand::StopAcp(Box::new(move || {
            std::fs::write(destination, b"placeholder saved state").map_err(|e| e.to_string())
        })))
        .unwrap_or_else(|_| panic!("shutdown queue stopped"));
    let started = Instant::now();
    shutdown.begin_quit();
    let result = lifetime.finish();
    // Release the maintenance worker even if the quit barrier regresses.
    release.send(()).unwrap();
    done.recv_timeout(Duration::from_secs(5)).unwrap();
    result.unwrap();
    eprintln!(
        "placeholder blocked-maintenance quit: {:?}",
        started.elapsed()
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(cancelled.load(Ordering::SeqCst));
    assert_eq!(std::fs::read(saved).unwrap(), b"placeholder saved state");
    assert!(!dir.path().join(".gpui-shutdown-pending").exists());
}
