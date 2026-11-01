//! Acceptance checks for a Polished (local-LLM) rewrite.
//!
//! Small local models fail in two recognisable ways that the length backstop
//! alone does not catch: they emit the whole transcript twice, and they recite
//! the vocabulary list they were given after the last sentence. Pasting either
//! would put garbage in the user's document, so both are repaired or rejected
//! here and the caller falls back to the deterministic cleaner.

use super::DictionaryEntry;

/// Labels a model puts in front of a recited vocabulary list.
const LIST_LABELS: [&str; 4] = ["custom dictionary", "vocabulary", "dictionary", "glossary"];

/// The rewrite to paste, or `None` when the model output must be discarded.
pub fn accept_rewrite(raw: &str, rewrite: &str, dictionary: &[DictionaryEntry]) -> Option<String> {
    let cleaned = strip_recited_dictionary(rewrite, dictionary);
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || is_doubled(cleaned) || is_doubled_with(raw, cleaned) {
        return None;
    }
    Some(cleaned.to_string())
}

fn tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|token| !token.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// True when the text is one passage written out twice back to back.
fn is_doubled(text: &str) -> bool {
    let words = tokens(text);
    // Short phrases ("no no", "bye bye") are legitimately repeated speech.
    if words.len() < 6 || !words.len().is_multiple_of(2) {
        return false;
    }
    let (first, second) = words.split_at(words.len() / 2);
    first == second
}

/// True when the rewrite is the raw transcript followed by (a version of) itself.
fn is_doubled_with(raw: &str, rewrite: &str) -> bool {
    let raw_words = tokens(raw);
    let out_words = tokens(rewrite);
    if raw_words.len() < 6 || out_words.len() < raw_words.len() * 2 {
        return false;
    }
    // The raw passage appears verbatim at the start and again later.
    let starts_with_raw = out_words.starts_with(&raw_words);
    let repeats = out_words[raw_words.len()..]
        .windows(raw_words.len())
        .any(|window| window == raw_words.as_slice());
    starts_with_raw && repeats
}

/// Removes a vocabulary list the model appended after its answer.
///
/// Conservative on purpose: a list is only removed when every item is a
/// replacement the user actually defined, and it is either introduced by a
/// label or contains at least two entries. A sentence that merely ends with a
/// dictionary word is left alone.
pub fn strip_recited_dictionary(text: &str, dictionary: &[DictionaryEntry]) -> String {
    if dictionary.is_empty() {
        return text.to_string();
    }
    let known: Vec<String> = dictionary
        .iter()
        .map(|entry| entry.replacement.trim().to_lowercase())
        .filter(|word| !word.is_empty())
        .collect();
    // Candidate tail starts: the whole text, each line break, each sentence end.
    let mut starts: Vec<usize> = vec![0];
    starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
    starts.extend(
        text.char_indices()
            .filter(|(_, c)| matches!(c, '.' | '!' | '?'))
            .map(|(i, c)| i + c.len_utf8()),
    );
    starts.sort_unstable();
    starts.dedup();
    for start in starts {
        let tail = text[start..].trim();
        if tail.is_empty() {
            continue;
        }
        if is_recited_list(tail, &known) {
            return text[..start].trim_end().to_string();
        }
    }
    text.to_string()
}

fn is_recited_list(tail: &str, known: &[String]) -> bool {
    let lower = tail.to_lowercase();
    let (labelled, body) = LIST_LABELS
        .iter()
        .find_map(|label| {
            lower
                .strip_prefix(label)
                .map(|rest| rest.trim_start_matches([':', '-', ' ']))
        })
        .map_or((false, lower.as_str()), |rest| (true, rest));
    let items: Vec<&str> = body
        .split([',', ';', '\n', '•', '-'])
        .map(|item| item.trim().trim_end_matches('.'))
        .filter(|item| !item.is_empty())
        .collect();
    !items.is_empty()
        && items
            .iter()
            .all(|item| known.iter().any(|word| word == item))
        && (labelled || items.len() >= 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dictionary(words: &[&str]) -> Vec<DictionaryEntry> {
        words
            .iter()
            .map(|word| DictionaryEntry {
                pattern: word.to_lowercase(),
                replacement: (*word).to_string(),
            })
            .collect()
    }

    #[test]
    fn a_transcript_written_twice_is_rejected() {
        let raw = "send the quarterly report to Priya before the meeting tomorrow";
        let doubled = format!("{raw}. {raw}.");
        assert_eq!(accept_rewrite(raw, &doubled, &[]), None);
    }

    #[test]
    fn raw_followed_by_a_polished_copy_is_rejected() {
        let raw = "send the quarterly report to Priya before the meeting tomorrow";
        let out =
            format!("{raw}\n\nSend the quarterly report to Priya before tomorrow's meeting. {raw}");
        assert_eq!(accept_rewrite(raw, &out, &[]), None);
    }

    #[test]
    fn short_repeated_speech_is_not_mistaken_for_a_doubled_rewrite() {
        assert_eq!(
            accept_rewrite("no no no", "No, no, no.", &[]).as_deref(),
            Some("No, no, no.")
        );
    }

    #[test]
    fn a_genuine_rewrite_passes_through_unchanged() {
        let raw = "um so we should uh ship it friday";
        let out = "We should ship it on Friday.";
        assert_eq!(
            accept_rewrite(raw, out, &dictionary(&["Arya"])).as_deref(),
            Some(out)
        );
    }

    #[test]
    fn a_recited_labelled_vocabulary_list_is_removed() {
        let out =
            "Please deploy Arya to the Kubernetes cluster.\n\nVocabulary: Arya; Kubernetes; Priya";
        let dict = dictionary(&["Arya", "Kubernetes", "Priya"]);
        assert_eq!(
            accept_rewrite("deploy arya", out, &dict).as_deref(),
            Some("Please deploy Arya to the Kubernetes cluster.")
        );
    }

    #[test]
    fn a_bare_recited_list_on_the_same_line_is_removed() {
        let out = "Ship it today. Arya, Kubernetes, Priya";
        let dict = dictionary(&["Arya", "Kubernetes", "Priya"]);
        assert_eq!(strip_recited_dictionary(out, &dict), "Ship it today.");
    }

    #[test]
    fn a_sentence_that_merely_ends_in_a_dictionary_word_is_kept() {
        let out = "I think we should ask Priya";
        let dict = dictionary(&["Arya", "Priya"]);
        assert_eq!(strip_recited_dictionary(out, &dict), out);
    }

    #[test]
    fn a_trailing_list_containing_words_the_user_never_defined_is_kept() {
        let out = "We use these tools. Arya, Docker, Terraform";
        let dict = dictionary(&["Arya"]);
        assert_eq!(strip_recited_dictionary(out, &dict), out);
    }

    #[test]
    fn an_empty_result_after_stripping_is_rejected() {
        let dict = dictionary(&["Arya", "Priya"]);
        assert_eq!(accept_rewrite("arya priya", "Arya, Priya", &dict), None);
    }
}
