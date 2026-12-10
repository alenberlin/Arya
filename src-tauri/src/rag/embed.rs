//! Local embedding client (Ollama) and the embedding scheme shared by the
//! workspace index (`rag_chunks`) and the Knowledge index (`kb_chunks`).
//!
//! nomic-embed-text v1.5 is trained with task prefixes: passages must be
//! embedded as `search_document: …` and questions as `search_query: …`, or
//! query and passage vectors land in mismatched regions of the space. Every
//! stored chunk records the scheme it was embedded with ([`EMBED_SCHEME`]) in
//! its `model` column, so retrieval only compares a query with passages
//! embedded the same way, and chunks from an older scheme are re-embedded in
//! place ([`upgrade_stale_blocking`]).

use std::sync::Mutex;

use serde_json::json;
use sqlx::SqlitePool;

pub const EMBED_MODEL: &str = "nomic-embed-text";
/// Dimension of nomic-embed-text output; validated on every embed so a swapped
/// model can't silently produce wrong-width vectors.
pub const EMBED_DIM: usize = 768;

pub trait Embedder: Send + Sync {
    fn embed(&self, texts: &[String]) -> crate::error::AryaResult<Vec<Vec<f32>>>;
}

/// Embeds via Ollama's `/api/embed` endpoint. Free, offline, local.
pub struct OllamaEmbedder {
    base_url: String,
    model: String,
    client: reqwest::blocking::Client,
    timeout: std::time::Duration,
}

impl OllamaEmbedder {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            model: EMBED_MODEL.to_string(),
            client: crate::http::blocking_client(),
            timeout: std::time::Duration::from_secs(120),
        }
    }

    /// Override the request deadline for bounded callers and controlled tests.
    pub fn with_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn is_available(&self) -> bool {
        self.client
            .get(format!("{}/api/tags", self.base_url))
            .timeout(std::time::Duration::from_millis(800))
            .send()
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    }
}

impl Embedder for OllamaEmbedder {
    fn embed(&self, texts: &[String]) -> crate::error::AryaResult<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let response = self
            .client
            .post(format!("{}/api/embed", self.base_url))
            .timeout(self.timeout)
            .json(&json!({ "model": self.model, "input": texts }))
            .send()
            .map_err(crate::error::AryaError::from_display)?
            .error_for_status()
            .map_err(crate::error::AryaError::from_display)?;
        #[derive(serde::Deserialize, specta::Type)]
        struct EmbedResponse {
            embeddings: Vec<Vec<f32>>,
        }
        let parsed: EmbedResponse = response
            .json()
            .map_err(crate::error::AryaError::from_display)?;
        // Guard against a swapped/misconfigured embedding model quietly returning
        // wrong-width vectors, which would corrupt cosine similarity in the index.
        if parsed.embeddings.len() != texts.len()
            || parsed
                .embeddings
                .iter()
                .any(|row| row.len() != EMBED_DIM || row.iter().any(|v| !v.is_finite()))
        {
            return Err(
                "embedding response has invalid row count, dimensions, or non-finite values".into(),
            );
        }
        Ok(parsed.embeddings)
    }
}

/// Identity of the current embedding scheme, stored in each chunk's `model`
/// column. Bump it whenever the model, prefixes or anything else that changes
/// vectors changes.
pub(crate) const EMBED_SCHEME: &str = "nomic-embed-text/search-prefix-v1";

/// What a text is embedded as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    /// A passage stored in an index.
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

/// Which stored index an upgrade rewrites.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Index<'a> {
    /// `kb_chunks`, optionally limited to one collection.
    Knowledge { collection_id: Option<&'a str> },
    /// `rag_chunks`: notes, transcripts, dictations and sessions.
    Workspace,
}

/// Chunks re-embedded per request and per transaction.
const UPGRADE_BATCH: i64 = 32;

/// Serialize upgrades per table so concurrent searches do not embed the same
/// chunks twice.
static KNOWLEDGE_UPGRADE: Mutex<()> = Mutex::new(());
static WORKSPACE_UPGRADE: Mutex<()> = Mutex::new(());

async fn fetch_stale_batch(
    pool: &SqlitePool,
    index: Index<'_>,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    match index {
        Index::Knowledge { collection_id } => {
            sqlx::query_as(
                "SELECT id, content FROM kb_chunks \
                 WHERE model != ?1 AND (?2 IS NULL OR collection_id = ?2) LIMIT ?3",
            )
            .bind(EMBED_SCHEME)
            .bind(collection_id)
            .bind(UPGRADE_BATCH)
            .fetch_all(pool)
            .await
        }
        Index::Workspace => {
            sqlx::query_as("SELECT id, content FROM rag_chunks WHERE model != ?1 LIMIT ?2")
                .bind(EMBED_SCHEME)
                .bind(UPGRADE_BATCH)
                .fetch_all(pool)
                .await
        }
    }
}

/// Re-embeds every chunk of `index` not on [`EMBED_SCHEME`]. Blocking: call
/// off the async runtime. Returns how many chunks were upgraded.
///
/// Content is unchanged, so keyword indexes need no update. Each batch is
/// committed on its own: an interrupted upgrade resumes where it stopped.
pub(crate) fn upgrade_stale_blocking(
    pool: &SqlitePool,
    index: Index<'_>,
    embedder: &dyn Embedder,
) -> crate::error::AryaResult<usize> {
    let (lock, update) = match index {
        Index::Knowledge { .. } => (
            &KNOWLEDGE_UPGRADE,
            "UPDATE kb_chunks SET embedding = ?2, model = ?3 WHERE id = ?1 AND model != ?3",
        ),
        Index::Workspace => (
            &WORKSPACE_UPGRADE,
            "UPDATE rag_chunks SET embedding = ?2, model = ?3 WHERE id = ?1 AND model != ?3",
        ),
    };
    let _serialized = lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut upgraded = 0;
    loop {
        let rows = tauri::async_runtime::block_on(fetch_stale_batch(pool, index))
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
                changed += sqlx::query(update)
                    .bind(id)
                    .bind(crate::vecmath::f32_to_blob(vector))
                    .bind(EMBED_SCHEME)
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

    /// Records what it was asked to embed; returns `[len, 1.0]` per text.
    #[derive(Default)]
    pub(crate) struct RecordingEmbedder(pub Mutex<Vec<String>>);

    impl Embedder for RecordingEmbedder {
        fn embed(&self, texts: &[String]) -> crate::error::AryaResult<Vec<Vec<f32>>> {
            self.0.lock().unwrap().extend(texts.iter().cloned());
            Ok(texts.iter().map(|t| vec![t.len() as f32, 1.0]).collect())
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
}
