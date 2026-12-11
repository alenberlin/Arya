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
    // Structured formats carry their text twice (pages and blocks), so each
    // representation is held to the budget on its own.
    let within_budget = |mut lens: Box<dyn Iterator<Item = usize> + '_>| {
        lens.try_fold(0_usize, |n, len| n.checked_add(len))
            .is_some_and(|n| n <= MAX_TEXT_BYTES)
    };
    if !within_budget(Box::new(extracted.pages.iter().map(|p| p.text.len())))
        || !within_budget(Box::new(extracted.blocks.iter().map(|b| b.text.len())))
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

/// A document without pages whose structure is known: its blocks, plus the
/// whole text as one unpaged page for the length checks.
fn structured(blocks: Vec<Block>) -> Extracted {
    let text = blocks
        .iter()
        .map(|b| b.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    Extracted {
        pages: vec![Page { page: None, text }],
        blocks,
        extractor: "text",
        page_count: 1,
    }
}

fn block(kind: BlockKind, text: String) -> Block {
    Block {
        page: None,
        kind,
        text,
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
            | "epub"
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
    if matches!(ext, "docx" | "epub" | "xlsx" | "xlsm") {
        validate_archive(bytes).map_err(|e| {
            crate::error::AryaError::message(format!(
                "this .{ext} file is damaged or is not really a .{ext} ({e})"
            ))
        })?;
    }
    let result = match ext {
        "pdf" => extract_pdf(bytes),
        "docx" => extract_docx(bytes),
        "epub" => extract_epub(bytes),
        "xlsx" | "xlsm" | "xls" => extract_spreadsheet(bytes),
        "csv" => Ok(single(extract_delimited(bytes, b','))),
        "tsv" => Ok(single(extract_delimited(bytes, b'\t'))),
        "html" | "htm" => Ok(structured(html_blocks(&decode_utf8(bytes)))),
        "md" | "markdown" => Ok(structured(markdown_blocks(&decode_utf8(bytes)))),
        "txt" | "text" | "log" | "json" => Ok(single(decode_utf8(bytes))),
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

/// DOCX text: unzip and pull the runs out of `word/document.xml`, one block per
/// paragraph, with Title and Heading styles as headings.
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
    Ok(structured(docx_blocks(&xml)?))
}

/// Heading level for a DOCX paragraph style id. Title sits above Heading 1, so
/// a document that uses both keeps the title in every heading path.
fn docx_style_level(style: &str) -> Option<u8> {
    let style = style.to_ascii_lowercase();
    if style == "title" {
        return Some(1);
    }
    let n: u8 = style.strip_prefix("heading")?.trim().parse().ok()?;
    (1..=9).contains(&n).then_some(n + 1)
}

fn docx_blocks(xml: &str) -> crate::error::AryaResult<Vec<Block>> {
    use quick_xml::events::Event;
    use quick_xml::reader::Reader;

    let mut reader = Reader::from_str(xml);
    reader.config_mut().check_comments = true;
    let mut blocks = Vec::new();
    let mut paragraph = String::new();
    let mut level: Option<u8> = None;
    let mut total = 0_usize;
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
                match e.name().as_ref() {
                    b"w:t" => in_text = true,
                    b"w:p" => {
                        paragraph.clear();
                        level = None;
                    }
                    _ => {}
                }
            }
            Event::End(e) => {
                depth = depth
                    .checked_sub(1)
                    .ok_or("DOCX XML has an unmatched end tag")?;
                match e.name().as_ref() {
                    b"w:t" => in_text = false,
                    b"w:p" => {
                        let text = paragraph.split_whitespace().collect::<Vec<_>>().join(" ");
                        paragraph.clear();
                        if !text.is_empty() {
                            total += text.len();
                            let kind = level
                                .take()
                                .map_or(BlockKind::Text, |level| BlockKind::Heading { level });
                            blocks.push(block(kind, text));
                        }
                    }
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
                    b"w:br" | b"w:cr" | b"w:tab" => paragraph.push(' '),
                    b"w:pStyle" => {
                        if let Some(style) = xml_attr(&e, "val")? {
                            level = docx_style_level(&style);
                        }
                    }
                    b"w:outlineLvl" => {
                        // Outline level 0 is Heading 1; 9 means body text.
                        if let Some(n) = xml_attr(&e, "val")?.and_then(|v| v.parse::<u8>().ok()) {
                            level = (n < 9).then_some(n + 2);
                        }
                    }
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
                    paragraph.push_str(&decoded);
                }
            }
            Event::CData(text) if in_text => {
                paragraph.push_str(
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
                    paragraph.push_str(&decoded);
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
        if total.saturating_add(paragraph.len()) > MAX_TEXT_BYTES {
            return Err("extracted text exceeds the 8 MiB limit".into());
        }
    }
    Ok(blocks)
}

/// An attribute's value by local name (`w:val` → `val`), entities resolved.
fn xml_attr(
    element: &quick_xml::events::BytesStart<'_>,
    name: &str,
) -> crate::error::AryaResult<Option<String>> {
    for attr in element.attributes().with_checks(false) {
        let attr = attr.map_err(crate::error::AryaError::from_display)?;
        if attr.key.local_name().as_ref() == name.as_bytes() {
            let value = attr
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .map_err(crate::error::AryaError::from_display)?;
            return Ok(Some(value.into_owned()));
        }
    }
    Ok(None)
}

/// Calls `visit` with every element's start tag, in document order.
fn xml_elements(
    xml: &str,
    mut visit: impl FnMut(&quick_xml::events::BytesStart<'_>) -> crate::error::AryaResult<()>,
) -> crate::error::AryaResult<()> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::reader::Reader::from_str(xml);
    loop {
        match reader
            .read_event()
            .map_err(crate::error::AryaError::from_display)?
        {
            Event::Start(e) | Event::Empty(e) => visit(&e)?,
            Event::Eof => return Ok(()),
            _ => {}
        }
    }
}

type ZipReader<'a> = zip::ZipArchive<Cursor<&'a [u8]>>;

/// One archive member as text, charged against the shared decompression
/// `budget` so many members cannot add up past the limit.
fn read_member(
    archive: &mut ZipReader<'_>,
    name: &str,
    budget: &mut u64,
) -> crate::error::AryaResult<String> {
    let mut raw = Vec::new();
    archive
        .by_name(name)
        .map_err(|e| format!("missing {name}: {e}"))?
        .take(*budget + 1)
        .read_to_end(&mut raw)
        .map_err(crate::error::AryaError::from_display)?;
    let len = raw.len() as u64;
    if len > *budget {
        return Err("archive expands beyond the 32 MiB limit".into());
    }
    *budget -= len;
    Ok(String::from_utf8_lossy(&raw).into_owned())
}

/// EPUB text: the package named by `META-INF/container.xml`, then each XHTML
/// chapter of its spine in reading order, with HTML headings as headings.
fn extract_epub(bytes: &[u8]) -> crate::error::AryaResult<Extracted> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| format!("not a valid .epub: {e}"))?;
    let mut budget = MAX_EXPANDED_BYTES;
    let container = read_member(&mut archive, "META-INF/container.xml", &mut budget)?;
    let mut package_path = None;
    xml_elements(&container, |e| {
        if package_path.is_none() && e.local_name().as_ref() == b"rootfile" {
            package_path = xml_attr(e, "full-path")?;
        }
        Ok(())
    })?;
    let package_path = package_path.ok_or("this EPUB names no package document")?;
    let package = read_member(&mut archive, &package_path, &mut budget)?;
    let base = package_path.rsplit_once('/').map_or("", |(dir, _)| dir);
    let EpubPackage { chapters, toc } = epub_package(&package)?;
    if chapters.is_empty() {
        return Err("this EPUB lists no chapters".into());
    }
    let titles = toc
        .map(|toc| epub_toc_titles(&mut archive, base, &toc, &mut budget))
        .unwrap_or_default();
    let mut blocks = Vec::new();
    for href in chapters {
        let path = resolve_href(base, &href);
        // A chapter the package lists but the archive lacks is skipped rather
        // than failing the whole book.
        if archive.index_for_name(&path).is_none() {
            continue;
        }
        let mut chapter = html_blocks(&read_member(&mut archive, &path, &mut budget)?);
        // EPUBs have no pages, so headings are a passage's only location. Many
        // style chapter titles as plain paragraphs; the table of contents
        // still names the chapter.
        let has_heading = chapter
            .iter()
            .any(|b| matches!(b.kind, BlockKind::Heading { .. }));
        if let (false, Some(title)) = (has_heading, titles.get(&path)) {
            chapter.insert(0, block(BlockKind::Heading { level: 1 }, title.clone()));
        }
        blocks.extend(chapter);
    }
    Ok(structured(blocks))
}

/// An EPUB table of contents: the EPUB 3 navigation document or the EPUB 2
/// NCX, as a manifest href.
enum EpubToc {
    Nav(String),
    Ncx(String),
}

/// What the package document says about reading order and contents.
struct EpubPackage {
    /// Linear XHTML chapters, as manifest hrefs in spine order.
    chapters: Vec<String>,
    toc: Option<EpubToc>,
}

/// Each chapter's title from the table of contents, keyed by archive path;
/// the first entry pointing into a chapter names it. Best effort: a missing
/// or damaged table of contents yields no titles rather than failing the book.
fn epub_toc_titles(
    archive: &mut ZipReader<'_>,
    base: &str,
    toc: &EpubToc,
    budget: &mut u64,
) -> std::collections::HashMap<String, String> {
    let (href, ncx) = match toc {
        EpubToc::Nav(href) => (href, false),
        EpubToc::Ncx(href) => (href, true),
    };
    let path = resolve_href(base, href);
    let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
    read_member(archive, &path, budget)
        .and_then(|xml| toc_entries(&xml, ncx))
        .map(|entries| {
            let mut titles = std::collections::HashMap::new();
            for (target, title) in entries {
                titles.entry(resolve_href(dir, &target)).or_insert(title);
            }
            titles
        })
        .unwrap_or_default()
}

/// `(href, title)` pairs in document order: the links of a navigation
/// document's `epub:type="toc"` nav, or an NCX's navPoint labels and targets.
fn toc_entries(xml: &str, ncx: bool) -> crate::error::AryaResult<Vec<(String, String)>> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::reader::Reader::from_str(xml);
    let mut entries = Vec::new();
    let mut in_toc_nav = false;
    // The text being collected: a nav link's (with its href) or an NCX label's.
    let mut link: Option<(String, String)> = None;
    let mut label: Option<String> = None;
    let mut last_label = String::new();
    let tidy = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    loop {
        let event = reader
            .read_event()
            .map_err(crate::error::AryaError::from_display)?;
        let text = match &event {
            Event::Text(text) => Some(
                text.xml10_content()
                    .map_err(crate::error::AryaError::from_display)?
                    .into_owned(),
            ),
            Event::GeneralRef(reference) => {
                let name = reference
                    .decode()
                    .map_err(crate::error::AryaError::from_display)?;
                reference
                    .resolve_char_ref()
                    .map_err(crate::error::AryaError::from_display)?
                    .or_else(|| {
                        quick_xml::escape::resolve_xml_entity(&name).and_then(|s| s.chars().next())
                    })
                    .or_else(|| entity(&name))
                    .map(String::from)
            }
            _ => None,
        };
        if let Some(text) = text {
            if let Some((_, title)) = link.as_mut() {
                title.push_str(&text);
            } else if let Some(title) = label.as_mut() {
                title.push_str(&text);
            }
            continue;
        }
        match event {
            Event::Start(e) | Event::Empty(e) => match e.local_name().as_ref() {
                b"nav" if !ncx => {
                    in_toc_nav = xml_attr(&e, "type")?
                        .is_some_and(|t| t.split_whitespace().any(|t| t == "toc"));
                }
                b"a" if in_toc_nav => {
                    link = xml_attr(&e, "href")?.map(|href| (href, String::new()));
                }
                b"navLabel" if ncx => label = Some(String::new()),
                b"content" if ncx => {
                    if let Some(src) = xml_attr(&e, "src")? {
                        entries.push((src, std::mem::take(&mut last_label)));
                    }
                }
                _ => {}
            },
            Event::End(e) => match e.local_name().as_ref() {
                b"nav" => in_toc_nav = false,
                b"a" => {
                    if let Some((href, title)) = link.take() {
                        entries.push((href, tidy(&title)));
                    }
                }
                b"navLabel" => last_label = tidy(&label.take().unwrap_or_default()),
                _ => {}
            },
            Event::Eof => break,
            _ => {}
        }
    }
    entries.retain(|(_, title)| !title.is_empty());
    Ok(entries)
}

/// The package's chapters and table of contents.
fn epub_package(package: &str) -> crate::error::AryaResult<EpubPackage> {
    let mut manifest = std::collections::HashMap::new();
    let mut spine = Vec::new();
    let mut nav = None;
    let mut ncx_id = None;
    xml_elements(package, |e| {
        match e.local_name().as_ref() {
            b"item" => {
                if let (Some(id), Some(href)) = (xml_attr(e, "id")?, xml_attr(e, "href")?) {
                    let media = xml_attr(e, "media-type")?.unwrap_or_default();
                    let properties = xml_attr(e, "properties")?.unwrap_or_default();
                    if nav.is_none() && properties.split_whitespace().any(|p| p == "nav") {
                        nav = Some(href.clone());
                    }
                    manifest.insert(id, (href, media));
                }
            }
            b"spine" => ncx_id = xml_attr(e, "toc")?,
            b"itemref" => {
                let linear = xml_attr(e, "linear")?.is_none_or(|v| v != "no");
                if let (Some(idref), true) = (xml_attr(e, "idref")?, linear) {
                    spine.push(idref);
                }
            }
            _ => {}
        }
        Ok(())
    })?;
    let chapters = spine
        .iter()
        .filter_map(|id| manifest.get(id))
        .filter(|(_, media)| matches!(media.as_str(), "application/xhtml+xml" | "text/html"))
        .map(|(href, _)| href.clone())
        .collect();
    let ncx = ncx_id
        .and_then(|id| manifest.get(&id))
        .or_else(|| {
            manifest
                .values()
                .find(|(_, media)| media == "application/x-dtbncx+xml")
        })
        .map(|(href, _)| href.clone());
    // The EPUB 3 navigation document is the richer source when both exist.
    let toc = nav.map(EpubToc::Nav).or(ncx.map(EpubToc::Ncx));
    Ok(EpubPackage { chapters, toc })
}

/// The archive path of `href` (percent-encoded, relative to the package
/// directory `base`), without its fragment. `..` never climbs above the root.
fn resolve_href(base: &str, href: &str) -> String {
    let href = href.split('#').next().unwrap_or_default();
    let href = percent_decode(href);
    let mut parts: Vec<&str> = if href.starts_with('/') {
        Vec::new()
    } else {
        base.split('/').filter(|p| !p.is_empty()).collect()
    };
    for part in href.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Markdown as blocks: ATX (`## Title`) and setext (underlined) headings, and
/// paragraphs split at blank lines. Fenced code is kept as text, never read as
/// headings.
fn markdown_blocks(text: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut paragraph: Vec<&str> = Vec::new();
    // The marker (``` or ~~~) of the fenced code block being read, if any.
    let mut fence: Option<&str> = None;
    let flush = |paragraph: &mut Vec<&str>, blocks: &mut Vec<Block>| {
        if !paragraph.is_empty() {
            blocks.push(block(BlockKind::Text, paragraph.join("\n")));
            paragraph.clear();
        }
    };
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(marker) = fence {
            if trimmed.starts_with(marker) {
                fence = None;
                flush(&mut paragraph, &mut blocks);
            } else if !trimmed.is_empty() {
                paragraph.push(line.trim_end());
            }
            continue;
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            flush(&mut paragraph, &mut blocks);
            fence = Some(&trimmed[..3]);
        } else if trimmed.is_empty() {
            flush(&mut paragraph, &mut blocks);
        } else if let Some((level, title)) = atx_heading(trimmed) {
            flush(&mut paragraph, &mut blocks);
            if !title.is_empty() {
                blocks.push(block(BlockKind::Heading { level }, title.to_string()));
            }
        } else if let (Some(level), [title]) = (setext_level(trimmed), paragraph.as_slice()) {
            blocks.push(block(BlockKind::Heading { level }, title.to_string()));
            paragraph.clear();
        } else if paragraph.is_empty() && is_thematic_break(trimmed) {
            // A horizontal rule carries no text.
        } else {
            paragraph.push(trimmed);
        }
    }
    flush(&mut paragraph, &mut blocks);
    blocks
}

fn atx_heading(line: &str) -> Option<(u8, &str)> {
    let hashes = line.bytes().take_while(|b| *b == b'#').count();
    let rest = &line[hashes..];
    if !(1..=6).contains(&hashes) || !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
        return None;
    }
    let title = rest.trim();
    let unclosed = title.trim_end_matches('#');
    let title = if unclosed.is_empty() || unclosed.ends_with([' ', '\t']) {
        unclosed.trim_end()
    } else {
        title
    };
    Some((hashes as u8, title))
}

fn setext_level(line: &str) -> Option<u8> {
    if line.bytes().all(|b| b == b'=') {
        Some(1)
    } else if line.len() >= 2 && line.bytes().all(|b| b == b'-') {
        Some(2)
    } else {
        None
    }
}

fn is_thematic_break(line: &str) -> bool {
    let marks: String = line.chars().filter(|c| !c.is_whitespace()).collect();
    marks.len() >= 3
        && ["-", "*", "_"]
            .iter()
            .any(|m| marks.chars().all(|c| c.to_string() == *m))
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

/// HTML as blocks: `<h1>`–`<h6>` become headings and block elements
/// (paragraphs, list items, table rows…) end a text block. `<script>`,
/// `<style>` and `<title>` bodies are skipped by jumping straight to their
/// literal closing tag, so a raw `<` inside JS (`if (a < b)`) can't confuse the
/// parser. All slicing happens at ASCII byte offsets, so it is UTF-8-safe.
fn html_blocks(html: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut buf = String::new();
    let mut heading: Option<u8> = None;
    let flush = |buf: &mut String, heading: Option<u8>, blocks: &mut Vec<Block>| {
        let text = decode_entities(buf)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        buf.clear();
        if !text.is_empty() {
            let kind = heading.map_or(BlockKind::Text, |level| BlockKind::Heading { level });
            blocks.push(block(kind, text));
        }
    };
    let mut rest = html;
    loop {
        let Some(lt) = rest.find('<') else {
            buf.push_str(rest);
            break;
        };
        buf.push_str(&rest[..lt]);
        let after = &rest[lt + 1..];
        if let Some(comment) = after.strip_prefix("!--") {
            match comment.find("-->") {
                Some(end) => {
                    rest = &comment[end + 3..];
                    continue;
                }
                None => break,
            }
        }
        let closing = after.starts_with('/');
        let name: String = after
            .trim_start_matches('/')
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != '/' && *c != '>')
            .collect::<String>()
            .to_ascii_lowercase();

        if !closing && matches!(name.as_str(), "script" | "style" | "title") {
            let close = format!("</{name}");
            if let Some(gt) = find_ci_ascii(after, &close)
                .and_then(|pos| after[pos..].find('>').map(|gt| pos + gt))
            {
                buf.push(' ');
                rest = &after[gt + 1..];
                continue;
            }
            if name != "title" {
                break; // unterminated script or style: drop the rest
            }
        }

        let Some(gt) = after.find('>') else {
            break;
        };
        rest = &after[gt + 1..];
        let level = name
            .strip_prefix('h')
            .and_then(|n| n.parse::<u8>().ok())
            .filter(|n| (1..=6).contains(n));
        if let Some(level) = level {
            flush(&mut buf, heading, &mut blocks);
            heading = (!closing).then_some(level);
        } else if heading.is_none() && is_html_block(&name) {
            flush(&mut buf, None, &mut blocks);
        } else if !is_html_inline(&name) {
            buf.push(' ');
        }
    }
    flush(&mut buf, heading, &mut blocks);
    blocks
}

/// Phrasing elements that can sit mid-word (a drop cap, partial emphasis), so
/// their tags must not insert a space.
fn is_html_inline(name: &str) -> bool {
    matches!(
        name,
        "a" | "abbr"
            | "b"
            | "bdi"
            | "bdo"
            | "big"
            | "cite"
            | "code"
            | "data"
            | "dfn"
            | "em"
            | "font"
            | "i"
            | "kbd"
            | "mark"
            | "q"
            | "s"
            | "samp"
            | "small"
            | "span"
            | "strong"
            | "sub"
            | "sup"
            | "time"
            | "u"
            | "var"
    )
}

/// Elements whose boundaries end a paragraph of text.
fn is_html_block(name: &str) -> bool {
    matches!(
        name,
        "p" | "div"
            | "br"
            | "li"
            | "ul"
            | "ol"
            | "dl"
            | "dt"
            | "dd"
            | "tr"
            | "table"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "nav"
            | "aside"
            | "main"
            | "body"
            | "blockquote"
            | "pre"
            | "hr"
            | "figure"
            | "figcaption"
    )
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

/// Decodes character references in one pass (so `&amp;lt;` stays `&lt;`):
/// numeric ones and the named ones common in books. Anything else is kept
/// verbatim.
fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let decoded = after
            .char_indices()
            .take(12)
            .find(|(_, c)| *c == ';')
            .and_then(|(end, _)| entity(&after[..end]).map(|c| (c, end)));
        match decoded {
            Some((c, end)) => {
                out.push(c);
                rest = &after[end + 1..];
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn entity(name: &str) -> Option<char> {
    if let Some(number) = name.strip_prefix('#') {
        let code = match number.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => number.parse().ok()?,
        };
        return char::from_u32(code).filter(|c| *c != '\0');
    }
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "mdash" => '—',
        "ndash" => '–',
        "hellip" => '…',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "laquo" => '«',
        "raquo" => '»',
        "bull" => '•',
        "middot" => '·',
        "deg" => '°',
        "times" => '×',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        _ => return None,
    })
}

#[cfg(test)]
mod tests {

    #[test]
    fn corrupt_pdf_epub_and_docx_files_fail_with_a_message_naming_the_problem() {
        let garbage = b"\x00\x01 this is not a real document \xff\xfe".repeat(20);
        let err = extract("pdf", &garbage).expect_err("pdf").to_string();
        assert!(err.starts_with("could not read PDF"), "{err}");
        for ext in ["epub", "docx"] {
            let err = extract(ext, &garbage).expect_err(ext).to_string();
            assert!(
                err.starts_with(&format!("this .{ext} file is damaged")),
                "{err}"
            );
        }
        // A truncated archive is as unreadable as garbage.
        let err = extract("epub", b"PK\x03\x04truncated").expect_err("truncated epub");
        assert!(err.to_string().contains("damaged"), "{err}");
    }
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
        let text = structured(docx_blocks(xml).unwrap()).pages.remove(0).text;
        assert!(text.contains("Hello world"), "runs joined: {text:?}");
        assert!(text.contains("Second line"));
        assert!(text.contains('\n'), "paragraphs become newlines");
    }

    fn strip_html(html: &str) -> String {
        structured(html_blocks(html)).pages.remove(0).text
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

    fn kinds(extracted: &Extracted) -> Vec<(Option<u8>, String)> {
        extracted
            .blocks
            .iter()
            .map(|b| match b.kind {
                BlockKind::Heading { level } => (Some(level), b.text.clone()),
                _ => (None, b.text.clone()),
            })
            .collect()
    }

    fn h(level: u8, text: &str) -> (Option<u8>, String) {
        (Some(level), text.to_string())
    }

    fn t(text: &str) -> (Option<u8>, String) {
        (None, text.to_string())
    }

    #[test]
    fn the_text_budget_counts_structured_text_once() {
        // Structured formats carry the same text twice (pages and blocks); the
        // budget is about the document, so it must not count it twice.
        let text = "word ".repeat(MAX_TEXT_BYTES / 5 - 1);
        let extracted = Extracted {
            pages: vec![Page {
                page: Some(1),
                text: text.clone(),
            }],
            blocks: vec![Block {
                page: Some(1),
                kind: BlockKind::Text,
                text,
            }],
            extractor: "text",
            page_count: 1,
        };
        validate_extracted(&extracted).unwrap();
    }

    #[test]
    fn markdown_headings_and_paragraphs_become_blocks() {
        let md = "# Soups\n\nIntro para.\n\n## Carrot soup\nSimmer carrots.\nServe warm.\n\n\
                  ```\n# not a heading\n```\n\nSetext Title\n===\n\nBody.\n";
        let extracted = extract("md", md.as_bytes()).unwrap();
        assert_eq!(
            kinds(&extracted),
            [
                h(1, "Soups"),
                t("Intro para."),
                h(2, "Carrot soup"),
                t("Simmer carrots.\nServe warm."),
                t("# not a heading"),
                h(1, "Setext Title"),
                t("Body."),
            ]
        );
        assert!(extracted.pages[0].text.contains("Serve warm."));
        let paths: Vec<String> = super::super::chunk::passages(&extracted)
            .iter()
            .map(|p| p.path_line())
            .collect();
        assert!(
            paths.contains(&"Soups › Carrot soup".to_string()),
            "{paths:?}"
        );
    }

    #[test]
    fn markdown_closing_hashes_and_non_headings() {
        let extracted = extract("markdown", b"## Dal ##\n#hashtag is text\n").unwrap();
        assert_eq!(kinds(&extracted), [h(2, "Dal"), t("#hashtag is text")]);
    }

    #[test]
    fn html_headings_and_paragraphs_become_blocks() {
        let html = "<html><head><title>Page</title><style>h1{color:red}</style></head>\
            <body><h1 class=\"x\">Soups &amp; Stews</h1><p>Intro&#8217;s\n  text</p>\
            <h2>Carrot <em>soup</em></h2><p>Simmer.</p><div>Serve.</div>\
            <script>var s = \"<h1>no</h1>\";</script></body></html>";
        let extracted = extract("html", html.as_bytes()).unwrap();
        assert_eq!(
            kinds(&extracted),
            [
                h(1, "Soups & Stews"),
                t("Intro’s text"),
                h(2, "Carrot soup"),
                t("Simmer."),
                t("Serve."),
            ]
        );
    }

    #[test]
    fn inline_elements_do_not_split_words() {
        // Drop caps and mid-word emphasis are common in books: "<span>L</span>isten".
        let html = "<p><span class=\"dropcap\">L</span>isten <b>care</b>fully<br/>now</p>";
        assert_eq!(
            kinds(&structured(html_blocks(html))),
            [t("Listen carefully"), t("now")]
        );
    }

    #[test]
    fn entities_decode_once_including_numeric_references() {
        assert_eq!(decode_entities("&amp;lt;"), "&lt;");
        assert_eq!(decode_entities("&#x2014;&#8212;&mdash;"), "———");
        assert_eq!(
            decode_entities("AT&T &bogus; &#xZZ; &"),
            "AT&T &bogus; &#xZZ; &"
        );
        assert_eq!(decode_entities("&ldquo;Hi&rdquo; &hellip;"), "“Hi” …");
    }

    fn epub_fixture(members: &[(&str, &str)]) -> Vec<u8> {
        use std::io::Write;
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, body) in members {
            archive
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            archive.write_all(body.as_bytes()).unwrap();
        }
        archive.finish().unwrap().into_inner()
    }

    const CONTAINER: &str = r#"<?xml version="1.0"?>
        <container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
          <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
        </container>"#;

    #[test]
    fn epub_chapters_are_read_in_spine_order_with_headings() {
        let opf = r#"<?xml version="1.0"?>
            <package xmlns="http://www.idpf.org/2007/opf" version="3.0">
              <manifest>
                <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
                <item id="c2" href="text/ch%202.xhtml" media-type="application/xhtml+xml"/>
                <item id="c1" href="text/ch1.xhtml" media-type="application/xhtml+xml"/>
                <item id="css" href="style.css" media-type="text/css"/>
              </manifest>
              <spine><itemref idref="c1"/><itemref idref="c2"/><itemref idref="nav" linear="no"/></spine>
            </package>"#;
        let bytes = epub_fixture(&[
            ("mimetype", "application/epub+zip"),
            ("META-INF/container.xml", CONTAINER),
            ("OEBPS/content.opf", opf),
            (
                "OEBPS/nav.xhtml",
                "<html><body><h1>Contents</h1></body></html>",
            ),
            (
                "OEBPS/text/ch1.xhtml",
                "<html><body><h1>Breakfast</h1><p>Oats.</p></body></html>",
            ),
            (
                "OEBPS/text/ch 2.xhtml",
                "<html><body><h1>Lunch</h1><h2>Dal</h2><p>Lentils.</p></body></html>",
            ),
            ("OEBPS/style.css", "h1 { color: red }"),
        ]);
        assert!(is_text_ext("epub"));
        let extracted = extract("epub", &bytes).unwrap();
        assert_eq!(
            kinds(&extracted),
            [
                h(1, "Breakfast"),
                t("Oats."),
                h(1, "Lunch"),
                h(2, "Dal"),
                t("Lentils."),
            ]
        );
        assert!(extracted.pages[0].text.contains("Lentils."));
    }

    #[test]
    fn epub_without_a_package_is_rejected() {
        let no_container = epub_fixture(&[("mimetype", "application/epub+zip")]);
        assert!(extract("epub", &no_container).is_err());
        let empty_spine = epub_fixture(&[
            ("META-INF/container.xml", CONTAINER),
            (
                "OEBPS/content.opf",
                "<package><manifest/><spine/></package>",
            ),
        ]);
        assert!(extract("epub", &empty_spine).is_err());
    }

    #[test]
    fn epub_hrefs_resolve_relative_to_the_package() {
        assert_eq!(
            resolve_href("OEBPS", "text/a.xhtml#x"),
            "OEBPS/text/a.xhtml"
        );
        assert_eq!(
            resolve_href("OEBPS/pkg", "../text/a%20b.xhtml"),
            "OEBPS/text/a b.xhtml"
        );
        assert_eq!(resolve_href("", "../../a.xhtml"), "a.xhtml");
    }

    /// Chapters whose titles are styled paragraphs rather than `<h1>`s.
    const UNHEADED_CHAPTERS: [(&str, &str); 3] = [
        (
            "OEBPS/text/ch1.xhtml",
            r#"<html><body><p class="title">Breakfast</p><p>Oats.</p></body></html>"#,
        ),
        (
            "OEBPS/text/ch2.xhtml",
            "<html><body><h2>Dal</h2><p>Lentils.</p></body></html>",
        ),
        (
            "OEBPS/text/ch3.xhtml",
            "<html><body><p>Water.</p></body></html>",
        ),
    ];

    fn unheaded_opf(toc_item: &str, spine_attrs: &str) -> String {
        format!(
            r#"<?xml version="1.0"?>
            <package xmlns="http://www.idpf.org/2007/opf" version="3.0">
              <manifest>
                {toc_item}
                <item id="c1" href="text/ch1.xhtml" media-type="application/xhtml+xml"/>
                <item id="c2" href="text/ch2.xhtml" media-type="application/xhtml+xml"/>
                <item id="c3" href="text/ch3.xhtml" media-type="application/xhtml+xml"/>
              </manifest>
              <spine {spine_attrs}><itemref idref="c1"/><itemref idref="c2"/><itemref idref="c3"/></spine>
            </package>"#
        )
    }

    fn unheaded_epub(opf: &str, toc: (&str, &str)) -> Vec<u8> {
        let mut members = vec![
            ("mimetype", "application/epub+zip"),
            ("META-INF/container.xml", CONTAINER),
            ("OEBPS/content.opf", opf),
            toc,
        ];
        members.extend(UNHEADED_CHAPTERS);
        epub_fixture(&members)
    }

    #[test]
    fn epub_chapters_without_headings_take_their_title_from_the_nav() {
        let opf = unheaded_opf(
            r#"<item id="nav" href="nav/toc.xhtml" media-type="application/xhtml+xml" properties="nav"/>"#,
            "",
        );
        // Hrefs are relative to the nav document; the landmarks nav is ignored.
        let nav = r#"<?xml version="1.0"?>
            <html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><body>
              <nav epub:type="landmarks"><ol><li><a href="../text/ch3.xhtml">Start here</a></li></ol></nav>
              <nav epub:type="toc"><ol>
                <li><a href="../text/ch1.xhtml">Break<em>fast</em> &amp; more</a>
                  <ol><li><a href="../text/ch1.xhtml#oats">Oats section</a></li></ol></li>
                <li><a href="../text/ch2.xhtml">Lunch</a></li>
              </ol></nav>
            </body></html>"#;
        let extracted =
            extract("epub", &unheaded_epub(&opf, ("OEBPS/nav/toc.xhtml", nav))).unwrap();
        assert_eq!(
            kinds(&extracted),
            [
                // No heading of its own: the nav's title (first entry wins).
                h(1, "Breakfast & more"),
                t("Breakfast"),
                t("Oats."),
                // Its own headings are kept as they are.
                h(2, "Dal"),
                t("Lentils."),
                // Not in the table of contents: unchanged.
                t("Water."),
            ]
        );
    }

    #[test]
    fn epub2_chapters_without_headings_take_their_title_from_the_ncx() {
        let opf = unheaded_opf(
            r#"<item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/>"#,
            r#"toc="ncx""#,
        );
        let ncx = r#"<?xml version="1.0"?>
            <ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1"><navMap>
              <navPoint id="p1"><navLabel><text>Breakfast</text></navLabel><content src="text/ch1.xhtml"/>
                <navPoint id="p1a"><navLabel><text>Oats</text></navLabel><content src="text/ch1.xhtml#oats"/></navPoint>
              </navPoint>
              <navPoint id="p3"><navLabel><text>Drinks</text></navLabel><content src="text/ch3.xhtml"/></navPoint>
            </navMap></ncx>"#;
        let extracted = extract("epub", &unheaded_epub(&opf, ("OEBPS/toc.ncx", ncx))).unwrap();
        assert_eq!(
            kinds(&extracted),
            [
                h(1, "Breakfast"),
                t("Breakfast"),
                t("Oats."),
                h(2, "Dal"),
                t("Lentils."),
                h(1, "Drinks"),
                t("Water."),
            ]
        );
    }

    #[test]
    fn a_damaged_epub_table_of_contents_does_not_fail_the_book() {
        let opf = unheaded_opf(
            r#"<item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>"#,
            "",
        );
        let extracted = extract(
            "epub",
            &unheaded_epub(
                &opf,
                ("OEBPS/nav.xhtml", "<html><nav epub:type=\"toc\"><a href="),
            ),
        )
        .unwrap();
        assert_eq!(
            kinds(&extracted),
            [
                t("Breakfast"),
                t("Oats."),
                h(2, "Dal"),
                t("Lentils."),
                t("Water.")
            ]
        );
    }

    #[test]
    fn docx_title_and_heading_styles_become_headings() {
        let xml = r#"<w:document><w:body>
            <w:p><w:pPr><w:pStyle w:val="Title"/></w:pPr><w:r><w:t>Cookbook</w:t></w:r></w:p>
            <w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Soups</w:t></w:r></w:p>
            <w:p><w:r><w:t>Warm</w:t></w:r><w:r><w:br/><w:t>bowls.</w:t></w:r></w:p>
            <w:p><w:pPr><w:outlineLvl w:val="1"/></w:pPr><w:r><w:t>Carrot</w:t></w:r></w:p>
            <w:p><w:pPr><w:pStyle w:val="Normal"/></w:pPr><w:r><w:t>Simmer.</w:t></w:r></w:p>
            <w:p></w:p>
        </w:body></w:document>"#;
        let extracted = extract("docx", &docx_fixture(xml)).unwrap();
        assert_eq!(
            kinds(&extracted),
            [
                h(1, "Cookbook"),
                h(2, "Soups"),
                t("Warm bowls."),
                h(3, "Carrot"),
                t("Simmer."),
            ]
        );
    }

    #[test]
    fn text_len_counts_non_whitespace() {
        let e = single("  hello   world  ".to_string());
        assert_eq!(e.text_len(), 10); // "hello" + "world"
    }
}
