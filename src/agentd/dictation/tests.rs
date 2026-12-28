use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

pub(super) const FIXTURE_TEXT: &str = "synthetic dictation canary 298f1";
pub(super) const FIXTURE_SAMPLE: f32 = 0.495_278_98;

#[derive(Default)]
pub(super) struct Fake {
    pub(super) verified: AtomicUsize,
    pub(super) jobs: AtomicUsize,
    pub(super) aborts: AtomicUsize,
    pub(super) hold: bool,
    pub(super) refuse: bool,
    pub(super) changed: bool,
}

impl Backend for Fake {
    fn verify_model(&self, _: &Path) -> Result<(), String> {
        self.verified.fetch_add(1, Ordering::SeqCst);
        if self.refuse {
            return Err("fixture refuses the model".into());
        }
        Ok(())
    }

    fn transcribe(
        &self,
        _: &Path,
        audio: &[f32],
        hooks: InferenceHooks<'_>,
    ) -> Result<String, InferenceError> {
        assert!(audio.iter().all(|sample| *sample == FIXTURE_SAMPLE));
        self.jobs.fetch_add(1, Ordering::SeqCst);
        if self.changed {
            return Err(InferenceError::ModelChanged("fixture replaced".into()));
        }
        if self.hold {
            loop {
                if (hooks.abort)() {
                    self.aborts.fetch_add(1, Ordering::SeqCst);
                    return Err(InferenceError::Compute);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        for percent in 0..=100 {
            (hooks.progress)(percent);
        }
        Ok(FIXTURE_TEXT.into())
    }
}

pub(super) fn service(root: &Path, backend: Arc<dyn Backend>) -> Arc<Service> {
    let service = Service::with_backend(
        root.into(),
        Activity::default(),
        CancellationToken::new(),
        backend,
    );
    service.set_model(ModelState::Ready(DictationModel {
        file_name: model::FILE_NAME.into(),
        sha256: "fixture".into(),
        bytes: 10_000_000,
    }));
    service
}

#[tokio::test]
async fn status_watch_emits_only_on_change() {
    let root = tempfile::tempdir().unwrap();
    let service = service(root.path(), Arc::new(Fake::default()));
    let (initial, mut changes) = service.watch();
    service.set_model(ModelState::Ready(initial.model.clone().unwrap()));
    assert!(matches!(
        changes.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));

    service.set_model(ModelState::Preparing);
    service.set_model(ModelState::Missing("fixture model missing".into()));
    let preparing = changes.recv().await.unwrap();
    let missing = changes.recv().await.unwrap();
    assert_eq!(preparing.state(), DictationState::Preparing);
    assert_eq!(missing.state(), DictationState::ModelMissing);
    assert_eq!(preparing.revision, initial.revision + 1);
    assert_eq!(missing.revision, preparing.revision + 1);
    assert!(matches!(
        changes.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
}
