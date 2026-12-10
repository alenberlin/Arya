//! The bge-reranker-v2-m3 cross-encoder, run in-process on the GPU (Metal)
//! with candle.
//!
//! Chosen by spike S2: candle needs no second ONNX Runtime beside the one
//! sherpa-onnx bundles, runs on the GPU where ONNX Runtime 1.17 could only use
//! the CPU, and the model has no official ONNX export. Weights are fetched once
//! (SHA-256 pinned at a fixed Hugging Face revision) and stored as f16, which
//! scores identically to f32 on the golden set and peaks at ~1.7 GB instead of
//! ~4 GB.

use std::collections::HashMap;
use std::path::Path;

use candle_core::{DType, Device, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::models::xlm_roberta::{Config, XLMRobertaForSequenceClassification};
use tokenizers::{Tokenizer, TruncationParams};

use crate::error::{AryaError, AryaResult};

/// Directory name of the model under `models/rerank/`.
pub(crate) const MODEL_ID: &str = "bge-reranker-v2-m3";

const REVISION_URL: &str =
    "https://huggingface.co/BAAI/bge-reranker-v2-m3/resolve/953dc6f6f85a1b2dbfca4c34a2796e7dde08d41e";

/// A pinned file of the model repository.
struct Pinned {
    file: &'static str,
    sha256: &'static str,
}

const CONFIG: Pinned = Pinned {
    file: "config.json",
    sha256: "13dcd6c31d9fec9d1d8e158702072f62d7fa7d312a64b9fe057bec9a08cfe41a",
};
const TOKENIZER: Pinned = Pinned {
    file: "tokenizer.json",
    sha256: "69564b696052886ed0ac63fa393e928384e0f8caada38c1f4864a9bfbf379c15",
};
/// The published f32 weights; converted to [`WEIGHTS_F16`] and then removed.
const WEIGHTS_F32: Pinned = Pinned {
    file: "model.safetensors",
    sha256: "d9e3e081faff1eefb84019509b2f5558fd74c1a05a2c7db22f74174fcedb5286",
};
const WEIGHTS_F16: &str = "model.f16.safetensors";
/// The published weights are 2,271,071,852 bytes; a little headroom, no more.
const MAX_DOWNLOAD_BYTES: u64 = 2_400_000_000;

/// Files that must all be present for the model to load.
pub(crate) const REQUIRED_FILES: [&str; 3] = [CONFIG.file, TOKENIZER.file, WEIGHTS_F16];

/// Longest (question + passage) input in tokens; child chunks are at most 180
/// words, so truncation only ever trims a pathological passage.
const MAX_TOKENS: usize = 512;

/// Whether the converted model is in `dir`.
#[cfg(test)]
pub(crate) fn files_present(dir: &Path) -> bool {
    REQUIRED_FILES.iter().all(|f| dir.join(f).is_file())
}

/// Downloads and verifies the model into `dir`, then converts the weights to
/// f16. Blocking: runs on the reranker's own background thread.
pub(crate) fn fetch(dir: &Path) -> Result<(), String> {
    use crate::speech::models::{download_verified_with_limits, DownloadLimits};
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    remove_leftovers(dir);
    let limits = DownloadLimits {
        max_bytes: MAX_DOWNLOAD_BYTES,
        // At 2.3 GB no fixed cap fits every connection; a stalled transfer
        // still fails after 30 s without data.
        total_timeout: None,
    };
    for pinned in [&CONFIG, &TOKENIZER, &WEIGHTS_F32] {
        if pinned.file == WEIGHTS_F32.file && dir.join(WEIGHTS_F16).is_file() {
            continue;
        }
        let url = format!("{REVISION_URL}/{}", pinned.file);
        tracing::info!(file = pinned.file, "downloading the Knowledge reranker");
        tauri::async_runtime::block_on(download_verified_with_limits(
            &url,
            &dir.join(pinned.file),
            pinned.sha256,
            MODEL_ID,
            limits,
            |_, _| {},
        ))
        .map_err(|e| format!("could not download the reranker ({}): {e}", pinned.file))?;
    }
    let f32_path = dir.join(WEIGHTS_F32.file);
    if f32_path.is_file() {
        convert_to_f16(&f32_path, &dir.join(WEIGHTS_F16)).map_err(|e| e.to_string())?;
        // The f16 copy is all that is ever loaded; keeping the original would
        // cost another 2.3 GB of disk.
        let _ = std::fs::remove_file(&f32_path);
    }
    Ok(())
}

/// Deletes what an interrupted download or conversion left in `dir` (each
/// can be gigabytes, and a quit mid-transfer skips the in-process cleanup).
/// Safe because the directory is the reranker's alone and one app process
/// runs at most one fetch.
fn remove_leftovers(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // `.partial-<uuid>`: the downloader; `.partial`: our conversion;
        // `.tmp*`: the safetensors writer's temporary file.
        if name.contains(".partial") || name.starts_with(".tmp") {
            tracing::info!(file = %name, "removing an interrupted reranker download");
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Writes an f16 copy of the safetensors file `src` to `dst`, one tensor at a
/// time (peak memory is the f16 result plus the largest f32 tensor). Written
/// beside `dst` and renamed, so a torn conversion is never taken for a model.
pub(crate) fn convert_to_f16(src: &Path, dst: &Path) -> AryaResult<()> {
    // SAFETY: the file is ours, fully written and verified, and nothing
    // modifies it while it is mapped.
    let mapped = unsafe { candle_core::safetensors::MmapedSafetensors::new(src) }
        .map_err(AryaError::from_display)?;
    let mut tensors: HashMap<String, Tensor> = HashMap::new();
    for (name, _) in mapped.tensors() {
        let tensor = mapped
            .load(&name, &Device::Cpu)
            .and_then(|t| t.to_dtype(DType::F16))
            .map_err(AryaError::from_display)?;
        tensors.insert(name, tensor);
    }
    let partial = dst.with_extension("partial");
    candle_core::safetensors::save(&tensors, &partial).map_err(AryaError::from_display)?;
    // Durable before the rename (and the rename durable before the caller
    // deletes the original): a power cut must not leave a torn model under
    // the final name.
    std::fs::File::open(&partial)?.sync_all()?;
    std::fs::rename(&partial, dst).map_err(AryaError::from_display)?;
    if let Some(parent) = dst.parent() {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

/// Loads the model, deleting its files when they cannot be read so the next
/// attempt fetches them again (a torn or corrupt file would otherwise fail
/// every retry for good). A missing Metal GPU deletes nothing: re-fetching
/// would not help and would cost 2.3 GB each time.
pub(crate) fn load_or_discard(dir: &Path) -> AryaResult<CrossEncoder> {
    let device = Device::new_metal(0).map_err(AryaError::from_display)?;
    CrossEncoder::load_on(dir, device).inspect_err(|e| {
        tracing::warn!(error = %e, "the reranker files are unreadable; fetching them again later");
        for f in REQUIRED_FILES {
            let _ = std::fs::remove_file(dir.join(f));
        }
    })
}

/// The loaded cross-encoder.
pub(crate) struct CrossEncoder {
    model: XLMRobertaForSequenceClassification,
    tokenizer: Tokenizer,
    device: Device,
}

impl CrossEncoder {
    /// Loads the converted model from `dir` onto the GPU, keeping its files on
    /// failure (evaluation and tests; the app uses [`load_or_discard`]).
    #[cfg(test)]
    pub(crate) fn load(dir: &Path) -> AryaResult<Self> {
        Self::load_on(dir, Device::new_metal(0).map_err(AryaError::from_display)?)
    }

    fn load_on(dir: &Path, device: Device) -> AryaResult<Self> {
        let config: Config =
            serde_json::from_str(&std::fs::read_to_string(dir.join(CONFIG.file))?)?;
        let mut tokenizer =
            Tokenizer::from_file(dir.join(TOKENIZER.file)).map_err(AryaError::from_display)?;
        tokenizer
            .with_truncation(Some(TruncationParams {
                max_length: MAX_TOKENS,
                ..Default::default()
            }))
            .map_err(AryaError::from_display)?;
        // SAFETY: as in `convert_to_f16`; the file is never modified in place.
        let weights = unsafe {
            VarBuilder::from_mmaped_safetensors(&[dir.join(WEIGHTS_F16)], DType::F16, &device)
        }
        .map_err(AryaError::from_display)?;
        let model = XLMRobertaForSequenceClassification::new(1, &config, weights)
            .map_err(AryaError::from_display)?;
        Ok(Self {
            model,
            tokenizer,
            device,
        })
    }

    fn score_one(&self, query: &str, passage: &str) -> AryaResult<f32> {
        let encoding = self
            .tokenizer
            .encode((query, passage), true)
            .map_err(AryaError::from_display)?;
        let len = encoding.get_ids().len();
        let tensor = |values: &[u32]| {
            Tensor::from_slice(values, (1, len), &self.device).map_err(AryaError::from_display)
        };
        let ids = tensor(encoding.get_ids())?;
        let mask = tensor(encoding.get_attention_mask())?;
        let types = ids.zeros_like().map_err(AryaError::from_display)?;
        self.model
            .forward(&ids, &mask, &types)
            .and_then(|logits| logits.to_dtype(DType::F32))
            .and_then(|logits| logits.flatten_all())
            .and_then(|logits| logits.to_vec1::<f32>())
            .map_err(AryaError::from_display)?
            .first()
            .copied()
            .ok_or_else(|| AryaError::message("reranker returned no score"))
    }
}

impl super::rerank::Scorer for CrossEncoder {
    /// Scores one pair at a time: with no padding this was faster than any
    /// batch size on Metal in spike S2 (batch 1: 605 ms p50 for 20; batch 20:
    /// 1369 ms).
    fn score(&mut self, query: &str, passages: &[String]) -> Result<Vec<f32>, String> {
        passages
            .iter()
            .map(|p| self.score_one(query, p).map_err(|e| e.to_string()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kb::rerank::tests::Scratch;
    use crate::kb::rerank::Scorer;

    #[test]
    fn conversion_halves_every_tensor_and_keeps_its_values() {
        let tmp = Scratch::new();
        let src = tmp.0.as_path().join("w.safetensors");
        let dst = tmp.0.as_path().join("w.f16.safetensors");
        let a = Tensor::new(&[[0.5f32, -1.25], [3.0, 0.0]], &Device::Cpu).unwrap();
        let b = Tensor::new(&[7.0f32], &Device::Cpu).unwrap();
        candle_core::safetensors::save(
            &HashMap::from([("a".to_string(), a), ("b".to_string(), b)]),
            &src,
        )
        .unwrap();
        convert_to_f16(&src, &dst).unwrap();
        let out = candle_core::safetensors::load(&dst, &Device::Cpu).unwrap();
        assert_eq!(out.len(), 2);
        assert!(out.values().all(|t| t.dtype() == DType::F16));
        let a: Vec<Vec<f32>> = out["a"].to_dtype(DType::F32).unwrap().to_vec2().unwrap();
        assert_eq!(a, [[0.5, -1.25], [3.0, 0.0]]);
        assert!(!tmp.0.as_path().join("w.f16.partial").exists());
    }

    #[test]
    fn fetch_skips_files_already_downloaded_and_converts_the_weights() {
        let tmp = Scratch::new();
        let dir = tmp.0.as_path();
        std::fs::write(dir.join(CONFIG.file), b"{}").unwrap();
        std::fs::write(dir.join(TOKENIZER.file), b"{}").unwrap();
        let w = Tensor::new(&[1.5f32, 2.0], &Device::Cpu).unwrap();
        candle_core::safetensors::save(
            &HashMap::from([("w".to_string(), w)]),
            dir.join(WEIGHTS_F32.file),
        )
        .unwrap();
        // Every pinned file is present, so no request is made (the URLs are
        // never contacted in this test).
        fetch(dir).unwrap();
        assert!(files_present(dir));
        assert!(
            !dir.join(WEIGHTS_F32.file).exists(),
            "the f32 original is removed"
        );
        let out = candle_core::safetensors::load(dir.join(WEIGHTS_F16), &Device::Cpu).unwrap();
        assert_eq!(out["w"].dtype(), DType::F16);
    }

    #[test]
    fn fetch_first_removes_what_an_interrupted_run_left_behind() {
        let tmp = Scratch::new();
        let dir = tmp.0.as_path();
        for f in REQUIRED_FILES {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        let leftovers = ["model.partial-0b5c", "model.f16.partial", ".tmpA1b2C3"];
        for f in leftovers {
            std::fs::write(dir.join(f), b"half a model").unwrap();
        }
        fetch(dir).unwrap();
        for f in leftovers {
            assert!(!dir.join(f).exists(), "{f} left behind");
        }
        assert!(files_present(dir), "installed files are kept");
    }

    #[test]
    fn unreadable_model_files_are_deleted_so_the_next_attempt_fetches_them() {
        if Device::new_metal(0).is_err() {
            // Without Metal nothing is deleted, by design; nothing to test.
            return;
        }
        let tmp = Scratch::new();
        let dir = tmp.0.as_path();
        for f in REQUIRED_FILES {
            std::fs::write(dir.join(f), b"torn").unwrap();
        }
        assert!(load_or_discard(dir).is_err());
        assert!(!files_present(dir));
        assert!(REQUIRED_FILES.iter().all(|f| !dir.join(f).exists()));
    }

    #[test]
    fn the_model_is_present_only_with_every_required_file() {
        let tmp = Scratch::new();
        for (i, f) in REQUIRED_FILES.iter().enumerate() {
            assert!(!files_present(tmp.0.as_path()), "present after {i} files");
            std::fs::write(tmp.0.as_path().join(f), b"x").unwrap();
        }
        assert!(files_present(tmp.0.as_path()));
    }

    /// The real model ranks the passage that answers above one that does not.
    /// Needs the converted model in the app's data directory (fetched by the
    /// app on first Knowledge search, or by `fetch`).
    #[test]
    #[ignore = "needs the reranker model (fetched if missing: 2.3 GB) and a Metal GPU"]
    fn real_model_prefers_the_passage_that_answers() {
        let dir = crate::kb::rerank::models_dir(
            &std::path::PathBuf::from(std::env::var("HOME").unwrap())
                .join("Library/Application Support/dev.arya.app"),
        );
        // Completes an install whose files are already on disk (and fetches
        // whatever is missing).
        fetch(&dir).expect("fetch the reranker");
        let mut model = CrossEncoder::load(&dir).expect("load the converted model");
        let scores = model
            .score(
                "How long should mung beans soak before cooking?",
                &[
                    "SPROUTS\nSoak the mung beans overnight, 8 to 10 hours, then drain.".into(),
                    "DESSERTS\nBlend dates with cashews until smooth.".into(),
                ],
            )
            .unwrap();
        assert!(scores[0] > scores[1], "{scores:?}");
    }
}
