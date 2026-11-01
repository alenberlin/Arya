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
        self.transcribe_inner(audio, options, DecodePlan::final_pass(), None)
    }
}

/// How whisper searches for tokens. Mirrors [`SamplingStrategy`], whose
/// values cannot be inspected once inside [`FullParams`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DecodeStrategy {
    Greedy { best_of: i32 },
    BeamSearch { beam_size: i32, patience: f32 },
}

/// The decoding choices for one request. [`FullParams`] cannot be read back,
/// so this plan is what callers choose and tests assert; [`full_params`] is
/// the only place it becomes native parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecodePlan {
    pub strategy: DecodeStrategy,
}

impl DecodePlan {
    /// Live previews re-decode while the user speaks and compete with the
    /// final pass for the inference lock, so they take the cheapest search.
    pub fn preview() -> Self {
        Self {
            strategy: DecodeStrategy::Greedy { best_of: 1 },
        }
    }

    /// The transcript that is delivered or stored keeps the accurate search.
    pub fn final_pass() -> Self {
        Self {
            strategy: DecodeStrategy::BeamSearch {
                beam_size: 5,
                patience: -1.0,
            },
        }
    }
}

fn full_params<'a>(plan: DecodePlan, language: Option<&'a str>) -> FullParams<'a, 'static> {
    let strategy = match plan.strategy {
        DecodeStrategy::Greedy { best_of } => SamplingStrategy::Greedy { best_of },
        DecodeStrategy::BeamSearch {
            beam_size,
            patience,
        } => SamplingStrategy::BeamSearch {
            beam_size,
            patience,
        },
    };
    let mut params = FullParams::new(strategy);
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_no_context(true);
    params.set_temperature(0.0);
    params.set_temperature_inc(0.0);
    if let Some(language) = language {
        params.set_language(Some(language));
    }
    params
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
        plan: DecodePlan,
        cancel: Arc<AtomicBool>,
    ) -> Result<Transcript, SpeechError> {
        self.transcribe_inner(
            audio,
            options,
            plan,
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
        plan: DecodePlan,
        cancel: Arc<AtomicBool>,
    ) -> Result<Transcript, SpeechError> {
        self.transcribe_inner(
            audio,
            options,
            plan,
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
        plan: DecodePlan,
        abort: Option<PreviewAbort>,
    ) -> Result<Transcript, SpeechError> {
        if audio.samples.is_empty() {
            return Err(SpeechError::InvalidAudio("empty audio clip".into()));
        }

        let mut params = full_params(plan, options.language.as_deref());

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_decode_greedily() {
        assert_eq!(
            DecodePlan::preview().strategy,
            DecodeStrategy::Greedy { best_of: 1 }
        );
    }

    #[test]
    fn final_passes_keep_beam_search() {
        assert_eq!(
            DecodePlan::final_pass().strategy,
            DecodeStrategy::BeamSearch {
                beam_size: 5,
                patience: -1.0
            }
        );
    }

    /// Real-model check: previews must be strictly faster than finals, and a
    /// quiet (-45 dBFS) recording must pass the energy gate and transcribe.
    /// Run with ARYA_WHISPER_MODEL (ggml model), ARYA_SPEECH_FIXTURE (~22 s
    /// 16 kHz mono WAV of speech) and ARYA_QUIET_FIXTURE (the same at -45
    /// dBFS RMS) set, plus `-- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a downloaded model and speech fixtures"]
    fn greedy_previews_are_faster_than_beam_finals_on_a_real_model() {
        let path = |name: &str| {
            std::path::PathBuf::from(std::env::var(name).unwrap_or_else(|_| panic!("{name} unset")))
        };
        let engine = WhisperEngine::load(&path("ARYA_WHISPER_MODEL")).unwrap();
        let speech = crate::speech::wav::load_16k_mono(&path("ARYA_SPEECH_FIXTURE")).unwrap();
        let quiet = crate::speech::wav::load_16k_mono(&path("ARYA_QUIET_FIXTURE")).unwrap();
        let options = TranscribeOptions::default();
        let cancel = || Arc::new(AtomicBool::new(false));
        let preview = || {
            engine
                .transcribe_preview(&speech, &options, DecodePlan::preview(), cancel())
                .unwrap()
        };
        let final_pass = |clip: &AudioClip| {
            engine
                .transcribe_cancellable(clip, &options, DecodePlan::final_pass(), cancel())
                .unwrap()
        };
        let median_ms = |run: &dyn Fn() -> Transcript| {
            let mut runs: Vec<(u128, String)> = (0..3)
                .map(|_| {
                    let started = Instant::now();
                    let text = run().text;
                    (started.elapsed().as_millis(), text)
                })
                .collect();
            runs.sort_by_key(|(ms, _)| *ms);
            println!(
                "runs (ms): {:?}",
                runs.iter().map(|(ms, _)| ms).collect::<Vec<_>>()
            );
            runs.swap_remove(1)
        };
        // Warm the GPU pipeline so neither side pays first-call setup.
        preview();

        println!("clip: {:.1} s", speech.duration_secs());
        let (greedy_ms, greedy_text) = median_ms(&preview);
        println!("greedy preview median {greedy_ms} ms: {greedy_text}");
        let (beam_ms, beam_text) = median_ms(&|| final_pass(&speech));
        println!("beam final median {beam_ms} ms: {beam_text}");
        assert!(!greedy_text.is_empty() && !beam_text.is_empty());
        assert!(
            greedy_ms < beam_ms,
            "greedy {greedy_ms} ms vs beam {beam_ms} ms"
        );

        assert!(!crate::audio::speech_gate::is_near_silent(&quiet));
        let quiet_text = final_pass(&quiet).text;
        println!("-45 dBFS final: {quiet_text}");
        assert!(!quiet_text.is_empty());
    }

    /// Real-model check: dictation decodes of silence and faint noise that
    /// slip past the energy gate leave no annotation text once stripped, and
    /// stripping leaves real dictation alone. Run with ARYA_WHISPER_MODEL
    /// (ggml model) and ARYA_DICTATION_FIXTURE (16 kHz mono WAV of dictated
    /// speech, e.g. from `say`) set, plus `-- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a downloaded model and a speech fixture"]
    fn dictation_decodes_of_noise_leave_no_annotations_on_a_real_model() {
        use crate::speech::annotations::{
            strip_dictation_annotations, strip_non_speech_annotations,
        };

        let path = |name: &str| {
            let path = std::path::PathBuf::from(
                std::env::var(name).unwrap_or_else(|_| panic!("BLOCKED: {name} unset")),
            );
            assert!(path.is_file(), "BLOCKED: {} is missing", path.display());
            path
        };
        let model = path("ARYA_WHISPER_MODEL");
        let fixture = path("ARYA_DICTATION_FIXTURE");
        println!("model: {}", model.display());
        let engine = WhisperEngine::load(&model).unwrap();
        let options = TranscribeOptions::default();
        let cancel = || Arc::new(AtomicBool::new(false));
        let rate = AudioClip::SAMPLE_RATE as usize;
        let silence = AudioClip {
            samples: vec![0.0; 3 * rate],
        };
        // Seeded uniform white noise; uniform on [-a, a] has RMS a/sqrt(3).
        let noise_at = |dbfs: f32| {
            let amplitude = 10f32.powf(dbfs / 20.0) * 3f32.sqrt();
            let mut seed: u32 = 0x2545_F491;
            AudioClip {
                samples: (0..3 * rate)
                    .map(|_| {
                        seed ^= seed << 13;
                        seed ^= seed >> 17;
                        seed ^= seed << 5;
                        (seed as f32 / u32::MAX as f32 * 2.0 - 1.0) * amplitude
                    })
                    .collect(),
            }
        };
        let noise = noise_at(-70.0);
        // A minor (A4, C5, E5): three equal sines of peak a have RMS a*sqrt(3/2).
        let chord_amplitude = 10f32.powf(-20.0 / 20.0) / 1.5f32.sqrt();
        let chord = AudioClip {
            samples: (0..3 * rate)
                .map(|i| {
                    let t = i as f32 / rate as f32;
                    [440.0f32, 523.25, 659.25]
                        .iter()
                        .map(|f| (2.0 * std::f32::consts::PI * f * t).sin())
                        .sum::<f32>()
                        * chord_amplitude
                })
                .collect(),
        };
        let decodes = |clip: &AudioClip| {
            [
                (
                    "preview",
                    engine
                        .transcribe_preview(clip, &options, DecodePlan::preview(), cancel())
                        .unwrap()
                        .text,
                ),
                (
                    "final",
                    engine
                        .transcribe_cancellable(clip, &options, DecodePlan::final_pass(), cancel())
                        .unwrap()
                        .text,
                ),
            ]
        };
        let looks_like_annotation = |text: &str| {
            [('(', ')'), ('*', '*')].iter().any(|&(open, close)| {
                text.match_indices(open).any(|(start, _)| {
                    let rest = &text[start + 1..];
                    rest.find(close).is_some_and(|end| {
                        let words: Vec<&str> = rest[..end].split_whitespace().collect();
                        (1..=3).contains(&words.len())
                            && words
                                .iter()
                                .all(|word| word.chars().all(char::is_alphabetic))
                    })
                })
            })
        };

        // VAL-ANN-006 shape: (...)/*...* spans of 1-3 letter-only words
        // (internal - or ') with no other letter or digit around them.
        let only_sound_descriptions = |text: &str| {
            let mut rest = text.to_string();
            for (open, close) in [('(', ')'), ('*', '*')] {
                while let Some(start) = rest.find(open) {
                    let Some(len) = rest[start + 1..].find(close) else {
                        break;
                    };
                    let content = &rest[start + 1..start + 1 + len];
                    let words: Vec<&str> = content.split_whitespace().collect();
                    let short = (1..=3).contains(&words.len())
                        && words.iter().all(|word| {
                            word.chars()
                                .all(|c| c.is_alphabetic() || c == '-' || c == '\'')
                        });
                    let replacement = if short { " " } else { "#" };
                    rest.replace_range(start..start + len + 2, replacement);
                }
            }
            rest != text && !rest.chars().any(char::is_alphanumeric)
        };

        let clips = [
            ("digital silence", &silence),
            ("-70 dBFS noise", &noise),
            ("-50 dBFS noise", &noise_at(-50.0)),
            ("-30 dBFS noise", &noise_at(-30.0)),
            ("-20 dBFS A-minor chord", &chord),
        ];
        for (index, (name, clip)) in clips.into_iter().enumerate() {
            for (plan, raw) in decodes(clip) {
                let stripped = strip_dictation_annotations(&raw);
                println!("{name} {plan}: raw {raw:?} -> stripped {stripped:?}");
                assert!(
                    !stripped.contains(['[', ']', '♪', '♫', '♬', '♩']),
                    "{stripped:?}"
                );
                assert!(!only_sound_descriptions(&stripped), "{stripped:?}");
                // The contract's two original clips must leave no short span at all.
                if index < 2 {
                    assert!(!looks_like_annotation(&stripped), "{stripped:?}");
                }
                if !stripped.is_empty() {
                    println!("RESIDUAL hallucination ({name} {plan}): {stripped:?}");
                }
            }
        }

        let speech = crate::speech::wav::load_16k_mono(&fixture).unwrap();
        for (plan, raw) in decodes(&speech) {
            let symbols: Vec<char> = raw.chars().filter(|c| ":/+@=".contains(*c)).collect();
            println!("dictation {plan}: {raw:?} (formerly suppressed symbols: {symbols:?})");
            assert!(!raw.is_empty());
            assert_eq!(strip_non_speech_annotations(&raw), raw);
            assert_eq!(strip_dictation_annotations(&raw), raw);
        }
    }
}
