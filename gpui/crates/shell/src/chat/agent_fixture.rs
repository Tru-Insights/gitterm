//! Starts the matching test agent against disposable desktop and provider state.
use crate::remote_client::{AgentClient, RemoteClient};
use gitterm_core::remote::{
    catalog::OWNER_TOKEN_FILE,
    config::{RemoteAgentAuthConfig, RemoteAgentConfig},
};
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
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = socket.local_addr().unwrap();
        drop(socket);
        fs::write(
            service.join("config.json"),
            serde_json::json!({"bind_addr": address.to_string()}).to_string(),
        )
        .unwrap();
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
            .args([
                "serve",
                "--addr",
                &address.to_string(),
                "--phone-addr",
                "off",
            ])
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
        let mut owner = fixture.config.clone();
        owner.auth = RemoteAgentAuthConfig::Token {
            token_ref: format!(
                "file:{}",
                fixture.state_dir.join(OWNER_TOKEN_FILE).display()
            ),
        };
        let source = desktop.canonicalize().unwrap();
        let backend = crate::remote_client::PreviewSourceHost::backend_local(owner);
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
