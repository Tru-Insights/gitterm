//! Isolated process-launch benchmark for the Repo cutover.
use super::*;
use gitterm_core::work::summary::{BranchCandidate, Ownership, WorkSummary};

const MODES: [&str; 4] = ["work-idle", "work-edits", "git", "hidden"];

fn git(directory: &Path, args: &[&str]) {
    let output = Command::new("/usr/bin/git")
        .current_dir(directory)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "fixture git {args:?}: {output:?}");
}

pub(super) fn seed(root: &Path, roots: &Roots, scenario: &str) -> serde_json::Value {
    let mut repositories = Vec::new();
    let mut checkouts = Vec::new();
    let refresh = scenario == "repo-launch-work-refresh";
    for repo in 0..if refresh { 20 } else { 8 } {
        let directory = if repo == 0 {
            roots.checkout.clone()
        } else {
            root.join(format!("repo-{repo}"))
        };
        fs::create_dir_all(&directory).unwrap();
        git(&directory, &["init", "-qb", "main"]);
        git(
            &directory,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "fixture",
            ],
        );
        repositories.push(directory.clone());
        if !refresh {
            checkouts.push((directory.clone(), directory.clone()));
        }
        for branch in 0..if refresh {
            1
        } else if repo < 4 {
            12
        } else {
            11
        } {
            let path = root.join(format!("worktree-{repo}-{branch}"));
            git(
                &directory,
                &[
                    "worktree",
                    "add",
                    "-qb",
                    &format!("branch-{branch}"),
                    path.to_str().unwrap(),
                ],
            );
            checkouts.push((directory.clone(), path));
        }
    }
    assert_eq!(checkouts.len(), if refresh { 20 } else { 100 });
    fs::write(
        root.join("checkouts.json"),
        serde_json::to_vec(&checkouts).unwrap(),
    )
    .unwrap();
    let mut tabs = Vec::new();
    for index in 0..20 {
        let repo = &repositories[index % repositories.len()];
        let cwd = repo.join(format!("tab-{index}"));
        fs::create_dir(&cwd).unwrap();
        tabs.push(serde_json::json!({"dir": cwd, "repo_dir": repo, "session_uid": format!("fixture-tab-{index}"),
            "tab_kind":"agent", "agent_config":{"backend":"claude","model":"default"}}));
    }
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let executable = bin.join("git");
    fs::write(
        &executable,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nexec /usr/bin/git \"$@\"\n",
            gitterm_core::workers::shell_word(&root.join("git-launches").to_string_lossy())
        ),
    )
    .unwrap();
    fs::set_permissions(executable, fs::Permissions::from_mode(0o700)).unwrap();
    serde_json::json!({"name":"Fixture", "dir":roots.checkout, "repos":repositories, "tabs":tabs, "abbrev":"F", "color":"blue"})
}

#[test]
fn visible_refresh_branch_launch_budget() {
    let trace = run_audit("repo-launch-work-refresh");
    assert_clean(&trace);
    let launches = trace.git_launches.unwrap();
    // One `git status` per branch each 30 seconds, and room for two more passes.
    // Comparing with the base again each pass would double it (TRU-312).
    let bound = (180 / 30 + 2) * 20;
    eprintln!("Visible Work refresh used {launches} Git launches in three minutes (limit {bound})");
    assert!(
        launches > 0 && launches <= bound,
        "visible branch refresh: {launches} Git launches, limit {bound}"
    );
}

#[test]
#[ignore = "isolated launch measurement on the same fixture as the per-minute benchmark"]
fn repo_launches_on_tab_changes() {
    for mode in ["work-tab-open", "work-cd"] {
        let trace = run_audit(&format!("repo-launch-{mode}"));
        assert_clean(&trace);
        eprintln!(
            "Repo Git launches · {mode} · {}",
            trace.git_launches.unwrap()
        );
    }
}

#[test]
#[ignore = "one real minute per sidebar state following a settled warm-up"]
fn repo_launches_per_minute() {
    std::thread::scope(|scope| {
        let cases: Vec<_> = MODES
            .iter()
            .map(|mode| {
                scope.spawn(move || {
                    let trace = run_audit(&format!("repo-launch-{mode}"));
                    assert_clean(&trace);
                    let count = trace
                        .git_launches
                        .expect("benchmark did not report Git launches");
                    eprintln!("Repo Git launches/minute · {mode} · {count}");
                })
            })
            .collect();
        for case in cases {
            case.join().unwrap();
        }
    });
}

pub(super) fn measure(roots: &Roots, root: &Path, vault: &MemoryVault, scenario: &str) {
    phase("startup");
    let (mut cx, window) = mount(roots, prepare(roots, vault));
    phase("ordinary use");
    let mode = scenario.strip_prefix("repo-launch-").unwrap();
    let work = mode.starts_with("work");
    let refresh = mode == "work-refresh";
    let tab_change = matches!(mode, "work-tab-open" | "work-cd");
    let (shell, view) = window
        .update(&mut cx, |root, window, cx| {
            let shell = crate::dictation::shell_from_root(root.view(), cx);
            let view = shell.update(cx, |shell, cx| {
                shell.update_regions(
                    |regions| {
                        regions.sidebar_mode = if work || mode == "hidden" {
                            SidebarMode::Work
                        } else {
                            SidebarMode::Git
                        };
                        regions.sidebar_collapsed = mode == "hidden";
                    },
                    cx,
                );
                shell.ensure_work_sidebars(window, cx);
                shell.sync_work_watch(cx);
                shell.work_sidebars[&shell.active_workspace(cx).unwrap()].clone()
            });
            (shell, view)
        })
        .unwrap();
    let checkouts: Vec<(PathBuf, PathBuf)> =
        serde_json::from_slice(&fs::read(root.join("checkouts.json")).unwrap()).unwrap();
    let mut repos: Vec<_> = checkouts.iter().map(|(repo, _)| repo.clone()).collect();
    repos.sort_unstable();
    repos.dedup();
    let mut summary = WorkSummary {
        key_repos: repos,
        candidates: checkouts
            .into_iter()
            .map(|(repo, checkout)| BranchCandidate {
                repo: Some(repo),
                checkout,
                branch: None,
                ownership: Ownership::Edited,
                owner: "Fixture chat".into(),
                last: None,
                edits: 1,
                task: None,
            })
            .collect(),
        ..Default::default()
    };
    if work {
        wait_for("benchmark initial Work summary", || {
            cx.run_until_parked();
            cx.read(|cx| view.read(cx).initial_load_complete())
        });
        cx.update(|cx| {
            view.update(cx, |view, cx| {
                view.accept_fixture_summary(summary.clone(), cx)
            })
        });
        let expected = summary.candidates.len();
        wait_for("benchmark initial branch rows", || {
            cx.run_until_parked();
            cx.read(|cx| view.read(cx).fixture_branch_count() == expected)
        });
    }
    let count = || {
        fs::read_to_string(root.join("git-launches"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    if tab_change {
        let cd = mode == "work-cd";
        let store = cx.read(|cx| cx.global::<workspace_config::LiveWorkspaces>().0.clone());
        let folder = roots.checkout.join("new-cwd");
        fs::create_dir(&folder).unwrap();
        cx.run_until_parked();
        let before = count();
        if cd {
            cx.update(|cx| {
                shell.update(cx, |shell, cx| {
                    let state = shell.active(cx);
                    let session = state.active_session.unwrap();
                    state.panes[&session_pane_id(session)]
                        .update(cx, |pane, cx| pane.terminal_directory_changed(&folder, cx));
                })
            });
        }
        let ack = store
            .try_edit_workspaces(move |file| {
                let tabs = &mut file.workspaces[0].tabs;
                if cd {
                    tabs[0].dir = folder.to_string_lossy().into_owned();
                } else {
                    let mut tab = tabs[0].clone();
                    tab.extra
                        .remove(gitterm_core::remote::catalog::CATALOG_TAB_ID);
                    tab.session_uid = Some("fixture-added-tab".into());
                    tabs.push(tab);
                }
                Ok(())
            })
            .wait_ordered()
            .unwrap();
        let owner = cx.read(|cx| shell.read(cx).owner.clone());
        cx.update(|cx| {
            owner.update(cx, |owner, cx| {
                owner.apply_desktop_ack(store.root(), ack, cx)
            })
        });
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(15));
        }
        eprintln!("stage7-git-launches\t{}", count() - before);
        phase("quit");
        drop(shell);
        quit(cx);
        return;
    }
    let start = Instant::now();
    let mut previous = start;
    let mut first = refresh.then(count);
    let mut next_edit = 161;
    while start.elapsed().as_secs() < if refresh { 180 } else { 220 } {
        let now = Instant::now();
        let elapsed = start.elapsed().as_secs();
        cx.executor().advance_clock(now.duration_since(previous));
        previous = now;
        cx.run_until_parked();
        if elapsed >= 160 && first.is_none() {
            first = Some(count());
        }
        if mode == "work-edits" && elapsed >= next_edit {
            summary.candidates[0].edits += 1;
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    view.accept_fixture_summary(summary.clone(), cx)
                })
            });
            next_edit += 1;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    eprintln!("stage7-git-launches\t{}", count() - first.unwrap());
    phase("quit");
    drop(shell);
    quit(cx);
}
