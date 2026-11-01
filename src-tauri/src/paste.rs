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
/// How long a fallback mechanism is given to be observed.
const FALLBACK_WINDOW: Duration = Duration::from_millis(900);
/// How often the target is polled while waiting for an edit to land.
const POLL_INTERVAL: Duration = Duration::from_millis(20);
/// How long to settle after handing focus back to the target application.
const FOCUS_RECOVERY_SETTLE: Duration = Duration::from_millis(60);
/// How much text around the caret is kept as context, in UTF-16 units.
const SURROUNDINGS_RADIUS: usize = 600;

#[derive(Debug, thiserror::Error)]
pub enum PasteError {
    #[error("accessibility permission is not granted")]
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
    TranscriptRegionRemoved,
    /// The delivery was dispatched, but the target exposes no readable surface
    /// to confirm it.
    Unverified,
    /// The target does not accept edits.
    Blocked,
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
            Self::Failed => "failed",
        }
    }

    /// The coarse bucket used by the existing delivery-status column.
    pub fn status(self) -> &'static str {
        match self {
            Self::Inserted => "confirmed",
            Self::AnchorMismatch | Self::Unverified => "unconfirmed",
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
    /// The legacy Cocoa paste chord (⌃V).
    ControlV,
    /// A direct accessibility value assignment. Last resort.
    AccessibilityValue,
}

impl DeliveryMechanism {
    /// Stable identifier persisted alongside the history row.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CommandV => "command_v",
            Self::ControlV => "control_v",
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
    /// Paste chords to try, in order.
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
        chords: &[DeliveryMechanism::CommandV, DeliveryMechanism::ControlV],
        allow_accessibility_value: !terminal_like,
    }
}

#[cfg(target_os = "macos")]
pub use macos::{
    accessibility_trusted, frontmost_app, paste_text, prompt_accessibility, set_clipboard,
    signature_trusted,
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
pub fn frontmost_app() -> TargetApp {
    TargetApp {
        bundle_id: None,
        name: None,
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
        NSPasteboard, NSPasteboardItem, NSPasteboardTypeString, NSPasteboardWriting, NSWorkspace,
    };
    use objc2_foundation::{NSArray, NSString};
    use std::time::Duration;

    use super::{DeliveryMechanism, DeliveryReport, DeliveryVerdict, PasteError, TargetApp};

    const KEY_V: u16 = 9; // kVK_ANSI_V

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
        fn AXValueGetValue(value: CFTypeRef, kind: u32, output: *mut std::ffi::c_void) -> bool;
        fn AXValueGetType(value: CFTypeRef) -> u32;
        fn AXValueGetTypeID() -> core_foundation::base::CFTypeID;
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
        unsafe {
            AXUIElementSetAttributeValue(
                element,
                attribute.as_concrete_TypeRef(),
                value.as_CFTypeRef(),
            ) == AX_SUCCESS
        }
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

    pub fn frontmost_app() -> TargetApp {
        let workspace = NSWorkspace::sharedWorkspace();
        let app = workspace.frontmostApplication();
        let app_pid = app.as_ref().map(|a| a.processIdentifier());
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
            bundle_id: app
                .as_ref()
                .and_then(|a| a.bundleIdentifier())
                .map(|s| s.to_string()),
            name: app
                .as_ref()
                .and_then(|a| a.localizedName())
                .map(|s| s.to_string()),
            surroundings,
            app_pid,
            native,
        }
    }

    /// A snapshot of every pasteboard item/type. Never overwrite a newer user copy.
    struct ClipboardRestore {
        pasteboard: Retained<NSPasteboard>,
        items: Vec<Retained<NSPasteboardItem>>,
        owned_change: isize,
        restoration_attempted: bool,
    }
    impl ClipboardRestore {
        fn snapshot(pasteboard: Retained<NSPasteboard>) -> Result<Self, PasteError> {
            let before = pasteboard.changeCount();
            let mut items = Vec::new();
            if let Some(previous) = pasteboard.pasteboardItems() {
                for item in previous.iter() {
                    let copy = NSPasteboardItem::new();
                    for kind in item.types().iter() {
                        let data = item.dataForType(&kind).ok_or_else(|| {
                            PasteError::Pasteboard("clipboard format could not be preserved".into())
                        })?;
                        if !copy.setData_forType(&data, &kind) {
                            return Err(PasteError::Pasteboard("clipboard snapshot failed".into()));
                        }
                    }
                    items.push(copy);
                }
            }
            if pasteboard.changeCount() != before {
                return Err(PasteError::Pasteboard(
                    "clipboard changed while being preserved".into(),
                ));
            }
            Ok(Self {
                pasteboard,
                items,
                owned_change: before,
                restoration_attempted: false,
            })
        }
    }
    impl ClipboardRestore {
        fn restore(&mut self) -> Result<(), PasteError> {
            self.restore_using(|pasteboard, items| {
                let objects: Vec<&ProtocolObject<dyn NSPasteboardWriting>> = items
                    .iter()
                    .map(|item| ProtocolObject::from_ref(&**item))
                    .collect();
                objects.is_empty() || pasteboard.writeObjects(&NSArray::from_slice(&objects))
            })
        }

        fn restore_using(
            &mut self,
            write: impl FnOnce(&NSPasteboard, &[Retained<NSPasteboardItem>]) -> bool,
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

    /// What one mechanism achieved.
    enum Attempt {
        /// The text is present in the target.
        Landed(DeliveryVerdict),
        /// The target's content is unchanged: this mechanism did nothing.
        NoChange,
        /// The target cannot be read back at all.
        Unobservable,
        /// The target changed but the text is gone.
        Rejected,
    }

    /// Dispatches one mechanism and observes what the target did with it.
    fn attempt(
        element: Option<CFTypeRef>,
        mechanism: DeliveryMechanism,
        text: &str,
        window: Duration,
    ) -> Attempt {
        let before = element.and_then(value);
        let selection = element.and_then(selected_range);
        let expected = before.as_ref().and_then(|before| {
            selection.and_then(|(start, len)| super::expected_edit(before, start, len, text))
        });
        if dispatch(mechanism).is_err() {
            return Attempt::NoChange;
        }
        let (Some(element), Some(before)) = (element, before) else {
            // The target exposes no readable surface, so the dispatch can never
            // be confirmed. Trying another mechanism could paste the text twice.
            return Attempt::Unobservable;
        };
        let deadline = std::time::Instant::now() + window;
        loop {
            if let Some(after) = value(element) {
                if expected
                    .as_ref()
                    .is_some_and(|expected| super::verification_matches(&before, &after, expected))
                {
                    return Attempt::Landed(DeliveryVerdict::Inserted);
                }
                if super::contains_text(&after, text) {
                    return Attempt::Landed(DeliveryVerdict::AnchorMismatch);
                }
                if after != before {
                    // The target reacted but the text is not there: it took the
                    // edit and discarded it. Another mechanism would not help.
                    return Attempt::Rejected;
                }
            }
            if std::time::Instant::now() >= deadline {
                return Attempt::NoChange;
            }
            std::thread::sleep(super::POLL_INTERVAL);
        }
    }

    /// Writes the text straight into the accessibility value.
    ///
    /// Only reached when the application's own paste handler produced no
    /// observable change, so the normal path is always preferred.
    fn set_value_directly(element: CFTypeRef, text: &str) -> Option<DeliveryVerdict> {
        let before = value(element)?;
        let (start, len) = selected_range(element)?;
        let updated = super::expected_edit(&before, start, len, text)?;
        if !set_value(element, &updated) {
            return None;
        }
        let deadline = std::time::Instant::now() + super::PRIMARY_WINDOW;
        loop {
            if let Some(after) = value(element) {
                if after == updated {
                    return Some(DeliveryVerdict::Inserted);
                }
                if super::contains_text(&after, text) {
                    return Some(DeliveryVerdict::AnchorMismatch);
                }
            }
            if std::time::Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(super::POLL_INTERVAL);
        }
    }

    /// Delivers `text` into the target application.
    ///
    /// The target is re-resolved, the transcript is staged on the pasteboard,
    /// and each mechanism is tried in turn until one is observed to change the
    /// target. The previous pasteboard contents are always restored.
    pub fn paste_text(target: &TargetApp, text: &str) -> Result<DeliveryReport, PasteError> {
        if !accessibility_trusted() {
            return Err(PasteError::AccessibilityDenied);
        }
        ensure_target_app(target)?;
        let strategy = super::strategy_for(target.bundle_id.as_deref());
        // The live focused element is authoritative: it is where the text will
        // land, and it is what the target's content is read back from. It is
        // resolved against the target application, so it is the element that
        // application owns.
        let surface = focused_element(target.app_pid.or_else(frontmost_app_pid));
        let element = surface.as_ref().map(|element| element.as_CFTypeRef());
        tracing::debug!(
            bundle_id = target.bundle_id.as_deref().unwrap_or("-"),
            app_pid = target.app_pid.unwrap_or_default(),
            frontmost_pid = frontmost_app_pid().unwrap_or_default(),
            live_surface = element.is_some(),
            captured_surface = target.native.is_some(),
            "dictation: delivery resolved its target"
        );

        let pasteboard = NSPasteboard::generalPasteboard();
        let mut restore = ClipboardRestore::snapshot(pasteboard.clone())?;
        unsafe {
            pasteboard.clearContents();
            let ok =
                pasteboard.setString_forType(&NSString::from_str(text), NSPasteboardTypeString);
            restore.owned_change = pasteboard.changeCount();
            if !ok {
                return Err(PasteError::Pasteboard("setString failed".into()));
            }
        }
        // Staging the clipboard can take long enough for the user to move on.
        ensure_target_app(target)?;

        let mut report = DeliveryReport {
            verdict: DeliveryVerdict::Failed,
            mechanism: None,
        };
        for (index, mechanism) in strategy.chords.iter().enumerate() {
            let window = if index == 0 {
                super::PRIMARY_WINDOW
            } else {
                super::FALLBACK_WINDOW
            };
            match attempt(element, *mechanism, text, window) {
                Attempt::Landed(verdict) => {
                    tracing::debug!(
                        mechanism = mechanism.as_str(),
                        verdict = verdict.as_str(),
                        "dictation: delivery landed"
                    );
                    report.verdict = verdict;
                    report.mechanism = Some(*mechanism);
                    break;
                }
                Attempt::NoChange => {
                    tracing::debug!(
                        mechanism = mechanism.as_str(),
                        "dictation: delivery mechanism produced no observable change"
                    );
                    continue;
                }
                Attempt::Unobservable => {
                    report.verdict = DeliveryVerdict::Unverified;
                    report.mechanism = Some(*mechanism);
                    break;
                }
                Attempt::Rejected => {
                    report.verdict = DeliveryVerdict::TranscriptRegionRemoved;
                    report.mechanism = Some(*mechanism);
                    break;
                }
            }
        }
        if report.verdict == DeliveryVerdict::Failed {
            if let Some(element) = element {
                if value_is_settable(element) {
                    if let Some(verdict) = set_value_directly(element, text) {
                        report.verdict = verdict;
                        report.mechanism = Some(DeliveryMechanism::AccessibilityValue);
                    }
                } else {
                    report.verdict = DeliveryVerdict::Blocked;
                }
            } else if strategy.allow_accessibility_value {
                report.verdict = DeliveryVerdict::Unverified;
            }
        }
        restore.restore()?;
        Ok(report)
    }

    /// Puts `text` on the general pasteboard (a plain Copy — no paste, and the
    /// previous contents are intentionally replaced). Needs no permissions.
    pub fn set_clipboard(text: &str) -> Result<(), PasteError> {
        unsafe {
            let pasteboard = NSPasteboard::generalPasteboard();
            pasteboard.clearContents();
            let ok =
                pasteboard.setString_forType(&NSString::from_str(text), NSPasteboardTypeString);
            if !ok {
                return Err(PasteError::Pasteboard("setString failed".into()));
            }
        }
        Ok(())
    }

    fn dispatch(mechanism: DeliveryMechanism) -> Result<(), PasteError> {
        match mechanism {
            DeliveryMechanism::CommandV => synthesize_paste(CGEventFlags::CGEventFlagCommand),
            DeliveryMechanism::ControlV => synthesize_paste(CGEventFlags::CGEventFlagControl),
            // The accessibility value is written directly, not synthesised.
            DeliveryMechanism::AccessibilityValue => Err(PasteError::EventSynthesis),
        }
    }

    fn synthesize_paste(flags: CGEventFlags) -> Result<(), PasteError> {
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| PasteError::EventSynthesis)?;
        let key_down = CGEvent::new_keyboard_event(source.clone(), KEY_V, true)
            .map_err(|_| PasteError::EventSynthesis)?;
        key_down.set_flags(flags);
        key_down.post(CGEventTapLocation::HID);
        let key_up = CGEvent::new_keyboard_event(source, KEY_V, false)
            .map_err(|_| PasteError::EventSynthesis)?;
        key_up.set_flags(flags);
        key_up.post(CGEventTapLocation::HID);
        Ok(())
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
            let board = NSPasteboard::pasteboardWithUniqueName();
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
            let mut restore = ClipboardRestore::snapshot(board.clone()).unwrap();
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
            let board = NSPasteboard::pasteboardWithUniqueName();
            board.clearContents();
            let mut restore = ClipboardRestore::snapshot(board.clone()).unwrap();
            stage_text(&mut restore, "private dictation");
            drop(restore);
            assert!(board.pasteboardItems().is_none_or(|items| items.is_empty()));
        }

        #[test]
        fn isolated_restore_failure_is_reported_and_drop_does_not_retry() {
            let board = NSPasteboard::pasteboardWithUniqueName();
            let mut restore = ClipboardRestore::snapshot(board.clone()).unwrap();
            stage_text(&mut restore, "temporary dictation");
            let error = restore.restore_using(|_, _| false).unwrap_err();
            assert!(error.to_string().contains("Text may already be inserted"));
            let after_failure = board.changeCount();
            drop(restore);
            assert_eq!(board.changeCount(), after_failure);
        }

        #[test]
        fn isolated_board_preserves_a_newer_copy() {
            let board = NSPasteboard::pasteboardWithUniqueName();
            let mut restore = ClipboardRestore::snapshot(board.clone()).unwrap();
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

            let target = super::macos::frontmost_app();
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
