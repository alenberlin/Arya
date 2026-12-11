//! Shared HTTP clients. Constructing a reqwest client builds a fresh connection
//! pool + TLS config, so the callers (Ollama and direct cloud calls) reuse one
//! pooled blocking client instead of paying that on every request.

use std::sync::OnceLock;
use std::time::Duration;

/// A process-wide blocking HTTP client with a pooled connection. Callers set
/// their own per-request timeouts.
pub fn blocking_client() -> reqwest::blocking::Client {
    static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    CLIENT.get_or_init(reqwest::blocking::Client::new).clone()
}

#[derive(serde::Deserialize, specta::Type)]
struct OllamaChatResponse {
    message: OllamaChatMessage,
}
#[derive(serde::Deserialize, specta::Type)]
struct OllamaChatMessage {
    content: String,
}

/// One-shot Ollama chat completion (`/api/chat`, non-streaming). Returns the
/// assistant message content trimmed, or `None` on any failure — server down,
/// model missing, timeout, or a malformed/empty response — so the note
/// generator, dictation cleaner, and translator all fall back gracefully off
/// one shared client instead of three copies of this boilerplate.
pub fn ollama_chat(
    client: &reqwest::blocking::Client,
    base_url: &str,
    model: &str,
    system: &str,
    user: &str,
    temperature: f32,
    timeout: Duration,
) -> Option<String> {
    ollama_chat_ex(
        client,
        base_url,
        model,
        system,
        user,
        temperature,
        timeout,
        None,
        None,
    )
}

/// Like [`ollama_chat`], with two extras for structured, large-input tasks:
///
/// - `num_ctx`: the context window in tokens. Ollama's default is small, and
///   when a prompt overflows it llama-server drops the middle (keeping only a
///   few leading tokens), which can silently discard the instruction. Setting it
///   generously keeps a big brain dump intact.
/// - `format`: a JSON Schema value that grammar-constrains the model to emit
///   valid, correctly-shaped JSON. Local models routinely produce *almost*-valid
///   JSON on longer outputs (trailing commas, unquoted keys, unescaped control
///   chars); constraining the decoder eliminates the parse failures entirely and
///   is typically faster than free-form generation.
#[allow(clippy::too_many_arguments)]
pub fn ollama_chat_ex(
    client: &reqwest::blocking::Client,
    base_url: &str,
    model: &str,
    system: &str,
    user: &str,
    temperature: f32,
    timeout: Duration,
    num_ctx: Option<u32>,
    format: Option<serde_json::Value>,
) -> Option<String> {
    let mut options = serde_json::json!({ "temperature": temperature });
    if let Some(n) = num_ctx {
        options["num_ctx"] = serde_json::Value::from(n);
    }
    let mut body = serde_json::json!({
        "model": model,
        "stream": false,
        // Hybrid-reasoning models (Qwen3, this app's Gemma default, etc.) burn
        // thousands of hidden "thinking" tokens by default even on trivial
        // instructions, routinely exceeding callers' 20-45s timeouts. All of
        // this app's tasks are short deterministic rewrites, not problems that
        // benefit from chain-of-thought, so thinking is off unconditionally.
        "think": false,
        "options": options,
        "messages": [
            { "role": "system", "content": system },
            { "role": "user", "content": user },
        ],
    });
    if let Some(fmt) = format {
        body["format"] = fmt;
    }
    let response = client
        .post(format!("{base_url}/api/chat"))
        .timeout(timeout)
        .json(&body)
        .send()
        .ok()?
        .error_for_status()
        .ok()?;
    let parsed: OllamaChatResponse = response.json().ok()?;
    let content = parsed.message.content.trim();
    if content.is_empty() {
        None
    } else {
        Some(content.to_string())
    }
}

/// One line of Ollama's streamed `/api/chat` reply.
#[derive(serde::Deserialize)]
struct OllamaStreamLine {
    #[serde(default)]
    message: Option<OllamaChatMessage>,
    #[serde(default)]
    done: bool,
    #[serde(default)]
    error: Option<String>,
}

/// Streaming Ollama chat completion: `on_delta` receives each piece of the
/// reply as the model writes it, and the whole reply (trimmed) is returned.
/// Same request as [`ollama_chat_ex`] without `format`; `timeout` bounds the
/// whole exchange. `images` (base64) go with the user message, for a
/// vision-capable model. Errors say what failed (unreachable, model error,
/// empty).
#[allow(clippy::too_many_arguments)]
pub fn ollama_chat_stream(
    client: &reqwest::blocking::Client,
    base_url: &str,
    model: &str,
    system: &str,
    user: &str,
    images: &[String],
    temperature: f32,
    timeout: Duration,
    num_ctx: Option<u32>,
    on_delta: &mut dyn FnMut(&str),
) -> Result<String, String> {
    use std::io::BufRead;
    let mut options = serde_json::json!({ "temperature": temperature });
    if let Some(n) = num_ctx {
        options["num_ctx"] = serde_json::Value::from(n);
    }
    let mut user_message = serde_json::json!({ "role": "user", "content": user });
    if !images.is_empty() {
        user_message["images"] = serde_json::json!(images);
    }
    let body = serde_json::json!({
        "model": model,
        "stream": true,
        // See ollama_chat_ex: hidden reasoning would delay the first token.
        "think": false,
        "options": options,
        "messages": [
            { "role": "system", "content": system },
            user_message,
        ],
    });
    let response = client
        .post(format!("{base_url}/api/chat"))
        .timeout(timeout)
        .json(&body)
        .send()
        .map_err(|_| "the local model did not respond — is Ollama running?".to_string())?;
    if !response.status().is_success() {
        let status = response.status();
        let detail = response
            .json::<OllamaStreamLine>()
            .ok()
            .and_then(|l| l.error)
            .unwrap_or_else(|| status.to_string());
        return Err(format!("the local model failed: {detail}"));
    }
    let mut reply = String::new();
    for line in std::io::BufReader::new(response).lines() {
        let line = line.map_err(|e| format!("the local model's reply was cut off: {e}"))?;
        if line.trim().is_empty() {
            continue;
        }
        let parsed: OllamaStreamLine = serde_json::from_str(&line)
            .map_err(|e| format!("the local model sent an unreadable reply: {e}"))?;
        if let Some(error) = parsed.error {
            return Err(format!("the local model failed: {error}"));
        }
        if let Some(message) = parsed.message {
            if !message.content.is_empty() {
                on_delta(&message.content);
                reply.push_str(&message.content);
            }
        }
        if parsed.done {
            break;
        }
    }
    let reply = reply.trim();
    if reply.is_empty() {
        Err("the local model returned an empty reply".into())
    } else {
        Ok(reply.to_string())
    }
}

/// The model's maximum context length as Ollama reports it (`/api/show`), or
/// `None` when Ollama is unreachable or the model does not say.
pub fn ollama_context_length(
    client: &reqwest::blocking::Client,
    base_url: &str,
    model: &str,
) -> Option<u32> {
    let show: serde_json::Value = client
        .post(format!("{base_url}/api/show"))
        .timeout(Duration::from_secs(5))
        .json(&serde_json::json!({ "model": model }))
        .send()
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .ok()?;
    context_length_from_show(&show)
}

/// The on-disk size in bytes of each model Ollama has (`/api/tags`), by name;
/// empty when Ollama is unreachable.
pub fn ollama_model_sizes(
    client: &reqwest::blocking::Client,
    base_url: &str,
) -> std::collections::HashMap<String, u64> {
    let tags: Option<serde_json::Value> = client
        .get(format!("{base_url}/api/tags"))
        .timeout(Duration::from_secs(3))
        .send()
        .ok()
        .and_then(|r| r.error_for_status().ok())
        .and_then(|r| r.json().ok());
    model_sizes_from_tags(&tags.unwrap_or_default())
}

fn model_sizes_from_tags(tags: &serde_json::Value) -> std::collections::HashMap<String, u64> {
    tags.get("models")
        .and_then(|m| m.as_array())
        .into_iter()
        .flatten()
        .filter_map(|m| {
            Some((
                m.get("name")?.as_str()?.to_string(),
                m.get("size")?.as_u64()?,
            ))
        })
        .collect()
}

/// Reads `model_info["<architecture>.context_length"]` from a `/api/show` reply.
fn context_length_from_show(show: &serde_json::Value) -> Option<u32> {
    let info = show.get("model_info")?;
    let arch = info.get("general.architecture")?.as_str()?;
    let length = info.get(format!("{arch}.context_length"))?.as_u64()?;
    u32::try_from(length).ok()
}

#[cfg(test)]
mod context_length_tests {
    use super::*;

    #[test]
    fn model_sizes_are_read_from_tags() {
        let tags = serde_json::json!({ "models": [
            { "name": "gemma4:26b-a4b", "size": 16_000_000_000_u64 },
            { "name": "broken" }
        ]});
        let sizes = model_sizes_from_tags(&tags);
        assert_eq!(sizes.get("gemma4:26b-a4b"), Some(&16_000_000_000));
        assert_eq!(sizes.len(), 1);
        assert!(model_sizes_from_tags(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn the_architecture_s_context_length_is_read_from_show() {
        let show = serde_json::json!({
            "parameters": "num_ctx 8192",
            "model_info": {
                "general.architecture": "qwen35",
                "qwen35.context_length": 262144,
                "qwen35.embedding_length": 5120
            }
        });
        assert_eq!(context_length_from_show(&show), Some(262_144));
        let no_arch = serde_json::json!({ "model_info": { "qwen35.context_length": 4096 } });
        assert_eq!(context_length_from_show(&no_arch), None);
        assert_eq!(context_length_from_show(&serde_json::json!({})), None);
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;
    use std::io::{Read, Write};

    /// Serves one HTTP response with `status` and `body`, returning the URL.
    fn serve(
        status: &'static str,
        body: &'static str,
    ) -> (String, std::thread::JoinHandle<String>) {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            let mut request = vec![0; 16384];
            let n = stream.read(&mut request).unwrap();
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            String::from_utf8_lossy(&request[..n]).into_owned()
        });
        (url, thread)
    }

    #[test]
    fn deltas_arrive_in_order_and_make_up_the_reply() {
        let (url, server) = serve(
            "200 OK",
            "{\"message\":{\"content\":\"Soak \"},\"done\":false}\n\
             {\"message\":{\"content\":\"almonds [D1].\"},\"done\":false}\n\
             {\"message\":{\"content\":\"\"},\"done\":true}\n",
        );
        let mut deltas = Vec::new();
        let reply = ollama_chat_stream(
            &blocking_client(),
            &url,
            "m",
            "sys",
            "q",
            &[],
            0.2,
            Duration::from_secs(5),
            Some(8192),
            &mut |d| deltas.push(d.to_string()),
        )
        .unwrap();
        assert_eq!(deltas, ["Soak ", "almonds [D1]."]);
        assert_eq!(reply, "Soak almonds [D1].");
        let request = server.join().unwrap();
        assert!(request.contains("\"stream\":true") && request.contains("\"num_ctx\":8192"));
        assert!(!request.contains("\"images\""), "no images were attached");
    }

    #[test]
    fn attached_images_go_with_the_user_message() {
        let (url, server) = serve(
            "200 OK",
            "{\"message\":{\"content\":\"A chart.\"},\"done\":true}\n",
        );
        let reply = ollama_chat_stream(
            &blocking_client(),
            &url,
            "m",
            "sys",
            "What is this?",
            &["QUJD".to_string()],
            0.0,
            Duration::from_secs(5),
            None,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(reply, "A chart.");
        let request = server.join().unwrap();
        let body: serde_json::Value =
            serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["messages"][1]["content"], "What is this?");
        assert_eq!(body["messages"][1]["images"], serde_json::json!(["QUJD"]));
        assert!(body["messages"][0].get("images").is_none());
    }

    #[test]
    fn a_model_error_is_reported_with_ollama_s_reason() {
        let (url, _server) = serve("404 Not Found", "{\"error\":\"model \\\"x\\\" not found\"}");
        let err = ollama_chat_stream(
            &blocking_client(),
            &url,
            "x",
            "s",
            "q",
            &[],
            0.0,
            Duration::from_secs(5),
            None,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(err.contains("model \"x\" not found"), "{err}");
        let (url, _server) = serve("200 OK", "{\"error\":\"out of memory\"}\n");
        let err = ollama_chat_stream(
            &blocking_client(),
            &url,
            "x",
            "s",
            "q",
            &[],
            0.0,
            Duration::from_secs(5),
            None,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(err.contains("out of memory"), "{err}");
    }
}
