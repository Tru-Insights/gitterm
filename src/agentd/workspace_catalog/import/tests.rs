use super::*;
use crate::{
    agentd::workspace_catalog::tests::fixture,
    iced_retirement::{acquire_catalog_fixture, acquire_catalog_with_browser_fixture},
};
use serde_json::Value;
use std::os::unix::fs::MetadataExt;

fn paths(parent: &Path) -> ImportPaths {
    let parent = parent.canonicalize().unwrap();
    let paths = ImportPaths {
        source: parent.join("source"),
        agent: parent.join("agent"),
        legacy_live_record: parent.join("presentation/live-activation.json"),
        backups: parent.join("backups"),
    };
    fs::create_dir(&paths.source).unwrap();
    fs::create_dir(&paths.agent).unwrap();
    fs::create_dir(paths.legacy_live_record.parent().unwrap()).unwrap();
    paths
}

fn import(paths: &ImportPaths) -> Result<Snapshot> {
    activate_with(paths, acquire_catalog_fixture, |_, _, _, _| {
        ControlFlow::Continue(())
    })
}

#[test]
fn verified_activation_preserves_legacy_rows_and_reimport_is_a_disk_noop() {
    let sandbox = tempfile::tempdir().unwrap();
    let paths = paths(sandbox.path());
    let source = paths.source.join("workspaces.json");
    let document = if let Some(path) = std::env::var_os("GITTERM_STAGE3_COPIED_WORKSPACES") {
        serde_json::from_slice::<serde_json::Map<String, Value>>(&fs::read(path).unwrap()).unwrap()
    } else {
        fixture()
    };
    let historical = serde_json::to_vec(&document).unwrap();
    fs::write(&source, &historical).unwrap();
    let imported = import(&paths).unwrap();
    assert_eq!(imported.revision, 1);
    if !imported.document.contains_key("legacy_host_views") {
        assert_eq!(
            imported.document["active_workspace"],
            document["active_workspace"]
        );
    }
    let rows = imported.document["workspaces"].as_array().unwrap();
    let original_rows = document["workspaces"].as_array().unwrap();
    assert_eq!(original_rows.len(), 43);
    let local = original_rows
        .iter()
        .filter(|row| row["location"]["kind"] != "remote_agent");
    assert_eq!(rows.len(), local.clone().count());
    for (actual, original) in rows.iter().zip(local) {
        let mut expected = original.clone();
        if original.get("workspace_uid").is_none_or(Value::is_null) {
            let uid = actual["workspace_uid"].as_str().unwrap();
            assert!(uuid::Uuid::parse_str(uid).is_ok());
            expected["workspace_uid"] = json!(uid);
        }
        for field in ["tabs", "bottom_terminals"] {
            if let Some(tabs) = expected.get_mut(field).and_then(Value::as_array_mut) {
                for (index, tab) in tabs.iter_mut().enumerate() {
                    let uid = actual[field][index]["catalog_tab_id"].as_str().unwrap();
                    assert!(uuid::Uuid::parse_str(uid).is_ok());
                    tab["catalog_tab_id"] = json!(uid);
                }
            }
        }
        assert_eq!(actual, &expected);
    }
    assert_eq!(fs::read(&source).unwrap(), historical);
    let fingerprint = imported.activation.source_file.as_ref().unwrap();
    let exact_copy = source_copy(&paths.agent, fingerprint);
    assert_eq!(fs::read(&exact_copy).unwrap(), historical);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        fs::metadata(exact_copy).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fingerprint.size, historical.len() as u64);
    assert_eq!(
        fingerprint.modified,
        fs::metadata(&source).unwrap().modified().unwrap()
    );
    assert_eq!(fingerprint.sha256.len(), 64);
    let backup = imported.activation.backup.as_ref().unwrap();
    assert!(backup::verify(backup, &paths.source).is_ok());

    let catalog_path = paths.agent.join("workspace-catalog.json");
    let file_before = fs::metadata(&catalog_path).unwrap();
    let bytes_before = fs::read(&catalog_path).unwrap();
    fs::write(&source, b"old client can still change history").unwrap();
    let reimport = activate_with(
        &paths,
        |_| panic!("an active catalog does not drain legacy writers again"),
        |_, _, _, _| panic!("an active catalog does not redo the backup"),
    )
    .unwrap();
    let file_after = fs::metadata(&catalog_path).unwrap();
    assert_eq!(reimport.catalog_id, imported.catalog_id);
    assert_eq!(reimport.revision, 1);
    assert_eq!(file_before.ino(), file_after.ino());
    assert_eq!(fs::read(&catalog_path).unwrap(), bytes_before);
}

#[test]
fn missing_workspace_document_requires_an_empty_source() {
    let sandbox = tempfile::tempdir().unwrap();
    let paths = paths(sandbox.path());
    for name in ["tasks.json", "chat-meta", "workspaces.json.before-upgrade"] {
        let leftover = paths.source.join(name);
        fs::write(&leftover, b"legacy data").unwrap();
        assert!(
            matches!(import(&paths), Err(CatalogError::Invalid(message)) if message.contains(name))
        );
        assert!(!paths.agent.join("workspace-catalog.json").exists());
        fs::remove_file(leftover).unwrap();
    }
    let imported = import(&paths).unwrap();
    assert_eq!(imported.document["workspaces"], json!([]));
    assert!(imported.activation.source_file.is_none());
}

#[test]
fn active_catalog_receipt_survives_replacement_of_the_historical_root() {
    let sandbox = tempfile::tempdir().unwrap();
    let paths = paths(sandbox.path());
    let activation = import(&paths).unwrap();
    let restored = sandbox.path().join("restored");
    fs::rename(&paths.source, restored).unwrap();
    std::os::unix::fs::symlink(&paths.agent, &paths.source).unwrap();
    let snapshot = import(&paths).unwrap();
    assert_eq!(snapshot.catalog_id, activation.catalog_id);
    assert_eq!(snapshot.activation, activation.activation);
}

#[test]
fn cancelled_backup_or_corrupt_record_never_activates() {
    let sandbox = tempfile::tempdir().unwrap();
    let paths = paths(sandbox.path());
    fs::write(
        paths.source.join("workspaces.json"),
        serde_json::to_vec(&fixture()).unwrap(),
    )
    .unwrap();
    let result = activate_with(&paths, acquire_catalog_fixture, |_, _, _, _| {
        ControlFlow::Break(())
    });
    assert!(matches!(result, Err(CatalogError::Io(error)) if error.contains("cancelled")));
    assert!(!paths.agent.join("workspace-catalog.json").exists());
    assert!(!paths.agent.join(IMPORT_RECEIPT).exists());

    fs::write(&paths.legacy_live_record, b"corrupt preferences").unwrap();
    assert!(matches!(import(&paths), Err(CatalogError::Invalid(_))));
    assert!(!paths.agent.join("workspace-catalog.json").exists());
}

#[test]
fn tru150_catalog_backup_records_the_skipped_live_profile() {
    let sandbox = tempfile::tempdir().unwrap();
    let paths = paths(sandbox.path());
    let profile = paths.source.join("browser-profile");
    fs::create_dir(&profile).unwrap();
    fs::write(profile.join("Cookies"), b"live profile data").unwrap();
    let lock_target = format!("fixture-host-{}", std::process::id());
    std::os::unix::fs::symlink(&lock_target, profile.join("SingletonLock")).unwrap();
    let historical = serde_json::to_vec(&fixture()).unwrap();
    fs::write(paths.source.join(LEGACY_DOCUMENT), &historical).unwrap();
    fs::write(paths.source.join("settings.json"), b"{}").unwrap();

    let snapshot = activate_with(
        &paths,
        acquire_catalog_with_browser_fixture,
        |_, _, _, _| ControlFlow::Continue(()),
    )
    .unwrap();
    let saved = snapshot.activation.backup.unwrap();
    let manifest = backup::verify(&saved, &paths.source).unwrap();
    assert!(manifest.entries.iter().any(|entry| {
        entry.path == Path::new("browser-profile")
            && matches!(&entry.kind, backup::Kind::Skipped { reason }
                if reason == "Chrome profile ownership has not been released")
    }));
    assert!(!saved.join("state/browser-profile").exists());
    assert_eq!(
        fs::read(saved.join("state").join(LEGACY_DOCUMENT)).unwrap(),
        historical
    );
    assert_eq!(fs::read(saved.join("state/settings.json")).unwrap(), b"{}");
    assert_eq!(
        fs::read(profile.join("Cookies")).unwrap(),
        b"live profile data"
    );
    assert_eq!(
        fs::read_link(profile.join("SingletonLock")).unwrap(),
        Path::new(&lock_target)
    );
}

#[test]
fn tru150_catalog_reuses_existing_verified_backup_with_a_live_profile() {
    let sandbox = tempfile::tempdir().unwrap();
    let paths = paths(sandbox.path());
    let profile = paths.source.join("browser-profile");
    fs::create_dir(&profile).unwrap();
    fs::write(profile.join("Cookies"), b"backed up before Chrome opened").unwrap();
    fs::write(
        paths.source.join(LEGACY_DOCUMENT),
        serde_json::to_vec(&fixture()).unwrap(),
    )
    .unwrap();
    fs::create_dir(&paths.backups).unwrap();
    let saved = backup::create(&paths.source, &paths.backups, true).unwrap();
    let lock_target = format!("fixture-host-{}", std::process::id());
    std::os::unix::fs::symlink(&lock_target, profile.join("SingletonLock")).unwrap();
    let record = serde_json::to_vec(&json!({
        "root": paths.source,
        "backup": saved,
        "app_version": "fixture"
    }))
    .unwrap();
    fs::write(&paths.legacy_live_record, &record).unwrap();
    let snapshot = activate_with(
        &paths,
        acquire_catalog_with_browser_fixture,
        |_, _, _, _| {
            panic!("activation should reuse the verified backup");
        },
    )
    .unwrap();
    assert_eq!(snapshot.activation.backup.as_ref(), Some(&saved));
    assert_eq!(fs::read(&paths.legacy_live_record).unwrap(), record);
    assert_eq!(fs::read_dir(&paths.backups).unwrap().count(), 1);
}

#[test]
fn retries_at_the_verified_backup_receipt_after_interruption() {
    let sandbox = tempfile::tempdir().unwrap();
    let paths = paths(sandbox.path());
    let owner = StateLock::acquire_named_in_existing_root(&paths.agent, WRITER_LOCK).unwrap();
    let source = acquire_catalog_fixture(&paths.source).unwrap();
    let pending = Activation {
        source: paths.source.clone(),
        source_identity: source.source_identity(),
        backup: None,
        source_file: None,
        replaces: None,
    };
    let saved = verified_backup(
        &paths,
        &owner,
        &pending,
        source.browser_released(),
        |_, _, _, _| ControlFlow::Continue(()),
    )
    .unwrap();
    drop(source);
    drop(owner);
    assert!(!paths.agent.join("workspace-catalog.json").exists());

    let manifest = saved.join(backup::MANIFEST);
    let original = fs::read(&manifest).unwrap();
    fs::write(&manifest, b"broken backup").unwrap();
    assert!(
        matches!(import(&paths), Err(CatalogError::Io(error)) if error.contains("verify Live backup"))
    );
    assert!(!paths.agent.join("workspace-catalog.json").exists());

    fs::write(&manifest, original).unwrap();
    let snapshot = import(&paths).unwrap();
    assert_eq!(snapshot.activation.backup.as_ref(), Some(&saved));
    assert_eq!(fs::read_dir(&paths.backups).unwrap().count(), 1);
}

#[test]
fn rejects_aliases_before_copying_or_activating() {
    let sandbox = tempfile::tempdir().unwrap();
    let mut paths = paths(sandbox.path());
    let original_agent = paths.agent.clone();
    let alias = sandbox.path().join("agent-alias");
    std::os::unix::fs::symlink(&paths.source, &alias).unwrap();
    paths.agent = alias;
    assert!(matches!(import(&paths), Err(CatalogError::Io(error)) if error.contains("overlaps")));
    paths.agent = original_agent;
    let original = sandbox.path().join("shared-file.json");
    fs::write(&original, serde_json::to_vec(&fixture()).unwrap()).unwrap();
    fs::hard_link(&original, paths.source.join("workspaces.json")).unwrap();
    // The source lease inspects the file before the importer opens it.
    assert!(
        matches!(import(&paths), Err(CatalogError::Invalid(error)) if error.contains("one link"))
    );
    assert_eq!(fs::metadata(original).unwrap().nlink(), 2);
    assert!(!paths.agent.join("workspace-catalog.json").exists());
}

#[test]
fn reset_and_reimport_retains_the_prior_catalog_and_is_safe_to_retry() {
    let sandbox = tempfile::tempdir().unwrap();
    let paths = paths(sandbox.path());
    let source = paths.source.join(LEGACY_DOCUMENT);
    let initial = import(&paths).unwrap();
    let owner = StateLock::acquire_named_in_existing_root(&paths.agent, WRITER_LOCK).unwrap();
    let reimport = || {
        activate_on_writer_with(
            &paths,
            &owner,
            Some(&initial.catalog_id),
            acquire_catalog_fixture,
            |_, _, _, _| ControlFlow::Continue(()),
        )
    };
    fs::write(&source, b"corrupt historical restore").unwrap();
    assert!(reimport().is_err());
    assert_eq!(
        disk::load(&owner).unwrap().snapshot.catalog_id,
        initial.catalog_id
    );
    fs::write(&source, serde_json::to_vec(&fixture()).unwrap()).unwrap();
    let next = reimport().unwrap().snapshot;
    assert_ne!(next.catalog_id, initial.catalog_id);
    assert_eq!(
        next.activation.replaces.as_deref(),
        Some(initial.catalog_id.as_str())
    );
    let archive = paths.agent.join(format!(
        "workspace-catalog-before-{}.json",
        initial.catalog_id
    ));
    let archived: Catalog = serde_json::from_slice(&fs::read(archive).unwrap()).unwrap();
    assert_eq!(archived.snapshot.catalog_id, initial.catalog_id);
    fs::remove_file(source).unwrap();
    assert_eq!(reimport().unwrap().snapshot.catalog_id, next.catalog_id);
}

#[test]
fn recover_an_interrupted_backup_reservation() {
    let sandbox = tempfile::tempdir().unwrap();
    let paths = paths(sandbox.path());
    fs::write(
        paths.source.join(LEGACY_DOCUMENT),
        serde_json::to_vec(&fixture()).unwrap(),
    )
    .unwrap();
    let owner = StateLock::acquire_named_in_existing_root(&paths.agent, WRITER_LOCK).unwrap();
    let source = acquire_catalog_fixture(&paths.source).unwrap();
    fs::create_dir_all(&paths.backups).unwrap();
    let incomplete = paths.backups.join("reserved");
    fs::create_dir(&incomplete).unwrap();
    fs::write(incomplete.join("partial-state"), b"partial").unwrap();
    disk::persist(
        &owner,
        &paths.agent.join(IMPORT_RECEIPT),
        &BackupReceipt {
            activation: Activation {
                source: paths.source.clone(),
                source_identity: source.source_identity(),
                backup: Some(incomplete.clone()),
                source_file: None,
                replaces: None,
            },
            preparing: true,
        },
    )
    .unwrap();
    drop(source);
    drop(owner);
    let activated = import(&paths).unwrap();
    assert!(!incomplete.exists());
    assert!(backup::verify(activated.activation.backup.as_ref().unwrap(), &paths.source).is_ok());
}

#[cfg(target_os = "macos")]
#[test]
fn pending_import_finishes_after_a_restart_changed_the_device_number() {
    for (preparing, replaced) in [(true, false), (false, false), (true, true)] {
        let sandbox = tempfile::tempdir().unwrap();
        let paths = paths(sandbox.path());
        fs::write(
            paths.source.join(LEGACY_DOCUMENT),
            serde_json::to_vec(&fixture()).unwrap(),
        )
        .unwrap();
        let owner = StateLock::acquire_named_in_existing_root(&paths.agent, WRITER_LOCK).unwrap();
        let source = acquire_catalog_fixture(&paths.source).unwrap();
        let mut activation = Activation {
            source: paths.source.clone(),
            source_identity: source.source_identity(),
            backup: None,
            source_file: None,
            replaces: None,
        };
        let backup = if preparing {
            let reserved = paths.backups.join("reserved");
            fs::create_dir_all(&reserved).unwrap();
            reserved
        } else {
            verified_backup(
                &paths,
                &owner,
                &activation,
                source.browser_released(),
                |_, _, _, _| ControlFlow::Continue(()),
            )
            .unwrap()
        };
        let (device, inode) = activation.source_identity.unwrap();
        activation.source_identity = Some((device + 2, inode + u64::from(replaced)));
        activation.backup = Some(backup.clone());
        disk::persist(
            &owner,
            &paths.agent.join(IMPORT_RECEIPT),
            &BackupReceipt {
                activation,
                preparing,
            },
        )
        .unwrap();
        drop(source);
        drop(owner);
        if replaced {
            assert!(matches!(import(&paths), Err(CatalogError::Invalid(error))
                if error.contains("different source")));
            assert!(backup.exists());
            continue;
        }
        let snapshot = import(&paths).unwrap();
        // The new catalog records the identity as it is now.
        assert_eq!(snapshot.activation.source_identity, Some((device, inode)));
        assert_eq!(
            snapshot.activation.backup.as_ref() == Some(&backup),
            !preparing
        );
    }
}
