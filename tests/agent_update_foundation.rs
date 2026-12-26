#![cfg(target_os = "macos")]

use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Stdio, time::Duration};

use gitterm::agentd::{
    config::AGENT_VERSION,
    protocol::v6::{
        git_term_agent_client::GitTermAgentClient, HandshakeRequest, ListWorkspacesRequest,
    },
    server::PROTOCOL_VERSION,
    update::{files, package},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
};

const BINARY: &str = env!("CARGO_BIN_EXE_gitterm-v6-agent");
const TOKEN: &str = "selfcheck-test-token";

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
    tokio::time::timeout(Duration::from_secs(60), async {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let token = token_file(root);
        let bundle = root.join("Fixture.app");
        let binary = package::package_binary(&bundle);
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::copy(BINARY, &binary).unwrap();
        fs::copy("/usr/bin/true", binary.with_file_name("gitterm-gpui")).unwrap();
        let metadata = plist::Dictionary::from_iter([
            ("CFBundleIdentifier", "com.cree8.gitterm.gpui"),
            ("CFBundleExecutable", "gitterm-gpui"),
            ("CFBundlePackageType", "APPL"),
        ]);
        plist::to_file_xml(bundle.join("Contents/Info.plist"), &metadata).unwrap();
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
        let hash = package::package_hash(&bundle).unwrap();
        let next = root.join("gitterm-v6-agent.next");
        let staged = package::verify_package(
            bundle.clone(),
            hash.clone(),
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

fn token_file(root: &Path) -> std::path::PathBuf {
    let token = root.join("token");
    fs::write(&token, TOKEN).unwrap();
    fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
    token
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
