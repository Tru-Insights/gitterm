#![cfg(unix)]

use gitterm_core::{
    remote::{
        client::{
            CloseWorkerAction, HostAction, LaunchFromUiAction, ReleaseWorkerFolderAction,
            RemoteAgentBackend, RemoteAgentClientConfig, RemoteAgentClientError, StopTaskAction,
            TaskControlRequest,
        },
        phone::phones::{PhoneRegistry, PhoneScope},
    },
    task_mcp::{CreateTaskRequest, TaskControlOperation},
    tasks::{
        Delegation, DelegationChild, DelegationKind, DelegationParent, DelegationStatus,
        ExecutorTarget, GitBase, HarnessConversationBackend, HarnessConversationRef, HarnessKind,
        HarnessSelection, NewDelegation, NewTaskRecord, RepositoryIdentity, StoppingBoundary,
        TaskLifecycle, TaskRecord, TaskSessionRecord, TaskStore, TaskWorktreeState,
        WorkspaceIdentity, WorkspaceLocationIdentity,
    },
};
use serde_json::{json, Value};
use std::{
    net::TcpListener, os::unix::fs::PermissionsExt, path::Path, process::Stdio, time::Duration,
};
use tokio::process::Command;

fn grant_executable(path: &Path, source: &str) {
    std::fs::write(path, source).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn reserve_port() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").unwrap()
}

fn git(root: &Path, args: &[&str]) {
    let output = std::process::Command::new("/usr/bin/git")
        .env_clear()
        .env("HOME", root)
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn check_owner(trace: &Path, owner: u32) -> Result<Vec<String>, String> {
    let text = std::fs::read_to_string(trace).map_err(|e| e.to_string())?;
    let mut kinds = Vec::new();
    for line in text.lines() {
        let row: Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
        let parents = row["parents"]
            .as_array()
            .ok_or("missing process ancestry")?;
        if !parents
            .iter()
            .any(|parent| parent.as_u64() == Some(u64::from(owner)))
        {
            return Err(format!(
                "launch {} did not descend from the serve process",
                row["launch"]
            ));
        }
        kinds.push(
            row["kind"]
                .as_str()
                .ok_or("missing fixture process kind")?
                .to_owned(),
        );
    }
    kinds.sort();
    Ok(kinds)
}

#[tokio::test]
async fn phone_and_worker_launch_only_under_serve() {
    let fixture = tempfile::tempdir().unwrap();
    // Saved tasks hold real paths; macOS temp folders are reached through a link.
    let root = &fixture.path().canonicalize().unwrap();
    let home = root.join("home");
    let desktop = root.join("desktop");
    let agent = root.join("agent");
    let repo = root.join("repo");
    let uid = uuid::Uuid::new_v4().to_string();
    for path in [&home, &desktop, &agent, &repo] {
        std::fs::create_dir(path).unwrap();
    }
    git(&repo, &["init", "-q", "-b", "main"]);
    git(
        &repo,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "fixture",
        ],
    );
    let bare = root.join("published.git");
    std::fs::create_dir(&bare).unwrap();
    git(&bare, &["init", "--bare", "-q"]);
    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "https://github.invalid/fixture/repo.git",
        ],
    );
    git(
        &repo,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            bare.to_str().unwrap(),
        ],
    );
    let historical = root.join("historical worktree");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "task/historical",
            historical.to_str().unwrap(),
            "main",
        ],
    );
    let base = std::process::Command::new("/usr/bin/git")
        .args(["rev-parse", "main"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(base.status.success());
    let time = "2026-01-01T00:00:00Z";
    let mut old_task = TaskRecord::new_draft(
        NewTaskRecord {
            task_id: "task-historical".into(),
            title: "Historical worker".into(),
            objective: "Previous objective".into(),
            workspace: WorkspaceIdentity {
                name: "Fixture".into(),
                location: WorkspaceLocationIdentity::Local {
                    directory: repo.clone(),
                },
            },
            repository: RepositoryIdentity {
                common_dir: repo.join(".git"),
                remote_url: None,
            },
            issue: None,
            base: GitBase {
                reference: "main".into(),
                commit: String::from_utf8(base.stdout).unwrap().trim().into(),
            },
            branch: "task/historical".into(),
            executor: ExecutorTarget::Local,
            harness: None,
            stopping_boundary: StoppingBoundary::PlanOnly,
        },
        time,
    );
    old_task.lifecycle = TaskLifecycle::Stopped;
    old_task.worktree.path = Some(historical.clone());
    old_task.worktree.state = TaskWorktreeState::Ready;
    old_task.sessions.push(TaskSessionRecord {
        task_session_id: "historical-session".into(),
        label: "Pi".into(),
        harness: None,
        conversation: Some(HarnessConversationRef {
            backend: HarnessConversationBackend::Pi,
            session_id: "pi-recorded-session".into(),
        }),
        objective_delivery: Default::default(),
        worker: None,
        extra: Default::default(),
        launch_identity: None,
        created_at: time.into(),
        updated_at: time.into(),
    });
    let queued_path = root.join("queued worktree");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "task/restored-queue",
            queued_path.to_str().unwrap(),
            "main",
        ],
    );
    let mut queued_task = old_task.clone();
    queued_task.task_id = "task-restored-queue".into();
    queued_task.branch = "task/restored-queue".into();
    queued_task.sessions.clear();
    queued_task.lifecycle = TaskLifecycle::Ready;
    queued_task.worktree.path = Some(queued_path);
    queued_task.harness = Some(HarnessSelection {
        kind: HarnessKind::TerminalPreset {
            preset_name: "Restored worker".into(),
        },
        model: None,
    });
    let mut queued_delegation = Delegation::new_requested(
        NewDelegation {
            kind: DelegationKind::Implement,
            parent: DelegationParent {
                session_uid: uid.clone(),
                chat_session_id: None,
                workspace: "Fixture".into(),
                cwd: repo.clone(),
            },
            child: DelegationChild::TaskSession {
                task_id: queued_task.task_id.clone(),
                task_session_id: None,
                conversation: None,
                preset_name: Some("Restored worker".into()),
                model: None,
                role: None,
            },
            brief: "Restore this queued worker".into(),
            target: None,
            previous: None,
            options: Default::default(),
        },
        time,
    );
    queued_delegation.worker_recovery_required = true;
    let queued_delegation_id = queued_delegation.delegation_id.clone();
    let mut legacy_store = TaskStore::load(desktop.join("tasks.json")).unwrap();
    legacy_store.insert(old_task).unwrap();
    legacy_store.insert(queued_task).unwrap();
    legacy_store
        .record_lifecycle_signal("task-restored-queue", TaskLifecycle::Queued, None, time)
        .unwrap();
    legacy_store.insert_delegation(queued_delegation).unwrap();
    let worker = root.join("worker");
    let restored = root.join("restored-worker");
    let trace = root.join("trace.jsonl");
    let claude = root.join("claude");
    let fake = r#"#!/usr/bin/python3
import json, os, subprocess, sys, uuid
parents = []
parent = os.getppid()
while parent > 1 and parent not in parents:
    parents.append(parent)
    value = subprocess.run(['/bin/ps', '-o', 'ppid=', '-p', str(parent)], capture_output=True, text=True).stdout.strip()
    if not value.isdigit():
        break
    parent = int(value)
kind = os.path.basename(sys.argv[0])
default_trace = os.path.join(os.path.dirname(os.path.realpath(sys.argv[0])), 'trace.jsonl')
with open(os.environ.get('FIXTURE_LAUNCH_TRACE', default_trace), 'a') as trace:
    trace.write(json.dumps({'launch':str(uuid.uuid4()),'kind':kind,'parents':parents,'args':sys.argv[1:]})+'\n')
for line in sys.stdin:
    if os.path.basename(sys.argv[0]) != 'claude':
        continue
    frame = json.loads(line)
    if frame.get('type') == 'control_request':
        print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':frame['request_id'],'response':{}}}),flush=True)
        if frame.get('request',{}).get('subtype') == 'initialize':
            print(json.dumps({'type':'system','subtype':'init','session_id':'fixture-session','tools':[],'mcp_servers':[],'model':'opus','permissionMode':'auto'}),flush=True)
"#;
    grant_executable(&claude, fake);
    grant_executable(&worker, fake);
    grant_executable(&restored, fake);
    grant_executable(&root.join("pi"), fake);
    // The worker starts in a login shell with the desktop terminal's PATH.
    std::fs::write(
        home.join(".bash_profile"),
        "export PATH=\"$HOME/..:$PATH\"\n",
    )
    .unwrap();
    grant_executable(
        &root.join("gh"),
        r#"#!/bin/sh
marker="$(dirname "$0")/draft"
case "$1 $2" in
  "--version ") echo "gh version fixture" ;;
  "auth status")
    printf 'github.invalid\n  Logged in to github.invalid account fixture\n'
    ;;
  "auth token") echo fixture-token ;;
  "pr create")
    [ "$3" = --draft ] && [ "$5" = task/historical ] && [ "$7" = main ] || exit 1
    touch "$marker"
    ;;
  "pr list")
    if [ "$4" = task/historical ] && [ -f "$marker" ]; then
      printf '[{"url":"https://github.invalid/fixture/repo/pull/44","number":44,"headRefOid":"%s","isDraft":true}]\n' "$(git rev-parse HEAD)"
    else
      echo '[]'
    fi
    ;;
  api\ *) echo true ;;
  *) exit 1 ;;
esac
"#,
    );
    std::fs::write(desktop.join("workspaces.json"), json!({"active_workspace":0,"workspaces":[{
        "name":"Fixture","abbrev":"F","dir":repo,"repos":[repo],"color":"blue","guidelines_off":true,
        "tabs":[{"dir":repo,"tab_kind":"agent","agent_local":true,"chat_session_id":"fixture-session",
            "session_uid":uid,"agent_config":{"backend":"claude","model":"opus","permission_mode":"auto"}}]
    }]}).to_string()).unwrap();
    std::fs::write(
        desktop.join("settings.json"),
        json!({"max_concurrent_local_tasks":1,"agent_presets":[
            {"name":"Fixture worker","command":worker},
            {"name":"Restored worker","command":restored}
        ]})
        .to_string(),
    )
    .unwrap();
    let phone = {
        let registry = PhoneRegistry::load(&desktop).unwrap();
        let code = registry
            .create_pairing("Fixture", PhoneScope::Act)
            .unwrap()
            .code;
        registry.redeem(&code).unwrap()
    };
    let rpc = reserve_port();
    let phone_port = reserve_port();
    let task_mcp = reserve_port();
    let browser_mcp = reserve_port();
    let rpc_addr = rpc.local_addr().unwrap();
    let phone_addr = phone_port.local_addr().unwrap();
    std::fs::write(agent.join("config.json"), json!({"phone_addr":phone_addr.to_string(), "task_mcp_bind_addr":task_mcp.local_addr().unwrap().to_string(), "browser_mcp_bind_addr":browser_mcp.local_addr().unwrap().to_string()}).to_string()).unwrap();
    gitterm::agentd::local_host::own_token(&agent).unwrap();
    let remote_token = "fixture-remote-token";
    let path = std::env::join_paths([root, Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_gitterm-v6-agent"));
    command
        .args([
            "serve",
            "--name",
            "Fixture",
            "--addr",
            &rpc_addr.to_string(),
            "--token",
            remote_token,
        ])
        .env_clear()
        .env("HOME", &home)
        .env("TMPDIR", root)
        .env("PATH", path)
        .env("SHELL", "/bin/bash")
        .env("GITTERM_V6_CONFIG_DIR", &desktop)
        .env("GITTERM_V6_AGENT_CONFIG_DIR", &agent)
        .env("FIXTURE_LAUNCH_TRACE", &trace)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    #[cfg(target_os = "macos")]
    {
        use gitterm::agentd::workspace_catalog::import::{activate, ImportPaths};
        let root = root.canonicalize().unwrap();
        activate(
            &ImportPaths {
                source: desktop.canonicalize().unwrap(),
                agent: agent.canonicalize().unwrap(),
                legacy_live_record: root.join("fixture-live-record.json"),
                backups: root.join("fixture-backups"),
            },
            &Default::default(),
            |_, _, _, _| std::ops::ControlFlow::Continue(()),
        )
        .unwrap();
    }
    drop(rpc);
    drop(phone_port);
    drop(task_mcp);
    drop(browser_mcp);
    let mut serve = command.spawn().unwrap();
    let owner = serve.id().unwrap();
    let client = hyper::Client::new();
    let uri = format!("http://{phone_addr}/api");
    let post = || {
        hyper::Request::post(format!("{uri}/chats/fixture-session/continue"))
            .header("authorization", format!("Bearer {}", phone.token))
            .header("x-gitterm-phone-capabilities", "chat_continue_v1")
            .body(hyper::Body::from(r#"{"target":"session"}"#))
            .unwrap()
    };
    let first = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match client.request(post()).await {
                Ok(response) => break response,
                Err(error) if error.is_connect() => {
                    tokio::time::sleep(Duration::from_millis(40)).await
                }
                Err(error) => panic!("device ingress: {error}"),
            }
        }
    })
    .await
    .expect("agent never served its phone port");
    assert_eq!(first.status(), 200);
    let continued = hyper::body::to_bytes(first.into_body()).await.unwrap();
    let again = client.request(post()).await.unwrap();
    assert_eq!(
        hyper::body::to_bytes(again.into_body()).await.unwrap(),
        continued
    );

    let rpc = RemoteAgentBackend::new(
        RemoteAgentClientConfig {
            remote_id: "fixture".into(),
            name: "Fixture".into(),
            endpoint: format!("http://{rpc_addr}"),
            token_ref: agent.join("token").to_string_lossy().into_owned(),
        },
        |path| {
            std::fs::read_to_string(path).map_err(|error| {
                RemoteAgentClientError::new(format!("read fixture credential: {error}"))
            })
        },
        "fixture",
    );
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let store = TaskStore::load_read_only(agent.join("tasks.json")).unwrap();
            let promoted = store
                .delegation(&queued_delegation_id)
                .is_some_and(|delegation| {
                    delegation.status == DelegationStatus::Running
                        && !delegation.worker_recovery_required
                });
            let started =
                std::fs::read_to_string(&trace).is_ok_and(|text| text.contains("restored-worker"));
            if promoted && started {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the migrated queued delegation never launched");
    rpc.host_action(HostAction::StopTask(StopTaskAction {
        task_id: "task-restored-queue".into(),
    }))
    .await
    .unwrap();
    let created = rpc
        .task_control(TaskControlRequest {
            caller: Some(uid),
            operation_json: serde_json::to_string(&TaskControlOperation::Create(
                CreateTaskRequest {
                    title: "Fixture task".into(),
                    objective: "Witness ownership of one worker".into(),
                    repository_path: repo,
                    workspace_name: Some("Fixture".into()),
                    issue_key: Some("TRU-150".into()),
                    base_reference: Some("main".into()),
                    stopping_boundary: None,
                },
            ))
            .unwrap(),
        })
        .await
        .unwrap();
    let task: Value = serde_json::from_str(&created.result_json).unwrap();
    let task_id = task["task_id"].as_str().unwrap().to_owned();
    rpc.host_action(HostAction::LaunchFromUi(LaunchFromUiAction {
        task_id: task_id.clone(),
        preset_name: Some("Fixture worker".into()),
    }))
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !std::fs::read_to_string(&trace).is_ok_and(|text| text.lines().count() >= 3) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("agent did not exec both fixture providers");
    use gitterm_core::remote::client::{
        publish_task_action::Kind, ArchiveTaskAction, CancelTaskQueueAction,
        CleanupTaskWorktreeAction, PublishTaskAction, ResumeTaskWorkerAction,
    };
    let queued = rpc
        .host_action(HostAction::LaunchFromUi(LaunchFromUiAction {
            task_id: "task-historical".into(),
            preset_name: Some("Fixture worker".into()),
        }))
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&queued.result_json).unwrap()["queued"],
        true
    );
    rpc.host_action(HostAction::CancelTaskQueue(CancelTaskQueueAction {
        task_id: "task-historical".into(),
    }))
    .await
    .unwrap();
    let task_store = TaskStore::load_read_only(agent.join("tasks.json")).unwrap();
    assert_eq!(
        task_store.get("task-historical").unwrap().lifecycle,
        TaskLifecycle::Ready
    );
    rpc.host_action(HostAction::StopTask(StopTaskAction {
        task_id: task_id.clone(),
    }))
    .await
    .unwrap();
    assert_eq!(
        check_owner(&trace, owner).unwrap(),
        ["claude", "restored-worker", "worker"]
    );

    let resume = ResumeTaskWorkerAction {
        task_id: "task-historical".into(),
        conversation_id: "pi-recorded-session".into(),
    };
    let resumed = rpc
        .host_action(HostAction::ResumeTaskWorker(resume.clone()))
        .await
        .unwrap();
    let resumed: gitterm_core::remote::client::ResumedTaskWorker =
        serde_json::from_str(&resumed.result_json).unwrap();
    assert_eq!(resumed.task_session_id, "historical-session");
    assert!(!resumed.agent_session_id.is_empty());
    tokio::time::timeout(Duration::from_secs(10), async {
        while !std::fs::read_to_string(&trace).is_ok_and(|text| text.lines().count() >= 4) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("agent did not exec the recorded Pi conversation");
    assert_eq!(
        check_owner(&trace, owner).unwrap(),
        ["claude", "pi", "restored-worker", "worker"]
    );
    let row = std::fs::read_to_string(&trace)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|row| row["kind"] == "pi")
        .unwrap();
    let args = row["args"].as_array().unwrap();
    let session_args = if args
        .first()
        .is_some_and(|flag| flag == "--append-system-prompt")
    {
        &args[2..]
    } else {
        args
    };
    assert_eq!(
        session_args,
        [json!("--session"), json!("pi-recorded-session")]
    );

    for kind in [Kind::PushBranch, Kind::OpenDraftPr] {
        rpc.host_action(HostAction::PublishTask(PublishTaskAction {
            task_id: "task-historical".into(),
            kind: kind.into(),
            expected_worktree: historical.to_string_lossy().into_owned(),
            expected_branch: "task/historical".into(),
        }))
        .await
        .unwrap();
    }
    git(
        &bare,
        &["show-ref", "--verify", "refs/heads/task/historical"],
    );
    let published = TaskStore::load_read_only(agent.join("tasks.json")).unwrap();
    let delivery = &published.get("task-historical").unwrap().delivery;
    assert!(delivery.commit_sha.is_some());
    assert_eq!(delivery.pr_number, Some(44));
    let cleanup = CleanupTaskWorktreeAction {
        task_id: "task-historical".into(),
        expected_worktree: historical.to_string_lossy().into_owned(),
        remove_checkout: true,
    };
    assert!(rpc
        .host_action(HostAction::CleanupTaskWorktree(cleanup.clone()))
        .await
        .is_err());
    rpc.host_action(HostAction::StopTask(StopTaskAction {
        task_id: "task-historical".into(),
    }))
    .await
    .unwrap();
    std::fs::write(historical.join("unsaved"), b"test").unwrap();
    assert!(rpc
        .host_action(HostAction::CleanupTaskWorktree(cleanup.clone()))
        .await
        .is_err());
    std::fs::remove_file(historical.join("unsaved")).unwrap();
    assert!(rpc
        .host_action(HostAction::CleanupTaskWorktree(CleanupTaskWorktreeAction {
            remove_checkout: false,
            ..cleanup.clone()
        }))
        .await
        .is_err());
    assert!(historical.is_dir());
    rpc.host_action(HostAction::CleanupTaskWorktree(cleanup))
        .await
        .unwrap();
    assert!(!historical.exists());
    rpc.host_action(HostAction::ArchiveTask(ArchiveTaskAction {
        task_id: "task-historical".into(),
    }))
    .await
    .unwrap();
    let task_store = TaskStore::load_read_only(agent.join("tasks.json")).unwrap();
    assert_eq!(
        task_store.get("task-historical").unwrap().lifecycle,
        TaskLifecycle::Archived
    );
    let remote = RemoteAgentBackend::new(
        RemoteAgentClientConfig {
            remote_id: "remote-fixture".into(),
            name: "Remote fixture".into(),
            endpoint: format!("http://{rpc_addr}"),
            token_ref: remote_token.into(),
        },
        |token| Ok(token.into()),
        "remote-fixture",
    );
    assert!(remote.handshake().await.unwrap().owns_tasks);
    let before = std::fs::read(&trace).unwrap();
    for action in [
        HostAction::LaunchFromUi(LaunchFromUiAction {
            task_id: task_id.clone(),
            preset_name: Some("Fixture worker".into()),
        }),
        HostAction::ResumeTaskWorker(resume),
    ] {
        let error = remote.host_action(action).await.unwrap_err();
        assert!(
            error.to_string().contains("requires local owner token"),
            "{error}"
        );
    }
    assert_eq!(std::fs::read(&trace).unwrap(), before);
    // This is the isolated child spawned above. Let it drain the fixture stores.
    let signalled = unsafe { libc::kill(i32::try_from(owner).unwrap(), libc::SIGTERM) };
    assert_eq!(signalled, 0);
    assert!(tokio::time::timeout(Duration::from_secs(15), serve.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
}

async fn stage5_wait<T>(stage: &'static str, mut attempt: impl FnMut() -> Option<T>) -> T {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(found) = attempt() {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("stage 5 fixture timed out at {stage}"))
}

async fn stage5_handoff(worker: &Value, task_id: &str, summary: &str, status: &str) {
    use rmcp::{
        transport::streamable_http_client::StreamableHttpClientTransportConfig, ServiceExt,
    };
    let transport = rmcp::transport::StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(worker["url"].as_str().unwrap().to_owned())
            .auth_header(worker["token"].as_str().unwrap().to_owned()),
    );
    let client = ().serve(transport).await.unwrap();
    let arguments = json!({"task_id":task_id,"summary":summary,"status":status})
        .as_object()
        .unwrap()
        .clone();
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        client.call_tool(
            rmcp::model::CallToolRequestParams::new("task_update_handoff")
                .with_arguments(arguments),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!result.is_error.unwrap_or(false), "{:?}", result.content);
    client.cancel().await.unwrap();
}

#[cfg(target_os = "macos")]
struct ScratchLaunchAgent {
    service: String,
    plist: std::path::PathBuf,
}

#[cfg(target_os = "macos")]
impl ScratchLaunchAgent {
    fn install(root: &Path, command: &Command) -> Self {
        use plist::{Dictionary, Value};
        assert!(root.starts_with("/private/tmp/stage5"));
        let command = command.as_std();
        let label = format!("local.stage5-binary.{}", uuid::Uuid::new_v4().simple());
        let domain = format!("gui/{}", unsafe { libc::getuid() });
        let program = std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|value| Value::String(value.to_str().unwrap().to_owned()))
            .collect::<Vec<_>>();
        let vars = command
            .get_envs()
            .map(|(name, value)| {
                (
                    name.to_str().unwrap().to_owned(),
                    Value::String(value.unwrap().to_str().unwrap().to_owned()),
                )
            })
            .collect::<Dictionary>();
        let path = root.join("scratch.plist");
        let data = [
            ("Label", Value::String(label.clone())),
            ("ProgramArguments", Value::Array(program)),
            ("RunAtLoad", Value::Boolean(true)),
            ("KeepAlive", Value::Boolean(true)),
            ("EnvironmentVariables", Value::Dictionary(vars)),
            (
                "StandardOutPath",
                Value::String(root.join("stdout.log").to_str().unwrap().into()),
            ),
            (
                "StandardErrorPath",
                Value::String(root.join("stderr.log").to_str().unwrap().into()),
            ),
        ]
        .into_iter()
        .collect::<Dictionary>();
        plist::to_file_xml(&path, &data).unwrap();
        let service = format!("{domain}/{label}");
        let job = Self {
            service,
            plist: path,
        };
        eprintln!("stage 5 scratch job {}", job.service);
        Self::bootstrap(&domain, &job.plist);
        job
    }

    fn bootstrap(domain: &str, path: &Path) {
        let result = Self::launchctl(&["bootstrap", domain, path.to_str().unwrap()]);
        assert!(
            result.status.success(),
            "bootstrap scratch job: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    fn launchctl(args: &[&str]) -> std::process::Output {
        std::process::Command::new("/bin/launchctl")
            .args(args)
            .output()
            .unwrap()
    }

    fn pid(&self) -> Option<u32> {
        let launch = Self::launchctl(&["print", &self.service]);
        if !launch.status.success() {
            return None;
        }
        String::from_utf8_lossy(&launch.stdout)
            .lines()
            .find_map(|line| line.trim().strip_prefix("pid = ")?.parse().ok())
    }

    fn restart(&self) {
        let result = Self::launchctl(&["kickstart", "-k", &self.service]);
        assert!(
            result.status.success(),
            "kickstart scratch job: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    async fn replace_plist(&mut self) {
        let mut config: plist::Dictionary = plist::from_file(&self.plist).unwrap();
        let label = format!("local.stage5-binary.{}", uuid::Uuid::new_v4().simple());
        let domain = self.service.rsplit_once('/').unwrap().0.to_owned();
        config.insert("Label".into(), plist::Value::String(label.clone()));
        config
            .get_mut("EnvironmentVariables")
            .unwrap()
            .as_dictionary_mut()
            .unwrap()
            .insert(
                "GITTERM_STAGE5_REHEARSAL_GENERATION".into(),
                plist::Value::String("replacement".into()),
            );
        let replacement = self.plist.with_extension("replacement.plist");
        plist::to_file_xml(&replacement, &config).unwrap();
        assert!(Self::launchctl(&["bootout", &self.service])
            .status
            .success());
        stage5_wait("old scratch launchd job removed", || {
            (!Self::launchctl(&["print", &self.service]).status.success()).then_some(())
        })
        .await;
        self.plist = replacement;
        self.service = format!("{domain}/{label}");
        Self::bootstrap(&domain, &self.plist);
        eprintln!(
            "stage 5 replaced the scratch launchd plist with {}",
            self.service
        );
    }
}

#[cfg(target_os = "macos")]
impl Drop for ScratchLaunchAgent {
    fn drop(&mut self) {
        let _ = Self::launchctl(&["bootout", &self.service]);
        if Self::launchctl(&["print", &self.service]).status.success() {
            eprintln!("unable to remove scratch launchd job {}", self.service);
            if !std::thread::panicking() {
                panic!("scratch launchd job was not removed");
            }
        }
    }
}

struct PausedFixtureGuard(gitterm_core::tasks::LaunchIdentity);

impl PausedFixtureGuard {
    fn pause(identity: gitterm_core::tasks::LaunchIdentity) -> Self {
        gitterm_core::worker_process::verify_identity(&identity).unwrap();
        assert_eq!(
            unsafe { libc::kill(identity.pid.try_into().unwrap(), libc::SIGSTOP) },
            0
        );
        Self(identity)
    }
}

impl Drop for PausedFixtureGuard {
    fn drop(&mut self) {
        if gitterm_core::worker_process::verify_identity(&self.0).is_ok() {
            let result = unsafe { libc::kill(self.0.pid.try_into().unwrap(), libc::SIGCONT) };
            if result != 0 {
                eprintln!("could not continue the isolated guard {}", self.0.pid);
            }
        }
    }
}

enum Stage5Serve {
    Child(tokio::process::Child),
    #[cfg(target_os = "macos")]
    LaunchAgent(ScratchLaunchAgent),
}

impl Stage5Serve {
    async fn pid(&self) -> u32 {
        match self {
            Self::Child(child) => child.id().unwrap(),
            #[cfg(target_os = "macos")]
            Self::LaunchAgent(job) => stage5_wait("scratch launchd PID", || job.pid()).await,
        }
    }

    async fn shutdown(self) {
        match self {
            Self::Child(mut child) => child.kill().await.unwrap(),
            #[cfg(target_os = "macos")]
            Self::LaunchAgent(job) => drop(job),
        }
    }

    async fn restart(&mut self, command: &mut Command, _replace_plist: bool) {
        match self {
            Self::Child(child) => {
                child.kill().await.unwrap();
                *child = command.spawn().unwrap();
            }
            #[cfg(target_os = "macos")]
            Self::LaunchAgent(job) => {
                let prior = stage5_wait("first launchd PID", || job.pid()).await;
                if _replace_plist {
                    job.replace_plist().await;
                } else {
                    job.restart();
                }
                stage5_wait("replacement launchd PID", || {
                    job.pid().filter(|&pid| pid != prior)
                })
                .await;
            }
        }
    }
}

async fn verify_scratch_owner_release(
    rpc: &RemoteAgentBackend,
    address: std::net::SocketAddr,
    phone_token: &str,
    store_path: &Path,
    checkout: &Path,
) {
    let store = TaskStore::load_read_only(store_path).unwrap();
    let task = store.get("unprovable-worker").unwrap();
    let fence = task.worker_recovery_fences.first().unwrap();
    let action = ReleaseWorkerFolderAction {
        task_id: task.task_id.clone(),
        expected_worktree: checkout.to_str().unwrap().into(),
        expected_task_updated_at: task.updated_at.clone(),
        recovery_fence_json: serde_json::to_string(fence).unwrap(),
        attested_safe: true,
    };
    let phone_peer = RemoteAgentBackend::new(
        RemoteAgentClientConfig {
            remote_id: "paired-scratch".into(),
            name: "Paired scratch phone".into(),
            endpoint: format!("http://{address}"),
            token_ref: phone_token.into(),
        },
        |token| Ok(token.into()),
        "paired-scratch",
    );
    let result = phone_peer
        .host_action(HostAction::ReleaseWorkerFolder(action.clone()))
        .await;
    let phone_error = result.unwrap_err().to_string();
    assert!(
        phone_error.contains("Unauthenticated")
            || phone_error.contains("requires local owner token"),
        "{phone_error}"
    );
    let stale = ReleaseWorkerFolderAction {
        expected_task_updated_at: "stale".into(),
        ..action.clone()
    };
    let rejected = rpc
        .host_action(HostAction::ReleaseWorkerFolder(stale))
        .await
        .unwrap_err();
    assert!(
        rejected.to_string().contains("worker recovery changed"),
        "{rejected}"
    );
    let unconfirmed = ReleaseWorkerFolderAction {
        attested_safe: false,
        ..action.clone()
    };
    assert!(rpc
        .host_action(HostAction::ReleaseWorkerFolder(unconfirmed))
        .await
        .is_err());

    let released = rpc
        .host_action(HostAction::ReleaseWorkerFolder(action.clone()))
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&released.result_json).unwrap(),
        json!({"changed":true,"disposition":"owner-attested"})
    );
    let store = TaskStore::load_read_only(store_path).unwrap();
    let row = store.get("unprovable-worker").unwrap();
    assert_eq!(row.lifecycle, TaskLifecycle::Interrupted);
    assert!(row.worker_recovery_fences.is_empty());
    assert_eq!(row.worktree.path.as_deref(), Some(checkout));
    assert_eq!(row.sessions[0].task_session_id, "unprovable-session");
    assert_eq!(
        row.sessions[0].conversation.as_ref().unwrap().session_id,
        "unprovable-conversation"
    );
    assert_eq!(row.worker_folder_releases[0].fence, *fence);
    assert_eq!(
        std::fs::read_to_string(checkout.join("local-change")).unwrap(),
        "keep this diff\n"
    );
    let released = rpc
        .host_action(HostAction::ReleaseWorkerFolder(action))
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&released.result_json).unwrap()["changed"],
        false
    );
    let reopened = TaskStore::load_read_only(store_path).unwrap();
    assert_eq!(reopened.get("unprovable-worker"), Some(row));
}

async fn verify_killed_guard_folder_release(
    rpc: &RemoteAgentBackend,
    store_path: &Path,
    checkout: &Path,
    guard: &gitterm_core::tasks::LaunchIdentity,
    trace: &Value,
) {
    use gitterm_core::tasks::WorkerRecoveryReason::CheckoutInUse;
    use gitterm_core::worker_process::{
        capture_identity, recorded_launch_matches, verify_identity,
    };

    let mut occupant = checkout_occupant(checkout);
    let pid = occupant.id().unwrap();
    let workers = ["provider", "child"]
        .map(|key| capture_identity(trace[key].as_u64().unwrap() as u32).unwrap());
    verify_identity(guard).unwrap();
    assert_eq!(unsafe { libc::kill(guard.pid as i32, libc::SIGKILL) }, 0);

    let action_with_reason = |expected| {
        let store = TaskStore::load_read_only(store_path).ok()?;
        let task = store.get("standalone-worker")?;
        let fence = task
            .worker_recovery_fences
            .iter()
            .find(|fence| fence.reason == expected)?;
        Some(ReleaseWorkerFolderAction {
            task_id: task.task_id.clone(),
            expected_worktree: checkout.to_str().unwrap().into(),
            expected_task_updated_at: task.updated_at.clone(),
            recovery_fence_json: serde_json::to_string(fence).unwrap(),
            attested_safe: true,
        })
    };
    let birth = capture_identity(pid).unwrap().birth.parse().unwrap();
    let with_occupant = stage5_wait("killed guard fenced with named checkout occupant", || {
        action_with_reason(CheckoutInUse {
            pid,
            command: "sleep".into(),
            birth: Some(birth),
        })
    })
    .await;
    for worker in workers {
        assert_ne!(recorded_launch_matches(&worker), Ok(Some(true)));
    }
    let unconfirmed = ReleaseWorkerFolderAction {
        attested_safe: false,
        ..with_occupant.clone()
    };
    assert!(rpc
        .host_action(HostAction::ReleaseWorkerFolder(unconfirmed))
        .await
        .is_err());
    let mut replacement = checkout_occupant(checkout);
    let replacement_pid = replacement.id().unwrap();
    let replacement_birth = capture_identity(replacement_pid)
        .unwrap()
        .birth
        .parse()
        .unwrap();
    occupant.kill().await.unwrap();
    let stale = rpc
        .host_action(HostAction::ReleaseWorkerFolder(with_occupant))
        .await
        .unwrap_err();
    assert!(
        stale.to_string().contains("worker recovery changed"),
        "{stale}"
    );
    let with_replacement = action_with_reason(CheckoutInUse {
        pid: replacement_pid,
        command: "sleep".into(),
        birth: Some(replacement_birth),
    })
    .expect("Release folder immediately published the replacement occupant");
    let released = rpc
        .host_action(HostAction::ReleaseWorkerFolder(with_replacement))
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&released.result_json).unwrap()["changed"],
        true
    );
    let store = TaskStore::load_read_only(store_path).unwrap();
    let task = store.get("standalone-worker").unwrap();
    assert!(task.worker_recovery_fences.is_empty());
    assert!(matches!(task.worker_folder_releases[0].fence.reason,
        CheckoutInUse { pid: recorded, .. } if recorded == replacement_pid));
    assert!(replacement.try_wait().unwrap().is_none());
    replacement.kill().await.unwrap();
}

fn checkout_occupant(checkout: &Path) -> tokio::process::Child {
    let mut command = Command::new("/bin/sleep");
    command
        .arg("90")
        .current_dir(checkout)
        .env_remove("GITTERM_V6_WORKER_ATTEMPT")
        .kill_on_drop(true);
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn().unwrap()
}

#[tokio::test]
async fn guarded_worker_recovers_and_resumes_after_hard_kill() {
    run_worker_restart_fixture(false, false).await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "manual scratch LaunchAgent rehearsal"]
async fn guarded_worker_recovers_and_resumes_after_launchd_kickstart() {
    run_worker_restart_fixture(true, false).await;
}

#[tokio::test]
async fn guarded_worker_drains_at_a_real_deadline() {
    run_worker_restart_fixture(false, true).await;
}

fn recovery_backup_count(root: &Path) -> usize {
    std::fs::read_dir(root)
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".task-store-before-worker-recovery-v1-")
        })
        .count()
}

fn receipt_count(root: &Path) -> usize {
    std::fs::read_dir(root.join("worker-exit-receipts"))
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "json")
        })
        .count()
}

async fn run_worker_restart_fixture(use_launchd: bool, deadline: bool) {
    let scratch = if use_launchd {
        tempfile::Builder::new()
            .prefix("launchd-binary-")
            .tempdir_in("/private/tmp/stage5")
            .unwrap()
    } else {
        tempfile::tempdir().unwrap()
    };
    let root = &scratch.path().canonicalize().unwrap();
    let desktop = root.join("desktop");
    let home = root.join("home");
    let agent = root.join("agent");
    let repo = root.join("repo");
    let checkout = root.join("checkout");
    let reported_checkout = root.join("reported");
    let standalone_checkout = root.join("standalone");
    let release_checkout = root.join("unprovable");
    for path in [&desktop, &home, &agent, &repo] {
        std::fs::create_dir(path).unwrap();
    }
    git(&repo, &["init", "-q", "-b", "main"]);
    git(
        &repo,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "fixture",
        ],
    );
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "task/restart",
            checkout.to_str().unwrap(),
            "main",
        ],
    );
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "task/reported",
            reported_checkout.to_str().unwrap(),
            "main",
        ],
    );
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "task/standalone",
            standalone_checkout.to_str().unwrap(),
            "main",
        ],
    );
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "task/unprovable",
            release_checkout.to_str().unwrap(),
            "main",
        ],
    );
    std::fs::write(release_checkout.join("local-change"), "keep this diff\n").unwrap();
    let head = std::process::Command::new("/usr/bin/git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(head.status.success());
    let parent = uuid::Uuid::new_v4().to_string();
    let task_id = "restart-worker";
    let now = "2026-12-14T00:00:00Z";
    let mut task = TaskRecord::new_draft(
        NewTaskRecord {
            task_id: task_id.into(),
            title: "Restart worker".into(),
            objective: "Report back after explicit resume".into(),
            workspace: WorkspaceIdentity {
                name: "Fixture".into(),
                location: WorkspaceLocationIdentity::Local {
                    directory: repo.clone(),
                },
            },
            repository: RepositoryIdentity {
                common_dir: repo.join(".git"),
                remote_url: None,
            },
            issue: None,
            base: GitBase {
                reference: "main".into(),
                commit: std::str::from_utf8(&head.stdout).unwrap().trim().into(),
            },
            branch: "task/restart".into(),
            executor: ExecutorTarget::Local,
            harness: Some(HarnessSelection {
                kind: HarnessKind::TerminalPreset {
                    preset_name: "Fixture Claude".into(),
                },
                model: None,
            }),
            stopping_boundary: StoppingBoundary::ImplementUntilTestsPass,
        },
        now,
    );
    task.lifecycle = TaskLifecycle::Ready;
    task.worktree.path = Some(checkout.clone());
    task.worktree.state = TaskWorktreeState::Ready;
    let delegation = Delegation::new_requested(
        NewDelegation {
            kind: DelegationKind::Implement,
            parent: DelegationParent {
                session_uid: parent.clone(),
                chat_session_id: Some("stage5-parent".into()),
                workspace: "Fixture".into(),
                cwd: repo.clone(),
            },
            child: DelegationChild::TaskSession {
                task_id: task_id.into(),
                task_session_id: None,
                conversation: None,
                preset_name: Some("Fixture Claude".into()),
                model: None,
                role: None,
            },
            brief: "Recover a worker".into(),
            target: None,
            previous: None,
            options: gitterm_core::tasks::DelegationRunOptions {
                time_limit_minutes: deadline.then_some(1),
                effort: Some(gitterm_core::workers::ReasoningEffort::Low),
                ..Default::default()
            },
        },
        now,
    );
    let first_round = delegation.delegation_id.clone();
    let mut reported = task.clone();
    reported.task_id = "reported-worker".into();
    reported.title = "Reporter".into();
    reported.branch = "task/reported".into();
    reported.worktree.path = Some(reported_checkout);
    let mut standalone = task.clone();
    standalone.task_id = "standalone-worker".into();
    standalone.title = "Standalone".into();
    standalone.branch = "task/standalone".into();
    standalone.worktree.path = Some(standalone_checkout.clone());
    let mut unprovable = task.clone();
    unprovable.task_id = "unprovable-worker".into();
    unprovable.title = "Unprovable legacy worker".into();
    unprovable.branch = "task/unprovable".into();
    unprovable.worktree.path = Some(release_checkout.clone());
    unprovable.sessions.push(
        serde_json::from_value(json!({
            "task_session_id":"unprovable-session","label":"Legacy Claude",
            "created_at":now,"updated_at":now,
            "conversation":{"backend":"claude","session_id":"unprovable-conversation"}
        }))
        .unwrap(),
    );
    let mut report_delegation = delegation.clone();
    report_delegation.delegation_id = uuid::Uuid::new_v4().to_string();
    if let DelegationChild::TaskSession { task_id, .. } = &mut report_delegation.child {
        *task_id = reported.task_id.clone();
    }
    report_delegation.options.time_limit_minutes = None;
    let report_round = report_delegation.delegation_id.clone();
    let mut store = TaskStore::load(desktop.join("tasks.json")).unwrap();
    store.insert(task).unwrap();
    store
        .record_lifecycle_signal(task_id, TaskLifecycle::Queued, None, now)
        .unwrap();
    store.insert_delegation(delegation).unwrap();
    store.insert(reported).unwrap();
    store
        .record_lifecycle_signal("reported-worker", TaskLifecycle::Queued, None, now)
        .unwrap();
    store.insert_delegation(report_delegation).unwrap();
    store.insert(standalone).unwrap();
    store
        .record_lifecycle_signal("standalone-worker", TaskLifecycle::Queued, None, now)
        .unwrap();
    store.insert(unprovable).unwrap();
    store
        .record_lifecycle_signal("unprovable-worker", TaskLifecycle::Running, None, now)
        .unwrap();
    grant_executable(
        &root.join("claude"),
        include_str!("fixtures/stage5/claude.py"),
    );
    let preset_bin = root.join("preset-bin");
    std::fs::create_dir(&preset_bin).unwrap();
    let preset = preset_bin.join("claude");
    grant_executable(&preset, include_str!("fixtures/stage5/claude.py"));
    std::fs::write(
        home.join(".bash_profile"),
        "export PATH=\"$HOME/..:$PATH\"\n",
    )
    .unwrap();
    let fast_orphan = cfg!(target_os = "macos") && !use_launchd && !deadline;
    let worker_env = if fast_orphan {
        json!({"CLAUDE_CODE_SHELL":"/bin/zsh"})
    } else {
        json!({})
    };
    std::fs::write(desktop.join("workspaces.json"), json!({"active_workspace":0,"workspaces":[{
        "name":"Fixture","abbrev":"F","dir":repo,"repos":[repo],"color":"blue","guidelines_off":true,
        "env_overrides":worker_env,
        "tabs":[{"dir":repo,"tab_kind":"agent","agent_local":true,"chat_session_id":"stage5-parent",
                 "session_uid":parent,"agent_config":{"backend":"claude","model":"opus","permission_mode":"auto"}}]
    }]}).to_string()).unwrap();
    std::fs::write(
        desktop.join("settings.json"),
        json!({
            "max_concurrent_local_tasks":3,
            "agent_presets":[{"name":"Fixture Claude","command":format!("{} --model haiku --allowedTools=Read", preset.display())}],
        })
        .to_string(),
    )
    .unwrap();
    let phone = {
        let registry = PhoneRegistry::load(&desktop).unwrap();
        let code = registry
            .create_pairing("Scratch", PhoneScope::Act)
            .unwrap()
            .code;
        registry.redeem(&code).unwrap()
    };
    let ports = [
        reserve_port(),
        reserve_port(),
        reserve_port(),
        reserve_port(),
    ];
    let [rpc_addr, phone_addr, task_mcp, browser_mcp] =
        ports.each_ref().map(|port| port.local_addr().unwrap());
    std::fs::write(
        agent.join("config.json"),
        json!({
            "phone_addr":phone_addr.to_string(),
            "task_mcp_bind_addr":task_mcp.to_string(),
            "browser_mcp_bind_addr":browser_mcp.to_string(),
        })
        .to_string(),
    )
    .unwrap();
    gitterm::agentd::local_host::own_token(&agent).unwrap();
    let rpc = RemoteAgentBackend::new(
        RemoteAgentClientConfig {
            remote_id: "stage5".into(),
            name: "Stage 5 scratch".into(),
            endpoint: format!("http://{rpc_addr}"),
            token_ref: agent.join("token").to_string_lossy().into_owned(),
        },
        |path| {
            std::fs::read_to_string(path).map_err(|e| RemoteAgentClientError::new(e.to_string()))
        },
        "stage5",
    );
    let path = std::env::join_paths([root, Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_gitterm-v6-agent"));
    command
        .args([
            "serve",
            "--name",
            "Stage 5 scratch",
            "--addr",
            &ports[0].local_addr().unwrap().to_string(),
            "--token",
            "stage5-remote-token",
        ])
        .env_clear()
        .env("HOME", &home)
        .env("TMPDIR", root)
        .env("PATH", path)
        .env("SHELL", "/bin/bash")
        .env("GITTERM_V6_CONFIG_DIR", &desktop)
        .env("GITTERM_V6_AGENT_CONFIG_DIR", &agent)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    // The agent owns the workspace catalog on macOS; activate it from the
    // fixture's workspaces.json before the first serve.
    #[cfg(target_os = "macos")]
    {
        use gitterm::agentd::workspace_catalog::import::{activate, ImportPaths};
        let root = root.canonicalize().unwrap();
        activate(
            &ImportPaths {
                source: desktop.canonicalize().unwrap(),
                agent: agent.canonicalize().unwrap(),
                legacy_live_record: root.join("fixture-live-record.json"),
                backups: root.join("fixture-backups"),
            },
            &Default::default(),
            |_, _, _, _| std::ops::ControlFlow::Continue(()),
        )
        .unwrap();
    }
    if fast_orphan {
        std::fs::write(root.join("fast-orphan"), []).unwrap();
    }
    drop(ports);
    let store_path = agent.join("tasks.json");
    let read = || TaskStore::load_read_only(&store_path).ok();
    let trace = |file: &str| {
        std::fs::read(root.join(file))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    };
    let open_parent = || {
        let client = hyper::Client::new();
        let token = phone.token.clone();
        async move {
            let address = format!("http://{phone_addr}/api/chats/stage5-parent/continue");
            tokio::time::timeout(Duration::from_secs(12), async move {
                loop {
                    let request = hyper::Request::post(&address)
                        .header("authorization", format!("Bearer {token}"))
                        .header("x-gitterm-phone-capabilities", "chat_continue_v1")
                        .header("connection", "close")
                        .body(hyper::Body::from(r#"{"target":"session"}"#))
                        .unwrap();
                    match client.request(request).await {
                        Ok(response) if response.status().is_success() => return,
                        Ok(response)
                            if response.status() == hyper::StatusCode::SERVICE_UNAVAILABLE => {}
                        Err(error)
                            if error.is_connect()
                                || error.is_closed()
                                || error.is_incomplete_message() => {}
                        other => panic!("open scratch parent: {other:?}"),
                    }
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
            })
            .await
            .unwrap();
        }
    };
    let mut serve = {
        #[cfg(target_os = "macos")]
        if use_launchd {
            Stage5Serve::LaunchAgent(ScratchLaunchAgent::install(root, &command))
        } else {
            Stage5Serve::Child(command.spawn().unwrap())
        }
        #[cfg(not(target_os = "macos"))]
        Stage5Serve::Child(command.spawn().unwrap())
    };
    let first_pid = serve.pid().await;
    let paused_original = if fast_orphan {
        let identity = stage5_wait("original guard ready for the detached writer", || {
            root.join("detach-ready").is_file().then_some(())?;
            read()?
                .get(task_id)?
                .sessions
                .last()?
                .launch_identity
                .clone()
        })
        .await;
        let paused = PausedFixtureGuard::pause(identity.clone());
        stage5_wait(
            "original guard suspended before detaching the writer",
            || {
                let status = std::process::Command::new("/bin/ps")
                    .args(["-o", "state=", "-p", &identity.pid.to_string()])
                    .output()
                    .ok()?;
                String::from_utf8_lossy(&status.stdout)
                    .trim_start()
                    .starts_with('T')
                    .then_some(())
            },
        )
        .await;
        std::fs::write(root.join("detach-writer"), []).unwrap();
        Some(paused)
    } else {
        None
    };
    let original = stage5_wait("worker and descendant launched", || trace("launch.json")).await;
    let reporter = stage5_wait("delegated reporter launched", || {
        trace("reported-launch.json")
    })
    .await;
    let standalone = stage5_wait("standalone reporter launched", || {
        trace("standalone-launch.json")
    })
    .await;
    let conversation = original["conversation"].as_str().unwrap().to_string();
    let staged_project = home.join(".claude/projects/stage5");
    std::fs::create_dir_all(&staged_project).unwrap();
    std::fs::write(
        staged_project.join(format!("{conversation}.jsonl")),
        json!({
            "type":"user","sessionId":conversation,"cwd":checkout,
            "timestamp":now,"message":{"role":"user","content":"Fixture objective"}
        })
        .to_string()
            + "\n",
    )
    .unwrap();
    let descendant = original["child"].as_i64().unwrap() as i32;
    let descendant_birth =
        gitterm_core::worker_process::capture_identity(descendant as u32).unwrap();
    struct WriterCleanup(gitterm_core::tasks::LaunchIdentity);
    impl Drop for WriterCleanup {
        fn drop(&mut self) {
            use gitterm_core::worker_process::recorded_launch_matches;
            if recorded_launch_matches(&self.0) == Ok(Some(true)) {
                unsafe { libc::kill(self.0.pid as i32, libc::SIGKILL) };
            }
        }
    }
    let _writer_cleanup = WriterCleanup(descendant_birth.clone());
    let original_session = read()
        .unwrap()
        .get(task_id)
        .unwrap()
        .sessions
        .last()
        .unwrap()
        .task_session_id
        .clone();
    let guard_identity = read()
        .unwrap()
        .get(task_id)
        .unwrap()
        .sessions
        .last()
        .unwrap()
        .launch_identity
        .as_ref()
        .unwrap()
        .clone();
    let guard = guard_identity.pid;
    assert_ne!(guard, first_pid);
    let descendant_group = original["group"].as_i64().unwrap() as i32;
    assert_eq!(unsafe { libc::getsid(descendant) }, descendant_group);
    assert_eq!(unsafe { libc::getpgid(descendant) }, descendant_group);
    if fast_orphan {
        assert_eq!(original["parent"], 1);
        #[cfg(target_os = "macos")]
        assert_eq!(
            gitterm_core::worker_process::macos::info(descendant as u32)
                .unwrap()
                .unwrap()
                .ppid,
            1,
        );
        assert_ne!(descendant_group, descendant);
        let tracking = std::fs::read_dir(agent.join("worker-exit-receipts"))
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|entry| std::fs::read(entry.path()).ok())
            .filter_map(|bytes| {
                serde_json::from_slice::<gitterm_core::tasks::WorkerExitReceipt>(&bytes).ok()
            })
            .find(|receipt| receipt.session_id == original_session)
            .unwrap()
            .tracking
            .unwrap();
        assert!(!tracking.groups.contains_key(&(descendant_group as u32)));
    } else {
        assert_eq!(descendant_group, descendant);
    }
    let escaped_writes = checkout.join("launch-writes.txt");
    stage5_wait(
        "escaped descendant keeps writing across a guard scan",
        || {
            let writes = std::fs::read_to_string(&escaped_writes).ok()?;
            (writes.lines().count() >= 25).then_some(())
        },
    )
    .await;
    if deadline {
        let end = tokio::time::Instant::now() + Duration::from_secs(75);
        tokio::time::timeout_at(end, async {
            loop {
                let store = read().unwrap();
                let task = store.get(task_id).unwrap();
                if task.sessions[0].worker.as_ref().unwrap().exit.is_some() {
                    assert_eq!(
                        task.sessions[0].worker.as_ref().unwrap().exit,
                        Some(gitterm_core::tasks::WorkerExitDisposition::TimedOut)
                    );
                    assert!(store
                        .delegation(&first_round)
                        .unwrap()
                        .time_limit_reached_at
                        .is_some());
                    assert_eq!(task.lifecycle, TaskLifecycle::Stopped);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("real guarded time limit");
        stage5_wait("deadline drained the descendant", || {
            (gitterm_core::worker_process::recorded_group_is_live(descendant as u32) == Ok(false))
                .then_some(())
        })
        .await;
        // Let the remaining scratch guards drain before discarding the fixture.
        stage5_handoff(
            &reporter,
            "reported-worker",
            "Deadline fixture completed",
            "done",
        )
        .await;
        stage5_handoff(
            &standalone,
            "standalone-worker",
            "Deadline fixture completed",
            "done",
        )
        .await;
        stage5_wait("deadline fixture workers drained", || {
            let store = read()?;
            ["reported-worker", "standalone-worker"]
                .iter()
                .all(|id| {
                    store.get(id).unwrap().sessions[0]
                        .worker
                        .as_ref()
                        .unwrap()
                        .exit
                        .is_some()
                })
                .then_some(())
        })
        .await;
        serve.shutdown().await;
        return;
    }

    let standalone_identity = read().unwrap().get("standalone-worker").unwrap().sessions[0]
        .launch_identity
        .clone()
        .unwrap();
    let standalone_id = read().unwrap().get("standalone-worker").unwrap().sessions[0]
        .task_session_id
        .clone();
    let paused_stop =
        (!use_launchd).then(|| PausedFixtureGuard::pause(standalone_identity.clone()));
    let reports = async {
        // Give the Close request time to reach the executor before reporting.
        if paused_stop.is_some() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        tokio::time::timeout(Duration::from_secs(4), async {
            tokio::join!(
                stage5_handoff(
                    &reporter,
                    "reported-worker",
                    "Done before Stage 5 crash",
                    "done"
                ),
                stage5_handoff(
                    &standalone,
                    "standalone-worker",
                    "Blocked before Stage 5 crash",
                    "blocked"
                ),
            );
            let get = TaskControlOperation::Get(gitterm_core::task_mcp::GetTaskRequest {
                task_id: "standalone-worker".into(),
            });
            rpc.task_control(TaskControlRequest {
                caller: Some(standalone_id.clone()),
                operation_json: serde_json::to_string(&get).unwrap(),
            })
            .await
            .unwrap();
        })
        .await
        .expect("reports and task control must complete while a guard is paused");
    };
    if paused_stop.is_some() {
        let close = rpc.host_action(HostAction::CloseWorker(CloseWorkerAction {
            task_id: "standalone-worker".into(),
            task_session_id: standalone_id.clone(),
        }));
        let (result, ()) = tokio::join!(close, reports);
        let error = result.unwrap_err().to_string();
        assert!(error.contains("did not shut down"), "{error}");
    } else {
        reports.await;
    }
    if fast_orphan {
        verify_killed_guard_folder_release(
            &rpc,
            &store_path,
            &standalone_checkout,
            &standalone_identity,
            &standalone,
        )
        .await;
    }
    drop(paused_stop);
    let durable = read().unwrap();
    assert_eq!(
        durable.delegation(&report_round).unwrap().status,
        DelegationStatus::Completed
    );
    let blocked_session = durable
        .get("standalone-worker")
        .unwrap()
        .sessions
        .last()
        .unwrap()
        .task_session_id
        .clone();
    assert_eq!(
        durable
            .worker_session_report("standalone-worker", &blocked_session)
            .unwrap()
            .status,
        gitterm_core::tasks::WorkerReportStatus::Blocked,
    );
    // launchd can start the replacement after the guard's grace has already
    // elapsed. Hold the recorded guard so this run must exercise a late receipt.
    let paused = use_launchd.then(|| PausedFixtureGuard::pause(guard_identity.clone()));
    // The persisted launch must win even if the named preset is edited later.
    std::fs::write(
        desktop.join("settings.json"),
        json!({"agent_presets":[{"name":"Fixture Claude","command":"claude --model opus --effort medium"}]}).to_string(),
    )
    .unwrap();
    let restarted_at = std::time::Instant::now();
    if let Stage5Serve::Child(child) = &mut serve {
        child.kill().await.unwrap();
        if let Some(paused) = paused_original {
            assert_eq!(unsafe { libc::kill(guard as i32, libc::SIGKILL) }, 0);
            stage5_wait("isolated guard died after SIGKILL", || {
                use gitterm_core::worker_process::recorded_launch_matches;
                (recorded_launch_matches(&guard_identity) == Ok(None)).then_some(())
            })
            .await;
            drop(paused);
        }
        let receipt = stage5_wait("guard published while serve was down", || {
            std::fs::read_dir(agent.join("worker-exit-receipts"))
                .ok()?
                .filter_map(Result::ok)
                .filter_map(|item| {
                    let path = item.path();
                    let bytes = std::fs::read(&path).ok()?;
                    let receipt =
                        serde_json::from_slice::<gitterm_core::tasks::WorkerExitReceipt>(&bytes)
                            .ok()?;
                    Some((path, receipt))
                })
                .find(|(_, receipt)| {
                    receipt.session_id == original_session
                        && (fast_orphan || receipt.code.is_some())
                })
        })
        .await;
        let (path, mut receipt) = receipt;
        if fast_orphan {
            assert!(receipt.code.is_none());
            let groups = &mut receipt.tracking.as_mut().unwrap().groups;
            assert!(!groups.contains_key(&(descendant_group as u32)));
            // Reproduce the rehearsal receipt, where even the provider's group
            // had not been recorded. The orphan was never in the real receipt.
            groups.clear();
            receipt.code = Some(137);
            receipt.tracking_failed = true;
            receipt.checkout_busy = true;
            std::fs::write(path, serde_json::to_vec(&receipt).unwrap()).unwrap();
            assert_eq!(
                gitterm_core::worker_process::recorded_launch_matches(&descendant_birth),
                Ok(Some(true)),
            );
        } else {
            assert!(receipt.tracking.unwrap().groups.is_empty());
        }
        let response = hyper::Client::new()
            .request(
                hyper::Request::post(original["url"].as_str().unwrap())
                    .header(
                        "authorization",
                        format!("Bearer {}", original["token"].as_str().unwrap()),
                    )
                    .header("content-type", "application/json")
                    .body(hyper::Body::from(
                        json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                        "params":{"name":"task_update_handoff","arguments":{
                            "task_id":task_id,"status":"done","summary":"report while serve is down"
                        }}})
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await;
        assert!(response.is_err_and(|error| error.is_connect()));
        *child = command.spawn().unwrap();
    } else {
        serve.restart(&mut command, false).await;
    }
    assert_ne!(serve.pid().await, first_pid);
    if let Some(paused) = paused {
        stage5_wait("fresh launchd agent recorded the live fence", || {
            read()?
                .get(task_id)?
                .worker_recovery_fences
                .iter()
                .any(|fence| fence.reason == gitterm_core::tasks::WorkerRecoveryReason::LiveWorker)
                .then_some(())
        })
        .await;
        eprintln!(
            "scratch launchd agent fenced the guard after {:?}",
            restarted_at.elapsed()
        );
        drop(paused);
    }
    let mut last_recovery = None;
    stage5_wait("interruption persisted and checkout unfenced", || {
        let store = read()?;
        let task = store.get(task_id)?;
        let delegation = store.delegation(&first_round)?;
        let recovery = (
            task.lifecycle,
            task.worker_recovery_fences.clone(),
            delegation.status.clone(),
        );
        if last_recovery.as_ref() != Some(&recovery) {
            eprintln!("scratch restart state: {recovery:?}");
            last_recovery = Some(recovery);
        }
        (task.lifecycle == TaskLifecycle::Interrupted
            && task.worker_recovery_fences.is_empty()
            && delegation.status == DelegationStatus::Interrupted)
            .then_some(())
    })
    .await;
    assert_ne!(
        gitterm_core::worker_process::recorded_launch_matches(&descendant_birth),
        Ok(Some(true)),
        "recovery released the checkout while the detached writer was alive",
    );
    assert_eq!(
        gitterm_core::worker_process::recorded_group_is_live(descendant_group as u32),
        Ok(false)
    );
    let drained_length = std::fs::metadata(&escaped_writes).unwrap().len();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        std::fs::metadata(&escaped_writes).unwrap().len(),
        drained_length
    );
    eprintln!(
        "scratch agent cleared the checkout after {:?}",
        restarted_at.elapsed()
    );
    // The migration commits before the replacement binds its RPC listener.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if rpc.handshake().await.is_ok_and(|hello| hello.owns_tasks) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("replacement RPC is accepting owner actions");
    verify_scratch_owner_release(&rpc, rpc_addr, &phone.token, &store_path, &release_checkout)
        .await;
    stage5_wait("original descendant group exited", || {
        let code = unsafe { libc::killpg(descendant_group, 0) };
        (code == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
            .then_some(())
    })
    .await;
    assert_eq!(recovery_backup_count(&agent), 1);
    let attested_receipts = usize::from(fast_orphan);
    stage5_wait("restart consumed the drained guard receipts", || {
        (receipt_count(&agent) == attested_receipts).then_some(())
    })
    .await;
    let recovered = read().unwrap();
    assert_eq!(
        recovered
            .delegation(&first_round)
            .unwrap()
            .result
            .as_ref()
            .unwrap()
            .handoff
            .as_ref()
            .unwrap()
            .summary,
        "Agent restarted while this worker was active",
    );
    assert_eq!(
        recovered
            .delegation(&report_round)
            .unwrap()
            .result
            .as_ref()
            .unwrap()
            .handoff
            .as_ref()
            .unwrap()
            .summary,
        "Done before Stage 5 crash",
    );
    assert_eq!(
        recovered
            .worker_session_report("standalone-worker", &blocked_session)
            .unwrap()
            .handoff
            .summary,
        "Blocked before Stage 5 crash",
    );
    open_parent().await;
    let action = gitterm_core::remote::client::ResumeTaskWorkerAction {
        task_id: task_id.into(),
        conversation_id: conversation.clone(),
    };
    let response = rpc
        .host_action(HostAction::ResumeTaskWorker(action))
        .await
        .unwrap();
    let resumed: gitterm_core::remote::client::ResumedTaskWorker =
        serde_json::from_str(&response.result_json).unwrap();
    assert_eq!(resumed.conversation_id, conversation);
    assert_ne!(resumed.task_session_id, original_session);
    let resumed_trace = stage5_wait("same provider conversation resumed", || {
        trace("resume.json")
    })
    .await;
    assert_eq!(resumed_trace["conversation"], conversation);
    assert_eq!(
        resumed_trace["executable"],
        preset.to_string_lossy().as_ref()
    );
    let argv = |trace: &Value| {
        trace["argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    for trace in [&original, &resumed_trace] {
        let args = argv(trace);
        assert!(
            args.windows(2).any(|pair| pair == ["--model", "haiku"]),
            "{args:?}"
        );
        assert!(
            args.windows(2).any(|pair| pair == ["--effort", "low"]),
            "{args:?}"
        );
        assert!(
            args.iter().any(|arg| arg == "--allowedTools=Read"),
            "{args:?}"
        );
    }
    assert_eq!(argv(&resumed_trace).last().unwrap(), "The GitTerm agent restarted while you were working. Continue the task from where you stopped and report back as before.");
    let stale = TaskControlOperation::UpdateHandoff(
        serde_json::from_value(json!({
            "task_id":task_id,"summary":"stale session must not report again","status":"done"
        }))
        .unwrap(),
    );
    assert!(rpc
        .task_control(TaskControlRequest {
            caller: Some(original_session),
            operation_json: serde_json::to_string(&stale).unwrap(),
        })
        .await
        .is_err());
    let mut occupant = fast_orphan.then(|| checkout_occupant(&checkout));
    stage5_handoff(
        &resumed_trace,
        task_id,
        "Done after Stage 5 restart",
        "done",
    )
    .await;
    stage5_wait("parent received both dispositions once", || {
        let store = read()?;
        let task = store.get(task_id)?;
        let old = store.delegation(&first_round)?;
        let mut next = store
            .delegations()
            .iter()
            .filter(|row| row.previous.as_deref() == Some(first_round.as_str()));
        let new = next.next()?;
        assert!(next.next().is_none());
        let both_delivered =
            old.is_delivered() && new.is_delivered() && new.status == DelegationStatus::Completed;
        let drained = task.sessions.last()?.worker.as_ref()?.exit.is_some();
        (both_delivered && drained && store.delegation(&report_round)?.is_delivered()).then_some(())
    })
    .await;
    if let Some(occupant) = &mut occupant {
        let store = read().unwrap();
        let task = store.get(task_id).unwrap();
        assert!(task.worker_recovery_fences.is_empty());
        assert!(occupant.try_wait().unwrap().is_none());
        occupant.kill().await.unwrap();
    }
    let bytes = std::fs::read(&store_path).unwrap();
    let parent_input = std::fs::read_to_string(root.join("parent-input.jsonl")).unwrap();
    assert_eq!(
        parent_input
            .matches("Agent restarted while this worker was active")
            .count(),
        1
    );
    assert_eq!(
        parent_input.matches("Done after Stage 5 restart").count(),
        1
    );
    assert_eq!(parent_input.matches("Done before Stage 5 crash").count(), 1);
    for restart in 0..2 {
        serve
            .restart(&mut command, use_launchd && restart == 1)
            .await;
        open_parent().await;
        let get_request = gitterm_core::task_mcp::GetTaskRequest {
            task_id: task_id.into(),
        };
        let operation_json =
            serde_json::to_string(&TaskControlOperation::Get(get_request)).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if rpc
                    .task_control(TaskControlRequest {
                        caller: Some(parent.clone()),
                        operation_json: operation_json.clone(),
                    })
                    .await
                    .is_ok()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(recovery_backup_count(&agent), 1);
        assert_eq!(receipt_count(&agent), attested_receipts);
        assert_eq!(std::fs::read(&store_path).unwrap(), bytes);
        assert_eq!(
            std::fs::read_to_string(root.join("parent-input.jsonl")).unwrap(),
            parent_input
        );
    }
    serve.shutdown().await;
}
