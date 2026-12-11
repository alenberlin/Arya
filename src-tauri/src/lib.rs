use tauri::Emitter;
pub mod agent;
mod attachments;
pub mod audio;
mod braindump;
mod calendar;
mod classify;
pub mod cleanup;
mod cloud;
pub mod db;
mod db_retry;
mod dictation;
pub mod error;
mod filestage;
mod galaxy;
mod http;
mod kb;
pub use kb::extract_worker::run_if_requested as run_document_worker_if_requested;
mod keys;
pub mod links;
mod low_power;
mod meeting_detect;
mod mindmaps;
pub mod notes;
mod notion_import;
mod paste;
mod provider;
mod rag;
mod recording;
mod search;
pub mod speech;
mod telemetry;
mod transform;
mod translate;
mod tray;
mod vecmath;

/// Re-export for diagnostic integration tests.
pub use recording::diarize as recording_diarize;

use std::sync::Arc;

use tauri::Manager;
use tracing::{debug, error, warn};

use dictation::service::DictationService;
use recording::recorder::Recorder;

/// App commands the transparent dictation HUD may invoke. It renders status and
/// listens to events; everything else (deleting notes, clearing keys, sending
/// agent messages, …) is main-window-only.
const HUD_COMMANDS: &[&str] = &[
    "hud_resize",
    // The HUD pill renders Stop (insert) and ✕ (cancel) in hands-free mode plus
    // the polish chip and the per-app pin toggle. None of these are sensitive
    // (they only mutate dictation state on the in-process DictationService and
    // the user's per-app profile overrides) so they're safe to expose from the
    // floating HUD webview; the audit's §1.3 finding was that the allowlist
    // had never been widened after those controls shipped.
    "dictation_stop",
    "dictation_cancel",
    "dictation_set_session_polish",
    "dictation_pin_app",
    "dictation_unpin_app",
    "dictation_dismiss",
    "copy_to_clipboard",
    // The recovery card for a missing Accessibility grant opens the pane.
    "open_accessibility_settings",
];

/// Wraps the app command handler so the transparent HUD window can only invoke
/// its allowlisted commands; everything else is rejected with a clear message.
/// The main window is unaffected.
fn gate_hud<R: tauri::Runtime>(
    base: impl Fn(tauri::ipc::Invoke<R>) -> bool + Send + Sync + 'static,
) -> impl Fn(tauri::ipc::Invoke<R>) -> bool + Send + Sync + 'static {
    move |invoke| {
        if invoke.message.webview().label() == "hud"
            && !HUD_COMMANDS.contains(&invoke.message.command())
        {
            invoke.resolver.reject("not available in the dictation HUD");
            // Rejection is a completed response. Returning false asks Tauri to
            // reject again, panicking at its already-consumed IPC resolver.
            true
        } else {
            base(invoke)
        }
    }
}

#[cfg(test)]
mod hud_ipc_tests {
    use super::gate_hud;
    use tauri::test::{assert_ipc_response, mock_builder, mock_context, noop_assets};

    fn request(command: &str) -> tauri::webview::InvokeRequest {
        tauri::webview::InvokeRequest {
            cmd: command.into(),
            callback: tauri::ipc::CallbackFn(0),
            error: tauri::ipc::CallbackFn(1),
            url: "tauri://localhost".parse().unwrap(),
            body: tauri::ipc::InvokeBody::default(),
            headers: Default::default(),
            invoke_key: tauri::test::INVOKE_KEY.to_string(),
        }
    }

    #[test]
    fn rejected_hud_command_responds_once_and_does_not_dispatch() {
        let app = mock_builder()
            .invoke_handler(gate_hud(|_| panic!("forbidden command dispatched")))
            .build(mock_context(noop_assets()))
            .unwrap();
        let hud = tauri::WebviewWindowBuilder::new(&app, "hud", Default::default())
            .build()
            .unwrap();
        // Exercise Tauri's real fallback dispatcher: returning false after a
        // rejection makes it consume the same resolver twice and panic.
        for command in ["delete_all_notes", "save_cloud_key", "unknown"] {
            assert_ipc_response(
                &hud,
                request(command),
                Err::<&str, &str>("not available in the dictation HUD"),
            );
        }
    }

    #[test]
    fn recovery_controls_reach_dispatcher_and_main_keeps_its_commands() {
        let app = mock_builder()
            .invoke_handler(gate_hud(|invoke| {
                let command = invoke.message.command().to_string();
                invoke.resolver.resolve(command);
                true
            }))
            .build(mock_context(noop_assets()))
            .unwrap();
        let hud = tauri::WebviewWindowBuilder::new(&app, "hud", Default::default())
            .build()
            .unwrap();
        let main = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        for command in [
            "dictation_dismiss",
            "copy_to_clipboard",
            "hud_resize",
            "open_accessibility_settings",
        ] {
            assert_ipc_response(&hud, request(command), Ok::<&str, &str>(command));
        }
        assert_ipc_response(
            &main,
            request("delete_all_notes"),
            Ok::<&str, &str>("delete_all_notes"),
        );
    }
}

/// The two `tauri::ipc::Request` file-drop commands, on a plain generate_handler
/// (their `Request` arg isn't covered by tauri's `specta` feature). The explicit
/// return type pins the handler to `Invoke<Wry>`.
fn request_drop_handler() -> impl Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool + Send + Sync + 'static
{
    tauri::generate_handler![
        attachments::attach_dropped_file,
        kb::commands::kb_add_dropped_document,
    ]
}

fn dispatch_app_commands(
    specta: impl Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool + Send + Sync + 'static,
) -> impl Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool + Send + Sync + 'static {
    let request = request_drop_handler();
    move |invoke| match invoke.message.command() {
        "attach_dropped_file" | "kb_add_dropped_document" => request(invoke),
        _ => specta(invoke),
    }
}

/// Builds and runs the Tauri application.
pub fn run() {
    // Initialise structured, secret-safe logging first so every subsequent
    // line in `run` (and in any worker it spawns) flows through the redact
    // layer. Idempotent, so it's safe to re-call from tests.
    telemetry::init();

    // whisper.cpp's Metal backend (macOS >= 15) registers every model buffer in
    // a device "residency set" and asserts that set is empty when it tears the
    // device down at process exit. Loaded whisper engines live in a
    // process-wide cache that is never dropped, so their buffers are still
    // registered at teardown and trip `GGML_ASSERT([rsets->data count] == 0)`,
    // aborting on quit. Short transcription clips don't benefit from residency
    // sets, so opt out via ggml's own escape hatch before any Metal device is
    // created. Set here, before any worker thread is spawned, so the write is
    // race-free.
    std::env::set_var("GGML_METAL_NO_RESIDENCY", "1");

    // Lazy-unload the speech engines after a period of non-use: an idle app
    // releases its Metal/GPU residency (important on limited-GPU Macs), and the
    // model reloads on the next ASR call. A detached sleeper is fine — it only
    // drops Arc handles nobody else holds. In low-power mode the window and
    // tick are tightened so older / battery-bound Macs free GPU residency
    // sooner.
    std::thread::Builder::new()
        .name("arya-engine-evict".into())
        .spawn(|| {
            const NORMAL_IDLE: std::time::Duration = std::time::Duration::from_secs(15 * 60);
            const NORMAL_TICK: std::time::Duration = std::time::Duration::from_secs(15 * 60);
            const LOW_POWER_IDLE: std::time::Duration = std::time::Duration::from_secs(2 * 60);
            const LOW_POWER_TICK: std::time::Duration = std::time::Duration::from_secs(2 * 60);
            loop {
                let (idle, tick) = if crate::low_power::is_enabled() {
                    (LOW_POWER_IDLE, LOW_POWER_TICK)
                } else {
                    (NORMAL_IDLE, NORMAL_TICK)
                };
                std::thread::sleep(tick);
                let dropped = crate::speech::engine_cache::evict_idle(idle);
                if dropped > 0 {
                    debug!(dropped, "engine cache: evicted idle engines");
                }
            }
        })
        .expect("spawn engine evictor");

    let specta_builder = tauri_specta::Builder::<tauri::Wry>::new()
        .dangerously_cast_bigints_to_number()
        .commands(tauri_specta::collect_commands![
            notes::create_note,
            notes::set_note_parent,
            notes::list_notes,
            notes::search_notes,
            notes::get_note,
            notes::get_note_turns,
            notes::update_note,
            notes::delete_note,
            notes::delete_all_notes,
            attachments::attach_file,
            attachments::list_attachments,
            attachments::remove_attachment,
            attachments::open_attachment,
            notes::create_folder,
            notes::list_folders,
            notes::rename_folder,
            notes::delete_folder,
            notes::assign_note_to_folder,
            notes::assign_notes_to_folders,
            classify::classify_notes_into_folders,
            braindump::split_braindump_into_notes,
            braindump::create_notes_from_split,
            braindump::read_text_files,
            notion_import::import_notion,
            notion_import::cancel_notion_import,
            links::create_link,
            links::list_links_from,
            links::list_links_to,
            links::delete_link,
            links::reconcile_links,
            transform::ai_transform,
            recording::commands::start_recording,
            recording::commands::pause_recording,
            recording::commands::resume_recording,
            recording::commands::finish_recording,
            recording::commands::list_recording_results,
            recording::commands::create_recording_summary_note,
            recording::commands::recording_status,
            recording::commands::retry_processing,
            recording::recovery::scan_recoverable_recordings,
            recording::recovery::recover_recording,
            recording::recovery::discard_recording,
            recording::commands::get_generation_settings,
            recording::commands::set_generation_settings,
            recording::enroll::enroll_speaker_profile,
            recording::enroll::list_speaker_profiles,
            recording::enroll::delete_speaker_profile,
            recording::commands::calendar_access_status,
            recording::commands::request_calendar_access,
            agent::commands::agent_list_models,
            agent::commands::agent_create_session,
            agent::commands::agent_list_sessions,
            agent::commands::agent_get_messages,
            agent::commands::agent_send,
            agent::commands::agent_steer,
            agent::commands::agent_cancel,
            agent::commands::agent_resolve_approval,
            agent::commands::agent_delete_session,
            agent::commands::convert_session_to_note,
            agent::ecosystem::mcp_list_servers,
            agent::ecosystem::mcp_add_server,
            agent::ecosystem::mcp_remove_server,
            agent::ecosystem::routine_list,
            agent::ecosystem::routine_create,
            agent::ecosystem::routine_set_enabled,
            agent::ecosystem::routine_delete,
            agent::ecosystem::routine_runs,
            agent::ecosystem::agent_branch_session,
            rag::commands::rag_status,
            rag::commands::rag_reindex,
            rag::commands::rag_search,
            kb::commands::kb_status,
            kb::commands::kb_list_collections,
            kb::commands::kb_create_collection,
            kb::commands::kb_rename_collection,
            kb::commands::kb_delete_collection,
            kb::commands::kb_list_documents,
            kb::commands::kb_add_documents,
            kb::commands::kb_delete_document,
            kb::commands::kb_cancel_document,
            kb::commands::kb_reindex_document,
            kb::commands::kb_search,
            kb::chat::kb_list_sessions,
            kb::chat::kb_create_session,
            kb::chat::kb_delete_session,
            kb::chat::kb_get_messages,
            kb::chat::kb_ask,
            search::search_all,
            galaxy::galaxy_graph,
            mindmaps::create_mindmap,
            mindmaps::list_mindmaps,
            mindmaps::get_mindmap,
            mindmaps::update_mindmap,
            mindmaps::delete_mindmap,
            keys::keys_status,
            keys::keys_set,
            keys::keys_clear,
            speech::commands::speech_models_status,
            speech::commands::download_speech_model,
            speech::commands::cancel_speech_download,
            speech::commands::delete_speech_model,
            dictation::commands::get_dictation_settings,
            dictation::commands::list_ollama_models,
            dictation::commands::ollama_status,
            dictation::commands::set_dictation_settings,
            dictation::commands::dictation_status,
            dictation::commands::open_accessibility_settings,
            dictation::commands::open_input_monitoring_settings,
            dictation::commands::list_dictation_history,
            dictation::commands::translate_dictation,
            dictation::commands::list_dictation_translations,
            dictation::commands::list_all_dictation_translations,
            dictation::commands::retranscribe_dictation,
            dictation::commands::delete_dictation_history_item,
            dictation::commands::clear_dictation_history,
            dictation::commands::convert_dictation_to_note,
            dictation::commands::convert_dictation_to_plain_note,
            dictation::commands::dictation_stop,
            dictation::commands::dictation_cancel,
            dictation::commands::dictation_dismiss,
            dictation::commands::ack_dictation_delivery,
            dictation::commands::dictation_set_session_polish,
            dictation::commands::dictation_pin_app,
            dictation::commands::dictation_unpin_app,
            dictation::commands::dictation_prepare_streaming,
            hud_resize,
            copy_to_clipboard,
            dictation::commands::list_dictionary_entries,
            dictation::commands::create_dictionary_entry,
            dictation::commands::delete_dictionary_entry,
        ]);

    #[cfg(debug_assertions)]
    specta_builder
        .export(
            specta_typescript::Typescript::default(),
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../src/lib/bindings.ts"),
        )
        .expect("failed to export TypeScript bindings");

    let specta_handler = specta_builder.invoke_handler();

    tauri::Builder::default()
        // Must be the first plugin registered (per its own docs): a second
        // launch (autostart-at-login racing a manual open, a stray dock
        // double-click, `open -a Arya` while it's already running, …) is
        // detected here and killed immediately, instead of silently running
        // as a second full process with its own tray icon, global hotkey
        // registration, and calendar/agent pollers duplicating the first.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main(app);
        }))
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        // "Launch at login": when enabled, macOS starts Arya with `--minimized`
        // so it waits quietly in the menu bar, ready for dictation.
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--minimized"]),
        ))
        .plugin(tauri_plugin_dialog::init())
        // Opens web links (e.g. "Get a key") in the system browser: the webview
        // cannot open new windows, so `target="_blank"` links did nothing.
        .plugin(tauri_plugin_opener::init())
        // Arya keeps running in the tray/dock after the window closes (dictation
        // and the agent scheduler must survive it), so the red-X close is a hide,
        // not a destroy — otherwise neither the dock icon nor "Show Arya" in the
        // tray has a window left to reveal (`get_webview_window` returns `None`).
        .on_window_event(|window, event| {
            if window.label() == "main" {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .setup(|app| {
            let data_dir = app.path().app_data_dir()?;
            let pool = tauri::async_runtime::block_on(db::init_pool(&data_dir.join("arya.db")))?;
            app.manage(pool);

            let config_dir = app.path().app_config_dir()?;
            // Register the config dir once so background threads (engine
            // evictor) can read the user's `low_power` toggle each tick.
            crate::low_power::set_config_dir(config_dir.clone());
            let mut settings = match dictation::settings::load_checked(&config_dir) {
                Ok(settings) => settings,
                Err(_) => {
                    warn!("saved dictation settings unreadable; original preserved, recovery notice shown in settings");
                    dictation::settings::load(&config_dir)
                }
            };
            // One Ollama URL for every feature (dictation, transform, classify,
            // brain-dump, KB) — seed it from the persisted user setting.
            crate::provider::set_ollama_url(settings.ollama_url.clone());
            let app_profiles = match dictation::profiles::load_checked(&config_dir) {
                Ok(profiles) => profiles,
                Err(_) => {
                    settings.load_warning = Some("Saved app profiles could not be read. Their original file is preserved. Restore default settings explicitly to continue saving configuration.".into());
                    Default::default()
                }
            };
            let service = Arc::new(DictationService::new(settings.clone(), app_profiles));
            app.manage(service);
            if let Err(e) = dictation::hotkey::register(app.handle(), &settings) {
                // A bad persisted shortcut must not brick startup; surface it
                // and continue so the user can rebind in settings.
                warn!(error = %e, "dictation hotkey not registered");
            }
            // Right-Shift dictation trigger (hold = push-to-talk, double-tap =
            // hands-free). Its gesture state is shared so the pill's Stop can
            // reset it.
            let tap_state: Arc<std::sync::Mutex<dictation::keytap::TapState>> =
                Arc::new(std::sync::Mutex::new(dictation::keytap::TapState::default()));
            app.manage(tap_state.clone());
            // Ask for the permissions dictation needs at startup so the user can
            // grant them, rather than hitting silent failures. Only prompts for
            // what isn't already granted.
            #[cfg(target_os = "macos")]
            {
                if settings.uses_right_shift() && !dictation::keytap::input_monitoring_granted() {
                    dictation::keytap::request_input_monitoring();
                }
                if !paste::accessibility_trusted() {
                    paste::prompt_accessibility();
                }
            }
            dictation::keytap::spawn(app.handle().clone(), tap_state);
            app.manage(Recorder::spawn());
            app.manage(recording::commands::SystemCaptureSlot::default());
            app.manage(agent::AgentRuntime::default());
            spawn_agent_scheduler(app.handle().clone());
            #[cfg(target_os = "macos")]
            meeting_detect::macos::spawn_poller(app.handle().clone());
            spawn_calendar_poller(app.handle().clone());
            // Keep Search and Galaxy's "Similar" links current without a manual
            // reindex (only while Ollama runs and Low-power mode is off).
            rag::background::spawn(app.state::<sqlx::SqlitePool>().inner().clone());
            // Finish (or cleanly fail) any Knowledge Base documents left
            // mid-ingest by a previous crash or quit.
            {
                let app_handle = app.handle().clone();
                let pool = app.state::<sqlx::SqlitePool>().inner().clone();
                tauri::async_runtime::spawn(async move {
                    kb::ingest::recover_unfinished(app_handle, pool).await;
                });
            }
            {
                let handle = app.handle().clone();
                let pool = app.state::<sqlx::SqlitePool>().inner().clone();
                let dir = app.path().app_data_dir()?;
                tauri::async_runtime::spawn(async move {
                    match dictation::history::recover(&dir, &pool).await {
                        Ok(()) => { let _ = handle.emit("dictation:history-changed", ()); }
                        Err(error) => { warn!(%error, "dictation recovery remains pending"); }
                    }
                    // A dictation that died before its first checkpoint left
                    // only audio: surface it as a failed entry to re-transcribe.
                    let audio_dir = dictation::audio_store::dir(&dir);
                    match dictation::audio_store::recover_orphans(&dir, &audio_dir, &pool).await {
                        Ok(0) => {}
                        Ok(count) => {
                            warn!(count, "recovered dictation recordings from an interrupted run");
                            let _ = handle.emit("dictation:history-changed", ());
                        }
                        Err(error) => { warn!(%error, "dictation audio recovery failed"); }
                    }
                    if let Err(error) = dictation::audio_store::prune(&audio_dir, &pool).await {
                        warn!(%error, "stored dictation audio could not be pruned");
                    }
                });
            }
            if let Err(e) = tray::setup(app.handle()) {
                warn!(error = %e, "tray setup failed");
            }
            position_hud_bottom_center(app.handle());
            // Make the transparent pill a non-activating panel so it paints
            // without ever stealing focus from the app being dictated into.
            if let Some(hud) = app.get_webview_window("hud") {
                dictation::panel::make_hud_panel(&hud);
            }
            // Launched at login (autostart passes --minimized): stay in the menu
            // bar rather than popping the main window open on every boot.
            if std::env::args().any(|a| a == "--minimized") {
                if let Some(main) = app.get_webview_window("main") {
                    let _ = main.hide();
                }
            }
            #[cfg(debug_assertions)]
            dev_hooks::install(app.handle().clone());
            Ok(())
        })
        .invoke_handler(gate_hud(dispatch_app_commands(specta_handler)))
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            // Clicking the dock icon with the (hidden, not destroyed) main window
            // closed sends Reopen rather than recreating anything on its own.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = event {
                show_main(app_handle);
            }
        });
}

/// Shows and focuses the main window — shared by the tray's "Show Arya" and the
/// dock icon's reopen handling.
pub(crate) fn show_main(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.set_focus();
    }
}

/// Ticks the routine scheduler every 30s and reconnects MCP servers once at
/// startup so agent sessions have their tools immediately.
fn spawn_agent_scheduler(app: tauri::AppHandle) {
    std::thread::Builder::new()
        .name("arya-agent-scheduler".into())
        .spawn(move || {
            let pool = app.state::<sqlx::SqlitePool>().inner().clone();
            let runtime = app.state::<agent::AgentRuntime>();
            // Kick a startup-time reconnect pass: with no sidecar alive this just
            // arms the lazy flag, so the sidecar only spawns when the first
            // agent turn (or first MCP-aware tool call) actually needs it.
            tauri::async_runtime::block_on(agent::ecosystem::reconnect_all(&app, &pool, &runtime));
            let mut last_generation = runtime.spawn_generation();
            loop {
                std::thread::sleep(std::time::Duration::from_secs(30));
                // A freshly (re)spawned sidecar has an empty MCP manager: reconnect
                // persisted servers so their tools survive key changes and crashes.
                let generation = runtime.spawn_generation();
                if generation != last_generation || runtime.take_mcp_pending() {
                    last_generation = generation;
                    tauri::async_runtime::block_on(agent::ecosystem::reconnect_all(
                        &app, &pool, &runtime,
                    ));
                }
                // Isolate each tick: a panic (e.g. an FFI throw deep inside a
                // routine) must not silently kill the scheduler for the whole
                // session — log it and keep ticking.
                let tick = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let runtime = app.state::<agent::AgentRuntime>();
                    tauri::async_runtime::block_on(agent::ecosystem::run_due_routines(
                        &app, &pool, &runtime,
                    ));
                }));
                if tick.is_err() {
                    error!("arya-agent-scheduler: routine tick panicked; continuing");
                }
            }
        })
        .expect("spawn agent scheduler");
}

/// Emits `calendar:upcoming` when an event starts within five minutes (and
/// nothing is being recorded), so the UI can offer one-click capture.
fn spawn_calendar_poller(app: tauri::AppHandle) {
    use tauri::Emitter;
    std::thread::Builder::new()
        .name("arya-calendar".into())
        .spawn(move || {
            let mut last_title: Option<String> = None;
            loop {
                std::thread::sleep(std::time::Duration::from_secs(60));
                // Isolate each poll: an EventKit FFI panic must not kill the
                // poller for the rest of the session. The closure returns the
                // next `last_title`; a panic keeps the previous one.
                let tick = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let recording = app
                        .try_state::<recording::recorder::Recorder>()
                        .map(|r| r.status().state != recording::recorder::RecorderState::Idle)
                        .unwrap_or(false);
                    if recording {
                        return last_title.clone();
                    }
                    match calendar::current_or_upcoming_event(5) {
                        Some(event) if last_title.as_deref() != Some(event.title.as_str()) => {
                            let title = event.title.clone();
                            let _ = app.emit("calendar:upcoming", event);
                            Some(title)
                        }
                        Some(_) => last_title.clone(),
                        None => None,
                    }
                }));
                match tick {
                    Ok(next) => last_title = next,
                    Err(_) => error!("arya-calendar: poll panicked; continuing"),
                }
            }
        })
        .expect("spawn calendar poller");
}

/// Places the (hidden) dictation HUD at the bottom-center of the primary
/// monitor; it is shown/hidden by the dictation service and resized to fit its
/// content by the `hud_resize` command.
fn position_hud_bottom_center(app: &tauri::AppHandle) {
    let Some(hud) = app.get_webview_window("hud") else {
        return;
    };
    let Ok(Some(monitor)) = hud.primary_monitor() else {
        return;
    };
    let screen = monitor.size();
    let Ok(hud_size) = hud.outer_size() else {
        return;
    };
    let margin = (84.0 * monitor.scale_factor()) as i32; // logical px off the bottom
    let x = (screen.width as i32 - hud_size.width as i32) / 2;
    let y = (screen.height as i32 - hud_size.height as i32 - margin).max(0);
    let _ = hud.set_position(tauri::PhysicalPosition::new(x, y));
}

/// Resizes the HUD to fit the content the webview reports (logical px), keeping
/// its bottom edge and horizontal center fixed — so the pill grows upward like
/// a card and stays wherever the user dragged it.
#[specta::specta]
#[tauri::command]
fn hud_resize(app: tauri::AppHandle, width: f64, height: f64) {
    let Some(hud) = app.get_webview_window("hud") else {
        return;
    };
    let scale = hud.scale_factor().unwrap_or(1.0);
    let (Ok(old_pos), Ok(old_size)) = (hud.outer_position(), hud.outer_size()) else {
        return;
    };
    let new_w = (width * scale).round() as i32;
    let new_h = (height * scale).round() as i32;
    if new_w <= 0 || new_h <= 0 {
        return;
    }
    let new_x = old_pos.x + (old_size.width as i32 - new_w) / 2;
    let new_y = (old_pos.y + (old_size.height as i32 - new_h)).max(0);
    let _ = hud.set_size(tauri::PhysicalSize::new(new_w as u32, new_h as u32));
    let _ = hud.set_position(tauri::PhysicalPosition::new(new_x, new_y));
}

/// Copies text to the system clipboard (the dictation-history copy button).
#[specta::specta]
#[tauri::command]
fn copy_to_clipboard(text: String) -> crate::error::AryaResult<()> {
    paste::set_clipboard(&text).map_err(crate::error::AryaError::from_display)
}

/// Debug-only runtime hooks for automated E2E checks. Each is env-gated and
/// compiled out of release builds entirely.
#[cfg(debug_assertions)]
mod dev_hooks;

#[cfg(test)]
mod bindings_test {
    use tracing::debug;
    /// Generates src/lib/bindings.ts. Run: `cargo test generate_bindings`.
    /// Runs on a large-stack thread — collecting 120+ command types overflows
    /// the default test-thread stack.
    #[test]
    fn generate_bindings() {
        std::thread::Builder::new()
            .stack_size(256 * 1024 * 1024)
            .spawn(|| {
                let builder = tauri_specta::Builder::<tauri::Wry>::new()
                    .dangerously_cast_bigints_to_number()
                    .commands(tauri_specta::collect_commands![
                        super::notes::create_note,
                        super::notes::set_note_parent,
                        super::notes::list_notes,
                        super::notes::search_notes,
                        super::notes::get_note,
                        super::notes::get_note_turns,
                        super::notes::update_note,
                        super::notes::delete_note,
                        super::notes::delete_all_notes,
                        super::attachments::attach_file,
                        super::attachments::list_attachments,
                        super::attachments::remove_attachment,
                        super::attachments::open_attachment,
                        super::notes::create_folder,
                        super::notes::list_folders,
                        super::notes::rename_folder,
                        super::notes::delete_folder,
                        super::notes::assign_note_to_folder,
                        super::notes::assign_notes_to_folders,
                        super::classify::classify_notes_into_folders,
                        super::braindump::split_braindump_into_notes,
                        super::braindump::create_notes_from_split,
                        super::braindump::read_text_files,
                        super::notion_import::import_notion,
                        super::notion_import::cancel_notion_import,
                        super::links::create_link,
                        super::links::list_links_from,
                        super::links::list_links_to,
                        super::links::delete_link,
                        super::links::reconcile_links,
                        super::transform::ai_transform,
                        super::recording::commands::start_recording,
                        super::recording::commands::pause_recording,
                        super::recording::commands::resume_recording,
                        super::recording::commands::finish_recording,
                        super::recording::commands::list_recording_results,
                        super::recording::commands::create_recording_summary_note,
                        super::recording::commands::recording_status,
                        super::recording::commands::retry_processing,
                        super::recording::recovery::scan_recoverable_recordings,
                        super::recording::recovery::recover_recording,
                        super::recording::recovery::discard_recording,
                        super::recording::commands::get_generation_settings,
                        super::recording::commands::set_generation_settings,
                        super::recording::enroll::enroll_speaker_profile,
                        super::recording::enroll::list_speaker_profiles,
                        super::recording::enroll::delete_speaker_profile,
                        super::recording::commands::calendar_access_status,
                        super::recording::commands::request_calendar_access,
                        super::agent::commands::agent_list_models,
                        super::agent::commands::agent_create_session,
                        super::agent::commands::agent_list_sessions,
                        super::agent::commands::agent_get_messages,
                        super::agent::commands::agent_send,
                        super::agent::commands::agent_steer,
                        super::agent::commands::agent_cancel,
                        super::agent::commands::agent_resolve_approval,
                        super::agent::commands::agent_delete_session,
                        super::agent::commands::convert_session_to_note,
                        super::agent::ecosystem::mcp_list_servers,
                        super::agent::ecosystem::mcp_add_server,
                        super::agent::ecosystem::mcp_remove_server,
                        super::agent::ecosystem::routine_list,
                        super::agent::ecosystem::routine_create,
                        super::agent::ecosystem::routine_set_enabled,
                        super::agent::ecosystem::routine_delete,
                        super::agent::ecosystem::routine_runs,
                        super::agent::ecosystem::agent_branch_session,
                        super::rag::commands::rag_status,
                        super::rag::commands::rag_reindex,
                        super::rag::commands::rag_search,
                        super::kb::commands::kb_status,
                        super::kb::commands::kb_list_collections,
                        super::kb::commands::kb_create_collection,
                        super::kb::commands::kb_rename_collection,
                        super::kb::commands::kb_delete_collection,
                        super::kb::commands::kb_list_documents,
                        super::kb::commands::kb_add_documents,
                        super::kb::commands::kb_delete_document,
                        super::kb::commands::kb_cancel_document,
                        super::kb::commands::kb_reindex_document,
                        super::kb::commands::kb_search,
                        super::kb::chat::kb_list_sessions,
                        super::kb::chat::kb_create_session,
                        super::kb::chat::kb_delete_session,
                        super::kb::chat::kb_get_messages,
                        super::kb::chat::kb_ask,
                        super::search::search_all,
                        super::galaxy::galaxy_graph,
                        super::mindmaps::create_mindmap,
                        super::mindmaps::list_mindmaps,
                        super::mindmaps::get_mindmap,
                        super::mindmaps::update_mindmap,
                        super::mindmaps::delete_mindmap,
                        super::keys::keys_status,
                        super::keys::keys_set,
                        super::keys::keys_clear,
                        super::speech::commands::speech_models_status,
                        super::speech::commands::download_speech_model,
                        super::speech::commands::cancel_speech_download,
                        super::speech::commands::delete_speech_model,
                        super::dictation::commands::get_dictation_settings,
                        super::dictation::commands::list_ollama_models,
                        super::dictation::commands::ollama_status,
                        super::dictation::commands::set_dictation_settings,
                        super::dictation::commands::dictation_status,
                        super::dictation::commands::open_accessibility_settings,
                        super::dictation::commands::open_input_monitoring_settings,
                        super::dictation::commands::list_dictation_history,
                        super::dictation::commands::translate_dictation,
                        super::dictation::commands::list_dictation_translations,
                        super::dictation::commands::list_all_dictation_translations,
                        super::dictation::commands::retranscribe_dictation,
                        super::dictation::commands::delete_dictation_history_item,
                        super::dictation::commands::clear_dictation_history,
                        super::dictation::commands::convert_dictation_to_note,
                        super::dictation::commands::convert_dictation_to_plain_note,
                        super::dictation::commands::dictation_stop,
                        super::dictation::commands::dictation_cancel,
                        super::dictation::commands::dictation_dismiss,
                        super::dictation::commands::ack_dictation_delivery,
                        super::dictation::commands::dictation_set_session_polish,
                        super::dictation::commands::dictation_pin_app,
                        super::dictation::commands::dictation_unpin_app,
                        super::dictation::commands::dictation_prepare_streaming,
                        super::hud_resize,
                        super::copy_to_clipboard,
                        super::dictation::commands::list_dictionary_entries,
                        super::dictation::commands::create_dictionary_entry,
                        super::dictation::commands::delete_dictionary_entry,
                    ]);
                let result = builder.export(
                    specta_typescript::Typescript::default(),
                    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../src/lib/bindings.ts"),
                );
                debug!(?result, "export result");
                result.unwrap();
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
