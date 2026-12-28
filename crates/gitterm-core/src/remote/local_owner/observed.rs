use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::watch,
};
use tonic::transport::{Channel, Error};

use super::{owner_endpoint, ClientStream, Connector};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Connected(u64),
    Closed(u64),
}

/// Observe when HTTP/2 releases the proven socket, without a heartbeat.
pub async fn channel_with_connection(
    agent: &crate::remote::stage4_client::LocalAgent,
    expected_installation: Option<String>,
) -> Result<(Channel, watch::Receiver<ConnectionState>), Error> {
    observe(Connector {
        address: agent.address,
        owner_token: Arc::new(agent.token().to_owned()),
        expected_installation: expected_installation.map(Arc::new),
        root: None,
        observed: None,
    })
    .await
}

pub(super) async fn observe(
    mut connector: Connector,
) -> Result<(Channel, watch::Receiver<ConnectionState>), Error> {
    let (observed, state) = watch::channel(ConnectionState::Connecting);
    connector.observed = Some(observed);
    let channel = owner_endpoint().connect_with_connector(connector).await?;
    Ok((channel, state))
}

struct Guard {
    state: watch::Sender<ConnectionState>,
    generation: u64,
}

impl Guard {
    fn connected(state: watch::Sender<ConnectionState>) -> Self {
        let mut generation = 0;
        state.send_modify(|previous| {
            generation = match *previous {
                ConnectionState::Connecting => 1,
                ConnectionState::Connected(previous) | ConnectionState::Closed(previous) => {
                    previous + 1
                }
            };
            *previous = ConnectionState::Connected(generation);
        });
        Self { state, generation }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.state.send_if_modified(|current| {
            if *current != ConnectionState::Connected(self.generation) {
                return false;
            }
            *current = ConnectionState::Closed(self.generation);
            true
        });
    }
}

pub(super) struct Stream {
    inner: ClientStream,
    _guard: Option<Guard>,
}

impl Stream {
    pub(super) fn new(
        inner: ClientStream,
        observed: Option<watch::Sender<ConnectionState>>,
    ) -> Self {
        Self {
            inner,
            _guard: observed.map(Guard::connected),
        }
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buffer)
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buffer)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffers: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, buffers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_socket_closure_never_overrides_a_new_connection() {
        let (tx, state) = watch::channel(ConnectionState::Connecting);
        let old = Guard::connected(tx.clone());
        let new = Guard::connected(tx);
        assert_eq!(*state.borrow(), ConnectionState::Connected(2));
        drop(old);
        assert_eq!(*state.borrow(), ConnectionState::Connected(2));
        drop(new);
        assert_eq!(*state.borrow(), ConnectionState::Closed(2));
    }

    #[tokio::test]
    async fn an_idle_proven_http2_socket_reports_closed_without_a_request() {
        use crate::remote::{local_owner, stage4_client::LocalAgent};
        use tokio::io::AsyncWriteExt;

        let token = "fixture-token";
        use crate::remote::protocol::v6::{
            git_term_agent_client::GitTermAgentClient, HandshakeRequest,
        };

        let listener = Arc::new(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap());
        let agent = LocalAgent::new(listener.local_addr().unwrap(), token.into());
        let fixture_listener = listener.clone();
        let fixture = tokio::spawn(async move {
            let (tcp, _) = fixture_listener.accept().await.unwrap();
            let identity = local_owner::ServerIdentity::generate().unwrap();
            let mut stream = local_owner::accept(tcp, &identity, token)
                .await
                .unwrap()
                .admit("fixture")
                .await
                .unwrap();
            stream
                .write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0])
                .await
                .unwrap();
            std::future::pending::<()>().await;
        });
        let (channel, mut state) = channel_with_connection(&agent, None).await.unwrap();
        assert_eq!(*state.borrow_and_update(), ConnectionState::Connected(1));
        fixture.abort();
        let _ = fixture.await;
        tokio::time::timeout(std::time::Duration::from_secs(2), state.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*state.borrow(), ConnectionState::Closed(1));
        // A request queued at EOF cannot drive tonic's connector through a
        // new proof. A fresh Handshake must use a new observed channel.
        let mut client = GitTermAgentClient::new(channel);
        assert!(tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.handshake(HandshakeRequest::default())
        )
        .await
        .unwrap()
        .is_err());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), listener.accept())
                .await
                .is_err()
        );
    }
}
