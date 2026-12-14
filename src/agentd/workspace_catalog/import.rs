//! One cutover transaction under the destination writer lock and verified
//! legacy source lease. Only the active catalog is an admission receipt.
use std::{
    fs::{self, File},
    io::{self, Read},
    ops::ControlFlow,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};

use gitterm_core::{
    backup,
    state_lock::{self, StateLock},
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::iced_retirement::{self, CatalogDrain, IcedQuiescence};

use super::{disk, Activation, Catalog, CatalogError, Result, Snapshot, SourceFile, WRITER_LOCK};

const LEGACY_DOCUMENT: &str = gitterm_core::workspace_document::LEGACY_WORKSPACES_FILE;
const SOURCE_COPY: &str = "workspace-catalog-source";
const IMPORT_RECEIPT: &str = ".workspace-catalog-import.json";

pub struct ImportPaths {
    pub source: PathBuf,
    pub agent: PathBuf,
    pub legacy_live_record: PathBuf,
    pub backups: PathBuf,
}

impl ImportPaths {
    pub(super) fn for_agent(agent: &Path, source: &Path) -> Result<Self> {
        let home = dirs::home_dir().ok_or_else(|| {
            CatalogError::Invalid("cannot locate the desktop home directory".into())
        })?;
        let presentation = std::env::var_os("GITTERM_GPUI_CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config/gitterm-gpui"));
        let backups = source
            .parent()
            .ok_or_else(|| CatalogError::Invalid("legacy source root has no parent".into()))?;
        Ok(Self {
            source: source.to_path_buf(),
            agent: agent.to_path_buf(),
            legacy_live_record: presentation.join("live-activation.json"),
            backups: backups.join("gitterm-v6-backups"),
        })
    }
}

#[derive(Deserialize)]
struct LegacyLiveRecord {
    root: PathBuf,
    backup: PathBuf,
}

#[derive(Deserialize, Serialize)]
struct BackupReceipt {
    #[serde(flatten)]
    activation: Activation,
    #[serde(default)]
    preparing: bool,
}

/// This operation holds OS locks and may copy a full Live backup. Call it
/// on a blocking thread. A cancelled backup never activates the catalog.
pub fn activate(
    paths: &ImportPaths,
    options: &CatalogDrain,
    progress: impl FnMut(u64, u64, u64, u64) -> ControlFlow<()>,
) -> Result<Snapshot> {
    activate_with(
        paths,
        |source| iced_retirement::acquire_for_catalog(source, options),
        progress,
    )
}

fn activate_with(
    paths: &ImportPaths,
    drain: impl FnOnce(&Path) -> std::result::Result<IcedQuiescence, String>,
    progress: impl FnMut(u64, u64, u64, u64) -> ControlFlow<()>,
) -> Result<Snapshot> {
    let agent = state_lock::resolve_root(&paths.agent)
        .map_err(|error| context(&paths.agent, "resolve agent catalog root", error))?;
    let owner =
        StateLock::acquire_named_in_existing_root(&agent, WRITER_LOCK).map_err(disk::lock_error)?;
    activate_on_writer_with(paths, &owner, None, drain, progress).map(|catalog| catalog.snapshot)
}

pub(super) fn activate_on_writer(
    paths: &ImportPaths,
    owner: &StateLock,
    options: &CatalogDrain,
    replace_catalog_id: Option<&str>,
    progress: impl FnMut(u64, u64, u64, u64) -> ControlFlow<()>,
) -> Result<Catalog> {
    activate_on_writer_with(
        paths,
        owner,
        replace_catalog_id,
        |source| iced_retirement::acquire_for_catalog(source, options),
        progress,
    )
}

fn activate_on_writer_with(
    paths: &ImportPaths,
    owner: &StateLock,
    replace_catalog_id: Option<&str>,
    drain: impl FnOnce(&Path) -> std::result::Result<IcedQuiescence, String>,
    progress: impl FnMut(u64, u64, u64, u64) -> ControlFlow<()>,
) -> Result<Catalog> {
    let agent = state_lock::resolve_root(&paths.agent)
        .map_err(|error| context(&paths.agent, "resolve agent catalog root", error))?;
    if owner.root() != agent {
        return Err(CatalogError::Invalid("agent catalog root changed".into()));
    }
    disk::with_document_lock(owner, || {
        let previous = match disk::load(owner) {
            Ok(catalog) if catalog.snapshot.activation.source == paths.source => {
                let activation = &catalog.snapshot.activation;
                if replace_catalog_id.is_none()
                    || activation.replaces.as_deref() == replace_catalog_id
                {
                    disk::sync_root(owner)?;
                    return Ok(catalog);
                }
                if Some(catalog.snapshot.catalog_id.as_str()) != replace_catalog_id {
                    return Err(CatalogError::Target);
                }
                Some(catalog)
            }
            Ok(_) => {
                return Err(CatalogError::Invalid(
                    "catalog already activated for a different source".into(),
                ))
            }
            Err(CatalogError::Inactive) if replace_catalog_id.is_none() => None,
            Err(error) => return Err(error),
        };
        let source = state_lock::resolve_root(&paths.source)
            .map_err(|error| context(&paths.source, "resolve legacy catalog root", error))?;
        if source != paths.source || separate(&paths.agent, &source)? != agent {
            return Err(CatalogError::Invalid("legacy catalog root changed".into()));
        }
        let lease = drain(&source).map_err(CatalogError::Invalid)?;
        if lease.source_root() != source {
            return Err(CatalogError::Invalid(
                "legacy catalog root changed while draining".into(),
            ));
        }
        let mut activation = Activation {
            source,
            source_identity: lease.source_identity(),
            backup: None,
            source_file: None,
            replaces: replace_catalog_id.map(str::to_owned),
        };
        verify_source_identity(&activation)?;
        let source_file = activation.source.join(LEGACY_DOCUMENT);
        let saved_source = read_legacy_document(&source_file)?;
        let document = match &saved_source {
            Some((bytes, fingerprint)) => {
                activation.source_file = Some(fingerprint.clone());
                serde_json::from_slice(bytes).map_err(|error| {
                    CatalogError::Invalid(format!(
                        "decode {} at line {}, column {}",
                        source_file.display(),
                        error.line(),
                        error.column()
                    ))
                })?
            }
            None => {
                verify_empty_source(&activation.source)?;
                json!({"active_workspace": 0, "workspaces": []})
                    .as_object()
                    .expect("empty workspace document")
                    .clone()
            }
        };
        // Validate before starting an expensive backup.
        let mut catalog = Catalog::imported(activation.clone(), document)?;
        if activation.source_identity.is_some() {
            activation.backup = Some(verified_backup(paths, owner, &activation, progress)?);
        }
        verify_source_identity(&activation)?;
        if let Some((bytes, fingerprint)) = saved_source {
            disk::persist_bytes(owner, &source_copy(owner.root(), &fingerprint), &bytes)?;
        }
        if let Some(previous) = previous {
            let replaced_id = uuid::Uuid::parse_str(&previous.snapshot.catalog_id)
                .map_err(|_| CatalogError::Invalid("invalid catalog archive identity".into()))?;
            let archive = owner
                .root()
                .join(format!("workspace-catalog-before-{replaced_id}.json"));
            disk::persist(owner, &archive, &previous)?;
        }
        catalog.snapshot.activation = activation;
        disk::save(owner, &catalog)?;
        drop(lease);
        Ok(catalog)
    })
}

fn source_copy(root: &Path, fingerprint: &SourceFile) -> PathBuf {
    root.join(format!("{SOURCE_COPY}-{}.json", fingerprint.sha256))
}

fn read_legacy_document(path: &Path) -> Result<Option<(Vec<u8>, SourceFile)>> {
    let mut file = match disk::open_regular(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(context(path, "open legacy workspaces", error)),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| context(path, "read legacy workspaces", error))?;
    let modified = file
        .metadata()
        .and_then(|meta| meta.modified())
        .map_err(|error| context(path, "stat legacy workspaces", error))?;
    let digest = ring::digest::digest(&ring::digest::SHA256, &bytes);
    let sha256 = digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let fingerprint = SourceFile {
        size: bytes.len() as u64,
        modified,
        sha256,
    };
    Ok(Some((bytes, fingerprint)))
}

pub(super) fn source_changed(activation: &Activation) -> bool {
    let result = fs::symlink_metadata(activation.source.join(LEGACY_DOCUMENT));
    match (&activation.source_file, result) {
        (None, Err(error)) if error.kind() == io::ErrorKind::NotFound => false,
        (Some(record), Ok(meta)) => {
            !meta.is_file()
                || meta.len() != record.size
                || meta.modified().ok() != Some(record.modified)
        }
        _ => true,
    }
}

fn verify_empty_source(source: &Path) -> Result<()> {
    let entries = match fs::read_dir(source) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(context(source, "inspect legacy state", error)),
    };
    // The retirement lease itself can create lock files in an empty root.
    for entry in entries {
        let entry = entry.map_err(|error| context(source, "inspect legacy state", error))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !matches!(
            name.as_ref(),
            ".task-host.lock" | ".workspaces.lock" | ".agent-tasks.lock" | ".iced-retirement.lock"
        ) {
            return Err(CatalogError::Invalid(format!(
                "{} is missing {LEGACY_DOCUMENT} but contains {name}; restore the workspace source and retry activation",
                source.display()
            )));
        }
    }
    Ok(())
}

fn separate(path: &Path, root: &Path) -> Result<PathBuf> {
    state_lock::separate_agent_root(path, root)
        .map_err(|error| context(path, "verify root separation", error))
}

fn verify_source_identity(activation: &Activation) -> Result<()> {
    let path = &activation.source;
    let identity = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Some((meta.dev(), meta.ino())),
        Ok(_) => {
            return Err(CatalogError::Invalid(format!(
                "unverified legacy root {}",
                path.display()
            )))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(context(path, "verify legacy root", error)),
    };
    if identity != activation.source_identity {
        return Err(CatalogError::Invalid(format!(
            "legacy root {} changed during catalog activation",
            path.display()
        )));
    }
    Ok(())
}

fn verified_backup(
    paths: &ImportPaths,
    owner: &StateLock,
    activation: &Activation,
    progress: impl FnMut(u64, u64, u64, u64) -> ControlFlow<()>,
) -> Result<PathBuf> {
    let source = &activation.source;
    let receipt_path = if let Some(replaces) = &activation.replaces {
        let id = uuid::Uuid::parse_str(replaces)
            .map_err(|_| CatalogError::Invalid("invalid previous catalog identity".into()))?;
        owner
            .root()
            .join(format!(".workspace-catalog-import-{id}.json"))
    } else {
        owner.root().join(IMPORT_RECEIPT)
    };
    let check_backup_path = |backup: &Path| -> Result<()> {
        if separate(backup, source)? != backup || separate(backup, owner.root())? != backup {
            return Err(CatalogError::Invalid("Live backup path is aliased".into()));
        }
        Ok(())
    };
    let mut recorded = None;
    if let Some(pending) = read_optional::<BackupReceipt>(&receipt_path)? {
        if pending.activation.source != *source
            || pending.activation.source_identity != activation.source_identity
        {
            return Err(CatalogError::Invalid(
                "pending catalog import belongs to a different source".into(),
            ));
        }
        let backup = pending
            .activation
            .backup
            .ok_or_else(|| CatalogError::Invalid("pending catalog import has no backup".into()))?;
        check_backup_path(&backup)?;
        if pending.preparing {
            let completed = backup
                .join(backup::COMPLETE)
                .try_exists()
                .map_err(|error| context(&backup, "inspect backup completion marker", error))?;
            if completed {
                recorded = Some(backup);
            } else {
                backup::remove_incomplete_reservation(&paths.backups, &backup).map_err(
                    |error| context(&backup, "recover incomplete catalog backup", error),
                )?;
            }
        } else {
            recorded = Some(backup);
        }
    } else if activation.replaces.is_none() {
        let record = separate(&paths.legacy_live_record, source)?;
        if record != paths.legacy_live_record || separate(&record, owner.root())? != record {
            return Err(CatalogError::Invalid(
                "legacy Live activation record path is aliased".into(),
            ));
        }
        if let Some(record) = read_optional::<LegacyLiveRecord>(&record)? {
            if state_lock::resolve_root(&record.root)
                .map_err(|error| context(&record.root, "resolve recorded Live root", error))?
                != *source
            {
                return Err(CatalogError::Invalid(
                    "legacy Live record belongs to a different source".into(),
                ));
            }
            recorded = Some(record.backup);
        }
    }
    let backup = match recorded {
        Some(backup) => backup,
        None => {
            let parent = separate(&paths.backups, source)?;
            let parent = separate(&parent, owner.root())?;
            if parent != paths.backups {
                return Err(CatalogError::Invalid(
                    "Live backup directory is aliased".into(),
                ));
            }
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            match builder.create(&parent) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(context(&parent, "create Live backup directory", error)),
            }
            backup::create_with_reservation(source, &parent, progress, |destination| {
                disk::persist(
                    owner,
                    &receipt_path,
                    &BackupReceipt {
                        activation: Activation {
                            backup: Some(destination.into()),
                            ..activation.clone()
                        },
                        preparing: true,
                    },
                )
                .map_err(|error| io::Error::other(format!("save planned backup: {error:?}")))
            })
            .map_err(|error| context(&parent, "create Live backup", error))?
            .path()
            .to_owned()
        }
    };
    check_backup_path(&backup)?;
    backup::verify(&backup, source)
        .map_err(|error| context(&backup, "verify Live backup", error))?;
    disk::persist(
        owner,
        &receipt_path,
        &BackupReceipt {
            activation: Activation {
                backup: Some(backup.clone()),
                ..activation.clone()
            },
            preparing: false,
        },
    )?;
    Ok(backup)
}

fn read_optional<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let file: File = match disk::open_regular(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(context(path, "read import input", error)),
    };
    serde_json::from_reader(io::BufReader::new(file))
        .map(Some)
        .map_err(|error| {
            CatalogError::Invalid(format!(
                "decode {} at line {}, column {}",
                path.display(),
                error.line(),
                error.column()
            ))
        })
}

fn context(path: &Path, action: &str, error: io::Error) -> CatalogError {
    CatalogError::Io(format!("{action} {}: {error}", path.display()))
}

#[cfg(test)]
mod tests;
