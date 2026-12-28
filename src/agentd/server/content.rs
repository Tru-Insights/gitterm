//! Stage 8 content admission. Requests select a host workspace and one of
//! its grants. Only the legacy protocol accepts absolute requested paths.
#![allow(clippy::result_large_err)] // Tonic's RPC contract returns Status by value.

use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::File,
    io::{self, BufRead, BufReader, Read},
    ops::ControlFlow,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

use gitterm_core::{
    agent_config::{AgentConfig, ConfigScope, SECTIONS},
    plans::{extract_title, heading_title, is_safe_relative_md_path},
    workspace_config::document_roots,
};
use tokio_util::sync::CancellationToken;
use tonic::Status;

use super::{
    canonical_dir,
    content_fd::{self as fd, Kind, Opened, Root},
    GitTermAgentService, WorkspaceConfig, PICKER_WORKSPACE, READ_FILE_CHUNK_BYTES,
};
use crate::agentd::{
    protocol::v6::{
        ContentDocument, DirEntry, EnsureGuidelinesRequest, FileSignature, GuidelinesKind,
        ListDirRequest, ListDirResponse, ListDocumentsResponse, ListProviderConfigRequest,
        ListProviderConfigResponse, ProviderConfigEntry, ReadFileChunk, ReadFileRequest,
    },
    stage4::connection_credentials::is_private_service_path,
};

type Result<T> = std::result::Result<T, Status>;

pub(super) const CAPABILITY: &str = "content_v1";

pub(super) fn is_document_read(request: &ReadFileRequest) -> bool {
    !request.workspace_uid.is_empty()
        && matches!(request.root_id.as_str(), "plans" | "docs")
        && gitterm_core::plans::is_safe_relative_md_path(&request.relative_path)
}

fn grant_denied() -> Status {
    Status::permission_denied("content root is outside this workspace's grants")
}

fn relative(path: &str, allow_root: bool) -> Result<&Path> {
    if path.is_empty() && allow_root {
        return Ok(Path::new(path));
    }
    if path
        .split('/')
        .any(|component| component.is_empty() || component == "..")
    {
        return Err(Status::invalid_argument(
            "expected a relative path without empty or parent components",
        ));
    }
    Ok(Path::new(path))
}

fn canonical_file(path: &Path) -> Result<PathBuf> {
    path.canonicalize()
        .map_err(|error| Status::not_found(format!("could not resolve path: {error}")))
}

fn directory_grant(path: &Path) -> Result<Root> {
    Root::open(canonical_dir(&path.to_string_lossy(), "root")?)
}

fn named_file_grant(path: &Path, checkout: Option<&Path>) -> Result<Opened> {
    let target = canonical_file(path)?;
    let boundary = checkout.map(directory_grant).transpose()?;
    fd::open_named_file(target, boundary.as_ref())
}

impl GitTermAgentService {
    fn content_workspace(&self, uid: &str) -> Result<WorkspaceConfig<String>> {
        if uid.is_empty() {
            return Err(Status::invalid_argument("workspace_uid must not be empty"));
        }
        if self.preview_session.is_some() {
            return self.admitted_workspace(|row| row.workspace_uid.as_deref() == Some(uid));
        }
        use crate::agentd::workspace_catalog::{admission, rpc::status};
        let snapshot = self
            .workspace_catalog()?
            .writer()
            .snapshot()
            .map_err(status)?;
        admission::workspace(&snapshot, &snapshot.catalog_id, uid).map_err(status)
    }

    fn content_directory_grant(
        &self,
        workspace: &WorkspaceConfig<String>,
        root_id: &str,
    ) -> Result<Root> {
        let root = Path::new(&workspace.dir);
        let path = match root_id {
            "workspace" => root.to_owned(),
            "plans" => document_roots(root).0,
            "docs" => document_roots(root).1,
            id => {
                if let Some(repo) = id.strip_prefix("repo:") {
                    let configured = workspace.repos.iter().find(|path| {
                        path.as_str() == repo || gitterm_core::content::repo_content_id(path) == id
                    });
                    PathBuf::from(configured.ok_or_else(grant_denied)?)
                } else if let Some(task) = id.strip_prefix("task:") {
                    let owner = self.task_host().ok_or_else(grant_denied)?;
                    owner
                        .content_task_checkout(task, workspace, |repository| {
                            // A duplicate cannot prove which workspace owns a legacy task.
                            self.local_workspaces().map_or(true, |rows| {
                                rows.iter().any(|row| {
                                    row.workspace_uid != workspace.workspace_uid
                                        && row.name == workspace.name
                                        && Self::checkout_grants(row).contains(repository)
                                })
                            })
                        })
                        .ok_or_else(grant_denied)?
                } else {
                    return Err(grant_denied());
                }
            }
        };
        directory_grant(&path)
    }

    fn content_file_grant(
        &self,
        workspace: &WorkspaceConfig<String>,
        root_id: &str,
        name: &Path,
        provider_checkout_id: &str,
    ) -> Result<Opened> {
        let guidelines = gitterm_core::guidelines::guidelines_path;
        let (path, checkout) = match root_id {
            "guidelines" => (guidelines(self.workspace_config_root()?), None),
            "workspace-guidelines" => {
                let workspace = Path::new(&workspace.dir);
                (guidelines(workspace), Some(workspace.to_owned()))
            }
            _ => {
                let path = root_id.strip_prefix("provider:").ok_or_else(grant_denied)?;
                self.provider_file_grant(workspace, Path::new(path), provider_checkout_id)?
            }
        };
        if Some(name.as_os_str()) != path.file_name() {
            return Err(grant_denied());
        }
        named_file_grant(&path, checkout.as_deref())
    }

    fn provider_file_grant(
        &self,
        workspace: &WorkspaceConfig<String>,
        request: &Path,
        provider_checkout_id: &str,
    ) -> Result<(PathBuf, Option<PathBuf>)> {
        let home = self
            .transcript_home()
            .ok_or_else(grant_denied)?
            .join(".claude");
        if !provider_checkout_id.is_empty() {
            let checkout = self
                .content_directory_grant(workspace, provider_checkout_id)?
                .path;
            let config = scan_provider_config(&home, &checkout);
            return listed_provider_file(&config, request, &checkout).ok_or_else(grant_denied);
        }
        // The sidebar follows the active tab's checkout. Consider only
        // configured/admitted checkouts and the workspace directory.
        let checkouts = std::iter::once(&workspace.dir)
            .chain(&workspace.repos)
            .chain(
                workspace
                    .tabs
                    .iter()
                    .flat_map(|tab| std::iter::once(&tab.dir).chain(tab.repo_dir.as_ref())),
            );
        let mut visited = HashSet::new();
        for checkout in checkouts {
            let checkout = Path::new(checkout);
            if !(request.starts_with(&home) || request.starts_with(checkout))
                || !visited.insert(checkout)
            {
                continue;
            }
            let config = scan_provider_config(&home, checkout);
            if let Some(grant) = listed_provider_file(&config, request, checkout) {
                return Ok(grant);
            }
        }
        Err(grant_denied())
    }

    fn legacy_content_root(&self, workspace: &str, requested: &str) -> Result<(Root, Vec<Root>)> {
        let grants = Path::new(workspace)
            .is_absolute()
            .then(|| self.path_workspace_grants(workspace, &self.local_workspaces()?))
            .transpose()?;
        let path = canonical_dir(requested, "root")?;
        let mut boundaries = Vec::new();
        if let Some(grants) = grants {
            for grant in grants.into_iter().filter(|grant| path.starts_with(grant)) {
                boundaries.push(Root::open(grant)?);
            }
            if boundaries.is_empty() {
                return Err(Status::permission_denied(
                    "root is outside this workspace's checkout grants",
                ));
            }
        }
        Ok((Root::open(path)?, boundaries))
    }

    pub(super) fn list_content(
        &self,
        request: ListDirRequest,
        stage8: bool,
    ) -> Result<ListDirResponse> {
        let workspace_read = !request.workspace_uid.is_empty();
        let (workspace_id, root, path, directories_only, boundaries) =
            if request.workspace_uid.is_empty() {
                // STAGE9-FLOOR: legacy ListDir with workspace_id and absolute paths.
                let picker = request.workspace_id == PICKER_WORKSPACE;
                require_legacy_fields(
                    &request.workspace_id,
                    &request.root,
                    &request.current_dir,
                    "current_dir",
                )?;
                let (root, boundaries) =
                    self.legacy_content_root(&request.workspace_id, &request.root)?;
                let path = canonical_dir(&request.current_dir, "current_dir")?;
                require_legacy_prefix(&root, &path, "current_dir")?;
                (
                    request.workspace_id,
                    root,
                    path,
                    stage8 && picker,
                    boundaries,
                )
            } else {
                let workspace = self.content_workspace(&request.workspace_uid)?;
                let name = relative(&request.relative_path, true)?;
                let root = self.content_directory_grant(&workspace, &request.root_id)?;
                let path = canonical_dir(&root.path.join(name).to_string_lossy(), "current_dir")?;
                (request.workspace_uid, root, path, false, Vec::new())
            };
        let opened = root.open_path_in_grants(path, Kind::Directory, &boundaries)?;
        list_open_dir(
            workspace_id,
            &root.path,
            opened,
            request.show_hidden,
            directories_only,
            workspace_read || directories_only,
        )
    }

    pub(super) fn admit_content_read(&self, request: &ReadFileRequest) -> Result<Opened> {
        if request.workspace_uid.is_empty() {
            // STAGE9-FLOOR: legacy ReadFile with workspace_id and absolute paths.
            require_legacy_fields(&request.workspace_id, &request.root, &request.path, "path")?;
            let (root, boundaries) =
                self.legacy_content_root(&request.workspace_id, &request.root)?;
            let path = Path::new(&request.path);
            if !path.is_absolute() {
                return Err(Status::invalid_argument("path must be absolute"));
            }
            let path = canonical_file(path)?;
            require_legacy_prefix(&root, &path, "path")?;
            return root.open_path_in_grants(path, Kind::File, &boundaries);
        }
        let workspace = self.content_workspace(&request.workspace_uid)?;
        let name = relative(&request.relative_path, false)?;
        if matches!(
            request.root_id.as_str(),
            "guidelines" | "workspace-guidelines"
        ) || request.root_id.starts_with("provider:")
        {
            return self.content_file_grant(
                &workspace,
                &request.root_id,
                name,
                &request.provider_checkout_id,
            );
        }
        let root = self.content_directory_grant(&workspace, &request.root_id)?;
        let path = canonical_file(&root.path.join(name))?;
        root.open_path(path, Kind::File)
    }

    pub(super) fn list_content_documents(
        &self,
        uid: &str,
        cancel: &CancellationToken,
    ) -> Result<ListDocumentsResponse> {
        if cancel.is_cancelled() {
            return Err(Status::cancelled("document listing cancelled"));
        }
        let workspace = self.content_workspace(uid)?;
        let (plans, docs) = document_roots(Path::new(&workspace.dir));
        Ok(ListDocumentsResponse {
            plans: list_documents(&plans, || cancel.is_cancelled())?,
            docs: list_documents(&docs, || cancel.is_cancelled())?,
        })
    }

    pub(super) fn list_provider_config_entries(
        &self,
        request: ListProviderConfigRequest,
    ) -> Result<ListProviderConfigResponse> {
        let workspace = self.content_workspace(&request.workspace_uid)?;
        let root = self.content_directory_grant(&workspace, &request.root_id)?;
        let home = self
            .transcript_home()
            .ok_or_else(grant_denied)?
            .join(".claude");
        let config = scan_provider_config(&home, &root.path);
        Ok(ListProviderConfigResponse {
            entries: SECTIONS
                .iter()
                .flat_map(|(_, key)| {
                    config.section(key).iter().map(|item| ProviderConfigEntry {
                        section: (*key).into(),
                        name: item.name.clone(),
                        file_path: item.file_path.to_string_lossy().into_owned(),
                        project: item.scope == ConfigScope::Project,
                    })
                })
                .collect(),
        })
    }

    pub(super) fn ensure_content_guidelines(&self, request: EnsureGuidelinesRequest) -> Result<()> {
        let workspace = self.content_workspace(&request.workspace_uid)?;
        let directory = match GuidelinesKind::try_from(request.kind) {
            Ok(GuidelinesKind::Shared) => self.workspace_config_root()?,
            Ok(GuidelinesKind::Workspace) => Path::new(&workspace.dir),
            _ => return Err(Status::invalid_argument("unknown guidelines kind")),
        };
        let directory = directory_grant(directory)?;
        fd::ensure_guidelines(&directory)
    }
}

fn scan_provider_config(home: &Path, checkout: &Path) -> AgentConfig {
    AgentConfig::load_with_json(home, checkout, |path| {
        let user_file = path == home.join("settings.json") || path == home.join(".mcp.json");
        let file = named_file_grant(path, (!user_file).then_some(checkout)).ok()?;
        serde_json::from_reader(file.file).ok()
    })
}

fn listed_provider_file(
    config: &AgentConfig,
    request: &Path,
    checkout: &Path,
) -> Option<(PathBuf, Option<PathBuf>)> {
    let item = SECTIONS
        .iter()
        .flat_map(|(_, key)| config.section(key))
        .find(|item| item.file_path == request)?;
    let checkout = (item.scope == ConfigScope::Project).then(|| checkout.to_owned());
    Some((item.file_path.clone(), checkout))
}

fn require_legacy_fields(workspace: &str, root: &str, path: &str, field: &str) -> Result<()> {
    for (name, value) in [("workspace_id", workspace), ("root", root), (field, path)] {
        if value.trim().is_empty() {
            return Err(Status::invalid_argument(format!(
                "{name} must not be empty"
            )));
        }
    }
    Ok(())
}

fn require_legacy_prefix(root: &Root, path: &Path, field: &str) -> Result<()> {
    if !path.starts_with(&root.path) {
        return Err(Status::permission_denied(format!(
            "{field} {} is outside root {}",
            path.display(),
            root.path.display()
        )));
    }
    Ok(())
}

fn list_open_dir(
    workspace_id: String,
    root: &Path,
    opened: Opened,
    show_hidden: bool,
    directories_only: bool,
    describe_symlinks: bool,
) -> Result<ListDirResponse> {
    let mut entries = Vec::new();
    fd::entries(&opened.file, |name, mode| {
        let raw = OsStr::from_bytes(name.to_bytes());
        let label = raw.to_string_lossy();
        let is_dir = mode == libc::S_IFDIR;
        let points_to_dir = describe_symlinks
            && mode == libc::S_IFLNK
            && fd::symlink_points_to_directory(&opened.file, name);
        if (directories_only && !(is_dir || points_to_dir))
            || matches!(label.as_ref(), "node_modules" | "target")
            || (!show_hidden && label.starts_with('.'))
        {
            return Ok(ControlFlow::Continue(()));
        }
        let path = opened.path.join(raw);
        if !is_private_service_path(&path) {
            entries.push(DirEntry {
                name: label.into_owned(),
                is_git_repo: is_dir && fd::has_git_entry(&opened.file, name),
                path: path.to_string_lossy().into_owned(),
                is_dir: is_dir || points_to_dir,
            });
        }
        Ok(ControlFlow::Continue(()))
    })
    .map_err(|error| {
        Status::internal(format!(
            "could not read entry in {}: {error}",
            opened.path.display()
        ))
    })?;
    entries.sort_by_key(|entry| (!entry.is_dir, entry.name.to_lowercase()));
    Ok(ListDirResponse {
        workspace_id,
        root: root.to_string_lossy().into_owned(),
        current_dir: opened.path.to_string_lossy().into_owned(),
        entries,
    })
}

/// Keep the plans viewer's filtering, title extraction and ordering. Read
/// titles only from descriptors beneath the granted document directory.
fn list_documents(path: &Path, cancelled: impl Fn() -> bool) -> Result<Vec<ContentDocument>> {
    if cancelled() {
        return Err(Status::cancelled("document listing cancelled"));
    }
    let root = match directory_grant(path) {
        Ok(root) => root,
        Err(status) if status.code() == tonic::Code::NotFound => return Ok(Vec::new()),
        Err(status) => return Err(status),
    };
    let opened = root.open_path(root.path.clone(), Kind::Directory)?;
    let mut entries = Vec::new();
    collect_documents(
        &root,
        &opened.file,
        Path::new(""),
        &mut entries,
        0,
        &cancelled,
    )
    .map_err(|error| Status::internal(format!("list document root {}: {error}", path.display())))?;
    if cancelled() {
        return Err(Status::cancelled("document listing cancelled"));
    }
    entries.sort_by_key(|entry| entry.title.to_lowercase());
    Ok(entries)
}

fn collect_documents(
    grant: &Root,
    directory: &File,
    relative: &Path,
    entries: &mut Vec<ContentDocument>,
    depth: usize,
    cancelled: &impl Fn() -> bool,
) -> io::Result<()> {
    // The root descriptor was already checked by open_path.
    if cancelled() || (depth != 0 && !grant.contains_directory(directory)?) {
        return Ok(());
    }
    if depth >= 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "document tree is too deep",
        ));
    }
    fd::entries(directory, |name, mode| {
        if cancelled() {
            return Ok(ControlFlow::Break(()));
        }
        let Ok(display) = name.to_str() else {
            return Ok(ControlFlow::Continue(()));
        };
        if display.starts_with('.') || display == "_archive" {
            return Ok(ControlFlow::Continue(()));
        }
        let relative = relative.join(display);
        if mode == libc::S_IFDIR {
            if let Ok(child) = fd::child_directory(directory, name) {
                collect_documents(grant, &child, &relative, entries, depth + 1, cancelled)?;
            }
        } else if mode == libc::S_IFREG {
            let name_string = relative.to_string_lossy().replace('\\', "/");
            if !is_safe_relative_md_path(&name_string) {
                return Ok(ControlFlow::Continue(()));
            }
            let Ok(file) = fd::child_file(directory, name) else {
                return Ok(ControlFlow::Continue(()));
            };
            let title = document_title(file, &name_string, cancelled);
            entries.push(ContentDocument {
                name: name_string,
                title,
            });
        }
        Ok(ControlFlow::Continue(()))
    })
}

fn document_title(file: impl Read, fallback: &str, cancelled: &impl Fn() -> bool) -> String {
    struct CancellableRead<R, C>(R, C);
    impl<R: Read, C: Fn() -> bool> Read for CancellableRead<R, C> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if (self.1)() {
                return Ok(0);
            }
            self.0.read(buffer)
        }
    }

    let mut reader = BufReader::new(CancellableRead(file, cancelled));
    let mut line = String::new();
    while !cancelled() {
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if let Some(title) = heading_title(&line) {
                    return title.to_owned();
                }
            }
        }
        line.clear();
    }
    extract_title("", fallback)
}

pub(super) fn signature(opened: &Opened) -> FileSignature {
    FileSignature {
        size: opened.metadata.len(),
        mtime_seconds: opened.metadata.mtime(),
        mtime_nanoseconds: opened.metadata.mtime_nsec() as u32,
    }
}

pub(super) fn stream_content(
    mut file: impl Read,
    tx: tokio::sync::mpsc::Sender<Result<ReadFileChunk>>,
    path: PathBuf,
    total_size: u64,
    read_limit: u64,
    mut signature: Option<FileSignature>,
) {
    let truncated = total_size > read_limit;
    let mut remaining = read_limit;
    let mut buffer = vec![0; READ_FILE_CHUNK_BYTES];
    while remaining > 0 && !tx.is_closed() {
        let want = remaining.min(buffer.len() as u64) as usize;
        match file.read(&mut buffer[..want]) {
            Ok(0) => break,
            Ok(n) => {
                remaining -= n as u64;
                let chunk = ReadFileChunk {
                    data: buffer[..n].to_vec(),
                    total_size,
                    truncated,
                    signature: signature.take(),
                    unchanged: false,
                };
                if tx.blocking_send(Ok(chunk)).is_err() {
                    return;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                let _ = tx.blocking_send(Err(Status::internal(format!(
                    "read failed for {}: {error}",
                    path.display()
                ))));
                return;
            }
        }
    }
    if signature.is_some() {
        let _ = tx.blocking_send(Ok(ReadFileChunk {
            total_size,
            truncated,
            signature,
            ..Default::default()
        }));
    }
}

#[cfg(test)]
mod tests;
