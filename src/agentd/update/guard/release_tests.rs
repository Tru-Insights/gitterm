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

const LAUNCHD_THROTTLE: Duration = Duration::from_secs(10);
const TOKEN: &str = "isolated-stage8-release-token";

#[path = "../../../../tests/support/stage8_successful_rehearsal.rs"]
mod successful;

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
    connect_agent(paths).await.0
}

async fn connect_agent(paths: &Paths) -> (HandshakeResponse, tonic::transport::Channel) {
    let mut failure = String::new();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let attempt = async {
                let agent = LocalAgent::read(&paths.root)?;
                let (channel, _) = local_owner::channel_with_connection(&agent, None).await?;
                let mut request = tonic::Request::new(HandshakeRequest {
                    client_name: "Stage 8 release rehearsal".into(),
                    client_version: crate::agentd::config::AGENT_VERSION.into(),
                    protocol_version: crate::agentd::server::PROTOCOL_VERSION,
                });
                local_desktop_headers(&mut request, std::process::id());
                let response = GitTermAgentClient::new(channel.clone())
                    .handshake(request)
                    .await?;
                Ok::<_, anyhow::Error>((response.into_inner(), channel))
            };
            match tokio::time::timeout(Duration::from_secs(2), attempt).await {
                Ok(Ok(connected)) => break connected,
                Ok(Err(error)) => failure = format!("{error:#}"),
                Err(error) => failure = error.to_string(),
            }
            tokio::time::sleep(Duration::from_millis(70)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "scratch agent did not answer: {failure}\n{}\n{}",
            fs::read_to_string(paths.plist.with_extension("stderr")).unwrap_or_default(),
            fs::read_to_string(paths.root.join("agent.stderr.log")).unwrap_or_default()
        )
    })
}

fn private_agent_root(paths: &Paths) {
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
}

fn agent_config(paths: &Paths, package: &Path) {
    let [agent, tasks, browser] =
        std::array::from_fn(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap());
    fs::write(
        paths.root.join("config.json"),
        serde_json::json!({
            "bind_addr": agent.local_addr().unwrap().to_string(),
            "package_path": package,
            "task_mcp_bind_addr": tasks.local_addr().unwrap().to_string(),
            "browser_mcp_bind_addr": browser.local_addr().unwrap().to_string(),
        })
        .to_string(),
    )
    .unwrap();
}

fn isolation_library(home: &Path, options: &[String]) -> PathBuf {
    let output = home.join("isolated-keychain.dylib");
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("gpui/crates/shell/tests/fixtures/stage4_agent_isolation.c");
    let compile = |option: &str, output: &Path| {
        run(Command::new("/usr/bin/cc")
            .args([
                "-Wno-deprecated-declarations",
                "-framework",
                "CoreFoundation",
                "-framework",
                "Security",
            ])
            .arg(option)
            .args(options)
            .arg(&source)
            .arg("-o")
            .arg(output)
            .env("TMPDIR", home));
    };
    let preflight = home.join("keychain-preflight");
    compile("-DSTAGE8_KEYCHAIN_PREFLIGHT", &preflight);
    run(Command::new(preflight).env_clear().env("HOME", home));
    compile("-dynamiclib", &output);
    output
}

fn assert_keychain_isolation_loaded(binary: &Path, home: &Path, env: &[(&str, String)]) {
    let marker = home.join(format!("keychain-ui-{}", uuid::Uuid::new_v4()));
    run(Command::new(binary)
        .env_clear()
        .envs(env.iter().map(|(key, value)| (*key, value)))
        .env("GITTERM_FIXTURE_KEYCHAIN_UI_PROBE", &marker)
        .arg("--version"));
    assert_eq!(
        fs::read_to_string(marker).expect("the tested executable must load the isolation library"),
        "Keychain isolation loaded\n"
    );
}

fn make_bundle(package: &Path) {
    let binary = package_binary(package);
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
}

fn sign_bundle(package: &Path) {
    run(Command::new("/usr/bin/codesign")
        .args(["--force", "--deep", "--sign", "-"])
        .arg(package));
}

fn scratch_pid(scratch: &Scratch) -> i32 {
    scratch
        .supervisor
        .job(&scratch.paths.label)
        .unwrap()
        .unwrap()
        .pid
        .unwrap()
}

impl Rehearsal {
    async fn new(prefix: &str, old: &Path, current: &Path, early: bool, crashes: bool) -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().canonicalize().unwrap();
        let label = format!("{prefix}{}", uuid::Uuid::new_v4().simple());
        let paths = Paths::under(root.clone(), &label);
        private_agent_root(&paths);
        let desktop = root.join("desktop");
        fs::create_dir(&desktop).unwrap();
        let package = root.join("Fixture.app");
        agent_config(&paths, &package);
        let interposer = isolation_library(&root, &[]);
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
        make_bundle(&package);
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
        sign_bundle(&package);

        assert_keychain_isolation_loaded(&paths.binary, &root, &env);
        assert_keychain_isolation_loaded(current, &root, &env);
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
        scratch_pid(&self.scratch)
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
async fn differently_signed_package_is_refused_before_copy_or_arm() {
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::under(home.path().to_path_buf(), "org.example.signer-refusal");
    private_agent_root(&paths);
    fs::copy("/usr/bin/true", &paths.binary).unwrap();
    let installed = hash_file(&paths.binary).unwrap();
    let package = paths.home.join("Fixture.app");
    make_bundle(&package);
    fs::copy("/usr/bin/false", package_binary(&package)).unwrap();
    sign_bundle(&package);
    agent_config(&paths, &package);

    let error = activation::stage(
        &paths,
        &package,
        Some("fixture-different-signer"),
        UpdateKind::Update,
        UpdatePolicy::Now,
        false,
        false,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("same publisher"), "{error:#}");
    let failed = Receipt::read(&paths.root).unwrap().unwrap();
    assert_eq!(failed.state, UpdateState::Failed);
    assert!(failed.finalized);
    assert_eq!(failed.last_error.unwrap().code, "package_verification");
    assert_eq!(hash_file(&paths.binary).unwrap(), installed);
    assert!(!paths.next_binary().exists());
    assert!(!paths.guard_binary().exists());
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
        tokio::time::sleep(LAUNCHD_THROTTLE + Duration::from_secs(1)).await;
        assert_eq!(fs::read(&fixture.started).unwrap(), attempts);
        assert_eq!(fixture.pid(), relaunched_pid);
    }
}
