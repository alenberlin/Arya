//! Short-lived storage of dictation audio, so a dictation whose transcript is
//! wrong, missing or never delivered can be transcribed again.
//!
//! Voice is sensitive, so retention is deliberately narrow: audio is kept only
//! for dictations that were not confirmed as inserted, plus the most recent
//! few of any outcome. Deleting a history row deletes its audio, and nothing
//! here ever leaves the device.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use sqlx::SqlitePool;

use crate::audio::wav_file::{WavFileError, WavSink};
use crate::error::{AryaError, AryaResult};
use crate::speech::AudioClip;

use super::history::{self, Attempt};

/// How many of the newest clips are kept whatever their outcome.
pub const KEEP_RECENT: usize = 10;

/// Directory under the app data dir that holds the clips.
pub fn dir(app_data: &Path) -> PathBuf {
    app_data.join("dictation-audio")
}

fn path_for(dir: &Path, id: &str) -> AryaResult<PathBuf> {
    // The id becomes a file name: only canonical UUIDs are accepted.
    let id = uuid::Uuid::parse_str(id).map_err(AryaError::from_display)?;
    Ok(dir.join(format!("{id}.wav")))
}

/// Writes the clip as a 16 kHz mono WAV, atomically (partial file, then rename).
pub fn save(dir: &Path, id: &str, clip: &AudioClip) -> AryaResult<()> {
    let path = path_for(dir, id)?;
    let mut sink = WavSink::create(&path, AudioClip::SAMPLE_RATE, 1).map_err(wav_error)?;
    sink.write_f32(&clip.samples).map_err(wav_error)?;
    sink.finalize(&path).map_err(wav_error)
}

fn wav_error(error: WavFileError) -> AryaError {
    AryaError::from_display(error)
}

/// Loads a stored clip.
pub fn load(dir: &Path, id: &str) -> AryaResult<AudioClip> {
    let path = path_for(dir, id)?;
    crate::audio::wav_file::load_normalized(&path).map_err(wav_error)
}

/// Whether audio is stored for `id`.
pub fn exists(dir: &Path, id: &str) -> bool {
    path_for(dir, id).is_ok_and(|path| path.is_file())
}

/// Deletes the clip for `id`, if any.
pub fn remove(dir: &Path, id: &str) {
    if let Ok(path) = path_for(dir, id) {
        if let Err(error) = std::fs::remove_file(&path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%error, "dictation audio could not be deleted");
            }
        }
    }
}

/// Deletes every stored clip (history was cleared).
pub fn remove_all(dir: &Path) {
    if let Err(error) = std::fs::remove_dir_all(dir) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(%error, "dictation audio could not be cleared");
        }
    }
}

/// A stored clip as the retention policy sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredClip {
    pub id: String,
    pub modified: SystemTime,
}

/// Every complete clip on disk. Interrupted partial writes are not listed.
pub fn list(dir: &Path) -> Vec<StoredClip> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("wav") {
                return None;
            }
            let id = path.file_stem()?.to_str()?.to_string();
            uuid::Uuid::parse_str(&id).ok()?;
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some(StoredClip { id, modified })
        })
        .collect()
}

/// The clips to delete: everything that is neither protected nor among the
/// `keep_recent` newest.
pub fn plan_prune(
    clips: &[StoredClip],
    protected: &HashSet<String>,
    keep_recent: usize,
) -> Vec<String> {
    let mut newest_first: Vec<&StoredClip> = clips.iter().collect();
    newest_first.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.id.cmp(&b.id)));
    newest_first
        .into_iter()
        .skip(keep_recent)
        .filter(|clip| !protected.contains(&clip.id))
        .map(|clip| clip.id.clone())
        .collect()
}

/// Applies the retention policy against the history table.
pub async fn prune(dir: &Path, pool: &SqlitePool) -> AryaResult<usize> {
    let clips = list(dir);
    if clips.len() <= KEEP_RECENT {
        // Even protected clips are only worth looking up when something could go.
        return Ok(0);
    }
    let unconfirmed: Vec<(String,)> =
        sqlx::query_as("SELECT id FROM dictation_history WHERE delivery_status != 'confirmed'")
            .fetch_all(pool)
            .await
            .map_err(AryaError::from_display)?;
    let protected: HashSet<String> = unconfirmed.into_iter().map(|(id,)| id).collect();
    let doomed = plan_prune(&clips, &protected, KEEP_RECENT);
    for id in &doomed {
        remove(dir, id);
    }
    Ok(doomed.len())
}

/// Turns clips that have no history row, left by a dictation that died before
/// its first checkpoint, into failed history entries that can be re-transcribed.
/// Clips of deleted dictations are removed instead. Run once at startup, when
/// no dictation can be in progress.
pub async fn recover_orphans(app_data: &Path, dir: &Path, pool: &SqlitePool) -> AryaResult<usize> {
    let mut recovered = 0;
    for clip in list(dir) {
        let has_row: Option<(i64,)> =
            sqlx::query_as("SELECT 1 FROM dictation_history WHERE id = ?1")
                .bind(&clip.id)
                .fetch_optional(pool)
                .await
                .map_err(AryaError::from_display)?;
        if has_row.is_some() {
            continue;
        }
        let deleted: Option<(i64,)> =
            sqlx::query_as("SELECT 1 FROM deleted_dictation_attempts WHERE id = ?1")
                .bind(&clip.id)
                .fetch_optional(pool)
                .await
                .map_err(AryaError::from_display)?;
        if deleted.is_some() {
            // The user deleted this dictation; its audio must not outlive it.
            remove(dir, &clip.id);
            continue;
        }
        let duration_ms = match load(dir, &clip.id) {
            Ok(audio) => (audio.duration_secs() * 1000.0) as i64,
            Err(error) => {
                tracing::warn!(%error, "unreadable dictation audio removed");
                remove(dir, &clip.id);
                continue;
            }
        };
        let mut attempt = Attempt::new(None);
        attempt.id = clip.id.clone();
        attempt.duration_ms = duration_ms;
        attempt.created_at = format!(
            "{:.3}",
            clip.modified
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64()
        );
        attempt.delivery_status = "failed".into();
        attempt.delivery_verdict = Some("failed".into());
        attempt.error = Some(
            "Recovered recording from an interrupted dictation. Re-transcribe to get its text."
                .into(),
        );
        history::persist(app_data, pool, &mut attempt).await?;
        recovered += 1;
    }
    Ok(recovered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn temp() -> PathBuf {
        std::env::temp_dir().join(format!("arya-audio-store-{}", uuid::Uuid::new_v4()))
    }

    fn clip(seconds: f32) -> AudioClip {
        let n = (seconds * AudioClip::SAMPLE_RATE as f32) as usize;
        AudioClip {
            samples: (0..n).map(|i| ((i % 100) as f32 / 100.0) - 0.5).collect(),
        }
    }

    fn stored(id: &str, age_secs: u64) -> StoredClip {
        StoredClip {
            id: id.into(),
            modified: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 - age_secs),
        }
    }

    #[test]
    fn a_saved_clip_round_trips_within_quantisation() {
        let dir = temp();
        let id = uuid::Uuid::new_v4().to_string();
        let original = clip(1.5);
        save(&dir, &id, &original).unwrap();
        assert!(exists(&dir, &id));
        let loaded = load(&dir, &id).unwrap();
        assert_eq!(loaded.samples.len(), original.samples.len());
        let worst = original
            .samples
            .iter()
            .zip(&loaded.samples)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(worst < 1e-3, "worst error {worst}");
        remove(&dir, &id);
        assert!(!exists(&dir, &id));
        remove_all(&dir);
    }

    #[test]
    fn ids_that_are_not_uuids_never_become_paths() {
        let dir = temp();
        for bad in ["../escape", "a/b", "", "not-a-uuid"] {
            assert!(save(&dir, bad, &clip(0.1)).is_err(), "{bad:?}");
            assert!(!exists(&dir, bad));
        }
        assert!(!dir.exists(), "nothing may be created for a rejected id");
    }

    #[test]
    fn prune_keeps_the_newest_and_everything_protected() {
        let clips: Vec<StoredClip> = (0..6).map(|i| stored(&format!("c{i}"), i * 10)).collect();
        // c0 is newest ... c5 oldest.
        let protected: HashSet<String> = ["c4".to_string()].into();
        let mut doomed = plan_prune(&clips, &protected, 2);
        doomed.sort();
        assert_eq!(doomed, vec!["c2", "c3", "c5"]);
    }

    #[test]
    fn prune_removes_nothing_when_within_the_recent_window() {
        let clips: Vec<StoredClip> = (0..3).map(|i| stored(&format!("c{i}"), i)).collect();
        assert!(plan_prune(&clips, &HashSet::new(), 10).is_empty());
    }

    #[tokio::test]
    async fn only_unconfirmed_and_recent_clips_survive_a_prune() {
        let dir = temp();
        let pool = crate::db::test_pool().await;
        let app_data = temp();
        let mut ids = Vec::new();
        for i in 0..(KEEP_RECENT + 4) {
            let mut attempt = Attempt::new(None);
            attempt.raw_text = format!("t{i}");
            // The first two (oldest) failed, the rest were confirmed.
            attempt.delivery_status = if i < 2 { "failed" } else { "confirmed" }.into();
            history::persist(&app_data, &pool, &mut attempt)
                .await
                .unwrap();
            save(&dir, &attempt.id, &clip(0.2)).unwrap();
            // Distinct modification times, oldest first.
            let path = path_for(&dir, &attempt.id).unwrap();
            let when = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000 + i as u64);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(when)
                .unwrap();
            ids.push(attempt.id);
        }
        let removed = prune(&dir, &pool).await.unwrap();
        assert_eq!(
            removed, 2,
            "two confirmed old clips fall outside the window"
        );
        assert!(
            exists(&dir, &ids[0]) && exists(&dir, &ids[1]),
            "failed rows keep audio"
        );
        assert!(!exists(&dir, &ids[2]) && !exists(&dir, &ids[3]));
        for id in &ids[4..] {
            assert!(exists(&dir, id));
        }
        remove_all(&dir);
    }

    #[tokio::test]
    async fn an_orphan_clip_becomes_a_failed_history_entry_once() {
        let dir = temp();
        let app_data = temp();
        let pool = crate::db::test_pool().await;
        let id = uuid::Uuid::new_v4().to_string();
        save(&dir, &id, &clip(2.0)).unwrap();
        assert_eq!(recover_orphans(&app_data, &dir, &pool).await.unwrap(), 1);
        assert_eq!(recover_orphans(&app_data, &dir, &pool).await.unwrap(), 0);
        let row: (String, String, i64, Option<String>) = sqlx::query_as(
            "SELECT delivery_status, raw_text, duration_ms, error FROM dictation_history WHERE id=?",
        )
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, "failed");
        assert_eq!(row.1, "");
        assert!((1990..=2010).contains(&row.2), "duration {}", row.2);
        assert!(row.3.unwrap().contains("Re-transcribe"));
        assert!(
            exists(&dir, &id),
            "the audio stays so it can be transcribed"
        );
        remove_all(&dir);
    }

    #[tokio::test]
    async fn the_clip_of_a_deleted_dictation_is_not_resurrected() {
        let dir = temp();
        let app_data = temp();
        let pool = crate::db::test_pool().await;
        let mut attempt = Attempt::new(None);
        history::persist(&app_data, &pool, &mut attempt)
            .await
            .unwrap();
        history::delete(&app_data, &pool, Some(&attempt.id))
            .await
            .unwrap();
        save(&dir, &attempt.id, &clip(0.5)).unwrap();
        assert_eq!(recover_orphans(&app_data, &dir, &pool).await.unwrap(), 0);
        assert!(!exists(&dir, &attempt.id), "its audio is deleted too");
        let count: (i64,) = sqlx::query_as("SELECT count(*) FROM dictation_history")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count.0, 0);
        remove_all(&dir);
    }
}
