use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gitterm_core::remote::connect::remote_agent_id_slug;
use gitterm_core::stage4::{self, HANDOFF_CONNECTIONS, STORES_HEADER};
use gitterm_core::state_lock::StateLock;
use serde_json::{json, Map, Value};
use tonic::metadata::MetadataMap;

use super::floor::{SessionStores, Stage4Floor, QUIT_OLDER};
use super::host::{DesktopSource, Stage4Host};
use super::receipt::ReceiptState;
use super::{connection_credentials, connections};

const TOKEN: &str = "synthetic-handoff-n-fixture-secret";

struct Fixture {
    dir: tempfile::TempDir,
    source: DesktopSource,
    agent: PathBuf,
    host: Arc<Stage4Host>,
}

impl Fixture {
    fn new(fenced: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let source = root.join("desktop");
        let agent = root.join("agent");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&agent).unwrap();
        let meta = source.metadata().unwrap();
        let source = DesktopSource {
            root: source,
            identity: Some((meta.dev(), meta.ino())),
        };
        let host = Stage4Host::open(&agent, Arc::new(Stage4Floor::load(&agent))).unwrap();
        if fenced {
            std::fs::create_dir(root.join("p")).unwrap();
            host.activate_d(&source, &[]).unwrap();
            host.activate_p(
                &source,
                Some(&super::host::GpuiRoot {
                    path: root.join("p"),
                    is_default: true,
                    confirmed: true,
                }),
                &Map::new(),
                &|_, _| Ok(Default::default()),
            )
            .unwrap();
        }
        Self {
            dir,
            source,
            agent,
            host,
        }
    }

    fn save(&self, name: &str) {
        // The parent writer's file shape and order: the credential is
        // committed first, then the roster names its file reference.
        let root = &self.source.root;
        let id = remote_agent_id_slug(name);
        let directory = root.join("tokens");
        std::fs::create_dir_all(&directory).unwrap();
        let token = directory.join(format!("{id}.token"));
        std::fs::write(&token, format!("{TOKEN}\n")).unwrap();
        let path = root.join("remote-agents.json");
        let mut document: Value = std::fs::read(&path)
            .ok()
            .map(|bytes| serde_json::from_slice(&bytes).unwrap())
            .unwrap_or_else(|| json!({ "remote_agents": [] }));
        document["remote_agents"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "id": id, "name": name, "endpoint": "http://127.0.0.1:9",
                "auth": { "type": "token", "token_ref": format!("file:{}", token.display()) }
            }));
        std::fs::write(path, document.to_string()).unwrap();
    }

    fn activate(&self, catalog: &Map<String, Value>) -> super::receipt::HandoffReceipt {
        let drain = self
            .host
            .drain_n(&self.source, Duration::from_secs(1), |_| Ok(false))
            .unwrap();
        self.host.activate_n(&self.source, catalog, drain).unwrap()
    }

    fn snapshot_bytes(&self) -> (Vec<u8>, Vec<(PathBuf, Vec<u8>)>) {
        let rows = std::fs::read(self.source.root.join("remote-agents.json")).unwrap();
        let mut tokens: Vec<_> = std::fs::read_dir(self.source.root.join("tokens"))
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    entry.file_name().into(),
                    std::fs::read(entry.path()).unwrap(),
                )
            })
            .collect();
        tokens.sort();
        (rows, tokens)
    }
}

fn old_headers() -> MetadataMap {
    let mut headers = MetadataMap::new();
    headers.insert(STORES_HEADER, "d,p".parse().unwrap());
    headers
}

#[test]
fn n_waits_for_old_sessions() {
    let f = Fixture::new(true);
    f.save("Before");
    let original = f.snapshot_bytes();
    let headers = old_headers();
    let session = Arc::<SessionStores>::default();
    session.note(&headers);
    f.host.floor().admit(&headers, Some(&session)).unwrap();
    let override_root = f.dir.path().join("override");
    let gpui = Arc::new(StateLock::acquire(&override_root).unwrap());
    // A submitted save owns the lease until its worker finishes, as in
    // slice 2. Keep it queued across the attempted activation.
    let queued_save = gpui.clone();
    let wait = Duration::from_millis(70);
    let start = Instant::now();
    let error = f
        .host
        .drain_n(&f.source, wait, |_| Ok(false))
        .err()
        .unwrap();
    assert!(start.elapsed() >= wait);
    assert_eq!(error.to_string(), QUIT_OLDER);
    assert!(!f.host.floor().is_active(HANDOFF_CONNECTIONS));
    assert_eq!(f.snapshot_bytes(), original);

    // A dropped transport is insufficient, even for headless activation.
    drop(session);
    drop(gpui);
    let start = Instant::now();
    let error = f
        .host
        .drain_n(&f.source, wait, |_| {
            Ok(
                StateLock::try_acquire(&override_root, gitterm_core::state_lock::LOCK_FILE)
                    .unwrap()
                    .is_none(),
            )
        })
        .err()
        .unwrap();
    assert_eq!(error.to_string(), QUIT_OLDER);
    assert!(start.elapsed() >= wait);
    assert_eq!(f.snapshot_bytes(), original);

    f.save("Queued");
    drop(queued_save);
    let before_activation = f.snapshot_bytes();
    let receipt = f.activate(&Map::new());
    assert_eq!(receipt.state, ReceiptState::Active);
    assert_eq!(f.snapshot_bytes(), before_activation);
    assert!(f.host.connections().unwrap().row("queued").is_some());
}

#[test]
fn old_writers_fenced_n() {
    let f = Fixture::new(false);
    f.save("Before");
    let before = f.snapshot_bytes();
    let lock = StateLock::acquire(&f.source.root).unwrap();
    let wait = Duration::from_millis(30);
    let start = Instant::now();
    let refused = f
        .host
        .drain_n(&f.source, wait, |_| Ok(false))
        .err()
        .unwrap();
    assert_eq!(refused.to_string(), QUIT_OLDER);
    assert!(start.elapsed() >= wait);
    assert_eq!(f.snapshot_bytes(), before);
    drop(lock);
    f.host.activate_d(&f.source, &[]).unwrap();
    f.activate(&Map::new());
    assert!(StateLock::acquire(&f.source.root).is_err());
    let status = f.host.floor().check(&old_headers()).unwrap_err();
    assert!(status.message().contains(stage4::UPDATE_APP));
    assert!(matches!(
        stage4::launcher_check(&f.agent, &["d", "p"]),
        stage4::LauncherFloor::UpdateApp { .. }
    ));
    assert_eq!(before, f.snapshot_bytes());
}

#[test]
fn import_n_precedence() {
    let f = Fixture::new(true);
    f.save("Mini");
    let path = f.source.root.join("remote-agents.json");
    let mut source: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    source["remote_agents"][0]["future"] = json!({"nested": 42});
    std::fs::write(path, source.to_string()).unwrap();
    let catalog = json!({
        "remote_agents": [
            {"id":"mini", "name":"Stale", "endpoint":"http://fixture.invalid", "auth":{"type":"token","token_ref":"env:STALE"}},
            {"id":"extra", "name":"Embedded", "endpoint":"http://fixture.invalid", "session_commands":{"claude":"fixture command"}},
        ]
    });
    f.activate(catalog.as_object().unwrap());
    let store = f.host.connections().unwrap();
    let snapshot = store.snapshot();
    assert_eq!(snapshot.rows[0].name, "Mini");
    assert_eq!(snapshot.rows[1].name, "Embedded");
    assert!(snapshot.rows[1].json.contains("fixture command"));
    assert_eq!(store.row("mini").unwrap().extra["future"]["nested"], 42);
}

#[test]
fn credential_copied_not_moved() {
    let f = Fixture::new(true);
    f.save("Mini");
    let source = f.snapshot_bytes();
    f.activate(&Map::new());
    let dir = f
        .agent
        .join(connections::STORE)
        .join(connection_credentials::DIR);
    let file = dir.join("mini");
    assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
    assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
    assert_eq!(
        std::fs::read(file).unwrap(),
        format!("{TOKEN}\n").as_bytes()
    );
    assert_eq!(f.snapshot_bytes(), source);
}

#[test]
fn tokens_not_in_backups() {
    let f = Fixture::new(true);
    f.save("Mini");
    let path = f.source.root.join("remote-agents.json");
    let mut json: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    json["remote_agents"][0]["duplicated"] = Value::String(TOKEN.into());
    std::fs::write(path, json.to_string()).unwrap();
    let receipt = f.activate(&Map::new());
    assert!(receipt
        .files
        .iter()
        .any(|record| record.sha256.is_none() && record.path.ends_with("mini.token")));
    let mut paths: Vec<_> = std::fs::read_dir(f.agent.join("stage4-sources"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    for entry in std::fs::read_dir(&f.agent).unwrap() {
        let path = entry.unwrap().path();
        if path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains("receipt")
        {
            paths.push(path);
        }
    }
    paths.push(f.agent.join(connections::STORE).join(connections::FILE));
    for path in paths {
        let bytes = std::fs::read(path).unwrap();
        assert!(!bytes
            .windows(TOKEN.len())
            .any(|window| window == TOKEN.as_bytes()));
    }
}

#[test]
fn env_ref_needs_re_entry() {
    let f = Fixture::new(true);
    let catalog = json!({"remote_agents": [
        {"id":"env", "name":"Fixture", "endpoint":"http://fixture.invalid", "auth":{"type":"token","token_ref":"env:SYNTHETIC"}}
    ]});
    f.activate(catalog.as_object().unwrap());
    let status = f.host.connections().unwrap().snapshot().rows[0]
        .credential
        .clone()
        .unwrap();
    assert_eq!(
        (status.kind.as_str(), status.present, status.state.as_str()),
        ("env", false, "needs_re_entry")
    );
}

#[test]
fn n_admission_gate_reopens_after_a_refusal() {
    let floor = Stage4Floor::with_active(&["d", "p"]);
    let old = old_headers();
    let drain = floor.drain_connections();
    assert_eq!(floor.check(&old).unwrap_err().message(), QUIT_OLDER);
    let mut current = old.clone();
    current.insert(STORES_HEADER, "d,p,n".parse().unwrap());
    floor.check(&current).unwrap();
    drop(drain);
    floor.check(&old).unwrap();

    let sample = b"p1\0\nf7\0n/private/tmp/custom/.task-host.lock\0\nf8\0n/private/tmp/custom/.stage4-n-client.lock\0";
    assert!(!crate::iced_retirement::old_gpui_lease_in_inventory(
        sample,
        gitterm_core::stage4::CONNECTIONS_CLIENT_LEASE
    ));
    let stage9 = b"p2\0\nf7\0n/private/tmp/custom/gpui.stderr.log\0";
    for marker in [
        gitterm_core::stage4::CONNECTIONS_CLIENT_LEASE,
        gitterm_core::stage4::REVIEW_MARKS_CLIENT_LEASE,
    ] {
        assert!(!crate::iced_retirement::old_gpui_lease_in_inventory(
            stage9, marker
        ));
    }
    let other = b"\np2\0\nf7\0n/private/tmp/another/.task-host.lock\0";
    assert!(crate::iced_retirement::old_gpui_lease_in_inventory(
        &[sample.as_slice(), other].concat(),
        gitterm_core::stage4::CONNECTIONS_CLIENT_LEASE,
    ));
}

// An activation that holds the admission gate must keep it during the final read.
#[test]
fn n_excludes_new_old_sessions_until_source_ownership_switches() {
    let fixture = Fixture::new(true);
    let checked = Mutex::new(false);
    let drain = fixture
        .host
        .drain_n(&fixture.source, Duration::from_secs(1), |_| {
            assert!(fixture.host.floor().check(&old_headers()).is_err());
            *checked.lock().unwrap() = true;
            Ok(false)
        })
        .unwrap();
    assert!(*checked.lock().unwrap());
    assert!(fixture.host.floor().check(&old_headers()).is_err());
    fixture
        .host
        .activate_n(&fixture.source, &Map::new(), drain)
        .unwrap();
    assert!(fixture
        .host
        .floor()
        .check(&old_headers())
        .unwrap_err()
        .message()
        .starts_with(stage4::UPDATE_APP));
}

#[cfg(target_os = "macos")]
#[test]
fn stores_resume_after_a_restart_changed_the_device_number() {
    use crate::agentd::workspace_catalog::Activation;

    let f = Fixture::new(true);
    f.save("Before");
    let receipt = f.activate(&Map::new());
    let Fixture {
        dir: _dir,
        source,
        agent,
        host,
    } = f;
    drop(host);
    let (device, inode) = source.identity.unwrap();
    let after_restart = |catalog: (u64, u64), connections: (u64, u64)| {
        let lock = StateLock::acquire_named(&agent, "receipt-edit").unwrap();
        let mut receipt = receipt.clone();
        receipt.source_identity = Some(connections);
        super::receipt::save(&lock, &receipt).unwrap();
        let host = Stage4Host::open(&agent, Arc::new(Stage4Floor::load(&agent))).unwrap();
        let resumed = host.resume(&DesktopSource::saved(&Activation {
            source: source.root.clone(),
            source_identity: Some(catalog),
            backup: None,
            source_file: None,
            replaces: None,
        }));
        (host, resumed)
    };
    let (same, other) = ((device, inode), (device + 2, inode));
    // The two records can come from different restarts.
    for (catalog, connections) in [(other, other), (same, other), (other, same)] {
        let (host, resumed) = after_restart(catalog, connections);
        resumed.unwrap();
        assert!(host.connections().unwrap().row("before").is_some());
        assert!(host.fenced());
        assert!(StateLock::acquire(&source.root).is_err());
    }
    let replaced = (device + 2, inode + 1);
    for (catalog, connections) in [(replaced, other), (other, replaced)] {
        let (host, resumed) = after_restart(catalog, connections);
        assert!(resumed.is_err());
        assert!(host.connections().is_none());
    }
}

#[test]
fn a_held_fence_serves_only_the_directory_it_was_taken_on() {
    let f = Fixture::new(true);
    f.save("Before");
    let (device, inode) = f.source.identity.unwrap();
    let elsewhere = DesktopSource {
        root: f.source.root.clone(),
        identity: Some((device + 2, inode)),
    };
    let wait = Duration::from_secs(1);
    let refused = f.host.drain_n(&elsewhere, wait, |_| Ok(false)).err();
    assert!(refused.unwrap().to_string().contains("no longer"));
    assert!(!f.host.floor().is_active(HANDOFF_CONNECTIONS));
    f.activate(&Map::new());
}
