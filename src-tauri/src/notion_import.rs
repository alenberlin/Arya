//! Import a Notion "Markdown & CSV" export (unzipped folder) as a page tree (F4).
//!
//! Notion names each page file `Title <32-hex-id>.md` and puts a page's children
//! in a sibling folder `Title <32-hex-id>/`. We mirror that structure into ARYA:
//! the folder hierarchy becomes `parent_note_id`, the markdown becomes `body_md`
//! (the block editor lazy-converts it to blocks on first open), and internal
//! links to other exported pages become `mention` edges in the connected-brain
//! graph. Best-effort: a file that fails to import is counted as skipped and
//! never aborts the whole run. Non-`.md` files (assets, database CSVs — a
//! non-goal) are ignored.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

static CANCEL_IMPORT: AtomicBool = AtomicBool::new(false);

use serde::Serialize;
use sqlx::SqlitePool;
use tauri::State;

use sha2::{Digest, Sha256};

/// What an import did — surfaced to the user afterward.
#[derive(Debug, Default, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    pub pages_created: usize,
    pub links_resolved: usize,
    pub skipped: usize,
    pub already_imported: usize,
    pub cancelled: bool,
    pub errors: Vec<String>,
}

/// The trailing 32-char lowercase hex id Notion appends to a page name, if any.
fn notion_hex_id(stem: &str) -> Option<String> {
    let candidate = stem.rsplit(' ').next()?;
    if candidate.len() == 32 && candidate.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(candidate.to_ascii_lowercase())
    } else {
        None
    }
}

/// The human title: everything before the trailing hex id (or the whole stem).
fn notion_title(stem: &str) -> String {
    match notion_hex_id(stem) {
        Some(id) => stem
            .strip_suffix(&id)
            .map(|s| s.trim_end().to_string())
            .unwrap_or_else(|| stem.to_string()),
        None => stem.to_string(),
    }
}

/// The 32-char all-hex substrings of `markdown` — the Notion page-id tokens it
/// references. A sliding window preserves the URL form (`Child%20<id>.md`, where
/// the id follows a hex-encoded-space digit) without ever matching a longer hex
/// run (a SHA, a UUID sans dashes) as one token.
fn hex_page_refs(markdown: &str) -> impl Iterator<Item = &str> + '_ {
    let bytes = markdown.as_bytes();
    (0..bytes.len().saturating_sub(31)).filter_map(move |start| {
        let end = start + 32;
        bytes[start..end]
            .iter()
            .all(u8::is_ascii_hexdigit)
            .then(|| &markdown[start..end])
    })
}

/// Import an unzipped Notion export rooted at `root`.
pub async fn import_notion_folder(
    pool: &SqlitePool,
    root: &std::path::Path,
) -> crate::error::AryaResult<ImportReport> {
    static GATE: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    let _permit = GATE
        .get_or_init(|| tokio::sync::Semaphore::new(1))
        .acquire()
        .await
        .map_err(crate::error::AryaError::from_display)?;
    CANCEL_IMPORT.store(false, Ordering::Release);
    let pool = pool.clone();
    let root = root.to_path_buf();
    tauri::async_runtime::spawn_blocking(move || {
        tauri::async_runtime::block_on(import_folder_inner(&pool, &root))
    })
    .await
    .map_err(crate::error::AryaError::from_display)?
}

async fn import_folder_inner(
    pool: &SqlitePool,
    root: &std::path::Path,
) -> crate::error::AryaResult<ImportReport> {
    if std::fs::symlink_metadata(root)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(true)
        || !root.is_dir()
    {
        return Err("please choose the unzipped Notion export folder".into());
    }
    let root = root.canonicalize()?;
    let mut report = ImportReport::default();
    let mut hex_to_note: HashMap<String, String> = HashMap::new();
    let mut link_sources: Vec<(String, String)> = Vec::new();

    // Iterative walk (avoids async recursion): each dir carries the note id of
    // the page it belongs under. A page's children live in `Name <hex>/`, which
    // we resolve to the note created for `Name <hex>.md` in the same directory.
    let mut stack: Vec<(PathBuf, Option<String>)> = vec![(root.clone(), None)];
    let mut files_seen = 0_usize;
    let mut total_bytes = 0_u64;
    let mut visited_dirs = 0_usize;
    let mut entries_seen = 0_usize;
    while let Some((dir, parent)) = stack.pop() {
        if CANCEL_IMPORT.load(Ordering::Acquire) {
            report.cancelled = true;
            break;
        }
        if entries_seen > 20_000 {
            break;
        }
        visited_dirs += 1;
        if visited_dirs > 2000 {
            report
                .errors
                .push("Import stopped at the 2000-directory limit".into());
            break;
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) => {
                report.skipped += 1;
                report.errors.push(format!("{}: {error}", dir.display()));
                continue;
            }
        };
        let mut md_files: Vec<PathBuf> = Vec::new();
        let mut subdirs: Vec<PathBuf> = Vec::new();
        for entry in entries {
            entries_seen += 1;
            if entries_seen > 20_000 {
                report
                    .errors
                    .push("Import stopped at the 20000-entry limit".into());
                break;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    report.skipped += 1;
                    report.errors.push(error.to_string());
                    continue;
                }
            };
            let path = entry.path();
            let ty = entry.file_type()?;
            if ty.is_symlink() {
                report.skipped += 1;
                report
                    .errors
                    .push(format!("{}: symlinks are not imported", path.display()));
                continue;
            }
            if ty.is_dir() {
                subdirs.push(path);
            } else if ty.is_file() && path.extension().and_then(|e| e.to_str()) == Some("md") {
                md_files.push(path);
            }
        }

        md_files.sort();
        subdirs.sort();
        // Create the pages in this directory first, so its subdirs can resolve
        // their parent by hex id.
        for md in &md_files {
            if CANCEL_IMPORT.load(Ordering::Acquire) {
                report.cancelled = true;
                break;
            }
            files_seen += 1;
            let size = match std::fs::metadata(md) {
                Ok(meta) => meta.len(),
                Err(error) => {
                    report.skipped += 1;
                    report.errors.push(format!("{}: {error}", md.display()));
                    continue;
                }
            };
            if files_seen > 2000
                || size > 2 * 1024 * 1024
                || total_bytes.saturating_add(size) > 32 * 1024 * 1024
            {
                report.skipped += 1;
                report.errors.push(format!(
                    "{}: import budget exceeded (2000 pages, 2 MiB/page, 32 MiB total)",
                    md.display()
                ));
                continue;
            }
            total_bytes += size;
            let stem = md.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            let title = notion_title(stem);
            let markdown = match crate::filestage::read_bounded(md).and_then(|bytes| {
                String::from_utf8(bytes).map_err(crate::error::AryaError::from_display)
            }) {
                Ok(text) => text,
                Err(error) => {
                    report.skipped += 1;
                    report.errors.push(format!("{}: {error}", md.display()));
                    continue;
                }
            };
            let identity = notion_hex_id(stem)
                .map(|id| format!("notion:{id}"))
                .unwrap_or_else(|| {
                    format!("path:{:x}", Sha256::digest(md.to_string_lossy().as_bytes()))
                });
            match import_page(pool, &identity, &title, &markdown, parent.as_deref()).await {
                Ok((note_id, was_created)) => {
                    if let Some(hex) = notion_hex_id(stem) {
                        hex_to_note.insert(hex, note_id.clone());
                    }
                    if was_created {
                        report.pages_created += 1;
                    } else {
                        report.already_imported += 1;
                    }
                    // Resume the link pass even when page content committed on an
                    // earlier attempt. Use saved text so retry preserves user edits.
                    match sqlx::query_scalar::<_, String>("SELECT body_md FROM notes WHERE id=?1")
                        .bind(&note_id)
                        .fetch_optional(pool)
                        .await
                    {
                        Ok(Some(body)) => link_sources.push((note_id, body)),
                        Ok(None) => {}
                        Err(error) => report
                            .errors
                            .push(format!("{}: could not read links: {error}", md.display())),
                    }
                }
                Err(error) => {
                    report.skipped += 1;
                    report.errors.push(format!("{}: {error}", md.display()));
                }
            }
        }

        for sub in subdirs {
            let stem = sub.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let sub_parent = notion_hex_id(stem)
                .and_then(|h| hex_to_note.get(&h).cloned())
                .or_else(|| parent.clone());
            stack.push((sub, sub_parent));
        }
    }

    // Second pass: every internal link (a reference to another exported page's
    // hex id) becomes a `mention` edge, so the connection lives in the graph even
    // though the inline markdown link isn't a mention chip yet. Scan each note's
    // markdown for 32-hex tokens and resolve only those — O(mentions) rather than
    // O(pages × pages) — deduping so a repeated reference yields one edge.
    for (note_id, markdown) in &link_sources {
        if CANCEL_IMPORT.load(Ordering::Acquire) {
            report.cancelled = true;
            break;
        }
        let mut seen: HashSet<&str> = HashSet::new();
        for hex in hex_page_refs(markdown) {
            if !seen.insert(hex) {
                continue;
            }
            let Some(target_id) = hex_to_note.get(hex) else {
                continue;
            };
            if target_id == note_id {
                continue;
            }
            match crate::links::insert_link(
                pool, "note", note_id, "note", target_id, "mention", "user", 1.0,
            )
            .await
            {
                Ok(_) => report.links_resolved += 1,
                Err(error) => report
                    .errors
                    .push(format!("Could not restore imported link: {error}")),
            }
        }
    }

    Ok(report)
}

/// Atomically persist content and source identity; retries preserve user edits.
async fn import_page(
    pool: &SqlitePool,
    identity: &str,
    title: &str,
    markdown: &str,
    parent: Option<&str>,
) -> crate::error::AryaResult<(String, bool)> {
    let mut tx = pool.begin().await?;
    // Take the writer lock before checking identity, serializing concurrent imports.
    sqlx::query("INSERT OR IGNORE INTO import_sources (source_key, note_id) VALUES (?1, NULL)")
        .bind(identity)
        .execute(&mut *tx)
        .await?;
    let existing: Option<String> =
        sqlx::query_scalar("SELECT note_id FROM import_sources WHERE source_key = ?1")
            .bind(identity)
            .fetch_one(&mut *tx)
            .await?;
    if let Some(id) = existing {
        tx.commit().await?;
        return Ok((id, false));
    }
    let id = uuid::Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO notes (id, title, body_md, parent_note_id, created_at) VALUES (?1, ?2, ?3, ?4, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))")
        .bind(&id).bind(title).bind(markdown).bind(parent).execute(&mut *tx).await?;
    sqlx::query("UPDATE import_sources SET note_id = ?2 WHERE source_key = ?1")
        .bind(identity)
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok((id, true))
}

/// Request cancellation at the next page boundary; committed pages remain valid
/// and a later import resumes through stable source identity without duplicates.
#[specta::specta]
#[tauri::command]
pub fn cancel_notion_import() {
    CANCEL_IMPORT.store(true, Ordering::Release);
}

/// Import an unzipped Notion export folder chosen by the user.
#[specta::specta]
#[tauri::command]
pub async fn import_notion(
    pool: State<'_, SqlitePool>,
    dir_path: String,
) -> crate::error::AryaResult<ImportReport> {
    import_notion_folder(&pool, &PathBuf::from(dir_path)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_pool;

    #[test]
    fn parses_notion_titles_and_ids() {
        let hex = "a".repeat(32);
        let stem = format!("My Page {hex}");
        assert_eq!(notion_hex_id(&stem), Some(hex.clone()));
        assert_eq!(notion_title(&stem), "My Page");
        // No trailing hex id → the whole stem is the title.
        assert_eq!(notion_hex_id("Plain Note"), None);
        assert_eq!(notion_title("Plain Note"), "Plain Note");
    }

    #[tokio::test]
    async fn import_retries_and_invalid_utf8_do_not_create_empty_or_duplicate_pages() {
        let pool = test_pool().await;
        let root =
            std::env::temp_dir().join(format!("arya-import-regression-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("valid.md"), "body retained").unwrap();
        std::fs::write(root.join("bad.md"), [0xff, 0xfe]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&root, root.join("cycle")).unwrap();
        let first = import_notion_folder(&pool, &root).await.unwrap();
        assert_eq!(first.pages_created, 1);
        assert!(!first.errors.is_empty());
        let second = import_notion_folder(&pool, &root).await.unwrap();
        assert_eq!(second.pages_created, 0);
        assert_eq!(second.already_imported, 1);
        let rows: Vec<String> = sqlx::query_scalar("SELECT body_md FROM notes")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(rows, vec!["body retained"]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn failed_import_insert_rolls_back_source_identity() {
        let pool = test_pool().await;
        sqlx::query("CREATE TRIGGER reject_import BEFORE INSERT ON notes BEGIN SELECT RAISE(ABORT, 'simulated write failure'); END;").execute(&pool).await.unwrap();
        assert!(import_page(&pool, "source", "title", "body", None)
            .await
            .is_err());
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM import_sources")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
        sqlx::query("DROP TRIGGER reject_import")
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            import_page(&pool, "source", "title", "body", None)
                .await
                .unwrap()
                .1
        );
    }

    #[tokio::test]
    async fn review_retry_repairs_links_after_pages_already_committed() {
        let pool = test_pool().await;
        let root = std::env::temp_dir().join(format!("arya-import-links-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let from = "a".repeat(32);
        let to = "b".repeat(32);
        let edited = format!("User edited title, still see [other]({to}.md)");
        let (source, _) = import_page(
            &pool,
            &format!("notion:{from}"),
            "Edited title",
            &edited,
            None,
        )
        .await
        .unwrap();
        let (target, _) = import_page(
            &pool,
            &format!("notion:{to}"),
            "Target",
            "target body",
            None,
        )
        .await
        .unwrap();
        std::fs::write(
            root.join(format!("Source {from}.md")),
            format!("Export body [other]({to}.md)"),
        )
        .unwrap();
        std::fs::write(root.join(format!("Target {to}.md")), "target body").unwrap();
        let report = import_notion_folder(&pool, &root).await.unwrap();
        assert_eq!(report.pages_created, 0);
        let links = crate::links::links_from(&pool, "note", &source)
            .await
            .unwrap();
        assert!(links.iter().any(|link| link.target_id == target));
        let body: String = sqlx::query_scalar("SELECT body_md FROM notes WHERE id=?")
            .bind(&source)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(body, edited);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn imports_a_nested_export_with_internal_links() {
        let pool = test_pool().await;
        let root = std::env::temp_dir().join(format!("arya-notion-{}", uuid::Uuid::new_v4()));
        let parent_hex = "a".repeat(32);
        let child_hex = "b".repeat(32);
        let parent_dir = root.join(format!("Parent {parent_hex}"));
        std::fs::create_dir_all(&parent_dir).unwrap();
        // The parent page links to the child by its hex id → becomes an edge.
        std::fs::write(
            root.join(format!("Parent {parent_hex}.md")),
            format!("# Parent\n\nSee [Child](Child%20{child_hex}.md)"),
        )
        .unwrap();
        std::fs::write(
            parent_dir.join(format!("Child {child_hex}.md")),
            "# Child\n\nbody",
        )
        .unwrap();

        let report = import_notion_folder(&pool, &root).await.unwrap();
        assert_eq!(report.pages_created, 2);

        let notes = crate::notes::fetch_notes(&pool).await.unwrap();
        let parent = notes
            .iter()
            .find(|n| n.title == "Parent")
            .expect("parent note");
        let child = notes
            .iter()
            .find(|n| n.title == "Child")
            .expect("child note");
        assert_eq!(
            child.parent_note_id.as_deref(),
            Some(parent.id.as_str()),
            "folder structure became the page hierarchy"
        );
        let out = crate::links::links_from(&pool, "note", &parent.id)
            .await
            .unwrap();
        assert!(
            out.iter().any(|l| l.target_id == child.id),
            "the internal link became a mention edge"
        );
        assert!(report.links_resolved >= 1);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_long_hex_sha_does_not_falsely_link() {
        let pool = test_pool().await;
        let root = std::env::temp_dir().join(format!("arya-notion-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let page_hex = "c".repeat(32);
        // A 40-hex SHA in the body is not a Notion page reference.
        std::fs::write(
            root.join(format!("Page {page_hex}.md")),
            format!("# Page\n\nhash {}", "d".repeat(40)),
        )
        .unwrap();

        let report = import_notion_folder(&pool, &root).await.unwrap();
        assert_eq!(report.pages_created, 1);
        assert_eq!(
            report.links_resolved, 0,
            "a 40-hex SHA must not link anything"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
