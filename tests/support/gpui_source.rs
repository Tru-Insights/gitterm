//! Source shared by the GPUI ownership and performance guards.
//! Walk the macOS application modules, including both shipped optional feature
//! variants. Follow Rust module declarations and literal include! paths.
#![allow(dead_code)] // Each integration binary uses a different part of the scanner.
use proc_macro2::{Delimiter, Span, TokenStream, TokenTree};
use std::{
    collections::HashSet,
    fs,
    ops::Range,
    path::{Path, PathBuf},
};
use syn::{punctuated::Punctuated, spanned::Spanned, visit::Visit, Meta, Token, UseTree};

pub fn shipped(attrs: &[syn::Attribute]) -> bool {
    included(attrs, false)
}

pub fn client_core(attrs: &[syn::Attribute]) -> bool {
    included(attrs, true)
}

fn included(attrs: &[syn::Attribute], client_core: bool) -> bool {
    attrs.iter().all(|attr| {
        if attr
            .path()
            .segments
            .last()
            .is_some_and(|part| part.ident == "test")
        {
            return false;
        }
        !attr.path().is_ident("cfg")
            || attr
                .parse_args::<Meta>()
                .ok()
                .and_then(|m| cfg(&m, client_core))
                != Some(false)
    })
}

// Unknown target predicates and optional features can be active. Preserve both
// branches when their value is unknown.
fn cfg(meta: &Meta, client_core: bool) -> Option<bool> {
    match meta {
        Meta::Path(path) if path.is_ident("test") || path.is_ident("windows") => Some(false),
        Meta::Path(path) if path.is_ident("unix") => Some(true),
        Meta::NameValue(pair) => {
            let syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(value),
                ..
            }) = &pair.value
            else {
                return None;
            };
            if pair.path.is_ident("target_os") {
                return Some(value.value() == "macos");
            }
            if pair.path.is_ident("feature") && value.value() == "test-local-pty" {
                return Some(false);
            }
            if client_core
                && pair.path.is_ident("feature")
                && matches!(
                    value.value().as_str(),
                    "agent-host" | "claude-native-host" | "acp-host" | "agent-connection-secrets"
                )
            {
                return Some(false);
            }
            None
        }
        Meta::List(list) => {
            let predicates = list
                .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                .unwrap();
            let mut values = predicates.iter().map(|meta| cfg(meta, client_core));
            if list.path.is_ident("not") {
                return values.next().flatten().map(|v| !v);
            }
            let all = list.path.is_ident("all");
            let any = list.path.is_ident("any");
            if !all && !any {
                return None;
            }
            let mut unknown = false;
            for value in values {
                match value {
                    Some(value) if value == any => return Some(any),
                    None => unknown = true,
                    _ => {}
                }
            }
            (!unknown).then_some(all)
        }
        _ => None,
    }
}

type Include = fn(&[syn::Attribute]) -> bool;

pub fn walk(gpui: &Path, mut visit: impl FnMut(&Path, &str, &syn::File)) {
    let gpui = gpui.canonicalize().unwrap();
    let mut visited = HashSet::new();
    let mut packages = vec![gpui.clone()];
    let crates = gpui.join("crates");
    packages.extend(
        fs::read_dir(crates)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|package| package.join("Cargo.toml").is_file()),
    );
    for package in packages {
        let cargo: toml::Value = fs::read_to_string(package.join("Cargo.toml"))
            .unwrap()
            .parse()
            .unwrap();
        let default_paths = [("lib", "src/lib.rs"), ("bin", "src/main.rs")];
        for (target, default) in default_paths {
            let paths: Vec<_> = match cargo.get(target) {
                Some(toml::Value::Array(bins)) => bins
                    .iter()
                    .map(|bin| {
                        bin.get("path")
                            .and_then(toml::Value::as_str)
                            .unwrap_or(default)
                    })
                    .collect(),
                Some(lib) => vec![lib
                    .get("path")
                    .and_then(toml::Value::as_str)
                    .unwrap_or(default)],
                None => vec![default],
            };
            for path in paths
                .into_iter()
                .map(|path| package.join(path))
                .filter(|p| p.is_file())
            {
                let directory = path.parent().unwrap();
                walk_file(&gpui, &path, directory, shipped, &mut visited, &mut visit);
            }
        }
    }
}

pub fn walk_client_core(repo: &Path, mut visit: impl FnMut(&Path, &str, &syn::File)) {
    let repo = repo.canonicalize().unwrap();
    let mut visited = HashSet::new();
    for package in ["gitterm-core", "gitterm-browser"] {
        let directory = repo.join("crates").join(package).join("src");
        walk_file(
            &repo,
            &directory.join("lib.rs"),
            &directory,
            client_core,
            &mut visited,
            &mut visit,
        );
    }
}

fn walk_file(
    gpui: &Path,
    path: &Path,
    directory: &Path,
    include: Include,
    visited: &mut HashSet<PathBuf>,
    visit: &mut impl FnMut(&Path, &str, &syn::File),
) {
    let path = path
        .canonicalize()
        .unwrap_or_else(|e| panic!("resolve {}: {e}", path.display()));
    if !visited.insert(path.clone()) {
        return;
    }
    let source = fs::read_to_string(&path).unwrap();
    let file = syn::parse_file(&source).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()));
    if !include(&file.attrs) {
        return;
    }
    visit(
        path.strip_prefix(gpui)
            .expect("shipped GPUI module outside gpui"),
        &source,
        &file,
    );
    walk_items(gpui, &path, directory, &file.items, include, visited, visit);
}

fn walk_items(
    gpui: &Path,
    path: &Path,
    directory: &Path,
    items: &[syn::Item],
    include: Include,
    visited: &mut HashSet<PathBuf>,
    visit: &mut impl FnMut(&Path, &str, &syn::File),
) {
    for item in items {
        match item {
            syn::Item::Mod(module) if include(&module.attrs) => {
                let name = module.ident.to_string();
                let child_dir = directory.join(&name);
                if let Some((_, items)) = &module.content {
                    walk_items(gpui, path, &child_dir, items, include, visited, visit);
                    continue;
                }
                let explicit = module.attrs.iter().find_map(|attr| {
                    let Meta::NameValue(pair) = &attr.meta else {
                        return None;
                    };
                    if !pair.path.is_ident("path") {
                        return None;
                    }
                    let syn::Expr::Lit(syn::ExprLit {
                        lit: syn::Lit::Str(value),
                        ..
                    }) = &pair.value
                    else {
                        panic!("invalid path attribute on {name}");
                    };
                    Some(path.parent().unwrap().join(value.value()))
                });
                let default_file = directory.join(format!("{name}.rs"));
                let (file, module_dir) = if let Some(file) = explicit {
                    let dir = file.parent().unwrap().to_path_buf();
                    (file, dir)
                } else if default_file.is_file() {
                    (default_file, child_dir)
                } else {
                    (child_dir.join("mod.rs"), child_dir)
                };
                walk_file(gpui, &file, &module_dir, include, visited, visit);
            }
            syn::Item::Macro(item) if item.mac.path.is_ident("include") && include(&item.attrs) => {
                let literal: syn::LitStr = item.mac.parse_body().expect("shipped include! path");
                let file = path.parent().unwrap().join(literal.value());
                walk_file(gpui, &file, directory, include, visited, visit);
            }
            _ => {}
        }
    }
}

#[derive(Clone)]
pub struct Import {
    pub path: String,
    pub alias: String,
    pub span: Span,
    pub reexport: bool,
}

pub struct Production {
    excluded: Vec<Range<usize>>,
    pub imports: Vec<Import>,
}
impl Production {
    pub fn new(file: &syn::File) -> Self {
        Self::with_filter(file, shipped)
    }

    pub fn with_filter(file: &syn::File, include: Include) -> Self {
        let mut parsed = Parsed {
            include,
            rules: &[],
            excluded: Vec::new(),
            imports: Vec::new(),
            command_aliases: Vec::new(),
            uses: Vec::new(),
        };
        if include(&file.attrs) {
            parsed.visit_file(file);
        } else {
            parsed.excluded.push(file.span().byte_range());
        }
        Self {
            excluded: merged_ranges(parsed.excluded),
            imports: parsed.uses,
        }
    }

    pub fn code(&self, source: &str) -> String {
        let mut code = String::new();
        tokens(
            source.parse().unwrap(),
            &self.excluded,
            &mut code,
            &mut Vec::new(),
        );
        code
    }

    pub fn contains(&self, span: Span) -> bool {
        !excluded(&self.excluded, span.byte_range().start)
    }
}

struct Parsed {
    include: Include,
    rules: &'static [&'static str],
    excluded: Vec<Range<usize>>,
    imports: Vec<(usize, &'static str)>,
    command_aliases: Vec<String>,
    uses: Vec<Import>,
}

impl Parsed {
    fn exclude(&mut self, attrs: &[syn::Attribute], node: &impl Spanned) -> bool {
        let test_only = !(self.include)(attrs);
        if test_only {
            self.excluded.push(node.span().byte_range());
        }
        test_only
    }

    fn import(&mut self, tree: &UseTree, prefix: &str, reexport: bool) {
        let (path, alias) = match tree {
            UseTree::Path(path) => {
                self.import(&path.tree, &format!("{prefix}{}::", path.ident), reexport);
                return;
            }
            UseTree::Group(group) => {
                for item in &group.items {
                    self.import(item, prefix, reexport);
                }
                return;
            }
            UseTree::Name(name) if name.ident == "self" => {
                let path = prefix.trim_end_matches("::");
                (
                    path.to_owned(),
                    path.rsplit("::").next().unwrap().to_owned(),
                )
            }
            UseTree::Name(name) => (format!("{prefix}{}", name.ident), name.ident.to_string()),
            UseTree::Rename(rename) if rename.ident == "self" => (
                prefix.trim_end_matches("::").to_owned(),
                rename.rename.to_string(),
            ),
            UseTree::Rename(rename) => {
                if prefix.ends_with("process::") && rename.ident == "Command" {
                    self.command_aliases.push(rename.rename.to_string());
                }
                (
                    format!("{prefix}{}", rename.ident),
                    rename.rename.to_string(),
                )
            }
            UseTree::Glob(_) => (prefix.trim_end_matches("::").to_owned(), "*".to_owned()),
        };
        self.uses.push(Import {
            path: path.clone(),
            alias,
            span: tree.span(),
            reexport,
        });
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
    test_attr_node!(visit_item_macro, syn::ItemMacro);
    test_attr_node!(visit_item_foreign_mod, syn::ItemForeignMod);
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
    test_attr_node!(visit_expr_call, syn::ExprCall);
    test_attr_node!(visit_expr_method_call, syn::ExprMethodCall);
    test_attr_node!(visit_expr_macro, syn::ExprMacro);
    test_attr_node!(visit_expr_path, syn::ExprPath);
    test_attr_node!(visit_stmt_macro, syn::StmtMacro);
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
            self.import(
                &node.tree,
                "",
                !matches!(node.vis, syn::Visibility::Inherited),
            );
        }
    }
}

fn merged_ranges(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_unstable_by_key(|range| range.start);
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        match merged.last_mut() {
            Some(last) if last.end >= range.start => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    merged
}

fn excluded(ranges: &[Range<usize>], offset: usize) -> bool {
    let next = ranges.partition_point(|range| range.start <= offset);
    next > 0 && offset < ranges[next - 1].end
}

fn tokens(
    stream: TokenStream,
    ranges: &[Range<usize>],
    code: &mut String,
    offsets: &mut Vec<(usize, usize)>,
) {
    for token in stream {
        let span = token.span();
        let at = span.byte_range().start;
        if excluded(ranges, at) {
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
            tokens(group.stream(), ranges, code, offsets);
            code.push_str(close);
        } else {
            code.push_str(&token.to_string());
        }
    }
}

pub fn guarded_operations(
    source: &str,
    rules: &'static [&'static str],
) -> Vec<(usize, &'static str)> {
    let ast = syn::parse_file(source).expect("parse guarded Rust source");
    operations_in(source, &ast, rules)
}

pub fn operations_in(
    source: &str,
    ast: &syn::File,
    rules: &'static [&'static str],
) -> Vec<(usize, &'static str)> {
    // A match needs each identifier to occur in the source before token
    // normalization. Imported names also occur in the use declaration.
    let may_match = |rule: &&str| {
        rule.split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
            .max_by_key(|word| word.len())
            .is_some_and(|word| source.contains(word))
    };
    if !rules.iter().any(may_match) {
        return Vec::new();
    }
    let mut parsed = Parsed {
        include: shipped,
        rules,
        excluded: Vec::new(),
        imports: Vec::new(),
        command_aliases: Vec::new(),
        uses: Vec::new(),
    };
    parsed.visit_file(ast);
    let mut production = String::new();
    let mut offsets = Vec::new();
    tokens(
        source.parse().unwrap(),
        &merged_ranges(parsed.excluded),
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
