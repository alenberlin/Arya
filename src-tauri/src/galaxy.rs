//! The Galaxy knowledge-graph assembly (F10).
//!
//! Builds a node+edge graph of the pages and conversations the user keeps:
//! notes (a "meeting" is a note with a transcript — same kind), mind maps,
//! agent chats and Knowledge chats. Each kind is a separately-filterable layer
//! in the UI. Dictations are left out: they are thousands of short, unlinked
//! utterances that buried everything else (the owner's call, 2026-12-11), and
//! they have their own history screen. Edges come from three sources: `mention`/manual
//! edges in the `links` table (the `@`-mentions), structural `child` edges from
//! note nesting, and — best-effort, only when the local embeddings exist —
//! `semantic` edges from cosine similarity over `rag_chunks` (per-node averaged
//! vector, top-K neighbours). Without an Ollama reindex the semantic layer is
//! simply empty; the mention/structural graph always renders. Node ids are
//! composite: `"<kind>:<uuid>"`.

use std::collections::{HashMap, HashSet};

use serde::Serialize;
use sqlx::SqlitePool;
use tauri::State;

use crate::vecmath::{blob_to_f32, cosine};

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct GraphNode {
    pub id: String,
    pub kind: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct GraphEdge {
    pub source: String,
    pub target: String,
    pub relation: String,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct Graph {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
}

/// How many nearest neighbours each node links to semantically, and the minimum
/// cosine similarity — a per-node top-K window (not a global threshold) so a
/// homogeneous corpus doesn't collapse into a fully-connected "hairball".
const SEMANTIC_TOP_K: usize = 3;
const SEMANTIC_MIN: f32 = 0.75;

/// A compact node label from free text: first non-empty line, whitespace
/// collapsed, capped so a long dictation/chat title stays a readable star
/// label. Falls back when the text is blank.
fn short_label(text: &str, fallback: &str) -> String {
    let first = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if first.is_empty() {
        return fallback.to_string();
    }
    let collapsed = first.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > 48 {
        let head: String = collapsed.chars().take(48).collect();
        format!("{head}…")
    } else {
        collapsed
    }
}

pub async fn assemble_graph(pool: &SqlitePool) -> Result<Graph, sqlx::Error> {
    let mut nodes: Vec<GraphNode> = Vec::new();
    let mut node_ids: HashSet<String> = HashSet::new();

    let notes: Vec<(String, String)> = sqlx::query_as("SELECT id, title FROM notes")
        .fetch_all(pool)
        .await?;
    for (id, title) in notes {
        let cid = format!("note:{id}");
        node_ids.insert(cid.clone());
        let label = if title.trim().is_empty() {
            "Untitled".to_string()
        } else {
            title
        };
        nodes.push(GraphNode {
            id: cid,
            kind: "note".into(),
            label,
        });
    }

    let mindmaps: Vec<(String, String)> = sqlx::query_as("SELECT id, title FROM mindmaps")
        .fetch_all(pool)
        .await?;
    for (id, title) in mindmaps {
        let cid = format!("mindmap:{id}");
        node_ids.insert(cid.clone());
        let label = if title.trim().is_empty() {
            "Untitled map".to_string()
        } else {
            title
        };
        nodes.push(GraphNode {
            id: cid,
            kind: "mindmap".into(),
            label,
        });
    }

    // Agent chats: one node per conversation, labelled by session title.
    let sessions: Vec<(String, String)> = sqlx::query_as("SELECT id, title FROM agent_sessions")
        .fetch_all(pool)
        .await?;
    for (id, title) in sessions {
        let cid = format!("agent:{id}");
        node_ids.insert(cid.clone());
        nodes.push(GraphNode {
            id: cid,
            kind: "agent".into(),
            label: short_label(&title, "Chat"),
        });
    }

    // Knowledge chats: one node per conversation with a collection.
    let kb_chats: Vec<(String, String)> = sqlx::query_as("SELECT id, title FROM kb_sessions")
        .fetch_all(pool)
        .await?;
    for (id, title) in kb_chats {
        let cid = format!("kbchat:{id}");
        node_ids.insert(cid.clone());
        nodes.push(GraphNode {
            id: cid,
            kind: "kbchat".into(),
            label: short_label(&title, "Knowledge chat"),
        });
    }

    let mut edges: Vec<GraphEdge> = Vec::new();
    let mut seen: HashSet<(String, String, String)> = HashSet::new();

    // `links` table edges (mentions, manual, agent, …).
    let links: Vec<(String, String, String, String, String)> = sqlx::query_as(
        "SELECT source_kind, source_id, target_kind, target_id, relation FROM links",
    )
    .fetch_all(pool)
    .await?;
    for (sk, si, tk, ti, relation) in links {
        let s = format!("{sk}:{si}");
        let t = format!("{tk}:{ti}");
        if s != t
            && node_ids.contains(&s)
            && node_ids.contains(&t)
            && seen.insert((s.clone(), t.clone(), relation.clone()))
        {
            edges.push(GraphEdge {
                source: s,
                target: t,
                relation,
            });
        }
    }

    // Structural: note nesting → parent → child.
    let nesting: Vec<(String, String)> =
        sqlx::query_as("SELECT parent_note_id, id FROM notes WHERE parent_note_id IS NOT NULL")
            .fetch_all(pool)
            .await?;
    for (parent, child) in nesting {
        let s = format!("note:{parent}");
        let t = format!("note:{child}");
        if node_ids.contains(&s)
            && node_ids.contains(&t)
            && seen.insert((s.clone(), t.clone(), "child".to_string()))
        {
            edges.push(GraphEdge {
                source: s,
                target: t,
                relation: "child".into(),
            });
        }
    }

    add_semantic_edges(pool, &node_ids, &mut edges, &mut seen).await?;
    Ok(Graph { nodes, edges })
}

/// The Galaxy node a workspace-index chunk belongs to. The index files agent
/// chats as `session` and a meeting's transcript as `transcript` under its
/// note's id; other kinds (dictations) have no star.
fn chunk_node(source_kind: &str, source_id: &str) -> Option<String> {
    let kind = match source_kind {
        "note" | "transcript" => "note",
        "session" => "agent",
        _ => return None,
    };
    Some(format!("{kind}:{source_id}"))
}

/// Whether a chunk holds nothing but its own title. Every empty "New note"
/// embeds to the same point, so such chunks would link unrelated empty notes
/// as "similar"; they say nothing about a topic.
fn is_title_only(title: &str, content: &str) -> bool {
    content.split_whitespace().eq(title.split_whitespace())
}

/// Add best-effort semantic edges between notes and agent chats. No-op when
/// there are no embeddings (the local index hasn't been built), so the graph
/// degrades to structural + mention edges offline.
async fn add_semantic_edges(
    pool: &SqlitePool,
    node_ids: &HashSet<String>,
    edges: &mut Vec<GraphEdge>,
    seen: &mut HashSet<(String, String, String)>,
) -> Result<(), sqlx::Error> {
    let chunks: Vec<(String, String, String, String, Vec<u8>)> = sqlx::query_as(
        "SELECT source_kind, source_id, title, content, embedding FROM rag_chunks
         WHERE source_kind IN ('note', 'transcript', 'session')",
    )
    .fetch_all(pool)
    .await?;

    // Average each node's chunk embeddings into one vector.
    let mut sums: HashMap<String, (Vec<f32>, usize)> = HashMap::new();
    for (kind, id, title, content, blob) in chunks {
        if is_title_only(&title, &content) {
            continue;
        }
        let Some(cid) = chunk_node(&kind, &id) else {
            continue;
        };
        if !node_ids.contains(&cid) {
            continue;
        }
        let v = blob_to_f32(&blob);
        if v.is_empty() {
            continue;
        }
        let entry = sums.entry(cid).or_insert_with(|| (vec![0.0; v.len()], 0));
        if entry.0.len() == v.len() {
            for (acc, x) in entry.0.iter_mut().zip(v.iter()) {
                *acc += x;
            }
            entry.1 += 1;
        }
    }
    let vectors: Vec<(String, Vec<f32>)> = sums
        .into_iter()
        .filter(|(_, (_, n))| *n > 0)
        .map(|(id, (sum, n))| (id, sum.iter().map(|x| x / n as f32).collect()))
        .collect();

    // The O(N²) cosine scoring is CPU-bound; run it on a blocking thread so a
    // large workspace never stalls the async runtime's other commands.
    let candidates = tokio::task::spawn_blocking(move || semantic_edge_candidates(&vectors))
        .await
        .map_err(|e| sqlx::Error::Protocol(format!("semantic edge worker panicked: {e}")))?;
    for e in candidates {
        if seen.insert((e.source.clone(), e.target.clone(), e.relation.clone())) {
            edges.push(e);
        }
    }
    Ok(())
}

/// Pure CPU-bound cosine scoring: link each note to its top-K nearest
/// neighbours (undirected, deduped). Extracted so the O(N²) loop can run off
/// the async runtime.
fn semantic_edge_candidates(vectors: &[(String, Vec<f32>)]) -> Vec<GraphEdge> {
    let mut seen: HashSet<(String, String, String)> = HashSet::new();
    let mut out = Vec::new();
    for (i, (id_a, va)) in vectors.iter().enumerate() {
        let mut sims: Vec<(f32, &String)> = vectors
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != i)
            .map(|(_, (id_b, vb))| (cosine(va, vb), id_b))
            .filter(|(s, _)| *s >= SEMANTIC_MIN)
            .collect();
        sims.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        for (_, id_b) in sims.into_iter().take(SEMANTIC_TOP_K) {
            let (s, t) = if id_a < id_b {
                (id_a.clone(), id_b.clone())
            } else {
                (id_b.clone(), id_a.clone())
            };
            if seen.insert((s.clone(), t.clone(), "semantic".to_string())) {
                out.push(GraphEdge {
                    source: s,
                    target: t,
                    relation: "semantic".into(),
                });
            }
        }
    }
    out
}

/// Assemble the Galaxy graph for the whole workspace (F10).
#[specta::specta]
#[tauri::command]
pub async fn galaxy_graph(pool: State<'_, SqlitePool>) -> crate::error::AryaResult<Graph> {
    assemble_graph(&pool)
        .await
        .map_err(crate::error::AryaError::from_display)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_pool;

    #[tokio::test]
    async fn assembles_nodes_and_edges_from_links_and_nesting() {
        let pool = test_pool().await;
        let a = crate::notes::insert_note(&pool, "A").await.unwrap();
        let b = crate::notes::insert_note_under(&pool, "B", Some(&a.id))
            .await
            .unwrap();
        crate::links::insert_link(&pool, "note", &a.id, "note", &b.id, "mention", "user", 1.0)
            .await
            .unwrap();

        let g = assemble_graph(&pool).await.unwrap();
        assert_eq!(g.nodes.len(), 2);
        assert!(g.nodes.iter().all(|n| n.kind == "note"));
        assert!(
            g.edges
                .iter()
                .any(|e| e.relation == "mention" && e.source == format!("note:{}", a.id)),
            "mention edge from the links table"
        );
        assert!(
            g.edges.iter().any(|e| e.relation == "child"),
            "structural nesting edge"
        );
        // No embeddings in the test DB → no semantic edges.
        assert!(!g.edges.iter().any(|e| e.relation == "semantic"));
    }

    #[tokio::test]
    async fn every_kind_of_page_and_chat_becomes_a_star_but_dictations_do_not() {
        let pool = test_pool().await;
        let note = crate::notes::insert_note(&pool, "Real note").await.unwrap();
        sqlx::query(
            "INSERT INTO mindmaps (id, title, doc_json, created_at, updated_at)
             VALUES ('m1', 'My map', '', '2026-01-01', '2026-01-01')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO dictation_history (id, raw_text, clean_text, duration_ms, asr_ms, created_at)
             VALUES ('d1', 'raw', 'A quick spoken thought', 100, 50, '2026-01-01')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO agent_sessions (id, title, model, mode, created_at, updated_at)
             VALUES ('s1', 'Refactor plan', 'local', 'sandboxed', '2026-01-01', '2026-01-01')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO kb_collections (id, name) VALUES ('c1', 'Bodybuilding')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO kb_sessions (id, collection_id, title)
             VALUES ('k1', 'c1', 'How often should I train?')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let g = assemble_graph(&pool).await.unwrap();
        assert!(g.nodes.iter().any(|n| n.id == format!("note:{}", note.id)));
        assert!(g
            .nodes
            .iter()
            .any(|n| n.kind == "mindmap" && n.id == "mindmap:m1"));
        assert!(
            g.nodes
                .iter()
                .any(|n| n.kind == "agent" && n.id == "agent:s1"),
            "agent chats are stars"
        );
        let chat = g
            .nodes
            .iter()
            .find(|n| n.id == "kbchat:k1")
            .expect("a Knowledge chat is a star");
        assert_eq!(chat.kind, "kbchat");
        assert_eq!(chat.label, "How often should I train?");
        assert!(
            !g.nodes.iter().any(|n| n.kind == "dictation"),
            "dictations stay in Dictation; thousands of unlinked dots buried the rest"
        );
    }

    /// Stores one embedding chunk the way the workspace index does.
    async fn embed_chunk(pool: &SqlitePool, kind: &str, id: &str, vector: &[f32]) {
        embed_text(pool, kind, id, "t", "c", vector).await;
    }

    async fn embed_text(
        pool: &SqlitePool,
        kind: &str,
        id: &str,
        title: &str,
        content: &str,
        vector: &[f32],
    ) {
        sqlx::query(
            "INSERT INTO rag_chunks (id, source_kind, source_id, title, content, embedding, model, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'test', 'now')",
        )
        .bind(format!("{kind}-{id}"))
        .bind(kind)
        .bind(id)
        .bind(title)
        .bind(content)
        .bind(crate::vecmath::f32_to_blob(vector))
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn agent_chats_and_meeting_transcripts_take_part_in_similar_links() {
        let pool = test_pool().await;
        let note = crate::notes::insert_note(&pool, "Training log")
            .await
            .unwrap();
        let meeting = crate::notes::insert_note(&pool, "Coach call")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO agent_sessions (id, title, model, mode, created_at, updated_at)
             VALUES ('s1', 'Plan my week', 'local', 'sandboxed', '2026-01-01', '2026-01-01')",
        )
        .execute(&pool)
        .await
        .unwrap();
        // The index files agent chats under "session" and a meeting's transcript
        // under "transcript" with the note's id; both are the same stars here.
        embed_chunk(&pool, "note", &note.id, &[1.0, 0.0, 0.0]).await;
        embed_chunk(&pool, "session", "s1", &[0.99, 0.1, 0.0]).await;
        embed_chunk(&pool, "transcript", &meeting.id, &[0.98, 0.0, 0.1]).await;

        let g = assemble_graph(&pool).await.unwrap();
        let similar = |a: &str, b: &str| {
            g.edges.iter().any(|e| {
                e.relation == "semantic"
                    && ((e.source == a && e.target == b) || (e.source == b && e.target == a))
            })
        };
        let note_id = format!("note:{}", note.id);
        let meeting_id = format!("note:{}", meeting.id);
        assert!(similar(&note_id, "agent:s1"), "{:?}", g.edges);
        assert!(similar(&note_id, &meeting_id), "{:?}", g.edges);
    }

    #[tokio::test]
    async fn empty_notes_are_not_similar_just_because_they_share_a_title() {
        let pool = test_pool().await;
        let a = crate::notes::insert_note(&pool, "New note").await.unwrap();
        let b = crate::notes::insert_note(&pool, "New note").await.unwrap();
        let c = crate::notes::insert_note(&pool, "Squats").await.unwrap();
        let d = crate::notes::insert_note(&pool, "Leg day").await.unwrap();
        // Title-only chunks embed to the same point, as they do in a real index.
        embed_text(&pool, "note", &a.id, "New note", "New note", &[0.0, 1.0]).await;
        embed_text(&pool, "note", &b.id, "New note", " New note ", &[0.0, 1.0]).await;
        embed_text(
            &pool,
            "note",
            &c.id,
            "Squats",
            "Squats\n5 x 5 at RPE 8",
            &[1.0, 0.0],
        )
        .await;
        embed_text(
            &pool,
            "note",
            &d.id,
            "Leg day",
            "Leg day\nSquats, lunges",
            &[0.99, 0.1],
        )
        .await;

        let g = assemble_graph(&pool).await.unwrap();
        let semantic: Vec<_> = g
            .edges
            .iter()
            .filter(|e| e.relation == "semantic")
            .collect();
        assert_eq!(semantic.len(), 1, "{semantic:?}");
        let ends = [&semantic[0].source, &semantic[0].target];
        assert!(
            ends.contains(&&format!("note:{}", c.id)) && ends.contains(&&format!("note:{}", d.id))
        );
    }

    #[test]
    fn short_label_takes_first_line_and_caps_length() {
        assert_eq!(short_label("  \n  hello world \n more", "x"), "hello world");
        assert_eq!(short_label("   ", "Chat"), "Chat");
        let long = "a".repeat(60);
        let out = short_label(&long, "x");
        assert_eq!(out.chars().count(), 49); // 48 + ellipsis
        assert!(out.ends_with('…'));
    }
}
