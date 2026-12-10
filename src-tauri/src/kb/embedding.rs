//! The Knowledge index's view of the shared embedding scheme
//! ([`crate::rag::embed`]): prefixed embedding, the scheme id stored in
//! `kb_chunks.model`, and in-place re-embedding of chunks from older schemes.

use sqlx::SqlitePool;

pub(crate) use crate::rag::embed::{embed, Purpose};
use crate::rag::embed::{Embedder, Index};

/// Identity of the current scheme, stored in `kb_chunks.model`.
pub(crate) const INDEX_VERSION: &str = crate::rag::embed::EMBED_SCHEME;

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
pub(crate) fn upgrade_stale_blocking(
    pool: &SqlitePool,
    collection_id: Option<&str>,
    embedder: &dyn Embedder,
) -> crate::error::AryaResult<usize> {
    crate::rag::embed::upgrade_stale_blocking(pool, Index::Knowledge { collection_id }, embedder)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::db::test_pool;
    use crate::rag::embed::tests::RecordingEmbedder;
    use crate::vecmath::{blob_to_f32, f32_to_blob};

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
