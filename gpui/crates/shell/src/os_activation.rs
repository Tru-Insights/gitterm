use std::{ffi::CStr, io, os::unix::ffi::OsStrExt, path::PathBuf};

const LABEL: &str = "com.cree8.gitterm.v6.agent";

pub(crate) fn account_home() -> io::Result<PathBuf> {
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut found = std::ptr::null_mut();
    let mut storage = vec![0u8; 16384];
    // SAFETY: The buffers are valid for their stated lengths.
    let status = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            entry.as_mut_ptr(),
            storage.as_mut_ptr().cast(),
            storage.len(),
            &mut found,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status));
    }
    if found.is_null() {
        return Err(io::Error::other("the account has no home directory"));
    }
    // SAFETY: getpwuid_r returned a record whose backing buffer is still live.
    let home = unsafe { CStr::from_ptr(entry.assume_init().pw_dir) };
    let home = PathBuf::from(std::ffi::OsStr::from_bytes(home.to_bytes()));
    if !home.is_absolute() {
        return Err(io::Error::other("the account home is not an absolute path"));
    }
    Ok(home)
}

pub(crate) fn isolated() -> bool {
    [
        "GITTERM_V6_CONFIG_DIR",
        "GITTERM_V6_AGENT_CONFIG_DIR",
        "GITTERM_GPUI_CONFIG_DIR",
    ]
    .into_iter()
    .any(|name| std::env::var_os(name).is_some())
}

pub(crate) fn installed_for_auto_detection() -> bool {
    !isolated()
        && account_home()
            .is_ok_and(|home| installed_at(&home) && dirs::home_dir().as_ref() == Some(&home))
}

fn installed_at(home: &std::path::Path) -> bool {
    home.join(format!("Library/LaunchAgents/{LABEL}.plist"))
        .exists()
        && home.join(".config/gitterm-v6-agent/token").exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_retry_installation_requires_both_default_files() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".config/gitterm-v6-agent");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("token"), "fixture-token").unwrap();
        assert!(!installed_at(home.path()));
        let launch = home.path().join("Library/LaunchAgents");
        std::fs::create_dir_all(&launch).unwrap();
        std::fs::write(launch.join(format!("{LABEL}.plist")), "fixture-plist").unwrap();
        assert!(installed_at(home.path()));
    }
}
