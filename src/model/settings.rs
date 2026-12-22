//! Application settings, persisted as `settings.json` in the data directory.
//!
//! The on-disk format is a flat JSON object with nested `llm` and `backups`
//! sections. Every field is optional on read: missing fields (or a missing
//! file) fall back to [`Default`], so files written by earlier scaffold
//! versions of the app keep loading. The old scaffold's top-level
//! `llm_url` / `llm_api_key` keys are migrated into `llm.base_url` /
//! `llm.api_key` on load — but only when they hold non-empty values and the
//! new `llm` section does not already set the field.
//!
//! The `auto_java_download` key stays at the top level:
//! [`mc_manager::core::java`] reads and writes it there directly, so the
//! field name must not change.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Default base URL for a local Ollama-compatible LLM server.
pub const DEFAULT_LLM_BASE_URL: &str = "http://localhost:11434/v1";
/// Default LLM model name.
pub const DEFAULT_LLM_MODEL: &str = "default";
/// File name (inside the data directory) where settings are persisted.
pub const SETTINGS_FILE: &str = "settings.json";

/// Application settings.
///
/// JSON keys are the field names as-is (snake case), matching the format
/// written by the app's first scaffold versions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Local LLM server used by the chat tab.
    pub llm: LlmSettings,
    /// Optional CurseForge API key. Modrinth needs no key; CurseForge is
    /// only searched when this is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curseforge_api_key: Option<String>,
    /// Download a Temurin JDK automatically when no suitable Java runtime
    /// is installed.
    ///
    /// The JSON key must stay `auto_java_download` at the top level —
    /// `mc_manager::core::java` reads and writes it there directly.
    pub auto_java_download: bool,
    /// Backup behaviour for installation configurations.
    pub backups: BackupSettings,
    /// Optional explicit data-directory override. `None` means "use the
    /// platform default" (the normal case).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_dir_override: Option<String>,
    /// The seasonal Christmas theme (snow, festive characters). `Auto`
    /// turns it on between November 12 and January 1.
    pub holiday_theme: HolidayTheme,
}

/// When the Christmas theme is shown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HolidayTheme {
    /// On during the Christmas season (November 12 – January 1).
    #[default]
    Auto,
    /// Always on.
    On,
    /// Never on.
    Off,
}

impl HolidayTheme {
    /// All modes, in the order the UI lists them.
    pub const ALL: [HolidayTheme; 3] = [Self::Auto, Self::On, Self::Off];

    /// The wire / JSON name (`auto`, `on`, `off`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }

    /// Parse a wire name (case-insensitive; also accepts a few synonyms).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "automatic" | "seasonal" => Some(Self::Auto),
            "on" | "always" | "true" | "yes" | "enabled" => Some(Self::On),
            "off" | "never" | "false" | "no" | "disabled" => Some(Self::Off),
            _ => None,
        }
    }

    /// Human-readable label for the settings UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Automatic (Nov 12 – Jan 1)",
            Self::On => "Always on",
            Self::Off => "Off",
        }
    }

    /// Whether the theme is shown on `(month, day)` (month 1–12).
    pub fn active_on(self, month: u8, day: u8) -> bool {
        match self {
            Self::On => true,
            Self::Off => false,
            Self::Auto => is_christmas_season(month, day),
        }
    }
}

/// The Christmas season: November 12 through January 1, inclusive.
pub fn is_christmas_season(month: u8, day: u8) -> bool {
    matches!((month, day), (11, 12..=31) | (12, _) | (1, 1))
}

/// Which LLM answers the chat.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmProvider {
    /// The server at [`LlmSettings::base_url`].
    #[default]
    Server,
    /// The model MC Manager downloads and runs itself
    /// ([`crate::llm::local`]).
    BuiltIn,
}

/// Settings for the local LLM server (OpenAI-compatible / Ollama `/v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmSettings {
    /// Which LLM answers the chat; the fields below configure
    /// [`LlmProvider::Server`].
    pub provider: LlmProvider,
    /// Base URL of the LLM server, e.g. `http://localhost:11434/v1`.
    pub base_url: String,
    /// Optional API key (`None` = no key, the common local case).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Model name passed to the server.
    pub model: String,
}

/// Settings for installation backups.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BackupSettings {
    /// Back up each installation's configuration (manifest + config files,
    /// not the Minecraft jars) at least once. On by default.
    pub enabled: bool,
}

impl Default for LlmSettings {
    fn default() -> Self {
        Self {
            provider: LlmProvider::Server,
            base_url: DEFAULT_LLM_BASE_URL.to_string(),
            api_key: None,
            model: DEFAULT_LLM_MODEL.to_string(),
        }
    }
}

impl Default for BackupSettings {
    fn default() -> Self {
        Self { enabled: true }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            llm: LlmSettings::default(),
            curseforge_api_key: None,
            auto_java_download: true,
            backups: BackupSettings::default(),
            data_dir_override: None,
            holiday_theme: HolidayTheme::Auto,
        }
    }
}

impl Settings {
    /// Location of `settings.json` inside the data directory.
    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join(SETTINGS_FILE)
    }

    /// Load settings from `data_dir/settings.json`.
    ///
    /// - Missing file: returns defaults and writes them to disk.
    /// - Missing fields: filled in from defaults (merge).
    /// - Old scaffold keys (`llm_url`, `llm_api_key`): migrated into the
    ///   `llm` section when non-empty.
    /// - Unreadable or unparseable file: returns defaults with a warning
    ///   and leaves the file untouched.
    ///
    /// The read is best-effort by design: the app must start even when the
    /// settings file is broken.
    pub fn load(data_dir: &Path) -> Self {
        let path = Self::path(data_dir);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let settings = Self::default();
                if let Err(save_err) = settings.save(data_dir) {
                    tracing::warn!(
                        error = %save_err,
                        "failed to write default settings.json"
                    );
                }
                return settings;
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    path = %path.display(),
                    "failed to read settings.json; using defaults"
                );
                return Self::default();
            }
        };
        match Self::parse(&text) {
            Ok(settings) => settings,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    path = %path.display(),
                    "failed to parse settings.json; using defaults"
                );
                Self::default()
            }
        }
    }

    /// Parse a settings document from JSON.
    ///
    /// Missing fields fall back to defaults and legacy scaffold keys are
    /// migrated (see the module docs). Returns an error for a document that
    /// is not valid JSON or whose typed fields have the wrong type.
    pub fn parse(json: &str) -> serde_json::Result<Self> {
        let mut value: serde_json::Value = serde_json::from_str(json)?;
        migrate_legacy_keys(&mut value);
        serde_json::from_value(value)
    }

    /// Save the settings to `data_dir/settings.json` atomically
    /// (write to a temp file, then rename over the target).
    pub fn save(&self, data_dir: &Path) -> anyhow::Result<()> {
        let path = Self::path(data_dir);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_file_name(format!("{SETTINGS_FILE}.tmp.{}", std::process::id()));
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(&tmp, format!("{json}\n"))?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }
}

/// Lift the old scaffold's top-level `llm_url` / `llm_api_key` keys into the
/// new `llm` section.
///
/// Only applied when the corresponding new field is absent *and* the legacy
/// value is a non-empty string, so explicitly saved new values always win.
fn migrate_legacy_keys(value: &mut serde_json::Value) {
    let obj = match value.as_object_mut() {
        Some(obj) => obj,
        None => return, // non-object documents fail in `from_value` anyway
    };
    // Copy the legacy values out (owned) first, so the map can be borrowed
    // mutably afterwards.
    let legacy_base_url = obj
        .get("llm_url")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let legacy_api_key = obj
        .get("llm_api_key")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);

    if !obj.contains_key("llm") {
        obj.insert("llm".to_string(), serde_json::json!({}));
    }
    let llm = match obj.get_mut("llm").and_then(|v| v.as_object_mut()) {
        Some(llm) => llm,
        None => return, // `llm` exists but is not an object; leave it alone
    };
    if !llm.contains_key("base_url") {
        if let Some(old) = legacy_base_url {
            llm.insert("base_url".to_string(), serde_json::Value::String(old));
        }
    }
    if !llm.contains_key("api_key") {
        if let Some(old) = legacy_api_key {
            llm.insert("api_key".to_string(), serde_json::Value::String(old));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mc-manager-settings-test-{tag}-{}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_settings_file(dir: &Path, json: &str) -> PathBuf {
        let path = dir.join(SETTINGS_FILE);
        std::fs::write(&path, json).unwrap();
        path
    }

    #[test]
    fn load_missing_file_returns_defaults_and_writes_file() {
        let dir = temp_dir("missing");
        let settings = Settings::load(&dir);
        assert_eq!(settings, Settings::default());
        // The default file is written on first load.
        assert!(dir.join(SETTINGS_FILE).exists());
        // Reloading the written file yields the same defaults.
        assert_eq!(Settings::load(&dir), settings);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_empty_file_returns_defaults() {
        let dir = temp_dir("empty");
        let path = write_settings_file(&dir, "");
        let settings = Settings::load(&dir);
        assert_eq!(settings, Settings::default());
        // An empty (corrupt) file is left untouched, not overwritten.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_preserves_existing_values_and_fills_new_fields() {
        let dir = temp_dir("merge");
        // Only a few fields present (as an older app version would write).
        write_settings_file(
            &dir,
            r#"{
                "llm": { "base_url": "http://10.0.0.5:11434/v1" },
                "backups": { "enabled": false },
                "auto_java_download": false
            }"#,
        );
        let s = Settings::load(&dir);
        // Existing values survive...
        assert_eq!(s.llm.base_url, "http://10.0.0.5:11434/v1");
        assert!(!s.backups.enabled);
        assert!(!s.auto_java_download);
        // ...and every new/missing field falls back to its default.
        assert_eq!(s.llm.model, DEFAULT_LLM_MODEL);
        assert_eq!(s.llm.api_key, None);
        assert_eq!(s.curseforge_api_key, None);
        assert_eq!(s.data_dir_override, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_load_round_trip() {
        let dir = temp_dir("roundtrip");
        let settings = Settings {
            llm: LlmSettings {
                provider: LlmProvider::BuiltIn,
                base_url: "http://192.168.1.20:11434/v1".to_string(),
                api_key: Some("sk-local-123".to_string()),
                model: "llama3.1:8b".to_string(),
            },
            curseforge_api_key: Some("cf-key".to_string()),
            auto_java_download: false,
            backups: BackupSettings { enabled: false },
            data_dir_override: Some("/custom/data".to_string()),
            holiday_theme: HolidayTheme::On,
        };
        settings.save(&dir).unwrap();
        assert_eq!(Settings::load(&dir), settings);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_scaffold_keys_migrate_into_llm_section() {
        let dir = temp_dir("legacy");
        write_settings_file(
            &dir,
            r#"{ "llm_url": "http://old-host:1234", "llm_api_key": "legacy-secret" }"#,
        );
        let s = Settings::load(&dir);
        assert_eq!(s.llm.base_url, "http://old-host:1234");
        assert_eq!(s.llm.api_key.as_deref(), Some("legacy-secret"));
        // Everything else is at its default.
        assert_eq!(s.llm.model, DEFAULT_LLM_MODEL);
        assert!(s.auto_java_download);
        assert!(s.backups.enabled);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_empty_values_do_not_migrate() {
        // The actual file written by the app shell scaffold (empty strings).
        let dir = temp_dir("legacy-empty");
        write_settings_file(&dir, r#"{ "llm_url": "", "llm_api_key": "" }"#);
        let s = Settings::load(&dir);
        assert_eq!(s.llm.base_url, DEFAULT_LLM_BASE_URL);
        assert_eq!(s.llm.api_key, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_llm_section_beats_legacy_keys() {
        let dir = temp_dir("legacy-explicit");
        write_settings_file(
            &dir,
            r#"{
                "llm_url": "http://old-host:1234",
                "llm": { "base_url": "http://new-host:11434/v1" }
            }"#,
        );
        let s = Settings::load(&dir);
        assert_eq!(s.llm.base_url, "http://new-host:11434/v1");
        assert_eq!(s.llm.api_key, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_file_falls_back_to_defaults_and_is_left_untouched() {
        let dir = temp_dir("corrupt");
        let path = write_settings_file(&dir, "{ not valid json !!");
        let s = Settings::load(&dir);
        assert_eq!(s, Settings::default());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{ not valid json !!"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wrong_typed_field_falls_back_to_defaults() {
        let dir = temp_dir("wrongtype");
        write_settings_file(&dir, r#"{ "auto_java_download": "yes" }"#);
        let s = Settings::load(&dir);
        assert_eq!(s, Settings::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_is_atomic_and_leaves_no_temp_files() {
        let dir = temp_dir("atomic");
        let mut s = Settings::default();
        s.llm.model = "changed".to_string();
        s.save(&dir).unwrap();
        // No leftover temp files.
        for entry in std::fs::read_dir(&dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(!name.contains(".tmp."), "leftover temp file: {name}");
        }
        let content = std::fs::read_to_string(dir.join(SETTINGS_FILE)).unwrap();
        // Pretty-printed, with a trailing newline.
        assert!(content.starts_with("{\n"));
        assert!(content.ends_with('\n'));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_keeps_java_helper_contract() {
        // core::java reads the top-level `auto_java_download` bool directly;
        // saving a Settings must keep that key in exactly that shape.
        let dir = temp_dir("java-contract");
        let s = Settings {
            auto_java_download: false,
            ..Default::default()
        };
        s.save(&dir).unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join(SETTINGS_FILE)).unwrap())
                .unwrap();
        assert_eq!(value["auto_java_download"], serde_json::json!(false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn none_options_are_omitted_from_saved_json() {
        let dir = temp_dir("skip-none");
        Settings::default().save(&dir).unwrap();
        let content = std::fs::read_to_string(dir.join(SETTINGS_FILE)).unwrap();
        assert!(!content.contains("curseforge_api_key"));
        assert!(!content.contains("data_dir_override"));
        assert!(!content.contains("api_key"));
        // But they are present once set.
        let s = Settings {
            curseforge_api_key: Some("k".to_string()),
            llm: LlmSettings {
                api_key: Some("a".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        s.save(&dir).unwrap();
        let content = std::fs::read_to_string(dir.join(SETTINGS_FILE)).unwrap();
        assert!(content.contains("\"curseforge_api_key\": \"k\""));
        assert!(content.contains("\"api_key\": \"a\""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn llm_provider_defaults_to_the_server_and_round_trips() {
        let old = Settings::parse(r#"{"llm": {"base_url": "http://x/v1"}}"#).unwrap();
        assert_eq!(old.llm.provider, LlmProvider::Server);
        let mut settings = Settings::default();
        settings.llm.provider = LlmProvider::BuiltIn;
        let json = serde_json::to_string(&settings).unwrap();
        assert!(json.contains(r#""provider":"built_in""#), "{json}");
        assert_eq!(Settings::parse(&json).unwrap(), settings);
        assert!(Settings::parse(r#"{"llm": {"provider": "cloud"}}"#).is_err());
    }

    #[test]
    fn christmas_season_is_nov_12_through_jan_1() {
        assert!(!is_christmas_season(11, 11));
        assert!(is_christmas_season(11, 12));
        assert!(is_christmas_season(11, 30));
        assert!(is_christmas_season(12, 1));
        assert!(is_christmas_season(12, 25));
        assert!(is_christmas_season(12, 31));
        assert!(is_christmas_season(1, 1));
        assert!(!is_christmas_season(1, 2));
        assert!(!is_christmas_season(6, 15));
        assert!(!is_christmas_season(10, 31));
    }

    #[test]
    fn holiday_theme_modes() {
        assert!(HolidayTheme::On.active_on(7, 4));
        assert!(!HolidayTheme::Off.active_on(12, 24));
        assert!(HolidayTheme::Auto.active_on(12, 24));
        assert!(!HolidayTheme::Auto.active_on(7, 4));
        for mode in HolidayTheme::ALL {
            assert_eq!(HolidayTheme::parse(mode.as_str()), Some(mode));
        }
        assert_eq!(HolidayTheme::parse(" Always "), Some(HolidayTheme::On));
        assert_eq!(HolidayTheme::parse("maybe"), None);
    }

    #[test]
    fn holiday_theme_defaults_to_auto_and_round_trips() {
        let dir = temp_dir("holiday");
        // An older settings file without the key loads as Auto.
        std::fs::write(Settings::path(&dir), r#"{"auto_java_download": true}"#).unwrap();
        assert_eq!(Settings::load(&dir).holiday_theme, HolidayTheme::Auto);
        let settings = Settings {
            holiday_theme: HolidayTheme::Off,
            ..Settings::default()
        };
        settings.save(&dir).unwrap();
        let text = std::fs::read_to_string(Settings::path(&dir)).unwrap();
        assert!(text.contains("\"holiday_theme\": \"off\""), "{text}");
        assert_eq!(Settings::load(&dir).holiday_theme, HolidayTheme::Off);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
