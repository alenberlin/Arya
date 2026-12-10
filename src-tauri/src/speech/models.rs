//! Speech model catalog and downloader.
//!
//! Every model is pinned by SHA-256; a download that does not match its pin
//! is discarded. Checksums were computed from the official
//! `ggml-org/whisper.cpp` Hugging Face artifacts at pin time.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use super::SpeechError;

/// A downloadable, pinned speech model.
#[derive(Debug, Clone)]
pub struct ModelSpec {
    /// Stable Arya-side id, e.g. `whisper-base.en`.
    pub id: &'static str,
    pub file_name: &'static str,
    pub url: &'static str,
    /// Lower-hex SHA-256 of the model file. Empty string means "record on
    /// first fetch" and is only permitted in development builds.
    pub sha256: &'static str,
    pub approx_bytes: u64,
}

/// Known models, smallest first. The default dictation/meeting model is
/// selected per feature in later milestones; the bench uses `whisper-base.en`.
pub const CATALOG: &[ModelSpec] = &[
    ModelSpec {
        id: "whisper-tiny.en",
        file_name: "ggml-tiny.en.bin",
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-tiny.en.bin",
        sha256: "921e4cf8686fdd993dcd081a5da5b6c365bfde1162e72b08d75ac75289920b1f",
        approx_bytes: 77_704_715,
    },
    ModelSpec {
        id: "whisper-base.en",
        file_name: "ggml-base.en.bin",
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.en.bin",
        sha256: "a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002",
        approx_bytes: 147_964_211,
    },
    ModelSpec {
        id: "whisper-large-v3-turbo-q5_0",
        file_name: "ggml-large-v3-turbo-q5_0.bin",
        url:
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin",
        sha256: "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
        approx_bytes: 574_041_195,
    },
];

pub fn find(id: &str) -> Option<&'static ModelSpec> {
    CATALOG.iter().find(|m| m.id == id)
}

struct DownloadFlight {
    lock: tokio::sync::Mutex<()>,
    cancelled: AtomicBool,
}
static DOWNLOADS: OnceLock<Mutex<HashMap<PathBuf, Weak<DownloadFlight>>>> = OnceLock::new();
fn flight(target: &Path) -> Arc<DownloadFlight> {
    let mut downloads = DOWNLOADS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    downloads.retain(|_, value| value.strong_count() > 0);
    if let Some(active) = downloads.get(target).and_then(Weak::upgrade) {
        return active;
    }
    let active = Arc::new(DownloadFlight {
        lock: tokio::sync::Mutex::new(()),
        cancelled: AtomicBool::new(false),
    });
    downloads.insert(target.to_owned(), Arc::downgrade(&active));
    active
}

/// Cancels an active download and every caller waiting for that same target.
pub fn cancel_download(target: &Path) {
    if let Some(active) = DOWNLOADS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(target)
        .and_then(Weak::upgrade)
    {
        active.cancelled.store(true, Ordering::SeqCst);
    }
}
async fn cancelled(flight: &DownloadFlight) {
    while !flight.cancelled.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Returns the local path for `spec` under `models_dir`, downloading and
/// verifying it first if missing.
pub async fn ensure_model(spec: &ModelSpec, models_dir: &Path) -> Result<PathBuf, SpeechError> {
    let target = models_dir.join(spec.file_name);
    if target.exists() {
        return Ok(target);
    }
    tokio::fs::create_dir_all(models_dir).await?;
    download_verified(spec.url, &target, spec.sha256, spec.id).await?;
    Ok(target)
}

/// Streams `url` to `<target>.partial`, verifies the SHA-256, then renames
/// into place so a torn download can never be mistaken for a model.
pub async fn download_verified(
    url: &str,
    target: &Path,
    expected_sha256: &str,
    name: &str,
) -> Result<(), SpeechError> {
    download_verified_with_progress(url, target, expected_sha256, name, |_, _| {}).await
}

/// As [`download_verified`], but calls `on_progress(received, total)` as bytes
/// arrive so the UI can render a progress bar. `total` is 0 when the server
/// doesn't send Content-Length. Used by the explicit "download model" button;
/// the lazy first-use path passes a no-op via [`download_verified`].
pub async fn download_verified_with_progress<F: Fn(u64, u64)>(
    url: &str,
    target: &Path,
    expected_sha256: &str,
    name: &str,
    on_progress: F,
) -> Result<(), SpeechError> {
    download_verified_with_limits(
        url,
        target,
        expected_sha256,
        name,
        DownloadLimits::SPEECH,
        on_progress,
    )
    .await
}

/// Size and time bounds for one model download.
#[derive(Debug, Clone, Copy)]
pub struct DownloadLimits {
    /// Larger bodies are refused before and during the transfer.
    pub max_bytes: u64,
    /// Cap on the whole transfer; `None` for files too large to bound by a
    /// fixed time, which then rely on the 30 s read-stall timeout alone.
    pub total_timeout: Option<Duration>,
}

impl DownloadLimits {
    /// The bounds speech models have always used.
    pub const SPEECH: Self = Self {
        max_bytes: 2 * 1024 * 1024 * 1024,
        total_timeout: Some(Duration::from_secs(600)),
    };
}

/// As [`download_verified_with_progress`], within `limits`.
pub async fn download_verified_with_limits<F: Fn(u64, u64)>(
    url: &str,
    target: &Path,
    expected_sha256: &str,
    name: &str,
    limits: DownloadLimits,
    on_progress: F,
) -> Result<(), SpeechError> {
    let active = flight(target);
    let _guard = tokio::select! {
        guard = active.lock.lock() => guard,
        _ = cancelled(&active) => return Err(SpeechError::Download("Download cancelled".into())),
        _ = tokio::time::sleep(Duration::from_secs(600)) => return Err(SpeechError::Download("Timed out waiting for model download".into())),
    };
    if active.cancelled.load(Ordering::SeqCst) {
        return Err(SpeechError::Download("Download cancelled".into()));
    }
    if target.exists() {
        return Ok(());
    }
    let partial = target.with_extension(format!("partial-{}", uuid::Uuid::new_v4()));
    let transfer = async {
        let mut client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(30));
        if let Some(total) = limits.total_timeout {
            client = client.timeout(total);
        }
        let client = client
            .build()
            .map_err(|e| SpeechError::Download(e.to_string()))?;
        let response = client
            .get(url)
            .send()
            .await
            .map_err(|e| SpeechError::Download(e.to_string()))?
            .error_for_status()
            .map_err(|e| SpeechError::Download(e.to_string()))?;
        let total = response.content_length().unwrap_or(0);
        if total > limits.max_bytes {
            return Err(SpeechError::Download("Model exceeds download limit".into()));
        }
        let mut file = tokio::fs::File::create(&partial).await?;
        let mut hasher = Sha256::new();
        let mut received: u64 = 0;
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| SpeechError::Download(e.to_string()))?;
            received += chunk.len() as u64;
            if received > limits.max_bytes {
                return Err(SpeechError::Download("Model exceeds download limit".into()));
            }
            hasher.update(&chunk);
            file.write_all(&chunk).await?;
            on_progress(received, total);
        }
        file.sync_all().await?;
        drop(file);
        let actual = format!("{:x}", hasher.finalize());
        if expected_sha256.is_empty() && !cfg!(debug_assertions) {
            return Err(SpeechError::Download(
                "Release models require a checksum".into(),
            ));
        }
        if !expected_sha256.is_empty() && actual != expected_sha256 {
            return Err(SpeechError::ChecksumMismatch {
                name: name.to_string(),
                expected: expected_sha256.to_string(),
                actual,
            });
        }
        tokio::fs::rename(&partial, target).await?;
        if let Some(parent) = target.parent() {
            std::fs::File::open(parent)?.sync_all()?;
        }
        Ok(())
    };
    let result = tokio::select! {
        result = transfer => result,
        _ = cancelled(&active) => Err(SpeechError::Download("Download cancelled".into())),
    };
    if result.is_err() {
        let _ = tokio::fs::remove_file(&partial).await;
    }
    result
}

/// One artifact of the streaming (online) model bundle.
struct StreamingFile {
    name: &'static str,
    sha256: &'static str,
}

/// The streaming zipformer transducer (int8) — English, ~73 MB total. Its four
/// artifacts are downloaded individually and SHA-256 pinned, mirroring the
/// single-file catalog above.
const STREAMING_REPO: &str =
    "https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26/resolve/main";
const STREAMING_FILES: &[StreamingFile] = &[
    StreamingFile {
        name: "encoder-epoch-99-avg-1-chunk-16-left-128.int8.onnx",
        sha256: "563fde436d16cf7607cf408cd6b30909819d03162652ef389c2450ced3f45ac1",
    },
    StreamingFile {
        name: "decoder-epoch-99-avg-1-chunk-16-left-128.int8.onnx",
        sha256: "98da299f471e38bb4e1a8df579b8cc9122d6039576a77e357b3c60f17dd83b02",
    },
    StreamingFile {
        name: "joiner-epoch-99-avg-1-chunk-16-left-128.int8.onnx",
        sha256: "d944208d660d67c8d72cd2acaeac971fa5ceb8c80e76c1968148846fedd6e297",
    },
    StreamingFile {
        name: "tokens.txt",
        sha256: "49e3c2646595fd907228b3c6787069658f67b17377c60aeb8619c4551b2316fb",
    },
];

/// Resolved local paths of the streaming model artifacts.
pub struct StreamingModelPaths {
    pub encoder: PathBuf,
    pub decoder: PathBuf,
    pub joiner: PathBuf,
    pub tokens: PathBuf,
}

/// Ensure the streaming model bundle is present under `models_dir`, downloading
/// and verifying any missing artifact, and return the four paths.
pub async fn ensure_streaming_model(models_dir: &Path) -> Result<StreamingModelPaths, SpeechError> {
    tokio::fs::create_dir_all(models_dir).await?;
    for file in STREAMING_FILES {
        let target = models_dir.join(file.name);
        if !target.exists() {
            let url = format!("{STREAMING_REPO}/{}", file.name);
            download_verified(&url, &target, file.sha256, file.name).await?;
        }
    }
    Ok(StreamingModelPaths {
        encoder: models_dir.join(STREAMING_FILES[0].name),
        decoder: models_dir.join(STREAMING_FILES[1].name),
        joiner: models_dir.join(STREAMING_FILES[2].name),
        tokens: models_dir.join(STREAMING_FILES[3].name),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_bundle_has_four_distinct_pinned_files() {
        assert_eq!(STREAMING_FILES.len(), 4);
        for file in STREAMING_FILES {
            assert_eq!(file.sha256.len(), 64, "{} needs a pinned sha256", file.name);
        }
        let mut names: Vec<_> = STREAMING_FILES.iter().map(|f| f.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 4);
    }

    #[test]
    fn catalog_ids_are_unique_and_findable() {
        for spec in CATALOG {
            assert_eq!(find(spec.id).map(|m| m.file_name), Some(spec.file_name));
        }
        let mut ids: Vec<_> = CATALOG.iter().map(|m| m.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), CATALOG.len());
    }

    fn server(body: &'static [u8], delay: Duration) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0; 4096];
            let _ = socket.read(&mut request);
            std::thread::sleep(delay);
            let _ = write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(body);
        });
        format!("http://{address}/model")
    }

    #[tokio::test]
    async fn checksum_mismatch_discards_actual_download() {
        let dir = std::env::temp_dir().join(format!("arya-download-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let target = dir.join("model.bin");
        let result = download_verified(
            &server(b"not a model", Duration::ZERO),
            &target,
            "deadbeef",
            "test",
        )
        .await;
        assert!(matches!(result, Err(SpeechError::ChecksumMismatch { .. })));
        assert!(!target.exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn stalled_download_is_cancellable_without_blocking_another_target() {
        let dir =
            std::env::temp_dir().join(format!("arya-cancel-download-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let slow = dir.join("slow.bin");
        let fast = dir.join("fast.bin");
        let slow_url = server(b"slow", Duration::from_millis(500));
        let fast_url = server(b"fast", Duration::ZERO);
        let fast_hash = format!("{:x}", Sha256::digest(b"fast"));
        let slow_task = download_verified(&slow_url, &slow, "deadbeef", "slow");
        let other_task = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            tokio::time::timeout(
                Duration::from_millis(300),
                download_verified(&fast_url, &fast, &fast_hash, "fast"),
            )
            .await
            .unwrap()
            .unwrap();
            cancel_download(&slow);
        };
        let (result, ()) = tokio::join!(slow_task, other_task);
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert!(!slow.exists());
        assert!(fast.exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn the_size_limit_is_the_callers_and_bodies_above_it_are_refused() {
        let dir = std::env::temp_dir().join(format!("arya-limit-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let body: &'static [u8] = b"ten bytes!";
        let hash = format!("{:x}", Sha256::digest(body));
        let small = DownloadLimits {
            max_bytes: 4,
            total_timeout: None,
        };
        let refused = dir.join("refused.bin");
        let err = download_verified_with_limits(
            &server(body, Duration::ZERO),
            &refused,
            &hash,
            "t",
            small,
            |_, _| {},
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("exceeds download limit"), "{err}");
        assert!(!refused.exists());
        let roomy = DownloadLimits {
            max_bytes: 100,
            total_timeout: None,
        };
        let kept = dir.join("kept.bin");
        download_verified_with_limits(
            &server(body, Duration::ZERO),
            &kept,
            &hash,
            "t",
            roomy,
            |_, _| {},
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&kept).unwrap(), body);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn existing_target_skips_download_without_network() {
        let dir =
            std::env::temp_dir().join(format!("arya-speech-singleflight-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let target = dir.join("model.bin");
        tokio::fs::write(&target, b"already here").await.unwrap();
        // An unreachable URL: the single-flight re-check must return Ok without
        // ever touching the network when the file is already in place.
        download_verified_with_progress(
            "http://127.0.0.1:1/nonexistent",
            &target,
            "deadbeef",
            "model",
            |_, _| {},
        )
        .await
        .unwrap();
        tokio::fs::remove_dir_all(&dir).await.unwrap();
    }
}
