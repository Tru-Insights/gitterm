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
            let mut pane = super::super::live_tests::facts_fixture_pane(
                shutdown.clone(),
                dir.path(),
                &preview,
                window,
                cx,
            );
            pane.saved.cwd = cwd.clone();
            pane.live_tab.as_mut().unwrap().tab.dir = cwd.to_string_lossy().into_owned();
            pane
        });
        let workspace = serde_json::from_value(serde_json::json!({
            "name":"Placeholder", "abbrev":"P", "color":"blue", "dir":cwd,
            "tabs":[{"dir":cwd,"tab_kind":"agent"}]
        }))
        .unwrap();
        // Complete the actual startup sweep before quitting: an earlier
        // periodic error must not poison the final save barrier either.
        let job = snapshot_job(config.clone(), vec![workspace], None);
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
        .enqueue_facts(Box::new(move || {
            std::fs::write(destination, b"placeholder saved state").map_err(|e| e.to_string())
        }))
        .unwrap();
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

#[gpui::test]
fn quit_facts_save_failure_keeps_marker(cx: &mut gpui::TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    cx.update(gpui_component::init);
    let (dir, preview) = super::super::tests::fixture();
    let config = dir.path().join("live");
    std::fs::create_dir(&config).unwrap();
    let lifetime = Lifetime::check_live(&config).unwrap().publish().unwrap();
    let shutdown = RuntimeShutdown::new();
    let drain = shutdown.clone();
    lifetime
        .barrier
        .register("chat-runtimes", move || drain.drain());
    let blocked = facts::facts_dir(&config);
    std::fs::write(&blocked, b"placeholder file blocks facts directory").unwrap();
    let (pane, cx) = cx.add_window_view(|window, cx| {
        super::super::live_tests::facts_fixture_pane(
            shutdown.clone(),
            dir.path(),
            &preview,
            window,
            cx,
        )
    });
    shutdown.begin_quit();
    pane.update(cx, |pane, cx| {
        pane.controller.chat_facts.observe_user_text("ACME-12");
        pane.quit_runtime(cx);
    });
    let error = lifetime.finish().unwrap_err();
    assert!(format!("{error:#}").contains("shutdown phase chat-runtimes"));
    assert!(config.join(".gpui-shutdown-pending").exists());
    assert_eq!(
        std::fs::read(blocked).unwrap(),
        b"placeholder file blocks facts directory"
    );
}
