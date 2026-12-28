//! The device stream stays on the thread that creates it.
use std::{
    any::Any,
    num::NonZeroU32,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, Thread},
    time::Duration,
};

use gitterm_core::{
    dictation::{IncrementalResampler, InputDevice, RunningAudioStats, SAMPLE_RATE},
    remote::protocol::v6::DictationAudio,
};
use tokio::sync::{Notify, mpsc, oneshot};

use super::{Notice, Update};

pub(super) trait Engine: Send + Sync {
    fn select(&self) -> Result<Box<dyn Microphone>, String>;
}

pub(super) trait Microphone {
    fn name(&self) -> &str;
    fn rate(&self) -> NonZeroU32;
    fn start(self: Box<Self>, sink: DeviceSink) -> Result<Box<dyn Any>, String>;
}

pub(super) struct SystemEngine;
impl Engine for SystemEngine {
    fn select(&self) -> Result<Box<dyn Microphone>, String> {
        Ok(Box::new(InputDevice::select()?))
    }
}

impl Microphone for InputDevice {
    fn name(&self) -> &str {
        &self.name
    }

    fn rate(&self) -> NonZeroU32 {
        self.sample_rate
    }

    fn start(self: Box<Self>, sink: DeviceSink) -> Result<Box<dyn Any>, String> {
        let errors = sink.clone();
        Ok(Box::new((*self).start(
            move |samples| sink.samples(samples),
            move || errors.failed(),
        )?))
    }
}

#[derive(Clone)]
pub(super) struct DeviceSink {
    thread: Thread,
    chunks: mpsc::Sender<Vec<f32>>,
    queued: Arc<AtomicUsize>,
    limit: usize,
    failed: Arc<AtomicBool>,
}

impl DeviceSink {
    pub(super) fn samples(&self, samples: Vec<f32>) {
        let count = samples.len();
        if count == 0 || self.failed.load(Ordering::Relaxed) {
            return;
        }
        let accepted = self
            .queued
            .try_update(Ordering::AcqRel, Ordering::Relaxed, |queued| {
                (count <= self.limit - queued).then_some(queued + count)
            });
        if accepted.is_err() {
            self.failed();
        } else if self.chunks.try_send(samples).is_err() {
            self.queued.fetch_sub(count, Ordering::Release);
            self.failed();
        } else {
            self.thread.unpark();
        }
    }

    pub(super) fn failed(&self) {
        self.failed.store(true, Ordering::Release);
        self.thread.unpark();
    }
}

pub(super) const FRAME_SAMPLES: usize = SAMPLE_RATE as usize / 10;

#[derive(Default)]
pub(super) struct Take {
    audio: Mutex<Audio>,
    changed: Notify,
}

#[derive(Default)]
struct Audio {
    samples: Vec<f32>,
    finished: bool,
    discarded: bool,
}

impl Take {
    pub(super) fn clear(&self) {
        *self.audio.lock().unwrap() = Audio {
            finished: true,
            discarded: true,
            ..Audio::default()
        };
        self.changed.notify_waiters();
    }

    fn append(&self, samples: impl FnOnce(&mut dyn FnMut(f32)), limit: usize) {
        let mut audio = self.audio.lock().unwrap();
        if audio.discarded {
            return;
        }
        let data = &mut audio.samples;
        samples(&mut |sample| {
            if data.len() == data.capacity() {
                let capacity = (data.capacity() * 2).max(FRAME_SAMPLES).min(limit);
                data.reserve_exact(capacity - data.len());
            }
            if data.len() < limit {
                data.push(sample);
            }
        });
        drop(audio);
        self.changed.notify_waiters();
    }

    fn finish(&self) -> u64 {
        let mut audio = self.audio.lock().unwrap();
        audio.finished = true;
        let samples = audio.samples.len() as u64;
        drop(audio);
        self.changed.notify_waiters();
        samples
    }

    pub(super) async fn frame(&self, seq: u64) -> Option<DictationAudio> {
        let offset = seq as usize * FRAME_SAMPLES;
        loop {
            // Register before inspecting the buffer. An abandoned stream
            // can still be unwinding while its replacement reads the take.
            let changed = self.changed.notified();
            {
                let audio = self.audio.lock().unwrap();
                if audio.discarded {
                    break;
                }
                let end = (offset + FRAME_SAMPLES).min(audio.samples.len());
                if end <= offset && audio.finished {
                    return None;
                }
                if end == offset + FRAME_SAMPLES || audio.finished {
                    let data = audio.samples[offset..end]
                        .iter()
                        .flat_map(|sample| sample.to_le_bytes())
                        .collect();
                    return Some(DictationAudio { seq, data });
                }
            }
            changed.await;
        }
        // Clearing the take is cancellation, never an empty Finish.
        std::future::pending().await
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.audio.lock().unwrap().samples.len()
    }
}

#[derive(Default)]
struct Control {
    finish: AtomicBool,
    cancel: AtomicBool,
    ended: Mutex<bool>,
    wake_quit: Condvar,
}

pub(super) type RecordingDone = oneshot::Receiver<Result<u64, Notice>>;

pub(super) struct Capture {
    control: Arc<Control>,
    thread: Thread,
}

impl Capture {
    pub(super) fn start(
        engine: Arc<dyn Engine>,
        take: Arc<Take>,
        updates: mpsc::UnboundedSender<Update>,
        millis: u32,
        access_unknown: bool,
    ) -> Result<(Self, oneshot::Receiver<()>, RecordingDone), Notice> {
        let control = Arc::<Control>::default();
        let worker = control.clone();
        let (send, done) = oneshot::channel();
        let (started, first_sample) = oneshot::channel();
        let thread = thread::Builder::new()
            .name("gpui-dictation-capture".into())
            .spawn(move || {
                let result = record(
                    engine.as_ref(),
                    &worker,
                    &take,
                    updates,
                    millis,
                    access_unknown,
                    started,
                );
                *worker.ended.lock().unwrap() = true;
                worker.wake_quit.notify_all();
                let _ = send.send(result);
            })
            .map_err(|error| {
                eprintln!("[STT] Start capture thread: {error}");
                Notice::MicUnavailable
            })?
            .thread()
            .clone();
        Ok((Self { thread, control }, first_sample, done))
    }

    pub(super) fn finish(&self) {
        self.control.finish.store(true, Ordering::Release);
        self.thread.unpark();
    }

    pub(super) fn cancel(&self) {
        self.control.cancel.store(true, Ordering::Release);
        self.thread.unpark();
    }

    pub(super) fn drain(&self, timeout: Duration) {
        self.cancel();
        let ended = self.control.ended.lock().unwrap();
        let _ = self
            .control
            .wake_quit
            .wait_timeout_while(ended, timeout, |ended| !*ended)
            .unwrap();
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn record(
    engine: &dyn Engine,
    control: &Control,
    take: &Take,
    updates: mpsc::UnboundedSender<Update>,
    max_ms: u32,
    access_unknown: bool,
    started: oneshot::Sender<()>,
) -> Result<u64, Notice> {
    let device = engine.select().map_err(mic_error)?;
    let name = device.name().to_owned();
    let rate = device.rate();
    let thread = thread::current();
    let limit = 2 * rate.get() as usize;
    // The sample budget bounds memory even when callbacks differ in size.
    let (chunks, mut device_chunks) = mpsc::channel(limit);
    let queued = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let sink = DeviceSink {
        thread,
        chunks,
        queued: queued.clone(),
        limit,
        failed: failed.clone(),
    };
    let _ = updates.send(Update::Device(name.clone()));
    if control.cancel.load(Ordering::Acquire) {
        return Err(Notice::Idle);
    }
    let mut stream = Some(device.start(sink).map_err(mic_error)?);
    let mut started = Some(started);
    let mut quiet = false;
    let mut stats = RunningAudioStats::default();
    let mut resample = IncrementalResampler::new(rate);
    let max_samples = (u64::from(SAMPLE_RATE) * u64::from(max_ms) / 1000) as usize;
    let limit = (u64::from(rate.get()) * u64::from(max_ms) / 1000) as usize;
    loop {
        if control.cancel.load(Ordering::Acquire) {
            return Err(Notice::Idle);
        }
        if failed.load(Ordering::Acquire) || control.finish.load(Ordering::Acquire) {
            drop(stream.take());
        }
        let chunk = match device_chunks.try_recv() {
            Ok(chunk) => chunk,
            Err(_) if stream.is_none() => break,
            Err(mpsc::error::TryRecvError::Empty) => {
                thread::park();
                continue;
            }
            Err(mpsc::error::TryRecvError::Disconnected) => break,
        };
        queued.fetch_sub(chunk.len(), Ordering::Release);
        let chunk = &chunk[..chunk.len().min(limit - stats.sample_count())];
        if let Some(started) = started.take() {
            let _ = updates.send(Update::Started);
            let _ = started.send(());
        }
        stats.push(chunk);
        let zero = stats.rms_and_peak().1 == 0.0;
        let show_quiet = zero && stats.sample_count() > rate.get() as usize;
        if show_quiet != quiet {
            quiet = show_quiet;
            let _ = updates.send(Update::Quiet(
                quiet.then(|| Notice::NoSignal(name.clone(), access_unknown)),
            ));
        }
        take.append(|emit| resample.push(chunk, emit), max_samples);
        if stats.sample_count() == limit {
            break;
        }
    }
    drop(stream);
    eprintln!(
        "{}",
        gitterm_core::dictation::running_recording_diagnostics(&stats, rate.get())
    );
    if !stats.should_transcribe(rate.get()) {
        return Err(if stats.sample_count() == 0 {
            Notice::NothingHeard
        } else if stats.sample_count() < (rate.get() as f32 * 0.25) as usize {
            Notice::TooShort
        } else if stats.rms_and_peak().1 == 0.0 {
            Notice::NoSignal(name, access_unknown)
        } else {
            Notice::NothingHeard
        });
    }
    take.append(|emit| resample.finish(emit), max_samples);
    Ok(take.finish())
}

fn mic_error(error: String) -> Notice {
    eprintln!("[STT] Failed to start recording: {error}");
    Notice::MicUnavailable
}
