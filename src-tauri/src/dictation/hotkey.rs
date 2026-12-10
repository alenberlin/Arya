//! Dictation hotkeys are replaced transactionally; the previous trigger remains usable on failure.
use super::diagnostics::StopReason;
use super::service::DictationService;
use super::settings::{ActivationMode, DictationSettings};
use std::sync::Arc;
use tauri::{AppHandle, Manager};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

#[derive(Debug, thiserror::Error)]
pub enum HotkeyError {
    #[error("invalid shortcut '{0}'")]
    Parse(String),
    #[error("shortcut registration failed: {0}")]
    Register(String),
}

/// Parses a configured accelerator without touching the system registration.
pub fn parse(settings: &DictationSettings) -> Result<Option<Shortcut>, HotkeyError> {
    if settings.uses_right_shift() {
        return Ok(None);
    }
    settings
        .shortcut
        .parse()
        .map(Some)
        .map_err(|_| HotkeyError::Parse(settings.shortcut.clone()))
}

fn install(app: &AppHandle, shortcut: Shortcut) -> Result<(), String> {
    if app.global_shortcut().is_registered(shortcut) {
        return Ok(());
    }
    let (send, receive) = std::sync::mpsc::sync_channel::<ShortcutState>(32);
    let overflow = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_overflow = Arc::clone(&overflow);
    let worker_app = app.clone();
    std::thread::Builder::new()
        .name("arya-shortcut-controls".into())
        .spawn(move || {
            loop {
                let event = receive.recv_timeout(std::time::Duration::from_millis(100));
                let service = worker_app.state::<Arc<DictationService>>().inner().clone();
                let pool = worker_app.state::<sqlx::SqlitePool>().inner().clone();
                if worker_overflow.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    // Missing transitions make the queued gesture ambiguous; preserve capture and reset.
                    while receive.try_recv().is_ok() {}
                    if service.is_recording() {
                        service.finish(&worker_app, pool.clone(), StopReason::ListenerInterrupted);
                    }
                    continue;
                }
                let state = match event {
                    Ok(state) => state,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                };
                let current = service.settings();
                // Staged/retired registrations are inert until the configuration commits.
                if parse(&current).ok().flatten() != Some(shortcut) {
                    continue;
                }
                match (current.mode, state) {
                    (ActivationMode::PushToTalk, ShortcutState::Pressed) => {
                        service.begin(&worker_app);
                    }
                    (ActivationMode::PushToTalk, ShortcutState::Released) => {
                        service.finish(&worker_app, pool, StopReason::ShortcutStop)
                    }
                    (ActivationMode::Toggle, ShortcutState::Pressed) => {
                        if service.is_recording() {
                            service.finish(&worker_app, pool, StopReason::ShortcutStop);
                        } else {
                            service.begin(&worker_app);
                        }
                    }
                    (ActivationMode::Toggle, ShortcutState::Released) => {}
                }
            }
        })
        .map_err(|error| error.to_string())?;
    app.global_shortcut()
        .on_shortcut(shortcut, move |_app, _shortcut, event| {
            // Native shortcut callbacks never perform capture, inference, or database work.
            if send.try_send(event.state()).is_err() {
                overflow.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        })
        .map_err(|error| error.to_string())
}

fn uninstall(app: &AppHandle, shortcut: Shortcut) -> Result<(), String> {
    if !app.global_shortcut().is_registered(shortcut) {
        return Ok(());
    }
    app.global_shortcut()
        .unregister(shortcut)
        .map_err(|error| error.to_string())
}

/// Startup registration; right Shift is handled separately by the event tap.
pub fn register(app: &AppHandle, settings: &DictationSettings) -> Result<(), HotkeyError> {
    if let Some(shortcut) = parse(settings)? {
        install(app, shortcut).map_err(HotkeyError::Register)?;
    }
    Ok(())
}

/// Stage a new accelerator, persist configuration, then retire the old one.
pub fn replace(
    app: &AppHandle,
    previous: &DictationSettings,
    next: &DictationSettings,
    persist: impl FnOnce() -> Result<(), String>,
    rollback: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    transition(
        parse(previous).map_err(|e| e.to_string())?,
        parse(next).map_err(|e| e.to_string())?,
        |shortcut| install(app, shortcut),
        |shortcut| uninstall(app, shortcut),
        persist,
        rollback,
    )
}

fn transition<K: Copy + Eq>(
    old: Option<K>,
    new: Option<K>,
    mut register: impl FnMut(K) -> Result<(), String>,
    mut unregister: impl FnMut(K) -> Result<(), String>,
    persist: impl FnOnce() -> Result<(), String>,
    rollback: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if old == new {
        return persist();
    }
    if let Some(key) = new {
        register(key)?;
    }
    if let Err(error) = persist() {
        let cleanup = new.map(&mut unregister).transpose();
        return Err(match cleanup {
            Ok(_) => error,
            Err(cleanup) => format!("{error}; new shortcut cleanup failed: {cleanup}"),
        });
    }
    if let Some(key) = old {
        if let Err(error) = unregister(key) {
            let restored = rollback();
            let cleanup = new.map(&mut unregister).transpose();
            return Err(format!("Could not retire old shortcut: {error}; settings rollback: {}; new shortcut cleanup: {}",
                restored.err().unwrap_or_else(|| "restored".into()), cleanup.err().unwrap_or_else(|| "removed".into())));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    #[test]
    fn failed_registration_preserves_old_shortcut_and_settings() {
        let actions = RefCell::new(vec![]);
        let result = transition(
            Some(1),
            Some(2),
            |_| {
                actions.borrow_mut().push("register");
                Err("occupied".into())
            },
            |_| {
                actions.borrow_mut().push("remove");
                Ok(())
            },
            || {
                actions.borrow_mut().push("save");
                Ok(())
            },
            || Ok(()),
        );
        assert!(result.is_err());
        assert_eq!(*actions.borrow(), vec!["register"]);
    }
    #[test]
    fn failed_save_removes_staged_shortcut_but_keeps_old() {
        let actions = RefCell::new(vec![]);
        let result = transition(
            Some(1),
            Some(2),
            |key| {
                actions.borrow_mut().push(("register", key));
                Ok(())
            },
            |key| {
                actions.borrow_mut().push(("remove", key));
                Ok(())
            },
            || Err("disk full".into()),
            || Ok(()),
        );
        assert!(result.is_err());
        assert_eq!(*actions.borrow(), vec![("register", 2), ("remove", 2)]);
    }
    #[test]
    fn unregister_failure_rolls_back_persistence() {
        let actions = RefCell::new(vec![]);
        let result = transition(
            Some(1),
            Some(2),
            |_| Ok(()),
            |key| {
                if key == 1 {
                    Err("busy".into())
                } else {
                    actions.borrow_mut().push("remove new");
                    Ok(())
                }
            },
            || {
                actions.borrow_mut().push("save");
                Ok(())
            },
            || {
                actions.borrow_mut().push("rollback");
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(*actions.borrow(), vec!["save", "rollback", "remove new"]);
    }
}
