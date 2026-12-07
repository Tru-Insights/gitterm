//! GPUI's test platform only: no native window, filesystem catalog or GUI launch.
use super::*;
use gitterm_core::{park::Key, work::catalog::ExistingWorkStatus};
use gpui::{TestAppContext, VisualTestContext};
use gpui_component::Root;
use std::{cell::RefCell, rc::Rc};

type Outcomes = Rc<RefCell<Vec<WorkspaceSheetOutcome>>>;

fn fixture(
    cx: &mut TestAppContext,
    draft: NewWorkSheet,
    existing: Vec<ExistingWork>,
) -> (Entity<WorkspaceSheet>, &mut VisualTestContext, Outcomes) {
    cx.background_executor.allow_parking();
    cx.update(gpui_component::init);
    let outcomes = Outcomes::default();
    let mut sheet = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| {
            WorkspaceSheet::new(draft, existing, Some("/fixture/home".into()), window, cx)
        });
        sheet = Some(view.clone());
        let sink = outcomes.clone();
        cx.subscribe(&view, move |_, _, event: &WorkspaceSheetOutcome, _| {
            sink.borrow_mut().push(event.clone());
        })
        .detach();
        Root::new(view, window, cx)
    });
    cx.update(|window, cx| {
        _ = window.draw(cx);
    });
    cx.run_until_parked();
    (sheet.unwrap(), cx, outcomes)
}

fn name(view: &Entity<WorkspaceSheet>, value: &str, cx: &mut VisualTestContext) {
    view.update_in(cx, |view, window, cx| {
        view.name.update(cx, |input, cx| {
            input.replace_all(value.to_owned(), window, cx)
        });
    });
    cx.run_until_parked();
}

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| {
        _ = window.draw(cx);
    });
    cx.run_until_parked();
}

fn click(selector: &'static str, cx: &mut VisualTestContext) {
    draw(cx);
    let bounds = cx.debug_bounds(selector).expect("visible sheet control");
    cx.simulate_click(bounds.center(), gpui::Modifiers::none());
    draw(cx);
}

#[gpui::test]
fn validation_messages_and_order_match_iced(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (view, cx, outcomes) = fixture(cx, NewWorkSheet::default(), vec![]);
    cx.simulate_keystrokes("enter");
    cx.read(|cx| {
        assert_eq!(
            view.read(cx).draft().error.as_deref(),
            Some("Name the work, for example \"Cloud migration\".")
        );
    });
    assert!(outcomes.borrow().is_empty());
    name(&view, " Cloud   migration ", cx);
    view.update(cx, |view, cx| {
        assert_eq!(view.sheet.error, None);
        view.sheet.decisions_repo = Some("/fixture/other".into());
        view.submit(cx);
    });
    cx.read(|cx| {
        assert_eq!(
            view.read(cx).draft().error.as_deref(),
            Some("The decisions repo /fixture/other is not one of the starting repos.")
        )
    });
    assert!(outcomes.borrow().is_empty());
    name(&view, "   ", cx);
    view.update(cx, |view, cx| view.submit(cx));
    cx.read(|cx| {
        assert_eq!(
            view.read(cx).draft().error.as_deref(),
            Some("Name the work, for example \"Cloud migration\".")
        )
    });
}

#[gpui::test]
fn enter_emits_normalized_create_with_core_start(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let repos = vec![PathBuf::from("/fixture/web"), PathBuf::from("/fixture/api")];
    let expected = WorkStart::new(repos.clone(), Some(repos[1].clone())).unwrap();
    let (view, cx, outcomes) = fixture(
        cx,
        NewWorkSheet {
            repos,
            decisions_repo: expected.decisions_repo.clone(),
            ..Default::default()
        },
        vec![],
    );
    name(&view, "  Cloud \t migration  ", cx);
    cx.simulate_keystrokes("enter");
    assert_eq!(
        *outcomes.borrow(),
        vec![WorkspaceSheetOutcome::Create {
            name: "Cloud migration".into(),
            start: expected
        }]
    );
}

#[gpui::test]
fn matches_and_duplicate_label_follow_core_catalog(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    use ExistingWorkStatus::*;
    let work = [
        ("Cloud done", Done),
        ("Cloud parked", Parked),
        ("Cloud open", Open),
        ("Cloud open second", Open),
        ("Cloud older parked", Parked),
        ("Cloud oldest parked", Parked),
        ("Other", Open),
    ]
    .into_iter()
    .map(|(name, status)| ExistingWork {
        machine: gitterm_core::workspace::LOCAL_GROUP.into(),
        name: name.into(),
        status,
        action: None,
    })
    .collect();
    let (view, cx, _) = fixture(cx, NewWorkSheet::default(), work);
    cx.read(|cx| {
        let sheet = view.read(cx);
        assert_eq!(
            sheet.matching_work(),
            existing_work_matches(&sheet.existing, "")
                .into_iter()
                .filter(|row| row.status != Done)
                .collect::<Vec<_>>()
        );
        assert!(sheet.matching_work().iter().all(|item| item.status != Done));
        assert_eq!(sheet.create_label(), "Create workspace");
    });
    name(&view, "cLoUd", cx);
    cx.read(|cx| {
        let sheet = view.read(cx);
        assert_eq!(
            sheet.matching_work(),
            existing_work_matches(&sheet.existing, "cLoUd")
                .into_iter()
                .filter(|row| row.status != Done)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            sheet
                .matching_work()
                .iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            [
                "Cloud open",
                "Cloud open second",
                "Cloud parked",
                "Cloud older parked",
                "Cloud oldest parked"
            ]
        );
    });
    name(&view, " cloud   done ", cx);
    cx.read(|cx| assert!(view.read(cx).matching_work().is_empty()));
    click("workspace-sheet-show-done", cx);
    cx.read(|cx| {
        assert_eq!(view.read(cx).matching_work()[0].status, Done);
        assert_eq!(view.read(cx).create_label(), "Create another");
    });
    cx.simulate_keystrokes("enter");
}

#[gpui::test]
fn emits_each_existing_identity_and_cancel(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let key = Key {
        name: "Cloud migration".into(),
        dir: "/fixture/work".into(),
    };
    let actions = [
        ExistingWorkAction::Switch(42),
        ExistingWorkAction::Resume(key.clone()),
        ExistingWorkAction::Reopen(key),
    ];
    let work = actions
        .iter()
        .enumerate()
        .map(|(index, action)| ExistingWork {
            machine: gitterm_core::workspace::LOCAL_GROUP.into(),
            name: format!("Cloud {index}"),
            status: [
                ExistingWorkStatus::Open,
                ExistingWorkStatus::Parked,
                ExistingWorkStatus::Done,
            ][index],
            action: Some(action.clone()),
        })
        .collect();
    let (_, cx, outcomes) = fixture(
        cx,
        NewWorkSheet {
            name: "Cloud".into(),
            ..Default::default()
        },
        work,
    );
    click("workspace-sheet-show-done", cx);
    for selector in [
        "workspace-sheet-existing-0",
        "workspace-sheet-existing-1",
        "workspace-sheet-existing-2",
    ] {
        click(selector, cx);
    }
    click("workspace-sheet-cancel", cx);
    assert_eq!(
        *outcomes.borrow(),
        actions
            .into_iter()
            .map(|id| WorkspaceSheetOutcome::OpenExisting { id })
            .chain([WorkspaceSheetOutcome::Cancel])
            .collect::<Vec<_>>()
    );
}

#[gpui::test]
fn rendered_create_and_repo_controls_emit_outcomes(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let repo = PathBuf::from("/fixture/home/web");
    let (view, cx, outcomes) = fixture(
        cx,
        NewWorkSheet {
            recent: vec![repo.clone()],
            ..Default::default()
        },
        vec![],
    );
    click("workspace-sheet-create", cx);
    assert!(outcomes.borrow().is_empty());
    name(&view, "Cloud migration", cx);
    click("workspace-sheet-recent-0", cx);
    cx.read(|cx| {
        assert_eq!(
            view.read(cx).sheet.repos.as_slice(),
            std::slice::from_ref(&repo)
        )
    });
    click("workspace-sheet-remove-0", cx);
    cx.read(|cx| assert!(view.read(cx).sheet.repos.is_empty()));
    click("workspace-sheet-add-repo", cx);
    assert_eq!(
        *outcomes.borrow(),
        [WorkspaceSheetOutcome::PickFolder {
            purpose: FolderPickerPurpose::NewWork
        }]
    );
    view.update_in(cx, |view, window, cx| {
        view.folder_picker_finished(Some(repo.clone()), window, cx)
    });
    click("workspace-sheet-create", cx);
    assert_eq!(
        outcomes.borrow().last(),
        Some(&WorkspaceSheetOutcome::Create {
            name: "Cloud migration".into(),
            start: WorkStart::new(vec![repo], None).unwrap()
        })
    );
}

#[gpui::test]
fn card_keeps_iced_width_padding_and_control_order_in_both_themes(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (view, cx, _) = fixture(
        cx,
        NewWorkSheet {
            name: "Cloud migration".into(),
            recent: vec!["/fixture/repo".into()],
            ..Default::default()
        },
        vec![],
    );
    for dark in [true, false] {
        cx.update(|window, cx| crate::theme::apply(dark, Some(window), cx));
        draw(cx);
        let card = cx.debug_bounds("workspace-sheet-card").unwrap();
        let name = cx.debug_bounds("workspace-sheet-name").unwrap();
        let add = cx.debug_bounds("workspace-sheet-add-repo").unwrap();
        let recent = cx.debug_bounds("workspace-sheet-recent-0").unwrap();
        let cancel = cx.debug_bounds("workspace-sheet-cancel").unwrap();
        let create = cx.debug_bounds("workspace-sheet-create").unwrap();
        assert_eq!(card.size.width, px(568.));
        // Iced's 520px content with 24px padding, border drawn inside.
        assert_eq!(name.size.width, px(520.));
        assert_eq!(name.left() - card.left(), px(24.));
        assert!(name.top() < add.top() && add.top() < recent.top() && recent.top() < cancel.top());
        assert!(cancel.right() < create.left());
    }
    view.update_in(cx, |view, window, cx| {
        view.add_repo("/fixture/repo".into(), window, cx)
    });
    draw(cx);
    let decisions = cx.debug_bounds("workspace-sheet-decisions").unwrap();
    let create = cx.debug_bounds("workspace-sheet-create").unwrap();
    assert!(decisions.bottom() < create.top());
}

#[gpui::test]
fn escape_cancels_with_name_focused(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (view, cx, outcomes) = fixture(cx, NewWorkSheet::default(), vec![]);
    name(&view, "Unsubmitted draft", cx);
    cx.simulate_keystrokes("escape");
    assert_eq!(*outcomes.borrow(), vec![WorkspaceSheetOutcome::Cancel]);
}

#[gpui::test]
fn picker_preserves_draft_and_owns_enter_escape_until_finished(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (view, cx, outcomes) = fixture(cx, NewWorkSheet::default(), vec![]);
    name(&view, "Cloud migration", cx);
    view.update(cx, |view, cx| view.browse(cx));
    cx.simulate_keystrokes("enter escape");
    view.update(cx, |view, cx| view.browse(cx));
    assert_eq!(
        *outcomes.borrow(),
        vec![WorkspaceSheetOutcome::PickFolder {
            purpose: FolderPickerPurpose::NewWork
        }]
    );
    view.update_in(cx, |view, window, cx| {
        view.folder_picker_finished(None, window, cx)
    });
    cx.read(|cx| assert_eq!(view.read(cx).draft().name, "Cloud migration"));
    view.update(cx, |view, cx| view.browse(cx));
    view.update_in(cx, |view, window, cx| {
        view.folder_picker_finished(Some("/fixture/repo".into()), window, cx)
    });
    cx.read(|cx| {
        assert_eq!(
            view.read(cx).draft().repos,
            [PathBuf::from("/fixture/repo")]
        )
    });
    cx.simulate_keystrokes("escape");
    assert_eq!(
        outcomes.borrow().last(),
        Some(&WorkspaceSheetOutcome::Cancel)
    );
}

#[gpui::test]
fn repo_shortcuts_add_remove_and_decisions_use_core_rules(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let recent = (0..8)
        .map(|index| PathBuf::from(format!("/fixture/home/repo-{index}")))
        .collect::<Vec<_>>();
    let (view, cx, _) = fixture(
        cx,
        NewWorkSheet {
            recent: recent.clone(),
            ..Default::default()
        },
        vec![],
    );
    view.update_in(cx, |view, window, cx| {
        assert_eq!(view.sheet.recent_shortcuts().len(), 5);
        view.add_repo(recent[0].clone(), window, cx);
        view.add_repo(recent[0].clone(), window, cx);
        view.add_repo(recent[1].clone(), window, cx);
        assert_eq!(view.sheet.repos, recent[..2]);
        assert_eq!(
            view.sheet.recent_shortcuts(),
            recent[2..7].iter().collect::<Vec<_>>()
        );
        let choices = decisions_choices(&view.sheet, view.home.as_deref());
        assert_eq!(
            choices
                .iter()
                .map(|choice| choice.label.as_ref())
                .collect::<Vec<_>>(),
            ["None", "repo-0 · ~/repo-0", "repo-1 · ~/repo-1"]
        );
        view.decisions.update(cx, |_, cx| {
            cx.emit(SelectEvent::<Vec<DecisionsChoice>>::Confirm(Some(Some(
                recent[1].clone(),
            ))))
        });
    });
    cx.run_until_parked();
    view.update_in(cx, |view, window, cx| {
        assert_eq!(view.sheet.decisions_repo, Some(recent[1].clone()));
        view.remove_repo(&recent[0], window, cx);
        assert_eq!(view.sheet.decisions_repo, Some(recent[1].clone()));
        view.remove_repo(&recent[1], window, cx);
        assert_eq!(view.sheet.decisions_repo, None);
        assert!(view.sheet.repos.is_empty());
    });
}

#[test]
fn tilde_display_respects_home_boundaries() {
    let home = Some(Path::new("/fixture/home"));
    assert_eq!(shown(Path::new("/fixture/home"), home), "~");
    assert_eq!(shown(Path::new("/fixture/home/repo"), home), "~/repo");
    assert_eq!(
        shown(Path::new("/fixture/home-other/repo"), home),
        "/fixture/home-other/repo"
    );
}

#[gpui::test]
fn gap7_new_work_sheet_tracks_configured_ui_font_size(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (sheet, cx, _) = fixture(cx, NewWorkSheet::default(), vec![]);
    let initial = cx
        .debug_bounds("workspace-sheet-title")
        .unwrap()
        .size
        .height;
    cx.update(|_, cx| {
        let mut fonts = crate::theme::font_sizes(cx);
        fonts.ui = 20.;
        crate::theme::set_font_sizes(fonts, cx);
    });
    sheet.update(cx, |_, cx| cx.notify());
    draw(cx);
    let enlarged = cx
        .debug_bounds("workspace-sheet-title")
        .unwrap()
        .size
        .height;
    assert!(
        enlarged > initial,
        "sheet title retained the constant UI font size"
    );
}

#[gpui::test]
fn full_list_scrolls_and_done_requires_toggle_even_when_searching(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    use gitterm_core::work::catalog::{ClosedWork, OpenWork, existing_work};
    let open: Vec<_> = (0..6)
        .map(|uid| OpenWork {
            machine: gitterm_core::workspace::LOCAL_GROUP,
            parked_at: None,
            uid,
            name: "Open",
            dir: "/open",
            chats: &[],
            claims_new_chats: false,
            running_park: false,
        })
        .collect();
    let chats = vec!["chat".into()];
    let closed = [
        ClosedWork {
            machine: "local",
            name: "Parked older",
            dir: "/older",
            chats: &chats,
            active: false,
            parked_at: Some("2026-11-01T00:00:00Z"),
            done_at: None,
        },
        ClosedWork {
            machine: "local",
            name: "Parked newest",
            dir: "/newest",
            chats: &chats,
            active: false,
            parked_at: Some("2026-11-03T00:00:00Z"),
            done_at: None,
        },
        ClosedWork {
            machine: "local",
            name: "Chatless parked",
            dir: "/empty",
            chats: &[],
            active: false,
            parked_at: Some("2026-11-02T00:00:00Z"),
            done_at: None,
        },
        ClosedWork {
            machine: "local",
            name: "Done",
            dir: "/done",
            chats: &[],
            active: false,
            parked_at: None,
            done_at: Some("2026-11-01T00:00:00Z"),
        },
    ];
    let (view, cx, outcomes) = fixture(cx, NewWorkSheet::default(), existing_work(&open, &closed));
    cx.read(|cx| {
        let rows = view.read(cx).matching_work();
        assert_eq!(rows.len(), 9);
        assert!(
            rows[..6]
                .iter()
                .all(|row| row.status == ExistingWorkStatus::Open)
        );
        assert_eq!(
            rows[6..]
                .iter()
                .map(|row| row.name.as_str())
                .collect::<Vec<_>>(),
            ["Parked newest", "Chatless parked", "Parked older"]
        );
    });
    let list = cx.debug_bounds("workspace-sheet-list").unwrap();
    assert!(list.size.height <= px(240.));
    let create = cx.debug_bounds("workspace-sheet-create").unwrap();
    assert!(list.bottom() < create.top());
    cx.simulate_event(gpui::ScrollEvent {
        position: list.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-400.))),
        ..Default::default()
    });
    draw(cx);
    let last = cx.debug_bounds("workspace-sheet-existing-8").unwrap();
    assert!(
        last.top() >= list.top() && last.bottom() <= list.bottom(),
        "last parked row is reachable by scrolling"
    );
    cx.simulate_event(gpui::ScrollEvent {
        position: list.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(400.))),
        ..Default::default()
    });
    draw(cx);
    click("workspace-sheet-show-done", cx);
    cx.read(|cx| assert_eq!(view.read(cx).matching_work().len(), 10));
    click("workspace-sheet-show-done", cx);
    name(&view, "done", cx);
    cx.read(|cx| assert!(view.read(cx).matching_work().is_empty()));
    click("workspace-sheet-show-done", cx);
    click("workspace-sheet-existing-0", cx);
    assert_eq!(
        outcomes.borrow().last(),
        Some(&WorkspaceSheetOutcome::OpenExisting {
            id: ExistingWorkAction::Reopen(Key {
                name: "Done".into(),
                dir: "/done".into()
            })
        })
    );
    name(&view, " Brand new work ", cx);
    cx.read(|cx| assert!(view.read(cx).matching_work().is_empty()));
    click("workspace-sheet-create", cx);
    assert_eq!(
        outcomes.borrow().last(),
        Some(&WorkspaceSheetOutcome::Create {
            name: "Brand new work".into(),
            start: WorkStart::default()
        })
    );
}

#[gpui::test]
fn sheet_resume_restores_saved_tabs_through_the_live_parked_action(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    cx.update(gpui_component::init);
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let desktop = root.join("desktop");
    let work = root.join("work");
    std::fs::create_dir(&desktop).unwrap();
    std::fs::create_dir(&work).unwrap();
    let mut workspaces: Vec<_> = (0..6)
        .map(|n| {
            serde_json::json!({
                "name": format!("Open {n}"), "abbrev":"O", "dir":work, "color":"blue", "tabs":[]
            })
        })
        .collect();
    let tabs = serde_json::json!([
        {"dir":work, "session_uid":"parked-first"},
        {"dir":work, "session_uid":"parked-second"}
    ]);
    workspaces.push(serde_json::json!({
        "name":"Parked tabs", "abbrev":"P", "dir":work, "color":"blue", "active":false,
        "chats":["owned-chat"], "tabs":tabs, "active_tab":1,
        "parked":{"note":"Keep these tabs", "parked_at":"2026-11-03T00:00:00Z"}
    }));
    for (name, chats, done_at) in [
        ("Chatless parked", vec![], None),
        ("Older parked", vec!["older-chat"], None),
        ("Done", vec![], Some("2026-11-01T00:00:00Z")),
    ] {
        workspaces.push(serde_json::json!({
            "name":name, "abbrev":"P", "dir":work, "color":"blue", "active":false,
            "chats":chats, "tabs":[], "done_at":done_at,
            "parked":{"note":"", "parked_at":"2026-11-01T00:00:00Z"}
        }));
    }
    std::fs::write(
        desktop.join("workspaces.json"),
        serde_json::to_vec(&serde_json::json!({
            "active_workspace":0, "workspaces":workspaces
        }))
        .unwrap(),
    )
    .unwrap();
    let live = gitterm_core::desktop_store::DesktopStore::open(&desktop).unwrap();
    cx.update(|cx| cx.set_global(crate::workspace_config::LiveWorkspaces(live.clone())));
    let mut store = crate::preview::tests::guarded_store(&root.join("preview"));
    store.iced = Some(crate::workspace_config::IcedCatalog::read(&desktop).unwrap());
    let model = crate::workspace_status::WorkspaceStatus::from_iced(store.iced.as_ref().unwrap());
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let owner = cx.new(|cx| crate::WorkspaceOwner::new(model, Some(store), cx));
        let data = Rc::new(crate::data::LocalData(owner.clone()));
        crate::Shell::with_owner(data, owner, &root.join("preview"), true, window, cx).unwrap()
    });
    draw(cx);
    click("pstrip-new-work", cx);
    let sheet = cx.read(|cx| shell.read(cx).new_work_sheet.clone().unwrap());
    cx.read(|cx| {
        let rows = sheet.read(cx).matching_work();
        assert_eq!(rows.len(), 9);
        assert!(
            rows[..6]
                .iter()
                .all(|row| row.status == ExistingWorkStatus::Open)
        );
        assert_eq!(rows[6].name, "Parked tabs");
        assert!(rows.iter().any(|row| row.name == "Chatless parked"));
    });
    click("workspace-sheet-show-done", cx);
    cx.read(|cx| assert_eq!(sheet.read(cx).matching_work().len(), 10));
    name(&sheet, "Parked tabs", cx);
    click("workspace-sheet-existing-0", cx);
    cx.read(|cx| {
        let shell = shell.read(cx);
        assert!(shell.new_work_sheet.is_none());
        let active = shell.active_workspace(cx).unwrap();
        let saved = shell.owner.read(cx).iced_workspace(active).unwrap();
        assert_eq!(saved.name, "Parked tabs");
        assert!(saved.active);
        assert!(saved.parked.is_none());
        assert_eq!(saved.active_tab, Some(1));
        assert_eq!(
            saved
                .tabs
                .iter()
                .filter_map(|tab| tab.session_uid.as_deref())
                .collect::<Vec<_>>(),
            ["parked-first", "parked-second"]
        );
        assert_eq!(
            shell
                .workspaces
                .iter()
                .find(|state| state.workspace.id == active)
                .unwrap()
                .sessions
                .len(),
            2
        );
    });
    live.drain().wait().unwrap();
}
