//! Atomic sibling-file replacement with explicit destination paths.
use std::{fs, io, path::Path};

pub(crate) fn committed(path: &Path) {
    crate::file_read_cache::committed(path);
    #[cfg(feature = "agent-host")]
    crate::find::watch::committed(path);
}

pub fn write_atomically(path: &Path, bytes: &[u8]) -> Result<(), String> {
    PreparedWrite::new(path, bytes)?.commit()
}

/// Prepare bytes without a publication lock; commit only swaps sibling files.
/// Dropping an obsolete preparation removes its temporary file.
pub(crate) struct PreparedWrite {
    temporary: Option<std::path::PathBuf>,
    destination: std::path::PathBuf,
}
impl PreparedWrite {
    pub(crate) fn new(path: &Path, bytes: &[u8]) -> Result<Self, String> {
        let parent = path
            .parent()
            .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| format!("{} has no file name", path.display()))?;
        let temporary = parent.join(format!(
            ".{name}.{}.{}.tmp",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let prepared = Self {
            temporary: Some(temporary),
            destination: path.into(),
        };
        std::fs::write(prepared.temporary.as_ref().unwrap(), bytes)
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
        Ok(prepared)
    }
    pub(crate) fn commit(mut self) -> Result<(), String> {
        replace_file_atomically(self.temporary.as_ref().unwrap(), &self.destination)
            .map_err(|error| format!("cannot write {}: {error}", self.destination.display()))?;
        self.temporary = None;
        Ok(())
    }
}
impl Drop for PreparedWrite {
    fn drop(&mut self) {
        if let Some(path) = &self.temporary {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub fn replace_file_atomically(temporary: &Path, destination: &Path) -> io::Result<()> {
    fs::rename(temporary, destination)?;
    committed(destination);
    Ok(())
}

#[cfg(target_os = "windows")]
pub fn replace_file_atomically(temporary: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    if !destination.exists() {
        fs::rename(temporary, destination)?;
        committed(destination);
        return Ok(());
    }

    let destination_wide = destination
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let temporary_wide = temporary
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();

    #[link(name = "Kernel32")]
    extern "system" {
        fn ReplaceFileW(
            replaced_file_name: *const u16,
            replacement_file_name: *const u16,
            backup_file_name: *const u16,
            replace_flags: u32,
            exclude: *mut std::ffi::c_void,
            reserved: *mut std::ffi::c_void,
        ) -> i32;
    }

    // SAFETY: Both path buffers are NUL-terminated and remain alive for the
    // duration of the call. Optional pointers are null as required by the API.
    let replaced = unsafe {
        ReplaceFileW(
            destination_wide.as_ptr(),
            temporary_wide.as_ptr(),
            ptr::null(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    if replaced == 0 {
        Err(io::Error::last_os_error())
    } else {
        committed(destination);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prepared_write_swaps_only_on_commit_and_cleans_abandoned_bytes() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("watch.json");
        fs::write(&path, "old").unwrap();
        let pending = PreparedWrite::new(&path, b"next").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"old");
        drop(pending);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        PreparedWrite::new(&path, b"next")
            .unwrap()
            .commit()
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"next");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }
}
