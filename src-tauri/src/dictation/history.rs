//! Durable, idempotent dictation checkpoints. Raw text is saved before optional processing.
use crate::error::{AryaError, AryaResult};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};

static WRITER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attempt {
    pub id: String,
    #[serde(default)]
    pub checkpoint: i64,
    #[serde(skip)]
    pub database_saved: bool,
    pub raw_text: String,
    pub clean_text: String,
    pub translated_text: Option<String>,
    pub target_lang: Option<String>,
    pub app_bundle_id: Option<String>,
    pub duration_ms: i64,
    pub asr_ms: i64,
    pub created_at: String,
    pub delivery_status: String,
    /// The precise delivery verdict, e.g. "inserted" or "anchor_mismatch".
    #[serde(default)]
    pub delivery_verdict: Option<String>,
    /// Which mechanism delivered the text, when one did.
    #[serde(default)]
    pub delivery_mechanism: Option<String>,
    pub error: Option<String>,
}
impl Attempt {
    /// Creates an empty, uniquely identified attempt before recognition begins.
    pub fn new(app_bundle_id: Option<String>) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            checkpoint: 0,
            database_saved: false,
            raw_text: String::new(),
            clean_text: String::new(),
            translated_text: None,
            target_lang: None,
            app_bundle_id,
            duration_ms: 0,
            asr_ms: 0,
            created_at: format!(
                "{:.3}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs_f64()
            ),
            delivery_status: "recorded".into(),
            delivery_verdict: None,
            delivery_mechanism: None,
            error: None,
        }
    }
}

async fn upsert(pool: &SqlitePool, row: &Attempt) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO dictation_history (id,raw_text,clean_text,translated_text,target_lang,app_bundle_id,duration_ms,asr_ms,created_at,delivery_status,delivery_verdict,delivery_mechanism,error,checkpoint)
        SELECT ?1,?2,?3,?4,?5,?6,?7,?8,strftime('%Y-%m-%dT%H:%M:%fZ',?9,'unixepoch'),?10,?11,?12,?13,?14 WHERE NOT EXISTS(SELECT 1 FROM deleted_dictation_attempts WHERE id=?1)
        ON CONFLICT(id) DO UPDATE SET raw_text=excluded.raw_text,clean_text=excluded.clean_text,translated_text=excluded.translated_text,target_lang=excluded.target_lang,duration_ms=excluded.duration_ms,asr_ms=excluded.asr_ms,delivery_status=excluded.delivery_status,delivery_verdict=excluded.delivery_verdict,delivery_mechanism=excluded.delivery_mechanism,error=excluded.error,checkpoint=excluded.checkpoint WHERE excluded.checkpoint > dictation_history.checkpoint")
        .bind(&row.id).bind(&row.raw_text).bind(&row.clean_text).bind(&row.translated_text).bind(&row.target_lang).bind(&row.app_bundle_id).bind(row.duration_ms).bind(row.asr_ms).bind(&row.created_at).bind(&row.delivery_status).bind(&row.delivery_verdict).bind(&row.delivery_mechanism).bind(&row.error).bind(row.checkpoint).execute(pool).await?;
    Ok(())
}

fn journal_path(dir: &Path, id: &str) -> AryaResult<PathBuf> {
    let id = uuid::Uuid::parse_str(id).map_err(AryaError::from_display)?;
    Ok(dir.join("dictation-pending").join(format!("{id}.json")))
}

/// Returns true if history is in SQLite, false if safely queued for recovery.
/// An error means neither store accepted the checkpoint; callers must retain the text in the UI.
pub async fn persist(dir: &Path, pool: &SqlitePool, row: &mut Attempt) -> AryaResult<bool> {
    let _guard = WRITER.lock().await;
    row.checkpoint = row
        .checkpoint
        .checked_add(1)
        .ok_or("Dictation checkpoint overflow")?;
    let path = journal_path(dir, &row.id)?;
    // A journal must be updated before the database so an older retry cannot
    // overwrite a newer checkpoint following a crash.
    let data = serde_json::to_vec(row).map_err(AryaError::from_display)?;
    let journal = crate::db_retry::atomic_write(&path, &data).await;
    let mut result = upsert(pool, row).await;
    for _ in 0..2 {
        if result.as_ref().is_err_and(crate::db_retry::is_transient) {
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            result = upsert(pool, row).await;
        }
    }
    match result {
        Ok(()) => {
            if path.exists() {
                if let Err(error) = crate::db_retry::remove_durable(&path).await {
                    // The committed revision is authoritative; an old journal can only replay idempotently.
                    tracing::warn!(%error, "committed dictation journal cleanup will retry");
                }
            }
            Ok(true)
        }
        Err(error) if journal.is_ok() => {
            tracing::warn!(error=%error,"dictation checkpoint queued for recovery");
            Ok(false)
        }
        Err(error) => Err(format!(
            "History could not be saved ({error}); recovery file also failed: {}",
            journal.unwrap_err()
        )
        .into()),
    }
}

/// Replays acknowledged files idempotently and removes each only after its commit.
pub async fn recover(dir: &Path, pool: &SqlitePool) -> AryaResult<()> {
    let _guard = WRITER.lock().await;
    recover_locked(dir, pool).await
}
async fn pending_files(dir: &Path) -> AryaResult<Vec<PathBuf>> {
    let root = dir.join("dictation-pending");
    let mut entries = match tokio::fs::read_dir(&root).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut paths = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("json") {
            paths.push(path);
        }
    }
    Ok(paths)
}

async fn recover_file(dir: &Path, pool: &SqlitePool, path: &Path) -> AryaResult<()> {
    let metadata = tokio::fs::symlink_metadata(path).await?;
    if !metadata.is_file() || metadata.len() > 16 * 1024 * 1024 {
        return Err("Invalid dictation recovery file".into());
    }
    let bytes = tokio::fs::read(path).await?;
    let row: Attempt = serde_json::from_slice(&bytes).map_err(AryaError::from_display)?;
    if journal_path(dir, &row.id)? != path {
        return Err("Invalid dictation recovery identifier".into());
    }
    upsert(pool, &row).await.map_err(AryaError::from_display)?;
    crate::db_retry::remove_durable(path).await
}

async fn recover_locked(dir: &Path, pool: &SqlitePool) -> AryaResult<()> {
    let mut failures = 0;
    for path in pending_files(dir).await? {
        if recover_file(dir, pool, &path).await.is_err() {
            failures += 1;
        }
    }
    if failures > 0 {
        return Err(format!("{failures} dictation recovery file(s) could not be restored. They remain on disk; saved history is still available.").into());
    }
    Ok(())
}

/// Tombstones prevent in-flight checkpoints and replay from resurrecting deleted text.
pub async fn delete(dir: &Path, pool: &SqlitePool, id: Option<&str>) -> AryaResult<()> {
    let _guard = WRITER.lock().await;
    // Deletion is authoritative even when a recovery file is damaged. Tombstone
    // its filename identity before removing it so later replay cannot resurrect it.
    let paths = pending_files(dir).await?;
    let mut tx = pool.begin().await.map_err(AryaError::from_display)?;
    if let Some(id) = id {
        sqlx::query("INSERT OR IGNORE INTO deleted_dictation_attempts(id) VALUES(?)")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(AryaError::from_display)?;
        sqlx::query("DELETE FROM dictation_history WHERE id=?")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(AryaError::from_display)?;
    } else {
        sqlx::query(
            "INSERT OR IGNORE INTO deleted_dictation_attempts(id) SELECT id FROM dictation_history",
        )
        .execute(&mut *tx)
        .await
        .map_err(AryaError::from_display)?;
        sqlx::query("DELETE FROM dictation_history")
            .execute(&mut *tx)
            .await
            .map_err(AryaError::from_display)?;
    }
    for path in &paths {
        if let Some(candidate) = path.file_stem().and_then(|s| s.to_str()) {
            if uuid::Uuid::parse_str(candidate).is_ok() && id.is_none_or(|id| id == candidate) {
                sqlx::query("INSERT OR IGNORE INTO deleted_dictation_attempts(id) VALUES(?)")
                    .bind(candidate)
                    .execute(&mut *tx)
                    .await
                    .map_err(AryaError::from_display)?;
            }
        }
    }
    tx.commit().await.map_err(AryaError::from_display)?;
    for path in paths {
        if id.is_none_or(|id| path.file_stem().and_then(|s| s.to_str()) == Some(id)) {
            crate::db_retry::remove_durable(&path).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn damaged_journal_does_not_block_sibling_recovery_or_deletion() {
        let dir =
            std::env::temp_dir().join(format!("arya-damaged-history-{}", uuid::Uuid::new_v4()));
        let pool = crate::db::test_pool().await;
        let mut existing = Attempt::new(None);
        persist(&dir, &pool, &mut existing).await.unwrap();
        let pending = Attempt::new(None);
        let damaged = Attempt::new(None);
        crate::db_retry::atomic_write(
            &journal_path(&dir, &pending.id).unwrap(),
            &serde_json::to_vec(&pending).unwrap(),
        )
        .await
        .unwrap();
        crate::db_retry::atomic_write(&journal_path(&dir, &damaged.id).unwrap(), b"broken json")
            .await
            .unwrap();
        assert!(recover(&dir, &pool).await.is_err());
        let count: (i64,) = sqlx::query_as("SELECT count(*) FROM dictation_history")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count.0, 2);
        assert!(journal_path(&dir, &damaged.id).unwrap().exists());
        delete(&dir, &pool, None).await.unwrap();
        assert!(pending_files(&dir).await.unwrap().is_empty());
        let mut late = damaged;
        late.raw_text = "late private text".into();
        persist(&dir, &pool, &mut late).await.unwrap();
        let count: (i64,) = sqlx::query_as("SELECT count(*) FROM dictation_history")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count.0, 0);
    }

    #[tokio::test]
    async fn stale_journal_cannot_overwrite_a_newer_committed_checkpoint() {
        let dir = std::env::temp_dir().join(format!("arya-checkpoint-{}", uuid::Uuid::new_v4()));
        let pool = crate::db::test_pool().await;
        let mut row = Attempt::new(None);
        row.raw_text = "recognized".into();
        persist(&dir, &pool, &mut row).await.unwrap();
        let old = row.clone();
        row.clean_text = "final text".into();
        row.delivery_status = "confirmed".into();
        persist(&dir, &pool, &mut row).await.unwrap();
        crate::db_retry::atomic_write(
            &journal_path(&dir, &row.id).unwrap(),
            &serde_json::to_vec(&old).unwrap(),
        )
        .await
        .unwrap();
        recover(&dir, &pool).await.unwrap();
        let result: (String, String) =
            sqlx::query_as("SELECT clean_text,delivery_status FROM dictation_history WHERE id=?")
                .bind(&row.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(result, ("final text".into(), "confirmed".into()));
    }

    #[tokio::test]
    async fn the_delivery_verdict_and_mechanism_round_trip() {
        let dir = std::env::temp_dir().join(format!("arya-verdict-{}", uuid::Uuid::new_v4()));
        let pool = crate::db::test_pool().await;
        let mut row = Attempt::new(None);
        row.raw_text = "recognized".into();
        row.clean_text = "final text".into();
        row.delivery_status = "unconfirmed".into();
        row.delivery_verdict = Some("anchor_mismatch".into());
        row.delivery_mechanism = Some("command_v".into());
        persist(&dir, &pool, &mut row).await.unwrap();
        let stored: (String, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT delivery_status,delivery_verdict,delivery_mechanism FROM dictation_history WHERE id=?",
        )
        .bind(&row.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored.0, "unconfirmed");
        assert_eq!(stored.1.as_deref(), Some("anchor_mismatch"));
        assert_eq!(stored.2.as_deref(), Some("command_v"));
    }

    #[tokio::test]
    async fn failed_database_preserves_multiline_unicode_and_replays_once() {
        let dir = std::env::temp_dir().join(format!("arya-history-{}", uuid::Uuid::new_v4()));
        let failed = crate::db::test_pool().await;
        failed.close().await;
        let mut row = Attempt::new(None);
        row.raw_text = "你好\nline two 😀".into();
        row.clean_text = row.raw_text.clone();
        assert!(!persist(&dir, &failed, &mut row).await.unwrap());
        let pool = crate::db::test_pool().await;
        recover(&dir, &pool).await.unwrap();
        recover(&dir, &pool).await.unwrap();
        let rows: Vec<(String,)> = sqlx::query_as("SELECT raw_text FROM dictation_history")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(rows, vec![(row.raw_text,)]);
    }
    #[tokio::test]
    async fn deleted_attempt_cannot_be_recreated_by_a_late_checkpoint() {
        let dir = std::env::temp_dir().join(format!("arya-history-{}", uuid::Uuid::new_v4()));
        let pool = crate::db::test_pool().await;
        let mut row = Attempt::new(None);
        row.raw_text = "private".into();
        persist(&dir, &pool, &mut row).await.unwrap();
        delete(&dir, &pool, Some(&row.id)).await.unwrap();
        row.delivery_status = "confirmed".into();
        persist(&dir, &pool, &mut row).await.unwrap();
        let count: (i64,) = sqlx::query_as("SELECT count(*) FROM dictation_history")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count.0, 0);
    }
    #[tokio::test]
    async fn a_retranscription_replaces_the_text_but_keeps_the_delivery_outcome() {
        let dir = std::env::temp_dir().join(format!("arya-retranscribe-{}", uuid::Uuid::new_v4()));
        let pool = crate::db::test_pool().await;
        let mut original = Attempt::new(Some("com.example.app".into()));
        original.raw_text = "teh wrong words".into();
        original.clean_text = "teh wrong words".into();
        original.delivery_status = "unconfirmed".into();
        original.delivery_verdict = Some("unverified".into());
        original.delivery_mechanism = Some("command_v".into());
        original.error = Some("could not confirm".into());
        persist(&dir, &pool, &mut original).await.unwrap();

        // Rebuild the attempt from its stored row, as `retranscribe` does.
        let (checkpoint, status, verdict, mechanism, created): (
            i64,
            String,
            Option<String>,
            Option<String>,
            String,
        ) = sqlx::query_as(
            "SELECT checkpoint, delivery_status, delivery_verdict, delivery_mechanism,
                    strftime('%s', created_at) FROM dictation_history WHERE id=?",
        )
        .bind(&original.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        let mut again = Attempt::new(Some("com.example.app".into()));
        again.id = original.id.clone();
        again.checkpoint = checkpoint;
        again.raw_text = "the right words".into();
        again.clean_text = "The right words.".into();
        again.delivery_status = status;
        again.delivery_verdict = verdict;
        again.delivery_mechanism = mechanism;
        again.created_at = created;
        persist(&dir, &pool, &mut again).await.unwrap();

        let stored: (String, String, String, Option<String>, Option<String>, i64) = sqlx::query_as(
            "SELECT raw_text, clean_text, delivery_status, delivery_verdict, error, checkpoint
             FROM dictation_history WHERE id=?",
        )
        .bind(&original.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored.0, "the right words");
        assert_eq!(stored.1, "The right words.");
        assert_eq!(stored.2, "unconfirmed");
        assert_eq!(stored.3.as_deref(), Some("unverified"));
        assert_eq!(stored.4, None, "the old delivery error no longer applies");
        assert!(stored.5 > checkpoint);
        let rows: (i64,) = sqlx::query_as("SELECT count(*) FROM dictation_history")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows.0, 1, "re-transcribing must not create a second row");
    }
    #[tokio::test]
    async fn failed_replay_keeps_original_checkpoint() {
        let dir = std::env::temp_dir().join(format!("arya-history-{}", uuid::Uuid::new_v4()));
        let pool = crate::db::test_pool().await;
        pool.close().await;
        let mut row = Attempt::new(None);
        persist(&dir, &pool, &mut row).await.unwrap();
        assert!(recover(&dir, &pool).await.is_err());
        assert!(journal_path(&dir, &row.id).unwrap().exists());
    }
}
