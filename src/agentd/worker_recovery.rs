use std::{io::ErrorKind, path::Path};

use gitterm_core::{
    tasks::{
        TaskStore, WorkerExitDisposition, WorkerExitReceipt, WorkerRecoveryEvidence,
        WorkerRecoveryReason, WorkerRecoveryTarget,
    },
    worker_process::{recorded_launch_is_live, recorded_launch_matches},
};

use super::task_store_handoff::TaskLeases;

pub(super) fn reconcile(
    store: &mut TaskStore,
    targets: Vec<WorkerRecoveryTarget>,
    receipts: &Path,
    leases: &TaskLeases,
    startup: bool,
) -> Result<Vec<WorkerRecoveryTarget>, String> {
    let observed: Vec<_> = targets
        .into_iter()
        .map(|target| {
            let log_failures = startup || !store.has_worker_recovery_fence(&target);
            let evidence = match inspect(receipts, &target, log_failures) {
                WorkerRecoveryEvidence::Drained(WorkerExitDisposition::Exited) => {
                    WorkerRecoveryEvidence::Drained(WorkerExitDisposition::Interrupted)
                }
                evidence => evidence,
            };
            (target, evidence)
        })
        .collect();
    store
        .reconcile_worker_recovery(&observed, &chrono::Utc::now().to_rfc3339(), startup, || {
            leases.backup_worker_migration()
        })
        .map_err(|error| error.to_string())?;
    let mut pending = Vec::new();
    for (target, evidence) in observed {
        match evidence {
            WorkerRecoveryEvidence::Drained(_) => {
                consume_committed_receipt(store, receipts, &target)
            }
            WorkerRecoveryEvidence::Fenced(reason)
                if !reason.owner_release_allowed() && store.has_worker_recovery_fence(&target) =>
            {
                pending.push(target);
            }
            WorkerRecoveryEvidence::Fenced(_) => (),
        }
    }
    Ok(pending)
}

/// Never sends a signal. While a current guard still owns the session it
/// alone can establish drain by publishing its receipt.
pub(super) fn inspect(
    receipts: &Path,
    target: &WorkerRecoveryTarget,
    log_failures: bool,
) -> WorkerRecoveryEvidence {
    let Some(identity) = target.identity.as_ref() else {
        let reason = if target.session_id.is_some() {
            WorkerRecoveryReason::MissingIdentity
        } else {
            WorkerRecoveryReason::MissingSession
        };
        return WorkerRecoveryEvidence::Fenced(reason);
    };
    if target.guarded {
        match receipt_for(receipts, target) {
            Ok(Some(receipt)) if receipt.leader == *identity => {
                return WorkerRecoveryEvidence::Drained(receipt.disposition);
            }
            Err(error) if log_failures => eprintln!("[agent] worker {}: {error}", target.task_id),
            _ => (),
        }
    }
    let live = if target.guarded {
        recorded_launch_matches(identity).and_then(|leader| match leader {
            Some(matches) => Ok(matches),
            None => recorded_launch_is_live(identity).and_then(|live| {
                if live {
                    Ok(true)
                } else {
                    guarded_session_live(identity.pid)
                }
            }),
        })
    } else {
        recorded_launch_is_live(identity)
    };
    match live {
        Ok(false) => WorkerRecoveryEvidence::Drained(WorkerExitDisposition::Interrupted),
        Ok(true) => WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::LiveWorker),
        Err(error) => {
            if log_failures {
                eprintln!("[agent] worker {} process proof: {error}", target.task_id);
            }
            WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::InspectionUnavailable)
        }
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

fn consume_committed_receipt(store: &TaskStore, receipts: &Path, target: &WorkerRecoveryTarget) {
    if !target.guarded {
        return;
    }
    let Some(session) = &target.session_id else {
        return;
    };
    let settled = store
        .get(&target.task_id)
        .and_then(|task| {
            task.sessions.iter().find(|row| {
                row.task_session_id == *session && row.launch_identity == target.identity
            })
        })
        .and_then(|row| row.worker.as_ref())
        .and_then(|worker| worker.exit)
        .is_some();
    if settled {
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

    #[test]
    fn missing_receipt_uses_zero_signal_evidence_after_the_guard_is_gone() {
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
        let mut task =
            gitterm_core::tasks::TaskStore::load(root.path().join("tasks.json")).unwrap();
        let mut fixture: gitterm_core::tasks::TaskStoreDocument = serde_json::from_str(
            include_str!("../../tests/fixtures/stage45/tasks/old.tasks.json"),
        )
        .unwrap();
        let mut record = fixture.tasks.remove(0);
        record.sessions.push(
            serde_json::from_value(serde_json::json!({
                "task_session_id":"guard-death","label":"isolated guard",
                "created_at":"fixture","updated_at":"fixture",
                "launch_identity":observed.unwrap(),"worker":{"guarded":true}
            }))
            .unwrap(),
        );
        let id = record.sessions[0].task_session_id.clone();
        let task_id = record.task_id.clone();
        task.insert(record).unwrap();
        let target = task
            .worker_recovery_target_for_session(&task_id, &id)
            .unwrap();
        let before_exit = inspect(root.path(), &target, true);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(
            before_exit,
            WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::LiveWorker)
        );
        assert_eq!(
            inspect(root.path(), &target, true),
            WorkerRecoveryEvidence::Drained(WorkerExitDisposition::Interrupted)
        );
    }
}
