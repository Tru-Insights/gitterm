//! Build the desktop's ordinary shell on the host after the working directory
//! has been admitted. Worker launches continue to use their own recorder.
use std::path::Path;

use gitterm_core::{
    guidelines,
    remote::{launch::AgentSessionLaunch, protocol::v6::StartSessionRequest},
    task_host::command::terminal_command_for_desktop,
    workspace_config::WorkspacesFile,
};
use tonic::Status;

use super::GitTermAgentService;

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
        let workspace = document.as_ref().and_then(|file| {
            file.workspaces
                .iter()
                .find(|row| row.workspace_uid.as_deref() == Some(workspace_id))
                .or_else(|| {
                    let mut rows = file
                        .workspaces
                        .iter()
                        .filter(|row| row.name == workspace_id);
                    let row = rows.next()?;
                    rows.next().is_none().then_some(row)
                })
        });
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
                let instruction_root = root.join("terminal-instructions");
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
