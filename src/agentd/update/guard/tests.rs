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

const SCRATCH_ROOT: &str = "GITTERM_SLICE4_SCRATCH_HOME";
const SCRATCH_LABEL: &str = "GITTERM_SLICE4_SCRATCH_LABEL";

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
    let paths = Paths::under(root.into(), &label);
    let supervisor = CrashAfterBootout {
        native: Launchd::current(),
        paths: paths.clone(),
    };
    supervise(&paths, &supervisor).unwrap();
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
    for (kill_guard, agent_first) in [(true, true), (false, false)] {
        let root = tempfile::tempdir().unwrap();
        let label = format!(
            "org.example.gitterm-slice4.{}",
            uuid::Uuid::new_v4().simple()
        );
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
            "printf serving > \"$1\"; exec /bin/sleep 90".into(),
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
                (SCRATCH_LABEL, label),
                ("HOME", home),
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
            policy: UpdatePolicy::Now,
            state: UpdateState::Activating,
            deadline_secs: 1,
            last_error: None,
            restore_origin: None,
            arm_nonce: Some("scratch".into()),
            finalized: false,
        })
        .unwrap();
        drop(lock);
        scratch.supervisor.bootstrap(&paths.guard_plist()).unwrap();
        if !agent_first {
            let _ = scratch.supervisor.bootstrap(&paths.plist);
        }
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            let receipt = Receipt::read(&paths.root).unwrap().unwrap();
            if receipt.finalized && receipt.state == UpdateState::RolledBack && marker.exists() {
                break;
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
fn update_lock_sound() {
    let mut seed = 313u32;
    let mut completions = [0, 0];
    for _ in 0..200 {
        let fixture = Fixture::new(Candidate::Exits);
        let paths = &fixture.paths;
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
        match latest.state {
            UpdateState::Done => completions[0] += 1,
            UpdateState::Restoring => completions[1] += 1,
            other => panic!("unexpected race winner: {other:?}"),
        }
    }
    assert!(completions.into_iter().all(|count| count > 0));
}
