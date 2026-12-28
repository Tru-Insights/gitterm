//! Standalone macOS descendant sampler for the rootless client audit.

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    use std::ffi::{c_int, c_void, CStr};
    use std::io::{self, Write};
    use std::path::Path;
    use std::process::ExitCode;
    use std::time::{Duration, Instant};

    #[link(name = "proc")]
    unsafe extern "C" {
        fn proc_listchildpids(ppid: c_int, buffer: *mut c_void, size: c_int) -> c_int;
        fn proc_pidpath(pid: c_int, buffer: *mut c_void, size: u32) -> c_int;
        fn getppid() -> c_int;
    }

    fn sample(parent: c_int, pid: c_int, duration: Duration) -> io::Result<bool> {
        let deadline = Instant::now() + duration;
        let mut children = [0; 64];
        let mut first = true;
        loop {
            // SAFETY: no arguments or pointer access.
            if unsafe { getppid() } != parent {
                return Err(io::Error::other("audit supervisor disappeared"));
            }

            // SAFETY: libproc fills the caller's writable PID array, whose byte size is passed.
            let count = unsafe {
                proc_listchildpids(
                    pid,
                    children.as_mut_ptr().cast(),
                    size_of_val(&children) as c_int,
                )
            };
            if count < 0 {
                return Err(io::Error::last_os_error());
            }
            // The first edge of every descendant chain is itself a violation.
            if count > 0 {
                let child = children[0];
                let mut executable = [0; 4096];
                // SAFETY: libproc receives the complete writable path buffer.
                let found = unsafe {
                    proc_pidpath(
                        child,
                        executable.as_mut_ptr().cast(),
                        executable.len() as u32,
                    )
                };
                let name = if found > 0 {
                    CStr::from_bytes_until_nul(&executable)
                        .ok()
                        .and_then(|path| path.to_str().ok())
                        .and_then(|path| Path::new(path).file_name())
                        .and_then(|name| name.to_str())
                        .unwrap_or("image unavailable")
                } else {
                    "image unavailable"
                };
                println!("child process of {pid}: {child} ({name:?})");
                return Ok(true);
            }
            if first {
                println!("ready");
                io::stdout().flush()?;
                first = false;
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            std::thread::sleep(remaining.min(Duration::from_millis(25)));
        }
    }

    let arguments: Vec<_> = std::env::args().skip(1).collect();
    let [parent, pid, seconds] = arguments.as_slice() else {
        eprintln!("Usage: process_audit <supervisor-pid> <app-pid> <seconds>");
        return ExitCode::from(2);
    };
    let parent = parent.parse::<c_int>().unwrap_or_default();
    let pid = pid.parse::<c_int>().unwrap_or_default();
    let seconds = seconds.parse::<u64>().unwrap_or_default();
    if parent <= 1 || pid <= 1 || !(1..=1800).contains(&seconds) {
        eprintln!("invalid audit supervisor, app PID or sampling duration");
        return ExitCode::from(2);
    }
    match sample(parent, pid, Duration::from_secs(seconds)) {
        Ok(false) => ExitCode::SUCCESS,
        Ok(true) => ExitCode::from(1),
        Err(error) => {
            eprintln!("descendant sampler: {error}");
            ExitCode::from(2)
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn main() -> std::process::ExitCode {
    eprintln!("process_audit requires macOS libproc");
    std::process::ExitCode::from(2)
}
