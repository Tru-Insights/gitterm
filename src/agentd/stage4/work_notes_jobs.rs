//! One host-wide schedule around the unchanged WorkNotes git runner.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gitterm_core::work_notes::{self, Job, JobResult, NotesWriter, WorkNotes};
use tokio::sync::Notify;
use tokio::time::Instant;

use super::host_settings::HostSettingsStore;
use super::work_jobs::WorkJobs;

pub(super) struct NotesConfig {
    pub root: Option<PathBuf>,
    pub allow_writes: bool,
}

impl NotesConfig {
    pub fn production(agent_root: &Path) -> Self {
        let home = dirs::home_dir();
        let default = crate::agentd::config::AgentConfigFile::dir();
        let overridden = std::env::var_os("GITTERM_V6_AGENT_CONFIG_DIR")
            .is_some_and(|dir| !dir.to_string_lossy().trim().is_empty());
        // Fixture agents and custom store roots must never write real notes.
        let allow_writes = !cfg!(test)
            && !overridden
            && default.and_then(|path| path.canonicalize().ok()).as_deref() == Some(agent_root);
        Self {
            root: home.map(|home| home.join("Work")),
            allow_writes,
        }
    }
}

#[derive(Default)]
struct Deadlines {
    poll: Option<Instant>,
    quiet: Option<Instant>,
    network: Option<Instant>,
    seen: Option<work_notes::Fingerprint>,
    usable: bool,
}

impl Deadlines {
    fn next(&self) -> Option<Instant> {
        if !self.usable {
            return None;
        }
        self.poll
            .into_iter()
            .chain(self.quiet)
            .chain(self.network)
            .min()
    }

    // WorkNotes makes all the job decisions. Track only the times at which
    // a call to next_job could change its answer.
    fn finished(&mut self, began: Instant, result: &JobResult, now: Instant) {
        match result {
            JobResult::Probe(Ok(())) => {
                self.usable = true;
                self.network = Some(now + work_notes::PUSH_RETRY);
            }
            JobResult::Status(status) => {
                self.poll = Some(began + work_notes::POLL_INTERVAL);
                if let Some(seen) = status.as_ref().ok().filter(|seen| **seen != self.seen) {
                    self.seen.clone_from(seen);
                    self.quiet = seen.as_ref().map(|_| now + work_notes::QUIET_PERIOD);
                }
            }
            JobResult::Commit(report) => {
                self.quiet = None;
                if let Ok(report) = report {
                    self.seen.clone_from(&report.after);
                    if report.push.is_some() {
                        self.network = Some(now + work_notes::PUSH_RETRY);
                    }
                }
            }
            JobResult::Push(_) | JobResult::Sync(_) => {
                self.network = Some(now + work_notes::PUSH_RETRY);
            }
            JobResult::Probe(Err(_)) | JobResult::Failed(_) => {}
        }
    }
}

pub(super) async fn run(
    work: Arc<WorkJobs>,
    config: NotesConfig,
    settings: Arc<HostSettingsStore>,
    park: Arc<Notify>,
) {
    let Some(root) = config.root else {
        work.notes_status(
            false,
            "",
            "cannot resolve the home directory for Work notes",
        );
        return;
    };
    let mut changes = settings.subscribe();
    loop {
        let enabled = config.allow_writes && settings.snapshot().settings.work_notes.auto_commit;
        if enabled {
            if let Err(error) = run_enabled(&work, &root, &settings, &mut changes, &park).await {
                work.notes_status(false, "", &error);
            }
        } else {
            work.notes_status(false, "", "");
        }
        tokio::select! {
            biased;
            _ = work.stopping.cancelled() => return,
            change = changes.recv() => if change.is_err_and(|error| matches!(error, tokio::sync::broadcast::error::RecvError::Closed)) {
                return;
            },
        }
    }
}

async fn run_enabled(
    work: &WorkJobs,
    root: &Path,
    settings: &HostSettingsStore,
    changes: &mut tokio::sync::broadcast::Receiver<super::store::Group>,
    park: &Notify,
) -> Result<(), String> {
    let writer = Arc::new(NotesWriter::authorize(root.to_owned(), true)?);
    let mut notes = WorkNotes::new(root.to_owned(), true);
    let mut times = Deadlines::default();
    let mut error = String::new();
    work.notes_status(true, "", &error);
    loop {
        if work.stopping.is_cancelled() || !settings.snapshot().settings.work_notes.auto_commit {
            return Ok(());
        }
        let began = Instant::now();
        if let Some(job) = notes.next_job(began.into_std()) {
            let writer = writer.clone();
            let (result, plain_folder) = tokio::task::spawn_blocking(move || {
                let result = work_notes::run(writer.root(), job, Some(&writer));
                let plain_folder = matches!(&result, JobResult::Probe(Err(error)) if error == "not a git repo")
                    && !writer.root().join(".git").exists();
                (result, plain_folder)
            })
            .await
            .unwrap_or_else(|error| {
                let error = format!("run Work notes job: {error}");
                let result = match job {
                    Job::Probe => JobResult::Probe(Err(error)),
                    Job::Status => JobResult::Status(Err(error)),
                    Job::Commit { .. } => JobResult::Commit(Err(error)),
                    Job::Push => JobResult::Push(Err(error)),
                    Job::Sync => JobResult::Sync(Err(error)),
                };
                (result, false)
            });
            let now = Instant::now();
            times.finished(began, &result, now);
            match &result {
                JobResult::Probe(Err(message))
                | JobResult::Status(Err(message))
                | JobResult::Sync(Err(message))
                | JobResult::Failed(message) => error.clone_from(message),
                JobResult::Probe(Ok(())) | JobResult::Sync(Ok(())) => error.clear(),
                _ => {}
            }
            if matches!(result, JobResult::Probe(Err(_))) {
                let unusable = matches!(
                    error.as_str(),
                    "no such folder" | "the repo has no origin remote"
                ) || error.starts_with("inside the git repo at ")
                    || plain_folder;
                if !unusable && error == "not a git repo" {
                    error = "Git could not open the Work repository. Check the agent’s Git path and permissions.".into();
                }
                work.notes_status(!unusable, "", if unusable { "" } else { &error });
                if unusable {
                    // No notes repository is a supported setup. Other probe
                    // errors may be the launch environment and get retried.
                    return Ok(());
                }
                tokio::select! {
                    _ = work.stopping.cancelled() => return Ok(()),
                    _ = tokio::time::sleep(work_notes::POLL_INTERVAL) => {},
                    _ = changes.recv() => {},
                }
                notes = WorkNotes::new(root.to_owned(), true);
                times = Deadlines::default();
                continue;
            }
            notes.finish(result, now.into_std());
            work.notes_status(true, notes.note().unwrap_or_default(), &error);
            continue;
        }
        tokio::select! {
            biased;
            _ = work.stopping.cancelled() => return Ok(()),
            _ = changes.recv() => {},
            _ = park.notified() => notes.request_commit(),
            _ = super::work_jobs::sleep_until(times.next()) => {},
        }
    }
}
