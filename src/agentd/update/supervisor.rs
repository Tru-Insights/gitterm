use std::{
    io::{Read, Seek, SeekFrom},
    path::Path,
    process::{Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};

use super::{
    arm::Watch,
    paths::{Paths, GENERATION_ENV},
};

#[derive(Debug)]
pub(super) struct Job {
    pub(super) pid: Option<i32>,
    pub(super) generation: Option<String>,
}

pub(super) trait Supervisor {
    #[cfg(not(test))]
    fn verify_update_signature(&self, paths: &Paths, staged: &Path, repair: bool) -> Result<()>;

    #[cfg(test)]
    fn verify_update_signature(&self, _: &Paths, _: &Path, _: bool) -> Result<()> {
        // The fake supervisor tests use byte fixtures to exercise guard ordering.
        Ok(())
    }

    fn job(&self, label: &str) -> Result<Option<Job>>;
    fn bootstrap(&self, plist: &Path) -> Result<()>;
    fn bootout(&self, label: &str) -> Result<()>;
    fn kick(&self, label: &str) -> Result<()>;
    fn kick_before(&self, label: &str, _deadline: Instant) -> Result<()> {
        self.kick(label)
    }
}

pub(super) struct Launchd {
    domain: String,
}

impl Launchd {
    pub(super) fn current() -> Self {
        // SAFETY: getuid has no preconditions.
        Self {
            domain: format!("gui/{}", unsafe { libc::getuid() }),
        }
    }

    fn target(&self, label: &str) -> String {
        format!("{}/{label}", self.domain)
    }

    fn command(&self, args: &[&str], timeout: Duration) -> Result<(ExitStatus, String)> {
        let mut output = tempfile::tempfile()?;
        let mut child = Command::new("/bin/launchctl")
            .env_clear()
            .args(args)
            .stdin(Stdio::null())
            .stdout(output.try_clone()?)
            .stderr(output.try_clone()?)
            .spawn()?;
        let watched = (|| -> Result<bool> {
            if let Some(watch) = Watch::register(child.id() as libc::pid_t)? {
                return watch.exited(timeout);
            }
            Ok(true)
        })();
        if !matches!(watched, Ok(true)) && child.try_wait()?.is_none() {
            child.kill()?;
            child.wait()?;
            bail!("launchctl {} did not finish: {:?}", args[0], watched.err());
        }
        let status = child.wait()?;
        output.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        const MAX: u64 = 64 * 1024;
        output.take(MAX + 1).read_to_end(&mut bytes)?;
        if bytes.len() > MAX as usize {
            bail!("launchctl {} returned too much output", args[0]);
        }
        Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
    }

    fn checked(&self, args: &[&str], timeout: Duration) -> Result<()> {
        let (status, output) = self.command(args, timeout)?;
        if !status.success() {
            bail!("launchctl {} failed ({status}): {}", args[0], output.trim());
        }
        Ok(())
    }
}

const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);

impl Supervisor for Launchd {
    fn verify_update_signature(&self, paths: &Paths, staged: &Path, repair: bool) -> Result<()> {
        // Arming is synchronous. Keep its signing subprocesses bounded even
        // when called without an ambient runtime.
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?
                        .block_on(async {
                            let requirement =
                                super::activation::update_signing_requirement(paths, repair)
                                    .await?;
                            super::package::verify_signature(staged, requirement.as_deref()).await
                        })
                })
                .join()
                .map_err(|_| anyhow::anyhow!("the update signature check stopped unexpectedly"))?
        })
    }

    fn job(&self, label: &str) -> Result<Option<Job>> {
        let (status, output) = self.command(&["print", &self.target(label)], COMMAND_TIMEOUT)?;
        if status.code() == Some(113) {
            return Ok(None);
        }
        if !status.success() {
            bail!(
                "launchctl print {label} failed ({status}): {}",
                output.trim()
            );
        }
        let pid = output.lines().find_map(|line| {
            line.trim()
                .strip_prefix("pid = ")
                .and_then(|pid| pid.parse().ok())
        });
        let generation = output.lines().find_map(|line| {
            let (key, value) = line.trim().split_once(" => ")?;
            (key == GENERATION_ENV).then(|| value.to_owned())
        });
        Ok(Some(Job { pid, generation }))
    }

    fn bootstrap(&self, plist: &Path) -> Result<()> {
        self.checked(
            &[
                "bootstrap",
                &self.domain,
                plist.to_str().context("non-UTF8 launch agent path")?,
            ],
            COMMAND_TIMEOUT,
        )
    }

    fn bootout(&self, label: &str) -> Result<()> {
        self.checked(&["bootout", &self.target(label)], COMMAND_TIMEOUT)
    }

    fn kick(&self, label: &str) -> Result<()> {
        self.checked(&["kickstart", &self.target(label)], COMMAND_TIMEOUT)
    }

    fn kick_before(&self, label: &str, deadline: Instant) -> Result<()> {
        self.checked(
            &["kickstart", &self.target(label)],
            COMMAND_TIMEOUT.min(deadline.saturating_duration_since(Instant::now())),
        )
    }
}
