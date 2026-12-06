//! Disk-backed CDP recordings. Only frame timing/size metadata stays in memory.
use crate::browser_control::{validate_evidence_label, BrowserControlError, Result, TargetKey};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::sync::{oneshot, Mutex};
use tokio::task::JoinHandle;
use tokio::time::{timeout, Instant};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};
use uuid::Uuid;

const LIMIT: Duration = Duration::from_secs(600);
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug, Serialize)]
pub struct Recording {
    pub id: String,
    pub label: String,
    pub duration_ms: u64,
    pub path: PathBuf,
}

impl Recording {
    pub fn result_json(&self) -> Value {
        json!({"recording": self})
    }
}

#[derive(Serialize)]
struct Metadata {
    id: String,
    label: String,
    page_url: String,
    started_unix_ms: u64,
    duration_ms: u64,
    width: u32,
    height: u32,
    frames: usize,
}

struct Active {
    stop: oneshot::Sender<()>,
    worker: JoinHandle<Result<Recording>>,
}

pub(crate) struct Recordings {
    root: PathBuf,
    active: Mutex<HashMap<TargetKey, Active>>,
}

impl Recordings {
    pub fn new(config_dir: &Path) -> Self {
        Self {
            root: config_dir.join("recordings"),
            active: Mutex::new(HashMap::new()),
        }
    }

    pub async fn start(
        &self,
        key: TargetKey,
        websocket: &str,
        page_url: &str,
        label: &str,
    ) -> Result<()> {
        let mut active = self.active.lock().await;
        if active
            .get(&key)
            .is_some_and(|item| !item.worker.is_finished())
        {
            return Err(error("this target is already recording"));
        }
        let label = validate_evidence_label(label)?;
        let mut socket = timeout(Duration::from_secs(10), connect_async(websocket))
            .await
            .map_err(|e| error(format!("connect recording CDP: {e}")))?
            .map_err(|e| error(format!("connect recording CDP: {e}")))?
            .0;
        let mut frames = Frames::new(&self.root, label, page_url)?;
        for (id, method, params) in [
            (1, "Page.enable", json!({})),
            (
                2,
                "Page.startScreencast",
                json!({"format":"jpeg", "quality":75, "maxWidth":1280, "everyNthFrame":1}),
            ),
        ] {
            send(&mut socket, id, method, params).await?;
            timeout(Duration::from_secs(10), async {
                loop {
                    let event = receive(&mut socket)
                        .await?
                        .ok_or_else(|| error("Chrome closed recording CDP during start"))?;
                    if event["id"] == id {
                        if let Some(failure) = event.get("error") {
                            return Err(error(format!("{method}: {failure}")));
                        }
                        return Ok(());
                    }
                    frame_event(&mut socket, &mut frames, &event).await?;
                }
            })
            .await
            .map_err(|e| error(format!("{method}: {e}")))??;
        }
        let (stop, stopped) = oneshot::channel();
        let worker = tokio::spawn(async move {
            let result = record(socket, frames, stopped).await;
            if let Err(error) = &result {
                eprintln!("browser recording failed: {error}");
            }
            result
        });
        active.insert(key, Active { stop, worker });
        Ok(())
    }

    pub async fn stop(&self, key: &TargetKey) -> Result<Recording> {
        let item = self
            .active
            .lock()
            .await
            .remove(key)
            .ok_or_else(|| error("this target has no recording to stop"))?;
        let already_stopped = item.worker.is_finished();
        let recording = finish(item).await?;
        if already_stopped {
            Err(error(format!(
                "this target has no recording to stop; recording already saved at {}",
                recording.path.display()
            )))
        } else {
            Ok(recording)
        }
    }

    pub async fn finish_owners(&self, owners: Option<&HashSet<String>>) -> Result<()> {
        let mut active = self.active.lock().await;
        let keys: Vec<_> = active
            .keys()
            .filter(|key| owners.is_none_or(|owners| owners.contains(&key.owner)))
            .cloned()
            .collect();
        // Signal every target before waiting for any encode to finish.
        let workers: Vec<_> = keys
            .into_iter()
            .filter_map(|key| active.remove(&key))
            .map(|item| {
                let _ = item.stop.send(());
                item.worker
            })
            .collect();
        drop(active);
        let mut failures = Vec::new();
        for worker in workers {
            match worker.await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => failures.push(error.to_string()),
                Err(error) => failures.push(format!("recording worker: {error}")),
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(error(failures.join("; ")))
        }
    }

    pub async fn finish_target(&self, key: &TargetKey) -> Result<()> {
        let item = self.active.lock().await.remove(key);
        if let Some(item) = item {
            finish(item).await?;
        }
        Ok(())
    }
}

async fn finish(item: Active) -> Result<Recording> {
    let _ = item.stop.send(());
    item.worker
        .await
        .map_err(|e| error(format!("recording worker: {e}")))?
}

async fn send(socket: &mut Socket, id: u64, method: &str, params: Value) -> Result<()> {
    socket
        .send(Message::Text(
            json!({"id":id,"method":method,"params":params}).to_string(),
        ))
        .await
        .map_err(|e| error(format!("recording CDP {method}: {e}")))
}

async fn receive(socket: &mut Socket) -> Result<Option<Value>> {
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                return serde_json::from_str(&text)
                    .map(Some)
                    .map_err(|e| error(format!("recording CDP JSON: {e}")))
            }
            Some(Ok(Message::Ping(data))) => socket
                .send(Message::Pong(data))
                .await
                .map_err(|e| error(format!("recording CDP pong: {e}")))?,
            None | Some(Ok(Message::Close(_))) => return Ok(None),
            Some(Err(e)) => return Err(error(format!("recording CDP read: {e}"))),
            _ => {}
        }
    }
}

async fn frame_event(socket: &mut Socket, frames: &mut Frames, event: &Value) -> Result<()> {
    if event["method"] != "Page.screencastFrame" {
        return Ok(());
    }
    let params = &event["params"];
    // Acknowledge even malformed frames so Chrome never stalls awaiting an ack.
    let ack_id = frames.next_ack_id;
    frames.next_ack_id += 1;
    send(
        socket,
        ack_id,
        "Page.screencastFrameAck",
        json!({"sessionId":params["sessionId"]}),
    )
    .await?;
    frames.append(params)
}

async fn record(
    mut socket: Socket,
    mut frames: Frames,
    mut stopped: oneshot::Receiver<()>,
) -> Result<Recording> {
    let deadline = frames.started + LIMIT;
    let capture_error = loop {
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => break None,
            _ = &mut stopped => break None,
            event = receive(&mut socket) => match event {
                Ok(Some(event)) => if let Err(e) = frame_event(&mut socket, &mut frames, &event).await { break Some(e); },
                Ok(None) => break None, // Target closed: save what arrived.
                Err(e) => break Some(e),
            }
        }
    };
    let duration = elapsed(frames.started, Instant::now());
    // A closed target cannot answer stop; encoding must still happen.
    let _ = timeout(
        Duration::from_secs(2),
        send(&mut socket, 4, "Page.stopScreencast", json!({})),
    )
    .await;
    let saved = frames.encode(duration, find_ffmpeg().as_deref()).await;
    match (saved, capture_error) {
        (Ok(recording), None) => Ok(recording),
        (Ok(recording), Some(e)) => Err(error(format!(
            "{e}; partial recording saved at {}",
            recording.path.display()
        ))),
        (Err(e), _) => Err(e),
    }
}

fn elapsed(started: Instant, now: Instant) -> Duration {
    now.saturating_duration_since(started).min(LIMIT)
}

struct Frames {
    root: PathBuf,
    dir: PathBuf,
    metadata: Metadata,
    started: Instant,
    timestamps: Vec<f64>,
    next_ack_id: u64,
}

impl Frames {
    fn new(root: &Path, label: &str, page_url: &str) -> Result<Self> {
        private_dir(root)?;
        let root = root
            .canonicalize()
            .map_err(|e| error(format!("resolve recordings {}: {e}", root.display())))?;
        let id = Uuid::new_v4().simple().to_string()[..16].to_string();
        let dir = root.join(format!(".{id}.frames"));
        private_dir(&dir)?;
        let metadata = Metadata {
            id,
            label: label.into(),
            page_url: page_url.into(),
            started_unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| error(e.to_string()))?
                .as_millis() as u64,
            duration_ms: 0,
            width: 0,
            height: 0,
            frames: 0,
        };
        private_write(
            &dir.join("metadata.json"),
            &serde_json::to_vec(&metadata).map_err(|e| error(e.to_string()))?,
        )?;
        Ok(Self {
            root,
            dir,
            metadata,
            started: Instant::now(),
            timestamps: Vec::new(),
            next_ack_id: 10,
        })
    }

    fn append(&mut self, params: &Value) -> Result<()> {
        let data = params["data"]
            .as_str()
            .ok_or_else(|| error("screencast frame omitted JPEG data"))?;
        let timestamp = params["metadata"]["timestamp"]
            .as_f64()
            .filter(|t| t.is_finite())
            .ok_or_else(|| error("screencast frame omitted timestamp"))?;
        let jpeg = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|e| error(format!("decode screencast JPEG: {e}")))?;
        if self.timestamps.is_empty() {
            let reader = image::ImageReader::with_format(
                std::io::Cursor::new(&jpeg),
                image::ImageFormat::Jpeg,
            );
            let (width, height) = reader
                .into_dimensions()
                .map_err(|e| error(format!("read screencast JPEG size: {e}")))?;
            // The encoder scales all later frames to this fixed, even viewport.
            self.metadata.width = width / 2 * 2;
            self.metadata.height = height / 2 * 2;
            if self.metadata.width == 0 || self.metadata.height == 0 {
                return Err(error("screencast JPEG is too small"));
            }
        }
        private_write(
            &self.dir.join(format!("{}.jpg", self.timestamps.len())),
            &jpeg,
        )?;
        let mut journal_options = OpenOptions::new();
        journal_options.append(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            journal_options.mode(0o600);
        }
        let mut journal = journal_options
            .open(self.dir.join("timestamps.jsonl"))
            .map_err(|e| error(format!("open recording timestamps: {e}")))?;
        writeln!(journal, "{timestamp}")
            .map_err(|e| error(format!("write recording timestamps: {e}")))?;
        self.timestamps.push(timestamp);
        Ok(())
    }

    async fn encode(mut self, duration: Duration, ffmpeg: Option<&Path>) -> Result<Recording> {
        self.metadata.duration_ms = duration.min(LIMIT).as_millis().max(1) as u64;
        self.metadata.frames = self.timestamps.len();
        private_write(
            &self.dir.join("metadata.json"),
            &serde_json::to_vec(&self.metadata).map_err(|e| error(e.to_string()))?,
        )?;
        let failure = |message: String| {
            error(format!(
                "{message}; recording frames kept at {}",
                self.dir.display()
            ))
        };
        let ffmpeg = ffmpeg.ok_or_else(|| failure("ffmpeg was not found on PATH, /opt/homebrew/bin/ffmpeg or /usr/local/bin/ffmpeg; install ffmpeg to encode MP4".into()))?;
        if self.timestamps.is_empty() {
            return Err(failure("Chrome supplied no recording frames".into()));
        }
        let duration_secs = self.metadata.duration_ms as f64 / 1000.0;
        let mut concat = String::from("ffconcat version 1.0\n");
        let mut previous = 0.0;
        for (i, _) in self.timestamps.iter().enumerate() {
            // Include initial page latency by holding the first frame from t=0.
            let end = self
                .timestamps
                .get(i + 1)
                .map(|t| t - self.metadata.started_unix_ms as f64 / 1000.0)
                // A final 1ms sample must fall inside -t, otherwise MP4 loses
                // the last still frame's hold time (the concat sentinel is cut).
                .unwrap_or(duration_secs - 0.001)
                .clamp(previous, (duration_secs - 0.001).max(previous));
            concat.push_str(&format!(
                "file '{i}.jpg'\noption framerate 1000\nduration {:.6}\n",
                (end - previous).max(0.001)
            ));
            previous = end;
        }
        concat.push_str(&format!(
            "file '{}.jpg'\noption framerate 1000\n",
            self.timestamps.len() - 1
        ));
        private_write(&self.dir.join("frames.ffconcat"), concat.as_bytes())?;
        let temporary_mp4 = self.dir.join("output.mp4");
        private_write(&temporary_mp4, &[])?;
        let output = Command::new(ffmpeg)
            .current_dir(&self.dir)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-y",
                "-f",
                "concat",
                "-safe",
                "0",
                "-i",
                "frames.ffconcat",
                "-an",
                "-c:v",
                "libx264",
                // Reordered B-frames give sparse VFR stills incorrect MP4 durations.
                "-bf",
                "0",
                "-threads",
                "2",
                "-pix_fmt",
                "yuv420p",
                "-vf",
            ])
            .arg(format!(
                "scale={}:{}:out_range=tv",
                self.metadata.width, self.metadata.height
            ))
            .args([
                "-color_range",
                "tv",
                "-fps_mode",
                "vfr",
                "-video_track_timescale",
                "1000000",
                "-t",
            ])
            .arg(format!("{duration_secs:.6}"))
            .args(["-movflags", "+faststart", "output.mp4"])
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| failure(format!("run ffmpeg {}: {e}", ffmpeg.display())))?;
        if !output.status.success() {
            return Err(failure(format!(
                "ffmpeg failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        set_private(&temporary_mp4, false)?;
        let path = self.root.join(format!("{}.mp4", self.metadata.id));
        let metadata_path = self.root.join(format!("{}.json", self.metadata.id));
        fs::rename(&temporary_mp4, &path)
            .map_err(|e| failure(format!("save MP4 {}: {e}", path.display())))?;
        fs::rename(self.dir.join("metadata.json"), &metadata_path)
            .map_err(|e| failure(format!("save metadata {}: {e}", metadata_path.display())))?;
        fs::remove_dir_all(&self.dir).map_err(|e| {
            error(format!(
                "recording saved at {}, but could not remove frames {}: {e}",
                path.display(),
                self.dir.display()
            ))
        })?;
        Ok(Recording {
            id: self.metadata.id,
            label: self.metadata.label,
            duration_ms: self.metadata.duration_ms,
            path,
        })
    }
}

fn error(message: impl Into<String>) -> BrowserControlError {
    BrowserControlError::new(message)
}

fn private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(|e| {
        error(format!(
            "create recording directory {}: {e}",
            path.display()
        ))
    })?;
    set_private(path, true)
}

fn set_private(path: &Path, directory: bool) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(if directory { 0o700 } else { 0o600 }),
        )
        .map_err(|e| error(format!("set recording permissions {}: {e}", path.display())))?;
    }
    #[cfg(not(unix))]
    let _ = (path, directory);
    Ok(())
}

fn private_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .and_then(|mut file| file.write_all(bytes))
        .map_err(|e| error(format!("write recording {}: {e}", path.display())))
}

fn find_ffmpeg() -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["ffmpeg.exe", "ffmpeg"]
    } else {
        &["ffmpeg"]
    };
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .chain([
            PathBuf::from("/opt/homebrew/bin/ffmpeg"),
            PathBuf::from("/usr/local/bin/ffmpeg"),
        ])
        .filter(|path| path.is_file() && executable(path))
        // The encoder changes cwd to the frames directory, so relative PATH
        // entries must be resolved while still in the caller's directory.
        .find_map(|path| path.canonicalize().ok())
}

fn executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use tempfile::tempdir;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio_tungstenite::accept_async;

    fn jpeg() -> Vec<u8> {
        let image = image::RgbImage::from_fn(65, 49, |x, y| image::Rgb([x as u8, y as u8, 128]));
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
            .encode_image(&image)
            .unwrap();
        jpeg
    }

    fn frame(timestamp: f64) -> Value {
        json!({"data":base64::engine::general_purpose::STANDARD.encode(jpeg()), "metadata":{"timestamp":timestamp}, "sessionId":42})
    }

    struct FakeCdp {
        url: String,
        events: mpsc::Sender<Option<Value>>,
        acks: Arc<AtomicUsize>,
        stops: Arc<AtomicUsize>,
        worker: JoinHandle<()>,
    }

    impl Drop for FakeCdp {
        fn drop(&mut self) {
            self.worker.abort();
        }
    }

    async fn fake_cdp() -> FakeCdp {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (events, mut receiver) = mpsc::channel::<Option<Value>>(8);
        let acks = Arc::new(AtomicUsize::new(0));
        let stops = Arc::new(AtomicUsize::new(0));
        let seen_acks = acks.clone();
        let seen_stops = stops.clone();
        let worker = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            loop {
                tokio::select! {
                    command = socket.next() => {
                        let Some(Ok(Message::Text(text))) = command else { break; };
                        let command: Value = serde_json::from_str(&text).unwrap();
                        match command["method"].as_str().unwrap() {
                            "Page.enable" => {},
                            "Page.startScreencast" => {
                                assert_eq!(command["params"]["format"], "jpeg");
                                assert_eq!(command["params"]["maxWidth"], 1280);
                            },
                            "Page.screencastFrameAck" => { assert_eq!(command["params"]["sessionId"],42); seen_acks.fetch_add(1, Ordering::SeqCst); },
                            "Page.stopScreencast" => { seen_stops.fetch_add(1, Ordering::SeqCst); },
                            method => panic!("unexpected CDP {method}"),
                        }
                        if socket.send(Message::Text(json!({"id":command["id"], "result":{}}).to_string())).await.is_err() { break; }
                    },
                    event = receiver.recv() => match event {
                        Some(Some(event)) => { if socket.send(Message::Text(event.to_string())).await.is_err() { break; } },
                        _ => { let _ = socket.close(None).await; break; },
                    }
                }
            }
        });
        FakeCdp {
            url,
            events,
            acks,
            stops,
            worker,
        }
    }

    async fn send_frame(fake: &FakeCdp) {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        fake.events
            .send(Some(
                json!({"method":"Page.screencastFrame", "params":frame(timestamp)}),
            ))
            .await
            .unwrap();
        timeout(Duration::from_secs(2), async {
            while fake.acks.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[test]
    fn injected_clock_caps_at_ten_minutes() {
        let start = Instant::now();
        assert_eq!(
            elapsed(start, start + Duration::from_secs(599)),
            Duration::from_secs(599)
        );
        assert_eq!(elapsed(start, start + LIMIT), LIMIT);
        assert_eq!(elapsed(start, start + Duration::from_secs(1200)), LIMIT);
    }

    #[tokio::test]
    async fn missing_ffmpeg_retains_frames_and_timestamps() {
        let dir = tempdir().unwrap();
        for binary in [None, Some(dir.path().join("absent-ffmpeg"))] {
            let mut frames = Frames::new(dir.path(), "checkout", "https://example.com/").unwrap();
            let recovery = frames.dir.clone();
            frames
                .append(&frame(frames.metadata.started_unix_ms as f64 / 1000.0))
                .unwrap();
            let failure = frames
                .encode(Duration::from_secs(1), binary.as_deref())
                .await
                .unwrap_err()
                .to_string();
            assert!(failure.contains("ffmpeg"), "{failure}");
            assert!(failure.contains(recovery.to_str().unwrap()), "{failure}");
            assert!(recovery.join("0.jpg").exists());
            assert!(recovery.join("timestamps.jsonl").exists());
            assert!(recovery.join("metadata.json").exists());
        }
    }

    #[tokio::test]
    async fn synthetic_jpegs_encode_with_real_timing_and_exact_contracts() {
        let Some(ffmpeg) = find_ffmpeg() else {
            eprintln!("skipped: ffmpeg unavailable");
            return;
        };
        let dir = tempdir().unwrap();
        let mut frames =
            Frames::new(dir.path(), "checkout on mobile", "https://example.com/cart").unwrap();
        let recovery = frames.dir.clone();
        let started_ms = frames.metadata.started_unix_ms;
        let started = started_ms as f64 / 1000.0;
        for offset in [0.0, 0.2, 0.8] {
            frames.append(&frame(started + offset)).unwrap();
        }
        let recording = frames
            .encode(Duration::from_millis(1200), Some(&ffmpeg))
            .await
            .unwrap();
        assert!(!recovery.exists());
        assert!(recording.path.is_absolute());
        assert_eq!(recording.id.len(), 16);
        assert!(recording
            .id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        assert_eq!(
            recording.result_json(),
            json!({"recording":{"id":recording.id,"label":"checkout on mobile","duration_ms":1200,"path":recording.path}})
        );
        let metadata: Value = serde_json::from_slice(
            &fs::read(dir.path().join(format!("{}.json", recording.id))).unwrap(),
        )
        .unwrap();
        assert_eq!(
            metadata,
            json!({"id":recording.id,"label":recording.label,"page_url":"https://example.com/cart","started_unix_ms":started_ms,"duration_ms":1200,"width":64,"height":48,"frames":3})
        );
        let mp4 = fs::read(&recording.path).unwrap();
        let atom = |name: &[u8]| mp4.windows(4).position(|bytes| bytes == name).unwrap();
        assert!(
            atom(b"moov") < atom(b"mdat"),
            "faststart places metadata first"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                dir.path().metadata().unwrap().permissions().mode() & 0o777,
                0o700
            );
            for extension in ["mp4", "json"] {
                assert_eq!(
                    dir.path()
                        .join(format!("{}.{}", recording.id, extension))
                        .metadata()
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600
                );
            }
        }
        let ffprobe = ffmpeg.with_file_name(if cfg!(windows) {
            "ffprobe.exe"
        } else {
            "ffprobe"
        });
        if ffprobe.is_file() {
            let probe = Command::new(ffprobe)
                .args([
                    "-v",
                    "error",
                    "-show_streams",
                    "-show_format",
                    "-show_frames",
                    "-of",
                    "json",
                ])
                .arg(&recording.path)
                .output()
                .await
                .unwrap();
            assert!(
                probe.status.success(),
                "{}",
                String::from_utf8_lossy(&probe.stderr)
            );
            let probe: Value = serde_json::from_slice(&probe.stdout).unwrap();
            assert_eq!(probe["streams"][0]["codec_name"], "h264");
            assert_eq!(probe["streams"][0]["pix_fmt"], "yuv420p");
            assert_eq!(probe["streams"][0]["width"], 64);
            assert_eq!(probe["streams"][0]["height"], 48);
            let duration: f64 = probe["format"]["duration"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            assert!((duration - 1.2).abs() < 0.06, "duration {duration}");
            let pts: Vec<f64> = probe["frames"]
                .as_array()
                .unwrap()
                .iter()
                .map(|frame| {
                    frame["best_effort_timestamp_time"]
                        .as_str()
                        .unwrap()
                        .parse()
                        .unwrap()
                })
                .collect();
            assert!(pts.iter().any(|p| (*p - 0.2).abs() < 0.01), "{pts:?}");
            assert!(pts.iter().any(|p| (*p - 0.8).abs() < 0.01), "{pts:?}");
        }
    }

    #[tokio::test]
    async fn recording_state_is_scoped_and_frames_are_acknowledged() {
        let dir = tempdir().unwrap();
        let recordings = Recordings::new(dir.path());
        let key = TargetKey::new("chat-a", "primary");
        assert!(recordings
            .stop(&key)
            .await
            .unwrap_err()
            .to_string()
            .contains("no recording"));
        let fake = fake_cdp().await;
        recordings
            .start(key.clone(), &fake.url, "https://example.com/", "test")
            .await
            .unwrap();
        assert!(recordings
            .start(key.clone(), &fake.url, "", "test")
            .await
            .unwrap_err()
            .to_string()
            .contains("already recording"));
        assert!(recordings
            .stop(&TargetKey::new("chat-b", "primary"))
            .await
            .is_err());
        assert!(recordings
            .stop(&TargetKey::new("chat-a", "other"))
            .await
            .is_err());
        send_frame(&fake).await;
        let result = recordings.stop(&key).await;
        if find_ffmpeg().is_some() {
            result.unwrap();
        } else {
            assert!(result.unwrap_err().to_string().contains("ffmpeg"));
        }
        assert!(recordings.stop(&key).await.is_err());
    }

    #[tokio::test]
    async fn target_closure_saves_and_session_release_stops_only_its_owner() {
        let Some(_) = find_ffmpeg() else {
            eprintln!("skipped: ffmpeg unavailable");
            return;
        };
        let dir = tempdir().unwrap();
        let recordings = Recordings::new(dir.path());
        let fake_a = fake_cdp().await;
        let fake_a2 = fake_cdp().await;
        let fake_b = fake_cdp().await;
        let key_a = TargetKey::new("chat-a", "primary");
        let key_a2 = TargetKey::new("chat-a", "design");
        let key_b = TargetKey::new("chat-b", "primary");
        recordings
            .start(key_a.clone(), &fake_a.url, "https://example.com/", "a")
            .await
            .unwrap();
        recordings
            .start(key_b.clone(), &fake_b.url, "https://example.com/", "b")
            .await
            .unwrap();
        recordings
            .start(key_a2.clone(), &fake_a2.url, "https://example.com/", "a2")
            .await
            .unwrap();
        send_frame(&fake_a).await;
        send_frame(&fake_a2).await;
        send_frame(&fake_b).await;
        recordings
            .finish_owners(Some(&HashSet::from(["chat-a".into()])))
            .await
            .unwrap();
        assert!(!recordings.active.lock().await.contains_key(&key_a));
        assert!(!recordings.active.lock().await.contains_key(&key_a2));
        assert_eq!(fake_a.stops.load(Ordering::SeqCst), 1);
        assert_eq!(fake_a2.stops.load(Ordering::SeqCst), 1);
        assert!(!recordings.active.lock().await[&key_b].worker.is_finished());
        fake_b.events.send(None).await.unwrap();
        timeout(Duration::from_secs(10), async {
            while !recordings.active.lock().await[&key_b].worker.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(recordings
            .stop(&key_b)
            .await
            .unwrap_err()
            .to_string()
            .contains("no recording"));
        assert_eq!(
            fs::read_dir(dir.path().join("recordings")).unwrap().count(),
            6
        );
    }

    #[tokio::test]
    async fn auto_stop_uses_the_injected_tokio_clock() {
        let Some(_) = find_ffmpeg() else {
            eprintln!("skipped: ffmpeg unavailable");
            return;
        };
        let dir = tempdir().unwrap();
        let recordings = Recordings::new(dir.path());
        let fake = fake_cdp().await;
        let key = TargetKey::new("chat-a", "primary");
        recordings
            .start(key.clone(), &fake.url, "https://example.com/", "cap")
            .await
            .unwrap();
        send_frame(&fake).await;
        tokio::time::pause();
        tokio::time::advance(LIMIT + Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        tokio::time::resume();
        timeout(Duration::from_secs(10), async {
            while !recordings.active.lock().await[&key].worker.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // The worker stops and saves without any explicit stop request.
        assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
        assert_eq!(
            fs::read_dir(dir.path().join("recordings")).unwrap().count(),
            2
        );
        let metadata_path = fs::read_dir(dir.path().join("recordings"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "json"))
            .unwrap();
        let metadata: Value = serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
        assert_eq!(metadata["duration_ms"], 600_000);
        assert!(metadata_path.with_extension("mp4").exists());
        assert!(recordings
            .stop(&key)
            .await
            .unwrap_err()
            .to_string()
            .contains("no recording"));
    }
}
