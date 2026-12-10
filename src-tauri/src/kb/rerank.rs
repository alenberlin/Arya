//! Second-stage reranking of hybrid search results with a local cross-encoder.
//!
//! Hybrid search (vectors + BM25) finds the right passage but often not at the
//! top; a cross-encoder reads the question and each candidate together and
//! orders them far better (spike S2 on the Health golden set: R@1 0.729 →
//! 0.875, MRR 0.826 → 0.928). The model (bge-reranker-v2-m3, 2.3 GB) is fetched
//! in the background the first time Knowledge search runs; until it is ready,
//! search keeps its fused order rather than waiting on the download.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::retrieve::KbHit;

/// How many fused candidates the cross-encoder reorders. Cost is linear in
/// depth (~30 ms per passage on an M4 Max); 20 keeps retrieval + rerank under
/// the 1.2 s P95 target while sitting well past where hybrid search places the
/// answer (Recall@10 = 1.0 on the golden set).
pub(crate) const RERANK_DEPTH: usize = 20;

/// After a failed fetch or load, how long before the next search tries again,
/// so an offline Mac does not start a 2.3 GB download on every question.
const RETRY_AFTER: Duration = Duration::from_secs(15 * 60);

/// Orders search candidates for a question.
pub(crate) trait Rerank: Send + Sync {
    /// Relevance of each passage to `query` (higher is better), or `None` when
    /// no reranker is ready; callers then keep their own order.
    fn scores(&self, query: &str, passages: &[String]) -> Option<Vec<f32>>;
}

/// A loaded cross-encoder.
pub(crate) trait Scorer: Send {
    /// One score per passage, in order.
    fn score(&mut self, query: &str, passages: &[String]) -> Result<Vec<f32>, String>;
}

/// The text the cross-encoder reads for a hit. The heading path carries what a
/// child chunk leaves implicit ("which recipe is this note under?"); without
/// it the reranker gained nothing on the golden set and made 9 questions worse.
fn scored_text(hit: &KbHit) -> String {
    if hit.heading_path.is_empty() {
        hit.content.clone()
    } else {
        format!("{}\n{}", hit.heading_path, hit.content)
    }
}

/// Reorders the first [`RERANK_DEPTH`] hits by `reranker` (best first, ties
/// keep their fused order); deeper hits follow unchanged. Returns `hits` as
/// they were when the reranker has no answer.
pub(crate) fn apply(hits: Vec<KbHit>, query: &str, reranker: &dyn Rerank) -> Vec<KbHit> {
    let depth = hits.len().min(RERANK_DEPTH);
    if depth < 2 {
        return hits;
    }
    let texts: Vec<String> = hits[..depth].iter().map(scored_text).collect();
    let Some(scores) = reranker.scores(query, &texts) else {
        return hits;
    };
    if scores.len() != depth || scores.iter().any(|s| !s.is_finite()) {
        tracing::warn!(
            got = scores.len(),
            expected = depth,
            "reranker returned unusable scores; keeping search order"
        );
        return hits;
    }
    let mut order: Vec<usize> = (0..depth).collect();
    order.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]).then(a.cmp(&b)));
    let mut slots: Vec<Option<KbHit>> = hits.into_iter().map(Some).collect();
    let mut out: Vec<KbHit> = order
        .iter()
        .filter_map(|&i| {
            slots[i].take().map(|mut hit| {
                hit.rerank_score = Some(scores[i]);
                hit
            })
        })
        .collect();
    out.extend(slots.into_iter().flatten());
    out
}

/// Best cross-encoder score below which a collection is taken to hold no
/// answer to the question (a logit). On the Health golden set every
/// unanswerable question scored at most -3.37 and every answerable one at
/// least -1.50. The cut sits nearer the unanswerable side on purpose: a false
/// "not found" cannot be recovered, while an unanswerable question that slips
/// through still meets the model's grounding rules and citation validation.
pub(crate) const NO_EVIDENCE_BELOW: f32 = -3.0;

/// Whether reranked `hits` show no passage that answers the question, so the
/// chat should say so instead of asking the model. Never true without
/// reranker scores: fused scores carry no calibrated meaning.
pub(crate) fn lacks_evidence(hits: &[KbHit]) -> bool {
    hits.iter()
        .filter_map(|h| h.rerank_score)
        .reduce(f32::max)
        .is_some_and(|best| best < NO_EVIDENCE_BELOW)
}

/// Fetches the model files into a directory.
type Fetch = dyn Fn(&Path) -> Result<(), String> + Send + Sync;
/// Loads a scorer from a directory holding the model files.
type Load = dyn Fn(&Path) -> Result<Box<dyn Scorer>, String> + Send + Sync;

enum State {
    /// Nothing tried yet in this process.
    Idle,
    /// A background fetch (and load) is running.
    Fetching,
    Ready(Box<dyn Scorer>),
    /// The last fetch, load or scoring attempt failed (or panicked) at this
    /// instant.
    Failed(Instant),
}

/// The process-wide reranker: fetches and loads the model in the background on
/// first use (a search never waits for either), then serialises scoring (one
/// GPU model, one caller at a time).
pub(crate) struct RerankService {
    dir: PathBuf,
    state: Arc<Mutex<State>>,
    fetch: Arc<Fetch>,
    load: Arc<Load>,
    retry_after: Duration,
}

impl RerankService {
    fn new(dir: PathBuf, fetch: Arc<Fetch>, load: Arc<Load>, retry_after: Duration) -> Self {
        Self {
            dir,
            state: Arc::new(Mutex::new(State::Idle)),
            fetch,
            load,
            retry_after,
        }
    }

    /// Fetches whatever is missing (nothing, once installed) and loads the
    /// model on a background thread, so the next search can use it. A panic
    /// there counts as a failure rather than leaving the state stuck in
    /// `Fetching` for the rest of the session.
    fn start_fetch(&self, state: &mut State) {
        *state = State::Fetching;
        let (dir, shared, fetch, load) = (
            self.dir.clone(),
            Arc::clone(&self.state),
            Arc::clone(&self.fetch),
            Arc::clone(&self.load),
        );
        let spawned = std::thread::Builder::new()
            .name("kb-rerank-fetch".into())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    fetch(&dir).and_then(|()| load(&dir))
                }))
                .unwrap_or_else(|_| Err("the reranker set-up panicked".into()));
                let mut state = shared.lock().unwrap_or_else(|p| p.into_inner());
                *state = match outcome {
                    Ok(scorer) => {
                        tracing::info!("Knowledge reranker ready");
                        State::Ready(scorer)
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "could not set up the Knowledge reranker");
                        State::Failed(Instant::now())
                    }
                };
            });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "could not start the reranker download");
            *state = State::Failed(Instant::now());
        }
    }
}

impl Rerank for RerankService {
    fn scores(&self, query: &str, passages: &[String]) -> Option<Vec<f32>> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let may_try = match &*state {
            State::Idle => true,
            State::Failed(at) => at.elapsed() >= self.retry_after,
            State::Fetching | State::Ready(_) => false,
        };
        if may_try {
            self.start_fetch(&mut state);
        }
        let State::Ready(scorer) = &mut *state else {
            return None;
        };
        // A panic inside candle or the tokenizer must cost this search its
        // reranking, never the search itself; the model is dropped and set up
        // again after the retry interval in case its state is what broke.
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            scorer.score(query, passages)
        })) {
            Ok(Ok(scores)) => Some(scores),
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "reranking failed; keeping search order");
                None
            }
            Err(_) => {
                tracing::warn!("reranking panicked; keeping search order");
                *state = State::Failed(Instant::now());
                None
            }
        }
    }
}

/// No reranking: search keeps its fused order. For when the app's data
/// directory is unknown and for evaluation runs that score fused order.
pub(crate) struct NoRerank;

impl Rerank for NoRerank {
    fn scores(&self, _query: &str, _passages: &[String]) -> Option<Vec<f32>> {
        None
    }
}

/// Where the reranker lives: `<app_data>/models/rerank/<model id>/`.
pub(crate) fn models_dir(app_data_dir: &Path) -> PathBuf {
    app_data_dir
        .join("models")
        .join("rerank")
        .join(super::cross_encoder::MODEL_ID)
}

/// The app's reranker, created on first use with the model directory under
/// `app_data_dir` (one app data directory per process); [`NoRerank`] when that
/// directory is unknown, so search still works.
pub(crate) fn shared<E>(app_data_dir: Result<PathBuf, E>) -> Arc<dyn Rerank> {
    static SERVICE: OnceLock<Arc<RerankService>> = OnceLock::new();
    if let Some(service) = SERVICE.get() {
        return service.clone();
    }
    let Ok(app_data_dir) = app_data_dir else {
        tracing::warn!("no app data directory; Knowledge search runs without reranking");
        return Arc::new(NoRerank);
    };
    SERVICE
        .get_or_init(|| {
            Arc::new(RerankService::new(
                models_dir(&app_data_dir),
                Arc::new(super::cross_encoder::fetch),
                Arc::new(|dir: &Path| {
                    super::cross_encoder::load_or_discard(dir)
                        .map(|m| Box::new(m) as Box<dyn Scorer>)
                        .map_err(|e| e.to_string())
                }),
                RETRY_AFTER,
            ))
        })
        .clone()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A fresh directory under the system temp dir, removed on drop.
    pub(crate) struct Scratch(pub PathBuf);
    impl Scratch {
        pub(crate) fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("arya-rerank-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn hit(id: &str, heading: &str) -> KbHit {
        KbHit {
            chunk_id: id.into(),
            document_id: "d".into(),
            filename: "f.pdf".into(),
            page: None,
            content: format!("text {id}"),
            score: 0.0,
            passage_id: None,
            heading_path: heading.into(),
            page_end: None,
            rerank_score: None,
        }
    }

    fn ids(hits: &[KbHit]) -> Vec<&str> {
        hits.iter().map(|h| h.chunk_id.as_str()).collect()
    }

    /// Scores each passage by a fixed table keyed on its text, recording what
    /// it was asked.
    #[derive(Default)]
    pub(crate) struct TableRerank {
        pub table: Vec<(String, f32)>,
        pub seen: Mutex<Vec<String>>,
        pub absent: bool,
    }

    impl Rerank for TableRerank {
        fn scores(&self, _query: &str, passages: &[String]) -> Option<Vec<f32>> {
            self.seen.lock().unwrap().extend(passages.iter().cloned());
            if self.absent {
                return None;
            }
            Some(
                passages
                    .iter()
                    .map(|p| {
                        self.table
                            .iter()
                            .find(|(t, _)| p.ends_with(t.as_str()))
                            .map_or(0.0, |(_, s)| *s)
                    })
                    .collect(),
            )
        }
    }

    /// A reranker that is never ready, for tests about everything else.
    pub(crate) fn off() -> Arc<dyn Rerank> {
        Arc::new(TableRerank {
            absent: true,
            ..Default::default()
        })
    }

    fn table(pairs: &[(&str, f32)]) -> TableRerank {
        TableRerank {
            table: pairs.iter().map(|(t, s)| (t.to_string(), *s)).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn hits_are_reordered_by_reranker_score_with_ties_in_fused_order() {
        let hits = vec![hit("a", ""), hit("b", ""), hit("c", ""), hit("d", "")];
        let rr = table(&[
            ("text a", 0.1),
            ("text b", 0.9),
            ("text c", 0.5),
            ("text d", 0.5),
        ]);
        assert_eq!(ids(&apply(hits, "q", &rr)), ["b", "c", "d", "a"]);
    }

    #[test]
    fn reranked_hits_carry_their_score_and_deeper_or_unreranked_hits_none() {
        let mut hits: Vec<KbHit> = (0..RERANK_DEPTH + 1)
            .map(|i| hit(&format!("h{i:02}"), ""))
            .collect();
        let rr = table(&[("text h00", 3.5)]);
        hits = apply(hits, "q", &rr);
        assert_eq!(hits[0].rerank_score, Some(3.5));
        assert_eq!(hits[1].rerank_score, Some(0.0));
        assert_eq!(hits[RERANK_DEPTH].rerank_score, None);
        let off = TableRerank {
            absent: true,
            ..Default::default()
        };
        let plain = apply(vec![hit("a", ""), hit("b", "")], "q", &off);
        assert!(plain.iter().all(|h| h.rerank_score.is_none()));
    }

    #[test]
    fn evidence_is_lacking_only_when_the_best_reranked_hit_scores_below_the_cut() {
        let with = |scores: &[Option<f32>]| -> Vec<KbHit> {
            scores
                .iter()
                .map(|&s| KbHit {
                    rerank_score: s,
                    ..hit("x", "")
                })
                .collect()
        };
        let low = NO_EVIDENCE_BELOW - 1.0;
        assert!(lacks_evidence(&with(&[Some(low), Some(low), None])));
        assert!(!lacks_evidence(&with(&[
            Some(low),
            Some(NO_EVIDENCE_BELOW)
        ])));
        assert!(!lacks_evidence(&with(&[None, None])));
        assert!(!lacks_evidence(&[]));
    }

    #[test]
    fn only_the_top_depth_is_reranked_and_deeper_hits_keep_their_place() {
        let hits: Vec<KbHit> = (0..RERANK_DEPTH + 3)
            .map(|i| hit(&format!("h{i:02}"), ""))
            .collect();
        // The last reranked hit scores best; the three beyond the depth are
        // never shown to the reranker.
        let last = format!("text h{:02}", RERANK_DEPTH - 1);
        let rr = table(&[(last.as_str(), 5.0)]);
        let out = apply(hits, "q", &rr);
        assert_eq!(out[0].chunk_id, format!("h{:02}", RERANK_DEPTH - 1));
        assert_eq!(out[1].chunk_id, "h00");
        let tail: Vec<String> = (RERANK_DEPTH..RERANK_DEPTH + 3)
            .map(|i| format!("h{i:02}"))
            .collect();
        assert_eq!(ids(&out[RERANK_DEPTH..]), tail);
        assert_eq!(rr.seen.lock().unwrap().len(), RERANK_DEPTH);
    }

    #[test]
    fn the_reranker_reads_the_heading_path_above_the_chunk() {
        let rr = table(&[]);
        apply(vec![hit("a", "MAIN › CURRY"), hit("b", "")], "q", &rr);
        assert_eq!(*rr.seen.lock().unwrap(), ["MAIN › CURRY\ntext a", "text b"]);
    }

    #[test]
    fn without_a_ready_reranker_search_order_is_kept() {
        let hits = vec![hit("a", ""), hit("b", "")];
        let rr = TableRerank {
            absent: true,
            ..Default::default()
        };
        assert_eq!(ids(&apply(hits, "q", &rr)), ["a", "b"]);
    }

    /// A reranker that returns the wrong number of scores, or NaN.
    struct Broken(Vec<f32>);
    impl Rerank for Broken {
        fn scores(&self, _: &str, _: &[String]) -> Option<Vec<f32>> {
            Some(self.0.clone())
        }
    }

    #[test]
    fn unusable_scores_keep_search_order() {
        for scores in [vec![1.0], vec![0.0, f32::NAN, 1.0]] {
            let hits = vec![hit("a", ""), hit("b", ""), hit("c", "")];
            assert_eq!(ids(&apply(hits, "q", &Broken(scores))), ["a", "b", "c"]);
        }
    }

    // ---- the service: fetch on first use, load once, retry later ----

    struct Constant(f32);
    impl Scorer for Constant {
        fn score(&mut self, _: &str, passages: &[String]) -> Result<Vec<f32>, String> {
            Ok(vec![self.0; passages.len()])
        }
    }

    fn write_model_files(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        for f in super::super::cross_encoder::REQUIRED_FILES {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
    }

    struct Harness {
        service: RerankService,
        /// Downloads attempted (fetch calls that found files missing).
        fetches: Arc<AtomicUsize>,
        loads: Arc<AtomicUsize>,
        release: std::sync::mpsc::Sender<bool>,
        _tmp: Scratch,
    }

    type MakeScorer = dyn Fn() -> Box<dyn Scorer> + Send + Sync;

    fn harness() -> Harness {
        harness_with(RETRY_AFTER, Arc::new(|| Box::new(Constant(0.5))))
    }

    /// A service whose fetch, like the real one, does nothing when the files
    /// are present and otherwise blocks until the test sends `true` (writes the
    /// files) or `false` (fails); loading builds a scorer with `make`.
    fn harness_with(retry_after: Duration, make: Arc<MakeScorer>) -> Harness {
        let tmp = Scratch::new();
        let dir = tmp.0.join("model");
        let (release, gate) = std::sync::mpsc::channel::<bool>();
        let gate = Mutex::new(gate);
        let fetches = Arc::new(AtomicUsize::new(0));
        let loads = Arc::new(AtomicUsize::new(0));
        let (f, l) = (Arc::clone(&fetches), Arc::clone(&loads));
        let service = RerankService::new(
            dir,
            Arc::new(move |dir: &Path| {
                if super::super::cross_encoder::files_present(dir) {
                    return Ok(());
                }
                f.fetch_add(1, Ordering::SeqCst);
                if gate.lock().unwrap().recv().unwrap() {
                    write_model_files(dir);
                    Ok(())
                } else {
                    Err("offline".into())
                }
            }),
            Arc::new(move |_: &Path| {
                l.fetch_add(1, Ordering::SeqCst);
                Ok(make())
            }),
            retry_after,
        );
        Harness {
            service,
            fetches,
            loads,
            release,
            _tmp: tmp,
        }
    }

    fn wait_until(mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn passages() -> Vec<String> {
        vec!["p1".into(), "p2".into()]
    }

    fn state_is(h: &Harness, check: impl Fn(&State) -> bool) -> bool {
        check(&h.service.state.lock().unwrap())
    }

    fn is_ready(s: &State) -> bool {
        matches!(s, State::Ready(_))
    }

    fn is_failed(s: &State) -> bool {
        matches!(s, State::Failed(_))
    }

    #[test]
    fn first_use_fetches_in_the_background_once_then_scores() {
        let h = harness();
        assert_eq!(h.service.scores("q", &passages()), None);
        wait_until(|| h.fetches.load(Ordering::SeqCst) == 1);
        // A second search while the download runs neither waits nor fetches again.
        assert_eq!(h.service.scores("q", &passages()), None);
        assert_eq!(h.fetches.load(Ordering::SeqCst), 1);
        h.release.send(true).unwrap();
        wait_until(|| h.service.scores("q", &passages()).is_some());
        assert_eq!(h.service.scores("q", &passages()), Some(vec![0.5, 0.5]));
        assert_eq!(h.fetches.load(Ordering::SeqCst), 1);
        assert_eq!(h.loads.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_failed_fetch_is_not_retried_on_every_search() {
        let h = harness();
        assert_eq!(h.service.scores("q", &passages()), None);
        wait_until(|| h.fetches.load(Ordering::SeqCst) == 1);
        h.release.send(false).unwrap();
        wait_until(|| state_is(&h, is_failed));
        assert_eq!(h.service.scores("q", &passages()), None);
        // A new fetch would have moved the state to Fetching before returning.
        assert!(state_is(&h, is_failed));
        assert_eq!(h.fetches.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_failed_fetch_is_retried_once_the_retry_interval_has_passed() {
        let h = harness_with(Duration::ZERO, Arc::new(|| Box::new(Constant(0.5))));
        h.service.scores("q", &passages());
        wait_until(|| h.fetches.load(Ordering::SeqCst) == 1);
        h.release.send(false).unwrap();
        wait_until(|| state_is(&h, is_failed));
        assert_eq!(h.service.scores("q", &passages()), None);
        assert!(state_is(&h, |s| matches!(s, State::Fetching)));
        wait_until(|| h.fetches.load(Ordering::SeqCst) == 2);
        h.release.send(true).unwrap();
        wait_until(|| h.service.scores("q", &passages()).is_some());
    }

    #[test]
    fn a_model_already_on_disk_is_loaded_in_the_background_without_downloading() {
        let h = harness();
        write_model_files(&h.service.dir);
        // The search that starts the load does not wait for it.
        assert_eq!(h.service.scores("q", &passages()), None);
        wait_until(|| state_is(&h, is_ready));
        assert_eq!(h.service.scores("q", &passages()), Some(vec![0.5, 0.5]));
        assert_eq!(h.fetches.load(Ordering::SeqCst), 0);
        assert_eq!(h.loads.load(Ordering::SeqCst), 1);
    }

    /// Fails its first call, then scores.
    struct FailsOnce(bool);
    impl Scorer for FailsOnce {
        fn score(&mut self, _: &str, passages: &[String]) -> Result<Vec<f32>, String> {
            if std::mem::replace(&mut self.0, true) {
                Ok(vec![1.0; passages.len()])
            } else {
                Err("GPU busy".into())
            }
        }
    }

    struct Panics;
    impl Scorer for Panics {
        fn score(&mut self, _: &str, _: &[String]) -> Result<Vec<f32>, String> {
            panic!("candle blew up")
        }
    }

    fn ready_harness(make: Arc<MakeScorer>) -> Harness {
        let h = harness_with(RETRY_AFTER, make);
        write_model_files(&h.service.dir);
        h.service.scores("q", &passages());
        wait_until(|| state_is(&h, is_ready));
        h
    }

    #[test]
    fn a_scoring_error_skips_reranking_for_that_search_only() {
        let h = ready_harness(Arc::new(|| Box::new(FailsOnce(false))));
        assert_eq!(h.service.scores("q", &passages()), None);
        assert_eq!(h.service.scores("q", &passages()), Some(vec![1.0, 1.0]));
    }

    #[test]
    fn a_scoring_panic_skips_reranking_instead_of_failing_the_search() {
        let h = ready_harness(Arc::new(|| Box::new(Panics)));
        assert_eq!(h.service.scores("q", &passages()), None);
        assert!(state_is(&h, is_failed));
        // Later searches neither panic nor retry before the interval.
        assert_eq!(h.service.scores("q", &passages()), None);
    }

    #[test]
    fn a_panicking_set_up_is_a_failure_not_a_download_that_never_ends() {
        let h = harness_with(RETRY_AFTER, Arc::new(|| panic!("load blew up")));
        write_model_files(&h.service.dir);
        h.service.scores("q", &passages());
        wait_until(|| state_is(&h, is_failed));
    }
}
