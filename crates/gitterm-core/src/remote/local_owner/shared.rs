//! Multiplex the desktop's root-based owner RPCs across caller runtimes.
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{mpsc, Arc, Mutex, OnceLock},
};

use tokio::{
    runtime::{Builder, Handle},
    sync::{watch, Mutex as AsyncMutex},
};
use tonic::transport::Channel;

use super::{observed, root_connector, transport_unavailable, ConnectionState};
use crate::remote::client::RemoteAgentClientError;

pub(in crate::remote) struct OwnerRoot {
    root: PathBuf,
    socket: Arc<AsyncMutex<Option<Socket>>>,
}

struct Socket {
    channel: Channel,
    state: watch::Receiver<ConnectionState>,
}

impl OwnerRoot {
    pub(in crate::remote) fn at(root: PathBuf) -> Arc<Self> {
        // A desktop keeps its configured agent root for the life of the process.
        // Keep that root's transport alive between independently constructed backends.
        static ROOTS: OnceLock<Mutex<HashMap<PathBuf, Arc<OwnerRoot>>>> = OnceLock::new();
        let mut roots = ROOTS.get_or_init(Mutex::default).lock().unwrap();
        roots
            .entry(root.clone())
            .or_insert_with(|| {
                Arc::new(Self {
                    root,
                    socket: Arc::default(),
                })
            })
            .clone()
    }

    pub(in crate::remote) async fn channel(&self) -> Result<Channel, RemoteAgentClientError> {
        let mut socket = self.socket.clone().lock_owned().await;
        if let Some(open) = socket.as_ref() {
            if matches!(*open.state.borrow(), ConnectionState::Connected(_)) {
                return Ok(open.channel.clone());
            }
        }
        *socket = None;
        let connector = root_connector(&self.root, None);
        // Only connection opening owns the lock. Move it onto the driver's
        // runtime so cancellation of the first caller cannot start a second proof.
        driver()?
            .spawn(async move {
                let (channel, state) = observed::observe(connector).await.map_err(|error| {
                    RemoteAgentClientError::owner_unavailable(transport_unavailable(&error))
                })?;
                *socket = Some(Socket {
                    channel: channel.clone(),
                    state,
                });
                Ok(channel)
            })
            .await
            .map_err(|error| RemoteAgentClientError::new(format!("Local owner driver: {error}")))?
    }
}

fn driver() -> Result<&'static Handle, RemoteAgentClientError> {
    static DRIVER: OnceLock<Result<Handle, String>> = OnceLock::new();
    DRIVER
        .get_or_init(|| {
            let (ready, started) = mpsc::sync_channel(1);
            std::thread::Builder::new()
                .name("gitterm-local-owner".into())
                .spawn(
                    move || match Builder::new_current_thread().enable_all().build() {
                        Ok(runtime) => {
                            if ready.send(Ok(runtime.handle().clone())).is_ok() {
                                runtime.block_on(std::future::pending::<()>());
                            }
                        }
                        Err(error) => {
                            let _ = ready.send(Err(format!("Start local owner runtime: {error}")));
                        }
                    },
                )
                .map_err(|error| format!("Start local owner driver: {error}"))?;
            started
                .recv()
                .map_err(|error| format!("Local owner driver did not start: {error}"))?
        })
        .as_ref()
        .map_err(|error| RemoteAgentClientError::new(error.clone()))
}
