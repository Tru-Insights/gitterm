//! The local client floor: the handoffs that are active. A local desktop
//! client must name every one of them in `gitterm-stage4-stores`, or its
//! handshake is refused with "Update app" (plan §2.2).

use std::collections::BTreeSet;
use std::sync::RwLock;

use gitterm_core::stage4::{self, FloorFile, FLOOR_FILE, FLOOR_SCHEMA};
use gitterm_core::state_lock::StateLock;
use tonic::metadata::MetadataMap;
use tonic::Status;

use crate::agentd::state_handoff::{self, HandoffError};

pub struct Stage4Floor {
    /// `Err` when the floor file exists but could not be read at start:
    /// local desktop clients are then refused as "Agent unavailable".
    active: RwLock<Result<BTreeSet<String>, String>>,
}

impl Stage4Floor {
    pub fn load(agent_root: &std::path::Path) -> Self {
        let active = stage4::read_floor(agent_root);
        if let Err(error) = &active {
            eprintln!("[agent] stage 4 floor unreadable; local desktops are refused: {error}");
        }
        Self {
            active: RwLock::new(active),
        }
    }

    #[cfg(test)]
    pub fn with_active(active: &[&str]) -> Self {
        Self {
            active: RwLock::new(Ok(active.iter().map(|name| (*name).to_owned()).collect())),
        }
    }

    pub fn active(&self) -> Result<BTreeSet<String>, String> {
        self.active.read().expect("stage 4 floor poisoned").clone()
    }

    pub fn is_active(&self, handoff: &str) -> bool {
        self.active().is_ok_and(|active| active.contains(handoff))
    }

    /// Admit a local desktop client whose request carries `metadata`.
    #[allow(clippy::result_large_err)] // Tonic's Status by value.
    pub fn check(&self, metadata: &MetadataMap) -> Result<(), Status> {
        let named = metadata
            .get(stage4::STORES_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(stage4::parse_stores)
            .unwrap_or_default();
        check_named(&self.active(), &named)
    }

    /// Add `handoff` to the floor file, then to memory. Called on the
    /// Stage 4 writer after older sessions are ended and before the
    /// handoff's receipt turns active.
    pub fn raise(&self, lock: &StateLock, handoff: &str) -> Result<(), HandoffError> {
        let mut guard = self.active.write().expect("stage 4 floor poisoned");
        let mut active = guard
            .as_ref()
            .map_err(|error| HandoffError::Invalid(format!("stage 4 floor unreadable: {error}")))?
            .clone();
        if !active.insert(handoff.to_owned()) {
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
        *guard = Ok(active);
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
        assert!(refused.message().starts_with(stage4::UPDATE_APP));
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

    #[test]
    fn floor_file_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(FLOOR_FILE),
            b"{\"schema\":1,\"active\":[\"d\"",
        )
        .unwrap();
        let floor = Stage4Floor::load(dir.path());
        // Unavailable, never "Update app", whatever the client names.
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
