//! The local client floor: the handoffs that are active. A local desktop
//! client must name every one of them in `gitterm-stage4-stores`, or its
//! request is refused with "Update GitTerm" (plan §2.2).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, Weak};

use gitterm_core::stage4::{self, FloorFile, FLOOR_FILE, FLOOR_SCHEMA};
use gitterm_core::state_lock::StateLock;
use tonic::metadata::MetadataMap;
use tonic::Status;

use crate::agentd::state_handoff::{self, HandoffError};

pub struct Stage4Floor {
    stage9: bool,
    pub(in crate::agentd) gpui_claims: crate::agentd::gpui_claim::Claims,
    /// `Err` when the floor file exists but could not be read at start:
    /// local desktop clients are then refused as "Agent unavailable".
    active: RwLock<Result<BTreeSet<String>, String>>,
    /// The active set each time it rises. Open local-owner connections
    /// watch it and end when it names a handoff they do not (`session_end`).
    raised: tokio::sync::watch::Sender<BTreeSet<String>>,
    connections: Mutex<ConnectionAdmission>,
}

pub const QUIT_OLDER: &str = "Quit the older GitTerm, then retry";

#[derive(Default)]
struct ConnectionAdmission {
    draining: Option<&'static str>,
    sessions: BTreeMap<usize, (Weak<SessionStores>, BTreeSet<String>)>,
}

pub struct ConnectionDrain<'a>(&'a Mutex<ConnectionAdmission>);

pub const QUIT_OLDER_WORK: &str = "An older GitTerm is still connected; quit it and retry";

impl ConnectionDrain<'_> {
    pub fn has_old_sessions(&self) -> bool {
        let mut admission = lock_admission(self.0);
        admission
            .sessions
            .retain(|_, (session, _)| session.strong_count() > 0);
        let handoff = admission.draining.expect("drain is active");
        admission
            .sessions
            .values()
            .any(|(_, named)| !named.contains(handoff))
    }
}

impl Drop for ConnectionDrain<'_> {
    fn drop(&mut self) {
        lock_admission(self.0).draining = None;
    }
}

fn lock_admission(lock: &Mutex<ConnectionAdmission>) -> MutexGuard<'_, ConnectionAdmission> {
    lock.lock().expect("stage 4 connection admission poisoned")
}

/// The handoffs one local-owner connection named, from the
/// `gitterm-stage4-stores` header of its requests (the latest wins).
/// `None` until a request names any.
#[derive(Debug, Default)]
pub struct SessionStores(std::sync::Mutex<Option<BTreeSet<String>>>);

impl SessionStores {
    /// Record what a request on this connection names, if it names any.
    pub fn note(&self, metadata: &MetadataMap) {
        if let Some(value) = metadata
            .get(stage4::STORES_HEADER)
            .and_then(|value| value.to_str().ok())
        {
            *self.0.lock().expect("session stores poisoned") = Some(stage4::parse_stores(value));
        }
    }

    fn covers(&self, active: &BTreeSet<String>) -> bool {
        let named = self.0.lock().expect("session stores poisoned");
        named
            .as_ref()
            .is_some_and(|named| stage4::missing(active, named).is_empty())
    }

    pub(crate) fn legacy_task_link(metadata: &MetadataMap) -> Self {
        let stores = Self::default();
        stores.note(metadata);
        stores
            .0
            .lock()
            .expect("session stores poisoned")
            .get_or_insert_with(BTreeSet::new)
            .extend(stage4::HANDOFFS.iter().map(|name| (*name).to_owned()));
        stores
    }
}

impl Stage4Floor {
    pub fn load(agent_root: &std::path::Path) -> Self {
        let active = stage4::read_floor(agent_root);
        if let Err(error) = &active {
            eprintln!("[agent] stage 4 floor unreadable; local desktops are refused: {error}");
        }
        Self::new(active)
    }

    pub(crate) fn with_stage9(mut self) -> Self {
        self.stage9 = true;
        self
    }

    pub(crate) fn repair() -> Self {
        Self::new(Ok(BTreeSet::new())).with_stage9()
    }

    fn new(active: Result<BTreeSet<String>, String>) -> Self {
        let raised = tokio::sync::watch::Sender::new(active.clone().unwrap_or_default());
        Self {
            stage9: false,
            gpui_claims: Default::default(),
            active: RwLock::new(active),
            raised,
            connections: Mutex::default(),
        }
    }

    #[cfg(test)]
    pub fn with_active(active: &[&str]) -> Self {
        Self::new(Ok(active.iter().map(|name| (*name).to_owned()).collect()))
    }

    /// Resolves when the floor rises to a handoff `stores` does not name,
    /// which ends that local session (plan §2.2: "the agent first ends
    /// every open local session that does not name it"). A new connection
    /// is judged by the floor check on its handshake, not here.
    pub fn session_end(
        &self,
        stores: std::sync::Arc<SessionStores>,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let mut raised = self.raised.subscribe();
        raised.mark_unchanged();
        async move {
            loop {
                if raised.changed().await.is_err() {
                    return std::future::pending().await;
                }
                let active = raised.borrow_and_update().clone();
                if !stores.covers(&active) {
                    return;
                }
            }
        }
    }

    pub fn active(&self) -> Result<BTreeSet<String>, String> {
        self.active.read().expect("stage 4 floor poisoned").clone()
    }

    pub fn is_active(&self, handoff: &str) -> bool {
        self.active().is_ok_and(|active| active.contains(handoff))
    }

    /// The running agent requires the release marker even before the first
    /// migration. Keep it out of the persisted handoff floor for rollback.
    #[allow(clippy::result_large_err)]
    pub(crate) fn check_stage9(&self, metadata: &MetadataMap) -> Result<(), Status> {
        if self.stage9
            && !metadata
                .get(stage4::STORES_HEADER)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| {
                    value
                        .split(',')
                        .any(|name| name.trim() == stage4::STAGE9_CLIENT)
                })
        {
            return Err(Status::failed_precondition(stage4::refusal(&[
                stage4::STAGE9_CLIENT.into(),
            ])));
        }
        self.gpui_claims.check(metadata)
    }

    /// Admit a local desktop client whose request carries `metadata`.
    #[allow(clippy::result_large_err)] // Tonic's Status by value.
    pub fn check(&self, metadata: &MetadataMap) -> Result<(), Status> {
        self.admit(metadata, None)
    }

    /// Check the floor and register an admitted slice-2 owner connection
    /// against the same gate that starts the N drain.
    #[allow(clippy::result_large_err)]
    pub fn admit(
        &self,
        metadata: &MetadataMap,
        session: Option<&Arc<SessionStores>>,
    ) -> Result<(), Status> {
        self.check_stage9(metadata)?;
        let named = metadata
            .get(stage4::STORES_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(stage4::parse_stores)
            .unwrap_or_default();
        let mut admission = lock_admission(&self.connections);
        let active = self.active();
        check_named(&active, &named)?;
        if let Some(handoff) = admission
            .draining
            .filter(|handoff| !named.contains(*handoff))
        {
            let message = if handoff == stage4::HANDOFF_WORK {
                QUIT_OLDER_WORK
            } else {
                QUIT_OLDER
            };
            return Err(Status::failed_precondition(message));
        }
        if let Some(session) = session
            .filter(|_| active.is_ok_and(|active| !active.contains(stage4::HANDOFF_REVIEW_MARKS)))
        {
            admission
                .sessions
                .retain(|_, (session, _)| session.strong_count() > 0);
            admission.sessions.insert(
                Arc::as_ptr(session) as usize,
                (Arc::downgrade(session), named),
            );
        }
        Ok(())
    }

    pub fn drain_connections(&self) -> ConnectionDrain<'_> {
        self.drain(stage4::HANDOFF_CONNECTIONS)
    }

    pub(super) fn drain(&self, handoff: &'static str) -> ConnectionDrain<'_> {
        let mut admission = lock_admission(&self.connections);
        assert!(
            admission.draining.is_none(),
            "overlapping Stage 4 activations"
        );
        admission.draining = Some(handoff);
        ConnectionDrain(&self.connections)
    }

    #[allow(clippy::result_large_err)]
    pub(crate) fn check_task_link(&self, stores: &SessionStores) -> Result<(), Status> {
        let names = stores.0.lock().expect("session stores poisoned");
        check_named(&self.active(), names.as_ref().unwrap_or(&BTreeSet::new()))
    }

    /// Add `handoff` to the floor file, then to memory, then end every open
    /// local-owner session that does not name it. New handshakes are
    /// refused from the memory update on, so an ended session cannot come
    /// back below the floor. Called on the Stage 4 writer before the
    /// handoff's receipt turns active. Older desktops on the bearer
    /// listener need no ending here: a Live one holds the desktop
    /// `.task-host.lock`, so D cannot fence while it runs, and P's sources
    /// are fenced by the agent during activation.
    pub fn raise(&self, lock: &StateLock, handoff: &str) -> Result<(), HandoffError> {
        self.raise_all(lock, &[handoff])
    }

    pub(crate) fn raise_all(
        &self,
        lock: &StateLock,
        handoffs: &[&str],
    ) -> Result<(), HandoffError> {
        let mut guard = self.active.write().expect("stage 4 floor poisoned");
        let mut active = guard
            .as_ref()
            .map_err(|error| HandoffError::Invalid(format!("stage 4 floor unreadable: {error}")))?
            .clone();
        let previous = active.len();
        active.extend(handoffs.iter().map(|handoff| (*handoff).to_owned()));
        if active.len() == previous {
            return Ok(());
        }
        state_handoff::persist(
            lock,
            &lock.root().join(FLOOR_FILE),
            &FloorFile {
                schema: FLOOR_SCHEMA,
                active: active.clone(),
            },
        )?;
        *guard = Ok(active.clone());
        drop(guard);
        self.raised.send_replace(active);
        Ok(())
    }
}

#[allow(clippy::result_large_err)]
fn check_named(
    active: &Result<BTreeSet<String>, String>,
    named: &BTreeSet<String>,
) -> Result<(), Status> {
    match active {
        Ok(active) => {
            let missing = stage4::missing(active, named);
            if missing.is_empty() {
                Ok(())
            } else {
                Err(Status::failed_precondition(stage4::refusal(&missing)))
            }
        }
        Err(_) => Err(Status::unavailable(stage4::AGENT_UNAVAILABLE)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(stores: Option<&str>) -> MetadataMap {
        let mut map = MetadataMap::new();
        if let Some(stores) = stores {
            map.insert(stage4::STORES_HEADER, stores.parse().unwrap());
        }
        map
    }

    #[test]
    fn floor_refuses_unnamed() {
        let floor = Stage4Floor::with_active(&["x"]);
        let refused = floor.check(&metadata(None)).unwrap_err();
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        // Stage 4 to 8 apps show "Update GitTerm" only for this exact prefix.
        assert!(refused.message().starts_with(
            "Update app: this GitTerm is older than the settings its agent now keeps"
        ));
        assert!(floor.check(&metadata(Some(""))).is_err());
        floor.check(&metadata(Some("x"))).unwrap();
        floor.check(&metadata(Some("x,y"))).unwrap();
        // An empty floor admits a client that names nothing.
        Stage4Floor::with_active(&[])
            .check(&metadata(None))
            .unwrap();
    }

    #[test]
    fn raise_writes_the_floor_file_then_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let lock =
            StateLock::acquire_named_in_existing_root(dir.path(), ".stage4-state.lock").unwrap();
        let floor = Stage4Floor::load(dir.path());
        floor.check(&metadata(None)).unwrap();
        floor.raise(&lock, "d").unwrap();
        assert!(floor.check(&metadata(None)).is_err());
        assert_eq!(
            stage4::read_floor(dir.path()).unwrap(),
            ["d".to_string()].into_iter().collect()
        );
        // A restarted agent reads the same floor.
        assert!(Stage4Floor::load(dir.path())
            .check(&metadata(None))
            .is_err());
        Stage4Floor::load(dir.path())
            .check(&metadata(Some("d")))
            .unwrap();
    }

    /// Review finding 9: raising the floor ends open sessions that do not
    /// name the new handoff, and keeps those that do.
    #[tokio::test]
    async fn raise_ends_sessions_below_the_new_floor() {
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let lock =
            StateLock::acquire_named_in_existing_root(dir.path(), ".stage4-state.lock").unwrap();
        let floor = Stage4Floor::load(dir.path());
        let session = |stores: Option<&str>| {
            let named = std::sync::Arc::new(SessionStores::default());
            named.note(&metadata(stores));
            tokio::spawn(floor.session_end(named))
        };
        let silent = session(None);
        let names_d = session(Some("d"));
        let names_dp = session(Some("d,p"));
        floor.raise(&lock, "d").unwrap();
        tokio::time::timeout(Duration::from_secs(5), silent)
            .await
            .expect("a session naming nothing ends")
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!names_d.is_finished());
        assert!(!names_dp.is_finished());
        floor.raise(&lock, "p").unwrap();
        tokio::time::timeout(Duration::from_secs(5), names_d)
            .await
            .expect("a session naming only d ends at p")
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!names_dp.is_finished());
        // A session opened after the raise is not ended by the floor it saw.
        let late = session(None);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!late.is_finished());
        names_dp.abort();
        late.abort();
    }

    #[test]
    fn floor_file_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(FLOOR_FILE),
            b"{\"schema\":1,\"active\":[\"d\"",
        )
        .unwrap();
        let floor = Stage4Floor::load(dir.path());
        // Unavailable, never "Update GitTerm", whatever the client names.
        for stores in [None, Some("d,p,n,k,v")] {
            let refused = floor.check(&metadata(stores)).unwrap_err();
            assert_eq!(refused.code(), tonic::Code::Unavailable);
            assert_eq!(refused.message(), stage4::AGENT_UNAVAILABLE);
        }
        let lock =
            StateLock::acquire_named_in_existing_root(dir.path(), ".stage4-state.lock").unwrap();
        assert!(floor.raise(&lock, "d").is_err());
    }
}
