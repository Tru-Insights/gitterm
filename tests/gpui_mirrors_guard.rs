//! Detect known mirror snapshot calls and timer construction in Rust loop bodies.
//! Call resolution is name-based. Dynamic dispatch through function values,
//! aliases, ambiguous helper names, callback timers, and loops emitted by macros
//! are outside its coverage. Indirect snapshot checks require a timer in the
//! same loop so ordinary event dispatch and bounded batches can call helpers.
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    path::{Path, PathBuf},
};
use syn::{spanned::Spanned, visit::Visit, Attribute, Expr};

#[derive(Default)]
struct Function {
    name: String,
    file: usize,
    calls: Vec<Call>,
}

struct Call {
    name: String,
    line: usize,
    repeating: bool,
    timed_loop: bool,
}

struct Source {
    path: PathBuf,
    lines: Vec<String>,
    mirror_module: bool,
}

#[derive(Default)]
struct Guard {
    sources: Vec<Source>,
    functions: Vec<Function>,
    current: usize,
    repeating: usize,
}

fn tests_only(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path()
            .segments
            .last()
            .is_some_and(|part| part.ident == "test")
            || attr.path().is_ident("cfg")
                && attr
                    .parse_args::<syn::Ident>()
                    .is_ok_and(|ident| ident == "test")
    })
}

fn name(expr: &Expr) -> Option<&syn::Ident> {
    match expr {
        Expr::MethodCall(call) => Some(&call.method),
        Expr::Call(call) => match call.func.as_ref() {
            Expr::Path(path) => path.path.segments.last().map(|part| &part.ident),
            _ => None,
        },
        _ => None,
    }
}

fn snapshot(name: &str) -> bool {
    matches!(
        name,
        "chat_snapshot"
            | "claude_chat_snapshot"
            | "list_claude_chats"
            | "live_chats_for_adoption"
            | "overview_running_chats"
            | "running_chats"
            | "list_workspaces"
            | "workspace_tabs"
            | "catalog_desktop_tabs"
            | "list_worker_summaries"
            | "list_worker_summaries_batch"
    )
}

fn timer(name: &str) -> bool {
    matches!(name, "timer" | "sleep" | "sleep_until")
}

// Each exception identifies the file, function and call, with its trigger.
#[rustfmt::skip]
const ALLOWED: &[(&str, &str, &str)] = &[
    // UI clocks: elapsed badges, fixture replay, browser surface and animation.
    ("shell/src/notifications.rs", "sync_attention_pulse", "timer(PULSE_INTERVAL)"),
    ("shell/src/lib.rs", "with_owner_settings", "timer(chrome_cache::AGE_INTERVAL)"),
    ("chat/src/view.rs", "sync_activity_tick", "timer(Duration::from_millis(500))"),
    ("chat/src/view.rs", "start_replay", "timer(Duration::from_millis(35))"),
    ("chat/src/view/visual.rs", "ensure_surface", "timer(Duration::from_millis(30))"),
    ("shell/src/content/window.rs", "new", "timer(Duration::from_millis(30))"),
    ("shell/src/dictation.rs", "toggle_dictation", "timer(std::time::Duration::from_millis(500))"),
    ("terminal/src/view.rs", "initialize", "timer(Duration::from_millis(16))"),
    // Stream retry delays, TaskHost stream startup/cleanup, and coalesced demand.
    ("shell/src/task_host_mirror.rs", "start_task_mirror", "timer(backoff)"),
    ("shell/src/task_host_mirror.rs", "start_task_mirror", "timer(Duration::from_secs(15))"),
    ("shell/src/task_host_mirror.rs", "start_task_mirror", "timer(Duration::from_secs(1))"),
    ("shell/src/remote_shell.rs", "watch_hosts", "sleep(delay)"),
    ("shell/src/remote_catalog.rs", "wait", "sleep(next_retry(&mut self.delay))"),
    ("shell/src/stage4_live.rs", "watch_settings", "sleep(backoff)"),
    ("shell/src/stage4_live.rs", "watch_presentation", "sleep(backoff)"),
    ("shell/src/stage4_live.rs", "send_loop", "sleep(COALESCE)"),
    ("shell/src/stage4_live.rs", "send_loop", "sleep(backoff)"),
    ("shell/src/connections_live.rs", "watch", "sleep(Duration::from_secs(3))"),
    ("shell/src/pr_stream.rs", "start", "timer(delay)"),
    ("shell/src/repo_client.rs", "run", "sleep(retry)"),
    ("shell/src/repo_client.rs", "serve", "sleep_until(next_demand)"),
    ("shell/src/work_client.rs", "run", "sleep(backoff)"),
    ("shell/src/work_client.rs", "serve", "sleep_until(deadline)"),
    ("shell/src/work_sidebar/repo.rs", "start", "sleep(retry)"),
    ("shell/src/find_sidebar/agent.rs", "stream", "sleep(delay)"),
    // Existing bounded startup/save waits and terminal synchronized-output deadline.
    ("shell/src/task_host.rs", "start_with", "sleep(Duration::from_millis(5))"),
    ("shell/src/agent_lifecycle.rs", "start", "timer(Duration::from_millis(250))"),
    ("shell/src/agent_lifecycle.rs", "start", "check(true, approved, automatic, may_start, &system)"),
    ("shell/src/chat/resume.rs", "persist_live_tab", "timer(poll.empty_poll(false))"),
    ("terminal/src/agent.rs", "drive", "sleep_until(until.into())"),
    // Existing local process, browser telemetry, terminal and file sampling.
    ("shell/src/browser.rs", "start_browser_poll", "timer(Duration::from_secs(1))"),
    ("shell/src/chat/background.rs", "watch_chat_background", "timer(SNAPSHOT_SWEEP)"),
    ("shell/src/lib.rs", "run_repo", "timer(std::time::Duration::from_secs(2))"),
    ("shell/src/lifetime.rs", "watch_signals", "timer(Duration::from_millis(200))"),
    ("shell/src/view_preferences.rs", "sync_log_mirroring", "timer(std::time::Duration::from_millis(20))"),
    ("shell/src/view_preferences.rs", "sync_log_mirroring", "timer(if retry {"),
    // Each iteration hydrates one batch named by the catalog update.
    ("shell/src/remote_workspaces.rs", "project_mirrors", "client.workspace_tabs(&request, batch.to_vec())"),
];

impl Guard {
    fn add_source(&mut self, path: &Path, source: &str) {
        let mirror_module = path.components().any(|component| {
            let name = component.as_os_str().to_string_lossy();
            name.starts_with("remote_")
                || matches!(&*name, "task_host_mirror.rs" | "notifications.rs")
        });
        self.current = self.functions.len();
        self.functions.push(Function {
            file: self.sources.len(),
            ..Default::default()
        });
        self.sources.push(Source {
            path: path.to_path_buf(),
            lines: source.lines().map(str::to_owned).collect(),
            mirror_module,
        });
        self.visit_file(&syn::parse_file(source).expect("parse GPUI source"));
    }

    fn function(&mut self, ident: &syn::Ident, body: &syn::Block) {
        let enclosing = self.current;
        let repeating = std::mem::take(&mut self.repeating);
        self.current = self.functions.len();
        self.functions.push(Function {
            name: ident.to_string(),
            file: self.functions[enclosing].file,
            calls: Vec::new(),
        });
        self.visit_block(body);
        self.current = enclosing;
        self.repeating = repeating;
    }

    fn call(&mut self, ident: &syn::Ident) {
        self.functions[self.current].calls.push(Call {
            name: ident.to_string(),
            line: ident.span().start().line,
            repeating: self.repeating != 0,
            timed_loop: false,
        });
    }

    fn loop_body(&mut self, visit: impl FnOnce(&mut Self)) {
        let first = self.functions[self.current].calls.len();
        self.repeating += 1;
        visit(self);
        self.repeating -= 1;
        let calls = &mut self.functions[self.current].calls[first..];
        if calls.iter().any(|call| timer(&call.name)) {
            for call in calls {
                call.timed_loop = true;
            }
        }
    }

    fn macro_calls(&mut self, tokens: TokenStream) {
        let mut tokens = tokens.into_iter().peekable();
        while let Some(token) = tokens.next() {
            match token {
                TokenTree::Ident(ident) if matches!(tokens.peek(), Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis) =>
                {
                    self.call(&ident);
                }
                TokenTree::Group(group) => self.macro_calls(group.stream()),
                _ => {}
            }
        }
    }

    fn findings(&self) -> Vec<String> {
        let mut definitions = HashMap::<&str, Vec<usize>>::new();
        for (index, function) in self.functions.iter().enumerate() {
            if !function.name.is_empty() {
                definitions.entry(&function.name).or_default().push(index);
            }
        }
        let resolve = |file, name: &str| {
            let candidates = definitions.get(name)?;
            let mut in_file = candidates
                .iter()
                .copied()
                .filter(|i| self.functions[*i].file == file);
            match (in_file.next(), in_file.next()) {
                (Some(one), None) => Some(one),
                (None, None) if candidates.len() == 1 => Some(candidates[0]),
                _ => None,
            }
        };
        let mut callers = vec![Vec::new(); self.functions.len()];
        let mut reaches_snapshot = vec![false; self.functions.len()];
        let mut queue = VecDeque::new();
        for (index, function) in self.functions.iter().enumerate() {
            for call in &function.calls {
                if snapshot(&call.name) {
                    if !std::mem::replace(&mut reaches_snapshot[index], true) {
                        queue.push_back(index);
                    }
                } else if let Some(callee) = resolve(function.file, &call.name) {
                    callers[callee].push(index);
                }
            }
        }
        while let Some(callee) = queue.pop_front() {
            for &caller in &callers[callee] {
                if !std::mem::replace(&mut reaches_snapshot[caller], true) {
                    queue.push_back(caller);
                }
            }
        }

        let mut findings = Vec::new();
        for function in &self.functions {
            let source = &self.sources[function.file];
            for call in &function.calls {
                let operation = match call.name.as_str() {
                    "interval" | "interval_at" | "start_mirror_poll" | "poll_mirrors"
                    | "IngressPoll" => "periodic mirror polling",
                    "Libproc" | "watch_external_runs" => "desktop external-run discovery",
                    "new_current_thread" | "new_multi_thread" | "thread::Builder"
                        if source.mirror_module =>
                    {
                        "mirror-owned runtime or thread"
                    }
                    name if call.repeating && timer(name) => "timer constructed in a loop",
                    name if (call.repeating && snapshot(name))
                        || (call.timed_loop
                            && resolve(function.file, name)
                                .is_some_and(|i| reaches_snapshot[i])) =>
                    {
                        "unary mirror snapshot in a loop"
                    }
                    _ => continue,
                };
                let file = source.path.to_string_lossy();
                let line = &source.lines[call.line - 1];
                if !ALLOWED.iter().any(|(path, name, callsite)| {
                    file.ends_with(path) && &function.name == name && line.contains(callsite)
                }) {
                    findings.push(format!(
                        "{file}:{}: {}: {operation} ({})",
                        call.line, function.name, call.name
                    ));
                }
            }
        }
        findings
    }
}

impl<'ast> Visit<'ast> for Guard {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if !tests_only(&item.attrs) {
            syn::visit::visit_item_mod(self, item);
        }
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if !tests_only(&item.attrs) {
            self.function(&item.sig.ident, &item.block);
        }
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if !tests_only(&item.attrs) {
            self.function(&item.sig.ident, &item.block);
        }
    }

    fn visit_expr_loop(&mut self, expr: &'ast syn::ExprLoop) {
        self.loop_body(|guard| syn::visit::visit_expr_loop(guard, expr));
    }

    fn visit_expr_while(&mut self, expr: &'ast syn::ExprWhile) {
        self.loop_body(|guard| syn::visit::visit_expr_while(guard, expr));
    }

    fn visit_expr_for_loop(&mut self, expr: &'ast syn::ExprForLoop) {
        // The iterable itself is evaluated once.
        self.visit_expr(&expr.expr);
        self.loop_body(|guard| guard.visit_block(&expr.body));
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        if let Some(ident) = name(expr) {
            self.call(ident);
        }
        syn::visit::visit_expr(self, expr);
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        if !tests_only(&local.attrs) {
            syn::visit::visit_local(self, local);
        }
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.macro_calls(mac.tokens.clone());
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        if path.segments.iter().any(|part| part.ident == "thread")
            && path.segments.iter().any(|part| part.ident == "Builder")
        {
            self.functions[self.current].calls.push(Call {
                name: "thread::Builder".into(),
                line: path.span().start().line,
                repeating: self.repeating != 0,
                timed_loop: false,
            });
        }
        syn::visit::visit_path(self, path);
    }

    fn visit_ident(&mut self, ident: &'ast syn::Ident) {
        if ident == "Libproc" || ident == "watch_external_runs" {
            self.call(ident);
        }
    }
}

fn scan(path: &Path, guard: &mut Guard) {
    let name = path.file_name().unwrap().to_str().unwrap();
    if name == "tests"
        || matches!(
            name,
            "tests.rs" | "test_support.rs" | "agent_fixture.rs" | "agent_pty_benchmark.rs"
        )
        || name.ends_with("_tests")
        || name.ends_with("_tests.rs")
    {
        return;
    }
    if path.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            scan(&entry.unwrap().path(), guard);
        }
    } else if name.ends_with(".rs") {
        guard.add_source(path, &fs::read_to_string(path).unwrap());
    }
}

#[test]
fn gpui_mirrors_guard() {
    let gpui = Path::new(env!("CARGO_MANIFEST_DIR")).join("gpui");
    let mut guard = Guard::default();
    for directory in ["src", "crates"] {
        scan(&gpui.join(directory), &mut guard);
    }
    let mut problems = guard.findings();
    problems.sort_unstable();
    problems.dedup();
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn gpui_mirrors_guard_rejects_planted_timer_and_snapshot_polls() {
    for (source, problem) in [
        (
            "async fn mirror() { loop { host.claude_chat_snapshot().await; } }",
            "unary mirror snapshot",
        ),
        (
            "async fn mirror() { loop { cx.timer(Duration::from_secs(3)).await; } }",
            "timer constructed",
        ),
        (
            "async fn mirror() { while connected() { cx.timer(REFRESH).await; } }",
            "timer constructed",
        ),
        (
            "async fn mirror() { for _ in ticks { let wake = cx.timer(REFRESH); wake.await; } }",
            "timer constructed",
        ),
        (
            "async fn mirror() { loop { let wake = cx.timer(REFRESH); wake.await; } }",
            "timer constructed",
        ),
        (
            "async fn mirror() { for host in hosts { fetch(host).await; sleep(REFRESH).await; } }",
            "unary mirror snapshot",
        ),
        (
            "async fn mirror() { loop { tokio::select! { () = sleep(REFRESH) => {} } } }",
            "timer constructed",
        ),
        (
            "use gitterm_core::codex_exec::Libproc as Processes;",
            "desktop external-run discovery",
        ),
    ] {
        let mut guard = Guard::default();
        guard.add_source(Path::new("ordinary_screen.rs"), source);
        guard.add_source(
            Path::new("another_module.rs"),
            r#"
            async fn fetch(host: Host) { sample(host).await; }
            async fn sample(host: Host) { host.claude_chat_snapshot().await; }
        "#,
        );
        let findings = guard.findings();
        assert!(
            findings.iter().any(|finding| finding.contains(problem)),
            "{source}: {findings:?}"
        );
    }
}

#[test]
fn gpui_mirrors_guard_rejects_the_removed_saved_facts_timer() {
    let mut guard = Guard::default();
    guard.add_source(
        Path::new("shell/src/lib.rs"),
        r#"
        async fn with_owner_settings() {
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(15)).await;
                shell.refresh_saved_facts();
            }
        }
    "#,
    );
    assert!(guard
        .findings()
        .iter()
        .any(|finding| finding.contains("timer constructed")));
}

#[test]
fn gpui_mirrors_guard_allows_event_reads_and_named_backoff() {
    let mut guard = Guard::default();
    guard.add_source(
        Path::new("shell/src/remote_shell.rs"),
        r#"
        async fn watch_hosts() {
            loop {
                if watch().await.is_err() {
                    tokio::time::sleep(delay).await;
                }
            }
        }
        async fn adopt() {
            client.claude_chat_snapshot().await;
        }
    "#,
    );
    assert!(guard.findings().is_empty(), "{:?}", guard.findings());
}
