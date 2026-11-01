//! The saved-audio-first processing pipeline: WAV on disk -> turns ->
//! transcript rows -> generated note. Every step is retryable from the
//! artifacts; nothing depends on in-memory state from recording time.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Mutex, OnceLock},
};

use sqlx::SqlitePool;
use tauri::{AppHandle, Emitter, Manager};
#[cfg(debug_assertions)]
use tracing::debug;
use tracing::warn;

use super::diarize;
use super::generate::{FallbackGenerator, NoteGenerator, OllamaGenerator, TurnText};
use crate::audio::turns::{detect_turns, slice_turn, TurnConfig, TurnSpan};
use crate::audio::wav_file;
use crate::speech::{engine_cache, models, SpeechEngine, TranscribeOptions};

/// Max samples fed to ASR in one call (8 minutes at 16 kHz), so a very long
/// turn cannot blow up memory or model context.
const MAX_CHUNK_SAMPLES: usize = 16_000 * 480;

#[derive(Debug, Clone, serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ProcessingEvent {
    pub note_id: String,
    pub status: String,
    pub error: Option<String>,
}

fn emit(app: &AppHandle, note_id: &str, status: &str, error: Option<String>) {
    #[cfg(debug_assertions)]
    debug!(note_id, status, error = ?error, "processing status");
    let _ = app.emit(
        "note:processing",
        ProcessingEvent {
            note_id: note_id.to_string(),
            status: status.to_string(),
            error,
        },
    );
}

/// Prevent finish/retry jobs for the same session from overlapping. Separate
/// sessions on the same note retain independent artifacts and generated results.
fn in_flight() -> &'static Mutex<HashSet<String>> {
    static IN_FLIGHT: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    IN_FLIGHT.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Whether this process currently owns a session's processing job.
pub(super) fn is_processing(session_id: &str) -> bool {
    in_flight()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(session_id)
}

/// Retry unfinished sessions in recording order; each uses its own audio/turns.
pub fn process_note(
    app: &AppHandle,
    pool: &SqlitePool,
    note_id: &str,
) -> crate::error::AryaResult<()> {
    let sessions: Vec<String> = tauri::async_runtime::block_on(sqlx::query_scalar("SELECT id FROM recording_sessions WHERE note_id = ?1 AND status = 'finished' AND processing_status != 'ready' ORDER BY started_at, id").bind(note_id).fetch_all(pool))?;
    for session_id in sessions {
        process_session(app, pool, &session_id)?;
    }
    Ok(())
}

/// Process precisely the finalized recording that triggered the job.
pub fn process_session(
    app: &AppHandle,
    pool: &SqlitePool,
    session_id: &str,
) -> crate::error::AryaResult<()> {
    let note_id: String = tauri::async_runtime::block_on(
        sqlx::query_scalar(
            "SELECT note_id FROM recording_sessions WHERE id = ?1 AND status = 'finished'",
        )
        .bind(session_id)
        .fetch_one(pool),
    )?;
    {
        let mut set = in_flight().lock().unwrap_or_else(|e| e.into_inner());
        if !set.insert(session_id.to_string()) {
            return Ok(());
        }
    }
    struct Guard(String);
    impl Drop for Guard {
        fn drop(&mut self) {
            in_flight()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.0);
        }
    }
    let _guard = Guard(session_id.to_string());
    let result = run(app, pool, &note_id, session_id);
    if let Err(message) = &result {
        tauri::async_runtime::block_on(
            sqlx::query("UPDATE recording_sessions SET processing_status = 'failed' WHERE id = ?1")
                .bind(session_id)
                .execute(pool),
        )?;
        set_status_blocking(pool, &note_id, "failed", Some(message.to_string()))?;
        emit(app, &note_id, "failed", Some(message.to_string()));
    }
    result
}

fn run(
    app: &AppHandle,
    pool: &SqlitePool,
    note_id: &str,
    session_id: &str,
) -> crate::error::AryaResult<()> {
    let base = tauri::async_runtime::block_on(crate::notes::fetch_note_detail(pool, note_id))?;
    let artifacts = session_artifacts(pool, session_id)?;
    let digest = artifact_digest(&artifacts.files)?;
    let existing_turns = reusable_turns(pool, session_id, &digest)?;
    let turns = if existing_turns.is_empty() {
        set_status_blocking(pool, note_id, "transcribing", None)?;
        emit(app, note_id, "transcribing", None);
        if artifacts.files.is_empty() {
            return Err(crate::error::AryaError::message(
                "no audio artifact for note",
            ));
        }
        let meeting_intent = artifacts.source_mode == "microphone-and-system";
        let mut turns: Vec<TurnText> = Vec::new();
        let mut samples_by_turn: Vec<Vec<f32>> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        for (source, path, offset_ms) in &artifacts.files {
            match transcribe_artifact(app, Path::new(path), source, *offset_ms) {
                Ok(source_turns) => {
                    for (turn, samples) in source_turns {
                        turns.push(turn);
                        samples_by_turn.push(samples);
                    }
                }
                Err(message) => {
                    // A silent or unreadable source (e.g. the system track
                    // when the TCC grant is missing) must not fail the note
                    // as long as another source produced speech.
                    warn!(source = %source, error = %message, "processing source skipped");
                    errors.push(format!("{source}: {message}"));
                }
            }
        }
        if turns.is_empty() {
            return Err(crate::error::AryaError::message(errors.join("; ")));
        }
        // Speaker labels are a meeting feature. Keep the user intent even when
        // system audio was blank and removed: the mic may still contain more
        // than one voice, and unknown voices must not collapse to "Me".
        if meeting_intent
            || artifacts
                .files
                .iter()
                .any(|(source, _, _)| source == "system")
        {
            if let Err(message) = assign_speakers(app, pool, &mut turns, &samples_by_turn) {
                warn!("processing: diarization skipped: {message}");
            }
        }
        let mut order: Vec<usize> = (0..turns.len()).collect();
        order.sort_by_key(|i| turns[*i].start_ms);
        let turns: Vec<TurnText> = order.into_iter().map(|i| turns[i].clone()).collect();
        store_turns(pool, note_id, session_id, &digest, &turns)?;
        turns
    } else {
        let mut turns = existing_turns;
        if let Err(message) = refresh_existing_speaker_labels(app, pool, session_id, &mut turns) {
            warn!("processing: existing-turn diarization skipped: {message}");
        }
        turns
    };

    set_status_blocking(pool, note_id, "generating", None)?;
    emit(app, note_id, "generating", None);
    let manual_notes = base.manual_notes;
    let settings = super::settings::load_generation_settings(app);
    let generated = match settings.model.as_deref() {
        Some(model) => {
            OllamaGenerator::new(settings.ollama_url.clone(), model).generate(&turns, &manual_notes)
        }
        None => FallbackGenerator.generate(&turns, &manual_notes),
    };

    tauri::async_runtime::block_on(persist_generated_result(
        pool,
        note_id,
        session_id,
        base.revision,
        &generated,
    ))?;
    emit(app, note_id, "ready", None);
    Ok(())
}

/// Preserve generation even when an editor has changed the source note.
async fn persist_generated_result(
    pool: &SqlitePool,
    note_id: &str,
    session_id: &str,
    base_revision: i64,
    generated: &super::generate::GeneratedNote,
) -> crate::error::AryaResult<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("INSERT INTO recording_results (session_id, note_id, title, body_md, base_revision) VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(session_id) DO UPDATE SET title = excluded.title, body_md = excluded.body_md, base_revision = excluded.base_revision")
        .bind(session_id).bind(note_id).bind(&generated.title).bind(&generated.body_md).bind(base_revision).execute(&mut *tx).await?;
    // Only a still-empty document can receive an automatic summary. Rich editor
    // blocks and concurrent authoring always remain authoritative.
    let applied = sqlx::query("UPDATE notes SET title = CASE WHEN title IN ('New note', 'New recording', '') THEN ?3 ELSE title END, body_md = ?4, document_json = '', updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1 AND revision = ?2 AND trim(body_md) = '' AND trim(document_json) = ''")
        .bind(note_id).bind(base_revision).bind(&generated.title).bind(&generated.body_md).execute(&mut *tx).await?.rows_affected() == 1;
    sqlx::query("UPDATE recording_results SET applied = ?2 WHERE session_id = ?1")
        .bind(session_id)
        .bind(applied)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE recording_sessions SET processing_status = 'ready' WHERE id = ?1")
        .bind(session_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE notes SET processing_status = 'ready', processing_error = NULL WHERE id = ?1",
    )
    .bind(note_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

type TurnWithSamples = (TurnText, Vec<f32>);

fn transcribe_artifact(
    app: &AppHandle,
    wav_path: &Path,
    source: &str,
    offset_ms: i64,
) -> crate::error::AryaResult<Vec<TurnWithSamples>> {
    let clip =
        wav_file::load_normalized(wav_path).map_err(crate::error::AryaError::from_display)?;
    let spans = detect_turns(&clip, &TurnConfig::default());
    if spans.is_empty() {
        return Err(crate::error::AryaError::message("no speech detected"));
    }

    let model_path = default_model_path(app)?;
    let engine =
        engine_cache::get_or_load(&model_path).map_err(crate::error::AryaError::from_display)?;
    let options = TranscribeOptions { language: None };

    let mut turns = Vec::new();
    for span in &spans {
        let sliced = slice_turn(&clip, span, 150);
        let mut text = String::new();
        for chunk in sliced.samples.chunks(MAX_CHUNK_SAMPLES) {
            let piece = engine
                .transcribe(
                    &crate::speech::AudioClip {
                        samples: chunk.to_vec(),
                    },
                    &options,
                )
                .map_err(crate::error::AryaError::from_display)?;
            if !piece.text.trim().is_empty() {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(piece.text.trim());
            }
        }
        if !text.is_empty() {
            turns.push((
                TurnText {
                    // Shift onto the mic timeline (the system tap starts later).
                    start_ms: span.start_ms + offset_ms as u64,
                    end_ms: span.end_ms + offset_ms as u64,
                    source: source.to_string(),
                    speaker: None,
                    text,
                },
                sliced.samples,
            ));
        }
    }
    if turns.is_empty() {
        return Err(crate::error::AryaError::message(
            "transcription produced no text",
        ));
    }
    Ok(turns)
}

pub fn default_model_path(app: &AppHandle) -> crate::error::AryaResult<std::path::PathBuf> {
    // Return an error instead of panicking: this runs on the detached note-
    // processing / live-preview threads, and a catalog rename must surface as a
    // failed note rather than a silent thread panic that kills processing.
    let spec = models::find("whisper-base.en").ok_or("model catalog is missing whisper-base.en")?;
    let models_dir = app
        .path()
        .app_data_dir()
        .map_err(crate::error::AryaError::from_display)?
        .join("models");
    let target = models_dir.join(spec.file_name);
    if !target.exists() {
        tauri::async_runtime::block_on(models::ensure_model(spec, &models_dir))
            .map_err(crate::error::AryaError::from_display)?;
    }
    Ok(target)
}

/// Labels turns with speakers: embeddings per qualifying turn, per-source
/// clustering, profile matching for names. Unknown clusters are anonymous
/// `Speaker N` labels; "Me" is only printed when it comes from an enrolled
/// speaker profile.
fn assign_speakers(
    app: &AppHandle,
    pool: &SqlitePool,
    turns: &mut [TurnText],
    samples_by_turn: &[Vec<f32>],
) -> crate::error::AryaResult<()> {
    let models_dir = app
        .path()
        .app_data_dir()
        .map_err(crate::error::AryaError::from_display)?
        .join("models");
    let model_path = tauri::async_runtime::block_on(crate::speech::models::ensure_model(
        &diarize::SPEAKER_MODEL,
        &models_dir,
    ))
    .map_err(crate::error::AryaError::from_display)?;

    let extractor = diarize::get_or_load_extractor(&model_path.to_string_lossy())?;

    let profiles = tauri::async_runtime::block_on(diarize::load_profiles(pool))
        .map_err(crate::error::AryaError::from_display)?;

    // Embeddings for turns long enough to carry identity, grouped by source.
    let min_samples =
        (crate::speech::AudioClip::SAMPLE_RATE as u64 * diarize::MIN_EMBED_MS / 1000) as usize;
    let mut anonymous = 0usize;
    for source in ["system", "microphone"] {
        let indices: Vec<usize> = (0..turns.len())
            .filter(|i| turns[*i].source == source)
            .collect();
        if indices.is_empty() {
            continue;
        }
        let mut embeddings: Vec<Vec<f32>> = Vec::new();
        let mut embedded_indices: Vec<usize> = Vec::new();
        for &i in &indices {
            if samples_by_turn[i].len() >= min_samples {
                match extractor
                    .lock()
                    .expect("extractor lock")
                    .compute_speaker_embedding(
                        samples_by_turn[i].clone(),
                        crate::speech::AudioClip::SAMPLE_RATE,
                    ) {
                    Ok(embedding) => {
                        embeddings.push(embedding);
                        embedded_indices.push(i);
                    }
                    Err(e) => warn!(error = %e, "diarize: embedding failed"),
                }
            }
        }
        if embeddings.is_empty() {
            // No usable embeddings: preserve the fact this was a meeting, but
            // don't pretend to know identity.
            let fallback = next_anonymous_speaker(&mut anonymous);
            for &i in &indices {
                turns[i].speaker = Some(fallback.clone());
            }
            continue;
        }
        let labels = diarize::cluster_embeddings(&embeddings, diarize::SAME_SPEAKER_THRESHOLD);
        let cluster_centroids = diarize::centroids(&embeddings, &labels);
        #[cfg(debug_assertions)]
        {
            let pairwise: Vec<String> = embeddings
                .iter()
                .enumerate()
                .flat_map(|(i, a)| {
                    embeddings
                        .iter()
                        .skip(i + 1)
                        .map(move |b| format!("{:.2}", diarize::cosine_similarity(a, b)))
                })
                .collect();
            debug!(
                source = %source,
                embeddings = embeddings.len(),
                clusters = cluster_centroids.len(),
                pairwise = %pairwise.join(","),
                "diarize: cluster debug"
            );
        }
        let cluster_names = name_clusters(&cluster_centroids, &profiles, &mut anonymous);
        // Short turns without embeddings inherit their source's dominant label.
        let dominant = {
            let mut counts = vec![0usize; cluster_names.len()];
            for label in &labels {
                counts[*label] += 1;
            }
            counts
                .iter()
                .enumerate()
                .max_by_key(|(_, c)| **c)
                .map(|(i, _)| cluster_names[i].clone())
        };
        for (position, &i) in embedded_indices.iter().enumerate() {
            turns[i].speaker = Some(cluster_names[labels[position]].clone());
        }
        for &i in &indices {
            if turns[i].speaker.is_none() {
                turns[i].speaker = dominant.clone();
            }
        }
    }
    Ok(())
}

fn next_anonymous_speaker(anonymous: &mut usize) -> String {
    *anonymous += 1;
    format!("Speaker {anonymous}")
}

fn name_clusters(
    centroids: &[Vec<f32>],
    profiles: &[diarize::Profile],
    anonymous: &mut usize,
) -> Vec<String> {
    centroids
        .iter()
        .map(|centroid| {
            match diarize::match_profile(centroid, profiles, diarize::SAME_SPEAKER_THRESHOLD) {
                Some(name) => name.to_string(),
                None => next_anonymous_speaker(anonymous),
            }
        })
        .collect()
}

fn refresh_existing_speaker_labels(
    app: &AppHandle,
    pool: &SqlitePool,
    session_id: &str,
    turns: &mut [TurnText],
) -> crate::error::AryaResult<()> {
    let artifacts = session_artifacts(pool, session_id)?;
    let meeting_intent = artifacts.source_mode == "microphone-and-system";
    if !meeting_intent
        && !artifacts
            .files
            .iter()
            .any(|(source, _, _)| source == "system")
    {
        return Ok(());
    }
    if artifacts.files.is_empty() {
        return Ok(());
    }

    let samples_by_turn = samples_for_existing_turns(&artifacts.files, turns)?;
    assign_speakers(app, pool, turns, &samples_by_turn)?;
    update_turn_speakers(pool, session_id, turns)
}

fn samples_for_existing_turns(
    artifact_files: &[(String, String, i64)],
    turns: &[TurnText],
) -> crate::error::AryaResult<Vec<Vec<f32>>> {
    let mut clips = HashMap::new();
    for (source, path, offset_ms) in artifact_files {
        let clip = wav_file::load_normalized(Path::new(path))
            .map_err(crate::error::AryaError::from_display)?;
        clips.insert(source.clone(), (clip, *offset_ms));
    }

    Ok(turns
        .iter()
        .map(|turn| {
            clips
                .get(&turn.source)
                .map(|(clip, offset_ms)| {
                    // Turn times are on the mic timeline; slice the artifact at
                    // its local time by undoing the capture offset.
                    slice_turn(
                        clip,
                        &TurnSpan {
                            start_ms: turn.start_ms.saturating_sub(*offset_ms as u64),
                            end_ms: turn.end_ms.saturating_sub(*offset_ms as u64),
                        },
                        150,
                    )
                    .samples
                })
                .unwrap_or_default()
        })
        .collect())
}

pub fn set_status_blocking(
    pool: &SqlitePool,
    note_id: &str,
    status: &str,
    error: Option<String>,
) -> crate::error::AryaResult<()> {
    tauri::async_runtime::block_on(async {
        sqlx::query(
            "UPDATE notes SET processing_status = ?2, processing_error = ?3,
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1",
        )
        .bind(note_id)
        .bind(status)
        .bind(error)
        .execute(pool)
        .await
    })?;
    Ok(())
}

struct FinalArtifacts {
    source_mode: String,
    files: Vec<(String, String, i64)>, // (source, path, offset_ms)
}

#[cfg(test)]
fn final_artifacts(pool: &SqlitePool, note_id: &str) -> crate::error::AryaResult<FinalArtifacts> {
    let session_id: String = tauri::async_runtime::block_on(sqlx::query_scalar("SELECT id FROM recording_sessions WHERE note_id = ?1 AND status = 'finished' ORDER BY started_at DESC, id DESC LIMIT 1").bind(note_id).fetch_one(pool))?;
    session_artifacts(pool, &session_id)
}

fn session_artifacts(
    pool: &SqlitePool,
    session_id: &str,
) -> crate::error::AryaResult<FinalArtifacts> {
    tauri::async_runtime::block_on(async {
        let source_mode: String = sqlx::query_scalar(
            "SELECT source_mode FROM recording_sessions WHERE id = ?1 AND status = 'finished'",
        )
        .bind(session_id)
        .fetch_one(pool)
        .await?;
        let files = sqlx::query_as::<_, (String, String, i64)>("SELECT source, path, offset_ms FROM audio_artifacts WHERE session_id = ?1 AND status = 'final' ORDER BY source, id").bind(session_id).fetch_all(pool).await?;
        Ok(FinalArtifacts { source_mode, files })
    })
}

fn artifact_digest(files: &[(String, String, i64)]) -> crate::error::AryaResult<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut digest = Sha256::new();
    // Bump this when VAD/chunking/ASR options change; pinned model replacement
    // automatically invalidates reuse even when the WAV bytes remain equal.
    digest.update(b"recording-asr-v1:turn-default:pad150:chunk480s:language-auto");
    let model = models::find("whisper-base.en").ok_or("recording model is missing")?;
    digest.update(model.sha256.as_bytes());
    for (source, path, offset) in files {
        digest.update(source.as_bytes());
        digest.update(offset.to_le_bytes());
        let mut file = std::fs::File::open(path)?;
        digest.update(file.metadata()?.len().to_le_bytes());
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            digest.update(&buffer[..count]);
        }
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn reusable_turns(
    pool: &SqlitePool,
    session_id: &str,
    digest: &str,
) -> crate::error::AryaResult<Vec<TurnText>> {
    let stored_digest: Option<String> = tauri::async_runtime::block_on(
        sqlx::query_scalar("SELECT artifact_digest FROM recording_sessions WHERE id = ?1")
            .bind(session_id)
            .fetch_one(pool),
    )?;
    if stored_digest.as_deref() == Some(digest) {
        fetch_turn_texts(pool, session_id)
    } else {
        Ok(Vec::new())
    }
}

fn fetch_turn_texts(
    pool: &SqlitePool,
    session_id: &str,
) -> crate::error::AryaResult<Vec<TurnText>> {
    tauri::async_runtime::block_on(async {
        sqlx::query_as::<_, (i64, i64, String, Option<String>, String)>(
            "SELECT start_ms, end_ms, source, speaker, text FROM transcript_turns WHERE session_id = ?1 ORDER BY turn_index",
        )
        .bind(session_id)
        .fetch_all(pool)
        .await
        .map(|rows| {
            rows.into_iter()
                .map(|(start_ms, end_ms, source, speaker, text)| TurnText {
                    start_ms: start_ms as u64,
                    end_ms: end_ms as u64,
                    source,
                    speaker,
                    text,
                })
                .collect()
        })
        .map_err(crate::error::AryaError::from_display)
    })
}

fn store_turns(
    pool: &SqlitePool,
    note_id: &str,
    session_id: &str,
    digest: &str,
    turns: &[TurnText],
) -> crate::error::AryaResult<()> {
    // All-or-nothing: a crash or a mid-loop failure must not leave a *prefix*
    // of turns, because retry sees any existing turns and skips
    // re-transcription (run()), which would silently truncate the note.
    tauri::async_runtime::block_on(async {
        let mut tx = pool
            .begin()
            .await
            .map_err(crate::error::AryaError::from_display)?;
        sqlx::query("DELETE FROM transcript_turns WHERE session_id = ?1")
            .bind(session_id)
            .execute(&mut *tx)
            .await?;
        for (index, turn) in turns.iter().enumerate() {
            sqlx::query(
                "INSERT INTO transcript_turns (id, note_id, source, turn_index, start_ms, end_ms, speaker, text, session_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(note_id)
            .bind(&turn.source)
            .bind(index as i64)
            .bind(turn.start_ms as i64)
            .bind(turn.end_ms as i64)
            .bind(&turn.speaker)
            .bind(&turn.text)
            .bind(session_id)
            .execute(&mut *tx)
            .await
            .map_err(crate::error::AryaError::from_display)?;
        }
        sqlx::query("UPDATE recording_sessions SET artifact_digest = ?2, processing_status = 'transcribed' WHERE id = ?1").bind(session_id).bind(digest).execute(&mut *tx).await?;
        tx.commit()
            .await
            .map_err(crate::error::AryaError::from_display)
    })
}

fn update_turn_speakers(
    pool: &SqlitePool,
    session_id: &str,
    turns: &[TurnText],
) -> crate::error::AryaResult<()> {
    tauri::async_runtime::block_on(async {
        let mut tx = pool
            .begin()
            .await
            .map_err(crate::error::AryaError::from_display)?;
        for (index, turn) in turns.iter().enumerate() {
            sqlx::query(
                "UPDATE transcript_turns SET speaker = ?3
                 WHERE session_id = ?1 AND turn_index = ?2",
            )
            .bind(session_id)
            .bind(index as i64)
            .bind(&turn.speaker)
            .execute(&mut *tx)
            .await
            .map_err(crate::error::AryaError::from_display)?;
        }
        tx.commit()
            .await
            .map_err(crate::error::AryaError::from_display)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_pool;

    fn seed_session(pool: &SqlitePool, note_id: &str) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        tauri::async_runtime::block_on(sqlx::query("INSERT INTO recording_sessions (id,note_id,status,source_mode,sample_rate,channels,started_at,updated_at) VALUES (?1,?2,'finished','microphone',16000,1,'2026-01-01','2026-01-01')").bind(&id).bind(note_id).execute(pool)).unwrap();
        id
    }

    #[test]
    fn session_transcripts_are_independent_and_replacements_are_atomic() {
        let pool = tauri::async_runtime::block_on(test_pool());
        let note =
            tauri::async_runtime::block_on(crate::notes::insert_note(&pool, "Meeting")).unwrap();
        let first = seed_session(&pool, &note.id);
        let second = seed_session(&pool, &note.id);
        let turn = |text: &str| TurnText {
            start_ms: 0,
            end_ms: 1000,
            source: "microphone".into(),
            speaker: None,
            text: text.into(),
        };
        store_turns(&pool, &note.id, &first, "one", &[turn("first recording")]).unwrap();
        store_turns(&pool, &note.id, &second, "two", &[turn("second recording")]).unwrap();
        assert_eq!(
            reusable_turns(&pool, &first, "one").unwrap()[0].text,
            "first recording"
        );
        assert_eq!(
            reusable_turns(&pool, &second, "two").unwrap()[0].text,
            "second recording"
        );
        assert!(reusable_turns(&pool, &second, "one").unwrap().is_empty());
        assert!(reusable_turns(&pool, &first, "changed audio or model")
            .unwrap()
            .is_empty());

        store_turns(&pool, &note.id, &second, "changed", &[turn("replacement")]).unwrap();
        assert_eq!(
            fetch_turn_texts(&pool, &first).unwrap()[0].text,
            "first recording"
        );
        assert_eq!(
            fetch_turn_texts(&pool, &second).unwrap()[0].text,
            "replacement"
        );
        let digest: String = tauri::async_runtime::block_on(
            sqlx::query_scalar("SELECT artifact_digest FROM recording_sessions WHERE id = ?1")
                .bind(&second)
                .fetch_one(&pool),
        )
        .unwrap();
        assert_eq!(digest, "changed");
        tauri::async_runtime::block_on(sqlx::query("CREATE TRIGGER fail_turn BEFORE INSERT ON transcript_turns WHEN NEW.text = 'fail' BEGIN SELECT RAISE(FAIL, 'injected transcript failure'); END").execute(&pool)).unwrap();
        assert!(store_turns(
            &pool,
            &note.id,
            &second,
            "bad",
            &[turn("prefix"), turn("fail")]
        )
        .is_err());
        assert_eq!(
            fetch_turn_texts(&pool, &second).unwrap()[0].text,
            "replacement"
        );
        let digest: String = tauri::async_runtime::block_on(
            sqlx::query_scalar("SELECT artifact_digest FROM recording_sessions WHERE id = ?1")
                .bind(&second)
                .fetch_one(&pool),
        )
        .unwrap();
        assert_eq!(digest, "changed");
    }

    #[tokio::test]
    async fn generation_preserves_authored_content_and_revision_conflicts() {
        let pool = test_pool().await;
        for authored in [false, true] {
            let note = crate::notes::insert_note(&pool, "New recording")
                .await
                .unwrap();
            let session = uuid::Uuid::new_v4().to_string();
            sqlx::query("INSERT INTO recording_sessions (id,note_id,status,source_mode,sample_rate,channels,started_at,updated_at) VALUES (?1,?2,'finished','microphone',16000,1,'2026-01-01','2026-01-01')").bind(&session).bind(&note.id).execute(&pool).await.unwrap();
            let revision = crate::notes::fetch_note_detail(&pool, &note.id)
                .await
                .unwrap()
                .revision;
            if authored {
                sqlx::query("UPDATE notes SET body_md = 'User writing', document_json = '[{\"id\":\"user-block\"}]' WHERE id = ?1").bind(&note.id).execute(&pool).await.unwrap();
            }
            let generated = super::super::generate::GeneratedNote {
                title: "Summary".into(),
                body_md: "Generated summary".into(),
            };
            persist_generated_result(&pool, &note.id, &session, revision, &generated)
                .await
                .unwrap();
            let saved = crate::notes::fetch_note_detail(&pool, &note.id)
                .await
                .unwrap();
            assert_eq!(
                saved.body_md,
                if authored {
                    "User writing"
                } else {
                    "Generated summary"
                }
            );
            if authored {
                assert!(saved.document_json.contains("user-block"));
            }
            let (body, applied): (String, bool) = sqlx::query_as(
                "SELECT body_md, applied FROM recording_results WHERE session_id = ?1",
            )
            .bind(&session)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(body, "Generated summary");
            assert_eq!(applied, !authored);
        }
    }

    #[test]
    fn artifact_digest_changes_when_audio_or_timeline_changes() {
        let dir =
            std::env::temp_dir().join(format!("arya-recording-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("microphone.wav");
        std::fs::write(&path, b"first audio").unwrap();
        let files = vec![(
            "microphone".to_string(),
            path.to_string_lossy().into_owned(),
            0,
        )];
        let first = artifact_digest(&files).unwrap();
        std::fs::write(&path, b"second audio").unwrap();
        assert_ne!(first, artifact_digest(&files).unwrap());
        let mut shifted = files.clone();
        shifted[0].2 = 30;
        assert_ne!(
            artifact_digest(&files).unwrap(),
            artifact_digest(&shifted).unwrap()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unknown_clusters_get_anonymous_speakers_not_me() {
        let mut anonymous = 0;
        let names = name_clusters(
            &[vec![1.0, 0.0, 0.0], vec![0.0, 1.0, 0.0]],
            &[],
            &mut anonymous,
        );

        assert_eq!(names, vec!["Speaker 1", "Speaker 2"]);
    }

    #[test]
    fn profile_match_uses_profile_name_and_anonymous_for_rest() {
        let profiles = vec![diarize::Profile {
            name: "Me".to_string(),
            embedding: vec![1.0, 0.0],
        }];
        let mut anonymous = 0;
        let names = name_clusters(&[vec![1.0, 0.0], vec![0.0, 1.0]], &profiles, &mut anonymous);

        assert_eq!(names, vec!["Me", "Speaker 1"]);
    }

    #[test]
    fn final_artifacts_preserve_meeting_intent_when_system_audio_was_removed() {
        let pool = tauri::async_runtime::block_on(test_pool());
        let note =
            tauri::async_runtime::block_on(crate::notes::insert_note(&pool, "Meeting")).unwrap();
        let session_id = uuid::Uuid::new_v4().to_string();
        let mic_path = "/tmp/arya-test-microphone.wav";

        tauri::async_runtime::block_on(async {
            sqlx::query(
                "INSERT INTO recording_sessions
                 (id, note_id, status, source_mode, sample_rate, channels, started_at, updated_at)
             VALUES (?1, ?2, 'finished', 'microphone-and-system', 16000, 1,
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            )
            .bind(&session_id)
            .bind(&note.id)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO audio_artifacts
                 (id, session_id, source, path, status, size_bytes, created_at)
             VALUES (?1, ?2, 'microphone', ?3, 'final', 128, '2026-01-01T00:00:00Z')",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(&session_id)
            .bind(mic_path)
            .execute(&pool)
            .await
            .unwrap();
        });

        let artifacts = final_artifacts(&pool, &note.id).unwrap();

        assert_eq!(artifacts.source_mode, "microphone-and-system");
        assert_eq!(
            artifacts.files,
            vec![("microphone".to_string(), mic_path.to_string(), 0)]
        );
    }

    #[test]
    fn update_turn_speakers_persists_refreshed_labels() {
        let pool = tauri::async_runtime::block_on(test_pool());
        let note =
            tauri::async_runtime::block_on(crate::notes::insert_note(&pool, "Meeting")).unwrap();
        let mut turns = vec![
            TurnText {
                start_ms: 0,
                end_ms: 1_500,
                source: "microphone".to_string(),
                speaker: Some("Me".to_string()),
                text: "hello".to_string(),
            },
            TurnText {
                start_ms: 2_000,
                end_ms: 3_500,
                source: "microphone".to_string(),
                speaker: Some("Me".to_string()),
                text: "hi back".to_string(),
            },
        ];
        let session_id = seed_session(&pool, &note.id);
        store_turns(&pool, &note.id, &session_id, "fixture", &turns).unwrap();

        turns[0].speaker = Some("Speaker 1".to_string());
        turns[1].speaker = Some("Speaker 2".to_string());
        update_turn_speakers(&pool, &session_id, &turns).unwrap();

        let refreshed = fetch_turn_texts(&pool, &session_id).unwrap();

        assert_eq!(
            refreshed
                .into_iter()
                .map(|turn| turn.speaker)
                .collect::<Vec<_>>(),
            vec![Some("Speaker 1".to_string()), Some("Speaker 2".to_string())]
        );
    }
}
