//! The single model-routing entry point for the shell's AI rewrites.
//!
//! Callers pass a provider-qualified model id — `ollama:<model>` for the local
//! Ollama server (private, offline), or `openai:<model>` / `anthropic:<model>`
//! for the user's own cloud key — and [`chat`] routes to the right backend.
//! This replaces the per-caller "local vs cloud" branching that was duplicated
//! across the transform, translate, and dictation paths.

use std::sync::{OnceLock, RwLock};
use std::time::Duration;

/// Runs a single-turn completion against whichever provider the
/// provider-qualified model names. `ollama_url` is only consulted for the local
/// path.
pub fn chat(
    qualified_model: &str,
    ollama_url: &str,
    system: &str,
    user: &str,
    temperature: f32,
    timeout: Duration,
) -> crate::error::AryaResult<String> {
    if let Some(model) = qualified_model.strip_prefix("ollama:") {
        let client = crate::http::blocking_client();
        crate::http::ollama_chat(
            &client,
            ollama_url,
            model,
            system,
            user,
            temperature,
            timeout,
        )
        .ok_or_else(|| {
            crate::error::AryaError::message("the local model did not respond — is Ollama running?")
        })
    } else {
        crate::cloud::chat(qualified_model, system, user, temperature, timeout)
    }
}

/// Like [`chat`], but passes `num_ctx` and a JSON-schema `format` through to
/// the local Ollama backend. Only the `ollama:` prefix is supported — these
/// extended options are Ollama-specific, so a cloud model is an explicit error.
#[allow(clippy::too_many_arguments)]
pub fn chat_ex(
    qualified_model: &str,
    ollama_url: &str,
    system: &str,
    user: &str,
    temperature: f32,
    timeout: Duration,
    num_ctx: Option<u32>,
    format: Option<serde_json::Value>,
) -> crate::error::AryaResult<String> {
    let Some(model) = qualified_model.strip_prefix("ollama:") else {
        return Err(
            "extended options (num_ctx/format) are only supported for local Ollama models".into(),
        );
    };
    let client = crate::http::blocking_client();
    crate::http::ollama_chat_ex(
        &client,
        ollama_url,
        model,
        system,
        user,
        temperature,
        timeout,
        num_ctx,
        format,
    )
    .ok_or_else(|| {
        crate::error::AryaError::message("the local model did not respond — is Ollama running?")
    })
}

/// Like [`chat_ex`] without `format`, streaming: `on_delta` receives each
/// piece of the reply as the local model writes it, and `images` (base64)
/// go with the user message. Local Ollama models only.
#[allow(clippy::too_many_arguments)]
pub fn chat_stream(
    qualified_model: &str,
    ollama_url: &str,
    system: &str,
    user: &str,
    images: &[String],
    temperature: f32,
    timeout: Duration,
    num_ctx: Option<u32>,
    on_delta: &mut dyn FnMut(&str),
) -> crate::error::AryaResult<String> {
    let Some(model) = qualified_model.strip_prefix("ollama:") else {
        return Err("streaming is only supported for local Ollama models".into());
    };
    crate::http::ollama_chat_stream(
        &crate::http::blocking_client(),
        ollama_url,
        model,
        system,
        user,
        images,
        temperature,
        timeout,
        num_ctx,
        on_delta,
    )
    .map_err(crate::error::AryaError::message)
}

fn url_holder() -> &'static RwLock<String> {
    static URL: OnceLock<RwLock<String>> = OnceLock::new();
    URL.get_or_init(|| RwLock::new(env_ollama_url()))
}

fn env_ollama_url() -> String {
    std::env::var("OLLAMA_URL").unwrap_or_else(|_| "http://127.0.0.1:11434".into())
}

/// Set the Ollama URL from the user's dictation settings. Every feature that
/// talks to Ollama reads this one value, so a custom URL is honored app-wide.
pub fn set_ollama_url(url: String) {
    let trimmed = url.trim();
    if !trimmed.is_empty() {
        *url_holder().write().expect("ollama url lock") = trimmed.to_string();
    }
}

/// The Ollama base URL: the user's configured URL (if set via
/// [`set_ollama_url`]), else an `OLLAMA_URL` override, else the loopback default.
pub fn ollama_url() -> String {
    url_holder().read().expect("ollama url lock").clone()
}

/// A sensible default cloud model for whichever key the user has (Anthropic
/// preferred). `None` when no key is set.
pub fn default_model() -> Option<String> {
    crate::cloud::default_model()
}
