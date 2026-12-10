//! Embedding schemes for the Knowledge index.
//!
//! Each collection is searched with one [`Scheme`] (`kb_collections.embed_scheme`):
//! its chunks are stored under that scheme and questions are embedded with it,
//! so a query is never compared with vectors from another model or prefixes.
//! Moving a collection to another scheme ([`reembed_collection_blocking`])
//! fills the new vectors beside the old ones while the old ones keep serving,
//! then swaps them in with one transaction: the collection is searchable
//! throughout, and an interrupted move resumes where it stopped.

use std::sync::Mutex;

use sqlx::SqlitePool;

#[cfg(test)]
use crate::rag::embed::NOMIC_V1;
pub(crate) use crate::rag::embed::{embed, Purpose, Scheme};
use crate::rag::embed::{scheme_by_id, Embedder, GEMMA_300M};
use crate::vecmath::f32_to_blob;

/// The scheme new collections start on and existing ones are moved to.
/// Chosen by `make rag-eval` on the owner's library (Health, 48 questions):
/// EmbeddingGemma R@1 0.729, MRR 0.826, nDCG@10 0.869 against nomic's 0.688,
/// 0.808, 0.856 and Qwen3-Embedding 0.6B's 0.667, 0.790, 0.842.
pub(crate) const KB_DEFAULT_SCHEME: &Scheme = &GEMMA_300M;

/// Chunks re-embedded per request and per transaction.
const REEMBED_BATCH: i64 = 32;

/// One move at a time, so concurrent callers never embed the same chunks twice.
static REEMBED: Mutex<()> = Mutex::new(());

/// The scheme `collection_id` is searched with.
pub(crate) async fn collection_scheme(
    pool: &SqlitePool,
    collection_id: &str,
) -> crate::error::AryaResult<&'static Scheme> {
    let id: Option<String> =
        sqlx::query_scalar("SELECT embed_scheme FROM kb_collections WHERE id = ?1")
            .bind(collection_id)
            .fetch_optional(pool)
            .await
            .map_err(crate::error::AryaError::from_display)?;
    let id = id.ok_or("collection not found")?;
    scheme_by_id(&id).ok_or_else(|| {
        crate::error::AryaError::message(format!(
            "this collection uses an embedding scheme this version of Arya does not know ({id})"
        ))
    })
}

/// The text a chunk is embedded as: document title and heading path first, as
/// at ingest ([`super::chunk::index_text`]).
fn chunk_index_text(filename: &str, heading_path: &str, content: &str) -> String {
    super::chunk::index_text(
        super::ingest::document_title(filename),
        heading_path,
        content,
    )
}

/// Chunks of the collection not yet embedded for `target`, current or staged.
async fn pending_batch(
    pool: &SqlitePool,
    collection_id: &str,
    target: &Scheme,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT c.id, d.filename, c.heading_path, c.content FROM kb_chunks c \
         JOIN kb_documents d ON d.id = c.document_id \
         LEFT JOIN kb_chunk_vectors_next n ON n.chunk_id = c.id AND n.scheme = ?2 \
         WHERE c.collection_id = ?1 AND c.model != ?2 AND n.chunk_id IS NULL \
         ORDER BY c.id LIMIT ?3",
    )
    .bind(collection_id)
    .bind(target.id)
    .bind(REEMBED_BATCH)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, filename, path, content)| (id, chunk_index_text(&filename, &path, &content)))
        .collect())
}

/// Swaps the staged vectors in and moves the collection to `target`, if no
/// chunk still lacks one. Returns how many chunks were swapped, or `None`
/// when chunks arrived since the last batch and need embedding first.
async fn try_switch(
    pool: &SqlitePool,
    collection_id: &str,
    target: &Scheme,
) -> Result<Option<u64>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let missing: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM kb_chunks c \
         LEFT JOIN kb_chunk_vectors_next n ON n.chunk_id = c.id AND n.scheme = ?2 \
         WHERE c.collection_id = ?1 AND c.model != ?2 AND n.chunk_id IS NULL",
    )
    .bind(collection_id)
    .bind(target.id)
    .fetch_one(&mut *tx)
    .await?;
    if missing > 0 {
        return Ok(None);
    }
    let swapped = sqlx::query(
        "UPDATE kb_chunks SET \
             embedding = (SELECT n.embedding FROM kb_chunk_vectors_next n \
                          WHERE n.chunk_id = kb_chunks.id AND n.scheme = ?2), \
             model = ?2 \
         WHERE collection_id = ?1 AND model != ?2",
    )
    .bind(collection_id)
    .bind(target.id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    sqlx::query("UPDATE kb_collections SET embed_scheme = ?2 WHERE id = ?1")
        .bind(collection_id)
        .bind(target.id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM kb_chunk_vectors_next WHERE collection_id = ?1")
        .bind(collection_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(swapped))
}

/// Moves `collection_id` to `target`: embeds every chunk not already on it
/// into the staging table (each batch committed, so an interrupted move
/// resumes), then swaps all of them in and records the new scheme in one
/// transaction. Until that commit, searches use the old scheme and its
/// vectors. Also re-embeds chunks left on a legacy id within the current
/// scheme. Blocking: call off the async runtime. Returns how many chunks
/// changed scheme (0 when already current).
pub(crate) fn reembed_collection_blocking(
    pool: &SqlitePool,
    collection_id: &str,
    target: &'static Scheme,
    embedder: &dyn Embedder,
) -> crate::error::AryaResult<u64> {
    let _serialized = REEMBED.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let rows = tauri::async_runtime::block_on(pending_batch(pool, collection_id, target))
            .map_err(crate::error::AryaError::from_display)?;
        if rows.is_empty() {
            let switched = tauri::async_runtime::block_on(try_switch(pool, collection_id, target))
                .map_err(crate::error::AryaError::from_display)?;
            match switched {
                Some(n) => return Ok(n),
                // A document was indexed under the old scheme meanwhile.
                None => continue,
            }
        }
        let texts: Vec<String> = rows.iter().map(|(_, text)| text.clone()).collect();
        let vectors = embed(embedder, target, &texts, Purpose::Document)?;
        if vectors.len() != rows.len() {
            return Err("embedding model returned the wrong number of rows".into());
        }
        tauri::async_runtime::block_on(async {
            let mut tx = pool.begin().await?;
            for ((id, _), vector) in rows.iter().zip(&vectors) {
                // A chunk deleted since it was read is simply not staged.
                sqlx::query(
                    "INSERT OR REPLACE INTO kb_chunk_vectors_next \
                         (chunk_id, collection_id, scheme, embedding) \
                     SELECT ?1, ?2, ?3, ?4 WHERE EXISTS (SELECT 1 FROM kb_chunks WHERE id = ?1)",
                )
                .bind(id)
                .bind(collection_id)
                .bind(target.id)
                .bind(f32_to_blob(vector))
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await
        })
        .map_err(crate::error::AryaError::from_display)?;
    }
}

/// Moves every collection not on [`KB_DEFAULT_SCHEME`] (or holding chunks
/// from a legacy id) to it. Blocking. Returns how many chunks changed.
pub(crate) fn reembed_outdated_blocking(
    pool: &SqlitePool,
    embedder: &dyn Embedder,
) -> crate::error::AryaResult<u64> {
    let collections: Vec<String> = tauri::async_runtime::block_on(
        sqlx::query_scalar(
            "SELECT id FROM kb_collections k WHERE embed_scheme != ?1 \
             OR EXISTS (SELECT 1 FROM kb_chunks c WHERE c.collection_id = k.id AND c.model != ?1) \
             ORDER BY created_at, id",
        )
        .bind(KB_DEFAULT_SCHEME.id)
        .fetch_all(pool),
    )
    .map_err(crate::error::AryaError::from_display)?;
    let mut changed = 0;
    for id in collections {
        changed += reembed_collection_blocking(pool, &id, KB_DEFAULT_SCHEME, embedder)?;
    }
    Ok(changed)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::db::test_pool;
    use crate::rag::embed::tests::RecordingEmbedder;
    use crate::vecmath::blob_to_f32;

    fn block<T>(f: impl std::future::Future<Output = T>) -> T {
        tauri::async_runtime::block_on(f)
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
                 VALUES (?1, ?2, 'Book.pdf', 'ready')",
            )
            .bind(format!("d-{id}"))
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
        }
    }

    async fn add_chunk(pool: &SqlitePool, id: &str, coll: &str, content: &str, model: &str) {
        sqlx::query(
            "INSERT INTO kb_chunks (id, collection_id, document_id, ordinal, content, embedding, model, heading_path) \
             VALUES (?1, ?2, ?3, 0, ?4, ?5, ?6, 'SOUPS')",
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

    async fn chunk(pool: &SqlitePool, id: &str) -> (String, Vec<f32>) {
        let (model, blob): (String, Vec<u8>) =
            sqlx::query_as("SELECT model, embedding FROM kb_chunks WHERE id = ?1")
                .bind(id)
                .fetch_one(pool)
                .await
                .unwrap();
        (model, blob_to_f32(&blob))
    }

    async fn staged(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM kb_chunk_vectors_next")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Runs `on_embed` before delegating each call, to observe or disturb the
    /// database mid-move; fails from call `fail_from` on (0 = never).
    struct ProbeEmbedder<'a> {
        inner: RecordingEmbedder,
        calls: Mutex<usize>,
        fail_from: usize,
        on_embed: Box<dyn Fn(usize) + Send + Sync + 'a>,
    }

    impl<'a> ProbeEmbedder<'a> {
        fn new(fail_from: usize, on_embed: impl Fn(usize) + Send + Sync + 'a) -> Self {
            Self {
                inner: RecordingEmbedder::default(),
                calls: Mutex::new(0),
                fail_from,
                on_embed: Box::new(on_embed),
            }
        }
    }

    impl Embedder for ProbeEmbedder<'_> {
        fn embed(
            &self,
            scheme: &Scheme,
            texts: &[String],
        ) -> crate::error::AryaResult<Vec<Vec<f32>>> {
            let call = {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                *calls
            };
            (self.on_embed)(call);
            if self.fail_from != 0 && call >= self.fail_from {
                return Err("embedder offline".into());
            }
            self.inner.embed(scheme, texts)
        }
    }

    #[test]
    fn a_collection_reports_its_scheme_and_rejects_unknown_ones() {
        let pool = block(test_pool());
        block(seed(&pool));
        assert_eq!(
            block(collection_scheme(&pool, "c1")).unwrap().id,
            NOMIC_V1.id
        );
        block(
            sqlx::query(
                "UPDATE kb_collections SET embed_scheme = 'future-model/v9' WHERE id = 'c2'",
            )
            .execute(&pool),
        )
        .unwrap();
        assert!(block(collection_scheme(&pool, "c2")).is_err());
        assert!(block(collection_scheme(&pool, "missing")).is_err());
    }

    #[test]
    fn a_move_keeps_the_old_index_serving_until_one_atomic_switch() {
        let pool = block(test_pool());
        block(async {
            seed(&pool).await;
            add_chunk(&pool, "a", "c1", "carrot soup", NOMIC_V1.id).await;
            add_chunk(&pool, "b", "c1", "pea soup", NOMIC_V1.id).await;
            add_chunk(&pool, "other", "c2", "elsewhere", NOMIC_V1.id).await;
        });
        let embedder = ProbeEmbedder::new(0, |_| {
            // Mid-move, searches still see a whole collection on the old scheme.
            block(async {
                assert_eq!(
                    collection_scheme(&pool, "c1").await.unwrap().id,
                    NOMIC_V1.id
                );
                assert_eq!(
                    chunk(&pool, "a").await,
                    (NOMIC_V1.id.into(), vec![9.0, 9.0])
                );
                assert_eq!(chunk(&pool, "b").await.0, NOMIC_V1.id);
            });
        });

        let moved = reembed_collection_blocking(&pool, "c1", &GEMMA_300M, &embedder).unwrap();
        assert_eq!(moved, 2);
        let mut seen = embedder.inner.0.lock().unwrap().clone();
        seen.sort();
        // Embedded as at ingest — title and heading path first — with the
        // target's own model and prefix.
        assert_eq!(
            seen,
            [
                "title: none | text: Book › SOUPS\ncarrot soup",
                "title: none | text: Book › SOUPS\npea soup"
            ]
        );
        assert!(embedder
            .inner
            .1
            .lock()
            .unwrap()
            .iter()
            .all(|m| m == "embeddinggemma"));
        block(async {
            assert_eq!(
                collection_scheme(&pool, "c1").await.unwrap().id,
                GEMMA_300M.id
            );
            let expected = "title: none | text: Book › SOUPS\ncarrot soup".len() as f32;
            assert_eq!(
                chunk(&pool, "a").await,
                (GEMMA_300M.id.into(), vec![expected, 1.0])
            );
            assert_eq!(staged(&pool).await, 0, "staging is cleared by the switch");
            // Another collection is not this move's business.
            assert_eq!(chunk(&pool, "other").await.0, NOMIC_V1.id);
            assert_eq!(
                collection_scheme(&pool, "c2").await.unwrap().id,
                NOMIC_V1.id
            );
        });
        // Already current: nothing to do.
        assert_eq!(
            reembed_collection_blocking(&pool, "c1", &GEMMA_300M, &embedder).unwrap(),
            0
        );
    }

    #[test]
    fn chunks_indexed_during_a_move_are_embedded_before_the_switch() {
        let pool = block(test_pool());
        block(async {
            seed(&pool).await;
            add_chunk(&pool, "a", "c1", "carrot soup", NOMIC_V1.id).await;
        });
        let embedder = ProbeEmbedder::new(0, |call| {
            if call == 1 {
                // A document finishes indexing under the old scheme mid-move.
                block(add_chunk(&pool, "late", "c1", "late soup", NOMIC_V1.id));
            }
        });
        assert_eq!(
            reembed_collection_blocking(&pool, "c1", &GEMMA_300M, &embedder).unwrap(),
            2
        );
        assert_eq!(block(chunk(&pool, "late")).0, GEMMA_300M.id);
    }

    #[test]
    fn the_switch_refuses_while_any_chunk_lacks_its_new_vector() {
        // A chunk can land between the last batch and the switch transaction.
        let pool = block(test_pool());
        block(async {
            seed(&pool).await;
            add_chunk(&pool, "a", "c1", "carrot soup", NOMIC_V1.id).await;
            assert_eq!(try_switch(&pool, "c1", &GEMMA_300M).await.unwrap(), None);
            assert_eq!(
                collection_scheme(&pool, "c1").await.unwrap().id,
                NOMIC_V1.id
            );
            assert_eq!(
                chunk(&pool, "a").await,
                (NOMIC_V1.id.into(), vec![9.0, 9.0])
            );
        });
    }

    #[test]
    fn an_interrupted_move_keeps_the_old_scheme_and_resumes_where_it_stopped() {
        let pool = block(test_pool());
        block(async {
            seed(&pool).await;
            for i in 0..40 {
                add_chunk(&pool, &format!("k{i:02}"), "c1", "soup", NOMIC_V1.id).await;
            }
        });
        let failing = ProbeEmbedder::new(2, |_| {});
        assert!(reembed_collection_blocking(&pool, "c1", &GEMMA_300M, &failing).is_err());
        block(async {
            assert_eq!(
                collection_scheme(&pool, "c1").await.unwrap().id,
                NOMIC_V1.id
            );
            assert_eq!(chunk(&pool, "k00").await.0, NOMIC_V1.id);
            assert_eq!(staged(&pool).await, REEMBED_BATCH);
        });

        let resumed = ProbeEmbedder::new(0, |_| {});
        assert_eq!(
            reembed_collection_blocking(&pool, "c1", &GEMMA_300M, &resumed).unwrap(),
            40
        );
        assert_eq!(
            resumed.inner.0.lock().unwrap().len(),
            40 - REEMBED_BATCH as usize
        );
    }

    #[test]
    fn legacy_chunks_are_re_embedded_within_their_collection_s_scheme() {
        let pool = block(test_pool());
        block(async {
            seed(&pool).await;
            add_chunk(&pool, "old1", "c1", "first passage", "nomic-embed-text").await;
            add_chunk(&pool, "new1", "c1", "current", NOMIC_V1.id).await;
        });
        let embedder = RecordingEmbedder::default();
        assert_eq!(
            reembed_collection_blocking(&pool, "c1", &NOMIC_V1, &embedder).unwrap(),
            1
        );
        // Embedded as at ingest, title and heading path first.
        assert_eq!(
            *embedder.0.lock().unwrap(),
            ["search_document: Book › SOUPS\nfirst passage"]
        );
        block(async {
            assert_eq!(chunk(&pool, "old1").await.0, NOMIC_V1.id);
            // Already current: untouched.
            assert_eq!(chunk(&pool, "new1").await.1, vec![9.0, 9.0]);
        });
    }

    #[test]
    fn every_outdated_collection_is_moved_to_the_default() {
        let pool = block(test_pool());
        block(async {
            seed(&pool).await;
            add_chunk(&pool, "a", "c1", "carrot soup", NOMIC_V1.id).await;
            add_chunk(&pool, "b", "c2", "pea soup", NOMIC_V1.id).await;
        });
        let embedder = RecordingEmbedder::default();
        assert_eq!(reembed_outdated_blocking(&pool, &embedder).unwrap(), 2);
        block(async {
            for (collection, chunk_id) in [("c1", "a"), ("c2", "b")] {
                assert_eq!(
                    collection_scheme(&pool, collection).await.unwrap().id,
                    KB_DEFAULT_SCHEME.id
                );
                assert_eq!(chunk(&pool, chunk_id).await.0, KB_DEFAULT_SCHEME.id);
            }
        });
        assert_eq!(reembed_outdated_blocking(&pool, &embedder).unwrap(), 0);
    }
}
