//! Change guidelines GitTerm adds to every agent it starts (TRU-174).
//!
//! The text lives in `<shared config dir>/agent-guidelines.md`, seeded from
//! `assets/agent-guidelines.md` the first time it is missing; the user edits
//! that file. `<shared config dir>/agent-guidelines.json` holds the global
//! switch and the repos they are off in; a workspace can switch them off in
//! `workspaces.json` (`guidelines_off`).
//!
//! Each harness gets them through its own instruction channel:
//! - Claude: `--append-system-prompt-file <path>` (claude 2.1.312 names it in
//!   `--help` and reports a missing file as "Append system prompt file not
//!   found").
//! - pi: `--append-system-prompt <path>` (pi 1.0.4: "Append text or file
//!   contents to the system prompt").
//! - Codex: `-c developer_instructions=<TOML string>` (codex-cli 0.164.0
//!   accepts the key under `--strict-config`, which rejects unknown keys).
//! - Antigravity over ACP: `session/new`
//!   `_meta.antigravity.systemPrompt.append` (agy 1.5.11).
//! - OpenCode over ACP: its `instructions` config paths, supplied through
//!   `OPENCODE_CONFIG_CONTENT`.
//! - A remote Claude chat: the desktop sends the text in the remote start;
//!   the agent writes a temporary prompt file for that Claude process.
//!
//! The file is read before every launch: an unreadable one launches the
//! agent without it and is logged. A launch is never blocked.
//!
//! An agent started in a piece of work also gets a short documents note
//! (TRU-191, [`launch_instructions`]) naming the work's docs folder and its
//! decisions repo. It goes in through the same options; for the harnesses
//! that read a file, the guidelines and the note are written together to a
//! per-launch file.
//!
//! Every agent given GitTerm's task tools also gets a short note on
//! starting Codex through them (TRU-212, [`CODEX_TOOLS_NOTE`]), with or
//! without the guidelines and the documents note.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const GUIDELINES_FILE: &str = "agent-guidelines.md";
pub const SETTINGS_FILE: &str = "agent-guidelines.json";
/// The approved text, written to the shared config dir when it is missing.
pub const DEFAULT_GUIDELINES: &str = include_str!("../../../assets/agent-guidelines.md");

fn log(msg: &str) {
    eprintln!("[guidelines] {msg}");
}

fn default_true() -> bool {
    true
}

/// `agent-guidelines.json`. A missing file means on everywhere.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuidelinesSettings {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Absolute directories where agents start without the guidelines.
    #[serde(default)]
    pub off_repos: Vec<String>,
}

impl Default for GuidelinesSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            off_repos: Vec::new(),
        }
    }
}

impl GuidelinesSettings {
    /// Whether `off_repos` holds the repo `dir` belongs to.
    pub fn repo_is_off(&self, dir: &Path) -> bool {
        let dir = repo_key(dir);
        self.off_repos
            .iter()
            .any(|off| dir.starts_with(repo_key(Path::new(off))))
    }

    /// Switch the guidelines off (or back on) for the repo `dir` belongs to.
    /// Switching back on drops every entry that covers it.
    pub fn set_repo_off(&mut self, dir: &Path, off: bool) {
        let key = repo_key(dir);
        if off {
            if !self.repo_is_off(dir) {
                self.off_repos.push(key.to_string_lossy().into_owned());
            }
        } else {
            self.off_repos
                .retain(|entry| !key.starts_with(repo_key(Path::new(entry))));
        }
    }
}

pub fn guidelines_path(config_dir: &Path) -> PathBuf {
    config_dir.join(GUIDELINES_FILE)
}

/// Reads `agent-guidelines.json`. Missing means defaults; an unreadable or
/// invalid file is logged and also means defaults, so a bad edit never
/// switches the guidelines off unnoticed.
pub fn load_settings(config_dir: &Path) -> GuidelinesSettings {
    // Once the agent holds this root's settings, its file is historical.
    if let Some(view) = crate::host_view::current(config_dir) {
        return view.guidelines.clone();
    }
    let path = config_dir.join(SETTINGS_FILE);
    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return GuidelinesSettings::default()
        }
        Err(error) => {
            log(&format!(
                "cannot read {}: {error}; using defaults (on, no exclusions)",
                path.display()
            ));
            return GuidelinesSettings::default();
        }
    };
    serde_json::from_str(&contents).unwrap_or_else(|error| {
        log(&format!(
            "ignoring {}: {error}; using defaults (on, no exclusions)",
            path.display()
        ));
        GuidelinesSettings::default()
    })
}

#[cfg(any(feature = "agent-host", test))]
pub fn save_settings(config_dir: &Path, settings: &GuidelinesSettings) -> Result<(), String> {
    let path = config_dir.join(SETTINGS_FILE);
    let json = serde_json::to_string_pretty(settings)
        .map_err(|error| format!("cannot encode {}: {error}", path.display()))?;
    std::fs::create_dir_all(config_dir)
        .map_err(|error| format!("cannot create {}: {error}", config_dir.display()))?;
    std::fs::write(&path, json).map_err(|error| format!("cannot write {}: {error}", path.display()))
}

/// The guidelines file, written from the shipped default when missing. An
/// existing file is never overwritten.
pub fn ensure_guidelines_file(config_dir: &Path) -> Result<PathBuf, String> {
    let path = guidelines_path(config_dir);
    if path.exists() {
        return Ok(path);
    }
    std::fs::create_dir_all(config_dir)
        .map_err(|error| format!("cannot create {}: {error}", config_dir.display()))?;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut file) => {
            use std::io::Write as _;
            file.write_all(DEFAULT_GUIDELINES.as_bytes())
                .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
            log(&format!(
                "wrote the default guidelines to {}",
                path.display()
            ));
            Ok(path)
        }
        // Another instance wrote it first.
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(path),
        Err(error) => Err(format!("cannot create {}: {error}", path.display())),
    }
}

/// Whether an agent started in `cwd` gets the guidelines: on globally, the
/// repo not excluded, the workspace not switched off.
pub fn applies(settings: &GuidelinesSettings, cwd: &Path, workspace_off: bool) -> bool {
    settings.enabled && !workspace_off && !settings.repo_is_off(cwd)
}

/// The instruction file a harness reads by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstructionFile {
    ClaudeMd,
    AgentsMd,
    Unknown,
}

/// Whether the launch's own checkout supplies the kit rules. Do not use
/// `repo_key`: linked worktrees can have different instruction files.
pub fn repo_provides_guidelines(cwd: &Path, instruction_file: InstructionFile) -> bool {
    let Ok(repo) = git2::Repository::discover(cwd) else {
        return false;
    };
    let Some(root) = repo.workdir() else {
        return false;
    };
    let read = |name: &str| {
        let result = std::fs::read_to_string(root.join(name));
        if let Err(error) = &result {
            if error.kind() != std::io::ErrorKind::NotFound {
                log(&format!(
                    "cannot read {}: {error}; keeping fallback guidelines",
                    root.join(name).display()
                ));
            }
        }
        result
    };
    let agents = match instruction_file {
        // Codex skips an empty AGENTS.override.md and reads AGENTS.md; Pi
        // loads the override even when empty, so it never sees the kit
        // rules. Both share InstructionFile::AgentsMd, so an empty override
        // keeps the fallback.
        // shortcut: Codex gets the fallback on top of kit rules in that
        // case; split Pi from Codex if empty overrides become common.
        InstructionFile::AgentsMd => match read("AGENTS.override.md") {
            Ok(text) if text.trim().is_empty() => return false,
            Ok(text) => Ok(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => read("AGENTS.md"),
            Err(_) => return false,
        },
        InstructionFile::ClaudeMd => read("AGENTS.md"),
        InstructionFile::Unknown => return false,
    };
    if !agents.is_ok_and(|text| text.contains("<!-- agent-kit:begin")) {
        return false;
    }
    match instruction_file {
        InstructionFile::AgentsMd => true,
        InstructionFile::Unknown => false,
        InstructionFile::ClaudeMd => match std::fs::symlink_metadata(root.join("CLAUDE.md")) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            _ => read("CLAUDE.md")
                .is_ok_and(|text| text.lines().any(|line| line.trim() == "@AGENTS.md")),
        },
    }
}

pub use crate::runner_guidelines::Guidelines;

/// The guidelines for an agent starting now in `cwd`, or `None` when the
/// settings switch them off, the repo supplies kit rules, or the file cannot
/// be read (logged with the path and error; the agent starts without them).
pub fn for_launch(
    config_dir: &Path,
    cwd: &Path,
    workspace_off: bool,
    instruction_file: InstructionFile,
) -> Option<Guidelines> {
    if !applies(&load_settings(config_dir), cwd, workspace_off)
        || repo_provides_guidelines(cwd, instruction_file)
    {
        return None;
    }
    let path = match ensure_guidelines_file(config_dir) {
        Ok(path) => path,
        Err(error) => {
            log(&format!("{error}; starting the agent without them"));
            return None;
        }
    };
    match std::fs::read_to_string(&path) {
        Ok(text) if text.trim().is_empty() => {
            log(&format!(
                "{} is empty; starting the agent without guidelines",
                path.display()
            ));
            None
        }
        Ok(text) => Some(Guidelines { path, text }),
        Err(error) => {
            log(&format!(
                "cannot read {}: {error}; starting the agent without them",
                path.display()
            ));
            None
        }
    }
}

/// Where a work workspace's agents keep their documents (TRU-191): its
/// private docs folder in the work's home, and the repo the team's
/// decisions go to, when one is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentPlaces {
    pub workspace_name: String,
    pub repos: Vec<PathBuf>,
    pub docs_dir: PathBuf,
    pub decisions_repo: Option<PathBuf>,
}

/// The document places of an agent starting in a workspace: only a piece
/// of work on this Mac has them. A folder workspace's agents follow the
/// repo's own conventions and are told nothing.
pub fn document_places(
    is_work: bool,
    local: bool,
    home: &Path,
    decisions_repo: Option<&Path>,
    workspace_name: &str,
    repos: &[PathBuf],
) -> Option<DocumentPlaces> {
    (is_work && local).then(|| DocumentPlaces {
        workspace_name: workspace_name.to_string(),
        repos: repos.to_vec(),
        docs_dir: home.join("docs"),
        decisions_repo: decisions_repo.map(Path::to_path_buf),
    })
}

/// The document places of a saved workspace entry (a workspace not open
/// yet): a work entry owns chats; its home is where they start. Iced's
/// `config_document_places` for core's entry type (Iced keeps its own
/// `config::WorkspaceConfig`), which GPUI reads.
pub fn config_document_places<C>(
    cfg: &crate::workspace_config::WorkspaceConfig<C>,
) -> Option<DocumentPlaces> {
    config_places(cfg, !cfg.chats.is_empty(), Path::new(&cfg.dir))
}

fn config_places<C>(
    cfg: &crate::workspace_config::WorkspaceConfig<C>,
    has_docs: bool,
    home: &Path,
) -> Option<DocumentPlaces> {
    let local = matches!(
        cfg.location,
        None | Some(crate::remote::config::WorkspaceLocationConfig::Local { .. })
    ) && cfg.remote_session.is_none();
    document_places(
        has_docs,
        local,
        home,
        cfg.decisions_repo.as_deref().map(Path::new),
        &cfg.name,
        &cfg.repos.iter().map(PathBuf::from).collect::<Vec<_>>(),
    )
}

pub fn saved_chat_documents_note<C>(
    cfg: &crate::workspace_config::WorkspaceConfig<C>,
    tab: &crate::workspace_config::WorkspaceTabConfig,
) -> Option<String> {
    saved_chat_documents_with(cfg, tab, file_status)
}

/// The SessionStart handler checks existence when it renders this context.
pub fn moved_chat_documents_context<C>(
    cfg: &crate::workspace_config::WorkspaceConfig<C>,
    tab: &crate::workspace_config::WorkspaceTabConfig,
) -> Option<String> {
    saved_chat_documents_with(cfg, tab, |_| "status checked at SessionStart")
}

fn saved_chat_documents_with<C>(
    cfg: &crate::workspace_config::WorkspaceConfig<C>,
    tab: &crate::workspace_config::WorkspaceTabConfig,
    status: fn(&Path) -> &'static str,
) -> Option<String> {
    let uid = tab.chat_notes_uid()?;
    let places = config_places(cfg, true, Path::new(cfg.home_dir()))?;
    let previous = tab
        .extra
        .get(crate::workspace_config::WorkspaceTabConfig::PREVIOUS_CHAT_DOCS)
        .and_then(serde_json::Value::as_str);
    Some(chat_documents_with(
        &places,
        uid,
        previous.map(Path::new),
        status,
    ))
}

/// The text appended for `places`, naming both locations as paths.
pub fn documents_note(places: &DocumentPlaces) -> String {
    documents_note_with(places, None, file_status)
}

/// A saved host UID is either a UUID or a legacy GPUI pane identity. Both
/// forms are safe as a single filename on every supported platform.
pub fn chat_notes_path(docs_dir: &Path, session_uid: &str) -> Option<PathBuf> {
    crate::workspace_config::valid_chat_notes_uid(session_uid)
        .then(|| docs_dir.join("chats").join(format!("{session_uid}.md")))
}

pub fn chat_documents_note(
    places: &DocumentPlaces,
    session_uid: &str,
    previous_docs: Option<&Path>,
) -> String {
    chat_documents_with(places, session_uid, previous_docs, file_status)
}

fn chat_documents_with(
    places: &DocumentPlaces,
    session_uid: &str,
    previous_docs: Option<&Path>,
    status: fn(&Path) -> &'static str,
) -> String {
    let Some(path) = chat_notes_path(&places.docs_dir, session_uid) else {
        return documents_note(places);
    };
    let previous = previous_docs
        .and_then(|docs| chat_notes_path(docs, session_uid))
        .filter(|previous| previous != &path);
    documents_note_with(places, Some((&path, previous.as_deref())), status)
}

fn documents_note_with(
    places: &DocumentPlaces,
    chat: Option<(&Path, Option<&Path>)>,
    status: fn(&Path) -> &'static str,
) -> String {
    let docs_description = if chat.is_some() {
        "When the folder above it is a git repo with a remote, GitTerm commits and pushes it there, so keep secrets out of it."
    } else {
        "It is outside the project repos. When the folder above it is a git repo with a remote, GitTerm commits and pushes it there, so keep secrets out of it."
    };
    let mut note = format!(
        "# Documents for this work (added by GitTerm)\n\n\
         - Working notes for this work (status, plans, scratch) go in `{}`. {docs_description}\n",
        places.docs_dir.display()
    );
    note.push_str(&format!(
        "- Workspace: `{}`.\n- Workspace repos: {}.\n",
        places.workspace_name,
        if places.repos.is_empty() {
            "none".to_string()
        } else {
            places
                .repos
                .iter()
                .map(|repo| format!("`{}`", repo.display()))
                .collect::<Vec<_>>()
                .join(", ")
        }
    ));
    match &places.decisions_repo {
        Some(repo) => note.push_str(&format!(
            "- Decisions the team should see go in the decisions repo, `{}`, \
             following that repo's conventions, and land through a merged PR.\n",
            repo.display()
        )),
        None => note.push_str(
            "- No decisions repo is set for this work: put decisions the team \
             should see where the repository you change keeps them, following \
             its conventions, through a PR.\n",
        ),
    }
    note.push_str(
        "- GitTerm's chat shows markdown tables as tables, and they paste into \
         Slack as tables: use a table for items that share several attributes.\n",
    );
    // Last, so the SessionStart hook can re-read it (`workspace_context`).
    let checkpoint = places.docs_dir.join("checkpoint.md");
    match chat {
        Some((path, previous)) => {
            note.push_str(&chat_checkpoint_note(&checkpoint, path, previous, status))
        }
        None => note.push_str(&checkpoint_note(&checkpoint)),
    }
    note
}

pub(crate) const CHECKPOINT_LINE: &str = "- Workspace checkpoint: `";
const CHAT_NOTES_LINE: &str = "- This chat's notes: `";
const PREVIOUS_CHAT_NOTES_LINE: &str = "- Previous notes for this chat: `";

fn file_status(path: &Path) -> &'static str {
    if path.is_file() {
        "exists"
    } else {
        "not written yet"
    }
}

/// The workspace's own checkpoint (TRU-237): repos are shared between
/// workspaces, so a repo's `.agents/checkpoint.md` cannot say whose work it
/// is. Code names the file; the agent only reads and writes it. Its status
/// comes from disk each time, so `/clear` cannot leave it stale.
fn checkpoint_note(resume: &Path) -> String {
    let note = format!(
        "{CHECKPOINT_LINE}{}` ({}). `/checkpoint` writes here and `/resume` \
         reads here, never a repo's `.agents/checkpoint.md`.\n\
         Read it at the start of the chat and after a clear or compaction; resume only this \
         workspace's work; if unsure which work to continue, ask.\n",
        resume.display(),
        file_status(resume)
    );
    note
}

fn chat_checkpoint_note(
    checkpoint: &Path,
    notes: &Path,
    previous: Option<&Path>,
    status: fn(&Path) -> &'static str,
) -> String {
    let mut note = format!(
        "{CHECKPOINT_LINE}{}` ({}). Keep this page short and use it only for standing decisions, the queue, and open PRs shared across chats.\n\
         {CHAT_NOTES_LINE}{}` ({}). `/checkpoint` writes this chat's notes. `/resume` reads them, then the workspace checkpoint. Read both at the start of the chat and after a clear or compaction.\n\
         Rewrite the notes each time without appending. Keep them under 8 KB. Never put passwords or keys in them.\n\
         Start with four lines in this order: `title:`, `status: open` or `status: done`, `next:`, `updated:`. Then use these sections: Asked for, Decisions and limits, Done, Running, Next step, Where to look. Record exactly what each approval covered.\n\
         To see other chats' unfinished work, read the first four lines of each file in `docs/chats/`. Edit another chat's notes only if the user hands that work over.\n",
        checkpoint.display(),
        status(checkpoint),
        notes.display(),
        status(notes),
    );
    if let Some(previous) = previous {
        note.push_str(&format!(
            "{PREVIOUS_CHAT_NOTES_LINE}{}` ({}). Read it if present and carry relevant work into this chat's current notes.\n",
            previous.display(),
            status(previous)
        ));
    }
    note
}

fn context_path<'a>(instructions: &'a str, prefix: &str) -> Option<&'a Path> {
    instructions.lines().find_map(|line| {
        let (path, _) = line.strip_prefix(prefix)?.split_once('`')?;
        Some(Path::new(path))
    })
}

pub(crate) fn chat_context_paths(instructions: &str) -> Option<(&Path, Option<&Path>)> {
    let (_, _, rest) = workspace_section(instructions)?;
    let note = rest.split("\n\n").next()?;
    Some((
        context_path(note, CHAT_NOTES_LINE)?,
        context_path(note, PREVIOUS_CHAT_NOTES_LINE),
    ))
}

const DOCUMENTS_HEADING: &str = "# Documents for this work (added by GitTerm)\n";

/// The workspace section of appended instructions, also supplied by Claude's
/// SessionStart callback after a clear or compaction. The checkpoint status
/// is read from disk on each call, not taken from the text.
pub fn workspace_context(instructions: &str) -> Option<String> {
    let (section, resume, _) = workspace_section(instructions)?;
    if let Some((notes, previous)) = chat_context_paths(instructions) {
        return Some(
            format!(
                "{}{}",
                section,
                chat_checkpoint_note(resume, notes, previous, file_status)
            )
            .trim_end()
            .to_string(),
        );
    }
    let mut context = format!("{}{}", section, checkpoint_note(resume));
    if resume.is_file() {
        context.push_str(&format!(
            "Re-read the workspace checkpoint `{}` now, before continuing: it may have changed since this chat started.\n",
            resume.display()
        ));
    }
    Some(context.trim_end().to_string())
}

/// Identifies the workspace independently of its checkpoint's current contents.
pub fn workspace_checkpoint(instructions: &str) -> Option<&Path> {
    workspace_section(instructions).map(|(_, path, _)| path)
}

fn workspace_section(instructions: &str) -> Option<(&str, &Path, &str)> {
    let start = instructions.find(DOCUMENTS_HEADING)?;
    let section = &instructions[start..];
    // The checkpoint line ends the note's fixed part; parse its path and
    // rebuild the status and re-read instruction from disk.
    let at = section.find(CHECKPOINT_LINE)?;
    let path_start = at + CHECKPOINT_LINE.len();
    let path_end = path_start + section[path_start..].find('`')?;
    let resume = Path::new(&section[path_start..path_end]);
    Some((&section[..at], resume, &section[at..]))
}

#[cfg(feature = "agent-host")]
pub(crate) fn set_workspace_documents(instructions: &mut String, note: &str) {
    if let Some(start) = instructions.find(DOCUMENTS_HEADING) {
        let after_heading = start + DOCUMENTS_HEADING.len();
        let end = instructions[after_heading..]
            .find("\n# ")
            .map_or(instructions.len(), |at| after_heading + at);
        instructions.replace_range(start..end, note);
    } else {
        instructions.truncate(instructions.trim_end().len());
        if !instructions.is_empty() {
            instructions.push_str("\n\n");
        }
        instructions.push_str(note);
    }
}

/// How agents in GitTerm start Codex (TRU-212): through GitTerm's task
/// tools, which GitTerm shows, never `codex exec` in a background shell,
/// which it cannot see.
pub const CODEX_TOOLS_NOTE: &str = "# Starting Codex in GitTerm (added by GitTerm)\n\n\
In GitTerm, start Codex workers with GitTerm's task tools: `delegate_task` for implementation, \
`consult_request` for advice and `review_request` for code review. To work in another repository \
or an existing worktree of this workspace, pass `checkout` (or, for `delegate_task`, `repo` to \
make a new worktree from that repository); pass `time_limit_minutes` and `effort` when the job \
needs them. Do not run `codex exec` in a background shell: GitTerm cannot see those runs, so the \
user cannot follow or stop them.\n\
Check `plan_limits` before starting workers or reviewers.\n";

/// The instructions a launch carries: the guidelines (when they apply),
/// the documents note (when the workspace has places, TRU-191) and, for an
/// agent given GitTerm's task tools (`task_tools`), [`CODEX_TOOLS_NOTE`]
/// (TRU-212), whatever else is or is not there. With a note, the combined
/// text is written once to a file in `launch_dir` (named by its content,
/// so equal launches share one) for the harnesses that read a file. A file
/// that cannot be written is logged and the launch carries the guidelines
/// alone; a launch is never blocked.
#[cfg(any(feature = "agent-host", test))]
pub fn launch_instructions(
    guidelines: Option<Guidelines>,
    places: Option<&DocumentPlaces>,
    task_tools: bool,
    launch_dir: &Path,
) -> Option<Guidelines> {
    launch_with_documents(
        guidelines,
        places.map(documents_note),
        task_tools,
        launch_dir,
    )
}

#[cfg(any(feature = "agent-host", test))]
pub fn launch_with_documents(
    guidelines: Option<Guidelines>,
    documents: Option<String>,
    task_tools: bool,
    launch_dir: &Path,
) -> Option<Guidelines> {
    let mut notes = Vec::new();
    if let Some(documents) = documents {
        notes.push(documents);
    }
    if task_tools {
        notes.push(CODEX_TOOLS_NOTE.to_string());
    }
    if notes.is_empty() {
        return guidelines;
    }
    let mut text = guidelines
        .as_ref()
        .map(|guidelines| guidelines.text.trim_end().to_string())
        .unwrap_or_default();
    for note in notes {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&note);
    }
    match write_launch_file(launch_dir, &text) {
        Ok(path) => Some(Guidelines { path, text }),
        Err(error) => {
            log(&format!(
                "{error}; starting the agent without GitTerm's notes (documents, Codex tools)"
            ));
            guidelines
        }
    }
}

#[cfg(any(feature = "agent-host", test))]
pub fn write_launch_file(launch_dir: &Path, text: &str) -> Result<PathBuf, String> {
    let digest = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    let name: String = digest.as_ref()[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let path = launch_dir.join(format!("agent-instructions-{name}.md"));
    if std::fs::read_to_string(&path).is_ok_and(|existing| existing == text) {
        return Ok(path);
    }
    std::fs::create_dir_all(launch_dir)
        .map_err(|error| format!("cannot create {}: {error}", launch_dir.display()))?;
    let temporary = launch_dir.join(format!(
        ".agent-instructions-{name}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::write(&temporary, text)
        .and_then(|()| std::fs::rename(&temporary, &path))
        .map_err(|error| {
            let _ = std::fs::remove_file(&temporary);
            format!("cannot write {}: {error}", path.display())
        })?;
    Ok(path)
}

/// Claude's options for the control-protocol chat process.
pub fn claude_args(guidelines: &Guidelines) -> Vec<String> {
    vec![
        "--append-system-prompt-file".to_string(),
        guidelines.path.to_string_lossy().into_owned(),
    ]
}

/// pi's options: it reads an existing file given as the value.
pub fn pi_args(guidelines: &Guidelines) -> Vec<String> {
    vec![
        "--append-system-prompt".to_string(),
        guidelines.path.to_string_lossy().into_owned(),
    ]
}

pub use crate::runner_guidelines::{codex_args, codex_config_value};

/// `(executable, its basename, the rest)` of a startup command.
fn split_command(command: &str) -> (&str, &str, &str) {
    let trimmed = command.trim();
    let end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    let (executable, rest) = trimmed.split_at(end);
    let name = executable
        .trim_matches(['\'', '"'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(executable);
    (executable, name, rest)
}

/// The default instruction file read by a supported terminal harness.
pub fn instruction_file_for_command(command: &str) -> InstructionFile {
    match split_command(command).1 {
        "claude" => InstructionFile::ClaudeMd,
        "codex" | "pi" => InstructionFile::AgentsMd,
        _ => InstructionFile::Unknown,
    }
}

/// Whether a terminal startup command starts `claude`, `pi` or `codex`.
pub fn starts_a_harness(command: &str) -> bool {
    matches!(split_command(command).1, "claude" | "pi" | "codex")
}

/// A terminal startup command with the guidelines added right after the
/// executable, for `claude`, `pi` and `codex` launches; any other command,
/// or one that already passes the option, is returned unchanged.
pub fn configure_terminal_command(command: &str, guidelines: &Guidelines) -> String {
    let (executable, name, rest) = split_command(command);
    let path = guidelines.path.to_string_lossy();
    let added = match name {
        "claude" if !rest.contains("--append-system-prompt") => {
            format!("--append-system-prompt-file {}", shell_word(&path))
        }
        "pi" if !rest.contains("--append-system-prompt") => {
            format!("--append-system-prompt {}", shell_word(&path))
        }
        "codex" if !rest.contains("developer_instructions") => {
            format!("-c {}", shell_word(&codex_config_value(guidelines)))
        }
        _ => return command.to_string(),
    };
    format!("{executable} {added}{rest}")
}

/// `value` as one POSIX shell word: bare when it holds only safe characters,
/// otherwise single-quoted.
/// `value` as one POSIX shell word: as is when it is plainly safe, else
/// single-quoted.
pub(crate) use crate::workers::shell_word;

pub use crate::workspace_config::fold_worktree_checkout_path as repo_key;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composition_bytes_and_reused_launch_file_are_stable() {
        let launch = tempfile::tempdir().unwrap();
        let original = Guidelines {
            path: launch.path().join("original.md"),
            text: "Keep the supplied rules.  \n\n".into(),
        };
        let combined =
            launch_instructions(Some(original.clone()), None, true, launch.path()).unwrap();
        let expected = format!("Keep the supplied rules.\n\n{CODEX_TOOLS_NOTE}");
        assert_eq!(combined.text.as_bytes(), expected.as_bytes());
        assert_eq!(std::fs::read(&combined.path).unwrap(), expected.as_bytes());
        assert_eq!(
            launch_instructions(Some(original.clone()), None, true, launch.path()),
            Some(combined)
        );
        assert_eq!(
            launch_instructions(Some(original.clone()), None, false, launch.path()),
            Some(original)
        );
        assert_eq!(std::fs::read_dir(launch.path()).unwrap().count(), 1);
    }

    /// `<root>/main` with a `.git` dir and a linked worktree at
    /// `<root>/wt`, laid out the way `git worktree add` writes them.
    fn repo_with_worktree(root: &Path) -> (PathBuf, PathBuf) {
        let main = root.join("main");
        let admin = main.join(".git").join("worktrees").join("wt");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::create_dir_all(main.join("src")).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        let wt = root.join("wt");
        std::fs::create_dir_all(wt.join("src")).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        (
            std::fs::canonicalize(main).unwrap(),
            std::fs::canonicalize(wt).unwrap(),
        )
    }

    #[test]
    fn missing_settings_file_means_on_everywhere() {
        let dir = tempfile::tempdir().unwrap();
        let settings = load_settings(dir.path());
        assert_eq!(settings, GuidelinesSettings::default());
        assert!(applies(&settings, dir.path(), false));
    }

    #[test]
    fn invalid_settings_file_falls_back_to_on() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(SETTINGS_FILE), "not json").unwrap();
        assert_eq!(load_settings(dir.path()), GuidelinesSettings::default());
        // A partial file keeps the defaults for what it leaves out.
        std::fs::write(dir.path().join(SETTINGS_FILE), r#"{"off_repos":[]}"#).unwrap();
        assert!(load_settings(dir.path()).enabled);
    }

    #[test]
    fn global_off_and_workspace_off_switch_them_off() {
        let dir = tempfile::tempdir().unwrap();
        let off = GuidelinesSettings {
            enabled: false,
            off_repos: Vec::new(),
        };
        assert!(!applies(&off, dir.path(), false));
        assert!(!applies(&GuidelinesSettings::default(), dir.path(), true));
    }

    #[test]
    fn excluded_repo_covers_its_worktrees_and_subdirectories() {
        let root = tempfile::tempdir().unwrap();
        let (main, wt) = repo_with_worktree(root.path());
        let other = root.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        let settings = GuidelinesSettings {
            enabled: true,
            off_repos: vec![main.to_string_lossy().into_owned()],
        };
        assert!(!applies(&settings, &main, false));
        assert!(!applies(&settings, &main.join("src"), false));
        assert!(!applies(&settings, &wt, false));
        assert!(!applies(&settings, &wt.join("src"), false));
        assert!(applies(&settings, &other, false));
        // A worktree entry means its main repo.
        let by_worktree = GuidelinesSettings {
            enabled: true,
            off_repos: vec![wt.to_string_lossy().into_owned()],
        };
        assert!(!applies(&by_worktree, &main, false));
    }

    #[test]
    fn excluded_repo_matches_a_non_canonical_spelling() {
        let root = tempfile::tempdir().unwrap();
        let (main, _) = repo_with_worktree(root.path());
        let spelled = main.join("src").join("..");
        let settings = GuidelinesSettings {
            enabled: true,
            off_repos: vec![spelled.to_string_lossy().into_owned()],
        };
        assert!(settings.repo_is_off(&main.join("src")));
    }

    #[test]
    fn set_repo_off_stores_the_main_repo_and_toggles_back() {
        let root = tempfile::tempdir().unwrap();
        let (main, wt) = repo_with_worktree(root.path());
        let mut settings = GuidelinesSettings::default();
        settings.set_repo_off(&wt, true);
        assert_eq!(
            settings.off_repos,
            vec![main.to_string_lossy().into_owned()]
        );
        settings.set_repo_off(&main, true);
        assert_eq!(settings.off_repos.len(), 1);
        settings.set_repo_off(&wt, false);
        assert!(settings.off_repos.is_empty());
    }

    #[test]
    fn default_file_is_created_once_and_never_overwritten() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("config");
        let path = ensure_guidelines_file(&dir).unwrap();
        assert_eq!(path, dir.join(GUIDELINES_FILE));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), DEFAULT_GUIDELINES);
        assert!(!DEFAULT_GUIDELINES.contains("## Documents"));
        std::fs::write(&path, "edited").unwrap();
        ensure_guidelines_file(&dir).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "edited");
    }

    #[test]
    fn for_launch_reads_the_file_and_honours_the_settings() {
        let dir = tempfile::tempdir().unwrap();
        let launch = for_launch(dir.path(), dir.path(), false, InstructionFile::Unknown).unwrap();
        assert_eq!(launch.text, DEFAULT_GUIDELINES);
        assert!(for_launch(dir.path(), dir.path(), true, InstructionFile::Unknown).is_none());
        save_settings(
            dir.path(),
            &GuidelinesSettings {
                enabled: false,
                off_repos: Vec::new(),
            },
        )
        .unwrap();
        assert!(for_launch(dir.path(), dir.path(), false, InstructionFile::Unknown).is_none());
    }

    #[test]
    fn regression_agents_override_decides_whether_fallback_is_needed() {
        for (agents, override_text, skip) in [
            (Some("<!-- agent-kit:begin -->"), "Other rules", false),
            (Some("Other rules"), "<!-- agent-kit:begin -->", true),
            (None, "<!-- agent-kit:begin -->", true),
            (Some("<!-- agent-kit:begin -->"), "", false),
            (Some("<!-- agent-kit:begin -->"), " \n\t", false),
            (Some("Other rules"), "", false),
        ] {
            let fixture = tempfile::tempdir().unwrap();
            let repo = fixture.path().join("repo");
            git2::Repository::init(&repo).unwrap();
            if let Some(text) = agents {
                std::fs::write(repo.join("AGENTS.md"), text).unwrap();
            }
            std::fs::write(repo.join("AGENTS.override.md"), override_text).unwrap();
            for command in ["codex", "pi"] {
                assert_eq!(
                    for_launch(
                        &fixture.path().join("config"),
                        &repo,
                        false,
                        instruction_file_for_command(command),
                    )
                    .is_none(),
                    skip,
                    "command={command}, agents={agents:?}, override={override_text:?}"
                );
            }
            // Claude's AGENTS.md import does not use the Codex/Pi override.
            assert_eq!(
                repo_provides_guidelines(&repo, InstructionFile::ClaudeMd),
                agents.is_some_and(|text| text.contains("<!-- agent-kit:begin"))
            );
        }

        let fixture = tempfile::tempdir().unwrap();
        let repo = fixture.path().join("repo");
        git2::Repository::init(&repo).unwrap();
        std::fs::write(repo.join("AGENTS.md"), "<!-- agent-kit:begin -->").unwrap();
        std::fs::create_dir(repo.join("AGENTS.override.md")).unwrap();
        assert!(for_launch(
            &fixture.path().join("config"),
            &repo,
            false,
            InstructionFile::AgentsMd,
        )
        .is_some());
    }

    #[test]
    fn kit_detection_keeps_workspace_notes_for_every_launch() {
        for (git, marker, claude_file, instruction_file, skip) in [
            (
                true,
                true,
                Some("@AGENTS.md\n"),
                InstructionFile::ClaudeMd,
                true,
            ),
            (true, true, None, InstructionFile::ClaudeMd, true),
            (
                true,
                false,
                Some("@AGENTS.md\n"),
                InstructionFile::ClaudeMd,
                false,
            ),
            (
                true,
                true,
                Some("Read AGENTS.md\n"),
                InstructionFile::ClaudeMd,
                false,
            ),
            (
                true,
                true,
                Some("# @AGENTS.md\n"),
                InstructionFile::ClaudeMd,
                false,
            ),
            (
                true,
                true,
                Some("Read AGENTS.md\n"),
                InstructionFile::AgentsMd,
                true,
            ),
            (true, true, None, InstructionFile::AgentsMd, true),
            (true, true, None, InstructionFile::Unknown, false),
            (
                false,
                true,
                Some("@AGENTS.md\n"),
                InstructionFile::ClaudeMd,
                false,
            ),
        ] {
            let fixture = tempfile::tempdir().unwrap();
            let repo = fixture.path().join("repo");
            let cwd = repo.join("src");
            std::fs::create_dir_all(&cwd).unwrap();
            if git {
                git2::Repository::init(&repo).unwrap();
            }
            std::fs::write(
                repo.join("AGENTS.md"),
                if marker {
                    "<!-- agent-kit:begin guidelines -->\nKit rules\n<!-- agent-kit:end -->\n"
                } else {
                    "Repository rules\n"
                },
            )
            .unwrap();
            if let Some(text) = claude_file {
                std::fs::write(repo.join("CLAUDE.md"), text).unwrap();
            }
            // Only the top-level marker decides, even from a subfolder.
            std::fs::write(cwd.join("AGENTS.md"), "<!-- agent-kit:begin -->").unwrap();
            let config = fixture.path().join("config");
            let guidelines = for_launch(&config, &cwd, false, instruction_file);
            assert_eq!(
                guidelines.is_none(),
                skip,
                "git={git}, marker={marker}, claude_file={claude_file:?}, instruction_file={instruction_file:?}"
            );
            let places = document_places(
                true,
                true,
                &fixture.path().join("work"),
                None,
                "Example work",
                &[repo],
            )
            .unwrap();
            let launch = launch_instructions(
                guidelines,
                Some(&places),
                true,
                &fixture.path().join("launch"),
            )
            .unwrap();
            assert_eq!(launch.text.contains("# Change guidelines"), !skip);
            assert!(launch.text.contains("# Documents for this work"));
            assert!(launch.text.contains("- Workspace: `Example work`"));
            assert!(launch.text.contains(&format!(
                "- Workspace checkpoint: `{}`",
                places.docs_dir.join("checkpoint.md").display()
            )));
            assert!(launch.text.contains(CODEX_TOOLS_NOTE));
            let refreshed = workspace_context(&launch.text).unwrap();
            assert!(refreshed.contains("Workspace checkpoint:"));
            assert!(!refreshed.contains("Change guidelines"));
            assert!(!refreshed.contains("Starting Codex"));
        }
    }

    #[test]
    fn unreadable_or_empty_file_launches_without_them() {
        let dir = tempfile::tempdir().unwrap();
        // A directory where the file should be cannot be read as text.
        std::fs::create_dir_all(dir.path().join(GUIDELINES_FILE)).unwrap();
        assert!(for_launch(dir.path(), dir.path(), false, InstructionFile::Unknown).is_none());
        let empty = tempfile::tempdir().unwrap();
        std::fs::write(empty.path().join(GUIDELINES_FILE), "  \n").unwrap();
        assert!(for_launch(empty.path(), empty.path(), false, InstructionFile::Unknown).is_none());
    }

    #[test]
    fn workspace_identity_names_only_its_existing_resume_file() {
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path().join("example-work");
        let repos = vec![
            PathBuf::from("/code/example-api"),
            PathBuf::from("/code/example-web"),
        ];
        let places = document_places(true, true, &home, None, "Example workspace", &repos).unwrap();
        let missing = documents_note(&places);
        assert!(missing.contains("Workspace: `Example workspace`"));
        assert!(missing.contains("`/code/example-api`, `/code/example-web`"));
        assert!(missing
            .contains("resume only this workspace's work; if unsure which work to continue, ask."));
        let checkpoint = places.docs_dir.join("checkpoint.md");
        assert!(missing.contains(&format!(
            "Workspace checkpoint: `{}` (not written yet)",
            checkpoint.display()
        )));
        assert!(
            missing.contains("Read it at the start of the chat and after a clear or compaction")
        );
        assert!(missing.contains("never a repo's `.agents/checkpoint.md`"));
        assert!(missing.contains("It is outside the project repos. When the folder above it is a git repo with a remote, GitTerm commits and pushes it there, so keep secrets out of it."));
        std::fs::create_dir_all(&places.docs_dir).unwrap();
        let marker = "UNIQUE_CHECKPOINT_MARKER_TRU259";
        std::fs::write(&checkpoint, marker).unwrap();
        let note = documents_note(&places);
        assert!(note.contains(&format!(
            "Workspace checkpoint: `{}` (exists)",
            checkpoint.display()
        )));
        assert!(!note.contains(marker));
        let launch =
            launch_instructions(Some(sample()), Some(&places), true, fixture.path()).unwrap();
        assert!(launch.text.contains(&checkpoint.display().to_string()));
        assert!(!launch.text.contains(marker));
        let context = workspace_context(&launch.text).unwrap();
        assert!(context.contains(&checkpoint.display().to_string()));
        assert!(!context.contains(marker));
        assert!(context.contains(&format!("Re-read the workspace checkpoint `{}` now, before continuing: it may have changed since this chat started.", checkpoint.display())));
        assert!(!context.contains("Starting Codex"));
        assert_eq!(workspace_context("Other instructions"), None);

        // The checkpoint status and hook instruction follow disk changes.
        std::fs::remove_file(&checkpoint).unwrap();
        let context = workspace_context(&launch.text).unwrap();
        assert!(context.contains("(not written yet)"), "{context}");
        assert!(!context.contains("Re-read the workspace checkpoint"));
        let launch =
            launch_instructions(Some(sample()), Some(&places), true, fixture.path()).unwrap();
        assert!(launch.text.contains("(not written yet)"));
        std::fs::write(&checkpoint, marker).unwrap();
        let context = workspace_context(&launch.text).unwrap();
        assert!(context.contains("(exists)"), "{context}");
        assert!(context.contains("Re-read the workspace checkpoint"));
        assert!(!context.contains(marker));
    }

    #[test]
    fn work_launches_name_the_docs_folder_and_the_decisions_repo() {
        let home = Path::new("/work/example-work");
        let repo = Path::new("/code/team-decisions");
        let places = document_places(
            true,
            true,
            home,
            Some(repo),
            "Example work",
            &[repo.to_path_buf()],
        )
        .unwrap();
        let launch = tempfile::tempdir().unwrap();
        let combined =
            launch_instructions(Some(sample()), Some(&places), false, launch.path()).unwrap();
        assert!(combined.text.starts_with("Say \"why\"."));
        assert!(combined.text.contains("`/work/example-work/docs`"));
        assert!(combined.text.contains("`/code/team-decisions`"));
        assert!(combined.text.contains("merged PR"));
        // Claude and pi read the file; it holds the same text, and Codex
        // gets the text itself.
        assert!(combined.path.starts_with(launch.path()));
        assert_eq!(
            std::fs::read_to_string(&combined.path).unwrap(),
            combined.text
        );
        assert!(codex_config_value(&combined).contains("example-work/docs"));
        // Equal launches share the file.
        let again =
            launch_instructions(Some(sample()), Some(&places), false, launch.path()).unwrap();
        assert_eq!(again.path, combined.path);

        // Without a decisions repo it says so; with the guidelines off the
        // note still goes in, alone.
        let no_repo = document_places(true, true, home, None, "Example work", &[]).unwrap();
        let alone = launch_instructions(None, Some(&no_repo), false, launch.path()).unwrap();
        assert!(alone.text.starts_with("# Documents for this work"));
        assert!(alone.text.contains("`/work/example-work/docs`"));
        assert!(alone.text.contains("No decisions repo is set"));
    }

    #[test]
    fn agents_with_task_tools_get_the_codex_tools_note_whatever_else_they_get() {
        for word in [
            "delegate_task",
            "consult_request",
            "review_request",
            "`checkout`",
            "`repo`",
            "time_limit_minutes",
            "effort",
            "codex exec",
            "plan_limits",
        ] {
            assert!(CODEX_TOOLS_NOTE.contains(word), "{word}");
        }
        let launch = tempfile::tempdir().unwrap();
        let places =
            document_places(true, true, Path::new("/work/w"), None, "Example work", &[]).unwrap();

        // Guidelines only, nothing else appended (the coordinator chat of
        // 2026-11-04 had only these): the note follows them.
        let guidelines_only =
            launch_instructions(Some(sample()), None, true, launch.path()).unwrap();
        assert!(guidelines_only.text.starts_with("Say \"why\"."));
        assert!(guidelines_only.text.ends_with(CODEX_TOOLS_NOTE));
        assert!(!guidelines_only.text.contains("# Documents for this work"));
        assert!(guidelines_only.path.starts_with(launch.path()));
        assert_eq!(
            std::fs::read_to_string(&guidelines_only.path).unwrap(),
            guidelines_only.text
        );
        assert!(codex_config_value(&guidelines_only).contains("delegate_task"));

        // Nothing else at all (guidelines off, no documents): the note alone.
        let alone = launch_instructions(None, None, true, launch.path()).unwrap();
        assert_eq!(alone.text, CODEX_TOOLS_NOTE);
        assert_eq!(
            std::fs::read_to_string(&alone.path).unwrap(),
            CODEX_TOOLS_NOTE
        );

        // Everything: guidelines, documents, then the note.
        let all = launch_instructions(Some(sample()), Some(&places), true, launch.path()).unwrap();
        let docs = all.text.find("# Documents for this work").unwrap();
        let codex = all.text.find("# Starting Codex in GitTerm").unwrap();
        assert!(all.text.starts_with("Say \"why\".") && docs < codex);
        assert!(all.text.ends_with(CODEX_TOOLS_NOTE));

        // One file per launch: no half-composed file is left beside it.
        let names: Vec<String> = std::fs::read_dir(launch.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 3, "{names:?}");

        // Without the task tools there is no note.
        let without =
            launch_instructions(Some(sample()), Some(&places), false, launch.path()).unwrap();
        assert!(!without.text.contains("Starting Codex"));
        assert_eq!(launch_instructions(None, None, false, launch.path()), None);
    }

    #[test]
    fn saved_work_entry_has_document_places() {
        let mut cfg: crate::workspace_config::WorkspaceConfig =
            serde_json::from_value(serde_json::json!({
                "name": "Example work", "abbrev": "EW", "dir": "/work/w",
                "color": "blue", "tabs": [], "repos": ["/code/api"],
                "decisions_repo": "/code/api"
            }))
            .unwrap();
        // No chats: a folder workspace, told nothing.
        assert_eq!(config_document_places(&cfg), None);
        cfg.chats = vec!["chat".into()];
        let places = config_document_places(&cfg).unwrap();
        assert_eq!(places.docs_dir, Path::new("/work/w/docs"));
        assert_eq!(places.repos, [PathBuf::from("/code/api")]);
        assert_eq!(places.decisions_repo, Some(PathBuf::from("/code/api")));
        assert_eq!(places.workspace_name, "Example work");
        cfg.location = Some(
            crate::remote::config::WorkspaceLocationConfig::RemoteAgent {
                remote_id: "remote".into(),
                workspace_id: "w".into(),
                root: "/work/w".into(),
            },
        );
        assert_eq!(config_document_places(&cfg), None);
    }

    #[test]
    fn saved_chat_documents_follow_the_tab_and_refresh_file_status() {
        use crate::workspace_config::{ChatWorkspaceEdit, WorkspaceTarget, WorkspacesFile};
        use serde_json::json;

        let fixture = tempfile::tempdir().unwrap();
        let first = fixture.path().join("first");
        let second = fixture.path().join("second");
        let uid = "10000000-0000-4000-8000-000000000001";
        let other_uid = "gpui-42-1";
        let mut catalog: WorkspacesFile = serde_json::from_value(json!({"active_workspace": 0, "workspaces": [
            {"name": "First", "abbrev": "F", "dir": first, "color": "blue", "chats": ["provider"], "tabs": [
                {"dir": first, "tab_kind": "agent", "session_uid": uid, "chat_session_id": "provider", "agent_config": {"backend": "claude", "model": "default"}},
                {"dir": first, "tab_kind": "agent", "session_uid": other_uid, "chat_session_id": "other", "agent_config": {"backend": "claude", "model": "default"}}
            ]},
            {"name": "Second", "abbrev": "S", "dir": second, "color": "green", "tabs": []}
        ]})).unwrap();
        let first_docs = first.join("docs");
        let second_docs = second.join("docs");
        let first_notes = chat_notes_path(&first_docs, uid).unwrap();
        let second_notes = chat_notes_path(&second_docs, uid).unwrap();
        let first_row = &catalog.workspaces[0];
        let current = |row: &crate::workspace_config::WorkspaceConfig| {
            let tab = row
                .tabs
                .iter()
                .find(|tab| tab.session_uid.as_deref() == Some(uid))
                .unwrap();
            saved_chat_documents_note(row, tab).unwrap()
        };
        let startup = current(first_row);
        assert_eq!(
            chat_context_paths(&startup),
            Some((first_notes.as_path(), None))
        );
        assert!(startup.contains(&format!(
            "{CHAT_NOTES_LINE}{}` (not written yet)",
            first_notes.display()
        )));
        assert!(saved_chat_documents_note(first_row, &first_row.tabs[1])
            .unwrap()
            .contains(&format!("/chats/{other_uid}.md`")));
        let mut worker = first_row.tabs[1].clone();
        worker.task_session_id = Some("worker-session".into());
        assert_eq!(saved_chat_documents_note(first_row, &worker), None);
        let mut terminal = first_row.tabs[1].clone();
        terminal.agent_config = None;
        assert_eq!(saved_chat_documents_note(first_row, &terminal), None);
        let mut unsaved = first_row.tabs[1].clone();
        unsaved.session_uid = None;
        assert_eq!(saved_chat_documents_note(first_row, &unsaved), None);
        assert!(!first_docs.exists());
        std::fs::create_dir_all(first_notes.parent().unwrap()).unwrap();
        std::fs::write(&first_notes, "first workspace notes").unwrap();
        let refreshed = workspace_context(&startup).unwrap();
        assert!(refreshed.contains(&format!(
            "{CHAT_NOTES_LINE}{}` (exists)",
            first_notes.display()
        )));
        assert!(!refreshed.contains("first workspace notes"));

        for (target, current_notes, previous_notes) in [
            (1, &second_notes, &first_notes),
            (0, &first_notes, &second_notes),
        ] {
            catalog
                .chat_workspace(ChatWorkspaceEdit::Add {
                    root: "provider".into(),
                    chat: "provider".into(),
                    target: WorkspaceTarget::of(&catalog.workspaces[target]),
                })
                .unwrap();
            // The move and its provenance survive serialization, independently
            // of the provider ID or whether a process is attached.
            catalog = serde_json::from_slice(&serde_json::to_vec(&catalog).unwrap()).unwrap();
            let instructions = current(&catalog.workspaces[target]);
            assert_eq!(
                chat_context_paths(&instructions),
                Some((current_notes.as_path(), Some(previous_notes.as_path())))
            );
            assert_eq!(
                chat_context_paths(&workspace_context(&instructions).unwrap()),
                chat_context_paths(&instructions)
            );
            assert_eq!(
                std::fs::read_to_string(&first_notes).unwrap(),
                "first workspace notes"
            );
            assert!(!second_docs.exists());
        }
    }

    #[test]
    fn unsafe_or_missing_chat_uid_preserves_the_existing_documents_note() {
        let places =
            document_places(true, true, Path::new("/work/example"), None, "Example", &[]).unwrap();
        let prior = documents_note(&places);
        for uid in [
            "",
            "..",
            "../escape",
            "a/b",
            "a\\b",
            "C:stream",
            "name`\n",
            "CON",
            "provider-id",
            "urn:uuid:10000000-0000-4000-8000-000000000001",
        ] {
            assert_eq!(chat_notes_path(&places.docs_dir, uid), None, "{uid:?}");
            assert_eq!(chat_documents_note(&places, uid, None), prior, "{uid:?}");
        }
    }

    #[test]
    fn folder_and_remote_workspaces_get_no_documents_note() {
        let home = Path::new("/code/api");
        assert_eq!(
            document_places(false, true, home, None, "Example work", &[]),
            None
        );
        assert_eq!(
            document_places(true, false, home, None, "Example work", &[]),
            None
        );
        let launch = tempfile::tempdir().unwrap();
        assert_eq!(
            launch_instructions(Some(sample()), None, false, launch.path()),
            Some(sample())
        );
        assert_eq!(launch_instructions(None, None, false, launch.path()), None);
        assert_eq!(std::fs::read_dir(launch.path()).unwrap().count(), 0);
    }

    fn sample() -> Guidelines {
        Guidelines {
            path: PathBuf::from("/cfg/agent-guidelines.md"),
            text: "Say \"why\".\nIt's C:\\path.\n".to_string(),
        }
    }

    #[test]
    fn harness_args() {
        let g = sample();
        assert_eq!(
            claude_args(&g),
            ["--append-system-prompt-file", "/cfg/agent-guidelines.md"]
        );
        assert_eq!(
            pi_args(&g),
            ["--append-system-prompt", "/cfg/agent-guidelines.md"]
        );
        assert_eq!(
            codex_args(&g),
            [
                "-c",
                r#"developer_instructions="Say \"why\".\nIt's C:\\path.\n""#
            ]
        );
    }

    #[test]
    fn terminal_commands_get_the_option_after_the_executable() {
        let g = sample();
        assert_eq!(
            configure_terminal_command("claude --resume abc", &g),
            "claude --append-system-prompt-file /cfg/agent-guidelines.md --resume abc"
        );
        assert_eq!(
            configure_terminal_command("/usr/local/bin/pi", &g),
            "/usr/local/bin/pi --append-system-prompt /cfg/agent-guidelines.md"
        );
        assert_eq!(
            configure_terminal_command("codex -m gpt 'brief'", &g),
            r#"codex -c 'developer_instructions="Say \"why\".\nIt'\''s C:\\path.\n"' -m gpt 'brief'"#
        );
        let spaced = Guidelines {
            path: PathBuf::from("/My Config/agent-guidelines.md"),
            ..sample()
        };
        assert_eq!(
            configure_terminal_command("claude", &spaced),
            "claude --append-system-prompt-file '/My Config/agent-guidelines.md'"
        );
        assert_eq!(
            instruction_file_for_command("/opt/bin/claude --resume abc"),
            InstructionFile::ClaudeMd
        );
        assert_eq!(
            instruction_file_for_command("codex"),
            InstructionFile::AgentsMd
        );
        assert!(starts_a_harness("/opt/bin/codex resume"));
        assert!(!starts_a_harness("zsh"));
        for unchanged in [
            "zsh",
            "agy",
            "claude --append-system-prompt-file /x.md",
            "codex -c developer_instructions=\"x\"",
        ] {
            assert_eq!(configure_terminal_command(unchanged, &g), unchanged);
        }
    }
}
