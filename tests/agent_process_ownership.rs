#![cfg(unix)]

use gitterm_core::{
    remote::{
        client::{
            HostAction, LaunchFromUiAction, RemoteAgentBackend, RemoteAgentClientConfig,
            RemoteAgentClientError, StopTaskAction, TaskControlRequest,
        },
        phone::phones::{PhoneRegistry, PhoneScope},
    },
    task_mcp::{CreateTaskRequest, TaskControlOperation},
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
    let root = fixture.path();
    let home = root.join("home");
    let desktop = root.join("desktop");
    let agent = root.join("agent");
    let repo = root.join("repo");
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
    let worker = root.join("worker");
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
    trace.write(json.dumps({'launch':str(uuid.uuid4()),'kind':kind,'parents':parents})+'\n')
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
    grant_executable(&root.join("gh"), "#!/bin/sh\nexit 1\n");
    let uid = uuid::Uuid::new_v4().to_string();
    std::fs::write(desktop.join("workspaces.json"), json!({"active_workspace":0,"workspaces":[{
        "name":"Fixture","abbrev":"F","dir":repo,"repos":[repo],"color":"blue","guidelines_off":true,
        "tabs":[{"dir":repo,"tab_kind":"agent","agent_local":true,"chat_session_id":"fixture-session",
            "session_uid":uid,"agent_config":{"backend":"claude","model":"opus","permission_mode":"auto"}}]
    }]}).to_string()).unwrap();
    std::fs::write(
        desktop.join("settings.json"),
        json!({"agent_presets":[{"name":"Fixture worker","command":worker}]}).to_string(),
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
    let own_token = gitterm::agentd::local_host::own_token(&agent).unwrap();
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
            &own_token,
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
        while !std::fs::read_to_string(&trace).is_ok_and(|text| text.lines().count() >= 2) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("agent did not exec both fixture providers");
    rpc.host_action(HostAction::StopTask(StopTaskAction { task_id }))
        .await
        .unwrap();
    assert_eq!(check_owner(&trace, owner).unwrap(), ["claude", "worker"]);

    for program in [&claude, &worker] {
        let name = program.file_name().unwrap().to_str().unwrap();
        let negative = root.join(format!("client-{name}.jsonl"));
        let status = Command::new(program)
            .env_clear()
            .env("HOME", &home)
            .env("FIXTURE_LAUNCH_TRACE", &negative)
            .stdin(Stdio::null())
            .status()
            .await
            .unwrap();
        assert!(status.success());
        assert!(check_owner(&negative, owner)
            .unwrap_err()
            .contains("did not descend"));
    }
    // This is the isolated child spawned above. Let it drain the fixture stores.
    let signalled = unsafe { libc::kill(i32::try_from(owner).unwrap(), libc::SIGTERM) };
    assert_eq!(signalled, 0);
    assert!(tokio::time::timeout(Duration::from_secs(15), serve.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
}
