use std::{collections::BTreeMap, os::unix::fs::MetadataExt, path::Path};

use gitterm_core::state_lock::{same_saved_directory, StateLock};

use crate::agentd::{
    stage4::{
        floor::Stage4Floor,
        host::DesktopSource,
        receipt::{self, HandoffReceipt, ReceiptState, SourceRecord},
    },
    state_handoff::{self, Result},
};

use super::work::{
    bad, check_source, metadata, new_receipt, private_dir, rename, stage_directory, sync_dir,
    write_stage,
};

const HANDOFF: &str = "b";
const DIRECTORIES: [&str; 2] = ["browser-profile", "recordings"];
const CONFIG: &str = "browser.json";

pub(super) fn check_update_stores(root: &Path) -> anyhow::Result<()> {
    use anyhow::Context as _;

    state_handoff::read_optional::<gitterm_browser::browser_engine::BrowserEngineConfig>(
        &root.join(CONFIG),
    )
    .map_err(|error| anyhow::anyhow!("{error}"))?;
    for name in DIRECTORIES {
        let path = root.join(name);
        if path.try_exists()? {
            std::fs::read_dir(&path)
                .with_context(|| format!("open moved browser store {}", path.display()))?;
        }
    }
    Ok(())
}

pub(in crate::agentd) fn activate(
    lock: &StateLock,
    source: &DesktopSource,
    floor: &Stage4Floor,
) -> Result<HandoffReceipt> {
    activate_after_release(lock, source, floor, profile_released)
}

pub(super) fn activate_after_release(
    lock: &StateLock,
    source: &DesktopSource,
    floor: &Stage4Floor,
    verify_profile: impl Fn(&Path) -> Result<()>,
) -> Result<HandoffReceipt> {
    if let Some(saved) = super::work::active(lock.root(), HANDOFF, source)? {
        return Ok(saved);
    }
    state_handoff::separate(lock.root(), &source.root)?;
    state_handoff::verify_source_identity(&source.root, source.identity, "the browser move")?;
    let agent = lock.root();
    let mut saved = match receipt::load(lock, HANDOFF)? {
        Some(saved) => {
            check_source(&saved, source)?;
            if saved.state != ReceiptState::Staged {
                return Err(bad("Unexpected browser migration receipt state"));
            }
            saved
        }
        None => prepare(lock, source)?,
    };
    let staging = stage_directory(lock, HANDOFF, &saved.id)?;
    let moves: BTreeMap<String, (u64, u64)> = serde_json::from_value(
        saved
            .extra
            .get("moves")
            .cloned()
            .ok_or_else(|| bad("Missing browser move manifest"))?,
    )
    .map_err(|error| bad(format!("Decode browser move manifest: {error}")))?;
    if moves
        .keys()
        .any(|name| !DIRECTORIES.contains(&name.as_str()))
    {
        return Err(bad(
            "Browser move manifest contains an unexpected directory",
        ));
    }
    let mut pending = Vec::new();
    for name in DIRECTORIES {
        let from = source.root.join(name);
        let to = agent.join(name);
        let from_id = directory_id(&from)?;
        let to_id = directory_id(&to)?;
        let expected = moves.get(name).copied();
        match (from_id, to_id, expected) {
            (None, None, None) => {}
            (Some(id), None, Some(expected)) if same_saved_directory(expected, id) => {
                if id.0 != lock.identity().0 {
                    return Err(bad(format!(
                        "Browser data at {} and {} are on different volumes; select an agent root on the same volume and retry",
                        from.display(), agent.display(),
                    )));
                }
                if name == "browser-profile" {
                    verify_profile(&from)?;
                }
                pending.push((from, to));
            }
            (None, Some(id), Some(expected)) if same_saved_directory(expected, id) => {
                if id.0 != lock.identity().0 {
                    return Err(bad(format!(
                        "Browser data at {} and {} are on different volumes; select an agent root on the same volume and retry",
                        to.display(), agent.display(),
                    )));
                }
                if name == "browser-profile" {
                    verify_profile(&to)?;
                }
            }
            _ => {
                return Err(bad(format!(
                    "Browser move conflicted with a change at {} or {}",
                    from.display(),
                    to.display()
                )))
            }
        }
    }
    for (from, to) in pending {
        rename(&from, &to)?;
    }
    let browser_config = agent.join(CONFIG);
    if let Some(record) = saved.files.first() {
        if metadata(&staging.join(CONFIG))?.is_some() {
            rename(&staging.join(CONFIG), &browser_config)?;
        }
        let current = state_handoff::read_source_file(&browser_config)?
            .map(|(_, fingerprint)| fingerprint.sha256);
        if current != record.sha256 {
            return Err(bad(format!(
                "Browser settings changed during the move at {}",
                browser_config.display()
            )));
        }
    }
    floor.raise(lock, HANDOFF)?;
    saved.state = ReceiptState::Active;
    receipt::save(lock, &saved)?;
    Ok(saved)
}

fn prepare(lock: &StateLock, source: &DesktopSource) -> Result<HandoffReceipt> {
    let mut saved = new_receipt(HANDOFF, source);
    let mut moves = BTreeMap::new();
    for name in DIRECTORIES {
        let path = source.root.join(name);
        if let Some(identity) = directory_id(&path)? {
            if identity.0 != lock.identity().0 {
                return Err(bad(format!(
                    "Browser data at {} and {} are on different volumes",
                    path.display(),
                    lock.root().display()
                )));
            }
            moves.insert(name, identity);
        }
    }
    for name in DIRECTORIES.into_iter().chain([CONFIG]) {
        let target = lock.root().join(name);
        if metadata(&target)?.is_some() {
            return Err(bad(format!(
                "Existing browser migration destination {}",
                target.display()
            )));
        }
    }
    let stage = stage_directory(lock, HANDOFF, &saved.id)?;
    private_dir(stage.parent().expect("browser staging parent"))?;
    private_dir(&stage)?;
    let config = source.root.join(CONFIG);
    if let Some((bytes, fingerprint)) = state_handoff::read_source_file(&config)? {
        write_stage(&stage.join(CONFIG), &bytes, fingerprint.modified)?;
        saved.files.push(SourceRecord {
            path: config,
            size: fingerprint.size,
            modified: fingerprint.modified,
            sha256: Some(fingerprint.sha256),
        });
    }
    saved.extra.insert(
        "moves".into(),
        serde_json::to_value(moves)
            .map_err(|error| bad(format!("Encode browser move manifest: {error}")))?,
    );
    sync_dir(&stage)?;
    sync_dir(stage.parent().expect("browser staging parent"))?;
    receipt::save(lock, &saved)?;
    Ok(saved)
}

fn directory_id(path: &Path) -> Result<Option<(u64, u64)>> {
    match metadata(path)? {
        Some(meta) if meta.is_dir() => Ok(Some((meta.dev(), meta.ino()))),
        Some(_) => Err(bad(format!(
            "Browser move requires a plain directory at {}",
            path.display()
        ))),
        None => Ok(None),
    }
}

fn profile_released(path: &Path) -> Result<()> {
    // Validate a directory before Chrome's lock check reads within it.
    if directory_id(path)?.is_some() {
        gitterm_browser::browser_control::verify_profile_released(path).map_err(|error| {
            bad(format!(
                "Close the GitTerm browser to finish moving it: {error}"
            ))
        })?;
    }
    Ok(())
}
