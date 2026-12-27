use super::*;
use crate::agentd::dictation::tests::Fake;
use std::{io::Write, sync::atomic::Ordering};

fn fixture(path: &Path, magic: u32) {
    let mut out = File::create(path).unwrap();
    for value in [magic, 51864, 1500, 512, 8, 6, 448, 512, 8, 6, 80, 1] {
        out.write_all(&value.to_le_bytes()).unwrap();
    }
    out.set_len(MIN_SIZE).unwrap();
}

fn historical() -> (tempfile::TempDir, PathBuf) {
    let desktop = tempfile::tempdir().unwrap();
    let models = desktop.path().join("models");
    fs::create_dir(&models).unwrap();
    (desktop, models.join(FILE_NAME))
}

fn activation(root: &Path) -> Activation {
    Activation {
        source: root.into(),
        source_identity: crate::agentd::state_handoff::source_identity(root).unwrap(),
        backup: None,
        source_file: None,
        replaces: None,
    }
}

#[test]
fn transfer_refuses_symlink_hardlink_wrong_owner_bad_magic() {
    let root = tempfile::tempdir().unwrap();
    let (desktop, source) = historical();
    let other = source.with_extension("fixture");
    fixture(&other, 0x67676d6c);
    let engine = Fake::default();
    std::os::unix::fs::symlink(&other, &source).unwrap();
    assert!(prepare(
        root.path(),
        Some(&activation(desktop.path())),
        &engine,
        || {}
    )
    .is_err());
    fs::remove_file(&source).unwrap();
    fs::hard_link(&other, &source).unwrap();
    assert!(prepare(
        root.path(),
        Some(&activation(desktop.path())),
        &engine,
        || {}
    )
    .is_err());
    fs::remove_file(&source).unwrap();
    assert!(verify_file(&File::open(&other).unwrap(), owner_uid().wrapping_add(1)).is_err());
    fixture(&source, 0xeeeeeeee);
    let error = prepare(
        root.path(),
        Some(&activation(desktop.path())),
        &engine,
        || {},
    )
    .unwrap_err();
    assert!(error.to_string().contains("GGML magic"));
    assert_eq!(engine.verified.load(Ordering::SeqCst), 0);
    assert!(!root.path().join("models").join(FILE_NAME).exists());
}

#[test]
fn transfer_resumes_after_interrupt() {
    let root = tempfile::tempdir().unwrap();
    let (desktop, source) = historical();
    fixture(&source, 0x67676d6c);
    let dir = root.path().join("models");
    private_directory(&dir).unwrap();
    let pending = new_pending(&dir.join(PENDING), source.clone(), Origin::Transfer).unwrap();
    let staged = dir.join(format!(".staging-{}", pending.id));
    staged_file(&staged)
        .unwrap()
        .write_all(b"partial copy")
        .unwrap();
    let inode = fs::metadata(&staged).unwrap().ino();

    let engine = Fake::default();
    let model = prepare(
        root.path(),
        Some(&activation(desktop.path())),
        &engine,
        || {},
    )
    .unwrap()
    .unwrap();
    assert_eq!(model.bytes, MIN_SIZE);
    let installed = dir.join(FILE_NAME);
    assert_eq!(fs::metadata(&installed).unwrap().ino(), inode);
    assert!(!staged.exists());
    assert!(!dir.join(PENDING).exists());

    // Simulate a crash after rename and before the receipt. The durable
    // pending record completes the original transfer without a second load.
    let receipt: Receipt = read_record(&dir.join(RECEIPT)).unwrap().unwrap();
    fs::rename(dir.join(RECEIPT), dir.join("receipt-fixture")).unwrap();
    write_record(
        &dir.join(PENDING),
        &Pending {
            verified: Some(receipt),
            ..pending
        },
    )
    .unwrap();
    fs::remove_file(source).unwrap();
    let resumed = prepare(
        root.path(),
        Some(&activation(desktop.path())),
        &engine,
        || {},
    )
    .unwrap()
    .unwrap();
    assert_eq!(resumed, model);
    assert_eq!(engine.verified.load(Ordering::SeqCst), 1);
    let receipt: Receipt = read_record(&dir.join(RECEIPT)).unwrap().unwrap();
    assert_eq!(receipt.origin, Origin::Transfer);
}

#[test]
fn receipt_prevents_second_import() {
    let root = tempfile::tempdir().unwrap();
    let (desktop, source) = historical();
    fixture(&source, 0x67676d6c);
    let engine = Fake::default();
    let before = prepare(
        root.path(),
        Some(&activation(desktop.path())),
        &engine,
        || {},
    )
    .unwrap();
    assert!(before.is_some());
    fixture(&source, 0x1234);
    let after = prepare(
        root.path(),
        Some(&activation(desktop.path())),
        &engine,
        || panic!("second transfer"),
    )
    .unwrap();
    assert_eq!(before, after);
    assert_eq!(engine.verified.load(Ordering::SeqCst), 1);
}

#[test]
fn undeletable_leftover_download_keeps_verified_model_ready() {
    let root = tempfile::tempdir().unwrap();
    let (desktop, source) = historical();
    fixture(&source, 0x67676d6c);
    let engine = Fake::default();
    let activation = activation(desktop.path());
    let model = prepare(root.path(), Some(&activation), &engine, || {})
        .unwrap()
        .unwrap();
    let leftover = root.path().join("models").join(DOWNLOAD_STAGE);
    fs::create_dir(&leftover).unwrap();

    let prepared = prepare(root.path(), Some(&activation), &engine, || {
        panic!("the verified model should already be ready")
    })
    .unwrap();
    assert_eq!(prepared, Some(model));
    assert!(leftover.is_dir());
    assert_eq!(engine.verified.load(Ordering::SeqCst), 1);
}

#[test]
fn deleted_agent_model_is_missing_not_reimported() {
    let root = tempfile::tempdir().unwrap();
    let (desktop, source) = historical();
    fixture(&source, 0x67676d6c);
    let engine = Fake::default();
    prepare(
        root.path(),
        Some(&activation(desktop.path())),
        &engine,
        || {},
    )
    .unwrap()
    .unwrap();
    fs::remove_file(root.path().join("models").join(FILE_NAME)).unwrap();
    assert!(prepare(
        root.path(),
        Some(&activation(desktop.path())),
        &engine,
        || panic!("second transfer")
    )
    .unwrap()
    .is_none());
    assert_eq!(engine.verified.load(Ordering::SeqCst), 1);
}

#[test]
fn placed_model_adopted_once() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("models");
    DirBuilder::new().mode(0o755).create(&dir).unwrap();
    let placed = dir.join(FILE_NAME);
    fixture(&placed, 0x67676d6c);
    let original = fs::metadata(&placed).unwrap();
    let engine = Fake::default();
    let adopted = prepare(root.path(), None, &engine, || {}).unwrap().unwrap();
    let copy = fs::metadata(&placed).unwrap();
    assert_ne!(original.ino(), copy.ino());
    assert_eq!(copy.mode() & 0o777, 0o600);
    assert_eq!(
        prepare(root.path(), None, &engine, || panic!("second adoption")).unwrap(),
        Some(adopted)
    );
    assert_eq!(engine.verified.load(Ordering::SeqCst), 1);
    let receipt: Receipt = read_record(&dir.join(RECEIPT)).unwrap().unwrap();
    assert_eq!(receipt.origin, Origin::Placed);
}

#[test]
fn ready_model_removes_only_unjournaled_download_stage() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("models");
    private_directory(&dir).unwrap();
    let destination = dir.join(FILE_NAME);
    fixture(&destination, 0x67676d6c);
    let engine = Fake::default();
    let staged = dir.join(DOWNLOAD_STAGE);
    fs::write(&staged, b"abandoned download").unwrap();
    let ready = prepare(root.path(), None, &engine, || {}).unwrap().unwrap();
    assert!(!staged.exists());

    for origin in [Origin::Transfer, Origin::Install] {
        fs::write(&staged, b"partial download").unwrap();
        new_pending(&dir.join(PENDING), destination.clone(), origin).unwrap();
        let model = prepare(root.path(), None, &engine, || panic!("already ready")).unwrap();
        assert_eq!(model.as_ref(), Some(&ready));
        assert_eq!(staged.exists(), origin == Origin::Install);
    }
}

#[test]
fn downloaded_model_recovers_before_and_after_rename() {
    let pin = gitterm_core::dictation::SpeechModel {
        bytes: MIN_SIZE,
        sha256: "a6c21cbd30c1bd4c4d9d759a442652881ca08d883e0c0f73761dfe472b49b323",
        ..gitterm_core::dictation::SPEECH_MODEL
    };
    for renamed in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("models");
        private_directory(&dir).unwrap();
        let staged = dir.join(DOWNLOAD_STAGE);
        let file = open_staging(&staged).unwrap();
        fixture(&staged, 0x67676d6c);
        let metadata = file.metadata().unwrap();
        let model = publish_download(&dir, &metadata, None, &pin).unwrap();

        // Recreate the durable journal and rewind publication to the chosen crash boundary.
        let receipt = dir.join(RECEIPT);
        let pending = dir.join(PENDING);
        write_record(
            &pending,
            &Pending {
                id: Uuid::new_v4(),
                origin: Origin::Install,
                source: PathBuf::from(pin.url),
                verified: read_record(&receipt).unwrap(),
            },
        )
        .unwrap();
        fs::remove_file(&receipt).unwrap();
        if !renamed {
            fs::rename(dir.join(FILE_NAME), &staged).unwrap();
        }

        let engine = Fake::default();
        assert_eq!(
            prepare(root.path(), None, &engine, || {}).unwrap(),
            Some(model)
        );
        let installed = open_verified(root.path()).unwrap();
        assert_eq!(installed.metadata().unwrap().ino(), metadata.ino());
        assert_eq!(engine.verified.load(Ordering::SeqCst), 0);
        assert!(!pending.exists());
        assert!(!staged.exists());
        let receipt: Receipt = read_record(&receipt).unwrap().unwrap();
        assert_eq!(receipt.origin, Origin::Install);
    }
}

#[test]
fn status_start_loads_no_model() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("models");
    private_directory(&dir).unwrap();
    fixture(&dir.join(FILE_NAME), 0x67676d6c);
    let adopt = Fake::default();
    let ready = prepare(root.path(), None, &adopt, || {}).unwrap().unwrap();

    let engine = std::sync::Arc::new(Fake::default());
    for _ in 0..10 {
        let service = super::super::Service::with_backend(
            root.path().into(),
            Default::default(),
            tokio_util::sync::CancellationToken::new(),
            engine.clone(),
        );
        service.set_model(service.prepare_model(None));
        let status = service.watch().0;
        assert_eq!(status.state(), super::super::DictationState::Ready);
        assert_eq!(status.model.as_ref(), Some(&ready));
    }
    assert_eq!(engine.verified.load(Ordering::SeqCst), 0);
    assert_eq!(engine.jobs.load(Ordering::SeqCst), 0);
}

#[test]
fn interrupted_activation_preserves_a_new_owner_placement() {
    let root = tempfile::tempdir().unwrap();
    let (desktop, source) = historical();
    fixture(&source, 0x67676d6c);
    let engine = Fake::default();
    let desktop = activation(desktop.path());
    let older = prepare(root.path(), Some(&desktop), &engine, || {})
        .unwrap()
        .unwrap();
    let dir = root.path().join("models");
    let target = dir.join(FILE_NAME);
    let verified: Receipt = read_record(&dir.join(RECEIPT)).unwrap().unwrap();
    fs::remove_file(dir.join(RECEIPT)).unwrap();
    let pending = new_pending(&dir.join(PENDING), source, Origin::Transfer).unwrap();
    let staged = dir.join(format!(".staging-{}", pending.id));
    fs::rename(&target, &staged).unwrap();
    write_record(
        &dir.join(PENDING),
        &Pending {
            verified: Some(verified),
            ..pending
        },
    )
    .unwrap();

    fixture(&target, 0x67676d6c);
    let mut placed = OpenOptions::new().write(true).open(&target).unwrap();
    placed.seek(SeekFrom::Start(1024)).unwrap();
    placed.write_all(b"new owner model").unwrap();
    let newer = prepare(root.path(), Some(&desktop), &engine, || {})
        .unwrap()
        .unwrap();
    assert_ne!(newer.sha256, older.sha256);
    assert!(open_verified(root.path()).is_ok());
    assert!(!staged.exists());
    let receipt: Receipt = read_record(&dir.join(RECEIPT)).unwrap().unwrap();
    assert_eq!(receipt.origin, Origin::Placed);
}

#[test]
fn refused_copy_leaves_no_staging_file_and_can_be_retried() {
    let root = tempfile::tempdir().unwrap();
    let (desktop, source) = historical();
    fixture(&source, 0x67676d6c);
    let original = fs::read(&source).unwrap();
    let refusing = Fake {
        refuse: true,
        ..Default::default()
    };
    let desktop = activation(desktop.path());
    assert!(prepare(root.path(), Some(&desktop), &refusing, || {}).is_err());
    let left = |prefix: &str| {
        fs::read_dir(root.path().join("models"))
            .unwrap()
            .filter(|entry| {
                let name = entry.as_ref().unwrap().file_name();
                name.to_string_lossy().starts_with(prefix)
            })
            .count()
    };
    assert_eq!(left(".staging-"), 0);
    assert_eq!(fs::read(&source).unwrap(), original);
    assert!(
        prepare(root.path(), Some(&desktop), &Fake::default(), || {})
            .unwrap()
            .is_some()
    );
    assert_eq!(left(".staging-"), 0);
    assert_eq!(left(FILE_NAME), 1);
}

#[test]
fn damaged_staged_copy_is_copied_again() {
    let root = tempfile::tempdir().unwrap();
    let (desktop, source) = historical();
    fixture(&source, 0x67676d6c);
    let desktop = activation(desktop.path());
    let engine = Fake::default();
    prepare(root.path(), Some(&desktop), &engine, || {}).unwrap();
    // Rewind to the moment between verification and activation.
    let dir = root.path().join("models");
    let mut verified: Receipt = read_record(&dir.join(RECEIPT)).unwrap().unwrap();
    let id = Uuid::new_v4();
    verified.sha256 = "damaged".into();
    fs::rename(dir.join(FILE_NAME), dir.join(format!(".staging-{id}"))).unwrap();
    fs::remove_file(dir.join(RECEIPT)).unwrap();
    let pending = Pending {
        id,
        origin: Origin::Transfer,
        source,
        verified: Some(verified),
    };
    write_record(&dir.join(PENDING), &pending).unwrap();
    assert!(prepare(root.path(), Some(&desktop), &engine, || {}).is_err());
    assert!(prepare(root.path(), Some(&desktop), &engine, || {})
        .unwrap()
        .is_some());
}
