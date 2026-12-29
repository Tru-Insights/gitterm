use super::*;

const OLD: &str = "2026-12-13T00:00:00Z";
const RESTART: &str = "2026-12-14T00:00:00Z";

fn task(
    store: &mut TaskStore,
    root: &Path,
    id: &str,
    status: TaskLifecycle,
    pid: Option<u32>,
    session: bool,
) {
    let mut task = crate::delegation_test_support::test_task(id, root);
    task.lifecycle = TaskLifecycle::Ready;
    if session {
        task.sessions.push(TaskSessionRecord {
            task_session_id: id.to_string(),
            label: "Fixture".into(),
            harness: None,
            conversation: None,
            objective_delivery: ObjectiveDeliveryState::Delivered,
            launch_identity: pid.map(|pid| LaunchIdentity {
                pid,
                birth: "1".into(),
            }),
            worker: None,
            created_at: OLD.into(),
            updated_at: OLD.into(),
            extra: Default::default(),
        });
    }
    store.insert(task).unwrap();
    store
        .record_lifecycle_signal(id, status, None, OLD)
        .unwrap();
}

fn delegate(store: &mut TaskStore, root: &Path, id: &str, created_at: &str) -> String {
    let delegation = Delegation::new_requested(
        NewDelegation {
            kind: DelegationKind::Implement,
            parent: DelegationParent {
                session_uid: "parent".into(),
                chat_session_id: Some("parent-chat".into()),
                workspace: "Fixture".into(),
                cwd: root.into(),
            },
            child: DelegationChild::TaskSession {
                task_id: id.into(),
                task_session_id: None,
                conversation: None,
                preset_name: Some("Codex".into()),
                model: None,
                role: None,
            },
            brief: "Complete the fixture work".into(),
            target: None,
            previous: None,
            options: Default::default(),
        },
        created_at,
    );
    let delegated = delegation.delegation_id.clone();
    store.insert_delegation(delegation).unwrap();
    store
        .attach_worker_session(&delegated, id, None, OLD)
        .unwrap();
    delegated
}

#[test]
fn worker_recovery_releases_only_proven_pre_boot_holds_in_one_write() {
    use std::sync::atomic::Ordering;
    use WorkerRecoveryReason::*;

    const BOOT: &str = "2026-12-13T01:00:00Z";
    const CUTOFF: &str = "2026-12-13T00:55:00Z";
    const AFTER: &str = "2026-12-13T01:01:00Z";
    let root = tempfile::tempdir().unwrap();
    let mut store = TaskStore::load(root.path().join("tasks.json")).unwrap();
    let mut observations = Vec::new();
    let mut released = Vec::new();
    for (id, reason, releases) in [
        ("old-session", MissingIdentity, true),
        ("old-sessionless", MissingSession, true),
        ("five-minutes", MissingIdentity, true),
        ("within-five-minutes", MissingIdentity, false),
        ("recent-start", MissingIdentity, false),
        ("recent-end", MissingIdentity, false),
        ("recent-session", MissingIdentity, false),
        ("recent-delegation", MissingIdentity, false),
        ("future", MissingIdentity, false),
        ("bad-time", MissingIdentity, false),
        ("missing-end", MissingIdentity, false),
        ("recent-unended", MissingIdentity, false),
        ("never-started", MissingSession, false),
        ("queued", MissingSession, false),
        ("live", LiveWorker, false),
        ("tracked", TrackedGroupsLive, false),
        ("unavailable", InspectionUnavailable, false),
    ] {
        let has_session = reason != MissingSession;
        let lifecycle = match id {
            "queued" => TaskLifecycle::Queued,
            "never-started" => TaskLifecycle::Ready,
            "missing-end" | "recent-unended" => TaskLifecycle::Running,
            _ => TaskLifecycle::Stopped,
        };
        task(&mut store, root.path(), id, lifecycle, None, has_session);
        let created_at = if id == "recent-delegation" {
            AFTER
        } else {
            OLD
        };
        let delegation_id = has_session.then(|| delegate(&mut store, root.path(), id, created_at));
        let fence = WorkerRecoveryFence {
            session_id: has_session.then(|| id.to_string()),
            delegation_id,
            reason: reason.clone(),
        };
        let mut row = store.get(id).unwrap().clone();
        row.worker_recovery_fences.push(fence.clone());
        if let Some(attempt) = row.attempts.last_mut() {
            match id {
                "five-minutes" => attempt.ended_at = Some(CUTOFF.into()),
                "within-five-minutes" => attempt.ended_at = Some("2026-12-13T00:55:01Z".into()),
                "recent-start" | "recent-unended" => attempt.started_at = AFTER.into(),
                "recent-end" => attempt.ended_at = Some(AFTER.into()),
                "future" => attempt.ended_at = Some("2026-12-15T00:00:00Z".into()),
                "bad-time" => attempt.started_at = "invalid".into(),
                _ => (),
            }
        }
        if id == "recent-session" {
            row.sessions[0].created_at = AFTER.into();
        }
        if id == "missing-end" {
            row.attempts.last_mut().unwrap().session_ref = Some(id.into());
            row.sessions[0].worker = Some(Box::new(WorkerSessionFacts {
                guarded: true,
                ..Default::default()
            }));
        }
        store.replace(row).unwrap();
        let target = store.worker_recovery_target_for_fence(id, &fence).unwrap();
        observations.push((target, WorkerRecoveryEvidence::Fenced(reason)));
        if releases {
            released.push(id);
        }
    }

    store
        .reconcile_worker_recovery(&observations, RESTART, true, None, || Ok(()))
        .unwrap();
    assert!(store
        .tasks()
        .iter()
        .all(|task| task.worker_recovery_fences.len() == 1));
    let prior = store.tasks().to_vec();
    let writes = store.write_count.load(Ordering::Relaxed);
    let boot = BOOT.parse().unwrap();
    let no_backup = || panic!("reboot proof must reuse the existing migration backup");
    assert_eq!(
        store
            .reconcile_worker_recovery(&observations, RESTART, true, Some(boot), no_backup)
            .unwrap(),
        released.len()
    );
    assert_eq!(store.write_count.load(Ordering::Relaxed), writes + 1);
    for before in prior {
        let after = store.get(&before.task_id).unwrap();
        if released.contains(&before.task_id.as_str()) {
            assert!(
                after.worker_recovery_fences.is_empty(),
                "{}",
                before.task_id
            );
            assert_eq!(after.updated_at, before.updated_at);
            assert_eq!(after.attempts, before.attempts);
        } else {
            assert_eq!(after, &before);
        }
    }
}

#[test]
fn december_worker_recovery_commits_once_and_can_recheck_a_live_fence() {
    let root = tempfile::tempdir().unwrap();
    let mut store = TaskStore::load(root.path().join("tasks.json")).unwrap();
    let december = [1156, 12785, 17107, 19140, 68605];
    let mut delegations = Vec::new();
    for pid in december {
        let id = pid.to_string();
        task(
            &mut store,
            root.path(),
            &id,
            TaskLifecycle::Running,
            Some(pid),
            true,
        );
        delegations.push(delegate(&mut store, root.path(), &id, OLD));
    }
    task(
        &mut store,
        root.path(),
        "live",
        TaskLifecycle::Running,
        Some(1000),
        true,
    );
    let live = delegate(&mut store, root.path(), "live", OLD);
    task(
        &mut store,
        root.path(),
        "missing",
        TaskLifecycle::Running,
        None,
        true,
    );
    task(
        &mut store,
        root.path(),
        "sessionless",
        TaskLifecycle::Running,
        None,
        false,
    );
    task(
        &mut store,
        root.path(),
        "queued",
        TaskLifecycle::Queued,
        None,
        false,
    );
    let queued_before = store.get("queued").unwrap().clone();
    let original_writes = store.write_count.load(std::sync::atomic::Ordering::Relaxed);

    let targets = store.worker_recovery_targets();
    assert_eq!(targets.len(), 8);
    assert!(!targets.iter().any(|target| target.task_id == "queued"));
    let observations = targets
        .into_iter()
        .map(|target| {
            let proof = match target.task_id.as_str() {
                "live" => WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::LiveWorker),
                "missing" => WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::MissingIdentity),
                "sessionless" => {
                    WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::MissingSession)
                }
                _ => {
                    assert!(december.contains(&target.identity.as_ref().unwrap().pid));
                    WorkerRecoveryEvidence::Drained(WorkerExitDisposition::Interrupted)
                }
            };
            (target, proof)
        })
        .collect::<Vec<_>>();
    store
        .reconcile_worker_recovery(&observations, RESTART, true, None, || Ok(()))
        .unwrap();
    assert_eq!(
        store.write_count.load(std::sync::atomic::Ordering::Relaxed),
        original_writes + 1
    );
    for id in delegations {
        let row = store.delegation(&id).unwrap();
        assert_eq!(row.status, DelegationStatus::Interrupted);
        assert_eq!(
            row.result
                .as_ref()
                .unwrap()
                .handoff
                .as_ref()
                .unwrap()
                .summary,
            RESTARTED
        );
    }
    assert_eq!(store.get("queued"), Some(&queued_before));
    assert_eq!(
        store.get("missing").unwrap().worker_recovery_fences[0].reason,
        WorkerRecoveryReason::MissingIdentity
    );
    assert_eq!(
        store.get("sessionless").unwrap().worker_recovery_fences[0].reason,
        WorkerRecoveryReason::MissingSession
    );
    let saved = std::fs::read(store.path()).unwrap();
    let path = store.path().to_owned();
    let mut reopened = TaskStore::load(path).unwrap();
    reopened
        .reconcile_worker_recovery(&observations, RESTART, true, None, || {
            panic!("duplicate backup")
        })
        .unwrap();
    assert_eq!(std::fs::read(reopened.path()).unwrap(), saved);
    let target = reopened
        .worker_recovery_targets()
        .into_iter()
        .find(|row| row.task_id == "live")
        .unwrap();
    reopened
        .reconcile_worker_recovery(
            &[(
                target,
                WorkerRecoveryEvidence::Drained(WorkerExitDisposition::Interrupted),
            )],
            RESTART,
            false,
            None,
            || panic!("late receipt must not create another backup"),
        )
        .unwrap();
    assert!(reopened
        .get("live")
        .unwrap()
        .worker_recovery_fences
        .is_empty());
    assert_eq!(
        reopened.delegation(&live).unwrap().status,
        DelegationStatus::Interrupted
    );
}

#[test]
fn owner_attestation_clears_the_exact_reservation_and_preserves_worker_history() {
    let root = tempfile::tempdir().unwrap();
    let mut store = TaskStore::load(root.path().join("tasks.json")).unwrap();
    task(
        &mut store,
        root.path(),
        "missing",
        TaskLifecycle::Running,
        None,
        true,
    );
    let delegation = delegate(&mut store, root.path(), "missing", OLD);
    let observations: Vec<_> = store
        .worker_recovery_targets()
        .into_iter()
        .map(|row| {
            (
                row,
                WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::MissingIdentity),
            )
        })
        .collect();
    store
        .reconcile_worker_recovery(&observations, RESTART, true, None, || Ok(()))
        .unwrap();
    let before = store.get("missing").unwrap().clone();
    let fence = &before.worker_recovery_fences[0];
    let attest =
        |store: &mut TaskStore, folder: &Path, updated_at: &str, fence: &WorkerRecoveryFence| {
            store.attest_worker_folder(
                "missing",
                folder,
                updated_at,
                fence,
                "local-owner:uid:501",
                "attested-time",
            )
        };
    assert!(attest(
        &mut store,
        &root.path().join("another"),
        &before.updated_at,
        fence
    )
    .is_err());
    assert!(attest(&mut store, root.path(), "stale", fence).is_err());
    assert!(attest(
        &mut store,
        root.path(),
        &before.updated_at,
        &WorkerRecoveryFence {
            reason: WorkerRecoveryReason::LiveWorker,
            ..fence.clone()
        }
    )
    .is_err());
    assert!(attest(&mut store, root.path(), &before.updated_at, fence).unwrap());
    let after = store.get("missing").unwrap();
    assert_eq!(after.lifecycle, TaskLifecycle::Interrupted);
    assert_eq!(after.worktree, before.worktree);
    assert_eq!(after.branch, before.branch);
    assert!(after.worker_recovery_fences.is_empty());
    assert!(after.sessions[0].worker.as_ref().unwrap().exit.is_none());
    let release = &after.worker_folder_releases[0];
    assert_eq!(release.actor, "local-owner:uid:501");
    assert_eq!(release.attested_at, "attested-time");
    assert_eq!(release.fence, *fence);
    assert_eq!(
        serde_json::to_value(release).unwrap()["disposition"],
        "owner-attested"
    );
    assert_eq!(
        store.delegation(&delegation).unwrap().status,
        DelegationStatus::Interrupted
    );

    let revision = store.revision();
    assert!(!attest(&mut store, root.path(), &before.updated_at, fence).unwrap());
    store
        .reconcile_worker_recovery(&observations, RESTART, true, None, || {
            panic!("already migrated")
        })
        .unwrap();
    assert_eq!(store.revision(), revision);
}

#[test]
fn guarded_exit_resolves_an_unreported_worker_and_preserves_a_known_timeout() {
    let root = tempfile::tempdir().unwrap();
    let mut store = TaskStore::load(root.path().join("tasks.json")).unwrap();
    let mut receipts = Vec::new();
    for (id, pid) in [("early-exit", 1000), ("time-limit", 2000)] {
        task(
            &mut store,
            root.path(),
            id,
            TaskLifecycle::Running,
            Some(pid),
            true,
        );
        let delegation = delegate(&mut store, root.path(), id, OLD);
        let mut row = store.get(id).unwrap().clone();
        let session = row.sessions.first_mut().unwrap();
        session.worker = Some(Box::new(WorkerSessionFacts {
            guarded: true,
            ..Default::default()
        }));
        receipts.push((
            delegation,
            WorkerExitReceipt {
                session_id: id.into(),
                leader: session.launch_identity.clone().unwrap(),
                disposition: WorkerExitDisposition::Exited,
                code: None,
                groups: None,
                tracking_failed: false,
                tracking: None,
                checkout_busy: false,
            },
        ));
        store.replace(row).unwrap();
    }

    let (delegation, receipt) = &receipts[0];
    store
        .record_guarded_exit(&receipt.session_id, receipt, RESTART)
        .unwrap();
    assert_eq!(
        store.get(&receipt.session_id).unwrap().lifecycle,
        TaskLifecycle::Stopped
    );
    let failed = store.delegation(delegation).unwrap();
    assert!(matches!(failed.status, DelegationStatus::Failed { .. }));
    assert!(failed.is_sendable());
    assert_eq!(
        failed
            .result
            .as_ref()
            .unwrap()
            .handoff
            .as_ref()
            .unwrap()
            .summary,
        "Worker exited before reporting"
    );

    let (deadline, receipt) = &receipts[1];
    store
        .stop_delegation_at_time_limit(deadline, "Fixture deadline reached".into(), OLD)
        .unwrap();
    let observation = store
        .worker_recovery_targets()
        .into_iter()
        .find(|target| target.session_id.as_deref() == Some(&receipt.session_id))
        .unwrap();
    assert_eq!(
        observation.delegation_id.as_deref(),
        Some(deadline.as_str())
    );
    store
        .reconcile_worker_recovery(
            &[(
                observation,
                WorkerRecoveryEvidence::Drained(WorkerExitDisposition::Interrupted),
            )],
            RESTART,
            true,
            None,
            || Ok(()),
        )
        .unwrap();
    let row = store.get(&receipt.session_id).unwrap();
    assert_eq!(row.lifecycle, TaskLifecycle::Stopped);
    assert_eq!(
        row.sessions[0].worker.as_ref().unwrap().exit,
        Some(WorkerExitDisposition::TimedOut)
    );
    assert_eq!(
        store
            .delegation(deadline)
            .unwrap()
            .time_limit_reached_at
            .as_deref(),
        Some(OLD)
    );
}

#[test]
fn legacy_reports_keep_their_outcome_while_live_checkouts_stay_fenced() {
    let root = tempfile::tempdir().unwrap();
    let mut store = TaskStore::load(root.path().join("tasks.json")).unwrap();
    let mut rounds = Vec::new();
    for id in [
        "reported-gone",
        "reported-live",
        "report-accepted-drain-pending",
    ] {
        task(
            &mut store,
            root.path(),
            id,
            TaskLifecycle::Running,
            Some(1000),
            true,
        );
        let delegation = delegate(&mut store, root.path(), id, OLD);
        crate::delegations::record_handoff(
            &mut store,
            id,
            TaskHandoff {
                summary: "Already reported".into(),
                decisions: Vec::new(),
                next_steps: Vec::new(),
                blockers: Vec::new(),
                updated_by_session_id: Some(id.into()),
                updated_at: OLD.into(),
            },
            HandoffStatus::Done,
            Some(id),
            OLD,
        )
        .unwrap();
        if id != "report-accepted-drain-pending" {
            store
                .record_lifecycle_signal(id, TaskLifecycle::Completed, None, OLD)
                .unwrap();
        }
        rounds.push(delegation);
    }
    let gone = store.get("reported-gone").unwrap().clone();
    let observations: Vec<_> = store
        .worker_recovery_targets()
        .into_iter()
        .map(|target| {
            let proof = if target.task_id == "reported-live" {
                WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::LiveWorker)
            } else {
                WorkerRecoveryEvidence::Drained(WorkerExitDisposition::Interrupted)
            };
            (target, proof)
        })
        .collect();
    assert_eq!(observations.len(), 3);
    store
        .reconcile_worker_recovery(&observations, RESTART, true, None, || Ok(()))
        .unwrap();
    assert_eq!(store.get("reported-gone"), Some(&gone));
    let live = store.get("reported-live").unwrap();
    assert_eq!(live.lifecycle, TaskLifecycle::Completed);
    assert_eq!(
        live.worker_recovery_fences[0].reason,
        WorkerRecoveryReason::LiveWorker
    );
    assert_eq!(
        store
            .get("report-accepted-drain-pending")
            .unwrap()
            .lifecycle,
        TaskLifecycle::Completed
    );
    for id in rounds {
        let row = store.delegation(&id).unwrap();
        assert_eq!(row.status, DelegationStatus::Completed);
        assert_eq!(
            row.result
                .as_ref()
                .unwrap()
                .handoff
                .as_ref()
                .unwrap()
                .summary,
            "Already reported"
        );
    }
}

#[test]
#[ignore = "manual Stage 5 scratch-store timing"]
fn measure_worker_commit_edges_on_copied_store() {
    use std::time::Instant;
    let source = PathBuf::from(std::env::var_os("GITTERM_STAGE5_REHEARSAL_COPY").unwrap())
        .canonicalize()
        .unwrap();
    assert!(
        source.starts_with("/private/tmp/stage5/fixtures")
            || source.starts_with("/tmp/stage5/fixtures")
    );
    let root = tempfile::tempdir().unwrap();
    let _lease =
        crate::state_lock::StateLock::acquire_named(root.path(), crate::state_lock::TASK_LOCK_FILE)
            .unwrap();
    let path = root.path().join("tasks.json");
    std::fs::copy(source, &path).unwrap();
    let mut store = TaskStore::load(path).unwrap();
    let id = "stage5-commit-edge-rehearsal";
    let parent_uid = uuid::Uuid::new_v4().to_string();
    let delivery_id = uuid::Uuid::new_v4().to_string();
    let mut row = crate::delegation_test_support::test_task(id, root.path());
    row.lifecycle = TaskLifecycle::Ready;
    store.insert(row).unwrap();
    let delegation = Delegation::new_requested(
        NewDelegation {
            kind: DelegationKind::Implement,
            parent: DelegationParent {
                session_uid: parent_uid.clone(),
                chat_session_id: Some("stage5-performance-parent-chat".into()),
                workspace: "Rehearsal".into(),
                cwd: root.path().to_owned(),
            },
            child: DelegationChild::TaskSession {
                task_id: id.into(),
                task_session_id: None,
                conversation: None,
                preset_name: Some("Fixture".into()),
                model: None,
                role: None,
            },
            brief: "Measure one commit per boundary".into(),
            target: None,
            previous: None,
            options: Default::default(),
        },
        OLD,
    );
    let delegate_id = delegation.delegation_id.clone();
    store.insert_delegation(delegation).unwrap();
    let session: TaskSessionRecord = serde_json::from_value(serde_json::json!({
        "task_session_id":id, "label":"Fixture", "created_at":OLD, "updated_at":OLD,
        "launch_identity":{"pid":10,"birth":"1"}, "worker":{"guarded":true},
        "conversation":{"backend":"claude","session_id":"stage5-performance-worker"}
    }))
    .unwrap();
    let leader = session.launch_identity.clone().unwrap();
    let mut measure = |label: &str, edge: &mut dyn FnMut(&mut TaskStore)| {
        let original = store.write_count.load(std::sync::atomic::Ordering::Relaxed);
        let start = Instant::now();
        edge(&mut store);
        let elapsed = start.elapsed();
        assert_eq!(
            store.write_count.load(std::sync::atomic::Ordering::Relaxed),
            original + 1
        );
        eprintln!(
            "stage 5 {label}: {elapsed:?}, {} bytes",
            std::fs::metadata(store.path()).unwrap().len()
        );
    };
    measure("launch", &mut |store| {
        store
            .publish_guarded_worker(id, session.clone(), Some(&delegate_id), None, RESTART)
            .unwrap();
    });
    measure("report", &mut |store| {
        crate::delegations::record_agent_worker_report(
            store,
            id,
            TaskHandoff {
                summary: "Finished the timing fixture".into(),
                decisions: Vec::new(),
                next_steps: Vec::new(),
                blockers: Vec::new(),
                updated_by_session_id: Some(id.into()),
                updated_at: RESTART.into(),
            },
            WorkerReportStatus::Done,
            id,
            RESTART,
        )
        .unwrap();
    });
    measure("exit", &mut |store| {
        store
            .record_guarded_exit(
                id,
                &WorkerExitReceipt {
                    session_id: id.into(),
                    leader: leader.clone(),
                    disposition: WorkerExitDisposition::Stopped,
                    code: None,
                    groups: None,
                    tracking_failed: false,
                    tracking: None,
                    checkout_busy: false,
                },
                RESTART,
            )
            .unwrap();
    });
    measure("delivery reservation", &mut |store| {
        store
            .reserve_agent_delivery(AgentDelivery {
                id: delivery_id.clone(),
                prompt: "Fixture result".into(),
                delegation_ids: vec![delegate_id.clone()],
                recipient: AgentDeliveryRecipient {
                    session_uid: parent_uid.clone(),
                    agent_chat_id: "stage5-performance-agent-chat".into(),
                    workspace: "Rehearsal".into(),
                    cwd: root.path().into(),
                    claude_session_id: Some("stage5-performance-parent-chat".into()),
                },
            })
            .unwrap();
    });
    measure("delivery acknowledgement", &mut |store| {
        store
            .finish_agent_delivery(&delivery_id, true, RESTART)
            .unwrap();
    });
}

#[test]
fn attempt_owners_guard_sets_the_task_outcome_in_both_exit_orders() {
    for exits in [["owner", "sibling"], ["sibling", "owner"]] {
        let root = tempfile::tempdir().unwrap();
        let mut store = TaskStore::load(root.path().join("tasks.json")).unwrap();
        task(
            &mut store,
            root.path(),
            "task",
            TaskLifecycle::Running,
            Some(41),
            true,
        );
        let mut row = store.get("task").unwrap().clone();
        row.sessions[0].task_session_id = "owner".into();
        row.sessions[0].worker = Some(Box::new(WorkerSessionFacts {
            guarded: true,
            ..Default::default()
        }));
        let mut sibling = row.sessions[0].clone();
        sibling.task_session_id = "sibling".into();
        row.sessions.push(sibling);
        row.attempts.last_mut().unwrap().session_ref = Some("owner".into());
        store.replace(row).unwrap();
        for (index, id) in exits.into_iter().enumerate() {
            let disposition = if id == "owner" {
                WorkerExitDisposition::Stopped
            } else {
                WorkerExitDisposition::LaunchFailed
            };
            store
                .record_guarded_exit(
                    "task",
                    &WorkerExitReceipt {
                        session_id: id.into(),
                        leader: LaunchIdentity {
                            pid: 41,
                            birth: "1".into(),
                        },
                        disposition,
                        code: Some(1),
                        groups: None,
                        tracking_failed: false,
                        tracking: None,
                        checkout_busy: false,
                    },
                    RESTART,
                )
                .unwrap();
            let row = store.get("task").unwrap();
            let session = row
                .sessions
                .iter()
                .find(|session| session.task_session_id == id)
                .unwrap();
            assert_eq!(session.worker.as_ref().unwrap().exit, Some(disposition));
            let attempt = row.attempts.last().unwrap();
            assert_eq!(attempt.session_ref.as_deref(), Some("owner"));
            if index == 1 {
                assert_eq!(row.lifecycle, TaskLifecycle::Stopped);
                assert_eq!(attempt.state, AttemptState::Stopped);
                assert_eq!(row.last_error, None);
                assert_eq!(attempt.failure, None);
                assert!(row.active_attempt_id.is_none());
            } else {
                assert_eq!(row.lifecycle, TaskLifecycle::Running);
                assert_eq!(attempt.state, AttemptState::Running);
                store = TaskStore::load(store.path().to_path_buf()).unwrap();
            }
        }
    }
}
