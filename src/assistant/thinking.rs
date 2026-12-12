//! Thinking and reasoning level catalog, capability resolution, and wire encoders.
//!
//! Ported and adapted from OpenMinis (`ThinkingLevelCatalog.swift`,
//! `ThinkingRuleResolver.swift`, `OpenAIAgentProvider.swift`, `AnthropicAgentProvider.swift`,
//! `GeminiProvider.swift`), plus official OpenAI GPT-6.1 Sol / Responses API rules.
//!
//! Key guarantees:
//! - Only model- and provider-supported levels are offered in the UI selector.
//! - Requested or persisted levels that a newly selected model does not support are clamped
//!   gracefully to the closest valid level (or omitted entirely when unsupported).
//! - For GPT-6.1 Sol (`gpt-6.1-sol`), only `low`, `medium`, `high`, `xhigh`, and `max` are
//!   valid; `"none"` / `"minimal"` and `temperature` / `top_p` are never sent.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value as J};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingLevel {
    #[default]
    Off,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl ThinkingLevel {
    pub const ALL: [Self; 7] = [
        Self::Off,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];

    pub fn is_active(self) -> bool {
        !matches!(self, Self::Off)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Minimal => "Minimal",
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
            Self::XHigh => "Extra High",
            Self::Max => "Maximum",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Minimal => "Min",
            Self::Low => "Low",
            Self::Medium => "Med",
            Self::High => "High",
            Self::XHigh => "XHigh",
            Self::Max => "Max",
        }
    }

    pub fn wire_str(self) -> &'static str {
        match self {
            Self::Off => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    fn rank(self) -> usize {
        match self {
            Self::Off => 0,
            Self::Minimal => 1,
            Self::Low => 2,
            Self::Medium => 3,
            Self::High => 4,
            Self::XHigh => 5,
            Self::Max => 6,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtocolKind {
    OpenAiChatCompletions,
    OpenAiResponses,
    AnthropicMessages,
    Gemini,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThinkingCapabilities {
    pub supported: Vec<ThinkingLevel>,
    pub default_level: ThinkingLevel,
    pub allows_temperature_when_active: bool,
    pub explicit_off_effort: Option<&'static str>,
}

impl ThinkingCapabilities {
    pub fn none() -> Self {
        Self {
            supported: Vec::new(),
            default_level: ThinkingLevel::Off,
            allows_temperature_when_active: true,
            explicit_off_effort: None,
        }
    }

    pub fn supports_any(&self) -> bool {
        !self.supported.is_empty()
    }
}

fn normalize_id(model_id: &str) -> String {
    model_id
        .trim()
        .to_ascii_lowercase()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string()
}

/// Computes exact thinking/reasoning capabilities for a model and endpoint.
///
/// Explicit `model_supports_reasoning == Some(false)` disables thinking regardless of name.
/// Non-empty `configured_efforts` (from custom provider/model config) overrides the catalog.
pub fn catalog_for_model(
    protocol: ProtocolKind,
    base_url: &str,
    model_id: &str,
    model_supports_reasoning: Option<bool>,
    configured_efforts: &[ThinkingLevel],
) -> ThinkingCapabilities {
    if model_supports_reasoning == Some(false) {
        return ThinkingCapabilities::none();
    }

    let url_lc = base_url.trim().to_ascii_lowercase();
    if url_lc.contains("mistral.ai") {
        // Mistral rejects `reasoning` parameters with 422 extra_forbidden.
        return ThinkingCapabilities::none();
    }

    let nid = normalize_id(model_id);
    let dash_id = nid.replace('.', "-");
    let is_official_openai = url_lc.contains("api.openai.com") || url_lc.is_empty();

    if !configured_efforts.is_empty() {
        let mut supported = Vec::new();
        for &lvl in configured_efforts {
            if !supported.contains(&lvl) {
                supported.push(lvl);
            }
        }
        supported.sort_by_key(|l| l.rank());
        let default_level = if supported.contains(&ThinkingLevel::Medium) {
            ThinkingLevel::Medium
        } else {
            supported
                .iter()
                .copied()
                .find(|l| l.is_active())
                .unwrap_or(ThinkingLevel::Off)
        };
        let allows_temp = match protocol {
            ProtocolKind::OpenAiResponses | ProtocolKind::OpenAiChatCompletions => false,
            ProtocolKind::AnthropicMessages | ProtocolKind::Gemini => true,
        };
        return ThinkingCapabilities {
            supported,
            default_level,
            allows_temperature_when_active: allows_temp,
            explicit_off_effort: None,
        };
    }

    // 1. OpenAI GPT-6 / GPT-5.6 Sol/Luna/Terra/Astra families (from ThinkingLevelCatalog.swift & GPT-6.1 Sol docs)
    if dash_id.starts_with("gpt-6-1-sol")
        || dash_id.starts_with("gpt-6-sol")
        || dash_id.starts_with("gpt-6-luna")
        || dash_id.starts_with("gpt-6-astra")
        || dash_id.starts_with("gpt-5-6-sol")
        || dash_id.starts_with("gpt-5-6-terra")
        || dash_id.starts_with("gpt-5-6-luna")
    {
        return ThinkingCapabilities {
            supported: vec![
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
                ThinkingLevel::XHigh,
                ThinkingLevel::Max,
            ],
            default_level: ThinkingLevel::Medium,
            allows_temperature_when_active: false,
            explicit_off_effort: None,
        };
    }

    // 2. GPT-5.5 / GPT-5.4 / GPT-5.3 / GPT-5.2 families
    if dash_id.starts_with("gpt-5-5")
        || dash_id.starts_with("gpt-5-4")
        || dash_id.starts_with("gpt-5-3")
        || dash_id.starts_with("gpt-5-2")
    {
        let is_codex = dash_id.contains("codex");
        let mut levels = if is_codex {
            vec![
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
                ThinkingLevel::XHigh,
            ]
        } else {
            vec![
                ThinkingLevel::Off,
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
                ThinkingLevel::XHigh,
            ]
        };
        if dash_id.contains("pro") {
            levels.retain(|l| l.is_active());
        }
        return ThinkingCapabilities {
            supported: levels,
            default_level: ThinkingLevel::Medium,
            allows_temperature_when_active: false,
            explicit_off_effort: (!is_codex && (is_official_openai || protocol == ProtocolKind::OpenAiResponses))
                .then_some("none"),
        };
    }

    // 3. GPT-5.1 family
    if dash_id.starts_with("gpt-5-1") {
        let is_codex = dash_id.contains("codex");
        let levels = if is_codex {
            vec![ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High]
        } else {
            vec![
                ThinkingLevel::Off,
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
            ]
        };
        return ThinkingCapabilities {
            supported: levels,
            default_level: ThinkingLevel::Medium,
            allows_temperature_when_active: false,
            explicit_off_effort: (!is_codex).then_some("none"),
        };
    }

    // 4. Base GPT-5 family (supports minimal..high)
    if dash_id == "gpt-5" || dash_id.starts_with("gpt-5-") {
        return ThinkingCapabilities {
            supported: vec![
                ThinkingLevel::Minimal,
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
            ],
            default_level: ThinkingLevel::Medium,
            allows_temperature_when_active: false,
            explicit_off_effort: None,
        };
    }

    // 5. OpenAI o-series (o1, o3, o4-mini)
    if dash_id.starts_with("o1") || dash_id.starts_with("o3") || dash_id.starts_with("o4-mini") {
        return ThinkingCapabilities {
            supported: vec![ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High],
            default_level: ThinkingLevel::Medium,
            allows_temperature_when_active: false,
            explicit_off_effort: None,
        };
    }

    // 6. Anthropic Claude models
    if dash_id.contains("claude") {
        let is_opus_high = dash_id.starts_with("claude-opus-4-6")
            || dash_id.starts_with("claude-opus-4-7")
            || dash_id.starts_with("claude-opus-5");
        let is_sonnet_5 = dash_id.starts_with("claude-sonnet-5");
        let is_adaptive_sonnet = dash_id.starts_with("claude-sonnet-4-6");
        if is_opus_high || is_sonnet_5 {
            return ThinkingCapabilities {
                supported: vec![
                    ThinkingLevel::Off,
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                    ThinkingLevel::Max,
                ],
                default_level: ThinkingLevel::Medium,
                allows_temperature_when_active: true,
                explicit_off_effort: None,
            };
        }
        if is_adaptive_sonnet {
            return ThinkingCapabilities {
                supported: vec![
                    ThinkingLevel::Off,
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                ],
                default_level: ThinkingLevel::Medium,
                allows_temperature_when_active: true,
                explicit_off_effort: None,
            };
        }
        let has_budget_thinking = dash_id.contains("claude-3-7")
            || dash_id.contains("claude-sonnet-4")
            || dash_id.contains("claude-opus-4")
            || dash_id.contains("claude-haiku-4-5");
        if has_budget_thinking {
            return ThinkingCapabilities {
                supported: vec![
                    ThinkingLevel::Off,
                    ThinkingLevel::Minimal,
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                    ThinkingLevel::Max,
                ],
                default_level: ThinkingLevel::Medium,
                allows_temperature_when_active: true,
                explicit_off_effort: None,
            };
        }
        return ThinkingCapabilities::none();
    }

    // 7. Google Gemini models
    if dash_id.contains("gemini") {
        if dash_id.contains("gemini-3") {
            return ThinkingCapabilities {
                supported: vec![
                    ThinkingLevel::Minimal,
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                ],
                default_level: ThinkingLevel::Medium,
                allows_temperature_when_active: true,
                explicit_off_effort: None,
            };
        }
        if dash_id.contains("gemini-2-5") {
            return ThinkingCapabilities {
                supported: vec![
                    ThinkingLevel::Off,
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                ],
                default_level: ThinkingLevel::Medium,
                allows_temperature_when_active: true,
                explicit_off_effort: None,
            };
        }
        return ThinkingCapabilities::none();
    }

    // 8. Third-party reasoning families (DeepSeek V4 / R1, Qwen3, Seed, MiMo)
    if dash_id.contains("deepseek-v4") || dash_id.contains("deepseek-flash") {
        return ThinkingCapabilities {
            supported: vec![ThinkingLevel::Low, ThinkingLevel::High, ThinkingLevel::Max],
            default_level: ThinkingLevel::High,
            allows_temperature_when_active: true,
            explicit_off_effort: None,
        };
    }
    if dash_id.contains("deepseek-r1")
        || dash_id.contains("deepseek-reasoner")
        || dash_id.contains("qwq")
        || dash_id.contains("mimo")
    {
        return ThinkingCapabilities {
            supported: vec![
                ThinkingLevel::Off,
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
            ],
            default_level: ThinkingLevel::Medium,
            allows_temperature_when_active: true,
            explicit_off_effort: None,
        };
    }

    // 9. Explicit opt-in on a custom model without a built-in rule
    if model_supports_reasoning == Some(true) {
        return ThinkingCapabilities {
            supported: vec![
                ThinkingLevel::Off,
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
            ],
            default_level: ThinkingLevel::Medium,
            allows_temperature_when_active: protocol != ProtocolKind::OpenAiResponses,
            explicit_off_effort: None,
        };
    }

    ThinkingCapabilities::none()
}

/// Resolves a requested thinking level against `caps`, never returning an unsupported level.
///
/// - If `caps.supported` is empty, returns `None` (no thinking parameter should be sent).
/// - If `requested` is supported directly, returns `Some(requested)`.
/// - Otherwise clamps gracefully: `Off` snaps to lowest active tier when model cannot disable
///   reasoning (e.g. `gpt-6.1-sol`); active unsupported levels snap to the nearest lower
///   supported tier (or lowest active tier if below minimum).
pub fn resolve_thinking_level(
    requested: ThinkingLevel,
    caps: &ThinkingCapabilities,
) -> Option<ThinkingLevel> {
    if caps.supported.is_empty() {
        return None;
    }
    if caps.supported.contains(&requested) {
        return Some(requested);
    }
    if !requested.is_active() {
        return caps
            .supported
            .iter()
            .copied()
            .find(|l| l.is_active())
            .or_else(|| caps.supported.first().copied());
    }
    let target_rank = requested.rank();
    caps.supported
        .iter()
        .copied()
        .filter(|l| l.is_active() && l.rank() <= target_rank)
        .max_by_key(|l| l.rank())
        .or_else(|| {
            caps.supported
                .iter()
                .copied()
                .filter(|l| l.is_active())
                .min_by_key(|l| l.rank())
        })
        .or_else(|| caps.supported.first().copied())
}

/// Applies Responses API reasoning parameters cleanly to `body`.
pub fn apply_openai_responses_thinking(
    body: &mut J,
    resolved: Option<ThinkingLevel>,
    caps: &ThinkingCapabilities,
    is_siwc_oauth: bool,
) {
    let Some(level) = resolved else {
        return;
    };
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    if level.is_active() {
        obj.insert(
            "reasoning".into(),
            json!({
                "effort": level.wire_str(),
                "summary": "auto"
            }),
        );
        obj.insert("include".into(), json!(["reasoning.encrypted_content"]));
        if !caps.allows_temperature_when_active {
            obj.remove("temperature");
            obj.remove("top_p");
            obj.remove("logprobs");
            obj.remove("top_logprobs");
        }
    } else if !is_siwc_oauth {
        if let Some(off) = caps.explicit_off_effort {
            obj.insert("reasoning".into(), json!({ "effort": off }));
        }
    }
}

/// Applies Chat Completions reasoning parameters cleanly to `body`.
pub fn apply_openai_chat_thinking(
    body: &mut J,
    base_url: &str,
    resolved: Option<ThinkingLevel>,
    caps: &ThinkingCapabilities,
) {
    if base_url.to_ascii_lowercase().contains("mistral.ai") {
        return;
    }
    let Some(level) = resolved else {
        return;
    };
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    if level.is_active() {
        obj.insert("reasoning_effort".into(), json!(level.wire_str()));
        if !caps.allows_temperature_when_active {
            obj.remove("temperature");
            obj.remove("top_p");
            obj.remove("logprobs");
            obj.remove("top_logprobs");
        }
    } else if let Some(off) = caps.explicit_off_effort {
        obj.insert("reasoning_effort".into(), json!(off));
    }
}

/// Applies Anthropic Messages thinking parameters, ensuring `budget_tokens < max_tokens`.
pub fn apply_anthropic_thinking(
    body: &mut J,
    model_id: &str,
    resolved: Option<ThinkingLevel>,
    max_tokens: u32,
) {
    let Some(level) = resolved else {
        return;
    };
    if !level.is_active() {
        return;
    }
    let nid = normalize_id(model_id).replace('.', "-");
    let is_adaptive = nid.starts_with("claude-opus-4-6")
        || nid.starts_with("claude-sonnet-4-6")
        || nid.starts_with("claude-opus-4-7")
        || nid.starts_with("claude-opus-5")
        || nid.starts_with("claude-sonnet-5");
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    if is_adaptive {
        obj.insert("thinking".into(), json!({ "type": "adaptive" }));
        let effort = match level {
            ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::High | ThinkingLevel::XHigh => "high",
            ThinkingLevel::Max => {
                if nid.starts_with("claude-sonnet-4-6") {
                    "high"
                } else {
                    "max"
                }
            }
            ThinkingLevel::Off => return,
        };
        obj.insert("output_config".into(), json!({ "effort": effort }));
    } else {
        let desired_budget: u32 = match level {
            ThinkingLevel::Off => return,
            ThinkingLevel::Minimal => 1_024,
            ThinkingLevel::Low => 2_048,
            ThinkingLevel::Medium => 6_144,
            ThinkingLevel::High => 12_288,
            ThinkingLevel::XHigh | ThinkingLevel::Max => 24_576,
        };
        let eff_max = max_tokens.max(desired_budget.saturating_add(1_024));
        let budget = desired_budget.min(eff_max.saturating_sub(1_024)).max(1_024);
        obj.insert("max_tokens".into(), json!(eff_max));
        obj.insert(
            "thinking".into(),
            json!({ "type": "enabled", "budget_tokens": budget }),
        );
    }
    obj.remove("temperature");
}

/// Applies Gemini `generationConfig.thinkingConfig` parameters cleanly to `body`.
pub fn apply_gemini_thinking(body: &mut J, model_id: &str, resolved: Option<ThinkingLevel>) {
    let Some(level) = resolved else {
        return;
    };
    let nid = normalize_id(model_id).replace('.', "-");
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let thinking_cfg = if nid.contains("gemini-3") {
        let g_lvl = match level {
            ThinkingLevel::Off | ThinkingLevel::Minimal => "MINIMAL",
            ThinkingLevel::Low => "LOW",
            ThinkingLevel::Medium => "MEDIUM",
            ThinkingLevel::High | ThinkingLevel::XHigh | ThinkingLevel::Max => "HIGH",
        };
        json!({
            "thinkingLevel": g_lvl,
            "includeThoughts": true
        })
    } else if nid.contains("gemini-2-5") {
        let budget: i32 = match level {
            ThinkingLevel::Off => 0,
            ThinkingLevel::Minimal | ThinkingLevel::Low => 1_024,
            ThinkingLevel::Medium => 8_192,
            ThinkingLevel::High | ThinkingLevel::XHigh | ThinkingLevel::Max => 24_576,
        };
        json!({
            "thinkingBudget": budget,
            "includeThoughts": budget > 0
        })
    } else {
        return;
    };
    let gen_cfg = obj
        .entry("generationConfig")
        .or_insert_with(|| json!({}));
    if let Some(gc) = gen_cfg.as_object_mut() {
        gc.insert("thinkingConfig".into(), thinking_cfg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpt_6_1_sol_exposes_only_supported_levels_and_never_sends_minimal_or_temp() {
        let caps = catalog_for_model(
            ProtocolKind::OpenAiResponses,
            "https://api.xingchiapi.com",
            "gpt-6.1-sol",
            Some(true),
            &[],
        );
        assert_eq!(
            caps.supported,
            vec![
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
                ThinkingLevel::XHigh,
                ThinkingLevel::Max,
            ]
        );
        assert!(!caps.allows_temperature_when_active);
        assert_eq!(resolve_thinking_level(ThinkingLevel::Off, &caps), Some(ThinkingLevel::Low));
        assert_eq!(
            resolve_thinking_level(ThinkingLevel::Minimal, &caps),
            Some(ThinkingLevel::Low)
        );
        assert_eq!(
            resolve_thinking_level(ThinkingLevel::Max, &caps),
            Some(ThinkingLevel::Max)
        );

        let mut body = json!({
            "model": "gpt-6.1-sol",
            "temperature": 0.7,
            "top_p": 0.9
        });
        let resolved = resolve_thinking_level(ThinkingLevel::Minimal, &caps);
        apply_openai_responses_thinking(&mut body, resolved, &caps, false);
        assert_eq!(body["reasoning"]["effort"], "low");
        assert_eq!(body["reasoning"]["summary"], "auto");
        assert!(body.get("temperature").is_none());
        assert!(body.get("top_p").is_none());
    }

    #[test]
    fn non_reasoning_model_emits_no_thinking_params() {
        let caps = catalog_for_model(
            ProtocolKind::OpenAiChatCompletions,
            "https://api.openai.com/v1",
            "gpt-4o",
            Some(false),
            &[],
        );
        assert!(caps.supported.is_empty());
        let resolved = resolve_thinking_level(ThinkingLevel::High, &caps);
        assert_eq!(resolved, None);
        let mut body = json!({ "model": "gpt-4o", "temperature": 0.5 });
        apply_openai_chat_thinking(&mut body, "https://api.openai.com/v1", resolved, &caps);
        assert!(body.get("reasoning_effort").is_none());
        assert_eq!(body["temperature"], 0.5);
    }

    #[test]
    fn anthropic_adaptive_and_budget_clamping() {
        let caps_adaptive = catalog_for_model(
            ProtocolKind::AnthropicMessages,
            "https://api.anthropic.com",
            "claude-opus-4-6",
            None,
            &[],
        );
        assert!(caps_adaptive.supported.contains(&ThinkingLevel::Max));
        let mut body = json!({ "model": "claude-opus-4-6", "temperature": 0.7 });
        apply_anthropic_thinking(
            &mut body,
            "claude-opus-4-6",
            resolve_thinking_level(ThinkingLevel::Max, &caps_adaptive),
            8192,
        );
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "max");
        assert!(body.get("temperature").is_none());

        let caps_budget = catalog_for_model(
            ProtocolKind::AnthropicMessages,
            "https://api.anthropic.com",
            "claude-sonnet-4-20250514",
            None,
            &[],
        );
        let mut body2 = json!({ "model": "claude-sonnet-4-20250514" });
        apply_anthropic_thinking(
            &mut body2,
            "claude-sonnet-4-20250514",
            resolve_thinking_level(ThinkingLevel::High, &caps_budget),
            8192,
        );
        let budget = body2["thinking"]["budget_tokens"].as_u64().unwrap();
        let max_t = body2["max_tokens"].as_u64().unwrap();
        assert!(budget < max_t);
    }

    #[test]
    fn gemini_thinking_config_encodes_v3_and_v25() {
        let caps3 = catalog_for_model(
            ProtocolKind::Gemini,
            "https://generativelanguage.googleapis.com",
            "gemini-3-flash-preview",
            None,
            &[],
        );
        let mut b3 = json!({});
        apply_gemini_thinking(
            &mut b3,
            "gemini-3-flash-preview",
            resolve_thinking_level(ThinkingLevel::High, &caps3),
        );
        assert_eq!(b3["generationConfig"]["thinkingConfig"]["thinkingLevel"], "HIGH");

        let caps25 = catalog_for_model(
            ProtocolKind::Gemini,
            "https://generativelanguage.googleapis.com",
            "gemini-2.5-pro",
            None,
            &[],
        );
        let mut b25 = json!({});
        apply_gemini_thinking(
            &mut b25,
            "gemini-2.5-pro",
            resolve_thinking_level(ThinkingLevel::Medium, &caps25),
        );
        assert_eq!(b25["generationConfig"]["thinkingConfig"]["thinkingBudget"], 8192);
    }
}
