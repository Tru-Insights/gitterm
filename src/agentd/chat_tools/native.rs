//! Read-only, indexed access to the two ACP providers' native history.
use std::{
    collections::HashSet,
    ffi::{CStr, CString},
    fs::{self, File, Metadata, OpenOptions},
    io,
    os::fd::{AsRawFd, FromRawFd},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::SystemTime,
};

use gitterm_core::{
    chat::types::AcpAgent,
    find::chat_pages::{read_jsonl_page, Message, Page},
};
use rusqlite::{config::DbConfig, params, Connection, OpenFlags, OptionalExtension, Row};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use url::Url;

use super::LIST_SCAN_LIMIT;

const ROW_LIMIT: usize = 200;
const PAGE_BYTES: usize = 512 * 1024;
const MAX_WAL_BYTES: u64 = 16 * 1024 * 1024;
const VM_INTERVAL: i32 = 1_000;
const VM_INTERVALS: usize = 80;
const MAX_FOLDERS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Provider {
    OpenCode,
    Antigravity,
}

impl Provider {
    pub(super) const ALL: [Self; 2] = [Self::OpenCode, Self::Antigravity];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::OpenCode => "opencode",
            Self::Antigravity => "antigravity",
        }
    }

    pub(super) fn acp(self) -> AcpAgent {
        match self {
            Self::OpenCode => AcpAgent::OpenCode,
            Self::Antigravity => AcpAgent::Antigravity,
        }
    }

    pub(super) fn from_label(label: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|provider| provider.label() == label)
    }

    pub(super) fn valid_id(self, id: &str) -> bool {
        match self {
            Self::OpenCode => id.strip_prefix("ses_").is_some_and(|suffix| {
                !suffix.is_empty()
                    && id.len() <= 128
                    && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
            }),
            Self::Antigravity => uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id),
        }
    }
}

#[derive(Debug)]
pub(super) struct Chat {
    pub id: String,
    pub title: String,
    pub parent: Option<String>,
    pub mtime: SystemTime,
    pub folders: Vec<PathBuf>,
}

pub(super) struct History {
    pub provider: Provider,
    db: Connection,
    brain: PathBuf,
    path: PathBuf,
    wal: PathBuf,
    journal: PathBuf,
    database: Metadata,
    immutable: bool,
}

// Force the vendor's indexes so a schema change can't turn LIMIT into a scan
// and sort of the whole history. Keep text, previews and raw summaries out of
// discovery. SQLite can inspect string/blob sizes without fetching overflow pages.
const OC_CHAT: &str = "SELECT id,
       CASE WHEN octet_length(title) <= 8192 THEN title END,
       CASE WHEN octet_length(parent_id) <= 128 THEN parent_id END,
       time_updated, CASE WHEN octet_length(directory) <= 4096 THEN directory END,
       coalesce(octet_length(parent_id), 0) > 0
     FROM session_v2 INDEXED BY sqlite_autoindex_session_v2_1 WHERE id = ?1";

const AGY_COLUMNS: &str = "CASE WHEN octet_length(conversation_id) <= 128 THEN conversation_id END,
       CASE WHEN octet_length(title) <= 8192 THEN title END,
       CASE WHEN octet_length(parent_conversation_id) <= 128 THEN parent_conversation_id END,
       CASE WHEN octet_length(last_modified_time) <= 64 THEN last_modified_time END,
       CASE WHEN octet_length(workspace_uris) <= 16384 THEN workspace_uris END,
       coalesce(octet_length(parent_conversation_id), 0) > 0";

const OC_RECENT: &str = "SELECT CASE WHEN octet_length(session_id) <= 128 THEN session_id END
     FROM session_message INDEXED BY session_message_time_created_idx
     ORDER BY time_created DESC LIMIT ?1";

const OC_PAGE: &str = "SELECT seq, CASE WHEN octet_length(type) <= 9 THEN type END,
       time_created, octet_length(data)
     FROM session_message INDEXED BY session_message_session_seq_idx
     WHERE session_id = ?1 AND seq <= ?2 AND seq >= 0
     ORDER BY seq DESC LIMIT ?3";

impl History {
    pub(super) fn open(
        home: &Path,
        provider: Provider,
        stopped: &CancellationToken,
    ) -> Result<Option<Self>, &'static str> {
        let agy = home.join(".gemini/antigravity-cli");
        let path = match provider {
            Provider::OpenCode => home.join(".local/share/opencode/opencode.db"),
            Provider::Antigravity => agy.join("conversation_summaries.db"),
        };
        let database = match regular_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("History database is unavailable"),
        };
        let wal = sidecar(&path, "-wal");
        let journal = sidecar(&path, "-journal");
        let immutable = match regular_metadata(&wal) {
            Ok(meta) if meta.len() <= MAX_WAL_BYTES => {
                // A live writer supplies both WAL sidecars.
                regular_metadata(&sidecar(&path, "-shm"))
                    .map_err(|_| "History database WAL is unavailable")?;
                false
            }
            Ok(_) => return Err("History database WAL exceeds the read budget"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // A closed WAL database cannot be opened normally without
                // creating sidecars. Confirm it stayed closed before returning data.
                // If a rollback journal is present, SQLite must take its
                // normal read lock and refuse a hot journal it cannot recover.
                match regular_metadata(&journal) {
                    Ok(_) => false,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => true,
                    Err(_) => return Err("History database journal is unavailable"),
                }
            }
            Err(_) => return Err("History database WAL is unavailable"),
        };
        let mut uri = Url::from_file_path(&path).map_err(|_| "Invalid history database path")?;
        uri.query_pairs_mut()
            .append_pair("mode", "ro")
            .append_pair("readonly_shm", "1");
        if immutable {
            uri.query_pairs_mut().append_pair("immutable", "1");
        }
        let db = Connection::open_with_flags(
            uri.as_str(),
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|_| "History database could not be opened read-only")?;
        let stop = stopped.clone();
        let mut intervals = 0;
        db.progress_handler(
            VM_INTERVAL,
            Some(move || {
                intervals += 1;
                intervals > VM_INTERVALS || stop.is_cancelled()
            }),
        );
        db.busy_timeout(std::time::Duration::ZERO)
            .and_then(|_| db.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false))
            .and_then(|_| db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true))
            .and_then(|_| db.execute_batch("BEGIN"))
            .map_err(|_| "History database is busy or unavailable")?;
        Ok(Some(Self {
            provider,
            db,
            brain: agy.join("brain"),
            path,
            wal,
            journal,
            database,
            immutable,
        }))
    }

    pub(super) fn verify(&self) -> Result<(), &'static str> {
        let after = regular_metadata(&self.path).map_err(|_| "History database changed")?;
        if self.database.ino() != after.ino() || self.database.dev() != after.dev() {
            return Err("History database was replaced during the read. Retry the request.");
        }
        if self.immutable
            && (regular_metadata(&self.wal).err().map(|error| error.kind())
                != Some(io::ErrorKind::NotFound)
                || regular_metadata(&self.journal)
                    .err()
                    .map(|error| error.kind())
                    != Some(io::ErrorKind::NotFound)
                || file_stamp(&self.database) != file_stamp(&after))
        {
            return Err("History database changed during the read. Retry the request.");
        }
        Ok(())
    }

    pub(super) fn recent(&self) -> rusqlite::Result<(Vec<Chat>, bool)> {
        let limit = LIST_SCAN_LIMIT + 1;
        let mut chats = Vec::new();
        match self.provider {
            Provider::OpenCode => {
                // OpenCode has no session-recency index. Bound the candidate
                // window by indexed message creation, then order sessions by
                // their own updated timestamp in the caller.
                let mut stmt = self.db.prepare(OC_RECENT)?;
                let mut rows = stmt.query([limit])?;
                let mut seen = HashSet::new();
                for _ in 0..LIST_SCAN_LIMIT {
                    let Some(row) = rows.next()? else {
                        return Ok((chats, false));
                    };
                    let id: Option<String> = row.get(0)?;
                    if let Some(id) = id.filter(|id| self.provider.valid_id(id)) {
                        if seen.insert(id.clone()) {
                            if let Some(chat) = self.chat(&id)? {
                                chats.push(chat);
                            }
                        }
                    }
                }
                Ok((chats, rows.next()?.is_some()))
            }
            Provider::Antigravity => {
                let sql = format!(
                    "SELECT {AGY_COLUMNS} FROM conversation_summaries
                     INDEXED BY idx_conversation_summaries_recency
                     ORDER BY last_modified_time DESC, conversation_id LIMIT ?1"
                );
                let mut stmt = self.db.prepare(&sql)?;
                let mut rows = stmt.query([limit])?;
                for _ in 0..LIST_SCAN_LIMIT {
                    let Some(row) = rows.next()? else {
                        return Ok((chats, false));
                    };
                    if let Some(chat) = decode_chat(row, self.provider)? {
                        chats.push(chat);
                    }
                }
                Ok((chats, rows.next()?.is_some()))
            }
        }
    }

    pub(super) fn chat(&self, id: &str) -> rusqlite::Result<Option<Chat>> {
        if !self.provider.valid_id(id) {
            return Ok(None);
        }
        let row = match self.provider {
            Provider::OpenCode => self.db.query_row(OC_CHAT, [id], |row| decode_chat(row, self.provider)),
            Provider::Antigravity => self.db.query_row(
                &format!("SELECT {AGY_COLUMNS} FROM conversation_summaries
                    INDEXED BY sqlite_autoindex_conversation_summaries_1 WHERE conversation_id = ?1"),
                [id],
                |row| decode_chat(row, self.provider),
            ),
        };
        Ok(row.optional()?.flatten())
    }

    pub(super) fn transcript(&self, id: &str) -> io::Result<Option<File>> {
        if self.provider == Provider::OpenCode {
            return Ok(None);
        }
        if !self.provider.valid_id(id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid conversation ID",
            ));
        }
        // Walk by directory handles so even a concurrent directory replacement
        // cannot redirect a read to another conversation after authorization.
        let brain = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&self.brain)?;
        let id = CString::new(id).expect("validated UUID");
        let conversation = open_child(&brain, &id, libc::O_DIRECTORY)?;
        let generated = open_child(&conversation, c".system_generated", libc::O_DIRECTORY)?;
        let logs = open_child(&generated, c"logs", libc::O_DIRECTORY)?;
        let file = open_child(&logs, c"transcript_full.jsonl", 0)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid transcript file",
            ));
        }
        Ok(Some(file))
    }

    pub(super) fn read(
        &self,
        id: &str,
        cursor: Option<u64>,
        size: usize,
    ) -> Result<Page, &'static str> {
        match self
            .transcript(id)
            .map_err(|_| "History transcript is unavailable")?
        {
            Some(mut file) => read_jsonl_page(&mut file, cursor, size, agy_message)
                .map_err(|_| "Unable to read history transcript or cursor"),
            None => {
                let seq = cursor
                    .map_or(Ok(i64::MAX), i64::try_from)
                    .map_err(|_| "Invalid or stale chat cursor")?;
                self.opencode_page(id, seq, size)
                    .map_err(|_| "Unable to read bounded OpenCode history")
            }
        }
    }

    fn opencode_page(&self, id: &str, seq: i64, size: usize) -> rusqlite::Result<Page> {
        let mut stmt = self.db.prepare(OC_PAGE)?;
        let mut data = self.db.prepare(
            "SELECT data FROM session_message INDEXED BY session_message_session_seq_idx
             WHERE session_id = ?1 AND seq = ?2",
        )?;
        let mut rows = stmt.query(params![id, seq, ROW_LIMIT + 1])?;
        let mut remaining = PAGE_BYTES;
        let mut page = Page {
            messages: Vec::new(),
            next_cursor: None,
            scan_capped: false,
            oversized_line_skipped: false,
        };
        for scanned in 0..=ROW_LIMIT {
            let Some(row) = rows.next()? else { break };
            let seq: u64 = row.get(0)?;
            if page.messages.len() == size || scanned == ROW_LIMIT {
                page.next_cursor = Some(seq);
                page.scan_capped = page.messages.len() != size;
                break;
            }
            let role: Option<String> = row.get(1)?;
            if !matches!(role.as_deref(), Some("user" | "assistant")) {
                continue;
            }
            let len: Option<usize> = row.get(3)?;
            let Some(len) = len else { continue };
            if len > PAGE_BYTES {
                page.oversized_line_skipped = true;
                continue;
            }
            if len > remaining {
                page.next_cursor = Some(seq);
                page.scan_capped = true;
                break;
            }
            remaining -= len;
            let payload: String = data.query_row(params![id, seq], |row| row.get(0))?;
            let stamp =
                chrono::DateTime::from_timestamp_millis(row.get(2)?).map(|time| time.to_rfc3339());
            if let Some(message) = oc_message(&payload, role.as_deref() == Some("user"), stamp) {
                page.messages.push(message);
            }
        }
        Ok(page)
    }
}

fn open_child(dir: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    // The directory handle and NUL-terminated component live across the call.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // openat returned a newly owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn file_stamp(meta: &Metadata) -> (u64, u64, u64, i64, i64, i64, i64) {
    (
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    )
}

fn regular_metadata(path: &Path) -> io::Result<Metadata> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid history file",
        ));
    }
    Ok(meta)
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

fn decode_chat(row: &Row<'_>, provider: Provider) -> rusqlite::Result<Option<Chat>> {
    let Some(id) = row.get::<_, Option<String>>(0)? else {
        return Ok(None);
    };
    let title: Option<String> = row.get(1)?;
    let parent: Option<String> = row.get::<_, Option<String>>(2)?.filter(|id| !id.is_empty());
    if !provider.valid_id(&id) || (row.get::<_, bool>(5)? && parent.is_none()) {
        return Ok(None);
    }
    let raw: Option<String> = row.get(4)?;
    let (stamp, folders) = match provider {
        Provider::OpenCode => (
            chrono::DateTime::from_timestamp_millis(row.get(3)?),
            raw.map(|path| vec![PathBuf::from(path)]),
        ),
        Provider::Antigravity => {
            let time: Option<String> = row.get(3)?;
            (
                time.and_then(|time| {
                    chrono::DateTime::parse_from_str(&time, "%Y-%m-%d %H:%M:%S%.f%:z").ok()
                })
                .map(|stamp| stamp.to_utc()),
                raw.as_deref().and_then(agy_folders),
            )
        }
    };
    Ok(stamp.zip(folders).map(|(stamp, folders)| Chat {
        id,
        title: title.unwrap_or_default(),
        parent,
        mtime: stamp.into(),
        folders,
    }))
}

fn agy_folders(raw: &str) -> Option<Vec<PathBuf>> {
    let uris: Vec<String> = serde_json::from_str(raw).ok()?;
    if uris.is_empty() || uris.len() > MAX_FOLDERS {
        return None;
    }
    uris.into_iter()
        .map(|uri| {
            let url = Url::parse(&uri).ok()?;
            if url.scheme() != "file"
                || url.query().is_some()
                || url.fragment().is_some()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return None;
            }
            url.to_file_path().ok()
        })
        .collect()
}

fn oc_message(payload: &str, is_user: bool, stamp: Option<String>) -> Option<Message> {
    let value: Value = serde_json::from_str(payload).ok()?;
    let text = if is_user {
        value.get("text")?.as_str()?.to_owned()
    } else {
        value
            .get("content")?
            .as_array()?
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text")?.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    (!text.trim().is_empty()).then(|| Message::from_text(is_user, text, stamp))
}

fn agy_message(line: &[u8]) -> Option<Message> {
    let value: Value = serde_json::from_slice(line).ok()?;
    let kind = value.get("type")?.as_str()?;
    let origin = value.get("source")?.as_str()?;
    let is_user = match (kind, origin) {
        ("USER_INPUT", "USER_EXPLICIT") => true,
        ("PLANNER_RESPONSE", "MODEL") => false,
        _ => return None,
    };
    let text = value.get("content")?.as_str()?;
    let stamp = value
        .get("created_at")
        .and_then(Value::as_str)
        .map(str::to_owned);
    (!text.trim().is_empty()).then(|| Message::from_text(is_user, text.to_owned(), stamp))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::{
        io::{Seek, Write},
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };

    pub(in crate::agentd::chat_tools) const AGY_ID: &str = "12345678-0000-4000-8000-000000000001";

    pub(in crate::agentd::chat_tools) fn opencode(home: &Path) -> Connection {
        let path = home.join(".local/share/opencode/opencode.db");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let db = Connection::open(path).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE session_v2 (
                 id TEXT PRIMARY KEY, title TEXT, parent_id TEXT, time_updated INTEGER, directory TEXT
             );
             CREATE TABLE session_message (
                 id TEXT PRIMARY KEY, session_id TEXT, seq INTEGER, type TEXT,
                 time_created INTEGER, data TEXT
             );
             CREATE INDEX session_message_time_created_idx ON session_message(time_created);
             CREATE UNIQUE INDEX session_message_session_seq_idx ON session_message(session_id, seq);",
        ).unwrap();
        db
    }

    pub(in crate::agentd::chat_tools) fn antigravity(home: &Path) -> Connection {
        let path = home.join(".gemini/antigravity-cli/conversation_summaries.db");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let db = Connection::open(path).unwrap();
        db.execute_batch(
            "CREATE TABLE conversation_summaries (
                 conversation_id TEXT PRIMARY KEY, title TEXT, workspace_uris TEXT,
                 last_modified_time datetime, parent_conversation_id TEXT
             );
             CREATE INDEX idx_conversation_summaries_recency
                 ON conversation_summaries(last_modified_time DESC, conversation_id);",
        )
        .unwrap();
        db
    }

    pub(in crate::agentd::chat_tools) fn transcript_path(home: &Path, id: &str) -> PathBuf {
        home.join(".gemini/antigravity-cli/brain")
            .join(id)
            .join(".system_generated/logs/transcript_full.jsonl")
    }

    fn open(home: &Path, agent: Provider) -> History {
        History::open(home, agent, &CancellationToken::new())
            .unwrap()
            .unwrap()
    }

    #[test]
    fn opencode_pages_committed_messages_with_a_writer_and_after_wal_closes() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let db = opencode(&home);
        db.execute_batch(
            r#"INSERT INTO session_v2 VALUES ('ses_Example', 'Example', NULL, 2000, '/example');
               INSERT INTO session_message VALUES
                 ('a', 'ses_Example', 0, 'user', 1000, '{"text":"question"}'),
                 ('b', 'ses_Example', 1, 'assistant', 1005,
                   '{"content":[{"type":"reasoning","text":"exclude"},{"type":"text","text":"answer"},
                     {"type":"tool","text":"exclude","state":{"output":"exclude"}}]}'),
                 ('c', 'ses_Example', 2, 'idle', 1010, '{"text":"exclude"}');
               BEGIN IMMEDIATE;
               INSERT INTO session_message VALUES
                 ('d', 'ses_Example', 3, 'user', 1015, '{"text":"uncommitted"}');"#,
        ).unwrap();
        let path = home.join(".local/share/opencode/opencode.db");
        assert!(sidecar(&path, "-wal").exists());
        {
            let history = open(&home, Provider::OpenCode);
            assert_eq!(history.recent().unwrap().0[0].id, "ses_Example");
            assert!(history.db.is_readonly("main").unwrap());
            let page = history.read("ses_Example", None, 1).unwrap();
            let messages = serde_json::to_value(&page.messages).unwrap();
            assert_eq!(messages[0]["text"], "answer");
            assert_eq!(messages[0]["role"], "assistant");
            let next = history.read("ses_Example", page.next_cursor, 1).unwrap();
            assert_eq!(
                serde_json::to_value(next.messages).unwrap()[0]["text"],
                "question"
            );
            assert_eq!(next.next_cursor, None);
            history.verify().unwrap();
        }
        db.execute_batch("ROLLBACK").unwrap();
        db.close().unwrap();
        assert!(!sidecar(&path, "-wal").exists());
        let history = open(&home, Provider::OpenCode);
        assert!(history.immutable);
        assert_eq!(
            history
                .read("ses_Example", None, 10)
                .unwrap()
                .messages
                .len(),
            2
        );
        history.verify().unwrap();
        assert!(!sidecar(&path, "-wal").exists());
        assert!(!sidecar(&path, "-shm").exists());
    }

    #[test]
    fn indexed_history_work_stays_bounded_as_old_history_grows() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let oc = opencode(&home);
        let agy = antigravity(&home);
        oc.execute_batch("PRAGMA journal_mode=DELETE").unwrap();
        oc.execute_batch(
            "INSERT INTO session_v2 VALUES ('ses_Recent', 'Recent', NULL, 1000000, '/fixture');",
        )
        .unwrap();
        agy.execute(
            "INSERT INTO conversation_summaries VALUES (?1, 'Recent', '[\"file:///fixture\"]', '2026-01-01 00:00:00+00:00', '')",
            [AGY_ID],
        ).unwrap();
        agy.execute_batch(
            r#"WITH RECURSIVE ds(i) AS (
                  VALUES(2) UNION ALL SELECT i+1 FROM ds WHERE i<250
               ) INSERT INTO conversation_summaries SELECT
               printf('12345678-0000-4000-8000-%012d',i), 'Recent', '["file:///fixture"]',
               '2026-01-01 00:00:00+00:00', '' FROM ds;"#,
        )
        .unwrap();
        let measure = |provider| {
            let history = open(&home, provider);
            let steps = Arc::new(AtomicUsize::new(0));
            let progress = steps.clone();
            history.db.progress_handler(
                1,
                Some(move || {
                    progress.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            );
            let (recent, capped) = history.recent().unwrap();
            if provider == Provider::OpenCode {
                let page = history.read("ses_Recent", None, 2).unwrap();
                assert!(page.oversized_line_skipped);
                assert!(page.scan_capped);
                assert!(page.next_cursor.is_some());
            }
            (steps.load(Ordering::Relaxed), recent.len(), capped)
        };
        oc.execute_batch(
            r#"WITH RECURSIVE ds(i) AS (
                  VALUES(1) UNION ALL SELECT i+1 FROM ds WHERE i<400
               ) INSERT INTO session_message
                   SELECT 'new'||i, 'ses_Recent', 1000000+i, 'idle', 1000000+i, '{}' FROM ds;
               INSERT INTO session_message VALUES
                   ('big', 'ses_Recent', 1000500, 'user', 1000500, zeroblob(4000000));"#,
        )
        .unwrap();
        let (small_oc, _, _) = measure(Provider::OpenCode);
        let (small_agy, _, _) = measure(Provider::Antigravity);
        oc.execute_batch(
            r#"WITH RECURSIVE ds(i) AS (
                   VALUES(1) UNION ALL SELECT i+1 FROM ds WHERE i<100000
               ) INSERT INTO session_v2 SELECT 'ses_Old'||i, 'Older', NULL, i, '/fixture' FROM ds;
               WITH RECURSIVE ds(i) AS (
                   VALUES(1) UNION ALL SELECT i+1 FROM ds WHERE i<100000
               ) INSERT INTO session_message SELECT 'old'||i, 'ses_Old'||i, i, 'user', i, '{"text":"older"}' FROM ds;
               WITH RECURSIVE ds(i) AS (
                   VALUES(1) UNION ALL SELECT i+1 FROM ds WHERE i<10000
               ) INSERT INTO session_message SELECT 'tail'||i, 'ses_Recent', i, 'user', i, '{"text":"older"}' FROM ds;"#,
        ).unwrap();
        agy.execute_batch(
            r#"WITH RECURSIVE ds(i) AS (
                  VALUES(251) UNION ALL SELECT i+1 FROM ds WHERE i<100250
               ) INSERT INTO conversation_summaries SELECT
               printf('12345678-0000-4000-8000-%012d',i), 'Older', '["file:///fixture"]',
               '2025-01-01 00:00:00+00:00', '' FROM ds;"#,
        )
        .unwrap();
        let (large_oc, rows, capped) = measure(Provider::OpenCode);
        assert_eq!(rows, 1);
        assert!(capped);
        assert!(large_oc < small_oc + 100, "{small_oc} -> {large_oc}");
        let (large_agy, rows, capped) = measure(Provider::Antigravity);
        assert_eq!(rows, LIST_SCAN_LIMIT);
        assert!(capped);
        assert!(large_agy < small_agy + 100, "{small_agy} -> {large_agy}");
    }

    #[test]
    fn antigravity_reads_recent_text_and_rejects_transcript_aliases() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let db = antigravity(&home);
        db.execute(
            "INSERT INTO conversation_summaries VALUES (?1, 'Recent', '[\"file:///fixture%20folder\"]', '2026-01-01 00:00:00.12345+00:00', '')",
            [AGY_ID],
        ).unwrap();
        let path = transcript_path(&home, AGY_ID);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = File::create(&path).unwrap();
        file.seek(io::SeekFrom::Start(96 * 1024 * 1024)).unwrap();
        writeln!(file).unwrap();
        writeln!(file, r#"{{"type":"USER_INPUT","source":"USER_EXPLICIT","content":"question","created_at":"2026-01-01T00:00:00Z"}}"#).unwrap();
        writeln!(
            file,
            r#"{{"type":"GENERIC","source":"MODEL","content":"exclude","exit_code":0}}"#
        )
        .unwrap();
        writeln!(file, r#"{{"type":"PLANNER_RESPONSE","source":"MODEL","content":"answer","thinking":"exclude"}}"#).unwrap();
        let history = open(&home, Provider::Antigravity);
        let chat = history.chat(AGY_ID).unwrap().unwrap();
        assert_eq!(chat.folders, [PathBuf::from("/fixture folder")]);
        assert_eq!(chat.parent, None);
        let page = history.read(AGY_ID, None, 1).unwrap();
        assert_eq!(
            serde_json::to_value(page.messages).unwrap()[0]["text"],
            "answer"
        );
        let next = history.read(AGY_ID, page.next_cursor, 2).unwrap();
        assert_eq!(
            serde_json::to_value(next.messages).unwrap()[0]["text"],
            "question"
        );
        assert!(next.scan_capped);
        assert!(next.next_cursor.unwrap() > 95 * 1024 * 1024);
        assert!(history.read("../elsewhere", None, 1).is_err());
        let moved = path.with_file_name("other.jsonl");
        fs::rename(&path, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &path).unwrap();
        assert!(history.read(AGY_ID, None, 1).is_err());
    }
}
