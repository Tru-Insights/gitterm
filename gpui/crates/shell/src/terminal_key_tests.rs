// Included in live_writes: the real Live restore path, with synthetic HOME/V6.
// Keep this regression on Live's normal session viewport, with no dock override.
#[gpui::test]
fn tru274_live_terminal_return_reaches_pty(cx: &mut TestAppContext) {
    if child("tru274_live_terminal_return_reaches_pty") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    golive10_workspace(
        &fixture,
        &git.repo,
        json!([{"dir":git.repo,"session_uid":"placeholder-terminal"}]),
        json!([]),
    );
    let (host, _) = golive19_start(&fixture, cx);
    let received = fixture._dir.path().join("received");
    let script = terminal_probe_script(&received, false);
    host.update(cx, |host, _| {
        host.terminal_spec_hook = Some(Box::new(move |spec| {
            spec.program = "/usr/bin/python3".into();
            spec.args = vec!["-u".into(), "-c".into(), script.clone()];
        }));
    });
    cx.update(crate::install_app_menus);
    let (shell, cx) = golive10_shell(&fixture, &host, cx);
    cx.update(|window, cx| {
        window.replace_root(cx, |window, cx| {
            gpui_component::Root::new(shell.clone(), window, cx)
        });
    });
    terminal_key_wait(cx, |_| received.exists());
    shell.update_in(cx, |shell, window, cx| {
        let session = shell.active(cx).sessions[0].id;
        shell.select_session_id(session, window, cx);
    });
    queue_draw(cx);
    cx.simulate_keystrokes("x enter");
    terminal_key_wait(cx, |_| std::fs::read(&received).unwrap().len() >= 2);
    assert_eq!(std::fs::read(&received).unwrap(), b"x\r");
    golive19_stop(&shell, cx);
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn tru274_live_terminal_keys_with_chat(cx: &mut TestAppContext) {
    if !child("tru274_live_terminal_keys_with_chat") {
        terminal_keys_case(false, true, false, cx);
    }
}

#[gpui::test]
fn tru274_live_terminal_application_cursor_keys_reach_pty(cx: &mut TestAppContext) {
    if !child("tru274_live_terminal_application_cursor_keys_reach_pty") {
        terminal_keys_case(true, true, false, cx);
    }
}

#[gpui::test]
fn tru274_live_terminal_bottom_keys_with_chat(cx: &mut TestAppContext) {
    if !child("tru274_live_terminal_bottom_keys_with_chat") {
        terminal_keys_case(false, false, false, cx);
    }
}

#[gpui::test]
fn tru274_live_terminal_clipboard_paste_reaches_tab_and_bottom_ptys(cx: &mut TestAppContext) {
    if !child("tru274_live_terminal_clipboard_paste_reaches_tab_and_bottom_ptys") {
        terminal_keys_case(false, true, true, cx);
    }
}

#[gpui::test]
fn tru274_live_terminal_context_paste_reaches_bottom_panel_pty(cx: &mut TestAppContext) {
    if !child("tru274_live_terminal_context_paste_reaches_bottom_panel_pty") {
        terminal_keys_case(false, false, true, cx);
    }
}

fn terminal_keys_case(
    app_cursor: bool,
    split: bool,
    exercise_paste: bool,
    cx: &mut TestAppContext,
) {
    use gpui_component::dock::DockLayout;
    use std::os::unix::fs::PermissionsExt as _;

    let _cleanup = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    golive10_workspace(
        &fixture,
        &git.repo,
        json!([
            {"dir":git.repo,"session_uid":"placeholder-terminal"},
            {"dir":git.repo,"tab_kind":"agent","session_uid":"placeholder-chat",
                "agent_config":{"backend":"claude","model":"default"}}
        ]),
        json!([{"dir":git.repo,"session_uid":"placeholder-bottom"}]),
    );
    let (host, _) = golive19_start(&fixture, cx);
    let probes = Rc::new(RefCell::new(Vec::new()));
    let captured = probes.clone();
    let probe_root = fixture._dir.path().to_owned();
    host.update(cx, |host, _| {
        host.terminal_spec_hook = Some(Box::new(move |spec| {
            let received = probe_root.join(format!("received-{}", captured.borrow().len()));
            let script = terminal_probe_script(&received, app_cursor);
            captured.borrow_mut().push(received);
            spec.program = "/usr/bin/python3".into();
            spec.args = vec!["-u".into(), "-c".into(), script];
        }));
    });
    cx.update(crate::install_app_menus);
    let (shell, cx) = golive10_shell(&fixture, &host, cx);
    cx.update(|window, cx| {
        window.replace_root(cx, |window, cx| {
            gpui_component::Root::new(shell.clone(), window, cx)
        });
    });
    cx.simulate_resize(gpui::size(gpui::px(1500.), gpui::px(900.)));
    let (terminals, chat, chat_id) = shell.update_in(cx, |shell, window, cx| {
        // In addition to the normal Live viewport regression above, use the
        // shell's existing split-dock fixture to stress sibling key contexts.
        shell.dock_fixture = split;
        let state = shell.active(cx);
        let bottom = crate::bottom_pane_ids(state, cx);
        let mut terminals: Vec<_> = state
            .panes
            .iter()
            .filter_map(|(id, pane)| {
                let crate::pane::PaneContent::Terminal(view) = &pane.read(cx).content else {
                    return None;
                };
                Some((bottom.contains(id), pane.clone(), view.clone()))
            })
            .collect();
        terminals.sort_by_key(|(bottom, _, _)| *bottom);
        assert_eq!(terminals.len(), 2);
        assert!(!terminals[0].0 && terminals[1].0);
        let chat_pane = state
            .panes
            .values()
            .find(|pane| {
                matches!(
                    pane.read(cx).content,
                    crate::pane::PaneContent::PreviewChat(_)
                )
            })
            .unwrap()
            .clone();
        let crate::pane::PaneContent::PreviewChat(chat) = &chat_pane.read(cx).content else {
            unreachable!();
        };
        let chat = chat.clone();
        let chat_id = state
            .sessions
            .iter()
            .find(|session| session.kind == crate::data::SessionKind::Chat)
            .unwrap()
            .id;
        // Mount the real composer beside the main terminal, plus the restored
        // bottom terminal: bindings from all three surfaces share this window.
        if split {
            state.dock.update(cx, |dock, cx| {
                dock.set_center(
                    DockLayout::h_split()
                        .child(
                            DockLayout::tabs()
                                .panel_view(crate::panel_handle(terminals[0].1.clone()), cx),
                            None,
                        )
                        .child(
                            DockLayout::tabs().panel_view(crate::panel_handle(chat_pane), cx),
                            None,
                        ),
                    window,
                    cx,
                );
            });
        }
        (terminals, chat, chat_id)
    });
    if !split {
        // Match Live's normal viewport: chat in the main session, terminal in
        // the bottom panel. Do not replace its dock layout or content host.
        shell.update_in(cx, |shell, window, cx| {
            shell.select_session_id(chat_id, window, cx);
            if !shell.active(cx).store.regions.bottom_visible {
                shell.open_bottom_terminal(window, cx);
            }
        });
    }
    queue_draw(cx);
    assert!(
        cx.debug_bounds("composer-input").is_some(),
        "composer must be mounted beside the terminal"
    );
    terminal_key_wait(cx, |cx| {
        terminals.iter().all(|(_, pane, _)| {
            pane.read_with(cx, |pane, _| {
                pane.terminal_title.as_deref() == Some("placeholder-ready")
            })
        })
    });
    assert_eq!(probes.borrow().len(), 2);

    for (bottom, pane, view) in &terminals {
        if !split && !bottom {
            continue;
        }
        cx.update(|window, cx| view.read(cx).focus_handle().clone().focus(window, cx));
        queue_draw(cx);
        cx.update(|window, cx| assert!(view.read(cx).focus_handle().is_focused(window)));
        if exercise_paste {
            assert!(
                !cx.read(gitterm_terminal::InputGate::blocked),
                "terminal paste gate unexpectedly closed"
            );
            let paste = "paste-placeholder";
            cx.update(|_, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(paste.to_owned()))
            });
            assert_eq!(
                cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text())),
                Some(paste.to_owned())
            );
            let before: Vec<_> = probes
                .borrow()
                .iter()
                .map(|path| std::fs::read(path).unwrap())
                .collect();
            cx.simulate_keystrokes("cmd-v");
            terminal_key_wait(cx, |_| {
                probes.borrow().iter().zip(&before).any(|(path, before)| {
                    std::fs::read(path).unwrap().len() >= before.len() + paste.len()
                })
            });
            let index = probes
                .borrow()
                .iter()
                .zip(&before)
                .position(|(path, before)| std::fs::read(path).unwrap().len() > before.len())
                .unwrap();
            assert_eq!(
                index,
                usize::from(!*bottom),
                "paste targeted wrong terminal"
            );
            let mut expected = before[index].clone();
            expected.extend_from_slice(paste.as_bytes());
            assert_eq!(std::fs::read(&probes.borrow()[index]).unwrap(), expected);

            let context_paste = "context-paste-placeholder";
            cx.update(|_, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(context_paste.to_owned()))
            });
            if *bottom && !split {
                let pane_id = cx.read(|cx| pane.read(cx).id.clone());
                let pane_selector = Box::leak(pane_id.into_boxed_str());
                let bounds = cx
                    .debug_bounds(pane_selector)
                    .expect("bottom terminal surface");
                cx.simulate_mouse_down(
                    bounds.center(),
                    gpui::MouseButton::Right,
                    gpui::Modifiers::none(),
                );
                cx.simulate_mouse_up(
                    bounds.center(),
                    gpui::MouseButton::Right,
                    gpui::Modifiers::none(),
                );
                queue_draw(cx);
                cx.simulate_keystrokes("down enter");
                queue_draw(cx);
                expected.extend_from_slice(context_paste.as_bytes());
                terminal_key_wait(cx, |_| {
                    std::fs::read(&probes.borrow()[index]).unwrap().len() >= expected.len()
                });
                assert_eq!(std::fs::read(&probes.borrow()[index]).unwrap(), expected);
            }
        }
        let before: Vec<_> = probes
            .borrow()
            .iter()
            .map(|path| std::fs::read(path).unwrap())
            .collect();
        cx.simulate_keystrokes("x enter");
        terminal_key_wait(cx, |_| {
            probes
                .borrow()
                .iter()
                .zip(&before)
                .any(|(path, before)| std::fs::read(path).unwrap().len() >= before.len() + 2)
        });
        let index = probes
            .borrow()
            .iter()
            .zip(&before)
            .position(|(path, before)| std::fs::read(path).unwrap().len() > before.len())
            .unwrap();
        let path = probes.borrow()[index].clone();
        let mut expected = before[index].clone();
        expected.extend_from_slice(b"x\r");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            expected,
            "Return, bottom={bottom}"
        );
        // Iced src/main.rs forwards terminal Write unchanged. Its iced_term
        // bindings.rs sends these bytes (normal and APP_CURSOR arrow modes).
        for (key, bytes) in [
            ("tab", b"\t".as_slice()),
            ("backspace", b"\x7f"),
            ("up", if app_cursor { b"\x1bOA" } else { b"\x1b[A" }),
            ("down", if app_cursor { b"\x1bOB" } else { b"\x1b[B" }),
            ("ctrl-c", b"\x03"),
            ("ctrl-d", b"\x04"),
            ("shift-enter", b"\r"),
            ("shift-tab", b"\x1b[Z"),
        ] {
            cx.simulate_keystrokes(key);
            expected.extend_from_slice(bytes);
            terminal_key_wait(cx, |_| {
                std::fs::read(&path).unwrap().len() >= expected.len()
            });
            assert_eq!(
                std::fs::read(&path).unwrap(),
                expected,
                "{key}, bottom={bottom}"
            );
        }
        for (other, path) in probes.borrow().iter().enumerate() {
            if other != index {
                assert_eq!(
                    std::fs::read(path).unwrap(),
                    before[other],
                    "input leaked to other terminal"
                );
            }
        }
        // Iced's Find menu targets the main terminal even with a bottom
        // terminal focused (Shell::menu_terminal); exercise its Input there.
        if !bottom {
            // The terminal's real editable Find Input must retain Enter-to-search.
            cx.simulate_keystrokes("cmd-f");
            queue_draw(cx);
            cx.simulate_input("placeholder");
            cx.simulate_keystrokes("enter");
            view.read_with(cx, |view, _| {
                assert!(view.is_find_open(), "Find must be open");
                assert_eq!(view.find_query(), "placeholder", "Find must own typing");
                assert!(
                    view.backend()
                        .get_all_text()
                        .unwrap()
                        .contains("placeholder match"),
                    "Find fixture text"
                );
            });
            terminal_key_wait(cx, |cx| {
                view.read_with(cx, |view, _| {
                    view.is_find_open() && view.backend().renderable_content().find_match.is_some()
                })
            });
            assert_eq!(std::fs::read(&path).unwrap(), expected);
            cx.simulate_keystrokes("escape");
            queue_draw(cx);
        }
    }

    // Exercise delivery, not only the composer's local key listener. Only a
    // synthetic stream-json executable runs; no installed provider is invoked.
    let program = fixture._dir.path().join("placeholder-chat-harness");
    std::fs::write(&program, include_str!("busy_queue_harness.py")).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    chat.update_in(cx, |chat, window, cx| {
        crate::chat::queue_fixture::start(
            chat,
            fixture.roots.clone(),
            &program,
            vec![],
            window,
            cx,
        );
    });
    terminal_key_wait(cx, |cx| chat.read_with(cx, |chat, _| chat.runtime_ready()));
    let composer = chat.read_with(cx, |chat, _| chat.test_view());
    cx.update(|window, cx| {
        composer
            .read(cx)
            .composer_focus_handle(cx)
            .focus(window, cx)
    });
    queue_draw(cx);
    cx.simulate_input("placeholder message");
    cx.simulate_keystrokes("enter");
    terminal_key_wait(cx, |_| git.repo.join("queue-user-0.json").exists());
    let sent: serde_json::Value =
        serde_json::from_slice(&std::fs::read(git.repo.join("queue-user-0.json")).unwrap())
            .unwrap();
    assert_eq!(
        sent["message"]["content"],
        json!([{ "type": "text", "text": "placeholder message" }])
    );
    let before: Vec<_> = probes
        .borrow()
        .iter()
        .map(|path| std::fs::read(path).unwrap())
        .collect();
    // Enter in the file viewer keeps the displayed document and never reaches
    // the covered terminal. This uses the headless content host, not WebKit.
    let file = git.repo.join("placeholder.txt");
    std::fs::write(&file, "placeholder document").unwrap();
    let workspace = shell.read_with(cx, |shell, cx| shell.active(cx).workspace.id);
    shell.update_in(cx, |shell, window, cx| {
        shell.open_file_viewer(
            &crate::FileOpen {
                workspace,
                path: file.clone(),
                changed: None,
                from_files: true,
            },
            window,
            cx,
        );
    });
    terminal_key_wait(cx, |cx| {
        shell.read_with(cx, |shell, cx| {
            shell
                .content
                .read(cx)
                .displayed_text(&git.repo, Path::new("placeholder.txt"))
                == Some("placeholder document")
        })
    });
    let selected = shell.read_with(cx, |shell, cx| shell.content.read(cx).selected.clone());
    assert!(selected.is_some());
    cx.simulate_keystrokes("enter");
    queue_draw(cx);
    assert_eq!(
        shell.read_with(cx, |shell, cx| shell.content.read(cx).selected.clone()),
        selected
    );
    shell.update_in(cx, |shell, window, cx| {
        shell.close_file_viewer(workspace, window, cx)
    });

    terminal_key_wait(cx, |cx| {
        shell.read_with(cx, |shell, cx| !shell.owner.read(cx).workspace_save_pending)
    });
    shell.update_in(cx, |shell, window, cx| {
        shell.open_new_work_sheet(window, cx)
    });
    queue_draw(cx);
    if exercise_paste {
        cx.update(|_, cx| {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                "blocked-paste-placeholder".to_owned(),
            ))
        });
        let bottom = terminals.iter().find(|(bottom, _, _)| *bottom).unwrap();
        cx.update(|window, cx| bottom.2.read(cx).focus_handle().clone().focus(window, cx));
        queue_draw(cx);
        cx.simulate_keystrokes("cmd-v");
        std::thread::sleep(Duration::from_millis(250));
        queue_draw(cx);
        for (path, bytes) in probes.borrow().iter().zip(&before) {
            assert_eq!(
                std::fs::read(path).unwrap(),
                *bytes,
                "modal paste reached PTY"
            );
        }
        let name = cx
            .debug_bounds("workspace-sheet-name")
            .expect("new work name input");
        cx.simulate_click(name.center(), gpui::Modifiers::none());
        queue_draw(cx);
    }
    cx.simulate_keystrokes("enter");
    queue_draw(cx);
    shell.read_with(cx, |shell, cx| {
        assert_eq!(
            shell
                .new_work_sheet
                .as_ref()
                .unwrap()
                .read(cx)
                .draft()
                .error
                .as_deref(),
            Some("Name the work, for example \"Cloud migration\".")
        );
    });
    cx.simulate_keystrokes("escape");
    queue_draw(cx);
    assert!(shell.read_with(cx, |shell, _| shell.new_work_sheet.is_none()));
    let allowed_after_modal = if exercise_paste {
        let bottom = terminals.iter().find(|(bottom, _, _)| *bottom).unwrap();
        let index = usize::from(!bottom.0);
        let paste = "after-modal-placeholder";
        cx.update(|_, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(paste.to_owned())));
        cx.update(|window, cx| bottom.2.read(cx).focus_handle().clone().focus(window, cx));
        queue_draw(cx);
        cx.simulate_keystrokes("cmd-v");
        terminal_key_wait(cx, |_| {
            std::fs::read(&probes.borrow()[index]).unwrap().len()
                >= before[index].len() + paste.len()
        });
        let mut expected = before[index].clone();
        expected.extend_from_slice(paste.as_bytes());
        assert_eq!(std::fs::read(&probes.borrow()[index]).unwrap(), expected);
        Some((index, expected))
    } else {
        None
    };
    for (path, bytes) in probes.borrow().iter().zip(before) {
        let index = probes
            .borrow()
            .iter()
            .position(|candidate| candidate == path)
            .unwrap();
        let expected = allowed_after_modal
            .as_ref()
            .filter(|(paste_index, _)| *paste_index == index)
            .map_or(bytes, |(_, expected)| expected.clone());
        assert_eq!(
            std::fs::read(path).unwrap(),
            expected,
            "background PTY input"
        );
    }
    golive19_stop(&shell, cx);
    host.update(cx, |host, cx| host.quit(cx));
}

#[track_caller]
fn terminal_key_wait(
    cx: &mut gpui::VisualTestContext,
    mut done: impl FnMut(&mut gpui::VisualTestContext) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        cx.executor().advance_clock(Duration::from_millis(20));
        queue_draw(cx);
        if done(cx) {
            return;
        }
        assert!(Instant::now() < deadline, "terminal key fixture timed out");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn terminal_probe_script(received: &Path, app_cursor: bool) -> String {
    // Raw mode preserves bytes before the tty line discipline consumes them.
    // The idle timeout also ends a probe after a failed test assertion.
    let mode = if app_cursor { "h" } else { "l" };
    format!(
        "import os, tty, select\ntty.setraw(0)\nwith open({received:?}, 'ab', buffering=0) as output:\n os.write(1, b'placeholder match\\r\\n\\x1b[?1{mode}\\x1b]2;placeholder-ready\\x07')\n while select.select([0], [], [], 30)[0]:\n  data = os.read(0, 4096)\n  if not data: break\n  output.write(data)\n"
    )
}
