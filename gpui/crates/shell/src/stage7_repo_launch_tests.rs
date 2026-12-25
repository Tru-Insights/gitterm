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

pub(super) fn seed(root: &Path, roots: &Roots) -> serde_json::Value {
    let mut repositories = Vec::new();
    let mut checkouts = Vec::new();
    for repo in 0..8 {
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
        checkouts.push((directory.clone(), directory.clone()));
        for branch in 0..(if repo < 4 { 12 } else { 11 }) {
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
    assert_eq!(checkouts.len(), 100);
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
    let (shell, view) = window
        .update(&mut cx, |root, window, cx| {
            let shell = root.view().clone().downcast::<Shell>().unwrap();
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
    let repos = checkouts
        .iter()
        .filter(|(repo, checkout)| repo == checkout)
        .map(|(repo, _)| repo.clone())
        .collect();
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
        wait_for("benchmark initial 100 branch rows", || {
            cx.run_until_parked();
            cx.read(|cx| view.read(cx).fixture_branch_count() == 100)
        });
    }
    let count = || {
        fs::read_to_string(root.join("git-launches"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    let start = Instant::now();
    let mut previous = start;
    let mut first = None;
    let mut next_edit = 161;
    while start.elapsed().as_secs() < 220 {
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
