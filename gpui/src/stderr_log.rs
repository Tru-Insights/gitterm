use std::io::{self, IsTerminal, Write};
use std::path::Path;

const LOG_NAME: &str = "gpui.stderr.log";
const ROTATED_LOG_NAME: &str = "gpui.stderr.log.1";
const ROTATE_AT_BYTES: u64 = 20 * 1024 * 1024;

/// LaunchServices discards the app's standard streams. Keep developer runs on
/// their terminal and capture normal GUI launches in the shared desktop root.
pub(super) fn initialize() {
    if !should_redirect(io::stderr().is_terminal()) {
        return;
    }

    #[cfg(target_os = "macos")]
    if let Err(error) = redirect_to_log() {
        eprintln!("Initialize GPUI stderr log: {error}");
    }

    // The GPUI application is currently supported only on macOS. Other
    // platforms intentionally compile this hook as a no-op.
}

fn should_redirect(stderr_is_terminal: bool) -> bool {
    !stderr_is_terminal
}

#[cfg(target_os = "macos")]
fn redirect_to_log() -> io::Result<()> {
    let config_dir = gitterm_core::config_paths::desktop_config_dir()?;
    let mut log = prepare_log(config_dir, env!("CARGO_PKG_VERSION"), std::process::id())?;
    redirect_file_descriptors(&mut log)
}

#[allow(clippy::disallowed_methods, reason = "client-owned: W1")]
fn prepare_log(config_dir: &Path, version: &str, pid: u32) -> io::Result<std::fs::File> {
    std::fs::create_dir_all(config_dir)?;
    let path = config_dir.join(LOG_NAME);
    rotate_if_oversized(&path)?;

    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut log = options.open(&path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        log.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }

    writeln!(
        log,
        "=== GPUI start {} version={} pid={} ===",
        utc_timestamp(),
        version,
        pid
    )?;
    log.flush()?;
    Ok(log)
}

#[allow(clippy::disallowed_methods, reason = "client-owned: W1")]
fn rotate_if_oversized(path: &Path) -> io::Result<bool> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if metadata.len() <= ROTATE_AT_BYTES {
        return Ok(false);
    }

    let rotated = path.with_file_name(ROTATED_LOG_NAME);
    match std::fs::remove_file(&rotated) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    std::fs::rename(path, rotated)?;
    Ok(true)
}

fn utc_timestamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[cfg(target_os = "macos")]
fn redirect_file_descriptors(log: &mut std::fs::File) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let source = log.as_raw_fd();
    for target in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        // SAFETY: source is an open file descriptor and target is a standard
        // descriptor owned by this process.
        if unsafe { libc::dup2(source, target) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "gitterm-gpui-stderr-test-{}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn redirects_only_when_stderr_is_not_a_terminal() {
        assert!(should_redirect(false));
        assert!(!should_redirect(true));
    }

    #[test]
    fn rotates_only_when_log_exceeds_threshold_and_replaces_previous_rotation() {
        let dir = TempDir::new();
        let path = dir.path().join(LOG_NAME);
        std::fs::write(&path, vec![b'a'; ROTATE_AT_BYTES as usize]).unwrap();
        assert!(!rotate_if_oversized(&path).unwrap());
        assert!(path.exists());

        std::fs::write(&path, vec![b'b'; ROTATE_AT_BYTES as usize + 1]).unwrap();
        let rotated = dir.path().join(ROTATED_LOG_NAME);
        std::fs::write(&rotated, b"old rotation").unwrap();
        assert!(rotate_if_oversized(&path).unwrap());
        assert!(!path.exists());
        assert_eq!(
            std::fs::metadata(rotated).unwrap().len(),
            ROTATE_AT_BYTES + 1
        );
        assert!(!rotate_if_oversized(&path).unwrap());
    }

    #[test]
    fn writes_start_header_with_utc_timestamp_version_and_pid() {
        let dir = TempDir::new();
        let mut log = prepare_log(dir.path(), "test-build", 42).unwrap();
        log.flush().unwrap();
        let contents = std::fs::read_to_string(dir.path().join(LOG_NAME)).unwrap();
        let header = contents.lines().next().unwrap();
        assert!(header.starts_with("=== GPUI start "));
        assert!(header.contains("Z version=test-build pid=42 ==="));
        assert_eq!(contents.lines().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn creates_log_with_user_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new();
        let _log = prepare_log(dir.path(), "test-build", 42).unwrap();
        let mode = std::fs::metadata(dir.path().join(LOG_NAME))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn redirects_both_streams_in_an_isolated_subprocess() {
        const CHILD_ENV: &str = "GITTERM_GPUI_STDERR_LOG_CHILD_TEST";

        if let Some(path) = std::env::var_os(CHILD_ENV) {
            let mut log = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap();
            redirect_file_descriptors(&mut log).unwrap();
            let stdout = b"stdout redirected\n";
            let stderr = b"stderr redirected\n";
            // SAFETY: these byte slices remain live for each write call.
            unsafe {
                libc::write(libc::STDOUT_FILENO, stdout.as_ptr().cast(), stdout.len());
                libc::write(libc::STDERR_FILENO, stderr.as_ptr().cast(), stderr.len());
            }
            return;
        }

        let dir = TempDir::new();
        let output = dir.path().join("child.log");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "stderr_log::tests::redirects_both_streams_in_an_isolated_subprocess",
            ])
            .env(CHILD_ENV, &output)
            .status()
            .unwrap();
        assert!(status.success());
        let contents = std::fs::read_to_string(output).unwrap();
        assert!(contents.contains("stdout redirected\n"));
        assert!(contents.contains("stderr redirected\n"));
    }
}
