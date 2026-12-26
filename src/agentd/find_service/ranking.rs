use std::{
    collections::BTreeMap,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use gitterm_core::{
    chats::{format_age, ChatIndexEntry},
    find::publication::Snapshot,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::{io::AsyncWriteExt, sync::watch};
use tonic::Status;

use super::pb::{
    find_set_ranking_key_request::Operation, FindRankResponse, FindRankingState,
    FindRankingUnavailable as Failure, FindSetRankingKeyRequest, SubsystemStatus,
};
use crate::agentd::{
    stage4::{connection_credentials as credentials, host::Stage4Host},
    task_host::subsystem,
};

const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_KEY_BYTES: usize = 4096;

#[derive(Default, Deserialize, Serialize)]
struct CredentialFile {
    generation: u64,
    key: Option<String>,
    receipts: BTreeMap<String, BTreeMap<String, bool>>,
}

pub(in crate::agentd) struct Ranking {
    host: Arc<Stage4Host>,
    writes: Mutex<()>,
    readiness: watch::Sender<SubsystemStatus>,
}

impl Ranking {
    pub(in crate::agentd) fn open(host: Arc<Stage4Host>) -> Self {
        let ranking = Self {
            host,
            writes: Mutex::new(()),
            readiness: watch::channel(missing()).0,
        };
        match ranking.load() {
            Ok(file) if file.key.is_some() => ranking.publish(ready()),
            Ok(_) => (),
            Err(_) => ranking.publish(failed(Failure::Error)),
        }
        ranking
    }

    pub(in crate::agentd) fn readiness(&self) -> watch::Receiver<SubsystemStatus> {
        self.readiness.subscribe()
    }

    fn load(&self) -> Result<CredentialFile, Status> {
        let Some(store) = self.host.connections() else {
            return Ok(CredentialFile::default());
        };
        credentials::read_reserved(store.root(), credentials::RANKING_ENTRY)
            .map(Option::unwrap_or_default)
            .map_err(|_| Status::unavailable("ranking credential could not be read"))
    }

    pub(super) fn set(
        &self,
        device: String,
        request: FindSetRankingKeyRequest,
    ) -> Result<FindRankingState, Status> {
        let _held = self
            .writes
            .lock()
            .expect("ranking credential writer poisoned");
        if request.request_id.is_empty() || request.request_id.len() > 128 {
            return Err(Status::invalid_argument(
                "ranking request ID must be 1 to 128 bytes",
            ));
        }
        let mut file = self.load()?;
        if let Some(&present) = file
            .receipts
            .get(&device)
            .and_then(|receipts| receipts.get(&request.request_id))
        {
            return Ok(state(present));
        }
        file.key = match request.operation {
            Some(Operation::Clear(true)) => None,
            Some(Operation::Key(key))
                if !key.is_empty()
                    && key.len() <= MAX_KEY_BYTES
                    && key.bytes().all(|byte| (b'!'..=b'~').contains(&byte)) =>
            {
                Some(key)
            }
            _ => return Err(Status::invalid_argument("invalid ranking key operation")),
        };
        file.generation += 1;
        let present = file.key.is_some();
        file.receipts
            .entry(device)
            .or_default()
            .insert(request.request_id, present);
        let write_error = |_| Status::unavailable("ranking credential could not be stored");
        let bytes = serde_json::to_vec(&file)
            .map_err(|_| Status::internal("ranking credential could not be encoded"))?;
        let store = self
            .host
            .connections()
            .ok_or_else(|| Status::failed_precondition("Connections have not moved"))?;
        store
            .write_ranking_credential(&bytes)
            .map_err(write_error)?;
        self.publish(if present { ready() } else { missing() });
        Ok(state(present))
    }

    pub(super) fn key(&self) -> Result<(u64, String), Failure> {
        let _held = self
            .writes
            .lock()
            .expect("ranking credential writer poisoned");
        match self.load() {
            Ok(CredentialFile {
                generation,
                key: Some(key),
                ..
            }) => Ok((generation, key)),
            Ok(_) => {
                self.publish(missing());
                Err(Failure::KeyMissing)
            }
            Err(_) => {
                self.publish(failed(Failure::Error));
                Err(Failure::Error)
            }
        }
    }

    pub(super) fn record(&self, generation: u64, failure: Option<Failure>) {
        let _held = self
            .writes
            .lock()
            .expect("ranking credential writer poisoned");
        // A response sent using the old key must not overwrite the readiness
        // transition of a subsequent key replacement or clear.
        if self.load().is_ok_and(|file| file.generation == generation) {
            self.publish(failure.map_or_else(ready, failed));
        }
    }

    fn publish(&self, status: SubsystemStatus) {
        self.readiness.send_if_modified(|previous| {
            if *previous == status {
                return false;
            }
            *previous = status;
            true
        });
    }
}

fn state(present: bool) -> FindRankingState {
    FindRankingState {
        present,
        state: if present { "ready" } else { "key_missing" }.into(),
    }
}

fn ready() -> SubsystemStatus {
    subsystem("ranking", "", "")
}

fn missing() -> SubsystemStatus {
    subsystem("ranking", "key_missing", "")
}

fn failed(reason: Failure) -> SubsystemStatus {
    let error = match reason {
        Failure::Rejected => "ranking service rejected the key",
        Failure::Timeout => "ranking service timed out",
        _ => "ranking service is unavailable",
    };
    subsystem("ranking", "failed", error)
}

pub(super) fn unavailable(failure: Failure) -> FindRankResponse {
    FindRankResponse {
        ranking_unavailable: failure as i32,
        ..Default::default()
    }
}

fn clip(text: &str, limit: usize) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= limit {
        one_line
    } else {
        let mut text: String = one_line.chars().take(limit - 1).collect();
        text.push('…');
        text
    }
}

fn label(entry: &ChatIndexEntry) -> String {
    let mut label = format!("{} | {}", clip(&entry.title, 90), entry.cwd.display());
    if let Some(branch) = &entry.branch {
        label.push_str(&format!(" @ {branch}"));
    }
    let age = format_age(entry.mtime);
    label.push_str(&format!(" | {age}"));
    if let Ok(preview) = gitterm_core::find::load_snippet_preview(&entry.path, entry.backend) {
        if let Some(ask) = preview
            .messages
            .iter()
            .rev()
            .find(|message| message.is_user)
        {
            label.push_str(&format!(" | asked: {}", clip(&ask.text, 90)));
        }
        if let Some(reply) = preview
            .messages
            .iter()
            .rev()
            .find(|message| !message.is_user)
        {
            label.push_str(&format!(" | reply: {}", clip(&reply.text, 60)));
        }
    }
    clip(&label, 300)
}

pub(super) fn candidates(
    snapshot: &Snapshot,
    text: &str,
    ids: &[String],
    cancelled: &tokio_util::sync::CancellationToken,
) -> Result<Vec<String>, Status> {
    use std::collections::HashSet;

    let mut seen = HashSet::new();
    let mut labels = Vec::with_capacity(ids.len());
    for id in ids {
        if cancelled.is_cancelled() {
            return Err(Status::cancelled("ranking request cancelled"));
        }
        if !seen.insert(id) {
            return Err(Status::invalid_argument(
                "ranking candidate IDs must be unique",
            ));
        }
        let entry = snapshot.by_id(id).ok_or_else(|| {
            Status::not_found("ranking candidate is absent from the current index")
        })?;
        labels.push(label(entry));
    }
    // TypeSafe accepts at most 255 choices, including the explicit none.
    Ok(labels.chunks(254).map(|batch| {
        let mut criteria: BTreeMap<_, _> = batch.iter().enumerate()
            .map(|(i, label)| (format!("c{i}"), label.as_str())).collect();
        criteria.insert("none".into(), "None of these conversations is about the current work");
        json!({
            "state": format!(
                "A developer in a terminal workspace wants to pick up an earlier AI coding conversation.\nSearching for: {}",
                clip(text, 600)
            ),
            "model": "jev-latest",
            "questions": {"relevant": {
                "type": "choice",
                "instructions": "Which earlier conversation is most relevant? Prefer the same task or topic. The same directory or branch alone is weaker evidence. Choose none if no conversation is about this work.",
                "criteria": criteria,
            }},
        }).to_string()
    }).collect())
}

async fn post(key: &str, body: &str) -> Result<Value, Failure> {
    // Use macOS's HTTPS client without inheriting user curl config or shell
    // state. Credentials go through stdin, so logs and process arguments
    // contain no key. Both the child lifetime and the response are bounded.
    fn quoted(value: &str) -> String {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    }
    let header = quoted(&format!("Authorization: Bearer {key}"));
    let data = quoted(body);
    let mut child = tokio::process::Command::new("/usr/bin/curl")
        .env_clear()
        .args([
            "-q",
            "--silent",
            "--max-time",
            "15",
            "--max-filesize",
            "1048576",
            "--proto",
            "=https",
            "--header",
            "Content-Type: application/json",
            "--write-out",
            "%{http_code}",
            "--config",
            "-",
            "https://api.typesafe.ai/v1/systemone",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| Failure::Error)?;
    let mut input = child.stdin.take().ok_or(Failure::Error)?;
    input
        .write_all(format!("header = {header}\ndata-binary = {data}\n").as_bytes())
        .await
        .map_err(|_| Failure::Error)?;
    drop(input);
    let output = child.wait_with_output().await.map_err(|_| Failure::Error)?;
    if !output.status.success() {
        eprintln!("[find] Ranking curl exit code: {:?}", output.status.code());
    }
    if output.status.code() == Some(28) {
        return Err(Failure::Timeout);
    }
    if !output.status.success() || output.stdout.len() < 3 {
        return Err(Failure::Error);
    }
    let (body, code) = output.stdout.split_at(output.stdout.len() - 3);
    match code {
        b"401" | b"403" => Err(Failure::Rejected),
        [b'2', ..] => serde_json::from_slice(body).map_err(|_| Failure::Error),
        _ => Err(Failure::Error),
    }
}

fn scores(value: &Value, count: usize) -> Result<(Vec<f64>, bool), Failure> {
    let answer = value.pointer("/answers/relevant").ok_or(Failure::Error)?;
    let offered = |id: &str| {
        id == "none"
            || id
                .strip_prefix('c')
                .and_then(|index| index.parse::<usize>().ok())
                .is_some_and(|index| index < count && id == format!("c{index}"))
    };
    let probability = |value: &Value| value.as_f64().filter(|p| (0.0..=1.0).contains(p));
    let choice = answer["choice"]
        .as_str()
        .filter(|id| offered(id))
        .ok_or(Failure::Error)?;
    let confidence = probability(&answer["confidence"]).ok_or(Failure::Error)?;
    let probabilities = answer["probabilities"].as_object().ok_or(Failure::Error)?;
    if answer["type"] != "choice"
        || probabilities
            .iter()
            .any(|(id, p)| !offered(id) || probability(p).is_none())
    {
        return Err(Failure::Error);
    }
    let values = (0..count)
        .map(|i| {
            probabilities
                .get(&format!("c{i}"))
                .and_then(probability)
                .unwrap_or(0.0)
        })
        .collect();
    Ok((values, choice != "none" && confidence >= 0.5))
}

pub(super) async fn rank(
    key: &str,
    ids: Vec<String>,
    bodies: Vec<String>,
) -> Result<FindRankResponse, Failure> {
    tokio::time::timeout(TIMEOUT, async {
        let mut scored = Vec::with_capacity(ids.len());
        for (index, (body, batch)) in bodies.iter().zip(ids.chunks(254)).enumerate() {
            let (scores, confidence) = scores(&post(key, body).await?, batch.len())?;
            scored.extend(
                scores
                    .into_iter()
                    .enumerate()
                    .map(|(i, p)| (index * 254 + i, p, confidence)),
            );
        }
        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        Ok(FindRankResponse {
            confident: scored.first().is_some_and(|result| result.2),
            ordered_ids: scored
                .into_iter()
                .map(|(index, _, _)| ids[index].clone())
                .collect(),
            ..Default::default()
        })
    })
    .await
    .map_err(|_| Failure::Timeout)?
}
