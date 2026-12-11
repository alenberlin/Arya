//! Keeps the workspace index (`rag_chunks`) current in the background, so
//! Search and Galaxy's "Similar" links reflect pages and chats as they are now
//! rather than as of the last manual reindex.

use std::collections::HashMap;
use std::time::Duration;

use sqlx::SqlitePool;

use super::commands::{collect_documents, insert_still_current, stage_documents};
use super::embed::{Embedder, OllamaEmbedder, EMBED_SCHEME};

/// Sources embedded and committed together. Small enough that a page edited
/// mid-pass, Low-power mode switched on, or a manual reindex waits on at most
/// one short Ollama request.
const DOCS_PER_BATCH: usize = 16;

/// Leaves startup (model loading, permission prompts) uncontended.
const STARTUP_DELAY: Duration = Duration::from_secs(30);

/// How stale the index may get. Also debounces a page being typed into: it
/// is re-embedded at most once per interval, not on every save.
const PASS_INTERVAL: Duration = Duration::from_secs(60);

/// Starts the background indexer for the app's lifetime.
pub fn spawn(pool: SqlitePool) {
    let started = std::thread::Builder::new()
        .name("arya-rag-index".into())
        .spawn(move || {
            std::thread::sleep(STARTUP_DELAY);
            let mut last_error: Option<String> = None;
            loop {
                // Built per pass so a changed Ollama URL in settings is used.
                let embedder = OllamaEmbedder::new(crate::provider::ollama_url());
                match run_pass(
                    &pool,
                    &embedder,
                    || embedder.is_available(),
                    &crate::low_power::is_enabled,
                ) {
                    Ok(pass) => {
                        if let Pass::Synced(report) = &pass {
                            if *report != SyncReport::default() {
                                tracing::debug!(?report, "workspace index brought up to date");
                            }
                        }
                        last_error = None;
                    }
                    Err(e) => {
                        // The same failure (say, the embedding model is not
                        // installed) would otherwise be logged every minute.
                        let message = e.to_string();
                        if last_error.as_deref() != Some(message.as_str()) {
                            tracing::warn!(error = %message, "background workspace indexing failed");
                        }
                        last_error = Some(message);
                    }
                }
                std::thread::sleep(PASS_INTERVAL);
            }
        });
    if let Err(e) = started {
        tracing::warn!(error = %e, "background workspace indexer not started");
    }
}

/// What a background pass did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Pass {
    /// Low-power mode is on or Ollama is not answering.
    Skipped,
    Synced(SyncReport),
}

/// One background pass: skipped in Low-power mode (without even pinging
/// Ollama) or while Ollama is not answering; otherwise a [`sync_index`] that
/// stops between batches if Low-power mode is switched on.
pub(crate) fn run_pass(
    pool: &SqlitePool,
    embedder: &dyn Embedder,
    ollama_up: impl FnOnce() -> bool,
    low_power: &dyn Fn() -> bool,
) -> crate::error::AryaResult<Pass> {
    if low_power() || !ollama_up() {
        return Ok(Pass::Skipped);
    }
    sync_index(pool, embedder, &|| !low_power()).map(Pass::Synced)
}

/// What one sync changed.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SyncReport {
    /// Sources sent for embedding because they were new or had changed.
    pub embedded: usize,
    /// Sources whose passages were dropped because they no longer have any.
    pub removed: usize,
}

/// A source's passages as stored in the index.
#[derive(Default)]
struct Stored {
    contents: Vec<String>,
    /// Every passage has the source's current title and the current scheme.
    title_and_scheme_current: bool,
}

/// Brings the index in line with the current sources, embedding only those
/// whose passages differ from what is stored (new, edited, renamed, or still
/// on an older embedding scheme). `keep_going` is asked before each batch;
/// what a stopped sync leaves is picked up by the next one.
///
/// Every batch is embedded before it touches the index and committed on its
/// own, so a failure keeps everything already indexed, and a source edited or
/// deleted while it was embedded is never written (see
/// [`insert_still_current`]); the next sync embeds its new text.
pub(crate) fn sync_index(
    pool: &SqlitePool,
    embedder: &dyn Embedder,
    keep_going: &dyn Fn() -> bool,
) -> crate::error::AryaResult<SyncReport> {
    let documents = tauri::async_runtime::block_on(collect_documents(pool))?;
    let mut stored = tauri::async_runtime::block_on(stored_passages(pool))?;

    let mut changed = Vec::new();
    for doc in documents {
        let mut chunks = doc.chunks();
        if chunks.is_empty() {
            continue;
        }
        chunks.sort();
        let current = stored
            .remove(&(doc.kind.clone(), doc.id.clone()))
            .is_some_and(|s| {
                let mut contents = s.contents;
                contents.sort();
                s.title_and_scheme_current && contents == chunks
            });
        // Remaining stored entries have no current text: drop them below.
        if !current {
            changed.push(doc);
        }
    }

    let mut report = SyncReport {
        removed: stored.len(),
        ..SyncReport::default()
    };
    if !stored.is_empty() {
        // Dropping passages is always safe: a source that has text again by
        // the next sync is simply embedded then.
        let gone: Vec<(String, String)> = stored.into_keys().collect();
        tauri::async_runtime::block_on(delete_passages(pool, &gone))?;
    }

    for batch in changed.chunks(DOCS_PER_BATCH) {
        if !keep_going() {
            break;
        }
        let staged = stage_documents(batch, embedder)?;
        tauri::async_runtime::block_on(async {
            let mut tx = pool
                .begin()
                .await
                .map_err(crate::error::AryaError::from_display)?;
            // Deleting first takes SQLite's writer lock before the sources are
            // re-read, and clears the old passages of every source in the batch.
            for doc in batch {
                delete_source(&mut tx, &doc.kind, &doc.id).await?;
            }
            insert_still_current(&mut tx, batch, &staged).await?;
            tx.commit()
                .await
                .map_err(crate::error::AryaError::from_display)
        })?;
        report.embedded += batch.len();
    }
    Ok(report)
}

/// Every stored passage, grouped by source.
async fn stored_passages(
    pool: &SqlitePool,
) -> crate::error::AryaResult<HashMap<(String, String), Stored>> {
    let rows = sqlx::query_as::<_, (String, String, String, String, String)>(
        "SELECT source_kind, source_id, title, content, model FROM rag_chunks",
    )
    .fetch_all(pool)
    .await
    .map_err(crate::error::AryaError::from_display)?;
    let mut titles: HashMap<(String, String), String> = HashMap::new();
    let mut by_source: HashMap<(String, String), Stored> = HashMap::new();
    for (kind, id, title, content, model) in rows {
        let key = (kind, id);
        let first_title = titles.entry(key.clone()).or_insert_with(|| title.clone());
        let same_title = *first_title == title;
        let entry = by_source.entry(key).or_insert_with(|| Stored {
            contents: Vec::new(),
            title_and_scheme_current: true,
        });
        entry.contents.push(content);
        entry.title_and_scheme_current &= same_title && model == EMBED_SCHEME;
    }
    Ok(by_source)
}

async fn delete_passages(
    pool: &SqlitePool,
    sources: &[(String, String)],
) -> crate::error::AryaResult<()> {
    let mut tx = pool
        .begin()
        .await
        .map_err(crate::error::AryaError::from_display)?;
    for (kind, id) in sources {
        delete_source(&mut tx, kind, id).await?;
    }
    tx.commit()
        .await
        .map_err(crate::error::AryaError::from_display)
}

async fn delete_source(
    conn: &mut sqlx::SqliteConnection,
    kind: &str,
    id: &str,
) -> crate::error::AryaResult<()> {
    sqlx::query("DELETE FROM rag_chunks WHERE source_kind = ?1 AND source_id = ?2")
        .bind(kind)
        .bind(id)
        .execute(conn)
        .await
        .map_err(crate::error::AryaError::from_display)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::Mutex;

    use super::*;
    use crate::db::test_pool;
    use crate::rag::embed::tests::RecordingEmbedder;
    use crate::rag::embed::{Scheme, EMBED_SCHEME};
    use crate::rag::f32_to_blob;

    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        tauri::async_runtime::block_on(f)
    }

    fn note(pool: &SqlitePool, title: &str, body: &str) -> String {
        block_on(async {
            let note = crate::notes::insert_note(pool, title).await.unwrap();
            sqlx::query("UPDATE notes SET body_md = ?2 WHERE id = ?1")
                .bind(&note.id)
                .bind(body)
                .execute(pool)
                .await
                .unwrap();
            note.id
        })
    }

    fn set_body(pool: &SqlitePool, id: &str, body: &str) {
        block_on(
            sqlx::query("UPDATE notes SET body_md = ?2 WHERE id = ?1")
                .bind(id)
                .bind(body)
                .execute(pool),
        )
        .unwrap();
    }

    /// The (kind, id, content, model) of every stored passage, sorted.
    fn stored(pool: &SqlitePool) -> Vec<(String, String, String, String)> {
        block_on(
            sqlx::query_as(
                "SELECT source_kind, source_id, content, model FROM rag_chunks
                 ORDER BY source_kind, source_id, content",
            )
            .fetch_all(pool),
        )
        .unwrap()
    }

    fn embedded_texts(embedder: &RecordingEmbedder) -> Vec<String> {
        embedder.0.lock().unwrap().clone()
    }

    const ALWAYS: &dyn Fn() -> bool = &|| true;

    #[test]
    fn a_new_note_is_indexed_once_and_not_embedded_again_while_unchanged() {
        let pool = block_on(test_pool());
        let id = note(&pool, "Deload", "drop volume by half every fifth week");
        let embedder = RecordingEmbedder::default();

        let first = sync_index(&pool, &embedder, ALWAYS).unwrap();
        assert_eq!(
            first,
            SyncReport {
                embedded: 1,
                removed: 0
            }
        );
        let rows = stored(&pool);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(
            (rows[0].0.as_str(), rows[0].1.as_str()),
            ("note", id.as_str())
        );
        assert_eq!(rows[0].3, EMBED_SCHEME);

        let before = embedded_texts(&embedder).len();
        let second = sync_index(&pool, &embedder, ALWAYS).unwrap();
        assert_eq!(second, SyncReport::default());
        assert_eq!(embedded_texts(&embedder).len(), before, "nothing changed");
        assert_eq!(stored(&pool), rows);
    }

    #[test]
    fn an_edited_note_replaces_its_old_passages() {
        let pool = block_on(test_pool());
        let id = note(&pool, "Deload", "drop volume by half");
        let embedder = RecordingEmbedder::default();
        sync_index(&pool, &embedder, ALWAYS).unwrap();

        set_body(&pool, &id, "keep intensity, cut sets");
        let report = sync_index(&pool, &embedder, ALWAYS).unwrap();

        assert_eq!(report.embedded, 1);
        let rows = stored(&pool);
        assert_eq!(rows.len(), 1, "old passages must not linger: {rows:?}");
        assert!(rows[0].2.contains("cut sets"), "{rows:?}");
        assert!(!rows[0].2.contains("by half"), "{rows:?}");
    }

    #[test]
    fn a_chat_that_no_longer_has_text_leaves_the_index() {
        let pool = block_on(test_pool());
        block_on(async {
            sqlx::query("INSERT INTO agent_sessions VALUES('s','Plan','ollama:test','sandboxed','now','now')")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO agent_messages VALUES('m','s','user','{\"text\":\"plan my training week\"}','now')")
                .execute(&pool)
                .await
                .unwrap();
        });
        let embedder = RecordingEmbedder::default();
        sync_index(&pool, &embedder, ALWAYS).unwrap();
        assert_eq!(stored(&pool).len(), 1);

        block_on(sqlx::query("DELETE FROM agent_messages").execute(&pool)).unwrap();
        let report = sync_index(&pool, &embedder, ALWAYS).unwrap();

        assert_eq!(
            report,
            SyncReport {
                embedded: 0,
                removed: 1
            }
        );
        assert!(stored(&pool).is_empty());
    }

    #[test]
    fn passages_from_an_older_scheme_are_embedded_again() {
        let pool = block_on(test_pool());
        let id = note(&pool, "Almonds", "soak them overnight");
        let content = "Almonds soak them overnight";
        block_on(
            sqlx::query(
                "INSERT INTO rag_chunks
                     (id, source_kind, source_id, title, content, embedding, model, updated_at)
                 VALUES ('old', 'note', ?1, 'Almonds', ?2, ?3, 'nomic-embed-text', 'now')",
            )
            .bind(&id)
            .bind(content)
            .bind(f32_to_blob(&[9.0, 9.0]))
            .execute(&pool),
        )
        .unwrap();

        let embedder = RecordingEmbedder::default();
        sync_index(&pool, &embedder, ALWAYS).unwrap();

        let rows = stored(&pool);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].2, content);
        assert_eq!(rows[0].3, EMBED_SCHEME);
    }

    #[test]
    fn it_stops_between_batches_when_told_to() {
        let pool = block_on(test_pool());
        for n in 0..(DOCS_PER_BATCH + 3) {
            note(&pool, &format!("Note {n}"), &format!("body number {n}"));
        }
        let embedder = RecordingEmbedder::default();
        let batches = Cell::new(0);
        let one_batch = || {
            batches.set(batches.get() + 1);
            batches.get() == 1
        };

        let report = sync_index(&pool, &embedder, &one_batch).unwrap();

        assert_eq!(report.embedded, DOCS_PER_BATCH);
        assert_eq!(stored(&pool).len(), DOCS_PER_BATCH);

        // The next pass picks up where this one stopped.
        let rest = sync_index(&pool, &embedder, ALWAYS).unwrap();
        assert_eq!(rest.embedded, 3);
        assert_eq!(stored(&pool).len(), DOCS_PER_BATCH + 3);
    }

    struct FailingEmbedder;

    impl Embedder for FailingEmbedder {
        fn embed(
            &self,
            _scheme: &Scheme,
            _texts: &[String],
        ) -> crate::error::AryaResult<Vec<Vec<f32>>> {
            Err("embedding backend failed".into())
        }
    }

    #[test]
    fn a_failed_embedding_keeps_what_was_already_indexed() {
        let pool = block_on(test_pool());
        let id = note(&pool, "Deload", "drop volume by half");
        sync_index(&pool, &RecordingEmbedder::default(), ALWAYS).unwrap();
        let before = stored(&pool);

        set_body(&pool, &id, "keep intensity, cut sets");
        let err = sync_index(&pool, &FailingEmbedder, ALWAYS).unwrap_err();

        assert!(
            err.to_string().contains("embedding backend failed"),
            "{err}"
        );
        assert_eq!(stored(&pool), before);
    }

    /// Deletes a note the moment it is asked to embed anything.
    struct DeletingEmbedder {
        pool: SqlitePool,
        note_id: Mutex<Option<String>>,
    }

    impl Embedder for DeletingEmbedder {
        fn embed(
            &self,
            _scheme: &Scheme,
            texts: &[String],
        ) -> crate::error::AryaResult<Vec<Vec<f32>>> {
            if let Some(id) = self.note_id.lock().unwrap().take() {
                block_on(
                    sqlx::query("DELETE FROM notes WHERE id = ?1")
                        .bind(id)
                        .execute(&self.pool),
                )
                .unwrap();
            }
            Ok(texts.iter().map(|_| vec![1.0, 0.0]).collect())
        }
    }

    #[test]
    fn a_note_deleted_while_it_is_embedded_is_not_indexed() {
        let pool = block_on(test_pool());
        let id = note(&pool, "Private", "delete me before indexing finishes");
        let embedder = DeletingEmbedder {
            pool: pool.clone(),
            note_id: Mutex::new(Some(id)),
        };

        sync_index(&pool, &embedder, ALWAYS).unwrap();

        assert!(stored(&pool).is_empty(), "{:?}", stored(&pool));
    }

    #[test]
    fn a_pass_does_nothing_in_low_power_mode_or_without_ollama() {
        let pool = block_on(test_pool());
        note(&pool, "Deload", "drop volume by half");
        let embedder = RecordingEmbedder::default();

        let pinged = Cell::new(false);
        let low_power = run_pass(
            &pool,
            &embedder,
            || {
                pinged.set(true);
                true
            },
            &|| true,
        )
        .unwrap();
        assert_eq!(low_power, Pass::Skipped);
        assert!(!pinged.get(), "Low-power mode must not even wake Ollama");

        let no_ollama = run_pass(&pool, &embedder, || false, &|| false).unwrap();
        assert_eq!(no_ollama, Pass::Skipped);

        assert!(embedded_texts(&embedder).is_empty());
        assert!(stored(&pool).is_empty());

        let on = run_pass(&pool, &embedder, || true, &|| false).unwrap();
        assert_eq!(
            on,
            Pass::Synced(SyncReport {
                embedded: 1,
                removed: 0
            })
        );
    }

    #[test]
    fn low_power_switched_on_mid_pass_stops_it() {
        let pool = block_on(test_pool());
        for n in 0..(DOCS_PER_BATCH + 1) {
            note(&pool, &format!("Note {n}"), &format!("body number {n}"));
        }
        let embedder = RecordingEmbedder::default();
        let checks = Cell::new(0);
        // Off at the start of the pass and before the first batch, then on.
        let low_power = || {
            checks.set(checks.get() + 1);
            checks.get() > 2
        };

        let pass = run_pass(&pool, &embedder, || true, &low_power).unwrap();

        assert_eq!(
            pass,
            Pass::Synced(SyncReport {
                embedded: DOCS_PER_BATCH,
                removed: 0
            })
        );
    }
}
