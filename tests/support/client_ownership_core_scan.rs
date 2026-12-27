//! Host call inventory built on the Stage 8 production-only source scanner.

use super::{gpui_source, inspect_file, inspect_with, Effect, Production};
use serde::Deserialize;
use std::{collections::BTreeMap, path::Path};

type Key = (String, String, String);

#[derive(Deserialize)]
struct Entry {
    file: String,
    function: String,
    pattern: String,
    owner: String,
    reason: String,
    #[serde(default = "one")]
    count: usize,
}

fn one() -> usize {
    1
}

#[derive(Deserialize)]
struct Inventory {
    #[serde(default)]
    site: Vec<Entry>,
}

const OWNERS: &[&str] = &[
    "Stage 9 slice 3",
    "Stage 9 slice 5",
    "R1",
    "T1",
    "T2",
    "T3",
    "T4",
    "T5",
    "T6",
    "T7",
    "T8",
    "T9",
    "W2",
    "W15",
    "W16",
];

fn inventory_errors(sites: &[Key], inventory: &str) -> Vec<String> {
    let inventory: Inventory = toml::from_str(inventory).expect("parse client ownership inventory");
    let mut rows = BTreeMap::new();
    let mut failures = Vec::new();
    for entry in inventory.site {
        let key = (entry.file, entry.function, entry.pattern);
        if !OWNERS.contains(&entry.owner.as_str()) {
            failures.push(format!("invalid owner `{}` for {key:?}", entry.owner));
        }
        if entry.reason.trim().is_empty() {
            failures.push(format!("missing reason for {key:?}"));
        }
        if entry.count == 0 || rows.insert(key.clone(), entry.count).is_some() {
            failures.push(format!("duplicate row {key:?}"));
        }
    }
    for site in sites {
        match rows.get_mut(site) {
            Some(remaining) if *remaining != 0 => *remaining -= 1,
            Some(_) => failures.push(format!("more than one site for {site:?}")),
            None => failures.push(format!("unlisted site {site:?}")),
        }
    }
    failures.extend(
        rows.into_iter()
            .filter(|(_, remaining)| *remaining != 0)
            .map(|(key, _)| format!("stale row {key:?}")),
    );
    failures
}

#[test]
fn core_scan_pins_every_ungated_site() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut sites = Vec::new();
    gpui_source::walk_client_core(root, |path, source, file| {
        if !path.starts_with("crates/gitterm-core/src")
            && !path.starts_with("crates/gitterm-browser/src")
        {
            return;
        }
        let inspection = inspect_with(
            source,
            file,
            Production::with_filter(file, gpui_source::client_core),
        );
        sites.extend(
            inspection
                .sites
                .into_iter()
                .filter(|site| {
                    matches!(
                        site.effect,
                        Effect::Spawn | Effect::Listen | Effect::Write | Effect::Watch
                    )
                })
                .filter(|site| !site.operation.starts_with("use "))
                .filter(|site| {
                    // The generic Stage 8 receiver heuristic errs on the
                    // side of flags. These are local methods with known
                    // definitions, not socket operations.
                    !matches!(
                        (
                            path.to_str(),
                            site.function.as_str(),
                            site.operation.as_str()
                        ),
                        (
                            Some("crates/gitterm-core/src/harness/claude.rs"),
                            "bind",
                            "self.bind(chat)"
                        )
                    ) && !(path.ends_with("remote/attention.rs")
                        && site.function == "run"
                        && site.operation.starts_with("self.serve("))
                })
                .map(|site| (path.display().to_string(), site.function, site.operation)),
        );
    });
    assert!(!sites.is_empty(), "core scan inspected no operations");
    super::assert_clean(inventory_errors(
        &sites,
        include_str!("../../gpui/ownership-guard/core-allowlist.toml"),
    ));
}

#[test]
fn core_scan_rejects_an_ungated_spawn() {
    let code = r#"
        #[cfg(any(feature = "agent-host", test))]
        mod gated { pub fn start() { tokio::process::Command::new("gated"); } }
        #[cfg(feature = "acp-host")]
        fn also_gated() { tokio::process::Command::new("gated"); }
        fn planted() { tokio::process::Command::new("planted"); }
    "#;
    let file = syn::parse_file(code).unwrap();
    let inspection = inspect_with(
        code,
        &file,
        Production::with_filter(&file, gpui_source::client_core),
    );
    let sites: Vec<_> = inspection
        .sites
        .into_iter()
        .map(|site| ("fixture.rs".to_owned(), site.function, site.operation))
        .collect();
    assert_eq!(sites.len(), 1);
    assert_eq!(sites[0].1, "planted");
    assert_eq!(inventory_errors(&sites, "").len(), 1);
}

#[test]
fn client_ownership_inventory_has_an_owner_for_every_site() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut sites = Vec::new();
    gpui_source::walk(&root.join("gpui"), |path, source, file| {
        let inspection = inspect_file(source, file);
        sites.extend(
            inspection
                .sites
                .into_iter()
                .filter(|site| matches!(site.effect, Effect::Timer | Effect::Watch))
                .map(|site| (path.display().to_string(), site.function, site.operation)),
        );
    });
    assert!(
        !sites.is_empty(),
        "client inventory inspected no timers or watchers"
    );
    super::assert_clean(inventory_errors(
        &sites,
        include_str!("../../gpui/ownership-guard/inventory.toml"),
    ));
}

#[test]
fn inventory_rejects_unlisted_and_stale_rows() {
    let inspection = super::inspect(
        "fn planted() { tokio::time::interval(std::time::Duration::from_secs(1)); }",
    );
    assert_eq!(inspection.sites.len(), 1);
    let site = inspection.sites.into_iter().next().unwrap();
    assert_eq!(site.effect, Effect::Timer);
    let errors = inventory_errors(
        &[("fixture.rs".into(), site.function, site.operation)],
        r#"
        [[site]]
        file = "fixture.rs"
        function = "planted"
        pattern = "timer()"
        owner = "T6"
        reason = "planted obsolete row"
    "#,
    );
    assert_eq!(errors.len(), 2);
    assert!(errors.iter().any(|error| error.contains("stale row")));
    assert!(errors.iter().any(|error| error.contains("unlisted site")));
    let invalid = inventory_errors(
        &[("fixture.rs".into(), "planted".into(), "timer()".into())],
        r#"site = [{file = "fixture.rs", function = "planted", pattern = "timer()", owner = "Stage 8 slice 7", reason = "old stage"}]"#,
    );
    assert_eq!(invalid.len(), 1);
    assert!(invalid[0].contains("invalid owner"));
}

#[test]
fn inventory_rejects_each_unlisted_background_loop_and_timer() {
    for (expression, pattern) in [
        (
            "cx.spawn(|_| async { loop { wait().await; } })",
            "loop in cx.spawn",
        ),
        (
            "cx.spawn_in(window, async { loop { wait().await; } })",
            "loop in cx.spawn_in",
        ),
        (
            "cx.background_spawn(async { loop { wait().await; } })",
            "loop in cx.background_spawn",
        ),
        (
            "cx.background_executor().spawn(async { loop { wait().await; } })",
            "loop in background_executor().spawn",
        ),
        (
            "tokio::spawn(async { loop { wait().await; } })",
            "loop in tokio::spawn",
        ),
        (
            "tokio::spawn(async { while running() { wait().await; } })",
            "while in tokio::spawn",
        ),
        ("std::thread::sleep(delay)", "std::thread::sleep(delay)"),
        ("smol::Timer::after(delay)", "smol::Timer::after(delay)"),
    ] {
        let source = format!("fn planted() {{ {expression}; }}");
        let sites: Vec<_> = super::inspect(&source)
            .sites
            .into_iter()
            .filter(|site| site.effect == Effect::Timer)
            .map(|site| ("fixture.rs".into(), site.function, site.operation))
            .collect();
        assert_eq!(
            sites,
            [("fixture.rs".into(), "planted".into(), pattern.into())]
        );
        assert_eq!(inventory_errors(&sites, "").len(), 1, "{expression}");
    }
}

#[test]
fn run_url_change_notifies_only_the_bottom_panel() {
    use syn::visit::Visit;

    #[derive(Default)]
    struct Notifications {
        calls: usize,
        routes: usize,
    }

    impl<'ast> Visit<'ast> for Notifications {
        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            self.calls += usize::from(call.method == "notify");
            self.routes += usize::from(call.method == "set_run_url");
            syn::visit::visit_expr_method_call(self, call);
        }
    }

    fn method(source: &str, name: &str) -> syn::ImplItemFn {
        let file = syn::parse_file(source).unwrap();
        file.items
            .into_iter()
            .filter_map(|item| {
                if let syn::Item::Impl(block) = item {
                    Some(block.items)
                } else {
                    None
                }
            })
            .flatten()
            .find_map(|item| match item {
                syn::ImplItem::Fn(method) if method.sig.ident == name => Some(method),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing {name}"))
    }

    let shell = include_str!("../../gpui/crates/shell/src/lib.rs");
    let panel = include_str!("../../gpui/crates/shell/src/bottom_panel.rs");
    let handler = method(shell, "run_url_changed");
    let mut notifications = Notifications::default();
    notifications.visit_block(&handler.block);
    assert_eq!(
        notifications.calls, 0,
        "URL detection must not redraw Shell"
    );
    assert_eq!(
        notifications.routes, 1,
        "route detected URL to the bottom panel"
    );
    notifications.visit_block(&method(panel, "set_run_url").block);
    assert_eq!(
        notifications.calls, 1,
        "notify the bottom panel on a new visible URL"
    );
}

#[test]
fn client_ownership_clippy_list_is_complete() {
    let config: toml::Value =
        toml::from_str(include_str!("../../gpui/ownership-guard/clippy.toml")).unwrap();
    for (kind, expected) in [("disallowed-methods", 146), ("disallowed-types", 12)] {
        let paths: std::collections::BTreeSet<_> = config[kind]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["path"].as_str().unwrap())
            .collect();
        assert_eq!(
            paths.len(),
            expected,
            "review the pinned {kind} before changing it"
        );
        assert_eq!(
            paths.len(),
            config[kind].as_array().unwrap().len(),
            "duplicate {kind} path"
        );
    }
}

const CLIENT_OWNED: &[(&str, &str, &str)] = &[
    ("crates/shell/src/os_activation.rs", "run", "launchctl"),
    ("src/stderr_log.rs", "prepare_log", "W1"),
    ("src/stderr_log.rs", "rotate_if_oversized", "W1"),
    ("crates/shell/src/safe_mode.rs", "LaunchMarker::begin", "W2"),
    ("crates/shell/src/safe_mode.rs", "LaunchMarker::clear", "W2"),
    ("crates/shell/src/safe_mode.rs", "enter", "W2"),
    ("crates/shell/src/startup_retry.rs", "configure_from", "W16"),
    ("crates/shell/src/startup_retry.rs", "mark_restart", "W16"),
];

fn lint_exemptions(
    path: &Path,
    source: &str,
    file: &syn::File,
    seen: &mut std::collections::BTreeSet<(&'static str, &'static str)>,
) -> Vec<String> {
    use syn::{spanned::Spanned, visit::Visit};

    struct Exemptions<'a> {
        path: &'a Path,
        source: &'a str,
        production: Production,
        allowed: BTreeMap<usize, &'static str>,
        seen: &'a mut std::collections::BTreeSet<(&'static str, &'static str)>,
        impl_name: Option<String>,
        failures: Vec<String>,
    }
    impl Exemptions<'_> {
        fn function(&mut self, name: &str, attrs: &[syn::Attribute], block: &syn::Block) {
            if !self.production.contains(block.span()) {
                return;
            }
            let entry = CLIENT_OWNED
                .iter()
                .find(|(path, symbol, _)| self.path == Path::new(path) && name == *symbol);
            if let Some(&(path, symbol, reason)) = entry {
                self.seen.insert((path, symbol));
                for attr in attrs {
                    self.allowed.insert(attr.span().byte_range().start, reason);
                }
                for statement in &block.stmts {
                    if let syn::Stmt::Local(local) = statement {
                        for attr in &local.attrs {
                            self.allowed.insert(attr.span().byte_range().start, reason);
                        }
                    }
                }
            }
        }
    }

    impl<'ast> Visit<'ast> for Exemptions<'_> {
        fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
            self.function(&item.sig.ident.to_string(), &item.attrs, &item.block);
            syn::visit::visit_item_fn(self, item);
        }
        fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
            let owner = match item.self_ty.as_ref() {
                syn::Type::Path(path) if item.trait_.is_none() => path
                    .path
                    .segments
                    .last()
                    .map(|segment| segment.ident.to_string()),
                _ => None,
            };
            let previous = std::mem::replace(&mut self.impl_name, owner);
            syn::visit::visit_item_impl(self, item);
            self.impl_name = previous;
        }
        fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
            if let Some(owner) = self.impl_name.as_ref() {
                let symbol = format!("{owner}::{}", item.sig.ident);
                self.function(&symbol, &item.attrs, &item.block);
            }
            syn::visit::visit_impl_item_fn(self, item);
        }
        fn visit_attribute(&mut self, attr: &'ast syn::Attribute) {
            if !self.production.contains(attr.span()) {
                return;
            }
            let code = super::compact(&self.source[attr.span().byte_range()]);
            let guarded = [
                "clippy::disallowed_methods",
                "clippy::disallowed_types",
                "clippy::all",
                "clippy::style",
                "warnings",
            ];
            if !["allow(", "expect("].iter().any(|kind| code.contains(kind))
                || !guarded.iter().any(|lint| code.contains(lint))
            {
                return;
            }
            let allowed = self
                .allowed
                .get(&attr.span().byte_range().start)
                .is_some_and(|reason| {
                    ["disallowed_methods", "disallowed_types"]
                        .iter()
                        .any(|lint| {
                            code == format!(
                                r#"#[allow(clippy::{lint},reason="client-owned: {reason}")]"#
                            )
                        })
                });
            if !allowed {
                self.failures.push(format!(
                    "{}:{}: unapproved ownership lint exemption {code}",
                    self.path.display(),
                    attr.span().start().line,
                ));
            }
        }
    }

    let mut visitor = Exemptions {
        path,
        source,
        production: Production::new(file),
        allowed: BTreeMap::new(),
        seen,
        impl_name: None,
        failures: Vec::new(),
    };
    visitor.visit_file(file);
    visitor.failures
}

#[test]
fn client_ownership_rejects_unapproved_lint_suppressions() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut failures = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    gpui_source::walk(&root.join("gpui"), |path, source, file| {
        failures.extend(lint_exemptions(path, source, file, &mut seen));
    });
    for &(path, symbol, _) in CLIENT_OWNED {
        if !seen.contains(&(path, symbol)) {
            failures.push(format!("stale client ownership symbol {path}::{symbol}"));
        }
    }
    super::assert_clean(failures);
}

#[test]
fn ownership_lint_suppression_controls() {
    let mut seen = std::collections::BTreeSet::new();
    for source in [
        "#![allow(clippy::disallowed_methods)]",
        "#[allow(clippy::disallowed_methods)] mod bypass {}",
        "#[cfg_attr(feature = \"stt\", allow(clippy::disallowed_types))] fn bypass() {}",
        "#[expect(clippy::disallowed_types)] fn bypass() {}",
        "#[allow(clippy::all)] fn bypass() {}",
        "#[allow(warnings)] fn bypass() {}",
    ] {
        let file = syn::parse_file(source).unwrap();
        assert!(
            !lint_exemptions(Path::new("src/fixture.rs"), source, &file, &mut seen).is_empty(),
            "{source}"
        );
    }
    let allowed =
        r#"#[allow(clippy::disallowed_methods, reason = "client-owned: launchctl")] fn run() {}"#;
    let file = syn::parse_file(allowed).unwrap();
    assert!(lint_exemptions(
        Path::new("crates/shell/src/os_activation.rs"),
        allowed,
        &file,
        &mut seen,
    )
    .is_empty());
}
