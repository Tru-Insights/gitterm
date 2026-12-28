//! A Preview child's owner stream is its lifetime lease.
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io,
    net::SocketAddr,
    os::unix::{
        ffi::OsStringExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        io::AsRawFd,
    },
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{bail, ensure, Context, Result};
use gitterm_core::{
    config_paths::CONFIG_DIR_ENV,
    preview::{Preview, ProtectedRoots},
    remote::preview_chat::{PreviewStartup, PreviewTools, MAX_BOOTSTRAP_LINE},
    state_lock::{checked_state_file, separate_state_root},
    tasks::TaskStore,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::{mpsc, RwLock},
};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status};

use crate::agentd::{
    lifecycle::Activity,
    protocol::v6::{
        preview_agent_request::Kind, preview_server, PreviewAgentEndpoint, PreviewAgentRequest,
    },
    update::{
        files::{copy_checked, hash_file, AGENT_EXECUTABLE},
        package::{package_binary, package_hash, verify_binary_signature, verify_bundle},
    },
};

const AGENT_CONFIG: &str = "GITTERM_V6_AGENT_CONFIG_DIR";
const ACCOUNT_HOME: &str = "GITTERM_V6_PREVIEW_ACCOUNT_HOME";
const SCRATCH: &str = "agent-scratch-";
const SCRATCH_ROOT_LOCK: &str = ".agent-scratch.lease";
const STARTUP: Duration = Duration::from_secs(15);
const REAP: Duration = Duration::from_secs(8);

#[derive(Clone)]
pub(in crate::agentd) struct Supervisor {
    root: PathBuf,
    desktop: PathBuf,
    workspace_root: PathBuf,
    home: Option<PathBuf>,
    activity: Activity,
    stopping: CancellationToken,
    leases: Arc<RwLock<()>>,
    copies: Arc<Mutex<()>>,
}

impl Supervisor {
    pub(super) fn new(
        root: PathBuf,
        desktop: PathBuf,
        workspace_root: PathBuf,
        home: Option<PathBuf>,
        activity: Activity,
    ) -> Self {
        Self {
            root,
            desktop,
            workspace_root,
            home,
            activity,
            stopping: CancellationToken::new(),
            leases: Arc::default(),
            copies: Arc::default(),
        }
    }

    pub(super) async fn shutdown(&self) {
        self.stopping.cancel();
        let _drained = self.leases.write().await;
    }

    async fn run(
        &self,
        request: PreviewAgentRequest,
        tx: &mpsc::Sender<Result<PreviewAgentEndpoint, Status>>,
    ) -> Result<()> {
        let kind = request.kind.context("Preview agent kind is required")?;
        let tools = match &kind {
            Kind::Tasks(_) => None,
            Kind::Claude(chat) => {
                ensure!(
                    chat.tools.len() < MAX_BOOTSTRAP_LINE,
                    "Preview tools line is too large"
                );
                ensure!(
                    gitterm_core::session::valid_task_host_uid(&chat.uid),
                    "invalid Preview caller"
                );
                ensure!(
                    chat.search_path.len() <= 128 * 1024 && !chat.search_path.contains(&0),
                    "Invalid Preview search path"
                );
                // Validate before spawning. Never include the input in an error.
                let tools: PreviewTools = serde_json::from_slice(&chat.tools)
                    .map_err(|_| anyhow::anyhow!("invalid Preview tools line"))?;
                let mut line = serde_json::to_vec(&tools)?;
                ensure!(
                    line.len() < MAX_BOOTSTRAP_LINE,
                    "Preview tools line is too large"
                );
                line.push(b'\n');
                Some(line)
            }
        };
        let package = PathBuf::from(request.package);
        ensure!(package.is_absolute(), "Preview package must be absolute");
        let setup = self.clone();
        let input = package.clone();
        let preview_root = PathBuf::from(request.root);
        let (preview, home, hash) = tokio::task::spawn_blocking(move || {
            let home = setup.home.context("resolve Preview account home")?;
            let root = separate_state_root(
                &preview_root,
                [
                    (&*setup.root, "agent"),
                    (&*setup.desktop, "desktop"),
                    (&*setup.workspace_root, "workspace"),
                ],
                "Preview root",
            )?;
            let preview = Preview::validate(
                &root,
                ProtectedRoots::new(
                    &home,
                    [
                        setup.root,
                        setup.desktop,
                        setup.workspace_root,
                        home.join(".config/gitterm-v6-agent"),
                    ],
                )?,
            )?;
            check_directory(preview.root())?;
            Ok::<_, anyhow::Error>((preview, home, package_hash(&input)?))
        })
        .await??;
        tokio::select! {
            result = verify_bundle(package.clone()) => result?,
            () = self.stopping.cancelled() => return Ok(()),
            () = tx.closed() => return Ok(()),
        }
        let setup = self.clone();
        let root = preview.root().to_owned();
        let copy =
            tokio::task::spawn_blocking(move || setup.stage_copy(&package, &hash, &root)).await??;
        let result = self.start(copy, preview, home, kind, tools, tx).await;
        let setup = self.clone();
        let pruned = tokio::task::spawn_blocking(move || {
            let _guard = setup.copies.lock().unwrap();
            prune(&setup.root.join("preview"))
        })
        .await?;
        result.and(pruned)
    }

    async fn start(
        &self,
        copy: CopyLease,
        preview: Preview,
        home: PathBuf,
        kind: Kind,
        tools: Option<Vec<u8>>,
        tx: &mpsc::Sender<Result<PreviewAgentEndpoint, Status>>,
    ) -> Result<()> {
        tokio::select! {
            result = verify_binary_signature(&copy.binary) => result?,
            () = self.stopping.cancelled() => return Ok(()),
            () = tx.closed() => return Ok(()),
        }
        let stopping = self.stopping.clone();
        let receiver = tx.clone();
        let desktop = self.desktop.clone();
        let child = tokio::task::spawn_blocking(move || {
            if stopping.is_cancelled() || receiver.is_closed() {
                return Ok(None);
            }
            let scratch = Scratch::prepare(&preview, &desktop, &kind, home)?;
            ensure!(
                hash_file(&copy.binary)? == copy.hash,
                "Preview agent copy changed before launch"
            );
            preview.scoped(scratch.folder.path())?;
            if stopping.is_cancelled() || receiver.is_closed() {
                return Ok(None);
            }
            scratch.spawn(copy, &kind).map(Some)
        })
        .await??;
        let Some(mut child) = child else {
            return Ok(());
        };
        let result = child.serve(&self.stopping, tools, tx).await;
        let stopped = child.stop().await;
        // Scratch can contain a complete task snapshot.
        tokio::task::spawn_blocking(move || drop(child)).await?;
        result.and(stopped)
    }

    fn stage_copy(&self, package: &Path, hash: &str, root: &Path) -> Result<CopyLease> {
        let _guard = self.copies.lock().unwrap();
        let base = self.root.join("preview");
        create_directory(&base)?;
        {
            let _scratch_root = lock_scratch_root(root)?;
            // Older copies can hold only the executable lease. Reclaim an
            // unleased legacy scratch once no such child could still own it.
            prune_scratch(root, copy_leases_idle(&base)?)?;
        }
        let directory = base.join(hash);
        create_directory(&directory)?;
        let pin = pin(&directory)?;
        lock(&pin, libc::LOCK_SH)?;
        let binary = directory.join(AGENT_EXECUTABLE);
        match fs::symlink_metadata(&binary) {
            Ok(_) => ensure!(
                hash_file(&binary)? == hash,
                "stored Preview agent copy has the wrong hash"
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                copy_checked(&package_binary(package), &binary, &directory, 0o755, hash)?;
            }
            Err(error) => return Err(error.into()),
        }
        let metadata = checked_state_file(&binary)?.metadata()?;
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o022 == 0,
            "stored Preview agent is writable by another user"
        );
        prune(&base)?;
        Ok(CopyLease {
            binary,
            pin,
            hash: hash.into(),
        })
    }
}

#[tonic::async_trait]
impl preview_server::Preview for Supervisor {
    type PreviewAgentStream = ReceiverStream<Result<PreviewAgentEndpoint, Status>>;

    async fn preview_agent(
        &self,
        request: Request<PreviewAgentRequest>,
    ) -> Result<Response<Self::PreviewAgentStream>, Status> {
        let lease = self
            .leases
            .clone()
            .try_read_owned()
            .map_err(|_| Status::unavailable("the agent is stopping"))?;
        if self.stopping.is_cancelled() {
            return Err(Status::unavailable("the agent is stopping"));
        }
        let activity = self
            .activity
            .admit_preview()
            .ok_or_else(|| Status::unavailable("the agent is preparing to update"))?;
        let supervisor = self.clone();
        let (tx, rx) = mpsc::channel(1);
        tokio::spawn(async move {
            let (_lease, _activity) = (lease, activity);
            if let Err(error) = supervisor.run(request.into_inner(), &tx).await {
                let _ = tx.try_send(Err(Status::failed_precondition(format!("{error:#}"))));
            }
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }
}

struct Scratch {
    folder: tempfile::TempDir,
    pin: File,
    root: PathBuf,
    home: PathBuf,
}

impl Scratch {
    fn prepare(preview: &Preview, desktop: &Path, kind: &Kind, home: PathBuf) -> Result<Self> {
        if let Kind::Claude(chat) = kind {
            let cwd = Path::new(&chat.cwd);
            ensure!(
                preview.protected().check(cwd)? == cwd,
                "Preview checkout is aliased"
            );
            separate_state_root(cwd, [(desktop, "desktop")], "Preview checkout")?;
        }
        let (folder, pin) = {
            let _scratch_root = lock_scratch_root(preview.root())?;
            let folder = tempfile::Builder::new()
                .prefix(SCRATCH)
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in(preview.root())?;
            let pin = pin(folder.path())?;
            lock(&pin, libc::LOCK_SH)?;
            (folder, pin)
        };
        preview.scoped(folder.path())?;
        for name in ["home", "desktop"] {
            preview.create_private_dir(&folder.path().join(name))?;
        }
        if matches!(kind, Kind::Tasks(_)) {
            let source = TaskStore::path_for_config_root(desktop);
            match checked_state_file(&source) {
                Ok(mut input) => {
                    let target = TaskStore::path_for_config_root(&folder.path().join("desktop"));
                    let mut output = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(target)?;
                    io::copy(&mut input, &mut output).context("copy Preview task seed")?;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context("open Preview task seed"),
            }
        }
        Ok(Self {
            folder,
            pin,
            root: preview.root().into(),
            home,
        })
    }

    fn spawn(self, copy: CopyLease, kind: &Kind) -> Result<Running> {
        let scratch = self.folder.path();
        let search_path = match kind {
            Kind::Claude(chat) => chat.search_path.as_slice(),
            Kind::Tasks(_) => &[],
        };
        let path = executable_search_path(&self.home, search_path)?;
        let mut command = Command::new(&copy.binary);
        command.arg("serve");
        let claude = match kind {
            Kind::Tasks(_) => {
                command.arg("--preview-tasks").arg(scratch);
                false
            }
            Kind::Claude(chat) => {
                command
                    .arg("--preview-claude")
                    .arg(&self.root)
                    .arg(&chat.cwd)
                    .arg(&chat.uid);
                true
            }
        };
        command.env_clear();
        command.env(ACCOUNT_HOME, &self.home);
        command
            .env("HOME", scratch.join("home"))
            .env("PATH", path)
            .env("TMPDIR", scratch)
            .env(CONFIG_DIR_ENV, scratch.join("desktop"))
            .env(AGENT_CONFIG, scratch.join("agent"))
            .current_dir(scratch)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true);
        let descriptors = [copy.pin.as_raw_fd(), self.pin.as_raw_fd()];
        // The child's copy and scratch leases survive a restart of its parent.
        unsafe {
            command.pre_exec(move || {
                for fd in descriptors {
                    if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let mut process = command.spawn().context("start verified Preview agent")?;
        // Child::wait closes the stdin handle it owns. Keep this pipe open
        // for the lifetime of the owner stream.
        let stdin = process.stdin.take();
        let group = process.id().context("missing Preview process group")? as i32;
        Ok(Running {
            process,
            stdin,
            group,
            scratch: self,
            claude,
            _copy: copy,
        })
    }
}

struct Running {
    process: Child,
    stdin: Option<ChildStdin>,
    group: i32,
    scratch: Scratch,
    claude: bool,
    _copy: CopyLease,
}

impl Running {
    async fn serve(
        &mut self,
        stopping: &CancellationToken,
        tools: Option<Vec<u8>>,
        tx: &mpsc::Sender<Result<PreviewAgentEndpoint, Status>>,
    ) -> Result<()> {
        let endpoint = tokio::select! {
            result = tokio::time::timeout(STARTUP, self.ready(tools)) => {
                result.context("wait for Preview agent readiness")??
            }
            () = stopping.cancelled() => return Ok(()),
            () = tx.closed() => return Ok(()),
        };
        if tx.send(Ok(endpoint)).await.is_ok() {
            tokio::select! {
                () = stopping.cancelled() => {}
                () = tx.closed() => {}
                result = self.process.wait() => {
                    let status = result.context("wait for Preview agent")?;
                    ensure!(status.success(), "Preview agent exited {status}");
                }
            }
        }
        Ok(())
    }

    async fn ready(&mut self, tools: Option<Vec<u8>>) -> Result<PreviewAgentEndpoint> {
        if let Some(line) = tools {
            self.stdin
                .as_mut()
                .context("missing Preview agent stdin")?
                .write_all(&line)
                .await?;
        }
        let stdout = self
            .process
            .stdout
            .take()
            .context("missing Preview agent stdout")?;
        let mut line = Vec::new();
        BufReader::new(stdout)
            .take(MAX_BOOTSTRAP_LINE as u64)
            .read_until(b'\n', &mut line)
            .await?;
        ensure!(
            line.last() == Some(&b'\n'),
            "missing Preview agent readiness"
        );
        let (address, token_file, workspace_uid) = if self.claude {
            match serde_json::from_slice(&line).context("invalid Claude Preview readiness")? {
                PreviewStartup::Ready(endpoint) => {
                    let uid = uuid::Uuid::parse_str(&endpoint.workspace_uid)?;
                    let expected = self
                        .scratch
                        .root
                        .join("agents")
                        .join(uid.to_string())
                        .join("service/token");
                    ensure!(
                        endpoint.token_file == expected,
                        "Claude Preview token escaped its session root"
                    );
                    (endpoint.addr, expected, uid.to_string())
                }
                PreviewStartup::Failed { error } => bail!("{error}"),
            }
        } else {
            (
                std::str::from_utf8(&line)?.trim().parse::<SocketAddr>()?,
                self.scratch.folder.path().join("agent/token"),
                String::new(),
            )
        };
        ensure!(
            address.ip().is_loopback()
                && address.port() != 0
                && !(8797..=8799).contains(&address.port()),
            "Preview agent must bind an ephemeral loopback port"
        );
        let path = token_file.clone();
        tokio::task::spawn_blocking(move || {
            let token = checked_state_file(&path)?;
            let meta = token.metadata()?;
            ensure!(
                path.canonicalize()? == path
                    && meta.mode() & 0o077 == 0
                    && meta.uid() == unsafe { libc::geteuid() },
                "Preview agent token must be private"
            );
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(PreviewAgentEndpoint {
            address: address.to_string(),
            token_file: token_file
                .to_str()
                .context("Preview token path must be UTF-8")?
                .to_owned(),
            workspace_uid,
        })
    }

    async fn stop(&mut self) -> Result<()> {
        drop(self.stdin.take());
        let stopped = tokio::time::timeout(REAP, self.process.wait()).await;
        self.kill_group();
        if stopped.is_err() {
            self.process.wait().await?;
        } else if let Ok(result) = stopped {
            result?;
        }
        Ok(())
    }

    fn kill_group(&mut self) {
        if self.group != 0 {
            let group = std::mem::take(&mut self.group);
            // The child was created as the leader of this dedicated group.
            let status = unsafe { libc::killpg(group, libc::SIGKILL) };
            if status != 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    eprintln!("[preview] stop child group: {error}");
                }
            }
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.kill_group();
    }
}

struct CopyLease {
    binary: PathBuf,
    pin: File,
    hash: String,
}

fn check_directory(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & 0o022 == 0,
        "unsafe Preview directory {}",
        path.display()
    );
    Ok(())
}

fn create_directory(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => check_directory(path),
        Err(error) => Err(error.into()),
    }
}

fn executable_search_path(home: &Path, requested: &[u8]) -> Result<OsString> {
    ensure!(
        requested.len() <= 128 * 1024 && !requested.contains(&0),
        "Invalid Preview search path"
    );
    let requested = OsString::from_vec(requested.to_vec());
    let mut entries: Vec<_> = std::env::split_paths(&requested)
        .filter(|dir| dir.is_absolute())
        .collect();
    for standard in [
        home.join(".local/bin"),
        home.join(".cargo/bin"),
        "/opt/homebrew/bin".into(),
        "/usr/local/bin".into(),
        "/usr/bin".into(),
        "/bin".into(),
        "/usr/sbin".into(),
        "/sbin".into(),
    ] {
        if !entries.contains(&standard) {
            entries.push(standard);
        }
    }
    Ok(std::env::join_paths(entries)?)
}

fn pin(path: &Path) -> io::Result<File> {
    open_lease(&path.join(".lease"))
}

fn open_lease(path: &Path) -> io::Result<File> {
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(file) => Ok(file),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => checked_state_file(path),
        Err(error) => Err(error),
    }
}

fn lock_scratch_root(root: &Path) -> Result<File> {
    let lease = open_lease(&root.join(SCRATCH_ROOT_LOCK))?;
    lock(&lease, libc::LOCK_EX)?;
    Ok(lease)
}

fn is_copy_name(name: &std::ffi::OsStr) -> bool {
    let name = name.as_encoded_bytes();
    name.len() == 64 && name.iter().all(u8::is_ascii_hexdigit)
}

fn copy_leases_idle(base: &Path) -> Result<bool> {
    for entry in fs::read_dir(base)? {
        let entry = entry?;
        if is_copy_name(&entry.file_name()) && entry.file_type()?.is_dir() {
            let lease = pin(&entry.path())?;
            match lock(&lease, libc::LOCK_EX | libc::LOCK_NB) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(true)
}

fn prune_scratch(root: &Path, legacy_idle: bool) -> Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let scratch = name
            .as_encoded_bytes()
            .strip_prefix(SCRATCH.as_bytes())
            .is_some_and(|suffix| {
                suffix.len() == 6 && suffix.iter().all(u8::is_ascii_alphanumeric)
            });
        if !scratch || !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        check_directory(&path)?;
        match checked_state_file(&path.join(".lease")) {
            Ok(lease) => match lock(&lease, libc::LOCK_EX | libc::LOCK_NB) {
                Ok(()) => fs::remove_dir_all(path)?,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if legacy_idle {
                    fs::remove_dir_all(path)?;
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn lock(file: &File, operation: i32) -> io::Result<()> {
    if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn prune(base: &Path) -> Result<()> {
    check_directory(base)?;
    let mut copies = Vec::new();
    for entry in fs::read_dir(base)? {
        let entry = entry?;
        let name = entry.file_name();
        if is_copy_name(&name) && entry.file_type()?.is_dir() {
            let path = entry.path();
            check_directory(&path)?;
            copies.push((entry.metadata()?.modified()?, path));
        }
    }
    copies.sort_unstable_by(|a, b| b.cmp(a));
    for (_, path) in copies.into_iter().skip(3) {
        let lease = pin(&path)?;
        match lock(&lease, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(()) => fs::remove_dir_all(path)?,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// The child validates Preview again. Its own expected config paths are
/// destinations, so exclude only those exact paths from the protected inputs.
pub(super) fn managed_home(root: &Path) -> Option<(PathBuf, PathBuf)> {
    let scratch = PathBuf::from(std::env::var_os("TMPDIR")?);
    let (prefix, name) = (scratch.parent()?, scratch.file_name()?.to_str()?);
    if !name.starts_with(SCRATCH)
        || !(scratch == root || prefix == root)
        || std::env::var_os(CONFIG_DIR_ENV)? != scratch.join("desktop")
        || std::env::var_os(AGENT_CONFIG)? != scratch.join("agent")
        || std::env::var_os("HOME")? != scratch.join("home")
    {
        return None;
    }
    let home = PathBuf::from(std::env::var_os(ACCOUNT_HOME)?);
    home.is_absolute().then_some((home, scratch))
}

#[cfg(test)]
mod tests;
