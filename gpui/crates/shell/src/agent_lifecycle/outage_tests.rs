use super::*;
use std::{os::unix::fs::PermissionsExt, process::Command as Process};

const LABEL_PREFIX: &str = "org.example.gitterm-stage8-outage.";

struct ScratchJob {
    domain: String,
    label: String,
    plist: PathBuf,
    home: PathBuf,
    loaded: bool,
}

impl ScratchJob {
    fn new(home: PathBuf) -> Self {
        let id = std::env::var("GITTERM_STAGE8_OUTAGE_ID").map_or_else(
            |_| uuid::Uuid::new_v4(),
            |id| uuid::Uuid::parse_str(&id).unwrap(),
        );
        let label = format!("{LABEL_PREFIX}{id}");
        let plist = home.join(format!("Library/LaunchAgents/{label}.plist"));
        fs::create_dir_all(plist.parent().unwrap()).unwrap();
        let binary = home.join(".local/bin/gitterm-v6-agent");
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(&binary, "#!/bin/sh\nexit 42\n").unwrap();
        fs::set_permissions(binary, fs::Permissions::from_mode(0o700)).unwrap();
        let domain = format!("gui/{}", unsafe { libc::getuid() });
        Self {
            domain,
            label,
            plist,
            home,
            loaded: false,
        }
    }

    fn target(&self) -> String {
        format!("{}/{}", self.domain, self.label)
    }

    fn bootstrap(&mut self, crash: bool) {
        self.load(&self.job_plist(crash));
    }

    fn job_plist(&self, running: bool) -> plist::Dictionary {
        let binary = self.home.join(".local/bin/gitterm-v6-agent");
        plist::Dictionary::from_iter([
            ("Label", self.label.clone().into()),
            (
                "ProgramArguments",
                plist::Value::Array(vec![binary.to_str().unwrap().into(), "serve".into()]),
            ),
            ("RunAtLoad", running.into()),
            ("KeepAlive", running.into()),
            ("ThrottleInterval", 1.into()),
        ])
    }

    fn load(&mut self, value: &plist::Dictionary) {
        assert!(!self.loaded);
        plist::to_file_xml(&self.plist, value).unwrap();
        let output = Process::new("/bin/launchctl")
            .arg("bootstrap")
            .arg(&self.domain)
            .arg(&self.plist)
            .output()
            .unwrap();
        assert!(output.status.success(), "bootstrap scratch job: {output:?}");
        self.loaded = true;
    }

    fn start_legacy(&mut self, state: &Path, legacy: &Path) {
        let binary = self.home.join(".local/bin/gitterm-v6-agent");
        fs::copy(legacy, &binary).unwrap();
        let desktop = self.home.join("desktop");
        fs::create_dir(&desktop).unwrap();
        fs::write(state.join("token"), TOKEN).unwrap();
        fs::set_permissions(state.join("token"), fs::Permissions::from_mode(0o600)).unwrap();
        let binding = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        fs::write(
            state.join("config.json"),
            serde_json::json!({
                "bind_addr": binding.local_addr().unwrap().to_string(),
                "task_mcp_bind_addr": "127.0.0.1:0",
                "browser_mcp_bind_addr": "127.0.0.1:0",
            })
            .to_string(),
        )
        .unwrap();
        drop(binding);
        let keychain = self.home.join("isolated-keychain.dylib");
        crate::stage4_trace_tests::build_library(
            &self.home,
            &keychain,
            "stage4_agent_isolation.c",
            &[
                "-Wno-deprecated-declarations",
                "-framework",
                "CoreFoundation",
                "-framework",
                "Security",
            ],
        );
        let variables = [
            ("HOME", self.home.as_path()),
            ("TMPDIR", self.home.as_path()),
            ("GITTERM_V6_CONFIG_DIR", desktop.as_path()),
            ("GITTERM_V6_AGENT_CONFIG_DIR", state),
            ("GITTERM_GPUI_CONFIG_DIR", &self.home.join("presentation")),
            (
                "GITTERM_STAGE4_FIXTURE_KEYCHAIN",
                &self.home.join("agent.keychain-db"),
            ),
            ("DYLD_INSERT_LIBRARIES", keychain.as_path()),
        ];
        let mut plist = self.job_plist(true);
        plist.insert(
            "EnvironmentVariables".into(),
            plist::Value::Dictionary(
                variables
                    .into_iter()
                    .map(|(key, path)| (key, path.to_str().unwrap()))
                    .collect(),
            ),
        );
        self.load(&plist);
    }

    fn bootout(&mut self) {
        assert!(self.loaded);
        let output = Process::new("/bin/launchctl")
            .args(["bootout", &self.target()])
            .output()
            .unwrap();
        assert!(output.status.success(), "bootout scratch job: {output:?}");
        self.loaded = false;
    }
}

impl Drop for ScratchJob {
    fn drop(&mut self) {
        if self.loaded {
            let _ = Process::new("/bin/launchctl")
                .args(["bootout", &self.target()])
                .output();
        }
    }
}

#[tokio::test]
#[ignore = "uses macOS launchd with an isolated scratch label"]
async fn unavailable_installation_states_recover_without_a_click() {
    let legacy_binary = PathBuf::from(
        std::env::var_os("GITTERM_STAGE8_LEGACY_AGENT")
            .expect("provide the release legacy fixture"),
    );
    assert!(legacy_binary.is_absolute() && legacy_binary.is_file());
    let version = Process::new(&legacy_binary)
        .arg("--version")
        .output()
        .unwrap();
    assert!(version.status.success());
    let old_detail = format!(
        "Agent version {}",
        String::from_utf8(version.stdout).unwrap().trim()
    );
    let root = tempfile::tempdir().unwrap();
    let mut job = ScratchJob::new(root.path().join("home"));
    let installation = os_activation::Installation::scratch(job.home.clone(), &job.label);
    let state = installation.root();
    fs::create_dir_all(&state).unwrap();
    job.bootstrap(false);
    assert_eq!(
        installation.job().await.unwrap(),
        os_activation::Job::Stopped
    );

    let ready = || {
        let (requests, _) = mpsc::unbounded_channel();
        Fixture::start(
            &state,
            Handshake {
                calls: Arc::default(),
                version: "6.0.0+1.fixture",
                lifecycle: true,
                preview_agent: true,
            },
            Some(Lifecycle {
                requests,
                watches: Arc::default(),
                refusal: None,
                last_update: None,
            }),
        )
    };
    let first = ready().await;
    let (_mode, modes) = watch::channel(Mode::Live);
    let (_commands, requests) = mpsc::channel(1);
    let (publish, mut rows) = watch::channel(Row::connecting());
    let observer = tokio::spawn(monitor(
        Environment {
            root: state.clone(),
            installation: Some(installation.clone()),
            app: Some(root.path().join("GitTerm.app")),
            build: Some("6.0.0+1.fixture"),
        },
        Arc::default(),
        Arc::new(OwnerTransport::fixture(state.clone())),
        modes,
        requests,
        publish,
    ));
    let check_ready = |row: &Row| row.message.starts_with("GitTerm agent · version ");
    row(&mut rows, check_ready).await;
    first.stop().await;

    let stopped = |row: &Row| {
        row.message == "The agent isn't running."
            && row.actions.iter().map(Action::label).eq(["Start agent"])
    };
    row(&mut rows, stopped).await;
    let restarted = ready().await;
    row(&mut rows, check_ready).await;

    job.bootout();
    assert_eq!(
        installation.job().await.unwrap(),
        os_activation::Job::Unloaded
    );
    restarted.stop().await;
    row(&mut rows, stopped).await;
    let restarted = ready().await;
    row(&mut rows, check_ready).await;

    job.bootstrap(true);
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if installation.job().await.unwrap() == os_activation::Job::CrashLoop(42) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("scratch launchd job reached a crash loop");
    restarted.stop().await;
    row(&mut rows, |row| {
        row.message == "The agent keeps failing to start (update failed)."
            && row.detail.as_deref() == Some("Last exit code 42.")
            && row
                .actions
                .iter()
                .map(Action::label)
                .eq(["Show agent log", "Copy rollback command"])
    })
    .await;
    job.bootout();
    let restarted = ready().await;
    row(&mut rows, check_ready).await;

    let legacy = Handshake {
        calls: Arc::default(),
        version: "6.0.0+0.legacy",
        lifecycle: false,
        preview_agent: true,
    };
    let bad = Fixture::start_with_credential(&state, legacy, None, "incorrect-fixture-token").await;
    restarted.stop().await;
    row(&mut rows, |row| {
        row.message == "This Mac's agent token doesn't match. Run the installer to repair it."
            && row
                .actions
                .iter()
                .map(Action::label)
                .eq(["Copy install command"])
    })
    .await;
    bad.stop().await;
    let restarted = ready().await;
    row(&mut rows, check_ready).await;

    restarted.stop().await;
    job.start_legacy(&state, &legacy_binary);
    row(&mut rows, |row| {
        row.detail.as_deref() == Some(old_detail.as_str())
            && row.actions.iter().map(Action::label).eq([
                "Copy install command",
                "Copy command that ends open terminals",
            ])
    })
    .await;
    job.bootout();
    let restarted = ready().await;
    row(&mut rows, check_ready).await;
    observer.abort();
    let _ = observer.await;
    restarted.stop().await;
    assert_eq!(
        installation.job().await.unwrap(),
        os_activation::Job::Unloaded
    );
}
