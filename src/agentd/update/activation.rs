use std::{
    ffi::OsStr,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};

use super::{
    arm::Arm,
    files::{
        copy_checked, file_identity, hash_file, open_running_image, running_sha256, write_synced,
    },
    guard,
    package::{
        agent_version, capture, package_hash, resolve_package, verify_package, verify_store_support,
    },
    paths::{Paths, GENERATION_ENV},
    receipt::{
        previous_failure, FileIdentity, Receipt, RetainedBackup, UpdateFailure, UpdateKind,
        UpdateLock, UpdatePolicy, UpdateState,
    },
    supervisor::{Launchd, Supervisor},
};
use crate::agentd::{
    config::{AgentConfigFile, AGENT_VERSION},
    state_handoff::open_regular,
};

const LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const DEADLINE_SECS: u64 = 90;

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work).await?
}

pub fn recorded_package(paths: &Paths) -> Result<std::path::PathBuf> {
    AgentConfigFile::load_from_path(&paths.root.join("config.json"))
        .map_err(anyhow::Error::msg)?
        .and_then(|config| config.package_path)
        .context("the agent installation does not record a package; run the installer")
}

pub async fn stage(
    paths: &Paths,
    package: &Path,
    requested_id: Option<&str>,
    kind: UpdateKind,
    policy: UpdatePolicy,
    retry: bool,
    refuse_unfinished: bool,
) -> Result<Receipt> {
    let prepare_paths = paths.clone();
    let package = package.to_owned();
    let (package, hash, lock) = blocking(move || {
        let recorded = recorded_package(&prepare_paths)?;
        let package = resolve_package(&recorded, &package)?;
        let hash = package_hash(&package)?;
        let lock = UpdateLock::acquire(&prepare_paths.root, LOCK_TIMEOUT)?;
        Ok((package, hash, lock))
    })
    .await?;
    if let Some(error) = previous_failure(lock.root(), &hash)? {
        if !retry {
            bail!("package_failed_before {hash}: {}", error.detail);
        }
    }
    if let Some(active) = lock.read()? {
        if !active.finalized || !active.state.is_end() {
            if refuse_unfinished {
                bail!(
                    "an agent update is already in progress ({:?})",
                    active.state
                );
            }
            let replace_pending = requested_id.is_none()
                && active.state == UpdateState::UpdatePending
                && kind == UpdateKind::Update
                && active.sha256 != hash
                && Arm::read(lock.root())?.is_none();
            if !replace_pending {
                return Ok(active);
            }
        }
        if !retry && requested_id == Some(&active.request_id) && active.sha256 == hash {
            return Ok(active);
        }
    }
    let from = if kind == UpdateKind::Update {
        AGENT_VERSION.to_owned()
    } else {
        agent_version(&paths.binary).await?
    };
    let mut receipt = Receipt {
        request_id: requested_id.map(str::to_owned).unwrap_or_default(),
        kind,
        from,
        to: String::new(),
        package: package.clone(),
        sha256: hash.clone(),
        staged_identity: FileIdentity {
            device: 0,
            inode: 0,
        },
        prev_sha256: None,
        prev_plist_sha256: None,
        candidate_plist_sha256: None,
        candidate_generation: None,
        policy,
        state: UpdateState::Staged,
        deadline_secs: DEADLINE_SECS,
        last_error: None,
        restore_origin: None,
        arm_nonce: None,
        finalized: false,
    };
    let staged = verify_package(
        package,
        hash,
        paths.next_binary(),
        &paths.root,
        &paths.token(),
        &receipt.from,
    )
    .await;
    match staged {
        Ok(staged) => {
            receipt.to = staged.version;
            receipt.staged_identity = staged.identity;
        }
        Err(error) => {
            if receipt.request_id.is_empty() {
                receipt.request_id = automatic_id(&receipt.from, "", &receipt.sha256);
            }
            let failure = UpdateFailure {
                code: "package_verification".into(),
                detail: format!("{error:#}"),
            };
            receipt.last_error = Some(failure.clone());
            receipt.transition(UpdateState::Failed)?;
            blocking(move || {
                lock.record_failure(&receipt, &failure)?;
                lock.write(&receipt)
            })
            .await?;
            return Err(error);
        }
    }
    if receipt.request_id.is_empty() {
        receipt.request_id = automatic_id(&receipt.from, &receipt.to, &receipt.sha256);
    }
    let plist = capture(
        &paths.next_binary(),
        &[
            OsStr::new("launchd-plist"),
            OsStr::new("--root"),
            paths.root.as_os_str(),
        ],
    )
    .await?;
    let next_plist = paths.next_plist();
    blocking(move || {
        let mut config = plist::Value::from_reader(std::io::Cursor::new(plist))?;
        let environment = config
            .as_dictionary_mut()
            .and_then(|root| root.get_mut("EnvironmentVariables"))
            .and_then(plist::Value::as_dictionary_mut)
            .context("candidate LaunchAgent lacks its environment")?;
        let generation = uuid::Uuid::new_v4().to_string();
        environment.insert(GENERATION_ENV.into(), generation.clone().into());
        let mut plist_bytes = Vec::new();
        config.to_writer_xml(&mut plist_bytes)?;
        receipt.candidate_generation = Some(generation);
        receipt.candidate_plist_sha256 =
            Some(crate::agentd::state_handoff::sha256_hex(&plist_bytes));
        write_synced(&next_plist, 0o600, |file| {
            use std::io::Write as _;
            file.write_all(&plist_bytes)?;
            Ok(())
        })?;
        lock.write(&receipt)?;
        Ok(receipt)
    })
    .await
}

pub fn automatic_id(from: &str, to: &str, hash: &str) -> String {
    let identity = format!("{from}\0{to}\0{hash}");
    format!(
        "auto:{}",
        crate::agentd::state_handoff::sha256_hex(identity.as_bytes())
    )
}

pub(super) struct Armed {
    arm: Arm,
    receipt: Receipt,
    commit_before: Instant,
}

pub(super) fn arm(
    paths: &Paths,
    snapshot: &Receipt,
    supervisor: &impl Supervisor,
) -> Result<Armed> {
    let lock = UpdateLock::acquire(&paths.root, LOCK_TIMEOUT)?;
    let mut receipt = lock.read()?.context("no staged agent update")?;
    if receipt.request_id != snapshot.request_id || !receipt.state.can_cancel() {
        bail!("the requested update is no longer pending");
    }
    let staged = paths.next_binary();
    if package_hash(&receipt.package)? != receipt.sha256 {
        bail!("package changed while the update was pending");
    }
    if hash_file(&staged)? != receipt.sha256
        || file_identity(&open_regular(&staged)?)? != receipt.staged_identity
    {
        bail!("staged executable changed");
    }
    let source = if receipt.kind == UpdateKind::Transition {
        (staged, receipt.sha256.clone())
    } else {
        open_running_image()?;
        (std::env::current_exe()?, running_sha256()?)
    };
    let installed = hash_file(&paths.binary)?;
    let old_plist = hash_file(&paths.plist)?;
    copy_checked(
        &paths.binary,
        &paths.old_binary(),
        paths.binary.parent().context("missing binary parent")?,
        0o755,
        &installed,
    )?;
    copy_checked(
        &paths.plist,
        &paths.old_plist(),
        &paths.root,
        0o600,
        &old_plist,
    )?;
    receipt.prev_sha256 = Some(installed);
    receipt.prev_plist_sha256 = Some(old_plist);
    if hash_file(&paths.next_plist())?
        != receipt
            .candidate_plist_sha256
            .as_deref()
            .unwrap_or_default()
    {
        bail!("staged LaunchAgent changed");
    }
    guard::prepare(paths, supervisor, &source.0, &source.1)?;
    let arm = Arm::claim(&lock)?;
    lock.write(&receipt)?;
    drop(lock);
    arm.wait_for_ack(paths, supervisor)?;
    Ok(Armed {
        arm,
        receipt,
        commit_before: Instant::now() + Duration::from_secs(25),
    })
}

impl Armed {
    pub(super) fn expire_after_drain_deadline(&self, paths: Paths) {
        let arm = self.arm.clone();
        let request_id = self.receipt.request_id.clone();
        let timeout = tokio::time::Instant::from_std(self.commit_before);
        tokio::spawn(async move {
            tokio::time::sleep_until(timeout).await;
            if let Err(error) = blocking(move || {
                let lock = UpdateLock::acquire(&paths.root, LOCK_TIMEOUT)?;
                if let Some(mut receipt) = lock.read()? {
                    if receipt.request_id == request_id
                        && receipt.state.can_cancel()
                        && arm.matches(lock.root())?
                    {
                        expire_receipt(&lock, &mut receipt, &arm)?;
                    }
                }
                Ok(())
            })
            .await
            {
                eprintln!("[agent update] expire drain arm: {error:#}");
            }
        });
    }

    pub(super) fn disarm(self, paths: &Paths) -> Result<()> {
        let lock = UpdateLock::acquire(&paths.root, LOCK_TIMEOUT)?;
        self.arm.remove_if_current(&lock)
    }

    pub(super) fn draining(&mut self, paths: &Paths) -> Result<()> {
        let lock = UpdateLock::acquire(&paths.root, LOCK_TIMEOUT)?;
        let mut latest = self.current(&lock)?;
        if latest.state == UpdateState::Staged {
            latest.transition(UpdateState::UpdatePending)?;
        }
        if latest.state != UpdateState::Draining {
            latest.transition(UpdateState::Draining)?;
        }
        lock.write(&latest)?;
        self.receipt = latest;
        Ok(())
    }

    pub(super) fn activate(self, paths: &Paths, supervisor: &impl Supervisor) -> Result<Receipt> {
        let lock = UpdateLock::acquire(&paths.root, LOCK_TIMEOUT)?;
        let mut receipt = self.current(&lock)?;
        if Instant::now() >= self.commit_before {
            expire_receipt(&lock, &mut receipt, &self.arm)?;
            bail!("the drain exceeded its activation deadline");
        }
        receipt.transition(UpdateState::Activating)?;
        receipt.arm_nonce = Some(self.arm.nonce.clone());
        lock.write(&receipt)?;
        drop(lock);
        if let Err(error) = supervisor.kick(&paths.guard_label()) {
            eprintln!("[agent update] activation kick: {error:#}");
        }
        Ok(receipt)
    }

    fn current(&self, lock: &UpdateLock) -> Result<Receipt> {
        let latest = lock.read()?.context("armed update receipt disappeared")?;
        if latest.request_id != self.receipt.request_id
            || latest.state != self.receipt.state
            || !self.arm.matches(lock.root())?
        {
            self.arm.remove_if_current(lock)?;
            bail!("the armed update changed");
        }
        Ok(latest)
    }
}

fn expire_receipt(lock: &UpdateLock, receipt: &mut Receipt, arm: &Arm) -> Result<()> {
    receipt.last_error = Some(UpdateFailure {
        code: "drain_timeout".into(),
        detail: "the drain exceeded its activation deadline".into(),
    });
    receipt.transition(UpdateState::Failed)?;
    lock.write(receipt)?;
    arm.remove_if_current(lock)
}

pub fn apply_update() -> Result<()> {
    let paths = Paths::live()?;
    let supervisor = Launchd::current();
    let receipt = Receipt::read(&paths.root)?.context("no staged agent update")?;
    if receipt.kind != UpdateKind::Transition || receipt.state != UpdateState::Staged {
        bail!("apply-update requires a staged installer transition");
    }
    arm(&paths, &receipt, &supervisor)?.activate(&paths, &supervisor)?;
    Ok(())
}

pub async fn rollback(before_done: bool) -> Result<()> {
    let paths = blocking(Paths::live).await?;
    let supervisor = Launchd::current();
    let initial = blocking({
        let root = paths.root.clone();
        move || Receipt::read(&root)?.context("there is no update receipt to roll back")
    })
    .await?;
    if !before_done {
        let paths_to_verify = paths.clone();
        blocking(move || verified_backup(&paths_to_verify)).await?;
        verify_store_support(&paths.prev_binary(), &paths.root).await?;
    }
    blocking(move || {
        let lock = UpdateLock::acquire(&paths.root, LOCK_TIMEOUT)?;
        let latest = lock
            .read()?
            .context("there is no update receipt to roll back")?;
        if latest.request_id != initial.request_id || latest.arm_nonce != initial.arm_nonce {
            bail!("the update being rolled back changed");
        }
        if before_done {
            if latest.kind != UpdateKind::Transition
                || !matches!(
                    latest.state,
                    UpdateState::Activating | UpdateState::Starting
                )
            {
                bail!("transition rollback requires a transition still in activating or starting");
            }
        } else {
            if !latest.finalized {
                bail!("the current update has not finalized");
            }
            let retained = verified_backup(&paths)?;
            if hash_file(&paths.binary)? == retained.sha256 {
                bail!("the installed executable already equals the previous agent");
            }
            copy_checked(
                &paths.prev_binary(),
                &paths.old_binary(),
                paths.binary.parent().unwrap(),
                0o755,
                &retained.sha256,
            )?;
            copy_checked(
                &paths.prev_plist(),
                &paths.old_plist(),
                &paths.root,
                0o600,
                &retained.plist_sha256,
            )?;
        }
        let Some(_) = supervisor.job(&paths.guard_label())? else {
            supervisor.bootstrap(&paths.guard_plist())?;
            return rollback_ack(paths, supervisor, lock, latest, before_done);
        };
        rollback_ack(paths, supervisor, lock, latest, before_done)
    })
    .await
}

fn verified_backup(paths: &Paths) -> Result<RetainedBackup> {
    let retained = RetainedBackup::read(&paths.root)?.context("no verified previous agent pair")?;
    if hash_file(&paths.prev_binary())? != retained.sha256
        || hash_file(&paths.prev_plist())? != retained.plist_sha256
    {
        bail!("the retained rollback pair does not match its recorded hashes");
    }
    Ok(retained)
}

fn rollback_ack(
    paths: Paths,
    supervisor: Launchd,
    lock: UpdateLock,
    snapshot: Receipt,
    before_done: bool,
) -> Result<()> {
    let arm = Arm::claim(&lock)?;
    drop(lock);
    arm.wait_for_ack(&paths, &supervisor)?;
    let lock = UpdateLock::acquire(&paths.root, LOCK_TIMEOUT)?;
    let mut latest = lock.read()?.context("rollback receipt disappeared")?;
    if latest.request_id != snapshot.request_id
        || latest.arm_nonce != snapshot.arm_nonce
        || !arm.matches(lock.root())?
        || (before_done && latest.state == UpdateState::Done)
    {
        arm.remove_if_current(&lock)?;
        bail!("the update completed or changed before rollback was committed");
    }
    latest.restore_origin = Some(latest.state);
    latest.request_id = format!("rollback:{}", uuid::Uuid::new_v4());
    latest.kind = UpdateKind::Rollback;
    if !before_done {
        latest.prev_sha256 = Some(hash_file(&paths.old_binary())?);
        latest.prev_plist_sha256 = Some(hash_file(&paths.old_plist())?);
    }
    latest.state = UpdateState::Restoring;
    latest.finalized = false;
    latest.arm_nonce = Some(arm.nonce);
    latest.last_error = Some(UpdateFailure {
        code: "rolled_back_by_owner".into(),
        detail: "the owner requested rollback".into(),
    });
    lock.write(&latest)?;
    drop(lock);
    if let Err(error) = supervisor.kick(&paths.guard_label()) {
        eprintln!("[agent update] rollback kick: {error:#}");
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::agentd) enum StartupMode {
    Normal,
    RepairOnly,
}

pub(in crate::agentd) fn startup(root: &Path) -> Result<StartupMode> {
    let Ok(paths) = Paths::live() else {
        return Ok(StartupMode::Normal);
    };
    if !paths.same_root(root) {
        return Ok(StartupMode::Normal);
    }
    let supervisor = Launchd::current();
    let begin = Instant::now();
    loop {
        let Some(receipt) = Receipt::read(root)? else {
            return Ok(StartupMode::Normal);
        };
        if receipt.state == UpdateState::Failed
            && receipt
                .last_error
                .as_ref()
                .is_some_and(|error| error.code == "restore_failed")
            && running_sha256()? == receipt.sha256
        {
            return Ok(StartupMode::RepairOnly);
        }
        if !matches!(
            receipt.state,
            UpdateState::Activating | UpdateState::Restoring
        ) {
            return Ok(StartupMode::Normal);
        }
        let label = paths.guard_label();
        let outcome = (|| {
            if supervisor.job(&label)?.is_none() {
                supervisor.bootstrap(&paths.guard_plist())?;
            }
            supervisor.kick(&label)
        })();
        if let Err(error) = outcome {
            if begin.elapsed() >= Duration::from_secs(30)
                && Some(running_sha256()?.as_str()) == receipt.prev_sha256.as_deref()
            {
                eprintln!("[agent update] guard unavailable after acknowledgement: {error:#}");
                return Ok(StartupMode::Normal);
            }
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

pub(in crate::agentd) fn candidate_commit(root: &Path) -> Result<()> {
    let Ok(paths) = Paths::live() else {
        return Ok(());
    };
    if !paths.same_root(root) {
        return Ok(());
    }
    let Some(snapshot) = Receipt::read(root)? else {
        return Ok(());
    };
    if snapshot.state != UpdateState::Starting {
        if snapshot.state == UpdateState::RolledBack && running_sha256()? == snapshot.sha256 {
            bail!("a superseded candidate cannot serve after rollback");
        }
        return Ok(());
    }
    let digest = running_sha256()?;
    if digest != snapshot.sha256 {
        bail!("the starting process is not the verified candidate");
    }
    if snapshot.candidate_generation.as_deref() != std::env::var(GENERATION_ENV).ok().as_deref() {
        bail!("the starting candidate was launched with a superseded LaunchAgent");
    }
    super::stores::check_read_only(root)?;
    let lock = UpdateLock::acquire(root, LOCK_TIMEOUT)?;
    let mut receipt = lock.read()?.context("starting receipt disappeared")?;
    if receipt.state != UpdateState::Starting
        || receipt.arm_nonce != snapshot.arm_nonce
        || receipt.sha256 != digest
    {
        bail!("candidate startup lost its update receipt");
    }
    receipt.transition(UpdateState::Done)?;
    lock.write(&receipt)
}

pub(super) fn wait_for_finish(
    paths: &Paths,
    activation: &Receipt,
    supervisor: &impl Supervisor,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let receipt = Receipt::read(&paths.root)?.context("update receipt disappeared")?;
        if receipt.state.is_end() && receipt.finalized {
            return Ok(());
        }
        if receipt.request_id != activation.request_id {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("agent update did not finish within two minutes");
        }
        if matches!(
            receipt.state,
            UpdateState::Activating | UpdateState::Restoring
        ) {
            if let Err(error) = supervisor.kick(&paths.guard_label()) {
                eprintln!("[agent update] guard kick: {error:#}");
            }
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}
