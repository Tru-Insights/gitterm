//! Stage 2(c) guard: the Iced runtime stays deleted. The last Iced commit
//! is tagged `iced-final-v6` (see BUILD.md); build the legacy desktop from
//! there, never from this tree.
//!
//! Untouched on purpose: the package name `gitterm-v6` (the agent binary is
//! `gitterm-v6-agent`) and the `gitterm-v6` / `GitTerm V6` process names the
//! retirement routes match to quit an installed Iced desktop.
use std::path::{Path, PathBuf};

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// Binaries other than the agent: `[[bin]]` targets, and Cargo's binary
/// auto-discovery (`src/main.rs`, `src/bin/*`) unless `autobins = false`.
fn extra_bins(manifest: &str) -> Vec<String> {
    let manifest: toml::Value = manifest.parse().unwrap();
    let autobins = manifest
        .get("package")
        .and_then(|p| p.get("autobins"))
        .and_then(|a| a.as_bool())
        .unwrap_or(true);
    let mut extra: Vec<String> = autobins
        .then(|| "package.autobins is not false".to_owned())
        .into_iter()
        .collect();
    extra.extend(
        manifest
            .get("bin")
            .and_then(|bins| bins.as_array())
            .into_iter()
            .flatten()
            .filter_map(|bin| bin.get("name").and_then(|name| name.as_str()))
            .filter(|name| *name != "gitterm-v6-agent")
            .map(str::to_owned),
    );
    extra
}

/// The Iced crates (`iced`, `iced_core`, `iced_widget`, ...) and the
/// `iced_term` fork all spell `iced_` with an underscore. crates.io treats `-`
/// and `_` as one name, so `iced-x86` and the like can never also be an
/// `iced_` crate: matching the underscore leaves them alone.
fn is_iced(name: &str) -> bool {
    name == "iced"
        || name
            .strip_prefix("iced_")
            .is_some_and(|rest| !rest.is_empty())
}

/// Iced dependencies in any dependency table, target-specific ones included,
/// and the `legacy-iced-host` feature.
fn iced_in_manifest(manifest: &str) -> Vec<String> {
    let manifest: toml::Value = manifest.parse().unwrap();
    let mut tables = vec![];
    for key in ["dependencies", "dev-dependencies", "build-dependencies"] {
        tables.extend(manifest.get(key));
    }
    if let Some(targets) = manifest.get("target").and_then(|t| t.as_table()) {
        for target in targets.values() {
            for key in ["dependencies", "dev-dependencies", "build-dependencies"] {
                tables.extend(target.get(key));
            }
        }
    }
    let mut found: Vec<String> = tables
        .into_iter()
        .filter_map(|table| table.as_table())
        .flat_map(|table| table.iter())
        .filter(|(name, spec)| {
            is_iced(name)
                || spec
                    .get("package")
                    .and_then(|p| p.as_str())
                    .is_some_and(is_iced)
        })
        .map(|(name, _)| name.clone())
        .collect();
    if manifest
        .get("features")
        .and_then(|f| f.get("legacy-iced-host"))
        .is_some()
    {
        found.push("feature legacy-iced-host".into());
    }
    found
}

fn iced_in_lockfile(lock: &str) -> Vec<String> {
    lock.lines()
        .filter_map(|line| line.strip_prefix("name = \""))
        .filter_map(|rest| rest.strip_suffix('"'))
        .filter(|name| is_iced(name))
        .map(str::to_owned)
        .collect()
}

/// Whether `line` passes `--bin gitterm-v6` to Cargo, in any spelling
/// (`--bin gitterm-v6`, `--bin=gitterm-v6`, `--bin "gitterm-v6"`). The agent,
/// `--bin gitterm-v6-agent`, does not count.
fn builds_iced_bin(line: &str) -> bool {
    line.match_indices("--bin").any(|(at, m)| {
        let rest = &line[at + m.len()..];
        let rest = rest.strip_prefix('=').unwrap_or(rest).trim_start();
        let rest = rest.trim_start_matches(['"', '\'']);
        rest.strip_prefix("gitterm-v6").is_some_and(|after| {
            !after.starts_with(|c: char| c == '-' || c == '_' || c.is_alphanumeric())
        })
    })
}

/// Lines that build or ship the Iced binary, or fetch its terminal fork.
fn iced_in_text(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| {
            let bin = builds_iced_bin(line);
            let binary_name = line
                .trim_start()
                .strip_prefix("binary_name:")
                .is_some_and(|v| {
                    matches!(v.trim().trim_matches('"'), "gitterm-v6" | "gitterm-v6.exe")
                });
            bin || binary_name || line.contains("iced_term_fork")
        })
        .map(|line| line.trim().to_owned())
        .collect()
}

fn files_in(dir: &Path) -> Vec<PathBuf> {
    let mut files = vec![];
    let Ok(entries) = std::fs::read_dir(dir) else {
        return files;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            files.extend(files_in(&path));
        } else {
            files.push(path);
        }
    }
    files
}

#[test]
fn the_agent_is_the_only_root_binary() {
    assert_eq!(
        extra_bins(&read(&root().join("Cargo.toml"))),
        Vec::<String>::new()
    );
    assert!(!root().join("src/main.rs").exists(), "src/main.rs is back");
}

#[test]
fn no_manifest_or_lockfile_names_iced() {
    let mut manifests = vec![root().join("Cargo.toml")];
    manifests.extend(
        files_in(&root().join("crates"))
            .into_iter()
            .filter(|p| p.file_name().is_some_and(|n| n == "Cargo.toml")),
    );
    assert!(manifests.len() > 1, "crates/*/Cargo.toml not found");
    for manifest in manifests {
        assert_eq!(
            iced_in_manifest(&read(&manifest)),
            Vec::<String>::new(),
            "{}",
            manifest.display()
        );
    }
    assert_eq!(
        iced_in_lockfile(&read(&root().join("Cargo.lock"))),
        Vec::<String>::new()
    );
}

#[test]
fn no_workflow_script_or_hook_builds_iced() {
    let workflows = files_in(&root().join(".github/workflows"));
    assert!(!workflows.is_empty());
    let mut files = workflows;
    files.extend(files_in(&root().join("scripts")));
    files.extend(files_in(&root().join(".githooks")));
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        assert_eq!(
            iced_in_text(&text),
            Vec::<String>::new(),
            "{}",
            file.display()
        );
    }
}

// Negative controls: each check finds the item it guards against.
#[test]
fn the_checks_detect_what_they_guard() {
    let manifest = r#"
[package]
name = "gitterm-v6"

[[bin]]
name = "gitterm-v6"
path = "src/main.rs"

[[bin]]
name = "gitterm-v6-agent"
path = "src/bin/gitterm-agent/main.rs"

[dependencies]
iced = "0.14"
renamed = { package = "iced_widget", version = "0.14" }
serde = "1"
iced-x86 = "1"

[target.'cfg(target_os = "macos")'.dependencies]
iced_term = { path = "../iced_term_fork" }

[features]
legacy-iced-host = ["runtime"]
"#;
    assert_eq!(
        extra_bins(manifest),
        ["package.autobins is not false", "gitterm-v6"]
    );
    assert_eq!(
        extra_bins("[package]\nautobins = false\n[[bin]]\nname = \"gitterm-v6-agent\"\n"),
        Vec::<String>::new()
    );
    let mut found = iced_in_manifest(manifest);
    found.sort();
    assert_eq!(
        found,
        ["feature legacy-iced-host", "iced", "iced_term", "renamed"]
    );
    assert_eq!(
        iced_in_lockfile("[[package]]\nname = \"iced_core\"\nversion = \"0.14.0\"\n\n[[package]]\nname = \"iced-x86\"\n\n[[package]]\nname = \"serde\"\n"),
        ["iced_core"]
    );
    for line in [
        "run: cargo build --release --bin gitterm-v6 --features stt",
        "run: cargo build --release --bin gitterm-v6",
        "run: cargo build --release --bin=gitterm-v6",
        r#"run: cargo build --release --bin "gitterm-v6" --features stt"#,
        "run: cargo build --release --bin 'gitterm-v6'",
        "            binary_name: gitterm-v6.exe",
        "            binary_name: gitterm-v6",
        "git clone https://github.com/Tru-Insights/iced_term.git ../iced_term_fork",
    ] {
        assert_eq!(iced_in_text(line).len(), 1, "{line}");
    }
    for line in [
        "run: cargo build --release --bin gitterm-v6-agent --verbose",
        "scripts/cargo.sh build --locked --bin gitterm-v6-agent",
        r#"Some("gitterm-v6" | "gitterm-v6-bin" | "GitTerm V6")"#,
        "binary_name: gitterm-v6-agent",
        "cargo build --bin=gitterm-v6-agent",
        r#"cargo build --bin "gitterm-v6-agent""#,
    ] {
        assert_eq!(iced_in_text(line), Vec::<String>::new(), "{line}");
    }
}
