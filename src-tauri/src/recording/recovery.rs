//! Crash recovery: find sessions that were live when the app died, repair their
//! torn partial WAVs, promote them to final, and re-run processing. Disk is the
//! source of truth, including final files whose database update was interrupted.

use sqlx::SqlitePool;
use tauri::{AppHandle, State};

use crate::audio::wav_file;

#[derive(Debug, serde::Serialize, sqlx::FromRow, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RecoverableRecording {
    pub session_id: String,
    pub note_id: String,
    pub note_title: String,
    pub partial_path: String,
    pub size_bytes: i64,
    pub started_at: String,
}

/// Unfinished sessions with audio bytes in any partial or finalized source.
#[specta::specta]
#[tauri::command]
pub async fn scan_recoverable_recordings(
    pool: State<'_, SqlitePool>,
    recorder: State<'_, super::recorder::Recorder>,
) -> crate::error::AryaResult<Vec<RecoverableRecording>> {
    let active = recorder.status().session_id;
    Ok(scan_recoverable_inner(&pool)
        .await?
        .into_iter()
        .filter(|row| {
            active.as_deref() != Some(&row.session_id)
                && !super::processing::is_processing(&row.session_id)
        })
        .collect())
}

pub async fn scan_recoverable_inner(
    pool: &SqlitePool,
) -> crate::error::AryaResult<Vec<RecoverableRecording>> {
    let candidates = sqlx::query_as::<_, (String, String, String, String, String, String)>(
        "SELECT s.id, s.note_id, n.title, s.started_at, a.source, a.path
         FROM recording_sessions s JOIN notes n ON n.id = s.note_id
         JOIN audio_artifacts a ON a.session_id = s.id
         WHERE s.status IN ('starting', 'recording', 'paused')
            OR (s.status = 'finished' AND s.processing_status != 'ready')
         ORDER BY s.started_at DESC, s.id, a.source",
    )
    .fetch_all(pool)
    .await?;
    let mut found = std::collections::HashSet::new();
    let mut rows = Vec::new();
    for (session_id, note_id, note_title, started_at, source, path) in candidates {
        if found.contains(&session_id) {
            continue;
        }
        if let Some(path) = existing_audio_path(&path, &source) {
            let size_bytes = std::fs::metadata(&path)?.len() as i64;
            found.insert(session_id.clone());
            rows.push(RecoverableRecording {
                session_id,
                note_id,
                note_title,
                partial_path: path.to_string_lossy().into_owned(),
                size_bytes,
                started_at,
            });
        }
    }
    Ok(rows)
}

/// A rename can commit before the database path changes. Probe both names,
/// independent of DB status; every source may independently contain the audio.
fn existing_audio_path(recorded_path: &str, source: &str) -> Option<std::path::PathBuf> {
    if !matches!(source, "microphone" | "system") {
        return None;
    }
    let path = std::path::PathBuf::from(recorded_path);
    let final_path = path.with_file_name(format!("{source}.wav"));
    let partial_path = path.with_file_name(format!("{source}.partial.wav"));
    [path, final_path, partial_path]
        .into_iter()
        .find(|candidate| {
            std::fs::metadata(candidate)
                .is_ok_and(|m| m.is_file() && m.len() > wav_file::HEADER_LEN)
        })
}

fn ensure_inactive(session_id: &str, active: Option<&str>) -> crate::error::AryaResult<()> {
    if active == Some(session_id) || super::processing::is_processing(session_id) {
        return Err("This recording is still active. Finish capture or wait for processing before recovery.".into());
    }
    Ok(())
}

/// Repairs the partial WAV, promotes it to final, and processes the note.
#[specta::specta]
#[tauri::command]
pub async fn recover_recording(
    app: AppHandle,
    recorder: State<'_, super::recorder::Recorder>,
    pool: State<'_, SqlitePool>,
    session_id: String,
) -> crate::error::AryaResult<String> {
    ensure_inactive(&session_id, recorder.status().session_id.as_deref())?;
    recover_recording_inner(&app, &pool, &session_id).await
}

pub async fn recover_recording_inner(
    app: &AppHandle,
    pool: &SqlitePool,
    session_id: &str,
) -> crate::error::AryaResult<String> {
    let note_id = recover_artifacts(pool, session_id).await?;
    super::commands::spawn_session_processing(app.clone(), pool.clone(), session_id.to_string())?;
    Ok(note_id)
}

/// Reconcile all partial/final source files, then mark the session finished.
/// Separated so the multi-artifact data-loss fix is covered by a fast,
/// deterministic test instead of a flaky live-audio E2E.
pub async fn recover_artifacts(
    pool: &SqlitePool,
    session_id: &str,
) -> crate::error::AryaResult<String> {
    // A meeting-mode session has two partial artifacts (microphone, system).
    // Recover every one that carries data; drop only silent/empty tracks.
    let rows = sqlx::query_as::<_, (String, String, String)>(
        "SELECT s.note_id, a.source, a.path FROM recording_sessions s
         JOIN audio_artifacts a ON a.session_id = s.id
         WHERE s.id = ?1",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await
    .map_err(crate::error::AryaError::from_display)?;
    let note_id = rows
        .first()
        .map(|(note_id, _, _)| note_id.clone())
        .ok_or_else(|| crate::error::AryaError::message("no audio artifacts for session"))?;

    let mut final_count = 0;
    for (_, source, partial_path) in &rows {
        let Some(actual) = existing_audio_path(partial_path, source) else {
            continue;
        };
        if wav_file::repair_header(&actual).is_err() {
            continue;
        }
        let final_path = actual.with_file_name(format!("{source}.wav"));
        if actual != final_path {
            match std::fs::rename(&actual, &final_path) {
                Ok(()) => {}
                Err(_) if final_path.exists() => {} // another recovery already promoted it
                Err(error) => return Err(crate::error::AryaError::from_display(error)),
            }
        }
        if let Some(parent) = final_path.parent() {
            std::fs::File::open(parent)?.sync_all()?;
        }
        final_count += 1;
        sqlx::query(
            "UPDATE audio_artifacts SET path = ?3, status = 'final', size_bytes = ?4
             WHERE session_id = ?1 AND source = ?2",
        )
        .bind(session_id)
        .bind(source)
        .bind(final_path.to_string_lossy().to_string())
        .bind(
            std::fs::metadata(&final_path)
                .map(|m| m.len() as i64)
                .unwrap_or(0),
        )
        .execute(pool)
        .await
        .map_err(crate::error::AryaError::from_display)?;
    }
    if final_count == 0 {
        return Err(crate::error::AryaError::message(
            "no recoverable audio in this session",
        ));
    }
    sqlx::query("UPDATE recording_sessions SET status = 'finished', processing_status = CASE WHEN processing_status = 'ready' THEN 'ready' ELSE 'pending' END, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1")
        .bind(session_id)
        .execute(pool)
        .await
        .map_err(crate::error::AryaError::from_display)?;
    Ok(note_id)
}

/// Discards a crashed session's audio and marks it discarded.
#[specta::specta]
#[tauri::command]
pub async fn discard_recording(
    recorder: State<'_, super::recorder::Recorder>,
    pool: State<'_, SqlitePool>,
    session_id: String,
) -> crate::error::AryaResult<()> {
    ensure_inactive(&session_id, recorder.status().session_id.as_deref())?;
    discard_recording_inner(&pool, &session_id).await
}

pub async fn discard_recording_inner(
    pool: &SqlitePool,
    session_id: &str,
) -> crate::error::AryaResult<()> {
    let paths = sqlx::query_as::<_, (String, String)>(
        "SELECT source, path FROM audio_artifacts WHERE session_id = ?1",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?;
    for (source, path) in paths {
        let path = std::path::PathBuf::from(path);
        let mut candidates = vec![path.clone()];
        if matches!(source.as_str(), "microphone" | "system") {
            candidates.push(path.with_file_name(format!("{source}.wav")));
            candidates.push(path.with_file_name(format!("{source}.partial.wav")));
        }
        candidates.sort();
        candidates.dedup();
        for candidate in candidates {
            match std::fs::remove_file(candidate) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    sqlx::query("UPDATE recording_sessions SET status = 'discarded', updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1")
        .bind(session_id)
        .execute(pool)
        .await
        .map_err(crate::error::AryaError::from_display)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_pool;

    #[test]
    fn recovery_and_discard_reject_the_active_recording() {
        assert!(ensure_inactive("live", Some("live")).is_err());
        assert!(ensure_inactive("crashed", Some("live")).is_ok());
    }

    /// Writes a canonical 16-bit PCM WAV, then zeroes the RIFF/data size
    /// fields the way a `kill -9` leaves a torn file.
    fn crashed_partial(path: &std::path::Path, seconds: u32) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).unwrap();
        for i in 0..(16_000 * seconds) {
            // A loud tone so the bytes are unambiguously real audio.
            let v = ((i as f32 * 0.05).sin() * 12_000.0) as i16;
            writer.write_sample(v).unwrap();
        }
        writer.finalize().unwrap();
        let mut bytes = std::fs::read(path).unwrap();
        bytes[4..8].copy_from_slice(&[0, 0, 0, 0]);
        bytes[40..44].copy_from_slice(&[0, 0, 0, 0]);
        std::fs::write(path, bytes).unwrap();
    }

    async fn seed_session(pool: &SqlitePool, dir: &std::path::Path, sources: &[&str]) -> String {
        let note_id = uuid::Uuid::new_v4().to_string();
        let session_id = uuid::Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO notes (id, title, created_at) VALUES (?1, 'New recording', '2026-01-01T00:00:00Z')")
            .bind(&note_id).execute(pool).await.unwrap();
        sqlx::query(
            "INSERT INTO recording_sessions (id, note_id, status, source_mode, sample_rate, channels, started_at, updated_at)
             VALUES (?1, ?2, 'recording', 'microphone-and-system', 16000, 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        ).bind(&session_id).bind(&note_id).execute(pool).await.unwrap();
        for source in sources {
            let partial = dir.join(format!("{source}.partial.wav"));
            crashed_partial(&partial, 2);
            sqlx::query("INSERT INTO audio_artifacts (id, session_id, source, path, status, created_at) VALUES (?1, ?2, ?3, ?4, 'partial', '2026-01-01T00:00:00Z')")
                .bind(uuid::Uuid::new_v4().to_string()).bind(&session_id).bind(*source)
                .bind(partial.to_string_lossy().to_string()).execute(pool).await.unwrap();
        }
        session_id
    }

    #[tokio::test]
    async fn scan_and_recovery_find_renamed_and_already_final_audio() {
        let pool = test_pool().await;
        let dir = std::env::temp_dir().join(format!("arya-final-gap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = seed_session(&pool, &dir, &["microphone"]).await;
        std::fs::rename(
            dir.join("microphone.partial.wav"),
            dir.join("microphone.wav"),
        )
        .unwrap();
        assert_eq!(
            scan_recoverable_inner(&pool).await.unwrap().len(),
            1,
            "rename-before-DB crash must remain discoverable"
        );
        let first = recover_artifacts(&pool, &session).await.unwrap();
        assert_eq!(
            recover_artifacts(&pool, &session).await.unwrap(),
            first,
            "all-final recovery must be idempotent"
        );
        sqlx::query("UPDATE recording_sessions SET status = 'recording' WHERE id = ?1")
            .bind(&session)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            scan_recoverable_inner(&pool).await.unwrap().len(),
            1,
            "final artifacts before session completion must remain discoverable"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn database_failure_after_rename_remains_recoverable() {
        let pool = test_pool().await;
        let dir =
            std::env::temp_dir().join(format!("arya-recovery-db-fault-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = seed_session(&pool, &dir, &["microphone", "system"]).await;
        sqlx::query("CREATE TRIGGER fail_final BEFORE UPDATE ON audio_artifacts BEGIN SELECT RAISE(FAIL, 'injected database write failure'); END").execute(&pool).await.unwrap();
        assert!(recover_artifacts(&pool, &session).await.is_err());
        assert_eq!(scan_recoverable_inner(&pool).await.unwrap().len(), 1);
        sqlx::query("DROP TRIGGER fail_final")
            .execute(&pool)
            .await
            .unwrap();
        recover_artifacts(&pool, &session).await.unwrap();
        assert!(dir.join("microphone.wav").exists());
        assert!(dir.join("system.wav").exists());
        recover_artifacts(&pool, &session).await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn discard_reconciles_renamed_files_before_marking_session_discarded() {
        let pool = test_pool().await;
        let dir = std::env::temp_dir().join(format!("arya-discard-gap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = seed_session(&pool, &dir, &["microphone"]).await;
        std::fs::rename(
            dir.join("microphone.partial.wav"),
            dir.join("microphone.wav"),
        )
        .unwrap();
        discard_recording_inner(&pool, &session).await.unwrap();
        assert!(!dir.join("microphone.wav").exists());
        assert!(scan_recoverable_inner(&pool).await.unwrap().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn scan_uses_valid_system_audio_when_microphone_is_empty_or_missing() {
        for missing in [false, true] {
            let pool = test_pool().await;
            let dir =
                std::env::temp_dir().join(format!("arya-system-recovery-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let session = seed_session(&pool, &dir, &["microphone", "system"]).await;
            if missing {
                std::fs::remove_file(dir.join("microphone.partial.wav")).unwrap();
            } else {
                std::fs::write(dir.join("microphone.partial.wav"), [0_u8; 44]).unwrap();
            }
            let recoverable = scan_recoverable_inner(&pool).await.unwrap();
            assert_eq!(recoverable.len(), 1);
            assert!(recoverable[0].partial_path.ends_with("system.partial.wav"));
            recover_artifacts(&pool, &session).await.unwrap();
            assert!(dir.join("system.wav").exists());
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// The C2 regression guard: a crashed meeting session's mic AND system
    /// tracks must both be promoted to final (the data-loss bug that dropped
    /// the system track).
    #[tokio::test]
    async fn recovery_promotes_all_source_artifacts() {
        let pool = test_pool().await;
        let dir = std::env::temp_dir().join(format!("arya-rec-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let session_id = seed_session(&pool, &dir, &["microphone", "system"]).await;

        recover_artifacts(&pool, &session_id).await.unwrap();

        let finals = sqlx::query_as::<_, (String, String)>(
            "SELECT source, status FROM audio_artifacts WHERE session_id = ?1 ORDER BY source",
        )
        .bind(&session_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(finals.len(), 2);
        assert!(
            finals.iter().all(|(_, status)| status == "final"),
            "both tracks must be final: {finals:?}"
        );
        // Each promoted to <source>.wav with real bytes.
        assert!(dir.join("microphone.wav").exists());
        assert!(dir.join("system.wav").exists());
        let session_status =
            sqlx::query_scalar::<_, String>("SELECT status FROM recording_sessions WHERE id = ?1")
                .bind(&session_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(session_status, "finished");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A meeting-mode session with two partial artifacts must appear ONCE in
    /// the recovery scan, not once per source.
    #[tokio::test]
    async fn scan_deduplicates_multi_source_sessions() {
        let pool = test_pool().await;
        let dir = std::env::temp_dir().join(format!("arya-rec-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let session_id = seed_session(&pool, &dir, &["microphone", "system"]).await;

        let rows = scan_recoverable_inner(&pool).await.unwrap();
        let hits: Vec<_> = rows.iter().filter(|r| r.session_id == session_id).collect();
        assert_eq!(hits.len(), 1, "one session must scan to one row: {rows:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// One silent/empty track must not block recovering the other.
    #[tokio::test]
    async fn recovery_skips_empty_track_but_keeps_the_good_one() {
        let pool = test_pool().await;
        let dir = std::env::temp_dir().join(format!("arya-rec-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let session_id = seed_session(&pool, &dir, &["microphone", "system"]).await;
        // Truncate the system track to a header-only (empty) file.
        std::fs::write(dir.join("system.partial.wav"), vec![0u8; 44]).unwrap();

        let note_id = recover_artifacts(&pool, &session_id).await.unwrap();
        assert!(!note_id.is_empty());

        let mic = sqlx::query_scalar::<_, String>(
            "SELECT status FROM audio_artifacts WHERE session_id = ?1 AND source = 'microphone'",
        )
        .bind(&session_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        let sys = sqlx::query_scalar::<_, String>(
            "SELECT status FROM audio_artifacts WHERE session_id = ?1 AND source = 'system'",
        )
        .bind(&session_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(mic, "final", "the good mic track must recover");
        assert_eq!(
            sys, "partial",
            "the empty system track stays partial (skipped)"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn discard_removes_artifacts_and_marks_session_discarded() {
        let pool = test_pool().await;
        let dir = std::env::temp_dir().join(format!("arya-rec-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let session_id = seed_session(&pool, &dir, &["microphone", "system"]).await;

        discard_recording_inner(&pool, &session_id).await.unwrap();

        assert!(
            !dir.join("microphone.partial.wav").exists(),
            "microphone partial should be removed"
        );
        assert!(
            !dir.join("system.partial.wav").exists(),
            "system partial should be removed"
        );
        let status =
            sqlx::query_scalar::<_, String>("SELECT status FROM recording_sessions WHERE id = ?1")
                .bind(&session_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "discarded");
        std::fs::remove_dir_all(&dir).ok();
    }
}
