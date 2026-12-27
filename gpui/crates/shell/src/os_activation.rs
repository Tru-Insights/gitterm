use std::{
    ffi::{CStr, OsStr},
    fs, io,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};

use tokio::io::{AsyncRead, AsyncReadExt};

const LABEL: &str = "com.cree8.gitterm.v6.agent";
const LIMIT: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Installation {
    pub(super) home: PathBuf,
    plist: PathBuf,
    domain: String,
    service: String,
    uid: u32,
}

impl Installation {
    pub(super) fn new(home: PathBuf) -> Self {
        // SAFETY: getuid takes no arguments and has no preconditions.
        let uid = unsafe { libc::getuid() };
        let domain = format!("gui/{uid}");
        Self {
            plist: plist_path(&home),
            home,
            service: format!("{domain}/{LABEL}"),
            domain,
            uid,
        }
    }

    #[cfg(test)]
    pub(crate) fn scratch(home: PathBuf, label: &str) -> Self {
        let id = label
            .strip_prefix("org.example.gitterm-stage8-outage.")
            .unwrap();
        assert!(uuid::Uuid::parse_str(id).is_ok());
        let mut installed = Self::new(home);
        installed.plist.set_file_name(format!("{label}.plist"));
        installed.service = format!("{}/{label}", installed.domain);
        installed
    }

    pub(super) fn exists(&self) -> bool {
        self.plist.symlink_metadata().is_ok() && self.root().join("token").exists()
    }

    pub(super) fn root(&self) -> PathBuf {
        self.home.join(".config/gitterm-v6-agent")
    }

    pub(super) fn validate_plist(&self) -> Result<(), String> {
        let result = (|| -> Option<()> {
            let allowed = |metadata: &fs::Metadata| {
                metadata.is_file() && metadata.uid() == self.uid && metadata.mode() & 0o022 == 0
            };
            if !allowed(&fs::symlink_metadata(&self.plist).ok()?) {
                return None;
            }
            let file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&self.plist)
                .ok()?;
            if !allowed(&file.metadata().ok()?) {
                return None;
            }
            let value = plist::Value::from_reader(file).ok()?;
            let plist = value.as_dictionary()?;
            let binary = self.home.join(".local/bin/gitterm-v6-agent");
            let args = plist.get("ProgramArguments")?.as_array()?;
            let label = self.service.rsplit_once('/')?.1;
            (plist.get("Label")?.as_string()? == label
                && !plist.contains_key("Program")
                && !plist.contains_key("BundleProgram")
                && args.len() == 2
                && args[0].as_string()? == binary.to_str()?
                && args[1].as_string()? == "serve")
                .then_some(())
        })();
        result.ok_or_else(|| {
            "The agent's launchd file has been changed. Run the installer to repair it.".into()
        })
    }

    pub(super) async fn job(&self) -> Result<Job, String> {
        let (status, output) = self.run(Operation::Print).await?;
        if status.code() == Some(113) {
            return Ok(Job::Unloaded);
        }
        if !status.success() {
            return Err(format!(
                "Read the agent's launchd status: {}",
                output.trim()
            ));
        }
        parse_job(&output)
    }

    pub(super) async fn start(&self) -> Result<(), String> {
        let installation = self.clone();
        tokio::task::spawn_blocking(move || installation.validate_plist())
            .await
            .map_err(|error| error.to_string())??;
        match self.job().await? {
            Job::Running => return Ok(()),
            Job::CrashLoop(code) => {
                return Err(format!(
                    "The agent keeps failing to start (update failed). Last exit code {code}."
                ));
            }
            Job::Unloaded => {
                if let Err(error) = self.checked(Operation::Bootstrap).await {
                    match self.job().await {
                        Ok(Job::Running) => return Ok(()),
                        Ok(Job::Stopped) => (),
                        _ => return Err(error),
                    }
                }
            }
            Job::Stopped => (),
        }
        self.checked(Operation::Kickstart).await
    }

    async fn checked(&self, operation: Operation) -> Result<(), String> {
        let (status, output) = self.run(operation).await?;
        if status.success() {
            Ok(())
        } else {
            Err(format!(
                "Start failed: launchctl {status}: {}",
                output.trim()
            ))
        }
    }

    async fn run(&self, operation: Operation) -> Result<(ExitStatus, String), String> {
        run(
            Path::new("/bin/launchctl"),
            self.arguments(operation),
            Duration::from_secs(5),
        )
        .await
    }

    fn arguments(&self, operation: Operation) -> Vec<&OsStr> {
        match operation {
            Operation::Print => vec![OsStr::new("print"), self.service.as_ref()],
            Operation::Bootstrap => vec![
                OsStr::new("bootstrap"),
                self.domain.as_ref(),
                self.plist.as_os_str(),
            ],
            Operation::Kickstart => vec![OsStr::new("kickstart"), self.service.as_ref()],
        }
    }
}

#[derive(Clone, Copy)]
enum Operation {
    Print,
    Bootstrap,
    Kickstart,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Job {
    Running,
    Unloaded,
    Stopped,
    CrashLoop(i32),
}

fn parse_job(output: &str) -> Result<Job, String> {
    let field = |key| {
        output.lines().find_map(|line| {
            let (name, value) = line.trim().split_once(" = ")?;
            (name == key).then_some(value)
        })
    };
    match field("state") {
        Some("running") => return Ok(Job::Running),
        None => return Err("Read the agent's launchd status: state is missing".into()),
        _ => (),
    }
    let runs = field("runs")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let exit = field("last exit code")
        .and_then(|value| value.parse::<i32>().ok())
        .unwrap_or(0);
    Ok(if runs > 1 && exit != 0 {
        Job::CrashLoop(exit)
    } else {
        Job::Stopped
    })
}

async fn run(
    program: &Path,
    args: Vec<&OsStr>,
    timeout: Duration,
) -> Result<(ExitStatus, String), String> {
    #[allow(clippy::disallowed_methods, reason = "client-owned: launchctl")]
    #[allow(clippy::disallowed_types, reason = "client-owned: launchctl")]
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("Run launchctl: {error}"))?;
    let stdout = child.stdout.take().expect("captured stdout");
    let stderr = child.stderr.take().expect("captured stderr");
    match tokio::time::timeout(timeout, async {
        tokio::try_join!(child.wait(), capture(stdout), capture(stderr))
    })
    .await
    {
        Ok(Ok((status, mut stdout, stderr))) => {
            stdout.extend(&stderr[..stderr.len().min(LIMIT - stdout.len())]);
            Ok((status, String::from_utf8_lossy(&stdout).into_owned()))
        }
        Ok(Err(error)) => Err(format!("Read launchctl output: {error}")),
        Err(_) => {
            child
                .kill()
                .await
                .map_err(|error| format!("Stop unresponsive launchctl: {error}"))?;
            Err("Start failed: launchctl did not answer".into())
        }
    }
}

async fn capture(mut pipe: impl AsyncRead + Unpin) -> io::Result<Vec<u8>> {
    let mut captured = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let read = pipe.read(&mut buffer).await?;
        if read == 0 {
            return Ok(captured);
        }
        captured.extend(&buffer[..read.min(LIMIT - captured.len())]);
    }
}

fn plist_path(home: &Path) -> PathBuf {
    home.join(format!("Library/LaunchAgents/{LABEL}.plist"))
}

pub(crate) fn account_home() -> io::Result<PathBuf> {
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut found = std::ptr::null_mut();
    let mut storage = vec![0u8; 16384];
    // SAFETY: The buffers are valid for their stated lengths.
    let status = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            entry.as_mut_ptr(),
            storage.as_mut_ptr().cast(),
            storage.len(),
            &mut found,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status));
    }
    if found.is_null() {
        return Err(io::Error::other("the account has no home directory"));
    }
    // SAFETY: getpwuid_r returned a record whose backing buffer is still live.
    let home = unsafe { CStr::from_ptr(entry.assume_init().pw_dir) };
    let home = PathBuf::from(std::ffi::OsStr::from_bytes(home.to_bytes()));
    if !home.is_absolute() {
        return Err(io::Error::other("the account home is not an absolute path"));
    }
    Ok(home)
}

pub(crate) fn isolated() -> bool {
    [
        "GITTERM_V6_CONFIG_DIR",
        "GITTERM_V6_AGENT_CONFIG_DIR",
        "GITTERM_GPUI_CONFIG_DIR",
    ]
    .into_iter()
    .any(|name| std::env::var_os(name).is_some())
}

pub(crate) fn installed_for_auto_detection() -> bool {
    !isolated()
        && account_home().is_ok_and(|home| {
            dirs::home_dir().as_ref() == Some(&home) && Installation::new(home).exists()
        })
}

/// A damaged or inaccessible installation must not permit a compatibility spawn.
pub(crate) fn preview_installation_absent(home: &Path, root: &Path) -> bool {
    let installation = Installation::new(home.to_owned());
    gitterm_core::state_lock::resolve_root(&installation.root())
        .as_deref()
        .ok()
        == Some(root)
        && [
            installation.plist,
            root.join("token"),
            home.join(".local/bin/gitterm-v6-agent"),
        ]
        .into_iter()
        .all(|path| {
            path.symlink_metadata()
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        })
}

#[cfg(test)]
pub(crate) async fn audit_fake_activation(home: &Path, fake: &Path) {
    let installation = Installation::new(home.to_owned());
    let (status, _) = run(
        fake,
        installation.arguments(Operation::Kickstart),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert!(status.success());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    #[test]
    fn preview_requires_all_installation_artifacts_to_be_absent() {
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path().canonicalize().unwrap();
        let root = Installation::new(home.clone()).root();
        assert!(preview_installation_absent(&home, &root));
        assert!(!preview_installation_absent(&home, &home.join("custom")));
        for marker in [
            root.join("token"),
            plist_path(&home),
            home.join(".local/bin/gitterm-v6-agent"),
        ] {
            fs::create_dir_all(marker.parent().unwrap()).unwrap();
            // A broken symlink is still an installation artifact.
            symlink(home.join("missing"), &marker).unwrap();
            assert!(!preview_installation_absent(&home, &root));
            fs::remove_file(marker).unwrap();
        }
        assert!(preview_installation_absent(&home, &root));
    }

    #[test]
    fn startup_retry_installation_requires_both_default_files() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".config/gitterm-v6-agent");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("token"), "fixture-token").unwrap();
        assert!(!Installation::new(home.path().to_owned()).exists());
        let launch = home.path().join("Library/LaunchAgents");
        std::fs::create_dir_all(&launch).unwrap();
        std::fs::write(launch.join(format!("{LABEL}.plist")), "fixture-plist").unwrap();
        assert!(Installation::new(home.path().to_owned()).exists());
    }

    #[tokio::test]
    async fn os_activation_bounds() {
        let home = tempfile::tempdir().unwrap();
        let installation = Installation::new(home.path().to_owned());
        assert_eq!(
            installation.arguments(Operation::Print),
            [OsStr::new("print"), installation.service.as_ref()]
        );
        assert_eq!(
            installation.arguments(Operation::Kickstart),
            [OsStr::new("kickstart"), installation.service.as_ref()]
        );
        assert_eq!(
            installation.arguments(Operation::Bootstrap),
            [
                OsStr::new("bootstrap"),
                installation.domain.as_ref(),
                installation.plist.as_os_str()
            ]
        );
        assert!(account_home().unwrap().is_absolute());
        assert_eq!(
            parse_job("state = waiting\nruns = 2\nlast exit code = 78\n").unwrap(),
            Job::CrashLoop(78)
        );
        assert_eq!(
            parse_job("state = running\nruns = 2\nlast exit code = 78\n").unwrap(),
            Job::Running
        );

        fs::create_dir_all(installation.plist.parent().unwrap()).unwrap();
        let fixture = home.path().join("fixture.plist");
        let binary = home.path().join(".local/bin/gitterm-v6-agent");
        let write = |path: &Path, label: &str, program: &Path| {
            plist::to_file_xml(
                path,
                &plist::Dictionary::from_iter([
                    ("Label", plist::Value::String(label.into())),
                    (
                        "ProgramArguments",
                        plist::Value::Array(vec![program.to_str().unwrap().into(), "serve".into()]),
                    ),
                ]),
            )
            .unwrap();
        };
        write(&fixture, LABEL, &binary);
        symlink(&fixture, &installation.plist).unwrap();
        assert!(installation.validate_plist().is_err());
        fs::remove_file(&installation.plist).unwrap();
        write(&installation.plist, "org.example.fixture", &binary);
        assert!(installation.validate_plist().is_err());
        write(&installation.plist, LABEL, Path::new("/fixture"));
        assert!(installation.validate_plist().is_err());
        write(&installation.plist, LABEL, &binary);
        assert!(installation.validate_plist().is_ok());
        fs::set_permissions(&installation.plist, fs::Permissions::from_mode(0o664)).unwrap();
        assert!(installation.validate_plist().is_err());

        // env prints exactly the environment it received, without shell defaults.
        let (status, output) = run(
            Path::new("/usr/bin/env"),
            Vec::new(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(status.success());
        assert!(output.is_empty());
        let sleeping_fixture = home.path().join("launchctl-fixture");
        fs::write(&sleeping_fixture, "#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
        fs::set_permissions(&sleeping_fixture, fs::Permissions::from_mode(0o700)).unwrap();
        let error = run(&sleeping_fixture, Vec::new(), Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(error, "Start failed: launchctl did not answer");
    }
}
