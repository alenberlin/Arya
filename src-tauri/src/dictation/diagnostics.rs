//! Why a dictation stopped, and the facts needed to explain a lost one.
//!
//! The words a user says after a recording silently ends are gone for good:
//! no transcript or re-transcription can bring them back. So every way a
//! recording can end is named here, and each finished dictation is recorded
//! with the facts that tell those endings apart.

use std::path::Path;

use serde::Serialize;

/// What ended a recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// Right Shift was released after a push-to-talk hold.
    KeyReleased,
    /// A Right Shift press ended a hands-free dictation.
    HandsFreeStopped,
    /// The pill's Stop button.
    PillStop,
    /// A custom keyboard shortcut was released or toggled off.
    ShortcutStop,
    /// A hotkey listener lost key transitions (macOS disabled the Right Shift
    /// tap, it was rebuilt, or a queue overflowed) and the recording could not
    /// continue: the key was no longer held, or the gesture was ambiguous.
    ListenerInterrupted,
    /// The recording reached its length limit.
    LimitReached,
    /// The microphone stopped delivering audio.
    MicrophoneLost,
}

/// File (under the app data dir) holding one JSON line per dictation.
pub const FILE_NAME: &str = "dictation-diagnostics.jsonl";
/// Where the previous file goes when the current one is full.
pub const PREVIOUS_FILE_NAME: &str = "dictation-diagnostics.previous.jsonl";
/// Size at which the file rotates: a few thousand dictations, never more than
/// two files' worth on disk.
pub const MAX_BYTES: u64 = 512 * 1024;

/// The facts about one finished dictation that explain a lost one.
///
/// Deliberately holds no transcript: the words stay in history, where the
/// user can see and delete them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictationRecord {
    pub attempt_id: String,
    pub stop_reason: StopReason,
    /// From the moment the microphone went live until the stop.
    pub held_ms: u64,
    /// Audio the recording should hold: from the device's first audio until
    /// the stop.
    pub expected_ms: u64,
    /// Length of the audio actually captured.
    pub captured_ms: u64,
    /// Callback blocks the capture dropped, plus non-fatal stream errors.
    pub lost_blocks: u64,
    pub microphone_lost: bool,
    pub limit_reached: bool,
    pub delivery_status: String,
    pub delivery_verdict: Option<String>,
    pub delivery_mechanism: Option<String>,
    pub app_bundle_id: Option<String>,
}

/// Speech time the recording does not cover: what it should hold minus what
/// was captured.
///
/// The capture stops a moment after the release, so a recording slightly
/// longer than expected is normal and counts as no loss.
pub fn missing_audio_ms(expected_ms: u64, captured_ms: u64) -> u64 {
    expected_ms.saturating_sub(captured_ms)
}

/// One serialized line: the record plus derived and timing fields.
#[derive(Serialize)]
struct Line<'a> {
    recorded_at: f64,
    attempt_id: &'a str,
    stop_reason: StopReason,
    held_ms: u64,
    expected_ms: u64,
    captured_ms: u64,
    missing_ms: u64,
    lost_blocks: u64,
    microphone_lost: bool,
    limit_reached: bool,
    delivery_status: &'a str,
    delivery_verdict: Option<&'a str>,
    delivery_mechanism: Option<&'a str>,
    app_bundle_id: Option<&'a str>,
}

impl<'a> Line<'a> {
    fn of(record: &'a DictationRecord) -> Self {
        Self {
            recorded_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64(),
            attempt_id: &record.attempt_id,
            stop_reason: record.stop_reason,
            held_ms: record.held_ms,
            expected_ms: record.expected_ms,
            captured_ms: record.captured_ms,
            missing_ms: missing_audio_ms(record.expected_ms, record.captured_ms),
            lost_blocks: record.lost_blocks,
            microphone_lost: record.microphone_lost,
            limit_reached: record.limit_reached,
            delivery_status: &record.delivery_status,
            delivery_verdict: record.delivery_verdict.as_deref(),
            delivery_mechanism: record.delivery_mechanism.as_deref(),
            app_bundle_id: record.app_bundle_id.as_deref(),
        }
    }
}

/// Appends `record` to the diagnostics file in `dir`, rotating it first when
/// the next line would push it past [`MAX_BYTES`].
pub fn append(dir: &Path, record: &DictationRecord) -> std::io::Result<()> {
    use std::io::Write;

    std::fs::create_dir_all(dir)?;
    let mut line = serde_json::to_string(&Line::of(record)).map_err(std::io::Error::other)?;
    line.push('\n');
    let path = dir.join(FILE_NAME);
    let current = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    if current > 0 && current + line.len() as u64 > MAX_BYTES {
        std::fs::rename(&path, dir.join(PREVIOUS_FILE_NAME))?;
    }
    // One write per line, so a crash leaves at worst a truncated last line.
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?
        .write_all(line.as_bytes())
}

/// Deletes both diagnostics files. Called when the user clears dictation
/// history: the record of which apps they dictated into, and when, goes too.
pub fn clear(dir: &Path) {
    for name in [FILE_NAME, PREVIOUS_FILE_NAME] {
        let _ = std::fs::remove_file(dir.join(name));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp() -> PathBuf {
        std::env::temp_dir().join(format!("arya-diagnostics-{}", uuid::Uuid::new_v4()))
    }

    fn record(id: &str) -> DictationRecord {
        DictationRecord {
            attempt_id: id.into(),
            stop_reason: StopReason::KeyReleased,
            held_ms: 60_400,
            expected_ms: 60_000,
            captured_ms: 40_000,
            lost_blocks: 3,
            microphone_lost: false,
            limit_reached: false,
            delivery_status: "unconfirmed".into(),
            delivery_verdict: Some("unverified".into()),
            delivery_mechanism: Some("command_v".into()),
            app_bundle_id: Some("com.brave.Browser".into()),
        }
    }

    #[test]
    fn missing_audio_is_the_hold_not_covered_by_the_recording() {
        assert_eq!(missing_audio_ms(60_000, 40_000), 20_000);
        // The recording runs slightly past the release; that is not a loss.
        assert_eq!(missing_audio_ms(10_000, 10_300), 0);
    }

    #[test]
    fn each_dictation_appends_one_json_line_without_its_words() {
        let dir = temp();
        append(&dir, &record("a")).unwrap();
        append(&dir, &record("b")).unwrap();
        let text = std::fs::read_to_string(dir.join(FILE_NAME)).unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["attempt_id"], "a");
        assert_eq!(lines[0]["stop_reason"], "key_released");
        assert_eq!(lines[0]["missing_ms"], 20_000);
        assert!(lines[0]["recorded_at"].as_f64().is_some_and(|t| t > 1.7e9));
        // Voice content never reaches this file.
        for line in &lines {
            let keys: Vec<&String> = line.as_object().unwrap().keys().collect();
            assert!(keys.iter().all(|k| !k.contains("text")), "{keys:?}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_file_rotates_so_it_never_grows_without_bound() {
        let dir = temp();
        let line_len = serde_json::to_string(&Line::of(&record("x")))
            .unwrap()
            .len() as u64
            + 1;
        for i in 0..(MAX_BYTES / line_len + 50) {
            append(&dir, &record(&i.to_string())).unwrap();
        }
        let current = std::fs::metadata(dir.join(FILE_NAME)).unwrap().len();
        let previous = std::fs::metadata(dir.join(PREVIOUS_FILE_NAME))
            .unwrap()
            .len();
        assert!(current <= MAX_BYTES, "{current}");
        assert!(previous <= MAX_BYTES + line_len, "{previous}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn clearing_removes_current_and_previous_files() {
        let dir = temp();
        append(&dir, &record("a")).unwrap();
        std::fs::write(dir.join(PREVIOUS_FILE_NAME), "{}\n").unwrap();
        clear(&dir);
        assert!(!dir.join(FILE_NAME).exists());
        assert!(!dir.join(PREVIOUS_FILE_NAME).exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
