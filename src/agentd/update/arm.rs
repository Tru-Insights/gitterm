use std::{
    fs, io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use super::{
    files::write_synced,
    paths::Paths,
    receipt::{read_json, sync_directory, UpdateLock},
    supervisor::Supervisor,
};

const ARM_FILE: &str = ".agent-update-arm.json";
const ACK_FILE: &str = ".agent-update-arm-ack.json";
pub(super) const TICK: Duration = Duration::from_millis(500);

pub(super) fn clear_first_install(lock: &UpdateLock) -> Result<()> {
    lock.remove(ARM_FILE)?;
    lock.remove(ACK_FILE)
}

#[derive(Debug, PartialEq, Eq, Clone, Serialize, Deserialize)]
pub(super) struct Arm {
    pub(super) nonce: String,
    pid: libc::pid_t,
    start: (u64, u64),
}

#[derive(Debug, Serialize, Deserialize)]
struct Acknowledgement {
    nonce: String,
    pid: libc::pid_t,
}

impl Arm {
    pub(super) fn read(root: &Path) -> Result<Option<Self>> {
        read_json(&root.join(ARM_FILE))
    }

    pub(super) fn claim(lock: &UpdateLock) -> Result<Self> {
        Self::require_unarmed(lock)?;
        let pid = std::process::id() as libc::pid_t;
        let start = start_time(pid)?.context("cannot read activator start time")?;
        let arm = Self {
            nonce: uuid::Uuid::new_v4().to_string(),
            pid,
            start,
        };
        lock.write_json(ARM_FILE, &arm)?;
        Ok(arm)
    }

    pub(super) fn has_live_activator(lock: &UpdateLock) -> Result<bool> {
        match Self::read(lock.root())? {
            Some(arm) => arm.is_live(),
            None => Ok(false),
        }
    }

    pub(super) fn require_unarmed(lock: &UpdateLock) -> Result<()> {
        if Self::has_live_activator(lock)? {
            bail!("another activator has armed the update guard");
        }
        Ok(())
    }

    fn is_live(&self) -> Result<bool> {
        Ok(start_time(self.pid)? == Some(self.start))
    }

    pub(super) fn matches(&self, root: &Path) -> Result<bool> {
        Ok(Self::read(root)?.as_ref() == Some(self))
    }

    pub(super) fn remove_if_current(&self, lock: &UpdateLock) -> Result<()> {
        if self.matches(lock.root())? {
            fs::remove_file(lock.root().join(ARM_FILE))?;
            sync_directory(lock.root())?;
        }
        Ok(())
    }

    pub(super) fn wait_for_ack(&self, paths: &Paths, supervisor: &impl Supervisor) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(30);
        let label = paths.guard_label();
        let result = (|| loop {
            {
                let lock = UpdateLock::acquire(&paths.root, Duration::from_secs(1))?;
                if !self.matches(lock.root())? {
                    bail!("guard unavailable: the update arm changed");
                }
                lock.write_json(ARM_FILE, self)?;
            }
            let kick = supervisor.kick_before(&label, deadline);
            let next_kick = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline.min(next_kick) {
                if let Some(ack) = read_json::<Acknowledgement>(&paths.root.join(ACK_FILE))? {
                    if ack.nonce == self.nonce
                        && supervisor.job(&label)?.and_then(|job| job.pid) == Some(ack.pid)
                    {
                        return Ok(());
                    }
                }
                std::thread::sleep(TICK);
            }
            if Instant::now() >= deadline {
                bail!(
                    "guard unavailable: no live acknowledgement in 30 seconds{}",
                    kick.err()
                        .map(|error| format!(" ({error:#})"))
                        .unwrap_or_default()
                );
            }
        })();
        if result.is_err() {
            let lock = UpdateLock::acquire(&paths.root, Duration::from_secs(5))?;
            self.remove_if_current(&lock)?;
        }
        result
    }

    pub(super) fn watch_and_ack(&self, root: &Path) -> Result<Option<Watch>> {
        let Some(watch) = Watch::register(self.pid)? else {
            return Ok(None);
        };
        if !self.is_live()? {
            return Ok(None);
        }
        let ack = Acknowledgement {
            nonce: self.nonce.clone(),
            pid: std::process::id() as libc::pid_t,
        };
        write_synced(&root.join(ACK_FILE), 0o600, |file| {
            serde_json::to_writer(file, &ack)?;
            Ok(())
        })?;
        Ok(Some(watch))
    }
}

fn start_time(pid: libc::pid_t) -> Result<Option<(u64, u64)>> {
    if pid <= 0 {
        return Ok(None);
    }
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: The proc info buffer is writable for size bytes.
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if read != size {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(None)
        } else {
            Err(error).with_context(|| format!("check update activator PID {pid}"))
        };
    }
    // SAFETY: proc_pidinfo initialized the full proc_bsdinfo.
    let info = unsafe { info.assume_init() };
    if info.pbi_status == libc::SZOMB {
        return Ok(None);
    }
    Ok(Some((info.pbi_start_tvsec, info.pbi_start_tvusec)))
}

pub(super) struct Watch(OwnedFd);

impl Watch {
    pub(super) fn register(pid: libc::pid_t) -> Result<Option<Self>> {
        // SAFETY: kqueue has no arguments and returns a newly owned descriptor.
        let descriptor = unsafe { libc::kqueue() };
        if descriptor == -1 {
            return Err(io::Error::last_os_error()).context("create update exit watch");
        }
        // SAFETY: Ownership of the successful kqueue descriptor transfers here.
        let queue = unsafe { OwnedFd::from_raw_fd(descriptor) };
        let event = libc::kevent {
            ident: pid as libc::uintptr_t,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: event is readable and no destination events were requested.
        let status = unsafe {
            libc::kevent(
                queue.as_raw_fd(),
                &event,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if status == -1 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(None);
            }
            return Err(error).with_context(|| format!("watch exit of update activator {pid}"));
        }
        Ok(Some(Self(queue)))
    }

    pub(super) fn exited(&self, timeout: Duration) -> Result<bool> {
        let timeout = libc::timespec {
            tv_sec: timeout.as_secs() as libc::time_t,
            tv_nsec: timeout.subsec_nanos() as libc::c_long,
        };
        let mut event = std::mem::MaybeUninit::<libc::kevent>::uninit();
        // SAFETY: event is writable, timeout is initialized, and no registration is supplied.
        let status = unsafe {
            libc::kevent(
                self.0.as_raw_fd(),
                std::ptr::null(),
                0,
                event.as_mut_ptr(),
                1,
                &timeout,
            )
        };
        match status {
            0 => Ok(false),
            1 => Ok(true),
            _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => Ok(false),
            _ => Err(io::Error::last_os_error()).context("wait for update activator exit"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reused_pid_is_not_acknowledged_and_newer_arms_are_preserved() {
        let root = tempfile::tempdir().unwrap();
        let lock = UpdateLock::try_acquire(root.path()).unwrap().unwrap();
        let current = Arm::claim(&lock).unwrap();
        let mut stale = current.clone();
        stale.start.0 -= 1;
        assert!(stale.watch_and_ack(lock.root()).unwrap().is_none());
        assert!(!lock.root().join(ACK_FILE).exists());
        assert!(Arm::claim(&lock)
            .unwrap_err()
            .to_string()
            .contains("another activator"));
        current.remove_if_current(&lock).unwrap();
        let newer = Arm::claim(&lock).unwrap();
        current.remove_if_current(&lock).unwrap();
        assert_eq!(Arm::read(lock.root()).unwrap(), Some(newer));
    }

    #[test]
    fn guard_removes_a_reused_pid_arm_without_acknowledging_it() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path().into(), "org.example.reused-pid");
        fs::create_dir_all(&paths.root).unwrap();
        let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
        let mut reused = Arm::claim(&lock).unwrap();
        reused.start.0 -= 1;
        lock.write_json(ARM_FILE, &reused).unwrap();
        drop(lock);
        let mut watched = None;
        assert!(super::super::guard::watch_arm(&paths, &mut watched).unwrap());
        assert!(Arm::read(&paths.root).unwrap().is_none());
        assert!(!paths.root.join(ACK_FILE).exists());
        assert!(!super::super::guard::watch_arm(&paths, &mut watched).unwrap());
    }

    #[test]
    fn restart_rearms_and_guard_observes_activator_exit_without_a_kick() {
        let root = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id() as libc::pid_t;
        let arm = Arm {
            nonce: "fixture".into(),
            pid,
            start: start_time(pid).unwrap().unwrap(),
        };
        let lock = UpdateLock::try_acquire(root.path()).unwrap().unwrap();
        lock.write_json(ARM_FILE, &arm).unwrap();
        drop(lock);
        let abandoned = arm.watch_and_ack(root.path()).unwrap().unwrap();
        drop(abandoned);
        let restarted = Arm::read(root.path()).unwrap().unwrap();
        let watch = restarted.watch_and_ack(root.path()).unwrap().unwrap();
        let ack = read_json::<Acknowledgement>(&root.path().join(ACK_FILE))
            .unwrap()
            .unwrap();
        assert_eq!(ack.nonce, arm.nonce);
        assert_eq!(ack.pid as u32, std::process::id());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(watch.exited(Duration::from_secs(2)).unwrap());
    }
}
