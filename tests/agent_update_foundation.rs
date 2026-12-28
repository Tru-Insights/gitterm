#![cfg(target_os = "macos")]

use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Stdio, time::Duration};

use gitterm::agentd::{
    config::AGENT_VERSION,
    protocol::v6::{
        git_term_agent_client::GitTermAgentClient, HandshakeRequest, ListWorkspacesRequest,
    },
    server::PROTOCOL_VERSION,
    update::{
        self, files, package,
        paths::Paths,
        receipt::{Receipt, UpdateFailure, UpdateKind, UpdateLock, UpdatePolicy, UpdateState},
    },
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
};

const BINARY: &str = env!("CARGO_BIN_EXE_gitterm-v6-agent");
const TOKEN: &str = "selfcheck-test-token";
// Copying and signing the debug agent in parallel can starve the same 10 s
// subprocess deadline that the fixtures exercise in the production verifier.
static SIGNED_FIXTURES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn fixture_bundle(root: &Path, identifier: &str) -> std::path::PathBuf {
    let bundle = root.join("Fixture.app");
    let binary = package::package_binary(&bundle);
    fs::create_dir_all(binary.parent().unwrap()).unwrap();
    fs::copy(BINARY, &binary).unwrap();
    fs::copy("/usr/bin/true", binary.with_file_name("gitterm-gpui")).unwrap();
    write_bundle_metadata(&bundle, identifier);
    bundle
}

fn write_bundle_metadata(bundle: &Path, identifier: &str) {
    let metadata = plist::Dictionary::from_iter([
        ("CFBundleIdentifier", identifier),
        ("CFBundleExecutable", "gitterm-gpui"),
        ("CFBundlePackageType", "APPL"),
    ]);
    plist::to_file_xml(bundle.join("Contents/Info.plist"), &metadata).unwrap();
}

async fn sign_bundle(bundle: &Path) {
    package::capture(
        Path::new("/usr/bin/codesign"),
        &[
            "--force".as_ref(),
            "--sign".as_ref(),
            "-".as_ref(),
            "--deep".as_ref(),
            bundle.as_os_str(),
        ],
    )
    .await
    .unwrap();
}

fn selfcheck(root: &Path, token: &Path) -> Child {
    Command::new(BINARY)
        .env_clear()
        .args(["selfcheck", "--root"])
        .arg(root)
        .arg("--token-file")
        .arg(token)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

#[tokio::test]
async fn staged_copy_is_verified() {
    let _fixture = SIGNED_FIXTURES.lock().await;
    tokio::time::timeout(Duration::from_secs(60), async {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let token = token_file(root);
        let bundle = fixture_bundle(root, "com.cree8.gitterm.gpui");
        let binary = package::package_binary(&bundle);
        sign_bundle(&bundle).await;
        let installed = root.join("gitterm-v6-agent");
        fs::copy(&binary, &installed).unwrap();
        let hash = package::package_hash(&bundle).unwrap();
        let next = root.join("gitterm-v6-agent.next");
        let staged = package::verify_package(
            bundle.clone(),
            hash.clone(),
            &installed,
            next.clone(),
            root,
            &token,
            AGENT_VERSION,
        )
        .await
        .unwrap();
        assert_eq!(staged.version, AGENT_VERSION);
        assert_eq!(files::hash_file(&next).unwrap(), hash);

        fs::write(&binary, "changed package").unwrap();
        let error = package::verify_package(
            bundle,
            hash.clone(),
            &installed,
            next.clone(),
            root,
            &token,
            AGENT_VERSION,
        )
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("signature"));
        assert_eq!(files::hash_file(&next).unwrap(), hash);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn package_trust() {
    let _fixture = SIGNED_FIXTURES.lock().await;
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let token = token_file(root);
    let bundle = fixture_bundle(root, "org.example.fixture");
    let other = root.join("Other.app");
    fs::create_dir(&other).unwrap();
    assert!(package::resolve_package(&bundle, &other)
        .unwrap_err()
        .to_string()
        .contains("recorded GitTerm package"));
    fs::set_permissions(&bundle, fs::Permissions::from_mode(0o775)).unwrap();
    assert!(package::resolve_package(&bundle, &bundle)
        .unwrap_err()
        .to_string()
        .contains("writable only by its owner"));
    fs::set_permissions(&bundle, fs::Permissions::from_mode(0o755)).unwrap();

    let installed = root.join("gitterm-v6-agent");
    let verify = |current: &'static str| {
        package::verify_package(
            bundle.clone(),
            package::package_hash(&bundle).unwrap(),
            &installed,
            root.join("agent.next"),
            root,
            &token,
            current,
        )
    };
    assert!(verify(AGENT_VERSION)
        .await
        .unwrap_err()
        .to_string()
        .contains("identifier"));
    write_bundle_metadata(&bundle, "com.cree8.gitterm.gpui");
    sign_bundle(&bundle).await;
    fs::copy(package::package_binary(&bundle), &installed).unwrap();
    let newer = "999.0.0";
    let error = verify(newer).await.unwrap_err();
    assert!(error.to_string().contains("older than"), "{error:#}");
    fs::write(
        bundle.join("Contents/MacOS/gitterm-gpui"),
        "broken signature",
    )
    .unwrap();
    assert!(verify(AGENT_VERSION)
        .await
        .unwrap_err()
        .to_string()
        .contains("signature"));
}

async fn update_fixture(root: &Path) -> (Paths, std::path::PathBuf) {
    let bundle = fixture_bundle(root, "com.cree8.gitterm.gpui");
    sign_bundle(&bundle).await;
    let paths = Paths {
        home: root.to_owned(),
        root: root.join("agent-store"),
        binary: root.join("agent"),
        plist: root.join("org.example.agent.plist"),
        label: "org.example.agent".into(),
    };
    fs::copy(package::package_binary(&bundle), &paths.binary).unwrap();
    fs::create_dir(&paths.root).unwrap();
    token_file(&paths.root);
    fs::write(
        paths.root.join("config.json"),
        serde_json::to_vec(&serde_json::json!({"package_path": bundle})).unwrap(),
    )
    .unwrap();
    (paths, bundle)
}

#[tokio::test]
async fn update_receipt_resumes() {
    let _fixture = SIGNED_FIXTURES.lock().await;
    let root = tempfile::tempdir().unwrap();
    let (paths, bundle) = update_fixture(root.path()).await;
    let request = |id| {
        update::stage(
            &paths,
            &bundle,
            Some(id),
            UpdateKind::Update,
            UpdatePolicy::WhenIdle,
            false,
            false,
        )
    };
    let (first, second) = tokio::join!(request("first client"), request("second client"));
    let first = first.unwrap();
    let second = second.unwrap();
    assert_eq!(first.request_id, second.request_id);
    assert_eq!(first.staged_identity, second.staged_identity);
    let generation = first.candidate_generation.clone();
    for state in [
        UpdateState::Staged,
        UpdateState::UpdatePending,
        UpdateState::Draining,
        UpdateState::Activating,
        UpdateState::Starting,
        UpdateState::Restoring,
        UpdateState::Done,
    ] {
        let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
        let mut receipt = first.clone();
        receipt.state = state;
        receipt.finalized = state.is_end();
        lock.write(&receipt).unwrap();
        drop(lock);
        let resumed = request(&first.request_id).await.unwrap();
        assert_eq!(
            (resumed.state, resumed.candidate_generation),
            (state, generation.clone())
        );
    }
}

#[tokio::test]
async fn no_update_loop() {
    let _fixture = SIGNED_FIXTURES.lock().await;
    let root = tempfile::tempdir().unwrap();
    let (paths, bundle) = update_fixture(root.path()).await;
    let hash = package::package_hash(&bundle).unwrap();
    let id = update::automatic_id("6.0.0", AGENT_VERSION, &hash);
    let request = |retry| {
        update::stage(
            &paths,
            &bundle,
            Some(&id),
            UpdateKind::Update,
            UpdatePolicy::WhenIdle,
            retry,
            false,
        )
    };
    let staged = request(false).await.unwrap();
    let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
    let mut rollback = staged.clone();
    rollback.kind = UpdateKind::Rollback;
    rollback.state = UpdateState::RolledBack;
    rollback.finalized = true;
    let failure = UpdateFailure {
        code: "rolled_back_by_owner".into(),
        detail: "fixture rollback".into(),
    };
    lock.record_failure(&rollback, &failure).unwrap();
    lock.write(&rollback).unwrap();
    drop(lock);
    assert!(request(false)
        .await
        .unwrap_err()
        .to_string()
        .contains("package_failed_before"));
    assert_eq!(
        Receipt::read(&paths.root).unwrap().unwrap().state,
        UpdateState::RolledBack
    );
    let retry = request(true).await.unwrap();
    assert_eq!(
        (retry.request_id, retry.state, retry.finalized),
        (id, UpdateState::Staged, false)
    );
    assert_ne!(retry.candidate_generation, staged.candidate_generation);
}

fn token_file(root: &Path) -> std::path::PathBuf {
    let token = root.join("token");
    fs::write(&token, TOKEN).unwrap();
    fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
    token
}

#[test]
fn install_and_update_refuse_isolated_roots_before_writing() {
    let root = tempfile::tempdir().unwrap();
    let desktop = root.path().join("desktop");
    let agent = root.path().join("agent");
    for args in [vec!["install"], vec!["update", "--package", "Fixture.app"]] {
        let output = std::process::Command::new(BINARY)
            .env_clear()
            .env("GITTERM_V6_CONFIG_DIR", &desktop)
            .env("GITTERM_V6_AGENT_CONFIG_DIR", &agent)
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("require the default installation")
        );
        assert!(!desktop.exists());
        assert!(!agent.exists());
    }
}

#[tokio::test]
async fn rollback_requires_store_support() {
    let root = tempfile::tempdir().unwrap();
    assert!(
        package::verify_store_support(Path::new("/usr/bin/true"), root.path())
            .await
            .is_err()
    );
    package::verify_store_support(Path::new(BINARY), root.path())
        .await
        .unwrap();
}

#[tokio::test]
async fn selfcheck_serves_only_authenticated_handshake_and_leaves_stores_untouched() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let root = tempfile::tempdir().unwrap();
        let token = token_file(root.path());
        let mut child = selfcheck(root.path(), &token);
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let mut address = String::new();
        assert_ne!(output.read_line(&mut address).await.unwrap(), 0);
        let mut client = GitTermAgentClient::connect(format!("http://{}", address.trim()))
            .await
            .unwrap();
        let request = || HandshakeRequest {
            protocol_version: PROTOCOL_VERSION,
            ..Default::default()
        };
        assert_eq!(
            client.handshake(request()).await.unwrap_err().code(),
            tonic::Code::Unauthenticated
        );
        assert_eq!(
            client
                .list_workspaces(ListWorkspacesRequest::default())
                .await
                .unwrap_err()
                .code(),
            tonic::Code::Unimplemented
        );
        let mut authenticated = tonic::Request::new(request());
        authenticated
            .metadata_mut()
            .insert("authorization", format!("Bearer {TOKEN}").parse().unwrap());
        let reply = client.handshake(authenticated).await.unwrap().into_inner();
        assert_eq!(reply.agent_version, AGENT_VERSION);
        drop(client);
        assert!(child.wait().await.unwrap().success());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        package::verify_store_support(Path::new(BINARY), root.path())
            .await
            .unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn selfcheck_refuses_unreadable_store_before_listening() {
    let root = tempfile::tempdir().unwrap();
    let token = token_file(root.path());
    let store = root.path().join("tasks.json");
    fs::write(&store, "{").unwrap();
    let output = tokio::time::timeout(
        Duration::from_secs(10),
        selfcheck(root.path(), &token).wait_with_output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("tasks.json"));
    assert_eq!(fs::read_to_string(&store).unwrap(), "{");
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
}
