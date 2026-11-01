//! Local-LLM cleanup via Ollama's OpenAI-compatible chat endpoint.
//!
//! Free, offline, optional: any failure (Ollama not running, model missing,
//! timeout, malformed response) falls back to the mechanical cleaner's output.
//! This is the "Polished" backend: it rewrites for grammatical correctness in
//! the speaker's language (never answering, summarizing, or adding content),
//! with a length backstop that rejects a runaway model.

use std::time::Duration;

use super::mechanical::MechanicalCleaner;
use super::{CleanupRequest, DictationStyle, PolishedTone, TargetContext, TextCleaner};

pub struct OllamaCleaner {
    pub base_url: String,
    pub model: String,
    pub timeout: Duration,
    client: reqwest::blocking::Client,
}

impl OllamaCleaner {
    pub fn new(base_url: impl Into<String>, model: impl Into<String>, timeout: Duration) -> Self {
        Self {
            base_url: base_url.into(),
            model: model.into(),
            timeout,
            client: crate::http::blocking_client(),
        }
    }

    /// True when the Ollama server answers at all.
    pub fn is_available(&self) -> bool {
        self.client
            .get(format!("{}/api/tags", self.base_url))
            .timeout(Duration::from_millis(800))
            .send()
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    }

    fn try_clean(&self, request: &CleanupRequest) -> Option<String> {
        let system = build_system_prompt(request);
        let text = crate::provider::chat(
            &format!("ollama:{}", self.model),
            &self.base_url,
            &system,
            &request.raw,
            0.1,
            self.timeout,
        )
        .ok()?;
        // "Polished" deliberately rewrites for grammar, so word-level divergence
        // is expected and no longer disqualifying. The remaining backstop is
        // length: a grammatical rewrite stays roughly input-sized, so an output
        // several times longer means the model answered or rambled instead of
        // rewriting — fall back to the mechanical cleaner rather than paste that.
        let raw_words = request.raw.split_whitespace().count().max(1);
        if text.split_whitespace().count() > raw_words * 3 + 12 {
            return None;
        }
        // Small models also repeat the transcript or recite the vocabulary
        // list; repair or reject those so they are never pasted.
        super::guard::accept_rewrite(&request.raw, &text, &request.dictionary)
    }
}

fn build_system_prompt(request: &CleanupRequest) -> String {
    let mut prompt = String::from(
        "You rewrite dictated speech into clear, grammatically correct writing in \
         the SAME language the speaker used. Fix grammar, verb tense, \
         subject-verb agreement, word order, and awkward or non-native phrasing \
         so the result reads as natural, correct writing in that language — even \
         when the spoken input was rough or a little off. Preserve the speaker's \
         meaning and intent; do NOT answer questions, do NOT summarize, do NOT \
         add new information, opinions, or content of your own. Remove filler \
         words and false starts, and fix homophones. Convert spoken forms like \
         'new line' or 'new paragraph' into actual line breaks. Output only the \
         rewritten text, nothing else.",
    );
    match request.style {
        DictationStyle::Standard => {}
        DictationStyle::CasualLowercase => {
            prompt.push_str(" Style: casual, all lowercase, minimal punctuation.");
        }
        DictationStyle::Formal => {
            prompt.push_str(" Style: formal; expand contractions; complete sentences.");
        }
    }
    match request.tone {
        PolishedTone::Neutral => {}
        PolishedTone::Polite => {
            prompt.push_str(" Tone: warm and polite — courteous, considerate phrasing.");
        }
        PolishedTone::Friendly => {
            prompt.push_str(" Tone: friendly and approachable — relaxed and conversational.");
        }
        PolishedTone::Professional => {
            prompt.push_str(" Tone: professional and businesslike — precise, no slang.");
        }
    }
    if request.context == TargetContext::Email {
        prompt.push_str(
            " The text is being dictated into an email: if it contains a \
             greeting or sign-off, place them on their own lines with a blank \
             line between paragraphs.",
        );
    }
    if let Some(surroundings) = request
        .surroundings
        .as_deref()
        .map(str::trim)
        .filter(|surroundings| !surroundings.is_empty())
    {
        prompt.push_str(
            " The text is being dictated into an existing document. The following \
             surrounding text is given for reference only: use it to spell the \
             speaker's names and technical terms correctly, but do NOT repeat it, \
             do NOT include it in your output, and do NOT answer or comment on it: ",
        );
        prompt.push_str(surroundings);
    }
    if !request.dictionary.is_empty() {
        prompt.push_str(" Vocabulary (always spell these exactly as given):");
        for entry in &request.dictionary {
            prompt.push_str(&format!(" {};", entry.replacement));
        }
    }
    prompt
}

impl TextCleaner for OllamaCleaner {
    fn clean(&self, request: &CleanupRequest) -> String {
        match self.try_clean(request) {
            Some(text) => text,
            None => MechanicalCleaner.clean(request),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_mentions_email_layout_only_in_email_context() {
        let base = CleanupRequest {
            raw: "hi".into(),
            style: DictationStyle::Standard,
            tone: PolishedTone::Neutral,
            context: TargetContext::Generic,
            dictionary: vec![],
            surroundings: None,
        };
        assert!(!build_system_prompt(&base).contains("email"));
        let email = CleanupRequest {
            context: TargetContext::Email,
            ..base
        };
        assert!(build_system_prompt(&email).contains("email"));
    }

    #[test]
    fn polished_prompt_asks_for_a_grammatical_rewrite_in_the_input_language() {
        let req = CleanupRequest {
            raw: "x".into(),
            style: DictationStyle::Standard,
            tone: PolishedTone::Neutral,
            context: TargetContext::Generic,
            dictionary: vec![],
            surroundings: None,
        };
        let p = build_system_prompt(&req).to_lowercase();
        assert!(
            p.contains("grammatic"),
            "should ask for grammatical correctness"
        );
        assert!(
            p.contains("same language"),
            "should keep the speaker's language"
        );
        assert!(
            p.contains("not answer"),
            "must still refuse to answer questions"
        );
    }

    #[test]
    fn polished_prompt_includes_the_selected_tone() {
        let tone_of = |tone: PolishedTone| {
            build_system_prompt(&CleanupRequest {
                raw: "x".into(),
                style: DictationStyle::Standard,
                tone,
                context: TargetContext::Generic,
                dictionary: vec![],
                surroundings: None,
            })
            .to_lowercase()
        };
        assert!(
            !tone_of(PolishedTone::Neutral).contains("tone:"),
            "neutral adds no tone line"
        );
        assert!(tone_of(PolishedTone::Polite).contains("polite"));
        assert!(tone_of(PolishedTone::Friendly).contains("friendly"));
        assert!(tone_of(PolishedTone::Professional).contains("professional"));
    }

    #[test]
    fn surrounding_text_is_offered_as_reference_only() {
        let request = CleanupRequest {
            raw: "deploy the cluster today".into(),
            style: DictationStyle::Standard,
            tone: PolishedTone::Neutral,
            context: TargetContext::Generic,
            dictionary: vec![],
            surroundings: Some("The Kubernetes cluster is ready.".into()),
        };
        let prompt = build_system_prompt(&request);
        assert!(prompt.contains("Kubernetes cluster is ready."));
        assert!(prompt.contains("reference only"));
        assert!(
            prompt.contains("do NOT include it"),
            "the model must not echo the surroundings"
        );
    }

    #[test]
    fn no_surroundings_adds_no_reference_section() {
        let request = CleanupRequest {
            raw: "hi".into(),
            style: DictationStyle::Standard,
            tone: PolishedTone::Neutral,
            context: TargetContext::Generic,
            dictionary: vec![],
            surroundings: None,
        };
        assert!(!build_system_prompt(&request).contains("reference only"));
    }

    #[test]
    fn unavailable_server_falls_back_to_mechanical() {
        // Port 1 is never an Ollama server.
        let cleaner = OllamaCleaner::new(
            "http://127.0.0.1:1",
            "any-model",
            Duration::from_millis(200),
        );
        let request = CleanupRequest {
            raw: "um send it tomorrow".into(),
            style: DictationStyle::Standard,
            tone: PolishedTone::Neutral,
            context: TargetContext::Generic,
            dictionary: vec![],
            surroundings: None,
        };
        assert_eq!(cleaner.clean(&request), "Send it tomorrow.");
    }
}
