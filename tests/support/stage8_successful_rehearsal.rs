//! A signed, real agent crosses the installation boundary on a scratch job.

use super::*;
use crate::agentd::config::AGENT_SERVICE_LABEL;
use gitterm_core::{
    remote::catalog,
    remote::protocol::v6::{
        host_action_request, lifecycle_client::LifecycleClient,
        workspace_catalog_client::WorkspaceCatalogClient, AgentUpdatePolicy, ArchiveTaskAction,
        CatalogActivateRequest, CatalogMutationRequest, CatalogSnapshotRequest, ChatPreviewRequest,
        HostActionRequest, RequestAgentUpdateRequest, StartSessionRequest, StopSessionRequest,
        TaskControlRequest, WatchTasksRequest,
    },
    task_mcp::{GetTaskRequest, TaskControlOperation},
    tasks::TaskStore,
};
use serde_json::json;
use tonic::transport::Channel;

const MESSAGE: &str = "A saved rehearsal chat";
const CHAT_ID: &str = "00000000-0000-4000-8000-000000000001";
const RESUMED_CHAT_ID: &str = "00000000-0000-4000-8000-000000000002";
const RESUMED_MESSAGE: &str = "The restored tab opens this saved conversation";
const RENAMED_WORKSPACE: &str = "Renamed after the update";
const TASK_ID: &str = "fixture-task";

struct Installed {
    scratch: Scratch,
    _home: tempfile::TempDir,
    env: Vec<(&'static str, String)>,
    saved: Vec<(PathBuf, Vec<u8>)>,
    old_plist: Vec<u8>,
    old_hash: String,
    old_version: String,
    old_pid: i32,
    installation_id: String,
}

impl Installed {
    async fn start(prefix: &str, old: &Path, current: &Path, next: Option<&Path>) -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().canonicalize().unwrap();
        let label = format!("{prefix}{}", uuid::Uuid::new_v4().simple());
        let mut paths = Paths::under(root.clone(), &label);
        paths.plist = rehearsal_service_plist(&paths);
        private_agent_root(&paths);
        let interposer = isolation_library(
            &root,
            &[
                "-DSTAGE8_UPDATE_FIXTURE".into(),
                format!("-DFIXTURE_HOME={}", serde_json::to_string(&root).unwrap()),
                format!("-DFIXTURE_LABEL={}", serde_json::to_string(&label).unwrap()),
            ],
        );
        let env = vec![
            ("HOME", root.display().to_string()),
            ("TMPDIR", root.display().to_string()),
            ("DYLD_INSERT_LIBRARIES", interposer.display().to_string()),
            (
                "GITTERM_STAGE4_FIXTURE_KEYCHAIN",
                root.join("agent.keychain-db").display().to_string(),
            ),
        ];

        let package = root.join("Fixture.app");
        package_agent(&package, current, &root.join("candidate-agent"));
        fs::copy(old, &paths.binary).unwrap();
        assert_keychain_isolation_loaded(&paths.binary, &root, &env);
        assert_keychain_isolation_loaded(&package_binary(&package), &root, &env);
        if let Some(next) = next {
            let package = root.join("Next.app");
            package_agent(&package, next, &root.join("next-agent"));
            assert_keychain_isolation_loaded(&package_binary(&package), &root, &env);
        }
        agent_config(&paths, &package);
        let desktop = root.join(".config/gitterm-v6");
        fs::create_dir(&desktop).unwrap();
        let workspace = desktop.join("workspaces.json");
        fs::write(
            &workspace,
            json!({
                "active_workspace": 0,
                "workspaces": [{
                    "workspace_uid": "rehearsal-workspace",
                    "name": "Rehearsal",
                    "abbrev": "rh",
                    "dir": root,
                    "color": "Blue",
                    "active": true,
                    "tabs": [{
                        "dir": root,
                        "session_uid": "saved-rehearsal-chat",
                        "chat_session_id": CHAT_ID,
                    }],
                    "chats": [CHAT_ID],
                    "active_tab": 0,
                }],
            })
            .to_string(),
        )
        .unwrap();
        let transcript_dir = root.join(".codex/sessions/2026/12/13");
        fs::create_dir_all(&transcript_dir).unwrap();
        let transcript = write_transcript(&transcript_dir, &root, CHAT_ID, MESSAGE);
        let tasks = TaskStore::path_for_config_root(&paths.root);
        fs::write(
            &tasks,
            include_bytes!("../fixtures/stage45/tasks/old.tasks.json"),
        )
        .unwrap();

        // Generate the candidate plist with the real binary. Adapt the label
        // and fixture environment before exposing it to the staging command.
        let output = isolated_command(current, &env)
            .arg("launchd-plist")
            .arg("--root")
            .arg(&paths.root)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let mut new_plist: plist::Dictionary = plist::from_bytes(&output.stdout).unwrap();
        assert_eq!(new_plist["Label"].as_string(), Some(AGENT_SERVICE_LABEL));
        assert_eq!(
            new_plist["ProgramArguments"].as_array().unwrap()[0].as_string(),
            paths.binary.to_str(),
            "the account-home interposer must be active before invoking an update"
        );
        new_plist.insert("Label".into(), label.clone().into());
        let vars = new_plist
            .get_mut("EnvironmentVariables")
            .unwrap()
            .as_dictionary_mut()
            .unwrap();
        vars.extend(
            env.iter()
                .map(|(key, value)| ((*key).into(), value.clone().into())),
        );
        plist::to_file_xml(root.join("candidate.plist"), &new_plist).unwrap();

        // The older installer used a 4,096-descriptor soft limit and had no
        // update-generation marker. Keep those differences in its plist.
        let mut old_plist = new_plist;
        old_plist
            .get_mut("SoftResourceLimits")
            .unwrap()
            .as_dictionary_mut()
            .unwrap()
            .insert("NumberOfFiles".into(), 4096.into());
        plist::to_file_xml(&paths.plist, &old_plist).unwrap();
        let old_plist = fs::read(&paths.plist).unwrap();
        let old_hash = hash_file(&paths.binary).unwrap();
        let old_version = agent_version(old).await.unwrap();
        let scratch = Scratch {
            paths,
            supervisor: Launchd::current(),
        };
        scratch.supervisor.bootstrap(&scratch.paths.plist).unwrap();
        let (hello, channel) = connect_agent(&scratch.paths).await;
        assert_eq!(hello.agent_version, old_version);
        assert!(!hello.capabilities.iter().any(|name| name == "lifecycle_v1"));
        assert!(!hello.installation_id.is_empty());
        WorkspaceCatalogClient::new(channel.clone())
            .activate(owner(CatalogActivateRequest {
                source_root: desktop.display().to_string(),
                ..Default::default()
            }))
            .await
            .unwrap();
        assert_saved_state(channel, &transcript, &tasks).await;
        let saved = [
            workspace,
            transcript,
            tasks,
            scratch.paths.root.join("workspace-catalog.json"),
        ]
        .into_iter()
        .map(|path| {
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect();
        let old_pid = scratch_pid(&scratch);
        Self {
            scratch,
            _home: home,
            env,
            saved,
            old_plist,
            old_hash,
            old_version,
            old_pid,
            installation_id: hello.installation_id,
        }
    }

    fn paths(&self) -> &Paths {
        &self.scratch.paths
    }

    fn replace_package(&self) -> PathBuf {
        let root = &self.paths().home;
        let package = root.join("Fixture.app");
        fs::rename(&package, root.join("Previous.app")).unwrap();
        fs::rename(root.join("Next.app"), &package).unwrap();
        package_binary(&package)
    }

    async fn cli(&self, binary: &Path, args: &[&str], success: bool) -> String {
        let mut command = tokio::process::Command::from(isolated_command(binary, &self.env));
        let output = tokio::time::timeout(
            Duration::from_secs(125),
            command.args(args).kill_on_drop(true).output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            output.status.success(),
            success,
            "{command:?}: {}\n{}\nagent: {}\nguard: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
            fs::read_to_string(self.paths().root.join("agent.stderr.log")).unwrap_or_default(),
            fs::read_to_string(self.paths().root.join("agent-update-guard.log"))
                .unwrap_or_default(),
        );
        String::from_utf8(if success {
            output.stdout
        } else {
            output.stderr
        })
        .unwrap()
    }

    async fn transition(&self) -> Receipt {
        let paths = self.paths();
        let guard_plist = paths
            .plist
            .with_file_name(format!("{AGENT_SERVICE_LABEL}.update-guard.plist"));
        assert!(!guard_plist.exists());
        assert!(!paths.guard_binary().exists());
        let candidate = package_binary(&paths.home.join("Fixture.app"));
        let output = self.cli(&candidate, &["update"], true).await;
        assert_eq!(
            hash_file(&paths.guard_binary()).unwrap(),
            hash_file(&candidate).unwrap()
        );
        let guard: plist::Dictionary = plist::from_file(guard_plist).unwrap();
        let args = guard["ProgramArguments"].as_array().unwrap();
        assert_eq!(args[0].as_string(), paths.guard_binary().to_str());
        assert_eq!(args[1].as_string(), Some("update-guard"));
        let done = Receipt::read(&self.paths().root).unwrap().unwrap();
        assert_eq!(done.kind, UpdateKind::Transition);
        assert_eq!(done.from, self.old_version);
        assert_ne!(done.to, done.from);
        assert!(
            output
                .lines()
                .any(|line| line == format!("done {}", done.to)),
            "{output}"
        );
        self.assert_done(&done, &candidate, self.old_pid).await;
        done
    }

    async fn assert_done(&self, receipt: &Receipt, candidate: &Path, previous_pid: i32) {
        assert_eq!(receipt.state, UpdateState::Done);
        assert!(receipt.finalized);
        assert_eq!(receipt.to, agent_version(candidate).await.unwrap());
        assert_eq!(receipt.sha256, hash_file(candidate).unwrap());
        assert_eq!(receipt.sha256, hash_file(&self.paths().binary).unwrap());
        assert_eq!(
            receipt.candidate_plist_sha256.as_deref(),
            Some(hash_file(&self.paths().plist).unwrap().as_str())
        );
        let plist = fs::read(&self.paths().plist).unwrap();
        assert_ne!(plist, self.old_plist);
        let installed: plist::Dictionary = plist::from_bytes(&plist).unwrap();
        assert_eq!(
            installed["Label"].as_string(),
            Some(self.paths().label.as_str())
        );
        assert_eq!(installed["ProcessType"].as_string(), Some("Interactive"));
        let (hello, channel) = connect_agent(self.paths()).await;
        assert_eq!(hello.agent_version, receipt.to);
        assert_eq!(hello.installation_id, self.installation_id);
        assert!(hello
            .capabilities
            .iter()
            .any(|name| name == "agent_update_v1"));
        assert_ne!(scratch_pid(&self.scratch), previous_pid);
        self.assert_state(channel).await;
        eprintln!(
            "done {} -> {}. Installed plist and saved state verified.",
            receipt.from, receipt.to
        );
    }

    async fn assert_state(&self, channel: Channel) {
        let [_, (transcript, _), (tasks, _), _] = self.saved.as_slice() else {
            unreachable!("workspace, transcript and task store are seeded together");
        };
        assert_saved_state(channel, transcript, tasks).await;
        self.assert_saved_bytes();
    }

    fn assert_saved_bytes(&self) {
        for (path, original) in &self.saved {
            assert_eq!(&fs::read(path).unwrap(), original, "{}", path.display());
        }
    }

    async fn save_after_update(&self, channel: Channel) -> PathBuf {
        let mut catalog = WorkspaceCatalogClient::new(channel.clone());
        let before = catalog
            .snapshot(owner(CatalogSnapshotRequest::default()))
            .await
            .unwrap()
            .into_inner();
        let document: serde_json::Value = serde_json::from_slice(&before.document_json).unwrap();
        let tab = &document["workspaces"][0]["tabs"][0];
        let tab_id = tab[catalog::CATALOG_TAB_ID].as_str().unwrap().to_owned();
        let home = &self.paths().home;
        let transcript = write_transcript(
            self.saved[1].0.parent().unwrap(),
            home,
            RESUMED_CHAT_ID,
            RESUMED_MESSAGE,
        );
        let rename = catalog::Mutation::PatchWorkspace {
            workspace_uid: "rehearsal-workspace".into(),
            fields: json!({"name": RENAMED_WORKSPACE})
                .as_object()
                .unwrap()
                .clone(),
        };
        let save_chat = catalog::Mutation::PatchTabFields {
            workspace_uid: "rehearsal-workspace".into(),
            tabs: vec![catalog::ChangedTabFields {
                catalog_tab_id: tab_id,
                fields: json!({"chat_session_id": RESUMED_CHAT_ID})
                    .as_object()
                    .unwrap()
                    .clone(),
            }],
        };
        let mut revision = before.revision;
        for operation in [rename, save_chat] {
            let receipt = catalog
                .mutate(owner(CatalogMutationRequest {
                    catalog_id: before.catalog_id.clone(),
                    revision,
                    intent_id: uuid::Uuid::new_v4().to_string(),
                    operation_json: serde_json::to_vec(&operation).unwrap(),
                }))
                .await
                .unwrap()
                .into_inner();
            assert!(receipt.revision > revision);
            revision = receipt.revision;
        }

        let mut request = owner(HostActionRequest {
            action: Some(host_action_request::Action::ArchiveTask(
                ArchiveTaskAction {
                    task_id: TASK_ID.into(),
                },
            )),
        });
        request.metadata_mut().insert(
            catalog::REQUEST_CAPABILITY,
            catalog::CAPABILITY.parse().unwrap(),
        );
        GitTermAgentClient::new(channel)
            .host_action(request)
            .await
            .unwrap();
        transcript
    }

    fn restore_offline(&self) {
        let paths = self.paths();
        let (_, recovery_docs) = include_str!("../../gpui/README.md")
            .split_once("To restore the agent after the first Stage 8 update")
            .unwrap();
        let commands = recovery_docs.split("```").nth(3).unwrap();
        let commands = commands.strip_prefix("sh\n").unwrap();
        assert!(paths.label.starts_with("org.example.gitterm-slice4."));
        assert!(paths
            .plist
            .starts_with(self._home.path().canonicalize().unwrap()));
        run(Command::new("/bin/sh")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &paths.home)
            .env("agent_label", &paths.label)
            .env("agent_plist", &paths.plist)
            .arg("-c")
            .arg(commands));
    }
}

fn write_transcript(dir: &Path, cwd: &Path, id: &str, text: &str) -> PathBuf {
    let transcript = dir.join(format!("rollout-2026-12-13T10-00-00-{id}.jsonl"));
    let meta = json!({"type": "session_meta", "payload": {"id": id, "cwd": cwd, "source": "cli"}});
    let message = json!({"type": "response_item", "payload": {
        "type": "message", "role": "user",
        "content": [{"type": "input_text", "text": text}],
    }});
    fs::write(&transcript, format!("{meta}\n{message}\n")).unwrap();
    transcript
}

fn package_agent(package: &Path, agent: &Path, trusted_image: &Path) {
    make_bundle(package);
    let candidate = package_binary(package);
    fs::copy(agent, &candidate).unwrap();
    sign_bundle(package);
    // Register the same code signature as the standalone, installed image.
    fs::copy(candidate, trusted_image).unwrap();
}

fn isolated_command(binary: &Path, env: &[(&str, String)]) -> Command {
    let mut command = Command::new(binary);
    command
        .env_clear()
        .envs(env.iter().map(|(key, value)| (*key, value)));
    command
}

fn owner<T>(message: T) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    request.set_timeout(Duration::from_secs(20));
    local_desktop_headers(&mut request, std::process::id());
    request
}

async fn assert_saved_state(channel: Channel, transcript: &Path, tasks: &Path) {
    let catalog = WorkspaceCatalogClient::new(channel.clone())
        .snapshot(owner(CatalogSnapshotRequest::default()))
        .await
        .unwrap()
        .into_inner();
    let document: serde_json::Value = serde_json::from_slice(&catalog.document_json).unwrap();
    assert_eq!(document["workspaces"][0]["name"], "Rehearsal");
    assert_eq!(document["workspaces"][0]["chats"], json!([CHAT_ID]));
    let mut client = GitTermAgentClient::new(channel);
    assert_chat(&mut client, transcript, MESSAGE).await;
    let mut task_stream = client
        .watch_tasks(owner(WatchTasksRequest::default()))
        .await
        .unwrap()
        .into_inner();
    let published = tokio::time::timeout(Duration::from_secs(10), task_stream.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(Path::new(&published.store_path), tasks);
    let store = TaskStore::load_read_only(tasks).unwrap();
    assert!(store.get(TASK_ID).unwrap().archived_at.is_none());
}

async fn assert_chat(client: &mut GitTermAgentClient<Channel>, transcript: &Path, text: &str) {
    let chat = client
        .chat_preview(owner(ChatPreviewRequest {
            path: transcript.display().to_string(),
            backend: "codex".into(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(
        chat.messages.iter().any(|message| message.text == text),
        "{chat:?}"
    );
}

async fn assert_post_update_state(channel: Channel, transcript: &Path) -> String {
    let catalog = WorkspaceCatalogClient::new(channel.clone())
        .snapshot(owner(CatalogSnapshotRequest::default()))
        .await
        .unwrap()
        .into_inner();
    let document: serde_json::Value = serde_json::from_slice(&catalog.document_json).unwrap();
    let workspace = &document["workspaces"][0];
    assert_eq!(workspace["name"], RENAMED_WORKSPACE);
    assert_eq!(workspace["tabs"][0]["chat_session_id"], RESUMED_CHAT_ID);
    let mut agent = GitTermAgentClient::new(channel);
    assert_chat(&mut agent, transcript, RESUMED_MESSAGE).await;
    let operation = TaskControlOperation::Get(GetTaskRequest {
        task_id: TASK_ID.into(),
    });
    let mut request = owner(TaskControlRequest {
        caller: None,
        operation_json: serde_json::to_string(&operation).unwrap(),
    });
    request.metadata_mut().insert(
        catalog::REQUEST_CAPABILITY,
        catalog::CAPABILITY.parse().unwrap(),
    );
    let result = agent.task_control(request).await.unwrap().into_inner();
    let task: serde_json::Value = serde_json::from_str(&result.result_json).unwrap();
    assert_eq!(task["task_id"], TASK_ID);
    assert_eq!(task["lifecycle"], "archived");
    task["archived_at"].as_str().unwrap().into()
}

#[tokio::test]
#[ignore = "uses real agents on a disposable launchd label"]
async fn transition_reaches_done_and_owner_can_restore_the_old_agent() {
    let (prefix, old, current) = scratch_inputs();
    let fixture = Installed::start(&prefix, &old, &current, None).await;
    let done = fixture.transition().await;
    let installed_pid = scratch_pid(&fixture.scratch);
    assert_eq!(
        hash_file(&fixture.paths().prev_binary()).unwrap(),
        fixture.old_hash
    );
    assert_eq!(
        fs::read(fixture.paths().prev_plist()).unwrap(),
        fixture.old_plist
    );
    let refusal = fixture
        .cli(&fixture.paths().binary, &["rollback-installed"], false)
        .await;
    assert!(
        refusal.contains("unknown command: --store-support"),
        "{refusal}"
    );
    assert_eq!(Receipt::read(&fixture.paths().root).unwrap().unwrap(), done);
    assert_eq!(scratch_pid(&fixture.scratch), installed_pid);
    let (_, channel) = connect_agent(fixture.paths()).await;
    let transcript = fixture.save_after_update(channel.clone()).await;
    let archived_at = assert_post_update_state(channel, &transcript).await;
    fixture.restore_offline();
    assert_eq!(
        hash_file(&fixture.paths().binary).unwrap(),
        fixture.old_hash
    );
    assert_eq!(fs::read(&fixture.paths().plist).unwrap(), fixture.old_plist);
    let (hello, channel) = connect_agent(fixture.paths()).await;
    assert_eq!(hello.agent_version, fixture.old_version);
    assert_eq!(hello.installation_id, fixture.installation_id);
    assert_ne!(scratch_pid(&fixture.scratch), installed_pid);
    assert_eq!(
        assert_post_update_state(channel, &transcript).await,
        archived_at
    );
    eprintln!(
        "Offline recovery to {}. The previous agent read the renamed workspace, archived task and saved chat.",
        hello.agent_version
    );

    // Re-run the exact restore after the jobs and files have already changed.
    let restored_pid = scratch_pid(&fixture.scratch);
    fixture.restore_offline();
    let (hello, _) = connect_agent(fixture.paths()).await;
    assert_eq!(hello.agent_version, fixture.old_version);
    let reloaded_pid = scratch_pid(&fixture.scratch);
    assert_ne!(reloaded_pid, restored_pid);

    // Loading the leftover plist at login runs the guard and leaves a finalized
    // receipt alone, even though the old agent is now installed again.
    let paths = fixture.paths();
    let guard_label = paths.guard_label();
    let guard_plist = paths.guard_plist();
    let scoped: plist::Dictionary = plist::from_file(&guard_plist).unwrap();
    assert_eq!(scoped["Label"].as_string(), Some(guard_label.as_str()));
    let env = scoped["EnvironmentVariables"].as_dictionary().unwrap();
    for (key, value) in &fixture.env {
        assert_eq!(env[*key].as_string(), Some(value.as_str()));
    }
    fixture.scratch.supervisor.bootstrap(&guard_plist).unwrap();
    let guard_job = format!("gui/{}/{}", unsafe { libc::getuid() }, guard_label);
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let output = Command::new("/bin/launchctl")
                .args(["print", &guard_job])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let status = String::from_utf8(output.stdout).unwrap();
            if status.contains("last exit code = 0") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("guard exited successfully after loading the leftover plist");
    assert_eq!(Receipt::read(&paths.root).unwrap().unwrap(), done);
    assert_eq!(hash_file(&paths.binary).unwrap(), fixture.old_hash);
    assert_eq!(fs::read(&paths.plist).unwrap(), fixture.old_plist);
    assert_eq!(scratch_pid(&fixture.scratch), reloaded_pid);

    // Updating with the same package is valid because the installed image
    // was restored. An earlier finalized receipt cannot short-circuit it.
    let candidate = package_binary(&paths.home.join("Fixture.app"));
    fixture.cli(&candidate, &["update"], true).await;
    let again = Receipt::read(&paths.root).unwrap().unwrap();
    assert_eq!(again.state, UpdateState::Done);
    assert!(again.finalized);
    assert_ne!(again.candidate_generation, done.candidate_generation);
    assert_eq!(hash_file(&paths.binary).unwrap(), again.sha256);
    assert_ne!(scratch_pid(&fixture.scratch), reloaded_pid);
    let (hello, channel) = connect_agent(paths).await;
    assert_eq!(hello.agent_version, again.to);
    assert_eq!(
        assert_post_update_state(channel, &transcript).await,
        archived_at
    );
    eprintln!(
        "The restored agent survived the guard reload and updated again to {}.",
        again.to
    );
}

#[tokio::test]
#[ignore = "uses a real terminal and update driver on a disposable launchd label"]
async fn waiting_update_activates_after_work_ends_without_a_desktop() {
    let (prefix, old, current) = scratch_inputs();
    let next = configured_binary("GITTERM_STAGE8_NEXT_AGENT");
    let fixture = Installed::start(&prefix, &old, &current, Some(&next)).await;
    let first = fixture.transition().await;
    let running = scratch_pid(&fixture.scratch);
    let (_, channel) = connect_agent(fixture.paths()).await;
    let mut terminal = GitTermAgentClient::new(channel.clone());
    let mut start = owner(StartSessionRequest {
        workspace_id: "rehearsal-workspace".into(),
        cwd: fixture.paths().home.display().to_string(),
        kind: "shell".into(),
        command: vec!["/bin/sleep".into(), "120".into()],
        cols: 80,
        rows: 24,
        ..Default::default()
    });
    start.metadata_mut().insert(
        catalog::REQUEST_CAPABILITY,
        catalog::CAPABILITY.parse().unwrap(),
    );
    start
        .metadata_mut()
        .insert(catalog::WORKSPACE_UID_SELECTOR, "1".parse().unwrap());
    let session = terminal.start_session(start).await.unwrap().into_inner();
    assert!(session.running);

    let binary = fixture.replace_package();
    let mut lifecycle = LifecycleClient::new(channel);
    let pending = lifecycle
        .request_update(owner(RequestAgentUpdateRequest {
            request_id: "rehearsal-when-idle".into(),
            policy: AgentUpdatePolicy::WhenIdle.into(),
            retry_failed_package: false,
            expected_activity: None,
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(pending.state, "update_pending", "{pending:?}");
    assert_eq!(pending.blocked_by, ["terminals"]);
    assert_ne!(pending.to_version, first.to);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(scratch_pid(&fixture.scratch), running);
    assert_eq!(
        Receipt::read(&fixture.paths().root).unwrap().unwrap().state,
        UpdateState::UpdatePending
    );
    lifecycle
        .request_update(owner(RequestAgentUpdateRequest {
            request_id: pending.request_id.clone(),
            policy: AgentUpdatePolicy::Now.into(),
            retry_failed_package: false,
            expected_activity: Some(Default::default()),
        }))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let current = Receipt::read(&fixture.paths().root).unwrap().unwrap();
            if current.last_error.as_ref().is_some_and(|error| {
                error.code == gitterm_core::remote::lifecycle::UPDATE_ACTIVITY_CHANGED
            }) {
                assert_eq!(current.state, UpdateState::UpdatePending);
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the agent refused to close a terminal that was absent from the approved report");
    assert_eq!(scratch_pid(&fixture.scratch), running);
    eprintln!("Update stayed pending with one live terminal.");
    assert!(
        terminal
            .stop_session(owner(StopSessionRequest {
                session_id: session.session_id
            }))
            .await
            .unwrap()
            .into_inner()
            .stopped
    );
    drop(terminal);
    drop(lifecycle);
    let done = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let receipt = Receipt::read(&fixture.paths().root).unwrap().unwrap();
            if receipt.finalized && receipt.state.is_end() {
                break receipt;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "update did not finish: {:?}",
            Receipt::read(&fixture.paths().root)
        )
    });
    assert_eq!(done.request_id, pending.request_id);
    assert_eq!(done.from, first.to);
    assert_eq!(done.kind, UpdateKind::Update);
    fixture.assert_done(&done, &binary, running).await;
}
