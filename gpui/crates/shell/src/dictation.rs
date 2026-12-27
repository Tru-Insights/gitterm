//! Local-agent dictation and binding the result to its original destination.
use super::*;

#[path = "dictation/overlay.rs"]
mod overlay;
pub(crate) use overlay::Anchor;

pub(crate) fn mount(shell: Entity<Shell>, cx: &mut App) -> gpui::AnyView {
    #[cfg(feature = "stt")]
    return overlay::mount(shell, cx);
    #[cfg(not(feature = "stt"))]
    {
        let _ = cx;
        shell.into()
    }
}

#[cfg(test)]
pub(crate) fn shell_from_root(view: &gpui::AnyView, cx: &App) -> Entity<Shell> {
    #[cfg(feature = "stt")]
    if let Some(shell) = overlay::shell(view, cx) {
        return shell;
    }
    let _ = cx;
    view.clone().downcast::<Shell>().unwrap()
}

#[cfg(feature = "stt")]
#[path = "dictation/capture.rs"]
mod capture;
#[cfg(feature = "stt")]
#[path = "dictation/permission.rs"]
mod permission;
#[cfg(feature = "stt")]
#[path = "dictation/rpc.rs"]
mod rpc;

#[cfg(feature = "stt")]
use enabled::Update;
#[cfg(all(test, feature = "stt"))]
pub(crate) use enabled::tests::idle_probe;
#[cfg(feature = "stt")]
pub(crate) use enabled::{Dictation, Link, Notice};

#[cfg(feature = "stt")]
mod enabled {
    use super::*;
    use gitterm_gpui_chat::ChatView;
    use gpui::StatefulInteractiveElement as _;
    use gpui_component::tooltip::Tooltip;
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };
    use tokio::sync::{mpsc, oneshot, watch};
    use tonic::transport::Channel;

    use permission::{Access, Permission};

    #[derive(Clone)]
    pub(crate) enum Link {
        Unavailable(Notice),
        Connected(Channel),
    }

    impl Default for Link {
        fn default() -> Self {
            Self::Unavailable(Notice::AgentStopped)
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) enum Notice {
        Idle,
        WaitingAccess,
        AwaitingAccept,
        OpeningMic(Option<String>),
        Recording(bool),
        Transcribing(u32),
        WaitingAgent,
        Retry(Box<Notice>),
        Off,
        AgentStopped,
        UpdateAgent,
        UpdateApp,
        Authentication,
        ModelMissing,
        ModelIncompatible,
        InstallModel {
            bytes: u64,
            failed: bool,
        },
        Installing {
            request_id: String,
            percent: u8,
            bytes: u64,
            finishing: bool,
        },
        Busy,
        Preparing,
        Updating,
        Denied,
        NoSignal(String, bool),
        AgentTimeout,
        MicTimeout,
        MicUnavailable,
        Stalled,
        Interrupted,
        ResultTimeout,
        TooShort,
        NothingHeard,
        Recognition,
        InvalidAudio,
        TooLong,
        TerminalWrite,
    }

    impl Notice {
        pub(super) fn is_install(&self) -> bool {
            matches!(self, Self::InstallModel { .. } | Self::Installing { .. })
        }

        fn text(&self) -> (String, String) {
            let (label, detail) = match self {
                Self::Idle => ("○", "Dictate (Ctrl-Space)"),
                Self::WaitingAccess => ("Access…", "Waiting for microphone access"),
                Self::AwaitingAccept => ("Starting…", "Connecting to the agent"),
                Self::OpeningMic(Some(device)) => {
                    return ("Starting…".into(), format!("Opening {device}"));
                }
                Self::OpeningMic(None) => ("Starting…", "Opening microphone"),
                Self::Recording(_) => ("● REC", "Recording · Ctrl-Space to stop"),
                Self::Transcribing(value) => {
                    return (format!("{value}%"), "Transcribing dictation".into());
                }
                Self::WaitingAgent => ("Agent wait", "Recording kept. Waiting for the agent."),
                Self::Retry(reason) => {
                    let (label, _) = reason.text();
                    let label = label.strip_suffix(" · retry").unwrap_or(&label);
                    return (
                        "Retry".into(),
                        format!("{label}. Recording kept. Click to retry."),
                    );
                }
                Self::Off => ("Dictation off", "Dictation off in host settings"),
                Self::AgentStopped => ("Agent stopped", "Agent stopped · Start"),
                Self::UpdateAgent => ("Update agent", "Update the local GitTerm agent to dictate"),
                Self::UpdateApp => (
                    "Update GitTerm",
                    "Update this version of GitTerm to dictate",
                ),
                Self::Authentication => (
                    "Agent access",
                    "This Mac’s agent could not be authenticated",
                ),
                Self::ModelMissing => ("No model", "Speech model missing"),
                Self::ModelIncompatible => ("Model error", "Speech model incompatible"),
                Self::InstallModel { bytes, failed } => {
                    let size = megabytes(*bytes);
                    return if *failed {
                        (
                            "Retry install".into(),
                            format!(
                                "Couldn’t install the speech model. Check your internet connection and free disk space, then retry ({size} MB)."
                            ),
                        )
                    } else {
                        (
                            format!("Install · {size} MB"),
                            format!("Install speech model (English, {size} MB)."),
                        )
                    };
                }
                Self::Installing {
                    percent,
                    bytes,
                    finishing,
                    ..
                } => {
                    if *finishing {
                        return (
                            "Finishing…".into(),
                            "Activating the verified speech model".into(),
                        );
                    }
                    let size = megabytes(*bytes);
                    return if *percent == 100 {
                        (
                            "Checking · Stop".into(),
                            format!(
                                "Checking the downloaded speech model ({size} MB). Click to stop."
                            ),
                        )
                    } else {
                        (
                            format!("{percent}% · Stop"),
                            format!("Downloading the speech model ({size} MB). Click to stop."),
                        )
                    };
                }
                Self::Busy => ("Mic busy", "Dictating elsewhere"),
                Self::Preparing => ("Model setup", "Preparing the speech model"),
                Self::Updating => ("Updating", "The agent is updating"),
                Self::Denied => (
                    "Mic access off",
                    "Microphone access is off for GitTerm · Open settings",
                ),
                Self::NoSignal(device, unknown) => {
                    let access = if *unknown {
                        ", or microphone access is off"
                    } else {
                        ""
                    };
                    return (
                        "No sound".into(),
                        format!(
                            "No sound from {device} · it may be muted, or a virtual device with nothing playing into it{access} · Open Sound settings"
                        ),
                    );
                }
                Self::AgentTimeout => ("Agent timeout", "Agent didn’t answer · retry"),
                Self::MicTimeout => ("Mic timeout", "Microphone didn’t start · retry"),
                Self::MicUnavailable => ("Mic unavailable", "Microphone unavailable"),
                Self::Stalled => ("Stalled · retry", "Dictation stalled · retry"),
                Self::Interrupted => ("Lost · retry", "Dictation interrupted · retry"),
                Self::ResultTimeout => ("Timed out", "Dictation timed out · retry"),
                Self::TooShort => ("Too short", "Recording shorter than 0.25 seconds"),
                Self::NothingHeard => (
                    "Nothing heard",
                    "Nothing heard · check the microphone input",
                ),
                Self::Recognition => ("Try again", "Speech recognition failed · retry"),
                Self::InvalidAudio => (
                    "Audio error",
                    "The agent could not process the audio · retry",
                ),
                Self::TooLong => (
                    "Time limit",
                    gitterm_core::dictation::DURATION_LIMIT_MESSAGE,
                ),
                Self::TerminalWrite => (
                    "Write failed",
                    "Could not write dictation to the originating terminal",
                ),
            };
            (label.into(), detail.into())
        }
    }

    fn megabytes(bytes: u64) -> u64 {
        bytes.div_ceil(1_000_000)
    }

    struct Indicator {
        notice: Notice,
        install_channel: Option<Channel>,
        runtime: Option<tokio::runtime::Handle>,
        install_pending: bool,
        control: Option<rpc::Control>,
        visible: bool,
        #[cfg(test)]
        renders: usize,
    }

    impl Indicator {
        fn install_action(&mut self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
            let (Some(runtime), Some(channel)) =
                (self.runtime.as_ref(), self.install_channel.clone())
            else {
                return;
            };
            if self.install_pending {
                return;
            }
            let cancel = match &self.notice {
                Notice::InstallModel { .. } => None,
                Notice::Installing {
                    request_id,
                    finishing: false,
                    ..
                } => Some(request_id.clone()),
                _ => return,
            };
            let snapshot = self.notice.clone();
            self.install_pending = true;
            let call = runtime.spawn(rpc::install_action(channel, cancel));
            cx.spawn(async move |indicator, cx| {
                let outcome = call.await;
                let _ = indicator.update(cx, |indicator, cx| {
                    if indicator.notice != snapshot {
                        return;
                    }
                    indicator.install_pending = false;
                    if !matches!(outcome, Ok(Ok(()) | Err(tonic::Code::Cancelled)))
                        && let Notice::InstallModel {
                            bytes,
                            failed: false,
                        } = indicator.notice
                    {
                        indicator.notice = Notice::InstallModel {
                            bytes,
                            failed: true,
                        };
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    impl Render for Indicator {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            #[cfg(test)]
            {
                self.renders += 1;
            }
            if !self.visible {
                return div().id("pstrip-mic");
            }
            let colors =
                workspace_bar::Colors::new(gpui_component::Theme::global(cx).mode.is_dark());
            let color = match &self.notice {
                Notice::Recording(true) => colors.red,
                Notice::Recording(false) => colors.peach,
                Notice::Transcribing(_) => colors.yellow,
                Notice::InstallModel { .. } | Notice::Installing { .. } => colors.text,
                _ => colors.overlay0,
            };
            let (label, detail) = self.notice.text();
            let action = match &self.notice {
                Notice::Denied => Some(
                    "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
                ),
                Notice::NoSignal(..) => {
                    Some("x-apple.systempreferences:com.apple.Sound-Settings.extension")
                }
                _ => None,
            };
            let can_install = self.notice.is_install()
                && !matches!(
                    self.notice,
                    Notice::Installing {
                        finishing: true,
                        ..
                    }
                );
            let retry = matches!(self.notice, Notice::Retry(_));
            let can_discard = matches!(
                self.notice,
                Notice::Retry(_) | Notice::WaitingAgent | Notice::Transcribing(_)
            ) && self.control.is_some();
            let update = self.notice == Notice::UpdateAgent;
            let repair = matches!(self.notice, Notice::AgentStopped | Notice::UpdateAgent);
            div()
                .id("pstrip-mic")
                .debug_selector(|| "pstrip-mic".into())
                .flex_none()
                .max_w(px(91.))
                .truncate()
                .text_size(px(11.))
                .text_color(rgb(color))
                .flex()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .id("pstrip-mic-status")
                        .debug_selector(|| "pstrip-mic-status".into())
                        .min_w_0()
                        .truncate()
                        .child(label)
                        .tooltip({
                            let detail = detail.clone();
                            move |window, cx| Tooltip::new(detail.clone()).build(window, cx)
                        })
                        .when(retry, |element| {
                            element
                                .cursor_pointer()
                                .role(gpui::Role::Button)
                                .aria_label(detail.clone())
                                .tab_index(0)
                                .focus_visible(|style| style.underline())
                                .on_click(cx.listener(|this, _, _, _| {
                                    if let Some(control) = &this.control {
                                        control.retry();
                                    }
                                }))
                        }),
                )
                .when(can_discard, |element| {
                    element.child(
                        div()
                            .id("pstrip-mic-discard")
                            .flex_none()
                            .cursor_pointer()
                            .role(gpui::Role::Button)
                            .aria_label("Discard recording")
                            .tab_index(0)
                            .focus_visible(|style| style.underline())
                            .child("×")
                            .tooltip(|window, cx| {
                                Tooltip::new("Discard recording").build(window, cx)
                            })
                            .on_click(cx.listener(|this, _, _, _| {
                                if let Some(control) = &this.control {
                                    control.cancel();
                                }
                            })),
                    )
                })
                .when(can_install, |element| {
                    element
                        .cursor_pointer()
                        .role(gpui::Role::Button)
                        .aria_label(detail.clone())
                        .tab_index(0)
                        .focus_visible(|style| style.underline())
                        .on_click(cx.listener(Self::install_action))
                })
                .when(action.is_some() || repair, |element| {
                    element.cursor_pointer().on_click(move |_, _, cx| {
                        if let Some(url) = action {
                            cx.open_url(url);
                        } else {
                            local_agent::lifecycle::repair_dictation(update, cx);
                        }
                    })
                })
        }
    }

    #[derive(Clone)]
    struct Origin {
        workspace: WorkspaceId,
        pane_id: String,
        pane: gpui::WeakEntity<Pane>,
        view: Destination,
    }

    #[derive(Clone)]
    enum Destination {
        Chat(gpui::WeakEntity<ChatView>),
        Terminal(gpui::WeakEntity<gitterm_terminal::TerminalView>),
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Phase {
        AwaitingAccess,
        AwaitingAccept,
        Opening,
        Recording,
        Transcribing,
        WaitingAgent,
        Retry,
    }

    pub(super) enum Update {
        Accepted(oneshot::Sender<()>),
        Device(String),
        Started,
        Quiet(Option<Notice>),
        Transcribing,
        Progress(u32),
        WaitingAgent,
        Retry(Notice),
        Result(String, oneshot::Sender<Option<String>>),
        Ended(Notice),
    }

    struct Active {
        id: uuid::Uuid,
        origin: Origin,
        phase: Phase,
        _subscriptions: Vec<gpui::Subscription>,
    }

    pub(crate) struct Dictation {
        indicator: Entity<Indicator>,
        position: Anchor,
        enabled: bool,
        availability: rpc::Availability,
        statuses: Option<watch::Receiver<rpc::Availability>>,
        active: Option<Active>,
        permission: Rc<dyn Permission>,
        engine: Arc<dyn capture::Engine>,
        runtime: Option<tokio::runtime::Handle>,
        control: Arc<Mutex<Option<rpc::Control>>>,
        pulse: Option<gpui::Task<()>>,
        prompt: Option<gpui::Task<()>>,
        _status: Option<gpui::Task<()>>,
        _settings: Option<gpui::Task<()>>,
        _settings_worker: Option<AbortOnDrop>,
    }

    impl Dictation {
        pub(crate) fn new(enabled: bool, cx: &mut Context<Shell>) -> Self {
            let live = chat::policy::is_live(cx);
            let host = live
                .then(|| cx.try_global::<local_agent::lifecycle::HealthHub>())
                .flatten();
            let (runtime, link) = host
                .map(|host| host.owner_transport())
                .map_or((None, None), |(runtime, owner)| {
                    (Some(runtime), Some(owner.dictation_link()))
                });
            let initial = (None, Notice::AgentStopped);
            let indicator = cx.new(|_| Indicator {
                notice: if enabled {
                    initial.1.clone()
                } else {
                    Notice::Off
                },
                visible: enabled && live,
                install_channel: None,
                runtime: runtime.clone(),
                install_pending: false,
                control: None,
                #[cfg(test)]
                renders: 0,
            });
            let control = Arc::<Mutex<Option<rpc::Control>>>::default();
            if let Some(barrier) = cx.try_global::<lifetime::Barrier>() {
                let control = control.clone();
                barrier.register("dictation", move || {
                    if let Some(control) = control.lock().unwrap().take() {
                        control.drain();
                    }
                    Ok(())
                });
            }
            let mut dictation = Self {
                indicator,
                position: Anchor::default(),
                enabled,
                availability: initial,
                statuses: None,
                active: None,
                #[cfg(not(test))]
                permission: Rc::new(permission::SystemPermission),
                #[cfg(test)]
                permission: Rc::new(permission::FixturePermission),
                engine: Arc::new(capture::SystemEngine),
                runtime,
                control,
                prompt: None,
                pulse: None,
                _status: None,
                _settings: None,
                _settings_worker: None,
            };
            if let Some(link) = link {
                dictation.watch(link, cx);
            }
            if let Some((runtime, (session, online))) = dictation.runtime.as_ref().zip(
                cx.try_global::<stage4_live::Stage4Live>()
                    .and_then(|stage| Some((stage.agent_session()?, stage.session_online()))),
            ) {
                let (send, changes) = watch::channel(enabled);
                dictation._settings_worker = Some(AbortOnDrop(
                    runtime.spawn(rpc::host_enabled(session, online, send)),
                ));
                dictation.watch_enabled(changes, cx);
            }
            dictation
        }

        pub(super) fn indicator_view(&self) -> gpui::AnyView {
            self.indicator.clone().into()
        }

        pub(super) fn position(&self) -> Anchor {
            self.position.clone()
        }

        fn watch(&mut self, link: watch::Receiver<Link>, cx: &mut Context<Shell>) {
            let (send, mut statuses) = watch::channel(self.availability.clone());
            self.statuses = Some(statuses.clone());
            let worker = self
                .runtime
                .as_ref()
                .expect("agent runtime")
                .spawn(rpc::statuses(link, send));
            self._status = Some(cx.spawn(async move |shell, cx| {
                let _worker = AbortOnDrop(worker);
                while statuses.changed().await.is_ok() {
                    let status = statuses.borrow_and_update().clone();
                    if shell
                        .update(cx, |shell, cx| {
                            shell.dictation.availability = status;
                            shell.dictation.refresh(cx);
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }

        fn watch_enabled(&mut self, mut enabled: watch::Receiver<bool>, cx: &mut Context<Shell>) {
            self._settings = Some(cx.spawn(async move |shell, cx| {
                while enabled.changed().await.is_ok() {
                    let enabled = *enabled.borrow_and_update();
                    if shell
                        .update(cx, |shell, cx| {
                            shell.dictation.enabled = enabled;
                            shell.dictation.refresh(cx);
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }

        fn show(&self, notice: Notice, cx: &mut App) {
            let install_channel = (notice.is_install() && notice == self.availability.1)
                .then(|| self.availability.0.clone())
                .flatten();
            self.indicator.update(cx, |indicator, cx| {
                indicator.install_channel = install_channel;
                indicator.control = self.control.lock().unwrap().clone();
                if !indicator.visible || indicator.notice != notice {
                    indicator.install_pending = false;
                    indicator.notice = notice;
                    indicator.visible = true;
                    cx.notify();
                }
            });
        }

        fn available_notice(&self) -> Notice {
            if self.enabled || matches!(self.availability.1, Notice::Installing { .. }) {
                self.availability.1.clone()
            } else {
                Notice::Off
            }
        }

        fn refresh(&self, cx: &mut App) {
            if self.active.is_none() && chat::policy::is_live(cx) {
                let notice = self.available_notice();
                // Keep the failure explaining the last attempted recording.
                let current = &self.indicator.read(cx).notice;
                if matches!(
                    current,
                    Notice::Idle
                        | Notice::Off
                        | Notice::Busy
                        | Notice::Preparing
                        | Notice::AgentStopped
                        | Notice::UpdateAgent
                        | Notice::UpdateApp
                        | Notice::Authentication
                        | Notice::ModelMissing
                        | Notice::ModelIncompatible
                        | Notice::InstallModel { .. }
                        | Notice::Installing { .. }
                ) {
                    self.show(notice, cx);
                }
            }
        }

        fn end(&mut self, notice: Notice, cx: &mut App) {
            if let Some(control) = self.control.lock().unwrap().take() {
                control.cancel();
            }
            self.active.take();
            self.prompt.take();
            self.pulse.take();
            if notice == Notice::Idle {
                self.refresh(cx);
                self.show(self.available_notice(), cx);
            } else {
                self.show(notice, cx);
            }
        }
    }

    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    impl Drop for Dictation {
        fn drop(&mut self) {
            if let Some(control) = self.control.lock().unwrap().take() {
                control.cancel();
            }
        }
    }

    impl Shell {
        fn dictation_origin(&self, cx: &App) -> Option<Origin> {
            let state = self
                .workspaces
                .iter()
                .find(|state| Some(state.workspace.id) == self.active_workspace(cx))?;
            let pane_id = session_pane_id(state.active_session?);
            let pane = state.panes.get(&pane_id)?;
            let view = match &pane.read(cx).content {
                pane::PaneContent::Chat(view) => Destination::Chat(view.downgrade()),
                pane::PaneContent::PreviewChat(chat) => {
                    Destination::Chat(chat.read(cx).dictation_view().downgrade())
                }
                pane::PaneContent::Terminal(view) => Destination::Terminal(view.downgrade()),
                _ => return None,
            };
            Some(Origin {
                workspace: state.workspace.id,
                pane_id,
                pane: pane.downgrade(),
                view,
            })
        }

        pub(crate) fn toggle_dictation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
            if !chat::policy::is_live(cx) {
                self.preview_unavailable("Dictation", cx);
                return;
            }
            if let Some(active) = &self.dictation.active {
                match active.phase {
                    Phase::AwaitingAccess | Phase::AwaitingAccept | Phase::Opening => {
                        self.dictation.end(Notice::Idle, cx)
                    }
                    Phase::Recording => {
                        if let Some(control) = self.dictation.control.lock().unwrap().as_ref() {
                            control.command.send_replace(rpc::Command::Finish);
                        }
                    }
                    Phase::Retry => {
                        if let Some(control) = self.dictation.control.lock().unwrap().as_ref() {
                            control.retry();
                        }
                    }
                    Phase::Transcribing | Phase::WaitingAgent => (),
                }
                return;
            }
            if !self.dictation.enabled || self.dictation.availability.1 != Notice::Idle {
                self.dictation.show(self.dictation.available_notice(), cx);
                return;
            }
            let Some(origin) = self.dictation_origin(cx) else {
                return;
            };
            let id = uuid::Uuid::new_v4();
            let pane = origin.pane.upgrade().unwrap();
            let pane_release = cx.observe_release(&pane, move |shell, _, cx| {
                shell.dictation_origin_gone(id, cx)
            });
            let replaced = cx.subscribe(
                &pane,
                move |shell, _, _: &pane::DictationDestinationChanged, cx| {
                    shell.dictation_origin_gone(id, cx);
                },
            );
            let view_release = match &origin.view {
                Destination::Chat(view) => cx
                    .observe_release(&view.upgrade().unwrap(), move |shell, _, cx| {
                        shell.dictation_origin_gone(id, cx)
                    }),
                Destination::Terminal(view) => cx
                    .observe_release(&view.upgrade().unwrap(), move |shell, _, cx| {
                        shell.dictation_origin_gone(id, cx)
                    }),
            };
            let access = self.dictation.permission.status();
            if matches!(access, Access::Denied | Access::Restricted) {
                self.dictation.show(Notice::Denied, cx);
                return;
            }
            self.dictation.active = Some(Active {
                id,
                origin,
                phase: Phase::AwaitingAccess,
                _subscriptions: vec![pane_release, replaced, view_release],
            });
            match access {
                Access::Undetermined => {
                    self.dictation.show(Notice::WaitingAccess, cx);
                    let reply = self.dictation.permission.request();
                    self.dictation.prompt = Some(cx.spawn_in(window, async move |shell, cx| {
                        let granted = reply.await.unwrap_or(false);
                        _ = shell.update_in(cx, |shell, window, cx| {
                            if shell
                                .dictation
                                .active
                                .as_ref()
                                .is_some_and(|active| active.id == id)
                            {
                                if granted {
                                    shell.open_dictation(id, false, window, cx);
                                } else {
                                    shell.dictation.end(Notice::Denied, cx);
                                }
                            }
                        });
                    }));
                }
                Access::Authorized | Access::Unknown => {
                    self.open_dictation(id, access == Access::Unknown, window, cx)
                }
                Access::Denied | Access::Restricted => unreachable!(),
            }
        }

        fn dictation_origin_gone(&mut self, id: uuid::Uuid, cx: &mut App) {
            if self
                .dictation
                .active
                .as_ref()
                .is_some_and(|active| active.id == id)
            {
                self.dictation.end(Notice::Idle, cx);
            }
        }

        fn open_dictation(
            &mut self,
            id: uuid::Uuid,
            access_unknown: bool,
            window: &mut Window,
            cx: &mut Context<Self>,
        ) {
            let active = self.dictation.active.as_ref().unwrap();
            if self.dictation_target(&active.origin, cx).is_none() {
                self.dictation.end(Notice::Idle, cx);
                return;
            }
            let dictation = &mut self.dictation;
            let Some(channel) = dictation
                .availability
                .0
                .clone()
                .filter(|_| dictation.enabled && dictation.availability.1 == Notice::Idle)
            else {
                dictation.end(Notice::Idle, cx);
                return;
            };
            let Some(runtime) = dictation.runtime.clone() else {
                dictation.end(Notice::AgentStopped, cx);
                return;
            };
            dictation.active.as_mut().unwrap().phase = Phase::AwaitingAccept;
            let control = rpc::Control::new();
            *dictation.control.lock().unwrap() = Some(control.clone());
            dictation.show(Notice::AwaitingAccept, cx);
            let (updates, mut receive) = mpsc::unbounded_channel();
            let session = rpc::Session {
                control,
                updates,
                statuses: dictation
                    .statuses
                    .as_ref()
                    .expect("agent status watch")
                    .clone(),
            };
            runtime.spawn(session.run(
                channel,
                id.to_string(),
                dictation.engine.clone(),
                access_unknown,
            ));
            cx.spawn_in(window, async move |shell, cx| {
                while let Some(update) = receive.recv().await {
                    let keep = shell
                        .update_in(cx, |shell, window, cx| {
                            shell.dictation_update(id, update, window, cx)
                        })
                        .unwrap_or(false);
                    if !keep {
                        break;
                    }
                }
            })
            .detach();
        }

        fn dictation_update(
            &mut self,
            id: uuid::Uuid,
            update: Update,
            window: &mut Window,
            cx: &mut Context<Self>,
        ) -> bool {
            let Some(active) = self
                .dictation
                .active
                .as_ref()
                .filter(|active| active.id == id)
            else {
                return false;
            };
            if self.dictation_target(&active.origin, cx).is_none() {
                self.dictation.end(Notice::Idle, cx);
                return false;
            }
            let dictation = &mut self.dictation;
            match update {
                Update::Accepted(validated) => {
                    dictation.active.as_mut().unwrap().phase = Phase::Opening;
                    dictation.show(Notice::OpeningMic(None), cx);
                    let _ = validated.send(());
                }
                Update::Device(name) => dictation.show(Notice::OpeningMic(Some(name)), cx),
                Update::Started => {
                    dictation.active.as_mut().unwrap().phase = Phase::Recording;
                    dictation.show(Notice::Recording(false), cx);
                    dictation.pulse = Some(pulse(
                        dictation.indicator.downgrade(),
                        dictation.position(),
                        cx,
                    ));
                }
                Update::Quiet(notice) => {
                    dictation.show(notice.unwrap_or(Notice::Recording(false)), cx);
                }
                Update::Transcribing => {
                    dictation.active.as_mut().unwrap().phase = Phase::Transcribing;
                    dictation.pulse.take();
                    dictation.show(Notice::Transcribing(0), cx);
                }
                Update::Progress(percent) => {
                    if matches!(dictation.indicator.read(cx).notice, Notice::Transcribing(previous) if percent > previous)
                    {
                        dictation.show(Notice::Transcribing(percent), cx);
                    }
                }
                Update::WaitingAgent => {
                    dictation.active.as_mut().unwrap().phase = Phase::WaitingAgent;
                    dictation.show(Notice::WaitingAgent, cx);
                }
                Update::Retry(notice) => {
                    dictation.active.as_mut().unwrap().phase = Phase::Retry;
                    dictation.show(Notice::Retry(Box::new(notice)), cx);
                }
                Update::Result(text, delivered) => {
                    let origin = dictation.active.as_ref().unwrap().origin.clone();
                    if self.insert_dictation(origin, &text, window, cx) {
                        let _ = delivered.send(None);
                        self.dictation.end(Notice::Idle, cx);
                        return false;
                    }
                    let _ = delivered.send(Some(text));
                }
                Update::Ended(notice) => {
                    dictation.end(notice, cx);
                    return false;
                }
            }
            true
        }

        fn insert_dictation(
            &mut self,
            origin: Origin,
            text: &str,
            window: &mut Window,
            cx: &mut Context<Self>,
        ) -> bool {
            if text.is_empty() {
                return true;
            }
            match self.dictation_target(&origin, cx) {
                Some(Destination::Chat(view)) => {
                    if let Some(view) = view.upgrade() {
                        let focus = self
                            .active_chat_pane(cx)
                            .is_some_and(|pane| pane.entity_id() == origin.pane.entity_id());
                        view.update(cx, |view, cx| {
                            view.insert_dictation(text, focus, window, cx)
                        });
                    }
                    true
                }
                Some(Destination::Terminal(view)) => {
                    !self.pty_blocked(cx)
                        && view.upgrade().is_some_and(|view| {
                            view.read(cx).write_input_bytes(
                                gitterm_core::dictation::terminal_transcript_bytes(text),
                            )
                        })
                }
                None => true,
            }
        }

        fn dictation_target(&self, origin: &Origin, cx: &App) -> Option<Destination> {
            let pane = self
                .workspaces
                .iter()
                .find(|state| state.workspace.id == origin.workspace)?
                .panes
                .get(&origin.pane_id)?;
            if pane.entity_id() != origin.pane.entity_id() {
                return None;
            }
            let matches = match (&origin.view, &pane.read(cx).content) {
                (Destination::Chat(view), pane::PaneContent::Chat(current)) => {
                    view.entity_id() == current.entity_id()
                }
                (Destination::Chat(view), pane::PaneContent::PreviewChat(current)) => {
                    view.entity_id() == current.read(cx).dictation_view().entity_id()
                }
                (Destination::Terminal(view), pane::PaneContent::Terminal(current)) => {
                    view.entity_id() == current.entity_id()
                }
                _ => false,
            };
            matches.then(|| origin.view.clone())
        }

        pub(crate) fn dictation_enabled(&self, cx: &App) -> bool {
            self.dictation.enabled || chat::policy::is_live(cx)
        }

        pub(crate) fn dictation_indicator(&self, cx: &App) -> Option<Anchor> {
            chat::policy::is_live(cx).then(|| self.dictation.position())
        }
    }

    fn pulse(
        indicator: gpui::WeakEntity<Indicator>,
        position: Anchor,
        cx: &mut Context<Shell>,
    ) -> gpui::Task<()> {
        cx.spawn(async move |_, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                if !position.visible() {
                    continue;
                }
                if indicator
                    .update(cx, |indicator, cx| {
                        if let Notice::Recording(bright) = &mut indicator.notice {
                            *bright = !*bright;
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
    }

    #[cfg(test)]
    pub(crate) mod tests {
        include!("dictation/tests.rs");
    }
}

#[cfg(not(feature = "stt"))]
impl Shell {
    pub(crate) fn toggle_dictation(&mut self, _: &mut Window, _: &mut Context<Self>) {}
    pub(crate) fn dictation_enabled(&self, _: &App) -> bool {
        false
    }
    pub(crate) fn dictation_indicator(&self, _: &App) -> Option<Anchor> {
        None
    }
}
