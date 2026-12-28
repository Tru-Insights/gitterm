use std::{
    ffi::{CStr, CString, OsStr},
    fs::File,
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Component, Path},
};

use gitterm_core::chats::ChatBackend;
use tonic::{Request, Response, Status};

use super::{blocking, pb, FindService};

#[allow(clippy::result_large_err)]
pub(super) async fn request(
    service: &FindService,
    request: Request<pb::FindRecreateDirectoryRequest>,
) -> Result<Response<pb::FindRecreateDirectoryResponse>, Status> {
    let (access, request) = service.access(request).await?;
    let owner = access.device.is_some();
    #[cfg(feature = "find-test-fixture")]
    let owner = owner
        || service
            .controls
            .as_ref()
            .is_some_and(|fixture| fixture.local_recreate());
    if !owner {
        return Err(Status::permission_denied(
            "Recreate directory requires a verified local owner",
        ));
    }
    let id = request.conversation_id;
    if id.len() > 512
        || id
            .split_once(':')
            .is_none_or(|(backend, id)| ChatBackend::from_label(backend).is_none() || id.is_empty())
        || request.expected_cwd.is_empty()
    {
        return Err(Status::invalid_argument(
            "Recreate directory requires a qualified conversation ID and its recorded directory",
        ));
    }
    let (source, stopped) = service.source()?;
    let signal = access.signal;
    let disconnected = tokio_util::sync::CancellationToken::new();
    let _cancel_on_drop = disconnected.clone().drop_guard();
    blocking(move || {
        let observed = || source.snapshot();
        let snapshot = observed();
        let path = snapshot
            .by_id(&id)
            .ok_or_else(|| Status::not_found("Recorded conversation is no longer in Find"))?
            .cwd
            .clone();
        drop(snapshot);
        if path.as_os_str() != OsStr::new(&request.expected_cwd) {
            return Err(Status::failed_precondition(
                "Recorded directory changed; reopen the Find result",
            ));
        }
        let cancelled = || {
            stopped.is_cancelled()
                || disconnected.is_cancelled()
                || signal
                    .as_ref()
                    .is_some_and(|signal| signal.has_changed().unwrap_or(true))
                || observed().by_id(&id).is_none_or(|row| row.cwd != path)
        };
        directory(&path, cancelled).map_err(|error| {
            Status::failed_precondition(format!(
                "Cannot recreate recorded directory {}: {error}",
                path.display()
            ))
        })?;
        if cancelled() {
            return Err(Status::aborted(
                "Find ownership changed during directory recreation",
            ));
        }
        Ok(Response::new(pb::FindRecreateDirectoryResponse {}))
    })
    .await
}

pub(super) fn directory(path: &Path, cancelled: impl Fn() -> bool) -> io::Result<()> {
    let mut parts = components(path)?;
    // macOS ships these root-owned aliases to /private. Walk the physical
    // path with openat even for TMPDIRs obtained via /var or /tmp.
    let alias = parts
        .first()
        .filter(|part| matches!(part.to_bytes(), b"tmp" | b"var" | b"etc"));
    if let Some(alias) = alias {
        let name = OsStr::from_bytes(alias.to_bytes());
        let link = Path::new("/").join(name);
        let expected = Path::new("private").join(name);
        if std::fs::symlink_metadata(&link).is_ok_and(|meta| meta.uid() == 0 && meta.is_symlink())
            && std::fs::read_link(&link).is_ok_and(|target| target == expected)
        {
            parts.insert(0, CString::new("private").unwrap());
        }
    }
    let mut parent = File::open("/")?;
    for part in &parts {
        if cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Find owner disconnected",
            ));
        }
        parent = match open(&parent, part) {
            Ok(directory) => directory,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // SAFETY: parent is a pinned directory and part has one NUL-terminated component.
                let result = unsafe { libc::mkdirat(parent.as_raw_fd(), part.as_ptr(), 0o777) };
                if result < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::AlreadyExists {
                        return Err(error);
                    }
                }
                open(&parent, part)?
            }
            Err(error) => return Err(error),
        };
    }
    let established = parent.metadata()?;
    let mut current = File::open("/")?;
    for part in &parts {
        current = open(&current, part)?;
    }
    let named = current.metadata()?;
    if established.dev() != named.dev() || established.ino() != named.ino() {
        return Err(io::Error::other(
            "recorded directory moved while being recreated",
        ));
    }
    Ok(())
}

fn components(path: &Path) -> io::Result<Vec<CString>> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "recorded directory must be absolute",
        ));
    }
    path.components()
        .skip(1)
        .map(|part| match part {
            Component::Normal(name) => Ok(CString::new(name.as_bytes())?),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid recorded directory component",
            )),
        })
        .collect()
}

fn open(parent: &File, part: &CStr) -> io::Result<File> {
    // SAFETY: the parent and NUL-terminated single component stay valid for openat.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            part.as_ptr(),
            libc::O_SEARCH | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor owned by the caller.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        fs,
        os::unix::fs::{symlink, PermissionsExt},
    };

    #[test]
    fn recreate_is_idempotent_and_rejects_symlink_components() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("missing/child");
        directory(&path, || false).unwrap();
        directory(&path, || false).unwrap();
        assert!(path.is_dir());
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let link = temp.path().join("link");
        symlink(&outside, &link).unwrap();
        assert!(directory(&link.join("escaped"), || false).is_err());
        assert!(!outside.join("escaped").exists());
        let file = temp.path().join("file");
        fs::write(&file, "fixture").unwrap();
        assert!(directory(&file, || false).is_err());
        let cancelled = temp.path().join("cancelled");
        assert!(directory(&cancelled, || true).is_err());
        assert!(!cancelled.exists());
        let search_only = temp.path().join("search-only");
        fs::create_dir(&search_only).unwrap();
        fs::set_permissions(&search_only, fs::Permissions::from_mode(0o300)).unwrap();
        let result = directory(&search_only.join("nested"), || false);
        fs::set_permissions(&search_only, fs::Permissions::from_mode(0o700)).unwrap();
        result.unwrap();
    }

    #[test]
    fn recreate_rejects_a_parent_replaced_during_the_walk() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let original = root.join("original");
        let moved = root.join("moved");
        let outside = root.join("outside");
        fs::create_dir(&original).unwrap();
        fs::create_dir(&outside).unwrap();
        let target = original.join("new");
        let leaf_step = components(&target).unwrap().len();
        let steps = Cell::new(0);
        let result = directory(&target, || {
            steps.set(steps.get() + 1);
            if steps.get() == leaf_step {
                fs::rename(&original, &moved).unwrap();
                symlink(&outside, &original).unwrap();
            }
            false
        });
        assert!(result.is_err());
        assert!(!outside.join("new").exists());
    }
}
