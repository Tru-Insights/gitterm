//! Stage 8 desktop ownership guard. Resolve imports before inspecting paths so
//! renames and public exports cannot hide an agent-only operation.
#[path = "support/client_ownership_core_scan.rs"]
mod client_ownership_core_scan;
#[path = "support/gpui_source.rs"]
mod gpui_source;

use gpui_source::{walk, Production};
use proc_macro2::{Span, TokenStream, TokenTree};
use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
};
use syn::{spanned::Spanned, visit::Visit, Expr, Lit};

const ACTIVATION: &str = "crates/shell/src/os_activation.rs";
const PREVIEW: &str = "crates/shell/src/chat/preview_agent.rs";
const PREVIEW_BUNDLE: &str = "crates/shell/src/preview_launch.rs";

const P1: &[&str] = &[r#""serve""#, r#""--preview-claude""#, "root", "cwd", "uid"];
const P2: &[&str] = &[r#""serve""#, r#""--preview-tasks""#, "scratch"];
const TASK_ENV: &[&str] = &[
    "env_clear()",
    "env(name,value)",
    r#"env("TMPDIR",scratch)"#,
    "current_dir(scratch)",
];
const INHERITED: &str = r#"["HOME","PATH","GITTERM_V6_CONFIG_DIR","GITTERM_V6_AGENT_CONFIG_DIR"]"#;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum Effect {
    Spawn,
    Listen,
    Write,
    Folder,
    Watch,
    Timer,
}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd)]
struct Site {
    effect: Effect,
    function: String,
    operation: String,
    line: usize,
    column: usize,
}

fn segments(path: &syn::Path) -> String {
    path.segments
        .iter()
        .map(|p| p.ident.to_string())
        .collect::<Vec<_>>()
        .join("::")
}

fn compact(source: &str) -> String {
    fn append(stream: TokenStream, code: &mut String) {
        for token in stream {
            if let TokenTree::Group(group) = token {
                use proc_macro2::Delimiter::*;
                let (open, close) = match group.delimiter() {
                    Parenthesis => ("(", ")"),
                    Bracket => ("[", "]"),
                    Brace => ("{", "}"),
                    None => ("", ""),
                };
                code.push_str(open);
                append(group.stream(), code);
                code.push_str(close);
            } else {
                code.push_str(&token.to_string());
            }
        }
    }
    let mut code = String::new();
    append(source.parse().unwrap(), &mut code);
    code
}

fn folder_operation(name: &str) -> bool {
    matches!(
        name,
        "is_dir"
            | "exists"
            | "try_exists"
            | "read_dir"
            | "metadata"
            | "symlink_metadata"
            | "canonicalize"
            | "is_file"
            | "is_symlink"
            | "read_link"
    )
}

fn listener_method(name: &str) -> bool {
    matches!(
        name,
        "serve" | "serve_with_shutdown" | "serve_with_incoming" | "listen" | "bind"
    )
}

fn workspace_folder_method(name: &str) -> bool {
    matches!(
        name,
        "normalize_repos"
            | "repo"
            | "repo_key"
            | "edit_repo"
            | "edit_desktop_sessions"
            | "edit_desktop_sessions_for_session"
            | "open_worktree_tab"
            | "env_for_workspace"
            | "workspace_env"
            | "stale_env_copies"
            | "join_discovered_repos"
            | "join_discovered_repos_at"
    )
}

fn classify(path: &str) -> Option<Effect> {
    let (prefix, name) = path.rsplit_once("::").unwrap_or(("", path));
    let parent = prefix.rsplit("::").next().unwrap();
    if matches!(
        name,
        "posix_spawn" | "posix_spawnp" | "fork" | "vfork" | "execve" | "execvp" | "popen"
    ) || path.contains("process::Command")
        || prefix == "async_process" && name == "Command"
        || path.starts_with("async_process::Command::")
        || parent == "libc" && name == "system"
        || matches!(path, "std::process" | "tokio::process")
        || matches!(name, "launch_command" | "launch_quiet_command") && parent == "editor"
    {
        return Some(Effect::Spawn);
    }
    if matches!(
        name,
        "ListenerBind" | "prepare_listener" | "start_server_on" | "TcpSocket" | "UnixDatagram"
    ) || matches!(parent, "TcpSocket" | "UnixDatagram")
        || listener_method(name)
            && matches!(
                parent,
                "TcpListener"
                    | "UnixListener"
                    | "UdpSocket"
                    | "TcpSocket"
                    | "UnixDatagram"
                    | "Socket"
                    | "libc"
            )
        || listener_method(name) && matches!(parent, "warp" | "axum")
        || parent == "libc" && matches!(name, "accept" | "accept4")
        || name == "start_server" && parent == "log_server"
    {
        return Some(Effect::Listen);
    }
    if path.starts_with("tempfile::")
        || path == "tempfile"
        || parent == "fs"
            && matches!(
                name,
                "write"
                    | "copy"
                    | "create_dir"
                    | "create_dir_all"
                    | "rename"
                    | "remove_file"
                    | "remove_dir"
                    | "remove_dir_all"
                    | "hard_link"
                    | "set_permissions"
            )
        || name == "symlink" && path.contains("::unix::fs::")
        || name == "create" && parent == "DirBuilder"
        || parent == "File" && matches!(name, "create" | "create_new" | "set_len")
        || parent == "OpenOptions"
            && matches!(
                name,
                "write" | "append" | "truncate" | "create" | "create_new"
            )
        || matches!(
            name,
            "atomic_write" | "atomic_write_json" | "write_atomically" | "create_private_dir"
        )
        || name == "launch_instructions" && parent == "guidelines"
        || matches!(name, "write" | "remove") && parent == "stage4_outbox"
        || matches!(name, "terminal_command" | "terminal_command_for_desktop")
            && path.contains("task_host::command::")
        || name == "from_roots" && path.ends_with("PreviewContext::from_roots")
        || name.starts_with("acquire") && parent == "StateLock"
        || matches!(
            name,
            "maintain" | "maintain_cancellable" | "maintain_projected_cancellable"
        ) && parent == "turn_snapshots"
        || parent == "libc"
            && matches!(
                name,
                "mkdir"
                    | "unlink"
                    | "unlinkat"
                    | "rename"
                    | "truncate"
                    | "ftruncate"
                    | "open"
                    | "openat"
                    | "creat"
                    | "symlink"
                    | "link"
                    | "rmdir"
                    | "mkdirat"
                    | "renameat"
                    | "chmod"
                    | "mkstemp"
            )
    {
        return Some(Effect::Write);
    }
    if matches!(
        name,
        "recommended_watcher" | "FSEventStreamCreate" | "FSEventStreamCreateRelativeToDevice"
    ) || parent == "libc" && matches!(name, "kqueue" | "kevent")
        || name == "new"
            && matches!(
                parent,
                "RecommendedWatcher" | "PollWatcher" | "FsEventWatcher" | "INotifyWatcher"
            )
    {
        return Some(Effect::Watch);
    }
    if path.starts_with("std::thread::") && matches!(name, "spawn" | "Builder" | "new" | "sleep")
        || path == "smol::Timer"
        || path.starts_with("smol::Timer::")
        || path.starts_with("tokio::runtime::Builder")
        || parent == "time" && matches!(name, "sleep" | "interval" | "timeout" | "timeout_at")
    {
        return Some(Effect::Timer);
    }
    if folder_operation(name) && matches!(parent, "fs" | "Path" | "PathBuf" | "File" | "DirEntry")
        || parent == "libc" && matches!(name, "pathconf" | "stat" | "lstat" | "access")
        || parent == "RepoKey" && matches!(name, "local" | "of_config")
        || parent == "RepoConfig" && name == "key"
        || parent == "guidelines" && name == "repo_key"
        || parent == "workspace_config"
            && matches!(
                name,
                "detect_run_command"
                    | "fold_worktree_checkout_path"
                    | "check_remove_repo"
                    | "initial_workspace"
            )
        || matches!(parent, "WorkspaceConfig" | "WorkspacesFile") && workspace_folder_method(name)
    {
        return Some(Effect::Folder);
    }
    None
}

struct Inspect<'s> {
    source: &'s str,
    production: Production,
    function: String,
    aliases: HashMap<String, Vec<String>>,
    globs: Vec<String>,
    sites: BTreeSet<Site>,
    strings: BTreeSet<String>,
    arguments: Vec<String>,
    environment: Vec<String>,
    scoped_task_environment: bool,
    command_body: Option<String>,
    options: Vec<BTreeSet<String>>,
    client_spawn: Option<&'static str>,
}

impl Inspect<'_> {
    fn resolved(&self, raw: &str) -> BTreeSet<String> {
        let mut pending = vec![(raw.to_owned(), BTreeSet::<String>::new())];
        let mut results = BTreeSet::new();
        while let Some((path, mut expanded)) = pending.pop() {
            let (head, tail) = path.split_once("::").unwrap_or((&path, ""));
            if let Some(paths) = self.aliases.get(head) {
                if expanded.insert(head.to_owned()) {
                    for target in paths {
                        let replacement = if tail.is_empty() {
                            target.clone()
                        } else {
                            format!("{target}::{tail}")
                        };
                        pending.push((replacement, expanded.clone()));
                    }
                }
            }
            if !expanded.contains("*") {
                expanded.insert("*".into());
                for glob in &self.globs {
                    pending.push((format!("{glob}::{path}"), expanded.clone()));
                }
            }
            results.insert(path);
        }
        results
    }

    fn option_builder(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Path(path) => path.path.get_ident().is_some_and(|ident| {
                let name = ident.to_string();
                self.options.iter().rev().any(|scope| scope.contains(&name))
            }),
            Expr::MethodCall(call) => self.option_builder(&call.receiver),
            Expr::Call(call) => match call.func.as_ref() {
                Expr::Path(path)
                    if path
                        .path
                        .segments
                        .last()
                        .is_some_and(|part| part.ident == "new" || part.ident == "options") =>
                {
                    self.resolved(&segments(&path.path)).iter().any(|path| {
                        path.ends_with("OpenOptions::new")
                            || path.ends_with("File::options")
                            || path.ends_with("DirBuilder::new")
                    })
                }
                _ => false,
            },
            _ => false,
        }
    }

    fn code(&self, span: Span) -> String {
        compact(&self.source[span.byte_range()])
    }

    fn site(&mut self, effect: Effect, operation: String, span: Span) {
        self.sites.insert(Site {
            effect,
            function: self.function.clone(),
            operation,
            line: span.start().line,
            column: span.start().column + 1,
        });
    }

    fn effect_for_path(&self, path: &str) -> Option<Effect> {
        classify(path).or_else(|| {
            let head = path.split("::").next().unwrap();
            if self.aliases.contains_key(head) || !self.globs.is_empty() {
                self.resolved(path).iter().find_map(|path| classify(path))
            } else {
                None
            }
        })
    }

    fn path_site(&mut self, path: &str, span: Span, expression: Option<Span>) {
        if let Some(effect) = self.effect_for_path(path) {
            let code = expression.map_or_else(|| path.to_owned(), |span| self.code(span));
            self.site(effect, code, span);
        }
    }

    fn function(&mut self, name: &syn::Ident, body: &syn::Block) {
        let parent = std::mem::replace(&mut self.function, name.to_string());
        let before = self.sites.len();
        self.visit_block(body);
        if self.sites.len() > before
            && self.sites.iter().any(|site| {
                site.function == self.function
                    && site.effect == Effect::Spawn
                    && site.operation.starts_with("Command::new(")
            })
        {
            self.command_body = Some(self.code(body.span()));
        }
        self.function = parent;
    }

    fn spawn_arguments(
        &mut self,
        spawn: Option<&'static str>,
        arguments: &syn::punctuated::Punctuated<Expr, syn::Token![,]>,
    ) {
        let previous = self.client_spawn;
        for argument in arguments {
            let mut body = argument;
            while let Expr::Paren(paren) = body {
                body = &paren.expr;
            }
            if matches!(body, Expr::Closure(_) | Expr::Async(_)) {
                self.client_spawn = spawn.or(previous);
            }
            self.visit_expr(argument);
            self.client_spawn = previous;
        }
    }

    fn macro_paths(&mut self, tokens: TokenStream) {
        let mut iter = tokens.into_iter().peekable();
        let mut after_dot = false;
        while let Some(token) = iter.next() {
            let method = std::mem::replace(&mut after_dot, false);
            match token {
                TokenTree::Ident(ident) => {
                    let span = ident.span();
                    let mut path = ident.to_string();
                    while matches!(iter.peek(), Some(TokenTree::Punct(p)) if p.as_char() == ':' && p.spacing() == proc_macro2::Spacing::Joint)
                    {
                        iter.next();
                        iter.next();
                        let Some(TokenTree::Ident(next)) = iter.next() else {
                            break;
                        };
                        path.push_str("::");
                        path.push_str(&next.to_string());
                    }
                    self.path_site(&path, span, None);
                    if method
                        && matches!(iter.peek(), Some(TokenTree::Group(group))
                        if group.delimiter() == proc_macro2::Delimiter::Parenthesis)
                    {
                        let effect = match path.as_str() {
                            "arg" | "args" => {
                                self.arguments.push("<macro argument setter>".into());
                                None
                            }
                            "env" | "envs" | "env_clear" | "env_remove" | "current_dir" => {
                                self.environment.push("<macro environment setter>".into());
                                None
                            }
                            name if folder_operation(name) => Some(Effect::Folder),
                            name if listener_method(name) => Some(Effect::Listen),
                            "set_len" | "create_private_dir" | "flush_outbox" => {
                                Some(Effect::Write)
                            }
                            _ => None,
                        };
                        if let Some(effect) = effect {
                            self.site(effect, format!("macro method .{path}(…)"), span);
                        }
                    }
                }
                TokenTree::Group(group) => self.macro_paths(group.stream()),
                TokenTree::Literal(literal) => {
                    if let Ok(value) = syn::parse_str::<syn::LitStr>(&literal.to_string()) {
                        self.strings.insert(value.value());
                    }
                }
                TokenTree::Punct(punct) => after_dot = punct.as_char() == '.',
            }
        }
    }
}

impl<'ast> Visit<'ast> for Inspect<'_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        // The import pass has already expanded nested uses and public exports.
        if self.production.contains(item.span()) {
            syn::visit::visit_item(self, item);
        }
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        self.function(&item.sig.ident, &item.block);
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if self.production.contains(item.span()) {
            self.function(&item.sig.ident, &item.block);
        }
    }

    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        if self.production.contains(item.span()) {
            if let Some(body) = &item.default {
                self.function(&item.sig.ident, body);
            }
        }
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        if !self.production.contains(block.span()) {
            return;
        }
        let args = self.arguments.len();
        let env = self.environment.len();
        self.options.push(BTreeSet::new());
        syn::visit::visit_block(self, block);
        self.options.pop();
        if self.arguments[args..]
            .iter()
            .map(String::as_str)
            .eq(P2.iter().copied())
            && self.environment[env..]
                .iter()
                .map(String::as_str)
                .eq(TASK_ENV.iter().copied())
        {
            self.scoped_task_environment = true;
        }
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        if !self.production.contains(local.span()) {
            return;
        }
        let pat = match &local.pat {
            syn::Pat::Type(typed) => typed.pat.as_ref(),
            pat => pat,
        };
        if let (syn::Pat::Ident(binding), Some(init)) = (pat, &local.init) {
            if self.option_builder(&init.expr) {
                self.options
                    .last_mut()
                    .unwrap()
                    .insert(binding.ident.to_string());
            }
        }
        syn::visit::visit_local(self, local);
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        if !self.production.contains(expr.span()) {
            return;
        }
        match expr {
            Expr::Call(call) => {
                if let Expr::Path(path) = call.func.as_ref() {
                    let path_name = segments(&path.path);
                    self.path_site(&path_name, path.span(), Some(call.span()));
                    let spawn = (path_name == "tokio::spawn"
                        || path_name == "tokio::task::spawn"
                        || self
                            .aliases
                            .contains_key(path_name.split("::").next().unwrap())
                            && self.resolved(&path_name).iter().any(|path| {
                                matches!(path.as_str(), "tokio::spawn" | "tokio::task::spawn")
                            }))
                    .then_some("tokio::spawn");
                    self.spawn_arguments(spawn, &call.args);
                    return;
                }
            }
            Expr::Path(path) => {
                self.path_site(&segments(&path.path), path.span(), Some(path.span()))
            }
            Expr::MethodCall(call) => {
                self.visit_expr(&call.receiver);
                let name = call.method.to_string();
                let spawn = match (&*call.receiver, name.as_str()) {
                    (Expr::Path(path), name) if path.path.is_ident("cx") => match name {
                        "spawn" => Some("cx.spawn"),
                        "spawn_in" => Some("cx.spawn_in"),
                        "background_spawn" => Some("cx.background_spawn"),
                        _ => None,
                    },
                    (Expr::MethodCall(receiver), "spawn")
                        if receiver.method == "background_executor" =>
                    {
                        Some("background_executor().spawn")
                    }
                    _ => None,
                };
                self.spawn_arguments(spawn, &call.args);
                let spell = |expr: &Expr| self.code(expr.span()).trim_start_matches('&').to_owned();
                match name.as_str() {
                    "arg" => self
                        .arguments
                        .extend(call.args.iter().map(spell).collect::<Vec<_>>()),
                    "args" => {
                        let items = match call.args.first() {
                            Some(Expr::Array(array)) => array.elems.iter().map(spell).collect(),
                            _ => vec!["<dynamic argument list>".into()],
                        };
                        self.arguments.extend(items);
                    }
                    "env" | "env_clear" | "envs" | "env_remove" | "current_dir" => {
                        let args = call.args.iter().map(spell).collect::<Vec<_>>().join(",");
                        self.environment.push(format!("{name}({args})"));
                    }
                    _ => {}
                }
                let effect = match name.as_str() {
                    "timer" => Some(Effect::Timer),
                    name if folder_operation(name)
                        || workspace_folder_method(name)
                        || name == "key" && call.args.is_empty() =>
                    {
                        Some(Effect::Folder)
                    }
                    name if listener_method(name) => Some(Effect::Listen),
                    "set_len" | "create_private_dir" | "flush_outbox" => Some(Effect::Write),
                    "write" | "append" | "truncate" | "create" | "create_new"
                        if call.args.first().is_some_and(
                            |arg| matches!(arg, Expr::Lit(lit) if matches!(lit.lit, Lit::Bool(_))),
                        ) || self.option_builder(&call.receiver) =>
                    {
                        Some(Effect::Write)
                    }
                    _ => None,
                };
                if let Some(effect) = effect {
                    // The call expression pins both the operand and its arguments.
                    self.site(effect, self.code(call.span()), call.method.span());
                }
                return;
            }
            Expr::Loop(loop_) if let Some(spawn) = self.client_spawn => {
                self.site(
                    Effect::Timer,
                    format!("loop in {spawn}"),
                    loop_.loop_token.span,
                );
            }
            Expr::While(loop_) if let Some(spawn) = self.client_spawn => {
                self.site(
                    Effect::Timer,
                    format!("while in {spawn}"),
                    loop_.while_token.span,
                );
            }
            _ => {}
        }
        syn::visit::visit_expr(self, expr);
    }

    fn visit_type_path(&mut self, path: &'ast syn::TypePath) {
        if self.production.contains(path.span()) {
            self.path_site(&segments(&path.path), path.span(), Some(path.span()));
            syn::visit::visit_type_path(self, path);
        }
    }

    fn visit_lit_str(&mut self, literal: &'ast syn::LitStr) {
        self.strings.insert(literal.value());
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        use syn::parse::Parser as _;
        let rust_arguments = mac.path.segments.last().is_some_and(|name| {
            matches!(
                name.ident.to_string().as_str(),
                "ensure"
                    | "assert"
                    | "assert_eq"
                    | "assert_ne"
                    | "debug_assert"
                    | "debug_assert_eq"
            )
        });
        let args = rust_arguments
            .then(|| {
                syn::punctuated::Punctuated::<Expr, syn::Token![,]>::parse_terminated
                    .parse2(mac.tokens.clone())
                    .ok()
            })
            .flatten();
        if let Some(args) = args {
            for arg in &args {
                self.visit_expr(arg);
            }
            return;
        }
        self.macro_paths(mac.tokens.clone());
    }
}

fn inspect(source: &str) -> Inspect<'_> {
    let file = syn::parse_file(source).expect("parse GPUI guard input");
    inspect_file(source, &file)
}

fn inspect_file<'s>(source: &'s str, file: &syn::File) -> Inspect<'s> {
    inspect_with(source, file, Production::new(file))
}

fn inspect_with<'s>(source: &'s str, file: &syn::File, production: Production) -> Inspect<'s> {
    let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
    let mut globs = Vec::new();
    for item in &production.imports {
        if item.alias == "*" {
            if matches!(
                item.path.as_str(),
                "std::fs"
                    | "tokio::fs"
                    | "std::process"
                    | "tokio::process"
                    | "smol::process"
                    | "async_process"
                    | "std::net"
                    | "tokio::net"
                    | "libc"
            ) {
                globs.push(item.path.clone());
            }
        } else if item.alias != item.path {
            aliases
                .entry(item.alias.clone())
                .or_default()
                .push(item.path.clone());
        }
    }
    let mut inspect = Inspect {
        source,
        production,
        aliases,
        globs,
        function: String::new(),
        sites: BTreeSet::new(),
        strings: BTreeSet::new(),
        arguments: Vec::new(),
        environment: Vec::new(),
        scoped_task_environment: false,
        command_body: None,
        options: Vec::new(),
        client_spawn: None,
    };
    for item in inspect.production.imports.clone() {
        let operation = format!("use {}", item.path);
        if let Some(effect) = inspect.effect_for_path(&item.path) {
            inspect.site(effect, operation.clone(), item.span);
        }
        if item.reexport {
            for path in inspect.resolved(&item.path) {
                let effect = match path.as_str() {
                    "std::fs"
                    | "tokio::fs"
                    | "std::fs::File"
                    | "tokio::fs::File"
                    | "std::fs::OpenOptions"
                    | "tokio::fs::OpenOptions" => Effect::Write,
                    "std::net"
                    | "tokio::net"
                    | "std::os::unix::net"
                    | "std::net::TcpListener"
                    | "tokio::net::TcpListener"
                    | "std::os::unix::net::UnixListener"
                    | "tokio::net::UnixListener" => Effect::Listen,
                    _ => continue,
                };
                inspect.site(effect, operation.clone(), item.span);
            }
        }
    }
    inspect.visit_file(file);
    inspect
}

type Exception = (&'static str, &'static str, &'static str, &'static str);

// Each tuple is a file, containing function, exact operation and reason.
#[rustfmt::skip]
const WRITES: &[Exception] = &[
    ("crates/shell/src/task_host_preview.rs", "compatibility_seed", "std::fs::copy(&seed,&seed_target)", "P2 compatibility task seed"),
    ("crates/shell/src/task_host_preview.rs", "compatibility_seed", "roots.create_private_dir(&preview_desktop)", "P2 compatibility desktop root"),
    ("crates/shell/src/task_host_preview.rs", "compatibility_seed", "tempfile::Builder::new()", "P2 compatibility scratch (removed at Stage 9)"),
    ("crates/shell/src/task_host.rs", "start_with", "HostLock::acquire(roots.root())", "Preview .task-host.lock lifetime lease"),
    ("crates/shell/src/task_host.rs", "start_with", "roots.create_private_dir(roots.root())", "Preview lease root"),
    ("crates/shell/src/stage4_live.rs", "flush_outbox", "outbox::write(&self.0.gpui_root,pending)", "retain unsent presentation changes on quit"),
    ("crates/shell/src/stage4_live.rs", "send_loop", "outbox::remove(&self.0.gpui_root)", "clear presentation outbox after replay"),
    ("crates/shell/src/live.rs", "remember_first_live_source", "gitterm_core::atomic_file::write_atomically(&path,&serde_json::to_vec(source)?)", "pre-floor live-source.json"),
    ("crates/shell/src/live.rs", "remember_first_live_source", "std::fs::create_dir_all(path.parent().context(\"Live preference has no parent\")?)", "first Live launch preference parent"),
    ("crates/shell/src/lib.rs", "open_shell", "flushing.flush_outbox()", "quit-time presentation outbox"),
    ("crates/shell/src/lib.rs", "open_shell", "preview::PreviewContext::from_roots(roots)", ".writer lease and its parent"),
    ("crates/shell/src/lifetime.rs", "check_live_startup", "StateLock::acquire_named_in_existing_root(roots.root(),name)", ".stage4-n-client.lock cutover lease"),
    ("crates/shell/src/lifetime.rs", "check_live_startup", "roots.create_private_dir(roots.root())", "client lease root"),
    ("crates/shell/src/lifetime.rs", "check_client_startup", "StateLock::acquire(roots.root())", ".task-host.lock lifetime lease"),
    ("crates/shell/src/lifetime.rs", "check_client_startup", "StateLock::acquire_named_in_existing_root(roots.root(),name)", ".stage4-v-client.lock cutover lease"),
    ("crates/shell/src/lifetime.rs", "check_client_startup", "roots.create_private_dir(roots.root())", "client lease root"),
    ("src/stderr_log.rs", "prepare_log", "std::fs::create_dir_all(config_dir)", "W4: ensure the diagnostic log's parent"),
    ("src/stderr_log.rs", "prepare_log", "options.create(true)", "W4: create GPUI stderr log"),
    ("src/stderr_log.rs", "prepare_log", "options.create(true).append(true)", "W4: append GPUI stderr"),
    ("src/stderr_log.rs", "rotate_if_oversized", "std::fs::remove_file(&rotated)", "W4: remove the expired diagnostic log"),
    ("src/stderr_log.rs", "rotate_if_oversized", "std::fs::rename(path,rotated)", "W4: rotate the diagnostic log"),
    ("crates/shell/src/safe_mode.rs", "enter", "roots.create_private_dir(roots.root())", "W7: ensure the Safe Mode marker parent"),
    ("crates/shell/src/safe_mode.rs", "begin", "std::fs::write(&path,&token)", "W7: record this launch for crash-loop recovery"),
    ("crates/shell/src/safe_mode.rs", "clear", "std::fs::remove_file(&self.path)", "W7: clear this launch's marker"),
    ("crates/shell/src/startup_retry.rs", "configure_from", "std::fs::remove_file(path)", "W11: consume the automatic retry marker"),
    ("crates/shell/src/startup_retry.rs", "mark_restart", "std::fs::File::create_new(path)", "W11: write the empty automatic retry marker"),
];

// Pin other probes by operand so a new call still needs a workspace-path review.
#[rustfmt::skip]
const OTHER_FOLDERS: &[Exception] = &[
    ("crates/shell/src/workspace_bar.rs", "project_home", "entry.key()", "pull request identity"),
    ("crates/shell/src/workspace_bar.rs", "project_home", "entry.key()", "pull request identity"),
    ("crates/shell/src/workspace_bar.rs", "project_home", "next.entry.key()", "pull request identity"),
    ("crates/shell/src/workspace_bar.rs", "project_home", "pr.key()", "pull request identity"),
    ("crates/shell/src/data.rs", "read_projected", "pr.key()", "pull request identity"),
    ("crates/shell/src/data.rs", "read_projected", "pr.key()", "pull request identity"),
    ("crates/shell/src/work_sidebar.rs", "pull_request_rows", "row.entry.key()", "pull request identity"),
    ("crates/shell/src/work_sidebar.rs", "confirm_model", "row.entry.key()", "pull request identity"),
    ("crates/shell/src/lib.rs", "guard_app_shortcut", "key.key()", "keyboard binding"),
    ("crates/shell/src/lib.rs", "bottom_repos", "self.task_directories.repo_key(&dir)", "task projection uses its already published checkout identity"),
    ("crates/review/src/fixture.rs", "load", "dir.canonicalize()", "Explicit review fixture directory"),
    ("crates/review/src/fixture.rs", "load", "root.join(relative).canonicalize()", "Keep review fixture patches inside the supplied fixture directory"),
    ("crates/shell/src/task_host_preview.rs", "task_link", "metadata.is_file()", "scratch task endpoint token is a regular file"),
    ("crates/shell/src/task_host_preview.rs", "task_link", "std::fs::symlink_metadata(token)", "scratch task endpoint token metadata"),
    ("crates/shell/src/preview_launch.rs", "bundled_binary", "binary.symlink_metadata()?.is_file()", "bundle compatibility executable is a regular file"),
    ("crates/shell/src/preview_launch.rs", "bundled_binary", "binary.symlink_metadata()", "bundle compatibility executable metadata"),
    ("crates/shell/src/preview_launch.rs", "bundle", "std::env::current_exe()?.canonicalize()", "current app bundle"),
    ("crates/shell/src/os_activation.rs", "preview_installation_absent", "path.symlink_metadata()", "installed agent service or token"),
    ("crates/shell/src/os_activation.rs", "validate_plist", "metadata.is_file()", "installed launchd property list is a regular file"),
    ("crates/shell/src/chat/resume.rs", "submit_with", "std::fs::canonicalize(live.services.state_root())", "desktop state root identity"),
    ("crates/shell/src/chat/provider.rs", "resolve_provider_path", "std::fs::canonicalize(&resolved)", "configured provider executable"),
    ("crates/shell/src/agent_lifecycle/connection.rs", "is_recorded_package", "path.canonicalize()", "installed app bundle"),
    ("crates/shell/src/agent_lifecycle/connection.rs", "environment", "exe.canonicalize()", "current app bundle"),
    ("crates/shell/src/chat/preview_agent.rs", "validate_endpoint", "endpoint.token_file.canonicalize()", "scratch endpoint containment"),
    ("crates/shell/src/chat/preview_agent.rs", "validate_endpoint", "metadata.is_file()", "scratch endpoint regular token file"),
    ("crates/shell/src/chat/preview_agent.rs", "validate_endpoint", "endpoint.token_file.symlink_metadata()", "scratch endpoint token metadata"),
    ("crates/review/src/repo.rs", "review", "error.metadata()", "tonic status metadata"),
    ("crates/shell/src/repo_client.rs", "run", "error.metadata()", "tonic status metadata"),
    ("crates/shell/src/agent_lifecycle/connection.rs", "classify", "inspection.exists()", "installed service state"),
    ("crates/shell/src/chat/provider.rs", "resolve_provider_path", "std::fs::symlink_metadata(&resolved)", "configured provider executable"),
    ("crates/shell/src/lib.rs", "with_owner_settings", "state.store.path.exists()", "desktop settings document"),
    ("crates/shell/src/lifetime.rs", "check", "marker.try_exists()", "legacy root recovery marker"),
    ("crates/shell/src/os_activation.rs", "exists", "self.plist.symlink_metadata()", "installed launchd property list"),
    ("crates/shell/src/os_activation.rs", "exists", "self.root().join(\"token\").exists()", "installed service token"),
    ("crates/shell/src/os_activation.rs", "installed_for_auto_detection", "Installation::new(home).exists()", "detect the installed agent for startup"),
    ("crates/shell/src/os_activation.rs", "validate_plist", "fs::symlink_metadata(&self.plist)", "validate the installed launchd property list"),
    ("crates/shell/src/os_activation.rs", "validate_plist", "file.metadata()", "verify the same opened launchd property list descriptor"),
    ("crates/shell/src/safe_mode.rs", "exists", "std::fs::metadata(path)", "Safe Mode marker"),
    ("crates/shell/src/view_preferences.rs", "restore_view_preferences", "std::fs::metadata(&state.store.path)", "desktop settings document"),
    ("src/stderr_log.rs", "rotate_if_oversized", "std::fs::metadata(path)", "GPUI diagnostic log size"),
];

struct Observed {
    file: String,
    sites: BTreeSet<Site>,
    spawn_errors: Vec<&'static str>,
}

static OBSERVED: std::sync::LazyLock<Vec<Observed>> = std::sync::LazyLock::new(|| {
    let mut observations = Vec::new();
    let gpui = Path::new(env!("CARGO_MANIFEST_DIR")).join("gpui");
    walk(&gpui, |file, source, ast| {
        let file = file.to_str().unwrap().replace('\\', "/");
        let inspection = inspect_file(source, ast);
        let spawn_errors = match file.as_str() {
            ACTIVATION => activation(&inspection),
            PREVIEW => preview(&inspection),
            PREVIEW_BUNDLE => preview_bundle(&inspection),
            _ => Vec::new(),
        };
        let mut spawn_errors = spawn_errors;
        spawn_errors.extend(preview_resolver(&inspection, file == PREVIEW));
        observations.push(Observed {
            file,
            sites: inspection.sites,
            spawn_errors,
        });
    });
    observations
});

fn check(effect: Effect, allowed: &[Exception]) -> Vec<String> {
    let mut unused = allowed.to_vec();
    let mut violations = Vec::new();
    for Observed {
        file,
        sites,
        spawn_errors,
    } in OBSERVED.iter()
    {
        for site in sites.iter().filter(|site| site.effect == effect) {
            let key = (
                file.as_str(),
                site.function.as_str(),
                site.operation.as_str(),
            );
            if effect == Effect::Spawn && matches!(key.0, ACTIVATION | PREVIEW) {
                continue;
            }
            if let Some(index) = unused
                .iter()
                .position(|(file, function, op, _)| key == (*file, *function, *op))
            {
                unused.swap_remove(index);
                continue;
            }
            violations.push(format!(
                "{file}:{}:{}: {}: {}",
                site.line, site.column, site.function, site.operation
            ));
        }
        if effect == Effect::Spawn {
            violations.extend(spawn_errors.iter().map(|error| format!("{file}: {error}")));
        }
    }
    if effect == Effect::Spawn {
        for file in [ACTIVATION, PREVIEW, PREVIEW_BUNDLE] {
            if !OBSERVED.iter().any(|seen| seen.file == file) {
                violations.push(format!(
                    "unused Spawn exception: {file} is absent from the app"
                ));
            }
        }
    }
    for (file, function, op, reason) in unused {
        violations.push(format!(
            "unused {effect:?} exception: {file}::{function} {op} ({reason})"
        ));
    }
    violations.sort();
    violations
}

fn activation(inspection: &Inspect<'_>) -> Vec<&'static str> {
    let code = inspection.production.code(inspection.source);
    let mut errors = Vec::new();
    if !code.contains(
        "run(Path::new(\"/bin/launchctl\"),self.arguments(operation),Duration::from_secs(5),)",
    ) || inspection
        .sites
        .iter()
        .filter(|site| site.effect == Effect::Spawn)
        .map(|site| (site.function.as_str(), site.operation.as_str()))
        .ne([("run", "tokio::process::Command::new(program)")])
    {
        errors.push("expected one launchctl command with the fixed executable");
    }
    if !code.contains("matchoperation{Operation::Print=>vec![OsStr::new(\"print\"),self.service.as_ref()],Operation::Bootstrap=>vec![OsStr::new(\"bootstrap\"),self.domain.as_ref(),self.plist.as_os_str(),],Operation::Kickstart=>vec![OsStr::new(\"kickstart\"),self.service.as_ref()],}")
        || ["bootout", "-k", "kill", "enable", "submit"].iter().any(|arg| inspection.strings.contains(*arg))
    {
        errors.push("activation requires the exact print, bootstrap and kickstart vectors");
    }
    if !code.contains("Command::new(program).args(args).env_clear().stdin(Stdio::null())")
        || code.matches("run(").count() != 5
    {
        errors.push("activation requires cleared environment and null stdin");
    }
    errors
}

fn preview(inspection: &Inspect<'_>) -> Vec<&'static str> {
    let mut errors = Vec::new();
    let code = inspection.production.code(inspection.source);
    let commands: Vec<_> = inspection
        .sites
        .iter()
        .filter(|site| {
            site.effect == Effect::Spawn && site.operation != "use tokio::process::Command"
        })
        .map(|site| site.operation.as_str())
        .collect();
    if commands != ["Command::new(crate::preview_launch::bundled_binary()?)"]
        && commands != ["Command::new(executable)"]
    {
        errors.push("expected one compatibility command constructor");
    }
    if commands == ["Command::new(executable)"]
        && !inspection.command_body.as_ref().is_some_and(|body| {
            body.matches("executable").count() == 2
                && (body.contains("letexecutable=crate::preview_launch::bundled_binary()?;")
                    || body.contains("letexecutable=bundled_agent()?;"))
        })
    {
        errors.push("build the single compatibility command from bundled_binary");
    }
    if ["home_dir(", "attach_binary(", ".local/bin"]
        .iter()
        .any(|text| code.contains(text))
    {
        errors
            .push("resolve the compatibility executable only beside current_exe in Contents/MacOS");
    }
    if inspection
        .arguments
        .iter()
        .map(String::as_str)
        .ne(P1.iter().chain(P2).copied())
        && inspection
            .arguments
            .iter()
            .map(String::as_str)
            .ne(P2.iter().chain(P1).copied())
        || inspection.strings.iter().any(|value| {
            value.starts_with("--")
                && !matches!(value.as_str(), "--preview-claude" | "--preview-tasks")
        })
        || inspection.strings.contains("install")
    {
        errors.push("expected exactly P1 [serve, --preview-claude, root, cwd, uid] and P2 [serve, --preview-tasks, scratch]");
    }
    let trailing_comma = INHERITED.replace(']', ",]");
    let inherited_loop = [INHERITED, trailing_comma.as_str()].iter().any(|inherited| {
        code.contains(&format!(
            r#"fornamein{inherited}{{ifletSome(value)=std::env::var_os(name){{command.env(name,value);}}}}"#
        ))
    });
    if inspection
        .environment
        .iter()
        .map(String::as_str)
        .ne(TASK_ENV.iter().copied())
        || !inspection.scoped_task_environment
        || !inherited_loop
        || !code.contains("command.env_clear();")
    {
        errors.push("P1 inherits the environment. P2 clears it, inherits the four named variables and sets TMPDIR and cwd to scratch");
    }
    errors
}

fn preview_resolver(inspection: &Inspect<'_>, compatibility_module: bool) -> Option<&'static str> {
    if !inspection.source.contains("bundled_agent") {
        return None;
    }
    let code = compact(&inspection.production.code(inspection.source));
    if code.contains("bundled_agent")
        && (!compatibility_module
            || !code.contains(
                "fnbundled_agent()->Result<PathBuf>{crate::preview_launch::bundled_binary()}",
            ))
    {
        return Some("the compatibility resolver must delegate to bundled_binary");
    }
    None
}

fn preview_bundle(inspection: &Inspect<'_>) -> Vec<&'static str> {
    let code = inspection.production.code(inspection.source);
    let bundled_binary = r#"fnbundled_binary()->Result<PathBuf>{letbinary=bundle()?.join("Contents/MacOS/gitterm-v6-agent");ensure!(binary.symlink_metadata()?.is_file(),"Preview agent must be beside the GitTerm executable");Ok(binary)}"#;
    let resolves_executable = code.contains("letexe=std::env::current_exe()?.canonicalize()?;")
        && code.contains("letmacos=exe.parent().context(")
        && code.contains("letpackage=macos.parent().and_then(Path::parent).context(")
        && code.contains(r#"macos.ends_with("Contents/MacOS")"#)
        && code.contains("Ok(package.to_owned())");
    if !code.contains(bundled_binary)
        || !resolves_executable
        || ["home_dir(", "attach_binary(", ".local/bin"]
            .iter()
            .any(|text| code.contains(text))
    {
        return vec!["compatibility executable must be the regular file in Contents/MacOS beside current_exe"];
    }
    Vec::new()
}

fn assert_clean(violations: Vec<String>) {
    assert!(violations.is_empty(), "\n{}", violations.join("\n"));
}

#[test]
fn gpui_spawns_only_os_activation() {
    assert_clean(check(Effect::Spawn, &[]));
}

#[test]
fn gpui_binds_nothing() {
    assert_clean(check(Effect::Listen, &[]));
}

#[test]
fn gpui_writes_no_artifacts() {
    assert_clean(check(Effect::Write, WRITES));
}

#[test]
fn gpui_workspace_folder_probes_are_listed() {
    assert_clean(check(Effect::Folder, OTHER_FOLDERS));
}

#[test]
fn desktop_store_catalog_consumes_published_repo_keys() {
    let source = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/gitterm-core/src/desktop_store.rs"),
    )
    .unwrap();
    let inspection = inspect(&source);
    let production = compact(&inspection.production.code(&source));
    for probe in [
        ".normalize_repos(",
        "RepoKey::local(",
        "RepoKey::of_config(",
    ] {
        assert!(
            !production.contains(probe),
            "desktop store folder probe: {probe}"
        );
    }
}

#[test]
fn planted_client_effects_fail() {
    for (effect, source) in [
        (
            Effect::Spawn,
            r#"
            #[cfg(any(test, feature = "test-local-pty"))]
            mod tests { fn fixture() { std::process::Command::new("fixture"); } }
            pub use std::{process::{Command as ChildProcess}};
            fn bad() { ChildProcess::new("editor").spawn(); }
        "#,
        ),
        (
            Effect::Listen,
            r#"
            pub use tokio::{net::{UnixListener as Server}};
            fn bad() { let _ = Server::bind(path); }
        "#,
        ),
        (
            Effect::Write,
            r#"
            use tokio::{fs::{self as files, rename as move_file}};
            fn bad() { files::write(path, bytes); move_file(old, new); }
        "#,
        ),
        (
            Effect::Folder,
            r#"fn bad() { assert!(workspace.directory().exists()); }"#,
        ),
        (
            Effect::Folder,
            r#"
            use std::{fs::{metadata as inspect}};
            fn bad() { inspect(workspace.directory()); }
        "#,
        ),
    ] {
        let sites = inspect(source).sites;
        assert!(
            sites
                .iter()
                .any(|site| site.effect == effect && site.function == "bad"),
            "{sites:?}"
        );
        assert!(
            !sites.iter().any(|site| site.function == "fixture"),
            "{sites:?}"
        );
    }
}

#[test]
fn expanded_client_effects_have_planted_controls() {
    for (effect, operation) in [
        (Effect::Folder, "path.canonicalize()"),
        (Effect::Folder, "path.is_file()"),
        (Effect::Folder, "path.is_symlink()"),
        (Effect::Folder, "path.read_link()"),
        (Effect::Folder, "libc::pathconf(path, key)"),
        (Effect::Folder, "libc::stat(path, buffer)"),
        (Effect::Folder, "libc::lstat(path, buffer)"),
        (Effect::Folder, "libc::access(path, mode)"),
        (Effect::Spawn, "smol::process::Command::new(program)"),
        (Effect::Spawn, "async_process::Command::new(program)"),
        (Effect::Spawn, "libc::system(command)"),
        (Effect::Listen, "router.serve()"),
        (Effect::Listen, "router.serve_with_shutdown(shutdown)"),
        (Effect::Listen, "router.serve_with_incoming(incoming)"),
        (Effect::Listen, "listener.listen()"),
        (Effect::Listen, "socket.bind(path)"),
        (Effect::Listen, "tokio::net::TcpSocket::new_v4()"),
        (
            Effect::Listen,
            "std::os::unix::net::UnixDatagram::unbound()",
        ),
        (Effect::Write, "std::os::unix::fs::symlink(from, to)"),
        (
            Effect::Write,
            "std::fs::DirBuilder::new().recursive(true).create(path)",
        ),
        (Effect::Write, "builder.create(path)"),
        (Effect::Write, "libc::symlink(from, to)"),
        (Effect::Write, "libc::link(from, to)"),
        (Effect::Write, "libc::rmdir(path)"),
        (Effect::Write, "libc::mkdirat(fd, path, mode)"),
        (Effect::Write, "libc::renameat(fd, from, other_fd, to)"),
        (Effect::Write, "libc::chmod(path, mode)"),
        (Effect::Write, "libc::mkstemp(template)"),
    ] {
        let source =
            format!("fn bad() {{ let builder = std::fs::DirBuilder::new(); {operation}; }}");
        assert!(
            inspect(&source)
                .sites
                .iter()
                .any(|site| { site.effect == effect && site.operation == compact(operation) }),
            "{operation}"
        );
    }
    for compatibility_module in [true, false] {
        assert!(preview_resolver(
            &inspect("fn bad() { bundled_agent()?; }"),
            compatibility_module,
        )
        .is_some());
    }
}

#[test]
fn core_workspace_folder_reads_are_detected() {
    for operation in [
        "Alias::local(path)",
        "RepoConfig::key(repo)",
        "repo.key()",
        "workspace.repo_key(path)",
        "file.normalize_repos()",
        "file.edit_repo(target, edit)",
        "file.open_worktree_tab(target, path)",
        "guidelines::repo_key(path)",
        "project_command(path)",
    ] {
        let source = format!(
            "use gitterm_core::{{guidelines, workspace_config::{{RepoKey as Alias, RepoConfig, detect_run_command as project_command}}}}; fn bad() {{ {operation}; }}"
        );
        assert!(
            inspect(&source).sites.iter().any(|site| {
                site.effect == Effect::Folder && site.operation == compact(operation)
            }),
            "{operation}"
        );
    }
}

fn floor_markers(source: &str, expected: &[&str]) -> bool {
    let markers: Vec<_> = source
        .lines()
        .filter_map(|line| line.trim().strip_prefix("// STAGE9-FLOOR: ").map(str::trim))
        .collect();
    markers == expected
}

#[test]
fn legacy_handlers_listed() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    let agent = std::fs::read_to_string(repo.join("src/agentd/server/content.rs")).unwrap();
    assert!(floor_markers(
        &agent,
        &[
            "legacy ListDir with workspace_id and absolute paths.",
            "legacy ReadFile with workspace_id and absolute paths.",
        ]
    ));
    let preview = std::fs::read_to_string(repo.join("gpui").join(PREVIEW)).unwrap();
    assert!(
        floor_markers(&preview, &["Preview compatibility spawn (P1 and P2)."]),
        "{PREVIEW}: expected one STAGE9-FLOOR marker on the compatibility spawn"
    );
    let remote =
        std::fs::read_to_string(repo.join("gpui/crates/shell/src/chat/remote.rs")).unwrap();
    assert!(floor_markers(
        &remote,
        &["Legacy Claude launches still seed the shared guidelines."]
    ));
    assert!(!floor_markers(
        &format!("{agent}\n// STAGE9-FLOOR: planted fallback"),
        &[
            "legacy ListDir with workspace_id and absolute paths.",
            "legacy ReadFile with workspace_id and absolute paths.",
        ]
    ));
}

#[test]
fn file_page_renderer_does_not_publish() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    let source =
        std::fs::read_to_string(repo.join("crates/gitterm-core/src/file_page.rs")).unwrap();
    assert!(inspect(&source).sites.is_empty());
    let planted =
        format!("{source}\npub fn planted_writer() {{ std::fs::write(destination, html); }}");
    assert!(inspect(&planted)
        .sites
        .iter()
        .any(|site| site.effect == Effect::Write));
}

#[test]
fn compatibility_spawn_negative_controls() {
    let allowed = r#"
        use tokio::process::Command;
        fn compatibility(kind: Kind) -> Result<Command> {
            let executable = crate::preview_launch::bundled_binary()?;
            let mut command = Command::new(executable);
            match kind {
                Kind::Claude { root, cwd, uid } => {
                    command.args(["serve", "--preview-claude"]).arg(root).arg(cwd).arg(uid);
                }
                Kind::Tasks { scratch } => {
                    command.env_clear();
                    for name in ["HOME", "PATH", "GITTERM_V6_CONFIG_DIR", "GITTERM_V6_AGENT_CONFIG_DIR"] {
                        if let Some(value) = std::env::var_os(name) {
                            command.env(name, value);
                        }
                    }
                    command.args(["serve", "--preview-tasks"]).arg(scratch).env("TMPDIR", scratch).current_dir(scratch);
                }
            }
            Ok(command)
        }
    "#;
    assert_eq!(preview(&inspect(allowed)), Vec::<&str>::new());
    for (before, after) in [
        (r#""--preview-tasks""#, r#""--token""#),
        (
            r#""serve", "--preview-tasks""#,
            r#""install", "--preview-tasks""#,
        ),
        (".arg(uid)", ".arg(uid).arg(extra)"),
        (
            "            Ok(command)",
            r#"command.args(["serve", "--preview-tasks"]).arg(scratch); Ok(command)"#,
        ),
        (r#""HOME", "PATH""#, r#""HOME", "PATH", "EDITOR""#),
        (r#"env("TMPDIR", scratch)"#, r#"env("TMPDIR", other)"#),
        (
            "crate::preview_launch::bundled_binary()?",
            r#"home_dir().join(".local/bin/gitterm-v6-agent")"#,
        ),
    ] {
        let planted = allowed.replace(before, after);
        assert_ne!(planted, allowed);
        assert!(!preview(&inspect(&planted)).is_empty(), "{after}");
    }

    let source = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("gpui")
            .join(ACTIVATION),
    )
    .unwrap();
    assert!(activation(&inspect(&source)).is_empty());
    for planted in ["bootout", "-k"] {
        let source = source.replace(
            r#"OsStr::new("kickstart")"#,
            &format!("OsStr::new({planted:?})"),
        );
        assert!(!activation(&inspect(&source)).is_empty(), "{planted}");
    }
}
