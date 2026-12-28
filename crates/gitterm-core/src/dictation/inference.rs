use std::{ffi::c_void, path::Path};

use super::{resample, SPEECH_MODEL};

fn v6_thread_count() -> i32 {
    std::thread::available_parallelism().map_or(1, |n| n.get().min(4) as i32)
}

/// Disable native diagnostic output in a host that handles private audio.
pub fn disable_native_logging() {
    whisper_rs::install_logging_hooks();
}

pub struct InferenceHooks<'a> {
    pub progress: &'a (dyn Fn(i32) + Sync),
    pub abort: &'a (dyn Fn() -> bool + Sync),
}

unsafe extern "C" fn progress_callback(
    _: *mut whisper_rs::WhisperSysContext,
    _: *mut whisper_rs::WhisperSysState,
    percent: i32,
    data: *mut c_void,
) {
    // The borrowed hooks outlive the full Whisper computation.
    let hooks = unsafe { &*data.cast::<InferenceHooks<'_>>() };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (hooks.progress)(percent)));
}

unsafe extern "C" fn abort_callback(data: *mut c_void) -> bool {
    let hooks = unsafe { &*data.cast::<InferenceHooks<'_>>() };
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (hooks.abort)())).unwrap_or(true)
}

/// A loaded Whisper model. The host controls its lifetime, as Iced did before extraction.
pub struct Transcriber {
    context: whisper_rs::WhisperContext,
}

impl Transcriber {
    pub fn load(model_path: &Path) -> Result<Self, String> {
        if !model_path.exists() {
            let model_dir = model_path.parent().unwrap_or(model_path).display();
            return Err(format!(
                "Model not found. Download it with:\n  \
                 mkdir -p \"{model_dir}\" && \\\n  \
                 curl -L -o \"{}\" \\\n  \
                 {}\n  Expected {} bytes, SHA-256 {}",
                model_path.display(),
                SPEECH_MODEL.url,
                SPEECH_MODEL.bytes,
                SPEECH_MODEL.sha256
            ));
        }
        let path = model_path.to_str().ok_or_else(|| {
            format!(
                "Failed to load model: path is not valid UTF-8: {}",
                model_path.display()
            )
        })?;
        let context = whisper_rs::WhisperContext::new_with_params(
            path,
            whisper_rs::WhisperContextParameters::default(),
        )
        .map_err(|e| format!("Failed to load model: {}", e))?;
        Ok(Self { context })
    }

    pub fn transcribe(
        &self,
        mono_samples: Vec<f32>,
        input_sample_rate: u32,
    ) -> Result<String, String> {
        let resampled = resample(mono_samples, input_sample_rate);
        self.transcribe_16khz(&resampled, None)
    }

    pub fn transcribe_16khz(
        &self,
        samples: &[f32],
        hooks: Option<InferenceHooks<'_>>,
    ) -> Result<String, String> {
        let mut state = self
            .context
            .create_state()
            .map_err(|e| format!("Failed to create whisper state: {}", e))?;

        let mut params =
            whisper_rs::FullParams::new(whisper_rs::SamplingStrategy::Greedy { best_of: 1 });
        params.set_n_threads(v6_thread_count());
        params.set_language(Some("en"));
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        params.set_suppress_blank(true);
        params.set_no_speech_thold(0.6);

        if let Some(hooks) = &hooks {
            // whisper-rs 0.15's closure setters leak their allocation. Borrow
            // for this synchronous call instead. The callbacks share immutable
            // hooks and catch panics before returning across FFI.
            let data = std::ptr::from_ref(hooks).cast_mut().cast();
            unsafe {
                params.set_progress_callback(Some(progress_callback));
                params.set_progress_callback_user_data(data);
                params.set_abort_callback(Some(abort_callback));
                params.set_abort_callback_user_data(data);
            }
        }

        state
            .full(params, samples)
            .map_err(|e| format!("Whisper transcription failed: {}", e))?;

        let num_segments = state.full_n_segments();
        let mut result = String::new();
        for i in 0..num_segments {
            if let Some(segment) = state.get_segment(i) {
                if let Ok(segment_text) = segment.to_str_lossy() {
                    result.push_str(&segment_text);
                }
            }
        }

        Ok(result.trim().to_string())
    }
}

/// Transcribe with a model loaded for this call; hosts may retain a `Transcriber` instead.
pub fn transcribe(
    samples: Vec<f32>,
    sample_rate: u32,
    model_path: &Path,
) -> Result<String, String> {
    Transcriber::load(model_path)?.transcribe(samples, sample_rate)
}
