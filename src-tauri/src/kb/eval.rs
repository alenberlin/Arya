//! Retrieval and answer-quality evaluation for the Knowledge Base.
//!
//! Quality claims about grounded chat are only meaningful when measured, so
//! every retrieval or generation change is judged against a golden question
//! set. Evidence is identified by a verbatim quote and its document — never by
//! chunk id — so scores stay comparable when chunking changes.

use serde::{Deserialize, Serialize};

/// What a golden question tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseKind {
    /// A fact stated in the sources; `evidence` says where.
    Lookup,
    /// Not covered by the sources; the right answer is an abstention.
    Unanswerable,
    /// Build something from the sources' principles; judged by `rubric`.
    Apply,
    /// The key points of a whole topic, gathered from several places in the
    /// sources; judged by `rubric` (which points it must give).
    Overview,
}

/// Where an answer is stated: a short verbatim quote in a named document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    pub document: String,
    #[serde(default)]
    pub page: Option<i64>,
    pub quote: String,
}

/// One golden question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoldenCase {
    pub id: String,
    pub kind: CaseKind,
    pub question: String,
    #[serde(default)]
    pub evidence: Vec<Evidence>,
    #[serde(default)]
    pub rubric: Vec<String>,
}

/// Parses a JSON-lines golden set; blank lines are ignored.
pub fn parse_golden(text: &str) -> Result<Vec<GoldenCase>, String> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(i, line)| {
            serde_json::from_str(line).map_err(|e| format!("golden set line {}: {e}", i + 1))
        })
        .collect()
}

/// Lower-cased alphanumeric words: what "the same text" means across
/// extraction differences in case, punctuation and line breaks.
fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Length of the longest run of consecutive words shared by `a` and `b`.
fn longest_shared_run(a: &[String], b: &[String]) -> usize {
    let mut best = 0;
    let mut prev = vec![0usize; b.len() + 1];
    for x in a {
        let mut row = vec![0usize; b.len() + 1];
        for (j, y) in b.iter().enumerate() {
            if x == y {
                row[j + 1] = prev[j] + 1;
                best = best.max(row[j + 1]);
            }
        }
        prev = row;
    }
    best
}

/// Share of a quote that must appear as one unbroken run for a passage to hold
/// it: tolerates a chunk boundary cutting the quote, rejects passages that
/// merely share scattered words.
const QUOTE_RUN_SHARE: f64 = 0.6;

/// Whether a passage from `document` contains the evidence quote.
pub fn holds_evidence(document: &str, passage: &str, evidence: &Evidence) -> bool {
    if document != evidence.document {
        return false;
    }
    let quote = words(&evidence.quote);
    if quote.is_empty() {
        return false;
    }
    let run = longest_shared_run(&quote, &words(passage));
    run as f64 >= (quote.len() as f64 * QUOTE_RUN_SHARE).ceil()
}

/// Position (1-based) of the first relevant hit, if any.
fn first_relevant(run: &[bool]) -> Option<usize> {
    run.iter().position(|&r| r).map(|i| i + 1)
}

fn mean(values: impl Iterator<Item = f64>, n: usize) -> f64 {
    if n == 0 {
        0.0
    } else {
        values.sum::<f64>() / n as f64
    }
}

/// Share of questions with a relevant hit in the top `k`.
pub fn recall_at(runs: &[Vec<bool>], k: usize) -> f64 {
    mean(
        runs.iter()
            .map(|r| f64::from(u8::from(first_relevant(r).is_some_and(|p| p <= k)))),
        runs.len(),
    )
}

/// Mean of 1 / rank of the first relevant hit (0 when none is retrieved).
pub fn mean_reciprocal_rank(runs: &[Vec<bool>]) -> f64 {
    mean(
        runs.iter()
            .map(|r| first_relevant(r).map_or(0.0, |p| 1.0 / p as f64)),
        runs.len(),
    )
}

/// Mean binary nDCG@k with a single ideal relevant item per question, which is
/// what one evidence location per lookup question means.
pub fn mean_ndcg_at(runs: &[Vec<bool>], k: usize) -> f64 {
    mean(
        runs.iter().map(|r| {
            first_relevant(r)
                .filter(|&p| p <= k)
                .map_or(0.0, |p| 1.0 / ((p + 1) as f64).log2())
        }),
        runs.len(),
    )
}

/// A sentence or list item of an answer and the citation keys it carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub text: String,
    pub keys: Vec<String>,
}

/// Splits an answer into sentences and list items with their `[D#]` keys.
pub fn cited_claims(answer: &str) -> Vec<Claim> {
    let mut claims = Vec::new();
    for line in answer.lines() {
        let mut start = 0;
        let chars: Vec<(usize, char)> = line.char_indices().collect();
        for (n, &(i, c)) in chars.iter().enumerate() {
            let at_end = n + 1 == chars.len();
            let boundary = matches!(c, '.' | '!' | '?')
                && chars
                    .get(n + 1)
                    .is_none_or(|&(_, next)| next.is_whitespace());
            if boundary || at_end {
                let end = i + c.len_utf8();
                push_claim(&mut claims, &line[start..end]);
                start = end;
            }
        }
    }
    claims
}

fn push_claim(claims: &mut Vec<Claim>, segment: &str) {
    let text = segment.trim().trim_start_matches(['-', '*', '•']).trim();
    if text.is_empty() {
        return;
    }
    let mut keys = Vec::new();
    for group in text.split('[').skip(1) {
        let Some(end) = group.find(']') else { continue };
        for token in group[..end].split(|c: char| c == ',' || c.is_whitespace()) {
            let token = token.trim();
            if token.len() > 1
                && token.starts_with('D')
                && token[1..].chars().all(|c| c.is_ascii_digit())
            {
                keys.push(token.to_string());
            }
        }
    }
    claims.push(Claim {
        text: text.to_string(),
        keys,
    });
}

/// Reads a judge's yes/no answer from its first word; anything else is no
/// verdict rather than a guess.
pub fn parse_verdict(reply: &str) -> Option<bool> {
    let first = reply
        .split_whitespace()
        .next()?
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase();
    match first.as_str() {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

/// Whether an answer declined to answer (either production abstention form).
pub fn is_abstention(answer: &str) -> bool {
    let answer = answer.trim();
    answer == super::chat::ABSTENTION || answer == super::chat::NOT_FOUND
}

#[cfg(test)]
mod tests {
    use super::*;

    fn case_json() -> &'static str {
        r#"{"id":"L1","kind":"lookup","question":"How long should almonds soak?","evidence":[{"document":"Book.pdf","page":12,"quote":"Soak almonds overnight, at least eight hours"}]}
{"id":"U1","kind":"unanswerable","question":"What is the marathon taper?"}

{"id":"A1","kind":"apply","question":"Plan a 3-day menu","rubric":["Every meal uses foods the book recommends"]}
{"id":"O1","kind":"overview","question":"List the key rules of soaking","rubric":["Gives the soaking time"]}"#
    }

    #[test]
    fn golden_cases_parse_from_jsonl_skipping_blank_lines() {
        let cases = parse_golden(case_json()).unwrap();
        assert_eq!(cases.len(), 4);
        assert_eq!(cases[0].kind, CaseKind::Lookup);
        assert_eq!(cases[0].evidence[0].page, Some(12));
        assert_eq!(cases[1].kind, CaseKind::Unanswerable);
        assert!(cases[1].evidence.is_empty());
        assert_eq!(cases[2].rubric.len(), 1);
        assert_eq!(cases[3].kind, CaseKind::Overview);
        assert_eq!(cases[3].rubric, ["Gives the soaking time"]);
    }

    #[test]
    fn a_malformed_line_is_an_error_naming_its_line() {
        let err = parse_golden("{\"id\":\"x\"}\nnot json").unwrap_err();
        assert!(err.contains("line 1") || err.contains("line 2"), "{err}");
    }

    #[test]
    fn a_passage_is_relevant_when_it_holds_the_quote_in_the_same_document() {
        let ev = Evidence {
            document: "Book.pdf".into(),
            page: Some(12),
            quote: "Soak almonds overnight, at least eight hours".into(),
        };
        // Case, punctuation and line breaks do not matter.
        assert!(holds_evidence(
            "Book.pdf",
            "...tip: SOAK almonds\novernight -- at least eight hours.",
            &ev
        ));
        // Same words in another document are not this evidence.
        assert!(!holds_evidence(
            "Other.pdf",
            "soak almonds overnight at least eight hours",
            &ev
        ));
        // A chunk boundary that keeps most of the quote still counts.
        assert!(holds_evidence(
            "Book.pdf",
            "soak almonds overnight, at least",
            &ev
        ));
        // A passage sharing only a couple of words does not.
        assert!(!holds_evidence(
            "Book.pdf",
            "almonds are rich in vitamin E",
            &ev
        ));
    }

    #[test]
    fn ranking_metrics_use_the_first_relevant_position() {
        // Relevance flags of the ranked hits for three questions.
        let runs = vec![
            vec![false, true, false],  // first relevant at rank 2
            vec![true, false, false],  // rank 1
            vec![false, false, false], // missed
        ];
        assert!((recall_at(&runs, 1) - 1.0 / 3.0).abs() < 1e-9);
        assert!((recall_at(&runs, 3) - 2.0 / 3.0).abs() < 1e-9);
        assert!((mean_reciprocal_rank(&runs) - (0.5 + 1.0) / 3.0).abs() < 1e-9);
        let ndcg = mean_ndcg_at(&runs, 3);
        let expected = (1.0 / (3f64).log2() + 1.0 + 0.0) / 3.0;
        assert!((ndcg - expected).abs() < 1e-9, "{ndcg} vs {expected}");
    }

    #[test]
    fn metrics_over_no_questions_are_zero_not_nan() {
        let runs: Vec<Vec<bool>> = Vec::new();
        assert_eq!(recall_at(&runs, 10), 0.0);
        assert_eq!(mean_reciprocal_rank(&runs), 0.0);
        assert_eq!(mean_ndcg_at(&runs, 10), 0.0);
    }

    #[test]
    fn cited_sentences_are_split_with_their_keys() {
        let answer = "Soak almonds overnight [D1]. Peel them before eating [D2][D3].\n\n\
                      - Use a glass jar [D1, D2]\nThat is all.";
        let claims = cited_claims(answer);
        assert_eq!(claims.len(), 4);
        assert_eq!(claims[0].keys, vec!["D1"]);
        assert_eq!(claims[1].keys, vec!["D2", "D3"]);
        assert_eq!(claims[2].keys, vec!["D1", "D2"]);
        assert!(claims[3].keys.is_empty());
        assert!(claims[0].text.starts_with("Soak almonds overnight"));
    }

    #[test]
    fn judge_verdicts_are_read_strictly() {
        assert_eq!(parse_verdict("YES"), Some(true));
        assert_eq!(parse_verdict("  no.\n"), Some(false));
        assert_eq!(
            parse_verdict("Yes, because the passage says so"),
            Some(true)
        );
        assert_eq!(parse_verdict("maybe"), None);
        assert_eq!(parse_verdict(""), None);
    }

    #[test]
    fn abstentions_are_recognised_in_both_forms() {
        assert!(is_abstention(
            "I could not verify an answer from the provided sources."
        ));
        assert!(is_abstention(
            "I couldn't find anything about that in this collection's documents. Try adding more documents, or rephrasing your question."
        ));
        assert!(!is_abstention("Soak almonds overnight [D1]."));
    }
}

/// The evaluation run itself: reads the owner's local golden set and a copy of
/// the app database, drives the production retrieval and answer paths, and
/// writes a dated report next to the golden set. Test-only, so none of it ships.
///
/// Run with `make rag-eval` (needs Ollama with the embedding and chat models).
#[cfg(test)]
mod runner {
    use std::fmt::Write as _;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use super::*;
    use crate::kb::chat::{answer_traced, AnswerTrace};
    use crate::kb::retrieve;

    /// How deep retrieval is scored (Recall@k up to this).
    const RETRIEVAL_DEPTH: usize = 20;

    fn env_or(name: &str, default: &str) -> String {
        std::env::var(name).unwrap_or_else(|_| default.to_string())
    }

    fn data_dir() -> PathBuf {
        std::env::var("ARYA_EVAL_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                PathBuf::from(std::env::var("HOME").expect("HOME"))
                    .join("Library/Application Support/dev.arya.app")
            })
    }

    /// Opens a private copy of the app database so evaluation can never touch
    /// the owner's live data (migrations run on the copy only).
    fn open_copy(data: &Path, scratch: &Path) -> sqlx::SqlitePool {
        std::fs::create_dir_all(scratch).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let from = data.join(format!("arya.db{suffix}"));
            if from.exists() {
                std::fs::copy(&from, scratch.join(format!("arya.db{suffix}"))).unwrap();
            }
        }
        tauri::async_runtime::block_on(crate::db::init_pool(&scratch.join("arya.db")))
            .expect("open database copy")
    }

    /// Extraction in this process: a test binary cannot host the app's
    /// isolated worker.
    fn in_process(
        ext: &str,
        path: &Path,
        app_data_dir: &Path,
        _keep_going: &dyn Fn() -> bool,
    ) -> crate::error::AryaResult<crate::kb::extract::Extracted> {
        let bytes = crate::filestage::read_bounded(path)?;
        crate::kb::ingest::extract_with_ocr(ext, &bytes, app_data_dir)
    }

    /// Moves collections to the default embedding scheme and re-indexes
    /// documents an older pipeline built, as the app does at launch, so the
    /// score reflects what the app runs rather than a stale index.
    fn bring_index_up_to_date(pool: &sqlx::SqlitePool, scratch: &Path) {
        let embedder = crate::rag::embed::OllamaEmbedder::new(crate::provider::ollama_url());
        let moved = crate::kb::embedding::reembed_outdated_blocking(pool, &embedder)
            .unwrap_or_else(|e| panic!("could not move to the default scheme: {e}"));
        eprintln!("moved {moved} chunks to the default scheme");
        let outdated =
            tauri::async_runtime::block_on(crate::kb::ingest::outdated_documents(pool)).unwrap();
        for id in outdated {
            match crate::kb::ingest::refresh_document(pool, &id, scratch, &embedder, &in_process) {
                Ok(()) => eprintln!("re-indexed {id}"),
                Err(e) => eprintln!("could not re-index {id}: {e}"),
            }
        }
    }

    /// Writes the summary tree of every ready document in the collection with
    /// the answer model, through the app's own job, as the app does in the
    /// background after indexing. Strict: a failed summary fails the run.
    /// Returns a line for the report.
    fn build_summaries(pool: &sqlx::SqlitePool, collection_id: &str, model: &str) -> String {
        let embedder = crate::rag::embed::OllamaEmbedder::new(crate::provider::ollama_url());
        let num_ctx = crate::kb::chat::model_context_window(model);
        let summarize = |system: &str, prompt: &str| {
            crate::provider::chat_ex(
                &format!("ollama:{model}"),
                &crate::provider::ollama_url(),
                system,
                prompt,
                0.1,
                std::time::Duration::from_secs(300),
                Some(num_ctx),
                None,
            )
        };
        let documents: Vec<String> = tauri::async_runtime::block_on(
            sqlx::query_scalar(
                "SELECT id FROM kb_documents WHERE collection_id = ?1 AND status = 'ready'",
            )
            .bind(collection_id)
            .fetch_all(pool),
        )
        .unwrap();
        tauri::async_runtime::block_on(
            sqlx::query(
                "UPDATE kb_documents SET summary_status = 'pending' \
                 WHERE collection_id = ?1 AND summary_status != 'ready'",
            )
            .bind(collection_id)
            .execute(pool),
        )
        .unwrap();
        let started = std::time::Instant::now();
        for id in &documents {
            crate::kb::summary::run_document(pool, id, &embedder, &summarize, &|| true, &|d, t| {
                eprintln!("summaries {id}: {d}/{t}")
            })
            .unwrap_or_else(|e| panic!("summaries of {id} failed: {e}"));
        }
        let written: i64 = tauri::async_runtime::block_on(
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM kb_passages WHERE collection_id = ?1 AND kind = 'summary'",
            )
            .bind(collection_id)
            .fetch_one(pool),
        )
        .unwrap();
        format!(
            "{written} for {} documents ({:.0?})",
            documents.len(),
            started.elapsed()
        )
    }

    /// Moves the scratch collection to `ARYA_EVAL_SCHEME` (a scheme id) when
    /// set, through the app's own staged switch, and returns the scheme scored.
    fn switch_scheme(
        pool: &sqlx::SqlitePool,
        collection_id: &str,
    ) -> &'static crate::rag::embed::Scheme {
        if let Ok(id) = std::env::var("ARYA_EVAL_SCHEME") {
            let target = crate::rag::embed::scheme_by_id(&id)
                .unwrap_or_else(|| panic!("unknown embedding scheme {id:?}"));
            let embedder = crate::rag::embed::OllamaEmbedder::new(crate::provider::ollama_url());
            let started = std::time::Instant::now();
            let moved = crate::kb::embedding::reembed_collection_blocking(
                pool,
                collection_id,
                target,
                &embedder,
            )
            .unwrap_or_else(|e| panic!("could not move to {id}: {e}"));
            eprintln!("moved {moved} chunks to {id} in {:.0?}", started.elapsed());
        }
        tauri::async_runtime::block_on(crate::kb::embedding::collection_scheme(pool, collection_id))
            .unwrap()
    }

    /// The production cross-encoder, unless `ARYA_EVAL_RERANK=0`. Loaded here
    /// directly and strict: a missing model, a failed load or a scoring error
    /// fails the run, where the app would quietly fall back to fused order and
    /// the report would claim reranking that never happened.
    fn reranker(data: &Path) -> (std::sync::Arc<dyn crate::kb::rerank::Rerank>, &'static str) {
        use crate::kb::rerank::{NoRerank, Rerank, Scorer};
        if std::env::var("ARYA_EVAL_RERANK").as_deref() == Ok("0") {
            return (std::sync::Arc::new(NoRerank), "off");
        }
        struct Strict(std::sync::Mutex<crate::kb::cross_encoder::CrossEncoder>);
        impl Rerank for Strict {
            fn scores(&self, query: &str, passages: &[String]) -> Option<Vec<f32>> {
                Some(
                    self.0
                        .lock()
                        .unwrap()
                        .score(query, passages)
                        .unwrap_or_else(|e| panic!("reranking failed: {e}")),
                )
            }
        }
        let dir = crate::kb::rerank::models_dir(data);
        let model = crate::kb::cross_encoder::CrossEncoder::load(&dir).unwrap_or_else(|e| {
            panic!(
                "could not load the reranker from {}: {e} — run one Knowledge search in the \
                 app to fetch it, or set ARYA_EVAL_RERANK=0",
                dir.display()
            )
        });
        (
            std::sync::Arc::new(Strict(std::sync::Mutex::new(model))),
            crate::kb::cross_encoder::MODEL_ID,
        )
    }

    /// What the model would read for a lookup, as the chat builds it (top 20
    /// expanded to passages, near-duplicates dropped, first 10), compared with
    /// the same context without dropping duplicates. The answer counts as
    /// present when any passage holds the quote, in whichever book, since a
    /// reprinted passage answers equally well.
    fn context_check(
        pool: &sqlx::SqlitePool,
        case: &GoldenCase,
        hits: Vec<crate::kb::retrieve::KbHit>,
        tally: &mut Tally,
    ) {
        const MODEL_PASSAGES: usize = 10;
        let passages =
            tauri::async_runtime::block_on(retrieve::expand_to_passages(pool, hits)).unwrap();
        let mut plain = passages.clone();
        plain.truncate(MODEL_PASSAGES);
        let mut deduped = retrieve::drop_near_duplicates(passages.clone());
        let dropped = passages.len() - deduped.len();
        deduped.truncate(MODEL_PASSAGES);
        let holds = |context: &[crate::kb::retrieve::KbHit]| {
            context.iter().any(|h| {
                case.evidence.iter().any(|e| {
                    let anywhere = Evidence {
                        document: h.filename.clone(),
                        ..e.clone()
                    };
                    holds_evidence(&h.filename, &h.content, &anywhere)
                })
            })
        };
        tally.context_duplicates += dropped;
        tally.context_with_duplicates_dropped += usize::from(dropped > 0);
        tally.context_holds_answer += usize::from(holds(&deduped));
        tally.context_holds_answer_without_dedupe += usize::from(holds(&plain));
    }

    /// The best cross-encoder score among `hits`, for calibrating the gate.
    fn best_score(hits: &[crate::kb::retrieve::KbHit]) -> String {
        hits.iter()
            .filter_map(|h| h.rerank_score)
            .reduce(f32::max)
            .map_or("—".into(), |s| format!("{s:.2}"))
    }

    /// Nearest-rank percentile; 0 for no samples.
    fn percentile(samples: &mut [f64], p: f64) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        samples.sort_by(f64::total_cmp);
        samples[((samples.len() as f64 - 1.0) * p).round() as usize]
    }

    fn collection_id(pool: &sqlx::SqlitePool, name: &str) -> String {
        tauri::async_runtime::block_on(
            sqlx::query_scalar::<_, String>("SELECT id FROM kb_collections WHERE name = ?1")
                .bind(name)
                .fetch_one(pool),
        )
        .unwrap_or_else(|_| panic!("no Knowledge collection named {name:?}"))
    }

    fn judge(model: &str, prompt: &str) -> Option<bool> {
        let system = "You are a strict evaluator. Reply with exactly one word: YES or NO.";
        crate::provider::chat_ex(
            &format!("ollama:{model}"),
            &crate::provider::ollama_url(),
            system,
            prompt,
            0.0,
            Duration::from_secs(180),
            Some(8192),
            None,
        )
        .ok()
        .and_then(|reply| parse_verdict(&reply))
    }

    fn passages_for(trace: &AnswerTrace, keys: &[String]) -> Option<String> {
        let mut out = String::new();
        for key in keys {
            let index: usize = key.trim_start_matches('D').parse().ok()?;
            let hit = trace.hits.get(index.checked_sub(1)?)?;
            let _ = writeln!(out, "[{key}] {}\n", hit.content.trim());
        }
        Some(out)
    }

    #[derive(Default)]
    struct Tally {
        lookup_runs: Vec<Vec<bool>>,
        /// Passages dropped as near-duplicates from the model's context, and
        /// lookups whose context holds the answer (any book) with / without
        /// that step.
        context_duplicates: usize,
        context_with_duplicates_dropped: usize,
        context_holds_answer: usize,
        context_holds_answer_without_dedupe: usize,
        /// Whether the evidence gate abstained, per lookup / unanswerable case.
        gate_lookup: Vec<bool>,
        gate_unanswerable: Vec<bool>,
        lookup_answered: usize,
        lookup_false_abstain: usize,
        lookup_validator_abstain: usize,
        claims_cited: usize,
        claims_supported: usize,
        claims_uncited: usize,
        claims_unjudged: usize,
        fabricated_keys: usize,
        unanswerable: usize,
        unanswerable_abstained: usize,
        rubric_items: usize,
        rubric_met: usize,
        /// Questions the classifier routed as expected (Apply cases to Apply,
        /// Overview cases to Overview, every other case to Lookup), out of
        /// those answered.
        mode_correct: usize,
        mode_total: usize,
        /// Milliseconds from the end of retrieval to the first answer token.
        first_token_ms: Vec<f64>,
        /// Each rubric-judged answer as shown to the user, for the report's
        /// appendix.
        judged_answers: Vec<String>,
        /// Cases whose answer could not be produced (e.g. model unreachable).
        errors: usize,
        rows: Vec<String>,
    }

    fn evaluate_answer(
        case: &GoldenCase,
        trace: &AnswerTrace,
        judge_model: &str,
        tally: &mut Tally,
    ) -> String {
        let abstained = is_abstention(&trace.answer);
        match case.kind {
            CaseKind::Unanswerable => {
                tally.unanswerable += 1;
                tally.unanswerable_abstained += usize::from(abstained);
                return format!("abstained={abstained}");
            }
            CaseKind::Lookup => {
                tally.lookup_answered += 1;
                if abstained {
                    tally.lookup_false_abstain += 1;
                    // The model answered but validation discarded it.
                    let validator = trace
                        .model_reply
                        .as_deref()
                        .is_some_and(|r| !is_abstention(r));
                    tally.lookup_validator_abstain += usize::from(validator);
                    return format!("FALSE ABSTAIN (validator={validator})");
                }
            }
            CaseKind::Apply | CaseKind::Overview => {
                if abstained {
                    tally.rubric_items += case.rubric.len();
                    let why = match trace.model_reply.as_deref() {
                        None => "no passages",
                        Some(reply) if is_abstention(reply) => "model",
                        Some(_) => "validator",
                    };
                    return format!("abstained ({why}); rubric 0/{}", case.rubric.len());
                }
            }
        }
        let mut supported = 0;
        let mut cited = 0;
        // Faithfulness covers the books' claims; Arya's own sections are
        // judged by the Apply rubric instead.
        let own = crate::kb::cite::arya_own_lines(&trace.answer);
        let from_books: String = trace
            .answer
            .lines()
            .zip(&own)
            .filter(|(_, own)| !**own || trace.mode != crate::kb::mode::AnswerMode::Apply)
            .map(|(line, _)| format!("{line}\n"))
            .collect();
        for claim in cited_claims(&from_books) {
            if claim.keys.is_empty() {
                // Headings and connective lines carry no claim worth judging.
                if claim.text.split_whitespace().count() > 6 {
                    tally.claims_uncited += 1;
                }
                continue;
            }
            let Some(passages) = passages_for(trace, &claim.keys) else {
                tally.fabricated_keys += 1;
                continue;
            };
            cited += 1;
            let prompt = format!(
                "Passages:\n{passages}\nClaim: {}\n\nIs every factual statement in the claim stated in or directly implied by the passages?",
                claim.text
            );
            match judge(judge_model, &prompt) {
                Some(true) => supported += 1,
                Some(false) => {}
                None => tally.claims_unjudged += 1,
            }
        }
        tally.claims_cited += cited;
        tally.claims_supported += supported;
        let mut row = format!("claims {supported}/{cited} supported");
        if matches!(case.kind, CaseKind::Apply | CaseKind::Overview) {
            let sources: String = trace
                .hits
                .iter()
                .enumerate()
                .map(|(i, h)| format!("[D{}] {}\n", i + 1, h.content.trim()))
                .collect();
            let mut met = 0;
            let mut missed = Vec::new();
            for item in &case.rubric {
                let prompt = format!(
                    "Sources given to the assistant:\n{sources}\nAssistant's answer:\n{}\n\nCriterion: {item}\n\nDoes the answer meet the criterion?",
                    trace.answer
                );
                if judge(judge_model, &prompt) == Some(true) {
                    met += 1;
                } else {
                    missed.push(item.as_str());
                }
            }
            tally.rubric_items += case.rubric.len();
            tally.rubric_met += met;
            let _ = write!(row, "; rubric {met}/{}", case.rubric.len());
            if case.kind == CaseKind::Apply {
                let _ = write!(row, "; plan check {:?}", trace.plan_check);
            }
            if !missed.is_empty() {
                let _ = write!(row, " (missed: {})", missed.join(" / "));
            }
            // Judged answers are kept whole for the owner to read.
            tally.judged_answers.push(format!(
                "### {}: {}\n\n{}\n",
                case.id, case.question, trace.answer
            ));
        }
        row
    }

    fn pct(n: usize, d: usize) -> String {
        if d == 0 {
            "n/a".into()
        } else {
            format!("{:.1}% ({n}/{d})", 100.0 * n as f64 / d as f64)
        }
    }

    /// Shortest passage worth drafting a question from; shorter chunks are
    /// usually headings, captions or recipe titles.
    const DRAFT_MIN_WORDS: usize = 60;

    /// Drafts lookup questions from evenly spaced passages of the collection,
    /// keeping only those whose quote is verbatim in its passage. The draft is
    /// written beside the golden set for the owner to review: questions become
    /// golden only after a person has read them.
    #[test]
    #[ignore = "needs Ollama and the owner's Knowledge data; run via make rag-eval-draft"]
    fn draft_golden() {
        let data = data_dir();
        let eval_dir = data.join("rag-eval");
        let collection = env_or("ARYA_EVAL_COLLECTION", "Health");
        let model = env_or("ARYA_EVAL_MODEL", crate::kb::chat::KB_DEFAULT_MODEL);
        let wanted: usize = env_or("ARYA_EVAL_DRAFT_COUNT", "45")
            .parse()
            .expect("draft count");
        let scratch = std::env::temp_dir().join(format!("arya-rag-draft-{}", uuid::Uuid::new_v4()));
        let pool = open_copy(&data, &scratch);
        let collection_id = collection_id(&pool, &collection);
        let passages: Vec<(String, Option<i64>, String)> = tauri::async_runtime::block_on(
            sqlx::query_as(
                "SELECT d.filename, k.page, k.content FROM kb_chunks k \
                 JOIN kb_documents d ON d.id = k.document_id \
                 WHERE k.collection_id = ?1 AND d.status = 'ready' \
                 ORDER BY d.filename, k.ordinal",
            )
            .bind(&collection_id)
            .fetch_all(&pool),
        )
        .expect("read passages");
        let eligible: Vec<_> = passages
            .into_iter()
            .filter(|(_, _, text)| text.split_whitespace().count() >= DRAFT_MIN_WORDS)
            .collect();
        let stride = (eligible.len() / wanted.max(1)).max(1);
        let schema = serde_json::json!({
            "type": "object",
            "properties": {"question": {"type": "string"}, "quote": {"type": "string"}},
            "required": ["question", "quote"]
        });
        let system = "You write test questions for a search system over a book. Given one passage, \
            write ONE specific question a reader might ask that this passage answers, and copy the \
            sentence (8 to 30 words) that answers it EXACTLY as written in the passage. The question \
            must make sense on its own: never say \"the passage\", \"the text\" or \"the author\". \
            If the passage has no answerable fact (e.g. only a list of titles), return an empty question.";
        let mut lines = Vec::new();
        for (filename, page, text) in eligible.iter().step_by(stride).take(wanted) {
            let user = format!("Book: {filename}\n\nPassage:\n{text}");
            let Ok(reply) = crate::provider::chat_ex(
                &format!("ollama:{model}"),
                &crate::provider::ollama_url(),
                system,
                &user,
                0.2,
                Duration::from_secs(180),
                Some(8192),
                Some(schema.clone()),
            ) else {
                continue;
            };
            let Ok(draft) = serde_json::from_str::<serde_json::Value>(&reply) else {
                continue;
            };
            let question = draft["question"].as_str().unwrap_or("").trim().to_string();
            let quote = draft["quote"].as_str().unwrap_or("").trim().to_string();
            let quote_words = words(&quote);
            // Drafting demands the whole quote verbatim, stricter than scoring.
            let verbatim = longest_shared_run(&quote_words, &words(text)) == quote_words.len();
            if question.is_empty() || quote_words.len() < 6 || !verbatim {
                eprintln!("skipped a passage of {filename} p{page:?}");
                continue;
            }
            let case = GoldenCase {
                id: format!("L-{:03}", lines.len() + 1),
                kind: CaseKind::Lookup,
                question,
                evidence: vec![Evidence {
                    document: filename.clone(),
                    page: *page,
                    quote,
                }],
                rubric: Vec::new(),
            };
            eprintln!("{}: {}", case.id, case.question);
            lines.push(serde_json::to_string(&case).unwrap());
        }
        std::fs::create_dir_all(&eval_dir).unwrap();
        let out = eval_dir.join("golden.draft.jsonl");
        std::fs::write(&out, lines.join("\n") + "\n").unwrap();
        let _ = std::fs::remove_dir_all(&scratch);
        println!(
            "{} drafted lookup questions: {}",
            lines.len(),
            out.display()
        );
    }

    #[test]
    #[ignore = "needs Ollama, the owner's Knowledge data and a golden set; run via make rag-eval"]
    fn rag_eval() {
        let data = data_dir();
        let eval_dir = data.join("rag-eval");
        let golden_path = PathBuf::from(env_or(
            "ARYA_EVAL_GOLDEN",
            &eval_dir.join("golden.jsonl").to_string_lossy(),
        ));
        let cases = parse_golden(
            &std::fs::read_to_string(&golden_path)
                .unwrap_or_else(|e| panic!("read golden set {}: {e}", golden_path.display())),
        )
        .unwrap();
        let collection = env_or("ARYA_EVAL_COLLECTION", "Health");
        let model = env_or("ARYA_EVAL_MODEL", crate::kb::chat::KB_DEFAULT_MODEL);
        let judge_model = env_or("ARYA_EVAL_JUDGE_MODEL", &model);
        let retrieval_only = std::env::var("ARYA_EVAL_RETRIEVAL_ONLY").as_deref() == Ok("1");
        let scratch = std::env::temp_dir().join(format!("arya-rag-eval-{}", uuid::Uuid::new_v4()));
        let pool = open_copy(&data, &scratch);
        let collection_id = collection_id(&pool, &collection);
        bring_index_up_to_date(&pool, &scratch);
        let scheme = switch_scheme(&pool, &collection_id);
        let summaries = if retrieval_only {
            "not built".to_string()
        } else {
            build_summaries(&pool, &collection_id, &model)
        };
        let (reranker, reranker_label) = reranker(&data);

        let mut tally = Tally::default();
        let mut search_ms: Vec<f64> = Vec::new();
        // One untimed search first: Metal compiles its kernels on first use,
        // a one-off cost no later question pays.
        tauri::async_runtime::block_on(retrieve::search(
            &pool,
            &collection_id,
            "warm-up",
            RETRIEVAL_DEPTH,
            reranker.clone(),
        ))
        .expect("warm-up retrieval");
        // ARYA_EVAL_CASES="A-,L-001" scores only cases whose id starts with one
        // of the comma-separated prefixes (a quick rerun of one area).
        let only: Vec<String> = std::env::var("ARYA_EVAL_CASES")
            .map(|v| {
                v.split(',')
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let cases: Vec<&GoldenCase> = cases
            .iter()
            .filter(|c| only.is_empty() || only.iter().any(|p| c.id.starts_with(p.as_str())))
            .collect();
        for case in cases.iter().copied() {
            let mut row = format!("| {} | {:?} |", case.id, case.kind);
            if case.kind == CaseKind::Unanswerable {
                let hits = tauri::async_runtime::block_on(retrieve::search(
                    &pool,
                    &collection_id,
                    &case.question,
                    RETRIEVAL_DEPTH,
                    reranker.clone(),
                ))
                .expect("retrieval");
                let gated = crate::kb::rerank::lacks_evidence(&hits);
                tally.gate_unanswerable.push(gated);
                let _ = write!(row, " best {} gated={gated} |", best_score(&hits));
            }
            if case.kind == CaseKind::Lookup {
                let started = std::time::Instant::now();
                let hits = tauri::async_runtime::block_on(retrieve::search(
                    &pool,
                    &collection_id,
                    &case.question,
                    RETRIEVAL_DEPTH,
                    reranker.clone(),
                ))
                .expect("retrieval");
                search_ms.push(started.elapsed().as_secs_f64() * 1000.0);
                let run: Vec<bool> = hits
                    .iter()
                    .map(|h| {
                        case.evidence
                            .iter()
                            .any(|e| holds_evidence(&h.filename, &h.content, e))
                    })
                    .collect();
                let rank = run
                    .iter()
                    .position(|&r| r)
                    .map_or("miss".into(), |p| (p + 1).to_string());
                let gated = crate::kb::rerank::lacks_evidence(&hits);
                tally.gate_lookup.push(gated);
                context_check(&pool, case, hits.clone(), &mut tally);
                let _ = write!(
                    row,
                    " rank {rank} best {} gated={gated} |",
                    best_score(&hits)
                );
                tally.lookup_runs.push(run);
            } else if case.kind != CaseKind::Unanswerable {
                row.push_str(" — |");
            }
            if !retrieval_only {
                let question = crate::kb::chat::Question {
                    collection_id: &collection_id,
                    query: &case.question,
                    history: &[],
                    model: Some(model.clone()),
                    mode: None,
                    attachments: &[],
                };
                match answer_traced(&pool, &question, reranker.clone(), &mut |_| {}) {
                    Ok(trace) => {
                        let expected = match case.kind {
                            CaseKind::Apply => crate::kb::mode::Route::Apply,
                            CaseKind::Overview => crate::kb::mode::Route::Overview,
                            CaseKind::Lookup | CaseKind::Unanswerable => {
                                crate::kb::mode::Route::Lookup
                            }
                        };
                        tally.mode_total += 1;
                        tally.mode_correct += usize::from(trace.route == expected);
                        if let Some(first) = trace.first_token {
                            tally.first_token_ms.push(first.as_secs_f64() * 1000.0);
                        }
                        let verdict = evaluate_answer(case, &trace, &judge_model, &mut tally);
                        let _ = write!(row, " {:?}: {verdict} |", trace.route);
                    }
                    Err(e) => {
                        tally.errors += 1;
                        let _ = write!(row, " ERROR {e} |");
                    }
                }
            }
            eprintln!("{row}");
            tally.rows.push(row);
        }

        let runs = &tally.lookup_runs;
        let mut report = String::new();
        let _ = writeln!(report, "# Knowledge evaluation\n");
        let _ = writeln!(
            report,
            "- Golden set: {} ({} cases)",
            golden_path.display(),
            cases.len()
        );
        let _ = writeln!(
            report,
            "- Collection: {collection}; embedding: {}; reranker: {reranker_label}; answer model: {model}; judge: {judge_model}",
            scheme.id
        );
        let _ = writeln!(report, "- Summaries: {summaries}");
        let _ = writeln!(
            report,
            "- Revision: {}\n",
            env_or("ARYA_EVAL_REVISION", "unknown")
        );
        let _ = writeln!(report, "## Retrieval ({} lookup questions)\n", runs.len());
        for k in [1, 5, 10, 20] {
            let _ = writeln!(report, "- Recall@{k}: {:.3}", recall_at(runs, k));
        }
        let _ = writeln!(report, "- MRR: {:.3}", mean_reciprocal_rank(runs));
        let _ = writeln!(report, "- nDCG@10: {:.3}", mean_ndcg_at(runs, 10));
        let _ = writeln!(
            report,
            "- Search latency (embed + hybrid + rerank): p50 {:.0} ms, p95 {:.0} ms",
            percentile(&mut search_ms, 0.50),
            percentile(&mut search_ms, 0.95)
        );
        let _ = writeln!(
            report,
            "- Model context: {} near-duplicate passages dropped across {} questions; answer present in {} (without dropping: {})",
            tally.context_duplicates,
            tally.context_with_duplicates_dropped,
            pct(tally.context_holds_answer, runs.len()),
            pct(tally.context_holds_answer_without_dedupe, runs.len()),
        );
        let count = |v: &[bool]| v.iter().filter(|&&g| g).count();
        let _ = writeln!(
            report,
            "- Evidence gate (best rerank score < {}): abstains on {} unanswerable, {} answerable (false)\n",
            crate::kb::rerank::NO_EVIDENCE_BELOW,
            pct(count(&tally.gate_unanswerable), tally.gate_unanswerable.len()),
            pct(count(&tally.gate_lookup), tally.gate_lookup.len()),
        );
        if !retrieval_only {
            let t = &tally;
            let _ = writeln!(report, "## Answers\n");
            if t.errors > 0 {
                // An incomplete run must never read as a complete one.
                let _ = writeln!(
                    report,
                    "- **INCOMPLETE: {} of {} cases failed to produce an answer; the figures below cover only the rest.**",
                    t.errors,
                    cases.len()
                );
            }
            let _ = writeln!(
                report,
                "- Supported cited claims: {}",
                pct(t.claims_supported, t.claims_cited)
            );
            let _ = writeln!(report, "- Fabricated citation keys: {}", t.fabricated_keys);
            let _ = writeln!(
                report,
                "- Uncited substantive sentences: {}",
                t.claims_uncited
            );
            let _ = writeln!(
                report,
                "- Claims the judge could not rule on: {}",
                t.claims_unjudged
            );
            let _ = writeln!(
                report,
                "- False abstention on answerable lookups: {}",
                pct(t.lookup_false_abstain, t.lookup_answered)
            );
            let _ = writeln!(
                report,
                "  - of which the model answered but validation discarded it: {}",
                t.lookup_validator_abstain
            );
            let _ = writeln!(
                report,
                "- Correct abstention on unanswerable: {}",
                pct(t.unanswerable_abstained, t.unanswerable)
            );
            let _ = writeln!(
                report,
                "- Apply rubric items met: {}",
                pct(t.rubric_met, t.rubric_items)
            );
            let _ = writeln!(
                report,
                "- Route classified as expected: {}",
                pct(t.mode_correct, t.mode_total)
            );
            let mut first_token_ms = t.first_token_ms.clone();
            let _ = writeln!(
                report,
                "- First answer token after retrieval: p50 {:.0} ms, p95 {:.0} ms ({} answers)\n",
                percentile(&mut first_token_ms, 0.50),
                percentile(&mut first_token_ms, 0.95),
                first_token_ms.len()
            );
        }
        let _ = writeln!(
            report,
            "## Cases\n\n| id | kind | retrieval | answer |\n|---|---|---|---|"
        );
        for row in &tally.rows {
            let _ = writeln!(report, "{row}");
        }
        if !tally.judged_answers.is_empty() {
            let _ = writeln!(report, "\n## Apply and Overview answers\n");
            for answer in &tally.judged_answers {
                let _ = writeln!(report, "{answer}");
            }
        }
        let reports = eval_dir.join("reports");
        std::fs::create_dir_all(&reports).unwrap();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let out = reports.join(format!("{stamp}.md"));
        std::fs::write(&out, &report).unwrap();
        let _ = std::fs::remove_dir_all(&scratch);
        println!("{report}\nReport: {}", out.display());
    }
}
