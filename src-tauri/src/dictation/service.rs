//! The dictation orchestrator: ties hotkey edges to capture, ASR, cleanup,
//! paste, and history.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use sqlx::SqlitePool;
use tauri::{AppHandle, Emitter, Manager};
use tracing::debug;
use tracing::info;
use tracing::warn;

use super::audio_store;
use super::capture_worker::CaptureWorker;
use super::diagnostics::{self, StopReason};
use super::history::{self, Attempt};
use super::profiles::{self, AppProfile};
use super::settings::DictationSettings;
use super::{DictationEvent, DictationState, MIN_HOLD_MS};
use crate::audio::{should_end_capture, speech_gate};
use crate::cleanup::mechanical::{MechanicalCleaner, RawCleaner};
use crate::cleanup::ollama::OllamaCleaner;
use crate::cleanup::{
    CleanupRequest, DictationStyle, DictionaryEntry, Polish, TargetContext, TextCleaner,
};
use crate::paste::{self, TargetApp};
use crate::speech::annotations::strip_dictation_annotations;
use crate::speech::streaming::{self, SherpaStreamingEngine, StreamingSpeechEngine};
use crate::speech::whisper::{DecodePlan, WhisperEngine};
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
/// Seconds of the most recent audio a live preview decodes: one whisper
/// context, so a preview costs a single encoder pass however long the
/// dictation runs. Finals still decode the whole clip.
const PREVIEW_WINDOW_SECS: usize = 30;
const _: () = assert!(PREVIEW_WINDOW_SECS <= 30);

/// The tail of a live snapshot that a preview decodes.
fn preview_window(mut clip: AudioClip) -> AudioClip {
    let window = PREVIEW_WINDOW_SECS * AudioClip::SAMPLE_RATE as usize;
    let start = clip.samples.len().saturating_sub(window);
    clip.samples.drain(..start);
    clip
}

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
    ///
    /// Returns whether this press started a recording. A press while a
    /// dictation is recording or still being delivered is ignored.
    pub fn begin(self: &Arc<Self>, app: &AppHandle) -> bool {
        self.begin_with(app, &mut LiveStart)
    }

    /// The key-down sequence. The microphone starts before anything that waits
    /// on another process: accessibility calls into the target can take
    /// hundreds of milliseconds, and the user starts speaking on key-down.
    fn begin_with<R: tauri::Runtime>(
        self: &Arc<Self>,
        app: &AppHandle<R>,
        start: &mut impl StartSeam<R>,
    ) -> bool {
        if self.is_recording() {
            return false;
        }
        if self
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            // The running pipeline owns the HUD and will report its own
            // outcome there; an error or hide from this press would cover it.
            info!("dictation: key press ignored; the previous dictation is still being delivered");
            return false;
        }
        // Admission remains exclusive until recording_since is published, including failed starts.
        let _admission = BusyReset(Arc::clone(self));
        // A prior streaming dictation's feed ticker must be fully stopped before
        // we reset the shared engine for this one.
        self.join_partial_ticker();
        let settings = self.settings();
        if !start.model_ready(app, &settings) {
            report_start_failure(
                app,
                "Download the selected speech model in Account → Models before dictating.".into(),
            );
            return false;
        }
        self.preview_cancel.store(false, Ordering::SeqCst);
        self.delivery_cancel.store(false, Ordering::SeqCst);
        let front = start.frontmost();
        if let Err(message) = start.start_capture(&self.worker, settings.microphone.clone()) {
            *self.attempt_id.lock().expect("attempt lock") = None;
            report_start_failure(app, message.to_string());
            return false;
        }
        // The hold is measured from the moment the microphone is live, so the
        // target lookup below can never turn a real hold into a graze.
        let gen = self.recording_gen.fetch_add(1, Ordering::SeqCst) + 1;
        *self.recording_since.lock().expect("since lock") = Some(Instant::now());
        // Resolved before the HUD is shown, against the application that was
        // frontmost at key-down, so the pill can never become the target.
        let target = start.resolve_target(front);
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
        emit_state(app, DictationState::Recording, None, None);
        show_hud(app);
        start.start_feedback(self, app, gen, &settings);
        true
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
            let clip = preview_window(clip);
            if let Ok(transcript) = engine.transcribe_preview(
                &clip,
                &options,
                DecodePlan::preview(),
                self.preview_cancel.clone(),
            ) {
                if let Some(text) = preview_text(&transcript.text) {
                    if self.recording_gen.load(Ordering::SeqCst) == generation {
                        let _ = app.emit("dictation:partial", text);
                    }
                }
            }
        }
    }

    /// The Right-Shift tap path (the first half of a double-tap, or a press
    /// too short to dictate): discards an active capture without transcribing.
    ///
    /// It never touches a dictation that is already being delivered — a stray
    /// tap while the words are being transcribed must not lose them.
    pub fn abort_tap_capture<R: tauri::Runtime>(&self, app: &AppHandle<R>) {
        if self.discard_capture(app) == DiscardOutcome::PipelineRunning {
            info!("dictation: tap ignored; the previous dictation is still being delivered");
        }
    }

    /// The pill's ✕: discards an active capture, or cancels the dictation that
    /// is being delivered — its final transcription stops, or delivery stops
    /// before pasting, and the attempt is still written to history.
    pub fn cancel<R: tauri::Runtime>(&self, app: &AppHandle<R>) {
        if self.discard_capture(app) == DiscardOutcome::PipelineRunning {
            self.delivery_cancel.store(true, Ordering::SeqCst);
            info!("dictation: delivery cancelled from the pill");
        }
    }

    fn discard_capture<R: tauri::Runtime>(&self, app: &AppHandle<R>) -> DiscardOutcome {
        if self
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return DiscardOutcome::PipelineRunning;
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
            .is_none()
        {
            return DiscardOutcome::NotRecording;
        }
        self.preview_cancel.store(true, Ordering::SeqCst);
        self.worker.abort();
        // Stop the feed ticker and release the engine for this dictation.
        self.join_partial_ticker();
        *self.active_stream.lock().expect("stream lock") = None;
        emit_state(app, DictationState::Idle, None, None);
        hide_hud_soon(app, 250);
        DiscardOutcome::Discarded
    }

    /// Hotkey up (or toggle off): stop, transcribe, clean, paste.
    ///
    /// This runs on the global-shortcut (UI) thread, so it does the minimum
    /// synchronously — flip state and detect a graze — and pushes the heavy work
    /// (`worker.stop()` drains + downmixes + resamples up to 30s of audio, then
    /// transcription/cleanup/paste) onto a pipeline thread so the key release
    /// returns immediately.
    pub fn finish(self: &Arc<Self>, app: &AppHandle, pool: SqlitePool, reason: StopReason) {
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

        if is_graze(started) {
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

        let released_at = Instant::now();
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
                let expected_ms =
                    recorded_span_ms(started, service.worker.first_audio_at(), released_at);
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
                        record_diagnostics(&app, &service.worker, &attempt, reason, held_for_ms, expected_ms);
                        return;
                    }
                };
                attempt.duration_ms = (clip.duration_secs() * 1000.0) as i64;
                // Both the whisper and the streaming pipeline start below, so
                // this is the one place to stop a clip before ASR.
                if let Some(message) = reject_before_asr(&clip, held_for_ms, &mut attempt) {
                    report_failed_attempt(&app, &pool, &mut attempt, message);
                    record_diagnostics(&app, &service.worker, &attempt, reason, held_for_ms, expected_ms);
                    return;
                }
                // Keep the audio before ASR so a wrong or undelivered transcript
                // (or a crash mid-decode) can be transcribed again later.
                let audio_dir = app.path().app_data_dir().ok().map(|dir| audio_store::dir(&dir));
                if let Some(dir) = &audio_dir {
                    if let Err(error) = audio_store::save(dir, &attempt.id, &clip) {
                        warn!(%error, "dictation: audio could not be kept for re-transcription");
                    }
                }
                let pipeline_result = match stream {
                    Some(engine) => service.run_streaming_pipeline(&app, &pool, clip, &engine, &mut attempt, &target_for_history),
                    None => service.run_pipeline(&app, &pool, clip, &mut attempt, &target_for_history),
                };
                match pipeline_result {
                    Ok(text) => {
                        let completion = completion_for(
                            &attempt.delivery_status,
                            attempt.delivery_verdict.as_deref(),
                            attempt.database_saved,
                            service.worker.limit_reached(),
                            capture.device_lost,
                            diagnostics::missing_audio_ms(
                                expected_ms,
                                u64::try_from(attempt.duration_ms).unwrap_or(0),
                            ),
                        );
                        emit_state(&app, completion.state, completion.message, Some(text));
                        if let Some(delay) = completion.hide_after_ms {
                            hide_hud_soon(&app, delay);
                        }
                    }
                    Err(message) => report_failed_attempt(&app, &pool, &mut attempt, message.to_string()),
                }
                record_diagnostics(&app, &service.worker, &attempt, reason, held_for_ms, expected_ms);
                if let Some(dir) = audio_dir {
                    if let Err(error) = tauri::async_runtime::block_on(audio_store::prune(&dir, &pool)) {
                        warn!(%error, "dictation: stored audio could not be pruned");
                    }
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
            .transcribe_cancellable(
                clip,
                &options,
                DecodePlan::final_pass(),
                self.delivery_cancel.clone(),
            )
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
        let replacement = self
            .transcribe_whisper_with_model(app, alternate_model, &settings.language, clip)
            .ok()
            .and_then(|(alternate, alternate_ms)| {
                suspicious_replacement(&raw, &alternate).map(|text| (text, alternate_ms))
            });
        match replacement {
            Some((alternate, alternate_ms)) => {
                warn!(
                    alternate_model = %alternate_model,
                    "dictation: replaced suspicious ASR output with alternate decode"
                );
                (alternate, asr_ms + alternate_ms)
            }
            None => (raw, asr_ms),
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
        let clean = clean_with(polish, &settings, &request);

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
        let raw = select_transcript(
            None,
            || self.transcribe_whisper(app, &settings, &clip),
            attempt,
            clip.duration_secs(),
            &settings.speech_model,
        )?;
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
        let settings = self.settings();
        let raw = select_transcript(
            Some((raw, streaming_ms)),
            || self.transcribe_whisper(app, &settings, &clip),
            attempt,
            clip.duration_secs(),
            &settings.speech_model,
        )?;
        self.deliver(app, pool, &clip, raw, attempt, target)
    }

    /// Transcribes a dictation's stored audio again and replaces its history
    /// text. Nothing is pasted; the delivery outcome of the original attempt is
    /// left as it was. Blocking: call from a blocking thread.
    pub fn retranscribe(
        &self,
        app: &AppHandle,
        pool: &SqlitePool,
        id: &str,
    ) -> crate::error::AryaResult<String> {
        if self.is_recording() || self.busy.load(Ordering::SeqCst) {
            return Err("Finish the current dictation before re-transcribing.".into());
        }
        let data_dir = app
            .path()
            .app_data_dir()
            .map_err(crate::error::AryaError::from_display)?;
        let audio_dir = audio_store::dir(&data_dir);
        if !audio_store::exists(&audio_dir, id) {
            return Err("The audio for this dictation is no longer stored.".into());
        }
        let clip = audio_store::load(&audio_dir, id)?;
        type Row = (
            i64,
            Option<String>,
            String,
            Option<String>,
            Option<String>,
            i64,
            String,
        );
        let row: Row = tauri::async_runtime::block_on(
            sqlx::query_as(
                "SELECT checkpoint, app_bundle_id, delivery_status, delivery_verdict,
                        delivery_mechanism, duration_ms, strftime('%s', created_at)
                 FROM dictation_history WHERE id = ?1",
            )
            .bind(id)
            .fetch_optional(pool),
        )
        .map_err(crate::error::AryaError::from_display)?
        .ok_or_else(|| crate::error::AryaError::message("dictation not found"))?;

        let settings = self.settings();
        let engine = self.ensure_engine_for_model(app, &settings.speech_model)?;
        let options = TranscribeOptions {
            language: settings.language.clone(),
        };
        let started = Instant::now();
        // A private flag: a cancelled live dictation must not abort this decode.
        let transcript = engine
            .transcribe_cancellable(
                &clip,
                &options,
                DecodePlan::final_pass(),
                Arc::new(AtomicBool::new(false)),
            )
            .map_err(crate::error::AryaError::from_display)?;
        let asr_ms = started.elapsed().as_millis() as i64;
        let DictatedText::Speech(raw) = dictated_text(&transcript.text) else {
            return Err("No speech was recognized in this recording.".into());
        };

        let dictionary = fetch_dictionary_blocking(pool).unwrap_or_default();
        let profile = self.resolve_for(row.1.as_deref());
        let request = CleanupRequest {
            raw: raw.clone(),
            style: profile.style,
            tone: settings.tone,
            context: if paste::is_email_app(row.1.as_deref()) {
                TargetContext::Email
            } else {
                TargetContext::Generic
            },
            dictionary,
            surroundings: None,
        };
        let clean = clean_with(profile.polish, &settings, &request);

        let mut attempt = Attempt::new(row.1.clone());
        attempt.id = id.to_string();
        attempt.checkpoint = row.0;
        attempt.raw_text = raw;
        attempt.clean_text = clean.clone();
        attempt.delivery_status = row.2;
        attempt.delivery_verdict = row.3;
        attempt.delivery_mechanism = row.4;
        attempt.duration_ms = row.5;
        attempt.asr_ms = asr_ms;
        attempt.created_at = row.6;
        save_attempt(app, pool, &mut attempt)?;
        Ok(clean)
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
                    let limit_reached = service.worker.limit_reached();
                    if should_end_capture(limit_reached, service.worker.device_lost()) {
                        if let Some(state) = app.try_state::<Arc<Mutex<super::keytap::TapState>>>()
                        {
                            if let Ok(mut state) = state.lock() {
                                state.reset();
                            }
                        }
                        let _ = app.emit("dictation:hands-free", false);
                        if let Some(pool) = app.try_state::<SqlitePool>() {
                            let reason = if limit_reached {
                                StopReason::LimitReached
                            } else {
                                StopReason::MicrophoneLost
                            };
                            service.finish(&app, pool.inner().clone(), reason);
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

/// The steps of `begin` that reach outside the service: the model check, the
/// microphone, the target application and the live feedback threads. The
/// order they run in is `begin_with`'s; tests substitute recording fakes.
trait StartSeam<R: tauri::Runtime> {
    fn model_ready(&mut self, app: &AppHandle<R>, settings: &DictationSettings) -> bool;
    /// Cheap identity of the frontmost application (no accessibility call).
    fn frontmost(&mut self) -> paste::FrontmostApp;
    fn start_capture(
        &mut self,
        worker: &CaptureWorker,
        microphone: Option<String>,
    ) -> crate::error::AryaResult<()>;
    /// Accessibility lookup of the focused element and caret surroundings.
    fn resolve_target(&mut self, front: paste::FrontmostApp) -> TargetApp;
    fn start_feedback(
        &mut self,
        service: &Arc<DictationService>,
        app: &AppHandle<R>,
        generation: u64,
        settings: &DictationSettings,
    );
}

/// The production [`StartSeam`].
struct LiveStart;

impl StartSeam<tauri::Wry> for LiveStart {
    fn model_ready(&mut self, app: &AppHandle, settings: &DictationSettings) -> bool {
        let installed = app
            .path()
            .app_data_dir()
            .ok()
            .and_then(|dir| {
                models::find(&settings.speech_model)
                    .map(|spec| dir.join("models").join(spec.file_name).exists())
            })
            .unwrap_or(false);
        installed || settings.streaming && streaming::current().is_some()
    }

    fn frontmost(&mut self) -> paste::FrontmostApp {
        paste::frontmost_identity()
    }

    fn start_capture(
        &mut self,
        worker: &CaptureWorker,
        microphone: Option<String>,
    ) -> crate::error::AryaResult<()> {
        worker.start(microphone)
    }

    fn resolve_target(&mut self, front: paste::FrontmostApp) -> TargetApp {
        paste::resolve_target(front)
    }

    fn start_feedback(
        &mut self,
        service: &Arc<DictationService>,
        app: &AppHandle,
        generation: u64,
        settings: &DictationSettings,
    ) {
        service.spawn_level_ticker(app.clone(), generation);
        service.spawn_partials(app, generation, settings);
    }
}

/// What a cancel request found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiscardOutcome {
    /// A recording was discarded.
    Discarded,
    /// Nothing was recording.
    NotRecording,
    /// A dictation is being transcribed or delivered.
    PipelineRunning,
}

/// A hold shorter than [`MIN_HOLD_MS`], measured from when the microphone went
/// live, is a graze and is discarded silently.
fn is_graze(started: Instant) -> bool {
    started.elapsed().as_millis() < MIN_HOLD_MS
}

/// Hold time the recording must miss before the user is told: well above the
/// capture's start-up and scheduling jitter, well below a lost sentence.
const MISSING_AUDIO_NOTICE_MS: u64 = 1_000;

/// How a dictation that produced text is reported in the HUD.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Completion {
    state: DictationState,
    message: Option<String>,
    /// `None` keeps the notice up until the user acknowledges it.
    hide_after_ms: Option<u64>,
}

/// Decides the HUD's final state for a pipeline that returned text.
///
/// Text that was inserted, or very likely inserted but not observable
/// (`unverified`, `anchor_mismatch`), finishes like a success: a red notice
/// for words that landed would make the user paste them twice. History keeps
/// the precise verdict. Real problems — a delivery that failed, a write that
/// only reached local recovery, a capture cut short — stay up as errors until
/// acknowledged.
fn completion_for(
    delivery_status: &str,
    delivery_verdict: Option<&str>,
    database_saved: bool,
    limit_reached: bool,
    device_lost: bool,
    missing_audio_ms: u64,
) -> Completion {
    let error = |message: String| Completion {
        state: DictationState::Error,
        message: Some(message),
        hide_after_ms: None,
    };
    let confirmed = delivery_status == "confirmed";
    if !database_saved {
        return error(
            "Text saved to local recovery. History is temporarily unavailable and will retry. Check the target before pasting again.".into(),
        );
    }
    if limit_reached {
        return error(if confirmed {
            "Recording reached its limit and stopped. Captured text was saved and inserted. Start a new dictation to continue.".into()
        } else {
            format!(
                "Recording reached its limit and stopped. {}",
                delivery_verdict_hint(delivery_verdict)
            )
        });
    }
    if device_lost {
        return error(if confirmed {
            "The microphone stopped during recording. Captured text was saved and inserted.".into()
        } else {
            format!(
                "The microphone stopped during recording. {}",
                delivery_verdict_hint(delivery_verdict)
            )
        });
    }
    if missing_audio_ms >= MISSING_AUDIO_NOTICE_MS {
        let seconds = (missing_audio_ms + 500) / 1000;
        let lead = format!(
            "About {seconds} s of what you said was not recorded, so the text may be missing words."
        );
        return error(if confirmed {
            format!("{lead} Captured text was saved and inserted.")
        } else {
            format!("{lead} {}", delivery_verdict_hint(delivery_verdict))
        });
    }
    if confirmed || matches!(delivery_verdict, Some("unverified" | "anchor_mismatch")) {
        return Completion {
            state: DictationState::Idle,
            message: None,
            hide_after_ms: Some(900),
        };
    }
    error(delivery_verdict_hint(delivery_verdict).to_string())
}

/// Appends this dictation's stop facts to the diagnostics file. Best effort:
/// a diagnostics write never affects the dictation itself.
fn record_diagnostics(
    app: &AppHandle,
    worker: &CaptureWorker,
    attempt: &Attempt,
    reason: StopReason,
    held_ms: u128,
    expected_ms: u64,
) {
    let capture = CaptureFacts {
        lost_blocks: worker.sample_loss_count(),
        microphone_lost: worker.device_lost(),
        limit_reached: worker.limit_reached(),
    };
    let record = diagnostics_record(attempt, capture, reason, held_ms, expected_ms);
    info!(
        attempt_id = %record.attempt_id,
        stop_reason = ?reason,
        held_ms = record.held_ms,
        captured_ms = record.captured_ms,
        expected_ms = record.expected_ms,
        missing_ms = diagnostics::missing_audio_ms(record.expected_ms, record.captured_ms),
        lost_blocks = record.lost_blocks,
        "dictation: stopped"
    );
    let Ok(dir) = app.path().app_data_dir() else {
        return;
    };
    if let Err(error) = diagnostics::append(&dir, &record) {
        warn!(%error, "dictation: diagnostics could not be written");
    }
}

/// How much audio a recording should hold: from the device's first audio (or,
/// if none ever arrived, the moment the microphone went live) until the stop.
fn recorded_span_ms(started: Instant, first_audio: Option<Instant>, released: Instant) -> u64 {
    let from = first_audio.filter(|at| *at >= started).unwrap_or(started);
    u64::try_from(released.saturating_duration_since(from).as_millis()).unwrap_or(u64::MAX)
}

/// What the capture worker reports about a finished recording.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CaptureFacts {
    lost_blocks: u64,
    microphone_lost: bool,
    limit_reached: bool,
}

/// The diagnostics record for a finished attempt; `captured_ms` is the length
/// of the clip the attempt was transcribed from (zero if capture failed).
fn diagnostics_record(
    attempt: &Attempt,
    capture: CaptureFacts,
    reason: StopReason,
    held_ms: u128,
    expected_ms: u64,
) -> diagnostics::DictationRecord {
    diagnostics::DictationRecord {
        attempt_id: attempt.id.clone(),
        stop_reason: reason,
        held_ms: u64::try_from(held_ms).unwrap_or(u64::MAX),
        expected_ms,
        captured_ms: u64::try_from(attempt.duration_ms).unwrap_or(0),
        lost_blocks: capture.lost_blocks,
        microphone_lost: capture.microphone_lost,
        limit_reached: capture.limit_reached,
        delivery_status: attempt.delivery_status.clone(),
        delivery_verdict: attempt.delivery_verdict.clone(),
        delivery_mechanism: attempt.delivery_mechanism.clone(),
        app_bundle_id: attempt.app_bundle_id.clone(),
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
    #[cfg(test)]
    hud_test_log::record("show");
    HUD_EPOCH.fetch_add(1, Ordering::SeqCst);
    if let Some(hud) = app.get_webview_window("hud") {
        let _ = hud.set_always_on_top(true);
        let _ = hud.show();
    }
}

fn hide_hud_soon<R: tauri::Runtime>(app: &AppHandle<R>, delay_ms: u64) {
    #[cfg(test)]
    hud_test_log::record("hide");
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

/// Per-thread record of HUD show/hide requests. Tests run in parallel and
/// HUD_EPOCH is shared by all of them; these entry points act on the calling
/// thread, so a thread-local log observes one test's HUD calls without races.
#[cfg(test)]
mod hud_test_log {
    use std::cell::RefCell;

    thread_local! {
        static CALLS: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn record(call: &'static str) {
        CALLS.with(|calls| calls.borrow_mut().push(call));
    }

    /// Returns and clears this thread's calls.
    pub(super) fn take() -> Vec<&'static str> {
        CALLS.with(|calls| std::mem::take(&mut *calls.borrow_mut()))
    }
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
        Some("on_clipboard") => "A key was still held, so Arya did not paste. The text is on your clipboard: press ⌘V in the original field.",
        Some("failed") => "The text could not be delivered to the target. Copy the transcript below.",
        _ => "Saved in history. Check the target before pasting again; insertion could not be confirmed.",
    }
}

/// Runs the cleanup engine the polish level selects.
fn clean_with(polish: Polish, settings: &DictationSettings, request: &CleanupRequest) -> String {
    match polish {
        Polish::Raw => RawCleaner.clean(request),
        Polish::Clean => MechanicalCleaner.clean(request),
        Polish::Polished => match settings.cleanup_model.as_deref() {
            Some(model) => OllamaCleaner::new(
                settings.ollama_url.clone(),
                model,
                std::time::Duration::from_secs(20),
            )
            .clean(request),
            // Polished needs a configured local model; without one, fall
            // back to deterministic cleanup rather than silently no-op.
            None => MechanicalCleaner.clean(request),
        },
    }
}

/// The HUD message and history error for a near-silent clip.
const NO_SPEECH_MESSAGE: &str = "No speech detected";

/// Why a stopped clip must not reach ASR, if it must not; records the
/// attempt's placeholder text for history.
fn reject_before_asr(clip: &AudioClip, held_ms: u128, attempt: &mut Attempt) -> Option<String> {
    let secs = clip.duration_secs();
    // The 0.3s floor used to drop silently — users with working
    // live partials but vanishing output had no way to tell that the
    // dictation was rejected at the end. Surface it as an Error so
    // they understand why no text appeared (the live preview words
    // came from the streaming engine feeding, not from a finalized
    // transcript), and record the attempt in history so they can
    // see the row.
    if secs < 0.3 {
        warn!(
            duration_secs = secs,
            held_ms, "dictation: clip dropped — less than 0.3s after worker.stop"
        );
        attempt.clean_text = format!("(very short — {:.2}s of audio)", secs);
        return Some("Nothing recognized — hold the key while speaking".into());
    }
    // whisper hallucinates text ("Thank you.") from silence; never paste that.
    if speech_gate::is_near_silent(clip) {
        warn!(
            duration_secs = secs,
            held_ms, "dictation: no speech in the clip; skipping ASR"
        );
        attempt.clean_text = "(no speech detected)".into();
        return Some(NO_SPEECH_MESSAGE.into());
    }
    None
}

/// A dictation transcript with whisper's non-speech annotations removed.
#[derive(Debug, PartialEq)]
enum DictatedText {
    Speech(String),
    /// The decode held only annotations (e.g. "[BLANK_AUDIO]"): whisper heard no speech.
    AnnotationsOnly {
        removed: String,
    },
    Empty,
}

fn dictated_text(transcript: &str) -> DictatedText {
    let transcript = transcript.trim();
    let text = strip_dictation_annotations(transcript);
    if !text.is_empty() {
        DictatedText::Speech(text)
    } else if transcript.is_empty() {
        DictatedText::Empty
    } else {
        DictatedText::AnnotationsOnly {
            removed: transcript.to_string(),
        }
    }
}

/// The text a whisper live preview shows, if any.
fn preview_text(transcript: &str) -> Option<String> {
    match dictated_text(transcript) {
        DictatedText::Speech(text) => Some(text),
        DictatedText::AnnotationsOnly { .. } | DictatedText::Empty => None,
    }
}

const NOTHING_RECOGNIZED_MESSAGE: &str = "nothing recognized — is the microphone picking up audio?";

/// The transcript a finished dictation delivers: the streaming final when the
/// streaming backend ran and produced text, else whisper's final (decoded
/// lazily). `Err` carries the failure message and means nothing is delivered;
/// `attempt.asr_ms` records the time of the transcript chosen.
fn select_transcript(
    streaming: Option<(String, i64)>,
    whisper: impl FnOnce() -> crate::error::AryaResult<(String, i64)>,
    attempt: &mut Attempt,
    clip_secs: f64,
    model: &str,
) -> crate::error::AryaResult<String> {
    let streamed = streaming.is_some();
    if let Some((raw, streaming_ms)) = streaming {
        match dictated_text(&raw) {
            DictatedText::Speech(text) => {
                attempt.asr_ms = streaming_ms;
                return Ok(text);
            }
            DictatedText::AnnotationsOnly { removed } => warn!(
                duration_secs = clip_secs,
                %removed,
                "dictation: streaming final held only non-speech annotations, falling back to whisper"
            ),
            // Streaming produced nothing (silence or a transient) — fall back to the
            // proven whisper path. This used to silently swallow a recognized-failure
            // that both engines returned empty; log it so the empty history row has
            // something to correlate with.
            DictatedText::Empty => warn!(
                duration_secs = clip_secs,
                "dictation: streaming engine returned empty, falling back to whisper"
            ),
        }
    }
    let (raw, asr_ms) = whisper()?;
    match dictated_text(&raw) {
        DictatedText::Speech(text) => {
            attempt.asr_ms = asr_ms;
            Ok(text)
        }
        // whisper labels noise it cannot transcribe; that is no speech, like the gate's verdict.
        DictatedText::AnnotationsOnly { removed } => {
            warn!(
                duration_secs = clip_secs,
                model = %model,
                %removed,
                "dictation: whisper heard only non-speech annotations"
            );
            attempt.clean_text = "(no speech detected)".into();
            Err(NO_SPEECH_MESSAGE.into())
        }
        DictatedText::Empty => {
            if streamed {
                warn!(
                    duration_secs = clip_secs,
                    model = %model,
                    "dictation: both streaming and whisper returned empty"
                );
            } else {
                warn!(
                    duration_secs = clip_secs,
                    model = %model,
                    "dictation: whisper returned an empty transcript"
                );
            }
            Err(NOTHING_RECOGNIZED_MESSAGE.into())
        }
    }
}

fn report_failed_attempt(
    app: &AppHandle,
    pool: &SqlitePool,
    attempt: &mut Attempt,
    message: String,
) {
    let message = record_failure(attempt, message);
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

/// Records a failure on the attempt and returns the message the HUD starts with.
fn record_failure(attempt: &mut Attempt, message: String) -> String {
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
    message
}

/// The alternate decode that replaces a suspicious primary transcript, if it should.
/// The alternate is stripped first, so an annotation-only alternate never wins.
fn suspicious_replacement(primary: &str, alternate: &str) -> Option<String> {
    let alternate = strip_dictation_annotations(alternate);
    should_replace_suspicious_transcript(primary, &alternate).then_some(alternate)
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

    use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};
    use tauri::Listener;

    /// Held by every test that reads or bumps HUD_EPOCH (directly or through
    /// `show_hud`), so an observation of it cannot race another test.
    static HUD_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn hud_lock() -> std::sync::MutexGuard<'static, ()> {
        HUD_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn mock_app() -> tauri::App<MockRuntime> {
        mock_builder().build(mock_context(noop_assets())).unwrap()
    }

    fn new_service() -> Arc<DictationService> {
        Arc::new(DictationService::new(
            DictationSettings::default(),
            profiles::Overrides::default(),
        ))
    }

    /// Collects the payloads of `event` emitted on `app`.
    fn collect(app: &tauri::App<MockRuntime>, event: &str) -> Arc<Mutex<Vec<serde_json::Value>>> {
        let events = Arc::new(Mutex::new(Vec::new()));
        let received = events.clone();
        app.listen(event, move |event| {
            received
                .lock()
                .unwrap()
                .push(serde_json::from_str::<serde_json::Value>(event.payload()).unwrap());
        });
        events
    }

    /// Records each `begin` step in the same thread-local log as the HUD calls,
    /// so one list shows the full order.
    struct FakeStart {
        service: Arc<DictationService>,
        model_ready: bool,
        mic: Result<(), &'static str>,
        resolve_delay: std::time::Duration,
        recording_when_resolved: Option<bool>,
    }

    impl FakeStart {
        fn new(service: &Arc<DictationService>) -> Self {
            Self {
                service: Arc::clone(service),
                model_ready: true,
                mic: Ok(()),
                resolve_delay: std::time::Duration::ZERO,
                recording_when_resolved: None,
            }
        }
    }

    impl StartSeam<MockRuntime> for FakeStart {
        fn model_ready(&mut self, _: &AppHandle<MockRuntime>, _: &DictationSettings) -> bool {
            hud_test_log::record("model_ready");
            self.model_ready
        }

        fn frontmost(&mut self) -> paste::FrontmostApp {
            hud_test_log::record("frontmost");
            let mut front = paste::FrontmostApp::default();
            front.bundle_id = Some("com.example.editor".into());
            front.name = Some("Editor".into());
            front
        }

        fn start_capture(
            &mut self,
            _: &CaptureWorker,
            _: Option<String>,
        ) -> crate::error::AryaResult<()> {
            hud_test_log::record("start_capture");
            self.mic.map_err(Into::into)
        }

        fn resolve_target(&mut self, front: paste::FrontmostApp) -> TargetApp {
            hud_test_log::record("resolve_target");
            self.recording_when_resolved = Some(self.service.is_recording());
            std::thread::sleep(self.resolve_delay);
            let mut target = TargetApp::default();
            target.bundle_id = front.bundle_id;
            target.name = front.name;
            target
        }

        fn start_feedback(
            &mut self,
            _: &Arc<DictationService>,
            _: &AppHandle<MockRuntime>,
            _: u64,
            _: &DictationSettings,
        ) {
            hud_test_log::record("start_feedback");
        }
    }

    #[test]
    fn begin_starts_the_microphone_before_resolving_the_target() {
        let _hud = hud_lock();
        hud_test_log::take();
        let app = mock_app();
        let states = collect(&app, "dictation:state");
        let targets = collect(&app, "dictation:target");
        let service = new_service();
        let mut start = FakeStart::new(&service);

        assert!(service.begin_with(app.handle(), &mut start));

        assert_eq!(
            hud_test_log::take(),
            [
                "model_ready",
                "frontmost",
                "start_capture",
                "resolve_target",
                "show",
                "start_feedback"
            ]
        );
        assert_eq!(
            start.recording_when_resolved,
            Some(true),
            "the hold must be stamped before the target lookup"
        );
        let states = states.lock().unwrap();
        assert_eq!(states.len(), 1);
        assert_eq!(states[0]["state"], "recording");
        let targets = targets.lock().unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0]["bundleId"], "com.example.editor");
        assert!(service.attempt_id.lock().unwrap().is_some());
        assert_eq!(
            service
                .target_app
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|t| t.bundle_id.clone())
                .as_deref(),
            Some("com.example.editor")
        );
        assert!(!service.busy.load(Ordering::SeqCst));
    }

    #[test]
    fn a_slow_target_lookup_does_not_turn_a_hold_into_a_graze() {
        let _hud = hud_lock();
        let app = mock_app();
        let service = new_service();
        let mut start = FakeStart::new(&service);
        start.resolve_delay = std::time::Duration::from_millis(300);
        let key_down = Instant::now();

        assert!(service.begin_with(app.handle(), &mut start));
        hud_test_log::take();

        // The key went up 250 ms after key-down — a real hold (> MIN_HOLD_MS) —
        // and its release is handled only now, after the 300 ms lookup.
        assert!(key_down.elapsed().as_millis() >= 300);
        let started = service.recording_since.lock().unwrap().unwrap();
        assert!(
            !is_graze(started),
            "a 250 ms hold was measured as {} ms",
            started.elapsed().as_millis()
        );
    }

    #[test]
    fn a_failed_microphone_start_reports_and_leaves_no_attempt_or_target() {
        let _hud = hud_lock();
        hud_test_log::take();
        let app = mock_app();
        let states = collect(&app, "dictation:state");
        let service = new_service();
        *service.attempt_id.lock().unwrap() = Some("stale".into());
        let mut start = FakeStart::new(&service);
        start.mic = Err("Microphone unavailable");

        assert!(!service.begin_with(app.handle(), &mut start));

        assert_eq!(
            hud_test_log::take(),
            ["model_ready", "frontmost", "start_capture", "show"]
        );
        assert!(service.attempt_id.lock().unwrap().is_none());
        assert!(service.target_app.lock().unwrap().is_none());
        assert!(!service.is_recording());
        assert!(!service.busy.load(Ordering::SeqCst));
        let states = states.lock().unwrap();
        assert_eq!(states.len(), 1);
        assert_eq!(states[0]["state"], "error");
        assert_eq!(states[0]["message"], "Microphone unavailable");
    }

    #[test]
    fn a_press_while_a_dictation_is_delivered_leaves_its_hud_alone() {
        let app = mock_app();
        let states = collect(&app, "dictation:state");
        let service = new_service();
        service.busy.store(true, Ordering::SeqCst);
        let mut start = FakeStart::new(&service);
        hud_test_log::take();

        assert!(!service.begin_with(app.handle(), &mut start));

        assert!(
            hud_test_log::take().is_empty(),
            "no show, no hide and no start step"
        );
        assert!(
            states.lock().unwrap().is_empty(),
            "no dictation:state event"
        );
        assert!(
            service.busy.load(Ordering::SeqCst),
            "the running pipeline keeps ownership"
        );
    }

    #[test]
    fn a_press_while_recording_is_a_no_op() {
        let app = mock_app();
        let states = collect(&app, "dictation:state");
        let service = new_service();
        *service.recording_since.lock().unwrap() = Some(Instant::now());
        let mut start = FakeStart::new(&service);
        hud_test_log::take();

        assert!(!service.begin_with(app.handle(), &mut start));

        assert!(hud_test_log::take().is_empty());
        assert!(states.lock().unwrap().is_empty());
        assert!(service.is_recording());
    }

    #[test]
    fn a_tap_while_a_dictation_is_delivered_does_not_cancel_it() {
        let app = mock_app();
        let states = collect(&app, "dictation:state");
        let service = new_service();
        service.busy.store(true, Ordering::SeqCst);
        hud_test_log::take();

        service.abort_tap_capture(app.handle());

        assert!(!service.delivery_cancel.load(Ordering::SeqCst));
        assert!(states.lock().unwrap().is_empty());
        assert!(hud_test_log::take().is_empty());
        assert!(service.busy.load(Ordering::SeqCst));
        assert!(admit_delivery(
            service.delivery_cancel.load(Ordering::SeqCst),
            CaptureOutcome::default()
        )
        .is_ok());
    }

    /// The Right-Shift gesture effects, carried out by the real service on a
    /// mock app (the live adapter differs only in using `begin`/`finish`).
    struct ServiceControls<'a> {
        app: &'a tauri::App<MockRuntime>,
        service: Arc<DictationService>,
        start: std::cell::RefCell<FakeStart>,
        finished: std::cell::Cell<u32>,
    }

    impl crate::dictation::keytap::GestureControls for ServiceControls<'_> {
        fn begin(&self) -> bool {
            self.service
                .begin_with(self.app.handle(), &mut *self.start.borrow_mut())
        }
        fn is_recording(&self) -> bool {
            self.service.is_recording()
        }
        fn abort_tap(&self) {
            self.service.abort_tap_capture(self.app.handle());
        }
        fn finish(&self, _reason: StopReason) {
            self.finished.set(self.finished.get() + 1);
        }
        fn announce_hands_free(&self, on: bool) {
            let _ = self.app.emit("dictation:hands-free", on);
        }
    }

    #[test]
    fn taps_and_double_taps_while_a_dictation_is_delivered_change_nothing() {
        use crate::dictation::keytap::{perform, TapMode, TapState};

        let _hud = hud_lock();
        let app = mock_app();
        let states = collect(&app, "dictation:state");
        let hands_free = collect(&app, "dictation:hands-free");
        let service = new_service();
        service.busy.store(true, Ordering::SeqCst);
        let controls = ServiceControls {
            app: &app,
            service: Arc::clone(&service),
            start: std::cell::RefCell::new(FakeStart::new(&service)),
            finished: std::cell::Cell::new(0),
        };
        let gesture = Mutex::new(TapState::default());
        let shift = |down: bool, at_ms: u64, t0: Instant| {
            let action = gesture
                .lock()
                .unwrap()
                .on_event(down, t0 + std::time::Duration::from_millis(at_ms));
            perform(&controls, &gesture, action);
        };
        hud_test_log::take();
        let t0 = Instant::now();

        // A tap, then a double-tap, while the pipeline is still delivering.
        for (down, at) in [
            (true, 0),
            (false, 80),
            (true, 1000),
            (false, 1080),
            (true, 1250),
            (false, 1300),
        ] {
            shift(down, at, t0);
        }

        assert!(states.lock().unwrap().is_empty(), "no dictation:state");
        assert!(hands_free.lock().unwrap().is_empty(), "no hands-free event");
        assert!(hud_test_log::take().is_empty(), "no HUD call or start step");
        assert!(!service.delivery_cancel.load(Ordering::SeqCst));
        assert!(service.busy.load(Ordering::SeqCst));
        assert_eq!(controls.finished.get(), 0);
        assert_eq!(gesture.lock().unwrap().mode, TapMode::Idle);

        // The pipeline finishes: the next press is a normal push-to-talk.
        service.busy.store(false, Ordering::SeqCst);
        shift(true, 1500, t0);
        assert!(service.is_recording());
        assert_eq!(gesture.lock().unwrap().mode, TapMode::Holding);
        assert_eq!(states.lock().unwrap()[0]["state"], "recording");
        assert!(hands_free.lock().unwrap().is_empty());

        service.abort_tap_capture(app.handle());
        hud_test_log::take();
    }

    #[test]
    fn a_tap_while_recording_discards_the_capture_silently() {
        let _hud = hud_lock();
        let app = mock_app();
        let states = collect(&app, "dictation:state");
        let service = new_service();
        *service.recording_since.lock().unwrap() = Some(Instant::now());
        hud_test_log::take();

        service.abort_tap_capture(app.handle());

        assert!(!service.is_recording());
        assert!(!service.busy.load(Ordering::SeqCst));
        assert!(service.active_stream.lock().unwrap().is_none());
        assert!(service.partial_handle.lock().unwrap().is_none());
        assert_eq!(hud_test_log::take(), ["hide"]);
        {
            let states = states.lock().unwrap();
            assert_eq!(states.len(), 1);
            assert_eq!(states[0]["state"], "idle");
            assert!(states[0]["message"].is_null());
            assert!(states[0]["text"].is_null());
        }
        // busy was released: the next press starts a recording.
        assert!(service.begin_with(app.handle(), &mut FakeStart::new(&service)));
        hud_test_log::take();
    }

    #[test]
    fn the_pill_cancel_discards_a_recording() {
        let app = mock_app();
        let states = collect(&app, "dictation:state");
        let service = new_service();
        *service.recording_since.lock().unwrap() = Some(Instant::now());
        hud_test_log::take();

        service.cancel(app.handle());

        assert!(!service.is_recording());
        assert!(!service.busy.load(Ordering::SeqCst));
        assert_eq!(hud_test_log::take(), ["hide"]);
        let states = states.lock().unwrap();
        assert_eq!(states.len(), 1);
        assert_eq!(states[0]["state"], "idle");
    }

    #[test]
    fn the_pill_cancel_stops_a_dictation_that_is_being_delivered() {
        let app = mock_app();
        let states = collect(&app, "dictation:state");
        let service = new_service();
        service.busy.store(true, Ordering::SeqCst);
        hud_test_log::take();

        service.cancel(app.handle());

        // The same flag is handed to the final transcription
        // (transcribe_cancellable) and checked by deliver() before pasting.
        assert!(service.delivery_cancel.load(Ordering::SeqCst));
        assert!(admit_delivery(
            service.delivery_cancel.load(Ordering::SeqCst),
            CaptureOutcome::default()
        )
        .is_err());
        assert!(
            states.lock().unwrap().is_empty(),
            "the pipeline reports the cancel"
        );
        assert!(hud_test_log::take().is_empty());
    }

    fn idle_after(ms: u64) -> Completion {
        Completion {
            state: DictationState::Idle,
            message: None,
            hide_after_ms: Some(ms),
        }
    }

    fn error_notice(message: &str) -> Completion {
        Completion {
            state: DictationState::Error,
            message: Some(message.into()),
            hide_after_ms: None,
        }
    }

    #[test]
    fn deliveries_that_landed_or_likely_landed_finish_without_an_error() {
        for (status, verdict) in [
            ("confirmed", "inserted"),
            ("unconfirmed", "unverified"),
            ("unconfirmed", "anchor_mismatch"),
        ] {
            assert_eq!(
                completion_for(status, Some(verdict), true, false, false, 0),
                idle_after(900),
                "{verdict}"
            );
        }
        // In-app editor without an acknowledgement in time: unverified, no mechanism.
        let report = paste::DeliveryReport {
            verdict: paste::DeliveryVerdict::Unverified,
            mechanism: None,
        };
        assert_eq!(
            completion_for(
                report.verdict.status(),
                Some(report.verdict.as_str()),
                true,
                false,
                false,
                0
            ),
            idle_after(900)
        );
    }

    #[test]
    fn real_delivery_problems_stay_up_as_errors() {
        for verdict in ["failed", "blocked", "transcript_region_removed"] {
            assert_eq!(
                completion_for("failed", Some(verdict), true, false, false, 0),
                error_notice(delivery_verdict_hint(Some(verdict))),
                "{verdict}"
            );
        }
        let recovery = "Text saved to local recovery. History is temporarily unavailable and will retry. Check the target before pasting again.";
        for (status, verdict) in [
            ("confirmed", "inserted"),
            ("unconfirmed", "unverified"),
            ("failed", "failed"),
        ] {
            assert_eq!(
                completion_for(status, Some(verdict), false, false, false, 0),
                error_notice(recovery),
                "{verdict} reached only local recovery"
            );
        }
        assert_eq!(
            completion_for("confirmed", Some("inserted"), true, true, false, 0),
            error_notice("Recording reached its limit and stopped. Captured text was saved and inserted. Start a new dictation to continue.")
        );
        for (status, verdict) in [("unconfirmed", "unverified"), ("failed", "failed")] {
            assert_eq!(
                completion_for(status, Some(verdict), true, true, false, 0),
                error_notice(&format!(
                    "Recording reached its limit and stopped. {}",
                    delivery_verdict_hint(Some(verdict))
                ))
            );
        }
    }

    #[test]
    fn speech_the_recording_did_not_capture_is_reported() {
        // Twenty seconds of a one-minute hold never reached the recording:
        // the user must learn that the text is incomplete.
        assert_eq!(
            completion_for("confirmed", Some("inserted"), true, false, false, 20_000),
            error_notice(
                "About 20 s of what you said was not recorded, so the text may be missing words. Captured text was saved and inserted."
            )
        );
        for (status, verdict) in [("unconfirmed", "unverified"), ("failed", "failed")] {
            assert_eq!(
                completion_for(status, Some(verdict), true, false, false, 4_400),
                error_notice(&format!(
                    "About 4 s of what you said was not recorded, so the text may be missing words. {}",
                    delivery_verdict_hint(Some(verdict))
                ))
            );
        }
        // Normal capture jitter is not a loss.
        assert_eq!(
            completion_for("confirmed", Some("inserted"), true, false, false, 600),
            idle_after(900)
        );
        // A stop with its own explanation keeps it.
        assert_eq!(
            completion_for("confirmed", Some("inserted"), true, true, false, 30_000),
            error_notice("Recording reached its limit and stopped. Captured text was saved and inserted. Start a new dictation to continue.")
        );
    }

    #[test]
    fn a_microphone_lost_mid_dictation_is_reported_with_the_delivery_outcome() {
        assert_eq!(
            completion_for("confirmed", Some("inserted"), true, false, true, 0),
            error_notice(
                "The microphone stopped during recording. Captured text was saved and inserted."
            )
        );
        for (status, verdict) in [("unconfirmed", "unverified"), ("failed", "failed")] {
            let completion = completion_for(status, Some(verdict), true, false, true, 0);
            assert_eq!(
                completion,
                error_notice(&format!(
                    "The microphone stopped during recording. {}",
                    delivery_verdict_hint(Some(verdict))
                ))
            );
            assert!(completion
                .message
                .unwrap()
                .starts_with("The microphone stopped during recording."));
        }
    }

    #[test]
    fn failed_start_invalidates_old_notice_and_emits_no_prior_text() {
        let _hud = hud_lock();
        let app = mock_app();
        let _hud_window = tauri::WebviewWindowBuilder::new(&app, "hud", Default::default())
            .build()
            .unwrap();
        // MockRuntime's visibility methods are no-ops and is_visible always
        // returns true. This test covers notice ownership and event payload;
        // native visibility requires a separate running-app check.
        let prior_epoch = HUD_EPOCH.load(Ordering::SeqCst);
        let events = collect(&app, "dictation:state");
        report_start_failure(app.handle(), "Microphone unavailable".into());
        assert!(HUD_EPOCH.load(Ordering::SeqCst) > prior_epoch);
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["state"], "error");
        assert_eq!(events[0]["message"], "Microphone unavailable");
        assert!(events[0]["text"].is_null());
    }

    fn clip_of_secs(secs: usize) -> AudioClip {
        let rate = AudioClip::SAMPLE_RATE as usize;
        // Each sample records its own second so the kept range is checkable.
        AudioClip {
            samples: (0..secs * rate).map(|i| (i / rate) as f32).collect(),
        }
    }

    #[test]
    fn a_long_preview_decodes_only_the_most_recent_window() {
        let window = preview_window(clip_of_secs(45));
        assert_eq!(window.duration_secs(), PREVIEW_WINDOW_SECS as f64);
        assert_eq!(window.samples.first(), Some(&15.0));
        assert_eq!(window.samples.last(), Some(&44.0));
    }

    #[test]
    fn a_short_preview_decodes_everything() {
        let clip = clip_of_secs(10);
        let window = preview_window(clip.clone());
        assert_eq!(window.samples, clip.samples);
    }

    fn noise_clip(secs: f64, rms: f32) -> AudioClip {
        let len = (secs * AudioClip::SAMPLE_RATE as f64) as usize;
        // A square wave has RMS equal to its amplitude.
        AudioClip {
            samples: (0..len)
                .map(|i| if i % 2 == 0 { rms } else { -rms })
                .collect(),
        }
    }

    #[test]
    fn a_silent_clip_is_reported_as_no_speech_without_asr() {
        let mut attempt = Attempt::new(Some("com.example.editor".into()));
        let clip = noise_clip(2.0, 0.0003); // about -70 dBFS
        let message = reject_before_asr(&clip, 2000, &mut attempt).expect("silence is gated");
        let shown = record_failure(&mut attempt, message);
        assert!(shown.starts_with("No speech detected"), "{shown}");
        assert_eq!(attempt.delivery_status, "failed");
        assert_eq!(attempt.delivery_verdict.as_deref(), Some("failed"));
        assert!(attempt
            .error
            .as_deref()
            .is_some_and(|error| error.starts_with("No speech detected")));
        assert_eq!(attempt.clean_text, "(no speech detected)");
        assert_eq!(attempt.raw_text, "");
    }

    #[test]
    fn a_very_short_clip_keeps_its_own_message() {
        let mut attempt = Attempt::new(None);
        let message = reject_before_asr(&noise_clip(0.2, 0.0), 200, &mut attempt);
        assert_eq!(
            message.as_deref(),
            Some("Nothing recognized — hold the key while speaking")
        );
        assert_eq!(attempt.clean_text, "(very short — 0.20s of audio)");
    }

    #[test]
    fn a_clip_with_speech_goes_to_asr() {
        let mut attempt = Attempt::new(None);
        assert_eq!(
            reject_before_asr(&noise_clip(1.0, 0.01), 1000, &mut attempt),
            None
        );
        assert_eq!(attempt.clean_text, "");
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
    fn suspicious_guard_never_replaces_with_an_annotation_only_alternate() {
        let primary = "I want you to be fucked.";
        assert_eq!(suspicious_replacement(primary, "[BLANK_AUDIO]"), None);
        assert_eq!(suspicious_replacement(primary, "(music) ♪ la la ♪"), None);
        assert_eq!(
            suspicious_replacement(primary, "[BLANK_AUDIO] I want you to help me construct."),
            Some("I want you to help me construct.".into())
        );
    }

    #[test]
    fn previews_show_dictated_text_without_annotations() {
        assert_eq!(preview_text("[BLANK_AUDIO]"), None);
        assert_eq!(preview_text(" (music) . "), None);
        assert_eq!(preview_text(""), None);
        assert_eq!(
            preview_text(" Meet me at 3:30 [BLANK_AUDIO]"),
            Some("Meet me at 3:30".into())
        );
        assert_eq!(preview_text(" items[i] "), Some("items[i]".into()));
    }

    /// Runs the pipeline decision with a fake whisper decode; returns the
    /// outcome and how often whisper ran.
    fn select_with(
        streaming: Option<&str>,
        whisper: crate::error::AryaResult<&str>,
        attempt: &mut Attempt,
    ) -> (crate::error::AryaResult<String>, usize) {
        let mut whisper_runs = 0;
        let outcome = select_transcript(
            streaming.map(|text| (text.to_string(), 7)),
            || {
                whisper_runs += 1;
                whisper.map(|text| (text.to_string(), 900))
            },
            attempt,
            2.0,
            "whisper-test",
        );
        (outcome, whisper_runs)
    }

    /// The failure path finish() takes for an Err: no delivery, a failed row.
    fn assert_reported_as_no_speech(
        outcome: crate::error::AryaResult<String>,
        attempt: &mut Attempt,
    ) {
        let message = outcome.expect_err("an annotation-only transcript is not delivered");
        let shown = record_failure(attempt, message.to_string());
        assert!(shown.starts_with("No speech detected"), "{shown}");
        assert_eq!(attempt.delivery_status, "failed");
        assert_eq!(attempt.delivery_verdict.as_deref(), Some("failed"));
        assert!(attempt
            .error
            .as_deref()
            .is_some_and(|error| error.starts_with("No speech detected")));
        assert_eq!(attempt.raw_text, "");
        assert_eq!(attempt.clean_text, "(no speech detected)");
    }

    #[test]
    fn an_annotation_only_whisper_transcript_is_reported_as_no_speech() {
        for transcript in ["[BLANK_AUDIO]", "[BLANK_AUDIO].", "(music) ♪ la la ♪"] {
            let mut attempt = Attempt::new(Some("com.example.editor".into()));
            let (outcome, whisper_runs) = select_with(None, Ok(transcript), &mut attempt);
            assert_eq!(whisper_runs, 1);
            assert_reported_as_no_speech(outcome, &mut attempt);
        }
    }

    /// VAL-ANN-006: whisper's sound descriptions are open-vocabulary; a final
    /// made only of them is no speech even when no list names the sound.
    #[test]
    fn a_whisper_final_made_only_of_sound_descriptions_is_reported_as_no_speech() {
        for transcript in ["(blender whirring)", " (buzzing) ", "(eerie music)."] {
            let mut attempt = Attempt::new(Some("com.example.editor".into()));
            let (outcome, whisper_runs) = select_with(None, Ok(transcript), &mut attempt);
            assert_eq!(whisper_runs, 1);
            assert_reported_as_no_speech(outcome, &mut attempt);
        }

        let mut attempt = Attempt::new(None);
        let (outcome, whisper_runs) = select_with(
            Some("(dog barking)"),
            Ok("(blender whirring)"),
            &mut attempt,
        );
        assert_eq!(whisper_runs, 1);
        assert_reported_as_no_speech(outcome, &mut attempt);

        assert_eq!(preview_text("(buzzing)"), None);
        assert_eq!(
            suspicious_replacement("I want you to be fucked.", "(blender whirring)"),
            None
        );
        let mut attempt = Attempt::new(None);
        let (outcome, _) = select_with(
            None,
            Ok("Hello there. (whirring sound effect)"),
            &mut attempt,
        );
        assert_eq!(outcome.unwrap(), "Hello there. (whirring sound effect)");
    }

    #[test]
    fn an_annotation_only_streaming_final_falls_back_to_whisper() {
        let mut attempt = Attempt::new(None);
        let (outcome, whisper_runs) =
            select_with(Some(" [BLANK_AUDIO] "), Ok("[BLANK_AUDIO]"), &mut attempt);
        assert_eq!(whisper_runs, 1);
        assert_reported_as_no_speech(outcome, &mut attempt);

        let mut attempt = Attempt::new(None);
        let (outcome, whisper_runs) =
            select_with(Some("(music)"), Ok("Hello there."), &mut attempt);
        assert_eq!(whisper_runs, 1);
        assert_eq!(outcome.unwrap(), "Hello there.");
        assert_eq!(attempt.asr_ms, 900);
    }

    #[test]
    fn delivered_transcripts_are_stripped_before_the_raw_checkpoint() {
        let mut attempt = Attempt::new(None);
        let (outcome, whisper_runs) =
            select_with(None, Ok("[BLANK_AUDIO] Hello there. (music)"), &mut attempt);
        assert_eq!(whisper_runs, 1);
        assert_eq!(outcome.unwrap(), "Hello there.");
        assert_eq!(attempt.asr_ms, 900);

        let mut attempt = Attempt::new(None);
        let (outcome, whisper_runs) =
            select_with(Some(" Hello (applause) "), Ok("unused"), &mut attempt);
        assert_eq!(whisper_runs, 0);
        assert_eq!(outcome.unwrap(), "Hello");
        assert_eq!(attempt.asr_ms, 7);

        let mut attempt = Attempt::new(None);
        let (outcome, _) = select_with(None, Ok("Open src/main.rs at 3:30"), &mut attempt);
        assert_eq!(outcome.unwrap(), "Open src/main.rs at 3:30");
    }

    #[test]
    fn a_genuinely_empty_whisper_decode_keeps_the_nothing_recognized_error() {
        for streaming in [None, Some("  ")] {
            let mut attempt = Attempt::new(None);
            let (outcome, whisper_runs) = select_with(streaming, Ok(""), &mut attempt);
            assert_eq!(whisper_runs, 1);
            let message = outcome
                .expect_err("an empty decode is not delivered")
                .to_string();
            assert_eq!(
                message,
                "nothing recognized — is the microphone picking up audio?"
            );
            let shown = record_failure(&mut attempt, message);
            assert!(shown.starts_with("nothing recognized"), "{shown}");
            assert_eq!(attempt.delivery_status, "failed");
            assert_eq!(attempt.raw_text, "");
            assert_eq!(attempt.clean_text, "");
        }
    }

    #[test]
    fn a_whisper_failure_is_passed_through() {
        let mut attempt = Attempt::new(None);
        let (outcome, _) = select_with(None, Err("model missing".into()), &mut attempt);
        assert_eq!(outcome.unwrap_err().to_string(), "model missing");
    }

    #[test]
    fn every_delivery_verdict_has_a_user_facing_hint() {
        for verdict in [
            "inserted",
            "anchor_mismatch",
            "transcript_region_removed",
            "unverified",
            "blocked",
            "on_clipboard",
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

    #[test]
    fn a_diagnostics_record_carries_the_stop_facts_of_its_attempt() {
        let mut attempt = Attempt::new(Some("com.brave.Browser".into()));
        attempt.duration_ms = 40_000;
        attempt.delivery_status = "unconfirmed".into();
        attempt.delivery_verdict = Some("unverified".into());
        attempt.raw_text = "private words".into();
        let capture = CaptureFacts {
            lost_blocks: 7,
            microphone_lost: false,
            limit_reached: false,
        };
        let record = diagnostics_record(
            &attempt,
            capture,
            StopReason::ListenerInterrupted,
            61_234,
            61_000,
        );
        assert_eq!(record.attempt_id, attempt.id);
        assert_eq!(record.stop_reason, StopReason::ListenerInterrupted);
        assert_eq!(record.held_ms, 61_234);
        assert_eq!(record.captured_ms, 40_000);
        assert_eq!(record.lost_blocks, 7);
        assert_eq!(record.delivery_verdict.as_deref(), Some("unverified"));
        assert_eq!(record.app_bundle_id.as_deref(), Some("com.brave.Browser"));
        assert_eq!(record.expected_ms, 61_000);
        assert_eq!(
            diagnostics::missing_audio_ms(record.expected_ms, record.captured_ms),
            21_000
        );
    }

    #[test]
    fn a_recording_is_measured_from_its_first_audio_not_from_the_mic_request() {
        let started = Instant::now();
        let first_audio = started + std::time::Duration::from_millis(800);
        let released = started + std::time::Duration::from_millis(60_000);
        assert_eq!(
            recorded_span_ms(started, Some(first_audio), released),
            59_200
        );
        // No audio ever arrived: the whole hold is what was missed.
        assert_eq!(recorded_span_ms(started, None, released), 60_000);
    }
}
