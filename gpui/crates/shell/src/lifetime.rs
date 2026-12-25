//! Complete entity preparation and bounded drains before platform termination.
use anyhow::{Context as _, Result, ensure};
use gitterm_core::{preview::Preview, state_lock::StateLock};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

pub(crate) const DRAIN_TIMEOUT: Duration = Duration::from_secs(15);
const RECOVERY: &str = ".gpui-shutdown-pending";
type Drain = Box<dyn FnOnce() -> Result<()> + Send>;

#[derive(Clone, Default)]
pub(crate) struct Barrier(Arc<Mutex<Vec<(&'static str, Drain)>>>);
impl gpui::Global for Barrier {}
impl Barrier {
    pub(crate) fn register(
        &self,
        label: &'static str,
        drain: impl FnOnce() -> Result<()> + Send + 'static,
    ) {
        if let Ok(mut drains) = crate::lock(&self.0, "Register shutdown phase") {
            drains.push((label, Box::new(drain)));
        }
    }
    fn finish_with_timeout(&self, timeout: Duration) -> Result<()> {
        let mut errors = Vec::new();
        let drains = std::mem::take(
            &mut *crate::lock(&self.0, "Drain shutdown phases").map_err(anyhow::Error::msg)?,
        );
        for (label, drain) in drains {
            let started = std::time::Instant::now();
            let (send, receive) = std::sync::mpsc::sync_channel(1);
            let spawned = std::thread::Builder::new()
                .name(format!("gpui-{label}"))
                .spawn(move || {
                    let _ = send.send(drain());
                });
            let result = match spawned {
                Ok(_) => receive
                    .recv_timeout(timeout)
                    .with_context(|| {
                        format!(
                            "shutdown phase {label}: timeout or worker stopped after {timeout:?}"
                        )
                    })
                    .and_then(|result| result.with_context(|| format!("shutdown phase {label}"))),
                Err(error) => Err(error).with_context(|| format!("start shutdown phase {label}")),
            };
            if let Err(error) = result {
                eprintln!("{error:#}");
                errors.push(format!("{error:#}"));
            }
            eprintln!("[gpui-shutdown] {label}: {:?}", started.elapsed());
        }
        ensure!(errors.is_empty(), "{}", errors.join("; "));
        Ok(())
    }
}

pub(crate) struct Lifetime {
    pub(crate) lock: Arc<StateLock>,
    pub(crate) barrier: Barrier,
    marker: PathBuf,
    roots: Option<Arc<Preview>>,
    active: bool,
    _cutover_leases: Vec<StateLock>,
}
impl Lifetime {
    pub(crate) fn acquire(roots: &Arc<Preview>) -> Result<Self> {
        Self::check_startup(roots)?.publish()
    }
    pub(crate) fn check_startup(roots: &Arc<Preview>) -> Result<CheckedLifetime> {
        roots.create_private_dir(roots.root())?;
        // Preview also has no V writer. Publish this before the lifetime
        // lock so V can distinguish safe clients without reading their config.
        let name = gitterm_core::stage4::REVIEW_MARKS_CLIENT_LEASE;
        roots.scoped(&roots.root().join(name))?;
        let lease = StateLock::acquire_named_in_existing_root(roots.root(), name)?;
        roots.scoped(&roots.root().join(gitterm_core::state_lock::LOCK_FILE))?;
        let lock = Arc::new(StateLock::acquire(roots.root())?);
        let marker = roots.scoped(&roots.root().join(RECOVERY))?;
        let mut lifetime = Self::check(lock, marker, Some(roots.clone()))?;
        lifetime.cutover_leases.push(lease);
        Ok(lifetime)
    }

    pub(crate) fn check_live_startup(roots: &Arc<Preview>) -> Result<CheckedLifetime> {
        roots.create_private_dir(roots.root())?;
        let name = gitterm_core::stage4::CONNECTIONS_CLIENT_LEASE;
        roots.scoped(&roots.root().join(name))?;
        let lease = StateLock::acquire_named_in_existing_root(roots.root(), name)?;
        let mut lifetime = Self::check_startup(roots)?;
        lifetime.cutover_leases.push(lease);
        Ok(lifetime)
    }

    #[cfg(test)]
    pub(crate) fn check_live(root: &std::path::Path) -> Result<CheckedLifetime> {
        let lock = Arc::new(StateLock::acquire(root)?);
        let marker = lock.root().join(RECOVERY);
        Self::check(lock, marker, None)
    }
    fn check(
        lock: Arc<StateLock>,
        marker: PathBuf,
        roots: Option<Arc<Preview>>,
    ) -> Result<CheckedLifetime> {
        let recovering = marker.try_exists()?;
        if recovering {
            let tasks = lock.root().join("tasks.json");
            let tasks = if let Some(roots) = &roots {
                roots.scoped(&tasks)?
            } else {
                tasks
            };
            let prior = gitterm_core::tasks::TaskStore::load_read_only(tasks)
                .with_context(|| format!("refuse GPUI startup: unresolved prior shutdown {}; inspect prior launch identities", marker.display()))?;
            for task in prior.tasks() {
                for session in &task.sessions {
                    let Some(identity) = &session.launch_identity else {
                        continue;
                    };
                    let process =
                        gitterm_core::worker_process::macos::recorded_launch_info(identity.pid)
                            .map_err(anyhow::Error::msg)
                            .context("inspect prior GPUI launch identity")?;
                    ensure!(
                        process
                            .is_none_or(|process| process.start_us.to_string() != identity.birth),
                        "refuse GPUI startup: unresolved prior shutdown {}; recorded launch PID {} is still alive (task '{}', session '{}')",
                        marker.display(),
                        identity.pid,
                        task.title,
                        session.label
                    );
                }
            }
        }
        Ok(CheckedLifetime {
            lock,
            marker,
            roots,
            recovering,
            cutover_leases: Vec::new(),
        })
    }
    pub(crate) fn finish(self) -> Result<()> {
        self.finish_with_timeout(DRAIN_TIMEOUT)
    }
    fn finish_with_timeout(mut self, timeout: Duration) -> Result<()> {
        self.finish_inner(timeout)
    }
    fn finish_inner(&mut self, timeout: Duration) -> Result<()> {
        // Do not retry failed drains in Drop: retain the marker on failure.
        self.active = false;
        self.barrier.finish_with_timeout(timeout)?;
        if let Some(roots) = &self.roots {
            roots.scoped(&self.marker)?;
        }
        std::fs::remove_file(&self.marker)
            .with_context(|| format!("clear GPUI recovery marker {}", self.marker.display()))?;
        // The guard drops after all completion phases.
        Ok(())
    }
}

/// Holds only a lock and read-only checks; dropping it never removes a marker.
pub(crate) struct CheckedLifetime {
    pub(crate) lock: Arc<StateLock>,
    marker: PathBuf,
    roots: Option<Arc<Preview>>,
    recovering: bool,
    cutover_leases: Vec<StateLock>,
}
impl CheckedLifetime {
    pub(crate) fn publish(self) -> Result<Lifetime> {
        let Self {
            lock,
            marker,
            roots,
            recovering,
            cutover_leases,
        } = self;
        use std::io::Write as _;
        if recovering {
            // Unlink the old name instead of truncating it: a marker hard-linked
            // to another file must never overwrite that file.
            std::fs::remove_file(&marker)
                .with_context(|| format!("replace GPUI recovery marker {}", marker.display()))?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        options
            .open(&marker)
            .and_then(|mut file| {
                file.write_all(b"GPUI owner active; startup checks recorded launch identities\n")
            })
            .with_context(|| format!("record GPUI lifetime {}", marker.display()))?;
        if recovering {
            eprintln!(
                "GitTerm GPUI recovered prior unclean shutdown: {}",
                lock.root().display()
            );
        }
        Ok(Lifetime {
            lock,
            barrier: Barrier::default(),
            marker,
            roots,
            active: true,
            _cutover_leases: cutover_leases,
        })
    }
}

impl Drop for Lifetime {
    fn drop(&mut self) {
        // Covers early startup errors, but a panic must retain crash evidence
        // and must not attempt drains while owners may be unwinding/poisoned.
        if self.active
            && !std::thread::panicking()
            && let Err(error) = self.finish_inner(DRAIN_TIMEOUT)
        {
            eprintln!(
                "release GPUI lifetime {}: {error:#}",
                self.lock.root().display()
            );
        }
    }
}

#[derive(Clone)]
pub(crate) struct Shutdown {
    owner: std::rc::Rc<std::cell::RefCell<Option<Lifetime>>>,
    stopping: std::rc::Rc<std::cell::Cell<bool>>,
}
impl gpui::Global for Shutdown {}
impl Shutdown {
    pub(crate) fn new(lifetime: Lifetime) -> Self {
        Self {
            owner: std::rc::Rc::new(std::cell::RefCell::new(Some(lifetime))),
            stopping: Default::default(),
        }
    }
    pub(crate) fn finish(&self) -> Result<()> {
        if let Some(lifetime) = self.owner.borrow_mut().take() {
            lifetime.finish()?;
        }
        Ok(())
    }
}

pub(crate) fn shutdown(cx: &mut gpui::App) -> bool {
    let shutdown = cx.try_global::<Shutdown>().cloned();
    if shutdown
        .as_ref()
        .is_some_and(|shutdown| shutdown.stopping.replace(true))
    {
        return false;
    }
    // Callbacks still have main-thread entity access here. They stop admission,
    // detach PTYs and start reapers. The barrier waits only on independent work.
    cx.shutdown();
    if let Some(shutdown) = shutdown
        && let Err(error) = shutdown.finish()
    {
        eprintln!("GitTerm GPUI shutdown: {error:#}");
    }
    true
}

/// AppKit's will_terminate invokes this synchronously, before exiting the
/// process. It needs the same entity preparation and drains as menu/last-window
/// Quit, without requesting platform termination a second time.
pub(crate) fn native_quit_callback(cx: &gpui::App) -> Box<dyn FnMut() -> bool> {
    let app = cx.to_async();
    Box::new(move || {
        app.update(shutdown);
        true
    })
}

pub(crate) fn watch_signals(cx: &mut gpui::App) {
    gitterm_core::shutdown::activate_desktop();
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor()
                .timer(Duration::from_millis(200))
                .await;
            if gitterm_core::shutdown::signal_requested() {
                cx.update(quit);
                break;
            }
        }
    })
    .detach();
}

pub(crate) fn quit(cx: &mut gpui::App) {
    // Action dispatch may be borrowing a window or entity. Defer until that
    // borrow ends so shutdown callbacks can update every owner and PTY.
    cx.defer(|cx| {
        if shutdown(cx) {
            cx.quit();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitterm_core::preview::ProtectedRoots;
    #[gpui::test]
    fn native_quit_prepares_entities_saves_and_clears_marker(cx: &mut gpui::TestAppContext) {
        let _cleanup = crate::test_app::Cleanup::new(cx);
        cx.background_executor.allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let roots = roots(dir.path());
        let lifetime = Lifetime::acquire(&roots).unwrap();
        let barrier = lifetime.barrier.clone();
        let prepared = std::rc::Rc::new(std::cell::Cell::new(0));
        let observed = prepared.clone();
        let save = roots.root().join("saved");
        let expected_save = save.clone();
        let app = cx.new_app();
        let mut native_quit = app.update(|cx| {
            cx.set_global(barrier.clone());
            cx.set_global(Shutdown::new(lifetime));
            cx.on_app_quit(move |_| {
                observed.set(observed.get() + 1);
                let save = save.clone();
                barrier.register("native-save", move || {
                    std::thread::sleep(Duration::from_millis(250));
                    std::fs::write(save, b"placeholder saved state")?;
                    Ok(())
                });
                std::future::ready(())
            })
            .detach();
            native_quit_callback(cx)
        });
        assert!(roots.root().join(RECOVERY).exists());
        assert!(native_quit());
        assert_eq!(
            std::fs::read(expected_save).unwrap(),
            b"placeholder saved state"
        );
        assert!(!roots.root().join(RECOVERY).exists());
        assert!(native_quit());
        assert_eq!(prepared.get(), 1, "native termination must be idempotent");
        StateLock::acquire(roots.root()).unwrap();
    }

    #[test]
    fn discarding_startup_before_opening_the_shell_leaves_no_recovery_marker() {
        let directory = tempfile::tempdir().unwrap();
        let roots = roots(directory.path());
        let connecting = Lifetime::check_startup(&roots).unwrap();
        assert!(!roots.root().join(RECOVERY).exists());
        drop(connecting);
        assert!(!roots.root().join(RECOVERY).exists());
        StateLock::acquire(roots.root()).unwrap();
    }

    #[test]
    fn process_exit_without_orderly_shutdown_keeps_marker() {
        const ENV: &str = "GITTERM_TRU274_CRASH_FIXTURE";
        if let Some(dir) = std::env::var_os(ENV) {
            let roots = roots(std::path::Path::new(&dir));
            let _lifetime = Lifetime::acquire(&roots).unwrap();
            // Model abrupt process death: no Rust destructors or AppKit callbacks.
            std::process::exit(0);
        }
        let dir = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "lifetime::tests::process_exit_without_orderly_shutdown_keeps_marker",
            ])
            .env(ENV, dir.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let roots = roots(dir.path());
        assert!(roots.root().join(RECOVERY).exists());
        Lifetime::acquire(&roots).unwrap().finish().unwrap();
    }
    #[test]
    fn panic_keeps_marker_and_does_not_run_orderly_drains() {
        let dir = tempfile::tempdir().unwrap();
        let roots = roots(dir.path());
        let drained = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = drained.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let lifetime = Lifetime::acquire(&roots).unwrap();
            lifetime
                .barrier
                .register("must-not-drain-on-crash", move || {
                    observed.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                });
            panic!("placeholder crash");
        }));
        assert!(result.is_err());
        assert!(!drained.load(std::sync::atomic::Ordering::SeqCst));
        assert!(roots.root().join(RECOVERY).exists());
        Lifetime::acquire(&roots).unwrap().finish().unwrap();
    }
    fn roots(dir: &std::path::Path) -> Arc<Preview> {
        Arc::new(
            Preview::validate(
                &dir.join("preview"),
                ProtectedRoots::new(&dir.join("home"), []).unwrap(),
            )
            .unwrap(),
        )
    }

    #[test]
    fn tru150_gpui_lifetime_allows_a_live_browser_profile() {
        use std::{
            fs,
            os::unix::fs::symlink,
            process::{Command, Stdio},
        };

        let dir = tempfile::tempdir().unwrap();
        let roots = roots(dir.path());
        let profile = roots.root().join("browser-profile");
        fs::create_dir_all(&profile).unwrap();
        let executable = dir.path().join("Chromium");
        fs::copy("/bin/cat", &executable).unwrap();
        assert!(
            Command::new("/usr/bin/codesign")
                .args(["--force", "--sign", "-"])
                .arg(&executable)
                .status()
                .unwrap()
                .success()
        );
        let mut browser = Command::new(executable)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let lock = profile.join("SingletonLock");
        let singleton = format!("fixture-host-{}", browser.id());
        symlink(&singleton, &lock).unwrap();
        let refusal =
            gitterm_browser::browser_control::verify_profile_released(&profile).unwrap_err();
        assert!(
            refusal
                .to_string()
                .contains("refuse live browser-profile ownership")
        );

        let lifetime = Lifetime::acquire(&roots).and_then(Lifetime::finish);
        assert!(browser.try_wait().unwrap().is_none());
        drop(browser.stdin.take());
        assert!(browser.wait().unwrap().success());
        lifetime.unwrap();
        assert_eq!(
            fs::read_link(lock).unwrap(),
            std::path::Path::new(&singleton)
        );
        assert!(!roots.root().join(RECOVERY).exists());
    }

    #[cfg(unix)]
    #[gpui::test]
    fn tru274_w6a_bg111_signal_child(cx: &mut gpui::TestAppContext) {
        let Some(root) = std::env::var_os("GITTERM_W6A_SIGNAL_ROOT") else {
            return;
        };
        let root = PathBuf::from(root);
        cx.background_executor.allow_parking();
        let roots = roots(&root);
        let lifetime = Lifetime::acquire(&roots).unwrap();
        let marker = lifetime.marker.clone();
        let drained = root.join("drained");
        lifetime.barrier.register("placeholder", move || {
            std::fs::write(drained, "drained")?;
            Ok(())
        });
        cx.update(|cx| {
            cx.set_global(lifetime.barrier.clone());
            cx.set_global(Shutdown::new(lifetime));
            crate::install_app_menus(cx);
        });
        cx.run_until_parked();
        std::fs::write(root.join("ready"), "ready").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        while !gitterm_core::shutdown::signal_requested() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        assert!(root.join("drained").is_file());
        assert!(!marker.exists());
    }

    #[cfg(unix)]
    #[test]
    fn tru274_w6a_bg111_sigint_and_sigterm_drain_orderly() {
        for signal in ["-INT", "-TERM"] {
            let root = tempfile::tempdir_in("/private/tmp").unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "lifetime::tests::tru274_w6a_bg111_signal_child",
                    "--nocapture",
                ])
                .env("GITTERM_W6A_SIGNAL_ROOT", root.path())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !root.path().join("ready").exists() {
                if child.try_wait().unwrap().is_some() {
                    break;
                }
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(root.path().join("ready").exists());
            // This PID is exclusively the child this test just started.
            assert!(
                std::process::Command::new("/bin/kill")
                    .args([signal, &child.id().to_string()])
                    .status()
                    .unwrap()
                    .success()
            );
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn startup_child() {
        let Some(dir) = std::env::var_os("GITTERM_GPUI_LIFETIME_CHILD") else {
            return;
        };
        let roots = roots(&PathBuf::from(dir));
        if std::env::var_os("GITTERM_GPUI_SURVIVOR").is_some() {
            use std::io::Write as _;
            gitterm_core::worker_process::record_process(
                &roots.root().join("survivor-launch.json"),
                std::process::id(),
            )
            .unwrap();
            println!("SURVIVOR-READY");
            std::io::stdout().flush().unwrap();
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
            return;
        }
        let error = Lifetime::acquire(&roots)
            .map(drop)
            .expect_err("replacement started")
            .to_string();
        assert!(
            error.contains("already in use") || error.contains("unresolved prior shutdown"),
            "{error}"
        );
        assert!(!roots.root().join("writer-started").exists());
    }
    fn replacement(dir: &std::path::Path) {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lifetime::tests::startup_child", "--nocapture"])
            .env("GITTERM_GPUI_LIFETIME_CHILD", dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[test]
    fn contention_refuses_before_writer_or_seed_and_other_root_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let roots = roots(dir.path());
        let lifetime = Lifetime::acquire(&roots).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(roots.root())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o077,
                0
            );
        }
        let tasks = roots.root().join("tasks.json");
        std::fs::write(&tasks, b"unchanged").unwrap();
        let before = std::fs::read(&tasks).unwrap();
        replacement(dir.path());
        assert_eq!(std::fs::read(&tasks).unwrap(), before);
        assert!(!roots.root().join(".writer").exists());
        let other = tempfile::tempdir().unwrap();
        Lifetime::acquire(&self::roots(other.path()))
            .unwrap()
            .finish()
            .unwrap();
        lifetime.finish().unwrap();
    }
    #[test]
    fn lock_outlives_delayed_chat_and_reaper_completion() {
        let dir = tempfile::tempdir().unwrap();
        let roots = roots(dir.path());
        let lifetime = Lifetime::acquire(&roots).unwrap();
        let (begin, begun) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        lifetime.barrier.register("chat-runtimes", move || {
            begin.send(()).unwrap();
            released.recv().unwrap();
            Ok(())
        });
        let (reap, reaping) = std::sync::mpsc::channel();
        let (done, completed) = std::sync::mpsc::channel();
        lifetime.barrier.register("task-host-reaper", move || {
            reap.send(()).unwrap();
            completed.recv().unwrap();
            Ok(())
        });
        let finish = std::thread::spawn(move || lifetime.finish());
        begun.recv_timeout(Duration::from_secs(5)).unwrap();
        replacement(dir.path());
        release.send(()).unwrap();
        reaping.recv_timeout(Duration::from_secs(5)).unwrap();
        replacement(dir.path());
        done.send(()).unwrap();
        finish.join().unwrap().unwrap();
        StateLock::acquire(roots.root()).unwrap();
        assert!(!roots.root().join(RECOVERY).exists());
    }
    #[cfg(unix)]
    #[test]
    fn recovery_replaces_a_hard_linked_marker_without_writing_through_it() {
        let dir = tempfile::tempdir().unwrap();
        let roots = roots(dir.path());
        std::fs::create_dir_all(roots.root()).unwrap();
        let other = roots.root().join("settings-fixture.json");
        std::fs::write(&other, b"keep me").unwrap();
        std::fs::hard_link(&other, roots.root().join(RECOVERY)).unwrap();
        Lifetime::acquire(&roots).unwrap().finish().unwrap();
        assert_eq!(std::fs::read(&other).unwrap(), b"keep me");
        assert!(!roots.root().join(RECOVERY).exists());
    }
    #[test]
    fn timeout_is_labelled_retains_marker_and_allows_recovery_without_live_launches() {
        let dir = tempfile::tempdir().unwrap();
        let roots = roots(dir.path());
        let lifetime = Lifetime::acquire(&roots).unwrap();
        let (release, released) = std::sync::mpsc::channel();
        lifetime.barrier.register("delayed-reaper", move || {
            let _ = released.recv();
            Ok(())
        });
        let began = std::time::Instant::now();
        let error = lifetime
            .finish_with_timeout(Duration::from_millis(30))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("delayed-reaper") && error.contains("timeout"),
            "{error}"
        );
        assert!(began.elapsed() < Duration::from_secs(5));
        StateLock::acquire(roots.root()).unwrap();
        assert!(roots.root().join(RECOVERY).exists());
        release.send(()).unwrap();
        Lifetime::acquire(&roots).unwrap().finish().unwrap();
    }
    #[test]
    fn crash_refuses_live_identity_recovers_dead_or_reused_pid_and_preserves_stale_profile() {
        let dir = tempfile::tempdir().unwrap();
        let roots = roots(dir.path());
        // Simulate loss of the app guard, with a recorded child surviving it.
        let lifetime = Lifetime::acquire(&roots).unwrap();
        let tasks = roots.root().join("tasks.json");
        let identities = br#"{"schema_version":1,"tasks":[],"delegations":[]}"#;
        std::fs::write(&tasks, identities).unwrap();
        let mut survivor = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lifetime::tests::startup_child", "--nocapture"])
            .env("GITTERM_GPUI_LIFETIME_CHILD", dir.path())
            .env("GITTERM_GPUI_SURVIVOR", "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::BufRead as _;
        let mut output = std::io::BufReader::new(survivor.stdout.take().unwrap());
        loop {
            let mut line = String::new();
            assert_ne!(output.read_line(&mut line).unwrap(), 0, "survivor exited");
            if line.contains("SURVIVOR-READY") {
                break;
            }
        }
        let identity = serde_json::from_slice(
            &std::fs::read(roots.root().join("survivor-launch.json")).unwrap(),
        )
        .unwrap();
        let mut task = crate::tasks::fixture_task("orphan", "Orphan fixture", "task/orphan");
        task.sessions.push(gitterm_core::tasks::TaskSessionRecord {
            task_session_id: "survivor".into(),
            label: "fixture".into(),
            harness: None,
            conversation: None,
            objective_delivery: Default::default(),
            worker: None,
            extra: Default::default(),
            launch_identity: Some(identity),
            created_at: task.created_at.clone(),
            updated_at: task.updated_at.clone(),
        });
        let identities = serde_json::to_vec(&gitterm_core::tasks::TaskStoreDocument {
            tasks: vec![task],
            ..Default::default()
        })
        .unwrap();
        std::fs::write(&tasks, &identities).unwrap();
        let mut lifetime = lifetime;
        lifetime.active = false; // Simulate process death, bypassing clean Drop.
        drop(lifetime);
        replacement(dir.path());
        let error = Lifetime::acquire(&roots).map(drop).unwrap_err().to_string();
        assert!(
            error.contains(&format!("PID {} is still alive", survivor.id())),
            "{error}"
        );
        // A live PID with a different birth time is not the recorded launch.
        let mut reused: gitterm_core::tasks::TaskStoreDocument =
            serde_json::from_slice(&identities).unwrap();
        reused.tasks[0].sessions[0]
            .launch_identity
            .as_mut()
            .unwrap()
            .birth = "0".into();
        std::fs::write(&tasks, serde_json::to_vec(&reused).unwrap()).unwrap();
        Lifetime::acquire(&roots).unwrap().finish().unwrap();
        // A recorded PID now owned by another user (EPERM; launchd is root)
        // cannot be our launch and must not block startup.
        reused.tasks[0].sessions[0]
            .launch_identity
            .as_mut()
            .unwrap()
            .pid = 1;
        std::fs::write(&tasks, serde_json::to_vec(&reused).unwrap()).unwrap();
        std::fs::write(roots.root().join(RECOVERY), b"simulated crash").unwrap();
        Lifetime::acquire(&roots).unwrap().finish().unwrap();
        std::fs::write(&tasks, &identities).unwrap();
        std::fs::write(roots.root().join(RECOVERY), b"simulated crash").unwrap();
        assert!(
            survivor.try_wait().unwrap().is_none(),
            "refusal must not signal the survivor"
        );
        drop(survivor.stdin.take());
        assert!(survivor.wait().unwrap().success());
        assert_eq!(std::fs::read(&tasks).unwrap(), identities);
        // A dead recorded launch no longer blocks replacement; stale singleton
        // files belong to Chrome and must survive both startup and shutdown.
        let profile = roots.root().join("browser-profile");
        std::fs::create_dir(&profile).unwrap();
        std::fs::write(profile.join("SingletonLock"), b"broken fixture").unwrap();
        Lifetime::acquire(&roots).unwrap().finish().unwrap();
        assert!(profile.join("SingletonLock").exists());
        assert_eq!(std::fs::read(&tasks).unwrap(), identities);
    }

    #[test]
    fn startup_error_releases_marker_and_drains_before_returning() {
        let dir = tempfile::tempdir().unwrap();
        let roots = roots(dir.path());
        let drained = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let result = (|| -> Result<()> {
            let lifetime = Lifetime::acquire(&roots)?;
            let drained = drained.clone();
            lifetime.barrier.register("startup-writer", move || {
                drained.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            });
            anyhow::bail!("startup rejected folders")
        })();
        assert!(result.is_err());
        assert!(drained.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!roots.root().join(RECOVERY).exists());
        Lifetime::acquire(&roots).unwrap().finish().unwrap();
    }

    #[gpui::test]
    fn quit_action_prepares_entities_and_drains_before_platform_quit(
        cx: &mut gpui::TestAppContext,
    ) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        cx.background_executor.allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let roots = roots(dir.path());
        let lifetime = Lifetime::acquire(&roots).unwrap();
        let barrier = lifetime.barrier.clone();
        let app = cx.new_app();
        let shutdown = Shutdown::new(lifetime);
        let surviving = shutdown.clone();
        let prepared = std::rc::Rc::new(std::cell::Cell::new(false));
        let observed = prepared.clone();
        app.update(|cx| {
            cx.set_global(barrier.clone());
            cx.set_global(shutdown);
            cx.on_app_quit(move |_| {
                observed.set(true);
                barrier.register("entity-prepared", || Ok(()));
                std::future::ready(())
            })
            .detach();
            crate::install_app_menus(cx);
            cx.dispatch_action(&crate::app_menus::Quit);
        });
        assert!(prepared.get());
        assert!(surviving.owner.borrow().is_none());
        assert!(!roots.root().join(RECOVERY).exists());
        StateLock::acquire(roots.root()).unwrap();
    }
}

/// Stage 4 (review finding 4, `old_writers_fenced` GPUI half): the agent
/// holds the desktop root's lock as its fence; a Live lifetime never takes
/// it, so the agent can activate and keep it while the app runs.
#[test]
fn live_lifetime_never_takes_the_desktop_lock() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("desktop");
    let home = temp.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let preview = Arc::new(
        Preview::validate(
            &temp.path().join("presentation"),
            gitterm_core::preview::ProtectedRoots::new(&home, [source.clone()]).unwrap(),
        )
        .unwrap(),
    );
    let startup = Lifetime::check_startup(&preview).unwrap();
    let lifetime = startup.publish().unwrap();
    let agent_fence = StateLock::acquire(&source).expect("the app holds no desktop lock");
    lifetime.finish().unwrap();
    drop(agent_fence);
}
