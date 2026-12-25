//! One durable shard per canonical checkout. The writer orders the snapshot,
//! subscription and compare-and-set patch for that checkout.
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use gitterm_core::review::viewed::ViewedMarks;
use gitterm_core::state_lock::StateLock;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tonic::Status;

use super::rpc::handoff_status;
use super::{writer::StoreWriter, STORE_LOCK};
use crate::agentd::protocol::v6 as pb;
use crate::agentd::state_handoff::{self, HandoffError, Result};
use crate::agentd::workspace_catalog::{admission, Snapshot};

pub(super) const STORE: &str = "review-marks";
const WATCH_DEPTH: usize = 256;
const RECEIPT_LIMIT: usize = 256;

type Updates = broadcast::Sender<Arc<pb::ReviewMarksSnapshot>>;

#[derive(Deserialize, Serialize)]
struct SavedReceipt {
    principal: String,
    request_id: String,
    revision: u64,
}

#[derive(Default, Deserialize, Serialize)]
struct Shard {
    #[serde(default)]
    revision: u64,
    marks: BTreeMap<String, String>,
    #[serde(default)]
    receipts: VecDeque<SavedReceipt>,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

impl Shard {
    fn snapshot(&self, checkout: &str) -> pb::ReviewMarksSnapshot {
        pb::ReviewMarksSnapshot {
            checkout: checkout.into(),
            revision: self.revision,
            marks: self
                .marks
                .iter()
                .map(|(file, id)| pb::ReviewMark {
                    file: file.clone(),
                    content_id: id.clone(),
                })
                .collect(),
        }
    }
}

fn shard_path(root: &Path, checkout: &str) -> PathBuf {
    let key = state_handoff::sha256_hex(checkout.as_bytes());
    root.join(format!("{key}.json"))
}

fn foreign_roots(catalog: &Snapshot) -> impl Iterator<Item = &Path> {
    // Stage 3 moves remote workspace rows out of workspaces into these
    // references. Legacy SSH rows still have their original remote_dir.
    let remote = catalog
        .document
        .get("legacy_host_views")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| row["root"].as_str());
    let ssh = catalog
        .document
        .get("workspaces")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| row["remote_session"]["remote_dir"].as_str());
    remote
        .chain(ssh)
        .map(Path::new)
        .filter(|root| root.is_absolute())
}

fn foreign_checkout(catalog: &Snapshot, path: &str, checkout: &str) -> bool {
    foreign_roots(catalog).any(|root| {
        Path::new(path).starts_with(root)
            || root
                .canonicalize()
                .is_ok_and(|canonical| Path::new(checkout).starts_with(canonical))
    })
}

pub(super) fn stage(lock: &StateLock, catalog: &Snapshot, marks: ViewedMarks) -> Result<()> {
    let mut matched = BTreeMap::<String, Vec<_>>::new();
    let mut recovery = ViewedMarks::default();
    for (path, files) in marks.checkouts {
        let admitted = admission::resolve_checkout(catalog, &catalog.catalog_id, &path)
            .ok()
            .filter(|(_, checkout)| !foreign_checkout(catalog, &path, checkout));
        if let Some((_, checkout)) = admitted {
            matched.entry(checkout).or_default().push((path, files));
        } else {
            recovery.checkouts.insert(path, files);
        }
    }
    for (checkout, mut candidates) in matched {
        candidates.sort_by_key(|(path, _)| path != &checkout);
        let mut shard = Shard::default();
        for (source, files) in candidates {
            // If aliases disagree, keep the canonical row and preserve the
            // other values in recovery rather than dropping a content ID.
            if files
                .iter()
                .any(|(file, id)| shard.marks.get(file).is_some_and(|saved| saved != id))
            {
                recovery.checkouts.insert(source, files);
            } else {
                shard.marks.extend(files);
            }
        }
        state_handoff::persist(lock, &shard_path(lock.root(), &checkout), &shard)?;
    }
    if !recovery.checkouts.is_empty() {
        state_handoff::persist(lock, &lock.root().join("recovery.json"), &recovery)?;
    }
    Ok(())
}

pub(super) struct ReviewMarks {
    lock: StateLock,
    pub jobs: StoreWriter,
    watchers: Mutex<HashMap<String, Weak<Updates>>>,
}

#[allow(clippy::result_large_err)]
impl ReviewMarks {
    pub fn open(root: &Path) -> Result<Arc<Self>> {
        let lock = StateLock::acquire_named_in_existing_root(root, STORE_LOCK)
            .map_err(|error| HandoffError::Io(error.to_string()))?;
        Ok(Arc::new(Self {
            lock,
            jobs: StoreWriter::spawn("review-marks")
                .map_err(|error| HandoffError::Io(format!("start review marks writer: {error}")))?,
            watchers: Mutex::default(),
        }))
    }

    fn load(&self, checkout: &str) -> Result<Shard> {
        state_handoff::read_optional(&shard_path(self.lock.root(), checkout))
            .map(Option::unwrap_or_default)
    }

    pub fn get(&self, checkout: &str) -> Result<pb::ReviewMarksSnapshot> {
        self.load(checkout).map(|shard| shard.snapshot(checkout))
    }

    pub fn watch(&self, checkout: &str) -> Result<MarksWatch> {
        let initial = self.get(checkout)?;
        let mut watchers = self.watchers.lock().expect("marks watchers poisoned");
        watchers.retain(|_, sender| sender.strong_count() > 0);
        let entry = watchers.entry(checkout.into()).or_default();
        let sender = entry.upgrade().unwrap_or_else(|| {
            let sender = Arc::new(broadcast::Sender::new(WATCH_DEPTH));
            *entry = Arc::downgrade(&sender);
            sender
        });
        Ok(MarksWatch {
            initial,
            updates: sender.subscribe(),
            _sender: sender,
        })
    }

    pub fn patch(
        &self,
        checkout: &str,
        principal: &str,
        request_id: String,
        changes: Vec<pb::ReviewMarkChange>,
    ) -> std::result::Result<pb::ReviewMarksReceipt, Status> {
        if request_id.is_empty() || request_id.len() > 128 {
            return Err(Status::invalid_argument("invalid review marks request ID"));
        }
        let mut shard = self.load(checkout).map_err(handoff_status)?;
        if let Some(saved) = shard
            .receipts
            .iter()
            .find(|saved| saved.principal == principal && saved.request_id == request_id)
        {
            return Ok(patch_receipt(request_id, checkout, saved.revision));
        }

        use pb::review_mark_change::Next;
        let mut files = BTreeSet::new();
        let mut changed = false;
        for edit in changes {
            if !files.insert(edit.file.clone()) {
                return Err(Status::invalid_argument("duplicate review file"));
            }
            let next = match edit.next {
                Some(Next::NextId(id)) if !id.is_empty() => Some(id),
                Some(Next::Clear(true)) => None,
                _ => return Err(Status::invalid_argument("invalid review mark change")),
            };
            check_file(Path::new(checkout), &edit.file)?;
            let previous = shard.marks.get(&edit.file);
            if previous.map_or("", String::as_str) != edit.previous_id {
                return Err(Status::aborted(
                    "a viewed mark changed; reload this checkout",
                ));
            }
            if previous != next.as_ref() {
                changed = true;
                if let Some(id) = next {
                    shard.marks.insert(edit.file, id);
                } else {
                    shard.marks.remove(&edit.file);
                }
            }
        }
        if changed {
            shard.revision = shard
                .revision
                .checked_add(1)
                .ok_or_else(|| Status::resource_exhausted("review marks revision exhausted"))?;
        }
        let revision = shard.revision;
        // Match the bounded recent receipts in the other Stage 4 stores.
        if shard.receipts.len() == RECEIPT_LIMIT {
            shard.receipts.pop_front();
        }
        shard.receipts.push_back(SavedReceipt {
            principal: principal.into(),
            request_id: request_id.clone(),
            revision,
        });
        state_handoff::persist(&self.lock, &shard_path(self.lock.root(), checkout), &shard)
            .map_err(handoff_status)?;
        if changed {
            let watchers = self.watchers.lock().expect("marks watchers poisoned");
            if let Some(sender) = watchers.get(checkout).and_then(Weak::upgrade) {
                let _ = sender.send(Arc::new(shard.snapshot(checkout)));
            }
        }
        Ok(patch_receipt(request_id, checkout, revision))
    }
}

pub(super) struct MarksWatch {
    pub initial: pb::ReviewMarksSnapshot,
    pub updates: broadcast::Receiver<Arc<pb::ReviewMarksSnapshot>>,
    _sender: Arc<Updates>,
}

fn patch_receipt(request_id: String, checkout: &str, revision: u64) -> pb::ReviewMarksReceipt {
    pb::ReviewMarksReceipt {
        request_id,
        snapshot: Some(pb::ReviewMarksSnapshot {
            checkout: checkout.into(),
            revision,
            marks: Vec::new(),
        }),
    }
}

#[allow(clippy::result_large_err)]
pub(super) fn resolve(
    catalog: &Snapshot,
    catalog_id: &str,
    checkout: &str,
    shared: bool,
) -> std::result::Result<String, Status> {
    let denied = || Status::permission_denied("checkout is outside this host's catalog grants");
    if shared || !catalog_id.is_empty() {
        return admission::resolve_checkout(catalog, catalog_id, checkout)
            .map_err(|_| denied())
            .and_then(|(_, cwd)| {
                if foreign_checkout(catalog, checkout, &cwd) {
                    Err(denied())
                } else {
                    Ok(cwd)
                }
            });
    }
    // Local review also opens owner-selected Git worktrees outside catalog
    // roots (for example a task worktree). Shared callers still need a grant.
    gitterm_core::remote::phone::agent_host::canonical_dir(checkout, "checkout")?
        .into_os_string()
        .into_string()
        .map_err(|_| Status::invalid_argument("checkout is not UTF-8"))
}

#[allow(clippy::result_large_err)]
fn check_file(checkout: &Path, file: &str) -> std::result::Result<(), Status> {
    let path = Path::new(file);
    if file.is_empty()
        || file.contains('\0')
        || file.split('/').any(|part| matches!(part, "" | "." | ".."))
        || !path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(Status::invalid_argument(
            "review file must be a relative checkout path",
        ));
    }
    let denied = || Status::permission_denied("review file escapes its checkout");
    // A deleted file (or directory) is a valid review target. Check its
    // nearest existing ancestor, including a dangling symlink.
    let full = checkout.join(path);
    for candidate in full.ancestors().take_while(|path| *path != checkout) {
        match candidate.symlink_metadata() {
            Ok(_) => {
                let canonical = candidate.canonicalize().map_err(|_| denied())?;
                return if canonical.starts_with(checkout) {
                    Ok(())
                } else {
                    Err(denied())
                };
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return Err(denied()),
        }
    }
    Ok(())
}
