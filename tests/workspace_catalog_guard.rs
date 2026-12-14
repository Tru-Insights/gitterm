use std::{fs, path::Path};

#[test]
fn clients_do_not_open_the_catalog_file() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for client in [
        "src",
        "gpui/crates",
        "crates/gitterm-core/src",
        "crates/gitterm-mobile/src",
    ] {
        assert_no_direct_catalog_access(
            &root.join(client),
            &root.join("src/agentd/workspace_catalog"),
        );
    }
}

fn assert_no_direct_catalog_access(dir: &Path, agent_writer: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            if path != agent_writer {
                assert_no_direct_catalog_access(&path, agent_writer);
            }
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let source = fs::read_to_string(&path).unwrap();
            assert!(
                !source.contains("workspace-catalog.json"),
                "catalog filename in client source at {}",
                path.display(),
            );
        }
    }
}

#[test]
fn historical_workspace_paths_stay_inside_explicit_compatibility_boundaries() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for tree in [
        "src",
        "gpui/crates",
        "crates/gitterm-core/src",
        "crates/gitterm-mobile/src",
    ] {
        assert_no_historical_paths(&root.join(tree), root);
    }
}

const COMPATIBILITY_ROUTES: &[&str] = &[
    "crates/gitterm-core/src/workspace_document.rs",
    "crates/gitterm-core/src/backup.rs",
    "crates/gitterm-core/src/desktop_store.rs",
    "crates/gitterm-core/src/find_watch.rs",
    "crates/gitterm-core/src/remote/phone/agent_host.rs",
    "crates/gitterm-core/src/task_host/exec/effects.rs",
    "crates/gitterm-core/src/task_host/exec/launch.rs",
    "crates/gitterm-core/src/work/pr_watch.rs",
    "gpui/crates/shell/src/legacy_workspace_import.rs",
    "src/agentd/server.rs",
    "src/agentd/workspace_catalog/import.rs",
    "src/config.rs",
    "src/config_import.rs",
    "src/iced_retirement.rs",
    "src/v5_pickup.rs",
];

fn assert_no_historical_paths(dir: &Path, root: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if entry.file_type().unwrap().is_dir() {
            if name != "tests" && !name.ends_with("_tests") {
                assert_no_historical_paths(&path, root);
            }
            continue;
        }
        if name == "tests.rs"
            || name.ends_with("_tests.rs")
            || path.extension().is_none_or(|extension| extension != "rs")
        {
            continue;
        }
        let source = fs::read_to_string(&path).unwrap();
        let relative = path.strip_prefix(root).unwrap();
        if relative != Path::new("crates/gitterm-core/src/workspace_document.rs") {
            if let Some(line) = historical_path_line(&source, "\"workspaces.json\"") {
                panic!(
                    "undeclared historical workspace path at {}:{line}",
                    path.display()
                );
            }
        }
        if !COMPATIBILITY_ROUTES
            .iter()
            .any(|source| relative == Path::new(source))
        {
            if let Some(line) = historical_path_line(&source, "LEGACY_WORKSPACES_FILE") {
                panic!(
                    "historical workspace path used outside compatibility code at {}:{line}",
                    path.display()
                );
            }
        }
    }
}

fn historical_path_line(source: &str, needle: &str) -> Option<usize> {
    let mut test_item_at = None;
    for (line, text) in source.lines().enumerate() {
        let trimmed = text.trim_start();
        let level = text.len() - trimmed.len();
        if let Some(start) = test_item_at {
            // Test-only blocks use the surrounding item's indentation for
            // their closing delimiter. Continue checking production items
            // declared after those blocks.
            if level == start && (trimmed.starts_with('}') || trimmed.ends_with(';')) {
                test_item_at = None;
            }
            continue;
        }
        if matches!(trimmed, "#[cfg(test)]" | "#[test]" | "#[gpui::test]") {
            test_item_at = Some(level);
        } else if !trimmed.starts_with("//") && trimmed.contains(needle) {
            return Some(line + 1);
        }
    }
    None
}

#[test]
fn historical_guard_checks_production_after_inline_test_items() {
    let source = r#"
#[cfg(test)]
mod test_fixtures {
    const LEGACY: &str = "workspaces.json";
}

fn bad_after_test() {
    path.join("workspaces.json");
}
"#;
    assert_eq!(historical_path_line(source, "\"workspaces.json\""), Some(8));
}
