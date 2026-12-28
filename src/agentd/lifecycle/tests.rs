use super::*;
use futures_util::FutureExt;

#[tokio::test(start_paused = true)]
async fn health_streams_only_on_change() {
    let activity = Activity::default();
    let mut stream = watch_activity(AgentHealth::default(), &activity);
    assert_eq!(
        stream.next().await.unwrap().unwrap().activity,
        Some(AgentActivity::default())
    );
    assert!(stream.next().now_or_never().is_none());
    activity.runs_changed(0);
    assert!(stream.next().now_or_never().is_none());

    for runs in 1..=50 {
        activity.runs_changed(runs);
        assert!(stream.next().now_or_never().is_none());
    }
    tokio::time::advance(MIN_INTERVAL - Duration::from_millis(1)).await;
    assert!(stream.next().now_or_never().is_none());
    tokio::time::advance(Duration::from_millis(1)).await;
    assert_eq!(
        stream.next().await.unwrap().unwrap().activity.unwrap().runs,
        50
    );
    for runs in 51..=100 {
        activity.runs_changed(runs);
        assert!(stream.next().now_or_never().is_none());
    }
    // A burst whose final projection equals the last sent snapshot is silent.
    activity.runs_changed(50);
    tokio::time::advance(MIN_INTERVAL).await;
    assert!(stream.next().now_or_never().is_none());
    activity.runs_changed(101);
    assert_eq!(
        stream.next().await.unwrap().unwrap().activity.unwrap().runs,
        101
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn lifecycle_mutations_refuse_a_relay_even_with_local_owner_proof() {
    use crate::agentd::local_owner_server::LocalOwnerConnection;

    fn relayed<T>(message: T) -> Request<T> {
        let mut request = Request::new(message);
        request.extensions_mut().insert(LocalOwnerConnection {
            peer: "127.0.0.1:12345".parse().unwrap(),
            stores: Default::default(),
        });
        request.metadata_mut().insert(
            gitterm_core::remote::metadata::CONNECTION,
            "fixture-connection".parse().unwrap(),
        );
        request
    }

    let service = HealthService {
        agent: GitTermAgentService::new("fixture".into()),
        root: Arc::new(PathBuf::from("/fixture")),
        owner_endpoint: Some("127.0.0.1:12346".parse().unwrap()),
        distinct_legacy_owner: true,
    };
    let request = service
        .request_update(relayed(RequestAgentUpdateRequest::default()))
        .await;
    assert_eq!(request.unwrap_err().code(), tonic::Code::PermissionDenied);
    let cancel = service
        .cancel_update(relayed(CancelAgentUpdateRequest::default()))
        .await;
    assert_eq!(cancel.unwrap_err().code(), tonic::Code::PermissionDenied);
}
