use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
    time::SystemTime,
};

use gitterm_core::state_lock::StateLock;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agentd::{
    stage4::{
        floor::Stage4Floor,
        host::DesktopSource,
        receipt::{self, HandoffReceipt, ReceiptState, SourceRecord},
    },
    state_handoff::{self, HandoffError, Result},
};

const R: &[&str] = &[
    "pr-watch.json",
    "pr-actions.json",
    "pr-deliveries.json",
    "merge-plans",
    "github-accounts.json",
];
const F: &[&str] = &["chat-meta", "worker-pr-scans", "stage6-recovery"];
const L: &[&str] = &["plan-limits.json"];
const GROUP: &str = "rfl";
const MEMBERS: [(&str, &[&str]); 3] = [("r", R), ("f", F), ("l", L)];

pub(super) fn check_update_stores(root: &Path) -> anyhow::Result<()> {
    use anyhow::Context as _;

    for name in MEMBERS.into_iter().flat_map(|(_, files)| files) {
        let path = root.join(name);
        if *name == "pr-deliveries.json" {
            state_handoff::read_optional::<Vec<Value>>(&path)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
        } else if name.ends_with(".json") {
            state_handoff::read_optional::<serde_json::Map<String, Value>>(&path)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
        } else if path.try_exists()? {
            std::fs::read_dir(&path)
                .with_context(|| format!("open moved store {}", path.display()))?;
        }
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
struct Stamp {
    identity: (u64, u64),
    modified: SystemTime,
    size: u64,
}

impl Stamp {
    fn read(metadata: &fs::Metadata) -> io::Result<Self> {
        Ok(Self {
            identity: (metadata.dev(), metadata.ino()),
            modified: metadata.modified()?,
            size: metadata.len(),
        })
    }
}

struct Input {
    source: PathBuf,
    stamp: Stamp,
}

#[derive(Default)]
struct Inventory {
    files: BTreeMap<PathBuf, Input>,
    dirs: BTreeSet<PathBuf>,
}

pub(in crate::agentd) fn stage_directory(
    lock: &StateLock,
    name: &str,
    id: &str,
) -> Result<PathBuf> {
    uuid::Uuid::parse_str(id).map_err(|_| bad("Invalid Stage 6 receipt ID"))?;
    Ok(lock
        .root()
        .join("stage6-staging")
        .join(format!("{name}-{id}")))
}

pub(in crate::agentd) fn bad(message: impl Into<String>) -> HandoffError {
    HandoffError::Invalid(message.into())
}

pub(in crate::agentd) fn new_receipt(name: &str, source: &DesktopSource) -> HandoffReceipt {
    HandoffReceipt {
        handoff: name.into(),
        id: uuid::Uuid::new_v4().to_string(),
        source: source.root.clone(),
        source_identity: source.identity,
        files: Vec::new(),
        state: ReceiptState::Staged,
        catalog_receipt: None,
        notes: Vec::new(),
        extra: Default::default(),
    }
}

pub(in crate::agentd) fn check_source(
    saved: &HandoffReceipt,
    source: &DesktopSource,
) -> Result<()> {
    if !source.is_recorded_in(saved) {
        return Err(bad(format!(
            "Handoff {} belongs to {}",
            saved.handoff,
            saved.source.display()
        )));
    }
    Ok(())
}

pub(in crate::agentd) fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(state_handoff::context(path, "inspect Stage 6 path", error)),
    }
}

pub(in crate::agentd) fn private_dir(path: &Path) -> Result<()> {
    match metadata(path)? {
        Some(meta) if meta.is_dir() => Ok(()),
        Some(_) => Err(bad(format!(
            "Expected a plain directory at {}",
            path.display()
        ))),
        None => fs::DirBuilder::new()
            .mode(0o700)
            .create(path)
            .map_err(|error| state_handoff::context(path, "create Stage 6 directory", error)),
    }
}

pub(in crate::agentd) fn sync_dir(path: &Path) -> Result<()> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|error| state_handoff::context(path, "sync Stage 6 directory", error))
}

pub(in crate::agentd) fn rename(from: &Path, to: &Path) -> Result<()> {
    if metadata(to)?.is_some() {
        return Err(bad(format!(
            "Stage 6 destination already exists: {}",
            to.display()
        )));
    }
    fs::rename(from, to).map_err(|error| {
        state_handoff::context(
            from,
            &format!("move Stage 6 path to {}", to.display()),
            error,
        )
    })?;
    sync_dir(from.parent().expect("Stage 6 source parent"))?;
    sync_dir(to.parent().expect("Stage 6 destination parent"))?;
    #[cfg(test)]
    super::test_write::published(to)?;
    Ok(())
}

pub(in crate::agentd) fn write_stage(
    path: &Path,
    bytes: &[u8],
    modified: SystemTime,
) -> Result<()> {
    write_staged_file(path, bytes, modified)?;
    sync_dir(path.parent().expect("Stage 6 file parent"))
}

fn write_staged_file(path: &Path, bytes: &[u8], modified: SystemTime) -> Result<()> {
    let parent = path.parent().expect("Stage 6 file parent");
    let scratch = parent.join(format!(".stage6-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&scratch)?;
        file.write_all(bytes)?;
        file.set_times(fs::FileTimes::new().set_modified(modified))?;
        file.sync_all()?;
        fs::rename(&scratch, path)
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&scratch);
        return Err(state_handoff::context(path, "copy Stage 6 file", error));
    }
    #[cfg(test)]
    super::test_write::published(path)?;
    Ok(())
}

fn inspect_tree(inventory: &mut Inventory, path: &Path, target: &Path) -> Result<()> {
    let Some(meta) = metadata(path)? else {
        return Ok(());
    };
    if meta.is_dir() {
        inventory.dirs.insert(target.to_owned());
        for entry in fs::read_dir(path)
            .map_err(|error| state_handoff::context(path, "list Stage 6 source", error))?
        {
            let entry =
                entry.map_err(|error| state_handoff::context(path, "list Stage 6 entry", error))?;
            inspect_tree(inventory, &entry.path(), &target.join(entry.file_name()))?;
        }
    } else if meta.is_file() && meta.nlink() == 1 {
        let stamp = Stamp::read(&meta)
            .map_err(|error| state_handoff::context(path, "fingerprint Stage 6 input", error))?;
        inventory.files.insert(
            target.to_owned(),
            Input {
                source: path.to_owned(),
                stamp,
            },
        );
    } else {
        return Err(bad(format!(
            "Refuse linked or special Stage 6 input {}",
            path.display()
        )));
    }
    Ok(())
}

fn inventory(root: &Path, member: &str, names: &[&str]) -> Result<Inventory> {
    let mut inventory = Inventory::default();
    if metadata(root)?.is_none() {
        return Ok(inventory);
    }
    for name in names.iter().filter(|name| **name != "stage6-recovery") {
        inspect_tree(&mut inventory, &root.join(name), Path::new(name))?;
    }
    if member == "f" {
        for entry in fs::read_dir(root)
            .map_err(|error| state_handoff::context(root, "list fact backups", error))?
        {
            let entry =
                entry.map_err(|error| state_handoff::context(root, "list fact backup", error))?;
            let name = entry.file_name();
            if name.to_str().is_some_and(|name| {
                name.starts_with("chat-meta.bak-issue-keys-")
                    || name.starts_with(".chat-meta.issue-keys-incomplete-")
            }) {
                inventory.dirs.insert("stage6-recovery".into());
                inspect_tree(
                    &mut inventory,
                    &entry.path(),
                    &Path::new("stage6-recovery").join(name),
                )?;
            }
        }
    }
    Ok(inventory)
}

fn validate_relative(path: &Path, names: &[&str]) -> bool {
    let mut parts = path.components();
    matches!(parts.next(), Some(Component::Normal(name)) if names.iter().any(|allowed| name == *allowed))
        && parts.all(|part| matches!(part, Component::Normal(_)))
}

#[derive(Default, Deserialize, Serialize)]
struct Manifest {
    stamps: BTreeMap<PathBuf, Stamp>,
    dirs: BTreeSet<PathBuf>,
}

impl Manifest {
    fn load(saved: &HandoffReceipt, names: &[&str]) -> Result<Self> {
        let manifest: Self = serde_json::from_value(
            saved
                .extra
                .get("manifest")
                .cloned()
                .ok_or_else(|| bad("Stage 6 receipt is missing its file manifest"))?,
        )
        .map_err(|error| bad(format!("Decode Stage 6 manifest: {error}")))?;
        if !manifest
            .stamps
            .keys()
            .chain(manifest.dirs.iter())
            .all(|path| validate_relative(path, names))
        {
            return Err(bad("Stage 6 receipt contains an unexpected destination"));
        }
        Ok(manifest)
    }
}

fn digest(absolute: &Path, stamp: &Stamp) -> Result<(Vec<u8>, SourceRecord)> {
    let Some((bytes, fingerprint)) = state_handoff::read_source_file(absolute)? else {
        return Err(bad(format!(
            "{} changed during Stage 6 copy; retry",
            absolute.display()
        )));
    };
    if stamp.size != fingerprint.size
        || stamp.modified != fingerprint.modified
        || metadata(absolute)?
            .and_then(|meta| Stamp::read(&meta).ok())
            .as_ref()
            != Some(stamp)
    {
        return Err(bad(format!(
            "{} changed during Stage 6 copy; retry",
            absolute.display()
        )));
    }
    Ok((
        bytes,
        SourceRecord {
            path: absolute.to_owned(),
            size: fingerprint.size,
            modified: fingerprint.modified,
            sha256: Some(fingerprint.sha256),
        },
    ))
}

fn corrupt(target: &Path, bytes: &[u8]) -> bool {
    if target.extension().is_none_or(|ext| ext != "json") {
        return false;
    }
    if target.starts_with("chat-meta") {
        serde_json::from_slice::<gitterm_core::chat_facts::ChatFacts>(bytes).is_err()
    } else if target.starts_with("merge-plans") {
        serde_json::from_slice::<gitterm_core::merge_plan::MergePlan>(bytes).is_err()
    } else {
        false
    }
}

fn materialize(
    staged: &Path,
    saved: &mut HandoffReceipt,
    prior: Manifest,
    current: Inventory,
    final_read: bool,
) -> Result<usize> {
    let mut recopy = 0;
    let mut records: BTreeMap<_, _> = std::mem::take(&mut saved.files)
        .into_iter()
        .map(|record| (record.path.clone(), record))
        .collect();
    let mut notes: BTreeSet<_> = std::mem::take(&mut saved.notes).into_iter().collect();
    let mut dirty_dirs = BTreeSet::new();
    let accounts = Path::new("github-accounts.json");
    if final_read && prior.stamps.contains_key(accounts) != current.files.contains_key(accounts) {
        return Err(bad("github-accounts.json changed during the move; retry"));
    }
    for relative in prior
        .stamps
        .keys()
        .filter(|relative| !current.files.contains_key(*relative))
    {
        let path = staged.join(relative);
        fs::remove_file(&path)
            .map_err(|error| state_handoff::context(&path, "remove stale Stage 6 copy", error))?;
        dirty_dirs.insert(relative.parent().expect("Stage 6 file parent"));
    }
    for relative in prior
        .dirs
        .iter()
        .rev()
        .filter(|path| !current.dirs.contains(*path))
    {
        let path = staged.join(relative);
        fs::remove_dir(&path).map_err(|error| {
            state_handoff::context(&path, "remove stale Stage 6 directory", error)
        })?;
        dirty_dirs.insert(relative.parent().expect("Stage 6 directory parent"));
    }
    for relative in &current.dirs {
        private_dir(&staged.join(relative))?;
        if !prior.dirs.contains(relative) {
            dirty_dirs.insert(relative.as_path());
            dirty_dirs.insert(relative.parent().expect("Stage 6 directory parent"));
        }
    }
    for (relative, input) in &current.files {
        let unchanged = prior.stamps.get(relative) == Some(&input.stamp);
        let previous = records.remove(&input.source);
        if unchanged && relative != accounts {
            saved.files.push(
                previous.ok_or_else(|| bad("Stage 6 manifest is missing its source digest"))?,
            );
            continue;
        }
        let (bytes, record) = digest(&input.source, &input.stamp)?;
        if final_read
            && relative == accounts
            && previous.as_ref().map(|record| &record.sha256) != Some(&record.sha256)
        {
            return Err(bad("github-accounts.json changed during the move; retry"));
        }
        let note = format!(
            "Unreadable content kept byte-for-byte: {}",
            input.source.display()
        );
        notes.remove(&note);
        if corrupt(relative, &bytes) {
            notes.insert(note);
        }
        if !unchanged {
            write_staged_file(&staged.join(relative), &bytes, record.modified)?;
            dirty_dirs.insert(relative.parent().expect("Stage 6 file parent"));
            recopy += 1;
        }
        saved.files.push(record);
    }
    // The files are already synced. Flush each surviving changed directory
    // once, children first. Both callers sync the staging root before saving
    // the receipt, which also flushes changes made directly in that root.
    for relative in dirty_dirs
        .into_iter()
        .rev()
        .filter(|dir| current.dirs.contains(*dir))
    {
        sync_dir(&staged.join(relative))?;
    }
    saved.notes = notes.into_iter().collect();
    let manifest = Manifest {
        dirs: current.dirs,
        stamps: current
            .files
            .into_iter()
            .map(|(path, input)| (path, input.stamp))
            .collect(),
    };
    saved.extra.insert(
        "manifest".into(),
        serde_json::to_value(manifest)
            .map_err(|error| bad(format!("Encode Stage 6 manifest: {error}")))?,
    );
    Ok(recopy)
}

pub(in crate::agentd) struct Pending {
    members: Vec<HandoffReceipt>,
}

impl Pending {
    pub(in crate::agentd) fn precopy(lock: &StateLock, source: &DesktopSource) -> Result<Self> {
        state_handoff::separate(lock.root(), &source.root)?;
        state_handoff::verify_source_identity(&source.root, source.identity, "the Stage 6 move")?;
        private_dir(&lock.root().join("stage6-staging"))?;
        let mut members = Vec::new();
        for (name, targets) in MEMBERS {
            let previous = receipt::load(lock, name)?;
            if let Some(previous) = &previous {
                check_source(previous, source)?;
                if previous.state != ReceiptState::Staged {
                    return Err(bad("Stage 6 member has no staged receipt"));
                }
                Manifest::load(previous, targets)?;
                let staging = stage_directory(lock, name, &previous.id)?;
                private_dir(&staging)?;
                for target in targets {
                    let installed = lock.root().join(target);
                    if metadata(&installed)?.is_some() {
                        rename(&installed, &staging.join(target))?;
                    }
                }
            } else {
                for target in targets {
                    let installed = lock.root().join(target);
                    if metadata(&installed)?.is_some() {
                        return Err(bad(format!("Existing Stage 6 destination {}; resolve the conflict before moving data", installed.display())));
                    }
                }
            }
            let mut staged = new_receipt(name, source);
            let location = stage_directory(lock, name, &staged.id)?;
            private_dir(&location)?;
            materialize(
                &location,
                &mut staged,
                Manifest::default(),
                inventory(&source.root, name, targets)?,
                false,
            )?;
            sync_dir(&location)?;
            sync_dir(location.parent().expect("Stage 6 staging parent"))?;
            // The receipt write can be uncertain. Preserve its staging for retry.
            receipt::save(lock, &staged)?;
            if let Some(previous) = previous {
                let path = stage_directory(lock, name, &previous.id)?;
                if let Err(error) = fs::remove_dir_all(&path) {
                    eprintln!(
                        "[stage6] remove superseded staging {}: {error}",
                        path.display()
                    );
                }
            }
            members.push(staged);
        }
        Ok(Self { members })
    }

    pub(in crate::agentd) fn activate(
        mut self,
        lock: &StateLock,
        source: &DesktopSource,
        floor: &Stage4Floor,
    ) -> Result<HandoffReceipt> {
        state_handoff::verify_source_identity(
            &source.root,
            source.identity,
            "the final Stage 6 read",
        )?;
        let mut group = new_receipt(GROUP, source);
        let mut member_digests = serde_json::Map::new();
        for (member, (name, targets)) in self.members.iter_mut().zip(MEMBERS) {
            let staging = stage_directory(lock, name, &member.id)?;
            let prior = Manifest::load(member, targets)?;
            materialize(
                &staging,
                member,
                prior,
                inventory(&source.root, name, targets)?,
                true,
            )?;
            sync_dir(&staging)?;
            receipt::save(lock, member)?;
            let bytes = serde_json::to_vec(member)
                .map_err(|error| bad(format!("Encode Stage 6 receipt: {error}")))?;
            member_digests.insert(
                name.into(),
                serde_json::json!({"id": member.id, "sha256": state_handoff::sha256_hex(&bytes)}),
            );
        }
        group
            .extra
            .insert("members".into(), Value::Object(member_digests));
        for (member, (name, targets)) in self.members.iter().zip(MEMBERS) {
            let stage = stage_directory(lock, name, &member.id)?;
            for target in targets {
                let input = stage.join(target);
                if metadata(&input)?.is_some() {
                    rename(&input, &lock.root().join(target))?;
                }
            }
        }
        floor.raise_all(lock, &["r", "f", "l"])?;
        group.state = ReceiptState::Active;
        receipt::save(lock, &group)?;
        Ok(group)
    }
}

pub(in crate::agentd) fn active(
    root: &Path,
    name: &str,
    source: &DesktopSource,
) -> Result<Option<HandoffReceipt>> {
    let value: Option<HandoffReceipt> =
        state_handoff::read_optional(&receipt::receipt_path(root, name))?;
    if let Some(value) = &value {
        check_source(value, source)?;
        if value.handoff != name || value.state == ReceiptState::Pending {
            return Err(bad(format!("Unexpected Stage 6 receipt for {name}")));
        }
        uuid::Uuid::parse_str(&value.id).map_err(|_| bad("Invalid Stage 6 receipt ID"))?;
        if name == GROUP && value.state == ReceiptState::Active {
            let members = value
                .extra
                .get("members")
                .and_then(Value::as_object)
                .ok_or_else(|| bad("Active PR and chat data receipt is missing its members"))?;
            for (member, _) in MEMBERS {
                let path = receipt::receipt_path(root, member);
                let (_, fingerprint) = state_handoff::read_source_file(&path)?
                    .ok_or_else(|| bad(format!("Missing Stage 6 receipt {}", path.display())))?;
                if members.get(member).and_then(|row| row["sha256"].as_str())
                    != Some(&fingerprint.sha256)
                {
                    return Err(bad(format!(
                        "Stage 6 receipt {} does not match the active group",
                        path.display()
                    )));
                }
            }
        }
    }
    Ok(value.filter(|value| value.state == ReceiptState::Active))
}

pub(super) fn report_divergence(root: &Path, members: &[&str]) -> Result<()> {
    let mut changed = 0;
    for member in members {
        let path = receipt::receipt_path(root, member);
        if let Some(saved) = state_handoff::read_optional::<HandoffReceipt>(&path)? {
            for entry in saved.files {
                let unchanged = metadata(&entry.path).ok().flatten().is_some_and(|meta| {
                    meta.is_file()
                        && meta.len() == entry.size
                        && meta.modified().ok() == Some(entry.modified)
                });
                changed += usize::from(!unchanged);
            }
        }
    }
    if changed != 0 {
        eprintln!("[stage6] {changed} historical files changed or became unreadable after transfer; the agent keeps its own copies");
    }
    Ok(())
}

pub(in crate::agentd) fn archive(lock: &StateLock, mut group: HandoffReceipt) -> Result<()> {
    if group.extra.get("archived") == Some(&Value::Bool(true)) {
        return Ok(());
    }
    let source = &group.source;
    state_handoff::verify_source_identity(
        source,
        state_handoff::resume_identity(source, group.source_identity),
        "the Stage 6 archive",
    )?;
    if group.source_identity.is_none() {
        return Ok(());
    }
    let namespace = source.join("stage6-archive");
    private_dir(&namespace)?;
    let archive = namespace.join(&group.id);
    private_dir(&archive)?;
    for name in R {
        let from = source.join(name);
        let to = archive.join(name);
        if metadata(&from)?.is_some() {
            rename(&from, &to)?;
        }
    }
    sync_dir(&archive)?;
    sync_dir(&namespace)?;
    sync_dir(source)?;
    group.extra.insert("archived".into(), Value::Bool(true));
    receipt::save(lock, &group)
}
