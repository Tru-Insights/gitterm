//! Build the desktop's ordinary shell on the host after the working directory
//! has been admitted. Worker launches continue to use their own recorder.
use std::path::Path;

use gitterm_core::{
    guidelines,
    remote::{launch::AgentSessionLaunch, protocol::v6::StartSessionRequest},
    task_host::command::terminal_command_for_desktop,
    workspace_config::{WorkspaceConfig, WorkspacesFile},
};
use tonic::Status;

use super::GitTermAgentService;

const INSTRUCTIONS: &str = "terminal-instructions";

#[allow(clippy::result_large_err)]
pub(super) fn select_cwd(request: &mut StartSessionRequest) -> Result<(), Status> {
    let Some(fallback) = request
        .preparation
        .as_ref()
        .and_then(|prep| prep.fallback_cwd.as_ref())
    else {
        return Ok(());
    };
    if !Path::new(&request.cwd).is_absolute() || !Path::new(fallback).is_absolute() {
        return Err(Status::invalid_argument(
            "Terminal folders must be absolute",
        ));
    }
    match std::fs::metadata(&request.cwd) {
        Ok(meta) if meta.is_dir() => return Ok(()),
        Ok(_) => {}
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) => {}
        Err(error) => {
            return Err(Status::invalid_argument(format!(
                "could not resolve cwd: {error}"
            )))
        }
    }
    request.cwd.clone_from(fallback);
    Ok(())
}

/// Remove instruction files left by an agent that did not shut down. Their
/// terminals ended with it. Call only while holding the agent's store lock.
pub(super) fn remove_stale_instructions(root: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(root.join(INSTRUCTIONS)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Bring over, once, the zsh history terminals kept while the desktop app
/// hosted them, ahead of anything typed since. Call before any terminal starts.
pub(super) fn adopt_zsh_history(root: &Path, desktop: &Path) -> std::io::Result<()> {
    use std::io::Write;

    let old = desktop.join("zsh/.zsh_history");
    let folder = root.join("zsh");
    let current = folder.join(".zsh_history");
    let adopted = folder.join(".history-adopted");
    if old == current || adopted.try_exists()? {
        return Ok(());
    }
    let read = |path: &Path| match std::fs::read(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        result => result,
    };
    let mut history = read(&old)?;
    if history.is_empty() {
        return Ok(());
    }
    if !history.ends_with(b"\n") {
        history.push(b'\n');
    }
    history.extend(read(&current)?);
    // A new temporary file is readable by its owner only, as zsh's own is.
    let mut file = tempfile::NamedTempFile::new_in({
        std::fs::create_dir_all(&folder)?;
        &folder
    })?;
    file.write_all(&history)?;
    file.persist(&current)?;
    std::fs::write(adopted, b"")
}

/// The saved workspace a launch names by UID, or by name when it has no UID.
/// A name two workspaces share could give a terminal the wrong settings.
fn launch_workspace<'a>(
    file: &'a WorkspacesFile,
    workspace_id: &str,
) -> Result<Option<&'a WorkspaceConfig>, String> {
    if let Some(row) = file
        .workspaces
        .iter()
        .find(|row| row.workspace_uid.as_deref() == Some(workspace_id))
    {
        return Ok(Some(row));
    }
    let mut rows = file
        .workspaces
        .iter()
        .filter(|row| row.name == workspace_id);
    let row = rows.next();
    if rows.next().is_some() {
        return Err(format!(
            "Two workspaces are named {workspace_id}, so the agent cannot tell which terminal settings to use."
        ));
    }
    Ok(row)
}

impl GitTermAgentService {
    pub(super) fn prepare_desktop_shell(
        &self,
        workspace_id: &str,
        launch: &mut AgentSessionLaunch,
    ) -> Result<Option<tempfile::TempDir>, String> {
        let Some(shell) = launch
            .preparation
            .as_ref()
            .and_then(|prep| prep.shell.as_ref())
        else {
            return Ok(None);
        };
        let root = self
            .health_root
            .as_ref()
            .ok_or("Terminal integration has no agent root")?;
        let cwd = Path::new(&launch.cwd);
        let document = if shell.workspace_environment || shell.guidelines {
            self.terminal_workspace_document()?
        } else {
            None
        };
        let workspace = match document.as_ref() {
            Some(file) => launch_workspace(file, workspace_id)?,
            None => None,
        };
        let mut env = if shell.workspace_environment {
            document
                .as_ref()
                .zip(workspace)
                .map(|(file, workspace)| file.env_for_workspace(workspace, Some(cwd)))
                .unwrap_or_default()
        } else {
            Default::default()
        };
        env.extend(launch.env.drain(..));
        let extra: Vec<_> = env
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();

        let mut lease = None;
        let mut command = shell.startup_command.clone();
        if let Some(startup) = command.as_mut() {
            if guidelines::starts_a_harness(startup)
                && (shell.guidelines || shell.instructions.is_some())
            {
                let instruction_root = root.join(INSTRUCTIONS);
                std::fs::create_dir_all(&instruction_root)
                    .map_err(|error| format!("prepare terminal instructions: {error}"))?;
                let folder = tempfile::tempdir_in(&instruction_root)
                    .map_err(|error| format!("prepare terminal instructions: {error}"))?;
                let instructions = if let Some(text) = &shell.instructions {
                    let path = guidelines::write_launch_file(folder.path(), text)?;
                    Some(guidelines::Guidelines {
                        path,
                        text: text.clone(),
                    })
                } else {
                    let desktop = self
                        .workspace_config_root()
                        .map_err(|status| status.to_string())?;
                    let base = guidelines::for_launch(
                        desktop,
                        cwd,
                        workspace.is_some_and(|row| row.guidelines_off),
                        guidelines::instruction_file_for_command(startup),
                    );
                    let places = workspace.and_then(guidelines::config_document_places);
                    guidelines::launch_instructions(base, places.as_ref(), true, folder.path())
                };
                if let Some(instructions) = instructions {
                    *startup = guidelines::configure_terminal_command(startup, &instructions);
                    lease = Some(folder);
                }
            }
            *startup = gitterm_core::harness::claude::configure_terminal_chrome(
                startup,
                workspace.is_some_and(|row| row.claude_in_chrome),
            );
        }

        let spec = terminal_command_for_desktop(
            cwd,
            command.as_deref(),
            &extra,
            root,
            gitterm_browser::browser_mcp::configure_browser_command,
            shell.shell.as_deref(),
            shell.lang.as_deref(),
        )?;
        launch.command = std::iter::once(spec.program).chain(spec.args).collect();
        launch.env = spec.env.into_iter().collect();
        Ok(lease)
    }

    fn terminal_workspace_document(
        &self,
    ) -> Result<Option<std::sync::Arc<WorkspacesFile>>, String> {
        #[cfg(target_os = "macos")]
        if let Some(catalog) = &self.catalog {
            let snapshot = catalog
                .writer()
                .snapshot()
                .map_err(|error| format!("{error:?}"))?;
            return snapshot
                .task_workspaces
                .clone()
                .map(Some)
                .map_err(|error| format!("read launch workspace: {error:?}"));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitterm_core::{
        remote::protocol::v6::{TerminalPreparation, TerminalShell},
        task_host::command::terminal_command,
    };

    #[test]
    fn terminal_instructions_live_for_the_session_lease() {
        let root = tempfile::tempdir().unwrap();
        let service = GitTermAgentService::new("test".into()).with_health(root.path());
        let mut launch = AgentSessionLaunch {
            kind: "shell".into(),
            cwd: root.path().to_str().unwrap().into(),
            command: vec![],
            env: vec![],
            cols: 80,
            rows: 24,
            adopt_codex_session_id: None,
            local_browser: false,
            ensure_workspace_docs: false,
            preparation: Some(TerminalPreparation {
                shell: Some(TerminalShell {
                    startup_command: Some("claude".into()),
                    instructions: Some("Fixture instructions".into()),
                    shell: Some("/bin/sh".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        };
        let lease = service
            .prepare_desktop_shell("fixture", &mut launch)
            .unwrap()
            .unwrap();
        let folder = lease.path().to_owned();
        assert!(folder.starts_with(root.path().join(INSTRUCTIONS)));
        let files: Vec<_> = std::fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(files.len(), 1);
        assert_eq!(
            std::fs::read_to_string(&files[0]).unwrap(),
            "Fixture instructions"
        );
        drop(lease);
        assert!(!folder.exists());
    }

    #[test]
    fn instructions_left_by_a_crashed_agent_are_removed_at_start() {
        let root = tempfile::tempdir().unwrap();
        remove_stale_instructions(root.path()).unwrap();
        let left = root.path().join(INSTRUCTIONS).join("left");
        std::fs::create_dir_all(&left).unwrap();
        std::fs::write(left.join("agent-instructions.md"), "old").unwrap();
        std::fs::write(root.path().join("token"), "kept").unwrap();
        remove_stale_instructions(root.path()).unwrap();
        assert!(!left.exists());
        assert!(root.path().join("token").exists());
    }

    #[test]
    fn the_desktop_zsh_history_is_adopted_once_ahead_of_newer_commands() {
        let temp = tempfile::tempdir().unwrap();
        let (agent, desktop) = (temp.path().join("agent"), temp.path().join("desktop"));
        let current = agent.join("zsh/.zsh_history");
        adopt_zsh_history(&agent, &desktop).unwrap();
        assert!(!current.exists());
        std::fs::create_dir_all(desktop.join("zsh")).unwrap();
        // zsh histories are bytes, not UTF-8.
        std::fs::write(desktop.join("zsh/.zsh_history"), b"old \x83\xff").unwrap();
        std::fs::create_dir_all(agent.join("zsh")).unwrap();
        std::fs::write(&current, b"new\n").unwrap();
        adopt_zsh_history(&agent, &desktop).unwrap();
        assert_eq!(std::fs::read(&current).unwrap(), b"old \x83\xff\nnew\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&current).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Commands the user has since cleared stay cleared.
        std::fs::write(&current, b"").unwrap();
        adopt_zsh_history(&agent, &desktop).unwrap();
        assert_eq!(std::fs::read(&current).unwrap(), b"");
        assert!(desktop.join("zsh/.zsh_history").exists());
    }

    #[test]
    fn a_launch_finds_its_workspace_by_uid_and_refuses_a_shared_name() {
        let row = |uid: &str, name: &str| {
            serde_json::json!({
                "workspace_uid": uid, "name": name, "abbrev": "F", "color": "blue",
                "dir": "/fixture", "tabs": [],
            })
        };
        let file: WorkspacesFile = serde_json::from_value(serde_json::json!({
            "active_workspace": 0,
            "workspaces": [row("one", "Shared"), row("two", "Shared"), row("three", "Own")],
        }))
        .unwrap();
        let found = |id| {
            launch_workspace(&file, id).map(|row| row.and_then(|row| row.workspace_uid.clone()))
        };
        assert_eq!(found("two").unwrap().as_deref(), Some("two"));
        assert_eq!(found("Own").unwrap().as_deref(), Some("three"));
        assert_eq!(found("Unknown").unwrap(), None);
        assert!(found("Shared").unwrap_err().contains("Two workspaces"));
    }

    #[test]
    fn ordinary_launches_keep_the_existing_terminal_recipe() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        let service = GitTermAgentService::new("test".into()).with_health(root);
        let saved = root.join("saved");
        std::fs::create_dir(&saved).unwrap();
        let missing = root.join("missing");
        let extra = vec![("FIXTURE".into(), "present".into())];
        for (route, input, expected, command) in [
            ("new tab", &saved, &saved, None),
            ("restore", &missing, &saved, Some("printf restore")),
            ("run", &saved, &saved, Some("printf run")),
            ("browser", &saved, &saved, None),
            ("restart", &saved, &saved, Some("printf restart")),
        ] {
            let mut request = StartSessionRequest {
                cwd: input.to_string_lossy().into_owned(),
                preparation: Some(TerminalPreparation {
                    fallback_cwd: Some(saved.to_string_lossy().into_owned()),
                    shell: Some(TerminalShell {
                        startup_command: command.map(str::to_owned),
                        shell: std::env::var("SHELL").ok(),
                        lang: std::env::var("LANG").ok(),
                        ..Default::default()
                    }),
                }),
                ..Default::default()
            };
            select_cwd(&mut request).unwrap();
            let mut launch = AgentSessionLaunch {
                kind: "shell".into(),
                cwd: request.cwd,
                command: vec![],
                env: extra.clone(),
                cols: 80,
                rows: 24,
                adopt_codex_session_id: None,
                local_browser: route == "browser",
                ensure_workspace_docs: false,
                preparation: request.preparation,
            };
            assert!(service
                .prepare_desktop_shell("fixture", &mut launch)
                .unwrap()
                .is_none());
            let old = terminal_command(
                expected,
                command,
                &[("FIXTURE", "present")],
                root,
                gitterm_browser::browser_mcp::configure_browser_command,
            );
            assert_eq!(Path::new(&launch.cwd), old.cwd, "{route}");
            assert_eq!(
                launch.command,
                std::iter::once(old.program)
                    .chain(old.args)
                    .collect::<Vec<_>>(),
                "{route}"
            );
            assert_eq!(
                launch
                    .env
                    .into_iter()
                    .collect::<std::collections::HashMap<_, _>>(),
                old.env,
                "{route}"
            );
        }
    }
}
