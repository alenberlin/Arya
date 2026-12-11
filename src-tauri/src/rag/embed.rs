//! Local embedding client (Ollama) and the embedding schemes used by the
//! workspace index (`rag_chunks`) and the Knowledge index (`kb_chunks`).
//!
//! A [`Scheme`] is a model together with the task prefixes it was trained
//! with (nomic: `search_document: …` / `search_query: …`), or query and
//! passage vectors land in mismatched regions of the space. Every embedding
//! call names its scheme, so a model is never used with another's prefixes or
//! dimension. Every stored chunk records its scheme id in its `model` column,
//! so retrieval only compares a query with passages embedded the same way.

use std::sync::Mutex;

use serde_json::json;
use sqlx::SqlitePool;

/// An embedding model and the exact way text must be presented to it.
#[derive(Debug, PartialEq, Eq)]
pub struct Scheme {
    /// Stored in each chunk's `model` column. Change it whenever anything that
    /// changes vectors changes (model, prefixes, dimension).
    pub id: &'static str,
    /// The Ollama model name.
    pub model: &'static str,
    /// Output dimension, validated on every embed so a swapped model cannot
    /// silently produce wrong-width vectors.
    pub dim: usize,
    query_prefix: &'static str,
    document_prefix: &'static str,
}

impl Scheme {
    /// The text exactly as this scheme's model must see it.
    pub(crate) fn prepare(&self, text: &str, purpose: Purpose) -> String {
        let prefix = match purpose {
            Purpose::Document => self.document_prefix,
            Purpose::Query => self.query_prefix,
        };
        format!("{prefix}{text}")
    }
}

/// nomic-embed-text v1.5 with its search task prefixes.
pub const NOMIC_V1: Scheme = Scheme {
    id: "nomic-embed-text/search-prefix-v1",
    model: "nomic-embed-text",
    dim: 768,
    query_prefix: "search_query: ",
    document_prefix: "search_document: ",
};

/// Qwen3-Embedding 0.6B: an instruction on queries, plain documents (model
/// card, Qwen/Qwen3-Embedding-0.6B).
pub const QWEN3_06B: Scheme = Scheme {
    id: "qwen3-embedding:0.6b/instruct-v1",
    model: "qwen3-embedding:0.6b",
    dim: 1024,
    query_prefix: "Instruct: Given a web search query, retrieve relevant passages that answer the query\nQuery:",
    document_prefix: "",
};

/// EmbeddingGemma 300M with its retrieval prompts (model card,
/// google/embeddinggemma-300m). The title is part of the indexed text, so the
/// prompt's title slot stays "none".
pub const GEMMA_300M: Scheme = Scheme {
    id: "embeddinggemma/search-v1",
    model: "embeddinggemma",
    dim: 768,
    query_prefix: "task: search result | query: ",
    document_prefix: "title: none | text: ",
};

/// Every scheme an index may be on.
pub const SCHEMES: [&Scheme; 3] = [&NOMIC_V1, &QWEN3_06B, &GEMMA_300M];

/// The scheme with this id, if it is one this build knows.
pub fn scheme_by_id(id: &str) -> Option<&'static Scheme> {
    SCHEMES.into_iter().find(|s| s.id == id)
}

/// The workspace index's scheme (notes, transcripts, dictations, sessions).
pub(crate) const WORKSPACE_SCHEME: &Scheme = &NOMIC_V1;

/// Turns texts into vectors with a scheme's model. Implementations must use
/// `scheme.model` and return `scheme.dim`-wide rows; prefixes are applied by
/// [`embed`] before this is called.
pub trait Embedder: Send + Sync {
    fn embed(&self, scheme: &Scheme, texts: &[String]) -> crate::error::AryaResult<Vec<Vec<f32>>>;
}

/// Embeds via Ollama's `/api/embed` endpoint. Free, offline, local.
pub struct OllamaEmbedder {
    base_url: String,
    client: reqwest::blocking::Client,
    timeout: std::time::Duration,
}

impl OllamaEmbedder {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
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

/// What to tell the user when the request to Ollama never got an answer.
fn unreachable_message(base_url: &str, e: &reqwest::Error) -> crate::error::AryaError {
    crate::error::AryaError::message(if e.is_timeout() {
        format!("Ollama at {base_url} took too long to answer; it may be busy loading a model — try again")
    } else if e.is_connect() {
        format!("Ollama isn't running (nothing answered at {base_url}); start Ollama and try again")
    } else {
        format!("could not reach Ollama at {base_url}: {e}")
    })
}

impl Embedder for OllamaEmbedder {
    fn embed(&self, scheme: &Scheme, texts: &[String]) -> crate::error::AryaResult<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let response = self
            .client
            .post(format!("{}/api/embed", self.base_url))
            .timeout(self.timeout)
            .json(&json!({ "model": scheme.model, "input": texts }))
            .send()
            .map_err(|e| unreachable_message(&self.base_url, &e))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(crate::error::AryaError::message(format!(
                "the embedding model {model} is not installed in Ollama; install it with `ollama pull {model}`",
                model = scheme.model
            )));
        }
        let response = response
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
                .any(|row| row.len() != scheme.dim || row.iter().any(|v| !v.is_finite()))
        {
            return Err(
                "embedding response has invalid row count, dimensions, or non-finite values".into(),
            );
        }
        Ok(parsed.embeddings)
    }
}

/// The workspace index's scheme id, stored in each `rag_chunks.model`.
pub(crate) const EMBED_SCHEME: &str = WORKSPACE_SCHEME.id;

/// What a text is embedded as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    /// A passage stored in an index.
    Document,
    /// A search question.
    Query,
}

/// Embeds `texts` for `purpose` with `scheme`'s model and prefixes.
pub(crate) fn embed(
    embedder: &dyn Embedder,
    scheme: &Scheme,
    texts: &[String],
    purpose: Purpose,
) -> crate::error::AryaResult<Vec<Vec<f32>>> {
    let prepared: Vec<String> = texts.iter().map(|t| scheme.prepare(t, purpose)).collect();
    embedder.embed(scheme, &prepared)
}

/// Chunks re-embedded per request and per transaction.
const UPGRADE_BATCH: i64 = 32;

/// Serializes upgrades so concurrent searches do not embed the same chunks
/// twice.
static WORKSPACE_UPGRADE: Mutex<()> = Mutex::new(());

async fn fetch_stale_batch(pool: &SqlitePool) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as("SELECT id, content FROM rag_chunks WHERE model != ?1 LIMIT ?2")
        .bind(EMBED_SCHEME)
        .bind(UPGRADE_BATCH)
        .fetch_all(pool)
        .await
}

/// Re-embeds every workspace chunk (`rag_chunks`: notes, transcripts,
/// dictations and sessions) not on [`EMBED_SCHEME`], in place. Blocking: call
/// off the async runtime. Returns how many chunks were upgraded. (The
/// Knowledge index moves schemes through a staged switch instead; see
/// `kb::embedding`.)
///
/// Content is unchanged, so keyword indexes need no update. Each batch is
/// committed on its own: an interrupted upgrade resumes where it stopped.
pub(crate) fn upgrade_stale_blocking(
    pool: &SqlitePool,
    embedder: &dyn Embedder,
) -> crate::error::AryaResult<usize> {
    let update = "UPDATE rag_chunks SET embedding = ?2, model = ?3 WHERE id = ?1 AND model != ?3";
    let _serialized = WORKSPACE_UPGRADE.lock().unwrap_or_else(|e| e.into_inner());
    let mut upgraded = 0;
    loop {
        let rows = tauri::async_runtime::block_on(fetch_stale_batch(pool))
            .map_err(crate::error::AryaError::from_display)?;
        if rows.is_empty() {
            return Ok(upgraded);
        }
        let texts: Vec<String> = rows.iter().map(|(_, content)| content.clone()).collect();
        let vectors = embed(embedder, WORKSPACE_SCHEME, &texts, Purpose::Document)?;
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

    /// Records what it was asked to embed (texts, and the model per call);
    /// returns `[len, 1.0]` per text.
    #[derive(Default)]
    pub(crate) struct RecordingEmbedder(pub Mutex<Vec<String>>, pub Mutex<Vec<String>>);

    impl Embedder for RecordingEmbedder {
        fn embed(
            &self,
            scheme: &Scheme,
            texts: &[String],
        ) -> crate::error::AryaResult<Vec<Vec<f32>>> {
            self.1.lock().unwrap().push(scheme.model.to_string());
            self.0.lock().unwrap().extend(texts.iter().cloned());
            Ok(texts.iter().map(|t| vec![t.len() as f32, 1.0]).collect())
        }
    }

    #[test]
    fn a_stopped_ollama_is_named_as_not_running() {
        // A port nothing listens on: bind, note it, then close it.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let embedder = OllamaEmbedder::new(format!("http://127.0.0.1:{port}"));
        let err = embedder
            .embed(&NOMIC_V1, &["q".to_string()])
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("Ollama isn't running"), "{err}");
    }

    #[test]
    fn a_model_ollama_does_not_have_is_named_with_how_to_install_it() {
        use std::io::{Read, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", server.local_addr().unwrap());
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            let mut request = [0; 8192];
            let _ = stream.read(&mut request);
            let body = r#"{"error":"model \"embeddinggemma\" not found, try pulling it first"}"#;
            write!(
                stream,
                "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let error = OllamaEmbedder::new(endpoint)
            .embed(&GEMMA_300M, &["x".into()])
            .unwrap_err()
            .to_string();
        thread.join().unwrap();
        assert!(error.contains("ollama pull embeddinggemma"), "{error}");
    }

    #[test]
    fn each_scheme_formats_text_as_its_model_card_requires() {
        assert_eq!(
            QWEN3_06B.prepare("Soak almonds.", Purpose::Document),
            "Soak almonds."
        );
        assert_eq!(
            QWEN3_06B.prepare("how long?", Purpose::Query),
            "Instruct: Given a web search query, retrieve relevant passages that answer the query\nQuery:how long?"
        );
        assert_eq!(
            GEMMA_300M.prepare("Soak almonds.", Purpose::Document),
            "title: none | text: Soak almonds."
        );
        assert_eq!(
            GEMMA_300M.prepare("how long?", Purpose::Query),
            "task: search result | query: how long?"
        );
        for scheme in SCHEMES {
            assert_eq!(scheme_by_id(scheme.id).map(|s| s.id), Some(scheme.id));
        }
        assert!(
            scheme_by_id("nomic-embed-text").is_none(),
            "legacy ids are not schemes"
        );
    }

    #[test]
    fn the_embedder_is_asked_for_the_scheme_s_own_model() {
        let embedder = RecordingEmbedder::default();
        embed(&embedder, &GEMMA_300M, &["a".into()], Purpose::Query).unwrap();
        embed(&embedder, &NOMIC_V1, &["b".into()], Purpose::Document).unwrap();
        assert_eq!(
            *embedder.1.lock().unwrap(),
            ["embeddinggemma", "nomic-embed-text"]
        );
    }

    #[test]
    fn passages_and_questions_get_the_model_s_task_prefixes() {
        assert_eq!(
            NOMIC_V1.prepare("Soak almonds.", Purpose::Document),
            "search_document: Soak almonds."
        );
        assert_eq!(
            NOMIC_V1.prepare("how long to soak?", Purpose::Query),
            "search_query: how long to soak?"
        );
        let embedder = RecordingEmbedder::default();
        embed(
            &embedder,
            &NOMIC_V1,
            &["a".into(), "b".into()],
            Purpose::Document,
        )
        .unwrap();
        embed(&embedder, &NOMIC_V1, &["q".into()], Purpose::Query).unwrap();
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
