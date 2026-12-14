//! Local desktop identity (TRU-150, device identity part 1): the agent's
//! installation binding and its enrolled desktop devices.
//!
//! - `installation.json` holds a random installation ID. A non-syncing OS
//!   item (the macOS Keychain) binds that ID to this root's volume and
//!   directory, so a copied or restored root fails verification and desktop
//!   admission stays off until the local owner initializes a fresh binding.
//!   Phone pairings never depend on it.
//! - `desktop-devices.json` (0600, versioned, written atomically) holds each
//!   device's verifier and generation, quarantined recovery metadata and
//!   bounded retry receipts. No view records live here, and verifiers never
//!   leave this module: not in logs, snapshots or responses.
//!
//! Verification is lazy: it runs after the first connection that proves the
//! owner token, so an agent that only serves older clients, or a caller that
//! fails the proof, never touches the Keychain or creates these files.
//!
//! Every method blocks; async callers use `spawn_blocking`. Device-store
//! writes happen under the state lock, which serializes durable changes with
//! admission. The installation check and setup run under a separate check
//! lock, never holding the state lock across Keychain I/O.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gitterm_core::remote::local_owner::{
    constant_time_eq, parse_device_proof, DEVICE_SECRET_BYTES,
};
use serde::{Deserialize, Serialize};
use tonic::Status;

use super::protocol::v6::{DeviceReceipt, DeviceStatus, RecoverableDevice};

const INSTALLATION_FILE: &str = "installation.json";
const DEVICES_FILE: &str = "desktop-devices.json";
const STORE_VERSION: u32 = 1;
const VERIFIER_LABEL: &[u8] = b"gitterm desktop device verifier v1\0";
/// The only device class part 1 enrolls; the agent assigns it.
const LOCAL_DESKTOP: &str = "local_desktop";
const MAX_ACTIVE_DEVICES: usize = 32;
const MAX_QUARANTINED: usize = 64;
/// Revoked records kept (newest first) so receipts can still say "revoked".
const MAX_REVOKED: usize = 64;
/// While the OS store fails, re-check (and log) at most this often.
const UNAVAILABLE_RETRY: Duration = Duration::from_secs(10);
/// A failed durable revoke is retried in the background from this delay,
/// doubling up to `REVOKE_RETRY_MAX`, until it is saved.
const REVOKE_RETRY_FIRST: Duration = Duration::from_secs(1);
const REVOKE_RETRY_MAX: Duration = Duration::from_secs(60);
const MAX_RECEIPTS: usize = 256;
const MAX_REQUEST_ID: usize = 128;
const MAX_LABEL: usize = 64;

type Extra = serde_json::Map<String, serde_json::Value>;

/// The non-syncing OS store that binds an installation ID to its root.
/// `read` errors are transient (admission waits and retries); `Ok(None)`
/// means no binding exists.
pub trait OsBinding: Send + Sync {
    fn read(&self, installation_id: &str) -> Result<Option<Vec<u8>>, String>;
    fn write(&self, installation_id: &str, value: &[u8]) -> Result<(), String>;
}

/// The login Keychain, as a generic password per installation.
#[cfg(target_os = "macos")]
pub struct KeychainBinding;

#[cfg(target_os = "macos")]
const KEYCHAIN_SERVICE: &str = "GitTerm V6 agent installation";

#[cfg(target_os = "macos")]
impl OsBinding for KeychainBinding {
    fn read(&self, installation_id: &str) -> Result<Option<Vec<u8>>, String> {
        const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
        match security_framework::passwords::get_generic_password(KEYCHAIN_SERVICE, installation_id)
        {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
            Err(error) => Err(format!("read the installation's Keychain binding: {error}")),
        }
    }

    fn write(&self, installation_id: &str, value: &[u8]) -> Result<(), String> {
        security_framework::passwords::set_generic_password(
            KEYCHAIN_SERVICE,
            installation_id,
            value,
        )
        .map_err(|error| format!("save the installation's Keychain binding: {error}"))
    }
}

/// The platform's OS binding; `None` where desktop identity is not offered.
pub fn platform_binding() -> Option<Arc<dyn OsBinding>> {
    #[cfg(target_os = "macos")]
    {
        Some(Arc::new(KeychainBinding))
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// The root's persistent volume UUID and directory identity. A second
/// directory on the same host, or any directory elsewhere, differs.
#[cfg(target_os = "macos")]
fn root_identity(root: &Path) -> Result<String, String> {
    use std::os::macos::fs::MetadataExt;
    use std::os::unix::ffi::OsStrExt;
    let canonical = std::fs::canonicalize(root)
        .map_err(|e| format!("resolve agent root {}: {e}", root.display()))?;
    let meta = std::fs::metadata(&canonical)
        .map_err(|e| format!("stat agent root {}: {e}", canonical.display()))?;
    let path = std::ffi::CString::new(canonical.as_os_str().as_bytes())
        .map_err(|_| "agent root path contains NUL".to_string())?;
    // SAFETY: statfs fills a caller-owned struct for a NUL-terminated path.
    let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(path.as_ptr(), &mut fs) } != 0 {
        return Err(format!(
            "statfs agent root: {}",
            std::io::Error::last_os_error()
        ));
    }
    let mut request = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: 0,
        volattr: libc::ATTR_VOL_INFO | libc::ATTR_VOL_UUID,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    #[repr(C, packed(4))]
    struct VolumeUuid {
        length: u32,
        uuid: [u8; 16],
    }
    let mut reply = VolumeUuid {
        length: 0,
        uuid: [0; 16],
    };
    // SAFETY: volume attributes are read at the mount point statfs named,
    // into a buffer sized for the one attribute requested.
    let status = unsafe {
        libc::getattrlist(
            fs.f_mntonname.as_ptr(),
            (&mut request as *mut libc::attrlist).cast(),
            (&mut reply as *mut VolumeUuid).cast(),
            std::mem::size_of::<VolumeUuid>(),
            0,
        )
    };
    if status != 0 {
        return Err(format!(
            "read the agent root's volume UUID: {}",
            std::io::Error::last_os_error()
        ));
    }
    let uuid = reply.uuid;
    // Not st_dev: the device number can change across a reboot or an OS
    // update, which would quarantine every device.
    Ok(format!(
        "volume={};dir={}:{}",
        hex(&uuid),
        meta.st_ino(),
        meta.st_birthtime()
    ))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn root_identity(root: &Path) -> Result<String, String> {
    use std::os::unix::fs::MetadataExt;
    let canonical = std::fs::canonicalize(root)
        .map_err(|e| format!("resolve agent root {}: {e}", root.display()))?;
    let meta = std::fs::metadata(&canonical)
        .map_err(|e| format!("stat agent root {}: {e}", canonical.display()))?;
    Ok(format!("dir={}", meta.ino()))
}

#[cfg(not(unix))]
fn root_identity(_root: &Path) -> Result<String, String> {
    Err("desktop identity needs a Unix agent root".into())
}

/// Bindings written before round 2 also carried the device number
/// (`dir=<dev>:<ino>:<birth>`); it is ignored on read so they still verify.
fn without_device_number(root: &str) -> String {
    if let Some((volume, dir)) = root.split_once(";dir=") {
        let parts: Vec<&str> = dir.split(':').collect();
        if let [_device, inode, birth] = parts.as_slice() {
            return format!("{volume};dir={inode}:{birth}");
        }
    }
    root.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstallationFile {
    version: u32,
    installation_id: String,
    created_unix_secs: u64,
    #[serde(flatten, default)]
    extra: Extra,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct BindingValue {
    version: u32,
    installation_id: String,
    root: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct DevicesFile {
    version: u32,
    #[serde(default)]
    installation_id: String,
    #[serde(default)]
    devices: Vec<DeviceRecord>,
    #[serde(default)]
    quarantined: Vec<QuarantinedDevice>,
    #[serde(default)]
    receipts: Vec<Receipt>,
    #[serde(flatten, default)]
    extra: Extra,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DeviceRecord {
    id: String,
    kind: String,
    label: String,
    generation: u64,
    /// Hex SHA-256 of `VERIFIER_LABEL || secret`.
    verifier: String,
    created_unix_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    revoked_unix_secs: Option<u64>,
    #[serde(flatten, default)]
    extra: Extra,
}

impl DeviceRecord {
    fn active(&self) -> bool {
        self.revoked_unix_secs.is_none()
    }
}

/// A device copied from an unverified root: metadata only, its verifier
/// dropped, rebindable once to a fresh ID.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct QuarantinedDevice {
    id: String,
    kind: String,
    label: String,
    created_unix_secs: u64,
    source_installation: String,
    quarantined_unix_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovered_as: Option<String>,
    #[serde(flatten, default)]
    extra: Extra,
}

/// A committed answer, bound to installation, operation, actor, request ID
/// and input identity (the verifier of the secret the request carried).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Receipt {
    operation: String,
    actor: String,
    request_id: String,
    input: String,
    device_id: String,
    generation: u64,
    installation_id: String,
    unix_secs: u64,
}

impl Receipt {
    fn reply(&self) -> DeviceReceipt {
        DeviceReceipt {
            device_id: self.device_id.clone(),
            generation: self.generation,
            installation_id: self.installation_id.clone(),
            request_id: self.request_id.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Installation {
    Unchecked,
    Verified(String),
    /// Missing or mismatched binding; needs `initialize`.
    SetupRequired(String),
    /// A transient OS-store or file error; re-checked once `retry_at` passes.
    Unavailable {
        error: String,
        retry_at: Instant,
    },
}

/// What the Handshake and the proof may say about this installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallationStatus {
    Verified(String),
    SetupRequired,
    Unavailable,
}

/// A device's credential state, for its open streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceSignal {
    pub generation: u64,
    pub revoked: bool,
}

/// Evidence that the caller proved the local owner token on this
/// connection. Only the local-owner listener's connection info makes one.
pub struct OwnerProof(());

impl OwnerProof {
    pub(super) fn from_local_owner_connection() -> Self {
        Self(())
    }
}

/// A verified device for one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceContext {
    pub device_id: String,
    pub generation: u64,
}

struct State {
    installation: Installation,
    file: DevicesFile,
    /// Revocations in force in this run whose save failed.
    durable_pending: HashSet<String>,
    /// A background thread is retrying the `durable_pending` save.
    revoke_retrying: bool,
    watchers: HashMap<String, tokio::sync::watch::Sender<DeviceSignal>>,
}

pub struct DesktopIdentity {
    root: PathBuf,
    os: Arc<dyn OsBinding>,
    /// Serializes installation checks and setup; held across Keychain I/O
    /// instead of `state`.
    check: Mutex<()>,
    state: Mutex<State>,
    unavailable_retry: Duration,
    revoke_retry: Duration,
    this: Weak<DesktopIdentity>,
    #[cfg(test)]
    fail_writes: std::sync::atomic::AtomicBool,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex32(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

fn verifier(secret: &[u8]) -> [u8; 32] {
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    context.update(VERIFIER_LABEL);
    context.update(secret);
    let mut out = [0u8; 32];
    out.copy_from_slice(context.finish().as_ref());
    out
}

fn matches(record: &DeviceRecord, verifier: &[u8; 32]) -> bool {
    unhex32(&record.verifier).is_some_and(|stored| constant_time_eq(&stored, verifier))
}

#[allow(clippy::result_large_err)]
fn secret(bytes: &[u8]) -> Result<[u8; 32], Status> {
    if bytes.len() != DEVICE_SECRET_BYTES {
        return Err(Status::invalid_argument(
            "a device secret is exactly 32 random bytes",
        ));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(bytes);
    Ok(out)
}

#[allow(clippy::result_large_err)]
fn request_id(value: &str) -> Result<&str, Status> {
    if value.is_empty() || value.len() > MAX_REQUEST_ID {
        return Err(Status::invalid_argument(
            "request_id must be 1-128 bytes, reused only for retries",
        ));
    }
    Ok(value)
}

#[allow(clippy::result_large_err)]
fn label(value: &str) -> Result<String, Status> {
    let value = value.trim();
    if value.chars().count() > MAX_LABEL || value.chars().any(char::is_control) {
        return Err(Status::invalid_argument(
            "label must be at most 64 printable characters",
        ));
    }
    Ok(value.to_string())
}

fn denied() -> Status {
    Status::unauthenticated("device credential is missing, revoked or invalid")
}

pub(super) fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(|e| format!("write {}: {e}", path.display()))
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| format!("parse {}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("read {}: {e}", path.display())),
    }
}

impl DesktopIdentity {
    pub fn new(root: &Path, os: Arc<dyn OsBinding>) -> Arc<Self> {
        Self::with_retries(root, os, UNAVAILABLE_RETRY, REVOKE_RETRY_FIRST)
    }

    fn with_retries(
        root: &Path,
        os: Arc<dyn OsBinding>,
        unavailable_retry: Duration,
        revoke_retry: Duration,
    ) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            root: root.to_path_buf(),
            os,
            check: Mutex::new(()),
            state: Mutex::new(State {
                installation: Installation::Unchecked,
                file: DevicesFile::default(),
                durable_pending: HashSet::new(),
                revoke_retrying: false,
                watchers: HashMap::new(),
            }),
            unavailable_retry,
            revoke_retry,
            this: this.clone(),
            #[cfg(test)]
            fail_writes: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("desktop identity poisoned")
    }

    fn lock_check(&self) -> MutexGuard<'_, ()> {
        self.check.lock().expect("desktop identity check poisoned")
    }

    /// The installation's status, verifying the binding first when it is
    /// unchecked, or unavailable and due for a retry. Only callers on a
    /// connection that proved the owner token reach this.
    pub fn status(&self) -> InstallationStatus {
        self.refresh();
        match &self.lock().installation {
            Installation::Verified(id) => InstallationStatus::Verified(id.clone()),
            Installation::SetupRequired(_) => InstallationStatus::SetupRequired,
            _ => InstallationStatus::Unavailable,
        }
    }

    fn refresh(&self) {
        let check = self.lock_check();
        self.refresh_held(&check);
    }

    /// The check itself, with the check lock held by the caller. The OS
    /// store and files are read with the state lock released.
    fn refresh_held(&self, _check: &MutexGuard<'_, ()>) {
        let due = match &self.lock().installation {
            Installation::Unchecked => true,
            Installation::Unavailable { retry_at, .. } => Instant::now() >= *retry_at,
            Installation::Verified(_) | Installation::SetupRequired(_) => false,
        };
        if !due {
            return;
        }
        let outcome = self.check();
        let mut state = self.lock();
        match outcome {
            Ok((installation, file)) => {
                if let Installation::SetupRequired(reason) = &installation {
                    eprintln!("[agent] desktop admission is off until local setup: {reason}");
                }
                if let Some(file) = file {
                    state.file = file;
                }
                state.installation = installation;
            }
            Err(error) => {
                // Log a new error once, not every retry.
                let repeated = matches!(
                    &state.installation,
                    Installation::Unavailable { error: last, .. } if *last == error
                );
                if !repeated {
                    eprintln!(
                        "[agent] desktop identity unavailable (retried at most every {}s): {error}",
                        self.unavailable_retry.as_secs()
                    );
                }
                state.installation = Installation::Unavailable {
                    error,
                    retry_at: Instant::now() + self.unavailable_retry,
                };
            }
        }
    }

    /// Verify (or, on a fresh root, create) the binding and load the device
    /// store. Runs under the check lock only.
    fn check(&self) -> Result<(Installation, Option<DevicesFile>), String> {
        let identity = root_identity(&self.root)?;
        let path = self.root.join(INSTALLATION_FILE);
        let Some(file) = read_json::<InstallationFile>(&path)? else {
            // First use of this root: create the identity and its binding.
            let id = uuid::Uuid::new_v4().to_string();
            self.bind(&id, &identity)?;
            let devices = self.load_devices(&id)?;
            return Ok((Installation::Verified(id), Some(devices)));
        };
        if file.version > STORE_VERSION {
            return Err(format!(
                "{} was written by a newer agent (version {})",
                path.display(),
                file.version
            ));
        }
        let expected = BindingValue {
            version: STORE_VERSION,
            installation_id: file.installation_id.clone(),
            root: identity,
        };
        let Some(bytes) = self.os.read(&file.installation_id)? else {
            return Ok((
                Installation::SetupRequired(
                    "this root has no OS binding (copied or restored)".into(),
                ),
                None,
            ));
        };
        let bound = serde_json::from_slice::<BindingValue>(&bytes)
            .ok()
            .map(|bound| BindingValue {
                root: without_device_number(&bound.root),
                ..bound
            });
        if bound.as_ref() != Some(&expected) {
            return Ok((
                Installation::SetupRequired("the OS binding belongs to another directory".into()),
                None,
            ));
        }
        let devices = self.load_devices(&file.installation_id)?;
        Ok((Installation::Verified(file.installation_id), Some(devices)))
    }

    /// Write the OS binding, then `installation.json`.
    fn bind(&self, id: &str, identity: &str) -> Result<(), String> {
        self.write_binding(id, identity)?;
        self.write_installation(id)
    }

    fn write_binding(&self, id: &str, identity: &str) -> Result<(), String> {
        let value = serde_json::to_vec(&BindingValue {
            version: STORE_VERSION,
            installation_id: id.into(),
            root: identity.into(),
        })
        .map_err(|e| e.to_string())?;
        self.os.write(id, &value)
    }

    fn write_installation(&self, id: &str) -> Result<(), String> {
        let file = InstallationFile {
            version: STORE_VERSION,
            installation_id: id.into(),
            created_unix_secs: now_secs(),
            extra: Extra::new(),
        };
        write_private(
            &self.root.join(INSTALLATION_FILE),
            &serde_json::to_vec_pretty(&file).map_err(|e| e.to_string())?,
        )
    }

    /// Load the device store for `installation`, quarantining devices that
    /// belong to any other installation.
    fn load_devices(&self, installation: &str) -> Result<DevicesFile, String> {
        let path = self.root.join(DEVICES_FILE);
        let mut file = read_json::<DevicesFile>(&path)?.unwrap_or_default();
        if file.version > STORE_VERSION {
            return Err(format!(
                "{} was written by a newer agent (version {})",
                path.display(),
                file.version
            ));
        }
        let quarantine = file.installation_id != installation;
        if quarantine {
            quarantine_devices(&mut file, installation);
            let mut next = file.clone();
            next.version = STORE_VERSION;
            self.write(&next)?;
            file = next;
        }
        file.version = STORE_VERSION;
        Ok(file)
    }

    fn write(&self, file: &DevicesFile) -> Result<(), String> {
        #[cfg(test)]
        if self.fail_writes.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("injected device store failure".into());
        }
        let bytes =
            serde_json::to_vec_pretty(file).map_err(|e| format!("encode desktop devices: {e}"))?;
        write_private(&self.root.join(DEVICES_FILE), &bytes)
    }

    /// Save `next` and adopt it, or leave the live state unchanged.
    #[allow(clippy::result_large_err)]
    fn commit(&self, state: &mut State, mut next: DevicesFile) -> Result<(), Status> {
        prune_revoked(&mut next);
        self.write(&next)
            .map_err(|e| Status::unavailable(format!("save desktop devices: {e}")))?;
        state.file = next;
        state.durable_pending.clear();
        Ok(())
    }

    /// The state, after a due installation check.
    fn checked(&self) -> MutexGuard<'_, State> {
        self.refresh();
        self.lock()
    }

    #[allow(clippy::result_large_err)]
    fn verified(&self, state: &State) -> Result<String, Status> {
        match &state.installation {
            Installation::Verified(id) => Ok(id.clone()),
            Installation::SetupRequired(reason) => Err(Status::failed_precondition(format!(
                "desktop admission is off: {reason}; the local owner must set up this installation"
            ))),
            Installation::Unavailable { .. } | Installation::Unchecked => Err(Status::unavailable(
                "desktop admission is unavailable until the OS credential store answers",
            )),
        }
    }

    fn signal(state: &State, id: &str) {
        if let Some(tx) = state.watchers.get(id) {
            let signal = state
                .file
                .devices
                .iter()
                .find(|d| d.id == id)
                .map(|d| DeviceSignal {
                    generation: d.generation,
                    revoked: !d.active(),
                })
                .unwrap_or(DeviceSignal {
                    generation: 0,
                    revoked: true,
                });
            tx.send_replace(signal);
        }
    }

    fn push_receipt(file: &mut DevicesFile, receipt: Receipt) {
        file.receipts.push(receipt);
        let excess = file.receipts.len().saturating_sub(MAX_RECEIPTS);
        file.receipts.drain(..excess);
    }

    /// The device a proof names, checked against its current verifier.
    #[allow(clippy::result_large_err)]
    fn authenticate_locked(
        &self,
        state: &State,
        proof: Option<&str>,
    ) -> Result<DeviceContext, Status> {
        self.verified(state)?;
        let (id, secret) = proof.and_then(parse_device_proof).ok_or_else(denied)?;
        let presented = verifier(&secret);
        let record = state
            .file
            .devices
            .iter()
            .find(|d| d.id == id && d.kind == LOCAL_DESKTOP)
            .ok_or_else(denied)?;
        if !matches(record, &presented) || !record.active() {
            return Err(denied());
        }
        Ok(DeviceContext {
            device_id: record.id.clone(),
            generation: record.generation,
        })
    }

    #[allow(clippy::result_large_err)]
    pub fn authenticate(&self, proof: Option<&str>) -> Result<DeviceContext, Status> {
        let state = self.checked();
        self.authenticate_locked(&state, proof)
    }

    /// Mint a desktop device. The owner proof comes from the connection.
    #[allow(clippy::result_large_err)]
    pub fn enroll(
        &self,
        _owner: &OwnerProof,
        request: &str,
        secret_bytes: &[u8],
        label_text: &str,
    ) -> Result<DeviceReceipt, Status> {
        let request = request_id(request)?;
        let secret = secret(secret_bytes)?;
        let label = label(label_text)?;
        let input = verifier(&secret);
        let mut state = self.checked();
        let installation = self.verified(&state)?;
        if let Some(receipt) = state.file.receipts.iter().find(|r| {
            r.operation == "enroll" && r.actor == "local_owner" && r.request_id == request
        }) {
            if !unhex32(&receipt.input).is_some_and(|stored| constant_time_eq(&stored, &input)) {
                return Err(Status::already_exists(
                    "request_id was already used for a different enrollment",
                ));
            }
            // Recheck revocation, and that a rotation or rebind has not
            // replaced this secret, before returning any receipt.
            let device = state
                .file
                .devices
                .iter()
                .find(|d| d.id == receipt.device_id);
            if !device.is_some_and(|d| d.active() && matches(d, &input)) {
                return Err(Status::permission_denied(
                    "that enrollment was revoked or superseded",
                ));
            }
            return Ok(receipt.reply());
        }
        if state.file.devices.iter().any(|d| matches(d, &input)) {
            return Err(Status::already_exists(
                "that secret is already enrolled; send a fresh secret",
            ));
        }
        if state.file.devices.iter().filter(|d| d.active()).count() >= MAX_ACTIVE_DEVICES {
            return Err(Status::resource_exhausted(
                "too many enrolled desktop devices; revoke one first",
            ));
        }
        let now = now_secs();
        let record = DeviceRecord {
            id: uuid::Uuid::new_v4().to_string(),
            kind: LOCAL_DESKTOP.into(),
            label,
            generation: 1,
            verifier: hex(&input),
            created_unix_secs: now,
            revoked_unix_secs: None,
            extra: Extra::new(),
        };
        let receipt = Receipt {
            operation: "enroll".into(),
            actor: "local_owner".into(),
            request_id: request.into(),
            input: hex(&input),
            device_id: record.id.clone(),
            generation: 1,
            installation_id: installation,
            unix_secs: now,
        };
        let mut next = state.file.clone();
        next.devices.push(record);
        Self::push_receipt(&mut next, receipt.clone());
        self.commit(&mut state, next)?;
        Ok(receipt.reply())
    }

    /// Replace the presenting device's secret. A retry after a lost reply
    /// presents the new secret and the same request.
    #[allow(clippy::result_large_err)]
    pub fn rotate(
        &self,
        proof: Option<&str>,
        request: &str,
        new_secret: &[u8],
    ) -> Result<DeviceReceipt, Status> {
        let request = request_id(request)?;
        let replacement = verifier(&secret(new_secret)?);
        let mut state = self.checked();
        let device = self.authenticate_locked(&state, proof)?;
        let installation = self.verified(&state)?;
        let actor = format!("device:{}", device.device_id);
        if let Some(receipt) = state
            .file
            .receipts
            .iter()
            .find(|r| r.operation == "rotate" && r.actor == actor && r.request_id == request)
        {
            // Only the new credential retrieves the committed receipt.
            let current = state.file.devices.iter().find(|d| d.id == device.device_id);
            let same = unhex32(&receipt.input)
                .is_some_and(|stored| constant_time_eq(&stored, &replacement));
            if same
                && current.is_some_and(|d| matches(d, &replacement))
                && receipt.generation == device.generation
            {
                return Ok(receipt.reply());
            }
            return Err(Status::already_exists(
                "request_id was already used for a different rotation",
            ));
        }
        if state.file.devices.iter().any(|d| matches(d, &replacement)) {
            return Err(Status::already_exists(
                "the replacement secret is already in use",
            ));
        }
        let mut next = state.file.clone();
        let record = next
            .devices
            .iter_mut()
            .find(|d| d.id == device.device_id)
            .expect("authenticated device exists");
        record.generation += 1;
        record.verifier = hex(&replacement);
        let receipt = Receipt {
            operation: "rotate".into(),
            actor,
            request_id: request.into(),
            input: hex(&replacement),
            device_id: record.id.clone(),
            generation: record.generation,
            installation_id: installation,
            unix_secs: now_secs(),
        };
        Self::push_receipt(&mut next, receipt.clone());
        self.commit(&mut state, next)?;
        Self::signal(&state, &device.device_id);
        Ok(receipt.reply())
    }

    /// Revoke a device's view enrollment. Denial takes effect in this run
    /// before the save. A failed save is retried in the background until it
    /// succeeds, and by calling again: from any active device, or from the
    /// revoked device itself while its revocation is unsaved.
    #[allow(clippy::result_large_err)]
    pub fn revoke(
        &self,
        _owner: &OwnerProof,
        proof: Option<&str>,
        device_id: &str,
    ) -> Result<bool, Status> {
        let mut state = self.checked();
        if let Err(refusal) = self.authenticate_locked(&state, proof) {
            if !Self::retrying_own_revocation(&state, proof, device_id) {
                return Err(refusal);
            }
        }
        let Some(index) = state.file.devices.iter().position(|d| d.id == device_id) else {
            return Err(Status::not_found("no such desktop device"));
        };
        let newly = state.file.devices[index].active();
        if !newly && !state.durable_pending.contains(device_id) {
            return Ok(false);
        }
        if newly {
            state.file.devices[index].revoked_unix_secs = Some(now_secs());
            state.durable_pending.insert(device_id.to_string());
            Self::signal(&state, device_id);
            prune_revoked(&mut state.file);
        }
        let snapshot = state.file.clone();
        match self.write(&snapshot) {
            Ok(()) => {
                state.durable_pending.clear();
                Ok(true)
            }
            Err(error) => {
                self.retry_revocations(&mut state);
                Err(Status::unavailable(format!(
                    "the device is denied now, but saving its revocation failed ({error}); the agent keeps retrying, or revoke it again"
                )))
            }
        }
    }

    /// The revoked target's own proof, for retrying its unsaved revocation.
    fn retrying_own_revocation(state: &State, proof: Option<&str>, device_id: &str) -> bool {
        let Some((id, secret)) = proof.and_then(parse_device_proof) else {
            return false;
        };
        let presented = verifier(&secret);
        id == device_id
            && state.durable_pending.contains(device_id)
            && state
                .file
                .devices
                .iter()
                .any(|d| d.id == id && d.kind == LOCAL_DESKTOP && matches(d, &presented))
    }

    /// Start the background save of `durable_pending`, once.
    fn retry_revocations(&self, state: &mut State) {
        if state.revoke_retrying {
            return;
        }
        let this = self.this.clone();
        let first = self.revoke_retry;
        let spawned = std::thread::Builder::new()
            .name("desktop-revoke-retry".into())
            .spawn(move || {
                let mut delay = first;
                let mut logged = false;
                loop {
                    std::thread::sleep(delay);
                    let Some(identity) = this.upgrade() else {
                        return;
                    };
                    let mut state = identity.lock();
                    if state.durable_pending.is_empty() {
                        state.revoke_retrying = false;
                        return;
                    }
                    let snapshot = state.file.clone();
                    match identity.write(&snapshot) {
                        Ok(()) => {
                            state.durable_pending.clear();
                            state.revoke_retrying = false;
                            eprintln!("[agent] saved the pending desktop device revocation");
                            return;
                        }
                        Err(error) if !logged => {
                            logged = true;
                            eprintln!(
                                "[agent] saving a desktop device revocation still fails ({error}); retrying"
                            );
                        }
                        Err(_) => {}
                    }
                    delay = (delay * 2).min(REVOKE_RETRY_MAX);
                }
            });
        match spawned {
            Ok(_) => state.revoke_retrying = true,
            Err(error) => {
                eprintln!("[agent] cannot start the desktop revocation retry: {error}");
            }
        }
    }

    /// Devices an owner may rebind: active devices of this installation and
    /// unrecovered quarantined ones. Safe metadata only.
    #[allow(clippy::result_large_err)]
    pub fn list_recoverable(&self, _owner: &OwnerProof) -> Result<Vec<RecoverableDevice>, Status> {
        let state = self.checked();
        self.verified(&state)?;
        let active = state
            .file
            .devices
            .iter()
            .filter(|d| d.active())
            .map(|d| RecoverableDevice {
                device_id: d.id.clone(),
                label: d.label.clone(),
                generation: d.generation,
                created_unix_secs: d.created_unix_secs,
                state: "active".into(),
            });
        let quarantined = state
            .file
            .quarantined
            .iter()
            .filter(|q| q.recovered_as.is_none())
            .map(|q| RecoverableDevice {
                device_id: q.id.clone(),
                label: q.label.clone(),
                generation: 0,
                created_unix_secs: q.created_unix_secs,
                state: "quarantined".into(),
            });
        Ok(active.chain(quarantined).collect())
    }

    /// Bind a recoverable device to a fresh credential. An active device
    /// keeps its ID; a quarantined one moves to a fresh ID, once.
    #[allow(clippy::result_large_err)]
    pub fn rebind(
        &self,
        _owner: &OwnerProof,
        request: &str,
        device_id: &str,
        generation: u64,
        new_secret: &[u8],
        label_text: &str,
    ) -> Result<DeviceReceipt, Status> {
        let request = request_id(request)?;
        let replacement = verifier(&secret(new_secret)?);
        let label = label(label_text)?;
        let mut state = self.checked();
        let installation = self.verified(&state)?;
        if let Some(receipt) = state.file.receipts.iter().find(|r| {
            r.operation == "rebind" && r.actor == "local_owner" && r.request_id == request
        }) {
            let same = unhex32(&receipt.input)
                .is_some_and(|stored| constant_time_eq(&stored, &replacement));
            if !same {
                return Err(Status::already_exists(
                    "request_id was already used for a different rebind",
                ));
            }
            let device = state
                .file
                .devices
                .iter()
                .find(|d| d.id == receipt.device_id);
            if !device.is_some_and(|d| d.active() && matches(d, &replacement)) {
                return Err(Status::permission_denied(
                    "that rebind was revoked or superseded",
                ));
            }
            return Ok(receipt.reply());
        }
        if state.file.devices.iter().any(|d| matches(d, &replacement)) {
            return Err(Status::already_exists(
                "the replacement secret is already in use",
            ));
        }
        let mut next = state.file.clone();
        let now = now_secs();
        let (target, new_generation) = if let Some(record) =
            next.devices.iter_mut().find(|d| d.id == device_id)
        {
            if !record.active() {
                return Err(Status::failed_precondition(
                    "a revoked device cannot be rebound; enroll a fresh one",
                ));
            }
            if record.kind != LOCAL_DESKTOP {
                return Err(not_rebindable());
            }
            if record.generation != generation {
                return Err(Status::aborted(
                    "another recovery already rebound this device",
                ));
            }
            record.generation += 1;
            record.verifier = hex(&replacement);
            if !label.is_empty() {
                record.label = label.clone();
            }
            (record.id.clone(), record.generation)
        } else if let Some(quarantined) = next.quarantined.iter_mut().find(|q| q.id == device_id) {
            if quarantined.recovered_as.is_some() || generation != 0 {
                return Err(Status::aborted(
                    "another recovery already claimed this device",
                ));
            }
            if quarantined.kind != LOCAL_DESKTOP {
                return Err(not_rebindable());
            }
            if next.devices.iter().filter(|d| d.active()).count() >= MAX_ACTIVE_DEVICES {
                return Err(Status::resource_exhausted(
                    "too many enrolled desktop devices; revoke one first",
                ));
            }
            let id = uuid::Uuid::new_v4().to_string();
            quarantined.recovered_as = Some(id.clone());
            let record = DeviceRecord {
                id: id.clone(),
                kind: LOCAL_DESKTOP.into(),
                label: if label.is_empty() {
                    quarantined.label.clone()
                } else {
                    label.clone()
                },
                generation: 1,
                verifier: hex(&replacement),
                created_unix_secs: now,
                revoked_unix_secs: None,
                // Copied grants stay with the quarantined record.
                extra: Extra::new(),
            };
            next.devices.push(record);
            (id, 1)
        } else {
            return Err(Status::not_found("no recoverable device with that ID"));
        };
        let receipt = Receipt {
            operation: "rebind".into(),
            actor: "local_owner".into(),
            request_id: request.into(),
            input: hex(&replacement),
            device_id: target.clone(),
            generation: new_generation,
            installation_id: installation,
            unix_secs: now,
        };
        Self::push_receipt(&mut next, receipt.clone());
        self.commit(&mut state, next)?;
        Self::signal(&state, &target);
        Ok(receipt.reply())
    }

    /// Give a root whose binding is missing or mismatched a fresh identity.
    /// Its devices move to recovery data; desktops enroll (or rebind) again.
    #[allow(clippy::result_large_err)]
    pub fn initialize(&self, _owner: &OwnerProof) -> Result<(String, u32), Status> {
        // The check lock keeps checks out; SetupRequired keeps every device
        // operation out, so the store is ours while the state lock is free.
        let check = self.lock_check();
        self.refresh_held(&check);
        match &self.lock().installation {
            Installation::SetupRequired(_) => {}
            Installation::Verified(_) => {
                return Err(Status::failed_precondition(
                    "this installation's binding is already verified",
                ))
            }
            _ => {
                return Err(Status::unavailable(
                    "the OS credential store is unavailable; try again",
                ))
            }
        }
        let identity = root_identity(&self.root).map_err(Status::unavailable)?;
        let path = self.root.join(DEVICES_FILE);
        let mut file = read_json::<DevicesFile>(&path)
            .map_err(Status::unavailable)?
            .unwrap_or_default();
        if file.version > STORE_VERSION {
            return Err(Status::failed_precondition(
                "the device store was written by a newer agent",
            ));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let before = file.quarantined.len();
        quarantine_devices(&mut file, &id);
        let moved = (file.quarantined.len() - before) as u32;
        file.version = STORE_VERSION;
        // Binding, then devices, then installation.json: a crash in between
        // leaves the old ID unbound, so setup is simply required again.
        self.write_binding(&id, &identity)
            .map_err(Status::unavailable)?;
        self.write(&file).map_err(Status::unavailable)?;
        self.write_installation(&id).map_err(Status::unavailable)?;
        let mut state = self.lock();
        for tx in state.watchers.values() {
            tx.send_replace(DeviceSignal {
                generation: 0,
                revoked: true,
            });
        }
        state.watchers.clear();
        state.file = file;
        state.installation = Installation::Verified(id.clone());
        Ok((id, moved))
    }

    /// The presenting device's status and a signal that changes when it is
    /// rotated or revoked. Subscribed under the lock, so no revocation can
    /// slip between the check and the subscription.
    #[allow(clippy::result_large_err)]
    pub fn watch(
        &self,
        proof: Option<&str>,
    ) -> Result<(DeviceStatus, tokio::sync::watch::Receiver<DeviceSignal>), Status> {
        let mut state = self.checked();
        let device = self.authenticate_locked(&state, proof)?;
        let installation = self.verified(&state)?;
        let signal = DeviceSignal {
            generation: device.generation,
            revoked: false,
        };
        let rx = state
            .watchers
            .entry(device.device_id.clone())
            .or_insert_with(|| tokio::sync::watch::channel(signal).0)
            .subscribe();
        Ok((
            DeviceStatus {
                device_id: device.device_id,
                generation: device.generation,
                installation_id: installation,
            },
            rx,
        ))
    }

    #[cfg(test)]
    pub(super) fn set_fail_writes(&self, fail: bool) {
        self.fail_writes
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }
}

fn not_rebindable() -> Status {
    Status::failed_precondition("only local desktop devices can be rebound")
}

/// Keep the newest `MAX_REVOKED` revoked records; active ones are bounded
/// by `MAX_ACTIVE_DEVICES`.
fn prune_revoked(file: &mut DevicesFile) {
    let mut revoked: Vec<(u64, usize)> = file
        .devices
        .iter()
        .enumerate()
        .filter_map(|(index, d)| d.revoked_unix_secs.map(|at| (at, index)))
        .collect();
    let excess = revoked.len().saturating_sub(MAX_REVOKED);
    if excess == 0 {
        return;
    }
    revoked.sort_unstable();
    let drop: HashSet<usize> = revoked[..excess].iter().map(|&(_, i)| i).collect();
    let mut index = 0;
    file.devices.retain(|_| {
        let keep = !drop.contains(&index);
        index += 1;
        keep
    });
}

/// Move every active device not of `installation` to quarantine, dropping
/// its verifier, and drop receipts bound to other installations.
fn quarantine_devices(file: &mut DevicesFile, installation: &str) {
    let now = now_secs();
    let source = std::mem::take(&mut file.installation_id);
    let (keep, moved): (Vec<_>, Vec<_>) = std::mem::take(&mut file.devices)
        .into_iter()
        .partition(|_| source == installation);
    file.devices = keep;
    for device in moved.into_iter().filter(DeviceRecord::active) {
        file.quarantined.push(QuarantinedDevice {
            id: device.id,
            kind: device.kind,
            label: device.label,
            created_unix_secs: device.created_unix_secs,
            source_installation: source.clone(),
            quarantined_unix_secs: now,
            recovered_as: None,
            extra: device.extra,
        });
    }
    let excess = file.quarantined.len().saturating_sub(MAX_QUARANTINED);
    file.quarantined.drain(..excess);
    file.receipts.retain(|r| r.installation_id == installation);
    file.installation_id = installation.to_string();
}

/// An in-memory OS store for tests: one per simulated host.
#[cfg(test)]
#[derive(Default)]
pub(super) struct MemoryBinding {
    items: Mutex<HashMap<String, Vec<u8>>>,
    pub(super) fail_reads: std::sync::atomic::AtomicBool,
    pub(super) reads: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl OsBinding for MemoryBinding {
    fn read(&self, installation_id: &str) -> Result<Option<Vec<u8>>, String> {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.fail_reads.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("injected credential store failure".into());
        }
        Ok(self.items.lock().unwrap().get(installation_id).cloned())
    }

    fn write(&self, installation_id: &str, value: &[u8]) -> Result<(), String> {
        self.items
            .lock()
            .unwrap()
            .insert(installation_id.into(), value.to_vec());
        Ok(())
    }
}

#[cfg(test)]
#[path = "device_identity_tests.rs"]
mod tests;
