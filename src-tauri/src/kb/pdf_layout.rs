//! Heading structure from PDF font sizes.
//!
//! PDFs rarely carry an outline, but their typography does: recipe and chapter
//! titles are set far larger than body text, sub-heads somewhat larger. This
//! module turns a page's text runs (text + font size, from PDFKit) into
//! [`Block`]s: headings with levels, and body paragraphs and list items. It is
//! pure so the rules are tested on synthetic pages; the PDFKit reading lives in
//! [`super::extract`].

use super::extract::{Block, BlockKind, Page};

/// A run of text set in one font size.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Run {
    pub text: String,
    pub size: f32,
}

/// A line at least this many times the body size is a title (recipe, chapter):
/// it starts a new top-level section.
const TITLE_RATIO: f32 = 1.8;
/// A line at least this many times the body size is a sub-heading.
const HEADING_RATIO: f32 = 1.15;
/// Longer lines are body text set large (pull quotes), not headings.
const HEADING_MAX_WORDS: usize = 16;

/// One visual line: its cleaned text and dominant font size.
struct Line {
    text: String,
    size: f32,
}

/// Blocks in reading order (with each page's title moved first), plus the
/// plain text of each page.
pub(crate) fn blocks_from_runs(pages: &[Vec<Run>]) -> (Vec<Block>, Vec<Page>) {
    let lines: Vec<Vec<Line>> = pages.iter().map(|runs| lines_of(runs)).collect();
    let body = body_size(&lines);
    let levels = heading_levels(&lines, body);
    let mut blocks = Vec::new();
    let mut plain = Vec::with_capacity(pages.len());
    for (index, page_lines) in lines.iter().enumerate() {
        let page = Some(index as i64 + 1);
        plain.push(Page {
            page,
            text: page_lines
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        });
        blocks.extend(title_first(page_blocks(page_lines, page, body, &levels)));
    }
    (blocks, plain)
}

fn clean(text: &str) -> String {
    text.replace('\u{FFFC}', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Page numbers and similar bare figures carry no content.
fn is_furniture(text: &str) -> bool {
    text.len() <= 4 && text.chars().all(|c| c.is_ascii_digit())
}

fn lines_of(runs: &[Run]) -> Vec<Line> {
    let mut lines = Vec::new();
    // Pieces of the line being built: (text, size).
    let mut pieces: Vec<(String, f32)> = Vec::new();
    let finish = |pieces: &mut Vec<(String, f32)>, lines: &mut Vec<Line>| {
        let text = clean(&pieces.iter().map(|(t, _)| t.as_str()).collect::<String>());
        // The size most of the line's characters are set in.
        let size = pieces
            .iter()
            .max_by_key(|(t, _)| t.chars().filter(|c| !c.is_whitespace()).count())
            .map_or(0.0, |(_, s)| *s);
        pieces.clear();
        if !text.is_empty() && !is_furniture(&text) {
            lines.push(Line { text, size });
        }
    };
    for run in runs {
        let segments: Vec<&str> = run.text.split(['\n', '\r', '\u{2028}']).collect();
        for (i, segment) in segments.iter().enumerate() {
            if !segment.is_empty() {
                pieces.push((segment.to_string(), run.size));
            }
            if i + 1 < segments.len() {
                finish(&mut pieces, &mut lines);
            }
        }
    }
    finish(&mut pieces, &mut lines);
    lines
}

fn rounded(size: f32) -> i32 {
    (size * 2.0).round() as i32
}

/// The size most of the document's characters are set in.
fn body_size(lines: &[Vec<Line>]) -> f32 {
    let mut chars: std::collections::HashMap<i32, usize> = std::collections::HashMap::new();
    for line in lines.iter().flatten() {
        *chars.entry(rounded(line.size)).or_default() += line.text.chars().count();
    }
    chars
        .into_iter()
        .max_by_key(|&(size, n)| (n, -size))
        .map_or(0.0, |(size, _)| size as f32 / 2.0)
}

fn is_heading_line(line: &Line, body: f32) -> bool {
    body > 0.0
        && line.size >= body * HEADING_RATIO
        && line.text.split_whitespace().count() <= HEADING_MAX_WORDS
        && line.text.chars().any(char::is_alphabetic)
}

/// Level per rounded size: every title-sized line is level 1 (a recipe or
/// chapter starts afresh); smaller heading sizes nest beneath by size rank.
fn heading_levels(lines: &[Vec<Line>], body: f32) -> std::collections::HashMap<i32, u8> {
    let mut sizes: Vec<i32> = lines
        .iter()
        .flatten()
        .filter(|l| is_heading_line(l, body) && l.size < body * TITLE_RATIO)
        .map(|l| rounded(l.size))
        .collect();
    sizes.sort_unstable_by(|a, b| b.cmp(a));
    sizes.dedup();
    let mut levels: std::collections::HashMap<i32, u8> = sizes
        .into_iter()
        .enumerate()
        .map(|(rank, size)| (size, (rank as u8 + 2).min(6)))
        .collect();
    for line in lines.iter().flatten() {
        if is_heading_line(line, body) && line.size >= body * TITLE_RATIO {
            levels.insert(rounded(line.size), 1);
        }
    }
    levels
}

/// Starts a new list item: a bullet or a numbered step.
fn item_marker(text: &str) -> bool {
    if text.starts_with('•') || text.starts_with("- ") {
        return true;
    }
    let digits = text.chars().take_while(char::is_ascii_digit).count();
    digits > 0
        && matches!(text[digits..].chars().next(), Some('.' | ')'))
        && text[digits + 1..].starts_with(' ')
}

fn starts_lowercase(text: &str) -> bool {
    text.chars()
        .next()
        .is_some_and(|c| c.is_lowercase() || c == '(')
}

fn page_blocks(
    lines: &[Line],
    page: Option<i64>,
    body: f32,
    levels: &std::collections::HashMap<i32, u8>,
) -> Vec<Block> {
    let mut blocks: Vec<Block> = Vec::new();
    let mut bullet_pending = false;
    for line in lines {
        let mut text = line.text.clone();
        if is_heading_line(line, body) {
            let level = levels.get(&rounded(line.size)).copied().unwrap_or(2);
            if let Some(Block {
                kind: BlockKind::Heading { level: previous },
                text: previous_text,
                ..
            }) = blocks.last_mut()
            {
                // A heading wrapped onto a second line: titles always, smaller
                // heads when the wrap continues mid-phrase.
                if *previous == level && (level == 1 || starts_lowercase(&text)) {
                    previous_text.push(' ');
                    previous_text.push_str(&text);
                    continue;
                }
            }
            blocks.push(Block {
                page,
                kind: BlockKind::Heading { level },
                text,
            });
            bullet_pending = false;
            continue;
        }
        if text == "•" {
            bullet_pending = true;
            continue;
        }
        if bullet_pending {
            text = format!("• {text}");
            bullet_pending = false;
        } else if let Some(rest) = text.strip_prefix('•') {
            text = format!("• {}", rest.trim_start());
        }
        let continues = match blocks.last() {
            Some(Block {
                kind: BlockKind::Text,
                text: previous,
                ..
            }) if !item_marker(&text) => {
                // Inside a list, only a lowercase wrap continues the item; a
                // capitalised line is a new label ("Curry", "Garnish").
                !item_marker(previous) || starts_lowercase(&text)
            }
            _ => false,
        };
        if continues {
            let last = blocks.last_mut().expect("matched above");
            last.text.push(' ');
            last.text.push_str(&text);
        } else {
            blocks.push(Block {
                page,
                kind: BlockKind::Text,
                text,
            });
        }
    }
    blocks
}

/// Moves a page's title to the front: some layouts print it below the
/// ingredients in reading order, yet everything on the page belongs to it.
fn title_first(mut blocks: Vec<Block>) -> Vec<Block> {
    if let Some(index) = blocks
        .iter()
        .position(|b| b.kind == BlockKind::Heading { level: 1 })
    {
        let title = blocks.remove(index);
        blocks.insert(0, title);
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(text: &str, size: f32) -> Run {
        Run {
            text: text.into(),
            size,
        }
    }
    fn heading(level: u8, text: &str, page: i64) -> Block {
        Block {
            page: Some(page),
            kind: BlockKind::Heading { level },
            text: text.into(),
        }
    }
    fn body(text: &str, page: i64) -> Block {
        Block {
            page: Some(page),
            kind: BlockKind::Text,
            text: text.into(),
        }
    }

    /// Shaped like the Satvic recipe pages the spike printed.
    fn recipe_page() -> Vec<Run> {
        vec![
            run("SABZI\n", 10.0),
            run("LAUKI CURRY\n", 22.0),
            run("INGREDIENTS\n", 11.0),
            run("Vegetables\n", 9.5),
            run("•", 9.5),
            run("2½ cups chopped bottle gourd\n", 9.5),
            run("•", 9.5),
            run("½ cup water\n", 9.5),
            run("METHOD\n", 11.0),
            run(
                "Place the bottle gourd and water in a pot,\ncover with a lid and cook.\n",
                9.5,
            ),
            run("98", 9.0),
        ]
    }

    #[test]
    fn a_recipe_page_becomes_a_title_with_nested_sections_and_list_items() {
        let (blocks, pages) = blocks_from_runs(&[recipe_page()]);
        assert_eq!(
            blocks,
            [
                heading(1, "LAUKI CURRY", 1),
                body("SABZI", 1),
                heading(2, "INGREDIENTS", 1),
                body("Vegetables", 1),
                body("• 2½ cups chopped bottle gourd", 1),
                body("• ½ cup water", 1),
                heading(2, "METHOD", 1),
                body(
                    "Place the bottle gourd and water in a pot, cover with a lid and cook.",
                    1
                ),
            ]
        );
        assert_eq!(pages[0].page, Some(1));
        assert!(pages[0].text.contains("LAUKI CURRY") && pages[0].text.contains("bottle gourd"));
        assert!(!pages[0].text.contains("98"), "page numbers are furniture");
    }

    #[test]
    fn a_title_printed_last_on_its_page_still_heads_it() {
        let page = vec![
            run("INGREDIENTS\n", 11.0),
            run("2 frozen bananas\n", 9.5),
            run("CHOCOLATE SMOOTHIE BOWL\n", 22.0),
            run("BREAKFAST\n", 10.0),
        ];
        let (blocks, _) = blocks_from_runs(&[recipe_page(), page]);
        let second: Vec<&Block> = blocks.iter().filter(|b| b.page == Some(2)).collect();
        assert_eq!(second[0], &heading(1, "CHOCOLATE SMOOTHIE BOWL", 2));
        assert_eq!(second[1], &heading(2, "INGREDIENTS", 2));
    }

    #[test]
    fn heading_levels_follow_size_and_multi_line_headings_merge() {
        let page = vec![
            run("Understanding Digestion\u{FFFC}\n", 26.0),
            run("There are three problems with animal milk.\n", 9.5),
            run("2", 14.0),
            run(") Cows are often\nmistreated & tortured\n", 15.0),
            run("The importance of milk is described here.\n", 9.5),
            run("Can milk adulteration result in\ncancer?\n", 12.0),
            run("The WHO issued an advisory.\n", 9.5),
        ];
        let (blocks, _) = blocks_from_runs(&[page]);
        assert_eq!(
            blocks,
            [
                heading(1, "Understanding Digestion", 1),
                body("There are three problems with animal milk.", 1),
                heading(2, "2) Cows are often mistreated & tortured", 1),
                body("The importance of milk is described here.", 1),
                heading(3, "Can milk adulteration result in cancer?", 1),
                body("The WHO issued an advisory.", 1),
            ]
        );
    }

    #[test]
    fn numbered_steps_and_bullets_are_separate_items() {
        let page = vec![run(
            "1. Soak the nuts overnight.\n2. Blend them with water.\n• Tip: use cold water.\n",
            9.5,
        )];
        let (blocks, _) = blocks_from_runs(&[page]);
        let texts: Vec<&str> = blocks.iter().map(|b| b.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "1. Soak the nuts overnight.",
                "2. Blend them with water.",
                "• Tip: use cold water."
            ]
        );
    }

    #[test]
    fn a_document_set_in_one_size_has_no_headings() {
        let page = vec![run("Line one.\nLine two.\n", 11.0)];
        let (blocks, _) = blocks_from_runs(&[page.clone(), page]);
        assert!(blocks.iter().all(|b| b.kind == BlockKind::Text));
    }
}
