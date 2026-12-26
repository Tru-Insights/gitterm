use std::{
    ffi::OsStr,
    fs,
    io::{Read, Seek, SeekFrom},
    net::SocketAddr,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{bail, Context, Result};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
};
use tonic::transport::Endpoint;

use super::{
    files::{account_home, copy_checked, file_identity, hash_file, AGENT_EXECUTABLE},
    receipt::FileIdentity,
    stores::required_store_support,
};
use crate::agentd::{
    protocol::v6::{git_term_agent_client::GitTermAgentClient, HandshakeRequest},
    server::PROTOCOL_VERSION,
    state_handoff::open_regular,
};

const BUNDLE_IDENTIFIER: &str = "com.cree8.gitterm.gpui";
const TOOL_TIMEOUT: Duration = Duration::from_secs(10);
const SELFCHECK_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_OUTPUT: u64 = 64 * 1024;

#[derive(Debug)]
pub struct StagedPackage {
    pub sha256: String,
    pub version: String,
    pub identity: FileIdentity,
}

pub fn package_binary(package: &Path) -> PathBuf {
    package.join("Contents/MacOS").join(AGENT_EXECUTABLE)
}

pub fn resolve_package(recorded: &Path, requested: &Path) -> Result<PathBuf> {
    // Permit equivalent path spellings (e.g. a fixture under /tmp);
    // the bundle itself must be a directory, not a redirected symlink.
    let metadata = fs::symlink_metadata(requested)
        .with_context(|| format!("inspect package {}", requested.display()))?;
    check_owned(&metadata, requested)?;
    if !metadata.is_dir() || fs::canonicalize(recorded)? != fs::canonicalize(requested)? {
        bail!(
            "{} is not the recorded GitTerm package",
            requested.display()
        );
    }
    Ok(fs::canonicalize(requested)?)
}

pub fn package_hash(package: &Path) -> Result<String> {
    for parent in [package.join("Contents"), package.join("Contents/MacOS")] {
        let metadata = fs::symlink_metadata(&parent)?;
        check_owned(&metadata, &parent)?;
        if !metadata.is_dir() {
            bail!("invalid package directory {}", parent.display());
        }
    }
    let binary = package_binary(package);
    let file = open_regular(&binary)?;
    check_owned(&file.metadata()?, &binary)?;
    hash_file(&binary)
}

fn check_owned(metadata: &fs::Metadata, path: &Path) -> Result<()> {
    // SAFETY: getuid has no preconditions.
    if metadata.uid() != unsafe { libc::getuid() } || metadata.mode() & 0o022 != 0 {
        bail!(
            "{} must be owned by this user and writable only by its owner",
            path.display()
        );
    }
    Ok(())
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work).await?
}

pub async fn verify_package(
    package: PathBuf,
    hash: String,
    staged: PathBuf,
    root: &Path,
    token: &Path,
    current_version: &str,
) -> Result<StagedPackage> {
    let check = package.clone();
    blocking(move || {
        let path = check.join("Contents/Info.plist");
        let info = plist::Value::from_reader(open_regular(&path)?)
            .with_context(|| format!("read bundle metadata {}", path.display()))?;
        let identifier = info
            .as_dictionary()
            .and_then(|dict| dict.get("CFBundleIdentifier"))
            .and_then(plist::Value::as_string);
        if identifier != Some(BUNDLE_IDENTIFIER) {
            bail!("{} has the wrong bundle identifier", check.display());
        }
        Ok(())
    })
    .await?;
    capture(
        Path::new("/usr/bin/codesign"),
        &[
            OsStr::new("--verify"),
            OsStr::new("--deep"),
            OsStr::new("--strict"),
            package.as_os_str(),
        ],
    )
    .await
    .context("verify package code signature")?;
    let identity = {
        let staged = staged.clone();
        let hash = hash.clone();
        blocking(move || {
            let parent = staged.parent().context("staged binary parent is missing")?;
            copy_checked(&package_binary(&package), &staged, parent, 0o755, &hash)?;
            Ok(file_identity(&open_regular(&staged)?)?)
        })
        .await?
    };
    capture(
        Path::new("/usr/bin/codesign"),
        &[
            OsStr::new("--verify"),
            OsStr::new("--strict"),
            staged.as_os_str(),
        ],
    )
    .await
    .context("verify staged agent code signature")?;
    let version = agent_version(&staged).await?;
    if version_key(&version)? < version_key(current_version)? {
        bail!("candidate version {version} is older than {current_version}");
    }
    verify_store_support(&staged, root).await?;
    candidate_selfcheck(&staged, root, token, &version).await?;
    let verified = StagedPackage {
        sha256: hash,
        version,
        identity,
    };
    blocking(move || {
        if file_identity(&open_regular(&staged)?)? != verified.identity
            || hash_file(&staged)? != verified.sha256
        {
            bail!("staged executable changed during verification");
        }
        Ok(verified)
    })
    .await
}

pub async fn agent_version(path: &Path) -> Result<String> {
    let output = capture(path, &[OsStr::new("--version")]).await?;
    let version = String::from_utf8(output)?.trim().to_owned();
    version_key(&version)?;
    Ok(version)
}

fn version_key(version: &str) -> Result<(u64, u64, u64, u64)> {
    // Match bundle ordering: package+source_epoch.hash.
    let (release, build) = version.split_once('+').unwrap_or((version, "0"));
    let parts: Vec<u64> = release
        .split('.')
        .map(str::parse)
        .collect::<Result<_, _>>()?;
    let [major, minor, patch] = parts.as_slice() else {
        bail!("invalid agent version {version}");
    };
    let epoch = build.split('.').next().unwrap_or_default().parse()?;
    Ok((*major, *minor, *patch, epoch))
}

pub async fn verify_store_support(binary: &Path, root: &Path) -> Result<()> {
    let root = root.to_owned();
    let required = blocking(move || required_store_support(&root)).await?;
    let output = capture(binary, &[OsStr::new("--store-support")]).await?;
    let supported: std::collections::BTreeSet<String> =
        serde_json::from_slice(&output).context("decode agent store support")?;
    let missing: Vec<_> = required.difference(&supported).cloned().collect();
    if !missing.is_empty() {
        bail!(
            "agent does not support active stores: {}",
            missing.join(", ")
        );
    }
    Ok(())
}

async fn command(program: &Path, args: &[&OsStr]) -> Result<Command> {
    let home = blocking(account_home).await?;
    let mut command = Command::new(program);
    command
        .args(args)
        .env_clear()
        .env("HOME", home)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    Ok(command)
}

/// Bound each command's wall time and cap the amount of output read into memory.
pub async fn capture(program: &Path, args: &[&OsStr]) -> Result<Vec<u8>> {
    let stdout = tempfile::tempfile()?;
    let stderr = tempfile::tempfile()?;
    let mut child = command(program, args)
        .await?
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .spawn()
        .with_context(|| format!("run {}", program.display()))?;
    let status = match tokio::time::timeout(TOOL_TIMEOUT, child.wait()).await {
        Ok(status) => status?,
        Err(_) => {
            child.kill().await?;
            bail!("{} timed out", program.display());
        }
    };
    if !status.success() {
        let tail = blocking(move || last_stderr(stderr)).await?;
        bail!("{} exited {status}: {tail}", program.display());
    }
    blocking(move || {
        if stdout.metadata()?.len() > MAX_OUTPUT {
            bail!("agent command output exceeds {MAX_OUTPUT} bytes");
        }
        let mut output = Vec::new();
        let mut stdout = stdout;
        stdout.seek(SeekFrom::Start(0))?;
        stdout.take(MAX_OUTPUT).read_to_end(&mut output)?;
        Ok(output)
    })
    .await
}

fn last_stderr(mut stderr: fs::File) -> Result<String> {
    let offset = stderr.metadata()?.len().saturating_sub(4096);
    stderr.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    stderr.take(4096).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

async fn candidate_selfcheck(
    binary: &Path,
    root: &Path,
    token: &Path,
    version: &str,
) -> Result<()> {
    let token_value = {
        let token = token.to_owned();
        blocking(move || super::stores::read_selfcheck_token(&token)).await?
    };
    let required = {
        let root = root.to_owned();
        blocking(move || required_store_support(&root)).await?
    };
    let stderr = tempfile::tempfile()?;
    let mut child = command(
        binary,
        &[
            OsStr::new("selfcheck"),
            OsStr::new("--root"),
            root.as_os_str(),
            OsStr::new("--token-file"),
            token.as_os_str(),
        ],
    )
    .await?
    .stdout(Stdio::piped())
    .stderr(stderr.try_clone()?)
    .spawn()?;
    let output = child.stdout.take().context("missing self-check stdout")?;
    let checked = tokio::time::timeout(SELFCHECK_TIMEOUT, async {
        use tokio::io::AsyncReadExt as _;
        let mut output = BufReader::new(output.take(128));
        let mut line = String::new();
        if output.read_line(&mut line).await? == 0 {
            bail!("candidate exited before opening its self-check listener");
        }
        let address: SocketAddr = line.trim().parse().context("read self-check address")?;
        if !address.ip().is_loopback()
            || address.port() == 0
            || matches!(address.port(), 8797..=8799)
        {
            bail!("candidate self-check returned an invalid ephemeral address");
        }
        let channel = Endpoint::from_shared(format!("http://{address}"))?
            .connect()
            .await?;
        let mut client = GitTermAgentClient::new(channel);
        let mut request = tonic::Request::new(HandshakeRequest {
            protocol_version: PROTOCOL_VERSION,
            ..Default::default()
        });
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {token_value}").parse()?);
        let response = client.handshake(request).await?.into_inner();
        if response.agent_version != version || response.protocol_version != PROTOCOL_VERSION {
            bail!("candidate self-check reported the wrong version or protocol");
        }
        if required.iter().any(|store| {
            !response.capabilities.iter().any(|capability| {
                capability.strip_prefix(super::stores::SUPPORT_PREFIX) == Some(store.as_str())
            })
        }) {
            bail!("candidate self-check did not open all active stores");
        }
        drop(client);
        let status = child.wait().await?;
        if !status.success() {
            bail!("candidate self-check exited {status}");
        }
        Ok(())
    })
    .await;
    let error = match checked {
        Ok(Ok(())) => return Ok(()),
        Ok(Err(error)) => error,
        Err(_) => anyhow::anyhow!("candidate self-check timed out"),
    };
    if child.try_wait()?.is_none() {
        child.kill().await?;
    }
    let stderr = blocking(move || last_stderr(stderr)).await?;
    bail!("{error}: {stderr}")
}
