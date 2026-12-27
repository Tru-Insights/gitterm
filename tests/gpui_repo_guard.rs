use proc_macro2::{Delimiter, TokenStream, TokenTree};
use std::{fs, ops::Range, path::Path};
use syn::{spanned::Spanned, visit::Visit, UseTree};

const REPO_OPERATIONS: &[&str] = &[
    "git_status::collect",
    "git_status::git_command",
    "git_diff::",
    "git_facts::",
    "task_worktree::",
    "workspace_overview::refresh",
    "worktree_follow::",
    "review::collect",
    "resolve_edit_review(",
    "git2::",
    "Command::new(\"git\"",
    "Command::new(\"/usr/bin/git\"",
    "workers::main_checkout",
    "delegations::current_head",
    "workers::git_common_dir",
    ".git_status(",
    ".git_diff(",
    "review_request::review_context",
    "launch::restored_terminal_paths",
    "turn_snapshots::maintain_projected_cancellable",
    "gh_identity::repository_slug_for",
];

const FIND_OPERATIONS: &[&str] = &[
    "FixtureScope",
    "find::shared_local_index",
    "claude_transcript_exists(",
    "load_claude_session_replay(",
    "chats::load_preview",
    "find::load_preview",
    "chat_facts::attach_facts",
    "plan_limits::latest_codex_limits",
    "usage::scan_usage_local",
    "api.typesafe.ai",
    ".claude/projects",
    ".codex/sessions",
    ".pi/agent/sessions",
];

#[test]
fn gpui_repo_guard() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("gpui/crates");
    let mut failures = Vec::new();
    scan(&root, &root, &mut failures, REPO_OPERATIONS, EXCEPTIONS);
    assert!(
        failures.is_empty(),
        "GPUI repository operations:\n{}",
        failures.join("\n")
    );
}

#[test]
fn gpui_find_guard() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("gpui/crates");
    let mut failures = Vec::new();
    scan(&root, &root, &mut failures, FIND_OPERATIONS, &[]);
    assert!(
        failures.is_empty(),
        "GPUI Find operations:\n{}",
        failures.join("\n")
    );
}

#[test]
fn gpui_find_guard_rejects_a_production_reader_after_a_fixture() {
    let source = r#"
#[cfg(test)]
fn fixture() { gitterm_core::find::shared_local_index(home); }
fn open() { gitterm_core::find::shared_local_index(home); }
"#;
    assert_eq!(
        guarded_operations(source, FIND_OPERATIONS),
        [(4, "find::shared_local_index")]
    );
}

fn scan(
    directory: &Path,
    root: &Path,
    failures: &mut Vec<String>,
    rules: &'static [&'static str],
    exceptions: &[(&str, &str, &str)],
) {
    for entry in fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if entry.file_type().unwrap().is_dir() {
            if name != "tests" && !name.ends_with("_tests") {
                scan(&path, root, failures, rules, exceptions);
            }
        } else if name != "tests.rs"
            && !name.ends_with("_tests.rs")
            && path.extension().is_some_and(|ext| ext == "rs")
        {
            let relative = path.strip_prefix(root).unwrap();
            let source = fs::read_to_string(&path).unwrap();
            for (line, operation) in guarded_operations(&source, rules) {
                if !exceptions
                    .iter()
                    .any(|(file, allowed, _)| relative == Path::new(file) && operation == *allowed)
                {
                    failures.push(format!("{}:{line}: {operation}", relative.display()));
                }
            }
        }
    }
}

// Exact call sites deferred to §1.6 of AGENT-ONLY-stage-7-implementation.md.
const EXCEPTIONS: &[(&str, &str, &str)] = &[
    (
        "shell/src/chat.rs",
        "review_request::review_context",
        "review popover context",
    ),
    (
        "shell/src/remote_shell.rs",
        "launch::restored_terminal_paths",
        "terminal restore paths",
    ),
    (
        "shell/src/chat/background.rs",
        "turn_snapshots::maintain_projected_cancellable",
        "turn snapshot maintenance",
    ),
    (
        "shell/src/work_sidebar.rs",
        "gh_identity::repository_slug_for",
        "PR review checkout matching",
    ),
];

struct Parsed {
    rules: &'static [&'static str],
    excluded: Vec<Range<usize>>,
    imports: Vec<(usize, &'static str)>,
    command_aliases: Vec<String>,
}

impl Parsed {
    fn exclude(&mut self, attrs: &[syn::Attribute], node: &impl Spanned) -> bool {
        let test_only = attrs.iter().any(|attr| {
            attr.path().is_ident("test")
                || attr
                    .path()
                    .segments
                    .iter()
                    .map(|segment| segment.ident.to_string())
                    .eq(["gpui", "test"].map(str::to_owned))
                || attr.path().is_ident("cfg")
                    && attr
                        .parse_args::<syn::Ident>()
                        .is_ok_and(|ident| ident == "test")
        });
        if test_only {
            self.excluded.push(node.span().byte_range());
        }
        test_only
    }

    fn import(&mut self, tree: &UseTree, prefix: &str) {
        let path = match tree {
            UseTree::Path(path) => {
                self.import(&path.tree, &format!("{prefix}{}::", path.ident));
                return;
            }
            UseTree::Group(group) => {
                for item in &group.items {
                    self.import(item, prefix);
                }
                return;
            }
            UseTree::Name(name) if name.ident == "self" => prefix.trim_end_matches("::").to_owned(),
            UseTree::Name(name) => format!("{prefix}{}", name.ident),
            UseTree::Rename(rename) if rename.ident == "self" => {
                prefix.trim_end_matches("::").to_owned()
            }
            UseTree::Rename(rename) => {
                if prefix.ends_with("process::") && rename.ident == "Command" {
                    self.command_aliases.push(rename.rename.to_string());
                }
                format!("{prefix}{}", rename.ident)
            }
            UseTree::Glob(_) => prefix.trim_end_matches("::").to_owned(),
        };
        let qualified = format!("{path}::");
        if let Some(&operation) = self.rules.iter().find(|operation| {
            operation.contains("::")
                && !operation.contains('(')
                && (qualified.contains(*operation)
                    || operation
                        .starts_with(&format!("{}::", path.trim_start_matches("gitterm_core::")))
                        && matches!(
                            path.rsplit("::").next(),
                            Some(
                                "git_status"
                                    | "git2"
                                    | "git_diff"
                                    | "git_facts"
                                    | "task_worktree"
                                    | "worktree_follow"
                            )
                        ))
        }) {
            self.imports.push((tree.span().start().line, operation));
        }
    }
}

macro_rules! test_attr_node {
    ($visit:ident, $node:ty) => {
        fn $visit(&mut self, node: &'ast $node) {
            if !self.exclude(&node.attrs, node) {
                syn::visit::$visit(self, node);
            }
        }
    };
}

impl<'ast> Visit<'ast> for Parsed {
    test_attr_node!(visit_item_const, syn::ItemConst);
    test_attr_node!(visit_item_enum, syn::ItemEnum);
    test_attr_node!(visit_item_fn, syn::ItemFn);
    test_attr_node!(visit_item_impl, syn::ItemImpl);
    test_attr_node!(visit_item_mod, syn::ItemMod);
    test_attr_node!(visit_item_static, syn::ItemStatic);
    test_attr_node!(visit_item_struct, syn::ItemStruct);
    test_attr_node!(visit_item_trait, syn::ItemTrait);
    test_attr_node!(visit_item_type, syn::ItemType);
    test_attr_node!(visit_impl_item_const, syn::ImplItemConst);
    test_attr_node!(visit_impl_item_fn, syn::ImplItemFn);
    test_attr_node!(visit_trait_item_fn, syn::TraitItemFn);
    test_attr_node!(visit_local, syn::Local);
    test_attr_node!(visit_expr_block, syn::ExprBlock);
    test_attr_node!(visit_expr_if, syn::ExprIf);
    test_attr_node!(visit_expr_match, syn::ExprMatch);
    test_attr_node!(visit_expr_struct, syn::ExprStruct);
    test_attr_node!(visit_field, syn::Field);
    test_attr_node!(visit_field_value, syn::FieldValue);
    test_attr_node!(visit_variant, syn::Variant);
    test_attr_node!(visit_arm, syn::Arm);

    fn visit_item_use(&mut self, node: &'ast syn::ItemUse) {
        if !self.exclude(&node.attrs, node) {
            self.excluded.push(node.span().byte_range());
            self.import(&node.tree, "");
        }
    }
}

fn tokens(
    stream: TokenStream,
    excluded: &[Range<usize>],
    code: &mut String,
    offsets: &mut Vec<(usize, usize)>,
) {
    for token in stream {
        let span = token.span();
        let at = span.byte_range().start;
        if excluded.iter().any(|range| range.contains(&at)) {
            continue;
        }
        offsets.push((code.len(), span.start().line));
        if let TokenTree::Group(group) = token {
            let (open, close) = match group.delimiter() {
                Delimiter::Parenthesis => ("(", ")"),
                Delimiter::Brace => ("{", "}"),
                Delimiter::Bracket => ("[", "]"),
                Delimiter::None => ("", ""),
            };
            code.push_str(open);
            tokens(group.stream(), excluded, code, offsets);
            code.push_str(close);
        } else {
            code.push_str(&token.to_string());
        }
    }
}

fn operations(source: &str) -> Vec<(usize, &'static str)> {
    guarded_operations(source, REPO_OPERATIONS)
}

fn guarded_operations(source: &str, rules: &'static [&'static str]) -> Vec<(usize, &'static str)> {
    let mut parsed = Parsed {
        rules,
        excluded: Vec::new(),
        imports: Vec::new(),
        command_aliases: Vec::new(),
    };
    parsed.visit_file(&syn::parse_file(source).expect("parse guarded Rust source"));
    let mut production = String::new();
    let mut offsets = Vec::new();
    tokens(
        source.parse().unwrap(),
        &parsed.excluded,
        &mut production,
        &mut offsets,
    );
    let mut failures = parsed.imports;
    for &operation in rules {
        for (position, _) in production.match_indices(operation) {
            let index = offsets.partition_point(|(offset, _)| *offset <= position) - 1;
            failures.push((offsets[index].1, operation));
        }
    }
    for alias in parsed.command_aliases {
        for operation in ["Command::new(\"git\"", "Command::new(\"/usr/bin/git\""] {
            if !rules.contains(&operation) {
                continue;
            }
            for (position, _) in production.match_indices(&operation.replacen("Command", &alias, 1))
            {
                let index = offsets.partition_point(|(offset, _)| *offset <= position) - 1;
                failures.push((offsets[index].1, operation));
            }
        }
    }
    failures.sort_unstable();
    failures
}

#[test]
fn gpui_repo_guard_keeps_production_fields_arms_and_adjacent_items() {
    let source = r#"
struct Holder {
    #[cfg(test)]
    allowed: git2::Repository,
    hidden_before: git2::Repository,
}
#[cfg(test)] fn allowed() { git2::Repository::init("fixture").unwrap(); }
fn bad() {
    match true {
        #[cfg(test)]
        false => { git2::Repository::init("fixture").unwrap(); }
        _ => git2::Repository::init("production").unwrap(),
    };
}
"#;
    assert_eq!(operations(source), [(5, "git2::"), (12, "git2::")]);
}

#[test]
fn gpui_repo_guard_checks_aliases_and_nested_use_groups() {
    let source = r#"
use gitterm_core::{git_status as status, review::{collect as c}};
use gitterm_core::git_diff::{self as diffs, collect_file_diff};
use std::process::{Command as Process};
fn bad() { Process::new("git"); }
"#;
    assert_eq!(
        operations(source),
        [
            (2, "git_status::collect"),
            (2, "review::collect"),
            (3, "git_diff::"),
            (3, "git_diff::"),
            (5, "Command::new(\"git\""),
        ]
    );
}

#[test]
fn gpui_repo_guard_rejects_production_git_after_a_fixture() {
    let source = r#"
#[cfg(test)]
mod tests {
    fn fixture() {
        git2::Repository::init("fixture").unwrap();
    }
}
fn bad() {
    let _ = std::process::Command::new(
        "git"
    );
    gitterm_core::git_status::collect_repo_status(path);
}
"#;
    assert_eq!(
        operations(source),
        [(9, "Command::new(\"git\""), (12, "git_status::collect")]
    );
}
