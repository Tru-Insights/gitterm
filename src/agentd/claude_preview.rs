//! Fixed provider context. A reported login is evidence, never execution authority.
mod auth;
mod fence;
mod lease;
mod managed;

use anyhow::{ensure, Context, Result};
use gitterm_core::chat::runtime::{RuntimeEvent, Session};
use tokio::sync::mpsc;

pub type PreviewSession = (Session, mpsc::UnboundedReceiver<RuntimeEvent>);
use gitterm_core::{chat::context::ProbeSpec, harness::claude::ClaudeMcpServer, preview::Preview};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

pub struct Provider {
    pub preview: Arc<Preview>,
    pub spec: ProbeSpec,
    _real_home: PathBuf,
}
const HELP_LIMIT: usize = 256 * 1024;
const AUTH_LIMIT: usize = 16 * 1024;

impl Provider {
    pub fn new_with_home(
        preview: Arc<Preview>,
        executable: &Path,
        real_home: PathBuf,
    ) -> Result<Self> {
        Self::new_with_path(preview, executable, real_home, None)
    }
    pub(super) fn new_with_path(
        preview: Arc<Preview>,
        executable: &Path,
        real_home: PathBuf,
        search_path: Option<std::ffi::OsString>,
    ) -> Result<Self> {
        let spec = match search_path {
            Some(path) => ProbeSpec::claude_status_with_path(&preview, executable, path)?,
            None => ProbeSpec::claude_status(&preview, executable)?,
        };
        preview.scoped(&preview.provider())?;
        Ok(Self {
            preview,
            spec,
            _real_home: real_home,
        })
    }
    pub fn sign_in_command(&self) -> String {
        // The command uses the exact same complete environment as the probe.
        let mut command = String::from("env -i");
        for (key, value) in self.spec.environment() {
            command.push(' ');
            command.push_str(&quote(&format!(
                "{}={}",
                key.to_string_lossy(),
                value.to_string_lossy()
            )));
        }
        command.push(' ');
        command.push_str(&quote(&self.spec.executable().to_string_lossy()));
        for arg in fence::arguments() {
            command.push(' ');
            command.push_str(&quote(&arg));
        }
        format!(
            "cd {} && {command}\nThen /login",
            quote(&self.spec.cwd().to_string_lossy())
        )
    }
    pub fn prepare(&self) -> Result<()> {
        for path in std::iter::once(self.preview.provider())
            .chain(
                ["HOME", "XDG_CONFIG_HOME", "TMPDIR"]
                    .into_iter()
                    .map(|key| {
                        PathBuf::from(
                            self.spec
                                .environment()
                                .get(std::ffi::OsStr::new(key))
                                .expect("fixed probe environment"),
                        )
                    }),
            )
            .chain(std::iter::once(self.spec.cwd().to_path_buf()))
        {
            self.preview.create_private_dir(&path)?;
        }
        self.prepare_keychain()?;
        Ok(())
    }
    fn prepare_keychain(&self) -> Result<()> {
        #[cfg(target_os = "macos")]
        {
            let home = PathBuf::from(&self.spec.environment()[std::ffi::OsStr::new("HOME")]);
            let library = home.join("Library");
            self.preview.create_private_dir(&library)?;
            let link = library.join("Keychains");
            let target = self._real_home.join("Library/Keychains");
            // This one leaf is intentionally outside preview scope. Never scope,
            // create directories in, chmod, or otherwise write through its target.
            match std::fs::symlink_metadata(&link) {
                Ok(meta) => ensure!(
                    meta.is_symlink()
                        && std::fs::read_link(&link).with_context(|| format!(
                            "read Claude keychain link {}",
                            link.display()
                        ))? == target,
                    "Claude keychain path already exists with a different type or target: {}",
                    link.display()
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    std::os::unix::fs::symlink(&target, &link).with_context(|| {
                        format!("create Claude keychain link {}", link.display())
                    })?;
                }
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("inspect Claude keychain path {}", link.display())
                    });
                }
            }
        }
        Ok(())
    }
    pub fn validate_workspace(&self, cwd: &Path) -> Result<()> {
        ensure!(
            cwd.is_absolute() && cwd.is_dir(),
            "Claude workspace must be an absolute existing folder: {}",
            cwd.display()
        );
        ensure!(
            self.preview.protected().check(cwd)? == cwd,
            "Claude workspace is aliased: {}",
            cwd.display()
        );
        ensure!(
            !cwd.starts_with(self.preview.root()) && !self.preview.root().starts_with(cwd),
            "Claude clone must not overlap preview app/provider state"
        );
        let git = gitterm_core::preview::inspect_git(cwd, self.preview.protected())?
            .context("Claude preview requires an independent clone, not a plain folder")?;
        let dotgit = cwd.join(".git");
        ensure!(
            git.checkout == cwd
                && std::fs::symlink_metadata(&dotgit)?.is_dir()
                && git.administrative == dotgit
                && git.common == dotgit,
            "Claude preview requires the root of an independent clone with local .git metadata"
        );
        for (path, directory) in [
            ("config", false),
            ("HEAD", false),
            ("objects", true),
            ("refs", true),
        ] {
            let path = dotgit.join(path);
            let meta = std::fs::symlink_metadata(&path)
                .with_context(|| format!("independent clone metadata {}", path.display()))?;
            ensure!(
                if directory {
                    meta.is_dir()
                } else {
                    meta.is_file()
                },
                "missing or aliased Git metadata: {}",
                path.display()
            );
        }
        match std::fs::symlink_metadata(dotgit.join("objects/info")) {
            Ok(meta) => ensure!(meta.is_dir(), "aliased Git objects/info"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        // Validate parent directories before inspecting redirects so discovery
        // never follows an objects/info symlink into another checkout.
        for redirect in [
            "commondir",
            "worktrees",
            "objects/info/alternates",
            "objects/info/http-alternates",
        ] {
            match std::fs::symlink_metadata(dotgit.join(redirect)) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
                Ok(_) => anyhow::bail!("independent clone cannot contain .git/{redirect}"),
            }
        }
        self.preview.scoped(&self.preview.provider())?;
        Ok(())
    }
    /// `mcp_servers` are the chat's task and browser servers, their caller
    /// already fixed by the pane; none launches with no MCP server at all.
    pub fn start(
        self: Arc<Self>,
        cwd: PathBuf,
        mcp_servers: Vec<ClaudeMcpServer>,
    ) -> Result<PreviewSession> {
        self.start_with_policy(
            cwd,
            mcp_servers,
            auth::AUTH_STATUS_SCHEMA,
            PathBuf::from("/"),
        )
    }
    fn start_with_policy(
        self: Arc<Self>,
        cwd: PathBuf,
        mcp_servers: Vec<ClaudeMcpServer>,
        schema: auth::Schema,
        managed_root: PathBuf,
    ) -> Result<PreviewSession> {
        let provider = self.clone();
        self.start_with_preflight(cwd, mcp_servers, move |close| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(provider.check_launch(schema, &managed_root, &close))
        })
    }
    fn start_with_preflight(
        self: Arc<Self>,
        cwd: PathBuf,
        mcp_servers: Vec<ClaudeMcpServer>,
        preflight: impl FnOnce(tokio_util::sync::CancellationToken) -> Result<()> + Send + 'static,
    ) -> Result<PreviewSession> {
        self.validate_workspace(&cwd)?;
        self.prepare()?;
        // The MCP env only adds keys: it never replaces the isolated
        // HOME/config/temp environment the probe and sign-in share.
        for (key, _) in mcp_servers.iter().flat_map(|server| &server.env) {
            ensure!(
                !self
                    .spec
                    .environment()
                    .contains_key(std::ffi::OsStr::new(key)),
                "MCP env {key} would replace the fixed Claude environment"
            );
        }
        let lease = Arc::new(lease::ProviderLease::claim(&self.preview)?);
        let (session, events) = Session::spawn_runtime(move |close_token| {
            let probe_closed = close_token.clone();
            // Runs on the session thread, never GPUI's update/render thread.
            std::thread::scope(|scope| {
                scope
                    .spawn(move || preflight(probe_closed))
                    .join()
                    .map_err(|_| "Claude preview gate thread panicked".to_string())?
                    .map_err(|e| format!("{e:#}\nSign in once with a personal Pro/Max account in the isolated root:\n{}", self.sign_in_command()))
            })?;
            if close_token.is_cancelled() {
                return Err("Claude preview closed before launch".into());
            }
            self.validate_workspace(&cwd)
                .map_err(|e| format!("{e:#}"))?;
            self.prepare().map_err(|e| format!("{e:#}"))?;
            lease
                .validate(&self.preview)
                .map_err(|e| format!("{e:#}"))?;
            Ok(self.launch(cwd, lease, mcp_servers))
        });
        Ok((session, events))
    }
    async fn check_launch(
        &self,
        schema: auth::Schema,
        managed_root: &Path,
        closed: &tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        managed::check(managed_root)?;
        // Claude Code 2.1.327 help is ~22 KiB; auth status keeps the tighter auth cap.
        let (exit, help) = self.output(&["--help"], HELP_LIMIT, closed).await?;
        ensure!(
            exit == Some(0),
            "Claude --help failed; preview launch refused"
        );
        fence::check_help(std::str::from_utf8(&help).context("unparseable Claude help")?)?;
        let (exit, status) = self
            .output(&["auth", "status", "--json"], AUTH_LIMIT, closed)
            .await?;
        auth::personal_auth(exit, &status, &self.preview.provider(), schema)?;
        // Recheck immediately before returning launch authority.
        managed::check(managed_root)
    }
    async fn output(
        &self,
        args: &[&str],
        limit: usize,
        closed: &tokio_util::sync::CancellationToken,
    ) -> Result<(Option<i32>, Vec<u8>)> {
        use tokio::io::AsyncReadExt;
        ensure!(
            !closed.is_cancelled(),
            "Claude Preview closed before its account check"
        );
        let mut child = tokio::process::Command::new(self.spec.executable())
            .args(args)
            .env_clear()
            .envs(self.spec.environment())
            .current_dir(self.spec.cwd())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("start Claude {}", args.join(" ")))?;
        let mut stdout = child
            .stdout
            .take()
            .context("Claude gate stdout missing")?
            .take(limit as u64 + 1);
        let read = async {
            let mut bytes = Vec::new();
            stdout.read_to_end(&mut bytes).await?;
            ensure!(bytes.len() <= limit, "Claude gate output exceeds limit");
            Ok::<_, anyhow::Error>((child.wait().await?.code(), bytes))
        };
        let result = tokio::select! {
            _ = closed.cancelled() => Err(anyhow::anyhow!("Claude Preview closed during its account check")),
            result = tokio::time::timeout(std::time::Duration::from_secs(5), read) => {
                result.with_context(|| format!("Claude {} timed out; preview launch refused", args.join(" "))).and_then(|result| result)
            }
        };
        if result.is_err() {
            // No output, account data or credentials are included in diagnostics.
            let _ = child.start_kill();
            child.wait().await.context("reap Claude gate process")?;
        }
        result
    }
    fn launch(
        &self,
        cwd: PathBuf,
        lease: Arc<lease::ProviderLease>,
        mcp_servers: Vec<ClaudeMcpServer>,
    ) -> gitterm_core::harness::claude::Launch {
        use gitterm_core::harness::claude::LaunchFlags;
        let flags = if mcp_servers.is_empty() {
            LaunchFlags::FreshPreview
        } else {
            LaunchFlags::PreviewTools
        };
        // The token reaches the child only here, never argv: the config
        // names it as ${VAR}, and PreviewTools refuses a literal.
        let mut environment: Vec<_> = self
            .spec
            .environment()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        environment.extend(
            mcp_servers
                .iter()
                .flat_map(|server| &server.env)
                .map(|(k, v)| (k.into(), v.into())),
        );
        gitterm_core::harness::claude::Launch {
            flags,
            config: gitterm_core::harness::claude::ClaudeSessionConfig {
                snapshot_facts_dir: None,
                cwd,
                model: None,
                permission_mode: "default".into(),
                effort: None,
                resume: None,
                wire_log_dir: None,
                mcp_servers,
                chrome: false,
                guidelines_file: None,
                guidelines_content: None,
            },
            program: self.spec.executable().into(),
            environment,
            temporary_dir: PathBuf::from(
                self.spec
                    .environment()
                    .get(std::ffi::OsStr::new("TMPDIR"))
                    .expect("fixed temp"),
            ),
            snapshots: Box::new(NoSnapshots { _lease: lease }),
        }
    }
}
pub(super) fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

struct NoSnapshots {
    _lease: Arc<lease::ProviderLease>,
}
impl gitterm_core::harness::claude::SnapshotRecorder for NoSnapshots {
    fn observe(&mut self, _: &gitterm_core::chat::types::HarnessEvent) {}
    fn invalidate_end(&mut self) {}
    fn discard_turn(&mut self) {}
    fn bind<'a>(&'a mut self, _: &'a str) -> gitterm_core::harness::claude::SnapshotFuture<'a> {
        Box::pin(std::future::ready(()))
    }
    fn begin(&mut self) -> gitterm_core::harness::claude::SnapshotFuture<'_> {
        Box::pin(std::future::ready(()))
    }
    fn capture_end(&mut self) -> gitterm_core::harness::claude::SnapshotFuture<'_> {
        Box::pin(std::future::ready(()))
    }
    fn finish(&mut self) -> gitterm_core::harness::claude::SnapshotFuture<'_> {
        Box::pin(std::future::ready(()))
    }
    fn close(&mut self) -> gitterm_core::harness::claude::SnapshotFuture<'_> {
        Box::pin(std::future::ready(()))
    }
}
