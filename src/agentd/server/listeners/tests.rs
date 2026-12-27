use super::*;
use crate::agentd::{
    protocol::v6::{
        git_term_agent_client::GitTermAgentClient, lifecycle_client::LifecycleClient,
        HandshakeRequest, WatchHealthRequest,
    },
    server::{claude_chat_start_config, tests, PhoneServerConfig, PROTOCOL_VERSION},
};
use tonic::{transport::Channel, Request};

fn owner_request<T>(message: T) -> Request<T> {
    let mut request = Request::new(message);
    request
        .metadata_mut()
        .insert("authorization", "Bearer fixture-owner".parse().unwrap());
    request
}

async fn handshake(channel: Channel) -> String {
    GitTermAgentClient::new(channel)
        .handshake(owner_request(HandshakeRequest {
            client_name: "listener fixture".into(),
            client_version: "0".into(),
            protocol_version: PROTOCOL_VERSION,
        }))
        .await
        .unwrap()
        .into_inner()
        .agent_name
}

async fn channel(address: SocketAddr) -> Channel {
    Channel::from_shared(format!("http://{address}"))
        .unwrap()
        .connect()
        .await
        .unwrap()
}

#[tokio::test]
async fn local_and_phone_are_independent_of_a_missing_network_address() {
    let address = "192.0.2.24:0".parse().unwrap();
    let listeners = TcpListeners::bind(address).await.unwrap();
    let local = listeners.primary.local_addr().unwrap();
    assert!(
        matches!(listeners.remote.as_ref().unwrap().initial, Err(ref error)
        if error.kind() == io::ErrorKind::AddrNotAvailable)
    );

    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("agent");
    let desktop = root.path().join("desktop");
    std::fs::create_dir(&store).unwrap();
    std::fs::create_dir(&desktop).unwrap();
    let (service, spawned) = tests::fake_chat_service();
    let service = service
        .with_health(&store)
        .with_local_host(&store, "fixture-owner".into())
        .unwrap()
        .with_phone_listener(
            &PhoneServerConfig {
                bind_addr: address,
                store_dir: store,
                required: true,
                apns: None,
                app_config_root: None,
            },
            desktop,
            root.path().to_owned(),
        )
        .unwrap();
    let config =
        claude_chat_start_config(&tests::start_json(root.path().to_str().unwrap()).to_string())
            .unwrap();
    let _chat = service.claude_chats.start_or_attach(config, None);
    let phone = service.phone_host.as_ref().unwrap().clone();
    assert!(phone
        .status(None)
        .unwrap()
        .status
        .contains(&address.to_string()));

    let fixture_network = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let network = fixture_network.local_addr().unwrap();
    let mut fixture_network = Some(fixture_network);
    let server = tokio::spawn(listeners.serve_with_retry(
        service,
        Arc::new("fixture-network".into()),
        Arc::new("fixture-owner".into()),
        CancellationToken::new(),
        move |requested| {
            assert_eq!(requested, address);
            std::future::ready(Ok(fixture_network.take().expect("bind only once")))
        },
    ));
    let phone_task = tokio::spawn(async move { phone.run().await });
    tokio::time::timeout(Duration::from_secs(5), async {
        let local = channel(local).await;
        let name = handshake(local.clone()).await;
        let mut health = LifecycleClient::new(local.clone())
            .watch(owner_request(WatchHealthRequest {}))
            .await
            .unwrap()
            .into_inner();
        let waiting = health
            .message()
            .await
            .unwrap()
            .unwrap()
            .remote_access
            .unwrap();
        assert_eq!(waiting.state(), RemoteAccessState::WaitingForAddress);
        assert_eq!(waiting.address, address.to_string());
        assert!(!waiting.os_error.is_empty());
        let ready = health
            .message()
            .await
            .unwrap()
            .unwrap()
            .remote_access
            .unwrap();
        assert_eq!(ready.state(), RemoteAccessState::Ready);
        assert_eq!(handshake(channel(network).await).await, name);
        assert_eq!(handshake(local).await, name);
        assert_eq!(spawned.lock().unwrap().len(), 1);
    })
    .await
    .unwrap();
    phone_task.abort();
    server.abort();
}

#[tokio::test]
async fn network_bind_errors_other_than_missing_address_are_fatal_at_startup() {
    let address = "192.0.2.24:0".parse().unwrap();
    let error = io::Error::from(io::ErrorKind::AddrInUse);
    let message = TcpListeners::bind_with(address, |requested| {
        assert_eq!(requested, address);
        std::future::ready(Err(io::Error::from(io::ErrorKind::AddrInUse)))
    })
    .await
    .err()
    .expect("a non-address error must fail before candidate commit");
    assert!(message.contains(&address.to_string()));
    assert!(message.contains(&error.to_string()));
}

#[cfg(target_os = "macos")]
#[tokio::test(start_paused = true)]
async fn network_retry_resumes_only_after_a_failed_drain_reopens() {
    let (service, _) = tests::fake_chat_service();
    let activity = service.health_activity().clone();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let listening = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listening.local_addr().unwrap();
    let mut listening = Some(listening);
    let stop = CancellationToken::new();
    let pending = tokio::spawn({
        let calls = calls.clone();
        let stop = stop.clone();
        async move {
            retry(address, &service, &stop, |_| {
                calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                std::future::ready(Ok(listening.take().unwrap()))
            })
            .await
        }
    });
    tokio::task::yield_now().await;
    assert!(activity.close_for_update(true));
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(40)).await;
    assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 0);
    activity.reopen_after_failed_drain();
    assert_eq!(
        pending.await.unwrap().unwrap().local_addr().unwrap(),
        address
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
}
