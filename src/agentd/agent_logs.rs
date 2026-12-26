//! Launchd's two log files stay open across an hourly check. Foreground runs
//! retain their inherited streams.
use std::{
    collections::HashMap,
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
        if !fs::metadata(root)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "agent log directory",
            ));
        }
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
    counts: HashMap<String, (usize, u64)>,
}

impl ErrorLines {
    fn push(&mut self, line: &str, mut writer: impl Write) -> io::Result<()> {
        if let Some(count) = self.counts.get_mut(line) {
            count.1 = count.1.saturating_add(1);
            return Ok(());
        }
        writeln!(writer, "{line}")?;
        if self.counts.len() < WINDOW_LIMIT && line.len() <= LINE_LIMIT {
            self.counts.insert(line.to_owned(), (self.counts.len(), 0));
        }
        Ok(())
    }

    fn write(self, mut writer: impl Write) -> io::Result<()> {
        let mut repeats: Vec<_> = self
            .counts
            .into_iter()
            .filter(|(_, (_, n))| *n != 0)
            .collect();
        repeats.sort_unstable_by_key(|(_, (order, _))| *order);
        for (line, (_, count)) in repeats {
            writeln!(writer, "{line} (repeated {count} more times)")?;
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
    let mut writer = io::stderr().lock();
    for line in message.split('\n') {
        // Write the first occurrence before returning, even if the process
        // never reaches the next reaper tick.
        if let Err(error) = errors.push(line, &mut writer) {
            let _ = writeln!(writer, "[agent] write diagnostic: {error}");
        }
    }
}

pub(super) async fn flush_errors() {
    let Some(errors) = ERRORS.get() else { return };
    if errors
        .lock()
        .expect("agent error lines poisoned")
        .counts
        .is_empty()
    {
        return;
    }
    let flushed = tokio::task::spawn_blocking(move || {
        let mut errors = errors.lock().expect("agent error lines poisoned");
        std::mem::take(&mut *errors).write(io::stderr().lock())
    })
    .await;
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
            error(format_args!("error just before exit"));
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
        assert_eq!(
            fs::read(root.path().join(stderr)).unwrap(),
            b"second stderr\nerror just before exit\n"
        );
    }

    #[test]
    fn collapses_identical_error_lines_per_window() {
        let mut window = ErrorLines::default();
        let mut log = Vec::new();
        for _ in 0..50 {
            window.push("fixture error", &mut log).unwrap();
        }
        window.push("other error", &mut log).unwrap();
        window.push("other error", &mut log).unwrap();
        assert_eq!(log, b"fixture error\nother error\n");
        window.write(&mut log).unwrap();
        assert_eq!(log, b"fixture error\nother error\nfixture error (repeated 49 more times)\nother error (repeated 1 more times)\n");
    }

    #[test]
    fn full_error_window_writes_new_lines_in_order() {
        let mut window = ErrorLines::default();
        let mut log = Vec::new();
        let mut expected = String::new();
        for i in 0..300 {
            let line = format!("fixture error {i}");
            window.push(&line, &mut log).unwrap();
            expected.push_str(&format!("{line}\n"));
        }
        window.push("after 300 errors", &mut log).unwrap();
        expected.push_str("after 300 errors\n");
        assert_eq!(log, expected.as_bytes());
        window.write(&mut log).unwrap();
        assert_eq!(log, expected.as_bytes());
    }

    #[test]
    fn missing_log_directory_is_an_error() {
        let temp = tempfile::tempdir().unwrap();
        let result = AgentLogs::open(&temp.path().join("missing"));
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::NotFound));
    }
}
