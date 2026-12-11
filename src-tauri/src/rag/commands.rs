//! RAG commands: reindex the workspace, semantic search, and the status the
//! settings UI shows.

use std::collections::HashMap;

use sqlx::SqlitePool;
use tauri::{AppHandle, Emitter, State};

use super::embed::{
    embed, upgrade_stale_blocking, Embedder, OllamaEmbedder, Purpose, EMBED_SCHEME,
    WORKSPACE_SCHEME,
};
use super::{blob_to_f32, chunk_text, cosine, f32_to_blob, SearchHit};

/// Request-owned parsed chunk snapshot. No global data can survive deletion.
struct CachedChunk {
    source_kind: String,
    source_id: String,
    title: String,
    content: String,
    embedding: Vec<f32>,
}

#[derive(Debug, serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RagStatus {
    pub embedder_available: bool,
    pub indexed_chunks: i64,
}

#[specta::specta]
#[tauri::command]
pub async fn rag_status(pool: State<'_, SqlitePool>) -> crate::error::AryaResult<RagStatus> {
    let count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM rag_chunks")
        .fetch_one(&*pool)
        .await
        .map_err(crate::error::AryaError::from_display)?;
    let available = tauri::async_runtime::spawn_blocking(|| {
        OllamaEmbedder::new(crate::provider::ollama_url()).is_available()
    })
    .await
    .unwrap_or(false);
    Ok(RagStatus {
        embedder_available: available,
        indexed_chunks: count,
    })
}

/// Removes the semantic-index rows for one deleted node (kind ∈ `note` |
/// `dictation` | `session`) so the
/// next query reflects the deletion. Every delete path must call this so a
/// deleted note/dictation/chat is truly gone, not still searchable.
pub async fn delete_for_node(
    pool: &SqlitePool,
    kind: &str,
    id: &str,
) -> crate::error::AryaResult<()> {
    sqlx::query("DELETE FROM rag_chunks WHERE source_kind = ?1 AND source_id = ?2")
        .bind(kind)
        .bind(id)
        .execute(pool)
        .await
        .map_err(crate::error::AryaError::from_display)?;
    Ok(())
}

/// Removes every semantic-index row of a kind (delete-all flows).
pub async fn delete_for_kind(pool: &SqlitePool, kind: &str) -> crate::error::AryaResult<()> {
    sqlx::query("DELETE FROM rag_chunks WHERE source_kind = ?1")
        .bind(kind)
        .execute(pool)
        .await
        .map_err(crate::error::AryaError::from_display)?;
    Ok(())
}

/// Rebuilds the index from all current notes, transcripts, dictation, and
/// agent sessions. Emits `rag:progress` as it goes.
#[specta::specta]
#[tauri::command]
pub async fn rag_reindex(
    app: AppHandle,
    pool: State<'_, SqlitePool>,
) -> crate::error::AryaResult<i64> {
    let pool = pool.inner().clone();
    tauri::async_runtime::spawn_blocking(move || reindex_blocking(&app, &pool))
        .await
        .map_err(crate::error::AryaError::from_display)?
}

/// Public wrapper for the debug-only dev hooks; compiled out of release, like
/// its only caller.
#[cfg(debug_assertions)]
pub fn reindex_blocking_public(
    app: &AppHandle,
    pool: &SqlitePool,
) -> crate::error::AryaResult<i64> {
    reindex_blocking(app, pool)
}

fn reindex_blocking(app: &AppHandle, pool: &SqlitePool) -> crate::error::AryaResult<i64> {
    let embedder = OllamaEmbedder::new(crate::provider::ollama_url());
    if !embedder.is_available() {
        return Err("local embedding model (Ollama) is not running".into());
    }

    let documents = tauri::async_runtime::block_on(collect_documents(pool))?;
    let _ = app.emit(
        "rag:progress",
        serde_json::json!({ "stage": "embedding", "total": documents.len() }),
    );

    let total = replace_index(pool, &documents, &embedder)?;

    let _ = app.emit(
        "rag:progress",
        serde_json::json!({ "stage": "done", "total": total }),
    );
    Ok(total)
}

/// One embedded passage, waiting to be written to the index.
pub(super) struct Staged {
    kind: String,
    id: String,
    title: String,
    content: String,
    blob: Vec<u8>,
}

/// Chunks and embeds `documents` into memory. Nothing touches the index here,
/// so an embedding failure leaves the stored index as it was.
pub(super) fn stage_documents(
    documents: &[Document],
    embedder: &dyn Embedder,
) -> crate::error::AryaResult<Vec<Staged>> {
    let mut staged: Vec<Staged> = Vec::new();
    for doc in documents {
        let chunks = doc.chunks();
        if chunks.is_empty() {
            continue;
        }
        let embeddings = embed(embedder, WORKSPACE_SCHEME, &chunks, Purpose::Document)?;
        if embeddings.len() != chunks.len() {
            return Err(crate::error::AryaError::message(format!(
                "embedding model returned {} rows for {} chunks",
                embeddings.len(),
                chunks.len()
            )));
        }
        for (chunk, embedding) in chunks.iter().zip(&embeddings) {
            staged.push(Staged {
                kind: doc.kind.clone(),
                id: doc.id.clone(),
                title: doc.title.clone(),
                content: chunk.clone(),
                blob: f32_to_blob(embedding),
            });
        }
    }
    Ok(staged)
}

/// Inserts the staged passages of every document in `documents` that is
/// still exactly as it was when it was embedded. Returns the rows written.
///
/// Call inside a transaction that has already written (and so holds SQLite's
/// writer lock): the sources are re-read under that lock, so a page edited or
/// deleted while it was being embedded can never be republished.
pub(super) async fn insert_still_current(
    tx: &mut sqlx::SqliteConnection,
    documents: &[Document],
    staged: &[Staged],
) -> crate::error::AryaResult<i64> {
    let current: HashMap<_, _> = collect_documents_on(&mut *tx)
        .await?
        .into_iter()
        .map(|doc| ((doc.kind.clone(), doc.id.clone()), doc))
        .collect();
    let valid: std::collections::HashSet<_> = documents
        .iter()
        .filter(|old| current.get(&(old.kind.clone(), old.id.clone())) == Some(*old))
        .map(|d| (d.kind.as_str(), d.id.as_str()))
        .collect();
    let mut total = 0_i64;
    for row in staged {
        if !valid.contains(&(row.kind.as_str(), row.id.as_str())) {
            continue;
        }
        total += 1;
        sqlx::query(
            "INSERT INTO rag_chunks
                 (id, source_kind, source_id, title, content, embedding, model, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&row.kind)
        .bind(&row.id)
        .bind(&row.title)
        .bind(&row.content)
        .bind(&row.blob)
        .bind(EMBED_SCHEME)
        .execute(&mut *tx)
        .await
        .map_err(crate::error::AryaError::from_display)?;
    }
    Ok(total)
}

fn replace_index(
    pool: &SqlitePool,
    documents: &[Document],
    embedder: &dyn Embedder,
) -> crate::error::AryaResult<i64> {
    // Embed everything into memory FIRST. Only once all embedding succeeds do we
    // touch the live index, and then in a single transaction — so a mid-run
    // Ollama failure leaves the existing index intact instead of emptying search.
    let staged = stage_documents(documents, embedder)?;

    let total = tauri::async_runtime::block_on(async {
        let mut tx = pool
            .begin()
            .await
            .map_err(crate::error::AryaError::from_display)?;
        // The DELETE acquires SQLite's writer lock before the sources are re-read.
        sqlx::query("DELETE FROM rag_chunks")
            .execute(&mut *tx)
            .await
            .map_err(crate::error::AryaError::from_display)?;
        let total = insert_still_current(&mut tx, documents, &staged).await?;
        tx.commit()
            .await
            .map_err(crate::error::AryaError::from_display)?;
        Ok::<_, crate::error::AryaError>(total)
    })?;
    Ok(total)
}

/// Semantic search over the index. Returns the top `limit` chunks.
#[specta::specta]
#[tauri::command]
pub async fn rag_search(
    pool: State<'_, SqlitePool>,
    query: String,
    limit: Option<i64>,
) -> crate::error::AryaResult<Vec<SearchHit>> {
    let limit = limit.unwrap_or(8).clamp(1, 50) as usize;
    let pool = pool.inner().clone();
    tauri::async_runtime::spawn_blocking(move || search_blocking(&pool, &query, limit))
        .await
        .map_err(crate::error::AryaError::from_display)?
}

pub fn search_blocking(
    pool: &SqlitePool,
    query: &str,
    limit: usize,
) -> crate::error::AryaResult<Vec<SearchHit>> {
    search_with(
        pool,
        query,
        limit,
        &OllamaEmbedder::new(crate::provider::ollama_url()),
    )
}

fn search_with(
    pool: &SqlitePool,
    query: &str,
    limit: usize,
    embedder: &dyn Embedder,
) -> crate::error::AryaResult<Vec<SearchHit>> {
    // Chunks from an older embedding scheme are invisible to search until
    // re-embedded; doing it here keeps an existing index searchable after an
    // update without waiting for a manual reindex.
    upgrade_stale_blocking(pool, embedder)?;
    let query_embedding = embed(
        embedder,
        WORKSPACE_SCHEME,
        &[query.to_string()],
        Purpose::Query,
    )?
    .into_iter()
    .next()
    .ok_or("no embedding for query")?;

    // Each request owns its snapshot; deletion cannot republish a global cache.
    let chunks = load_chunks(pool)?;

    let mut scored: Vec<SearchHit> = chunks
        .iter()
        .map(|c| SearchHit {
            source_kind: c.source_kind.clone(),
            source_id: c.source_id.clone(),
            title: c.title.clone(),
            content: c.content.clone(),
            score: cosine(&query_embedding, &c.embedding),
        })
        .collect();
    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    scored.truncate(limit);
    Ok(scored)
}

/// Load a request-owned snapshot of committed index rows embedded under the
/// current scheme; vectors from any other scheme are not comparable.
fn load_chunks(pool: &SqlitePool) -> crate::error::AryaResult<Vec<CachedChunk>> {
    let rows = tauri::async_runtime::block_on(async {
        sqlx::query_as::<_, (String, String, String, String, Vec<u8>)>(
            "SELECT source_kind, source_id, title, content, embedding FROM rag_chunks c WHERE
                c.model = ?1 AND ((source_kind IN ('note','transcript') AND EXISTS(SELECT 1 FROM notes n WHERE n.id=c.source_id)) OR
                (source_kind='dictation' AND EXISTS(SELECT 1 FROM dictation_history d WHERE d.id=c.source_id)) OR
                (source_kind='session' AND EXISTS(SELECT 1 FROM agent_sessions s WHERE s.id=c.source_id)))",
        )
        .bind(EMBED_SCHEME)
        .fetch_all(pool)
        .await
        .map_err(crate::error::AryaError::from_display)
    })?;
    let chunks: Vec<CachedChunk> = rows
        .into_iter()
        .map(
            |(source_kind, source_id, title, content, blob)| CachedChunk {
                source_kind,
                source_id,
                title,
                content,
                embedding: blob_to_f32(&blob),
            },
        )
        .collect();
    Ok(chunks)
}

/// One indexable source as it is now: a note, its meeting transcript, a
/// dictation or an agent chat.
#[derive(PartialEq, Eq)]
pub(super) struct Document {
    pub(super) kind: String,
    pub(super) id: String,
    pub(super) title: String,
    pub(super) content: String,
}

impl Document {
    /// The passages this source is indexed as.
    pub(super) fn chunks(&self) -> Vec<String> {
        chunk_text(&self.content, super::CHUNK_WORDS, super::CHUNK_OVERLAP)
    }
}

pub(super) async fn collect_documents(
    pool: &SqlitePool,
) -> crate::error::AryaResult<Vec<Document>> {
    let mut conn = pool
        .acquire()
        .await
        .map_err(crate::error::AryaError::from_display)?;
    collect_documents_on(&mut conn).await
}

async fn collect_documents_on(
    conn: &mut sqlx::SqliteConnection,
) -> crate::error::AryaResult<Vec<Document>> {
    let mut docs = Vec::new();

    // Notes: title + body + manual notes.
    let notes = sqlx::query_as::<_, (String, String, String, String)>(
        "SELECT id, title, body_md, manual_notes FROM notes WHERE processing_status != 'recording'",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::error::AryaError::from_display)?;
    for (id, title, body, manual) in notes {
        let content = format!("{title}\n{manual}\n{body}");
        if content.trim().len() > 3 {
            docs.push(Document {
                kind: "note".into(),
                id,
                title,
                content,
            });
        }
    }

    // Dictation history.
    let dictations = sqlx::query_as::<_, (String, String)>(
        "SELECT id, clean_text FROM dictation_history WHERE length(clean_text) > 3",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::error::AryaError::from_display)?;
    for (id, text) in dictations {
        docs.push(Document {
            kind: "dictation".into(),
            id,
            title: "Dictation".into(),
            content: text,
        });
    }

    // Agent sessions: concatenate message text.
    let sessions = sqlx::query_as::<_, (String, String)>("SELECT id, title FROM agent_sessions")
        .fetch_all(&mut *conn)
        .await
        .map_err(crate::error::AryaError::from_display)?;
    for (id, title) in sessions {
        let texts = sqlx::query_scalar::<_, String>(
            "SELECT content_json FROM agent_messages WHERE session_id = ?1 ORDER BY created_at",
        )
        .bind(&id)
        .fetch_all(&mut *conn)
        .await
        .map_err(crate::error::AryaError::from_display)?;
        let content: String = texts
            .iter()
            .filter_map(|c| serde_json::from_str::<serde_json::Value>(c).ok())
            .filter_map(|v| v.get("text").and_then(|t| t.as_str()).map(String::from))
            .collect::<Vec<_>>()
            .join("\n");
        if content.trim().len() > 3 {
            docs.push(Document {
                kind: "session".into(),
                id,
                title,
                content,
            });
        }
    }

    // Meeting transcripts: the raw turn text (distinct from the generated note
    // summary) so the full meeting content is semantically searchable, not just
    // the summary. Grouped per note; the note id is the source_id so deleting a
    // note also drops its transcript chunks.
    let mut by_note: HashMap<String, (String, Vec<String>)> = HashMap::new();
    let turns = sqlx::query_as::<_, (String, String, String)>(
        "SELECT t.note_id, n.title, t.text
         FROM transcript_turns t JOIN notes n ON n.id = t.note_id
         WHERE length(t.text) > 3
         ORDER BY t.note_id, t.turn_index",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::error::AryaError::from_display)?;
    for (note_id, title, text) in turns {
        let entry = by_note
            .entry(note_id)
            .or_insert_with(|| (title, Vec::new()));
        entry.1.push(text);
    }
    for (note_id, (title, texts)) in by_note {
        docs.push(Document {
            kind: "transcript".into(),
            id: note_id,
            title,
            content: texts.join("\n"),
        });
    }

    Ok(docs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_pool;
    use crate::rag::embed::tests::RecordingEmbedder;

    #[test]
    fn review_orphan_chunks_are_not_searchable() {
        let pool = tauri::async_runtime::block_on(test_pool());
        tauri::async_runtime::block_on(async {
            sqlx::query("INSERT INTO rag_chunks(id,source_kind,source_id,title,content,embedding,model,updated_at) VALUES('orphan','note','deleted','Old','private deleted text',X'0000803f','test','now')").execute(&pool).await.unwrap();
        });
        assert!(load_chunks(&pool).unwrap().is_empty());
    }

    #[tokio::test]
    async fn review_source_deletion_atomically_removes_derived_text() {
        let pool = test_pool().await;
        sqlx::query(
            "INSERT INTO notes(id,title,body_md,created_at) VALUES('n','N','private','now')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO dictation_history(id,raw_text,clean_text,duration_ms,asr_ms,created_at) VALUES('d','private','private',1,1,'now')").execute(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO agent_sessions VALUES('s','S','ollama:test','sandboxed','now','now')",
        )
        .execute(&pool)
        .await
        .unwrap();
        for (kind, id) in [
            ("note", "n"),
            ("transcript", "n"),
            ("dictation", "d"),
            ("session", "s"),
        ] {
            sqlx::query("INSERT INTO rag_chunks(id,source_kind,source_id,title,content,embedding,model,updated_at) VALUES(?1,?1,?2,'N','private',X'0000803f','test','now')").bind(kind).bind(id).execute(&pool).await.unwrap();
        }
        sqlx::query("CREATE TRIGGER prevent_index_delete BEFORE DELETE ON rag_chunks BEGIN SELECT RAISE(ABORT,'test cleanup failure'); END").execute(&pool).await.unwrap();
        assert!(sqlx::query("DELETE FROM notes WHERE id='n'")
            .execute(&pool)
            .await
            .is_err());
        let retained: i64 = sqlx::query_scalar("SELECT count(*) FROM notes WHERE id='n'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            retained, 1,
            "source deletion rolls back if its derived text cannot be removed"
        );
        sqlx::query("DROP TRIGGER prevent_index_delete")
            .execute(&pool)
            .await
            .unwrap();
        for query in [
            "DELETE FROM notes WHERE id='n'",
            "DELETE FROM dictation_history WHERE id='d'",
            "DELETE FROM agent_sessions WHERE id='s'",
        ] {
            sqlx::query(query).execute(&pool).await.unwrap();
        }
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM rag_chunks")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    async fn chunk_models(pool: &SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT model FROM rag_chunks ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[test]
    fn reindex_embeds_passages_as_documents_under_the_current_scheme() {
        let pool = tauri::async_runtime::block_on(test_pool());
        tauri::async_runtime::block_on(async {
            let note = crate::notes::insert_note(&pool, "Almonds").await.unwrap();
            sqlx::query("UPDATE notes SET body_md = 'soak them overnight' WHERE id = ?1")
                .bind(&note.id)
                .execute(&pool)
                .await
                .unwrap();
        });
        let docs = tauri::async_runtime::block_on(collect_documents(&pool)).unwrap();
        let embedder = RecordingEmbedder::default();
        let total = replace_index(&pool, &docs, &embedder).unwrap();
        assert!(total > 0);

        let seen = embedder.0.lock().unwrap().clone();
        assert!(!seen.is_empty());
        assert!(
            seen.iter().all(|t| t.starts_with("search_document: ")),
            "every passage must carry the document prefix: {seen:?}"
        );
        let models = tauri::async_runtime::block_on(chunk_models(&pool));
        assert!(models.iter().all(|m| m == EMBED_SCHEME), "{models:?}");
    }

    /// Seeds one note with a chunk embedded under the old, unprefixed scheme.
    async fn seed_stale_chunk(pool: &SqlitePool) -> String {
        let note = crate::notes::insert_note(pool, "Almonds").await.unwrap();
        sqlx::query(
            "INSERT INTO rag_chunks
                 (id, source_kind, source_id, title, content, embedding, model, updated_at)
             VALUES ('old', 'note', ?1, 'Almonds', 'soak them overnight', ?2,
                     'nomic-embed-text', strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
        )
        .bind(&note.id)
        .bind(f32_to_blob(&[9.0, 9.0]))
        .execute(pool)
        .await
        .unwrap();
        note.id
    }

    #[test]
    fn search_prefixes_the_query_and_upgrades_old_scheme_chunks_first() {
        let pool = tauri::async_runtime::block_on(test_pool());
        let note_id = tauri::async_runtime::block_on(seed_stale_chunk(&pool));

        let embedder = RecordingEmbedder::default();
        let hits = search_with(&pool, "how long to soak?", 5, &embedder).unwrap();

        assert_eq!(
            *embedder.0.lock().unwrap(),
            [
                "search_document: soak them overnight",
                "search_query: how long to soak?"
            ]
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].source_id, note_id);
        let (model, blob): (String, Vec<u8>) = tauri::async_runtime::block_on(
            sqlx::query_as("SELECT model, embedding FROM rag_chunks WHERE id = 'old'")
                .fetch_one(&pool),
        )
        .unwrap();
        assert_eq!(model, EMBED_SCHEME);
        let expected_len = "search_document: soak them overnight".len() as f32;
        assert_eq!(blob_to_f32(&blob), vec![expected_len, 1.0]);
    }

    #[test]
    fn old_scheme_chunks_are_never_loaded_for_comparison() {
        let pool = tauri::async_runtime::block_on(test_pool());
        tauri::async_runtime::block_on(seed_stale_chunk(&pool));
        assert!(
            load_chunks(&pool).unwrap().is_empty(),
            "an unprefixed vector must not be scored against a prefixed query"
        );
    }

    struct FailingEmbedder;

    impl Embedder for FailingEmbedder {
        fn embed(
            &self,
            _scheme: &crate::rag::embed::Scheme,
            _texts: &[String],
        ) -> crate::error::AryaResult<Vec<Vec<f32>>> {
            Err("embedding backend failed".into())
        }
    }

    struct DeletingEmbedder {
        pool: SqlitePool,
        note_id: String,
    }
    impl Embedder for DeletingEmbedder {
        fn embed(
            &self,
            _scheme: &crate::rag::embed::Scheme,
            texts: &[String],
        ) -> crate::error::AryaResult<Vec<Vec<f32>>> {
            tauri::async_runtime::block_on(async {
                sqlx::query("DELETE FROM notes WHERE id = ?1")
                    .bind(&self.note_id)
                    .execute(&self.pool)
                    .await
                    .unwrap();
            });
            Ok(texts.iter().map(|_| vec![1.0, 0.0]).collect())
        }
    }

    #[test]
    fn deletion_during_embedding_cannot_resurrect_source() {
        let pool = tauri::async_runtime::block_on(test_pool());
        let note =
            tauri::async_runtime::block_on(crate::notes::insert_note(&pool, "Private source"))
                .unwrap();
        let docs = tauri::async_runtime::block_on(collect_documents(&pool)).unwrap();
        let count = replace_index(
            &pool,
            &docs,
            &DeletingEmbedder {
                pool: pool.clone(),
                note_id: note.id,
            },
        )
        .unwrap();
        assert_eq!(count, 0);
        let rows: i64 = tauri::async_runtime::block_on(
            sqlx::query_scalar("SELECT COUNT(*) FROM rag_chunks").fetch_one(&pool),
        )
        .unwrap();
        assert_eq!(rows, 0, "deleted content must never be republished");
    }

    #[test]
    fn failed_reindex_preserves_existing_chunks() {
        let pool = tauri::async_runtime::block_on(test_pool());
        tauri::async_runtime::block_on(async {
            sqlx::query(
                "INSERT INTO rag_chunks
                     (id, source_kind, source_id, title, content, embedding, model, updated_at)
                 VALUES ('existing', 'note', 'old-note', 'Old', 'keep me', ?1, 'old-model',
                         strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
            )
            .bind(f32_to_blob(&[1.0, 0.0]))
            .execute(&pool)
            .await
            .unwrap();
            let note = crate::notes::insert_note(&pool, "New note").await.unwrap();
            sqlx::query("UPDATE notes SET body_md = 'new searchable text' WHERE id = ?1")
                .bind(&note.id)
                .execute(&pool)
                .await
                .unwrap();
        });
        let documents = tauri::async_runtime::block_on(collect_documents(&pool)).unwrap();

        let err = replace_index(&pool, &documents, &FailingEmbedder).unwrap_err();
        assert!(err.to_string().contains("embedding backend failed"));

        let rows: Vec<(String, String)> = tauri::async_runtime::block_on(async {
            sqlx::query_as("SELECT id, content FROM rag_chunks ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap()
        });
        assert_eq!(rows, vec![("existing".into(), "keep me".into())]);
    }

    #[test]
    fn delete_for_node_removes_its_chunks() {
        let pool = tauri::async_runtime::block_on(test_pool());
        tauri::async_runtime::block_on(async {
            let note = crate::notes::insert_note(&pool, "Delete me").await.unwrap();
            sqlx::query(
                "INSERT INTO rag_chunks
                     (id, source_kind, source_id, title, content, embedding, model, updated_at)
                 VALUES ('c1', 'note', ?1, 'Delete me', 'secret text', ?2, 'm',
                         strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
            )
            .bind(&note.id)
            .bind(f32_to_blob(&[1.0, 0.0]))
            .execute(&pool)
            .await
            .unwrap();

            delete_for_node(&pool, "note", &note.id).await.unwrap();

            let remaining: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM rag_chunks WHERE source_kind = 'note' AND source_id = ?1",
            )
            .bind(&note.id)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(remaining, 0, "deleting a note must delete its rag chunks");
        });
    }
}
