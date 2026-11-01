//! Bounded retries and crash-durable atomic file operations for user data.

use std::path::Path;
use std::time::Duration;

use sqlx::SqlitePool;
use tokio::time::sleep;
use tracing::warn;

use crate::error::{AryaError, AryaResult};

/// Default maximum attempts, including the initial write.
pub const DEFAULT_MAX_ATTEMPTS: u32 = 3;
/// Base delay; doubled each retry with light jitter.
pub const BASE_BACKOFF: Duration = Duration::from_millis(80);
/// Cap so the longest retry waits for at most a quarter-second.
pub const MAX_BACKOFF: Duration = Duration::from_millis(250);

/// Returns true when the SQLite error looks like a transient lock / busy
/// condition rather than a logical SQL error (constraint violation, bad
/// query). Logical errors should fail fast so the caller can correct them.
pub fn is_transient(err: &sqlx::Error) -> bool {
    match err {
        sqlx::Error::Database(db_err) => {
            // SQLITE_BUSY = 5, SQLITE_LOCKED = 6, SQLITE_BUSY_SNAPSHOT = 517.
            // Anything that hints "try again" rather than "your SQL is wrong".
            db_err.code().as_deref() == Some("5")
                || db_err.code().as_deref() == Some("6")
                || db_err.code().as_deref() == Some("517")
        }
        sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed => true,
        sqlx::Error::Io(_) => true,
        _ => false,
    }
}

/// Run `op`, retrying transient SQLite errors with exponential backoff.
/// Non-transient errors are returned immediately so the caller can surface
/// them. The future factory returns a fresh future per attempt so retries
/// don't share state with the first try.
pub async fn write_with_retry<F, T>(pool: SqlitePool, op: F) -> AryaResult<T>
where
    F: Fn(SqlitePool) -> futures_util::future::BoxFuture<'static, Result<T, sqlx::Error>>,
{
    let mut attempt: u32 = 0;
    let mut backoff = BASE_BACKOFF;
    loop {
        let next = op(pool.clone());
        match next.await {
            Ok(value) => return Ok(value),
            Err(err) if attempt + 1 < DEFAULT_MAX_ATTEMPTS && is_transient(&err) => {
                attempt += 1;
                warn!(
                    attempt,
                    max = DEFAULT_MAX_ATTEMPTS,
                    backoff_ms = backoff.as_millis() as u64,
                    error = %err,
                    "db_retry: transient error; retrying"
                );
                sleep(backoff).await;
                // Mild jitter: ±20%.
                let jitter_ms = (backoff.as_millis() as f64 * 0.2) as u64;
                let jitter = Duration::from_millis(jitter_ms);
                backoff = (backoff * 2 + jitter).min(MAX_BACKOFF);
            }
            Err(err) => return Err(AryaError::from_display(err)),
        }
    }
}

/// Creates private recovery directories and persists every newly created directory link.
pub(crate) fn prepare_durable_parent(parent: &Path) -> std::io::Result<()> {
    let mut missing = Vec::new();
    let mut cursor = parent;
    while !cursor.exists() {
        missing.push(cursor.to_owned());
        cursor = cursor
            .parent()
            .ok_or_else(|| std::io::Error::other("directory has no ancestor"))?;
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(parent)?;
    // Syncing a new directory's contents does not persist its link in its parent.
    // Commit every newly created ancestor before acknowledging a recovery file.
    for directory in missing.iter().rev() {
        if let Some(ancestor) = directory.parent() {
            std::fs::File::open(ancestor)?.sync_all()?;
        }
    }
    Ok(())
}

/// Atomically replaces a file and synchronizes both its data and directory entry.
/// Writers of the same logical record must serialize their calls.
pub async fn atomic_write(path: &Path, data: &[u8]) -> AryaResult<()> {
    let path = path.to_owned();
    let data = data.to_vec();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        use std::io::Write;
        let parent = path
            .parent()
            .ok_or_else(|| std::io::Error::other("file has no parent"))?;
        prepare_durable_parent(parent)?;
        let temp = parent.join(format!(".pending-{}", uuid::Uuid::new_v4()));
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let result = (|| {
            let mut file = options.open(&temp)?;
            file.write_all(&data)?;
            file.sync_all()?;
            std::fs::rename(&temp, &path)?;
            std::fs::File::open(parent)?.sync_all()
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    })
    .await
    .map_err(AryaError::from_display)?
    .map_err(AryaError::from_display)
}

/// Removes an acknowledged journal record and synchronizes the removal.
pub async fn remove_durable(path: &Path) -> AryaResult<()> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        std::fs::remove_file(&path)?;
        if let Some(parent) = path.parent() {
            std::fs::File::open(parent)?.sync_all()?;
        }
        Ok(())
    })
    .await
    .map_err(AryaError::from_display)?
    .map_err(AryaError::from_display)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_transient_and_logical() {
        // PoolTimedOut and PoolClosed are transient.
        assert!(is_transient(&sqlx::Error::PoolTimedOut));
        assert!(is_transient(&sqlx::Error::PoolClosed));
        // RowNotFound is logical, not transient.
        assert!(!is_transient(&sqlx::Error::RowNotFound));
        // Configuration errors are logical, not transient.
        assert!(!is_transient(&sqlx::Error::Configuration(
            "not a transient err".into(),
        )));
    }

    #[tokio::test]
    async fn atomic_replace_preserves_multiline_unicode() {
        let dir = std::env::temp_dir().join(format!("arya-atomic-{}", uuid::Uuid::new_v4()));
        let path = dir.join("pending/nested/record.json");
        atomic_write(&path, b"old").await.unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(path.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
        atomic_write(&path, "new\n你好".as_bytes()).await.unwrap();
        assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), "new\n你好");
        remove_durable(&path).await.unwrap();
        assert!(!path.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
