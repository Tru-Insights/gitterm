// Runs inside live_writes' subprocess harness: HOME and the absolute V6 root
// are synthetic before any GPUI/core service is constructed.
struct LiveFake {
    trace: tempfile::TempDir,

}
impl LiveFake {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let trace = tempfile::tempdir().unwrap();
        let bin = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        // Arm the TERM trap before announcing ready: tests stop the worker
        // as soon as ready exists, and a TERM that lands before the trap
        // kills the fake without leaving its term marker.
        let script = r#"#!/bin/sh
n=$(/usr/bin/find 'DIR' -name 'pid-*' | /usr/bin/wc -l | /usr/bin/tr -d ' ')
n=$((n + 1))
echo $$ > "DIR/pid-$n"
/usr/bin/env | /usr/bin/sort > "DIR/env-$n"
printf '%s\n' "$@" > "DIR/args-$n"
pwd -P > "DIR/pwd-$n"
[ "$1" = exec ] || trap 'echo term >> "DIR/term-'"$n"'"; exec /bin/sleep 60' TERM
printf ready > "DIR/ready-$n"
if [ "$1" = exec ]; then
  cat > "DIR/stdin-$n"
  echo '{"type":"thread.started","thread_id":"placeholder-thread"}'
  echo '{"type":"turn.started"}'
  echo '{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"Placeholder result"}}'
  echo '{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}'
  exit 0
fi
read -r placeholder
exec /bin/sleep 60
"#.replace("DIR", &trace.path().display().to_string());
        for name in ["claude", "codex", "codex-wrapper"] {
            let path = bin.join(name);
            std::fs::write(&path, &script).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Only this already isolated test subprocess changes PATH. Codex's
        // detected production environment now resolves the fake before all else.
        unsafe {
            std::env::set_var(
                "PATH",
                format!(
                    "{}:/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin",
                    bin.display()
                ),
            );
            std::env::set_var("SHELL", "/bin/zsh");
            std::env::remove_var("CODEX_HOME");
            std::env::remove_var("CLAUDE_CONFIG_DIR");
        }
        Self { trace }
    }

    fn file(&self, name: &str, run: usize) -> PathBuf {
        self.trace.path().join(format!("{name}-{run}"))
    }
    fn text(&self, name: &str, run: usize) -> String {
        std::fs::read_to_string(self.file(name, run)).unwrap()
    }
}

fn open_live_caller(
    fixture: &Fixture,
    git: &GitFixture,
    cx: &mut TestAppContext,
) -> (Chats, String) {
    let chats = Chats::new(fixture, cx);
    let workspace = req(
        json!({"name": "FX", "abbrev": "FX", "color": "blue", "dir": git.root, "repos": [git.repo], "tabs": []}),
    );
    chats.set_workspaces(vec![workspace], cx);
    let caller = chats.open_in(fixture, Some("placeholder-chat"), &git.repo, cx);
    (chats, caller)
}

fn w6a_fake() -> LiveFake {
    let fake = LiveFake::new();
    let bin = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".local/bin");
    for name in ["claude", "codex", "codex-wrapper"] {
        let path = bin.join(name);
        let script = std::fs::read_to_string(&path).unwrap().replace(
            "read -r placeholder\nexec /bin/sleep 60",
            "printf 'placeholder activity\n'\nexec /bin/sleep 20",
        );
        std::fs::write(path, script).unwrap();
    }
    fake
}



fn w6a_terminal_save(name: &str, quit: bool, cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child(name) { return; }
    cx.background_executor.allow_parking();
    let _fake = w6a_fake();
    let (fixture, git) = fixture();
    let tabs = if quit {
        json!([{"dir":git.repo,"session_uid":"placeholder-shell"}, {"dir":git.repo,"session_uid":"placeholder-pending-close"}])
    } else { json!([{"dir":git.repo,"session_uid":"placeholder-shell"}]) };
    golive10_workspace(&fixture, &git.repo, tabs, json!([]));
    let (config, _) = fixture.config();
    let lock = Arc::new(HostLock::acquire(&fixture.iced).unwrap());
    let desktop = crate::workspace_config::live_desktop_store(lock.clone()).unwrap();
    let services = Arc::new(ServiceContext::production(&fixture.iced, std::process::id().to_string()).unwrap().for_gpui_live());
    let host = cx.update(|cx| TaskHostOwner::start_live_for_test(config, lock, services, cx)).unwrap();
    cx.update(|cx| cx.set_global(crate::workspace_config::LiveWorkspaces(desktop.clone())));
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    let cwd = git.repo.join("placeholder-cwd");
    std::fs::create_dir(&cwd).unwrap();
    shell.update(vcx, |shell, cx| {
        let pane = shell.active(cx).panes[&crate::session_pane_id(shell.active(cx).active_session.unwrap())].clone();
        pane.update(cx, |pane, cx| { pane.terminal_directory_changed(&cwd, cx); cx.notify(); });
    });
    vcx.run_until_parked();
    if quit {
        desktop.try_edit_workspaces(|file| {
            file.workspaces[0].tabs.retain(|tab| tab.session_uid.as_deref() != Some("placeholder-pending-close"));
            Ok(())
        }).wait().unwrap();
        if fixture.iced.join("settings.json").is_file() { std::fs::remove_file(fixture.iced.join("settings.json")).unwrap(); }
        std::fs::create_dir(fixture.iced.join("settings.json")).unwrap();
        assert!(desktop.edit_settings(|settings| settings.theme = "light".into()).wait().is_err());
        std::fs::remove_dir(fixture.iced.join("settings.json")).unwrap();
        shell.read_with(vcx, |shell, cx| shell.save_remote_tabs_on_quit(cx)).detach();
    } else {
        vcx.executor().advance_clock(Duration::from_millis(1500));
    }
    wait_until(vcx, |_| {
        let file: gitterm_core::workspace_config::WorkspacesFile =
            serde_json::from_slice(&std::fs::read(fixture.iced.join("workspaces.json")).unwrap()).unwrap();
        file.workspaces[0].tabs[0].dir == cwd.display().to_string()
    });
    if quit {
        wait_until(vcx, |_| fixture.iced.join("settings.json").is_file());
        let settings: serde_json::Value = serde_json::from_slice(&std::fs::read(fixture.iced.join("settings.json")).unwrap()).unwrap();
        assert_eq!(settings["theme"], "light");
        let saved: gitterm_core::workspace_config::WorkspacesFile =
            serde_json::from_slice(&std::fs::read(fixture.iced.join("workspaces.json")).unwrap()).unwrap();
        assert_eq!(saved.workspaces[0].tabs.len(), 1, "quit must not resurrect the pending close");
    }
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn tru274_w6a_bg49_cwd_change_is_saved_after_debounce(cx: &mut TestAppContext) {
    w6a_terminal_save("tru274_w6a_bg49_cwd_change_is_saved_after_debounce", false, cx);
}

#[gpui::test]
fn tru274_w6a_bg112_quit_saves_local_cwd_and_retries_dirty_settings(cx: &mut TestAppContext) {
    w6a_terminal_save("tru274_w6a_bg112_quit_saves_local_cwd_and_retries_dirty_settings", true, cx);
}


#[gpui::test]
fn tru274_w6a_bg77_visible_task_rail_reads_unmanaged_worktrees(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru274_w6a_bg77_visible_task_rail_reads_unmanaged_worktrees") { return; }
    cx.background_executor.allow_parking();
    let _fake = w6a_fake();
    let (fixture, git) = fixture();
    super::git(&git.repo, &["worktree", "add", "-q", "-b", "placeholder-rail", git.worktree.to_str().unwrap()]);
    golive10_workspace(&fixture, &git.repo, json!([]), json!([]));
    let (host, _) = start(&fixture, cx);
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    let (_repo_root, _agent) = crate::repo_client::attach_fixture_scope(vcx, &git.repo, &[&git.worktree]);
    shell.update(vcx, |s, cx| s.show_task_rail(cx));
    vcx.run_until_parked();
    vcx.executor().advance_clock(Duration::from_secs(5));
    let selector: &'static str = Box::leak(format!("rail-Adopt-{}", git.worktree.display()).into_boxed_str());
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        vcx.run_until_parked();
        vcx.update(|window, cx| window.draw(cx).clear(cx));
        if vcx.debug_bounds(selector).is_some() { break; }
        assert!(Instant::now() < deadline, "unmanaged rail row was not shown");
        std::thread::sleep(Duration::from_millis(20));
    }
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn tru274_w6a_bg101_bottom_browser_caller_is_labelled_and_removed(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru274_w6a_bg101_bottom_browser_caller_is_labelled_and_removed") { return; }
    cx.background_executor.allow_parking();
    let _fake = w6a_fake();
    let (fixture, git) = fixture();
    golive10_workspace(&fixture, &git.repo, json!([{"dir":git.repo,"session_uid":"placeholder-main"}]), json!([{"dir":git.repo}]));
    let (host, _) = start(&fixture, cx);
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    shell.update(vcx, |s, cx| {
        let bottom = crate::bottom_pane_ids(s.active(cx), cx)[0].clone();
        let pane = s.active(cx).panes[&bottom].read(cx);
        let caller = format!("terminal-{}", pane.session.as_ref().unwrap().tab_id);
        let expected = format!("{} terminal", git.repo.file_name().unwrap().to_string_lossy());
        assert_eq!(s.browser_labels(cx).get(&caller), Some(&expected));
        let removed = s.workspaces[0].panes.remove(&bottom).unwrap();
        assert!(!s.browser_labels(cx).contains_key(&caller));
        // The next render still has the session and dock entry.
        s.workspaces[0].panes.insert(bottom, removed);
    });
    host.update(vcx, |host, cx| host.quit(cx));
}



#[gpui::test]
fn tru274_review_f1_quit_snapshot_survives_failed_write(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru274_review_f1_quit_snapshot_survives_failed_write") { return; }
    cx.background_executor.allow_parking();
    let _fake = w6a_fake();
    let (fixture, git) = fixture();
    golive10_workspace(&fixture, &git.repo, json!([{"dir":git.repo,"session_uid":"placeholder-shell"}]), json!([]));
    let (config, _) = fixture.config();
    let lock = Arc::new(HostLock::acquire(&fixture.iced).unwrap());
    let desktop = crate::workspace_config::live_desktop_store(lock.clone()).unwrap();
    let services = Arc::new(ServiceContext::production(&fixture.iced, "placeholder").unwrap().for_gpui_live());
    let host = cx.update(|cx| TaskHostOwner::start_live_for_test(config, lock, services, cx)).unwrap();
    cx.update(|cx| cx.set_global(crate::workspace_config::LiveWorkspaces(desktop.clone())));
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    let cwd = git.repo.join("placeholder-final-cwd");
    std::fs::create_dir(&cwd).unwrap();
    shell.update(vcx, |shell, cx| {
        let pane = shell.active(cx).panes[&crate::session_pane_id(shell.active(cx).active_session.unwrap())].clone();
        pane.update(cx, |pane, cx| pane.terminal_directory_changed(&cwd, cx));
    });
    let path = fixture.iced.join("workspaces.json");
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    let save = shell.read_with(vcx, |shell, cx| shell.save_remote_tabs_on_quit(cx));
    let (sent, received) = std::sync::mpsc::channel();
    vcx.background_executor.spawn(async move { save.await; sent.send(()).unwrap(); }).detach();
    wait_until(vcx, |_| received.try_recv().is_ok());
    std::fs::remove_dir(&path).unwrap();
    desktop.drain().wait().unwrap();
    let saved: gitterm_core::workspace_config::WorkspacesFile = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(saved.workspaces[0].tabs[0].dir, cwd.display().to_string());
    host.update(vcx, |host, cx| host.quit(cx));
}
