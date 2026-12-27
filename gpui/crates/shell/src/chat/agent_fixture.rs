//! Starts the matching test agent against disposable desktop and provider state.
use crate::remote_client::{AgentClient, RemoteClient};
use gitterm_core::remote::config::RemoteAgentConfig;
use std::{
    fs,
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

pub(crate) const STAGE4_FIXTURE_KEYCHAIN_LIBRARY: &str = "agent-keychain.dylib";

pub(crate) struct AgentFixture {
    child: Child,
    pub(crate) config: RemoteAgentConfig,
    pub(crate) state_dir: PathBuf,
}

impl AgentFixture {
    fn agent_root(home: &Path, temporary: &Path) -> PathBuf {
        std::env::var_os(crate::local_agent::AGENT_ROOT_ENV)
            .map(PathBuf::from)
            .filter(|root| root.is_absolute() && root.starts_with(temporary))
            .unwrap_or_else(|| home.join(".config/gitterm-v6-agent"))
    }

    fn catalog_owner(&self) -> gitterm_core::remote::client::RemoteAgentBackend {
        let handshake = AgentClient::default().handshake(&self.config).unwrap();
        crate::local_agent::workspace_catalog_owner(
            self.config.clone(),
            &self.state_dir,
            &handshake,
        )
        .unwrap()
    }

    pub(crate) fn desktop(
        temporary: &Path,
        source: &Path,
    ) -> (Self, gitterm_core::desktop_store::DesktopStore) {
        let home = temporary.join("catalog-home");
        fs::create_dir(&home).unwrap();
        let fixture = Self::start(&home, source, temporary);
        let desktop = fixture.connect_desktop(source, &temporary.join("catalog-presentation"));
        (fixture, desktop)
    }

    pub(crate) fn connect_desktop(
        &self,
        source: &Path,
        presentation: &Path,
    ) -> gitterm_core::desktop_store::DesktopStore {
        let backend = self.catalog_owner();
        let snapshot = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(backend.catalog_snapshot())
            .unwrap();
        gitterm_core::desktop_store::DesktopStore::with_workspace_catalog(
            presentation,
            source,
            backend,
            snapshot,
            None,
        )
        .unwrap()
    }

    pub(crate) fn start(home: &Path, desktop: &Path, temporary: &Path) -> Self {
        Self::start_with_presentation(home, desktop, temporary, None, false)
    }

    pub(crate) fn start_for_stage4_audit(
        home: &Path,
        desktop: &Path,
        temporary: &Path,
        presentation: &Path,
    ) -> Self {
        Self::start_with_presentation(home, desktop, temporary, Some(presentation), false)
    }

    pub(crate) fn start_with_distinct_bearer(
        home: &Path,
        desktop: &Path,
        temporary: &Path,
    ) -> Self {
        Self::start_with_presentation(home, desktop, temporary, None, true)
    }

    fn start_with_presentation(
        home: &Path,
        desktop: &Path,
        temporary: &Path,
        presentation: Option<&Path>,
        distinct_bearer: bool,
    ) -> Self {
        assert!(home.is_absolute() && home.starts_with(temporary));
        assert!(desktop.is_absolute() && desktop.starts_with(temporary));
        let service = Self::agent_root(home, temporary);
        fs::create_dir_all(&service).unwrap();
        let token_file = service.join("token");
        fs::write(&token_file, uuid::Uuid::new_v4().to_string()).unwrap();
        fs::set_permissions(&token_file, fs::Permissions::from_mode(0o600)).unwrap();
        let loopback = || loop {
            let socket = TcpListener::bind("127.0.0.1:0").unwrap();
            if !(8797..=8799).contains(&socket.local_addr().unwrap().port()) {
                break socket;
            }
        };
        let socket = loopback();
        let task_mcp = loopback();
        let browser_mcp = loopback();
        let address = socket.local_addr().unwrap();
        fs::write(
            service.join("config.json"),
            serde_json::json!({
                "bind_addr": address.to_string(),
                "task_mcp_bind_addr": task_mcp.local_addr().unwrap().to_string(),
                "browser_mcp_bind_addr": browser_mcp.local_addr().unwrap().to_string(),
            })
            .to_string(),
        )
        .unwrap();
        drop((socket, task_mcp, browser_mcp));
        let fixture = Self::spawn(
            home,
            desktop,
            temporary,
            presentation,
            service,
            distinct_bearer,
        );
        let source = desktop.canonicalize().unwrap();
        let backend = fixture.catalog_owner();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                tokio::time::timeout(
                    Duration::from_secs(15),
                    backend.activate_catalog(source.to_str().unwrap().into(), false, false, None),
                )
                .await
                .expect("fixture catalog activation timed out")
                .expect("activate disposable catalog as local owner");
            });
        fixture
    }

    pub(crate) fn restart_for_stage4_audit(
        home: &Path,
        desktop: &Path,
        temporary: &Path,
        presentation: &Path,
    ) -> Self {
        Self::spawn(
            home,
            desktop,
            temporary,
            Some(presentation),
            Self::agent_root(home, temporary),
            false,
        )
    }

    fn spawn(
        home: &Path,
        desktop: &Path,
        temporary: &Path,
        presentation: Option<&Path>,
        service: PathBuf,
        distinct_bearer: bool,
    ) -> Self {
        assert!(home.is_absolute() && home.starts_with(temporary));
        assert!(desktop.is_absolute() && desktop.starts_with(temporary));
        if let Some(presentation) = presentation {
            assert!(presentation.is_absolute() && presentation.starts_with(temporary));
        }
        // The wrapper receives EOF even if the GPUI test process aborts.
        // It only signals the service it launched for this fixture.
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(
                r#"
agent=$1
pid_file=$2
shift 2
if [ -n "${GITTERM_STAGE4_FIXTURE_KEYCHAIN_LIBRARY:-}" ]; then
    DYLD_INSERT_LIBRARIES="$GITTERM_STAGE4_FIXTURE_KEYCHAIN_LIBRARY" "$agent" "$@" </dev/null &
else
    "$agent" "$@" </dev/null &
fi
child=$!
printf '%s\n' "$child" > "$pid_file"
while IFS= read -r line; do :; done
kill -TERM "$child" 2>/dev/null || :
wait "$child"
"#,
            )
            .arg("fixture-agent-parent")
            .arg(fixture_binary())
            .arg(service.join("test-server.pid"))
            .arg("serve")
            .stdin(Stdio::piped())
            .env_clear()
            .env("HOME", home)
            .env("TMPDIR", temporary)
            .env("GITTERM_V6_CONFIG_DIR", desktop)
            .env("GITTERM_V6_AGENT_CONFIG_DIR", &service)
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env(
                "PATH",
                format!(
                    "{}/.local/bin:{}/bin:/usr/bin:/bin",
                    home.display(),
                    temporary.display()
                ),
            );
        if distinct_bearer {
            command.arg("--token").arg(uuid::Uuid::new_v4().to_string());
        }
        if let Some(presentation) = presentation {
            command
                .env("GITTERM_GPUI_CONFIG_DIR", presentation)
                .env(
                    "GITTERM_STAGE4_FIXTURE_KEYCHAIN_LIBRARY",
                    temporary.join(STAGE4_FIXTURE_KEYCHAIN_LIBRARY),
                )
                .env(
                    "GITTERM_STAGE4_FIXTURE_KEYCHAIN",
                    temporary.join("agent.keychain-db"),
                );
        }
        let child = command.spawn().unwrap();
        let config = crate::local_agent::agent_from_config_dir(&service).unwrap();
        let mut fixture = Self {
            child,
            config,
            state_dir: service,
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match AgentClient::default().handshake(&fixture.config) {
                Ok(_) => break,
                Err(error) => {
                    assert!(
                        fixture.child.try_wait().unwrap().is_none(),
                        "fixture agent exited"
                    );
                    assert!(
                        Instant::now() < deadline,
                        "fixture agent did not become ready: {error}"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        fixture
    }
}

pub(crate) fn fixture_binary() -> PathBuf {
    let project = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .unwrap();
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| project.join("target"));
    if let Some(path) = std::env::var_os("GITTERM_V6_FIXTURE_AGENT").map(PathBuf::from) {
        assert!(
            path.is_absolute() && path.is_file(),
            "Invalid GITTERM_V6_FIXTURE_AGENT: {}",
            path.display()
        );
        return path;
    }
    [
        Some(target.join("debug/gitterm-v6-agent")),
        Some(project.join("target/release/gitterm-v6-agent")),
    ]
    .into_iter()
    .flatten()
    .find(|path| path.is_absolute() && path.is_file())
    .expect("Build the matching root gitterm-v6-agent before running Live Claude fixtures")
}

impl Drop for AgentFixture {
    fn drop(&mut self) {
        self.child.stdin.take();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Ok(None) => break,
                Err(error) => {
                    eprintln!("Wait for fixture agent: {error}");
                    break;
                }
            }
        }
    }
}

pub(crate) struct AgentFixtureOwner {
    pub(crate) _process: AgentFixture,
}
impl gpui::Global for AgentFixtureOwner {}

#[test]
fn ci_builds_the_root_agent_before_the_gpui_fixture_suite() {
    let workflow = include_str!("../../../../../.github/workflows/ci.yml");
    let (_, steps) = workflow
        .split_once("- name: GPUI tests (macOS only)")
        .unwrap();
    let build = steps
        .find("scripts/cargo.sh build --locked --bin gitterm-v6-agent")
        .unwrap();
    let fixture = steps
        .find(r#"GITTERM_V6_FIXTURE_AGENT="$PWD/target/debug/gitterm-v6-agent""#)
        .unwrap();
    let test = steps
        .find("scripts/cargo.sh test --manifest-path gpui/Cargo.toml")
        .unwrap();
    assert!(build < fixture && fixture < test);
}

#[test]
#[ignore = "set GITTERM_V6_FIXTURE_AGENT to a pre-repo-keys agent, such as 2b487c53"]
fn older_agent_reports_repo_settings_unavailable_after_catalog_connects() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let source = root.join("desktop");
    let checkout = root.join("checkout");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&checkout).unwrap();
    fs::write(
        source.join("workspaces.json"),
        serde_json::json!({
            "active_workspace": 0,
            "workspaces": [{"name":"Fixture", "abbrev":"F", "color":"blue", "dir":checkout, "tabs":[]}]
        })
        .to_string(),
    )
    .unwrap();
    let (_agent, desktop) = AgentFixture::desktop(&root, &source);
    let (initial, mut updates) = desktop.repo_keys().unwrap().subscribe();
    let update = if initial.error.is_some() {
        initial
    } else {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                (*tokio::time::timeout(Duration::from_secs(10), updates.recv())
                    .await
                    .unwrap()
                    .unwrap())
                .clone()
            })
    };
    assert_eq!(
        update.error.as_deref(),
        Some("Repo settings need an updated agent")
    );
    assert!(!update.replace);
    assert!(update.rows.is_empty());
}

#[test]
fn live_workspace_actions_survive_reconnect_with_historical_bytes_unchanged() {
    use gitterm_core::{
        desktop_store::DesktopStore, remote::catalog::Mutation, workspace_config::ParkedInfo,
    };

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = root.join("home");
    let desktop = root.join("desktop");
    let presentation = root.join("presentation");
    let checkout = root.join("checkout");
    for dir in [&home, &desktop, &presentation, &checkout] {
        fs::create_dir(dir).unwrap();
    }
    let historical = desktop.join("workspaces.json");
    let bytes = b"{\"workspaces\":[],\"active_workspace\":0}\n";
    fs::write(&historical, bytes).unwrap();
    let fixture = AgentFixture::start(&home, &desktop, &root);
    let backend = fixture.catalog_owner();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let connect = || {
        let initial = runtime.block_on(backend.catalog_snapshot()).unwrap();
        DesktopStore::with_workspace_catalog(
            &presentation,
            &desktop,
            backend.clone(),
            initial,
            None,
        )
        .unwrap()
    };
    let store = connect();
    let caller = uuid::Uuid::new_v4().to_string();
    let (created, opened) = store
        .catalog_action(Mutation::OpenFolder {
            directory: checkout.to_string_lossy().into_owned(),
            name: Some("Saved app".into()),
            initial_tab: Some(serde_json::json!({"dir": checkout, "session_uid": caller})),
        })
        .wait()
        .unwrap();
    assert!(opened.workspaces[0].active);
    let session = caller.clone();
    let saved = store
        .try_edit_workspaces(move |file| {
            let row = &mut file.workspaces[0];
            row.name = "Renamed app".into();
            row.tabs[0].session_uid = Some(session);
            row.active_tab = Some(0);
            Ok(())
        })
        .wait()
        .unwrap();
    assert_eq!(saved.workspaces[0].name, "Renamed app");
    assert!(
        saved.workspaces[0].tabs[0]
            .extra
            .contains_key("catalog_tab_id")
    );
    let (_, parked) = store
        .catalog_action(Mutation::ParkWorkspace {
            workspace_uid: created.workspace_uid.clone(),
            parked: ParkedInfo {
                note: "Follow up".into(),
                parked_at: chrono::Utc::now().to_rfc3339(),
            },
            keep_running: true,
        })
        .wait()
        .unwrap();
    assert!(!parked.workspaces[0].active);
    let park_id = parked.workspaces[0].extra["running_park_id"]
        .as_str()
        .unwrap()
        .to_owned();
    store.drain().wait().unwrap();
    drop(store);

    let store = connect();
    assert!(!store.latest_catalog().unwrap().workspaces[0].active);
    let (_, woke) = store
        .catalog_action(Mutation::WakePark {
            workspace_uid: created.workspace_uid,
            park_id,
            session_uid: caller,
            reason: gitterm_core::park::WakeReason::Finished,
        })
        .wait()
        .unwrap();
    assert!(woke.workspaces[0].active);
    assert_eq!(woke.workspaces[0].name, "Renamed app");
    store.drain().wait().unwrap();
    assert_eq!(fs::read(historical).unwrap(), bytes);
}

#[test]
fn remote_workspace_views_keep_tabs_on_the_owning_agent() {
    use gitterm_core::{
        desktop_store::DesktopStore,
        remote::catalog::{CATALOG_TAB_ID, Mutation},
        settings::WorkspaceColor,
        workspace_config::new_work_config,
    };
    use std::sync::Arc;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let (laptop_home, laptop_state) = (root.join("laptop-home"), root.join("laptop-state"));
    let (mini_home, mini_state) = (root.join("mini-home"), root.join("mini-state"));
    let (presentation, checkout) = (root.join("presentation"), root.join("checkout"));
    for dir in [
        &laptop_home,
        &laptop_state,
        &mini_home,
        &mini_state,
        &presentation,
        &checkout,
    ] {
        fs::create_dir(dir).unwrap();
    }
    let laptop_file = laptop_state.join("workspaces.json");
    let mini_file = mini_state.join("workspaces.json");
    let historical = b"{\"workspaces\":[],\"active_workspace\":0}\n";
    fs::write(&laptop_file, historical).unwrap();
    fs::write(&mini_file, historical).unwrap();
    let laptop = AgentFixture::start(&laptop_home, &laptop_state, &root);
    let mut mini = AgentFixture::start(&mini_home, &mini_state, &root);
    let mini_owner = mini.catalog_owner();
    mini.config.id = "mini".into();
    mini.config.name = "Mac mini".into();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let initial = runtime.block_on(mini_owner.catalog_snapshot()).unwrap();
    let created = runtime
        .block_on(mini_owner.mutate_catalog(
            initial.catalog_id,
            initial.revision,
            uuid::Uuid::new_v4().to_string(),
            &Mutation::OpenFolder {
                directory: checkout.to_string_lossy().into_owned(),
                name: Some("Mini work".into()),
                initial_tab: None,
            },
        ))
        .unwrap();
    use gitterm_core::stage4_settings::DeviceShard;
    struct FixtureShard {
        fields: std::sync::Mutex<serde_json::Map<String, serde_json::Value>>,
        mini: gitterm_core::remote::client::RemoteAgentBackend,
    }
    impl DeviceShard for FixtureShard {
        fn global(&self) -> serde_json::Map<String, serde_json::Value> {
            self.fields.lock().unwrap().clone()
        }
        fn stage_global(&self, fields: serde_json::Map<String, serde_json::Value>) {
            self.fields.lock().unwrap().extend(fields);
        }
        fn connection_backend(
            &self,
            id: &str,
        ) -> Option<gitterm_core::remote::client::RemoteAgentBackend> {
            (id == "mini").then(|| self.mini.clone())
        }
    }
    let device = Arc::new(FixtureShard {
        fields: Default::default(),
        mini: crate::remote_client::fixture_backend(mini.config.clone()),
    });
    let agent = laptop.catalog_owner();
    let connect = || {
        let snapshot = runtime.block_on(agent.catalog_snapshot()).unwrap();
        DesktopStore::with_workspace_catalog(
            &presentation,
            &laptop_state,
            agent.clone(),
            snapshot,
            Some(device.clone()),
        )
        .unwrap()
    };
    let laptop_store = connect();
    let uid = created.workspace_uid.clone();
    let dir = checkout.to_string_lossy().into_owned();
    let expected_caller = uuid::Uuid::new_v4().to_string();
    let caller = expected_caller.clone();
    laptop_store
        .try_edit_workspaces(move |file| {
            let mut view = new_work_config(
                "Mini work · Mac mini",
                Path::new(&dir),
                WorkspaceColor::Blue,
                Default::default(),
            );
            view.workspace_uid = Some(uid.clone());
            view.location = Some(
                gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent {
                    remote_id: "mini".into(),
                    workspace_id: uid,
                    root: dir.clone(),
                },
            );
            view.tabs.push(
                serde_json::from_value(serde_json::json!({"dir": dir, "session_uid": caller}))
                    .unwrap(),
            );
            file.workspaces.push(view);
            Ok(())
        })
        .wait()
        .unwrap();
    laptop_store.drain().wait().unwrap();
    drop(laptop_store);

    let (_, _, tabs) = runtime
        .block_on(mini_owner.catalog_desktop_tabs(vec![created.workspace_uid]))
        .unwrap();
    assert_eq!(
        tabs[0].tabs[0].session_uid.as_deref(),
        Some(expected_caller.as_str())
    );
    let owner_document = runtime.block_on(agent.catalog_snapshot()).unwrap();
    let owner_document = gitterm_core::remote::catalog::decode_document(&owner_document).unwrap();
    assert!(owner_document.workspaces.is_empty());
    let devices = serde_json::to_string(&device.global()).unwrap();
    assert!(devices.contains("Mini work"));
    assert!(!devices.contains(&expected_caller));
    assert!(!devices.contains(CATALOG_TAB_ID));
    let offline = connect().latest_catalog().unwrap();
    assert!(offline.workspaces[0].tabs.is_empty());
    assert_eq!(offline.workspaces[0].name, "Mini work · Mac mini");
    assert_eq!(fs::read(&laptop_file).unwrap(), historical);
    assert_eq!(fs::read(&mini_file).unwrap(), historical);
}

#[test]
fn retained_agent_terminal_exit_wakes_workspace_with_no_desktop_connected() {
    use gitterm_core::remote::{
        catalog::{DesktopTab, Mutation},
        launch::AgentSessionLaunch,
    };
    use gitterm_core::workspace_config::ParkedInfo;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = root.join("home");
    let desktop = root.join("desktop");
    let checkout = root.join("checkout");
    for dir in [&home, &desktop, &checkout] {
        fs::create_dir(dir).unwrap();
    }
    fs::write(
        desktop.join("workspaces.json"),
        b"{\"workspaces\":[],\"active_workspace\":0}\n",
    )
    .unwrap();
    let agent = AgentFixture::start(&home, &desktop, &root);
    let backend = agent.catalog_owner();
    let sessions = crate::remote_client::fixture_backend(agent.config.clone());
    let dir = checkout.to_string_lossy().into_owned();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let catalog = backend.catalog_snapshot().await.unwrap();
        let created = backend
            .mutate_catalog(
                catalog.catalog_id,
                catalog.revision,
                uuid::Uuid::new_v4().to_string(),
                &Mutation::OpenFolder {
                    directory: dir.clone(),
                    name: Some("Terminal checkout".into()),
                    initial_tab: None,
                },
            )
            .await
            .unwrap();
        let workspace_uid = created.workspace_uid;
        let launch = AgentSessionLaunch {
            cwd: dir.clone(),
            command: vec!["/bin/sh".into(), "-c".into(), "read -r input".into()],
            kind: "shell".into(),
            env: Vec::new(),
            cols: 80,
            rows: 24,
            adopt_codex_session_id: None,
            local_browser: false,
            ensure_workspace_docs: false,
            preparation: None,
        };
        let mut outside = launch.clone();
        outside.cwd = root.to_string_lossy().into_owned();
        let denied = sessions
            .start_workspace_terminal(workspace_uid.clone(), outside)
            .await
            .unwrap_err();
        assert!(
            denied
                .to_string()
                .contains("cwd is outside workspace dir and repos")
        );
        sessions
            .start_session(
                workspace_uid.clone(),
                root.to_string_lossy().into_owned(),
                "shell".into(),
                vec!["/usr/bin/true".into()],
                Vec::new(),
                80,
                24,
            )
            .await
            .expect("an ordinary v6 caller can still use a UUID-shaped session group");
        let terminal = sessions
            .start_workspace_terminal(workspace_uid.clone(), launch)
            .await
            .unwrap();
        let saved = backend
            .mutate_catalog(
                created.catalog_id,
                created.revision,
                uuid::Uuid::new_v4().to_string(),
                &Mutation::EditDesktopTabs {
                    workspace_uid: workspace_uid.clone(),
                    upsert: vec![DesktopTab {
                        catalog_tab_id: uuid::Uuid::new_v4().to_string(),
                        dir,
                        repo_dir: None,
                        tab_kind: None,
                        session_uid: None,
                        chat_session_id: None,
                        task_id: None,
                        task_session_id: None,
                        terminal_session: Some(terminal.session_id.clone()),
                    }],
                    remove: Vec::new(),
                    order: None,
                },
            )
            .await
            .unwrap();
        backend
            .mutate_catalog(
                saved.catalog_id,
                saved.revision,
                uuid::Uuid::new_v4().to_string(),
                &Mutation::ParkWorkspace {
                    workspace_uid,
                    parked: ParkedInfo {
                        note: "Wait for terminal".into(),
                        parked_at: chrono::Utc::now().to_rfc3339(),
                    },
                    keep_running: true,
                },
            )
            .await
            .unwrap();
        assert!(sessions.stop_session(terminal.session_id).await.unwrap());
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snapshot = backend.catalog_snapshot().await.unwrap();
                let decoded = gitterm_core::remote::catalog::decode_document(&snapshot).unwrap();
                if decoded.workspaces[0].active {
                    assert!(decoded.workspaces[0].extra.contains_key("park_wake_reason"));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the retained terminal exit wakes the agent-owned workspace");
    });
}

/// Stage 4 (decision I4–I6 (a)): with the device's `global` shard holding
/// selection and folds, a tab or workspace switch changes only the shard
/// and leaves the catalog revision alone; a structural edit and a catalog
/// action still reach the catalog and select there, mirrored into the
/// shard; another device's catalog selection never moves this device's.
#[test]
fn settled_selection_skips_catalog() {
    use gitterm_core::{
        desktop_store::DesktopStore, remote::catalog::Mutation, stage4_settings::DeviceShard,
    };
    use serde_json::{Map, Value, json};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Shard(Mutex<Map<String, Value>>);
    impl DeviceShard for Shard {
        fn global(&self) -> Map<String, Value> {
            self.0.lock().unwrap().clone()
        }
        fn stage_global(&self, fields: Map<String, Value>) {
            self.0.lock().unwrap().extend(fields);
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let (home, desktop, presentation) = (root.join("home"), root.join("desktop"), root.join("p"));
    let (one, two) = (root.join("one"), root.join("two"));
    for dir in [&home, &desktop, &presentation, &one, &two] {
        fs::create_dir(dir).unwrap();
    }
    fs::write(
        desktop.join("workspaces.json"),
        b"{\"workspaces\":[],\"active_workspace\":0}\n",
    )
    .unwrap();
    let fixture = AgentFixture::start(&home, &desktop, &root);
    let backend = fixture.catalog_owner();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let shard = Arc::new(Shard::default());
    let store = DesktopStore::with_workspace_catalog(
        &presentation,
        &desktop,
        backend.clone(),
        runtime.block_on(backend.catalog_snapshot()).unwrap(),
        Some(shard.clone() as Arc<dyn DeviceShard>),
    )
    .unwrap();
    let open = |dir: &std::path::Path, name: &str| {
        store
            .catalog_action(Mutation::OpenFolder {
                directory: dir.to_string_lossy().into_owned(),
                name: Some(name.into()),
                initial_tab: Some(json!({"dir": dir})),
            })
            .wait()
            .unwrap()
            .1
    };
    // The seed found no selection in the empty catalog; the first open
    // selected "One" in the catalog, and this device took that selection.
    assert_eq!(shard.global()["selected_workspace"], Value::Null);
    open(&one, "One");
    let opened = open(&two, "Two");
    let uid = |index: usize| opened.workspaces[index].workspace_uid.clone().unwrap();
    assert_eq!(opened.active_workspace, 0);
    assert_eq!(
        shard.global()["selected_workspace"],
        json!({"workspace_uid": uid(0)})
    );
    let revision = || {
        runtime
            .block_on(backend.catalog_snapshot())
            .unwrap()
            .revision
    };
    let settled = revision();

    // Switch workspace and fold a group: no catalog write.
    let switched = store
        .try_edit_workspaces(|file| {
            file.active_workspace = 1;
            file.workspaces[1].active_tab = Some(0);
            file.workspaces[1].collapsed_issue_groups.clear();
            Ok(())
        })
        .wait()
        .unwrap();
    assert_eq!(switched.active_workspace, 1);
    assert_eq!(revision(), settled, "a selection change wrote the catalog");
    assert_eq!(
        shard.global()["selected_workspace"],
        json!({"workspace_uid": uid(1)})
    );
    assert_eq!(shard.global()["collapsed_issue_groups"][uid(1)], json!([]));

    // Another device selects "One" (tab and folds) in the catalog: this
    // device stays on "Two".
    let document = runtime.block_on(backend.catalog_snapshot()).unwrap();
    let receipt = runtime
        .block_on(backend.mutate_catalog(
            document.catalog_id,
            document.revision,
            uuid::Uuid::new_v4().to_string(),
            &Mutation::SelectWorkspace {
                workspace_uid: uid(0),
                active_tab: Some(0),
                collapsed_issue_groups: Some(vec![]),
            },
        ))
        .unwrap();
    // Wait for this store's publication before editing against the new revision.
    let mut publication = store.watch_catalog().unwrap();
    runtime.block_on(async {
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            publication.wait_for(|update| {
                update
                    .as_ref()
                    .ok()
                    .and_then(Option::as_ref)
                    .is_some_and(|(revision, _)| *revision >= receipt.revision)
            }),
        )
        .await
        .expect("external catalog selection reached the desktop store")
        .unwrap();
    });
    // A structural edit reaches the catalog.
    let renamed = store
        .try_edit_workspaces(|file| {
            file.workspaces[0].name = "Renamed".into();
            Ok(())
        })
        .wait()
        .unwrap();
    assert!(
        revision() > settled + 1,
        "the rename did not reach the catalog"
    );
    assert_eq!(renamed.workspaces[0].name, "Renamed");
    assert_eq!(
        renamed.active_workspace, 1,
        "another device moved this selection"
    );
    assert!(renamed.workspaces[1].collapsed_issue_groups.is_empty());
    assert_eq!(
        renamed.workspaces[0].collapsed_issue_groups,
        gitterm_core::issues::IssueGroup::default_collapsed(),
        "another device's folds reached this device"
    );
    store.drain().wait().unwrap();
}
