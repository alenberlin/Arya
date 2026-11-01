//! Removes whisper's non-speech annotations ("[BLANK_AUDIO]", "(music)",
//! "♪ … ♪") from dictation transcripts.
//!
//! whisper emits these for silence, noise and music. Dictation strips them
//! instead of suppressing non-speech tokens at decode time, which would also
//! stop whisper from writing symbols the user dictates (":", "/", "@", "+").
//! The rules are deliberately narrow so real dictated text is never deleted.

/// Sounds whisper describes inside `(...)` or `*...*`; a span is removed only
/// when its whole content is one of these, optionally after [`ADJECTIVES`].
pub const DESCRIPTORS: &[&str] = &[
    "music",
    "applause",
    "laughter",
    "laughs",
    "laughing",
    "silence",
    "noise",
    "inaudible",
    "clicking",
    "typing",
    "coughing",
    "coughs",
    "breathing",
    "sighs",
    "sighing",
    "static",
    "wind",
    "beep",
    "beeping",
];

/// Words whisper puts before a descriptor ("upbeat music"); at most two.
pub const ADJECTIVES: &[&str] = &[
    "soft",
    "upbeat",
    "light",
    "dramatic",
    "gentle",
    "keyboard",
    "indistinct",
    "background",
];

/// Returns `text` without whisper's non-speech annotations.
///
/// Removes, until none is left: `[...]` spans of letters, spaces, `_` and
/// `-` (not glued to a preceding word, a preceding kept bracket span, or a
/// following `(`); `(...)` and `*...*` spans whose content is exactly a
/// [`DESCRIPTORS`] word with at most two leading [`ADJECTIVES`] (not glued to
/// a preceding word); and music-note spans (`♪ … ♪`, or a lone note).
///
/// Text without a removable span is returned byte-for-byte unchanged. After a
/// removal only the seams are tidied (spaces collapse to one, no space before
/// `, . ! ? ; :`) and the result is trimmed; a result without any letter or
/// digit becomes empty.
pub fn strip_non_speech_annotations(text: &str) -> String {
    let mut text = text.to_string();
    let mut removed = false;
    // One span at a time: removing a span can expose another ("[Music](music)").
    while let Some((start, end)) = leftmost_annotation(&text) {
        text = remove_span(&text, start, end);
        removed = true;
    }
    if !removed {
        return text;
    }
    let text = text.trim();
    if text.chars().any(char::is_alphanumeric) {
        text.to_string()
    } else {
        String::new()
    }
}

const NOTES: [char; 4] = ['♪', '♫', '♬', '♩'];

/// The byte range of the leftmost removable span, if any.
fn leftmost_annotation(text: &str) -> Option<(usize, usize)> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let end_of = |index: usize| chars[index].0 + chars[index].1.len_utf8();
    let glued_to_word = |index: usize| index > 0 && chars[index - 1].1.is_alphanumeric();
    let mut spans = Vec::new();

    for (open, &(_, c)) in chars.iter().enumerate() {
        let closer = match c {
            '[' => ']',
            '(' => ')',
            _ => continue,
        };
        let Some(close) = closing_index(&chars, open, c, closer) else {
            continue;
        };
        let content = &text[end_of(open)..chars[close].0];
        let removable = if c == '[' {
            is_bracket_label(content)
                && !glued_to_word(open)
                && !(open > 0 && closes_span(&chars, open - 1))
                && chars.get(close + 1).map(|&(_, next)| next) != Some('(')
        } else {
            is_descriptor_phrase(content) && !glued_to_word(open)
        };
        if removable {
            spans.push((chars[open].0, end_of(close)));
        }
    }

    let stars: Vec<usize> = (0..chars.len()).filter(|&i| chars[i].1 == '*').collect();
    for pair in stars.chunks_exact(2) {
        let (open, close) = (pair[0], pair[1]);
        if !glued_to_word(open) && is_descriptor_phrase(&text[end_of(open)..chars[close].0]) {
            spans.push((chars[open].0, end_of(close)));
        }
    }

    let notes: Vec<usize> = (0..chars.len())
        .filter(|&i| NOTES.contains(&chars[i].1))
        .collect();
    for pair in notes.chunks(2) {
        // An unpaired final note is removed on its own.
        let close = *pair.last().expect("chunks are non-empty");
        spans.push((chars[pair[0]].0, end_of(close)));
    }

    spans.into_iter().min_by_key(|&(start, _)| start)
}

/// The index of the closer for the opener at `open`, unless another opener
/// comes first (that inner span is considered on its own).
fn closing_index(
    chars: &[(usize, char)],
    open: usize,
    opener: char,
    closer: char,
) -> Option<usize> {
    for (index, &(_, c)) in chars.iter().enumerate().skip(open + 1) {
        if c == closer {
            return Some(index);
        }
        if c == opener {
            return None;
        }
    }
    None
}

/// Whether the `]` or `)` at `index` closes a bracket span still in the text.
/// Removable spans to its left are removed first, so such a span is a kept one.
fn closes_span(chars: &[(usize, char)], index: usize) -> bool {
    let (opener, closer) = match chars[index].1 {
        ']' => ('[', ']'),
        ')' => ('(', ')'),
        _ => return false,
    };
    let mut depth = 0usize;
    for &(_, c) in chars[..index].iter().rev() {
        if c == closer {
            depth += 1;
        } else if c == opener {
            if depth == 0 {
                return true;
            }
            depth -= 1;
        }
    }
    false
}

/// whisper's bracket tags: "BLANK_AUDIO", "Music", " Silence ", "no-speech".
fn is_bracket_label(content: &str) -> bool {
    content.chars().any(char::is_alphabetic)
        && content
            .chars()
            .all(|c| c.is_alphabetic() || c == ' ' || c == '_' || c == '-')
}

fn is_descriptor_phrase(content: &str) -> bool {
    let content = content.trim().to_lowercase();
    let words: Vec<&str> = content.split_whitespace().collect();
    let Some((descriptor, adjectives)) = words.split_last() else {
        return false;
    };
    DESCRIPTORS.contains(descriptor)
        && adjectives.len() <= 2
        && adjectives.iter().all(|word| ADJECTIVES.contains(word))
}

/// Removes `text[start..end]`, collapsing the whitespace around the seam to
/// one space, or to none before closing punctuation.
fn remove_span(text: &str, start: usize, end: usize) -> String {
    let before = &text[..start];
    let after = &text[end..];
    let left = before.trim_end();
    let right = after.trim_start();
    let had_space = left.len() < before.len() || right.len() < after.len();
    let joiner = if had_space && !right.starts_with([',', '.', '!', '?', ';', ':']) {
        " "
    } else {
        ""
    };
    format!("{left}{joiner}{right}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const REMOVED: &[(&str, &str)] = &[
        ("[BLANK_AUDIO]", ""),
        ("[MUSIC]", ""),
        ("[ Silence ]", ""),
        ("(music)", ""),
        ("(upbeat music)", ""),
        ("(applause)", ""),
        ("*sighs*", ""),
        ("♪ la la ♪", ""),
        ("[BLANK_AUDIO] Hello there. (music)", "Hello there."),
        ("[BLANK_AUDIO].", ""),
        ("(music) .", ""),
        ("♪ ♪ -", ""),
        ("[BLANK_AUDIO][BLANK_AUDIO]", ""),
        ("[Music](music)", ""),
        ("Hello [Music] , there", "Hello, there"),
        ("*laughs* *important*", "*important*"),
        ("(Soft Background Music) okay", "okay"),
        ("Hello ♪ unpaired", "Hello unpaired"),
        ("Hello (music)there", "Hello there"),
    ];

    const KEPT: &[&str] = &[
        "items[i]",
        "arr[0]",
        "[1]",
        "[]",
        "- [ ] todo",
        "[docs](https://x.com)",
        "(I love music)",
        "(no music)",
        "(see section 3)",
        "call me (maybe) later",
        "play(music)",
        "2 * 3 * 4",
        "*important*",
        "(very soft gentle music)",
        "(music",
        "[Music",
        "word*sighs*",
    ];

    /// VAL-ANN-005: none of `[ ( * ♪ ♫ ♬ ♩` means nothing to remove.
    const IDENTITY: &[&str] = &[
        "a ? b : c",
        "x , y",
        "Note : this",
        "3:30",
        "3 : 30",
        "src/main.rs",
        "C++",
        "a@b.com",
        "x = y + 1",
        "He said \"hi\" and it's fine",
        "https://a.b/c?d=e",
        "double  space",
        " leading and trailing ",
        "a\tb",
        "",
        "   ",
        "closing ] and ) only",
    ];

    #[test]
    fn whisper_annotations_are_removed() {
        for (input, expected) in REMOVED {
            assert_eq!(
                strip_non_speech_annotations(input),
                *expected,
                "input {input:?}"
            );
        }
    }

    #[test]
    fn ordinary_brackets_parentheses_and_asterisks_are_kept() {
        for input in KEPT {
            assert_eq!(
                strip_non_speech_annotations(input),
                *input,
                "input {input:?}"
            );
        }
    }

    #[test]
    fn annotation_free_text_is_returned_byte_for_byte() {
        for input in IDENTITY {
            assert_eq!(
                strip_non_speech_annotations(input),
                *input,
                "input {input:?}"
            );
        }
    }

    #[test]
    fn stripping_is_idempotent() {
        let inputs = REMOVED
            .iter()
            .map(|(input, _)| *input)
            .chain(KEPT.iter().copied())
            .chain(IDENTITY.iter().copied());
        for input in inputs {
            let once = strip_non_speech_annotations(input);
            assert_eq!(strip_non_speech_annotations(&once), once, "input {input:?}");
        }
    }

    #[test]
    fn a_generated_corpus_without_annotation_openers_is_unchanged() {
        const PIECES: &[&str] = &[
            "hello",
            "World",
            "it's",
            "3:30",
            "42",
            " ",
            "  ",
            "\t",
            "\n",
            ",",
            ".",
            "!",
            "?",
            ";",
            ":",
            "-",
            "_",
            "/",
            "\\",
            "+",
            "=",
            "@",
            "#",
            "\"",
            "'",
            "]",
            ")",
            "{",
            "}",
            "<",
            ">",
            "日本語",
            "你好",
            "😀",
            "👍🏽",
            "é",
            "ß",
            "C++",
            "a@b.com",
        ];
        // A fixed-seed xorshift keeps the corpus reproducible without a new crate.
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..5_000 {
            let len = (next() % 12) as usize;
            let input: String = (0..len)
                .map(|_| PIECES[(next() % PIECES.len() as u64) as usize])
                .collect();
            assert_eq!(
                strip_non_speech_annotations(&input),
                input,
                "input {input:?}"
            );
        }
    }
}
