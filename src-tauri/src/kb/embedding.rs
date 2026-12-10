//! The Knowledge index's embedding scheme.
//!
//! nomic-embed-text v1.5 is trained with task prefixes: passages must be
//! embedded as `search_document: …` and questions as `search_query: …`, or
//! query and passage vectors land in mismatched regions of the space. Every
//! stored chunk records the scheme it was embedded with ([`INDEX_VERSION`]), so
//! retrieval only compares a query with passages embedded the same way, and
//! chunks from an older scheme are re-embedded in place.

use std::sync::Mutex;

use sqlx::SqlitePool;

use crate::rag::embed::Embedder;

/// Identity of the current scheme, stored in `kb_chunks.model`. Bump it
/// whenever the model, prefixes or anything else that changes vectors changes.
pub(crate) const INDEX_VERSION: &str = "nomic-embed-text/search-prefix-v1";

/// Chunks re-embedded per request and per transaction.
const UPGRADE_BATCH: i64 = 32;

/// Serializes upgrades so concurrent searches do not embed the same chunks twice.
static UPGRADE_LOCK: Mutex<()> = Mutex::new(());

/// What a text is embedded as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    /// A passage stored in the index.
    Document,
    /// A search question.
    Query,
}

/// The text exactly as the embedding model must see it.
pub(crate) fn with_prefix(text: &str, purpose: Purpose) -> String {
    let prefix = match purpose {
        Purpose::Document => "search_document: ",
        Purpose::Query => "search_query: ",
    };
    format!("{prefix}{text}")
}

/// Embeds `texts` for `purpose` with the scheme's prefixes.
pub(crate) fn embed(
    embedder: &dyn Embedder,
    texts: &[String],
    purpose: Purpose,
) -> crate::error::AryaResult<Vec<Vec<f32>>> {
    let prefixed: Vec<String> = texts.iter().map(|t| with_prefix(t, purpose)).collect();
    embedder.embed(&prefixed)
}

/// Whether `collection_id` still has chunks from an older scheme.
pub(crate) async fn has_stale(
    pool: &SqlitePool,
    collection_id: &str,
) -> crate::error::AryaResult<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM kb_chunks WHERE collection_id = ?1 AND model != ?2)",
    )
    .bind(collection_id)
    .bind(INDEX_VERSION)
    .fetch_one(pool)
    .await
    .map_err(crate::error::AryaError::from_display)
}

/// Re-embeds every chunk (of one collection, or all) not on [`INDEX_VERSION`].
/// Blocking: call off the async runtime. Returns how many chunks were upgraded.
///
/// Content is unchanged, so the keyword index needs no update. Each batch is
/// committed on its own: an interrupted upgrade resumes where it stopped.
pub(crate) fn upgrade_stale_blocking(
    pool: &SqlitePool,
    collection_id: Option<&str>,
    embedder: &dyn Embedder,
) -> crate::error::AryaResult<usize> {
    let _serialized = UPGRADE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut upgraded = 0;
    loop {
        let rows: Vec<(String, String)> = tauri::async_runtime::block_on(
            sqlx::query_as(
                "SELECT id, content FROM kb_chunks \
                 WHERE model != ?1 AND (?2 IS NULL OR collection_id = ?2) LIMIT ?3",
            )
            .bind(INDEX_VERSION)
            .bind(collection_id)
            .bind(UPGRADE_BATCH)
            .fetch_all(pool),
        )
        .map_err(crate::error::AryaError::from_display)?;
        if rows.is_empty() {
            return Ok(upgraded);
        }
        let texts: Vec<String> = rows.iter().map(|(_, content)| content.clone()).collect();
        let vectors = embed(embedder, &texts, Purpose::Document)?;
        if vectors.len() != rows.len() {
            return Err("embedding model returned the wrong number of rows".into());
        }
        let changed = tauri::async_runtime::block_on(async {
            let mut tx = pool.begin().await?;
            let mut changed = 0;
            for ((id, _), vector) in rows.iter().zip(&vectors) {
                changed += sqlx::query(
                    "UPDATE kb_chunks SET embedding = ?2, model = ?3 WHERE id = ?1 AND model != ?3",
                )
                .bind(id)
                .bind(crate::vecmath::f32_to_blob(vector))
                .bind(INDEX_VERSION)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            }
            tx.commit().await?;
            Ok::<u64, sqlx::Error>(changed)
        })
        .map_err(crate::error::AryaError::from_display)?;
        if changed == 0 {
            // Rows vanished or were upgraded elsewhere between read and write;
            // never spin on a batch that cannot make progress.
            return Ok(upgraded);
        }
        upgraded += changed as usize;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::db::test_pool;
    use crate::vecmath::{blob_to_f32, f32_to_blob};

    /// Records what it was asked to embed; returns `[len, 1.0]` per text.
    #[derive(Default)]
    pub(crate) struct RecordingEmbedder(pub Mutex<Vec<String>>);

    impl Embedder for RecordingEmbedder {
        fn embed(&self, texts: &[String]) -> crate::error::AryaResult<Vec<Vec<f32>>> {
            self.0.lock().unwrap().extend(texts.iter().cloned());
            Ok(texts.iter().map(|t| vec![t.len() as f32, 1.0]).collect())
        }
        fn model(&self) -> &str {
            "fake"
        }
    }

    #[test]
    fn passages_and_questions_get_the_model_s_task_prefixes() {
        assert_eq!(
            with_prefix("Soak almonds.", Purpose::Document),
            "search_document: Soak almonds."
        );
        assert_eq!(
            with_prefix("how long to soak?", Purpose::Query),
            "search_query: how long to soak?"
        );
        let embedder = RecordingEmbedder::default();
        embed(&embedder, &["a".into(), "b".into()], Purpose::Document).unwrap();
        embed(&embedder, &["q".into()], Purpose::Query).unwrap();
        assert_eq!(
            *embedder.0.lock().unwrap(),
            [
                "search_document: a",
                "search_document: b",
                "search_query: q"
            ]
        );
    }

    async fn seed(pool: &SqlitePool) {
        for (id, name) in [("c1", "One"), ("c2", "Two")] {
            sqlx::query("INSERT INTO kb_collections (id, name) VALUES (?1, ?2)")
                .bind(id)
                .bind(name)
                .execute(pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO kb_documents (id, collection_id, filename, status) \
                 VALUES (?1, ?2, 'f.txt', 'ready')",
            )
            .bind(format!("d-{id}"))
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
        }
        for (id, coll, content, model) in [
            ("old1", "c1", "first passage", "nomic-embed-text"),
            ("old2", "c1", "second", "nomic-embed-text"),
            ("new1", "c1", "current", INDEX_VERSION),
            ("other", "c2", "elsewhere", "nomic-embed-text"),
        ] {
            sqlx::query(
                "INSERT INTO kb_chunks (id, collection_id, document_id, ordinal, content, embedding, model) \
                 VALUES (?1, ?2, ?3, 0, ?4, ?5, ?6)",
            )
            .bind(id)
            .bind(coll)
            .bind(format!("d-{coll}"))
            .bind(content)
            .bind(f32_to_blob(&[9.0, 9.0]))
            .bind(model)
            .execute(pool)
            .await
            .unwrap();
        }
    }

    async fn chunk(pool: &SqlitePool, id: &str) -> (String, Vec<f32>) {
        let (model, blob): (String, Vec<u8>) =
            sqlx::query_as("SELECT model, embedding FROM kb_chunks WHERE id = ?1")
                .bind(id)
                .fetch_one(pool)
                .await
                .unwrap();
        (model, blob_to_f32(&blob))
    }

    #[test]
    fn stale_chunks_are_re_embedded_as_documents_and_current_ones_left_alone() {
        let pool = tauri::async_runtime::block_on(test_pool());
        tauri::async_runtime::block_on(seed(&pool));
        assert!(tauri::async_runtime::block_on(has_stale(&pool, "c1")).unwrap());

        let embedder = RecordingEmbedder::default();
        let upgraded = upgrade_stale_blocking(&pool, Some("c1"), &embedder).unwrap();
        assert_eq!(upgraded, 2);
        let mut seen = embedder.0.lock().unwrap().clone();
        seen.sort();
        assert_eq!(
            seen,
            ["search_document: first passage", "search_document: second"]
        );

        tauri::async_runtime::block_on(async {
            let expected_len = "search_document: first passage".len() as f32;
            assert_eq!(
                chunk(&pool, "old1").await,
                (INDEX_VERSION.to_string(), vec![expected_len, 1.0])
            );
            // Already current: untouched.
            assert_eq!(chunk(&pool, "new1").await.1, vec![9.0, 9.0]);
            // Another collection is not this upgrade's business.
            assert_eq!(chunk(&pool, "other").await.0, "nomic-embed-text");
            assert!(!has_stale(&pool, "c1").await.unwrap());
            assert!(has_stale(&pool, "c2").await.unwrap());
        });

        // A second run has nothing left to do; an unscoped run covers the rest.
        assert_eq!(
            upgrade_stale_blocking(&pool, Some("c1"), &embedder).unwrap(),
            0
        );
        assert_eq!(upgrade_stale_blocking(&pool, None, &embedder).unwrap(), 1);
    }
}
