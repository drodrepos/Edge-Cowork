//! App settings: appearance, model configurations, web-search setup, and
//! the remembered permission mode.
//!
//! Nothing secret lives here. API keys go to the OS keychain and are
//! referenced by id, so this file stays safe to read, copy, and diff.

use std::fs;

use serde::{Deserialize, Serialize};

use crate::permission::PermissionMode;
use crate::search::SearchKind;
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

/// What the last tool-use check found for a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub enum ToolUse {
    #[default]
    NotChecked,
    Works,
    /// The model answered in text instead of calling the tool.
    AnswersInText,
    /// The server refused a request that listed tools.
    Unsupported,
}

/// How hard the model thinks before it answers, for endpoints that take
/// an effort word. `Default` sends nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub enum Thinking {
    #[default]
    Default,
    Off,
    Low,
    Medium,
    High,
    Xhigh,
}

impl Thinking {
    /// The word sent as the request's `reasoning_effort`; `None` sends no
    /// parameter. `Off` is spelled `none` on the wire.
    pub fn effort(self) -> Option<&'static str> {
        match self {
            Thinking::Default => None,
            Thinking::Off => Some("none"),
            Thinking::Low => Some("low"),
            Thinking::Medium => Some("medium"),
            Thinking::High => Some("high"),
            Thinking::Xhigh => Some("xhigh"),
        }
    }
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
    /// 0.0 = most predictable, 2.0 = most varied; `None` sends none, and
    /// the model server's own default applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub temperature: Option<f64>,
    /// True for an endpoint that retrieves web content server-side; the
    /// app then offers no search of its own for this model.
    #[serde(default)]
    pub searches_web: bool,
    #[serde(default)]
    pub thinking: Thinking,
    /// Written only by the tool-use check; a save keeps the stored value.
    #[serde(default)]
    pub tool_use: ToolUse,
}

/// Said when a task runs with no model: none set up, none that can be
/// chosen, or one to choose.
pub const NO_MODEL_SET_UP: &str = "No model is set up yet. Add one in Settings › Models.";
pub const NO_MODEL_CHOSEN: &str =
    "This task has no model. Choose one from the model menu below the message box.";
pub const NO_MODEL_USABLE: &str =
    "None of your models can use the app's tools. Add one that can in Settings › Models.";

/// Said when a model whose server refused the app's tools is chosen or run.
pub const NO_TOOLS: &str = "This model does not support tools, so it cannot be used with this app. Choose another from the model menu below the message box.";

/// Refused when a task is sent or run before the current disclaimer is agreed.
pub const NOT_AGREED: &str = "Read and agree to the disclaimer before starting a task. Quit and open the app again to see it.";

/// Refused when the disclaimer agreed to is not the one this app shows.
pub const DISCLAIMER_CHANGED: &str =
    "The disclaimer changed while it was open. Quit and open the app again to read it.";

/// Refused when the model chosen was removed while the menu was open.
pub const MODEL_GONE: &str = "That model is no longer in your models. Choose another.";

/// Refused when a model marked "On this Mac" is given another address.
pub const NOT_THIS_MAC: &str = "A model on this Mac needs this Mac's own address, such as http://127.0.0.1:8080/v1. For a server on another computer, use Add a cloud model.";

/// Refused when a model's API key would cross the network unencrypted.
pub const KEY_NEEDS_HTTPS: &str = "An API key is only sent over an encrypted connection. Change the address to start with https://, or leave the API key empty if the server doesn't need one.";

/// True when an API key may be sent to `base_url`: over `https`, or over
/// `http` to this Mac, where the request never leaves the computer.
pub fn key_may_travel(base_url: &str) -> bool {
    match reqwest::Url::parse(base_url.trim()) {
        Ok(url) if url.scheme() == "https" => true,
        Ok(url) if url.scheme() == "http" => is_this_mac(base_url),
        _ => false,
    }
}

/// What a model save does with the model's API key. No `Debug`, so a key
/// cannot be printed by accident.
#[derive(Deserialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub enum KeyChange {
    Keep,
    Clear,
    Set(String),
}

impl KeyChange {
    /// A key of only spaces clears it, as an empty field does.
    pub fn tidy(self) -> Self {
        match self {
            KeyChange::Set(key) if key.trim().is_empty() => KeyChange::Clear,
            KeyChange::Set(key) => KeyChange::Set(key.trim().to_string()),
            other => other,
        }
    }
}

/// True when `base_url` names this Mac itself: `localhost`, a loopback
/// address, or the unspecified address some servers print (0.0.0.0, `::`).
pub fn is_this_mac(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.is_loopback() || ip.is_unspecified(),
        Err(_) => host.eq_ignore_ascii_case("localhost"),
    }
}

impl ModelConfig {
    /// A model on this Mac never searches the web on its own, and its
    /// address may be written without `http://`, as servers print it.
    pub fn tidy(&mut self) {
        if self.kind == ModelKind::Local {
            self.searches_web = false;
            if !self.base_url.contains("://") {
                self.base_url = format!("http://{}", self.base_url);
            }
        }
    }

    /// Why this config cannot be saved, if it cannot.
    pub fn problem(&self) -> Option<&'static str> {
        if self.kind == ModelKind::Local && !is_this_mac(&self.base_url) {
            return Some(NOT_THIS_MAC);
        }
        (self.has_api_key && !key_may_travel(&self.base_url)).then_some(KEY_NEEDS_HTTPS)
    }

    pub fn new_local(label: &str, base_url: &str, model: &str) -> Self {
        Self {
            id: new_id(),
            label: label.to_string(),
            kind: ModelKind::Local,
            base_url: base_url.to_string(),
            model: model.to_string(),
            has_api_key: false,
            temperature: None,
            searches_web: false,
            thinking: Thinking::Default,
            tool_use: ToolUse::NotChecked,
        }
    }
}

/// A web-search provider the user added. Its API key lives in the
/// keychain under [`crate::keychain::search_account`] of `id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct SearchProviderConfig {
    pub id: String,
    pub kind: SearchKind,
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
    /// The Active model: the one new tasks start with.
    #[serde(default)]
    pub active_model_id: Option<String>,
    #[serde(default)]
    pub active_profile_id: Option<String>,
    #[serde(default)]
    pub search_providers: Vec<SearchProviderConfig>,
    /// The provider new tasks start on; None is "Search off".
    #[serde(default)]
    pub last_search_provider_id: Option<String>,
    #[serde(default = "default_true")]
    pub notifications: bool,
    /// Whether the task view shows its details rail; the toggle in the
    /// task header remembers its last state here.
    #[serde(default = "default_true")]
    pub rail_open: bool,
    /// True once the first-run tips are finished or skipped.
    #[serde(default)]
    pub onboarded: bool,
    #[serde(default)]
    pub agreement: Option<Agreement>,
    /// The answer to the first-run question; None until it is asked.
    #[serde(default)]
    pub update_checks: Option<bool>,
    /// When an update check last succeeded, in milliseconds.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub last_update_check: Option<u64>,
    /// The newest version the last successful check found, if newer.
    #[serde(default)]
    pub update_found: Option<String>,
    /// The highest safe version floor any check has reported.
    #[serde(default)]
    pub update_floor: Option<String>,
}

/// The disclaimer the user agreed to, by version, and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct Agreement {
    pub version: String,
    #[ts(type = "number")]
    pub agreed_at: u64,
}

fn default_permission_mode() -> PermissionMode {
    PermissionMode::AskToMakeChanges
}

fn default_true() -> bool {
    true
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            appearance: Appearance::System,
            last_permission_mode: default_permission_mode(),
            model_configs: Vec::new(),
            active_model_id: None,
            active_profile_id: None,
            search_providers: Vec::new(),
            last_search_provider_id: None,
            notifications: true,
            rail_open: true,
            onboarded: false,
            agreement: None,
            update_checks: None,
            last_update_check: None,
            update_found: None,
            update_floor: None,
        }
    }
}

impl AppSettings {
    /// Whether the disclaimer this app shows has been agreed to.
    pub fn agreed(&self) -> bool {
        self.agreement
            .as_ref()
            .is_some_and(|a| a.version == crate::disclaimer::version())
    }

    /// Refuses a send or a run until the current disclaimer is agreed.
    pub fn check_agreed(&self) -> Result<(), &'static str> {
        if self.agreed() {
            Ok(())
        } else {
            Err(NOT_AGREED)
        }
    }

    /// Record agreement to the disclaimer the user was shown.
    pub fn agree(&mut self, version: &str, now_ms: u64) -> Result<(), &'static str> {
        if version != crate::disclaimer::version() {
            return Err(DISCLAIMER_CHANGED);
        }
        self.agreement = Some(Agreement {
            version: version.to_string(),
            agreed_at: now_ms,
        });
        Ok(())
    }

    /// Why `id` cannot be chosen for a task or as Active, if it cannot.
    pub fn check_choice(&self, id: &str) -> Result<(), &'static str> {
        match self.model(id) {
            None => Err(MODEL_GONE),
            Some(m) if m.tool_use == ToolUse::Unsupported => Err(NO_TOOLS),
            Some(_) => Ok(()),
        }
    }

    /// Make `id` the Active model, the one new tasks start with.
    pub fn select_model(&mut self, id: &str) -> Result<(), &'static str> {
        self.check_choice(id)?;
        self.active_model_id = Some(id.to_string());
        Ok(())
    }

    pub fn no_model_reason(&self) -> &'static str {
        if self.model_configs.is_empty() {
            NO_MODEL_SET_UP
        } else if self
            .model_configs
            .iter()
            .all(|m| m.tool_use == ToolUse::Unsupported)
        {
            NO_MODEL_USABLE
        } else {
            NO_MODEL_CHOSEN
        }
    }

    /// The model a task's run uses: the task's own, never the Active one.
    /// None chosen, or a model since removed, gives the no-model reason.
    pub fn task_model(&self, model_id: Option<&str>) -> Result<&ModelConfig, &'static str> {
        model_id
            .and_then(|id| self.model(id))
            .ok_or_else(|| self.no_model_reason())
    }

    /// The model a new message goes to: the task's own, and one whose
    /// server takes the app's tools.
    pub fn sendable_model(&self, model_id: Option<&str>) -> Result<&ModelConfig, &'static str> {
        let model = self.task_model(model_id)?;
        if model.tool_use == ToolUse::Unsupported {
            return Err(NO_TOOLS);
        }
        Ok(model)
    }

    pub fn active_model(&self) -> Option<&ModelConfig> {
        let id = self.active_model_id.as_deref()?;
        self.model_configs.iter().find(|m| m.id == id)
    }

    pub fn model(&self, id: &str) -> Option<&ModelConfig> {
        self.model_configs.iter().find(|m| m.id == id)
    }

    /// Add or replace a config, keeping the list order stable on update.
    pub fn upsert_model(&mut self, mut config: ModelConfig) {
        config.tidy();
        match self.model_configs.iter_mut().find(|m| m.id == config.id) {
            Some(existing) => {
                config.tool_use =
                    if existing.base_url == config.base_url && existing.model == config.model {
                        existing.tool_use
                    } else {
                        ToolUse::NotChecked
                    };
                *existing = config;
            }
            None => {
                config.tool_use = ToolUse::NotChecked;
                self.model_configs.push(config);
            }
        }
    }

    /// Store a check's result, unless the model is gone or its address or
    /// model name changed while the check ran. True when stored.
    pub fn record_tool_use(
        &mut self,
        id: &str,
        base_url: &str,
        model: &str,
        result: ToolUse,
    ) -> bool {
        match self
            .model_configs
            .iter_mut()
            .find(|m| m.id == id && m.base_url == base_url && m.model == model)
        {
            Some(config) => {
                config.tool_use = result;
                // Active means new tasks start with it, which a model
                // that refuses the app's tools cannot.
                if result == ToolUse::Unsupported && self.active_model_id.as_deref() == Some(id) {
                    self.active_model_id = None;
                }
                true
            }
            None => false,
        }
    }

    /// `config` as it will be saved with `key`, or why it cannot be. Its key
    /// flag comes from what is stored and `key`, never from the form.
    pub fn model_to_save(
        &self,
        mut config: ModelConfig,
        key: &KeyChange,
    ) -> Result<ModelConfig, &'static str> {
        config.base_url = crate::provider::openai_compat::base_url(&config.base_url);
        config.tidy();
        config.has_api_key = match key {
            KeyChange::Keep => self
                .model_configs
                .iter()
                .any(|m| m.id == config.id && m.has_api_key),
            KeyChange::Clear => false,
            KeyChange::Set(_) => true,
        };
        match config.problem() {
            Some(problem) => Err(problem),
            None => Ok(config),
        }
    }

    /// A new key means the last check no longer speaks for the model.
    pub fn key_changed(&mut self, id: &str, has_api_key: bool) {
        if let Some(config) = self.model_configs.iter_mut().find(|m| m.id == id) {
            config.has_api_key = has_api_key;
            config.tool_use = ToolUse::NotChecked;
        }
    }

    /// Remove a config. If it was the one in use, none is chosen in its
    /// place: the user picks the next, since a cloud model costs money.
    pub fn remove_model(&mut self, id: &str) {
        self.model_configs.retain(|m| m.id != id);
        if self.active_model_id.as_deref() == Some(id) {
            self.active_model_id = None;
        }
    }

    pub fn search_provider(&self, id: &str) -> Option<&SearchProviderConfig> {
        self.search_providers.iter().find(|p| p.id == id)
    }

    pub fn search_provider_of_kind(&self, kind: SearchKind) -> Option<&SearchProviderConfig> {
        self.search_providers.iter().find(|p| p.kind == kind)
    }

    pub fn remove_search_provider(&mut self, id: &str) {
        self.search_providers.retain(|p| p.id != id);
        if self.last_search_provider_id.as_deref() == Some(id) {
            self.last_search_provider_id = None;
        }
    }
}

/// Read settings, falling back to defaults when the file is missing.
/// A corrupt file is an error rather than a silent reset — losing a user's
/// model setup without telling them would be worse than refusing to start.
pub fn load(root: &DataRoot) -> Result<AppSettings, StorageError> {
    let path = root.root().join("settings.json");
    match fs::read(&path) {
        Ok(bytes) => {
            let mut settings: AppSettings = serde_json::from_slice(&bytes)?;
            settings
                .model_configs
                .iter_mut()
                .for_each(ModelConfig::tidy);
            Ok(settings)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(AppSettings::default()),
        Err(e) => Err(StorageError::Io(e)),
    }
}

pub fn save(root: &DataRoot, settings: &AppSettings) -> Result<(), StorageError> {
    crate::storage::write_json_atomic(&root.root().join("settings.json"), settings)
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
        // Adding a model never chooses it: the user does, since a cloud
        // model costs money and a model's check may not have run yet.
        assert_eq!(back.active_model_id, None);
    }

    #[test]
    fn upsert_updates_in_place_and_removing_the_model_in_use_leaves_none_chosen() {
        let mut s = AppSettings::default();
        let mut a = ModelConfig::new_local("A", "http://a/v1", "a");
        let b = ModelConfig::new_local("B", "http://b/v1", "b");
        s.upsert_model(a.clone());
        s.upsert_model(b.clone());
        assert_eq!(s.model_configs.len(), 2);
        assert_eq!(s.active_model_id, None);
        s.select_model(&a.id).unwrap();

        a.label = "A renamed".into();
        s.upsert_model(a.clone());
        assert_eq!(s.model_configs.len(), 2, "upsert must not duplicate");
        assert_eq!(s.model(&a.id).unwrap().label, "A renamed");
        assert_eq!(s.model_configs[0].id, a.id, "order preserved");

        s.select_model(&b.id).unwrap();
        s.remove_model(&a.id);
        assert_eq!(
            s.active_model_id.as_deref(),
            Some(b.id.as_str()),
            "removing another model leaves the choice alone"
        );
        // The user found the app choosing a paid cloud model on its own.
        s.remove_model(&b.id);
        assert_eq!(s.active_model_id, None);
        s.upsert_model(a.clone());
        s.select_model(&a.id).unwrap();
        s.upsert_model(b.clone());
        s.remove_model(&a.id);
        assert_eq!(s.active_model_id, None);
    }

    #[test]
    fn a_run_uses_its_tasks_model_and_a_removed_one_reads_as_none() {
        let mut s = AppSettings::default();
        let a = ModelConfig::new_local("A", "http://127.0.0.1:1/v1", "a");
        let b = ModelConfig::new_local("B", "http://127.0.0.1:2/v1", "b");
        s.upsert_model(a.clone());
        s.upsert_model(b.clone());
        s.select_model(&b.id).unwrap();

        assert_eq!(
            s.task_model(Some(&a.id)).unwrap().id,
            a.id,
            "not the Active one"
        );
        assert_eq!(s.task_model(None).err(), Some(NO_MODEL_CHOSEN));

        s.remove_model(&a.id);
        assert_eq!(s.task_model(Some(&a.id)).err(), Some(NO_MODEL_CHOSEN));
        s.upsert_model(ModelConfig::new_local("A", "http://127.0.0.1:1/v1", "a"));
        assert_eq!(
            s.task_model(Some(&a.id)).err(),
            Some(NO_MODEL_CHOSEN),
            "a model added again is a new model, not the removed one"
        );

        s.record_tool_use(&b.id, &b.base_url, &b.model, ToolUse::Unsupported);
        assert_eq!(
            s.task_model(Some(&b.id)).unwrap().id,
            b.id,
            "a run still loads it"
        );
        assert_eq!(s.sendable_model(Some(&b.id)).err(), Some(NO_TOOLS));
        assert_eq!(s.sendable_model(None).err(), Some(NO_MODEL_CHOSEN));
        let again = s
            .model_configs
            .iter()
            .find(|m| m.label == "A")
            .unwrap()
            .id
            .clone();
        assert_eq!(s.sendable_model(Some(&again)).unwrap().id, again);
    }

    #[test]
    fn a_check_that_finds_the_active_model_refuses_tools_clears_active() {
        let mut s = AppSettings::default();
        let a = ModelConfig::new_local("A", "http://127.0.0.1:1/v1", "a");
        let b = ModelConfig::new_local("B", "http://127.0.0.1:2/v1", "b");
        s.upsert_model(a.clone());
        s.upsert_model(b.clone());
        s.select_model(&a.id).unwrap();

        s.record_tool_use(&b.id, &b.base_url, &b.model, ToolUse::Unsupported);
        assert_eq!(
            s.active_model_id.as_deref(),
            Some(a.id.as_str()),
            "another model's result"
        );
        s.record_tool_use(&a.id, &a.base_url, &a.model, ToolUse::AnswersInText);
        assert_eq!(
            s.active_model_id.as_deref(),
            Some(a.id.as_str()),
            "still choosable"
        );

        s.record_tool_use(&a.id, &a.base_url, &a.model, ToolUse::Unsupported);
        assert_eq!(s.active_model_id, None);
        assert!(
            s.active_model().is_none(),
            "so new tasks start with no model"
        );
    }

    #[test]
    fn a_run_with_no_model_chosen_says_whether_to_add_or_to_choose_one() {
        let mut s = AppSettings::default();
        assert_eq!(s.no_model_reason(), NO_MODEL_SET_UP);
        let small = ModelConfig::new_local("A", "http://a/v1", "a");
        s.upsert_model(small.clone());
        assert_eq!(s.no_model_reason(), NO_MODEL_CHOSEN);

        // The review's reproduction: a new user's only model refuses tools,
        // so Settings offers nothing to choose.
        s.record_tool_use(
            &small.id,
            &small.base_url,
            &small.model,
            ToolUse::Unsupported,
        );
        assert_eq!(s.no_model_reason(), NO_MODEL_USABLE);

        s.upsert_model(ModelConfig::new_local("B", "http://b/v1", "b"));
        assert_eq!(s.no_model_reason(), NO_MODEL_CHOSEN);
    }

    #[test]
    fn a_config_saved_before_thinking_existed_reads_as_model_default() {
        let raw = r#"{"id":"m1","label":"L","kind":"local","base_url":"http://a/v1","model":"a"}"#;
        let config: ModelConfig = serde_json::from_str(raw).unwrap();
        assert_eq!(config.thinking, Thinking::Default);
        assert_eq!(config.tool_use, ToolUse::NotChecked);
        let back = serde_json::to_value(&config).unwrap();
        assert_eq!(back["thinking"], "default");
        assert_eq!(back["tool_use"], "not_checked");
    }

    /// The editor sends the whole model on Save, so a form opened before a
    /// check finished carries an old result; the stored one must win.
    #[test]
    fn a_save_keeps_the_stored_check_unless_the_address_or_model_changes() {
        let mut s = AppSettings::default();
        let config = ModelConfig::new_local("L", "http://127.0.0.1:11434/v1", "m");
        let id = config.id.clone();
        let mut sent = config.clone();
        sent.tool_use = ToolUse::Works;
        s.upsert_model(sent);
        assert_eq!(s.model_configs[0].tool_use, ToolUse::NotChecked);

        let form = s.model_configs[0].clone();
        assert!(s.record_tool_use(&id, &form.base_url, &form.model, ToolUse::Works));

        let mut renamed = form.clone();
        renamed.label = "Renamed".into();
        renamed.temperature = Some(0.2);
        renamed.thinking = Thinking::High;
        s.upsert_model(renamed);
        assert_eq!(s.model_configs[0].tool_use, ToolUse::Works);

        let mut other_model = form.clone();
        other_model.model = "m2".into();
        s.upsert_model(other_model);
        assert_eq!(s.model_configs[0].tool_use, ToolUse::NotChecked);

        assert!(s.record_tool_use(&id, "http://127.0.0.1:11434/v1", "m2", ToolUse::Unsupported));
        let mut other_port = s.model_configs[0].clone();
        other_port.base_url = "http://127.0.0.1:1234/v1".into();
        s.upsert_model(other_port);
        assert_eq!(s.model_configs[0].tool_use, ToolUse::NotChecked);

        assert!(s.record_tool_use(&id, "http://127.0.0.1:1234/v1", "m2", ToolUse::Works));
        s.key_changed(&id, true);
        assert!(s.model_configs[0].has_api_key);
        assert_eq!(s.model_configs[0].tool_use, ToolUse::NotChecked);
    }

    #[test]
    fn a_model_whose_server_refused_tools_cannot_be_chosen_until_a_check_passes() {
        let mut s = AppSettings::default();
        let first = ModelConfig::new_local("A", "http://127.0.0.1:11434/v1", "a");
        let small = ModelConfig::new_local("B", "http://127.0.0.1:11434/v1", "b");
        s.upsert_model(first.clone());
        s.upsert_model(small.clone());
        s.select_model(&first.id).unwrap();
        s.record_tool_use(
            &small.id,
            &small.base_url,
            &small.model,
            ToolUse::Unsupported,
        );
        assert_eq!(s.select_model(&small.id), Err(NO_TOOLS));
        assert_eq!(s.active_model_id.as_deref(), Some(first.id.as_str()));
        assert_eq!(s.select_model("removed"), Err(MODEL_GONE));
        assert_eq!(s.active_model_id.as_deref(), Some(first.id.as_str()));

        s.record_tool_use(
            &small.id,
            &small.base_url,
            &small.model,
            ToolUse::AnswersInText,
        );
        assert_eq!(s.select_model(&small.id), Ok(()));
        assert_eq!(s.active_model_id.as_deref(), Some(small.id.as_str()));
    }

    #[test]
    fn a_check_that_finishes_after_an_edit_or_a_removal_stores_nothing() {
        let mut s = AppSettings::default();
        let config = ModelConfig::new_local("L", "http://127.0.0.1:11434/v1", "m");
        let id = config.id.clone();
        s.upsert_model(config.clone());

        let mut edited = config.clone();
        edited.model = "m2".into();
        s.upsert_model(edited);
        assert!(!s.record_tool_use(&id, "http://127.0.0.1:11434/v1", "m", ToolUse::Works));
        assert_eq!(s.model_configs[0].tool_use, ToolUse::NotChecked);

        s.remove_model(&id);
        assert!(!s.record_tool_use(&id, "http://127.0.0.1:11434/v1", "m2", ToolUse::Works));
        assert!(s.model_configs.is_empty());
    }

    #[test]
    fn the_thinking_setting_round_trips_by_its_word() {
        let mut config = ModelConfig::new_local("L", "http://a/v1", "a");
        config.thinking = Thinking::Off;
        let raw = serde_json::to_string(&config).unwrap();
        assert!(raw.contains(r#""thinking":"off""#), "{raw}");
        assert_eq!(serde_json::from_str::<ModelConfig>(&raw).unwrap(), config);
    }

    #[test]
    fn the_effort_word_is_absent_by_default_and_off_is_spelled_none() {
        assert_eq!(Thinking::Default.effort(), None);
        assert_eq!(Thinking::Off.effort(), Some("none"));
        assert_eq!(Thinking::Low.effort(), Some("low"));
        assert_eq!(Thinking::Medium.effort(), Some("medium"));
        assert_eq!(Thinking::High.effort(), Some("high"));
        assert_eq!(Thinking::Xhigh.effort(), Some("xhigh"));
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
    fn search_providers_and_the_last_selection_round_trip_without_key_material() {
        let tmp = TempDir::new().unwrap();
        let root = DataRoot::at(tmp.path().into());
        let mut s = AppSettings::default();
        s.search_providers.push(SearchProviderConfig {
            id: "sp-1".into(),
            kind: SearchKind::Exa,
        });
        s.last_search_provider_id = Some("sp-1".into());
        let mut model = ModelConfig::new_local("M", "https://m.example.com/v1", "m");
        model.kind = ModelKind::Cloud;
        model.searches_web = true;
        s.upsert_model(model);
        save(&root, &s).unwrap();
        let back = load(&root).unwrap();
        assert_eq!(back, s);
        assert_eq!(back.search_provider("sp-1").unwrap().kind, SearchKind::Exa);
        assert_eq!(
            back.search_provider_of_kind(SearchKind::Exa).unwrap().id,
            "sp-1"
        );
        assert!(back.search_provider_of_kind(SearchKind::Brave).is_none());
        assert!(back.model_configs[0].searches_web);

        let raw = std::fs::read_to_string(root.root().join("settings.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["search_providers"][0]["kind"], "exa");
        assert_eq!(parsed["search_providers"][0].as_object().unwrap().len(), 2);
    }

    #[test]
    fn removing_a_search_provider_clears_a_last_selection_that_named_it() {
        let mut s = AppSettings::default();
        for (id, kind) in [("a", SearchKind::Brave), ("b", SearchKind::Tavily)] {
            s.search_providers.push(SearchProviderConfig {
                id: id.into(),
                kind,
            });
        }
        s.last_search_provider_id = Some("a".into());
        s.remove_search_provider("b");
        assert_eq!(s.last_search_provider_id.as_deref(), Some("a"));
        s.remove_search_provider("a");
        assert_eq!(s.last_search_provider_id, None);
        assert!(s.search_providers.is_empty());
    }

    #[test]
    fn a_key_goes_only_over_https_or_to_this_mac() {
        for url in [
            "https://api.example.com/v1",
            "HTTPS://api.example.com/v1",
            "  https://models.example.com/api/v1",
            "https://192.168.1.20:8443/v1",
            "http://127.0.0.1:8080/v1",
            "HTTP://localhost:1234/v1",
            "http://[::1]:11434/v1",
            "http://0.0.0.0:8000/v1",
        ] {
            assert!(key_may_travel(url), "{url}");
        }
        for url in [
            "http://192.168.1.20:8080/v1",
            "http://192.0.2.1/v1",
            "http://mac-studio.local:1234/v1",
            "http://100.101.102.103:8000/v1",
            "http://api.example.com/v1",
            "http://localhost.example.com/v1",
            "myhost:8080/v1",
            "api.example.com/v1",
            "ftp://api.example.com/v1",
            "",
        ] {
            assert!(!key_may_travel(url), "{url}");
        }
    }

    fn cloud(base_url: &str) -> ModelConfig {
        let mut config = ModelConfig::new_local("C", base_url, "m");
        config.kind = ModelKind::Cloud;
        config
    }

    #[test]
    fn a_save_is_judged_by_the_address_and_the_key_it_will_have() {
        let mut s = AppSettings::default();
        let plain = "http://192.0.2.1/v1";

        let new = cloud(plain);
        assert_eq!(
            s.model_to_save(new.clone(), &KeyChange::Set("k".into()))
                .err(),
            Some(KEY_NEEDS_HTTPS)
        );
        let saved = s.model_to_save(new.clone(), &KeyChange::Keep).unwrap();
        assert!(!saved.has_api_key);

        let mut keyed = cloud("https://api.example.com/v1");
        keyed.has_api_key = true;
        s.upsert_model(keyed.clone());
        let mut moved = keyed.clone();
        moved.base_url = plain.into();
        moved.has_api_key = false;
        assert_eq!(
            s.model_to_save(moved.clone(), &KeyChange::Keep).err(),
            Some(KEY_NEEDS_HTTPS),
            "the stored key counts, not the form's flag"
        );
        let cleared = s.model_to_save(moved, &KeyChange::Clear).unwrap();
        assert!(!cleared.has_api_key);
        assert_eq!(cleared.base_url, plain);

        let mut renamed = keyed.clone();
        renamed.has_api_key = false;
        renamed.label = "Renamed".into();
        assert!(
            s.model_to_save(renamed, &KeyChange::Keep)
                .unwrap()
                .has_api_key
        );

        let pasted = cloud(" https://api.example.com/v1/chat/completions/ ");
        assert_eq!(
            s.model_to_save(pasted, &KeyChange::Set("k".into()))
                .unwrap()
                .base_url,
            "https://api.example.com/v1"
        );

        let local = ModelConfig::new_local("L", "127.0.0.1:8080/v1", "m");
        let saved = s.model_to_save(local, &KeyChange::Set("k".into())).unwrap();
        assert!(saved.has_api_key);
        assert_eq!(saved.base_url, "http://127.0.0.1:8080/v1");

        let elsewhere = ModelConfig::new_local("L", "http://192.0.2.1/v1", "m");
        assert_eq!(
            s.model_to_save(elsewhere, &KeyChange::Set("k".into()))
                .err(),
            Some(NOT_THIS_MAC)
        );
    }

    #[test]
    fn a_key_of_only_spaces_clears_and_a_key_is_trimmed() {
        assert!(matches!(
            KeyChange::Set("  ".into()).tidy(),
            KeyChange::Clear
        ));
        assert!(matches!(
            KeyChange::Set(" sk-1 ".into()).tidy(),
            KeyChange::Set(k) if k == "sk-1"
        ));
        assert!(matches!(KeyChange::Keep.tidy(), KeyChange::Keep));
    }

    #[test]
    fn a_key_change_reads_as_the_form_sends_it() {
        let read = |json: &str| serde_json::from_str::<KeyChange>(json).unwrap();
        assert!(matches!(read(r#""keep""#), KeyChange::Keep));
        assert!(matches!(read(r#""clear""#), KeyChange::Clear));
        assert!(matches!(read(r#"{"set":"k"}"#), KeyChange::Set(k) if k == "k"));
    }

    #[test]
    fn a_model_on_this_mac_takes_only_this_macs_own_address() {
        let saved = |url: &str| {
            let mut config = ModelConfig::new_local("L", url, "m");
            config.tidy();
            (config.problem(), config.base_url)
        };
        for url in [
            "http://127.0.0.1:8080/v1",
            "http://localhost:1337/v1",
            "http://LOCALHOST:8000/v1",
            "http://[::1]:11434/v1",
            "http://127.0.0.2:1234/v1",
            "https://localhost/v1",
            "http://0.0.0.0:8000/v1",
            "http://[::]:8000/v1",
        ] {
            assert_eq!(saved(url), (None, url.to_string()), "{url}");
        }
        for (typed, kept) in [
            ("127.0.0.1:8081/v1", "http://127.0.0.1:8081/v1"),
            ("localhost:8081/v1", "http://localhost:8081/v1"),
            ("0.0.0.0:8000/v1", "http://0.0.0.0:8000/v1"),
        ] {
            assert_eq!(saved(typed), (None, kept.to_string()), "{typed}");
        }
        for url in [
            "http://192.168.1.20:8080/v1",
            "http://mac-studio.local:1234/v1",
            "http://mac-studio:1234/v1",
            "http://100.101.102.103:8000/v1",
            "http://localhost.example.com/v1",
            "https://api.example.com/v1",
            "192.168.1.20:8080/v1",
            "",
        ] {
            assert_eq!(saved(url).0, Some(NOT_THIS_MAC), "{url}");
        }
        let mut cloud = ModelConfig::new_local("C", "api.example.com/v1", "m");
        cloud.kind = ModelKind::Cloud;
        cloud.tidy();
        assert_eq!(
            cloud.base_url, "api.example.com/v1",
            "a cloud address is left as typed"
        );
        cloud.base_url = "http://192.168.1.20:8080/v1".into();
        assert_eq!(cloud.problem(), None);
    }

    #[test]
    fn a_model_on_this_mac_never_searches_the_web_on_its_own() {
        let tmp = TempDir::new().unwrap();
        let root = DataRoot::at(tmp.path().into());
        let mut local = ModelConfig::new_local("L", "http://127.0.0.1:8080/v1", "m");
        local.searches_web = true;
        let mut cloud = ModelConfig::new_local("C", "https://api.example.com/v1", "m");
        cloud.kind = ModelKind::Cloud;
        cloud.searches_web = true;
        let written = serde_json::json!({ "model_configs": [local, cloud] });
        std::fs::write(tmp.path().join("settings.json"), written.to_string()).unwrap();

        let mut s = load(&root).unwrap();
        assert!(!s.model_configs[0].searches_web, "loaded");
        assert!(s.model_configs[1].searches_web);

        let mut again = s.model_configs[0].clone();
        again.searches_web = true;
        s.upsert_model(again);
        assert!(!s.model_configs[0].searches_web, "saved");
    }

    /// v1.0.0 reads a missing temperature as 0.7 and fails on a null one,
    /// so the model default is written as no field at all.
    #[test]
    fn a_model_on_its_default_temperature_writes_no_field_and_a_saved_one_reads_back() {
        let fresh = ModelConfig::new_local("A", "http://127.0.0.1:1/v1", "a");
        assert_eq!(fresh.temperature, None);
        let written = serde_json::to_value(&fresh).unwrap();
        assert!(written.get("temperature").is_none(), "{written}");
        let back: ModelConfig = serde_json::from_value(written.clone()).unwrap();
        assert_eq!(back.temperature, None);

        let mut from_v1_0_0 = written;
        from_v1_0_0["temperature"] = serde_json::json!(0.7);
        let saved: ModelConfig = serde_json::from_value(from_v1_0_0).unwrap();
        assert_eq!(saved.temperature, Some(0.7));
        assert_eq!(serde_json::to_value(&saved).unwrap()["temperature"], 0.7);
    }

    #[test]
    fn settings_written_before_this_design_still_load() {
        let raw = serde_json::json!({
            "appearance": "dark",
            "last_permission_mode": "ask_every_time",
            "model_configs": [{
                "id": "m1", "label": "L", "kind": "local", "base_url": "http://x/v1",
                "model": "m", "has_api_key": false, "context_window": 4096,
                "temperature": 0.5, "search_mode": "none"
            }],
            "active_model_id": "m1",
            "active_profile_id": null,
            "custom_endpoints": [],
            "search": null,
            "onboarded": true
        });
        let s: AppSettings = serde_json::from_value(raw).unwrap();
        assert_eq!(s.model_configs[0].label, "L");
        assert_eq!(s.model_configs[0].temperature, Some(0.5));
        assert!(!s.model_configs[0].searches_web);
        assert!(s.search_providers.is_empty());
        assert_eq!(s.last_search_provider_id, None);
        assert!(s.notifications, "the toggle is on until turned off");
        assert!(s.rail_open, "the details rail is open until closed");
        assert!(s.onboarded);
        assert_eq!(s.agreement, None);
        assert!(
            !s.agreed(),
            "a file from before the disclaimer has no agreement"
        );
    }

    #[test]
    fn only_the_current_disclaimer_counts_as_agreed() {
        let mut s = AppSettings::default();
        assert!(!s.agreed());
        assert_eq!(s.check_agreed(), Err(NOT_AGREED));

        s.agreement = Some(Agreement {
            version: "an older wording".into(),
            agreed_at: 1,
        });
        assert!(!s.agreed(), "changed wording asks again");
        assert_eq!(s.check_agreed(), Err(NOT_AGREED));

        s.agree(crate::disclaimer::version(), 42).unwrap();
        assert!(s.agreed());
        assert_eq!(s.check_agreed(), Ok(()));
        assert_eq!(s.agreement.as_ref().unwrap().agreed_at, 42);
    }

    #[test]
    fn agreeing_to_other_wording_is_refused_and_records_nothing() {
        let mut s = AppSettings::default();
        assert_eq!(s.agree("not this wording", 5), Err(DISCLAIMER_CHANGED));
        assert_eq!(s.agreement, None);
    }

    #[test]
    fn agreement_survives_a_save_and_load() {
        let tmp = TempDir::new().unwrap();
        let root = DataRoot::at(tmp.path().into());
        let mut s = AppSettings::default();
        s.agree(crate::disclaimer::version(), 7).unwrap();
        save(&root, &s).unwrap();
        let loaded = load(&root).unwrap();
        assert!(loaded.agreed());
        assert_eq!(loaded.agreement, s.agreement);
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
