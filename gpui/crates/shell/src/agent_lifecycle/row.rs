use std::path::{Path, PathBuf};

use gitterm_core::remote::protocol::v6 as pb;

use super::{Mode, connection::Command};
use crate::os_activation::{Installation, Job};

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Action {
    Copy(&'static str, String),
    Log(&'static str, String),
    Run(&'static str, Command),
}

impl Action {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::Copy(label, _) | Self::Log(label, _) | Self::Run(label, _) => label,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Row {
    pub(super) message: String,
    pub(super) detail: Option<String>,
    pub(super) actions: Vec<Action>,
    kind: Kind,
    pub(super) content_actions: ContentActions,
    pub(super) update_offer: UpdateOffer,
    pub(super) other_gpui: Option<i32>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct UpdateOffer {
    pub(super) activity: Option<pb::AgentActivity>,
    pub(super) checks_activity: bool,
}

impl UpdateOffer {
    pub(super) fn covers(self, current: Self) -> bool {
        self.checks_activity == current.checks_activity
            && match (self.activity, current.activity) {
                (Some(shown), Some(current)) => {
                    gitterm_core::remote::lifecycle::activity_within_confirmation(&current, &shown)
                }
                (shown, current) => shown == current,
            }
    }

    pub(super) fn requires_confirmation(self) -> bool {
        self.activity != Some(pb::AgentActivity::default())
    }

    pub(super) fn question(self) -> String {
        let Some(activity) = self.activity else {
            return "The agent hasn’t reported its open work. Updating now may close open terminals and stop workers and other running work.".into();
        };
        if activity == pb::AgentActivity::default() {
            return "The agent is now idle.".into();
        }
        let mut message = String::new();
        if activity.terminals > 0 {
            let terminals = count(activity.terminals, "terminal", "terminals");
            message = format!("Updating now will close {terminals}");
            if activity.workers > 0 {
                let workers = count(activity.workers, "worker", "workers");
                message.push_str(&format!(", including {workers}"));
            }
            message.push('.');
        }
        let other = pb::AgentActivity {
            terminals: 0,
            workers: if activity.terminals == 0 {
                activity.workers
            } else {
                0
            },
            ..activity
        };
        if other != pb::AgentActivity::default() {
            let work = activity_text(&other);
            if message.is_empty() {
                message = format!("Updating now will stop {work}.");
            } else {
                message.push_str(&format!(" It will also stop {work}."));
            }
        }
        message
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ContentActions {
    #[default]
    Unavailable,
    UpdateAgent,
    Available(u64),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Kind {
    #[default]
    Status,
    Connecting,
    Ready(String),
    Pending {
        version: String,
        other_blockers: Vec<String>,
    },
}

pub(super) const APP_OLDER: &str = "This GitTerm is older than its agent. Update GitTerm.";

impl Row {
    pub(super) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            detail: None,
            actions: Vec::new(),
            kind: Kind::Status,
            content_actions: ContentActions::Unavailable,
            update_offer: UpdateOffer::default(),
            other_gpui: None,
        }
    }

    pub(super) fn action_reason(&self) -> Option<&str> {
        match self.content_actions {
            ContentActions::Unavailable => Some(&self.message),
            ContentActions::UpdateAgent => Some(gitterm_core::remote::content::UPDATE_AGENT),
            ContentActions::Available(_) => None,
        }
    }

    pub(super) fn connecting() -> Self {
        Self {
            kind: Kind::Connecting,
            ..Self::new("Connecting to this Mac's agent…")
        }
    }

    pub(super) fn same_display(&self, other: &Self) -> bool {
        self.message == other.message
            && self.detail == other.detail
            && self.actions == other.actions
    }

    pub(super) fn only_counters_changed(&self, other: &Self) -> bool {
        matches!(self.kind, Kind::Ready(_) | Kind::Pending { .. })
            && self.kind == other.kind
            && self.detail == other.detail
            && self.actions == other.actions
    }

    pub(super) fn banner(&self) -> Option<Self> {
        let mut row = match &self.kind {
            Kind::Connecting | Kind::Ready(_) => return None,
            Kind::Pending { version, .. } => Self {
                message: format!("Update to {version} is waiting for open work to finish."),
                ..self.clone()
            },
            Kind::Status => self.clone(),
        };
        row.kind = Kind::Status;
        row.update_offer = UpdateOffer::default();
        Some(row)
    }

    pub(super) fn update_offer(&self, id: &str) -> Option<UpdateOffer> {
        self.actions.iter().any(|action| {
            matches!(action, Action::Run(_, Command::UpdateNow(request)) if request == id)
        }).then_some(self.update_offer)
    }

    pub(super) fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    fn with(mut self, action: impl Into<Option<Action>>) -> Self {
        self.actions.extend(action.into());
        self
    }
}

pub(super) struct Environment {
    pub(super) root: PathBuf,
    pub(super) installation: Option<Installation>,
    pub(super) app: Option<PathBuf>,
    pub(super) build: Option<&'static str>,
}

impl Environment {
    pub(super) fn mutable(&self, mode: Mode) -> bool {
        mode != Mode::Preview && self.installation.is_some()
    }

    fn install_command(&self, mode: Mode) -> Option<String> {
        let app = self.app.as_ref().filter(|_| self.mutable(mode))?;
        let binary = app.join("Contents/MacOS/gitterm-v6-agent");
        Some(format!(
            "{} update --package {}",
            quote(&binary)?,
            quote(app)?
        ))
    }

    fn copy_install(&self, mode: Mode) -> Option<Action> {
        Some(Action::Copy(
            "Copy install command",
            self.install_command(mode)?,
        ))
    }

    fn rollback(&self, mode: Mode) -> Option<Action> {
        let app = self.app.as_ref().filter(|_| self.mutable(mode))?;
        let binary = app.join("Contents/MacOS/gitterm-v6-agent");
        Some(Action::Copy(
            "Copy rollback command",
            format!("{} rollback-installed", quote(&binary)?),
        ))
    }

    fn log(&self, label: &'static str, file: &str) -> Option<Action> {
        let url = url::Url::from_file_path(self.root.join(file)).ok()?;
        Some(Action::Log(label, url.into()))
    }

    fn agent_log(&self) -> Option<Action> {
        self.log("Show agent log", "agent.stderr.log")
    }

    fn guard_log(&self) -> Option<Action> {
        self.log("Show update guard log", "agent-update-guard.log")
    }

    pub(super) fn stopped(&self, mode: Mode, job: Job) -> Row {
        match job {
            Job::Unloaded | Job::Stopped => Row::new("The agent isn't running.").with(
                self.mutable(mode)
                    .then_some(Action::Run("Start agent", Command::Start)),
            ),
            Job::CrashLoop(exit) => Row::new("The agent keeps failing to start (update failed).")
                .detail(format!("Last exit code {exit}."))
                .with(self.agent_log())
                .with(self.rollback(mode)),
            Job::Running => Row::new("Waiting for this Mac's agent to answer."),
        }
    }

    pub(super) fn plist_failed(&self, mode: Mode, reason: impl Into<String>) -> Row {
        Row::new(reason)
            .with(self.agent_log())
            .with(self.copy_install(mode))
    }

    pub(super) fn preview_down(&self) -> Row {
        Row::new("Preview needs the GitTerm agent. Start it from GitTerm.").with(self.agent_log())
    }

    pub(super) fn not_installed(&self, mode: Mode) -> Row {
        Row::new("The GitTerm agent isn't installed on this Mac. Paste this command in Terminal.")
            .with(self.copy_install(mode))
    }

    pub(super) fn authentication(&self, mode: Mode) -> Row {
        if mode == Mode::Preview {
            return self.preview_down();
        }
        Row::new("This Mac's agent token doesn't match. Run the installer to repair it.")
            .with(self.copy_install(mode))
    }

    pub(super) fn older(&self, mode: Mode) -> Row {
        Row::new("The agent update is waiting for open work to finish. Run the installer again when you are ready.")
            .with(self.copy_install(mode))
            .with(self.install_command(mode).map(|command|
                Action::Copy("Copy command that ends open terminals", format!("{command} --restart-agent"))
            ))
    }

    pub(super) fn failed_package(&self, version: &str, detail: &str) -> Row {
        Row::new(format!("Update to {version} failed earlier"))
            .detail(detail)
            .with(self.agent_log())
    }

    pub(super) fn update_error(&self, mode: Mode, error: &pb::AgentUpdateError) -> Option<Row> {
        let message = match error.code.as_str() {
            "guard_unavailable" => {
                "The update guard could not run. The agent update did not start."
            }
            "guard_unavailable_at_startup" => {
                "The update guard is unavailable. Re-enable it in Login Items to recover the agent."
            }
            "restore_failed" => {
                "The previous agent could not be restored. Run the installer to repair it."
            }
            _ => return None,
        };
        Some(
            Row::new(message)
                .detail(error.detail.clone())
                .with(self.guard_log())
                .with(self.copy_install(mode)),
        )
    }

    pub(super) fn installing(state: pb::LifecycleState) -> Option<Row> {
        use pb::LifecycleState::*;
        Some(Row::new(match state {
            Activating => "Installing the agent update…",
            Starting => "Starting the updated agent…",
            Restoring => "Restoring the previous agent…",
            _ => return None,
        }))
    }

    pub(super) fn health(&self, mode: Mode, health: &pb::AgentHealth) -> Row {
        use pb::LifecycleState::*;
        if let Some(row) = health
            .last_error
            .as_ref()
            .and_then(|error| self.update_error(mode, error))
        {
            return row;
        }
        if let Some(row) = Self::installing(health.state()) {
            return row;
        }
        let mut row = match (health.state(), health.pending_update.as_ref()) {
            (UpdatePending, Some(update)) => {
                let blocked = if update.blocked_by.is_empty() {
                    "work to finish".into()
                } else {
                    blocked_by(update, health.activity.as_ref())
                };
                let row = Row {
                    kind: Kind::Pending {
                        version: update.to_version.clone(),
                        other_blockers: other_blockers(update, health.activity.as_ref()),
                    },
                    ..Row::new(format!(
                        "Update to {} waits for {blocked}.",
                        update.to_version
                    ))
                };
                if self.mutable(mode) {
                    row.with(Action::Run(
                        "Update now",
                        Command::UpdateNow(update.request_id.clone()),
                    ))
                    .with(Action::Run(
                        "Cancel",
                        Command::Cancel(update.request_id.clone()),
                    ))
                } else {
                    row
                }
            }
            (Draining, pending) => Row::new("Preparing to restart the agent…").with(
                pending.filter(|_| self.mutable(mode)).map(|update| {
                    Action::Run("Cancel", Command::Cancel(update.request_id.clone()))
                }),
            ),
            _ => {
                let activity = health.activity.unwrap_or_default();
                let mut row = Row {
                    kind: Kind::Ready(health.agent_version.clone()),
                    ..Row::new(format!(
                        "GitTerm agent · version {} · {}",
                        health.agent_version,
                        activity_text(&activity)
                    ))
                };
                if let Some(update) = health
                    .last_update
                    .as_ref()
                    .filter(|update| update.state == "done")
                {
                    row = row.detail(format!("Update to {} completed.", update.to_version));
                }
                row
            }
        };
        if let Some(error) = &health.last_error
            && error.code == gitterm_core::remote::lifecycle::UPDATE_ACTIVITY_CHANGED
        {
            row = row.detail(&error.detail);
        }
        if health.state() == Ready
            && let Some(status) = &health.remote_access
        {
            let message = match status.state() {
                pb::RemoteAccessState::WaitingForAddress => Some(format!(
                    "Remote access is waiting for this Mac's network address ({}).",
                    status.address
                )),
                pb::RemoteAccessState::BindFailed => Some(format!(
                    "Remote access could not bind {}: {}",
                    status.address, status.os_error
                )),
                _ => None,
            };
            if let Some(message) = message {
                row.detail = Some(match row.detail.take() {
                    Some(detail) => format!("{detail}\n{message}"),
                    None => message,
                });
            }
        }
        row
    }
}

fn quote(path: &Path) -> Option<String> {
    let mut quoted = String::from("\"");
    for ch in path.to_str()?.chars() {
        if ch == '!' {
            // Interactive history expansion still applies inside double quotes.
            quoted.push_str("\"\\!\"");
            continue;
        }
        if matches!(ch, '\\' | '"' | '$' | '`') {
            quoted.push('\\');
        }
        quoted.push(ch);
    }
    quoted.push('"');
    Some(quoted)
}

fn count(count: u64, singular: &str, plural: &str) -> String {
    format!("{count} {}", if count == 1 { singular } else { plural })
}

fn counts(activity: &pb::AgentActivity) -> [(u64, &'static str, &'static str, &'static str); 7] {
    [
        (activity.workers, "worker", "workers", "workers"),
        (activity.chats_busy, "busy chat", "busy chats", "chats_busy"),
        (
            activity.chats_awaiting_input,
            "chat awaiting input",
            "chats awaiting input",
            "chats_awaiting_input",
        ),
        (activity.runs, "run", "runs", "runs"),
        (
            activity.delegations_open,
            "open delegation",
            "open delegations",
            "delegations_open",
        ),
        (activity.terminals, "terminal", "terminals", "terminals"),
        (
            activity.preview_agents,
            "Preview agent",
            "Preview agents",
            "preview_agents",
        ),
    ]
}

fn activity_text(activity: &pb::AgentActivity) -> String {
    let activity = counts(activity)
        .into_iter()
        .filter(|(n, ..)| *n != 0)
        .map(|(n, singular, plural, _)| count(n, singular, plural))
        .collect::<Vec<_>>();
    if activity.is_empty() {
        "idle".into()
    } else {
        activity.join(", ")
    }
}

fn blocked_by(update: &pb::AgentUpdateReceipt, activity: Option<&pb::AgentActivity>) -> String {
    let Some(activity) = activity else {
        return update.blocked_by.join(" and ");
    };
    let mut blocked = Vec::new();
    for (n, singular, plural, key) in counts(activity) {
        if n != 0 && update.blocked_by.iter().any(|reason| reason == key) {
            blocked.push(count(n, singular, plural));
        }
    }
    blocked.extend(other_blockers(update, Some(activity)));
    if blocked.is_empty() {
        "work to finish".into()
    } else {
        blocked.join(" and ")
    }
}

fn other_blockers(
    update: &pb::AgentUpdateReceipt,
    activity: Option<&pb::AgentActivity>,
) -> Vec<String> {
    update
        .blocked_by
        .iter()
        .filter(|reason| {
            activity.is_none_or(|activity| {
                !counts(activity).iter().any(|(_, _, _, key)| *reason == key)
            })
        })
        .map(|reason| reason.replace('_', " "))
        .collect()
}
