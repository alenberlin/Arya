//! The dictation orchestrator: ties hotkey edges to capture, ASR, cleanup,
//! paste, and history.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use sqlx::SqlitePool;
use tauri::{AppHandle, Emitter, Manager};
use tracing::debug;
use tracing::warn;

use super::capture_worker::CaptureWorker;
use super::history::{self, Attempt};
use super::profiles::{self, AppProfile};
use super::settings::DictationSettings;
use super::{DictationEvent, DictationState, MIN_HOLD_MS};
use crate::audio::should_end_capture;
use crate::cleanup::mechanical::{MechanicalCleaner, RawCleaner};
use crate::cleanup::ollama::OllamaCleaner;
use crate::cleanup::{
    CleanupRequest, DictationStyle, DictionaryEntry, Polish, TargetContext, TextCleaner,
};
use crate::paste::{self, TargetApp};
use crate::speech::streaming::{self, SherpaStreamingEngine, StreamingSpeechEngine};
use crate::speech::whisper::WhisperEngine;
use crate::speech::{engine_cache, models, AudioClip, TranscribeOptions};
use crate::translate;

/// Emitted to the pill at `begin`: where the text will land and the resolved
/// profile (polish + tone) for that app, plus whether it's pinned.
#[derive(serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
struct TargetEvent {
    name: Option<String>,
    bundle_id: Option<String>,
    polish: Polish,
    style: DictationStyle,
    pinned: bool,
}

/// Acknowledgement from Arya's original focused editor, correlated with one attempt.
#[derive(Debug)]
pub struct DeliveryAck {
    pub outcome: String,
    pub message: Option<String>,
}

/// Locking discipline: every `Mutex` below is acquired independently and
/// released within the same statement or a short scope — no method ever holds
/// two of them at once (guards are consumed immediately via `.take()`/`.clone()`
/// or a plain assignment). There is therefore NO lock-ordering requirement and
/// no deadlock risk among these fields. Preserve that invariant: if a future
/// change genuinely needs two of these locks held together, establish a single
/// fixed acquisition order and document it here.
pub struct DictationService {
    worker: CaptureWorker,
    settings: Mutex<DictationSettings>,
    recording_since: Mutex<Option<Instant>>,
    /// Captured at hotkey-down: the app the user was in, i.e. the paste target.
    target_app: Mutex<Option<TargetApp>>,
    attempt_id: Mutex<Option<String>>,
    delivery_ack: Mutex<Option<(String, std::sync::mpsc::SyncSender<DeliveryAck>)>>,
    busy: AtomicBool,
    preview_cancel: Arc<AtomicBool>,
    delivery_cancel: Arc<AtomicBool>,
    /// Bumped on every `begin`; the live-transcription ticker exits when the
    /// generation it was spawned for is superseded, so a stale ticker can't
    /// stream partials into a later recording.
    recording_gen: AtomicU64,
    /// One-off polish override for the current dictation, set from the pill and
    /// consumed by the pipeline; cleared on each new recording.
    session_polish: Mutex<Option<Polish>>,
    /// Pinned per-app profiles (bundle id → profile).
    app_profiles: Mutex<profiles::Overrides>,
    /// The streaming engine chosen for the current dictation — `Some` when this
    /// dictation will transcribe via streaming rather than whisper.
    active_stream: Mutex<Option<Arc<SherpaStreamingEngine>>>,
    /// The live-feed ticker's join handle (streaming only), so finalize and the
    /// next `begin` can join it before touching the shared cached engine.
    partial_handle: Mutex<Option<JoinHandle<()>>>,
}

/// How often the live-transcription ticker re-transcribes the audio so far.
const PARTIAL_INTERVAL_MS: u64 = 1200;
/// Don't attempt a partial until there's at least this much audio.
const PARTIAL_MIN_SECS: f64 = 0.4;

/// Bumped on every `show_hud`. A scheduled hide only fires if the epoch is
/// unchanged when it wakes — so a rapid abort→show (the first half of a
/// double-tap, or a new dictation started before the last one's hide delay
/// elapses) can't hide a pill that a newer show just brought up.
static HUD_EPOCH: AtomicU64 = AtomicU64::new(0);

/// RAII guard that clears the `busy` flag on drop — including a panic unwind in
/// the pipeline thread — so a crashed dictation can't brick the hotkey forever.
struct BusyReset(Arc<DictationService>);
impl Drop for BusyReset {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::SeqCst);
    }
}

impl DictationService {
    pub fn new(settings: DictationSettings, app_profiles: profiles::Overrides) -> Self {
        Self {
            worker: CaptureWorker::spawn(),
            settings: Mutex::new(settings),
            recording_since: Mutex::new(None),
            target_app: Mutex::new(None),
            attempt_id: Mutex::new(None),
            delivery_ack: Mutex::new(None),
            busy: AtomicBool::new(false),
            preview_cancel: Arc::new(AtomicBool::new(false)),
            delivery_cancel: Arc::new(AtomicBool::new(false)),
            recording_gen: AtomicU64::new(0),
            session_polish: Mutex::new(None),
            app_profiles: Mutex::new(app_profiles),
            active_stream: Mutex::new(None),
            partial_handle: Mutex::new(None),
        }
    }

    /// Accepts one matching acknowledgement; late or duplicate replies cannot affect another attempt.
    pub fn acknowledge(&self, attempt_id: &str, ack: DeliveryAck) {
        let mut pending = self.delivery_ack.lock().expect("ack lock");
        if pending.as_ref().is_some_and(|(id, _)| id == attempt_id) {
            if let Some((_, sender)) = pending.take() {
                let _ = sender.try_send(ack);
            }
        }
    }

    pub fn settings(&self) -> DictationSettings {
        self.settings.lock().expect("settings lock").clone()
    }

    pub fn update_settings(&self, settings: DictationSettings) {
        *self.settings.lock().expect("settings lock") = settings;
    }

    /// Set a one-off polish level for the current dictation (from the pill).
    pub fn set_session_polish(&self, polish: Polish) {
        *self.session_polish.lock().expect("polish lock") = Some(polish);
    }

    /// Resolve the effective profile (pin → email default → global) for a
    /// target app.
    pub fn resolve_for(&self, bundle_id: Option<&str>) -> AppProfile {
        let settings = self.settings();
        let pinned = self.app_profiles.lock().expect("profiles lock");
        profiles::resolve(bundle_id, &settings, &pinned)
    }

    /// Snapshots overrides so a failed persistence operation can restore runtime state.
    pub fn profiles_snapshot(&self) -> profiles::Overrides {
        self.app_profiles.lock().expect("profiles lock").clone()
    }

    /// Restores the previous overrides when a file write did not commit.
    pub fn restore_profiles(&self, previous: profiles::Overrides) {
        *self.app_profiles.lock().expect("profiles lock") = previous;
    }

    /// Pin `polish` (with the current resolved tone) as the default for the
    /// current target app. Returns the updated set to persist, or None when
    /// there's no target bundle id.
    pub fn pin_current_app(&self, polish: Polish) -> Option<profiles::Overrides> {
        let bundle = self
            .target_app
            .lock()
            .expect("target lock")
            .clone()?
            .bundle_id?;
        let style = self.resolve_for(Some(&bundle)).style;
        let mut pinned = self.app_profiles.lock().expect("profiles lock");
        pinned.insert(bundle, AppProfile { polish, style });
        Some(pinned.clone())
    }

    /// Remove the pin for the current target app. Returns the updated set, or
    /// None when nothing was pinned.
    pub fn unpin_current_app(&self) -> Option<profiles::Overrides> {
        let bundle = self
            .target_app
            .lock()
            .expect("target lock")
            .clone()?
            .bundle_id?;
        let mut pinned = self.app_profiles.lock().expect("profiles lock");
        pinned.remove(&bundle).map(|_| pinned.clone())
    }

    pub fn is_recording(&self) -> bool {
        self.recording_since.lock().expect("since lock").is_some()
    }

    /// Hotkey down (or toggle on): begin capturing.
    pub fn begin(self: &Arc<Self>, app: &AppHandle) {
        if self.is_recording() {
            return;
        }
        if self
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            // The previous dictation is still being delivered. Returning
            // silently would discard the user's words with no pill, no error
            // and no history row, so say what happened instead.
            emit_state(
                app,
                DictationState::Error,
                Some(
                    "The previous dictation is still being delivered. Wait a moment, then dictate again."
                        .into(),
                ),
                None,
            );
            show_hud(app);
            hide_hud_soon(app, 1800);
            return;
        }
        // Admission remains exclusive until recording_since is published, including failed starts.
        let _admission = BusyReset(Arc::clone(self));
        // A prior streaming dictation's feed ticker must be fully stopped before
        // we reset the shared engine for this one.
        self.join_partial_ticker();
        let settings = self.settings();
        let installed = app
            .path()
            .app_data_dir()
            .ok()
            .and_then(|dir| {
                models::find(&settings.speech_model)
                    .map(|spec| dir.join("models").join(spec.file_name).exists())
            })
            .unwrap_or(false);
        if !(installed || settings.streaming && streaming::current().is_some()) {
            report_start_failure(
                app,
                "Download the selected speech model in Account → Models before dictating.".into(),
            );
            return;
        }
        self.preview_cancel.store(false, Ordering::SeqCst);
        self.delivery_cancel.store(false, Ordering::SeqCst);
        let target = paste::frontmost_app();
        let attempt_id = uuid::Uuid::new_v4().to_string();
        *self.attempt_id.lock().expect("attempt lock") = Some(attempt_id.clone());
        if target.bundle_id.as_deref() == Some(app.config().identifier.as_str()) {
            let _ = app.emit_to(
                "main",
                "dictation:capture-target",
                serde_json::json!({"attemptId": attempt_id}),
            );
        }

        // Resolve the per-app profile and tell the pill where the text will land
        // and how it'll be written (polish + tone), plus whether it's pinned.
        let profile = self.resolve_for(target.bundle_id.as_deref());
        let pinned = target.bundle_id.as_deref().is_some_and(|id| {
            self.app_profiles
                .lock()
                .expect("profiles lock")
                .contains_key(id)
        });
        let _ = app.emit(
            "dictation:target",
            &TargetEvent {
                name: target.name.clone(),
                bundle_id: target.bundle_id.clone(),
                polish: profile.polish,
                style: profile.style,
                pinned,
            },
        );
        // Fresh dictation: drop any stale one-off polish.
        *self.session_polish.lock().expect("polish lock") = None;
        *self.target_app.lock().expect("target lock") = Some(target);
        match self.worker.start(settings.microphone.clone()) {
            Ok(()) => {
                let gen = self.recording_gen.fetch_add(1, Ordering::SeqCst) + 1;
                *self.recording_since.lock().expect("since lock") = Some(Instant::now());
                emit_state(app, DictationState::Recording, None, None);
                show_hud(app);
                self.spawn_level_ticker(app.clone(), gen);
                self.spawn_partials(app, gen, &settings);
            }
            Err(message) => {
                report_start_failure(app, message.to_string());
            }
        }
    }

    /// Decide the live-preview backend for this dictation and start its ticker.
    /// Streaming is used only when it's already loaded (a cheap, synchronous
    /// check) so `finish` agrees with `begin`; otherwise whisper drives the
    /// preview and — if streaming is enabled but not yet loaded — it's warmed in
    /// the background for next time.
    fn spawn_partials(
        self: &Arc<Self>,
        app: &AppHandle,
        generation: u64,
        settings: &DictationSettings,
    ) {
        match settings.streaming.then(streaming::current).flatten() {
            Some(engine) => {
                *self.active_stream.lock().expect("stream lock") = Some(engine.clone());
                let handle = self.spawn_streaming_ticker(app.clone(), generation, engine);
                *self.partial_handle.lock().expect("handle lock") = Some(handle);
            }
            None => {
                *self.active_stream.lock().expect("stream lock") = None;
                let handle = self.spawn_whisper_ticker(app.clone(), generation, settings.clone());
                *self.partial_handle.lock().expect("handle lock") = Some(handle);
                if settings.streaming {
                    spawn_streaming_prepare(app.clone());
                }
            }
        }
    }

    /// Spawn the streaming live-feed ticker and return its handle, so finalize
    /// can join it before touching the shared engine.
    fn spawn_streaming_ticker(
        self: &Arc<Self>,
        app: AppHandle,
        generation: u64,
        engine: Arc<SherpaStreamingEngine>,
    ) -> JoinHandle<()> {
        let service = Arc::clone(self);
        std::thread::Builder::new()
            .name("arya-dictation-partial".into())
            .spawn(move || service.run_streaming_partials(&app, generation, &engine))
            .expect("spawn streaming ticker")
    }

    /// Spawn the whisper re-transcribe ticker (fallback preview). The handle is
    /// stored and joined before finalize so the partial never races the final
    /// transcribe on the shared engine.
    fn spawn_whisper_ticker(
        self: &Arc<Self>,
        app: AppHandle,
        generation: u64,
        settings: DictationSettings,
    ) -> JoinHandle<()> {
        let service = Arc::clone(self);
        std::thread::Builder::new()
            .name("arya-dictation-partial".into())
            .spawn(move || service.run_whisper_partials(&app, generation, &settings))
            .expect("spawn whisper ticker")
    }

    /// Join and clear the feed ticker (streaming or whisper) so nothing is still
    /// touching the shared engine before finalize.
    fn join_partial_ticker(&self) {
        self.preview_cancel.store(true, Ordering::SeqCst);
        let handle = self.partial_handle.lock().expect("handle lock").take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    /// Live preview via the streaming engine: feed each capture snapshot's new
    /// tail and emit the running transcript.
    fn run_streaming_partials(
        &self,
        app: &AppHandle,
        generation: u64,
        engine: &SherpaStreamingEngine,
    ) {
        const STREAM_INTERVAL_MS: u64 = 120;
        engine.reset();
        while self.recording_gen.load(Ordering::SeqCst) == generation && self.is_recording() {
            std::thread::sleep(std::time::Duration::from_millis(STREAM_INTERVAL_MS));
            if self.recording_gen.load(Ordering::SeqCst) != generation || !self.is_recording() {
                break;
            }
            let Ok(clip) = self.worker.snapshot() else {
                continue;
            };
            engine.feed_up_to(&clip.samples);
            let text = engine.partial();
            let text = text.trim();
            // Guard again: don't paint a partial onto a newer session.
            if !text.is_empty() && self.recording_gen.load(Ordering::SeqCst) == generation {
                let _ = app.emit("dictation:partial", text.to_string());
            }
        }
    }

    /// Live preview via whisper: re-transcribe the audio-so-far on an interval.
    fn run_whisper_partials(&self, app: &AppHandle, generation: u64, settings: &DictationSettings) {
        let Some(path) = app.path().app_data_dir().ok().and_then(|dir| {
            models::find(&settings.speech_model).map(|spec| dir.join("models").join(spec.file_name))
        }) else {
            return;
        };
        // Preview never loads or downloads a model. First-use finalization owns that work.
        let Some(engine) = engine_cache::get_cached(&path) else {
            return;
        };
        let options = TranscribeOptions {
            language: settings.language.clone(),
        };
        while self.recording_gen.load(Ordering::SeqCst) == generation && self.is_recording() {
            std::thread::sleep(std::time::Duration::from_millis(PARTIAL_INTERVAL_MS));
            if self.recording_gen.load(Ordering::SeqCst) != generation || !self.is_recording() {
                break;
            }
            let Ok(clip) = self.worker.snapshot() else {
                continue;
            };
            if clip.duration_secs() < PARTIAL_MIN_SECS {
                continue;
            }
            if let Ok(transcript) =
                engine.transcribe_preview(&clip, &options, self.preview_cancel.clone())
            {
                let text = transcript.text.trim().to_string();
                if !text.is_empty() && self.recording_gen.load(Ordering::SeqCst) == generation {
                    let _ = app.emit("dictation:partial", text);
                }
            }
        }
    }

    /// Discard the current capture without transcribing (a too-short tap).
    pub fn abort_recording(&self, app: &AppHandle) {
        self.delivery_cancel.store(true, Ordering::SeqCst);
        self.preview_cancel.store(true, Ordering::SeqCst);
        if self
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        struct Release<'a>(&'a AtomicBool);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _release = Release(&self.busy);
        if self
            .recording_since
            .lock()
            .expect("since lock")
            .take()
            .is_some()
        {
            self.worker.abort();
            // Stop the feed ticker and release the engine for this dictation.
            self.join_partial_ticker();
            *self.active_stream.lock().expect("stream lock") = None;
            emit_state(app, DictationState::Idle, None, None);
            hide_hud_soon(app, 250);
        }
    }

    /// Hotkey up (or toggle off): stop, transcribe, clean, paste.
    ///
    /// This runs on the global-shortcut (UI) thread, so it does the minimum
    /// synchronously — flip state and detect a graze — and pushes the heavy work
    /// (`worker.stop()` drains + downmixes + resamples up to 30s of audio, then
    /// transcription/cleanup/paste) onto a pipeline thread so the key release
    /// returns immediately.
    pub fn finish(self: &Arc<Self>, app: &AppHandle, pool: SqlitePool) {
        if self
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let started = match self.recording_since.lock().expect("since lock").take() {
            Some(instant) => instant,
            None => {
                self.busy.store(false, Ordering::SeqCst);
                return;
            }
        };
        self.preview_cancel.store(true, Ordering::SeqCst);
        // Take the backend chosen at `begin` and the feed ticker's handle; every
        // exit path below releases them so the shared engine is left idle.
        let stream = self.active_stream.lock().expect("stream lock").take();
        let handle = self.partial_handle.lock().expect("handle lock").take();
        // Snapshot the target app up front so the pipeline thread can persist
        // the row (history + bundle_id) regardless of which exit branch runs
        // (success, no-recognition, engine failure, …). A graze below still
        // skips history.
        let target_for_history = self
            .target_app
            .lock()
            .expect("target lock")
            .clone()
            .unwrap_or_default();
        let attempt_id = self.attempt_id.lock().expect("attempt lock").take();

        if started.elapsed().as_millis() < MIN_HOLD_MS {
            // Graze: too short to be intentional. Cheap — stays on this thread.
            // A graze really is silent — it's a deliberate micro-tap that
            // doesn't open the HUD long enough to be confused with a dictation.
            // Keep this branch quiet; only the post-stop clip-too-short path
            // below is loud (because live partials may have made the user think
            // they were dictating successfully).
            self.worker.abort();
            join_ticker(handle);
            emit_state(app, DictationState::Idle, None, None);
            hide_hud_soon(app, 400);
            self.busy.store(false, Ordering::SeqCst);
            return;
        }

        let held_for_ms = started.elapsed().as_millis();
        self.busy.store(true, Ordering::SeqCst);
        emit_state(app, DictationState::Processing, None, None);
        let service = Arc::clone(self);
        let app = app.clone();
        std::thread::Builder::new()
            .name("arya-dictation-pipeline".into())
            .spawn(move || {
                // Clears `busy` on every exit, including a panic in the pipeline.
                let _busy = BusyReset(Arc::clone(&service));
                // Stop the microphone before waiting for cancelled inference;
                // the capture worker serializes any already queued snapshot.
                let stopped = service.worker.stop();
                join_ticker(handle);
                let bundle_id_str = target_for_history.bundle_id.clone();
                let mut attempt = Attempt::new(bundle_id_str.clone());
                if let Some(id) = attempt_id { attempt.id = id; }
                let capture = CaptureOutcome::of(&service.worker);
                if capture.sample_loss > 0 || capture.device_lost {
                    warn!(
                        attempt_id = %attempt.id,
                        lost_blocks = capture.sample_loss,
                        device_lost = capture.device_lost,
                        "dictation: capture lost samples; delivering what was captured"
                    );
                }
                let clip = match stopped {
                    Ok(clip) => clip,
                    Err(message) => {
                        warn!(error = %message, held_ms = held_for_ms, "dictation: capture stop failed");
                        attempt.clean_text = "(capture failed)".into();
                        report_failed_attempt(&app, &pool, &mut attempt, message.to_string());
                        return;
                    }
                };
                let duration_ms = (clip.duration_secs() * 1000.0) as i64;
                // The 0.3s floor used to drop silently — users with working
                // live partials but vanishing output had no way to tell that the
                // dictation was rejected at the end. Surface it as an Error so
                // they understand why no text appeared (the live preview words
                // came from the streaming engine feeding, not from a finalized
                // transcript), and record the attempt in history so they can
                // see the row.
                if clip.duration_secs() < 0.3 {
                    let secs = clip.duration_secs();
                    warn!(
                        duration_secs = secs,
                        held_ms = held_for_ms,
                        "dictation: clip dropped — less than 0.3s after worker.stop"
                    );
                    let placeholder = format!("(very short — {:.2}s of audio)", secs);
                    attempt.clean_text = placeholder;
                    attempt.duration_ms = duration_ms;
                    report_failed_attempt(&app, &pool, &mut attempt, "Nothing recognized — hold the key while speaking".into());
                    return;
                }
                attempt.duration_ms = duration_ms;
                let pipeline_result = match stream {
                    Some(engine) => service.run_streaming_pipeline(&app, &pool, clip, &engine, &mut attempt, &target_for_history),
                    None => service.run_pipeline(&app, &pool, clip, &mut attempt, &target_for_history),
                };
                match pipeline_result {
                    Ok(text) if attempt.delivery_status == "confirmed" && attempt.database_saved && !service.worker.limit_reached() => {
                        emit_state(&app, DictationState::Idle, None, Some(text));
                        hide_hud_soon(&app, 900);
                    }
                    Ok(text) => {
                        let message = if !attempt.database_saved {
                            "Text saved to local recovery. History is temporarily unavailable and will retry. Check the target before pasting again.".to_string()
                        } else if service.worker.limit_reached() && attempt.delivery_status == "confirmed" {
                            "Recording reached its limit and stopped. Captured text was saved and inserted. Start a new dictation to continue.".to_string()
                        } else if service.worker.limit_reached() {
                            format!(
                                "Recording reached its limit and stopped. {}",
                                delivery_verdict_hint(attempt.delivery_verdict.as_deref())
                            )
                        } else {
                            delivery_verdict_hint(attempt.delivery_verdict.as_deref()).to_string()
                        };
                        emit_state(&app, DictationState::Error, Some(message), Some(text));
                        if let Some(delay) = saved_notice_timeout(
                            &attempt.delivery_status,
                            attempt.database_saved,
                            service.worker.limit_reached(),
                        ) {
                            hide_hud_soon(&app, delay);
                        }
                    }
                    Err(message) => report_failed_attempt(&app, &pool, &mut attempt, message.to_string()),
                }

            })
            .expect("spawn dictation pipeline");
    }

    /// Transcribe a clip with whisper. Returns the trimmed text (possibly empty)
    /// and the inference time in ms.
    fn transcribe_whisper(
        &self,
        app: &AppHandle,
        settings: &DictationSettings,
        clip: &AudioClip,
    ) -> crate::error::AryaResult<(String, i64)> {
        self.transcribe_whisper_with_model(app, &settings.speech_model, &settings.language, clip)
    }

    fn transcribe_whisper_with_model(
        &self,
        app: &AppHandle,
        model_id: &str,
        language: &Option<String>,
        clip: &AudioClip,
    ) -> crate::error::AryaResult<(String, i64)> {
        let engine = self.ensure_engine_for_model(app, model_id)?;
        let options = TranscribeOptions {
            language: language.clone(),
        };
        let started = Instant::now();
        let transcript = engine
            .transcribe_cancellable(clip, &options, self.delivery_cancel.clone())
            .map_err(crate::error::AryaError::from_display)?;
        let asr_ms = started.elapsed().as_millis() as i64;
        Ok((transcript.text.trim().to_string(), asr_ms))
    }

    fn guard_suspicious_transcript(
        &self,
        app: &AppHandle,
        settings: &DictationSettings,
        clip: &AudioClip,
        raw: String,
        asr_ms: i64,
    ) -> (String, i64) {
        if !contains_suspicious_profanity(&raw) {
            return (raw, asr_ms);
        }
        let alternate_model = if settings.speech_model == "whisper-base.en" {
            super::settings::DEFAULT_SPEECH_MODEL
        } else {
            "whisper-base.en"
        };
        if alternate_model == settings.speech_model {
            return (raw, asr_ms);
        }
        match self.transcribe_whisper_with_model(app, alternate_model, &settings.language, clip) {
            Ok((alternate, alternate_ms))
                if should_replace_suspicious_transcript(&raw, &alternate) =>
            {
                warn!(
                    alternate_model = %alternate_model,
                    "dictation: replaced suspicious ASR output with alternate decode"
                );
                (alternate, asr_ms + alternate_ms)
            }
            Ok(_) | Err(_) => (raw, asr_ms),
        }
    }

    /// The common tail: clean the raw transcript (per-app tone + one-off polish),
    /// record history, and paste. History is written before the paste so a
    /// failed paste never loses the user's words.
    fn deliver(
        &self,
        app: &AppHandle,
        pool: &SqlitePool,
        clip: &AudioClip,
        raw: String,
        attempt: &mut Attempt,
        target: &TargetApp,
    ) -> crate::error::AryaResult<String> {
        attempt.raw_text = raw.clone();
        attempt.clean_text = raw.clone();
        attempt.delivery_status = "saved".into();
        save_attempt(app, pool, attempt)?;
        if self.delivery_cancel.load(Ordering::SeqCst) {
            return Err("Dictation cancelled before insertion".into());
        }
        let settings = self.settings();
        // Optional alternate decoding and dictionary lookups cannot precede the raw checkpoint.
        let (raw, asr_ms) =
            self.guard_suspicious_transcript(app, &settings, clip, raw, attempt.asr_ms);
        attempt.asr_ms = asr_ms;
        let dictionary = fetch_dictionary_blocking(pool).unwrap_or_else(|error| {
            warn!(%error, "dictation dictionary unavailable; preserving recognized text");
            Vec::new()
        });
        // Per-app profile (pin → email default → global) sets the tone; a one-off
        // pill change overrides the polish for just this dictation.
        let profile = self.resolve_for(target.bundle_id.as_deref());
        let polish = self
            .session_polish
            .lock()
            .expect("polish lock")
            .take()
            .unwrap_or(profile.polish);
        let context = if paste::is_email_app(target.bundle_id.as_deref()) {
            TargetContext::Email
        } else {
            TargetContext::Generic
        };
        let request = CleanupRequest {
            raw: raw.clone(),
            style: profile.style,
            tone: settings.tone,
            context,
            dictionary,
            // The text around the caret: context for the rewrite, and the
            // speaker's own spelling of their names and technical terms.
            surroundings: target.surroundings.clone(),
        };
        let clean = match polish {
            Polish::Raw => RawCleaner.clean(&request),
            Polish::Clean => MechanicalCleaner.clean(&request),
            Polish::Polished => match settings.cleanup_model.as_deref() {
                Some(model) => OllamaCleaner::new(
                    settings.ollama_url.clone(),
                    model,
                    std::time::Duration::from_secs(20),
                )
                .clean(&request),
                // Polished needs a configured local model; without one, fall
                // back to deterministic cleanup rather than silently no-op.
                None => MechanicalCleaner.clean(&request),
            },
        };

        // Optionally translate the cleaned text; on any failure keep the source
        // so a dictation is never lost.
        let (final_text, translated, target_lang) = match settings
            .translate
            .as_deref()
            .filter(|lang| !lang.is_empty())
        {
            Some(lang) => {
                let model = settings
                    .translate_model
                    .as_deref()
                    .or(settings.cleanup_model.as_deref())
                    .unwrap_or(translate::DEFAULT_LOCAL_MODEL);
                let translated = translate::make_translator(
                    settings.translate_provider,
                    &settings.ollama_url,
                    model,
                )
                .and_then(|t| t.translate(&clean, lang));
                match translated {
                    Some(t) => (t.clone(), Some(t), Some(lang.to_string())),
                    None => (clean.clone(), None, None),
                }
            }
            None => (clean.clone(), None, None),
        };

        attempt.clean_text = clean;
        attempt.translated_text = translated;
        attempt.target_lang = target_lang;
        save_attempt(app, pool, attempt)?;

        admit_delivery(
            self.delivery_cancel.load(Ordering::SeqCst),
            CaptureOutcome::of(&self.worker),
        )?;
        emit_state(app, DictationState::Pasting, None, None);
        // In-app dictation (the target is Arya's own window) cannot go through the
        // OS clipboard/Accessibility path: the note body is a ProseMirror
        // contenteditable that reverts DOM mutations it didn't originate, so
        // AX-inserted text is silently discarded (a plain <input> like the title
        // keeps it, which is why the title worked but the body didn't). Hand the
        // text to the focused editor in the main window instead — it inserts
        // through its own API and integrates with undo. History is already saved
        // above, so if no field is focused the words are still never lost.
        let report = if target.bundle_id.as_deref() == Some(app.config().identifier.as_str()) {
            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
            *self.delivery_ack.lock().expect("ack lock") = Some((attempt.id.clone(), sender));
            let sent = app.emit_to(
                "main",
                "dictation:insert",
                serde_json::json!({"attemptId": attempt.id, "text": final_text}),
            );
            let ack = if sent.is_ok() {
                receiver
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .ok()
            } else {
                None
            };
            *self.delivery_ack.lock().expect("ack lock") = None;
            match ack {
                Some(DeliveryAck { outcome, message }) if outcome == "failed" => {
                    return Err(message
                        .unwrap_or_else(|| "The original editor is no longer available".into())
                        .into())
                }
                Some(DeliveryAck { outcome, .. }) if outcome == "confirmed" => {
                    paste::DeliveryReport {
                        verdict: paste::DeliveryVerdict::Inserted,
                        mechanism: None,
                    }
                }
                _ => paste::DeliveryReport {
                    verdict: paste::DeliveryVerdict::Unverified,
                    mechanism: None,
                },
            }
        } else {
            paste::paste_text(target, &final_text).map_err(crate::error::AryaError::from_display)?
        };
        attempt.delivery_status = report.verdict.status().into();
        attempt.delivery_verdict = Some(report.verdict.as_str().into());
        attempt.delivery_mechanism = report.mechanism.map(|mechanism| mechanism.as_str().into());
        // Not debug-gated: this is the delivery summary we need when diagnosing a
        // release build that fails to insert. `tracing`'s release filter decides
        // whether it is emitted.
        debug!(
            verdict = report.verdict.as_str(),
            mechanism = report
                .mechanism
                .map(|mechanism| mechanism.as_str())
                .unwrap_or("-"),
            landed = report.verdict.landed(),
            "dictation: delivery finished"
        );
        save_attempt(app, pool, attempt)?;
        Ok(final_text)
    }

    /// The whisper pipeline: batch-transcribe the whole clip, then deliver.
    fn run_pipeline(
        &self,
        app: &AppHandle,
        pool: &SqlitePool,
        clip: AudioClip,
        attempt: &mut Attempt,
        target: &TargetApp,
    ) -> crate::error::AryaResult<String> {
        let settings = self.settings();
        let (raw, asr_ms) = self.transcribe_whisper(app, &settings, &clip)?;
        if raw.is_empty() {
            warn!(
                duration_secs = clip.duration_secs(),
                model = %settings.speech_model,
                "dictation: whisper returned an empty transcript"
            );
            return Err("nothing recognized — is the microphone picking up audio?".into());
        }
        attempt.asr_ms = asr_ms;
        self.deliver(app, pool, &clip, raw, attempt, target)
    }

    /// The streaming pipeline: the live ticker has already fed most of the audio,
    /// so feed the final tail and finalize (fast), then deliver. Falls back to
    /// whisper if streaming yields nothing, so a dictation is never dropped.
    fn run_streaming_pipeline(
        &self,
        app: &AppHandle,
        pool: &SqlitePool,
        clip: AudioClip,
        engine: &SherpaStreamingEngine,
        attempt: &mut Attempt,
        target: &TargetApp,
    ) -> crate::error::AryaResult<String> {
        let started = Instant::now();
        engine.feed_up_to(&clip.samples);
        let raw = engine.finalize();
        let streaming_ms = started.elapsed().as_millis() as i64;
        let raw = raw.trim().to_string();
        if !raw.is_empty() {
            attempt.asr_ms = streaming_ms;
            return self.deliver(app, pool, &clip, raw, attempt, target);
        }
        // Streaming produced nothing (silence or a transient) — fall back to the
        // proven whisper path. This used to silently swallow a recognized-failure
        // that both engines returned empty; log it so the empty history row has
        // something to correlate with.
        warn!(
            duration_secs = clip.duration_secs(),
            "dictation: streaming engine returned empty, falling back to whisper"
        );
        let settings = self.settings();
        let (raw, asr_ms) = self.transcribe_whisper(app, &settings, &clip)?;
        if raw.is_empty() {
            warn!(
                duration_secs = clip.duration_secs(),
                model = %settings.speech_model,
                "dictation: both streaming and whisper returned empty"
            );
            return Err("nothing recognized — is the microphone picking up audio?".into());
        }
        attempt.asr_ms = asr_ms;
        self.deliver(app, pool, &clip, raw, attempt, target)
    }

    fn ensure_engine_for_model(
        &self,
        app: &AppHandle,
        model_id: &str,
    ) -> crate::error::AryaResult<Arc<WhisperEngine>> {
        let spec =
            models::find(model_id).ok_or_else(|| format!("unknown speech model {model_id}"))?;
        let models_dir = app
            .path()
            .app_data_dir()
            .map_err(crate::error::AryaError::from_display)?
            .join("models");
        let target = models_dir.join(spec.file_name);
        if !target.exists() {
            return Err("Speech model unavailable. Download it in Account → Models.".into());
        }
        // Share the process-wide engine cache with note transcription so a
        // model used by both is loaded into memory only once.
        engine_cache::get_or_load(&target).map_err(crate::error::AryaError::from_display)
    }

    /// Spawn a fresh per-dictation level ticker. Mirrors the `spawn_partials`
    /// pattern (re)spawned on every `begin`, instead of being a process-global
    /// one-shot — previously a single panicked `OnceLock`-guarded thread left
    /// the audio meter frozen at the floor for the rest of the process, with
    /// no recovery without an app restart. The thread exits when its recording
    /// generation is superseded or `is_recording()` becomes false; the next
    /// `begin()` spawns its own. Brief overlaps between an outgoing and an
    /// incoming ticker are harmless — the HUD's level handler is a pure
    /// `Math.max` and just takes whichever value is freshest.
    fn spawn_level_ticker(self: &Arc<Self>, app: AppHandle, generation: u64) {
        let service = Arc::clone(self);
        std::thread::Builder::new()
            .name("arya-level-ticker".into())
            .spawn(move || {
                while service.is_recording()
                    && service.recording_gen.load(Ordering::SeqCst) == generation
                {
                    if should_end_capture(
                        service.worker.limit_reached(),
                        service.worker.device_lost(),
                    ) {
                        if let Some(state) = app.try_state::<Arc<Mutex<super::keytap::TapState>>>()
                        {
                            if let Ok(mut state) = state.lock() {
                                state.reset();
                            }
                        }
                        let _ = app.emit("dictation:hands-free", false);
                        if let Some(pool) = app.try_state::<SqlitePool>() {
                            service.finish(&app, pool.inner().clone());
                        }
                        break;
                    }
                    let _ = app.emit("dictation:level", service.worker.level());
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            })
            .expect("spawn level ticker");
    }
}

/// Loss facts about the capture a transcript came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CaptureOutcome {
    sample_loss: u64,
    device_lost: bool,
}

impl CaptureOutcome {
    fn of(worker: &CaptureWorker) -> Self {
        Self {
            sample_loss: worker.sample_loss_count(),
            device_lost: worker.device_lost(),
        }
    }
}

/// Final gate before a transcript is handed to the target. Only the user's
/// cancel stops it: audio with a few lost blocks, or cut short by a lost
/// device, still holds the user's words, and refusing would strand them. The
/// capture outcome is taken (and ignored) so that decision stays explicit.
fn admit_delivery(cancelled: bool, _capture: CaptureOutcome) -> crate::error::AryaResult<()> {
    if cancelled {
        return Err("Dictation cancelled before insertion".into());
    }
    Ok(())
}

/// Join a live-feed ticker handle if present (streaming only), ignoring panics.
fn join_ticker(handle: Option<JoinHandle<()>>) {
    if let Some(handle) = handle {
        let _ = handle.join();
    }
}

/// Ensure the streaming model is present and the engine is loaded into the
/// cache, returning it. Blocking (downloads + model load); keep off the UI and
/// audio threads.
fn load_streaming_blocking(
    app: &AppHandle,
) -> crate::error::AryaResult<Arc<SherpaStreamingEngine>> {
    let models_dir = app
        .path()
        .app_data_dir()
        .map_err(crate::error::AryaError::from_display)?
        .join("models");
    let paths = tauri::async_runtime::block_on(models::ensure_streaming_model(&models_dir))
        .map_err(crate::error::AryaError::from_display)?;
    streaming::cached(&paths.encoder, &paths.decoder, &paths.joiner, &paths.tokens)
        .map_err(crate::error::AryaError::from_display)
}

/// Warm the streaming engine in the background (download + load) so a later
/// dictation can use it. Best-effort.
fn spawn_streaming_prepare(app: AppHandle) {
    std::thread::Builder::new()
        .name("arya-streaming-prepare".into())
        .spawn(move || {
            // Best-effort warm: on failure the live preview silently keeps using
            // the whisper fallback, so log the reason rather than discarding it.
            if let Err(e) = load_streaming_blocking(&app) {
                warn!(error = %e, "arya: streaming prepare failed");
            }
        })
        .expect("spawn streaming prepare");
}

fn emit_state<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: DictationState,
    message: Option<String>,
    text: Option<String>,
) {
    #[cfg(debug_assertions)]
    debug!(?state, ?message, ?text, "dictation state");
    let _ = app.emit(
        "dictation:state",
        DictationEvent {
            state,
            message,
            text,
        },
    );
}

fn report_start_failure<R: tauri::Runtime>(app: &AppHandle<R>, message: String) {
    // A failed start still owns a new notice: invalidate an older delayed hide
    // and surface the error even when the previous HUD was already dismissed.
    show_hud(app);
    emit_state(app, DictationState::Error, Some(message), None);
}

fn show_hud<R: tauri::Runtime>(app: &AppHandle<R>) {
    HUD_EPOCH.fetch_add(1, Ordering::SeqCst);
    if let Some(hud) = app.get_webview_window("hud") {
        let _ = hud.set_always_on_top(true);
        let _ = hud.show();
    }
}

fn hide_hud_soon(app: &AppHandle, delay_ms: u64) {
    let epoch = HUD_EPOCH.load(Ordering::SeqCst);
    if let Some(hud) = app.get_webview_window("hud") {
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            // A newer show since we were scheduled means the pill is wanted again
            // (double-tap, or a fresh dictation) — leave it up.
            let handle = hud.app_handle().clone();
            let _ = handle.run_on_main_thread(move || {
                if HUD_EPOCH.load(Ordering::SeqCst) == epoch {
                    let _ = hud.hide();
                }
            });
        });
    }
}

// A successfully saved but unverifiable paste should not obstruct the target
// indefinitely. Failures, truncated captures and recovery-only writes still
// require acknowledgement; history retains the unconfirmed delivery status.
fn saved_notice_timeout(status: &str, database_saved: bool, capture_limited: bool) -> Option<u64> {
    (status == "unconfirmed" && database_saved && !capture_limited).then_some(8_000)
}

fn fetch_dictionary_blocking(pool: &SqlitePool) -> crate::error::AryaResult<Vec<DictionaryEntry>> {
    tauri::async_runtime::block_on(async {
        sqlx::query_as::<_, (String, String)>(
            "SELECT pattern, replacement FROM dictionary_entries ORDER BY pattern",
        )
        .fetch_all(pool)
        .await
        .map(|rows| {
            rows.into_iter()
                .map(|(pattern, replacement)| DictionaryEntry {
                    pattern,
                    replacement,
                })
                .collect()
        })
        .map_err(crate::error::AryaError::from_display)
    })
}

fn save_attempt(
    app: &AppHandle,
    pool: &SqlitePool,
    attempt: &mut Attempt,
) -> crate::error::AryaResult<bool> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(crate::error::AryaError::from_display)?;
    let stored = tauri::async_runtime::block_on(history::persist(&dir, pool, attempt))?;
    attempt.database_saved = stored;
    let _ = app.emit("dictation:history-changed", &attempt.id);
    Ok(stored)
}

/// What a delivery verdict means for the user, in plain language.
fn delivery_verdict_hint(verdict: Option<&str>) -> &'static str {
    match verdict {
        Some("inserted") => "Text was inserted.",
        Some("anchor_mismatch") => "Text was inserted, but its exact position could not be confirmed. Check the target before pasting again.",
        Some("unverified") => "The text was sent, but this app does not report what it received. Check the target before pasting again.",
        Some("transcript_region_removed") => "This app accepted the text and then discarded it. Copy the transcript below.",
        Some("blocked") => "This app does not accept pasted text. Copy the transcript below.",
        Some("failed") => "The text could not be delivered to the target. Copy the transcript below.",
        _ => "Saved in history. Check the target before pasting again; insertion could not be confirmed.",
    }
}

fn report_failed_attempt(
    app: &AppHandle,
    pool: &SqlitePool,
    attempt: &mut Attempt,
    message: String,
) {
    let message = match attempt.delivery_status.as_str() {
        "confirmed" => format!("Text was inserted. {message}. Do not paste it again"),
        "unconfirmed" => format!(
            "{message}. Text may already be inserted; check the target before pasting again"
        ),
        _ => {
            attempt.delivery_status = "failed".into();
            attempt.delivery_verdict = Some("failed".into());
            message
        }
    };
    attempt.error = Some(message.clone());
    let text = attempt
        .translated_text
        .as_ref()
        .unwrap_or(&attempt.clean_text)
        .clone();
    let message = match save_attempt(app, pool, attempt) {
        Ok(true) => format!("{message}. Saved in dictation history."),
        Ok(false) => format!("{message}. Saved in local recovery; history will retry."),
        Err(error) => format!("{message}. {error}. Copy the text below before closing."),
    };
    emit_state(app, DictationState::Error, Some(message), Some(text));
}

fn should_replace_suspicious_transcript(primary: &str, alternate: &str) -> bool {
    if !contains_suspicious_profanity(primary) || contains_suspicious_profanity(alternate) {
        return false;
    }
    let primary_tokens = normalized_tokens(primary);
    let alternate_tokens = normalized_tokens(alternate);
    if alternate_tokens.is_empty() || alternate_tokens.len() + 2 < primary_tokens.len() {
        return false;
    }
    let overlap = primary_tokens
        .iter()
        .filter(|token| alternate_tokens.contains(token))
        .count();
    overlap >= 2
}

fn contains_suspicious_profanity(text: &str) -> bool {
    normalized_tokens(text)
        .iter()
        .any(|token| matches!(token.as_str(), "fuck" | "fucked" | "fucking"))
}

fn normalized_tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(|token| token.to_lowercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_start_invalidates_old_notice_and_emits_no_prior_text() {
        use tauri::test::{mock_builder, mock_context, noop_assets};
        use tauri::Listener;
        let app = mock_builder().build(mock_context(noop_assets())).unwrap();
        let _hud = tauri::WebviewWindowBuilder::new(&app, "hud", Default::default())
            .build()
            .unwrap();
        // MockRuntime's visibility methods are no-ops and is_visible always
        // returns true. This test covers notice ownership and event payload;
        // native visibility requires a separate running-app check.
        let prior_epoch = HUD_EPOCH.load(Ordering::SeqCst);
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let received = events.clone();
        app.listen("dictation:state", move |event| {
            received
                .lock()
                .unwrap()
                .push(serde_json::from_str::<serde_json::Value>(event.payload()).unwrap());
        });
        report_start_failure(app.handle(), "Microphone unavailable".into());
        assert!(HUD_EPOCH.load(Ordering::SeqCst) > prior_epoch);
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["state"], "error");
        assert_eq!(events[0]["message"], "Microphone unavailable");
        assert!(events[0]["text"].is_null());
    }

    #[test]
    fn only_saved_unconfirmed_delivery_notices_expire() {
        assert_eq!(
            saved_notice_timeout("unconfirmed", true, false),
            Some(8_000)
        );
        assert_eq!(saved_notice_timeout("unconfirmed", false, false), None);
        assert_eq!(saved_notice_timeout("unconfirmed", true, true), None);
        for status in ["failed", "saved", "confirmed", "pending"] {
            assert_eq!(saved_notice_timeout(status, true, false), None);
        }
    }

    #[test]
    fn busy_reset_clears_busy_during_unwind() {
        let service = Arc::new(DictationService::new(
            DictationSettings::default(),
            profiles::Overrides::default(),
        ));
        service.busy.store(true, Ordering::SeqCst);

        let service_for_panic = Arc::clone(&service);
        let result = std::panic::catch_unwind(move || {
            let _reset = BusyReset(service_for_panic);
            panic!("simulated pipeline panic");
        });

        assert!(result.is_err());
        assert!(!service.busy.load(Ordering::SeqCst));
    }

    #[test]
    fn suspicious_guard_replaces_profane_decode_with_overlapping_alternate() {
        assert!(should_replace_suspicious_transcript(
            "I want you to be fucked.",
            "I want you to help me construct.",
        ));
    }

    #[test]
    fn suspicious_guard_rejects_unrelated_alternate() {
        assert!(!should_replace_suspicious_transcript(
            "I want you to be fucked.",
            "The quick brown fox.",
        ));
    }

    #[test]
    fn suspicious_guard_rejects_profane_alternate() {
        assert!(!should_replace_suspicious_transcript(
            "I want you to be fucked.",
            "I want you to be fucking serious.",
        ));
    }

    #[test]
    fn every_delivery_verdict_has_a_user_facing_hint() {
        for verdict in [
            "inserted",
            "anchor_mismatch",
            "transcript_region_removed",
            "unverified",
            "blocked",
            "failed",
        ] {
            let hint = delivery_verdict_hint(Some(verdict));
            assert!(!hint.is_empty(), "{verdict} needs a hint");
            assert_ne!(hint, delivery_verdict_hint(None));
        }
    }

    #[test]
    fn verdicts_that_landed_the_text_say_so() {
        assert!(delivery_verdict_hint(Some("inserted")).contains("inserted"));
        assert!(delivery_verdict_hint(Some("anchor_mismatch")).contains("inserted"));
        for verdict in ["transcript_region_removed", "blocked", "failed"] {
            assert!(
                delivery_verdict_hint(Some(verdict)).contains("Copy the transcript"),
                "{verdict} must offer the transcript"
            );
        }
    }

    #[test]
    fn delivery_proceeds_despite_sample_loss_or_device_loss() {
        let lossy = CaptureOutcome {
            sample_loss: 7,
            device_lost: false,
        };
        let lost_device = CaptureOutcome {
            sample_loss: 0,
            device_lost: true,
        };
        assert!(admit_delivery(false, CaptureOutcome::default()).is_ok());
        assert!(admit_delivery(false, lossy).is_ok());
        assert!(admit_delivery(false, lost_device).is_ok());
        assert!(
            admit_delivery(true, lossy).is_err(),
            "a cancel still stops delivery"
        );
    }

    #[test]
    fn the_level_ticker_finishes_on_the_limit_or_a_lost_device_only() {
        // The ticker's condition is `should_end_capture(limit_reached, device_lost)`;
        // sample loss is not an input, so it cannot finish a dictation.
        assert!(!should_end_capture(false, false));
        assert!(should_end_capture(false, true));
        assert!(should_end_capture(true, false));
    }
}
