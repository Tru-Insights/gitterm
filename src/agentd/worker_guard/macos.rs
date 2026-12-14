use super::super::{log, macos_shell};
use super::{process_info, snapshot, Pid, MARKER_ENV};
use gitterm_core::tasks::WorkerRecoveryReason;
use std::{ffi::OsStr, io, os::unix::ffi::OsStrExt, path::Path, ptr};

pub(super) struct Environment {
    buffer: Vec<u8>,
    marker: String,
    argv0_marker: String,
}

impl Environment {
    pub(super) fn new(marker: &str) -> io::Result<Self> {
        let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
        let mut max: libc::c_int = 0;
        let mut size = std::mem::size_of_val(&max);
        // SAFETY: KERN_ARGMAX writes one integer into max.
        if unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as _,
                (&mut max as *mut libc::c_int).cast(),
                &mut size,
                ptr::null_mut(),
                0,
            )
        } == -1
        {
            return Err(io::Error::last_os_error());
        }
        if max <= 0 || size != std::mem::size_of_val(&max) {
            return Err(io::Error::other("invalid Darwin argument size limit"));
        }
        Ok(Self {
            buffer: vec![0; max as usize],
            marker: format!("{MARKER_ENV}={marker}"),
            argv0_marker: format!("{}{marker}/zsh", macos_shell::ARGV0_PREFIX),
        })
    }

    pub(super) fn contains_marker(&mut self, pid: Pid) -> io::Result<bool> {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        let mut size = self.buffer.len();
        // SAFETY: size is the writable buffer length. No data is sent to sysctl.
        if unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as _,
                self.buffer.as_mut_ptr().cast(),
                &mut size,
                ptr::null_mut(),
                0,
            )
        } == -1
        {
            let error = io::Error::last_os_error();
            return match error.raw_os_error() {
                // XNU may hide protected environments or race with exit or exec.
                Some(libc::EINVAL | libc::ESRCH | libc::EPERM | libc::EACCES | libc::EIO) => {
                    Ok(false)
                }
                _ => Err(error),
            };
        }
        Ok(has_marker(
            &self.buffer[..size],
            self.marker.as_bytes(),
            self.argv0_marker.as_bytes(),
        ))
    }
}

fn has_marker(args: &[u8], marker: &[u8], argv0_marker: &[u8]) -> bool {
    let Some((&argc, data)) = args.split_first_chunk::<{ std::mem::size_of::<i32>() }>() else {
        return false;
    };
    // XNU returns argc, the executable path, alignment NULs, argv, then envp.
    let Some(end) = data.iter().position(|&byte| byte == 0) else {
        return false;
    };
    let Some(remaining_args) = usize::try_from(i32::from_ne_bytes(argc))
        .ok()
        .and_then(|argc| argc.checked_sub(1))
    else {
        return false;
    };
    let argv = &data[end..];
    let Some(start) = argv.iter().position(|&byte| byte != 0) else {
        return false;
    };
    let Some(last) = argv.iter().rposition(|&byte| byte == 0) else {
        return false;
    };
    let mut entries = argv
        .get(start..last)
        .unwrap_or_default()
        .split(|&byte| byte == 0);
    let argv0 = entries.next();
    if &data[..end] == macos_shell::SYSTEM_ZSH.as_bytes() && argv0 == Some(argv0_marker) {
        return true;
    }
    entries
        .skip(remaining_args)
        .take_while(|entry| !entry.is_empty())
        .any(|entry| entry == marker)
}

/// Cwd is fence evidence only. A process that clears its environment and leaves
/// the checkout can escape, as can jobs started through launchctl or open.
pub(in crate::agentd) fn checkout_process(
    checkout: &Path,
) -> io::Result<Option<WorkerRecoveryReason>> {
    let checkout = match checkout.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut processes = snapshot(None)?;
    // Start with the oldest cwd holder so unrelated work in other groups
    // does not replace an existing shell as its children come and go.
    processes.sort_unstable_by_key(|process| (process.birth.unwrap_or(u64::MAX), process.pid));
    for process in processes.iter().filter(|process| process.live) {
        let pid = process.pid;
        match cwd_inside(pid, &checkout) {
            Ok(true) => (),
            Ok(false) => continue,
            Err(error) => {
                log(format_args!(
                    "[worker inspection] proc_pidinfo({pid}, PROC_PIDVNODEPATHINFO): {error}"
                ));
                continue;
            }
        }
        match process_info(pid) {
            Ok(Some(now)) if now.live && now.birth == process.birth => {
                let occupant = processes
                    .iter()
                    .filter(|candidate| {
                        candidate.live
                            && candidate.group > 1
                            && candidate.group == now.group
                            && candidate.session == now.session
                            && candidate.session > 0
                    })
                    .find_map(|candidate| {
                        process_info(candidate.pid)
                            .ok()
                            .flatten()
                            .filter(|current| {
                                current.live
                                    && current.birth.is_some()
                                    && current.birth == candidate.birth
                                    && current.group == now.group
                                    && current.session == now.session
                            })
                    })
                    .unwrap_or(now);
                return Ok(Some(WorkerRecoveryReason::CheckoutInUse {
                    pid: occupant.pid as u32,
                    command: command_name(occupant.pid),
                    birth: occupant.birth,
                }));
            }
            Ok(_) => (),
            Err(error) => {
                log(format_args!(
                    "[worker inspection] proc_pidinfo({pid}, PROC_PIDTBSDINFO): {error}"
                ));
            }
        }
    }
    Ok(None)
}

fn cwd_inside(pid: Pid, checkout: &Path) -> io::Result<bool> {
    // SAFETY: this is a plain C layout and proc_pidinfo writes at most size bytes.
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as libc::c_int;
    let read = unsafe {
        *libc::__error() = 0;
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&mut info as *mut libc::proc_vnodepathinfo).cast(),
            size,
        )
    };
    if read != size {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ESRCH | libc::ENOENT | libc::EPERM | libc::EACCES | 0) => Ok(false),
            _ => Err(error),
        };
    }
    // libc represents vip_path as nested arrays for compatibility with old rustc.
    let path = info.pvi_cdir.vip_path.as_flattened();
    let path = unsafe { std::slice::from_raw_parts(path.as_ptr().cast::<u8>(), path.len()) };
    let path = path.split(|&byte| byte == 0).next().unwrap_or_default();
    Ok(Path::new(OsStr::from_bytes(path)).starts_with(checkout))
}

fn command_name(pid: Pid) -> String {
    let mut name = [0u8; 64];
    let size = unsafe { libc::proc_name(pid, name.as_mut_ptr().cast(), name.len() as u32) };
    if size <= 0 {
        return "unknown command".into();
    }
    let end = name
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(name.len());
    String::from_utf8_lossy(&name[..end])
        .chars()
        .map(|ch| if ch.is_control() { '�' } else { ch })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_must_be_a_complete_environment_entry() {
        let args = [
            2i32.to_ne_bytes().as_slice(),
            b"/bin/tool\0\0tool\0WORKER=expected\0WORKER=expected-extra\0\0",
        ]
        .concat();
        assert!(!has_marker(&args, b"WORKER=expected", b"tool"));
        assert!(has_marker(&args, b"WORKER=expected-extra", b"tool"));
        assert!(!has_marker(&args[..3], b"WORKER=expected-extra", b"tool"));
    }

    #[test]
    fn protected_zsh_uses_only_the_exact_argv0_marker() {
        let marker = b"/gitterm-worker/attempt/zsh";
        let argv0 = [
            1i32.to_ne_bytes().as_slice(),
            b"/bin/zsh\0\0",
            marker,
            b"\0",
        ]
        .concat();
        assert!(has_marker(&argv0, b"unused", marker));
        let argv1 = [
            2i32.to_ne_bytes().as_slice(),
            b"/bin/zsh\0\0zsh\0",
            marker,
            b"\0",
        ]
        .concat();
        assert!(!has_marker(&argv1, b"unused", marker));
    }
}
