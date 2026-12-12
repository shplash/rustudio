//! Bring-Your-Own-Key (BYOK) LLM providers for Rustudio AI Assistant.
//!
//! Supports:
//! - Anthropic Messages API (`claude-sonnet-4-6`, `claude-opus-4-6`, `claude-haiku-4-5`, or any custom model)
//! - OpenAI & OpenAI-compatible Chat Completions (`gpt-5.4`, `gpt-5.4-mini`, `gpt-4.1`, OpenRouter, Ollama, etc.)
//! - Google Gemini (`gemini-2.5-pro`, `gemini-2.5-flash`, `gemini-3-flash-preview`, or any custom model)
//!
//! Works on BOTH native desktop (`ureq` streaming) and browser `wasm32` (`window.fetch` SSE streaming).
//! API keys are persisted separately from chat threads (with `0600` permissions on Unix) and never logged.

use std::collections::HashMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as J};

use rustudio_account::assistant::{
    ApiMessage, ContentBlock, StreamEvent, StreamMetadata, ToolDefinition,
};

use super::compaction::CompactionConfig;
use super::oauth;
use super::providers::{
    self, ApiProtocol, AuthMethod, CustomProviderConfig, ModelConfig,
};
use super::responses::{self, ResponsesInputMessage, ResponsesOutputEvent, ResponsesSseDecoder};
use super::secrets;
use super::thinking::{self, ThinkingCapabilities, ThinkingLevel};

pub type TurnEvent = ResponsesOutputEvent;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AssistantProvider {
    #[default]
    Roblox,
    Anthropic,
    OpenAI,
    Gemini,
}

impl AssistantProvider {
    pub const ALL: [Self; 4] = [Self::Roblox, Self::Anthropic, Self::OpenAI, Self::Gemini];

    pub fn label(self) -> &'static str {
        match self {
            Self::Roblox => "Roblox",
            Self::Anthropic => "Anthropic",
            Self::OpenAI => "OpenAI",
            Self::Gemini => "Gemini",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Roblox => "Roblox Assistant",
            Self::Anthropic => "Anthropic",
            Self::OpenAI => "OpenAI / Compatible",
            Self::Gemini => "Google Gemini",
        }
    }

    pub fn env_var(self) -> Option<&'static str> {
        match self {
            Self::Roblox => None,
            Self::Anthropic => Some("ANTHROPIC_API_KEY"),
            Self::OpenAI => Some("OPENAI_API_KEY"),
            Self::Gemini => Some("GEMINI_API_KEY"),
        }
    }

    pub fn builtin_id(self) -> &'static str {
        match self {
            Self::Roblox => "roblox",
            Self::Anthropic => "anthropic",
            Self::OpenAI => "openai",
            Self::Gemini => "gemini",
        }
    }

    pub fn is_byok(self) -> bool {
        !matches!(self, Self::Roblox)
    }
}

/// One model discovered dynamically from a provider's `/models` endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOption {
    pub id: String,
    pub display_name: String,
    #[serde(default)]
    pub context_window: Option<u64>,
}

/// Best-known context window (tokens) for a provider + model ID when `/models` does not report one.
pub fn known_context_window(provider: AssistantProvider, model: &str) -> u64 {
    let m = model.trim().to_ascii_lowercase();
    let dash = m.replace('.', "-");
    if dash.contains("gpt-6-1-sol")
        || dash.contains("gpt-6-sol")
        || dash.contains("gpt-6-luna")
        || dash.contains("gpt-6-astra")
    {
        return 1_050_000;
    }
    match provider {
        AssistantProvider::Roblox => 128_000,
        AssistantProvider::Anthropic => {
            if m.contains("1m") {
                1_000_000
            } else {
                200_000
            }
        }
        AssistantProvider::Gemini => {
            if m.contains("1.5-pro") {
                2_097_152
            } else {
                1_048_576
            }
        }
        AssistantProvider::OpenAI => {
            if m.contains("gpt-4.1") {
                1_047_576
            } else if m.contains("gpt-5") {
                400_000
            } else if m.starts_with("o1")
                || m.starts_with("o3")
                || m.starts_with("o4")
                || m.contains("/o1")
                || m.contains("/o3")
                || m.contains("/o4")
            {
                200_000
            } else if m.contains("claude") {
                200_000
            } else if m.contains("gemini") {
                1_048_576
            } else if m.contains("deepseek") {
                128_000
            } else if m.contains("gpt-4o") || m.contains("gpt-4-turbo") {
                128_000
            } else if m.contains("qwen") || m.contains("llama-3") || m.contains("mistral") {
                131_072
            } else if m.starts_with("gpt-4") {
                8_192
            } else {
                128_000
            }
        }
    }
}

fn default_v1() -> u32 {
    1
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ByokConfig {
    #[serde(default = "default_v1")]
    pub version: u32,
    pub provider: AssistantProvider,
    // Legacy plaintext key fields: accepted on deserialization ONLY for automatic migration
    // into `secrets.rs` (OS Keychain / Keyring / 0o600 secret store), and NEVER written back.
    #[serde(default, skip_serializing)]
    pub anthropic_api_key: String,
    pub anthropic_model: String,
    #[serde(default, skip_serializing)]
    pub openai_api_key: String,
    pub openai_model: String,
    pub openai_base_url: String,
    #[serde(default, skip_serializing)]
    pub gemini_api_key: String,
    pub gemini_model: String,

    // Schema v2 fields
    pub providers: Vec<CustomProviderConfig>,
    pub active_provider_id: Option<String>,
    pub active_model_id: Option<String>,
    pub default_thinking: ThinkingLevel,
    pub compaction: CompactionConfig,
}

impl Default for ByokConfig {
    fn default() -> Self {
        Self {
            version: 2,
            provider: AssistantProvider::Roblox,
            anthropic_api_key: String::new(),
            anthropic_model: String::new(),
            openai_api_key: String::new(),
            openai_model: String::new(),
            openai_base_url: "https://api.openai.com/v1".into(),
            gemini_api_key: String::new(),
            gemini_model: String::new(),
            providers: providers::default_providers(),
            active_provider_id: None,
            active_model_id: None,
            default_thinking: ThinkingLevel::Medium,
            compaction: CompactionConfig::default(),
        }
    }
}

impl ByokConfig {
    /// Migrates v1 plaintext keys into OS secret storage and normalizes v2 provider list.
    /// Returns `true` if any migration change was performed and config should be re-saved.
    pub fn migrate_and_normalize(&mut self) -> bool {
        let mut changed = false;

        let legacy_pairs = [
            ("anthropic", std::mem::take(&mut self.anthropic_api_key)),
            ("openai", std::mem::take(&mut self.openai_api_key)),
            ("gemini", std::mem::take(&mut self.gemini_api_key)),
        ];
        for (pid, key) in legacy_pairs {
            let trimmed = key.trim();
            if !trimmed.is_empty() {
                if secrets::get_provider_key(pid).is_none() {
                    let _ = secrets::set_provider_key(pid, trimmed);
                }
                changed = true;
            }
        }

        for def in providers::default_providers() {
            if !self.providers.iter().any(|p| p.id == def.id) {
                self.providers.push(def);
                changed = true;
            }
        }

        if self.version < 2 {
            changed = true;
            let oai_base = self.openai_base_url.trim();
            if !oai_base.is_empty() {
                if let Some(p) = self.providers.iter_mut().find(|p| p.id == "openai") {
                    let stripped = providers::strip_v1_suffix(oai_base);
                    if !stripped.is_empty() {
                        p.base_url = stripped;
                        p.append_v1 = oai_base.trim_end_matches('/').ends_with("/v1")
                            || oai_base.trim_end_matches('/').ends_with("/V1")
                            || !oai_base.contains("/v");
                    }
                    if !self.openai_model.trim().is_empty() && p.default_model_id.is_empty() {
                        p.default_model_id = self.openai_model.trim().to_string();
                    }
                }
            }
            if !self.anthropic_model.trim().is_empty() {
                if let Some(p) = self.providers.iter_mut().find(|p| p.id == "anthropic") {
                    if p.default_model_id.is_empty() {
                        p.default_model_id = self.anthropic_model.trim().to_string();
                    }
                }
            }
            if !self.gemini_model.trim().is_empty() {
                if let Some(p) = self.providers.iter_mut().find(|p| p.id == "gemini") {
                    if p.default_model_id.is_empty() {
                        p.default_model_id = self.gemini_model.trim().to_string();
                    }
                }
            }
            if self.provider != AssistantProvider::Roblox && self.active_provider_id.is_none() {
                self.active_provider_id = Some(self.provider.builtin_id().into());
                let m = match self.provider {
                    AssistantProvider::Anthropic => self.anthropic_model.trim().to_string(),
                    AssistantProvider::OpenAI => self.openai_model.trim().to_string(),
                    AssistantProvider::Gemini => self.gemini_model.trim().to_string(),
                    AssistantProvider::Roblox => String::new(),
                };
                if !m.is_empty() {
                    self.active_model_id = Some(m);
                }
            }
            self.version = 2;
        }

        // Normalize compaction settings
        let norm_comp = self.compaction.clone().normalized();
        if norm_comp != self.compaction {
            self.compaction = norm_comp;
            changed = true;
        }

        // Ensure custom providers have unique, normalized IDs
        for p in &mut self.providers {
            if p.default_model_id.is_empty() {
                if let Some(first) = p.models.first() {
                    p.default_model_id = first.id.clone();
                }
            }
        }

        changed
    }

    pub fn from_json_with_migration(raw: &str) -> (Self, bool) {
        let mut cfg: Self = serde_json::from_str(raw).unwrap_or_default();
        let migrated = cfg.migrate_and_normalize();
        (cfg, migrated)
    }

    pub fn is_roblox_active(&self) -> bool {
        match self.active_provider_id.as_deref() {
            Some("roblox") => true,
            Some(id) if !id.trim().is_empty() => false,
            _ => !self.provider.is_byok(),
        }
    }

    pub fn effective_active_provider_id(&self) -> Option<&str> {
        if let Some(id) = self.active_provider_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if id == "roblox" {
                None
            } else {
                Some(id)
            }
        } else if self.provider.is_byok() {
            Some(self.provider.builtin_id())
        } else {
            None
        }
    }

    pub fn find_provider(&self, id: &str) -> Option<&CustomProviderConfig> {
        let target = id.trim();
        self.providers.iter().find(|p| p.id == target)
    }

    pub fn find_provider_mut(&mut self, id: &str) -> Option<&mut CustomProviderConfig> {
        let target = id.trim();
        self.providers.iter_mut().find(|p| p.id == target)
    }

    pub fn active_provider_cfg(&self) -> Option<&CustomProviderConfig> {
        let pid = self.effective_active_provider_id()?;
        self.find_provider(pid)
    }

    pub fn resolve_provider_and_model(
        &self,
        override_provider_id: Option<&str>,
        override_model_id: Option<&str>,
    ) -> Option<(CustomProviderConfig, String)> {
        if override_provider_id == Some("roblox") {
            return None;
        }
        let pid = override_provider_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| self.effective_active_provider_id())?;
        let p = self.find_provider(pid)?.clone();
        let model = override_model_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                if self.effective_active_provider_id() == Some(pid) {
                    self.active_model_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                } else {
                    None
                }
            })
            .or_else(|| {
                let dm = p.default_model_id.trim();
                (!dm.is_empty()).then(|| dm.to_string())
            })
            .or_else(|| p.models.first().map(|m| m.id.clone()))
            .or_else(|| {
                let legacy = match pid {
                    "anthropic" => self.anthropic_model.trim(),
                    "openai" => self.openai_model.trim(),
                    "gemini" => self.gemini_model.trim(),
                    _ => "",
                };
                (!legacy.is_empty()).then(|| legacy.to_string())
            })
            .unwrap_or_default();
        Some((p, model))
    }

    pub fn select_active(&mut self, provider_id: Option<&str>, model_id: Option<&str>) {
        match provider_id.map(str::trim).filter(|s| !s.is_empty() && *s != "roblox") {
            None => {
                self.provider = AssistantProvider::Roblox;
                self.active_provider_id = None;
                self.active_model_id = None;
            }
            Some(pid) => {
                self.active_provider_id = Some(pid.to_string());
                self.provider = match pid {
                    "anthropic" => AssistantProvider::Anthropic,
                    "gemini" => AssistantProvider::Gemini,
                    _ => match self.find_provider(pid).map(|p| p.protocol) {
                        Some(ApiProtocol::AnthropicMessages) => AssistantProvider::Anthropic,
                        Some(ApiProtocol::Gemini) => AssistantProvider::Gemini,
                        _ => AssistantProvider::OpenAI,
                    },
                };
                if let Some(mid) = model_id.map(str::trim).filter(|s| !s.is_empty()) {
                    self.active_model_id = Some(mid.to_string());
                    if let Some(p) = self.find_provider_mut(pid) {
                        p.default_model_id = mid.to_string();
                    }
                    match pid {
                        "anthropic" => self.anthropic_model = mid.to_string(),
                        "openai" => self.openai_model = mid.to_string(),
                        "gemini" => self.gemini_model = mid.to_string(),
                        _ => {}
                    }
                } else {
                    self.active_model_id = self
                        .find_provider(pid)
                        .map(|p| p.default_model_id.clone())
                        .filter(|s| !s.is_empty());
                }
            }
        }
    }

    pub fn upsert_provider(&mut self, cfg: CustomProviderConfig) {
        if let Some(existing) = self.providers.iter_mut().find(|p| p.id == cfg.id) {
            *existing = cfg;
        } else {
            self.providers.push(cfg);
        }
    }

    pub fn remove_custom_provider(&mut self, id: &str) -> bool {
        let is_builtin = self
            .providers
            .iter()
            .find(|p| p.id == id)
            .is_none_or(|p| p.builtin);
        if is_builtin {
            return false;
        }
        let before = self.providers.len();
        self.providers.retain(|p| p.id != id);
        if self.active_provider_id.as_deref() == Some(id) {
            self.select_active(None, None);
        }
        let _ = secrets::delete_provider_key(id);
        self.providers.len() != before
    }

    pub fn merge_discovered_models(&mut self, provider_id: &str, discovered: Vec<ModelConfig>) {
        if let Some(p) = self.find_provider_mut(provider_id) {
            p.models = providers::merge_discovered_models(&p.models, discovered);
            if p.default_model_id.trim().is_empty() {
                if let Some(first) = p.models.first() {
                    p.default_model_id = first.id.clone();
                }
            }
        }
    }

    pub fn effective_active_model_id(&self) -> String {
        if let Some((_, m)) = self.resolve_provider_and_model(None, None) {
            if !m.is_empty() {
                return m;
            }
        }
        self.active_model().to_string()
    }

    pub fn active_model_config(&self) -> ModelConfig {
        if let Some((p, m)) = self.resolve_provider_and_model(None, None) {
            p.effective_model_config(&m)
        } else {
            ModelConfig {
                id: "auto".into(),
                display_name: "Roblox Auto".into(),
                context_window: 128_000,
                max_output_tokens: 16_384,
                ..Default::default()
            }
        }
    }

    pub fn active_thinking_capabilities(&self) -> ThinkingCapabilities {
        if let Some((p, m)) = self.resolve_provider_and_model(None, None) {
            p.thinking_capabilities(&m)
        } else {
            ThinkingCapabilities::none()
        }
    }

    pub fn active_model(&self) -> &str {
        if let Some(id) = self.active_provider_id.as_deref().filter(|s| *s != "roblox") {
            if let Some(m) = self.active_model_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                return m;
            }
            if let Some(p) = self.find_provider(id) {
                if !p.default_model_id.trim().is_empty() {
                    return p.default_model_id.trim();
                }
            }
        }
        match self.provider {
            AssistantProvider::Roblox => "auto",
            AssistantProvider::Anthropic => self.anthropic_model.trim(),
            AssistantProvider::OpenAI => self.openai_model.trim(),
            AssistantProvider::Gemini => self.gemini_model.trim(),
        }
    }

    pub fn model_for(&self, provider: AssistantProvider) -> &str {
        match provider {
            AssistantProvider::Roblox => "auto",
            AssistantProvider::Anthropic => {
                if !self.anthropic_model.trim().is_empty() {
                    self.anthropic_model.trim()
                } else {
                    self.find_provider("anthropic")
                        .map(|p| p.default_model_id.trim())
                        .unwrap_or("")
                }
            }
            AssistantProvider::OpenAI => {
                if !self.openai_model.trim().is_empty() {
                    self.openai_model.trim()
                } else {
                    self.find_provider("openai")
                        .map(|p| p.default_model_id.trim())
                        .unwrap_or("")
                }
            }
            AssistantProvider::Gemini => {
                if !self.gemini_model.trim().is_empty() {
                    self.gemini_model.trim()
                } else {
                    self.find_provider("gemini")
                        .map(|p| p.default_model_id.trim())
                        .unwrap_or("")
                }
            }
        }
    }

    pub fn set_model_for(&mut self, provider: AssistantProvider, model: String) {
        let id = provider.builtin_id();
        if let Some(p) = self.find_provider_mut(id) {
            p.default_model_id = model.clone();
        }
        if self.effective_active_provider_id() == Some(id) {
            self.active_model_id = Some(model.clone());
        }
        match provider {
            AssistantProvider::Roblox => {}
            AssistantProvider::Anthropic => self.anthropic_model = model,
            AssistantProvider::OpenAI => self.openai_model = model,
            AssistantProvider::Gemini => self.gemini_model = model,
        }
    }

    /// Whether `provider` has a configured key (or local OpenAI-compatible URL).
    pub fn has_credentials_for(&self, provider: AssistantProvider) -> bool {
        match provider {
            AssistantProvider::Roblox => false,
            AssistantProvider::OpenAI => {
                if self.effective_api_key(AssistantProvider::OpenAI).is_some() {
                    return true;
                }
                let base = self.openai_base_url.trim().to_ascii_lowercase();
                secrets::is_loopback_url(&base)
            }
            other => self.effective_api_key(other).is_some(),
        }
    }

    /// Stable fingerprint of a provider's credentials + endpoint, used to detect key edits.
    pub fn credential_fingerprint(&self, provider: AssistantProvider) -> String {
        self.credential_fingerprint_for(provider.builtin_id())
    }

    pub fn credential_fingerprint_for(&self, provider_id: &str) -> String {
        if let Some(p) = self.find_provider(provider_id) {
            let auth_part = match &p.auth_method {
                AuthMethod::OpenAiChatGptOAuth => oauth::load_openai_session()
                    .map(|s| format!("oauth:{}", s.expires_at_epoch_secs))
                    .unwrap_or_else(|| "oauth:none".into()),
                _ => {
                    let key = p.effective_api_key().unwrap_or_default();
                    let tail: String = key.chars().rev().take(6).collect();
                    format!("key:{}:{tail}", key.len())
                }
            };
            return format!(
                "{}|{}|{:?}|{}",
                p.base_url.trim(),
                p.append_v1,
                p.protocol,
                auth_part
            );
        }
        String::new()
    }

    /// Returns the effective API key for `provider` (OS secret store -> legacy in-memory -> env var).
    pub fn effective_api_key(&self, provider: AssistantProvider) -> Option<String> {
        if provider == AssistantProvider::Roblox {
            return None;
        }
        if let Some(k) = secrets::get_provider_key(provider.builtin_id()) {
            return Some(k);
        }
        let saved = match provider {
            AssistantProvider::Roblox => "",
            AssistantProvider::Anthropic => self.anthropic_api_key.trim(),
            AssistantProvider::OpenAI => self.openai_api_key.trim(),
            AssistantProvider::Gemini => self.gemini_api_key.trim(),
        };
        if !saved.is_empty() {
            return Some(saved.to_string());
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(var) = provider.env_var() {
            if let Ok(val) = std::env::var(var) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
        None
    }

    pub fn has_env_key(&self, provider: AssistantProvider) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(var) = provider.env_var() {
            return std::env::var(var).is_ok_and(|v| !v.trim().is_empty());
        }
        let _ = provider;
        false
    }

    /// Whether the active BYOK/OAuth provider has credentials and a selected model.
    pub fn is_byok_ready(&self) -> bool {
        self.is_active_ready(oauth::load_openai_session().is_some())
    }

    pub fn is_active_ready(&self, oauth_signed_in: bool) -> bool {
        if let Some((p, m)) = self.resolve_provider_and_model(None, None) {
            return p.enabled && p.has_credentials(oauth_signed_in) && !m.trim().is_empty();
        }
        false
    }

    pub fn short_pill_label(&self) -> String {
        if self.is_roblox_active() {
            return "Roblox".into();
        }
        let (p_label, m) = match self.resolve_provider_and_model(None, None) {
            Some((p, m)) => (p.effective_display_name().to_string(), m),
            None => (self.provider.label().to_string(), self.active_model().to_string()),
        };
        if m.trim().is_empty() {
            return format!("Select {p_label} model");
        }
        let tail = m.rsplit('/').next().unwrap_or(m.trim());
        if tail.chars().count() > 24 {
            let mut s: String = tail.chars().take(23).collect();
            s.push('…');
            s
        } else {
            tail.to_string()
        }
    }

    pub fn load() -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(p) = config_path() else {
                return Self::default();
            };
            let Ok(raw) = std::fs::read_to_string(&p) else {
                return Self::default();
            };
            let (cfg, migrated) = Self::from_json_with_migration(&raw);
            if migrated {
                cfg.save();
            }
            cfg
        }
        #[cfg(target_arch = "wasm32")]
        {
            let Some(raw) = rustudio_account::store::load_str("rustudio_assistant_byok_v1") else {
                return Self::default();
            };
            let (cfg, migrated) = Self::from_json_with_migration(&raw);
            if migrated {
                cfg.save();
            }
            cfg
        }
    }

    pub fn save(&self) {
        let mut copy = self.clone();
        copy.version = 2;
        copy.anthropic_api_key.clear();
        copy.openai_api_key.clear();
        copy.gemini_api_key.clear();
        let Ok(json_str) = serde_json::to_string_pretty(&copy) else {
            return;
        };
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(p) = config_path() else { return };
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if std::fs::write(&p, json_str).is_ok() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
                }
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            rustudio_account::store::save_str("rustudio_assistant_byok_v1", &json_str);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn config_path() -> Option<std::path::PathBuf> {
    dirs::config_dir().map(|d| d.join("rustudio").join("assistant_byok.json"))
}

/// Builds a concise, high-signal system prompt for BYOK models with full Rustudio MCP access.
pub fn build_byok_system_prompt(plan_mode: bool) -> String {
    let mode_guidance = if plan_mode {
        "You are currently in PLAN mode (read-only). Inspect the place thoroughly using read tools, ask clarifying questions with `ask_questions` if needed, and present a clear implementation plan using `finalize_plan` (and `update_plan`). Do not attempt mutating actions."
    } else {
        "You are in AGENT mode with FULL Rustudio MCP tool access. You can inspect the DataModel, read/grep/edit scripts (`multi_edit` or `set_source`), create/modify/clone/move/delete instances (`create_instance`, `set_properties`, `clone_instance`, `move_instance`, `delete_instances`), run Luau in Edit/Server/Client (`run_luau`), start/stop Play & Run sessions (`play`, `stop`), move the camera (`set_camera`), capture viewport screenshots (`screenshot`), read Output logs (`read_output`), run live MicroProfiler captures (`capture_profile`), manage Team Create drafts, and (when signed in to Roblox) search/insert Creator Store assets (`search_asset`, `insert_asset`)."
    };
    format!(
        "You are an expert Roblox game development AI assistant embedded inside Rustudio (a native Roblox Studio editor).\n\
         {mode_guidance}\n\n\
         Guidelines:\n\
         - Always inspect the place before making assumptions about existing instances or scripts.\n\
         - Prefer `multi_edit` for surgical edits to existing scripts, and `set_properties` / `create_instance` / `run_luau` for 3D scene edits.\n\
         - Use Luau best practices (strict types where helpful, `task.wait`/`task.spawn`, proper client/server separation, `ReplicatedStorage` RemoteEvents/RemoteFunctions).\n\
         - After making visual or gameplay changes, you can verify with `screenshot`, `play`, and `read_output`.\n\
         - Keep responses clear, concise, and grounded in what you actually observed from tool outputs."
    )
}

// ---------------------------------------------------------------------------
// Provider Request Builders
// ---------------------------------------------------------------------------

pub struct PreparedRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub model_name: String,
    pub protocol: ApiProtocol,
    pub base_url: String,
    pub streaming: bool,
    pub include_thinking: bool,
    pub secrets_to_redact: Vec<String>,
}

fn validate_single_custom_auth_header(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || !trimmed.bytes().all(|b| {
            matches!(
                b,
                b'!' | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
                    | b'0'..=b'9'
                    | b'A'..=b'Z'
                    | b'a'..=b'z'
            )
        })
    {
        return Err(format!("Invalid auth header name '{trimmed}'."));
    }
    Ok(trimmed.to_string())
}

fn build_auth_and_custom_headers(
    provider: &CustomProviderConfig,
    request_url: &str,
    legacy_key_override: Option<&str>,
) -> Result<(Vec<(String, String)>, Vec<String>), String> {
    let validated_base = secrets::validate_base_url(&provider.base_url)?;
    if !secrets::credential_host_matches(&validated_base, request_url) {
        return Err("Refusing request: resolved URL origin does not match configured base URL.".into());
    }
    let validated_custom = secrets::validate_custom_headers(&provider.custom_headers)?;

    let mut headers = vec![("Content-Type".into(), "application/json".into())];
    let mut secrets_to_redact = Vec::new();

    let key_opt = provider
        .effective_api_key()
        .or_else(|| legacy_key_override.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string));

    match &provider.auth_method {
        AuthMethod::OpenAiChatGptOAuth => {
            let sess = oauth::ensure_valid_access_token()?;
            headers.push(("Authorization".into(), format!("Bearer {}", sess.access_token)));
            secrets_to_redact.push(sess.access_token);
            if let Some(rt) = sess.refresh_token {
                secrets_to_redact.push(rt);
            }
            if let Some(id) = sess.id_token {
                secrets_to_redact.push(id);
            }
        }
        AuthMethod::BearerApiKey => {
            if let Some(k) = key_opt {
                headers.push(("Authorization".into(), format!("Bearer {k}")));
                secrets_to_redact.push(k);
            } else if !secrets::is_loopback_url(&validated_base) {
                return Err(format!(
                    "Missing API key for '{}'. Open AI Settings -> Providers to add it.",
                    provider.effective_display_name()
                ));
            }
        }
        AuthMethod::AnthropicApiKey => {
            let k = key_opt.ok_or_else(|| {
                format!(
                    "Missing Anthropic API key for '{}'. Open AI Settings -> Providers to add it.",
                    provider.effective_display_name()
                )
            })?;
            headers.push(("x-api-key".into(), k.clone()));
            headers.push(("anthropic-version".into(), "2023-06-01".into()));
            #[cfg(target_arch = "wasm32")]
            headers.push(("anthropic-dangerous-direct-browser-access".into(), "true".into()));
            secrets_to_redact.push(k);
        }
        AuthMethod::GeminiApiKey => {
            let k = key_opt.ok_or_else(|| {
                format!(
                    "Missing Gemini API key for '{}'. Open AI Settings -> Providers to add it.",
                    provider.effective_display_name()
                )
            })?;
            headers.push(("x-goog-api-key".into(), k.clone()));
            secrets_to_redact.push(k);
        }
        AuthMethod::CustomHeader(hdr_name) => {
            let clean_hdr = validate_single_custom_auth_header(hdr_name)?;
            let k = key_opt.ok_or_else(|| {
                format!(
                    "Missing credential for custom header '{}' on '{}'.",
                    clean_hdr,
                    provider.effective_display_name()
                )
            })?;
            headers.push((clean_hdr, k.clone()));
            secrets_to_redact.push(k);
        }
        AuthMethod::None => {}
    }

    for (k, v) in validated_custom {
        if v.len() >= 8 {
            secrets_to_redact.push(v.clone());
        }
        headers.push((k, v));
    }

    Ok((headers, secrets_to_redact))
}

pub fn prepare_request_for_provider(
    provider: &CustomProviderConfig,
    model_id: &str,
    system: &str,
    messages: &[ResponsesInputMessage],
    tools: &[ToolDefinition],
    requested_thinking: ThinkingLevel,
    legacy_key_override: Option<&str>,
) -> Result<PreparedRequest, String> {
    let model_id = model_id.trim();
    if model_id.is_empty() {
        return Err(format!(
            "No model selected for '{}'.",
            provider.effective_display_name()
        ));
    }

    let model_cfg = provider.effective_model_config(model_id);
    let caps = provider.thinking_capabilities(model_id);
    let resolved_thinking = thinking::resolve_thinking_level(requested_thinking, &caps);
    let include_thinking = resolved_thinking.is_some_and(ThinkingLevel::is_active);
    let streaming = model_cfg.supports_streaming;

    let mut url = provider.generation_url(model_id);
    if provider.protocol == ApiProtocol::Gemini && !streaming {
        url = url.replace(":streamGenerateContent?alt=sse", ":generateContent");
    }

    let (headers, secrets_to_redact) =
        build_auth_and_custom_headers(provider, &url, legacy_key_override)?;

    let body = match provider.protocol {
        ApiProtocol::OpenAiResponses => {
            let effective_tools: &[ToolDefinition] =
                if model_cfg.supports_tools { tools } else { &[] };
            let mut b = responses::build_responses_request(
                provider,
                &model_cfg,
                system,
                messages,
                effective_tools,
                requested_thinking,
                None,
            );
            if !streaming {
                b["stream"] = json!(false);
            }
            b
        }
        ApiProtocol::OpenAiChatCompletions => {
            let api_msgs: Vec<ApiMessage> = messages
                .iter()
                .map(|m| ApiMessage {
                    role: m.role.clone(),
                    content: m.content.clone(),
                })
                .collect();
            let effective_tools: &[ToolDefinition] =
                if model_cfg.supports_tools { tools } else { &[] };
            let mut b = build_openai_body(model_id, system, &api_msgs, effective_tools);
            thinking::apply_openai_chat_thinking(&mut b, &provider.base_url, resolved_thinking, &caps);
            if !streaming {
                b["stream"] = json!(false);
                if let Some(obj) = b.as_object_mut() {
                    obj.remove("stream_options");
                }
            }
            b
        }
        ApiProtocol::AnthropicMessages => {
            let api_msgs: Vec<ApiMessage> = messages
                .iter()
                .map(|m| ApiMessage {
                    role: m.role.clone(),
                    content: m.content.clone(),
                })
                .collect();
            let effective_tools: &[ToolDefinition] =
                if model_cfg.supports_tools { tools } else { &[] };
            let max_tokens = model_cfg.max_output_tokens.max(8_192);
            let mut b = build_anthropic_body(model_id, system, &api_msgs, effective_tools);
            b["max_tokens"] = json!(max_tokens);
            if !streaming {
                b["stream"] = json!(false);
            }
            thinking::apply_anthropic_thinking(&mut b, model_id, resolved_thinking, max_tokens);
            b
        }
        ApiProtocol::Gemini => {
            let api_msgs: Vec<ApiMessage> = messages
                .iter()
                .map(|m| ApiMessage {
                    role: m.role.clone(),
                    content: m.content.clone(),
                })
                .collect();
            let effective_tools: &[ToolDefinition] =
                if model_cfg.supports_tools { tools } else { &[] };
            let mut b = build_gemini_body(system, &api_msgs, effective_tools);
            thinking::apply_gemini_thinking(&mut b, model_id, resolved_thinking);
            b
        }
    };

    Ok(PreparedRequest {
        url,
        headers,
        body: serde_json::to_vec(&body).map_err(|e| e.to_string())?,
        model_name: model_id.to_string(),
        protocol: provider.protocol,
        base_url: provider.base_url.clone(),
        streaming,
        include_thinking,
        secrets_to_redact,
    })
}

fn prepare_request(
    cfg: &ByokConfig,
    system: &str,
    messages: &[ApiMessage],
    tools: &[ToolDefinition],
) -> Result<PreparedRequest, String> {
    let Some((provider, model_id)) = cfg.resolve_provider_and_model(None, None) else {
        return Err("BYOK request called with Roblox provider".into());
    };
    let legacy_key = match provider.id.as_str() {
        "anthropic" => (!cfg.anthropic_api_key.trim().is_empty()).then_some(cfg.anthropic_api_key.as_str()),
        "openai" => (!cfg.openai_api_key.trim().is_empty()).then_some(cfg.openai_api_key.as_str()),
        "gemini" => (!cfg.gemini_api_key.trim().is_empty()).then_some(cfg.gemini_api_key.as_str()),
        _ => None,
    };
    let r_msgs: Vec<ResponsesInputMessage> = messages.iter().map(Into::into).collect();
    prepare_request_for_provider(
        &provider,
        &model_id,
        system,
        &r_msgs,
        tools,
        cfg.default_thinking,
        legacy_key,
    )
}

fn build_anthropic_body(
    model: &str,
    system: &str,
    messages: &[ApiMessage],
    tools: &[ToolDefinition],
) -> J {
    let mut api_msgs: Vec<J> = Vec::new();
    for msg in messages {
        let mut content: Vec<J> = Vec::new();
        for blk in &msg.content {
            match blk {
                ContentBlock::Text { text } => {
                    if !text.is_empty() {
                        content.push(json!({ "type": "text", "text": text }));
                    }
                }
                ContentBlock::Thinking { thinking, signature } => {
                    if !thinking.is_empty() && !signature.is_empty() {
                        content.push(json!({
                            "type": "thinking",
                            "thinking": thinking,
                            "signature": signature
                        }));
                    }
                }
                ContentBlock::ToolUse { id, name, input, .. } => {
                    content.push(json!({
                        "type": "tool_use",
                        "id": id,
                        "name": name,
                        "input": input
                    }));
                }
                ContentBlock::ToolResult {
                    id,
                    content: items,
                    is_error,
                    ..
                } => {
                    let mut tr_blocks = Vec::new();
                    for item in items {
                        if item.get("type").and_then(|v| v.as_str()) == Some("image") {
                            if let Some(data) = item.get("data").and_then(|v| v.as_str()) {
                                let mime = item
                                    .get("mimeType")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("image/jpeg");
                                tr_blocks.push(json!({
                                    "type": "image",
                                    "source": {
                                        "type": "base64",
                                        "media_type": mime,
                                        "data": data
                                    }
                                }));
                            }
                        } else if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                            tr_blocks.push(json!({ "type": "text", "text": t }));
                        }
                    }
                    if tr_blocks.is_empty() {
                        tr_blocks.push(json!({ "type": "text", "text": "OK" }));
                    }
                    content.push(json!({
                        "type": "tool_result",
                        "tool_use_id": id,
                        "content": tr_blocks,
                        "is_error": is_error.unwrap_or(false)
                    }));
                }
                ContentBlock::Image { mime_type, data } => {
                    content.push(json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": mime_type,
                            "data": data
                        }
                    }));
                }
            }
        }
        if !content.is_empty() {
            api_msgs.push(json!({ "role": msg.role, "content": content }));
        }
    }

    let api_tools: Vec<J> = tools
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "input_schema": t.input_schema
            })
        })
        .collect();

    let mut body = json!({
        "model": model,
        "max_tokens": 8192,
        "stream": true,
        "system": system,
        "messages": api_msgs,
    });
    if !api_tools.is_empty() {
        body["tools"] = json!(api_tools);
    }
    body
}

fn build_openai_body(
    model: &str,
    system: &str,
    messages: &[ApiMessage],
    tools: &[ToolDefinition],
) -> J {
    let mut api_msgs: Vec<J> = Vec::new();
    if !system.trim().is_empty() {
        api_msgs.push(json!({ "role": "system", "content": system }));
    }

    for msg in messages {
        if msg.role == "assistant" {
            let mut text_parts = Vec::new();
            let mut tool_calls = Vec::new();
            for blk in &msg.content {
                match blk {
                    ContentBlock::Text { text } if !text.is_empty() => text_parts.push(text.as_str()),
                    ContentBlock::ToolUse { id, name, input, .. } => {
                        let args_str = serde_json::to_string(input).unwrap_or_else(|_| "{}".into());
                        tool_calls.push(json!({
                            "id": id,
                            "type": "function",
                            "function": { "name": name, "arguments": args_str }
                        }));
                    }
                    _ => {}
                }
            }
            let mut m = json!({ "role": "assistant" });
            let joined = text_parts.join("\n");
            if !joined.is_empty() {
                m["content"] = json!(joined);
            } else if !tool_calls.is_empty() {
                m["content"] = J::Null;
            }
            if !tool_calls.is_empty() {
                m["tool_calls"] = json!(tool_calls);
            }
            if m.get("content").is_some() || m.get("tool_calls").is_some() {
                api_msgs.push(m);
            }
        } else {
            let mut user_parts: Vec<J> = Vec::new();
            let mut tool_msgs: Vec<J> = Vec::new();
            let mut followup_images: Vec<J> = Vec::new();
            for blk in &msg.content {
                match blk {
                    ContentBlock::Text { text } if !text.is_empty() => {
                        user_parts.push(json!({ "type": "text", "text": text }));
                    }
                    ContentBlock::Image { mime_type, data } => {
                        user_parts.push(json!({
                            "type": "image_url",
                            "image_url": { "url": format!("data:{mime_type};base64,{data}") }
                        }));
                    }
                    ContentBlock::ToolResult { id, content, .. } => {
                        let mut text_lines = Vec::new();
                        for item in content {
                            match item.get("type").and_then(|v| v.as_str()) {
                                Some("text") => {
                                    if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                                        text_lines.push(t.to_string());
                                    }
                                }
                                Some("image") => {
                                    if let Some(data) = item.get("data").and_then(|v| v.as_str()) {
                                        let mime = item
                                            .get("mimeType")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("image/jpeg");
                                        followup_images.push(json!({
                                            "type": "image_url",
                                            "image_url": { "url": format!("data:{mime};base64,{data}") }
                                        }));
                                        text_lines.push("[Viewport screenshot attached in following image]".into());
                                    }
                                }
                                _ => {}
                            }
                        }
                        let joined = if text_lines.is_empty() {
                            "OK".into()
                        } else {
                            text_lines.join("\n")
                        };
                        tool_msgs.push(json!({
                            "role": "tool",
                            "tool_call_id": id,
                            "content": joined
                        }));
                    }
                    _ => {}
                }
            }
            api_msgs.extend(tool_msgs);
            if !followup_images.is_empty() {
                let mut parts = vec![json!({
                    "type": "text",
                    "text": "Here is the captured viewport screenshot from the tool call above:"
                })];
                parts.extend(followup_images);
                api_msgs.push(json!({ "role": "user", "content": parts }));
            }
            if !user_parts.is_empty() {
                if user_parts.len() == 1 && user_parts[0].get("type").and_then(|v| v.as_str()) == Some("text") {
                    api_msgs.push(json!({
                        "role": "user",
                        "content": user_parts[0]["text"]
                    }));
                } else {
                    api_msgs.push(json!({ "role": "user", "content": user_parts }));
                }
            }
        }
    }

    let api_tools: Vec<J> = tools
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "function": {
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.input_schema
                }
            })
        })
        .collect();

    let mut body = json!({
        "model": model,
        "stream": true,
        "stream_options": { "include_usage": true },
        "messages": api_msgs,
    });
    if !api_tools.is_empty() {
        body["tools"] = json!(api_tools);
    }
    body
}

fn build_gemini_body(system: &str, messages: &[ApiMessage], tools: &[ToolDefinition]) -> J {
    let mut contents: Vec<J> = Vec::new();
    for msg in messages {
        let role = if msg.role == "assistant" { "model" } else { "user" };
        let mut parts: Vec<J> = Vec::new();
        for blk in &msg.content {
            match blk {
                ContentBlock::Text { text } if !text.is_empty() => {
                    parts.push(json!({ "text": text }));
                }
                ContentBlock::Image { mime_type, data } => {
                    parts.push(json!({
                        "inlineData": { "mimeType": mime_type, "data": data }
                    }));
                }
                ContentBlock::ToolUse {
                    name,
                    input,
                    thought_signature,
                    ..
                } => {
                    let mut p = json!({
                        "functionCall": { "name": name, "args": input }
                    });
                    if let Some(sig) = thought_signature {
                        if !sig.is_empty() {
                            p["thoughtSignature"] = json!(sig);
                        }
                    }
                    parts.push(p);
                }
                ContentBlock::ToolResult { name, content, .. } => {
                    let mut text_parts = Vec::new();
                    let mut extra_imgs = Vec::new();
                    for item in content {
                        match item.get("type").and_then(|v| v.as_str()) {
                            Some("text") => {
                                if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                                    text_parts.push(t.to_string());
                                }
                            }
                            Some("image") => {
                                if let Some(data) = item.get("data").and_then(|v| v.as_str()) {
                                    let mime = item
                                        .get("mimeType")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("image/jpeg");
                                    extra_imgs.push(json!({
                                        "inlineData": { "mimeType": mime, "data": data }
                                    }));
                                }
                            }
                            _ => {}
                        }
                    }
                    let joined = if text_parts.is_empty() {
                        "OK".into()
                    } else {
                        text_parts.join("\n")
                    };
                    parts.push(json!({
                        "functionResponse": {
                            "name": name,
                            "response": { "result": joined }
                        }
                    }));
                    parts.extend(extra_imgs);
                }
                _ => {}
            }
        }
        if !parts.is_empty() {
            contents.push(json!({ "role": role, "parts": parts }));
        }
    }

    let mut body = json!({ "contents": contents });
    if !system.trim().is_empty() {
        body["systemInstruction"] = json!({ "parts": [{ "text": system }] });
    }
    if !tools.is_empty() {
        let decls: Vec<J> = tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "parameters": sanitize_gemini_schema(&t.input_schema)
                })
            })
            .collect();
        body["tools"] = json!([{ "functionDeclarations": decls }]);
    }
    body
}

/// Normalizes JSON Schema for Gemini's strict OpenAPI 3.0 subset (no `oneOf`, no type arrays).
pub fn sanitize_gemini_schema(v: &J) -> J {
    match v {
        J::Object(map) => {
            if let Some(one_of) = map.get("oneOf").and_then(|x| x.as_array()) {
                if let Some(first) = one_of.first() {
                    return sanitize_gemini_schema(first);
                }
            }
            let mut out = serde_json::Map::new();
            for (k, val) in map {
                if matches!(
                    k.as_str(),
                    "additionalProperties" | "$schema" | "minimum" | "maximum" | "oneOf" | "anyOf"
                ) {
                    continue;
                }
                if k == "type" {
                    if let Some(arr) = val.as_array() {
                        let first = arr
                            .iter()
                            .filter_map(|x| x.as_str())
                            .find(|s| *s != "null")
                            .unwrap_or("string");
                        out.insert("type".into(), json!(first));
                        continue;
                    }
                }
                if k == "properties" {
                    if let Some(pm) = val.as_object() {
                        let mut clean_props = serde_json::Map::new();
                        for (pk, pv) in pm {
                            clean_props.insert(pk.clone(), sanitize_gemini_schema(pv));
                        }
                        out.insert(k.clone(), J::Object(clean_props));
                        continue;
                    }
                }
                if k == "items" {
                    out.insert(k.clone(), sanitize_gemini_schema(val));
                    continue;
                }
                out.insert(k.clone(), val.clone());
            }
            if !out.contains_key("type") && out.contains_key("enum") {
                out.insert("type".into(), json!("string"));
            }
            J::Object(out)
        }
        other => other.clone(),
    }
}

// ---------------------------------------------------------------------------
// Incremental SSE -> StreamEvent Parsers (shared by native & wasm32)
// ---------------------------------------------------------------------------

pub struct SseDecoder {
    provider: AssistantProvider,
    model_name: String,
    started: bool,
    // OpenAI / Gemini tracking
    text_open: bool,
    thinking_open: bool,
    openai_tools: HashMap<usize, usize>, // tool index -> content_id
    gemini_next_cid: usize,
    saw_tool_call: bool,
    finished: bool,
    line_buf: String,
}

impl SseDecoder {
    pub fn new(provider: AssistantProvider, model_name: String) -> Self {
        Self {
            provider,
            model_name,
            started: false,
            text_open: false,
            thinking_open: false,
            openai_tools: HashMap::new(),
            gemini_next_cid: 10,
            saw_tool_call: false,
            finished: false,
            line_buf: String::new(),
        }
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        if !self.started {
            self.started = true;
            out.push(StreamEvent::MessageStart {
                metadata: StreamMetadata {
                    model_name: Some(self.model_name.clone()),
                    agentic_mode: Some(false),
                },
            });
        }
        let s = String::from_utf8_lossy(bytes);
        self.line_buf.push_str(&s);
        while let Some(nl) = self.line_buf.find('\n') {
            let line = self.line_buf[..nl].trim_end_matches('\r').to_string();
            self.line_buf.drain(..=nl);
            self.handle_line(&line, &mut out);
        }
        out
    }

    pub fn finish(&mut self) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        if !self.line_buf.trim().is_empty() {
            let rem = std::mem::take(&mut self.line_buf);
            self.handle_line(rem.trim(), &mut out);
        }
        if !self.finished {
            self.close_open_blocks(&mut out);
            out.push(StreamEvent::MessageDelta {
                stop_reason: Some(if self.saw_tool_call {
                    "tool_use".into()
                } else {
                    "message_end".into()
                }),
            });
            out.push(StreamEvent::MessageStop);
            self.finished = true;
        }
        out
    }

    fn close_open_blocks(&mut self, out: &mut Vec<StreamEvent>) {
        if self.thinking_open {
            self.thinking_open = false;
            out.push(StreamEvent::ContentEnd { content_id: 1 });
        }
        if self.text_open {
            self.text_open = false;
            out.push(StreamEvent::ContentEnd { content_id: 0 });
        }
        let mut tool_cids: Vec<usize> = self.openai_tools.values().copied().collect();
        tool_cids.sort_unstable();
        self.openai_tools.clear();
        for cid in tool_cids {
            out.push(StreamEvent::ContentEnd { content_id: cid });
        }
    }

    fn handle_line(&mut self, line: &str, out: &mut Vec<StreamEvent>) {
        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
            return;
        };
        if data.is_empty() {
            return;
        }
        if data == "[DONE]" {
            self.close_open_blocks(out);
            out.push(StreamEvent::MessageDelta {
                stop_reason: Some(if self.saw_tool_call {
                    "tool_use".into()
                } else {
                    "message_end".into()
                }),
            });
            out.push(StreamEvent::MessageStop);
            self.finished = true;
            return;
        }
        let Ok(v) = serde_json::from_str::<J>(data) else {
            return;
        };
        match self.provider {
            AssistantProvider::Anthropic => self.handle_anthropic(&v, out),
            AssistantProvider::OpenAI => self.handle_openai(&v, out),
            AssistantProvider::Gemini => self.handle_gemini(&v, out),
            AssistantProvider::Roblox => {}
        }
    }

    fn handle_anthropic(&mut self, v: &J, out: &mut Vec<StreamEvent>) {
        match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
            "message_start" => {
                if let Some(u) = v.pointer("/message/usage") {
                    let base = u.get("input_tokens").and_then(|n| n.as_u64()).unwrap_or(0);
                    let cache_create = u
                        .get("cache_creation_input_tokens")
                        .and_then(|n| n.as_u64())
                        .unwrap_or(0);
                    let cache_read = u
                        .get("cache_read_input_tokens")
                        .and_then(|n| n.as_u64())
                        .unwrap_or(0);
                    let total_in = base + cache_create + cache_read;
                    if total_in > 0 {
                        out.push(StreamEvent::Usage {
                            input_tokens: Some(total_in),
                            output_tokens: u.get("output_tokens").and_then(|n| n.as_u64()),
                            cache_read_tokens: (cache_read > 0).then_some(cache_read),
                        });
                    }
                }
            }
            "content_block_start" => {
                let cid = v.get("index").and_then(|n| n.as_u64()).unwrap_or(0) as usize;
                let cb = v.get("content_block").unwrap_or(&J::Null);
                let kind = cb.get("type").and_then(|s| s.as_str()).unwrap_or("").to_string();
                if kind == "tool_use" {
                    self.saw_tool_call = true;
                }
                out.push(StreamEvent::ContentStart {
                    content_id: cid,
                    block_type: kind,
                    tool_id: cb.get("id").and_then(|s| s.as_str()).map(str::to_string),
                    tool_name: cb.get("name").and_then(|s| s.as_str()).map(str::to_string),
                    thought_signature: None,
                });
            }
            "content_block_delta" => {
                let cid = v.get("index").and_then(|n| n.as_u64()).unwrap_or(0) as usize;
                let d = v.get("delta").unwrap_or(&J::Null);
                match d.get("type").and_then(|s| s.as_str()).unwrap_or("") {
                    "text_delta" => {
                        if let Some(t) = d.get("text").and_then(|s| s.as_str()) {
                            out.push(StreamEvent::TextDelta {
                                content_id: cid,
                                text: t.to_string(),
                            });
                        }
                    }
                    "thinking_delta" => {
                        if let Some(t) = d.get("thinking").and_then(|s| s.as_str()) {
                            out.push(StreamEvent::ThinkingDelta {
                                content_id: cid,
                                thinking: t.to_string(),
                                signature: None,
                            });
                        }
                    }
                    "signature_delta" => {
                        if let Some(sig) = d.get("signature").and_then(|s| s.as_str()) {
                            out.push(StreamEvent::ThinkingDelta {
                                content_id: cid,
                                thinking: String::new(),
                                signature: Some(sig.to_string()),
                            });
                        }
                    }
                    "input_json_delta" => {
                        if let Some(j) = d.get("partial_json").and_then(|s| s.as_str()) {
                            out.push(StreamEvent::JsonDelta {
                                content_id: cid,
                                json_delta: j.to_string(),
                            });
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let cid = v.get("index").and_then(|n| n.as_u64()).unwrap_or(0) as usize;
                out.push(StreamEvent::ContentEnd { content_id: cid });
            }
            "message_delta" => {
                if let Some(u) = v.get("usage") {
                    let out_toks = u.get("output_tokens").and_then(|n| n.as_u64());
                    let in_toks = u.get("input_tokens").and_then(|n| n.as_u64());
                    if out_toks.is_some() || in_toks.is_some() {
                        out.push(StreamEvent::Usage {
                            input_tokens: in_toks,
                            output_tokens: out_toks,
                            cache_read_tokens: u
                                .get("cache_read_input_tokens")
                                .and_then(|n| n.as_u64())
                                .filter(|&n| n > 0),
                        });
                    }
                }
                let sr = v
                    .pointer("/delta/stop_reason")
                    .and_then(|s| s.as_str())
                    .map(|s| if s == "tool_use" { "tool_use" } else { "message_end" }.to_string());
                out.push(StreamEvent::MessageDelta { stop_reason: sr });
            }
            "message_stop" => {
                out.push(StreamEvent::MessageStop);
                self.finished = true;
            }
            "error" => {
                let code = v
                    .pointer("/error/type")
                    .and_then(|s| s.as_str())
                    .unwrap_or("anthropic_error")
                    .to_string();
                let msg = v
                    .pointer("/error/message")
                    .and_then(|s| s.as_str())
                    .unwrap_or("Anthropic API error")
                    .to_string();
                out.push(StreamEvent::Error { code, message: msg });
                self.finished = true;
            }
            _ => {}
        }
    }

    fn handle_openai(&mut self, v: &J, out: &mut Vec<StreamEvent>) {
        if let Some(err) = v.get("error") {
            let msg = err
                .get("message")
                .and_then(|s| s.as_str())
                .unwrap_or("OpenAI API error")
                .to_string();
            out.push(StreamEvent::Error {
                code: "openai_error".into(),
                message: msg,
            });
            self.finished = true;
            return;
        }
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            let prompt_tokens = u.get("prompt_tokens").and_then(|n| n.as_u64());
            let completion_tokens = u.get("completion_tokens").and_then(|n| n.as_u64());
            let cache_read = u
                .pointer("/prompt_tokens_details/cached_tokens")
                .or_else(|| u.get("prompt_cache_hit_tokens"))
                .and_then(|n| n.as_u64())
                .filter(|&n| n > 0);
            if prompt_tokens.is_some() || completion_tokens.is_some() {
                out.push(StreamEvent::Usage {
                    input_tokens: prompt_tokens,
                    output_tokens: completion_tokens,
                    cache_read_tokens: cache_read,
                });
            }
        }
        let Some(choice) = v.pointer("/choices/0") else {
            return;
        };
        if let Some(delta) = choice.get("delta") {
            if let Some(r) = delta
                .get("reasoning_content")
                .or_else(|| delta.get("reasoning"))
                .and_then(|s| s.as_str())
            {
                if !r.is_empty() {
                    if !self.thinking_open {
                        self.thinking_open = true;
                        out.push(StreamEvent::ContentStart {
                            content_id: 1,
                            block_type: "thinking".into(),
                            tool_id: None,
                            tool_name: None,
                            thought_signature: None,
                        });
                    }
                    out.push(StreamEvent::ThinkingDelta {
                        content_id: 1,
                        thinking: r.to_string(),
                        signature: None,
                    });
                }
            }
            if let Some(t) = delta.get("content").and_then(|s| s.as_str()) {
                if !t.is_empty() {
                    if !self.text_open {
                        self.text_open = true;
                        out.push(StreamEvent::ContentStart {
                            content_id: 0,
                            block_type: "text".into(),
                            tool_id: None,
                            tool_name: None,
                            thought_signature: None,
                        });
                    }
                    out.push(StreamEvent::TextDelta {
                        content_id: 0,
                        text: t.to_string(),
                    });
                }
            }
            if let Some(tcs) = delta.get("tool_calls").and_then(|a| a.as_array()) {
                for tc in tcs {
                    let idx = tc.get("index").and_then(|n| n.as_u64()).unwrap_or(0) as usize;
                    let cid = if let Some(&existing) = self.openai_tools.get(&idx) {
                        existing
                    } else {
                        let cid = 100 + idx;
                        self.openai_tools.insert(idx, cid);
                        self.saw_tool_call = true;
                        let id = tc
                            .get("id")
                            .and_then(|s| s.as_str())
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("call_oai_{idx}"));
                        let name = tc
                            .pointer("/function/name")
                            .and_then(|s| s.as_str())
                            .map(str::to_string);
                        out.push(StreamEvent::ContentStart {
                            content_id: cid,
                            block_type: "tool_use".into(),
                            tool_id: Some(id),
                            tool_name: name,
                            thought_signature: None,
                        });
                        cid
                    };
                    if let Some(args) = tc.pointer("/function/arguments").and_then(|s| s.as_str()) {
                        if !args.is_empty() {
                            out.push(StreamEvent::JsonDelta {
                                content_id: cid,
                                json_delta: args.to_string(),
                            });
                        }
                    }
                }
            }
        }
        if let Some(fr) = choice.get("finish_reason").and_then(|s| s.as_str()) {
            if !fr.is_empty() {
                self.close_open_blocks(out);
                out.push(StreamEvent::MessageDelta {
                    stop_reason: Some(if fr == "tool_calls" || self.saw_tool_call {
                        "tool_use".into()
                    } else {
                        "message_end".into()
                    }),
                });
            }
        }
    }

    fn handle_gemini(&mut self, v: &J, out: &mut Vec<StreamEvent>) {
        if let Some(err) = v.get("error") {
            let msg = err
                .get("message")
                .and_then(|s| s.as_str())
                .unwrap_or("Gemini API error")
                .to_string();
            out.push(StreamEvent::Error {
                code: "gemini_error".into(),
                message: msg,
            });
            self.finished = true;
            return;
        }
        if let Some(um) = v.get("usageMetadata") {
            let prompt_tokens = um.get("promptTokenCount").and_then(|n| n.as_u64());
            let cand = um.get("candidatesTokenCount").and_then(|n| n.as_u64());
            let thoughts = um.get("thoughtsTokenCount").and_then(|n| n.as_u64()).unwrap_or(0);
            let output_tokens = cand.map(|c| c + thoughts).or_else(|| (thoughts > 0).then_some(thoughts));
            let cache_read = um
                .get("cachedContentTokenCount")
                .and_then(|n| n.as_u64())
                .filter(|&n| n > 0);
            if prompt_tokens.is_some() || output_tokens.is_some() {
                out.push(StreamEvent::Usage {
                    input_tokens: prompt_tokens,
                    output_tokens,
                    cache_read_tokens: cache_read,
                });
            }
        }
        let Some(parts) = v.pointer("/candidates/0/content/parts").and_then(|p| p.as_array()) else {
            return;
        };
        for part in parts {
            let is_thought = part.get("thought").and_then(|b| b.as_bool()).unwrap_or(false);
            if let Some(t) = part.get("text").and_then(|s| s.as_str()) {
                if !t.is_empty() {
                    if is_thought {
                        if !self.thinking_open {
                            self.thinking_open = true;
                            out.push(StreamEvent::ContentStart {
                                content_id: 1,
                                block_type: "thinking".into(),
                                tool_id: None,
                                tool_name: None,
                                thought_signature: None,
                            });
                        }
                        out.push(StreamEvent::ThinkingDelta {
                            content_id: 1,
                            thinking: t.to_string(),
                            signature: None,
                        });
                    } else {
                        if !self.text_open {
                            self.text_open = true;
                            out.push(StreamEvent::ContentStart {
                                content_id: 0,
                                block_type: "text".into(),
                                tool_id: None,
                                tool_name: None,
                                thought_signature: None,
                            });
                        }
                        out.push(StreamEvent::TextDelta {
                            content_id: 0,
                            text: t.to_string(),
                        });
                    }
                }
            }
            if let Some(fc) = part.get("functionCall") {
                let name = fc.get("name").and_then(|s| s.as_str()).unwrap_or("").to_string();
                let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                let sig = part
                    .get("thoughtSignature")
                    .and_then(|s| s.as_str())
                    .map(str::to_string);
                let cid = self.gemini_next_cid;
                self.gemini_next_cid += 1;
                self.saw_tool_call = true;
                let call_id = format!("call_gem_{cid}");
                out.push(StreamEvent::ContentStart {
                    content_id: cid,
                    block_type: "tool_use".into(),
                    tool_id: Some(call_id),
                    tool_name: Some(name),
                    thought_signature: sig,
                });
                let args_json = serde_json::to_string(&args).unwrap_or_else(|_| "{}".into());
                out.push(StreamEvent::JsonDelta {
                    content_id: cid,
                    json_delta: args_json,
                });
                out.push(StreamEvent::ContentEnd { content_id: cid });
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Native (`ureq`) Streaming Execution
// ---------------------------------------------------------------------------

fn protocol_to_legacy_provider(p: ApiProtocol) -> AssistantProvider {
    match p {
        ApiProtocol::OpenAiChatCompletions | ApiProtocol::OpenAiResponses => AssistantProvider::OpenAI,
        ApiProtocol::AnthropicMessages => AssistantProvider::Anthropic,
        ApiProtocol::Gemini => AssistantProvider::Gemini,
    }
}

fn emit_redacted_turn_event<F>(
    mut ev: TurnEvent,
    redact_refs: &[&str],
    on_event: &mut F,
) where
    F: FnMut(TurnEvent),
{
    if let ResponsesOutputEvent::Stream(StreamEvent::Error { message, .. }) = &mut ev {
        *message = secrets::redact_secrets(message, redact_refs);
    }
    on_event(ev);
}

enum ProtocolDecoder {
    Responses(ResponsesSseDecoder),
    Legacy(SseDecoder),
}

impl ProtocolDecoder {
    fn from_prepared(prep: &PreparedRequest) -> Self {
        match prep.protocol {
            ApiProtocol::OpenAiResponses => Self::Responses(ResponsesSseDecoder::new(
                prep.model_name.clone(),
                &prep.base_url,
                prep.include_thinking,
                prep.secrets_to_redact.clone(),
            )),
            other => Self::Legacy(SseDecoder::new(
                protocol_to_legacy_provider(other),
                prep.model_name.clone(),
            )),
        }
    }

    fn push_bytes(&mut self, bytes: &[u8]) -> Vec<TurnEvent> {
        match self {
            Self::Responses(d) => d.push_bytes(bytes),
            Self::Legacy(d) => d.push_bytes(bytes).into_iter().map(ResponsesOutputEvent::Stream).collect(),
        }
    }

    fn finish(&mut self) -> Vec<TurnEvent> {
        match self {
            Self::Responses(d) => d.finish(),
            Self::Legacy(d) => d.finish().into_iter().map(ResponsesOutputEvent::Stream).collect(),
        }
    }
}

fn parse_non_streaming_fallback(
    prep: &PreparedRequest,
    body: &str,
) -> Result<Vec<TurnEvent>, String> {
    if prep.protocol == ApiProtocol::OpenAiResponses {
        return responses::parse_non_streaming_responses_body(
            prep.model_name.clone(),
            &prep.base_url,
            body,
            prep.include_thinking,
        );
    }
    let v: J = serde_json::from_str(body)
        .map_err(|e| format!("Invalid non-streaming {} response JSON: {e}", prep.protocol.short_label()))?;
    let mut out = vec![ResponsesOutputEvent::Stream(StreamEvent::MessageStart {
        metadata: StreamMetadata {
            model_name: Some(prep.model_name.clone()),
            agentic_mode: Some(false),
        },
    })];
    match prep.protocol {
        ApiProtocol::OpenAiChatCompletions => {
            if let Some(msg) = v.pointer("/choices/0/message") {
                if let Some(text) = msg.get("content").and_then(|s| s.as_str()).filter(|s| !s.is_empty()) {
                    out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentStart {
                        content_id: 0,
                        block_type: "text".into(),
                        tool_id: None,
                        tool_name: None,
                        thought_signature: None,
                    }));
                    out.push(ResponsesOutputEvent::Stream(StreamEvent::TextDelta {
                        content_id: 0,
                        text: text.into(),
                    }));
                    out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentEnd { content_id: 0 }));
                }
                if let Some(tcs) = msg.get("tool_calls").and_then(|a| a.as_array()) {
                    for (idx, tc) in tcs.iter().enumerate() {
                        let cid = 100 + idx;
                        let id = tc.get("id").and_then(|s| s.as_str()).unwrap_or("call_0");
                        let name = tc.pointer("/function/name").and_then(|s| s.as_str()).unwrap_or("");
                        let args = tc.pointer("/function/arguments").and_then(|s| s.as_str()).unwrap_or("{}");
                        out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentStart {
                            content_id: cid,
                            block_type: "tool_use".into(),
                            tool_id: Some(id.into()),
                            tool_name: Some(name.into()),
                            thought_signature: None,
                        }));
                        out.push(ResponsesOutputEvent::Stream(StreamEvent::JsonDelta {
                            content_id: cid,
                            json_delta: args.into(),
                        }));
                        out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentEnd { content_id: cid }));
                    }
                }
            }
            if let Some(u) = v.get("usage") {
                let input_tokens = u.get("prompt_tokens").and_then(|n| n.as_u64());
                let output_tokens = u.get("completion_tokens").and_then(|n| n.as_u64());
                let cache_read_tokens = u
                    .pointer("/prompt_tokens_details/cached_tokens")
                    .or_else(|| u.get("prompt_cache_hit_tokens"))
                    .and_then(|n| n.as_u64())
                    .filter(|&n| n > 0);
                if input_tokens.is_some() || output_tokens.is_some() {
                    out.push(ResponsesOutputEvent::Stream(StreamEvent::Usage {
                        input_tokens,
                        output_tokens,
                        cache_read_tokens,
                    }));
                }
            }
        }
        ApiProtocol::AnthropicMessages => {
            if let Some(arr) = v.get("content").and_then(|a| a.as_array()) {
                for (idx, blk) in arr.iter().enumerate() {
                    match blk.get("type").and_then(|s| s.as_str()).unwrap_or("") {
                        "text" => {
                            let text = blk.get("text").and_then(|s| s.as_str()).unwrap_or("");
                            out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentStart {
                                content_id: idx,
                                block_type: "text".into(),
                                tool_id: None,
                                tool_name: None,
                                thought_signature: None,
                            }));
                            out.push(ResponsesOutputEvent::Stream(StreamEvent::TextDelta {
                                content_id: idx,
                                text: text.into(),
                            }));
                            out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentEnd { content_id: idx }));
                        }
                        "tool_use" => {
                            let id = blk.get("id").and_then(|s| s.as_str()).unwrap_or("");
                            let name = blk.get("name").and_then(|s| s.as_str()).unwrap_or("");
                            let args = blk
                                .get("input")
                                .map(|i| serde_json::to_string(i).unwrap_or_else(|_| "{}".into()))
                                .unwrap_or_else(|| "{}".into());
                            out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentStart {
                                content_id: idx,
                                block_type: "tool_use".into(),
                                tool_id: Some(id.into()),
                                tool_name: Some(name.into()),
                                thought_signature: None,
                            }));
                            out.push(ResponsesOutputEvent::Stream(StreamEvent::JsonDelta {
                                content_id: idx,
                                json_delta: args,
                            }));
                            out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentEnd { content_id: idx }));
                        }
                        _ => {}
                    }
                }
            }
        }
        ApiProtocol::Gemini | ApiProtocol::OpenAiResponses => {}
    }
    let has_tools = out.iter().any(|e| {
        matches!(
            e,
            ResponsesOutputEvent::Stream(StreamEvent::ContentStart { block_type, .. }) if block_type == "tool_use"
        )
    });
    out.push(ResponsesOutputEvent::Stream(StreamEvent::MessageDelta {
        stop_reason: Some(if has_tools { "tool_use".into() } else { "message_end".into() }),
    }));
    out.push(ResponsesOutputEvent::Stream(StreamEvent::MessageStop));
    Ok(out)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn stream_turn_native<F>(
    cfg: &ByokConfig,
    system: &str,
    messages: &[ApiMessage],
    tools: &[ToolDefinition],
    cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    mut on_event: F,
) -> Result<(), String>
where
    F: FnMut(StreamEvent),
{
    let Some((provider, model_id)) = cfg.resolve_provider_and_model(None, None) else {
        return Err("BYOK request called with Roblox provider".into());
    };
    let legacy_key = match provider.id.as_str() {
        "anthropic" => (!cfg.anthropic_api_key.trim().is_empty()).then_some(cfg.anthropic_api_key.as_str()),
        "openai" => (!cfg.openai_api_key.trim().is_empty()).then_some(cfg.openai_api_key.as_str()),
        "gemini" => (!cfg.gemini_api_key.trim().is_empty()).then_some(cfg.gemini_api_key.as_str()),
        _ => None,
    };
    let r_msgs: Vec<ResponsesInputMessage> = messages.iter().map(Into::into).collect();
    stream_turn_native_v2(
        &provider,
        &model_id,
        system,
        &r_msgs,
        tools,
        cfg.default_thinking,
        legacy_key,
        cancel,
        |ev| {
            if let ResponsesOutputEvent::Stream(s) = ev {
                on_event(s);
            }
        },
    )
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
pub fn stream_turn_native_v2<F>(
    provider: &CustomProviderConfig,
    model_id: &str,
    system: &str,
    messages: &[ResponsesInputMessage],
    tools: &[ToolDefinition],
    thinking: ThinkingLevel,
    legacy_key_override: Option<&str>,
    cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    mut on_event: F,
) -> Result<(), String>
where
    F: FnMut(TurnEvent),
{
    use std::io::Read;
    use std::sync::atomic::Ordering;

    let prep = prepare_request_for_provider(
        provider,
        model_id,
        system,
        messages,
        tools,
        thinking,
        legacy_key_override,
    )?;
    let redact_refs: Vec<&str> = prep.secrets_to_redact.iter().map(String::as_str).collect();
    let p_label = provider.effective_display_name();

    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(300)))
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .new_agent();

    const TRANSIENT_BACKOFF_MS: [u64; 2] = [600, 1500];
    let mut attempt = 0usize;
    let resp = loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mut req = agent.post(&prep.url);
        for (k, v) in &prep.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let resp = req.send(prep.body.as_slice()).map_err(|e| {
            secrets::redact_secrets(&format!("{p_label} request failed: {e}"), &redact_refs)
        })?;

        let status = resp.status().as_u16();
        if (300..400).contains(&status) {
            return Err(format!(
                "{p_label} HTTP {status}: automatic redirects are blocked to prevent credential leakage."
            ));
        }
        if (200..300).contains(&status) {
            break resp;
        }
        let err_body = resp.into_body().read_to_string().unwrap_or_default();
        if matches!(status, 503 | 529) && attempt < TRANSIENT_BACKOFF_MS.len() {
            let delay_ms = TRANSIENT_BACKOFF_MS[attempt];
            attempt += 1;
            let mut waited = 0u64;
            while waited < delay_ms {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let step = (delay_ms - waited).min(50);
                std::thread::sleep(std::time::Duration::from_millis(step));
                waited += step;
            }
            continue;
        }
        let short: String = err_body.trim().chars().take(360).collect();
        return Err(secrets::redact_secrets(
            &format!("{p_label} HTTP {status}: {short}"),
            &redact_refs,
        ));
    };

    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let expect_json = !prep.streaming
        || (content_type.contains("application/json") && !content_type.contains("event-stream"));

    if expect_json {
        let body = resp.into_body().read_to_string().map_err(|e| {
            secrets::redact_secrets(&format!("{p_label} response read failed: {e}"), &redact_refs)
        })?;
        let events = parse_non_streaming_fallback(&prep, &body)
            .map_err(|e| secrets::redact_secrets(&e, &redact_refs))?;
        for ev in events {
            emit_redacted_turn_event(ev, &redact_refs, &mut on_event);
        }
        return Ok(());
    }

    let mut reader = resp.into_body().into_reader();
    let mut decoder = ProtocolDecoder::from_prepared(&prep);
    let mut sniff_buf: Vec<u8> = Vec::new();
    let mut sniffed_sse = false;
    let mut buf = [0u8; 4096];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if !sniffed_sse {
                    sniff_buf.extend_from_slice(&buf[..n]);
                    let trimmed = String::from_utf8_lossy(&sniff_buf);
                    let first = trimmed.trim_start();
                    if first.is_empty() {
                        continue;
                    }
                    if first.starts_with('{') {
                        // Upstream returned single JSON payload despite event-stream expectation
                        continue;
                    }
                    sniffed_sse = true;
                    let pending = std::mem::take(&mut sniff_buf);
                    for ev in decoder.push_bytes(&pending) {
                        emit_redacted_turn_event(ev, &redact_refs, &mut on_event);
                    }
                } else {
                    for ev in decoder.push_bytes(&buf[..n]) {
                        emit_redacted_turn_event(ev, &redact_refs, &mut on_event);
                    }
                }
            }
            Err(e) => {
                return Err(secrets::redact_secrets(
                    &format!("{p_label} stream interrupted: {e}"),
                    &redact_refs,
                ));
            }
        }
    }
    if !cancel.load(Ordering::Relaxed) {
        if !sniffed_sse && !sniff_buf.is_empty() {
            let raw = String::from_utf8_lossy(&sniff_buf);
            if raw.trim_start().starts_with('{') {
                if let Ok(events) = parse_non_streaming_fallback(&prep, &raw) {
                    for ev in events {
                        emit_redacted_turn_event(ev, &redact_refs, &mut on_event);
                    }
                    return Ok(());
                }
            }
            for ev in decoder.push_bytes(&sniff_buf) {
                emit_redacted_turn_event(ev, &redact_refs, &mut on_event);
            }
        }
        for ev in decoder.finish() {
            emit_redacted_turn_event(ev, &redact_refs, &mut on_event);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Browser (`wasm32`) Streaming Execution via `window.fetch` + `ReadableStream`
// ---------------------------------------------------------------------------

#[cfg(target_arch = "wasm32")]
pub async fn stream_turn_web<F>(
    cfg: &ByokConfig,
    system: &str,
    messages: &[ApiMessage],
    tools: &[ToolDefinition],
    cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    mut on_event: F,
) -> Result<(), String>
where
    F: FnMut(StreamEvent),
{
    let Some((provider, model_id)) = cfg.resolve_provider_and_model(None, None) else {
        return Err("BYOK request called with Roblox provider".into());
    };
    let legacy_key = match provider.id.as_str() {
        "anthropic" => (!cfg.anthropic_api_key.trim().is_empty()).then_some(cfg.anthropic_api_key.as_str()),
        "openai" => (!cfg.openai_api_key.trim().is_empty()).then_some(cfg.openai_api_key.as_str()),
        "gemini" => (!cfg.gemini_api_key.trim().is_empty()).then_some(cfg.gemini_api_key.as_str()),
        _ => None,
    };
    let r_msgs: Vec<ResponsesInputMessage> = messages.iter().map(Into::into).collect();
    stream_turn_web_v2(
        &provider,
        &model_id,
        system,
        &r_msgs,
        tools,
        cfg.default_thinking,
        legacy_key,
        cancel,
        |ev| {
            if let ResponsesOutputEvent::Stream(s) = ev {
                on_event(s);
            }
        },
    )
    .await
}

#[cfg(target_arch = "wasm32")]
#[allow(clippy::too_many_arguments)]
pub async fn stream_turn_web_v2<F>(
    provider: &CustomProviderConfig,
    model_id: &str,
    system: &str,
    messages: &[ResponsesInputMessage],
    tools: &[ToolDefinition],
    thinking: ThinkingLevel,
    legacy_key_override: Option<&str>,
    cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    mut on_event: F,
) -> Result<(), String>
where
    F: FnMut(TurnEvent),
{
    use std::sync::atomic::Ordering;
    use wasm_bindgen::JsCast as _;
    use wasm_bindgen::JsValue;
    use wasm_bindgen_futures::JsFuture;

    let prep = prepare_request_for_provider(
        provider,
        model_id,
        system,
        messages,
        tools,
        thinking,
        legacy_key_override,
    )?;
    let redact_refs: Vec<&str> = prep.secrets_to_redact.iter().map(String::as_str).collect();
    let p_label = provider.effective_display_name();

    let win = web_sys::window().ok_or("No browser window")?;
    let fetch_fn = js_sys::Reflect::get(&win, &JsValue::from_str("fetch"))
        .map_err(|_| "window.fetch unavailable")?
        .dyn_into::<js_sys::Function>()
        .map_err(|_| "window.fetch is not a function")?;

    let init = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&init, &"method".into(), &"POST".into());
    let _ = js_sys::Reflect::set(&init, &"redirect".into(), &"error".into());
    let hdrs = js_sys::Object::new();
    for (k, v) in &prep.headers {
        let _ = js_sys::Reflect::set(&hdrs, &JsValue::from_str(k), &JsValue::from_str(v));
    }
    let _ = js_sys::Reflect::set(&init, &"headers".into(), &hdrs.into());
    let body_str = String::from_utf8_lossy(&prep.body).into_owned();
    let _ = js_sys::Reflect::set(&init, &"body".into(), &JsValue::from_str(&body_str));

    let resp_promise = fetch_fn
        .call2(&win, &JsValue::from_str(&prep.url), &init.into())
        .map_err(|e| {
            secrets::redact_secrets(&format!("{p_label} fetch failed: {e:?}"), &redact_refs)
        })?
        .dyn_into::<js_sys::Promise>()
        .map_err(|_| "fetch did not return a Promise")?;
    let resp = JsFuture::from(resp_promise).await.map_err(|e| {
        secrets::redact_secrets(
            &format!("{p_label} network error (CORS or offline?): {e:?}"),
            &redact_refs,
        )
    })?;

    let status = js_sys::Reflect::get(&resp, &"status".into())
        .ok()
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0) as u16;
    if !(200..300).contains(&status) {
        let err_txt = if let Ok(tf) = js_sys::Reflect::get(&resp, &"text".into())
            .and_then(|f| f.dyn_into::<js_sys::Function>())
        {
            if let Ok(p) = tf.call0(&resp).and_then(|v| v.dyn_into::<js_sys::Promise>()) {
                JsFuture::from(p)
                    .await
                    .ok()
                    .and_then(|v| v.as_string())
                    .unwrap_or_default()
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        let short: String = err_txt.trim().chars().take(360).collect();
        return Err(secrets::redact_secrets(
            &format!("{p_label} HTTP {status}: {short}"),
            &redact_refs,
        ));
    }

    if !prep.streaming {
        let txt = if let Ok(tf) = js_sys::Reflect::get(&resp, &"text".into())
            .and_then(|f| f.dyn_into::<js_sys::Function>())
        {
            if let Ok(p) = tf.call0(&resp).and_then(|v| v.dyn_into::<js_sys::Promise>()) {
                JsFuture::from(p)
                    .await
                    .ok()
                    .and_then(|v| v.as_string())
                    .unwrap_or_default()
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        let events = parse_non_streaming_fallback(&prep, &txt)
            .map_err(|e| secrets::redact_secrets(&e, &redact_refs))?;
        for ev in events {
            emit_redacted_turn_event(ev, &redact_refs, &mut on_event);
        }
        return Ok(());
    }

    let mut decoder = ProtocolDecoder::from_prepared(&prep);
    let body = js_sys::Reflect::get(&resp, &"body".into()).unwrap_or(JsValue::NULL);
    if !body.is_null() && !body.is_undefined() {
        let get_reader = js_sys::Reflect::get(&body, &"getReader".into())
            .map_err(|_| "body.getReader missing")?
            .dyn_into::<js_sys::Function>()
            .map_err(|_| "body.getReader not a function")?;
        let reader = get_reader
            .call0(&body)
            .map_err(|e| format!("getReader failed: {e:?}"))?;
        let read_fn = js_sys::Reflect::get(&reader, &"read".into())
            .map_err(|_| "reader.read missing")?
            .dyn_into::<js_sys::Function>()
            .map_err(|_| "reader.read not a function")?;

        loop {
            if cancel.load(Ordering::Relaxed) {
                if let Ok(cf) = js_sys::Reflect::get(&reader, &"cancel".into())
                    .and_then(|f| f.dyn_into::<js_sys::Function>())
                {
                    let _ = cf.call0(&reader);
                }
                return Ok(());
            }
            let p = read_fn
                .call0(&reader)
                .map_err(|e| format!("reader.read failed: {e:?}"))?
                .dyn_into::<js_sys::Promise>()
                .map_err(|_| "reader.read did not return Promise")?;
            let chunk_obj = JsFuture::from(p).await.map_err(|e| {
                secrets::redact_secrets(&format!("{p_label} stream read error: {e:?}"), &redact_refs)
            })?;
            let done = js_sys::Reflect::get(&chunk_obj, &"done".into())
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            if done {
                break;
            }
            if let Ok(val) = js_sys::Reflect::get(&chunk_obj, &"value".into()) {
                if !val.is_null() && !val.is_undefined() {
                    let arr = js_sys::Uint8Array::new(&val);
                    let mut bytes = vec![0u8; arr.length() as usize];
                    arr.copy_to(&mut bytes);
                    for ev in decoder.push_bytes(&bytes) {
                        emit_redacted_turn_event(ev, &redact_refs, &mut on_event);
                    }
                }
            }
        }
    }
    if !cancel.load(Ordering::Relaxed) {
        for ev in decoder.finish() {
            emit_redacted_turn_event(ev, &redact_refs, &mut on_event);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Dynamic Model Discovery (`/models` APIs on both native & wasm32)
// ---------------------------------------------------------------------------

fn prepare_models_request(
    cfg: &ByokConfig,
    provider: AssistantProvider,
) -> Result<(String, Vec<(String, String)>, bool), String> {
    match provider {
        AssistantProvider::Roblox => Err("Roblox provider uses auto model".into()),
        AssistantProvider::Anthropic => {
            let api_key = cfg
                .effective_api_key(AssistantProvider::Anthropic)
                .ok_or("No Anthropic API key configured")?;
            #[allow(unused_mut)]
            let mut headers = vec![
                ("x-api-key".into(), api_key),
                ("anthropic-version".into(), "2023-06-01".into()),
            ];
            #[cfg(target_arch = "wasm32")]
            headers.push(("anthropic-dangerous-direct-browser-access".into(), "true".into()));
            Ok((
                "https://api.anthropic.com/v1/models?limit=100".into(),
                headers,
                false,
            ))
        }
        AssistantProvider::OpenAI => {
            let base = cfg.openai_base_url.trim().trim_end_matches('/');
            let base = if base.is_empty() {
                "https://api.openai.com/v1"
            } else {
                base
            };
            let is_official_openai = base.to_ascii_lowercase().contains("api.openai.com");
            let mut headers = Vec::new();
            if let Some(k) = cfg.effective_api_key(AssistantProvider::OpenAI) {
                headers.push(("Authorization".into(), format!("Bearer {k}")));
            }
            Ok((format!("{base}/models"), headers, is_official_openai))
        }
        AssistantProvider::Gemini => {
            let api_key = cfg
                .effective_api_key(AssistantProvider::Gemini)
                .ok_or("No Gemini API key configured")?;
            Ok((
                "https://generativelanguage.googleapis.com/v1beta/models?pageSize=200".into(),
                vec![("x-goog-api-key".into(), api_key)],
                false,
            ))
        }
    }
}

pub fn parse_models_response(
    provider: AssistantProvider,
    body: &str,
    is_official_openai: bool,
) -> Result<Vec<ModelOption>, String> {
    let v: J = serde_json::from_str(body)
        .map_err(|e| format!("Invalid {} models response: {e}", provider.label()))?;
    match provider {
        AssistantProvider::Roblox => Ok(Vec::new()),
        AssistantProvider::Anthropic => {
            let arr = v
                .get("data")
                .and_then(|d| d.as_array())
                .ok_or("Missing 'data' in Anthropic models response")?;
            let mut out = Vec::new();
            for item in arr {
                let Some(id) = item.get("id").and_then(|s| s.as_str()).filter(|s| !s.is_empty()) else {
                    continue;
                };
                let display_name = item
                    .get("display_name")
                    .and_then(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(id)
                    .to_string();
                let context_window = item
                    .get("inputTokenLimit")
                    .or_else(|| item.get("context_window"))
                    .or_else(|| item.get("max_input_tokens"))
                    .and_then(|n| n.as_u64())
                    .filter(|&n| n > 0);
                out.push(ModelOption {
                    id: id.to_string(),
                    display_name,
                    context_window,
                });
            }
            Ok(out)
        }
        AssistantProvider::OpenAI => {
            let arr = v
                .get("data")
                .and_then(|d| d.as_array())
                .ok_or("Missing 'data' in OpenAI models response")?;
            let mut rows: Vec<(i64, ModelOption)> = Vec::new();
            for item in arr {
                let Some(id) = item.get("id").and_then(|s| s.as_str()).filter(|s| !s.is_empty()) else {
                    continue;
                };
                if is_official_openai && is_non_chat_openai_model(id) {
                    continue;
                }
                let created = item.get("created").and_then(|n| n.as_i64()).unwrap_or(0);
                let display_name = item
                    .get("name")
                    .and_then(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(id)
                    .to_string();
                let context_window = item
                    .get("context_length")
                    .or_else(|| item.get("context_window"))
                    .or_else(|| item.get("max_context_length"))
                    .or_else(|| item.pointer("/top_provider/context_length"))
                    .and_then(|n| n.as_u64())
                    .filter(|&n| n > 0);
                rows.push((
                    created,
                    ModelOption {
                        id: id.to_string(),
                        display_name,
                        context_window,
                    },
                ));
            }
            // Newest models first, then alphabetical by ID.
            rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id)));
            Ok(rows.into_iter().map(|(_, m)| m).collect())
        }
        AssistantProvider::Gemini => {
            let arr = v
                .get("models")
                .and_then(|d| d.as_array())
                .ok_or("Missing 'models' in Gemini models response")?;
            let mut out = Vec::new();
            for item in arr {
                let supports_gen = item
                    .get("supportedGenerationMethods")
                    .and_then(|m| m.as_array())
                    .is_some_and(|methods| {
                        methods
                            .iter()
                            .any(|x| x.as_str() == Some("generateContent"))
                    });
                if !supports_gen {
                    continue;
                }
                let Some(raw_name) = item.get("name").and_then(|s| s.as_str()) else {
                    continue;
                };
                let id = raw_name.strip_prefix("models/").unwrap_or(raw_name);
                if id.is_empty() {
                    continue;
                }
                let display_name = item
                    .get("displayName")
                    .and_then(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(id)
                    .to_string();
                let context_window = item
                    .get("inputTokenLimit")
                    .or_else(|| item.get("context_window"))
                    .or_else(|| item.get("max_input_tokens"))
                    .and_then(|n| n.as_u64())
                    .filter(|&n| n > 0);
                out.push(ModelOption {
                    id: id.to_string(),
                    display_name,
                    context_window,
                });
            }
            // Prefer newest Gemini models near the top.
            out.reverse();
            Ok(out)
        }
    }
}

fn is_non_chat_openai_model(id: &str) -> bool {
    let lc = id.to_ascii_lowercase();
    const SKIP: &[&str] = &[
        "whisper",
        "tts-",
        "dall-e",
        "text-embedding",
        "embedding",
        "moderation",
        "babbage",
        "davinci",
        "gpt-image",
        "sora",
        "transcribe",
        "realtime",
        "audio-preview",
        "search-preview",
    ];
    SKIP.iter().any(|k| lc.contains(k))
}

fn prepare_models_request_for_provider(
    provider: &CustomProviderConfig,
    legacy_key_override: Option<&str>,
) -> Result<(String, Vec<(String, String)>, bool, Vec<String>), String> {
    let (url, is_official_openai) = provider
        .models_url()
        .ok_or_else(|| format!("Provider '{}' has no base URL for model discovery.", provider.effective_display_name()))?;
    let (headers, secrets_to_redact) =
        build_auth_and_custom_headers(provider, &url, legacy_key_override)?;
    Ok((url, headers, is_official_openai, secrets_to_redact))
}

#[cfg(not(target_arch = "wasm32"))]
pub fn fetch_provider_models_native(
    provider: &CustomProviderConfig,
    legacy_key_override: Option<&str>,
) -> Result<Vec<ModelConfig>, String> {
    let (url, headers, is_official_openai, secrets_to_redact) =
        prepare_models_request_for_provider(provider, legacy_key_override)?;
    let redact_refs: Vec<&str> = secrets_to_redact.iter().map(String::as_str).collect();
    let label = provider.effective_display_name();

    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut req = agent.get(&url);
    for (k, v) in &headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req.call().map_err(|e| {
        secrets::redact_secrets(&format!("Failed to list {label} models: {e}"), &redact_refs)
    })?;
    let status = resp.status().as_u16();
    if (300..400).contains(&status) {
        return Err(format!(
            "{label} HTTP {status}: automatic redirects are blocked to prevent credential leakage."
        ));
    }
    let body = resp.into_body().read_to_string().unwrap_or_default();
    if !(200..300).contains(&status) {
        let short: String = body.trim().chars().take(180).collect();
        return Err(secrets::redact_secrets(
            &format!("{label} HTTP {status}: {short}"),
            &redact_refs,
        ));
    }
    providers::parse_discovered_models(
        provider.protocol,
        &provider.base_url,
        &body,
        is_official_openai,
    )
    .map_err(|e| secrets::redact_secrets(&e, &redact_refs))
}

#[cfg(target_arch = "wasm32")]
pub async fn fetch_provider_models_web(
    provider: &CustomProviderConfig,
    legacy_key_override: Option<&str>,
) -> Result<Vec<ModelConfig>, String> {
    use wasm_bindgen::JsCast as _;
    use wasm_bindgen::JsValue;
    use wasm_bindgen_futures::JsFuture;

    let (url, headers, is_official_openai, secrets_to_redact) =
        prepare_models_request_for_provider(provider, legacy_key_override)?;
    let redact_refs: Vec<&str> = secrets_to_redact.iter().map(String::as_str).collect();
    let label = provider.effective_display_name();

    let win = web_sys::window().ok_or("No browser window")?;
    let fetch_fn = js_sys::Reflect::get(&win, &JsValue::from_str("fetch"))
        .map_err(|_| "window.fetch unavailable")?
        .dyn_into::<js_sys::Function>()
        .map_err(|_| "window.fetch is not a function")?;

    let init = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&init, &"method".into(), &"GET".into());
    let _ = js_sys::Reflect::set(&init, &"redirect".into(), &"error".into());
    let hdrs = js_sys::Object::new();
    for (k, v) in &headers {
        let _ = js_sys::Reflect::set(&hdrs, &JsValue::from_str(k), &JsValue::from_str(v));
    }
    let _ = js_sys::Reflect::set(&init, &"headers".into(), &hdrs.into());

    let p = fetch_fn
        .call2(&win, &JsValue::from_str(&url), &init.into())
        .map_err(|e| {
            secrets::redact_secrets(&format!("{label} models fetch failed: {e:?}"), &redact_refs)
        })?
        .dyn_into::<js_sys::Promise>()
        .map_err(|_| "fetch did not return Promise")?;
    let resp = JsFuture::from(p).await.map_err(|e| {
        secrets::redact_secrets(&format!("{label} network error: {e:?}"), &redact_refs)
    })?;
    let status = js_sys::Reflect::get(&resp, &"status".into())
        .ok()
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0) as u16;
    let body = if let Ok(tf) = js_sys::Reflect::get(&resp, &"text".into())
        .and_then(|f| f.dyn_into::<js_sys::Function>())
    {
        if let Ok(tp) = tf.call0(&resp).and_then(|v| v.dyn_into::<js_sys::Promise>()) {
            JsFuture::from(tp)
                .await
                .ok()
                .and_then(|v| v.as_string())
                .unwrap_or_default()
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    if !(200..300).contains(&status) {
        let short: String = body.trim().chars().take(180).collect();
        return Err(secrets::redact_secrets(
            &format!("{label} HTTP {status}: {short}"),
            &redact_refs,
        ));
    }
    providers::parse_discovered_models(
        provider.protocol,
        &provider.base_url,
        &body,
        is_official_openai,
    )
    .map_err(|e| secrets::redact_secrets(&e, &redact_refs))
}

#[cfg(not(target_arch = "wasm32"))]
pub fn fetch_models_native(
    cfg: &ByokConfig,
    provider: AssistantProvider,
) -> Result<Vec<ModelOption>, String> {
    let (url, headers, is_official_openai) = prepare_models_request(cfg, provider)?;
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut req = agent.get(&url);
    for (k, v) in &headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req
        .call()
        .map_err(|e| format!("Failed to list {} models: {e}", provider.label()))?;
    let status = resp.status().as_u16();
    let body = resp.into_body().read_to_string().unwrap_or_default();
    if !(200..300).contains(&status) {
        let short: String = body.trim().chars().take(180).collect();
        return Err(format!("{} HTTP {status}: {short}", provider.label()));
    }
    parse_models_response(provider, &body, is_official_openai)
}

#[cfg(target_arch = "wasm32")]
pub async fn fetch_models_web(
    cfg: &ByokConfig,
    provider: AssistantProvider,
) -> Result<Vec<ModelOption>, String> {
    use wasm_bindgen::JsCast as _;
    use wasm_bindgen::JsValue;
    use wasm_bindgen_futures::JsFuture;

    let (url, headers, is_official_openai) = prepare_models_request(cfg, provider)?;
    let win = web_sys::window().ok_or("No browser window")?;
    let fetch_fn = js_sys::Reflect::get(&win, &JsValue::from_str("fetch"))
        .map_err(|_| "window.fetch unavailable")?
        .dyn_into::<js_sys::Function>()
        .map_err(|_| "window.fetch is not a function")?;

    let init = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&init, &"method".into(), &"GET".into());
    let _ = js_sys::Reflect::set(&init, &"redirect".into(), &"error".into());
    let hdrs = js_sys::Object::new();
    for (k, v) in &headers {
        let _ = js_sys::Reflect::set(&hdrs, &JsValue::from_str(k), &JsValue::from_str(v));
    }
    let _ = js_sys::Reflect::set(&init, &"headers".into(), &hdrs.into());

    let p = fetch_fn
        .call2(&win, &JsValue::from_str(&url), &init.into())
        .map_err(|e| format!("{} models fetch failed: {e:?}", provider.label()))?
        .dyn_into::<js_sys::Promise>()
        .map_err(|_| "fetch did not return Promise")?;
    let resp = JsFuture::from(p)
        .await
        .map_err(|e| format!("{} network error: {e:?}", provider.label()))?;
    let status = js_sys::Reflect::get(&resp, &"status".into())
        .ok()
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0) as u16;
    let body = if let Ok(tf) = js_sys::Reflect::get(&resp, &"text".into())
        .and_then(|f| f.dyn_into::<js_sys::Function>())
    {
        if let Ok(tp) = tf.call0(&resp).and_then(|v| v.dyn_into::<js_sys::Promise>()) {
            JsFuture::from(tp)
                .await
                .ok()
                .and_then(|v| v.as_string())
                .unwrap_or_default()
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    if !(200..300).contains(&status) {
        let short: String = body.trim().chars().take(180).collect();
        return Err(format!("{} HTTP {status}: {short}", provider.label()));
    }
    parse_models_response(provider, &body, is_official_openai)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_gemini_schema_normalizes_union_types_and_oneof() {
        let raw = json!({
            "type": "object",
            "properties": {
                "plugin": { "type": ["string", "integer"] },
                "files": {
                    "type": "array",
                    "items": {
                        "oneOf": [
                            { "type": "string" },
                            { "type": "object", "properties": { "file": { "type": "string" } } }
                        ]
                    }
                }
            },
            "required": ["plugin"]
        });
        let clean = sanitize_gemini_schema(&raw);
        assert_eq!(clean["properties"]["plugin"]["type"], "string");
        assert_eq!(clean["properties"]["files"]["items"]["type"], "string");
    }

    #[test]
    fn anthropic_sse_decoder_parses_text_and_tool_use() {
        let mut dec = SseDecoder::new(AssistantProvider::Anthropic, "claude-sonnet-4-6".into());
        let sse = concat!(
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi!\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"get_tree\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"depth\\\":2}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let evs = dec.push_bytes(sse.as_bytes());
        assert!(evs.iter().any(|e| matches!(e, StreamEvent::TextDelta { text, .. } if text == "Hi!")));
        assert!(evs.iter().any(|e| matches!(e, StreamEvent::ContentStart { block_type, tool_name: Some(n), .. } if block_type == "tool_use" && n == "get_tree")));
        assert!(evs.iter().any(|e| matches!(e, StreamEvent::MessageStop)));
    }

    #[test]
    fn openai_sse_decoder_parses_tool_calls() {
        let mut dec = SseDecoder::new(AssistantProvider::OpenAI, "gpt-5.4".into());
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"run_luau\",\"arguments\":\"{\\\"code\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"print(1)\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":4200,\"completion_tokens\":180,\"prompt_cache_hit_tokens\":3000}}\n\n",
            "data: [DONE]\n\n",
        );
        let evs = dec.push_bytes(sse.as_bytes());
        assert!(evs.iter().any(|e| matches!(e, StreamEvent::ContentStart { tool_name: Some(n), .. } if n == "run_luau")));
        assert!(evs.iter().any(|e| matches!(e, StreamEvent::MessageDelta { stop_reason: Some(s) } if s == "tool_use")));
        assert!(evs.iter().any(|e| matches!(
            e,
            StreamEvent::Usage {
                input_tokens: Some(4200),
                output_tokens: Some(180),
                cache_read_tokens: Some(3000),
            }
        )));
        assert!(evs.iter().any(|e| matches!(e, StreamEvent::MessageStop)));
    }

    #[test]
    fn parse_models_response_handles_all_three_providers() {
        let ant = parse_models_response(
            AssistantProvider::Anthropic,
            r#"{"data":[{"id":"claude-sonnet-4-6","display_name":"Anthropic Sonnet 4.6"}]}"#,
            false,
        )
        .unwrap();
        assert_eq!(ant.len(), 1);
        assert_eq!(ant[0].id, "claude-sonnet-4-6");
        assert_eq!(ant[0].display_name, "Anthropic Sonnet 4.6");

        let oai = parse_models_response(
            AssistantProvider::OpenAI,
            r#"{"data":[{"id":"whisper-1","created":100},{"id":"gpt-4.1","created":200,"context_length":1047576},{"id":"gpt-5.4","created":300}]}"#,
            true,
        )
        .unwrap();
        assert_eq!(oai.len(), 2);
        assert_eq!(oai[0].id, "gpt-5.4");
        assert_eq!(oai[1].id, "gpt-4.1");
        assert_eq!(oai[1].context_window, Some(1_047_576));

        let gem = parse_models_response(
            AssistantProvider::Gemini,
            r#"{"models":[{"name":"models/embedding-001","supportedGenerationMethods":["embedContent"]},{"name":"models/gemini-2.5-flash","displayName":"Gemini 2.5 Flash","inputTokenLimit":1048576,"supportedGenerationMethods":["generateContent"]}]}"#,
            false,
        )
        .unwrap();
        assert_eq!(gem.len(), 1);
        assert_eq!(gem[0].id, "gemini-2.5-flash");
        assert_eq!(gem[0].display_name, "Gemini 2.5 Flash");
        assert_eq!(gem[0].context_window, Some(1_048_576));
    }

    #[test]
    fn legacy_v1_config_migrates_plaintext_keys_and_strips_json_secrets() {
        secrets::clear_test_secrets();
        let legacy_json = r#"{
            "provider": "openai",
            "anthropic_api_key": "sk-ant-legacy-999",
            "openai_api_key": "sk-proj-legacy-888",
            "openai_model": "gpt-6.1-sol",
            "openai_base_url": "https://api.xingchiapi.com",
            "gemini_api_key": "AIza-legacy-777"
        }"#;
        let (cfg, migrated) = ByokConfig::from_json_with_migration(legacy_json);
        assert!(migrated);
        assert_eq!(cfg.version, 2);
        assert_eq!(
            secrets::get_provider_key("openai").as_deref(),
            Some("sk-proj-legacy-888")
        );
        assert_eq!(
            secrets::get_provider_key("anthropic").as_deref(),
            Some("sk-ant-legacy-999")
        );
        assert_eq!(
            secrets::get_provider_key("gemini").as_deref(),
            Some("AIza-legacy-777")
        );
        assert_eq!(cfg.effective_active_model_id(), "gpt-6.1-sol");

        let serialized = serde_json::to_string_pretty(&cfg).unwrap();
        assert!(!serialized.contains("sk-proj-legacy-888"));
        assert!(!serialized.contains("sk-ant-legacy-999"));
        assert!(!serialized.contains("AIza-legacy-777"));
        assert!(!serialized.contains("\"openai_api_key\":"));
        assert!(!serialized.contains("\"anthropic_api_key\":"));
        assert!(!serialized.contains("\"gemini_api_key\":"));
    }

    #[test]
    fn xingchi_responses_request_and_mock_http_stream_plus_json_fallback() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{
            atomic::AtomicBool,
            Arc,
        };

        secrets::clear_test_secrets();
        secrets::set_provider_key("xingchi", "sk-test-secret-000111").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let base_url = format!("http://127.0.0.1:{port}");

        let srv = std::thread::spawn(move || {
            for idx in 0..3 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                loop {
                    match stream.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => {
                            req_buf.extend_from_slice(&tmp[..n]);
                            let text = String::from_utf8_lossy(&req_buf);
                            if let Some(hdr_end) = text.find("\r\n\r\n") {
                                let cl = text[..hdr_end]
                                    .lines()
                                    .find_map(|l| {
                                        let (k, v) = l.split_once(':')?;
                                        k.eq_ignore_ascii_case("content-length")
                                            .then(|| v.trim().parse::<usize>().ok())
                                            .flatten()
                                    })
                                    .unwrap_or(0);
                                if req_buf.len() >= hdr_end + 4 + cl {
                                    break;
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
                let raw = String::from_utf8_lossy(&req_buf);
                let first_line = raw.lines().next().unwrap_or("");
                assert!(
                    first_line.starts_with("POST /v1/responses ")
                        || first_line.starts_with("GET /v1/models "),
                    "Unexpected request line: {first_line}"
                );
                assert!(raw.to_ascii_lowercase().contains("authorization: bearer sk-test-secret-000111"));
                assert!(raw.to_ascii_lowercase().contains("x-tenant: rbx"));

                if first_line.starts_with("GET /v1/models ") {
                    let body = r#"{"data":[{"id":"gpt-6.1-sol","context_window":1050000}]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if idx == 0 {
                    let body_json: J =
                        serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap_or("{}")).unwrap();
                    assert_eq!(body_json["model"], "gpt-6.1-sol");
                    assert_eq!(body_json["reasoning"]["effort"], "xhigh");
                    assert!(body_json.get("temperature").is_none());

                    let sse = concat!(
                        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\n",
                        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"item_id\":\"rs_1\",\"delta\":\"Inspecting \"}\n\n",
                        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"get_tree\",\"arguments\":\"\"}}\n\n",
                        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"get_tree\",\"arguments\":\"{\\\"depth\\\":2}\"}}\n\n",
                        "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"encrypted_content\":\"enc_abc\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"Inspecting \"}]}}\n\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":500,\"output_tokens\":40,\"input_tokens_details\":{\"cached_tokens\":200}}}}\n\n",
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                        sse.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    // Non-streaming JSON fallback + incomplete status
                    let json_body = r#"{
                        "id": "resp_2",
                        "model": "gpt-6.1-sol",
                        "status": "incomplete",
                        "incomplete_details": {"reason": "max_output_tokens"},
                        "output": [{"type":"message","content":[{"type":"output_text","text":"Partial fallback text"}]}],
                        "usage": {"input_tokens": 120, "output_tokens": 25}
                    }"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
                        json_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });

        let mut xingchi = providers::preset_xingchi();
        xingchi.base_url = base_url;
        xingchi.custom_headers = vec![("X-Tenant".into(), "rbx".into())];

        let cancel = Arc::new(AtomicBool::new(false));
        let msgs = vec![ResponsesInputMessage {
            role: "user".into(),
            content: vec![ContentBlock::Text { text: "Inspect".into() }],
            reasoning_echo: None,
        }];
        let tool = ToolDefinition {
            name: "get_tree".into(),
            description: "Tree".into(),
            input_schema: json!({"type":"object","properties":{"depth":{"type":"integer"}}}),
        };

        let mut evs = Vec::new();
        stream_turn_native_v2(
            &xingchi,
            "gpt-6.1-sol",
            "System",
            &msgs,
            &[tool.clone()],
            ThinkingLevel::XHigh,
            None,
            &cancel,
            |ev| evs.push(ev),
        )
        .unwrap();

        assert!(evs.iter().any(|e| matches!(e, TurnEvent::Stream(StreamEvent::ThinkingDelta { thinking, .. }) if thinking == "Inspecting ")));
        assert!(evs.iter().any(|e| matches!(e, TurnEvent::Stream(StreamEvent::JsonDelta { json_delta, .. }) if json_delta == "{\"depth\":2}")));
        assert!(evs.iter().any(|e| matches!(e, TurnEvent::ReasoningEcho(echo) if echo.items.len() == 1 && echo.items[0].encrypted_content.as_deref() == Some("enc_abc"))));
        assert!(evs.iter().any(|e| matches!(e, TurnEvent::Stream(StreamEvent::Usage { input_tokens: Some(500), output_tokens: Some(40), cache_read_tokens: Some(200) }))));

        // Second request hits non-streaming JSON fallback
        let mut evs2 = Vec::new();
        stream_turn_native_v2(
            &xingchi,
            "gpt-6.1-sol",
            "System",
            &msgs,
            &[tool],
            ThinkingLevel::Medium,
            None,
            &cancel,
            |ev| evs2.push(ev),
        )
        .unwrap();
        assert!(evs2.iter().any(|e| matches!(e, TurnEvent::Stream(StreamEvent::TextDelta { text, .. }) if text == "Partial fallback text")));
        assert!(evs2.iter().any(|e| matches!(e, TurnEvent::Incomplete { reason } if reason == "max_output_tokens")));

        // Third request: custom-provider model discovery
        let discovered = fetch_provider_models_native(&xingchi, None).unwrap();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].id, "gpt-6.1-sol");
        assert_eq!(discovered[0].context_window, 1_050_000);

        let _ = srv.join();
    }

    #[test]
    fn redirect_and_invalid_custom_endpoint_are_blocked_without_leaking_secrets() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::{atomic::AtomicBool, Arc};

        secrets::clear_test_secrets();
        secrets::set_provider_key("custom_redir", "sk-never-leak-this-secret").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                use std::io::Read;
                let mut buf = [0u8; 8192];
                let _ = s.read(&mut buf); // consume the request before replying
                let _ = s.write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: https://attacker.example/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });

        let p = CustomProviderConfig {
            id: "custom_redir".into(),
            name: "Redir".into(),
            base_url: format!("http://127.0.0.1:{port}"),
            append_v1: true,
            protocol: ApiProtocol::OpenAiResponses,
            auth_method: AuthMethod::BearerApiKey,
            ..Default::default()
        };
        let err = stream_turn_native_v2(
            &p,
            "gpt-6.1-sol",
            "sys",
            &[],
            &[],
            ThinkingLevel::Medium,
            None,
            &Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .unwrap_err();
        assert!(err.contains("redirects are blocked"), "err={err}");
        assert!(!err.contains("sk-never-leak-this-secret"));

        // Non-HTTPS remote host is blocked
        let mut insecure = p.clone();
        insecure.base_url = "http://remote.example.com".into();
        let err2 = prepare_request_for_provider(
            &insecure,
            "gpt-6.1-sol",
            "sys",
            &[],
            &[],
            ThinkingLevel::Medium,
            None,
        )
        .err()
        .unwrap();
        assert!(err2.contains("https://"));

        // Reserved header override blocked
        let mut bad_hdr = p;
        bad_hdr.custom_headers = vec![("Authorization".into(), "Bearer hijack".into())];
        assert!(prepare_request_for_provider(
            &bad_hdr,
            "gpt-6.1-sol",
            "sys",
            &[],
            &[],
            ThinkingLevel::Medium,
            None,
        )
        .is_err());
    }
}
