//! The device presentation outbox (TRU-150 Stage 4, plan §5 "Agent down").
//!
//! Presentation patches are queued, never dropped. The client keeps at most
//! one coalesced patch per shard (plus the one in flight), so the queue is
//! bounded by the shard count. Each is sent by request ID and retried on
//! reconnect with backoff. On quit with patches pending, the quit barrier
//! writes them to `presentation-outbox.json` in the GPUI root (0600, at most
//! 64 KB); the next launch replays them first and deletes the file once
//! every replayed patch has an answer. A replayed patch the agent answers
//! with `Aborted` (its shard moved on) is dropped and the agent's shard
//! kept.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The device presentation shard holding the presentation keys.
pub const GLOBAL_SHARD: &str = "global";
pub const OUTBOX_FILE: &str = "presentation-outbox.json";
/// The outbox file never exceeds this many bytes.
pub const OUTBOX_CAP: usize = 64 * 1024;
const OUTBOX_SCHEMA: u32 = 1;
/// Workspace shard fields kept when the outbox must shrink: the dock tree
/// and its sizes. Everything else the agent can recompute.
const KEPT_WHEN_SHRINKING: [&str; 2] = ["dock", "regions"];

/// One shard's patch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingPatch {
    pub shard: String,
    pub request_id: String,
    pub expected_revision: u64,
    pub fields: Map<String, Value>,
    /// When it last changed, in this outbox's order (drop order on quit).
    pub changed: u64,
    /// Read back from a previous run's outbox file.
    #[serde(default)]
    pub replay: bool,
}

#[derive(Serialize, Deserialize)]
struct OutboxFile {
    schema: u32,
    patches: Vec<PendingPatch>,
}

/// What the agent said about a sent patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendOutcome {
    /// Applied (or applied before, by request ID): the shard's new revision.
    Applied(u64),
    /// `expected_revision` no longer matches.
    Aborted,
    /// The device was revoked or its proof refused: discard everything.
    Revoked,
    /// Agent down, timeout or another error: keep and retry.
    Retry(String),
}

#[derive(Debug, Default)]
pub struct Outbox {
    /// Coalesced, not yet sent.
    queued: BTreeMap<String, PendingPatch>,
    /// Sent, waiting for an answer.
    in_flight: BTreeMap<String, PendingPatch>,
    /// The last revision seen for each shard (snapshot, receipt or delta).
    revisions: BTreeMap<String, u64>,
    /// Shards whose last live patch was answered `Aborted`: a second abort
    /// waits with backoff instead of resending at once.
    aborted: BTreeSet<String>,
    clock: u64,
}

fn new_request_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

impl Outbox {
    pub fn new(revisions: impl IntoIterator<Item = (String, u64)>) -> Self {
        Self {
            revisions: revisions.into_iter().collect(),
            ..Self::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.queued.is_empty() && self.in_flight.is_empty()
    }

    pub fn has_replays(&self) -> bool {
        self.queued
            .values()
            .chain(self.in_flight.values())
            .any(|patch| patch.replay)
    }

    pub fn revision(&self, shard: &str) -> u64 {
        self.revisions.get(shard).copied().unwrap_or(0)
    }

    /// Record a revision the agent reported (snapshot, receipt or delta).
    pub fn observe(&mut self, shard: &str, revision: u64) {
        let known = self.revisions.entry(shard.to_owned()).or_default();
        *known = (*known).max(revision);
    }

    /// The agent's current revision of `shard`, read after an `Aborted`:
    /// taken as it is, even when lower than the one known (the agent's
    /// copy was restored or reset), so the next send can land.
    pub fn set_revision(&mut self, shard: &str, revision: u64) {
        self.revisions.insert(shard.to_owned(), revision);
    }

    /// What to do with `outcome` for the in-flight patch of `shard`: a live
    /// patch aborted twice in a row is retried with backoff (`Retry`)
    /// rather than resent at once, so a revision that never matches cannot
    /// loop.
    pub fn escalate(&mut self, shard: &str, outcome: SendOutcome) -> SendOutcome {
        let replay = self.in_flight.get(shard).is_some_and(|patch| patch.replay);
        match outcome {
            SendOutcome::Aborted if !replay && !self.aborted.insert(shard.to_owned()) => {
                SendOutcome::Retry("the agent refused it again".into())
            }
            other => other,
        }
    }

    /// Queue `fields` for `shard`, merged over anything already queued for
    /// it (later values win). A patch in flight is never changed: its
    /// request ID must keep meaning the same fields.
    pub fn stage(&mut self, shard: &str, fields: Map<String, Value>) {
        if fields.is_empty() {
            return;
        }
        self.clock += 1;
        let changed = self.clock;
        let patch = self
            .queued
            .entry(shard.to_owned())
            .or_insert_with(|| PendingPatch {
                shard: shard.to_owned(),
                request_id: new_request_id(),
                expected_revision: 0,
                fields: Map::new(),
                changed,
                replay: false,
            });
        patch.fields.extend(fields);
        patch.changed = changed;
        patch.replay = false;
    }

    /// Replayed patches from a previous run, queued ahead of new ones.
    pub fn restore(&mut self, patches: Vec<PendingPatch>) {
        for mut patch in patches {
            patch.replay = true;
            self.clock = self.clock.max(patch.changed);
            self.queued.entry(patch.shard.clone()).or_insert(patch);
        }
    }

    /// Take the next queued patch to send: one per shard not already in
    /// flight. A new patch gets the shard's current revision; a replay
    /// keeps its own (it must not overwrite a shard that moved on).
    pub fn take_next(&mut self) -> Option<PendingPatch> {
        let shard = self
            .queued
            .keys()
            .find(|shard| !self.in_flight.contains_key(*shard))?
            .clone();
        let mut patch = self.queued.remove(&shard)?;
        if !patch.replay {
            patch.expected_revision = self.revision(&shard);
        }
        self.in_flight.insert(shard, patch.clone());
        Some(patch)
    }

    /// Apply the agent's answer for the in-flight patch of `shard`.
    /// Returns what to log, if anything.
    pub fn answer(&mut self, shard: &str, outcome: SendOutcome) -> Option<String> {
        let patch = self.in_flight.remove(shard)?;
        match outcome {
            SendOutcome::Applied(revision) => {
                self.aborted.remove(shard);
                self.observe(shard, revision);
                None
            }
            SendOutcome::Aborted if patch.replay => Some(format!(
                "presentation: dropped a saved {shard} change; the agent's copy moved on"
            )),
            SendOutcome::Aborted => {
                // A live change: our revision was stale. Send the same
                // fields again (newer queued fields win) at the revision
                // the caller refreshes before the next send.
                self.requeue(patch);
                None
            }
            SendOutcome::Revoked => {
                self.queued.clear();
                self.in_flight.clear();
                self.aborted.clear();
                Some("presentation: this Mac's device was revoked; unsaved layout changes were discarded".into())
            }
            SendOutcome::Retry(reason) => {
                self.requeue_same(patch);
                Some(format!("presentation: {shard} not saved yet ({reason})"))
            }
        }
    }

    /// Put an unanswered patch back. With nothing newer queued it keeps its
    /// request ID, so a retry of a write that did land is answered from
    /// the agent's receipt instead of applied twice.
    fn requeue_same(&mut self, patch: PendingPatch) {
        match self.queued.remove(&patch.shard) {
            None => {
                self.queued.insert(patch.shard.clone(), patch);
            }
            Some(newer) => self.merge_under(patch, newer),
        }
    }

    /// Put a patch back with a new request ID.
    fn requeue(&mut self, mut patch: PendingPatch) {
        patch.request_id = new_request_id();
        match self.queued.remove(&patch.shard) {
            None => {
                self.queued.insert(patch.shard.clone(), patch);
            }
            Some(newer) => self.merge_under(patch, newer),
        }
    }

    fn merge_under(&mut self, older: PendingPatch, mut newer: PendingPatch) {
        let mut fields = older.fields;
        fields.extend(std::mem::take(&mut newer.fields));
        newer.fields = fields;
        newer.request_id = new_request_id();
        self.queued.insert(newer.shard.clone(), newer);
    }

    /// Every pending patch (in flight first), for the quit barrier.
    pub fn pending(&self) -> Vec<PendingPatch> {
        let mut patches: BTreeMap<String, PendingPatch> = self.in_flight.clone();
        for (shard, queued) in &self.queued {
            match patches.remove(shard) {
                // Two for one shard: keep both field sets under the newer.
                Some(flying) => {
                    let mut fields = flying.fields;
                    fields.extend(queued.fields.clone());
                    let mut merged = queued.clone();
                    merged.fields = fields;
                    merged.expected_revision = flying.expected_revision;
                    patches.insert(shard.clone(), merged);
                }
                None => {
                    let mut queued = queued.clone();
                    if !queued.replay {
                        queued.expected_revision = self.revision(shard);
                    }
                    patches.insert(shard.clone(), queued);
                }
            }
        }
        patches.into_values().collect()
    }
}

/// The outbox file's bytes for `patches`, at most `OUTBOX_CAP`, and the
/// shards that had to be dropped (each to be logged once). Workspace shards
/// first lose fields the agent can recompute, then whole workspace shards
/// go, least recently changed first. The global shard goes last.
pub fn encode(mut patches: Vec<PendingPatch>) -> (Vec<u8>, Vec<String>) {
    let bytes = |patches: &[PendingPatch]| {
        serde_json::to_vec(&OutboxFile {
            schema: OUTBOX_SCHEMA,
            patches: patches.to_vec(),
        })
        .expect("outbox encodes")
    };
    let mut encoded = bytes(&patches);
    if encoded.len() <= OUTBOX_CAP {
        return (encoded, vec![]);
    }
    for patch in &mut patches {
        if patch.shard != GLOBAL_SHARD {
            patch
                .fields
                .retain(|key, _| KEPT_WHEN_SHRINKING.contains(&key.as_str()));
        }
    }
    // Least recently changed first; the global shard after every other.
    patches.sort_by_key(|patch| (patch.shard == GLOBAL_SHARD, patch.changed));
    let mut dropped = vec![];
    encoded = bytes(&patches);
    while encoded.len() > OUTBOX_CAP && !patches.is_empty() {
        dropped.push(patches.remove(0).shard);
        encoded = bytes(&patches);
    }
    (encoded, dropped)
}

/// Write the outbox into `gpui_root` (0600, one fsync). Nothing pending
/// removes the file. Errors are returned for the caller to log; a failed
/// write must never block quit.
pub fn write(gpui_root: &Path, patches: Vec<PendingPatch>) -> Result<Vec<String>, String> {
    let path = gpui_root.join(OUTBOX_FILE);
    if patches.is_empty() {
        return remove(gpui_root);
    }
    // Leave a malformed outbox available for recovery at its original path.
    read(gpui_root)?;
    let (bytes, dropped) = encode(patches);
    let temporary = gpui_root.join(format!(".{OUTBOX_FILE}.{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, &path)
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!("write {}: {error}", path.display()));
    }
    Ok(dropped)
}

/// The previous run's outbox, if any. A file that does not decode remains
/// in place and the caller reports the parse failure.
pub fn read(gpui_root: &Path) -> Result<Vec<PendingPatch>, String> {
    let path = gpui_root.join(OUTBOX_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(error) => return Err(format!("read {}: {error}", path.display())),
    };
    match serde_json::from_slice::<OutboxFile>(&bytes) {
        Ok(file) if file.schema == OUTBOX_SCHEMA => Ok(file.patches),
        Ok(_) | Err(_) => Err(format!(
            "{} could not be read; left in place",
            path.display()
        )),
    }
}

/// Delete the outbox file (all replayed patches answered).
pub fn remove(gpui_root: &Path) -> Result<Vec<String>, String> {
    let path = gpui_root.join(OUTBOX_FILE);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(vec![]),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(error) => Err(format!("remove {}: {error}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn unreadable_outbox_is_left_in_place() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(super::OUTBOX_FILE);
        std::fs::write(&path, b"invalid fixture").unwrap();
        assert!(super::read(root.path()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"invalid fixture");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    use super::*;
    use serde_json::json;

    fn fields(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn coalesces_one_patch_per_shard_and_never_changes_one_in_flight() {
        let mut outbox = Outbox::new([("global".to_owned(), 4)]);
        outbox.stage("global", fields(json!({"sidebar_width": 200.0})));
        outbox.stage(
            "global",
            fields(json!({"sidebar_width": 250.0, "theme": "light"})),
        );
        let first = outbox.take_next().unwrap();
        assert_eq!(first.expected_revision, 4);
        assert_eq!(
            first.fields,
            fields(json!({"sidebar_width": 250.0, "theme": "light"}))
        );
        // A change while it flies queues behind it.
        outbox.stage("global", fields(json!({"sidebar_width": 300.0})));
        assert!(outbox.take_next().is_none(), "one in flight per shard");
        // The agent is down: the in-flight fields merge under the newer ones.
        outbox.answer("global", SendOutcome::Retry("down".into()));
        let retry = outbox.take_next().unwrap();
        assert_eq!(
            retry.fields,
            fields(json!({"sidebar_width": 300.0, "theme": "light"}))
        );
        assert_ne!(retry.request_id, first.request_id);
        outbox.answer("global", SendOutcome::Applied(5));
        assert!(outbox.is_empty());
        assert_eq!(outbox.revision("global"), 5);
    }

    #[test]
    fn an_unanswered_patch_retries_with_the_same_request_id() {
        let mut outbox = Outbox::default();
        outbox.stage("ws-a", fields(json!({"dock": {}})));
        let sent = outbox.take_next().unwrap();
        outbox.answer("ws-a", SendOutcome::Retry("timeout".into()));
        assert_eq!(outbox.take_next().unwrap().request_id, sent.request_id);
    }

    #[test]
    fn aborted_replays_are_dropped_and_live_changes_retried() {
        let mut outbox = Outbox::default();
        outbox.restore(vec![PendingPatch {
            shard: "global".into(),
            request_id: "saved".into(),
            expected_revision: 2,
            fields: fields(json!({"theme": "light"})),
            changed: 1,
            replay: true,
        }]);
        let replay = outbox.take_next().unwrap();
        assert_eq!(
            (replay.request_id.as_str(), replay.expected_revision),
            ("saved", 2)
        );
        assert!(outbox.answer("global", SendOutcome::Aborted).is_some());
        assert!(outbox.is_empty());
        outbox.observe("ws-a", 3);
        outbox.stage("ws-a", fields(json!({"dock": 1})));
        outbox.take_next().unwrap();
        outbox.answer("ws-a", SendOutcome::Aborted);
        outbox.observe("ws-a", 7);
        assert_eq!(outbox.take_next().unwrap().expected_revision, 7);
    }

    /// Review fix 4: after an abort the agent's revision is taken exactly,
    /// even below the known one; a second abort in a row backs off.
    #[test]
    fn a_repeated_abort_backs_off() {
        let mut outbox = Outbox::new([("ws-a".to_owned(), 5)]);
        outbox.stage("ws-a", fields(json!({"dock": 1})));
        outbox.take_next().unwrap();
        assert_eq!(
            outbox.escalate("ws-a", SendOutcome::Aborted),
            SendOutcome::Aborted
        );
        outbox.answer("ws-a", SendOutcome::Aborted);
        outbox.set_revision("ws-a", 2);
        let resent = outbox.take_next().unwrap();
        assert_eq!(resent.expected_revision, 2);
        assert!(matches!(
            outbox.escalate("ws-a", SendOutcome::Aborted),
            SendOutcome::Retry(_)
        ));
        outbox.answer("ws-a", SendOutcome::Retry("again".into()));
        assert_eq!(outbox.take_next().unwrap().request_id, resent.request_id);
        outbox.answer("ws-a", SendOutcome::Applied(3));
        // Applied clears it: the next abort is resent at once again.
        outbox.stage("ws-a", fields(json!({"dock": 2})));
        outbox.take_next().unwrap();
        assert_eq!(
            outbox.escalate("ws-a", SendOutcome::Aborted),
            SendOutcome::Aborted
        );
    }

    #[test]
    fn revocation_discards_everything() {
        let mut outbox = Outbox::default();
        outbox.stage("global", fields(json!({"theme": "dark"})));
        outbox.stage("ws-a", fields(json!({"dock": 1})));
        outbox.take_next().unwrap();
        assert!(outbox.answer("global", SendOutcome::Revoked).is_some());
        assert!(outbox.is_empty());
    }

    /// presentation_outbox (plan slice 2): over 64 KB, workspace shards
    /// lose recomputable fields, then the least recently changed go first;
    /// the global shard stays.
    #[test]
    fn over_the_cap_drops_least_recently_changed_workspace_shards() {
        let big = "x".repeat(20 * 1024);
        let mut outbox = Outbox::default();
        outbox.stage("global", fields(json!({"theme": "light"})));
        for shard in ["ws-old", "ws-mid", "ws-new", "ws-newest"] {
            outbox.stage(
                shard,
                fields(json!({"dock": big, "regions": {}, "extra_recomputable": big})),
            );
        }
        let (bytes, dropped) = encode(outbox.pending());
        assert!(bytes.len() <= OUTBOX_CAP, "{}", bytes.len());
        assert_eq!(dropped, ["ws-old"]);
        let file: OutboxFile = serde_json::from_slice(&bytes).unwrap();
        let kept: Vec<_> = file
            .patches
            .iter()
            .map(|patch| patch.shard.as_str())
            .collect();
        assert!(kept.contains(&"global"));
        assert!(file
            .patches
            .iter()
            .all(|patch| !patch.fields.contains_key("extra_recomputable")));
    }

    #[test]
    fn write_read_and_remove_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mut outbox = Outbox::new([("global".to_owned(), 9)]);
        outbox.stage("global", fields(json!({"theme": "light"})));
        write(dir.path(), outbox.pending()).unwrap();
        let path = dir.path().join(OUTBOX_FILE);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let read_back = read(dir.path()).unwrap();
        assert_eq!(read_back.len(), 1);
        assert_eq!(read_back[0].expected_revision, 9);
        remove(dir.path()).unwrap();
        assert!(!path.exists());
        assert!(read(dir.path()).unwrap().is_empty());
        // An unwritable root reports and never panics.
        assert!(write(&dir.path().join("missing"), outbox.pending()).is_err());
    }
}
