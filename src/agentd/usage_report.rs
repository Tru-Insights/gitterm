use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use gitterm_core::{
    desktop_store::{self, LoadState},
    usage::{self, Pricing, UsageCache, UsageConfig, UsageSources, UsageWindow},
};
use tokio::sync::watch;

type Report = Result<Arc<str>, String>;
type Pending = watch::Receiver<Option<Report>>;

#[derive(Default)]
pub(super) struct Reports {
    cache: Mutex<UsageCache>,
    pending: Mutex<HashMap<UsageWindow, Pending>>,
}

impl Reports {
    pub(super) async fn report(
        self: &Arc<Self>,
        window: UsageWindow,
        root: PathBuf,
        home: PathBuf,
        settings: Option<UsageConfig>,
    ) -> Report {
        let mut pending = {
            let mut pending = self.pending.lock().unwrap();
            pending
                .entry(window)
                .or_insert_with(|| {
                    let (result, ready) = watch::channel(None);
                    let reports = self.clone();
                    tokio::spawn(async move {
                        let worker = reports.clone();
                        let report = tokio::task::spawn_blocking(move || {
                            worker.scan(window, root, home, settings)
                        })
                        .await
                        .unwrap_or_else(|error| Err(format!("Usage scan worker: {error}")));
                        let mut pending = reports.pending.lock().unwrap();
                        result.send_replace(Some(report));
                        pending.remove(&window);
                    });
                    ready
                })
                .clone()
        };
        let report = pending
            .wait_for(Option::is_some)
            .await
            .map_err(|_| "Usage scan stopped".to_owned())?;
        report.as_ref().unwrap().clone()
    }

    fn scan(
        &self,
        window: UsageWindow,
        root: PathBuf,
        home: PathBuf,
        settings: Option<UsageConfig>,
    ) -> Report {
        let config = match settings {
            Some(settings) => settings,
            None => match desktop_store::read_settings(&root) {
                LoadState::Valid(settings) => settings.usage,
                LoadState::Missing => Default::default(),
                LoadState::Refused(error) => return Err(format!("Read Usage settings: {error}")),
            },
        };
        let report = usage::scan_usage_local(
            &UsageSources::under(&home),
            window,
            &Pricing::with_overrides(&config),
            &mut self.cache.lock().unwrap(),
        );
        serde_json::to_string(&report)
            .map(Arc::from)
            .map_err(|error| format!("Encode Usage report: {error}"))
    }
}
