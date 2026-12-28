use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::num::NonZeroU32;

pub const MIN_RECORDING_SECONDS: f32 = 0.25;
pub const MIN_RMS: f32 = 0.001;
pub const MIN_PEAK: f32 = 0.01;

#[derive(Default)]
pub struct RunningAudioStats {
    samples: usize,
    sum_squares: f64,
    peak: f32,
}

impl RunningAudioStats {
    pub fn push(&mut self, chunk: &[f32]) {
        self.samples += chunk.len();
        for &sample in chunk {
            self.peak = self.peak.max(sample.abs());
            let sample = f64::from(sample);
            self.sum_squares += sample * sample;
        }
    }

    pub fn sample_count(&self) -> usize {
        self.samples
    }

    pub fn rms_and_peak(&self) -> (f32, f32) {
        if self.samples == 0 {
            return (0.0, 0.0);
        }
        (
            (self.sum_squares / self.samples as f64).sqrt() as f32,
            self.peak,
        )
    }

    pub fn should_transcribe(&self, sample_rate: u32) -> bool {
        let duration_secs = self.samples as f32 / sample_rate as f32;
        let (rms, peak) = self.rms_and_peak();
        !(duration_secs < MIN_RECORDING_SECONDS || (rms < MIN_RMS && peak < MIN_PEAK))
    }
}

pub fn audio_stats(samples: &[f32]) -> (f32, f32) {
    let mut stats = RunningAudioStats::default();
    stats.push(samples);
    stats.rms_and_peak()
}

fn downmix_f32(data: &[f32], channels: usize, buf: &mut Vec<f32>) {
    // Convert to mono by averaging channels
    if channels == 1 {
        buf.extend_from_slice(data);
    } else {
        for chunk in data.chunks(channels) {
            let sum: f32 = chunk.iter().sum();
            buf.push(sum / channels as f32);
        }
    }
}

fn downmix_i16(data: &[i16], channels: usize, buf: &mut Vec<f32>) {
    if channels == 1 {
        buf.extend(data.iter().map(|&s| s as f32 / 32768.0));
    } else {
        for chunk in data.chunks(channels) {
            let sum: f32 = chunk.iter().map(|&s| s as f32 / 32768.0).sum();
            buf.push(sum / channels as f32);
        }
    }
}

/// Whether the recording passes Iced's duration and near-silence thresholds.
pub fn should_transcribe(samples: &[f32], sample_rate: u32) -> bool {
    let mut stats = RunningAudioStats::default();
    stats.push(samples);
    stats.should_transcribe(sample_rate)
}

/// Iced's stop diagnostics, including the microphone-permission hint for silence.
/// Formatting stays shared and can be checked without opening an input device.
pub fn recording_diagnostics(samples: &[f32], sample_rate: u32) -> String {
    let mut stats = RunningAudioStats::default();
    stats.push(samples);
    running_recording_diagnostics(&stats, sample_rate)
}

pub fn running_recording_diagnostics(stats: &RunningAudioStats, sample_rate: u32) -> String {
    if stats.samples == 0 {
        return "[STT] Recording stopped with no audio samples".into();
    }
    let duration_secs = stats.samples as f32 / sample_rate as f32;
    let (rms, peak) = stats.rms_and_peak();
    let mut message = format!(
        "[STT] Recording stopped: samples={} sample_rate={} duration={:.2}s rms={:.6} peak={:.6}",
        stats.samples, sample_rate, duration_secs, rms, peak,
    );
    if !stats.should_transcribe(sample_rate) {
        if duration_secs < MIN_RECORDING_SECONDS {
            message.push_str(&format!(
                "\n[STT] Ignoring recording shorter than {:.2}s",
                MIN_RECORDING_SECONDS,
            ));
        } else {
            message.push_str(&format!(
                "\n[STT] Ignoring near-silent recording (rms={rms:.6}, peak={peak:.6}); check macOS microphone permission/input device",
            ));
        }
    }
    message
}

/// A running microphone stream. Drop it on the thread that started it.
pub struct Recorder {
    _stream: cpal::Stream,
}

pub struct InputDevice {
    device: cpal::Device,
    config: cpal::SupportedStreamConfig,
    pub name: String,
    pub sample_rate: NonZeroU32,
}

impl InputDevice {
    pub fn select() -> Result<Self, String> {
        let (device, config) = Self::default_input()?;
        let name = device.name().unwrap_or_else(|_| "microphone".into());
        let sample_rate = NonZeroU32::new(config.sample_rate().0)
            .ok_or("The microphone reported a zero sample rate")?;
        Ok(Self {
            device,
            config,
            name,
            sample_rate,
        })
    }

    pub fn start(
        self,
        mut samples: impl FnMut(Vec<f32>) + Send + 'static,
        error: impl Fn() + Send + 'static,
    ) -> Result<Recorder, String> {
        let channels = self.config.channels() as usize;
        if channels == 0 {
            return Err("The microphone reported zero input channels".into());
        }
        let stream = match self.config.sample_format() {
            cpal::SampleFormat::F32 => self.device.build_input_stream(
                &self.config.into(),
                move |data: &[f32], _: &cpal::InputCallbackInfo| {
                    let mut mono = Vec::with_capacity(data.len().div_ceil(channels));
                    downmix_f32(data, channels, &mut mono);
                    samples(mono);
                },
                move |_| error(),
                None,
            ),
            cpal::SampleFormat::I16 => self.device.build_input_stream(
                &self.config.into(),
                move |data: &[i16], _: &cpal::InputCallbackInfo| {
                    let mut mono = Vec::with_capacity(data.len().div_ceil(channels));
                    downmix_i16(data, channels, &mut mono);
                    samples(mono);
                },
                move |_| error(),
                None,
            ),
            format => return Err(format!("Unsupported sample format: {format:?}")),
        }
        .map_err(|error| format!("Failed to build input stream: {error}"))?;
        stream
            .play()
            .map_err(|error| format!("Failed to start input stream: {error}"))?;
        Ok(Recorder { _stream: stream })
    }

    fn default_input() -> Result<(cpal::Device, cpal::SupportedStreamConfig), String> {
        let host = cpal::default_host();
        let default = host.default_input_device();
        let default_config = default.as_ref().map(|device| device.default_input_config());
        let (device, config) = match (default, default_config) {
            (Some(device), Some(Ok(config))) => (device, config),
            (_, default_err) => {
                // macOS can leave the default input pointing at a device that
                // has gone (a headset or iPhone mic that disconnected; seen
                // 2026-10-23). Record from the first input that answers instead.
                let reason = match default_err {
                    Some(Err(e)) => format!("the default input device failed ({e})"),
                    _ => "there is no default input device".to_string(),
                };
                let fallback = host
                    .input_devices()
                    .map_err(|e| format!("Failed to list input devices after {reason}: {e}"))?
                    .find_map(|device| {
                        let config = device.default_input_config().ok()?;
                        Some((device, config))
                    })
                    .ok_or_else(|| format!("No working input device: {reason}"))?;
                eprintln!(
                    "[STT] {reason}; recording from {} instead",
                    fallback
                        .0
                        .name()
                        .unwrap_or_else(|_| "<unknown input device>".to_string())
                );
                fallback
            }
        };

        Ok((device, config))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn running_stats_match_should_transcribe() {
        for (len, rms, first, expected) in [
            (0, 0.0, 0.0, false),
            (3999, 1.0, 1.0, false),
            (4000, 1.0, 1.0, true),
            (4000, 0.000999, 0.000999, false),
            (4000, 0.001, 0.001, true),
            (4000, 0.0, 0.01, true),
            (4000, 0.0, 0.009999, false),
        ] {
            let mut samples = vec![rms; len];
            if let Some(sample) = samples.first_mut() {
                *sample = first;
            }
            let mut stats = RunningAudioStats::default();
            for chunk in samples.chunks(73) {
                stats.push(chunk);
            }
            assert_eq!(stats.rms_and_peak(), audio_stats(&samples));
            assert_eq!(stats.should_transcribe(16_000), expected);
            assert_eq!(
                stats.should_transcribe(16_000),
                should_transcribe(&samples, 16_000)
            );
        }
    }

    #[test]
    fn downmix() {
        let mut out = Vec::new();
        downmix_f32(&[1.0, -1.0, 0.5, 0.25], 2, &mut out);
        assert_eq!(out, [0.0, 0.375]);
        out.clear();
        downmix_i16(&[32767, -32768, 16384, 0], 2, &mut out);
        assert_eq!(out, [-1.0 / 65536.0, 0.25]);
    }
    #[test]
    fn mono_and_partial_frames_preserve_capture_arithmetic() {
        let mut out = Vec::new();
        downmix_f32(&[0.5, -0.25], 1, &mut out);
        assert_eq!(out, [0.5, -0.25]);
        out.clear();
        downmix_i16(&[i16::MIN, 0, i16::MAX], 1, &mut out);
        assert_eq!(out, [-1.0, 0.0, 32767.0 / 32768.0]);
        out.clear();
        downmix_f32(&[1.0], 2, &mut out);
        downmix_i16(&[16384], 2, &mut out);
        assert_eq!(out, [0.5, 0.25]);
    }
}
