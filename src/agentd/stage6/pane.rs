use std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration};

use gitterm_core::remote::task_host_link::PaneDeliveryResult;

use crate::agentd::{
    local_host::LocalHost,
    stage4::{
        host::{DesktopSource, Stage4Host},
        receipt::{self, HandoffReceipt, ReceiptState, SourceRecord},
    },
    state_handoff::{self, HandoffError, Result},
};

use super::work;

const HANDOFF: &str = "q";
const LEDGER: &str = "pane-deliveries.json";
const DRAIN: Duration = Duration::from_secs(10);

pub(in crate::agentd) async fn activate(
    host: Arc<Stage4Host>,
    source: DesktopSource,
    local: Arc<LocalHost>,
) -> Result<HandoffReceipt> {
    let verifying = host.clone();
    let verified_source = source.clone();
    if let Some(active) = host
        .jobs()
        .run(move || work::active(verifying.root(), HANDOFF, &verified_source))
        .await
        .map_err(writer_error)??
    {
        return Ok(active);
    }
    local.drain_pane_receipts(DRAIN).await;
    let writer = host.clone();
    host.jobs()
        .run(move || import(&writer, &source, &local))
        .await
        .map_err(writer_error)?
}

fn writer_error(error: crate::agentd::stage4::writer::WriterError) -> HandoffError {
    HandoffError::Io(format!("Q state writer: {error}"))
}

fn import(host: &Stage4Host, source: &DesktopSource, local: &LocalHost) -> Result<HandoffReceipt> {
    if let Some(active) = work::active(host.root(), HANDOFF, source)? {
        return Ok(active);
    }
    let writer = host.stage6_writer(source)?;
    state_handoff::separate(writer.root(), &source.root)?;
    state_handoff::verify_source_identity(&source.root, source.identity, "the pane receipt move")?;
    host.floor().raise(writer, HANDOFF)?;
    let path = source.root.join(LEDGER);
    let (mut saved, bytes) = match receipt::load(writer, HANDOFF)? {
        Some(saved) => {
            work::check_source(&saved, source)?;
            if saved.state != ReceiptState::Staged {
                return Err(work::bad("Unexpected Q receipt state"));
            }
            let stage = work::stage_directory(writer, HANDOFF, &saved.id)?;
            let bytes = state_handoff::read_source_file(&stage.join(LEDGER))?
                .map(|(bytes, fingerprint)| (bytes, fingerprint.sha256));
            let digest = bytes.as_ref().map(|(_, digest)| digest);
            if digest
                != saved
                    .files
                    .first()
                    .and_then(|record| record.sha256.as_ref())
            {
                return Err(work::bad("Staged pane receipts do not match their digest"));
            }
            (saved, bytes.map(|(bytes, _)| bytes))
        }
        None => {
            let mut saved = work::new_receipt(HANDOFF, source);
            let copy = state_handoff::read_source_file(&path)?;
            // Validate before creating a durable staging receipt. A corrupt
            // source can then be repaired and retried in place.
            decode(copy.as_ref().map(|(bytes, _)| bytes.as_slice()))?;
            let stage = work::stage_directory(writer, HANDOFF, &saved.id)?;
            work::private_dir(stage.parent().expect("Q staging parent"))?;
            work::private_dir(&stage)?;
            let bytes = if let Some((bytes, fingerprint)) = copy {
                work::write_stage(&stage.join(LEDGER), &bytes, fingerprint.modified)?;
                saved.files.push(SourceRecord {
                    path,
                    size: fingerprint.size,
                    modified: fingerprint.modified,
                    sha256: Some(fingerprint.sha256),
                });
                Some(bytes)
            } else {
                None
            };
            work::sync_dir(stage.parent().expect("Q staging parent"))?;
            receipt::save(writer, &saved)?;
            (saved, bytes)
        }
    };
    let pending = decode(bytes.as_deref())?;
    let provenance = local
        .import_pane_receipts(pending)
        .map_err(HandoffError::Io)?;
    #[cfg(test)]
    super::test_write::published(&host.root().join("deliveries.json"))?;
    saved.extra.insert(
        "unknown_pane_receipts".into(),
        serde_json::to_value(provenance)
            .map_err(|error| work::bad(format!("encode receipt provenance: {error}")))?,
    );
    saved.state = ReceiptState::Active;
    receipt::save(writer, &saved)?;
    Ok(saved)
}

fn decode(bytes: Option<&[u8]>) -> Result<BTreeMap<String, PaneDeliveryResult>> {
    let Some(bytes) = bytes else {
        return Ok(BTreeMap::new());
    };
    let receipts: BTreeMap<String, PaneDeliveryResult> = serde_json::from_slice(bytes)
        .map_err(|error| work::bad(format!("decode {LEDGER}: {error}")))?;
    for (id, row) in &receipts {
        if id != &row.id
            || uuid::Uuid::parse_str(id).is_err()
            || !matches!(row.status.as_str(), "held" | "delivered" | "failed")
        {
            return Err(work::bad(format!(
                "Invalid pane receipt for {id} in {LEDGER}"
            )));
        }
    }
    Ok(receipts)
}

pub(in crate::agentd) fn check_update_ledger(root: &Path) -> anyhow::Result<()> {
    let input = state_handoff::read_source_file(&root.join(LEDGER))
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    decode(input.as_ref().map(|(bytes, _)| bytes.as_slice()))
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(())
}

pub(in crate::agentd) fn is_active(root: &Path) -> Result<bool> {
    state_handoff::read_optional::<HandoffReceipt>(&receipt::receipt_path(root, HANDOFF)).map(
        |saved| {
            saved.is_some_and(|saved| {
                saved.handoff == HANDOFF && saved.state == ReceiptState::Active
            })
        },
    )
}

#[cfg(test)]
#[tokio::test]
async fn stage6_q_restarts_after_each_publication() {
    use crate::agentd::{claude_chats::ClaudeChatRegistry, stage4::floor::Stage4Floor};
    use serde_json::{json, Value};
    use std::fs;

    let chats = ClaudeChatRegistry::with_parts(
        Default::default(),
        Arc::new(|_| panic!("pane import must not open a chat")),
        Arc::new(std::time::SystemTime::now),
    );
    // Floor, staged ledger, staged receipt, delivery update, active receipt.
    for number in 1..=5 {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let agent = root.join("agent");
        let desktop = root.join("desktop");
        fs::create_dir(&desktop).unwrap();
        fs::create_dir(&agent).unwrap();
        let source = DesktopSource {
            identity: state_handoff::source_identity(&desktop).unwrap(),
            root: desktop,
        };
        let id = uuid::Uuid::new_v4().to_string();
        fs::write(
            source.root.join(LEDGER),
            json!({ &id: {"id": id, "status": "delivered", "detail": "fixture ack"} }).to_string(),
        )
        .unwrap();
        let deliveries = agent.join("deliveries.json");
        fs::write(
            &deliveries,
            json!([{"id": id, "session_uid": "fixture", "prompt": "fixture result",
                "status": "held", "detail": "awaiting pane receipt"}])
            .to_string(),
        )
        .unwrap();
        let open = || {
            (
                Stage4Host::open(&agent, Arc::new(Stage4Floor::load(&agent))).unwrap(),
                LocalHost::new(&chats, &agent, "fixture".into()).unwrap(),
            )
        };
        let (host, local) = open();
        assert!(
            matches!(super::test_write::after(number, || import(&host, &source, &local)),
                Err(HandoffError::Uncertain(message)) if message.starts_with("fixture stopped after publishing")),
            "publication {number}",
        );
        drop((host, local));
        assert_eq!(is_active(&agent).unwrap(), number == 5);
        let (host, local) = open();
        let active = import(&host, &source, &local).unwrap();
        assert_eq!(active.state, ReceiptState::Active);
        assert!(host.floor().is_active(HANDOFF));
        let saved: Vec<Value> = serde_json::from_slice(&fs::read(&deliveries).unwrap()).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0]["id"], id);
        assert_eq!(saved[0]["status"], "delivered");
        assert_eq!(saved[0]["detail"], "fixture ack");
    }
}
