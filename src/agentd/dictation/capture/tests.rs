use super::*;
use crate::agentd::{
    dictation::tests::{service, Fake, FIXTURE_SAMPLE, FIXTURE_TEXT},
    protocol::v6::{DictationCancel, DictationFinish, DictationStarted},
    update::{driver, receipt::UpdatePolicy},
};
use futures_util::FutureExt;

fn start() -> Client {
    Client::Start(DictationStart {
        capture_id: "00000000-0000-4000-8000-000000000001".into(),
        encoding: DictationEncoding::F32Le.into(),
        sample_rate: SAMPLE_RATE,
        channels: 1,
        language: "en".into(),
    })
}

fn frame(seq: u64, samples: usize) -> Client {
    Client::Audio(DictationAudio {
        seq,
        data: FIXTURE_SAMPLE.to_le_bytes().repeat(samples),
    })
}

type Input = mpsc::Sender<Result<DictationClientMessage, Status>>;
type Reply = ReceiverStream<Result<DictationServerMessage, Status>>;

fn connect(service: &Arc<Service>) -> (Input, Reply) {
    let (input, writes) = mpsc::channel(8);
    (input, open(service, ReceiverStream::new(writes)))
}

async fn send(input: &Input, event: Client) {
    input
        .send(Ok(DictationClientMessage { event: Some(event) }))
        .await
        .unwrap();
}

async fn next(reply: &mut Reply) -> Server {
    time::timeout(Duration::from_secs(3), reply.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .event
        .unwrap()
}

async fn accepted(service: &Arc<Service>) -> (Input, Reply) {
    let (input, mut reply) = connect(service);
    send(&input, start()).await;
    assert!(matches!(next(&mut reply).await, Server::Accepted(_)));
    (input, reply)
}

async fn failure_code(reply: &mut Reply) -> Code {
    let Server::Failed(failure) = next(reply).await else {
        panic!("expected refusal")
    };
    assert!(reply.next().await.is_none());
    failure.code()
}

async fn finish_samples(input: &Input) {
    send(input, Client::Started(DictationStarted {})).await;
    send(input, frame(0, 1600)).await;
    send(input, Client::Finish(DictationFinish { samples: 1600 })).await;
}

async fn wait_until(mut check: impl FnMut() -> bool) {
    time::timeout(Duration::from_secs(3), async {
        while !check() {
            time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn start_refused_before_accept_when_disabled_missing_incompatible_preparing() {
    let root = tempfile::tempdir().unwrap();
    let service = service(root.path(), Arc::new(Fake::default()));
    for (state, code) in [
        (ModelState::Preparing, Code::Preparing),
        (ModelState::Missing("missing".into()), Code::ModelMissing),
        (
            ModelState::Incompatible("bad model".into()),
            Code::ModelIncompatible,
        ),
    ] {
        service.set_model(state);
        let (input, mut reply) = connect(&service);
        send(&input, start()).await;
        assert_eq!(failure_code(&mut reply).await, code);
    }
    {
        let mut inner = service.inner.lock().unwrap();
        inner.enabled = false;
        inner.update(&service.changes);
    }
    let (input, mut reply) = connect(&service);
    send(&input, start()).await;
    assert_eq!(failure_code(&mut reply).await, Code::Disabled);
    assert_eq!(service.activity.current().dictations, 0);
}

#[tokio::test]
async fn second_start_gets_already_active() {
    let root = tempfile::tempdir().unwrap();
    let engine = Arc::new(Fake {
        hold: true,
        ..Fake::default()
    });
    let service = service(root.path(), engine.clone());
    let (input, mut receiving) = accepted(&service).await;
    let (second, mut refused) = connect(&service);
    send(&second, start()).await;
    assert_eq!(failure_code(&mut refused).await, Code::AlreadyActive);

    finish_samples(&input).await;
    assert!(matches!(next(&mut receiving).await, Server::Progress(_)));
    wait_until(|| engine.jobs.load(Ordering::SeqCst) == 1).await;
    let (third, mut refused) = connect(&service);
    send(&third, start()).await;
    assert_eq!(failure_code(&mut refused).await, Code::AlreadyActive);
    send(&input, Client::Cancel(DictationCancel {})).await;
    assert!(receiving.next().await.is_none());
}

#[test]
fn limits_refuse_oversize_frame_unaligned_bytes_seq_gap_too_long() {
    let mut audio = Vec::new();
    for (seq, bytes) in [
        (0, vec![0; MAX_FRAME_BYTES + 4]),
        (0, vec![0; 3]),
        (1, vec![0; 4]),
        (0, vec![]),
        (0, f32::NAN.to_le_bytes().to_vec()),
    ] {
        assert_eq!(
            append(&mut audio, DictationAudio { seq, data: bytes }, 0)
                .unwrap_err()
                .0,
            Code::InvalidAudio
        );
        assert!(audio.is_empty());
    }
    let frame = DictationAudio {
        seq: 4,
        data: vec![0; 4],
    };
    audio.resize(MAX_SAMPLES, 0.0);
    assert_eq!(received_ms(audio.len()), MAX_DURATION_MS);
    assert_eq!(append(&mut audio, frame, 4,).unwrap_err().0, Code::TooLong);
}

#[test]
fn ten_minutes_grows_on_demand_and_keeps_frame_sizes_bounded() {
    use prost::Message as _;

    let mut audio = Vec::new();
    let frame = |seq| DictationAudio {
        seq,
        data: vec![0; MAX_FRAME_BYTES],
    };
    let last_frame = DictationClientMessage {
        event: Some(Client::Audio(frame(1199))),
    };
    assert_eq!(last_frame.encoded_len(), 32_011);
    assert!(last_frame.encoded_len() < MESSAGE_LIMIT);

    for seq in 0..1200 {
        append(&mut audio, frame(seq), seq).unwrap();
        if seq == 0 {
            assert_eq!(audio.capacity(), SAMPLE_RATE as usize);
        }
    }
    assert_eq!(received_ms(audio.len()), 600_000);
    assert_eq!(audio.capacity() * size_of::<f32>(), 38_400_000);
}

#[tokio::test(start_paused = true)]
async fn stall_fails_capture_after_3s() {
    let root = tempfile::tempdir().unwrap();
    let service = service(root.path(), Arc::new(Fake::default()));
    let (input, mut reply) = accepted(&service).await;
    time::advance(Duration::from_secs(9)).await;
    send(&input, Client::Started(DictationStarted {})).await;
    tokio::task::yield_now().await;
    time::advance(Duration::from_millis(2999)).await;
    assert!(reply.next().now_or_never().is_none());
    time::advance(Duration::from_millis(1)).await;
    assert_eq!(failure_code(&mut reply).await, Code::Stalled);
}

#[tokio::test(start_paused = true)]
async fn start_and_microphone_timeouts_and_audio_before_started() {
    let root = tempfile::tempdir().unwrap();
    let service = service(root.path(), Arc::new(Fake::default()));
    let (_input, mut reply) = connect(&service);
    time::advance(START_TIMEOUT).await;
    assert_eq!(
        reply.next().await.unwrap().unwrap_err().code(),
        tonic::Code::InvalidArgument
    );
    let (_input, mut reply) = accepted(&service).await;
    time::advance(OPEN_TIMEOUT).await;
    assert_eq!(failure_code(&mut reply).await, Code::MicTimeout);
    let (input, mut reply) = accepted(&service).await;
    send(&input, frame(0, 1600)).await;
    assert_eq!(failure_code(&mut reply).await, Code::InvalidAudio);
}

#[tokio::test]
async fn cancel_aborts_inference() {
    let root = tempfile::tempdir().unwrap();
    let engine = Arc::new(Fake {
        hold: true,
        ..Fake::default()
    });
    let service = service(root.path(), engine.clone());
    let (input, mut reply) = accepted(&service).await;
    finish_samples(&input).await;
    assert!(matches!(next(&mut reply).await, Server::Progress(_)));
    wait_until(|| engine.jobs.load(Ordering::SeqCst) == 1).await;
    send(&input, Client::Cancel(DictationCancel {})).await;
    assert!(reply.next().await.is_none());
    wait_until(|| {
        engine.aborts.load(Ordering::SeqCst) == 1 && service.activity.current().dictations == 0
    })
    .await;
}

#[tokio::test]
async fn replaced_model_is_checked_again_after_the_capture() {
    let root = tempfile::tempdir().unwrap();
    let engine = Arc::new(Fake {
        changed: true,
        ..Fake::default()
    });
    let service = service(root.path(), engine);
    let (input, mut reply) = accepted(&service).await;
    finish_samples(&input).await;
    let code = loop {
        match next(&mut reply).await {
            Server::Progress(_) => (),
            Server::Failed(failure) => break failure.code(),
            _ => panic!("expected a refusal"),
        }
    };
    assert_eq!(code, Code::ModelIncompatible);
    time::timeout(Duration::from_secs(3), service.refresh.notified())
        .await
        .expect("the model was not checked again");
    let model = &service.inner.lock().unwrap().model;
    assert!(matches!(model, ModelState::Ready(_)));
}

#[tokio::test]
async fn dropped_stream_frees_buffer() {
    let root = tempfile::tempdir().unwrap();
    let engine = Arc::new(Fake {
        hold: true,
        ..Fake::default()
    });
    let service = service(root.path(), engine.clone());
    let (input, reply) = accepted(&service).await;
    send(&input, Client::Started(DictationStarted {})).await;
    send(&input, frame(0, 1600)).await;
    drop(reply);
    wait_until(|| service.activity.current().dictations == 0).await;
    assert_eq!(engine.jobs.load(Ordering::SeqCst), 0);

    let (input, mut reply) = accepted(&service).await;
    finish_samples(&input).await;
    assert!(matches!(next(&mut reply).await, Server::Progress(_)));
    wait_until(|| engine.jobs.load(Ordering::SeqCst) == 1).await;
    drop(reply);
    wait_until(|| {
        engine.aborts.load(Ordering::SeqCst) == 1 && service.activity.current().dictations == 0
    })
    .await;
}

#[tokio::test]
async fn idle_update_waits_and_update_now_ends_capture() {
    let root = tempfile::tempdir().unwrap();
    let engine = Arc::new(Fake {
        hold: true,
        ..Fake::default()
    });
    let service = service(root.path(), engine.clone());
    let (input, mut reply) = accepted(&service).await;
    send(&input, Client::Started(DictationStarted {})).await;
    send(&input, frame(0, SAMPLE_RATE as usize / 2)).await;
    send(&input, frame(1, SAMPLE_RATE as usize / 2)).await;
    let assert_waiting = || {
        let activity = service.activity.current();
        assert_eq!(activity.dictations, 1);
        assert_eq!(driver::blocked(&activity), ["dictation"]);
        assert!(!driver::can_drain(UpdatePolicy::WhenIdle, &activity, 0));
        assert!(!service.activity.close_for_update(false));
    };
    assert!(matches!(next(&mut reply).await, Server::Progress(progress)
        if progress.phase() == DictationPhase::Receiving));
    assert_waiting();

    send(
        &input,
        Client::Finish(DictationFinish {
            samples: u64::from(SAMPLE_RATE),
        }),
    )
    .await;
    assert!(matches!(next(&mut reply).await, Server::Progress(progress)
        if progress.phase() == DictationPhase::Transcribing));
    wait_until(|| engine.jobs.load(Ordering::SeqCst) == 1).await;
    assert_waiting();
    assert!(service.activity.close_for_update(true));
    assert_eq!(failure_code(&mut reply).await, Code::Update);
    wait_until(|| service.activity.current().dictations == 0).await;
    assert!(driver::can_drain(
        UpdatePolicy::WhenIdle,
        &service.activity.current(),
        0
    ));
}

#[tokio::test]
async fn audio_never_persisted() {
    let root = tempfile::tempdir().unwrap();
    let engine = Arc::new(Fake::default());
    let service = service(root.path(), engine.clone());
    for _ in 0..20 {
        let (input, mut reply) = accepted(&service).await;
        finish_samples(&input).await;
        drop(input);
        let mut result = None;
        let mut progress_count = 0;
        while let Some(message) = reply.next().await {
            match message.unwrap().event.unwrap() {
                Server::Progress(_) => progress_count += 1,
                Server::Result(value) => assert!(result.replace(value.text).is_none()),
                _ => panic!("unexpected dictation outcome"),
            }
        }
        assert_eq!(result.as_deref(), Some(FIXTURE_TEXT));
        assert!((1..=10).contains(&progress_count));
        assert_eq!(service.activity.current().dictations, 0);
    }
    assert_eq!(engine.jobs.load(Ordering::SeqCst), 20);
    // This isolated service has no log or capture file. The production
    // backend also suppresses Whisper/GGML's native diagnostic sinks.
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}

#[test]
fn transcript_text_not_logged() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "agentd::dictation::capture::tests::audio_never_persisted",
            "--nocapture",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    let audio_signature = FIXTURE_SAMPLE.to_le_bytes().repeat(4);
    for log in [&output.stdout, &output.stderr] {
        assert!(!log
            .windows(FIXTURE_TEXT.len())
            .any(|bytes| bytes == FIXTURE_TEXT.as_bytes()));
        assert!(!log
            .windows(audio_signature.len())
            .any(|bytes| bytes == audio_signature));
    }
}

/// Only the mini gate supplies this path. Keep the owner model outside the
/// installed configuration and use Apple's synthetic voice in memory.
fn real_model() -> (tempfile::TempDir, Arc<Service>, Vec<f32>) {
    let supplied = std::env::var_os("GITTERM_V6_STT_TEST_MODEL")
        .map(std::path::PathBuf::from)
        .expect("set GITTERM_V6_STT_TEST_MODEL to a scratch copy of the test model");
    assert!(supplied.is_absolute());
    let root = tempfile::tempdir().unwrap();
    let model_dir = root.path().join("models");
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&model_dir)
        .unwrap();
    std::fs::copy(supplied, model_dir.join(super::super::model::FILE_NAME)).unwrap();
    let service = Service::new(
        root.path().into(),
        Default::default(),
        CancellationToken::new(),
    );
    service.set_model(service.prepare_model(None));
    assert_eq!(service.watch().0.state(), DictationState::Ready);

    // AVSpeechSynthesizer's buffer callback is an output-only API. Emit the
    // synthetic fixture through a pipe without opening an audio device.
    let swift = r#"
import AVFoundation
import Foundation
let synth = AVSpeechSynthesizer()
let phrase = AVSpeechUtterance(string: "The quick brown fox jumps over the lazy dog.")
phrase.voice = AVSpeechSynthesisVoice(language: "en-US")
var done = false
var rate = 0.0
var pcm: [Float] = []
synth.write(phrase) { buffer in
    DispatchQueue.main.async {
        guard let input = buffer as? AVAudioPCMBuffer else { exit(1) }
        if input.frameLength == 0 {
            done = true
        } else if let floats = input.floatChannelData {
            rate = input.format.sampleRate
            pcm.append(contentsOf: UnsafeBufferPointer(start: floats[0], count: Int(input.frameLength)))
        } else if let ints = input.int16ChannelData {
            rate = input.format.sampleRate
            pcm.append(contentsOf: UnsafeBufferPointer(start: ints[0], count: Int(input.frameLength))
                .map { Float($0) / 32768.0 })
        } else {
            exit(1)
        }
    }
}
let deadline = Date().addingTimeInterval(30)
while !done && Date() < deadline { RunLoop.main.run(until: Date().addingTimeInterval(0.01)) }
guard done && !pcm.isEmpty && rate > 0 else { exit(1) }
let ratio = rate / 16000
let output = (0..<Int(Double(pcm.count) / ratio)).map { index -> UInt32 in
    let offset = Double(index) * ratio
    let left = Int(offset)
    let next = min(left + 1, pcm.count - 1)
    return (pcm[left] + (pcm[next] - pcm[left]) * Float(offset - Double(left))).bitPattern.littleEndian
}
output.withUnsafeBufferPointer { buffer in
    FileHandle.standardOutput.write(Data(buffer: buffer))
}
"#;
    let output = std::process::Command::new("/usr/bin/swift")
        .args(["-e", swift])
        .env(
            "CLANG_MODULE_CACHE_PATH",
            root.path().join("swift-module-cache"),
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "Apple speech synthesis fixture failed"
    );
    let (samples, tail) = output.stdout.as_chunks::<{ size_of::<f32>() }>();
    assert!(tail.is_empty());
    let pcm = samples
        .iter()
        .copied()
        .map(f32::from_le_bytes)
        .collect::<Vec<_>>();
    assert!(!pcm.is_empty());
    (root, service, pcm)
}

fn audio_for_seconds(pcm: &[f32], seconds: usize) -> Vec<f32> {
    pcm.iter()
        .copied()
        .cycle()
        .take(SAMPLE_RATE as usize * seconds)
        .collect()
}

async fn real_result(service: &Arc<Service>, audio: &[f32]) -> String {
    let (input, mut reply) = accepted(service).await;
    send(&input, Client::Started(DictationStarted {})).await;
    for (seq, chunk) in audio.chunks(1600).enumerate() {
        let data = chunk
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        send(
            &input,
            Client::Audio(DictationAudio {
                seq: seq as u64,
                data,
            }),
        )
        .await;
        time::advance(Duration::from_millis(100)).await;
    }
    send(
        &input,
        Client::Finish(DictationFinish {
            samples: audio.len() as u64,
        }),
    )
    .await;
    drop(input);
    while let Some(response) = reply.next().await {
        match response.unwrap().event.unwrap() {
            Server::Progress(_) => (),
            Server::Result(result) => {
                assert!(reply.next().await.is_none());
                return result.text;
            }
            Server::Failed(reason) => panic!("recognition failed: {}", reason.message),
            Server::Accepted(_) => panic!("second acceptance"),
        }
    }
    panic!("dictation finished without a result")
}

#[tokio::test(start_paused = true)]
#[ignore = "requires a scratch GITTERM_V6_STT_TEST_MODEL and the mini's Apple voice"]
async fn transcript_matches_in_process() {
    let (root, service, pcm) = real_model();
    let path = root
        .path()
        .join("models")
        .join(super::super::model::FILE_NAME);
    for seconds in [3, 10, 30, 60, MAX_DURATION_MS as usize / 1000] {
        let audio = audio_for_seconds(&pcm, seconds);
        let baseline =
            gitterm_core::dictation::transcribe(audio.clone(), SAMPLE_RATE, &path).unwrap();
        let result = real_result(&service, &audio).await;
        assert!(
            !baseline.is_empty(),
            "synthetic speech yielded an empty baseline"
        );
        assert!(
            baseline == result,
            "transcript differs for {seconds} seconds"
        );
    }
}

fn rss_kib() -> u64 {
    let output = std::process::Command::new("/bin/ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

#[tokio::test(start_paused = true)]
#[ignore = "measures the ten-minute limit using a scratch model and synthetic speech"]
async fn ten_minute_agent_memory_and_result_latency() {
    let (_root, service, pcm) = real_model();
    let baseline = rss_kib();
    let (input, mut reply) = accepted(&service).await;
    send(&input, Client::Started(DictationStarted {})).await;
    let mut samples = pcm.iter().copied().cycle();
    for seq in 0..(MAX_SAMPLES / 1600) as u64 {
        let data = (&mut samples)
            .take(1600)
            .flat_map(f32::to_le_bytes)
            .collect();
        send(&input, Client::Audio(DictationAudio { seq, data })).await;
    }
    tokio::task::yield_now().await;
    let buffered = rss_kib();
    let start = std::time::Instant::now();
    send(
        &input,
        Client::Finish(DictationFinish {
            samples: MAX_SAMPLES as u64,
        }),
    )
    .await;
    drop(input);
    let result = loop {
        match reply.next().await.unwrap().unwrap().event.unwrap() {
            Server::Progress(_) => (),
            Server::Result(result) => break result,
            _ => panic!("The ten-minute recording did not return a result"),
        }
    };
    let elapsed = start.elapsed();
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage initializes the struct on success.
    assert_eq!(
        unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) },
        0
    );
    let peak_bytes = unsafe { usage.assume_init() }.ru_maxrss;
    eprintln!("Ten-minute dictation: baseline {baseline} KiB RSS, buffered {buffered} KiB RSS, peak {peak_bytes} bytes RSS, Finish to Result {elapsed:?}");
    assert!(!result.text.is_empty());
    assert!(elapsed < Duration::from_secs(320));
}

#[tokio::test(start_paused = true)]
#[ignore = "requires a scratch GITTERM_V6_STT_TEST_MODEL and the mini's Apple voice"]
async fn rss_returns_after_jobs() {
    let (_root, service, pcm) = real_model();
    let audio = audio_for_seconds(&pcm, 30);
    // The first job loads the process-wide inference and graphics libraries.
    assert!(!real_result(&service, &audio).await.is_empty());
    let baseline = rss_kib();
    for job in 2..=20 {
        assert!(!real_result(&service, &audio).await.is_empty());
        let current = rss_kib();
        assert!(
            current <= baseline + 20 * 1024,
            "job {job}: RSS {current} KiB, baseline {baseline} KiB"
        );
    }
}
