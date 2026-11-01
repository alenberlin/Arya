//! Local embedding client (Ollama).

use serde_json::json;

pub const EMBED_MODEL: &str = "nomic-embed-text";
/// Dimension of nomic-embed-text output; validated on every embed so a swapped
/// model can't silently produce wrong-width vectors.
pub const EMBED_DIM: usize = 768;

pub trait Embedder: Send + Sync {
    fn embed(&self, texts: &[String]) -> crate::error::AryaResult<Vec<Vec<f32>>>;
    fn model(&self) -> &str;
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

    fn model(&self) -> &str {
        &self.model
    }
}
