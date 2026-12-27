//! The only route selection for Preview's two helper agents.
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result, ensure};
use gitterm_core::remote::{
    client::local_owner_headers,
    preview_chat::PREVIEW_AGENT_CAPABILITY,
    protocol::v6::{
        PreviewAgentEndpoint, PreviewAgentRequest, preview_agent_request::Kind,
        preview_client::PreviewClient,
    },
};
use tokio::sync::watch;

use crate::local_agent::lifecycle::{HealthHub, OwnerTransport};

pub(crate) const COMPATIBILITY: &str =
    "Preview agent started by GitTerm Preview (this Mac has no up-to-date GitTerm agent)";
pub(crate) const NEEDS_AGENT: &str = "Preview needs the GitTerm agent. Start it from GitTerm.";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Status {
    supervised: usize,
    compatibility: usize,
}

impl Status {
    pub(crate) fn message(self) -> &'static str {
        if self.compatibility != 0 {
            COMPATIBILITY
        } else if self.supervised != 0 {
            "Preview agent running under the GitTerm agent"
        } else {
            "Preview agent stopped"
        }
    }
}

#[derive(Clone)]
pub(crate) struct Launcher {
    owner: Arc<OwnerTransport>,
    runtime: Option<tokio::runtime::Handle>,
    activity: watch::Sender<Status>,
    #[cfg(test)]
    fixture_package: Option<PathBuf>,
}

impl Launcher {
    pub(crate) fn new(owner: Arc<OwnerTransport>, runtime: Option<tokio::runtime::Handle>) -> Self {
        Self {
            owner,
            runtime,
            activity: watch::Sender::new(Status::default()),
            #[cfg(test)]
            fixture_package: None,
        }
    }

    pub(crate) fn current(cx: &gpui::App) -> Self {
        cx.try_global::<HealthHub>()
            .map(HealthHub::preview_launcher)
            .unwrap_or_else(|| Self::new(Arc::default(), None))
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Status> {
        self.activity.subscribe()
    }

    #[cfg(test)]
    pub(crate) fn with_fixture_package(mut self, package: PathBuf) -> Self {
        self.fixture_package = Some(package);
        self
    }

    pub(crate) fn running(&self, supervised: bool) -> Running {
        self.activity.send_if_modified(|status| {
            let previous = status.message();
            *if supervised {
                &mut status.supervised
            } else {
                &mut status.compatibility
            } += 1;
            status.message() != previous
        });
        Running {
            activity: self.activity.clone(),
            supervised,
        }
    }

    pub(crate) async fn supervise(
        &self,
        root: &Path,
        kind: Kind,
    ) -> Result<Option<(PreviewAgentEndpoint, tonic::Streaming<PreviewAgentEndpoint>)>> {
        let socket = if let Some(runtime) = &self.runtime {
            let owner = self.owner.clone();
            runtime
                .spawn(async move { owner.preview_launch_socket().await })
                .await?
        } else {
            self.owner.preview_launch_socket().await
        }
        .map_err(anyhow::Error::msg)?;
        let Some(socket) = socket.filter(|socket| {
            socket
                .hello
                .capabilities
                .iter()
                .any(|capability| capability == PREVIEW_AGENT_CAPABILITY)
        }) else {
            return Ok(None);
        };
        #[cfg(test)]
        let fixture_package = self.fixture_package.clone();
        #[cfg(not(test))]
        let fixture_package = None;
        let package = match fixture_package {
            Some(package) => package,
            None => tokio::task::spawn_blocking(bundle).await??,
        };
        let mut client = PreviewClient::new(socket.channel);
        let mut request = tonic::Request::new(PreviewAgentRequest {
            root: root
                .to_str()
                .context("Preview root must be UTF-8")?
                .to_owned(),
            package: package
                .to_str()
                .context("Preview package must be UTF-8")?
                .to_owned(),
            kind: Some(kind),
        });
        local_owner_headers(&mut request);
        request.metadata_mut().insert(
            gitterm_core::remote::metadata::STAGE8_CAPABILITY,
            tonic::metadata::MetadataValue::from_static("v1"),
        );
        let (endpoint, stream) = tokio::time::timeout(Duration::from_secs(60), async {
            let mut stream = client.preview_agent(request).await?.into_inner();
            let endpoint = stream
                .message()
                .await?
                .context("Preview agent stopped before readiness")?;
            Ok::<_, anyhow::Error>((endpoint, stream))
        })
        .await
        .context("wait for the local agent to start Preview")??;
        Ok(Some((endpoint, stream)))
    }
}

pub(crate) struct Running {
    activity: watch::Sender<Status>,
    supervised: bool,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.activity.send_if_modified(|status| {
            let previous = status.message();
            *if self.supervised {
                &mut status.supervised
            } else {
                &mut status.compatibility
            } -= 1;
            status.message() != previous
        });
    }
}

fn bundle() -> Result<PathBuf> {
    let exe = std::env::current_exe()?.canonicalize()?;
    let macos = exe
        .parent()
        .context("GitTerm executable directory is unavailable")?;
    let package = macos
        .parent()
        .and_then(Path::parent)
        .context("GitTerm Preview requires its app bundle")?;
    ensure!(
        macos.ends_with("Contents/MacOS")
            && package
                .extension()
                .is_some_and(|extension| extension == "app"),
        "GitTerm Preview requires its app bundle"
    );
    Ok(package.to_owned())
}

#[cfg(not(test))]
pub(crate) fn bundled_binary() -> Result<PathBuf> {
    let binary = bundle()?.join("Contents/MacOS/gitterm-v6-agent");
    ensure!(
        binary.symlink_metadata()?.is_file(),
        "Preview agent must be beside the GitTerm executable"
    );
    Ok(binary)
}
