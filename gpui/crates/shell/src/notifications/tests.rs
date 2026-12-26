use std::{cell::RefCell, rc::Rc};

use gitterm_core::remote::client::{RemoteAgentBackend, RemoteAgentClientConfig};
use gpui::{AppContext, Entity, TestAppContext};
use presenter::Center;
use tokio::sync::oneshot;

use super::*;

#[derive(Clone, Default)]
struct FakeCenter(Rc<RefCell<Calls>>);

#[derive(Default)]
struct Calls {
    authorization: Vec<bool>,
    deny: bool,
    notices: Vec<String>,
}

fn reply<T>(value: T) -> oneshot::Receiver<T> {
    let (tx, rx) = oneshot::channel();
    _ = tx.send(value);
    rx
}

impl Center for FakeCenter {
    fn authorization(&self, request: bool) -> oneshot::Receiver<Authorization> {
        self.0.borrow_mut().authorization.push(request);
        reply(if self.0.borrow().deny {
            Authorization::Denied
        } else if request {
            Authorization::Authorized
        } else {
            Authorization::Undetermined
        })
    }

    fn post(&self, notice: &pb::AttentionNotice) -> oneshot::Receiver<bool> {
        self.0.borrow_mut().notices.push(notice.notice_id.clone());
        reply(true)
    }
}

fn notice(id: &str) -> pb::AttentionNotice {
    pb::AttentionNotice {
        notice_id: id.into(),
        title: "Fixture chat".into(),
        body: "Input or approval needed".into(),
        expires_at: millis() + 60_000,
        ..Default::default()
    }
}

#[test]
fn notification_presenter_never_requests_at_notice() {
    let fake = FakeCenter::default();
    let mut launched_enabled = Presenter::new(Some(Box::new(fake.clone())));
    assert!(launched_enabled.present(&notice("before-launch")).is_none());
    assert!(fake.0.borrow().authorization.is_empty());
    let mut settings = launched_enabled.set_enabled(true).unwrap();
    assert!(launched_enabled.present(&notice("pending")).is_none());
    launched_enabled.status = settings.try_recv().unwrap();
    assert!(
        launched_enabled
            .present(&notice("granted"))
            .unwrap()
            .try_recv()
            .unwrap()
    );
    assert_eq!(fake.0.borrow().authorization, [true]);
    assert_eq!(fake.0.borrow().notices, ["granted"]);

    let fake = FakeCenter::default();
    let mut launched_muted = Presenter::new(Some(Box::new(fake.clone())));
    launched_muted
        .set_enabled(false)
        .unwrap()
        .try_recv()
        .unwrap();
    assert!(launched_muted.present(&notice("muted")).is_none());
    launched_muted
        .set_enabled(true)
        .unwrap()
        .try_recv()
        .unwrap();
    assert_eq!(fake.0.borrow().authorization, [false, true]);
}

#[test]
fn denied_center_drops_notices_after_authorization() {
    let fake = FakeCenter::default();
    fake.0.borrow_mut().deny = true;
    let mut presenter = Presenter::new(Some(Box::new(fake.clone())));
    presenter.status = presenter.set_enabled(true).unwrap().try_recv().unwrap();
    assert_eq!(presenter.status, Authorization::Denied);
    assert!(presenter.present(&notice("denied")).is_none());
    assert!(fake.0.borrow().notices.is_empty());
}

fn fixture(
    cx: &mut TestAppContext,
    enabled: bool,
) -> (tempfile::TempDir, Entity<WorkspaceOwner>, FakeCenter) {
    let root = tempfile::tempdir().unwrap();
    let fake = FakeCenter::default();
    let center = fake.clone();
    let owner = cx.new(|cx| WorkspaceOwner::new(Default::default(), None, cx));
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    owner.update(cx, |owner, cx| {
        let mut state = Notifications::new(Instant::now());
        state.presenter = Presenter::new(Some(Box::new(center)));
        for key in [None, Some("mini-fixture".to_owned())] {
            let backend = RemoteAgentBackend::local_owner(
                RemoteAgentClientConfig {
                    remote_id: key.clone().unwrap_or_default(),
                    name: "Fixture".into(),
                    endpoint: String::new(),
                    token_ref: String::new(),
                },
                root.path().join("offline-agent"),
                "fixture",
            );
            let (watch, _) = attention::Host::new(
                backend,
                "fixture-device",
                key.as_deref().unwrap_or("local-fixture"),
            )
            .watch(executor.handle(), enabled);
            state.hosts.insert(
                key,
                Host {
                    watch,
                    _updates: cx.spawn(async |_, _| std::future::pending().await),
                    rows: Rows::default(),
                    tabs: HashMap::new(),
                    pulsing: HashSet::new(),
                    unavailable: None,
                    active: false,
                    posting: HashSet::new(),
                    presented: HashSet::new(),
                    discarded: HashSet::new(),
                    presentation_order: VecDeque::new(),
                },
            );
        }
        owner.notifications = Some(state);
        owner.set_notifications_enabled(enabled, cx);
    });
    cx.run_until_parked();
    (root, owner, fake)
}

#[gpui::test]
fn laptop_notified_for_hidden_mini_workspace(cx: &mut TestAppContext) {
    let (_root, owner, fake) = fixture(cx, true);
    let remote = Some("mini-fixture".into());
    owner.update(cx, |owner, cx| {
        owner.attention_update(
            &remote,
            Update::Event(Event::Notice(notice("mini-input"))),
            cx,
        );
        owner.attention_update(
            &remote,
            Update::Event(Event::Notice(notice("mini-input"))),
            cx,
        );
    });
    cx.run_until_parked();
    owner.update(cx, |owner, cx| {
        owner.attention_update(
            &remote,
            Update::Event(Event::Notice(notice("mini-input"))),
            cx,
        );
    });
    assert_eq!(fake.0.borrow().notices, ["mini-input"]);
}

#[gpui::test]
fn mute_is_per_client(cx: &mut TestAppContext) {
    let (_root, owner, fake) = fixture(cx, true);
    owner.update(cx, |owner, cx| {
        owner.set_notifications_enabled(false, cx);
        for key in [None, Some("mini-fixture".into())] {
            owner.attention_update(&key, Update::Event(Event::Notice(notice("from-host"))), cx);
        }
    });
    assert!(fake.0.borrow().notices.is_empty());
}

#[gpui::test]
fn hidden_chat_no_attention_ingest(cx: &mut TestAppContext) {
    let (_root, owner, _) = fixture(cx, false);
    let remote = Some("mini-fixture".into());
    owner.update(cx, |owner, cx| {
        let row = pb::SessionAttention {
            session_uid: "hidden-session".into(),
            reason: pb::SessionAttentionReason::HumanInputRequired.into(),
            ..Default::default()
        };
        owner.attention_update(&remote, Update::Event(Event::Session(row.clone())), cx);
        let state = owner.notifications.as_ref().unwrap();
        assert!(state.fixture_panes.is_empty());
        assert_eq!(
            state.rows(remote.as_deref()).unwrap().get("hidden-session"),
            Some(&row)
        );
        assert!(
            state.pulse_task.is_none(),
            "rows without any visible marker do not animate"
        );
    });
}
