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
    let Some(info) = bsd_info(pid)? else {
        return Ok(None);
    };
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
        start_us: birth(&info),
    }))
}

fn birth(info: &libc::proc_bsdinfo) -> i64 {
    info.pbi_start_tvsec as i64 * 1_000_000 + info.pbi_start_tvusec as i64
}

const SZOMB: u32 = 5; // sys/proc.h

/// Native PID, parent, group, and start time used by the headless guard.
pub struct GuardProcessInfo {
    pub parent: u32,
    pub group: u32,
    pub birth: Option<u64>,
    pub live: bool,
}

pub fn guard_process_info(pid: u32) -> std::io::Result<Option<GuardProcessInfo>> {
    match bsd_info(pid) {
        Ok(info) => Ok(info.map(|info| GuardProcessInfo {
            parent: info.pbi_ppid,
            group: info.pbi_pgid,
            birth: Some(birth(&info) as u64),
            live: info.pbi_status != SZOMB,
        })),
        // A setuid process can retain our real UID while libproc denies its
        // birth stamp. Preserve its parent and group for ownership detection.
        Err(error) if error.raw_os_error() == Some(libc::EPERM) => {
            Ok(short_info(pid)?.map(|info| GuardProcessInfo {
                parent: info.ppid,
                group: info.pgid,
                birth: None,
                live: !info.is_zombie(),
            }))
        }
        Err(error) => Err(error),
    }
}

fn bsd_info(pid: u32) -> std::io::Result<Option<libc::proc_bsdinfo>> {
    // SAFETY: proc_bsdinfo is plain data; zeroed is a valid value.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` is `size` bytes and the flavor writes that struct.
    let n = unsafe {
        *libc::__error() = 0;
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
    Ok(Some(info))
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
    match bsd_info(pid) {
        Err(error) if error.raw_os_error() == Some(libc::EPERM) => {
            // Short BSD info is readable across UIDs even when obtaining the
            // birth stamp is denied. A bare EPERM has no reuse authority.
            let uid = unsafe { libc::geteuid() };
            match short_info(pid) {
                Ok(Some(short)) if short.uid != uid && short.ruid != uid => return Ok(Some(false)),
                Ok(Some(short)) if short.is_zombie() => return Ok(None),
                Ok(None) => return Ok(None),
                _ => {}
            }
            Err(format!(
                "cannot verify ownership of worker PID {pid}: {error}"
            ))
        }
        Ok(Some(info)) if birth_stamp_matches(&info, birth) && info.pbi_status == SZOMB => Ok(None),
        Ok(info) => Ok(info.map(|info| birth_stamp_matches(&info, birth))),
        Err(error) => Err(format!("proc_pidinfo({pid}, PROC_PIDTBSDINFO): {error}")),
    }
}

fn birth_stamp_matches(info: &libc::proc_bsdinfo, expected: &str) -> bool {
    birth(info).to_string() == expected
}

/// The Darwin SDK's `struct proc_bsdshortinfo` in sys/proc_info.h.
/// The root workspace's libc version has no bindings for this flavor.
#[repr(C)]
#[derive(Default)]
pub struct ShortProcInfo {
    pid: u32,
    ppid: u32,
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

pub fn group_has_live_members(pgid: u32, uid: Option<libc::uid_t>) -> std::io::Result<bool> {
    let mut pids = vec![0 as libc::pid_t; 64];
    loop {
        let bytes = std::mem::size_of_val(pids.as_slice()) as libc::c_int;
        // libproc uses zero for both errors and empty groups.
        let count = unsafe {
            *libc::__error() = 0;
            libc::proc_listpgrppids(pgid as libc::pid_t, pids.as_mut_ptr().cast(), bytes)
        };
        if count == 0 {
            let error = errno();
            return match error.raw_os_error() {
                Some(0) | Some(libc::ESRCH) | None => Ok(false),
                _ => Err(error),
            };
        }
        if count < 0 {
            return Err(errno());
        }
        let count = count as usize;
        if count >= pids.len() {
            if pids.len() >= 1 << 16 {
                return Err(std::io::Error::other("too many worker group members"));
            }
            pids.resize(pids.len() * 2, 0);
            continue;
        }
        for &pid in &pids[..count] {
            if pid > 0
                && short_info(pid as u32)?.is_some_and(|info| {
                    info.pgid == pgid
                        && !info.is_zombie()
                        && uid.is_none_or(|uid| info.uid == uid || info.ruid == uid)
                })
            {
                return Ok(true);
            }
        }
        return Ok(false);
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
    fn short_bsd_layout_matches_the_darwin_sdk() {
        use std::mem::{offset_of, size_of};
        assert_eq!(size_of::<ShortProcInfo>(), 64);
        assert_eq!(offset_of!(ShortProcInfo, pid), 0);
        assert_eq!(offset_of!(ShortProcInfo, pgid), 8);
        assert_eq!(offset_of!(ShortProcInfo, status), 12);
        assert_eq!(offset_of!(ShortProcInfo, uid), 36);
        assert_eq!(offset_of!(ShortProcInfo, ruid), 44);
    }

    #[test]
    fn another_users_process_is_not_a_recorded_launch() {
        // PID 1 is launchd. The protected lookup must fail for this unprivileged worker.
        assert_eq!(
            info_or_errno(1).unwrap_err().raw_os_error(),
            Some(libc::EPERM)
        );
        let short = short_info(1).unwrap().expect("launchd short BSD info");
        assert_eq!((short.pid, short.uid, short.ruid), (1, 0, 0));
        assert!(!short.is_zombie());
        let identity = super::super::LaunchIdentity {
            pid: 1,
            birth: "1".into(),
        };
        assert_eq!(
            super::super::recorded_launch_matches(&identity),
            Ok(Some(false))
        );
        assert_eq!(super::super::recorded_launch_is_live(&identity), Ok(false));
        assert_eq!(recorded_launch_info(1).unwrap(), None);
        let me = recorded_launch_info(std::process::id()).unwrap().unwrap();
        assert_eq!(me.pid, std::process::id());
    }
}
