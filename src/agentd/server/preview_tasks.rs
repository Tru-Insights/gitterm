use super::*;
use gitterm_core::{
    loopback::ListenerBind,
    preview::{service::ServiceContext, Preview, ProtectedRoots},
};
use std::{fs, io::Write as _, os::unix::fs::MetadataExt};
use tonic::{
    codegen::{http, BoxFuture, Context, Poll, Service},
    server::NamedService,
};

#[derive(Clone)]
struct TaskRpcs<S>(S);

impl<S: NamedService> NamedService for TaskRpcs<S> {
    const NAME: &'static str = S::NAME;
}

impl<S, B> Service<http::Request<B>> for TaskRpcs<S>
where
    S: Service<http::Request<B>, Response = http::Response<tonic::body::BoxBody>>,
    S::Future: Send + 'static,
    S::Error: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, request: http::Request<B>) -> Self::Future {
        match request.uri().path() {
            "/gitterm.agent.v6.GitTermAgent/Handshake"
            | "/gitterm.agent.v6.GitTermAgent/TaskControl"
            | "/gitterm.agent.v6.GitTermAgent/WatchTasks"
            | "/gitterm.agent.v6.GitTermAgent/TaskHostLink" => Box::pin(self.0.call(request)),
            _ => Box::pin(async {
                Ok(Status::permission_denied("Preview serves only its own tasks").into_http())
            }),
        }
    }
}

pub async fn serve(root: &Path) -> Result<(), Box<dyn Error + Send + Sync>> {
    let home = dirs::home_dir().ok_or("resolve home to protect Preview task state")?;
    #[cfg(target_os = "macos")]
    let managed = super::preview_agent::managed_home(root);
    #[cfg(not(target_os = "macos"))]
    let managed: Option<(PathBuf, PathBuf)> = None;
    let isolated = managed.is_some();
    let home = managed.map_or(home, |(account_home, _)| account_home);
    let overrides = ["GITTERM_V6_CONFIG_DIR", "GITTERM_V6_AGENT_CONFIG_DIR"]
        .into_iter()
        .skip(if isolated { 2 } else { 0 })
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .chain([home.join(".config/gitterm-v6-agent")]);
    let preview = Arc::new(Preview::validate(
        root,
        ProtectedRoots::new(&home, overrides)?,
    )?);
    preview.scoped(root)?;
    if !private_directory(root)? {
        return Err("Preview task state requires a private directory".into());
    }
    let desktop = preview.config();
    preview.create_private_dir(&desktop)?;
    if !private_directory(&desktop)? {
        return Err("Preview task input requires a private directory".into());
    }
    for entry in fs::read_dir(&desktop)? {
        let entry = entry?;
        let metadata = fs::symlink_metadata(entry.path())?;
        if entry.file_name() != "tasks.json" || !metadata.is_file() || metadata.nlink() != 1 {
            return Err(format!("Unexpected Preview task input {}", entry.path().display()).into());
        }
    }
    let checkout = preview.scoped(&root.join("checkout"))?;
    let services = if checkout
        .join(gitterm_core::preview::service::FIXTURE_MARKER)
        .try_exists()?
    {
        ServiceContext::fixture_launch(preview.clone(), [checkout])?
    } else {
        ServiceContext::preview(preview.clone())?
    };
    let agent = preview.scoped(&root.join("agent"))?;
    // A fresh destination prevents a Preview session from restoring launch state.
    use std::os::unix::fs::DirBuilderExt as _;
    fs::DirBuilder::new().mode(0o700).create(&agent)?;
    let token = super::super::local_host::own_token(&agent)?;
    let service = GitTermAgentService::new("Preview tasks".into())
        .with_workspace_config_root(desktop.clone())
        .with_local_host(&agent, token.clone())?;
    let sessions = service.sessions.clone();
    let local = service
        .local
        .as_ref()
        .expect("Preview owner configured")
        .0
        .clone();
    let owner = tokio::task::spawn_blocking(move || {
        super::super::task_host::AgentTaskHost::start_preview(
            &desktop, &agent, sessions, &local, services,
        )
    })
    .await??;
    service.task_status.write().unwrap().owner = Some(owner.clone());
    let listener = ListenerBind::LoopbackEphemeral.bind()?;
    listener.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let address = listener.local_addr()?;
    let (eof, closed) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("preview-task-parent".into())
        .spawn(move || {
            let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
            let _ = eof.send(());
        })?;
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{address}")?;
    stdout.flush()?;
    drop(stdout);
    #[allow(clippy::result_large_err)] // Tonic's interceptor signature.
    let authenticate = move |request: Request<()>| {
        if request
            .remote_addr()
            .is_some_and(|address| address.ip().is_loopback())
            && is_authorized_metadata(request.metadata(), &token)
        {
            Ok(request)
        } else {
            Err(Status::unauthenticated("invalid Preview task owner token"))
        }
    };
    let serving = Server::builder()
        .add_service(TaskRpcs(GitTermAgentServer::with_interceptor(
            service,
            authenticate,
        )))
        .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener));
    let result = tokio::select! {
        _ = closed => Ok(()),
        result = task_shutdown_signal() => result.map_err(Into::into),
        result = serving => result.map_err(Into::into),
    };
    owner.shutdown().await?;
    result
}

fn private_directory(path: &Path) -> std::io::Result<bool> {
    let metadata = fs::symlink_metadata(path)?;
    Ok(metadata.is_dir()
        && metadata.uid() == unsafe { libc::geteuid() }
        && metadata.mode() & 0o077 == 0)
}
