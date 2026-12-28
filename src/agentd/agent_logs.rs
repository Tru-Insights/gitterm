//! Launchd's two log files stay open across an hourly check. Foreground runs
//! retain their inherited streams.
use std::{
    collections::HashMap,
    ffi::CString,
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    os::{
        fd::RawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, OnceLock,
    },
};

const CATCH_UP_PASSES: usize = 5;
const ROTATE_AT: u64 = 20 * 1024 * 1024;
const LINE_LIMIT: usize = 8 * 1024;
const WINDOW_LIMIT: usize = 256;
static ERRORS: OnceLock<Mutex<ErrorLines>> = OnceLock::new();

pub(super) struct AgentLogs {
    files: Vec<Log>,
    disk_full: AtomicBool,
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
                let file = fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(&path)?;
                if !same_file(&metadata, &file.metadata()?) {
                    return Err(io::Error::other("launchd log changed while opening it"));
                }
                enable_append(fd)?;
                files.push(Log {
                    fd,
                    path,
                    rotated: root.join(format!("{name}.1")),
                    file,
                });
            }
        }
        if files.iter().any(|log| log.fd == libc::STDERR_FILENO) {
            ERRORS.get_or_init(Mutex::default);
        }
        let logs = Self {
            files,
            disk_full: AtomicBool::new(false),
        };
        logs.rotate();
        Ok(logs)
    }

    pub(super) fn rotate(&self) {
        let mut disk_full = false;
        for log in &self.files {
            if let Err(error) = log.rotate() {
                if error.kind() == io::ErrorKind::StorageFull {
                    disk_full = true;
                    if self.disk_full.swap(true, Ordering::Relaxed) {
                        continue;
                    }
                }
                report_rotation_error(&log.path, &error);
            }
        }
        if !disk_full {
            self.disk_full.store(false, Ordering::Relaxed);
        }
    }
}

fn enable_append(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl takes an open fd and the flag word for F_SETFL.
    // Set the flag on the inherited open file description itself.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_APPEND) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

fn report_rotation_error(path: &Path, error: &io::Error) {
    let message = format!("[agent] rotate {}: {error}", path.display());
    if writeln!(io::stderr().lock(), "{message}").is_err() {
        // The log volume may be full. Send the same diagnostic to syslog.
        if let Ok(message) = CString::new(message) {
            // SAFETY: the format and the message are valid C strings.
            unsafe { libc::syslog(libc::LOG_ERR, c"%s".as_ptr(), message.as_ptr()) };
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
    file: fs::File,
}

impl Log {
    fn rotate(&self) -> io::Result<()> {
        let metadata = self.file.metadata()?;
        if metadata.len() <= ROTATE_AT {
            return Ok(());
        }
        if !file_metadata(&self.path)?.is_some_and(|path| same_file(&path, &metadata)) {
            return Err(io::Error::other("active launchd log path changed"));
        }
        let mut source = &self.file;
        source.seek(SeekFrom::Start(0))?;
        self.archive(source.take(metadata.len()), metadata.len())
    }

    fn archive(&self, mut source: impl Read, size: u64) -> io::Result<()> {
        let parent = self.path.parent().expect("agent log has a parent");
        let mut archive = tempfile::NamedTempFile::new_in(parent)?;
        if io::copy(&mut source, &mut archive)? != size {
            return Err(io::Error::other(
                "active launchd log shrank during rotation",
            ));
        }
        archive.as_file().sync_all()?;
        let mut archive = archive.persist(&self.rotated)?;
        fs::File::open(parent)?.sync_all()?;
        // Inherited writers cannot take a shared lock. Copy what they append
        // until they pause. After the last pass, truncate anyway: a log that
        // is written constantly must not grow without limit.
        let mut copied = size;
        for _ in 0..CATCH_UP_PASSES {
            let len = self.file.metadata()?.len();
            if len == copied {
                break;
            }
            let added = len
                .checked_sub(copied)
                .ok_or_else(|| io::Error::other("active launchd log shrank during rotation"))?;
            let mut log = &self.file;
            log.seek(SeekFrom::Start(copied))?;
            if io::copy(&mut log.take(added), &mut archive)? != added {
                return Err(io::Error::other(
                    "active launchd log shrank during rotation",
                ));
            }
            archive.sync_all()?;
            copied = len;
        }
        self.file.set_len(0)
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
        use std::{
            process::{Command, Stdio},
            time::{Duration, Instant},
        };

        const PROBE: &str = "GITTERM_STAGE8_LOG_ROTATION_FIXTURE";
        const LARGE: u64 = ROTATE_AT + 1;
        let names = ["agent.stdout.log", "agent.stderr.log"];
        if let Some(root) = std::env::var_os(PROBE).map(PathBuf::from) {
            let logs = AgentLogs::open(&root).unwrap();
            for name in names {
                assert!(fs::metadata(root.join(format!("{name}.1"))).unwrap().len() >= LARGE);
                assert_eq!(fs::metadata(root.join(name)).unwrap().len(), 0);
            }
            let mut child = Command::new("/bin/sh")
                .args([
                    "-c",
                    r#"while IFS= read -r marker; do
                        printf '%s stdout\n' "$marker"
                        printf '%s stderr\n' "$marker" >&2
                        : > "$1/$marker"
                    done"#,
                    "fixture",
                ])
                .arg(&root)
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            let mut input = child.stdin.take().unwrap();
            for marker in ["first", "second", "third"] {
                writeln!(input, "{marker}").unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while !root.join(marker).exists() {
                    assert!(child.try_wait().unwrap().is_none(), "child exited early");
                    assert!(Instant::now() < deadline, "waiting for {marker}");
                    std::thread::sleep(Duration::from_millis(10));
                }
                for (name, stream) in names.into_iter().zip(["stdout", "stderr"]) {
                    let line = format!("{marker} {stream}\n");
                    assert_eq!(fs::read(root.join(name)).unwrap(), line.as_bytes());
                    if marker != "third" {
                        // Make the log large enough to trigger another rotation.
                        let mut log = File::options().append(true).open(root.join(name)).unwrap();
                        log.set_len(LARGE).unwrap();
                        writeln!(log, "end of {marker}").unwrap();
                    }
                }
                if marker != "third" {
                    // The same child is still waiting on stdin during both rotations.
                    logs.rotate();
                    for (name, stream) in names.into_iter().zip(["stdout", "stderr"]) {
                        let archived = fs::read(root.join(format!("{name}.1"))).unwrap();
                        assert!(archived.starts_with(format!("{marker} {stream}\n").as_bytes()));
                        assert!(archived.ends_with(format!("end of {marker}\n").as_bytes()));
                    }
                }
            }
            drop(input);
            assert!(child.wait().unwrap().success());
            error(format_args!("error just before exit"));
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let log = |name| {
            let mut file = File::options()
                .create_new(true)
                .write(true)
                .open(root.path().join(name))
                .unwrap();
            file.set_len(LARGE).unwrap();
            file.seek(SeekFrom::End(0)).unwrap();
            file
        };
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "agentd::agent_logs::tests::agent_logs_rotate",
                "--nocapture",
            ])
            .env(PROBE, root.path())
            .stdout(log(names[0]))
            .stderr(log(names[1]))
            .status()
            .unwrap();
        if !status.success() {
            let errors = fs::read(root.path().join(names[1])).unwrap();
            let suffix = &errors[errors.len().saturating_sub(2048)..];
            panic!(
                "rotation fixture {status}: {}",
                String::from_utf8_lossy(suffix)
            );
        }
        assert_eq!(
            fs::read(root.path().join(names[1])).unwrap(),
            b"third stderr\nerror just before exit\n"
        );
    }

    #[test]
    fn disk_full_leaves_current_log_and_previous_archive_intact() {
        struct FullDisk;
        impl Read for FullDisk {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::from_raw_os_error(libc::ENOSPC))
            }
        }

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("fixture.log");
        let rotated = root.path().join("fixture.log.1");
        fs::write(&path, b"current").unwrap();
        fs::write(&rotated, b"previous").unwrap();
        let log = Log {
            fd: libc::STDERR_FILENO,
            file: File::options().read(true).write(true).open(&path).unwrap(),
            path,
            rotated,
        };
        let result = log.archive((&b"part"[..]).chain(FullDisk), 7);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::StorageFull);
        assert_eq!(fs::read(&log.path).unwrap(), b"current");
        assert_eq!(fs::read(&log.rotated).unwrap(), b"previous");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
    }

    #[test]
    fn lines_appended_during_the_copy_are_archived_and_the_log_is_truncated() {
        /// Appends to the log when the first copy reaches its end.
        struct Appending(Option<File>);
        impl Read for Appending {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                if let Some(mut log) = self.0.take() {
                    log.write_all(b"late\n")?;
                }
                Ok(0)
            }
        }

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("fixture.log");
        fs::write(&path, b"early\n").unwrap();
        let writer = File::options().append(true).open(&path).unwrap();
        let log = Log {
            fd: libc::STDERR_FILENO,
            file: File::options().read(true).write(true).open(&path).unwrap(),
            path,
            rotated: root.path().join("fixture.log.1"),
        };
        log.archive((&b"early\n"[..]).chain(Appending(Some(writer))), 6)
            .unwrap();
        assert_eq!(fs::read(&log.rotated).unwrap(), b"early\nlate\n");
        assert_eq!(fs::read(&log.path).unwrap(), b"");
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
