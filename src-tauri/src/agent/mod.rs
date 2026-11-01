//! The Arya agent: our own model-agnostic runtime (TypeScript sidecar on the
//! Vercel AI SDK), spawned per write-mode, Seatbelt-jailed by default.

pub mod commands;
pub mod ecosystem;
mod persistence;
pub mod sidecar;
pub use sidecar::run_bundle_smoke_if_requested;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use sqlx::SqlitePool;
use tauri::{AppHandle, Emitter, Manager};

use sidecar::{Sidecar, WriteMode};

/// Holds the running sidecars (one per write-mode) plus per-session
/// accumulation buffers used to persist assistant turns.
#[derive(Default)]
pub struct AgentRuntime {
    sidecars: Mutex<HashMap<WriteMode, Arc<Sidecar>>>,
    accumulators: Mutex<HashMap<String, TurnAccumulator>>,
    persistence_lock: tokio::sync::Mutex<()>,
    /// Bumped whenever a sidecar is (re)spawned; the scheduler watches it to
    /// reconnect MCP servers into a freshly spawned sidecar.
    spawn_generation: AtomicU64,
    /// Set when persisted MCP servers should be (re)connected but no sidecar
    /// is alive yet. The first `get_or_spawn` (or the scheduler tick) drains
    /// this so the sidecar boots up with MCP tools ready. Keeps startup off
    /// the critical path — a user who only records notes never spawns the
    /// sidecar just to satisfy a reconnect-all that would have no listener.
    mcp_pending: AtomicBool,
}

#[derive(Default, Clone)]
struct TurnAccumulator {
    text: String,
    tools: Vec<Value>,
    id: String,
    terminal: Option<Value>,
}

impl AgentRuntime {
    /// Returns (spawning on demand) an `Arc` to the sidecar for `mode`. The
    /// map lock is held only long enough to look up or insert; the caller
    /// makes the blocking round-trip against the returned handle with no lock
    /// held, so cancel/steer on the same mode never wait behind a long call.
    fn get_or_spawn(
        &self,
        app: &AppHandle,
        mode: WriteMode,
    ) -> crate::error::AryaResult<Arc<Sidecar>> {
        {
            let mut guard = self.sidecars.lock().expect("sidecars lock");
            if let Some(existing) = guard.get(&mode) {
                if existing.is_alive() {
                    return Ok(Arc::clone(existing));
                }
                guard.remove(&mode);
            }
        }
        let script = sidecar::sidecar_script()?;
        let workspace = agent_workspace(app)?;
        let app_for_events = app.clone();
        let app_for_context = app.clone();
        let sidecar = Arc::new(Sidecar::spawn(
            &script,
            mode,
            &workspace,
            move |params| {
                handle_event(&app_for_events, &params);
            },
            move |query, limit| {
                // Answer the agent's search_workspace tool via local RAG.
                let pool = app_for_context.state::<SqlitePool>().inner().clone();
                let hits = crate::rag::commands::search_blocking(&pool, &query, limit as usize)?;
                Ok(serde_json::json!({ "hits": hits }))
            },
        )?);
        self.spawn_generation.fetch_add(1, Ordering::SeqCst);
        let mut guard = self.sidecars.lock().expect("sidecars lock");
        // Another thread may have spawned concurrently; keep whichever is in
        // the map so both callers talk to the same process.
        let entry = guard.entry(mode).or_insert_with(|| Arc::clone(&sidecar));
        Ok(Arc::clone(entry))
    }

    /// Spawns the sidecar for `mode` if it isn't already running.
    pub fn ensure(&self, app: &AppHandle, mode: WriteMode) -> crate::error::AryaResult<()> {
        self.get_or_spawn(app, mode).map(|_| ())
    }

    /// Monotonic counter of sidecar (re)spawns, used by the scheduler to know
    /// when to reconnect MCP servers into a fresh sidecar.
    pub fn spawn_generation(&self) -> u64 {
        self.spawn_generation.load(Ordering::SeqCst)
    }

    /// Mark MCP as needing a reconnect on the next sidecar spawn. Used when
    /// the user adds/removes a server, or when the scheduler's startup-time
    /// reconnect-all bails because the sidecar hasn't spawned yet. Cheap;
    /// does not touch the sidecar map.
    pub fn mark_mcp_pending(&self) {
        self.mcp_pending.store(true, Ordering::SeqCst);
    }

    /// True iff a sidecar for `mode` is alive right now. Non-spawning — the
    /// only purpose is to let callers like `reconnect_all` decide whether to
    /// connect MCP now or just flag it for the next spawn.
    pub fn sidecar_alive(&self, mode: WriteMode) -> bool {
        let guard = self.sidecars.lock().expect("sidecars lock");
        guard.get(&mode).map(|s| s.is_alive()).unwrap_or(false)
    }

    /// Atomically test-and-clear the MCP-pending flag. Callers should drain
    /// it whenever they have a live sidecar for the only mode we ship
    /// (Sandboxed). The scheduler ticks this on every generation change so
    /// server restarts also pick up new entries.
    pub fn take_mcp_pending(&self) -> bool {
        self.mcp_pending.swap(false, Ordering::SeqCst)
    }

    /// Drop every running sidecar so the next agent call respawns it with a
    /// fresh environment. Called when the user changes their cloud API keys so
    /// the agent gains (or loses) direct-provider models without an app restart.
    /// Each dropped `Sidecar` kills its child process via `Drop`. Also re-arms
    /// the MCP reconnect so the freshly spawned sidecar picks up servers.
    pub fn reset_sidecars(&self) {
        self.sidecars.lock().expect("sidecars lock").clear();
        self.mark_mcp_pending();
    }

    pub fn request(
        &self,
        app: &AppHandle,
        mode: WriteMode,
        method: &str,
        params: Value,
    ) -> crate::error::AryaResult<Value> {
        let sidecar = self.get_or_spawn(app, mode)?;
        // No map lock held here — the blocking round-trip can't serialize
        // other commands (cancel/steer) for this mode.
        sidecar.request(
            "providers.configure",
            serde_json::json!({ "ollamaUrl": crate::provider::ollama_url() }),
        )?;
        sidecar.request(method, params)
    }

    /// Best-effort session teardown without spawning a sidecar just to end it.
    pub fn end_session_if_running(&self, mode: WriteMode, session_id: &str) {
        let sidecar = {
            let mut guard = self.sidecars.lock().expect("sidecars lock");
            match guard.get(&mode) {
                Some(existing) if existing.is_alive() => Some(Arc::clone(existing)),
                Some(_) => {
                    guard.remove(&mode);
                    None
                }
                None => None,
            }
        };
        if let Some(sidecar) = sidecar {
            let _ = sidecar.request(
                "session.end",
                serde_json::json!({ "sessionId": session_id }),
            );
        }
        self.clear_session_state(session_id);
    }

    /// Flush failed completions and replay interrupted turns before exposing history.
    pub async fn recover_pending(
        &self,
        app: &AppHandle,
        pool: &SqlitePool,
    ) -> crate::error::AryaResult<()> {
        let dir = agent_pending_dir(app)?;
        self.recover_pending_at(&dir, pool).await
    }

    async fn recover_pending_at(
        &self,
        dir: &std::path::Path,
        pool: &SqlitePool,
    ) -> crate::error::AryaResult<()> {
        let _persistence = self.persistence_lock.lock().await;
        let sidecar_alive = self.sidecar_alive(WriteMode::Sandboxed);
        let snapshots: Vec<(String, TurnAccumulator)> = self
            .accumulators
            .lock()
            .expect("acc lock")
            .iter()
            .map(|(id, acc)| (id.clone(), acc.clone()))
            .collect();
        for (session_id, acc) in &snapshots {
            if acc.terminal.is_some() || !sidecar_alive {
                let turn = pending_turn(session_id, acc);
                persistence::journal(dir, &turn)?;
                persistence::commit(pool, &turn).await?;
                persistence::remove_journal(dir, &turn.id)?;
                self.remove_completed_accumulator(session_id, &turn.id);
            }
        }
        let active = self
            .accumulators
            .lock()
            .expect("acc lock")
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        persistence::recover(pool, dir, &active).await
    }

    fn remove_completed_accumulator(&self, session_id: &str, turn_id: &str) {
        let mut accumulators = self.accumulators.lock().expect("acc lock");
        if accumulators
            .get(session_id)
            .is_some_and(|acc| acc.id == turn_id)
        {
            accumulators.remove(session_id);
        }
    }

    pub fn clear_session_state(&self, session_id: &str) {
        self.accumulators
            .lock()
            .expect("acc lock")
            .remove(session_id);
    }
}

pub fn agent_workspace(app: &AppHandle) -> crate::error::AryaResult<std::path::PathBuf> {
    Ok(app
        .path()
        .app_data_dir()
        .map_err(crate::error::AryaError::from_display)?
        .join("agent/workspace"))
}

/// Caps so a session that never emits `turn-finished` (sidecar crash, an
/// infinite model loop) can't grow its accumulator without bound.
const MAX_ACC_BYTES: usize = 4 * 1024 * 1024;
const MAX_ACC_TOOLS: usize = 2000;

fn agent_pending_dir(app: &AppHandle) -> crate::error::AryaResult<std::path::PathBuf> {
    Ok(app
        .path()
        .app_data_dir()
        .map_err(crate::error::AryaError::from_display)?
        .join("agent/pending"))
}

fn pending_turn(session_id: &str, acc: &TurnAccumulator) -> persistence::PendingTurn {
    persistence::PendingTurn {
        id: acc.id.clone(),
        session_id: session_id.to_string(),
        content: serde_json::json!({"text":acc.text, "reasoning":Value::Null, "tools":acc.tools}),
        finish_reason: acc
            .terminal
            .as_ref()
            .and_then(|event| event.get("finishReason"))
            .and_then(Value::as_str)
            .unwrap_or("interrupted")
            .to_string(),
    }
}

/// Journals sanitized output before display and acknowledges completion only after commit.
fn handle_event(app: &AppHandle, params: &Value) {
    let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
        return;
    };
    let Some(event) = params.get("event") else {
        return;
    };
    let kind = event.get("kind").and_then(Value::as_str).unwrap_or("");
    let runtime = app.state::<AgentRuntime>();
    // Serialize complete journal/commit/removal transitions with retry and restart recovery.
    let _persistence = tauri::async_runtime::block_on(runtime.persistence_lock.lock());
    let mut accumulators = runtime.accumulators.lock().expect("acc lock");
    let acc = accumulators
        .entry(session_id.to_string())
        .or_insert_with(|| TurnAccumulator {
            id: uuid::Uuid::new_v4().to_string(),
            ..Default::default()
        });
    match kind {
        "text-delta" => {
            if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                if acc.text.len() + delta.len() <= MAX_ACC_BYTES {
                    acc.text.push_str(delta);
                }
            }
        }
        // Reasoning and raw tool payloads are not retained, even from an old sidecar.
        "reasoning-delta" => return,
        "tool-call" => {
            if acc.tools.len() < MAX_ACC_TOOLS {
                let mut tool = event.clone();
                tool["args"] = Value::String("[arguments omitted from history]".into());
                acc.tools.push(tool);
            }
        }
        "tool-result" => {
            for tool in &mut acc.tools {
                if tool.get("callId") == event.get("callId") {
                    tool["result"] = Value::String("[output omitted from history]".into());
                }
            }
        }
        "turn-finished" => acc.terminal = Some(event.clone()),
        _ => {
            drop(accumulators);
            let _ = app.emit("agent:event", params.clone());
            return;
        }
    }
    let snapshot = acc.clone();
    drop(accumulators);
    let result = (|| -> crate::error::AryaResult<()> {
        let dir = agent_pending_dir(app)?;
        let turn = pending_turn(session_id, &snapshot);
        persistence::journal(&dir, &turn)?;
        if kind == "turn-finished" {
            let pool = app.state::<SqlitePool>().inner().clone();
            tauri::async_runtime::block_on(persistence::commit(&pool, &turn))?;
            // A leftover journal is safe: replay uses the stable message UUID.
            if let Err(error) = persistence::remove_journal(&dir, &turn.id) {
                tracing::warn!(%error, "could not remove committed agent journal");
            }
            runtime.remove_completed_accumulator(session_id, &turn.id);
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = app.emit("agent:event", serde_json::json!({"sessionId":session_id,"event":{
            "kind":"persistence-failed", "message":"Agent output could not be saved. Keep this window open, copy the response, and retry saving.",
            "text":snapshot.text, "finished":kind == "turn-finished"
        }}));
        if kind == "turn-finished" {
            return;
        }
    }
    let mut safe_params = params.clone();
    if kind == "tool-call" {
        safe_params["event"]["args"] = Value::String("[arguments omitted from history]".into());
    }
    if kind == "tool-result" {
        safe_params["event"]["result"] = Value::String("[output omitted from history]".into());
    }
    let _ = app.emit("agent:event", safe_params);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_session_state_removes_accumulator() {
        let runtime = AgentRuntime::default();
        runtime.accumulators.lock().unwrap().insert(
            "session-1".to_string(),
            TurnAccumulator {
                text: "partial".to_string(),
                tools: vec![],
                ..Default::default()
            },
        );

        runtime.clear_session_state("session-1");

        assert!(
            !runtime
                .accumulators
                .lock()
                .unwrap()
                .contains_key("session-1"),
            "deleting a session must drop any unfinished assistant-turn buffer"
        );
    }
}

#[cfg(test)]
mod persistence_concurrency_tests {
    use super::*;

    #[tokio::test]
    async fn simultaneous_recovery_preserves_one_complete_turn() {
        let runtime = AgentRuntime::default();
        let pool = crate::db::test_pool().await;
        sqlx::query("INSERT INTO agent_sessions VALUES ('s','Session','ollama:test','sandboxed','now','now')").execute(&pool).await.unwrap();
        let turn_id = uuid::Uuid::new_v4().to_string();
        runtime.accumulators.lock().unwrap().insert(
            "s".into(),
            TurnAccumulator {
                id: turn_id,
                text: "recover this complete response".into(),
                terminal: Some(serde_json::json!({"finishReason":"stop"})),
                ..Default::default()
            },
        );
        let dir =
            std::env::temp_dir().join(format!("arya-concurrent-recovery-{}", uuid::Uuid::new_v4()));
        let (first, second) = tokio::join!(
            runtime.recover_pending_at(&dir, &pool),
            runtime.recover_pending_at(&dir, &pool)
        );
        first.unwrap();
        second.unwrap();
        let rows: Vec<(String,)> = sqlx::query_as("SELECT content_json FROM agent_messages")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].0.contains("recover this complete response"));
        assert!(runtime.accumulators.lock().unwrap().is_empty());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn older_completion_cannot_remove_a_newer_turn() {
        let runtime = AgentRuntime::default();
        runtime.accumulators.lock().unwrap().insert(
            "s".into(),
            TurnAccumulator {
                id: "new".into(),
                ..Default::default()
            },
        );
        runtime.remove_completed_accumulator("s", "old");
        assert_eq!(runtime.accumulators.lock().unwrap()["s"].id, "new");
    }
}
