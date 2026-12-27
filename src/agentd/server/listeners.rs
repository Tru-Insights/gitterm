use std::{future::Future, io, net::SocketAddr, sync::Arc, time::Duration};

use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use super::{serve_bound, GitTermAgentService};
use crate::agentd::protocol::v6::{RemoteAccessState, RemoteAccessStatus};

const MAX_RETRY: Duration = Duration::from_secs(30);

pub(super) struct TcpListeners {
    primary: TcpListener,
    remote: Option<RemoteListener>,
}

struct RemoteListener {
    address: SocketAddr,
    initial: io::Result<TcpListener>,
}

impl TcpListeners {
    pub(super) async fn bind(address: SocketAddr) -> Result<Self, String> {
        Self::bind_with(address, TcpListener::bind).await
    }

    async fn bind_with<F>(
        address: SocketAddr,
        bind: impl FnOnce(SocketAddr) -> F,
    ) -> Result<Self, String>
    where
        F: Future<Output = io::Result<TcpListener>>,
    {
        if address.ip().is_loopback() || address.ip().is_unspecified() {
            return Ok(Self {
                primary: TcpListener::bind(address)
                    .await
                    .map_err(|error| bind_error(address, &error))?,
                remote: None,
            });
        }
        let local = gitterm_core::remote::task_host_link::local_address(address);
        let primary = TcpListener::bind(local)
            .await
            .map_err(|error| bind_error(local, &error))?;
        let initial = bind(address).await;
        if let Err(error) = &initial {
            if error.kind() != io::ErrorKind::AddrNotAvailable {
                return Err(bind_error(address, error));
            }
        }
        Ok(Self {
            primary,
            remote: Some(RemoteListener { address, initial }),
        })
    }

    pub(super) fn serve(
        self,
        service: GitTermAgentService,
        expected: Arc<String>,
        own: Arc<String>,
        stopping: CancellationToken,
    ) -> impl Future<Output = Result<(), tonic::transport::Error>> {
        self.serve_with_retry(service, expected, own, stopping, TcpListener::bind)
    }

    fn serve_with_retry<F>(
        self,
        service: GitTermAgentService,
        expected: Arc<String>,
        own: Arc<String>,
        stopping: CancellationToken,
        bind: impl FnMut(SocketAddr) -> F,
    ) -> impl Future<Output = Result<(), tonic::transport::Error>>
    where
        F: Future<Output = io::Result<TcpListener>>,
    {
        if let Some(remote) = &self.remote {
            publish(&service, remote.address, remote.initial.as_ref().err());
        }
        async move {
            let local = serve_bound(service.clone(), expected.clone(), own.clone(), self.primary);
            let Some(remote) = self.remote else {
                return local.await;
            };
            let network = async {
                let listener = match remote.initial {
                    Ok(listener) => listener,
                    Err(_) => match retry(remote.address, &service, &stopping, bind).await {
                        Some(listener) => listener,
                        None => return std::future::pending().await,
                    },
                };
                serve_bound(service, expected, own, listener).await
            };
            tokio::select! { result = local => result, result = network => result }
        }
    }
}

#[cfg(test)]
mod tests;

async fn retry<F>(
    address: SocketAddr,
    service: &GitTermAgentService,
    stopping: &CancellationToken,
    mut bind: impl FnMut(SocketAddr) -> F,
) -> Option<TcpListener>
where
    F: Future<Output = io::Result<TcpListener>>,
{
    let mut delay = Duration::from_secs(1);
    let mut logged = false;
    #[cfg(target_os = "macos")]
    let mut task_work = service.health_activity().subscribe_task_work();
    loop {
        #[cfg(target_os = "macos")]
        {
            tokio::select! {
                biased;
                () = stopping.cancelled() => return None,
                result = task_work.wait_for(|state| !state.draining) => {
                    result.ok()?;
                }
            }
            tokio::select! {
                biased;
                () = stopping.cancelled() => return None,
                _ = task_work.wait_for(|state| state.draining) => continue,
                () = tokio::time::sleep(delay) => (),
            }
        }
        #[cfg(not(target_os = "macos"))]
        tokio::select! {
            biased;
            () = stopping.cancelled() => return None,
            () = tokio::time::sleep(delay) => (),
        }
        match bind(address).await {
            Ok(listener) => {
                publish(service, address, None);
                return Some(listener);
            }
            Err(error) => {
                if error.kind() != io::ErrorKind::AddrNotAvailable {
                    if !logged {
                        eprintln!("[agent] {}", bind_error(address, &error));
                        logged = true;
                    }
                    delay = MAX_RETRY;
                } else {
                    delay = (delay * 2).min(MAX_RETRY);
                }
                publish(service, address, Some(&error));
            }
        }
    }
}

fn bind_error(address: SocketAddr, error: &io::Error) -> String {
    format!("Bind agent listener at {address}: {error}")
}

fn publish(service: &GitTermAgentService, address: SocketAddr, error: Option<&io::Error>) {
    let state = match error.map(io::Error::kind) {
        None => RemoteAccessState::Ready,
        Some(io::ErrorKind::AddrNotAvailable) => RemoteAccessState::WaitingForAddress,
        Some(_) => RemoteAccessState::BindFailed,
    };
    service
        .health_activity()
        .set_remote_access(RemoteAccessStatus {
            state: state.into(),
            address: address.to_string(),
            os_error: error.map(ToString::to_string).unwrap_or_default(),
        });
}
