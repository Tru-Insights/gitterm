use super::*;
use crate::agentd::{
    protocol::v6::{
        artifacts_client::ArtifactsClient, git_term_agent_client::GitTermAgentClient,
        HandshakeRequest, PrepareImageStart,
    },
    server::{serve_bound, tests::workspace_test_service},
    stage4::rpc_tests::{fixture_with, request},
};
use tonic::{transport::Channel, Code};

const OWNER: &str = "fixture-owner";
const SHARED: &str = "fixture-shared";

fn create(id: &str) -> CreateArtifactRequest {
    CreateArtifactRequest {
        request_id: id.into(),
        html: b"<p>fixture</p>".to_vec(),
        name_hint: "../fixture name".into(),
    }
}

fn bearer<T>(value: T, token: &str) -> Request<T> {
    let mut request = Request::new(value);
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    request
}

async fn connect(
    service: GitTermAgentService,
    shared: &str,
) -> (Channel, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let shared = Arc::new(shared.to_owned());
    let task = tokio::spawn(async move {
        serve_bound(service, shared, Arc::new(OWNER.into()), listener)
            .await
            .unwrap();
    });
    let channel = Channel::from_shared(endpoint)
        .unwrap()
        .connect()
        .await
        .unwrap();
    (channel, task)
}

#[tokio::test]
async fn artifact_written_by_agent_and_swept() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let dir = root.join("artifacts");
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let now = SystemTime::now();
    let stale = dir.join("stale-at-start");
    let scratch = root.join("image-fixt01");
    fs::DirBuilder::new().mode(0o700).create(&scratch).unwrap();
    fs::write(scratch.join("input"), "left after exit").unwrap();
    let unrelated = root.join("image-not-a-scratch-directory");
    fs::create_dir(&unrelated).unwrap();
    let symlink = root.join("image-fixt02");
    std::os::unix::fs::symlink(&unrelated, &symlink).unwrap();
    let age = |path: &Path, seconds| {
        fs::File::create(path)
            .unwrap()
            .set_modified(now - Duration::from_secs(seconds))
            .unwrap();
    };
    age(&stale, 25 * 3600);
    let state = Arc::new(State::open(&root).unwrap());
    assert!(!stale.exists(), "startup must sweep");
    assert!(!scratch.exists());
    assert!(unrelated.is_dir() && symlink.is_symlink());
    assert_eq!(
        fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    for i in 0..200 {
        age(&dir.join(format!("entry-{i:03}")), 400 - i);
    }
    age(&stale, 25 * 3600);
    let mut service = GitTermAgentService::new("fixture".into())
        .with_local_host(&root, OWNER.into())
        .unwrap();
    service.artifacts = Some(state);
    let (channel, server) = connect(service.clone(), SHARED).await;
    let handshake = GitTermAgentClient::new(channel.clone())
        .handshake(bearer(HandshakeRequest::default(), SHARED))
        .await
        .unwrap()
        .into_inner();
    assert!(handshake.capabilities.contains(&CAPABILITY.to_owned()));
    let mut client = ArtifactsClient::new(channel.clone());
    assert_eq!(
        client
            .create_artifact(bearer(create("write"), SHARED))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    for credential in ["fixture-phone", "fixture-mcp"] {
        assert_eq!(
            client
                .create_artifact(bearer(create("write"), credential))
                .await
                .unwrap_err()
                .code(),
            Code::Unauthenticated
        );
    }

    let mut retry = ArtifactsClient::new(channel);
    let (first, second) = tokio::join!(
        client.create_artifact(bearer(create("write"), OWNER)),
        retry.create_artifact(bearer(create("write"), OWNER))
    );
    let first = first.unwrap().into_inner();
    assert_eq!(first, second.unwrap().into_inner());
    let path = PathBuf::from(&first.path);
    assert_eq!(path.parent(), Some(dir.as_path()));
    assert!(path
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .ends_with("----fixture-name.html"));
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::read(&path).unwrap(), create("write").html);
    assert!(!dir.join("entry-000").exists());
    assert!(dir.join("entry-001").exists());
    assert!(!stale.exists(), "create must sweep");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 200);
    server.abort();
    let (channel, server) = connect(service.clone(), SHARED).await;
    let mut client = ArtifactsClient::new(channel);
    assert_eq!(
        client
            .create_artifact(bearer(create("write"), OWNER))
            .await
            .unwrap()
            .into_inner(),
        first
    );
    let paused = root.join("paused-artifacts");
    fs::rename(&dir, &paused).unwrap();
    assert_eq!(
        client
            .create_artifact(bearer(create("retry-failure"), OWNER))
            .await
            .unwrap_err()
            .code(),
        Code::Internal
    );
    fs::rename(&paused, &dir).unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(now - Duration::from_secs(25 * 3600))
        .unwrap();
    client
        .create_artifact(bearer(create("retry-failure"), OWNER))
        .await
        .unwrap();
    assert!(!path.exists(), "retention swept the receipted artifact");
    let recreated = client
        .create_artifact(bearer(create("write"), OWNER))
        .await
        .unwrap()
        .into_inner();
    assert_ne!(recreated, first);
    assert_eq!(fs::read(&recreated.path).unwrap(), create("write").html);
    assert_eq!(
        client
            .create_artifact(bearer(create("write"), OWNER))
            .await
            .unwrap()
            .into_inner(),
        recreated
    );
    server.abort();
    let (channel, server) = connect(service, OWNER).await;
    assert_eq!(
        ArtifactsClient::new(channel)
            .create_artifact(bearer(create("write"), OWNER))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    server.abort();

    let cancelled_token = CancellationToken::new();
    cancelled_token.cancel();
    assert_eq!(
        write_artifact(&dir, &create("cancel"), &cancelled_token)
            .unwrap_err()
            .code(),
        Code::Cancelled
    );
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 200);
}

#[tokio::test]
async fn editor_launch_from_settings() {
    const PROBE: &str = "GITTERM_EDITOR_STAGE8_FIXTURE";
    let Some(home) = std::env::var_os(PROBE).map(PathBuf::from) else {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".local/bin");
        fs::create_dir_all(&bin).unwrap();
        for program in ["code", "zed", "fixture-open"] {
            let script = bin.join(program);
            fs::write(
                &script,
                br#"#!/bin/sh
printf '%s\n' "$0" "$HOME" "$PATH" "$@" >> "$GITTERM_EDITOR_STAGE8_FIXTURE/argv"
: > "$GITTERM_EDITOR_STAGE8_FIXTURE/argv.ready"
printf '%s\n' fixture-editor-stdout
printf '%s\n' fixture-editor-stderr >&2
if [ "$1" = "--fail" ]; then exit 7; fi
"#,
            )
            .unwrap();
            fs::set_permissions(script, Permissions::from_mode(0o700)).unwrap();
        }
        let path = format!(
            "{}/.local/bin:{}/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
            home.path().display(), home.path().display()
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "agentd::server::artifacts::tests::editor_launch_from_settings",
                "--nocapture",
            ])
            .env(PROBE, home.path())
            .env("HOME", home.path())
            .env("PATH", path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("fixture-editor-stdout"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("fixture-editor-stderr"));
        return;
    };

    let path = Path::new("/tmp/fixture editor.rs");
    for (setting, args) in [
        ("zed", vec!["-b", "dev.zed.Zed", path.to_str().unwrap()]),
        (
            "open -a 'Fixture Editor' '{path}'",
            vec!["-a", "Fixture Editor", path.to_str().unwrap()],
        ),
    ] {
        let command = agent_editor_command(setting, path, Some(17)).unwrap();
        assert_eq!(command.program, "/usr/bin/open");
        assert_eq!(command.args, args);
    }
    for (setting, program, args, fails) in [
        (
            "code --goto '{path}:{line}'",
            "code",
            vec!["--goto", "PATH:17"],
            false,
        ),
        ("zed '{path}:{line}'", "zed", vec!["PATH:17"], false),
        (
            "fixture-open -a 'Fixture Editor' '{path}'",
            "fixture-open",
            vec!["-a", "Fixture Editor", "PATH"],
            false,
        ),
        ("code --fail '{path}'", "code", vec!["--fail", "PATH"], true),
    ] {
        let fixture = fixture_with(
            serde_json::json!({"editor": setting})
                .to_string()
                .as_bytes(),
            false,
        )
        .await;
        let root = fixture.services.host.root();
        let source = root.parent().unwrap().join("desktop");
        let workspace = source.join("Workspace");
        fs::create_dir(&workspace).unwrap();
        let path = workspace.join("file with spaces.rs");
        fs::write(&path, "fixture").unwrap();
        fs::write(source.join("outside"), "outside").unwrap();
        std::os::unix::fs::symlink(source.join("outside"), workspace.join("escape")).unwrap();
        fs::write(
            source.join("workspaces.json"),
            serde_json::json!({
                "active_workspace": 0, "workspaces": [{
                    "workspace_uid": "fixture-workspace", "name": "Fixture", "abbrev": "F",
                    "color": "blue", "dir": workspace, "tabs": []
                }]
            })
            .to_string(),
        )
        .unwrap();
        let mut service =
            workspace_test_service(GitTermAgentService::new("fixture".into()), &source).await;
        let catalog = service.catalog.clone();
        service = service.with_stage4_fixture(fixture.services.clone(), catalog);
        service.artifacts = Some(Arc::new(State::open(root).unwrap()));
        let endpoint = service.artifact_service(false).unwrap();
        let input = OpenInEditorRequest {
            request_id: "editor-open".into(),
            workspace_uid: "fixture-workspace".into(),
            root_id: "workspace".into(),
            relative_path: "file with spaces.rs".into(),
            line: Some(17),
            ..Default::default()
        };
        let log = home.join("argv");
        let ready = home.join("argv.ready");
        let _ = fs::remove_file(&log);
        let _ = fs::remove_file(&ready);
        assert_eq!(
            endpoint
                .open_in_editor(request(input.clone(), false, None))
                .await
                .unwrap_err()
                .code(),
            Code::PermissionDenied
        );
        assert_eq!(
            endpoint
                .open_in_editor(request(
                    OpenInEditorRequest {
                        request_id: "outside".into(),
                        relative_path: "escape".into(),
                        ..input.clone()
                    },
                    true,
                    None
                ))
                .await
                .unwrap_err()
                .code(),
            Code::PermissionDenied
        );
        assert!(!log.exists());
        let (first, retry) = tokio::join!(
            endpoint.open_in_editor(request(input.clone(), true, None)),
            endpoint.open_in_editor(request(input, true, None))
        );
        for result in [first, retry] {
            if fails {
                assert!(result.unwrap_err().message().contains("exit status: 7"));
            } else {
                result.unwrap();
            }
        }
        // A successful launch receipt can precede the first child output.
        tokio::time::timeout(Duration::from_secs(10), async {
            while !tokio::fs::try_exists(&ready).await.unwrap() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("fixture editor did not record its arguments");
        let actual = fs::read_to_string(&log).unwrap();
        let mut expected = vec![
            home.join(".local/bin").join(program).display().to_string(),
            home.display().to_string(),
            std::env::var("PATH").unwrap(),
        ];
        expected.extend(
            args.into_iter()
                .map(|arg| arg.replace("PATH", path.to_str().unwrap())),
        );
        if fails {
            assert_eq!(
                actual.lines().collect::<Vec<_>>(),
                [expected.clone(), expected].concat()
            );
        } else {
            assert_eq!(actual.lines().collect::<Vec<_>>(), expected);
        }
    }
}

fn v6_tga(long: bool) -> Vec<u8> {
    let png = include_bytes!("../../../../assets/icon.iconset/icon_32x32.png");
    let rgba = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .unwrap()
        .into_rgba8();
    let rgba = if long {
        image::imageops::resize(&rgba, 1700, 32, image::imageops::FilterType::Nearest)
    } else {
        rgba
    };
    let mut header = [0u8; 18];
    header[2] = 2;
    header[12..14].copy_from_slice(&(rgba.width() as u16).to_le_bytes());
    header[14..16].copy_from_slice(&(rgba.height() as u16).to_le_bytes());
    header[16] = 32;
    header[17] = 0x28;
    let mut result = header.to_vec();
    for pixel in rgba.pixels() {
        result.extend([pixel[2], pixel[1], pixel[0], pixel[3]]);
    }
    result
}

#[tokio::test]
async fn prepare_image_matches_v6() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("agent");
    fs::create_dir(&root).unwrap();
    let mut service = GitTermAgentService::new("fixture".into());
    service.artifacts = Some(Arc::new(State::open(&root).unwrap()));
    let (channel, server) = connect(service, SHARED).await;
    let mut client = ArtifactsClient::new(channel);
    for (long, input_type, format) in [(false, "image/png", "png"), (true, "image/gif", "jpeg")] {
        let bytes = v6_tga(long);
        let input = temp.path().join("input");
        let output = temp.path().join("output");
        fs::write(&input, &bytes).unwrap();
        let mut sips = std::process::Command::new("/usr/bin/sips");
        sips.args(["-s", "format", format]);
        if format == "jpeg" {
            sips.args(["-s", "formatOptions", "85"]);
        }
        if long {
            sips.args(["-Z", "1568"]);
        }
        let result = sips.arg(&input).arg("--out").arg(&output).output().unwrap();
        assert!(result.status.success(), "{result:?}");
        let old = std::process::Command::new("/usr/bin/base64")
            .arg("-i")
            .arg(&output)
            .output()
            .unwrap();
        assert!(old.status.success());
        let expected: String = String::from_utf8(old.stdout)
            .unwrap()
            .split_whitespace()
            .collect();
        let request = PrepareImageRequest {
            request_id: "image".into(),
            media_type: input_type.into(),
            bytes,
        };
        let got = client
            .prepare_image(bearer(request.clone(), SHARED))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.media_type, format!("image/{format}"));
        assert_eq!(got.data, expected);
        let start = PrepareImageStart {
            request_id: "streamed-image".into(),
            media_type: input_type.into(),
            size: request.bytes.len() as u64,
        };
        let pieces: Vec<_> = request
            .bytes
            .chunks(19)
            .map(|bytes| bytes.to_vec())
            .collect();
        let streamed = client
            .prepare_image_stream(bearer(image_upload(start, pieces.into_iter()), SHARED))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(streamed.media_type, got.media_type);
        assert_eq!(streamed.data, expected);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        let cancelled_token = CancellationToken::new();
        cancelled_token.cancel();
        let response = prepare_image(root.clone(), request, cancelled_token, SIPS)
            .await
            .unwrap_err();
        assert_eq!(response.code(), Code::Cancelled);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    }
    let mut bad = v6_tga(false);
    bad.pop();
    assert_eq!(
        client
            .prepare_image(bearer(
                PrepareImageRequest {
                    request_id: "bad".into(),
                    media_type: "image/png".into(),
                    bytes: bad,
                },
                SHARED
            ))
            .await
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    server.abort();
}

fn image_upload(
    start: PrepareImageStart,
    pieces: impl Iterator<Item = Vec<u8>> + Send + 'static,
) -> impl tokio_stream::Stream<Item = PrepareImagePart> + Send + 'static {
    use prepare_image_part::Part;
    tokio_stream::iter(
        std::iter::once(Part::Start(start))
            .chain(pieces.map(Part::Pixels))
            .map(|part| PrepareImagePart { part: Some(part) }),
    )
}

#[tokio::test]
async fn prepare_48_megapixel_image_and_reject_oversize_before_upload() {
    let temp = tempfile::tempdir().unwrap();
    let service = GitTermAgentService::new("fixture".into()).with_artifacts_fixture(temp.path());
    let (channel, server) = connect(service, SHARED).await;
    let mut client = ArtifactsClient::new(channel);
    let size = 8000 * 6000 * 4;
    let mut header = [0; 18];
    header[2] = 2;
    header[12..14].copy_from_slice(&8000u16.to_le_bytes());
    header[14..16].copy_from_slice(&6000u16.to_le_bytes());
    header[16..18].copy_from_slice(&[32, 0x28]);
    let start = PrepareImageStart {
        request_id: "48mp".into(),
        media_type: "image/jpeg".into(),
        size: (size + 18) as u64,
    };
    let pieces = std::iter::once(header.to_vec()).chain(
        (0..size)
            .step_by(IMAGE_INPUT_CHUNK)
            .map(move |offset| vec![255; IMAGE_INPUT_CHUNK.min(size - offset)]),
    );
    let result = client
        .prepare_image_stream(bearer(image_upload(start.clone(), pieces), OWNER))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(result.media_type, "image/jpeg");
    assert!(result.data.starts_with("/9j/"));
    let start = PrepareImageStart {
        size: IMAGE_INPUT_LIMIT + 1,
        ..start
    };
    let error = client
        .prepare_image_stream(bearer(image_upload(start, std::iter::empty()), OWNER))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::ResourceExhausted);
    assert!(error.message().contains("256 MiB"));
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    server.abort();
}

#[tokio::test]
async fn prepare_image_removes_scratch_on_failed_cancelled_and_timed_out_sips() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("agent");
    fs::create_dir(&root).unwrap();
    let sips = fixture.path().join("fixture-sips");
    fs::write(&sips, "#!/bin/sh\nexit 7\n").unwrap();
    fs::set_permissions(&sips, Permissions::from_mode(0o700)).unwrap();
    let input = PrepareImageRequest {
        request_id: "fixture-image".into(),
        media_type: "image/png".into(),
        bytes: v6_tga(false),
    };
    let error = prepare_image(
        root.clone(),
        input.clone(),
        CancellationToken::new(),
        sips.clone(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);
    assert!(error.message().contains("exit status: 7"));
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);

    let pid_path = fixture.path().join("pid");
    fs::write(
        &sips,
        "#!/bin/sh\nprintf '%s\\n' \"$$\" > \"${0%/*}/pid\"\nexec /bin/sleep 300\n",
    )
    .unwrap();
    for code in [Code::Cancelled, Code::DeadlineExceeded] {
        let cancel = CancellationToken::new();
        let job = tokio::spawn(prepare_image(
            root.clone(),
            input.clone(),
            cancel.clone(),
            sips.clone(),
        ));
        let pid: libc::pid_t = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(value) = tokio::fs::read_to_string(&pid_path).await {
                    if let Ok(pid) = value.trim().parse() {
                        break pid;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("fixture sips did not start");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        if code == Code::Cancelled {
            cancel.cancel();
        } else {
            tokio::time::pause();
            tokio::time::advance(SIPS_TIMEOUT).await;
            tokio::time::resume();
        }
        let error = tokio::time::timeout(Duration::from_secs(5), job)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(error.code(), code);
        // Only the fixture's own child is queried. It has already been reaped.
        assert_eq!(
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_file(&pid_path).unwrap();
    }
}
