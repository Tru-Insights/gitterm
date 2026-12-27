//! Explicit local-owner cutover before the Live desktop publishes workspaces.
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use gitterm_core::remote::{
    catalog::{LEGACY_WRITER_PRESENT, SOURCE_CHANGED},
    client::RemoteAgentBackend,
    protocol::v6::CatalogDocument,
};
use gpui::{AppContext as _, Context, IntoElement, Render, Window, WindowOptions, div, prelude::*};
use gpui_component::{Disableable as _, button::Button};

use crate::startup_retry::{self, Backoff};

pub(crate) struct Prepared {
    pub backend: RemoteAgentBackend,
    pub document: CatalogDocument,
    pub notice: Option<String>,
}

pub(crate) struct Waiting {
    pub message: String,
    pub inactive: bool,
    pub unavailable: bool,
}

impl Waiting {
    fn failure(message: String) -> Self {
        Self {
            message,
            inactive: false,
            unavailable: false,
        }
    }

    fn agent_unavailable(message: String) -> Self {
        Self {
            unavailable: true,
            ..Self::failure(message)
        }
    }
}

fn connect(source: &Path, activate: bool, last_saved: bool) -> Result<Prepared, Waiting> {
    let failure = Waiting::failure;
    let agent = crate::local_agent::system_agent().map_err(failure)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| failure(format!("Start the workspace connection: {error}")))?;
    runtime.block_on(async {
        let backend = crate::local_agent::owner_backend(agent).map_err(failure)?;
        let handshake = tokio::time::timeout(
            Duration::from_secs(5),
            backend.handshake_from_local_desktop(),
        )
        .await
        .map_err(|_| Waiting::agent_unavailable("This Mac's agent did not answer.".into()))?
        .map_err(|error| {
            if error.is_startup_unavailable() {
                Waiting::agent_unavailable(error.to_string())
            } else {
                failure(error.to_string())
            }
        })?;
        let notice = if handshake.capabilities.iter().any(|cap| cap == LEGACY_WRITER_PRESENT) {
            Some("The older GitTerm still holds the historical workspace lock. Quit it normally.".into())
        } else if handshake.capabilities.iter().any(|cap| cap == SOURCE_CHANGED) {
            Some("The historical workspace file changed after the move. This Mac is using the agent's catalog.".into())
        } else {
            None
        };
        let document = match backend.catalog_snapshot().await {
            Ok(document) => document,
            Err(error) if error.is_catalog_inactive() && activate => {
                let source = source.to_str().ok_or_else(|| failure("The workspace source must be a UTF-8 path".into()))?;
                backend.activate_catalog(source.into(), last_saved, last_saved, None)
                    .await
                    .map_err(|error| failure(error.to_string()))?
            }
            Err(error) => return Err(Waiting {
                inactive: error.is_catalog_inactive(),
                ..failure(error.to_string())
            }),
        };
        #[derive(serde::Deserialize)]
        struct ActivationSource {
            source: PathBuf,
        }
        let origin: ActivationSource = serde_json::from_slice(&document.activation_json)
            .map_err(|error| failure(format!("Read the catalog source receipt: {error}")))?;
        if origin.source != source {
            return Err(failure("This Mac's agent catalog belongs to a different desktop state root".into()));
        }
        Ok(Prepared { backend, document, notice })
    })
}

/// The Live agent root the startup connects to.
pub(crate) fn live_agent_root() -> Option<PathBuf> {
    crate::local_agent::system_agent_root().ok()
}

/// The generic launcher floor check (Stage 4, plan §2.2): read-only, before
/// anything mounts, so it also holds while the agent is down. `None` mounts.
pub(crate) fn floor_refusal(agent_root: &Path) -> Option<String> {
    use gitterm_core::stage4::{self, LauncherFloor};
    match stage4::launcher_check(agent_root, stage4::CLIENT_STORES) {
        LauncherFloor::Mount => None,
        LauncherFloor::UpdateApp { missing } => Some(stage4::update_app_text(&missing)),
        LauncherFloor::AgentUnavailable { reason } => {
            Some(format!("{}: {reason}", stage4::AGENT_UNAVAILABLE))
        }
    }
}

pub(crate) fn open(source: &Path) -> Result<Prepared, Waiting> {
    connect(source, false, false)
}

pub(crate) struct MovingWorkspaces {
    source: PathBuf,
    message: String,
    waiting_line: Option<&'static str>,
    running: bool,
    backoff: Backoff,
    detection: Option<OpenDetected>,
    preview_requested: bool,
    agent_health: Option<gpui::Entity<crate::local_agent::lifecycle::HealthPanel>>,
    #[cfg(test)]
    fixture: Option<CatalogFixture>,
}

type OpenDetected = Box<dyn FnOnce(Option<crate::LiveStartup>, &mut gpui::App)>;
#[cfg(test)]
type CatalogFixture =
    std::sync::Arc<dyn Fn(bool, bool) -> Result<Connected, Waiting> + Send + Sync>;

enum Connected {
    Restart,
    MoveSettings(crate::stage4_live::ConnectError),
    Open(Box<crate::LiveStartup>),
    Preview,
}

impl MovingWorkspaces {
    fn waiting(&mut self, window: gpui::AnyWindowHandle, cx: &mut Context<Self>) {
        let Some(delay) = self.backoff.take_delay() else {
            self.waiting_line = Some(startup_retry::RETRY);
            return;
        };
        self.waiting_line = Some(startup_retry::WAITING);
        let timer = cx.background_executor().timer(delay);
        self.backoff.timer = Some(cx.spawn(async move |view, cx| {
            timer.await;
            _ = view.update(cx, |view, cx| view.retry(false, true, window, cx));
        }));
    }

    fn retry(
        &mut self,
        last_saved: bool,
        automatic: bool,
        window: gpui::AnyWindowHandle,
        cx: &mut Context<Self>,
    ) {
        if self.running {
            return;
        }
        self.backoff.timer.take();
        self.running = true;
        if self.waiting_line.is_none() {
            self.message = "Checking the saved workspaces and their backup…".into();
        }
        let detection = self.detection.is_some();
        let marker = automatic
            .then(|| startup_retry::auto_restart_marker(cx))
            .flatten();
        let source = self.source.clone();
        #[cfg(test)]
        let fixture = self.fixture.clone();
        let task = cx.background_executor().spawn(async move {
            #[cfg(test)]
            if let Some(fixture) = fixture {
                let result = fixture(last_saved, detection)?;
                if matches!(result, Connected::Restart) {
                    mark_restart(marker)?;
                }
                return Ok(result);
            }
            if detection {
                return detection_result(crate::prepare_catalog(&source));
            }
            connect(&source, true, last_saved)?;
            // Finish the first settings move so the agent's floor selects Live
            // after the restart.
            if let Err(error) = crate::stage4_live::try_connect(&source, false) {
                return Ok(Connected::MoveSettings(error));
            }
            mark_restart(marker)?;
            Ok(Connected::Restart)
        });
        cx.spawn(async move |view, cx| {
            let mut result = task.await;
            if view
                .update(cx, |view, _| view.preview_requested)
                .unwrap_or(true)
            {
                // Drop the unused Live runtime before mounting Preview.
                cx.background_executor()
                    .spawn(async move { drop(result) })
                    .await;
                result = Ok(Connected::Preview);
            }
            let detected = view.update(cx, |view, cx| match result {
                Ok(Connected::Restart) => {
                    cx.restart();
                    None
                }
                Ok(Connected::MoveSettings(error)) => {
                    let source = view.source.clone();
                    cx.defer(
                        move |cx| match crate::stage4_live::show_window(source, error, cx) {
                            Ok(()) => {
                                let _ = window.update(cx, |_, window, _| window.remove_window());
                            }
                            Err(error) => crate::startup_failure::show(cx, &error.to_string()),
                        },
                    );
                    None
                }
                Ok(Connected::Open(ready)) => {
                    view.detection.take().map(|open| (open, Some(*ready)))
                }
                Ok(Connected::Preview) => view.detection.take().map(|open| (open, None)),
                Err(waiting) => {
                    eprintln!("[gpui-startup] {}", waiting.message);
                    view.running = false;
                    view.message = waiting.message;
                    if waiting.unavailable {
                        view.waiting(window, cx);
                    } else {
                        view.waiting_line = None;
                        view.backoff.stop();
                    }
                    cx.notify();
                    None
                }
            });
            if let Ok(Some((open, ready))) = detected {
                cx.update(|cx| finish_detection(window, open, ready, cx));
            }
        })
        .detach();
        cx.notify();
    }

    fn open_preview(&mut self, window: gpui::AnyWindowHandle, cx: &mut Context<Self>) {
        if self.running {
            self.backoff.stop();
            self.preview_requested = true;
            cx.notify();
        } else if let Some(open) = self.detection.take() {
            self.backoff.stop();
            cx.defer(move |cx| finish_detection(window, open, None, cx));
        }
    }
}

fn detection_result(
    result: anyhow::Result<Result<crate::LiveStartup, crate::StartupWait>>,
) -> Result<Connected, Waiting> {
    match result {
        Ok(Ok(ready)) => Ok(Connected::Open(Box::new(ready))),
        Ok(Err(waiting)) if waiting.unavailable() => {
            Err(Waiting::agent_unavailable(waiting.to_string()))
        }
        _ => Ok(Connected::Preview),
    }
}

fn mark_restart(marker: Option<PathBuf>) -> Result<(), Waiting> {
    startup_retry::mark_restart(marker)
        .map_err(|error| Waiting::failure(format!("Save automatic restart marker: {error}")))
}

impl Render for MovingWorkspaces {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let handle = window.window_handle();
        let palette = crate::theme::Palette::current(cx);
        div()
            .size_full()
            .bg(gpui::rgb(palette.base))
            .text_color(gpui::rgb(palette.text))
            .p_6()
            .flex()
            .flex_col()
            .gap_4()
            .child(div().text_xl().child(if self.waiting_line.is_some() {
                startup_retry::TITLE
            } else {
                "Moving workspaces"
            }))
            .children(self.waiting_line)
            .child(self.message.clone())
            .children(self.agent_health.clone())
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("retry-workspace-move")
                            .label("Retry")
                            .disabled(self.running)
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.retry(false, false, handle, cx)
                            })),
                    )
                    .when(
                        self.detection.is_none() && self.waiting_line.is_none(),
                        |buttons| {
                            buttons.child(
                                Button::new("use-last-saved-workspaces")
                                    .label("Use last saved workspaces…")
                                    .disabled(self.running)
                                    .on_click(cx.listener(move |_, _, window, cx| {
                                        let answer = window.prompt(
                                    gpui::PromptLevel::Warning,
                                    "Use the last saved workspaces?",
                                    Some(
                                        "Changes the older GitTerm failed to save will be missing.",
                                    ),
                                    &["Use last saved workspaces", "Cancel"],
                                    cx,
                                );
                                        cx.spawn(async move |view, cx| {
                                            if answer.await.ok() == Some(0) {
                                                _ = view.update(cx, |view, cx| {
                                                    view.retry(true, false, handle, cx)
                                                });
                                            }
                                        })
                                        .detach();
                                    })),
                            )
                        },
                    )
                    .when(self.detection.is_some(), |buttons| {
                        buttons.child(
                            Button::new("open-preview-while-waiting")
                                .label("Open Preview")
                                .disabled(self.preview_requested)
                                .on_click(
                                    cx.listener(move |view, _, _, cx| {
                                        view.open_preview(handle, cx)
                                    }),
                                ),
                        )
                    }),
            )
    }
}

struct Connecting;

impl Render for Connecting {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .p_6()
            .child("Connecting to this Mac's workspace catalog…")
    }
}

pub(crate) fn connect_window<T: Send + 'static>(
    cx: &mut gpui::App,
    connect: impl FnOnce() -> T + Send + 'static,
    ready: impl FnOnce(T, &mut gpui::App) + 'static,
) -> anyhow::Result<()> {
    let window = cx.open_window(WindowOptions::default(), |_, cx| cx.new(|_| Connecting))?;
    let connecting = cx.background_executor().spawn(async move { connect() });
    cx.spawn(async move |cx| {
        let result = connecting.await;
        cx.update(|cx| {
            if window.update(cx, |_, _, _| ()).is_ok() {
                ready(result, cx);
                let _ = window.update(cx, |_, window, _| window.remove_window());
            }
        });
    })
    .detach();
    cx.activate(true);
    Ok(())
}

pub(crate) fn show_window(
    source: PathBuf,
    waiting: Waiting,
    cx: &mut gpui::App,
) -> anyhow::Result<()> {
    eprintln!("[gpui-startup] {}", waiting.message);
    cx.open_window(WindowOptions::default(), |window, cx| {
        let handle = window.window_handle();
        let view = cx.new(|cx| {
            let mut view = MovingWorkspaces {
                source,
                message: waiting.message,
                waiting_line: None,
                running: false,
                backoff: Backoff::new(startup_retry::auto_restart_marker(cx).is_some()),
                detection: None,
                preview_requested: false,
                agent_health: crate::local_agent::lifecycle::health_panel(cx, false),
                #[cfg(test)]
                fixture: None,
            };
            if waiting.inactive && !startup_retry::already_restarted(cx) {
                view.retry(false, true, handle, cx);
            } else if waiting.unavailable {
                view.waiting(handle, cx);
            }
            view
        });
        cx.new(|cx| gpui_component::Root::new(view, window, cx))
    })?;
    Ok(())
}

pub(super) fn show_detection_window(
    source: PathBuf,
    waiting: crate::StartupWait,
    open: impl FnOnce(Option<crate::LiveStartup>, &mut gpui::App) + 'static,
    cx: &mut gpui::App,
) -> anyhow::Result<()> {
    cx.open_window(WindowOptions::default(), |window, cx| {
        let handle = window.window_handle();
        let view = cx.new(|cx| {
            let mut view = MovingWorkspaces {
                source,
                message: waiting.to_string(),
                waiting_line: None,
                running: false,
                backoff: Backoff::new(startup_retry::auto_restart_marker(cx).is_some()),
                detection: Some(Box::new(open)),
                preview_requested: false,
                agent_health: crate::local_agent::lifecycle::health_panel(cx, false),
                #[cfg(test)]
                fixture: None,
            };
            view.waiting(handle, cx);
            view
        });
        cx.new(|cx| gpui_component::Root::new(view, window, cx))
    })?;
    Ok(())
}

fn finish_detection(
    window: gpui::AnyWindowHandle,
    open: OpenDetected,
    ready: Option<crate::LiveStartup>,
    cx: &mut gpui::App,
) {
    open(ready, cx);
    let _ = window.update(cx, |_, window, _| window.remove_window());
}

#[cfg(test)]
mod floor_tests {
    use super::floor_refusal;
    use gitterm_core::stage4::{AGENT_UNAVAILABLE, FLOOR_FILE};

    #[test]
    fn launcher_floor_refuses_before_mounting() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(floor_refusal(root.path()), None);
        // A handoff no build names.
        std::fs::write(
            root.path().join(FLOOR_FILE),
            br#"{"schema":1,"active":["zz"]}"#,
        )
        .unwrap();
        assert!(
            floor_refusal(root.path())
                .unwrap()
                .starts_with("Update GitTerm: this GitTerm is older")
        );
        std::fs::write(root.path().join(FLOOR_FILE), b"{").unwrap();
        assert!(
            floor_refusal(root.path())
                .unwrap()
                .starts_with(AGENT_UNAVAILABLE)
        );
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    use std::{
        cell::Cell,
        rc::Rc,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    #[test]
    fn startup_retry_automatic_detection_falls_back_on_an_inactive_catalog() {
        let inactive = Waiting {
            inactive: true,
            ..Waiting::failure("fixture inactive catalog".into())
        };
        assert!(matches!(
            detection_result(Ok(Err(crate::StartupWait::Catalog(inactive)))),
            Ok(Connected::Preview)
        ));
    }

    #[gpui::test]
    fn startup_retry_open_preview_closes_the_automatic_detection_window(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(gpui_component::init);
        let preview_opened = Rc::new(Cell::new(false));
        cx.update(|cx| {
            let path = tempfile::tempdir().unwrap().path().join("fixture-marker");
            cx.set_global(startup_retry::RestartChain(Some(path)));
            let opened = preview_opened.clone();
            show_detection_window(
                "/fixture".into(),
                unavailable_fixture(),
                move |live, _| {
                    assert!(live.is_none());
                    opened.set(true);
                },
                cx,
            )
            .unwrap();
            let window = cx.windows()[0];
            window
                .update(cx, |view, _, cx| {
                    let frame = view.downcast::<gpui_component::Root>().unwrap();
                    let view = frame
                        .read(cx)
                        .view()
                        .clone()
                        .downcast::<MovingWorkspaces>()
                        .unwrap();
                    view.update(cx, |view, cx| view.open_preview(window, cx));
                })
                .unwrap();
        });
        cx.run_until_parked();
        assert!(preview_opened.get());
        assert!(cx.read(|cx| cx.windows().is_empty()));
    }

    fn prepared_fixture(root: &Path, source: &Path) -> crate::LiveStartup {
        use gitterm_core::{
            desktop_store::DesktopStore,
            preview::{Preview, ProtectedRoots, service::ServiceContext},
        };
        let protected = ProtectedRoots::new(&root.join("home"), []).unwrap();
        let roots = Arc::new(Preview::validate(&root.join("gpui"), protected).unwrap());
        let lifetime = crate::lifetime::Lifetime::check_live_startup(&roots);
        let desktop = DesktopStore::open(source).unwrap();
        let stage4 = crate::stage4_live::fake::live(
            Arc::default(),
            source,
            roots.root(),
            serde_json::json!({}),
        );
        crate::LiveStartup {
            settings: Default::default(),
            services: Arc::new(ServiceContext::preview(roots.clone()).unwrap()),
            roots,
            lifetime,
            desktop,
            workspaces: Default::default(),
            notice: None,
            stage4,
        }
    }

    #[gpui::test]
    fn startup_retry_open_preview_releases_the_in_flight_live_lease(cx: &mut gpui::TestAppContext) {
        use gitterm_core::preview::{Preview, ProtectedRoots};

        cx.update(gpui_component::init);
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let preview_opened = Rc::new(Cell::new(false));
        cx.update(|cx| {
            cx.set_global(startup_retry::RestartChain(Some(
                root.join("fixture-marker"),
            )));
            let opened = preview_opened.clone();
            let source = root.join("desktop");
            let check_root = root.clone();
            show_detection_window(
                source.clone(),
                unavailable_fixture(),
                move |live, _| {
                    assert!(live.is_none());
                    let protected = ProtectedRoots::new(&check_root.join("home"), []).unwrap();
                    let roots =
                        Arc::new(Preview::validate(&check_root.join("gpui"), protected).unwrap());
                    let _lease = crate::lifetime::Lifetime::check_live_startup(&roots);
                    opened.set(true);
                },
                cx,
            )
            .unwrap();
            let window = cx.windows()[0];
            window
                .update(cx, |view, _, cx| {
                    let frame = view.downcast::<gpui_component::Root>().unwrap();
                    let view = frame
                        .read(cx)
                        .view()
                        .clone()
                        .downcast::<MovingWorkspaces>()
                        .unwrap();
                    view.update(cx, |view, cx| {
                        view.fixture = Some(Arc::new(move |last_saved, detecting| {
                            assert!(detecting && !last_saved);
                            detection_result(Ok(Ok(prepared_fixture(&root, &source))))
                        }));
                        view.retry(false, true, window, cx);
                        view.open_preview(window, cx);
                    });
                })
                .unwrap();
        });
        cx.run_until_parked();
        assert!(preview_opened.get());
        assert!(cx.read(|cx| cx.windows().is_empty()));
    }

    #[gpui::test]
    fn startup_retry_automatic_detection_mounts_live_when_the_agent_appears(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(gpui_component::init);
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let source = root.join("desktop");
        let calls = Arc::new(AtomicUsize::new(0));
        let live_opened = Rc::new(Cell::new(false));
        cx.update(|cx| {
            cx.set_global(startup_retry::RestartChain(Some(
                root.join("fixture-marker"),
            )));
            let opened = live_opened.clone();
            show_detection_window(
                source.clone(),
                unavailable_fixture(),
                move |ready, _| {
                    assert!(ready.is_some());
                    opened.set(true);
                },
                cx,
            )
            .unwrap();
            cx.windows()[0]
                .update(cx, |view, _, cx| {
                    let frame = view.downcast::<gpui_component::Root>().unwrap();
                    let view = frame
                        .read(cx)
                        .view()
                        .clone()
                        .downcast::<MovingWorkspaces>()
                        .unwrap();
                    view.update(cx, |view, _| {
                        let calls = calls.clone();
                        view.fixture = Some(Arc::new(move |last_saved, detecting| {
                            assert!(detecting && !last_saved);
                            if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                                return Err(Waiting::agent_unavailable("fixture down".into()));
                            }
                            detection_result(Ok(Ok(prepared_fixture(&root, &source))))
                        }));
                    });
                })
                .unwrap();
        });
        cx.run_until_parked();
        for delay in [1, 2] {
            cx.background_executor
                .advance_clock(Duration::from_secs(delay));
            cx.run_until_parked();
        }
        assert!(live_opened.get());
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert!(cx.read(|cx| cx.windows().is_empty()));
    }

    fn unavailable_fixture() -> crate::StartupWait {
        crate::StartupWait::Catalog(Waiting::agent_unavailable("fixture down".into()))
    }

    fn open_fixture(cx: &mut gpui::TestAppContext, fixture: CatalogFixture) {
        cx.update(|cx| {
            cx.open_window(WindowOptions::default(), |window, cx| {
                let handle = window.window_handle();
                cx.new(|cx| {
                    let mut view = MovingWorkspaces {
                        source: "/fixture".into(),
                        message: "fixture down".into(),
                        waiting_line: None,
                        running: false,
                        backoff: Backoff::new(startup_retry::auto_restart_marker(cx).is_some()),
                        detection: None,
                        preview_requested: false,
                        agent_health: None,
                        fixture: Some(fixture),
                    };
                    view.waiting(handle, cx);
                    view
                })
            })
            .unwrap();
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn startup_retry_moving_workspaces_restarts_once_then_stays_waiting(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(gpui_component::init);
        let (chain, args) = startup_retry::configure_from(["--live".into()].into_iter());
        let marker = chain.0.clone().unwrap();
        let restarts = Rc::new(Cell::new(0));
        let _restart = cx.update(|cx| {
            cx.set_global(chain);
            let restarts = restarts.clone();
            cx.on_app_restart(move |_| restarts.set(restarts.get() + 1))
        });
        let calls = Arc::new(AtomicUsize::new(0));
        let fixture: CatalogFixture = {
            let calls = calls.clone();
            Arc::new(move |last_saved, detection| {
                assert!(!last_saved && !detection);
                match calls.fetch_add(1, Ordering::Relaxed) {
                    0 => Ok(Connected::Restart),
                    _ => Err(Waiting::agent_unavailable(
                        "fixture agent unavailable".into(),
                    )),
                }
            })
        };
        open_fixture(cx, fixture.clone());
        cx.background_executor.advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(restarts.get(), 1);
        assert!(marker.exists());
        let (relaunch, _) = startup_retry::configure_from(args.into_iter());
        assert!(!marker.exists());
        assert!(fixture(false, false).is_err());
        cx.update(|cx| cx.set_global(relaunch));
        open_fixture(cx, fixture);
        cx.background_executor
            .advance_clock(Duration::from_secs(60));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(restarts.get(), 1);
    }

    #[gpui::test]
    fn startup_retry_moving_workspaces_stops_after_refusal(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let calls = Arc::new(AtomicUsize::new(0));
        let root = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            cx.set_global(startup_retry::RestartChain(Some(
                root.path().join("marker"),
            )))
        });
        open_fixture(cx, {
            let calls = calls.clone();
            Arc::new(move |last_saved, detection| {
                assert!(!last_saved && !detection);
                calls.fetch_add(1, Ordering::Relaxed);
                Err(Waiting::failure("fixture permission denied".into()))
            })
        });
        for delay in [1, 2, 4, 60] {
            cx.background_executor
                .advance_clock(Duration::from_secs(delay));
            cx.run_until_parked();
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }
}
