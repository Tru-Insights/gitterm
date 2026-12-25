//! A folder is prepared and identified durably before its numbered name is
//! claimed. The catalog receipt remains the retry boundary for the row.
use std::{
    ffi::CString,
    fs::{self, File},
    io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

use gitterm_core::{state_lock::StateLock, work::summary::work_folder_slug};
use serde::{Deserialize, Serialize};

use super::{disk, CatalogError, Result};

#[derive(Deserialize, Serialize)]
struct PendingFolder {
    parent: PathBuf,
    fingerprint: String,
    staging_id: String,
    identity: Option<(u64, u64)>,
    number: u32,
}

pub(super) fn prepare(
    lock: &StateLock,
    principal: &str,
    intent: &str,
    fingerprint: String,
    parent: &Path,
    name: &str,
) -> Result<PathBuf> {
    let intent = uuid::Uuid::parse_str(intent)
        .map_err(|_| CatalogError::Invalid("workspace creation requires a UUID intent".into()))?;
    if !parent.is_absolute() {
        return Err(CatalogError::Invalid(
            "workspace parent must be absolute".into(),
        ));
    }
    let parent = gitterm_core::state_lock::resolve_root(parent)
        .map_err(|e| context("resolve workspace parent", parent, e))?;
    use base64::Engine;
    let namespace = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(ring::digest::digest(
        &ring::digest::SHA256,
        principal.as_bytes(),
    ));
    let pending_path = lock
        .root()
        .join(format!(".workspace-folder-{namespace}-{intent}.json"));
    let mut pending = match disk::open_regular(&pending_path) {
        Ok(file) => serde_json::from_reader(file)
            .map_err(|e| CatalogError::Invalid(format!("read workspace folder intent: {e}")))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let pending = PendingFolder {
                parent: parent.clone(),
                fingerprint: fingerprint.clone(),
                staging_id: uuid::Uuid::new_v4().to_string(),
                identity: None,
                number: 1,
            };
            disk::persist(lock, &pending_path, &pending)?;
            pending
        }
        Err(error) => {
            return Err(context(
                "read workspace folder intent",
                &pending_path,
                error,
            ))
        }
    };
    if pending.parent != parent || pending.fingerprint != fingerprint || pending.number == 0 {
        return Err(CatalogError::Invalid(
            "workspace creation intent was reused with different inputs".into(),
        ));
    }
    let staging_id = uuid::Uuid::parse_str(&pending.staging_id)
        .map_err(|_| CatalogError::Invalid("invalid workspace staging directory ID".into()))?;
    let staging = parent.join(format!(".gitterm-workspace-{staging_id}"));
    let slug = work_folder_slug(name);
    let numbered = |number: u32| match number {
        1 => parent.join(&slug),
        number => parent.join(format!("{slug}-{number}")),
    };
    let identity = match pending.identity {
        // The staging folder, or the one name it was being moved to, may have
        // a new device number since the intent was saved.
        Some(saved) => [
            directory_identity(&staging)?,
            directory_identity(&numbered(pending.number))?,
        ]
        .into_iter()
        .flatten()
        .find(|live| gitterm_core::state_lock::same_saved_directory(saved, *live))
        .unwrap_or(saved),
        None => {
            fs::create_dir_all(&parent)
                .map_err(|e| context("prepare workspace parent", &parent, e))?;
            if parent
                .canonicalize()
                .map_err(|e| context("verify workspace parent", &parent, e))?
                != parent
            {
                return Err(CatalogError::Invalid(
                    "workspace parent changed during creation".into(),
                ));
            }
            match fs::create_dir(&staging) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(context("prepare staging folder", &staging, error)),
            }
            let identity = directory_identity(&staging)?.ok_or_else(|| {
                CatalogError::Invalid("workspace staging directory is unverified".into())
            })?;
            pending.identity = Some(identity);
            identity
        }
    };

    loop {
        let destination = numbered(pending.number);
        if directory_identity(&destination)? == Some(identity) {
            return finish(&parent, destination);
        }
        if directory_identity(&staging)? != Some(identity) {
            return Err(CatalogError::Invalid("workspace staging identity changed; recover the prepared directory before retrying".into()));
        }
        disk::persist(lock, &pending_path, &pending)?;
        match rename_exclusive(&staging, &destination) {
            Ok(()) => return finish(&parent, destination),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                pending.number = pending.number.checked_add(1).ok_or_else(|| {
                    CatalogError::Invalid("workspace folder suffixes exhausted".into())
                })?;
            }
            Err(error) => return Err(context("claim workspace folder", &destination, error)),
        }
    }
}

fn finish(parent: &Path, destination: PathBuf) -> Result<PathBuf> {
    File::open(parent)
        .and_then(|file| file.sync_all())
        .map_err(|e| {
            CatalogError::Uncertain(format!(
                "sync prepared workspace {}: {e}; retry the same intent",
                parent.display()
            ))
        })?;
    Ok(destination)
}

fn directory_identity(path: &Path) -> Result<Option<(u64, u64)>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(Some((meta.dev(), meta.ino()))),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(context("inspect workspace folder", path, error)),
    }
}

fn rename_exclusive(source: &Path, destination: &Path) -> io::Result<()> {
    let source = CString::new(source.as_os_str().as_bytes())?;
    let destination = CString::new(destination.as_os_str().as_bytes())?;
    // SAFETY: both pointers refer to live C strings throughout the call.
    let result =
        unsafe { libc::renamex_np(source.as_ptr(), destination.as_ptr(), libc::RENAME_EXCL) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn context(action: &str, path: &Path, error: io::Error) -> CatalogError {
    CatalogError::Io(format!("{action} {}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resumes_a_claimed_folder_and_preserves_existing_content() {
        let root = tempfile::tempdir().unwrap();
        let lock = StateLock::acquire_named(root.path(), super::super::WRITER_LOCK).unwrap();
        let parent = root.path().join("work");
        fs::create_dir_all(parent.join("project")).unwrap();
        fs::write(parent.join("project/existing"), b"keep").unwrap();
        let intent = uuid::Uuid::new_v4().to_string();
        let created = prepare(&lock, "owner", &intent, "fixed".into(), &parent, "Project").unwrap();
        assert_eq!(created.file_name().unwrap(), "project-2");
        assert_eq!(
            prepare(&lock, "owner", &intent, "fixed".into(), &parent, "Project"),
            Ok(created)
        );
        assert!(matches!(
            prepare(
                &lock,
                "owner",
                &intent,
                "changed".into(),
                &parent,
                "Project"
            ),
            Err(CatalogError::Invalid(_))
        ));
        assert_eq!(fs::read(parent.join("project/existing")).unwrap(), b"keep");
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 2);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn resumes_a_folder_after_a_restart_changed_the_device_number() {
        for (moved, replaced) in [(false, false), (true, false), (false, true), (true, true)] {
            let root = tempfile::tempdir().unwrap();
            let lock = StateLock::acquire_named(root.path(), super::super::WRITER_LOCK).unwrap();
            let parent = root.path().join("work");
            fs::create_dir_all(&parent).unwrap();
            let parent = parent.canonicalize().unwrap();
            let intent = uuid::Uuid::new_v4().to_string();
            let run = || prepare(&lock, "owner", &intent, "fixed".into(), &parent, "Project");
            let created = run().unwrap();
            let intent_file = fs::read_dir(lock.root())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| path.extension().is_some_and(|kind| kind == "json"))
                .unwrap();
            let mut pending: PendingFolder =
                serde_json::from_slice(&fs::read(&intent_file).unwrap()).unwrap();
            let staging = parent.join(format!(".gitterm-workspace-{}", pending.staging_id));
            if !moved {
                fs::rename(&created, &staging).unwrap();
                // Someone else's folder now has the name.
                fs::create_dir(&created).unwrap();
                fs::write(created.join("theirs"), b"keep").unwrap();
            }
            let (device, inode) = pending.identity.unwrap();
            pending.identity = Some((device + 2, inode + if replaced { 1 << 40 } else { 0 }));
            disk::persist(&lock, &intent_file, &pending).unwrap();
            if replaced {
                assert!(matches!(run(), Err(CatalogError::Invalid(_))));
                assert_eq!(staging.exists(), !moved);
            } else if moved {
                assert_eq!(run().unwrap(), created);
            } else {
                assert_eq!(run().unwrap().file_name().unwrap(), "project-2");
                assert!(!staging.exists());
            }
            if !moved {
                assert_eq!(fs::read(created.join("theirs")).unwrap(), b"keep");
            }
        }
    }
}
