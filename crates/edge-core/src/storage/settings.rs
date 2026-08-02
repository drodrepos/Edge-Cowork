//! App settings: appearance, model configurations, web-search setup, and
//! the remembered permission mode.
//!
//! Nothing secret lives here. API keys go to the OS keychain and are
//! referenced by id, so this file stays safe to read, copy, and diff.

use std::fs;

use serde::{Deserialize, Serialize};

use crate::permission::PermissionMode;
use crate::storage::new_id;
use crate::storage::paths::DataRoot;
use crate::storage::sessions::StorageError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub enum Appearance {
    Light,
    Dark,
    #[default]
    System,
}

/// Where a model runs. Drives the cloud/computer icon in the picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub enum ModelKind {
    /// An OpenAI-compatible server on this machine.
    Local,
    /// A remote endpoint reached with the user's API key.
    Cloud,
}

/// How web search happens for a given model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub enum SearchMode {
    /// The harness runs searches with the user's search-provider key.
    Harness,
    /// The provider retrieves web content server-side; no search tool.
    Provider,
    #[default]
    None,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct ModelConfig {
    pub id: String,
    /// What the user sees in the picker.
    pub label: String,
    pub kind: ModelKind,
    /// Includes the version segment, e.g. `http://127.0.0.1:11434/v1`.
    pub base_url: String,
    /// The model string sent on the wire.
    pub model: String,
    /// Set when an API key for this config is stored in the keychain. The
    /// key itself never appears in this file.
    #[serde(default)]
    pub has_api_key: bool,
    /// How much conversation and file content the model can consider at once.
    #[serde(default = "default_context_window")]
    pub context_window: u32,
    /// 0.0 = most predictable, 2.0 = most varied.
    #[serde(default = "default_temperature")]
    pub temperature: f64,
    #[serde(default)]
    pub search_mode: SearchMode,
}

fn default_context_window() -> u32 {
    32_768
}

fn default_temperature() -> f64 {
    0.7
}

impl ModelConfig {
    pub fn new_local(label: &str, base_url: &str, model: &str) -> Self {
        Self {
            id: new_id(),
            label: label.to_string(),
            kind: ModelKind::Local,
            base_url: base_url.to_string(),
            model: model.to_string(),
            has_api_key: false,
            context_window: default_context_window(),
            temperature: default_temperature(),
            search_mode: SearchMode::None,
        }
    }
}

/// A web-search provider the user configured (split-key setups).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct SearchConfig {
    /// Adapter id: exa, brave, perplexity, tavily, parallel.
    pub provider: String,
    #[serde(default)]
    pub has_api_key: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct AppSettings {
    #[serde(default)]
    pub appearance: Appearance,
    /// The mode the composer chip starts on, carried over between tasks.
    #[serde(default = "default_permission_mode")]
    pub last_permission_mode: PermissionMode,
    #[serde(default)]
    pub model_configs: Vec<ModelConfig>,
    /// Which model new tasks use.
    #[serde(default)]
    pub active_model_id: Option<String>,
    #[serde(default)]
    pub active_profile_id: Option<String>,
    /// Extra OpenAI-compatible endpoints to probe alongside the well-known
    /// local ports.
    #[serde(default)]
    pub custom_endpoints: Vec<String>,
    #[serde(default)]
    pub search: Option<SearchConfig>,
    /// True once first-run setup has been completed.
    #[serde(default)]
    pub onboarded: bool,
}

fn default_permission_mode() -> PermissionMode {
    PermissionMode::AskToMakeChanges
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            appearance: Appearance::System,
            last_permission_mode: default_permission_mode(),
            model_configs: Vec::new(),
            active_model_id: None,
            active_profile_id: None,
            custom_endpoints: Vec::new(),
            search: None,
            onboarded: false,
        }
    }
}

impl AppSettings {
    pub fn active_model(&self) -> Option<&ModelConfig> {
        let id = self.active_model_id.as_deref()?;
        self.model_configs.iter().find(|m| m.id == id)
    }

    pub fn model(&self, id: &str) -> Option<&ModelConfig> {
        self.model_configs.iter().find(|m| m.id == id)
    }

    /// Add or replace a config, keeping the list order stable on update.
    pub fn upsert_model(&mut self, config: ModelConfig) {
        match self.model_configs.iter_mut().find(|m| m.id == config.id) {
            Some(existing) => *existing = config,
            None => {
                if self.active_model_id.is_none() {
                    self.active_model_id = Some(config.id.clone());
                }
                self.model_configs.push(config);
            }
        }
    }

    /// Remove a config, clearing the active selection if it pointed there.
    pub fn remove_model(&mut self, id: &str) {
        self.model_configs.retain(|m| m.id != id);
        if self.active_model_id.as_deref() == Some(id) {
            self.active_model_id = self.model_configs.first().map(|m| m.id.clone());
        }
    }
}

/// Read settings, falling back to defaults when the file is missing.
/// A corrupt file is an error rather than a silent reset — losing a user's
/// model setup without telling them would be worse than refusing to start.
pub fn load(root: &DataRoot) -> Result<AppSettings, StorageError> {
    let path = root.root().join("settings.json");
    match fs::read(&path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(AppSettings::default()),
        Err(e) => Err(StorageError::Io(e)),
    }
}

pub fn save(root: &DataRoot, settings: &AppSettings) -> Result<(), StorageError> {
    fs::create_dir_all(root.root())?;
    let path = root.root().join("settings.json");
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(settings)?)?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn missing_file_yields_defaults_and_round_trips() {
        let tmp = TempDir::new().unwrap();
        let root = DataRoot::at(tmp.path().into());

        let mut settings = load(&root).unwrap();
        assert_eq!(settings, AppSettings::default());
        assert_eq!(
            settings.last_permission_mode,
            PermissionMode::AskToMakeChanges
        );

        settings.appearance = Appearance::Dark;
        settings.upsert_model(ModelConfig::new_local(
            "Local model",
            "http://127.0.0.1:11434/v1",
            "qwen3:8b",
        ));
        save(&root, &settings).unwrap();

        let back = load(&root).unwrap();
        assert_eq!(back, settings);
        // First model added becomes active.
        assert_eq!(back.active_model_id, Some(back.model_configs[0].id.clone()));
    }

    #[test]
    fn upsert_updates_in_place_and_remove_reassigns_active() {
        let mut s = AppSettings::default();
        let mut a = ModelConfig::new_local("A", "http://a/v1", "a");
        let b = ModelConfig::new_local("B", "http://b/v1", "b");
        s.upsert_model(a.clone());
        s.upsert_model(b.clone());
        assert_eq!(s.model_configs.len(), 2);
        assert_eq!(s.active_model_id, Some(a.id.clone()));

        a.label = "A renamed".into();
        s.upsert_model(a.clone());
        assert_eq!(s.model_configs.len(), 2, "upsert must not duplicate");
        assert_eq!(s.model(&a.id).unwrap().label, "A renamed");
        assert_eq!(s.model_configs[0].id, a.id, "order preserved");

        s.remove_model(&a.id);
        assert_eq!(
            s.active_model_id.as_deref(),
            Some(b.id.as_str()),
            "active moves to a surviving model"
        );
        s.remove_model(&b.id);
        assert_eq!(s.active_model_id, None);
    }

    #[test]
    fn settings_file_never_contains_key_material() {
        let tmp = TempDir::new().unwrap();
        let root = DataRoot::at(tmp.path().into());
        let mut s = AppSettings::default();
        let mut cloud = ModelConfig::new_local("Cloud", "https://api.example.com/v1", "big-model");
        cloud.kind = ModelKind::Cloud;
        cloud.has_api_key = true;
        s.upsert_model(cloud);
        save(&root, &s).unwrap();

        let raw = std::fs::read_to_string(root.root().join("settings.json")).unwrap();
        assert!(raw.contains("has_api_key"), "the flag is recorded");
        assert!(!raw.to_lowercase().contains("sk-"), "no key-shaped value");

        // Walk the serialized tree: the only key-related field allowed is
        // the boolean flag. Anything literally named `api_key` would mean
        // key material had a place to live in this file.
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        fn assert_no_key_field(value: &serde_json::Value) {
            match value {
                serde_json::Value::Object(map) => {
                    for (key, child) in map {
                        assert_ne!(key, "api_key", "settings must not carry key material");
                        assert_no_key_field(child);
                    }
                }
                serde_json::Value::Array(items) => items.iter().for_each(assert_no_key_field),
                _ => {}
            }
        }
        assert_no_key_field(&parsed);
    }

    #[test]
    fn corrupt_settings_error_rather_than_silently_resetting() {
        let tmp = TempDir::new().unwrap();
        let root = DataRoot::at(tmp.path().into());
        std::fs::create_dir_all(root.root()).unwrap();
        std::fs::write(root.root().join("settings.json"), b"{not json").unwrap();
        assert!(load(&root).is_err());
    }
}
