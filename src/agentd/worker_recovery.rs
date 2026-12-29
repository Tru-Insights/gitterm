use std::{io::ErrorKind, path::Path};

use chrono::{DateTime, Utc};
use gitterm_core::{
    tasks::{
        TaskStore, WorkerExitDisposition, WorkerExitReceipt, WorkerRecoveryEvidence,
        WorkerRecoveryReason, WorkerRecoveryTarget,
    },
    worker_process::{recorded_launch_is_live, recorded_launch_matches},
};

use super::task_store_handoff::TaskLeases;

pub(super) struct RecoveryCheck {
    pub target: WorkerRecoveryTarget,
    after_restart: bool,
    stop_attempted: bool,
}

impl RecoveryCheck {
    pub(super) fn new(target: WorkerRecoveryTarget, after_restart: bool) -> Self {
        Self {
            target,
            after_restart,
            stop_attempted: false,
        }
    }

    pub(super) fn prepare(&self, store: &TaskStore, startup: bool) -> Option<(bool, bool)> {
        if !store.worker_recovery_is_current(&self.target) {
            return None;
        }
        Some((
            startup || !store.has_worker_recovery_fence(&self.target),
            owns_unresolved_guard(store, &self.target),
        ))
    }

    pub(super) fn sweep(
        &mut self,
        receipts: &Path,
        (log_failures, owns_guard): (bool, bool),
    ) -> WorkerRecoveryEvidence {
        inspect_target(
            receipts,
            &self.target,
            log_failures,
            self.after_restart,
            owns_guard.then_some(&mut self.stop_attempted),
        )
    }
}

pub(super) fn reconcile(
    store: &mut TaskStore,
    checks: Vec<RecoveryCheck>,
    receipts: &Path,
    leases: &TaskLeases,
    startup: bool,
) -> Result<Vec<RecoveryCheck>, String> {
    let mut current = Vec::with_capacity(checks.len());
    let mut observed = Vec::with_capacity(checks.len());
    for mut check in checks {
        if let Some(options) = check.prepare(store, startup) {
            observed.push((check.target.clone(), check.sweep(receipts, options)));
            current.push(check);
        }
    }
    let boot_time = if startup
        && observed.iter().any(|(_, evidence)| {
            matches!(
                evidence,
                WorkerRecoveryEvidence::Fenced(
                    WorkerRecoveryReason::MissingIdentity | WorkerRecoveryReason::MissingSession
                )
            )
        }) {
        system_boot_time()
    } else {
        None
    };
    commit_observations(store, &observed, receipts, leases, startup, boot_time)?;
    Ok(current
        .into_iter()
        .zip(observed)
        .filter_map(|(check, (target, evidence))| {
            needs_recheck(store, &target, &evidence).then_some(check)
        })
        .collect())
}

pub(super) fn commit_observations(
    store: &mut TaskStore,
    observed: &[(WorkerRecoveryTarget, WorkerRecoveryEvidence)],
    receipts: &Path,
    leases: &TaskLeases,
    startup: bool,
    boot_time: Option<DateTime<Utc>>,
) -> Result<(), String> {
    store
        .reconcile_worker_recovery(
            observed,
            &Utc::now().to_rfc3339(),
            startup,
            boot_time,
            || leases.backup_worker_migration(),
        )
        .map_err(|error| error.to_string())?;
    for (target, evidence) in observed {
        if matches!(evidence, WorkerRecoveryEvidence::Drained(_)) {
            consume_committed_receipt(store, receipts, target);
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn system_boot_time() -> Option<DateTime<Utc>> {
    let mut boot = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut size = std::mem::size_of_val(&boot);
    // sysctl writes the timeval and the byte count into caller-owned storage.
    let result = unsafe {
        libc::sysctlbyname(
            c"kern.boottime".as_ptr(),
            std::ptr::from_mut(&mut boot).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        eprintln!(
            "[agent] read kern.boottime for worker recovery: {}",
            std::io::Error::last_os_error()
        );
        return None;
    }
    if size == std::mem::size_of_val(&boot)
        && boot.tv_sec > 0
        && (0..1_000_000).contains(&boot.tv_usec)
    {
        let time = DateTime::from_timestamp(boot.tv_sec, boot.tv_usec as u32 * 1_000);
        if time.is_some_and(|time| time <= Utc::now()) {
            return time;
        }
    }
    eprintln!("[agent] invalid kern.boottime for worker recovery");
    None
}

#[cfg(not(target_os = "macos"))]
fn system_boot_time() -> Option<DateTime<Utc>> {
    None
}

pub(super) fn needs_recheck(
    store: &TaskStore,
    target: &WorkerRecoveryTarget,
    evidence: &WorkerRecoveryEvidence,
) -> bool {
    matches!(evidence, WorkerRecoveryEvidence::Fenced(_))
        && store.worker_recovery_is_current(target)
        && store.has_worker_recovery_fence(target)
}

fn owns_unresolved_guard(store: &TaskStore, target: &WorkerRecoveryTarget) -> bool {
    let Some(session_id) = target.session_id.as_deref().filter(|_| target.guarded) else {
        return false;
    };
    store
        .tasks()
        .get(target.task_index)
        .filter(|task| task.task_id == target.task_id)
        .or_else(|| store.get(&target.task_id))
        .is_some_and(|task| {
            task.sessions.iter().any(|session| {
                session.task_session_id == session_id
                    && session.launch_identity == target.identity
                    && session
                        .worker
                        .as_ref()
                        .is_some_and(|worker| worker.guarded && worker.exit.is_none())
            }) && !task
                .worker_folder_releases
                .iter()
                .any(|release| release.fence.session_id.as_deref() == Some(session_id))
        })
}

/// Never sends a signal. While a current guard still owns the session it
/// alone can establish drain by publishing its receipt.
pub(super) fn inspect(
    receipts: &Path,
    target: &WorkerRecoveryTarget,
    log_failures: bool,
    startup: bool,
) -> WorkerRecoveryEvidence {
    inspect_target(receipts, target, log_failures, startup, None)
}

fn inspect_target(
    receipts: &Path,
    target: &WorkerRecoveryTarget,
    log_failures: bool,
    after_restart: bool,
    stop_attempted: Option<&mut bool>,
) -> WorkerRecoveryEvidence {
    let Some(identity) = target.identity.as_ref() else {
        let reason = if target.session_id.is_some() {
            WorkerRecoveryReason::MissingIdentity
        } else {
            WorkerRecoveryReason::MissingSession
        };
        return check_checkout(target, WorkerRecoveryEvidence::Fenced(reason), log_failures);
    };
    let disposition = if after_restart {
        WorkerExitDisposition::Interrupted
    } else {
        WorkerExitDisposition::GuardFailed
    };
    let mut unreadable_receipt = false;
    if target.guarded {
        match receipt_for(receipts, target) {
            Ok(Some(receipt)) if receipt.leader == *identity => {
                return inspect_receipt(
                    target,
                    &receipt,
                    disposition,
                    log_failures,
                    stop_attempted,
                );
            }
            Ok(None) => (),
            Ok(Some(_)) => {
                unreadable_receipt = true;
                log_inspection_failure(target, log_failures, "worker receipt identity changed");
            }
            Err(error) => {
                unreadable_receipt = true;
                log_inspection_failure(target, log_failures, &error);
            }
        }
    }
    match inspect_launch(identity, target.guarded) {
        Ok(false) => {
            let fallback = if unreadable_receipt {
                WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::InspectionUnavailable)
            } else {
                WorkerRecoveryEvidence::Drained(disposition)
            };
            check_checkout(target, fallback, log_failures)
        }
        Ok(true) => WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::LiveWorker),
        Err(error) => inspection_failed(target, log_failures, &error),
    }
}

fn inspect_receipt(
    target: &WorkerRecoveryTarget,
    receipt: &WorkerExitReceipt,
    lost_guard: WorkerExitDisposition,
    log_failures: bool,
    stop_attempted: Option<&mut bool>,
) -> WorkerRecoveryEvidence {
    let inspect = || -> Result<WorkerRecoveryEvidence, String> {
        let drain_proven = receipt.disposition.proves_drain()
            && !receipt.tracking_failed
            && (!target.tracks_groups || receipt.has_group_tracking());
        if !drain_proven && recorded_launch_matches(&receipt.leader)? == Some(true) {
            return Ok(WorkerRecoveryEvidence::Fenced(
                WorkerRecoveryReason::LiveWorker,
            ));
        }
        let groups = receipt_groups_live(receipt);
        let marked = probe_receipt_marker(receipt, stop_attempted.filter(|_| !drain_proven));
        if matches!(groups, Ok(true)) || matches!(marked, Ok(true)) {
            return Ok(WorkerRecoveryEvidence::Fenced(
                WorkerRecoveryReason::TrackedGroupsLive,
            ));
        }
        marked?;
        groups?;
        if drain_proven {
            return Ok(WorkerRecoveryEvidence::Drained(receipt.disposition));
        }
        if inspect_launch(&receipt.leader, true)? {
            return Ok(WorkerRecoveryEvidence::Fenced(
                WorkerRecoveryReason::LiveWorker,
            ));
        }
        if receipt.tracking.is_none()
            && (receipt.tracking_failed || (target.tracks_groups && !receipt.has_group_tracking()))
        {
            return Ok(check_checkout(
                target,
                WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::InspectionUnavailable),
                log_failures,
            ));
        }
        // An interrupted tracking receipt or SIGKILL outcome describes a
        // lost guard. Preserve other final dispositions when proof arrives.
        let disposition = if receipt.disposition == WorkerExitDisposition::DrainFailed
            && matches!(receipt.code, None | Some(137))
        {
            lost_guard
        } else {
            receipt.disposition
        };
        Ok(check_checkout(
            target,
            WorkerRecoveryEvidence::Drained(disposition),
            log_failures,
        ))
    };
    inspect().unwrap_or_else(|error| inspection_failed(target, log_failures, &error))
}

fn check_checkout(
    target: &WorkerRecoveryTarget,
    fallback: WorkerRecoveryEvidence,
    log_failures: bool,
) -> WorkerRecoveryEvidence {
    if let Some(checkout) = target.checkout.as_deref() {
        match checkout_process(checkout) {
            Ok(Some(reason)) => return WorkerRecoveryEvidence::Fenced(reason),
            Ok(None) => (),
            Err(error) => {
                log_inspection_failure(target, log_failures, &error);
                return WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::InspectionUnavailable);
            }
        }
    }
    fallback
}

fn inspection_failed(
    target: &WorkerRecoveryTarget,
    log_failures: bool,
    error: &str,
) -> WorkerRecoveryEvidence {
    log_inspection_failure(target, log_failures, error);
    check_checkout(
        target,
        WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::InspectionUnavailable),
        log_failures,
    )
}

fn log_inspection_failure(target: &WorkerRecoveryTarget, log_failures: bool, error: &str) {
    if log_failures {
        eprintln!("[agent] worker {} process proof: {error}", target.task_id);
    }
}

pub(super) fn checkout_process(checkout: &Path) -> Result<Option<WorkerRecoveryReason>, String> {
    #[cfg(target_os = "macos")]
    return super::worker_guard::checkout_process(checkout)
        .map_err(|error| format!("inspect processes using {}: {error}", checkout.display()));
    #[cfg(not(target_os = "macos"))]
    {
        let _ = checkout;
        Ok(None)
    }
}

pub(super) fn target_marker_live(
    receipts: &Path,
    target: &WorkerRecoveryTarget,
) -> Result<bool, String> {
    match receipt_for(receipts, target)? {
        Some(receipt) if target.identity.as_ref() == Some(&receipt.leader) => {
            probe_receipt_marker(&receipt, None)
        }
        _ => Ok(false),
    }
}

fn probe_receipt_marker(
    receipt: &WorkerExitReceipt,
    _stop_attempted: Option<&mut bool>,
) -> Result<bool, String> {
    let Some(tracking) = &receipt.tracking else {
        return Ok(false);
    };
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        uuid::Uuid::parse_str(&tracking.marker)
            .map_err(|error| format!("invalid worker attempt marker: {error}"))?;
        let result = match _stop_attempted {
            Some(attempted) if !*attempted => {
                super::worker_guard::stop_marked_workers(&tracking.marker, attempted)
            }
            _ => super::worker_guard::marker_has_live_members(&tracking.marker),
        };
        result.map_err(|error| format!("inspect worker attempt marker: {error}"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = tracking;
        Err("worker marker probing is unsupported on this platform".into())
    }
}

pub(super) fn receipt_groups_live(receipt: &WorkerExitReceipt) -> Result<bool, String> {
    #[cfg(unix)]
    {
        let legacy = receipt.groups.iter().flatten().map(|&group| (group, None));
        let tracked = receipt.tracking.iter().flat_map(|tracking| {
            tracking
                .groups
                .iter()
                .map(|(&group, &birth)| (group, birth))
        });
        let mut failure = None;
        for (group, birth) in legacy.chain(tracked) {
            let live = (|| {
                if let Some(birth) = birth {
                    let leader = gitterm_core::tasks::LaunchIdentity {
                        pid: group,
                        birth: birth.to_string(),
                    };
                    if recorded_launch_matches(&leader)? == Some(false) {
                        return Ok(false);
                    }
                }
                gitterm_core::worker_process::recorded_group_is_live(group)
            })();
            match live {
                Ok(true) => return Ok(true),
                Ok(false) => (),
                Err(error) => failure = Some(error),
            }
        }
        failure.map_or(Ok(false), Err)
    }
    #[cfg(not(unix))]
    {
        if receipt.groups.is_some() || receipt.tracking.is_some() {
            Err("worker group probing is unsupported on this platform".into())
        } else {
            Ok(false)
        }
    }
}

pub(super) fn inspect_launch(
    identity: &gitterm_core::tasks::LaunchIdentity,
    guarded: bool,
) -> Result<bool, String> {
    if guarded {
        recorded_launch_matches(identity).and_then(|leader| match leader {
            Some(matches) => Ok(matches),
            None => guarded_session_live(identity.pid),
        })
    } else {
        recorded_launch_is_live(identity)
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn guarded_session_live(sid: u32) -> Result<bool, String> {
    super::worker_guard::session_has_live_members(sid)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn guarded_session_live(_sid: u32) -> Result<bool, String> {
    Err("worker session probing is unsupported on this platform".into())
}

fn receipt_for(
    receipts: &Path,
    target: &WorkerRecoveryTarget,
) -> Result<Option<WorkerExitReceipt>, String> {
    let Some(session) = &target.session_id else {
        return Ok(None);
    };
    let path = receipt_path(receipts, session);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let receipt: WorkerExitReceipt = serde_json::from_slice(&bytes)
                .map_err(|error| format!("decode worker receipt {}: {error}", path.display()))?;
            if receipt.session_id != *session {
                return Err(format!(
                    "wrong session in worker receipt {}",
                    path.display()
                ));
            }
            Ok(Some(receipt))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("read worker receipt {}: {e}", path.display())),
    }
}

pub(super) fn receipt_path(root: &Path, session_id: &str) -> std::path::PathBuf {
    use std::fmt::Write as _;
    // Imported session IDs need not be UUIDs or safe filenames.
    let hash = ring::digest::digest(&ring::digest::SHA256, session_id.as_bytes());
    let mut name = String::with_capacity(69);
    for byte in hash.as_ref() {
        write!(&mut name, "{byte:02x}").expect("format receipt name");
    }
    name.push_str(".json");
    root.join(name)
}

/// Unresolved rows still own their receipt and an in-flight guard may be
/// writing its temporary file. A completed row has already committed proof.
pub(super) fn sweep_orphan_receipts(store: &TaskStore, root: &Path) -> Result<(), String> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("read {}: {error}", root.display())),
    };
    let protected = store
        .tasks()
        .iter()
        .flat_map(|task| &task.sessions)
        .filter(|session| {
            session
                .worker
                .as_ref()
                .is_some_and(|worker| worker.guarded && worker.exit.is_none())
        })
        .map(|session| {
            receipt_path(root, &session.task_session_id)
                .file_stem()
                .expect("receipt has a hash")
                .to_owned()
        })
        .collect::<std::collections::HashSet<_>>();
    for entry in entries {
        let entry = entry.map_err(|error| format!("read {}: {error}", root.display()))?;
        let name = entry.file_name();
        let Some((stem, suffix)) = name.to_str().and_then(|name| name.split_once('.')) else {
            continue;
        };
        let temporary = suffix.ends_with(".tmp") || suffix == "tmp";
        if (suffix != "json" && !temporary)
            || protected.contains(std::ffi::OsStr::new(stem))
            || !entry
                .file_type()
                .map_err(|error| error.to_string())?
                .is_file()
        {
            continue;
        }
        let path = entry.path();
        if let Err(error) = std::fs::remove_file(&path) {
            if error.kind() != ErrorKind::NotFound {
                eprintln!("[agent] remove orphan receipt {}: {error}", path.display());
            }
        }
    }
    Ok(())
}

fn consume_committed_receipt(store: &TaskStore, receipts: &Path, target: &WorkerRecoveryTarget) {
    if !target.guarded {
        return;
    }
    let Some(session) = &target.session_id else {
        return;
    };
    if store.worker_recovery_exit_recorded(target) {
        let path = receipt_path(receipts, session);
        if let Err(error) = std::fs::remove_file(&path) {
            if error.kind() != ErrorKind::NotFound {
                eprintln!(
                    "[agent] remove committed worker receipt {}: {error}",
                    path.display()
                );
            }
        }
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    fn run_checks(
        store: &mut TaskStore,
        checks: Vec<RecoveryCheck>,
        receipts: &Path,
        leases: &TaskLeases,
        startup: bool,
    ) -> Vec<RecoveryCheck> {
        reconcile(store, checks, receipts, leases, startup).unwrap()
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn recovery_writes_only_when_checkout_evidence_changes() {
        use gitterm_core::tasks::{TaskLifecycle, TaskWorktreeState, WorkerProcessTracking};
        use std::{
            fs,
            io::{BufRead, BufReader, Write},
            os::unix::fs::MetadataExt,
            process::{Command, Stdio},
        };

        let root = tempfile::tempdir().unwrap();
        let desktop = root.path().join("desktop");
        let agent = root.path().join("agent");
        let checkout = root.path().join("checkout");
        let receipts = root.path().join("receipts");
        for path in [&desktop, &agent, &checkout, &receipts] {
            fs::create_dir(path).unwrap();
        }
        let (leases, mut store, ()) =
            TaskLeases::open(&desktop, &agent, || Ok(()), |_, _| Ok(())).unwrap();
        let mut guard = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let leader = gitterm_core::worker_process::capture_identity(guard.id()).unwrap();
        guard.kill().unwrap();
        guard.wait().unwrap();

        let mut fixture: gitterm_core::tasks::TaskStoreDocument = serde_json::from_str(
            include_str!("../../tests/fixtures/stage45/tasks/old.tasks.json"),
        )
        .unwrap();
        let mut row = fixture.tasks.remove(0);
        row.lifecycle = TaskLifecycle::Ready;
        row.worktree.state = TaskWorktreeState::Ready;
        row.worktree.path = Some(checkout.clone());
        row.sessions.push(
            serde_json::from_value(serde_json::json!({
                "task_session_id":"dead-guard","label":"isolated guard",
                "created_at":"fixture","updated_at":"fixture","launch_identity":leader,
                "worker":{"guarded":true,"tracks_groups":true}
            }))
            .unwrap(),
        );
        let task_id = row.task_id.clone();
        store.insert(row).unwrap();
        store
            .record_lifecycle_signal(&task_id, TaskLifecycle::Running, None, "fixture")
            .unwrap();
        let target = store
            .worker_recovery_target_for_session(&task_id, "dead-guard")
            .unwrap();
        let path = receipt_path(&receipts, "dead-guard");
        let reliable_marker = uuid::Uuid::new_v4().to_string();
        let mut receipt = WorkerExitReceipt {
            session_id: "dead-guard".into(),
            leader,
            disposition: WorkerExitDisposition::DrainFailed,
            code: Some(137),
            tracking_failed: true,
            groups: None,
            tracking: Some(WorkerProcessTracking {
                marker: "invalid".into(),
                groups: Default::default(),
            }),
            checkout_busy: true,
        };
        fs::write(&path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        let mut pending = run_checks(
            &mut store,
            vec![RecoveryCheck::new(target, true)],
            &receipts,
            &leases,
            true,
        );
        assert_eq!(
            store.get(&task_id).unwrap().worker_recovery_fences[0].reason,
            WorkerRecoveryReason::InspectionUnavailable
        );
        receipt.tracking.as_mut().unwrap().marker = reliable_marker.clone();
        fs::write(&path, serde_json::to_vec(&receipt).unwrap()).unwrap();

        let mut line = String::new();
        // Absence of a marked process does not spend the grace sequence.
        // Once a process gets it, later observations of the attempt are read-only.
        for first in [true, false] {
            let mut marked = Command::new("/bin/zsh")
                .arg0(format!("/gitterm-worker/{reliable_marker}/zsh"))
                .args(["-fc", "trap 'exit 0' TERM; print ready; read -r release"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let marked_input = marked.stdin.take().unwrap();
            line.clear();
            BufReader::new(marked.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert_eq!(line, "ready\n");
            pending = run_checks(&mut store, pending, &receipts, &leases, false);
            assert_eq!(
                store.get(&task_id).unwrap().worker_recovery_fences[0].reason,
                WorkerRecoveryReason::TrackedGroupsLive
            );
            if first {
                assert!(marked
                    .try_wait()
                    .unwrap()
                    .expect("first sighting sent SIGTERM")
                    .success());
            } else {
                assert!(marked.try_wait().unwrap().is_none());
            }
            drop(marked_input);
            marked.wait().unwrap();
        }

        let mut shell = Command::new("/bin/zsh");
        shell
            .args([
                "-fc",
                r#"
                zmodload zsh/system
                while read -r request; do
                    ( cd "$1" && print -r -- "$sysparams[pid]" && exec /bin/sleep 30 ) &
                    pid=$!
                    read -r release
                    kill "$pid"
                    wait "$pid" 2>/dev/null
                done
                "#,
                "occupant",
            ])
            .arg(&checkout)
            .current_dir(root.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        // The cwd holders form their own disposable process group.
        unsafe {
            shell.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut occupant = shell.spawn().unwrap();
        let mut input = occupant.stdin.take().unwrap();
        let mut output = BufReader::new(occupant.stdout.take().unwrap());
        let store_path = store.path().to_path_buf();
        let mut previous_child = String::new();
        let mut writes = 0;
        for _ in 0..4 {
            writeln!(input, "run").unwrap();
            let mut child = String::new();
            output.read_line(&mut child).unwrap();
            assert!(!child.is_empty() && child != previous_child);
            previous_child = child;
            // Keep the previous inode open so a replacement cannot reuse it.
            let before = fs::File::open(&store_path).unwrap();
            pending = run_checks(&mut store, pending, &receipts, &leases, false);
            writes += usize::from(
                fs::metadata(&store_path).unwrap().ino() != before.metadata().unwrap().ino(),
            );
            assert!(
                matches!(store.get(&task_id).unwrap().worker_recovery_fences[0].reason,
                WorkerRecoveryReason::CheckoutInUse { pid, .. } if pid == occupant.id())
            );
            writeln!(input, "release").unwrap();
        }
        assert_eq!(writes, 1);
        drop(input);
        occupant.wait().unwrap();

        // A detached writer whose marker recovery cannot read gets no zsh argv
        // marker either. Recovery can only fence it by its cwd. It drops the
        // marker from its environment instead of relying on Darwin to hide it:
        // KERN_PROCARGS2 omits a platform binary's environment only while SIP
        // is enabled, and GitHub's macOS runners run with SIP disabled.
        let mut shell = Command::new("/bin/bash");
        shell
            .args([
                "--noprofile",
                "--norc",
                "-c",
                r#"
                cd "$1" || exit 1
                while read -r line; do
                    printf '%s\n' "$line" >> fixture-writes
                    printf 'wrote\n'
                done
            "#,
                "writer",
            ])
            .arg(&checkout)
            .env_remove("GITTERM_V6_WORKER_ATTEMPT")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        unsafe {
            shell.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut writer = shell.spawn().unwrap();
        let mut input = writer.stdin.take().unwrap();
        let mut output = BufReader::new(writer.stdout.take().unwrap());
        writeln!(input, "before recovery").unwrap();
        line.clear();
        output.read_line(&mut line).unwrap();
        assert_eq!(line, "wrote\n");
        assert_eq!(probe_receipt_marker(&receipt, None), Ok(false));
        pending = run_checks(&mut store, pending, &receipts, &leases, false);
        assert!(matches!(
            &store.get(&task_id).unwrap().worker_recovery_fences[0].reason,
            WorkerRecoveryReason::CheckoutInUse { pid, command, .. }
                if *pid == writer.id() && command == "bash"
        ));
        assert!(writer.try_wait().unwrap().is_none());
        writeln!(input, "after recovery").unwrap();
        line.clear();
        output.read_line(&mut line).unwrap();
        assert_eq!(line, "wrote\n");
        drop(input);
        assert!(writer.wait().unwrap().success());

        assert!(run_checks(&mut store, pending, &receipts, &leases, false).is_empty());
        let row = store.get(&task_id).unwrap();
        assert!(row.worker_recovery_fences.is_empty());
        assert_eq!(row.lifecycle, TaskLifecycle::Interrupted);
        assert_eq!(
            row.last_error.as_deref(),
            Some("Agent restarted while this worker was active")
        );
        assert!(!path.exists());
    }

    #[test]
    fn missing_receipt_uses_zero_signal_evidence_after_the_guard_is_gone() {
        use gitterm_core::tasks::{TaskLifecycle, TaskWorktreeState};
        let root = tempfile::tempdir().unwrap();
        let mut command = std::process::Command::new("/bin/sleep");
        command.arg("10");
        // SAFETY: the disposable child creates its own session before exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        let observed = gitterm_core::worker_process::capture_identity(child.id());
        let desktop = root.path().join("desktop");
        let agent = root.path().join("agent");
        let checkout = root.path().join("checkout");
        for path in [&desktop, &agent, &checkout] {
            std::fs::create_dir(path).unwrap();
        }
        let (leases, mut task, ()) =
            TaskLeases::open(&desktop, &agent, || Ok(()), |_, _| Ok(())).unwrap();
        let mut fixture: gitterm_core::tasks::TaskStoreDocument = serde_json::from_str(
            include_str!("../../tests/fixtures/stage45/tasks/old.tasks.json"),
        )
        .unwrap();
        let mut record = fixture.tasks.remove(0);
        record.lifecycle = TaskLifecycle::Ready;
        record.worktree.state = TaskWorktreeState::Ready;
        record.worktree.path = Some(checkout);
        record.sessions.push(
            serde_json::from_value(serde_json::json!({
                "task_session_id":"guard-death","label":"isolated guard",
                "created_at":"fixture","updated_at":"fixture",
                "launch_identity":observed.unwrap(),"worker":{"guarded":true,"tracks_groups":true}
            }))
            .unwrap(),
        );
        let id = record.sessions[0].task_session_id.clone();
        let task_id = record.task_id.clone();
        task.insert(record).unwrap();
        task.record_lifecycle_signal(&task_id, TaskLifecycle::Running, None, "fixture")
            .unwrap();
        let target = task
            .worker_recovery_target_for_session(&task_id, &id)
            .unwrap();
        let before_exit = inspect(root.path(), &target, true, true);
        let path = receipt_path(root.path(), &id);
        let temporary = path.with_extension("writing.tmp");
        let orphan = receipt_path(root.path(), "orphan");
        let stray = root.path().join("stray.tmp");
        let receipt = WorkerExitReceipt {
            session_id: id,
            leader: target.identity.as_ref().unwrap().clone(),
            disposition: WorkerExitDisposition::DrainFailed,
            code: Some(1),
            groups: Some(Vec::new()),
            tracking_failed: false,
            tracking: None,
            checkout_busy: false,
        };
        std::fs::write(&path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        for file in [&temporary, &orphan, &stray] {
            std::fs::write(file, b"fixture").unwrap();
        }
        sweep_orphan_receipts(&task, root.path()).unwrap();
        assert!(path.exists() && temporary.exists());
        assert!(!orphan.exists() && !stray.exists());
        let with_failed_drain = inspect(root.path(), &target, true, false);
        let tracked = WorkerExitReceipt {
            disposition: WorkerExitDisposition::Exited,
            groups: Some(vec![child.id()]),
            ..receipt
        };
        std::fs::write(&path, serde_json::to_vec(&tracked).unwrap()).unwrap();
        let with_live_group = inspect(root.path(), &target, true, true);
        let reused_group = WorkerExitReceipt {
            groups: None,
            tracking: Some(gitterm_core::tasks::WorkerProcessTracking {
                marker: uuid::Uuid::new_v4().to_string(),
                groups: [(
                    child.id(),
                    Some(
                        target
                            .identity
                            .as_ref()
                            .unwrap()
                            .birth
                            .parse::<u64>()
                            .unwrap()
                            + 1,
                    ),
                )]
                .into(),
            }),
            ..tracked
        };
        let ignores_reused_group = receipt_groups_live(&reused_group);
        child.kill().unwrap();
        // Observe the owned child without reaping it. On macOS the old
        // group can return EPERM until wait() releases the zombie.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !super::super::worker_terminals::child_exited(child.id()).unwrap() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let before_reap = inspect(root.path(), &target, true, false);
        child.wait().unwrap();
        assert_eq!(ignores_reused_group, Ok(false));
        assert_eq!(
            with_failed_drain,
            WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::LiveWorker)
        );
        assert_eq!(
            before_reap,
            WorkerRecoveryEvidence::Drained(WorkerExitDisposition::Exited)
        );
        assert_eq!(
            with_live_group,
            WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::TrackedGroupsLive)
        );
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            inspect(root.path(), &target, true, false),
            WorkerRecoveryEvidence::Drained(WorkerExitDisposition::GuardFailed)
        );
        assert_eq!(
            before_exit,
            WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::LiveWorker)
        );
        assert_eq!(
            inspect(root.path(), &target, true, true),
            WorkerRecoveryEvidence::Drained(WorkerExitDisposition::Interrupted)
        );
        assert!(run_checks(
            &mut task,
            vec![RecoveryCheck::new(target, true)],
            root.path(),
            &leases,
            true,
        )
        .is_empty());
        let record = task.get(&task_id).unwrap();
        assert!(record.worker_recovery_fences.is_empty());
        assert_eq!(record.lifecycle, TaskLifecycle::Interrupted);
        assert_eq!(
            record.last_error.as_deref(),
            Some("Agent restarted while this worker was active")
        );
    }
}
