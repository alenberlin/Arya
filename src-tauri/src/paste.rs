//! Inserting text into the foreground app (macOS).
//!
//! Delivery is a chain, not a single shot:
//!
//! * The target is re-resolved **at delivery time**. An application that
//!   re-creates its focused accessibility element while the user is speaking
//!   is still found, because the *application* is identified, not the element.
//! * Several mechanisms are tried until one is **observed** to work. A
//!   mechanism is only abandoned when the target's content is provably
//!   unchanged, so a slow application is never pasted into twice.
//! * The outcome is classified into a verdict that separates "landed and
//!   proven" from "landed but unproven" from "did not land".
//!
//! The transcript is never lost: the dictation service records it before this
//! module runs, so a failed delivery is a recoverable transcript rather than
//! lost words.

use std::time::Duration;

/// How long the application's normal paste chord is given to be observed.
const PRIMARY_WINDOW: Duration = Duration::from_millis(1400);
/// How long a held modifier key may delay the paste chord before the
/// dictation is left on the clipboard for the user to paste.
const MODIFIER_RELEASE_WAIT: Duration = Duration::from_millis(1500);
/// How often the target is polled while waiting for an edit to land.
const POLL_INTERVAL: Duration = Duration::from_millis(20);
/// How long to settle after handing focus back to the target application.
const FOCUS_RECOVERY_SETTLE: Duration = Duration::from_millis(60);
/// How much text around the caret is kept as context, in UTF-16 units.
const SURROUNDINGS_RADIUS: usize = 600;

#[derive(Debug, thiserror::Error)]
pub enum PasteError {
    #[error("Arya needs Accessibility permission to insert text. Enable Arya in System Settings → Privacy & Security → Accessibility, then dictate again")]
    AccessibilityDenied,
    #[error("pasteboard error: {0}")]
    Pasteboard(String),
    #[error("Text may already be inserted, but the clipboard could not be restored. Check the target before pasting again.")]
    ClipboardRestore,
    #[error("event synthesis failed")]
    EventSynthesis,
    #[error("the original text field is no longer focused; recover the text from history")]
    TargetChanged,
    #[cfg(not(target_os = "macos"))]
    #[error("unsupported platform")]
    Unsupported,
}

/// Minimal Security.framework FFI: "is my own signature trusted?".
///
/// Two independent questions have to be answered, and only the second one
/// predicts whether macOS will honour a privacy grant:
///
/// 1. *Is the signature intact?* — `SecStaticCodeCheckValidity` with a NULL
///    requirement. This only proves the bytes still match the signature.
/// 2. *Does the chain reach an anchor macOS trusts?* — the signing
///    certificates are evaluated against the user's trust settings with
///    `SecTrustEvaluateWithError`.
///
/// The first question alone is worthless here: an ad-hoc signature and a
/// signature made with a certificate macOS does not trust both validate. A
/// build signed with an untrusted certificate is the dangerous case, because
/// System Settings shows the app as granted while every request is denied.
///
/// The **whole** certificate chain is required. Evaluating the leaf alone
/// fails even for Apple's own binaries, because the intermediates are missing
/// and the chain cannot be built.
#[cfg(target_os = "macos")]
mod security {
    use std::ffi::c_void;

    const ERR_SUCCESS: i32 = 0;
    /// `kSecCSSigningInformation` (`1 << 1`)
    const SIGNING_INFORMATION: u32 = 2;

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        fn SecCodeCopySelf(flags: u32, out: *mut *mut c_void) -> i32;
        fn SecCodeCopyStaticCode(code: *mut c_void, flags: u32, out: *mut *mut c_void) -> i32;
        fn SecStaticCodeCheckValidity(
            code: *mut c_void,
            flags: u32,
            requirement: *mut c_void,
        ) -> i32;
        fn SecCodeCopySigningInformation(
            code: *mut c_void,
            flags: u32,
            out: *mut *mut c_void,
        ) -> i32;
        fn SecTrustCreateWithCertificates(
            certificates: *const c_void,
            policies: *const c_void,
            trust: *mut *mut c_void,
        ) -> i32;
        fn SecPolicyCreateBasicX509() -> *mut c_void;
        fn SecTrustEvaluateWithError(trust: *mut c_void, error: *mut *mut c_void) -> u8;
        /// `kSecCodeInfoCertificates` — the CFString key holding the chain.
        static kSecCodeInfoCertificates: *const c_void;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRetain(value: *const c_void);
        fn CFRelease(value: *const c_void);
        fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
        fn CFArrayGetCount(array: *const c_void) -> isize;
    }

    /// The running process's own static code object.
    fn self_static_code() -> *mut c_void {
        unsafe {
            let mut code: *mut c_void = std::ptr::null_mut();
            if SecCodeCopySelf(0, &mut code) != ERR_SUCCESS || code.is_null() {
                return std::ptr::null_mut();
            }
            let mut static_code: *mut c_void = std::ptr::null_mut();
            let created = SecCodeCopyStaticCode(code, 0, &mut static_code);
            CFRelease(code as *const c_void);
            if created != ERR_SUCCESS {
                return std::ptr::null_mut();
            }
            static_code
        }
    }

    /// What macOS thinks of this build's code signature.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum TrustOutcome {
        /// The chain reaches an anchor macOS trusts.
        Trusted,
        /// Ad-hoc signature: no certificate at all, so nothing can be trusted.
        Unsigned,
        /// Signed, but the chain reaches no trusted anchor.
        UntrustedCertificate,
        /// The signature could not be read.
        Unreadable,
    }

    /// Whether the running process's own code signature is valid and trusted.
    pub fn current_code_is_trusted() -> bool {
        matches!(trust_outcome(), TrustOutcome::Trusted)
    }

    /// Classify this build's own code signature.
    pub fn trust_outcome() -> TrustOutcome {
        unsafe {
            let static_code = self_static_code();
            if static_code.is_null() {
                return TrustOutcome::Unreadable;
            }
            let outcome = classify(static_code);
            CFRelease(static_code as *const c_void);
            outcome
        }
    }

    unsafe fn classify(static_code: *mut c_void) -> TrustOutcome {
        if !signature_is_intact(static_code) {
            return TrustOutcome::Unreadable;
        }
        match signing_certificates(static_code) {
            None => TrustOutcome::Unsigned,
            Some(certificates) => {
                let trusted = certificates_are_trusted(certificates);
                CFRelease(certificates);
                if trusted {
                    TrustOutcome::Trusted
                } else {
                    TrustOutcome::UntrustedCertificate
                }
            }
        }
    }

    /// The chain of signing certificates, or `None` for an ad-hoc signature.
    ///
    /// The returned array is retained for the caller, who must release it.
    unsafe fn signing_certificates(static_code: *mut c_void) -> Option<*const c_void> {
        let mut info: *mut c_void = std::ptr::null_mut();
        if SecCodeCopySigningInformation(static_code, SIGNING_INFORMATION, &mut info) != ERR_SUCCESS
            || info.is_null()
        {
            return None;
        }
        let certificates = CFDictionaryGetValue(info, kSecCodeInfoCertificates);
        let found = if certificates.is_null() || CFArrayGetCount(certificates) == 0 {
            None
        } else {
            // The array is owned by the dictionary, so it has to be retained
            // before the dictionary goes away.
            CFRetain(certificates);
            Some(certificates)
        };
        CFRelease(info as *const c_void);
        found
    }

    /// Does the embedded signature still match the bytes it covers?
    ///
    /// The third argument of `SecStaticCodeCheckValidity` is a
    /// `SecRequirementRef`, not an out-parameter: NULL means "no additional
    /// requirement".
    unsafe fn signature_is_intact(static_code: *mut c_void) -> bool {
        let status = SecStaticCodeCheckValidity(static_code, 0, std::ptr::null_mut());
        status == ERR_SUCCESS
    }

    /// Does the signing chain reach an anchor macOS trusts?
    unsafe fn certificates_are_trusted(certificates: *const c_void) -> bool {
        let policy = SecPolicyCreateBasicX509();
        let mut trust: *mut c_void = std::ptr::null_mut();
        let created = SecTrustCreateWithCertificates(certificates, policy, &mut trust);
        if !policy.is_null() {
            CFRelease(policy as *const c_void);
        }
        if created != ERR_SUCCESS || trust.is_null() {
            return false;
        }
        let mut error: *mut c_void = std::ptr::null_mut();
        let trusted = SecTrustEvaluateWithError(trust, &mut error) != 0;
        if !error.is_null() {
            CFRelease(error);
        }
        CFRelease(trust as *const c_void);
        trusted
    }
}

/// How a delivery landed in the target application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DeliveryVerdict {
    /// The complete expected edit was observed at the target.
    Inserted,
    /// The dictated text is present in the target, but the surrounding content
    /// differs from what was predicted, so the exact position is unproven.
    AnchorMismatch,
    /// The target changed but the dictated text is gone: it accepted the edit
    /// and then discarded it.
    ///
    /// No longer produced: editors rewrite content in ways a read-back cannot
    /// distinguish from a discarded edit, so such a change is `Unverified`.
    /// Kept because history rows written earlier carry it.
    #[allow(dead_code)]
    TranscriptRegionRemoved,
    /// The delivery was dispatched, but the target exposes no readable surface
    /// to confirm it.
    Unverified,
    /// The target does not accept edits.
    Blocked,
    /// A modifier key stayed held, so the paste chord would have arrived as a
    /// different shortcut. The dictation was left on the clipboard instead.
    OnClipboard,
    /// Nothing was delivered.
    Failed,
}

impl DeliveryVerdict {
    /// Stable identifier persisted alongside the history row.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inserted => "inserted",
            Self::AnchorMismatch => "anchor_mismatch",
            Self::TranscriptRegionRemoved => "transcript_region_removed",
            Self::Unverified => "unverified",
            Self::Blocked => "blocked",
            Self::OnClipboard => "on_clipboard",
            Self::Failed => "failed",
        }
    }

    /// The coarse bucket used by the existing delivery-status column.
    pub fn status(self) -> &'static str {
        match self {
            Self::Inserted => "confirmed",
            Self::AnchorMismatch | Self::Unverified | Self::OnClipboard => "unconfirmed",
            Self::TranscriptRegionRemoved | Self::Blocked | Self::Failed => "failed",
        }
    }

    /// True when the text is known to be present in the target.
    pub fn landed(self) -> bool {
        matches!(self, Self::Inserted | Self::AnchorMismatch)
    }
}

/// The mechanism that put the text into the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DeliveryMechanism {
    /// The application's normal paste chord (⌘V).
    CommandV,
    /// A direct accessibility value assignment. Last resort.
    AccessibilityValue,
}

impl DeliveryMechanism {
    /// Stable identifier persisted alongside the history row.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CommandV => "command_v",
            Self::AccessibilityValue => "accessibility_value",
        }
    }
}

/// The outcome of a delivery attempt.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeliveryReport {
    pub verdict: DeliveryVerdict,
    pub mechanism: Option<DeliveryMechanism>,
}

/// The application that was frontmost at key-down, as NSWorkspace reports it.
/// Reading it needs no accessibility call; [`resolve_target`] turns it into a
/// full [`TargetApp`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrontmostApp {
    pub bundle_id: Option<String>,
    pub name: Option<String>,
    /// Process id, used to ask that application (not whatever is frontmost
    /// later) for its focused element.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pid: Option<i32>,
}

/// Info about the app that will receive the paste.
#[derive(Debug, Clone, Default, serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct TargetApp {
    pub bundle_id: Option<String>,
    pub name: Option<String>,
    /// The text surrounding the caret in the target, captured when dictation
    /// started. It gives the cleanup stage context and acts as the anchor for
    /// verifying the insertion.
    pub surroundings: Option<String>,
    /// The process that held keyboard focus when dictation started. Delivery
    /// identifies the target by application, so a re-created accessibility
    /// element does not invalidate it.
    #[cfg(target_os = "macos")]
    #[serde(skip)]
    #[specta(skip)]
    app_pid: Option<i32>,
    #[cfg(target_os = "macos")]
    #[serde(skip)]
    #[specta(skip)]
    native: Option<std::sync::Arc<macos::NativeTarget>>,
}

/// Bundle ids treated as email compose surfaces.
pub const EMAIL_BUNDLE_IDS: &[&str] = &[
    "com.apple.mail",
    "com.microsoft.Outlook",
    "com.readdle.smartemail-Mac",
    "com.superhuman.electron",
    "com.airmailapp.airmail",
    "com.mimestream.Mimestream",
];

pub fn is_email_app(bundle_id: Option<&str>) -> bool {
    bundle_id.is_some_and(|id| EMAIL_BUNDLE_IDS.contains(&id))
}

/// Applications whose text surface is a terminal scrollback rather than an
/// accessibility-editable field.
const TERMINAL_BUNDLE_IDS: &[&str] = &[
    "com.apple.Terminal",
    "com.googlecode.iterm2",
    "co.zeit.hyper",
    "com.mitchellh.ghostty",
    "net.kovidgoyal.kitty",
    "com.github.wez.wezterm",
    "org.alacritty",
    "dev.warp.warp-stable",
];

/// How text is delivered into a particular application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryStrategy {
    /// Paste chords to try, in order. Only ⌘V: ⌃V is not a paste chord
    /// outside legacy Cocoa (page-down in text views, literal-next in
    /// terminals), so it could only do damage.
    pub chords: &'static [DeliveryMechanism],
    /// Whether a direct accessibility value assignment may be attempted.
    pub allow_accessibility_value: bool,
}

/// The delivery strategy for a target application.
///
/// Terminal-style surfaces expose a scrollback rather than an editable field,
/// so a direct value assignment is not offered for them.
pub fn strategy_for(bundle_id: Option<&str>) -> DeliveryStrategy {
    let terminal_like = bundle_id.is_some_and(|id| TERMINAL_BUNDLE_IDS.contains(&id));
    DeliveryStrategy {
        chords: &[DeliveryMechanism::CommandV],
        allow_accessibility_value: !terminal_like,
    }
}

// ----------------------------------------------------------------------------
// The delivery chain.
//
// snapshot → stage → ⌘V → observe → (settle → re-read → guarded AX write) →
// deferred restore. It is generic over the target, the pasteboard and the
// clock so every timing and verdict decision is exercised by tests; the macOS
// adapters only translate calls to AX, NSPasteboard and CGEvent.
// ----------------------------------------------------------------------------

/// One pasteboard item as `(type identifier, bytes)` pairs. Plain data, so the
/// deferred restore can own it on another thread.
pub(crate) type PreservedItem = Vec<(String, Vec<u8>)>;
/// Every preserved pasteboard item, in pasteboard order.
pub(crate) type ClipboardSnapshot = Vec<PreservedItem>;

/// Monotonic time as seen by the delivery chain, injected so the observation
/// and settle windows can be driven by a fake clock in tests.
pub(crate) trait Clock: Send + Sync + 'static {
    /// Time elapsed since an arbitrary, fixed origin.
    fn now(&self) -> Duration;
    /// Lets `duration` pass on the calling thread.
    fn sleep(&self, duration: Duration);
    /// Blocks until `now()` has reached `deadline`, without driving time.
    fn wait_until(&self, deadline: Duration);
}

/// The real monotonic clock.
pub(crate) struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        static ORIGIN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        ORIGIN.get_or_init(std::time::Instant::now).elapsed()
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }

    fn wait_until(&self, deadline: Duration) {
        self.sleep(deadline.saturating_sub(self.now()));
    }
}

/// The application that receives a delivery, as the chain sees it.
pub(crate) trait DeliveryTarget {
    /// Fails when the target application no longer holds keyboard focus.
    fn confirm_focus(&self) -> Result<(), PasteError>;
    /// The focused element's text, or `None` when it cannot be read (including
    /// an accessibility call that timed out).
    fn value(&self) -> Option<String>;
    /// The focused element's selection, in UTF-16 units.
    fn selected_range(&self) -> Option<(usize, usize)>;
    /// Whether the focused element's value accepts a direct assignment.
    fn value_settable(&self) -> bool;
    /// Assigns the focused element's value; `false` when the call reported an
    /// error. An error does not prove the value was not applied.
    fn set_value(&self, value: &str) -> bool;
    /// Whether a modifier key (⇧ ⌃ ⌥ ⌘) is physically held right now.
    fn modifiers_held(&self) -> bool;
    /// Synthesises the paste chord.
    fn dispatch(&self, chord: DeliveryMechanism) -> Result<(), PasteError>;
}

/// The pasteboard the dictation is staged on.
pub(crate) trait Clipboard: Send + Sync + 'static {
    /// The pasteboard's change count.
    fn change_count(&self) -> isize;
    /// Preserves as much of the current contents as can be read. Never fails:
    /// incomplete preservation must not cost the user their dictation.
    fn snapshot(&self) -> ClipboardSnapshot;
    /// Replaces the contents with `text`, returning the resulting change count.
    fn write_text(&self, text: &str) -> Result<isize, PasteError>;
    /// Puts `snapshot` back unless the board moved past `owned_change`, i.e.
    /// unless someone copied something newer since Arya staged its text.
    fn restore(&self, snapshot: ClipboardSnapshot, owned_change: isize) -> Result<(), PasteError>;
}

/// Copies every readable type of every pasteboard item.
///
/// `read` lists an item's `(type, data)` pairs; `None` data is a type the
/// owner could not (or would not) provide. Such a type is skipped rather than
/// failing the delivery, and an item left with no readable type is dropped so
/// writing the snapshot back cannot fail on an empty item.
fn preserve_items<I>(
    items: impl IntoIterator<Item = I>,
    read: impl Fn(&I) -> Vec<(String, Option<Vec<u8>>)>,
) -> ClipboardSnapshot {
    items
        .into_iter()
        .filter_map(|item| {
            let preserved: PreservedItem = read(&item)
                .into_iter()
                .filter_map(|(kind, data)| {
                    if data.is_none() {
                        tracing::warn!(
                            pasteboard_type = %kind,
                            "clipboard type could not be read; it will not be restored"
                        );
                    }
                    data.map(|bytes| (kind, bytes))
                })
                .collect();
            if preserved.is_empty() {
                tracing::warn!("clipboard item has no readable type; it will not be restored");
                None
            } else {
                Some(preserved)
            }
        })
        .collect()
}

/// Builds pasteboard items back from a snapshot. A type the new item refuses
/// is skipped, and an item that accepted no type is dropped.
fn build_items<I>(
    snapshot: &ClipboardSnapshot,
    new_item: impl Fn() -> I,
    set: impl Fn(&I, &str, &[u8]) -> bool,
) -> Vec<I> {
    snapshot
        .iter()
        .filter_map(|types| {
            let item = new_item();
            let mut accepted_any = false;
            for (kind, bytes) in types {
                if set(&item, kind, bytes) {
                    accepted_any = true;
                } else {
                    tracing::warn!(
                        pasteboard_type = %kind,
                        "clipboard type could not be restored; skipping it"
                    );
                }
            }
            accepted_any.then_some(item)
        })
        .collect()
}

/// Reads a snapshot, retrying once if the board changed during the read.
///
/// When it changed again the most recent read is kept: it is the closest
/// available picture of the user's clipboard, and failing instead would cost
/// the user the dictation.
fn best_effort_snapshot(
    change_count: impl Fn() -> isize,
    mut read: impl FnMut() -> ClipboardSnapshot,
) -> ClipboardSnapshot {
    let before = change_count();
    let snapshot = read();
    if change_count() == before {
        return snapshot;
    }
    tracing::debug!("clipboard changed while being preserved; reading it again");
    let before = change_count();
    let snapshot = read();
    if change_count() != before {
        tracing::warn!("clipboard kept changing while being preserved; keeping the latest copy");
    }
    snapshot
}

/// How long the dictation stays on the pasteboard after the last ⌘V when the
/// paste was not observed to land.
///
/// Chromium and Electron hosts read the pasteboard asynchronously after the
/// key event and expose no readable surface that shows when they have. The
/// user's clipboard may only come back once such a late read can no longer be
/// pending: the whole primary observation window plus a margin for a target
/// that was busy when the chord arrived.
pub(crate) const SETTLE: Duration = Duration::from_millis(2000);

/// The process's single deferred clipboard restore.
///
/// A delivery returns as soon as its verdict is known — the dictation pipeline
/// stays busy until then and ignores a new dictation — while the restore waits
/// out the settle period on a timer thread. The next delivery joins it before
/// snapshotting, and an explicit copy cancels it under the same lock the
/// restore holds while writing, so a restore can never overwrite that copy.
#[derive(Default)]
pub(crate) struct RestoreSlot {
    state: parking_lot::Mutex<SlotState>,
}

#[derive(Default)]
struct SlotState {
    generation: u64,
    job: Option<(u64, RestoreJob)>,
    timer: Option<RestoreTimer>,
}

type RestoreJob = Box<dyn FnOnce() + Send>;

struct RestoreTimer {
    deadline: Duration,
    handle: std::thread::JoinHandle<()>,
}

impl RestoreSlot {
    /// Waits until the pending restore, if any, has put the user's clipboard
    /// back. A cancelled restore is not waited for.
    pub(crate) fn join<K: Clock>(&self, clock: &K) {
        let (timer, job_pending) = {
            let mut state = self.state.lock();
            (state.timer.take(), state.job.is_some())
        };
        let Some(timer) = timer else { return };
        if !job_pending {
            // Cancelled or already done: the timer can no longer write.
            return;
        }
        // Driving the clock to the deadline (rather than only joining) lets a
        // fake clock release the timer; on the real clock both end together.
        clock.sleep(timer.deadline.saturating_sub(clock.now()));
        if timer.handle.join().is_err() {
            tracing::warn!("clipboard restore task panicked");
        }
    }

    /// Joins the timer thread unconditionally, after the test moved the clock.
    #[cfg(test)]
    fn join_timer_for_test(&self) {
        let timer = self.state.lock().timer.take();
        if let Some(timer) = timer {
            timer.handle.join().expect("restore task");
        }
    }

    /// Schedules the restore of `snapshot` for `deadline`, replacing any
    /// restore still pending.
    fn defer<C: Clipboard, K: Clock>(
        self: &std::sync::Arc<Self>,
        clock: std::sync::Arc<K>,
        clipboard: std::sync::Arc<C>,
        snapshot: ClipboardSnapshot,
        owned_change: isize,
        deadline: Duration,
    ) {
        let mut state = self.state.lock();
        state.generation += 1;
        let generation = state.generation;
        let job: RestoreJob = Box::new(move || {
            // The delivery verdict is already reported; a restore failure is
            // only worth a warning, never a failed dictation.
            if let Err(error) = clipboard.restore(snapshot, owned_change) {
                tracing::warn!(%error, "clipboard restoration failed after delivery");
            }
        });
        state.job = Some((generation, job));
        let slot = std::sync::Arc::clone(self);
        let timer_clock = std::sync::Arc::clone(&clock);
        let spawned = std::thread::Builder::new()
            .name("arya-clipboard-restore".into())
            .spawn(move || {
                timer_clock.wait_until(deadline);
                slot.run_job(generation);
            });
        match spawned {
            Ok(handle) => state.timer = Some(RestoreTimer { deadline, handle }),
            Err(error) => {
                tracing::warn!(%error, "clipboard restore timer could not start; restoring inline");
                drop(state);
                clock.sleep(deadline.saturating_sub(clock.now()));
                self.run_job(generation);
            }
        }
    }

    fn run_job(&self, generation: u64) {
        // The lock is held across the change-count check and the write, so an
        // explicit copy either cancels this job first or lands after it.
        let mut state = self.state.lock();
        if state
            .job
            .as_ref()
            .is_some_and(|(owner, _)| *owner == generation)
        {
            if let Some((_, job)) = state.job.take() {
                job();
            }
        }
    }
}

/// Replaces the clipboard with `text` as an explicit user copy.
///
/// The copy supersedes a pending post-delivery restore and never waits for
/// the settle period.
pub(crate) fn replace_clipboard<C: Clipboard>(
    slot: &RestoreSlot,
    clipboard: &C,
    text: &str,
) -> Result<(), PasteError> {
    let mut state = slot.state.lock();
    if state.job.take().is_some() {
        tracing::debug!("an explicit copy supersedes the pending clipboard restore");
    }
    clipboard.write_text(text).map(|_| ())
}

/// Hands the user's clipboard to the restore slot when the delivery ends, on
/// every exit path — including an error or a panic after the chord.
struct RestoreGuard<'a, C: Clipboard, K: Clock> {
    slot: &'a std::sync::Arc<RestoreSlot>,
    clock: &'a std::sync::Arc<K>,
    clipboard: &'a std::sync::Arc<C>,
    snapshot: Option<ClipboardSnapshot>,
    owned_change: isize,
    last_dispatch: Option<Duration>,
    /// The chord was observed to land, so no late read can be pending.
    landed: bool,
}

impl<C: Clipboard, K: Clock> RestoreGuard<'_, C, K> {
    /// When the user's clipboard may come back.
    fn restore_deadline(&self) -> Duration {
        let now = self.clock.now();
        match self.last_dispatch {
            Some(dispatched) if !self.landed => (dispatched + SETTLE).max(now),
            _ => now,
        }
    }
}

impl<C: Clipboard, K: Clock> Drop for RestoreGuard<'_, C, K> {
    fn drop(&mut self) {
        let Some(snapshot) = self.snapshot.take() else {
            return;
        };
        let deadline = self.restore_deadline();
        self.slot.defer(
            std::sync::Arc::clone(self.clock),
            std::sync::Arc::clone(self.clipboard),
            snapshot,
            self.owned_change,
            deadline,
        );
    }
}

/// How the target's content compares with its content before the chord.
#[derive(Debug, PartialEq, Eq)]
enum Change {
    Unchanged,
    /// The dictation is present: exactly as predicted, or somewhere new.
    Landed(DeliveryVerdict),
    /// The content changed, but the dictation cannot be found in it.
    Unconfirmed,
}

fn classify_change(before: &str, after: &str, expected: Option<&str>, text: &str) -> Change {
    // Content that did not change proves nothing, even if it already held
    // the dictated words.
    if after == before {
        Change::Unchanged
    } else if expected.is_some_and(|expected| verification_matches(before, after, expected)) {
        Change::Landed(DeliveryVerdict::Inserted)
    } else if newly_present(before, after, text) {
        Change::Landed(DeliveryVerdict::AnchorMismatch)
    } else {
        Change::Unconfirmed
    }
}

/// Whether `text` occurs more often in `after` than in `before`, comparing all
/// three after the whitespace normalisation editors commonly apply.
fn newly_present(before: &str, after: &str, text: &str) -> bool {
    let needle: Vec<char> = normalise_whitespace(text).trim().chars().collect();
    if needle.is_empty() {
        return false;
    }
    let count = |haystack: &str| {
        let haystack: Vec<char> = normalise_whitespace(haystack).chars().collect();
        count_occurrences(&haystack, &needle)
    };
    count(after) > count(before)
}

/// Maps every Unicode space separator (NBSP included) to a space and every
/// line ending to `\n`, then collapses each whitespace run to one character:
/// `\n` when the run held a line break, a space otherwise.
fn normalise_whitespace(text: &str) -> String {
    let mut normalised = String::with_capacity(text.len());
    let mut run: Option<char> = None;
    for c in text.chars() {
        let class = match c {
            '\n' | '\r' | '\u{2028}' | '\u{2029}' | '\u{0b}' | '\u{0c}' | '\u{85}' => Some('\n'),
            c if c.is_whitespace() => Some(' '),
            _ => None,
        };
        match class {
            Some(class) => run = Some(if run == Some('\n') { '\n' } else { class }),
            None => {
                if let Some(space) = run.take() {
                    normalised.push(space);
                }
                normalised.push(c);
            }
        }
    }
    if let Some(space) = run {
        normalised.push(space);
    }
    normalised
}

/// Non-overlapping occurrences of `needle` in `haystack`.
fn count_occurrences(haystack: &[char], needle: &[char]) -> usize {
    let mut count = 0;
    let mut at = 0;
    while at + needle.len() <= haystack.len() {
        if haystack[at..at + needle.len()] == *needle {
            count += 1;
            at += needle.len();
        } else {
            at += 1;
        }
    }
    count
}

/// Polls the target until the dictation is found or `deadline` passes.
///
/// A change without the dictation keeps being polled: editors that apply a
/// paste progressively show partial text first.
fn observe<T: DeliveryTarget, K: Clock>(
    target: &T,
    clock: &K,
    before: &str,
    expected: Option<&str>,
    text: &str,
    deadline: Duration,
) -> Change {
    let mut changed = false;
    loop {
        if let Some(after) = target.value() {
            match classify_change(before, &after, expected, text) {
                Change::Landed(verdict) => return Change::Landed(verdict),
                Change::Unconfirmed => changed = true,
                Change::Unchanged => {}
            }
        }
        if clock.now() >= deadline {
            return if changed {
                Change::Unconfirmed
            } else {
                Change::Unchanged
            };
        }
        clock.sleep(POLL_INTERVAL);
    }
}

/// Waits, bounded, for every modifier key to be released; `false` when one is
/// still held at the deadline.
fn wait_for_modifiers_released<T: DeliveryTarget, K: Clock>(target: &T, clock: &K) -> bool {
    let deadline = clock.now() + MODIFIER_RELEASE_WAIT;
    while target.modifiers_held() {
        if clock.now() >= deadline {
            return false;
        }
        clock.sleep(POLL_INTERVAL);
    }
    true
}

/// Delivers `text` into `target` through the pasteboard.
///
/// The paste chord is ⌘V only. The previous clipboard comes back through
/// `slot`: immediately when the paste was observed to land, otherwise once
/// [`SETTLE`] has passed since the chord, so a target that reads the
/// pasteboard late still receives the dictation. Clipboard preservation and
/// restoration problems never fail the delivery.
pub(crate) fn deliver<T: DeliveryTarget, C: Clipboard, K: Clock>(
    target: &T,
    clipboard: &std::sync::Arc<C>,
    clock: &std::sync::Arc<K>,
    slot: &std::sync::Arc<RestoreSlot>,
    strategy: DeliveryStrategy,
    text: &str,
) -> Result<DeliveryReport, PasteError> {
    // A previous delivery may still hold its dictation on the pasteboard;
    // snapshotting now would preserve that instead of the user's clipboard.
    slot.join(clock.as_ref());
    let mut restore = RestoreGuard {
        slot,
        clock,
        clipboard,
        snapshot: Some(clipboard.snapshot()),
        owned_change: clipboard.change_count(),
        last_dispatch: None,
        landed: false,
    };
    match clipboard.write_text(text) {
        Ok(change) => restore.owned_change = change,
        Err(error) => {
            restore.owned_change = clipboard.change_count();
            return Err(error);
        }
    }
    // Staging the clipboard can take long enough for the user to move on.
    target.confirm_focus()?;
    if !wait_for_modifiers_released(target, clock.as_ref()) {
        // Posting ⌘V while ⇧/⌃/⌥ is held delivers a different shortcut. Leave
        // the dictation on the pasteboard, as the one copy the user can paste.
        tracing::warn!("dictation: a modifier key stayed held; leaving the text on the clipboard");
        restore.snapshot = None;
        return Ok(DeliveryReport {
            verdict: DeliveryVerdict::OnClipboard,
            mechanism: None,
        });
    }

    let before = target.value();
    let expected = before.as_deref().and_then(|before| {
        target
            .selected_range()
            .and_then(|(start, len)| expected_edit(before, start, len, text))
    });
    if let Err(error) = target.dispatch(DeliveryMechanism::CommandV) {
        tracing::warn!(%error, "dictation: the paste chord could not be synthesised");
        // Nothing can land late, so the direct write needs no settle period.
        let report = match target.value() {
            Some(current) if strategy.allow_accessibility_value => {
                write_value(target, clock.as_ref(), &current, text)
            }
            _ => DeliveryReport {
                verdict: DeliveryVerdict::Failed,
                mechanism: None,
            },
        };
        return Ok(report);
    }
    let dispatched = clock.now();
    restore.last_dispatch = Some(dispatched);
    let command_v = |verdict| DeliveryReport {
        verdict,
        mechanism: Some(DeliveryMechanism::CommandV),
    };

    let Some(before) = before else {
        // No readable surface: the paste can never be confirmed, and any
        // further mechanism could insert the text twice.
        return Ok(command_v(DeliveryVerdict::Unverified));
    };
    match observe(
        target,
        clock.as_ref(),
        &before,
        expected.as_deref(),
        text,
        dispatched + PRIMARY_WINDOW,
    ) {
        Change::Landed(verdict) => {
            restore.landed = true;
            return Ok(command_v(verdict));
        }
        // The target reacted; another mechanism could only double the text.
        Change::Unconfirmed => return Ok(command_v(DeliveryVerdict::Unverified)),
        Change::Unchanged => {}
    }

    // A late reader may still apply the paste: wait it out, then look again
    // before deciding whether a direct write is safe.
    clock.sleep((dispatched + SETTLE).saturating_sub(clock.now()));
    let Some(current) = target.value() else {
        return Ok(command_v(DeliveryVerdict::Unverified));
    };
    let report = match classify_change(&before, &current, expected.as_deref(), text) {
        Change::Landed(verdict) => command_v(verdict),
        Change::Unconfirmed => command_v(DeliveryVerdict::Unverified),
        // Terminal scrollback need not reflect typed input, so "unchanged"
        // proves nothing there, and a value write is never offered.
        Change::Unchanged if !strategy.allow_accessibility_value => {
            command_v(DeliveryVerdict::Unverified)
        }
        Change::Unchanged => write_value(target, clock.as_ref(), &current, text),
    };
    Ok(report)
}

/// Writes the dictation straight into the accessibility value of a target
/// whose content is `current`, then reads it back.
///
/// The write is only made once the paste chord can no longer land, and from a
/// fresh read of the content, so it can neither double the text nor replace
/// content that changed meanwhile.
fn write_value<T: DeliveryTarget, K: Clock>(
    target: &T,
    clock: &K,
    current: &str,
    text: &str,
) -> DeliveryReport {
    if !target.value_settable() {
        return DeliveryReport {
            verdict: DeliveryVerdict::Blocked,
            mechanism: None,
        };
    }
    let Some(updated) = target
        .selected_range()
        .and_then(|(start, len)| expected_edit(current, start, len, text))
    else {
        return DeliveryReport {
            verdict: DeliveryVerdict::Failed,
            mechanism: None,
        };
    };
    if !target.set_value(&updated) {
        // A timed-out write may still be applied: only the read-back decides.
        tracing::debug!("dictation: the accessibility value write reported an error");
    }
    let deadline = clock.now() + PRIMARY_WINDOW;
    let verdict = loop {
        if let Some(after) = target.value() {
            if after == updated {
                break DeliveryVerdict::Inserted;
            }
            if newly_present(current, &after, text) {
                break DeliveryVerdict::AnchorMismatch;
            }
        }
        if clock.now() >= deadline {
            break DeliveryVerdict::Unverified;
        }
        clock.sleep(POLL_INTERVAL);
    };
    DeliveryReport {
        verdict,
        mechanism: Some(DeliveryMechanism::AccessibilityValue),
    }
}

#[cfg(target_os = "macos")]
pub use macos::{
    accessibility_trusted, frontmost_identity, paste_text, prompt_accessibility, resolve_target,
    set_clipboard, signature_trusted,
};

#[cfg(not(target_os = "macos"))]
pub fn paste_text(_target: &TargetApp, _text: &str) -> Result<DeliveryReport, PasteError> {
    Err(PasteError::Unsupported)
}

#[cfg(not(target_os = "macos"))]
pub fn set_clipboard(_text: &str) -> Result<(), PasteError> {
    Err(PasteError::Unsupported)
}

#[cfg(not(target_os = "macos"))]
pub fn frontmost_identity() -> FrontmostApp {
    FrontmostApp::default()
}

#[cfg(not(target_os = "macos"))]
pub fn resolve_target(front: FrontmostApp) -> TargetApp {
    TargetApp {
        bundle_id: front.bundle_id,
        name: front.name,
        surroundings: None,
    }
}

#[cfg(not(target_os = "macos"))]
pub fn signature_trusted() -> bool {
    true
}

#[cfg(target_os = "macos")]
mod macos {
    use core_foundation::base::{CFGetTypeID, CFRange, CFRelease, CFType, CFTypeRef, TCFType};
    use core_foundation::boolean::CFBoolean;
    use core_foundation::string::{CFString, CFStringRef};
    use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation};
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2_app_kit::{
        NSPasteboard, NSPasteboardItem, NSPasteboardNameGeneral, NSPasteboardTypeString,
        NSPasteboardWriting, NSWorkspace,
    };
    use objc2_foundation::{NSArray, NSData, NSString};
    use std::sync::{Arc, OnceLock};

    use super::{DeliveryMechanism, DeliveryReport, FrontmostApp, PasteError, TargetApp};

    /// kVK_ANSI_V: the US position, used when the layout cannot be queried.
    const KEY_V_US: u16 = 9;

    type AXUIElementRef = *const std::ffi::c_void;
    const AX_SUCCESS: i32 = 0; // kAXErrorSuccess

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> bool;
        fn AXUIElementCreateSystemWide() -> AXUIElementRef;
        fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
        fn AXUIElementCopyAttributeValue(
            element: AXUIElementRef,
            attribute: CFStringRef,
            value: *mut CFTypeRef,
        ) -> i32;
        fn AXUIElementSetAttributeValue(
            element: AXUIElementRef,
            attribute: CFStringRef,
            value: CFTypeRef,
        ) -> i32;
        fn AXUIElementIsAttributeSettable(element: AXUIElementRef, attribute: CFStringRef) -> bool;
        fn AXUIElementSetMessagingTimeout(element: AXUIElementRef, timeout_in_seconds: f32) -> i32;
        fn AXValueGetValue(value: CFTypeRef, kind: u32, output: *mut std::ffi::c_void) -> bool;
        fn AXValueGetType(value: CFTypeRef) -> u32;
        fn AXValueGetTypeID() -> core_foundation::base::CFTypeID;
    }

    /// How long, in seconds, one of Arya's accessibility calls may block before
    /// it fails with `kAXErrorCannotComplete`.
    ///
    /// The macOS default is about six seconds per call. A responsive
    /// application answers in milliseconds, so a busy or hung target would
    /// otherwise stall the key-down path and every delivery poll for seconds.
    /// 0.4 s still leaves a slow but alive application room to answer; a call
    /// that times out reads as "unreadable", never as a content change.
    pub(crate) const AX_MESSAGING_TIMEOUT: f32 = 0.4;

    /// Sets [`AX_MESSAGING_TIMEOUT`] once for the whole process.
    ///
    /// Per `AXUIElement.h`, a timeout set on the system-wide element is the
    /// global timeout for every element this process talks to, including the
    /// focused elements derived later. Idempotent; call it before the first
    /// accessibility query on each path.
    pub(crate) fn init_ax_messaging_timeout() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| unsafe {
            let system = AXUIElementCreateSystemWide();
            if system.is_null() {
                tracing::warn!("accessibility messaging timeout not set: no system-wide element");
                return;
            }
            let result = AXUIElementSetMessagingTimeout(system, AX_MESSAGING_TIMEOUT);
            if result != AX_SUCCESS {
                tracing::warn!(ax_error = result, "accessibility messaging timeout not set");
            }
            CFRelease(system);
        });
    }

    /// Retained accessibility proxy for the element that was focused when
    /// dictation started.
    #[derive(Debug)]
    pub(super) struct NativeTarget {
        element: CFTypeRef,
    }
    // The proxy is immutable; each AX call is an IPC operation. Ownership is
    // shared by Arc, and the single retained reference is released exactly once.
    unsafe impl Send for NativeTarget {}
    unsafe impl Sync for NativeTarget {}
    impl Drop for NativeTarget {
        fn drop(&mut self) {
            unsafe {
                CFRelease(self.element);
            }
        }
    }

    /// Resolves the element that holds the keyboard focus.
    ///
    /// The query is made **against the target application**, not against the
    /// system-wide element. The system-wide `AXFocusedUIElement` attribute
    /// fails with `kAXErrorCannotComplete` on this machine — measured on every
    /// running application — while the per-application query returns the real
    /// focused element (a text field with a live selection range).
    ///
    /// The difference matters: without a focused element there is nothing to
    /// verify the insertion against, no caret surroundings for the cleanup
    /// stage, and no accessibility-value fallback. Every delivery then ends as
    /// "unverified" even when the text did land.
    pub(super) fn focused_element(pid: Option<i32>) -> Option<CFType> {
        unsafe {
            if let Some(pid) = pid {
                let app = AXUIElementCreateApplication(pid);
                if !app.is_null() {
                    if let Some(focused) = attribute(app, "AXFocusedUIElement") {
                        return Some(focused);
                    }
                    // Some applications (Chromium/Electron hosts in particular)
                    // expose the focused element on their *window* rather than
                    // on the application object.
                    if let Some(window) = attribute(app, "AXMainWindow") {
                        if let Some(focused) =
                            attribute(window.as_CFTypeRef(), "AXFocusedUIElement")
                        {
                            return Some(focused);
                        }
                    }
                }
            }
            let system = AXUIElementCreateSystemWide();
            if system.is_null() {
                return None;
            }
            let focused = attribute(system, "AXFocusedUIElement");
            CFRelease(system);
            focused
        }
    }

    unsafe fn attribute(element: CFTypeRef, name: &str) -> Option<CFType> {
        let mut raw = std::ptr::null();
        let attribute = CFString::new(name);
        let result = unsafe {
            AXUIElementCopyAttributeValue(element, attribute.as_concrete_TypeRef(), &mut raw)
        };
        if result != AX_SUCCESS || raw.is_null() {
            return None;
        }
        // Copy gives one owned reference. The wrapper alone releases it.
        Some(unsafe { CFType::wrap_under_create_rule(raw) })
    }

    pub(super) fn value(element: CFTypeRef) -> Option<String> {
        unsafe { attribute(element, "AXValue") }?
            .downcast::<CFString>()
            .map(|s| s.to_string())
    }

    /// The role of an element, for diagnostics.
    #[cfg(test)]
    pub(super) fn role_of(element: CFTypeRef) -> Option<String> {
        unsafe { attribute(element, "AXRole") }?
            .downcast::<CFString>()
            .map(|s| s.to_string())
    }

    fn selected_range(element: CFTypeRef) -> Option<(usize, usize)> {
        let selection = unsafe { attribute(element, "AXSelectedTextRange") }?;
        let mut range = CFRange {
            location: 0,
            length: 0,
        };
        unsafe {
            if CFGetTypeID(selection.as_CFTypeRef()) != AXValueGetTypeID()
                || AXValueGetType(selection.as_CFTypeRef()) != 4
                || !AXValueGetValue(
                    selection.as_CFTypeRef(),
                    4,
                    (&mut range as *mut CFRange).cast(),
                )
            {
                return None;
            }
        }
        Some((
            usize::try_from(range.location).ok()?,
            usize::try_from(range.length).ok()?,
        ))
    }

    fn value_is_settable(element: CFTypeRef) -> bool {
        let attribute = CFString::new("AXValue");
        unsafe { AXUIElementIsAttributeSettable(element, attribute.as_concrete_TypeRef()) }
    }

    fn set_value(element: CFTypeRef, new_value: &str) -> bool {
        let attribute = CFString::new("AXValue");
        let value = CFString::new(new_value);
        let result = unsafe {
            AXUIElementSetAttributeValue(
                element,
                attribute.as_concrete_TypeRef(),
                value.as_CFTypeRef(),
            )
        };
        if result != AX_SUCCESS {
            tracing::debug!(
                ax_error = result,
                "dictation: accessibility value write failed"
            );
        }
        result == AX_SUCCESS
    }

    fn focus_element(element: CFTypeRef) {
        let attribute = CFString::new("AXFocused");
        let value = CFBoolean::true_value();
        unsafe {
            AXUIElementSetAttributeValue(
                element,
                attribute.as_concrete_TypeRef(),
                value.as_CFTypeRef(),
            );
        }
    }

    fn frontmost_app_pid() -> Option<i32> {
        NSWorkspace::sharedWorkspace()
            .frontmostApplication()
            .map(|app| app.processIdentifier())
    }

    pub fn accessibility_trusted() -> bool {
        unsafe { AXIsProcessTrusted() }
    }

    /// Whether macOS considers this build's code signature **valid and trusted**.
    ///
    /// A build signed with an untrusted certificate — a self-signed local
    /// certificate, for instance — cannot hold a privacy grant. macOS matches a
    /// grant against the app's *validated* code requirement, and validation
    /// fails when the signing certificate chains to no trusted anchor. The
    /// symptom is a permanent "Accessibility permission is required" banner
    /// even though System Settings lists the app as granted, so the app checks
    /// its own signature and says so instead of blaming the user.
    ///
    /// An ad-hoc signature is likewise untrusted, which is exactly why the
    /// packaging pipeline refuses to ship one for a build the user will keep.
    pub fn signature_trusted() -> bool {
        #[cfg(target_os = "macos")]
        {
            super::security::current_code_is_trusted()
        }
        #[cfg(not(target_os = "macos"))]
        {
            true
        }
    }

    /// Opens the system Accessibility prompt for this process (no-op if
    /// already trusted).
    pub fn prompt_accessibility() {
        // AXIsProcessTrustedWithOptions with kAXTrustedCheckOptionPrompt
        // requires CoreFoundation dictionary plumbing; opening the settings
        // pane directly is equally effective and simpler.
        if !accessibility_trusted() {
            let _ = std::process::Command::new("open")
                .arg(
                    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
                )
                .spawn();
        }
    }

    /// Who is frontmost, read from NSWorkspace only — no accessibility call,
    /// so it is cheap enough to run before the microphone starts.
    pub fn frontmost_identity() -> FrontmostApp {
        let app = NSWorkspace::sharedWorkspace().frontmostApplication();
        FrontmostApp {
            bundle_id: app
                .as_ref()
                .and_then(|a| a.bundleIdentifier())
                .map(|s| s.to_string()),
            name: app
                .as_ref()
                .and_then(|a| a.localizedName())
                .map(|s| s.to_string()),
            pid: app.as_ref().map(|a| a.processIdentifier()),
        }
    }

    /// Completes a key-down identity into a paste target: the focused element
    /// of that application and the text around its caret. These are
    /// accessibility round trips into the target, bounded by
    /// [`AX_MESSAGING_TIMEOUT`].
    pub fn resolve_target(front: FrontmostApp) -> TargetApp {
        init_ax_messaging_timeout();
        let app_pid = front.pid;
        let (native, surroundings) = match focused_element(app_pid) {
            Some(element) => {
                let raw = element.as_CFTypeRef();
                // Read the caret's surroundings before the element is handed over:
                // they are the context the cleanup stage reasons over.
                let surroundings = value(raw).and_then(|value| {
                    super::surroundings_of(&value, selected_range(raw), super::SURROUNDINGS_RADIUS)
                });
                std::mem::forget(element);
                (
                    Some(std::sync::Arc::new(NativeTarget { element: raw })),
                    surroundings,
                )
            }
            None => (None, None),
        };
        TargetApp {
            bundle_id: front.bundle_id,
            name: front.name,
            surroundings,
            app_pid,
            native,
        }
    }

    /// The user's clipboard, preserved while the dictation is staged. Never
    /// overwrites a newer user copy.
    struct ClipboardRestore {
        pasteboard: Retained<NSPasteboard>,
        items: super::ClipboardSnapshot,
        owned_change: isize,
        restoration_attempted: bool,
    }
    impl ClipboardRestore {
        #[cfg(test)]
        fn snapshot(pasteboard: Retained<NSPasteboard>) -> Self {
            let owned_change = pasteboard.changeCount();
            Self {
                items: snapshot_of(&pasteboard),
                pasteboard,
                owned_change,
                restoration_attempted: false,
            }
        }
    }
    impl ClipboardRestore {
        fn restore(&mut self) -> Result<(), PasteError> {
            self.restore_using(|pasteboard, snapshot| {
                let items =
                    super::build_items(snapshot, NSPasteboardItem::new, |item, kind, bytes| {
                        item.setData_forType(&NSData::with_bytes(bytes), &NSString::from_str(kind))
                    });
                let objects: Vec<&ProtocolObject<dyn NSPasteboardWriting>> = items
                    .iter()
                    .map(|item| ProtocolObject::from_ref(&**item))
                    .collect();
                objects.is_empty() || pasteboard.writeObjects(&NSArray::from_slice(&objects))
            })
        }

        fn restore_using(
            &mut self,
            write: impl FnOnce(&NSPasteboard, &super::ClipboardSnapshot) -> bool,
        ) -> Result<(), PasteError> {
            if self.restoration_attempted {
                return Ok(());
            }
            // A failed explicit attempt must not trigger another destructive clear in Drop.
            self.restoration_attempted = true;
            let pasteboard = &self.pasteboard;
            if !super::may_restore_clipboard(self.owned_change, pasteboard.changeCount()) {
                return Ok(());
            }
            // NSPasteboard has no conditional clear/write API. A concurrent copy can
            // still race this check; never claim atomic ownership of the system board.
            pasteboard.clearContents();
            if !write(pasteboard, &self.items) {
                return Err(PasteError::ClipboardRestore);
            }
            Ok(())
        }
    }
    impl Drop for ClipboardRestore {
        fn drop(&mut self) {
            if let Err(error) = self.restore() {
                tracing::warn!(%error, "clipboard restoration failed during delivery cleanup");
            }
        }
    }

    /// Best-effort copy of every readable item and type on `pasteboard`.
    fn snapshot_of(pasteboard: &NSPasteboard) -> super::ClipboardSnapshot {
        super::best_effort_snapshot(
            || pasteboard.changeCount(),
            || {
                let items: Vec<Retained<NSPasteboardItem>> = pasteboard
                    .pasteboardItems()
                    .map(|items| items.iter().collect())
                    .unwrap_or_default();
                super::preserve_items(items, |item| {
                    item.types()
                        .iter()
                        .map(|kind| {
                            let data = item.dataForType(&kind).map(|data| data.to_vec());
                            (kind.to_string(), data)
                        })
                        .collect()
                })
            },
        )
    }

    /// A pasteboard addressed by name. `NSPasteboard` is not `Send`; the name
    /// lets the deferred restore reach the same board from its own thread.
    pub(super) struct MacClipboard {
        name: String,
    }

    impl MacClipboard {
        fn general() -> Self {
            Self {
                name: unsafe { NSPasteboardNameGeneral }.to_string(),
            }
        }

        /// A named board other than the general one; tests use a unique board
        /// so they never touch the user's clipboard.
        #[cfg(test)]
        pub(super) fn named(name: String) -> Self {
            Self { name }
        }

        fn board(&self) -> Retained<NSPasteboard> {
            NSPasteboard::pasteboardWithName(&NSString::from_str(&self.name))
        }
    }

    /// An empty pasteboard no other test, thread or process can reach, so tests
    /// never touch the user's general clipboard or each other's boards.
    ///
    /// Not `pasteboardWithUniqueName`: its name is only a clock tick, so boards
    /// created in the same tick by parallel tests (or by concurrent test runs)
    /// were one shared board. The process id separates live processes and the
    /// counter separates threads; clearing drops anything left on a board of
    /// the same name by an earlier process that had this pid.
    #[cfg(test)]
    pub(super) fn isolated_board() -> Retained<NSPasteboard> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            "dev.arya.test.pasteboard.{}.{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let board = NSPasteboard::pasteboardWithName(&NSString::from_str(&name));
        board.clearContents();
        board
    }

    impl super::Clipboard for MacClipboard {
        fn change_count(&self) -> isize {
            self.board().changeCount()
        }

        fn snapshot(&self) -> super::ClipboardSnapshot {
            snapshot_of(&self.board())
        }

        fn write_text(&self, text: &str) -> Result<isize, PasteError> {
            let board = self.board();
            board.clearContents();
            let ok = unsafe {
                board.setString_forType(&NSString::from_str(text), NSPasteboardTypeString)
            };
            if !ok {
                return Err(PasteError::Pasteboard("setString failed".into()));
            }
            Ok(board.changeCount())
        }

        fn restore(
            &self,
            snapshot: super::ClipboardSnapshot,
            owned_change: isize,
        ) -> Result<(), PasteError> {
            ClipboardRestore {
                pasteboard: self.board(),
                items: snapshot,
                owned_change,
                restoration_attempted: false,
            }
            .restore()
        }
    }

    /// The process-wide deferred clipboard restore shared by every delivery
    /// and by explicit copies.
    fn restore_slot() -> &'static Arc<super::RestoreSlot> {
        static SLOT: OnceLock<Arc<super::RestoreSlot>> = OnceLock::new();
        SLOT.get_or_init(Default::default)
    }

    /// Hands focus back to the target application after Arya's own overlay
    /// took it. The user never asked to type into Arya, so the overlay must not
    /// win the race against the target.
    fn reclaim_focus(target: &TargetApp) {
        if let Some(stored) = &target.native {
            // Setting the focused attribute on an element belonging to a
            // background application brings that application forward, without
            // the deprecated "ignore other apps" activation request.
            focus_element(stored.element);
        }
        std::thread::sleep(super::FOCUS_RECOVERY_SETTLE);
    }

    /// Confirms the target application still holds keyboard focus.
    ///
    /// The application is identified rather than the accessibility element:
    /// applications routinely re-create their focused element, which used to
    /// abort delivery even though the paste would have landed correctly.
    fn ensure_target_app(target: &TargetApp) -> Result<(), PasteError> {
        if frontmost_app_pid() == Some(own_pid()) {
            // Arya's own overlay took the focus: hand it back rather than
            // pasting into ourselves or giving up.
            reclaim_focus(target);
        }
        if let (Some(captured), Some(current)) = (target.app_pid, frontmost_app_pid()) {
            if captured != current {
                return Err(PasteError::TargetChanged);
            }
        }
        Ok(())
    }

    fn own_pid() -> i32 {
        std::process::id() as i32
    }

    /// The target application's live focused element, as the delivery chain
    /// sees it. A thin translation to AX and CGEvent calls.
    struct MacTarget<'a> {
        app: &'a TargetApp,
        element: Option<CFType>,
    }

    impl MacTarget<'_> {
        fn element(&self) -> Option<CFTypeRef> {
            self.element.as_ref().map(|element| element.as_CFTypeRef())
        }
    }

    impl super::DeliveryTarget for MacTarget<'_> {
        fn confirm_focus(&self) -> Result<(), PasteError> {
            ensure_target_app(self.app)
        }

        fn value(&self) -> Option<String> {
            value(self.element()?)
        }

        fn selected_range(&self) -> Option<(usize, usize)> {
            selected_range(self.element()?)
        }

        fn value_settable(&self) -> bool {
            self.element().is_some_and(value_is_settable)
        }

        fn set_value(&self, new_value: &str) -> bool {
            self.element()
                .is_some_and(|element| set_value(element, new_value))
        }

        fn modifiers_held(&self) -> bool {
            physical_modifiers_held()
        }

        fn dispatch(&self, chord: DeliveryMechanism) -> Result<(), PasteError> {
            match chord {
                DeliveryMechanism::CommandV => synthesize_paste(CGEventFlags::CGEventFlagCommand),
                // The accessibility value is written directly, not synthesised.
                DeliveryMechanism::AccessibilityValue => Err(PasteError::EventSynthesis),
            }
        }
    }

    /// Delivers `text` into the target application.
    ///
    /// The target is re-resolved and handed, with the general pasteboard and
    /// the system clock, to the delivery chain (`super::deliver`), which owns
    /// every timing and verdict decision. The user's clipboard is restored
    /// once the paste can no longer be read late.
    pub fn paste_text(target: &TargetApp, text: &str) -> Result<DeliveryReport, PasteError> {
        if !accessibility_trusted() {
            return Err(PasteError::AccessibilityDenied);
        }
        init_ax_messaging_timeout();
        ensure_target_app(target)?;
        let strategy = super::strategy_for(target.bundle_id.as_deref());
        // The live focused element is authoritative: it is where the text will
        // land, and it is what the target's content is read back from. It is
        // resolved against the target application, so it is the element that
        // application owns.
        let surface = focused_element(target.app_pid.or_else(frontmost_app_pid));
        tracing::debug!(
            bundle_id = target.bundle_id.as_deref().unwrap_or("-"),
            app_pid = target.app_pid.unwrap_or_default(),
            frontmost_pid = frontmost_app_pid().unwrap_or_default(),
            live_surface = surface.is_some(),
            captured_surface = target.native.is_some(),
            "dictation: delivery resolved its target"
        );
        let report = super::deliver(
            &MacTarget {
                app: target,
                element: surface,
            },
            &Arc::new(MacClipboard::general()),
            &Arc::new(super::SystemClock),
            restore_slot(),
            strategy,
            text,
        )?;
        tracing::debug!(
            mechanism = report.mechanism.map_or("-", |mechanism| mechanism.as_str()),
            verdict = report.verdict.as_str(),
            "dictation: delivery chain finished"
        );
        Ok(report)
    }

    /// Puts `text` on the general pasteboard (a plain Copy — no paste, and the
    /// previous contents are intentionally replaced). Needs no permissions.
    ///
    /// Never waits for a pending post-delivery restore: the explicit copy
    /// cancels it.
    pub fn set_clipboard(text: &str) -> Result<(), PasteError> {
        super::replace_clipboard(restore_slot(), &MacClipboard::general(), text)
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        /// The modifier flags currently held on the given event-source state.
        fn CGEventSourceFlagsState(state: i32) -> u64;
    }

    /// `kCGEventSourceStateHIDSystemState`: keys physically down right now.
    const HID_SYSTEM_STATE: i32 = 1;
    /// Shift, Control, Option and Command in `CGEventFlags`.
    const MODIFIER_MASK: u64 = 0x0002_0000 | 0x0004_0000 | 0x0008_0000 | 0x0010_0000;

    /// Whether any modifier key is physically held.
    fn physical_modifiers_held() -> bool {
        // SAFETY: a pure query with no pointers or ownership.
        let flags = unsafe { CGEventSourceFlagsState(HID_SYSTEM_STATE) };
        flags & MODIFIER_MASK != 0
    }

    fn synthesize_paste(flags: CGEventFlags) -> Result<(), PasteError> {
        let key = paste_keycode();
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| PasteError::EventSynthesis)?;
        // Both events are built before either is posted, so a failure can
        // never leave a key held down in the target.
        let key_down = CGEvent::new_keyboard_event(source.clone(), key, true)
            .map_err(|_| PasteError::EventSynthesis)?;
        let key_up = CGEvent::new_keyboard_event(source, key, false)
            .map_err(|_| PasteError::EventSynthesis)?;
        key_down.set_flags(flags);
        key_up.set_flags(flags);
        key_down.post(CGEventTapLocation::HID);
        key_up.post(CGEventTapLocation::HID);
        Ok(())
    }

    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> *const std::ffi::c_void;
        fn TISGetInputSourceProperty(
            source: *const std::ffi::c_void,
            key: *const std::ffi::c_void,
        ) -> *const std::ffi::c_void;
        static kTISPropertyUnicodeKeyLayoutData: *const std::ffi::c_void;
        fn LMGetKbdType() -> u8;
        #[allow(clippy::too_many_arguments)]
        fn UCKeyTranslate(
            layout: *const u8,
            key: u16,
            action: u16,
            modifiers: u32,
            keyboard_type: u32,
            options: u32,
            dead_keys: *mut u32,
            capacity: usize,
            length: *mut usize,
            output: *mut u16,
        ) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFDataGetBytePtr(data: *const std::ffi::c_void) -> *const u8;
    }

    #[link(name = "System", kind = "dylib")]
    unsafe extern "C" {
        static _dispatch_main_q: std::ffi::c_void;
        fn dispatch_async_f(
            queue: *const std::ffi::c_void,
            context: *mut std::ffi::c_void,
            work: extern "C" fn(*mut std::ffi::c_void),
        );
    }

    /// The last key code resolved from the layout; `u16::MAX` until one is.
    static RESOLVED_KEY_V: std::sync::atomic::AtomicU16 =
        std::sync::atomic::AtomicU16::new(u16::MAX);
    /// How long delivery waits for the main thread before using the last answer.
    const LAYOUT_QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(150);

    /// The key code that types "v" under ⌘ on the active layout.
    ///
    /// Text Input Sources may only be queried on the main thread, so the lookup
    /// is run there. A busy main thread never delays a dictation: the last
    /// resolved answer (or the US position) is used instead.
    fn paste_keycode() -> u16 {
        let (sender, receiver) = std::sync::mpsc::channel::<u16>();
        extern "C" fn run(context: *mut std::ffi::c_void) {
            // SAFETY: `context` is the Box leaked below; this is its only use.
            let sender = unsafe { Box::from_raw(context.cast::<std::sync::mpsc::Sender<u16>>()) };
            let _ = sender.send(layout_keycode_for_v());
        }
        let context = Box::into_raw(Box::new(sender)).cast();
        // SAFETY: the main queue outlives the process; `run` takes ownership of `context`.
        unsafe { dispatch_async_f(&raw const _dispatch_main_q, context, run) };
        match receiver.recv_timeout(LAYOUT_QUERY_TIMEOUT) {
            Ok(code) => {
                RESOLVED_KEY_V.store(code, std::sync::atomic::Ordering::Relaxed);
                code
            }
            Err(_) => match RESOLVED_KEY_V.load(std::sync::atomic::Ordering::Relaxed) {
                u16::MAX => KEY_V_US,
                cached => cached,
            },
        }
    }

    /// Resolves the "v" key on the current ASCII-capable layout. Main thread only.
    fn layout_keycode_for_v() -> u16 {
        // SAFETY: Text Input Source calls on the main thread; the layout data is
        // owned by the input source, which is released after the scan.
        unsafe {
            let source = TISCopyCurrentASCIICapableKeyboardLayoutInputSource();
            if source.is_null() {
                return KEY_V_US;
            }
            let data = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData);
            let code = if data.is_null() {
                KEY_V_US
            } else {
                let layout = CFDataGetBytePtr(data);
                let keyboard = u32::from(LMGetKbdType());
                super::keycode_for_char('v', KEY_V_US, |key| {
                    let mut dead = 0u32;
                    let mut length = 0usize;
                    let mut output = [0u16; 4];
                    // modifiers = cmdKey >> 8; options = kUCKeyTranslateNoDeadKeysBit.
                    let status = UCKeyTranslate(
                        layout,
                        key,
                        0,
                        1,
                        keyboard,
                        1,
                        &mut dead,
                        4,
                        &mut length,
                        output.as_mut_ptr(),
                    );
                    (status == 0 && length == 1)
                        .then(|| char::from_u32(u32::from(output[0])))
                        .flatten()
                })
            };
            CFRelease(source);
            code
        }
    }

    #[cfg(test)]
    mod clipboard_tests {
        use super::*;
        use objc2_foundation::NSData;

        fn stage_text(restore: &mut ClipboardRestore, text: &str) {
            let board = &restore.pasteboard;
            board.clearContents();
            assert!(board.setString_forType(
                &NSString::from_str(text),
                &NSString::from_str("public.utf8-plain-text")
            ));
            restore.owned_change = board.changeCount();
        }

        #[test]
        fn isolated_board_restores_multiple_items_and_binary_formats() {
            // Unique named boards never access or mutate the user's general clipboard.
            let board = isolated_board();
            let text_kind = NSString::from_str("public.utf8-plain-text");
            let html_kind = NSString::from_str("public.html");
            let binary_kind = NSString::from_str("dev.arya.test.binary");
            let first = NSPasteboardItem::new();
            assert!(first.setString_forType(&NSString::from_str("first 😀"), &text_kind));
            assert!(first.setString_forType(&NSString::from_str("<b>first 😀</b>"), &html_kind));
            let second = NSPasteboardItem::new();
            assert!(second.setData_forType(&NSData::with_bytes(&[0, 255, 1, 0, 42]), &binary_kind));
            let objects = [
                ProtocolObject::<dyn NSPasteboardWriting>::from_ref(&*first),
                ProtocolObject::<dyn NSPasteboardWriting>::from_ref(&*second),
            ];
            assert!(board.writeObjects(&NSArray::from_slice(&objects)));
            let mut restore = ClipboardRestore::snapshot(board.clone());
            stage_text(&mut restore, "temporary dictation");
            drop(restore);
            let restored = board.pasteboardItems().unwrap();
            assert_eq!(restored.len(), 2);
            assert_eq!(
                restored
                    .objectAtIndex(0)
                    .stringForType(&text_kind)
                    .unwrap()
                    .to_string(),
                "first 😀"
            );
            assert_eq!(
                restored
                    .objectAtIndex(0)
                    .stringForType(&html_kind)
                    .unwrap()
                    .to_string(),
                "<b>first 😀</b>"
            );
            assert_eq!(
                restored
                    .objectAtIndex(1)
                    .dataForType(&binary_kind)
                    .unwrap()
                    .to_vec(),
                vec![0, 255, 1, 0, 42]
            );
            board.clearContents();
        }

        #[test]
        fn isolated_empty_board_is_restored_without_leaving_dictation() {
            let board = isolated_board();
            board.clearContents();
            let mut restore = ClipboardRestore::snapshot(board.clone());
            stage_text(&mut restore, "private dictation");
            drop(restore);
            assert!(board.pasteboardItems().is_none_or(|items| items.is_empty()));
        }

        #[test]
        fn isolated_restore_failure_is_reported_and_drop_does_not_retry() {
            let board = isolated_board();
            let mut restore = ClipboardRestore::snapshot(board.clone());
            stage_text(&mut restore, "temporary dictation");
            let error = restore.restore_using(|_, _| false).unwrap_err();
            assert!(error.to_string().contains("Text may already be inserted"));
            let after_failure = board.changeCount();
            drop(restore);
            assert_eq!(board.changeCount(), after_failure);
        }

        #[test]
        fn ax_messaging_timeout_is_short_and_set_once() {
            assert!((0.25..=0.5).contains(&AX_MESSAGING_TIMEOUT));
            // Idempotent: the second call is a no-op behind the Once.
            init_ax_messaging_timeout();
            init_ax_messaging_timeout();
        }

        #[test]
        fn isolated_board_preserves_a_newer_copy() {
            let board = isolated_board();
            let mut restore = ClipboardRestore::snapshot(board.clone());
            stage_text(&mut restore, "temporary dictation");
            board.clearContents();
            let kind = NSString::from_str("public.utf8-plain-text");
            assert!(board.setString_forType(&NSString::from_str("new user copy"), &kind));
            drop(restore);
            assert_eq!(
                board.stringForType(&kind).unwrap().to_string(),
                "new user copy"
            );
            board.clearContents();
        }

        #[test]
        fn isolated_boards_created_concurrently_are_never_shared() {
            // `pasteboardWithUniqueName` derives its name from a clock tick, so
            // tests creating boards in the same tick silently shared one board.
            const THREADS: usize = 8;
            const PER_THREAD: usize = 200;
            let start = Arc::new(std::sync::Barrier::new(THREADS));
            let workers: Vec<_> = (0..THREADS)
                .map(|_| {
                    let start = Arc::clone(&start);
                    std::thread::spawn(move || {
                        start.wait();
                        (0..PER_THREAD)
                            .map(|_| {
                                let board = isolated_board();
                                let name = board.name().to_string();
                                // Not exposed by objc2-app-kit; frees the board in the
                                // pasteboard server so the test leaves nothing behind.
                                let _: () = unsafe { objc2::msg_send![&*board, releaseGlobally] };
                                name
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            let mut names = std::collections::HashSet::new();
            for worker in workers {
                for name in worker.join().unwrap() {
                    assert!(
                        names.insert(name.clone()),
                        "board {name} was handed out twice"
                    );
                }
            }
            assert_eq!(names.len(), THREADS * PER_THREAD);
        }
    }
}

/// The text surrounding the caret, used as context for cleanup and as the
/// anchor for verifying an insertion.
///
/// The window is measured in UTF-16 units so it lines up with the
/// accessibility selection offsets, and never splits a surrogate pair.
pub fn surroundings_of(
    value: &str,
    selection: Option<(usize, usize)>,
    radius: usize,
) -> Option<String> {
    let units: Vec<u16> = value.encode_utf16().collect();
    let (start, len) = selection?;
    let end = start.checked_add(len)?;
    if end > units.len() {
        return None;
    }
    let mut from = start.saturating_sub(radius);
    let mut to = end.saturating_add(radius).min(units.len());
    // Never cut a surrogate pair in half: widen the window to keep the whole
    // character rather than dropping it.
    if from > 0 && is_high_surrogate(units[from - 1]) {
        from += 1;
    }
    if to > from && to < units.len() && is_high_surrogate(units[to - 1]) {
        to += 1;
    }
    let window = String::from_utf16(&units[from..to]).ok()?;
    let window = window.trim();
    if window.is_empty() {
        None
    } else {
        Some(window.to_string())
    }
}

fn is_high_surrogate(unit: u16) -> bool {
    (0xD800..0xDC00).contains(&unit)
}

/// AX selection offsets are UTF-16 units, not UTF-8 bytes or Unicode scalar indices.
fn expected_edit(before: &str, start: usize, length: usize, text: &str) -> Option<String> {
    let mut units: Vec<u16> = before.encode_utf16().collect();
    let end = start.checked_add(length)?;
    if end > units.len() {
        return None;
    }
    units.splice(start..end, text.encode_utf16());
    String::from_utf16(&units).ok()
}

fn verification_matches(before: &str, after: &str, expected: &str) -> bool {
    before != after && after == expected
}

/// True when `haystack` contains `needle`, compared on UTF-16 units so the
/// result agrees with how accessibility ranges are measured.
///
/// Delivery verification uses [`newly_present`] instead, which tolerates
/// editor whitespace normalisation and ignores text that was already there.
#[cfg_attr(not(test), allow(dead_code))]
fn contains_text(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let units: Vec<u16> = haystack.encode_utf16().collect();
    let pattern: Vec<u16> = needle.encode_utf16().collect();
    pattern.len() <= units.len()
        && units
            .windows(pattern.len())
            .any(|w| w == pattern.as_slice())
}

/// The virtual key code that types `wanted` under the active layout.
///
/// `translate` reports the character a key code produces with ⌘ held, which is
/// what macOS evaluates for shortcuts, so layouts such as "Dvorak – QWERTY ⌘"
/// keep their shortcut positions. Falls back to `fallback` (the US position)
/// when the layout has no such key.
fn keycode_for_char(wanted: char, fallback: u16, translate: impl Fn(u16) -> Option<char>) -> u16 {
    // Letter keys sit in 0..=50; scanning further only finds function keys.
    (0..=50u16)
        .find(|&code| translate(code).is_some_and(|ch| ch.eq_ignore_ascii_case(&wanted)))
        .unwrap_or(fallback)
}

fn may_restore_clipboard(owned_change: isize, current_change: isize) -> bool {
    owned_change == current_change
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_uses_utf16_selection_and_rejects_split_surrogates() {
        assert_eq!(expected_edit("a😀b", 1, 2, "你好"), Some("a你好b".into()));
        assert_eq!(expected_edit("a😀b", 2, 0, "x"), None);
        assert_eq!(expected_edit("abc", 99, 0, "x"), None);
        assert_eq!(expected_edit("abc", 1, usize::MAX, "x"), None);
    }

    #[test]
    fn newer_clipboard_content_is_not_restored_over() {
        assert!(may_restore_clipboard(42, 42));
        assert!(!may_restore_clipboard(42, 43));
    }

    #[test]
    fn verification_handles_multibyte_text() {
        let text = "你好世界你好世界你好";
        assert!(verification_matches("", text, text));
        let text = "abcdefghijklmnopqrstuvw😀";
        assert!(verification_matches("", text, text));
    }

    #[test]
    fn existing_prefix_does_not_confirm_new_delivery() {
        assert!(!verification_matches(
            "already here",
            "already here",
            "already here"
        ));
        assert!(!verification_matches(
            "",
            "abcdefghijklmnopqrstuvwx WRONG",
            "abcdefghijklmnopqrstuvwx RIGHT"
        ));
    }

    #[test]
    fn email_detection_matches_known_clients_only() {
        assert!(is_email_app(Some("com.apple.mail")));
        assert!(is_email_app(Some("com.microsoft.Outlook")));
        assert!(!is_email_app(Some("com.apple.Safari")));
        assert!(!is_email_app(None));
    }

    #[test]
    fn text_presence_is_measured_in_utf16_units() {
        assert!(contains_text("hello world", "world"));
        assert!(contains_text("a😀b", "😀"));
        assert!(!contains_text("a😀b", "😀c"));
        assert!(contains_text("anything", ""));
        assert!(!contains_text("short", "a much longer needle"));
    }

    #[test]
    fn terminal_targets_do_not_offer_a_direct_value_assignment() {
        let terminal = strategy_for(Some("com.apple.Terminal"));
        assert!(!terminal.allow_accessibility_value);
        let editor = strategy_for(Some("com.apple.TextEdit"));
        assert!(editor.allow_accessibility_value);
        let unknown = strategy_for(None);
        assert!(unknown.allow_accessibility_value);
    }

    #[test]
    fn every_strategy_tries_the_normal_paste_chord_first() {
        for bundle in [
            Some("com.apple.Terminal"),
            Some("com.microsoft.VSCode"),
            None,
        ] {
            let strategy = strategy_for(bundle);
            assert_eq!(strategy.chords.first(), Some(&DeliveryMechanism::CommandV));
        }
    }

    #[test]
    fn the_paste_key_follows_the_active_layout() {
        // US QWERTY: V is virtual key 9.
        assert_eq!(keycode_for_char('v', 9, |c| (c == 9).then_some('v')), 9);
        // Dvorak: the key at the US "." position (47) types V.
        assert_eq!(keycode_for_char('v', 9, |c| (c == 47).then_some('v')), 47);
        // Uppercase output from the layout still counts.
        assert_eq!(keycode_for_char('v', 9, |c| (c == 38).then_some('V')), 38);
    }

    #[test]
    fn a_layout_without_a_v_key_falls_back_to_the_us_position() {
        assert_eq!(keycode_for_char('v', 9, |_| Some('я')), 9);
        assert_eq!(keycode_for_char('v', 9, |_| None), 9);
    }

    #[test]
    fn the_first_matching_key_wins() {
        assert_eq!(
            keycode_for_char('v', 9, |c| (c == 11 || c == 30).then_some('v')),
            11
        );
    }

    #[test]
    fn signature_trust_check_answers_consistently() {
        // Whether the test binary is trusted depends on how it was signed, but
        // the check must not crash and must answer the same way twice.
        let first = super::signature_trusted();
        assert_eq!(first, super::signature_trusted());
    }

    #[test]
    fn a_binary_without_a_certificate_is_never_reported_as_trusted() {
        #[cfg(target_os = "macos")]
        {
            // `cargo test` links ad-hoc signed binaries on macOS. They carry no
            // certificate, so there is no chain that could reach a trusted
            // anchor and the check must say "not trusted" rather than waving
            // through a build macOS will refuse to grant.
            use super::security::{trust_outcome, TrustOutcome};
            if trust_outcome() == TrustOutcome::Unsigned {
                assert!(!super::signature_trusted());
            }
        }
    }

    /// Live probe: drives the real delivery chain against a scratch document
    /// and reports what the chain observed.
    ///
    /// Ignored by default because it moves the user's focus and types into a
    /// real application. Run it with
    /// `cargo test --lib paste::tests::live_delivery_probe -- --ignored --nocapture`
    /// to see whether the chord lands, whether the target is observable, and
    /// which mechanism wins.
    #[test]
    #[ignore = "drives the real desktop; needs Accessibility and a text target"]
    fn live_delivery_probe() {
        #[cfg(target_os = "macos")]
        {
            use core_foundation::base::TCFType;
            let target_app =
                std::env::var("ARYA_PROBE_TARGET").unwrap_or_else(|_| "TextEdit".into());
            let prep = std::env::var("ARYA_PROBE_PREP").unwrap_or_else(|_| {
                format!("tell application \"{target_app}\" to make new document\ndelay 0.4")
            });
            let script = format!(
                "tell application \"{target_app}\" to activate\n{prep}\n\
                 tell application \"{target_app}\" to activate"
            );
            let _ = std::process::Command::new("osascript")
                .args(["-e", &script])
                .output();
            std::thread::sleep(std::time::Duration::from_millis(1800));

            let target = super::macos::resolve_target(super::macos::frontmost_identity());
            eprintln!(
                "probe: bundle_id={:?} name={:?}",
                target.bundle_id, target.name
            );
            eprintln!(
                "probe: focused_element(target pid) = {:?}",
                super::macos::focused_element(target.app_pid).is_some()
            );
            if let Some(surface) = super::macos::focused_element(target.app_pid) {
                let raw = surface.as_CFTypeRef();
                eprintln!(
                    "probe: element role={:?} value={:?}",
                    super::macos::role_of(raw),
                    super::macos::value(raw)
                );
            }
            let marker = format!("ARYA-LIVE-PROBE-{}", std::process::id());
            let report = super::macos::paste_text(&target, &marker);
            eprintln!("probe: marker={marker}");
            eprintln!("probe: report={report:?}");
        }
    }

    #[test]
    fn verdicts_map_to_the_expected_status_buckets() {
        assert_eq!(DeliveryVerdict::Inserted.status(), "confirmed");
        assert_eq!(DeliveryVerdict::AnchorMismatch.status(), "unconfirmed");
        assert_eq!(DeliveryVerdict::Unverified.status(), "unconfirmed");
        assert_eq!(DeliveryVerdict::TranscriptRegionRemoved.status(), "failed");
        assert_eq!(DeliveryVerdict::Blocked.status(), "failed");
        assert_eq!(DeliveryVerdict::Failed.status(), "failed");
    }

    #[test]
    fn only_verdicts_that_observed_the_text_claim_it_landed() {
        assert!(DeliveryVerdict::Inserted.landed());
        assert!(DeliveryVerdict::AnchorMismatch.landed());
        assert!(!DeliveryVerdict::Unverified.landed());
        assert!(!DeliveryVerdict::TranscriptRegionRemoved.landed());
        assert!(!DeliveryVerdict::Blocked.landed());
        assert!(!DeliveryVerdict::Failed.landed());
    }

    #[test]
    fn verdict_identifiers_are_stable() {
        assert_eq!(DeliveryVerdict::Inserted.as_str(), "inserted");
        assert_eq!(DeliveryVerdict::AnchorMismatch.as_str(), "anchor_mismatch");
        assert_eq!(
            DeliveryVerdict::TranscriptRegionRemoved.as_str(),
            "transcript_region_removed"
        );
        assert_eq!(DeliveryVerdict::Unverified.as_str(), "unverified");
        assert_eq!(DeliveryVerdict::Blocked.as_str(), "blocked");
        assert_eq!(DeliveryVerdict::Failed.as_str(), "failed");
    }

    #[test]
    fn surroundings_take_a_window_around_the_caret() {
        let value = "The quick brown fox jumps over the lazy dog";
        let surroundings = surroundings_of(value, Some((15, 0)), 6).unwrap();
        assert!(surroundings.contains("brown"), "{surroundings}");
        assert!(surroundings.contains("fox"), "{surroundings}");
        assert!(!surroundings.contains("quick"), "{surroundings}");
    }

    #[test]
    fn surroundings_need_a_selection_and_a_valid_range() {
        assert!(surroundings_of("text", None, 10).is_none());
        assert!(surroundings_of("text", Some((99, 0)), 10).is_none());
        assert!(surroundings_of("text", Some((2, 99)), 10).is_none());
    }

    #[test]
    fn surroundings_never_split_a_surrogate_pair() {
        // "😀" is two UTF-16 units; a window boundary must not land between them.
        let value = "a😀b";
        let surroundings = surroundings_of(value, Some((3, 0)), 1).unwrap();
        assert_eq!(surroundings, "b");
        let surroundings = surroundings_of(value, Some((1, 0)), 1).unwrap();
        assert_eq!(surroundings, "a😀");
    }

    #[test]
    fn empty_surroundings_are_reported_as_absent() {
        assert!(surroundings_of("", Some((0, 0)), 10).is_none());
        assert!(surroundings_of("   ", Some((0, 0)), 10).is_none());
    }
}

/// Reproduction tests for the delivery chain, driven through the production
/// chain with a fake clock, a fake pasteboard and scripted fake targets.
#[cfg(test)]
mod chain_tests {
    use super::*;
    use parking_lot::{Condvar, Mutex};
    use std::sync::Arc;

    const TEXT_TYPE: &str = "public.utf8-plain-text";
    const DICTATION: &str = "hello world";
    const ORIGINAL: &str = "the user's clipboard";

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    /// Virtual time: the delivery thread drives it by sleeping, the restore
    /// task only waits for it, and the test moves it explicitly.
    #[derive(Default)]
    struct FakeClock {
        now: Mutex<Duration>,
        moved: Condvar,
    }

    impl FakeClock {
        fn advance_to(&self, at: Duration) {
            let mut now = self.now.lock();
            if at > *now {
                *now = at;
            }
            self.moved.notify_all();
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> Duration {
            *self.now.lock()
        }
        fn sleep(&self, duration: Duration) {
            let mut now = self.now.lock();
            *now += duration;
            self.moved.notify_all();
        }
        fn wait_until(&self, deadline: Duration) {
            let mut now = self.now.lock();
            while *now < deadline {
                self.moved.wait(&mut now);
            }
        }
    }

    type FakeItem = Vec<(String, Option<Vec<u8>>)>;

    struct Board {
        change: isize,
        items: Vec<FakeItem>,
        /// Snapshot reads during which another app writes to the board.
        moves_during_read: usize,
        restore_fails: bool,
        /// Virtual times at which a restore wrote the board.
        restored_at: Vec<Duration>,
    }

    struct FakeClipboard {
        clock: Arc<FakeClock>,
        board: Mutex<Board>,
    }

    fn text_item(text: &str) -> FakeItem {
        vec![(TEXT_TYPE.to_string(), Some(text.as_bytes().to_vec()))]
    }

    impl FakeClipboard {
        fn holding(clock: &Arc<FakeClock>, items: Vec<FakeItem>) -> Arc<Self> {
            Arc::new(Self {
                clock: Arc::clone(clock),
                board: Mutex::new(Board {
                    change: 1,
                    items,
                    moves_during_read: 0,
                    restore_fails: false,
                    restored_at: Vec::new(),
                }),
            })
        }

        fn text(&self) -> Option<String> {
            let board = self.board.lock();
            board.items.first().and_then(|item| {
                item.iter()
                    .find(|(kind, _)| kind == TEXT_TYPE)
                    .and_then(|(_, data)| data.clone())
                    .map(|bytes| String::from_utf8(bytes).unwrap())
            })
        }

        /// Another application copies something.
        fn user_copy(&self, text: &str) {
            let mut board = self.board.lock();
            board.change += 1;
            board.items = vec![text_item(text)];
        }

        fn restored_at(&self) -> Vec<Duration> {
            self.board.lock().restored_at.clone()
        }
    }

    impl Clipboard for FakeClipboard {
        fn change_count(&self) -> isize {
            self.board.lock().change
        }

        fn snapshot(&self) -> ClipboardSnapshot {
            best_effort_snapshot(
                || self.board.lock().change,
                || {
                    let mut board = self.board.lock();
                    if board.moves_during_read > 0 {
                        board.moves_during_read -= 1;
                        board.change += 1;
                    }
                    preserve_items(board.items.clone(), |item| item.clone())
                },
            )
        }

        fn write_text(&self, text: &str) -> Result<isize, PasteError> {
            let mut board = self.board.lock();
            board.change += 1;
            board.items = vec![text_item(text)];
            Ok(board.change)
        }

        fn restore(
            &self,
            snapshot: ClipboardSnapshot,
            owned_change: isize,
        ) -> Result<(), PasteError> {
            let mut board = self.board.lock();
            if !may_restore_clipboard(owned_change, board.change) {
                return Ok(());
            }
            board.change += 1;
            if board.restore_fails {
                board.items.clear();
                return Err(PasteError::ClipboardRestore);
            }
            board.items = snapshot
                .into_iter()
                .map(|item| item.into_iter().map(|(k, v)| (k, Some(v))).collect())
                .collect();
            board.restored_at.push(self.clock.now());
            Ok(())
        }
    }

    /// What a scripted target does at a moment after the paste chord arrived.
    #[derive(Clone, Copy)]
    enum Step {
        /// Reads the pasteboard and inserts it, transformed, at the selection
        /// the target had when the chord arrived.
        Paste(fn(&str) -> String),
        /// Something else replaces the whole content.
        Replace(&'static str),
        /// The element stops answering accessibility reads.
        Unreadable,
    }

    /// How the target answers a direct accessibility value assignment.
    #[derive(Clone, Copy)]
    enum Write {
        Applies,
        TimesOutThenApplies(Duration),
        TimesOut,
    }

    struct TargetState {
        value: Option<String>,
        at_dispatch: Option<String>,
        due: Vec<(Duration, Step)>,
        pending_write: Option<(Duration, String)>,
        unreadable: bool,
        dispatches: Vec<(Duration, DeliveryMechanism)>,
        writes: usize,
    }

    struct FakeTarget {
        clock: Arc<FakeClock>,
        clipboard: Arc<FakeClipboard>,
        after_paste: Vec<(Duration, Step)>,
        write: Write,
        settable: bool,
        panic_after_dispatch: bool,
        /// A modifier key is physically held until the clock reaches this time.
        modifiers_held_until: Option<Duration>,
        state: Mutex<TargetState>,
    }

    fn verbatim(text: &str) -> String {
        text.to_string()
    }

    fn first_word(text: &str) -> String {
        text.split(' ').next().unwrap_or_default().to_string()
    }

    /// An editor that turns spaces into NBSP and appends a newline.
    fn normalising(text: &str) -> String {
        format!("{}\n", text.replace(' ', "\u{a0}"))
    }

    impl FakeTarget {
        fn new(h: &Harness, value: Option<&str>) -> Self {
            Self {
                clock: Arc::clone(&h.clock),
                clipboard: Arc::clone(&h.clipboard),
                after_paste: Vec::new(),
                write: Write::Applies,
                settable: true,
                panic_after_dispatch: false,
                modifiers_held_until: None,
                state: Mutex::new(TargetState {
                    value: value.map(str::to_string),
                    at_dispatch: None,
                    due: Vec::new(),
                    pending_write: None,
                    unreadable: false,
                    dispatches: Vec::new(),
                    writes: 0,
                }),
            }
        }

        fn after(mut self, delay: Duration, step: Step) -> Self {
            self.after_paste.push((delay, step));
            self
        }

        fn settable(mut self, settable: bool) -> Self {
            self.settable = settable;
            self
        }

        fn write(mut self, write: Write) -> Self {
            self.write = write;
            self
        }

        fn dispatches(&self) -> Vec<DeliveryMechanism> {
            self.state
                .lock()
                .dispatches
                .iter()
                .map(|(_, m)| *m)
                .collect()
        }

        fn dispatched_at(&self) -> Duration {
            self.state.lock().dispatches.last().expect("dispatched").0
        }

        fn writes(&self) -> usize {
            self.state.lock().writes
        }

        fn current(&self) -> Option<String> {
            let mut state = self.state.lock();
            self.apply_due(&mut state);
            state.value.clone()
        }

        fn end_of(value: &str) -> usize {
            value.encode_utf16().count()
        }

        fn apply_due(&self, state: &mut TargetState) {
            let now = self.clock.now();
            if let Some((at, value)) = state.pending_write.clone() {
                if at <= now {
                    state.value = Some(value);
                    state.pending_write = None;
                }
            }
            state.due.sort_by_key(|(at, _)| *at);
            while state.due.first().is_some_and(|(at, _)| *at <= now) {
                let (_, step) = state.due.remove(0);
                match step {
                    Step::Paste(transform) => {
                        let base = state.at_dispatch.clone().unwrap_or_default();
                        let pasted = transform(&self.clipboard.text().unwrap_or_default());
                        let end = Self::end_of(&base);
                        state.value = expected_edit(&base, end, 0, &pasted);
                    }
                    Step::Replace(value) => state.value = Some(value.to_string()),
                    Step::Unreadable => state.unreadable = true,
                }
            }
        }
    }

    impl DeliveryTarget for FakeTarget {
        fn confirm_focus(&self) -> Result<(), PasteError> {
            Ok(())
        }

        fn value(&self) -> Option<String> {
            let mut state = self.state.lock();
            if self.panic_after_dispatch && !state.dispatches.is_empty() {
                drop(state);
                panic!("injected failure after the paste chord");
            }
            self.apply_due(&mut state);
            if state.unreadable {
                None
            } else {
                state.value.clone()
            }
        }

        fn selected_range(&self) -> Option<(usize, usize)> {
            let state = self.state.lock();
            state
                .value
                .as_deref()
                .filter(|_| !state.unreadable)
                .map(|value| (Self::end_of(value), 0))
        }

        fn value_settable(&self) -> bool {
            self.settable
        }

        fn set_value(&self, value: &str) -> bool {
            let mut state = self.state.lock();
            state.writes += 1;
            match self.write {
                Write::Applies => {
                    state.value = Some(value.to_string());
                    true
                }
                Write::TimesOutThenApplies(delay) => {
                    state.pending_write = Some((self.clock.now() + delay, value.to_string()));
                    false
                }
                Write::TimesOut => false,
            }
        }

        fn modifiers_held(&self) -> bool {
            self.modifiers_held_until
                .is_some_and(|until| self.clock.now() < until)
        }

        fn dispatch(&self, chord: DeliveryMechanism) -> Result<(), PasteError> {
            let now = self.clock.now();
            let mut state = self.state.lock();
            state.dispatches.push((now, chord));
            state.at_dispatch = state.value.clone();
            for (delay, step) in &self.after_paste {
                state.due.push((now + *delay, *step));
            }
            Ok(())
        }
    }

    struct Harness {
        clock: Arc<FakeClock>,
        clipboard: Arc<FakeClipboard>,
        slot: Arc<RestoreSlot>,
    }

    impl Harness {
        fn new() -> Self {
            Self::holding(vec![text_item(ORIGINAL)])
        }

        fn holding(items: Vec<FakeItem>) -> Self {
            let clock = Arc::new(FakeClock::default());
            // Start away from zero so "restored at 0" cannot hide a bug.
            clock.advance_to(ms(10_000));
            let clipboard = FakeClipboard::holding(&clock, items);
            Self {
                clock,
                clipboard,
                slot: Arc::new(RestoreSlot::default()),
            }
        }

        fn deliver(
            &self,
            target: &FakeTarget,
            bundle_id: Option<&str>,
        ) -> Result<DeliveryReport, PasteError> {
            deliver(
                target,
                &self.clipboard,
                &self.clock,
                &self.slot,
                strategy_for(bundle_id),
                DICTATION,
            )
        }

        /// Lets the settle period elapse and waits for the deferred restore.
        fn settle_after(&self, dispatched_at: Duration) {
            self.clock.advance_to(dispatched_at + SETTLE);
            self.slot.join_timer_for_test();
        }
    }

    fn report(
        verdict: DeliveryVerdict,
        mechanism: Option<DeliveryMechanism>,
    ) -> (DeliveryVerdict, Option<DeliveryMechanism>) {
        (verdict, mechanism)
    }

    fn of(
        result: Result<DeliveryReport, PasteError>,
    ) -> (DeliveryVerdict, Option<DeliveryMechanism>) {
        let report = result.expect("delivery report");
        (report.verdict, report.mechanism)
    }

    const CMD_V: Option<DeliveryMechanism> = Some(DeliveryMechanism::CommandV);
    const AX_VALUE: Option<DeliveryMechanism> = Some(DeliveryMechanism::AccessibilityValue);

    // --- VAL-DELIV-001 -----------------------------------------------------

    #[test]
    fn unobservable_target_reads_the_dictation_until_the_settle_elapses() {
        assert!(SETTLE >= PRIMARY_WINDOW + ms(400), "settle {SETTLE:?}");
        let h = Harness::new();
        let target = FakeTarget::new(&h, None);
        let outcome = of(h.deliver(&target, Some("com.anthropic.claudefordesktop")));
        assert_eq!(outcome, report(DeliveryVerdict::Unverified, CMD_V));
        let dispatched = target.dispatched_at();
        // paste_text returned as soon as the verdict was known.
        assert!(h.clock.now() < dispatched + SETTLE);
        for late_read in [50, 400, 900, 1500, SETTLE.as_millis() as u64 - 1] {
            h.clock.advance_to(dispatched + ms(late_read));
            assert_eq!(
                h.clipboard.text().as_deref(),
                Some(DICTATION),
                "target reading the pasteboard {late_read} ms after ⌘V"
            );
        }
        h.settle_after(dispatched);
        assert_eq!(h.clipboard.text().as_deref(), Some(ORIGINAL));
        assert!(h.clipboard.restored_at()[0] >= dispatched + SETTLE);
    }

    // --- Held modifier keys --------------------------------------------------

    #[test]
    fn a_modifier_released_within_the_wait_still_pastes() {
        let h = Harness::new();
        let mut target = FakeTarget::new(&h, Some("Hi ")).after(ms(100), Step::Paste(verbatim));
        target.modifiers_held_until = Some(h.clock.now() + ms(400));
        let outcome = of(h.deliver(&target, None));
        assert_eq!(outcome, report(DeliveryVerdict::Inserted, CMD_V));
        assert!(
            target.dispatched_at() >= ms(10_400),
            "the chord must not be posted while a modifier is held"
        );
    }

    #[test]
    fn a_modifier_held_past_the_wait_leaves_the_dictation_on_the_clipboard() {
        let h = Harness::new();
        let mut target = FakeTarget::new(&h, Some("Hi "));
        target.modifiers_held_until = Some(h.clock.now() + ms(60_000));
        let outcome = of(h.deliver(&target, None));
        assert_eq!(outcome, report(DeliveryVerdict::OnClipboard, None));
        assert!(
            target.state.lock().dispatches.is_empty(),
            "no chord may be posted while a modifier is held"
        );
        h.slot.join_timer_for_test();
        assert_eq!(
            h.clipboard.text().as_deref(),
            Some(DICTATION),
            "the dictation is the one copy the user can paste"
        );
        assert_eq!(target.writes(), 0, "no direct write either");
    }

    #[test]
    fn the_modifier_wait_is_bounded() {
        let h = Harness::new();
        let start = h.clock.now();
        let mut target = FakeTarget::new(&h, Some("Hi "));
        target.modifiers_held_until = Some(start + ms(60_000));
        let _ = h.deliver(&target, None);
        let waited = h.clock.now() - start;
        assert!(waited >= MODIFIER_RELEASE_WAIT && waited < MODIFIER_RELEASE_WAIT + ms(200));
    }

    #[test]
    fn on_clipboard_is_unconfirmed_not_a_failure() {
        assert_eq!(DeliveryVerdict::OnClipboard.status(), "unconfirmed");
        assert_eq!(DeliveryVerdict::OnClipboard.as_str(), "on_clipboard");
        assert!(!DeliveryVerdict::OnClipboard.landed());
    }

    // --- VAL-DELIV-002 -----------------------------------------------------

    #[test]
    fn an_observed_insert_may_restore_immediately() {
        let h = Harness::new();
        let target = FakeTarget::new(&h, Some("Hi ")).after(ms(100), Step::Paste(verbatim));
        let outcome = of(h.deliver(&target, None));
        assert_eq!(outcome, report(DeliveryVerdict::Inserted, CMD_V));
        h.slot.join_timer_for_test();
        assert_eq!(h.clipboard.text().as_deref(), Some(ORIGINAL));
        assert!(h.clipboard.restored_at()[0] < target.dispatched_at() + SETTLE);
    }

    #[test]
    fn a_value_fallback_restores_only_after_the_settle() {
        let h = Harness::new();
        let target = FakeTarget::new(&h, Some("Hi "));
        let outcome = of(h.deliver(&target, None));
        assert_eq!(outcome, report(DeliveryVerdict::Inserted, AX_VALUE));
        assert_eq!(target.current().as_deref(), Some("Hi hello world"));
        h.settle_after(target.dispatched_at());
        assert_eq!(h.clipboard.text().as_deref(), Some(ORIGINAL));
        assert!(h.clipboard.restored_at()[0] >= target.dispatched_at() + SETTLE);
    }

    #[test]
    fn giving_up_restores_only_after_the_settle() {
        let h = Harness::new();
        let target = FakeTarget::new(&h, Some("$ "));
        let outcome = of(h.deliver(&target, Some("com.apple.Terminal")));
        assert_eq!(outcome, report(DeliveryVerdict::Unverified, CMD_V));
        h.settle_after(target.dispatched_at());
        assert_eq!(h.clipboard.text().as_deref(), Some(ORIGINAL));
        assert!(h.clipboard.restored_at()[0] >= target.dispatched_at() + SETTLE);
    }

    #[test]
    fn a_changed_but_unconfirmed_target_keeps_the_dictation_until_the_settle() {
        let h = Harness::new();
        let target =
            FakeTarget::new(&h, Some("Hi ")).after(ms(200), Step::Replace("Hi (sending…)"));
        let outcome = of(h.deliver(&target, None));
        assert_eq!(outcome, report(DeliveryVerdict::Unverified, CMD_V));
        let dispatched = target.dispatched_at();
        h.clock.advance_to(dispatched + SETTLE - ms(1));
        assert_eq!(h.clipboard.text().as_deref(), Some(DICTATION));
        h.settle_after(dispatched);
        assert_eq!(h.clipboard.text().as_deref(), Some(ORIGINAL));
    }

    #[test]
    fn a_failure_after_the_chord_still_waits_for_the_settle() {
        let h = Harness::new();
        let mut target = FakeTarget::new(&h, Some("Hi "));
        target.panic_after_dispatch = true;
        let unwound =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| h.deliver(&target, None)));
        assert!(unwound.is_err());
        let dispatched = target.dispatched_at();
        h.clock.advance_to(dispatched + SETTLE - ms(1));
        assert_eq!(h.clipboard.text().as_deref(), Some(DICTATION));
        h.settle_after(dispatched);
        assert_eq!(h.clipboard.text().as_deref(), Some(ORIGINAL));
        assert!(h.clipboard.restored_at()[0] >= dispatched + SETTLE);
    }

    #[test]
    fn back_to_back_deliveries_preserve_the_users_clipboard() {
        let h = Harness::new();
        let first = FakeTarget::new(&h, None);
        of(h.deliver(&first, None));
        let first_dispatch = first.dispatched_at();
        h.clock.advance_to(first_dispatch + SETTLE / 2);
        let second = FakeTarget::new(&h, None);
        of(h.deliver(&second, None));
        // The second delivery waited for the first restore before snapshotting.
        assert!(second.dispatched_at() >= first_dispatch + SETTLE);
        assert_eq!(h.clipboard.restored_at().len(), 1);
        h.settle_after(second.dispatched_at());
        assert_eq!(h.clipboard.text().as_deref(), Some(ORIGINAL));
    }

    #[test]
    fn an_explicit_copy_supersedes_the_pending_restore_without_waiting() {
        let h = Harness::new();
        let target = FakeTarget::new(&h, None);
        of(h.deliver(&target, None));
        let dispatched = target.dispatched_at();
        h.clock.advance_to(dispatched + SETTLE / 2);
        replace_clipboard(&h.slot, h.clipboard.as_ref(), "copied from history").unwrap();
        assert_eq!(h.clock.now(), dispatched + SETTLE / 2, "the copy waited");
        h.settle_after(dispatched);
        assert_eq!(h.clipboard.text().as_deref(), Some("copied from history"));
        assert!(h.clipboard.restored_at().is_empty());
    }

    // --- VAL-DELIV-003 -----------------------------------------------------

    #[test]
    fn a_copy_made_during_the_settle_survives() {
        let h = Harness::new();
        let target = FakeTarget::new(&h, None);
        of(h.deliver(&target, None));
        let dispatched = target.dispatched_at();
        h.clock.advance_to(dispatched + ms(1000));
        h.clipboard.user_copy("newer user copy");
        h.settle_after(dispatched);
        assert_eq!(h.clipboard.text().as_deref(), Some("newer user copy"));
        assert!(h.clipboard.restored_at().is_empty());
    }

    // --- VAL-DELIV-004 -----------------------------------------------------

    #[test]
    fn preservation_skips_unreadable_types() {
        let items = vec![vec![
            (TEXT_TYPE.to_string(), Some(b"kept".to_vec())),
            ("com.example.lazy".to_string(), None),
            ("public.html".to_string(), Some(b"<b>kept</b>".to_vec())),
        ]];
        let snapshot = preserve_items(items, |item| item.clone());
        assert_eq!(
            snapshot,
            vec![vec![
                (TEXT_TYPE.to_string(), b"kept".to_vec()),
                ("public.html".to_string(), b"<b>kept</b>".to_vec()),
            ]]
        );
    }

    #[test]
    fn preservation_drops_items_without_a_readable_type() {
        let items = vec![
            vec![("com.example.lazy".to_string(), None)],
            text_item("second"),
            vec![],
        ];
        let snapshot = preserve_items(items, |item| item.clone());
        assert_eq!(
            snapshot,
            vec![vec![(TEXT_TYPE.to_string(), b"second".to_vec())]]
        );
    }

    #[test]
    fn restore_skips_types_that_cannot_be_written() {
        let snapshot = vec![
            vec![
                (TEXT_TYPE.to_string(), b"kept".to_vec()),
                ("com.example.refused".to_string(), b"x".to_vec()),
            ],
            vec![("com.example.refused".to_string(), b"y".to_vec())],
        ];
        let items = build_items(
            &snapshot,
            || std::cell::RefCell::new(Vec::<String>::new()),
            |item, kind, _| {
                let accepted = kind != "com.example.refused";
                if accepted {
                    item.borrow_mut().push(kind.to_string());
                }
                accepted
            },
        );
        let written: Vec<Vec<String>> = items.into_iter().map(|item| item.into_inner()).collect();
        assert_eq!(written, vec![vec![TEXT_TYPE.to_string()]]);
    }

    #[test]
    fn a_snapshot_is_retried_once_when_the_board_changes() {
        let counts = std::cell::RefCell::new(vec![1, 2, 2, 2].into_iter());
        let reads = std::cell::Cell::new(0);
        let snapshot = best_effort_snapshot(
            || counts.borrow_mut().next().unwrap(),
            || {
                reads.set(reads.get() + 1);
                vec![text_item_bytes(&format!("read {}", reads.get()))]
            },
        );
        assert_eq!(reads.get(), 2);
        assert_eq!(snapshot, vec![text_item_bytes("read 2")]);
    }

    #[test]
    fn a_board_that_keeps_changing_keeps_the_latest_snapshot() {
        let counts = std::cell::RefCell::new(1..);
        let reads = std::cell::Cell::new(0);
        let snapshot = best_effort_snapshot(
            || counts.borrow_mut().next().unwrap(),
            || {
                reads.set(reads.get() + 1);
                vec![text_item_bytes(&format!("read {}", reads.get()))]
            },
        );
        assert_eq!(reads.get(), 2);
        assert_eq!(snapshot, vec![text_item_bytes("read 2")]);
    }

    fn text_item_bytes(text: &str) -> PreservedItem {
        vec![(TEXT_TYPE.to_string(), text.as_bytes().to_vec())]
    }

    #[test]
    fn snapshot_trouble_never_blocks_the_paste() {
        let h = Harness::holding(vec![
            vec![
                (TEXT_TYPE.to_string(), Some(ORIGINAL.as_bytes().to_vec())),
                ("com.example.lazy".to_string(), None),
            ],
            vec![("com.example.lazy".to_string(), None)],
        ]);
        h.clipboard.board.lock().moves_during_read = 5;
        let target = FakeTarget::new(&h, Some("Hi ")).after(ms(100), Step::Paste(verbatim));
        let outcome = of(h.deliver(&target, None));
        assert_eq!(outcome, report(DeliveryVerdict::Inserted, CMD_V));
        assert_eq!(target.dispatches(), vec![DeliveryMechanism::CommandV]);
        h.slot.join_timer_for_test();
        assert_eq!(h.clipboard.text().as_deref(), Some(ORIGINAL));
        assert_eq!(h.clipboard.board.lock().items.len(), 1);
    }

    // --- VAL-DELIV-005 -----------------------------------------------------

    #[test]
    fn every_strategy_pastes_with_command_v_only() {
        for bundle in [
            Some("com.apple.Terminal"),
            Some("com.googlecode.iterm2"),
            Some("com.microsoft.VSCode"),
            Some("com.apple.TextEdit"),
            None,
        ] {
            assert_eq!(strategy_for(bundle).chords, &[DeliveryMechanism::CommandV]);
        }
    }

    // --- VAL-DELIV-006 -----------------------------------------------------

    fn text_count(target: &FakeTarget) -> usize {
        target
            .current()
            .unwrap_or_default()
            .matches(DICTATION)
            .count()
    }

    #[test]
    fn a_late_command_v_is_classified_without_a_value_write() {
        for delay in [PRIMARY_WINDOW + ms(200), SETTLE - ms(1)] {
            let h = Harness::new();
            let target = FakeTarget::new(&h, Some("Hi ")).after(delay, Step::Paste(verbatim));
            let outcome = of(h.deliver(&target, None));
            assert_eq!(
                outcome,
                report(DeliveryVerdict::Inserted, CMD_V),
                "{delay:?}"
            );
            assert_eq!(target.writes(), 0, "{delay:?}");
            assert_eq!(target.dispatches().len(), 1, "{delay:?}");
            assert_eq!(text_count(&target), 1, "{delay:?}");
            h.settle_after(target.dispatched_at());
        }
    }

    #[test]
    fn a_late_normalised_command_v_is_an_anchor_mismatch() {
        let h = Harness::new();
        let target = FakeTarget::new(&h, Some("Hi "))
            .after(PRIMARY_WINDOW + ms(200), Step::Paste(normalising));
        let outcome = of(h.deliver(&target, None));
        assert_eq!(outcome, report(DeliveryVerdict::AnchorMismatch, CMD_V));
        assert_eq!(target.writes(), 0);
        h.settle_after(target.dispatched_at());
    }

    #[test]
    fn content_edited_by_something_else_gets_no_value_write() {
        let h = Harness::new();
        let target = FakeTarget::new(&h, Some("Hi ")).after(
            PRIMARY_WINDOW + ms(200),
            Step::Replace("Hi (edited elsewhere)"),
        );
        let outcome = of(h.deliver(&target, None));
        assert_eq!(outcome, report(DeliveryVerdict::Unverified, CMD_V));
        assert_eq!(target.writes(), 0);
        h.settle_after(target.dispatched_at());
    }

    #[test]
    fn an_unreadable_reread_aborts_the_value_write() {
        let h = Harness::new();
        let target =
            FakeTarget::new(&h, Some("Hi ")).after(PRIMARY_WINDOW + ms(100), Step::Unreadable);
        let outcome = of(h.deliver(&target, None));
        assert_eq!(outcome, report(DeliveryVerdict::Unverified, CMD_V));
        assert_eq!(target.writes(), 0);
        h.settle_after(target.dispatched_at());
    }

    #[test]
    fn terminals_never_get_a_value_write() {
        for settable in [false, true] {
            let h = Harness::new();
            let target = FakeTarget::new(&h, Some("$ ")).settable(settable);
            let outcome = of(h.deliver(&target, Some("com.apple.Terminal")));
            assert_eq!(
                outcome,
                report(DeliveryVerdict::Unverified, CMD_V),
                "settable {settable}"
            );
            assert_eq!(target.writes(), 0, "settable {settable}");
            h.settle_after(target.dispatched_at());
        }
    }

    #[test]
    fn a_non_settable_unchanged_editor_is_blocked() {
        let h = Harness::new();
        let target = FakeTarget::new(&h, Some("Hi ")).settable(false);
        let outcome = of(h.deliver(&target, None));
        assert_eq!(outcome.0, DeliveryVerdict::Blocked);
        assert_eq!(target.writes(), 0);
        h.settle_after(target.dispatched_at());
    }

    #[test]
    fn genuinely_unchanged_content_gets_one_value_write() {
        let h = Harness::new();
        let target = FakeTarget::new(&h, Some("Hi "));
        let outcome = of(h.deliver(&target, None));
        assert_eq!(outcome, report(DeliveryVerdict::Inserted, AX_VALUE));
        assert_eq!(target.writes(), 1);
        assert!(h.clock.now() >= target.dispatched_at() + SETTLE);
        assert_eq!(text_count(&target), 1);
        h.settle_after(target.dispatched_at());
    }

    #[test]
    fn a_value_write_that_times_out_but_applies_is_not_failed() {
        let h = Harness::new();
        let target = FakeTarget::new(&h, Some("Hi ")).write(Write::TimesOutThenApplies(ms(300)));
        let outcome = of(h.deliver(&target, None));
        assert_eq!(outcome, report(DeliveryVerdict::Inserted, AX_VALUE));
        assert_eq!(target.writes(), 1);
        h.settle_after(target.dispatched_at());
    }

    #[test]
    fn a_value_write_that_never_reads_back_is_unverified() {
        let h = Harness::new();
        let target = FakeTarget::new(&h, Some("Hi ")).write(Write::TimesOut);
        let outcome = of(h.deliver(&target, None));
        assert_eq!(outcome, report(DeliveryVerdict::Unverified, AX_VALUE));
        assert_eq!(target.writes(), 1);
        h.settle_after(target.dispatched_at());
    }

    #[test]
    fn terminal_and_non_settable_targets_classify_a_late_command_v() {
        for (bundle, settable) in [(Some("com.apple.Terminal"), true), (None, false)] {
            let h = Harness::new();
            let target = FakeTarget::new(&h, Some("Hi "))
                .settable(settable)
                .after(PRIMARY_WINDOW + ms(200), Step::Paste(verbatim));
            let outcome = of(h.deliver(&target, bundle));
            assert_eq!(
                outcome,
                report(DeliveryVerdict::Inserted, CMD_V),
                "{bundle:?}"
            );
            assert_eq!(target.writes(), 0);
            h.settle_after(target.dispatched_at());
        }
    }

    // --- VAL-DELIV-007 -----------------------------------------------------

    #[test]
    fn normalised_presence_tolerates_editor_whitespace() {
        let present = [
            ("", "hello\u{a0}world", "hello world"),
            ("", "hello\u{2007}world", "hello world"),
            ("", "line one\r\nline two", "line one\nline two"),
            ("", "line one\rline two", "line one\nline two"),
            ("", "line one\u{2028}line two", "line one\nline two"),
            ("", "line one\u{2029}line two", "line one\nline two"),
            ("", "hello  world", "hello world"),
            ("", "hello world", "hello  world"),
            ("Hi ", "Hi hello world\n", "hello world"),
            ("", "hello world", "  hello world \n"),
            ("ok", "ok ok", "ok"),
        ];
        for (before, after, text) in present {
            assert!(newly_present(before, after, text), "{after:?} ⊇ {text:?}");
        }
        let absent = [
            ("", "helloworld", "hello world"),
            ("", "hello", "hello world"),
            ("", "hello\nworld", "hello world"),
            ("ok", "ok", "ok"),
            ("say ok", "say ok!", "ok"),
            ("", "anything", ""),
            ("", "anything", " \u{a0}\n "),
        ];
        for (before, after, text) in absent {
            assert!(!newly_present(before, after, text), "{after:?} ⊉ {text:?}");
        }
    }

    #[test]
    fn unchanged_content_that_already_holds_the_text_is_not_landed() {
        assert_eq!(
            classify_change("ok", "ok", Some("okok"), "ok"),
            Change::Unchanged
        );
    }

    #[test]
    fn an_editor_that_normalises_whitespace_is_an_anchor_mismatch() {
        let h = Harness::new();
        let target = FakeTarget::new(&h, Some("Hi ")).after(ms(100), Step::Paste(normalising));
        let outcome = of(h.deliver(&target, None));
        assert_eq!(outcome, report(DeliveryVerdict::AnchorMismatch, CMD_V));
        h.slot.join_timer_for_test();
    }

    // --- VAL-DELIV-008 -----------------------------------------------------

    #[test]
    fn a_change_without_the_text_is_unverified_and_stops() {
        let h = Harness::new();
        let target =
            FakeTarget::new(&h, Some("Hi ")).after(ms(200), Step::Replace("Hi (something else)"));
        let outcome = of(h.deliver(&target, None));
        assert_eq!(outcome, report(DeliveryVerdict::Unverified, CMD_V));
        assert_eq!(target.dispatches(), vec![DeliveryMechanism::CommandV]);
        assert_eq!(target.writes(), 0);
        h.settle_after(target.dispatched_at());
    }

    #[test]
    fn a_progressive_paste_keeps_being_polled_until_it_lands() {
        let h = Harness::new();
        let target = FakeTarget::new(&h, Some("Hi "))
            .after(ms(100), Step::Paste(first_word))
            .after(ms(600), Step::Paste(verbatim));
        let outcome = of(h.deliver(&target, None));
        assert_eq!(outcome, report(DeliveryVerdict::Inserted, CMD_V));
        assert_eq!(target.writes(), 0);
        h.slot.join_timer_for_test();
    }

    // --- VAL-DELIV-009 -----------------------------------------------------

    #[test]
    fn a_restore_failure_keeps_the_delivery_verdict() {
        for (steps, expected) in [
            (
                vec![(ms(100), Step::Paste(verbatim))],
                report(DeliveryVerdict::Inserted, CMD_V),
            ),
            (vec![], report(DeliveryVerdict::Unverified, CMD_V)),
        ] {
            let h = Harness::new();
            h.clipboard.board.lock().restore_fails = true;
            let mut target = FakeTarget::new(&h, if steps.is_empty() { None } else { Some("Hi ") });
            target.after_paste = steps;
            assert_eq!(of(h.deliver(&target, None)), expected);
            h.settle_after(target.dispatched_at());
        }
    }

    // --- Real isolated NSPasteboard through the production adapter ---------

    #[cfg(target_os = "macos")]
    fn real_board(
        original: &str,
    ) -> (
        objc2::rc::Retained<objc2_app_kit::NSPasteboard>,
        Arc<super::macos::MacClipboard>,
    ) {
        use objc2_foundation::NSString;
        // A unique named board never touches the user's general clipboard.
        let board = super::macos::isolated_board();
        board.clearContents();
        assert!(board.setString_forType(
            &NSString::from_str(original),
            &NSString::from_str(TEXT_TYPE)
        ));
        let clipboard = Arc::new(super::macos::MacClipboard::named(board.name().to_string()));
        (board, clipboard)
    }

    #[cfg(target_os = "macos")]
    fn board_text(board: &objc2_app_kit::NSPasteboard) -> Option<String> {
        board
            .stringForType(&objc2_foundation::NSString::from_str(TEXT_TYPE))
            .map(|text| text.to_string())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_real_pasteboard_keeps_the_dictation_until_the_settle_then_restores() {
        let h = Harness::new();
        let (board, clipboard) = real_board(ORIGINAL);
        let target = FakeTarget::new(&h, None);
        let outcome = of(deliver(
            &target,
            &clipboard,
            &h.clock,
            &h.slot,
            strategy_for(None),
            DICTATION,
        ));
        assert_eq!(outcome, report(DeliveryVerdict::Unverified, CMD_V));
        let dispatched = target.dispatched_at();
        h.clock.advance_to(dispatched + SETTLE - ms(1));
        assert_eq!(board_text(&board).as_deref(), Some(DICTATION));
        h.settle_after(dispatched);
        assert_eq!(board_text(&board).as_deref(), Some(ORIGINAL));
        board.clearContents();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_copy_made_during_the_settle_survives_on_a_real_pasteboard() {
        use objc2_foundation::NSString;
        let h = Harness::new();
        let (board, clipboard) = real_board(ORIGINAL);
        let target = FakeTarget::new(&h, None);
        of(deliver(
            &target,
            &clipboard,
            &h.clock,
            &h.slot,
            strategy_for(None),
            DICTATION,
        ));
        let dispatched = target.dispatched_at();
        h.clock.advance_to(dispatched + ms(1000));
        board.clearContents();
        assert!(board.setString_forType(
            &NSString::from_str("newer user copy"),
            &NSString::from_str(TEXT_TYPE)
        ));
        h.settle_after(dispatched);
        assert_eq!(board_text(&board).as_deref(), Some("newer user copy"));
        board.clearContents();
    }
}
