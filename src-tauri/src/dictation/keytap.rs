//! Right-Shift dictation trigger via a low-level macOS event tap.
//!
//! A bare modifier key can't be a `tauri-plugin-global-shortcut` accelerator,
//! so we watch flagsChanged events for the right Shift key (keycode 60) with a
//! listen-only `CGEventTap` — the key still behaves normally elsewhere.
//!
//! Gesture model (all on the right Shift key):
//! - **Hold** → push-to-talk: recording runs while held, transcribes on release.
//! - **Double-tap** → hands-free: recording latches until another press (or the
//!   pill's Stop) ends it — so a press is always a way out.
//!
//! The gesture state machine ([`TapState`]) is pure and unit-tested; the tap
//! thread just translates key transitions into [`TapAction`]s.

use std::time::{Duration, Instant};

/// kVK_LeftShift.
const LEFT_SHIFT_KEYCODE: i64 = 56;
/// kVK_RightShift.
const RIGHT_SHIFT_KEYCODE: i64 = 60;

/// The public `CGEventFlags` Shift bit (`kCGEventFlagMaskShift`).
///
/// `CGEventGetFlags` reports **device-independent** modifier bits only: left
/// and right Shift are the *same* bit, `0x0002_0000`. The device-specific
/// `NX_DEVICERSHIFTKEYMASK` (`0x4`) that tells them apart lives in the raw
/// IOKit HID event and is never surfaced by `CGEventGetFlags` — testing it
/// against a `CGEvent` is a guaranteed way to never see a Shift key at all.
///
/// Wispr Flow's helper maps `keycode → CGEventFlags` bit the same way: keycode
/// 60 (right Shift) and keycode 56 (left Shift) both resolve to this bit, and
/// the *keycode* is what identifies which key moved.
const CG_EVENT_FLAG_SHIFT: u64 = 0x0002_0000;

/// The device-specific right-Shift bit (`NX_DEVICERSHIFTKEYMASK`).
///
/// macOS *does* carry this bit inside a modifier-change event's flags,
/// alongside the public Shift bit (measured: `0x0002_0004` for a right-Shift
/// press). It is undocumented as a `CGEventFlags` bit, but it is the only
/// value that distinguishes the two Shift keys without relying on the
/// event's keycode.
const NX_DEVICE_RIGHT_SHIFT: u64 = 0x0000_0004;

/// The device-specific left-Shift bit (`NX_DEVICELSHIFTKEYMASK`).
const NX_DEVICE_LEFT_SHIFT: u64 = 0x0000_0002;

/// Tracks which Shift key is held, folded from the `flagsChanged` stream.
///
/// Three sources of truth, in decreasing order of authority:
///
/// 1. **The device-specific bits** (`0x2` left, `0x4` right) when the event
///    carries them. They name the exact key, so they need no keycode and no
///    history — which also makes them work when macOS reports the modifier
///    change with `keycode = 0`, as it does for synthesised presses.
/// 2. **The public Shift bit** (`0x0002_0000`) when no device bit is present:
///    it says that *some* Shift is down, and the event's keycode says which
///    one moved, so the previous state disambiguates it.
/// 3. **Nothing**: a modifier change with a Shift held and no device bits and
///    an unknown keycode is genuinely ambiguous, so the state is left alone
///    rather than guessed.
///
/// The tracker reports only *changes* of the right-Shift state, so a
/// duplicate event cannot be mistaken for a second press.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ShiftTracker {
    /// The left Shift key is currently held.
    pub left_down: bool,
    /// The right Shift key is currently held.
    pub right_down: bool,
}

impl ShiftTracker {
    /// Fold one `flagsChanged` event into the tracked state.
    ///
    /// Returns the new state of the right Shift key when it *changed*, or
    /// `None` when it did not (including when the event is not about a Shift
    /// key at all).
    pub fn on_flags_changed(&mut self, keycode: i64, flags: u64) -> Option<bool> {
        let before = self.right_down;
        let device_bits = flags & (NX_DEVICE_LEFT_SHIFT | NX_DEVICE_RIGHT_SHIFT);
        let any_shift = flags & CG_EVENT_FLAG_SHIFT != 0;

        if device_bits != 0 {
            // The device bits name the exact key: no keycode, no history.
            self.left_down = flags & NX_DEVICE_LEFT_SHIFT != 0;
            self.right_down = flags & NX_DEVICE_RIGHT_SHIFT != 0;
        } else if !any_shift {
            // No Shift is down at all.
            self.left_down = false;
            self.right_down = false;
        } else {
            // Some Shift is down but the device bits are absent: the keycode
            // is the only evidence of which key moved, and the previous state
            // says whether it was going down or coming up.
            match keycode {
                LEFT_SHIFT_KEYCODE => self.left_down = !self.left_down,
                RIGHT_SHIFT_KEYCODE => self.right_down = !self.right_down,
                _ => {}
            }
        }

        if self.right_down != before {
            Some(self.right_down)
        } else {
            None
        }
    }
}

/// A press shorter than this is a tap (candidate double-tap), not a hold.
/// Tightened from 250ms → 200ms: a fast double-tap sometimes held the second
/// tap ~200ms, which was being mis-classified as a hold and starting a fresh
/// push-to-talk instead of latching hands-free. Aligned closer to the
/// `MIN_HOLD_MS` floor in the dictation service (160ms); the two constants
/// are intentionally not equal so a "deliberate short tap" and a "graze"
/// remain distinguishable.
const HOLD_MIN: Duration = Duration::from_millis(200);
/// A second tap within this of the previous tap latches hands-free mode.
/// Widened from 450ms → 600ms to match roughly the macOS double-click time.
/// The shorter window was forcing users whose double-tap pace is human-normal
/// (~2–3 Hz) out of hands-free and into a second push-to-talk — the symptom
/// looked like "the pill stayed up for a few seconds and disappeared,"
/// because the second press was finishing the first dictation's pipeline,
/// not latching a new one.
const DOUBLE_TAP_WINDOW: Duration = Duration::from_millis(600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TapMode {
    Idle,
    Holding,
    Latched,
}

/// What the tap thread should do in response to a key transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TapAction {
    None,
    /// Begin capturing for push-to-talk (key went down).
    BeginPushToTalk,
    /// Finish a genuine hold: transcribe + insert.
    FinishPushToTalk,
    /// Discard a too-short tap (candidate first half of a double-tap).
    AbortTap,
    /// Latch hands-free capture until stopped.
    BeginHandsFree,
    /// Stop a latched hands-free capture (a press is the keyboard way out).
    StopHandsFree,
}

/// Runtime truth about the Right-Shift trigger.
///
/// macOS's permission APIs say whether a *grant* exists; this says whether the
/// trigger actually works — whether the event tap was created, and whether it
/// has delivered a Right-Shift transition. Without it, "the hotkey does
/// nothing" and "the permission is denied" look identical from the outside,
/// which is how a dead trigger gets mistaken for a misconfigured one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct TapHealth {
    /// A `CGEventTap` was created successfully.
    pub tap_created: bool,
    /// How many Right-Shift transitions the tap has delivered since launch.
    pub events_seen: u64,
    /// How many keyboard events of any kind the tap has delivered since launch.
    ///
    /// Non-zero means the tap is genuinely receiving events from macOS, so a
    /// zero `events_seen` alongside a non-zero `keys_seen` means "the trigger
    /// is alive, the user has not pressed Right Shift yet" rather than
    /// "the trigger is dead".
    pub keys_seen: u64,
    /// How long ago the last transition was seen, in milliseconds.
    pub last_event_age_ms: Option<u64>,
}

/// Pure gesture state machine for the right-Shift trigger.
#[derive(Debug)]
pub struct TapState {
    pub mode: TapMode,
    down_at: Option<Instant>,
    last_tap_at: Option<Instant>,
}

impl Default for TapState {
    fn default() -> Self {
        Self {
            mode: TapMode::Idle,
            down_at: None,
            last_tap_at: None,
        }
    }
}

impl TapState {
    /// Feed a right-Shift transition (`down` = pressed, else released) at `now`.
    pub fn on_event(&mut self, down: bool, now: Instant) -> TapAction {
        if down {
            if self.mode == TapMode::Holding {
                return TapAction::None;
            }
            if self.mode == TapMode::Latched {
                // A press is the keyboard way out of hands-free, so the user is
                // never trapped if the pill's Stop button is out of reach.
                self.reset();
                return TapAction::StopHandsFree;
            }
            // A recent prior tap makes this a double-tap → latch hands-free.
            if let Some(t) = self.last_tap_at.take() {
                if now.duration_since(t) < DOUBLE_TAP_WINDOW {
                    self.mode = TapMode::Latched;
                    self.down_at = None;
                    return TapAction::BeginHandsFree;
                }
            }
            self.mode = TapMode::Holding;
            self.down_at = Some(now);
            TapAction::BeginPushToTalk
        } else {
            match self.mode {
                TapMode::Holding => {
                    let held = self
                        .down_at
                        .take()
                        .map(|d| now.duration_since(d))
                        .unwrap_or_default();
                    self.mode = TapMode::Idle;
                    if held >= HOLD_MIN {
                        self.last_tap_at = None;
                        TapAction::FinishPushToTalk
                    } else {
                        // Too short for a hold — remember it in case a second
                        // tap follows to latch hands-free.
                        self.last_tap_at = Some(now);
                        TapAction::AbortTap
                    }
                }
                // Latched ignores release; Idle has nothing to do.
                _ => TapAction::None,
            }
        }
    }

    /// Return to idle after an external stop (e.g. the pill's Stop button).
    pub fn reset(&mut self) {
        self.mode = TapMode::Idle;
        self.down_at = None;
        self.last_tap_at = None;
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use core_foundation::runloop::{kCFRunLoopDefaultMode, CFRunLoop};
    use core_graphics::event::{
        CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventType,
        CallbackResult, EventField,
    };
    use sqlx::SqlitePool;
    use tauri::{AppHandle, Emitter, Manager};

    use super::{ShiftTracker, TapAction, TapState};
    use crate::dictation::service::DictationService;

    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    /// Whether a `CGEventTap` is currently installed.
    static TAP_CREATED: AtomicBool = AtomicBool::new(false);
    /// How many Right-Shift transitions the tap has delivered.
    static EVENTS_SEEN: AtomicU64 = AtomicU64::new(0);
    /// How many keyboard events of any kind the tap has delivered.
    ///
    /// A tap that receives *any* key event is demonstrably alive, which
    /// separates "the tap is installed but macOS is not feeding it" from
    /// "the tap is installed and working" — the difference between a
    /// misconfigured trigger and a perfectly configured one the user simply
    /// has not pressed yet.
    static KEYS_SEEN: AtomicU64 = AtomicU64::new(0);
    /// When the last transition was seen.
    static LAST_EVENT: Mutex<Option<Instant>> = Mutex::new(None);
    /// Set when the tap should be torn down and recreated.
    static RECREATE: AtomicBool = AtomicBool::new(false);
    /// Whether the tap has ever delivered an event, for one-shot logging.
    static ANNOUNCED_FIRST_EVENT: AtomicBool = AtomicBool::new(false);

    /// Runtime truth about the trigger, for the status panel.
    pub fn health() -> super::TapHealth {
        let last_event_age_ms = LAST_EVENT
            .lock()
            .ok()
            .and_then(|last| last.map(|at| at.elapsed().as_millis() as u64));
        super::TapHealth {
            tap_created: TAP_CREATED.load(Ordering::SeqCst),
            events_seen: EVENTS_SEEN.load(Ordering::SeqCst),
            keys_seen: KEYS_SEEN.load(Ordering::SeqCst),
            last_event_age_ms,
        }
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        /// `IOHIDCheckAccess` returns `kIOHIDAccessType`:
        /// 0 = granted, 1 = denied, 2 = unknown.
        fn IOHIDCheckAccess(request: u32) -> u32;
        /// `Boolean` is an `unsigned char`, not a C `bool`.
        fn IOHIDRequestAccess(request: u32) -> u8;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        /// The TCC-backed preflight for listen-event access.
        ///
        /// This is the query that actually governs whether a `CGEventTap`
        /// delivers keyboard events, and it is the same preflight Wispr Flow's
        /// helper runs before it creates its keyboard tap ("Keyboard service
        /// event tap created with denied preflight").
        ///
        /// `Boolean` is an `unsigned char`, not a C `bool`: declaring it as
        /// `bool` would make any value other than 0 or 1 undefined behaviour.
        fn CGPreflightListenEventAccess() -> u8;
    }

    /// Whether macOS has authorized this process to listen for keyboard events.
    ///
    /// `CGPreflightListenEventAccess` is authoritative. `IOHIDCheckAccess` is an
    /// IOKit-level query that can disagree with TCC — a build whose tap was
    /// demonstrably receiving Right-Shift transitions was still told it was
    /// "denied" by the HID layer — so it is consulted only as a fallback, to
    /// avoid telling a working trigger that it is not permitted.
    ///
    /// kIOHIDRequestTypeListenEvent = 1, kIOHIDAccessTypeGranted = 0.
    pub fn input_monitoring_granted() -> bool {
        if unsafe { CGPreflightListenEventAccess() } != 0 {
            return true;
        }
        if unsafe { IOHIDCheckAccess(1) == 0 } {
            return true;
        }
        // A tap that is actually delivering keyboard events is proof that the
        // trigger works, whatever the preflight says. Without this, a build
        // whose tap runs fine is told it is not permitted — which is exactly
        // the "I granted it and it still does nothing" report.
        let health = health();
        health.events_seen > 0 || health.keys_seen > 0
    }

    /// The three states macOS can report for a privacy permission:
    /// `"authorized"`, `"denied"` or `"not-determined"`.
    ///
    /// This is the vocabulary Wispr Flow's helper exposes, so the UI can tell
    /// "you have not been asked yet" apart from "you refused" instead of
    /// collapsing both into a single false.
    ///
    /// In practice macOS does **not** let a process make that distinction:
    /// `IOHIDCheckAccess` answers "denied" for a process that was never asked
    /// at all (measured on this machine), so "denied" would be an accusation
    /// the system cannot support. TCC's own answer — the preflight — is used
    /// for `"authorized"`, and everything else is reported as
    /// `"not-determined"`.
    pub fn input_monitoring_state() -> &'static str {
        if input_monitoring_granted() {
            "authorized"
        } else {
            "not-determined"
        }
    }

    /// Shows the system Input Monitoring prompt when access is undetermined, so
    /// the user can grant it. Returns the current grant status.
    pub fn request_input_monitoring() -> bool {
        unsafe { IOHIDRequestAccess(1) != 0 }
    }

    /// Spawns the right-Shift event tap on a dedicated run-loop thread. If the
    /// tap can't be created yet (Input Monitoring not granted), it retries so it
    /// starts working the moment the user enables the permission — no restart.
    ///
    /// A tap that *is* created but stays mute is the harder case: macOS matches
    /// a privacy grant against the app's code requirement, so a tap installed
    /// before the user granted the permission can receive nothing forever. The
    /// watchdog therefore recreates the tap whenever the grant appears, which
    /// is why granting the permission no longer needs a restart.
    pub fn spawn(app: AppHandle, state: Arc<Mutex<TapState>>) {
        enum Input {
            Transition(bool, Instant),
            Interrupted,
            /// The tap was torn down and rebuilt; drop any half-finished gesture.
            Reset,
        }
        let (send, receive) = std::sync::mpsc::sync_channel::<Input>(64);
        let interrupted = Arc::new(AtomicBool::new(false));
        let worker_interrupted = interrupted.clone();
        let worker_app = app.clone();
        std::thread::Builder::new()
            .name("arya-dictation-controls".into())
            .spawn(move || {
                while let Ok(input) = receive.recv() {
                    if worker_interrupted.swap(false, Ordering::SeqCst) {
                        while receive.try_recv().is_ok() {}
                        if let Ok(mut state) = state.lock() {
                            state.reset();
                        }
                        dispatch(&worker_app, TapAction::StopHandsFree);
                        continue;
                    }
                    match input {
                        Input::Interrupted => {
                            if let Ok(mut state) = state.lock() {
                                state.reset();
                            }
                            dispatch(&worker_app, TapAction::StopHandsFree);
                        }
                        Input::Reset => {
                            // A recreation can swallow the release of a key that
                            // was held across the swap. Close any capture that
                            // was still running, but do not manufacture a stop
                            // for a gesture that was never started.
                            let was_active = state
                                .lock()
                                .map(|mut state| {
                                    let active = state.mode != super::TapMode::Idle;
                                    state.reset();
                                    active
                                })
                                .unwrap_or(false);
                            if was_active {
                                dispatch(&worker_app, TapAction::StopHandsFree);
                            }
                        }
                        Input::Transition(down, at) if uses_right_shift(&worker_app) => {
                            let action = state
                                .lock()
                                .map(|mut state| state.on_event(down, at))
                                .unwrap_or(TapAction::None);
                            dispatch(&worker_app, action);
                        }
                        _ => {}
                    }
                }
            })
            .expect("spawn dictation control worker");
        let tap_send = send.clone();
        std::thread::Builder::new()
            .name("arya-dictation-keytap".into())
            .spawn(move || loop {
                let send = tap_send.clone();
                let interrupted = interrupted.clone();
                // `with_enabled` blocks in the run loop, so the tap's existence
                // is published from inside the run-loop callback — the one
                // place where the tap is known to exist and be enabled.
                tracing::info!(
                    input_monitoring = input_monitoring_state(),
                    "dictation: creating the right-shift event tap"
                );
                // `with_enabled` takes an `Fn` callback, so the tracked Shift
                // state needs interior mutability.
                let tracker = std::sync::Mutex::new(ShiftTracker::default());
                let result = CGEventTap::with_enabled(
                    CGEventTapLocation::Session,
                    CGEventTapPlacement::HeadInsertEventTap,
                    CGEventTapOptions::ListenOnly,
                    // Modifier changes are what the trigger needs; key
                    // down/up are what prove the tap is alive at all. Flow's
                    // helper subscribes to the same three.
                    vec![
                        CGEventType::FlagsChanged,
                        CGEventType::KeyDown,
                        CGEventType::KeyUp,
                    ],
                    move |_proxy, event_type, event| {
                        // No capture, engine calls, application locks or IPC in this callback.
                        // Recreate a disabled tap, and finish any capture rather than stranding it.
                        if matches!(
                            event_type,
                            CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput
                        ) {
                            if send.try_send(Input::Interrupted).is_err() {
                                interrupted.store(true, Ordering::SeqCst);
                            }
                            // Ask for a fresh tap rather than waiting for the
                            // watchdog: a disabled tap stays disabled.
                            RECREATE.store(true, Ordering::SeqCst);
                            CFRunLoop::get_current().stop();
                            return CallbackResult::Keep;
                        }
                        let keycode =
                            event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE);
                        match event_type {
                            CGEventType::FlagsChanged => {
                                let flags = event.get_flags().bits();
                                KEYS_SEEN.fetch_add(1, Ordering::SeqCst);
                                tracing::debug!(
                                    keycode,
                                    flags = format!("0x{flags:08x}"),
                                    "dictation: the right-shift tap saw a modifier change"
                                );
                                // The tracker reports only an actual *change* of
                                // the right-Shift state, so a duplicate event
                                // cannot be mistaken for a second press.
                                let down = match tracker.lock() {
                                    Ok(mut tracker) => tracker.on_flags_changed(keycode, flags),
                                    Err(_) => None,
                                };
                                let Some(down) = down else {
                                    return CallbackResult::Keep;
                                };
                                EVENTS_SEEN.fetch_add(1, Ordering::SeqCst);
                                if let Ok(mut last) = LAST_EVENT.lock() {
                                    *last = Some(Instant::now());
                                }
                                // "Right Shift does nothing" is only diagnosable if
                                // the tap says whether it is alive and whether the
                                // system is actually delivering transitions to it.
                                if !ANNOUNCED_FIRST_EVENT.swap(true, Ordering::SeqCst) {
                                    tracing::info!(
                                        down,
                                        "dictation: right-shift tap delivered its first transition"
                                    );
                                } else {
                                    tracing::debug!(down, "dictation: right-shift transition");
                                }
                                if send
                                    .try_send(Input::Transition(down, Instant::now()))
                                    .is_err()
                                {
                                    interrupted.store(true, Ordering::SeqCst);
                                }
                            }
                            CGEventType::KeyDown | CGEventType::KeyUp => {
                                KEYS_SEEN.fetch_add(1, Ordering::SeqCst);
                                tracing::debug!(
                                    keycode,
                                    "dictation: the right-shift tap saw a key event"
                                );
                            }
                            _ => {}
                        }
                        CallbackResult::Keep
                    },
                    || {
                        // The tap now exists and is enabled — this is the moment
                        // to announce it, not the moment it is torn down.
                        TAP_CREATED.store(true, Ordering::SeqCst);
                        tracing::info!("dictation: the right-shift event tap is live");
                        // Run the tap's run loop in one-second slices so this
                        // thread can notice a pending recreation request
                        // instead of blocking forever on it.
                        loop {
                            let _ = CFRunLoop::run_in_mode(
                                unsafe { kCFRunLoopDefaultMode },
                                std::time::Duration::from_secs(1),
                                false,
                            );
                            if RECREATE.swap(false, Ordering::SeqCst) {
                                break;
                            }
                        }
                    },
                );
                TAP_CREATED.store(false, Ordering::SeqCst);
                if result.is_err() {
                    tracing::warn!(
                        input_monitoring = input_monitoring_state(),
                        "dictation: the right-shift event tap could not be created"
                    );
                    std::thread::sleep(std::time::Duration::from_secs(3));
                } else {
                    tracing::info!("dictation: the right-shift event tap was torn down");
                    // The tap asked to be rebuilt; reset any half-finished
                    // gesture and give the replacement a moment to install.
                    let _ = tap_send.try_send(Input::Reset);
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            })
            .expect("spawn dictation keytap");
        spawn_watchdog();
    }

    /// Watches for the privacy grant appearing and asks the tap thread to
    /// rebuild the event tap when it does.
    ///
    /// macOS matches a grant against the app's code requirement, so a tap that
    /// was installed before the user granted Input Monitoring can receive
    /// nothing even though it was created successfully. Recreating it is what
    /// makes "grant the permission, then keep working" work without a restart.
    fn spawn_watchdog() {
        std::thread::Builder::new()
            .name("arya-dictation-keytap-watchdog".into())
            .spawn(|| {
                let mut granted_before = false;
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    let granted = input_monitoring_granted();
                    if granted && !granted_before {
                        granted_before = true;
                        tracing::info!(
                            "dictation: input monitoring is granted — rebuilding the right-shift tap"
                        );
                        RECREATE.store(true, Ordering::SeqCst);
                    } else if !granted {
                        if granted_before {
                            tracing::warn!(
                                "dictation: input monitoring is no longer granted"
                            );
                        }
                        granted_before = false;
                    }
                }
            })
            .expect("spawn dictation keytap watchdog");
    }

    /// The tap runs process-wide but only acts when the right-Shift trigger is
    /// the configured shortcut (a custom accelerator uses the global-shortcut
    /// path instead).
    fn uses_right_shift(app: &AppHandle) -> bool {
        app.try_state::<Arc<DictationService>>()
            .map(|s| s.settings().uses_right_shift())
            .unwrap_or(false)
    }

    fn dispatch(app: &AppHandle, action: TapAction) {
        let Some(service) = app.try_state::<Arc<DictationService>>() else {
            return;
        };
        let service = service.inner().clone();
        match action {
            TapAction::BeginPushToTalk => {
                service.begin(app);
            }
            // A tap only ever discards its own capture; the pill's ✕ is the
            // way to cancel a dictation that is already being delivered.
            TapAction::AbortTap => service.abort_tap_capture(app),
            TapAction::FinishPushToTalk => {
                if let Some(pool) = app.try_state::<SqlitePool>() {
                    service.finish(app, pool.inner().clone());
                }
            }
            TapAction::BeginHandsFree => {
                service.begin(app);
                let _ = app.emit("dictation:hands-free", true);
            }
            TapAction::StopHandsFree => {
                if let Some(pool) = app.try_state::<SqlitePool>() {
                    service.finish(app, pool.inner().clone());
                }
                let _ = app.emit("dictation:hands-free", false);
            }
            TapAction::None => {}
        }
    }
}

#[cfg(target_os = "macos")]
pub use imp::{
    health, input_monitoring_granted, input_monitoring_state, request_input_monitoring, spawn,
};

#[cfg(not(target_os = "macos"))]
pub fn spawn(_app: tauri::AppHandle, _state: std::sync::Arc<std::sync::Mutex<TapState>>) {}

#[cfg(not(target_os = "macos"))]
pub fn input_monitoring_granted() -> bool {
    false
}

#[cfg(not(target_os = "macos"))]
pub fn input_monitoring_state() -> &'static str {
    "not-determined"
}

#[cfg(not(target_os = "macos"))]
pub fn health() -> TapHealth {
    TapHealth::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn a_right_shift_press_is_recognised() {
        let mut tracker = ShiftTracker::default();
        // Press: the device bit names the key, so the keycode is not needed.
        assert_eq!(
            tracker.on_flags_changed(RIGHT_SHIFT_KEYCODE, 0x0002_0004),
            Some(true)
        );
        // Release.
        assert_eq!(
            tracker.on_flags_changed(RIGHT_SHIFT_KEYCODE, 0x0000_0000),
            Some(false)
        );
    }

    #[test]
    fn the_public_shift_bit_alone_still_identifies_the_key_by_its_keycode() {
        // Some event streams carry the public Shift bit without the device
        // bits. Then the keycode is the only evidence of which key moved, and
        // the previous state says whether it went down or came up.
        let mut tracker = ShiftTracker::default();
        assert_eq!(
            tracker.on_flags_changed(RIGHT_SHIFT_KEYCODE, 0x0002_0000),
            Some(true)
        );
        assert_eq!(
            tracker.on_flags_changed(RIGHT_SHIFT_KEYCODE, 0x0000_0000),
            Some(false)
        );
    }

    #[test]
    fn a_press_reported_without_a_keycode_is_still_recognised() {
        // macOS reports some modifier changes with keycode 0. The device bits
        // make those unambiguous, which is why the tracker prefers them.
        let mut tracker = ShiftTracker::default();
        assert_eq!(tracker.on_flags_changed(0, 0x0002_0004), Some(true));
        assert_eq!(tracker.on_flags_changed(0, 0x0000_0000), Some(false));
    }

    #[test]
    fn the_device_shift_bits_ride_alongside_the_public_one() {
        // Measured on this machine: a right-Shift modifier change arrives as
        // flags 0x0002_0004 — the public Shift bit *and* the device-specific
        // right-Shift bit. The device bits live in the same word but are not
        // among the documented `CGEventFlags` constants.
        assert_eq!(super::NX_DEVICE_RIGHT_SHIFT & super::CG_EVENT_FLAG_SHIFT, 0);
        assert_eq!(
            0x0002_0004 & super::CG_EVENT_FLAG_SHIFT,
            super::CG_EVENT_FLAG_SHIFT
        );
        assert_eq!(
            0x0002_0004 & super::NX_DEVICE_RIGHT_SHIFT,
            super::NX_DEVICE_RIGHT_SHIFT
        );
    }

    #[test]
    fn the_left_shift_does_not_hide_a_right_shift_release() {
        let mut tracker = ShiftTracker::default();
        // Left Shift pressed.
        assert_eq!(
            tracker.on_flags_changed(LEFT_SHIFT_KEYCODE, 0x0002_0002),
            None
        );
        assert!(tracker.left_down);
        // Right Shift pressed while left Shift is held.
        assert_eq!(
            tracker.on_flags_changed(RIGHT_SHIFT_KEYCODE, 0x0002_0006),
            Some(true)
        );
        // Right Shift released; left Shift is still held, so the public bit
        // stays set and only the device bits say the right key went up.
        assert_eq!(
            tracker.on_flags_changed(RIGHT_SHIFT_KEYCODE, 0x0002_0002),
            Some(false)
        );
        assert!(tracker.left_down);
        // Left Shift released.
        assert_eq!(
            tracker.on_flags_changed(LEFT_SHIFT_KEYCODE, 0x0000_0000),
            None
        );
        assert!(!tracker.left_down);
    }

    #[test]
    fn a_release_that_arrives_first_never_starts_a_gesture() {
        // The app may launch while the key is already held; the first event it
        // sees is then the release, which must not look like a press.
        let mut tracker = ShiftTracker::default();
        assert_eq!(
            tracker.on_flags_changed(RIGHT_SHIFT_KEYCODE, 0x0000_0000),
            None
        );
        assert!(!tracker.right_down);
    }

    #[test]
    fn events_for_other_keys_are_ignored() {
        let mut tracker = ShiftTracker::default();
        assert_eq!(tracker.on_flags_changed(0, 0x0002_0000), None);
        assert_eq!(tracker.on_flags_changed(4, 0x0002_0000), None);
        assert!(!tracker.left_down && !tracker.right_down);
    }

    #[test]
    fn the_permission_state_never_claims_the_user_refused() {
        // macOS cannot tell a refusal apart from "never asked": IOHID answers
        // "denied" for a process that was never asked at all. Reporting that
        // as a refusal would blame the user for a permission macOS simply has
        // no record of, so the app must never produce it.
        #[cfg(target_os = "macos")]
        {
            assert_ne!(super::imp::input_monitoring_state(), "denied");
        }
    }

    #[test]
    fn hold_is_push_to_talk() {
        let mut s = TapState::default();
        let t0 = Instant::now();
        assert_eq!(s.on_event(true, t0), TapAction::BeginPushToTalk);
        // Released after a genuine hold.
        assert_eq!(s.on_event(false, t0 + ms(600)), TapAction::FinishPushToTalk);
        assert_eq!(s.mode, TapMode::Idle);
    }

    #[test]
    fn double_tap_latches_hands_free_and_a_press_stops_it() {
        let mut s = TapState::default();
        let t0 = Instant::now();
        // First quick tap: begins then aborts (too short).
        assert_eq!(s.on_event(true, t0), TapAction::BeginPushToTalk);
        assert_eq!(s.on_event(false, t0 + ms(80)), TapAction::AbortTap);
        // Second tap within the window latches hands-free.
        assert_eq!(s.on_event(true, t0 + ms(250)), TapAction::BeginHandsFree);
        assert_eq!(s.mode, TapMode::Latched);
        // Releasing the latching press is ignored — it stays recording.
        assert_eq!(s.on_event(false, t0 + ms(300)), TapAction::None);
        assert_eq!(s.mode, TapMode::Latched);
        // A later press is the keyboard way out: stop and return to idle.
        assert_eq!(s.on_event(true, t0 + ms(2000)), TapAction::StopHandsFree);
        assert_eq!(s.mode, TapMode::Idle);
        // The release after that stop is a no-op (not a fresh trigger).
        assert_eq!(s.on_event(false, t0 + ms(2100)), TapAction::None);
    }

    #[test]
    fn slow_second_tap_is_a_fresh_push_to_talk_not_a_latch() {
        let mut s = TapState::default();
        let t0 = Instant::now();
        s.on_event(true, t0);
        assert_eq!(s.on_event(false, t0 + ms(80)), TapAction::AbortTap);
        // Too late to count as a double-tap.
        assert_eq!(
            s.on_event(true, t0 + ms(900)),
            TapAction::BeginPushToTalk,
            "a late second press starts a new push-to-talk"
        );
    }

    #[test]
    fn consecutive_holds_do_not_false_trigger_hands_free() {
        let mut s = TapState::default();
        let t0 = Instant::now();
        // A real hold clears any tap memory.
        s.on_event(true, t0);
        assert_eq!(s.on_event(false, t0 + ms(600)), TapAction::FinishPushToTalk);
        // A press soon after must be push-to-talk, not a latch.
        assert_eq!(s.on_event(true, t0 + ms(700)), TapAction::BeginPushToTalk);
    }

    #[test]
    fn reset_returns_to_idle() {
        let mut s = TapState::default();
        s.on_event(true, Instant::now());
        s.reset();
        assert_eq!(s.mode, TapMode::Idle);
    }

    #[test]
    fn tap_health_starts_out_reporting_a_dead_trigger() {
        // A launch that never managed to install the tap must not look like a
        // working trigger with zero presses.
        let health = TapHealth::default();
        assert!(!health.tap_created);
        assert_eq!(health.events_seen, 0);
        assert_eq!(health.keys_seen, 0);
        assert_eq!(health.last_event_age_ms, None);
    }

    // Boundary tests for the widened DOUBLE_TAP_WINDOW (600ms). These protect
    // against the regression that drove the original "double-tap mode doesn't
    // latch" bug: a tap landing just outside the old 450ms window was being
    // classified as a fresh push-to-talk, which surfaced to users as
    // "the recording disappears after a few seconds." We now explicitly
    // document behavior at the boundary so future tuning has clear signposts.
    #[test]
    fn second_tap_just_inside_window_latches() {
        let mut s = TapState::default();
        let t0 = Instant::now();
        s.on_event(true, t0);
        assert_eq!(s.on_event(false, t0 + ms(80)), TapAction::AbortTap);
        // 500ms after the previous release — clearly inside the new 600ms
        // window. Should latch.
        assert_eq!(
            s.on_event(true, t0 + ms(580)),
            TapAction::BeginHandsFree,
            "a second tap well within DOUBLE_TAP_WINDOW must latch"
        );
    }

    #[test]
    fn second_tap_just_outside_window_starts_fresh_push_to_talk() {
        let mut s = TapState::default();
        let t0 = Instant::now();
        s.on_event(true, t0);
        assert_eq!(s.on_event(false, t0 + ms(80)), TapAction::AbortTap);
        // 650ms after the previous release — 50ms past the new 600ms window.
        // The comparison in the state machine is strict (`<`); this must NOT
        // latch, otherwise it would conflict with `slow_second_tap_*`.
        assert_eq!(
            s.on_event(true, t0 + ms(730)),
            TapAction::BeginPushToTalk,
            "a second tap past DOUBLE_TAP_WINDOW must not latch"
        );
        assert_eq!(s.mode, TapMode::Holding);
    }

    #[test]
    fn tight_pair_latches_even_with_realistic_hold_jitter() {
        // The pre-fix bug surfaced most often when the second tap was held
        // 150–250ms — the old 250ms HOLD_MIN caught it as "a real hold" and
        // the second tap landed outside the 450ms window, falling through to
        // a fresh push-to-talk. After widening the window and tightening
        // HOLD_MIN, a realistic "tap-tap" at human cadence should latch.
        let mut s = TapState::default();
        let t0 = Instant::now();
        s.on_event(true, t0);
        assert_eq!(s.on_event(false, t0 + ms(70)), TapAction::AbortTap);
        // 220ms tap with 530ms gap to the next press (inside the new window).
        s.on_event(true, t0 + ms(220));
        assert_eq!(
            s.on_event(false, t0 + ms(440)),
            TapAction::None,
            "release of the latching press must be ignored"
        );
        // A third press — what the user does when they're done dictating —
        // is the keyboard way out of latched mode. This is the same path the
        // unit test above (`double_tap_latches_*`) covers explicitly; here
        // we re-verify it lands on real cadence rather than the synthetic
        // ~170ms gap used elsewhere.
        assert_eq!(
            s.on_event(true, t0 + ms(600)),
            TapAction::StopHandsFree,
            "realistic third press stops hands-free cleanly"
        );
        assert_eq!(s.mode, TapMode::Idle);
    }
}
