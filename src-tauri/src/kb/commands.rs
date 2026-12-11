//! Knowledge Base commands: collection CRUD and embedder status. Document
//! ingestion, retrieval, and grounded chat live in sibling modules and are added
//! to the invoke handler as they land.

use std::path::PathBuf;

use sqlx::SqlitePool;
use tauri::{
    ipc::{InvokeBody, Request},
    AppHandle, Manager, State,
};

use super::Collection;
use crate::filestage::{header, safe_file_name, stage, FileSource};
use crate::rag::embed::OllamaEmbedder;

/// Selects a [`Collection`] with its derived document counts. The counts are
/// subqueries rather than a GROUP BY join so a collection with zero documents
/// still returns a row.
const COLLECTION_SELECT: &str = "SELECT c.id, c.name, c.description, c.created_at, c.updated_at, c.chat_model, \
     (SELECT COUNT(*) FROM kb_documents d WHERE d.collection_id = c.id) AS document_count, \
     (SELECT COUNT(*) FROM kb_documents d WHERE d.collection_id = c.id AND d.status = 'ready') AS ready_count \
     FROM kb_collections c";

/// Root directory holding every collection's copied raw files:
/// `<app_data>/knowledge/<collection_id>/<uuid>-<name>`.
pub(crate) fn kb_root(app: &AppHandle) -> crate::error::AryaResult<PathBuf> {
    Ok(app
        .path()
        .app_data_dir()
        .map_err(crate::error::AryaError::from_display)?
        .join("knowledge"))
}

/// Re-reads one collection (with counts) after a mutation so the UI always
/// receives the authoritative row.
async fn fetch_collection(pool: &SqlitePool, id: &str) -> crate::error::AryaResult<Collection> {
    sqlx::query_as::<_, Collection>(&format!("{COLLECTION_SELECT} WHERE c.id = ?1"))
        .bind(id)
        .fetch_one(pool)
        .await
        .map_err(crate::error::AryaError::from_display)
}

#[specta::specta]
#[tauri::command]
pub async fn kb_list_collections(
    pool: State<'_, SqlitePool>,
) -> crate::error::AryaResult<Vec<Collection>> {
    sqlx::query_as::<_, Collection>(&format!("{COLLECTION_SELECT} ORDER BY c.updated_at DESC"))
        .fetch_all(&*pool)
        .await
        .map_err(crate::error::AryaError::from_display)
}

#[specta::specta]
#[tauri::command]
pub async fn kb_create_collection(
    pool: State<'_, SqlitePool>,
    name: String,
    description: Option<String>,
) -> crate::error::AryaResult<Collection> {
    let name = name.trim();
    if name.is_empty() {
        return Err("a collection name is required".into());
    }
    let id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO kb_collections (id, name, description, embed_scheme) VALUES (?1, ?2, ?3, ?4)",
    )
    .bind(&id)
    .bind(name)
    .bind(description.unwrap_or_default().trim())
    // New collections start on the current default rather than being
    // moved to it later.
    .bind(super::embedding::KB_DEFAULT_SCHEME.id)
    .execute(&*pool)
    .await
    .map_err(crate::error::AryaError::from_display)?;
    fetch_collection(&pool, &id).await
}

#[specta::specta]
#[tauri::command]
pub async fn kb_rename_collection(
    pool: State<'_, SqlitePool>,
    id: String,
    name: String,
    description: Option<String>,
) -> crate::error::AryaResult<Collection> {
    let name = name.trim();
    if name.is_empty() {
        return Err("a collection name is required".into());
    }
    // COALESCE leaves the description untouched when the caller omits it.
    sqlx::query(
        "UPDATE kb_collections \
         SET name = ?2, description = COALESCE(?3, description), \
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') \
         WHERE id = ?1",
    )
    .bind(&id)
    .bind(name)
    .bind(description.map(|d| d.trim().to_string()))
    .execute(&*pool)
    .await
    .map_err(crate::error::AryaError::from_display)?;
    fetch_collection(&pool, &id).await
}

/// Deletes a collection's index rows and returns the stored file paths to clean
/// up. Split out from the command so it is testable without an `AppHandle`. The
/// FTS mirror has no foreign key, so its rows are pruned explicitly before the
/// collection row's cascade removes `kb_documents` + `kb_chunks`.
async fn delete_collection_inner(
    pool: &SqlitePool,
    id: &str,
) -> crate::error::AryaResult<Vec<String>> {
    let mut tx = pool
        .begin()
        .await
        .map_err(crate::error::AryaError::from_display)?;
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM kb_collections WHERE id = ?1)")
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .map_err(crate::error::AryaError::from_display)?;
    if !exists {
        return Err("collection not found".into());
    }
    let paths: Vec<String> = sqlx::query_scalar(
        "SELECT stored_path FROM kb_documents WHERE collection_id = ?1 AND stored_path <> ''",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await
    .map_err(crate::error::AryaError::from_display)?;
    sqlx::query("DELETE FROM kb_chunks_fts WHERE collection_id = ?1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(crate::error::AryaError::from_display)?;
    sqlx::query("DELETE FROM kb_collections WHERE id = ?1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(crate::error::AryaError::from_display)?;
    tx.commit()
        .await
        .map_err(crate::error::AryaError::from_display)?;
    Ok(paths)
}

#[specta::specta]
#[tauri::command]
pub async fn kb_delete_collection(
    app: AppHandle,
    pool: State<'_, SqlitePool>,
    id: String,
) -> crate::error::AryaResult<()> {
    delete_collection_at(&pool, &kb_root(&app)?, &id).await
}

async fn delete_collection_at(
    pool: &SqlitePool,
    root: &std::path::Path,
    id: &str,
) -> crate::error::AryaResult<()> {
    let dir = crate::filestage::entity_dir(root, id)?;
    delete_collection_inner(pool, id).await?;
    // Only the validated entity directory is removed. Never trust stored paths
    // to nominate arbitrary files outside it.
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(crate::error::AryaError::from_display(e)),
    }
    Ok(())
}

#[derive(Debug, serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct KbStatus {
    /// Whether the local Ollama embedding model is reachable. Ingestion and
    /// search need it; the UI greys out actions and explains when it's false.
    pub embedder_available: bool,
    /// Set when the chosen chat model with Knowledge's search models likely
    /// will not fit in the memory macOS lets the GPU use (blueprint D10).
    pub memory_notice: Option<String>,
}

/// Share of physical memory macOS lets the GPU wire on Apple silicon by
/// default; models beyond it spill to the CPU or fail to load.
const GPU_MEMORY_SHARE: f64 = 0.75;
/// The reranker's f16 weights and working memory, in bytes.
const RERANKER_BYTES: u64 = 1_300_000_000;
/// Context (KV cache) and runtime overhead on top of a chat model's file
/// size at Knowledge's 16k-token window: gemma4:26b-a4b's 16 GB file runs at
/// 18 GB in Ollama.
const CHAT_OVERHEAD: f64 = 0.15;

/// The notice to show when `chat_bytes` of chat model plus `search_bytes` of
/// embedding model and reranker exceed what the GPU may use of `physical`
/// bytes of memory; `None` when it fits.
fn memory_notice(model: &str, chat_bytes: u64, search_bytes: u64, physical: u64) -> Option<String> {
    let gb = |b: f64| b / 1e9;
    let needed = chat_bytes as f64 * (1.0 + CHAT_OVERHEAD) + search_bytes as f64;
    let usable = physical as f64 * GPU_MEMORY_SHARE;
    (needed > usable).then(|| {
        format!(
            "{model} with Knowledge's search models needs about {:.0} GB, more than the {:.0} GB \
             this Mac's GPU can use; answers may be very slow or fail. Choose a smaller model \
             if they do.",
            gb(needed),
            gb(usable)
        )
    })
}

/// Physical memory in bytes (`hw.memsize`); `None` if it cannot be read.
fn physical_memory() -> Option<u64> {
    let mut bytes: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: hw.memsize is a u64; the buffer and its length match it, and the
    // name is a NUL-terminated C string.
    let status = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&mut bytes as *mut u64).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0 && len == std::mem::size_of::<u64>()).then_some(bytes)
}

/// Whether Knowledge can run: Ollama reachable, and (given the chat `model`,
/// unprefixed) whether that model likely fits in memory with search.
#[specta::specta]
#[tauri::command]
pub async fn kb_status(model: Option<String>) -> crate::error::AryaResult<KbStatus> {
    let url = crate::provider::ollama_url();
    let status = tauri::async_runtime::spawn_blocking(move || {
        let embedder_available = OllamaEmbedder::new(url.clone()).is_available();
        let memory_notice = model.filter(|_| embedder_available).and_then(|model| {
            let sizes = crate::http::ollama_model_sizes(&crate::http::blocking_client(), &url);
            // Ollama lists "name:latest" for a model asked for as "name".
            let size = |name: &str| {
                sizes
                    .get(name)
                    .or_else(|| sizes.get(&format!("{name}:latest")))
                    .copied()
            };
            let chat = size(&model)?;
            let embedding = size(super::embedding::KB_DEFAULT_SCHEME.model).unwrap_or(0);
            memory_notice(&model, chat, embedding + RERANKER_BYTES, physical_memory()?)
        });
        KbStatus {
            embedder_available,
            memory_notice,
        }
    })
    .await
    .unwrap_or(KbStatus {
        embedder_available: false,
        memory_notice: None,
    });
    Ok(status)
}

/// A document in a collection as shown in the detail pane.
#[derive(Debug, Clone, serde::Serialize, sqlx::FromRow, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct KbDocument {
    pub id: String,
    pub collection_id: String,
    pub filename: String,
    pub ext: String,
    pub byte_size: i64,
    pub status: String,
    pub extractor: String,
    pub page_count: i64,
    pub chunk_count: i64,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// Background summaries of a ready document: pending | running | ready |
    /// failed | cancelled.
    pub summary_status: String,
    /// Summaries written so far, of `summary_total` planned (0 until planned).
    pub summary_done: i64,
    pub summary_total: i64,
    pub summary_error: Option<String>,
}

const DOCUMENT_SELECT: &str = "SELECT id, collection_id, filename, ext, byte_size, status, \
     extractor, page_count, chunk_count, error, created_at, updated_at, summary_status, \
     summary_done, summary_total, summary_error FROM kb_documents";

#[specta::specta]
#[tauri::command]
pub async fn kb_list_documents(
    pool: State<'_, SqlitePool>,
    collection_id: String,
) -> crate::error::AryaResult<Vec<KbDocument>> {
    sqlx::query_as::<_, KbDocument>(&format!(
        "{DOCUMENT_SELECT} WHERE collection_id = ?1 ORDER BY created_at DESC"
    ))
    .bind(&collection_id)
    .fetch_all(&*pool)
    .await
    .map_err(crate::error::AryaError::from_display)
}

/// Stage each incoming file into the collection's workspace directory, register
/// it as `pending`, and kick off background ingestion. Returns the new rows
/// immediately so the UI shows them while they process.
///
/// Shared by the file picker (which supplies paths to copy) and window drops
/// (which supply bytes, since the webview never exposes a dropped file's path).
async fn add_documents(
    app: AppHandle,
    pool: SqlitePool,
    collection_id: String,
    sources: Vec<(String, FileSource)>,
) -> crate::error::AryaResult<Vec<KbDocument>> {
    if sources.len() > 100 {
        return Err("add at most 100 documents per request".into());
    }
    let exists: Option<String> = sqlx::query_scalar("SELECT id FROM kb_collections WHERE id = ?1")
        .bind(&collection_id)
        .fetch_optional(&pool)
        .await
        .map_err(crate::error::AryaError::from_display)?;
    if exists.is_none() {
        return Err("collection not found".into());
    }
    let dir = crate::filestage::entity_dir(&kb_root(&app)?, &collection_id)?;

    let mut created = Vec::new();
    for (name, source) in sources {
        let ext = PathBuf::from(&name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase();
        let id = uuid::Uuid::new_v4().to_string();
        let (stored_path, byte_size) = stage(dir.clone(), &id, &name, source).await?;

        let inserted = sqlx::query(
            "INSERT INTO kb_documents (id, collection_id, filename, ext, byte_size, status, stored_path) \
             VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6)",
        )
        .bind(&id)
        .bind(&collection_id)
        .bind(&name)
        .bind(&ext)
        .bind(byte_size)
        .bind(&stored_path)
        .execute(&pool)
        .await
        .map_err(crate::error::AryaError::from_display);
        if let Err(error) = inserted {
            let _ = std::fs::remove_file(&stored_path);
            return Err(error);
        }

        let doc = sqlx::query_as::<_, KbDocument>(&format!("{DOCUMENT_SELECT} WHERE id = ?1"))
            .bind(&id)
            .fetch_one(&pool)
            .await
            .map_err(crate::error::AryaError::from_display)?;
        created.push(doc);
        let app = app.clone();
        let pool = pool.clone();
        tauri::async_runtime::spawn(async move {
            super::ingest::run_queued(app, pool, id).await;
        });
    }

    Ok(created)
}

/// Copy each file picked in the OS dialog into the collection and ingest it.
#[specta::specta]
#[tauri::command]
pub async fn kb_add_documents(
    app: AppHandle,
    pool: State<'_, SqlitePool>,
    collection_id: String,
    paths: Vec<String>,
) -> crate::error::AryaResult<Vec<KbDocument>> {
    let sources = paths
        .into_iter()
        .map(|path| (safe_file_name(&path), FileSource::Path(PathBuf::from(path))))
        .collect();
    add_documents(app, pool.inner().clone(), collection_id, sources).await
}

/// Register a file dropped onto the window, then ingest it.
///
/// The window keeps the OS drag handler off so in-page dragging still works,
/// which leaves the frontend holding the file's *contents* rather than a path:
/// the bytes arrive as the raw IPC body, with the collection and filename in
/// headers. Takes one file per call so a partly-unreadable batch still reports
/// per-file errors.
#[specta::specta]
#[tauri::command]
pub async fn kb_add_dropped_document(
    app: AppHandle,
    pool: State<'_, SqlitePool>,
    request: Request<'_>,
) -> crate::error::AryaResult<KbDocument> {
    let collection_id = header(&request, "x-collection-id")?;
    let name = safe_file_name(&header(&request, "x-filename")?);
    let InvokeBody::Raw(bytes) = request.body() else {
        return Err("dropped file arrived without its contents".into());
    };
    crate::filestage::validate_size(bytes.len() as u64)?;
    if bytes.is_empty() {
        return Err("dropped file is empty".into());
    }
    add_documents(
        app,
        pool.inner().clone(),
        collection_id,
        vec![(name, FileSource::Bytes(bytes.clone()))],
    )
    .await?
    .pop()
    .ok_or_else(|| crate::error::AryaError::message("document was not created"))
}

#[specta::specta]
#[tauri::command]
pub async fn kb_delete_document(
    pool: State<'_, SqlitePool>,
    id: String,
) -> crate::error::AryaResult<()> {
    delete_document_inner(&pool, &id).await
}

async fn delete_document_inner(pool: &SqlitePool, id: &str) -> crate::error::AryaResult<()> {
    let mut tx = pool.begin().await?;
    let path: Option<String> =
        sqlx::query_scalar("SELECT stored_path FROM kb_documents WHERE id = ?1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(crate::error::AryaError::from_display)?;
    // kb_chunks cascade on the document row; the FTS mirror has no FK.
    sqlx::query("DELETE FROM kb_chunks_fts WHERE document_id = ?1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(crate::error::AryaError::from_display)?;
    sqlx::query("DELETE FROM kb_documents WHERE id = ?1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(crate::error::AryaError::from_display)?;
    tx.commit().await?;
    if let Some(p) = path {
        if !p.is_empty() {
            let _ = std::fs::remove_file(&p);
        }
    }
    Ok(())
}

/// Hybrid search over one collection (vector + keyword, RRF-fused). Returns the
/// top cited chunks; powers the grounded chat.
#[specta::specta]
#[tauri::command]
pub async fn kb_search(
    app: AppHandle,
    pool: State<'_, SqlitePool>,
    collection_id: String,
    query: String,
    limit: Option<i64>,
) -> crate::error::AryaResult<Vec<super::retrieve::KbHit>> {
    let limit = limit.unwrap_or(8).clamp(1, 50) as usize;
    let pool = pool.inner().clone();
    let reranker = super::rerank::shared(app.path().app_data_dir());
    super::retrieve::search(
        &pool,
        &collection_id,
        &query,
        limit,
        super::retrieve::Scope::Text,
        reranker,
    )
    .await
}

/// Cancel the work in progress on a document: a pending/running ingestion
/// (the original staged file is retained for retry), or else the background
/// summaries of a searchable document (it stays searchable; summaries already
/// written remain; a re-index starts them again).
#[specta::specta]
#[tauri::command]
pub async fn kb_cancel_document(
    pool: State<'_, SqlitePool>,
    id: String,
) -> crate::error::AryaResult<()> {
    cancel_document(&pool, &id).await
}

async fn cancel_document(pool: &SqlitePool, id: &str) -> crate::error::AryaResult<()> {
    let ingest = sqlx::query("UPDATE kb_documents SET status = 'cancelled', error = 'Cancelled; original file retained', ingest_generation = ingest_generation + 1 WHERE id = ?1 AND status IN ('pending', 'processing')")
        .bind(id).execute(pool).await?;
    if ingest.rows_affected() == 0 {
        sqlx::query(
            "UPDATE kb_documents SET summary_status = 'cancelled' \
             WHERE id = ?1 AND status = 'ready' AND summary_status IN ('pending', 'running', 'failed')",
        )
        .bind(id)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Re-run extraction + embedding for one document (e.g. after starting Ollama).
#[specta::specta]
#[tauri::command]
pub async fn kb_reindex_document(
    app: AppHandle,
    pool: State<'_, SqlitePool>,
    id: String,
) -> crate::error::AryaResult<()> {
    sqlx::query("UPDATE kb_documents SET status = 'pending', error = NULL, ingest_generation = ingest_generation + 1 WHERE id = ?1")
        .bind(&id)
        .execute(&*pool)
        .await
        .map_err(crate::error::AryaError::from_display)?;
    let pool = pool.inner().clone();
    tauri::async_runtime::spawn(async move {
        super::ingest::run_queued(app, pool, id).await;
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_pool;
    use crate::vecmath::f32_to_blob;

    async fn insert_collection(pool: &SqlitePool, name: &str) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO kb_collections (id, name, description) VALUES (?1, ?2, '')")
            .bind(&id)
            .bind(name)
            .execute(pool)
            .await
            .unwrap();
        id
    }

    #[test]
    fn the_memory_notice_appears_only_when_the_models_will_not_fit() {
        let gb = 1_000_000_000_u64;
        // gemma4:26b-a4b on this 36 GB Mac: ~18.4 + 1.9 GB of 27 GB usable.
        assert_eq!(
            memory_notice("gemma4:26b-a4b", 16 * gb, 2 * gb, 36 * gb),
            None
        );
        let notice = memory_notice("big:70b", 40 * gb, 2 * gb, 36 * gb).unwrap();
        assert!(notice.starts_with("big:70b with Knowledge's search models needs about 48 GB"));
        assert!(notice.contains("27 GB"), "{notice}");
        assert!(physical_memory().is_some_and(|b| b > gb));
    }

    #[tokio::test]
    async fn cancelling_stops_ingestion_first_and_otherwise_the_summaries() {
        let pool = test_pool().await;
        let coll = insert_collection(&pool, "C").await;
        for (id, status) in [("ingesting", "processing"), ("searchable", "ready")] {
            sqlx::query(
                "INSERT INTO kb_documents (id, collection_id, filename, status, summary_status) \
                 VALUES (?1, ?2, 'b.pdf', ?3, 'running')",
            )
            .bind(id)
            .bind(&coll)
            .bind(status)
            .execute(&pool)
            .await
            .unwrap();
        }
        for id in ["ingesting", "searchable"] {
            cancel_document(&pool, id).await.unwrap();
        }
        let rows: Vec<(String, String, String)> =
            sqlx::query_as("SELECT id, status, summary_status FROM kb_documents ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            rows,
            [
                ("ingesting".into(), "cancelled".into(), "running".into()),
                ("searchable".into(), "ready".into(), "cancelled".into()),
            ]
        );
    }

    #[tokio::test]
    async fn review_document_delete_rolls_back_fts_when_row_delete_fails() {
        let pool = test_pool().await;
        sqlx::query("INSERT INTO kb_collections(id,name) VALUES('c','C')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO kb_documents(id,collection_id,filename,ext) VALUES('d','c','doc.txt','txt')").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO kb_chunks_fts(chunk_id,document_id,collection_id,content) VALUES('chunk','d','c','retained until delete succeeds')").execute(&pool).await.unwrap();
        sqlx::query("CREATE TRIGGER prevent_document_delete BEFORE DELETE ON kb_documents BEGIN SELECT RAISE(FAIL,'test failure'); END").execute(&pool).await.unwrap();
        assert!(delete_document_inner(&pool, "d").await.is_err());
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM kb_chunks_fts WHERE document_id='d'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            count, 1,
            "failed delete must not partially remove the searchable index"
        );
    }

    #[tokio::test]
    async fn deletion_rejects_invalid_unknown_and_symlinked_entities_without_touching_files() {
        let pool = test_pool().await;
        let root = std::env::temp_dir().join(format!("arya-kb-delete-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let sentinel = root.join("keep.txt");
        std::fs::write(&sentinel, "keep").unwrap();
        for id in [
            "",
            "..",
            "../outside",
            "/tmp",
            "%2e%2e",
            &uuid::Uuid::new_v4().to_string(),
        ] {
            assert!(delete_collection_at(&pool, &root, id).await.is_err());
            assert_eq!(std::fs::read(&sentinel).unwrap(), b"keep");
        }
        let id = insert_collection(&pool, "C").await;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&root, root.join(&id)).unwrap();
            assert!(delete_collection_at(&pool, &root, &id).await.is_err());
            assert!(fetch_collection(&pool, &id).await.is_ok());
            std::fs::remove_file(root.join(&id)).unwrap();
        }
        std::fs::create_dir(root.join(&id)).unwrap();
        std::fs::write(root.join(&id).join("owned.txt"), "owned").unwrap();
        delete_collection_at(&pool, &root, &id).await.unwrap();
        assert!(!root.join(&id).exists());
        assert!(sentinel.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn fetch_collection_reports_counts() {
        let pool = test_pool().await;
        let cid = insert_collection(&pool, "Research").await;
        // One ready doc, one still processing → document_count 2, ready_count 1.
        for status in ["ready", "processing"] {
            sqlx::query(
                "INSERT INTO kb_documents (id, collection_id, filename, status) \
                 VALUES (?1, ?2, ?3, ?4)",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(&cid)
            .bind(format!("{status}.pdf"))
            .bind(status)
            .execute(&pool)
            .await
            .unwrap();
        }
        let c = fetch_collection(&pool, &cid).await.unwrap();
        assert_eq!(c.name, "Research");
        assert_eq!(c.document_count, 2);
        assert_eq!(c.ready_count, 1);
    }

    #[tokio::test]
    async fn delete_collection_cascades_documents_chunks_and_fts() {
        let pool = test_pool().await;
        let cid = insert_collection(&pool, "Temp").await;
        let did = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO kb_documents (id, collection_id, filename, status) \
             VALUES (?1, ?2, 'a.txt', 'ready')",
        )
        .bind(&did)
        .bind(&cid)
        .execute(&pool)
        .await
        .unwrap();
        let chunk_id = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO kb_chunks (id, collection_id, document_id, ordinal, content, embedding, model) \
             VALUES (?1, ?2, ?3, 0, 'hello world', ?4, 'nomic-embed-text')",
        )
        .bind(&chunk_id)
        .bind(&cid)
        .bind(&did)
        .bind(f32_to_blob(&[0.1, 0.2, 0.3]))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO kb_chunks_fts (chunk_id, document_id, collection_id, content) \
             VALUES (?1, ?2, ?3, 'hello world')",
        )
        .bind(&chunk_id)
        .bind(&did)
        .bind(&cid)
        .execute(&pool)
        .await
        .unwrap();

        delete_collection_inner(&pool, &cid).await.unwrap();

        let docs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM kb_documents")
            .fetch_one(&pool)
            .await
            .unwrap();
        let chunks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM kb_chunks")
            .fetch_one(&pool)
            .await
            .unwrap();
        let fts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM kb_chunks_fts")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            (docs, chunks, fts),
            (0, 0, 0),
            "cascade + FTS prune clears all"
        );
    }
}
