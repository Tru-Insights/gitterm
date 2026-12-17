//! Blocking macOS Iced exit and migration checks. Keep the migration lease
//! through the final source read and destination activation.
use gitterm_core::{
    atomic_file::write_atomically,
    codex_exec::{Libproc, Processes},
    loopback::V6_PORT_BANDS,
    state_lock::{self, StateLock},
    tasks::TaskStore,
    worker_process::macos,
    workspace_config::WorkspacesFile,
    workspace_document,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

const SHUTDOWN: &str = ".iced-shutdown.json";
const REQUEST: &str = ".iced-retirement-request.json";
const GATE_LOCK: &str = ".iced-retirement.lock";
const ICED_LIFETIME_LOCK: &str = ".iced-lifetime.lock";
const WAIT_FOR_EXIT: Duration =
    gitterm_core::shutdown::TIMEOUT.saturating_add(Duration::from_secs(5));
const LSOF_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Owner {
    pid: u32,
    start_us: i64,
}

impl Owner {
    fn current(pid: u32) -> Result<Option<Self>, String> {
        Ok(macos::info(pid)?.map(|info| Self {
            pid,
            start_us: info.start_us,
        }))
    }
}

#[derive(Deserialize, Serialize)]
struct Shutdown {
    owner: Owner,
    flushed: bool,
}

/// Iced publishes this while holding its lifetime lock, before normal writes
/// can start. Only the final shutdown barrier can replace it with success.
pub fn record_iced_shutdown(root: &Path, flushed: bool) -> Result<(), String> {
    let pid = std::process::id();
    let owner = Owner::current(pid)?.ok_or("Iced process identity is unavailable")?;
    write_record(&root.join(SHUTDOWN), &Shutdown { owner, flushed })
}

#[derive(Default, Deserialize, Serialize)]
struct QuitRequest {
    owner: Option<Owner>,
    previous_record: Option<Owner>,
    children: Vec<Owner>,
    ports: Vec<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gpui: Option<Owner>,
}

/// Whether this agent process fences `root` (Stage 4 handoff D).
fn agent_fences(root: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        crate::agentd::state_handoff::agent_fences(root)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = root;
        false
    }
}

#[derive(Debug)]
#[must_use = "keep the source locks held through the cutover"]
pub struct IcedQuiescence {
    source: PathBuf,
    locks: Option<SourceLocks>,
    browser_released: bool,
}

#[derive(Debug)]
struct SourceLocks {
    state: StateLock,
    _workspaces: StateLock,
    _tasks: Option<StateLock>,
    _cutover: StateLock,
}

impl IcedQuiescence {
    pub fn source_root(&self) -> &Path {
        &self.source
    }

    pub fn source_identity(&self) -> Option<(u64, u64)> {
        self.locks.as_ref().map(|locks| locks.state.identity())
    }

    pub(crate) fn browser_released(&self) -> bool {
        self.browser_released
    }
}

/// Prove the Iced source is quiescent and fence its cooperating writers.
/// Call on a blocking thread. A missing source is quiescent without a lock.
/// For an existing source, dropping the lease allows legacy writes again.
pub fn acquire(source: &Path) -> Result<IcedQuiescence, String> {
    acquire_with(source, &System, WAIT_FOR_EXIT, None)
        .map_err(|reason| format!("Iced retirement is blocked. {reason}."))
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct OwnedWorker {
    pub task_id: String,
    pub session_id: String,
    pub pid: u32,
    pub birth: String,
}

#[derive(Default)]
pub struct CatalogDrain {
    pub accept_unflushed_iced: bool,
    pub accept_unflushed_gpui: bool,
    pub agent_workers: HashSet<OwnedWorker>,
}

/// Catalog cutover fences legacy desktop writers. The agent supplies the
/// worker identities it owns. .agent-tasks.lock is not part of the catalog lease.
pub fn acquire_for_catalog(
    source: &Path,
    options: &CatalogDrain,
) -> Result<IcedQuiescence, String> {
    // A root this agent fences for Stage 4 already moved its settings into
    // the agent; re-importing its catalog would contend with our own lock.
    if agent_fences(source) {
        return Err(format!(
            "Workspace catalog activation is blocked. This agent already holds {} for its Stage 4 settings.",
            source.display()
        ));
    }
    acquire_with(source, &System, WAIT_FOR_EXIT, Some(options))
        .map_err(|reason| format!("Workspace catalog activation is blocked. {reason}."))
}

/// Inventory only when an exclusive Iced lifetime lease blocks a shared probe.
pub(crate) async fn legacy_writer_pids(root: &Path) -> Result<Vec<u32>, String> {
    let lifetime = root.join(ICED_LIFETIME_LOCK);
    let held = tokio::task::spawn_blocking(move || iced_lifetime_held(&lifetime))
        .await
        .map_err(|error| format!("inspect Iced lifetime lock: {error}"))??;
    if !held {
        return Ok(Vec::new());
    }
    let path = root.join(state_lock::LOCK_FILE);
    let mut command = tokio::process::Command::new("/usr/sbin/lsof");
    command.args(["-Fp", "--"]).arg(&path);
    let output = timed_lsof(command, LSOF_TIMEOUT).await?;
    let mut holders = lock_holders(&path, output)?;
    holders.retain(|&pid| pid != std::process::id());
    Ok(holders)
}

fn iced_lifetime_held(path: &Path) -> Result<bool, String> {
    let file = match state_lock::checked_state_file(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("open Iced lifetime lock: {error}")),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(fs::TryLockError::WouldBlock) => Ok(true),
        Err(fs::TryLockError::Error(error)) => Err(format!("probe Iced lifetime lock: {error}")),
    }
}

async fn timed_lsof(
    mut command: tokio::process::Command,
    timeout: Duration,
) -> Result<std::process::Output, String> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;

    let failed = |error| format!("run lsof inventory: {error}");
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(failed)?;
    let mut stdout_pipe = child.stdout.take().expect("piped stdout");
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let result = tokio::time::timeout(timeout, async {
        tokio::try_join!(
            child.wait(),
            stdout_pipe.read_to_end(&mut stdout),
            stderr_pipe.read_to_end(&mut stderr),
        )
    })
    .await;
    match result {
        Ok(Ok((status, _, _))) => Ok(std::process::Output {
            status,
            stdout,
            stderr,
        }),
        Ok(Err(error)) => Err(failed(error)),
        Err(_) => {
            // Reap the killed probe before the blocking caller drops its runtime.
            let _ = tokio::time::timeout(Duration::from_millis(100), child.kill()).await;
            Err(format!("lsof inventory timed out after {timeout:?}"))
        }
    }
}

fn blocking_lsof(
    command: tokio::process::Command,
    timeout: Duration,
) -> Result<std::process::Output, String> {
    let run = move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("start lsof inventory runtime: {error}"))?;
        runtime.block_on(timed_lsof(command, timeout))
    };
    // A runtime cannot start inside another one, so an async caller's
    // inventory runs on its own thread.
    if tokio::runtime::Handle::try_current().is_err() {
        return run();
    }
    std::thread::Builder::new()
        .name("lsof-inventory".into())
        .spawn(run)
        .map_err(|error| format!("start lsof inventory thread: {error}"))?
        .join()
        .map_err(|_| "lsof inventory thread panicked".to_string())?
}

#[cfg(test)]
pub(crate) use tests::{acquire_catalog_fixture, acquire_catalog_with_browser_fixture};

/// Iced holds this alongside the desktop state lock. GPUI Live also holds
/// the desktop state lock, so that lock alone cannot identify Iced.
pub fn lock_iced_lifetime(root: &Path) -> Result<StateLock, state_lock::LockError> {
    StateLock::acquire_named_in_existing_root(root, ICED_LIFETIME_LOCK)
}

#[must_use = "keep the Iced lifetime proof through legacy session adoption"]
pub struct IcedLifetimeLease {
    _lock: Option<StateLock>,
    _iced_lock: Option<StateLock>,
}

/// Check for Iced without requesting Quit or acquiring the task lock.
/// An active Iced process or an unverified lifetime lock fences adoption.
pub fn try_iced_lifetime_lease(source: &Path) -> Result<Option<IcedLifetimeLease>, String> {
    try_iced_lifetime_lease_with(source, &System)
}

fn try_iced_lifetime_lease_with(
    root: &Path,
    system: &impl Inventory,
) -> Result<Option<IcedLifetimeLease>, String> {
    let Some(lock) = StateLock::try_acquire_shared_in_existing_root(root, ICED_LIFETIME_LOCK)
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    let Some(mut proof) = probe_iced_with(root, system, true)? else {
        return Ok(None);
    };
    proof._iced_lock = Some(lock);
    Ok(Some(proof))
}

/// Check for legacy Iced without asking it to quit. Release the lifetime lock before returning.
pub fn iced_running(root: &Path) -> Result<bool, String> {
    probe_iced_with(root, &System, false).map(|proof| proof.is_none())
}

fn probe_iced_with(
    root: &Path,
    system: &impl Inventory,
    require_lease: bool,
) -> Result<Option<IcedLifetimeLease>, String> {
    // From Stage 4 handoff D this agent holds the desktop lock exclusively
    // as its fence, so the shared probe below would always see it busy. That
    // fence is itself the proof that no Iced or older GPUI holds the root;
    // only a running Iced process is still excluded.
    if require_lease && agent_fences(root) {
        if system.processes()?.iter().any(Process::is_iced) {
            return Ok(None);
        }
        return Ok(Some(IcedLifetimeLease {
            _lock: None,
            _iced_lock: None,
        }));
    }
    let lock = match StateLock::try_acquire_shared_in_existing_root(root, state_lock::LOCK_FILE) {
        Ok(lock) => lock,
        Err(state_lock::LockError::Io { source, .. })
            if !require_lease
                && source.kind() == io::ErrorKind::NotFound
                && !root.try_exists().unwrap_or(true) =>
        {
            None
        }
        Err(error) => return Err(error.to_string()),
    };
    let gpui_candidate = if require_lease && lock.is_none() {
        let holders = system.holders(&root.join(state_lock::LOCK_FILE))?;
        let [pid] = holders.as_slice() else {
            return Ok(None);
        };
        Some(*pid)
    } else {
        None
    };
    let processes = system.processes()?;
    if processes.iter().any(Process::is_iced) {
        return Ok(None);
    }
    // ACP also needs to exclude a concurrent Iced launch across adoption.
    // GPUI Live can own the shared lifetime lock.
    let gpui_holds_lock = gpui_candidate.is_some_and(|pid| {
        processes
            .iter()
            .any(|process| process.pid == pid && process.name() == Some("gitterm-gpui"))
    });
    Ok(
        (!require_lease || lock.is_some() || gpui_holds_lock).then_some(IcedLifetimeLease {
            _lock: lock,
            _iced_lock: None,
        }),
    )
}

#[derive(Debug)]
struct Process {
    uid: u32,
    pid: u32,
    parent: u32,
    executable: PathBuf,
}

impl Process {
    fn name(&self) -> Option<&str> {
        self.executable.file_name()?.to_str()
    }

    fn is_iced(&self) -> bool {
        is_iced_executable(&self.executable)
    }

    fn is_agent_or_gpui(&self) -> bool {
        matches!(self.name(), Some("gitterm-v6-agent" | "gitterm-gpui"))
    }

    fn is_gpui(&self) -> bool {
        self.name() == Some("gitterm-gpui")
    }
}

fn is_iced_executable(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(std::ffi::OsStr::to_str),
        Some("gitterm-v6" | "gitterm-v6-bin" | "GitTerm V6")
    )
}

pub(crate) fn iced_writer_start(pid: u32) -> Result<Option<i64>, String> {
    if !(2..=i32::MAX as u32).contains(&pid) {
        return Ok(None);
    }
    let Some(before) = macos::recorded_launch_info(pid)? else {
        return Ok(None);
    };
    let executable = process_executable(pid);
    if macos::recorded_launch_info(pid)?.is_none_or(|after| after.start_us != before.start_us) {
        return Ok(None);
    }
    Ok(is_iced_executable(&executable?).then_some(before.start_us))
}

#[derive(Clone, Debug)]
struct Listener {
    endpoint: String,
    port: u16,
    pid: u32,
}

trait Inventory {
    fn processes(&self) -> Result<Vec<Process>, String>;
    fn chrome_argv(&self, pid: u32) -> Result<Option<Vec<String>>, String>;
    fn listeners(&self, required_pid: Option<u32>) -> Result<Vec<Listener>, String>;
    fn holders(&self, path: &Path) -> Result<Vec<u32>, String>;
    fn request_quit(&self, process: &Process, owner: Owner) -> Result<(), String>;
}

/// Prove that no Iced executable is running, without contacting processes
/// or opening a legacy state root.
pub fn ensure_not_running() -> Result<(), String> {
    ensure_not_running_with(&System)
}

fn ensure_not_running_with(system: &impl Inventory) -> Result<(), String> {
    if let Some(process) = system.processes()?.iter().find(|process| process.is_iced()) {
        return Err(format!("Iced PID {} is still running", process.pid));
    }
    Ok(())
}

/// Wait for a normal Iced exit before installing on macOS. A GPUI or agent
/// process can keep its locks and listeners. Only the data migration takes an
/// exclusive lease and verifies the shutdown receipt and remaining workers.
pub fn quit_for_install(source: &Path) -> Result<(), String> {
    quit_for_install_with(source, &System, WAIT_FOR_EXIT)
}

fn quit_for_install_with(
    source: &Path,
    system: &impl Inventory,
    timeout: Duration,
) -> Result<(), String> {
    fn quit(source: &Path, system: &impl Inventory, timeout: Duration) -> Result<(), String> {
        let before = system.processes()?;
        let mut iced = before.iter().filter(|process| process.is_iced());
        if let Some(process) = iced.next() {
            let source = state_lock::resolve_root(source)
                .map_err(|error| format!("resolve legacy root {}: {error}", source.display()))?;
            let (owner, _) = verify_owner(&source, system, process, iced.next())?;
            request_normal_quit(system, process, owner, timeout)?;
            ensure_not_running_with(system)?;
        }
        Ok(())
    }

    quit(source, system, timeout).map_err(|reason| {
        format!("Iced retirement is blocked. {reason}. Quit GitTerm V6 normally and retry the installer.")
    })
}

fn verify_owner(
    source: &Path,
    system: &impl Inventory,
    process: &Process,
    other: Option<&Process>,
) -> Result<(Owner, Option<Shutdown>), String> {
    let owner = Owner::current(process.pid)?
        .ok_or_else(|| format!("Iced PID {} exited during discovery", process.pid))?;
    if let Some(other) = other {
        return Err(format!(
            "multiple Iced processes (PIDs {} and {}); quit them normally",
            process.pid, other.pid
        ));
    }
    // SAFETY: getuid only reads the calling process's UID.
    let own_uid = unsafe { libc::getuid() };
    if process.uid != own_uid {
        return Err(format!(
            "Iced PID {} belongs to UID {}",
            process.pid, process.uid
        ));
    }
    let record = read_record::<Shutdown>(&source.join(SHUTDOWN)).map_err(|error| {
        format!(
            "could not verify source ownership for Iced PID {}: {error}",
            owner.pid
        )
    })?;
    let known = record.as_ref().is_some_and(|record| record.owner == owner);
    if !known
        && !system
            .holders(&source.join(state_lock::LOCK_FILE))
            .map_err(|error| {
                format!(
                    "could not verify lock owner for Iced PID {}: {error}",
                    owner.pid
                )
            })?
            .contains(&owner.pid)
    {
        return Err(format!(
            "Iced PID {} has an unverified source root; quit it normally",
            owner.pid
        ));
    }
    Ok((owner, record))
}

fn request_normal_quit(
    system: &impl Inventory,
    process: &Process,
    owner: Owner,
    timeout: Duration,
) -> Result<(), String> {
    system.request_quit(process, owner).map_err(|error| {
        format!(
            "could not request normal Quit from Iced PID {}: {error}; quit it from its menu",
            owner.pid
        )
    })?;
    wait_for_exit(owner, timeout)
}

fn catalog_source_processes<'a>(
    source: &Path,
    system: &impl Inventory,
    processes: &'a [Process],
) -> Result<Vec<&'a Process>, String> {
    let path = source.join(state_lock::LOCK_FILE);
    let holders = match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() && meta.nlink() == 1 => system.holders(&path)?,
        Ok(_) => return Err(format!("unverified legacy lock {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(format!("verify legacy lock {}: {error}", path.display())),
    };
    let recorded = read_record::<Shutdown>(&source.join(SHUTDOWN))?.map(|record| record.owner);
    let mut verified = Vec::new();
    for process in processes.iter().filter(|process| process.is_iced()) {
        if holders.contains(&process.pid)
            || (recorded.is_some_and(|owner| owner.pid == process.pid)
                && Owner::current(process.pid)? == recorded)
        {
            verified.push(process);
        }
    }
    Ok(verified)
}

fn acquire_with(
    source: &Path,
    system: &impl Inventory,
    timeout: Duration,
    catalog: Option<&CatalogDrain>,
) -> Result<IcedQuiescence, String> {
    let source = state_lock::resolve_root(source)
        .map_err(|error| format!("resolve legacy root {}: {error}", source.display()))?;
    let initial = match fs::symlink_metadata(&source) {
        Ok(meta) if meta.is_dir() => (meta.dev(), meta.ino()),
        Ok(_) => {
            return Err(format!(
                "legacy root {} is not a directory",
                source.display()
            ))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(IcedQuiescence {
                source,
                locks: None,
                browser_released: true,
            });
        }
        Err(error) => return Err(format!("verify legacy root {}: {error}", source.display())),
    };
    let cutover = lock(&source, GATE_LOCK, system)?;
    if cutover.identity() != initial {
        return Err(format!(
            "legacy root {} changed while acquiring locks",
            source.display()
        ));
    }
    let request_path = source.join(REQUEST);
    let required_listener_pid = catalog.map(|_| std::process::id());
    let before = system.processes()?;
    let iced = if catalog.is_some() {
        catalog_source_processes(&source, system, &before)?
    } else {
        before.iter().filter(|process| process.is_iced()).collect()
    };
    let mut iced = iced.into_iter();
    if let Some(process) = iced.next() {
        let (owner, record) = verify_owner(&source, system, process, iced.next())?;
        let mut request: QuitRequest = read_record(&request_path)?.unwrap_or_default();
        for child in descendants(&before, owner.pid) {
            if let Some(identity) = Owner::current(child)? {
                if !request.children.contains(&identity) {
                    request.children.push(identity);
                }
            }
        }
        for listener in system.listeners(required_listener_pid)? {
            if listener.pid == owner.pid && !request.ports.contains(&listener.port) {
                request.ports.push(listener.port);
            }
        }
        request.owner = Some(owner);
        request.previous_record = record.map(|record| record.owner);
        // Keep the receipt and worker evidence observed while Iced was running.
        write_record(&request_path, &request)?;
        if catalog.is_some() {
            return Err(format!(
                "Iced PID {} still owns this source. Quit GitTerm V6 normally and retry activation",
                owner.pid
            ));
        }
        request_normal_quit(system, process, owner, timeout)?;
    }

    if catalog.is_some() {
        check_catalog_gpui(&source, system)?;
    }
    let state = lock(&source, state_lock::LOCK_FILE, system)?;
    let tasks = catalog
        .is_none()
        .then(|| lock(&source, state_lock::TASK_LOCK_FILE, system))
        .transpose()?;
    let workspaces = lock(&source, workspace_document::LOCK_FILE, system)?;
    let meta = fs::metadata(&source)
        .map_err(|error| format!("verify legacy root {}: {error}", source.display()))?;
    let identity = (meta.dev(), meta.ino());
    if [&cutover, &state, &workspaces]
        .into_iter()
        .chain(tasks.iter())
        .any(|lock| lock.identity() != identity)
    {
        return Err(format!(
            "legacy root {} changed while acquiring locks",
            source.display()
        ));
    }

    let after = system.processes()?;
    let listeners = system.listeners(required_listener_pid)?;
    let request: QuitRequest = read_record(&request_path)?.unwrap_or_default();
    verify_iced_listeners(&request, &after, &listeners)?;
    if let Some(process) = after
        .iter()
        .find(|process| catalog.is_none() && process.is_iced())
    {
        return Err(format!("Iced PID {} is still running", process.pid));
    }
    if let Some(options) = catalog {
        // The source lifetime lock fences new cooperating desktop writers.
        if let Some(owner) = request.owner {
            wait_for_exit(owner, timeout)?;
        }
        if let Some(owner) = request.gpui {
            wait_for_exit(owner, timeout)?;
        }
        if fs::symlink_metadata(source.join(".gpui-shutdown-pending"))
            .map(|_| true)
            .or_else(|error| {
                if error.kind() == io::ErrorKind::NotFound {
                    Ok(false)
                } else {
                    Err(error)
                }
            })
            .map_err(|error| format!("verify GPUI shutdown marker: {error}"))?
            && !options.accept_unflushed_gpui
        {
            return Err("GPUI has an unresolved shutdown; quit the legacy GPUI normally and retry, or acknowledge its last saved workspace state".into());
        }
    }
    verify_flush(&source, &request, catalog)?;
    verify_workers(&source, &request, &after, catalog)?;
    let browser_released = match verify_profile(&source, system, &listeners) {
        Ok(()) => true,
        // Catalog activation can back up the rest of the source without Chrome.
        Err(_) if catalog.is_some() => false,
        Err(error) => return Err(error),
    };

    if request.owner.is_some() || request.gpui.is_some() {
        fs::remove_file(&request_path).map_err(|error| {
            format!(
                "clear satisfied quit request {}: {error}",
                request_path.display()
            )
        })?;
    }
    Ok(IcedQuiescence {
        source,
        browser_released,
        locks: Some(SourceLocks {
            state,
            _workspaces: workspaces,
            _tasks: tasks,
            _cutover: cutover,
        }),
    })
}

fn check_catalog_gpui(source: &Path, system: &impl Inventory) -> Result<(), String> {
    let processes = system.processes()?;
    let mut desktops = processes
        .iter()
        .filter(|process| process.is_gpui())
        .peekable();
    let path = source.join(state_lock::LOCK_FILE);
    if desktops.peek().is_none() || !path.try_exists().map_err(|e| e.to_string())? {
        return Ok(());
    }
    let holders = system.holders(&path)?;
    let mut matches = desktops.filter(|process| holders.contains(&process.pid));
    let Some(process) = matches.next() else {
        return Ok(());
    };
    // SAFETY: getuid only reads the calling process's UID.
    if matches.next().is_some() || process.uid != unsafe { libc::getuid() } {
        return Err("legacy GPUI writer identity is unverified; quit its owner normally".into());
    }
    let owner = Owner::current(process.pid)?.ok_or_else(|| {
        format!(
            "GPUI PID {} exited during discovery; retry activation",
            process.pid
        )
    })?;
    let path = source.join(REQUEST);
    let mut request: QuitRequest = read_record(&path)?.unwrap_or_default();
    request.gpui = Some(owner);
    for child in descendants(&processes, owner.pid) {
        if let Some(identity) = Owner::current(child)? {
            if !request.children.contains(&identity) {
                request.children.push(identity);
            }
        }
    }
    write_record(&path, &request)?;
    Err(format!(
        "Legacy GPUI PID {} still owns this source. Quit GitTerm GPUI normally and retry activation",
        owner.pid
    ))
}

fn verify_iced_listeners(
    request: &QuitRequest,
    processes: &[Process],
    listeners: &[Listener],
) -> Result<(), String> {
    let Some(owner) = request.owner else {
        return Ok(());
    };
    let process = processes.iter().find(|process| process.pid == owner.pid);
    if owner.pid == std::process::id()
        || process.is_none_or(|process| process.is_agent_or_gpui() || !process.is_iced())
    {
        return Ok(());
    }
    if let Some(listener) = listeners.iter().find(|listener| {
        listener.pid == owner.pid
            && (V6_PORT_BANDS.contains(&listener.port) || request.ports.contains(&listener.port))
    }) {
        if Owner::current(owner.pid)? == Some(owner) {
            return Err(format!(
                "old listener {} is held by Iced PID {}; close its owner",
                listener.endpoint, owner.pid
            ));
        }
    }
    Ok(())
}

fn descendants(processes: &[Process], parent: u32) -> Vec<u32> {
    let mut by_parent = HashMap::<_, Vec<_>>::new();
    for process in processes {
        by_parent
            .entry(process.parent)
            .or_default()
            .push(process.pid);
    }
    let mut pending = vec![parent];
    let mut seen = HashSet::from([parent]);
    let mut descendants = Vec::new();
    while let Some(pid) = pending.pop() {
        for child in by_parent.remove(&pid).unwrap_or_default() {
            if seen.insert(child) {
                descendants.push(child);
                pending.push(child);
            }
        }
    }
    descendants
}

fn wait_for_exit(owner: Owner, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    while Owner::current(owner.pid)? == Some(owner) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "Iced PID {} has not exited; finish its normal Quit and wait for its saves",
                owner.pid
            ));
        }
        std::thread::sleep(remaining.min(Duration::from_millis(100)));
    }
    Ok(())
}

fn lock(source: &Path, name: &str, system: &impl Inventory) -> Result<StateLock, String> {
    StateLock::acquire_named_in_existing_root(source, name).map_err(|error| {
        let path = source.join(name);
        if matches!(error, state_lock::LockError::Busy { .. }) {
            let owners = match system.holders(&path) {
                Ok(pids) if !pids.is_empty() => format!("open by PIDs {pids:?}"),
                _ => "owner unverified".into(),
            };
            return format!(
                "legacy lock {} is busy ({owners}); quit its owner",
                path.display()
            );
        }
        format!("verify legacy lock {}: {error}", path.display())
    })
}

fn verify_flush(
    source: &Path,
    request: &QuitRequest,
    catalog: Option<&CatalogDrain>,
) -> Result<(), String> {
    let status = read_record::<Shutdown>(&source.join(SHUTDOWN))?;
    // Older Iced builds have no receipt. The caller has already checked
    // that Iced exited and acquired its lifetime and store locks.
    if status.is_none() && request.previous_record.is_none() {
        return Ok(());
    }
    let Some(expected) = request
        .owner
        .or_else(|| status.as_ref().map(|status| status.owner))
    else {
        return Ok(());
    };
    let verified = status.is_some_and(|status| {
        status.flushed
            && (status.owner == expected || Some(status.owner) != request.previous_record)
    });
    if verified || catalog.is_some_and(|options| options.accept_unflushed_iced) {
        Ok(())
    } else {
        let recovery = if catalog.is_some() {
            ", then retry activation. If Iced cannot flush, explicitly accept importing its last saved disk state"
        } else {
            ""
        };
        Err(format!(
            "Iced PID {} has no verified shutdown flush for {}; reopen a compatible Iced build on that root and quit normally after resolving save errors{recovery}",
            expected.pid,
            source.display()
        ))
    }
}

fn verify_workers(
    source: &Path,
    request: &QuitRequest,
    processes: &[Process],
    catalog: Option<&CatalogDrain>,
) -> Result<(), String> {
    let desktop = if request.gpui.is_some() {
        "legacy desktop"
    } else {
        "Iced"
    };
    for owner in &request.children {
        if Owner::current(owner.pid)? == Some(*owner) {
            return Err(format!(
                "{desktop} child PID {} is still running; close it normally",
                owner.pid
            ));
        }
    }
    let task_path = TaskStore::path_for_config_root(source);
    match fs::symlink_metadata(&task_path) {
        Ok(meta) if meta.is_file() && meta.nlink() == 1 => {}
        Ok(_) => {
            return Err(format!(
                "unverified task store file {}",
                task_path.display()
            ))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "verify task store {}: {error}",
                task_path.display()
            ))
        }
    }
    let store = TaskStore::load(task_path)
        .map_err(|error| format!("verify legacy task workers: {error}"))?;
    let pids: HashSet<_> = processes.iter().map(|process| process.pid).collect();
    for task in store.tasks() {
        for session in &task.sessions {
            if let Some(identity) = &session.launch_identity {
                if catalog.is_some_and(|options| {
                    options.agent_workers.contains(&OwnedWorker {
                        task_id: task.task_id.clone(),
                        session_id: session.task_session_id.clone(),
                        pid: identity.pid,
                        birth: identity.birth.clone(),
                    })
                }) {
                    continue;
                }
                let start_us = identity
                    .birth
                    .parse::<i64>()
                    .ok()
                    .filter(|start| *start > 0);
                if identity.pid <= 1 || identity.pid > i32::MAX as u32 || start_us.is_none() {
                    return Err(format!(
                        "unverified worker {} (task {}, PID {})",
                        session.task_session_id, task.task_id, identity.pid
                    ));
                }
                if pids.contains(&identity.pid)
                    && Owner::current(identity.pid)?
                        .is_some_and(|owner| Some(owner.start_us) == start_us)
                {
                    return Err(format!(
                        "worker {} (task {}, PID {}) is still running; close it normally",
                        session.task_session_id, task.task_id, identity.pid
                    ));
                }
            }
        }
    }
    if let Some(document) = read_record::<WorkspacesFile<String>>(
        &source.join(gitterm_core::workspace_document::LEGACY_WORKSPACES_FILE),
    )? {
        for workspace in document.workspaces {
            if let Some(tab) = workspace
                .tabs
                .iter()
                .find(|tab| tab.worker_shutdown_refused)
            {
                return Err(format!(
                    "unverified worker in workspace {} (task {}, session {}); resolve the worker in Iced and quit normally",
                    workspace.name,
                    tab.task_id.as_deref().unwrap_or("unknown"),
                    tab.task_session_id.as_deref().unwrap_or("unknown")
                ));
            }
        }
    }
    Ok(())
}

fn verify_profile(
    source: &Path,
    system: &impl Inventory,
    listeners: &[Listener],
) -> Result<(), String> {
    let profile = source.join("browser-profile");
    let profile_id = match fs::symlink_metadata(&profile) {
        Ok(meta) if meta.is_dir() => (meta.dev(), meta.ino()),
        Ok(_) => {
            return Err(format!(
                "unverified browser profile directory {}",
                profile.display()
            ))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "verify browser profile {}: {error}",
                profile.display()
            ))
        }
    };
    let lock = profile.join("SingletonLock");
    match fs::read_link(&lock) {
        Ok(target) => {
            let pid = target
                .to_str()
                .and_then(|name| name.rsplit_once('-'))
                .and_then(|(_, pid)| pid.parse::<u32>().ok())
                .filter(|pid| *pid > 1 && *pid <= i32::MAX as u32)
                .ok_or_else(|| format!("unverified browser profile owner in {}", lock.display()))?;
            if is_profile_chrome(profile_id, system, pid)? {
                return Err(format!(
                    "browser profile {} has live Chrome owner PID {pid}; close the browser normally",
                    profile.display()
                ));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "verify browser profile owner at {}: {error}",
                lock.display()
            ))
        }
    }

    let port_path = profile.join("DevToolsActivePort");
    let port = match read_regular(&port_path) {
        Ok(Some(contents)) => std::str::from_utf8(&contents)
            .ok()
            .and_then(|contents| contents.lines().next())
            .and_then(|port| port.parse::<u16>().ok())
            .filter(|port| *port > 0)
            .map(Some)
            .ok_or_else(|| {
                format!(
                    "unverified browser debug endpoint in {}",
                    port_path.display()
                )
            }),
        Ok(None) => Ok(None),
        Err(error) => Err(format!(
            "read browser debug endpoint {}: {error}",
            port_path.display()
        )),
    }?;
    for listener in listeners
        .iter()
        .filter(|listener| Some(listener.port) == port)
    {
        if is_profile_chrome(profile_id, system, listener.pid)? {
            return Err(format!(
                "browser profile {} still has a Chrome listener at {} (PID {}); close the browser normally",
                profile.display(), listener.endpoint, listener.pid
            ));
        }
    }
    Ok(())
}

fn is_profile_chrome(
    profile_id: (u64, u64),
    system: &impl Inventory,
    pid: u32,
) -> Result<bool, String> {
    if pid <= 1 || pid > i32::MAX as u32 {
        return Ok(false);
    }
    // The managed Chrome launcher sets one argv item with the complete path.
    // Read it directly so a profile path with spaces keeps its boundaries.
    let Some(argv) = system.chrome_argv(pid)? else {
        return Ok(false);
    };
    Ok(argv
        .iter()
        .skip(1)
        .take_while(|arg| arg.as_str() != "--")
        .filter_map(|arg| arg.strip_prefix("--user-data-dir="))
        .last()
        .filter(|path| Path::new(path).is_absolute())
        .is_some_and(|path| {
            fs::metadata(path).is_ok_and(|meta| (meta.dev(), meta.ino()) == profile_id)
        }))
}

fn read_record<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, String> {
    match read_regular(path) {
        Ok(Some(bytes)) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| format!("decode {}: {error}", path.display())),
        Ok(None) => Ok(None),
        Err(error) => Err(format!("read {}: {error}", path.display())),
    }
}

fn read_regular(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let mut file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(io::Error::other("expected a regular file with one link"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

fn write_record(path: &Path, record: &impl Serialize) -> Result<(), String> {
    let bytes = serde_json::to_vec(record)
        .map_err(|error| format!("encode {}: {error}", path.display()))?;
    write_atomically(path, &bytes)?;
    // Flush the contents and rename before exposing startup or sending Quit.
    fs::File::open(path)
        .and_then(|file| file.sync_all())
        .and_then(|()| fs::File::open(path.parent().unwrap())?.sync_all())
        .map_err(|error| format!("sync {}: {error}", path.display()))
}

struct System;

/// An older Live GPUI can hold its lifetime lease outside the desktop root
/// and keep writing that root after it disconnects. Inspect descriptors of
/// GPUI processes without opening their files or reading their environment.
#[cfg(not(test))]
pub(crate) fn old_connection_writer(timeout: Duration) -> Result<bool, String> {
    let deadline = Instant::now() + timeout;
    let mut command = tokio::process::Command::new("/bin/ps");
    command
        .args(["-ww", "-axo", "uid=,pid=,ppid=,comm="])
        .env("LC_ALL", "C");
    let processes = blocking_lsof(command, timeout)?;
    if !processes.status.success() || !processes.stderr.is_empty() || processes.stdout.is_empty() {
        return Err("could not verify the GitTerm process inventory".into());
    }
    let processes = std::str::from_utf8(&processes.stdout)
        .map_err(|_| "could not decode the GitTerm process inventory")?;
    let mut pids = Vec::new();
    for line in processes.lines() {
        let process = parse_process(line).ok_or("unrecognized GitTerm process inventory")?;
        if process.is_gpui() {
            pids.push(process.pid.to_string());
        }
    }
    if pids.is_empty() {
        return Ok(false);
    }
    let mut command = tokio::process::Command::new("/usr/sbin/lsof");
    command.args(["-nP", "-p", &pids.join(","), "-F0pn"]);
    let remaining = deadline.saturating_duration_since(Instant::now());
    let output = blocking_lsof(command, remaining)?;
    if !output.stderr.is_empty() || !matches!(output.status.code(), Some(0 | 1)) {
        return Err("could not verify the older GitTerm lifetime leases".into());
    }
    Ok(old_gpui_lease_in_inventory(&output.stdout))
}

pub(crate) fn old_gpui_lease_in_inventory(output: &[u8]) -> bool {
    use gitterm_core::stage4::CONNECTIONS_CLIENT_LEASE;

    let mut lifetime_roots = Vec::new();
    let mut connections_roots = Vec::new();
    for field in output.split(|byte| *byte == 0) {
        match field.strip_prefix(b"\n").unwrap_or(field) {
            [b'p', ..] => {
                if lifetime_roots
                    .iter()
                    .any(|root| !connections_roots.contains(root))
                {
                    return true;
                }
                lifetime_roots.clear();
                connections_roots.clear();
            }
            [b'n', path @ ..] => {
                let path = path.strip_suffix(b" (deleted)").unwrap_or(path);
                if let Some(index) = path.iter().rposition(|byte| *byte == b'/') {
                    let (root, name) = (&path[..index], &path[index + 1..]);
                    if name == state_lock::LOCK_FILE.as_bytes() {
                        lifetime_roots.push(root);
                    } else if name == CONNECTIONS_CLIENT_LEASE.as_bytes() {
                        connections_roots.push(root);
                    }
                }
            }
            _ => {}
        }
    }
    lifetime_roots
        .iter()
        .any(|root| !connections_roots.contains(root))
}

impl Inventory for System {
    fn processes(&self) -> Result<Vec<Process>, String> {
        let output = command_output("/bin/ps", &["-ww", "-axo", "uid=,pid=,ppid=,comm="])?;
        if output.is_empty() {
            return Err("empty process inventory".into());
        }
        output
            .lines()
            .map(|line| parse_process(line).ok_or("unrecognized process inventory row".into()))
            .collect()
    }

    fn chrome_argv(&self, pid: u32) -> Result<Option<Vec<String>>, String> {
        let Some(process) = macos::recorded_launch_info(pid)? else {
            return Ok(None);
        };
        if !crate::browser_control::is_chrome_process(pid) {
            return Ok(None);
        }
        let argv = Libproc.argv(pid);
        if macos::recorded_launch_info(pid)?
            .is_none_or(|current| current.start_us != process.start_us)
        {
            return Ok(None);
        }
        argv.map(Some)
    }

    fn listeners(&self, required_pid: Option<u32>) -> Result<Vec<Listener>, String> {
        let netstat = command_output("/usr/sbin/netstat", &["-anv", "-p", "tcp"])?;
        listener_inventory(&netstat, required_pid, || {
            let mut command = tokio::process::Command::new("/usr/sbin/lsof");
            command.args(["-nP", "-iTCP", "-sTCP:LISTEN", "-Fpn"]);
            let output = blocking_lsof(command, LSOF_TIMEOUT)?;
            if !output.stderr.is_empty() || !matches!(output.status.code(), Some(0 | 1)) {
                return Err(format!("lsof TCP inventory failed ({})", output.status));
            }
            let rows = std::str::from_utf8(&output.stdout)
                .map_err(|error| format!("decode lsof TCP inventory: {error}"))?;
            parse_lsof_listeners(rows)
        })
    }

    fn holders(&self, path: &Path) -> Result<Vec<u32>, String> {
        let mut command = tokio::process::Command::new("/usr/sbin/lsof");
        command.args(["-Fp", "--"]).arg(path);
        let output = blocking_lsof(command, LSOF_TIMEOUT)
            .map_err(|error| format!("inventory owners of {}: {error}", path.display()))?;
        lock_holders(path, output)
    }

    fn request_quit(&self, process: &Process, owner: Owner) -> Result<(), String> {
        native_quit(process, owner)
    }
}

fn lock_holders(path: &Path, output: std::process::Output) -> Result<Vec<u32>, String> {
    // lsof exits 1 when the file exists but has no open descriptors.
    if !output.stderr.is_empty() || !matches!(output.status.code(), Some(0 | 1)) {
        return Err(format!(
            "could not inventory owners of {} ({})",
            path.display(),
            output.status
        ));
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.starts_with('f'))
        .map(|line| {
            line.strip_prefix('p')
                .and_then(|pid| pid.parse().ok())
                .ok_or_else(|| format!("unrecognized owner inventory for {}", path.display()))
        })
        .collect()
}

fn command_output(program: &str, args: &[&str]) -> Result<String, String> {
    let output = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .map_err(|error| format!("run {program}: {error}"))?;
    if !output.status.success() || !output.stderr.is_empty() {
        return Err(format!(
            "{program} inventory failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout).map_err(|error| format!("decode {program} inventory: {error}"))
}

fn parse_process(line: &str) -> Option<Process> {
    let mut rest = line.trim_start();
    let mut number = || {
        let (value, tail) = rest.split_once(char::is_whitespace)?;
        rest = tail.trim_start();
        value.parse::<i64>().ok()
    };
    // ps prints UIDs above i32::MAX as negative numbers: "nobody"
    // (4294967294) appears as -2, so read the value as a 32-bit uid_t.
    let uid = number()?;
    let uid = u32::try_from(uid)
        .ok()
        .or_else(|| i32::try_from(uid).ok().map(|uid| uid as u32))?;
    Some(Process {
        uid,
        pid: u32::try_from(number()?).ok()?,
        parent: u32::try_from(number()?).ok()?,
        executable: PathBuf::from(rest),
    })
}

fn listener_inventory(
    netstat: &str,
    required_pid: Option<u32>,
    fallback: impl FnOnce() -> Result<Vec<Listener>, String>,
) -> Result<Vec<Listener>, String> {
    if netstat.is_empty() {
        // macOS 27.2.1 returns zero TCP inventory bytes from netstat when a
        // process ancestor is not Apple-signed. lsof inventories descriptors.
        static LOG_EMPTY_NETSTAT: std::sync::Once = std::sync::Once::new();
        LOG_EMPTY_NETSTAT.call_once(|| {
            eprintln!("[Iced retirement] netstat bytes=0; using lsof TCP inventory");
        });
        let listeners = fallback()?;
        if listeners.is_empty() {
            return Err("lsof returned an empty TCP listener inventory".into());
        }
        if let Some(pid) = required_pid.filter(|pid| !listeners.iter().any(|row| row.pid == *pid)) {
            return Err(format!(
                "lsof TCP listener inventory is missing agent PID {pid}"
            ));
        }
        return Ok(listeners);
    }
    let result = parse_listeners(netstat);
    if let Err(error) = &result {
        let prefix: Vec<_> = netstat
            .lines()
            .take(2)
            .map(|line| match line {
                "Active Internet connections (including servers)" => line,
                line if line.starts_with("Proto Recv-Q Send-Q") && line.len() <= 256 => line,
                _ => "<redacted>",
            })
            .collect();
        eprintln!(
            "[Iced retirement] {error}; netstat bytes={} first lines={prefix:?}",
            netstat.len()
        );
    }
    result
}

fn parse_lsof_listeners(rows: &str) -> Result<Vec<Listener>, String> {
    let mut pid = None;
    let mut listeners = Vec::new();
    let invalid = || "unrecognized lsof TCP listener inventory".to_string();
    for line in rows.lines() {
        if let Some(owner) = line.strip_prefix('p') {
            pid = Some(owner.parse().map_err(|_| invalid())?);
        } else if let Some(endpoint) = line.strip_prefix('n') {
            let (_, port) = endpoint.rsplit_once(':').ok_or_else(invalid)?;
            listeners.push(Listener {
                pid: pid.ok_or_else(invalid)?,
                port: port.parse().map_err(|_| invalid())?,
                endpoint: endpoint.into(),
            });
        } else if !line.starts_with('f') {
            return Err(invalid());
        }
    }
    Ok(listeners)
}

fn parse_listeners(netstat: &str) -> Result<Vec<Listener>, String> {
    let mut lines = netstat.lines();
    let Some(header) = lines.find(|line| line.starts_with("Proto ")) else {
        return Err("missing macOS TCP inventory header".into());
    };
    // Current netstat writes a process name and PID together. Read from the
    // right so a space in the process name does not shift the owner column.
    let fields: Vec<_> = header.split_whitespace().collect();
    let owner_column = fields
        .iter()
        .rev()
        .position(|column| matches!(*column, "process:pid" | "pid"))
        .ok_or("missing owner column in macOS TCP inventory")?;
    lines
        .filter_map(|line| {
            let columns: Vec<_> = line.split_whitespace().collect();
            if columns.get(5) != Some(&"LISTEN") {
                return None;
            }
            let listener = (|| {
                let owner = columns.iter().rev().nth(owner_column)?;
                let pid = owner.rsplit_once(':').map_or(*owner, |(_, pid)| pid);
                Some(Listener {
                    endpoint: columns[3].into(),
                    port: columns[3].rsplit_once('.')?.1.parse().ok()?,
                    pid: u32::try_from(pid.parse::<i32>().ok()?).unwrap_or(0),
                })
            })();
            Some(listener.ok_or("unrecognized macOS TCP listening endpoint".into()))
        })
        .collect()
}

fn process_executable(pid: u32) -> Result<PathBuf, String> {
    use std::{ffi::CStr, os::unix::ffi::OsStrExt};

    // SAFETY: a writable PROC_PIDPATHINFO_MAXSIZE buffer is supplied. Only
    // use the result after checking success and the terminating NUL.
    let mut buffer = [0u8; 4096];
    let raw_pid = i32::try_from(pid).map_err(|error| error.to_string())?;
    if unsafe { libc::proc_pidpath(raw_pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) } <= 0
    {
        return Err(format!(
            "verify legacy desktop executable for PID {pid}: {}",
            io::Error::last_os_error()
        ));
    }
    let actual = CStr::from_bytes_until_nul(&buffer).map_err(|error| error.to_string())?;
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(
        actual.to_bytes(),
    )))
}

fn native_quit(process: &Process, owner: Owner) -> Result<(), String> {
    use objc2::{class, msg_send, msg_send_id, rc::autoreleasepool, runtime::AnyObject};

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    let pid = i32::try_from(owner.pid).map_err(|error| error.to_string())?;
    let actual = process_executable(owner.pid)?;
    if !(process.is_iced() || process.is_gpui())
        || fs::canonicalize(actual)
            .ok()
            .zip(fs::canonicalize(&process.executable).ok())
            .is_none_or(|(actual, observed)| actual != observed)
    {
        return Err("legacy desktop executable identity is unverified".into());
    }
    autoreleasepool(|_| {
        // SAFETY: NSRunningApplication's documented class method and
        // instance methods are thread-safe. The retained object is tied to
        // that application instance rather than a reused numeric PID.
        unsafe {
            let app: Option<objc2::rc::Retained<AnyObject>> = msg_send_id![class!(NSRunningApplication), runningApplicationWithProcessIdentifier: pid];
            let app = app.ok_or("the process is not registered for native Quit")?;
            let app_pid: libc::pid_t = msg_send![&*app, processIdentifier];
            if app_pid != pid || Owner::current(owner.pid)? != Some(owner) {
                return Err("legacy desktop process identity changed".into());
            }
            let sent: objc2::runtime::Bool = msg_send![&*app, terminate];
            if !sent.as_bool() {
                return Err("macOS declined the normal Quit request".into());
            }
            Ok(())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        io::{BufRead, BufReader, Write},
        process::{Child, Stdio},
    };

    fn acquire_iced_fixture(
        source: &Path,
        system: &impl Inventory,
        timeout: Duration,
    ) -> Result<IcedQuiescence, String> {
        acquire_with(source, system, timeout, None)
    }

    pub(crate) fn acquire_catalog_fixture(source: &Path) -> Result<IcedQuiescence, String> {
        acquire_with(
            source,
            &Fixture::default(),
            Duration::ZERO,
            Some(&CatalogDrain::default()),
        )
    }

    pub(crate) fn acquire_catalog_with_browser_fixture(
        source: &Path,
    ) -> Result<IcedQuiescence, String> {
        let profile = source.join("browser-profile");
        let mut inventory = Fixture::default();
        inventory.chrome_pid = Some(std::process::id());
        inventory.argv.extend([
            "Chromium".into(),
            format!("--user-data-dir={}", profile.display()),
        ]);
        acquire_with(
            source,
            &inventory,
            Duration::ZERO,
            Some(&CatalogDrain::default()),
        )
    }

    #[test]
    fn catalog_keeps_agent_task_lock_and_fences_source_writers() {
        let root = tempfile::tempdir().unwrap();
        let _agent_task_lock =
            StateLock::acquire_named(root.path(), state_lock::TASK_LOCK_FILE).unwrap();
        let lease = acquire_catalog_fixture(root.path()).unwrap();
        for name in [
            GATE_LOCK,
            state_lock::LOCK_FILE,
            workspace_document::LOCK_FILE,
        ] {
            assert!(StateLock::try_acquire(root.path(), name).unwrap().is_none());
        }
        drop(lease);
        assert!(
            StateLock::try_acquire(root.path(), workspace_document::LOCK_FILE)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn tru150_catalog_can_activate_while_chrome_holds_the_desktop_profile() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("browser-profile");
        fs::create_dir(&profile).unwrap();
        let singleton = profile.join("SingletonLock");
        let pid = std::process::id();
        let lock_target = format!("fixture-host-{pid}");
        std::os::unix::fs::symlink(&lock_target, &singleton).unwrap();
        let while_open = acquire_catalog_with_browser_fixture(root.path()).map(|lease| {
            assert!(!lease.browser_released());
        });
        assert_eq!(fs::read_link(singleton).unwrap(), Path::new(&lock_target));
        let released = acquire_catalog_fixture(root.path())
            .expect("a stale singleton must allow catalog activation");
        assert!(released.browser_released());
        while_open.expect("activate catalog with Chrome still open");
    }

    #[test]
    fn catalog_flush_acknowledgement_does_not_bypass_the_desktop_lock() {
        let root = tempfile::tempdir().unwrap();
        record_iced_shutdown(root.path(), false).unwrap();
        let options = CatalogDrain {
            accept_unflushed_iced: true,
            ..CatalogDrain::default()
        };
        let fixture = Fixture::default();
        let error = acquire_catalog_fixture(root.path()).unwrap_err();
        assert!(error.contains("no verified shutdown flush"), "{error}");
        let desktop = StateLock::acquire(root.path()).unwrap();
        let error =
            acquire_with(root.path(), &fixture, Duration::ZERO, Some(&options)).unwrap_err();
        assert!(error.contains("is busy"), "{error}");
        drop(desktop);
        assert!(acquire_with(root.path(), &fixture, Duration::ZERO, Some(&options)).is_ok());
    }

    #[test]
    fn catalog_drains_only_iced_on_the_selected_source_root() {
        let other = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        let fixture = Fixture::spawn(other.path());
        fixture.refuse_quit.set(true);
        let lease = acquire_with(
            source.path(),
            &fixture,
            Duration::ZERO,
            Some(&CatalogDrain::default()),
        )
        .unwrap();
        assert_eq!(lease.source_root(), source.path().canonicalize().unwrap());
        assert!(fixture
            .child
            .borrow_mut()
            .as_mut()
            .unwrap()
            .try_wait()
            .unwrap()
            .is_none());
        assert!(!other.path().join(REQUEST).exists());
        assert!(matches!(
            StateLock::acquire(other.path()),
            Err(state_lock::LockError::Busy { .. })
        ));
    }

    #[test]
    fn catalog_waits_for_the_owners_normal_iced_quit() {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::spawn(root.path());
        fixture.refuse_quit.set(true);
        let options = CatalogDrain::default();
        let activate = || acquire_with(root.path(), &fixture, Duration::ZERO, Some(&options));
        let error = activate().unwrap_err();
        assert!(
            error.contains("Quit GitTerm V6 normally and retry activation"),
            "{error}"
        );
        assert!(matches!(
            StateLock::acquire(root.path()),
            Err(state_lock::LockError::Busy { .. })
        ));
        fixture.finish();
        assert!(activate().is_ok());
    }

    #[test]
    fn crashed_gpui_requires_acknowledgement_and_a_free_desktop_lock() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join(".gpui-shutdown-pending"), b"legacy marker").unwrap();
        let options = CatalogDrain {
            accept_unflushed_gpui: true,
            ..CatalogDrain::default()
        };
        let fixture = Fixture::default();
        let activate = || acquire_with(root.path(), &fixture, Duration::ZERO, Some(&options));
        assert!(acquire_catalog_fixture(root.path())
            .unwrap_err()
            .contains("GPUI has an unresolved shutdown"));
        let desktop = StateLock::acquire(root.path()).unwrap();
        assert!(activate().unwrap_err().contains("is busy"));
        drop(desktop);
        assert!(activate().is_ok());
        assert!(root.path().join(".gpui-shutdown-pending").is_file());
    }

    const CHILD_ROOT: &str = "GITTERM_ICED_RETIREMENT_FIXTURE_ROOT";
    const CHILD_WITHOUT_RECEIPT: &str = "GITTERM_ICED_RETIREMENT_FIXTURE_WITHOUT_RECEIPT";

    #[test]
    fn iced_fixture_process() {
        let Some(root) = std::env::var_os(CHILD_ROOT).map(PathBuf::from) else {
            return;
        };
        let _state = StateLock::acquire(&root).unwrap();
        let _task = StateLock::acquire_named(&root, state_lock::TASK_LOCK_FILE).unwrap();
        let records_shutdown = std::env::var_os(CHILD_WITHOUT_RECEIPT).is_none();
        if records_shutdown {
            record_iced_shutdown(&root, false).unwrap();
        }
        // The serial test harness writes a status prefix without a newline.
        println!("\nREADY");
        io::stdout().flush().unwrap();
        let mut input = String::new();
        if io::stdin().read_line(&mut input).unwrap() == 0 {
            return;
        }
        assert_eq!(input.trim(), "quit");
        let document = WorkspacesFile::<String>::default();
        let saved =
            workspace_document::commit_for_shutdown(&root.join("workspaces.json"), None, &document);
        if saved.is_ok() && records_shutdown {
            record_iced_shutdown(&root, true).unwrap();
        }
    }

    #[derive(Default)]
    struct Fixture {
        owner: Option<Owner>,
        child: RefCell<Option<Child>>,
        reaper: RefCell<Option<std::thread::JoinHandle<()>>>,
        refuse_quit: Cell<bool>,
        stall_quit: Cell<bool>,
        listeners: Vec<Listener>,
        chrome_pid: Option<u32>,
        argv: Vec<String>,
        gpui_pid: Option<u32>,
    }

    impl Fixture {
        fn spawn(root: &Path) -> Self {
            Self::spawn_iced(root, true)
        }

        fn spawn_iced(root: &Path, records_shutdown: bool) -> Self {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "iced_retirement::tests::iced_fixture_process",
                    "--nocapture",
                ])
                .env(CHILD_ROOT, root);
            if !records_shutdown {
                command.env(CHILD_WITHOUT_RECEIPT, "1");
            }
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut output = BufReader::new(child.stdout.take().unwrap());
            assert!(output.by_ref().lines().any(|line| line.unwrap() == "READY"));
            child.stdout = Some(output.into_inner());
            let owner = Owner::current(child.id()).unwrap();
            assert!(owner.is_some());
            let mut fixture = Self::default();
            fixture.owner = owner;
            *fixture.child.get_mut() = Some(child);
            fixture
        }

        fn begin_quit(&self) {
            if let Some(mut child) = self.child.borrow_mut().take() {
                child.stdin.take().unwrap().write_all(b"quit\n").unwrap();
                *self.reaper.borrow_mut() = Some(std::thread::spawn(move || {
                    assert!(child.wait().unwrap().success());
                }));
            }
        }

        fn finish(&self) {
            self.begin_quit();
            if let Some(reaper) = self.reaper.borrow_mut().take() {
                reaper.join().unwrap();
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            if let Some(mut child) = self.child.get_mut().take() {
                drop(child.stdin.take());
                _ = child.wait();
            }
            if let Some(reaper) = self.reaper.get_mut().take() {
                reaper.join().unwrap();
            }
        }
    }

    impl Inventory for Fixture {
        fn processes(&self) -> Result<Vec<Process>, String> {
            let process = |pid, executable: &str| Process {
                // SAFETY: getuid only reads the current process's UID.
                uid: unsafe { libc::getuid() },
                pid,
                parent: std::process::id(),
                executable: executable.into(),
            };
            let pid = self.child.borrow().as_ref().map(Child::id);
            Ok(pid
                .map(|pid| process(pid, "/isolated/gitterm-v6-bin"))
                .into_iter()
                .chain(
                    self.gpui_pid
                        .map(|pid| process(pid, "/isolated/gitterm-gpui")),
                )
                .collect())
        }

        fn chrome_argv(&self, pid: u32) -> Result<Option<Vec<String>>, String> {
            Ok((self.chrome_pid == Some(pid)).then(|| self.argv.clone()))
        }

        fn listeners(&self, _: Option<u32>) -> Result<Vec<Listener>, String> {
            Ok(self.listeners.clone())
        }

        fn holders(&self, _: &Path) -> Result<Vec<u32>, String> {
            Ok(self
                .owner
                .map(|owner| owner.pid)
                .or(self.gpui_pid)
                .into_iter()
                .collect())
        }

        fn request_quit(&self, _: &Process, owner: Owner) -> Result<(), String> {
            assert_eq!(self.owner, Some(owner));
            if self.refuse_quit.get() {
                return Err("fixture quit error".into());
            }
            if !self.stall_quit.get() {
                self.begin_quit();
            }
            Ok(())
        }
    }

    #[test]
    fn lifetime_probe_keeps_iced_lifetime_locked_through_adoption() {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::default();
        let lease = try_iced_lifetime_lease_with(root.path(), &fixture).unwrap();
        assert!(lease.is_some());
        assert!(lock_iced_lifetime(root.path()).is_err());
        drop(lease);
        let _iced = lock_iced_lifetime(root.path()).unwrap();
        assert!(try_iced_lifetime_lease_with(root.path(), &fixture)
            .unwrap()
            .is_none());
    }

    #[test]
    fn overlapping_adoptions_share_the_fence_even_with_gpui_live() {
        for gpui in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let desktop = gpui.then(|| StateLock::acquire(root.path()).unwrap());
            let mut fixture = Fixture::default();
            fixture.gpui_pid = gpui.then(std::process::id);
            let first = try_iced_lifetime_lease_with(root.path(), &fixture)
                .unwrap()
                .unwrap();
            let second = try_iced_lifetime_lease_with(root.path(), &fixture)
                .unwrap()
                .unwrap();
            drop(first);
            assert!(lock_iced_lifetime(root.path()).is_err());
            assert!(StateLock::acquire(root.path()).is_err());
            drop(second);
            drop(desktop);
            assert!(lock_iced_lifetime(root.path()).is_ok());
            assert!(StateLock::acquire(root.path()).is_ok());
        }
    }

    /// Review fix 1: with the agent's Stage 4 fence on the desktop lock,
    /// legacy ACP resume and Codex adoption still get their lease, and a
    /// running Iced still refuses it.
    #[cfg(target_os = "macos")]
    #[test]
    fn agent_fence_is_the_lease_proof() {
        let root = tempfile::tempdir().unwrap();
        let root_path = root.path().canonicalize().unwrap();
        let fixture = Fixture::default();
        let fence = crate::agentd::state_handoff::Fence::acquire(&root_path)
            .unwrap()
            .unwrap();
        // The shared probe alone would see our own exclusive lock as busy.
        assert!(
            StateLock::try_acquire_shared_in_existing_root(&root_path, state_lock::LOCK_FILE)
                .unwrap()
                .is_none()
        );
        assert!(try_iced_lifetime_lease_with(&root_path, &fixture)
            .unwrap()
            .is_some());
        assert!(acquire_for_catalog(&root_path, &CatalogDrain::default())
            .unwrap_err()
            .contains("Stage 4"));
        drop(fence);
        // Without the fence, a desktop lock held elsewhere is busy again.
        let other = StateLock::acquire(&root_path).unwrap();
        assert!(try_iced_lifetime_lease_with(&root_path, &fixture)
            .unwrap()
            .is_none());
        drop(other);
    }

    #[test]
    fn lifetime_probe_leaves_pre_lock_iced_running() {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::spawn(root.path());
        assert!(try_iced_lifetime_lease_with(root.path(), &fixture)
            .unwrap()
            .is_none());
        assert!(fixture
            .child
            .borrow_mut()
            .as_mut()
            .unwrap()
            .try_wait()
            .unwrap()
            .is_none());
        assert!(!root.path().join(REQUEST).exists());
    }

    #[test]
    fn probe_releases_the_lifetime_lock_on_success() {
        let root = tempfile::tempdir().unwrap();
        assert!(probe_iced_with(root.path(), &Fixture::default(), false)
            .unwrap()
            .is_some());
        assert!(StateLock::acquire(root.path()).is_ok());
    }

    #[test]
    fn probe_leaves_iced_and_the_task_lock_alone() {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::spawn(root.path());
        assert!(probe_iced_with(root.path(), &fixture, false)
            .unwrap()
            .is_none());
        assert!(fixture
            .child
            .borrow_mut()
            .as_mut()
            .unwrap()
            .try_wait()
            .unwrap()
            .is_none());
        assert!(!root.path().join(REQUEST).exists());
        assert!(matches!(
            StateLock::acquire_named(root.path(), state_lock::TASK_LOCK_FILE),
            Err(state_lock::LockError::Busy { .. })
        ));
    }

    #[test]
    fn live_iced_holds_the_gate_until_normal_quit_and_workspace_flush() {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::spawn(root.path());
        fixture.stall_quit.set(true);
        let error = acquire_iced_fixture(root.path(), &fixture, Duration::ZERO).unwrap_err();
        assert!(error.contains("has not exited"), "{error}");
        assert!(matches!(
            StateLock::acquire(root.path()),
            Err(state_lock::LockError::Busy { .. })
        ));

        fixture.stall_quit.set(false);
        let lease = acquire_iced_fixture(root.path(), &fixture, Duration::from_secs(2)).unwrap();
        assert_eq!(lease.source_root(), root.path().canonicalize().unwrap());
        assert!(root.path().join("workspaces.json").is_file());
        for file in [
            state_lock::LOCK_FILE,
            state_lock::TASK_LOCK_FILE,
            workspace_document::LOCK_FILE,
        ] {
            assert!(
                StateLock::try_acquire(root.path(), file).unwrap().is_none(),
                "{file}"
            );
        }
        drop(lease);
        assert!(StateLock::acquire(root.path()).is_ok());
    }

    #[test]
    fn process_probe_keeps_live_iced_running() {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::spawn_iced(root.path(), false);
        let pid = fixture.owner.unwrap().pid;
        let error = ensure_not_running_with(&fixture).unwrap_err();
        assert_eq!(error, format!("Iced PID {pid} is still running"));
        assert!(fixture
            .child
            .borrow_mut()
            .as_mut()
            .unwrap()
            .try_wait()
            .unwrap()
            .is_none());
        assert!(!root.path().join("workspaces.json").exists());
        fixture.finish();
        ensure_not_running_with(&fixture).unwrap();
    }

    #[test]
    fn installer_requests_normal_quit_without_taking_migration_locks() {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::spawn_iced(root.path(), false);
        quit_for_install_with(root.path(), &fixture, Duration::from_secs(2)).unwrap();
        fixture.finish();
        assert!(root.path().join("workspaces.json").is_file());
        assert!(StateLock::acquire(root.path()).is_ok());
        assert!(!root.path().join(GATE_LOCK).exists());
        assert!(!root.path().join(REQUEST).exists());
    }

    #[test]
    fn installer_reports_a_stalled_iced_owner_and_retry() {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::spawn(root.path());
        fixture.stall_quit.set(true);

        let error = quit_for_install_with(root.path(), &fixture, Duration::ZERO).unwrap_err();
        let owner = fixture.owner.unwrap();
        assert!(
            error.contains(&format!("Iced PID {} has not exited", owner.pid)),
            "{error}"
        );
        assert!(error.contains("retry the installer"), "{error}");
        assert_eq!(Owner::current(owner.pid).unwrap(), Some(owner));
        assert!(!root.path().join(REQUEST).exists());
    }

    #[test]
    fn a_quit_error_keeps_the_gate_closed() {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::spawn(root.path());
        fixture.refuse_quit.set(true);
        let error = acquire_iced_fixture(root.path(), &fixture, Duration::ZERO).unwrap_err();
        assert!(error.contains("fixture quit error"), "{error}");
        fixture.finish();
        assert!(acquire_iced_fixture(root.path(), &fixture, Duration::ZERO).is_ok());
    }

    #[test]
    fn lock_verified_iced_without_a_receipt_can_quit_and_release_the_gate() {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::spawn_iced(root.path(), false);
        assert!(!root.path().join(SHUTDOWN).exists());

        let lease = acquire_iced_fixture(root.path(), &fixture, Duration::from_secs(2)).unwrap();
        fixture.finish();
        assert!(root.path().join("workspaces.json").is_file());
        assert!(!root.path().join(SHUTDOWN).exists());
        assert!(!root.path().join(REQUEST).exists());
        assert!(StateLock::try_acquire(root.path(), state_lock::LOCK_FILE)
            .unwrap()
            .is_none());
        drop(lease);
        assert!(StateLock::acquire(root.path()).is_ok());
    }

    #[test]
    fn an_exit_after_a_failed_flush_blocks_even_on_retry() {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::spawn(root.path());
        let document = root.path().join("workspaces.json");
        fs::create_dir(&document).unwrap();
        for failure in 0..2 {
            let error =
                acquire_iced_fixture(root.path(), &fixture, Duration::from_secs(2)).unwrap_err();
            assert!(
                error.contains("no verified shutdown flush"),
                "{failure}: {error}"
            );
        }
        assert!(document.is_dir());
        fs::remove_dir(&document).unwrap();
        let restarted = Fixture::spawn(root.path());
        assert!(acquire_iced_fixture(root.path(), &restarted, Duration::from_secs(2)).is_ok());
    }

    #[test]
    fn an_older_iced_exit_cannot_reuse_a_previous_shutdown_receipt() {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::spawn(root.path());
        write_record(
            &root.path().join(SHUTDOWN),
            &Shutdown {
                owner: Owner {
                    pid: 1234,
                    start_us: i64::MAX,
                },
                flushed: true,
            },
        )
        .unwrap();
        fs::create_dir(root.path().join("workspaces.json")).unwrap();

        // The older executable was seen holding the lifetime lock, then
        // exited without publishing its own receipt, even after a clock adjustment.
        let error =
            acquire_iced_fixture(root.path(), &fixture, Duration::from_secs(2)).unwrap_err();
        assert!(error.contains("no verified shutdown flush"), "{error}");
        let error = acquire_iced_fixture(root.path(), &fixture, Duration::ZERO).unwrap_err();
        assert!(error.contains("no verified shutdown flush"), "{error}");
    }

    #[test]
    fn a_busy_named_task_lock_blocks_without_iced() {
        let root = tempfile::tempdir().unwrap();
        let task = StateLock::acquire_named(root.path(), state_lock::TASK_LOCK_FILE).unwrap();
        let fixture = Fixture::default();
        let error = acquire_iced_fixture(root.path(), &fixture, Duration::ZERO).unwrap_err();
        assert!(error.contains(".agent-tasks.lock"), "{error}");
        drop(task);
        assert!(acquire_iced_fixture(root.path(), &fixture, Duration::ZERO).is_ok());
    }

    #[test]
    fn only_the_verified_iced_owner_can_block_with_a_v6_listener() {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::spawn(root.path());
        let owner = fixture.owner.unwrap();
        let mut request = QuitRequest {
            owner: Some(owner),
            ..Default::default()
        };
        let mut processes = fixture.processes().unwrap();
        let listeners = [Listener {
            endpoint: "127.0.0.1.35030".into(),
            port: 35_030,
            pid: owner.pid,
        }];
        let error = verify_iced_listeners(&request, &processes, &listeners).unwrap_err();
        assert!(error.contains("127.0.0.1.35030"), "{error}");

        request.owner.as_mut().unwrap().start_us -= 1;
        assert!(verify_iced_listeners(&request, &processes, &listeners).is_ok());
        request.owner = Some(owner);
        for name in ["gitterm-v6-agent", "gitterm-gpui", "unrelated"] {
            processes[0].executable.set_file_name(name);
            assert!(
                verify_iced_listeners(&request, &processes, &listeners).is_ok(),
                "{name}"
            );
        }
    }

    #[test]
    fn a_missing_root_is_quiescent_without_creating_directories_or_locks() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("missing/state");
        let lease = acquire_iced_fixture(&root, &Fixture::default(), Duration::ZERO).unwrap();
        assert_eq!(
            lease.source_root(),
            parent.path().canonicalize().unwrap().join("missing/state")
        );
        assert!(parent.path().read_dir().unwrap().next().is_none());
    }

    #[test]
    fn an_unverified_profile_owner_blocks_without_removing_its_lock() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("browser-profile");
        fs::create_dir(&profile).unwrap();
        let lock = profile.join("SingletonLock");
        std::os::unix::fs::symlink("malformed", &lock).unwrap();
        let error =
            acquire_iced_fixture(root.path(), &Fixture::default(), Duration::ZERO).unwrap_err();
        assert!(
            error.contains("unverified browser profile owner"),
            "{error}"
        );
        assert_eq!(fs::read_link(lock).unwrap(), Path::new("malformed"));
    }

    #[test]
    fn a_singleton_and_debug_port_only_block_for_chrome_on_the_legacy_profile() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("browser-profile");
        let other = root.path().join("other profile");
        fs::create_dir(&profile).unwrap();
        fs::create_dir(&other).unwrap();
        let pid = std::process::id();
        let lock = profile.join("SingletonLock");
        let target = format!("fixture-host-{pid}");
        std::os::unix::fs::symlink(&target, &lock).unwrap();
        fs::write(profile.join("DevToolsActivePort"), "35031\n").unwrap();
        let mut fixture = Fixture::default();
        fixture.listeners.push(Listener {
            endpoint: "127.0.0.1.35031".into(),
            port: 35_031,
            pid,
        });
        fixture.argv.extend([
            "Google Chrome".into(),
            format!("--user-data-dir={}", other.display()),
        ]);
        assert!(acquire_iced_fixture(root.path(), &fixture, Duration::ZERO).is_ok());
        fixture.chrome_pid = Some(pid);
        assert!(acquire_iced_fixture(root.path(), &fixture, Duration::ZERO).is_ok());
        assert_eq!(fs::read_link(&lock).unwrap(), Path::new(&target));

        fixture.argv[1] = format!("--user-data-dir={}", profile.display());
        let error = acquire_iced_fixture(root.path(), &fixture, Duration::ZERO).unwrap_err();
        assert!(
            error.contains(&format!("live Chrome owner PID {pid}")),
            "{error}"
        );
        fs::remove_file(lock).unwrap();
        let error = acquire_iced_fixture(root.path(), &fixture, Duration::ZERO).unwrap_err();
        assert!(
            error.contains("Chrome listener at 127.0.0.1.35031"),
            "{error}"
        );
    }

    #[test]
    fn an_observed_child_keeps_blocking_after_iced_exits() {
        let root = tempfile::tempdir().unwrap();
        let child = Owner::current(std::process::id()).unwrap().unwrap();
        let iced = Owner {
            pid: 1234,
            start_us: 1,
        };
        write_record(
            &root.path().join(SHUTDOWN),
            &Shutdown {
                owner: iced,
                flushed: true,
            },
        )
        .unwrap();
        write_record(
            &root.path().join(REQUEST),
            &QuitRequest {
                owner: Some(iced),
                children: vec![child],
                ..QuitRequest::default()
            },
        )
        .unwrap();

        let error =
            acquire_iced_fixture(root.path(), &Fixture::default(), Duration::ZERO).unwrap_err();
        assert!(
            error.contains(&format!("Iced child PID {} is still running", child.pid)),
            "{error}"
        );
        assert!(root.path().join(REQUEST).is_file());
    }

    #[test]
    fn process_inventory_preserves_signed_macos_uids() {
        let process = parse_process("   -2   222     1 /usr/libexec/unrelated-service").unwrap();
        assert_eq!(process.uid, libc::uid_t::MAX - 1);
        assert_eq!(process.pid, 222);
        assert_eq!(process.parent, 1);
        assert!(!process.is_iced());
    }

    #[test]
    fn empty_gate_mac_netstat_uses_descriptor_inventory() {
        // The macOS 27.2.1 agent received status 0 and zero stdout/stderr bytes.
        let observed_netstat = "";
        let listeners = listener_inventory(observed_netstat, Some(333), || {
            parse_lsof_listeners("p333\nf15\nn127.0.0.1:35030\nf17\nn[::1]:35031\n")
        })
        .unwrap();
        assert_eq!(listeners.len(), 2);
        assert_eq!((listeners[0].port, listeners[0].pid), (35_030, 333));
        assert_eq!((listeners[1].port, listeners[1].pid), (35_031, 333));
        assert!(
            listener_inventory(observed_netstat, None, || Err("lsof unavailable".into())).is_err()
        );
        assert!(listener_inventory("truncated", None, || panic!("unexpected fallback")).is_err());
    }

    #[test]
    fn empty_netstat_requires_nonempty_lsof_inventory_even_without_an_agent() {
        for required_pid in [None, Some(444)] {
            let error =
                listener_inventory("", required_pid, || parse_lsof_listeners("")).unwrap_err();
            assert!(error.contains("empty TCP listener inventory"), "{error}");
        }
    }

    #[test]
    fn empty_netstat_requires_lsof_to_see_the_catalog_agent_listener() {
        let fallback = || parse_lsof_listeners("p333\nf15\nn127.0.0.1:35030\np444\n");
        let error = listener_inventory("", Some(444), fallback).unwrap_err();
        assert!(error.contains("missing agent PID 444"), "{error}");
        assert!(listener_inventory("", None, fallback).is_ok());
    }

    #[test]
    fn lsof_timeout_kills_the_probe_process() {
        let temporary = tempfile::tempdir().unwrap();
        let pid_file = temporary.path().join("pid");
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .args([
                "-c",
                r#"printf '%s' "$$" > "$1"; exec /bin/sleep 60"#,
                "fixture",
            ])
            .arg(&pid_file);
        let error = blocking_lsof(command, Duration::from_secs(1)).unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        let pid = fs::read_to_string(pid_file).unwrap().parse().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while macos::recorded_launch_info(pid).unwrap().is_some() {
            assert!(
                Instant::now() < deadline,
                "timed-out inventory is still running"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[tokio::test]
    async fn blocking_lsof_runs_inside_an_async_caller() {
        // Catalog activation is synchronous and can be reached from async
        // code (tests, or any future caller); the inventory must not panic.
        let mut command = tokio::process::Command::new("/bin/echo");
        command.arg("inventory");
        let output = blocking_lsof(command, Duration::from_secs(5)).unwrap();
        assert_eq!(output.stdout, b"inventory\n");
    }

    #[test]
    fn reads_native_inventory_formats_without_treating_connections_as_listeners() {
        let process = parse_process(
            " 501   333     1 /Applications/GitTerm V6.app/Contents/MacOS/gitterm-v6-bin",
        )
        .unwrap();
        assert_eq!(process.pid, 333);
        assert!(process.is_iced());
        // A system daemon running as "nobody" must not break the inventory.
        let nobody = parse_process("   -2   487     1 /usr/sbin/distnoted").unwrap();
        assert_eq!(
            (nobody.uid, nobody.pid, nobody.parent),
            (u32::MAX - 1, 487, 1)
        );
        assert!(!nobody.is_iced());
        assert!(parse_process(" 501   -3     1 /bin/zsh").is_none());
        let netstat = "Active Internet connections (including servers)\n\
            Proto Recv-Q Send-Q Local Address Foreign Address (state) rxbytes txbytes rhiwat shiwat process:pid state options gencnt flags flags1 usecnt rtncnt fltrs\n\
            tcp4 0 0 127.0.0.1.35030 *.* LISTEN 0 0 131072 131072 GitTerm V6:333 00000 00000002 1 0 0 1 0 0\n\
            tcp4 0 0 127.0.0.1.34031 127.0.0.1.61200 ESTABLISHED 0 0 131072 131072 GitTerm V6:333 00000 00000002 1 0 0 1 0 0\n\
            tcp6 0 0 *.35032 *.* LISTEN 0 0 131072 131072 :0 00000 00000002 1 0 0 1 0 0";
        let listeners = parse_listeners(netstat).unwrap();
        assert_eq!(listeners.len(), 2);
        assert_eq!((listeners[0].port, listeners[0].pid), (35_030, 333));
        assert_eq!((listeners[1].port, listeners[1].pid), (35_032, 0));
        assert!(parse_listeners("inventory denied or truncated").is_err());
    }
}
