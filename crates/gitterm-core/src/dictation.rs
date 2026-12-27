//! Shared speech-to-text primitives. Capture opens a microphone only on explicit start.

#[cfg(feature = "stt-capture")]
mod capture;
#[cfg(feature = "stt-capture")]
pub use capture::*;
#[cfg(feature = "stt-capture")]
mod framing;
#[cfg(feature = "stt-capture")]
pub use framing::*;

#[cfg(feature = "stt-inference")]
mod inference;
#[cfg(feature = "stt-inference")]
pub use inference::*;

#[cfg(feature = "stt-inference")]
pub const SPEECH_MODEL: SpeechModel = SpeechModel {
    url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-base.en.bin",
    bytes: 147_964_211,
    sha256: "a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002",
};

#[cfg(feature = "stt-inference")]
pub struct SpeechModel {
    pub url: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
}

pub const SAMPLE_RATE: u32 = 16_000;
pub const MAX_DURATION_MS: u32 = 600_000;
pub const DURATION_LIMIT_MESSAGE: &str = "Dictation is limited to ten minutes";

/// Iced's `SttTranscriptReady` terminal delivery: raw UTF-8, with no paste
/// envelope, newline conversion, or submit appended.
pub fn terminal_transcript_bytes(text: &str) -> &[u8] {
    text.as_bytes()
}

#[cfg(any(feature = "stt-inference", test))]
fn resample(mono_samples: Vec<f32>, input_sample_rate: u32) -> Vec<f32> {
    let input_rate = input_sample_rate as usize;
    let output_rate = SAMPLE_RATE as usize;

    // Resample to 16kHz for Whisper using linear interpolation
    if input_rate != output_rate {
        let ratio = input_rate as f64 / output_rate as f64;
        let output_len = (mono_samples.len() as f64 / ratio) as usize;
        let mut output = Vec::with_capacity(output_len);
        for i in 0..output_len {
            let src_idx = i as f64 * ratio;
            let idx0 = src_idx as usize;
            let frac = src_idx - idx0 as f64;
            let s0 = mono_samples.get(idx0).copied().unwrap_or(0.0);
            let s1 = mono_samples.get(idx0 + 1).copied().unwrap_or(s0);
            output.push(s0 + (s1 - s0) * frac as f32);
        }
        output
    } else {
        mono_samples
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn terminal_transcript_bytes_match_iced_write() {
        let text = "  spoken café\r\nnext\n\x1b[201~  ";
        assert_eq!(terminal_transcript_bytes(text), text.as_bytes());
        assert!(terminal_transcript_bytes("").is_empty());
    }
    #[test]
    fn resampling() {
        assert_eq!(resample(vec![0.0, 1.0], 8000), [0.0, 0.5, 1.0, 1.0]);
        assert_eq!(
            resample(vec![0.0, 1.0, 2.0, 3.0, 4.0, 5.0], 48000),
            [0.0, 3.0]
        );
        assert_eq!(resample(vec![0.0, 1.0], 16000), [0.0, 1.0]);
    }
    #[cfg(feature = "stt-capture")]
    #[test]
    fn filter() {
        assert!(!should_transcribe(&[], 16000));
        assert!(!should_transcribe(&vec![1.0; 3999], 16000));
        assert!(should_transcribe(&vec![1.0; 4000], 16000));
        assert!(!should_transcribe(&vec![0.000999; 4000], 16000));
        assert!(should_transcribe(&vec![0.001; 4000], 16000));
        let mut samples = vec![0.0; 4000];
        samples[0] = 0.01;
        assert!(should_transcribe(&samples, 16000));
        samples[0] = 0.009999;
        assert!(!should_transcribe(&samples, 16000));
    }

    #[cfg(feature = "stt-capture")]
    #[test]
    fn empty_audio_and_resampling_rounding() {
        assert_eq!(audio_stats(&[]), (0.0, 0.0));
        let (rms, peak) = audio_stats(&[0.0, 0.5, -0.5]);
        assert!((rms - (0.5f32 / 3.0).sqrt()).abs() < 0.000001);
        assert_eq!(peak, 0.5);
        assert!(resample(vec![], 48000).is_empty());
        assert!(resample(vec![1.0, 2.0], 48000).is_empty());
        assert_eq!(resample(vec![0.0, 1.0, 2.0], 24000), [0.0, 1.5]);
    }

    #[cfg(feature = "stt-capture")]
    #[test]
    fn recording_diagnostics_match_iced_without_a_microphone() {
        assert_eq!(
            recording_diagnostics(&[], 16000),
            "[STT] Recording stopped with no audio samples"
        );
        assert_eq!(recording_diagnostics(&vec![0.5; 4000], 16000),
            "[STT] Recording stopped: samples=4000 sample_rate=16000 duration=0.25s rms=0.500000 peak=0.500000");
        assert_eq!(recording_diagnostics(&vec![0.5; 1600], 16000),
            "[STT] Recording stopped: samples=1600 sample_rate=16000 duration=0.10s rms=0.500000 peak=0.500000\n[STT] Ignoring recording shorter than 0.25s");
        assert_eq!(recording_diagnostics(&vec![0.0; 4000], 16000),
            "[STT] Recording stopped: samples=4000 sample_rate=16000 duration=0.25s rms=0.000000 peak=0.000000\n[STT] Ignoring near-silent recording (rms=0.000000, peak=0.000000); check macOS microphone permission/input device");
    }

    #[cfg(feature = "stt-inference")]
    #[test]
    fn missing_model_error_matches_iced() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("missing.bin");
        let error = transcribe(vec![0.0; 16000], 16000, &model).unwrap_err();
        assert_eq!(error, format!(
            "Model not found. Download it with:\n  mkdir -p \"{}\" && \\\n  curl -L -o \"{}\" \\\n  {}\n  Expected {} bytes, SHA-256 {}",
            dir.path().display(), model.display(), SPEECH_MODEL.url, SPEECH_MODEL.bytes, SPEECH_MODEL.sha256
        ));
    }

    #[cfg(feature = "stt-inference")]
    #[test]
    fn invalid_model_returns_error_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("invalid.bin");
        std::fs::write(&model, b"not a whisper model").unwrap();
        let error = transcribe(vec![0.0; 16000], 16000, &model).unwrap_err();
        assert!(error.starts_with("Failed to load model: "), "{error}");
    }
}
