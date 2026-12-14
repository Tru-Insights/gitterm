use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io,
};

type Pid = libc::pid_t;

pub(super) const MARKER_ENV: &str = "GITTERM_V6_WORKER_ATTEMPT";

#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod macos;
#[cfg(target_os = "macos")]
pub(in crate::agentd) use macos::checkout_process;
#[cfg(target_os = "macos")]
use macos::Environment;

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
    pub(super) guard: Pid,
    seen: HashMap<Pid, Option<u64>>,
    pub(super) groups: BTreeMap<u32, Option<u64>>,
    pub(super) tracking_failed: bool,
}

impl TrackedGroups {
    pub(super) fn new(guard: Pid) -> Self {
        Self {
            guard,
            seen: HashMap::new(),
            groups: BTreeMap::new(),
            tracking_failed: false,
        }
    }

    pub(super) fn scan(&mut self, provider: Pid, marker: Option<&str>) -> io::Result<Snapshot> {
        let result = (|| {
            let (processes, marked) = match marker {
                Some(marker) => snapshot_with_marker(marker)?,
                None => (snapshot(None)?, HashSet::new()),
            };
            let owned = self.track(&processes, &marked);
            reap_orphans(&processes, self.guard, provider);
            Ok(owned)
        })();
        self.tracking_failed |= result.is_err();
        result
    }

    fn track(&mut self, processes: &[Process], marked: &HashSet<Pid>) -> Snapshot {
        let mut children = HashMap::<_, Vec<_>>::new();
        let mut live_groups = HashSet::new();
        let mut leaders = HashMap::new();
        let mut queue = Vec::new();
        for process in processes {
            if process.pid == self.guard {
                continue;
            }
            if process.live {
                live_groups.insert(process.group);
            }
            if process.pid == process.group {
                leaders.insert(process.group, process.birth);
            }
            if process.birth.is_none() && self.seen.get(&process.pid).is_some_and(Option::is_some) {
                self.tracking_failed = true;
            }
            if process.parent == self.guard
                || process.session == self.guard
                || marked.contains(&process.pid)
                || (process.birth.is_some() && self.seen.get(&process.pid) == Some(&process.birth))
            {
                queue.push(process);
            }
            children.entry(process.parent).or_default().push(process);
        }
        self.groups.retain(|&group, birth| {
            let leader = leaders.get(&(group as Pid)).copied().flatten();
            live_groups.contains(&(group as Pid))
                && !matches!((*birth, leader), (Some(old), Some(now)) if old != now)
        });
        let mut seen = HashMap::new();
        let mut owned = Vec::new();
        while let Some(process) = queue.pop() {
            if seen.insert(process.pid, process.birth).is_some() {
                continue;
            }
            if process.live {
                owned.push(*process);
                if process.group > 1 && process.group != self.guard {
                    let birth = self.groups.entry(process.group as u32).or_default();
                    if birth.is_none() {
                        *birth = leaders.get(&process.group).copied().flatten();
                    }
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
        let clear = owned.is_empty() && self.groups.is_empty();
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
    pub(super) fn signal(&self, guard: Option<Pid>, signal: libc::c_int) -> io::Result<()> {
        let mut signalled = HashSet::new();
        for process in &self.owned {
            if process.birth.is_none() || signalled.contains(&process.group) {
                continue;
            }
            // A surviving member witnesses the group's identity even after
            // its leader exits. Never signal on a remembered group ID alone.
            if !process_info(process.pid)?.is_some_and(|current| {
                current.live
                    && current.birth == process.birth
                    && (guard.is_none()
                        || (current.group == process.group && current.session == process.session))
            }) {
                continue;
            }
            // A detached process could share a group with unrelated processes.
            let result = if Some(process.session) == guard
                && Some(process.group) != guard
                && process.group > 1
            {
                signalled.insert(process.group);
                unsafe { libc::killpg(process.group, signal) }
            } else {
                unsafe { libc::kill(process.pid, signal) }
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

pub(in crate::agentd) fn marker_has_live_members(marker: &str) -> io::Result<bool> {
    Ok(!snapshot_with_marker(marker)?.1.is_empty())
}

pub(in crate::agentd) fn stop_marked_workers(
    marker: &str,
    attempted: &mut bool,
) -> io::Result<bool> {
    let (processes, marked) = snapshot_with_marker(marker)?;
    if marked.is_empty() {
        return Ok(false);
    }
    // With no guard, signal only the birth-checked PIDs that exposed the marker.
    let mut survivors = Snapshot {
        owned: other_marked_workers(processes, &marked)?,
        clear: false,
    };
    if survivors.owned.is_empty() {
        return Ok(true);
    }
    *attempted = true;
    survivors.signal(None, libc::SIGTERM)?;
    let deadline = super::Instant::now() + super::GRACE;
    while !survivors.owned.is_empty() {
        let mut live = Vec::new();
        for process in survivors.owned {
            if process_info(process.pid)?
                .is_some_and(|current| current.live && current.birth == process.birth)
            {
                live.push(process);
            }
        }
        survivors.owned = live;
        let remaining = deadline.saturating_duration_since(super::Instant::now());
        if remaining.is_zero() {
            survivors.signal(None, libc::SIGKILL)?;
            break;
        }
        if !survivors.owned.is_empty() {
            std::thread::sleep(remaining.min(super::EXIT_POLL));
        }
    }
    Ok(true)
}

fn other_marked_workers(
    processes: Vec<Process>,
    marked: &HashSet<Pid>,
) -> io::Result<Vec<Process>> {
    let mut protected = HashSet::from([unsafe { libc::getpid() }]);
    let mut parent = unsafe { libc::getppid() };
    while parent > 1 && protected.insert(parent) {
        // The parent chain may cross users and is not limited to the marker snapshot.
        let process = process_info(parent)?
            .ok_or_else(|| io::Error::other("agent ancestor disappeared during worker recovery"))?;
        parent = process.parent;
    }
    Ok(processes
        .into_iter()
        .filter(|process| marked.contains(&process.pid) && !protected.contains(&process.pid))
        .collect())
}

fn snapshot_with_marker(marker: &str) -> io::Result<(Vec<Process>, HashSet<Pid>)> {
    let mut env = Environment::new(marker)?;
    let processes = snapshot(Some(&mut env))?;
    let mut marked = HashSet::new();
    for process in &processes {
        if !process.live || !env.contains_marker(process.pid)? {
            continue;
        }
        if let Some(now) = process_info(process.pid)?.filter(|now| now.live) {
            if now.birth.is_none() {
                return Err(io::Error::other(format!(
                    "cannot verify birth of marked worker PID {}",
                    process.pid
                )));
            }
            if now.birth == process.birth {
                marked.insert(process.pid);
            }
        }
    }
    Ok((processes, marked))
}

#[cfg(target_os = "linux")]
struct Environment(String);

#[cfg(target_os = "linux")]
impl Environment {
    fn new(marker: &str) -> io::Result<Self> {
        Ok(Self(format!("{MARKER_ENV}={marker}")))
    }

    fn contains_marker(&mut self, pid: Pid) -> io::Result<bool> {
        use std::os::unix::fs::MetadataExt;
        let path = format!("/proc/{pid}/environ");
        let read_env = || -> io::Result<Option<Vec<u8>>> {
            if std::fs::metadata(&path)?.uid() != unsafe { libc::geteuid() } {
                return Ok(None);
            }
            std::fs::read(path).map(Some)
        };
        match read_env() {
            Ok(None) => Ok(false),
            Ok(Some(env)) => Ok(env
                .split(|&byte| byte == 0)
                .any(|entry| entry == self.0.as_bytes())),
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ENOENT | libc::ESRCH | libc::EPERM | libc::EACCES)
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }
}

pub(in crate::agentd) fn session_has_live_members(sid: u32) -> Result<bool, String> {
    if sid <= 1 || sid > Pid::MAX as u32 {
        return Err(format!("invalid worker session ID {sid}"));
    }
    snapshot(None)
        .map(|processes| {
            processes
                .iter()
                .any(|process| process.live && process.session == sid as Pid)
        })
        .map_err(|error| format!("inspect worker session {sid}: {error}"))
}

fn snapshot(mut environment: Option<&mut Environment>) -> io::Result<Vec<Process>> {
    let mut processes = Vec::new();
    for pid in process_ids()?.into_iter().filter(|&pid| pid > 1) {
        match process_info(pid) {
            Ok(process) => processes.extend(process),
            Err(error) if cfg!(target_os = "macos") => {
                super::log(format_args!(
                    "[worker inspection] proc_pidinfo({pid}, PROC_PIDTBSDINFO): {error}"
                ));
                if let Some(env) = environment.as_deref_mut() {
                    if env.contains_marker(pid)? {
                        return Err(io::Error::other(format!(
                            "cannot inspect marked worker PID {pid}: {error}"
                        )));
                    }
                }
            }
            Err(error) => return Err(error),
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
    fn recovery_excludes_the_agent_and_its_ancestors_from_signals() {
        let current = unsafe { libc::getpid() };
        let parent = unsafe { libc::getppid() };
        assert!(parent > 1);
        let grandparent = process_info(parent).unwrap().unwrap().parent;
        let process = |pid| Process {
            pid,
            parent: 0,
            group: 0,
            session: 0,
            birth: Some(1),
            live: true,
        };
        let other = Pid::MAX;
        let candidates = [current, parent, grandparent, other];
        assert_eq!(
            other_marked_workers(
                candidates
                    .into_iter()
                    .filter(|&pid| pid > 1)
                    .map(process)
                    .collect(),
                &candidates.into_iter().collect()
            )
            .unwrap()
            .into_iter()
            .map(|process| process.pid)
            .collect::<Vec<_>>(),
            [other]
        );
    }

    #[test]
    fn marked_worker_gets_term_before_kill() {
        use std::{
            io::{BufRead, BufReader},
            os::unix::process::{CommandExt, ExitStatusExt},
            process::{Command, Stdio},
        };

        for (trap, expected_signal) in [("exit 0", None), ("", Some(libc::SIGKILL))] {
            let marker = uuid::Uuid::new_v4().to_string();
            let mut shell = Command::new(if cfg!(target_os = "macos") {
                "/bin/zsh"
            } else {
                "/bin/sh"
            });
            shell
                .arg0(format!("/gitterm-worker/{marker}/zsh"))
                .env(MARKER_ENV, &marker)
                .args([
                    "-fc",
                    "trap \"$1\" TERM; printf 'ready\\n'; while :; do /bin/sleep 0.05; done",
                    "worker",
                    trap,
                ])
                .stdout(Stdio::piped());
            let mut child = shell.spawn().unwrap();
            let mut ready = String::new();
            BufReader::new(child.stdout.take().unwrap())
                .read_line(&mut ready)
                .unwrap();
            let started = Instant::now();
            let mut attempted = false;
            let stopped = stop_marked_workers(&marker, &mut attempted);
            let exited = {
                let deadline = Instant::now() + std::time::Duration::from_secs(1);
                loop {
                    if let Some(status) = child.try_wait().unwrap() {
                        break Some(status);
                    }
                    if Instant::now() >= deadline {
                        child.kill().unwrap();
                        child.wait().unwrap();
                        break None;
                    }
                    std::thread::sleep(super::super::EXIT_POLL);
                }
            };
            assert_eq!(ready, "ready\n");
            assert!(stopped.unwrap());
            assert!(attempted);
            let status = exited.expect("marked fixture worker remained alive");
            assert_eq!(status.signal(), expected_signal);
            if expected_signal.is_none() {
                assert!(status.success());
            } else {
                assert!(started.elapsed() >= super::super::GRACE);
            }
        }
    }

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
        let marked = HashSet::new();
        assert_eq!(tracked.track(&[child, provider], &marked).owned.len(), 2);
        assert_eq!(
            tracked.groups,
            BTreeMap::from([(20, Some(1)), (30, Some(2))])
        );
        let orphan = Process { parent: 1, ..child };
        let snapshot = tracked.track(&[orphan], &marked);
        assert_eq!(snapshot.owned[0].pid, child.pid);
        assert!(!snapshot.clear);
        assert_eq!(tracked.groups, BTreeMap::from([(30, Some(2))]));
        let reused = Process {
            birth: Some(3),
            ..orphan
        };
        let snapshot = tracked.track(&[reused], &marked);
        assert!(snapshot.owned.is_empty());
        assert!(snapshot.clear);
        assert!(tracked.groups.is_empty());
    }

    /// Claude Code runs the setuid `/bin/ps` for its own process checks, and a
    /// worker's descendants exit between scans. Neither is a tracking failure.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_descendant_that_execs_setuid_or_exits_is_still_tracked() {
        use std::{
            io::Write,
            process::{Command, Stdio},
        };

        fn libproc_denies(pid: Pid) -> bool {
            let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
            let size = std::mem::size_of_val(&info) as libc::c_int;
            let read = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    (&mut info as *mut libc::proc_bsdinfo).cast(),
                    size,
                )
            };
            read != size && io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        }

        let mut tracked = TrackedGroups::new(unsafe { libc::getpid() });
        let mut child = Command::new("/bin/sh")
            .args(["-c", "read -r go; exec /usr/bin/top -l 30 -s 1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id() as Pid;
        let owned = |snapshot: &Snapshot| {
            snapshot
                .owned
                .iter()
                .find(|process| process.pid == pid)
                .map(|process| process.birth)
        };
        let birth = owned(&tracked.scan(pid, None).unwrap()).expect("child is owned");
        assert!(birth.is_some());
        writeln!(child.stdin.as_mut().unwrap(), "go").unwrap();
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while !libproc_denies(pid) {
            assert!(
                Instant::now() < deadline,
                "/usr/bin/top did not exec setuid"
            );
            std::thread::sleep(super::super::EXIT_POLL);
        }
        let after_exec = tracked.scan(pid, None);
        // Exit, then a zombie that nobody has reaped yet.
        child.kill().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        let zombie = tracked.scan(pid, None);
        child.wait().unwrap();
        let reaped = tracked.scan(pid, None);
        assert!(!tracked.tracking_failed, "tracking failed");
        assert_eq!(owned(&after_exec.unwrap()), Some(birth));
        assert_eq!(owned(&zombie.unwrap()), None);
        assert_eq!(owned(&reaped.unwrap()), None);
    }

    #[test]
    fn native_scan_uses_the_same_birth_as_launch_identity() {
        let pid = std::process::id();
        let expected = gitterm_core::worker_process::capture_identity(pid).unwrap();
        let mut tracked = TrackedGroups::new(pid as Pid);
        let mut steady = std::time::Duration::ZERO;
        let mut drain = std::time::Duration::ZERO;
        let mut count = 0;
        let marker = uuid::Uuid::new_v4().to_string();
        let unmarked = HashSet::new();
        for _ in 0..32 {
            let start = Instant::now();
            let processes = snapshot(None).unwrap();
            tracked.track(&processes, &unmarked);
            steady += start.elapsed();
            count = processes.len();
            let current = processes
                .iter()
                .find(|process| process.pid == pid as Pid)
                .unwrap();
            assert_eq!(current.birth.unwrap().to_string(), expected.birth);
            assert!(current.live);
            let start = Instant::now();
            let (processes, marked) = snapshot_with_marker(&marker).unwrap();
            assert!(marked.is_empty());
            tracked.track(&processes, &marked);
            drain += start.elapsed();
        }
        eprintln!(
            "worker scan ({count} processes), 32 samples: steady {:?}, drain with marker {:?}",
            steady / 32,
            drain / 32,
        );
        #[cfg(target_os = "macos")]
        {
            let folder = tempfile::tempdir().unwrap();
            let start = Instant::now();
            for _ in 0..32 {
                assert!(checkout_process(folder.path()).unwrap().is_none());
            }
            eprintln!(
                "worker cwd sweep ({count} processes), 32 samples: {:?}",
                start.elapsed() / 32
            );
        }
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
