//! Dictation settings, persisted as JSON in the app config directory.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::cleanup::{DictationStyle, Polish, PolishedTone};
use crate::translate::TranslateProvider;

pub(super) static CONFIG_UPDATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub const DEFAULT_SPEECH_MODEL: &str = "whisper-large-v3-turbo-q5_0";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, specta::Type)]
#[serde(rename_all = "kebab-case")]
pub enum ActivationMode {
    #[default]
    PushToTalk,
    Toggle,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase", default)]
pub struct DictationSettings {
    /// Hotkey in tauri-plugin-global-shortcut syntax, e.g. "ctrl+alt+d".
    pub shortcut: String,
    /// A recoverable startup configuration error; never written into the settings file.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub load_warning: Option<String>,
    pub mode: ActivationMode,
    pub style: DictationStyle,
    /// How much cleanup to apply (verbatim / mechanical / local-LLM).
    pub polish: Polish,
    /// Interpersonal register for the Polished rewrite (F6); ignored by Raw/Clean.
    pub tone: PolishedTone,
    /// ISO 639-1 hint for ASR; None lets the model detect.
    pub language: Option<String>,
    /// Input device name; None uses the system default.
    pub microphone: Option<String>,
    /// Speech model id from the catalog.
    pub speech_model: String,
    /// Use the streaming (online) ASR engine to drive the pill's live preview
    /// instead of re-transcribing with whisper. Opt-in; downloads a streaming
    /// model on first use. The final inserted text still comes from whisper.
    pub streaming: bool,
    /// Ollama model for cleanup; None means mechanical rules only.
    pub cleanup_model: Option<String>,
    pub ollama_url: String,
    /// Target language for translation (e.g. "German"). None = off.
    pub translate: Option<String>,
    /// Which engine performs translation.
    pub translate_provider: TranslateProvider,
    /// Ollama model used for local translation; None falls back to the cleanup
    /// model or a built-in default.
    pub translate_model: Option<String>,
    /// "Low-power mode" toggle: prefer CPU inference over Metal/GPU, skip
    /// background KB reindexing, and shorten the speech engine idle-eviction
    /// window. Defaults to `false`. Overridden by the `ARYA_LOW_POWER=1` env
    /// var (handy for headless / scripted runs on a laptop on battery).
    pub low_power: bool,
}

/// Sentinel `shortcut` value selecting the low-level right-Shift trigger
/// (hold = push-to-talk, double-tap = hands-free) instead of a global-shortcut
/// accelerator.
pub const RIGHT_SHIFT_TRIGGER: &str = "right shift";

impl DictationSettings {
    /// Whether the right-Shift event tap (rather than a global shortcut) drives
    /// dictation.
    pub fn uses_right_shift(&self) -> bool {
        let s = self.shortcut.trim();
        s.eq_ignore_ascii_case(RIGHT_SHIFT_TRIGGER) || s.eq_ignore_ascii_case("right-shift")
    }
}

impl Default for DictationSettings {
    fn default() -> Self {
        Self {
            shortcut: RIGHT_SHIFT_TRIGGER.into(),
            load_warning: None,
            mode: ActivationMode::PushToTalk,
            style: DictationStyle::Standard,
            polish: Polish::Clean,
            tone: PolishedTone::Neutral,
            // Auto-detect. Forcing "en" made non-English speech transcribe as
            // approximate English (the observed bug); None lets Whisper detect
            // the spoken language, and the user can pin one in settings.
            language: None,
            microphone: None,
            speech_model: DEFAULT_SPEECH_MODEL.into(),
            streaming: false,
            cleanup_model: None,
            ollama_url: "http://127.0.0.1:11434".into(),
            translate: None,
            translate_provider: TranslateProvider::Local,
            translate_model: None,
            low_power: std::env::var("ARYA_LOW_POWER")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false),
        }
    }
}

pub fn settings_path(config_dir: &Path) -> PathBuf {
    config_dir.join("dictation-settings.json")
}

/// Validates and normalizes user settings before external resources or files change.
pub fn validate(settings: &DictationSettings) -> std::io::Result<DictationSettings> {
    let mut normalized = settings.clone();
    normalized.shortcut = settings.shortcut.trim().to_string();
    super::hotkey::parse(&normalized).map_err(std::io::Error::other)?;
    let url = reqwest::Url::parse(settings.ollama_url.trim()).map_err(std::io::Error::other)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Ollama URL must use HTTP(S) without credentials, query, or fragment",
        ));
    }
    normalized.ollama_url = url.to_string().trim_end_matches('/').to_string();
    normalized.load_warning = None;
    Ok(normalized)
}

/// Reads versioned settings while continuing to accept the original flat JSON format.
pub fn load_checked(config_dir: &Path) -> std::io::Result<DictationSettings> {
    let bytes = match std::fs::read(settings_path(config_dir)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DictationSettings::default())
        }
        Err(error) => return Err(error),
    };
    let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
    let value = if let Some(version) = value.get("version") {
        if version.as_u64() != Some(1) {
            return Err(std::io::Error::other("Unsupported settings version"));
        }
        value
            .get("settings")
            .cloned()
            .ok_or_else(|| std::io::Error::other("Missing versioned settings payload"))?
    } else {
        value
    };
    let settings: DictationSettings =
        serde_json::from_value(value).map_err(std::io::Error::other)?;
    validate(&settings)
}

/// Supplies temporary defaults with an explicit warning; never overwrites unreadable bytes.
pub fn load(config_dir: &Path) -> DictationSettings {
    load_checked(config_dir).unwrap_or_else(|_| DictationSettings {
        load_warning: Some("Saved dictation settings could not be read. Temporary defaults are active. Restore defaults explicitly to save again; the original file will be preserved.".into()),
        ..Default::default()
    })
}

/// Writes a complete private file atomically and flushes both data and directory metadata.
pub(super) fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("Missing config directory"))?;
    crate::db_retry::prepare_durable_parent(parent)?;
    let temporary = parent.join(format!(".config-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)?;
        std::fs::File::open(parent)?.sync_all()
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}

/// Restores the exact prior settings bytes after a resource or durability failure.
pub(super) fn restore_bytes(config_dir: &Path, previous: Option<&[u8]>) -> std::io::Result<()> {
    if let Some(bytes) = previous {
        return atomic_write(&settings_path(config_dir), bytes);
    }
    match std::fs::remove_file(settings_path(config_dir)) {
        Ok(()) => std::fs::File::open(config_dir)?.sync_all(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
fn save(config_dir: &Path, settings: &DictationSettings) -> std::io::Result<()> {
    save_with_recovery(config_dir, settings, false)
}

/// Backs up unreadable bytes before an explicitly requested replacement.
pub fn save_with_recovery(
    config_dir: &Path,
    settings: &DictationSettings,
    replace_corrupt: bool,
) -> std::io::Result<()> {
    let normalized = validate(settings)?;
    if let Ok(previous) = std::fs::read(settings_path(config_dir)) {
        let backup = if load_checked(config_dir).is_err() {
            if !replace_corrupt {
                return Err(std::io::Error::other("Saved settings are unreadable. Use Restore default settings before making changes."));
            }
            config_dir.join(format!(
                "dictation-settings.corrupt-{}.json",
                uuid::Uuid::new_v4()
            ))
        } else {
            config_dir.join("dictation-settings.previous.json")
        };
        atomic_write(&backup, &previous)?;
    } else if settings_path(config_dir).exists() {
        return Err(std::io::Error::other(
            "Existing settings cannot be read; original data was preserved",
        ));
    }
    let raw = serde_json::to_vec_pretty(&serde_json::json!({"version":1,"settings":normalized}))
        .map_err(std::io::Error::other)?;
    atomic_write(&settings_path(config_dir), &raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_survives_unknown_fields() {
        let dir = std::env::temp_dir().join(format!("arya-settings-{}", uuid::Uuid::new_v4()));
        let settings = DictationSettings {
            shortcut: "ctrl+alt+space".into(),
            mode: ActivationMode::Toggle,
            polish: Polish::Polished,
            ..Default::default()
        };
        save_with_recovery(&dir, &settings, false).unwrap();
        let loaded = load(&dir);
        assert_eq!(loaded.shortcut, "ctrl+alt+space");
        assert_eq!(loaded.mode, ActivationMode::Toggle);
        assert_eq!(loaded.polish, Polish::Polished);

        // Forward compatibility: unknown fields are ignored, missing fields
        // take defaults.
        std::fs::write(
            settings_path(&dir),
            r#"{"shortcut":"f19","futureField":true}"#,
        )
        .unwrap();
        let loaded = load(&dir);
        assert_eq!(loaded.shortcut, "f19");
        assert_eq!(loaded.speech_model, DEFAULT_SPEECH_MODEL);
        // A settings file predating `polish` loads as the default (Clean).
        assert_eq!(loaded.polish, Polish::Clean);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn corrupt_file_requires_explicit_recovery_and_preserves_original() {
        let dir = std::env::temp_dir().join(format!("arya-settings-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(settings_path(&dir), "{not json").unwrap();
        assert_eq!(load(&dir).shortcut, RIGHT_SHIFT_TRIGGER);
        assert!(load(&dir).load_warning.is_some());
        assert!(load_checked(&dir).is_err());
        assert!(save(&dir, &DictationSettings::default()).is_err());
        assert_eq!(
            std::fs::read_to_string(settings_path(&dir)).unwrap(),
            "{not json"
        );
        save_with_recovery(&dir, &DictationSettings::default(), true).unwrap();
        assert!(load_checked(&dir).is_ok());
        let original = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .find(|entry| entry.file_name().to_string_lossy().contains(".corrupt-"))
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(original.path()).unwrap(),
            "{not json"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn default_language_is_auto_detect_not_forced_english() {
        // Regression: forcing "en" made non-English speech transcribe as
        // approximate English. The default must be auto-detect (None).
        assert_eq!(DictationSettings::default().language, None);
    }

    #[test]
    fn detects_right_shift_trigger() {
        let mut s = DictationSettings::default();
        assert!(s.uses_right_shift(), "right shift is the default");
        s.shortcut = "Right-Shift".into();
        assert!(s.uses_right_shift());
        s.shortcut = "ctrl+alt+d".into();
        assert!(!s.uses_right_shift());
    }
    #[test]
    fn rejects_invalid_endpoint_without_modifying_saved_settings() {
        let dir = std::env::temp_dir().join(format!("arya-settings-{}", uuid::Uuid::new_v4()));
        let original = DictationSettings::default();
        save(&dir, &original).unwrap();
        let before = std::fs::read(settings_path(&dir)).unwrap();
        for url in [
            "file:///tmp/model",
            "http://name:password@example.test",
            "http://example.test?secret=x",
        ] {
            let invalid = DictationSettings {
                ollama_url: url.into(),
                ..original.clone()
            };
            assert!(save(&dir, &invalid).is_err());
            assert_eq!(std::fs::read(settings_path(&dir)).unwrap(), before);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn failed_write_preserves_existing_settings_bytes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("arya-settings-{}", uuid::Uuid::new_v4()));
        save(&dir, &DictationSettings::default()).unwrap();
        let before = std::fs::read(settings_path(&dir)).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let result = save(
            &dir,
            &DictationSettings {
                shortcut: "f19".into(),
                ..Default::default()
            },
        );
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.is_err());
        assert_eq!(std::fs::read(settings_path(&dir)).unwrap(), before);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
