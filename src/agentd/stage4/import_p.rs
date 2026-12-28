//! Handoff P (plan §2.1 "Layout", "Selection and views"): the GPUI root's
//! layouts, rename aliases and remote workspace views, plus D's desktop
//! presentation part and the frozen catalog selection fields, become the
//! claimable presentation seed. Nothing launches.
//!
//! - A layout file maps to a workspace by its key, then by the rename
//!   aliases, then by a unique match (every saved terminal inside exactly
//!   one local workspace). Local workspaces match the local catalog; remote
//!   ones match the device-view key `{host, workspace_uid}`.
//! - Saved terminals already in the catalog are dropped. A local
//!   workspace's other terminals become catalog tabs through the Stage 3
//!   writer (one `ImportLegacyTabs` intent per workspace with the handoff
//!   ID). A remote workspace's become a host tab import file for its owner.
//! - Unmatched or ambiguous files are kept whole in `recovery/`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use gitterm_core::remote::config::WorkspaceLocationConfig;
use gitterm_core::state_lock::StateLock;
use serde_json::{json, Map, Value};

use super::presentation::{self, Seed, GLOBAL_SHARD};
use super::receipt::SourceRecord;
use crate::agentd::state_handoff::{self, HandoffError, Result, SourceFile};

pub const HANDOFF: &str = gitterm_core::stage4::HANDOFF_PRESENTATION;
pub const STORE_DIR: &str = "stage4-p";
pub const SEED_DIR: &str = "presentation-seed";
pub const HOST_TAB_IMPORTS: &str = "host-tab-imports";
pub const RECOVERY_DIR: &str = "recovery";
/// Local catalog tab additions, applied before the store activates.
pub const CATALOG_TABS: &str = "catalog-tabs.json";

const IDENTITIES: &str = "workspace-identities.json";
const VIEWS: &str = "remote-workspace-views.json";
const LIVE_SOURCE: &str = "live-source.json";
const LIVE_ACTIVATION: &str = "live-activation.json";
const LAYOUT_VERSION: u64 = 1;
/// Region fields Live takes from the desktop settings, not the layout.
const LIVE_GLOBAL_REGIONS: [&str; 4] = ["fonts", "chat_font_size", "chat_width", "sidebar_width"];

/// One workspace's tab additions (`ImportLegacyTabs` fields).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LocalTabs {
    pub workspace_uid: String,
    pub tabs: Vec<Value>,
    pub bottom_terminals: Vec<Value>,
}

/// What the catalog did with P's tab additions at finish.
#[derive(Debug, Default)]
pub struct AppliedTabs {
    pub catalog_receipt: Option<String>,
    /// Workspaces the catalog refused (removed since staging, or a tab it
    /// no longer accepts), with the reason. They go to recovery.
    pub rejected: Vec<(LocalTabs, String)>,
}

/// Keep refused tab additions in `<seed>/recovery/catalog-tabs-<uid>.json`.
pub fn write_rejected(seed: &Path, rejected: &[(LocalTabs, String)]) -> Result<()> {
    if rejected.is_empty() {
        return Ok(());
    }
    let recovery = seed.join(RECOVERY_DIR);
    match std::fs::create_dir(&recovery) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(state_handoff::context(&recovery, "create", error)),
    }
    let lock = StateLock::acquire_named_in_existing_root(&recovery, super::STORE_LOCK)
        .map_err(|error| HandoffError::Io(error.to_string()))?;
    for (tabs, reason) in rejected {
        let bytes = serde_json::to_vec_pretty(&json!({
            "workspace_uid": tabs.workspace_uid,
            "reason": reason,
            "tabs": tabs.tabs,
            "bottom_terminals": tabs.bottom_terminals,
        }))
        .map_err(|error| HandoffError::Invalid(error.to_string()))?;
        state_handoff::persist_bytes(
            &lock,
            &recovery.join(format!("catalog-tabs-{}.json", tabs.workspace_uid)),
            &bytes,
        )?;
    }
    Ok(())
}

#[derive(Debug, Default)]
pub struct ImportedP {
    pub seed: Seed,
    pub local_tabs: Vec<LocalTabs>,
    /// `(host, workspace_uid, catalog-import-legacy document)`.
    pub host_tab_imports: Vec<(String, String, Value)>,
    /// Whole files nothing matched, by file name.
    pub recovery: Vec<(String, Vec<u8>)>,
    pub files: Vec<(PathBuf, Vec<u8>, SourceFile)>,
    pub notes: Vec<String>,
}

/// FNV-1a over the identity JSON, as GPUI names a workspace's layout.
fn layout_key(name: &str, dir: &str, location: &Option<WorkspaceLocationConfig>) -> String {
    let identity = serde_json::to_string(&(name, dir, location)).expect("string identity");
    let mut hash = 0xcbf29ce484222325u64;
    for byte in identity.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("workspace-{hash:016x}")
}

/// A path- and key-safe identifier (connection IDs, workspace UIDs).
fn safe_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 96
        && !value.starts_with('.')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

#[derive(Debug)]
struct LocalWorkspace {
    uid: String,
    key: String,
    roots: Vec<PathBuf>,
    sessions: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ViewKey {
    host: String,
    workspace_uid: String,
}

fn session_uid(value: &Value) -> Option<&str> {
    value
        .get("session_uid")
        .and_then(Value::as_str)
        .filter(|uid| !uid.is_empty())
}

fn local_workspaces(catalog: &Map<String, Value>) -> Vec<LocalWorkspace> {
    let Some(rows) = catalog.get("workspaces").and_then(Value::as_array) else {
        return vec![];
    };
    rows.iter()
        .filter_map(|row| {
            let uid = row.get("workspace_uid")?.as_str()?.to_owned();
            let name = row.get("name")?.as_str()?;
            let dir = row.get("dir")?.as_str()?;
            if !row.get("remote_session").is_none_or(Value::is_null) {
                return None;
            }
            let location: Option<WorkspaceLocationConfig> =
                serde_json::from_value(row.get("location").cloned().unwrap_or(Value::Null)).ok()?;
            if matches!(location, Some(WorkspaceLocationConfig::RemoteAgent { .. })) {
                return None;
            }
            let roots = std::iter::once(dir)
                .chain(
                    row.get("repos")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|repo| repo.as_str().or_else(|| repo.get("dir")?.as_str())),
                )
                .map(Path::new)
                .filter(|path| path.is_absolute())
                .filter_map(|path| path.canonicalize().ok())
                .collect();
            let sessions = ["tabs", "bottom_terminals"]
                .into_iter()
                .filter_map(|field| row.get(field)?.as_array())
                .flatten()
                .filter_map(session_uid)
                .map(str::to_owned)
                .collect();
            Some(LocalWorkspace {
                key: layout_key(name, dir, &location),
                uid,
                roots,
                sessions,
            })
        })
        .collect()
}

#[derive(serde::Deserialize, Clone)]
struct ViewRow {
    key: ViewKeyRow,
    name: String,
    open: bool,
    #[serde(default)]
    done_at: Option<String>,
}

#[derive(serde::Deserialize, Clone, PartialEq, Eq)]
struct ViewKeyRow {
    host: String,
    workspace_uid: String,
}

#[derive(serde::Deserialize, Default)]
struct ViewsFile {
    #[serde(default)]
    views: Vec<ViewRow>,
    #[serde(default)]
    selected: Option<ViewKeyRow>,
}

fn view_layout_key(view: &ViewRow) -> String {
    layout_key(
        &view.name,
        "",
        &Some(WorkspaceLocationConfig::RemoteAgent {
            remote_id: view.key.host.clone(),
            workspace_id: view.key.workspace_uid.clone(),
            root: String::new(),
        }),
    )
}

struct Reader<'a> {
    imported: &'a mut ImportedP,
}

impl Reader<'_> {
    fn read(&mut self, path: &Path) -> Result<Option<Vec<u8>>> {
        let Some((bytes, file)) = state_handoff::read_source_file(path)? else {
            return Ok(None);
        };
        self.imported
            .files
            .push((path.to_path_buf(), bytes.clone(), file));
        Ok(Some(bytes))
    }

    /// Read and decode an optional JSON file. One that does not decode is
    /// kept whole in recovery and read as absent (review finding 12): a
    /// damaged alias, view or Live record must not hold P back.
    fn json<T: serde::de::DeserializeOwned>(&mut self, path: &Path) -> Result<Option<T>> {
        let Some(bytes) = self.read(path)? else {
            return Ok(None);
        };
        match serde_json::from_slice(&bytes) {
            Ok(value) => Ok(Some(value)),
            Err(error) => {
                let name = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.imported.notes.push(format!(
                    "recovery: {name} ({})",
                    state_handoff::decode_error(path, &error)
                ));
                self.imported.recovery.push((name, bytes));
                Ok(None)
            }
        }
    }
}

/// The bottom dock's `session-<id>` panels.
fn bottom_ids(layout: &Value) -> BTreeSet<u64> {
    fn visit(node: &Value, ids: &mut BTreeSet<u64>) {
        if let Some(id) = node
            .get("info")
            .and_then(|info| info.get("panel"))
            .and_then(Value::as_str)
            .and_then(|name| name.strip_prefix("session-"))
            .and_then(|id| id.parse().ok())
        {
            ids.insert(id);
        }
        for child in node
            .get("children")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            visit(child, ids);
        }
    }
    let mut ids = BTreeSet::new();
    if let Some(panel) = layout.get("bottom_dock").and_then(|dock| dock.get("panel")) {
        visit(panel, &mut ids);
    }
    ids
}

/// A saved terminal as a catalog tab (or bottom terminal) value.
fn tab_value(session: &Map<String, Value>) -> Option<Value> {
    let cwd = session.get("cwd")?.as_str()?;
    if !Path::new(cwd).is_absolute() {
        return None;
    }
    let mut tab = Map::new();
    tab.insert("dir".into(), json!(cwd));
    for field in [
        "startup_command",
        "task_id",
        "task_session_id",
        "session_uid",
        "chat_session_id",
    ] {
        if let Some(value) = session.get(field).filter(|value| !value.is_null()) {
            tab.insert(field.into(), value.clone());
        }
    }
    Some(Value::Object(tab))
}

/// The terminals a layout saved that the catalog does not already hold:
/// `(tabs, bottom terminals)` in saved order, or `None` when one cannot
/// be expressed as a tab.
///
/// For a local workspace (`roots` given), every terminal's cwd must be an
/// existing directory inside one of its roots, the rule the catalog's
/// `ImportLegacyTabs` applies; otherwise the whole file goes to recovery
/// rather than leaving the handoff staged with an intent the catalog
/// refuses.
fn orphan_terminals(
    layout: &Value,
    known: &BTreeSet<String>,
    roots: Option<&[PathBuf]>,
) -> Option<(Vec<Value>, Vec<Value>)> {
    let bottom = bottom_ids(layout);
    let mut tabs = vec![];
    let mut bottoms = vec![];
    let mut seen = BTreeSet::new();
    for session in layout
        .get("terminal_sessions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let session = session.as_object()?;
        let id = session.get("id")?.as_u64()?;
        if !seen.insert(id)
            || session_uid(&Value::Object(session.clone())).is_some_and(|uid| known.contains(uid))
        {
            continue;
        }
        let value = tab_value(session)?;
        if let Some(roots) = roots {
            let cwd = Path::new(value.get("dir")?.as_str()?).canonicalize().ok()?;
            if !cwd.is_dir() || !roots.iter().any(|root| cwd.starts_with(root)) {
                return None;
            }
        }
        if bottom.contains(&id) {
            bottoms.push(value);
        } else {
            tabs.push(value);
        }
    }
    Some((tabs, bottoms))
}

/// The dock tree and regions as a workspace shard's fields.
fn shard_fields(layout: &Value, live: bool) -> Map<String, Value> {
    let mut dock = layout.as_object().cloned().unwrap_or_default();
    dock.remove("terminal_sessions");
    let regions = dock.remove("regions");
    let mut fields = Map::new();
    fields.insert("dock".into(), Value::Object(dock));
    if let Some(Value::Object(mut regions)) = regions {
        if live {
            for key in LIVE_GLOBAL_REGIONS {
                regions.remove(key);
            }
        }
        fields.insert("regions".into(), Value::Object(regions));
    }
    fields
}

/// Every saved terminal lies inside exactly one local workspace.
fn unique_match<'a>(
    layout: &Value,
    workspaces: &'a [LocalWorkspace],
) -> Option<&'a LocalWorkspace> {
    let cwds: Vec<PathBuf> = layout
        .get("terminal_sessions")?
        .as_array()?
        .iter()
        .map(|session| Path::new(session.get("cwd")?.as_str()?).canonicalize().ok())
        .collect::<Option<_>>()?;
    if cwds.is_empty() {
        return None;
    }
    let mut matches = workspaces.iter().filter(|workspace| {
        cwds.iter()
            .all(|cwd| workspace.roots.iter().any(|root| cwd.starts_with(root)))
    });
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

/// Check a Live record against the activation source (plan §2.4).
fn verify_live(path: &Path, recorded: Option<PathBuf>, source: &Path) -> Result<bool> {
    let Some(recorded) = recorded else {
        return Ok(false);
    };
    let same = recorded
        .canonicalize()
        .is_ok_and(|recorded| recorded == source);
    if !same {
        return Err(HandoffError::Invalid(format!(
            "{} names {}, not the desktop source {}",
            path.display(),
            recorded.display(),
            source.display()
        )));
    }
    Ok(true)
}

/// Read every P source. `desktop_part` is D's presentation part (the seed's
/// globals start from it); `catalog` is the active catalog document.
pub fn read_sources(
    gpui_root: Option<&Path>,
    source_root: &Path,
    desktop_part: &Map<String, Value>,
    catalog: &Map<String, Value>,
    handoff_id: &str,
) -> Result<ImportedP> {
    let mut imported = ImportedP::default();
    let mut reader = Reader {
        imported: &mut imported,
    };
    #[derive(serde::Deserialize)]
    struct LiveActivation {
        root: PathBuf,
    }
    let (live, aliases, views) = if let Some(gpui_root) = gpui_root {
        let activation: Option<LiveActivation> = reader.json(&gpui_root.join(LIVE_ACTIVATION))?;
        let live = verify_live(
            &gpui_root.join(LIVE_ACTIVATION),
            activation.map(|activation| activation.root),
            source_root,
        )?;
        let selected_source: Option<PathBuf> = reader.json(&gpui_root.join(LIVE_SOURCE))?;
        verify_live(&gpui_root.join(LIVE_SOURCE), selected_source, source_root)?;
        let aliases: BTreeMap<String, String> = reader
            .json(&gpui_root.join(IDENTITIES))?
            .unwrap_or_default();
        let views: ViewsFile = reader.json(&gpui_root.join(VIEWS))?.unwrap_or_default();
        (live, aliases, views)
    } else {
        (false, BTreeMap::new(), ViewsFile::default())
    };

    let workspaces = local_workspaces(catalog);
    // The layout key each workspace reads today: its alias, else its own.
    let effective = |key: &str| aliases.get(key).cloned().unwrap_or_else(|| key.to_owned());
    let mut by_key: BTreeMap<String, Target> = BTreeMap::new();
    for workspace in &workspaces {
        by_key.insert(effective(&workspace.key), Target::Local(workspace));
    }
    for view in &views.views {
        if safe_id(&view.key.host) && safe_id(&view.key.workspace_uid) {
            by_key.insert(
                effective(&view_layout_key(view)),
                Target::Remote(ViewKey {
                    host: view.key.host.clone(),
                    workspace_uid: view.key.workspace_uid.clone(),
                }),
            );
        }
    }

    let mut layouts = vec![];
    if let Some(gpui_root) = gpui_root {
        let entries = match std::fs::read_dir(gpui_root) {
            Ok(entries) => entries
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<std::io::Result<Vec<_>>>()
                .map_err(|error| state_handoff::context(gpui_root, "list", error))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(error) => return Err(state_handoff::context(gpui_root, "list", error)),
        };
        for name in entries {
            let name = name.to_string_lossy().into_owned();
            let Some(key) = name
                .strip_prefix("layout-")
                .and_then(|rest| rest.strip_suffix(".json"))
            else {
                continue;
            };
            let path = gpui_root.join(&name);
            let Some(bytes) = reader.read(&path)? else {
                continue;
            };
            let modified = reader
                .imported
                .files
                .last()
                .map(|(_, _, file)| file.modified);
            layouts.push((name.clone(), key.to_owned(), bytes, modified));
        }
    }
    layouts.sort_by(|left, right| left.0.cmp(&right.0));

    let mut seed = Seed::new();
    let mut global = desktop_part.clone();
    let mut newest_divider: Option<(std::time::SystemTime, Value)> = None;
    let mut claimed = BTreeSet::new();
    for (name, key, bytes, modified) in layouts {
        let parsed: Option<Value> = serde_json::from_slice(&bytes).ok().filter(|value: &Value| {
            value.get("version").and_then(Value::as_u64) == Some(LAYOUT_VERSION)
        });
        let target = parsed.as_ref().and_then(|layout| {
            by_key
                .get(&key)
                .cloned()
                .or_else(|| unique_match(layout, &workspaces).map(Target::Local))
        });
        let (Some(layout), Some(target)) = (parsed, target) else {
            imported.notes.push(format!("recovery: {name}"));
            imported.recovery.push((name, bytes));
            continue;
        };
        let shard = match &target {
            Target::Local(workspace) => format!("ws-{}", workspace.uid),
            Target::Remote(view) => format!("remote-{}-{}", view.host, view.workspace_uid),
        };
        if !presentation::valid_shard_key(&shard) || !claimed.insert(shard.clone()) {
            // A second file for the same workspace is ambiguous.
            imported.notes.push(format!("recovery: {name}"));
            imported.recovery.push((name, bytes));
            continue;
        }
        if !live {
            if let (Some(modified), Some(width)) =
                (modified, layout.pointer("/regions/sidebar_width").cloned())
            {
                if newest_divider
                    .as_ref()
                    .is_none_or(|(newest, _)| modified > *newest)
                {
                    newest_divider = Some((modified, width));
                }
            }
        }
        let terminals = match &target {
            Target::Local(workspace) => {
                orphan_terminals(&layout, &workspace.sessions, Some(&workspace.roots))
            }
            Target::Remote(_) => orphan_terminals(&layout, &BTreeSet::new(), None),
        };
        let Some((tabs, bottoms)) = terminals else {
            imported.notes.push(format!("recovery: {name}"));
            imported.recovery.push((name, bytes));
            continue;
        };
        seed.insert(shard, shard_fields(&layout, live));
        if tabs.is_empty() && bottoms.is_empty() {
            continue;
        }
        match target {
            Target::Local(workspace) => imported.local_tabs.push(LocalTabs {
                workspace_uid: workspace.uid.clone(),
                tabs,
                bottom_terminals: bottoms,
            }),
            Target::Remote(view) => imported.host_tab_imports.push((
                view.host,
                view.workspace_uid,
                json!({
                    "import_id": handoff_id,
                    "settings": {},
                    "tabs": tabs,
                    "bottom_terminals": bottoms,
                }),
            )),
        }
    }
    if let Some((_, width)) = newest_divider {
        global.insert("sidebar_width".into(), width);
    }

    // Selection: the frozen catalog fields by UID, in imported order.
    let rows: Vec<&Value> = catalog
        .get("workspaces")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect();
    let open: Vec<&Value> = rows
        .iter()
        .copied()
        .filter(|row| row.get("active").and_then(Value::as_bool).unwrap_or(true))
        .collect();
    let selected_local = catalog
        .get("active_workspace")
        .and_then(Value::as_u64)
        .and_then(|index| open.get(index as usize))
        .and_then(|row| row.get("workspace_uid"))
        .cloned();
    let selected = match views
        .selected
        .filter(|key| views.views.iter().any(|view| view.key == *key))
    {
        Some(key) => json!({"remote": {"host": key.host, "workspace_uid": key.workspace_uid}}),
        None => match selected_local {
            Some(uid) => json!({"workspace_uid": uid}),
            None => Value::Null,
        },
    };
    if !selected.is_null() {
        global.insert("selected_workspace".into(), selected);
    }
    let mut active_tabs = Map::new();
    let mut collapsed_issues = Map::new();
    for row in &rows {
        let Some(uid) = row.get("workspace_uid").and_then(Value::as_str) else {
            continue;
        };
        if let Some(tab) = row.get("active_tab").filter(|value| !value.is_null()) {
            active_tabs.insert(uid.to_owned(), tab.clone());
        }
        if let Some(groups) = row.get("collapsed_issue_groups") {
            collapsed_issues.insert(uid.to_owned(), groups.clone());
        }
    }
    if !active_tabs.is_empty() {
        global.insert("active_tabs".into(), Value::Object(active_tabs));
    }
    if !collapsed_issues.is_empty() {
        global.insert(
            "collapsed_issue_groups".into(),
            Value::Object(collapsed_issues),
        );
    }
    if let Some(groups) = catalog.get("collapsed_repo_groups") {
        global.insert("collapsed_repo_groups".into(), groups.clone());
    }
    let remote_views: Vec<Value> = views
        .views
        .iter()
        .map(|view| {
            json!({
                "host": view.key.host,
                "workspace_uid": view.key.workspace_uid,
                "name": view.name,
                "open": view.open,
                "done_at": view.done_at,
            })
        })
        .collect();
    if !remote_views.is_empty() {
        global.insert("remote_views".into(), Value::Array(remote_views));
    }
    seed.insert(GLOBAL_SHARD.to_owned(), global);
    imported.seed = seed;
    imported.notes.push(if live {
        "layouts: Live root (settings geometry kept)".to_owned()
    } else {
        "layouts: Preview root (newest divider kept)".to_owned()
    });
    Ok(imported)
}

#[derive(Clone)]
enum Target<'a> {
    Local(&'a LocalWorkspace),
    Remote(ViewKey),
}

/// Write the P store into `dir` (a fresh staging directory).
pub fn write_store(dir: &Path, imported: &ImportedP) -> Result<()> {
    let seed = dir.join(SEED_DIR);
    std::fs::create_dir(&seed).map_err(|error| state_handoff::context(&seed, "create", error))?;
    {
        let lock = StateLock::acquire_named_in_existing_root(&seed, super::STORE_LOCK)
            .map_err(|error| HandoffError::Io(error.to_string()))?;
        presentation::write_shards(&lock, &imported.seed)?;
    }
    if !imported.recovery.is_empty() {
        let recovery = seed.join(RECOVERY_DIR);
        std::fs::create_dir(&recovery)
            .map_err(|error| state_handoff::context(&recovery, "create", error))?;
        let lock = StateLock::acquire_named_in_existing_root(&recovery, super::STORE_LOCK)
            .map_err(|error| HandoffError::Io(error.to_string()))?;
        for (name, bytes) in &imported.recovery {
            state_handoff::persist_bytes(&lock, &recovery.join(name), bytes)?;
        }
    }
    let mut hosts: BTreeMap<&str, Vec<(&str, &Value)>> = BTreeMap::new();
    for (host, uid, document) in &imported.host_tab_imports {
        hosts.entry(host).or_default().push((uid, document));
    }
    if !hosts.is_empty() {
        let imports = seed.join(HOST_TAB_IMPORTS);
        std::fs::create_dir(&imports)
            .map_err(|error| state_handoff::context(&imports, "create", error))?;
        for (host, documents) in hosts {
            let dir = imports.join(host);
            std::fs::create_dir(&dir)
                .map_err(|error| state_handoff::context(&dir, "create", error))?;
            let lock = StateLock::acquire_named_in_existing_root(&dir, super::STORE_LOCK)
                .map_err(|error| HandoffError::Io(error.to_string()))?;
            for (uid, document) in documents {
                state_handoff::persist(&lock, &dir.join(format!("{uid}.json")), document)?;
            }
        }
    }
    let lock = StateLock::acquire_named_in_existing_root(dir, super::STORE_LOCK)
        .map_err(|error| HandoffError::Io(error.to_string()))?;
    state_handoff::persist(&lock, &dir.join(CATALOG_TABS), &imported.local_tabs)?;
    Ok(())
}

pub fn source_records(imported: &ImportedP) -> Vec<SourceRecord> {
    imported
        .files
        .iter()
        .map(|(path, _, file)| SourceRecord {
            path: path.clone(),
            size: file.size,
            modified: file.modified,
            sha256: Some(file.sha256.clone()),
        })
        .collect()
}
