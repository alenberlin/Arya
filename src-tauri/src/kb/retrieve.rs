//! Per-collection hybrid retrieval: dense (vector cosine) + sparse (SQLite FTS5
//! BM25), fused with Reciprocal-Rank Fusion.
//!
//! The two legs catch different things — vectors find paraphrases and related
//! ideas, the keyword leg nails exact terms, names, and codes a dense model can
//! blur. RRF merges their rankings without needing the scores to be on the same
//! scale. Retrieval is scoped to one collection, and every hit carries its
//! document, page, and quote so the grounded chat can cite it.

use std::collections::HashMap;

use serde::Serialize;
use sqlx::SqlitePool;

use super::embedding::Scheme;
use super::rerank::{Rerank, RERANK_DEPTH};
use crate::rag::embed::{Embedder, OllamaEmbedder};
use crate::vecmath::{blob_to_f32, cosine};

/// Reciprocal-Rank Fusion constant. 60 is the value from the original RRF paper
/// and what most hybrid-search implementations use; it damps the influence of
/// rank position so a strong hit in one leg isn't swamped by the other.
const RRF_K: f32 = 60.0;
/// Weight of the keyword (FTS/BM25) leg relative to the vector leg. Kept below
/// 1.0 so keyword matches *support* semantic relevance rather than dominate it:
/// table-of-contents / index pages repeat a query's terms and otherwise score
/// so high on BM25 that RRF buries the actual content page a query is about
/// (the top-vector guarantee below also covers that). Not lower: a sentence
/// inside a longer child (a note under a recipe) embeds diluted, and then its
/// exact-term match is what finds it. 0.3 → 0.5 on the Health eval moved such
/// cases from rank 17/9/6 to 8/6/4, with no case worse.
const FTS_WEIGHT: f32 = 0.5;
/// Always keep the top few pure-vector (semantic) hits, whatever fusion does, so
/// the single most relevant passage can never be crowded out by keyword-dense
/// noise. Belt-and-suspenders alongside the down-weighted keyword leg.
const GUARANTEE_VECTOR: usize = 3;

/// A retrieved chunk with its fused relevance and everything needed to cite it.
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct KbHit {
    pub chunk_id: String,
    pub document_id: String,
    pub filename: String,
    pub page: Option<i64>,
    pub content: String,
    /// Fused (RRF) relevance. After reranking, hits are ordered by the
    /// cross-encoder instead, so this is no longer descending.
    pub score: f32,
    /// The passage this chunk is a search key for; `None` for legacy chunks.
    pub passage_id: Option<String>,
    /// "MAIN COURSE › LAUKI CURRY"; empty when the document has no structure.
    pub heading_path: String,
    /// Last page the text spans, when it continues past `page`.
    pub page_end: Option<i64>,
    /// Cross-encoder relevance (a logit: above 0 leans relevant) when the
    /// reranker scored this hit; `None` when it was not ready or the hit lay
    /// beyond the reranked depth.
    pub rerank_score: Option<f32>,
}

/// Which of a collection's chunks a search considers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    /// The documents' own text: what the books say, and nothing else.
    Text,
    /// The text plus Arya's summaries of it (Apply answers, which need the
    /// shape of whole chapters and books).
    WithSummaries,
}

/// A chunk loaded into memory for scoring.
#[derive(Clone)]
struct ChunkRow {
    chunk_id: String,
    document_id: String,
    filename: String,
    page: Option<i64>,
    content: String,
    embedding: Vec<f32>,
    passage_id: Option<String>,
    heading_path: String,
    /// A search key for one of Arya's summaries rather than document text.
    summary: bool,
}

/// Search one collection for the `limit` most relevant chunks, reordered by
/// `reranker` when it is ready. Awaited directly from Tauri commands — keeping
/// it async lets the two SQL legs chain without nested `block_on`, which would
/// otherwise spin up an extra runtime per call and could deadlock against the
/// worker pool.
pub(crate) async fn search(
    pool: &SqlitePool,
    collection_id: &str,
    query: &str,
    limit: usize,
    scope: Scope,
    reranker: std::sync::Arc<dyn Rerank>,
) -> crate::error::AryaResult<Vec<KbHit>> {
    search_at(
        pool,
        collection_id,
        query,
        limit,
        scope,
        crate::provider::ollama_url(),
        std::time::Duration::from_secs(120),
        reranker,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn search_at(
    pool: &SqlitePool,
    collection_id: &str,
    query: &str,
    limit: usize,
    scope: Scope,
    endpoint: String,
    timeout: std::time::Duration,
    reranker: std::sync::Arc<dyn Rerank>,
) -> crate::error::AryaResult<Vec<KbHit>> {
    search_with(
        pool,
        collection_id,
        query,
        limit,
        scope,
        move || Box::new(OllamaEmbedder::new(endpoint.clone()).with_timeout(timeout)),
        reranker,
    )
    .await
}

/// Search with embedders from `make_embedder`, each built, used and dropped
/// entirely outside Tokio (a blocking HTTP client must not be dropped inside
/// the runtime).
async fn search_with(
    pool: &SqlitePool,
    collection_id: &str,
    query: &str,
    limit: usize,
    scope: Scope,
    make_embedder: impl Fn() -> Box<dyn Embedder> + Send + Sync + Clone + 'static,
    reranker: std::sync::Arc<dyn Rerank>,
) -> crate::error::AryaResult<Vec<KbHit>> {
    let limit = limit.clamp(1, 50);
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    // A scheme switch can commit between embedding the question and loading
    // the chunks; the chunks are then all on the new scheme and none match,
    // so search once more with the scheme now current.
    for _ in 0..2 {
        let scheme = super::embedding::collection_scheme(pool, collection_id).await?;
        let owned_query = query.to_string();
        let make = make_embedder.clone();
        let query_vec = tauri::async_runtime::spawn_blocking(move || {
            super::embedding::embed(
                make().as_ref(),
                scheme,
                &[owned_query],
                super::embedding::Purpose::Query,
            )?
            .into_iter()
            .next()
            .ok_or_else(|| crate::error::AryaError::message("no embedding for query"))
        })
        .await
        .map_err(crate::error::AryaError::from_display)??;

        let rows = CHUNKS.get(pool, collection_id, scheme).await?;
        if rows.is_empty() {
            if super::embedding::collection_scheme(pool, collection_id)
                .await?
                .id
                != scheme.id
            {
                continue;
            }
            return Ok(Vec::new());
        }
        // Candidate pool per leg — generous enough that a hit strong in only one
        // leg still surfaces, bounded so fusion stays cheap.
        let pool_size = (limit * 5).max(20);
        let fts_ranked = fts_search(pool, collection_id, scheme, query, pool_size as i64).await?;
        // The reranker always sees a full candidate set, however few hits
        // the caller wants; without it the first `limit` are today's order.
        let candidates = rank(
            &rows,
            scope,
            &query_vec,
            &fts_ranked,
            pool_size,
            limit.max(RERANK_DEPTH),
        );
        let owned_query = query.to_string();
        let mut hits = tauri::async_runtime::spawn_blocking(move || {
            super::rerank::apply(candidates, &owned_query, reranker.as_ref())
        })
        .await
        .map_err(crate::error::AryaError::from_display)?;
        hits.truncate(limit);
        return Ok(hits);
    }
    Ok(Vec::new())
}

/// Rank `rows` by fusing a vector-cosine ordering with the FTS ordering
/// (`fts_ranked_ids`) via RRF. Pure so the fusion is unit-testable without a DB
/// or embedder.
fn rank(
    rows: &[ChunkRow],
    scope: Scope,
    query_vec: &[f32],
    fts_ranked_ids: &[String],
    pool_size: usize,
    limit: usize,
) -> Vec<KbHit> {
    // Dense leg: cosine against every chunk, best first.
    let mut vector_scored: Vec<usize> = (0..rows.len()).collect();
    let cosines: Vec<f32> = rows
        .iter()
        .map(|r| cosine(query_vec, &r.embedding))
        .collect();
    // Abstain on weak dense matches unless a literal FTS match supplies evidence.
    // This conservative floor is an explicit policy, not a claim of entailment.
    let keyword_hits: std::collections::HashSet<&str> =
        fts_ranked_ids.iter().map(String::as_str).collect();
    let in_scope = |i: usize| scope == Scope::WithSummaries || !rows[i].summary;
    vector_scored.retain(|&i| {
        in_scope(i) && (cosines[i] >= 0.35 || keyword_hits.contains(rows[i].chunk_id.as_str()))
    });
    vector_scored.sort_by(|&a, &b| {
        cosines[b]
            .partial_cmp(&cosines[a])
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    vector_scored.truncate(pool_size);

    let index_by_id: HashMap<&str, usize> = rows
        .iter()
        .enumerate()
        .filter(|&(i, _)| in_scope(i))
        .map(|(i, r)| (r.chunk_id.as_str(), i))
        .collect();

    let mut fused: HashMap<usize, f32> = HashMap::new();
    for (position, &idx) in vector_scored.iter().enumerate() {
        *fused.entry(idx).or_insert(0.0) += 1.0 / (RRF_K + position as f32 + 1.0);
    }
    for (position, id) in fts_ranked_ids.iter().enumerate() {
        if let Some(&idx) = index_by_id.get(id.as_str()) {
            *fused.entry(idx).or_insert(0.0) += FTS_WEIGHT / (RRF_K + position as f32 + 1.0);
        }
    }

    // Order candidates by fused score.
    let mut ranked_idx: Vec<usize> = fused.keys().copied().collect();
    ranked_idx.sort_by(|&a, &b| {
        fused[&b]
            .partial_cmp(&fused[&a])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.cmp(&b))
    });

    // Build the final set: the guaranteed top-vector hits first (semantic
    // relevance never dropped), then the rest in fused order, up to `limit`.
    let mut selected: Vec<usize> = Vec::with_capacity(limit);
    for &idx in vector_scored.iter().take(GUARANTEE_VECTOR) {
        if !selected.contains(&idx) {
            selected.push(idx);
        }
    }
    for &idx in &ranked_idx {
        if selected.len() >= limit {
            break;
        }
        if !selected.contains(&idx) {
            selected.push(idx);
        }
    }
    selected.truncate(limit);

    selected
        .into_iter()
        .map(|idx| {
            let r = &rows[idx];
            KbHit {
                chunk_id: r.chunk_id.clone(),
                document_id: r.document_id.clone(),
                filename: r.filename.clone(),
                page: r.page,
                content: r.content.clone(),
                score: *fused.get(&idx).unwrap_or(&0.0),
                passage_id: r.passage_id.clone(),
                heading_path: r.heading_path.clone(),
                page_end: None,
                rerank_score: None,
            }
        })
        .collect()
}

/// Replaces each chunk hit by the passage it belongs to (what the model
/// reads), keeping rank order and listing each passage once. Legacy chunks
/// without a passage pass through unchanged.
pub(crate) async fn expand_to_passages(
    pool: &SqlitePool,
    hits: Vec<KbHit>,
) -> crate::error::AryaResult<Vec<KbHit>> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(hits.len());
    for mut hit in hits {
        let Some(passage_id) = hit.passage_id.clone() else {
            out.push(hit);
            continue;
        };
        if !seen.insert(passage_id.clone()) {
            continue;
        }
        let passage: Option<(String, String, Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT content, heading_path, page_start, page_end FROM kb_passages WHERE id = ?1",
        )
        .bind(&passage_id)
        .fetch_optional(pool)
        .await
        .map_err(crate::error::AryaError::from_display)?;
        // A passage replaced by a concurrent re-index since search ran: the
        // chunk text itself is still a faithful (smaller) source.
        if let Some((content, heading_path, page_start, page_end)) = passage {
            hit.content = content;
            hit.heading_path = heading_path;
            hit.page = page_start;
            hit.page_end = page_end;
        }
        out.push(hit);
    }
    Ok(out)
}

/// One collection's searchable chunks as last loaded, and the database state
/// they reflect.
struct CachedChunks {
    instance: String,
    collection_id: String,
    scheme: &'static str,
    version: i64,
    rows: std::sync::Arc<Vec<ChunkRow>>,
}

/// Keeps the most recently searched collection's chunks in memory: re-reading
/// every chunk and vector per question cost ~200 ms at 50k chunks. Entries
/// are reused only while the collection's `chunks_version` (bumped by triggers
/// on every change search can see) and the database identity are unchanged.
/// One entry: collections are searched one at a time, and at 50k chunks an
/// entry holds ~180 MB.
struct ChunkCache(std::sync::Mutex<Option<CachedChunks>>);

impl ChunkCache {
    const fn new() -> Self {
        Self(std::sync::Mutex::new(None))
    }

    /// The collection's searchable chunks under `scheme`, from memory when
    /// nothing changed since they were loaded.
    async fn get(
        &self,
        pool: &SqlitePool,
        collection_id: &str,
        scheme: &Scheme,
    ) -> crate::error::AryaResult<std::sync::Arc<Vec<ChunkRow>>> {
        // Read the version before loading: rows loaded afterwards are at least
        // that new, so a write in between only causes one extra reload later.
        let Some((version, instance)) = sqlx::query_as::<_, (i64, String)>(
            "SELECT c.chunks_version, (SELECT instance FROM kb_meta LIMIT 1) \
             FROM kb_collections c WHERE c.id = ?1",
        )
        .bind(collection_id)
        .fetch_optional(pool)
        .await
        .map_err(crate::error::AryaError::from_display)?
        else {
            return Ok(std::sync::Arc::new(Vec::new()));
        };
        {
            let entry = self.0.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(c) = entry.as_ref() {
                if c.version == version
                    && c.scheme == scheme.id
                    && c.collection_id == collection_id
                    && c.instance == instance
                {
                    return Ok(std::sync::Arc::clone(&c.rows));
                }
            }
        }
        let rows = std::sync::Arc::new(load_chunks(pool, collection_id, scheme).await?);
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(CachedChunks {
            instance,
            collection_id: collection_id.to_string(),
            scheme: scheme.id,
            version,
            rows: std::sync::Arc::clone(&rows),
        });
        Ok(rows)
    }
}

/// The app's chunk cache.
static CHUNKS: ChunkCache = ChunkCache::new();

/// Word run length for comparing passages: long enough that shared phrasing
/// ("soak the almonds overnight") is not mistaken for duplication.
const SHINGLE_WORDS: usize = 5;
/// Share of the smaller passage's word runs found in a better-ranked one
/// above which it is a duplicate: catches a recipe reprinted in another book
/// and an excerpt of a longer passage, while passages on one topic survive.
const DUPLICATE_OVERLAP: f64 = 0.8;

fn shingles(text: &str) -> std::collections::HashSet<Vec<String>> {
    let words: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    if words.len() < SHINGLE_WORDS {
        return std::iter::once(words).collect();
    }
    words
        .windows(SHINGLE_WORDS)
        .map(<[String]>::to_vec)
        .collect()
}

/// Drops hits whose text is mostly already present in a better-ranked hit,
/// keeping rank order. The Satvic books reprint recipes across volumes: 19 of
/// 48 golden questions had such near-copies among their top 20, each taking
/// a context slot the model could use for something new.
pub(crate) fn drop_near_duplicates(hits: Vec<KbHit>) -> Vec<KbHit> {
    let mut kept: Vec<(KbHit, std::collections::HashSet<Vec<String>>)> = Vec::new();
    for hit in hits {
        let own = shingles(&hit.content);
        let duplicate = kept.iter().any(|(_, other)| {
            let shared = own.intersection(other).count();
            let smaller = own.len().min(other.len()).max(1);
            shared as f64 / smaller as f64 >= DUPLICATE_OVERLAP
        });
        if !duplicate {
            kept.push((hit, own));
        }
    }
    kept.into_iter().map(|(hit, _)| hit).collect()
}

/// The collection's searchable chunks: of `ready` documents, embedded with
/// `scheme` — the one the question was embedded with.
async fn load_chunks(
    pool: &SqlitePool,
    collection_id: &str,
    scheme: &Scheme,
) -> crate::error::AryaResult<Vec<ChunkRow>> {
    #[allow(clippy::type_complexity)]
    let rows = sqlx::query_as::<
        _,
        (String, String, String, Option<i64>, String, Vec<u8>, Option<String>, String, bool),
    >(
        "SELECT c.id, c.document_id, d.filename, c.page, c.content, c.embedding, c.passage_id, c.heading_path, \
                c.kind = 'summary' \
         FROM kb_chunks c JOIN kb_documents d ON d.id = c.document_id \
         WHERE c.collection_id = ?1 AND d.status = 'ready' AND c.model = ?2",
    )
    .bind(collection_id)
    .bind(scheme.id)
    .fetch_all(pool)
    .await
    .map_err(crate::error::AryaError::from_display)?;
    let chunks: Vec<ChunkRow> = rows
        .into_iter()
        .map(
            |(
                chunk_id,
                document_id,
                filename,
                page,
                content,
                blob,
                passage_id,
                heading_path,
                summary,
            )| {
                ChunkRow {
                    chunk_id,
                    document_id,
                    filename,
                    page,
                    content,
                    embedding: blob_to_f32(&blob),
                    passage_id,
                    heading_path,
                    summary,
                }
            },
        )
        .collect();
    Ok(chunks)
}

/// Sparse leg: BM25-ranked chunk ids from the FTS mirror, scoped to the
/// collection. Returns ids best-match-first.
async fn fts_search(
    pool: &SqlitePool,
    collection_id: &str,
    scheme: &Scheme,
    query: &str,
    limit: i64,
) -> crate::error::AryaResult<Vec<String>> {
    let Some(match_query) = fts_match_query(query) else {
        return Ok(Vec::new());
    };
    sqlx::query_scalar::<_, String>(
        "SELECT kb_chunks_fts.chunk_id FROM kb_chunks_fts \
         JOIN kb_chunks c ON c.id = kb_chunks_fts.chunk_id \
         JOIN kb_documents d ON d.id = c.document_id \
         WHERE kb_chunks_fts MATCH ?1 AND kb_chunks_fts.collection_id = ?2 \
           AND d.status = 'ready' AND c.model = ?4 \
         ORDER BY bm25(kb_chunks_fts) LIMIT ?3",
    )
    .bind(match_query)
    .bind(collection_id)
    .bind(limit)
    .bind(scheme.id)
    .fetch_all(pool)
    .await
    .map_err(crate::error::AryaError::from_display)
}

/// Build a safe FTS5 MATCH expression from free text: each alphanumeric token is
/// wrapped as a quoted phrase and OR-joined. Quoting neutralises FTS5 operators
/// so a query like `a AND (b` can't become a syntax error or injection.
fn fts_match_query(raw: &str) -> Option<String> {
    let tokens: Vec<String> = raw
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.chars().count() >= 2)
        .map(|t| format!("\"{}\"", t.to_lowercase()))
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" OR "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rag::embed::NOMIC_V1;

    fn row(id: &str, embedding: Vec<f32>) -> ChunkRow {
        ChunkRow {
            chunk_id: id.into(),
            document_id: "d".into(),
            filename: "f.pdf".into(),
            page: None,
            content: format!("content {id}"),
            embedding,
            passage_id: None,
            heading_path: String::new(),
            summary: false,
        }
    }

    fn rank_text(
        rows: &[ChunkRow],
        query_vec: &[f32],
        fts: &[String],
        pool_size: usize,
        limit: usize,
    ) -> Vec<KbHit> {
        rank(rows, Scope::Text, query_vec, fts, pool_size, limit)
    }

    #[test]
    fn summaries_are_searched_only_when_the_scope_includes_them() {
        let mut summary = row("summary", vec![1.0, 0.0]);
        summary.summary = true;
        let rows = [summary, row("text", vec![0.9, 0.1])];
        let fts = ["summary".to_string()];
        let ids = |scope| -> Vec<String> {
            rank(&rows, scope, &[1.0, 0.0], &fts, 20, 5)
                .into_iter()
                .map(|h| h.chunk_id)
                .collect()
        };
        assert_eq!(ids(Scope::Text), ["text"]);
        assert_eq!(ids(Scope::WithSummaries), ["summary", "text"]);
    }

    /// Hands out embedders sharing one recorder.
    #[derive(Clone, Default)]
    struct Shared(std::sync::Arc<crate::rag::embed::tests::RecordingEmbedder>);

    impl Embedder for Shared {
        fn embed(
            &self,
            scheme: &Scheme,
            texts: &[String],
        ) -> crate::error::AryaResult<Vec<Vec<f32>>> {
            self.0.embed(scheme, texts)
        }
    }

    #[tokio::test]
    async fn a_question_is_embedded_and_compared_only_within_the_collection_s_scheme() {
        use crate::rag::embed::GEMMA_300M;
        let pool = crate::db::test_pool().await;
        sqlx::query("INSERT INTO kb_collections (id, name, embed_scheme) VALUES ('c1', 'C', ?1)")
            .bind(GEMMA_300M.id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO kb_documents (id, collection_id, filename, status) \
             VALUES ('d', 'c1', 'Book.pdf', 'ready')",
        )
        .execute(&pool)
        .await
        .unwrap();
        // The recorder answers a question "q?" with [len, 1.0]; both chunks
        // point the same way, so only the scheme filter can tell them apart.
        let question_len = GEMMA_300M
            .prepare("q?", super::super::embedding::Purpose::Query)
            .len();
        for (id, model) in [("gemma", GEMMA_300M.id), ("nomic", NOMIC_V1.id)] {
            sqlx::query(
                "INSERT INTO kb_chunks (id, collection_id, document_id, ordinal, content, embedding, model) \
                 VALUES (?1, 'c1', 'd', 0, 'text', ?2, ?3)",
            )
            .bind(id)
            .bind(crate::vecmath::f32_to_blob(&[question_len as f32, 1.0]))
            .bind(model)
            .execute(&pool)
            .await
            .unwrap();
        }

        let shared = Shared::default();
        let make = {
            let shared = shared.clone();
            move || Box::new(shared.clone()) as Box<dyn Embedder>
        };
        let hits = search_with(
            &pool,
            "c1",
            "q?",
            5,
            Scope::Text,
            make,
            crate::kb::rerank::tests::off(),
        )
        .await
        .unwrap();
        let ids: Vec<&str> = hits.iter().map(|h| h.chunk_id.as_str()).collect();
        assert_eq!(ids, ["gemma"]);
        assert_eq!(*shared.0 .1.lock().unwrap(), ["embeddinggemma"]);
        assert_eq!(
            *shared.0 .0.lock().unwrap(),
            ["task: search result | query: q?"]
        );
    }

    #[tokio::test]
    async fn the_reranker_orders_the_candidates_and_the_limit_applies_after() {
        use crate::kb::rerank::tests::TableRerank;
        let pool = crate::db::test_pool().await;
        sqlx::query("INSERT INTO kb_collections (id, name, embed_scheme) VALUES ('c1', 'C', ?1)")
            .bind(NOMIC_V1.id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO kb_documents (id, collection_id, filename, status) \
             VALUES ('d', 'c1', 'Book.pdf', 'ready')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let question_len = NOMIC_V1
            .prepare("q?", super::super::embedding::Purpose::Query)
            .len() as f32;
        // Vector order: a (exact direction), b, c (furthest). The reranker
        // prefers c, then b.
        for (id, y) in [("a", 0.0f32), ("b", 0.2), ("c", 0.4)] {
            sqlx::query(
                "INSERT INTO kb_chunks (id, collection_id, document_id, ordinal, content, embedding, model, heading_path) \
                 VALUES (?1, 'c1', 'd', 0, ?2, ?3, ?4, 'H')",
            )
            .bind(id)
            .bind(format!("passage {id}"))
            .bind(crate::vecmath::f32_to_blob(&[question_len, 1.0 + y]))
            .bind(NOMIC_V1.id)
            .execute(&pool)
            .await
            .unwrap();
        }
        let make = move || Box::new(Shared::default()) as Box<dyn Embedder>;

        let off = std::sync::Arc::new(TableRerank {
            absent: true,
            ..Default::default()
        });
        let fused = search_with(&pool, "c1", "q?", 2, Scope::Text, make, off.clone())
            .await
            .unwrap();
        assert_eq!(
            fused
                .iter()
                .map(|h| h.chunk_id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        // The reranker saw every candidate, not just the two returned.
        assert_eq!(off.seen.lock().unwrap().len(), 3);

        let on = std::sync::Arc::new(TableRerank {
            table: vec![("passage c".into(), 2.0), ("passage b".into(), 1.0)],
            ..Default::default()
        });
        let hits = search_with(&pool, "c1", "q?", 2, Scope::Text, make, on.clone())
            .await
            .unwrap();
        assert_eq!(
            hits.iter().map(|h| h.chunk_id.as_str()).collect::<Vec<_>>(),
            ["c", "b"]
        );
        assert!(on
            .seen
            .lock()
            .unwrap()
            .iter()
            .all(|t| t.starts_with("H\npassage ")));
    }

    async fn chunk_fixture(pool: &SqlitePool, chunk_ids: &[&str]) {
        sqlx::query("INSERT INTO kb_collections (id, name, embed_scheme) VALUES ('c1', 'C', ?1)")
            .bind(NOMIC_V1.id)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO kb_documents (id, collection_id, filename, status) VALUES ('d', 'c1', 'Book.pdf', 'ready')",
        )
        .execute(pool)
        .await
        .unwrap();
        for id in chunk_ids {
            add_chunk(pool, id, &format!("text {id}")).await;
        }
    }

    async fn add_chunk(pool: &SqlitePool, id: &str, content: &str) {
        sqlx::query(
            "INSERT INTO kb_chunks (id, collection_id, document_id, ordinal, content, embedding, model) \
             VALUES (?1, 'c1', 'd', 0, ?2, ?3, ?4)",
        )
        .bind(id)
        .bind(content)
        .bind(crate::vecmath::f32_to_blob(&[1.0, 0.0]))
        .bind(NOMIC_V1.id)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn cached(cache: &ChunkCache, pool: &SqlitePool) -> Vec<(String, String, String)> {
        let mut rows: Vec<_> = cache
            .get(pool, "c1", &NOMIC_V1)
            .await
            .unwrap()
            .iter()
            .map(|r| (r.chunk_id.clone(), r.content.clone(), r.filename.clone()))
            .collect();
        rows.sort();
        rows
    }

    fn ids(rows: &[(String, String, String)]) -> Vec<&str> {
        rows.iter().map(|r| r.0.as_str()).collect()
    }

    #[tokio::test]
    async fn unchanged_chunks_are_served_from_memory() {
        let pool = crate::db::test_pool().await;
        chunk_fixture(&pool, &["a", "b"]).await;
        let cache = ChunkCache::new();
        let first = cache.get(&pool, "c1", &NOMIC_V1).await.unwrap();
        let second = cache.get(&pool, "c1", &NOMIC_V1).await.unwrap();
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        assert_eq!(first.len(), 2);
    }

    #[tokio::test]
    async fn cached_chunks_follow_every_change_search_can_see() {
        let pool = crate::db::test_pool().await;
        chunk_fixture(&pool, &["a"]).await;
        let cache = ChunkCache::new();
        assert_eq!(ids(&cached(&cache, &pool).await), ["a"]);

        add_chunk(&pool, "b", "text b").await;
        assert_eq!(ids(&cached(&cache, &pool).await), ["a", "b"]);

        sqlx::query("UPDATE kb_chunks SET content = 'rewritten' WHERE id = 'b'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(cached(&cache, &pool).await[1].1, "rewritten");

        sqlx::query("DELETE FROM kb_chunks WHERE id = 'a'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(ids(&cached(&cache, &pool).await), ["b"]);

        sqlx::query("UPDATE kb_documents SET filename = 'Renamed.pdf' WHERE id = 'd'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(cached(&cache, &pool).await[0].2, "Renamed.pdf");

        sqlx::query("UPDATE kb_documents SET status = 'processing' WHERE id = 'd'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(cached(&cache, &pool).await.is_empty());

        sqlx::query("UPDATE kb_documents SET status = 'ready' WHERE id = 'd'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(ids(&cached(&cache, &pool).await), ["b"]);

        sqlx::query("DELETE FROM kb_documents WHERE id = 'd'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(cached(&cache, &pool).await.is_empty());
    }

    #[tokio::test]
    async fn two_databases_never_share_cached_chunks() {
        let (one, two) = (crate::db::test_pool().await, crate::db::test_pool().await);
        chunk_fixture(&one, &["only-in-one"]).await;
        chunk_fixture(&two, &["only-in-two"]).await;
        let cache = ChunkCache::new();
        assert_eq!(ids(&cached(&cache, &one).await), ["only-in-one"]);
        assert_eq!(ids(&cached(&cache, &two).await), ["only-in-two"]);
        assert_eq!(ids(&cached(&cache, &one).await), ["only-in-one"]);
    }

    #[test]
    fn unrelated_vectors_without_lexical_evidence_abstain() {
        assert!(rank_text(&[row("unrelated", vec![0.0, 1.0])], &[1.0, 0.0], &[], 20, 5).is_empty());
    }

    #[tokio::test]
    async fn real_http_search_is_safe_inside_async_runtime_and_times_out() {
        use std::io::{Read, Write};
        let pool = crate::db::test_pool().await;
        sqlx::query("INSERT INTO kb_collections (id, name) VALUES ('empty', 'Empty')")
            .execute(&pool)
            .await
            .unwrap();
        for slow in [false, false, true] {
            let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let endpoint = format!("http://{}", server.local_addr().unwrap());
            let thread = std::thread::spawn(move || {
                let (mut stream, _) = server.accept().unwrap();
                let mut request = [0; 8192];
                let _ = stream.read(&mut request);
                if slow {
                    std::thread::sleep(std::time::Duration::from_millis(150));
                    return;
                }
                let body = serde_json::json!({"embeddings": [vec![0.1_f32; crate::rag::embed::NOMIC_V1.dim]]}).to_string();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            });
            let result = search_at(
                &pool,
                "empty",
                "question",
                5,
                Scope::Text,
                endpoint,
                if slow {
                    std::time::Duration::from_millis(80)
                } else {
                    std::time::Duration::from_secs(2)
                },
                crate::kb::rerank::tests::off(),
            )
            .await;
            if slow {
                assert!(
                    result.is_err(),
                    "a stalled HTTP response must meet its deadline"
                );
            } else {
                assert!(result.unwrap().is_empty());
            }
            thread.join().unwrap();
        }
    }

    #[test]
    fn fts_match_query_quotes_tokens_and_skips_punctuation() {
        assert_eq!(
            fts_match_query("Quarterly revenue!"),
            Some("\"quarterly\" OR \"revenue\"".to_string())
        );
        // Single-letter tokens and pure punctuation are dropped.
        assert_eq!(fts_match_query("a b"), None);
        assert_eq!(fts_match_query("...,,,"), None);
    }

    fn passage(id: &str, filename: &str, content: &str) -> KbHit {
        KbHit {
            filename: filename.into(),
            content: content.into(),
            ..row_hit(id)
        }
    }

    fn row_hit(id: &str) -> KbHit {
        KbHit {
            chunk_id: id.into(),
            document_id: "d".into(),
            filename: "f.pdf".into(),
            page: None,
            content: String::new(),
            score: 0.0,
            passage_id: None,
            heading_path: String::new(),
            page_end: None,
            rerank_score: None,
        }
    }

    const RECIPE: &str = "Soak the almonds overnight in water then peel them and blend with \
        three cups of fresh water until smooth and creamy before straining";

    #[test]
    fn a_passage_repeated_in_another_book_is_handed_over_once() {
        let hits = vec![
            passage("a", "Book 1.pdf", RECIPE),
            passage(
                "b",
                "Book 2.pdf",
                "Lemon water in the morning wakes up digestion gently",
            ),
            passage("c", "Book 2.pdf", &RECIPE.to_uppercase()),
        ];
        let kept = drop_near_duplicates(hits);
        assert_eq!(
            kept.iter().map(|h| h.chunk_id.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
    }

    #[test]
    fn a_passage_mostly_contained_in_a_better_ranked_one_is_dropped() {
        let excerpt = RECIPE
            .split_whitespace()
            .take(14)
            .collect::<Vec<_>>()
            .join(" ");
        let kept = drop_near_duplicates(vec![
            passage("full", "Book 1.pdf", RECIPE),
            passage("excerpt", "Book 3.pdf", &excerpt),
        ]);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].chunk_id, "full");
    }

    #[test]
    fn passages_that_merely_share_a_topic_are_all_kept() {
        let kept = drop_near_duplicates(vec![
            passage("a", "Book 1.pdf", RECIPE),
            passage(
                "b",
                "Book 1.pdf",
                "Soak the almonds overnight; the soaked almonds then keep for two days in the fridge \
                 and make a quick snack with dates",
            ),
            passage("c", "Book 1.pdf", "Ghee"),
            passage("d", "Book 1.pdf", "Jaggery"),
        ]);
        assert_eq!(kept.len(), 4);
    }

    #[test]
    fn rank_prefers_chunks_strong_in_both_legs() {
        // Query aligned with the x-axis. c1 is the closest vector match AND an
        // FTS hit; c2 is a decent vector match; c3 is only an FTS hit.
        let rows = vec![
            row("c1", vec![1.0, 0.0]),
            row("c2", vec![0.8, 0.6]),
            row("c3", vec![0.0, 1.0]),
        ];
        let query_vec = vec![1.0, 0.0];
        let fts = vec!["c1".to_string(), "c3".to_string()];
        let hits = rank_text(&rows, &query_vec, &fts, 10, 3);

        assert_eq!(hits.len(), 3);
        // c1: best vector rank (pos 0) + FTS rank (pos 0) → highest fused score.
        assert_eq!(hits[0].chunk_id, "c1");
        // c1 strictly beats the others (present in both legs).
        assert!(hits[0].score > hits[1].score);
    }

    #[test]
    fn fts_search_scopes_to_collection_and_matches() {
        let pool = tauri::async_runtime::block_on(crate::db::test_pool());
        tauri::async_runtime::block_on(async {
            for (cid, chunk, text) in [
                ("c1", "k1", "quarterly revenue growth"),
                ("c2", "k2", "quarterly revenue growth"),
            ] {
                // Keyword hits must be backed by a searchable chunk of a ready document.
                sqlx::query("INSERT INTO kb_collections (id, name) VALUES (?1, ?1)")
                    .bind(cid)
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query(
                    "INSERT INTO kb_documents (id, collection_id, filename, status) \
                     VALUES (?1, ?2, 'f.txt', 'ready')",
                )
                .bind(format!("d-{cid}"))
                .bind(cid)
                .execute(&pool)
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO kb_chunks (id, collection_id, document_id, ordinal, content, embedding, model) \
                     VALUES (?1, ?2, ?3, 0, ?4, ?5, ?6)",
                )
                .bind(chunk)
                .bind(cid)
                .bind(format!("d-{cid}"))
                .bind(text)
                .bind(crate::vecmath::f32_to_blob(&[1.0, 0.0]))
                .bind(NOMIC_V1.id)
                .execute(&pool)
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO kb_chunks_fts (chunk_id, document_id, collection_id, content) \
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .bind(chunk)
                .bind(format!("d-{cid}"))
                .bind(cid)
                .bind(text)
                .execute(&pool)
                .await
                .unwrap();
            }
            // Only c1's chunk is returned even though c2 has identical text.
            let hits = fts_search(&pool, "c1", &NOMIC_V1, "revenue", 10)
                .await
                .unwrap();
            assert_eq!(hits, vec!["k1".to_string()]);
            // A non-matching term returns nothing.
            let none = fts_search(&pool, "c1", &NOMIC_V1, "unrelated", 10)
                .await
                .unwrap();
            assert!(none.is_empty());
        });
    }

    #[test]
    fn strong_semantic_hit_survives_keyword_dense_noise() {
        // 'target' is the best semantic match but hits no keywords. The four
        // 'noise' chunks are only-mediocre semantic matches that all hit keywords
        // (like table-of-contents / index pages that repeat query terms).
        // Equal-weight RRF would bury 'target' beneath them; the down-weighted
        // keyword leg + top-vector guarantee keep it — this is the Satvic-recipe
        // regression.
        let rows = vec![
            row("target", vec![1.0, 0.0]),
            row("n1", vec![0.6, 0.6]),
            row("n2", vec![0.55, 0.6]),
            row("n3", vec![0.5, 0.6]),
            row("n4", vec![0.45, 0.6]),
        ];
        let fts = vec!["n1".into(), "n2".into(), "n3".into(), "n4".into()];
        let hits = rank_text(&rows, &[1.0, 0.0], &fts, 20, 3);
        assert!(
            hits.iter().any(|h| h.chunk_id == "target"),
            "the strongest semantic match must survive keyword-dense noise"
        );
        assert_eq!(hits[0].chunk_id, "target", "and it should lead");
    }

    #[test]
    fn rank_truncates_to_limit() {
        let rows = vec![
            row("c1", vec![1.0, 0.0]),
            row("c2", vec![0.9, 0.1]),
            row("c3", vec![0.5, 0.5]),
        ];
        let hits = rank_text(&rows, &[1.0, 0.0], &[], 10, 2);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].chunk_id, "c1");
    }

    /// Each request receives committed rows, independent of invalidation calls.
    #[test]
    fn request_snapshots_observe_committed_changes() {
        let pool = tauri::async_runtime::block_on(crate::db::test_pool());
        tauri::async_runtime::block_on(async {
            sqlx::query("INSERT INTO kb_collections (id, name) VALUES ('c1', 'C')")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO kb_documents (id, collection_id, filename, status) \
                 VALUES ('d1', 'c1', 'f.txt', 'ready')",
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO kb_chunks (id, collection_id, document_id, ordinal, content, embedding, model) \
                 VALUES ('k1', 'c1', 'd1', 0, 'hello', ?1, ?2)",
            )
            .bind(crate::vecmath::f32_to_blob(&[1.0, 0.0]))
            .bind(NOMIC_V1.id)
            .execute(&pool)
            .await
            .unwrap();
        });

        let first = tauri::async_runtime::block_on(load_chunks(&pool, "c1", &NOMIC_V1)).unwrap();
        assert_eq!(first.len(), 1);

        // A later request sees committed additions without explicit invalidation.
        tauri::async_runtime::block_on(async {
            sqlx::query(
                "INSERT INTO kb_chunks (id, collection_id, document_id, ordinal, content, embedding, model) \
                 VALUES ('k2', 'c1', 'd1', 1, 'world', ?1, ?2)",
            )
            .bind(crate::vecmath::f32_to_blob(&[0.0, 1.0]))
            .bind(NOMIC_V1.id)
            .execute(&pool)
            .await
            .unwrap();
        });
        let stale = tauri::async_runtime::block_on(load_chunks(&pool, "c1", &NOMIC_V1)).unwrap();
        assert_eq!(
            stale.len(),
            2,
            "each search must read current committed rows"
        );

        let fresh = tauri::async_runtime::block_on(load_chunks(&pool, "c1", &NOMIC_V1)).unwrap();
        assert_eq!(fresh.len(), 2, "invalidation must force a reload");
    }

    /// Only passages of finished documents, embedded with the current scheme,
    /// are searchable: a document mid-re-index or cancelled, or a chunk from an
    /// older embedding scheme, never reaches an answer.
    #[test]
    fn only_ready_documents_on_the_current_scheme_are_searchable() {
        let pool = tauri::async_runtime::block_on(crate::db::test_pool());
        tauri::async_runtime::block_on(async {
            sqlx::query("INSERT INTO kb_collections (id, name) VALUES ('c1', 'C')")
                .execute(&pool)
                .await
                .unwrap();
            for (doc, status) in [
                ("ready", "ready"),
                ("busy", "processing"),
                ("gone", "cancelled"),
            ] {
                sqlx::query(
                    "INSERT INTO kb_documents (id, collection_id, filename, status) \
                     VALUES (?1, 'c1', 'f.txt', ?2)",
                )
                .bind(doc)
                .bind(status)
                .execute(&pool)
                .await
                .unwrap();
            }
            for (id, doc, model) in [
                ("good", "ready", NOMIC_V1.id),
                ("stale", "ready", "nomic-embed-text"),
                ("busy-chunk", "busy", NOMIC_V1.id),
                ("gone-chunk", "gone", NOMIC_V1.id),
            ] {
                sqlx::query(
                    "INSERT INTO kb_chunks (id, collection_id, document_id, ordinal, content, embedding, model) \
                     VALUES (?1, 'c1', ?2, 0, 'almond soaking time', ?3, ?4)",
                )
                .bind(id)
                .bind(doc)
                .bind(crate::vecmath::f32_to_blob(&[1.0, 0.0]))
                .bind(model)
                .execute(&pool)
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO kb_chunks_fts (chunk_id, document_id, collection_id, content) \
                     VALUES (?1, ?2, 'c1', 'almond soaking time')",
                )
                .bind(id)
                .bind(doc)
                .execute(&pool)
                .await
                .unwrap();
            }
        });
        let loaded = tauri::async_runtime::block_on(load_chunks(&pool, "c1", &NOMIC_V1)).unwrap();
        assert_eq!(
            loaded
                .iter()
                .map(|c| c.chunk_id.as_str())
                .collect::<Vec<_>>(),
            ["good"]
        );
        let fts = tauri::async_runtime::block_on(fts_search(&pool, "c1", &NOMIC_V1, "almond", 10))
            .unwrap();
        assert_eq!(fts, ["good"]);
    }

    #[test]
    fn hits_expand_to_their_passages_once_each_in_rank_order() {
        let pool = tauri::async_runtime::block_on(crate::db::test_pool());
        tauri::async_runtime::block_on(async {
            sqlx::query("INSERT INTO kb_collections (id, name) VALUES ('c1', 'C')")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO kb_documents (id, collection_id, filename, status) VALUES ('d1', 'c1', 'Book.pdf', 'ready')")
                .execute(&pool)
                .await
                .unwrap();
            for (id, path, start, end, content) in [
                (
                    "p1",
                    "MAIN COURSE › DAHI VADA",
                    76,
                    77,
                    "Whole Dahi Vada recipe.",
                ),
                ("p2", "DESSERT › RABDI", 84, 84, "Whole Rabdi recipe."),
            ] {
                sqlx::query("INSERT INTO kb_passages (id, collection_id, document_id, ordinal, heading_path, page_start, page_end, content) VALUES (?1, 'c1', 'd1', 0, ?2, ?3, ?4, ?5)")
                    .bind(id).bind(path).bind(start).bind(end).bind(content)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
        });
        let child = |id: &str, passage: Option<&str>, content: &str| KbHit {
            chunk_id: id.into(),
            document_id: "d1".into(),
            filename: "Book.pdf".into(),
            page: Some(1),
            content: content.into(),
            score: 1.0,
            passage_id: passage.map(str::to_string),
            heading_path: String::new(),
            page_end: None,
            rerank_score: None,
        };
        let hits = vec![
            child("k1", Some("p2"), "rabdi steps"),
            child("k2", Some("p1"), "vada steps"),
            child("k3", Some("p2"), "rabdi topping"),
            child("legacy", None, "an old unstructured chunk"),
        ];
        let expanded = tauri::async_runtime::block_on(expand_to_passages(&pool, hits)).unwrap();
        let summary: Vec<(&str, &str, Option<i64>, Option<i64>)> = expanded
            .iter()
            .map(|h| {
                (
                    h.content.as_str(),
                    h.heading_path.as_str(),
                    h.page,
                    h.page_end,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("Whole Rabdi recipe.", "DESSERT › RABDI", Some(84), Some(84)),
                (
                    "Whole Dahi Vada recipe.",
                    "MAIN COURSE › DAHI VADA",
                    Some(76),
                    Some(77)
                ),
                ("an old unstructured chunk", "", Some(1), None),
            ]
        );
    }

    /// End-to-end retrieval against a real local embedder (Ollama +
    /// nomic-embed-text). A paraphrased query with no shared keywords must still
    /// surface the semantically-matching chunk first — proving the dense leg,
    /// FTS leg, and RRF fusion work together on real vectors.
    /// Run with: `cargo test -p arya --lib -- --ignored real_hybrid`.
    #[ignore = "requires a local Ollama with nomic-embed-text"]
    #[test]
    fn real_hybrid_retrieval_finds_the_relevant_chunk() {
        use crate::kb::embedding::{embed, Purpose};
        use crate::rag::embed::OllamaEmbedder;
        use crate::vecmath::f32_to_blob;

        let pool = tauri::async_runtime::block_on(crate::db::test_pool());
        tauri::async_runtime::block_on(async {
            sqlx::query("INSERT INTO kb_collections (id, name) VALUES ('c1', 'C')")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO kb_documents (id, collection_id, filename, status) \
                 VALUES ('d1', 'c1', 'facts.txt', 'ready')",
            )
            .execute(&pool)
            .await
            .unwrap();
        });

        let sentences = [
            "The quarterly revenue grew by twenty percent last year.",
            "Our headquarters is located in Berlin, Germany.",
            "The new engineer starts work next Monday morning.",
        ];
        let embedder = OllamaEmbedder::new(crate::provider::ollama_url());
        let embeddings = embed(
            &embedder,
            &NOMIC_V1,
            &sentences.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            Purpose::Document,
        )
        .expect("embed via Ollama");

        tauri::async_runtime::block_on(async {
            for (i, (text, emb)) in sentences.iter().zip(&embeddings).enumerate() {
                let id = format!("k{i}");
                sqlx::query(
                    "INSERT INTO kb_chunks \
                         (id, collection_id, document_id, ordinal, content, embedding, model) \
                     VALUES (?1, 'c1', 'd1', ?2, ?3, ?4, ?5)",
                )
                .bind(&id)
                .bind(i as i64)
                .bind(*text)
                .bind(f32_to_blob(emb))
                .bind(NOMIC_V1.id)
                .execute(&pool)
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO kb_chunks_fts (chunk_id, document_id, collection_id, content) \
                     VALUES (?1, 'd1', 'c1', ?2)",
                )
                .bind(&id)
                .bind(*text)
                .execute(&pool)
                .await
                .unwrap();
            }
        });

        // No keyword overlap with "revenue/grew/twenty" — pure semantic match.
        let hits = tauri::async_runtime::block_on(search(
            &pool,
            "c1",
            "how much did sales increase?",
            3,
            Scope::Text,
            crate::kb::rerank::tests::off(),
        ))
        .unwrap();
        assert!(!hits.is_empty(), "expected retrieval hits");
        assert!(
            hits[0].content.contains("revenue"),
            "expected the revenue sentence ranked first, got: {}",
            hits[0].content
        );
    }

    /// Search latency at the blueprint's scale target (50k chunks, 768-dim,
    /// on-disk WAL database), excluding the embedding call and the reranker
    /// (both fixed costs measured by `make rag-eval`). Prints p50/p95.
    #[test]
    #[ignore = "benchmark: builds a 50k-chunk database (~30 s); run explicitly"]
    fn large_corpus_search_latency() {
        const CHUNKS: usize = 50_000;
        const DIM: usize = 768;
        /// Answers every question with the same fixed vector.
        struct Fixed(Vec<f32>);
        impl Embedder for Fixed {
            fn embed(
                &self,
                _: &Scheme,
                texts: &[String],
            ) -> crate::error::AryaResult<Vec<Vec<f32>>> {
                Ok(texts.iter().map(|_| self.0.clone()).collect())
            }
        }
        let scratch = crate::kb::rerank::tests::Scratch::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let pool = rt
            .block_on(crate::db::init_pool(&scratch.0.join("bench.db")))
            .unwrap();
        // Deterministic pseudo-random words and vectors (xorshift), so runs
        // compare like with like.
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let vocab: Vec<String> = (0..20_000).map(|i| format!("w{i}")).collect();
        rt.block_on(async {
            sqlx::query("INSERT INTO kb_collections (id, name, embed_scheme) VALUES ('c', 'C', ?1)")
                .bind(crate::rag::embed::GEMMA_300M.id)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO kb_documents (id, collection_id, filename, status) VALUES ('d', 'c', 'Big.pdf', 'ready')")
                .execute(&pool)
                .await
                .unwrap();
            let mut tx = pool.begin().await.unwrap();
            for n in 0..CHUNKS {
                let text: Vec<&str> = (0..80)
                    .map(|_| vocab[(next() % vocab.len() as u64) as usize].as_str())
                    .collect();
                let text = text.join(" ");
                let vector: Vec<f32> = (0..DIM).map(|_| (next() % 2000) as f32 / 1000.0 - 1.0).collect();
                let id = format!("k{n}");
                sqlx::query(
                    "INSERT INTO kb_chunks (id, collection_id, document_id, ordinal, content, embedding, model) \
                     VALUES (?1, 'c', 'd', ?2, ?3, ?4, ?5)",
                )
                .bind(&id)
                .bind(n as i64)
                .bind(&text)
                .bind(crate::vecmath::f32_to_blob(&vector))
                .bind(crate::rag::embed::GEMMA_300M.id)
                .execute(&mut *tx)
                .await
                .unwrap();
                sqlx::query("INSERT INTO kb_chunks_fts (chunk_id, document_id, collection_id, content) VALUES (?1, 'd', 'c', ?2)")
                    .bind(&id)
                    .bind(&text)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
            tx.commit().await.unwrap();
        });
        let query_vector: Vec<f32> = (0..DIM)
            .map(|_| (next() % 2000) as f32 / 1000.0 - 1.0)
            .collect();
        let mut times = Vec::new();
        for q in 0..21 {
            let question = format!(
                "how does w{} relate to w{} and w{}",
                q * 7,
                q * 13 + 1,
                q * 31 + 2
            );
            let v = query_vector.clone();
            let started = std::time::Instant::now();
            let hits = rt
                .block_on(search_with(
                    &pool,
                    "c",
                    &question,
                    10,
                    Scope::Text,
                    move || Box::new(Fixed(v.clone())) as Box<dyn Embedder>,
                    std::sync::Arc::new(crate::kb::rerank::NoRerank),
                ))
                .unwrap();
            assert!(!hits.is_empty());
            // The first query also warms SQLite's page cache; not timed.
            if q > 0 {
                times.push(started.elapsed().as_secs_f64() * 1000.0);
            }
        }
        times.sort_by(f64::total_cmp);
        eprintln!(
            "{CHUNKS} chunks: search p50 {:.0} ms, p95 {:.0} ms (excl. embedding and rerank)",
            times[times.len() / 2],
            times[(times.len() as f64 * 0.95) as usize - 1]
        );
    }
}
