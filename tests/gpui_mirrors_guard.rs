//! Mirrors may listen to streams, retry failed streams, and fetch metadata on events.
use std::{fs, path::Path};
use syn::{spanned::Spanned, visit::Visit, Attribute, Expr};

#[derive(Default)]
struct Guard {
    repeating: usize,
    findings: Vec<(usize, &'static str)>,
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

impl Guard {
    fn operation(&mut self, ident: &syn::Ident) {
        match ident.to_string().as_str() {
            "interval" | "interval_at" | "start_mirror_poll" | "poll_mirrors" | "IngressPoll" => {
                self.findings
                    .push((ident.span().start().line, "periodic mirror polling"));
            }
            "new_current_thread" | "new_multi_thread" => {
                self.findings
                    .push((ident.span().start().line, "mirror-owned runtime"));
            }
            "chat_snapshot"
            | "claude_chat_snapshot"
            | "list_claude_chats"
            | "live_chats_for_adoption"
            | "list_workspaces"
            | "list_worker_summaries"
            | "list_worker_summaries_batch"
                if self.repeating != 0 =>
            {
                self.findings
                    .push((ident.span().start().line, "unary mirror snapshot in a loop"));
            }
            _ => {}
        }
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
            self.operation(&item.sig.ident);
            syn::visit::visit_item_fn(self, item);
        }
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if !tests_only(&item.attrs) {
            self.operation(&item.sig.ident);
            syn::visit::visit_impl_item_fn(self, item);
        }
    }

    fn visit_expr_loop(&mut self, expr: &'ast syn::ExprLoop) {
        self.repeating += 1;
        syn::visit::visit_expr_loop(self, expr);
        self.repeating -= 1;
    }

    fn visit_expr_while(&mut self, expr: &'ast syn::ExprWhile) {
        self.repeating += 1;
        syn::visit::visit_expr_while(self, expr);
        self.repeating -= 1;
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        if let Some(ident) = name(expr) {
            self.operation(ident);
        }
        if let (true, Expr::Await(wait)) = (self.repeating != 0, expr) {
            let args = match wait.base.as_ref() {
                Expr::MethodCall(call) if call.method == "timer" => Some(&call.args),
                Expr::Call(call) if name(&wait.base).is_some_and(|name| name == "sleep") => {
                    Some(&call.args)
                }
                _ => None,
            };
            if args.and_then(|args| args.first()).is_some_and(|duration| {
                let Expr::Call(duration) = duration else {
                    return false;
                };
                duration.args.iter().any(|arg| matches!(arg, Expr::Lit(_)))
            }) {
                self.findings.push((
                    wait.span().start().line,
                    "fixed timer awaited in a mirror loop",
                ));
            }
        }
        syn::visit::visit_expr(self, expr);
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        if path.segments.iter().any(|part| part.ident == "thread")
            && path.segments.iter().any(|part| part.ident == "Builder")
        {
            self.findings
                .push((path.span().start().line, "mirror-owned worker thread"));
        }
        syn::visit::visit_path(self, path);
    }
}

fn findings(source: &str) -> Vec<(usize, &'static str)> {
    let mut guard = Guard::default();
    guard.visit_file(&syn::parse_file(source).expect("parse mirror module"));
    guard.findings
}

fn scan(path: &Path, mirror_module: bool, problems: &mut Vec<String>) {
    let name = path.file_name().unwrap().to_str().unwrap();
    if name == "tests"
        || name == "tests.rs"
        || name.ends_with("_tests")
        || name.ends_with("_tests.rs")
    {
        return;
    }
    let mirror_module = mirror_module
        || name.starts_with("remote_")
        || matches!(name, "task_host_mirror.rs" | "notifications.rs");
    if path.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            scan(&entry.unwrap().path(), mirror_module, problems);
        }
    } else if mirror_module && name.ends_with(".rs") {
        for (line, operation) in findings(&fs::read_to_string(path).unwrap()) {
            problems.push(format!("{}:{line}: {operation}", path.display()));
        }
    }
}

#[test]
fn gpui_mirrors_guard() {
    let mut problems = Vec::new();
    scan(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("gpui/crates"),
        false,
        &mut problems,
    );
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn gpui_mirrors_guard_rejects_a_timer_and_snapshot_poll() {
    let fixture = r#"
        async fn mirror() {
            loop {
                let _ = host.claude_chat_snapshot().await;
                cx.background_executor().timer(Duration::from_secs(3)).await;
            }
        }
    "#;
    let problems = findings(fixture);
    assert!(problems
        .iter()
        .any(|(_, problem)| *problem == "unary mirror snapshot in a loop"));
    assert!(problems
        .iter()
        .any(|(_, problem)| *problem == "fixed timer awaited in a mirror loop"));
}

#[test]
fn gpui_mirrors_guard_allows_reconnect_backoff_and_a_readiness_deadline() {
    assert!(findings(
        r#"
        async fn watch() {
            loop {
                let ready = cx.background_executor().timer(Duration::from_secs(15));
                if wait_for_stream(ready).await.is_err() {
                    tokio::time::sleep(next_retry(&mut delay)).await;
                }
            }
        }
        async fn adopt() {
            client.claude_chat_snapshot().await;
        }
    "#
    )
    .is_empty());
}
