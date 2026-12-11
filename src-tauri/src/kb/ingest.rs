//! Document ingestion: extract → chunk → embed → store, run on a background
//! blocking thread so a large PDF never stalls the UI.
//!
//! Ingestion is atomic per document: chunks are embedded fully in memory and
//! written in a single transaction, so a mid-run embedder failure leaves the
//! document's prior index intact and flips it to `failed` rather than emptying
//! it. Progress is reported over the `kb:progress` event and the document's
//! `status` column, so the UI reflects state whether or not it's listening.

use sqlx::SqlitePool;
use tauri::{AppHandle, Emitter, Manager};

use super::chunk::{index_text, Passage};
use super::{extract, ocr};
use crate::rag::embed::{Embedder, OllamaEmbedder};
use crate::vecmath::f32_to_blob;

/// Embed in bounded batches so one huge document doesn't build a single massive
/// request; each batch gets the embedder's own 120s window.
const EMBED_BATCH: usize = 48;

/// One expensive indexing job at a time, uploads and re-indexes alike.
fn ingest_gate() -> std::sync::Arc<tokio::sync::Semaphore> {
    static GATE: std::sync::OnceLock<std::sync::Arc<tokio::sync::Semaphore>> =
        std::sync::OnceLock::new();
    GATE.get_or_init(|| std::sync::Arc::new(tokio::sync::Semaphore::new(1)))
        .clone()
}

/// Serialize expensive ingestion across all requests, without occupying a
/// blocking worker while a job waits for its turn.
pub async fn run_queued(app: AppHandle, pool: SqlitePool, id: String) {
    let Ok(permit) = ingest_gate().acquire_owned().await else {
        return;
    };
    let _ = tauri::async_runtime::spawn_blocking(move || {
        let _permit = permit;
        let _ = ingest_blocking(&app, &pool, &id);
    })
    .await;
}

fn active(pool: &SqlitePool, id: &str, generation: i64) -> bool {
    tauri::async_runtime::block_on(sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM kb_documents WHERE id = ?1 AND status IN ('pending', 'processing') AND ingest_generation = ?2)").bind(id).bind(generation).fetch_one(pool)).unwrap_or(false)
}

/// What an ingest is doing, reported with its percentage while `processing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    /// Extracting text (and OCR); no percentage is known.
    Reading,
    /// Embedding the passages, `percent` done.
    Embedding,
}

impl Stage {
    fn as_str(self) -> &'static str {
        match self {
            Stage::Reading => "reading",
            Stage::Embedding => "embedding",
        }
    }
}

/// Percentage of `done` out of `total`, 0–100.
fn percent(done: usize, total: usize) -> u8 {
    if total == 0 {
        return 100;
    }
    u8::try_from((done.min(total) * 100) / total).unwrap_or(100)
}

fn emit_stage(app: &AppHandle, doc_id: &str, coll_id: &str, stage: Stage, percent: u8) {
    let _ = app.emit(
        "kb:progress",
        serde_json::json!({
            "documentId": doc_id,
            "collectionId": coll_id,
            "status": "processing",
            "error": null,
            "stage": stage.as_str(),
            "percent": percent,
        }),
    );
}

fn emit_progress(app: &AppHandle, doc_id: &str, coll_id: &str, status: &str, error: Option<&str>) {
    let _ = app.emit(
        "kb:progress",
        serde_json::json!({
            "documentId": doc_id,
            "collectionId": coll_id,
            "status": status,
            "error": error,
        }),
    );
}

fn set_status(
    pool: &SqlitePool,
    document_id: &str,
    status: &str,
    error: Option<&str>,
    generation: i64,
) -> crate::error::AryaResult<bool> {
    tauri::async_runtime::block_on(async {
        sqlx::query(
            "UPDATE kb_documents SET status = ?2, error = ?3, \
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1 AND status != 'cancelled' AND ingest_generation = ?4",
        )
        .bind(document_id)
        .bind(status)
        .bind(error)
        .bind(generation)
        .execute(pool)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(crate::error::AryaError::from_display)
    })
}

/// Ingest one document end-to-end (blocking). Marks it `processing`, then
/// `ready` or `failed`, emitting `kb:progress` at each transition. Returns the
/// inner error too so callers/tests can assert on it.
pub fn ingest_blocking(
    app: &AppHandle,
    pool: &SqlitePool,
    document_id: &str,
) -> crate::error::AryaResult<()> {
    let row = tauri::async_runtime::block_on(async {
        sqlx::query_as::<_, (String, String, String, String, i64)>(
            "SELECT collection_id, filename, ext, stored_path, ingest_generation FROM kb_documents WHERE id = ?1",
        )
        .bind(document_id)
        .fetch_optional(pool)
        .await
        .map_err(crate::error::AryaError::from_display)
    })?;
    let Some((collection_id, filename, ext, stored_path, generation)) = row else {
        return Err("document not found".into());
    };

    if !active(pool, document_id, generation) {
        return Err("ingestion cancelled or document removed".into());
    }
    if !set_status(pool, document_id, "processing", None, generation)? {
        return Err("ingestion was cancelled or replaced".into());
    }
    emit_progress(app, document_id, &collection_id, "processing", None);

    let app_data_dir = match app.path().app_data_dir() {
        Ok(dir) => dir,
        Err(e) => {
            let msg = e.to_string();
            set_status(pool, document_id, "failed", Some(&msg), generation)?;
            emit_progress(app, document_id, &collection_id, "failed", Some(&msg));
            return Err(crate::error::AryaError::message(msg));
        }
    };

    let embedder = OllamaEmbedder::new(crate::provider::ollama_url());
    let result = if embedder.is_available() {
        let job = IndexJob {
            pool,
            embedder: &embedder,
            extract: &isolated_extractor,
            document_id,
            collection_id: &collection_id,
            title: document_title(&filename),
            ext: &ext,
            stored_path: &stored_path,
            app_data_dir: &app_data_dir,
            mode: WriteMode::Ingest {
                generation: Some(generation),
            },
            on_stage: &|stage, done| emit_stage(app, document_id, &collection_id, stage, done),
        };
        index_document(&job, &|| active(pool, document_id, generation))
    } else {
        Err("the local embedding model (Ollama) isn't running".into())
    };
    match &result {
        Ok(()) => {
            emit_progress(app, document_id, &collection_id, "ready", None);
            // The index was replaced, so its summaries are written anew.
            super::summary::kick(app, pool);
        }
        Err(e) => {
            set_status(
                pool,
                document_id,
                "failed",
                Some(&e.to_string()),
                generation,
            )?;
            emit_progress(
                app,
                document_id,
                &collection_id,
                "failed",
                Some(&e.to_string()),
            );
        }
    }
    result
}

/// One document to (re-)index.
/// Reads a stored document (extension, file, app data dir) into text and
/// structure; the last argument says whether to keep going. Production runs
/// [`isolated_extractor`]; tests and the evaluation run extraction in-process.
pub(crate) type Extractor<'a> = &'a dyn Fn(
    &str,
    &std::path::Path,
    &std::path::Path,
    &dyn Fn() -> bool,
) -> crate::error::AryaResult<extract::Extracted>;

/// Extraction in the resource-limited worker process.
pub(crate) fn isolated_extractor(
    ext: &str,
    path: &std::path::Path,
    app_data_dir: &std::path::Path,
    keep_going: &dyn Fn() -> bool,
) -> crate::error::AryaResult<extract::Extracted> {
    super::extract_worker::extract_isolated(ext, path, app_data_dir, || !keep_going())
}

struct IndexJob<'a> {
    pool: &'a SqlitePool,
    embedder: &'a dyn Embedder,
    extract: Extractor<'a>,
    document_id: &'a str,
    collection_id: &'a str,
    /// Shown before every chunk's heading path ("Satvic Food Book 2").
    title: &'a str,
    ext: &'a str,
    stored_path: &'a str,
    app_data_dir: &'a std::path::Path,
    mode: WriteMode,
    /// Told what the job is doing and how far along it is.
    on_stage: &'a dyn Fn(Stage, u8),
}

/// The title a document's chunks are indexed under: its filename without the
/// extension.
pub(crate) fn document_title(filename: &str) -> &str {
    std::path::Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(filename)
}

/// Extract, chunk, embed and store one document. `keep_going` is polled while
/// extracting and between embedding batches; when it turns false the work is
/// abandoned without touching the stored index.
fn index_document(
    job: &IndexJob<'_>,
    keep_going: &dyn Fn() -> bool,
) -> crate::error::AryaResult<()> {
    let started = std::time::Instant::now();
    (job.on_stage)(Stage::Reading, 0);
    let extracted = (job.extract)(
        job.ext,
        std::path::Path::new(job.stored_path),
        job.app_data_dir,
        keep_going,
    )?;

    let passages = super::chunk::passages(&extracted);
    if passages.is_empty() {
        return Err("no readable text found in this document".into());
    }

    let texts: Vec<String> = passages
        .iter()
        .flat_map(|p| {
            let path = p.path_line();
            p.children
                .iter()
                .map(move |child| index_text(job.title, &path, child))
                .collect::<Vec<_>>()
        })
        .collect();
    // A background scheme switch can land while this document embeds; the
    // write then refuses the stale vectors and the document is embedded again
    // under the collection's new scheme.
    for _ in 0..3 {
        let scheme = tauri::async_runtime::block_on(super::embedding::collection_scheme(
            job.pool,
            job.collection_id,
        ))?;
        let mut embeddings: Vec<Vec<f32>> = Vec::with_capacity(texts.len());
        (job.on_stage)(Stage::Embedding, 0);
        for batch in texts.chunks(EMBED_BATCH) {
            if !keep_going() {
                return Err("ingestion cancelled or document removed".into());
            }
            if started.elapsed() > std::time::Duration::from_secs(600) {
                return Err("ingestion exceeded the 10-minute processing budget".into());
            }
            embeddings.extend(super::embedding::embed(
                job.embedder,
                scheme,
                batch,
                super::embedding::Purpose::Document,
            )?);
            (job.on_stage)(Stage::Embedding, percent(embeddings.len(), texts.len()));
        }
        if embeddings.len() != texts.len() {
            return Err(crate::error::AryaError::message(format!(
                "embedding model returned {} rows for {} chunks",
                embeddings.len(),
                texts.len()
            )));
        }
        match write_chunks(
            job.pool,
            job.document_id,
            job.collection_id,
            &passages,
            &embeddings,
            scheme,
            extracted.extractor,
            extracted.page_count,
            job.mode,
        )? {
            Written::Done => return Ok(()),
            Written::SchemeChanged => continue,
        }
    }
    Err("the collection's embedding model kept changing during indexing; try again".into())
}

/// Recover text for a document: text formats via [`extract`], image files via
/// [`ocr`], and text-poor PDFs (scans) fall back to OCR of their page images.
pub(crate) fn extract_with_ocr(
    ext: &str,
    bytes: &[u8],
    app_data_dir: &std::path::Path,
) -> crate::error::AryaResult<extract::Extracted> {
    if ocr::is_image_ext(ext) {
        return ocr::ocr_image_file(app_data_dir, bytes);
    }
    if !extract::is_text_ext(ext) {
        return Err(crate::error::AryaError::message(format!(
            "unsupported file type: .{ext}"
        )));
    }
    let extracted = extract::extract(ext, bytes)?;
    // A PDF with almost no extractable text is almost certainly a scan; try OCR
    // of its embedded page images and keep whichever recovered more text.
    if ext == "pdf" {
        let threshold = (extracted.page_count.max(1) as usize) * 8;
        if extracted.text_len() < threshold {
            if let Ok(ocr_extracted) = ocr::ocr_pdf_images(app_data_dir, bytes) {
                if ocr_extracted.text_len() > extracted.text_len() {
                    return Ok(ocr_extracted);
                }
            }
        }
    }
    Ok(extracted)
}

/// Version of the ingestion pipeline (extraction + chunking). Documents
/// indexed by an older one are re-indexed in the background.
/// 1: PDF structure and parent/child passages. 2: headings from Markdown,
/// HTML and DOCX; EPUB.
pub(crate) const PIPELINE_VERSION: i64 = 2;

/// Which document states a write may replace.
#[derive(Debug, Clone, Copy)]
pub(crate) enum WriteMode {
    /// A (re-)ingest the user started: the document must not be cancelled and,
    /// when given, still be on `generation`. Marks it ready.
    Ingest { generation: Option<i64> },
    /// A background re-index of a document that stays searchable meanwhile:
    /// it must still be `ready` on `generation`, or the result is discarded.
    Refresh { generation: i64 },
}

/// Outcome of [`write_chunks`].
#[derive(Debug, PartialEq, Eq)]
enum Written {
    Done,
    /// The collection moved to another scheme after `embeddings` were made;
    /// nothing was written.
    SchemeChanged,
}

/// Replace a document's passages and chunks (index + FTS mirror) and mark it
/// ready, all in one transaction. `embeddings` has one row per child, in
/// passage order, made with `scheme`.
#[allow(clippy::too_many_arguments)]
fn write_chunks(
    pool: &SqlitePool,
    document_id: &str,
    collection_id: &str,
    passages: &[Passage],
    embeddings: &[Vec<f32>],
    scheme: &super::embedding::Scheme,
    extractor: &str,
    page_count: i64,
    mode: WriteMode,
) -> crate::error::AryaResult<Written> {
    let chunk_count = passages.iter().map(|p| p.children.len()).sum::<usize>();
    if chunk_count != embeddings.len() {
        return Err("embedding count does not match the chunks".into());
    }
    tauri::async_runtime::block_on(async {
        let mut tx = pool
            .begin()
            .await
            .map_err(crate::error::AryaError::from_display)?;
        let current: Option<(String, i64)> =
            sqlx::query_as("SELECT status, ingest_generation FROM kb_documents WHERE id = ?1")
                .bind(document_id)
                .fetch_optional(&mut *tx)
                .await?;
        let allowed = current
            .as_ref()
            .is_some_and(|(status, generation)| match mode {
                WriteMode::Ingest {
                    generation: expected,
                } => status != "cancelled" && expected.is_none_or(|e| e == *generation),
                WriteMode::Refresh {
                    generation: expected,
                } => status == "ready" && expected == *generation,
            });
        if !allowed {
            return Err(crate::error::AryaError::message(
                "ingestion cancelled or document removed",
            ));
        }
        let collection_scheme: Option<String> =
            sqlx::query_scalar("SELECT embed_scheme FROM kb_collections WHERE id = ?1")
                .bind(collection_id)
                .fetch_optional(&mut *tx)
                .await?;
        if collection_scheme.as_deref() != Some(scheme.id) {
            return Ok(Written::SchemeChanged);
        }
        for table in ["kb_chunks", "kb_chunks_fts", "kb_passages"] {
            sqlx::query(&format!("DELETE FROM {table} WHERE document_id = ?1"))
                .bind(document_id)
                .execute(&mut *tx)
                .await
                .map_err(crate::error::AryaError::from_display)?;
        }
        let mut vectors = embeddings.iter();
        let mut ordinal = 0_i64;
        for (passage_ordinal, passage) in passages.iter().enumerate() {
            let passage_id = uuid::Uuid::new_v4().to_string();
            let path = passage.path_line();
            sqlx::query(
                "INSERT INTO kb_passages \
                     (id, collection_id, document_id, ordinal, heading_path, page_start, page_end, content) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )
            .bind(&passage_id)
            .bind(collection_id)
            .bind(document_id)
            .bind(passage_ordinal as i64)
            .bind(&path)
            .bind(passage.page_start)
            .bind(passage.page_end)
            .bind(&passage.text)
            .execute(&mut *tx)
            .await
            .map_err(crate::error::AryaError::from_display)?;
            for child in &passage.children {
                let embedding = vectors.next().expect("counts checked above");
                let chunk_id = uuid::Uuid::new_v4().to_string();
                sqlx::query(
                    "INSERT INTO kb_chunks \
                         (id, collection_id, document_id, ordinal, page, content, embedding, model, passage_id, heading_path) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                )
                .bind(&chunk_id)
                .bind(collection_id)
                .bind(document_id)
                .bind(ordinal)
                .bind(passage.page_start)
                .bind(child.as_str())
                .bind(f32_to_blob(embedding))
                .bind(scheme.id)
                .bind(&passage_id)
                .bind(&path)
                .execute(&mut *tx)
                .await
                .map_err(crate::error::AryaError::from_display)?;
                // Keywords match the heading path too, so a recipe's name finds
                // the steps printed under it.
                let keyword_text = if path.is_empty() {
                    child.clone()
                } else {
                    format!("{path}\n{child}")
                };
                sqlx::query(
                    "INSERT INTO kb_chunks_fts (chunk_id, document_id, collection_id, content) \
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .bind(&chunk_id)
                .bind(document_id)
                .bind(collection_id)
                .bind(keyword_text)
                .execute(&mut *tx)
                .await
                .map_err(crate::error::AryaError::from_display)?;
                ordinal += 1;
            }
        }
        sqlx::query(
            "UPDATE kb_documents SET status = 'ready', extractor = ?2, page_count = ?3, \
                 chunk_count = ?4, pipeline_version = ?5, error = NULL, \
                 summary_status = 'pending', summary_done = 0, summary_total = 0, \
                 summary_error = NULL, \
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1",
        )
        .bind(document_id)
        .bind(extractor)
        .bind(page_count)
        .bind(chunk_count as i64)
        .bind(PIPELINE_VERSION)
        .execute(&mut *tx)
        .await
        .map_err(crate::error::AryaError::from_display)?;
        tx.commit()
            .await
            .map_err(crate::error::AryaError::from_display)?;
        Ok(Written::Done)
    })
}

/// Ready documents whose index an older pipeline built, oldest first.
pub(crate) async fn outdated_documents(pool: &SqlitePool) -> crate::error::AryaResult<Vec<String>> {
    sqlx::query_scalar(
        "SELECT id FROM kb_documents WHERE status = 'ready' AND pipeline_version < ?1 \
         ORDER BY created_at, id",
    )
    .bind(PIPELINE_VERSION)
    .fetch_all(pool)
    .await
    .map_err(crate::error::AryaError::from_display)
}

/// Re-indexes one ready document with the current pipeline while its old index
/// keeps serving searches; the new index replaces it atomically at the end.
/// If the document is deleted, re-uploaded or retried meanwhile, the work is
/// discarded. On failure the old index stays (retried at the next launch).
pub(crate) fn refresh_document(
    pool: &SqlitePool,
    document_id: &str,
    app_data_dir: &std::path::Path,
    embedder: &dyn Embedder,
    extract: Extractor<'_>,
) -> crate::error::AryaResult<()> {
    let row: Option<(String, String, String, String, i64)> = tauri::async_runtime::block_on(
        sqlx::query_as(
            "SELECT collection_id, filename, ext, stored_path, ingest_generation FROM kb_documents \
             WHERE id = ?1 AND status = 'ready'",
        )
        .bind(document_id)
        .fetch_optional(pool),
    )
    .map_err(crate::error::AryaError::from_display)?;
    let Some((collection_id, filename, ext, stored_path, generation)) = row else {
        return Err("document is no longer ready".into());
    };
    let still_ready = || {
        tauri::async_runtime::block_on(
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM kb_documents WHERE id = ?1 AND status = 'ready' AND ingest_generation = ?2)",
            )
            .bind(document_id)
            .bind(generation)
            .fetch_one(pool),
        )
        .unwrap_or(false)
    };
    let job = IndexJob {
        pool,
        embedder,
        extract,
        document_id,
        collection_id: &collection_id,
        title: document_title(&filename),
        ext: &ext,
        stored_path: &stored_path,
        app_data_dir,
        mode: WriteMode::Refresh { generation },
        // A background refresh of a searchable document reports nothing.
        on_stage: &|_, _| {},
    };
    index_document(&job, &still_ready)
}

/// At startup, re-queue documents left `pending`/`processing` by a crash or
/// quit mid-ingest so they finish (or fail cleanly) rather than hanging forever.
pub async fn recover_unfinished(app: AppHandle, pool: SqlitePool) {
    if let Err(e) = super::summary::retry_failed(&pool).await {
        tracing::warn!(error = %e, "kb: could not requeue failed summaries");
    }
    let ids: Vec<String> = match sqlx::query_scalar(
        "SELECT id FROM kb_documents WHERE status IN ('pending', 'processing')",
    )
    .fetch_all(&pool)
    .await
    {
        Ok(v) => v,
        Err(_) => return,
    };
    for id in ids {
        let app = app.clone();
        let pool = pool.clone();
        run_queued(app, pool.clone(), id).await;
    }
    // Move collections to the current embedding scheme in the background;
    // each keeps answering from its old vectors until its switch commits, and
    // an interrupted move resumes on the next launch.
    let upgrade_pool = pool.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || {
        let embedder = OllamaEmbedder::new(crate::provider::ollama_url());
        if !embedder.is_available() {
            return;
        }
        match super::embedding::reembed_outdated_blocking(&upgrade_pool, &embedder) {
            Ok(0) => {}
            Ok(n) => tracing::info!(
                chunks = n,
                "kb: moved passages to the current embedding scheme"
            ),
            Err(e) => {
                tracing::warn!(error = %e, "kb: embedding scheme move deferred to next launch")
            }
        }
    })
    .await;
    refresh_outdated(app.clone(), pool.clone()).await;
    // Summaries left unfinished by a quit, and those of documents indexed
    // before summaries existed.
    super::summary::kick(&app, &pool);
}

/// Re-indexes documents built by an older pipeline, one at a time through the
/// same queue as user uploads, so a new upload never waits behind the whole
/// library.
async fn refresh_outdated(app: AppHandle, pool: SqlitePool) {
    let Ok(app_data_dir) = app.path().app_data_dir() else {
        return;
    };
    let Ok(ids) = outdated_documents(&pool).await else {
        return;
    };
    for id in ids {
        let Ok(permit) = ingest_gate().acquire_owned().await else {
            return;
        };
        let (app, pool, dir) = (app.clone(), pool.clone(), app_data_dir.clone());
        let _ = tauri::async_runtime::spawn_blocking(move || {
            let _permit = permit;
            let embedder = OllamaEmbedder::new(crate::provider::ollama_url());
            if !embedder.is_available() {
                return;
            }
            match refresh_document(&pool, &id, &dir, &embedder, &isolated_extractor) {
                Ok(()) => {
                    let collection: Option<String> = tauri::async_runtime::block_on(
                        sqlx::query_scalar("SELECT collection_id FROM kb_documents WHERE id = ?1")
                            .bind(&id)
                            .fetch_optional(&pool),
                    )
                    .ok()
                    .flatten();
                    if let Some(collection) = collection {
                        emit_progress(&app, &id, &collection, "ready", None);
                    }
                    super::summary::kick(&app, &pool);
                }
                Err(e) => tracing::warn!(document = %id, error = %e, "kb: re-index deferred"),
            }
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_pool;

    // `write_chunks` blocks internally (mirrors the rag reindex pattern), so its
    // tests are plain `#[test]`s that drive async setup/asserts via block_on —
    // calling a blocking fn from inside a `#[tokio::test]` runtime would panic.
    /// One unstructured passage per text, each with a single child.
    fn flat(texts: &[(Option<i64>, &str)]) -> Vec<Passage> {
        texts
            .iter()
            .map(|(page, text)| Passage {
                heading_path: Vec::new(),
                page_start: *page,
                page_end: *page,
                text: text.to_string(),
                children: vec![text.to_string()],
            })
            .collect()
    }

    async fn seed_doc(pool: &SqlitePool, status: &str, generation: i64) {
        sqlx::query("INSERT INTO kb_collections (id, name) VALUES ('c', 'C')")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO kb_documents (id, collection_id, filename, status, ingest_generation) \
             VALUES ('d', 'c', 'Book.pdf', ?1, ?2)",
        )
        .bind(status)
        .bind(generation)
        .execute(pool)
        .await
        .unwrap();
    }

    fn recipe() -> Vec<Passage> {
        vec![Passage {
            heading_path: vec!["MAIN COURSE".into(), "DAHI VADA".into()],
            page_start: Some(76),
            page_end: Some(77),
            text: "Steam for 30 mins on low flame.\nServe chilled.".into(),
            children: vec![
                "Steam for 30 mins on low flame.".into(),
                "Serve chilled.".into(),
            ],
        }]
    }

    #[test]
    fn passages_are_stored_with_their_path_and_pages_and_children_point_at_them() {
        let pool = tauri::async_runtime::block_on(test_pool());
        tauri::async_runtime::block_on(seed_doc(&pool, "processing", 0));
        write_chunks(
            &pool,
            "d",
            "c",
            &recipe(),
            &[vec![1.0, 0.0], vec![0.0, 1.0]],
            &crate::rag::embed::NOMIC_V1,
            "text",
            90,
            WriteMode::Ingest {
                generation: Some(0),
            },
        )
        .unwrap();
        tauri::async_runtime::block_on(async {
            let (id, path, start, end, content): (String, String, Option<i64>, Option<i64>, String) =
                sqlx::query_as("SELECT id, heading_path, page_start, page_end, content FROM kb_passages WHERE document_id = 'd'")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(path, "MAIN COURSE › DAHI VADA");
            assert_eq!((start, end), (Some(76), Some(77)));
            assert_eq!(content, "Steam for 30 mins on low flame.\nServe chilled.");
            let children: Vec<(String, String, Option<i64>)> = sqlx::query_as(
                "SELECT passage_id, heading_path, page FROM kb_chunks WHERE document_id = 'd' ORDER BY ordinal",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(children.len(), 2);
            assert!(children
                .iter()
                .all(|(p, h, page)| p == &id && h == &path && *page == Some(76)));
            // The recipe name is findable by keyword although no child body contains it.
            let hits: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM kb_chunks_fts WHERE kb_chunks_fts MATCH '\"dahi\"'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(hits, 2);
            let version: i64 =
                sqlx::query_scalar("SELECT pipeline_version FROM kb_documents WHERE id = 'd'")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(version, PIPELINE_VERSION);
        });
    }

    #[test]
    fn a_refresh_swaps_the_index_of_a_ready_document_and_leaves_its_chats_alone() {
        let pool = tauri::async_runtime::block_on(test_pool());
        tauri::async_runtime::block_on(async {
            seed_doc(&pool, "ready", 3).await;
            sqlx::query("INSERT INTO kb_sessions (id, collection_id) VALUES ('s', 'c')")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO kb_session_messages (id, session_id, role, content, citations_json) \
                 VALUES ('m', 's', 'assistant', 'Old answer [D1].', ?1)",
            )
            .bind(r#"[{"key":"D1","documentId":"d","filename":"Book.pdf","page":76,"quote":"Steam"}]"#)
            .execute(&pool)
            .await
            .unwrap();
        });
        write_chunks(
            &pool,
            "d",
            "c",
            &flat(&[(Some(1), "old")]),
            &[vec![1.0, 0.0]],
            &crate::rag::embed::NOMIC_V1,
            "text",
            1,
            WriteMode::Ingest {
                generation: Some(3),
            },
        )
        .unwrap();
        write_chunks(
            &pool,
            "d",
            "c",
            &recipe(),
            &[vec![1.0, 0.0], vec![0.0, 1.0]],
            &crate::rag::embed::NOMIC_V1,
            "text",
            90,
            WriteMode::Refresh { generation: 3 },
        )
        .unwrap();
        tauri::async_runtime::block_on(async {
            let (status, chunks): (String, i64) =
                sqlx::query_as("SELECT status, chunk_count FROM kb_documents WHERE id = 'd'")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!((status.as_str(), chunks), ("ready", 2));
            let contents: Vec<String> = sqlx::query_scalar(
                "SELECT content FROM kb_chunks WHERE document_id = 'd' ORDER BY ordinal",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(
                contents,
                ["Steam for 30 mins on low flame.", "Serve chilled."]
            );
            // Earlier answers keep their text and their citations still name the document.
            let (content, citations): (String, String) = sqlx::query_as(
                "SELECT content, citations_json FROM kb_session_messages WHERE id = 'm'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(content, "Old answer [D1].");
            assert!(citations.contains(r#""documentId":"d""#));
        });
    }

    #[test]
    fn a_refresh_never_overwrites_a_document_that_changed_meanwhile() {
        for (status, generation) in [("ready", 4), ("processing", 3), ("cancelled", 3)] {
            let pool = tauri::async_runtime::block_on(test_pool());
            tauri::async_runtime::block_on(seed_doc(&pool, status, generation));
            let result = write_chunks(
                &pool,
                "d",
                "c",
                &recipe(),
                &[vec![1.0, 0.0], vec![0.0, 1.0]],
                &crate::rag::embed::NOMIC_V1,
                "text",
                90,
                WriteMode::Refresh { generation: 3 },
            );
            assert!(result.is_err(), "{status} gen {generation}");
            let (after, chunks): (String, i64) = tauri::async_runtime::block_on(
                sqlx::query_as("SELECT status, (SELECT COUNT(*) FROM kb_chunks) FROM kb_documents WHERE id = 'd'").fetch_one(&pool),
            )
            .unwrap();
            assert_eq!((after.as_str(), chunks), (status, 0));
        }
    }

    fn structured(
        _: &str,
        _: &std::path::Path,
        _: &std::path::Path,
        _: &dyn Fn() -> bool,
    ) -> crate::error::AryaResult<extract::Extracted> {
        use extract::{Block, BlockKind};
        Ok(extract::Extracted {
            pages: vec![extract::Page {
                page: Some(1),
                text: "DAHI VADA Steam for 30 mins.".into(),
            }],
            blocks: vec![
                Block {
                    page: Some(1),
                    kind: BlockKind::Heading { level: 1 },
                    text: "DAHI VADA".into(),
                },
                Block {
                    page: Some(1),
                    kind: BlockKind::Text,
                    text: "Steam for 30 mins.".into(),
                },
            ],
            extractor: "text",
            page_count: 1,
        })
    }

    fn unreadable(
        _: &str,
        _: &std::path::Path,
        _: &std::path::Path,
        _: &dyn Fn() -> bool,
    ) -> crate::error::AryaResult<extract::Extracted> {
        Err("could not read PDF".into())
    }

    async fn seed_library(pool: &SqlitePool) {
        sqlx::query("INSERT INTO kb_collections (id, name) VALUES ('c', 'C')")
            .execute(pool)
            .await
            .unwrap();
        for (id, status, version) in [
            ("old", "ready", 0),
            ("current", "ready", PIPELINE_VERSION),
            ("busy", "processing", 0),
        ] {
            sqlx::query(
                "INSERT INTO kb_documents (id, collection_id, filename, ext, status, pipeline_version) \
                 VALUES (?1, 'c', 'Book 2.pdf', 'pdf', ?2, ?3)",
            )
            .bind(id)
            .bind(status)
            .bind(version)
            .execute(pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO kb_chunks (id, collection_id, document_id, ordinal, content, embedding, model) \
                 VALUES (?1, 'c', ?2, 0, 'legacy text', ?3, 'm')",
            )
            .bind(format!("k-{id}"))
            .bind(id)
            .bind(f32_to_blob(&[1.0]))
            .execute(pool)
            .await
            .unwrap();
        }
    }

    #[test]
    fn a_write_embedded_under_a_scheme_the_collection_left_is_refused() {
        let pool = tauri::async_runtime::block_on(test_pool());
        tauri::async_runtime::block_on(seed_doc(&pool, "processing", 0));
        let written = write_chunks(
            &pool,
            "d",
            "c",
            &recipe(),
            &[vec![1.0, 0.0], vec![0.0, 1.0]],
            &crate::rag::embed::GEMMA_300M,
            "text",
            90,
            WriteMode::Ingest {
                generation: Some(0),
            },
        )
        .unwrap();
        assert_eq!(written, Written::SchemeChanged);
        tauri::async_runtime::block_on(async {
            let chunks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM kb_chunks")
                .fetch_one(&pool)
                .await
                .unwrap();
            let status: String =
                sqlx::query_scalar("SELECT status FROM kb_documents WHERE id = 'd'")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!((chunks, status.as_str()), (0, "processing"));
        });
    }

    /// Moves collection `c` to EmbeddingGemma during its first embed call, as
    /// a background scheme switch would.
    struct SwitchingEmbedder<'a> {
        pool: &'a SqlitePool,
        inner: crate::rag::embed::tests::RecordingEmbedder,
    }

    impl crate::rag::embed::Embedder for SwitchingEmbedder<'_> {
        fn embed(
            &self,
            scheme: &crate::rag::embed::Scheme,
            texts: &[String],
        ) -> crate::error::AryaResult<Vec<Vec<f32>>> {
            if self.inner.1.lock().unwrap().is_empty() {
                tauri::async_runtime::block_on(
                    sqlx::query("UPDATE kb_collections SET embed_scheme = ?1 WHERE id = 'c'")
                        .bind(crate::rag::embed::GEMMA_300M.id)
                        .execute(self.pool),
                )
                .unwrap();
            }
            self.inner.embed(scheme, texts)
        }
    }

    #[test]
    fn a_document_indexed_across_a_scheme_switch_is_stored_under_the_new_scheme() {
        let pool = tauri::async_runtime::block_on(test_pool());
        tauri::async_runtime::block_on(seed_library(&pool));
        let embedder = SwitchingEmbedder {
            pool: &pool,
            inner: Default::default(),
        };
        refresh_document(
            &pool,
            "old",
            std::path::Path::new("/tmp"),
            &embedder,
            &structured,
        )
        .unwrap();
        assert_eq!(
            *embedder.inner.1.lock().unwrap(),
            ["nomic-embed-text", "embeddinggemma"]
        );
        let model: String = tauri::async_runtime::block_on(
            sqlx::query_scalar("SELECT model FROM kb_chunks WHERE document_id = 'old'")
                .fetch_one(&pool),
        )
        .unwrap();
        assert_eq!(model, crate::rag::embed::GEMMA_300M.id);
    }

    #[test]
    fn an_ingest_reports_reading_then_embedding_up_to_100_percent() {
        let pool = tauri::async_runtime::block_on(test_pool());
        tauri::async_runtime::block_on(seed_library(&pool));
        let stages = std::sync::Mutex::new(Vec::new());
        let embedder = crate::rag::embed::tests::RecordingEmbedder::default();
        let job = IndexJob {
            pool: &pool,
            embedder: &embedder,
            extract: &structured,
            document_id: "old",
            collection_id: "c",
            title: "Book 2",
            ext: "pdf",
            stored_path: "/nonexistent",
            app_data_dir: std::path::Path::new("/tmp"),
            mode: WriteMode::Ingest { generation: None },
            on_stage: &|stage, done| stages.lock().unwrap().push((stage, done)),
        };
        index_document(&job, &|| true).unwrap();
        assert_eq!(
            *stages.lock().unwrap(),
            [
                (Stage::Reading, 0),
                (Stage::Embedding, 0),
                (Stage::Embedding, 100)
            ]
        );
        assert_eq!(percent(1, 3), 33);
        assert_eq!(percent(0, 0), 100);
    }

    #[test]
    fn only_ready_documents_from_an_older_pipeline_are_re_indexed() {
        let pool = tauri::async_runtime::block_on(test_pool());
        tauri::async_runtime::block_on(seed_library(&pool));
        assert_eq!(
            tauri::async_runtime::block_on(outdated_documents(&pool)).unwrap(),
            ["old"]
        );

        let embedder = crate::rag::embed::tests::RecordingEmbedder::default();
        let dir = std::path::Path::new("/tmp");
        refresh_document(&pool, "old", dir, &embedder, &structured).unwrap();
        // Indexed under its title and heading path, as a document.
        assert_eq!(
            *embedder.0.lock().unwrap(),
            ["search_document: Book 2 › DAHI VADA\nSteam for 30 mins."]
        );
        tauri::async_runtime::block_on(async {
            let (status, version): (String, i64) = sqlx::query_as(
                "SELECT status, pipeline_version FROM kb_documents WHERE id = 'old'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!((status.as_str(), version), ("ready", PIPELINE_VERSION));
            let path: String =
                sqlx::query_scalar("SELECT heading_path FROM kb_chunks WHERE document_id = 'old'")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(path, "DAHI VADA");
            assert!(outdated_documents(&pool).await.unwrap().is_empty());
        });
        // A document mid-ingest is the upload's business, not the re-index's.
        assert!(refresh_document(&pool, "busy", dir, &embedder, &structured).is_err());
    }

    #[test]
    fn a_failed_re_index_keeps_the_old_index_searchable() {
        let pool = tauri::async_runtime::block_on(test_pool());
        tauri::async_runtime::block_on(seed_library(&pool));
        let embedder = crate::rag::embed::tests::RecordingEmbedder::default();
        let dir = std::path::Path::new("/tmp");
        assert!(refresh_document(&pool, "old", dir, &embedder, &unreadable).is_err());
        tauri::async_runtime::block_on(async {
            let (status, version, content): (String, i64, String) = sqlx::query_as(
                "SELECT d.status, d.pipeline_version, c.content FROM kb_documents d \
                 JOIN kb_chunks c ON c.document_id = d.id WHERE d.id = 'old'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(
                (status.as_str(), version, content.as_str()),
                ("ready", 0, "legacy text")
            );
        });
    }

    #[test]
    fn write_chunks_populates_index_and_fts_and_marks_ready() {
        let pool = tauri::async_runtime::block_on(test_pool());
        tauri::async_runtime::block_on(async {
            sqlx::query("INSERT INTO kb_collections (id, name) VALUES ('c1', 'C')")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO kb_documents (id, collection_id, filename, ext, status, \
                 summary_status, summary_done, summary_total) \
                 VALUES ('d1', 'c1', 'a.txt', 'txt', 'processing', 'ready', 3, 3)",
            )
            .execute(&pool)
            .await
            .unwrap();
            // A summary of the previous index, which the new one replaces.
            sqlx::query(
                "INSERT INTO kb_passages (id, collection_id, document_id, ordinal, content, kind, summary_key) \
                 VALUES ('old', 'c1', 'd1', 1000000, 'old summary', 'summary', 'k')",
            )
            .execute(&pool)
            .await
            .unwrap();
        });

        let chunks = flat(&[
            (Some(1), "quarterly revenue grew"),
            (None, "hiring plan for engineering"),
        ]);
        let embeddings = vec![vec![0.1_f32, 0.2, 0.3], vec![0.4, 0.5, 0.6]];
        write_chunks(
            &pool,
            "d1",
            "c1",
            &chunks,
            &embeddings,
            &crate::rag::embed::NOMIC_V1,
            "text",
            1,
            WriteMode::Ingest { generation: None },
        )
        .unwrap();

        tauri::async_runtime::block_on(async {
            let (status, chunk_count): (String, i64) =
                sqlx::query_as("SELECT status, chunk_count FROM kb_documents WHERE id = 'd1'")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(status, "ready");
            assert_eq!(chunk_count, 2);
            // The new index gets new summaries; the old ones are gone.
            let summaries: (String, i64, i64) = sqlx::query_as(
                "SELECT summary_status, summary_done, \
                 (SELECT COUNT(*) FROM kb_passages WHERE kind = 'summary') \
                 FROM kb_documents WHERE id = 'd1'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(summaries, ("pending".into(), 0, 0));

            let chunks_n: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM kb_chunks WHERE document_id='d1'")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(chunks_n, 2);

            // FTS mirror is queryable.
            let fts_hit: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM kb_chunks_fts WHERE kb_chunks_fts MATCH 'revenue'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(fts_hit, 1);
        });
    }

    #[test]
    fn cancelled_generation_cannot_overwrite_retry_chunks() {
        let pool = tauri::async_runtime::block_on(test_pool());
        tauri::async_runtime::block_on(async {
            sqlx::query("INSERT INTO kb_collections (id, name) VALUES ('c', 'C')")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO kb_documents (id, collection_id, filename, status, ingest_generation) VALUES ('d', 'c', 'file.txt', 'processing', 2)").execute(&pool).await.unwrap();
        });
        let result = write_chunks(
            &pool,
            "d",
            "c",
            &flat(&[(None, "stale text")]),
            &[vec![1.0, 0.0]],
            &crate::rag::embed::NOMIC_V1,
            "text",
            1,
            WriteMode::Ingest {
                generation: Some(1),
            },
        );
        assert!(result.is_err());
        assert!(!set_status(&pool, "d", "failed", Some("old worker"), 1).unwrap());
        let status: String = tauri::async_runtime::block_on(
            sqlx::query_scalar("SELECT status FROM kb_documents WHERE id = 'd'").fetch_one(&pool),
        )
        .unwrap();
        assert_eq!(
            status, "processing",
            "obsolete worker must not fail its replacement"
        );
        let count: i64 = tauri::async_runtime::block_on(
            sqlx::query_scalar("SELECT count(*) FROM kb_chunks").fetch_one(&pool),
        )
        .unwrap();
        assert_eq!(count, 0);
        write_chunks(
            &pool,
            "d",
            "c",
            &flat(&[(None, "current text")]),
            &[vec![1.0, 0.0]],
            &crate::rag::embed::NOMIC_V1,
            "text",
            1,
            WriteMode::Ingest {
                generation: Some(2),
            },
        )
        .unwrap();
    }

    #[test]
    fn re_ingest_replaces_prior_chunks() {
        let pool = tauri::async_runtime::block_on(test_pool());
        tauri::async_runtime::block_on(async {
            sqlx::query("INSERT INTO kb_collections (id, name) VALUES ('c1', 'C')")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO kb_documents (id, collection_id, filename, ext, status) \
                 VALUES ('d1', 'c1', 'a.txt', 'txt', 'processing')",
            )
            .execute(&pool)
            .await
            .unwrap();
        });
        let emb = vec![vec![1.0_f32, 0.0]];
        write_chunks(
            &pool,
            "d1",
            "c1",
            &flat(&[(None, "first")]),
            &emb,
            &crate::rag::embed::NOMIC_V1,
            "text",
            1,
            WriteMode::Ingest { generation: None },
        )
        .unwrap();
        write_chunks(
            &pool,
            "d1",
            "c1",
            &flat(&[(None, "second")]),
            &emb,
            &crate::rag::embed::NOMIC_V1,
            "text",
            1,
            WriteMode::Ingest { generation: None },
        )
        .unwrap();
        tauri::async_runtime::block_on(async {
            let contents: Vec<String> =
                sqlx::query_scalar("SELECT content FROM kb_chunks WHERE document_id='d1'")
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            assert_eq!(contents, vec!["second".to_string()], "old chunks replaced");
            let fts: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM kb_chunks_fts WHERE kb_chunks_fts MATCH 'first'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(fts, 0, "old FTS rows pruned on re-ingest");
        });
    }
}
