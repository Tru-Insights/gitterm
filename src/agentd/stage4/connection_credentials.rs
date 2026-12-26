use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use gitterm_core::state_lock::StateLock;
use serde::{Deserialize, Serialize};

use crate::agentd::protocol::v6 as pb;
use crate::agentd::state_handoff::{self, HandoffError, Result};

pub const DIR: &str = "connection-credentials";
pub(crate) const RANKING_ENTRY: &str = "service:typesafe-ranking";

/// Reserved service entries and their staged siblings are not desktop tokens.
pub(crate) fn is_private_service_path(path: &Path) -> bool {
    path.parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        == Some(DIR)
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name == RANKING_ENTRY
                    || name
                        .strip_prefix('.')
                        .and_then(|name| name.strip_prefix(RANKING_ENTRY))
                        .is_some_and(|suffix| suffix.starts_with('.'))
            })
}
pub const REENTER: &str = "Re-enter token";
pub const KEYCHAIN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "reference")]
pub enum Credential {
    Managed(String),
    File(PathBuf),
    Keychain(String),
    Env,
    #[default]
    None,
}

impl Credential {
    pub fn reference(reference: &str) -> Self {
        let reference = reference.trim();
        match reference.split_once(':') {
            Some(("file", path)) if !path.trim().is_empty() => {
                Self::File(gitterm_core::remote::config::expand_home_path(path.trim()))
            }
            Some(("keychain", key))
                if key
                    .trim()
                    .rsplit_once('/')
                    .is_some_and(|(a, b)| !a.is_empty() && !b.is_empty()) =>
            {
                Self::Keychain(key.trim().to_owned())
            }
            Some(("env", _)) => Self::Env,
            _ => Self::None,
        }
    }

    pub fn status(&self, verified: u64, failed: bool) -> pb::ConnectionCredential {
        let (kind, present) = match self {
            Self::Managed(_) | Self::File(_) => ("token_file", true),
            Self::Keychain(_) => ("keychain", true),
            Self::Env => ("env", false),
            Self::None => ("none", false),
        };
        let needs_re_entry = failed || !present;
        pb::ConnectionCredential {
            kind: kind.into(),
            present,
            state: match (needs_re_entry, verified) {
                (true, _) => "needs_re_entry",
                (false, 0) => "unverified",
                (false, _) => "ok",
            }
            .into(),
            last_verified_unix_secs: verified,
            reason: if needs_re_entry {
                REENTER.into()
            } else {
                String::new()
            },
        }
    }

    pub async fn resolve(&self, root: &Path) -> Option<String> {
        let bytes = match self {
            Self::Managed(name) => {
                let path = managed_path(root, name)?;
                if is_private_service_path(&path) {
                    return None;
                }
                tokio::task::spawn_blocking(move || read_managed(&path))
                    .await
                    .ok()??
            }
            Self::File(path) => {
                let path = path.clone();
                tokio::task::spawn_blocking(move || {
                    let path = path.canonicalize().ok()?;
                    if is_private_service_path(&path) {
                        return None;
                    }
                    read_token(&path)
                })
                .await
                .ok()??
            }
            Self::Keychain(key) => {
                bounded_keychain(KEYCHAIN_TIMEOUT, {
                    let key = key.clone();
                    move || read_keychain(&key)
                })
                .await?
            }
            Self::Env | Self::None => return None,
        };
        let token = String::from_utf8(bytes).ok()?;
        let token = token.trim();
        (!token.is_empty()).then(|| token.to_owned())
    }

    pub fn matches_managed_token(&self, root: &Path, token: &str) -> bool {
        let Self::Managed(name) = self else {
            return false;
        };
        managed_path(root, name)
            .filter(|path| !is_private_service_path(path))
            .and_then(|path| read_managed(&path))
            .is_some_and(|bytes| bytes == token.as_bytes())
    }
}

fn managed_path(root: &Path, name: &str) -> Option<PathBuf> {
    let mut parts = Path::new(name).components();
    (matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none())
        .then(|| root.join(DIR).join(name))
}

fn read_managed(path: &Path) -> Option<Vec<u8>> {
    if !std::fs::symlink_metadata(path.parent()?).ok()?.is_dir() {
        return None;
    }
    read_token(path)
}

fn read_token(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut file = state_handoff::open_regular(path).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// Read an agent service's reserved entry without resolving file, Keychain
/// or environment references from the desktop connection table.
pub(crate) fn read_reserved<T: serde::de::DeserializeOwned>(
    root: &Path,
    name: &str,
) -> Result<Option<T>> {
    use std::io::ErrorKind;
    let path = managed_path(root, name)
        .ok_or_else(|| HandoffError::Invalid("invalid service credential name".into()))?;
    match std::fs::symlink_metadata(root.join(DIR)) {
        Ok(meta) if meta.is_dir() => state_handoff::read_optional(&path),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        _ => Err(HandoffError::Io(
            "could not open service credential directory".into(),
        )),
    }
}

pub fn lock_dir(root: &Path) -> Result<StateLock> {
    let dir = root.join(DIR);
    super::host::private_dir(&dir)?;
    StateLock::acquire_named_in_existing_root(&dir, super::STORE_LOCK)
        .map_err(|_| HandoffError::Io("could not lock connection credentials".into()))
}

pub fn write(lock: &StateLock, name: &str, bytes: &[u8]) -> Result<Credential> {
    let mut parts = Path::new(name).components();
    if !matches!(parts.next(), Some(Component::Normal(_))) || parts.next().is_some() {
        return Err(HandoffError::Invalid(
            "invalid connection credential name".into(),
        ));
    }
    state_handoff::persist_bytes(lock, &lock.root().join(name), bytes)
        .map_err(|_| HandoffError::Io("could not store connection credential".into()))?;
    Ok(Credential::Managed(name.to_owned()))
}

// Each read has a caller deadline. Bound workers too, because an OS Keychain
// call can outlive a timed-out waiter.
async fn bounded_keychain(
    timeout: Duration,
    lookup: impl FnOnce() -> Option<Vec<u8>> + Send + 'static,
) -> Option<Vec<u8>> {
    static WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let permit = WORKERS.try_acquire().ok()?;
    let (send, receive) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("connection-keychain".into())
        .spawn(move || {
            let _permit = permit;
            let _ = send.send(lookup());
        })
        .ok()?;
    tokio::time::timeout(timeout, receive).await.ok()?.ok()?
}

fn read_keychain(key: &str) -> Option<Vec<u8>> {
    use security_framework::item::{ItemClass, ItemSearchOptions, SearchResult};
    let (service, account) = key.rsplit_once('/')?;
    let mut items = ItemSearchOptions::new()
        .class(ItemClass::generic_password())
        .service(service)
        .account(account)
        .skip_authenticated_items(true)
        .load_data(true)
        .search()
        .ok()?;
    match items.pop()? {
        SearchResult::Data(bytes) => Some(bytes),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn keychain_never_hangs() {
        let (release, held) = std::sync::mpsc::channel();
        let start = tokio::time::Instant::now();
        let token = bounded_keychain(KEYCHAIN_TIMEOUT, move || {
            held.recv().unwrap();
            Some(b"fixture".to_vec())
        })
        .await;
        assert!(token.is_none());
        assert_eq!(start.elapsed(), KEYCHAIN_TIMEOUT);
        assert_eq!(
            Credential::Keychain("fixture/account".into())
                .status(0, token.is_none())
                .state,
            "needs_re_entry"
        );
        release.send(()).unwrap();
    }
}
