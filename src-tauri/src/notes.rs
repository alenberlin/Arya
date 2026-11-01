use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tauri::State;

/// A note row as created (walking-skeleton shape, still used by inserts).
#[derive(Debug, Clone, Serialize, sqlx::FromRow, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct Note {
    pub id: String,
    pub title: String,
    pub created_at: String,
}

/// Summary row for lists.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct NoteSummary {
    pub id: String,
    pub title: String,
    pub processing_status: String,
    pub processing_error: Option<String>,
    pub folder_id: Option<String>,
    /// Parent page, or `None` for a top-level note (F3 nesting).
    pub parent_note_id: Option<String>,
    pub created_at: String,
}

/// Full note payload for the editor.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct NoteDetail {
    pub revision: i64,
    pub id: String,
    pub title: String,
    pub body_md: String,
    /// BlockNote block-JSON — the editor's source of truth. Empty for legacy
    /// notes authored before the block editor (they fall back to `body_md`).
    pub document_json: String,
    pub manual_notes: String,
    pub processing_status: String,
    pub processing_error: Option<String>,
    pub folder_id: Option<String>,
    pub calendar_context: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptTurn {
    #[sqlx(default)]
    pub session_id: Option<String>,
    pub turn_index: i64,
    pub source: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub speaker: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct Folder {
    pub id: String,
    pub name: String,
    pub created_at: String,
}

pub async fn insert_note(pool: &SqlitePool, title: &str) -> Result<Note, sqlx::Error> {
    insert_note_under(pool, title, None).await
}

/// A short note title derived from body text — the first non-empty line,
/// whitespace-collapsed and capped. Used when converting a dictation or agent
/// chat into a note so it lands with a meaningful title instead of "New note".
pub fn title_from_text(body: &str) -> String {
    let first = body
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let collapsed = first.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return "New note".to_string();
    }
    if collapsed.chars().count() > 60 {
        let head: String = collapsed.chars().take(60).collect();
        format!("{head}…")
    } else {
        collapsed
    }
}

/// Insert a note, optionally as a child of `parent_id` (F3 nesting).
pub async fn insert_note_under(
    pool: &SqlitePool,
    title: &str,
    parent_id: Option<&str>,
) -> Result<Note, sqlx::Error> {
    let id = uuid::Uuid::new_v4().to_string();
    sqlx::query_as::<_, Note>(
        "INSERT INTO notes (id, title, parent_note_id, created_at)
         VALUES (?1, ?2, ?3, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
         RETURNING id, title, created_at",
    )
    .bind(&id)
    .bind(title)
    .bind(parent_id)
    .fetch_one(pool)
    .await
}

/// All descendant note ids of `id` (its subtree, excluding `id` itself).
/// Generic over the executor so the same CTE runs against a pool or (inside
/// `set_note_parent`) a transaction.
async fn descendant_ids<'e, E>(executor: E, id: &str) -> Result<Vec<String>, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query_scalar::<_, String>(
        "WITH RECURSIVE subtree(id) AS (
             SELECT id FROM notes WHERE parent_note_id = ?1
             UNION ALL
             SELECT n.id FROM notes n JOIN subtree s ON n.parent_note_id = s.id
         )
         SELECT id FROM subtree",
    )
    .bind(id)
    .fetch_all(executor)
    .await
}

pub async fn fetch_notes(pool: &SqlitePool) -> Result<Vec<NoteSummary>, sqlx::Error> {
    // rowid is monotonic with insertion, so it's a stable newest-first tiebreak
    // when two notes share a created_at (unlike the random UUID id).
    sqlx::query_as::<_, NoteSummary>(
        "SELECT id, title, processing_status, processing_error, folder_id,
                parent_note_id, created_at
         FROM notes ORDER BY created_at DESC, rowid DESC",
    )
    .fetch_all(pool)
    .await
}

/// Case-insensitive keyword filter over note titles, bodies, manual notes, and
/// transcript text. Returns summaries newest-first. This is a fast substring
/// filter of the notes list — distinct from the semantic Search pillar.
pub async fn search_notes_query(
    pool: &SqlitePool,
    query: &str,
) -> Result<Vec<NoteSummary>, sqlx::Error> {
    let like = format!(
        "%{}%",
        query
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    );
    sqlx::query_as::<_, NoteSummary>(
        "SELECT DISTINCT n.id, n.title, n.processing_status, n.processing_error,
                n.folder_id, n.parent_note_id, n.created_at
         FROM notes n
         LEFT JOIN transcript_turns t ON t.note_id = n.id
         WHERE n.title LIKE ?1 ESCAPE '\\'
            OR n.body_md LIKE ?1 ESCAPE '\\'
            OR n.manual_notes LIKE ?1 ESCAPE '\\'
            OR t.text LIKE ?1 ESCAPE '\\'
         ORDER BY n.created_at DESC",
    )
    .bind(like)
    .fetch_all(pool)
    .await
}

#[specta::specta]
#[tauri::command]
pub async fn create_note(
    pool: State<'_, SqlitePool>,
    title: String,
    parent_id: Option<String>,
) -> crate::error::AryaResult<Note> {
    insert_note_under(&pool, &title, parent_id.as_deref())
        .await
        .map_err(crate::error::AryaError::from_display)
}

/// Re-parent a note (or move it to top level with `parentId = null`). Guards
/// against cycles: a page cannot become its own parent or a child of one of its
/// own descendants.
#[specta::specta]
#[tauri::command]
pub async fn set_note_parent(
    pool: State<'_, SqlitePool>,
    note_id: String,
    parent_id: Option<String>,
) -> crate::error::AryaResult<()> {
    set_note_parent_inner(&pool, &note_id, parent_id.as_deref()).await
}

/// The cycle-safe move, run in one transaction so a concurrent move can't slip
/// between the check and the write. Split out for a deterministic test (the
/// command wrapper only adapts the Tauri `State`).
pub async fn set_note_parent_inner(
    pool: &SqlitePool,
    note_id: &str,
    parent_id: Option<&str>,
) -> crate::error::AryaResult<()> {
    let mut tx = pool
        .begin()
        .await
        .map_err(crate::error::AryaError::from_display)?;
    if let Some(pid) = parent_id {
        if pid == note_id {
            return Err("a page cannot be its own parent".into());
        }
        let descendants = descendant_ids(&mut *tx, note_id)
            .await
            .map_err(crate::error::AryaError::from_display)?;
        if descendants.iter().any(|d| d == pid) {
            return Err("cannot move a page into its own subtree".into());
        }
    }
    sqlx::query("UPDATE notes SET parent_note_id = ?2 WHERE id = ?1")
        .bind(note_id)
        .bind(parent_id)
        .execute(&mut *tx)
        .await
        .map_err(crate::error::AryaError::from_display)?;
    tx.commit()
        .await
        .map_err(crate::error::AryaError::from_display)
}

#[specta::specta]
#[tauri::command]
pub async fn list_notes(pool: State<'_, SqlitePool>) -> crate::error::AryaResult<Vec<NoteSummary>> {
    fetch_notes(&pool)
        .await
        .map_err(crate::error::AryaError::from_display)
}

/// Filters the notes list by a keyword found in the title or content. An empty
/// query returns the full list.
#[specta::specta]
#[tauri::command]
pub async fn search_notes(
    pool: State<'_, SqlitePool>,
    query: String,
) -> crate::error::AryaResult<Vec<NoteSummary>> {
    let q = query.trim();
    if q.is_empty() {
        return fetch_notes(&pool)
            .await
            .map_err(crate::error::AryaError::from_display);
    }
    search_notes_query(&pool, q)
        .await
        .map_err(crate::error::AryaError::from_display)
}

/// Fetch the full note payload for the editor.
pub async fn fetch_note_detail(pool: &SqlitePool, id: &str) -> Result<NoteDetail, sqlx::Error> {
    sqlx::query_as::<_, NoteDetail>(
        "SELECT id, revision, title, body_md, document_json, manual_notes, processing_status,
                processing_error, folder_id, calendar_context, created_at
         FROM notes WHERE id = ?1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
}

#[specta::specta]
#[tauri::command]
pub async fn get_note(
    pool: State<'_, SqlitePool>,
    id: String,
) -> crate::error::AryaResult<NoteDetail> {
    fetch_note_detail(&pool, &id)
        .await
        .map_err(crate::error::AryaError::from_display)
}

#[specta::specta]
#[tauri::command]
pub async fn get_note_turns(
    pool: State<'_, SqlitePool>,
    id: String,
) -> crate::error::AryaResult<Vec<TranscriptTurn>> {
    sqlx::query_as::<_, TranscriptTurn>(
        "SELECT t.session_id, t.turn_index, t.source, t.start_ms, t.end_ms, t.speaker, t.text
         FROM transcript_turns t LEFT JOIN recording_sessions s ON s.id = t.session_id WHERE t.note_id = ?1 ORDER BY s.started_at, t.session_id, t.turn_index",
    )
    .bind(id)
    .fetch_all(&*pool)
    .await
    .map_err(crate::error::AryaError::from_display)
}

/// Persist edited note fields. Any `None` field is left unchanged (COALESCE), so
/// a caller can patch one field without clobbering the rest. `document_json` is
/// the block-editor source of truth; `body_md` is its plaintext/markdown
/// projection (kept in sync by the client so search + RAG stay accurate).
pub async fn update_note_fields(
    pool: &SqlitePool,
    id: &str,
    title: Option<&str>,
    body_md: Option<&str>,
    manual_notes: Option<&str>,
    document_json: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE notes SET
             title = COALESCE(?2, title),
             body_md = COALESCE(?3, body_md),
             manual_notes = COALESCE(?4, manual_notes),
             document_json = COALESCE(?5, document_json),
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE id = ?1",
    )
    .bind(id)
    .bind(title)
    .bind(body_md)
    .bind(manual_notes)
    .bind(document_json)
    .execute(pool)
    .await
    .map(|_| ())
}

/// Atomically save an editor snapshot if its base revision is still current.
/// A conflict preserves the newer row; callers retain their recovery draft.
pub async fn save_note_revision(
    pool: &SqlitePool,
    id: &str,
    title: Option<&str>,
    body_md: Option<&str>,
    manual_notes: Option<&str>,
    document_json: Option<&str>,
    expected_revision: Option<i64>,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "UPDATE notes SET title = COALESCE(?2, title), body_md = COALESCE(?3, body_md),
         manual_notes = COALESCE(?4, manual_notes), document_json = COALESCE(?5, document_json),
         revision = revision + 1, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE id = ?1 AND (?6 IS NULL OR revision = ?6) RETURNING revision",
    )
    .bind(id).bind(title).bind(body_md).bind(manual_notes).bind(document_json)
    .bind(expected_revision).fetch_optional(pool).await?
    .ok_or_else(|| sqlx::Error::Protocol("This note changed elsewhere or was deleted. Your draft is retained; save it as a new note or review the latest version.".into()))
}

#[specta::specta]
#[tauri::command]
pub async fn update_note(
    pool: State<'_, SqlitePool>,
    id: String,
    title: Option<String>,
    body_md: Option<String>,
    manual_notes: Option<String>,
    document_json: Option<String>,
    expected_revision: Option<i64>,
) -> crate::error::AryaResult<i64> {
    crate::db_retry::write_with_retry(pool.inner().clone(), |p| {
        let id = id.clone();
        let title = title.clone();
        let body_md = body_md.clone();
        let manual_notes = manual_notes.clone();
        let document_json = document_json.clone();
        Box::pin(async move {
            save_note_revision(
                &p,
                &id,
                title.as_deref(),
                body_md.as_deref(),
                manual_notes.as_deref(),
                document_json.as_deref(),
                expected_revision,
            )
            .await
        })
    })
    .await
}

/// Deletes a note and its recordings/attachments from disk (rows cascade).
#[specta::specta]
#[tauri::command]
pub async fn delete_note(pool: State<'_, SqlitePool>, id: String) -> crate::error::AryaResult<()> {
    delete_note_inner(&pool, &id).await
}

/// Testable core of [`delete_note`]. Deletes the row FIRST (the authoritative
/// operation, children cascading), then best-effort removes the files — so a
/// failed delete leaves the note and its files intact rather than orphaning
/// files under a still-live row.
pub async fn delete_note_inner(pool: &SqlitePool, id: &str) -> crate::error::AryaResult<()> {
    // Collect every file path BEFORE deleting: the rows that hold the paths
    // cascade away with the note, so afterwards they'd be unqueryable.
    // The whole subtree — the note plus every descendant page — collected before
    // the delete so their files and graph edges can be cleaned even though the
    // rows cascade away.
    let subtree_ids = sqlx::query_scalar::<_, String>(
        "WITH RECURSIVE subtree(id) AS (
             SELECT ?1
             UNION ALL
             SELECT n.id FROM notes n JOIN subtree s ON n.parent_note_id = s.id
         )
         SELECT id FROM subtree",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .map_err(crate::error::AryaError::from_display)?;

    let audio_paths = sqlx::query_scalar::<_, String>(
        "WITH RECURSIVE subtree(id) AS (
             SELECT ?1 UNION ALL
             SELECT n.id FROM notes n JOIN subtree s ON n.parent_note_id = s.id
         )
         SELECT a.path FROM audio_artifacts a
         JOIN recording_sessions s ON s.id = a.session_id
         WHERE s.note_id IN (SELECT id FROM subtree)",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .map_err(crate::error::AryaError::from_display)?;
    let attachment_paths = sqlx::query_scalar::<_, String>(
        "WITH RECURSIVE subtree(id) AS (
             SELECT ?1 UNION ALL
             SELECT n.id FROM notes n JOIN subtree s ON n.parent_note_id = s.id
         )
         SELECT path FROM note_attachments WHERE note_id IN (SELECT id FROM subtree)",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .map_err(crate::error::AryaError::from_display)?;

    // Deleting the root cascades the descendant pages (parent_note_id ON DELETE
    // CASCADE), and each page's sessions/attachments/turns cascade in turn.
    sqlx::query("DELETE FROM notes WHERE id = ?1")
        .bind(id)
        .execute(pool)
        .await
        .map_err(crate::error::AryaError::from_display)?;

    // Drop graph edges for every page that was in the subtree (best-effort: the
    // authoritative rows are already gone; a leftover edge resolves as deleted).
    for node_id in &subtree_ids {
        let _ = crate::links::delete_for_node(pool, "note", node_id).await;
        // The privacy guarantee: deleting a note also deletes its semantic
        // index rows (body and transcript), so its text and embedding stop
        // being searchable.
        let _ = crate::rag::commands::delete_for_node(pool, "note", node_id).await;
        let _ = crate::rag::commands::delete_for_node(pool, "transcript", node_id).await;
    }

    remove_files(audio_paths.into_iter().chain(attachment_paths));
    Ok(())
}

/// Deletes every note, and its recordings/attachments from disk. Backs the
/// "Delete all" action in the notes list.
#[specta::specta]
#[tauri::command]
pub async fn delete_all_notes(pool: State<'_, SqlitePool>) -> crate::error::AryaResult<()> {
    delete_all_notes_inner(&pool).await
}

/// Testable core of [`delete_all_notes`]. Every audio artifact and attachment
/// belongs to a note (their rows reference `notes` with `ON DELETE CASCADE`),
/// so deleting all notes removes them all. Mirrors [`delete_note_inner`]:
/// collect the file paths first, delete the rows, then unlink the files — a
/// failed delete leaves everything intact rather than orphaning files.
pub async fn delete_all_notes_inner(pool: &SqlitePool) -> crate::error::AryaResult<()> {
    let audio_paths = sqlx::query_scalar::<_, String>("SELECT path FROM audio_artifacts")
        .fetch_all(pool)
        .await
        .map_err(crate::error::AryaError::from_display)?;
    let attachment_paths = sqlx::query_scalar::<_, String>("SELECT path FROM note_attachments")
        .fetch_all(pool)
        .await
        .map_err(crate::error::AryaError::from_display)?;

    sqlx::query("DELETE FROM notes")
        .execute(pool)
        .await
        .map_err(crate::error::AryaError::from_display)?;

    // Every note is gone, so drop every edge touching a note (best-effort) and
    // every semantic-index row so deleted text is no longer searchable.
    let _ = crate::links::delete_for_kind(pool, "note").await;
    let _ = crate::rag::commands::delete_for_kind(pool, "note").await;
    let _ = crate::rag::commands::delete_for_kind(pool, "transcript").await;

    remove_files(audio_paths.into_iter().chain(attachment_paths));
    Ok(())
}

/// Best-effort removal of files and their now-empty parent directories. Called
/// after the owning rows are deleted, so failures are ignored: the
/// authoritative delete already succeeded and a leftover file is harmless.
fn remove_files(paths: impl IntoIterator<Item = String>) {
    for path in paths {
        let path = std::path::PathBuf::from(path);
        let _ = std::fs::remove_file(&path);
        if let Some(dir) = path.parent() {
            // Remove the per-session / attachment directory when empty.
            let _ = std::fs::remove_dir(dir);
        }
    }
}

#[specta::specta]
#[tauri::command]
pub async fn create_folder(
    pool: State<'_, SqlitePool>,
    name: String,
) -> crate::error::AryaResult<Folder> {
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err("folder name is required".into());
    }
    sqlx::query_as::<_, Folder>(
        "INSERT INTO folders (id, name, created_at)
         VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
         RETURNING id, name, created_at",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(&name)
    .fetch_one(&*pool)
    .await
    .map_err(crate::error::AryaError::from_display)
}

#[specta::specta]
#[tauri::command]
pub async fn list_folders(pool: State<'_, SqlitePool>) -> crate::error::AryaResult<Vec<Folder>> {
    sqlx::query_as::<_, Folder>("SELECT id, name, created_at FROM folders ORDER BY name")
        .fetch_all(&*pool)
        .await
        .map_err(crate::error::AryaError::from_display)
}

#[specta::specta]
#[tauri::command]
pub async fn rename_folder(
    pool: State<'_, SqlitePool>,
    id: String,
    name: String,
) -> crate::error::AryaResult<()> {
    sqlx::query("UPDATE folders SET name = ?2 WHERE id = ?1")
        .bind(id)
        .bind(name.trim())
        .execute(&*pool)
        .await
        .map(|_| ())
        .map_err(crate::error::AryaError::from_display)
}

/// Deletes a folder; notes inside revert to no folder. The detach + delete run
/// in one transaction so a crash between them can't leave dangling folder ids
/// (the FK's ON DELETE SET NULL is a second, row-level backstop).
#[specta::specta]
#[tauri::command]
pub async fn delete_folder(
    pool: State<'_, SqlitePool>,
    id: String,
) -> crate::error::AryaResult<()> {
    let mut tx = pool
        .begin()
        .await
        .map_err(crate::error::AryaError::from_display)?;
    sqlx::query("UPDATE notes SET folder_id = NULL WHERE folder_id = ?1")
        .bind(&id)
        .execute(&mut *tx)
        .await
        .map_err(crate::error::AryaError::from_display)?;
    sqlx::query("DELETE FROM folders WHERE id = ?1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(crate::error::AryaError::from_display)?;
    tx.commit()
        .await
        .map_err(crate::error::AryaError::from_display)
}

#[specta::specta]
#[tauri::command]
pub async fn assign_note_to_folder(
    pool: State<'_, SqlitePool>,
    note_id: String,
    folder_id: Option<String>,
) -> crate::error::AryaResult<()> {
    sqlx::query("UPDATE notes SET folder_id = ?2 WHERE id = ?1")
        .bind(note_id)
        .bind(folder_id)
        .execute(&*pool)
        .await
        .map(|_| ())
        .map_err(crate::error::AryaError::from_display)
}

/// One confirmed move from the AI-sort review: a note into an existing folder.
#[derive(Debug, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct FolderAssignment {
    pub note_id: String,
    pub folder_id: String,
}

/// Apply several folder moves in one transaction — the confirmed output of AI
/// sort. All-or-nothing, so a mid-apply failure can't leave notes half-moved.
#[specta::specta]
#[tauri::command]
pub async fn assign_notes_to_folders(
    pool: State<'_, SqlitePool>,
    assignments: Vec<FolderAssignment>,
) -> crate::error::AryaResult<()> {
    let mut tx = pool
        .begin()
        .await
        .map_err(crate::error::AryaError::from_display)?;
    for a in &assignments {
        sqlx::query("UPDATE notes SET folder_id = ?2 WHERE id = ?1")
            .bind(&a.note_id)
            .bind(&a.folder_id)
            .execute(&mut *tx)
            .await
            .map_err(crate::error::AryaError::from_display)?;
    }
    tx.commit()
        .await
        .map_err(crate::error::AryaError::from_display)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_pool;

    #[tokio::test]
    async fn stale_editor_revision_cannot_overwrite_a_newer_note() {
        let pool = test_pool().await;
        let note = insert_note(&pool, "Initial").await.unwrap();
        let revision = fetch_note_detail(&pool, &note.id).await.unwrap().revision;
        let next = save_note_revision(
            &pool,
            &note.id,
            Some("Newer"),
            None,
            None,
            None,
            Some(revision),
        )
        .await
        .unwrap();
        assert_eq!(next, revision + 1);
        assert!(save_note_revision(
            &pool,
            &note.id,
            Some("Stale"),
            None,
            None,
            None,
            Some(revision)
        )
        .await
        .is_err());
        update_note_fields(&pool, &note.id, Some("Generator"), None, None, None)
            .await
            .unwrap();
        assert!(save_note_revision(
            &pool,
            &note.id,
            Some("Stale again"),
            None,
            None,
            None,
            Some(next)
        )
        .await
        .is_err());
        assert_eq!(
            fetch_note_detail(&pool, &note.id).await.unwrap().title,
            "Generator"
        );
    }

    #[test]
    fn title_from_text_uses_first_line_capped() {
        assert_eq!(title_from_text("  \n Grocery list \n eggs"), "Grocery list");
        assert_eq!(title_from_text("   "), "New note");
        let long = "word ".repeat(30);
        let out = title_from_text(&long);
        assert!(out.chars().count() <= 61 && out.ends_with('…'));
    }

    #[tokio::test]
    async fn insert_then_fetch_round_trips() {
        let pool = test_pool().await;
        let created = insert_note(&pool, "First note").await.expect("insert");
        assert_eq!(created.title, "First note");
        let notes = fetch_notes(&pool).await.expect("fetch");
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].id, created.id);
        assert_eq!(notes[0].processing_status, "idle");
    }

    #[tokio::test]
    async fn document_json_defaults_empty_and_round_trips() {
        let pool = test_pool().await;
        let n = insert_note(&pool, "doc").await.unwrap();
        // Legacy default: no rich document yet, empty body.
        let d = fetch_note_detail(&pool, &n.id).await.unwrap();
        assert_eq!(d.document_json, "");
        assert_eq!(d.body_md, "");

        // Save block-JSON + its markdown projection; a None field (manual_notes)
        // is left untouched.
        update_note_fields(
            &pool,
            &n.id,
            None,
            Some("# Title\n\nbody"),
            None,
            Some(r#"[{"type":"heading"}]"#),
        )
        .await
        .unwrap();
        let d2 = fetch_note_detail(&pool, &n.id).await.unwrap();
        assert_eq!(d2.document_json, r#"[{"type":"heading"}]"#);
        assert_eq!(d2.body_md, "# Title\n\nbody");
        assert_eq!(d2.manual_notes, "");
    }

    #[tokio::test]
    async fn child_note_nests_under_its_parent() {
        let pool = test_pool().await;
        let parent = insert_note(&pool, "Parent").await.unwrap();
        let child = insert_note_under(&pool, "Child", Some(&parent.id))
            .await
            .unwrap();
        let notes = fetch_notes(&pool).await.unwrap();
        let child_row = notes.iter().find(|n| n.id == child.id).unwrap();
        assert_eq!(
            child_row.parent_note_id.as_deref(),
            Some(parent.id.as_str())
        );
        let parent_row = notes.iter().find(|n| n.id == parent.id).unwrap();
        assert_eq!(parent_row.parent_note_id, None);
    }

    #[tokio::test]
    async fn descendant_ids_walks_the_whole_subtree() {
        let pool = test_pool().await;
        let a = insert_note(&pool, "A").await.unwrap();
        let b = insert_note_under(&pool, "B", Some(&a.id)).await.unwrap();
        let c = insert_note_under(&pool, "C", Some(&b.id)).await.unwrap();
        let d = insert_note(&pool, "D").await.unwrap(); // unrelated top-level
        let mut desc = descendant_ids(&pool, &a.id).await.unwrap();
        desc.sort();
        let mut expected = vec![b.id.clone(), c.id.clone()];
        expected.sort();
        assert_eq!(desc, expected);
        assert!(!desc.contains(&d.id));
    }

    #[tokio::test]
    async fn moving_a_page_into_its_own_subtree_is_rejected() {
        let pool = test_pool().await;
        let a = insert_note(&pool, "A").await.unwrap();
        let b = insert_note_under(&pool, "B", Some(&a.id)).await.unwrap();
        let c = insert_note_under(&pool, "C", Some(&b.id)).await.unwrap();

        // A -> B -> C: making A a child of C would create a cycle.
        let err = set_note_parent_inner(&pool, &a.id, Some(&c.id))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("own subtree"),
            "unexpected error: {err}"
        );

        // The move was rejected: A is still a root.
        let notes = fetch_notes(&pool).await.unwrap();
        let a_row = notes.iter().find(|n| n.id == a.id).unwrap();
        assert_eq!(a_row.parent_note_id, None);
    }

    #[tokio::test]
    async fn deleting_a_parent_removes_its_subtree_and_files() {
        // Verifies the parent_note_id ON DELETE CASCADE *and* that the subtree's
        // files are collected + removed even for a deep descendant.
        let pool = test_pool().await;
        let dir = std::env::temp_dir().join(format!("arya-nest-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let parent = insert_note(&pool, "Parent").await.unwrap();
        let child = insert_note_under(&pool, "Child", Some(&parent.id))
            .await
            .unwrap();
        let grandchild = insert_note_under(&pool, "Grandchild", Some(&child.id))
            .await
            .unwrap();

        let attach = dir.join("deep.pdf");
        std::fs::write(&attach, b"pdf").unwrap();
        sqlx::query(
            "INSERT INTO note_attachments (id, note_id, name, path, size_bytes, created_at)
             VALUES ('a1', ?1, 'deep.pdf', ?2, 3, strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
        )
        .bind(&grandchild.id)
        .bind(attach.to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();

        delete_note_inner(&pool, &parent.id)
            .await
            .expect("delete subtree");

        assert!(
            fetch_notes(&pool).await.unwrap().is_empty(),
            "the whole subtree cascaded away"
        );
        assert!(!attach.exists(), "the grandchild's file was removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn folders_assign_and_delete_detaches_notes() {
        let pool = test_pool().await;
        let note = insert_note(&pool, "n").await.unwrap();
        let folder = sqlx::query_as::<_, Folder>(
            "INSERT INTO folders (id, name, created_at)
             VALUES ('f1', 'Work', strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
             RETURNING id, name, created_at",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE notes SET folder_id = ?2 WHERE id = ?1")
            .bind(&note.id)
            .bind(&folder.id)
            .execute(&pool)
            .await
            .unwrap();
        // Detach + delete.
        sqlx::query("UPDATE notes SET folder_id = NULL WHERE folder_id = 'f1'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM folders WHERE id = 'f1'")
            .execute(&pool)
            .await
            .unwrap();
        let notes = fetch_notes(&pool).await.unwrap();
        assert_eq!(notes[0].folder_id, None);
    }

    #[tokio::test]
    async fn assigning_a_note_to_a_missing_folder_is_rejected() {
        let pool = test_pool().await;
        let note = insert_note(&pool, "n").await.unwrap();
        // No folder 'missing' exists → the FK must reject the assignment.
        let res = sqlx::query("UPDATE notes SET folder_id = ?2 WHERE id = ?1")
            .bind(&note.id)
            .bind("missing")
            .execute(&pool)
            .await;
        assert!(res.is_err(), "the folder FK must reject a dangling id");
        let notes = fetch_notes(&pool).await.unwrap();
        assert_eq!(notes[0].folder_id, None, "the note stays unfiled");
    }

    #[tokio::test]
    async fn turns_round_trip_for_note() {
        let pool = test_pool().await;
        let note = insert_note(&pool, "with turns").await.unwrap();
        sqlx::query(
            "INSERT INTO transcript_turns (id, note_id, source, turn_index, start_ms, end_ms, text)
             VALUES ('t1', ?1, 'microphone', 0, 0, 1500, 'hello world')",
        )
        .bind(&note.id)
        .execute(&pool)
        .await
        .unwrap();
        let turns = sqlx::query_as::<_, TranscriptTurn>(
            "SELECT turn_index, source, start_ms, end_ms, speaker, text
             FROM transcript_turns WHERE note_id = ?1 ORDER BY turn_index",
        )
        .bind(&note.id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].text, "hello world");
        assert_eq!(turns[0].end_ms, 1500);
    }

    #[tokio::test]
    async fn search_matches_title_body_and_transcript_newest_first() {
        let pool = test_pool().await;
        let a = insert_note(&pool, "Budget planning").await.unwrap(); // title match
        let b = insert_note(&pool, "Random note").await.unwrap(); // body match
        let c = insert_note(&pool, "Team meeting").await.unwrap(); // transcript match
        let d = insert_note(&pool, "Unrelated").await.unwrap(); // no match
        for (id, ts) in [
            (&a.id, "2026-01-01T00:00:01.000Z"),
            (&b.id, "2026-01-01T00:00:02.000Z"),
            (&c.id, "2026-01-01T00:00:03.000Z"),
            (&d.id, "2026-01-01T00:00:04.000Z"),
        ] {
            sqlx::query("UPDATE notes SET created_at = ?2 WHERE id = ?1")
                .bind(id)
                .bind(ts)
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query("UPDATE notes SET body_md = 'quarterly budget review' WHERE id = ?1")
            .bind(&b.id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO transcript_turns (id, note_id, source, turn_index, start_ms, end_ms, text)
             VALUES ('t1', ?1, 'microphone', 0, 0, 1000, 'we discussed the budget')",
        )
        .bind(&c.id)
        .execute(&pool)
        .await
        .unwrap();

        let hits = search_notes_query(&pool, "budget").await.unwrap();
        let ids: Vec<String> = hits.iter().map(|n| n.id.clone()).collect();
        assert_eq!(hits.len(), 3, "title, body, and transcript matches");
        // Newest-first: c (00:03) → b (00:02) → a (00:01); d excluded.
        assert_eq!(ids, vec![c.id.clone(), b.id.clone(), a.id.clone()]);

        assert!(search_notes_query(&pool, "zzz-nope")
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn delete_all_notes_clears_rows_cascades_and_removes_files() {
        let pool = test_pool().await;
        let dir = std::env::temp_dir().join(format!("arya-del-all-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // Note A: an attachment on disk. Note B: a recording session with an
        // audio artifact on disk. Both files must be gone after delete-all.
        let a = insert_note(&pool, "A").await.unwrap();
        let b = insert_note(&pool, "B").await.unwrap();
        let attach = dir.join("report.pdf");
        let audio = dir.join("mic.wav");
        std::fs::write(&attach, b"pdf").unwrap();
        std::fs::write(&audio, b"wav").unwrap();

        sqlx::query(
            "INSERT INTO note_attachments (id, note_id, name, path, size_bytes, created_at)
             VALUES ('att1', ?1, 'report.pdf', ?2, 3, strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
        )
        .bind(&a.id)
        .bind(attach.to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO recording_sessions
                (id, note_id, status, source_mode, sample_rate, channels, started_at, updated_at)
             VALUES ('sess1', ?1, 'finished', 'microphone-only', 16000, 1,
                     strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
        )
        .bind(&b.id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO audio_artifacts (id, session_id, source, path, status, size_bytes, created_at)
             VALUES ('art1', 'sess1', 'microphone', ?1, 'final', 3, strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
        )
        .bind(audio.to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();

        delete_all_notes_inner(&pool).await.expect("delete all");

        assert!(fetch_notes(&pool).await.unwrap().is_empty(), "notes gone");
        // Children cascade away with their notes.
        let attach_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM note_attachments")
            .fetch_one(&pool)
            .await
            .unwrap();
        let artifact_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audio_artifacts")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!((attach_rows, artifact_rows), (0, 0), "children cascaded");
        // And their files are unlinked from disk.
        assert!(!attach.exists(), "attachment file removed");
        assert!(!audio.exists(), "audio file removed");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
