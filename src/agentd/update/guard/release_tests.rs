use super::*;
use crate::agentd::update::{
    activation::{self, PackageFailedBefore},
    package::{agent_version, package_binary},
};
use gitterm_core::remote::{
    client::local_desktop_headers,
    local_owner,
    protocol::v6::{
        git_term_agent_client::GitTermAgentClient, HandshakeRequest, HandshakeResponse,
    },
    stage4_client::LocalAgent,
};
use std::{os::unix::fs::PermissionsExt, path::PathBuf, process::Command};

const TOKEN: &str = "isolated-stage8-release-token";

struct Rehearsal {
    scratch: Scratch,
    _home: tempfile::TempDir,
    old_version: String,
    old_hash: String,
    old_plist: String,
    started: PathBuf,
    package: PathBuf,
}

fn run(command: &mut Command) {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn wait_for_agent(paths: &Paths) -> HandshakeResponse {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(agent) = LocalAgent::read(&paths.root) {
                if let Ok(Ok((channel, _))) = tokio::time::timeout(
                    Duration::from_secs(1),
                    local_owner::channel_with_connection(&agent, None),
                )
                .await
                {
                    let mut request = tonic::Request::new(HandshakeRequest {
                        protocol_version: crate::agentd::server::PROTOCOL_VERSION,
                        ..Default::default()
                    });
                    local_desktop_headers(&mut request, std::process::id());
                    if let Ok(Ok(response)) = tokio::time::timeout(
                        Duration::from_secs(1),
                        GitTermAgentClient::new(channel).handshake(request),
                    )
                    .await
                    {
                        break response.into_inner();
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(70)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "scratch agent did not answer: {}",
            fs::read_to_string(paths.plist.with_extension("stderr")).unwrap_or_default()
        )
    })
}

impl Rehearsal {
    async fn new(prefix: &str, old: &Path, current: &Path, early: bool, crashes: bool) -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().canonicalize().unwrap();
        let label = format!("{prefix}{}", uuid::Uuid::new_v4().simple());
        let paths = Paths::under(root.clone(), &label);
        for dir in [
            &paths.root,
            paths.binary.parent().unwrap(),
            paths.plist.parent().unwrap(),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::set_permissions(&paths.root, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(paths.token(), TOKEN).unwrap();
        fs::set_permissions(paths.token(), fs::Permissions::from_mode(0o600)).unwrap();
        let desktop = root.join("desktop");
        fs::create_dir(&desktop).unwrap();
        let package = root.join("Fixture.app");
        let binding = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = binding.local_addr().unwrap();
        drop(binding);
        fs::write(
            paths.root.join("config.json"),
            serde_json::json!({
                "bind_addr": addr.to_string(),
                "package_path": package,
                "task_mcp_bind_addr": "127.0.0.1:0",
                "browser_mcp_bind_addr": "127.0.0.1:0",
            })
            .to_string(),
        )
        .unwrap();
        let interposer = root.join("isolated-keychain.dylib");
        run(Command::new("/usr/bin/cc")
            .args([
                "-Wno-deprecated-declarations",
                "-dynamiclib",
                "-framework",
                "CoreFoundation",
                "-framework",
                "Security",
            ])
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("gpui/crates/shell/tests/fixtures/stage4_agent_isolation.c"),
            )
            .arg("-o")
            .arg(&interposer)
            .env("TMPDIR", &root));
        let env = [
            ("HOME", root.display().to_string()),
            ("TMPDIR", root.display().to_string()),
            ("GITTERM_V6_CONFIG_DIR", desktop.display().to_string()),
            (
                "GITTERM_V6_AGENT_CONFIG_DIR",
                paths.root.display().to_string(),
            ),
            (
                "GITTERM_GPUI_CONFIG_DIR",
                root.join("presentation").display().to_string(),
            ),
            (
                "CLAUDE_CONFIG_DIR",
                root.join("claude").display().to_string(),
            ),
            (
                "GITTERM_STAGE4_FIXTURE_KEYCHAIN",
                root.join("agent.keychain-db").display().to_string(),
            ),
            ("DYLD_INSERT_LIBRARIES", interposer.display().to_string()),
        ];
        let program = vec![paths.binary.display().to_string(), "serve".into()];
        scratch_plist(&paths.plist, &label, program.clone(), &env, true.into());
        let next_plist = root.join("candidate.plist");
        scratch_plist(&next_plist, &label, program, &env, true.into());
        fs::copy(old, &paths.binary).unwrap();

        // The production guard loop runs in the existing scratch test entry
        // point. Its CLI entry point deliberately pins the installed service.
        scratch_plist(
            &paths.guard_plist(),
            &paths.guard_label(),
            vec![
                std::env::current_exe().unwrap().display().to_string(),
                "--ignored".into(),
                "--exact".into(),
                "agentd::update::guard::tests::launchd_scratch_child".into(),
                "--nocapture".into(),
            ],
            &[
                (SCRATCH_ROOT, root.display().to_string()),
                (SCRATCH_LABEL, label.clone()),
                ("HOME", root.display().to_string()),
            ],
            plist::Value::Dictionary([("SuccessfulExit", false)].into_iter().collect()),
        );
        let binary = package_binary(&package);
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::copy("/usr/bin/true", binary.with_file_name("fixture-app")).unwrap();
        fs::write(
            package.join("Contents/Info.plist"),
            r#"<?xml version="1.0"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>com.cree8.gitterm.gpui</string>
<key>CFBundleExecutable</key><string>fixture-app</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>"#,
        )
        .unwrap();
        let started = root.join("candidate-started");
        let src = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/agentd/update/guard/release_candidate.c");
        let mut cc = Command::new("/usr/bin/cc");
        for (name, path) in [
            ("CURRENT_AGENT", current),
            ("CANDIDATE_PLIST", &next_plist),
            ("STARTED_FILE", &started),
            ("FIXTURE_HOME", &root),
        ] {
            cc.arg(format!("-D{name}={}", serde_json::to_string(path).unwrap()));
        }
        run(cc
            .arg(format!("-DFAIL_SELFCHECK={}", i32::from(early)))
            .arg(format!("-DFAIL_DURING_START={}", i32::from(crashes)))
            .args(["-Wall", "-Wextra", "-Werror"])
            .arg(src)
            .arg("-o")
            .arg(&binary)
            .env("TMPDIR", &root));
        run(Command::new("/usr/bin/codesign")
            .args(["--force", "--deep", "--sign", "-"])
            .arg(&package));

        let old_hash = hash_file(&paths.binary).unwrap();
        let old_plist = hash_file(&paths.plist).unwrap();
        let old_version = agent_version(old).await.unwrap();
        let scratch = Scratch {
            paths,
            supervisor: Launchd::current(),
        };
        // The jobs and their defensive cleanup are owned by this unique prefix.
        scratch.supervisor.bootstrap(&scratch.paths.plist).unwrap();
        let hello = wait_for_agent(&scratch.paths).await;
        assert_eq!(hello.agent_version, old_version);
        assert!(!hello.capabilities.iter().any(|name| name == "lifecycle_v1"));
        Self {
            _home: home,
            scratch,
            old_version,
            old_hash,
            old_plist,
            started,
            package,
        }
    }

    fn paths(&self) -> &Paths {
        &self.scratch.paths
    }

    fn pid(&self) -> i32 {
        self.scratch
            .supervisor
            .job(&self.paths().label)
            .unwrap()
            .unwrap()
            .pid
            .unwrap()
    }

    async fn stage(&self, kind: UpdateKind, id: &str) -> Result<Receipt> {
        activation::stage(
            self.paths(),
            &self.package,
            Some(id),
            kind,
            UpdatePolicy::Now,
            false,
            false,
        )
        .await
    }

    fn activate(&self, mut staged: Receipt, deadline: u64) {
        staged.deadline_secs = deadline;
        let paths = self.paths();
        UpdateLock::try_acquire(&paths.root)
            .unwrap()
            .unwrap()
            .write(&staged)
            .unwrap();
        activation::arm(paths, &staged, &self.scratch.supervisor)
            .unwrap()
            .activate(paths, &self.scratch.supervisor)
            .unwrap();
    }

    async fn state(
        &self,
        what: &str,
        wait: Duration,
        predicate: impl Fn(&Receipt) -> bool,
    ) -> Receipt {
        let deadline = Instant::now() + wait;
        loop {
            let receipt = Receipt::read(&self.paths().root).unwrap().unwrap();
            if predicate(&receipt) {
                return receipt;
            }
            assert!(Instant::now() < deadline, "wait for {what}: {receipt:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn restored(&self, previous_pid: i32) {
        assert_eq!(hash_file(&self.paths().binary).unwrap(), self.old_hash);
        assert_eq!(hash_file(&self.paths().plist).unwrap(), self.old_plist);
        assert_eq!(
            wait_for_agent(self.paths()).await.agent_version,
            self.old_version
        );
        assert_ne!(self.pid(), previous_pid);
    }
}

fn configured_binary(variable: &str) -> PathBuf {
    let path =
        PathBuf::from(std::env::var_os(variable).unwrap_or_else(|| panic!("provide {variable}")));
    assert!(path.is_absolute() && path.is_file());
    path
}

fn scratch_inputs() -> (String, PathBuf, PathBuf) {
    let prefix =
        std::env::var("GITTERM_SLICE4_SCRATCH_PREFIX").expect("run the scratch launchd script");
    let id = prefix
        .strip_prefix("org.example.gitterm-slice4.")
        .and_then(|id| id.strip_suffix('.'))
        .unwrap();
    assert!(uuid::Uuid::parse_str(id).is_ok());
    (
        prefix,
        configured_binary("GITTERM_STAGE8_LEGACY_AGENT"),
        configured_binary("GITTERM_STAGE8_RELEASE_AGENT"),
    )
}

#[tokio::test]
#[ignore = "runs launchd with signed fixture candidates and a pinned pre-Stage 8 agent"]
async fn release_rehearsal_with_real_binaries() {
    let (prefix, old, current) = scratch_inputs();

    let early = Rehearsal::new(&prefix, &old, &current, true, false).await;
    let old_pid = early.pid();
    let refused = early
        .stage(UpdateKind::Update, "fixture-early")
        .await
        .unwrap_err();
    assert!(
        format!("{refused:#}").contains("candidate exited before opening its self-check listener"),
        "{refused:#}"
    );
    assert_eq!(early.pid(), old_pid);
    assert!(!early.started.exists());
    assert_eq!(
        wait_for_agent(early.paths()).await.agent_version,
        early.old_version
    );
    drop(early);

    for (kind, crashes, owner_rollback) in [
        (UpdateKind::Update, true, false),
        (UpdateKind::Transition, false, false),
        (UpdateKind::Transition, false, true),
    ] {
        let fixture = Rehearsal::new(&prefix, &old, &current, false, crashes).await;
        let old_pid = fixture.pid();
        let staged = fixture.stage(kind, "fixture-candidate").await.unwrap();
        let active_deadline = if owner_rollback { 30 } else { 3 };
        fixture.activate(staged, active_deadline);
        fixture
            .state("starting candidate", Duration::from_secs(15), |receipt| {
                receipt.state == UpdateState::Starting && fixture.started.is_file()
            })
            .await;
        if owner_rollback {
            activation::rollback_at(fixture.paths().clone(), true)
                .await
                .unwrap();
        }
        let settled = fixture
            .state(
                "guard rollback",
                Duration::from_secs(active_deadline + 8),
                |receipt| receipt.finalized && receipt.state == UpdateState::RolledBack,
            )
            .await;
        assert_eq!(
            settled.last_error.unwrap().code,
            if owner_rollback {
                "rolled_back_by_owner"
            } else {
                "candidate_startup"
            },
        );
        fixture.restored(old_pid).await;
        let relaunched_pid = fixture.pid();
        let attempts = fs::read(&fixture.started).unwrap();
        assert!(!attempts.is_empty());
        let retry = fixture
            .stage(kind, "fixture-automatic-repeat")
            .await
            .unwrap_err();
        assert!(
            retry.downcast_ref::<PackageFailedBefore>().is_some(),
            "{retry:#}"
        );
        assert_eq!(fs::read(&fixture.started).unwrap(), attempts);
        assert_eq!(fixture.pid(), relaunched_pid);
    }
}

#[tokio::test]
#[ignore = "uses a scratch launchd label and a signed candidate"]
async fn waiting_update_activates_after_work_ends_without_a_desktop() {
    use crate::agentd::{lifecycle::Activity, update::driver::UpdateDriver};
    use tokio_util::sync::CancellationToken;

    let (prefix, old, current) = scratch_inputs();
    let fixture = Rehearsal::new(&prefix, &old, &current, false, true).await;
    let old_pid = fixture.pid();
    let activity = Activity::default();
    let work = activity.admit_task_work().unwrap();
    let terminal = activity.pty_started(false);
    let updater = UpdateDriver::scratch(fixture.paths().clone());
    let mut pending = updater
        .request("closed-desktop", UpdatePolicy::WhenIdle, false)
        .await
        .unwrap();
    assert_eq!(pending.state, UpdateState::UpdatePending);
    pending.deadline_secs = 3;
    UpdateLock::try_acquire(&fixture.paths().root)
        .unwrap()
        .unwrap()
        .write(&pending)
        .unwrap();

    let (drain, mut ready) = tokio::sync::mpsc::channel(1);
    let worker = tokio::spawn(updater.drive(activity, drain, CancellationToken::new()));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), ready.recv())
            .await
            .is_err()
    );
    drop(work);
    assert!(
        tokio::time::timeout(Duration::from_millis(200), ready.recv())
            .await
            .is_err()
    );
    assert_eq!(fixture.pid(), old_pid);
    assert!(!fixture.started.exists());
    drop(terminal);

    let drain = tokio::time::timeout(Duration::from_secs(15), ready.recv())
        .await
        .unwrap()
        .unwrap();
    worker.await.unwrap().unwrap();
    drain
        .shutdown(async { Ok(()) })
        .await
        .unwrap()
        .activate(std::future::pending())
        .await
        .unwrap();
    assert!(fixture.started.is_file());
    let settled = Receipt::read(&fixture.paths().root).unwrap().unwrap();
    assert!(settled.finalized);
    assert_eq!(settled.state, UpdateState::RolledBack);
    assert_eq!(settled.last_error.unwrap().code, "candidate_startup");
    fixture.restored(old_pid).await;
}
