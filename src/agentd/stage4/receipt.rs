//! Per-handoff receipts. A store is used only while its receipt is
//! `active`. `pending` waits for an input (P waits for a GPUI root);
//! `staged` means the destination files are written and fsynced in a
//! staging directory and activation can resume from the receipt.

use std::path::{Path, PathBuf};

use gitterm_core::state_lock::StateLock;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::agentd::state_handoff::{self, HandoffError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptState {
    Pending,
    Staged,
    Active,
}

impl ReceiptState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Staged => "staged",
            Self::Active => "active",
        }
    }
}

/// One source file as the handoff read it. Token files record no digest
/// (their bytes are never fingerprinted by content).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRecord {
    pub path: PathBuf,
    pub size: u64,
    pub modified: std::time::SystemTime,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HandoffReceipt {
    pub handoff: String,
    pub id: String,
    pub source: PathBuf,
    pub source_identity: Option<(u64, u64)>,
    #[serde(default)]
    pub files: Vec<SourceRecord>,
    pub state: ReceiptState,
    /// The Stage 3 catalog receipt of P's tab additions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_receipt: Option<String>,
    /// Which import path ran (for example the settings carry-over).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

pub fn receipt_name(handoff: &str) -> String {
    format!("stage4-receipt-{handoff}.json")
}

pub fn receipt_path(root: &Path, handoff: &str) -> PathBuf {
    root.join(receipt_name(handoff))
}

/// The receipt of `handoff`, if any. A receipt in an unknown state does
/// not decode and is refused (plan §2.3).
pub fn load(lock: &StateLock, handoff: &str) -> Result<Option<HandoffReceipt>, HandoffError> {
    let path = receipt_path(lock.root(), handoff);
    let receipt = state_handoff::read_optional::<HandoffReceipt>(&path)?;
    if let Some(receipt) = &receipt {
        if receipt.handoff != handoff {
            return Err(HandoffError::Invalid(format!(
                "{} belongs to handoff {}",
                path.display(),
                receipt.handoff
            )));
        }
    }
    Ok(receipt)
}

pub fn save(lock: &StateLock, receipt: &HandoffReceipt) -> Result<(), HandoffError> {
    state_handoff::persist(lock, &receipt_path(lock.root(), &receipt.handoff), receipt)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(state: ReceiptState) -> HandoffReceipt {
        HandoffReceipt {
            handoff: "d".into(),
            id: "id-1".into(),
            source: "/source".into(),
            source_identity: Some((1, 2)),
            files: vec![SourceRecord {
                path: "/source/settings.json".into(),
                size: 3,
                modified: std::time::UNIX_EPOCH,
                sha256: Some("ab".into()),
            }],
            state,
            catalog_receipt: None,
            notes: vec!["carry-over".into()],
            extra: Map::new(),
        }
    }

    #[test]
    fn receipts_round_trip_with_their_state() {
        let dir = tempfile::tempdir().unwrap();
        let lock =
            StateLock::acquire_named_in_existing_root(dir.path(), ".stage4-state.lock").unwrap();
        assert_eq!(load(&lock, "d").unwrap(), None);
        for state in [
            ReceiptState::Pending,
            ReceiptState::Staged,
            ReceiptState::Active,
        ] {
            save(&lock, &receipt(state)).unwrap();
            assert_eq!(load(&lock, "d").unwrap(), Some(receipt(state)));
        }
    }

    #[test]
    fn unknown_state_and_foreign_handoff_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let lock =
            StateLock::acquire_named_in_existing_root(dir.path(), ".stage4-state.lock").unwrap();
        let mut value = serde_json::to_value(receipt(ReceiptState::Active)).unwrap();
        value["state"] = "replaced".into();
        std::fs::write(receipt_path(dir.path(), "d"), value.to_string()).unwrap();
        assert!(matches!(load(&lock, "d"), Err(HandoffError::Invalid(_))));
        save(&lock, &receipt(ReceiptState::Active)).unwrap();
        std::fs::rename(receipt_path(dir.path(), "d"), receipt_path(dir.path(), "p")).unwrap();
        assert!(matches!(load(&lock, "p"), Err(HandoffError::Invalid(_))));
    }
}
