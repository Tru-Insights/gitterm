//! Live launch preferences and workspace initialization.
use anyhow::{Context, Result, ensure};
use gitterm_core::{desktop_store::DesktopStore, workspace_config::WorkspacesFile};
use std::path::{Path, PathBuf};

#[derive(serde::Deserialize)]
struct Activation {
    root: PathBuf,
}

fn prefs_path() -> Result<PathBuf> {
    // Include overridden protected roots and the final file, not just its
    // parent: an activation symlink must never read or replace V6/provider state.
    let roots = crate::preview::roots_from_environment(false)?;
    Ok(roots.scoped(&roots.root().join("live-activation.json"))?)
}

fn live_selection_path() -> Result<PathBuf> {
    let roots = crate::preview::roots_from_environment(false)?;
    Ok(roots.scoped(&roots.root().join("live-source.json"))?)
}

/// The first move into Live, from Preview: the next launch starts Live,
/// which activates handoff D. Never once the floor names D (the agent's
/// floor then chooses Live, and this file is historical, I9).
// STAGE9-FLOOR: First Live selection on a pre-floor agent.
pub(crate) fn remember_first_live_source(source: &Path) -> Result<()> {
    if stage4_floor_names_desktop() {
        return Ok(());
    }
    let path = live_selection_path()?;
    std::fs::create_dir_all(path.parent().context("Live preference has no parent")?)?;
    gitterm_core::atomic_file::write_atomically(&path, &serde_json::to_vec(source)?)
        .map_err(anyhow::Error::msg)
}

fn live_selection() -> Result<Option<PathBuf>> {
    let path = live_selection_path()?;
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .with_context(|| format!("Read {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Read {}", path.display())),
    }
}
fn read_activation(path: &Path) -> Result<Option<Activation>> {
    match std::fs::read(path) {
        Ok(bytes) => {
            Ok(Some(serde_json::from_slice(&bytes).with_context(|| {
                format!("parse GPUI activation {}", path.display())
            })?))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("read GPUI activation {}", path.display()))
        }
    }
}
fn installed_executable(exe: &Path) -> bool {
    let Some(macos) = exe.parent() else {
        return false;
    };
    let Some(contents) = macos.parent() else {
        return false;
    };
    macos.file_name().is_some_and(|name| name == "MacOS")
        && contents.file_name().is_some_and(|name| name == "Contents")
        && contents.parent().is_some_and(|bundle| {
            bundle
                .extension()
                .is_some_and(|extension| extension == "app")
        })
}
pub fn launch_mode(
    args: &mut Vec<std::ffi::OsString>,
) -> Result<(crate::launch::LaunchMode, bool)> {
    gitterm_core::worker_process::handle_recorder(args);
    args.retain(|arg| {
        arg != "--restart-normally"
            && arg != crate::startup_retry::SPENT
            && !arg
                .to_str()
                .is_some_and(|arg| arg.starts_with(crate::startup_retry::CHAIN))
    });
    // Cargo/debug and unbundled launches always default to Preview.
    let installed = installed_executable(&std::env::current_exe()?);
    let automatic = installed && !args.iter().any(|a| a == "--live" || a == "--preview");
    let activated = if automatic && stage4_floor_names_desktop() {
        // Stage 4: once the agent holds the desktop settings, this Mac runs
        // Live; the GPUI root's launch files are historical (I9, I13).
        true
    } else if automatic {
        let selection = match live_selection()? {
            Some(root) => Some(root),
            None => read_activation(&prefs_path()?)?.map(|item| item.root),
        };
        if let Some(root) = &selection {
            ensure!(
                root == &selected_root()?,
                "V6 state root differs from the GPUI activation; start in Preview and activate the selected root again"
            );
        }
        selection.is_some()
    } else {
        false
    };
    Ok((
        crate::launch::resolve_mode(args, installed, activated),
        automatic && !activated,
    ))
}
/// Whether this build cut over and the agent's floor names handoff D.
fn stage4_floor_names_desktop() -> bool {
    crate::stage4_live::enabled()
        && crate::live_catalog_startup::live_agent_root()
            .and_then(|root| gitterm_core::stage4::read_floor(&root).ok())
            .is_some_and(|active| active.contains(gitterm_core::stage4::HANDOFF_DESKTOP_SETTINGS))
}
fn validate_override(raw: Option<std::ffi::OsString>) -> Result<()> {
    if let Some(raw) = raw {
        ensure!(
            !raw.is_empty() && Path::new(&raw).is_absolute(),
            "GITTERM_V6_CONFIG_DIR must be a non-empty absolute path; refusing Live startup"
        );
    }
    Ok(())
}
pub(crate) fn selected_root() -> Result<PathBuf> {
    validate_override(std::env::var_os("GITTERM_V6_CONFIG_DIR"))?;
    Ok(gitterm_core::config_paths::desktop_config_dir()?.to_path_buf())
}
pub(crate) fn startup_workspaces(store: &DesktopStore) -> Result<WorkspacesFile> {
    let file = store
        .committed_workspaces()
        .wait()
        .map_err(anyhow::Error::msg)?;
    if !file.workspaces.is_empty() {
        return Ok(file);
    }
    let directory = gitterm_core::workspace_config::initial_directory();
    let directory = directory
        .to_str()
        .context("Initial workspace directory must be UTF-8")?;
    let (_, opened) = store
        .catalog_action(gitterm_core::remote::catalog::Mutation::OpenFolder {
            directory: directory.into(),
            name: None,
            initial_tab: None,
        })
        .wait()
        .map_err(anyhow::Error::msg)?;
    Ok(opened)
}

pub(crate) fn install_activation(cx: &mut gpui::App) {
    cx.on_action(|_: &crate::app_menus::UseV6State, cx| {
        let result = selected_root().and_then(|source| {
            crate::live_catalog_startup::show_window(
                source,
                crate::live_catalog_startup::Waiting {
                    message: "Connecting to this Mac's workspace catalog…".into(),
                    inactive: true,
                    unavailable: false,
                },
                cx,
            )
        });
        if let Err(error) = result {
            eprintln!("Open workspace move window: {error:#}");
        }
    });
}
