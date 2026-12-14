//! Stable, private MCP credentials, independent of desktop task ownership roots.
use gitterm_core::state_lock::StateLock;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::Path,
};

pub(super) const FILE: &str = "mcp-tokens.json";
const LOCK: &str = ".mcp-tokens.lock";

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Tokens {
    pub task: String,
    pub browser: String,
}

impl Tokens {
    pub fn load_or_create(root: &Path) -> Result<Self, String> {
        let path = root.join(FILE);
        let fail = |error: &dyn std::fmt::Display| {
            format!("agent MCP credentials {}: {error}", path.display())
        };
        let _lock = StateLock::try_acquire(root, LOCK)
            .map_err(|e| fail(&e))?
            .ok_or_else(|| fail(&"credential lock is busy; retry startup"))?;
        // Recheck under the dedicated lock, including when a different desktop owns tasks.
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if !meta.is_file() {
                    return Err(fail(&"expected a regular file, not a link or special file"));
                }
                let mut options = OpenOptions::new();
                options.read(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
                }
                #[cfg(windows)]
                {
                    use std::os::windows::fs::OpenOptionsExt;
                    options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
                }
                let file = options.open(&path).map_err(|e| fail(&e))?;
                let meta = file.metadata().map_err(|e| fail(&e))?;
                if !meta.is_file() {
                    return Err(fail(&"expected a regular file"));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::{MetadataExt, PermissionsExt};
                    if meta.uid() != unsafe { libc::geteuid() }
                        || meta.permissions().mode() & 0o077 != 0
                    {
                        return Err(fail(&"must be owned by this user and private (0600)"));
                    }
                }
                let mut bytes = Vec::new();
                file.take(4097)
                    .read_to_end(&mut bytes)
                    .map_err(|e| fail(&e))?;
                if bytes.len() > 4096 {
                    return Err(fail(&"token file exceeds 4096 bytes"));
                }
                // Never include parser diagnostics or the supplied values in errors.
                let tokens: Self =
                    serde_json::from_slice(&bytes).map_err(|_| fail(&"invalid token file"))?;
                let valid =
                    |token: &str| token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit());
                if !valid(&tokens.task) || !valid(&tokens.browser) || tokens.task == tokens.browser
                {
                    return Err(fail(&"invalid MCP token pair"));
                }
                Ok(tokens)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let fresh = || {
                    format!(
                        "{}{}",
                        uuid::Uuid::new_v4().simple(),
                        uuid::Uuid::new_v4().simple()
                    )
                };
                let tokens = Self {
                    task: fresh(),
                    browser: fresh(),
                };
                let temporary = root.join(format!(".mcp-tokens-{}.tmp", uuid::Uuid::new_v4()));
                let result = (|| -> Result<(), std::io::Error> {
                    let mut options = OpenOptions::new();
                    options.write(true).create_new(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        options.mode(0o600);
                    }
                    let mut file = options.open(&temporary)?;
                    file.write_all(&serde_json::to_vec(&tokens)?)?;
                    file.sync_all()?;
                    // Atomic publication without replace-rename: an existing file always wins.
                    fs::hard_link(&temporary, &path)?;
                    Ok(())
                })();
                if temporary.exists() {
                    fs::remove_file(&temporary).map_err(|e| fail(&e))?;
                }
                result.map_err(|e| fail(&e))?;
                Ok(tokens)
            }
            Err(e) => Err(fail(&e)),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn tru150_credentials_are_private_stable_and_separate() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("token"), "control-token").unwrap();
        let first = Tokens::load_or_create(root.path()).unwrap();
        let bytes = fs::read(root.path().join(FILE)).unwrap();
        let second = Tokens::load_or_create(root.path()).unwrap();
        assert!(first == second);
        assert!(first.task != first.browser);
        assert!(first.task != "control-token");
        assert_eq!(bytes, fs::read(root.path().join(FILE)).unwrap());
        assert_eq!(
            fs::metadata(root.path().join(FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn tru150_bad_credentials_are_never_replaced_or_echoed() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(FILE);
        for bytes in [
            b"private-sentinel".as_slice(),
            b"{\"task\":",
            br#"{"task":"private-sentinel","browser":"invalid"}"#,
        ] {
            fs::write(&path, bytes).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            let error = Tokens::load_or_create(root.path()).map(drop).unwrap_err();
            assert!(error.contains(path.to_str().unwrap()));
            assert!(!error.contains("private-sentinel"));
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        fs::remove_file(&path).unwrap();
        Tokens::load_or_create(root.path()).unwrap();
        let bytes = fs::read(&path).unwrap();
        for mode in [0o644, 0o640, 0o000] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            let error = Tokens::load_or_create(root.path()).map(drop).unwrap_err();
            assert!(error.contains(path.to_str().unwrap()));
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        fs::rename(&path, root.path().join("original")).unwrap();
        symlink(root.path().join("original"), &path).unwrap();
        assert!(Tokens::load_or_create(root.path())
            .map(drop)
            .unwrap_err()
            .contains(path.to_str().unwrap()));
        assert_eq!(fs::read(&path).unwrap(), bytes);
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(Tokens::load_or_create(root.path())
            .map(drop)
            .unwrap_err()
            .contains(path.to_str().unwrap()));
    }

    #[test]
    fn tru150_concurrent_credentials_have_one_winner_under_different_task_locks() {
        let agent = tempfile::tempdir().unwrap();
        let gate = std::sync::Arc::new(std::sync::Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let agent = agent.path().to_owned();
                let gate = gate.clone();
                std::thread::spawn(move || {
                    let desktop = tempfile::tempdir().unwrap();
                    let _tasks = StateLock::try_acquire(
                        desktop.path(),
                        gitterm_core::state_lock::TASK_LOCK_FILE,
                    )
                    .unwrap()
                    .unwrap();
                    gate.wait();
                    Tokens::load_or_create(&agent)
                })
            })
            .collect();
        let results: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        let winner = Tokens::load_or_create(agent.path()).unwrap();
        assert!(results.iter().any(Result::is_ok));
        for result in results {
            match result {
                Ok(tokens) => assert!(tokens == winner),
                Err(error) => assert!(error.contains("credential lock is busy"), "{error}"),
            }
        }
        let _lock = StateLock::try_acquire(agent.path(), LOCK).unwrap().unwrap();
        let before = fs::read(agent.path().join(FILE)).unwrap();
        assert!(Tokens::load_or_create(agent.path()).is_err());
        assert_eq!(before, fs::read(agent.path().join(FILE)).unwrap());
    }
}
