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

pub(crate) struct AgentFixture {
    child: Child,
    pub(crate) config: RemoteAgentConfig,
    pub(crate) state_dir: PathBuf,
}

impl AgentFixture {
    pub(crate) fn start(home: &Path, desktop: &Path, temporary: &Path) -> Self {
        assert!(home.is_absolute() && home.starts_with(temporary));
        assert!(desktop.is_absolute() && desktop.starts_with(temporary));
        let service = home.join(".config/gitterm-v6-agent");
        fs::create_dir_all(&service).unwrap();
        let token_file = service.join("token");
        fs::write(&token_file, uuid::Uuid::new_v4().to_string()).unwrap();
        fs::set_permissions(&token_file, fs::Permissions::from_mode(0o600)).unwrap();
        let loopback = || TcpListener::bind("127.0.0.1:0").unwrap();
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
        // The wrapper receives EOF even if the GPUI test process aborts.
        // It only signals the service it launched for this fixture.
        let child = Command::new("/bin/sh")
            .arg("-c")
            .arg(
                r#"
agent=$1
pid_file=$2
shift 2
"$agent" "$@" </dev/null &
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
            )
            .spawn()
            .unwrap();
        let config = crate::local_agent::agent_under(home).unwrap();
        let mut fixture = Self {
            child,
            config,
            state_dir: service,
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        while let Err(error) = AgentClient.handshake(&fixture.config) {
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
        fixture
    }
}

pub(super) fn fixture_binary() -> PathBuf {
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
