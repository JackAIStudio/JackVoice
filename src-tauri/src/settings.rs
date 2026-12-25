use crate::storage;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

const SHARED_SETTINGS_FILE: &str = "settings.json";
const VARIANT_SETTINGS_FILE: &str = "variant-settings.json";

/// Runtime view composed from shared recognition preferences and per-client
/// operating-system state. The frontend API stays stable while persistence is
/// intentionally split between the production and development identities.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    #[serde(default)]
    pub recognition_mode: crate::local_asr::Mode,
    #[serde(default)]
    pub auto_preference: crate::local_asr::AutoPreference,
    /// 豆包流式录音识别所需的 API Key（请求头为 X-Api-Key）。
    #[serde(default)]
    pub volc_api_key: String,
    /// 豆包流式录音识别资源 ID，默认小时版 Seed-ASR 2.0。
    #[serde(default = "default_volc_resource_id")]
    pub volc_resource_id: String,
    /// 自学习平台热词表 ID（可选）；为空时使用请求级热词直传。
    #[serde(default)]
    pub volc_boosting_table_id: String,
    pub semantic_punctuation_enabled: bool,
    /// 是否清理停顿词、语气词和重复表达；默认关闭以忠实保留原话。
    #[serde(default)]
    pub semantic_smoothing_enabled: bool,
    pub max_sentence_silence_ms: u32,
    #[serde(default)]
    pub selected_input_device_id: String,
    /// Last known display name for the preferred microphone. The stable ID
    /// remains authoritative; the name keeps an offline preference legible.
    #[serde(default)]
    pub selected_input_device_name: String,
    #[serde(default = "default_shortcut")]
    pub shortcut: String,
    /// 把剪贴板文字收入待办的全局快捷键；留空表示不注册。
    #[serde(default = "default_capture_shortcut")]
    pub capture_shortcut: String,
    #[serde(default)]
    pub launch_at_login: bool,
    /// 听写占用麦克风期间，临时静音系统输出；目前仅 macOS 支持。
    #[serde(default)]
    pub mute_system_audio_during_dictation: bool,
    #[serde(default)]
    pub input_gain_db: f32,
    #[serde(default)]
    pub onboarding_completed: bool,
    /// 首页听写文字大小：compact / standard / large。
    #[serde(default = "default_history_text_size")]
    pub history_text_size: String,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self::from_parts(SharedSettings::default(), VariantSettings::default(), false)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SharedSettings {
    #[serde(default)]
    recognition_mode: crate::local_asr::Mode,
    #[serde(default)]
    auto_preference: crate::local_asr::AutoPreference,
    /// 只用于读取旧版明文设置。序列化时永远不再写回磁盘。
    #[serde(default, skip_serializing)]
    volc_api_key: String,
    #[serde(default = "default_volc_resource_id")]
    volc_resource_id: String,
    #[serde(default)]
    volc_boosting_table_id: String,
    #[serde(default = "default_semantic_punctuation_enabled")]
    semantic_punctuation_enabled: bool,
    #[serde(default)]
    semantic_smoothing_enabled: bool,
    #[serde(default = "default_max_sentence_silence_ms")]
    max_sentence_silence_ms: u32,
    #[serde(default)]
    selected_input_device_id: String,
    #[serde(default)]
    selected_input_device_name: String,
    #[serde(default = "default_shortcut")]
    shortcut: String,
    #[serde(default = "default_capture_shortcut")]
    capture_shortcut: String,
    #[serde(default)]
    input_gain_db: f32,
    #[serde(default = "default_history_text_size")]
    history_text_size: String,
}

impl Default for SharedSettings {
    fn default() -> Self {
        Self {
            recognition_mode: crate::local_asr::Mode::Auto,
            auto_preference: crate::local_asr::AutoPreference::default(),
            volc_api_key: String::new(),
            volc_resource_id: default_volc_resource_id(),
            volc_boosting_table_id: String::new(),
            semantic_punctuation_enabled: default_semantic_punctuation_enabled(),
            semantic_smoothing_enabled: false,
            max_sentence_silence_ms: default_max_sentence_silence_ms(),
            selected_input_device_id: String::new(),
            selected_input_device_name: String::new(),
            shortcut: default_shortcut(),
            capture_shortcut: default_capture_shortcut(),
            input_gain_db: 0.0,
            history_text_size: default_history_text_size(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VariantSettings {
    #[serde(default)]
    launch_at_login: bool,
    #[serde(default)]
    mute_system_audio_during_dictation: bool,
    #[serde(default)]
    onboarding_completed: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyVariantSettings {
    launch_at_login: Option<bool>,
    onboarding_completed: Option<bool>,
}

impl AppSettings {
    fn from_parts(
        shared: SharedSettings,
        variant: VariantSettings,
        _existing_shared_settings: bool,
    ) -> Self {
        Self {
            recognition_mode: shared.recognition_mode,
            auto_preference: shared.auto_preference,
            volc_api_key: shared.volc_api_key,
            volc_resource_id: shared.volc_resource_id,
            volc_boosting_table_id: shared.volc_boosting_table_id,
            semantic_punctuation_enabled: shared.semantic_punctuation_enabled,
            semantic_smoothing_enabled: shared.semantic_smoothing_enabled,
            max_sentence_silence_ms: shared.max_sentence_silence_ms,
            selected_input_device_id: shared.selected_input_device_id,
            selected_input_device_name: shared.selected_input_device_name,
            shortcut: shared.shortcut,
            capture_shortcut: shared.capture_shortcut,
            launch_at_login: variant.launch_at_login,
            mute_system_audio_during_dictation: variant.mute_system_audio_during_dictation,
            input_gain_db: shared.input_gain_db,
            onboarding_completed: variant.onboarding_completed,
            history_text_size: normalize_history_text_size(&shared.history_text_size),
        }
    }

    fn shared(&self) -> SharedSettings {
        SharedSettings {
            recognition_mode: self.recognition_mode,
            auto_preference: self.auto_preference,
            volc_api_key: self.volc_api_key.clone(),
            volc_resource_id: self.volc_resource_id.clone(),
            volc_boosting_table_id: self.volc_boosting_table_id.clone(),
            semantic_punctuation_enabled: self.semantic_punctuation_enabled,
            semantic_smoothing_enabled: self.semantic_smoothing_enabled,
            max_sentence_silence_ms: self.max_sentence_silence_ms,
            selected_input_device_id: self.selected_input_device_id.clone(),
            selected_input_device_name: self.selected_input_device_name.clone(),
            shortcut: self.shortcut.clone(),
            capture_shortcut: self.capture_shortcut.clone(),
            input_gain_db: self.input_gain_db,
            history_text_size: normalize_history_text_size(&self.history_text_size),
        }
    }

    fn variant(&self) -> VariantSettings {
        VariantSettings {
            launch_at_login: self.launch_at_login,
            mute_system_audio_during_dictation: self.mute_system_audio_during_dictation,
            onboarding_completed: self.onboarding_completed,
        }
    }
}

pub fn load_settings(
    shared_data_dir: &Path,
    variant_data_dir: &Path,
    production_variant_data_dir: &Path,
) -> Result<AppSettings, String> {
    let shared_path = shared_data_dir.join(SHARED_SETTINGS_FILE);
    let shared_raw = match fs::read_to_string(&shared_path) {
        Ok(raw) => Some(raw),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("读取 JackVoice 共享设置失败：{error}")),
    };

    let shared = match shared_raw.as_deref() {
        Some(raw) => serde_json::from_str(raw)
            .map_err(|error| format!("解析 JackVoice 共享设置失败：{error}"))?,
        None => SharedSettings::default(),
    };

    if let Some(raw) = shared_raw.as_deref() {
        migrate_legacy_variant_settings(raw, production_variant_data_dir)?;
    }
    let variant = load_variant_settings(variant_data_dir)?;

    // Rewriting an old combined settings file removes operating-system state
    // from the neutral shared directory after it has been migrated.
    if let Some(raw) = shared_raw.as_deref() {
        let legacy: LegacyVariantSettings = serde_json::from_str(raw).unwrap_or_default();
        if legacy.launch_at_login.is_some() || legacy.onboarding_completed.is_some() {
            write_shared_settings(shared_data_dir, &shared)?;
        }
    }

    Ok(AppSettings::from_parts(
        shared,
        variant,
        shared_raw.is_some(),
    ))
}

pub fn save_settings(
    shared_data_dir: &Path,
    variant_data_dir: &Path,
    settings: &AppSettings,
) -> Result<(), String> {
    write_shared_settings(shared_data_dir, &settings.shared())?;
    write_variant_settings(variant_data_dir, &settings.variant())
}

fn load_variant_settings(variant_data_dir: &Path) -> Result<VariantSettings, String> {
    let path = variant_data_dir.join(VARIANT_SETTINGS_FILE);
    match fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str(&raw)
            .map_err(|error| format!("解析 JackVoice 客户端设置失败：{error}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(VariantSettings::default())
        }
        Err(error) => Err(format!("读取 JackVoice 客户端设置失败：{error}")),
    }
}

fn migrate_legacy_variant_settings(raw: &str, production_data_dir: &Path) -> Result<(), String> {
    let destination = production_data_dir.join(VARIANT_SETTINGS_FILE);
    if destination.exists() {
        return Ok(());
    }
    let legacy: LegacyVariantSettings = serde_json::from_str(raw).unwrap_or_default();
    if legacy.launch_at_login.is_none() && legacy.onboarding_completed.is_none() {
        return Ok(());
    }
    write_variant_settings(
        production_data_dir,
        &VariantSettings {
            launch_at_login: legacy.launch_at_login.unwrap_or(false),
            mute_system_audio_during_dictation: false,
            onboarding_completed: legacy.onboarding_completed.unwrap_or(false),
        },
    )
}

fn write_shared_settings(directory: &Path, settings: &SharedSettings) -> Result<(), String> {
    let raw = serde_json::to_vec_pretty(settings)
        .map_err(|error| format!("序列化 JackVoice 共享设置失败：{error}"))?;
    storage::write_atomic(&directory.join(SHARED_SETTINGS_FILE), &raw, true)
}

fn write_variant_settings(directory: &Path, settings: &VariantSettings) -> Result<(), String> {
    let raw = serde_json::to_vec_pretty(settings)
        .map_err(|error| format!("序列化 JackVoice 客户端设置失败：{error}"))?;
    storage::write_atomic(&directory.join(VARIANT_SETTINGS_FILE), &raw, true)
}

fn default_shortcut() -> String {
    "Alt+Space".into()
}

/// 「存入待办」的默认快捷键。⌘⇧M（Windows / Linux 上为 Ctrl+Shift+M）在系统层面很少被占用；
/// 与主快捷键冲突时注册会失败，此时功能降级为只用托盘菜单，不影响听写。
pub fn default_capture_shortcut() -> String {
    "CommandOrControl+Shift+M".into()
}

fn default_volc_resource_id() -> String {
    "volc.seedasr.sauc.duration".into()
}

fn default_semantic_punctuation_enabled() -> bool {
    true
}

fn default_max_sentence_silence_ms() -> u32 {
    0
}

fn default_history_text_size() -> String {
    "standard".into()
}

pub fn normalize_history_text_size(value: &str) -> String {
    match value {
        "compact" | "standard" | "large" => value.to_string(),
        _ => default_history_text_size(),
    }
}

pub fn remove_legacy_settings_backup(directory: &Path) -> Result<(), String> {
    let backup = directory.join("settings.json.bak");
    match fs::remove_file(backup) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("清理旧版明文设置备份失败：{error}")),
    }
}

pub fn mask_api_key(api_key: &str) -> String {
    let trimmed = api_key.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.len() <= 8 {
        return "••••••••".to_string();
    }
    let prefix = &trimmed[..4];
    let suffix = &trimmed[trimmed.len() - 4..];
    format!("{prefix}••••{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_dir(label: &str) -> std::path::PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "jackvoice-settings-{label}-{}-{unique}",
            std::process::id()
        ))
    }

    #[test]
    fn migrates_combined_settings_and_keeps_dev_onboarding_separate() {
        let root = test_dir("migration");
        let shared = root.join("shared");
        let production = root.join("production");
        let development = root.join("development");
        fs::create_dir_all(&shared).unwrap();
        fs::write(
            shared.join(SHARED_SETTINGS_FILE),
            r#"{
              "volcApiKey": "key",
              "semanticPunctuationEnabled": true,
              "maxSentenceSilenceMs": 1300,
              "launchAtLogin": true,
              "onboardingCompleted": true
            }"#,
        )
        .unwrap();

        let dev = load_settings(&shared, &development, &production).unwrap();
        assert_eq!(dev.volc_api_key, "key");
        assert_eq!(dev.history_text_size, "standard");
        assert!(!dev.semantic_smoothing_enabled);
        assert!(!dev.launch_at_login);
        assert!(!dev.onboarding_completed);

        let prod = load_settings(&shared, &production, &production).unwrap();
        assert!(prod.launch_at_login);
        assert!(prod.onboarding_completed);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn saves_shared_and_variant_fields_to_different_files() {
        let root = test_dir("split");
        let shared = root.join("shared");
        let variant = root.join("variant");
        let settings = AppSettings {
            volc_api_key: "secret".into(),
            selected_input_device_id: "coreaudio:wireless-id".into(),
            selected_input_device_name: "Wireless Mic".into(),
            onboarding_completed: true,
            mute_system_audio_during_dictation: true,
            ..AppSettings::default()
        };

        save_settings(&shared, &variant, &settings).unwrap();

        let shared_raw = fs::read_to_string(shared.join(SHARED_SETTINGS_FILE)).unwrap();
        let variant_raw = fs::read_to_string(variant.join(VARIANT_SETTINGS_FILE)).unwrap();
        assert!(!shared_raw.contains("secret"));
        assert!(!shared_raw.contains("volcApiKey"));
        assert!(!shared_raw.contains("onboardingCompleted"));
        assert!(!shared_raw.contains("muteSystemAudioDuringDictation"));
        assert!(variant_raw.contains("onboardingCompleted"));
        assert!(variant_raw.contains("muteSystemAudioDuringDictation"));
        assert!(shared_raw.contains("\"historyTextSize\": \"standard\""));
        assert!(shared_raw.contains("\"semanticSmoothingEnabled\": false"));
        assert!(shared_raw.contains("\"selectedInputDeviceId\": \"coreaudio:wireless-id\""));
        assert!(shared_raw.contains("\"selectedInputDeviceName\": \"Wireless Mic\""));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn disables_pause_endpointing_by_default() {
        assert_eq!(AppSettings::default().max_sentence_silence_ms, 0);
    }

    #[test]
    fn normalizes_history_text_size() {
        assert_eq!(normalize_history_text_size("compact"), "compact");
        assert_eq!(normalize_history_text_size("large"), "large");
        assert_eq!(normalize_history_text_size("unexpected"), "standard");
    }

    /// 老设置文件没有 captureShortcut，读出来要拿默认值；写回后字段落在共享设置里。
    #[test]
    fn capture_shortcut_defaults_for_legacy_settings_and_persists() {
        let root = test_dir("capture-shortcut");
        let shared = root.join("shared");
        let variant = root.join("variant");
        fs::create_dir_all(&shared).unwrap();
        fs::write(
            shared.join(SHARED_SETTINGS_FILE),
            r#"{"shortcut":"Alt+Space","semanticPunctuationEnabled":true}"#,
        )
        .unwrap();

        let loaded = load_settings(&shared, &variant, &variant).unwrap();
        assert_eq!(loaded.capture_shortcut, default_capture_shortcut());

        save_settings(&shared, &variant, &loaded).unwrap();
        let raw = fs::read_to_string(shared.join(SHARED_SETTINGS_FILE)).unwrap();
        assert!(raw.contains("captureShortcut"));
        assert!(raw.contains("CommandOrControl+Shift+M"));
        fs::remove_dir_all(root).unwrap();
    }

    /// 关掉「存入待办」快捷键就是存一个空串，重启后不该又冒出来。
    #[test]
    fn an_empty_capture_shortcut_stays_empty() {
        let root = test_dir("capture-shortcut-off");
        let shared = root.join("shared");
        let variant = root.join("variant");
        let settings = AppSettings {
            capture_shortcut: String::new(),
            ..AppSettings::default()
        };
        save_settings(&shared, &variant, &settings).unwrap();

        let loaded = load_settings(&shared, &variant, &variant).unwrap();
        assert!(loaded.capture_shortcut.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn saves_semantic_smoothing_preference() {
        let root = test_dir("semantic-smoothing");
        let shared = root.join("shared");
        let variant = root.join("variant");
        let settings = AppSettings {
            semantic_smoothing_enabled: true,
            ..AppSettings::default()
        };

        save_settings(&shared, &variant, &settings).unwrap();
        let loaded = load_settings(&shared, &variant, &variant).unwrap();

        assert!(loaded.semantic_smoothing_enabled);
        fs::remove_dir_all(root).unwrap();
    }
}
