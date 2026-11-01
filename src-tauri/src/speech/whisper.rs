//! whisper.cpp backend via whisper-rs (Metal-accelerated on Apple Silicon).

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

use super::{AudioClip, Segment, SpeechEngine, SpeechError, TranscribeOptions, Transcript};

/// Retains model weights while isolating each request's native decoding state.
pub struct WhisperEngine {
    /// whisper-rs-sys 0.15.0's beam candidate sampler consumes decoder RNG even
    /// at temperature zero. `whisper_full_with_state` resets decoders 1..N but
    /// only state construction seeds decoder 0. Reusing that state therefore
    /// makes one recording depend on earlier inference and aborted previews.
    /// Keep the expensive model context resident; create a fresh native state
    /// for each request because the public API exposes no complete RNG reset.
    context: WhisperContext,
    /// Serialize state allocation and GPU inference; previews can cancel while waiting.
    inference: Mutex<()>,
}

impl WhisperEngine {
    /// Loads a ggml/gguf whisper model from disk. Expensive; hold onto the
    /// engine and reuse it.
    pub fn load(model_path: &Path) -> Result<Self, SpeechError> {
        let path = model_path
            .to_str()
            .ok_or_else(|| SpeechError::ModelLoad("model path is not valid UTF-8".into()))?;
        let context = WhisperContext::new_with_params(path, WhisperContextParameters::default())
            .map_err(|e| SpeechError::ModelLoad(e.to_string()))?;
        Ok(Self {
            context,
            inference: Mutex::new(()),
        })
    }
}

impl SpeechEngine for WhisperEngine {
    fn transcribe(
        &self,
        audio: &AudioClip,
        options: &TranscribeOptions,
    ) -> Result<Transcript, SpeechError> {
        self.transcribe_inner(audio, options, None)
    }
}

struct PreviewAbort {
    cancel: Arc<AtomicBool>,
    deadline: Option<Instant>,
}
unsafe extern "C" fn abort_preview(data: *mut std::ffi::c_void) -> bool {
    // The owner remains on the stack until whisper_full has joined its workers.
    let control = unsafe { &*(data as *const PreviewAbort) };
    control.cancel.load(Ordering::SeqCst)
        || control
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
}

impl WhisperEngine {
    /// A bounded live preview: cancellation interrupts both lock acquisition and native inference.
    pub fn transcribe_preview(
        &self,
        audio: &AudioClip,
        options: &TranscribeOptions,
        cancel: Arc<AtomicBool>,
    ) -> Result<Transcript, SpeechError> {
        self.transcribe_inner(
            audio,
            options,
            Some(PreviewAbort {
                cancel,
                deadline: Some(Instant::now() + Duration::from_secs(5)),
            }),
        )
    }

    /// Transcribes until complete or explicitly cancelled by the owner.
    pub fn transcribe_cancellable(
        &self,
        audio: &AudioClip,
        options: &TranscribeOptions,
        cancel: Arc<AtomicBool>,
    ) -> Result<Transcript, SpeechError> {
        self.transcribe_inner(
            audio,
            options,
            Some(PreviewAbort {
                cancel,
                deadline: None,
            }),
        )
    }

    fn transcribe_inner(
        &self,
        audio: &AudioClip,
        options: &TranscribeOptions,
        abort: Option<PreviewAbort>,
    ) -> Result<Transcript, SpeechError> {
        if audio.samples.is_empty() {
            return Err(SpeechError::InvalidAudio("empty audio clip".into()));
        }

        let mut params = FullParams::new(SamplingStrategy::BeamSearch {
            beam_size: 5,
            patience: -1.0,
        });
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        params.set_no_context(true);
        params.set_temperature(0.0);
        params.set_temperature_inc(0.0);
        if let Some(language) = options.language.as_deref() {
            params.set_language(Some(language));
        }

        let _inference = if let Some(control) = &abort {
            loop {
                if control.cancel.load(Ordering::SeqCst)
                    || control
                        .deadline
                        .is_some_and(|deadline| Instant::now() >= deadline)
                {
                    return Err(SpeechError::Inference("Transcription cancelled".into()));
                }
                match self.inference.try_lock() {
                    Ok(state) => break state,
                    Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
                    Err(TryLockError::Poisoned(_)) => {
                        return Err(SpeechError::Inference("whisper state lock poisoned".into()))
                    }
                }
            }
        } else {
            self.inference
                .lock()
                .map_err(|_| SpeechError::Inference("whisper state lock poisoned".into()))?
        };
        let mut state = self
            .context
            .create_state()
            .map_err(|error| SpeechError::Inference(error.to_string()))?;
        if let Some(control) = &abort {
            // Allocation itself has no abort hook; do not start native work if
            // cancellation or the preview deadline arrived while allocating.
            if control.cancel.load(Ordering::SeqCst)
                || control
                    .deadline
                    .is_some_and(|deadline| Instant::now() >= deadline)
            {
                return Err(SpeechError::Inference("Transcription cancelled".into()));
            }
            unsafe {
                params.set_abort_callback(Some(abort_preview));
                params.set_abort_callback_user_data(
                    (control as *const PreviewAbort).cast_mut().cast(),
                );
            }
        }
        state
            .full(params, &audio.samples)
            .map_err(|e| SpeechError::Inference(e.to_string()))?;
        if let Some(control) = &abort {
            if control.cancel.load(Ordering::SeqCst)
                || control
                    .deadline
                    .is_some_and(|deadline| Instant::now() >= deadline)
            {
                return Err(SpeechError::Inference("Transcription cancelled".into()));
            }
        }

        let mut segments = Vec::new();
        let mut text = String::new();
        for segment in state.as_iter() {
            let segment_text = segment
                .to_str_lossy()
                .map_err(|e| SpeechError::Inference(e.to_string()))?
                .trim()
                .to_string();
            // whisper.cpp timestamps are in 10 ms ticks.
            let start_ms = segment.start_timestamp() * 10;
            let end_ms = segment.end_timestamp() * 10;
            if segment_text.is_empty() {
                continue;
            }
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(&segment_text);
            segments.push(Segment {
                start_ms,
                end_ms,
                text: segment_text,
            });
        }
        Ok(Transcript { text, segments })
    }
}
