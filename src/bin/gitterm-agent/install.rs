//! Per-user macOS installation. All filesystem and launchd inputs are injected in tests.
use std::error::Error;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use gitterm::agentd::config::{AgentConfigFile, AGENT_SERVICE_LABEL};
use serde_json::{Map, Value};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

pub(super) trait Launchctl {
    fn run(&self, args: &[&str]) -> Result<bool>;
}
pub(super) struct SystemLaunchctl;
impl Launchctl for SystemLaunchctl {
    fn run(&self, args: &[&str]) -> Result<bool> {
        let output = std::process::Command::new("/bin/launchctl")
            .args(args)
            .output()?;
        if !output.status.success() && args.first() != Some(&"print") {
            return Err(format!(
                "launchctl {} failed ({}): {}",
                args.join(" "),
                output.status,
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(output.status.success())
    }
}

#[cfg(any(test, not(target_os = "macos")))]
pub(super) fn run(
    launchctl: &dyn Launchctl,
    #[cfg(target_os = "macos")] probe: impl FnOnce() -> std::result::Result<(), String>,
) -> Result<()> {
    if !cfg!(target_os = "macos") {
        return Err("install is supported only on macOS".into());
    }
    let home = std::env::var_os("HOME").ok_or("HOME is required for agent install")?;
    let home = Path::new(&home);
    // SAFETY: getuid has no preconditions and does not modify process state.
    let uid = unsafe { libc::getuid() };
    install(home, &std::env::current_exe()?, uid, launchctl)?;
    #[cfg(target_os = "macos")]
    super::desktop_install::retire_if_iced_closed(home, None, probe);
    println!(
        "Installed {}",
        home.join(".local/bin/gitterm-v6-agent").display()
    );
    Ok(())
}

fn install_with_package(
    home: &Path,
    binary: Vec<u8>,
    uid: u32,
    launchctl: &dyn Launchctl,
    package: Option<&Path>,
    job_loaded: impl FnOnce(&str) -> Result<bool>,
) -> Result<()> {
    if !home.is_absolute() {
        return Err("agent install requires an absolute HOME".into());
    }
    let root = home.join(".config/gitterm-v6-agent");
    let executable = home.join(".local/bin/gitterm-v6-agent");
    let plist_path = home
        .join("Library/LaunchAgents")
        .join(format!("{AGENT_SERVICE_LABEL}.plist"));
    write_install_settings(home, package)?;
    fs::create_dir_all(executable.parent().ok_or("missing binary parent")?)?;
    fs::create_dir_all(plist_path.parent().ok_or("missing plist parent")?)?;
    let bytes = launchd_plist(home, &root)?;
    let domain = format!("gui/{uid}");
    let service = format!("{domain}/{AGENT_SERVICE_LABEL}");
    // A loaded job retains its old ProgramArguments until it is booted out.
    if job_loaded(&service)? {
        require_success(launchctl.run(&["bootout", &service])?, "bootout")?;
        // bootout returns before launchd has removed the job; bootstrapping
        // straight away fails with "Bootstrap failed: 5: Input/output error"
        // and leaves the agent unloaded.
        let mut waits = 0;
        while launchctl.run(&["print", &service])? {
            waits += 1;
            if waits > 100 {
                return Err(format!("launchctl bootout: {service} still loaded after 10s").into());
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    atomic_write(&executable, &binary, 0o755)?;
    #[cfg(test)]
    tests::install_checkpoint(tests::InstallPoint::Executable);
    atomic_write(&plist_path, &bytes, 0o600)?;
    #[cfg(test)]
    tests::install_checkpoint(tests::InstallPoint::Plist);
    let plist_arg = plist_path.to_str().ok_or("non-UTF8 plist path")?;
    let mut attempt = 1;
    loop {
        match launchctl
            .run(&["bootstrap", &domain, plist_arg])
            .and_then(|ok| require_success(ok, "bootstrap"))
        {
            Ok(()) => {
                #[cfg(test)]
                tests::install_checkpoint(tests::InstallPoint::Bootstrap);
                return Ok(());
            }
            Err(error) if attempt >= BOOTSTRAP_ATTEMPTS => return Err(error),
            Err(_) => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        }
    }
}

pub(super) fn write_install_settings(home: &Path, package: Option<&Path>) -> Result<()> {
    let root = home.join(".config/gitterm-v6-agent");
    let plist_path = home
        .join("Library/LaunchAgents")
        .join(format!("{AGENT_SERVICE_LABEL}.plist"));
    let config_path = root.join("config.json");
    let mut config = match fs::read(&config_path) {
        Ok(bytes) => serde_json::from_slice::<Map<String, Value>>(&bytes)
            .map_err(|_| format!("invalid agent config {}", config_path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Map::new(),
        Err(error) => return Err(error.into()),
    };
    // Old launch flags/env override config at runtime, so carry that same precedence forward.
    let old_plist = match plist::Value::from_file(&plist_path) {
        Ok(value) => Some(value),
        Err(_) if !plist_path.exists() => None,
        Err(error)
            if package.is_some()
                && config.contains_key("bind_addr")
                && config.contains_key("agent_name")
                && root.join("token").try_exists()? =>
        {
            eprintln!("Repairing unreadable LaunchAgent from recorded configuration: {error}");
            None
        }
        Err(error) => {
            return Err(format!("read LaunchAgent {}: {error}", plist_path.display()).into())
        }
    };
    let migrated_token = migrate(old_plist.as_ref(), &mut config)?;
    for (key, default) in [
        ("bind_addr", super::DEFAULT_ADDR.to_string()),
        ("agent_name", super::hostname_fallback()),
        ("phone_addr", "off".to_string()),
    ] {
        config.entry(key).or_insert(default.into());
    }
    if let Some(package) = package {
        config.insert(
            "package_path".into(),
            serde_json::to_value(std::fs::canonicalize(package)?)?,
        );
    }
    let encoded = serde_json::to_vec_pretty(&config)?;
    let parsed: AgentConfigFile = serde_json::from_slice(&encoded)
        .map_err(|_| format!("invalid agent config {}", config_path.display()))?;
    let addr: std::net::SocketAddr = parsed
        .bind_addr
        .as_deref()
        .ok_or("missing bind_addr")?
        .parse()?;
    if addr.port() == 0 {
        return Err("agent bind_addr requires a nonzero port".into());
    }
    super::phone_bind_addr(addr, parsed.phone_addr.as_deref())?;
    if parsed
        .agent_name
        .as_ref()
        .is_none_or(|name| name.trim().is_empty())
    {
        return Err("agent_name must not be empty".into());
    }
    fs::create_dir_all(&root)?;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
    ensure_token(&root.join("token"), migrated_token.as_deref())?;
    atomic_write(&config_path, &encoded, 0o600)
}

#[cfg(target_os = "macos")]
pub(super) fn prepare_install_root(home: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let root = home.join(".config/gitterm-v6-agent");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)?;
    let metadata = fs::symlink_metadata(&root)?;
    // SAFETY: getuid has no preconditions.
    if !metadata.is_dir() || metadata.uid() != unsafe { libc::getuid() } {
        return Err("agent install requires an owned installation directory".into());
    }
    if metadata.mode() & 0o777 != 0o700 {
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(super) fn install_first(
    paths: &gitterm::agentd::update::paths::Paths,
    source: &Path,
    expected_hash: Option<&str>,
    package: Option<&Path>,
    permitted_job: Option<Option<i32>>,
    lock: &gitterm::agentd::update::receipt::UpdateLock,
) -> Result<()> {
    let binary = fs::read(source)?;
    if expected_hash
        .is_some_and(|expected| gitterm::agentd::state_handoff::sha256_hex(&binary) != expected)
    {
        return Err("The verified agent executable changed. Rerun the installer from a verified GitTerm package.".into());
    }
    let job = gitterm::agentd::update::installed_agent_job(paths)?;
    if job.is_some() && job != permitted_job {
        return Err(
            "The agent job changed during installation. Rerun the installer to check its work."
                .into(),
        );
    }
    gitterm::agentd::update::reset_for_first_install(paths, lock)?;
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    install_with_package(&paths.home, binary, uid, &SystemLaunchctl, package, |_| {
        let current = gitterm::agentd::update::installed_agent_job(paths)?;
        if current.is_some() && current != permitted_job {
            return Err(
                "The agent job changed before replacement. Rerun the installer to check its work."
                    .into(),
            );
        }
        Ok(current.is_some())
    })?;
    super::desktop_install::retire_if_iced_closed(
        &paths.home,
        None,
        gitterm::iced_retirement::ensure_not_running,
    );
    Ok(())
}

#[cfg(target_os = "macos")]
pub(super) fn installed_files(
    paths: &gitterm::agentd::update::paths::Paths,
) -> Result<(bool, bool)> {
    let present = |path: &Path| match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    };
    Ok((present(&paths.binary)?, present(&paths.plist)?))
}

#[cfg(any(test, not(target_os = "macos")))]
fn install(home: &Path, source: &Path, uid: u32, launchctl: &dyn Launchctl) -> Result<()> {
    install_with_package(home, fs::read(source)?, uid, launchctl, None, |service| {
        launchctl.run(&["print", service])
    })
}

pub(super) fn launchd_plist(home: &Path, root: &Path) -> Result<Vec<u8>> {
    let executable = home.join(".local/bin/gitterm-v6-agent");
    let mut dict = plist::Dictionary::new();
    dict.insert("Label".into(), AGENT_SERVICE_LABEL.into());
    dict.insert(
        "ProgramArguments".into(),
        plist::Value::Array(vec![
            executable.to_string_lossy().to_string().into(),
            "serve".into(),
        ]),
    );
    dict.insert("KeepAlive".into(), true.into());
    dict.insert("RunAtLoad".into(), true.into());
    // The agent hosts every interactive terminal, chat and worker, and its
    // children inherit its scheduling. Without this launchd runs it as a
    // throttled daemon (lower thread priority and coarse timers).
    dict.insert("ProcessType".into(), "Interactive".into());
    // launchd's default soft limit of 256 descriptors is too low for a host
    // of many PTY sessions, chats and workers; the hard limit stays launchd's.
    let mut soft_limits = plist::Dictionary::new();
    soft_limits.insert(
        "NumberOfFiles".into(),
        plist::Value::Integer(AGENT_SOFT_FILE_LIMIT.into()),
    );
    dict.insert("SoftResourceLimits".into(), soft_limits.into());
    // launchd's default PATH omits common Claude/worker locations.
    let mut env = plist::Dictionary::new();
    env.insert("HOME".into(), home.to_string_lossy().to_string().into());
    env.insert("PATH".into(), format!("{}/.local/bin:{}/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin", home.display(), home.display()).into());
    dict.insert("EnvironmentVariables".into(), env.into());
    for (key, name) in [
        ("StandardOutPath", "agent.stdout.log"),
        ("StandardErrorPath", "agent.stderr.log"),
    ] {
        dict.insert(
            key.into(),
            root.join(name).to_string_lossy().to_string().into(),
        );
    }
    let mut bytes = Vec::new();
    plist::Value::Dictionary(dict).to_writer_xml(&mut bytes)?;
    Ok(bytes)
}

const BOOTSTRAP_ATTEMPTS: u32 = 5;
pub(super) const AGENT_SOFT_FILE_LIMIT: libc::rlim_t = 8192;

fn require_success(success: bool, operation: &str) -> Result<()> {
    if success {
        Ok(())
    } else {
        Err(format!("launchctl {operation} failed").into())
    }
}

fn migrate(old: Option<&plist::Value>, config: &mut Map<String, Value>) -> Result<Option<String>> {
    let Some(old) = old else { return Ok(None) };
    let dict = old
        .as_dictionary()
        .ok_or("LaunchAgent must be a dictionary")?;
    let mut token = None;
    if let Some(env) = dict
        .get("EnvironmentVariables")
        .and_then(plist::Value::as_dictionary)
    {
        if env.contains_key(super::AGENT_CONFIG_DIR_ENV) {
            return Err("existing LaunchAgent overrides the agent storage directory; migrate its token, chats and deliveries to the default directory before installing".into());
        }
        for (name, key) in [
            (super::AGENT_ADDR_ENV, "bind_addr"),
            (super::AGENT_NAME_ENV, "agent_name"),
            (super::AGENT_PHONE_ADDR_ENV, "phone_addr"),
        ] {
            if let Some(value) = env.get(name).and_then(plist::Value::as_string) {
                config.insert(key.into(), value.into());
            }
        }
        token = env
            .get(super::AGENT_TOKEN_ENV)
            .and_then(plist::Value::as_string)
            .map(str::to_owned);
    }
    let args = dict
        .get("ProgramArguments")
        .and_then(plist::Value::as_array)
        .ok_or(
            "existing LaunchAgent has no ProgramArguments; migrate it manually before installing",
        )?;
    let args: Vec<_> = args
        .iter()
        .map(|v| {
            v.as_string()
                .map(str::to_owned)
                .ok_or("invalid LaunchAgent argument")
        })
        .collect::<std::result::Result<_, _>>()?;
    let shell = args
        .first()
        .is_some_and(|a| a.ends_with("/zsh") || a.ends_with("/sh") || a.ends_with("/bash"));
    let args = if shell {
        let command = args.last().ok_or("missing launch shell command")?;
        // Parse only; never execute the previous shell wrapper during migration.
        shell_words::split(command)
            .map_err(|_| "cannot parse existing LaunchAgent shell command")?
    } else {
        args
    };
    let start = args
        .iter()
        .position(|arg| arg == "serve")
        .ok_or("existing LaunchAgent does not run serve; migrate it manually")?;
    if args[..start]
        .iter()
        .any(|word| word.contains("GITTERM_V6_AGENT_"))
    {
        return Err("existing launch command exports or references agent settings; move those settings into config.json and the token file before installing".into());
    }
    let mut flags = args[start + 1..].iter();
    while let Some(flag) = flags.next() {
        let key = match flag.as_str() {
            "--addr" => "bind_addr",
            "--name" => "agent_name",
            "--phone-addr" => "phone_addr",
            "--token" => "token",
            _ => {
                return Err(
                    "unsupported existing LaunchAgent serve argument; migrate it manually".into(),
                )
            }
        };
        let value = flags
            .next()
            .ok_or("missing existing LaunchAgent argument value")?;
        if value.contains('$') || value.contains('`') {
            return Err("dynamic LaunchAgent argument cannot be migrated automatically".into());
        }
        if key == "token" {
            token = Some(value.clone());
        } else {
            config.insert(key.into(), value.clone().into());
        }
    }
    Ok(token)
}

fn ensure_token(path: &Path, migrated: Option<&str>) -> Result<()> {
    if migrated.is_some_and(|token| token.trim().is_empty()) {
        return Err("existing launch token is empty".into());
    }
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(mut file) => {
            let token = migrated.map(str::to_owned).unwrap_or_else(|| {
                format!(
                    "{}{}",
                    uuid::Uuid::new_v4().simple(),
                    uuid::Uuid::new_v4().simple()
                )
            });
            file.write_all(token.as_bytes())?;
            file.sync_all()?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let mut file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)?;
            if !file.metadata()?.is_file() {
                return Err("agent token must be a regular file".into());
            }
            let mut existing = String::new();
            file.read_to_string(&mut existing)?;
            if existing.trim().is_empty() {
                return Err("agent token is empty".into());
            }
            if migrated.is_some_and(|token| token.trim() != existing.trim()) {
                return Err("LaunchAgent token differs from token file; reconcile credentials before installing".into());
            }
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn atomic_write(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let stage = path.with_extension(format!("stage-{}", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(mode)
            .open(&stage)?;
        #[cfg(test)]
        if path
            .file_name()
            .is_some_and(|name| name == "gitterm-v6-agent")
            && tests::mid_install_copy()
        {
            file.write_all(&bytes[..bytes.len() / 2])?;
            tests::install_checkpoint(tests::InstallPoint::Copy);
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&stage, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&stage);
    }
    result.map_err(|error| format!("write {}: {error}", path.display()).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(super) enum InstallPoint {
        Copy,
        Executable,
        Plist,
        Bootstrap,
    }

    thread_local! {
        static INSTALL_POINT: std::cell::Cell<Option<InstallPoint>> = const { std::cell::Cell::new(None) };
    }

    pub(super) fn mid_install_copy() -> bool {
        INSTALL_POINT.get() == Some(InstallPoint::Copy)
    }

    pub(super) fn install_checkpoint(point: InstallPoint) {
        assert_ne!(
            INSTALL_POINT.get(),
            Some(point),
            "fixture interruption at {point:?}"
        );
    }

    #[test]
    fn interrupted_first_install_can_resume_without_using_partial_files() {
        for point in [
            InstallPoint::Copy,
            InstallPoint::Executable,
            InstallPoint::Plist,
            InstallPoint::Bootstrap,
        ] {
            let home = tempfile::tempdir().unwrap();
            let source = home.path().join("source");
            let new_image = b"complete agent fixture";
            fs::write(&source, new_image).unwrap();
            // SAFETY: getuid has no preconditions.
            let uid = unsafe { libc::getuid() };
            let launchctl = FakeLaunchctl::default();
            INSTALL_POINT.set(Some(point));
            let interrupted =
                std::panic::catch_unwind(|| install(home.path(), &source, uid, &launchctl));
            INSTALL_POINT.set(None);
            assert!(interrupted.is_err());
            let installed = home.path().join(".local/bin/gitterm-v6-agent");
            if point == InstallPoint::Copy {
                assert!(!installed.exists());
            } else {
                assert_eq!(fs::read(&installed).unwrap(), new_image);
            }
            install(home.path(), &source, uid, &launchctl).unwrap();
            assert_eq!(fs::read(&installed).unwrap(), new_image);
            let plist = home
                .path()
                .join("Library/LaunchAgents")
                .join(format!("{AGENT_SERVICE_LABEL}.plist"));
            assert!(plist::Value::from_file(plist).is_ok());
        }
    }

    #[derive(Default)]
    struct FakeLaunchctl {
        loaded: bool,
        /// `print` calls that still report the job after bootout.
        lingering_prints: Mutex<u32>,
        /// Bootstrap calls that fail before one succeeds.
        failing_bootstraps: Mutex<u32>,
        booted_out: Mutex<bool>,
        calls: Mutex<Vec<Vec<String>>>,
    }
    impl Launchctl for FakeLaunchctl {
        fn run(&self, args: &[&str]) -> Result<bool> {
            self.calls
                .lock()
                .unwrap()
                .push(args.iter().map(|s| s.to_string()).collect());
            match args.first().copied() {
                Some("print") if *self.booted_out.lock().unwrap() => {
                    let mut lingering = self.lingering_prints.lock().unwrap();
                    if *lingering == 0 {
                        return Ok(false);
                    }
                    *lingering -= 1;
                    Ok(true)
                }
                Some("print") => Ok(self.loaded),
                Some("bootout") => {
                    *self.booted_out.lock().unwrap() = true;
                    Ok(true)
                }
                Some("bootstrap") => {
                    let mut failing = self.failing_bootstraps.lock().unwrap();
                    if *failing == 0 {
                        return Ok(true);
                    }
                    *failing -= 1;
                    Err("Bootstrap failed: 5: Input/output error".into())
                }
                _ => Ok(true),
            }
        }
    }

    #[cfg(target_os = "macos")]
    mod running_hosts {
        use super::*;
        use gitterm_core::{
            config_paths::CONFIG_DIR_ENV,
            loopback::V6_PORT_BANDS,
            state_lock::{StateLock, LOCK_FILE, TASK_LOCK_FILE},
        };
        use std::{
            io::{self, BufRead, BufReader},
            net::{Ipv4Addr, TcpListener},
            path::PathBuf,
            process::{Command, Stdio},
        };

        const ROLE: &str = "GITTERM_AGENT_INSTALL_TEST_ROLE";

        fn fixture(home: &Path, root: &Path, role: &str) -> Command {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "install::tests::running_hosts::fixture_process",
                    "--nocapture",
                ])
                .env(ROLE, role)
                .env("HOME", home)
                .env(CONFIG_DIR_ENV, root);
            command
        }

        #[test]
        fn fixture_process() {
            let Ok(role) = std::env::var(ROLE) else {
                return;
            };
            if role.starts_with("install") {
                let ctl = FakeLaunchctl {
                    loaded: true,
                    ..Default::default()
                };
                run(&ctl, || match role.as_str() {
                    "install" => Ok(()),
                    "install-running" => Err("Iced PID 601 is still running".into()),
                    "install-unverifiable" => Err("unrecognized process inventory row".into()),
                    _ => panic!("unexpected fixture role {role}"),
                })
                .unwrap();
                let ops: Vec<_> = ctl
                    .calls
                    .into_inner()
                    .unwrap()
                    .into_iter()
                    .map(|call| call.into_iter().next().unwrap())
                    .collect();
                assert_eq!(ops, ["print", "bootout", "print", "bootstrap"]);
                return;
            }
            let name = match role.as_str() {
                "gpui" => LOCK_FILE,
                "agent" => TASK_LOCK_FILE,
                _ => panic!("unexpected fixture role {role}"),
            };
            let root = PathBuf::from(std::env::var_os(CONFIG_DIR_ENV).unwrap());
            let _lock = StateLock::acquire_named(&root, name).unwrap();
            let mut ports = V6_PORT_BANDS;
            let _listener = ports
                .find_map(|port| TcpListener::bind((Ipv4Addr::LOCALHOST, port)).ok())
                .expect("available fixture listener port");
            // The serial test harness writes a status prefix without a newline.
            println!("\nREADY");
            io::stdout().flush().unwrap();
            io::stdin().read_line(&mut String::new()).unwrap();
        }

        #[test]
        fn plain_install_only_retires_after_a_successful_exit_probe() {
            let home = tempfile::tempdir().unwrap();
            let root = home.path().join(".config/gitterm-v6");
            let app = home.path().join("Applications/GitTerm V6.app");
            fs::create_dir_all(app.join("Contents")).unwrap();
            let mut info = plist::Dictionary::new();
            info.insert("CFBundleIdentifier".into(), "com.cree8.gitterm.v6".into());
            info.insert("CFBundleExecutable".into(), "gitterm-v6".into());
            plist::Value::Dictionary(info)
                .to_file_xml(app.join("Contents/Info.plist"))
                .unwrap();

            for role in ["install-running", "install-unverifiable", "install"] {
                let output = fixture(home.path(), &root, role).output().unwrap();
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(output.status.success(), "{role}: {stderr}");
                assert!(home.path().join(".local/bin/gitterm-v6-agent").is_file());
                assert!(!root.exists());
                if role == "install" {
                    assert!(!app.exists());
                    assert!(app
                        .with_extension("retired")
                        .join("RetiredContents/Info.plist")
                        .is_file());
                } else {
                    assert!(app.join("Contents/Info.plist").is_file());
                    assert!(
                        stderr.contains("close GitTerm V6 to finish retiring it"),
                        "{stderr}"
                    );
                }
            }
        }

        #[test]
        fn install_runs_while_gpui_and_agent_hold_locks_and_listeners() {
            let home = tempfile::tempdir().unwrap();
            let root = home.path().join(".config/gitterm-v6");
            let mut hosts = ["gpui", "agent"].map(|role| {
                let mut child = fixture(home.path(), &root, role)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
                let mut output = BufReader::new(child.stdout.take().unwrap());
                assert!(output.by_ref().lines().any(|line| line.unwrap() == "READY"));
                child.stdout = Some(output.into_inner());
                child
            });
            let install = fixture(home.path(), &root, "install").output().unwrap();
            for host in &mut hosts {
                assert!(host.try_wait().unwrap().is_none());
                assert!(host.wait().unwrap().success());
            }
            assert!(
                install.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&install.stdout),
                String::from_utf8_lossy(&install.stderr)
            );
            assert!(home.path().join(".local/bin/gitterm-v6-agent").is_file());
            assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
        }
    }

    #[test]
    fn reinstall_waits_for_bootout_and_retries_bootstrap() {
        let home = tempfile::tempdir().unwrap();
        let source = home.path().join("bundled-agent");
        fs::write(&source, b"binary").unwrap();
        let ctl = FakeLaunchctl {
            loaded: true,
            lingering_prints: Mutex::new(2),
            failing_bootstraps: Mutex::new(1),
            ..Default::default()
        };
        install(home.path(), &source, 501, &ctl).unwrap();
        let ops: Vec<String> = ctl
            .calls
            .lock()
            .unwrap()
            .iter()
            .map(|call| call[0].clone())
            .collect();
        assert_eq!(
            ops,
            [
                "print",
                "bootout",
                "print",
                "print",
                "print",
                "bootstrap",
                "bootstrap"
            ]
        );
    }
    #[test]
    fn bootstrap_gives_up_after_bounded_attempts() {
        let home = tempfile::tempdir().unwrap();
        let source = home.path().join("bundled-agent");
        fs::write(&source, b"binary").unwrap();
        let ctl = FakeLaunchctl {
            failing_bootstraps: Mutex::new(BOOTSTRAP_ATTEMPTS),
            ..Default::default()
        };
        let error = install(home.path(), &source, 501, &ctl).unwrap_err();
        assert!(error.to_string().contains("Input/output error"));
    }
    #[test]
    fn install_and_reinstall_preserve_binary_token_config_and_chat_registry() {
        let home = tempfile::tempdir().unwrap();
        let source = home.path().join("bundled-agent");
        fs::write(&source, b"first binary").unwrap();
        let ctl = FakeLaunchctl::default();
        install(home.path(), &source, 501, &ctl).unwrap();
        let root = home.path().join(".config/gitterm-v6-agent");
        let token = fs::read(root.join("token")).unwrap();
        assert_eq!(token.len(), 64);
        assert_eq!(
            fs::metadata(root.join("token"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(root.join("config.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let config = AgentConfigFile::load_from_path(&root.join("config.json"))
            .unwrap()
            .unwrap();
        assert_eq!(
            config.bind_addr.as_deref(),
            Some(super::super::DEFAULT_ADDR)
        );
        assert_eq!(config.phone_addr.as_deref(), Some("off"));
        let plist_path = home
            .path()
            .join(format!("Library/LaunchAgents/{AGENT_SERVICE_LABEL}.plist"));
        let plist = plist::Value::from_file(&plist_path).unwrap();
        let dict = plist.as_dictionary().unwrap();
        assert_eq!(dict["Label"].as_string(), Some(AGENT_SERVICE_LABEL));
        assert_eq!(dict["KeepAlive"].as_boolean(), Some(true));
        assert_eq!(dict["RunAtLoad"].as_boolean(), Some(true));
        assert_eq!(dict["ProcessType"].as_string(), Some("Interactive"));
        assert_eq!(
            dict["SoftResourceLimits"].as_dictionary().unwrap()["NumberOfFiles"]
                .as_unsigned_integer(),
            Some(8192)
        );
        let args = dict["ProgramArguments"].as_array().unwrap();
        assert_eq!(args.len(), 2);
        assert_eq!(args[1].as_string(), Some("serve"));
        assert!(!String::from_utf8(fs::read(&plist_path).unwrap())
            .unwrap()
            .contains(std::str::from_utf8(&token).unwrap()));
        fs::write(root.join("chats.json"), b"persisted registry fixture").unwrap();
        fs::write(root.join("config.json"), r#"{"bind_addr":"100.64.1.2:7777","agent_name":"Mini","phone_addr":"off","custom":{"kept":true}}"#).unwrap();
        fs::write(&source, b"new binary").unwrap();
        let ctl = FakeLaunchctl {
            loaded: true,
            ..Default::default()
        };
        install(home.path(), &source, 501, &ctl).unwrap();
        assert!(!home
            .path()
            .join(".local/bin/gitterm-v6-agent.prev")
            .try_exists()
            .unwrap());
        assert_eq!(
            fs::read(home.path().join(".local/bin/gitterm-v6-agent")).unwrap(),
            b"new binary"
        );
        assert_eq!(fs::read(root.join("token")).unwrap(), token);
        assert_eq!(
            fs::read(root.join("chats.json")).unwrap(),
            b"persisted registry fixture"
        );
        let config: Value =
            serde_json::from_slice(&fs::read(root.join("config.json")).unwrap()).unwrap();
        assert_eq!(config["custom"]["kept"], true);
        assert_eq!(config["bind_addr"], "100.64.1.2:7777");
        let calls = ctl.calls.lock().unwrap();
        assert_eq!(calls[0], ["print", "gui/501/com.cree8.gitterm.v6.agent"]);
        assert_eq!(calls[1][0], "bootout");
        assert_eq!(calls[2][0], "print");
        assert_eq!(calls[3][..2], ["bootstrap", "gui/501"]);
    }
    #[test]
    fn migration_preserves_direct_and_shell_launch_arguments() {
        for shell in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let source = home.path().join("bundled");
            fs::write(&source, "binary").unwrap();
            let path = home
                .path()
                .join(format!("Library/LaunchAgents/{AGENT_SERVICE_LABEL}.plist"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let args = if shell {
                vec!["/bin/zsh", "-lc", "export PATH=/opt/homebrew/bin:$PATH; exec /old/agent serve --addr 100.64.1.2:7777 --name 'Mac Mini' --phone-addr off"]
            } else {
                vec![
                    "/old/agent",
                    "serve",
                    "--addr",
                    "100.64.1.2:7777",
                    "--name",
                    "Mac Mini",
                    "--phone-addr",
                    "off",
                ]
            };
            let mut dict = plist::Dictionary::new();
            dict.insert(
                "ProgramArguments".into(),
                plist::Value::Array(args.into_iter().map(Into::into).collect()),
            );
            plist::Value::Dictionary(dict).to_file_xml(&path).unwrap();
            install(home.path(), &source, 502, &FakeLaunchctl::default()).unwrap();
            let config = AgentConfigFile::load_from_path(
                &home.path().join(".config/gitterm-v6-agent/config.json"),
            )
            .unwrap()
            .unwrap();
            assert_eq!(config.bind_addr.as_deref(), Some("100.64.1.2:7777"));
            assert_eq!(config.agent_name.as_deref(), Some("Mac Mini"));
            assert_eq!(config.phone_addr.as_deref(), Some("off"));
        }
    }
    #[test]
    fn unsupported_shell_exports_and_storage_overrides_leave_existing_installation_untouched() {
        for program in [
            vec!["/bin/zsh", "-lc", "export GITTERM_V6_AGENT_ADDR=100.64.1.2:7777; exec /old/agent serve --phone-addr off"],
            vec!["/bin/zsh", "-lc", "export GITTERM_V6_AGENT_TOKEN=existing-secret; exec /old/agent serve --phone-addr off"],
            vec!["/bin/zsh", "-lc", "export GITTERM_V6_AGENT_CONFIG_DIR=/old/storage; exec /old/agent serve --phone-addr off"],
            vec!["/usr/bin/env", "GITTERM_V6_AGENT_CONFIG_DIR=/old/storage", "/old/agent", "serve", "--phone-addr", "off"],
            vec!["/old/agent", "serve", "--phone-addr", "off"],
        ] {
            let home = tempfile::tempdir().unwrap();
            let source = home.path().join("bundled");
            fs::write(&source, "new binary").unwrap();
            let binary = home.path().join(".local/bin/gitterm-v6-agent");
            fs::create_dir_all(binary.parent().unwrap()).unwrap();
            fs::write(&binary, "old binary").unwrap();
            let path = home.path().join(format!("Library/LaunchAgents/{AGENT_SERVICE_LABEL}.plist"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut dict = plist::Dictionary::new();
            let direct = program[0] == "/old/agent";
            dict.insert("ProgramArguments".into(), plist::Value::Array(program.into_iter().map(Into::into).collect()));
            if direct {
                let mut env = plist::Dictionary::new();
                env.insert(super::super::AGENT_CONFIG_DIR_ENV.into(), "/old/storage".into());
                dict.insert("EnvironmentVariables".into(), env.into());
            }
            plist::Value::Dictionary(dict).to_file_xml(&path).unwrap();
            let previous = fs::read(&path).unwrap();
            let ctl = FakeLaunchctl::default();
            let error = install(home.path(), &source, 501, &ctl).unwrap_err().to_string();
            assert!(error.contains(if direct { "storage directory" } else { "launch command" }), "{error}");
            assert!(ctl.calls.lock().unwrap().is_empty());
            assert_eq!(fs::read(&path).unwrap(), previous);
            assert_eq!(fs::read_to_string(&binary).unwrap(), "old binary");
            assert!(!home.path().join(".config/gitterm-v6-agent").exists());
        }
    }
    #[test]
    fn token_symlinks_and_conflicting_credentials_are_refused_without_replacing_token() {
        let home = tempfile::tempdir().unwrap();
        let token = home.path().join("token");
        let outside = home.path().join("outside");
        fs::write(&outside, "existing-secret").unwrap();
        std::os::unix::fs::symlink(&outside, &token).unwrap();
        assert!(ensure_token(&token, None).is_err());
        fs::remove_file(&token).unwrap();
        fs::write(&token, "existing-secret").unwrap();
        assert!(ensure_token(&token, Some("different-secret")).is_err());
        assert_eq!(fs::read_to_string(&token).unwrap(), "existing-secret");
        assert!(!require_success(false, "bootstrap")
            .unwrap_err()
            .to_string()
            .is_empty());
    }
    #[test]
    fn invalid_config_or_dynamic_arguments_never_replace_installation() {
        let home = tempfile::tempdir().unwrap();
        let source = home.path().join("bundled");
        fs::write(&source, "binary").unwrap();
        let root = home.path().join(".config/gitterm-v6-agent");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("config.json"), b"invalid").unwrap();
        let ctl = FakeLaunchctl::default();
        assert!(install(home.path(), &source, 501, &ctl).is_err());
        assert!(ctl.calls.lock().unwrap().is_empty());
        assert!(!root.join("token").exists());
        let mut dict = plist::Dictionary::new();
        dict.insert(
            "ProgramArguments".into(),
            plist::Value::Array(vec![
                "/bin/zsh".into(),
                "-c".into(),
                "agent serve --addr $ADDR".into(),
            ]),
        );
        assert!(migrate(Some(&plist::Value::Dictionary(dict)), &mut Map::new()).is_err());
    }
}
