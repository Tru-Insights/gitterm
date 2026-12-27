use std::{
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
    time::Duration,
};

use futures_util::{Stream, StreamExt};
use gitterm_core::dictation::{InferenceHooks, SAMPLE_RATE};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{self, Instant},
};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tonic::Status;

use super::{unavailable, InferenceError, ModelState, Service};
use crate::agentd::{
    lifecycle::{DictationActivity, TaskWorkState},
    protocol::v6::{
        dictation_client_message::Event as Client, dictation_server_message::Event as Server,
        DictationAccepted, DictationAudio, DictationClientMessage, DictationEncoding,
        DictationFailed, DictationFailureCode as Code, DictationLimits, DictationPhase,
        DictationProgress, DictationResult, DictationServerMessage, DictationStart, DictationState,
    },
};

const START_TIMEOUT: Duration = Duration::from_secs(2);
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
const STALL_TIMEOUT: Duration = Duration::from_secs(3);
const RATE_ALLOWANCE: Duration = Duration::from_secs(2);
const MAX_FRAME_BYTES: usize = 32_000;
const MAX_DURATION_MS: u32 = 300_000;
const MAX_SAMPLES: usize = SAMPLE_RATE as usize * (MAX_DURATION_MS as usize / 1000);

// Allow one slightly oversized frame to reach the protocol validator, while
// bounding the decoder itself independently of tonic's other services.
pub(in crate::agentd) const MESSAGE_LIMIT: usize = MAX_FRAME_BYTES + 1024;

type Failure = (Code, String);
type Output = mpsc::Sender<Result<DictationServerMessage, Status>>;

pub(super) fn limits() -> DictationLimits {
    DictationLimits {
        sample_rate: SAMPLE_RATE,
        channels: 1,
        encoding: DictationEncoding::F32Le.into(),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        max_duration_ms: MAX_DURATION_MS,
    }
}

struct Capture {
    service: Arc<Service>,
    activity: Option<DictationActivity>,
}

impl Capture {
    fn admit(service: &Arc<Service>) -> Result<Arc<Self>, Failure> {
        let mut inner = service.inner.lock().unwrap();
        if inner.active {
            return Err((Code::AlreadyActive, "Dictation is already active".into()));
        }
        if inner.checking_model || inner.status.state() != DictationState::Ready {
            return Err(unavailable(&inner));
        }
        let activity = service.activity.admit_dictation().ok_or_else(update)?;
        inner.active = true;
        inner.update(&service.changes);
        Ok(Arc::new(Self {
            service: service.clone(),
            activity: Some(activity),
        }))
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let mut inner = self.service.inner.lock().unwrap();
        drop(self.activity.take());
        inner.active = false;
        inner.update(&self.service.changes);
        if std::mem::take(&mut inner.refresh_after_capture) {
            self.service.refresh.notify_one();
        }
    }
}

pub(super) fn open(
    service: &Arc<Service>,
    input: impl Stream<Item = Result<DictationClientMessage, Status>> + Send + Unpin + 'static,
) -> ReceiverStream<Result<DictationServerMessage, Status>> {
    let start_deadline = Instant::now() + START_TIMEOUT;
    let service = service.clone();
    let (output, rx) = mpsc::channel(4);
    tokio::spawn(async move {
        let mut drain = service.activity.subscribe_task_work();
        let cancel = service.stop.child_token();
        let _cancel_on_exit = cancel.clone().drop_guard();
        let capture = run(&service, input, &output, start_deadline, &cancel);
        tokio::select! {
            biased;
            () = output.closed() => (),
            () = cancel.cancelled() => (),
            () = draining(&mut drain) => {
                cancel.cancel();
                let _ = output.try_send(Ok(event(failure(update()))));
            },
            () = capture => (),
        }
    });
    ReceiverStream::new(rx)
}

fn update() -> Failure {
    (Code::Update, "The agent is updating".into())
}

async fn draining(changes: &mut watch::Receiver<TaskWorkState>) {
    let _ = changes.wait_for(|state| state.draining).await;
}

async fn run(
    service: &Arc<Service>,
    mut input: impl Stream<Item = Result<DictationClientMessage, Status>> + Unpin,
    output: &Output,
    start_deadline: Instant,
    cancel: &CancellationToken,
) {
    let start = match time::timeout_at(start_deadline, incoming(&mut input)).await {
        Ok(Ok(Some(Client::Start(start)))) if valid_start(&start) => start,
        _ => {
            let _ = output.send(Err(Status::invalid_argument(
                "Send Start within two seconds with a capture UUID and mono 16 kHz English f32 LE audio",
            ))).await;
            return;
        }
    };
    let capture = match Capture::admit(service) {
        Ok(capture) => capture,
        Err(error) => {
            let _ = output.send(Ok(event(failure(error)))).await;
            return;
        }
    };
    let capture_id = start.capture_id;
    if output
        .send(Ok(event(Server::Accepted(DictationAccepted {
            capture_id: capture_id.clone(),
            limits: Some(limits()),
        }))))
        .await
        .is_err()
    {
        return;
    }

    let outcome = match receive(&mut input, output).await {
        Ok(None) => return,
        Err(error) => failure(error),
        Ok(Some(audio)) => match infer(capture.clone(), audio, &mut input, output, cancel).await {
            Ok(Some(text)) => Server::Result(DictationResult { capture_id, text }),
            Ok(None) => return,
            Err(error) => failure(error),
        },
    };
    let _ = output.send(Ok(event(outcome))).await;
    drop(capture);
}

fn valid_start(start: &DictationStart) -> bool {
    start.capture_id.len() == 36
        && uuid::Uuid::parse_str(&start.capture_id).is_ok()
        && start.encoding() == DictationEncoding::F32Le
        && start.sample_rate == SAMPLE_RATE
        && start.channels == 1
        && start.language == "en"
}

async fn incoming(
    input: &mut (impl Stream<Item = Result<DictationClientMessage, Status>> + Unpin),
) -> Result<Option<Client>, Failure> {
    match input.next().await {
        Some(Ok(message)) => message
            .event
            .map(Some)
            .ok_or_else(|| invalid("Empty dictation message")),
        Some(Err(status)) if status.code() == tonic::Code::OutOfRange => {
            Err(invalid("Dictation frame exceeds the decoder limit"))
        }
        Some(Err(_)) | None => Ok(None),
    }
}

async fn receive(
    input: &mut (impl Stream<Item = Result<DictationClientMessage, Status>> + Unpin),
    output: &Output,
) -> Result<Option<Vec<f32>>, Failure> {
    match time::timeout(OPEN_TIMEOUT, incoming(input)).await {
        Err(_) => {
            return Err((
                Code::MicTimeout,
                "The microphone did not start within ten seconds".into(),
            ))
        }
        Ok(message) => match message? {
            Some(Client::Started(_)) => (),
            Some(Client::Cancel(_)) | None => return Ok(None),
            _ => return Err(invalid("Send Started before audio or Finish")),
        },
    }

    let started = Instant::now();
    let mut seq = 0;
    let mut received = Vec::with_capacity(MAX_SAMPLES);
    let mut reported_seconds = 0;
    loop {
        let message = time::timeout(STALL_TIMEOUT, incoming(input))
            .await
            .map_err(|_| (Code::Stalled, "Dictation stalled; retry".into()))??;
        match message {
            Some(Client::Audio(frame)) => {
                append(&mut received, frame, seq, started.elapsed())?;
                seq += 1;
                let millis = received_ms(received.len());
                if millis / 1000 > reported_seconds {
                    reported_seconds = millis / 1000;
                    let _ =
                        output.try_send(Ok(event(progress(DictationPhase::Receiving, millis, 0))));
                }
            }
            Some(Client::Finish(finish)) => {
                if received.is_empty() || finish.samples != received.len() as u64 {
                    return Err(invalid(
                        "Finish sample count does not match the captured audio",
                    ));
                }
                return Ok(Some(received));
            }
            Some(Client::Cancel(_)) | None => return Ok(None),
            _ => {
                return Err(invalid(
                    "Unexpected dictation message while receiving audio",
                ))
            }
        }
    }
}

fn append(
    audio: &mut Vec<f32>,
    frame: DictationAudio,
    seq: u64,
    elapsed: Duration,
) -> Result<(), Failure> {
    if frame.seq != seq
        || frame.data.is_empty()
        || frame.data.len() > MAX_FRAME_BYTES
        || !frame.data.len().is_multiple_of(size_of::<f32>())
    {
        return Err(invalid(
            "Audio must be sequential, aligned f32 frames within the size limit",
        ));
    }
    let total = audio.len() + frame.data.len() / size_of::<f32>();
    if total > MAX_SAMPLES {
        return Err((Code::TooLong, "Dictation is limited to five minutes".into()));
    }
    let duration = Duration::from_nanos(total as u64 * 1_000_000_000 / u64::from(SAMPLE_RATE));
    if duration > elapsed.saturating_add(RATE_ALLOWANCE) {
        return Err(invalid("Audio arrived faster than the real-time allowance"));
    }
    for &bytes in frame.data.as_chunks::<{ size_of::<f32>() }>().0 {
        let sample = f32::from_le_bytes(bytes);
        if !sample.is_finite() {
            return Err(invalid("Audio samples must be finite"));
        }
        audio.push(sample);
    }
    Ok(())
}

async fn infer(
    capture: Arc<Capture>,
    audio: Vec<f32>,
    input: &mut (impl Stream<Item = Result<DictationClientMessage, Status>> + Unpin),
    output: &Output,
    cancel: &CancellationToken,
) -> Result<Option<String>, Failure> {
    let millis = received_ms(audio.len());
    if output
        .send(Ok(event(progress(DictationPhase::Transcribing, millis, 0))))
        .await
        .is_err()
    {
        return Ok(None);
    }
    let (done, mut result) = oneshot::channel();
    let worker_cancel = cancel.child_token();
    let _abort_worker_on_exit = worker_cancel.clone().drop_guard();
    let worker_output = output.clone();
    std::thread::Builder::new()
        .name("gitterm-dictation-inference".into())
        .spawn(move || {
            let completed = if set_inference_qos().is_err() || worker_cancel.is_cancelled() {
                Err(InferenceError::Compute)
            } else {
                let last = AtomicU32::new(0);
                let progress = |percent: i32| {
                    // The phase-start event plus at most nine progress events.
                    let step = (percent.clamp(0, 99) as u32 / 10) * 10;
                    if step > last.fetch_max(step, Ordering::Relaxed) {
                        let _ = worker_output.try_send(Ok(event(self::progress(
                            DictationPhase::Transcribing,
                            millis,
                            step,
                        ))));
                    }
                };
                let hooks = InferenceHooks {
                    progress: &progress,
                    abort: &|| worker_cancel.is_cancelled(),
                };
                capture
                    .service
                    .backend
                    .transcribe(&capture.service.root, &audio, hooks)
            };
            drop(audio);
            match &completed {
                Err(InferenceError::Model(detail)) => capture
                    .service
                    .set_model(ModelState::Incompatible(detail.clone())),
                Err(InferenceError::ModelChanged(_)) => {
                    capture.service.inner.lock().unwrap().refresh_after_capture = true;
                }
                _ => (),
            }
            drop(capture);
            let _ = done.send(completed);
        })
        .map_err(|_| compute_failure())?;

    // A send-side half-close after Finish is allowed. Closing the response,
    // explicit Cancel, and a forced update all set the same abort token.
    let mut reads = true;
    loop {
        tokio::select! {
            biased;
            message = incoming(input), if reads => match message? {
                Some(Client::Cancel(_)) => return Ok(None),
                Some(_) => return Err(invalid("Only Cancel can follow Finish")),
                None => reads = false,
            },
            completed = &mut result => return match completed {
                Ok(Ok(text)) => Ok(Some(text)),
                Ok(Err(InferenceError::Model(detail) | InferenceError::ModelChanged(detail))) => Err((Code::ModelIncompatible, detail)),
                _ => Err(compute_failure()),
            },
        }
    }
}

fn set_inference_qos() -> std::io::Result<()> {
    // Darwin pthread/qos.h. The setter applies to the calling thread.
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(
            qos_class: libc::c_uint,
            relative_priority: libc::c_int,
        ) -> libc::c_int;
    }
    const QOS_CLASS_USER_INITIATED: libc::c_uint = 0x19;
    // SAFETY: the arguments are a Darwin QoS enum and its supported priority.
    let error = unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INITIATED, 0) };
    if error == 0 {
        Ok(())
    } else {
        Err(std::io::Error::from_raw_os_error(error))
    }
}

fn invalid(message: &str) -> Failure {
    (Code::InvalidAudio, message.into())
}

fn compute_failure() -> Failure {
    (Code::InferenceFailed, "Speech recognition failed".into())
}

fn received_ms(samples: usize) -> u32 {
    (samples as u64 * 1000 / u64::from(SAMPLE_RATE)) as u32
}

fn event(event: Server) -> DictationServerMessage {
    DictationServerMessage { event: Some(event) }
}

fn failure((code, message): Failure) -> Server {
    Server::Failed(DictationFailed {
        code: code.into(),
        message,
    })
}

fn progress(phase: DictationPhase, received_ms: u32, percent: u32) -> Server {
    Server::Progress(DictationProgress {
        phase: phase.into(),
        received_ms,
        percent,
    })
}

#[cfg(test)]
mod tests;
