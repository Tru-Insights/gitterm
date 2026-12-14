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
        Err(error) if error.raw_os_error() == Some(libc::EPERM) => {
            // Short BSD info is readable across UIDs even when obtaining the
            // birth stamp is denied. A bare EPERM has no reuse authority.
            let uid = unsafe { libc::geteuid() };
            match short_info(pid) {
                Ok(Some(short)) if short.uid != uid && short.ruid != uid => return Ok(Some(false)),
                Ok(None) => return Ok(None),
                _ => {}
            }
            Err(format!(
                "cannot verify ownership of worker PID {pid}: {error}"
            ))
        }
        Ok(info) => Ok(info.map(|process| process.start_us.to_string() == birth)),
        Err(error) => Err(format!("proc_pidinfo({pid}, PROC_PIDTBSDINFO): {error}")),
    }
}

/// The Darwin SDK's `struct proc_bsdshortinfo` in sys/proc_info.h.
/// The root workspace's libc version has no bindings for this flavor.
#[repr(C)]
#[derive(Default)]
pub struct ShortProcInfo {
    pid: u32,
    _ppid: u32,
    pub pgid: u32,
    status: u32,
    _comm: [libc::c_char; 16],
    _flags: u32,
    uid: libc::uid_t,
    _gid: libc::gid_t,
    ruid: libc::uid_t,
    _rgid: libc::gid_t,
    _svuid: libc::uid_t,
    _svgid: libc::gid_t,
    _reserved: u32,
}

impl ShortProcInfo {
    pub fn is_zombie(&self) -> bool {
        const SZOMB: u32 = 5; // sys/proc.h
        self.status == SZOMB
    }
}

pub fn short_info(pid: u32) -> std::io::Result<Option<ShortProcInfo>> {
    const PROC_PIDT_SHORTBSDINFO: libc::c_int = 13;
    let mut info = ShortProcInfo::default();
    let size = std::mem::size_of_val(&info) as libc::c_int;
    // SAFETY: libproc writes this SDK layout into the supplied buffer.
    let read = unsafe {
        *libc::__error() = 0;
        libc::proc_pidinfo(
            pid as libc::c_int,
            PROC_PIDT_SHORTBSDINFO,
            0,
            (&mut info as *mut ShortProcInfo).cast(),
            size,
        )
    };
    if read == size && info.pid == pid {
        return Ok(Some(info));
    }
    match errno().raw_os_error() {
        Some(libc::ESRCH) => Ok(None),
        Some(0) | None => Err(std::io::Error::other("incomplete proc_bsdshortinfo")),
        Some(number) => Err(std::io::Error::from_raw_os_error(number)),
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
