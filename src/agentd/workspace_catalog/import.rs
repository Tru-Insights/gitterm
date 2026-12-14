//! One cutover transaction under the destination writer lock and verified
//! legacy source lease. Only the active catalog is an admission receipt.
use std::{
    fs::{self, File},
    io,
    ops::ControlFlow,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};

use gitterm_core::{
    backup,
    state_lock::{self, StateLock},
};
use serde::Deserialize;
use serde_json::json;

use crate::iced_retirement::{self, CatalogDrain, IcedQuiescence};

use super::{disk, Activation, Catalog, CatalogError, Result, Snapshot, WRITER_LOCK};

const IMPORT_RECEIPT: &str = ".workspace-catalog-import.json";

pub struct ImportPaths {
    pub source: PathBuf,
    pub agent: PathBuf,
    pub legacy_live_record: PathBuf,
    pub backups: PathBuf,
}

#[derive(Deserialize)]
struct LegacyLiveRecord {
    root: PathBuf,
    backup: PathBuf,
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
    let source = state_lock::resolve_root(&paths.source)
        .map_err(|error| context(&paths.source, "resolve legacy catalog root", error))?;
    let agent = separate(&paths.agent, &source)?;
    let owner =
        StateLock::acquire_named_in_existing_root(&agent, WRITER_LOCK).map_err(disk::lock_error)?;
    activate_on_writer_with(paths, &owner, drain, progress)
}

pub(super) fn activate_on_writer(
    paths: &ImportPaths,
    owner: &StateLock,
    options: &CatalogDrain,
    progress: impl FnMut(u64, u64, u64, u64) -> ControlFlow<()>,
) -> Result<Snapshot> {
    activate_on_writer_with(
        paths,
        owner,
        |source| iced_retirement::acquire_for_catalog(source, options),
        progress,
    )
}

fn activate_on_writer_with(
    paths: &ImportPaths,
    owner: &StateLock,
    drain: impl FnOnce(&Path) -> std::result::Result<IcedQuiescence, String>,
    progress: impl FnMut(u64, u64, u64, u64) -> ControlFlow<()>,
) -> Result<Snapshot> {
    let source = state_lock::resolve_root(&paths.source)
        .map_err(|error| context(&paths.source, "resolve legacy catalog root", error))?;
    let agent = separate(&paths.agent, &source)?;
    if owner.root() != agent {
        return Err(CatalogError::Invalid("agent catalog root changed".into()));
    }
    disk::with_document_lock(owner, || {
        match disk::load(owner) {
            Ok(catalog) if catalog.snapshot.activation.source == source => {
                disk::sync_root(owner)?;
                return Ok(catalog.snapshot);
            }
            Ok(_) => {
                return Err(CatalogError::Invalid(
                    "catalog already activated for a different source".into(),
                ))
            }
            Err(CatalogError::Inactive) => {}
            Err(error) => return Err(error),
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
        };
        verify_source_identity(&activation)?;
        let source_file = activation.source.join("workspaces.json");
        let document = read_optional(&source_file)?.unwrap_or_else(|| {
            json!({"active_workspace": 0, "workspaces": []})
                .as_object()
                .expect("empty workspace document")
                .clone()
        });
        // Validate before starting an expensive backup.
        let mut catalog = Catalog::imported(activation.clone(), document)?;
        if activation.source_identity.is_some() {
            activation.backup = Some(verified_backup(paths, owner, &activation, progress)?);
        }
        verify_source_identity(&activation)?;
        catalog.snapshot.activation = activation;
        disk::save(owner, &catalog)?;
        drop(lease);
        Ok(catalog.snapshot)
    })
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
    let receipt = owner.root().join(IMPORT_RECEIPT);
    let recorded =
        if let Some(pending) = read_optional::<Activation>(&receipt)? {
            if pending.source != *source || pending.source_identity != activation.source_identity {
                return Err(CatalogError::Invalid(
                    "pending catalog import belongs to a different source".into(),
                ));
            }
            Some(pending.backup.ok_or_else(|| {
                CatalogError::Invalid("pending catalog import has no backup".into())
            })?)
        } else {
            let record = separate(&paths.legacy_live_record, source)?;
            if record != paths.legacy_live_record || separate(&record, owner.root())? != record {
                return Err(CatalogError::Invalid(
                    "legacy Live activation record path is aliased".into(),
                ));
            }
            match read_optional::<LegacyLiveRecord>(&record)? {
                Some(record)
                    if state_lock::resolve_root(&record.root).map_err(|error| {
                        context(&record.root, "resolve recorded Live root", error)
                    })? == *source =>
                {
                    Some(record.backup)
                }
                Some(_) => {
                    return Err(CatalogError::Invalid(
                        "legacy Live record belongs to a different source".into(),
                    ))
                }
                None => None,
            }
        };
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
            backup::create_with_progress(source, &parent, true, progress)
                .map_err(|error| context(&parent, "create Live backup", error))?
                .path()
                .to_owned()
        }
    };
    let verified = separate(&backup, source)?;
    if verified != backup || separate(&verified, owner.root())? != verified {
        return Err(CatalogError::Invalid("Live backup path is aliased".into()));
    }
    backup::verify(&backup, source)
        .map_err(|error| context(&backup, "verify Live backup", error))?;
    disk::persist(
        owner,
        &receipt,
        &Activation {
            backup: Some(backup.clone()),
            ..activation.clone()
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
