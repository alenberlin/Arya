//! On-device text extraction for Knowledge Base documents.
//!
//! Every branch runs locally — no network, no cloud service. PDF text is
//! recovered per page (so each chunk keeps a citable page number); Office and
//! tabular formats are flattened to text. Images and scanned PDFs are handled by
//! the OCR path in [`super::ocr`]. A single unreadable file never fails the whole
//! ingest: the caller records the error on that document and moves on.

use std::io::{Cursor, Read};

/// Hard decoding budgets; failures retain the original document for retry.
pub const MAX_TEXT_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_PAGES: usize = 1000;
const MAX_EXPANDED_BYTES: u64 = 32 * 1024 * 1024;
const MAX_CELLS: usize = 200_000;

/// Validate a decoder result before it is chunked, embedded, or returned over IPC.
pub fn validate_extracted(extracted: &Extracted) -> crate::error::AryaResult<()> {
    if extracted.pages.len() > MAX_PAGES || extracted.page_count > MAX_PAGES as i64 {
        return Err("document exceeds the 1000-page limit".into());
    }
    if extracted
        .pages
        .iter()
        .map(|p| p.text.len())
        .chain(extracted.blocks.iter().map(|b| b.text.len()))
        .try_fold(0_usize, |n, len| n.checked_add(len))
        .is_none_or(|n| n > MAX_TEXT_BYTES)
    {
        return Err("extracted text exceeds the 8 MiB limit".into());
    }
    Ok(())
}

/// Reject compressed containers before any member is inflated.
fn validate_archive(bytes: &[u8]) -> crate::error::AryaResult<()> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).map_err(crate::error::AryaError::from_display)?;
    if archive.len() > 4096 {
        return Err("archive exceeds the 4096-entry limit".into());
    }
    let mut expanded = 0_u64;
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(crate::error::AryaError::from_display)?;
        expanded = expanded
            .checked_add(entry.size())
            .ok_or("archive size overflow")?;
        if expanded > MAX_EXPANDED_BYTES {
            return Err("archive expands beyond the 32 MiB limit".into());
        }
    }
    Ok(())
}

/// One unit of extracted text with its source page when known (PDF); `None` for
/// formats without page structure.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct Page {
    pub page: Option<i64>,
    pub text: String,
}

/// What a block of extracted text is, structurally.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum BlockKind {
    /// A heading; level 1 is the outermost.
    Heading { level: u8 },
    /// A running header repeated across pages ("MAIN COURSE"): the section a
    /// page belongs to, outermost in its heading path.
    Running,
    /// Body text: a paragraph, list item or table row.
    Text,
}

/// One structural unit of a document, in reading order.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Block {
    pub page: Option<i64>,
    #[serde(flatten)]
    pub kind: BlockKind,
    pub text: String,
}

/// The result of extracting a document: its pages plus how the text was
/// recovered (surfaced to the user as a badge) and the page count. `blocks`
/// carries structure when the format provides it; when empty, chunking falls
/// back to the plain page text.
#[derive(Debug, serde::Serialize)]
pub struct Extracted {
    pub pages: Vec<Page>,
    pub blocks: Vec<Block>,
    pub extractor: &'static str,
    pub page_count: i64,
}

impl Extracted {
    /// Total non-whitespace characters recovered — used to decide whether a PDF
    /// is text-bearing or needs the OCR fallback.
    pub fn text_len(&self) -> usize {
        self.pages
            .iter()
            .map(|p| p.text.split_whitespace().map(str::len).sum::<usize>())
            .sum()
    }
}

/// One page/None-page unit built from plain text.
fn single(text: String) -> Extracted {
    Extracted {
        pages: vec![Page { page: None, text }],
        blocks: Vec::new(),
        extractor: "text",
        page_count: 1,
    }
}

fn decode_utf8(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Extensions this text path understands (lowercase, no dot). Images are handled
/// by the OCR path instead.
pub fn is_text_ext(ext: &str) -> bool {
    matches!(
        ext,
        "pdf"
            | "docx"
            | "xlsx"
            | "xlsm"
            | "xls"
            | "csv"
            | "tsv"
            | "txt"
            | "md"
            | "markdown"
            | "text"
            | "log"
            | "html"
            | "htm"
            | "json"
    )
}

/// Extract text from `bytes` according to `ext` (lowercase, no leading dot).
pub fn extract(ext: &str, bytes: &[u8]) -> crate::error::AryaResult<Extracted> {
    crate::filestage::validate_size(bytes.len() as u64)?;
    if matches!(ext, "docx" | "xlsx" | "xlsm") {
        validate_archive(bytes)?;
    }
    let result = match ext {
        "pdf" => extract_pdf(bytes),
        "docx" => extract_docx(bytes),
        "xlsx" | "xlsm" | "xls" => extract_spreadsheet(bytes),
        "csv" => Ok(single(extract_delimited(bytes, b','))),
        "tsv" => Ok(single(extract_delimited(bytes, b'\t'))),
        "html" | "htm" => Ok(single(strip_html(&decode_utf8(bytes)))),
        "txt" | "md" | "markdown" | "text" | "log" | "json" => Ok(single(decode_utf8(bytes))),
        other => Err(crate::error::AryaError::message(format!(
            "unsupported file type: .{other}"
        ))),
    }?;
    validate_extracted(&result)?;
    Ok(result)
}

/// PDF text with heading structure (PDFKit, from font sizes) when available,
/// else plain per-page text. A page with no extractable text yields an empty
/// string, so the caller can route a scan to OCR.
fn extract_pdf(bytes: &[u8]) -> crate::error::AryaResult<Extracted> {
    #[cfg(target_os = "macos")]
    if let Ok(runs) = pdfkit_runs(bytes) {
        let (blocks, pages) = super::pdf_layout::blocks_from_runs(&runs);
        let extracted = Extracted {
            page_count: pages.len() as i64,
            pages,
            blocks,
            extractor: "text",
        };
        if extracted.text_len() > 0 {
            return Ok(extracted);
        }
    }
    extract_pdf_plain(bytes)
}

/// Each page's text runs with their font sizes, read with PDFKit (the engine
/// behind Preview). Runs inside the isolated extraction worker.
#[cfg(target_os = "macos")]
fn pdfkit_runs(bytes: &[u8]) -> crate::error::AryaResult<Vec<Vec<super::pdf_layout::Run>>> {
    use objc2::AnyThread;
    use objc2_app_kit::{NSFont, NSFontAttributeName};
    use objc2_foundation::{NSData, NSRange};
    use objc2_pdf_kit::PDFDocument;

    let data = NSData::with_bytes(bytes);
    // SAFETY: `data` is a valid NSData; PDFKit copies what it needs.
    let document = unsafe { PDFDocument::initWithData(PDFDocument::alloc(), &data) }
        .ok_or("could not read PDF")?;
    // SAFETY: plain getters on a live document.
    let count = unsafe { document.pageCount() };
    if count > MAX_PAGES {
        return Err("document exceeds the 1000-page limit".into());
    }
    let mut pages = Vec::with_capacity(count);
    for index in 0..count {
        let runs = objc2::rc::autoreleasepool(|_| {
            let mut runs = Vec::new();
            // SAFETY: `index` < pageCount.
            let Some(text) = (unsafe { document.pageAtIndex(index) })
                .and_then(|page| unsafe { page.attributedString() })
            else {
                return runs;
            };
            let string = text.string();
            let length = text.length();
            let mut at = 0;
            while at < length {
                let mut range = NSRange::new(0, 0);
                // SAFETY: `at` < length and `range` is a valid out-pointer.
                let font = unsafe {
                    text.attribute_atIndex_effectiveRange(NSFontAttributeName, at, &mut range)
                };
                if range.length == 0 {
                    break;
                }
                let size = font
                    .and_then(|f| f.downcast::<NSFont>().ok())
                    .map_or(0.0, |f| f.pointSize() as f32);
                runs.push(super::pdf_layout::Run {
                    text: string.substringWithRange(range).to_string(),
                    size,
                });
                at = range.location + range.length;
            }
            runs
        });
        pages.push(runs);
    }
    Ok(pages)
}

/// Per-page PDF text via `pdf-extract` (pure Rust, no external binary): the
/// fallback when PDFKit cannot read a file.
fn extract_pdf_plain(bytes: &[u8]) -> crate::error::AryaResult<Extracted> {
    let pages = pdf_extract::extract_text_from_mem_by_pages(bytes)
        .map_err(|e| format!("could not read PDF: {e}"))?;
    let page_count = pages.len() as i64;
    let pages = pages
        .into_iter()
        .enumerate()
        .map(|(i, text)| Page {
            page: Some((i + 1) as i64),
            text,
        })
        .collect();
    Ok(Extracted {
        pages,
        blocks: Vec::new(),
        extractor: "text",
        page_count,
    })
}

/// DOCX text: unzip and pull the runs out of `word/document.xml`. Paragraphs
/// become newlines so chunk boundaries land on real breaks.
fn extract_docx(bytes: &[u8]) -> crate::error::AryaResult<Extracted> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| format!("not a valid .docx: {e}"))?;
    let mut xml = String::new();
    archive
        .by_name("word/document.xml")
        .map_err(|e| format!("missing word/document.xml: {e}"))?
        .take(MAX_EXPANDED_BYTES + 1)
        .read_to_string(&mut xml)
        .map_err(crate::error::AryaError::from_display)?;
    if xml.len() as u64 > MAX_EXPANDED_BYTES {
        return Err("DOCX XML exceeds the decompression limit".into());
    }
    Ok(single(docx_xml_to_text(&xml)?))
}

fn docx_xml_to_text(xml: &str) -> crate::error::AryaResult<String> {
    use quick_xml::events::Event;
    use quick_xml::reader::Reader;

    let mut reader = Reader::from_str(xml);
    reader.config_mut().check_comments = true;
    let mut out = String::new();
    let mut in_text = false;
    let mut depth = 0_usize;
    let mut saw_root = false;
    loop {
        match reader
            .read_event()
            .map_err(crate::error::AryaError::from_display)?
        {
            Event::Start(e) => {
                if depth == 0 && saw_root {
                    return Err("DOCX XML has multiple roots".into());
                }
                saw_root = true;
                depth += 1;
                if e.name().as_ref() == b"w:t" {
                    in_text = true;
                }
            }
            Event::End(e) => {
                depth = depth
                    .checked_sub(1)
                    .ok_or("DOCX XML has an unmatched end tag")?;
                match e.name().as_ref() {
                    b"w:t" => in_text = false,
                    b"w:p" => out.push('\n'),
                    _ => {}
                }
            }
            Event::Empty(e) => {
                if depth == 0 {
                    if saw_root {
                        return Err("DOCX XML has multiple roots".into());
                    }
                    saw_root = true;
                }
                match e.name().as_ref() {
                    b"w:br" | b"w:cr" => out.push('\n'),
                    b"w:tab" => out.push('\t'),
                    _ => {}
                }
            }
            Event::Text(text) => {
                let decoded = text
                    .xml10_content()
                    .map_err(crate::error::AryaError::from_display)?;
                if depth == 0 && !decoded.trim().is_empty() {
                    return Err("DOCX XML contains text outside its root".into());
                }
                if in_text {
                    out.push_str(&decoded);
                }
            }
            Event::CData(text) if in_text => {
                out.push_str(
                    &text
                        .xml10_content()
                        .map_err(crate::error::AryaError::from_display)?,
                );
            }
            Event::GeneralRef(reference) => {
                let decoded = if let Some(character) = reference
                    .resolve_char_ref()
                    .map_err(crate::error::AryaError::from_display)?
                {
                    character.to_string()
                } else {
                    let name = reference
                        .decode()
                        .map_err(crate::error::AryaError::from_display)?;
                    quick_xml::escape::resolve_xml_entity(&name)
                        .ok_or("DOCX XML contains an unknown entity")?
                        .to_string()
                };
                if in_text {
                    out.push_str(&decoded);
                }
            }
            Event::DocType(_) => return Err("DOCX XML document types are not supported".into()),
            Event::Eof => {
                if depth != 0 || !saw_root {
                    return Err("DOCX XML is incomplete".into());
                }
                break;
            }
            _ => {}
        }
        if out.len() > MAX_TEXT_BYTES {
            return Err("extracted text exceeds the 8 MiB limit".into());
        }
    }
    Ok(out)
}

/// Spreadsheet text via `calamine`: every sheet's cells joined row by row, so a
/// table stays queryable as "col | col | col" lines.
fn extract_spreadsheet(bytes: &[u8]) -> crate::error::AryaResult<Extracted> {
    use calamine::Reader;

    // Cursor over the borrow reads directly — no full-file copy for the parser.
    let mut wb = calamine::open_workbook_auto_from_rs(Cursor::new(bytes))
        .map_err(|e| format!("could not read spreadsheet: {e}"))?;
    let mut text = String::new();
    if wb.sheet_names().len() > 100 {
        return Err("spreadsheet exceeds the 100-sheet limit".into());
    }
    let mut cells_read = 0_usize;
    for name in wb.sheet_names() {
        let range = wb
            .worksheet_range(&name)
            .map_err(crate::error::AryaError::from_display)?;
        cells_read =
            cells_read.saturating_add(range.get_size().0.saturating_mul(range.get_size().1));
        if cells_read > MAX_CELLS {
            return Err("spreadsheet exceeds the 200000-cell limit".into());
        }
        if range.is_empty() {
            continue;
        }
        text.push_str(&format!("# {name}\n"));
        for row in range.rows() {
            let cells: Vec<String> = row.iter().map(|c| c.to_string()).collect();
            if cells.iter().any(|c| !c.trim().is_empty()) {
                text.push_str(&cells.join(" | "));
                text.push('\n');
            }
        }
        text.push('\n');
        if text.len() > MAX_TEXT_BYTES {
            return Err("spreadsheet text exceeds the 8 MiB limit".into());
        }
    }
    Ok(single(text))
}

/// CSV/TSV: each row flattened to "field | field | field". Headers are kept as
/// the first row so column names stay searchable.
fn extract_delimited(bytes: &[u8], delimiter: u8) -> String {
    let mut rdr = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .delimiter(delimiter)
        .from_reader(Cursor::new(bytes));
    let mut out = String::new();
    for record in rdr.records().flatten() {
        let joined = record.iter().collect::<Vec<_>>().join(" | ");
        if !joined.trim().is_empty() {
            out.push_str(&joined);
            out.push('\n');
        }
    }
    out
}

/// Strip HTML to text: drop `<script>`/`<style>` blocks whole, remove remaining
/// tags, and decode the handful of entities that matter. Script/style bodies are
/// skipped by jumping straight to their literal closing tag, so a raw `<` inside
/// JS (`if (a < b)`) can't confuse the parser. All slicing happens at ASCII byte
/// offsets (`<`, `>`, and the ASCII closing tag), so it is UTF-8-safe.
fn strip_html(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    loop {
        let Some(lt) = rest.find('<') else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..lt]);
        let after = &rest[lt + 1..];
        let closing = after.starts_with('/');
        let name: String = after
            .trim_start_matches('/')
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != '/' && *c != '>')
            .collect::<String>()
            .to_ascii_lowercase();

        // A <script>/<style> element: skip its whole body by seeking the literal
        // closing tag rather than treating inner `<`/`>` as markup.
        if !closing && (name == "script" || name == "style") {
            let close = format!("</{name}");
            if let Some(pos) = find_ci_ascii(after, &close) {
                if let Some(gt) = after[pos..].find('>') {
                    out.push(' ');
                    rest = &after[pos + gt + 1..];
                    continue;
                }
            }
            out.push(' ');
            break; // unterminated block: drop the rest
        }

        // Ordinary tag: skip to its closing '>'.
        let Some(gt) = after.find('>') else {
            break;
        };
        out.push(' ');
        rest = &after[gt + 1..];
    }
    decode_entities(&out)
}

/// Case-insensitive ASCII substring search returning the byte offset in
/// `haystack`. `needle` must be ASCII (used only for closing tags like
/// `</script`), which guarantees the offset lands on a char boundary.
fn find_ci_ascii(haystack: &str, needle: &str) -> Option<usize> {
    let (hb, nb) = (haystack.as_bytes(), needle.as_bytes());
    if nb.is_empty() || hb.len() < nb.len() {
        return None;
    }
    (0..=hb.len() - nb.len()).find(|&i| hb[i..i + nb.len()].eq_ignore_ascii_case(nb))
}

fn decode_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_compression_bombs_before_inflating_members() {
        use std::io::Write;
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        archive
            .start_file(
                "word/document.xml",
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated),
            )
            .unwrap();
        let chunk = [b' '; 8192];
        for _ in 0..(MAX_EXPANDED_BYTES / chunk.len() as u64 + 1) {
            archive.write_all(&chunk).unwrap();
        }
        let bytes = archive.finish().unwrap().into_inner();
        assert!(bytes.len() < 100_000);
        assert!(extract("docx", &bytes)
            .unwrap_err()
            .to_string()
            .contains("32 MiB"));
    }

    #[test]
    fn extraction_budgets_reject_excess_pages_and_text() {
        let mut doc = single("text".into());
        doc.page_count = MAX_PAGES as i64 + 1;
        assert!(validate_extracted(&doc).is_err());
        doc.page_count = 1;
        doc.pages[0].text = "x".repeat(MAX_TEXT_BYTES + 1);
        assert!(validate_extracted(&doc).is_err());
        assert!(extract("pdf", b"not a PDF").is_err());
    }

    /// End to end through PDFKit on a committed two-recipe fixture: titles and
    /// sub-heads are recovered from font sizes, page numbers are dropped, and
    /// the chunker files each step under its recipe.
    #[cfg(target_os = "macos")]
    #[test]
    fn pdf_headings_are_recovered_from_font_sizes() {
        let extracted = extract("pdf", include_bytes!("fixtures/recipes.pdf")).unwrap();
        assert_eq!(extracted.page_count, 2);
        let headings: Vec<(u8, &str)> = extracted
            .blocks
            .iter()
            .filter_map(|b| match b.kind {
                BlockKind::Heading { level } => Some((level, b.text.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            headings,
            [
                (1, "CARROT CUMIN SOUP"),
                (2, "INGREDIENTS"),
                (2, "METHOD"),
                (1, "SATVIC KULFI"),
                (2, "PRE-PREPARATION"),
                (2, "METHOD"),
            ]
        );
        assert!(!extracted.pages[0].text.lines().any(|l| l.trim() == "12"));
        let passages = super::super::chunk::passages(&extracted);
        let soak = passages
            .iter()
            .find(|p| p.text.contains("Soak the cashews"))
            .expect("pre-preparation passage");
        assert_eq!(soak.path_line(), "SATVIC KULFI › PRE-PREPARATION");
        assert_eq!(soak.page_start, Some(2));
        let simmer = passages
            .iter()
            .find(|p| p.text.contains("Simmer the carrots"))
            .expect("method passage");
        assert_eq!(simmer.path_line(), "CARROT CUMIN SOUP › METHOD");
        assert!(simmer.text.contains("serve warm."));
    }

    #[test]
    fn dispatches_plain_text_formats() {
        let e = extract("md", b"# Title\nbody text").unwrap();
        assert_eq!(e.extractor, "text");
        assert!(e.pages[0].text.contains("body text"));
        assert!(
            extract("png", b"x").is_err(),
            "images are not a text format"
        );
    }

    #[test]
    fn csv_flattens_rows_with_headers() {
        let out = extract_delimited(b"name,age\nAda,36\nGrace,45\n", b',');
        assert!(out.contains("name | age"));
        assert!(out.contains("Ada | 36"));
        assert!(out.contains("Grace | 45"));
    }

    #[test]
    fn tsv_uses_tab_delimiter() {
        let out = extract_delimited(b"a\tb\n1\t2\n", b'\t');
        assert!(out.contains("a | b"));
        assert!(out.contains("1 | 2"));
    }

    fn docx_fixture(xml: &str) -> Vec<u8> {
        use std::io::Write;
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        archive
            .start_file(
                "word/document.xml",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        archive.write_all(xml.as_bytes()).unwrap();
        archive.finish().unwrap().into_inner()
    }

    #[test]
    fn review_docx_entities_and_malformed_xml() {
        let bytes = docx_fixture("<w:document><w:p><w:r><w:t>Tom &amp; Jerry &#x1F600; &lt;3</w:t></w:r></w:p></w:document>");
        let extracted = extract("docx", &bytes).unwrap();
        assert!(extracted.pages[0].text.contains("Tom & Jerry 😀 <3"));
        for xml in [
            "<w:document><w:t>partial</wrong>",
            "<w:document><w:t>truncated",
            "<w:document><w:t>&unknown;</w:t></w:document>",
        ] {
            assert!(
                extract("docx", &docx_fixture(xml)).is_err(),
                "invalid XML must not publish partial text"
            );
        }
    }

    #[test]
    fn docx_xml_keeps_run_text_and_paragraph_breaks() {
        let xml = r#"<w:document><w:body>
            <w:p><w:r><w:t>Hello</w:t></w:r><w:r><w:t xml:space="preserve"> world</w:t></w:r></w:p>
            <w:p><w:r><w:t>Second line</w:t></w:r></w:p>
        </w:body></w:document>"#;
        let text = docx_xml_to_text(xml).unwrap();
        assert!(text.contains("Hello world"), "runs joined: {text:?}");
        assert!(text.contains("Second line"));
        assert!(text.contains('\n'), "paragraphs become newlines");
    }

    #[test]
    fn strip_html_removes_tags_scripts_and_decodes_entities() {
        let html = "<html><head><style>.a{color:red}</style></head>\
            <body><script>var x = 1 < 2;</script>\
            <p>Tom &amp; Jerry &lt;3</p></body></html>";
        let text = strip_html(html);
        assert!(text.contains("Tom & Jerry <3"), "got: {text:?}");
        assert!(!text.contains("color:red"), "style dropped");
        assert!(!text.contains("var x"), "script dropped");
    }

    #[test]
    fn strip_html_is_utf8_safe_with_multibyte_before_tags() {
        // A multibyte char before a script block must not misalign slicing.
        let html = "café <script>junk</script> déjà <b>vu</b>";
        let text = strip_html(html);
        assert!(text.contains("café"));
        assert!(text.contains("déjà"));
        assert!(text.contains("vu"));
        assert!(!text.contains("junk"));
    }

    #[test]
    fn text_len_counts_non_whitespace() {
        let e = single("  hello   world  ".to_string());
        assert_eq!(e.text_len(), 10); // "hello" + "world"
    }
}
