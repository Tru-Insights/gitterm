//! Dedicated-profile Chrome control through the Chrome DevTools Protocol.
//!
//! This adapter deliberately has no dependency on GitTerm's singleton Wry
//! webview. Callers provide the V6 global config directory so browser state is
//! always rooted in the same isolated configuration tree.

use super::*;
use crate::browser_recording::{Recording, Recordings};
use futures_util::{SinkExt, StreamExt};
use hyper::{body::to_bytes, Client, Uri};
use serde::de::DeserializeOwned;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, watch, Mutex, Notify};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout, Instant};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};
use tokio_util::sync::{CancellationToken, DropGuard};
use url::Url;

const PROFILE_DIR_NAME: &str = "browser-profile";
const DEVTOOLS_ACTIVE_PORT_FILE: &str = "DevToolsActivePort";
const CHROME_ADOPTION_TIMEOUT: Duration = Duration::from_secs(2);
const BROWSER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const STDERR_CAPTURE_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);
const CDP_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_PAGE_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const TARGET_STARTUP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_CHROME_STDERR_BYTES: usize = 16_384;
const MAX_VISIBLE_TEXT_BYTES: usize = 100_000;
const MAX_INTERACTIVE_ELEMENTS: usize = 500;
pub(crate) const MAX_CONSOLE_ERRORS: usize = 100;
pub(crate) const MAX_NETWORK_FAILURES: usize = 100;
const MAX_TRACKED_REQUESTS: usize = 512;
const MAX_DIAGNOSTIC_TEXT_CHARS: usize = 4_000;
const MAX_DIAGNOSTIC_URL_CHARS: usize = 2_048;
const MAX_DOM_OUTLINE_NODES: usize = 300;
const MAX_DOM_SCANNED_ELEMENTS: usize = 5_000;
const MAX_DOM_OUTLINE_DEPTH: usize = 16;
static NEXT_BROWSER_CONTROL_SERVICE_ID: AtomicU64 = AtomicU64::new(1);
const MAX_DOM_TEXT_CHARS: usize = 200;
const MAX_DOM_FIELD_CHARS: usize = 500;
const MAX_DOM_CLASSES: usize = 16;
const MAX_NODE_ATTRIBUTES: usize = 50;
const MAX_NODE_ATTRIBUTE_VALUE_CHARS: usize = 2_000;
const MAX_STYLE_VALUE_CHARS: usize = 2_000;
const MAX_OUTER_HTML_CHARS: usize = 10_000;
const MAX_BROWSER_TARGET_NAME_CHARS: usize = 32;
const MAX_EVIDENCE_LABEL_CHARS: usize = 80;
const MAX_RETAINED_EVIDENCE: usize = 6;
pub(crate) const MAX_FULL_PAGE_CAPTURE_WIDTH: f64 = 7_680.0;
pub(crate) const MAX_FULL_PAGE_CAPTURE_HEIGHT: f64 = 20_000.0;
pub(crate) const MAX_FULL_PAGE_CAPTURE_PIXELS: f64 = 100_000_000.0;
const BROWSER_PROFILE_NAME: &str = "GitTerm V6 Browser";
pub(crate) const DEFAULT_BROWSER_TARGET_NAME: &str = "primary";
/// Longest owner label a chat-owned tab's title prefix shows (TRU-176).
const MAX_OWNER_LABEL_CHARS: usize = 24;
// Catppuccin Mocha mauve (#cba6f7) encoded as Chrome's signed ARGB SkColor.
const BROWSER_PROFILE_COLOR: i64 = -3_430_665;

/// Optional explicit Chrome executable for installations outside standard
/// platform locations.
pub const CHROME_PATH_ENV: &str = "GITTERM_V6_CHROME_PATH";

#[derive(Debug, Clone, PartialEq, Eq)]
struct DevToolsEndpoint {
    port: u16,
    browser_websocket_path: String,
}

type BrowserSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

impl DevToolsEndpoint {
    async fn connect(&self) -> Result<Option<BrowserSocket>> {
        use tokio_tungstenite::tungstenite::Error;

        let url = format!(
            "ws://127.0.0.1:{}{}",
            self.port, self.browser_websocket_path
        );
        match connect_async(url).await {
            Ok((socket, _)) => Ok(Some(socket)),
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
                Ok(None)
            }
            Err(Error::Http(response)) if response.status().as_u16() == 404 => Ok(None),
            Err(error) => Err(BrowserControlError::new(format!(
                "connect to the existing Chrome browser endpoint: {error}"
            ))),
        }
    }

    async fn connect_for_adoption(&self) -> Option<BrowserSocket> {
        match timeout(CHROME_ADOPTION_TIMEOUT, self.connect()).await {
            Ok(Ok(socket)) => socket,
            Ok(Err(error)) => {
                eprintln!("[browser] adopt Chrome on port {}: {error}", self.port);
                None
            }
            Err(_) => {
                eprintln!("[browser] timed out adopting Chrome on port {}", self.port);
                None
            }
        }
    }

    async fn watch_disconnect(&self, mut socket: BrowserSocket) {
        // The transport can drop while Chrome is still running. Verify its
        // browser endpoint once per close, without a response deadline.
        loop {
            wait_for_socket_close(&mut socket).await;
            drop(socket);
            match self.connect().await {
                Ok(Some(reconnected)) => socket = reconnected,
                Ok(None) => break,
                Err(error) => {
                    eprintln!("[browser] reconnect after DevTools closed: {error}");
                    break;
                }
            }
        }
    }
}

async fn wait_for_socket_close(socket: &mut BrowserSocket) {
    while let Some(Ok(message)) = socket.next().await {
        match message {
            Message::Close(_) => break,
            Message::Ping(_) if socket.flush().await.is_err() => break,
            _ => {}
        }
    }
}

/// Keep the Child owned by the task waiting on its OS exit event. The
/// controller can finish that wait or request termination without a PID lookup.
struct ChromeChild {
    pid: Option<u32>,
    exit: watch::Receiver<Option<std::result::Result<ExitStatus, String>>>,
    kill: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl ChromeChild {
    fn new(mut child: Child, exited: Arc<Notify>) -> Self {
        let pid = child.id();
        let (finished, exit) = watch::channel(None);
        let (kill, requested) = oneshot::channel();
        let task = tokio::spawn(async move {
            let result = tokio::select! {
                status = child.wait() => status,
                _ = requested => match child.start_kill() {
                    Ok(()) => child.wait().await,
                    Err(error) => Err(error),
                },
            };
            finished.send_replace(Some(result.map_err(|e| format!("wait for Chrome: {e}"))));
            exited.notify_one();
        });
        Self {
            pid,
            exit,
            kill: Some(kill),
            task,
        }
    }

    fn try_wait(&self) -> Result<Option<ExitStatus>> {
        self.exit
            .borrow()
            .clone()
            .transpose()
            .map_err(BrowserControlError::new)
    }

    async fn wait(&mut self) -> Result<ExitStatus> {
        self.exit
            .wait_for(Option::is_some)
            .await
            .map_err(|_| BrowserControlError::new("Chrome process watcher stopped"))?
            .clone()
            .expect("exit predicate")
            .map_err(BrowserControlError::new)
    }

    fn start_kill(&mut self) {
        if let Some(kill) = self.kill.take() {
            let _ = kill.send(());
        }
    }
}

impl Drop for ChromeChild {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct AdoptedChrome {
    disconnected: oneshot::Receiver<()>,
    task: JoinHandle<()>,
}

impl AdoptedChrome {
    fn new(
        endpoint: DevToolsEndpoint,
        socket: BrowserSocket,
        lifetime: CancellationToken,
        exited: Arc<Notify>,
    ) -> Self {
        let (closed, disconnected) = oneshot::channel();
        let task = tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = lifetime.cancelled() => {}
                _ = endpoint.watch_disconnect(socket) => {
                    let _ = closed.send(());
                    exited.notify_one();
                }
            }
        });
        Self { disconnected, task }
    }
}

impl Drop for AdoptedChrome {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DevToolsTarget {
    pub(crate) id: String,
    #[serde(rename = "type")]
    pub(crate) kind: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    title: String,
    web_socket_debugger_url: Option<String>,
}

pub(crate) struct ManagedBrowserTarget {
    target_id: String,
    viewport: Option<BrowserViewport>,
    session: Option<CdpSession>,
    /// Identifier of the session's owner-title script (TRU-176), so a
    /// label change or a release can remove it.
    title_script: Option<String>,
    title_prefix: Option<String>,
}

impl ManagedBrowserTarget {
    fn unattached(target_id: String) -> Self {
        Self {
            target_id,
            viewport: None,
            session: None,
            title_script: None,
            title_prefix: None,
        }
    }
}

/// A managed page target's identity (TRU-176): the chat that owns it (the
/// calling tab's `session_uid`) and the name that chat gave it. Names are
/// scoped per owner, so two chats' `primary` are different Chrome tabs.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct TargetKey {
    pub(crate) owner: String,
    pub(crate) name: String,
}

impl TargetKey {
    pub(crate) fn new(owner: &str, name: &str) -> Self {
        Self {
            owner: owner.to_string(),
            name: name.to_string(),
        }
    }
}

/// Which chat owns which managed page target (TRU-176). A Chrome tab absent
/// from `targets` belongs to no chat: a tab the user opened, a tab whose
/// chat closed, and every tab after a GitTerm restart. No caller can reach
/// one, and no caller can reach another caller's target.
///
/// Both browser engines (TRU-177) keep their targets in this registry, so
/// the ownership rules have one implementation: `T` is what an engine keeps
/// per target besides its Chrome target id.
pub(crate) struct BrowserTargetRegistry<T = ManagedBrowserTarget> {
    pub(crate) targets: HashMap<TargetKey, T>,
    /// Each owner's target for calls that omit `target`.
    active: HashMap<String, String>,
    /// The target any chat used last: what the UI's Focus brings forward.
    window: Option<TargetKey>,
    /// Display label per owner for the tab title prefix, set by GitTerm.
    labels: HashMap<String, String>,
}

/// What the target registry needs from an engine's per-target record.
pub(crate) trait RegisteredTarget {
    fn target_id(&self) -> &str;
}

impl RegisteredTarget for ManagedBrowserTarget {
    fn target_id(&self) -> &str {
        &self.target_id
    }
}

impl<T> Default for BrowserTargetRegistry<T> {
    fn default() -> Self {
        Self {
            targets: HashMap::new(),
            active: HashMap::new(),
            window: None,
            labels: HashMap::new(),
        }
    }
}

impl<T: RegisteredTarget> BrowserTargetRegistry<T> {
    /// The caller's target named `target`, or its active target when
    /// omitted (its default `primary` when it has none). Never another
    /// owner's, whatever the name.
    pub(crate) fn key(&self, owner: &str, target: Option<&str>) -> Result<TargetKey> {
        if owner.is_empty() {
            return Err(BrowserControlError::new(
                "browser targets belong to the chat that opened them, and this call names no chat",
            ));
        }
        let name = match target {
            Some(name) => validate_browser_target_name(name)?,
            None => self
                .active
                .get(owner)
                .map(String::as_str)
                .unwrap_or(DEFAULT_BROWSER_TARGET_NAME),
        };
        Ok(TargetKey::new(owner, name))
    }

    pub(crate) fn get(&self, key: &TargetKey) -> Option<&T> {
        self.targets.get(key)
    }

    pub(crate) fn owns_any(&self, owner: &str) -> bool {
        self.targets.keys().any(|key| key.owner == owner)
    }

    pub(crate) fn owned_keys(&self, owner: &str) -> Vec<TargetKey> {
        self.targets
            .keys()
            .filter(|key| key.owner == owner)
            .cloned()
            .collect()
    }

    fn is_managed(&self, target_id: &str) -> bool {
        self.targets
            .values()
            .any(|managed| managed.target_id() == target_id)
    }

    pub(crate) fn mark_active(&mut self, key: &TargetKey) {
        self.active.insert(key.owner.clone(), key.name.clone());
        self.window = Some(key.clone());
    }

    /// Forget one target; its owner's default moves to its first remaining
    /// target by name.
    pub(crate) fn remove(&mut self, key: &TargetKey) -> Option<T> {
        let removed = self.targets.remove(key)?;
        if self.active.get(&key.owner) == Some(&key.name) {
            self.reset_active(&key.owner);
        }
        if self.window.as_ref() == Some(key) {
            self.window = None;
        }
        Some(removed)
    }

    fn reset_active(&mut self, owner: &str) {
        match self
            .targets
            .keys()
            .filter(|key| key.owner == owner)
            .map(|key| key.name.clone())
            .min()
        {
            Some(name) => {
                self.active.insert(owner.to_string(), name);
            }
            None => {
                self.active.remove(owner);
            }
        }
    }

    /// Drop targets whose Chrome tab no longer exists.
    fn retain_live(&mut self, live_targets: &[DevToolsTarget]) {
        self.targets.retain(|_, managed| {
            live_targets
                .iter()
                .any(|target| target.id == managed.target_id() && target.kind == "page")
        });
        let stale_owners = self
            .active
            .iter()
            .filter(|(owner, name)| !self.targets.contains_key(&TargetKey::new(owner, name)))
            .map(|(owner, _)| owner.clone())
            .collect::<Vec<_>>();
        for owner in stale_owners {
            self.reset_active(&owner);
        }
        if self
            .window
            .as_ref()
            .is_some_and(|key| !self.targets.contains_key(key))
        {
            self.window = None;
        }
    }

    /// The caller's own live targets, by name, titles without its prefix.
    pub(crate) fn infos(
        &self,
        owner: &str,
        live_targets: &[DevToolsTarget],
    ) -> Vec<BrowserTargetInfo> {
        let active = self.active.get(owner).map(String::as_str);
        let prefix = self.title_prefix(owner);
        let mut result = self
            .targets
            .iter()
            .filter(|(key, _)| key.owner == owner)
            .filter_map(|(key, managed)| {
                live_targets
                    .iter()
                    .find(|target| target.id == managed.target_id() && target.kind == "page")
                    .map(|target| BrowserTargetInfo {
                        name: key.name.clone(),
                        target_id: target.id.clone(),
                        url: target.url.clone(),
                        title: strip_owner_prefix(&target.title, &prefix),
                        active: active == Some(key.name.as_str()),
                    })
            })
            .collect::<Vec<_>>();
        result.sort_by(|left, right| left.name.cmp(&right.name));
        result
    }

    /// Give up every target of `owners`; their tabs become the user's.
    pub(crate) fn release(&mut self, owners: &HashSet<String>) -> Vec<(TargetKey, T)> {
        let keys = self
            .targets
            .keys()
            .filter(|key| owners.contains(&key.owner))
            .cloned()
            .collect::<Vec<_>>();
        let released = keys
            .into_iter()
            .filter_map(|key| self.targets.remove(&key).map(|managed| (key, managed)))
            .collect();
        self.active.retain(|owner, _| !owners.contains(owner));
        self.labels.retain(|owner, _| !owners.contains(owner));
        if self
            .window
            .as_ref()
            .is_some_and(|key| owners.contains(&key.owner))
        {
            self.window = None;
        }
        released
    }

    /// Forget every target (Chrome stopped); owner labels stay.
    fn clear(&mut self) {
        self.targets.clear();
        self.active.clear();
        self.window = None;
    }

    /// The title prefix of an owner's tabs: its label, or a short form of
    /// its id until GitTerm has named it.
    fn title_prefix(&self, owner: &str) -> String {
        let label = self
            .labels
            .get(owner)
            .cloned()
            .unwrap_or_else(|| owner.chars().take(8).collect());
        format!("[{label}] ")
    }
}

/// Whether a caller's first page operation may open its default target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefaultTarget {
    /// Open (or adopt Chrome's launch page as) the caller's default tab on
    /// first use, as Iced always has.
    OpenOnFirstUse,
    /// Never: a caller with no target is answered as having none, so no read
    /// creates a tab or marks a page. The GPUI preview, which may adopt a
    /// Chrome already running on its profile but must not change it.
    Never,
}

/// Owns one visible Chrome process and its dedicated GitTerm V6 profile.
///
/// Dropping the controller terminates the child process. Chrome is launched
/// without headless flags and its DevTools listener is bound to loopback on a
/// random OS-assigned port.
///
/// Page targets belong to the chat that opened them (TRU-176): every target
/// operation takes the calling chat as `owner` and resolves names in that
/// chat's namespace only.
pub struct BrowserController {
    recordings: Arc<Recordings>,
    profile_dir: PathBuf,
    child: Option<ChromeChild>,
    endpoint: Option<DevToolsEndpoint>,
    adopted: Option<AdoptedChrome>,
    browser_exited: Arc<Notify>,
    watch_lifetime: CancellationToken,
    registry: BrowserTargetRegistry,
    /// The blank page Chrome opened when this controller launched it; the
    /// first caller's default target adopts it instead of opening another.
    launch_blank_target: Option<String>,
    default_target: DefaultTarget,
    last_exit: Option<String>,
    stderr_log: Arc<Mutex<Vec<u8>>>,
    stderr_task: Option<JoinHandle<()>>,
    status_changes: watch::Sender<(BrowserState, Option<u16>, Option<u32>)>,
}

impl BrowserController {
    pub fn new(v6_global_config_dir: impl AsRef<Path>) -> Self {
        Self::with_profile_dir(
            browser_profile_dir(v6_global_config_dir.as_ref()),
            DefaultTarget::OpenOnFirstUse,
        )
    }

    /// A controller on a profile the host chose (a preview context's
    /// `browser_profile_dir`), not `<config dir>/browser-profile`.
    pub fn with_profile_dir(profile_dir: PathBuf, default_target: DefaultTarget) -> Self {
        let recordings = Arc::new(Recordings::new(
            profile_dir.parent().unwrap_or(&profile_dir),
        ));
        Self {
            recordings,
            profile_dir,
            default_target,
            child: None,
            endpoint: None,
            adopted: None,
            browser_exited: Arc::new(Notify::new()),
            watch_lifetime: CancellationToken::new(),
            registry: BrowserTargetRegistry::default(),
            launch_blank_target: None,
            last_exit: None,
            stderr_log: Arc::new(Mutex::new(Vec::new())),
            stderr_task: None,
            status_changes: watch::channel((BrowserState::Stopped, None, None)).0,
        }
    }

    pub fn profile_dir(&self) -> &Path {
        &self.profile_dir
    }

    pub async fn launch(&mut self, options: BrowserLaunchOptions) -> Result<BrowserStatus> {
        let current = self.status().await?;
        if current.state == BrowserState::Running {
            return Ok(current);
        }

        std::fs::create_dir_all(&self.profile_dir).map_err(|error| {
            BrowserControlError::new(format!(
                "failed to create V6 browser profile {}: {error}",
                self.profile_dir.display()
            ))
        })?;

        let active_port_path = self.profile_dir.join(DEVTOOLS_ACTIVE_PORT_FILE);
        if self.child.is_some() {
            return self
                .wait_for_startup(&active_port_path, options.startup_timeout)
                .await;
        }
        if active_port_path.try_exists().map_err(|error| {
            BrowserControlError::new(format!(
                "check Chrome endpoint file {}: {error}",
                active_port_path.display()
            ))
        })? {
            std::fs::remove_file(&active_port_path).map_err(|error| {
                BrowserControlError::new(format!(
                    "failed to remove stale Chrome endpoint file {}: {error}",
                    active_port_path.display()
                ))
            })?;
        }

        ensure_browser_profile_branding(&self.profile_dir)?;

        let executable = resolve_chrome_executable(options.executable.as_deref())?;
        let args = chrome_launch_args(&self.profile_dir);
        let mut command = Command::new(&executable);
        command
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = command.spawn().map_err(|error| {
            BrowserControlError::new(format!(
                "failed to launch Chrome at {} with V6 profile {}: {error}",
                executable.display(),
                self.profile_dir.display()
            ))
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            BrowserControlError::new("failed to capture Chrome stderr for launch diagnostics")
        })?;
        self.child = Some(ChromeChild::new(child, self.browser_exited.clone()));
        self.start_stderr_capture(stderr).await;
        self.clear_targets();
        self.last_exit = None;

        self.wait_for_startup(&active_port_path, options.startup_timeout)
            .await
    }

    async fn wait_for_startup(
        &mut self,
        active_port_path: &Path,
        startup_timeout: Duration,
    ) -> Result<BrowserStatus> {
        let deadline = Instant::now() + startup_timeout;
        loop {
            if let Some(endpoint) = read_devtools_active_port(active_port_path)? {
                match list_page_targets(endpoint.port).await {
                    Ok(live_targets) => {
                        self.endpoint = Some(endpoint);
                        self.launch_blank_target = match live_targets.as_slice() {
                            [only] if only.kind == "page" && only.url == "about:blank" => {
                                Some(only.id.clone())
                            }
                            _ => None,
                        };
                        return self.status().await;
                    }
                    Err(error) if Instant::now() < deadline => {
                        self.last_exit = Some(format!("waiting for DevTools: {error}"));
                    }
                    Err(error) => {
                        let stderr = self.terminate_child().await;
                        return Err(BrowserControlError::new(format!(
                            "Chrome published a DevTools endpoint that did not become ready: {error}{}",
                            stderr_suffix(&stderr)
                        )));
                    }
                }
            }

            if let Some(child) = self.child.as_mut() {
                if let Some(exit) = child.try_wait().map_err(|error| {
                    BrowserControlError::new(format!(
                        "failed to inspect the Chrome process launched with profile {}: {error}",
                        self.profile_dir.display()
                    ))
                })? {
                    let stderr = self.finish_stderr_capture().await;
                    self.child = None;
                    self.endpoint = None;
                    self.clear_targets();
                    self.last_exit = Some(exit.to_string());
                    return Err(BrowserControlError::new(format!(
                        "Chrome exited before publishing its DevTools endpoint: {exit}{}",
                        stderr_suffix(&stderr)
                    )));
                }
            }

            if Instant::now() >= deadline {
                let stderr = self.terminate_child().await;
                return Err(BrowserControlError::new(format!(
                    "Chrome did not publish {} within {} seconds for profile {}{}",
                    DEVTOOLS_ACTIVE_PORT_FILE,
                    startup_timeout.as_secs(),
                    self.profile_dir.display(),
                    stderr_suffix(&stderr)
                )));
            }
            sleep(Duration::from_millis(50)).await;
        }
    }

    fn status_snapshot(&mut self) -> Result<BrowserStatus> {
        if let Some(child) = self.child.as_mut() {
            if let Some(exit) = child.try_wait().map_err(|error| {
                BrowserControlError::new(format!(
                    "failed to inspect the Chrome process launched with profile {}: {error}",
                    self.profile_dir.display()
                ))
            })? {
                self.child = None;
                self.endpoint = None;
                self.clear_targets();
                self.last_exit = Some(exit.to_string());
            }
        }

        if self
            .adopted
            .as_mut()
            .is_some_and(|chrome| chrome.disconnected.try_recv().is_ok())
        {
            self.adopted = None;
            self.endpoint = None;
            self.clear_targets();
        }
        let (state, detail) = if self.endpoint.is_some() {
            (BrowserState::Running, None)
        } else if let Some(exit) = &self.last_exit {
            (BrowserState::Exited, Some(exit.clone()))
        } else {
            (BrowserState::Stopped, None)
        };

        // The window's view: the target any chat used last.
        let target_id = self
            .registry
            .window
            .as_ref()
            .and_then(|key| self.registry.get(key))
            .map(|target| target.target_id.clone());
        let devtools_port = self.endpoint.as_ref().map(|endpoint| endpoint.port);
        let process_id = self.child.as_ref().and_then(|child| child.pid);
        let observed = (state, devtools_port, process_id);
        self.status_changes.send_if_modified(|previous| {
            let changed = *previous != observed;
            *previous = observed;
            changed
        });
        Ok(BrowserStatus {
            state,
            profile_dir: self.profile_dir.clone(),
            devtools_port,
            process_id,
            target_id,
            active_target: self.registry.window.as_ref().map(|key| key.name.clone()),
            detail,
        })
    }

    /// `status` as one chat sees it: the active target is its own.
    pub async fn status_for(&mut self, owner: &str) -> Result<BrowserStatus> {
        let key = self.registry.key(owner, None)?;
        let mut status = self.status().await?;
        let managed = self.registry.get(&key);
        status.target_id = managed.map(|target| target.target_id.clone());
        status.active_target = managed.map(|_| key.name);
        Ok(status)
    }

    /// Refresh process state and adopt a live DevTools endpoint left by
    /// another GitTerm V6 instance using the shared persistent profile.
    pub async fn status(&mut self) -> Result<BrowserStatus> {
        let _ = self.status_snapshot()?;
        if self.child.is_none() && self.endpoint.is_none() {
            let active_port_path = self.profile_dir.join(DEVTOOLS_ACTIVE_PORT_FILE);
            let endpoint = match read_devtools_active_port(&active_port_path) {
                Ok(Some(endpoint)) => endpoint,
                Ok(None) => return self.status_snapshot(),
                Err(error) => {
                    eprintln!("[browser] detect existing Chrome: {error}");
                    return self.status_snapshot();
                }
            };
            if let Some(socket) = endpoint.connect_for_adoption().await {
                self.adopted = Some(AdoptedChrome::new(
                    endpoint.clone(),
                    socket,
                    self.watch_lifetime.clone(),
                    self.browser_exited.clone(),
                ));
                self.endpoint = Some(endpoint);
                self.last_exit = None;
            }
        }
        self.status_snapshot()
    }

    pub async fn navigate_in(
        &mut self,
        owner: &str,
        target: Option<&str>,
        raw_url: &str,
    ) -> Result<NavigationResult> {
        let url = validate_navigation_url(raw_url)?;
        let key = self.registry.key(owner, target)?;
        let session = self.page_session_for(&key).await?;
        let result = session
            .command("Page.navigate", json!({ "url": url.as_str() }))
            .await?;

        if let Some(error_text) = result.get("errorText").and_then(Value::as_str) {
            return Err(BrowserControlError::new(format!(
                "Chrome could not navigate to {}: {error_text}",
                url.as_str()
            )));
        }

        let frame_id = result
            .get("frameId")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserControlError::new("Page.navigate omitted its frameId"))?
            .to_string();
        let loader_id = result
            .get("loaderId")
            .and_then(Value::as_str)
            .map(str::to_string);

        Ok(NavigationResult {
            url: url.into(),
            frame_id,
            loader_id,
        })
    }

    pub async fn snapshot_in(
        &mut self,
        owner: &str,
        target: Option<&str>,
        capture_mode: BrowserCaptureMode,
    ) -> Result<BrowserSnapshot> {
        let key = self.registry.key(owner, target)?;
        let prefix = self.registry.title_prefix(owner);
        let session = self.page_session_for(&key).await?;

        let page_state = session
            .command(
                "Runtime.evaluate",
                json!({
                    "expression": snapshot_expression(),
                    "returnByValue": true,
                    "awaitPromise": true
                }),
            )
            .await?;
        let value = page_state
            .pointer("/result/value")
            .cloned()
            .ok_or_else(|| BrowserControlError::new("Runtime.evaluate omitted snapshot data"))?;
        let state: SnapshotState = serde_json::from_value(value).map_err(|error| {
            BrowserControlError::new(format!("Chrome returned malformed snapshot data: {error}"))
        })?;

        let screenshot_params = match capture_mode {
            BrowserCaptureMode::Viewport => {
                json!({ "format": "png", "captureBeyondViewport": false })
            }
            BrowserCaptureMode::FullPage => {
                full_page_capture_params(session, state.viewport.device_scale_factor).await?
            }
        };
        let screenshot = session
            .command("Page.captureScreenshot", screenshot_params)
            .await?;
        let encoded_png = screenshot
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserControlError::new("Page.captureScreenshot omitted PNG data"))?;
        let screenshot_png = base64::engine::general_purpose::STANDARD
            .decode(encoded_png)
            .map_err(|error| {
                BrowserControlError::new(format!(
                    "Page.captureScreenshot returned invalid base64 PNG data: {error}"
                ))
            })?;
        let (console_errors, failed_requests) = session.diagnostics().await;
        let viewport = self
            .registry
            .get(&key)
            .and_then(|target| target.viewport)
            .unwrap_or(state.viewport);

        Ok(BrowserSnapshot {
            target: key.name,
            capture_mode,
            url: state.url,
            title: strip_owner_prefix(&state.title, &prefix),
            loading_state: state.loading_state,
            visible_text: state.visible_text,
            interactive_elements: state.interactive_elements,
            viewport,
            console_errors,
            failed_requests,
            screenshot_png,
        })
    }

    /// Click one strictly located visible element using CDP mouse events.
    pub async fn click_in(
        &mut self,
        owner: &str,
        target: Option<&str>,
        locator: &BrowserLocator,
    ) -> Result<BrowserActionTarget> {
        let key = self.registry.key(owner, target)?;
        let session = self.page_session_for(&key).await?;
        let target = resolve_locator(session, locator, LocatorPreparation::Point).await?;
        session
            .command(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseMoved",
                    "x": target.x,
                    "y": target.y
                }),
            )
            .await?;
        session
            .command(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mousePressed",
                    "x": target.x,
                    "y": target.y,
                    "button": "left",
                    "buttons": 1,
                    "clickCount": 1
                }),
            )
            .await?;
        session
            .command(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseReleased",
                    "x": target.x,
                    "y": target.y,
                    "button": "left",
                    "buttons": 0,
                    "clickCount": 1
                }),
            )
            .await?;
        Ok(target)
    }

    /// Replace the contents of one editable element and leave it focused.
    pub async fn type_text_in(
        &mut self,
        owner: &str,
        target: Option<&str>,
        locator: &BrowserLocator,
        text: &str,
    ) -> Result<BrowserActionTarget> {
        let key = self.registry.key(owner, target)?;
        let session = self.page_session_for(&key).await?;
        let target = resolve_locator(session, locator, LocatorPreparation::ReplaceText).await?;
        session
            .command("Input.insertText", json!({ "text": text }))
            .await?;
        Ok(target)
    }

    /// Press one supported non-text key against the currently focused element.
    pub async fn press_in(
        &mut self,
        owner: &str,
        target: Option<&str>,
        key: BrowserKey,
    ) -> Result<()> {
        let descriptor = key_descriptor(key);
        let target_key = self.registry.key(owner, target)?;
        let session = self.page_session_for(&target_key).await?;
        let mut key_down = json!({
            "type": if descriptor.text.is_some() { "keyDown" } else { "rawKeyDown" },
            "key": descriptor.key,
            "code": descriptor.code,
            "windowsVirtualKeyCode": descriptor.virtual_key_code,
            "nativeVirtualKeyCode": descriptor.virtual_key_code
        });
        if let Some(text) = descriptor.text {
            key_down["text"] = Value::String(text.to_string());
            key_down["unmodifiedText"] = Value::String(text.to_string());
        }
        session.command("Input.dispatchKeyEvent", key_down).await?;
        session
            .command(
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyUp",
                    "key": descriptor.key,
                    "code": descriptor.code,
                    "windowsVirtualKeyCode": descriptor.virtual_key_code,
                    "nativeVirtualKeyCode": descriptor.virtual_key_code
                }),
            )
            .await?;
        Ok(())
    }

    /// Reload the current page and wait for a new document to finish loading.
    pub async fn reload_in(
        &mut self,
        owner: &str,
        target: Option<&str>,
        ignore_cache: bool,
    ) -> Result<()> {
        let key = self.registry.key(owner, target)?;
        let session = self.page_session_for(&key).await?;
        let previous_time_origin = page_time_origin(session).await?;
        session
            .command("Page.reload", json!({ "ignoreCache": ignore_cache }))
            .await?;
        wait_for_document_ready(
            session,
            Some(previous_time_origin),
            DEFAULT_PAGE_WAIT_TIMEOUT,
        )
        .await
    }

    /// Apply responsive device metrics to the controlled page target.
    pub async fn resize_in(
        &mut self,
        owner: &str,
        target: Option<&str>,
        viewport: BrowserViewport,
    ) -> Result<BrowserViewport> {
        let viewport = viewport.validate()?;
        let key = self.registry.key(owner, target)?;
        let session = self.page_session_for(&key).await?;
        session
            .command(
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": viewport.width,
                    "height": viewport.height,
                    "deviceScaleFactor": viewport.device_scale_factor,
                    "mobile": viewport.mobile
                }),
            )
            .await?;
        self.registry
            .targets
            .get_mut(&key)
            .ok_or_else(|| browser_target_not_found(&key.name))?
            .viewport = Some(viewport);
        Ok(viewport)
    }

    /// Scroll the page at the current viewport center using a CDP wheel event.
    pub async fn scroll_in(
        &mut self,
        owner: &str,
        target: Option<&str>,
        delta_x: f64,
        delta_y: f64,
    ) -> Result<()> {
        validate_scroll_deltas(delta_x, delta_y)?;
        let key = self.registry.key(owner, target)?;
        let session = self.page_session_for(&key).await?;
        let result = session
            .command(
                "Runtime.evaluate",
                json!({
                    "expression": "({ x: window.innerWidth / 2, y: window.innerHeight / 2 })",
                    "returnByValue": true
                }),
            )
            .await?;
        let center: ViewportCenter = serde_json::from_value(
            result
                .pointer("/result/value")
                .cloned()
                .ok_or_else(|| BrowserControlError::new("Chrome omitted viewport center data"))?,
        )
        .map_err(|error| {
            BrowserControlError::new(format!(
                "Chrome returned malformed viewport center data: {error}"
            ))
        })?;
        session
            .command(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseWheel",
                    "x": center.x,
                    "y": center.y,
                    "deltaX": delta_x,
                    "deltaY": delta_y
                }),
            )
            .await?;
        Ok(())
    }

    pub async fn diagnostics_in(
        &mut self,
        owner: &str,
        target: Option<&str>,
    ) -> Result<BrowserDiagnostics> {
        let key = self.registry.key(owner, target)?;
        let session = self.page_session_for(&key).await?;
        let (console_errors, failed_requests) = session.diagnostics().await;
        Ok(BrowserDiagnostics {
            console_errors,
            failed_requests,
        })
    }

    pub async fn dom_outline_in(
        &mut self,
        owner: &str,
        target: Option<&str>,
    ) -> Result<BrowserDomOutline> {
        let key = self.registry.key(owner, target)?;
        let prefix = self.registry.title_prefix(owner);
        let expression = dom_outline_expression(&key.name)?;
        let session = self.page_session_for(&key).await?;
        let mut outline: BrowserDomOutline =
            evaluate_by_value(session, &expression, "DOM outline").await?;
        outline.url =
            sanitize_diagnostic_url(&outline.url).unwrap_or_else(|| "URL unavailable".to_string());
        outline.title = strip_owner_prefix(&outline.title, &prefix);
        Ok(outline)
    }

    pub async fn node_details_in(
        &mut self,
        owner: &str,
        target: Option<&str>,
        selector: &BrowserNodeSelector,
    ) -> Result<BrowserNodeDetails> {
        selector.validate()?;
        let key = self.registry.key(owner, target)?;
        let expression = node_details_expression(&key.name, selector)?;
        let session = self.page_session_for(&key).await?;
        let evaluation: NodeDetailsEvaluation =
            evaluate_by_value(session, &expression, "DOM node details").await?;
        if let Some(error) = evaluation.error {
            return Err(BrowserControlError::new(error));
        }
        evaluation.details.ok_or_else(|| {
            BrowserControlError::new(format!(
                "browser node selector matched {} visible elements; expected exactly one",
                evaluation.match_count
            ))
        })
    }

    /// Wait for page state with a bounded, explicit timeout.
    pub async fn wait_for_in(
        &mut self,
        owner: &str,
        target: Option<&str>,
        condition: &BrowserWaitCondition,
        max_wait: Duration,
    ) -> Result<()> {
        if max_wait.is_zero() {
            return Err(BrowserControlError::new(
                "browser wait timeout must be greater than zero",
            ));
        }
        validate_wait_condition(condition)?;
        let key = self.registry.key(owner, target)?;
        let session = self.page_session_for(&key).await?;
        wait_for_condition(session, condition, max_wait).await
    }

    /// Wait until the current document reports a complete loading state.
    pub async fn wait_for_ready_in(
        &mut self,
        owner: &str,
        target: Option<&str>,
        max_wait: Duration,
    ) -> Result<()> {
        self.wait_for_in(
            owner,
            target,
            &BrowserWaitCondition::LoadingState {
                state: BrowserLoadingState::Complete,
            },
            max_wait,
        )
        .await
    }

    /// Bring the window's page forward for the user: the target a chat used
    /// last, or else whichever page Chrome lists first, without claiming it
    /// for any chat.
    pub async fn focus(&mut self) -> Result<()> {
        let endpoint = self.running_endpoint()?;
        let live_targets = list_page_targets(endpoint.port).await?;
        self.registry.retain_live(&live_targets);
        if let Some(key) = self.registry.window.clone() {
            self.page_session_for(&key)
                .await?
                .command("Page.bringToFront", json!({}))
                .await?;
            return Ok(());
        }
        let websocket_url = live_targets
            .iter()
            .filter(|target| target.kind == "page")
            .find_map(|target| target.web_socket_debugger_url.clone());
        let websocket_url = match websocket_url {
            Some(websocket_url) => websocket_url,
            None => {
                eprintln!("Chrome has no page to bring forward; creating a window");
                let browser_session = self.browser_session().await?;
                let result = browser_session
                    .command(
                        "Target.createTarget",
                        json!({ "url": "about:blank", "newWindow": true }),
                    )
                    .await?;
                let target_id =
                    result
                        .get("targetId")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            BrowserControlError::new("Target.createTarget omitted its targetId")
                        })?;
                let deadline = Instant::now() + TARGET_STARTUP_TIMEOUT;
                loop {
                    let live_targets = list_page_targets(endpoint.port).await?;
                    if let Some(websocket_url) = live_targets
                        .iter()
                        .find(|target| target.id == target_id && target.kind == "page")
                        .and_then(|target| target.web_socket_debugger_url.clone())
                    {
                        break websocket_url;
                    }
                    if Instant::now() >= deadline {
                        return Err(BrowserControlError::new(format!(
                            "created browser window '{target_id}' but Chrome did not list it within {} seconds",
                            TARGET_STARTUP_TIMEOUT.as_secs()
                        )));
                    }
                    sleep(Duration::from_millis(25)).await;
                }
            }
        };
        CdpSession::connect(&websocket_url)
            .await?
            .command("Page.bringToFront", json!({}))
            .await?;
        Ok(())
    }

    pub async fn open_target(
        &mut self,
        owner: &str,
        name: &str,
        raw_url: &str,
    ) -> Result<BrowserTargetInfo> {
        let key = self.registry.key(owner, Some(name))?;
        let url = validate_navigation_url(raw_url)?;
        if self.registry.get(&key).is_some() {
            return Err(BrowserControlError::new(format!(
                "browser target '{}' already exists",
                key.name
            )));
        }
        let session = self.browser_session().await?;
        let result = session
            .command("Target.createTarget", json!({ "url": url.as_str() }))
            .await?;
        let target_id = result
            .get("targetId")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserControlError::new("Target.createTarget omitted its targetId"))?
            .to_string();
        self.registry.targets.insert(
            key.clone(),
            ManagedBrowserTarget::unattached(target_id.clone()),
        );
        self.registry.mark_active(&key);
        let deadline = Instant::now() + TARGET_STARTUP_TIMEOUT;
        loop {
            match self.focus_key(&key).await {
                Ok(()) => break,
                Err(_) if Instant::now() < deadline => sleep(Duration::from_millis(25)).await,
                Err(error) => {
                    let cleanup = close_incomplete_target(&session, &target_id).await;
                    self.registry.remove(&key);
                    return Err(BrowserControlError::new(format!(
                        "created browser target '{}' but could not initialize it within {} seconds: {error}; {cleanup}",
                        key.name,
                        TARGET_STARTUP_TIMEOUT.as_secs()
                    )));
                }
            }
        }
        Ok(BrowserTargetInfo {
            name: key.name,
            target_id,
            url: url.into(),
            title: String::new(),
            active: true,
        })
    }

    /// The caller's own targets. A caller with none gets its default
    /// target opened, as on its first page operation, unless this
    /// controller never opens one ([`DefaultTarget::Never`]): then the list
    /// is empty.
    pub async fn targets(&mut self, owner: &str) -> Result<Vec<BrowserTargetInfo>> {
        let default_key = self
            .registry
            .key(owner, Some(DEFAULT_BROWSER_TARGET_NAME))?;
        let endpoint = self.running_endpoint()?;
        let mut live_targets = list_page_targets(endpoint.port).await?;
        self.registry.retain_live(&live_targets);
        if !self.registry.owns_any(owner) && self.default_target == DefaultTarget::OpenOnFirstUse {
            self.page_session_for(&default_key).await?;
            live_targets = list_page_targets(endpoint.port).await?;
        }
        Ok(self.registry.infos(owner, &live_targets))
    }

    pub async fn focus_target(&mut self, owner: &str, name: &str) -> Result<()> {
        let key = self.registry.key(owner, Some(name))?;
        self.focus_key(&key).await
    }

    async fn focus_key(&mut self, key: &TargetKey) -> Result<()> {
        self.page_session_for(key)
            .await?
            .command("Page.bringToFront", json!({}))
            .await?;
        Ok(())
    }

    pub async fn record_start(
        &mut self,
        owner: &str,
        target: Option<&str>,
        label: &str,
    ) -> Result<()> {
        let key = self.registry.key(owner, target)?;
        self.page_session_for(&key).await?;
        let target_id = self
            .registry
            .get(&key)
            .ok_or_else(|| browser_target_not_found(&key.name))?
            .target_id
            .clone();
        self.record_target(key, &target_id, label).await
    }

    pub async fn record_stop(&self, owner: &str, target: Option<&str>) -> Result<Recording> {
        let key = self.registry.key(owner, target)?;
        self.recordings.stop(&key).await
    }

    async fn record_target(&mut self, key: TargetKey, target_id: &str, label: &str) -> Result<()> {
        let targets = list_page_targets(self.running_endpoint()?.port).await?;
        let target = targets
            .iter()
            .find(|target| target.id == target_id && target.kind == "page")
            .ok_or_else(|| browser_target_not_found(&key.name))?;
        let websocket = target
            .web_socket_debugger_url
            .as_deref()
            .ok_or_else(|| BrowserControlError::new("recording target omitted CDP websocket"))?;
        self.recordings
            .start(key, websocket, &target.url, label)
            .await
    }

    pub async fn close_target(&mut self, owner: &str, name: &str) -> Result<()> {
        let key = self.registry.key(owner, Some(name))?;
        self.recordings.finish_target(&key).await?;
        let target_id = self
            .registry
            .get(&key)
            .ok_or_else(|| browser_target_not_found(&key.name))?
            .target_id
            .clone();
        let session = self.browser_session().await?;
        let result = session
            .command("Target.closeTarget", json!({ "targetId": target_id }))
            .await?;
        if result.get("success").and_then(Value::as_bool) != Some(true) {
            return Err(BrowserControlError::new(format!(
                "Chrome did not close browser target '{}'",
                key.name
            )));
        }
        self.registry.remove(&key);
        Ok(())
    }

    /// An agent's disconnect (TRU-176): close the caller's own targets and
    /// drop their sessions. Chrome keeps running, and other chats' targets
    /// and the user's tabs are untouched; stopping the whole browser is the
    /// user's action in GitTerm's UI (`disconnect`). With Chrome not
    /// running there is nothing to close, and the targets are forgotten.
    pub async fn disconnect_owner(&mut self, owner: &str) -> Result<BrowserOwnerDisconnect> {
        self.registry.key(owner, None)?;
        self.recordings
            .finish_owners(Some(&HashSet::from([owner.to_string()])))
            .await?;
        let browser_running = self.status_snapshot()?.state == BrowserState::Running;
        let session = if browser_running {
            let endpoint = self.running_endpoint()?;
            let live_targets = list_page_targets(endpoint.port).await?;
            self.registry.retain_live(&live_targets);
            Some(self.browser_session().await?)
        } else {
            None
        };
        let mut keys = self.registry.owned_keys(owner);
        keys.sort_by(|left, right| left.name.cmp(&right.name));
        let mut closed_targets = Vec::new();
        let mut failures = Vec::new();
        for key in keys {
            let Some(managed) = self.registry.remove(&key) else {
                continue;
            };
            let Some(session) = session.as_ref() else {
                closed_targets.push(key.name);
                continue;
            };
            match session
                .command(
                    "Target.closeTarget",
                    json!({ "targetId": managed.target_id }),
                )
                .await
            {
                Ok(result) if result.get("success").and_then(Value::as_bool) == Some(true) => {
                    closed_targets.push(key.name);
                }
                Ok(_) => failures.push(format!("'{}': Chrome did not close it", key.name)),
                Err(error) => failures.push(format!("'{}': {error}", key.name)),
            }
        }
        if failures.is_empty() {
            Ok(BrowserOwnerDisconnect {
                closed_targets,
                browser_running,
            })
        } else {
            Err(BrowserControlError::new(format!(
                "disconnected this chat from the browser, but could not close its targets {}; they stay open as the user's tabs",
                failures.join("; ")
            )))
        }
    }

    /// Give up the targets of chats that closed (TRU-176). Their tabs stay
    /// open without the owner prefix and belong to the user from then on,
    /// like any tab GitTerm did not open for a chat.
    pub async fn release_owners(&mut self, owners: &HashSet<String>) -> Result<()> {
        let mut failures = Vec::new();
        if let Err(error) = self.recordings.finish_owners(Some(owners)).await {
            failures.push(error.to_string());
        }
        for (key, mut managed) in self.registry.release(owners) {
            let Some(session) = managed
                .session
                .as_ref()
                .filter(|session| !session.is_finished())
            else {
                continue;
            };
            if let Err(error) = set_owner_title(session, &mut managed.title_script, None).await {
                failures.push(format!("'{}': {error}", key.name));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(BrowserControlError::new(format!(
                "released the closed chats' browser targets, but could not clear the owner prefix of {}",
                failures.join("; ")
            )))
        }
    }

    /// Record each chat's display label and re-mark the open tabs of any
    /// chat whose label changed (TRU-176). `labels` names every live chat.
    pub async fn set_owner_labels(&mut self, labels: HashMap<String, String>) -> Result<()> {
        self.registry.labels = labels
            .into_iter()
            .filter_map(|(owner, label)| owner_label(&label).map(|label| (owner, label)))
            .collect::<HashMap<_, _>>();
        let pending = self
            .registry
            .targets
            .iter()
            .filter_map(|(key, managed)| {
                let prefix = self.registry.title_prefix(&key.owner);
                (managed.title_prefix.as_ref() != Some(&prefix)).then(|| (key.clone(), prefix))
            })
            .collect::<Vec<_>>();
        let mut failures = Vec::new();
        for (key, prefix) in pending {
            let Some(managed) = self.registry.targets.get_mut(&key) else {
                continue;
            };
            let Some(session) = managed
                .session
                .as_ref()
                .filter(|session| !session.is_finished())
            else {
                continue;
            };
            managed.title_prefix = None;
            match set_owner_title(session, &mut managed.title_script, Some(&prefix)).await {
                Ok(()) => managed.title_prefix = Some(prefix),
                Err(error) => failures.push(format!("'{}': {error}", key.name)),
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(BrowserControlError::new(format!(
                "could not update the owner prefix of browser targets {}",
                failures.join("; ")
            )))
        }
    }

    /// Application shutdown uses CDP's graceful close, never a process signal.
    pub async fn disconnect_gracefully(&mut self) -> Result<()> {
        self.recordings.finish_owners(None).await?;
        // Quit can cancel Open after spawning our child but before it publishes
        // DevToolsActivePort. Retain ownership and finish endpoint verification
        // so cancellation cannot turn graceful cleanup into an early refusal.
        timeout(DEFAULT_STARTUP_TIMEOUT, async {
            while self.child.is_some() && self.endpoint.is_none() {
                self.status_snapshot()?;
                if self.child.is_none() {
                    break;
                }
                if let Some(endpoint) =
                    read_devtools_active_port(&self.profile_dir.join(DEVTOOLS_ACTIVE_PORT_FILE))?
                {
                    if list_page_targets(endpoint.port).await.is_ok() {
                        self.endpoint = Some(endpoint);
                        break;
                    }
                }
                sleep(Duration::from_millis(50)).await;
            }
            Ok::<_, BrowserControlError>(())
        })
        .await
        .map_err(|_| {
            BrowserControlError::new(
            "shutdown phase browser-startup: timeout waiting for owned Chrome's verified endpoint",
        )
        })??;
        if let Some(child) = self.child.as_mut() {
            if child
                .try_wait()
                .map_err(|error| {
                    BrowserControlError::new(format!("inspect owned Chrome child: {error}"))
                })?
                .is_some()
            {
                self.child.take();
                self.endpoint = None;
            } else if self.endpoint.is_none() {
                return Err(BrowserControlError::new(
                    "refuse graceful browser shutdown: owned child has no verified endpoint",
                ));
            }
        } else if self.endpoint.is_some() {
            // A copied DevToolsActivePort file is not authority to close a
            // browser. An adopted endpoint requires verified manual recovery.
            return Err(BrowserControlError::new(
                "refuse graceful browser shutdown: endpoint has no owned Chrome child",
            ));
        }
        if let Some(endpoint) = self.endpoint.clone() {
            let websocket_url = format!(
                "ws://127.0.0.1:{}{}",
                endpoint.port, endpoint.browser_websocket_path
            );
            let session = CdpSession::connect(&websocket_url).await?;
            if let Err(error) = session.command("Browser.close", json!({})).await {
                if list_page_targets(endpoint.port).await.is_ok() {
                    return Err(error);
                }
            }
            let deadline = Instant::now() + BROWSER_SHUTDOWN_TIMEOUT;
            loop {
                let child_exited = match self.child.as_mut() {
                    Some(child) => child
                        .try_wait()
                        .map_err(|error| {
                            BrowserControlError::new(format!("wait for Chrome: {error}"))
                        })?
                        .is_some(),
                    None => list_page_targets(endpoint.port).await.is_err(),
                };
                if child_exited && verify_profile_released(&self.profile_dir).is_ok() {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(BrowserControlError::new("shutdown phase browser-profile: timeout waiting for Chrome/profile release"));
                }
                sleep(Duration::from_millis(50)).await;
            }
        }
        verify_profile_released(&self.profile_dir)
            .map_err(|error| BrowserControlError::new(error.to_string()))?;
        self.child.take();
        let _ = self.finish_stderr_capture().await;
        self.endpoint = None;
        self.clear_targets();
        self.last_exit = None;
        Ok(())
    }

    pub async fn disconnect(&mut self) -> Result<()> {
        self.recordings.finish_owners(None).await?;
        if let Some(mut child) = self.child.take() {
            child.start_kill();
            timeout(BROWSER_SHUTDOWN_TIMEOUT, child.wait())
                .await
                .map_err(|_| {
                    BrowserControlError::new(format!(
                        "Chrome using V6 profile {} did not exit within {} seconds",
                        self.profile_dir.display(),
                        BROWSER_SHUTDOWN_TIMEOUT.as_secs()
                    ))
                })?
                .map_err(|error| {
                    BrowserControlError::new(format!(
                        "failed while waiting for Chrome using V6 profile {} to exit: {error}",
                        self.profile_dir.display()
                    ))
                })?;
        } else if let Some(endpoint) = self.endpoint.clone() {
            let websocket_url = format!(
                "ws://127.0.0.1:{}{}",
                endpoint.port, endpoint.browser_websocket_path
            );
            let session = CdpSession::connect(&websocket_url).await.map_err(|error| {
                BrowserControlError::new(format!(
                    "failed to connect to the existing V6 browser before disconnecting it: {error}"
                ))
            })?;
            if let Err(error) = session.command("Browser.close", json!({})).await {
                if list_page_targets(endpoint.port).await.is_ok() {
                    return Err(BrowserControlError::new(format!(
                        "failed to close the existing V6 browser on port {}: {error}",
                        endpoint.port
                    )));
                }
            }
            let deadline = Instant::now() + BROWSER_SHUTDOWN_TIMEOUT;
            while list_page_targets(endpoint.port).await.is_ok() {
                if Instant::now() >= deadline {
                    return Err(BrowserControlError::new(format!(
                        "existing V6 browser on port {} did not close within {} seconds",
                        endpoint.port,
                        BROWSER_SHUTDOWN_TIMEOUT.as_secs()
                    )));
                }
                sleep(Duration::from_millis(50)).await;
            }
        }
        let _ = self.finish_stderr_capture().await;
        self.endpoint = None;
        self.adopted = None;
        self.clear_targets();
        self.last_exit = None;
        Ok(())
    }

    fn running_endpoint(&mut self) -> Result<DevToolsEndpoint> {
        let status = self.status_snapshot()?;
        if status.state != BrowserState::Running {
            return Err(BrowserControlError::new(format!(
                "browser is not running for V6 profile {} (state: {:?})",
                self.profile_dir.display(),
                status.state
            )));
        }
        self.endpoint
            .clone()
            .ok_or_else(|| BrowserControlError::new("running browser has no DevTools endpoint"))
    }

    async fn browser_session(&mut self) -> Result<CdpSession> {
        let endpoint = self.running_endpoint()?;
        let websocket_url = format!(
            "ws://127.0.0.1:{}{}",
            endpoint.port, endpoint.browser_websocket_path
        );
        CdpSession::connect(&websocket_url).await
    }

    /// The DevTools session of one owner's target, attached on first use.
    /// Only the owner's default target is opened on demand, and only when
    /// this controller opens one ([`DefaultTarget::OpenOnFirstUse`]); any
    /// other name the owner has not opened (including every other owner's
    /// target) is reported as not found before Chrome is consulted.
    async fn page_session_for(&mut self, key: &TargetKey) -> Result<&CdpSession> {
        let mapped_target_id = self
            .registry
            .get(key)
            .map(|target| target.target_id.clone());
        if mapped_target_id.is_none()
            && (key.name != DEFAULT_BROWSER_TARGET_NAME
                || self.default_target == DefaultTarget::Never)
        {
            return Err(browser_target_not_found(&key.name));
        }
        let endpoint = self.running_endpoint()?;
        let live_targets = list_page_targets(endpoint.port).await?;
        let target = match mapped_target_id.as_deref() {
            Some(target_id) => live_targets
                .iter()
                .find(|target| {
                    target.id == target_id
                        && target.kind == "page"
                        && target.web_socket_debugger_url.is_some()
                })
                .cloned()
                .ok_or_else(|| browser_target_not_found(&key.name))?,
            None => self.open_default_target(&live_targets).await?,
        };
        let target_id = target.id.clone();
        let websocket_url = target.web_socket_debugger_url.clone().ok_or_else(|| {
            BrowserControlError::new("Chrome page target did not expose a WebSocket debugger URL")
        })?;
        let prefix = self.registry.title_prefix(&key.owner);
        let managed = self
            .registry
            .targets
            .entry(key.clone())
            .or_insert_with(|| ManagedBrowserTarget::unattached(target_id.clone()));
        let needs_session = managed.target_id != target_id
            || managed.session.as_ref().is_none_or(CdpSession::is_finished);
        if needs_session {
            let session = CdpSession::connect(&websocket_url).await?;
            session.command("Page.enable", json!({})).await?;
            session.command("Runtime.enable", json!({})).await?;
            session.command("Log.enable", json!({})).await?;
            session.command("Network.enable", json!({})).await?;
            // The owner mark is for the user's eyes; a page that refuses
            // it (mid-navigation, say) must not fail the agent's operation.
            let mut title_script = None;
            let title_prefix =
                match set_owner_title(&session, &mut title_script, Some(&prefix)).await {
                    Ok(()) => Some(prefix),
                    Err(error) => {
                        eprintln!(
                            "could not mark browser target '{}' with its owning chat: {error}",
                            key.name
                        );
                        None
                    }
                };
            managed.target_id = target_id;
            managed.viewport = None;
            managed.session = Some(session);
            managed.title_script = title_script;
            managed.title_prefix = title_prefix;
        }
        self.registry.mark_active(key);
        self.registry
            .get(key)
            .and_then(|managed| managed.session.as_ref())
            .ok_or_else(|| {
                BrowserControlError::new("Chrome page target has no active DevTools session")
            })
    }

    /// A fresh page for a caller's default target: the blank page Chrome
    /// opened at launch while no chat holds it, else a new blank tab. Never
    /// a page someone else is using: the user's tabs stay theirs.
    async fn open_default_target(
        &mut self,
        live_targets: &[DevToolsTarget],
    ) -> Result<DevToolsTarget> {
        if let Some(launch_blank) = self.launch_blank_target.take() {
            if let Some(target) = live_targets.iter().find(|target| {
                target.id == launch_blank
                    && target.kind == "page"
                    && target.url == "about:blank"
                    && target.web_socket_debugger_url.is_some()
                    && !self.registry.is_managed(&target.id)
            }) {
                return Ok(target.clone());
            }
        }
        let session = self.browser_session().await?;
        let result = session
            .command("Target.createTarget", json!({ "url": "about:blank" }))
            .await?;
        let target_id = result
            .get("targetId")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserControlError::new("Target.createTarget omitted its targetId"))?
            .to_string();
        let deadline = Instant::now() + TARGET_STARTUP_TIMEOUT;
        loop {
            let endpoint = self.running_endpoint()?;
            let listed = list_page_targets(endpoint.port).await?;
            if let Some(target) = listed.into_iter().find(|target| {
                target.id == target_id
                    && target.kind == "page"
                    && target.web_socket_debugger_url.is_some()
            }) {
                return Ok(target);
            }
            if Instant::now() >= deadline {
                let cleanup = close_incomplete_target(&session, &target_id).await;
                return Err(BrowserControlError::new(format!(
                    "opened a page for the default browser target '{DEFAULT_BROWSER_TARGET_NAME}' but Chrome did not list it within {} seconds; {cleanup}",
                    TARGET_STARTUP_TIMEOUT.as_secs()
                )));
            }
            sleep(Duration::from_millis(25)).await;
        }
    }

    fn clear_targets(&mut self) {
        self.registry.clear();
        self.launch_blank_target = None;
    }

    async fn terminate_child(&mut self) -> String {
        if let Some(mut child) = self.child.take() {
            child.start_kill();
            let _ = child.wait().await;
        }
        self.endpoint = None;
        self.clear_targets();
        self.finish_stderr_capture().await
    }

    async fn start_stderr_capture(&mut self, mut stderr: tokio::process::ChildStderr) {
        self.stderr_log.lock().await.clear();
        let log = Arc::clone(&self.stderr_log);
        self.stderr_task = Some(tokio::spawn(async move {
            let mut buffer = [0_u8; 2048];
            loop {
                let count = match stderr.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(count) => count,
                };
                let mut captured = log.lock().await;
                captured.extend_from_slice(&buffer[..count]);
                if captured.len() > MAX_CHROME_STDERR_BYTES {
                    let excess = captured.len() - MAX_CHROME_STDERR_BYTES;
                    captured.drain(..excess);
                }
            }
        }));
    }

    async fn finish_stderr_capture(&mut self) -> String {
        if let Some(mut task) = self.stderr_task.take() {
            if timeout(STDERR_CAPTURE_SHUTDOWN_TIMEOUT, &mut task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        }
        String::from_utf8_lossy(&self.stderr_log.lock().await)
            .trim()
            .to_string()
    }
}

fn stderr_suffix(stderr: &str) -> String {
    if stderr.is_empty() {
        String::new()
    } else {
        format!("; Chrome stderr: {stderr}")
    }
}

/// Cloneable serialized access to a single browser controller.
///
/// Every operation holds the same async mutex for its complete CDP sequence,
/// preventing concurrent MCP/tool calls from interleaving input on the page.
#[derive(Default)]
struct BrowserTelemetryState {
    next_activity_id: u64,
    next_evidence_id: u64,
    snapshot: BrowserTelemetrySnapshot,
}

#[derive(Clone)]
pub struct BrowserControlService {
    id: u64,
    controller: Arc<Mutex<BrowserController>>,
    telemetry: Arc<Mutex<BrowserTelemetryState>>,
    telemetry_revision: watch::Sender<u64>,
    status_watch: Arc<StdMutex<Option<DropGuard>>>,
}

impl BrowserControlService {
    pub fn new(v6_global_config_dir: impl AsRef<Path>) -> Self {
        Self::from_controller(BrowserController::new(v6_global_config_dir))
    }

    /// See [`BrowserController::with_profile_dir`].
    pub fn with_profile_dir(profile_dir: PathBuf, default_target: DefaultTarget) -> Self {
        Self::from_controller(BrowserController::with_profile_dir(
            profile_dir,
            default_target,
        ))
    }

    fn from_controller(controller: BrowserController) -> Self {
        let (telemetry_revision, _) = watch::channel(0);
        Self {
            id: NEXT_BROWSER_CONTROL_SERVICE_ID.fetch_add(1, Ordering::Relaxed),
            status_watch: Arc::new(StdMutex::new(Some(
                controller.watch_lifetime.clone().drop_guard(),
            ))),
            controller: Arc::new(Mutex::new(controller)),
            telemetry: Arc::new(Mutex::new(BrowserTelemetryState::default())),
            telemetry_revision,
        }
    }

    /// Subscribe to telemetry revisions. Receivers wake only when browser
    /// activity or retained evidence changes, avoiding UI polling while idle.
    pub fn telemetry_changes(&self) -> watch::Receiver<u64> {
        self.telemetry_revision.subscribe()
    }

    /// Stable identity for consumers that retain one telemetry subscription
    /// per service instance.
    pub fn telemetry_subscription_id(&self) -> u64 {
        self.id
    }

    pub async fn begin_agent_operation(&self, operation: BrowserOperation) -> u64 {
        let mut telemetry = self.telemetry.lock().await;
        telemetry.next_activity_id += 1;
        let id = telemetry.next_activity_id;
        telemetry.snapshot.revision += 1;
        telemetry.snapshot.active_agent_operation = Some(BrowserOperationActivity {
            id,
            operation,
            started_at: SystemTime::now(),
        });
        let revision = telemetry.snapshot.revision;
        drop(telemetry);
        self.telemetry_revision.send_replace(revision);
        id
    }

    pub async fn finish_agent_operation(&self, id: u64, error: Option<String>) {
        let mut telemetry = self.telemetry.lock().await;
        let Some(active) = telemetry.snapshot.active_agent_operation.as_ref() else {
            return;
        };
        if active.id != id {
            return;
        }
        let operation = active.operation;
        telemetry.snapshot.revision += 1;
        telemetry.snapshot.active_agent_operation = None;
        telemetry.snapshot.last_agent_operation = Some(BrowserOperationOutcome {
            operation,
            finished_at: SystemTime::now(),
            error,
        });
        let revision = telemetry.snapshot.revision;
        drop(telemetry);
        self.telemetry_revision.send_replace(revision);
    }

    pub async fn telemetry(&self) -> BrowserTelemetrySnapshot {
        self.telemetry.lock().await.snapshot.clone()
    }

    pub async fn record_start(&self, owner: &str, target: Option<&str>, label: &str) -> Result<()> {
        self.controller
            .lock()
            .await
            .record_start(owner, target, label)
            .await
    }

    pub async fn record_stop(&self, owner: &str, target: Option<&str>) -> Result<Recording> {
        self.controller
            .lock()
            .await
            .record_stop(owner, target)
            .await
    }

    pub(crate) async fn record_target(
        &self,
        key: TargetKey,
        target_id: &str,
        label: &str,
    ) -> Result<()> {
        self.controller
            .lock()
            .await
            .record_target(key, target_id, label)
            .await
    }

    pub(crate) async fn stop_recording_key(&self, key: &TargetKey) -> Result<Recording> {
        self.controller.lock().await.recordings.stop(key).await
    }

    pub(crate) async fn finish_recording_target(&self, key: &TargetKey) -> Result<()> {
        self.controller
            .lock()
            .await
            .recordings
            .finish_target(key)
            .await
    }

    pub(crate) async fn finish_recordings(&self, owners: Option<&HashSet<String>>) -> Result<()> {
        self.controller
            .lock()
            .await
            .recordings
            .finish_owners(owners)
            .await
    }

    pub async fn profile_dir(&self) -> PathBuf {
        self.controller.lock().await.profile_dir().to_path_buf()
    }

    pub async fn launch(&self, options: BrowserLaunchOptions) -> Result<BrowserStatus> {
        self.controller.lock().await.launch(options).await
    }

    pub async fn status(&self) -> Result<BrowserStatus> {
        self.controller.lock().await.status().await
    }

    /// Publish lifecycle changes for this service's single browser host.
    /// Ending its watch permanently stops the adopted browser's observer.
    pub async fn watch_status(
        &self,
        stop: CancellationToken,
        mut changed: impl FnMut() + Send,
    ) -> Result<()> {
        let _close_socket = self
            .status_watch
            .lock()
            .expect("browser status watch poisoned")
            .take()
            .ok_or_else(|| BrowserControlError::new("browser status watch already claimed"))?;
        tokio::select! {
            biased;
            _ = stop.cancelled() => {}
            _ = self.observe_status(&mut changed) => {}
        }
        Ok(())
    }

    async fn observe_status(&self, changed: &mut (impl FnMut() + Send)) {
        let (mut status, exited) = {
            let controller = self.controller.lock().await;
            (
                controller.status_changes.subscribe(),
                controller.browser_exited.clone(),
            )
        };
        // A previously launched Chrome can survive this agent's restart.
        if let Err(error) = self.status().await {
            eprintln!("[browser] detect existing Chrome: {error}");
        }
        loop {
            tokio::select! {
                result = status.changed() => {
                    if result.is_err() {
                        break;
                    }
                    changed();
                }
                _ = exited.notified() => {
                    if let Err(error) = self.controller.lock().await.status_snapshot() {
                        eprintln!("[browser] observe Chrome exit: {error}");
                    }
                }
            }
        }
    }

    /// Browser status as one chat sees it: its own active target.
    pub async fn status_for(&self, owner: &str) -> Result<BrowserStatus> {
        self.controller.lock().await.status_for(owner).await
    }

    pub async fn navigate_in(
        &self,
        owner: &str,
        target: Option<&str>,
        url: &str,
    ) -> Result<NavigationResult> {
        self.controller
            .lock()
            .await
            .navigate_in(owner, target, url)
            .await
    }

    pub async fn snapshot(&self, owner: &str) -> Result<BrowserSnapshot> {
        self.capture(owner, None, "Snapshot", BrowserCaptureMode::Viewport)
            .await
    }

    pub async fn capture(
        &self,
        owner: &str,
        target: Option<&str>,
        label: &str,
        capture_mode: BrowserCaptureMode,
    ) -> Result<BrowserSnapshot> {
        let label = validate_evidence_label(label)?;
        let snapshot = self
            .controller
            .lock()
            .await
            .snapshot_in(owner, target, capture_mode)
            .await?;
        self.record_evidence(owner, label, &snapshot).await;
        Ok(snapshot)
    }

    /// Retain one labelled capture in the bounded memory-only evidence set,
    /// returning its evidence id. Both engines' captures land here.
    pub(crate) async fn record_evidence(
        &self,
        owner: &str,
        label: &str,
        snapshot: &BrowserSnapshot,
    ) -> u64 {
        let mut telemetry = self.telemetry.lock().await;
        telemetry.next_evidence_id += 1;
        let id = telemetry.next_evidence_id;
        telemetry.snapshot.revision += 1;
        let evidence = BrowserEvidence {
            id,
            owner: owner.to_string(),
            target: snapshot.target.clone(),
            label: label.to_string(),
            capture_mode: snapshot.capture_mode,
            title: snapshot.title.clone(),
            display_url: sanitize_diagnostic_url(&snapshot.url),
            viewport: snapshot.viewport,
            captured_at: SystemTime::now(),
            console_error_count: snapshot.console_errors.len(),
            failed_request_count: snapshot.failed_requests.len(),
            screenshot_png: Arc::new(snapshot.screenshot_png.clone()),
        };
        retain_browser_evidence(&mut telemetry.snapshot, evidence);
        let revision = telemetry.snapshot.revision;
        drop(telemetry);
        self.telemetry_revision.send_replace(revision);
        id
    }

    /// The newest retained evidence `owner` captured of its `target` under
    /// `label`: a diff baseline (TRU-177). Never another owner's.
    pub(crate) async fn owned_evidence(
        &self,
        owner: &str,
        target: &str,
        label: &str,
    ) -> Option<BrowserEvidence> {
        self.telemetry
            .lock()
            .await
            .snapshot
            .evidence
            .iter()
            .filter(|evidence| {
                evidence.owner == owner && evidence.target == target && evidence.label == label
            })
            .max_by_key(|evidence| evidence.id)
            .cloned()
    }

    /// The ids of every evidence entry still retained.
    pub(crate) async fn retained_evidence_ids(&self) -> HashSet<u64> {
        self.telemetry
            .lock()
            .await
            .snapshot
            .evidence
            .iter()
            .map(|evidence| evidence.id)
            .collect()
    }

    /// The running browser's DevTools port, adopting a live endpoint another
    /// instance left in the shared profile, as `status` does.
    pub(crate) async fn running_devtools_port(&self) -> Result<u16> {
        let mut controller = self.controller.lock().await;
        controller.status().await?;
        controller.running_endpoint().map(|endpoint| endpoint.port)
    }

    pub async fn targets(&self, owner: &str) -> Result<Vec<BrowserTargetInfo>> {
        self.controller.lock().await.targets(owner).await
    }

    pub async fn open_target(
        &self,
        owner: &str,
        name: &str,
        url: &str,
    ) -> Result<BrowserTargetInfo> {
        self.controller
            .lock()
            .await
            .open_target(owner, name, url)
            .await
    }

    pub async fn focus_target(&self, owner: &str, name: &str) -> Result<()> {
        self.controller.lock().await.focus_target(owner, name).await
    }

    pub async fn close_target(&self, owner: &str, name: &str) -> Result<()> {
        self.controller.lock().await.close_target(owner, name).await
    }

    pub async fn click_in(
        &self,
        owner: &str,
        target: Option<&str>,
        locator: &BrowserLocator,
    ) -> Result<BrowserActionTarget> {
        self.controller
            .lock()
            .await
            .click_in(owner, target, locator)
            .await
    }

    pub async fn type_text_in(
        &self,
        owner: &str,
        target: Option<&str>,
        locator: &BrowserLocator,
        text: &str,
    ) -> Result<BrowserActionTarget> {
        self.controller
            .lock()
            .await
            .type_text_in(owner, target, locator, text)
            .await
    }

    pub async fn press_in(&self, owner: &str, target: Option<&str>, key: BrowserKey) -> Result<()> {
        self.controller
            .lock()
            .await
            .press_in(owner, target, key)
            .await
    }

    pub async fn reload_in(
        &self,
        owner: &str,
        target: Option<&str>,
        ignore_cache: bool,
    ) -> Result<()> {
        self.controller
            .lock()
            .await
            .reload_in(owner, target, ignore_cache)
            .await
    }

    pub async fn resize_in(
        &self,
        owner: &str,
        target: Option<&str>,
        viewport: BrowserViewport,
    ) -> Result<BrowserViewport> {
        self.controller
            .lock()
            .await
            .resize_in(owner, target, viewport)
            .await
    }

    pub async fn scroll_in(
        &self,
        owner: &str,
        target: Option<&str>,
        delta_x: f64,
        delta_y: f64,
    ) -> Result<()> {
        self.controller
            .lock()
            .await
            .scroll_in(owner, target, delta_x, delta_y)
            .await
    }

    pub async fn diagnostics_in(
        &self,
        owner: &str,
        target: Option<&str>,
    ) -> Result<BrowserDiagnostics> {
        self.controller
            .lock()
            .await
            .diagnostics_in(owner, target)
            .await
    }

    pub async fn dom_outline_in(
        &self,
        owner: &str,
        target: Option<&str>,
    ) -> Result<BrowserDomOutline> {
        self.controller
            .lock()
            .await
            .dom_outline_in(owner, target)
            .await
    }

    pub async fn node_details_in(
        &self,
        owner: &str,
        target: Option<&str>,
        selector: &BrowserNodeSelector,
    ) -> Result<BrowserNodeDetails> {
        self.controller
            .lock()
            .await
            .node_details_in(owner, target, selector)
            .await
    }

    pub async fn wait_for_ready_in(
        &self,
        owner: &str,
        target: Option<&str>,
        max_wait: Duration,
    ) -> Result<()> {
        self.controller
            .lock()
            .await
            .wait_for_ready_in(owner, target, max_wait)
            .await
    }

    pub async fn wait_for_in(
        &self,
        owner: &str,
        target: Option<&str>,
        condition: &BrowserWaitCondition,
        max_wait: Duration,
    ) -> Result<()> {
        self.controller
            .lock()
            .await
            .wait_for_in(owner, target, condition, max_wait)
            .await
    }

    /// The UI's Focus: bring the window's page forward for the user.
    pub async fn focus(&self) -> Result<()> {
        self.controller.lock().await.focus().await
    }

    /// The chats that closed give up their targets (TRU-176); the tabs stay
    /// open and become the user's.
    pub async fn release_owners(&self, owners: &HashSet<String>) -> Result<()> {
        self.controller.lock().await.release_owners(owners).await
    }

    /// Every live chat's display label, for its tabs' title prefix.
    pub async fn set_owner_labels(&self, labels: HashMap<String, String>) -> Result<()> {
        self.controller.lock().await.set_owner_labels(labels).await
    }

    /// Graceful application shutdown, with profile release verified.
    pub async fn disconnect_gracefully(&self) -> Result<()> {
        self.controller.lock().await.disconnect_gracefully().await
    }

    /// Stop the whole browser: the user's action in GitTerm's UI only.
    pub async fn disconnect(&self) -> Result<()> {
        let mut controller = self.controller.lock().await;
        controller.disconnect().await?;
        controller.status_snapshot().map(|_| ())
    }

    /// An agent's disconnect: close the caller's own targets, leaving
    /// Chrome, other chats' targets and the user's tabs alone.
    pub async fn disconnect_owner(&self, owner: &str) -> Result<BrowserOwnerDisconnect> {
        self.controller.lock().await.disconnect_owner(owner).await
    }

    /// Test seam: claim a page target for `owner` without Chrome.
    #[cfg(test)]
    pub(crate) async fn insert_test_target(&self, owner: &str, name: &str, target_id: &str) {
        let mut controller = self.controller.lock().await;
        let key = TargetKey::new(owner, name);
        controller.registry.targets.insert(
            key.clone(),
            ManagedBrowserTarget::unattached(target_id.to_string()),
        );
        controller.registry.mark_active(&key);
    }

    #[cfg(test)]
    pub(crate) async fn own_test_child(&self, child: Child) {
        let mut controller = self.controller.lock().await;
        controller.child = Some(ChromeChild::new(child, controller.browser_exited.clone()));
    }

    /// Test seam: treat a `test_support::FakeDevTools` as the running
    /// browser.
    #[cfg(test)]
    pub(crate) async fn attach_test_devtools(&self, port: u16) {
        self.controller.lock().await.endpoint = Some(DevToolsEndpoint {
            port,
            browser_websocket_path: "/devtools/browser/fake".to_string(),
        });
    }
}

/// A stand-in for Chrome's DevTools endpoint, for tests that must observe
/// which CDP commands an operation sends without launching Chrome.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use tokio::io::AsyncWriteExt;

    type ListGate =
        Arc<std::sync::Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>>;

    type OnClose = Arc<std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>>;

    pub(crate) struct FakeDevTools {
        pub port: u16,
        /// Page target ids Chrome would list; closing one removes it.
        pub pages: Arc<std::sync::Mutex<Vec<String>>>,
        /// Every CDP method received, with its `targetId` when it has one.
        pub calls: Arc<std::sync::Mutex<Vec<String>>>,
        pub created_target_params: Arc<std::sync::Mutex<Vec<Value>>>,
        pub on_close: OnClose,
        pub next_list_gate: ListGate,
        server: JoinHandle<()>,
    }

    impl Drop for FakeDevTools {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    impl FakeDevTools {
        pub(crate) async fn start(pages: &[&str]) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let pages = Arc::new(std::sync::Mutex::new(
                pages
                    .iter()
                    .map(|page| page.to_string())
                    .collect::<Vec<_>>(),
            ));
            let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
            let created_target_params = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (server_pages, server_calls, server_created_target_params) = (
                Arc::clone(&pages),
                Arc::clone(&calls),
                Arc::clone(&created_target_params),
            );
            let on_close: OnClose = Default::default();
            let server_close = on_close.clone();
            let next_list_gate: ListGate = Default::default();
            let server_list_gate = next_list_gate.clone();
            let server = tokio::spawn(async move {
                loop {
                    let Ok((socket, _)) = listener.accept().await else {
                        return;
                    };
                    let (pages, calls, created_target_params) = (
                        Arc::clone(&server_pages),
                        Arc::clone(&server_calls),
                        Arc::clone(&server_created_target_params),
                    );
                    tokio::spawn(serve(
                        socket,
                        port,
                        pages,
                        calls,
                        created_target_params,
                        server_close.clone(),
                        server_list_gate.clone(),
                    ));
                }
            });
            Self {
                port,
                pages,
                calls,
                created_target_params,
                on_close,
                next_list_gate,
                server,
            }
        }
    }

    async fn serve(
        mut socket: tokio::net::TcpStream,
        port: u16,
        pages: Arc<std::sync::Mutex<Vec<String>>>,
        calls: Arc<std::sync::Mutex<Vec<String>>>,
        created_target_params: Arc<std::sync::Mutex<Vec<Value>>>,
        on_close: OnClose,
        next_list_gate: ListGate,
    ) {
        let mut head = [0_u8; 16];
        let Ok(read) = socket.peek(&mut head).await else {
            return;
        };
        if head[..read].starts_with(b"GET /json/list") {
            let gate = next_list_gate.lock().unwrap().take();
            if let Some((started, release)) = gate {
                started.notify_one();
                release.notified().await;
            }
            let mut request = [0_u8; 4096];
            let _ = socket.read(&mut request).await;
            let listed = pages
                .lock()
                .unwrap()
                .iter()
                .map(|id| {
                    json!({
                        "id": id,
                        "type": "page",
                        "url": format!("https://example.com/{id}"),
                        "title": id,
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/{id}"),
                    })
                })
                .collect::<Vec<_>>();
            let body = Value::Array(listed).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            return;
        }
        let Ok(mut websocket) = tokio_tungstenite::accept_async(socket).await else {
            return;
        };
        while let Some(Ok(Message::Text(text))) = websocket.next().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            let method = request["method"].as_str().unwrap_or_default().to_string();
            let target_id = request["params"]["targetId"].as_str().map(str::to_string);
            calls.lock().unwrap().push(match &target_id {
                Some(target_id) => format!("{method}:{target_id}"),
                None => method.clone(),
            });
            let result = match (method.as_str(), target_id) {
                ("Target.closeTarget", Some(target_id)) => {
                    pages.lock().unwrap().retain(|page| *page != target_id);
                    json!({ "success": true })
                }
                ("Target.createTarget", None) => {
                    created_target_params
                        .lock()
                        .unwrap()
                        .push(request["params"].clone());
                    let count = created_target_params.lock().unwrap().len();
                    let target = if count == 1 {
                        "created-page".to_string()
                    } else {
                        format!("created-page-{count}")
                    };
                    pages.lock().unwrap().push(target.clone());
                    json!({ "targetId": target })
                }
                _ => json!({}),
            };
            let reply = json!({ "id": request["id"], "result": result }).to_string();
            if websocket.send(Message::Text(reply)).await.is_err() {
                return;
            }
            if method == "Browser.close" {
                if let Some(close) = on_close.lock().unwrap().take() {
                    close();
                }
            }
        }
    }
}

fn retain_browser_evidence(snapshot: &mut BrowserTelemetrySnapshot, evidence: BrowserEvidence) {
    if let Some(index) = snapshot.evidence.iter().position(|retained| {
        retained.owner == evidence.owner
            && retained.target == evidence.target
            && retained.label == evidence.label
            && retained.capture_mode == evidence.capture_mode
            && retained.viewport == evidence.viewport
    }) {
        snapshot.evidence[index] = evidence.clone();
    } else {
        snapshot.evidence.push(evidence.clone());
    }
    if snapshot.evidence.len() > MAX_RETAINED_EVIDENCE {
        if let Some((oldest, _)) = snapshot
            .evidence
            .iter()
            .enumerate()
            .min_by_key(|(_, retained)| retained.id)
        {
            snapshot.evidence.remove(oldest);
        }
    }
    snapshot.latest_evidence = Some(evidence);
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SnapshotState {
    pub(crate) url: String,
    pub(crate) title: String,
    pub(crate) loading_state: String,
    pub(crate) visible_text: String,
    pub(crate) interactive_elements: Vec<InteractiveElement>,
    pub(crate) viewport: BrowserViewport,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NodeDetailsEvaluation {
    pub(crate) error: Option<String>,
    pub(crate) match_count: usize,
    pub(crate) details: Option<BrowserNodeDetails>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ViewportCenter {
    pub(crate) x: f64,
    pub(crate) y: f64,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum LocatorPreparation {
    ResolveOnly,
    Point,
    ReplaceText,
}

impl LocatorPreparation {
    fn as_str(self) -> &'static str {
        match self {
            Self::ResolveOnly => "resolve_only",
            Self::Point => "point",
            Self::ReplaceText => "replace_text",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocatorResolution {
    match_count: usize,
    target: Option<ResolvedActionTarget>,
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolvedActionTarget {
    tag: String,
    role: Option<String>,
    name: Option<String>,
    x: f64,
    y: f64,
    disabled: bool,
}

async fn resolve_locator(
    session: &CdpSession,
    locator: &BrowserLocator,
    preparation: LocatorPreparation,
) -> Result<BrowserActionTarget> {
    locator.validate()?;
    let expression = locator_expression(locator, preparation)?;
    let result = session
        .command(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": true
            }),
        )
        .await?;
    let value = result
        .pointer("/result/value")
        .cloned()
        .ok_or_else(|| BrowserControlError::new("Chrome omitted locator resolution data"))?;
    let resolution: LocatorResolution = serde_json::from_value(value).map_err(|error| {
        BrowserControlError::new(format!("Chrome returned malformed locator data: {error}"))
    })?;
    action_target_from_resolution(resolution)
}

pub(crate) fn validate_scroll_deltas(delta_x: f64, delta_y: f64) -> Result<()> {
    const MAX_SCROLL_DELTA: f64 = 100_000.0;
    if !delta_x.is_finite()
        || !delta_y.is_finite()
        || delta_x.abs() > MAX_SCROLL_DELTA
        || delta_y.abs() > MAX_SCROLL_DELTA
    {
        return Err(BrowserControlError::new(format!(
            "browser scroll deltas must be finite and between -{MAX_SCROLL_DELTA} and {MAX_SCROLL_DELTA}"
        )));
    }
    Ok(())
}

/// The one enabled element a strict locator resolved to, or why it did not
/// resolve to exactly one. Shared by both engines (TRU-177).
pub(crate) fn action_target_from_resolution(
    resolution: LocatorResolution,
) -> Result<BrowserActionTarget> {
    if let Some(error) = resolution.error {
        return Err(BrowserControlError::new(format!(
            "browser locator could not be resolved: {error}"
        )));
    }
    if resolution.match_count == 0 {
        return Err(BrowserControlError::new(
            "browser locator matched no visible elements",
        ));
    }
    if resolution.match_count > 1 {
        return Err(BrowserControlError::new(format!(
            "browser locator is ambiguous: matched {} visible elements",
            resolution.match_count
        )));
    }
    let target = resolution.target.ok_or_else(|| {
        BrowserControlError::new("Chrome omitted the uniquely resolved browser target")
    })?;
    if target.disabled {
        return Err(BrowserControlError::new(format!(
            "browser locator resolved to a disabled {} element",
            target.tag
        )));
    }
    Ok(BrowserActionTarget {
        tag: target.tag,
        role: target.role,
        name: target.name,
        x: target.x,
        y: target.y,
    })
}

async fn page_time_origin(session: &CdpSession) -> Result<f64> {
    let result = session
        .command(
            "Runtime.evaluate",
            json!({
                "expression": "performance.timeOrigin",
                "returnByValue": true
            }),
        )
        .await?;
    result
        .pointer("/result/value")
        .and_then(Value::as_f64)
        .ok_or_else(|| BrowserControlError::new("Chrome omitted the page time origin"))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DocumentReadyState {
    loading_state: String,
    time_origin: f64,
}

async fn wait_for_document_ready(
    session: &CdpSession,
    previous_time_origin: Option<f64>,
    max_wait: Duration,
) -> Result<()> {
    let deadline = Instant::now() + max_wait;
    loop {
        let response = session
            .command(
                "Runtime.evaluate",
                json!({
                    "expression": "({ loadingState: document.readyState, timeOrigin: performance.timeOrigin })",
                    "returnByValue": true
                }),
            )
            .await;
        let detail = match response {
            Ok(result) => {
                let value = result.pointer("/result/value").cloned().ok_or_else(|| {
                    BrowserControlError::new("Chrome omitted document readiness data")
                })?;
                let state: DocumentReadyState = serde_json::from_value(value).map_err(|error| {
                    BrowserControlError::new(format!(
                        "Chrome returned malformed document readiness data: {error}"
                    ))
                })?;
                let is_new_document = previous_time_origin
                    .map(|previous| state.time_origin != previous)
                    .unwrap_or(true);
                if state.loading_state == "complete" && is_new_document {
                    return Ok(());
                }
                format!("last loading state: {}", state.loading_state)
            }
            Err(error) => {
                // A navigation can briefly destroy the JavaScript execution
                // context. Retry within the explicit wait window and surface
                // the final CDP error if readiness never returns.
                format!("last CDP error: {error}")
            }
        };

        if Instant::now() >= deadline {
            return Err(BrowserControlError::new(format!(
                "page did not become ready within {} ms ({detail})",
                max_wait.as_millis()
            )));
        }
        sleep(Duration::from_millis(50)).await;
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WaitEvaluation {
    matched: bool,
    detail: String,
}

pub(crate) fn validate_wait_condition(condition: &BrowserWaitCondition) -> Result<()> {
    match condition {
        BrowserWaitCondition::Locator { locator } => locator.validate(),
        BrowserWaitCondition::Text { text, .. } => BrowserLocator::Text {
            text: text.clone(),
            exact: false,
        }
        .validate(),
        BrowserWaitCondition::Url { url, .. } if url.trim().is_empty() => Err(
            BrowserControlError::new("browser URL wait value must not be empty"),
        ),
        _ => Ok(()),
    }
}

async fn wait_for_condition(
    session: &CdpSession,
    condition: &BrowserWaitCondition,
    max_wait: Duration,
) -> Result<()> {
    let deadline = Instant::now() + max_wait;
    loop {
        let detail = match evaluate_wait_condition(session, condition).await {
            Ok(evaluation) if evaluation.matched => return Ok(()),
            Ok(evaluation) => evaluation.detail,
            Err(error) => format!("last CDP error: {error}"),
        };
        if Instant::now() >= deadline {
            return Err(BrowserControlError::new(format!(
                "browser wait condition was not met within {} ms ({detail})",
                max_wait.as_millis()
            )));
        }
        sleep(Duration::from_millis(50)).await;
    }
}

async fn evaluate_wait_condition(
    session: &CdpSession,
    condition: &BrowserWaitCondition,
) -> Result<WaitEvaluation> {
    if let BrowserWaitCondition::Locator { locator } = condition {
        return evaluate_locator_wait(session, locator).await;
    }
    if let BrowserWaitCondition::Text { text, exact } = condition {
        return evaluate_locator_wait(
            session,
            &BrowserLocator::Text {
                text: text.clone(),
                exact: *exact,
            },
        )
        .await;
    }

    let expression = page_state_wait_expression(condition)?;
    let result = session
        .command(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true
            }),
        )
        .await?;
    let value = result
        .pointer("/result/value")
        .cloned()
        .ok_or_else(|| BrowserControlError::new("Chrome omitted browser wait condition data"))?;
    let mut evaluation: WaitEvaluation = serde_json::from_value(value).map_err(|error| {
        BrowserControlError::new(format!(
            "Chrome returned malformed browser wait condition data: {error}"
        ))
    })?;
    if matches!(condition, BrowserWaitCondition::Url { .. }) {
        evaluation.detail = sanitize_diagnostic_url(&evaluation.detail)
            .map(|url| format!("last URL: {url}"))
            .unwrap_or_else(|| "last URL was not an HTTP(S) page".to_string());
    }
    Ok(evaluation)
}

/// The `{ matched, detail }` expression of a URL or loading-state wait.
fn page_state_wait_expression(condition: &BrowserWaitCondition) -> Result<String> {
    match condition {
        BrowserWaitCondition::Url { url, exact } => {
            let expected = serde_json::to_string(url).map_err(|error| {
                BrowserControlError::new(format!("failed to serialize browser wait URL: {error}"))
            })?;
            Ok(format!(
                "(() => {{ const actual = window.location.href; const expected = {expected}; return {{ matched: {} ? actual === expected : actual.includes(expected), detail: actual }}; }})()",
                exact
            ))
        }
        BrowserWaitCondition::LoadingState { state } => {
            let expected = serde_json::to_string(state.as_str()).map_err(|error| {
                BrowserControlError::new(format!(
                    "failed to serialize browser loading state: {error}"
                ))
            })?;
            Ok(format!(
                "(() => {{ const actual = document.readyState; return {{ matched: actual === {expected}, detail: `last loading state: ${{actual}}` }}; }})()"
            ))
        }
        BrowserWaitCondition::Locator { .. } | BrowserWaitCondition::Text { .. } => Err(
            BrowserControlError::new("locator waits have no page-state expression"),
        ),
    }
}

/// A JavaScript expression that is `true` exactly when `condition` holds,
/// with the gitterm engine's matching rules: a locator or text wait needs
/// exactly one visible match. The agent-browser engine (TRU-177) waits on
/// it with `wait --fn`.
pub(crate) fn wait_condition_predicate(condition: &BrowserWaitCondition) -> Result<String> {
    let locator = match condition {
        BrowserWaitCondition::Locator { locator } => locator.clone(),
        BrowserWaitCondition::Text { text, exact } => BrowserLocator::Text {
            text: text.clone(),
            exact: *exact,
        },
        BrowserWaitCondition::Url { .. } | BrowserWaitCondition::LoadingState { .. } => {
            return Ok(format!(
                "({}).matched === true",
                page_state_wait_expression(condition)?
            ));
        }
    };
    let resolution = locator_expression(&locator, LocatorPreparation::ResolveOnly)?;
    Ok(format!(
        "(() => {{ const resolution = {resolution}; return !resolution.error && resolution.matchCount === 1; }})()"
    ))
}

async fn evaluate_locator_wait(
    session: &CdpSession,
    locator: &BrowserLocator,
) -> Result<WaitEvaluation> {
    let expression = locator_expression(locator, LocatorPreparation::ResolveOnly)?;
    let result = session
        .command(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": true
            }),
        )
        .await?;
    let value = result
        .pointer("/result/value")
        .cloned()
        .ok_or_else(|| BrowserControlError::new("Chrome omitted browser locator wait data"))?;
    let resolution: LocatorResolution = serde_json::from_value(value).map_err(|error| {
        BrowserControlError::new(format!(
            "Chrome returned malformed browser locator wait data: {error}"
        ))
    })?;
    if let Some(error) = resolution.error {
        return Err(BrowserControlError::new(format!(
            "browser locator wait could not be evaluated: {error}"
        )));
    }
    Ok(WaitEvaluation {
        matched: resolution.match_count == 1,
        detail: format!(
            "last locator match count: {} (expected exactly 1)",
            resolution.match_count
        ),
    })
}

struct KeyDescriptor {
    key: &'static str,
    code: &'static str,
    virtual_key_code: u32,
    text: Option<&'static str>,
}

fn key_descriptor(key: BrowserKey) -> KeyDescriptor {
    match key {
        BrowserKey::Enter => KeyDescriptor {
            key: "Enter",
            code: "Enter",
            virtual_key_code: 13,
            text: Some("\r"),
        },
        BrowserKey::Tab => KeyDescriptor {
            key: "Tab",
            code: "Tab",
            virtual_key_code: 9,
            text: None,
        },
        BrowserKey::Escape => KeyDescriptor {
            key: "Escape",
            code: "Escape",
            virtual_key_code: 27,
            text: None,
        },
        BrowserKey::Backspace => KeyDescriptor {
            key: "Backspace",
            code: "Backspace",
            virtual_key_code: 8,
            text: None,
        },
        BrowserKey::Delete => KeyDescriptor {
            key: "Delete",
            code: "Delete",
            virtual_key_code: 46,
            text: None,
        },
        BrowserKey::ArrowUp => KeyDescriptor {
            key: "ArrowUp",
            code: "ArrowUp",
            virtual_key_code: 38,
            text: None,
        },
        BrowserKey::ArrowDown => KeyDescriptor {
            key: "ArrowDown",
            code: "ArrowDown",
            virtual_key_code: 40,
            text: None,
        },
        BrowserKey::ArrowLeft => KeyDescriptor {
            key: "ArrowLeft",
            code: "ArrowLeft",
            virtual_key_code: 37,
            text: None,
        },
        BrowserKey::ArrowRight => KeyDescriptor {
            key: "ArrowRight",
            code: "ArrowRight",
            virtual_key_code: 39,
            text: None,
        },
        BrowserKey::Home => KeyDescriptor {
            key: "Home",
            code: "Home",
            virtual_key_code: 36,
            text: None,
        },
        BrowserKey::End => KeyDescriptor {
            key: "End",
            code: "End",
            virtual_key_code: 35,
            text: None,
        },
        BrowserKey::PageUp => KeyDescriptor {
            key: "PageUp",
            code: "PageUp",
            virtual_key_code: 33,
            text: None,
        },
        BrowserKey::PageDown => KeyDescriptor {
            key: "PageDown",
            code: "PageDown",
            virtual_key_code: 34,
            text: None,
        },
        BrowserKey::Space => KeyDescriptor {
            key: " ",
            code: "Space",
            virtual_key_code: 32,
            text: Some(" "),
        },
    }
}

struct CdpRequest {
    method: String,
    params: Value,
    reply: oneshot::Sender<Result<Value>>,
}

struct PendingCdpCommand {
    method: String,
    reply: oneshot::Sender<Result<Value>>,
}

#[derive(Debug, Clone)]
struct TrackedRequest {
    url: String,
    method: String,
}

#[derive(Debug, Default)]
struct BrowserDiagnosticState {
    console_errors: VecDeque<BrowserConsoleError>,
    failed_requests: VecDeque<BrowserNetworkFailure>,
    requests: HashMap<String, TrackedRequest>,
    request_order: VecDeque<String>,
}

impl BrowserDiagnosticState {
    fn push_console_error(&mut self, error: BrowserConsoleError) {
        push_bounded(&mut self.console_errors, error, MAX_CONSOLE_ERRORS);
    }

    fn push_network_failure(&mut self, failure: BrowserNetworkFailure) {
        push_bounded(&mut self.failed_requests, failure, MAX_NETWORK_FAILURES);
    }

    fn track_request(&mut self, request_id: String, request: TrackedRequest) {
        if !self.requests.contains_key(&request_id) {
            self.request_order.push_back(request_id.clone());
        }
        self.requests.insert(request_id, request);
        while self.request_order.len() > MAX_TRACKED_REQUESTS {
            if let Some(expired) = self.request_order.pop_front() {
                self.requests.remove(&expired);
            }
        }
    }

    fn finish_request(&mut self, request_id: &str) -> Option<TrackedRequest> {
        self.requests.remove(request_id)
    }
}

struct CdpSession {
    requests: mpsc::UnboundedSender<CdpRequest>,
    diagnostics: Arc<Mutex<BrowserDiagnosticState>>,
    worker: JoinHandle<()>,
}

impl CdpSession {
    async fn connect(websocket_url: &str) -> Result<Self> {
        let (socket, _) = timeout(CDP_COMMAND_TIMEOUT, connect_async(websocket_url))
            .await
            .map_err(|_| {
                BrowserControlError::new(format!(
                    "timed out connecting to Chrome DevTools at {websocket_url}"
                ))
            })?
            .map_err(|error| {
                BrowserControlError::new(format!(
                    "failed to connect to Chrome DevTools at {websocket_url}: {error}"
                ))
            })?;
        let (requests, receiver) = mpsc::unbounded_channel();
        let diagnostics = Arc::new(Mutex::new(BrowserDiagnosticState::default()));
        let worker_diagnostics = Arc::clone(&diagnostics);
        let worker = tokio::spawn(async move {
            run_cdp_session(socket, receiver, worker_diagnostics).await;
        });
        Ok(Self {
            requests,
            diagnostics,
            worker,
        })
    }

    fn is_finished(&self) -> bool {
        self.worker.is_finished()
    }

    async fn command(&self, method: &str, params: Value) -> Result<Value> {
        let (reply, response) = oneshot::channel();
        self.requests
            .send(CdpRequest {
                method: method.to_string(),
                params,
                reply,
            })
            .map_err(|_| {
                BrowserControlError::new(format!(
                    "Chrome DevTools connection closed before CDP command {method}"
                ))
            })?;
        timeout(CDP_COMMAND_TIMEOUT, response)
            .await
            .map_err(|_| BrowserControlError::new(format!("CDP command {method} timed out")))?
            .map_err(|_| {
                BrowserControlError::new(format!(
                    "Chrome DevTools connection closed during CDP command {method}"
                ))
            })?
    }

    async fn diagnostics(&self) -> (Vec<BrowserConsoleError>, Vec<BrowserNetworkFailure>) {
        let diagnostics = self.diagnostics.lock().await;
        (
            diagnostics.console_errors.iter().cloned().collect(),
            diagnostics.failed_requests.iter().cloned().collect(),
        )
    }
}

impl Drop for CdpSession {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

async fn run_cdp_session<S>(
    mut socket: WebSocketStream<S>,
    mut requests: mpsc::UnboundedReceiver<CdpRequest>,
    diagnostics: Arc<Mutex<BrowserDiagnosticState>>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut next_id = 1_u64;
    let mut pending = HashMap::<u64, PendingCdpCommand>::new();
    let terminal_error = loop {
        tokio::select! {
            request = requests.recv() => {
                let Some(request) = request else {
                    break "Chrome DevTools command channel closed".to_string();
                };
                let id = next_id;
                next_id += 1;
                let method = request.method.clone();
                let message = json!({ "id": id, "method": method, "params": request.params });
                if let Err(error) = socket.send(Message::Text(message.to_string())).await {
                    let detail = format!("failed to send CDP command {}: {error}", request.method);
                    let _ = request.reply.send(Err(BrowserControlError::new(detail.clone())));
                    break detail;
                }
                pending.insert(id, PendingCdpCommand { method: request.method, reply: request.reply });
            }
            message = socket.next() => {
                let Some(message) = message else {
                    break "Chrome closed the DevTools connection".to_string();
                };
                let message = match message {
                    Ok(message) => message,
                    Err(error) => break format!("failed while reading Chrome DevTools: {error}"),
                };
                match message {
                    Message::Text(text) => {
                        let value: Value = match serde_json::from_str(&text) {
                            Ok(value) => value,
                            Err(error) => break format!("Chrome returned malformed CDP JSON: {error}"),
                        };
                        if let Some(id) = value.get("id").and_then(Value::as_u64) {
                            if let Some(command) = pending.remove(&id) {
                                let result = cdp_response_result(&command.method, &value);
                                let _ = command.reply.send(result);
                            }
                        } else if value.get("method").is_some() {
                            record_cdp_event(&diagnostics, &value).await;
                        }
                    }
                    Message::Ping(payload) => {
                        if let Err(error) = socket.send(Message::Pong(payload)).await {
                            break format!("failed to reply to Chrome DevTools ping: {error}");
                        }
                    }
                    Message::Close(_) => break "Chrome closed the DevTools connection".to_string(),
                    _ => {}
                }
            }
        }
    };

    for (_, command) in pending {
        let _ = command.reply.send(Err(BrowserControlError::new(format!(
            "CDP command {} failed: {terminal_error}",
            command.method
        ))));
    }
}

fn cdp_response_result(method: &str, response: &Value) -> Result<Value> {
    if let Some(error) = response.get("error") {
        return Err(BrowserControlError::new(format!(
            "CDP command {method} failed: {error}"
        )));
    }
    response
        .get("result")
        .cloned()
        .ok_or_else(|| BrowserControlError::new(format!("CDP command {method} omitted result")))
}

async fn record_cdp_event(diagnostics: &Mutex<BrowserDiagnosticState>, event: &Value) {
    let Some(method) = event.get("method").and_then(Value::as_str) else {
        return;
    };
    let params = event.get("params").unwrap_or(&Value::Null);
    let mut diagnostics = diagnostics.lock().await;
    match method {
        "Runtime.consoleAPICalled" => {
            let kind = params
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !matches!(kind, "error" | "assert") {
                return;
            }
            let text = params
                .get("args")
                .and_then(Value::as_array)
                .map(|arguments| {
                    arguments
                        .iter()
                        .filter_map(remote_object_text)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| kind.to_string());
            let frame = params
                .pointer("/stackTrace/callFrames/0")
                .unwrap_or(&Value::Null);
            diagnostics.push_console_error(BrowserConsoleError {
                source: "console".to_string(),
                text: bounded_text(&text),
                url: frame
                    .get("url")
                    .and_then(Value::as_str)
                    .and_then(sanitize_diagnostic_url),
                line_number: frame.get("lineNumber").and_then(Value::as_u64),
            });
        }
        "Runtime.exceptionThrown" => {
            let details = params.get("exceptionDetails").unwrap_or(&Value::Null);
            let text = details
                .get("exception")
                .and_then(remote_object_text)
                .or_else(|| {
                    details
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "uncaught exception".to_string());
            diagnostics.push_console_error(BrowserConsoleError {
                source: "exception".to_string(),
                text: bounded_text(&text),
                url: details
                    .get("url")
                    .and_then(Value::as_str)
                    .and_then(sanitize_diagnostic_url),
                line_number: details.get("lineNumber").and_then(Value::as_u64),
            });
        }
        "Log.entryAdded" => {
            let entry = params.get("entry").unwrap_or(&Value::Null);
            if entry.get("level").and_then(Value::as_str) != Some("error") {
                return;
            }
            diagnostics.push_console_error(BrowserConsoleError {
                source: entry
                    .get("source")
                    .and_then(Value::as_str)
                    .unwrap_or("log")
                    .to_string(),
                text: bounded_text(
                    entry
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("browser log error"),
                ),
                url: entry
                    .get("url")
                    .and_then(Value::as_str)
                    .and_then(sanitize_diagnostic_url),
                line_number: entry.get("lineNumber").and_then(Value::as_u64),
            });
        }
        "Network.requestWillBeSent" => {
            let Some(request_id) = params.get("requestId").and_then(Value::as_str) else {
                return;
            };
            let request = params.get("request").unwrap_or(&Value::Null);
            let Some(url) = request
                .get("url")
                .and_then(Value::as_str)
                .and_then(sanitize_diagnostic_url)
            else {
                return;
            };
            diagnostics.track_request(
                request_id.to_string(),
                TrackedRequest {
                    url,
                    method: request
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or("GET")
                        .to_string(),
                },
            );
        }
        "Network.responseReceived" => {
            let Some(status) = params
                .pointer("/response/status")
                .and_then(Value::as_f64)
                .filter(|status| *status >= 400.0 && *status <= u16::MAX as f64)
                .map(|status| status as u16)
            else {
                return;
            };
            let request_id = params.get("requestId").and_then(Value::as_str);
            let tracked = request_id.and_then(|id| diagnostics.requests.get(id).cloned());
            let url = tracked
                .as_ref()
                .map(|request| request.url.clone())
                .or_else(|| {
                    params
                        .pointer("/response/url")
                        .and_then(Value::as_str)
                        .and_then(sanitize_diagnostic_url)
                });
            if let Some(url) = url {
                diagnostics.push_network_failure(BrowserNetworkFailure {
                    url,
                    method: tracked.map(|request| request.method),
                    status: Some(status),
                    error_text: params
                        .pointer("/response/statusText")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                        .map(bounded_text),
                });
            }
        }
        "Network.loadingFailed" => {
            let Some(request_id) = params.get("requestId").and_then(Value::as_str) else {
                return;
            };
            if let Some(request) = diagnostics.finish_request(request_id) {
                diagnostics.push_network_failure(BrowserNetworkFailure {
                    url: request.url,
                    method: Some(request.method),
                    status: None,
                    error_text: params
                        .get("errorText")
                        .and_then(Value::as_str)
                        .map(bounded_text),
                });
            }
        }
        "Network.loadingFinished" => {
            if let Some(request_id) = params.get("requestId").and_then(Value::as_str) {
                diagnostics.finish_request(request_id);
            }
        }
        _ => {}
    }
}

fn remote_object_text(object: &Value) -> Option<String> {
    if let Some(value) = object.get("value") {
        return match value {
            Value::String(text) => Some(text.clone()),
            Value::Null => Some("null".to_string()),
            value => Some(value.to_string()),
        };
    }
    object
        .get("description")
        .and_then(Value::as_str)
        .or_else(|| object.get("unserializableValue").and_then(Value::as_str))
        .map(str::to_string)
}

pub(crate) fn sanitize_diagnostic_url(raw_url: &str) -> Option<String> {
    let mut url = Url::parse(raw_url).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    Some(
        url.to_string()
            .chars()
            .take(MAX_DIAGNOSTIC_URL_CHARS)
            .collect(),
    )
}

pub(crate) fn bounded_text(text: &str) -> String {
    text.chars().take(MAX_DIAGNOSTIC_TEXT_CHARS).collect()
}

fn push_bounded<T>(items: &mut VecDeque<T>, item: T, capacity: usize) {
    if items.len() == capacity {
        items.pop_front();
    }
    items.push_back(item);
}

/// Refuse only a live Chrome named by SingletonLock. Stale singleton artifacts
/// belong to Chrome: GitTerm neither removes them nor signals their PIDs.
pub fn verify_profile_released(profile: &Path) -> std::io::Result<()> {
    verify_profile_owner(profile, chrome_process_path)
}

fn verify_profile_owner(
    profile: &Path,
    process_path: impl FnOnce(u32) -> Option<PathBuf>,
) -> std::io::Result<()> {
    let lock = profile.join("SingletonLock");
    let Ok(target) = std::fs::read_link(&lock) else {
        return Ok(());
    };
    let pid = target
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.rsplit_once('-'))
        .and_then(|(_, pid)| pid.parse::<u32>().ok())
        .filter(|pid| *pid > 0 && *pid <= i32::MAX as u32);
    if let Some((pid, path)) = pid
        .and_then(|pid| process_path(pid).map(|path| (pid, path)))
        .filter(|(_, path)| is_chrome_executable(path))
    {
        return Err(std::io::Error::other(format!(
            "refuse live browser-profile ownership: {} names Chrome PID {pid} ({})",
            lock.display(),
            path.display()
        )));
    }
    Ok(())
}

/// Check the live executable behind a PID before inspecting its profile.
pub fn is_chrome_process(pid: u32) -> bool {
    chrome_process_path(pid).is_some_and(|path| is_chrome_executable(&path))
}

fn is_chrome_executable(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|name| name.to_str()),
        Some(
            "Google Chrome"
                | "Google Chrome for Testing"
                | "Google Chrome Canary"
                | "Google Chrome Beta"
                | "Google Chrome Dev"
                | "Chromium"
                | "chrome"
                | "chromium"
                | "chromium-browser"
                | "chrome.exe"
                | "chromium.exe"
        )
    )
}

#[cfg(target_os = "macos")]
fn chrome_process_path(pid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    // Native birth/process info proves liveness; the executable path is only
    // refusal evidence. Neither this PID nor the singleton grants kill authority.
    gitterm_core::worker_process::macos::info(pid)
        .ok()
        .flatten()?;
    unsafe extern "C" {
        fn proc_pidpath(pid: i32, buffer: *mut std::ffi::c_void, size: u32) -> i32;
    }
    // PROC_PIDPATHINFO_MAXSIZE
    let mut buffer = [0u8; 4096];
    // SAFETY: buffer is writable for its entire advertised length.
    let length =
        unsafe { proc_pidpath(pid as i32, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    if length <= 0 {
        return None;
    }
    let end = buffer.iter().position(|byte| *byte == 0)?;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&buffer[..end])))
}

#[cfg(target_os = "linux")]
fn chrome_process_path(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn chrome_process_path(_: u32) -> Option<PathBuf> {
    None
}

#[cfg(all(test, unix))]
mod profile_owner_tests {
    use super::*;

    #[test]
    fn singleton_refuses_only_live_chrome_and_never_removes_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("SingletonLock");
        std::os::unix::fs::symlink("fixture-host-123", &lock).unwrap();
        verify_profile_owner(dir.path(), |_| None).unwrap();
        verify_profile_owner(dir.path(), |_| Some("/usr/bin/unrelated".into())).unwrap();
        let error = verify_profile_owner(dir.path(), |pid| {
            assert_eq!(pid, 123);
            Some("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".into())
        })
        .unwrap_err();
        assert!(error.to_string().contains("Chrome PID 123"));
        assert_eq!(
            std::fs::read_link(&lock).unwrap(),
            Path::new("fixture-host-123")
        );
        std::fs::remove_file(&lock).unwrap();
        std::os::unix::fs::symlink("broken", &lock).unwrap();
        verify_profile_owner(dir.path(), |_| panic!("broken singleton has no PID")).unwrap();
        assert!(std::fs::symlink_metadata(&lock).is_ok());
    }

    #[test]
    fn chrome_for_testing_counts_as_a_profile_owner() {
        // `resolve_chrome_executable` accepts it via GITTERM_V6_CHROME_PATH.
        assert!(is_chrome_executable(Path::new(
            "/Applications/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing"
        )));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_executable_lookup_does_not_mistake_the_test_runner_for_chrome() {
        let path = chrome_process_path(std::process::id()).unwrap();
        assert!(!is_chrome_executable(&path), "{}", path.display());
    }
}

fn browser_profile_dir(v6_global_config_dir: &Path) -> PathBuf {
    v6_global_config_dir.join(PROFILE_DIR_NAME)
}

fn chrome_launch_args(profile_dir: &Path) -> Vec<String> {
    vec![
        format!("--user-data-dir={}", profile_dir.display()),
        "--remote-debugging-address=127.0.0.1".to_string(),
        "--remote-debugging-port=0".to_string(),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-background-mode".to_string(),
        "--new-window".to_string(),
        "about:blank".to_string(),
    ]
}

/// Visual replies use the same low-level Chrome/CDP adapter, but never the
/// interactive browser's process, profile, targets, or credentials.
/// `preview_html` as the task MCP server's injected HTML-preview runner.
pub fn html_preview_runner() -> gitterm_core::task_mcp::HtmlPreviewRunner {
    std::sync::Arc::new(|request| {
        Box::pin(async move {
            preview_html(request)
                .await
                .map_err(|error| error.to_string())
        })
    })
}

/// [`html_preview_runner`] behind `services`' `RunnerEffect::HtmlPreview`
/// check: a context that denies it (the preview) gets a runner that answers
/// the notice and never starts headless Chrome.
pub fn html_preview_runner_in(
    services: &gitterm_core::preview::service::ServiceContext,
) -> gitterm_core::task_mcp::HtmlPreviewRunner {
    gate_html_preview(services, html_preview_runner())
}

/// `runner` when `services` allows the html_preview runner, else a refusal
/// carrying the notice. The mode is fixed when a context is built, so one
/// decision here holds for every later call.
pub fn gate_html_preview(
    services: &gitterm_core::preview::service::ServiceContext,
    runner: gitterm_core::task_mcp::HtmlPreviewRunner,
) -> gitterm_core::task_mcp::HtmlPreviewRunner {
    use gitterm_core::preview::service::RunnerEffect;
    match services.runner(RunnerEffect::HtmlPreview, None) {
        Ok(()) => runner,
        Err(denied) => {
            let notice = denied.notice().to_string();
            std::sync::Arc::new(move |_| {
                let notice = notice.clone();
                Box::pin(async move { Err(notice) })
            })
        }
    }
}

pub async fn preview_html(
    request: gitterm_core::content::html_render::HtmlPreviewRequest,
) -> Result<Value> {
    request.validate().map_err(BrowserControlError::new)?;
    static PREVIEWS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let permit = PREVIEWS
        .acquire()
        .await
        .map_err(|error| BrowserControlError::new(format!("HTML preview queue closed: {error}")))?;
    // Detached on caller cancellation so timeout, process reaping and profile
    // cleanup still finish. The permit limits concurrent Chrome processes.
    tokio::spawn(async move {
        let _permit = permit;
        run_html_preview(request).await
    })
    .await
    .map_err(|error| BrowserControlError::new(format!("HTML preview worker failed: {error}")))?
}

async fn run_html_preview(
    request: gitterm_core::content::html_render::HtmlPreviewRequest,
) -> Result<Value> {
    let profile = env::temp_dir().join(format!("gitterm-v6-html-preview-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&profile).map_err(|error| {
        BrowserControlError::new(format!(
            "cannot create HTML preview profile {}: {error}",
            profile.display()
        ))
    })?;
    let result = async {
        let executable = resolve_chrome_executable(None)?;
        let mut args = chrome_launch_args(&profile);
        args.extend([
            "--headless=new".into(),
            "--disable-background-networking".into(),
            "--disable-component-update".into(),
            // Keep the document-start guard effective for opaque srcdoc and
            // nested frames. Only this fresh, credential-free preview process
            // disables extra renderer isolation; SOP and the OS sandbox remain.
            "--disable-features=IsolateSandboxedIframes".into(),
        ]);
        let mut child = Command::new(&executable)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                BrowserControlError::new(format!(
                    "cannot launch HTML preview Chrome {}: {error}",
                    executable.display()
                ))
            })?;
        let result = timeout(
            Duration::from_secs(30),
            capture_html_preview(&profile, &request),
        )
        .await
        .map_err(|_| BrowserControlError::new("HTML preview exceeded 30 seconds"))
        .and_then(|result| result);
        child.kill().await.map_err(|error| {
            BrowserControlError::new(format!("cannot stop HTML preview Chrome: {error}"))
        })?;
        result
    }
    .await;
    let cleanup = std::fs::remove_dir_all(&profile).map_err(|error| {
        BrowserControlError::new(format!(
            "cannot remove HTML preview profile {}: {error}",
            profile.display()
        ))
    });
    match (result, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(cleanup)) => Err(BrowserControlError::new(format!("{error}; {cleanup}"))),
    }
}

async fn capture_html_preview(
    profile: &Path,
    request: &gitterm_core::content::html_render::HtmlPreviewRequest,
) -> Result<Value> {
    let deadline = Instant::now() + DEFAULT_STARTUP_TIMEOUT;
    let endpoint = loop {
        if let Some(endpoint) = read_devtools_active_port(&profile.join(DEVTOOLS_ACTIVE_PORT_FILE))?
        {
            break endpoint;
        }
        if Instant::now() >= deadline {
            return Err(BrowserControlError::new(
                "HTML preview Chrome did not publish a DevTools endpoint",
            ));
        }
        sleep(Duration::from_millis(50)).await;
    };
    let targets = list_page_targets(endpoint.port).await?;
    let target = targets
        .iter()
        .find(|target| target.kind == "page")
        .and_then(|target| target.web_socket_debugger_url.as_deref())
        .ok_or_else(|| BrowserControlError::new("HTML preview Chrome has no page target"))?;
    let session = CdpSession::connect(target).await?;
    session.command("Page.enable", json!({})).await?;
    session.command("Runtime.enable", json!({})).await?;
    session.command("Network.enable", json!({})).await?;
    session
        .command("Network.setBlockedURLs", json!({"urls": ["*"]}))
        .await?;
    // Browser-native document-start hook: nested srcdoc gets a fresh realm,
    // so removing RTC only in the outer iframe's bootstrap is insufficient.
    session
        .command(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({"source": gitterm_core::content::html_render::FRAME_GUARD_JS}),
        )
        .await?;
    let width = request
        .width
        .unwrap_or(gitterm_core::content::html_render::DEFAULT_WIDTH);
    session
        .command(
            "Emulation.setDeviceMetricsOverride",
            json!({"width": width, "height": 100, "deviceScaleFactor": 1, "mobile": false}),
        )
        .await?;
    let wrapper = format!(
        "<!doctype html><html><body style='margin:0'><script>{}</script></body></html>",
        gitterm_core::content::html_render::RENDER_JS
    );
    let document = session.command("Page.getFrameTree", json!({})).await?;
    let frame_id = document
        .pointer("/frameTree/frame/id")
        .and_then(Value::as_str)
        .ok_or_else(|| BrowserControlError::new("HTML preview omitted its main frame"))?;
    session
        .command(
            "Page.setDocumentContent",
            json!({"frameId": frame_id, "html": wrapper}),
        )
        .await?;
    // The existing blank main document predates the native initialization hook;
    // apply it there as well, before creating any untrusted document.
    evaluate_by_value::<Value>(
        &session,
        &format!(
            "{}; true",
            gitterm_core::content::html_render::FRAME_GUARD_JS
        ),
        "preview frame guard",
    )
    .await?;
    let guarded: bool = evaluate_by_value(
        &session,
        include_str!("../../assets/html_guard_probe.js"),
        "HTML preview isolation preflight",
    )
    .await?;
    if !guarded {
        return Err(BrowserControlError::new("Chrome did not initialize isolation guards in root and nested HTML frames; refusing to execute agent HTML"));
    }
    let html = serde_json::to_string(&request.html).map_err(|error| {
        BrowserControlError::new(format!("cannot encode preview HTML: {error}"))
    })?;
    let theme = match request.theme.unwrap_or_default() {
        gitterm_core::content::html_render::HtmlTheme::Dark => "dark",
        gitterm_core::content::html_render::HtmlTheme::Light => "light",
    };
    let source = format!("window.preview = GitTermHtml.create({html},100,'{theme}'); document.body.appendChild(preview.frame); true");
    evaluate_by_value::<bool>(&session, &source, "HTML preview creation").await?;
    let ready_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if evaluate_by_value::<bool>(
            &session,
            "preview.state.guardError === true",
            "HTML preview guard status",
        )
        .await?
        {
            return Err(BrowserControlError::new(
                "HTML preview frame isolation guard did not initialize",
            ));
        }
        if evaluate_by_value::<bool>(&session, "preview.state.ready", "HTML preview readiness")
            .await?
        {
            break;
        }
        if Instant::now() >= ready_deadline {
            return Err(BrowserControlError::new(
                "HTML preview did not report its content height",
            ));
        }
        sleep(Duration::from_millis(50)).await;
    }
    // Let fonts, image decoding and synchronous layout changes settle, then
    // capture bounded pixels even if the document asks for an enormous height.
    sleep(Duration::from_millis(150)).await;
    let state: Value =
        evaluate_by_value(&session, "preview.state", "HTML preview measurements").await?;
    let height = state
        .get("contentHeight")
        .and_then(Value::as_u64)
        .ok_or_else(|| BrowserControlError::new("HTML preview omitted contentHeight"))?;
    let captured = height.clamp(
        100,
        u64::from(gitterm_core::content::html_render::MAX_HEIGHT),
    );
    session
        .command(
            "Emulation.setDeviceMetricsOverride",
            json!({"width": width, "height": captured, "deviceScaleFactor": 1, "mobile": false}),
        )
        .await?;
    evaluate_by_value::<bool>(
        &session,
        &format!("preview.frame.style.height='{captured}px'; true"),
        "HTML preview sizing",
    )
    .await?;
    let shot = session
        .command(
            "Page.captureScreenshot",
            json!({"format": "png", "captureBeyondViewport": false}),
        )
        .await?;
    let png = shot
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| BrowserControlError::new("HTML preview screenshot omitted PNG data"))?;
    let (errors, _) = session.diagnostics().await;
    Ok(
        json!({"width": width, "contentHeight": height, "capturedHeight": captured, "consoleMessages": state["consoleMessages"], "consoleErrors": errors, "png": png}),
    )
}

fn resolve_chrome_executable(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return validate_chrome_executable(path, "browser launch option");
    }
    if let Some(raw) = env::var_os(CHROME_PATH_ENV) {
        if raw.is_empty() {
            return Err(BrowserControlError::new(format!(
                "{CHROME_PATH_ENV} is set but empty"
            )));
        }
        return validate_chrome_executable(Path::new(&raw), CHROME_PATH_ENV);
    }

    for path in platform_chrome_paths() {
        if path.is_file() {
            return Ok(path);
        }
    }
    for name in platform_chrome_commands() {
        if let Some(path) = executable_on_path(name) {
            return Ok(path);
        }
    }

    Err(BrowserControlError::new(format!(
        "Chrome was not found in standard platform locations or PATH; set {CHROME_PATH_ENV} to the Chrome executable"
    )))
}

fn validate_chrome_executable(path: &Path, source: &str) -> Result<PathBuf> {
    if !path.is_absolute() {
        return Err(BrowserControlError::new(format!(
            "Chrome path from {source} must be absolute: {}",
            path.display()
        )));
    }
    if !path.is_file() {
        return Err(BrowserControlError::new(format!(
            "Chrome path from {source} does not exist or is not a file: {}",
            path.display()
        )));
    }
    Ok(path.to_path_buf())
}

pub(crate) fn executable_on_path(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

fn ensure_browser_profile_branding(profile_dir: &Path) -> Result<()> {
    let default_profile_dir = profile_dir.join("Default");
    std::fs::create_dir_all(&default_profile_dir).map_err(|error| {
        BrowserControlError::new(format!(
            "failed to create the branded V6 Chrome profile directory {}: {error}",
            default_profile_dir.display()
        ))
    })?;
    let preferences_path = default_profile_dir.join("Preferences");
    let mut preferences = match std::fs::read(&preferences_path) {
        Ok(contents) => serde_json::from_slice::<Value>(&contents).map_err(|error| {
            BrowserControlError::new(format!(
                "failed to parse V6 Chrome preferences {} before applying browser branding: {error}",
                preferences_path.display()
            ))
        })?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => {
            return Err(BrowserControlError::new(format!(
                "failed to read V6 Chrome preferences {} before applying browser branding: {error}",
                preferences_path.display()
            )))
        }
    };
    let root = preferences.as_object_mut().ok_or_else(|| {
        BrowserControlError::new(format!(
            "V6 Chrome preferences {} must contain a JSON object",
            preferences_path.display()
        ))
    })?;
    object_preference(root, "profile")?.insert(
        "name".to_string(),
        Value::String(BROWSER_PROFILE_NAME.to_string()),
    );
    let browser_theme = object_preference(object_preference(root, "browser")?, "theme")?;
    browser_theme.insert(
        "user_color2".to_string(),
        Value::Number(BROWSER_PROFILE_COLOR.into()),
    );
    browser_theme.insert("color_variant2".to_string(), Value::Number(1.into()));
    object_preference(object_preference(root, "extensions")?, "theme")?.insert(
        "id".to_string(),
        Value::String("user_color_theme_id".to_string()),
    );

    let temporary_path = default_profile_dir.join("Preferences.gitterm-v6.tmp");
    write_json_atomically(
        &preferences_path,
        &temporary_path,
        &preferences,
        "branded V6 Chrome preferences",
    )?;

    let local_state_path = profile_dir.join("Local State");
    let mut local_state = match std::fs::read(&local_state_path) {
        Ok(contents) => serde_json::from_slice::<Value>(&contents).map_err(|error| {
            BrowserControlError::new(format!(
                "failed to parse V6 Chrome Local State {} before applying browser branding: {error}",
                local_state_path.display()
            ))
        })?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => {
            return Err(BrowserControlError::new(format!(
                "failed to read V6 Chrome Local State {} before applying browser branding: {error}",
                local_state_path.display()
            )))
        }
    };
    let root = local_state.as_object_mut().ok_or_else(|| {
        BrowserControlError::new(format!(
            "V6 Chrome Local State {} must contain a JSON object",
            local_state_path.display()
        ))
    })?;
    let default_profile = object_preference(
        object_preference(object_preference(root, "profile")?, "info_cache")?,
        "Default",
    )?;
    default_profile.insert(
        "name".to_string(),
        Value::String(BROWSER_PROFILE_NAME.to_string()),
    );
    default_profile.insert("is_using_default_name".to_string(), Value::Bool(false));
    let temporary_local_state_path = profile_dir.join("Local State.gitterm-v6.tmp");
    write_json_atomically(
        &local_state_path,
        &temporary_local_state_path,
        &local_state,
        "branded V6 Chrome Local State",
    )?;
    Ok(())
}

fn write_json_atomically(
    destination: &Path,
    temporary: &Path,
    value: &Value,
    operation: &str,
) -> Result<()> {
    let encoded = serde_json::to_vec(value).map_err(|error| {
        BrowserControlError::new(format!(
            "failed to serialize {operation} {}: {error}",
            destination.display()
        ))
    })?;
    std::fs::write(temporary, encoded).map_err(|error| {
        BrowserControlError::new(format!(
            "failed to stage {operation} {}: {error}",
            temporary.display()
        ))
    })?;
    #[cfg(target_os = "windows")]
    if destination.exists() {
        std::fs::remove_file(destination).map_err(|error| {
            BrowserControlError::new(format!(
                "failed to replace {operation} {}: {error}",
                destination.display()
            ))
        })?;
    }
    std::fs::rename(temporary, destination).map_err(|error| {
        BrowserControlError::new(format!(
            "failed to install {operation} {}: {error}",
            destination.display()
        ))
    })?;
    Ok(())
}

fn object_preference<'a>(
    parent: &'a mut Map<String, Value>,
    key: &str,
) -> Result<&'a mut Map<String, Value>> {
    parent
        .entry(key.to_string())
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| {
            BrowserControlError::new(format!(
                "V6 Chrome preference {key} must contain a JSON object"
            ))
        })
}

#[cfg(target_os = "macos")]
fn platform_chrome_paths() -> Vec<PathBuf> {
    let mut paths = vec![PathBuf::from(
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    )];
    if let Some(home) = dirs::home_dir() {
        paths.push(home.join("Applications/Google Chrome.app/Contents/MacOS/Google Chrome"));
    }
    paths
}

#[cfg(target_os = "windows")]
fn platform_chrome_paths() -> Vec<PathBuf> {
    ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"]
        .iter()
        .filter_map(env::var_os)
        .map(PathBuf::from)
        .map(|base| base.join("Google/Chrome/Application/chrome.exe"))
        .collect()
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn platform_chrome_paths() -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(target_os = "windows")]
fn platform_chrome_commands() -> &'static [&'static str] {
    &["chrome.exe"]
}

#[cfg(not(target_os = "windows"))]
fn platform_chrome_commands() -> &'static [&'static str] {
    &[
        "google-chrome-stable",
        "google-chrome",
        "chromium",
        "chromium-browser",
    ]
}

fn read_devtools_active_port(path: &Path) -> Result<Option<DevToolsEndpoint>> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(BrowserControlError::new(format!(
                "failed to read Chrome endpoint file {}: {error}",
                path.display()
            )))
        }
    };
    let mut lines = contents.lines();
    let port = lines
        .next()
        .ok_or_else(|| {
            BrowserControlError::new(format!("Chrome endpoint file {} is empty", path.display()))
        })?
        .parse::<u16>()
        .map_err(|error| {
            BrowserControlError::new(format!(
                "Chrome endpoint file {} has an invalid port: {error}",
                path.display()
            ))
        })?;
    let browser_path = lines.next().ok_or_else(|| {
        BrowserControlError::new(format!(
            "Chrome endpoint file {} omitted the browser WebSocket path",
            path.display()
        ))
    })?;
    if !browser_path.starts_with("/devtools/browser/") {
        return Err(BrowserControlError::new(format!(
            "Chrome endpoint file {} has an unexpected WebSocket path",
            path.display()
        )));
    }
    Ok(Some(DevToolsEndpoint {
        port,
        browser_websocket_path: browser_path.to_string(),
    }))
}

pub(crate) async fn list_page_targets(port: u16) -> Result<Vec<DevToolsTarget>> {
    let uri: Uri = format!("http://127.0.0.1:{port}/json/list")
        .parse()
        .map_err(|error| BrowserControlError::new(format!("invalid DevTools URL: {error}")))?;
    let response = timeout(CDP_COMMAND_TIMEOUT, Client::new().get(uri))
        .await
        .map_err(|_| BrowserControlError::new("timed out reading Chrome page targets"))?
        .map_err(|error| {
            BrowserControlError::new(format!(
                "failed to read Chrome page targets on 127.0.0.1:{port}: {error}"
            ))
        })?;
    if !response.status().is_success() {
        return Err(BrowserControlError::new(format!(
            "Chrome page target request returned HTTP {}",
            response.status()
        )));
    }
    let bytes = to_bytes(response.into_body()).await.map_err(|error| {
        BrowserControlError::new(format!("failed to read Chrome page target body: {error}"))
    })?;
    serde_json::from_slice(&bytes).map_err(|error| {
        BrowserControlError::new(format!("Chrome returned malformed page targets: {error}"))
    })
}

pub(crate) fn validate_browser_target_name(name: &str) -> Result<&str> {
    if name.is_empty() || name.chars().count() > MAX_BROWSER_TARGET_NAME_CHARS {
        return Err(BrowserControlError::new(format!(
            "browser target names must contain 1 to {MAX_BROWSER_TARGET_NAME_CHARS} characters"
        )));
    }
    let mut chars = name.chars();
    if !chars
        .next()
        .is_some_and(|character| character.is_ascii_lowercase())
        || !chars.all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || matches!(character, '-' | '_')
        })
    {
        return Err(BrowserControlError::new(
            "browser target names must start with a lowercase letter and contain only lowercase letters, digits, '-' or '_'",
        ));
    }
    Ok(name)
}

pub(crate) fn validate_evidence_label(label: &str) -> Result<&str> {
    let trimmed = label.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_EVIDENCE_LABEL_CHARS {
        return Err(BrowserControlError::new(format!(
            "browser evidence labels must contain 1 to {MAX_EVIDENCE_LABEL_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(BrowserControlError::new(
            "browser evidence labels cannot contain control characters",
        ));
    }
    Ok(trimmed)
}

pub(crate) fn browser_target_not_found(name: &str) -> BrowserControlError {
    BrowserControlError::new(format!(
        "browser target '{name}' does not exist; open it first or list the available targets"
    ))
}

/// Close a page Chrome created but GitTerm could not take over, and say
/// how that went for the caller's error.
async fn close_incomplete_target(session: &CdpSession, target_id: &str) -> String {
    match session
        .command("Target.closeTarget", json!({ "targetId": target_id }))
        .await
    {
        Ok(result) if result.get("success").and_then(Value::as_bool) == Some(true) => {
            "the incomplete target was closed".to_string()
        }
        Ok(_) => "Chrome did not close the incomplete target".to_string(),
        Err(cleanup_error) => {
            format!("closing the incomplete target also failed: {cleanup_error}")
        }
    }
}

/// A chat's display label for its tabs' title prefix: one line, no control
/// characters, at most `MAX_OWNER_LABEL_CHARS`. None when nothing is left.
fn owner_label(label: &str) -> Option<String> {
    let cleaned = label
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        return None;
    }
    if cleaned.chars().count() <= MAX_OWNER_LABEL_CHARS {
        return Some(cleaned);
    }
    let mut truncated = cleaned
        .chars()
        .take(MAX_OWNER_LABEL_CHARS - 1)
        .collect::<String>()
        .trim_end()
        .to_string();
    truncated.push('…');
    Some(truncated)
}

/// A page title as its owner's tools report it: without the owner prefix
/// GitTerm adds for the user's benefit.
pub(crate) fn strip_owner_prefix(title: &str, prefix: &str) -> String {
    title.strip_prefix(prefix).unwrap_or(title).to_string()
}

/// Mark (or, with `prefix` None, unmark) a chat-owned page's tab title
/// with its owner (TRU-176), on the current document and on every document
/// this session loads later. `previous` is the session's earlier
/// new-document script. Keep the script identifier current even if the
/// immediate title update fails, so a retry can remove the installed script.
async fn set_owner_title(
    session: &CdpSession,
    installed: &mut Option<String>,
    prefix: Option<&str>,
) -> Result<()> {
    if let Some(identifier) = installed.as_ref() {
        session
            .command(
                "Page.removeScriptToEvaluateOnNewDocument",
                json!({ "identifier": identifier }),
            )
            .await?;
        *installed = None;
    }
    let source = owner_title_script(prefix)?;
    if prefix.is_some() {
        let added = session
            .command(
                "Page.addScriptToEvaluateOnNewDocument",
                json!({ "source": source }),
            )
            .await?;
        *installed = Some(
            added
                .get("identifier")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    BrowserControlError::new(
                        "Page.addScriptToEvaluateOnNewDocument omitted its identifier",
                    )
                })?
                .to_string(),
        );
    }
    let _: bool = evaluate_by_value(session, &source, "the owner title prefix").await?;
    Ok(())
}

/// The page script behind the owner title prefix. It first undoes any
/// prefix it set before; then, with a prefix, keeps that prefix in front of
/// `document.title` as the page changes its title.
fn owner_title_script(prefix: Option<&str>) -> Result<String> {
    let prefix = serde_json::to_string(&prefix).map_err(|error| {
        BrowserControlError::new(format!(
            "failed to serialize the owner title prefix: {error}"
        ))
    })?;
    Ok(format!(
        r#"(() => {{
  const key = Symbol.for("gitterm.browserOwner");
  const previous = window[key];
  if (previous) {{
    if (previous.observer) previous.observer.disconnect();
    if (document.title.startsWith(previous.prefix)) {{
      document.title = document.title.slice(previous.prefix.length);
    }}
    delete window[key];
  }}
  const prefix = {prefix};
  if (prefix === null) return true;
  const state = {{ prefix, observer: null }};
  window[key] = state;
  const apply = () => {{
    if (!document.title.startsWith(prefix)) document.title = prefix + document.title;
  }};
  const watch = () => {{
    if (window[key] !== state) return;
    apply();
    const root = document.head || document.documentElement;
    if (!root) return;
    state.observer = new MutationObserver(apply);
    state.observer.observe(root, {{ childList: true, subtree: true, characterData: true }});
  }};
  if (document.readyState === "loading") {{
    document.addEventListener("DOMContentLoaded", watch, {{ once: true }});
  }} else {{
    watch();
  }}
  return true;
}})()"#
    ))
}

async fn full_page_capture_params(session: &CdpSession, device_scale_factor: f64) -> Result<Value> {
    let metrics = session.command("Page.getLayoutMetrics", json!({})).await?;
    let width = metrics
        .pointer("/contentSize/width")
        .and_then(Value::as_f64)
        .ok_or_else(|| BrowserControlError::new("Page.getLayoutMetrics omitted content width"))?;
    let height = metrics
        .pointer("/contentSize/height")
        .and_then(Value::as_f64)
        .ok_or_else(|| BrowserControlError::new("Page.getLayoutMetrics omitted content height"))?;
    if !width.is_finite()
        || !height.is_finite()
        || !device_scale_factor.is_finite()
        || width <= 0.0
        || height <= 0.0
        || device_scale_factor <= 0.0
    {
        return Err(BrowserControlError::new(format!(
            "Chrome returned invalid full-page dimensions {width}x{height} at {device_scale_factor}x scale"
        )));
    }
    let encoded_pixels = width * height * device_scale_factor * device_scale_factor;
    if width > MAX_FULL_PAGE_CAPTURE_WIDTH
        || height > MAX_FULL_PAGE_CAPTURE_HEIGHT
        || encoded_pixels > MAX_FULL_PAGE_CAPTURE_PIXELS
    {
        return Err(BrowserControlError::new(format!(
            "full-page capture {width:.0}x{height:.0} exceeds the safe evidence limit"
        )));
    }
    Ok(json!({
        "format": "png",
        "captureBeyondViewport": true,
        "clip": { "x": 0, "y": 0, "width": width, "height": height, "scale": 1 }
    }))
}

pub(crate) fn validate_navigation_url(raw_url: &str) -> Result<Url> {
    let url = Url::parse(raw_url).map_err(|error| {
        BrowserControlError::new(format!("browser navigation URL is invalid: {error}"))
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(BrowserControlError::new(format!(
            "browser navigation only permits http and https URLs, not {}",
            url.scheme()
        )));
    }
    Ok(url)
}

pub(crate) fn locator_expression(
    locator: &BrowserLocator,
    preparation: LocatorPreparation,
) -> Result<String> {
    if let BrowserLocator::Ref { .. } = locator {
        return Err(BrowserControlError::new(
            "browser ref locators come from browser_snapshot_refs and only work with the \
             agent-browser engine's click and type; use a role, text, or CSS locator here",
        ));
    }
    let locator_json = serde_json::to_string(locator).map_err(|error| {
        BrowserControlError::new(format!("failed to serialize browser locator: {error}"))
    })?;
    let preparation_json = serde_json::to_string(preparation.as_str()).map_err(|error| {
        BrowserControlError::new(format!("failed to serialize browser action: {error}"))
    })?;
    Ok(r#"(() => {
        const locator = __LOCATOR__;
        const preparation = __PREPARATION__;
        const normalize = (value) => (value || '').replace(/\s+/g, ' ').trim();
        const visible = (element) => {
            const style = window.getComputedStyle(element);
            const rect = element.getBoundingClientRect();
            return style.visibility !== 'hidden' && style.display !== 'none' && rect.width > 0 && rect.height > 0;
        };
        const roleFor = (element) => {
            const explicit = element.getAttribute('role');
            if (explicit) return explicit;
            const tag = element.tagName.toLowerCase();
            if (tag === 'a' && element.hasAttribute('href')) return 'link';
            if (tag === 'button') return 'button';
            if (tag === 'textarea') return 'textbox';
            if (tag === 'select') return element.multiple ? 'listbox' : 'combobox';
            if (tag === 'input') {
                const type = (element.type || 'text').toLowerCase();
                if (type === 'checkbox') return 'checkbox';
                if (type === 'radio') return 'radio';
                if (type === 'range') return 'slider';
                if (['button', 'submit', 'reset'].includes(type)) return 'button';
                if (type !== 'hidden') return 'textbox';
            }
            return null;
        };
        const nameFor = (element) => {
            const labelledBy = element.getAttribute('aria-labelledby');
            const labelledText = labelledBy ? labelledBy.split(/\s+/).map((id) => document.getElementById(id)?.innerText || '').join(' ') : '';
            const labelText = element.labels ? Array.from(element.labels).map((label) => label.innerText).join(' ') : '';
            return normalize(
                element.getAttribute('aria-label') || labelledText || labelText ||
                element.getAttribute('alt') || element.getAttribute('title') ||
                element.getAttribute('placeholder') || element.innerText || element.value
            ) || null;
        };
        const textMatches = (actual, expected, exact) => {
            const normalizedActual = normalize(actual);
            const normalizedExpected = normalize(expected);
            return exact
                ? normalizedActual === normalizedExpected
                : normalizedActual.toLocaleLowerCase().includes(normalizedExpected.toLocaleLowerCase());
        };

        let matches = [];
        try {
            if (locator.kind === 'css') {
                matches = Array.from(document.querySelectorAll(locator.selector));
            } else if (locator.kind === 'role') {
                matches = Array.from(document.querySelectorAll('a[href], button, input, select, textarea, [role], [tabindex]'))
                    .filter((element) => roleFor(element) === locator.role)
                    .filter((element) => locator.name === null || textMatches(nameFor(element), locator.name, locator.exact));
            } else if (locator.kind === 'text') {
                matches = Array.from(document.querySelectorAll('body *')).filter((element) => {
                    if (!textMatches(element.innerText, locator.text, locator.exact)) return false;
                    return !Array.from(element.children).some((child) => textMatches(child.innerText, locator.text, locator.exact));
                });
            } else {
                return { matchCount: 0, target: null, error: `unsupported locator kind: ${locator.kind}` };
            }
        } catch (error) {
            return { matchCount: 0, target: null, error: String(error) };
        }

        matches = Array.from(new Set(matches)).filter(visible);
        if (matches.length !== 1) {
            return { matchCount: matches.length, target: null, error: null };
        }

        const element = matches[0];
        const disabled = Boolean(element.disabled) || element.getAttribute('aria-disabled') === 'true';
        if (preparation === 'replace_text') {
            const tag = element.tagName.toLowerCase();
            const inputType = tag === 'input' ? (element.type || 'text').toLowerCase() : null;
            const textInput = tag === 'textarea' || (tag === 'input' && !['button', 'checkbox', 'file', 'hidden', 'radio', 'range', 'reset', 'submit'].includes(inputType));
            if (!textInput && !element.isContentEditable) {
                return { matchCount: 1, target: null, error: `matched ${tag} element is not editable` };
            }
            element.focus();
            if (textInput) {
                element.select();
            } else {
                const selection = window.getSelection();
                const range = document.createRange();
                range.selectNodeContents(element);
                selection.removeAllRanges();
                selection.addRange(range);
            }
        } else if (preparation === 'point') {
            element.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
        }
        const rect = element.getBoundingClientRect();
        return {
            matchCount: 1,
            error: null,
            target: {
                tag: element.tagName.toLowerCase(),
                role: roleFor(element),
                name: nameFor(element),
                x: rect.left + (rect.width / 2),
                y: rect.top + (rect.height / 2),
                disabled
            }
        };
    })()"#
        .replace("__LOCATOR__", &locator_json)
        .replace("__PREPARATION__", &preparation_json))
}

async fn evaluate_by_value<T: DeserializeOwned>(
    session: &CdpSession,
    expression: &str,
    operation: &str,
) -> Result<T> {
    let result = session
        .command(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": true
            }),
        )
        .await?;
    if let Some(exception) = result
        .pointer("/exceptionDetails/exception/description")
        .and_then(Value::as_str)
        .or_else(|| {
            result
                .pointer("/exceptionDetails/text")
                .and_then(Value::as_str)
        })
    {
        return Err(BrowserControlError::new(format!(
            "Chrome failed while evaluating {operation}: {exception}"
        )));
    }
    let value = result
        .pointer("/result/value")
        .cloned()
        .ok_or_else(|| BrowserControlError::new(format!("Chrome omitted {operation} data")))?;
    serde_json::from_value(value).map_err(|error| {
        BrowserControlError::new(format!(
            "Chrome returned malformed {operation} data: {error}"
        ))
    })
}

pub(crate) fn dom_outline_expression(target: &str) -> Result<String> {
    let target = serde_json::to_string(target).map_err(|error| {
        BrowserControlError::new(format!("failed to serialize browser target name: {error}"))
    })?;
    Ok(r#"(() => {
        const target = __TARGET__;
        const maxNodes = __MAX_NODES__;
        const maxScanned = __MAX_SCANNED__;
        const maxDepth = __MAX_DEPTH__;
        const maxText = __MAX_TEXT__;
        const maxField = __MAX_FIELD__;
        const maxClasses = __MAX_CLASSES__;
        const registryLimit = maxNodes * 4;
        const registryKey = '__gittermV6DomInspectorRegistry';
        const normalize = (value) => (value || '').replace(/\s+/g, ' ').trim();
        const roleFor = (element) => {
            const explicit = element.getAttribute('role');
            if (explicit) return explicit;
            const tag = element.tagName.toLowerCase();
            if (tag === 'a' && element.hasAttribute('href')) return 'link';
            if (tag === 'button') return 'button';
            if (tag === 'textarea') return 'textbox';
            if (tag === 'select') return element.multiple ? 'listbox' : 'combobox';
            if (/^h[1-6]$/.test(tag)) return 'heading';
            if (tag === 'nav') return 'navigation';
            if (tag === 'main') return 'main';
            if (tag === 'form') return 'form';
            if (tag === 'table') return 'table';
            if (tag === 'img') return 'img';
            if (tag === 'input') {
                const type = (element.type || 'text').toLowerCase();
                if (type === 'checkbox') return 'checkbox';
                if (type === 'radio') return 'radio';
                if (type === 'range') return 'slider';
                if (['button', 'submit', 'reset'].includes(type)) return 'button';
                if (type !== 'hidden') return 'textbox';
            }
            return null;
        };
        const nameFor = (element) => {
            const labelledBy = element.getAttribute('aria-labelledby');
            const labelledText = labelledBy ? labelledBy.split(/\s+/).map((id) => document.getElementById(id)?.innerText || '').join(' ') : '';
            const labelText = element.labels ? Array.from(element.labels).map((label) => label.innerText).join(' ') : '';
            return normalize(element.getAttribute('aria-label') || labelledText || labelText ||
                element.getAttribute('alt') || element.getAttribute('title') ||
                element.getAttribute('placeholder') || '') || null;
        };
        const directText = (element) => normalize(Array.from(element.childNodes)
            .filter((node) => node.nodeType === Node.TEXT_NODE)
            .map((node) => node.textContent || '').join(' '));
        const visible = (element) => {
            const style = window.getComputedStyle(element);
            const rect = element.getBoundingClientRect();
            return style.visibility !== 'hidden' && style.display !== 'none' &&
                parseFloat(style.opacity || '1') > 0 && rect.width > 0 && rect.height > 0;
        };
        const semanticTags = new Set(['body', 'main', 'header', 'nav', 'aside', 'section', 'article',
            'footer', 'form', 'dialog', 'details', 'summary', 'h1', 'h2', 'h3', 'h4', 'h5', 'h6',
            'button', 'a', 'input', 'select', 'textarea', 'label', 'table', 'thead', 'tbody', 'tfoot',
            'tr', 'th', 'td', 'ul', 'ol', 'li', 'img', 'svg', 'figure', 'figcaption']);
        const meaningful = (element) => semanticTags.has(element.tagName.toLowerCase()) ||
            Boolean(element.id || element.getAttribute('role') || directText(element));
        let registry = globalThis[registryKey];
        if (!registry || registry.document !== document) {
            const documentId = globalThis.crypto?.randomUUID?.() || `${Date.now()}-${Math.random().toString(16).slice(2)}`;
            registry = { document, documentId, nextId: 1, byNode: new WeakMap(), byRef: new Map() };
            globalThis[registryKey] = registry;
        }
        const refFor = (element) => {
            const existing = registry.byNode.get(element);
            if (existing) return existing;
            if (registry.byRef.size >= registryLimit) return null;
            const nodeRef = `${registry.documentId}:node-${registry.nextId++}`;
            registry.byNode.set(element, nodeRef);
            registry.byRef.set(nodeRef, new WeakRef(element));
            return nodeRef;
        };
        const nodes = [];
        let truncated = false;
        let scanned = 0;
        const visit = (element, parentRef, depth, treeDepth) => {
            scanned += 1;
            if (scanned > maxScanned || treeDepth > maxDepth * 4) { truncated = true; return; }
            if (nodes.length >= maxNodes) { truncated = true; return; }
            if (depth > maxDepth) { truncated = true; return; }
            if (!visible(element)) return;
            let nextParent = parentRef;
            let nextDepth = depth;
            if (meaningful(element)) {
                const nodeRef = refFor(element);
                if (!nodeRef) { truncated = true; return; }
                const rect = element.getBoundingClientRect();
                const role = roleFor(element);
                const name = nameFor(element);
                const text = directText(element) || (['button', 'a', 'label', 'summary'].includes(element.tagName.toLowerCase()) ? normalize(element.innerText) : '');
                nodes.push({
                    nodeRef,
                    parentRef,
                    depth,
                    tag: element.tagName.toLowerCase(),
                    id: element.id ? element.id.slice(0, maxField) : null,
                    classes: Array.from(element.classList || []).slice(0, maxClasses).map((value) => value.slice(0, maxField)),
                    role: role ? role.slice(0, maxField) : null,
                    name: name ? name.slice(0, maxText) : null,
                    text: text ? text.slice(0, maxText) : null,
                    bounds: { x: rect.x, y: rect.y, width: rect.width, height: rect.height },
                    disabled: Boolean(element.disabled) || element.getAttribute('aria-disabled') === 'true',
                    expanded: element.getAttribute('aria-expanded')?.slice(0, maxField) || null,
                    selected: element.getAttribute('aria-selected')?.slice(0, maxField) || null,
                    checked: element.getAttribute('aria-checked')?.slice(0, maxField) || null
                });
                nextParent = nodeRef;
                nextDepth = depth + 1;
            }
            for (const child of element.children) {
                visit(child, nextParent, nextDepth, treeDepth + 1);
                if (nodes.length >= maxNodes) { truncated = true; break; }
            }
        };
        if (document.body) visit(document.body, null, 0, 0);
        return { target, documentId: registry.documentId, url: window.location.href.slice(0, __MAX_URL__),
            title: document.title.slice(0, maxField), nodes, truncated };
    })()"#
        .replace("__TARGET__", &target)
        .replace("__MAX_NODES__", &MAX_DOM_OUTLINE_NODES.to_string())
        .replace("__MAX_SCANNED__", &MAX_DOM_SCANNED_ELEMENTS.to_string())
        .replace("__MAX_DEPTH__", &MAX_DOM_OUTLINE_DEPTH.to_string())
        .replace("__MAX_TEXT__", &MAX_DOM_TEXT_CHARS.to_string())
        .replace("__MAX_FIELD__", &MAX_DOM_FIELD_CHARS.to_string())
        .replace("__MAX_URL__", &MAX_DIAGNOSTIC_URL_CHARS.to_string())
        .replace("__MAX_CLASSES__", &MAX_DOM_CLASSES.to_string()))
}

pub(crate) fn node_details_expression(
    target: &str,
    selector: &BrowserNodeSelector,
) -> Result<String> {
    let target = serde_json::to_string(target).map_err(|error| {
        BrowserControlError::new(format!("failed to serialize browser target name: {error}"))
    })?;
    let selector = serde_json::to_string(selector).map_err(|error| {
        BrowserControlError::new(format!(
            "failed to serialize browser node selector: {error}"
        ))
    })?;
    Ok(r#"(() => {
        const target = __TARGET__;
        const selector = __SELECTOR__;
        const maxText = __MAX_TEXT__;
        const maxField = __MAX_FIELD__;
        const maxClasses = __MAX_CLASSES__;
        const maxAttributes = __MAX_ATTRIBUTES__;
        const maxAttributeValue = __MAX_ATTRIBUTE_VALUE__;
        const maxStyleValue = __MAX_STYLE_VALUE__;
        const maxOuterHtml = __MAX_OUTER_HTML__;
        const registryKey = '__gittermV6DomInspectorRegistry';
        const normalize = (value) => (value || '').replace(/\s+/g, ' ').trim();
        const roleFor = (element) => {
            const explicit = element.getAttribute('role');
            if (explicit) return explicit;
            const tag = element.tagName.toLowerCase();
            if (tag === 'a' && element.hasAttribute('href')) return 'link';
            if (tag === 'button') return 'button';
            if (tag === 'textarea') return 'textbox';
            if (tag === 'select') return element.multiple ? 'listbox' : 'combobox';
            if (/^h[1-6]$/.test(tag)) return 'heading';
            if (tag === 'input') {
                const type = (element.type || 'text').toLowerCase();
                if (type === 'checkbox') return 'checkbox';
                if (type === 'radio') return 'radio';
                if (type === 'range') return 'slider';
                if (['button', 'submit', 'reset'].includes(type)) return 'button';
                if (type !== 'hidden') return 'textbox';
            }
            return null;
        };
        const nameFor = (element) => {
            const labelledBy = element.getAttribute('aria-labelledby');
            const labelledText = labelledBy ? labelledBy.split(/\s+/).map((id) => document.getElementById(id)?.innerText || '').join(' ') : '';
            const labelText = element.labels ? Array.from(element.labels).map((label) => label.innerText).join(' ') : '';
            return normalize(element.getAttribute('aria-label') || labelledText || labelText ||
                element.getAttribute('alt') || element.getAttribute('title') ||
                element.getAttribute('placeholder') || element.innerText || element.value) || null;
        };
        const visible = (element) => {
            const style = window.getComputedStyle(element);
            const rect = element.getBoundingClientRect();
            return style.visibility !== 'hidden' && style.display !== 'none' &&
                parseFloat(style.opacity || '1') > 0 && rect.width > 0 && rect.height > 0;
        };
        const textMatches = (actual, expected, exact) => {
            const left = normalize(actual);
            const right = normalize(expected);
            return exact ? left === right : left.toLocaleLowerCase().includes(right.toLocaleLowerCase());
        };
        let registry = globalThis[registryKey];
        if (!registry || registry.document !== document) {
            const documentId = globalThis.crypto?.randomUUID?.() || `${Date.now()}-${Math.random().toString(16).slice(2)}`;
            registry = { document, documentId, nextId: 1, byNode: new WeakMap(), byRef: new Map() };
            globalThis[registryKey] = registry;
        }
        const refFor = (element) => {
            const existing = registry.byNode.get(element);
            if (existing) return existing;
            const nodeRef = `${registry.documentId}:node-${registry.nextId++}`;
            registry.byNode.set(element, nodeRef);
            registry.byRef.set(nodeRef, new WeakRef(element));
            return nodeRef;
        };
        let matches = [];
        try {
            if (selector.kind === 'node_ref') {
                const element = registry.byRef.get(selector.node_ref)?.deref();
                if (!element || !element.isConnected) {
                    return { error: `DOM node reference '${selector.node_ref}' is stale or does not belong to the current document`, matchCount: 0, details: null };
                }
                matches = [element];
            } else if (selector.kind === 'locator') {
                const locator = selector.locator;
                if (locator.kind === 'css') {
                    matches = Array.from(document.querySelectorAll(locator.selector));
                } else if (locator.kind === 'role') {
                    matches = Array.from(document.querySelectorAll('a[href], button, input, select, textarea, [role], h1, h2, h3, h4, h5, h6'))
                        .filter((element) => roleFor(element) === locator.role)
                        .filter((element) => locator.name === null || textMatches(nameFor(element), locator.name, locator.exact));
                } else if (locator.kind === 'text') {
                    matches = Array.from(document.querySelectorAll('body *')).filter((element) => {
                        if (!textMatches(element.innerText, locator.text, locator.exact)) return false;
                        return !Array.from(element.children).some((child) => textMatches(child.innerText, locator.text, locator.exact));
                    });
                } else {
                    return { error: `unsupported locator kind: ${locator.kind}`, matchCount: 0, details: null };
                }
            } else {
                return { error: `unsupported node selector kind: ${selector.kind}`, matchCount: 0, details: null };
            }
        } catch (error) {
            return { error: String(error), matchCount: 0, details: null };
        }
        matches = Array.from(new Set(matches)).filter(visible);
        if (matches.length !== 1) return { error: null, matchCount: matches.length, details: null };
        const element = matches[0];
        const rect = element.getBoundingClientRect();
        const style = window.getComputedStyle(element);
        const styleNames = ['display', 'position', 'top', 'right', 'bottom', 'left', 'z-index',
            'box-sizing', 'overflow', 'overflow-x', 'overflow-y', 'flex-direction', 'flex-wrap',
            'flex-grow', 'flex-shrink', 'flex-basis', 'justify-content', 'align-items', 'align-content',
            'gap', 'row-gap', 'column-gap', 'grid-template-columns', 'grid-template-rows', 'grid-column',
            'grid-row', 'width', 'height', 'min-width', 'min-height', 'max-width', 'max-height',
            'margin-top', 'margin-right', 'margin-bottom', 'margin-left', 'padding-top', 'padding-right',
            'padding-bottom', 'padding-left', 'font-family', 'font-size', 'font-weight', 'font-style',
            'line-height', 'letter-spacing', 'text-align', 'text-decoration', 'color', 'background-color',
            'border-top-width', 'border-right-width', 'border-bottom-width', 'border-left-width',
            'border-top-color', 'border-right-color', 'border-bottom-color', 'border-left-color',
            'border-top-style', 'border-right-style', 'border-bottom-style', 'border-left-style',
            'border-radius', 'box-shadow', 'opacity', 'visibility', 'transform'];
        const sensitiveAttribute = /(^|[-_:])(password|passwd|secret|token|authorization|cookie|session|csrf|xsrf|api[-_]?key)([-_:]|$)/i;
        const urlAttributes = new Set(['href', 'src', 'action', 'formaction', 'poster', 'cite']);
        const sanitizeUrl = (value) => {
            try {
                const url = new URL(value, document.baseURI);
                if (!['http:', 'https:'].includes(url.protocol)) return '[non-http URL omitted]';
                url.username = '';
                url.password = '';
                url.search = '';
                url.hash = '';
                return url.toString();
            } catch (_) {
                return '[invalid URL omitted]';
            }
        };
        const sanitizeAttributeValue = (owner, attribute) => {
            const name = attribute.name.toLowerCase();
            const tag = owner.tagName.toLowerCase();
            const type = tag === 'input' ? (owner.getAttribute('type') || 'text').toLowerCase() : '';
            if (sensitiveAttribute.test(name) ||
                (name === 'value' && (tag === 'input' || tag === 'textarea')) ||
                (name === 'value' && type === 'hidden')) return '[redacted]';
            if (name === 'style') return '[inline style omitted; use computed styles]';
            if (name === 'srcset') return '[source set omitted]';
            if (urlAttributes.has(name)) return sanitizeUrl(attribute.value);
            return attribute.value;
        };
        const allAttributes = Array.from(element.attributes);
        const attributes = allAttributes.slice(0, maxAttributes).map((attribute) => ({
            name: attribute.name.slice(0, maxField),
            value: sanitizeAttributeValue(element, attribute).slice(0, maxAttributeValue)
        }));
        const styles = styleNames.map((name) => ({ name, value: style.getPropertyValue(name).slice(0, maxStyleValue) }));
        const clone = element.cloneNode(true);
        const originals = [element, ...element.querySelectorAll('*')];
        const clones = [clone, ...clone.querySelectorAll('*')];
        for (let index = 0; index < clones.length; index += 1) {
            const original = originals[index];
            const copy = clones[index];
            for (const attribute of Array.from(copy.attributes)) {
                const source = original.getAttributeNode(attribute.name) || attribute;
                copy.setAttribute(attribute.name, sanitizeAttributeValue(original, source));
            }
            const tag = copy.tagName.toLowerCase();
            const type = tag === 'input' ? (copy.getAttribute('type') || 'text').toLowerCase() : '';
            if (tag === 'textarea' || (tag === 'input' && ['password', 'hidden'].includes(type))) {
                copy.textContent = '[redacted]';
                copy.setAttribute('value', '[redacted]');
            }
        }
        const outer = clone.outerHTML || '';
        return { error: null, matchCount: 1, details: {
            target,
            documentId: registry.documentId,
            nodeRef: refFor(element),
            tag: element.tagName.toLowerCase(),
            id: element.id ? element.id.slice(0, maxField) : null,
            classes: Array.from(element.classList || []).slice(0, maxClasses).map((value) => value.slice(0, maxField)),
            role: roleFor(element)?.slice(0, maxField) || null,
            name: nameFor(element)?.slice(0, maxText) || null,
            text: element.matches('input[type="password" i], input[type="hidden" i]') ? null :
                normalize(element.innerText || element.value || '').slice(0, maxText) || null,
            bounds: { x: rect.x, y: rect.y, width: rect.width, height: rect.height },
            attributes,
            attributesTruncated: allAttributes.length > maxAttributes,
            styles,
            outerHtml: outer.slice(0, maxOuterHtml),
            outerHtmlTruncated: outer.length > maxOuterHtml
        }};
    })()"#
        .replace("__TARGET__", &target)
        .replace("__SELECTOR__", &selector)
        .replace("__MAX_TEXT__", &MAX_DOM_TEXT_CHARS.to_string())
        .replace("__MAX_FIELD__", &MAX_DOM_FIELD_CHARS.to_string())
        .replace("__MAX_CLASSES__", &MAX_DOM_CLASSES.to_string())
        .replace("__MAX_ATTRIBUTES__", &MAX_NODE_ATTRIBUTES.to_string())
        .replace(
            "__MAX_ATTRIBUTE_VALUE__",
            &MAX_NODE_ATTRIBUTE_VALUE_CHARS.to_string(),
        )
        .replace("__MAX_STYLE_VALUE__", &MAX_STYLE_VALUE_CHARS.to_string())
        .replace("__MAX_OUTER_HTML__", &MAX_OUTER_HTML_CHARS.to_string()))
}

pub(crate) fn snapshot_expression() -> String {
    r#"(() => {
            const normalize = (value) => (value || '').replace(/\s+/g, ' ').trim();
            const roleFor = (element) => {
                const explicit = element.getAttribute('role');
                if (explicit) return explicit;
                const tag = element.tagName.toLowerCase();
                if (tag === 'a' && element.hasAttribute('href')) return 'link';
                if (tag === 'button') return 'button';
                if (tag === 'textarea') return 'textbox';
                if (tag === 'select') return element.multiple ? 'listbox' : 'combobox';
                if (tag === 'input') {
                    const type = (element.type || 'text').toLowerCase();
                    if (type === 'checkbox') return 'checkbox';
                    if (type === 'radio') return 'radio';
                    if (type === 'range') return 'slider';
                    if (['button', 'submit', 'reset'].includes(type)) return 'button';
                    if (type !== 'hidden') return 'textbox';
                }
                return null;
            };
            const nameFor = (element) => {
                const labelledBy = element.getAttribute('aria-labelledby');
                const labelledText = labelledBy ? labelledBy.split(/\s+/).map((id) => document.getElementById(id)?.innerText || '').join(' ') : '';
                const labelText = element.labels ? Array.from(element.labels).map((label) => label.innerText).join(' ') : '';
                return normalize(
                    element.getAttribute('aria-label') || labelledText || labelText ||
                    element.getAttribute('alt') || element.getAttribute('title') ||
                    element.getAttribute('placeholder') || element.innerText || element.value
                ) || null;
            };
            const selectorFor = (element) => {
                if (element.id) return `#${CSS.escape(element.id)}`;
                const parts = [];
                let current = element;
                while (current && current !== document.body) {
                    const tag = current.tagName.toLowerCase();
                    const siblings = current.parentElement ? Array.from(current.parentElement.children).filter((sibling) => sibling.tagName === current.tagName) : [];
                    const suffix = siblings.length > 1 ? `:nth-of-type(${siblings.indexOf(current) + 1})` : '';
                    parts.unshift(`${tag}${suffix}`);
                    current = current.parentElement;
                }
                return `body > ${parts.join(' > ')}`;
            };
            const elements = Array.from(document.querySelectorAll(
                'a[href], button, input, select, textarea, [role], [tabindex]'
            )).filter((element) => {
                const style = window.getComputedStyle(element);
                const rect = element.getBoundingClientRect();
                return style.visibility !== 'hidden' && style.display !== 'none' && rect.width > 0 && rect.height > 0;
            }).slice(0, __MAX_INTERACTIVE_ELEMENTS__).map((element, index) => {
                const role = roleFor(element);
                const name = nameFor(element);
                return {
                index,
                tag: element.tagName.toLowerCase(),
                role,
                name,
                text: normalize(element.innerText || element.value || element.alt || '').slice(0, 500),
                disabled: Boolean(element.disabled) || element.getAttribute('aria-disabled') === 'true',
                locator: role && name
                    ? { kind: 'role', role, name, exact: true }
                    : { kind: 'css', selector: selectorFor(element) }
                };
            });
            return {
                url: window.location.href,
                title: document.title,
                loadingState: document.readyState,
                visibleText: (document.body?.innerText || '').slice(0, __MAX_VISIBLE_TEXT_BYTES__),
                interactiveElements: elements,
                viewport: {
                    width: window.innerWidth,
                    height: window.innerHeight,
                    deviceScaleFactor: window.devicePixelRatio,
                    mobile: false
                }
            };
        })()"#
        .replace(
            "__MAX_INTERACTIVE_ELEMENTS__",
            &MAX_INTERACTIVE_ELEMENTS.to_string(),
        )
        .replace(
            "__MAX_VISIBLE_TEXT_BYTES__",
            &MAX_VISIBLE_TEXT_BYTES.to_string(),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StatusWatch {
        stop: tokio_util::sync::CancellationToken,
        task: JoinHandle<()>,
        revisions: mpsc::UnboundedReceiver<()>,
        polls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl StatusWatch {
        fn start(service: &BrowserControlService) -> Self {
            let stop = tokio_util::sync::CancellationToken::new();
            let (send, revisions) = mpsc::unbounded_channel();
            let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let task = tokio::spawn({
                let (service, stop, polls) = (service.clone(), stop.clone(), polls.clone());
                async move {
                    use std::future::{poll_fn, Future};
                    let watch = service.watch_status(stop, || {
                        let _ = send.send(());
                    });
                    tokio::pin!(watch);
                    poll_fn(|cx| {
                        polls.fetch_add(1, Ordering::Relaxed);
                        watch.as_mut().poll(cx)
                    })
                    .await
                    .unwrap();
                }
            });
            Self {
                stop,
                task,
                revisions,
                polls,
            }
        }

        async fn next(&mut self) {
            timeout(Duration::from_secs(2), self.revisions.recv())
                .await
                .expect("browser status revision within two seconds")
                .unwrap();
        }
    }

    async fn adopted_browser() -> (
        tempfile::TempDir,
        BrowserControlService,
        tokio::net::TcpListener,
    ) {
        let root = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        std::fs::write(
            root.path().join(DEVTOOLS_ACTIVE_PORT_FILE),
            format!(
                "{}\n/devtools/browser/fake\n",
                listener.local_addr().unwrap().port()
            ),
        )
        .unwrap();
        let service = BrowserControlService::with_profile_dir(
            root.path().to_path_buf(),
            DefaultTarget::OpenOnFirstUse,
        );
        (root, service, listener)
    }

    #[cfg(unix)]
    async fn stale_devtools_file_allows_launch(reply_with_http: bool) {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::AsyncWriteExt;

        async fn accept_stale(
            listener: &tokio::net::TcpListener,
            reply_with_http: bool,
        ) -> tokio::net::TcpStream {
            let (mut tcp, _) = listener.accept().await.unwrap();
            assert!(tcp.read(&mut [0; 256]).await.unwrap() > 0);
            if reply_with_http {
                tcp.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .await
                    .unwrap();
            }
            tcp
        }

        let (root, service, stale) = adopted_browser().await;
        timeout(CHROME_ADOPTION_TIMEOUT + Duration::from_secs(1), async {
            let (status, ()) = tokio::join!(biased; service.status_for("first-chat"), async {
                let mut other_chat = std::pin::pin!(service.targets("other-chat"));
                assert!(futures_util::poll!(&mut other_chat).is_pending());
                let _stale_connection = accept_stale(&stale, reply_with_http).await;
                let error = other_chat.await.unwrap_err();
                assert!(error.to_string().contains("browser is not running"));
            });
            assert_eq!(status.unwrap().state, BrowserState::Stopped);
        })
        .await
        .expect("adoption must release the other chat's call within the deadline");

        let launched = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let launched_port = launched.local_addr().unwrap().port();
        let chrome = root.path().join("fake-chrome");
        let active_port = root.path().join(DEVTOOLS_ACTIVE_PORT_FILE);
        let active_port = gitterm_core::workers::shell_word(active_port.to_str().unwrap());
        std::fs::write(
            &chrome,
            format!(
                "#!/bin/sh\n[ ! -e {active_port} ] || exit 1\nprintf '%s\\n' {launched_port} /devtools/browser/fake > {active_port}\nexec /bin/sleep 30\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&chrome, std::fs::Permissions::from_mode(0o700)).unwrap();
        let (status, ()) = timeout(CHROME_ADOPTION_TIMEOUT + Duration::from_secs(2), async {
            tokio::join!(
                service.launch(BrowserLaunchOptions {
                    executable: Some(chrome),
                    ..Default::default()
                }),
                async {
                    let _stale_connection = accept_stale(&stale, reply_with_http).await;
                    let (mut tcp, _) = launched.accept().await.unwrap();
                    assert!(tcp.read(&mut [0; 256]).await.unwrap() > 0);
                    tcp.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]",
                    )
                    .await
                    .unwrap();
                }
            )
        })
        .await
        .expect("Open must start a new child after the failed adoption");
        let status = status.unwrap();
        assert_eq!(status.state, BrowserState::Running);
        assert_eq!(status.devtools_port, Some(launched_port));
        assert!(status.process_id.is_some());
        service.controller.lock().await.terminate_child().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn browser_open_replaces_stale_port_that_serves_http() {
        stale_devtools_file_allows_launch(true).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn browser_open_replaces_stale_port_that_never_answers() {
        stale_devtools_file_allows_launch(false).await;
    }

    #[tokio::test]
    async fn browser_status_watch_reconnects_to_slow_adopted_chrome_and_reports_exit() {
        let (_root, service, listener) = adopted_browser().await;
        let mut watch = StatusWatch::start(&service);
        let (tcp, _) = listener.accept().await.unwrap();
        let socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
        watch.next().await;
        assert_eq!(service.status().await.unwrap().state, BrowserState::Running);
        service
            .insert_test_target("owner", "primary", "original-page")
            .await;

        drop(socket);
        let (tcp, _) = timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        // A reconnect preserves the current target past the adoption deadline.
        tokio::time::pause();
        tokio::time::advance(CHROME_ADOPTION_TIMEOUT + Duration::from_secs(1)).await;
        let status = service.status().await.unwrap();
        assert_eq!(status.state, BrowserState::Running);
        assert_eq!(status.target_id.as_deref(), Some("original-page"));
        assert!(watch.revisions.try_recv().is_err());
        tokio::time::resume();
        let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();

        use futures_util::FutureExt;
        assert!(
            socket.next().now_or_never().is_none(),
            "the watcher sent a CDP command"
        );
        tokio::time::pause();
        tokio::task::yield_now().await;
        let before = watch.polls.load(Ordering::Relaxed);
        tokio::time::advance(Duration::from_secs(60)).await;
        assert_eq!(watch.polls.load(Ordering::Relaxed), before);
        assert!(listener.accept().now_or_never().is_none());
        assert!(watch.revisions.try_recv().is_err());
        tokio::time::resume();

        drop(listener);
        drop(socket);
        watch.next().await;
        assert_eq!(service.status().await.unwrap().state, BrowserState::Stopped);
        watch.stop.cancel();
        watch.task.await.unwrap();
    }

    #[tokio::test]
    async fn browser_status_watch_closes_its_adopted_socket_on_host_stop() {
        let (_root, service, listener) = adopted_browser().await;
        let mut watch = StatusWatch::start(&service);
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
        watch.next().await;
        watch.stop.cancel();
        watch.task.await.unwrap();
        let frame = timeout(Duration::from_secs(2), socket.next())
            .await
            .unwrap();
        assert!(
            frame.as_ref().is_none_or(|frame| frame.is_err()),
            "{frame:?}"
        );
        // Only the monitor socket closes. The browser endpoint stays up.
        assert_eq!(service.status().await.unwrap().state, BrowserState::Running);

        let error = timeout(
            Duration::from_secs(1),
            service.clone().watch_status(CancellationToken::new(), || {
                panic!("a second watch cannot emit revisions")
            }),
        )
        .await
        .expect("a second watch must fail immediately")
        .unwrap_err();
        assert!(error.to_string().contains("already claimed"));
    }

    #[tokio::test]
    async fn browser_label_retry_replaces_the_script_after_an_incomplete_title_update() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/devtools/page/one", listener.local_addr().unwrap());
        let cdp = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            for (method, reply) in [
                (
                    "Page.addScriptToEvaluateOnNewDocument",
                    json!({"result": {"identifier": "first"}}),
                ),
                (
                    "Runtime.evaluate",
                    json!({"error": {"message": "page is navigating"}}),
                ),
                (
                    "Page.removeScriptToEvaluateOnNewDocument",
                    json!({"result": {}}),
                ),
                (
                    "Page.addScriptToEvaluateOnNewDocument",
                    json!({"result": {"identifier": "second"}}),
                ),
                (
                    "Runtime.evaluate",
                    json!({"result": {"result": {"value": true}}}),
                ),
            ] {
                let message = socket.next().await.unwrap().unwrap();
                let request: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                assert_eq!(request["method"], method);
                if method == "Page.removeScriptToEvaluateOnNewDocument" {
                    assert_eq!(request["params"]["identifier"], "first");
                }
                let mut reply = reply;
                reply["id"] = request["id"].clone();
                socket.send(Message::Text(reply.to_string())).await.unwrap();
            }
        });
        let root = tempfile::tempdir().unwrap();
        let mut controller = BrowserController::new(root.path());
        let key = TargetKey::new("owner", "primary");
        let mut target = ManagedBrowserTarget::unattached("one".into());
        target.session = Some(CdpSession::connect(&url).await.unwrap());
        controller.registry.targets.insert(key.clone(), target);
        let labels = HashMap::from([("owner".into(), "Retried title".into())]);
        assert!(controller.set_owner_labels(labels.clone()).await.is_err());
        controller.set_owner_labels(labels).await.unwrap();
        let target = controller.registry.get(&key).unwrap();
        assert_eq!(target.title_script.as_deref(), Some("second"));
        assert_eq!(target.title_prefix.as_deref(), Some("[Retried title] "));
        cdp.await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn browser_status_watch_observes_owned_child_exit_without_an_idle_probe() {
        use std::os::unix::fs::PermissionsExt;

        let (root, service, listener) = adopted_browser().await;
        std::fs::remove_file(root.path().join(DEVTOOLS_ACTIVE_PORT_FILE)).unwrap();
        let chrome = root.path().join("fake-chrome");
        let active_port = root.path().join(DEVTOOLS_ACTIVE_PORT_FILE);
        let kill_cue = root.path().join("kill-fake");
        std::fs::write(
            &chrome,
            format!(
                "#!/bin/sh\nprintf '%s\\n' {} /devtools/browser/fake > {}\nwhile [ ! -f {} ]; do /bin/sleep 0.02; done\nkill -KILL \"$$\"\n",
                listener.local_addr().unwrap().port(),
                gitterm_core::workers::shell_word(active_port.to_str().unwrap()),
                gitterm_core::workers::shell_word(kill_cue.to_str().unwrap())
            ),
        )
        .unwrap();
        std::fs::set_permissions(&chrome, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut watch = StatusWatch::start(&service);
        let launch = tokio::spawn({
            let service = service.clone();
            async move {
                service
                    .launch(BrowserLaunchOptions {
                        executable: Some(chrome),
                        ..Default::default()
                    })
                    .await
                    .unwrap()
            }
        });
        let (mut request, _) = timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        use tokio::io::AsyncWriteExt;
        let mut head = [0; 256];
        assert!(request.read(&mut head).await.unwrap() > 0);
        request
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]")
            .await
            .unwrap();
        drop(request);
        assert_eq!(launch.await.unwrap().state, BrowserState::Running);
        watch.next().await;

        use futures_util::FutureExt;
        service
            .insert_test_target("owner", "primary", "original-page")
            .await;
        tokio::time::pause();
        tokio::task::yield_now().await;
        let before = watch.polls.load(Ordering::Relaxed);
        tokio::time::advance(Duration::from_secs(60)).await;
        assert_eq!(watch.polls.load(Ordering::Relaxed), before);
        assert!(listener.accept().now_or_never().is_none());
        assert_eq!(
            service.status().await.unwrap().target_id.as_deref(),
            Some("original-page")
        );
        tokio::time::resume();

        drop(listener);
        // The scratch child kills itself without going through the controller.
        std::fs::write(kill_cue, []).unwrap();
        watch.next().await;
        assert_eq!(service.status().await.unwrap().state, BrowserState::Exited);
        watch.stop.cancel();
        watch.task.await.unwrap();
    }

    #[tokio::test]
    #[ignore = "launches isolated headless Chrome"]
    async fn isolated_html_preview_captures_png_console_height_and_cleans_up_timeout() {
        let profiles = || {
            std::fs::read_dir(env::temp_dir())
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("gitterm-v6-html-preview-")
                })
                .map(|entry| entry.path())
                .collect::<HashSet<_>>()
        };
        let before = profiles();
        let request = gitterm_core::content::html_render::HtmlPreviewRequest {
            html: r#"<body><div style="height:4300px">A tall visual</div><script>
                console.log('RTC', typeof RTCPeerConnection, typeof webkitRTCPeerConnection);
                console.log('THEME',getComputedStyle(document.documentElement).getPropertyValue('--bg'));
                try { parent.document.body; console.error('parent accessible'); } catch(e) { console.log('parent blocked'); }
                const child = document.createElement('iframe');
                child.srcdoc = '<script>parent.console.log("NESTED RTC",typeof RTCPeerConnection,typeof webkitRTCPeerConnection)<\\/script>';
                document.body.append(child);
                console.warn('preview warning');
            </script></body>"#.into(),
            width: Some(390), theme: Some(gitterm_core::content::html_render::HtmlTheme::Light),
        };
        let value = preview_html(request).await.unwrap();
        assert_eq!(value["width"], 390);
        assert!(value["contentHeight"].as_u64().unwrap() >= 4300);
        assert_eq!(value["capturedHeight"], 4000);
        let console = value["consoleMessages"].to_string();
        assert!(console.contains("RTC undefined undefined"), "{console}");
        assert!(console.contains("parent blocked"), "{console}");
        assert!(console.contains("#eff1f5"), "{console}");
        assert!(console.contains("preview warning"), "{console}");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(value["png"].as_str().unwrap())
            .unwrap();
        let image = image::load_from_memory(&bytes).unwrap();
        assert_eq!((image.width(), image.height()), (390, 4000));
        std::fs::write(env::temp_dir().join("gitterm-v6-html-preview.png"), bytes).unwrap();
        assert_eq!(profiles(), before);
        let failure = preview_html(gitterm_core::content::html_render::HtmlPreviewRequest {
            html: "<script>while(true){}</script>".into(),
            width: None,
            theme: None,
        })
        .await
        .unwrap_err();
        assert!(
            failure.to_string().contains("timed out") || failure.to_string().contains("exceeded"),
            "{failure}"
        );
        assert_eq!(profiles(), before);
    }
    use std::fs;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn graceful_shutdown_refuses_an_endpoint_without_an_owned_child() {
        let temp = tempfile::tempdir().unwrap();
        let mut controller =
            BrowserController::with_profile_dir(temp.path().into(), DefaultTarget::Never);
        controller.endpoint = Some(DevToolsEndpoint {
            port: 9,
            browser_websocket_path: "/unverified".into(),
        });
        let error = controller.disconnect_gracefully().await.unwrap_err();
        assert!(error.to_string().contains("no owned Chrome child"));
        assert!(
            controller.endpoint.is_some(),
            "refusal retains unresolved ownership"
        );
    }

    #[test]
    fn browser_profile_is_nested_under_supplied_v6_config_root() {
        let root = Path::new("/tmp/test-gitterm-v6");
        assert_eq!(
            browser_profile_dir(root),
            PathBuf::from("/tmp/test-gitterm-v6/browser-profile")
        );
        assert_ne!(
            browser_profile_dir(root),
            PathBuf::from("/tmp/test-gitterm/browser-profile")
        );
    }

    #[test]
    fn launch_args_use_random_loopback_devtools_and_visible_dedicated_profile() {
        let profile = Path::new("/tmp/gitterm-v6/browser-profile");
        let args = chrome_launch_args(profile);
        assert!(args.contains(&format!("--user-data-dir={}", profile.display())));
        assert!(args.contains(&"--remote-debugging-address=127.0.0.1".to_string()));
        assert!(args.contains(&"--remote-debugging-port=0".to_string()));
        assert!(args.iter().all(|arg| !arg.contains("headless")));
        assert!(args
            .iter()
            .all(|arg| !arg.contains("gitterm/browser-profile")));
    }

    #[test]
    fn browser_profile_branding_is_distinct_and_preserves_existing_preferences() {
        let temp = tempdir().unwrap();
        let profile_dir = temp.path().join("browser-profile");
        let default_dir = profile_dir.join("Default");
        fs::create_dir_all(&default_dir).unwrap();
        fs::write(
            default_dir.join("Preferences"),
            br#"{"keep":{"existing":true},"profile":{"avatar_index":26}}"#,
        )
        .unwrap();
        fs::write(
            profile_dir.join("Local State"),
            br#"{"keep":{"local":true},"profile":{"info_cache":{"Default":{"active_time":42}}}}"#,
        )
        .unwrap();

        ensure_browser_profile_branding(&profile_dir).unwrap();

        let preferences: Value =
            serde_json::from_slice(&fs::read(default_dir.join("Preferences")).unwrap()).unwrap();
        assert_eq!(preferences["keep"]["existing"], true);
        assert_eq!(preferences["profile"]["avatar_index"], 26);
        assert_eq!(preferences["profile"]["name"], BROWSER_PROFILE_NAME);
        assert_eq!(
            preferences["browser"]["theme"]["user_color2"],
            BROWSER_PROFILE_COLOR
        );
        assert_eq!(
            preferences["extensions"]["theme"]["id"],
            "user_color_theme_id"
        );
        let local_state: Value =
            serde_json::from_slice(&fs::read(profile_dir.join("Local State")).unwrap()).unwrap();
        assert_eq!(local_state["keep"]["local"], true);
        assert_eq!(
            local_state["profile"]["info_cache"]["Default"]["active_time"],
            42
        );
        assert_eq!(
            local_state["profile"]["info_cache"]["Default"]["name"],
            BROWSER_PROFILE_NAME
        );
        assert_eq!(
            local_state["profile"]["info_cache"]["Default"]["is_using_default_name"],
            false
        );
    }

    #[tokio::test]
    async fn agent_activity_tracks_active_and_failed_operations() {
        let temp = tempdir().unwrap();
        let service = BrowserControlService::new(temp.path());
        let mut telemetry_changes = service.telemetry_changes();
        assert_eq!(*telemetry_changes.borrow(), 0);

        let activity_id = service
            .begin_agent_operation(BrowserOperation::Navigate)
            .await;
        telemetry_changes.changed().await.unwrap();
        assert_eq!(*telemetry_changes.borrow_and_update(), 1);
        let active = service.telemetry().await.active_agent_operation.unwrap();
        assert_eq!(active.id, activity_id);
        assert_eq!(active.operation, BrowserOperation::Navigate);

        service
            .finish_agent_operation(activity_id, Some("navigation failed".to_string()))
            .await;
        telemetry_changes.changed().await.unwrap();
        assert_eq!(*telemetry_changes.borrow_and_update(), 2);
        let telemetry = service.telemetry().await;
        assert!(telemetry.active_agent_operation.is_none());
        let outcome = telemetry.last_agent_operation.unwrap();
        assert_eq!(outcome.operation, BrowserOperation::Navigate);
        assert_eq!(outcome.error.as_deref(), Some("navigation failed"));
    }

    #[test]
    fn parses_chrome_devtools_active_port_file() {
        let temp = tempdir().unwrap();
        let path = temp.path().join(DEVTOOLS_ACTIVE_PORT_FILE);
        fs::write(&path, "49152\n/devtools/browser/test-id\n").unwrap();
        let endpoint = read_devtools_active_port(&path).unwrap().unwrap();
        assert_eq!(endpoint.port, 49152);
    }

    #[test]
    fn rejects_malformed_chrome_devtools_active_port_file() {
        let temp = tempdir().unwrap();
        let path = temp.path().join(DEVTOOLS_ACTIVE_PORT_FILE);
        fs::write(&path, "not-a-port\n/devtools/browser/test-id\n").unwrap();
        let error = read_devtools_active_port(&path).unwrap_err();
        assert!(error.to_string().contains("invalid port"));
    }

    #[test]
    fn navigation_rejects_non_http_schemes() {
        assert!(validate_navigation_url("https://localhost:3000").is_ok());
        assert!(validate_navigation_url("http://127.0.0.1:8080").is_ok());
        assert!(validate_navigation_url("file:///etc/passwd").is_err());
        assert!(validate_navigation_url("javascript:alert(1)").is_err());
    }

    #[test]
    fn named_targets_and_evidence_labels_are_strict_and_generic() {
        for name in ["design", "implementation", "before", "after", "site-a"] {
            assert_eq!(validate_browser_target_name(name).unwrap(), name);
        }
        for name in ["", "Portal", "1target", "target space", "target/route"] {
            assert!(
                validate_browser_target_name(name).is_err(),
                "accepted {name:?}"
            );
        }
        assert_eq!(
            validate_evidence_label("  account settings / desktop  ").unwrap(),
            "account settings / desktop"
        );
        assert!(validate_evidence_label("\n").is_err());
        assert!(validate_evidence_label("route\u{0000}").is_err());
    }

    #[test]
    fn evidence_retention_replaces_matching_target_labels_and_stays_bounded() {
        let mut telemetry = BrowserTelemetrySnapshot::default();
        let evidence = |id: u64, target: String| BrowserEvidence {
            id,
            owner: "chat-a".to_string(),
            target,
            label: "account-settings".to_string(),
            capture_mode: BrowserCaptureMode::Viewport,
            title: "Settings".to_string(),
            display_url: Some("https://example.com/settings".to_string()),
            viewport: BrowserViewport::desktop(1_280, 720),
            captured_at: SystemTime::now(),
            console_error_count: 0,
            failed_request_count: 0,
            screenshot_png: Arc::new(vec![id as u8]),
        };
        let encoded = serde_json::to_vec(&evidence(42, "roundtrip".into())).unwrap();
        let decoded: BrowserEvidence = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(*decoded.screenshot_png, vec![42]);
        assert_eq!(decoded.owner, "chat-a");
        assert_eq!(decoded.target, "roundtrip");
        for id in 1..=7 {
            retain_browser_evidence(&mut telemetry, evidence(id, format!("target-{id}")));
        }
        assert_eq!(telemetry.evidence.len(), MAX_RETAINED_EVIDENCE);
        assert!(telemetry.evidence.iter().all(|capture| capture.id != 1));

        retain_browser_evidence(&mut telemetry, evidence(8, "target-2".to_string()));
        assert_eq!(telemetry.evidence.len(), MAX_RETAINED_EVIDENCE);
        assert_eq!(
            telemetry
                .evidence
                .iter()
                .filter(|capture| capture.target == "target-2")
                .count(),
            1
        );
        assert_eq!(telemetry.latest_evidence.as_ref().unwrap().id, 8);

        // Another chat's capture with the same target name and label is
        // its own evidence, not a replacement (TRU-176).
        retain_browser_evidence(
            &mut telemetry,
            BrowserEvidence {
                owner: "chat-b".to_string(),
                ..evidence(9, "target-2".to_string())
            },
        );
        let target_two = telemetry
            .evidence
            .iter()
            .filter(|capture| capture.target == "target-2")
            .map(|capture| (capture.owner.as_str(), capture.id))
            .collect::<Vec<_>>();
        assert_eq!(target_two, vec![("chat-a", 8), ("chat-b", 9)]);
    }

    fn live_page(id: &str, title: &str) -> DevToolsTarget {
        DevToolsTarget {
            id: id.to_string(),
            kind: "page".to_string(),
            url: format!("https://example.com/{id}"),
            title: title.to_string(),
            web_socket_debugger_url: Some(format!("ws://127.0.0.1:9/devtools/page/{id}")),
        }
    }

    fn registry_with(targets: &[(&str, &str, &str)]) -> BrowserTargetRegistry {
        let mut registry = BrowserTargetRegistry::default();
        for (owner, name, target_id) in targets {
            let key = TargetKey::new(owner, name);
            registry.targets.insert(
                key.clone(),
                ManagedBrowserTarget::unattached(target_id.to_string()),
            );
            registry.mark_active(&key);
        }
        registry
    }

    #[test]
    fn target_names_are_scoped_to_their_owning_chat() {
        let registry = registry_with(&[
            ("chat-a", "primary", "tab-1"),
            ("chat-b", "primary", "tab-2"),
        ]);
        let a = registry.key("chat-a", Some("primary")).unwrap();
        let b = registry.key("chat-b", Some("primary")).unwrap();
        assert_ne!(a, b);
        assert_eq!(registry.get(&a).unwrap().target_id, "tab-1");
        assert_eq!(registry.get(&b).unwrap().target_id, "tab-2");
        // Names stay validated whoever asks.
        assert!(registry.key("chat-a", Some("Not Valid")).is_err());
    }

    #[test]
    fn listing_shows_only_the_callers_own_targets() {
        let mut registry = registry_with(&[
            ("chat-a", "primary", "tab-1"),
            ("chat-a", "design", "tab-2"),
            ("chat-b", "primary", "tab-3"),
        ]);
        registry
            .labels
            .insert("chat-a".to_string(), "Settings work".to_string());
        let live = vec![
            live_page("tab-1", "[Settings work] Home"),
            live_page("tab-2", "Design"),
            live_page("tab-3", "Other chat page"),
            live_page("tab-4", "The user's own tab"),
        ];
        let listed = registry.infos("chat-a", &live);
        let names = listed
            .iter()
            .map(|target| (target.name.as_str(), target.title.as_str(), target.active))
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            vec![("design", "Design", true), ("primary", "Home", false)]
        );
        let other = registry.infos("chat-b", &live);
        assert_eq!(other.len(), 1);
        assert_eq!(other[0].target_id, "tab-3");
        // A chat that opened nothing sees nothing, not the user's tab.
        assert!(registry.infos("chat-c", &live).is_empty());
    }

    #[tokio::test]
    async fn another_chats_target_is_reported_as_not_found() {
        let temp = tempdir().unwrap();
        let mut controller = BrowserController::new(temp.path());
        controller.registry = registry_with(&[("chat-a", "design", "tab-1")]);
        let foreign = [
            controller
                .close_target("chat-b", "design")
                .await
                .unwrap_err(),
            controller
                .focus_target("chat-b", "design")
                .await
                .unwrap_err(),
            controller
                .navigate_in("chat-b", Some("design"), "https://example.com/")
                .await
                .unwrap_err(),
            controller
                .click_in("chat-b", Some("design"), &BrowserLocator::text("Save"))
                .await
                .unwrap_err(),
        ];
        let missing = browser_target_not_found("design").to_string();
        for error in foreign {
            assert_eq!(error.to_string(), missing);
        }
        // The owner reaches its own target: the failure is Chrome not
        // running, not a missing target.
        let own = controller
            .close_target("chat-a", "design")
            .await
            .unwrap_err()
            .to_string();
        assert!(own.contains("browser is not running"), "{own}");
    }

    #[test]
    fn omitting_target_means_the_callers_own_active_target_or_its_default() {
        let mut registry =
            registry_with(&[("chat-a", "design", "tab-1"), ("chat-b", "review", "tab-2")]);
        // chat-b used a target last, so it holds the window, but chat-a's
        // default is still its own.
        assert_eq!(registry.window, Some(TargetKey::new("chat-b", "review")));
        assert_eq!(
            registry.key("chat-a", None).unwrap(),
            TargetKey::new("chat-a", "design")
        );
        // A chat with no targets gets its own default, never another's.
        assert_eq!(
            registry.key("chat-c", None).unwrap(),
            TargetKey::new("chat-c", DEFAULT_BROWSER_TARGET_NAME)
        );
        // Closing the active target moves the default to a remaining one.
        registry.targets.insert(
            TargetKey::new("chat-a", "before"),
            ManagedBrowserTarget::unattached("tab-3".to_string()),
        );
        registry.remove(&TargetKey::new("chat-a", "design"));
        assert_eq!(
            registry.key("chat-a", None).unwrap(),
            TargetKey::new("chat-a", "before")
        );
        registry.remove(&TargetKey::new("chat-a", "before"));
        assert_eq!(
            registry.key("chat-a", None).unwrap(),
            TargetKey::new("chat-a", DEFAULT_BROWSER_TARGET_NAME)
        );
    }

    #[test]
    fn a_closed_chats_targets_become_ownerless() {
        let mut registry = registry_with(&[
            ("chat-a", "primary", "tab-1"),
            ("chat-a", "design", "tab-2"),
            ("chat-b", "primary", "tab-3"),
        ]);
        registry
            .labels
            .insert("chat-a".to_string(), "Settings work".to_string());
        let closed = HashSet::from(["chat-a".to_string()]);
        let mut released = registry
            .release(&closed)
            .into_iter()
            .map(|(key, managed)| (key.name, managed.target_id))
            .collect::<Vec<_>>();
        released.sort();
        assert_eq!(
            released,
            vec![
                ("design".to_string(), "tab-2".to_string()),
                ("primary".to_string(), "tab-1".to_string())
            ]
        );
        // The tabs are no longer managed, so no chat can reach them, and
        // no chat's default target can adopt them.
        assert!(!registry.is_managed("tab-1"));
        assert!(!registry.is_managed("tab-2"));
        assert!(!registry.owns_any("chat-a"));
        assert!(!registry.labels.contains_key("chat-a"));
        let live = vec![live_page("tab-1", "Home"), live_page("tab-3", "Other")];
        assert!(registry.infos("chat-a", &live).is_empty());
        // The other chat keeps its target.
        assert_eq!(registry.infos("chat-b", &live).len(), 1);
    }

    #[tokio::test]
    async fn focus_creates_and_brings_forward_a_window_when_no_pages_exist() {
        let devtools = test_support::FakeDevTools::start(&[]).await;
        let temp = tempdir().unwrap();
        let mut controller = BrowserController::new(temp.path());
        controller.endpoint = Some(DevToolsEndpoint {
            port: devtools.port,
            browser_websocket_path: "/devtools/browser/fake".to_string(),
        });

        controller.focus().await.unwrap();

        assert_eq!(
            *devtools.created_target_params.lock().unwrap(),
            vec![json!({ "url": "about:blank", "newWindow": true })]
        );
        assert_eq!(
            *devtools.calls.lock().unwrap(),
            vec![
                "Target.createTarget".to_string(),
                "Page.bringToFront".to_string()
            ]
        );
        assert_eq!(
            *devtools.pages.lock().unwrap(),
            vec!["created-page".to_string()]
        );
        assert!(controller.registry.targets.is_empty());
        assert!(controller.registry.window.is_none());
    }

    #[tokio::test]
    async fn an_agent_disconnect_closes_only_the_callers_targets() {
        let devtools =
            test_support::FakeDevTools::start(&["tab-a1", "tab-a2", "tab-b1", "tab-user"]).await;
        let temp = tempdir().unwrap();
        let mut controller = BrowserController::new(temp.path());
        controller.endpoint = Some(DevToolsEndpoint {
            port: devtools.port,
            browser_websocket_path: "/devtools/browser/fake".to_string(),
        });
        controller.registry = registry_with(&[
            ("chat-a", "primary", "tab-a1"),
            ("chat-a", "design", "tab-a2"),
            ("chat-b", "primary", "tab-b1"),
        ]);

        let outcome = controller.disconnect_owner("chat-a").await.unwrap();
        assert_eq!(
            outcome,
            BrowserOwnerDisconnect {
                closed_targets: vec!["design".to_string(), "primary".to_string()],
                browser_running: true,
            }
        );
        // Only chat-a's tabs were closed; Chrome was not asked to stop.
        assert_eq!(
            *devtools.calls.lock().unwrap(),
            vec![
                "Target.closeTarget:tab-a2".to_string(),
                "Target.closeTarget:tab-a1".to_string()
            ]
        );
        assert_eq!(
            *devtools.pages.lock().unwrap(),
            vec!["tab-b1".to_string(), "tab-user".to_string()]
        );
        assert_eq!(
            controller.status_snapshot().unwrap().state,
            BrowserState::Running
        );
        assert!(!controller.registry.owns_any("chat-a"));
        let live = vec![live_page("tab-b1", "Other"), live_page("tab-user", "Mine")];
        assert_eq!(controller.registry.infos("chat-b", &live).len(), 1);
        assert!(!controller.registry.is_managed("tab-user"));

        // A second disconnect has nothing left to close.
        let again = controller.disconnect_owner("chat-a").await.unwrap();
        assert!(again.closed_targets.is_empty());
        assert_eq!(devtools.calls.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn an_agent_disconnect_without_chrome_forgets_only_the_callers_targets() {
        let temp = tempdir().unwrap();
        let mut controller = BrowserController::new(temp.path());
        controller.registry = registry_with(&[
            ("chat-a", "design", "tab-1"),
            ("chat-b", "primary", "tab-2"),
        ]);
        let outcome = controller.disconnect_owner("chat-a").await.unwrap();
        assert_eq!(outcome.closed_targets, vec!["design".to_string()]);
        assert!(!outcome.browser_running);
        assert!(!controller.registry.owns_any("chat-a"));
        assert!(controller.registry.owns_any("chat-b"));
        assert!(controller.disconnect_owner("").await.is_err());
    }

    #[test]
    fn a_call_without_an_owning_chat_is_refused() {
        let registry = registry_with(&[("chat-a", "primary", "tab-1")]);
        let error = registry.key("", None).unwrap_err().to_string();
        assert!(error.contains("names no chat"), "{error}");
        assert!(registry.key("", Some("primary")).is_err());
    }

    #[test]
    fn owner_labels_are_short_single_line_and_stripped_from_reported_titles() {
        assert_eq!(
            owner_label("  Fix the\nlogin form "),
            Some("Fix the login form".to_string())
        );
        assert_eq!(owner_label("\t\n"), None);
        let long = owner_label("Investigate the flaky checkout end-to-end test").unwrap();
        assert_eq!(long.chars().count(), MAX_OWNER_LABEL_CHARS);
        assert!(long.ends_with('…'));

        let registry: BrowserTargetRegistry = BrowserTargetRegistry::default();
        // Unnamed owners show a short form of their id.
        assert_eq!(registry.title_prefix("7d1c2a4e-0b3f"), "[7d1c2a4e] ");
        assert_eq!(strip_owner_prefix("[7d1c2a4e] Home", "[7d1c2a4e] "), "Home");
        assert_eq!(
            strip_owner_prefix("[DEV] Home", "[7d1c2a4e] "),
            "[DEV] Home"
        );

        let script = owner_title_script(Some("[Fix \"it\"] ")).unwrap();
        assert!(script.contains(r#"const prefix = "[Fix \"it\"] ";"#));
        assert!(owner_title_script(None)
            .unwrap()
            .contains("const prefix = null;"));
    }

    #[test]
    fn snapshot_expression_includes_bounded_page_state() {
        let expression = snapshot_expression();
        assert!(expression.contains("visibleText"));
        assert!(expression.contains("interactiveElements"));
        assert!(expression.contains("locator"));
        assert!(expression.contains("viewport"));
        assert!(expression.contains(&MAX_VISIBLE_TEXT_BYTES.to_string()));
        assert!(expression.contains(&MAX_INTERACTIVE_ELEMENTS.to_string()));
    }

    #[test]
    fn dom_inspection_expressions_are_bounded_and_serialize_selectors_safely() {
        let outline = dom_outline_expression("design").unwrap();
        assert!(outline.contains(&MAX_DOM_OUTLINE_NODES.to_string()));
        assert!(outline.contains(&MAX_DOM_OUTLINE_DEPTH.to_string()));
        assert!(outline.contains("documentId"));
        assert!(outline.contains("new WeakRef"));
        assert!(!outline.contains("__MAX_"));

        let selector = BrowserNodeSelector::Locator {
            locator: BrowserLocator::role("button", "Save \"quoted\" value"),
        };
        let details = node_details_expression("implementation", &selector).unwrap();
        assert!(details.contains(r#"Save \"quoted\" value"#));
        assert!(details.contains(&MAX_OUTER_HTML_CHARS.to_string()));
        assert!(details.contains("grid-template-columns"));
        assert!(!details.contains("__SELECTOR__"));
        assert!(!details.contains("__MAX_"));

        assert!(BrowserNodeSelector::NodeRef {
            node_ref: String::new()
        }
        .validate()
        .is_err());
        assert!(BrowserNodeSelector::Locator {
            locator: BrowserLocator::css("x".repeat(MAX_LOCATOR_VALUE_CHARS + 1))
        }
        .validate()
        .is_err());
    }

    #[test]
    fn locators_validate_and_serialize_user_text_safely() {
        let locator = BrowserLocator::role("button", "Save \"quoted\" value");
        locator.validate().unwrap();
        let expression = locator_expression(&locator, LocatorPreparation::Point).unwrap();
        assert!(expression.contains(r#"Save \"quoted\" value"#));
        assert!(!expression.contains("__LOCATOR__"));

        let error = BrowserLocator::css("   ").validate().unwrap_err();
        assert!(error.to_string().contains("must not be empty"));
    }

    #[test]
    fn viewport_validation_bounds_responsive_metrics() {
        assert!(BrowserViewport::desktop(1_280, 720).validate().is_ok());
        assert!(BrowserViewport::mobile(390, 844, 3.0).validate().is_ok());
        assert!(BrowserViewport::desktop(199, 720).validate().is_err());
        assert!(BrowserViewport::mobile(390, 844, 5.0).validate().is_err());
    }

    #[tokio::test]
    async fn scroll_rejects_unbounded_or_non_finite_deltas_before_browser_access() {
        let temp = tempdir().unwrap();
        let mut controller = BrowserController::new(temp.path());
        assert!(controller
            .scroll_in("chat-a", None, f64::NAN, 0.0)
            .await
            .is_err());
        assert!(controller
            .scroll_in("chat-a", None, 0.0, 100_001.0)
            .await
            .is_err());
    }

    #[test]
    fn key_descriptors_include_expected_cdp_values() {
        let enter = key_descriptor(BrowserKey::Enter);
        assert_eq!(enter.key, "Enter");
        assert_eq!(enter.virtual_key_code, 13);
        assert_eq!(enter.text, Some("\r"));

        let escape = key_descriptor(BrowserKey::Escape);
        assert_eq!(escape.code, "Escape");
        assert_eq!(escape.text, None);
    }

    #[test]
    fn diagnostic_urls_remove_credentials_query_and_fragment() {
        assert_eq!(
            sanitize_diagnostic_url(
                "https://user:password@example.com/private/path?token=secret#fragment"
            )
            .as_deref(),
            Some("https://example.com/private/path")
        );
        assert!(sanitize_diagnostic_url("data:text/plain,secret").is_none());
    }

    #[tokio::test]
    async fn cdp_events_capture_bounded_sanitized_failures() {
        let diagnostics = Mutex::new(BrowserDiagnosticState::default());
        for index in 0..=MAX_CONSOLE_ERRORS {
            record_cdp_event(
                &diagnostics,
                &json!({
                    "method": "Runtime.consoleAPICalled",
                    "params": {
                        "type": "error",
                        "args": [{ "value": format!("console-{index}") }]
                    }
                }),
            )
            .await;
        }
        record_cdp_event(
            &diagnostics,
            &json!({
                "method": "Network.requestWillBeSent",
                "params": {
                    "requestId": "request-1",
                    "request": {
                        "url": "https://example.com/failure?token=secret",
                        "method": "POST"
                    }
                }
            }),
        )
        .await;
        record_cdp_event(
            &diagnostics,
            &json!({
                "method": "Network.responseReceived",
                "params": {
                    "requestId": "request-1",
                    "response": {
                        "url": "https://example.com/failure?token=secret",
                        "status": 503,
                        "statusText": "Unavailable"
                    }
                }
            }),
        )
        .await;

        let diagnostics = diagnostics.lock().await;
        assert_eq!(diagnostics.console_errors.len(), MAX_CONSOLE_ERRORS);
        assert_eq!(
            diagnostics.console_errors.front().unwrap().text,
            "console-1"
        );
        assert_eq!(diagnostics.failed_requests.len(), 1);
        assert_eq!(
            diagnostics.failed_requests[0],
            BrowserNetworkFailure {
                url: "https://example.com/failure".to_string(),
                method: Some("POST".to_string()),
                status: Some(503),
                error_text: Some("Unavailable".to_string()),
            }
        );
    }

    #[test]
    fn wait_conditions_reject_empty_values() {
        assert!(validate_wait_condition(&BrowserWaitCondition::Text {
            text: " ".to_string(),
            exact: false,
        })
        .is_err());
        assert!(validate_wait_condition(&BrowserWaitCondition::Url {
            url: String::new(),
            exact: true,
        })
        .is_err());
        assert!(
            validate_wait_condition(&BrowserWaitCondition::LoadingState {
                state: BrowserLoadingState::Complete,
            })
            .is_ok()
        );
    }

    #[tokio::test]
    #[ignore = "launches a visible local Chrome instance"]
    async fn visible_chrome_status_navigate_snapshot_smoke() {
        const SMOKE_OWNER: &str = "smoke-chat";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut request = [0_u8; 2048];
                    let request_size = socket.read(&mut request).await.unwrap();
                    let request = String::from_utf8_lossy(&request[..request_size]);
                    let path = request
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    if path.starts_with("/missing-resource") {
                        let body = "intentional browser smoke failure";
                        let response = format!(
                            "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        socket.write_all(response.as_bytes()).await.unwrap();
                        return;
                    }
                    let body = r#"<!doctype html>
                        <title>GitTerm browser smoke</title>
                        <style>#status { display: grid; gap: 12px; padding: 8px; color: rgb(10, 20, 30); }</style>
                        <main id="status">browser-control-ready</main>
                        <form onsubmit="event.preventDefault(); document.getElementById('status').textContent = 'submitted:' + document.getElementById('smoke-input').value">
                            <input type="hidden" name="csrf-token" value="must-not-leak">
                            <label for="smoke-input">Smoke input</label>
                            <input id="smoke-input" name="smokeInput">
                            <button type="button" aria-label="Run smoke action" onclick="document.getElementById('status').textContent = 'clicked'">Run</button>
                        </form>
                        <script>
                            console.error('gitterm-console-smoke');
                            fetch('/missing-resource?token=must-not-leak');
                            window.addEventListener('wheel', () => {
                                document.getElementById('status').textContent = 'scrolled';
                            }, { once: true });
                            setTimeout(() => { throw new Error('gitterm-uncaught-smoke'); }, 25);
                            setTimeout(() => {
                                const delayed = document.createElement('p');
                                delayed.textContent = 'delayed-ready';
                                document.body.appendChild(delayed);
                            }, 150);
                        </script>"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });

        let temp = tempdir().unwrap();
        let config_root = temp.path().join("gitterm-v6");
        let service = BrowserControlService::new(&config_root);
        let status = service
            .launch(BrowserLaunchOptions::default())
            .await
            .unwrap();
        assert_eq!(status.state, BrowserState::Running);
        assert!(status.devtools_port.is_some());

        let url = format!("http://{address}/");
        service.navigate_in(SMOKE_OWNER, None, &url).await.unwrap();
        service
            .wait_for_ready_in(SMOKE_OWNER, None, Duration::from_secs(5))
            .await
            .unwrap();
        service
            .wait_for_in(
                SMOKE_OWNER,
                None,
                &BrowserWaitCondition::Text {
                    text: "delayed-ready".to_string(),
                    exact: true,
                },
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        service
            .wait_for_in(
                SMOKE_OWNER,
                None,
                &BrowserWaitCondition::Url {
                    url: url.clone(),
                    exact: true,
                },
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        service.focus().await.unwrap();
        let target_id = service
            .status_for(SMOKE_OWNER)
            .await
            .unwrap()
            .target_id
            .unwrap();
        let snapshot = service.snapshot(SMOKE_OWNER).await.unwrap();
        assert_eq!(snapshot.url, url);
        assert_eq!(snapshot.title, "GitTerm browser smoke");
        assert!(snapshot.screenshot_png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(snapshot
            .console_errors
            .iter()
            .any(|error| error.text.contains("gitterm-console-smoke")));
        assert!(snapshot
            .console_errors
            .iter()
            .any(|error| error.text.contains("gitterm-uncaught-smoke")));
        assert!(snapshot.failed_requests.iter().any(|failure| {
            failure.url == format!("http://{address}/missing-resource")
                && failure.status == Some(503)
                && !failure.url.contains("token")
        }));
        let button = snapshot
            .interactive_elements
            .iter()
            .find(|element| element.name.as_deref() == Some("Run smoke action"))
            .unwrap();
        assert_eq!(button.role.as_deref(), Some("button"));
        assert_eq!(
            button.locator,
            BrowserLocator::role("button", "Run smoke action")
        );
        service
            .wait_for_in(
                SMOKE_OWNER,
                None,
                &BrowserWaitCondition::Locator {
                    locator: button.locator.clone(),
                },
                Duration::from_secs(1),
            )
            .await
            .unwrap();

        service
            .scroll_in(SMOKE_OWNER, None, 0.0, 400.0)
            .await
            .unwrap();
        service
            .wait_for_in(
                SMOKE_OWNER,
                None,
                &BrowserWaitCondition::Text {
                    text: "scrolled".to_string(),
                    exact: true,
                },
                Duration::from_secs(1),
            )
            .await
            .unwrap();

        let mobile = BrowserViewport::mobile(390, 844, 3.0);
        service.resize_in(SMOKE_OWNER, None, mobile).await.unwrap();
        assert_eq!(
            service.snapshot(SMOKE_OWNER).await.unwrap().viewport,
            mobile
        );

        service
            .click_in(SMOKE_OWNER, None, &button.locator)
            .await
            .unwrap();
        assert!(service
            .snapshot(SMOKE_OWNER)
            .await
            .unwrap()
            .visible_text
            .contains("clicked"));

        let input = BrowserLocator::role("textbox", "Smoke input");
        service
            .type_text_in(SMOKE_OWNER, None, &input, "typed value")
            .await
            .unwrap();
        let typed_snapshot = service.snapshot(SMOKE_OWNER).await.unwrap();
        assert!(typed_snapshot
            .interactive_elements
            .iter()
            .any(|element| element.text == "typed value"));

        service
            .press_in(SMOKE_OWNER, None, BrowserKey::Enter)
            .await
            .unwrap();
        assert!(service
            .snapshot(SMOKE_OWNER)
            .await
            .unwrap()
            .visible_text
            .contains("submitted:typed value"));

        service.reload_in(SMOKE_OWNER, None, false).await.unwrap();
        assert_eq!(
            service
                .status_for(SMOKE_OWNER)
                .await
                .unwrap()
                .target_id
                .as_deref(),
            Some(target_id.as_str())
        );
        assert!(service
            .snapshot(SMOKE_OWNER)
            .await
            .unwrap()
            .visible_text
            .contains("browser-control-ready"));

        let primary_capture = service
            .capture(
                SMOKE_OWNER,
                Some(DEFAULT_BROWSER_TARGET_NAME),
                "smoke-route",
                BrowserCaptureMode::FullPage,
            )
            .await
            .unwrap();
        assert_eq!(primary_capture.target, DEFAULT_BROWSER_TARGET_NAME);
        assert_eq!(primary_capture.capture_mode, BrowserCaptureMode::FullPage);

        let outline = service
            .dom_outline_in(SMOKE_OWNER, Some(DEFAULT_BROWSER_TARGET_NAME))
            .await
            .unwrap();
        assert_eq!(outline.target, DEFAULT_BROWSER_TARGET_NAME);
        assert!(!outline.document_id.is_empty());
        assert!(outline.nodes.len() <= MAX_DOM_OUTLINE_NODES);
        let status_node = outline
            .nodes
            .iter()
            .find(|node| node.id.as_deref() == Some("status"))
            .unwrap();
        assert_eq!(status_node.tag, "main");
        assert_eq!(status_node.role.as_deref(), Some("main"));
        let status_ref = status_node.node_ref.clone();
        let details = service
            .node_details_in(
                SMOKE_OWNER,
                Some(DEFAULT_BROWSER_TARGET_NAME),
                &BrowserNodeSelector::NodeRef {
                    node_ref: status_ref.clone(),
                },
            )
            .await
            .unwrap();
        assert_eq!(details.node_ref, status_ref);
        assert!(details.outer_html.contains("id=\"status\""));
        assert!(details
            .styles
            .iter()
            .any(|property| property.name == "display" && property.value == "grid"));
        assert!(details
            .styles
            .iter()
            .any(|property| property.name == "gap" && property.value == "12px"));
        let button_details = service
            .node_details_in(
                SMOKE_OWNER,
                Some(DEFAULT_BROWSER_TARGET_NAME),
                &BrowserNodeSelector::Locator {
                    locator: BrowserLocator::role("button", "Run smoke action"),
                },
            )
            .await
            .unwrap();
        assert_eq!(button_details.tag, "button");
        assert_eq!(button_details.name.as_deref(), Some("Run smoke action"));
        let form_details = service
            .node_details_in(
                SMOKE_OWNER,
                Some(DEFAULT_BROWSER_TARGET_NAME),
                &BrowserNodeSelector::Locator {
                    locator: BrowserLocator::css("form"),
                },
            )
            .await
            .unwrap();
        assert!(form_details.outer_html.contains("[redacted]"));
        assert!(!form_details.outer_html.contains("must-not-leak"));
        service
            .reload_in(SMOKE_OWNER, Some(DEFAULT_BROWSER_TARGET_NAME), false)
            .await
            .unwrap();
        let stale_error = service
            .node_details_in(
                SMOKE_OWNER,
                Some(DEFAULT_BROWSER_TARGET_NAME),
                &BrowserNodeSelector::NodeRef {
                    node_ref: status_ref,
                },
            )
            .await
            .unwrap_err();
        assert!(stale_error.to_string().contains("stale"));

        service
            .open_target(SMOKE_OWNER, "implementation", &url)
            .await
            .unwrap();
        service
            .wait_for_ready_in(SMOKE_OWNER, Some("implementation"), Duration::from_secs(5))
            .await
            .unwrap();
        service
            .resize_in(SMOKE_OWNER, Some("implementation"), mobile)
            .await
            .unwrap();
        service
            .capture(
                SMOKE_OWNER,
                Some("implementation"),
                "smoke-route",
                BrowserCaptureMode::FullPage,
            )
            .await
            .unwrap();
        let targets = service.targets(SMOKE_OWNER).await.unwrap();
        assert_eq!(targets.len(), 2);
        assert!(targets.iter().any(|target| target.name == "primary"));
        assert!(targets
            .iter()
            .any(|target| target.name == "implementation" && target.active));

        let telemetry = service.telemetry().await;
        let evidence = telemetry.latest_evidence.as_ref().unwrap();
        assert_eq!(evidence.title, "GitTerm browser smoke");
        assert_eq!(evidence.display_url.as_deref(), Some(url.as_str()));
        assert_eq!(evidence.viewport, mobile);
        assert!(evidence.screenshot_png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let paired = telemetry
            .evidence
            .iter()
            .filter(|capture| capture.label == "smoke-route")
            .collect::<Vec<_>>();
        assert_eq!(paired.len(), 2);
        assert_ne!(paired[0].target, paired[1].target);

        service
            .close_target(SMOKE_OWNER, "implementation")
            .await
            .unwrap();
        service
            .focus_target(SMOKE_OWNER, DEFAULT_BROWSER_TARGET_NAME)
            .await
            .unwrap();

        let attached_service = BrowserControlService::new(&config_root);
        assert_eq!(
            attached_service
                .status_for(SMOKE_OWNER)
                .await
                .unwrap()
                .state,
            BrowserState::Running
        );
        attached_service.focus().await.unwrap();
        attached_service.disconnect().await.unwrap();
        assert_eq!(
            attached_service
                .status_for(SMOKE_OWNER)
                .await
                .unwrap()
                .state,
            BrowserState::Stopped
        );
        drop(service);
        server.abort();
    }
}
