//! Stage 8 content admission. Requests select a host workspace and one of
//! its grants. Only the legacy protocol accepts absolute requested paths.
#![allow(clippy::result_large_err)] // Tonic's RPC contract returns Status by value.

use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

use gitterm_core::{
    agent_config::{AgentConfig, SECTIONS},
    plans::{extract_title, is_safe_relative_md_path},
    workspace_config::document_roots,
};
use tonic::Status;

use super::{
    canonical_dir,
    content_fd::{self as fd, Kind, Opened, Root},
    GitTermAgentService, WorkspaceConfig, PICKER_WORKSPACE, READ_FILE_CHUNK_BYTES,
    READ_FILE_DEFAULT_MAX_BYTES,
};
use crate::agentd::{
    protocol::v6::{
        ContentDocument, DirEntry, FileSignature, ListDirRequest, ListDirResponse,
        ListDocumentsResponse, ReadFileChunk, ReadFileRequest,
    },
    stage4::connection_credentials::is_private_service_path,
};

type Result<T> = std::result::Result<T, Status>;

pub(super) const CAPABILITY: &str = "content_v1";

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
                    let configured = workspace.repos.iter().find(|path| path.as_str() == repo);
                    PathBuf::from(configured.ok_or_else(grant_denied)?)
                } else if let Some(task) = id.strip_prefix("task:") {
                    let owner = self.task_host().ok_or_else(grant_denied)?;
                    let (repository, checkout) = owner
                        .content_task_checkout(task, workspace)
                        .ok_or_else(grant_denied)?;
                    // Older task records identify their workspace by name
                    // and repository path. A duplicate cannot prove which
                    // workspace owns the checkout.
                    let ambiguous = self.local_workspaces()?.iter().any(|row| {
                        row.workspace_uid != workspace.workspace_uid
                            && row.name == workspace.name
                            && Self::checkout_grants(row).contains(&repository)
                    });
                    if ambiguous {
                        return Err(grant_denied());
                    }
                    checkout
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
    ) -> Result<Opened> {
        let (path, boundary) = if root_id == "guidelines" {
            let source = self.workspace_config_root()?;
            (
                gitterm_core::guidelines::guidelines_path(source),
                source.to_owned(),
            )
        } else {
            let listed_path = root_id.strip_prefix("provider:").ok_or_else(grant_denied)?;
            self.provider_file_grant(workspace, Path::new(listed_path))?
        };
        if Some(name.as_os_str()) != path.file_name() {
            return Err(grant_denied());
        }
        fd::open_named_file(canonical_file(&path)?, &directory_grant(&boundary)?)
    }

    fn provider_file_grant(
        &self,
        workspace: &WorkspaceConfig<String>,
        request: &Path,
    ) -> Result<(PathBuf, PathBuf)> {
        let home = self
            .transcript_home()
            .ok_or_else(grant_denied)?
            .join(".claude");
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
        for checkout in checkouts {
            let checkout = Path::new(checkout);
            let Some(boundary) = [home.as_path(), checkout]
                .into_iter()
                .filter(|root| request.starts_with(root))
                .max_by_key(|root| root.components().count())
            else {
                continue;
            };
            let config = AgentConfig::load_with_json(&home, checkout, |path| {
                let boundary = if path.starts_with(&home) {
                    &home
                } else {
                    checkout
                };
                let boundary = directory_grant(boundary).ok()?;
                let file = fd::open_named_file(path.canonicalize().ok()?, &boundary).ok()?;
                serde_json::from_reader(file.file).ok()
            });
            if let Some(item) = SECTIONS
                .iter()
                .flat_map(|(_, key)| config.section(key))
                .find(|item| item.file_path == request)
            {
                return Ok((item.file_path.clone(), boundary.to_owned()));
            }
        }
        Err(grant_denied())
    }

    fn legacy_content_root(&self, workspace: &str, requested: &str) -> Result<(Root, Vec<Root>)> {
        let path = canonical_dir(requested, "root")?;
        let mut boundaries = Vec::new();
        if Path::new(workspace).is_absolute() {
            let grants = self.path_workspace_grants(workspace, &self.local_workspaces()?)?;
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
        let (workspace_id, root, path, directories_only, boundaries) =
            if request.workspace_uid.is_empty() {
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
        )
    }

    pub(super) fn admit_content_read(&self, request: &ReadFileRequest) -> Result<Opened> {
        if request.workspace_uid.is_empty() {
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
        if request.root_id == "guidelines" || request.root_id.starts_with("provider:") {
            return self.content_file_grant(&workspace, &request.root_id, name);
        }
        let root = self.content_directory_grant(&workspace, &request.root_id)?;
        let path = canonical_file(&root.path.join(name))?;
        root.open_path(path, Kind::File)
    }

    pub(super) fn list_content_documents(&self, uid: &str) -> Result<ListDocumentsResponse> {
        let workspace = self.content_workspace(uid)?;
        let (plans, docs) = document_roots(Path::new(&workspace.dir));
        Ok(ListDocumentsResponse {
            plans: list_documents(&plans)?,
            docs: list_documents(&docs)?,
        })
    }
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
) -> Result<ListDirResponse> {
    let mut entries = Vec::new();
    fd::entries(&opened.file, |name, mode| {
        let raw = OsStr::from_bytes(name.to_bytes());
        let label = raw.to_string_lossy();
        let is_dir = mode == libc::S_IFDIR;
        if (directories_only && !is_dir)
            || matches!(label.as_ref(), "node_modules" | "target")
            || (!show_hidden && label.starts_with('.'))
        {
            return Ok(());
        }
        let path = opened.path.join(raw);
        if !is_private_service_path(&path) {
            entries.push(DirEntry {
                name: label.into_owned(),
                is_git_repo: is_dir && fd::has_git_entry(&opened.file, name),
                path: path.to_string_lossy().into_owned(),
                is_dir,
            });
        }
        Ok(())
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
fn list_documents(path: &Path) -> Result<Vec<ContentDocument>> {
    let root = match directory_grant(path) {
        Ok(root) => root,
        Err(status) if status.code() == tonic::Code::NotFound => return Ok(Vec::new()),
        Err(status) => return Err(status),
    };
    let opened = root.open_path(root.path.clone(), Kind::Directory)?;
    let mut entries = Vec::new();
    collect_documents(&root, &opened.file, Path::new(""), &mut entries, 0).map_err(|error| {
        Status::internal(format!("list document root {}: {error}", path.display()))
    })?;
    entries.sort_by_key(|entry| entry.title.to_lowercase());
    Ok(entries)
}

fn collect_documents(
    grant: &Root,
    directory: &File,
    relative: &Path,
    entries: &mut Vec<ContentDocument>,
    depth: usize,
) -> io::Result<()> {
    if depth >= 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "document tree is too deep",
        ));
    }
    fd::entries(directory, |name, mode| {
        let Ok(display) = name.to_str() else {
            return Ok(());
        };
        if display.starts_with('.') || display == "_archive" {
            return Ok(());
        }
        let relative = relative.join(display);
        if mode == libc::S_IFDIR {
            if let Ok(child) = fd::child_directory(directory, name) {
                collect_documents(grant, &child, &relative, entries, depth + 1)?;
            }
        } else if mode == libc::S_IFREG {
            let name_string = relative.to_string_lossy().replace('\\', "/");
            if !is_safe_relative_md_path(&name_string) {
                return Ok(());
            }
            let Ok(file) = fd::child_file(directory, name) else {
                return Ok(());
            };
            if !grant.contains_directory(directory)? {
                return Ok(());
            }
            let mut file = file;
            let mut content = String::new();
            if file.read_to_string(&mut content).is_err() {
                content.clear();
            }
            entries.push(ContentDocument {
                name: name_string.clone(),
                title: extract_title(&content, &name_string),
            });
        }
        Ok(())
    })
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
    max_bytes: u64,
    mut signature: Option<FileSignature>,
) {
    let read_limit = if max_bytes == 0 {
        READ_FILE_DEFAULT_MAX_BYTES
    } else {
        max_bytes.min(READ_FILE_DEFAULT_MAX_BYTES)
    };
    let truncated = total_size > read_limit;
    let mut remaining = read_limit;
    let mut buffer = vec![0; READ_FILE_CHUNK_BYTES];
    while remaining > 0 && !tx.is_closed() {
        let want = buffer.len().min(remaining as usize);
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
