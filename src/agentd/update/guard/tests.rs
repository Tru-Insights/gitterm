use std::{
    cell::{Cell, RefCell},
    panic::{catch_unwind, AssertUnwindSafe},
    path::Path,
};

use super::*;
use crate::agentd::update::{
    receipt::{previous_failure, FileIdentity, UpdatePolicy},
    supervisor::Job,
};

thread_local! {
    static POINT: Cell<usize> = const { Cell::new(0) };
    static STOP_AT: Cell<usize> = const { Cell::new(0) };
}

struct Interrupted;

pub(in crate::agentd::update) fn durable_step() {
    let count = POINT.get() + 1;
    POINT.set(count);
    if STOP_AT.get() == count {
        std::panic::panic_any(Interrupted);
    }
}

#[derive(Clone, Copy, Debug)]
enum Candidate {
    Good,
    Exits,
    HungWithLock,
}

struct Fixture {
    _root: tempfile::TempDir,
    paths: Paths,
    supervisor: FakeLaunchd,
}

struct FakeLaunchd {
    paths: Paths,
    candidate: Candidate,
    // None is unloaded, Some(true) has the new plist generation.
    loaded: Cell<Option<bool>>,
    candidate_lock: RefCell<Option<UpdateLock>>,
    calls: RefCell<Vec<&'static str>>,
}

impl FakeLaunchd {
    fn new(paths: Paths, candidate: Candidate) -> Self {
        Self {
            paths,
            candidate,
            loaded: Cell::new(Some(false)),
            candidate_lock: RefCell::new(None),
            calls: RefCell::new(Vec::new()),
        }
    }

    fn load(&self, plist: &Path) -> Result<()> {
        let new = fs::read_to_string(plist)? == "candidate plist";
        self.loaded.set(Some(new));
        if new {
            match self.candidate {
                Candidate::Good => {
                    let lock = UpdateLock::acquire(&self.paths.root, LOCK_WAIT)?;
                    let mut receipt = lock.read()?.context("candidate needs a receipt")?;
                    if receipt.state == UpdateState::Starting {
                        receipt.transition(UpdateState::Done)?;
                        lock.write(&receipt)?;
                    }
                }
                Candidate::Exits => (),
                Candidate::HungWithLock => {
                    let lock = UpdateLock::acquire(&self.paths.root, LOCK_WAIT)?;
                    if lock
                        .read()?
                        .is_some_and(|receipt| receipt.state == UpdateState::Starting)
                    {
                        self.candidate_lock.replace(Some(lock));
                    }
                }
            }
        }
        Ok(())
    }

    fn power_loss(&self, agent_first: bool) -> Result<()> {
        self.loaded.set(None);
        self.candidate_lock.replace(None);
        if agent_first {
            self.load(&self.paths.plist)?;
        }
        Ok(())
    }
}

impl Supervisor for FakeLaunchd {
    fn job(&self, label: &str) -> Result<Option<Job>> {
        assert_eq!(label, self.paths.label);
        Ok(self.loaded.get().map(|candidate| Job {
            pid: Some(123),
            generation: candidate.then(|| "fixture generation".into()),
        }))
    }

    fn bootstrap(&self, plist: &Path) -> Result<()> {
        assert!(self.loaded.get().is_none());
        self.calls.borrow_mut().push("bootstrap");
        // A guard crash after submitting bootstrap can leave the job live.
        self.load(plist)?;
        durable_step();
        Ok(())
    }

    fn bootout(&self, label: &str) -> Result<()> {
        assert_eq!(label, self.paths.label);
        assert!(self.loaded.get().is_some());
        self.calls.borrow_mut().push("bootout");
        self.loaded.set(None);
        self.candidate_lock.replace(None);
        durable_step();
        Ok(())
    }

    fn kick(&self, _: &str) -> Result<()> {
        panic!("fixture guard recovery cannot depend on a kick")
    }
}

impl Fixture {
    fn new(candidate: Candidate) -> Self {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path().to_owned(), "org.example.update-fixture");
        fs::create_dir_all(&paths.root).unwrap();
        fs::create_dir_all(paths.binary.parent().unwrap()).unwrap();
        fs::create_dir_all(paths.plist.parent().unwrap()).unwrap();
        fs::write(&paths.binary, "old binary").unwrap();
        fs::write(&paths.plist, "old plist").unwrap();
        fs::write(paths.old_binary(), "old binary").unwrap();
        fs::write(paths.old_plist(), "old plist").unwrap();
        fs::write(paths.next_binary(), "candidate binary").unwrap();
        fs::write(paths.next_plist(), "candidate plist").unwrap();
        let receipt = Receipt {
            request_id: "fixture".into(),
            kind: UpdateKind::Update,
            from: "6.0.0".into(),
            to: "6.0.1".into(),
            package: root.path().join("fixture.app"),
            sha256: hash_file(&paths.next_binary()).unwrap(),
            staged_identity: FileIdentity {
                device: 1,
                inode: 2,
            },
            prev_sha256: Some(hash_file(&paths.binary).unwrap()),
            prev_plist_sha256: Some(hash_file(&paths.plist).unwrap()),
            candidate_plist_sha256: Some(hash_file(&paths.next_plist()).unwrap()),
            candidate_generation: Some("fixture generation".into()),
            use_retained_backup: false,
            repair_only_sha256: None,
            policy: UpdatePolicy::Now,
            state: UpdateState::Activating,
            deadline_secs: 0,
            last_error: None,
            restore_origin: None,
            arm_nonce: Some("fixture arm".into()),
            finalized: false,
        };
        UpdateLock::try_acquire(&paths.root)
            .unwrap()
            .unwrap()
            .write(&receipt)
            .unwrap();
        let supervisor = FakeLaunchd::new(paths.clone(), candidate);
        Self {
            _root: root,
            paths,
            supervisor,
        }
    }

    fn run(&self) {
        supervise(&self.paths, &self.supervisor).unwrap();
    }

    fn settled(&self, success: bool) {
        let receipt = Receipt::read(&self.paths.root).unwrap().unwrap();
        assert!(receipt.finalized);
        assert_eq!(
            receipt.state,
            if success {
                UpdateState::Done
            } else {
                UpdateState::RolledBack
            }
        );
        assert_eq!(self.supervisor.loaded.get(), Some(success));
        assert_eq!(
            fs::read_to_string(&self.paths.binary).unwrap(),
            if success {
                "candidate binary"
            } else {
                "old binary"
            }
        );
        assert_eq!(
            fs::read_to_string(&self.paths.plist).unwrap(),
            if success {
                "candidate plist"
            } else {
                "old plist"
            }
        );
    }
}

#[test]
fn watchdog_restores_prev_and_interruption_matrix_converges() {
    let modes = [Candidate::Good, Candidate::Exits, Candidate::HungWithLock];
    for mode in modes {
        let success = matches!(mode, Candidate::Good);
        let clean = Fixture::new(mode);
        POINT.set(0);
        clean.run();
        let steps = POINT.get();
        clean.settled(success);
        assert!(steps > 6);
        for restart in [None, Some(false), Some(true)] {
            for fault in 1..=steps {
                let fixture = Fixture::new(mode);
                POINT.set(0);
                STOP_AT.set(fault);
                let stopped = catch_unwind(AssertUnwindSafe(|| fixture.run()));
                STOP_AT.set(0);
                let stopped = stopped.expect_err("the interrupt must be reached");
                assert!(stopped.is::<Interrupted>());
                if let Some(agent_first) = restart {
                    fixture.supervisor.power_loss(agent_first).unwrap();
                }
                fixture.run();
                if restart == Some(false) && fixture.supervisor.loaded.get().is_none() {
                    fixture.supervisor.load(&fixture.paths.plist).unwrap();
                }
                fixture.settled(success);
            }
        }
    }
}

#[test]
fn stale_loaded_plist_is_booted_out_during_starting_reentry() {
    let fixture = Fixture::new(Candidate::Good);
    let paths = &fixture.paths;
    fs::copy(paths.next_binary(), &paths.binary).unwrap();
    fs::copy(paths.next_plist(), &paths.plist).unwrap();
    let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
    let mut receipt = lock.read().unwrap().unwrap();
    receipt.transition(UpdateState::Starting).unwrap();
    lock.write(&receipt).unwrap();
    drop(lock);
    assert_eq!(fixture.supervisor.loaded.get(), Some(false));
    fixture.run();
    fixture.settled(true);
    assert_eq!(
        &*fixture.supervisor.calls.borrow(),
        &["bootout", "bootstrap"]
    );
}

#[test]
fn never_ran_is_not_failed() {
    let fixture = Fixture::new(Candidate::Good);
    fs::write(fixture.paths.next_binary(), "damaged fixture").unwrap();
    fixture.run();
    fixture.settled(false);
    let receipt = Receipt::read(&fixture.paths.root).unwrap().unwrap();
    assert_eq!(receipt.last_error.unwrap().code, "candidate_never_ran");
    assert_eq!(
        previous_failure(&fixture.paths.root, &receipt.sha256).unwrap(),
        None
    );
}

#[test]
fn finalized_receipt_leaves_an_owner_stopped_agent_unloaded() {
    let fixture = Fixture::new(Candidate::Good);
    fixture.run();
    fixture.supervisor.power_loss(false).unwrap();
    let actions = fixture.supervisor.calls.borrow().len();
    fixture.run();
    assert_eq!(fixture.supervisor.calls.borrow().len(), actions);
    assert_eq!(fixture.supervisor.loaded.get(), None);
}

#[test]
fn cancellation_and_a_successor_arm_survive_finalization() {
    let fixture = Fixture::new(Candidate::Good);
    let paths = &fixture.paths;
    let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
    let mut receipt = lock.read().unwrap().unwrap();
    let first = Arm::claim(&lock).unwrap();
    receipt.arm_nonce = Some(first.nonce.clone());
    lock.write(&receipt).unwrap();
    drop(lock);
    let first_watch = first.watch_and_ack(&paths.root).unwrap().unwrap();
    activate(paths, &fixture.supervisor, &receipt).unwrap();
    let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
    let completed = lock.read().unwrap().unwrap();
    assert_eq!(completed.state, UpdateState::Done);
    let successor = Arm::claim(&lock).unwrap();
    drop(lock);
    finalize(paths, &fixture.supervisor, &completed).unwrap();
    assert_eq!(Arm::read(&paths.root).unwrap(), Some(successor.clone()));
    let mut watched = Some((first, first_watch));
    assert!(watch_arm(paths, &mut watched).unwrap());
    assert_eq!(watched.as_ref().unwrap().0, successor);
    let ack: serde_json::Value = read_json(&paths.root.join(".agent-update-arm-ack.json"))
        .unwrap()
        .unwrap();
    assert_eq!(ack["nonce"], successor.nonce);
    let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
    successor.remove_if_current(&lock).unwrap();
    drop(lock);
    assert!(!watch_arm(paths, &mut watched).unwrap());
    fixture.settled(true);
}

#[test]
fn guard_unavailable_leaves_the_agent_running() {
    struct DisabledGuard;

    impl Supervisor for DisabledGuard {
        fn job(&self, label: &str) -> Result<Option<Job>> {
            assert!(label.ends_with(".update-guard"));
            Ok(None)
        }
        fn bootstrap(&self, plist: &Path) -> Result<()> {
            assert!(plist
                .file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with(".update-guard.plist"));
            bail!("fixture guard is disabled")
        }
        fn bootout(&self, _: &str) -> Result<()> {
            panic!("preflight cannot boot out the serving agent")
        }
        fn kick(&self, _: &str) -> Result<()> {
            panic!("preflight must stop when bootstrap fails")
        }
    }

    let fixture = Fixture::new(Candidate::Good);
    let paths = &fixture.paths;
    let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
    let mut pending = lock.read().unwrap().unwrap();
    pending.kind = UpdateKind::Transition;
    pending.state = UpdateState::Staged;
    pending.arm_nonce = None;
    let bundle_binary = super::super::package::package_binary(&pending.package);
    fs::create_dir_all(bundle_binary.parent().unwrap()).unwrap();
    fs::copy(paths.next_binary(), &bundle_binary).unwrap();
    pending.staged_identity =
        super::super::files::file_identity(&fs::File::open(paths.next_binary()).unwrap()).unwrap();
    lock.write(&pending).unwrap();
    drop(lock);
    let failed = match super::super::activation::arm(paths, &pending, &DisabledGuard) {
        Ok(_) => panic!("disabled guard was armed"),
        Err(error) => error,
    };
    assert!(format!("{failed:#}").contains("fixture guard is disabled"));
    assert!(Arm::read(&paths.root).unwrap().is_none());
    assert_eq!(
        Receipt::read(&paths.root).unwrap().unwrap().state,
        UpdateState::Staged
    );
    assert_eq!(fs::read_to_string(&paths.binary).unwrap(), "old binary");
    assert_eq!(fs::read_to_string(&paths.plist).unwrap(), "old plist");
}

#[test]
fn interrupted_arming_keeps_the_installed_pair_and_can_retry() {
    use crate::agentd::update::{
        activation,
        files::faults::{Interrupt, Point},
        package,
    };

    struct AckGuard<'a> {
        paths: &'a Paths,
        loaded: Cell<bool>,
    }
    impl Supervisor for AckGuard<'_> {
        fn job(&self, label: &str) -> Result<Option<Job>> {
            assert_eq!(label, self.paths.guard_label());
            Ok(self.loaded.get().then(|| Job {
                pid: Some(std::process::id() as i32),
                generation: None,
            }))
        }

        fn bootstrap(&self, plist: &Path) -> Result<()> {
            assert_eq!(plist, self.paths.guard_plist());
            self.loaded.set(true);
            Ok(())
        }

        fn bootout(&self, _: &str) -> Result<()> {
            panic!("the preparer must leave the agent running");
        }

        fn kick(&self, label: &str) -> Result<()> {
            assert_eq!(label, self.paths.guard_label());
            let arm = Arm::read(&self.paths.root)?.context("no fixture arm")?;
            assert!(arm.watch_and_ack(&self.paths.root)?.is_some());
            Ok(())
        }
    }

    for (point, path) in [
        (Point::PartialCopy, Paths::old_binary as fn(&Paths) -> _),
        (Point::AfterRename, Paths::old_plist),
        (Point::PartialCopy, Paths::guard_binary),
        (Point::BeforeSync, Paths::guard_plist),
    ] {
        let fixture = Fixture::new(Candidate::Good);
        let paths = &fixture.paths;
        let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
        let mut receipt = lock.read().unwrap().unwrap();
        receipt.kind = UpdateKind::Transition;
        receipt.state = UpdateState::Staged;
        receipt.arm_nonce = None;
        let package_binary = package::package_binary(&receipt.package);
        fs::create_dir_all(package_binary.parent().unwrap()).unwrap();
        fs::copy(paths.next_binary(), &package_binary).unwrap();
        receipt.staged_identity = crate::agentd::update::files::file_identity(
            &fs::File::open(paths.next_binary()).unwrap(),
        )
        .unwrap();
        lock.write(&receipt).unwrap();
        drop(lock);

        let supervisor = AckGuard {
            paths,
            loaded: Cell::new(false),
        };
        let interrupt = Interrupt::at(path(paths), point);
        let interrupted = catch_unwind(AssertUnwindSafe(|| {
            activation::arm(paths, &receipt, &supervisor)
        }));
        drop(interrupt);
        assert!(interrupted.is_err());
        assert!(Arm::read(&paths.root).unwrap().is_none());
        assert_eq!(
            Receipt::read(&paths.root).unwrap().unwrap().state,
            UpdateState::Staged
        );
        assert_eq!(fs::read_to_string(&paths.binary).unwrap(), "old binary");
        assert_eq!(fs::read_to_string(&paths.plist).unwrap(), "old plist");

        let armed = activation::arm(paths, &receipt, &supervisor).unwrap();
        armed.disarm(paths).unwrap();
        assert_eq!(
            hash_file(&paths.old_binary()).unwrap(),
            receipt.prev_sha256.unwrap()
        );
        assert_eq!(
            hash_file(&paths.old_plist()).unwrap(),
            receipt.prev_plist_sha256.unwrap()
        );
    }
}

#[test]
fn interrupted_rollback_receipt_keeps_the_candidate_or_restores_the_old_pair() {
    use crate::agentd::update::{
        activation::commit_rollback,
        files::faults::{Interrupt, Point},
    };
    for point in [Point::BeforeSync, Point::AfterRename] {
        let fixture = Fixture::new(Candidate::Good);
        let paths = &fixture.paths;
        let initial = Receipt::read(&paths.root).unwrap().unwrap();
        activate(paths, &fixture.supervisor, &initial).unwrap();
        let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
        let done = lock.read().unwrap().unwrap();
        let arm = Arm::claim(&lock).unwrap();
        let receipt_path = lock.root().join(".agent-update.json");
        drop(lock);
        let _watch = arm.watch_and_ack(&paths.root).unwrap().unwrap();

        let interrupt = Interrupt::at(receipt_path, point);
        let interrupted = catch_unwind(AssertUnwindSafe(|| {
            commit_rollback(paths, &done, &arm, false)
        }));
        drop(interrupt);
        assert!(interrupted.is_err(), "{interrupted:?}");
        if point == Point::BeforeSync {
            let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
            arm.remove_if_current(&lock).unwrap();
        }
        fixture.run();
        fixture.settled(point == Point::BeforeSync);
    }
}

#[test]
fn damaged_backup_is_rejected() {
    let fixture = Fixture::new(Candidate::Exits);
    fs::write(fixture.paths.old_binary(), "damaged old binary").unwrap();
    fs::write(fixture.paths.guard_binary(), "old binary").unwrap();
    for _ in 0..ATTEMPT_LIMIT {
        let error = supervise(&fixture.paths, &fixture.supervisor).unwrap_err();
        assert!(format!("{error:#}").contains("no longer matches"));
    }
    fixture.run();
    let receipt = Receipt::read(&fixture.paths.root).unwrap().unwrap();
    assert!(receipt.finalized);
    assert_eq!(receipt.state, UpdateState::Failed);
    assert_eq!(receipt.repair_only_hash(), Some(receipt.sha256.as_str()));
    assert_eq!(receipt.last_error.unwrap().code, "restore_failed");
    assert_eq!(
        fs::read_to_string(&fixture.paths.binary).unwrap(),
        "candidate binary"
    );
}

const SCRATCH_ROOT: &str = "GITTERM_SLICE4_SCRATCH_HOME";
const SCRATCH_LABEL: &str = "GITTERM_SLICE4_SCRATCH_LABEL";
const SCRATCH_ARM_POINT: &str = "GITTERM_SLICE4_SCRATCH_ARM_POINT";
const REHEARSAL_DEFAULT_PATHS: &str = "GITTERM_STAGE8_REHEARSAL_DEFAULT_PATHS";

#[path = "release_tests.rs"]
mod release;

#[test]
#[ignore = "runs only as a randomized launchd scratch child"]
fn launchd_scratch_child() {
    let Ok(root) = std::env::var(SCRATCH_ROOT) else {
        return;
    };
    let label = std::env::var(SCRATCH_LABEL).unwrap();
    assert!(label.starts_with("org.example.gitterm-slice4."));
    assert!(
        Path::new(&root)
            .canonicalize()
            .unwrap()
            .starts_with("/private/tmp")
            || Path::new(&root)
                .canonicalize()
                .unwrap()
                .starts_with("/private/var/folders")
    );
    let mut paths = Paths::under(root.into(), &label);
    if std::env::var_os(REHEARSAL_DEFAULT_PATHS).is_some() {
        paths.plist = rehearsal_service_plist(&paths);
    }
    if let Ok(point) = std::env::var(SCRATCH_ARM_POINT) {
        let supervisor = Launchd::current();
        let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
        let arm = Arm::claim(&lock).unwrap();
        drop(lock);
        assert!(matches!(
            point.as_str(),
            "claimed" | "acknowledged" | "committed" | "armed-guard-killed"
        ));
        if point != "claimed" {
            arm.wait_for_ack(&paths, &supervisor).unwrap();
        }
        if point == "armed-guard-killed" {
            let guard = paths.guard_label();
            let pid = supervisor.job(&guard).unwrap().unwrap().pid.unwrap();
            // SAFETY: The parent bootstrapped this randomized fixture job and
            // wait_for_ack verified the daemon PID against its nonce.
            assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let ack =
                    read_json::<serde_json::Value>(&paths.root.join(".agent-update-arm-ack.json"))
                        .unwrap();
                if let Some(ack) = ack {
                    let replacement = supervisor.job(&guard).unwrap().and_then(|job| job.pid);
                    if replacement.is_some_and(|new| new != pid && ack["pid"] == new)
                        && ack["nonce"] == arm.nonce
                    {
                        break;
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "launchd did not restart the armed guard"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        if point == "committed" {
            let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
            let mut receipt = lock.read().unwrap().unwrap();
            receipt.arm_nonce = Some(arm.nonce);
            receipt.transition(UpdateState::Activating).unwrap();
            lock.write(&receipt).unwrap();
        }
        // SAFETY: Only this isolated installer fixture is killed.
        unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
        unreachable!("scratch activator survived its kill");
    }
    let supervisor = CrashAfterBootout {
        native: Launchd::current(),
        paths: paths.clone(),
    };
    supervise(&paths, &supervisor).unwrap();
}

fn rehearsal_service_plist(paths: &Paths) -> std::path::PathBuf {
    use crate::agentd::config::AGENT_SERVICE_LABEL;
    paths
        .plist
        .with_file_name(format!("{AGENT_SERVICE_LABEL}.plist"))
}

struct CrashAfterBootout {
    native: Launchd,
    paths: Paths,
}

impl Supervisor for CrashAfterBootout {
    fn job(&self, label: &str) -> Result<Option<Job>> {
        self.native.job(label)
    }

    fn bootstrap(&self, plist: &Path) -> Result<()> {
        self.native.bootstrap(plist)
    }

    fn bootout(&self, label: &str) -> Result<()> {
        let result = self.native.bootout(label);
        let crash = self.paths.root.join("crash-after-bootout");
        if crash.try_exists()? {
            let deadline = Instant::now() + BOOTOUT_WAIT;
            while self.native.job(label)?.is_some() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            assert!(self.native.job(label)?.is_none());
            fs::remove_file(&crash)?;
            fs::write(self.paths.root.join("bootout-interrupted"), b"")?;
            // SAFETY: only this explicitly launched scratch child is killed.
            unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
        }
        result
    }

    fn kick(&self, label: &str) -> Result<()> {
        self.native.kick(label)
    }
}

struct Scratch {
    paths: Paths,
    supervisor: Launchd,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        for label in [&self.paths.label, &self.paths.guard_label()] {
            if !matches!(self.supervisor.job(label), Ok(None)) {
                let _ = self.supervisor.bootout(label);
            }
            let deadline = Instant::now() + BOOTOUT_WAIT;
            while !matches!(self.supervisor.job(label), Ok(None)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        let output = std::process::Command::new("/bin/launchctl")
            .arg("list")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(!String::from_utf8_lossy(&output.stdout).contains(&self.paths.label));
    }
}

fn scratch_plist(
    path: &Path,
    label: &str,
    program: Vec<String>,
    environment: &[(&str, String)],
    keep_alive: plist::Value,
) {
    let mut properties = plist::Dictionary::new();
    properties.insert("Label".into(), label.into());
    properties.insert(
        "ProgramArguments".into(),
        plist::Value::Array(program.into_iter().map(plist::Value::from).collect()),
    );
    properties.insert("RunAtLoad".into(), true.into());
    properties.insert("KeepAlive".into(), keep_alive);
    properties.insert(
        "StandardErrorPath".into(),
        path.with_extension("stderr").to_str().unwrap().into(),
    );
    properties.insert(
        "EnvironmentVariables".into(),
        plist::Value::Dictionary(
            environment
                .iter()
                .map(|(key, value)| (*key, value.clone()))
                .collect(),
        ),
    );
    plist::to_file_xml(path, &properties).unwrap();
}

#[test]
#[ignore = "uses macOS launchd with randomized scratch labels"]
fn scratch_launchd_recovers_without_manual_kick() {
    use std::os::unix::process::ExitStatusExt as _;

    let installers = [false, true].into_iter().flat_map(|loaded| {
        ["claimed", "acknowledged", "committed", "armed-guard-killed"]
            .map(|point| (false, loaded, Some(point)))
    });
    let prefix = std::env::var("GITTERM_SLICE4_SCRATCH_PREFIX")
        .unwrap_or_else(|_| "org.example.gitterm-slice4.".into());
    assert!(prefix.starts_with("org.example.gitterm-slice4."));
    for (kill_guard, agent_first, arm_point) in [(true, true, None), (false, false, None)]
        .into_iter()
        .chain(installers)
    {
        let root = tempfile::tempdir().unwrap();
        let label = format!("{prefix}{}", uuid::Uuid::new_v4().simple());
        let paths = Paths::under(root.path().canonicalize().unwrap(), &label);
        fs::create_dir_all(&paths.root).unwrap();
        fs::create_dir_all(paths.binary.parent().unwrap()).unwrap();
        fs::create_dir_all(paths.plist.parent().unwrap()).unwrap();
        let scratch = Scratch {
            paths: paths.clone(),
            supervisor: Launchd::current(),
        };
        let marker = paths.root.join("serving");
        let output = vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf '%s' \"$$\" > \"$1\"; exec /bin/sleep 90".into(),
            "fixture".into(),
            marker.to_str().unwrap().into(),
        ];
        let home = paths.home.to_str().unwrap().to_owned();
        scratch_plist(
            &paths.plist,
            &label,
            output,
            &[("HOME", home.clone())],
            true.into(),
        );
        fs::copy(&paths.plist, paths.old_plist()).unwrap();
        scratch_plist(
            &paths.next_plist(),
            &label,
            vec!["/bin/sh".into(), "-c".into(), "exit 42".into()],
            &[
                ("HOME", home.clone()),
                (super::super::paths::GENERATION_ENV, "fixture".into()),
            ],
            true.into(),
        );
        fs::write(&paths.binary, "old").unwrap();
        fs::write(paths.old_binary(), "old").unwrap();
        fs::write(paths.next_binary(), "candidate").unwrap();
        if kill_guard {
            fs::write(paths.root.join("crash-after-bootout"), b"").unwrap();
        }
        let mut arguments = vec![
            std::env::current_exe().unwrap().to_str().unwrap().into(),
            "--ignored".into(),
            "--exact".into(),
            "agentd::update::guard::tests::launchd_scratch_child".into(),
        ];
        arguments.push("--nocapture".into());
        scratch_plist(
            &paths.guard_plist(),
            &paths.guard_label(),
            arguments,
            &[
                (SCRATCH_ROOT, home.clone()),
                (SCRATCH_LABEL, label.clone()),
                ("HOME", home.clone()),
            ],
            plist::Value::Dictionary([("SuccessfulExit", false)].into_iter().collect()),
        );
        if agent_first {
            scratch.supervisor.bootstrap(&paths.plist).unwrap();
        }
        let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
        lock.write(&Receipt {
            request_id: "scratch".into(),
            kind: UpdateKind::Transition,
            from: "6.0.0".into(),
            to: "6.0.1".into(),
            package: paths.home.join("app"),
            sha256: hash_file(&paths.next_binary()).unwrap(),
            staged_identity: FileIdentity {
                device: 1,
                inode: 2,
            },
            prev_sha256: Some(hash_file(&paths.old_binary()).unwrap()),
            prev_plist_sha256: Some(hash_file(&paths.old_plist()).unwrap()),
            candidate_plist_sha256: Some(hash_file(&paths.next_plist()).unwrap()),
            candidate_generation: Some("fixture".into()),
            use_retained_backup: false,
            repair_only_sha256: None,
            policy: UpdatePolicy::Now,
            state: if arm_point.is_some() {
                UpdateState::Staged
            } else {
                UpdateState::Activating
            },
            deadline_secs: 1,
            last_error: None,
            restore_origin: None,
            arm_nonce: arm_point.is_none().then(|| "scratch".into()),
            finalized: false,
        })
        .unwrap();
        drop(lock);
        scratch.supervisor.bootstrap(&paths.guard_plist()).unwrap();
        if let Some(point) = arm_point {
            let outcome = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "agentd::update::guard::tests::launchd_scratch_child",
                ])
                .env(SCRATCH_ROOT, &home)
                .env(SCRATCH_LABEL, &label)
                .env(SCRATCH_ARM_POINT, point)
                .output()
                .unwrap();
            assert_eq!(
                outcome.status.signal(),
                Some(libc::SIGKILL),
                "{}",
                String::from_utf8_lossy(&outcome.stderr)
            );
            if point != "committed" {
                let receipt = Receipt::read(&paths.root).unwrap().unwrap();
                assert_eq!(receipt.state, UpdateState::Staged);
                assert_eq!(
                    scratch.supervisor.job(&paths.label).unwrap().is_some(),
                    agent_first
                );
                continue;
            }
        } else if !agent_first {
            let _ = scratch.supervisor.bootstrap(&paths.plist);
        }
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            let receipt = Receipt::read(&paths.root).unwrap().unwrap();
            if receipt.finalized && receipt.state == UpdateState::RolledBack {
                let serving = fs::read_to_string(&marker)
                    .ok()
                    .and_then(|text| text.parse::<i32>().ok());
                let current = scratch
                    .supervisor
                    .job(&paths.label)
                    .unwrap()
                    .and_then(|job| job.pid);
                if serving.is_some() && serving == current {
                    assert_eq!(
                        receipt.prev_plist_sha256.unwrap(),
                        hash_file(&paths.plist).unwrap()
                    );
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "scratch recovery did not finish: {receipt:?}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(fs::read_to_string(&paths.binary).unwrap(), "old");
        assert_eq!(paths.root.join("bootout-interrupted").exists(), kill_guard);
        assert!(scratch.supervisor.job(&paths.label).unwrap().is_some());
    }
}

#[test]
fn done_finalization_stops_after_five_failures() {
    let fixture = Fixture::new(Candidate::Good);
    let paths = &fixture.paths;
    let receipt = Receipt::read(&paths.root).unwrap().unwrap();
    activate(paths, &fixture.supervisor, &receipt).unwrap();
    fs::remove_file(paths.old_binary()).unwrap();
    for attempt in 1..=ATTEMPT_LIMIT {
        let outcome = supervise(paths, &fixture.supervisor);
        let current = Receipt::read(&paths.root).unwrap().unwrap();
        assert_eq!(current.state, UpdateState::Done);
        assert_eq!(current.finalized, attempt == ATTEMPT_LIMIT);
        assert_eq!(outcome.is_ok(), attempt == ATTEMPT_LIMIT);
    }
    let done = Receipt::read(&paths.root).unwrap().unwrap();
    assert!(!actionable(&done));
    let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
    let arm = Arm::claim(&lock).unwrap();
    drop(lock);
    let mut watched = None;
    assert!(watch_arm(paths, &mut watched).unwrap());
    let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
    arm.remove_if_current(&lock).unwrap();
    drop(lock);
    assert!(!watch_arm(paths, &mut watched).unwrap());
}

#[test]
fn repair_keeps_good_prev() {
    let fixture = Fixture::new(Candidate::Exits);
    let paths = &fixture.paths;
    fs::write(paths.prev_binary(), "earlier backup").unwrap();
    fs::write(paths.prev_plist(), "earlier backup plist").unwrap();
    fs::copy(&paths.binary, paths.next_binary()).unwrap();
    let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
    let mut receipt = lock.read().unwrap().unwrap();
    receipt.sha256 = hash_file(&paths.next_binary()).unwrap();
    lock.write(&receipt).unwrap();
    drop(lock);
    fixture.run();
    let receipt = Receipt::read(&paths.root).unwrap().unwrap();
    assert_eq!(receipt.state, UpdateState::Failed);
    assert!(receipt.repair_only_hash().is_none());
    let mut restore_failed = receipt.clone();
    restore_failed.last_error = Some(UpdateFailure {
        code: "restore_failed".into(),
        detail: "fixture equal-hash repair failed".into(),
    });
    mark_repair_only(paths, &mut restore_failed);
    assert!(restore_failed.repair_only_hash().is_none());
    assert_eq!(
        fs::read_to_string(paths.prev_binary()).unwrap(),
        "earlier backup"
    );
    assert_eq!(
        fs::read_to_string(paths.prev_plist()).unwrap(),
        "earlier backup plist"
    );
    assert_eq!(fs::read_to_string(&paths.plist).unwrap(), "old plist");
}

#[test]
fn lost_installed_pair_is_recovered_in_both_guard_states() {
    for state in [UpdateState::Activating, UpdateState::Starting] {
        let success = state == UpdateState::Activating;
        let fixture = Fixture::new(if success {
            Candidate::Good
        } else {
            Candidate::Exits
        });
        let paths = &fixture.paths;
        let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
        let mut receipt = lock.read().unwrap().unwrap();
        receipt.state = state;
        lock.write(&receipt).unwrap();
        drop(lock);
        fs::remove_file(&paths.binary).unwrap();
        fs::remove_file(&paths.plist).unwrap();
        // A stale loaded candidate alone is insufficient evidence of a usable pair.
        fixture.supervisor.loaded.set(Some(!success));
        fixture.run();
        fixture.settled(success);
    }
}

#[test]
fn update_lock_sound() {
    let mut seed = 313u32;
    let mut completions = [0, 0];
    for _ in 0..200 {
        let fixture = Fixture::new(Candidate::Exits);
        let paths = &fixture.paths;
        fs::copy(paths.next_binary(), &paths.binary).unwrap();
        fs::copy(paths.next_plist(), &paths.plist).unwrap();
        fixture.supervisor.loaded.set(Some(true));
        let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
        let mut receipt = lock.read().unwrap().unwrap();
        receipt.transition(UpdateState::Starting).unwrap();
        lock.write(&receipt).unwrap();
        drop(lock);
        let root = &paths.root;
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let round = seed >> 31;
        let (send, ready) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let candidate = scope.spawn(move || {
                if round == 0 {
                    ready.recv().unwrap();
                }
                let lock = UpdateLock::acquire(root, LOCK_WAIT).unwrap();
                let mut latest = lock.read().unwrap().unwrap();
                if latest.state == UpdateState::Starting {
                    latest.transition(UpdateState::Done).unwrap();
                    lock.write(&latest).unwrap();
                }
            });
            if round == 1 {
                candidate.join().unwrap();
            }
            begin_restore(paths, &fixture.supervisor, &receipt, "fixture deadline").unwrap();
            if round == 0 {
                send.send(()).unwrap();
            }
        });
        let latest = Receipt::read(root).unwrap().unwrap();
        let candidate_won = match latest.state {
            UpdateState::Done => {
                completions[0] += 1;
                true
            }
            UpdateState::Restoring => {
                completions[1] += 1;
                false
            }
            other => panic!("unexpected race winner: {other:?}"),
        };
        fixture.run();
        fixture.settled(candidate_won);
    }
    assert!(completions.into_iter().all(|count| count > 0));
}

#[test]
fn watchdog_deadline_is_awake_time() {
    let fixture = Fixture::new(Candidate::Exits);
    let paths = &fixture.paths;
    fs::copy(paths.next_binary(), &paths.binary).unwrap();
    fs::copy(paths.next_plist(), &paths.plist).unwrap();
    let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
    let mut receipt = lock.read().unwrap().unwrap();
    receipt.deadline_secs = 1;
    receipt.transition(UpdateState::Starting).unwrap();
    lock.write(&receipt).unwrap();
    drop(lock);
    let mut wall_elapsed = Duration::ZERO;
    let frozen_uptime = Instant::now();
    wait_starting(paths, &fixture.supervisor, &receipt, &mut None, || {
        wall_elapsed += Duration::from_secs(300);
        if wall_elapsed == Duration::from_secs(900) {
            let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
            let mut receipt = lock.read().unwrap().unwrap();
            assert_eq!(receipt.state, UpdateState::Starting);
            receipt.transition(UpdateState::Done).unwrap();
            lock.write(&receipt).unwrap();
        }
        frozen_uptime
    })
    .unwrap();
    assert_eq!(wall_elapsed, Duration::from_secs(900));
    fixture.run();
    fixture.settled(true);
}

#[test]
fn plist_change_ordering() {
    let fixture = Fixture::new(Candidate::Exits);
    fixture.run();
    fixture.settled(false);
    assert_eq!(
        &*fixture.supervisor.calls.borrow(),
        &["bootout", "bootstrap", "bootout", "bootstrap"]
    );
    assert_eq!(
        fs::read_to_string(&fixture.paths.plist).unwrap(),
        "old plist"
    );
}

#[test]
fn transition_update_guarded() {
    for (candidate, succeeds) in [(Candidate::Good, true), (Candidate::Exits, false)] {
        let fixture = Fixture::new(candidate);
        let lock = UpdateLock::try_acquire(&fixture.paths.root)
            .unwrap()
            .unwrap();
        let mut transition = lock.read().unwrap().unwrap();
        transition.kind = UpdateKind::Transition;
        lock.write(&transition).unwrap();
        drop(lock);
        fixture.run();
        fixture.settled(succeeds);
        let calls = fixture.supervisor.calls.borrow();
        assert_eq!(&calls[..2], &["bootout", "bootstrap"]);
        assert_eq!(calls.len(), if succeeds { 2 } else { 4 });
        assert_eq!(
            previous_failure(&fixture.paths.root, &transition.sha256)
                .unwrap()
                .is_some(),
            !succeeds,
        );
    }
}

#[test]
fn transition_rollback_before_done() {
    use super::super::activation::commit_rollback;

    for before_done in [true, false] {
        let fixture = Fixture::new(Candidate::Exits);
        let paths = &fixture.paths;
        let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
        let mut transition = lock.read().unwrap().unwrap();
        transition.kind = UpdateKind::Transition;
        if !before_done {
            transition.state = UpdateState::Done;
            transition.finalized = true;
            fs::copy(paths.next_binary(), &paths.binary).unwrap();
            fs::copy(paths.next_plist(), &paths.plist).unwrap();
            fixture.supervisor.loaded.set(Some(true));
        }
        lock.write(&transition).unwrap();
        let arm = Arm::claim(&lock).unwrap();
        drop(lock);
        let watch = arm.watch_and_ack(&paths.root).unwrap().unwrap();
        if !before_done {
            let error = commit_rollback(paths, &transition, &arm, true).unwrap_err();
            assert!(error.to_string().contains("completed or changed"));
            let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
            let arm = Arm::claim(&lock).unwrap();
            drop(lock);
            let _watch = arm.watch_and_ack(&paths.root).unwrap().unwrap();
            commit_rollback(paths, &transition, &arm, false).unwrap();
        } else {
            commit_rollback(paths, &transition, &arm, true).unwrap();
        }
        drop(watch);
        // Recovery starts from the durable rollback write alone.
        fixture.run();
        fixture.settled(false);
        assert_eq!(
            previous_failure(&paths.root, &transition.sha256)
                .unwrap()
                .unwrap()
                .code,
            "rolled_back_by_owner"
        );
    }
}

#[test]
fn same_id_explicit_retry_survives_guard_restart() {
    let fixture = Fixture::new(Candidate::Exits);
    let paths = &fixture.paths;
    let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
    let mut retry = lock.read().unwrap().unwrap();
    drop(lock);
    fixture.run();
    fixture.settled(false);
    let previous = previous_failure(&paths.root, &retry.sha256)
        .unwrap()
        .unwrap();
    assert_eq!(previous.code, "candidate_startup");
    fs::copy(&paths.binary, paths.old_binary()).unwrap();
    fs::copy(&paths.plist, paths.old_plist()).unwrap();
    fs::write(paths.next_binary(), "candidate binary").unwrap();
    fs::write(paths.next_plist(), "candidate plist").unwrap();
    retry.arm_nonce = Some("retry-arm".into());
    UpdateLock::try_acquire(&paths.root)
        .unwrap()
        .unwrap()
        .write(&retry)
        .unwrap();
    let restarted = FakeLaunchd::new(paths.clone(), Candidate::Good);
    supervise(paths, &restarted).unwrap();
    let done = Receipt::read(&paths.root).unwrap().unwrap();
    assert_eq!(
        (done.request_id, done.state, done.finalized),
        (retry.request_id, UpdateState::Done, true)
    );
}
