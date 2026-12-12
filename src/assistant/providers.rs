//! Flexible custom provider & model architecture for Rustudio AI Assistant.
//!
//! Ported and adapted from OpenMinis (`ProviderTypes.swift`, `OpenAIProvider.swift`,
//! `LLMProviderFactory.swift`), supporting multiple simultaneous custom providers,
//! protocol selection (`OpenAiChatCompletions`, `OpenAiResponses`, `AnthropicMessages`, `Gemini`),
//! custom headers/auth methods, `/v1` normalization, model discovery + manual models,
//! and strict separation of secrets (stored via `secrets.rs`) from configuration JSON.

use serde::{Deserialize, Serialize};
use serde_json::Value as J;

use super::secrets;
use super::thinking::{self, ProtocolKind, ThinkingCapabilities, ThinkingLevel};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiProtocol {
    #[default]
    OpenAiChatCompletions,
    OpenAiResponses,
    AnthropicMessages,
    Gemini,
}

impl ApiProtocol {
    pub const ALL: [Self; 4] = [
        Self::OpenAiChatCompletions,
        Self::OpenAiResponses,
        Self::AnthropicMessages,
        Self::Gemini,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::OpenAiChatCompletions => "OpenAI Chat Completions",
            Self::OpenAiResponses => "OpenAI Responses API",
            Self::AnthropicMessages => "Anthropic Messages",
            Self::Gemini => "Google Gemini",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::OpenAiChatCompletions => "Chat Completions",
            Self::OpenAiResponses => "Responses API",
            Self::AnthropicMessages => "Anthropic",
            Self::Gemini => "Gemini",
        }
    }

    pub fn to_thinking_protocol(self) -> ProtocolKind {
        match self {
            Self::OpenAiChatCompletions => ProtocolKind::OpenAiChatCompletions,
            Self::OpenAiResponses => ProtocolKind::OpenAiResponses,
            Self::AnthropicMessages => ProtocolKind::AnthropicMessages,
            Self::Gemini => ProtocolKind::Gemini,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "header", rename_all = "snake_case")]
pub enum AuthMethod {
    #[default]
    BearerApiKey,
    AnthropicApiKey,
    GeminiApiKey,
    CustomHeader(String),
    OpenAiChatGptOAuth,
    None,
}

impl AuthMethod {
    pub fn label(&self) -> String {
        match self {
            Self::BearerApiKey => "API Key (Bearer)".into(),
            Self::AnthropicApiKey => "Anthropic Key (x-api-key)".into(),
            Self::GeminiApiKey => "Gemini Key (x-goog-api-key)".into(),
            Self::CustomHeader(h) => format!("Custom Header ({h})"),
            Self::OpenAiChatGptOAuth => "ChatGPT Subscription (OAuth)".into(),
            Self::None => "No Authentication".into(),
        }
    }

    pub fn is_oauth(&self) -> bool {
        matches!(self, Self::OpenAiChatGptOAuth)
    }

    pub fn needs_key_secret(&self) -> bool {
        matches!(
            self,
            Self::BearerApiKey
                | Self::AnthropicApiKey
                | Self::GeminiApiKey
                | Self::CustomHeader(_)
        )
    }

    pub fn billing_badge(&self) -> &'static str {
        match self {
            Self::OpenAiChatGptOAuth => "ChatGPT Plan (OAuth)",
            Self::None => "Local / No Key",
            Self::BearerApiKey
            | Self::AnthropicApiKey
            | Self::GeminiApiKey
            | Self::CustomHeader(_) => "API Key Billing",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelConfig {
    pub id: String,
    pub display_name: String,
    pub context_window: u32,
    pub max_output_tokens: u32,
    pub supports_reasoning: bool,
    pub supported_efforts: Vec<ThinkingLevel>,
    pub supports_vision: bool,
    pub supports_tools: bool,
    pub supports_streaming: bool,
    pub manual: bool,
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            display_name: String::new(),
            context_window: 128_000,
            max_output_tokens: 16_384,
            supports_reasoning: false,
            supported_efforts: Vec::new(),
            supports_vision: true,
            supports_tools: true,
            supports_streaming: true,
            manual: false,
        }
    }
}

impl ModelConfig {
    pub fn label(&self) -> &str {
        if self.display_name.trim().is_empty() {
            self.id.trim()
        } else {
            self.display_name.trim()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomProviderConfig {
    pub id: String,
    pub name: String,
    pub display_name: String,
    pub base_url: String,
    pub append_v1: bool,
    pub protocol: ApiProtocol,
    pub auth_method: AuthMethod,
    pub custom_headers: Vec<(String, String)>,
    pub models: Vec<ModelConfig>,
    pub default_model_id: String,
    pub enabled: bool,
    pub builtin: bool,
}

impl Default for CustomProviderConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            display_name: String::new(),
            base_url: "https://api.openai.com".into(),
            append_v1: true,
            protocol: ApiProtocol::OpenAiChatCompletions,
            auth_method: AuthMethod::BearerApiKey,
            custom_headers: Vec::new(),
            models: Vec::new(),
            default_model_id: String::new(),
            enabled: true,
            builtin: false,
        }
    }
}

impl CustomProviderConfig {
    pub fn effective_display_name(&self) -> &str {
        let dn = self.display_name.trim();
        if !dn.is_empty() {
            dn
        } else if !self.name.trim().is_empty() {
            self.name.trim()
        } else {
            self.id.as_str()
        }
    }

    pub fn env_var(&self) -> Option<&'static str> {
        match self.id.as_str() {
            "anthropic" => Some("ANTHROPIC_API_KEY"),
            "openai" => Some("OPENAI_API_KEY"),
            "gemini" => Some("GEMINI_API_KEY"),
            _ => None,
        }
    }

    /// Reads the stored credential for key-based providers from OS Keychain / Keyring
    /// (or env var fallback for built-in Anthropic/OpenAI/Gemini).
    /// NEVER reads an API key for `AuthMethod::OpenAiChatGptOAuth` (no silent API billing fallback).
    pub fn effective_api_key(&self) -> Option<String> {
        if !self.auth_method.needs_key_secret() {
            return None;
        }
        if let Some(k) = secrets::get_provider_key(&self.id) {
            return Some(k);
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(var) = self.env_var() {
            if let Ok(val) = std::env::var(var) {
                let t = val.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
        }
        None
    }

    pub fn has_credentials(&self, oauth_signed_in: bool) -> bool {
        match &self.auth_method {
            AuthMethod::OpenAiChatGptOAuth => oauth_signed_in,
            AuthMethod::None => true,
            _ => {
                if self.effective_api_key().is_some() {
                    return true;
                }
                self.protocol != ApiProtocol::Gemini
                    && secrets::is_loopback_url(&self.base_url)
            }
        }
    }

    pub fn find_model(&self, model_id: &str) -> Option<&ModelConfig> {
        let needle = model_id.trim();
        self.models.iter().find(|m| m.id == needle)
    }

    pub fn effective_model_config(&self, model_id: &str) -> ModelConfig {
        if let Some(m) = self.find_model(model_id) {
            return m.clone();
        }
        infer_model_defaults(self.protocol, &self.base_url, model_id, false)
    }

    pub fn thinking_capabilities(&self, model_id: &str) -> ThinkingCapabilities {
        let m = self.effective_model_config(model_id);
        let hint = if m.supports_reasoning {
            Some(true)
        } else if self.find_model(model_id).is_some() && !m.manual {
            // Discovered /models entries without capability metadata use catalog inference.
            None
        } else if self.find_model(model_id).is_some() {
            Some(false)
        } else {
            None
        };
        thinking::catalog_for_model(
            self.protocol.to_thinking_protocol(),
            &self.base_url,
            &m.id,
            hint,
            &m.supported_efforts,
        )
    }

    pub fn endpoint_url(&self, suffix: &str) -> String {
        resolve_endpoint(&self.base_url, self.append_v1, suffix)
    }

    pub fn generation_url(&self, model_id: &str) -> String {
        match self.protocol {
            ApiProtocol::OpenAiChatCompletions => self.endpoint_url("chat/completions"),
            ApiProtocol::OpenAiResponses => self.endpoint_url("responses"),
            ApiProtocol::AnthropicMessages => self.endpoint_url("messages"),
            ApiProtocol::Gemini => {
                let base = self.base_url.trim().trim_end_matches('/');
                if base.ends_with("/v1beta") || base.ends_with("/v1") {
                    format!("{base}/models/{model_id}:streamGenerateContent?alt=sse")
                } else {
                    format!("{base}/v1beta/models/{model_id}:streamGenerateContent?alt=sse")
                }
            }
        }
    }

    pub fn models_url(&self) -> Option<(String, bool)> {
        let base = self.base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return None;
        }
        match self.protocol {
            ApiProtocol::OpenAiChatCompletions | ApiProtocol::OpenAiResponses => {
                let url = resolve_endpoint(base, self.append_v1, "models");
                let is_official = base.to_ascii_lowercase().contains("api.openai.com");
                Some((url, is_official))
            }
            ApiProtocol::AnthropicMessages => {
                let url = resolve_endpoint(base, self.append_v1, "models?limit=100");
                Some((url, false))
            }
            ApiProtocol::Gemini => {
                let url = if base.ends_with("/v1beta") || base.ends_with("/v1") {
                    format!("{base}/models?pageSize=200")
                } else {
                    format!("{base}/v1beta/models?pageSize=200")
                };
                Some((url, false))
            }
        }
    }
}

/// Strips a trailing `/v1` or `/v1/` from a base URL (ported from OpenMinis `OpenAIProvider.swift:11`).
pub fn strip_v1_suffix(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    if let Some(prefix) = trimmed.strip_suffix("/v1") {
        return prefix.trim_end_matches('/').to_string();
    }
    if let Some(prefix) = trimmed.strip_suffix("/V1") {
        return prefix.trim_end_matches('/').to_string();
    }
    trimmed.to_string()
}

/// Resolves an API endpoint URL while preventing double `/v1/v1` and honoring `append_v1`
/// (ported from OpenMinis `OpenAIProvider.swift:18-26`).
pub fn resolve_endpoint(base_url: &str, append_v1: bool, suffix: &str) -> String {
    let clean_suffix = suffix.trim_start_matches('/');
    let base = base_url.trim().trim_end_matches('/');
    if append_v1 {
        let root = strip_v1_suffix(base);
        format!("{root}/v1/{clean_suffix}")
    } else {
        format!("{base}/{clean_suffix}")
    }
}

/// Infers sensible context window, max output, and capabilities from a model ID.
pub fn infer_model_defaults(
    protocol: ApiProtocol,
    base_url: &str,
    model_id: &str,
    manual: bool,
) -> ModelConfig {
    let id = model_id.trim().to_string();
    let lc = id.to_ascii_lowercase();
    let dash = lc.replace('.', "-");

    let (context_window, max_output_tokens) = if dash.contains("gpt-6-1-sol")
        || dash.contains("gpt-6-sol")
        || dash.contains("gpt-6-luna")
        || dash.contains("gpt-6-astra")
    {
        (1_050_000, 128_000)
    } else if lc.contains("gpt-4.1") {
        (1_047_576, 32_768)
    } else if lc.contains("gpt-5") {
        (400_000, 128_000)
    } else if lc.contains("claude") {
        if lc.contains("1m") {
            (1_000_000, 64_000)
        } else {
            (200_000, 16_384)
        }
    } else if lc.contains("gemini") {
        if lc.contains("1.5-pro") {
            (2_097_152, 8_192)
        } else {
            (1_048_576, 65_536)
        }
    } else if lc.starts_with("o1") || lc.starts_with("o3") || lc.starts_with("o4") {
        (200_000, 100_000)
    } else {
        (128_000, 16_384)
    };

    let caps = thinking::catalog_for_model(
        protocol.to_thinking_protocol(),
        base_url,
        &id,
        None,
        &[],
    );
    ModelConfig {
        display_name: id.clone(),
        id,
        context_window,
        max_output_tokens,
        supports_reasoning: caps.supports_any(),
        supported_efforts: caps.supported,
        supports_vision: !lc.contains("o1-mini"),
        supports_tools: true,
        supports_streaming: true,
        manual,
    }
}

pub fn builtin_anthropic() -> CustomProviderConfig {
    CustomProviderConfig {
        id: "anthropic".into(),
        name: "Anthropic".into(),
        display_name: "Anthropic (Claude API)".into(),
        base_url: "https://api.anthropic.com".into(),
        append_v1: true,
        protocol: ApiProtocol::AnthropicMessages,
        auth_method: AuthMethod::AnthropicApiKey,
        custom_headers: Vec::new(),
        models: Vec::new(),
        default_model_id: String::new(),
        enabled: true,
        builtin: true,
    }
}

pub fn builtin_openai() -> CustomProviderConfig {
    CustomProviderConfig {
        id: "openai".into(),
        name: "OpenAI".into(),
        display_name: "OpenAI / Compatible".into(),
        base_url: "https://api.openai.com".into(),
        append_v1: true,
        protocol: ApiProtocol::OpenAiChatCompletions,
        auth_method: AuthMethod::BearerApiKey,
        custom_headers: Vec::new(),
        models: Vec::new(),
        default_model_id: String::new(),
        enabled: true,
        builtin: true,
    }
}

pub fn builtin_gemini() -> CustomProviderConfig {
    CustomProviderConfig {
        id: "gemini".into(),
        name: "Gemini".into(),
        display_name: "Google Gemini".into(),
        base_url: "https://generativelanguage.googleapis.com".into(),
        append_v1: false,
        protocol: ApiProtocol::Gemini,
        auth_method: AuthMethod::GeminiApiKey,
        custom_headers: Vec::new(),
        models: Vec::new(),
        default_model_id: String::new(),
        enabled: true,
        builtin: true,
    }
}

pub fn builtin_openai_chatgpt_oauth() -> CustomProviderConfig {
    let models = [
        infer_model_defaults(
            ApiProtocol::OpenAiResponses,
            "https://api.openai.com",
            "gpt-5.4",
            true,
        ),
        infer_model_defaults(
            ApiProtocol::OpenAiResponses,
            "https://api.openai.com",
            "gpt-5.3-codex",
            true,
        ),
        infer_model_defaults(
            ApiProtocol::OpenAiResponses,
            "https://api.openai.com",
            "gpt-5.2-codex",
            true,
        ),
    ];
    CustomProviderConfig {
        id: "openai_chatgpt_oauth".into(),
        name: "OpenAI Codex (ChatGPT)".into(),
        display_name: "OpenAI Codex (ChatGPT Subscription)".into(),
        base_url: "https://api.openai.com".into(),
        append_v1: true,
        protocol: ApiProtocol::OpenAiResponses,
        auth_method: AuthMethod::OpenAiChatGptOAuth,
        custom_headers: Vec::new(),
        models: models.into_iter().collect(),
        default_model_id: "gpt-5.4".into(),
        enabled: true,
        builtin: true,
    }
}

/// Official Xingchi preset configuration (NO API key stored here — entered securely by user).
pub fn preset_xingchi() -> CustomProviderConfig {
    CustomProviderConfig {
        id: "xingchi".into(),
        name: "Xingchi".into(),
        display_name: "Xingchi (GPT-6.1 Sol)".into(),
        base_url: "https://api.xingchiapi.com".into(),
        append_v1: true,
        protocol: ApiProtocol::OpenAiResponses,
        auth_method: AuthMethod::BearerApiKey,
        custom_headers: Vec::new(),
        models: vec![ModelConfig {
            id: "gpt-6.1-sol".into(),
            display_name: "GPT-6.1 Sol".into(),
            context_window: 1_050_000,
            max_output_tokens: 128_000,
            supports_reasoning: true,
            supported_efforts: vec![
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
                ThinkingLevel::XHigh,
                ThinkingLevel::Max,
            ],
            supports_vision: true,
            supports_tools: true,
            supports_streaming: true,
            manual: true,
        }],
        default_model_id: "gpt-6.1-sol".into(),
        enabled: true,
        builtin: false,
    }
}

pub fn default_providers() -> Vec<CustomProviderConfig> {
    vec![
        builtin_anthropic(),
        builtin_openai(),
        builtin_gemini(),
        builtin_openai_chatgpt_oauth(),
    ]
}

/// Parses model discovery responses for all protocols, including SIWC `models: [{slug, ...}]`
/// and standard OpenAI `data: [{id, ...}]`.
pub fn parse_discovered_models(
    protocol: ApiProtocol,
    base_url: &str,
    body: &str,
    is_official_openai: bool,
) -> Result<Vec<ModelConfig>, String> {
    let v: J = serde_json::from_str(body)
        .map_err(|e| format!("Invalid {} models response: {e}", protocol.short_label()))?;
    match protocol {
        ApiProtocol::AnthropicMessages => {
            let arr = v
                .get("data")
                .and_then(|d| d.as_array())
                .ok_or("Missing 'data' in Anthropic models response")?;
            let mut out = Vec::new();
            for item in arr {
                let Some(id) = item.get("id").and_then(|s| s.as_str()).filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let mut m = infer_model_defaults(protocol, base_url, id, false);
                if let Some(dn) = item
                    .get("display_name")
                    .and_then(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                {
                    m.display_name = dn.to_string();
                }
                if let Some(cw) = item
                    .get("inputTokenLimit")
                    .or_else(|| item.get("context_window"))
                    .or_else(|| item.get("max_input_tokens"))
                    .and_then(|n| n.as_u64())
                    .filter(|&n| n > 0)
                {
                    m.context_window = cw.min(u32::MAX as u64) as u32;
                }
                out.push(m);
            }
            Ok(out)
        }
        ApiProtocol::OpenAiChatCompletions | ApiProtocol::OpenAiResponses => {
            if let Some(arr) = v.get("models").and_then(|d| d.as_array()) {
                // OpenAI SIWC /models schema: {"models": [{"slug": "...", "display_name": "...", "visibility": "list"}]}
                let mut out = Vec::new();
                for item in arr {
                    if let Some(vis) = item.get("visibility").and_then(|s| s.as_str()) {
                        if vis != "list" {
                            continue;
                        }
                    }
                    let Some(id) = item
                        .get("slug")
                        .or_else(|| item.get("id"))
                        .and_then(|s| s.as_str())
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    let mut m = infer_model_defaults(protocol, base_url, id, false);
                    if let Some(dn) = item
                        .get("display_name")
                        .or_else(|| item.get("name"))
                        .and_then(|s| s.as_str())
                        .filter(|s| !s.is_empty())
                    {
                        m.display_name = dn.to_string();
                    }
                    if let Some(cw) = item
                        .get("context_window")
                        .or_else(|| item.get("context_length"))
                        .and_then(|n| n.as_u64())
                        .filter(|&n| n > 0)
                    {
                        m.context_window = cw.min(u32::MAX as u64) as u32;
                    }
                    out.push(m);
                }
                return Ok(out);
            }

            let arr = v
                .get("data")
                .and_then(|d| d.as_array())
                .ok_or("Missing 'data' (or 'models') in OpenAI models response")?;
            let mut rows: Vec<(i64, ModelConfig)> = Vec::new();
            for item in arr {
                let Some(id) = item.get("id").and_then(|s| s.as_str()).filter(|s| !s.is_empty())
                else {
                    continue;
                };
                if is_official_openai && is_non_chat_openai_model(id) {
                    continue;
                }
                let created = item.get("created").and_then(|n| n.as_i64()).unwrap_or(0);
                let mut m = infer_model_defaults(protocol, base_url, id, false);
                if let Some(dn) = item
                    .get("name")
                    .or_else(|| item.get("display_name"))
                    .and_then(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                {
                    m.display_name = dn.to_string();
                }
                if let Some(cw) = item
                    .get("context_length")
                    .or_else(|| item.get("context_window"))
                    .or_else(|| item.get("max_context_length"))
                    .or_else(|| item.pointer("/top_provider/context_length"))
                    .and_then(|n| n.as_u64())
                    .filter(|&n| n > 0)
                {
                    m.context_window = cw.min(u32::MAX as u64) as u32;
                }
                if let Some(mo) = item
                    .get("max_output_tokens")
                    .or_else(|| item.get("max_completion_tokens"))
                    .and_then(|n| n.as_u64())
                    .filter(|&n| n > 0)
                {
                    m.max_output_tokens = mo.min(u32::MAX as u64) as u32;
                }
                rows.push((created, m));
            }
            rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id)));
            Ok(rows.into_iter().map(|(_, m)| m).collect())
        }
        ApiProtocol::Gemini => {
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
                        methods.iter().any(|x| x.as_str() == Some("generateContent"))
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
                let mut m = infer_model_defaults(protocol, base_url, id, false);
                if let Some(dn) = item
                    .get("displayName")
                    .and_then(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                {
                    m.display_name = dn.to_string();
                }
                if let Some(cw) = item
                    .get("inputTokenLimit")
                    .or_else(|| item.get("context_window"))
                    .and_then(|n| n.as_u64())
                    .filter(|&n| n > 0)
                {
                    m.context_window = cw.min(u32::MAX as u64) as u32;
                }
                if let Some(mo) = item
                    .get("outputTokenLimit")
                    .and_then(|n| n.as_u64())
                    .filter(|&n| n > 0)
                {
                    m.max_output_tokens = mo.min(u32::MAX as u64) as u32;
                }
                out.push(m);
            }
            out.reverse();
            Ok(out)
        }
    }
}

/// Merges newly discovered models into `existing`, keeping all manually configured models
/// and their capability/window overrides intact.
pub fn merge_discovered_models(existing: &[ModelConfig], discovered: Vec<ModelConfig>) -> Vec<ModelConfig> {
    let mut out: Vec<ModelConfig> = existing.iter().filter(|m| m.manual).cloned().collect();
    for dm in discovered {
        if out.iter().any(|m| m.id == dm.id) {
            continue;
        }
        out.push(dm);
    }
    out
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_and_resolve_endpoint_prevents_double_v1() {
        assert_eq!(strip_v1_suffix("https://api.xingchiapi.com/v1/"), "https://api.xingchiapi.com");
        assert_eq!(
            resolve_endpoint("https://api.xingchiapi.com", true, "responses"),
            "https://api.xingchiapi.com/v1/responses"
        );
        assert_eq!(
            resolve_endpoint("https://api.xingchiapi.com/v1", true, "/responses"),
            "https://api.xingchiapi.com/v1/responses"
        );
        assert_eq!(
            resolve_endpoint("https://custom.example.com/proxy", false, "responses"),
            "https://custom.example.com/proxy/responses"
        );
    }

    #[test]
    fn xingchi_preset_has_expected_config_and_zero_hardcoded_secret() {
        secrets::clear_test_secrets();
        let xingchi = preset_xingchi();
        assert_eq!(xingchi.name, "Xingchi");
        assert_eq!(xingchi.base_url, "https://api.xingchiapi.com");
        assert_eq!(xingchi.protocol, ApiProtocol::OpenAiResponses);
        assert_eq!(xingchi.generation_url("gpt-6.1-sol"), "https://api.xingchiapi.com/v1/responses");
        let m = xingchi.find_model("gpt-6.1-sol").unwrap();
        assert_eq!(m.context_window, 1_050_000);
        assert_eq!(m.max_output_tokens, 128_000);
        assert!(m.supports_reasoning);
        assert_eq!(
            m.supported_efforts,
            vec![
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
                ThinkingLevel::XHigh,
                ThinkingLevel::Max
            ]
        );
        // No hardcoded API key.
        assert!(xingchi.effective_api_key().is_none());
        let json = serde_json::to_string(&xingchi).unwrap();
        assert!(!json.contains("\"api_key\":"));
    }

    #[test]
    fn merge_discovered_models_preserves_manual_overrides() {
        let xingchi = preset_xingchi();
        let discovered = parse_discovered_models(
            ApiProtocol::OpenAiResponses,
            "https://api.xingchiapi.com",
            r#"{"data":[{"id":"gpt-6.1-sol","created":200},{"id":"gpt-5.4","created":300}]}"#,
            false,
        )
        .unwrap();
        let merged = merge_discovered_models(&xingchi.models, discovered);
        assert_eq!(merged.len(), 2);
        let sol = merged.iter().find(|m| m.id == "gpt-6.1-sol").unwrap();
        assert!(sol.manual);
        assert_eq!(sol.context_window, 1_050_000);
        assert_eq!(sol.max_output_tokens, 128_000);
    }

    #[test]
    fn parse_siwc_models_response_filters_visibility() {
        let models = parse_discovered_models(
            ApiProtocol::OpenAiResponses,
            "https://api.openai.com",
            r#"{"models":[{"slug":"gpt-5.4","display_name":"GPT-5.4","visibility":"list"},{"slug":"hidden-internal","visibility":"hide"}]}"#,
            true,
        )
        .unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "gpt-5.4");
        assert_eq!(models[0].display_name, "GPT-5.4");
    }

    #[test]
    fn oauth_provider_never_falls_back_to_api_key() {
        secrets::clear_test_secrets();
        secrets::set_provider_key("openai_chatgpt_oauth", "sk-should-never-be-used").unwrap();
        let p = builtin_openai_chatgpt_oauth();
        assert!(p.effective_api_key().is_none());
        assert!(!p.has_credentials(false));
        assert!(p.has_credentials(true));
    }
}
