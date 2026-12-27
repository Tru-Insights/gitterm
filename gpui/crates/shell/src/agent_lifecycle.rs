//! The local agent's lifecycle state and the Settings and startup views of it.
use std::{sync::Arc, time::Duration};

use gpui::{
    App, AppContext as _, BorrowAppContext as _, Context, Entity, Global, IntoElement as _,
    ParentElement as _, Render, Styled as _, WeakEntity, Window, div, px, rgb,
};
use gpui_component::{Sizable as _, button::Button};
use tokio::sync::{OnceCell, mpsc, watch};

#[path = "agent_lifecycle/connection.rs"]
mod connection;
#[path = "agent_lifecycle/row.rs"]
mod row;
#[cfg(test)]
#[path = "agent_lifecycle/tests.rs"]
mod tests;
pub(crate) use connection::OwnerTransport;
#[cfg(test)]
pub(crate) use connection::audit_update;
#[cfg(test)]
pub(crate) async fn agent_without_folder_facts(
    root: &std::path::Path,
) -> impl Future<Output = ()> + use<> {
    let fixture = connection::agent_without_folder_facts(root).await;
    async move { fixture.stop().await }
}
use row::{Action, Row};

/// Bridge for synchronous unary RPC callers that already run in a background job.
pub(crate) fn run_background_rpc<T>(
    future: impl std::future::Future<Output = T>,
) -> Result<T, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map(|runtime| runtime.block_on(future))
        .map_err(|error| format!("Start agent request runtime: {error}"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Startup,
    Live,
    Safe,
    Preview,
}

/// Readiness for content actions, independent of the health row's activity counters.
#[derive(Clone)]
pub(crate) struct ActionAvailability {
    pub(crate) reason: Option<Arc<str>>,
    pub(crate) generation: u64,
}

impl ActionAvailability {
    pub(crate) fn new(reason: Option<&str>) -> Self {
        static NEXT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self {
            reason: reason.map(Arc::from),
            generation: NEXT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        }
    }

    pub(crate) fn publish(tx: &watch::Sender<Self>, reason: Option<&str>) {
        tx.send_if_modified(|previous| {
            if previous.reason.as_deref() == reason {
                return false;
            }
            *previous = Self::new(reason);
            true
        });
    }
}

pub(crate) fn action_watch(
    cx: &mut App,
) -> Option<(Entity<AgentHealth>, watch::Receiver<ActionAvailability>)> {
    cx.try_global::<HealthHub>()?;
    let health = cx.update_global::<HealthHub, _>(HealthHub::health);
    let states = health.read(cx).availability.subscribe();
    Some((health, states))
}

pub(crate) fn action_reason(cx: &App) -> Option<Arc<str>> {
    action_availability(cx)?.reason
}

pub(crate) fn action_availability(cx: &App) -> Option<ActionAvailability> {
    let health = cx.try_global::<HealthHub>()?.shared.as_ref()?.upgrade()?;
    Some(health.read(cx).availability.borrow().clone())
}

pub(crate) struct HealthHub {
    runtime: tokio::runtime::Handle,
    mode: Mode,
    package: Arc<OnceCell<Option<connection::Bundle>>>,
    owner: Arc<OwnerTransport>,
    preview: crate::preview_launch::Launcher,
    shared: Option<WeakEntity<AgentHealth>>,
    // Live needs its subscription with Settings closed, including Safe Mode.
    live: Option<Entity<AgentHealth>>,
}
impl Global for HealthHub {}

impl HealthHub {
    pub(crate) fn new(runtime: tokio::runtime::Handle) -> Self {
        let owner = Arc::default();
        Self {
            runtime: runtime.clone(),
            mode: Mode::Startup,
            package: Arc::default(),
            preview: crate::preview_launch::Launcher::new(Arc::clone(&owner), Some(runtime)),
            owner,
            shared: None,
            live: None,
        }
    }

    pub(crate) fn owner_transport(&self) -> (tokio::runtime::Handle, Arc<OwnerTransport>) {
        (self.runtime.clone(), self.owner.clone())
    }

    pub(crate) fn preview_launcher(&self) -> crate::preview_launch::Launcher {
        self.preview.clone()
    }

    #[cfg(test)]
    pub(crate) fn fixture(runtime: tokio::runtime::Handle, root: std::path::PathBuf) -> Self {
        let owner = Arc::new(OwnerTransport::fixture(root));
        Self {
            preview: crate::preview_launch::Launcher::new(owner.clone(), Some(runtime.clone())),
            owner,
            mode: Mode::Preview,
            ..Self::new(runtime)
        }
    }

    #[cfg(test)]
    pub(crate) fn with_preview_package(mut self, package: std::path::PathBuf) -> Self {
        self.preview = self.preview.with_fixture_package(package);
        self
    }

    pub(crate) fn mount(mode: Mode, cx: &mut App) {
        if cx.try_global::<Self>().is_none() {
            return;
        }
        cx.update_global::<Self, _>(|hub, cx| {
            hub.mode = mode;
            if let Some(health) = hub.shared.as_ref().and_then(WeakEntity::upgrade) {
                health.read(cx).mode.send_replace(mode);
            }
            hub.live = matches!(mode, Mode::Live | Mode::Safe).then(|| hub.health(cx));
        });
    }

    fn health(&mut self, cx: &mut App) -> Entity<AgentHealth> {
        if let Some(health) = self.shared.as_ref().and_then(WeakEntity::upgrade) {
            return health;
        }
        let health = cx.new(|cx| {
            AgentHealth::new(
                self.runtime.clone(),
                self.mode,
                self.package.clone(),
                self.owner.clone(),
                cx,
            )
        });
        self.shared = Some(health.downgrade());
        health
    }
}

pub(crate) struct AgentHealth {
    row: Row,
    availability: watch::Sender<ActionAvailability>,
    mode: watch::Sender<Mode>,
    commands: mpsc::Sender<connection::Command>,
    worker: tokio::task::JoinHandle<()>,
    _updates: gpui::Task<()>,
}

impl AgentHealth {
    fn new(
        runtime: tokio::runtime::Handle,
        mode: Mode,
        package: Arc<OnceCell<Option<connection::Bundle>>>,
        owner: Arc<OwnerTransport>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (mode, modes) = watch::channel(mode);
        let (commands, requests) = mpsc::channel(1);
        let row = Row::connecting();
        let availability = watch::channel(ActionAvailability::new(row.action_reason())).0;
        let (publish, mut rows) = watch::channel(row.clone());
        let worker = runtime.spawn(connection::run(package, owner, modes, requests, publish));
        let updates = cx.spawn(async move |entity, cx| {
            while rows.changed().await.is_ok() {
                let row = rows.borrow_and_update().clone();
                if entity
                    .update(cx, |entity, cx| {
                        if entity.row != row {
                            if entity.row.content_actions != row.content_actions
                                || entity.row.action_reason() != row.action_reason()
                            {
                                entity
                                    .availability
                                    .send_replace(ActionAvailability::new(row.action_reason()));
                            }
                            entity.row = row;
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        Self {
            row,
            availability,
            mode,
            commands,
            worker,
            _updates: updates,
        }
    }
}

impl Drop for AgentHealth {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

pub(crate) struct HealthPanel {
    health: Entity<AgentHealth>,
    commands: mpsc::Sender<connection::Command>,
    displayed: Row,
    counter_timer: Option<gpui::Task<()>>,
    _subscription: gpui::Subscription,
    preview: Option<crate::preview_launch::Status>,
    _preview_updates: Option<gpui::Task<()>>,
}

pub(crate) fn health_panel(cx: &mut App, settings: bool) -> Option<Entity<HealthPanel>> {
    cx.try_global::<HealthHub>()?;
    let health = cx.update_global::<HealthHub, _>(HealthHub::health);
    Some(cx.new(|cx: &mut Context<HealthPanel>| {
        let displayed = health.read(cx).row.clone();
        let commands = health.read(cx).commands.clone();
        let subscription = cx.observe(&health, move |panel, _, cx| {
            panel.health_changed(settings, cx);
        });
        let preview = cx.global::<HealthHub>();
        let mut status = (preview.mode == Mode::Preview).then(|| preview.preview.subscribe());
        let preview = status.as_mut().map(|status| *status.borrow_and_update());
        let preview_updates = status.map(|mut status| {
            cx.spawn(async move |panel, cx| {
                while status.changed().await.is_ok() {
                    let next = *status.borrow_and_update();
                    if panel
                        .update(cx, |panel, cx| {
                            if panel
                                .preview
                                .is_none_or(|current| current.message() != next.message())
                            {
                                panel.preview = Some(next);
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
        });
        HealthPanel {
            health,
            commands,
            displayed,
            counter_timer: None,
            _subscription: subscription,
            preview,
            _preview_updates: preview_updates,
        }
    }))
}

impl HealthPanel {
    fn health_changed(&mut self, settings: bool, cx: &mut Context<Self>) {
        let row = &self.health.read(cx).row;
        if self.displayed.same_display(row) {
            self.displayed = row.clone();
            self.counter_timer.take();
            return;
        }
        if settings && self.displayed.only_counters_changed(row) {
            if self.counter_timer.is_none() {
                let timer = cx.background_executor().timer(Duration::from_secs(1));
                self.counter_timer = Some(cx.spawn(async move |panel, cx| {
                    timer.await;
                    _ = panel.update(cx, |panel, cx| panel.health_changed(false, cx));
                }));
            }
            return;
        }
        self.displayed = row.clone();
        self.counter_timer.take();
        cx.notify();
    }
}

pub(crate) struct Banner {
    row: Option<Row>,
    commands: mpsc::Sender<connection::Command>,
    _subscription: gpui::Subscription,
}

impl Banner {
    pub(crate) fn mount(cx: &mut App) -> Option<Entity<Self>> {
        let health = cx.try_global::<HealthHub>()?.live.clone()?;
        Some(cx.new(|cx: &mut Context<Self>| {
            let row = health.read(cx).row.banner();
            let commands = health.read(cx).commands.clone();
            let subscription = cx.observe(&health, |banner, health, cx| {
                let next = health.read(cx).row.banner();
                if banner.row != next {
                    banner.row = next;
                    cx.notify();
                }
            });
            Self {
                row,
                commands,
                _subscription: subscription,
            }
        }))
    }
}

impl Render for Banner {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        let Some(row) = self.row.as_ref() else {
            return gpui::Empty.into_any_element();
        };
        render_row(row, &self.commands, cx).into_any_element()
    }
}

impl Render for HealthPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        let palette = crate::theme::Palette::current(cx);
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .children(self.preview.map(|status| {
                div()
                    .px(px(8.))
                    .text_sm()
                    .text_color(rgb(palette.text))
                    .child(status.message())
            }))
            .child(render_row(&self.displayed, &self.commands, cx))
    }
}

fn render_row(row: &Row, commands: &mpsc::Sender<connection::Command>, cx: &App) -> gpui::Div {
    let palette = crate::theme::Palette::current(cx);
    div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .px(px(8.))
        .py(px(6.))
        .text_size(px(11.))
        .text_color(rgb(palette.subtext0))
        .child(row.message.clone())
        .children(row.detail.clone())
        .children((!row.actions.is_empty()).then(|| {
            div()
                .flex()
                .flex_wrap()
                .gap(px(6.))
                .children(row.actions.iter().cloned().map(|action| {
                    let label = action.label();
                    let commands = commands.clone();
                    Button::new(label).small().label(label).on_click(
                        move |_, _, cx| match &action {
                            Action::Copy(_, text) => {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.clone()))
                            }
                            Action::Log(_, url) => cx.open_url(url),
                            Action::Run(_, request) => {
                                let _ = commands.try_send(request.clone());
                            }
                        },
                    )
                }))
        }))
}

#[cfg(test)]
pub(crate) struct HealthFixture(Entity<AgentHealth>);

#[cfg(test)]
impl HealthFixture {
    pub(crate) fn install(runtime: &tokio::runtime::Runtime, cx: &mut App) -> Self {
        let fixture = cx.new(|_| {
            let (mode, _) = watch::channel(Mode::Live);
            let (commands, _) = mpsc::channel(1);
            AgentHealth {
                row: Row::connecting(),
                availability: watch::channel(ActionAvailability::new(
                    Row::connecting().action_reason(),
                ))
                .0,
                mode,
                commands,
                worker: runtime.spawn(async {}),
                _updates: gpui::Task::ready(()),
            }
        });
        let mut hub = HealthHub::new(runtime.handle().clone());
        hub.shared = Some(fixture.downgrade());
        hub.live = Some(fixture.clone());
        cx.set_global(hub);
        Self(fixture)
    }

    fn change(&self, row: Row, cx: &mut App) {
        self.0.update(cx, |health, cx| {
            ActionAvailability::publish(&health.availability, row.action_reason());
            health.row = row;
            cx.notify();
        });
    }

    pub(crate) fn ready(&self, version: String, terminals: u64, cx: &mut App) {
        use gitterm_core::remote::protocol::v6 as pb;
        let mut ready = row::Environment {
            root: Default::default(),
            installation: None,
            app: None,
            build: None,
        }
        .health(
            Mode::Live,
            &pb::AgentHealth {
                state: pb::LifecycleState::Ready.into(),
                agent_version: version,
                activity: Some(pb::AgentActivity {
                    terminals,
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        ready.content_actions = row::ContentActions::Available(1);
        self.change(ready, cx);
    }

    pub(crate) fn stopped(&self, cx: &mut App) {
        let installation = crate::os_activation::Installation::new("/fixture".into());
        self.change(
            row::Environment {
                root: installation.root(),
                installation: Some(installation),
                app: None,
                build: None,
            }
            .stopped(Mode::Live, crate::os_activation::Job::Stopped),
            cx,
        );
    }
}
