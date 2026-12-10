//! Per-statement grounding check for Knowledge answers.
//!
//! A statement is the text a citation group closes: everything since the
//! previous group on the same line. A statement survives only when every key in
//! its group names a passage the model was given. Uncited sentences are removed
//! (the rest of the answer is kept, and the reader is told), instead of one
//! stray sentence discarding a whole, otherwise grounded answer. Headings,
//! short labels, lead-in lines, table headers and notes about what the sources
//! do *not* cover are structure, not claims, and pass without a citation.

use std::collections::BTreeSet;

/// Widest range a citation like `[D1–D9]` may span; anything wider is treated
/// as malformed rather than expanded into dozens of sources.
const MAX_RANGE: u32 = 20;
/// Longest line that still counts as a lead-in ("Here is what the books say:").
const LEAD_IN_MAX_WORDS: usize = 12;
/// Longest unpunctuated line that counts as a label ("**Breakfast**").
const LABEL_MAX_WORDS: usize = 4;

/// The outcome of checking one answer.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Checked {
    /// The answer with unsupported statements removed and citation groups
    /// normalized to `[D1][D2]`. Empty when nothing grounded remains.
    pub text: String,
    /// Source numbers (the `n` of `Dn`) cited by the surviving statements.
    pub used: BTreeSet<u32>,
    /// Whether any statement was removed.
    pub removed: bool,
}

/// Checks `answer` against `sources` passages numbered `D1..=Dsources`.
pub(crate) fn check(answer: &str, sources: u32) -> Checked {
    let lines: Vec<&str> = answer.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut used = BTreeSet::new();
    let mut removed = false;
    for (i, line) in lines.iter().enumerate() {
        let previous = i.checked_sub(1).map(|p| lines[p]);
        let next = lines.get(i + 1).copied();
        match check_line(line, previous, next, sources) {
            LineOutcome::Keep(text, keys) => {
                used.extend(keys);
                out.push(text);
            }
            LineOutcome::Drop => removed = true,
            LineOutcome::Trimmed(text, keys) => {
                used.extend(keys);
                out.push(text);
                removed = true;
            }
        }
    }
    let text = if used.is_empty() {
        String::new()
    } else {
        tidy(drop_empty_sections(out))
    };
    Checked {
        text,
        used,
        removed,
    }
}

enum LineOutcome {
    Keep(String, Vec<u32>),
    Trimmed(String, Vec<u32>),
    Drop,
}

enum Piece<'a> {
    Text(&'a str),
    Cite(Vec<u32>),
}

fn check_line(line: &str, previous: Option<&str>, next: Option<&str>, sources: u32) -> LineOutcome {
    let pieces = merge_adjacent_cites(split_pieces(line));
    let has_cite = pieces.iter().any(|p| matches!(p, Piece::Cite(_)));
    if !has_cite {
        return if is_structure(line, previous, next) {
            LineOutcome::Keep(line.to_string(), Vec::new())
        } else {
            LineOutcome::Drop
        };
    }
    if is_table_row(line) {
        // A row is one unit: trimming cells would break the table.
        let mut keys = Vec::new();
        for piece in &pieces {
            if let Piece::Cite(group) = piece {
                if !group.iter().all(|&k| (1..=sources).contains(&k)) {
                    return LineOutcome::Drop;
                }
                keys.extend(group);
            }
        }
        return LineOutcome::Keep(render(&pieces), keys);
    }

    let mut kept = String::new();
    let mut keys = Vec::new();
    let mut trimmed = false;
    let mut pending = String::new();
    let mut iter = pieces.into_iter().peekable();
    while let Some(piece) = iter.next() {
        match piece {
            Piece::Text(text) => pending.push_str(text),
            Piece::Cite(group) => {
                // Punctuation right after the group closes the same statement.
                let mut closing = String::new();
                if let Some(Piece::Text(after)) = iter.peek_mut() {
                    let split = after
                        .find(|c: char| !matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')'))
                        .unwrap_or(after.len());
                    closing.push_str(&after[..split]);
                    *after = &after[split..];
                }
                if group.iter().all(|&k| (1..=sources).contains(&k)) {
                    kept.push_str(&pending);
                    kept.push_str(&render_group(&group));
                    kept.push_str(&closing);
                    keys.extend(group);
                } else {
                    trimmed = true;
                }
                pending.clear();
            }
        }
    }
    if pending.chars().any(char::is_alphanumeric) {
        if is_gap_note(&pending) {
            kept.push_str(&pending);
        } else {
            trimmed = true;
        }
    }
    let kept = kept.trim_end().to_string();
    if keys.is_empty() {
        LineOutcome::Drop
    } else if trimmed {
        LineOutcome::Trimmed(kept, keys)
    } else {
        LineOutcome::Keep(kept, keys)
    }
}

/// Splits a line into text and parsed citation groups. A bracket that does not
/// parse as a citation stays text (and so counts as uncited).
fn split_pieces(line: &str) -> Vec<Piece<'_>> {
    let mut pieces = Vec::new();
    let mut text_start = 0;
    let mut i = 0;
    while let Some(offset) = line[i..].find('[') {
        let at = i + offset;
        if let Some((len, group)) = parse_group(&line[at..]) {
            if at > text_start {
                pieces.push(Piece::Text(&line[text_start..at]));
            }
            pieces.push(Piece::Cite(group));
            text_start = at + len;
            i = text_start;
        } else {
            i = at + 1;
        }
    }
    if text_start < line.len() {
        pieces.push(Piece::Text(&line[text_start..]));
    }
    pieces
}

/// `[D1] [D2]` is one group, so the statement before it is closed once.
fn merge_adjacent_cites(pieces: Vec<Piece<'_>>) -> Vec<Piece<'_>> {
    let mut out: Vec<Piece<'_>> = Vec::with_capacity(pieces.len());
    let mut iter = pieces.into_iter().peekable();
    while let Some(piece) = iter.next() {
        match piece {
            Piece::Cite(group) => {
                if let Some(Piece::Cite(last)) = out.last_mut() {
                    last.extend(group);
                } else {
                    out.push(Piece::Cite(group));
                }
            }
            Piece::Text(text)
                if text.trim().is_empty()
                    && matches!(out.last(), Some(Piece::Cite(_)))
                    && matches!(iter.peek(), Some(Piece::Cite(_))) => {}
            other => out.push(other),
        }
    }
    out
}

/// Parses `[D1]`, `[D1, D2]`, `[D1; D3]`, `[D1 and D2]`, `[D1–D3]`, `[D2 - 4]`
/// at the start of `s`, returning its byte length and source numbers.
fn parse_group(s: &str) -> Option<(usize, Vec<u32>)> {
    let mut rest = s.strip_prefix('[')?.trim_start();
    let (first, after) = key(rest.strip_prefix('D')?)?;
    rest = after;
    let mut keys = vec![first];
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix(']') {
            let mut seen = BTreeSet::new();
            keys.retain(|k| seen.insert(*k));
            return Some((s.len() - after.len(), keys));
        }
        let (is_range, after) = if let Some(a) = rest.strip_prefix(',').or(rest.strip_prefix(';')) {
            (false, a)
        } else if let Some(a) = rest.strip_prefix("and ") {
            (false, a)
        } else if let Some(a) = ['-', '–', '—'].iter().find_map(|d| rest.strip_prefix(*d)) {
            (true, a)
        } else {
            return None;
        };
        let after = after.trim_start();
        let (n, after) = key(after.strip_prefix('D').unwrap_or(after))?;
        rest = after;
        if is_range {
            let start = *keys.last()?;
            if n < start || n - start > MAX_RANGE {
                return None;
            }
            keys.extend(start + 1..=n);
        } else {
            keys.push(n);
        }
    }
}

fn key(s: &str) -> Option<(u32, &str)> {
    let digits = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let n = s[..digits].parse().ok()?;
    Some((n, &s[digits..]))
}

fn render_group(group: &[u32]) -> String {
    group.iter().map(|k| format!("[D{k}]")).collect()
}

fn render(pieces: &[Piece<'_>]) -> String {
    pieces
        .iter()
        .map(|p| match p {
            Piece::Text(t) => (*t).to_string(),
            Piece::Cite(g) => render_group(g),
        })
        .collect()
}

fn is_heading(line: &str) -> bool {
    let t = line.trim_start();
    let hashes = t.bytes().take_while(|c| *c == b'#').count();
    (1..=6).contains(&hashes)
        && t.as_bytes()
            .get(hashes)
            .is_some_and(u8::is_ascii_whitespace)
}

fn is_table_row(line: &str) -> bool {
    let t = line.trim();
    t.len() > 1 && t.starts_with('|') && t.ends_with('|')
}

fn is_table_rule(line: &str) -> bool {
    is_table_row(line)
        && line.contains('-')
        && line
            .trim()
            .chars()
            .all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

fn is_structure(line: &str, previous: Option<&str>, next: Option<&str>) -> bool {
    let t = line.trim();
    if t.is_empty() || is_heading(t) || is_table_rule(t) {
        return true;
    }
    if is_table_row(t) {
        // Only a header row (directly above the rule) is structure.
        return !previous.is_some_and(is_table_row) && next.is_some_and(is_table_rule);
    }
    let words = t.split_whitespace().count();
    (t.ends_with(':') && words <= LEAD_IN_MAX_WORDS)
        || (words <= LABEL_MAX_WORDS && !t.contains(['.', '!', '?']))
        || is_gap_note(t)
}

/// "The passages do not say how long to soak them." — honesty about a gap is
/// not a claim needing a source.
fn is_gap_note(text: &str) -> bool {
    let t = format!(" {} ", text.to_lowercase());
    let about_sources = ["passage", "source", "document", "book", "provided"]
        .iter()
        .any(|w| t.contains(w));
    let negated = [" not ", "n't ", " no ", " neither ", " nor ", " none "]
        .iter()
        .any(|w| t.contains(w));
    about_sources && negated
}

/// Removes headings left with nothing beneath them.
fn drop_empty_sections(lines: Vec<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(lines.len());
    for (i, line) in lines.iter().enumerate() {
        if is_heading(line) {
            let has_body = lines[i + 1..]
                .iter()
                .take_while(|l| !is_heading(l))
                .any(|l| !l.trim().is_empty());
            if !has_body {
                continue;
            }
        }
        out.push(line.clone());
    }
    out
}

/// Collapses blank-line runs left by removals and trims the ends.
fn tidy(lines: Vec<String>) -> String {
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    for line in lines {
        if line.trim().is_empty() && out.last().is_none_or(|l| l.trim().is_empty()) {
            continue;
        }
        out.push(line);
    }
    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_parse_in_every_accepted_shape_and_reject_malformed_ones() {
        assert_eq!(parse_group("[D3] x"), Some((4, vec![3])));
        assert_eq!(parse_group("[D1, D2]"), Some((8, vec![1, 2])));
        assert_eq!(parse_group("[D2–D4]").map(|g| g.1), Some(vec![2, 3, 4]));
        assert_eq!(parse_group("[D2 - 3]").map(|g| g.1), Some(vec![2, 3]));
        assert_eq!(parse_group("[D1 and D3]").map(|g| g.1), Some(vec![1, 3]));
        assert_eq!(parse_group("[D1, D1]").map(|g| g.1), Some(vec![1]));
        for bad in [
            "[D]", "[D1", "[1]", "[D1, x]", "[D5-D2]", "[D1-D40]", "[see D1]",
        ] {
            assert_eq!(parse_group(bad), None, "{bad}");
        }
    }

    #[test]
    fn nothing_cited_means_nothing_kept() {
        let checked = check("## Plan\nJust advice.", 3);
        assert!(checked.text.is_empty());
        assert!(checked.used.is_empty());
    }
}
