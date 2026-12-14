use super::ProcInfo;
use std::ffi::c_void;

fn errno() -> std::io::Error {
    std::io::Error::last_os_error()
}

pub fn child_pids(pid: u32) -> Result<Vec<u32>, String> {
    let mut cap = 64usize;
    loop {
        let mut buf = vec![0 as libc::pid_t; cap];
        let size = (cap * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
        // SAFETY: the buffer holds `size` bytes; the call writes at most
        // that many and returns how many pids it wrote.
        let n = unsafe {
            libc::proc_listchildpids(pid as libc::pid_t, buf.as_mut_ptr() as *mut c_void, size)
        };
        if n < 0 {
            return Err(format!("proc_listchildpids({pid}): {}", errno()));
        }
        let n = n as usize;
        if n < cap {
            buf.truncate(n);
            return Ok(buf
                .into_iter()
                .filter(|p| *p > 0)
                .map(|p| p as u32)
                .collect());
        }
        cap *= 4;
        if cap > 1 << 16 {
            return Err(format!("proc_listchildpids({pid}): too many children"));
        }
    }
}

/// `None` when the process is gone.
pub fn info(pid: u32) -> Result<Option<ProcInfo>, String> {
    info_or_errno(pid).map_err(|error| format!("proc_pidinfo({pid}, PROC_PIDTBSDINFO): {error}"))
}

fn info_or_errno(pid: u32) -> Result<Option<ProcInfo>, std::io::Error> {
    // SAFETY: proc_bsdinfo is plain data; zeroed is a valid value.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` is `size` bytes and the flavor writes that struct.
    let n = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut _ as *mut c_void,
            size,
        )
    };
    if n != size {
        let error = errno();
        return match error.raw_os_error() {
            Some(libc::ESRCH) | Some(0) | None => Ok(None),
            _ => Err(error),
        };
    }
    let comm: Vec<u8> = info
        .pbi_comm
        .iter()
        .take_while(|c| **c != 0)
        .map(|c| *c as u8)
        .collect();
    Ok(Some(ProcInfo {
        pid,
        ppid: info.pbi_ppid,
        comm: String::from_utf8_lossy(&comm).into_owned(),
        start_us: info.pbi_start_tvsec as i64 * 1_000_000 + info.pbi_start_tvusec as i64,
    }))
}

/// Like [`info`], for a PID recorded by an earlier launch: a process this
/// user may not inspect (EPERM, another user's) cannot be one of our launches,
/// so it counts as gone. The PID was reused after our launch exited.
pub fn recorded_launch_info(pid: u32) -> Result<Option<ProcInfo>, String> {
    match info_or_errno(pid) {
        Err(error) if error.raw_os_error() == Some(libc::EPERM) => Ok(None),
        other => other.map_err(|error| format!("proc_pidinfo({pid}, PROC_PIDTBSDINFO): {error}")),
    }
}

/// A reused PID is distinct from an absent leader whose group may survive.
pub(super) fn recorded_launch_matches(pid: u32, birth: &str) -> Result<Option<bool>, String> {
    match info_or_errno(pid) {
        Err(error) if error.raw_os_error() == Some(libc::EPERM) => Ok(Some(false)),
        Ok(info) => Ok(info.map(|process| process.start_us.to_string() == birth)),
        Err(error) => Err(format!("proc_pidinfo({pid}, PROC_PIDTBSDINFO): {error}")),
    }
}

pub fn child_info(parent: u32, pid: u32) -> Result<Option<ProcInfo>, String> {
    // The enumerated pid may have exited and been reused before info().
    Ok(info(pid)?.filter(|child| child.ppid == parent))
}

pub fn descendants(pid: u32) -> Result<Vec<ProcInfo>, String> {
    let mut out = Vec::new();
    let mut queue: Vec<_> = info(pid)?.into_iter().collect();
    while let Some(parent) = queue.pop() {
        if info(parent.pid)?.as_ref() != Some(&parent) {
            continue;
        }
        let children: Vec<_> = child_pids(parent.pid)?
            .into_iter()
            .map(|child| child_info(parent.pid, child))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .flatten()
            .collect();
        // A reused intermediate pid must not introduce another tree.
        if info(parent.pid)?.as_ref() != Some(&parent) {
            continue;
        }
        queue.extend(children.iter().cloned());
        out.extend(children);
        if out.len() > 4096 {
            return Err(format!("more than 4096 processes under {pid}"));
        }
    }
    Ok(out)
}

/// Inspect an owned group while its unreaped leader pins the group ID.
pub fn group_has_live_members(leader: u32) -> Result<bool, String> {
    let mut capacity = 64;
    loop {
        let mut pids = vec![0 as libc::pid_t; capacity];
        // Like proc_listchildpids in core, this convenience API returns a count.
        let count = unsafe {
            // libproc maps syscall failure to zero; clear errno so zero
            // members cannot conceal a failed group inspection.
            *libc::__error() = 0;
            libc::proc_listpgrppids(
                leader as libc::pid_t,
                pids.as_mut_ptr().cast(),
                (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
            )
        };
        let error = errno();
        if count == 0 && error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(false);
        }
        if count < 0 || (count == 0 && error.raw_os_error() != Some(0)) {
            return Err(format!("inspect process group {leader}: {}", error));
        }
        if count as usize >= capacity {
            capacity *= 4;
            if capacity > 1 << 16 {
                return Err(format!("process group {leader} has too many members"));
            }
            continue;
        }
        for pid in pids
            .into_iter()
            .take(count as usize)
            .filter(|p| *p > 0 && *p as u32 != leader)
        {
            // A disappearing/reused PID outside the pinned group confers no
            // signal authority. An uninspectable member must remain an error.
            if info(pid as u32)?.is_none() {
                continue;
            }
            let group = unsafe { libc::getpgid(pid) };
            if group < 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ESRCH) {
                    continue;
                }
                return Err(format!("inspect process group member {pid}: {error}"));
            }
            if group == leader as libc::pid_t {
                return Ok(true);
            }
        }
        return Ok(false);
    }
}

#[cfg(test)]
mod recorded_launch_tests {
    use super::*;

    #[test]
    fn another_users_process_is_not_a_recorded_launch() {
        // launchd (PID 1) is root's: inspecting it is EPERM for this user.
        let error = info(1).unwrap_err();
        assert!(error.contains("Operation not permitted"), "{error}");
        assert_eq!(recorded_launch_info(1).unwrap(), None);
        assert!(
            !super::super::recorded_launch_is_live(&super::super::LaunchIdentity {
                pid: 1,
                birth: "1".into(),
            })
            .unwrap()
        );
        let me = recorded_launch_info(std::process::id()).unwrap().unwrap();
        assert_eq!(me.pid, std::process::id());
    }
}
