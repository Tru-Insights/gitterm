//! Multiplex the desktop's root-based owner RPCs across caller runtimes.
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{mpsc, Arc, Mutex, OnceLock},
};

use tokio::{
    runtime::{Builder, Handle},
    sync::watch,
};
use tonic::transport::Channel;

use super::{observed, root_connector, transport_unavailable, ConnectionState};
use crate::remote::client::RemoteAgentClientError;

pub(in crate::remote) struct OwnerRoot {
    root: PathBuf,
    general: Arc<Mutex<Connection>>,
    terminal: Arc<Mutex<Connection>>,
}

#[derive(Default)]
enum Connection {
    #[default]
    Idle,
    Opening(watch::Receiver<Option<Result<Channel, RemoteAgentClientError>>>),
    Open(Socket),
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
                    general: Arc::default(),
                    terminal: Arc::default(),
                })
            })
            .clone()
    }

    pub(in crate::remote) async fn channel(&self) -> Result<Channel, RemoteAgentClientError> {
        static DRIVER: Driver = Driver::new("gitterm-local-owner");
        self.connect(&self.general, &DRIVER).await
    }

    pub(in crate::remote) async fn terminal_channel(
        &self,
    ) -> Result<Channel, RemoteAgentClientError> {
        // History bursts can occupy the general driver's I/O thread even with
        // separate connection windows. Give interactive I/O its own driver.
        static DRIVER: Driver = Driver::new("gitterm-local-terminal");
        self.connect(&self.terminal, &DRIVER).await
    }

    async fn connect(
        &self,
        shared: &Arc<Mutex<Connection>>,
        driver: &Driver,
    ) -> Result<Channel, RemoteAgentClientError> {
        let mut result = {
            let mut connection = shared.lock().unwrap();
            match &*connection {
                Connection::Open(socket)
                    if matches!(*socket.state.borrow(), ConnectionState::Connected(_)) =>
                {
                    return Ok(socket.channel.clone());
                }
                Connection::Opening(result) if result.has_changed().is_ok() => result.clone(),
                _ => {
                    let driver = driver.handle()?;
                    let (publish, result) = watch::channel(None);
                    *connection = Connection::Opening(result.clone());
                    let root = self.root.clone();
                    let shared = shared.clone();
                    // The driver's attempt outlives every caller waiting on it.
                    driver.spawn(async move {
                        let connector = root_connector(&root, None);
                        let opened = observed::observe(connector).await;
                        let mut connection = shared.lock().unwrap();
                        let outcome = match opened {
                            Ok((channel, state)) => {
                                *connection = Connection::Open(Socket {
                                    channel: channel.clone(),
                                    state,
                                });
                                Ok(channel)
                            }
                            Err(error) => {
                                *connection = Connection::Idle;
                                Err(RemoteAgentClientError::owner_unavailable(
                                    transport_unavailable(&error),
                                ))
                            }
                        };
                        publish.send_replace(Some(outcome));
                    });
                    result
                }
            }
        };
        let outcome = result
            .wait_for(Option::is_some)
            .await
            .map_err(|_| RemoteAgentClientError::new("Local owner driver stopped connecting"))?;
        outcome
            .as_ref()
            .expect("connection attempt completed")
            .clone()
    }
}

struct Driver {
    name: &'static str,
    handle: OnceLock<Result<Handle, String>>,
}

impl Driver {
    const fn new(name: &'static str) -> Self {
        Self {
            name,
            handle: OnceLock::new(),
        }
    }

    fn handle(&self) -> Result<&Handle, RemoteAgentClientError> {
        self.handle
            .get_or_init(|| {
                let (ready, started) = mpsc::sync_channel(1);
                std::thread::Builder::new()
                    .name(self.name.into())
                    .spawn(
                        move || match Builder::new_current_thread().enable_all().build() {
                            Ok(runtime) => {
                                if ready.send(Ok(runtime.handle().clone())).is_ok() {
                                    runtime.block_on(std::future::pending::<()>());
                                }
                            }
                            Err(error) => {
                                let _ =
                                    ready.send(Err(format!("Start local owner runtime: {error}")));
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
}
