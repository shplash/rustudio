//! Automatic context management, calibrated outbound measurement, non-destructive trim ladder,
//! and manual/auto conversation compaction.
//!
//! Direct Rust port of OpenMinis (`src/ios/Agent/Chat/ContextPolicy.swift` and
//! `src/ios/Agent/Chat/AIChatViewModel+Compaction.swift`):
//! - Character-class UTF-8 token estimator + wire-framing overhead + asymmetric ratio smoothing.
//! - Tiered `ContextPolicy` thresholds + configurable user threshold percentage & practical cap
//!   (critical for 1.05M-token models like `gpt-6.1-sol` where gateways or pricing tiers cap earlier).
//! - Non-destructive `ContextTrimPlanner` ladder (L1 reasoning strip -> L2L3 arg/result shrink ->
//!   SK skeletonize -> L4 collapse old tool rounds) preserving prompt-cache prefixes.
//! - Non-destructive v2 `CompactMarker` history projection with bounded user-turn warm-up preservation,
//!   recursive half-splitting on oversized payloads (depth < 3), cancellation, revert, and rollback.

use std::collections::HashSet;

use rustudio_account::assistant::{ApiMessage, ContentBlock, ToolDefinition};
use serde::{Deserialize, Serialize};
use serde_json::json;

pub const DEFAULT_KEEP_RECENT_USER_TURNS: usize = 3;
pub const COMPACT_MAX_WARMUP_MESSAGES: usize = 24;
pub const COMPACT_OUTPUT_RESERVE: u32 = 1_024;
pub const COMPACT_STALL_TIMEOUT_SECS: u64 = 120;
pub const COMPACT_OVERALL_TIMEOUT_SECS: u64 = 900;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompactionConfig {
    pub auto_compact_enabled: bool,
    pub auto_compact_threshold_pct: u8,
    pub practical_window_cap: Option<u32>,
    pub keep_recent_user_turns: usize,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            auto_compact_enabled: true,
            auto_compact_threshold_pct: 80,
            practical_window_cap: None,
            keep_recent_user_turns: DEFAULT_KEEP_RECENT_USER_TURNS,
        }
    }
}

impl CompactionConfig {
    pub fn normalized(mut self) -> Self {
        self.auto_compact_threshold_pct = self.auto_compact_threshold_pct.clamp(50, 95);
        self.keep_recent_user_turns = self.keep_recent_user_turns.clamp(1, 8);
        if let Some(cap) = self.practical_window_cap {
            if cap < 8_192 {
                self.practical_window_cap = Some(8_192);
            }
        }
        self
    }

    pub fn effective_window(&self, model_context_window: u32) -> (u32, bool) {
        match self.practical_window_cap {
            Some(cap) if model_context_window == 0 || cap < model_context_window => (cap, true),
            _ => (model_context_window, false),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactMarker {
    pub id: String,
    pub summary: String,
    pub last_compacted_msg_id: String,
    pub compacted_count: usize,
    pub created_ms: u64,
    #[serde(default)]
    pub model_id: String,
    #[serde(default)]
    pub tokens_before: u32,
    #[serde(default)]
    pub tokens_after: u32,
}

// ---------------------------------------------------------------------------
// ContextPolicy (Ported from OpenMinis ContextPolicy.swift)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckResult {
    Ok,
    NeedsCompact,
    Exhausted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InLoopStep {
    Proceed,
    Compact,
    SendWithinWindow,
    SendUncalibratedOnce,
    Stop,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextPolicy {
    pub offload_threshold: u32,
    pub offload_target: u32,
    pub compact_threshold: u32,
    pub exhausted_only: bool,
    pub manual_compact_allowed: bool,
}

impl ContextPolicy {
    pub fn for_window(context_window: u32, cfg: &CompactionConfig, is_user_cap: bool) -> Self {
        let threshold_ratio = f64::from(cfg.auto_compact_threshold_pct.clamp(50, 95)) / 100.0;
        let (offload_threshold, offload_target, mut compact_threshold, exhausted_only, manual_allowed) =
            if is_user_cap {
                let pct_compact = (f64::from(context_window) * threshold_ratio).round() as u32;
                let off_thresh = (f64::from(context_window) * 0.70).round() as u32;
                let off_target = (f64::from(context_window) * 0.55).round() as u32;
                (off_thresh, off_target, pct_compact, false, true)
            } else if context_window < 32_000 {
                (0, 0, 0, true, false)
            } else if context_window < 64_000 {
                (
                    context_window.saturating_sub(10_000),
                    context_window.saturating_sub(15_000),
                    0,
                    true,
                    true,
                )
            } else if context_window < 128_000 {
                (
                    context_window.saturating_sub(20_000),
                    context_window.saturating_sub(30_000),
                    context_window.saturating_sub(10_000),
                    false,
                    true,
                )
            } else {
                // >= 128K: honor BOTH the native headroom margin (min 20K remaining) AND the
                // user's configurable percentage threshold so huge 1.05M windows compact when
                // the user wants without hitting provider/pricing walls.
                let pct_compact = (f64::from(context_window) * threshold_ratio).round() as u32;
                let native_compact = context_window.saturating_sub(20_000);
                (
                    context_window.saturating_sub(40_000),
                    context_window.saturating_sub(60_000),
                    pct_compact.min(native_compact),
                    false,
                    true,
                )
            };

        if !cfg.auto_compact_enabled {
            compact_threshold = 0;
        }

        Self {
            offload_threshold,
            offload_target,
            compact_threshold,
            exhausted_only,
            manual_compact_allowed: manual_allowed,
        }
    }

    pub fn check(&self, estimated_tokens: u32, context_window: u32) -> CheckResult {
        if self.compact_threshold > 0 && estimated_tokens >= self.compact_threshold {
            return CheckResult::NeedsCompact;
        }
        if context_window > 0 && estimated_tokens >= context_window {
            return if self.manual_compact_allowed {
                CheckResult::NeedsCompact
            } else {
                CheckResult::Exhausted
            };
        }
        if self.exhausted_only && context_window > 0 {
            let ex = if self.offload_threshold > 0 {
                self.offload_threshold
            } else {
                (f64::from(context_window) * 0.90).round() as u32
            };
            if estimated_tokens >= ex {
                return CheckResult::Exhausted;
            }
        }
        CheckResult::Ok
    }

    pub fn in_loop_step(
        verdict: CheckResult,
        measured: u32,
        raw_tokens: u32,
        window: u32,
        can_compact: bool,
        ratio: f64,
        uncalibrated_send_used: bool,
    ) -> InLoopStep {
        match verdict {
            CheckResult::Ok => InLoopStep::Proceed,
            CheckResult::Exhausted => InLoopStep::Stop,
            CheckResult::NeedsCompact => {
                if can_compact {
                    InLoopStep::Compact
                } else if window == 0 || measured < window {
                    InLoopStep::SendWithinWindow
                } else if !uncalibrated_send_used && ratio > 1.0 && raw_tokens < window {
                    InLoopStep::SendUncalibratedOnce
                } else {
                    InLoopStep::Stop
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// ContextSizeMeter (Ported from OpenMinis ContextPolicy.swift)
// ---------------------------------------------------------------------------

pub const PER_MESSAGE_OVERHEAD: u32 = 8;
pub const PER_TOOL_USE_OVERHEAD: u32 = 22;
pub const PER_TOOL_RESULT_OVERHEAD: u32 = 6;
pub const REASONING_FIELD_OVERHEAD: u32 = 6;

const CALIBRATION_MIN: f64 = 0.8;
const CALIBRATION_MAX: f64 = 8.0;
const CALIBRATION_FALL_RATE: f64 = 0.3;
const UNCALIBRATED_MODEL_MARGIN: f64 = 1.2;

pub fn estimate_text_tokens(text: &str) -> u32 {
    let mut letters = 0usize;
    let mut digits = 0usize;
    let mut ascii_other = 0usize;
    let mut non_ascii = 0usize;
    for &b in text.as_bytes() {
        if b >= 0x80 {
            if b & 0xC0 != 0x80 {
                non_ascii += 1;
            }
        } else if b.is_ascii_alphabetic() {
            letters += 1;
        } else if b.is_ascii_digit() {
            digits += 1;
        } else {
            ascii_other += 1;
        }
    }
    let tokens = (letters as f64) / 4.5
        + (digits as f64) / 2.0
        + (ascii_other as f64) * 0.35
        + (non_ascii as f64);
    tokens.ceil() as u32
}

pub fn wire_escape_tokens(text: &str) -> u32 {
    let escaped = text
        .as_bytes()
        .iter()
        .filter(|&&b| matches!(b, b'"' | b'\\' | b'\n' | b'\r' | b'\t'))
        .count();
    ((escaped as f64) * 0.35).ceil() as u32
}

pub fn estimate_wire_tokens(text: &str) -> u32 {
    if text.is_empty() {
        0
    } else {
        estimate_text_tokens(text).saturating_add(wire_escape_tokens(text))
    }
}

pub fn estimate_api_message_tokens(msg: &ApiMessage, include_reasoning: bool) -> u32 {
    let mut total = PER_MESSAGE_OVERHEAD;
    let is_assistant = msg.role == "assistant";
    for blk in &msg.content {
        match blk {
            ContentBlock::Text { text } => {
                total = total.saturating_add(estimate_wire_tokens(text));
            }
            ContentBlock::Thinking { thinking, .. } => {
                if include_reasoning && is_assistant {
                    total = total
                        .saturating_add(REASONING_FIELD_OVERHEAD)
                        .saturating_add(estimate_wire_tokens(thinking));
                }
            }
            ContentBlock::ToolUse { id, name, input, .. } => {
                let args = serde_json::to_string(input).unwrap_or_default();
                total = total
                    .saturating_add(PER_TOOL_USE_OVERHEAD)
                    .saturating_add(estimate_text_tokens(id))
                    .saturating_add(estimate_text_tokens(name))
                    .saturating_add(estimate_wire_tokens(&args));
            }
            ContentBlock::ToolResult { id, content, .. } => {
                total = total
                    .saturating_add(PER_TOOL_RESULT_OVERHEAD)
                    .saturating_add(estimate_text_tokens(id));
                for item in content {
                    if let Some(txt) = item.get("text").and_then(|v| v.as_str()) {
                        total = total.saturating_add(estimate_wire_tokens(txt));
                    } else if item.get("type").and_then(|v| v.as_str()) == Some("image") {
                        total = total.saturating_add(1_000);
                    }
                }
            }
            ContentBlock::Image { data, .. } => {
                // Typical vision tile overhead bounded reasonably (~765-1105 tokens)
                let est = ((data.len() as f64 / 320.0).ceil() as u32).clamp(256, 1_600);
                total = total.saturating_add(est);
            }
        }
    }
    total
}

pub fn estimate_api_messages_tokens(msgs: &[ApiMessage], include_reasoning: bool) -> u32 {
    msgs.iter()
        .fold(0u32, |acc, m| acc.saturating_add(estimate_api_message_tokens(m, include_reasoning)))
}

pub fn estimate_fixed_tokens(system_prompt: &str, tools: &[ToolDefinition]) -> u32 {
    let mut total = estimate_text_tokens(system_prompt);
    for t in tools {
        let schema_str = serde_json::to_string(&t.input_schema).unwrap_or_default();
        total = total
            .saturating_add(10)
            .saturating_add(estimate_text_tokens(&t.name))
            .saturating_add(estimate_text_tokens(&t.description))
            .saturating_add(estimate_text_tokens(&schema_str));
    }
    total
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelCalibration {
    pub ratios: std::collections::HashMap<String, f64>,
    pub last_learned: Option<f64>,
    pub fixed_tokens: u32,
    pub samples: u32,
    #[serde(skip)]
    pub last_dispatch_estimate: u32,
    #[serde(skip)]
    pub last_dispatch_model: Option<String>,
    #[serde(skip)]
    pub last_dispatch_window: u32,
    #[serde(skip)]
    pub sent_past_extrapolated_limit: bool,
}

impl ModelCalibration {
    pub fn ratio_for(&self, model_id: &str) -> f64 {
        if let Some(&own) = self.ratios.get(model_id) {
            return own.clamp(CALIBRATION_MIN, CALIBRATION_MAX);
        }
        if let Some(last) = self.last_learned {
            return (last.max(1.0) * UNCALIBRATED_MODEL_MARGIN).min(CALIBRATION_MAX);
        }
        1.0
    }

    pub fn calibrated(&self, raw_tokens: u32, model_id: &str) -> u32 {
        (f64::from(raw_tokens) * self.ratio_for(model_id)).ceil() as u32
    }

    pub fn record_dispatch(&mut self, model_id: &str, window: u32, raw_estimate: u32) {
        self.last_dispatch_model = Some(model_id.to_string());
        self.last_dispatch_window = window;
        self.last_dispatch_estimate = raw_estimate;
    }

    pub fn record_reported_usage(&mut self, model_id: &str, reported_input_tokens: u32) {
        let est = self.last_dispatch_estimate;
        if est == 0 || reported_input_tokens == 0 {
            return;
        }
        let sample = (f64::from(reported_input_tokens) / f64::from(est))
            .clamp(CALIBRATION_MIN, CALIBRATION_MAX);
        let updated = match self.ratios.get(model_id).copied() {
            None => sample,
            Some(prev) if sample >= prev => sample,
            Some(prev) => prev + CALIBRATION_FALL_RATE * (sample - prev),
        };
        self.ratios.insert(model_id.to_string(), updated);
        self.last_learned = Some(updated);
        self.samples = self.samples.saturating_add(1);
    }

    /// Raises calibration ratio when a provider rejects a request for context overflow so
    /// the next attempt immediately hits the compaction threshold.
    pub fn note_overflow(&mut self, error_text: &str, model_id: Option<&str>, fallback_window: u32) -> bool {
        if !is_context_overflow(error_text) {
            return false;
        }
        let mid = model_id
            .or(self.last_dispatch_model.as_deref())
            .unwrap_or("unknown");
        let window = if self.last_dispatch_window > 0 {
            self.last_dispatch_window
        } else {
            fallback_window
        };
        let est = self.last_dispatch_estimate.max(1);
        let stated = requested_tokens_in_overflow(error_text).and_then(|r| {
            if window == 0 || (f64::from(r) >= f64::from(window) * 0.9 && f64::from(r) <= f64::from(window) * 4.0) {
                Some(r)
            } else {
                None
            }
        });
        let target = stated.map(f64::from).unwrap_or_else(|| f64::from(window.max(1)) * 1.02);
        let implied = (target / f64::from(est)).clamp(CALIBRATION_MIN, CALIBRATION_MAX);
        let cur = self.ratio_for(mid);
        let raised = cur.max(implied).min(CALIBRATION_MAX);
        self.ratios.insert(mid.to_string(), raised);
        self.last_learned = Some(raised);
        self.sent_past_extrapolated_limit = true;
        true
    }
}

const OVERFLOW_MARKERS: &[&str] = &[
    "maximum context length",
    "context length exceeded",
    "context_length_exceeded",
    "reduce the length of the messages",
    "too many tokens",
    "prompt is too long",
    "request too large",
    "exceeds the maximum",
    "input is too long",
    "exceeds the context window",
    "input exceeds the context",
    "exceed context limit",
];

const BYTE_AMBIGUOUS_MARKERS: &[&str] = &["exceeds the maximum", "request too large"];

pub fn is_context_overflow(error_text: &str) -> bool {
    let lower = error_text.to_ascii_lowercase();
    // Exclude non-400/413 status codes like 429 "too many tokens per minute".
    if lower.contains("http 429") || lower.contains("[429]") || lower.contains("http 503") {
        return false;
    }
    let hits: Vec<&&str> = OVERFLOW_MARKERS
        .iter()
        .filter(|m| lower.contains(**m))
        .collect();
    if hits.is_empty() {
        return false;
    }
    if lower.contains("bytes") {
        return hits.iter().any(|m| !BYTE_AMBIGUOUS_MARKERS.contains(*m));
    }
    true
}

pub fn requested_tokens_in_overflow(text: &str) -> Option<u32> {
    let cleaned = text.replace(',', "");
    let mut best: Option<u32> = None;
    let mut cur = String::new();
    for ch in cleaned.chars() {
        if ch.is_ascii_digit() {
            cur.push(ch);
        } else if !cur.is_empty() {
            if cur.len() >= 4 {
                if let Ok(v) = cur.parse::<u32>() {
                    if v >= 1_000 {
                        best = Some(best.map_or(v, |b| b.max(v)));
                    }
                }
            }
            cur.clear();
        }
    }
    if cur.len() >= 4 {
        if let Ok(v) = cur.parse::<u32>() {
            if v >= 1_000 {
                best = Some(best.map_or(v, |b| b.max(v)));
            }
        }
    }
    best
}

pub fn is_segment_retryable_error(code: &str, message: &str) -> bool {
    let lc_code = code.to_ascii_lowercase();
    let lc_msg = message.to_ascii_lowercase();
    if lc_code.contains("cancel")
        || lc_msg.contains("cancel")
        || lc_code.contains("rate_limit")
        || lc_msg.contains("http 429")
        || lc_code.contains("auth")
        || lc_msg.contains("http 401")
        || lc_msg.contains("http 403")
        || lc_msg.contains("timed out")
        || lc_msg.contains("timeout")
        || lc_msg.contains("network")
        || lc_msg.contains("connection refused")
        || lc_msg.contains("dns")
    {
        return false;
    }
    true
}

// ---------------------------------------------------------------------------
// Bounded Walk-Back & Warm-Up Context Projection (Ported from Compaction.swift)
// ---------------------------------------------------------------------------

const SYNTHETIC_USER_PREFIXES: &[&str] = &["<system-reminder>", "<context-summary>", "<agent_callback"];

pub fn is_real_user_text_api(msg: &ApiMessage) -> bool {
    if msg.role != "user" {
        return false;
    }
    msg.content.iter().any(|b| match b {
        ContentBlock::Text { text } => {
            let trimmed = text.trim_start();
            !trimmed.is_empty()
                && !SYNTHETIC_USER_PREFIXES
                    .iter()
                    .any(|p| trimmed.starts_with(p))
        }
        _ => false,
    })
}

pub fn is_tool_result_carrier_api(msg: &ApiMessage) -> bool {
    msg.role == "user"
        && msg
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalkBackResult {
    pub prior_idx: Option<usize>,
    pub user_text_turns_found: usize,
    pub message_count: usize,
    pub stop_reason: &'static str,
}

/// Walks backward from `anchor_idx` toward 0, deciding ONLY at non-tool-result user boundaries
/// so a `ToolUse` and its `ToolResult` are never split across the cut.
pub fn walk_back_user_turns_bounded(
    history: &[ApiMessage],
    anchor_idx: usize,
    max_user_text_turns: usize,
    max_messages: usize,
) -> WalkBackResult {
    if anchor_idx >= history.len() {
        return WalkBackResult {
            prior_idx: None,
            user_text_turns_found: 0,
            message_count: 0,
            stop_reason: "invalidAnchor",
        };
    }
    let mut accepted_prior_idx: Option<usize> = None;
    let mut accepted_turns = 0usize;
    let mut accepted_count = 0usize;

    for i in (0..=anchor_idx).rev() {
        let msg = &history[i];
        if msg.role != "user" || is_tool_result_carrier_api(msg) {
            continue;
        }
        let candidate_count = anchor_idx - i + 1;
        if candidate_count > max_messages {
            return WalkBackResult {
                prior_idx: accepted_prior_idx,
                user_text_turns_found: accepted_turns,
                message_count: accepted_count,
                stop_reason: "messageCapWouldExceed",
            };
        }
        accepted_prior_idx = Some(i);
        accepted_count = candidate_count;
        if is_real_user_text_api(msg) {
            accepted_turns += 1;
            if accepted_turns >= max_user_text_turns {
                return WalkBackResult {
                    prior_idx: accepted_prior_idx,
                    user_text_turns_found: accepted_turns,
                    message_count: accepted_count,
                    stop_reason: "userTextTargetMet",
                };
            }
        }
    }

    WalkBackResult {
        prior_idx: accepted_prior_idx,
        user_text_turns_found: accepted_turns,
        message_count: accepted_count,
        stop_reason: "reachedStart",
    }
}

/// Computes how many leading warm-up messages to drop so `summary + warm_up + rest` fits within
/// `budget` tokens, always cutting on legal turn starts (`starts_turn[i] == true`).
pub fn warm_up_drop(sizes: &[u32], starts_turn: &[bool], rest_tokens: u32, budget: u32) -> usize {
    assert_eq!(sizes.len(), starts_turn.len());
    let mut total: u32 = sizes.iter().copied().sum();
    let mut drop = 0usize;
    while drop < sizes.len() && total.saturating_add(rest_tokens) >= budget {
        total = total.saturating_sub(sizes[drop]);
        drop += 1;
        while drop < sizes.len() && !starts_turn[drop] {
            total = total.saturating_sub(sizes[drop]);
            drop += 1;
        }
    }
    drop
}

pub fn compact_summary_wrapped_text(summary: &str) -> String {
    format!(
        "<context-summary>\n\
         The following is a summary of the earlier conversation that was compacted to save context space.\n\
         Treat it as background context only. The user's most recent message (below or in the next turn) takes precedence — if it changes the task, the goal, or any scope, follow the new instruction and do not resume old plans from this summary.\n\n\
         {}\n\
         </context-summary>",
        summary.trim()
    )
}

// ---------------------------------------------------------------------------
// Compaction Prompt & Conversation Formatter
// ---------------------------------------------------------------------------

pub fn build_compaction_system_prompt() -> String {
    "You are a context compaction engine for Rustudio (a native Roblox Studio editor). \
Your summary will REPLACE the compacted messages in the active context window. \
The AI assistant will read your summary as past background and continue from the user's next instruction.\n\n\
MUST PRESERVE (never omit or alter):\n\
- Exact Roblox DataModel paths (e.g., game.ServerScriptService.Main, game.ReplicatedStorage.Remotes)\n\
- Luau script names, edits, symbols, and file paths verbatim\n\
- Instances created, modified, cloned, moved, or deleted (and their properties)\n\
- Console/Output errors encountered and how they were fixed (or remain open)\n\
- Playtest results, screenshots, and user preferences/constraints\n\
- Key technical decisions made and their rationale\n\n\
STRUCTURE:\n\
1. Start with a concise past-tense summary of what the conversation was about.\n\
2. Provide a structured technical narrative preserving all identifiers, DataModel paths, scripts, and state.\n\
3. End with a 'What had been done so far' section listing completed changes and any explicitly noted open issues.\n\n\
Write in past tense; do not invent new tasks or resume work."
        .into()
}

pub fn format_messages_for_summary(messages: &[ApiMessage]) -> String {
    let mut lines = Vec::new();
    for msg in messages {
        let role = if msg.role == "user" { "User" } else { "Assistant" };
        for blk in &msg.content {
            match blk {
                ContentBlock::Text { text } => {
                    if !text.trim().is_empty() {
                        lines.push(format!("[{role}] {text}"));
                    }
                }
                ContentBlock::ToolUse { name, input, .. } => {
                    let preview: String = serde_json::to_string(input)
                        .unwrap_or_default()
                        .chars()
                        .take(360)
                        .collect();
                    lines.push(format!("[Tool] {name}: {preview}"));
                }
                ContentBlock::ToolResult { name, content, is_error, .. } => {
                    let mut txt = String::new();
                    for item in content {
                        if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                            if !txt.is_empty() {
                                txt.push('\n');
                            }
                            txt.push_str(t);
                        } else if item.get("type").and_then(|v| v.as_str()) == Some("image") {
                            txt.push_str("[image]");
                        }
                    }
                    let preview: String = txt.chars().take(600).collect();
                    let err_tag = if is_error.unwrap_or(false) { " ERROR" } else { "" };
                    lines.push(format!("[Result{err_tag}] {name}: {preview}"));
                }
                ContentBlock::Image { .. } => {
                    lines.push(format!("[{role}] [Screenshot/Image attached]"));
                }
                ContentBlock::Thinking { .. } => {}
            }
        }
    }
    lines.join("\n")
}

pub fn build_compaction_user_message(conversation_text: &str, focus: Option<&str>) -> String {
    let focus_note = focus
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|f| format!("\n\nAdditional user focus instruction: {f}"))
        .unwrap_or_default();
    format!(
        "Compact this conversation into a context summary:\n\n\
         {conversation_text}\n\n\
         ---\n\
         END OF CONVERSATION TO COMPACT.\n\
         Generate the structured past-tense context summary following the system prompt instructions.{focus_note}"
    )
}

// ---------------------------------------------------------------------------
// ContextTrimPlanner (Non-destructive outbound trim ladder from ContextPolicy.swift)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrimMode {
    Normal,
    Tight,
    Unusable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Watermarks {
    pub window: u32,
    pub fixed: u32,
    pub reserve: u32,
    pub hard: u32,
    pub usable: i64,
    pub trigger: u32,
    pub target: u32,
    pub mode: TrimMode,
}

pub fn compute_watermarks(window: u32, fixed: u32, max_output: u32) -> Option<Watermarks> {
    if window == 0 {
        return None;
    }
    let reserve_cap = (f64::from(window) * 0.15).round() as u32;
    let reserve = max_output.max(1).min(reserve_cap.max(4_096));
    let hard = window.saturating_sub(reserve);
    let usable = i64::from(hard) - i64::from(fixed);
    let usable_u = usable.max(0) as u32;
    let trigger = fixed.saturating_add((f64::from(usable_u) * 0.90).round() as u32);
    let target = fixed.saturating_add((f64::from(usable_u) * 0.50).round() as u32);
    let tight_floor = i64::from((f64::from(window) * 0.25).round() as u32).max(8_192);
    let mode = if usable <= 0 {
        TrimMode::Unusable
    } else if usable < tight_floor {
        TrimMode::Tight
    } else {
        TrimMode::Normal
    };
    Some(Watermarks {
        window,
        fixed,
        reserve,
        hard,
        usable,
        trigger,
        target,
        mode,
    })
}

#[derive(Clone, Debug)]
struct Iteration {
    assistant_idx: usize,
    carrier_indices: Vec<usize>,
    pinned: bool,
}

fn find_iterations(messages: &[ApiMessage]) -> Vec<Iteration> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < messages.len() {
        if messages[i].role != "assistant" {
            i += 1;
            continue;
        }
        let ids: HashSet<String> = messages[i]
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect();
        let mut carriers = Vec::new();
        let mut pinned = false;
        let mut j = i + 1;
        while !ids.is_empty() && j < messages.len() {
            if messages[j].role != "user" {
                break;
            }
            let mut has_own = false;
            let mut has_other = false;
            for b in &messages[j].content {
                if let ContentBlock::ToolResult { id, .. } = b {
                    if ids.contains(id) {
                        has_own = true;
                    }
                } else {
                    has_other = true;
                }
            }
            if !has_own {
                break;
            }
            carriers.push(j);
            if has_other {
                pinned = true;
            }
            j += 1;
        }
        out.push(Iteration {
            assistant_idx: i,
            carrier_indices: carriers,
            pinned,
        });
        i = j.max(i + 1);
    }
    out
}

const SHRINK_CHARS: usize = 2_000;
const SKELETON_CHARS: usize = 200;

fn shorten_tool_arg_value(val: &str, limit: usize) -> String {
    let head: String = val.chars().take(120).collect();
    format!(
        "<system-reminder>[Trimmed for context] Argument shortened ({} chars). NOT the real value; do not reuse literally. Starts with: «{}»</system-reminder>",
        val.len().max(limit),
        head
    )
}

fn shrink_tool_result_text(txt: &str, limit: usize) -> String {
    if txt.chars().count() <= limit {
        return txt.to_string();
    }
    let keep = limit / 2;
    let prefix: String = txt.chars().take(keep).collect();
    let total_chars = txt.chars().count();
    format!(
        "{prefix}\n... [{} chars omitted from context; skeletonized cleanly]",
        total_chars.saturating_sub(keep)
    )
}

fn collapse_iterations_index(collapsed: &[(&ApiMessage, Vec<&ApiMessage>)]) -> String {
    let mut lines = Vec::new();
    for (n, (asst, carriers)) in collapsed.iter().enumerate() {
        let mut ok_count = 0usize;
        let mut err_count = 0usize;
        for c in carriers {
            for b in &c.content {
                if let ContentBlock::ToolResult { is_error, .. } = b {
                    if is_error.unwrap_or(false) {
                        err_count += 1;
                    } else {
                        ok_count += 1;
                    }
                }
            }
        }
        let names: Vec<&str> = asst
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolUse { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        if names.is_empty() {
            let note = asst
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text.trim()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(" ");
            let snip: String = note.chars().take(100).collect();
            if !snip.is_empty() {
                lines.push(format!("#{} note: {}", n + 1, snip));
            }
        } else {
            lines.push(format!(
                "#{} tools=[{}] -> ok:{ok_count} err:{err_count}",
                n + 1,
                names.join(", ")
            ));
        }
    }
    let shown: Vec<String> = lines.into_iter().rev().take(60).collect::<Vec<_>>().into_iter().rev().collect();
    format!(
        "<system-reminder>[Context trim] {} earlier tool iteration(s) collapsed cleanly to fit context window:\n{}\n</system-reminder>",
        collapsed.len(),
        shown.join("\n")
    )
}

/// Applies non-destructive outbound trim levels (`L1` thinking -> `L2L3` arg/result shrink ->
/// `SK` skeletonize -> `L4` collapse old iterations) until calibrated estimate <= `target` (or max trim).
pub fn trim_outbound_messages(
    messages: &[ApiMessage],
    fixed_tokens: u32,
    model_id: &str,
    calibration: &ModelCalibration,
    target_tokens: u32,
    keep_recent_iterations: usize,
    allow_collapse: bool,
    include_reasoning: bool,
) -> Vec<ApiMessage> {
    let measure = |msgs: &[ApiMessage]| -> u32 {
        let raw = estimate_api_messages_tokens(msgs, include_reasoning).saturating_add(fixed_tokens);
        calibration.calibrated(raw, model_id)
    };
    if measure(messages) <= target_tokens {
        return messages.to_vec();
    }
    let its = find_iterations(messages);
    if its.is_empty() {
        return messages.to_vec();
    }
    let older = its.len().saturating_sub(keep_recent_iterations.min(its.len()));
    let reasoning_older = its.len().saturating_sub(1);

    let apply_levels = |r_n: usize, sh_n: usize, sk_n: usize, col_n: usize| -> Vec<ApiMessage> {
        let mut iter_of = vec![None; messages.len()];
        for (n, it) in its.iter().enumerate() {
            iter_of[it.assistant_idx] = Some(n);
            for &ci in &it.carrier_indices {
                iter_of[ci] = Some(n);
            }
        }
        let mut collapsed_refs: Vec<(&ApiMessage, Vec<&ApiMessage>)> = Vec::new();
        let mut out = Vec::with_capacity(messages.len());
        let mut index_host: Option<usize> = None;

        for (idx, msg) in messages.iter().enumerate() {
            let Some(n) = iter_of[idx] else {
                out.push(msg.clone());
                if msg.role == "user" && collapsed_refs.is_empty() {
                    index_host = Some(out.len() - 1);
                }
                continue;
            };
            let it = &its[n];
            if allow_collapse && n < col_n && !it.pinned {
                if idx == it.assistant_idx {
                    let carriers: Vec<&ApiMessage> =
                        it.carrier_indices.iter().map(|&ci| &messages[ci]).collect();
                    collapsed_refs.push((&messages[it.assistant_idx], carriers));
                }
                continue;
            }
            let mut copy = msg.clone();
            if n < r_n && copy.role == "assistant" {
                copy.content
                    .retain(|b| !matches!(b, ContentBlock::Thinking { .. }));
            }
            let shrink = n < sh_n;
            let skeleton = n < sk_n;
            if shrink || skeleton {
                let lim = if skeleton { SKELETON_CHARS } else { SHRINK_CHARS };
                for blk in &mut copy.content {
                    match blk {
                        ContentBlock::ToolUse { input, .. } => {
                            if let Some(obj) = input.as_object_mut() {
                                for (_, val) in obj.iter_mut() {
                                    if let Some(s) = val.as_str() {
                                        if s.len() > lim && !s.contains("[Trimmed for context]") {
                                            let shortened = shorten_tool_arg_value(s, lim);
                                            if shortened.len() < s.len() {
                                                *val = json!(shortened);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        ContentBlock::ToolResult { content, .. } => {
                            for item in content.iter_mut() {
                                if skeleton && item.get("type").and_then(|v| v.as_str()) == Some("image") {
                                    *item = json!({ "type": "text", "text": "[image omitted for context]" });
                                    continue;
                                }
                                if let Some(txt) = item.get("text").and_then(|v| v.as_str()) {
                                    let shorter = shrink_tool_result_text(txt, lim);
                                    if shorter.len() < txt.len() {
                                        item["text"] = json!(shorter);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            out.push(copy);
        }
        if !collapsed_refs.is_empty() {
            let index_str = collapse_iterations_index(&collapsed_refs);
            if let Some(h) = index_host {
                out[h].content.push(ContentBlock::Text { text: index_str });
            } else {
                out.insert(
                    0,
                    ApiMessage {
                        role: "user".into(),
                        content: vec![ContentBlock::Text { text: index_str }],
                    },
                );
            }
        }
        out
    };

    let ladder = [
        (reasoning_older, 0, 0, 0),
        (reasoning_older, older, 0, 0),
        (reasoning_older, older, older, 0),
        (reasoning_older, older, older, if allow_collapse { older } else { 0 }),
    ];
    for &(r, sh, sk, col) in &ladder {
        let cand = apply_levels(r, sh, sk, col);
        if measure(&cand) <= target_tokens {
            return cand;
        }
    }
    apply_levels(
        reasoning_older,
        older,
        older,
        if allow_collapse { older } else { 0 },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_policy_thresholds_and_practical_cap() {
        let mut cfg = CompactionConfig::default();
        cfg.auto_compact_threshold_pct = 80;
        // 1.05M model capped at 256K -> threshold at 80% of 256K = 204,800
        cfg.practical_window_cap = Some(256_000);
        let (eff_w, capped) = cfg.effective_window(1_050_000);
        assert!(capped);
        assert_eq!(eff_w, 256_000);

        let policy = ContextPolicy::for_window(eff_w, &cfg, capped);
        assert_eq!(policy.compact_threshold, 204_800);
        assert_eq!(policy.check(150_000, eff_w), CheckResult::Ok);
        assert_eq!(policy.check(205_000, eff_w), CheckResult::NeedsCompact);

        // User disabled auto-compact -> compact_threshold == 0, still guards overflow
        cfg.auto_compact_enabled = false;
        let pol_off = ContextPolicy::for_window(eff_w, &cfg, capped);
        assert_eq!(pol_off.compact_threshold, 0);
        assert_eq!(pol_off.check(205_000, eff_w), CheckResult::Ok);
        assert_eq!(pol_off.check(256_000, eff_w), CheckResult::NeedsCompact);
    }

    #[test]
    fn in_loop_step_prevents_wedge_when_ratio_extrapolated() {
        let step = ContextPolicy::in_loop_step(
            CheckResult::NeedsCompact,
            135_000,
            95_000,
            128_000,
            false,
            1.4,
            false,
        );
        assert_eq!(step, InLoopStep::SendUncalibratedOnce);
        let stop = ContextPolicy::in_loop_step(
            CheckResult::NeedsCompact,
            135_000,
            95_000,
            128_000,
            false,
            1.4,
            true,
        );
        assert_eq!(stop, InLoopStep::Stop);
    }

    #[test]
    fn calibration_asymmetric_smoothing_and_overflow_bump() {
        let mut cal = ModelCalibration::default();
        cal.record_dispatch("gpt-6.1-sol", 256_000, 10_000);
        cal.record_reported_usage("gpt-6.1-sol", 15_000); // 1.5x -> immediate rise
        assert!((cal.ratio_for("gpt-6.1-sol") - 1.5).abs() < 0.01);

        cal.record_dispatch("gpt-6.1-sol", 256_000, 10_000);
        cal.record_reported_usage("gpt-6.1-sol", 10_000); // 1.0x -> falls smoothly (0.3 * (1.0 - 1.5)) = 1.35
        assert!((cal.ratio_for("gpt-6.1-sol") - 1.35).abs() < 0.01);

        // Borrowed ratio includes 1.2x safety margin
        assert!((cal.ratio_for("other-model") - 1.35 * 1.2).abs() < 0.01);

        // Overflow bump vs byte-limit non-overflow
        assert!(!is_context_overflow("HTTP 413: Request exceeds the maximum allowed number of bytes"));
        assert!(is_context_overflow("HTTP 400: maximum context length is 256000 tokens, requested 280000"));
        cal.record_dispatch("gpt-6.1-sol", 256_000, 100_000);
        assert!(cal.note_overflow(
            "HTTP 400: maximum context length is 256000, requested 280000",
            Some("gpt-6.1-sol"),
            256_000,
        ));
        assert!(cal.ratio_for("gpt-6.1-sol") >= 2.75);
    }

    #[test]
    fn walk_back_user_turns_never_splits_tool_call_from_result() {
        let msgs = vec![
            ApiMessage { role: "user".into(), content: vec![ContentBlock::Text { text: "Turn 1".into() }] },
            ApiMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::ToolUse {
                    id: "c1".into(),
                    name: "get_tree".into(),
                    input: json!({}),
                    thought_signature: None,
                }],
            },
            ApiMessage {
                role: "user".into(),
                content: vec![ContentBlock::ToolResult {
                    id: "c1".into(),
                    name: "get_tree".into(),
                    content: vec![json!({"type": "text", "text": "Workspace"})],
                    is_error: Some(false),
                }],
            },
            ApiMessage { role: "user".into(), content: vec![ContentBlock::Text { text: "Turn 2".into() }] },
            ApiMessage { role: "assistant".into(), content: vec![ContentBlock::Text { text: "Ok 2".into() }] },
        ];

        // Asking for last 2 turns from end (idx 4) must stop at Turn 1 (idx 0), NOT idx 2 (toolResult)!
        let wb = walk_back_user_turns_bounded(&msgs, 4, 2, 20);
        assert_eq!(wb.prior_idx, Some(0));
        assert_eq!(wb.user_text_turns_found, 2);

        // Asking for last 1 turn lands cleanly on idx 3 ("Turn 2")
        let wb1 = walk_back_user_turns_bounded(&msgs, 4, 1, 20);
        assert_eq!(wb1.prior_idx, Some(3));
        assert_eq!(wb1.user_text_turns_found, 1);
    }

    #[test]
    fn warm_up_drop_drops_whole_turns_to_fit_budget() {
        let sizes = vec![100, 300, 120, 80];
        let starts = vec![true, false, true, false];
        // total = 600, rest = 200, budget = 500 -> must drop turn [0,1] (400 tokens), keeping [2,3] (200 tokens)
        let d = warm_up_drop(&sizes, &starts, 200, 500);
        assert_eq!(d, 2);
    }

    #[test]
    fn trim_ladder_shrinks_and_collapses_older_iterations_while_keeping_recent_ones() {
        let big_text = "A".repeat(8_000);
        let msgs = vec![
            ApiMessage { role: "user".into(), content: vec![ContentBlock::Text { text: "Start".into() }] },
            ApiMessage {
                role: "assistant".into(),
                content: vec![
                    ContentBlock::Thinking { thinking: "T".repeat(4_000), signature: "sig".into() },
                    ContentBlock::ToolUse {
                        id: "c1".into(),
                        name: "read_script".into(),
                        input: json!({ "path": "ServerScriptService.Main", "content": big_text }),
                        thought_signature: None,
                    },
                ],
            },
            ApiMessage {
                role: "user".into(),
                content: vec![ContentBlock::ToolResult {
                    id: "c1".into(),
                    name: "read_script".into(),
                    content: vec![json!({"type": "text", "text": big_text})],
                    is_error: Some(false),
                }],
            },
            ApiMessage {
                role: "assistant".into(),
                content: vec![ContentBlock::ToolUse {
                    id: "c2".into(),
                    name: "get_tree".into(),
                    input: json!({}),
                    thought_signature: None,
                }],
            },
            ApiMessage {
                role: "user".into(),
                content: vec![ContentBlock::ToolResult {
                    id: "c2".into(),
                    name: "get_tree".into(),
                    content: vec![json!({"type": "text", "text": "Recent small output"})],
                    is_error: Some(false),
                }],
            },
        ];
        let cal = ModelCalibration::default();
        let trimmed = trim_outbound_messages(&msgs, 500, "gpt-6.1-sol", &cal, 2_500, 1, true, true);
        let before = estimate_api_messages_tokens(&msgs, true);
        let after = estimate_api_messages_tokens(&trimmed, true);
        assert!(after < before / 2);
        // Most recent iteration (c2) stayed intact!
        let serialized = serde_json::to_string(&trimmed).unwrap();
        assert!(serialized.contains("Recent small output"));
    }

    #[test]
    fn segment_retry_never_splits_on_cancel_auth_rate_or_timeout() {
        assert!(!is_segment_retryable_error("cancelled", "User stopped compaction"));
        assert!(!is_segment_retryable_error("rate_limit", "HTTP 429 too many requests"));
        assert!(!is_segment_retryable_error("auth", "HTTP 401 unauthorized"));
        assert!(!is_segment_retryable_error("timeout", "Request timed out"));
        assert!(is_segment_retryable_error("context_length_exceeded", "HTTP 400 prompt is too long"));
    }
}
