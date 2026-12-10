//! Structure-aware chunking for the Knowledge index.
//!
//! A document's blocks become sections under a heading path ("MAIN COURSE ›
//! LAUKI CURRY"). Each section is split into *parent* passages, which are what
//! the model reads, and each parent into small *child* chunks, which are what
//! search compares against. A child is indexed together with its heading path,
//! so a recipe's steps are found by the recipe's name even though the name is
//! printed once at the top of the page.

use super::extract::{Block, BlockKind, Extracted};

/// Longest parent passage handed to the model, in words.
pub(crate) const PARENT_WORDS: usize = 450;
/// Target child chunk size for search, in words.
pub(crate) const CHILD_WORDS: usize = 150;
/// Words a child repeats from the end of the previous one, so a sentence cut at
/// a boundary is still whole in one of them.
pub(crate) const CHILD_OVERLAP: usize = 30;

/// A passage the model reads, with the children search compares against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Passage {
    pub heading_path: Vec<String>,
    pub page_start: Option<i64>,
    pub page_end: Option<i64>,
    pub text: String,
    pub children: Vec<String>,
}

impl Passage {
    /// The heading path as one line: "MAIN COURSE › LAUKI CURRY".
    pub(crate) fn path_line(&self) -> String {
        self.heading_path.join(" › ")
    }
}

/// The text a child is embedded and keyword-indexed as: document title and
/// heading path first, so both contribute to finding it.
pub(crate) fn index_text(title: &str, path_line: &str, child: &str) -> String {
    if path_line.is_empty() {
        format!("{title}\n{child}")
    } else {
        format!("{title} › {path_line}\n{child}")
    }
}

/// Splits an extracted document into passages. Uses the structural blocks when
/// the extractor provided them, else each page's plain text (one section per
/// page, as before structure existed).
pub(crate) fn passages(extracted: &Extracted) -> Vec<Passage> {
    let (blocks, break_on_page) = if extracted.blocks.is_empty() {
        let pages = extracted
            .pages
            .iter()
            .filter(|p| !p.text.trim().is_empty())
            .map(|p| Block {
                page: p.page,
                kind: BlockKind::Text,
                text: p.text.trim().to_string(),
            })
            .collect();
        (pages, true)
    } else {
        (extracted.blocks.clone(), false)
    };
    sections(&blocks, break_on_page)
        .into_iter()
        .flat_map(split_section)
        .collect()
}

/// Body text under one heading path.
struct Section {
    path: Vec<String>,
    units: Vec<(Option<i64>, String)>,
}

fn sections(blocks: &[Block], break_on_page: bool) -> Vec<Section> {
    let mut out = Vec::new();
    let mut stack: Vec<(u8, String)> = Vec::new();
    let mut running: Option<String> = None;
    let mut current: Option<Section> = None;
    let flush = |current: &mut Option<Section>, out: &mut Vec<Section>| {
        if let Some(section) = current.take() {
            out.push(section);
        }
    };
    for block in blocks {
        let text = block.text.trim();
        if text.is_empty() {
            continue;
        }
        match block.kind {
            BlockKind::Running => {
                // Running headers repeat on every page (often as header and
                // footer); only a change starts a new part of the book.
                if running.as_deref() != Some(text) {
                    flush(&mut current, &mut out);
                    stack.clear();
                    running = Some(text.to_string());
                }
            }
            BlockKind::Heading { level } => {
                flush(&mut current, &mut out);
                stack.retain(|(l, _)| *l < level);
                stack.push((level, text.to_string()));
            }
            BlockKind::Text => {
                let new_page = current
                    .as_ref()
                    .and_then(|s| s.units.last())
                    .is_some_and(|(page, _)| *page != block.page);
                if break_on_page && new_page {
                    flush(&mut current, &mut out);
                }
                current
                    .get_or_insert_with(|| Section {
                        path: running
                            .iter()
                            .cloned()
                            .chain(stack.iter().map(|(_, t)| t.clone()))
                            .collect(),
                        units: Vec::new(),
                    })
                    .units
                    .push((block.page, text.to_string()));
            }
        }
    }
    flush(&mut current, &mut out);
    out
}

/// `text` in consecutive word windows of at most `max` words.
fn windows(text: &str, max: usize) -> Vec<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() <= max {
        return vec![text.to_string()];
    }
    words.chunks(max).map(|w| w.join(" ")).collect()
}

fn word_count(text: &str) -> usize {
    text.split_whitespace().count()
}

/// Greedily packs units into groups of at most `max` words, never splitting a
/// unit (callers pre-split anything longer than `max`).
fn pack<T: Clone>(units: &[(T, String)], max: usize) -> Vec<Vec<(T, String)>> {
    let mut groups: Vec<Vec<(T, String)>> = Vec::new();
    let mut size = 0;
    for unit in units {
        let n = word_count(&unit.1);
        if groups.is_empty() || size + n > max {
            groups.push(Vec::new());
            size = 0;
        }
        groups.last_mut().expect("just pushed").push(unit.clone());
        size += n;
    }
    groups
}

fn split_section(section: Section) -> Vec<Passage> {
    let units: Vec<(Option<i64>, String)> = section
        .units
        .iter()
        .flat_map(|(page, text)| {
            windows(text, PARENT_WORDS)
                .into_iter()
                .map(move |w| (*page, w))
        })
        .collect();
    let mut passages = Vec::new();
    // The tail of the previous child, carried across parents of one section.
    let mut carry = String::new();
    for parent in pack(&units, PARENT_WORDS) {
        let child_units: Vec<((), String)> = parent
            .iter()
            .flat_map(|(_, text)| windows(text, CHILD_WORDS))
            .map(|w| ((), w))
            .collect();
        let mut children = Vec::new();
        for group in pack(&child_units, CHILD_WORDS) {
            let own = group
                .iter()
                .map(|(_, t)| t.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            children.push(if carry.is_empty() {
                own.clone()
            } else {
                format!("{carry} {own}")
            });
            let words: Vec<&str> = own.split_whitespace().collect();
            carry = words[words.len().saturating_sub(CHILD_OVERLAP)..].join(" ");
        }
        passages.push(Passage {
            heading_path: section.path.clone(),
            page_start: parent.first().and_then(|(p, _)| *p),
            page_end: parent.last().and_then(|(p, _)| *p),
            text: parent
                .iter()
                .map(|(_, t)| t.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            children,
        });
    }
    passages
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kb::extract::Page;

    fn heading(page: i64, level: u8, text: &str) -> Block {
        Block {
            page: Some(page),
            kind: BlockKind::Heading { level },
            text: text.into(),
        }
    }
    fn running(page: i64, text: &str) -> Block {
        Block {
            page: Some(page),
            kind: BlockKind::Running,
            text: text.into(),
        }
    }
    fn body(page: i64, text: &str) -> Block {
        Block {
            page: Some(page),
            kind: BlockKind::Text,
            text: text.into(),
        }
    }
    fn doc(blocks: Vec<Block>) -> Extracted {
        Extracted {
            pages: Vec::new(),
            blocks,
            extractor: "text",
            page_count: 0,
        }
    }
    fn words(n: usize, tag: &str) -> String {
        (0..n)
            .map(|i| format!("{tag}{i}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn sections_carry_their_heading_path_and_page() {
        let out = passages(&doc(vec![
            running(52, "MAIN COURSE"),
            heading(52, 1, "LAUKI CURRY"),
            heading(52, 2, "INGREDIENTS"),
            body(52, "2 cups bottle gourd."),
            heading(52, 2, "METHOD"),
            body(52, "Cook for 10 minutes."),
            running(53, "MAIN COURSE"),
            heading(53, 1, "POHA"),
            body(53, "Wash the poha."),
        ]));
        let paths: Vec<String> = out.iter().map(Passage::path_line).collect();
        assert_eq!(
            paths,
            [
                "MAIN COURSE › LAUKI CURRY › INGREDIENTS",
                "MAIN COURSE › LAUKI CURRY › METHOD",
                "MAIN COURSE › POHA"
            ]
        );
        assert_eq!(out[1].text, "Cook for 10 minutes.");
        assert_eq!(out[1].children, ["Cook for 10 minutes."]);
        assert_eq!((out[2].page_start, out[2].page_end), (Some(53), Some(53)));
    }

    #[test]
    fn a_section_continuing_onto_the_next_page_records_the_page_range() {
        let out = passages(&doc(vec![
            heading(10, 1, "Understanding Digestion"),
            body(10, "The stomach does this."),
            body(11, "And then the intestine does that."),
        ]));
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].page_start, out[0].page_end), (Some(10), Some(11)));
        assert_eq!(
            out[0].text,
            "The stomach does this.\nAnd then the intestine does that."
        );
    }

    #[test]
    fn a_deeper_heading_nests_and_a_shallower_one_closes_the_nest() {
        let out = passages(&doc(vec![
            heading(1, 1, "Milk"),
            heading(1, 2, "Adulteration"),
            body(1, "a"),
            heading(1, 1, "Fasting"),
            body(1, "b"),
        ]));
        assert_eq!(out[0].path_line(), "Milk › Adulteration");
        assert_eq!(out[1].path_line(), "Fasting");
    }

    #[test]
    fn a_long_section_splits_into_bounded_parents_and_overlapping_children() {
        let paragraphs: Vec<Block> = (0..6)
            .map(|i| body(1, &words(200, &format!("p{i}w"))))
            .collect();
        let mut blocks = vec![heading(1, 1, "Long")];
        blocks.extend(paragraphs);
        let out = passages(&doc(blocks));
        assert!(out.len() >= 3, "{} parents", out.len());
        for passage in &out {
            assert_eq!(passage.path_line(), "Long");
            assert!(passage.text.split_whitespace().count() <= PARENT_WORDS);
            for child in &passage.children {
                assert!(child.split_whitespace().count() <= CHILD_WORDS + CHILD_OVERLAP);
            }
        }
        // Consecutive children of one parent overlap, so no boundary loses text.
        let children = &out[0].children;
        assert!(children.len() >= 2);
        let tail: Vec<&str> = children[0].split_whitespace().rev().take(5).collect();
        assert!(tail.iter().all(|w| children[1].contains(w)));
        // Every word of the section is in some passage.
        let all: String = out
            .iter()
            .map(|p| p.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(all.contains("p0w0") && all.contains("p5w199"));
    }

    #[test]
    fn a_heading_with_no_body_only_contributes_to_the_path() {
        let out = passages(&doc(vec![
            heading(1, 1, "Recipes"),
            heading(1, 2, "Soups"),
            body(1, "Carrot soup."),
        ]));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].path_line(), "Recipes › Soups");
    }

    #[test]
    fn without_structure_each_page_is_its_own_section() {
        let extracted = Extracted {
            pages: vec![
                Page {
                    page: Some(1),
                    text: "alpha beta\ngamma".into(),
                },
                Page {
                    page: Some(2),
                    text: "delta".into(),
                },
                Page {
                    page: Some(3),
                    text: "   ".into(),
                },
            ],
            blocks: Vec::new(),
            extractor: "text",
            page_count: 3,
        };
        let out = passages(&extracted);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].text, "alpha beta\ngamma");
        assert_eq!((out[1].page_start, out[1].heading_path.len()), (Some(2), 0));
    }

    #[test]
    fn the_index_text_leads_with_title_and_path() {
        assert_eq!(
            index_text(
                "Satvic Food Book 2",
                "MAIN COURSE › DAHI VADA",
                "Steam for 30 mins."
            ),
            "Satvic Food Book 2 › MAIN COURSE › DAHI VADA\nSteam for 30 mins."
        );
        assert_eq!(index_text("Notes", "", "Text."), "Notes\nText.");
    }
}
