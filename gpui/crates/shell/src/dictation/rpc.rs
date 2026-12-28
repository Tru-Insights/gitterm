//! One owner-loopback RPC per utterance. Audio and results are transient.
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::stream;
use gitterm_core::{
    dictation::{MAX_DURATION_MS, SAMPLE_RATE},
    remote::{
        client::local_owner_headers,
        protocol::v6::{
            self as pb, DictationEncoding, DictationFailureCode as Failure, DictationPhase,
            DictationState, dictation_client_message::Event as Client,
            dictation_server_message::Event as Server,
        },
        stage4_client::Stage4Session,
    },
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{self, Instant},
};
use tonic::{Request, Streaming, transport::Channel};

use super::{
    Link, Notice, Update,
    capture::{Capture, Engine, FRAME_SAMPLES, Take},
};

const ACCEPT_TIMEOUT: Duration = Duration::from_secs(2);
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
const CANCEL_GRACE: Duration = Duration::from_millis(250);
const RESULT_BASE: Duration = Duration::from_secs(20);
const RESULT_DURATION_DIVISOR: u32 = 2;

fn result_timeout(samples: u64) -> Duration {
    RESULT_BASE
        + Duration::from_secs_f64(samples as f64 / f64::from(SAMPLE_RATE)) / RESULT_DURATION_DIVISOR
}

fn request<T>(body: T) -> Request<T> {
    let mut request = Request::new(body);
    local_owner_headers(&mut request);
    request
        .metadata_mut()
        .insert("gitterm-dictation", "v1".parse().unwrap());
    request
}

pub(super) async fn statuses(
    mut link: watch::Receiver<Link>,
    send: watch::Sender<(Option<Channel>, Notice)>,
) {
    loop {
        let socket = link.borrow_and_update().clone();
        match socket {
            Link::Unavailable(notice) => {
                send.send_replace((None, notice));
            }
            Link::Connected(channel) => {
                let watch = watch_status(channel, &send);
                tokio::select! {
                    () = watch => {
                        send.send_replace((None, Notice::AgentStopped));
                    }
                    changed = link.changed() => {
                        if changed.is_err() { return; }
                        send.send_replace((None, Notice::AgentStopped));
                        continue;
                    },
                    () = send.closed() => return,
                }
            }
        }
        tokio::select! {
            changed = link.changed() => if changed.is_err() { return; },
            () = send.closed() => return,
        }
    }
}

async fn watch_status(channel: Channel, send: &watch::Sender<(Option<Channel>, Notice)>) {
    let mut client = pb::dictation_client::DictationClient::new(channel.clone());
    let Ok(result) = client
        .watch_status(request(pb::DictationStatusRequest {}))
        .await
    else {
        return;
    };
    let mut messages = result.into_inner();
    while let Ok(Some(status)) = messages.message().await {
        let notice = status_notice(status);
        let connected = (notice == Notice::Idle || notice.is_install()).then(|| channel.clone());
        send.send_if_modified(|state| {
            if state.1 == notice {
                return false;
            }
            *state = (connected, notice);
            true
        });
    }
}

fn status_notice(status: pb::DictationStatus) -> Notice {
    if let Some(progress) = status
        .install
        .as_ref()
        .filter(|progress| progress.total != 0)
    {
        return Notice::Installing {
            request_id: progress.request_id.clone(),
            percent: (progress.received.min(progress.total) as u128 * 100 / progress.total as u128)
                as u8,
            bytes: progress.total,
            finishing: progress.finishing,
        };
    }
    if status.install_bytes != 0
        && matches!(
            status.state(),
            DictationState::ModelMissing | DictationState::ModelIncompatible
        )
    {
        return Notice::InstallModel {
            bytes: status.install_bytes,
            failed: !status.install_error.is_empty(),
        };
    }
    match status.state() {
        DictationState::Ready => Notice::Idle,
        DictationState::Active => Notice::Busy,
        DictationState::Disabled => Notice::Off,
        DictationState::ModelMissing => Notice::ModelMissing,
        DictationState::ModelIncompatible => Notice::ModelIncompatible,
        DictationState::Preparing => Notice::Preparing,
        DictationState::Unspecified => Notice::UpdateAgent,
    }
}

pub(super) async fn install_action(
    channel: Channel,
    cancel: Option<String>,
) -> Result<(), tonic::Code> {
    let mut client = pb::dictation_client::DictationClient::new(channel);
    if let Some(request_id) = cancel {
        let mut cancel = request(pb::CancelInstallRequest { request_id });
        cancel.set_timeout(Duration::from_secs(5));
        client.cancel_install(cancel).await.map(|_| ())
    } else {
        client
            .install_model(request(pb::InstallModelRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
            }))
            .await
            .map(|_| ())
    }
    .map_err(|status| status.code())
}

pub(super) async fn host_enabled(
    session: Stage4Session,
    mut online: watch::Receiver<Option<bool>>,
    send: watch::Sender<bool>,
) {
    loop {
        let available = *online.borrow_and_update() != Some(false);
        if available {
            tokio::select! {
                () = read_enabled(&session, &send) => (),
                changed = online.changed() => {
                    if changed.is_err() { return; }
                    continue;
                }
                () = send.closed() => return,
            }
        }
        tokio::select! {
            changed = online.changed() => if changed.is_err() { return; },
            () = send.closed() => return,
        }
    }
}

async fn read_enabled(session: &Stage4Session, send: &watch::Sender<bool>) {
    let Ok(mut watch) = session.watch_host_settings(0).await else {
        return;
    };
    while let Ok(Some(event)) = watch.message().await {
        use pb::host_settings_event::Event;
        let enabled = match event.event {
            Some(Event::Snapshot(snapshot) | Event::Reset(snapshot)) => snapshot_enabled(snapshot),
            Some(Event::Delta(group)) if group.name == "stt_enabled" => group_enabled(&group.json),
            _ => continue,
        };
        if let Some(enabled) = enabled {
            send.send_if_modified(|current| {
                let changed = *current != enabled;
                *current = enabled;
                changed
            });
        }
    }
}

fn snapshot_enabled(snapshot: pb::HostSettingsSnapshot) -> Option<bool> {
    snapshot
        .groups
        .into_iter()
        .find(|group| group.name == "stt_enabled")
        .map_or(Some(true), |group| group_enabled(&group.json))
}

fn group_enabled(json: &str) -> Option<bool> {
    serde_json::from_str::<Option<bool>>(json)
        .ok()
        .map(|value| value.unwrap_or(true))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Command {
    Run,
    Finish,
    Cancel,
}

#[derive(Clone)]
pub(super) struct Control {
    pub(super) command: watch::Sender<Command>,
    capture: Arc<Mutex<Option<Capture>>>,
    retry: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    take: Arc<Take>,
}

impl Control {
    pub(super) fn new() -> Self {
        Self {
            command: watch::channel(Command::Run).0,
            capture: Arc::default(),
            retry: Arc::default(),
            take: Arc::default(),
        }
    }

    pub(super) fn cancel(&self) {
        self.command.send_replace(Command::Cancel);
    }

    pub(super) fn retry(&self) {
        if let Some(retry) = self.retry.lock().unwrap().take() {
            let _ = retry.send(());
        }
    }

    #[cfg(test)]
    pub(super) fn take(&self) -> &Arc<Take> {
        &self.take
    }

    pub(super) fn drain(&self) {
        let capture = {
            let mut slot = self.capture.lock().unwrap();
            self.command.send_replace(Command::Cancel);
            slot.take()
        };
        if let Some(capture) = capture {
            capture.drain(Duration::from_secs(1));
        }
        self.take.clear();
    }
}

async fn cancelled(commands: &mut watch::Receiver<Command>) {
    let _ = commands
        .wait_for(|command| *command == Command::Cancel)
        .await;
}

pub(super) type Availability = (Option<Channel>, Notice);

pub(super) struct Session {
    pub(super) control: Control,
    pub(super) updates: mpsc::UnboundedSender<Update>,
    pub(super) statuses: watch::Receiver<Availability>,
}

struct Recorded {
    samples: u64,
    wire_result: Option<Result<String, Notice>>,
    automatic_used: bool,
}

type Admission = Result<(Attempt, pb::DictationLimits), Notice>;

fn interrupted(notice: &Notice) -> bool {
    matches!(
        notice,
        Notice::Interrupted | Notice::Stalled | Notice::ResultTimeout | Notice::Updating
    )
}

impl Session {
    pub(super) async fn run(
        self,
        channel: Channel,
        id: String,
        engine: Arc<dyn Engine>,
        access_unknown: bool,
    ) {
        let outcome = self
            .record_and_deliver(channel, id, engine, access_unknown)
            .await;
        self.control.capture.lock().unwrap().take();
        self.control.retry.lock().unwrap().take();
        self.control.take.clear();
        let _ = self
            .updates
            .send(Update::Ended(outcome.err().unwrap_or(Notice::Idle)));
    }

    async fn record_and_deliver(
        &self,
        channel: Channel,
        id: String,
        engine: Arc<dyn Engine>,
        access_unknown: bool,
    ) -> Result<(), Notice> {
        let (mut attempt, limits) = Attempt::open(channel, id, &self.control).await?;
        let automatic = self.open_resend();
        tokio::pin!(automatic);
        let capture = self
            .record(
                &mut attempt,
                limits,
                engine,
                access_unknown,
                automatic.as_mut(),
            )
            .await;
        self.control.capture.lock().unwrap().take();
        let Recorded {
            samples,
            wire_result,
            automatic_used,
        } = match capture {
            Ok(recorded) => recorded,
            Err(notice) => {
                self.control.take.clear();
                attempt.cancel().await;
                return Err(notice);
            }
        };
        let _ = self.updates.send(Update::Transcribing);
        let mut result = match wire_result {
            Some(Err(error)) => {
                attempt.cancel().await;
                Err(error)
            }
            Some(Ok(text)) => Ok(text),
            None => self.transcribe(attempt, samples).await,
        };

        if !automatic_used && result.as_ref().is_err_and(interrupted) {
            let _ = self.updates.send(Update::WaitingAgent);
            result = self.finish_resend(automatic.await, samples).await;
        }
        let mut text = loop {
            match result {
                Ok(text) => break text,
                Err(Notice::Idle) => return Err(Notice::Idle),
                Err(notice) => self.wait_for_retry(notice).await?,
            }
            let _ = self.updates.send(Update::WaitingAgent);
            result = self.finish_resend(self.open_resend().await, samples).await;
        };
        loop {
            let (delivered, reply) = oneshot::channel();
            self.updates
                .send(Update::Result(text, delivered))
                .map_err(|_| Notice::Idle)?;
            let mut commands = self.control.command.subscribe();
            match tokio::select! {
                biased;
                () = cancelled(&mut commands) => return Err(Notice::Idle),
                result = reply => result.map_err(|_| Notice::Idle)?,
            } {
                None => return Ok(()),
                Some(undelivered) => text = undelivered,
            }
            self.wait_for_retry(Notice::TerminalWrite).await?;
        }
    }

    async fn record(
        &self,
        attempt: &mut Attempt,
        limits: pb::DictationLimits,
        engine: Arc<dyn Engine>,
        access_unknown: bool,
        mut automatic: std::pin::Pin<&mut impl Future<Output = Admission>>,
    ) -> Result<Recorded, Notice> {
        let mut commands = self.control.command.subscribe();
        let (validated, wait) = oneshot::channel();
        self.updates
            .send(Update::Accepted(validated))
            .map_err(|_| Notice::Idle)?;
        let deadline = Instant::now() + OPEN_TIMEOUT;
        tokio::select! {
            biased;
            () = cancelled(&mut commands) => return Err(Notice::Idle),
            result = time::timeout_at(deadline, wait) => {
                result.map_err(|_| Notice::MicTimeout)?.map_err(|_| Notice::Idle)?;
            }
        }
        let max_ms = limits.max_duration_ms.min(MAX_DURATION_MS);
        // Publish the thread under the quit barrier's lock.
        let (mut started, mut done) = {
            let mut slot = self.control.capture.lock().unwrap();
            if *commands.borrow() == Command::Cancel {
                return Err(Notice::Idle);
            }
            let (capture, started, done) = Capture::start(
                engine,
                self.control.take.clone(),
                self.updates.clone(),
                max_ms,
                access_unknown,
            )?;
            *slot = Some(capture);
            (started, done)
        };
        let open_deadline = time::sleep_until(deadline);
        tokio::pin!(open_deadline);
        let mut opening = true;
        let mut wire_result: Option<Result<String, Notice>> = None;
        let mut automatic_used = false;
        let mut statuses = self.statuses.clone();
        loop {
            tokio::select! {
                biased;
                changed = commands.changed() => {
                    changed.map_err(|_| Notice::Idle)?;
                    match *commands.borrow_and_update() {
                        Command::Cancel => return Err(Notice::Idle),
                        Command::Finish => {
                            if let Some(capture) = self.control.capture.lock().unwrap().as_ref() {
                                capture.finish();
                            }
                        }
                        Command::Run => (),
                    }
                }
                result = &mut started, if opening => {
                    opening = false;
                    if result.is_ok() {
                        attempt.start_audio();
                    }
                }
                result = &mut done => {
                    return Ok(Recorded {
                        samples: result.map_err(|_| Notice::MicUnavailable)??,
                        wire_result,
                        automatic_used,
                    });
                }
                () = agent_lost(&mut statuses), if wire_result.is_none() => {
                    wire_result = Some(Err(Notice::Interrupted));
                    attempt.stop_audio();
                }
                message = attempt.responses.message(), if wire_result.is_none() => {
                    wire_result = match read(message) {
                        Ok(Server::Result(result)) if attempt.sent.borrow().finished && result.capture_id == attempt.id => {
                            Some(Ok(result.text))
                        }
                        Ok(Server::Progress(_) | Server::Result(_)) => None,
                        Ok(Server::Failed(failed)) => Some(Err(failure(failed))),
                        Ok(Server::Accepted(_)) => Some(Err(Notice::InvalidAudio)),
                        Err(notice) => Some(Err(notice)),
                    };
                    if matches!(wire_result, Some(Err(_))) {
                        attempt.stop_audio();
                    }
                },
                admission = automatic.as_mut(),
                    if !opening && !automatic_used && wire_result.as_ref().is_some_and(|result| result.as_ref().is_err_and(interrupted)) =>
                {
                    automatic_used = true;
                    match admission {
                        Ok((replacement, limits)) if limits.max_duration_ms >= max_ms => {
                            *attempt = replacement;
                            attempt.start_audio();
                            wire_result = None;
                        }
                        Ok((mut replacement, _)) => {
                            replacement.stop_audio();
                            wire_result = Some(Err(Notice::UpdateAgent));
                        }
                        Err(notice) => wire_result = Some(Err(notice)),
                    }
                }
                () = &mut open_deadline, if opening => return Err(Notice::MicTimeout),
            }
        }
    }

    async fn transcribe(&self, mut attempt: Attempt, samples: u64) -> Result<String, Notice> {
        let mut commands = self.control.command.subscribe();
        let mut statuses = self.statuses.clone();
        let outcome = tokio::select! {
            biased;
            () = cancelled(&mut commands) => Err(Notice::Idle),
            result = attempt.result(samples, &self.updates) => result,
            () = agent_lost(&mut statuses) => Err(Notice::Interrupted),
        };
        if outcome.is_err() {
            if outcome == Err(Notice::Idle) {
                self.control.take.clear();
            }
            attempt.cancel().await;
        }
        outcome
    }

    async fn open_resend(&self) -> Admission {
        let mut commands = self.control.command.subscribe();
        let mut statuses = self.statuses.clone();
        loop {
            let channel = tokio::select! {
                biased;
                () = cancelled(&mut commands) => return Err(Notice::Idle),
                ready = statuses.wait_for(|(channel, notice)| channel.is_some() && *notice == Notice::Idle) => {
                    ready.map_err(|_| Notice::Interrupted)?.0.clone().unwrap()
                }
            };
            match Attempt::open(channel, uuid::Uuid::new_v4().to_string(), &self.control).await {
                Err(Notice::Busy | Notice::Updating) => {
                    // Ready can race another admission or the beginning of a
                    // drain. Nothing was resent yet; wait for a new status.
                    tokio::select! {
                        biased;
                        () = cancelled(&mut commands) => return Err(Notice::Idle),
                        changed = statuses.changed() => changed.map_err(|_| Notice::Interrupted)?,
                    }
                }
                result => return result,
            }
        }
    }

    async fn finish_resend(&self, admission: Admission, samples: u64) -> Result<String, Notice> {
        let (mut attempt, limits) = admission?;
        if u64::from(limits.max_duration_ms) * u64::from(SAMPLE_RATE) / 1000 < samples {
            attempt.cancel().await;
            return Err(Notice::UpdateAgent);
        }
        let _ = self.updates.send(Update::Transcribing);
        attempt.start_audio();
        self.transcribe(attempt, samples).await
    }

    async fn wait_for_retry(&self, notice: Notice) -> Result<(), Notice> {
        let (retry, clicked) = oneshot::channel();
        *self.control.retry.lock().unwrap() = Some(retry);
        self.updates
            .send(Update::Retry(notice))
            .map_err(|_| Notice::Idle)?;
        let mut commands = self.control.command.subscribe();
        tokio::select! {
            biased;
            () = cancelled(&mut commands) => Err(Notice::Idle),
            clicked = clicked => clicked.map_err(|_| Notice::Idle),
        }
    }
}

async fn agent_lost(statuses: &mut watch::Receiver<Availability>) {
    let _ = statuses
        .wait_for(|(_, notice)| matches!(notice, Notice::AgentStopped | Notice::Updating))
        .await;
}

struct Attempt {
    id: String,
    responses: Streaming<pb::DictationServerMessage>,
    start: Option<oneshot::Sender<()>>,
    stop: Option<oneshot::Sender<()>>,
    sent: watch::Receiver<WireProgress>,
}

impl Attempt {
    async fn open(
        channel: Channel,
        id: String,
        control: &Control,
    ) -> Result<(Self, pb::DictationLimits), Notice> {
        let (stop, cancel) = oneshot::channel();
        let (start, opening) = oneshot::channel();
        let (progress, sent) = watch::channel(WireProgress {
            at: Instant::now(),
            finished: false,
        });
        let body = wire(
            id.clone(),
            control.take.clone(),
            control.command.subscribe(),
            cancel,
            opening,
            progress,
        );
        let mut client = pb::dictation_client::DictationClient::new(channel);
        let deadline = Instant::now() + ACCEPT_TIMEOUT;
        let mut commands = control.command.subscribe();
        let responses = tokio::select! {
            biased;
            () = cancelled(&mut commands) => return Err(Notice::Idle),
            result = time::timeout_at(deadline, client.dictate(request(body))) => {
                result.map_err(|_| Notice::AgentTimeout)?
                    .map_err(|_| Notice::AgentTimeout)?.into_inner()
            }
        };
        let mut attempt = Self {
            id,
            responses,
            start: Some(start),
            stop: Some(stop),
            sent,
        };
        let limits = tokio::select! {
            biased;
            () = cancelled(&mut commands) => Err(Notice::Idle),
            result = time::timeout_at(deadline, attempt.responses.message()) => {
                result.map_err(|_| Notice::AgentTimeout).and_then(read).and_then(|first| {
                    match first {
                        Server::Accepted(accepted) if accepted.capture_id == attempt.id =>
                            accepted.limits.filter(valid_limits).ok_or(Notice::UpdateAgent),
                        Server::Failed(failed) => Err(failure(failed)),
                        _ => Err(Notice::InvalidAudio),
                    }
                })
            }
        };
        match limits {
            Ok(limits) => Ok((attempt, limits)),
            Err(notice) => {
                attempt.cancel().await;
                Err(notice)
            }
        }
    }

    fn start_audio(&mut self) {
        if let Some(start) = self.start.take() {
            let _ = start.send(());
        }
    }

    fn stop_audio(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }

    async fn cancel(&mut self) {
        self.stop_audio();
        let _ = time::timeout(CANCEL_GRACE, async {
            while matches!(self.responses.message().await, Ok(Some(_))) {}
        })
        .await;
    }

    async fn result(
        &mut self,
        samples: u64,
        updates: &mpsc::UnboundedSender<Update>,
    ) -> Result<String, Notice> {
        let budget = result_timeout(samples);
        let finished_recording = Instant::now();
        let expiry = |progress: WireProgress| {
            let since = if progress.finished {
                progress.at
            } else {
                progress.at.max(finished_recording)
            };
            since + budget
        };
        let mut progress = *self.sent.borrow_and_update();
        let deadline = time::sleep_until(expiry(progress));
        tokio::pin!(deadline);
        loop {
            let response = tokio::select! {
                biased;
                Ok(()) = self.sent.changed(), if !progress.finished => {
                    progress = *self.sent.borrow_and_update();
                    deadline.as_mut().reset(expiry(progress));
                    continue;
                }
                () = &mut deadline => return Err(Notice::ResultTimeout),
                response = self.responses.message() => read(response)?,
            };
            match response {
                Server::Progress(progress) if progress.phase() == DictationPhase::Transcribing => {
                    let _ = updates.send(Update::Progress(progress.percent.min(100)));
                }
                Server::Progress(_) => (),
                Server::Failed(failed) => return Err(failure(failed)),
                Server::Result(result)
                    if self.sent.borrow().finished && result.capture_id == self.id =>
                {
                    return Ok(result.text);
                }
                Server::Result(_) => (),
                Server::Accepted(_) => return Err(Notice::InvalidAudio),
            }
        }
    }
}

fn valid_limits(limits: &pb::DictationLimits) -> bool {
    limits.sample_rate == SAMPLE_RATE
        && limits.channels == 1
        && limits.encoding() == DictationEncoding::F32Le
        && limits.max_frame_bytes >= (FRAME_SAMPLES * size_of::<f32>()) as u32
        && limits.max_duration_ms >= 250
}

#[derive(Clone, Copy)]
struct WireProgress {
    at: Instant,
    finished: bool,
}

struct Wire {
    take: Arc<Take>,
    commands: watch::Receiver<Command>,
    opening: Option<oneshot::Receiver<()>>,
    cancel: oneshot::Receiver<()>,
    sent: watch::Sender<WireProgress>,
    seq: u64,
    samples: u64,
    finished: bool,
}

fn wire(
    id: String,
    take: Arc<Take>,
    commands: watch::Receiver<Command>,
    cancel: oneshot::Receiver<()>,
    opening: oneshot::Receiver<()>,
    sent: watch::Sender<WireProgress>,
) -> impl futures_util::Stream<Item = pb::DictationClientMessage> {
    let start = Client::Start(pb::DictationStart {
        capture_id: id,
        encoding: DictationEncoding::F32Le.into(),
        sample_rate: SAMPLE_RATE,
        channels: 1,
        language: "en".into(),
    });
    let wire = Wire {
        take,
        commands,
        opening: Some(opening),
        cancel,
        sent,
        seq: 0,
        samples: 0,
        finished: false,
    };
    stream::once(async { start })
        .chain(stream::unfold(Some(wire), |wire| async {
            let mut wire = wire?;
            let event = tokio::select! {
                biased;
                () = async {
                    tokio::select! {
                        _ = &mut wire.cancel => (),
                        () = cancelled(&mut wire.commands) => (),
                    }
                } => return Some((Client::Cancel(pb::DictationCancel {}), None)),
                event = async {
                    if let Some(opening) = wire.opening.take() {
                        if opening.await.is_err() {
                            return std::future::pending().await;
                        }
                        return Client::Started(pb::DictationStarted {});
                    }
                    if wire.finished {
                        return std::future::pending().await;
                    }
                    if let Some(frame) = wire.take.frame(wire.seq).await {
                        wire.seq += 1;
                        wire.samples += (frame.data.len() / size_of::<f32>()) as u64;
                        wire.sent.send_replace(WireProgress { at: Instant::now(), finished: false });
                        return Client::Audio(frame);
                    }
                    wire.finished = true;
                    wire.sent.send_replace(WireProgress { at: Instant::now(), finished: true });
                    Client::Finish(pb::DictationFinish { samples: wire.samples })
                } => event,
            };
            Some((event, Some(wire)))
        }))
        .map(|event| pb::DictationClientMessage { event: Some(event) })
}

fn read(
    response: Result<Option<pb::DictationServerMessage>, tonic::Status>,
) -> Result<Server, Notice> {
    response
        .ok()
        .flatten()
        .and_then(|message| message.event)
        .ok_or(Notice::Interrupted)
}

fn failure(failure: pb::DictationFailed) -> Notice {
    // Only typed status crosses into diagnostics. Do not log server-provided
    // strings on the capture path.
    let code = failure.code();
    eprintln!("[STT] Agent dictation failed: {}", code.as_str_name());
    match code {
        Failure::Disabled => Notice::Off,
        Failure::ModelMissing => Notice::ModelMissing,
        Failure::ModelIncompatible => Notice::ModelIncompatible,
        Failure::Preparing => Notice::Preparing,
        Failure::AlreadyActive => Notice::Busy,
        Failure::MicTimeout => Notice::MicTimeout,
        Failure::Stalled => Notice::Stalled,
        Failure::InvalidAudio => Notice::InvalidAudio,
        Failure::TooLong => Notice::TooLong,
        Failure::Update => Notice::Updating,
        Failure::InferenceFailed | Failure::Unspecified => Notice::Recognition,
    }
}

use futures_util::StreamExt as _;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_deadline_uses_the_recorded_duration() {
        assert_eq!(
            result_timeout(5 * u64::from(SAMPLE_RATE)),
            Duration::from_millis(22_500)
        );
        assert_eq!(
            result_timeout(u64::from(MAX_DURATION_MS / 1000) * u64::from(SAMPLE_RATE)),
            Duration::from_secs(320)
        );
    }
}
