use std::error::Error;
use std::net::SocketAddr;

use gitterm::agentd::config::AgentConfigFile;
use gitterm::agentd::phone_http::PhoneServerConfig;
use gitterm::agentd::server::{self, AgentServerConfig};

mod acp_worker;

#[cfg(unix)]
mod attach;
#[cfg(target_os = "macos")]
mod desktop_install;
#[cfg(unix)]
mod install;
#[cfg(target_os = "macos")]
mod update;

const DEFAULT_ADDR: &str = "127.0.0.1:8797";
const AGENT_ADDR_ENV: &str = "GITTERM_V6_AGENT_ADDR";
const AGENT_TOKEN_ENV: &str = "GITTERM_V6_AGENT_TOKEN";
#[cfg(any(unix, test))]
const AGENT_PHONE_ADDR_ENV: &str = "GITTERM_V6_AGENT_PHONE_ADDR";
const AGENT_NAME_ENV: &str = "GITTERM_V6_AGENT_NAME";
/// Overrides where the agent keeps its token, chats and paired phones (tests and smoke runs
/// that must not touch the real config dir).
const AGENT_CONFIG_DIR_ENV: &str = "GITTERM_V6_AGENT_CONFIG_DIR";

fn main() {
    #[cfg(unix)]
    gitterm_core::worker_process::handle_recorder(&std::env::args_os().skip(1).collect::<Vec<_>>());

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use gitterm::agentd::worker_guard;
        let mut args = std::env::args().skip(1);
        if args.next().as_deref() == Some(worker_guard::ENTRY) {
            match worker_guard::run(args) {
                Ok(code) => std::process::exit(code),
                Err(error) => {
                    eprintln!("[worker guard] {error}");
                    std::process::exit(1);
                }
            }
        }
    }
    agent_main();
}

#[tokio::main]
async fn agent_main() {
    if let Err(err) = run().await {
        eprintln!("gitterm-v6-agent: {err}");
        #[cfg(target_os = "macos")]
        if err.is::<update::UpdateNeedsRestart>() {
            std::process::exit(update::UPDATE_NEEDS_RESTART);
        }
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("--version") => {
            println!("{}", gitterm::agentd::config::AGENT_VERSION);
            Ok(())
        }
        #[cfg(target_os = "macos")]
        Some("--store-support") => {
            if args.next().is_some() {
                return Err("--store-support takes no arguments".into());
            }
            println!(
                "{}",
                serde_json::to_string(&gitterm::agentd::update::store_support())?
            );
            Ok(())
        }
        #[cfg(target_os = "macos")]
        Some("selfcheck") => {
            let args: Vec<_> = args.collect();
            let [root_flag, root, token_flag, token] = args.as_slice() else {
                return Err("usage: selfcheck --root <root> --token-file <token>".into());
            };
            if root_flag != "--root" || token_flag != "--token-file" {
                return Err("usage: selfcheck --root <root> --token-file <token>".into());
            }
            gitterm::agentd::update::selfcheck(
                std::path::Path::new(root),
                std::path::Path::new(token),
            )
            .await?;
            Ok(())
        }
        #[cfg(target_os = "macos")]
        Some("launchd-plist") => {
            use std::{io::Write as _, path::Path};
            let arguments: Vec<_> = args.collect();
            let [flag, root] = arguments.as_slice() else {
                return Err("usage: launchd-plist --root <absolute path>".into());
            };
            let root = Path::new(root);
            if flag != "--root" || !root.is_absolute() {
                return Err("usage: launchd-plist --root <absolute path>".into());
            }
            let home = gitterm::agentd::update::files::account_home()?;
            std::io::stdout().write_all(&install::launchd_plist(&home, root)?)?;
            Ok(())
        }
        #[cfg(target_os = "macos")]
        Some("apply-update") => {
            if args.next().is_some() {
                return Err("apply-update takes no arguments".into());
            }
            tokio::task::spawn_blocking(gitterm::agentd::update::apply_update).await??;
            Ok(())
        }
        #[cfg(target_os = "macos")]
        Some("update-guard") => {
            if args.next().is_some() {
                return Err("update-guard takes no arguments".into());
            }
            tokio::task::spawn_blocking(gitterm::agentd::update::run_guard).await??;
            Ok(())
        }
        #[cfg(target_os = "macos")]
        Some("rollback") => {
            let before_done = match args.next().as_deref() {
                None => false,
                Some("--before-done") if args.next().is_none() => true,
                _ => return Err("usage: rollback [--before-done]".into()),
            };
            gitterm::agentd::update::rollback(before_done).await?;
            Ok(())
        }
        #[cfg(target_os = "macos")]
        Some("update") => update::run(args, false).await,
        #[cfg(target_os = "macos")]
        Some("rollback-installed") => {
            let before_done = match args.next().as_deref() {
                None => false,
                Some("--before-done") if args.next().is_none() => true,
                _ => return Err("usage: rollback-installed [--before-done]".into()),
            };
            update::rollback_installed(before_done).await
        }
        #[cfg(target_os = "macos")]
        Some("install") => update::run(args, true).await,
        #[cfg(all(unix, not(target_os = "macos")))]
        Some("install") => {
            if args.next().is_some() {
                return Err("install takes no arguments".into());
            }
            install::run(
                &install::SystemLaunchctl,
                #[cfg(target_os = "macos")]
                gitterm::iced_retirement::ensure_not_running,
            )
        }
        #[cfg(target_os = "macos")]
        Some("quit-iced-for-install") => {
            use gitterm_core::config_paths::{iced_config_dir, CONFIG_DIR_ENV};

            if args.next().is_some() {
                return Err("quit-iced-for-install takes no arguments".into());
            }
            let home = std::env::var_os("HOME").ok_or("HOME is required for desktop install")?;
            let home = std::path::Path::new(&home);
            if !home.is_absolute() {
                return Err("desktop install requires an absolute HOME".into());
            }
            let source = iced_config_dir(std::env::var_os(CONFIG_DIR_ENV), home);
            gitterm::iced_retirement::quit_for_install(&source)?;
            Ok(())
        }
        #[cfg(target_os = "macos")]
        Some("retire-iced-launches") => {
            let dir = args
                .next()
                .ok_or("retire-iced-launches requires the install directory")?;
            if args.next().is_some() {
                return Err("retire-iced-launches takes one argument".into());
            }
            let home = std::env::var_os("HOME").ok_or("HOME is required for desktop install")?;
            let home = std::path::Path::new(&home);
            desktop_install::retire_if_iced_closed(
                home,
                Some(std::path::Path::new(&dir)),
                gitterm::iced_retirement::ensure_not_running,
            );
            Ok(())
        }
        #[cfg(target_os = "macos")]
        Some("catalog-activate") => activate_workspace_catalog(args).await,
        #[cfg(target_os = "macos")]
        Some("catalog-import-legacy") => import_legacy_workspace_tabs(args).await,
        #[cfg(target_os = "macos")]
        Some("state-activate") => {
            use gitterm::agentd::stage4::cli;
            let options = cli::parse(args)?;
            if options.repair {
                println!(
                    "{}",
                    cli::repair(&agent_config_dir()?, options.desktop_root.as_deref())?
                );
                return Ok(());
            }
            for receipt in cli::run(&agent_config_dir()?, options).await? {
                println!(
                    "Handoff {} {} ({}){}",
                    receipt.handoff,
                    receipt.state,
                    receipt.id,
                    if receipt.message.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", receipt.message)
                    }
                );
            }
            Ok(())
        }
        Some("recover-task-store") => {
            if args.next().as_deref() != Some("--rebind-copied-roots") || args.next().is_some() {
                return Err(
                    "Usage: gitterm-v6-agent recover-task-store --rebind-copied-roots".into(),
                );
            }
            let desktop = gitterm_core::config_paths::desktop_config_dir()?;
            let agent = agent_config_dir()?;
            gitterm::agentd::recover_task_store(desktop, &agent)?;
            println!(
                "Rebound the active task handoff to {} and {}",
                desktop.display(),
                agent.display()
            );
            Ok(())
        }
        Some("acp-worker") => acp_worker::run(args).await,
        Some("serve") => {
            #[cfg(unix)]
            if let Err(error) =
                gitterm_core::raise_open_file_limit_to(install::AGENT_SOFT_FILE_LIMIT)
            {
                eprintln!("Raise terminal open-file limit: {error}");
            }
            let args: Vec<_> = args.collect();
            #[cfg(unix)]
            if let [mode, root] = args.as_slice() {
                if mode == "--preview-tasks" {
                    return server::serve_preview_tasks(std::path::Path::new(root)).await;
                }
            }
            #[cfg(unix)]
            if let [mode, root, cwd, uid] = args.as_slice() {
                if mode == "--preview-claude" {
                    let result = server::serve_claude_preview(
                        std::path::Path::new(root),
                        std::path::Path::new(cwd),
                        uid,
                    )
                    .await;
                    if let Err(error) = &result {
                        use gitterm_core::remote::preview_chat::PreviewStartup;
                        use std::io::Write as _;
                        let response = PreviewStartup::Failed {
                            error: error.to_string(),
                        };
                        let mut stdout = std::io::stdout().lock();
                        if serde_json::to_writer(&mut stdout, &response).is_ok() {
                            let _ = stdout.write_all(b"\n");
                        }
                    }
                    return result;
                }
            }
            let config = parse_serve_config(args)?;
            eprintln!(
                "gitterm-v6-agent serving {} as {}",
                config.bind_addr, config.agent_name
            );
            server::serve(config).await
        }
        #[cfg(unix)]
        Some("attach") => attach::run(args).await,
        #[cfg(unix)]
        Some("sessions") => attach::list(args).await,
        #[cfg(unix)]
        Some("start") => attach::start(args).await,
        #[cfg(unix)]
        Some("stop") => attach::stop(args).await,
        Some("--help") | Some("-h") | None => {
            print_usage();
            Ok(())
        }
        Some(command) => Err(format!("unknown command: {command}").into()),
    }
}

#[cfg(target_os = "macos")]
async fn activate_workspace_catalog(
    mut args: impl Iterator<Item = String>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut accept_iced = false;
    let mut accept_gpui = false;
    let mut replaces = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--accept-last-saved-iced" => accept_iced = true,
            "--accept-last-saved-gpui" => accept_gpui = true,
            "--replace-catalog" => replaces = Some(next_arg(&mut args, "--replace-catalog")?),
            _ => return Err(format!("unknown catalog activation option: {arg}").into()),
        }
    }
    let source = gitterm_core::config_paths::desktop_config_dir()?;
    let source = source.to_str().ok_or("desktop state path must be UTF-8")?;
    let backend = catalog_backend()?;
    let receipt = backend
        .activate_catalog(source.into(), accept_iced, accept_gpui, replaces)
        .await?;
    println!(
        "Activated catalog {} at revision {}",
        receipt.catalog_id, receipt.revision
    );
    Ok(())
}

#[cfg(target_os = "macos")]
async fn import_legacy_workspace_tabs(
    mut args: impl Iterator<Item = String>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    use gitterm_core::remote::catalog::Mutation;
    use serde::Deserialize;
    use serde_json::{Map, Value};

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct LegacyTabs {
        import_id: String,
        #[serde(default)]
        settings: Map<String, Value>,
        #[serde(default)]
        tabs: Vec<Value>,
        #[serde(default)]
        bottom_terminals: Vec<Value>,
    }

    let workspace_uid = next_arg(&mut args, "catalog-import-legacy WORKSPACE_UID")?;
    let file = next_arg(&mut args, "catalog-import-legacy WORKSPACE_UID FILE")?;
    if args.next().is_some() {
        return Err("catalog-import-legacy takes a workspace UID and one staged JSON file".into());
    }
    let import: LegacyTabs = serde_json::from_reader(std::io::BufReader::new(std::fs::File::open(
        &file,
    )?))
    .map_err(|error| {
        format!(
            "parse legacy tab import {file} at line {}, column {}",
            error.line(),
            error.column()
        )
    })?;
    let backend = catalog_backend()?;
    let snapshot = backend.catalog_snapshot().await?;
    let import_id = uuid::Uuid::parse_str(&import.import_id)
        .map_err(|_| "legacy tab import requires an import_id UUID")?
        .to_string();
    let receipt = backend
        .mutate_catalog(
            snapshot.catalog_id,
            snapshot.revision,
            import_id.clone(),
            &Mutation::ImportLegacyTabs {
                workspace_uid,
                import_id,
                settings: import.settings,
                tabs: import.tabs,
                bottom_terminals: import.bottom_terminals,
            },
        )
        .await?;
    println!(
        "Imported tabs into workspace {} at revision {}",
        receipt.workspace_uid, receipt.revision
    );
    Ok(())
}

#[cfg(target_os = "macos")]
fn catalog_backend(
) -> Result<gitterm_core::remote::client::RemoteAgentBackend, Box<dyn Error + Send + Sync>> {
    use gitterm_core::remote::{
        catalog::OWNER_TOKEN_FILE,
        client::{RemoteAgentBackend, RemoteAgentClientConfig},
        task_host_link::local_address,
        token::resolve_token_ref,
    };

    let root = agent_config_dir()?;
    let bind_addr = std::env::var(AGENT_ADDR_ENV)
        .ok()
        .or(AgentConfigFile::load_from_path(&root.join("config.json"))?
            .and_then(|file| file.bind_addr))
        .unwrap_or_else(|| DEFAULT_ADDR.into())
        .parse()?;
    let backend = RemoteAgentBackend::new(
        RemoteAgentClientConfig {
            remote_id: "local".into(),
            name: "Local agent".into(),
            endpoint: format!("http://{}", local_address(bind_addr)),
            token_ref: format!("file:{}", root.join(OWNER_TOKEN_FILE).display()),
        },
        resolve_token_ref,
        gitterm::agentd::config::AGENT_VERSION,
    );
    Ok(backend)
}

fn parse_serve_config(
    args: impl IntoIterator<Item = String>,
) -> Result<AgentServerConfig, Box<dyn Error + Send + Sync>> {
    let storage = agent_config_dir()?;
    let file_config =
        AgentConfigFile::load_from_path(&storage.join("config.json"))?.unwrap_or_default();
    let mut bind_addr = std::env::var(AGENT_ADDR_ENV)
        .ok()
        .or(file_config.bind_addr)
        .unwrap_or_else(|| DEFAULT_ADDR.into());
    let mut auth_token = std::env::var(AGENT_TOKEN_ENV).ok();
    let mut agent_name = std::env::var(AGENT_NAME_ENV)
        .ok()
        .or(file_config.agent_name)
        .unwrap_or_else(hostname_fallback);

    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--addr" => {
                bind_addr = next_arg(&mut args, "--addr")?;
            }
            "--token" => {
                auth_token = Some(next_arg(&mut args, "--token")?);
            }
            "--name" => {
                agent_name = next_arg(&mut args, "--name")?;
            }
            "--help" | "-h" => {
                print_usage();
                std::process::exit(0);
            }
            other => return Err(format!("unknown serve option: {other}").into()),
        }
    }

    let auth_token = match auth_token {
        Some(token) => token,
        None => std::fs::read_to_string(storage.join("token"))
            .map_err(|error| {
                format!(
                    "read agent token {}: {error}",
                    storage.join("token").display()
                )
            })?
            .trim()
            .to_string(),
    };
    if auth_token.is_empty() {
        return Err("agent token is empty".into());
    }

    let bind_addr = bind_addr.parse::<SocketAddr>()?;
    let phone = Some(PhoneServerConfig {
        bind_addr,
        store_dir: storage.clone(),
        required: true,
        apns: file_config.apns,
        app_config_root: Some(gitterm_core::config_paths::desktop_config_dir()?.to_path_buf()),
    });

    Ok(AgentServerConfig {
        claude_chat_limits: Default::default(),
        bind_addr,
        auth_token,
        store_dir: storage,
        agent_name,
        phone,
    })
}

#[cfg(any(unix, test))]
fn phone_addr_mode(flag: Option<&str>) -> Option<&str> {
    flag.map(str::trim)
}

/// Decode legacy install arguments before the installer records their policy
/// for the agent's one-time phone migration.
#[cfg(any(unix, test))]
fn phone_bind_addr(
    agent_addr: SocketAddr,
    flag: Option<&str>,
) -> Result<Option<(SocketAddr, bool)>, Box<dyn Error + Send + Sync>> {
    match phone_addr_mode(flag) {
        None | Some("off") => Ok(None),
        // The installer recognizes the legacy desktop-policy selector.
        Some("app") => Ok(Some((agent_addr, true))),
        Some(addr) => Ok(Some((
            addr.parse::<SocketAddr>()
                .map_err(|err| format!("--phone-addr {addr:?}: {err}"))?,
            true,
        ))),
    }
}

fn agent_config_dir() -> Result<std::path::PathBuf, Box<dyn Error + Send + Sync>> {
    let storage = std::env::var(AGENT_CONFIG_DIR_ENV)
        .ok()
        .filter(|dir| !dir.trim().is_empty())
        .map(std::path::PathBuf::from)
        .or_else(AgentConfigFile::dir)
        .ok_or_else(|| {
            format!("no home directory for the agent config dir; set {AGENT_CONFIG_DIR_ENV}")
        })?;
    Ok(gitterm_core::state_lock::separate_agent_root(
        &storage,
        gitterm_core::config_paths::desktop_config_dir()?,
    )?)
}

fn next_arg(
    args: &mut impl Iterator<Item = String>,
    flag: &str,
) -> Result<String, Box<dyn Error + Send + Sync>> {
    args.next()
        .ok_or_else(|| format!("missing value for {flag}").into())
}

fn hostname_fallback() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "gitterm-v6-agent".to_string())
}

fn print_usage() {
    eprintln!(
        "Usage:
  gitterm-v6-agent acp-worker --agy PROGRAM [--model MODEL] [--effort EFFORT]
                              [--add-dir DIR]... [--brief-file FILE] [--auto-approve]
  gitterm-v6-agent install
  gitterm-v6-agent catalog-activate [--accept-last-saved-iced] [--accept-last-saved-gpui]
                                  [--replace-catalog CURRENT_CATALOG_ID]
  gitterm-v6-agent catalog-import-legacy WORKSPACE_UID FILE
  gitterm-v6-agent state-activate [--gpui-root PATH --yes]
  gitterm-v6-agent recover-task-store --rebind-copied-roots
  gitterm-v6-agent --version
  gitterm-v6-agent serve [--addr HOST:PORT] [--token TOKEN] [--name NAME]
  gitterm-v6-agent attach --endpoint URL --token-ref REF --session ID
  gitterm-v6-agent sessions --endpoint URL --token-ref REF [--workspace ID]
  gitterm-v6-agent start --endpoint URL --token-ref REF --workspace ID --cwd DIR [--kind K] --cmd CMD
  gitterm-v6-agent stop --endpoint URL --token-ref REF --session ID

Environment:
  {AGENT_ADDR_ENV}    default: {DEFAULT_ADDR}
  {AGENT_TOKEN_ENV}   overrides the private token file
  {AGENT_NAME_ENV}    default: HOSTNAME/COMPUTERNAME/gitterm-v6-agent
  {AGENT_CONFIG_DIR_ENV}  default: ~/.config/gitterm-v6-agent (token, chats and paired phones)

Phone app:
  The agent serves paired phones. Use Phone access in the desktop pairing panel
  to enable or disable its listener.

Config:
  ~/.config/gitterm-v6-agent/config.json may set bind_addr and agent_name.
  Tokens are read from the token file unless supplied by env/CLI. Local app access uses the private
  token file in the agent config dir and loopback on the same agent port."
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_default_target_is_the_agent() {
        let manifest: toml::Value = include_str!("../../../Cargo.toml").parse().unwrap();
        assert_eq!(
            manifest["package"]["default-run"].as_str(),
            Some("gitterm-v6-agent")
        );
        assert!(manifest["package"]
            .get("metadata")
            .and_then(|metadata| metadata.get("bundle"))
            .is_none());
    }

    #[tokio::test]
    async fn tru150_serve_invalid_mcp_config_child() {
        let Ok(key) = std::env::var("GITTERM_TRU150_MCP_CONFIG_KEY") else {
            return;
        };
        use gitterm::agentd::{
            protocol::v6::{git_term_agent_server::GitTermAgent, HandshakeRequest},
            server::GitTermAgentService,
        };
        let config = parse_serve_config(Vec::new()).unwrap();
        assert_eq!(config.bind_addr.to_string(), "127.0.0.1:9001");
        assert_eq!(config.agent_name, "fixture");
        assert_eq!(config.auth_token, "file-secret");
        assert!(config.phone.is_some());
        let path = config.store_dir.join("config.json");
        let before = std::fs::read(&path).unwrap();
        let desktop = gitterm_core::config_paths::desktop_config_dir().unwrap();
        let service = GitTermAgentService::new(config.agent_name)
            .with_workspace_config_root(desktop.to_path_buf())
            .with_local_host(&config.store_dir, config.auth_token)
            .unwrap()
            .with_task_host(&config.store_dir)
            .unwrap();
        let hello = service
            .handshake(tonic::Request::new(HandshakeRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert!(!hello.owns_tasks);
        assert!(hello.capabilities.iter().any(|c| c == "local_host"));
        assert!(
            hello.task_host_error.contains(&key),
            "{}",
            hello.task_host_error
        );
        assert_eq!(before, std::fs::read(path).unwrap());
        assert!(!desktop.join("tasks.json").exists());
        assert!(!config.store_dir.join(".task-host-running").exists());
        assert!(!config.store_dir.join("mcp-tokens.json").exists());
    }

    #[test]
    fn tru150_serve_defers_only_mcp_bind_validation_to_recoverable_startup() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("agent");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("token"), "file-secret\n").unwrap();
        for enabled in [false, true] {
            for key in ["task_mcp_bind_addr", "browser_mcp_bind_addr"] {
                for value in [
                    serde_json::json!(8798),
                    serde_json::json!("0.0.0.0:8798"),
                    serde_json::json!("127.0.0.1:0"),
                    serde_json::json!("unparsable"),
                ] {
                    std::fs::write(root.join("config.json"), serde_json::json!({
                        "agent_owns_tasks": enabled, key: value,
                        "bind_addr": "127.0.0.1:9001", "agent_name": "fixture", "phone_addr": "off"
                    }).to_string()).unwrap();
                    let output = std::process::Command::new(std::env::current_exe().unwrap())
                        .args([
                            "--exact",
                            "tests::tru150_serve_invalid_mcp_config_child",
                            "--nocapture",
                        ])
                        .env("GITTERM_TRU150_MCP_CONFIG_KEY", key)
                        .env("HOME", temp.path().join("home"))
                        .env(AGENT_CONFIG_DIR_ENV, &root)
                        .env(
                            gitterm_core::config_paths::CONFIG_DIR_ENV,
                            temp.path().join("desktop"),
                        )
                        .env_remove(AGENT_ADDR_ENV)
                        .env_remove(AGENT_NAME_ENV)
                        .env_remove(AGENT_TOKEN_ENV)
                        .env_remove(AGENT_PHONE_ADDR_ENV)
                        .output()
                        .unwrap();
                    assert!(
                        output.status.success(),
                        "key={key}, enabled={enabled}, value={value}\n{}\n{}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
            }
        }
        // The rest of the config keeps its existing strict deserialization.
        for key in ["bind_addr", "agent_name", "phone_addr", "apns"] {
            std::fs::write(
                root.join("config.json"),
                serde_json::json!({key:8798}).to_string(),
            )
            .unwrap();
            assert!(
                AgentConfigFile::load_from_path(&root.join("config.json")).is_err(),
                "{key}"
            );
        }
    }

    #[test]
    fn serve_config_file_child() {
        if std::env::var_os("GITTERM_SERVE_FILE_TEST").is_none() {
            return;
        }
        let config = parse_serve_config(Vec::new()).unwrap();
        assert_eq!(
            config.auth_token,
            std::env::var("GITTERM_EXPECT_TOKEN").unwrap()
        );
        assert_eq!(config.bind_addr.to_string(), "127.0.0.1:9001");
        assert_eq!(
            config.phone.as_ref().unwrap().app_config_root.as_deref(),
            Some(gitterm_core::config_paths::desktop_config_dir().unwrap())
        );
        let config = parse_serve_config(["--token", "flag-token"].map(String::from)).unwrap();
        assert_eq!(config.auth_token, "flag-token");
        assert!(config.phone.is_some());
    }

    #[test]
    fn serve_always_configures_the_agent_phone_service() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("agent");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("config.json"),
            r#"{"bind_addr":"127.0.0.1:9001","phone_addr":"off"}"#,
        )
        .unwrap();
        std::fs::write(root.join("token"), "file-secret\n").unwrap();
        for (phone, override_env) in [
            ("off", false),
            ("app", false),
            ("127.0.0.1:9003", false),
            ("127.0.0.1:9003", true),
        ] {
            std::fs::write(
                root.join("config.json"),
                serde_json::json!({"bind_addr":"127.0.0.1:9001","phone_addr":phone}).to_string(),
            )
            .unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", "tests::serve_config_file_child", "--nocapture"])
                .env("GITTERM_SERVE_FILE_TEST", "1")
                .env(
                    "GITTERM_EXPECT_TOKEN",
                    if override_env {
                        "env-secret"
                    } else {
                        "file-secret"
                    },
                )
                .env("HOME", temp.path().join("home"))
                .env(AGENT_CONFIG_DIR_ENV, &root)
                .env(
                    gitterm_core::config_paths::CONFIG_DIR_ENV,
                    temp.path().join("desktop"),
                )
                .env_remove(AGENT_ADDR_ENV)
                .env_remove(AGENT_TOKEN_ENV)
                .env_remove(AGENT_PHONE_ADDR_ENV);
            if override_env {
                command
                    .env(AGENT_PHONE_ADDR_ENV, "off")
                    .env(AGENT_TOKEN_ENV, "env-secret");
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
        }
    }

    #[test]
    fn agent_storage_override_child() {
        let Ok(expect) = std::env::var("GITTERM_AGENT_STORAGE_TEST") else {
            return;
        };
        let result = parse_serve_config(["--token", "fixture"].map(String::from));
        if expect == "refuse" {
            let error = result.expect_err("overlapping storage must be refused");
            assert!(error.to_string().contains("overlaps desktop state root"));
        } else {
            if let Err(error) = result {
                panic!("{error}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn default_storage_symlink_to_desktop_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let desktop = temp.path().join("desktop");
        let home = temp.path().join("home");
        std::fs::create_dir(&desktop).unwrap();
        std::fs::create_dir_all(home.join(".config")).unwrap();
        std::os::unix::fs::symlink(&desktop, home.join(".config/gitterm-v6-agent")).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::agent_storage_override_child",
                "--nocapture",
            ])
            .env("GITTERM_AGENT_STORAGE_TEST", "refuse")
            .env("HOME", home)
            .env_remove(AGENT_CONFIG_DIR_ENV)
            .env(gitterm_core::config_paths::CONFIG_DIR_ENV, &desktop)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(std::fs::read_dir(&desktop).unwrap().count(), 0);
    }

    #[test]
    fn storage_override_refuses_desktop_ancestors_children_and_aliases() {
        let temp = tempfile::tempdir().unwrap();
        let desktop = temp.path().join("desktop");
        std::fs::create_dir(&desktop).unwrap();
        let mut cases = vec![
            (desktop.clone(), "refuse"),
            (desktop.join("phones"), "refuse"),
            (temp.path().to_path_buf(), "refuse"),
            (temp.path().join("agent"), "allow"),
        ];
        #[cfg(unix)]
        {
            let alias = temp.path().join("alias");
            std::os::unix::fs::symlink(&desktop, &alias).unwrap();
            cases.push((alias.join("phones"), "refuse"));
        }
        for (storage, expect) in cases {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::agent_storage_override_child",
                    "--nocapture",
                ])
                .env("GITTERM_AGENT_STORAGE_TEST", expect)
                .env("HOME", temp.path().join("home"))
                .env(AGENT_CONFIG_DIR_ENV, storage)
                .env(gitterm_core::config_paths::CONFIG_DIR_ENV, &desktop)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
        }
        assert_eq!(std::fs::read_dir(&desktop).unwrap().count(), 0);
    }

    #[test]
    fn legacy_installer_phone_policy_accepts_supported_values() {
        let agent: SocketAddr = "127.0.0.1:8797".parse().unwrap();
        assert_eq!(phone_bind_addr(agent, None).unwrap(), None);
        assert_eq!(phone_bind_addr(agent, Some("off")).unwrap(), None);
        assert_eq!(
            phone_bind_addr(agent, Some("app")).unwrap(),
            Some((agent, true))
        );
        assert_eq!(
            phone_bind_addr(agent, Some("127.0.0.1:9000")).unwrap(),
            Some(("127.0.0.1:9000".parse().unwrap(), true))
        );
        assert!(phone_bind_addr(agent, Some("nonsense")).is_err());
    }

    #[test]
    fn default_endpoint_and_environment_are_v6_only() {
        assert_eq!(DEFAULT_ADDR, "127.0.0.1:8797");
        assert_ne!(DEFAULT_ADDR, "127.0.0.1:8787");
        assert!(AGENT_ADDR_ENV.starts_with("GITTERM_V6_"));
        assert!(AGENT_TOKEN_ENV.starts_with("GITTERM_V6_"));
        assert!(AGENT_NAME_ENV.starts_with("GITTERM_V6_"));
    }
}
