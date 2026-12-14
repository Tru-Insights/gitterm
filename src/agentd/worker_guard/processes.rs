use std::{
    collections::{BTreeSet, HashMap, HashSet},
    io,
};

type Pid = libc::pid_t;

#[derive(Clone, Copy)]
struct Process {
    pid: Pid,
    parent: Pid,
    group: Pid,
    session: Pid,
    birth: Option<u64>,
    live: bool,
}

pub(super) struct TrackedGroups {
    guard: Pid,
    seen: HashMap<Pid, Option<u64>>,
    groups: BTreeSet<u32>,
    pub(super) tracking_failed: bool,
}

impl TrackedGroups {
    pub(super) fn new(guard: Pid) -> Self {
        Self {
            guard,
            seen: HashMap::new(),
            groups: BTreeSet::new(),
            tracking_failed: false,
        }
    }

    pub(super) fn into_groups(self) -> Vec<u32> {
        self.groups.into_iter().collect()
    }

    pub(super) fn groups_drained(&self) -> Result<bool, String> {
        for &group in &self.groups {
            if group != self.guard as u32
                && gitterm_core::worker_process::recorded_group_is_live(group)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn scan(&mut self, provider: Pid, draining: bool) -> io::Result<Snapshot> {
        match snapshot() {
            Ok(processes) => {
                let owned = self.track(&processes, draining);
                reap_orphans(&processes, self.guard, provider);
                Ok(owned)
            }
            Err(error) => {
                self.tracking_failed = true;
                Err(error)
            }
        }
    }

    fn track(&mut self, processes: &[Process], draining: bool) -> Snapshot {
        let mut children = HashMap::<_, Vec<_>>::new();
        let mut queue = Vec::new();
        for process in processes {
            if process.pid == self.guard {
                continue;
            }
            if process.birth.is_none() && self.seen.get(&process.pid).is_some_and(Option::is_some) {
                self.tracking_failed = true;
            }
            if process.parent == self.guard
                || process.session == self.guard
                || (process.birth.is_some() && self.seen.get(&process.pid) == Some(&process.birth))
            {
                queue.push(process);
            }
            children.entry(process.parent).or_default().push(process);
        }
        let mut seen = HashMap::new();
        let mut owned = Vec::new();
        while let Some(process) = queue.pop() {
            if seen.insert(process.pid, process.birth).is_some() {
                continue;
            }
            if process.live {
                owned.push(*process);
                if process.group > 1 {
                    self.groups.insert(process.group as u32);
                }
            }
            if let Some(birth) = process.birth {
                if let Some(children) = children.remove(&process.pid) {
                    queue.extend(
                        children
                            .into_iter()
                            .filter(|child| child.birth.is_none_or(|start| start >= birth)),
                    );
                }
            } else {
                self.tracking_failed = true;
            }
        }
        self.seen = seen;
        let clear = draining
            && owned.is_empty()
            && !processes.iter().any(|process| {
                // The guard itself is the only member allowed to survive its drain.
                process.pid != self.guard
                    && process.live
                    && self.groups.contains(&(process.group as u32))
            });
        Snapshot { owned, clear }
    }
}

#[cfg(target_os = "linux")]
fn reap_orphans(processes: &[Process], guard: Pid, provider: Pid) {
    // Keep the provider's status for Child::try_wait.
    for process in processes {
        if process.parent == guard && process.pid != provider && !process.live {
            unsafe { libc::waitpid(process.pid, std::ptr::null_mut(), libc::WNOHANG) };
        }
    }
}

#[cfg(target_os = "macos")]
fn reap_orphans(_: &[Process], _: Pid, _: Pid) {}

pub(super) struct Snapshot {
    owned: Vec<Process>,
    pub(super) clear: bool,
}

impl Snapshot {
    pub(super) fn signal(&self, guard: Pid, signal: libc::c_int) -> io::Result<()> {
        let mut signalled = HashSet::new();
        for process in &self.owned {
            if process.birth.is_none() || signalled.contains(&process.group) {
                continue;
            }
            // A surviving member witnesses the group's identity even after
            // its leader exits. Never signal on a remembered group ID alone.
            if !process_info(process.pid)?.is_some_and(|current| {
                current.live && current.birth == process.birth && current.group == process.group
            }) {
                continue;
            }
            let result = if process.group == guard || process.group <= 1 {
                unsafe { libc::kill(process.pid, signal) }
            } else {
                signalled.insert(process.group);
                unsafe { libc::killpg(process.group, signal) }
            };
            if result == -1 {
                let error = io::Error::last_os_error();
                // XNU can report EPERM if the group became all zombies. The
                // next snapshot must still prove the group has drained.
                if !matches!(error.raw_os_error(), Some(libc::ESRCH | libc::EPERM)) {
                    return Err(error);
                }
            }
        }
        Ok(())
    }
}

pub(in crate::agentd) fn session_has_live_members(sid: u32) -> Result<bool, String> {
    if sid <= 1 || sid > Pid::MAX as u32 {
        return Err(format!("invalid worker session ID {sid}"));
    }
    snapshot()
        .map(|processes| {
            processes
                .iter()
                .any(|process| process.live && process.session == sid as Pid)
        })
        .map_err(|error| format!("inspect worker session {sid}: {error}"))
}

fn snapshot() -> io::Result<Vec<Process>> {
    let mut processes = Vec::new();
    for pid in process_ids()? {
        if pid > 1 {
            processes.extend(process_info(pid)?);
        }
    }
    Ok(processes)
}

#[cfg(target_os = "macos")]
fn process_ids() -> io::Result<Vec<Pid>> {
    // Worker descendants inherit the guard's real UID. Leave other users'
    // processes out of the snapshot, since macOS may hide their BSD details.
    const PROC_RUID_ONLY: libc::c_uint = 5;
    let uid = unsafe { libc::getuid() };
    let mut pids = vec![0; 2048];
    loop {
        let bytes = std::mem::size_of_val(pids.as_slice()) as libc::c_int;
        let written =
            unsafe { libc::proc_listpids(PROC_RUID_ONLY, uid, pids.as_mut_ptr().cast(), bytes) };
        if written <= 0 {
            return Err(io::Error::last_os_error());
        }
        let count = written as usize / std::mem::size_of::<Pid>();
        if count < pids.len() {
            pids.truncate(count);
            return Ok(pids);
        }
        pids.resize(pids.len() * 2, 0);
    }
}

#[cfg(target_os = "macos")]
fn process_info(pid: Pid) -> io::Result<Option<Process>> {
    Ok(
        gitterm_core::worker_process::macos::guard_process_info(pid as u32)?.map(|info| Process {
            pid,
            parent: info.parent as Pid,
            group: info.group as Pid,
            session: unsafe { libc::getsid(pid) },
            birth: info.birth,
            live: info.live,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn a_reparented_descendant_keeps_ownership_only_for_the_same_birth() {
        let guard = 10;
        let provider = Process {
            pid: 20,
            parent: guard,
            group: 20,
            session: guard,
            birth: Some(1),
            live: true,
        };
        let child = Process {
            pid: 30,
            parent: provider.pid,
            group: 30,
            session: 30,
            birth: Some(2),
            live: true,
        };
        let mut tracked = TrackedGroups::new(guard);
        assert_eq!(tracked.track(&[child, provider], false).owned.len(), 2);
        let orphan = Process { parent: 1, ..child };
        let snapshot = tracked.track(&[orphan], true);
        assert_eq!(snapshot.owned[0].pid, child.pid);
        assert!(!snapshot.clear);
        let reused = Process {
            birth: Some(3),
            ..orphan
        };
        let snapshot = tracked.track(&[reused], true);
        assert!(snapshot.owned.is_empty());
        assert!(!snapshot.clear);
        assert!(tracked.track(&[], true).clear);
        assert_eq!(tracked.into_groups(), vec![20, 30]);
    }

    #[test]
    fn native_scan_uses_the_same_birth_as_launch_identity() {
        let pid = std::process::id();
        let expected = gitterm_core::worker_process::capture_identity(pid).unwrap();
        let mut tracked = TrackedGroups::new(pid as Pid);
        let start = Instant::now();
        let mut count = 0;
        for _ in 0..32 {
            let processes = snapshot().unwrap();
            count = processes.len();
            let current = processes
                .iter()
                .find(|process| process.pid == pid as Pid)
                .unwrap();
            assert_eq!(current.birth.unwrap().to_string(), expected.birth);
            assert!(current.live);
            tracked.track(&processes, false);
        }
        eprintln!(
            "worker scan ({count} processes): {:?} average over 32 scans",
            start.elapsed() / 32
        );
    }
}

#[cfg(target_os = "linux")]
fn process_ids() -> io::Result<Vec<Pid>> {
    let mut pids = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        if let Some(pid) = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        {
            pids.push(pid);
        }
    }
    Ok(pids)
}

#[cfg(target_os = "linux")]
fn process_info(pid: Pid) -> io::Result<Option<Process>> {
    let line = match std::fs::read(format!("/proc/{pid}/stat")) {
        Ok(line) => line,
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            return Ok(None)
        }
        Err(error) => return Err(error),
    };
    // proc_pid_stat(5): the name can contain spaces, parentheses and non-UTF-8 bytes.
    let fields = line
        .windows(2)
        .rposition(|pair| pair == b") ")
        .and_then(|end| std::str::from_utf8(&line[end + 2..]).ok())
        .ok_or_else(|| io::Error::other(format!("invalid process stat for PID {pid}")))?;
    let mut fields = fields.split_whitespace();
    let live = !matches!(fields.next(), Some("Z" | "X"));
    let mut id = || fields.next()?.parse().ok();
    let process = (|| {
        Some(Process {
            pid,
            live,
            parent: id()?,
            group: id()?,
            session: id()?,
            birth: Some(fields.nth(15)?.parse().ok()?),
        })
    })();
    process
        .map(Some)
        .ok_or_else(|| io::Error::other(format!("incomplete process stat for PID {pid}")))
}
