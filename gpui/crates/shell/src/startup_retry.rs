use std::{ffi::OsString, path::PathBuf, time::Duration};

use gpui::{App, Global, Task};

pub(crate) const TITLE: &str = "Waiting for the GitTerm agent";
pub(crate) const WAITING: &str = "GitTerm will open by itself when the agent is ready.";
pub(crate) const RETRY: &str = "Retry when the agent is ready.";
pub(crate) const SPENT: &str = "--startup-auto-retried";
pub(crate) const CHAIN: &str = "--startup-retry-chain=";

/// GPUI fixes its restart arguments at launch. The randomly named marker is
/// written only for a successful automatic retry and consumed on relaunch.
pub(crate) struct RestartChain(pub(crate) Option<PathBuf>);
impl Global for RestartChain {}

#[cfg(target_os = "macos")]
fn marker_dir() -> Option<PathBuf> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _};
    let name = libc::_CS_DARWIN_USER_TEMP_DIR;
    // confstr reports the buffer length including the terminating NUL.
    let len = unsafe { libc::confstr(name, std::ptr::null_mut(), 0) };
    if len == 0 {
        return None;
    }
    let mut path = vec![0; len];
    let len = unsafe { libc::confstr(name, path.as_mut_ptr().cast(), path.len()) };
    let path = path.get(..len.checked_sub(1)?)?;
    let path = PathBuf::from(OsStr::from_bytes(path));
    path.is_absolute().then_some(path)
}

#[cfg(not(target_os = "macos"))]
fn marker_dir() -> Option<PathBuf> {
    Some(std::env::temp_dir())
}

fn marker(id: uuid::Uuid) -> Option<PathBuf> {
    Some(marker_dir()?.join(format!("gitterm-v6-startup-{id}")))
}

pub(crate) fn configure() -> (RestartChain, Vec<OsString>) {
    configure_from(std::env::args_os().skip(1))
}

#[allow(clippy::disallowed_methods, reason = "client-owned: W16")]
pub(crate) fn configure_from(
    args: impl Iterator<Item = OsString>,
) -> (RestartChain, Vec<OsString>) {
    let mut spent = false;
    let mut args: Vec<_> = args
        .filter(|arg| {
            if arg == SPENT {
                spent = true;
                return false;
            }
            if let Some(id) = arg.to_str().and_then(|arg| arg.strip_prefix(CHAIN)) {
                if let Ok(id) = id.parse()
                    && let Some(path) = marker(id)
                {
                    spent |= std::fs::remove_file(path).is_ok();
                }
                return false;
            }
            arg != "--restart-normally"
        })
        .collect();
    args.push("--restart-normally".into());
    if spent {
        args.push(SPENT.into());
        (RestartChain(None), args)
    } else {
        let id = uuid::Uuid::new_v4();
        args.push(format!("{CHAIN}{id}").into());
        (RestartChain(marker(id)), args)
    }
}

pub(crate) fn auto_restart_marker(cx: &App) -> Option<PathBuf> {
    cx.try_global::<RestartChain>()?.0.clone()
}

pub(crate) fn already_restarted(cx: &App) -> bool {
    cx.try_global::<RestartChain>()
        .is_some_and(|chain| chain.0.is_none())
}

#[allow(clippy::disallowed_methods, reason = "client-owned: W16")]
pub(crate) fn mark_restart(path: Option<PathBuf>) -> std::io::Result<()> {
    if let Some(path) = path {
        std::fs::File::create_new(path)?;
    }
    Ok(())
}

pub(crate) struct Backoff {
    next: Option<Duration>,
    pub(crate) timer: Option<Task<()>>,
}

impl Backoff {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            next: enabled.then_some(Duration::from_secs(1)),
            timer: None,
        }
    }

    pub(crate) fn take_delay(&mut self) -> Option<Duration> {
        let delay = self.next?;
        self.next = Some((delay * 2).min(Duration::from_secs(15)));
        Some(delay)
    }

    pub(crate) fn stop(&mut self) {
        self.timer.take();
        self.next = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_retry_caps_delay_and_stops_on_refusal() {
        let mut backoff = Backoff::new(true);
        for expected in [1, 2, 4, 8, 15, 15] {
            assert_eq!(backoff.take_delay(), Some(Duration::from_secs(expected)));
        }
        backoff.stop();
        assert_eq!(backoff.take_delay(), None);
    }

    #[test]
    fn startup_retry_marker_is_spent_for_the_restarted_launch_chain() {
        let (chain, args) = configure_from(["--live".into()].into_iter());
        let marker = chain.0.unwrap();
        let (manual, _) = configure_from(args.iter().cloned());
        assert!(manual.0.is_some());
        mark_restart(Some(marker.clone())).unwrap();
        let (automatic, next_args) = configure_from(args.into_iter());
        assert!(automatic.0.is_none());
        assert!(!marker.exists());
        let (subsequent, _) = configure_from(next_args.into_iter());
        assert!(subsequent.0.is_none());
        assert_eq!(Backoff::new(automatic.0.is_some()).take_delay(), None);
    }
}
