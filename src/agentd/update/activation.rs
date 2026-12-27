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
        agent_version, capture, package_hash, resolve_package, signing_requirement,
        stage_verified_package, verify_bundle, verify_installed_signature, verify_store_support,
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
    let may_resume_transition = requested_id.is_none() && kind == UpdateKind::Transition;
    let (package, hash, lock, active, prior_failure, occupied_arm, resumed) = blocking(move || {
        let recorded = recorded_package(&prepare_paths)?;
        let package = resolve_package(&recorded, &package)?;
        let hash = package_hash(&package)?;
        let lock = UpdateLock::acquire(&prepare_paths.root, LOCK_TIMEOUT)?;
        let active = lock.read()?;
        if may_resume_transition
            && active
                .as_ref()
                .is_some_and(|active| resumes_staged_transition(active, &package, &hash))
        {
            return Ok((package, hash, lock, active, None, false, true));
        }
        let failure = previous_failure(lock.root(), &hash)?;
        let armed = Arm::has_live_activator(&lock)?;
        Ok((package, hash, lock, active, failure, armed, false))
    })
    .await?;
    if resumed {
        return active.context("the staged transition receipt disappeared");
    }
    if let Some(active) = active.as_ref() {
        let unfinished = !active.finalized || !active.state.is_end();
        let same_request = requested_id == Some(active.request_id.as_str())
            || (requested_id.is_none()
                && active.kind == UpdateKind::Transition
                && active.request_id == automatic_id(&active.from, &active.to, &hash));
        if refuse_unfinished
            && active.kind == kind
            && active.sha256 == hash
            && same_request
            && (!retry || unfinished)
        {
            return Ok(active.clone());
        }
    }
    if let Some(error) = prior_failure {
        if !retry {
            return Err(PackageFailedBefore {
                hash,
                detail: error.detail,
            }
            .into());
        }
    }
    if let Some(active) = active.as_ref() {
        if !active.finalized || !active.state.is_end() {
            if refuse_unfinished {
                bail!(
                    "an agent update is already in progress ({:?})",
                    active.state
                );
            }
            let replace_pending = requested_id.is_none()
                && active.state.can_cancel()
                && active.kind == kind
                && active.sha256 != hash
                && !occupied_arm;
            if !replace_pending {
                return Ok(active.clone());
            }
        }
        if !retry && requested_id == Some(&active.request_id) && active.sha256 == hash {
            return Ok(active.clone());
        }
    }
    let (from, use_retained_backup) = if kind == UpdateKind::Update {
        (AGENT_VERSION.to_owned(), false)
    } else {
        let installed = installed_version(paths).await;
        let plist_readable = installed_plist_readable(paths).await?;
        let use_retained = installed.is_err() || !plist_readable;
        if use_retained {
            let previous = paths.clone();
            blocking(move || verified_backup(&previous))
                .await
                .context("repair requires a verified previous agent pair")?;
            verify_installed_signature(&paths.prev_binary()).await?;
            verify_store_support(&paths.prev_binary(), &paths.root).await?;
        }
        let from = match installed {
            Ok(version) => version,
            Err(_) => match active
                .as_ref()
                .filter(|receipt| receipt.state == UpdateState::Done)
            {
                Some(installed) => installed.to.clone(),
                None => agent_version(&paths.prev_binary()).await?,
            },
        };
        (from, use_retained)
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
        use_retained_backup,
        repair_only_sha256: active
            .as_ref()
            .and_then(Receipt::repair_only_hash)
            .map(str::to_owned),
        policy,
        state: UpdateState::Staged,
        deadline_secs: DEADLINE_SECS,
        last_error: None,
        restore_origin: None,
        arm_nonce: None,
        finalized: false,
    };
    let prepared = prepare_package(paths, package, hash, &mut receipt).await;
    if receipt.request_id.is_empty() {
        receipt.request_id = automatic_id(&receipt.from, &receipt.to, &receipt.sha256);
    }
    if let Err(error) = prepared {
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
    blocking(move || {
        lock.write(&receipt)?;
        Ok(receipt)
    })
    .await
}

async fn installed_plist_readable(paths: &Paths) -> Result<bool> {
    let plist = paths.plist.clone();
    blocking(move || Ok(plist::Value::from_file(plist).is_ok())).await
}

async fn installed_version(paths: &Paths) -> Result<String> {
    verify_installed_signature(&paths.binary).await?;
    agent_version(&paths.binary).await
}

pub async fn installed_pair_usable(paths: &Paths) -> Result<bool> {
    Ok(installed_plist_readable(paths).await? && installed_version(paths).await.is_ok())
}

pub async fn needs_first_install(paths: &Paths, lock: &UpdateLock) -> Result<bool> {
    let installed = lock.read()?;
    if installed
        .as_ref()
        .is_some_and(|receipt| !receipt.state.can_cancel() && !receipt.finalized)
        || installed_pair_usable(paths).await?
    {
        return Ok(false);
    }
    let paths = paths.clone();
    let root = lock.root().to_owned();
    blocking(move || {
        if RetainedBackup::read(&root)?.is_none()
            || !paths.prev_binary().try_exists()?
            || !paths.prev_plist().try_exists()?
        {
            return Ok(true);
        }
        verified_backup(&paths)?;
        Ok(false)
    })
    .await
}

pub(super) async fn update_signing_requirement(
    paths: &Paths,
    use_retained_backup: bool,
) -> Result<Option<String>> {
    match verify_installed_signature(&paths.binary).await {
        Ok(()) => signing_requirement(&paths.binary).await,
        Err(_) if use_retained_backup => {
            let backup = paths.clone();
            blocking(move || verified_backup(&backup))
                .await
                .context("repair requires a verified previous agent pair")?;
            let previous = paths.prev_binary();
            verify_installed_signature(&previous).await?;
            signing_requirement(&previous).await
        }
        Err(error) => Err(error),
    }
}

async fn prepare_package(
    paths: &Paths,
    package: std::path::PathBuf,
    hash: String,
    receipt: &mut Receipt,
) -> Result<()> {
    verify_bundle(package.clone()).await?;
    let requirement = update_signing_requirement(paths, receipt.use_retained_backup).await?;
    let staged = stage_verified_package(
        package,
        hash,
        requirement,
        paths.next_binary(),
        &paths.root,
        &paths.token(),
        &receipt.from,
    )
    .await?;
    receipt.to = staged.version;
    receipt.staged_identity = staged.identity;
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
    let (generation, plist_hash) = blocking(move || {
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
        let hash = crate::agentd::state_handoff::sha256_hex(&plist_bytes);
        write_synced(&next_plist, 0o600, |file| {
            use std::io::Write as _;
            file.write_all(&plist_bytes)?;
            Ok(())
        })?;
        Ok((generation, hash))
    })
    .await?;
    receipt.candidate_generation = Some(generation);
    receipt.candidate_plist_sha256 = Some(plist_hash);
    Ok(())
}

pub use gitterm_core::remote::lifecycle::automatic_id;

#[derive(Debug)]
pub(in crate::agentd) struct PackageFailedBefore {
    pub(in crate::agentd) hash: String,
    pub(in crate::agentd) detail: String,
}

impl std::fmt::Display for PackageFailedBefore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "package_failed_before {}: {}", self.hash, self.detail)
    }
}

impl std::error::Error for PackageFailedBefore {}

/// A previously verified transition was staged before the installer found
/// live work. Its receipt already records the owner's permission to stage it.
pub fn resumes_staged_transition(receipt: &Receipt, package: &Path, hash: &str) -> bool {
    receipt.kind == UpdateKind::Transition
        && receipt.state == UpdateState::Staged
        && receipt.package == package
        && receipt.sha256 == hash
        && receipt.request_id == automatic_id(&receipt.from, &receipt.to, hash)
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
    if receipt.request_id != snapshot.request_id
        || receipt.sha256 != snapshot.sha256
        || receipt.candidate_generation != snapshot.candidate_generation
        || !receipt.state.can_cancel()
    {
        bail!("the requested update is no longer pending");
    }
    Arm::require_unarmed(&lock)?;
    let staged = paths.next_binary();
    if package_hash(&receipt.package)? != receipt.sha256 {
        bail!("package changed while the update was pending");
    }
    if hash_file(&staged)? != receipt.sha256
        || file_identity(&open_regular(&staged)?)? != receipt.staged_identity
    {
        bail!("staged executable changed");
    }
    let (old_binary_path, old_plist_path, installed, old_plist) = if receipt.use_retained_backup {
        let retained = verified_backup(paths)?;
        (
            paths.prev_binary(),
            paths.prev_plist(),
            retained.sha256,
            retained.plist_sha256,
        )
    } else {
        (
            paths.binary.clone(),
            paths.plist.clone(),
            hash_file(&paths.binary)?,
            hash_file(&paths.plist)?,
        )
    };
    // A committed activation is resumed by the guard. Only an uncommitted
    // receipt can get here, while the installed signing reference is still in place.
    supervisor.verify_update_signature(paths, &staged, receipt.use_retained_backup)?;
    if hash_file(&staged)? != receipt.sha256
        || file_identity(&open_regular(&staged)?)? != receipt.staged_identity
    {
        bail!("staged executable changed during signing verification");
    }
    let source = if receipt.kind == UpdateKind::Transition {
        (staged.clone(), receipt.sha256.clone())
    } else {
        open_running_image()?;
        (std::env::current_exe()?, running_sha256()?)
    };
    copy_checked(
        &old_binary_path,
        &paths.old_binary(),
        paths.binary.parent().context("missing binary parent")?,
        0o755,
        &installed,
    )?;
    copy_checked(
        &old_plist_path,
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
    lock.write(&receipt)?;
    let arm = Arm::claim(&lock)?;
    drop(lock);
    arm.wait_for_ack(paths, supervisor)?;
    Ok(Armed {
        arm,
        receipt,
        commit_before: Instant::now() + Duration::from_secs(25),
    })
}

impl Armed {
    #[cfg(test)]
    pub(super) fn fixture(lock: &UpdateLock, receipt: Receipt, deadline: Instant) -> Self {
        Self {
            arm: Arm::claim(lock).unwrap(),
            receipt,
            commit_before: deadline,
        }
    }

    pub(super) fn commit_deadline(&self) -> Instant {
        self.commit_before
    }

    pub(super) fn expire(self, paths: &Paths) -> Result<()> {
        let lock = UpdateLock::acquire(&paths.root, LOCK_TIMEOUT)?;
        let mut receipt = self.current(&lock)?;
        expire_receipt(&lock, &mut receipt, &self.arm)
    }

    pub(super) fn disarm(self, paths: &Paths) -> Result<()> {
        let lock = UpdateLock::acquire(&paths.root, LOCK_TIMEOUT)?;
        self.arm.remove_if_current(&lock)
    }

    pub(super) fn draining(&mut self, paths: &Paths) -> Result<Receipt> {
        let lock = UpdateLock::acquire(&paths.root, LOCK_TIMEOUT)?;
        let mut latest = self.current(&lock)?;
        if latest.state == UpdateState::Staged {
            latest.transition(UpdateState::UpdatePending)?;
        }
        if latest.state != UpdateState::Draining {
            latest.transition(UpdateState::Draining)?;
        }
        lock.write(&latest)?;
        self.receipt = latest.clone();
        Ok(latest)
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

pub fn installed_agent_running() -> Result<bool> {
    let paths = Paths::live()?;
    Ok(installed_agent_job(&paths)?.is_some_and(|job| job.is_some()))
}

/// An absent job is distinct from a loaded job that has yet to spawn.
pub fn installed_agent_job(paths: &Paths) -> Result<Option<Option<i32>>> {
    Ok(Launchd::current().job(&paths.label)?.map(|job| job.pid))
}

pub fn reset_for_first_install(paths: &Paths, lock: &UpdateLock) -> Result<()> {
    if lock
        .read()?
        .is_some_and(|receipt| receipt.state.is_end() && !receipt.finalized)
        && Launchd::current()
            .job(&paths.guard_label())?
            .is_some_and(|job| job.pid.is_some())
    {
        bail!("the update guard is still finishing; rerun the installer when it exits");
    }
    lock.reset_for_first_install()
}

pub fn apply_update() -> Result<()> {
    let paths = Paths::live()?;
    let receipt = Receipt::read(&paths.root)?.context("no staged agent update")?;
    apply_staged_at(paths, receipt)
}

pub fn apply_staged_update(receipt: Receipt) -> Result<()> {
    apply_staged_at(Paths::live()?, receipt)
}

fn apply_staged_at(paths: Paths, receipt: Receipt) -> Result<()> {
    let supervisor = Launchd::current();
    if receipt.kind != UpdateKind::Transition {
        bail!("apply-update requires an installer transition");
    }
    if !receipt.state.can_cancel() {
        return wait_for_finish(&paths, &receipt, &supervisor);
    }
    if receipt.state != UpdateState::Staged {
        bail!("apply-update requires a staged installer transition");
    }
    let armed = match arm(&paths, &receipt, &supervisor) {
        Ok(armed) => armed,
        Err(error) => {
            let lock = UpdateLock::acquire(&paths.root, LOCK_TIMEOUT)?;
            if let Some(mut latest) = lock.read()? {
                if latest.request_id == receipt.request_id
                    && latest.candidate_generation == receipt.candidate_generation
                    && latest.state == UpdateState::Staged
                    && !Arm::has_live_activator(&lock)?
                {
                    latest.last_error = Some(UpdateFailure {
                        code: "guard_unavailable".into(),
                        detail: format!("{error:#}"),
                    });
                    latest.transition(UpdateState::Failed)?;
                    lock.write(&latest)?;
                }
            }
            return Err(error);
        }
    };
    let active = armed.activate(&paths, &supervisor)?;
    wait_for_finish(&paths, &active, &supervisor)
}

pub async fn rollback(before_done: bool) -> Result<()> {
    let paths = blocking(Paths::live).await?;
    rollback_at(paths, before_done).await
}

pub(super) async fn rollback_at(paths: Paths, before_done: bool) -> Result<()> {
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
        Arm::require_unarmed(&lock)?;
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
    let latest = commit_rollback(&paths, &snapshot, &arm, before_done)?;
    if let Err(error) = supervisor.kick(&paths.guard_label()) {
        eprintln!("[agent update] rollback kick: {error:#}");
    }
    wait_for_finish(&paths, &latest, &supervisor)
}

pub(super) fn commit_rollback(
    paths: &Paths,
    snapshot: &Receipt,
    arm: &Arm,
    before_done: bool,
) -> Result<Receipt> {
    let lock = UpdateLock::acquire(&paths.root, LOCK_TIMEOUT)?;
    let mut latest = lock.read()?.context("rollback receipt disappeared")?;
    if latest.request_id != snapshot.request_id
        || latest.arm_nonce != snapshot.arm_nonce
        || !arm.matches(lock.root())?
        || (before_done
            && !matches!(
                latest.state,
                UpdateState::Activating | UpdateState::Starting
            ))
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
    latest.arm_nonce = Some(arm.nonce.clone());
    latest.last_error = Some(UpdateFailure {
        code: "rolled_back_by_owner".into(),
        detail: "the owner requested rollback".into(),
    });
    lock.write(&latest)?;
    Ok(latest)
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::agentd) enum StartupMode {
    Normal,
    RepairOnly,
    GuardUnavailable,
}

pub(in crate::agentd) fn startup(root: &Path) -> Result<StartupMode> {
    let Ok(paths) = Paths::live() else {
        return Ok(StartupMode::Normal);
    };
    if !paths.same_root(root) {
        return Ok(StartupMode::Normal);
    }
    let supervisor = Launchd::current();
    let mut progress = StartupProgress {
        last: None,
        since: Instant::now(),
    };
    let mut process_digest = None;
    loop {
        let Some(receipt) = Receipt::read(root)? else {
            return Ok(StartupMode::Normal);
        };
        if !matches!(
            receipt.state,
            UpdateState::Activating | UpdateState::Restoring
        ) {
            return Ok(StartupMode::Normal);
        }
        let attempt = guard::current_attempt(root, &receipt);
        let label = paths.guard_label();
        let outcome = (|| {
            if supervisor.job(&label)?.is_none() {
                supervisor.bootstrap(&paths.guard_plist())?;
            }
            supervisor.kick(&label)
        })();
        let timeout = if outcome.is_err() { 30 } else { 60 };
        if progress.stalled(
            receipt.clone(),
            attempt.as_ref().ok().copied(),
            Instant::now(),
            Duration::from_secs(timeout),
        ) && process_digest
            .get_or_insert_with(running_sha256)
            .as_ref()
            .is_ok_and(|digest| {
                is_previous_process(
                    &receipt,
                    digest,
                    std::env::var(GENERATION_ENV).ok().as_deref(),
                )
            })
        {
            if let Err(error) = attempt {
                eprintln!("[agent update] could not read guard attempts: {error:#}");
            }
            match outcome {
                Err(error) => {
                    eprintln!("[agent update] guard unavailable after acknowledgement: {error:#}")
                }
                Ok(()) => eprintln!("[agent update] guard made no progress for 60 seconds"),
            }
            return Ok(StartupMode::GuardUnavailable);
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

struct StartupProgress {
    last: Option<(Receipt, Option<u8>)>,
    since: Instant,
}

impl StartupProgress {
    fn stalled(
        &mut self,
        receipt: Receipt,
        attempt: Option<u8>,
        now: Instant,
        timeout: Duration,
    ) -> bool {
        let current = (receipt, attempt);
        if self.last.as_ref() != Some(&current) {
            self.last = Some(current);
            self.since = now;
        }
        now.duration_since(self.since) >= timeout
    }
}

fn is_previous_process(receipt: &Receipt, digest: &str, generation: Option<&str>) -> bool {
    receipt.prev_sha256.as_deref() == Some(digest)
        && (digest != receipt.sha256 || generation != receipt.candidate_generation.as_deref())
}

pub(in crate::agentd) fn candidate_commit(
    root: &Path,
    initial: StartupMode,
) -> Result<StartupMode> {
    let Ok(paths) = Paths::live() else {
        return Ok(initial);
    };
    if !paths.same_root(root) {
        return Ok(initial);
    }
    let mut snapshot = Receipt::read(root)?;
    let mut mode = initial;
    if mode != StartupMode::GuardUnavailable
        && snapshot.as_ref().is_some_and(|receipt| {
            matches!(
                receipt.state,
                UpdateState::Activating | UpdateState::Restoring
            )
        })
    {
        mode = startup(root)?;
        snapshot = Receipt::read(root)?;
    }
    let Some(snapshot) = snapshot else {
        return Ok(mode);
    };
    if snapshot.state != UpdateState::Starting {
        let repair_only = snapshot.repair_only_hash();
        if repair_only.is_some() || snapshot.state == UpdateState::RolledBack {
            let digest = running_sha256()?;
            if snapshot.state == UpdateState::RolledBack && digest == snapshot.sha256 {
                bail!("a superseded candidate cannot serve after rollback");
            }
            if repair_only == Some(digest.as_str()) {
                return Ok(StartupMode::RepairOnly);
            }
        }
        return Ok(mode);
    }
    let digest = running_sha256()?;
    let generation = std::env::var(GENERATION_ENV).ok();
    verify_candidate(&snapshot, &digest, generation.as_deref())?;
    if !hash_file(&paths.plist)
        .is_ok_and(|hash| snapshot.candidate_plist_sha256.as_deref() == Some(hash.as_str()))
    {
        bail!("the starting candidate's LaunchAgent no longer matches its receipt");
    }
    super::stores::check_read_only(root)?;
    commit_starting(root, &snapshot, &digest, generation.as_deref())?;
    Ok(StartupMode::Normal)
}

fn verify_candidate(snapshot: &Receipt, digest: &str, generation: Option<&str>) -> Result<()> {
    if digest != snapshot.sha256 {
        bail!("the starting process is not the verified candidate");
    }
    if snapshot.candidate_generation.as_deref() != generation {
        bail!("the starting candidate was launched with a superseded LaunchAgent");
    }
    Ok(())
}

fn commit_starting(
    root: &Path,
    snapshot: &Receipt,
    digest: &str,
    generation: Option<&str>,
) -> Result<()> {
    let lock = UpdateLock::acquire(root, LOCK_TIMEOUT)?;
    let mut receipt = lock.read()?.context("starting receipt disappeared")?;
    if receipt.state != UpdateState::Starting
        || receipt.arm_nonce != snapshot.arm_nonce
        || receipt.request_id != snapshot.request_id
    {
        bail!("candidate startup lost its update receipt");
    }
    verify_candidate(&receipt, digest, generation)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const STAGE_FIXTURE_ROOT: &str = "GITTERM_SLICE4_STAGE_FIXTURE_ROOT";

    #[tokio::test]
    #[ignore = "the signed stage fixture runs this self-check in an isolated store"]
    async fn stage_fixture_selfcheck() {
        let Some(root) = std::env::var_os(STAGE_FIXTURE_ROOT).map(std::path::PathBuf::from) else {
            return;
        };
        super::super::stores::selfcheck(&root, &root.join("token"))
            .await
            .unwrap();
    }

    async fn signed_stage_fixture(paths: &Paths) -> std::path::PathBuf {
        use std::{fs, os::unix::fs::PermissionsExt as _};

        let bundle = paths.home.join("Fixture.app");
        let binary = super::super::package::package_binary(&bundle);
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::copy("/usr/bin/true", binary.with_file_name("gitterm-gpui")).unwrap();
        let metadata = plist::Dictionary::from_iter([
            ("CFBundleIdentifier", "com.cree8.gitterm.gpui"),
            ("CFBundleExecutable", "gitterm-gpui"),
            ("CFBundlePackageType", "APPL"),
        ]);
        plist::to_file_xml(bundle.join("Contents/Info.plist"), &metadata).unwrap();
        let script = paths.home.join("candidate.sh");
        let test = std::env::current_exe().unwrap();
        let test = test.to_str().unwrap().replace('\'', "'\\''");
        fs::write(
            &script,
            format!(
                r#"case "$1" in
--version) printf '%s\n' '{AGENT_VERSION}' ;;
--store-support) printf '%s\n' '{support}' ;;
launchd-plist) printf '%s\n' '<?xml version="1.0"?><plist version="1.0"><dict><key>EnvironmentVariables</key><dict/></dict></plist>' ;;
selfcheck)
    export {STAGE_FIXTURE_ROOT}="$3"
    '{test}' --ignored --nocapture --quiet --exact agentd::update::activation::tests::stage_fixture_selfcheck |
        /usr/bin/awk '/^127\.0\.0\.1:[0-9]+$/ {{ print; fflush() }}'
    ;;
*) exit 1 ;;
esac
"#,
                support = serde_json::to_string(&super::super::stores::store_support()).unwrap(),
            ),
        )
        .unwrap();
        let source = paths.home.join("candidate.c");
        // Embed the signature in a Mach-O file so verification also passes
        // after byte-copying the signed fixture to .next.
        fs::write(
            &source,
            format!(
                "#include <unistd.h>\nint main(int n, char **v) {{ char *args[n+2]; args[0]=\"/bin/sh\"; args[1]={}; for (int i=1; i<=n; i++) args[i+1]=v[i]; execv(args[0], args); return 1; }}",
                serde_json::to_string(&script).unwrap(),
            ),
        )
        .unwrap();
        fs::create_dir_all(paths.binary.parent().unwrap()).unwrap();
        let installed_source = paths.home.join("installed.c");
        fs::write(
            &installed_source,
            "#include <stdio.h>\nint main(void) { puts(\"5.0.0\"); return 0; }\n",
        )
        .unwrap();
        for (program, args) in [
            (
                "/usr/bin/clang",
                vec![source.as_os_str(), OsStr::new("-o"), binary.as_os_str()],
            ),
            (
                "/usr/bin/codesign",
                vec![
                    OsStr::new("--force"),
                    OsStr::new("--sign"),
                    OsStr::new("-"),
                    OsStr::new("--deep"),
                    bundle.as_os_str(),
                ],
            ),
            (
                "/usr/bin/clang",
                vec![
                    installed_source.as_os_str(),
                    OsStr::new("-o"),
                    paths.binary.as_os_str(),
                ],
            ),
            (
                "/usr/bin/codesign",
                vec![
                    OsStr::new("--force"),
                    OsStr::new("--sign"),
                    OsStr::new("-"),
                    paths.binary.as_os_str(),
                ],
            ),
        ] {
            capture(Path::new(program), &args).await.unwrap();
        }
        fs::create_dir_all(&paths.root).unwrap();
        fs::create_dir_all(paths.plist.parent().unwrap()).unwrap();
        fs::write(&paths.plist, b"serving plist").unwrap();
        fs::write(paths.token(), b"fixture-token").unwrap();
        fs::set_permissions(paths.token(), fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(
            paths.root.join("config.json"),
            serde_json::to_vec(&serde_json::json!({"package_path": bundle})).unwrap(),
        )
        .unwrap();
        bundle
    }

    #[tokio::test]
    async fn plain_update_resumes_a_staged_retry_of_a_failed_package() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::under(
            home.path().canonicalize().unwrap(),
            "org.example.retry-update",
        );
        let package = signed_stage_fixture(&paths).await;
        let hash = package_hash(&package).unwrap();
        plist::to_file_xml(&paths.plist, &plist::Dictionary::new()).unwrap();

        let mut failure = super::super::receipt::tests::sample();
        failure.sha256 = hash.clone();
        let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
        lock.record_failure(
            &failure,
            &UpdateFailure {
                code: "candidate_startup".into(),
                detail: "fixture failed previously".into(),
            },
        )
        .unwrap();
        drop(lock);

        let update = |retry| {
            stage(
                &paths,
                &package,
                None,
                UpdateKind::Transition,
                UpdatePolicy::WhenIdle,
                retry,
                false,
            )
        };
        assert!(update(false).await.is_err());
        let staged = update(true).await.unwrap();
        assert_eq!(staged.state, UpdateState::Staged);
        assert!(resumes_staged_transition(&staged, &package, &hash));
        let resumed = update(false).await.unwrap();
        assert_eq!(resumed, staged);
        assert_eq!(hash_file(&paths.next_binary()).unwrap(), hash);
    }

    #[tokio::test]
    async fn interrupted_stage_and_package_preparation_leave_a_retryable_installation() {
        use super::super::files::faults::{Interrupt, Point};
        use std::fs;

        let home = tempfile::tempdir().unwrap();
        let paths = Paths::under(
            home.path().canonicalize().unwrap(),
            "org.example.stage-interrupt",
        );
        let package = signed_stage_fixture(&paths).await;
        let hash = package_hash(&package).unwrap();
        let installed = hash_file(&paths.binary).unwrap();
        assert_ne!(hash, installed);
        for (destination, point) in [
            (paths.next_binary(), Point::PartialCopy),
            (paths.next_plist(), Point::BeforeSync),
            (paths.next_plist(), Point::AfterRename),
        ] {
            let mut receipt = super::super::receipt::tests::sample();
            receipt.from = AGENT_VERSION.into();
            let fault = Interrupt::at(destination.clone(), point);
            let err = prepare_package(&paths, package.clone(), hash.clone(), &mut receipt)
                .await
                .unwrap_err();
            drop(fault);
            assert!(
                format!("{err:#}").contains("fixture interruption"),
                "{err:#}"
            );
            if point == Point::AfterRename {
                assert!(plist::Value::from_file(&destination).is_ok());
            } else {
                assert!(!destination.exists());
            }
            prepare_package(&paths, package.clone(), hash.clone(), &mut receipt)
                .await
                .unwrap();
            assert_eq!(hash_file(&paths.next_binary()).unwrap(), hash);
            assert_eq!(
                receipt.candidate_plist_sha256.unwrap(),
                hash_file(&paths.next_plist()).unwrap()
            );
            fs::remove_file(paths.next_binary()).unwrap();
            fs::remove_file(paths.next_plist()).unwrap();
        }
        for point in [Point::BeforeSync, Point::AfterRename] {
            let request = format!("fixture-{point:?}");
            let publish = || {
                stage(
                    &paths,
                    &package,
                    Some(&request),
                    UpdateKind::Update,
                    UpdatePolicy::WhenIdle,
                    false,
                    false,
                )
            };
            let fault = Interrupt::at(paths.root.join(".agent-update.json"), point);
            let err = publish().await.unwrap_err();
            drop(fault);
            assert!(
                format!("{err:#}").contains("fixture interruption"),
                "{err:#}"
            );
            let receipt = publish().await.unwrap();
            assert_eq!(receipt.state, UpdateState::Staged);
            assert_eq!(receipt.sha256, hash_file(&paths.next_binary()).unwrap());
            assert_eq!(
                receipt.candidate_plist_sha256.unwrap(),
                hash_file(&paths.next_plist()).unwrap()
            );
            let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
            lock.reset_for_first_install().unwrap();
        }
        assert_eq!(hash_file(&paths.binary).unwrap(), installed);
        assert_eq!(fs::read(&paths.plist).unwrap(), b"serving plist");
    }

    #[test]
    fn previous_image_may_serve_only_after_guard_progress_stalls() {
        let start = Instant::now();
        let mut progress = StartupProgress {
            last: None,
            since: start,
        };
        let timeout = Duration::from_secs(60);
        let mut receipt = super::super::receipt::tests::sample();
        receipt.state = UpdateState::Activating;
        receipt.prev_sha256 = Some("previous".into());
        receipt.candidate_generation = Some("next launch".into());
        assert!(!progress.stalled(receipt.clone(), Some(1), start, timeout));
        assert!(!progress.stalled(
            receipt.clone(),
            Some(1),
            start + Duration::from_secs(59),
            timeout
        ));
        assert!(!progress.stalled(receipt.clone(), Some(2), start + timeout, timeout));
        let changed = start + Duration::from_secs(100);
        receipt.state = UpdateState::Restoring;
        assert!(!progress.stalled(receipt.clone(), Some(2), changed, timeout));
        assert!(progress.stalled(receipt.clone(), Some(2), changed + timeout, timeout));
        assert!(is_previous_process(&receipt, "previous", None));
        assert!(!is_previous_process(&receipt, &receipt.sha256, None));
        receipt.prev_sha256 = Some(receipt.sha256.clone());
        assert!(!is_previous_process(
            &receipt,
            &receipt.sha256,
            Some("next launch")
        ));
        assert!(is_previous_process(&receipt, &receipt.sha256, None));
    }

    #[tokio::test]
    async fn first_install_repairs_a_half_present_pair_without_a_backup() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::under(home.path().to_owned(), "org.example.first-install");
        std::fs::create_dir_all(&paths.root).unwrap();
        std::fs::create_dir_all(paths.plist.parent().unwrap()).unwrap();
        plist::to_file_xml(&paths.plist, &plist::Dictionary::new()).unwrap();
        let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
        assert!(needs_first_install(&paths, &lock).await.unwrap());

        std::fs::create_dir_all(paths.prev_binary().parent().unwrap()).unwrap();
        std::fs::write(paths.prev_binary(), b"retained agent").unwrap();
        std::fs::copy(&paths.plist, paths.prev_plist()).unwrap();
        RetainedBackup {
            sha256: hash_file(&paths.prev_binary()).unwrap(),
            plist_sha256: hash_file(&paths.prev_plist()).unwrap(),
        }
        .write(&lock)
        .unwrap();
        assert!(!needs_first_install(&paths, &lock).await.unwrap());
        std::fs::remove_file(paths.prev_plist()).unwrap();
        assert!(needs_first_install(&paths, &lock).await.unwrap());
    }

    #[tokio::test]
    async fn damaged_install_uses_only_a_verified_retained_signing_reference() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::under(home.path().to_owned(), "org.example.repair-signature");
        let package = signed_stage_fixture(&paths).await;
        plist::to_file_xml(&paths.plist, &plist::Dictionary::new()).unwrap();

        let retain = || {
            RetainedBackup {
                sha256: hash_file(&paths.prev_binary()).unwrap(),
                plist_sha256: hash_file(&paths.prev_plist()).unwrap(),
            }
            .write(&UpdateLock::try_acquire(&paths.root).unwrap().unwrap())
            .unwrap();
        };
        fs::copy(
            super::super::package::package_binary(&package),
            paths.prev_binary(),
        )
        .unwrap();
        fs::copy(&paths.plist, paths.prev_plist()).unwrap();
        retain();
        fs::remove_file(&paths.binary).unwrap();
        fs::write(&paths.binary, b"damaged installed image").unwrap();

        let repair = stage(
            &paths,
            &package,
            None,
            UpdateKind::Transition,
            UpdatePolicy::Now,
            false,
            false,
        )
        .await
        .unwrap();
        assert!(repair.use_retained_backup);
        assert_eq!(repair.state, UpdateState::Staged);
        assert_eq!(hash_file(&paths.next_binary()).unwrap(), repair.sha256);

        fs::remove_file(paths.prev_binary()).unwrap();
        fs::copy("/usr/bin/true", paths.prev_binary()).unwrap();
        assert!(update_signing_requirement(&paths, true).await.is_err());
        retain();
        let requirement = update_signing_requirement(&paths, true)
            .await
            .unwrap()
            .unwrap();
        super::super::package::verify_signature(Path::new("/usr/bin/true"), Some(&requirement))
            .await
            .unwrap();
        let error = prepare_package(&paths, package, repair.sha256.clone(), &mut repair.clone())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("same publisher"), "{error:#}");

        // A receipt staged by an older installer still gets checked before
        // making rollback copies or loading the guard.
        let error = blocking(move || Ok(arm(&paths, &repair, &Launchd::current()).err().unwrap()))
            .await
            .unwrap();
        assert!(error.to_string().contains("same publisher"), "{error:#}");
    }

    #[tokio::test]
    async fn a_committed_transition_resumes_without_the_staged_image() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::under(home.path().to_owned(), "org.example.resume-activation");
        fs::create_dir_all(&paths.root).unwrap();
        let mut starting = super::super::receipt::tests::sample();
        starting.kind = UpdateKind::Transition;
        starting.state = UpdateState::Starting;
        starting.finalized = false;
        let lock = UpdateLock::try_acquire(&paths.root).unwrap().unwrap();
        lock.write(&starting).unwrap();
        let resume = blocking({
            let paths = paths.clone();
            let receipt = starting.clone();
            move || apply_staged_at(paths, receipt)
        });
        let finish = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            starting.transition(UpdateState::Done).unwrap();
            starting.finalized = true;
            lock.write(&starting).unwrap();
        };
        let (result, ()) = tokio::join!(resume, finish);
        result.unwrap();
    }

    #[tokio::test]
    async fn failed_repair_preserves_the_read_only_fence() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::under(home.path().to_owned(), "org.example.repair-fence");
        std::fs::create_dir_all(&paths.root).unwrap();
        let bundle = home.path().join("Untrusted.app");
        let candidate = super::super::package::package_binary(&bundle);
        std::fs::create_dir_all(candidate.parent().unwrap()).unwrap();
        std::fs::write(&candidate, b"fixture candidate").unwrap();
        plist::to_file_xml(
            bundle.join("Contents/Info.plist"),
            &plist::Dictionary::new(),
        )
        .unwrap();
        std::fs::write(
            paths.root.join("config.json"),
            serde_json::to_vec(&serde_json::json!({"package_path":bundle})).unwrap(),
        )
        .unwrap();

        let mut previous = super::super::receipt::tests::sample();
        previous.state = UpdateState::Failed;
        previous.finalized = true;
        previous.last_error = Some(UpdateFailure {
            code: "restore_failed".into(),
            detail: "fixture restore exhausted its attempts".into(),
        });
        UpdateLock::try_acquire(&paths.root)
            .unwrap()
            .unwrap()
            .write(&previous)
            .unwrap();

        let rejected = stage(
            &paths,
            &bundle,
            Some("new repair"),
            UpdateKind::Update,
            UpdatePolicy::Now,
            false,
            false,
        )
        .await
        .unwrap_err();
        assert!(rejected.to_string().contains("wrong bundle identifier"));
        let mut failed = Receipt::read(&paths.root).unwrap().unwrap();
        assert_eq!(failed.request_id, "new repair");
        assert_eq!(failed.repair_only_hash(), Some(previous.sha256.as_str()));
        assert_ne!(failed.sha256, previous.sha256);
        failed.finalized = false;
        failed.state = UpdateState::Starting;
        failed.transition(UpdateState::Done).unwrap();
        assert_eq!(failed.repair_only_hash(), None);
    }

    #[test]
    fn only_candidate_writes_done() {
        let root = tempfile::tempdir().unwrap();
        let mut starting = super::super::receipt::tests::sample();
        starting.state = UpdateState::Starting;
        starting.arm_nonce = Some("armed".into());
        starting.candidate_generation = Some("loaded candidate definition".into());
        UpdateLock::try_acquire(root.path())
            .unwrap()
            .unwrap()
            .write(&starting)
            .unwrap();
        assert!(commit_starting(
            root.path(),
            &starting,
            "previous image",
            starting.candidate_generation.as_deref()
        )
        .is_err());
        assert!(commit_starting(
            root.path(),
            &starting,
            &starting.sha256,
            Some("old launchd definition")
        )
        .is_err());
        assert_eq!(
            Receipt::read(root.path()).unwrap().unwrap().state,
            UpdateState::Starting
        );
        let lock = UpdateLock::try_acquire(root.path()).unwrap().unwrap();
        let mut rejected = starting.clone();
        rejected.state = UpdateState::Restoring;
        lock.write(&rejected).unwrap();
        drop(lock);
        assert!(commit_starting(
            root.path(),
            &starting,
            &starting.sha256,
            starting.candidate_generation.as_deref()
        )
        .is_err());
    }

    #[test]
    fn done_before_store_changes() {
        let root = tempfile::tempdir().unwrap();
        let mut starting = super::super::receipt::tests::sample();
        starting.state = UpdateState::Starting;
        starting.arm_nonce = Some("armed".into());
        starting.candidate_generation = Some("fixture".into());
        UpdateLock::try_acquire(root.path())
            .unwrap()
            .unwrap()
            .write(&starting)
            .unwrap();
        commit_starting(root.path(), &starting, &starting.sha256, Some("fixture")).unwrap();
        assert_eq!(
            Receipt::read(root.path()).unwrap().unwrap().state,
            UpdateState::Done
        );
        let production = include_str!("../server.rs")
            .split("pub async fn serve_at(")
            .nth(1)
            .unwrap();
        // These startup operations can write a one-way receipt or admit RPCs.
        // The candidate must prove the bound listener before reaching them.
        let bind = production.find("TcpListeners::bind").unwrap();
        let commit = production.find("super::update::candidate_commit").unwrap();
        assert!(bind < commit);
        for boundary in [
            "CatalogService::for_agent",
            "with_task_host(&task_root)",
            "listeners.serve(",
        ] {
            assert!(commit < production.find(boundary).unwrap(), "{boundary}");
        }
    }
}
