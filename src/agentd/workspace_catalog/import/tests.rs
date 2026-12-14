use super::*;
use crate::{agentd::workspace_catalog::tests::fixture, iced_retirement::acquire_catalog_fixture};
use serde_json::Value;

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
    assert_eq!(
        imported.document["active_workspace"],
        document["active_workspace"]
    );
    let rows = imported.document["workspaces"].as_array().unwrap();
    assert_eq!(rows.len(), 43);
    for (actual, original) in rows.iter().zip(document["workspaces"].as_array().unwrap()) {
        let mut expected = original.clone();
        if original.get("workspace_uid").is_none_or(Value::is_null) {
            let uid = actual["workspace_uid"].as_str().unwrap();
            assert!(uuid::Uuid::parse_str(uid).is_ok());
            expected["workspace_uid"] = json!(uid);
        }
        assert_eq!(actual, &expected);
    }
    assert_eq!(fs::read(&source).unwrap(), historical);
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
fn reuses_existing_verified_backup_and_retains_historical_record() {
    let sandbox = tempfile::tempdir().unwrap();
    let paths = paths(sandbox.path());
    fs::create_dir(&paths.backups).unwrap();
    let saved = backup::create(&paths.source, &paths.backups, true).unwrap();
    let record = serde_json::to_vec(&json!({
        "root": paths.source,
        "backup": saved,
        "app_version": "fixture"
    }))
    .unwrap();
    fs::write(&paths.legacy_live_record, &record).unwrap();
    let snapshot = import(&paths).unwrap();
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
    };
    let saved = verified_backup(&paths, &owner, &pending, |_, _, _, _| {
        ControlFlow::Continue(())
    })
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
