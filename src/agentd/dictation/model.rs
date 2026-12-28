//! One-time, verified copy into the agent's private model directory.

use std::{
    fs::{self, DirBuilder, File, Metadata, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::Backend;
use crate::agentd::{
    protocol::v6::DictationModel,
    state_handoff::{open_regular, read_optional, resume_identity, verify_source_identity},
    update::files::{fully_sync, hash_reader, write_synced},
    workspace_catalog::Activation,
};

pub(super) const FILE_NAME: &str = "ggml-base.en.bin";
const RECEIPT: &str = "stt-model-receipt.json";
pub(super) const DOWNLOAD_STAGE: &str = ".staging-install";
const PENDING: &str = ".stt-model-pending.json";
const MIN_SIZE: u64 = 10_000_000;
const MAX_SIZE: u64 = 4_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Origin {
    Transfer,
    Placed,
    Install,
}

#[derive(Debug, Deserialize, Serialize)]
struct Receipt {
    origin: Origin,
    source: PathBuf,
    source_inode: u64,
    source_size: u64,
    source_mtime: SystemTime,
    sha256: String,
    inode: u64,
    size: u64,
    mtime: SystemTime,
    format: String,
    agent_version: String,
    at: SystemTime,
}

impl Receipt {
    fn matches(&self, metadata: &Metadata) -> bool {
        self.inode == metadata.ino()
            && self.size == metadata.len()
            && metadata.modified().is_ok_and(|time| time == self.mtime)
    }

    fn replaces(&self, current: Option<&Metadata>) -> bool {
        match (self.origin, current) {
            (Origin::Transfer, None) => true,
            (Origin::Install, None) => self.source_inode == 0,
            (Origin::Placed | Origin::Install, Some(current)) => {
                self.source_inode == current.ino()
                    && self.source_size == current.len()
                    && current
                        .modified()
                        .is_ok_and(|mtime| self.source_mtime == mtime)
            }
            _ => false,
        }
    }

    fn model(&self) -> DictationModel {
        DictationModel {
            file_name: FILE_NAME.into(),
            sha256: self.sha256.clone(),
            bytes: self.size,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
struct Pending {
    id: Uuid,
    origin: Origin,
    source: PathBuf,
    verified: Option<Receipt>,
}

impl Pending {
    fn stage(&self, dir: &Path) -> PathBuf {
        if self.origin == Origin::Install {
            dir.join(DOWNLOAD_STAGE)
        } else {
            dir.join(format!(".staging-{}", self.id))
        }
    }
}

pub(super) fn private_directory(path: &Path) -> Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error).context("create the private model directory"),
    }
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.mode() & 0o022 != 0 || meta.uid() != owner_uid() {
        bail!("Only the agent user may write to the agent model directory");
    }
    Ok(())
}

fn owner_uid() -> u32 {
    // SAFETY: geteuid has no arguments and does not access Rust memory.
    unsafe { libc::geteuid() }
}

fn verify_file(file: &File, owner: u32) -> Result<Metadata> {
    let metadata = owned_model(file, owner)?;
    if !(MIN_SIZE..=MAX_SIZE).contains(&metadata.len()) {
        bail!("The speech model size must be between 10 MB and 4 GB");
    }
    Ok(metadata)
}

fn owned_model(file: &File, owner: u32) -> Result<Metadata> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.uid() != owner {
        bail!("The speech model must be a regular, singly linked file owned by the agent user");
    }
    Ok(metadata)
}

fn open_model_entry(path: &Path) -> Result<Option<File>> {
    match open_regular(path) {
        Ok(file) => {
            owned_model(&file, owner_uid())?;
            Ok(Some(file))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("Open speech model without following links"),
    }
}

fn open_model(path: &Path) -> Result<Option<File>> {
    let file = open_model_entry(path)?;
    if let Some(file) = &file {
        verify_file(file, owner_uid())?;
    }
    Ok(file)
}

fn check_header(file: &mut File) -> Result<()> {
    // The locked whisper.cpp reader asserts that the text and audio state
    // sizes agree. Reject inconsistent dimensions before calling it.
    let mut bytes = [0; 48];
    file.read_exact(&mut bytes)?;
    let field =
        |index: usize| u32::from_le_bytes(bytes[index * 4..index * 4 + 4].try_into().unwrap());
    if field(0) != 0x67676d6c {
        bail!("The speech model has an invalid GGML magic number");
    }
    let state = field(3);
    let head_fits = |head| head > 0 && state.is_multiple_of(head);
    if !(50_000..=55_000).contains(&field(1))
        || !(1..=1500).contains(&field(2))
        || !matches!(state, 384 | 512 | 768 | 1024 | 1280)
        || !head_fits(field(4))
        || !matches!(field(5), 4 | 6 | 12 | 24 | 32)
        || !(1..=448).contains(&field(6))
        || field(7) != state
        || !head_fits(field(8))
        || !(1..=32).contains(&field(9))
        || !matches!(field(10), 80 | 128)
    {
        bail!("The speech model has incompatible Whisper hyperparameters");
    }
    file.rewind()?;
    Ok(())
}

fn read_record<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    read_optional(path).map_err(|error| anyhow::anyhow!("{error}"))
}

fn write_record(path: &Path, record: &impl Serialize) -> Result<()> {
    write_synced(path, 0o600, |file| Ok(serde_json::to_writer(file, record)?))
}

fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)?
        .sync_all()
        .context("Sync the speech model directory")
}

fn staged_file(path: &Path) -> Result<File> {
    let file = open_staging(path)?;
    file.set_len(0)?;
    Ok(file)
}

pub(super) fn open_staging(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.uid() != owner_uid()
        || meta.mode() & 0o777 != 0o600
    {
        bail!("The speech model staging file must be regular and owner-only (0600)");
    }
    Ok(file)
}

pub(super) fn prepare(
    agent_root: &Path,
    desktop: Option<&Activation>,
    backend: &dyn Backend,
    preparing: impl FnOnce(),
) -> Result<Option<DictationModel>> {
    let dir = agent_root.join("models");
    private_directory(&dir)?;
    let destination = dir.join(FILE_NAME);
    let receipt_path = dir.join(RECEIPT);
    let pending_path = dir.join(PENDING);
    let mut receipt: Option<Receipt> = read_record(&receipt_path)?;
    let mut current = open_model_entry(&destination)?;
    let current_metadata = current.as_ref().map(File::metadata).transpose()?;
    let mut recorded: Option<Pending> = read_record(&pending_path)?;

    // Finish a publish interrupted between validation, rename and the final
    // receipt. The normal READY path reads metadata only.
    if let Some((pending, verified)) = recorded
        .as_ref()
        .and_then(|pending| Some((pending, pending.verified.as_ref()?)))
    {
        let staged = pending.stage(&dir);
        match open_model(&staged)? {
            Some(mut file) if verified.replaces(current_metadata.as_ref()) => {
                preparing();
                if let Err(error) = verify_prepared(&mut file, verified) {
                    // Damaged since it was checked: the next check copies again.
                    fs::remove_file(&staged)?;
                    clear_pending(&dir)?;
                    return Err(error);
                }
                let model = activate(&dir, &staged, &destination, verified)?;
                return prepared(&dir, model, None);
            }
            Some(_) => {
                // A newer owner placement takes precedence even if it
                // arrived after verification and before the next start.
                fs::remove_file(&staged)?;
                clear_pending(&dir)?;
                recorded = None;
            }
            None => {
                if current_metadata
                    .as_ref()
                    .is_some_and(|meta| verified.matches(meta))
                {
                    preparing();
                    verify_prepared(current.as_mut().unwrap(), verified)?;
                    let model = publish(&dir, verified)?;
                    return prepared(&dir, model, None);
                }
                // The activated copy was since removed or replaced. Keep
                // the transfer history before considering a new placement.
                publish(&dir, verified)?;
                receipt = recorded.take().and_then(|pending| pending.verified);
            }
        }
    }

    if let (Some(receipt), Some(meta)) = (&receipt, &current_metadata) {
        if receipt.matches(meta) {
            return prepared(&dir, receipt.model(), recorded.as_ref());
        }
    }

    let (source, origin, mut input) = if let Some(current) = current {
        (destination.clone(), Origin::Placed, current)
    } else if receipt.is_some() {
        return Ok(None);
    } else if let Some(desktop) = desktop {
        let recorded = resume_identity(&desktop.source, desktop.source_identity);
        let source_dir = desktop.source.join("models");
        match fs::symlink_metadata(&source_dir) {
            Ok(meta) if !meta.is_dir() || meta.uid() != owner_uid() => {
                bail!("The historical speech model directory must be owned by the agent user");
            }
            Ok(_) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).context("Inspect the historical speech model directory")
            }
        }
        verify_source_identity(&desktop.source, recorded, "speech model transfer")
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let source = source_dir.join(FILE_NAME);
        let Some(input) = open_model(&source)? else {
            return Ok(None);
        };
        (source, Origin::Transfer, input)
    } else {
        return Ok(None);
    };

    preparing();
    let mut pending = match recorded {
        Some(recorded) if recorded.source == source && recorded.origin == origin => recorded,
        Some(recorded) => {
            let abandoned = recorded.stage(&dir);
            match fs::remove_file(abandoned) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => {
                    return Err(error).context("Remove superseded speech model staging file")
                }
            }
            new_pending(&pending_path, source.clone(), origin)?
        }
        None => new_pending(&pending_path, source.clone(), origin)?,
    };
    let staged = dir.join(format!(".staging-{}", pending.id));
    let before = verify_file(&input, owner_uid())?;
    check_header(&mut input)?;
    let sha256 = hash_reader(&mut (&mut input).take(before.len() + 1))?;
    input.seek(SeekFrom::Start(0))?;

    let mut copy = staged_file(&staged)?;
    let copied = copy_verified(&mut input, &before, &sha256, &mut copy, &staged, backend)
        .inspect_err(|_| {
            // Do not leave a partial or refused copy filling the disk. Its
            // pending record stays, so the next attempt reuses the name.
            if let Err(error) = fs::remove_file(&staged) {
                eprintln!("could not remove the speech model staging file: {error}");
            }
        })?;

    let verified = Receipt {
        origin,
        source,
        source_inode: before.ino(),
        source_size: before.len(),
        source_mtime: before.modified()?,
        sha256,
        inode: copy.metadata()?.ino(),
        size: copied,
        mtime: copy.metadata()?.modified()?,
        format: "ggml".into(),
        agent_version: crate::agentd::config::AGENT_VERSION.into(),
        at: SystemTime::now(),
    };
    pending.verified = Some(verified);
    write_record(&pending_path, &pending)?;
    let model = activate(
        &dir,
        &staged,
        &destination,
        pending.verified.as_ref().unwrap(),
    )?;
    prepared(&dir, model, None)
}

fn prepared(
    dir: &Path,
    model: DictationModel,
    pending: Option<&Pending>,
) -> Result<Option<DictationModel>> {
    if pending.is_none_or(|pending| pending.origin != Origin::Install) {
        match fs::remove_file(dir.join(DOWNLOAD_STAGE)) {
            Ok(()) => sync_directory(dir)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => {
                eprintln!(
                    "could not remove leftover speech model download {DOWNLOAD_STAGE}: {error}"
                );
            }
        }
    }
    Ok(Some(model))
}

fn copy_verified(
    input: &mut File,
    before: &fs::Metadata,
    sha256: &str,
    copy: &mut File,
    staged: &Path,
    backend: &dyn Backend,
) -> Result<u64> {
    let copied =
        io::copy(&mut input.take(before.len() + 1), copy).context("Copy the speech model")?;
    fully_sync(copy).context("Save the speech model copy")?;
    copy.rewind()?;
    if copied != before.len()
        || before.modified()? != input.metadata()?.modified()?
        || hash_reader(copy)? != sha256
    {
        bail!("The speech model changed while being copied");
    }
    copy.rewind()?;
    check_header(copy)?;
    backend.verify_model(staged).map_err(anyhow::Error::msg)?;
    Ok(copied)
}

fn new_pending(path: &Path, source: PathBuf, origin: Origin) -> Result<Pending> {
    let pending = Pending {
        id: Uuid::new_v4(),
        origin,
        source,
        verified: None,
    };
    write_record(path, &pending)?;
    Ok(pending)
}

fn verify_prepared(file: &mut File, receipt: &Receipt) -> Result<()> {
    if !receipt.matches(&file.metadata()?)
        || hash_reader(&mut file.take(receipt.size + 1))? != receipt.sha256
    {
        bail!("The staged speech model changed after verification");
    }
    Ok(())
}

fn activate(
    dir: &Path,
    staged: &Path,
    destination: &Path,
    receipt: &Receipt,
) -> Result<DictationModel> {
    let current = open_model_entry(destination)?
        .as_ref()
        .map(File::metadata)
        .transpose()?;
    if !receipt.replaces(current.as_ref()) {
        bail!("The agent speech model changed while being verified");
    }
    gitterm_core::atomic_file::replace_file_atomically(staged, destination)?;
    sync_directory(dir)?;
    publish(dir, receipt)
}

fn publish(dir: &Path, receipt: &Receipt) -> Result<DictationModel> {
    write_record(&dir.join(RECEIPT), receipt)?;
    clear_pending(dir)?;
    Ok(receipt.model())
}

fn clear_pending(dir: &Path) -> Result<()> {
    fs::remove_file(dir.join(PENDING))?;
    sync_directory(dir)
}

pub(super) fn install_destination(dir: &Path) -> Result<Option<Metadata>> {
    let receipt: Option<Receipt> = read_record(&dir.join(RECEIPT))?;
    let current = open_model_entry(&dir.join(FILE_NAME))?
        .map(|file| file.metadata())
        .transpose()?;
    if receipt.is_some_and(|receipt| current.as_ref().is_some_and(|meta| receipt.matches(meta))) {
        bail!("A verified speech model is already installed");
    }
    Ok(current)
}

pub(super) fn verify_download(
    file: &mut File,
    staged: &Path,
    pin: &gitterm_core::dictation::SpeechModel,
    backend: &dyn Backend,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Metadata> {
    fully_sync(file)?;
    let verified = owned_model(file, owner_uid())?;
    file.rewind()?;
    if verified.len() != pin.bytes || hash_reader(&mut file.take(pin.bytes + 1))? != pin.sha256 {
        fs::remove_file(staged)?;
        bail!("The downloaded speech model does not match the pinned size and SHA-256");
    }
    if cancel.is_cancelled() {
        bail!("Speech model download stopped");
    }
    file.rewind()?;
    check_header(file)?;
    // Trial-load exactly the inode that was hashed, even if the path changes.
    let path = PathBuf::from(format!("/dev/fd/{}", file.as_raw_fd()));
    backend.verify_model(&path).map_err(anyhow::Error::msg)?;
    Ok(verified)
}

pub(super) fn publish_download(
    dir: &Path,
    metadata: &Metadata,
    before: Option<Metadata>,
    pin: &gitterm_core::dictation::SpeechModel,
) -> Result<DictationModel> {
    let pending_path = dir.join(PENDING);
    let destination = dir.join(FILE_NAME);
    let staged = dir.join(DOWNLOAD_STAGE);
    let source = PathBuf::from(pin.url);
    let receipt = Receipt {
        origin: Origin::Install,
        source: source.clone(),
        source_inode: before.as_ref().map_or(0, MetadataExt::ino),
        source_size: before.as_ref().map_or(0, Metadata::len),
        source_mtime: before.map_or(Ok(SystemTime::UNIX_EPOCH), |meta| meta.modified())?,
        sha256: pin.sha256.into(),
        inode: metadata.ino(),
        size: metadata.len(),
        mtime: metadata.modified()?,
        format: "ggml".into(),
        agent_version: crate::agentd::config::AGENT_VERSION.into(),
        at: SystemTime::now(),
    };
    if !open_model(&staged)?
        .map(|file| file.metadata())
        .transpose()?
        .is_some_and(|staged| receipt.matches(&staged))
    {
        bail!("The downloaded speech model changed before activation");
    }
    let current = open_model_entry(&destination)?
        .map(|file| file.metadata())
        .transpose()?;
    if !receipt.replaces(current.as_ref()) {
        bail!("The agent speech model changed while being downloaded");
    }
    if let Some(previous) =
        read_record::<Pending>(&pending_path)?.filter(|previous| previous.origin != Origin::Install)
    {
        match fs::remove_file(previous.stage(dir)) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error).context("Remove superseded speech model staging file"),
        }
    }
    let pending = Pending {
        id: Uuid::new_v4(),
        origin: Origin::Install,
        source,
        verified: Some(receipt),
    };
    write_record(&pending_path, &pending)?;
    activate(
        dir,
        &staged,
        &destination,
        pending.verified.as_ref().unwrap(),
    )
}

pub(super) fn open_verified(agent_root: &Path) -> Result<File> {
    let dir = agent_root.join("models");
    let receipt: Receipt =
        read_record(&dir.join(RECEIPT))?.context("The speech model receipt is missing")?;
    let file = open_model(&dir.join(FILE_NAME))?.context("The verified speech model is missing")?;
    if !receipt.matches(&file.metadata()?) {
        bail!("The speech model has changed since verification");
    }
    Ok(file)
}

#[cfg(test)]
mod tests;
