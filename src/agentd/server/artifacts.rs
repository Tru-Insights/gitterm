#![allow(clippy::result_large_err)] // Keep gRPC status codes across blocking workers.

use std::{
    collections::VecDeque,
    fs::{self, DirBuilder, Permissions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use base64::{engine::general_purpose::STANDARD, Engine};
use tokio::{process::Command, sync::Semaphore, task};
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status};

use super::GitTermAgentService;
use crate::agentd::{
    local_owner_server::owner_proof,
    protocol::v6::{
        artifacts_server::Artifacts, CreateArtifactRequest, CreateArtifactResponse,
        OpenInEditorRequest, OpenInEditorResponse, PrepareImageRequest, PrepareImageResponse,
        ReadFileRequest,
    },
};
use gitterm_core::{
    chat::types::{validate_images, ImageAttachment, MAX_IMAGE_BYTES},
    editor,
    remote::metadata::CONNECTION,
};

pub(super) const CAPABILITY: &str = "artifacts_v1";
use gitterm_core::remote::ARTIFACT_HTML_LIMIT;
const IMAGE_LIMIT: usize = 30 * 1024 * 1024;
pub(in crate::agentd) const MESSAGE_LIMIT: usize = IMAGE_LIMIT + 4096;
const ARTIFACT_COUNT: usize = 200;
const ARTIFACT_AGE: Duration = Duration::from_secs(24 * 3600);
const RECEIPT_COUNT: usize = 256;
const MAX_REQUEST_ID: usize = 256;
const IMAGE_SCRATCH_PREFIX: &str = "image-";
const IMAGE_SCRATCH_SUFFIX: usize = 6;
const SIPS: &str = "/usr/bin/sips";
const SIPS_TIMEOUT: Duration = Duration::from_secs(30);

type RpcResult<T> = Result<T, Status>;

#[derive(Clone, PartialEq, Eq)]
enum Operation {
    Create,
    Editor,
}

type Receipt = (Operation, String, String);

pub(super) struct State {
    root: PathBuf,
    artifacts: PathBuf,
    receipts: Mutex<VecDeque<Receipt>>,
    create: Arc<Semaphore>,
    editor: Arc<Semaphore>,
    owner_image: Arc<Semaphore>,
    shared_image: Arc<Semaphore>,
}

impl State {
    pub(super) fn open(root: &Path) -> io::Result<Self> {
        let root = root.canonicalize()?;
        let artifacts = root.join("artifacts");
        match DirBuilder::new().mode(0o700).create(&artifacts) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let meta = fs::symlink_metadata(&artifacts)?;
                if !meta.is_dir() || meta.permissions().mode() & 0o777 != 0o700 {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "artifacts must be a private directory",
                    ));
                }
            }
            Err(error) => return Err(error),
        }
        sweep_image_scratch(&root)?;
        sweep(&artifacts, SystemTime::now(), ARTIFACT_COUNT, None)?;
        Ok(Self {
            root,
            artifacts,
            receipts: Mutex::default(),
            create: Arc::new(Semaphore::new(1)),
            editor: Arc::new(Semaphore::new(1)),
            owner_image: Arc::new(Semaphore::new(1)),
            shared_image: Arc::new(Semaphore::new(1)),
        })
    }

    fn receipt(&self, operation: Operation, id: &str) -> Option<String> {
        self.receipts
            .lock()
            .unwrap()
            .iter()
            .find(|(key, request_id, _)| *key == operation && request_id == id)
            .map(|(_, _, result)| result.clone())
    }

    fn record(&self, operation: Operation, id: String, result: String) {
        let mut receipts = self.receipts.lock().unwrap();
        receipts.retain(|(key, request_id, _)| *key != operation || *request_id != id);
        if receipts.len() == RECEIPT_COUNT {
            receipts.pop_front();
        }
        receipts.push_back((operation, id, result));
    }
}

fn sweep_image_scratch(root: &Path) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let scratch_name = name
            .to_str()
            .and_then(|name| name.strip_prefix(IMAGE_SCRATCH_PREFIX))
            .is_some_and(|suffix| {
                suffix.len() == IMAGE_SCRATCH_SUFFIX
                    && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
            });
        if scratch_name
            && entry.file_type()?.is_dir()
            && entry.metadata()?.permissions().mode() & 0o777 == 0o700
        {
            let path = entry.path();
            fs::remove_dir_all(&path).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("remove image scratch {}: {error}", path.display()),
                )
            })?;
        }
    }
    Ok(())
}

fn sweep(root: &Path, now: SystemTime, limit: usize, pending: Option<&Path>) -> io::Result<()> {
    let mut recent = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if pending.is_some_and(|path| entry.path() == path) {
            continue;
        }
        let metadata = entry.metadata()?;
        if !metadata.is_file() {
            continue;
        }
        let modified = metadata.modified()?;
        if now
            .duration_since(modified)
            .is_ok_and(|age| age > ARTIFACT_AGE)
        {
            fs::remove_file(entry.path())?;
        } else {
            recent.push((modified, entry.path()));
        }
    }
    recent.sort_unstable();
    let remove = recent.len().saturating_sub(limit);
    for (_, path) in recent.into_iter().take(remove) {
        fs::remove_file(path)?;
    }
    Ok(())
}

#[derive(Clone)]
pub(in crate::agentd) struct ArtifactService {
    agent: GitTermAgentService,
    state: Arc<State>,
    distinct_legacy_owner: bool,
}

impl GitTermAgentService {
    #[cfg(test)]
    pub(in crate::agentd) fn with_artifacts_fixture(mut self, root: &Path) -> Self {
        self.artifacts = Some(Arc::new(State::open(root).unwrap()));
        self
    }

    pub(in crate::agentd) fn artifact_service(
        &self,
        distinct_legacy_owner: bool,
    ) -> Option<ArtifactService> {
        Some(ArtifactService {
            agent: self.clone(),
            state: self.artifacts.clone()?,
            distinct_legacy_owner,
        })
    }
}

impl ArtifactService {
    fn is_owner<T>(&self, request: &Request<T>) -> bool {
        owner_proof(request).is_some()
            || (self.distinct_legacy_owner && self.agent.is_local(request))
    }

    fn require_owner<T>(&self, request: &Request<T>) -> RpcResult<()> {
        if request.metadata().contains_key(CONNECTION) || !self.is_owner(request) {
            return Err(Status::permission_denied("local owner required"));
        }
        Ok(())
    }

    async fn launch_editor(&self, input: OpenInEditorRequest) -> RpcResult<()> {
        let settings = self
            .agent
            .stage4()
            .and_then(|services| services.host.host_settings())
            .ok_or_else(|| Status::failed_precondition("Host Settings is inactive"))?;
        let agent = self.agent.clone();
        let runtime = tokio::runtime::Handle::current();
        task::spawn_blocking(move || {
            if input.workspace_uid.is_empty() {
                return Err(Status::invalid_argument("workspace_uid must not be empty"));
            }
            if input.line == Some(0) {
                return Err(Status::invalid_argument("line numbers start at 1"));
            }
            let opened = agent.admit_content_read(&ReadFileRequest {
                workspace_uid: input.workspace_uid,
                root_id: input.root_id,
                relative_path: input.relative_path,
                provider_checkout_id: input.provider_checkout_id,
                ..Default::default()
            })?;
            let command = agent_editor_command(
                &settings.snapshot().settings.editor,
                &opened.path,
                input.line.map(|line| line as usize),
            )
            .map_err(Status::failed_precondition)?;
            runtime
                .block_on(editor::launch_quiet_command(command))
                .map_err(Status::failed_precondition)
        })
        .await
        .map_err(|error| Status::internal(format!("launch editor: {error}")))?
    }
}

fn agent_editor_command(
    setting: &str,
    path: &Path,
    line: Option<usize>,
) -> Result<editor::OpenCommand, String> {
    let mut command = editor::build_open_command(setting, path, line)?.command;
    if command.program == "open" {
        command.program = "/usr/bin/open".into();
    }
    Ok(command)
}

fn request_id(id: &str) -> RpcResult<()> {
    if id.trim().is_empty() || id.len() > MAX_REQUEST_ID {
        return Err(Status::invalid_argument("invalid request_id"));
    }
    Ok(())
}

#[tonic::async_trait]
impl Artifacts for ArtifactService {
    async fn create_artifact(
        &self,
        request: Request<CreateArtifactRequest>,
    ) -> RpcResult<Response<CreateArtifactResponse>> {
        self.require_owner(&request)?;
        let input = request.into_inner();
        request_id(&input.request_id)?;
        let permit = self.state.create.clone().acquire_owned().await.unwrap();
        let state = self.state.clone();
        let cancel = CancellationToken::new();
        let _cancel_on_drop = cancel.clone().drop_guard();
        let path = task::spawn_blocking(move || {
            let _permit = permit;
            if let Some(path) = state.receipt(Operation::Create, &input.request_id) {
                match fs::symlink_metadata(&path) {
                    Ok(metadata) if metadata.is_file() => return Ok(path),
                    Ok(_) => {
                        return Err(Status::failed_precondition(
                            "artifact is not a regular file",
                        ))
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(io_status("check artifact receipt", error)),
                }
            }
            let path = write_artifact(&state.artifacts, &input, &cancel)?;
            state.record(Operation::Create, input.request_id, path.clone());
            Ok(path)
        })
        .await
        .map_err(|error| Status::internal(format!("create artifact: {error}")))??;
        Ok(Response::new(CreateArtifactResponse { path }))
    }

    async fn open_in_editor(
        &self,
        request: Request<OpenInEditorRequest>,
    ) -> RpcResult<Response<OpenInEditorResponse>> {
        self.require_owner(&request)?;
        let input = request.into_inner();
        request_id(&input.request_id)?;
        let permit = self.state.editor.clone().acquire_owned().await.unwrap();
        let service = self.clone();
        // Once launched, the child's receipt must survive caller disconnect.
        tokio::spawn(async move {
            let _permit = permit;
            let id = input.request_id.clone();
            if service.state.receipt(Operation::Editor, &id).is_some() {
                return Ok::<_, Status>(());
            }
            service.launch_editor(input).await?;
            service.state.record(Operation::Editor, id, String::new());
            Ok(())
        })
        .await
        .map_err(|error| Status::internal(format!("open in editor: {error}")))??;
        Ok(Response::new(OpenInEditorResponse {}))
    }

    async fn prepare_image(
        &self,
        request: Request<PrepareImageRequest>,
    ) -> RpcResult<Response<PrepareImageResponse>> {
        if request.metadata().contains_key(CONNECTION) {
            return Err(Status::permission_denied(
                "prepare image at the owning agent",
            ));
        }
        let lane = if self.is_owner(&request) {
            &self.state.owner_image
        } else {
            &self.state.shared_image
        };
        let permit = lane
            .clone()
            .try_acquire_owned()
            .map_err(|_| Status::resource_exhausted("an image is already being prepared; retry"))?;
        let input = request.into_inner();
        request_id(&input.request_id)?;
        let root = self.state.root.clone();
        let cancel = CancellationToken::new();
        let _cancel_on_drop = cancel.clone().drop_guard();
        // Keep the lane until cancellation has reaped sips and removed scratch.
        let result = tokio::spawn(async move {
            let _permit = permit;
            prepare_image(root, input, cancel, SIPS).await
        })
        .await
        .map_err(|error| Status::internal(format!("prepare image: {error}")))??;
        Ok(Response::new(result))
    }
}

fn io_status(operation: &str, error: io::Error) -> Status {
    Status::internal(format!("{operation}: {error}"))
}

fn cancelled() -> Status {
    Status::cancelled("artifact operation cancelled")
}

fn write_artifact(
    root: &Path,
    input: &CreateArtifactRequest,
    cancel: &CancellationToken,
) -> RpcResult<String> {
    if input.html.len() > ARTIFACT_HTML_LIMIT {
        return Err(Status::invalid_argument("HTML exceeds 16 MiB"));
    }
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    let hint: String = input
        .name_hint
        .chars()
        .take(64)
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let hint = if hint.is_empty() { "page" } else { &hint };
    let path = root.join(format!("{}-{hint}.html", uuid::Uuid::new_v4()));
    let mut file = tempfile::NamedTempFile::new_in(root)
        .map_err(|error| io_status("create temporary artifact", error))?;
    for chunk in input.html.chunks(64 * 1024) {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        file.write_all(chunk)
            .map_err(|error| io_status("write temporary artifact", error))?;
    }
    // Leave one slot for this file, excluding the pending file from retention.
    // Sweep before creating the published name so failure cannot strand it.
    sweep(
        root,
        SystemTime::now(),
        ARTIFACT_COUNT - 1,
        Some(file.path()),
    )
    .map_err(|error| io_status("sweep artifacts", error))?;
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    let path_string = path
        .to_str()
        .ok_or_else(|| Status::failed_precondition("artifact path is not UTF-8"))?
        .to_owned();
    file.persist_noclobber(path)
        .map_err(|error| io_status("publish artifact", error.error))?;
    Ok(path_string)
}

fn image_geometry(input: &PrepareImageRequest) -> RpcResult<(u16, bool)> {
    if input.bytes.len() > IMAGE_LIMIT {
        return Err(Status::invalid_argument("image exceeds 30 MiB"));
    }
    if !matches!(
        input.media_type.as_str(),
        "image/png"
            | "image/jpeg"
            | "image/gif"
            | "image/webp"
            | "image/bmp"
            | "image/tiff"
            | "image/x-icon"
            | "image/vnd.microsoft.icon"
            | "image/svg+xml"
            | "image/x-portable-anymap"
            | "image/x-portable-pixmap"
            | "image/x-portable-graymap"
            | "image/x-portable-bitmap"
    ) {
        return Err(Status::invalid_argument("unsupported source image type"));
    }
    let (header, pixels) = input
        .bytes
        .split_first_chunk::<18>()
        .ok_or_else(|| Status::invalid_argument("missing TGA image header"))?;
    let width = u16::from_le_bytes([header[12], header[13]]);
    let height = u16::from_le_bytes([header[14], header[15]]);
    if header[..12] != [0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        || header[16..] != [32, 0x28]
        || width == 0
        || height == 0
        || usize::from(width)
            .checked_mul(usize::from(height))
            .and_then(|n| n.checked_mul(4))
            != Some(pixels.len())
    {
        return Err(Status::invalid_argument(
            "expected first-frame BGRA TGA pixels",
        ));
    }
    let keep_png = input.media_type == "image/png"
        && pixels.as_chunks::<4>().0.iter().any(|pixel| pixel[3] < 255);
    Ok((width.max(height), keep_png))
}

async fn prepare_image(
    root: PathBuf,
    input: PrepareImageRequest,
    cancel: CancellationToken,
    sips: impl AsRef<Path> + Send + 'static,
) -> RpcResult<PrepareImageResponse> {
    let preparing = cancel.clone();
    let (scratch, mut child, keep_png, deadline) = task::spawn_blocking(move || {
        let (long_side, keep_png) = image_geometry(&input)?;
        if preparing.is_cancelled() {
            return Err(cancelled());
        }
        let scratch = tempfile::Builder::new()
            .prefix(IMAGE_SCRATCH_PREFIX)
            .rand_bytes(IMAGE_SCRATCH_SUFFIX)
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(root)
            .map_err(|error| io_status("create image scratch directory", error))?;
        let source = scratch.path().join("input");
        fs::write(&source, input.bytes).map_err(|error| io_status("write image pixels", error))?;
        if preparing.is_cancelled() {
            return Err(cancelled());
        }
        let mut command = Command::new(sips.as_ref());
        command.args(["-s", "format", if keep_png { "png" } else { "jpeg" }]);
        if !keep_png {
            command.args(["-s", "formatOptions", "85"]);
        }
        if long_side > 1568 {
            command.args(["-Z", "1568"]);
        }
        let child = command
            .arg(source)
            .arg("--out")
            .arg(scratch.path().join("output"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| io_status("start sips", error))?;
        let deadline = tokio::time::Instant::now() + SIPS_TIMEOUT;
        Ok((scratch, child, keep_png, deadline))
    })
    .await
    .map_err(|error| Status::internal(format!("start image preparation: {error}")))??;

    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(cancelled()),
        result = tokio::time::timeout_at(deadline, child.wait()) => match result {
            Ok(Ok(status)) if status.success() => Ok(()),
            Ok(Ok(status)) => Err(Status::invalid_argument(format!("sips exited with {status}"))),
            Ok(Err(error)) => Err(io_status("wait for sips", error)),
            Err(_) => Err(Status::deadline_exceeded("sips exceeded 30 seconds")),
        },
    };
    let result = if result.is_err() {
        // Reap the child before releasing the scratch directory and image lane.
        child
            .kill()
            .await
            .map_err(|error| io_status("stop sips", error))
            .and(result)
    } else {
        result
    };
    task::spawn_blocking(move || {
        let result = result.and_then(|()| {
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            let mut bytes = Vec::new();
            fs::File::open(scratch.path().join("output"))
                .and_then(|file| {
                    file.take((MAX_IMAGE_BYTES + 1) as u64)
                        .read_to_end(&mut bytes)
                })
                .map_err(|error| io_status("read prepared image", error))?;
            let payload = ImageAttachment {
                media_type: if keep_png { "image/png" } else { "image/jpeg" }.into(),
                data: STANDARD.encode(bytes),
            };
            validate_images(std::slice::from_ref(&payload)).map_err(Status::invalid_argument)?;
            Ok(PrepareImageResponse {
                media_type: payload.media_type,
                data: payload.data,
            })
        });
        scratch
            .close()
            .map_err(|error| io_status("remove image scratch", error))?;
        result
    })
    .await
    .map_err(|error| Status::internal(format!("finish image preparation: {error}")))?
}

#[cfg(test)]
mod tests;
