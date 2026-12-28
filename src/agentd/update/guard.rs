use std::{
    fs,
    io::{ErrorKind, Write},
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use super::{
    arm::{Arm, Watch, TICK},
    files::{copy_checked, hash_file, write_synced},
    paths::Paths,
    receipt::{
        read_json, sync_directory, Receipt, RetainedBackup, UpdateFailure, UpdateKind, UpdateLock,
        UpdateState,
    },
    supervisor::{Launchd, Supervisor},
};

#[cfg(test)]
pub(super) mod tests;

const ATTEMPTS_FILE: &str = ".agent-update-guard-attempts.json";

pub(super) fn clear_first_install(lock: &UpdateLock) -> Result<()> {
    lock.remove(ATTEMPTS_FILE)
}
const ATTEMPT_LIMIT: u8 = 5;
const LOCK_WAIT: Duration = Duration::from_secs(5);
const BOOTOUT_WAIT: Duration = Duration::from_secs(30);

pub fn run() -> Result<()> {
    let paths = Paths::live()?;
    let supervisor = Launchd::current();
    if supervisor
        .job(&paths.guard_label())?
        .and_then(|job| job.pid)
        != Some(std::process::id() as i32)
    {
        bail!("update-guard must be started by its launchd job");
    }
    supervise(&paths, &supervisor)
}

pub(super) fn supervise(paths: &Paths, supervisor: &impl Supervisor) -> Result<()> {
    let mut watched: Option<(Arm, Watch)> = None;
    loop {
        let receipt = Receipt::read(&paths.root)?;
        if let Some(receipt) = receipt.as_ref().filter(|receipt| actionable(receipt)) {
            if let Err(error) = run_state(paths, supervisor, receipt, &mut watched) {
                eprintln!(
                    "[update guard] {} {:?}: {error:#}",
                    receipt.request_id, receipt.state
                );
                return Err(error);
            }
            continue;
        }
        match watch_arm(paths, &mut watched)? {
            true => continue,
            false => return Ok(()),
        }
    }
}

fn actionable(receipt: &Receipt) -> bool {
    !receipt.finalized && (receipt.state.is_end() || !receipt.state.can_cancel())
}

pub(super) fn watch_arm(paths: &Paths, watched: &mut Option<(Arm, Watch)>) -> Result<bool> {
    let current = Arm::read(&paths.root)?;
    if let Some((last, watch)) = watched.as_ref() {
        if current.as_ref() == Some(last) && !watch.exited(TICK)? {
            return Ok(true);
        }
    }
    *watched = None;
    let Some(current) = current else {
        return Ok(false);
    };
    if let Some(watch) = current.watch_and_ack(&paths.root)? {
        *watched = Some((current, watch));
        return Ok(true);
    }
    let lock = UpdateLock::acquire(&paths.root, LOCK_WAIT)?;
    current.remove_if_current(&lock)?;
    // A committing activator holds this same lock. The next read sees either
    // its durable receipt or the latest arm, including a successor's nonce.
    Ok(true)
}

#[derive(Debug, Deserialize, Serialize)]
struct Attempts {
    nonce: Option<String>,
    state: UpdateState,
    count: u8,
}

fn attempts_for(root: &Path, receipt: &Receipt) -> Result<Option<Attempts>> {
    Ok(read_json::<Attempts>(&root.join(ATTEMPTS_FILE))?
        .filter(|row| row.nonce == receipt.arm_nonce && row.state == receipt.state))
}

pub(super) fn current_attempt(root: &Path, receipt: &Receipt) -> Result<u8> {
    Ok(attempts_for(root, receipt)?.map_or(0, |attempt| attempt.count))
}

fn count_attempt(root: &Path, receipt: &Receipt) -> Result<u8> {
    let file = root.join(ATTEMPTS_FILE);
    let mut attempts = attempts_for(root, receipt)?.unwrap_or(Attempts {
        nonce: receipt.arm_nonce.clone(),
        state: receipt.state,
        count: 0,
    });
    attempts.count = attempts.count.saturating_add(1);
    write_synced(&file, 0o600, |output| {
        serde_json::to_writer(output, &attempts)?;
        Ok(())
    })?;
    Ok(attempts.count)
}

fn run_state(
    paths: &Paths,
    supervisor: &impl Supervisor,
    snapshot: &Receipt,
    watched: &mut Option<(Arm, Watch)>,
) -> Result<()> {
    use UpdateState::*;
    let attempt = count_attempt(&paths.root, snapshot)?;
    match snapshot.state {
        Activating if attempt > ATTEMPT_LIMIT => begin_restore(
            paths,
            supervisor,
            snapshot,
            "activation retry limit reached",
        ),
        Activating => activate(paths, supervisor, snapshot),
        Starting if attempt > ATTEMPT_LIMIT => begin_restore(
            paths,
            supervisor,
            snapshot,
            "candidate startup retry limit reached",
        ),
        Starting => wait_starting(paths, supervisor, snapshot, watched, Instant::now),
        Restoring => {
            if attempt > ATTEMPT_LIMIT {
                restore_failed(paths, supervisor, snapshot, "restore retry limit reached")
            } else {
                restore(paths, supervisor, snapshot)
            }
        }
        RolledBack | Failed if attempt > ATTEMPT_LIMIT => {
            let Some((lock, mut latest)) = reacquire(paths, snapshot)? else {
                return Ok(());
            };
            latest.state = Failed;
            mark_repair_only(paths, &mut latest);
            latest.last_error = Some(UpdateFailure {
                code: "restore_failed".into(),
                detail: "launchd could not load the restored agent after five attempts".into(),
            });
            latest.finalized = true;
            lock.write(&latest)?;
            drop(lock);
            if let Err(error) = ensure_loaded(paths, supervisor) {
                eprintln!("[update guard] could not load the remaining agent pair: {error:#}");
            }
            Ok(())
        }
        Done => {
            let outcome = if attempt <= ATTEMPT_LIMIT {
                finalize(paths, supervisor, snapshot)
            } else {
                Err(anyhow::anyhow!("interrupted finalization"))
            };
            match outcome {
                Err(error) if attempt >= ATTEMPT_LIMIT => {
                    let Some((lock, mut latest)) = reacquire(paths, snapshot)? else {
                        return Ok(());
                    };
                    consume_arm(&lock, &latest)?;
                    latest.finalized = true;
                    lock.write(&latest)?;
                    eprintln!(
                        "[update guard] {} done finalization exhausted its attempts: {error:#}",
                        latest.request_id
                    );
                    Ok(())
                }
                result => result,
            }
        }
        RolledBack | Failed => finalize(paths, supervisor, snapshot),
        state => bail!("unexpected state {state:?} in the update guard"),
    }
}

fn same_receipt(left: &Receipt, right: &Receipt) -> bool {
    left.request_id == right.request_id && left.arm_nonce == right.arm_nonce
}

fn reacquire(paths: &Paths, snapshot: &Receipt) -> Result<Option<(UpdateLock, Receipt)>> {
    let lock = UpdateLock::acquire(&paths.root, LOCK_WAIT)?;
    match lock.read()? {
        Some(value) if same_receipt(snapshot, &value) && snapshot.state == value.state => {
            Ok(Some((lock, value)))
        }
        _ => Ok(None),
    }
}

fn bootout(paths: &Paths, supervisor: &impl Supervisor) -> Result<()> {
    if supervisor.job(&paths.label)?.is_none() {
        return Ok(());
    }
    let command = supervisor.bootout(&paths.label);
    let deadline = Instant::now() + BOOTOUT_WAIT;
    loop {
        if supervisor.job(&paths.label)?.is_none() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!(
                "{} remained loaded 30 seconds after bootout: {:?}",
                paths.label,
                command.err()
            );
        }
        std::thread::sleep(TICK);
    }
}

fn ensure_loaded(paths: &Paths, supervisor: &impl Supervisor) -> Result<()> {
    if supervisor.job(&paths.label)?.is_some() {
        return Ok(());
    }
    match supervisor.bootstrap(&paths.plist) {
        Ok(()) => Ok(()),
        Err(error) => {
            // Another client may have loaded the current plist concurrently.
            if supervisor.job(&paths.label)?.is_some() {
                Ok(())
            } else {
                Err(error)
            }
        }
    }
}

fn ensure_candidate(paths: &Paths, supervisor: &impl Supervisor, receipt: &Receipt) -> Result<()> {
    let generation = receipt
        .candidate_generation
        .as_deref()
        .context("missing candidate launchd generation")?;
    if let Some(job) = supervisor.job(&paths.label)? {
        if job.generation.as_deref() == Some(generation) {
            return Ok(());
        }
        bootout(paths, supervisor)?;
    }
    ensure_loaded(paths, supervisor)?;
    if supervisor
        .job(&paths.label)?
        .and_then(|job| job.generation)
        .as_deref()
        != Some(generation)
    {
        bail!("launchd did not load the recorded candidate plist");
    }
    Ok(())
}

fn verified_copy(source: &Path, dest: &Path, temp: &Path, mode: u32, expected: &str) -> Result<()> {
    if hash_file(dest).is_ok_and(|hash| hash == expected) {
        return Ok(());
    }
    copy_checked(source, dest, temp, mode, expected)
}

fn consume_arm(lock: &UpdateLock, receipt: &Receipt) -> Result<()> {
    if let Some(arm) = Arm::read(lock.root())? {
        if receipt.arm_nonce.as_deref() == Some(&arm.nonce) {
            arm.remove_if_current(lock)?;
        }
    }
    Ok(())
}

fn activate(paths: &Paths, supervisor: &impl Supervisor, snapshot: &Receipt) -> Result<()> {
    {
        let Some((lock, receipt)) = reacquire(paths, snapshot)? else {
            return Ok(());
        };
        consume_arm(&lock, &receipt)?;
    }
    bootout(paths, supervisor)?;
    let Some((lock, mut receipt)) = reacquire(paths, snapshot)? else {
        return Ok(());
    };
    let plist_hash = receipt
        .candidate_plist_sha256
        .as_deref()
        .context("missing candidate plist hash")?;
    let next = paths.next_binary();
    let next_plist = paths.next_plist();
    if !hash_file(&next).is_ok_and(|hash| hash == receipt.sha256)
        || !hash_file(&next_plist).is_ok_and(|hash| hash == plist_hash)
    {
        receipt.last_error = Some(UpdateFailure {
            code: "candidate_never_ran".into(),
            detail: "verified activation inputs changed".into(),
        });
        receipt.transition(UpdateState::Restoring)?;
        return lock.write(&receipt);
    }
    verified_copy(
        &next,
        &paths.binary,
        paths.binary.parent().context("missing binary parent")?,
        0o755,
        &receipt.sha256,
    )?;
    verified_copy(&next_plist, &paths.plist, &paths.root, 0o600, plist_hash)?;
    receipt.transition(UpdateState::Starting)?;
    lock.write(&receipt)?;
    drop(lock);
    bootout(paths, supervisor)?;
    match ensure_candidate(paths, supervisor, &receipt) {
        Ok(()) => Ok(()),
        Err(error) => begin_restore(paths, supervisor, &receipt, &format!("{error:#}")),
    }
}

fn wait_starting(
    paths: &Paths,
    supervisor: &impl Supervisor,
    snapshot: &Receipt,
    watched: &mut Option<(Arm, Watch)>,
    mut awake_now: impl FnMut() -> Instant,
) -> Result<()> {
    if !hash_file(&paths.binary).is_ok_and(|hash| hash == snapshot.sha256)
        || !hash_file(&paths.plist)
            .is_ok_and(|hash| snapshot.candidate_plist_sha256.as_deref() == Some(&hash))
    {
        return begin_restore(
            paths,
            supervisor,
            snapshot,
            "the installed candidate pair changed",
        );
    }
    if let Err(error) = ensure_candidate(paths, supervisor, snapshot) {
        return begin_restore(paths, supervisor, snapshot, &format!("{error:#}"));
    }
    let deadline = awake_now() + Duration::from_secs(snapshot.deadline_secs);
    while awake_now() < deadline {
        let Some(latest) = Receipt::read(&paths.root)? else {
            bail!("starting receipt disappeared")
        };
        if latest.state != UpdateState::Starting || !same_receipt(&latest, snapshot) {
            return Ok(());
        }
        if !watch_arm(paths, watched)? {
            std::thread::sleep(TICK);
        }
    }
    begin_restore(
        paths,
        supervisor,
        snapshot,
        "candidate did not commit done before the awake-time deadline",
    )
}

fn begin_restore(
    paths: &Paths,
    supervisor: &impl Supervisor,
    snapshot: &Receipt,
    detail: &str,
) -> Result<()> {
    let lock_wait = if cfg!(test) {
        Duration::from_millis(30)
    } else {
        LOCK_WAIT
    };
    let lock = match UpdateLock::acquire(&paths.root, lock_wait) {
        Ok(lock) => lock,
        Err(_) => match UpdateLock::try_acquire(&paths.root)? {
            Some(lock) => lock,
            None => {
                bootout(paths, supervisor)?;
                UpdateLock::acquire(&paths.root, LOCK_WAIT)?
            }
        },
    };
    let mut receipt = lock.read()?.context("update receipt disappeared")?;
    if !same_receipt(&receipt, snapshot) || receipt.state != snapshot.state {
        return Ok(());
    }
    receipt.last_error = Some(UpdateFailure {
        code: if receipt.state == UpdateState::Activating {
            "candidate_never_ran"
        } else {
            "candidate_startup"
        }
        .into(),
        detail: detail.into(),
    });
    receipt.transition(UpdateState::Restoring)?;
    lock.write(&receipt)
}

fn restore(paths: &Paths, supervisor: &impl Supervisor, snapshot: &Receipt) -> Result<()> {
    bootout(paths, supervisor)?;
    let Some((lock, mut receipt)) = reacquire(paths, snapshot)? else {
        return Ok(());
    };
    consume_arm(&lock, &receipt)?;
    let old = receipt
        .prev_sha256
        .as_deref()
        .context("missing previous executable hash")?;
    let old_plist = receipt
        .prev_plist_sha256
        .as_deref()
        .context("missing previous plist hash")?;
    let equal = old == receipt.sha256;
    verified_copy(
        &paths.old_binary(),
        &paths.binary,
        paths.binary.parent().context("missing binary parent")?,
        0o755,
        old,
    )?;
    verified_copy(
        &paths.old_plist(),
        &paths.plist,
        &paths.root,
        0o600,
        old_plist,
    )?;
    if receipt.restore_origin == Some(UpdateState::Starting) || receipt.kind == UpdateKind::Rollback
    {
        let failure = receipt
            .last_error
            .as_ref()
            .context("missing failure on a rejected package")?;
        lock.record_failure(&receipt, failure)?;
    }
    receipt.transition(if equal {
        UpdateState::Failed
    } else {
        UpdateState::RolledBack
    })?;
    lock.write(&receipt)
}

fn restore_failed(
    paths: &Paths,
    supervisor: &impl Supervisor,
    snapshot: &Receipt,
    detail: &str,
) -> Result<()> {
    let Some((lock, mut receipt)) = reacquire(paths, snapshot)? else {
        return Ok(());
    };
    mark_repair_only(paths, &mut receipt);
    receipt.last_error = Some(UpdateFailure {
        code: "restore_failed".into(),
        detail: detail.into(),
    });
    receipt.transition(UpdateState::Failed)?;
    lock.write(&receipt)?;
    drop(lock);
    ensure_loaded(paths, supervisor)
}

fn mark_repair_only(paths: &Paths, receipt: &mut Receipt) {
    if receipt.prev_sha256.as_deref() != Some(&receipt.sha256)
        && hash_file(&paths.binary).is_ok_and(|installed| installed == receipt.sha256)
    {
        receipt.repair_only_sha256 = Some(receipt.sha256.clone());
    }
}

fn finalize(paths: &Paths, supervisor: &impl Supervisor, snapshot: &Receipt) -> Result<()> {
    if reacquire(paths, snapshot)?.is_none() {
        return Ok(());
    }
    if snapshot.state == UpdateState::Done {
        ensure_candidate(paths, supervisor, snapshot)?;
    } else {
        // The guard may have died immediately after persisting the restored
        // state. Discard any launchd definition loaded before that write.
        bootout(paths, supervisor)?;
        ensure_loaded(paths, supervisor)?;
    }
    let Some((lock, mut receipt)) = reacquire(paths, snapshot)? else {
        return Ok(());
    };
    consume_arm(&lock, &receipt)?;
    if receipt.state == UpdateState::Done {
        let old = receipt
            .prev_sha256
            .as_deref()
            .context("missing previous executable hash")?;
        let old_plist = receipt
            .prev_plist_sha256
            .as_deref()
            .context("missing previous plist hash")?;
        if old != receipt.sha256 {
            verified_copy(
                &paths.old_binary(),
                &paths.prev_binary(),
                paths.binary.parent().context("missing binary parent")?,
                0o755,
                old,
            )?;
            verified_copy(
                &paths.old_plist(),
                &paths.prev_plist(),
                &paths.root,
                0o600,
                old_plist,
            )?;
            RetainedBackup {
                sha256: old.to_owned(),
                plist_sha256: old_plist.to_owned(),
            }
            .write(&lock)?;
        }
    }
    // Publish the durable state before retiring inputs. A crash during
    // cleanup can only leave sealed artifacts for the next preparer.
    receipt.finalized = true;
    lock.write(&receipt)?;
    if receipt
        .last_error
        .as_ref()
        .is_some_and(|error| error.code == "restore_failed")
    {
        return Ok(());
    }
    for path in [
        paths.next_binary(),
        paths.old_binary(),
        paths.next_plist(),
        paths.old_plist(),
    ] {
        match fs::remove_file(&path) {
            Ok(()) => sync_directory(path.parent().context("missing staging parent")?)?,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("remove {}", path.display())),
        }
    }
    Ok(())
}

pub(super) fn prepare(
    paths: &Paths,
    supervisor: &impl Supervisor,
    binary: &Path,
    verified_hash: &str,
) -> Result<()> {
    let guard_binary = paths.guard_binary();
    if !hash_file(&guard_binary).is_ok_and(|hash| hash == verified_hash) {
        copy_checked(
            binary,
            &guard_binary,
            guard_binary
                .parent()
                .context("missing guard binary parent")?,
            0o755,
            verified_hash,
        )?;
    }
    let plist = paths.guard_plist();
    if !plist.try_exists()? {
        let mut dictionary = plist::Dictionary::new();
        dictionary.insert("Label".into(), paths.guard_label().into());
        dictionary.insert("RunAtLoad".into(), true.into());
        dictionary.insert(
            "KeepAlive".into(),
            plist::Value::Dictionary([("SuccessfulExit", false)].into_iter().collect()),
        );
        dictionary.insert(
            "ProgramArguments".into(),
            plist::Value::Array(vec![
                guard_binary
                    .to_str()
                    .context("non-UTF8 guard binary path")?
                    .into(),
                "update-guard".into(),
            ]),
        );
        dictionary.insert(
            "StandardErrorPath".into(),
            paths
                .root
                .join("agent-update-guard.log")
                .to_str()
                .context("non-UTF8 guard log path")?
                .into(),
        );
        write_synced(&plist, 0o600, |file| {
            plist::Value::Dictionary(dictionary).to_writer_xml(&mut *file)?;
            file.flush()?;
            Ok(())
        })?;
    }
    let label = paths.guard_label();
    if supervisor.job(&label)?.is_none() {
        supervisor.bootstrap(&plist)?;
    }
    if supervisor.job(&label)?.is_none() {
        bail!("guard unavailable: launchd did not load {label}");
    }
    Ok(())
}
