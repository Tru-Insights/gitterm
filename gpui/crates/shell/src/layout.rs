use crate::{SessionId, pane::PANEL_NAME};
use anyhow::{Context as _, Result, bail, ensure};
use gpui_component::dock::{DockAreaState, DockPlacement, PanelInfo, PanelState};
#[cfg(test)]
use std::io::Write;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

#[cfg(test)]
use crate::preview::config_dir;

pub const WINDOW_WIDTH: f32 = 1400.;
pub const WINDOW_HEIGHT: f32 = 800.;
pub const SPINE_WIDTH: f32 = 36.;
pub const SESSION_HEIGHT: f32 = 36.;
pub const WORKSPACE_BAR_HEIGHT: f32 = 28.;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SidebarMode {
    #[default]
    Work,
    Files,
    Find,
    Git,
    /// Iced's agent configuration view, opened from Work.
    Agent,
    /// Iced's task rail: not a header mode; entering a task Overview opens it.
    Tasks,
}

/// Stored alongside the retained pane inventory in the existing layout file.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct RegionLayout {
    pub fonts: Option<crate::theme::FontSizes>,
    pub chat_font_size: Option<f32>,
    pub chat_width: Option<gitterm_core::settings::ChatWidth>,
    pub sidebar_width: f32,
    pub sidebar_collapsed: bool,
    pub sidebar_mode: SidebarMode,
    /// Like Iced TabState.sidebar_mode: runtime only.
    #[serde(skip)]
    pub(crate) session_modes: std::collections::HashMap<crate::data::SessionId, SidebarMode>,
    pub bottom_height: f32,
    pub bottom_visible: bool,
    pub bottom_opened: bool,
}
impl Default for RegionLayout {
    fn default() -> Self {
        Self {
            fonts: None,
            chat_font_size: None,
            chat_width: None,
            sidebar_width: 360.,
            sidebar_collapsed: false,
            sidebar_mode: SidebarMode::Work,
            session_modes: Default::default(),
            bottom_height: 200.,
            bottom_visible: true,
            bottom_opened: false,
        }
    }
}
/// Iced's sidebar panel clamp (the panel excludes the spine).
pub fn clamp_sidebar(width: f32) -> f32 {
    width.clamp(150., 600.)
}
impl RegionLayout {
    pub fn resize_sidebar(&mut self, width: f32) {
        self.sidebar_width = clamp_sidebar(width);
    }
    pub fn sidebar_size(&self) -> f32 {
        if self.sidebar_collapsed {
            36.
        } else {
            self.sidebar_width
        }
    }
    pub fn has_bottom(&self, explicit_terminal: bool) -> bool {
        (self.bottom_opened || explicit_terminal) && self.bottom_visible
    }
    fn validate(&mut self) -> Result<()> {
        ensure!(
            self.sidebar_width.is_finite() && self.bottom_height.is_finite(),
            "invalid region geometry"
        );
        self.resize_sidebar(self.sidebar_width);
        if let Some(fonts) = &mut self.fonts {
            fonts.ui = fonts.ui.clamp(10., 24.);
            fonts.terminal = fonts.terminal.clamp(10., 24.);
            ensure!(
                fonts.ui.is_finite() && fonts.terminal.is_finite(),
                "invalid font sizes"
            );
        }
        if let Some(size) = &mut self.chat_font_size {
            ensure!(size.is_finite(), "invalid chat font size");
            *size = size.clamp(11., 22.);
        }
        ensure!(self.bottom_height > 0., "invalid bottom panel height");
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TerminalSession {
    pub id: u64,
    pub cwd: PathBuf,
    /// Iced's `WorkspaceTabConfig.startup_command`: what a launched task
    /// terminal runs, or the resume command once it has a conversation.
    /// Absent in layouts written before it existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_command: Option<String>,
    /// Iced's `WorkspaceTabConfig.task_id` and `task_session_id`: the task
    /// session a launched task terminal runs, so a restore starts it with
    /// the same caller identity. Absent in older layouts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_session_id: Option<String>,
    /// Derived from the saved dock tree; never adds bytes to the layout.
    #[serde(skip)]
    pub bottom: bool,
}

pub struct LayoutStore {
    pub terminals: Option<Vec<TerminalSession>>,
    pub(crate) session_names: std::collections::HashMap<u64, SessionId>,
    ambiguous_hints: HashSet<u64>,
    runtime_panes: bool,
    bottom_sources: Vec<(SessionId, PathBuf)>,
    pub regions: RegionLayout,
    pub path: PathBuf,
    refused: Option<String>,
    guard: Option<std::sync::Arc<crate::preview::Writer>>,
    /// Stage 4 Live: this workspace's device presentation shard replaces
    /// the `layout-*.json` file (read from the agent's snapshot, saved as a
    /// shard patch through the outbox). A workspace with no shard key keeps
    /// its layout in memory only.
    presentation: Option<(crate::stage4_live::Stage4Live, Option<String>)>,
}

/// Region fields that are device-global in Live (the `global` shard's
/// settings keys), never saved per workspace (as handoff P imports them).
const LIVE_GLOBAL_REGIONS: [&str; 4] = ["fonts", "chat_font_size", "chat_width", "sidebar_width"];

impl LayoutStore {
    #[cfg(test)]
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            terminals: None,
            session_names: Default::default(),
            ambiguous_hints: Default::default(),
            runtime_panes: false,
            bottom_sources: Vec::new(),
            regions: RegionLayout::default(),
            refused: None,
            guard: None,
            presentation: None,
        }
    }
    pub(crate) fn guarded(path: PathBuf, guard: std::sync::Arc<crate::preview::Writer>) -> Self {
        Self {
            path,
            terminals: None,
            session_names: Default::default(),
            ambiguous_hints: Default::default(),
            runtime_panes: false,
            bottom_sources: Vec::new(),
            regions: RegionLayout::default(),
            refused: None,
            guard: Some(guard),
            presentation: None,
        }
    }
    /// Tests: a fresh store on the same backing (file, GPUI writer or
    /// presentation shard), as a restart opens it.
    #[cfg(test)]
    pub(crate) fn reopened(&self) -> Self {
        let mut store = Self::new(self.path.clone());
        store.guard = self.guard.clone();
        store.presentation = self.presentation.clone();
        store
    }
    /// A Live workspace's layout in the device presentation shard `shard`
    /// (`None`: in memory only).
    pub(crate) fn presented(
        path: PathBuf,
        live: crate::stage4_live::Stage4Live,
        shard: Option<String>,
    ) -> Self {
        Self {
            path,
            terminals: None,
            session_names: Default::default(),
            ambiguous_hints: Default::default(),
            runtime_panes: false,
            bottom_sources: Vec::new(),
            regions: RegionLayout::default(),
            refused: None,
            guard: None,
            presentation: Some((live, shard)),
        }
    }
    /// The saved layout document: the shard's dock tree with its regions,
    /// or the layout file. `None` when nothing was saved.
    fn read_document(&self) -> Result<Option<Vec<u8>>> {
        if let Some((live, shard)) = &self.presentation {
            let Some(mut fields) = shard.as_deref().and_then(|shard| live.shard(shard)) else {
                return Ok(None);
            };
            let Some(serde_json::Value::Object(mut document)) = fields.remove("dock") else {
                return Ok(None);
            };
            if let Some(regions) = fields.remove("regions") {
                document.insert("regions".into(), regions);
            }
            return Ok(Some(serde_json::to_vec(&document)?));
        }
        if let Some(bytes) = self
            .guard
            .as_ref()
            .and_then(|guard| guard.remembered(&self.path))
        {
            return Ok(Some(bytes));
        }
        self.check()?;
        match std::fs::read(&self.path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
    #[cfg(test)]
    pub(crate) fn saved_document(&self) -> Result<Option<Vec<u8>>> {
        self.read_document()
    }
    pub(crate) fn enable_runtime_bindings(&mut self) {
        self.runtime_panes = true;
    }
    pub(crate) fn bind_bottom_source(&mut self, id: SessionId, dir: PathBuf) {
        self.bottom_sources.push((id, dir));
    }
    pub(crate) fn bottom_source(&self, id: SessionId) -> Option<(PathBuf, usize)> {
        let (index, (_, dir)) = self
            .bottom_sources
            .iter()
            .enumerate()
            .find(|(_, (candidate, _))| *candidate == id)?;
        let occurrence = self.bottom_sources[..index]
            .iter()
            .filter(|(_, prior)| prior == dir)
            .count();
        Some((dir.clone(), occurrence))
    }
    pub(crate) fn forget_bottom_source(&mut self, id: SessionId) {
        self.bottom_sources
            .retain(|(candidate, _)| *candidate != id);
    }
    pub(crate) fn bind_session(&mut self, saved: u64, runtime: SessionId) {
        self.session_names.insert(saved, runtime);
    }
    pub(crate) fn bind_imported_session(&mut self, saved: u64, runtime: SessionId) {
        if !self.ambiguous_hints.contains(&saved)
            && self.session_names.insert(saved, runtime).is_some()
        {
            self.session_names.remove(&saved);
            self.ambiguous_hints.insert(saved);
        }
    }
    pub(crate) fn bind_restored_terminal(&mut self, saved: u64) -> SessionId {
        let runtime = SessionId::allocate();
        self.bind_session(saved, runtime);
        runtime
    }
    pub(crate) fn has_layout_id(&self, saved: u64) -> bool {
        self.ambiguous_hints.contains(&saved) || self.session_names.contains_key(&saved)
    }
    pub(crate) fn layout_id(&self, runtime: SessionId) -> Option<u64> {
        self.session_names
            .iter()
            .find_map(|(&saved, &id)| (id == runtime).then_some(saved))
    }
    fn check(&self) -> Result<()> {
        if let Some(guard) = &self.guard {
            guard.preview().scoped(&self.path)?;
        }
        Ok(())
    }
    pub fn load_terminals(&mut self) -> Result<Option<Vec<TerminalSession>>> {
        let result = (|| -> Result<_> {
            let Some(bytes) = self.read_document()? else {
                return Ok(None);
            };
            let value: serde_json::Value = serde_json::from_slice(&bytes)?;
            let layout = value
                .get("center")
                .map(|_| serde_json::from_value::<DockAreaState>(value.clone()))
                .transpose()?;
            let bottom: HashSet<String> = layout
                .and_then(|state| state.bottom_dock)
                .map(|dock| panel_order(dock.panel()).into_iter().collect())
                .unwrap_or_default();
            let Some(value) = value.get("terminal_sessions") else {
                return Ok(None);
            };
            let mut sessions: Vec<TerminalSession> = serde_json::from_value(value.clone())?;
            let mut seen = HashSet::new();
            sessions.retain(|session| seen.insert(session.id));
            for session in &mut sessions {
                session.bottom = bottom.contains(&format!("session-{}", session.id));
            }
            ensure!(
                sessions.iter().all(|s| s.cwd.is_absolute()),
                "terminal cwd must be absolute"
            );
            Ok(Some(sessions))
        })();
        if let Err(error) = &result {
            self.refused = Some(format!("{error:#}"));
        }
        result
    }
    pub fn load(&mut self, known: &HashSet<String>) -> Result<Option<DockAreaState>> {
        let result = (|| -> Result<Option<DockAreaState>> {
            let Some(bytes) = self.read_document()? else {
                return Ok(None);
            };
            if let Some(reason) = &self.refused {
                bail!("{reason}");
            }
            let value: serde_json::Value = serde_json::from_slice(&bytes)?;
            let mut regions: RegionLayout = value
                .get("regions")
                .cloned()
                .map(serde_json::from_value)
                .transpose()?
                .unwrap_or_default();
            let has_regions = value.get("regions").is_some();
            let mut state: DockAreaState = serde_json::from_value(value)?;
            validate(&state, self.terminals.is_some())?;
            if !has_regions && let Some(bottom) = &state.bottom_dock {
                regions.bottom_height = f32::from(bottom.size());
                regions.bottom_visible = bottom.open();
            }
            regions.validate()?;
            self.regions = regions;
            let names = self
                .session_names
                .iter()
                .map(|(&saved, &id)| (format!("session-{saved}"), crate::session_pane_id(id)))
                .collect();
            translate_sessions(&mut state, &names, self.runtime_panes);
            let mut seen = HashSet::new();
            prune_unknown(&mut state.center, known, &mut seen);
            for dock in [
                &mut state.left_dock,
                &mut state.right_dock,
                &mut state.bottom_dock,
            ]
            .into_iter()
            .flatten()
            {
                let mut panel = dock.panel().clone();
                prune_unknown(&mut panel, known, &mut seen);
                *dock = gpui_component::dock::DockState::new(
                    panel,
                    dock.placement(),
                    dock.size(),
                    dock.open(),
                );
            }
            Ok(Some(state))
        })()
        .with_context(|| format!("load dock layout {}", self.path.display()));
        if let Err(error) = &result {
            self.refused = Some(format!("{error:#}"));
        }
        result
    }
    pub fn is_refused(&self) -> bool {
        self.refused.is_some()
    }
    /// The shard fields for `state`: the dock tree and the per-workspace
    /// regions, as handoff P imported a Live layout file.
    fn shard_fields(
        &self,
        state: &DockAreaState,
    ) -> Result<serde_json::Map<String, serde_json::Value>> {
        let serde_json::Value::Object(mut dock) = serde_json::from_slice(&self.bytes(state)?)?
        else {
            bail!("dock layout did not encode as an object");
        };
        dock.remove("terminal_sessions");
        let mut fields = serde_json::Map::new();
        if let Some(serde_json::Value::Object(mut regions)) = dock.remove("regions") {
            for key in LIVE_GLOBAL_REGIONS {
                regions.remove(key);
            }
            fields.insert("regions".into(), serde_json::Value::Object(regions));
        }
        fields.insert("dock".into(), serde_json::Value::Object(dock));
        Ok(fields)
    }
    fn bytes(&self, state: &DockAreaState) -> Result<Vec<u8>> {
        if let Some(reason) = &self.refused {
            bail!("refusing to overwrite {}: {reason}", self.path.display());
        }
        let mut state = state.clone();
        let names = self
            .session_names
            .iter()
            .map(|(&saved, &id)| (crate::session_pane_id(id), format!("session-{saved}")))
            .collect();
        translate_sessions(&mut state, &names, self.runtime_panes);
        let mut value = serde_json::to_value(state)?;
        value["regions"] = serde_json::to_value(&self.regions)?;
        if let Some(terminals) = &self.terminals {
            value["terminal_sessions"] = serde_json::to_value(terminals)?;
        }
        Ok(serde_json::to_vec_pretty(&value)?)
    }
    pub(crate) fn save_async(&self, state: &DockAreaState) -> Result<crate::preview::SaveResult> {
        if let Some((live, shard)) = &self.presentation {
            if let Some(shard) = shard {
                live.stage_presentation(shard, self.shard_fields(state)?);
            }
            // Queued: the outbox sends it and keeps it while the agent is down.
            let (reply, receipt) = tokio::sync::oneshot::channel();
            let _ = reply.send(Ok(()));
            return Ok(receipt);
        }
        let bytes = self.bytes(state)?;
        if let Some(guard) = &self.guard {
            return guard.submit(self.path.clone(), bytes);
        }
        #[cfg(test)]
        {
            self.save(state)?;
            let (reply, receipt) = tokio::sync::oneshot::channel();
            let _ = reply.send(Ok(()));
            Ok(receipt)
        }
        #[cfg(not(test))]
        bail!("layout writer has no preview guard")
    }
    #[cfg(test)]
    pub fn save(&self, state: &DockAreaState) -> Result<()> {
        if let Some(reason) = &self.refused {
            bail!("refusing to overwrite {}: {reason}", self.path.display());
        }
        (|| -> Result<()> {
            let bytes = self.bytes(state)?;
            if let Some(guard) = &self.guard {
                guard.replace_layout(&self.path, &bytes)?;
            } else {
                #[cfg(not(test))]
                bail!("layout writer has no preview guard");
                #[cfg(test)]
                {
                    let dir = self.path.parent().context("layout has no parent")?;
                    std::fs::create_dir_all(dir)?;
                    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
                    temp.write_all(&bytes)?;
                    temp.as_file().sync_all()?;
                    temp.persist(&self.path)?;
                }
            }
            Ok(())
        })()
        .with_context(|| format!("save dock layout {}", self.path.display()))
    }
}

pub(crate) fn imported_tab_layout_id(
    key: &str,
    saved: &gitterm_core::workspace_config::WorkspaceConfig,
    index: usize,
) -> u64 {
    let identity = match saved.tabs.get(index) {
        Some(tab) => tab
            .session_uid
            .as_ref()
            .map(|uid| format!("{key}:tab:{uid}"))
            .unwrap_or_else(|| format!("{key}:tab-index:{index}")),
        None => format!("{key}:default"),
    };
    stable_path_hash(Path::new(&identity))
}

fn translate_sessions(
    state: &mut DockAreaState,
    names: &std::collections::HashMap<String, String>,
    enabled: bool,
) {
    if !enabled {
        return;
    }
    fn translate(panel: &mut PanelState, names: &std::collections::HashMap<String, String>) {
        if let PanelInfo::Panel(value) = &mut panel.info
            && let Some(name) = value.as_str().filter(|name| {
                name.starts_with("session-")
                    || name
                        .strip_prefix("workspace-")
                        .and_then(|rest| rest.split_once('-'))
                        .is_some_and(|(id, _)| id.parse::<u64>().is_ok())
            })
        {
            // An unbound runtime pane is transient. Drop it from the saved tree.
            *value = names.get(name).cloned().unwrap_or_default().into();
        }
        for child in &mut panel.children {
            translate(child, names);
        }
    }
    translate(&mut state.center, names);
    for dock in [
        &mut state.left_dock,
        &mut state.right_dock,
        &mut state.bottom_dock,
    ]
    .into_iter()
    .flatten()
    {
        let mut panel = dock.panel().clone();
        translate(&mut panel, names);
        *dock =
            gpui_component::dock::DockState::new(panel, dock.placement(), dock.size(), dock.open());
    }
    let mut seen = HashSet::new();
    // Unknown pane names are removed by load's normal pruning. Omit transient
    // runtime panes immediately so no runtime token is serialized.
    fn retain_names(panel: &PanelState, names: &mut HashSet<String>) {
        if let PanelInfo::Panel(value) = &panel.info
            && let Some(name) = value.as_str().filter(|name| !name.is_empty())
        {
            names.insert(name.to_owned());
        }
        for child in &panel.children {
            retain_names(child, names);
        }
    }
    retain_names(&state.center, &mut seen);
    for dock in [&state.left_dock, &state.right_dock, &state.bottom_dock]
        .into_iter()
        .flatten()
    {
        retain_names(dock.panel(), &mut seen);
    }
    let mut used = HashSet::new();
    prune_unknown(&mut state.center, &seen, &mut used);
    for dock in [
        &mut state.left_dock,
        &mut state.right_dock,
        &mut state.bottom_dock,
    ]
    .into_iter()
    .flatten()
    {
        let mut panel = dock.panel().clone();
        prune_unknown(&mut panel, &seen, &mut used);
        *dock =
            gpui_component::dock::DockState::new(panel, dock.placement(), dock.size(), dock.open());
    }
}

fn validate(state: &DockAreaState, recover_duplicates: bool) -> Result<()> {
    ensure!(
        state.version == Some(1),
        "unsupported dock layout version {:?}",
        state.version
    );
    fn visit(
        node: &PanelState,
        seen: &mut HashSet<String>,
        depth: usize,
        recover_duplicates: bool,
    ) -> Result<()> {
        ensure!(depth < 32, "dock layout nesting exceeds 32 levels");
        match &node.info {
            PanelInfo::Panel(value) => {
                ensure!(
                    node.panel_name == PANEL_NAME && node.children.is_empty(),
                    "unknown dock panel {}",
                    node.panel_name
                );
                let id: String = serde_json::from_value(value.clone())?;
                ensure!(
                    seen.insert(id.clone()) || recover_duplicates,
                    "duplicate pane ID {id}"
                );
            }
            PanelInfo::Stack { sizes, axis } => {
                ensure!(
                    *axis <= 1 && sizes.len() == node.children.len(),
                    "invalid split geometry"
                );
                ensure!(
                    sizes
                        .iter()
                        .all(|p| f32::from(*p).is_finite() && *p >= gpui::px(0.)),
                    "invalid split size"
                );
            }
            PanelInfo::Tabs { active_index } => {
                ensure!(
                    *active_index < node.children.len().max(1),
                    "invalid active dock tab"
                );
                ensure!(
                    node.children
                        .iter()
                        .all(|n| matches!(n.info, PanelInfo::Panel(_))),
                    "nested tab group"
                );
            }
        }
        for child in &node.children {
            visit(child, seen, depth + 1, recover_duplicates)?;
        }
        Ok(())
    }
    let mut seen = HashSet::new();
    visit(&state.center, &mut seen, 0, recover_duplicates)?;
    for (dock, placement) in [
        (&state.left_dock, DockPlacement::Left),
        (&state.right_dock, DockPlacement::Right),
        (&state.bottom_dock, DockPlacement::Bottom),
    ] {
        if let Some(dock) = dock {
            ensure!(
                dock.placement() == placement
                    && f32::from(dock.size()).is_finite()
                    && dock.size() > gpui::px(0.),
                "invalid dock geometry"
            );
            visit(dock.panel(), &mut seen, 0, recover_duplicates)?;
        }
    }
    Ok(())
}

/// Remove panes that no longer exist while retaining the remaining dock tree.
fn prune_unknown(
    node: &mut PanelState,
    known: &HashSet<String>,
    seen: &mut HashSet<String>,
) -> bool {
    if let PanelInfo::Panel(value) = &node.info {
        return value
            .as_str()
            .is_some_and(|id| known.contains(id) && seen.insert(id.to_string()));
    }
    let old_children = std::mem::take(&mut node.children);
    let mut kept = Vec::with_capacity(old_children.len());
    let mut kept_indices = Vec::with_capacity(old_children.len());
    for (index, mut child) in old_children.into_iter().enumerate() {
        if prune_unknown(&mut child, known, seen) {
            kept.push(child);
            kept_indices.push(index);
        }
    }
    match &mut node.info {
        PanelInfo::Stack { sizes, .. } => {
            let old_sizes = std::mem::take(sizes);
            *sizes = kept_indices
                .iter()
                .filter_map(|index| old_sizes.get(*index).copied())
                .collect();
        }
        PanelInfo::Tabs { active_index } => {
            *active_index = kept_indices
                .iter()
                .position(|index| index == active_index)
                .unwrap_or(0);
        }
        PanelInfo::Panel(_) => unreachable!(),
    }
    node.children = kept;
    true
}

fn panel_order(node: &PanelState) -> Vec<String> {
    fn visit(node: &PanelState, ids: &mut Vec<String>) {
        if let PanelInfo::Panel(value) = &node.info
            && let Some(id) = value.as_str()
        {
            ids.push(id.to_string());
        }
        for child in &node.children {
            visit(child, ids);
        }
    }
    let mut ids = vec![];
    visit(node, &mut ids);
    ids
}

pub fn pane_order(state: &DockAreaState) -> Vec<String> {
    let mut ids = vec![];
    ids.extend(panel_order(&state.center));
    for dock in [&state.left_dock, &state.right_dock, &state.bottom_dock]
        .into_iter()
        .flatten()
    {
        ids.extend(panel_order(dock.panel()));
    }
    ids
}

pub fn workspace_layout_key(path: &Path) -> String {
    format!("workspace-{:016x}", stable_path_hash(path))
}

pub fn stable_path_hash(path: &Path) -> u64 {
    // FNV-1a is used here because DefaultHasher does not promise stable output.
    let mut hash = 0xcbf29ce484222325u64;
    for byte in path.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

pub fn workspace_layout_path(config_dir: &Path, workspace_key: &str) -> PathBuf {
    config_dir.join(format!("layout-{workspace_key}.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_component::dock::DockState;
    fn fixture() -> DockAreaState {
        let leaf = PanelState {
            panel_name: PANEL_NAME.into(),
            children: vec![],
            info: PanelInfo::panel(serde_json::json!("session-11")),
        };
        DockAreaState {
            version: Some(1),
            center: PanelState {
                panel_name: "StackPanel".into(),
                children: vec![],
                info: PanelInfo::stack(vec![], gpui::Axis::Horizontal),
            },
            bottom_dock: Some(DockState::new(
                PanelState {
                    panel_name: "TabPanel".into(),
                    children: vec![leaf],
                    info: PanelInfo::tabs(0),
                },
                DockPlacement::Bottom,
                gpui::px(280.),
                false,
            )),
            ..Default::default()
        }
    }
    /// Layouts written before a terminal pane could hold a startup command
    /// load unchanged, and one without a command saves without the key.
    #[test]
    fn terminal_sessions_without_a_startup_command_load_and_save_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let path = dir.path().join("layout.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "terminal_sessions": [
                    {"id": 1, "cwd": cwd},
                    {"id": 2, "cwd": cwd, "startup_command": "claude --resume abc"},
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let mut store = LayoutStore::new(path);
        let loaded = store.load_terminals().unwrap().unwrap();
        assert_eq!(loaded[0].startup_command, None);
        assert_eq!(
            loaded[1].startup_command.as_deref(),
            Some("claude --resume abc")
        );
        store.terminals = Some(loaded);
        let saved: serde_json::Value =
            serde_json::from_slice(&store.bytes(&fixture()).unwrap()).unwrap();
        assert!(
            saved["terminal_sessions"][0]
                .get("startup_command")
                .is_none()
        );
        assert_eq!(
            saved["terminal_sessions"][1]["startup_command"],
            "claude --resume abc"
        );
        for key in ["task_id", "task_session_id"] {
            assert!(no_session_has(&saved, key), "{key} saved: {saved}");
        }
    }
    fn no_session_has(saved: &serde_json::Value, key: &str) -> bool {
        saved["terminal_sessions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|session| session.get(key).is_none())
    }
    /// A task terminal's identity round-trips through the layout file.
    #[test]
    fn terminal_session_task_identity_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let mut store = LayoutStore::new(dir.path().join("layout.json"));
        let session = TerminalSession {
            id: 3,
            cwd,
            startup_command: Some("codex".into()),
            task_id: Some("task-1".into()),
            task_session_id: Some("session-1".into()),
            bottom: false,
            session_uid: Some("caller-1".into()),
            chat_session_id: Some("conversation-1".into()),
        };
        store.terminals = Some(vec![session.clone()]);
        std::fs::write(&store.path, store.bytes(&fixture()).unwrap()).unwrap();
        assert_eq!(store.load_terminals().unwrap(), Some(vec![session]));
    }
    #[test]
    fn region_defaults_clamp_collapse_and_require_explicit_terminal() {
        let mut regions = RegionLayout::default();
        assert_eq!(regions.sidebar_size(), 360.);
        assert_eq!(regions.bottom_height, 200.);
        assert!(!regions.has_bottom(false));
        assert!(regions.has_bottom(true));
        regions.resize_sidebar(0.);
        assert_eq!(regions.sidebar_size(), 150.);
        regions.resize_sidebar(1000.);
        assert_eq!(regions.sidebar_size(), 600.);
        regions.sidebar_collapsed = true;
        assert_eq!(regions.sidebar_size(), 36.);
        regions.sidebar_collapsed = false;
        assert_eq!(regions.sidebar_size(), 600.);
    }
    /// Stage 4 Live (I1, I2): a workspace's layout is read from and saved
    /// to its device presentation shard, never the layout file, and the
    /// device-global regions stay out of the workspace shard.
    #[test]
    fn presented_layout_uses_the_shard_and_never_the_file() {
        use crate::stage4_live::fake::{FakeAgent, live};
        use std::sync::Arc;
        let dirs = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let agent = Arc::new(FakeAgent::default());
        let live = live(
            agent.clone(),
            dirs.0.path(),
            dirs.1.path(),
            serde_json::json!({}),
        );
        live.start();
        let path = dirs.1.path().join("layout-w.json");
        let mut store = LayoutStore::presented(path.clone(), live.clone(), Some("ws-w".into()));
        store.regions.sidebar_width = 492.;
        store.regions.bottom_height = 321.;
        store.save_async(&fixture()).unwrap();
        assert!(!path.exists(), "no layout file in Stage 4");
        let started = std::time::Instant::now();
        while !agent.shards.lock().unwrap().contains_key("ws-w") {
            assert!(started.elapsed() < std::time::Duration::from_secs(10));
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let saved = agent.shards.lock().unwrap()["ws-w"].1.clone();
        assert!(saved["dock"].get("center").is_some());
        assert!(saved["dock"].get("regions").is_none());
        assert_eq!(saved["regions"]["bottom_height"], serde_json::json!(321.0));
        assert!(saved["regions"].get("sidebar_width").is_none());
        // The same device reads it back from its snapshot.
        let mut restored = LayoutStore::presented(path.clone(), live.clone(), Some("ws-w".into()));
        assert!(
            restored
                .load(&HashSet::from(["session-11".into()]))
                .unwrap()
                .is_some()
        );
        assert_eq!(restored.regions.bottom_height, 321.);
        // No shard key: in memory only, nothing sent, nothing on disk.
        let memory = LayoutStore::presented(path.clone(), live, None);
        memory.save_async(&fixture()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(600));
        assert_eq!(agent.applied.lock().unwrap().len(), 1);
        assert!(!path.exists());
    }
    /// Review fix 1: changes saved to the outbox at quit (the agent down)
    /// are what the next launch reads, before anything mounts and whether
    /// or not the agent is back: the reopened layout, the device views'
    /// `global` shard and the settings view.
    #[test]
    fn the_next_launch_reads_the_outbox_replay() {
        use crate::stage4_live::fake::{FakeAgent, live};
        use gitterm_core::stage4_settings::{DeviceShard as _, GLOBAL_SHARD};
        use std::sync::Arc;
        use std::sync::atomic::Ordering;
        let dirs = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let agent = Arc::new(FakeAgent::default());
        agent.shards.lock().unwrap().insert(
            GLOBAL_SHARD.into(),
            (
                3,
                serde_json::json!({"theme": "dark", "selected_workspace": {"workspace_uid": "a"}})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        );
        let path = dirs.1.path().join("layout-w.json");
        let first = live(
            agent.clone(),
            dirs.0.path(),
            dirs.1.path(),
            serde_json::json!({}),
        );
        agent.down.store(true, Ordering::SeqCst);
        first.start();
        let mut store = LayoutStore::presented(path.clone(), first.clone(), Some("ws-w".into()));
        store.regions.bottom_height = 321.;
        store.save_async(&fixture()).unwrap();
        first.stage_global(
            serde_json::json!({"theme": "light", "selected_workspace": {"workspace_uid": "b"}})
                .as_object()
                .unwrap()
                .clone(),
        );
        first.flush_outbox();
        drop(store);
        drop(first);

        // Relaunch, the agent still down: nothing is sent yet.
        let second = live(
            agent.clone(),
            dirs.0.path(),
            dirs.1.path(),
            serde_json::json!({}),
        );
        let mut restored =
            LayoutStore::presented(path.clone(), second.clone(), Some("ws-w".into()));
        assert!(
            restored
                .load(&HashSet::from(["session-11".into()]))
                .unwrap()
                .is_some(),
            "the replayed dock tree"
        );
        assert_eq!(restored.regions.bottom_height, 321.);
        assert_eq!(
            second.global()["selected_workspace"],
            serde_json::json!({"workspace_uid": "b"})
        );
        assert_eq!(second.settings().theme, "light");
        assert!(agent.applied.lock().unwrap().is_empty());
        assert!(!path.exists());
    }
    #[test]
    fn region_settings_round_trip_in_existing_layout_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout.json");
        let mut store = LayoutStore::new(path.clone());
        store.regions = RegionLayout {
            fonts: None,
            chat_font_size: None,
            chat_width: Some(gitterm_core::settings::ChatWidth::Narrow),
            sidebar_width: 492.,
            sidebar_collapsed: true,
            sidebar_mode: SidebarMode::Files,
            session_modes: Default::default(),
            bottom_height: 321.,
            bottom_visible: false,
            bottom_opened: true,
        };
        store.save(&fixture()).unwrap();
        let mut restored = LayoutStore::new(path);
        restored
            .load(&HashSet::from(["session-11".into()]))
            .unwrap();
        assert_eq!(restored.regions, store.regions);
        let legacy = serde_json::to_vec(&fixture()).unwrap();
        std::fs::write(&restored.path, legacy).unwrap();
        restored
            .load(&HashSet::from(["session-11".into()]))
            .unwrap();
        assert_eq!(
            restored.regions,
            RegionLayout {
                bottom_height: 280.,
                bottom_visible: false,
                ..Default::default()
            }
        );
    }
    #[test]
    fn layout_round_trip_preserves_tabs_sizes_and_collapsed_dock() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = LayoutStore::new(dir.path().join("layout.json"));
        assert!(store.load(&HashSet::new()).unwrap().is_none());
        let state = fixture();
        store.save(&state).unwrap();
        assert_eq!(
            store.load(&HashSet::from(["session-11".into()])).unwrap(),
            Some(state)
        );
    }
    #[test]
    fn corrupt_layout_reports_path_and_cannot_be_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout.json");
        for bytes in [
            "{broken",
            r#"{"version":99,"center":{"panel_name":"","children":[],"info":{"panel":null}}}"#,
        ] {
            std::fs::write(&path, bytes).unwrap();
            let mut store = LayoutStore::new(path.clone());
            let error = store.load(&HashSet::new()).unwrap_err();
            assert!(format!("{error:#}").contains(path.to_str().unwrap()));
            assert!(store.save(&fixture()).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes);
        }
    }
    #[test]
    fn reject_unknown_or_duplicate_identity() {
        let mut state = fixture();
        assert!(validate(&state, false).is_ok());
        let leaf = state.bottom_dock.as_ref().unwrap().panel().children[0].clone();
        state.center.children = vec![leaf.clone(), leaf];
        state.center.info = PanelInfo::tabs(0);
        assert!(validate(&state, false).is_err());
    }
    #[test]
    fn unknown_panes_are_dropped_and_layout_remains_saveable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout.json");
        let mut state = fixture();
        let known = PanelState {
            panel_name: PANEL_NAME.into(),
            children: vec![],
            info: PanelInfo::panel(serde_json::json!("session-12")),
        };
        let tabs = state.bottom_dock.as_mut().unwrap().panel().clone();
        let mut tabs = tabs;
        tabs.children.push(known);
        tabs.info = PanelInfo::tabs(1);
        state.bottom_dock = Some(DockState::new(
            tabs,
            DockPlacement::Bottom,
            gpui::px(280.),
            true,
        ));
        std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();

        let mut store = LayoutStore::new(path.clone());
        let mut loaded = store
            .load(&HashSet::from(["session-12".into()]))
            .unwrap()
            .unwrap();
        let bottom = loaded.bottom_dock.as_mut().unwrap().panel();
        assert_eq!(bottom.children.len(), 1);
        assert_eq!(
            bottom.children[0].info,
            PanelInfo::panel(serde_json::json!("session-12"))
        );
        store.save(&loaded).unwrap();
        assert!(serde_json::from_slice::<DockAreaState>(&std::fs::read(path).unwrap()).is_ok());
    }
    #[test]
    fn workspace_layout_keys_are_stable_and_folder_specific() {
        let first = Path::new("/work/one");
        let second = Path::new("/work/two");
        assert_eq!(workspace_layout_key(first), workspace_layout_key(first));
        assert_ne!(workspace_layout_key(first), workspace_layout_key(second));
    }
    #[test]
    fn sample_and_local_layouts_and_local_folders_use_separate_files() {
        let config = tempfile::tempdir().unwrap();
        let first_dir = tempfile::tempdir().unwrap();
        let second_dir = tempfile::tempdir().unwrap();
        let sample_dir = config.path().join("sample");
        let first_key = workspace_layout_key(first_dir.path());
        let second_key = workspace_layout_key(second_dir.path());
        let first_path = workspace_layout_path(config.path(), &first_key);
        let second_path = workspace_layout_path(config.path(), &second_key);
        let sample_path = workspace_layout_path(&sample_dir, "1");

        std::fs::write(config.path().join("layout-1.json"), "legacy").unwrap();
        let first = fixture();
        let mut second = fixture();
        second.bottom_dock = None;
        let known = HashSet::from(["session-11".into()]);
        for (path, state) in [
            (&first_path, &first),
            (&second_path, &second),
            (&sample_path, &first),
        ] {
            let store = LayoutStore::new(path.clone());
            store.save(state).unwrap();
        }

        assert_ne!(first_path, second_path);
        assert_ne!(first_path, sample_path);
        assert_ne!(second_path, sample_path);
        assert_eq!(
            std::fs::read_to_string(config.path().join("layout-1.json")).unwrap(),
            "legacy"
        );

        let mut first_store = LayoutStore::new(first_path);
        let mut second_store = LayoutStore::new(second_path);
        let mut sample_store = LayoutStore::new(sample_path);
        assert!(
            first_store
                .load(&known)
                .unwrap()
                .unwrap()
                .bottom_dock
                .is_some()
        );
        assert!(
            second_store
                .load(&known)
                .unwrap()
                .unwrap()
                .bottom_dock
                .is_none()
        );
        assert!(
            sample_store
                .load(&known)
                .unwrap()
                .unwrap()
                .bottom_dock
                .is_some()
        );
        // Removing the first folder does not change the second folder's key.
        assert_eq!(
            workspace_layout_path(config.path(), &second_key),
            workspace_layout_path(config.path(), &workspace_layout_key(second_dir.path()))
        );
    }
    #[test]
    fn config_is_gpui_specific_and_rejects_v6_and_relative_paths() {
        // Use the concrete macOS namespace; /var is itself a symlink alias.
        let home = tempfile::tempdir_in("/private/tmp").unwrap();
        assert_eq!(
            config_dir(None, home.path()).unwrap(),
            home.path()
                .canonicalize()
                .unwrap()
                .join(".config/gitterm-gpui")
        );
        assert!(config_dir(Some("relative".into()), home.path()).is_err());
        assert!(
            config_dir(
                Some(
                    home.path()
                        .join(".config/gitterm-v6/child")
                        .into_os_string()
                ),
                home.path()
            )
            .is_err()
        );
        #[cfg(unix)]
        {
            let v6 = home.path().join(".config/gitterm-v6");
            std::fs::create_dir_all(&v6).unwrap();
            let alias = home.path().join("alias");
            std::os::unix::fs::symlink(v6, &alias).unwrap();
            assert!(config_dir(Some(alias.join("child").into_os_string()), home.path()).is_err());
        }
    }
}
