//! The single host adapter for Iced-compatible terminal settings and UI effects.
use gitterm_terminal::{
    AgentTerminal, AgentTerminalSource, ColorPalette, TerminalConfig, TerminalLaunch, TerminalView,
};
use gpui::{App, ClipboardItem, Context, Edges, Global, px};
use gpui_component::Theme;

pub(crate) struct Scrollback(pub usize);
impl Global for Scrollback {}

#[cfg(test)]
pub(crate) struct ExerciseAgentShell;
#[cfg(test)]
impl Global for ExerciseAgentShell {}

pub(crate) fn fresh_terminal_uid() -> String {
    format!("pty-{}", uuid::Uuid::new_v4())
}

pub fn standalone_terminal(mode: crate::launch::LaunchMode) -> Result<AgentTerminal, String> {
    let cwd = std::env::current_dir().map_err(|error| format!("Terminal directory: {error}"))?;
    let source = managed_start(
        TerminalLaunch {
            cwd: Some(cwd),
            args: Vec::new(),
            ..Default::default()
        },
        "standalone-terminal".into(),
        fresh_terminal_uid(),
        "shell".into(),
        false,
        false,
        false,
    )?;
    Ok(AgentTerminal {
        log_placement: None,
        backend: Box::new(move || {
            let config = configured_terminal_agent(mode)?;
            crate::local_agent::local_backend(config)
        }),
        source,
    })
}

fn configured_terminal_agent(
    mode: crate::launch::LaunchMode,
) -> Result<gitterm_core::remote::config::RemoteAgentConfig, String> {
    let home = dirs::home_dir().ok_or("Local agent home is unavailable")?;
    let installed = home.join(".config/gitterm-v6-agent");
    let override_dir =
        std::env::var_os("GITTERM_V6_AGENT_CONFIG_DIR").map(std::path::PathBuf::from);
    let root = match mode {
        crate::launch::LaunchMode::Live => override_dir.unwrap_or(installed),
        crate::launch::LaunchMode::Preview => {
            let root = override_dir.ok_or(
                "Set GITTERM_V6_AGENT_CONFIG_DIR to an isolated agent for Preview terminals",
            )?;
            let protected = gitterm_core::preview::ProtectedRoots::new(&home, [installed])
                .map_err(|error| error.to_string())?;
            for path in [&root, &root.join("config.json"), &root.join("token")] {
                protected.check(path).map_err(|error| error.to_string())?;
            }
            root
        }
    };
    if !root.is_absolute() {
        return Err("Terminal agent config directory must be absolute".into());
    }
    crate::local_agent::agent_from_config_dir(&root)
}

pub(crate) fn reattach_saved_bottom(extra: &serde_json::Map<String, serde_json::Value>) -> bool {
    extra.get("agent_pty").and_then(serde_json::Value::as_bool) == Some(true)
        || extra
            .get("session_uid")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|uid| uid.starts_with("pty-") || uid.starts_with("bottom-"))
}

pub(crate) fn bottom_terminal_uid(
    workspace_key: &str,
    index: usize,
    terminal: &gitterm_core::workspace_config::BottomTerminalConfig,
) -> String {
    terminal
        .extra
        .get("session_uid")
        .and_then(serde_json::Value::as_str)
        .filter(|uid| gitterm_core::remote::launch::managed_terminal_id(uid).is_ok())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            // Older inventory rows can be loaded again before the next layout save.
            let key = format!("{workspace_key}:{index}:{}", terminal.dir);
            format!(
                "bottom-{:016x}",
                crate::layout::stable_path_hash(std::path::Path::new(&key))
            )
        })
}

#[derive(Clone, Copy)]
pub(crate) enum Placement {
    Main,
    Bottom,
}

pub(crate) fn config(placement: Placement, cx: &App) -> TerminalConfig {
    let theme = Theme::global(cx);
    TerminalConfig {
        font_family: theme.mono_font_family.to_string(),
        font_size: theme.mono_font_size,
        colors: ColorPalette::for_theme(theme.mode.is_dark()),
        scrollback: cx
            .try_global::<Scrollback>()
            .map_or(30_000, |value| value.0),
        // Iced view_terminal / view_bottom_panel wrap the terminal with these insets.
        padding: padding(placement),
        ..Default::default()
    }
}

fn padding(placement: Placement) -> Edges<gpui::Pixels> {
    match placement {
        Placement::Main => Edges::all(px(4.)),
        Placement::Bottom => Edges {
            top: px(2.),
            bottom: px(2.),
            left: px(0.),
            right: px(0.),
        },
    }
}

/// Dock placement, rather than pane kind, determines the inset. New, restored
/// and moved bottom terminals can all use the same pane kind as main terminals.
pub(crate) fn sync_workspace_insets(state: &crate::WorkspaceDock, cx: &mut App) {
    let bottom = crate::bottom_pane_ids(state, cx);
    for (id, pane) in &state.panes {
        let view = match &pane.read(cx).content {
            crate::pane::PaneContent::Terminal(view) => view.clone(),
            _ => continue,
        };
        let inset = padding(if bottom.contains(id) {
            Placement::Bottom
        } else {
            Placement::Main
        });
        if view.read(cx).config().padding != inset {
            let mut config = view.read(cx).config().clone();
            config.padding = inset;
            view.update(cx, |view, cx| view.update_config(config, cx));
        }
    }
}

#[cfg(test)]
pub(crate) fn launch(
    launch: TerminalLaunch,
    placement: Placement,
    cx: &mut Context<TerminalView>,
) -> TerminalView {
    terminal_effects(TerminalView::launch(launch, config(placement, cx), cx))
}

pub(crate) fn launch_agent(
    mut source: gitterm_terminal::AgentTerminal,
    placement: Placement,
    title: &str,
    cx: &mut Context<TerminalView>,
) -> TerminalView {
    use gitterm_core::remote::protocol::v6::{TerminalArea, TerminalPlacement};
    source.log_placement = Some(TerminalPlacement {
        area: match placement {
            Placement::Main => TerminalArea::Main,
            Placement::Bottom => TerminalArea::Bottom,
        }
        .into(),
        tab_title: title.into(),
    });
    let config = config(placement, cx);
    let backend = gitterm_terminal::Backend::agent_terminal(source, &config);
    terminal_effects(TerminalView::new(backend, config, cx))
}

pub(crate) fn local_pty(source: AgentTerminalSource, cx: &App) -> AgentTerminal {
    let live = cx
        .try_global::<crate::stage4_live::Stage4Live>()
        .and_then(|live| live.agent_session());
    let bound = cx
        .try_global::<crate::local_agent::Access>()
        .and_then(|access| access.0.as_ref())
        .filter(|access| access.binding.agent_local)
        .map(|access| access.binding.agent.clone());
    #[cfg(not(test))]
    let mode = if crate::chat::policy::is_live(cx) {
        crate::launch::LaunchMode::Live
    } else {
        crate::launch::LaunchMode::Preview
    };
    AgentTerminal {
        log_placement: None,
        backend: Box::new(move || {
            if let Some(session) = live {
                return Ok(session.stage7_backend(None));
            }
            let config = match bound {
                Some(config) => config,
                #[cfg(not(test))]
                None => configured_terminal_agent(mode)?,
                #[cfg(test)]
                None => return Err("Local agent unavailable".into()),
            };
            crate::local_agent::local_backend(config)
        }),
        source,
    }
}

pub(crate) fn remote_pty(
    source: AgentTerminalSource,
    config: gitterm_core::remote::config::RemoteAgentConfig,
    client: std::sync::Arc<dyn crate::remote_client::RemoteClient>,
) -> AgentTerminal {
    AgentTerminal {
        log_placement: None,
        backend: Box::new(move || client.backend(&config)),
        source,
    }
}

pub(crate) fn managed_start(
    launch: TerminalLaunch,
    workspace: String,
    terminal_uid: String,
    kind: String,
    reattach: bool,
    catalog_workspace: bool,
    local_browser: bool,
) -> Result<AgentTerminalSource, String> {
    use gitterm_core::remote::launch::AgentSessionLaunch;
    let cwd = launch
        .cwd
        .ok_or("Terminal directory is missing")?
        .into_os_string()
        .into_string()
        .map_err(|_| "Terminal directory must be UTF-8")?;
    Ok(AgentTerminalSource::Start {
        workspace,
        catalog_workspace,
        terminal_uid,
        reattach,
        launch: Box::new(AgentSessionLaunch {
            cwd,
            kind,
            command: std::iter::once(launch.program).chain(launch.args).collect(),
            env: launch
                .env
                .into_iter()
                .filter_map(|(key, value)| value.map(|value| (key, value)))
                .collect(),
            // The terminal backend fills these from the view geometry.
            cols: 0,
            rows: 0,
            adopt_codex_session_id: None,
            local_browser,
            ensure_workspace_docs: catalog_workspace && launch.ensure_workspace_docs,
            preparation: launch.agent_preparation,
        }),
    })
}

fn terminal_effects(view: TerminalView) -> TerminalView {
    view
        // The backend detects the same URL schemes as iced_term; the platform opens them.
        .with_app_url_opener(|url, cx| {
            if gitterm_core::terminal::link_scheme_allowed(url) {
                cx.open_url(url);
            }
        })
        // As in Iced's ClipboardStore handlers, forward Alacritty's decoded UTF-8 text.
        .with_clipboard_store_callback(|_, cx, text| {
            cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
        })
}

/// Preview's synthetic cwd tab is a new shell, rather than a read-only view
/// of a terminal imported from Iced. Retain its single pane and session id.
pub(crate) fn start_initial_terminal(
    shell: &mut crate::Shell,
    window: &mut gpui::Window,
    cx: &mut Context<crate::Shell>,
) {
    let state = shell.active(cx);
    let session = state.active_session.expect("initial cwd session");
    let pane = state.panes[&crate::session_pane_id(session)].clone();
    let workspace = state.workspace.id;
    let cwd = shell.data.terminal_cwd(workspace, cx).expect("initial cwd");
    let data = shell.data.clone();
    pane.update(cx, |pane, cx| {
        *pane = crate::pane::Pane::new(
            pane.id.clone(),
            pane.title.clone(),
            crate::pane::PaneKind::CenterTerminal(cwd, None),
            workspace,
            data,
            window,
            cx,
        );
    });
}

#[cfg(test)]
mod tests;
