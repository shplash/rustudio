//! First-class OpenAI Responses API (`/v1/responses`) protocol implementation.
//!
//! Ported from OpenMinis (`OpenAIAgentProvider.swift` + `ContextPolicy.swift`), supporting:
//! - Structured `input` conversion (`user`, `assistant`, `function_call`, `function_call_output`,
//!   buffered `input_image` carriers for parallel tool calls, orphan call/output repair).
//! - Upstream-scoped `ReasoningEcho` capture & replay (and id-less `{"type":"reasoning","summary":[]}`
//!   head fallback for tool turns without an echo, never synthesizing `rs_` resource IDs).
//! - Dual tool-call IDs (`call_id|fc_id`) with `fc_` prefix sanitization and 64-char capping.
//! - Stateful SSE decoding (`response.created`, `output_item.added/done`,
//!   `reasoning_text.delta`, `reasoning_summary_text.delta`, `output_text.delta`,
//!   `function_call_arguments.delta/done`, `completed`, `incomplete`, `failed`, `error`), plus
//!   non-streaming JSON fallback and premature stream interruption detection.
//! - SIWC OAuth request field filtering (never sends disallowed fields on ChatGPT Plan routes).

use std::collections::{HashMap, HashSet};

use rustudio_account::assistant::{ApiMessage, ContentBlock, StreamEvent, StreamMetadata, ToolDefinition};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as J};
use sha2::{Digest, Sha256};

use super::providers::{CustomProviderConfig, ModelConfig};
use super::secrets;
use super::thinking::{self, ThinkingLevel};

pub const RESPONSES_PROVIDER_KIND: &str = "openai-responses";
pub const MAX_RESPONSES_ID_LEN: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningEchoItem {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted_content: Option<String>,
    #[serde(default)]
    pub summary: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningEcho {
    pub provider_kind: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_identity: Option<String>,
    #[serde(default)]
    pub items: Vec<ReasoningEchoItem>,
}

impl ReasoningEcho {
    pub fn upstream_identity_for(base_url: &str) -> String {
        let norm = super::providers::strip_v1_suffix(base_url).to_ascii_lowercase();
        if norm.is_empty() || norm.contains("api.openai.com") {
            "openai-official".into()
        } else {
            norm
        }
    }
}

/// Carries an `ApiMessage` together with any captured Responses API `ReasoningEcho` for that turn.
#[derive(Clone, Debug)]
pub struct ResponsesInputMessage {
    pub role: String,
    pub content: Vec<ContentBlock>,
    pub reasoning_echo: Option<ReasoningEcho>,
}

impl From<&ApiMessage> for ResponsesInputMessage {
    fn from(m: &ApiMessage) -> Self {
        Self {
            role: m.role.clone(),
            content: m.content.clone(),
            reasoning_echo: None,
        }
    }
}

/// Output event emitted by [`ResponsesSseDecoder`].
#[derive(Clone, Debug)]
pub enum ResponsesOutputEvent {
    Stream(StreamEvent),
    ReasoningEcho(ReasoningEcho),
    Incomplete { reason: String },
    ToolArgumentsOverride { content_id: usize, json: String },
}

// ---------------------------------------------------------------------------
// Dual ID Helpers (call_id | fc_id)
// ---------------------------------------------------------------------------

pub fn cap_responses_id(id: &str) -> String {
    if id.len() <= MAX_RESPONSES_ID_LEN {
        id.to_string()
    } else {
        id.chars().take(MAX_RESPONSES_ID_LEN).collect()
    }
}

pub fn encode_dual_id(call_id: &str, fc_id: Option<&str>) -> String {
    match fc_id.map(str::trim).filter(|s| !s.is_empty() && *s != call_id) {
        Some(fc) => format!("{call_id}|{fc}"),
        None => call_id.to_string(),
    }
}

pub fn split_dual_id(encoded: &str) -> (&str, Option<&str>) {
    if let Some((call_id, fc_id)) = encoded.split_once('|') {
        (call_id, (!fc_id.is_empty()).then_some(fc_id))
    } else {
        (encoded, None)
    }
}

pub fn sanitize_fc_id(fc_id: Option<&str>, call_id: &str) -> String {
    if let Some(raw) = fc_id {
        let capped = cap_responses_id(raw.trim());
        if capped.starts_with("fc_") {
            return capped;
        }
    }
    let mut hasher = Sha256::new();
    hasher.update(call_id.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(24);
    for b in digest.iter().take(12) {
        hex.push_str(&format!("{b:02x}"));
    }
    format!("fc_syn_{hex}")
}

// ---------------------------------------------------------------------------
// Tool & Message Conversion
// ---------------------------------------------------------------------------

pub fn convert_tools_responses(tools: &[ToolDefinition]) -> Vec<J> {
    tools
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "name": t.name,
                "description": t.description,
                "parameters": t.input_schema,
                "strict": false
            })
        })
        .collect()
}

pub fn convert_messages_responses(
    messages: &[ResponsesInputMessage],
    current_upstream: &str,
    current_model_id: &str,
    supports_images: bool,
) -> Vec<J> {
    let mut result: Vec<J> = Vec::new();
    let mut pending_image_carriers: Vec<J> = Vec::new();

    let flush_images = |res: &mut Vec<J>, pending: &mut Vec<J>| {
        if !pending.is_empty() {
            res.append(pending);
        }
    };

    for msg in messages {
        if msg.role == "assistant" {
            let mut emitted_reasoning = false;
            let has_tool_use = msg
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolUse { .. }));

            if let Some(echo) = &msg.reasoning_echo {
                if echo.provider_kind == RESPONSES_PROVIDER_KIND && !echo.items.is_empty() {
                    let same_upstream = match &echo.upstream_identity {
                        Some(rec) => rec == current_upstream,
                        None => echo.model_id == current_model_id,
                    };
                    for item in &echo.items {
                        if item.id.trim().is_empty() {
                            continue;
                        }
                        let summary_arr: Vec<J> = item
                            .summary
                            .iter()
                            .map(|s| json!({ "type": "summary_text", "text": s }))
                            .collect();
                        let mut entry = json!({
                            "type": "reasoning",
                            "id": cap_responses_id(&item.id),
                            "summary": summary_arr
                        });
                        if same_upstream {
                            if let Some(enc) = item.encrypted_content.as_deref().filter(|s| !s.is_empty()) {
                                entry["encrypted_content"] = json!(enc);
                            }
                        }
                        flush_images(&mut result, &mut pending_image_carriers);
                        result.push(entry);
                        emitted_reasoning = true;
                    }
                }
            }

            // Placeholder head when tool calls exist without a captured echo:
            // CRITICAL: NEVER fabricate `rs_syn_...` id (404 when store=false). Emit id-less reasoning item.
            if has_tool_use && !emitted_reasoning {
                flush_images(&mut result, &mut pending_image_carriers);
                result.push(json!({
                    "type": "reasoning",
                    "summary": []
                }));
            }

            let mut text_parts: Vec<&str> = Vec::new();
            for blk in &msg.content {
                if let ContentBlock::Text { text } = blk {
                    if !text.is_empty() {
                        text_parts.push(text.as_str());
                    }
                }
            }
            if !text_parts.is_empty() {
                flush_images(&mut result, &mut pending_image_carriers);
                result.push(json!({
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": text_parts.join("\n") }]
                }));
            }

            for blk in &msg.content {
                if let ContentBlock::ToolUse { id, name, input, .. } = blk {
                    let (raw_call_id, raw_fc_id) = split_dual_id(id);
                    let safe_call_id = cap_responses_id(raw_call_id);
                    let safe_fc_id = sanitize_fc_id(raw_fc_id, &safe_call_id);
                    let args_str = serde_json::to_string(input).unwrap_or_else(|_| "{}".into());
                    flush_images(&mut result, &mut pending_image_carriers);
                    result.push(json!({
                        "type": "function_call",
                        "id": safe_fc_id,
                        "call_id": safe_call_id,
                        "name": name,
                        "arguments": args_str
                    }));
                }
            }
        } else {
            let mut user_content: Vec<J> = Vec::new();

            for blk in &msg.content {
                match blk {
                    ContentBlock::ToolResult { id, content, .. } => {
                        let (raw_call_id, _) = split_dual_id(id);
                        let safe_call_id = cap_responses_id(raw_call_id);
                        let mut text_lines = Vec::new();
                        for item in content {
                            match item.get("type").and_then(|v| v.as_str()) {
                                Some("text") => {
                                    if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                                        text_lines.push(t.to_string());
                                    }
                                }
                                Some("image") => {
                                    if supports_images {
                                        if let Some(data) = item.get("data").and_then(|v| v.as_str()) {
                                            let mime = item
                                                .get("mimeType")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("image/jpeg");
                                            pending_image_carriers.push(json!({
                                                "role": "user",
                                                "content": [{
                                                    "type": "input_image",
                                                    "image_url": format!("data:{mime};base64,{data}")
                                                }]
                                            }));
                                            text_lines.push("[Viewport screenshot attached below]".into());
                                        }
                                    } else {
                                        text_lines.push("[Image omitted: active model lacks vision support]".into());
                                    }
                                }
                                _ => {}
                            }
                        }
                        let output_text = if text_lines.is_empty() {
                            "OK".into()
                        } else {
                            text_lines.join("\n")
                        };
                        result.push(json!({
                            "type": "function_call_output",
                            "call_id": safe_call_id,
                            "output": output_text
                        }));
                    }
                    ContentBlock::Text { text } => {
                        if !text.is_empty() {
                            user_content.push(json!({ "type": "input_text", "text": text }));
                        }
                    }
                    ContentBlock::Image { mime_type, data } => {
                        if supports_images {
                            user_content.push(json!({
                                "type": "input_image",
                                "image_url": format!("data:{mime_type};base64,{data}")
                            }));
                        }
                    }
                    _ => {}
                }
            }

            if !user_content.is_empty() {
                flush_images(&mut result, &mut pending_image_carriers);
                result.push(json!({
                    "role": "user",
                    "content": user_content
                }));
            }
            flush_images(&mut result, &mut pending_image_carriers);
        }
    }

    flush_images(&mut result, &mut pending_image_carriers);
    sanitize_responses_tool_pairing(result)
}

pub fn convert_api_messages_responses(
    messages: &[ApiMessage],
    current_upstream: &str,
    current_model_id: &str,
    supports_images: bool,
) -> Vec<J> {
    let wrapped: Vec<ResponsesInputMessage> = messages.iter().map(Into::into).collect();
    convert_messages_responses(&wrapped, current_upstream, current_model_id, supports_images)
}

/// Repairs orphaned `function_call_output`, deduplicates repeated outputs, and fills
/// synthetic unavailable outputs for historical non-trailing unanswered `function_call` items.
pub fn sanitize_responses_tool_pairing(items: Vec<J>) -> Vec<J> {
    fn item_call_id<'a>(item: &'a J, expected_type: &str) -> Option<&'a str> {
        (item.get("type").and_then(|v| v.as_str()) == Some(expected_type))
            .then(|| item.get("call_id").and_then(|v| v.as_str()))
            .flatten()
    }

    let mut call_ids: HashSet<String> = HashSet::new();
    let mut answered_ids: HashSet<String> = HashSet::new();
    let mut duplicate_outputs = false;

    for item in &items {
        if let Some(id) = item_call_id(item, "function_call") {
            call_ids.insert(id.to_string());
        }
        if let Some(id) = item_call_id(item, "function_call_output") {
            if !answered_ids.insert(id.to_string()) {
                duplicate_outputs = true;
            }
        }
    }

    let mut trailing_call_ids: HashSet<String> = HashSet::new();
    for item in items.iter().rev() {
        let ty = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if ty == "function_call" {
            if let Some(id) = item.get("call_id").and_then(|v| v.as_str()) {
                trailing_call_ids.insert(id.to_string());
            }
            continue;
        }
        if ty == "reasoning" {
            continue;
        }
        break;
    }

    let orphaned_outputs: HashSet<String> = answered_ids.difference(&call_ids).cloned().collect();
    let unanswered_calls: HashSet<String> = call_ids
        .difference(&answered_ids)
        .filter(|id| !trailing_call_ids.contains(*id))
        .cloned()
        .collect();

    if orphaned_outputs.is_empty() && unanswered_calls.is_empty() && !duplicate_outputs {
        return items;
    }

    let mut out = Vec::with_capacity(items.len());
    let mut pending_placeholders: Vec<J> = Vec::new();
    let mut emitted_outputs: HashSet<String> = HashSet::new();

    for item in items {
        if let Some(id) = item_call_id(&item, "function_call_output") {
            if orphaned_outputs.contains(id) || !emitted_outputs.insert(id.to_string()) {
                continue;
            }
        }
        if item.get("type").and_then(|v| v.as_str()) != Some("function_call") {
            out.append(&mut pending_placeholders);
        }
        let orphan_call_id = item_call_id(&item, "function_call")
            .filter(|id| unanswered_calls.contains(*id))
            .map(str::to_string);
        out.push(item);
        if let Some(cid) = orphan_call_id {
            pending_placeholders.push(json!({
                "type": "function_call_output",
                "call_id": cid,
                "output": "Tool execution result is unavailable (history was truncated or interrupted)."
            }));
        }
    }
    out.append(&mut pending_placeholders);
    out
}

pub fn derive_prompt_cache_key(messages: &[ResponsesInputMessage]) -> Option<String> {
    let first_text = messages.iter().find(|m| m.role == "user").and_then(|m| {
        m.content.iter().find_map(|b| match b {
            ContentBlock::Text { text } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        })
    })?;
    let mut h = Sha256::new();
    h.update(b"rustudio-responses-cache-v1\0");
    h.update(first_text.as_bytes());
    let digest = h.finalize();
    let mut hex = String::with_capacity(32);
    for b in digest.iter().take(16) {
        hex.push_str(&format!("{b:02x}"));
    }
    Some(format!("rs_{hex}"))
}

// ---------------------------------------------------------------------------
// Responses API Request Builder
// ---------------------------------------------------------------------------

pub fn build_responses_request(
    provider: &CustomProviderConfig,
    model: &ModelConfig,
    system_prompt: &str,
    messages: &[ResponsesInputMessage],
    tools: &[ToolDefinition],
    requested_thinking: ThinkingLevel,
    max_output_override: Option<u32>,
) -> J {
    let upstream_id = ReasoningEcho::upstream_identity_for(&provider.base_url);
    let input_items = convert_messages_responses(
        messages,
        &upstream_id,
        &model.id,
        model.supports_vision,
    );
    let is_siwc = provider.auth_method.is_oauth();

    let mut body = json!({
        "model": model.id,
        "stream": model.supports_streaming,
        "store": false,
        "parallel_tool_calls": true,
        "input": input_items,
    });

    if !system_prompt.trim().is_empty() {
        body["instructions"] = json!(system_prompt);
    }

    if model.supports_tools && !tools.is_empty() {
        body["tools"] = json!(convert_tools_responses(tools));
        body["tool_choice"] = json!("auto");
    }

    let caps = provider.thinking_capabilities(&model.id);
    let resolved_thinking = thinking::resolve_thinking_level(requested_thinking, &caps);
    thinking::apply_openai_responses_thinking(&mut body, resolved_thinking, &caps, is_siwc);

    // SIWC ChatGPT Plan endpoint forbids max_output_tokens, temperature, top_p, etc.
    if !is_siwc {
        let max_out = max_output_override.unwrap_or(model.max_output_tokens);
        if max_out > 0 {
            body["max_output_tokens"] = json!(max_out);
        }
        if let Some(cache_key) = derive_prompt_cache_key(messages) {
            body["prompt_cache_key"] = json!(cache_key);
        }
    } else {
        // Double check SIWC contract: remove any disallowed parameters defensively.
        if let Some(obj) = body.as_object_mut() {
            for forbidden in [
                "max_output_tokens",
                "temperature",
                "top_p",
                "top_logprobs",
                "logprobs",
                "previous_response_id",
                "background",
                "conversation",
                "metadata",
                "truncation",
                "user",
                "prompt_cache_retention",
                "prompt_cache_key",
            ] {
                obj.remove(forbidden);
            }
        }
    }

    body
}

// ---------------------------------------------------------------------------
// ResponsesFunctionCallAssembler (Ported from OpenMinis OpenAIAgentProvider.swift)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletedFunctionCall {
    pub item_id: String,
    pub call_id: String,
    pub name: String,
    pub json: String,
    pub source: &'static str,
    pub announced: bool,
    pub deltas_empty: bool,
}

#[derive(Clone, Debug)]
struct PendingFunctionCall {
    call_id: String,
    name: String,
    announced: bool,
    deltas: String,
    arguments_done: Option<String>,
}

#[derive(Default)]
pub struct ResponsesFunctionCallAssembler {
    pending: HashMap<String, PendingFunctionCall>,
    order: Vec<String>,
    item_id_by_output_idx: HashMap<usize, String>,
    completed_ids: HashSet<String>,
}

impl ResponsesFunctionCallAssembler {
    pub fn added(
        &mut self,
        item_id: &str,
        call_id: &str,
        name: &str,
        output_index: Option<usize>,
    ) {
        if self.pending.contains_key(item_id) || self.completed_ids.contains(item_id) {
            return;
        }
        self.pending.insert(
            item_id.to_string(),
            PendingFunctionCall {
                call_id: call_id.to_string(),
                name: name.to_string(),
                announced: true,
                deltas: String::new(),
                arguments_done: None,
            },
        );
        self.order.push(item_id.to_string());
        if let Some(idx) = output_index {
            self.item_id_by_output_idx.insert(idx, item_id.to_string());
        }
    }

    fn resolve(&self, item_id: Option<&str>, output_index: Option<usize>) -> Option<String> {
        if let Some(id) = item_id {
            if self.pending.contains_key(id) {
                return Some(id.to_string());
            }
        }
        if let Some(idx) = output_index {
            if let Some(id) = self.item_id_by_output_idx.get(&idx) {
                if self.pending.contains_key(id) {
                    return Some(id.clone());
                }
            }
        }
        if self.pending.len() == 1 {
            return self.pending.keys().next().cloned();
        }
        None
    }

    pub fn delta(
        &mut self,
        item_id: Option<&str>,
        output_index: Option<usize>,
        delta: &str,
    ) -> Option<(String, String)> {
        let key = self.resolve(item_id, output_index)?;
        let entry = self.pending.get_mut(&key)?;
        entry.deltas.push_str(delta);
        Some((key, entry.call_id.clone()))
    }

    pub fn arguments_done(
        &mut self,
        item_id: Option<&str>,
        output_index: Option<usize>,
        arguments: Option<&str>,
    ) {
        let Some(args) = arguments else {
            return;
        };
        let Some(key) = self.resolve(item_id, output_index) else {
            return;
        };
        if let Some(entry) = self.pending.get_mut(&key) {
            entry.arguments_done = Some(args.to_string());
        }
    }

    pub fn item_done(
        &mut self,
        item_id: &str,
        call_id: Option<&str>,
        name: Option<&str>,
        arguments: Option<&str>,
    ) -> Option<CompletedFunctionCall> {
        if self.completed_ids.contains(item_id) {
            return None;
        }
        let entry = match self.pending.remove(item_id) {
            Some(e) => e,
            None => {
                let cid = call_id?.trim();
                let nm = name?.trim();
                if cid.is_empty() || nm.is_empty() {
                    return None;
                }
                PendingFunctionCall {
                    call_id: cid.to_string(),
                    name: nm.to_string(),
                    announced: false,
                    deltas: String::new(),
                    arguments_done: None,
                }
            }
        };
        self.order.retain(|id| id != item_id);
        self.completed_ids.insert(item_id.to_string());
        Some(Self::finalize(item_id, entry, arguments))
    }

    pub fn flush(&mut self, output_arguments: &HashMap<String, String>) -> Vec<CompletedFunctionCall> {
        let ids = std::mem::take(&mut self.order);
        let mut out = Vec::new();
        for id in ids {
            if let Some(entry) = self.pending.remove(&id) {
                self.completed_ids.insert(id.clone());
                let arg = output_arguments.get(&id).map(String::as_str);
                out.push(Self::finalize(&id, entry, arg));
            }
        }
        out
    }

    fn finalize(
        item_id: &str,
        entry: PendingFunctionCall,
        item_arguments: Option<&str>,
    ) -> CompletedFunctionCall {
        let non_empty = |s: Option<&str>| -> Option<String> {
            s.map(str::trim)
                .filter(|t| !t.is_empty())
                .map(|_| s.unwrap().to_string())
        };
        let deltas_empty = entry.deltas.trim().is_empty();
        let (json, source) = if let Some(a) = non_empty(item_arguments) {
            (a, "item")
        } else if let Some(a) = non_empty(entry.arguments_done.as_deref()) {
            (a, "argumentsDone")
        } else {
            (entry.deltas, "deltas")
        };
        CompletedFunctionCall {
            item_id: item_id.to_string(),
            call_id: entry.call_id,
            name: entry.name,
            json,
            source,
            announced: entry.announced,
            deltas_empty,
        }
    }
}

// ---------------------------------------------------------------------------
// Responses SSE Stream Decoder
// ---------------------------------------------------------------------------

pub struct ResponsesSseDecoder {
    model_name: String,
    upstream_identity: String,
    include_thinking: bool,
    started: bool,
    text_open: bool,
    thinking_cids: HashMap<String, usize>,
    next_thinking_cid: usize,
    tool_cids: HashMap<String, usize>,
    next_tool_cid: usize,
    current_reasoning_item_id: Option<String>,
    has_tool_calls: bool,
    saw_terminal: bool,
    saw_done_marker: bool,
    assembler: ResponsesFunctionCallAssembler,
    captured_echo_items: Vec<ReasoningEchoItem>,
    line_buf: String,
    secrets_to_redact: Vec<String>,
}

impl ResponsesSseDecoder {
    pub fn new(
        model_name: String,
        base_url: &str,
        include_thinking: bool,
        secrets_to_redact: Vec<String>,
    ) -> Self {
        Self {
            model_name,
            upstream_identity: ReasoningEcho::upstream_identity_for(base_url),
            include_thinking,
            started: false,
            text_open: false,
            thinking_cids: HashMap::new(),
            next_thinking_cid: 10,
            tool_cids: HashMap::new(),
            next_tool_cid: 100,
            current_reasoning_item_id: None,
            has_tool_calls: false,
            saw_terminal: false,
            saw_done_marker: false,
            assembler: ResponsesFunctionCallAssembler::default(),
            captured_echo_items: Vec::new(),
            line_buf: String::new(),
            secrets_to_redact,
        }
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<ResponsesOutputEvent> {
        let mut out = Vec::new();
        self.ensure_started(&mut out);
        let chunk = String::from_utf8_lossy(bytes);
        self.line_buf.push_str(&chunk);
        while let Some(nl) = self.line_buf.find('\n') {
            let line = self.line_buf[..nl].trim_end_matches('\r').to_string();
            self.line_buf.drain(..=nl);
            self.handle_line(&line, &mut out);
        }
        out
    }

    pub fn finish(&mut self) -> Vec<ResponsesOutputEvent> {
        let mut out = Vec::new();
        if !self.line_buf.trim().is_empty() {
            let rem = std::mem::take(&mut self.line_buf);
            self.handle_line(rem.trim(), &mut out);
        }
        if !self.saw_terminal {
            self.close_open_blocks(&mut out);
            if self.saw_done_marker {
                out.push(ResponsesOutputEvent::Stream(StreamEvent::MessageDelta {
                    stop_reason: Some(if self.has_tool_calls {
                        "tool_use".into()
                    } else {
                        "message_end".into()
                    }),
                }));
                out.push(ResponsesOutputEvent::Stream(StreamEvent::MessageStop));
            } else {
                out.push(ResponsesOutputEvent::Stream(StreamEvent::Error {
                    code: "stream_interrupted".into(),
                    message: "Response stream closed unexpectedly before completion.".into(),
                }));
            }
            self.saw_terminal = true;
        }
        out
    }

    fn ensure_started(&mut self, out: &mut Vec<ResponsesOutputEvent>) {
        if !self.started {
            self.started = true;
            out.push(ResponsesOutputEvent::Stream(StreamEvent::MessageStart {
                metadata: StreamMetadata {
                    model_name: Some(self.model_name.clone()),
                    agentic_mode: Some(false),
                },
            }));
        }
    }

    fn close_open_blocks(&mut self, out: &mut Vec<ResponsesOutputEvent>) {
        let mut t_cids: Vec<usize> = self.thinking_cids.values().copied().collect();
        t_cids.sort_unstable();
        self.thinking_cids.clear();
        for cid in t_cids {
            out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentEnd { content_id: cid }));
        }
        if self.text_open {
            self.text_open = false;
            out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentEnd { content_id: 0 }));
        }
        let mut fc_cids: Vec<usize> = self.tool_cids.values().copied().collect();
        fc_cids.sort_unstable();
        self.tool_cids.clear();
        for cid in fc_cids {
            out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentEnd { content_id: cid }));
        }
    }

    fn redact(&self, msg: &str) -> String {
        let refs: Vec<&str> = self.secrets_to_redact.iter().map(String::as_str).collect();
        secrets::redact_secrets(msg, &refs)
    }

    fn emit_completed_call(
        &mut self,
        call: CompletedFunctionCall,
        out: &mut Vec<ResponsesOutputEvent>,
    ) {
        if let Some(cid) = self.tool_cids.remove(&call.item_id) {
            if !call.json.is_empty() {
                if call.deltas_empty {
                    out.push(ResponsesOutputEvent::Stream(StreamEvent::JsonDelta {
                        content_id: cid,
                        json_delta: call.json,
                    }));
                } else if call.source != "deltas" {
                    out.push(ResponsesOutputEvent::ToolArgumentsOverride {
                        content_id: cid,
                        json: call.json,
                    });
                }
            }
            out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentEnd { content_id: cid }));
        } else {
            let dual_id = encode_dual_id(&call.call_id, Some(&call.item_id));
            let cid = self.next_tool_cid;
            self.next_tool_cid += 1;
            self.has_tool_calls = true;
            out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentStart {
                content_id: cid,
                block_type: "tool_use".into(),
                tool_id: Some(dual_id),
                tool_name: Some(call.name),
                thought_signature: None,
            }));
            if !call.json.is_empty() {
                out.push(ResponsesOutputEvent::Stream(StreamEvent::JsonDelta {
                    content_id: cid,
                    json_delta: call.json,
                }));
            }
            out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentEnd { content_id: cid }));
        }
    }

    fn handle_line(&mut self, line: &str, out: &mut Vec<ResponsesOutputEvent>) {
        let Some(data) = line.strip_prefix("data:") else {
            return;
        };
        let payload = data.strip_prefix(' ').unwrap_or(data).trim();
        if payload.is_empty() {
            return;
        }
        if payload == "[DONE]" {
            self.saw_done_marker = true;
            if !self.saw_terminal {
                self.close_open_blocks(out);
                out.push(ResponsesOutputEvent::Stream(StreamEvent::MessageDelta {
                    stop_reason: Some(if self.has_tool_calls {
                        "tool_use".into()
                    } else {
                        "message_end".into()
                    }),
                }));
                out.push(ResponsesOutputEvent::Stream(StreamEvent::MessageStop));
                self.saw_terminal = true;
            }
            return;
        }
        let Ok(v) = serde_json::from_str::<J>(payload) else {
            return;
        };
        let ty = v.get("type").and_then(|s| s.as_str()).unwrap_or("");
        match ty {
            "response.created" => {
                if let Some(m) = v.pointer("/response/model").and_then(|s| s.as_str()) {
                    if !m.is_empty() {
                        self.model_name = m.to_string();
                    }
                }
            }
            "response.output_item.added" => {
                let item = v.get("item").unwrap_or(&J::Null);
                let item_type = item.get("type").and_then(|s| s.as_str()).unwrap_or("");
                if item_type == "reasoning" {
                    let item_id = item
                        .get("id")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .to_string();
                    if !item_id.is_empty() {
                        self.current_reasoning_item_id = Some(item_id.clone());
                        if self.include_thinking && !self.thinking_cids.contains_key(&item_id) {
                            let cid = self.next_thinking_cid;
                            self.next_thinking_cid += 1;
                            self.thinking_cids.insert(item_id, cid);
                            out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentStart {
                                content_id: cid,
                                block_type: "thinking".into(),
                                tool_id: None,
                                tool_name: None,
                                thought_signature: None,
                            }));
                        }
                    }
                } else if item_type == "function_call" {
                    if self.text_open {
                        self.text_open = false;
                        out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentEnd { content_id: 0 }));
                    }
                    let item_id = item.get("id").and_then(|s| s.as_str()).unwrap_or("");
                    let call_id = item.get("call_id").and_then(|s| s.as_str()).unwrap_or(item_id);
                    let name = item.get("name").and_then(|s| s.as_str()).unwrap_or("");
                    let out_idx = v
                        .get("output_index")
                        .and_then(|n| n.as_u64())
                        .map(|n| n as usize);
                    if !item_id.is_empty() && !name.is_empty() {
                        self.has_tool_calls = true;
                        self.assembler.added(item_id, call_id, name, out_idx);
                        let cid = self.next_tool_cid;
                        self.next_tool_cid += 1;
                        self.tool_cids.insert(item_id.to_string(), cid);
                        out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentStart {
                            content_id: cid,
                            block_type: "tool_use".into(),
                            tool_id: Some(encode_dual_id(call_id, Some(item_id))),
                            tool_name: Some(name.to_string()),
                            thought_signature: None,
                        }));
                    }
                }
            }
            "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
                if let Some(delta) = v.get("delta").and_then(|s| s.as_str()) {
                    if !delta.is_empty() && self.include_thinking {
                        let item_id = v
                            .get("item_id")
                            .and_then(|s| s.as_str())
                            .map(str::to_string)
                            .or_else(|| self.current_reasoning_item_id.clone())
                            .unwrap_or_else(|| "reasoning-0".into());
                        let cid = if let Some(&existing) = self.thinking_cids.get(&item_id) {
                            existing
                        } else {
                            let cid = self.next_thinking_cid;
                            self.next_thinking_cid += 1;
                            self.thinking_cids.insert(item_id, cid);
                            out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentStart {
                                content_id: cid,
                                block_type: "thinking".into(),
                                tool_id: None,
                                tool_name: None,
                                thought_signature: None,
                            }));
                            cid
                        };
                        out.push(ResponsesOutputEvent::Stream(StreamEvent::ThinkingDelta {
                            content_id: cid,
                            thinking: delta.to_string(),
                            signature: None,
                        }));
                    }
                }
            }
            "response.output_text.delta" => {
                if let Some(delta) = v.get("delta").and_then(|s| s.as_str()) {
                    if !delta.is_empty() {
                        if !self.text_open {
                            self.text_open = true;
                            out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentStart {
                                content_id: 0,
                                block_type: "text".into(),
                                tool_id: None,
                                tool_name: None,
                                thought_signature: None,
                            }));
                        }
                        out.push(ResponsesOutputEvent::Stream(StreamEvent::TextDelta {
                            content_id: 0,
                            text: delta.to_string(),
                        }));
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(delta) = v.get("delta").and_then(|s| s.as_str()) {
                    let item_id = v.get("item_id").and_then(|s| s.as_str());
                    let out_idx = v
                        .get("output_index")
                        .and_then(|n| n.as_u64())
                        .map(|n| n as usize);
                    if let Some((resolved_item_id, _)) = self.assembler.delta(item_id, out_idx, delta) {
                        if let Some(&cid) = self.tool_cids.get(&resolved_item_id) {
                            out.push(ResponsesOutputEvent::Stream(StreamEvent::JsonDelta {
                                content_id: cid,
                                json_delta: delta.to_string(),
                            }));
                        }
                    }
                }
            }
            "response.function_call_arguments.done" => {
                let item_id = v.get("item_id").and_then(|s| s.as_str());
                let out_idx = v
                    .get("output_index")
                    .and_then(|n| n.as_u64())
                    .map(|n| n as usize);
                let args = v.get("arguments").and_then(|s| s.as_str());
                self.assembler.arguments_done(item_id, out_idx, args);
            }
            "response.output_item.done" => {
                let item = v.get("item").unwrap_or(&J::Null);
                match item.get("type").and_then(|s| s.as_str()).unwrap_or("") {
                    "reasoning" => {
                        if let Some(id) = item.get("id").and_then(|s| s.as_str()) {
                            if self.current_reasoning_item_id.as_deref() == Some(id) {
                                self.current_reasoning_item_id = None;
                            }
                            if let Some(cid) = self.thinking_cids.remove(id) {
                                out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentEnd {
                                    content_id: cid,
                                }));
                            }
                            self.record_reasoning_item(item);
                        }
                    }
                    "function_call" => {
                        let item_id = item.get("id").and_then(|s| s.as_str()).unwrap_or("");
                        let call_id = item.get("call_id").and_then(|s| s.as_str());
                        let name = item.get("name").and_then(|s| s.as_str());
                        let args = item.get("arguments").and_then(|s| s.as_str());
                        if let Some(done_call) =
                            self.assembler.item_done(item_id, call_id, name, args)
                        {
                            self.emit_completed_call(done_call, out);
                        }
                    }
                    _ => {}
                }
            }
            "response.completed" => {
                let resp = v.get("response").unwrap_or(&J::Null);
                self.finish_response_object(resp, false, out);
            }
            "response.incomplete" => {
                let resp = v.get("response").unwrap_or(&J::Null);
                self.finish_response_object(resp, true, out);
            }
            "response.failed" => {
                let err = v.pointer("/response/error").unwrap_or(&J::Null);
                let code = err
                    .get("code")
                    .and_then(|s| s.as_str())
                    .unwrap_or("response_failed")
                    .to_string();
                let raw_msg = err
                    .get("message")
                    .and_then(|s| s.as_str())
                    .unwrap_or("Response failed");
                self.close_open_blocks(out);
                out.push(ResponsesOutputEvent::Stream(StreamEvent::Error {
                    code,
                    message: self.redact(raw_msg),
                }));
                self.saw_terminal = true;
            }
            "error" => {
                let err = v.get("error").unwrap_or(&v);
                let code = err
                    .get("code")
                    .and_then(|s| s.as_str())
                    .unwrap_or("responses_error")
                    .to_string();
                let raw_msg = err
                    .get("message")
                    .and_then(|s| s.as_str())
                    .unwrap_or("OpenAI Responses API error");
                self.close_open_blocks(out);
                out.push(ResponsesOutputEvent::Stream(StreamEvent::Error {
                    code,
                    message: self.redact(raw_msg),
                }));
                self.saw_terminal = true;
            }
            _ => {}
        }
    }

    fn record_reasoning_item(&mut self, item: &J) {
        let Some(id) = item.get("id").and_then(|s| s.as_str()).filter(|s| !s.is_empty()) else {
            return;
        };
        let encrypted = item
            .get("encrypted_content")
            .and_then(|s| s.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let summary: Vec<String> = item
            .get("summary")
            .and_then(|s| s.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|p| p.get("text").and_then(|t| t.as_str()).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(existing) = self.captured_echo_items.iter_mut().find(|e| e.id == id) {
            if encrypted.is_some() {
                existing.encrypted_content = encrypted;
            }
            if !summary.is_empty() {
                existing.summary = summary;
            }
        } else {
            self.captured_echo_items.push(ReasoningEchoItem {
                id: id.to_string(),
                encrypted_content: encrypted,
                summary,
            });
        }
    }

    fn finish_response_object(
        &mut self,
        resp: &J,
        incomplete_event: bool,
        out: &mut Vec<ResponsesOutputEvent>,
    ) {
        let mut output_arguments: HashMap<String, String> = HashMap::new();
        if let Some(items) = resp.get("output").and_then(|a| a.as_array()) {
            for item in items {
                match item.get("type").and_then(|s| s.as_str()).unwrap_or("") {
                    "reasoning" => self.record_reasoning_item(item),
                    "function_call" => {
                        let id = item.get("id").and_then(|s| s.as_str()).unwrap_or("");
                        let args = item.get("arguments").and_then(|s| s.as_str()).unwrap_or("");
                        if !id.is_empty() && !args.is_empty() {
                            output_arguments.insert(id.to_string(), args.to_string());
                        }
                        // Also capture unannounced function calls present only in response.completed
                        let call_id = item.get("call_id").and_then(|s| s.as_str());
                        let name = item.get("name").and_then(|s| s.as_str());
                        if let Some(done_call) =
                            self.assembler.item_done(id, call_id, name, (!args.is_empty()).then_some(args))
                        {
                            self.emit_completed_call(done_call, out);
                        }
                    }
                    _ => {}
                }
            }
        }
        for flushed in self.assembler.flush(&output_arguments) {
            self.emit_completed_call(flushed, out);
        }

        if let Some(u) = resp.get("usage").filter(|u| u.is_object()) {
            let input_tokens = u.get("input_tokens").and_then(|n| n.as_u64());
            let output_tokens = u.get("output_tokens").and_then(|n| n.as_u64());
            let cache_read_tokens = u
                .pointer("/input_tokens_details/cached_tokens")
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

        if !self.captured_echo_items.is_empty() {
            out.push(ResponsesOutputEvent::ReasoningEcho(ReasoningEcho {
                provider_kind: RESPONSES_PROVIDER_KIND.into(),
                model_id: self.model_name.clone(),
                upstream_identity: Some(self.upstream_identity.clone()),
                items: std::mem::take(&mut self.captured_echo_items),
            }));
        }

        self.close_open_blocks(out);

        let api_status = resp.get("status").and_then(|s| s.as_str()).unwrap_or("");
        let inc_reason = resp
            .pointer("/incomplete_details/reason")
            .and_then(|s| s.as_str())
            .unwrap_or("unknown");

        if incomplete_event || api_status == "incomplete" {
            out.push(ResponsesOutputEvent::Incomplete {
                reason: inc_reason.to_string(),
            });
            out.push(ResponsesOutputEvent::Stream(StreamEvent::MessageDelta {
                stop_reason: Some(inc_reason.to_string()),
            }));
        } else {
            out.push(ResponsesOutputEvent::Stream(StreamEvent::MessageDelta {
                stop_reason: Some(if self.has_tool_calls {
                    "tool_use".into()
                } else {
                    "message_end".into()
                }),
            }));
        }
        out.push(ResponsesOutputEvent::Stream(StreamEvent::MessageStop));
        self.saw_terminal = true;
    }
}

/// Parses a complete non-streaming OpenAI Responses API JSON body (`stream: false`).
pub fn parse_non_streaming_responses_body(
    model_name: String,
    base_url: &str,
    body: &str,
    include_thinking: bool,
) -> Result<Vec<ResponsesOutputEvent>, String> {
    let v: J = serde_json::from_str(body)
        .map_err(|e| format!("Invalid OpenAI Responses JSON payload: {e}"))?;
    let mut out = Vec::new();
    out.push(ResponsesOutputEvent::Stream(StreamEvent::MessageStart {
        metadata: StreamMetadata {
            model_name: Some(
                v.get("model")
                    .and_then(|s| s.as_str())
                    .unwrap_or(&model_name)
                    .to_string(),
            ),
            agentic_mode: Some(false),
        },
    }));

    let upstream_id = ReasoningEcho::upstream_identity_for(base_url);
    let mut echo_items = Vec::new();
    let mut has_tool_calls = false;

    if let Some(items) = v.get("output").and_then(|a| a.as_array()) {
        for (idx, item) in items.iter().enumerate() {
            match item.get("type").and_then(|s| s.as_str()).unwrap_or("") {
                "reasoning" => {
                    if let Some(id) = item.get("id").and_then(|s| s.as_str()) {
                        let enc = item
                            .get("encrypted_content")
                            .and_then(|s| s.as_str())
                            .map(str::to_string);
                        let summary: Vec<String> = item
                            .get("summary")
                            .and_then(|s| s.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|p| {
                                        p.get("text").and_then(|t| t.as_str()).map(str::to_string)
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        if include_thinking && !summary.is_empty() {
                            let cid = 10 + idx;
                            out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentStart {
                                content_id: cid,
                                block_type: "thinking".into(),
                                tool_id: None,
                                tool_name: None,
                                thought_signature: None,
                            }));
                            out.push(ResponsesOutputEvent::Stream(StreamEvent::ThinkingDelta {
                                content_id: cid,
                                thinking: summary.join("\n"),
                                signature: None,
                            }));
                            out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentEnd {
                                content_id: cid,
                            }));
                        }
                        echo_items.push(ReasoningEchoItem {
                            id: id.to_string(),
                            encrypted_content: enc,
                            summary,
                        });
                    }
                }
                "message" => {
                    if let Some(content) = item.get("content").and_then(|a| a.as_array()) {
                        for part in content {
                            if let Some(txt) = part.get("text").and_then(|s| s.as_str()) {
                                if !txt.is_empty() {
                                    out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentStart {
                                        content_id: 0,
                                        block_type: "text".into(),
                                        tool_id: None,
                                        tool_name: None,
                                        thought_signature: None,
                                    }));
                                    out.push(ResponsesOutputEvent::Stream(StreamEvent::TextDelta {
                                        content_id: 0,
                                        text: txt.to_string(),
                                    }));
                                    out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentEnd {
                                        content_id: 0,
                                    }));
                                }
                            }
                        }
                    }
                }
                "function_call" => {
                    let fc_id = item.get("id").and_then(|s| s.as_str());
                    let call_id = item
                        .get("call_id")
                        .and_then(|s| s.as_str())
                        .or(fc_id)
                        .unwrap_or("call_nonstream");
                    let name = item.get("name").and_then(|s| s.as_str()).unwrap_or("");
                    let args = item.get("arguments").and_then(|s| s.as_str()).unwrap_or("{}");
                    let cid = 100 + idx;
                    has_tool_calls = true;
                    out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentStart {
                        content_id: cid,
                        block_type: "tool_use".into(),
                        tool_id: Some(encode_dual_id(call_id, fc_id)),
                        tool_name: Some(name.to_string()),
                        thought_signature: None,
                    }));
                    out.push(ResponsesOutputEvent::Stream(StreamEvent::JsonDelta {
                        content_id: cid,
                        json_delta: args.to_string(),
                    }));
                    out.push(ResponsesOutputEvent::Stream(StreamEvent::ContentEnd {
                        content_id: cid,
                    }));
                }
                _ => {}
            }
        }
    }

    if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
        out.push(ResponsesOutputEvent::Stream(StreamEvent::Usage {
            input_tokens: u.get("input_tokens").and_then(|n| n.as_u64()),
            output_tokens: u.get("output_tokens").and_then(|n| n.as_u64()),
            cache_read_tokens: u
                .pointer("/input_tokens_details/cached_tokens")
                .and_then(|n| n.as_u64())
                .filter(|&n| n > 0),
        }));
    }

    if !echo_items.is_empty() {
        out.push(ResponsesOutputEvent::ReasoningEcho(ReasoningEcho {
            provider_kind: RESPONSES_PROVIDER_KIND.into(),
            model_id: model_name,
            upstream_identity: Some(upstream_id),
            items: echo_items,
        }));
    }

    let status = v.get("status").and_then(|s| s.as_str()).unwrap_or("completed");
    if status == "incomplete" {
        let reason = v
            .pointer("/incomplete_details/reason")
            .and_then(|s| s.as_str())
            .unwrap_or("unknown")
            .to_string();
        out.push(ResponsesOutputEvent::Incomplete { reason });
    }
    out.push(ResponsesOutputEvent::Stream(StreamEvent::MessageDelta {
        stop_reason: Some(if has_tool_calls {
            "tool_use".into()
        } else {
            "message_end".into()
        }),
    }));
    out.push(ResponsesOutputEvent::Stream(StreamEvent::MessageStop));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant::providers::{builtin_openai_chatgpt_oauth, preset_xingchi};

    #[test]
    fn xingchi_request_construction_matches_responses_and_gpt_6_1_sol_spec() {
        let xingchi = preset_xingchi();
        let sol = xingchi.find_model("gpt-6.1-sol").unwrap();
        let msgs = vec![ResponsesInputMessage {
            role: "user".into(),
            content: vec![ContentBlock::Text {
                text: "Inspect Workspace".into(),
            }],
            reasoning_echo: None,
        }];
        let tools = vec![ToolDefinition {
            name: "get_tree".into(),
            description: "Inspect DataModel".into(),
            input_schema: json!({"type": "object", "properties": {"depth": {"type": "integer"}}}),
        }];

        let body = build_responses_request(
            &xingchi,
            sol,
            "You are a Roblox assistant",
            &msgs,
            &tools,
            ThinkingLevel::Minimal,
            None,
        );
        assert_eq!(body["model"], "gpt-6.1-sol");
        assert_eq!(body["instructions"], "You are a Roblox assistant");
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        assert_eq!(body["max_output_tokens"], 128_000);
        // Minimal must snap to Low on gpt-6.1-sol and omit temperature
        assert_eq!(body["reasoning"]["effort"], "low");
        assert_eq!(body["reasoning"]["summary"], "auto");
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert!(body.get("temperature").is_none());
        // Internally tagged tool format with strict: false
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["name"], "get_tree");
        assert_eq!(body["tools"][0]["strict"], false);
        assert!(body["tools"][0].get("function").is_none());
        assert!(body.get("prompt_cache_key").is_some());
    }

    #[test]
    fn siwc_oauth_request_strips_forbidden_parameters() {
        let oauth_prov = builtin_openai_chatgpt_oauth();
        let model = oauth_prov.find_model("gpt-5.4").unwrap();
        let msgs = vec![ResponsesInputMessage {
            role: "user".into(),
            content: vec![ContentBlock::Text { text: "hi".into() }],
            reasoning_echo: None,
        }];
        let body = build_responses_request(
            &oauth_prov,
            model,
            "sys",
            &msgs,
            &[],
            ThinkingLevel::High,
            Some(32_768),
        );
        assert!(body.get("max_output_tokens").is_none());
        assert!(body.get("temperature").is_none());
        assert!(body.get("top_p").is_none());
        assert!(body.get("prompt_cache_key").is_none());
        assert_eq!(body["instructions"], "sys");
        assert_eq!(body["reasoning"]["effort"], "high");
    }

    #[test]
    fn sse_decoder_handles_text_reasoning_parallel_tool_calls_usage_and_echo() {
        let mut dec = ResponsesSseDecoder::new(
            "gpt-6.1-sol".into(),
            "https://api.xingchiapi.com",
            true,
            vec!["secret-key-abc".into()],
        );
        let sse = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-6.1-sol\"}}\n\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[]}}\n\n",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"item_id\":\"rs_1\",\"delta\":\"Planning tree read\"}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"encrypted_content\":\"enc_blob_1\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"Planning tree read\"}]}}\n\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"id\":\"fc_a\",\"type\":\"function_call\",\"call_id\":\"call_a\",\"name\":\"get_tree\"}}\n\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_a\",\"delta\":\"{\\\"depth\\\":2}\"}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"id\":\"fc_a\",\"type\":\"function_call\",\"call_id\":\"call_a\",\"name\":\"get_tree\",\"arguments\":\"{\\\"depth\\\":2}\"}}\n\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":2,\"item\":{\"id\":\"fc_b\",\"type\":\"function_call\",\"call_id\":\"call_b\",\"name\":\"read_output\"}}\n\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_b\",\"delta\":\"{}\"}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":2,\"item\":{\"id\":\"fc_b\",\"type\":\"function_call\",\"call_id\":\"call_b\",\"name\":\"read_output\",\"arguments\":\"{}\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":5000,\"input_tokens_details\":{\"cached_tokens\":1200},\"output_tokens\":240},\"output\":[{\"id\":\"rs_1\",\"type\":\"reasoning\",\"encrypted_content\":\"enc_blob_1\"}]}}\n\n",
        );

        let evs = dec.push_bytes(sse.as_bytes());
        assert!(evs.iter().any(|e| matches!(
            e,
            ResponsesOutputEvent::Stream(StreamEvent::ThinkingDelta { thinking, .. }) if thinking == "Planning tree read"
        )));
        assert!(evs.iter().any(|e| matches!(
            e,
            ResponsesOutputEvent::Stream(StreamEvent::ContentStart { tool_id: Some(id), tool_name: Some(name), .. })
                if id == "call_a|fc_a" && name == "get_tree"
        )));
        assert!(evs.iter().any(|e| matches!(
            e,
            ResponsesOutputEvent::Stream(StreamEvent::ContentStart { tool_id: Some(id), tool_name: Some(name), .. })
                if id == "call_b|fc_b" && name == "read_output"
        )));
        assert!(evs.iter().any(|e| matches!(
            e,
            ResponsesOutputEvent::Stream(StreamEvent::Usage {
                input_tokens: Some(5000),
                output_tokens: Some(240),
                cache_read_tokens: Some(1200),
            })
        )));
        assert!(evs.iter().any(|e| matches!(
            e,
            ResponsesOutputEvent::ReasoningEcho(echo)
                if echo.items.len() == 1
                    && echo.items[0].id == "rs_1"
                    && echo.items[0].encrypted_content.as_deref() == Some("enc_blob_1")
        )));
        assert!(evs
            .iter()
            .any(|e| matches!(e, ResponsesOutputEvent::Stream(StreamEvent::MessageStop))));
    }

    #[test]
    fn incomplete_failed_and_interrupted_streams_surface_explicitly() {
        let mut inc = ResponsesSseDecoder::new("gpt-6.1-sol".into(), "https://api.xingchiapi.com", true, vec![]);
        let evs = inc.push_bytes(
            concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Partial\"}\n\n",
                "data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n",
            )
            .as_bytes(),
        );
        assert!(evs.iter().any(|e| matches!(
            e,
            ResponsesOutputEvent::Incomplete { reason } if reason == "max_output_tokens"
        )));
        assert!(evs
            .iter()
            .any(|e| matches!(e, ResponsesOutputEvent::Stream(StreamEvent::MessageStop))));

        let mut interrupted =
            ResponsesSseDecoder::new("gpt-6.1-sol".into(), "https://api.xingchiapi.com", true, vec![]);
        let _ = interrupted.push_bytes(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"Cut\"}\n\n");
        let finish_evs = interrupted.finish();
        assert!(finish_evs.iter().any(|e| matches!(
            e,
            ResponsesOutputEvent::Stream(StreamEvent::Error { code, .. }) if code == "stream_interrupted"
        )));

        let mut failed = ResponsesSseDecoder::new(
            "gpt-6.1-sol".into(),
            "https://api.xingchiapi.com",
            true,
            vec!["top-secret-key".into()],
        );
        let fail_evs = failed.push_bytes(
            b"data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"auth_error\",\"message\":\"bad key top-secret-key\"}}}\n\n",
        );
        assert!(fail_evs.iter().any(|e| matches!(
            e,
            ResponsesOutputEvent::Stream(StreamEvent::Error { message, .. }) if !message.contains("top-secret-key")
        )));
    }

    #[test]
    fn message_conversion_scopes_encrypted_reasoning_buffers_tool_images_and_sanitizes_fc_id() {
        let echo = ReasoningEcho {
            provider_kind: RESPONSES_PROVIDER_KIND.into(),
            model_id: "gpt-6.1-sol".into(),
            upstream_identity: Some("https://api.xingchiapi.com".into()),
            items: vec![ReasoningEchoItem {
                id: "rs_real_1".into(),
                encrypted_content: Some("enc_only_for_xingchi".into()),
                summary: vec!["Checked scripts".into()],
            }],
        };

        let history = vec![
            ResponsesInputMessage {
                role: "user".into(),
                content: vec![ContentBlock::Text { text: "Look".into() }],
                reasoning_echo: None,
            },
            ResponsesInputMessage {
                role: "assistant".into(),
                content: vec![
                    ContentBlock::ToolUse {
                        id: "call_1|nonfc_99".into(),
                        name: "screenshot".into(),
                        input: json!({}),
                        thought_signature: None,
                    },
                    ContentBlock::ToolUse {
                        id: "call_2|fc_ok_2".into(),
                        name: "get_tree".into(),
                        input: json!({}),
                        thought_signature: None,
                    },
                ],
                reasoning_echo: Some(echo),
            },
            ResponsesInputMessage {
                role: "user".into(),
                content: vec![
                    ContentBlock::ToolResult {
                        id: "call_1|nonfc_99".into(),
                        name: "screenshot".into(),
                        content: vec![
                            json!({"type": "text", "text": "Captured"}),
                            json!({"type": "image", "mimeType": "image/jpeg", "data": "AAAA"}),
                        ],
                        is_error: Some(false),
                    },
                    ContentBlock::ToolResult {
                        id: "call_2|fc_ok_2".into(),
                        name: "get_tree".into(),
                        content: vec![json!({"type": "text", "text": "Workspace"})],
                        is_error: Some(false),
                    },
                ],
                reasoning_echo: None,
            },
        ];

        // Same upstream preserves encrypted_content
        let same = convert_messages_responses(&history, "https://api.xingchiapi.com", "gpt-6.1-sol", true);
        assert_eq!(same[1]["type"], "reasoning");
        assert_eq!(same[1]["encrypted_content"], "enc_only_for_xingchi");
        assert!(same[2]["id"].as_str().unwrap().starts_with("fc_syn_"));
        assert_eq!(same[3]["id"], "fc_ok_2");
        // Parallel tool outputs stay contiguous; buffered image carrier arrives AFTER both outputs!
        assert_eq!(same[4]["type"], "function_call_output");
        assert_eq!(same[5]["type"], "function_call_output");
        assert_eq!(same[6]["role"], "user");
        assert_eq!(same[6]["content"][0]["type"], "input_image");

        // Different upstream strips encrypted_content
        let cross = convert_messages_responses(&history, "openai-official", "gpt-5.4", true);
        assert_eq!(cross[1]["type"], "reasoning");
        assert!(cross[1].get("encrypted_content").is_none());

        // Assistant tool turn with NO echo emits id-less reasoning item (never rs_syn_!)
        let no_echo = vec![ResponsesInputMessage {
            role: "assistant".into(),
            content: vec![ContentBlock::ToolUse {
                id: "call_x".into(),
                name: "get_tree".into(),
                input: json!({}),
                thought_signature: None,
            }],
            reasoning_echo: None,
        }];
        let out_no_echo = convert_messages_responses(&no_echo, "https://api.xingchiapi.com", "gpt-6.1-sol", true);
        assert_eq!(out_no_echo[0]["type"], "reasoning");
        assert!(out_no_echo[0].get("id").is_none());
    }

    #[test]
    fn sse_output_item_done_only_args_emits_single_json_delta() {
        let mut dec = ResponsesSseDecoder::new(
            "gpt-6.1-sol".into(),
            "https://api.xingchiapi.com",
            true,
            Vec::new(),
        );
        let sse = concat!(
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"get_tree\",\"arguments\":\"\"}}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"get_tree\",\"arguments\":\"{\\\"path\\\":\\\"Workspace\\\"}\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[]}}\n\n",
        );
        let mut evts = dec.push_bytes(sse.as_bytes());
        evts.extend(dec.finish());

        let json_deltas: Vec<String> = evts
            .iter()
            .filter_map(|e| match e {
                ResponsesOutputEvent::Stream(StreamEvent::JsonDelta { json_delta, .. }) => {
                    Some(json_delta.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(json_deltas, vec!["{\"path\":\"Workspace\"}"]);
        assert!(!evts
            .iter()
            .any(|e| matches!(e, ResponsesOutputEvent::ToolArgumentsOverride { .. })));
    }

    #[test]
    fn sse_streamed_deltas_plus_item_done_override_never_duplicates_json() {
        let mut dec = ResponsesSseDecoder::new(
            "gpt-6.1-sol".into(),
            "https://api.xingchiapi.com",
            true,
            Vec::new(),
        );
        let sse = concat!(
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"fc_2\",\"type\":\"function_call\",\"call_id\":\"call_2\",\"name\":\"edit_script\",\"arguments\":\"\"}}\n\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_2\",\"output_index\":0,\"delta\":\"{\\\"a\\\":\"}\n\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_2\",\"output_index\":0,\"delta\":\"1}\"}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"fc_2\",\"type\":\"function_call\",\"call_id\":\"call_2\",\"name\":\"edit_script\",\"arguments\":\"{\\\"a\\\":2}\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_2\",\"status\":\"completed\",\"output\":[]}}\n\n",
        );
        let mut evts = dec.push_bytes(sse.as_bytes());
        evts.extend(dec.finish());

        let json_deltas: Vec<String> = evts
            .iter()
            .filter_map(|e| match e {
                ResponsesOutputEvent::Stream(StreamEvent::JsonDelta { json_delta, .. }) => {
                    Some(json_delta.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(json_deltas, vec!["{\"a\":", "1}"]);

        let overrides: Vec<String> = evts
            .iter()
            .filter_map(|e| match e {
                ResponsesOutputEvent::ToolArgumentsOverride { json, .. } => Some(json.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(overrides, vec!["{\"a\":2}"]);
    }
}
