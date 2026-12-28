use std::{
    ffi::OsStr,
    fs,
    net::SocketAddr,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{bail, Context, Result};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::Command,
};
use tonic::transport::Endpoint;

use super::{
    files::{account_home, copy_checked, file_identity, hash_file, AGENT_EXECUTABLE},
    receipt::FileIdentity,
    stores::required_store_support,
};
use crate::agentd::{
    protocol::v6::{
        git_term_agent_client::GitTermAgentClient, HandshakeRequest, HandshakeResponse,
    },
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

pub(in crate::agentd) async fn verify_bundle(package: PathBuf) -> Result<()> {
    let check = package.clone();
    blocking(move || {
        let metadata = fs::symlink_metadata(&check)?;
        check_owned(&metadata, &check)?;
        if !metadata.is_dir() {
            bail!("package must be a directory");
        }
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
    Ok(())
}

async fn installed_requirement(installed: &Path) -> Result<Option<String>> {
    verify_installed_signature(installed).await?;
    signing_requirement(installed).await
}

pub(super) async fn verify_installed_signature(installed: &Path) -> Result<()> {
    let image = installed.to_owned();
    async {
        blocking(move || {
            open_regular(&image)?;
            Ok(())
        })
        .await?;
        verify_signature(installed, None).await
    }
    .await
    .with_context(|| {
        format!(
            "Can't verify the installed GitTerm agent at {}. Restore a verified copy of your existing agent and retry.",
            installed.display()
        )
    })
}

pub(super) async fn signing_requirement(installed: &Path) -> Result<Option<String>> {
    async {
        let (requirements, signature) = capture_output(
            Path::new("/usr/bin/codesign"),
            &[
                OsStr::new("--display"),
                OsStr::new("--verbose=2"),
                OsStr::new("-r-"),
                installed.as_os_str(),
            ],
        )
        .await?;
        const AD_HOC: u32 = 0x0002; // kSecCodeSignatureAdhoc
        let mut directories = signature
            .lines()
            .filter(|line| line.starts_with("CodeDirectory "));
        let flags = directories
            .next()
            .and_then(|line| line.split_once(" flags=0x"))
            .and_then(|(_, flags)| flags.split_once('('))
            .context("codesign did not report the installed signature flags")?;
        if directories.next().is_some() {
            bail!("codesign reported ambiguous installed signature flags");
        }
        if u32::from_str_radix(flags.0, 16)? & AD_HOC != 0 {
            return Ok::<_, anyhow::Error>(None);
        }
        // codesign prints an implicit designated requirement as a comment.
        let requirements = String::from_utf8(requirements)?;
        let requirement = requirements
            .lines()
            .map(|line| line.strip_prefix("# ").unwrap_or(line))
            .find_map(|line| line.strip_prefix("designated => "))
            .filter(|requirement| !requirement.trim().is_empty())
            .context("codesign did not report a designated requirement")?;
        Ok(Some(format!("={requirement}")))
    }
    .await
    .with_context(|| {
        format!(
            "Can't read the signing requirement of the installed GitTerm agent at {}. Restore a verified copy of your existing agent and retry.",
            installed.display()
        )
    })
}

pub(in crate::agentd) async fn verify_binary_signature(binary: &Path) -> Result<()> {
    verify_signature(binary, None).await
}

/// A partial installation can need an installer repair without a rollback
/// pair. Verify the replacement before that installer unloads anything.
pub async fn verify_reinstall_signature(
    installed: &Path,
    replacement: &Path,
) -> Result<Option<String>> {
    verify_installed_signature(installed).await.with_context(|| {
        format!(
            "The GitTerm agent at {} is damaged or unsigned. Stop the agent if it is running, remove that file, and run the installer again.",
            installed.display()
        )
    })?;
    let Some(requirement) = signing_requirement(installed).await? else {
        return Ok(None);
    };
    let source = replacement.to_owned();
    let hash = blocking(move || hash_file(&source)).await?;
    verify_signature(replacement, Some(&requirement)).await?;
    Ok(Some(hash))
}

pub(super) async fn verify_signature(binary: &Path, requirement: Option<&str>) -> Result<()> {
    let mut args = vec![OsStr::new("--verify"), OsStr::new("--strict")];
    if let Some(requirement) = requirement {
        args.extend([OsStr::new("--test-requirement"), OsStr::new(requirement)]);
    }
    args.push(binary.as_os_str());
    capture(Path::new("/usr/bin/codesign"), &args)
        .await
        .with_context(|| match requirement {
            Some(_) => format!(
                "The update agent at {} does not satisfy the installed GitTerm agent's signing requirement. Use a GitTerm package signed by the same publisher.",
                binary.display()
            ),
            None => format!("verify agent code signature at {}", binary.display()),
        })?;
    Ok(())
}

pub async fn verify_package(
    package: PathBuf,
    hash: String,
    installed: &Path,
    staged: PathBuf,
    root: &Path,
    token: &Path,
    current_version: &str,
) -> Result<StagedPackage> {
    verify_bundle(package.clone()).await?;
    let requirement = installed_requirement(installed).await?;
    stage_verified_package(
        package,
        hash,
        requirement,
        staged,
        root,
        token,
        current_version,
    )
    .await
}

pub(super) async fn stage_verified_package(
    package: PathBuf,
    hash: String,
    requirement: Option<String>,
    staged: PathBuf,
    root: &Path,
    token: &Path,
    current_version: &str,
) -> Result<StagedPackage> {
    if requirement.is_some() {
        verify_signature(&package_binary(&package), requirement.as_deref()).await?;
    }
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
    verify_signature(&staged, requirement.as_deref()).await?;
    let version = agent_version(&staged).await?;
    if version_key(&version)? < version_key(current_version)? {
        bail!("candidate version {version} is older than {current_version}");
    }
    verify_store_support(&staged, root).await?;
    candidate_selfcheck(&staged, root, token, &version, SELFCHECK_TIMEOUT).await?;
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
    Ok(capture_output(program, args).await?.0)
}

async fn capture_output(program: &Path, args: &[&OsStr]) -> Result<(Vec<u8>, String)> {
    let mut tool = command(program, args).await?;
    let executable = program.to_owned();
    let mut child = blocking(move || {
        tool.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("run {}", executable.display()))
    })
    .await?;
    let stdout = child.stdout.take().context("missing subprocess stdout")?;
    let stderr = child.stderr.take().context("missing subprocess stderr")?;
    let command_result = tokio::time::timeout(TOOL_TIMEOUT, async {
        tokio::try_join!(
            child.wait(),
            async {
                let mut bytes = Vec::new();
                stdout.take(MAX_OUTPUT + 1).read_to_end(&mut bytes).await?;
                if bytes.len() > MAX_OUTPUT as usize {
                    return Err(std::io::Error::other(
                        "agent command output exceeds 64 kilobytes",
                    ));
                }
                Ok(bytes)
            },
            stderr_tail(stderr),
        )
    })
    .await;
    let (status, output, stderr) = match command_result {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => {
            if child.try_wait()?.is_none() {
                child.kill().await?;
            }
            return Err(error).with_context(|| format!("run {}", program.display()));
        }
        Err(_) => {
            if child.try_wait()?.is_none() {
                child.kill().await?;
            }
            bail!("{} timed out", program.display());
        }
    };
    if !status.success() {
        bail!("{} exited {status}: {stderr}", program.display());
    }
    Ok((output, stderr))
}

async fn stderr_tail(mut stderr: impl tokio::io::AsyncRead + Unpin) -> std::io::Result<String> {
    let mut tail = Vec::with_capacity(4096);
    let mut chunk = [0; 4096];
    loop {
        let count = stderr.read(&mut chunk).await?;
        if count == 0 {
            break;
        }
        let discard = (tail.len() + count).saturating_sub(chunk.len());
        tail.drain(..discard);
        tail.extend_from_slice(&chunk[..count]);
    }
    Ok(String::from_utf8_lossy(&tail).into_owned())
}

async fn candidate_selfcheck(
    binary: &Path,
    root: &Path,
    token: &Path,
    version: &str,
    timeout: Duration,
) -> Result<()> {
    let token_value = {
        let token = token.to_owned();
        blocking(move || super::stores::read_selfcheck_token(&token)).await?
    };
    let required = {
        let root = root.to_owned();
        blocking(move || required_store_support(&root)).await?
    };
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
    .stderr(Stdio::piped())
    .spawn()?;
    let output = child.stdout.take().context("missing self-check stdout")?;
    let stderr = child.stderr.take().context("missing self-check stderr")?;
    let mut stderr = tokio::spawn(stderr_tail(stderr));
    let checked = tokio::time::timeout(timeout, async {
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
        verify_handshake(&response, version, &required)?;
        drop(client);
        let status = child.wait().await?;
        if !status.success() {
            bail!("candidate self-check exited {status}");
        }
        Ok(())
    })
    .await;
    let error = match checked {
        Ok(Ok(())) => {
            stderr.abort();
            return Ok(());
        }
        Ok(Err(error)) => error,
        Err(_) => anyhow::anyhow!("candidate self-check timed out"),
    };
    if child.try_wait()?.is_none() {
        child.kill().await?;
    }
    let stderr = match tokio::time::timeout(Duration::from_millis(500), &mut stderr).await {
        Ok(output) => output??,
        Err(_) => {
            stderr.abort();
            String::new()
        }
    };
    bail!("{error}: {stderr}")
}

fn verify_handshake(
    response: &HandshakeResponse,
    version: &str,
    required: &std::collections::BTreeSet<String>,
) -> Result<()> {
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[tokio::test]
    async fn verifies_the_installed_requirement_with_codesign() {
        let root = tempfile::tempdir().unwrap();
        let installed = root.path().join("installed");
        let staged = root.path().join("staged");
        fs::copy("/usr/bin/true", &installed).unwrap();
        let requirement = installed_requirement(&installed).await.unwrap().unwrap();
        fs::copy("/usr/bin/true", &staged).unwrap();
        verify_signature(&staged, Some(&requirement)).await.unwrap();
        assert_eq!(
            verify_reinstall_signature(&installed, &staged)
                .await
                .unwrap(),
            Some(hash_file(&staged).unwrap())
        );
        fs::remove_file(&staged).unwrap();
        fs::copy("/usr/bin/false", &staged).unwrap();
        verify_binary_signature(&staged).await.unwrap();
        let error = verify_signature(&staged, Some(&requirement))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("same publisher"), "{error:#}");
        assert!(verify_reinstall_signature(&installed, &staged)
            .await
            .is_err());

        capture(
            Path::new("/usr/bin/codesign"),
            &[
                OsStr::new("--force"),
                OsStr::new("--sign"),
                OsStr::new("-"),
                installed.as_os_str(),
            ],
        )
        .await
        .unwrap();
        assert!(installed_requirement(&installed).await.unwrap().is_none());

        fs::remove_file(&installed).unwrap();
        fs::write(&installed, "# not a signed executable").unwrap();
        let error = installed_requirement(&installed).await.unwrap_err();
        assert!(
            error.to_string().contains("Restore a verified copy"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn selfcheck_refuses_bad_candidate() {
        let root = tempfile::tempdir().unwrap();
        let token = root.path().join("token");
        fs::write(&token, "fixture-token").unwrap();
        fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
        let exited = candidate_selfcheck(
            Path::new("/usr/bin/false"),
            root.path(),
            &token,
            "6.0.0",
            Duration::from_secs(2),
        )
        .await
        .unwrap_err();
        assert!(exited.to_string().contains("exited before opening"));
        let hangs = root.path().join("hang");
        fs::write(&hangs, "#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
        fs::set_permissions(&hangs, fs::Permissions::from_mode(0o700)).unwrap();
        let timeout = candidate_selfcheck(
            &hangs,
            root.path(),
            &token,
            "6.0.0",
            Duration::from_millis(200),
        )
        .await
        .unwrap_err();
        assert!(timeout.to_string().contains("timed out"));
        let response = HandshakeResponse {
            agent_version: "6.0.1".into(),
            protocol_version: PROTOCOL_VERSION,
            ..Default::default()
        };
        assert!(verify_handshake(&response, "6.0.0", &Default::default()).is_err());
        assert!(verify_handshake(&response, "6.0.1", &["task-store:1".into()].into()).is_err());
    }
}
