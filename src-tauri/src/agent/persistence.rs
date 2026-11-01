//! Durable, idempotent assistant-turn journal and transactional completion.
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::SqlitePool;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct PendingTurn {
    pub id: String,
    pub session_id: String,
    pub content: Value,
    pub finish_reason: String,
}

/// Replace a journal entry only after the complete new snapshot reaches disk.
pub(super) fn journal(dir: &Path, turn: &PendingTurn) -> crate::error::AryaResult<()> {
    uuid::Uuid::parse_str(&turn.id).map_err(crate::error::AryaError::from_display)?;
    crate::db_retry::prepare_durable_parent(dir)?;
    let path = dir.join(format!("{}.json", turn.id));
    let temporary = dir.join(format!("{}.tmp", turn.id));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    file.write_all(&serde_json::to_vec(turn)?)?;
    file.sync_all()?;
    std::fs::rename(temporary, path)?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

pub(super) fn remove_journal(dir: &Path, id: &str) -> crate::error::AryaResult<()> {
    uuid::Uuid::parse_str(id).map_err(crate::error::AryaError::from_display)?;
    match std::fs::remove_file(dir.join(format!("{id}.json"))) {
        Ok(()) => std::fs::File::open(dir)?.sync_all().map_err(Into::into),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// All completion state commits together; retries reuse the same message id.
pub(super) async fn commit(pool: &SqlitePool, turn: &PendingTurn) -> crate::error::AryaResult<()> {
    let mut tx = pool.begin().await?;
    let mut content = turn.content.clone();
    content["finishReason"] = Value::String(turn.finish_reason.clone());
    sqlx::query(
        "INSERT INTO agent_messages (id, session_id, role, content_json, created_at)
        VALUES (?1, ?2, 'assistant', ?3, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
        ON CONFLICT(id) DO UPDATE SET content_json = excluded.content_json",
    )
    .bind(&turn.id)
    .bind(&turn.session_id)
    .bind(content.to_string())
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE agent_sessions SET updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1")
        .bind(&turn.session_id).execute(&mut *tx).await?;
    let status = match turn.finish_reason.as_str() {
        "stop" => "done",
        "aborted" => "cancelled",
        _ => "failed",
    };
    sqlx::query("UPDATE routine_runs SET status = ?2, detail = ?3 WHERE session_id = ?1 AND status = 'running'")
        .bind(&turn.session_id).bind(status).bind(if status == "done" { None } else { Some(&turn.finish_reason) })
        .execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

/// Replays journals after a restart or failed write, without resurrecting deleted sessions.
pub(super) async fn recover(
    pool: &SqlitePool,
    dir: &Path,
    active: &[String],
) -> crate::error::AryaResult<()> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let turn: PendingTurn = serde_json::from_slice(&std::fs::read(&path)?)?;
        uuid::Uuid::parse_str(&turn.id).map_err(crate::error::AryaError::from_display)?;
        if active.contains(&turn.session_id) {
            continue;
        }
        let exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_sessions WHERE id=?1")
            .bind(&turn.session_id)
            .fetch_one(pool)
            .await?;
        if exists > 0 {
            commit(pool, &turn).await?;
        }
        remove_journal(dir, &turn.id)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_pool;
    async fn fixture() -> (SqlitePool, PendingTurn) {
        let pool = test_pool().await;
        sqlx::query("INSERT INTO agent_sessions VALUES ('s','Session','ollama:test','sandboxed','now','now')").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO routines (id,title,prompt,model,interval_minutes,next_run_at,created_at) VALUES ('r','r','p','ollama:test',1,'now','now')").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO routine_runs VALUES ('run','r','s','running',NULL,'now')")
            .execute(&pool)
            .await
            .unwrap();
        let turn = PendingTurn {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: "s".into(),
            content: serde_json::json!({"text":"preserve me","tools":[]}),
            finish_reason: "aborted".into(),
        };
        (pool, turn)
    }
    #[tokio::test]
    async fn completion_is_atomic_and_replay_is_idempotent() {
        let (pool, turn) = fixture().await;
        sqlx::query("CREATE TRIGGER fail_completion BEFORE UPDATE ON routine_runs BEGIN SELECT RAISE(FAIL, 'synthetic failure'); END").execute(&pool).await.unwrap();
        assert!(commit(&pool, &turn).await.is_err());
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_messages")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0, "failed completion must roll back the message too");
        sqlx::query("DROP TRIGGER fail_completion")
            .execute(&pool)
            .await
            .unwrap();
        commit(&pool, &turn).await.unwrap();
        commit(&pool, &turn).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_messages")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
        let status: String = sqlx::query_scalar("SELECT status FROM routine_runs")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "cancelled");
    }
    #[tokio::test]
    async fn journal_survives_failed_commit_and_recovers_once() {
        let (pool, turn) = fixture().await;
        let dir = std::env::temp_dir().join(format!("arya-agent-journal-{}", uuid::Uuid::new_v4()));
        journal(&dir, &turn).unwrap();
        sqlx::query("CREATE TRIGGER fail_completion BEFORE UPDATE ON routine_runs BEGIN SELECT RAISE(FAIL, 'synthetic failure'); END").execute(&pool).await.unwrap();
        assert!(recover(&pool, &dir, &[]).await.is_err());
        assert!(dir.join(format!("{}.json", turn.id)).exists());
        sqlx::query("DROP TRIGGER fail_completion")
            .execute(&pool)
            .await
            .unwrap();
        recover(&pool, &dir, &[]).await.unwrap();
        recover(&pool, &dir, &[]).await.unwrap();
        let content: String = sqlx::query_scalar("SELECT content_json FROM agent_messages")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(content.contains("preserve me"));
        assert!(!dir.join(format!("{}.json", turn.id)).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
