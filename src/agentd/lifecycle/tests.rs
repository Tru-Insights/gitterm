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
