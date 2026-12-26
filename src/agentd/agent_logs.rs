//! Launchd's two log files stay open across an hourly check. Foreground runs
//! retain their inherited streams.
use std::{
    fs,
    io::{self, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

const ROTATE_AT: u64 = 20 * 1024 * 1024;
const LINE_LIMIT: usize = 8 * 1024;
const WINDOW_LIMIT: usize = 256;
static ERRORS: OnceLock<Mutex<ErrorLines>> = OnceLock::new();

pub(super) struct AgentLogs {
    files: Vec<Log>,
}

impl AgentLogs {
    pub(super) fn open(root: &Path) -> io::Result<Self> {
        let mut files = Vec::new();
        for (fd, name) in [
            (libc::STDOUT_FILENO, "agent.stdout.log"),
            (libc::STDERR_FILENO, "agent.stderr.log"),
        ] {
            let path = root.join(name);
            let Some(metadata) = file_metadata(&path)? else {
                continue;
            };
            let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
            // SAFETY: fstat initializes the output only on success. A closed
            // descriptor simply does not belong to this log.
            let is_log = unsafe {
                libc::fstat(fd, stat.as_mut_ptr()) == 0 && {
                    let stat = stat.assume_init();
                    metadata.dev() == stat.st_dev as u64 && metadata.ino() == stat.st_ino
                }
            };
            if is_log {
                files.push(Log {
                    fd,
                    path,
                    rotated: root.join(format!("{name}.1")),
                });
            }
        }
        if files.iter().any(|log| log.fd == libc::STDERR_FILENO) {
            ERRORS.get_or_init(Mutex::default);
        }
        let logs = Self { files };
        logs.rotate();
        Ok(logs)
    }

    pub(super) fn rotate(&self) {
        for log in &self.files {
            if let Err(error) = log.rotate() {
                std::eprintln!("[agent] rotate {}: {error}", log.path.display());
            }
        }
    }
}

fn file_metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(metadata)),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "log path must be a regular file",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

struct Log {
    fd: RawFd,
    path: PathBuf,
    rotated: PathBuf,
}

impl Log {
    fn rotate(&self) -> io::Result<()> {
        if file_metadata(&self.path)?.is_some_and(|m| m.len() <= ROTATE_AT) {
            return Ok(());
        }
        let parent = self.path.parent().expect("agent log has a parent");
        let file = tempfile::NamedTempFile::new_in(parent)?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        let mut append_options = fs::OpenOptions::new();
        append_options.append(true);
        let destination = append_options.open(file.path())?;
        let moved = match fs::rename(&self.path, &self.rotated) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        if let Err(error) = file.persist_noclobber(&self.path) {
            if moved {
                if let Err(restore) = fs::rename(&self.rotated, &self.path) {
                    return Err(io::Error::other(format!(
                        "publish fresh log: {}; restore old log: {restore}",
                        error.error
                    )));
                }
            }
            return Err(error.error);
        }
        // SAFETY: the new append descriptor is open for this call and this
        // process owns the standard descriptor being replaced.
        if unsafe { libc::dup2(destination.as_raw_fd(), self.fd) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[derive(Default)]
struct ErrorLines {
    counts: std::collections::HashMap<String, u64>,
    omitted: u64,
}

impl ErrorLines {
    fn push(&mut self, line: &str) {
        // Once full, existing lines can still accumulate their exact counts.
        if let Some(count) = self.counts.get_mut(line) {
            *count = count.saturating_add(1);
        } else if self.counts.len() < WINDOW_LIMIT {
            self.counts.insert(line.to_owned(), 1);
        } else {
            self.omitted = self.omitted.saturating_add(1);
        }
    }

    fn write(self, mut writer: impl Write) -> io::Result<()> {
        for (line, count) in self.counts {
            if count == 1 {
                writeln!(writer, "{line}")?;
            } else {
                writeln!(writer, "{line} (repeated {count} times)")?;
            }
        }
        if self.omitted != 0 {
            writeln!(
                writer,
                "[agent] omitted {} errors in this minute",
                self.omitted
            )?;
        }
        Ok(())
    }
}

/// Agent diagnostics use the existing chat reaper's minute boundary. Child
/// stdout/stderr still goes to the inherited descriptor.
pub(crate) fn error(args: std::fmt::Arguments<'_>) {
    let Some(errors) = ERRORS.get() else {
        std::eprintln!("{args}");
        return;
    };
    let message = args.to_string();
    let mut errors = errors.lock().expect("agent error lines poisoned");
    for line in message.lines() {
        errors.push(line.split_at(line.floor_char_boundary(LINE_LIMIT)).0);
    }
}

pub(super) async fn flush_errors() {
    let Some(errors) = ERRORS.get() else { return };
    let window = {
        let mut errors = errors.lock().expect("agent error lines poisoned");
        if errors.counts.is_empty() {
            return;
        }
        std::mem::take(&mut *errors)
    };
    let flushed = tokio::task::spawn_blocking(move || window.write(io::stderr().lock())).await;
    match flushed {
        Ok(Ok(())) => {}
        Ok(Err(error)) => std::eprintln!("[agent] write diagnostic window: {error}"),
        Err(error) => std::eprintln!("[agent] flush diagnostic window: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    #[test]
    fn agent_logs_rotate() {
        const PROBE: &str = "GITTERM_STAGE8_LOG_ROTATION_FIXTURE";
        let (stdout, stderr) = ("agent.stdout.log", "agent.stderr.log");
        if let Some(root) = std::env::var_os(PROBE).map(PathBuf::from) {
            let logs = AgentLogs::open(&root).unwrap();
            assert_eq!(
                fs::metadata(root.join("agent.stderr.log.1")).unwrap().len(),
                21 * 1024 * 1024
            );
            assert!(
                fs::metadata(root.join("agent.stdout.log.1")).unwrap().len() >= 21 * 1024 * 1024
            );
            std::eprintln!("first stderr");
            println!("first stdout");
            File::options()
                .write(true)
                .open(root.join(stderr))
                .unwrap()
                .set_len(21 * 1024 * 1024)
                .unwrap();
            logs.rotate();
            std::eprintln!("second stderr");
            assert_eq!(fs::read(root.join(stderr)).unwrap(), b"second stderr\n");
            assert_eq!(fs::read(root.join(stdout)).unwrap(), b"first stdout\n");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let log = |name| {
            let file = File::options()
                .create_new(true)
                .append(true)
                .open(root.path().join(name))
                .unwrap();
            file.set_len(21 * 1024 * 1024).unwrap();
            file
        };
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "agentd::agent_logs::tests::agent_logs_rotate",
                "--nocapture",
            ])
            .env(PROBE, root.path())
            .stdout(log(stdout))
            .stderr(log(stderr))
            .status()
            .unwrap();
        if !status.success() {
            let errors = fs::read(root.path().join(stderr)).unwrap();
            let suffix = &errors[errors.len().saturating_sub(2048)..];
            panic!(
                "rotation fixture {status}: {}",
                String::from_utf8_lossy(suffix)
            );
        }
        assert!(fs::read(root.path().join("agent.stderr.log.1"))
            .unwrap()
            .starts_with(b"first stderr\n"));
        assert!(fs::read(root.path().join(stderr))
            .unwrap()
            .starts_with(b"second stderr\n"));
    }

    #[test]
    fn collapses_identical_error_lines_per_window() {
        let mut window = ErrorLines::default();
        for _ in 0..50 {
            window.push("fixture error");
        }
        window.push("other error");
        let mut log = Vec::new();
        window.write(&mut log).unwrap();
        let log = String::from_utf8(log).unwrap();
        assert_eq!(log.lines().count(), 2);
        assert!(log.contains("fixture error (repeated 50 times)\n"));
        assert!(log.contains("other error\n"));
    }
}
