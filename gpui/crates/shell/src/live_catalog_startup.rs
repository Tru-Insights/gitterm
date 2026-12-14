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

pub(crate) struct Prepared {
    pub backend: RemoteAgentBackend,
    pub document: CatalogDocument,
    pub notice: Option<String>,
}

pub(crate) struct Waiting {
    pub message: String,
    pub inactive: bool,
}

fn connect(source: &Path, activate: bool, last_saved: bool) -> Result<Prepared, Waiting> {
    let failure = |message: String| Waiting {
        message,
        inactive: false,
    };
    let home = dirs::home_dir()
        .ok_or_else(|| failure("Cannot resolve this Mac's home directory".into()))?;
    let agent = crate::local_agent::agent_under(&home).map_err(failure)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| failure(format!("Start the workspace connection: {error}")))?;
    runtime.block_on(async {
        let handshake = tokio::time::timeout(
            Duration::from_secs(5),
            crate::remote_client::PreviewSourceHost::backend_local(agent.clone()).handshake(),
        )
        .await
        .map_err(|_| failure("This Mac's agent did not answer. Start or update it, then retry.".into()))?
        .map_err(|error| failure(error.to_string()))?;
        let backend = crate::local_agent::workspace_catalog_owner(
            agent,
            &home.join(".config/gitterm-v6-agent"),
            &handshake,
        ).map_err(failure)?;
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
                message: error.to_string(),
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

pub(crate) fn open(source: &Path) -> Result<Prepared, Waiting> {
    connect(source, false, false)
}

struct MovingWorkspaces {
    source: PathBuf,
    message: String,
    running: bool,
}

impl MovingWorkspaces {
    fn retry(&mut self, last_saved: bool, cx: &mut Context<Self>) {
        if self.running {
            return;
        }
        self.running = true;
        self.message = "Checking the saved workspaces and their backup…".into();
        let source = self.source.clone();
        let task = cx.background_executor().spawn(async move {
            let prepared = connect(&source, true, last_saved)?;
            crate::live::remember_live_source(&source).map_err(|error| Waiting {
                inactive: false,
                message: format!("Save Live launch preference: {error:#}"),
            })?;
            Ok::<_, Waiting>(prepared)
        });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            _ = view.update(cx, |view, cx| match result {
                Ok(_) => cx.restart(),
                Err(waiting) => {
                    view.running = false;
                    view.message = waiting.message;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }
}

impl Render for MovingWorkspaces {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .p_6()
            .flex()
            .flex_col()
            .gap_4()
            .child(div().text_xl().child("Moving workspaces"))
            .child(self.message.clone())
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("retry-workspace-move")
                            .label("Retry")
                            .disabled(self.running)
                            .on_click(cx.listener(|view, _, _, cx| view.retry(false, cx))),
                    )
                    .child(
                        Button::new("use-last-saved-workspaces")
                            .label("Use last saved workspaces…")
                            .disabled(self.running)
                            .on_click(cx.listener(|_, _, window, cx| {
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
                                        _ = view.update(cx, |view, cx| view.retry(true, cx));
                                    }
                                })
                                .detach();
                            })),
                    ),
            )
    }
}

pub(crate) fn show(source: PathBuf, waiting: Waiting) {
    gpui_kit::application()
        .with_restart_arguments(
            std::env::args_os()
                .skip(1)
                .filter(|arg| arg != "--preview" && arg != "--live")
                .chain([std::ffi::OsString::from("--live")])
                .collect(),
        )
        .run(move |cx| {
            gpui_component::init(cx);
            let result = show_window(source, waiting, cx);
            if let Err(error) = result {
                crate::startup_failure::show(cx, &format!("Open workspace move window: {error}"));
                return;
            }
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit()
                }
            })
            .detach();
            cx.activate(true);
        });
}

pub(crate) fn show_window(
    source: PathBuf,
    waiting: Waiting,
    cx: &mut gpui::App,
) -> anyhow::Result<()> {
    cx.open_window(WindowOptions::default(), |_, cx| {
        cx.new(|cx| {
            let mut view = MovingWorkspaces {
                source,
                message: waiting.message,
                running: false,
            };
            if waiting.inactive {
                view.retry(false, cx);
            }
            view
        })
    })?;
    Ok(())
}
