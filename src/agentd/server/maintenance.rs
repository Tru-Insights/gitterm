//! One hourly tick for launchd logs, turn snapshots, and stopped workers.
use std::{
    collections::BTreeSet,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use gitterm_core::turn_snapshots::{self, MaintenanceControl, SnapshotRoots};
use tokio::sync::mpsc;
use tokio::time::{self, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use super::GitTermAgentService;

#[cfg(test)]
mod tests;

const PERIOD: Duration = Duration::from_secs(3600);
#[cfg(target_os = "macos")]
const ARCHIVE_WAIT: Duration = Duration::from_secs(60);
#[cfg(target_os = "macos")]
const STARTUP_ARCHIVE_BUDGET: Duration = Duration::from_secs(10 * 60);
#[cfg(target_os = "macos")]
const STARTUP_ARCHIVE_BACKOFF: Duration = Duration::from_secs(5);
const STARTUP_MAX_AGE_SECS: i64 = 24 * 3600;
const SWEEP_STAMP: &str = "last-turn-snapshot-sweep";

pub(in crate::agentd) struct ClosedChat {
    pub id: String,
    pub checkout: PathBuf,
}

pub(super) fn spawn(
    service: GitTermAgentService,
    desktop: PathBuf,
    #[cfg(target_os = "macos")] logs: Option<Arc<super::super::agent_logs::AgentLogs>>,
    stopping: CancellationToken,
    closed: mpsc::UnboundedReceiver<ClosedChat>,
) -> tokio::task::JoinHandle<std::io::Result<()>> {
    // Core's sweep mixes async Git with synchronous directory and lock work.
    // Keep that work and its child tasks off the serving runtime.
    tokio::task::spawn_blocking(move || {
        let mut runtime = tokio::runtime::Builder::new_current_thread();
        runtime.enable_all();
        #[cfg(target_os = "macos")]
        runtime.on_thread_start(|| {
            set_background_priority(libc::PRIO_DARWIN_BG);
        });
        let runtime = runtime.build()?;
        #[cfg(target_os = "macos")]
        let _priority = BackgroundPriority::set();
        runtime.block_on(run(
            service,
            desktop,
            #[cfg(target_os = "macos")]
            logs,
            stopping,
            closed,
        ));
        Ok(())
    })
}

#[cfg(target_os = "macos")]
struct BackgroundPriority;

#[cfg(target_os = "macos")]
impl BackgroundPriority {
    fn set() -> Option<Self> {
        // SAFETY: Darwin's thread selector with who=0 affects this thread only.
        if unsafe { libc::getpriority(libc::PRIO_DARWIN_THREAD, 0) } != 0 {
            return None;
        }
        set_background_priority(libc::PRIO_DARWIN_BG).then_some(Self)
    }
}

#[cfg(target_os = "macos")]
impl Drop for BackgroundPriority {
    fn drop(&mut self) {
        set_background_priority(0);
    }
}

#[cfg(target_os = "macos")]
fn set_background_priority(priority: libc::c_int) -> bool {
    // SAFETY: Darwin's thread selector with who=0 affects this thread only.
    let result = unsafe { libc::setpriority(libc::PRIO_DARWIN_THREAD, 0, priority) };
    if result != 0 {
        eprintln!(
            "[turns] set maintenance thread priority: {}",
            io::Error::last_os_error()
        );
    }
    result == 0
}

async fn run(
    service: GitTermAgentService,
    desktop: PathBuf,
    #[cfg(target_os = "macos")] logs: Option<Arc<super::super::agent_logs::AgentLogs>>,
    stopping: CancellationToken,
    mut closed: mpsc::UnboundedReceiver<ClosedChat>,
) {
    let roots = match SnapshotRoots::new(desktop.join("turn-snapshots"), std::env::temp_dir()) {
        Ok(roots) => Some(roots),
        Err(error) => {
            eprintln!("[turns] initialize maintenance: {error}");
            None
        }
    };
    let mut tick = time::interval_at(time::Instant::now() + PERIOD, PERIOD);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let stamp = service
        .health_root
        .as_ref()
        .map(|root| root.join(SWEEP_STAMP));
    if !stopping.is_cancelled()
        && stamp.as_deref().is_some_and(|stamp| {
            match startup_sweep_due(stamp, chrono::Utc::now().timestamp()) {
                Ok(due) => due,
                Err(error) => {
                    eprintln!(
                        "[turns] read snapshot sweep time {}: {error}",
                        stamp.display()
                    );
                    true
                }
            }
        })
    {
        if let Some(roots) = &roots {
            sweep_and_record(&service, &desktop, roots, stamp.as_deref(), &stopping).await;
        }
    }
    loop {
        let mut chats = Vec::new();
        let mut dirs = BTreeSet::new();
        tokio::select! {
            biased;
            () = stopping.cancelled() => return,
            _ = tick.tick() => {}
            Some(chat) = closed.recv() => {
                let Some(roots) = &roots else { continue };
                let mut capture = |chat: ClosedChat| {
                    dirs.insert(chat.checkout);
                    chats.push(chat.id);
                };
                capture(chat);
                while let Ok(chat) = closed.try_recv() {
                    capture(chat);
                }
                chats.sort_unstable();
                chats.dedup();
                let cancel = stopping.clone();
                let control = MaintenanceControl {
                    cancelled: Arc::new(move || cancel.is_cancelled()),
                };
                if let Err(error) = turn_snapshots::maintain_projected_cancellable(
                    roots, dirs, Some(chats), control,
                ).await {
                    if !stopping.is_cancelled() {
                        eprintln!("[turns] close snapshot maintenance: {error}");
                    }
                }
                continue;
            }
        };
        #[cfg(target_os = "macos")]
        archive_old_workers(&service, &stopping).await;
        if stopping.is_cancelled() {
            return;
        }
        #[cfg(target_os = "macos")]
        if let Some(logs) = &logs {
            let logs = logs.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || logs.rotate()).await {
                eprintln!("[agent] rotate launchd logs: {error}");
            }
        }
        if let Some(roots) = &roots {
            sweep_and_record(&service, &desktop, roots, stamp.as_deref(), &stopping).await;
        }
    }
}

#[cfg(target_os = "macos")]
pub(super) async fn archive_workers_at_startup(
    service: &GitTermAgentService,
    stopping: &CancellationToken,
) {
    let retry = async {
        let mut backoff = STARTUP_ARCHIVE_BACKOFF;
        while archive_old_workers(service, stopping).await {
            time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(60));
        }
    };
    tokio::select! {
        biased;
        () = stopping.cancelled() => {}
        result = time::timeout(STARTUP_ARCHIVE_BUDGET, retry) => {
            if result.is_err() {
                eprintln!("[tasks] Startup worker archive retry window expired");
            }
        }
    }
}

/// Returns whether startup should retry this pass.
#[cfg(target_os = "macos")]
async fn archive_old_workers(service: &GitTermAgentService, stopping: &CancellationToken) -> bool {
    use super::super::task_panel::AutomaticArchiveError;

    let Some(owner) = service.task_host() else {
        return false;
    };
    let result = tokio::select! {
        biased;
        () = stopping.cancelled() => return false,
        result = time::timeout(ARCHIVE_WAIT, owner.archive_old_workers()) => result,
    };
    // The owner still publishes an admitted write if this wait expires.
    match result {
        Ok(Ok(_)) => false,
        Ok(Err(error)) => {
            eprintln!("[tasks] Automatically archive stopped workers: {error}");
            matches!(
                error,
                AutomaticArchiveError::CatalogUnavailable(_) | AutomaticArchiveError::Updating
            )
        }
        Err(_) => {
            eprintln!("[tasks] Automatically archive stopped workers: task host did not reply within 60 seconds");
            false
        }
    }
}

fn startup_sweep_due(stamp: &Path, now: i64) -> io::Result<bool> {
    let saved = match fs::read_to_string(stamp) {
        Ok(saved) => saved,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    let last = saved.trim().parse::<i64>().map_err(io::Error::other)?;
    Ok(last > now || last < now - STARTUP_MAX_AGE_SECS)
}

fn record_sweep(stamp: &Path) -> io::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(stamp.parent().expect("agent root"))?;
    writeln!(file, "{}", chrono::Utc::now().timestamp())?;
    file.as_file().sync_all()?;
    file.persist(stamp)?;
    Ok(())
}

async fn sweep_and_record(
    service: &GitTermAgentService,
    desktop: &Path,
    roots: &SnapshotRoots,
    stamp: Option<&Path>,
    stopping: &CancellationToken,
) {
    match sweep(service, desktop, roots, stopping.clone()).await {
        Ok(()) if !stopping.is_cancelled() => {
            if let Some(stamp) = stamp {
                if let Err(error) = record_sweep(stamp) {
                    eprintln!(
                        "[turns] save snapshot sweep time {}: {error}",
                        stamp.display()
                    );
                }
            }
        }
        Err(error) if !stopping.is_cancelled() => {
            eprintln!("[turns] agent maintenance: {error}");
        }
        _ => {}
    }
}

async fn sweep(
    service: &GitTermAgentService,
    desktop: &Path,
    roots: &SnapshotRoots,
    stopping: CancellationToken,
) -> Result<(), String> {
    let snapshot_service = service.clone();
    let dirs = tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "macos")]
        if snapshot_service.catalog.is_none() {
            return Ok(BTreeSet::new());
        }
        let workspaces = match snapshot_service.local_workspaces() {
            Ok(rows) => rows,
            Err(error) if error.code() == tonic::Code::FailedPrecondition => {
                return Ok(BTreeSet::new())
            }
            Err(error) => return Err(error.to_string()),
        };
        Ok(workspaces
            .iter()
            .flat_map(|workspace| {
                workspace
                    .tabs
                    .iter()
                    .map(|tab| PathBuf::from(tab.repo_dir.as_ref().unwrap_or(&tab.dir)))
            })
            .collect())
    })
    .await
    .map_err(|error| format!("load snapshot checkout grants: {error}"))??;
    let facts = service.task_host().map_or_else(
        || gitterm_core::chat_facts::facts_dir(desktop),
        |owner| owner.chat_facts_dir(),
    );
    let control = MaintenanceControl {
        cancelled: Arc::new(move || stopping.is_cancelled()),
    };
    turn_snapshots::maintain_cancellable(roots, facts, dirs, None, control).await
}
