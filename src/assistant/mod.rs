//! Native Roblox Studio AI Assistant for Rustudio.
//!
//! Talks directly to Roblox's official Studio Assistant backend
//! (`apis.roblox.com/studio-assistant/v1/*`, `credit-metering-service`, and
//! `wss://realtime-signalr.roblox.com/userhub`) using the signed-in Roblox
//! session, and executes tool calls against Rustudio's live editor & Luau VM.

pub mod appearance;
pub mod byok;
pub mod compaction;
pub mod hub_ui;
pub mod oauth;
pub mod providers;
pub mod responses;
pub mod secrets;
pub mod thinking;
pub mod tools;
pub mod ui;
pub mod voice;

use std::collections::{HashMap, HashSet};
#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use std::time::{SystemTime, UNIX_EPOCH};

use rustudio_account::assistant::{
    self as api, ApiMessage, AssistantMode, ContentBlock, ConversationPayload,
    CreateConversationRequest, LlmConfig, QuotaSummary, SequenceBuffer, StreamEvent,
    SystemPromptRequest,
};
#[cfg(not(target_arch = "wasm32"))]
use rustudio_account::assistant::RealtimeConnection;
use rustudio_core::time::Instant;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as J};

use crate::account::client_snapshot;
use crate::app::Editor;
use crate::mcp::Op;

pub use appearance::AssistantAppearanceConfig;
pub use byok::{AssistantProvider, ByokConfig, ModelOption};
pub use compaction::{CompactMarker, CompactionConfig, ContextPolicy, ModelCalibration};
pub use hub_ui::{HubTab, HubUiDraft};
pub use providers::{ApiProtocol, AuthMethod, CustomProviderConfig, ModelConfig};
pub use responses::{ReasoningEcho, ResponsesInputMessage, ResponsesOutputEvent};
pub use thinking::ThinkingLevel;

const MAX_SAVED_THREADS: usize = 40;
const MAX_TRANSIENT_RETRIES: u8 = 2;
const MAX_TOOL_RESULT_CHARS: usize = 64_000;
const AUTO_RETRY_MAX_PARTIAL_TEXT: usize = 800;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnState {
    SignedOut,
    Disconnected,
    Connecting,
    Connected,
    Error(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlanItem {
    pub text: String,
    pub done: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlanState {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub items: Vec<PlanItem>,
    pub finalized: bool,
}

#[derive(Clone, Debug)]
pub struct AskQuestionOption {
    pub label: String,
}

#[derive(Clone, Debug)]
pub struct AskQuestion {
    pub question: String,
    pub options: Vec<AskQuestionOption>,
    pub answer: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolCallStatus {
    AwaitingApproval,
    Running,
    Done,
    Error,
    Denied,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCallRecord {
    pub id: String,
    pub name: String,
    pub input: J,
    #[serde(default)]
    pub thought_signature: Option<String>,
    pub status: ToolCallStatus,
    #[serde(default)]
    pub output_preview: String,
    #[serde(default)]
    pub result_content: Vec<J>,
    #[serde(default)]
    pub is_error: bool,
    #[serde(skip)]
    pub expanded: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ThinkingBlock {
    pub thinking: String,
    #[serde(default)]
    pub signature: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: String,
    pub role: String, // "user" | "assistant"
    pub text: String,
    #[serde(default)]
    pub thinking: String,
    #[serde(default)]
    pub thinking_signature: Option<String>,
    #[serde(default)]
    pub thinking_blocks: Vec<ThinkingBlock>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCallRecord>,
    #[serde(default)]
    pub model_name: Option<String>,
    #[serde(default)]
    pub context_note: Option<String>,
    #[serde(default)]
    pub reasoning_echo: Option<ReasoningEcho>,
    #[serde(skip)]
    pub thinking_expanded: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ThreadUsage {
    pub last_input_tokens: Option<u64>,
    pub last_output_tokens: Option<u64>,
    pub last_cache_read_tokens: Option<u64>,
    pub total_tokens: u64,
    pub last_usage_msg_count: usize,
}

#[derive(Clone, Debug)]
pub struct ContextSnapshot {
    pub used_tokens: u64,
    pub max_tokens: u64,
    pub fraction: f32,
    pub exact: bool,
    pub last_input: Option<u64>,
    pub last_output: Option<u64>,
    pub cache_read: Option<u64>,
    pub session_total: u64,
    pub system_and_tools_est: u64,
    pub conversation_est: u64,
    pub model_label: String,
    pub effective_cap_override: bool,
    pub compact_threshold_tokens: u64,
    pub auto_compact_enabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Thread {
    pub id: String,
    pub title: String,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub mode: AssistantMode,
    #[serde(default)]
    pub agentic_mode: bool,
    #[serde(default)]
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub plan: Option<PlanState>,
    #[serde(default)]
    pub usage: ThreadUsage,
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub thinking_override: Option<ThinkingLevel>,
    #[serde(default)]
    pub compact_markers: Vec<CompactMarker>,
    #[serde(default)]
    pub calibration: ModelCalibration,
    #[serde(default)]
    pub uncalibrated_send_used: bool,
}

impl Thread {
    pub fn new(mode: AssistantMode) -> Self {
        let now = now_ms();
        Self {
            id: format!("rs-thread-{now}"),
            title: "New chat".into(),
            created_ms: now,
            updated_ms: now,
            mode,
            agentic_mode: false,
            messages: Vec::new(),
            plan: None,
            usage: ThreadUsage::default(),
            provider_id: None,
            model_id: None,
            thinking_override: None,
            compact_markers: Vec::new(),
            calibration: ModelCalibration::default(),
            uncalibrated_send_used: false,
        }
    }

    pub fn effective_thinking_level(&self, default_level: ThinkingLevel) -> ThinkingLevel {
        self.thinking_override.unwrap_or(default_level)
    }

    pub fn active_compact_marker(&self) -> Option<&CompactMarker> {
        self.compact_markers
            .iter()
            .rev()
            .find(|cm| self.messages.iter().any(|m| m.id == cm.last_compacted_msg_id))
    }

    pub fn active_compact_boundary_idx(&self) -> Option<usize> {
        let cm = self.active_compact_marker()?;
        self.messages
            .iter()
            .position(|m| m.id == cm.last_compacted_msg_id)
    }

    pub fn post_compact_messages(&self) -> &[ChatMessage] {
        if let Some(idx) = self.active_compact_boundary_idx() {
            let next = (idx + 1).min(self.messages.len());
            &self.messages[next..]
        } else {
            &self.messages[..]
        }
    }

    /// Rough character-based token estimate (`chars / 4`) for messages in this thread.
    pub fn estimate_conversation_tokens(&self, from_msg_index: usize) -> u64 {
        let mut chars: usize = 0;
        for msg in self.messages.iter().skip(from_msg_index) {
            chars += msg.text.len() + msg.thinking.len() + 16;
            if let Some(ctx) = &msg.context_note {
                chars += ctx.len();
            }
            for tc in &msg.tool_calls {
                chars += tc.name.len() + tc.output_preview.len() + 32;
                chars += tc.input.to_string().len();
                for item in &tc.result_content {
                    if item.get("type").and_then(|v| v.as_str()) == Some("text") {
                        chars += item
                            .get("text")
                            .and_then(|v| v.as_str())
                            .map_or(0, str::len);
                    } else if item.get("type").and_then(|v| v.as_str()) == Some("image") {
                        chars += 4_000;
                    }
                }
            }
        }
        (chars as u64 + 3) / 4
    }

    pub fn to_api_messages(&self, include_latest_image: bool) -> Vec<ApiMessage> {
        convert_chat_slice_to_api(&self.messages, include_latest_image)
    }

    pub fn effective_api_messages(&self, include_latest_image: bool) -> Vec<ApiMessage> {
        self.effective_responses_messages(include_latest_image)
            .into_iter()
            .map(|rm| ApiMessage {
                role: rm.role,
                content: rm.content,
            })
            .collect()
    }

    pub fn effective_responses_messages(
        &self,
        include_latest_image: bool,
    ) -> Vec<ResponsesInputMessage> {
        let mut out: Vec<ResponsesInputMessage> = Vec::new();
        if let Some(cm) = self.active_compact_marker() {
            out.push(ResponsesInputMessage {
                role: "user".into(),
                content: vec![ContentBlock::Text {
                    text: compaction::compact_summary_wrapped_text(&cm.summary),
                }],
                reasoning_echo: None,
            });
        }
        let post = convert_chat_slice_to_responses(self.post_compact_messages(), include_latest_image);
        for rm in post {
            if rm.role == "user"
                && out.last().is_some_and(|prev| prev.role == "user")
                && !rm.content.is_empty()
            {
                out.last_mut().unwrap().content.extend(rm.content);
            } else {
                out.push(rm);
            }
        }
        out
    }
}

pub fn convert_chat_slice_to_api(
    messages: &[ChatMessage],
    include_latest_image: bool,
) -> Vec<ApiMessage> {
    convert_chat_slice_to_responses(messages, include_latest_image)
        .into_iter()
        .map(|rm| ApiMessage {
            role: rm.role,
            content: rm.content,
        })
        .collect()
}

pub fn convert_chat_slice_to_responses(
    messages: &[ChatMessage],
    include_latest_image: bool,
) -> Vec<ResponsesInputMessage> {
    let latest_img_loc = if include_latest_image {
        let mut found = None;
        for (mi, msg) in messages.iter().enumerate() {
            for (ti, tc) in msg.tool_calls.iter().enumerate() {
                if tc
                    .result_content
                    .iter()
                    .any(|b| b.get("type").and_then(|v| v.as_str()) == Some("image"))
                {
                    found = Some((mi, ti));
                }
            }
        }
        found
    } else {
        None
    };

    let mut out: Vec<ResponsesInputMessage> = Vec::new();
    for (mi, msg) in messages.iter().enumerate() {
        if msg.role == "user" {
            let mut text = msg.text.clone();
            if let Some(ctx) = &msg.context_note {
                if !ctx.is_empty() {
                    text = format!("{ctx}\n\n{text}");
                }
            }
            if !text.trim().is_empty() {
                let block = ContentBlock::Text { text };
                if out.last().is_some_and(|prev| prev.role == "user") {
                    out.last_mut().unwrap().content.push(block);
                } else {
                    out.push(ResponsesInputMessage {
                        role: "user".into(),
                        content: vec![block],
                        reasoning_echo: None,
                    });
                }
            }
        } else if msg.role == "assistant" {
            let mut blocks = Vec::new();
            if !msg.thinking_blocks.is_empty() {
                for tb in &msg.thinking_blocks {
                    if !tb.thinking.is_empty() {
                        if let Some(sig) = tb.signature.as_deref().filter(|s| !s.is_empty()) {
                            blocks.push(ContentBlock::Thinking {
                                thinking: tb.thinking.clone(),
                                signature: sig.to_string(),
                            });
                        }
                    }
                }
            } else if !msg.thinking.is_empty() {
                if let Some(sig) = msg.thinking_signature.as_deref().filter(|s| !s.is_empty()) {
                    blocks.push(ContentBlock::Thinking {
                        thinking: msg.thinking.clone(),
                        signature: sig.to_string(),
                    });
                }
            }
            if !msg.text.trim().is_empty() {
                blocks.push(ContentBlock::Text {
                    text: msg.text.clone(),
                });
            }
            let mut completed_tools = Vec::new();
            for (ti, tc) in msg.tool_calls.iter().enumerate() {
                if !matches!(
                    tc.status,
                    ToolCallStatus::Done | ToolCallStatus::Error | ToolCallStatus::Denied
                ) {
                    continue;
                }
                let tool_input = if tc.input.is_object() {
                    tc.input.clone()
                } else {
                    json!({})
                };
                blocks.push(ContentBlock::ToolUse {
                    id: tc.id.clone(),
                    name: tc.name.clone(),
                    input: tool_input,
                    thought_signature: tc.thought_signature.clone(),
                });
                let keep_img = latest_img_loc == Some((mi, ti));
                let mut content: Vec<J> = tc
                    .result_content
                    .iter()
                    .filter_map(|b| sanitize_tool_result_block(b, keep_img))
                    .collect();
                if content.is_empty() {
                    let fallback = if tc.output_preview.trim().is_empty() {
                        "[Tool completed]".to_string()
                    } else {
                        tc.output_preview.clone()
                    };
                    content.push(json!({ "type": "text", "text": fallback }));
                }
                completed_tools.push(ContentBlock::ToolResult {
                    id: tc.id.clone(),
                    name: tc.name.clone(),
                    content,
                    is_error: Some(tc.is_error || tc.status == ToolCallStatus::Denied),
                });
            }
            if !blocks.is_empty() {
                if out.last().is_some_and(|prev| prev.role == "assistant") {
                    let prev = out.last_mut().unwrap();
                    prev.content.extend(blocks);
                    if prev.reasoning_echo.is_none() {
                        prev.reasoning_echo = msg.reasoning_echo.clone();
                    }
                } else {
                    out.push(ResponsesInputMessage {
                        role: "assistant".into(),
                        content: blocks,
                        reasoning_echo: msg.reasoning_echo.clone(),
                    });
                }
            }
            if !completed_tools.is_empty() {
                if out.last().is_some_and(|prev| prev.role == "user") {
                    out.last_mut().unwrap().content.extend(completed_tools);
                } else {
                    out.push(ResponsesInputMessage {
                        role: "user".into(),
                        content: completed_tools,
                        reasoning_echo: None,
                    });
                }
            }
        }
    }
    out
}

#[derive(Serialize, Deserialize)]
struct SavedStore {
    version: u32,
    auto_approve: bool,
    active_thread: Option<String>,
    threads: Vec<Thread>,
}

enum WorkerCmd {
    FetchQuota,
    SendTurn {
        request_id: String,
        thread_id: String,
        message_id: String,
        mode: AssistantMode,
        first_message: bool,
        use_agentic_mode: bool,
        place_id: Option<u64>,
        universe_id: Option<u64>,
        messages: Vec<ApiMessage>,
        tools: Vec<api::ToolDefinition>,
    },
    CancelTurn {
        request_id: String,
    },
    SearchAsset {
        tool_call_id: String,
        query: String,
        asset_type: String,
        limit: u32,
    },
    DownloadAsset {
        tool_call_id: String,
        asset_id: u64,
        asset_name: Option<String>,
        asset_type: Option<String>,
        parent_path: Option<String>,
    },
    AnalyzeScreenshot {
        tool_call_id: String,
        mime_type: String,
        data_b64: String,
        dimensions: String,
        user_question: String,
    },
    Shutdown,
}

enum WorkerEvt {
    ConnState(ConnState),
    Quota(QuotaSummary),
    Stream {
        request_id: String,
        event: StreamEvent,
    },
    CustomTurn {
        request_id: String,
        event: TurnEvent,
    },
    TurnSendError {
        request_id: String,
        message: String,
    },
    AssetSearchDone {
        tool_call_id: String,
        result: Result<String, String>,
    },
    AssetDownloadDone {
        tool_call_id: String,
        asset_id: u64,
        asset_name: Option<String>,
        asset_type: Option<String>,
        parent_path: Option<String>,
        result: Result<Vec<u8>, String>,
    },
    VisionAnalysisDone {
        tool_call_id: String,
        dimensions: String,
        result: Result<String, String>,
    },
}

use byok::TurnEvent;

#[derive(Clone, Debug)]
pub enum CompactionEvt {
    Progress(String),
    Completed(CompactMarker),
    Failed(String),
    Canceled,
}

pub struct ActiveCompaction {
    pub request_id: String,
    pub thread_id: String,
    pub progress_label: String,
    pub started: Instant,
    pub last_progress: Instant,
    pub is_auto: bool,
    pub dispatch_after: Option<(bool, u8)>,
    pub cancel: Arc<AtomicBool>,
    pub rx: Receiver<CompactionEvt>,
}

struct WorkerHandle {
    account_id: u64,
    tx: Sender<WorkerCmd>,
    rx: Receiver<WorkerEvt>,
}

/// Active streaming state for one in-flight assistant turn.
struct ActiveStream {
    request_id: String,
    thread_id: String,
    msg_index: usize,
    first_message: bool,
    retry_attempt: u8,
    cur_block_kind: HashMap<usize, String>,
    cur_thinking_idx: HashMap<usize, usize>,
    cur_tool_idx: HashMap<usize, usize>,
    cur_tool_json: HashMap<usize, String>,
    stop_reason: Option<String>,
    incomplete_reason: Option<String>,
    turn_input_tokens: Option<u64>,
    turn_output_tokens: Option<u64>,
    turn_cache_read_tokens: Option<u64>,
    last_event: Instant,
}

/// Scheduled automatic retry after a transient upstream error (e.g. `api_status_error`).
pub(crate) struct PendingRetry {
    pub thread_id: String,
    pub first_message: bool,
    pub attempt: u8,
    pub fire_at: Instant,
    pub reason: String,
}

/// In-flight async editor operation triggered by a tool call.
struct ActiveToolOp {
    thread_id: String,
    msg_index: usize,
    tool_index: usize,
    tool_call_id: String,
    kind: ActiveToolKind,
}

enum ActiveToolKind {
    Mcp {
        op: Op,
        deadline: Instant,
        is_screenshot: bool,
    },
    BgWait {
        deadline: Instant,
    },
    Questions {
        questions: Vec<AskQuestion>,
    },
}

type ModelsFetchMsg = (AssistantProvider, String, Result<Vec<ModelOption>, String>);
type ProviderModelsFetchMsg = (String, String, Result<Vec<ModelConfig>, String>);

/// Editor-owned state for the native Roblox + BYOK + Custom AI Assistant panel.
pub struct Assistant {
    loaded: bool,
    pub threads: Vec<Thread>,
    pub active_thread_id: String,
    pub mode: AssistantMode,
    pub auto_approve: bool,
    pub byok: ByokConfig,
    pub appearance: AssistantAppearanceConfig,
    pub settings_open: bool,
    pub hub_tab: HubTab,
    pub hub_draft: HubUiDraft,
    pub oauth: oauth::OAuthUiState,
    /// Thread-safe ingress for finalized GPT-Live transcripts.
    pub voice_commands: voice::InboundCommandQueue,
    /// Results returned to the active GPT-Live delegation session.
    pub voice_replies: voice::OutboundReplyQueue,
    /// Delegation currently being serviced by the existing editor agent loop.
    pub active_voice_delegation_id: Option<String>,
    pub active_voice_thread_id: Option<String>,
    pub voice_completion_pending: bool,
    /// Whether the dedicated Voice Mode window is visible.
    pub voice_mode_open: bool,
    /// Trusted server URL; the gateway, not this iOS app, holds the OpenAI key.
    pub voice_gateway_url: String,
    /// Transient form field. The saved gateway token lives in Keychain.
    pub voice_gateway_token_input: String,
    #[cfg(target_os = "ios")]
    pub voice_session: Option<voice::VoiceSessionHandle>,
    pub summary_modal: Option<CompactMarker>,
    pub compaction: Option<ActiveCompaction>,
    pub compaction_notice: Option<(String, bool)>,
    pub incomplete_notice: Option<String>,
    pub models: HashMap<AssistantProvider, Vec<ModelOption>>,
    pub models_loading: HashSet<AssistantProvider>,
    pub models_error: HashMap<AssistantProvider, String>,
    pub provider_models_loading: HashSet<String>,
    pub provider_models_error: HashMap<String, String>,
    pub model_filter: String,
    models_fingerprint: HashMap<AssistantProvider, String>,
    provider_models_fp: HashMap<String, String>,
    models_dirty_since: Option<Instant>,
    models_tx: Option<Sender<ModelsFetchMsg>>,
    models_rx: Option<Receiver<ModelsFetchMsg>>,
    provider_models_tx: Option<Sender<ProviderModelsFetchMsg>>,
    provider_models_rx: Option<Receiver<ProviderModelsFetchMsg>>,
    pub input: String,
    pub conn_state: ConnState,
    pub quota: Option<QuotaSummary>,
    pub last_error: Option<String>,
    pub scroll_to_bottom: bool,
    pub plan_expanded: bool,
    pub expanded_activity_groups: HashSet<String>,
    egui_ctx: Option<egui::Context>,
    worker: Option<WorkerHandle>,
    byok_rx: Option<Receiver<WorkerEvt>>,
    byok_cancel: Option<Arc<AtomicBool>>,
    stream: Option<ActiveStream>,
    active_tool: Option<ActiveToolOp>,
    pending_turn_after_tools: Option<(String, usize)>,
    pub(crate) pending_retry: Option<PendingRetry>,
    pending_overflow_retry: bool,
    compacted_in_current_loop: bool,
    last_quota_fetch: Option<Instant>,
}

impl Default for Assistant {
    fn default() -> Self {
        let initial = Thread::new(AssistantMode::Agent);
        let id = initial.id.clone();
        Self {
            loaded: false,
            threads: vec![initial],
            active_thread_id: id,
            mode: AssistantMode::Agent,
            auto_approve: false,
            byok: ByokConfig::default(),
            appearance: AssistantAppearanceConfig::default(),
            settings_open: false,
            hub_tab: HubTab::Model,
            hub_draft: HubUiDraft::default(),
            oauth: oauth::OAuthUiState::default(),
            voice_commands: voice::InboundCommandQueue::default(),
            voice_replies: voice::OutboundReplyQueue::default(),
            active_voice_delegation_id: None,
            active_voice_thread_id: None,
            voice_completion_pending: false,
            voice_mode_open: false,
            voice_gateway_url: secrets::load_secret(secrets::GPT_LIVE_GATEWAY_URL_SLOT).unwrap_or_default(),
            voice_gateway_token_input: String::new(),
            #[cfg(target_os = "ios")]
            voice_session: None,
            summary_modal: None,
            compaction: None,
            compaction_notice: None,
            incomplete_notice: None,
            models: HashMap::new(),
            models_loading: HashSet::new(),
            models_error: HashMap::new(),
            provider_models_loading: HashSet::new(),
            provider_models_error: HashMap::new(),
            model_filter: String::new(),
            models_fingerprint: HashMap::new(),
            provider_models_fp: HashMap::new(),
            models_dirty_since: None,
            models_tx: None,
            models_rx: None,
            provider_models_tx: None,
            provider_models_rx: None,
            input: String::new(),
            conn_state: ConnState::SignedOut,
            quota: None,
            last_error: None,
            scroll_to_bottom: false,
            plan_expanded: true,
            expanded_activity_groups: HashSet::new(),
            egui_ctx: None,
            worker: None,
            byok_rx: None,
            byok_cancel: None,
            stream: None,
            active_tool: None,
            pending_turn_after_tools: None,
            pending_retry: None,
            pending_overflow_retry: false,
            compacted_in_current_loop: false,
            last_quota_fetch: None,
        }
    }
}

impl Assistant {
    pub fn is_busy(&self) -> bool {
        self.stream.is_some()
            || self.compaction.is_some()
            || self.active_tool.is_some()
            || self.pending_retry.is_some()
            || self.pending_turn_after_tools.is_some()
    }

    pub fn active_thread(&self) -> Option<&Thread> {
        self.threads.iter().find(|t| t.id == self.active_thread_id)
    }

    pub fn active_thread_mut(&mut self) -> Option<&mut Thread> {
        let id = self.active_thread_id.clone();
        self.threads.iter_mut().find(|t| t.id == id)
    }

    pub fn new_thread(&mut self) {
        self.cancel_active();
        let mut t = Thread::new(self.mode);
        t.thinking_override = Some(self.byok.default_thinking);
        self.active_thread_id = t.id.clone();
        self.threads.insert(0, t);
        if self.threads.len() > MAX_SAVED_THREADS {
            self.threads.truncate(MAX_SAVED_THREADS);
        }
        self.last_error = None;
        self.incomplete_notice = None;
        self.compaction_notice = None;
        self.save_store();
    }

    pub fn select_thread(&mut self, id: &str) {
        if self.active_thread_id == id {
            return;
        }
        self.cancel_active();
        if let Some(t) = self.threads.iter().find(|t| t.id == id) {
            self.active_thread_id = t.id.clone();
            self.mode = t.mode;
            self.last_error = None;
            self.incomplete_notice = None;
            self.scroll_to_bottom = true;
        }
    }

    pub fn delete_active_thread(&mut self) {
        let id = self.active_thread_id.clone();
        self.delete_thread(&id);
    }

    pub fn refresh_quota(&mut self) {
        if self
            .last_quota_fetch
            .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
        {
            return;
        }
        if let Some(w) = &self.worker {
            self.last_quota_fetch = Some(Instant::now());
            let _ = w.tx.send(WorkerCmd::FetchQuota);
        }
    }

    pub fn mark_byok_keys_changed(&mut self) {
        self.byok.save();
        self.models_dirty_since = Some(Instant::now());
    }

    pub fn refresh_all_configured_models(&mut self, force: bool) {
        let ids: Vec<String> = self
            .byok
            .providers
            .iter()
            .filter(|p| p.enabled)
            .map(|p| p.id.clone())
            .collect();
        for pid in ids {
            self.refresh_custom_provider_models(&pid, force);
        }
    }

    pub fn refresh_provider_models(&mut self, provider: AssistantProvider, force: bool) {
        if !provider.is_byok() {
            return;
        }
        self.refresh_custom_provider_models(provider.builtin_id(), force);
    }

    pub fn refresh_custom_provider_models(&mut self, provider_id: &str, force: bool) {
        let Some(provider_cfg) = self.byok.find_provider(provider_id).cloned() else {
            return;
        };
        let oauth_signed_in = oauth::load_openai_session().is_some();
        if !provider_cfg.has_credentials(oauth_signed_in) {
            self.provider_models_error.remove(provider_id);
            self.provider_models_loading.remove(provider_id);
            self.provider_models_fp.remove(provider_id);
            if let Some(leg) = legacy_provider_for_id(provider_id) {
                self.models.remove(&leg);
                self.models_error.remove(&leg);
                self.models_loading.remove(&leg);
                self.models_fingerprint.remove(&leg);
            }
            return;
        }
        let fp = self.byok.credential_fingerprint_for(provider_id);
        if !force
            && self.provider_models_fp.get(provider_id).map(String::as_str) == Some(fp.as_str())
        {
            return;
        }
        if self.provider_models_tx.is_none() {
            let (tx, rx) = mpsc::channel::<ProviderModelsFetchMsg>();
            self.provider_models_tx = Some(tx);
            self.provider_models_rx = Some(rx);
        }
        let Some(tx) = self.provider_models_tx.clone() else {
            return;
        };
        let pid = provider_id.to_string();
        self.provider_models_fp.insert(pid.clone(), fp.clone());
        self.provider_models_loading.insert(pid.clone());
        self.provider_models_error.remove(&pid);
        if let Some(leg) = legacy_provider_for_id(&pid) {
            self.models_loading.insert(leg);
            self.models_error.remove(&leg);
            self.models_fingerprint.insert(leg, fp.clone());
        }

        let ctx_opt = self.egui_ctx.clone();
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = std::thread::Builder::new()
                .name(format!("rustudio-models-{pid}"))
                .spawn(move || {
                    let res = byok::fetch_provider_models_native(&provider_cfg, None);
                    let _ = tx.send((pid, fp, res));
                    if let Some(c) = &ctx_opt {
                        c.request_repaint();
                    }
                });
        }
        #[cfg(target_arch = "wasm32")]
        {
            wasm_bindgen_futures::spawn_local(async move {
                let res = byok::fetch_provider_models_web(&provider_cfg, None).await;
                let _ = tx.send((pid, fp, res));
                if let Some(c) = &ctx_opt {
                    c.request_repaint();
                }
            });
        }
    }

    fn poll_model_fetches(&mut self, panel_open: bool) {
        if let Some(rx) = &self.provider_models_rx {
            let msgs: Vec<ProviderModelsFetchMsg> = rx.try_iter().collect();
            for (pid, fp, res) in msgs {
                if self.provider_models_fp.get(&pid).map(String::as_str) != Some(fp.as_str()) {
                    continue;
                }
                self.provider_models_loading.remove(&pid);
                if let Some(leg) = legacy_provider_for_id(&pid) {
                    self.models_loading.remove(&leg);
                }
                match res {
                    Ok(list) => {
                        self.provider_models_error.remove(&pid);
                        self.byok.merge_discovered_models(&pid, list.clone());
                        let mut changed = false;
                        if let Some(p) = self.byok.find_provider(&pid) {
                            if !p.default_model_id.is_empty()
                                && self.byok.effective_active_provider_id() == Some(pid.as_str())
                                && self
                                    .byok
                                    .active_model_id
                                    .as_deref()
                                    .map(str::trim)
                                    .unwrap_or("")
                                    .is_empty()
                            {
                                let dm = p.default_model_id.clone();
                                self.byok.select_active(Some(&pid), Some(&dm));
                                changed = true;
                            }
                        }
                        if changed {
                            self.byok.save();
                        }
                        if let Some(leg) = legacy_provider_for_id(&pid) {
                            let opts: Vec<ModelOption> = list
                                .iter()
                                .map(|m| ModelOption {
                                    id: m.id.clone(),
                                    display_name: m.display_name.clone(),
                                    context_window: Some(u64::from(m.context_window)),
                                })
                                .collect();
                            self.models_error.remove(&leg);
                            self.models.insert(leg, opts);
                        }
                    }
                    Err(e) => {
                        self.provider_models_error.insert(pid.clone(), e.clone());
                        if let Some(leg) = legacy_provider_for_id(&pid) {
                            self.models_error.insert(leg, e);
                        }
                    }
                }
            }
        }

        if let Some(rx) = &self.models_rx {
            let msgs: Vec<ModelsFetchMsg> = rx.try_iter().collect();
            for (prov, fp, res) in msgs {
                if self.byok.credential_fingerprint(prov) != fp {
                    continue;
                }
                self.models_loading.remove(&prov);
                match res {
                    Ok(list) => {
                        self.models_error.remove(&prov);
                        if self.byok.model_for(prov).is_empty() {
                            if let Some(first) = list.first() {
                                self.byok.set_model_for(prov, first.id.clone());
                                self.byok.save();
                            }
                        }
                        self.models.insert(prov, list);
                    }
                    Err(e) => {
                        self.models.remove(&prov);
                        self.models_error.insert(prov, e);
                    }
                }
            }
        }

        if let Some(since) = self.models_dirty_since {
            if since.elapsed() >= Duration::from_millis(550) {
                self.models_dirty_since = None;
                self.refresh_all_configured_models(false);
            }
        } else if panel_open {
            self.refresh_all_configured_models(false);
        }
    }

    pub fn delete_thread(&mut self, id: &str) {
        if self.active_thread_id == id {
            self.cancel_active();
        }
        self.threads.retain(|t| t.id != id);
        if self.threads.is_empty() {
            let t = Thread::new(self.mode);
            self.active_thread_id = t.id.clone();
            self.threads.push(t);
        } else if self.active_thread_id == id {
            self.active_thread_id = self.threads[0].id.clone();
            self.mode = self.threads[0].mode;
        }
        self.last_error = None;
        self.incomplete_notice = None;
        self.save_store();
    }

    pub fn cancel_active(&mut self) {
        if let Some(delegation_id) = self.active_voice_delegation_id.take() {
            let _ = self.voice_replies.push(voice::VoiceReply {
                delegation_id,
                status: voice::VoiceReplyStatus::Cancelled,
                text: "The backend task was cancelled before completion.".into(),
            });
        }
        self.active_voice_thread_id = None;
        self.voice_completion_pending = false;
        if let Some(flag) = self.byok_cancel.take() {
            flag.store(true, Ordering::Relaxed);
        }
        self.byok_rx = None;
        self.pending_retry = None;
        self.pending_overflow_retry = false;
        self.compacted_in_current_loop = false;
        if let Some(c) = self.compaction.take() {
            c.cancel.store(true, Ordering::Relaxed);
        }
        let cancelled_stream = self.stream.take();
        if let Some(st) = &cancelled_stream {
            if let Some(w) = &self.worker {
                let _ = w.tx.send(WorkerCmd::CancelTurn {
                    request_id: st.request_id.clone(),
                });
            }
        }
        self.active_tool = None;
        self.pending_turn_after_tools = None;
        if let Some(st) = cancelled_stream {
            if let Some(t) = self.threads.iter_mut().find(|t| t.id == st.thread_id) {
                cleanup_failed_assistant_turn(t, st.msg_index);
            }
        }
        if let Some(thread) = self.active_thread_mut() {
            for msg in &mut thread.messages {
                for tc in &mut msg.tool_calls {
                    if matches!(tc.status, ToolCallStatus::AwaitingApproval | ToolCallStatus::Running) {
                        tc.status = ToolCallStatus::Denied;
                        tc.output_preview = "Cancelled by user.".into();
                        tc.is_error = true;
                    }
                }
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn store_path() -> Option<PathBuf> {
        dirs::data_local_dir().map(|d| d.join("rustudio").join("assistant_threads.json"))
    }

    pub fn ensure_loaded(&mut self) {
        self.load_store();
    }

    fn load_store(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        self.byok = ByokConfig::load();
        self.appearance = AssistantAppearanceConfig::load();
        let raw_opt: Option<String> = {
            #[cfg(not(target_arch = "wasm32"))]
            {
                Self::store_path().and_then(|p| std::fs::read_to_string(p).ok())
            }
            #[cfg(target_arch = "wasm32")]
            {
                rustudio_account::store::load_str("rustudio_assistant_threads_v1")
            }
        };
        let Some(raw) = raw_opt else { return };
        let Ok(mut store) = serde_json::from_str::<SavedStore>(&raw) else { return };
        if store.threads.is_empty() {
            return;
        }
        for t in &mut store.threads {
            for m in &mut t.messages {
                for tc in &mut m.tool_calls {
                    if matches!(tc.status, ToolCallStatus::AwaitingApproval | ToolCallStatus::Running) {
                        tc.status = ToolCallStatus::Denied;
                        if tc.output_preview.is_empty() {
                            tc.output_preview = "Interrupted before completion.".into();
                        }
                    }
                }
            }
        }
        self.auto_approve = store.auto_approve;
        self.threads = store.threads;
        if let Some(active) = store.active_thread {
            if self.threads.iter().any(|t| t.id == active) {
                self.active_thread_id = active;
            } else {
                self.active_thread_id = self.threads[0].id.clone();
            }
        } else {
            self.active_thread_id = self.threads[0].id.clone();
        }
        if let Some(t) = self.active_thread() {
            self.mode = t.mode;
        }
    }

    fn save_store(&self) {
        let mut threads: Vec<Thread> = self
            .threads
            .iter()
            .take(MAX_SAVED_THREADS)
            .cloned()
            .collect();
        for t in &mut threads {
            for m in &mut t.messages {
                for tc in &mut m.tool_calls {
                    tc.result_content
                        .retain(|b| b.get("type").and_then(|v| v.as_str()) != Some("image"));
                }
            }
        }
        let store = SavedStore {
            version: 2,
            auto_approve: self.auto_approve,
            active_thread: Some(self.active_thread_id.clone()),
            threads,
        };
        let Ok(text) = serde_json::to_string_pretty(&store) else {
            return;
        };
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(path) = Self::store_path() {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(path, text);
        }
        #[cfg(target_arch = "wasm32")]
        {
            rustudio_account::store::save_str("rustudio_assistant_threads_v1", &text);
        }
    }
}

fn legacy_provider_for_id(id: &str) -> Option<AssistantProvider> {
    match id {
        "anthropic" => Some(AssistantProvider::Anthropic),
        "openai" => Some(AssistantProvider::OpenAI),
        "gemini" => Some(AssistantProvider::Gemini),
        _ => None,
    }
}

impl Editor {
    /// Opens the AI Assistant panel and optionally pre-fills & sends a prompt.
    pub fn open_assistant_with_prompt(&mut self, prompt: Option<String>) {
        self.ui.panel_requests.push((crate::app::Tab::Assistant, Some(true)));
        if let Some(p) = prompt {
            if !p.trim().is_empty() {
                self.assistant_send_user_message(p);
            }
        }
    }

    /// Computes live context window occupancy for the active thread and model.
    pub fn assistant_context_snapshot(&self) -> ContextSnapshot {
        let thread_opt = self.assistant.active_thread();
        let resolved = self.assistant.byok.resolve_provider_and_model(
            thread_opt.and_then(|t| t.provider_id.as_deref()),
            thread_opt.and_then(|t| t.model_id.as_deref()),
        );
        let (model_label, model_id_for_cal, raw_window, is_custom_or_byok, include_reasoning) =
            if let Some((ref p, ref mid)) = resolved {
                let lbl = if mid.trim().is_empty() {
                    p.effective_display_name().to_string()
                } else {
                    mid.clone()
                };
                let mc = p.effective_model_config(mid);
                let caps = p.thinking_capabilities(mid);
                let req_thinking = thread_opt
                    .map(|t| t.effective_thinking_level(self.assistant.byok.default_thinking))
                    .unwrap_or(self.assistant.byok.default_thinking);
                let inc_reason = thinking::resolve_thinking_level(req_thinking, &caps)
                    .is_some_and(ThinkingLevel::is_active);
                (lbl, mid.clone(), mc.context_window, true, inc_reason)
            } else {
                ("Roblox Assistant".to_string(), "auto".to_string(), 128_000, false, false)
            };

        let (eff_window, effective_cap_override) = self
            .assistant
            .byok
            .compaction
            .effective_window(raw_window);
        let max_tokens = u64::from(eff_window.max(1));
        let policy = ContextPolicy::for_window(
            eff_window,
            &self.assistant.byok.compaction,
            effective_cap_override,
        );
        let compact_threshold_tokens = u64::from(policy.compact_threshold);
        let auto_compact_enabled = self.assistant.byok.compaction.auto_compact_enabled;

        let base_overhead: u32 = if is_custom_or_byok {
            if self.assistant.mode == AssistantMode::Plan {
                2_400
            } else {
                5_400
            }
        } else {
            3_000
        };
        let draft_est = compaction::estimate_wire_tokens(&self.assistant.input);

        let Some(thread) = thread_opt else {
            let d64 = u64::from(draft_est);
            return ContextSnapshot {
                used_tokens: d64,
                max_tokens,
                fraction: (d64 as f32 / max_tokens as f32).clamp(0.0, 1.0),
                exact: false,
                last_input: None,
                last_output: None,
                cache_read: None,
                session_total: 0,
                system_and_tools_est: 0,
                conversation_est: d64,
                model_label,
                effective_cap_override,
                compact_threshold_tokens,
                auto_compact_enabled,
            };
        };

        let (used_tokens, exact, system_and_tools_est, conversation_est) =
            if let Some(last_in) = thread.usage.last_input_tokens {
                let last_out = thread.usage.last_output_tokens.unwrap_or(0);
                let delta_msgs = if thread.messages.len() > thread.usage.last_usage_msg_count {
                    let delta_slice = &thread.messages[thread.usage.last_usage_msg_count..];
                    let api_delta = convert_chat_slice_to_api(delta_slice, true);
                    let raw_delta = compaction::estimate_api_messages_tokens(&api_delta, include_reasoning);
                    u64::from(thread.calibration.calibrated(raw_delta, &model_id_for_cal))
                } else {
                    0
                };
                let used = last_in
                    .saturating_add(last_out)
                    .saturating_add(delta_msgs)
                    .saturating_add(u64::from(draft_est));
                let sys = u64::from(base_overhead).min(used);
                (used, true, sys, used.saturating_sub(sys))
            } else {
                let eff_msgs = thread.effective_api_messages(true);
                let conv_raw = compaction::estimate_api_messages_tokens(&eff_msgs, include_reasoning)
                    .saturating_add(draft_est);
                if eff_msgs.is_empty() && draft_est == 0 {
                    (0, false, 0, 0)
                } else {
                    let cal_total = thread.calibration.calibrated(
                        base_overhead.saturating_add(conv_raw),
                        &model_id_for_cal,
                    );
                    let cal_conv = thread.calibration.calibrated(conv_raw, &model_id_for_cal);
                    let cal_sys = cal_total.saturating_sub(cal_conv);
                    (
                        u64::from(cal_total),
                        false,
                        u64::from(cal_sys),
                        u64::from(cal_conv),
                    )
                }
            };

        ContextSnapshot {
            used_tokens,
            max_tokens,
            fraction: (used_tokens as f32 / max_tokens as f32).clamp(0.0, 1.0),
            exact,
            last_input: thread.usage.last_input_tokens,
            last_output: thread.usage.last_output_tokens,
            cache_read: thread.usage.last_cache_read_tokens,
            session_total: thread.usage.total_tokens,
            system_and_tools_est,
            conversation_est,
            model_label,
            effective_cap_override,
            compact_threshold_tokens,
            auto_compact_enabled,
        }
    }

    /// Frame tick: syncs Roblox account session with the Assistant worker,
    /// drains streamed events (Roblox + BYOK), polls OAuth + compaction, and steps tools.
    pub fn assistant_tick(&mut self, ctx: &egui::Context) {
        self.assistant.load_store();
        self.assistant.egui_ctx = Some(ctx.clone());

        let panel_open = self.ui.panels_open.contains("AI Assistant")
            || self.mobile_ui.open_drawer == Some(crate::mobile_ui::MobileDrawer::Assistant)
            || self.start.visible;
        let signed_in_id = self.game.account.active_id();

        // Sync Roblox worker lifecycle with signed-in account.
        match (signed_in_id, self.assistant.worker.as_ref().map(|w| w.account_id)) {
            (None, Some(_)) => {
                if let Some(w) = self.assistant.worker.take() {
                    let _ = w.tx.send(WorkerCmd::Shutdown);
                }
                if self.assistant.byok.is_roblox_active() {
                    self.assistant.cancel_active();
                }
                self.assistant.conn_state = ConnState::SignedOut;
                self.assistant.quota = None;
            }
            (None, None) => {
                self.assistant.conn_state = ConnState::SignedOut;
            }
            (Some(uid), Some(wid)) if uid != wid => {
                if let Some(w) = self.assistant.worker.take() {
                    let _ = w.tx.send(WorkerCmd::Shutdown);
                }
                if self.assistant.byok.is_roblox_active() {
                    self.assistant.cancel_active();
                }
                self.assistant.quota = None;
                self.assistant_start_worker(uid, ctx.clone());
            }
            (Some(uid), None) if panel_open || self.assistant.is_busy() => {
                self.assistant_start_worker(uid, ctx.clone());
            }
            _ => {}
        }

        // Refresh Roblox quota periodically while the panel is open.
        if panel_open && self.assistant.worker.is_some() {
            let due = self
                .assistant
                .last_quota_fetch
                .map(|t| t.elapsed() >= Duration::from_secs(120))
                .unwrap_or(true);
            if due {
                self.assistant.last_quota_fetch = Some(Instant::now());
                if let Some(w) = &self.assistant.worker {
                    let _ = w.tx.send(WorkerCmd::FetchQuota);
                }
            }
        }

        // Poll dynamic BYOK / custom provider `/models` discovery and OAuth flow.
        self.assistant.poll_model_fetches(panel_open);
        if let Some(evt) = self.assistant.oauth.poll() {
            if matches!(evt, oauth::OAuthUiProgress::Success(_)) {
                self.assistant.refresh_custom_provider_models("openai_chatgpt_oauth", true);
            }
        }

        // Drain Roblox worker events.
        let events: Vec<WorkerEvt> = self
            .assistant
            .worker
            .as_ref()
            .map(|w| w.rx.try_iter().collect())
            .unwrap_or_default();
        for evt in events {
            self.assistant_handle_worker_evt(evt);
        }

        // Drain BYOK / Custom Provider streaming events.
        let byok_events: Vec<WorkerEvt> = self
            .assistant
            .byok_rx
            .as_ref()
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default();
        for evt in byok_events {
            self.assistant_handle_worker_evt(evt);
        }

        // Poll background compaction + enforce 120s stall / 900s overall watchdogs.
        self.assistant_poll_compaction();

        // Detect stalled stream (no frames for 120s).
        if self
            .assistant
            .stream
            .as_ref()
            .is_some_and(|s| s.last_event.elapsed() > Duration::from_secs(120))
        {
            self.assistant.cancel_active();
            self.assistant.last_error =
                Some("Timed out waiting for Assistant response.".into());
        }

        // Fire any scheduled transient-error retry once its backoff elapses.
        if self
            .assistant
            .pending_retry
            .as_ref()
            .is_some_and(|r| Instant::now() >= r.fire_at)
        {
            if let Some(retry) = self.assistant.pending_retry.take() {
                if self.assistant.active_thread_id == retry.thread_id
                    && self.assistant.stream.is_none()
                    && self.assistant.compaction.is_none()
                    && self.assistant.active_tool.is_none()
                {
                    self.assistant_dispatch_turn_with_retry(retry.first_message, retry.attempt);
                }
            }
        }

        // Poll any in-flight MCP / background tool operation.
        self.assistant_poll_active_tool(ctx);

        // Advance queued tool calls or fire follow-up conversation turn.
        self.assistant_advance_tool_queue();

        // Deliver a completed Sol turn to its originating GPT-Live delegation.
        // This happens only after tool execution/approval has fully settled.
        if self.assistant.voice_completion_pending && !self.assistant.is_busy() {
            self.assistant.voice_completion_pending = false;
            if let (Some(delegation_id), Some(thread_id)) = (
                self.assistant.active_voice_delegation_id.take(),
                self.assistant.active_voice_thread_id.take(),
            ) {
                let answer = self.assistant.threads.iter()
                    .find(|thread| thread.id == thread_id)
                    .and_then(|thread| thread.messages.iter().rev()
                        .find(|message| message.role == "assistant"))
                    .map(|message| message.text.trim().to_string())
                    .filter(|text| !text.is_empty());
                if let Some(text) = answer {
                    let _ = self.assistant.voice_replies.push(voice::VoiceReply {
                        delegation_id,
                        status: voice::VoiceReplyStatus::Completed,
                        text,
                    });
                }
            }
        }

        // A voice delegation must always receive a terminal outcome. If the
        // agent could not start, returned an incomplete response, or failed after
        // retries, report that fact instead of leaving the Live delegation open.
        if !self.assistant.is_busy()
            && !self.assistant.voice_completion_pending
            && self.assistant.active_voice_delegation_id.is_some()
        {
            if let Some(delegation_id) = self.assistant.active_voice_delegation_id.take() {
                self.assistant.active_voice_thread_id = None;
                let detail = self.assistant.last_error.clone()
                    .unwrap_or_else(|| "The backend turn ended without a confirmed completion event.".into());
                let _ = self.assistant.voice_replies.push(voice::VoiceReply {
                    delegation_id,
                    status: voice::VoiceReplyStatus::Failed,
                    text: detail,
                });
            }
        }

        // Voice transcripts are serialized onto the editor thread. Never pass a
        // voice interruption into cancel_active(): a Play/test/tool operation
        // keeps running, and the next utterance waits until the agent is idle.
        #[cfg(target_os = "ios")]
        {
            let voice_session_listening = self.assistant.voice_session.as_ref()
                .is_some_and(|session| session.is_listening());
            if !self.assistant.is_busy()
                && self.assistant.active_voice_delegation_id.is_none()
                && voice_session_listening
            {
                if let Some(command) = self.assistant.voice_commands.pop_front() {
                    if command.thread_id == self.assistant.active_thread_id {
                        let delegation_id = command.delegation_id;
                        let thread_id = command.thread_id;
                        self.assistant_send_user_message(command.text);
                        self.assistant.active_voice_delegation_id = delegation_id;
                        self.assistant.active_voice_thread_id = Some(thread_id);
                        self.assistant.voice_completion_pending = false;
                    } else {
                        self.assistant.last_error = Some(
                            "A queued voice request was discarded because its conversation changed."
                                .into(),
                        );
                    }
                }
            }
        }

        // Keep redrawing smoothly while streaming, compacting, authenticating, or discovering models.
        if self.assistant.is_busy()
            || self.assistant.oauth.in_progress
            || !self.assistant.models_loading.is_empty()
            || !self.assistant.provider_models_loading.is_empty()
            || self.assistant.models_dirty_since.is_some()
        {
            ctx.request_repaint_after(Duration::from_millis(32));
        }
    }

    pub(crate) fn assistant_start_worker(&mut self, account_id: u64, ctx: egui::Context) {
        let Some(shared) = self.game.account.shared_client() else {
            self.assistant.conn_state = if self.game.account.checking() {
                ConnState::Connecting
            } else {
                ConnState::SignedOut
            };
            return;
        };
        let Ok(client) = client_snapshot(&shared) else {
            self.assistant.conn_state = ConnState::SignedOut;
            return;
        };
        let session = client.session;
        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCmd>();
        let (evt_tx, evt_rx) = mpsc::channel::<WorkerEvt>();
        self.assistant.conn_state = ConnState::Connecting;
        self.assistant.worker = Some(WorkerHandle {
            account_id,
            tx: cmd_tx,
            rx: evt_rx,
        });
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = std::thread::Builder::new()
                .name("rustudio-assistant".into())
                .spawn(move || run_worker(session, cmd_rx, evt_tx, ctx));
        }
        #[cfg(target_arch = "wasm32")]
        {
            wasm_bindgen_futures::spawn_local(run_web_worker(session, cmd_rx, evt_tx, ctx));
        }
    }

    /// Save a trusted gateway URL and bearer token. The OpenAI project API key
    /// remains on that gateway and is never stored in the iOS app.
    pub fn assistant_save_voice_gateway(&mut self, url: &str, token: &str) -> Result<(), String> {
        voice::validate_gateway_url(url)?;
        if token.trim().len() < 16 {
            return Err("Gateway access token must contain at least 16 characters.".into());
        }
        secrets::save_secret(secrets::GPT_LIVE_GATEWAY_URL_SLOT, url.trim())?;
        secrets::set_provider_key("gpt-live-gateway", token.trim())?;
        self.assistant.voice_gateway_url = url.trim().to_string();
        self.assistant.voice_gateway_token_input.clear();
        Ok(())
    }
    #[cfg(target_os = "ios")]
    pub fn assistant_start_voice_mode(&mut self) -> Result<(), String> {
        self.assistant.voice_mode_open = true;
        if self.assistant.voice_session.as_ref().is_some_and(|session| session.is_active()) {
            self.assistant.voice_mode_open = true;
            return Ok(());
        }
        if self.assistant.active_voice_delegation_id.is_some() {
            return Err("A Roblox task from the previous voice session is still running. It has not been cancelled; wait for it to finish before starting another voice session.".into());
        }
        self.assistant.voice_session = None;
        self.assistant.voice_commands.clear_session();
        self.assistant.voice_replies.clear_pending();
        let gateway_url = self.assistant.voice_gateway_url.trim().to_string();
        if gateway_url.is_empty() {
            self.assistant.voice_mode_open = true;
            return Err("Configure a trusted GPT-Live gateway URL and access token in Voice Mode first.".into());
        }
        let gateway_token = secrets::get_provider_key("gpt-live-gateway").ok_or_else(|| {
            self.assistant.voice_mode_open = true;
            "No GPT-Live gateway token is saved. Enter the gateway token in Voice Mode settings.".to_string()
        })?;
        let thread_id = self.assistant.active_thread_id.clone();
        let session = voice::VoiceSessionHandle::start(
            gateway_url,
            gateway_token,
            thread_id,
            self.assistant.voice_commands.clone(),
            self.assistant.voice_replies.clone(),
        )?;
        self.assistant.voice_session = Some(session);
        self.assistant.voice_mode_open = true;
        Ok(())
    }

    #[cfg(not(target_os = "ios"))]
    pub fn assistant_start_voice_mode(&mut self) -> Result<(), String> {
        Err("Voice Mode is currently available only in the native iOS app.".into())
    }

    pub fn assistant_stop_voice_mode(&mut self) {
        #[cfg(target_os = "ios")]
        if let Some(session) = self.assistant.voice_session.as_ref() {
            session.stop();
        }
    }

    pub fn assistant_voice_mode_active(&self) -> bool {
        #[cfg(target_os = "ios")]
        {
            self.assistant.voice_session.as_ref().is_some_and(|session| session.is_active())
        }
        #[cfg(not(target_os = "ios"))]
        {
            false
        }
    }

    #[cfg(target_os = "ios")]
    pub fn assistant_voice_mode_snapshot(&self) -> Option<voice::VoiceSessionSnapshot> {
        self.assistant.voice_session.as_ref().map(|session| session.snapshot())
    }

    /// Queue a finalized GPT-Live transcript for the active thread. This method
    /// is safe to call from a network/audio worker because it only touches the
    /// thread-safe queue; all editor state changes happen inside assistant_tick.
    pub fn assistant_enqueue_voice_command(
        &self,
        id: String,
        text: String,
        delegation_id: Option<String>,
    ) -> Result<(), String> {
        self.assistant.voice_commands.enqueue(voice::VoiceCommand {
            id,
            thread_id: self.assistant.active_thread_id.clone(),
            text,
            delegation_id,
        })
    }

    /// Returns a producer handle for native voice-session workers.
    pub fn assistant_voice_command_queue(&self) -> voice::InboundCommandQueue {
        self.assistant.voice_commands.clone()
    }

    /// Sends a new user prompt in the active thread.
    pub fn assistant_send_user_message(&mut self, raw_text: String) {
        let text = raw_text.trim().to_string();
        if text.is_empty() {
            return;
        }
        // Intercept `/compact [focus]` slash command before dispatching a normal turn.
        let lower = text.to_ascii_lowercase();
        if lower == "/compact" || lower.starts_with("/compact ") {
            let focus_slice = text["/compact".len()..].trim();
            let focus = (!focus_slice.is_empty()).then(|| focus_slice.to_string());
            if self.assistant.is_busy() || self.assistant.compaction.is_some() {
                self.assistant.last_error = Some(
                    "Wait for the current response or compaction to finish before running /compact."
                        .into(),
                );
                return;
            }
            self.assistant_trigger_manual_compact(focus);
            return;
        }
        let (t_prov, t_model) = self
            .assistant
            .active_thread()
            .map(|t| (t.provider_id.clone(), t.model_id.clone()))
            .unwrap_or((None, None));
        let resolved = self
            .assistant
            .byok
            .resolve_provider_and_model(t_prov.as_deref(), t_model.as_deref());
        let oauth_signed_in = oauth::load_openai_session().is_some();

        if let Some((ref p_cfg, ref model_id)) = resolved {
            if !p_cfg.has_credentials(oauth_signed_in) {
                self.assistant.settings_open = true;
                if p_cfg.auth_method == providers::AuthMethod::OpenAiChatGptOAuth {
                    self.assistant.hub_tab = HubTab::Accounts;
                    self.assistant.last_error = Some(
                        "Sign in with ChatGPT OAuth under AI Hub -> Accounts to use OpenAI Codex (never falls back to paid API billing)."
                            .into(),
                    );
                } else {
                    self.assistant.hub_tab = HubTab::Providers;
                    self.assistant.last_error = Some(format!(
                        "Add your {} API key in AI Hub -> Providers before sending messages.",
                        p_cfg.effective_display_name()
                    ));
                }
                return;
            }
            if model_id.trim().is_empty() {
                self.assistant.refresh_custom_provider_models(&p_cfg.id, false);
                self.assistant.last_error = Some(
                    "Pick a model from the model selector (models may still be loading).".into(),
                );
                return;
            }
        } else if self.game.account.active_id().is_none() {
            self.assistant.last_error = Some(
                "Sign in to your Roblox account (or configure a provider in AI Hub) to use AI Assistant."
                    .into(),
            );
            return;
        }
        self.assistant.cancel_active();
        self.assistant.last_error = None;
        self.assistant.incomplete_notice = None;
        self.assistant.compaction_notice = None;
        self.assistant.compacted_in_current_loop = false;

        let context_note = tools::build_studio_context_reminder(self);
        let now = now_ms();
        let mode = self.assistant.mode;
        let is_first = self
            .assistant
            .active_thread()
            .map(|t| t.messages.is_empty())
            .unwrap_or(true);

        if let Some(thread) = self.assistant.active_thread_mut() {
            thread.mode = mode;
            thread.updated_ms = now;
            if thread.messages.is_empty() {
                thread.title = make_thread_title(&text);
                thread.agentic_mode = false;
            }
            thread.messages.push(ChatMessage {
                id: format!("u-{now}"),
                role: "user".into(),
                text,
                thinking: String::new(),
                thinking_signature: None,
                thinking_blocks: Vec::new(),
                tool_calls: Vec::new(),
                model_name: None,
                context_note: Some(context_note),
                thinking_expanded: false,
                reasoning_echo: None,
            });
        }
        self.assistant.scroll_to_bottom = true;
        self.assistant.save_store();
        self.assistant_dispatch_turn(is_first);
    }

    /// Retries the latest failed or incomplete assistant turn in the active thread.
    pub fn assistant_retry_last_turn(&mut self) {
        if self.assistant.is_busy() {
            return;
        }
        self.assistant.last_error = None;
        self.assistant.incomplete_notice = None;
        self.assistant.pending_retry = None;

        let first_message = {
            let Some(thread) = self.assistant.active_thread_mut() else {
                return;
            };
            if thread.messages.is_empty() {
                return;
            }
            // If the last message is an incomplete/cut-off assistant reply with no
            // completed tool calls, replace it so the retry cleanly regenerates that turn.
            let drop_trailing_assistant = thread.messages.last().is_some_and(|m| {
                m.role == "assistant"
                    && !m.tool_calls.iter().any(|tc| {
                        matches!(
                            tc.status,
                            ToolCallStatus::Done | ToolCallStatus::Error | ToolCallStatus::Denied
                        )
                    })
            });
            if drop_trailing_assistant {
                thread.messages.pop();
            }
            if thread.messages.is_empty() {
                return;
            }
            !thread.messages.iter().any(|m| m.role == "assistant")
        };

        self.assistant.scroll_to_bottom = true;
        self.assistant.save_store();
        self.assistant_dispatch_turn_with_retry(first_message, 0);
    }

    /// Starts a manual context compaction on the active thread.
    pub fn assistant_trigger_manual_compact(&mut self, focus: Option<String>) {
        if self.assistant.is_busy() || self.assistant.compaction.is_some() {
            return;
        }
        self.assistant.last_error = None;
        self.assistant_try_start_compaction(false, focus, None, None);
    }

    /// Manually compacts history up through and including the specified message ID.
    pub fn assistant_compact_before_msg(&mut self, msg_id: &str, focus: Option<String>) {
        if self.assistant.is_busy() || self.assistant.compaction.is_some() {
            return;
        }
        self.assistant.last_error = None;
        self.assistant_try_start_compaction(false, focus, Some(msg_id), None);
    }

    /// Reverts the most recent compaction marker in the active thread, restoring prior history.
    pub fn assistant_revert_last_compact(&mut self) {
        if self.assistant.is_busy() || self.assistant.compaction.is_some() {
            return;
        }
        let Some(thread) = self.assistant.active_thread_mut() else {
            return;
        };
        if thread.compact_markers.pop().is_some() {
            thread.updated_ms = now_ms();
            thread.usage.last_input_tokens = None;
            thread.usage.last_output_tokens = None;
            thread.usage.last_usage_msg_count = 0;
            thread.calibration.sent_past_extrapolated_limit = false;
            self.assistant.last_error = None;
            self.assistant.compaction_notice = Some(("Reverted last compaction.".into(), false));
            self.assistant.save_store();
        }
    }

    /// Cancels an in-flight context compaction without altering stored conversation history.
    pub fn assistant_cancel_compaction(&mut self) {
        if let Some(active) = self.assistant.compaction.take() {
            active.cancel.store(true, Ordering::Relaxed);
            self.assistant.compaction_notice = Some(("Compaction cancelled.".into(), false));
            let _ = active.dispatch_after;
        }
    }

    /// Polls any active background compaction job for progress, completion, timeout, or errors.
    pub fn assistant_poll_compaction(&mut self) {
        let Some(active) = self.assistant.compaction.as_mut() else {
            return;
        };
        let elapsed_total = active.started.elapsed().as_secs();
        let elapsed_stall = active.last_progress.elapsed().as_secs();
        if elapsed_total >= compaction::COMPACT_OVERALL_TIMEOUT_SECS
            || elapsed_stall >= compaction::COMPACT_STALL_TIMEOUT_SECS
        {
            let active = self.assistant.compaction.take().expect("checked");
            active.cancel.store(true, Ordering::Relaxed);
            if !active.is_auto {
                self.assistant.last_error = Some(
                    "Compaction timed out before completing; conversation history was preserved."
                        .into(),
                );
                self.assistant.compaction_notice = Some(("Compaction timed out.".into(), true));
            } else {
                self.assistant.compaction_notice = Some((
                    "Auto-compaction timed out; continuing with trimmed history.".into(),
                    true,
                ));
                if let Some((first_message, retry_attempt)) = active.dispatch_after {
                    self.assistant_dispatch_turn_with_retry(first_message, retry_attempt);
                }
            }
            return;
        }

        let mut events = Vec::new();
        while let Ok(ev) = active.rx.try_recv() {
            active.last_progress = Instant::now();
            events.push(ev);
        }

        for ev in events {
            match ev {
                CompactionEvt::Progress(msg) => {
                    if let Some(a) = self.assistant.compaction.as_mut() {
                        a.progress_label = msg.clone();
                    }
                    self.assistant.compaction_notice = Some((msg, false));
                }
                CompactionEvt::Completed(marker) => {
                    let Some(active) = self.assistant.compaction.take() else {
                        return;
                    };
                    let count = marker.compacted_count;
                    let before = marker.tokens_before;
                    let after = marker.tokens_after;
                    if let Some(thread) = self
                        .assistant
                        .threads
                        .iter_mut()
                        .find(|t| t.id == active.thread_id)
                    {
                        thread.compact_markers.push(marker);
                        thread.updated_ms = now_ms();
                        thread.usage.last_input_tokens = None;
                        thread.usage.last_output_tokens = None;
                        thread.usage.last_usage_msg_count = 0;
                        thread.calibration.sent_past_extrapolated_limit = false;
                    }
                    self.assistant.compacted_in_current_loop = active.is_auto;
                    self.assistant.compaction_notice = Some((
                        format!(
                            "Compacted {} messages (~{} -> ~{} est. tokens).",
                            count,
                            ui::format_tokens(u64::from(before)),
                            ui::format_tokens(u64::from(after))
                        ),
                        false,
                    ));
                    self.assistant.scroll_to_bottom = true;
                    self.assistant.save_store();
                    if let Some((first_message, retry_attempt)) = active.dispatch_after {
                        self.assistant_dispatch_turn_with_retry(first_message, retry_attempt);
                    }
                    return;
                }
                CompactionEvt::Failed(err) => {
                    let Some(active) = self.assistant.compaction.take() else {
                        return;
                    };
                    let safe_err = secrets::redact_secrets(&err, &[]);
                    if !active.is_auto {
                        self.assistant.last_error = Some(format!(
                            "Compaction failed (history preserved): {safe_err}"
                        ));
                        self.assistant.compaction_notice =
                            Some((format!("Compaction failed: {safe_err}"), true));
                    } else {
                        self.assistant.compaction_notice = Some((
                            format!("Auto-compaction skipped ({safe_err}); trimming older wire turns."),
                            true,
                        ));
                        if let Some((first_message, retry_attempt)) = active.dispatch_after {
                            self.assistant_dispatch_turn_with_retry(first_message, retry_attempt);
                        }
                    }
                    return;
                }
                CompactionEvt::Canceled => {
                    self.assistant.compaction = None;
                    self.assistant.compaction_notice = Some(("Compaction cancelled.".into(), false));
                    return;
                }
            }
        }
    }

    fn assistant_try_start_compaction(
        &mut self,
        is_auto: bool,
        focus: Option<String>,
        up_to_msg_id: Option<&str>,
        dispatch_after: Option<(bool, u8)>,
    ) -> bool {
        if self.assistant.compaction.is_some() {
            return false;
        }
        let compaction_cfg = self.assistant.byok.compaction.clone();
        let (t_prov, t_model) = self
            .assistant
            .active_thread()
            .map(|t| (t.provider_id.clone(), t.model_id.clone()))
            .unwrap_or((None, None));
        let resolved = self
            .assistant
            .byok
            .resolve_provider_and_model(t_prov.as_deref(), t_model.as_deref());
        let oauth_signed_in = oauth::load_openai_session().is_some();
        let byok_target = resolved.and_then(|(p, mid)| {
            if p.has_credentials(oauth_signed_in) && !mid.trim().is_empty() {
                Some((p, mid))
            } else {
                None
            }
        });
        let model_label = byok_target
            .as_ref()
            .map(|(_, m)| m.clone())
            .unwrap_or_else(|| "roblox-auto".into());
        let chunk_budget = byok_target
            .as_ref()
            .map(|(p, m)| p.effective_model_config(m).context_window)
            .unwrap_or(128_000)
            .saturating_div(2)
            .max(24_000);

        let Some(thread) = self.assistant.active_thread() else {
            return false;
        };
        let thread_id = thread.id.clone();

        // Start after the most recent valid compaction marker, if any.
        let slice_start = thread
            .active_compact_boundary_idx()
            .map(|idx| idx + 1)
            .unwrap_or(0);

        let total_len = thread.messages.len();
        if slice_start >= total_len {
            if !is_auto {
                self.assistant.last_error =
                    Some("Conversation is already compacted up to the latest message.".into());
            }
            return false;
        }

        // Determine cutoff index (inclusive index in `thread.messages`).
        let cutoff_idx = if let Some(target_id) = up_to_msg_id {
            match thread.messages.iter().position(|m| m.id == target_id) {
                Some(idx) if idx >= slice_start => idx,
                _ => {
                    if !is_auto {
                        self.assistant.last_error =
                            Some("Selected message is already inside an earlier compaction.".into());
                    }
                    return false;
                }
            }
        } else {
            // Walk backward across user turns without splitting an assistant turn's tool calls/results.
            let tail_slice = &thread.messages[slice_start..];
            let keep_turns = compaction_cfg.keep_recent_user_turns.max(1);
            let mut rel_keep_start = tail_slice.len();
            let mut found_turns = 0usize;
            for i in (0..tail_slice.len()).rev() {
                if tail_slice.len() - i > compaction::COMPACT_MAX_WARMUP_MESSAGES {
                    break;
                }
                if tail_slice[i].role == "user" && !tail_slice[i].text.trim().is_empty() {
                    rel_keep_start = i;
                    found_turns += 1;
                    if found_turns >= keep_turns {
                        break;
                    }
                }
            }
            let abs_keep_start = slice_start + rel_keep_start;
            if abs_keep_start <= slice_start {
                if !is_auto {
                    if total_len >= slice_start + 2 {
                        total_len - 2
                    } else {
                        self.assistant.last_error =
                            Some("Not enough older messages to compact yet.".into());
                        return false;
                    }
                } else {
                    return false;
                }
            } else {
                abs_keep_start - 1
            }
        };

        let to_summarize = &thread.messages[slice_start..=cutoff_idx];
        if to_summarize.is_empty() {
            if !is_auto {
                self.assistant.last_error = Some("No messages selected for compaction.".into());
            }
            return false;
        }

        let last_compacted_msg_id = thread.messages[cutoff_idx].id.clone();
        let compacted_count = cutoff_idx - slice_start + 1;
        // Guard against auto-compaction loops if we already compacted up to this boundary.
        if is_auto
            && thread
                .active_compact_marker()
                .is_some_and(|m| m.last_compacted_msg_id == last_compacted_msg_id)
        {
            return false;
        }

        let prior_summary = thread.active_compact_marker().map(|m| m.summary.clone());
        let to_summarize_api = convert_chat_slice_to_api(to_summarize, false);
        let tokens_before =
            compaction::estimate_api_messages_tokens(&thread.effective_api_messages(true), false);

        let now = now_ms();
        let (tx, rx) = mpsc::channel::<CompactionEvt>();
        let cancel = Arc::new(AtomicBool::new(false));
        let now_inst = Instant::now();
        let progress_label = if is_auto {
            "Context limit approaching — compacting older history...".to_string()
        } else {
            "Compacting conversation history...".to_string()
        };
        self.assistant.compaction = Some(ActiveCompaction {
            request_id: format!("cmp-req-{now}"),
            thread_id,
            progress_label: progress_label.clone(),
            started: now_inst,
            last_progress: now_inst,
            is_auto,
            dispatch_after,
            cancel: cancel.clone(),
            rx,
        });
        self.assistant.compaction_notice = Some((progress_label, false));

        let ctx_opt = self.assistant.egui_ctx.clone();
        let system_prompt = compaction::build_compaction_system_prompt();

        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = std::thread::Builder::new()
                .name("rustudio-assistant-compact".into())
                .spawn(move || {
                    run_compaction_task_native(
                        byok_target,
                        system_prompt,
                        prior_summary,
                        to_summarize_api,
                        focus,
                        last_compacted_msg_id,
                        compacted_count,
                        model_label,
                        tokens_before,
                        chunk_budget,
                        now,
                        cancel,
                        tx,
                        ctx_opt,
                    );
                });
        }
        #[cfg(target_arch = "wasm32")]
        {
            run_compaction_task_web(
                byok_target,
                system_prompt,
                prior_summary,
                to_summarize_api,
                focus,
                last_compacted_msg_id,
                compacted_count,
                model_label,
                tokens_before,
                chunk_budget,
                now,
                cancel,
                tx,
                ctx_opt,
            );
        }
        true
    }

    fn assistant_dispatch_turn(&mut self, first_message: bool) {
        self.assistant_dispatch_turn_with_retry(first_message, 0);
    }

    fn assistant_dispatch_turn_with_retry(&mut self, first_message: bool, retry_attempt: u8) {
        let now = now_ms();
        let request_id = format!("rs-req-{now}");
        let message_id = format!("rs-msg-{now}");
        let mode = self.assistant.mode;
        let has_roblox_session = self.game.account.active_id().is_some();

        let (t_prov, t_model) = self
            .assistant
            .active_thread()
            .map(|t| (t.provider_id.clone(), t.model_id.clone()))
            .unwrap_or((None, None));
        let resolved = self
            .assistant
            .byok
            .resolve_provider_and_model(t_prov.as_deref(), t_model.as_deref());
        let oauth_signed_in = oauth::load_openai_session().is_some();

        if let Some((provider_cfg, model_id)) = resolved {
            if !provider_cfg.has_credentials(oauth_signed_in) {
                self.assistant.settings_open = true;
                if provider_cfg.auth_method == providers::AuthMethod::OpenAiChatGptOAuth {
                    self.assistant.hub_tab = HubTab::Accounts;
                    self.assistant.last_error = Some(
                        "Sign in with ChatGPT OAuth under AI Hub -> Accounts to use OpenAI Codex (never falls back to paid API billing)."
                            .into(),
                    );
                } else {
                    self.assistant.hub_tab = HubTab::Providers;
                    self.assistant.last_error = Some(format!(
                        "Configure your {} API key first.",
                        provider_cfg.effective_display_name()
                    ));
                }
                return;
            }
            if model_id.trim().is_empty() {
                self.assistant.refresh_custom_provider_models(&provider_cfg.id, false);
                self.assistant.last_error = Some(
                    "Pick a model from the model selector (models may still be loading).".into(),
                );
                return;
            }

            let legacy_key = legacy_provider_for_id(&provider_cfg.id)
                .and_then(|lp| self.assistant.byok.effective_api_key(lp));
            let tool_defs =
                tools::byok_tool_definitions(mode == AssistantMode::Plan, has_roblox_session);
            let system = byok::build_byok_system_prompt(mode == AssistantMode::Plan);
            let compaction_cfg = self.assistant.byok.compaction.clone();
            let mc = provider_cfg.effective_model_config(&model_id);
            let caps = provider_cfg.thinking_capabilities(&model_id);
            let (eff_window, is_user_cap) = compaction_cfg.effective_window(mc.context_window);
            let policy = compaction::ContextPolicy::for_window(eff_window, &compaction_cfg, is_user_cap);

            let (
                thinking_level,
                api_raw,
                resp_raw,
                fixed_tokens,
                raw_total,
                measured,
                cal_snapshot,
                cal_ratio,
                sent_past_limit,
                is_in_loop,
            ) = {
                let Some(thread) = self.assistant.active_thread() else {
                    return;
                };
                let req_thinking =
                    thread.effective_thinking_level(self.assistant.byok.default_thinking);
                let eff_thinking = thinking::resolve_thinking_level(req_thinking, &caps)
                    .unwrap_or(ThinkingLevel::Off);
                let include_reasoning = eff_thinking.is_active();
                let api = thread.effective_api_messages(true);
                let resp = thread.effective_responses_messages(true);
                let fixed = compaction::estimate_fixed_tokens(&system, &tool_defs);
                let raw_msgs = compaction::estimate_api_messages_tokens(&api, include_reasoning);
                let total_raw = fixed.saturating_add(raw_msgs);
                let cal = thread.calibration.calibrated(total_raw, &model_id);
                let ratio = thread.calibration.ratio_for(&model_id);
                let in_loop = !first_message
                    && thread
                        .messages
                        .last()
                        .is_some_and(|m| m.role == "assistant" && !m.tool_calls.is_empty());
                (
                    eff_thinking,
                    api,
                    resp,
                    fixed,
                    total_raw,
                    cal,
                    thread.calibration.clone(),
                    ratio,
                    thread.calibration.sent_past_extrapolated_limit,
                    in_loop,
                )
            };

            let include_reasoning = thinking_level.is_active();
            let verdict = policy.check(measured, eff_window);
            let can_auto_compact = compaction_cfg.auto_compact_enabled
                && retry_attempt == 0
                && !self.assistant.compacted_in_current_loop
                && policy.manual_compact_allowed;

            if is_in_loop {
                match compaction::ContextPolicy::in_loop_step(
                    verdict,
                    measured,
                    raw_total,
                    eff_window,
                    can_auto_compact,
                    cal_ratio,
                    sent_past_limit,
                ) {
                    compaction::InLoopStep::Compact => {
                        if self.assistant_try_start_compaction(
                            true,
                            None,
                            None,
                            Some((first_message, retry_attempt)),
                        ) {
                            return;
                        }
                    }
                    compaction::InLoopStep::SendUncalibratedOnce => {
                        if let Some(t) = self.assistant.active_thread_mut() {
                            t.calibration.sent_past_extrapolated_limit = true;
                        }
                    }
                    compaction::InLoopStep::Stop => {
                        self.assistant.last_error = Some(
                            "Context window exhausted. Use /compact or start a new chat.".into(),
                        );
                        return;
                    }
                    compaction::InLoopStep::Proceed | compaction::InLoopStep::SendWithinWindow => {
                    }
                }
            } else if verdict == compaction::CheckResult::NeedsCompact
                && can_auto_compact
                && self.assistant_try_start_compaction(
                    true,
                    None,
                    None,
                    Some((first_message, retry_attempt)),
                )
            {
                return;
            }

            // Non-destructive outbound trim ladder when exceeding trigger watermark.
            let responses_messages = if let Some(wm) =
                compaction::compute_watermarks(eff_window, fixed_tokens, mc.max_output_tokens)
            {
                if measured > wm.trigger {
                    let trimmed = compaction::trim_outbound_messages(
                        &api_raw,
                        fixed_tokens,
                        &model_id,
                        &cal_snapshot,
                        wm.target,
                        2,
                        true,
                        include_reasoning,
                    );
                    if trimmed.len() == resp_raw.len()
                        && trimmed
                            .iter()
                            .zip(resp_raw.iter())
                            .all(|(a, b)| a.role == b.role)
                    {
                        trimmed
                            .into_iter()
                            .zip(resp_raw.into_iter())
                            .map(|(a, orig)| responses::ResponsesInputMessage {
                                role: a.role,
                                content: a.content,
                                reasoning_echo: orig.reasoning_echo,
                            })
                            .collect()
                    } else {
                        trimmed
                            .iter()
                            .map(responses::ResponsesInputMessage::from)
                            .collect()
                    }
                } else {
                    resp_raw
                }
            } else {
                resp_raw
            };

            let Some(thread) = self.assistant.active_thread_mut() else {
                return;
            };
            let thread_id = thread.id.clone();
            thread
                .calibration
                .record_dispatch(&model_id, eff_window, raw_total);

            let msg_index = thread.messages.len();
            thread.messages.push(ChatMessage {
                id: message_id,
                role: "assistant".into(),
                text: String::new(),
                thinking: String::new(),
                thinking_signature: None,
                thinking_blocks: Vec::new(),
                tool_calls: Vec::new(),
                model_name: Some(model_id.clone()),
                context_note: None,
                thinking_expanded: false,
                reasoning_echo: None,
            });
            thread.updated_ms = now;

            let (tx, rx) = mpsc::channel::<WorkerEvt>();
            let cancel = Arc::new(AtomicBool::new(false));
            self.assistant.byok_rx = Some(rx);
            self.assistant.byok_cancel = Some(cancel.clone());
            self.assistant.stream = Some(ActiveStream {
                request_id: request_id.clone(),
                thread_id,
                msg_index,
                first_message,
                retry_attempt,
                cur_block_kind: HashMap::new(),
                cur_thinking_idx: HashMap::new(),
                cur_tool_idx: HashMap::new(),
                cur_tool_json: HashMap::new(),
                stop_reason: None,
                incomplete_reason: None,
                turn_input_tokens: None,
                turn_output_tokens: None,
                turn_cache_read_tokens: None,
                last_event: Instant::now(),
            });

            let ctx_opt = self.assistant.egui_ctx.clone();
            #[cfg(not(target_arch = "wasm32"))]
            {
                let _ = std::thread::Builder::new()
                    .name("rustudio-assistant-byok".into())
                    .spawn(move || {
                        let req_id_ev = request_id.clone();
                        let res = byok::stream_turn_native_v2(
                            &provider_cfg,
                            &model_id,
                            &system,
                            &responses_messages,
                            &tool_defs,
                            thinking_level,
                            legacy_key.as_deref(),
                            &cancel,
                            |ev| {
                                let _ = tx.send(WorkerEvt::CustomTurn {
                                    request_id: req_id_ev.clone(),
                                    event: ev,
                                });
                                if let Some(c) = &ctx_opt {
                                    c.request_repaint();
                                }
                            },
                        );
                        if let Err(err) = res {
                            let _ = tx.send(WorkerEvt::TurnSendError {
                                request_id,
                                message: secrets::redact_secrets(&err, &[]),
                            });
                            if let Some(c) = &ctx_opt {
                                c.request_repaint();
                            }
                        }
                    });
            }
            #[cfg(target_arch = "wasm32")]
            {
                wasm_bindgen_futures::spawn_local(async move {
                    let req_id_ev = request_id.clone();
                    let res = byok::stream_turn_web_v2(
                        &provider_cfg,
                        &model_id,
                        &system,
                        &responses_messages,
                        &tool_defs,
                        thinking_level,
                        legacy_key.as_deref(),
                        &cancel,
                        |ev| {
                            let _ = tx.send(WorkerEvt::CustomTurn {
                                request_id: req_id_ev.clone(),
                                event: ev,
                            });
                            if let Some(c) = &ctx_opt {
                                c.request_repaint();
                            }
                        },
                    )
                    .await;
                    if let Err(err) = res {
                        let _ = tx.send(WorkerEvt::TurnSendError {
                            request_id,
                            message: secrets::redact_secrets(&err, &[]),
                        });
                        if let Some(c) = &ctx_opt {
                            c.request_repaint();
                        }
                    }
                });
            }
            return;
        }

        let Some(worker_tx) = self.assistant.worker.as_ref().map(|w| w.tx.clone()) else {
            self.assistant.last_error =
                Some("Connecting to Roblox Assistant… please try again in a moment.".into());
            return;
        };
        let tool_defs = tools::tool_definitions(mode == AssistantMode::Plan);

        let place_id = self
            .game
            .doc
            .cloud
            .as_ref()
            .map(|c| c.place_id)
            .filter(|&id| id > 0);
        let universe_id = self
            .game
            .doc
            .cloud
            .as_ref()
            .map(|c| c.universe_id)
            .filter(|&id| id > 0);

        let Some(thread) = self.assistant.active_thread_mut() else {
            return;
        };
        let thread_id = thread.id.clone();
        let use_agentic_mode = if first_message { false } else { thread.agentic_mode };
        let api_messages = thread.effective_api_messages(false);

        // Append empty assistant placeholder message to stream into.
        let msg_index = thread.messages.len();
        thread.messages.push(ChatMessage {
            id: message_id.clone(),
            role: "assistant".into(),
            text: String::new(),
            thinking: String::new(),
            thinking_signature: None,
            thinking_blocks: Vec::new(),
            tool_calls: Vec::new(),
            model_name: None,
            context_note: None,
            thinking_expanded: false,
            reasoning_echo: None,
        });
        thread.updated_ms = now;

        self.assistant.stream = Some(ActiveStream {
            request_id: request_id.clone(),
            thread_id: thread_id.clone(),
            msg_index,
            first_message,
            retry_attempt,
            cur_block_kind: HashMap::new(),
            cur_thinking_idx: HashMap::new(),
            cur_tool_idx: HashMap::new(),
            cur_tool_json: HashMap::new(),
            stop_reason: None,
            incomplete_reason: None,
            turn_input_tokens: None,
            turn_output_tokens: None,
            turn_cache_read_tokens: None,
            last_event: Instant::now(),
        });

        let _ = worker_tx.send(WorkerCmd::SendTurn {
            request_id,
            thread_id,
            message_id,
            mode,
            first_message,
            use_agentic_mode,
            place_id,
            universe_id,
            messages: api_messages,
            tools: tool_defs,
        });
    }

    fn assistant_handle_worker_evt(&mut self, evt: WorkerEvt) {
        match evt {
            WorkerEvt::ConnState(st) => {
                self.assistant.conn_state = st;
            }
            WorkerEvt::Quota(q) => {
                self.assistant.quota = Some(q);
            }
            WorkerEvt::TurnSendError { request_id, message } => {
                let safe_message = secrets::redact_secrets(&message, &[]);
                let stream_loc = self
                    .assistant
                    .stream
                    .as_ref()
                    .filter(|s| s.request_id == request_id)
                    .map(|s| {
                        (
                            s.thread_id.clone(),
                            s.msg_index,
                            s.first_message,
                            s.retry_attempt,
                        )
                    });
                if let Some((thread_id, msg_index, first_message, retry_attempt)) = stream_loc {
                    self.assistant.stream = None;
                    if self.assistant_try_handle_overflow_error(
                        &thread_id,
                        msg_index,
                        first_message,
                        retry_attempt,
                        &safe_message,
                    ) {
                        return;
                    }
                    log::warn!(target: "rustudio::assistant", "Turn send error: {safe_message}");
                    self.assistant.last_error = Some(safe_message);
                    if let Some(t) = self.assistant.threads.iter_mut().find(|t| t.id == thread_id) {
                        cleanup_failed_assistant_turn(t, msg_index);
                    }
                    self.assistant.save_store();
                }
            }
            WorkerEvt::Stream { request_id, event } => {
                self.assistant_apply_stream_event(&request_id, event);
            }
            WorkerEvt::CustomTurn { request_id, event } => {
                self.assistant_apply_turn_event(&request_id, event);
            }
            WorkerEvt::AssetSearchDone { tool_call_id, result } => {
                if self
                    .assistant
                    .active_tool
                    .as_ref()
                    .is_some_and(|t| t.tool_call_id == tool_call_id)
                {
                    let op = self.assistant.active_tool.take().unwrap();
                    match result {
                        Ok(text) => self.assistant_complete_tool(
                            &op.thread_id,
                            op.msg_index,
                            op.tool_index,
                            vec![json!({ "type": "text", "text": text })],
                            false,
                        ),
                        Err(e) => self.assistant_complete_tool(
                            &op.thread_id,
                            op.msg_index,
                            op.tool_index,
                            vec![json!({ "type": "text", "text": e })],
                            true,
                        ),
                    }
                }
            }
            WorkerEvt::AssetDownloadDone {
                tool_call_id,
                asset_id,
                asset_name,
                asset_type,
                parent_path,
                result,
            } => {
                if self
                    .assistant
                    .active_tool
                    .as_ref()
                    .is_some_and(|t| t.tool_call_id == tool_call_id)
                {
                    let op = self.assistant.active_tool.take().unwrap();
                    let outcome = result.and_then(|bytes| {
                        tools::insert_downloaded_asset(
                            &mut self.game.doc,
                            asset_id,
                            &bytes,
                            asset_name.as_deref(),
                            asset_type.as_deref(),
                            parent_path.as_deref(),
                        )
                    });
                    match outcome {
                        Ok(msg) => self.assistant_complete_tool(
                            &op.thread_id,
                            op.msg_index,
                            op.tool_index,
                            vec![json!({ "type": "text", "text": msg })],
                            false,
                        ),
                        Err(e) => self.assistant_complete_tool(
                            &op.thread_id,
                            op.msg_index,
                            op.tool_index,
                            vec![json!({ "type": "text", "text": e })],
                            true,
                        ),
                    }
                }
            }
            WorkerEvt::VisionAnalysisDone {
                tool_call_id,
                dimensions,
                result,
            } => {
                if self
                    .assistant
                    .active_tool
                    .as_ref()
                    .is_some_and(|t| t.tool_call_id == tool_call_id)
                {
                    let op = self.assistant.active_tool.take().unwrap();
                    match result {
                        Ok(description) => {
                            let text = if dimensions.is_empty() {
                                description
                            } else {
                                format!("Viewport screenshot ({dimensions}):\n{description}")
                            };
                            self.assistant_complete_tool(
                                &op.thread_id,
                                op.msg_index,
                                op.tool_index,
                                vec![json!({ "type": "text", "text": text })],
                                false,
                            );
                        }
                        Err(e) => {
                            self.assistant_complete_tool(
                                &op.thread_id,
                                op.msg_index,
                                op.tool_index,
                                vec![json!({
                                    "type": "text",
                                    "text": format!("Captured viewport screenshot ({dimensions}), but visual analysis failed: {e}")
                                })],
                                true,
                            );
                        }
                    }
                }
            }
        }
    }

    fn assistant_apply_turn_event(&mut self, request_id: &str, event: byok::TurnEvent) {
        match event {
            byok::TurnEvent::Stream(ev) => self.assistant_apply_stream_event(request_id, ev),
            byok::TurnEvent::ReasoningEcho(echo) => {
                let Some(stream) = self.assistant.stream.as_mut() else {
                    return;
                };
                if stream.request_id != request_id {
                    return;
                }
                stream.last_event = Instant::now();
                let thread_id = stream.thread_id.clone();
                let msg_index = stream.msg_index;
                if let Some(t) = self.assistant.threads.iter_mut().find(|t| t.id == thread_id) {
                    if let Some(m) = t.messages.get_mut(msg_index) {
                        m.reasoning_echo = Some(echo);
                    }
                }
            }
            byok::TurnEvent::ToolArgumentsOverride { content_id, json } => {
                let Some(stream) = self.assistant.stream.as_mut() else {
                    return;
                };
                if stream.request_id != request_id {
                    return;
                }
                stream.last_event = Instant::now();
                let thread_id = stream.thread_id.clone();
                let msg_index = stream.msg_index;
                if let Some(&tc_idx) = stream.cur_tool_idx.get(&content_id) {
                    if stream.cur_tool_json.contains_key(&content_id) {
                        stream.cur_tool_json.insert(content_id, json);
                    } else {
                        let parsed = if json.trim().is_empty() {
                            json!({})
                        } else {
                            match serde_json::from_str::<J>(&json) {
                                Ok(v) if v.is_object() => v,
                                _ => json!({ "_raw": json }),
                            }
                        };
                        if let Some(t) =
                            self.assistant.threads.iter_mut().find(|t| t.id == thread_id)
                        {
                            if let Some(m) = t.messages.get_mut(msg_index) {
                                if let Some(tc) = m.tool_calls.get_mut(tc_idx) {
                                    tc.input = parsed;
                                }
                            }
                        }
                    }
                }
            }
            byok::TurnEvent::Incomplete { reason } => {
                let Some(stream) = self.assistant.stream.as_mut() else {
                    return;
                };
                if stream.request_id != request_id {
                    return;
                }
                stream.last_event = Instant::now();
                if !reason.is_empty() {
                    stream.incomplete_reason = Some(reason);
                }
            }
        }
    }

    fn assistant_try_handle_overflow_error(
        &mut self,
        thread_id: &str,
        msg_index: usize,
        first_message: bool,
        retry_attempt: u8,
        error_text: &str,
    ) -> bool {
        if !self.assistant.byok.compaction.auto_compact_enabled
            || retry_attempt >= 1
            || self.assistant.active_thread_id != thread_id
            || !compaction::is_context_overflow(error_text)
        {
            return false;
        }
        let eff_window = self
            .assistant
            .byok
            .compaction
            .effective_window(self.assistant.byok.active_model_config().context_window)
            .0;
        let fallback_mid = self.assistant.byok.effective_active_model_id();
        if let Some(t) = self.assistant.threads.iter_mut().find(|t| t.id == thread_id) {
            let cal_mid = t.model_id.clone().unwrap_or(fallback_mid);
            t.calibration
                .note_overflow(error_text, Some(&cal_mid), eff_window);
            if msg_index < t.messages.len() && t.messages[msg_index].role == "assistant" {
                let empty_tools = !t.messages[msg_index].tool_calls.iter().any(|tc| {
                    matches!(
                        tc.status,
                        ToolCallStatus::Done | ToolCallStatus::Error | ToolCallStatus::Denied
                    )
                });
                if empty_tools {
                    t.messages.remove(msg_index);
                }
            }
        }
        let started = self.assistant_try_start_compaction(
            true,
            None,
            None,
            Some((first_message, retry_attempt + 1)),
        );
        if started {
            self.assistant.pending_overflow_retry = true;
        }
        started
    }

    fn assistant_apply_stream_event(&mut self, request_id: &str, event: StreamEvent) {
        let Some(stream) = self.assistant.stream.as_mut() else {
            return;
        };
        if stream.request_id != request_id {
            return;
        }
        stream.last_event = Instant::now();
        let thread_id = stream.thread_id.clone();
        let msg_index = stream.msg_index;
        let auto_approve = self.assistant.auto_approve;

        let mut finish_turn = false;
        let mut stream_err: Option<(String, String)> = None;

        match event {
            StreamEvent::MessageStart { metadata } => {
                if let Some(t) = self.assistant.threads.iter_mut().find(|t| t.id == thread_id) {
                    if let Some(am) = metadata.agentic_mode {
                        t.agentic_mode = am;
                    }
                    if let Some(m) = t.messages.get_mut(msg_index) {
                        if metadata.model_name.is_some() {
                            m.model_name = metadata.model_name;
                        }
                    }
                }
            }
            StreamEvent::ContentStart {
                content_id,
                block_type,
                tool_id,
                tool_name,
                thought_signature,
            } => {
                stream.cur_block_kind.insert(content_id, block_type.clone());
                if block_type == "thinking" {
                    if let Some(t) = self.assistant.threads.iter_mut().find(|t| t.id == thread_id) {
                        if let Some(m) = t.messages.get_mut(msg_index) {
                            let idx = m.thinking_blocks.len();
                            m.thinking_blocks.push(ThinkingBlock {
                                thinking: String::new(),
                                signature: None,
                            });
                            stream.cur_thinking_idx.insert(content_id, idx);
                            if idx > 0 && !m.thinking.is_empty() {
                                m.thinking.push_str("\n\n");
                            }
                            if m.thinking_blocks.len() > 1 {
                                m.thinking_signature = None;
                            }
                        }
                    }
                } else if block_type == "tool_use" {
                    let name = tool_name.unwrap_or_default();
                    let needs_ok = !auto_approve && tools::is_mutating_tool(&name);
                    let status = if needs_ok {
                        ToolCallStatus::AwaitingApproval
                    } else {
                        ToolCallStatus::Running
                    };
                    if let Some(t) = self.assistant.threads.iter_mut().find(|t| t.id == thread_id) {
                        if let Some(m) = t.messages.get_mut(msg_index) {
                            let idx = m.tool_calls.len();
                            m.tool_calls.push(ToolCallRecord {
                                id: tool_id.unwrap_or_else(|| format!("call-{content_id}")),
                                name,
                                input: json!({}),
                                thought_signature,
                                status,
                                output_preview: String::new(),
                                result_content: Vec::new(),
                                is_error: false,
                                expanded: false,
                            });
                            stream.cur_tool_idx.insert(content_id, idx);
                            stream.cur_tool_json.insert(content_id, String::new());
                        }
                    }
                }
            }
            StreamEvent::TextDelta { text, .. } => {
                if let Some(t) = self.assistant.threads.iter_mut().find(|t| t.id == thread_id) {
                    if let Some(m) = t.messages.get_mut(msg_index) {
                        m.text.push_str(&text);
                    }
                }
            }
            StreamEvent::ThinkingDelta {
                content_id,
                thinking,
                signature,
            } => {
                if let Some(t) = self.assistant.threads.iter_mut().find(|t| t.id == thread_id) {
                    if let Some(m) = t.messages.get_mut(msg_index) {
                        let tb_idx = *stream.cur_thinking_idx.entry(content_id).or_insert_with(|| {
                            let idx = m.thinking_blocks.len();
                            if idx > 0 && !m.thinking.is_empty() {
                                m.thinking.push_str("\n\n");
                            }
                            m.thinking_blocks.push(ThinkingBlock {
                                thinking: String::new(),
                                signature: None,
                            });
                            idx
                        });
                        if let Some(tb) = m.thinking_blocks.get_mut(tb_idx) {
                            tb.thinking.push_str(&thinking);
                            if let Some(sig) = signature.as_deref() {
                                tb.signature.get_or_insert_with(String::new).push_str(sig);
                            }
                        }
                        m.thinking.push_str(&thinking);
                        if m.thinking_blocks.len() == 1 {
                            if let Some(sig) = signature {
                                let s = m.thinking_signature.get_or_insert_with(String::new);
                                s.push_str(&sig);
                            }
                        } else {
                            m.thinking_signature = None;
                        }
                    }
                }
            }
            StreamEvent::JsonDelta {
                content_id,
                json_delta,
            } => {
                if let Some(buf) = stream.cur_tool_json.get_mut(&content_id) {
                    buf.push_str(&json_delta);
                }
            }
            StreamEvent::ContentEnd { content_id } => {
                if let (Some(&tc_idx), Some(raw_json)) = (
                    stream.cur_tool_idx.get(&content_id),
                    stream.cur_tool_json.remove(&content_id),
                ) {
                    let parsed = if raw_json.trim().is_empty() {
                        json!({})
                    } else {
                        match serde_json::from_str::<J>(&raw_json) {
                            Ok(v) if v.is_object() => v,
                            _ => json!({ "_raw": raw_json }),
                        }
                    };
                    if let Some(t) = self.assistant.threads.iter_mut().find(|t| t.id == thread_id) {
                        if let Some(m) = t.messages.get_mut(msg_index) {
                            if let Some(tc) = m.tool_calls.get_mut(tc_idx) {
                                tc.input = parsed;
                            }
                        }
                    }
                }
            }
            StreamEvent::MessageDelta { stop_reason } => {
                if stop_reason.is_some() {
                    stream.stop_reason = stop_reason;
                }
            }
            StreamEvent::Usage {
                input_tokens,
                output_tokens,
                cache_read_tokens,
            } => {
                if input_tokens.is_some() {
                    stream.turn_input_tokens = input_tokens;
                }
                if output_tokens.is_some() {
                    stream.turn_output_tokens = output_tokens;
                }
                if cache_read_tokens.is_some() {
                    stream.turn_cache_read_tokens = cache_read_tokens;
                }
                let cal_mid = self.assistant.byok.effective_active_model_id();
                if let Some(t) = self.assistant.threads.iter_mut().find(|t| t.id == thread_id) {
                    let thread_cal_mid = t.model_id.clone().unwrap_or(cal_mid);
                    if let Some(v) = input_tokens {
                        t.usage.last_input_tokens = Some(v);
                        t.usage.last_usage_msg_count = t.messages.len();
                        t.calibration.record_reported_usage(
                            &thread_cal_mid,
                            v.min(u64::from(u32::MAX)) as u32,
                        );
                    }
                    if let Some(v) = output_tokens {
                        t.usage.last_output_tokens = Some(v);
                        t.usage.last_usage_msg_count = t.messages.len();
                    }
                    if let Some(v) = cache_read_tokens {
                        t.usage.last_cache_read_tokens = Some(v);
                    }
                }
            }
            StreamEvent::MessageStop => {
                let has_tool_calls = self.assistant.threads.iter()
                    .find(|thread| thread.id == thread_id)
                    .and_then(|thread| thread.messages.get(msg_index))
                    .is_some_and(|message| !message.tool_calls.is_empty());
                if self.assistant.active_voice_delegation_id.is_some()
                    && !has_tool_calls
                    && stream.stop_reason.as_deref().is_some_and(|reason| {
                        matches!(reason, "message_end" | "end_turn" | "stop")
                    })
                {
                    self.assistant.voice_completion_pending = true;
                }
                finish_turn = true;
            }
            StreamEvent::Error { code, message } => {
                stream_err = Some((code, message));
                finish_turn = true;
            }
            StreamEvent::Unknown(_) => {}
        }

        if finish_turn {
            let finished = self.assistant.stream.take();
            let stop_reason = finished.as_ref().and_then(|s| s.stop_reason.clone());
            let incomplete_reason = finished.as_ref().and_then(|s| s.incomplete_reason.clone());
            let retry_attempt = finished.as_ref().map_or(0, |s| s.retry_attempt);
            let first_message = finished.as_ref().is_some_and(|s| s.first_message);
            if let Some(st) = &finished {
                let turn_sum = st.turn_input_tokens.unwrap_or(0) + st.turn_output_tokens.unwrap_or(0);
                if turn_sum > 0 {
                    if let Some(t) = self.assistant.threads.iter_mut().find(|t| t.id == thread_id) {
                        t.usage.total_tokens = t.usage.total_tokens.saturating_add(turn_sum);
                        if let Some(v) = st.turn_input_tokens {
                            t.usage.last_input_tokens = Some(v);
                        }
                        if let Some(v) = st.turn_output_tokens {
                            t.usage.last_output_tokens = Some(v);
                        }
                        if let Some(v) = st.turn_cache_read_tokens {
                            t.usage.last_cache_read_tokens = Some(v);
                        }
                        t.usage.last_usage_msg_count = t.messages.len();
                    }
                }
            }
            if let Some((code, raw_message)) = stream_err {
                let message = secrets::redact_secrets(&raw_message, &[]);
                log::warn!(
                    target: "rustudio::assistant",
                    "Assistant stream error (attempt {}/{}): code={code} message={message}",
                    retry_attempt + 1,
                    MAX_TRANSIENT_RETRIES + 1,
                );
                let (partial_text_len, has_executed_tools) = self
                    .assistant
                    .threads
                    .iter()
                    .find(|t| t.id == thread_id)
                    .and_then(|t| t.messages.get(msg_index))
                    .map(|m| {
                        let executed = m.tool_calls.iter().any(|tc| {
                            matches!(
                                tc.status,
                                ToolCallStatus::Done | ToolCallStatus::Error | ToolCallStatus::Denied
                            )
                        });
                        (m.text.len(), executed)
                    })
                    .unwrap_or((0, false));

                if !has_executed_tools
                    && partial_text_len < AUTO_RETRY_MAX_PARTIAL_TEXT
                    && self.assistant_try_handle_overflow_error(
                        &thread_id,
                        msg_index,
                        first_message,
                        retry_attempt,
                        &message,
                    )
                {
                    self.assistant.save_store();
                    return;
                }

                let can_auto_retry = is_retryable_stream_error(&code, &message)
                    && retry_attempt < MAX_TRANSIENT_RETRIES
                    && !has_executed_tools
                    && partial_text_len < AUTO_RETRY_MAX_PARTIAL_TEXT
                    && self.assistant.active_thread_id == thread_id;

                if can_auto_retry {
                    if let Some(t) = self.assistant.threads.iter_mut().find(|t| t.id == thread_id) {
                        if msg_index < t.messages.len() && t.messages[msg_index].role == "assistant" {
                            t.messages.remove(msg_index);
                        }
                    }
                    let delay = Duration::from_millis(1500 * u64::from(retry_attempt + 1));
                    self.assistant.pending_retry = Some(PendingRetry {
                        thread_id,
                        first_message,
                        attempt: retry_attempt + 1,
                        fire_at: Instant::now() + delay,
                        reason: code,
                    });
                } else {
                    let prefix = if self.assistant.byok.resolve_provider_and_model(None, None).is_some() {
                        "Assistant"
                    } else {
                        "Roblox Assistant"
                    };
                    let msg = if message.is_empty() || message == code {
                        if retry_attempt > 0 {
                            format!(
                                "{prefix} hit an upstream error ({code}) after retrying. Click Retry or try again in a moment."
                            )
                        } else {
                            format!(
                                "{prefix} error ({code}) — upstream error, try sending again."
                            )
                        }
                    } else {
                        format!("{prefix} error ({code}): {message}")
                    };
                    self.assistant.last_error = Some(msg);
                    if let Some(t) = self.assistant.threads.iter_mut().find(|t| t.id == thread_id) {
                        cleanup_failed_assistant_turn(t, msg_index);
                    }
                }
            } else {
                let has_tools = self
                    .assistant
                    .threads
                    .iter()
                    .find(|t| t.id == thread_id)
                    .and_then(|t| t.messages.get(msg_index))
                    .is_some_and(|m| !m.tool_calls.is_empty());
                if stop_reason.as_deref() == Some("tool_use") || has_tools {
                    self.assistant.pending_turn_after_tools = Some((thread_id, msg_index));
                } else {
                    if let Some(reason) = incomplete_reason {
                        self.assistant.incomplete_notice = Some(format!(
                            "Response stopped incomplete ({reason}). Partial output was preserved."
                        ));
                    }
                    // Refresh quota after a completed response.
                    if let Some(w) = &self.assistant.worker {
                        let _ = w.tx.send(WorkerCmd::FetchQuota);
                    }
                }
            }
            self.assistant.save_store();
        }
    }

    fn assistant_poll_active_tool(&mut self, ctx: &egui::Context) {
        let Some(mut active) = self.assistant.active_tool.take() else {
            return;
        };
        match &mut active.kind {
            ActiveToolKind::Mcp {
                op,
                deadline,
                is_screenshot,
            } => {
                let shot = *is_screenshot;
                if let Some(res) = self.mcp_poll(op, ctx) {
                    let (content, is_error) = tools::mcp_result_to_content(res, shot);
                    if shot && !is_error {
                        self.assistant_handle_screenshot_result(active, content);
                    } else {
                        self.assistant_complete_tool(
                            &active.thread_id,
                            active.msg_index,
                            active.tool_index,
                            content,
                            is_error,
                        );
                    }
                } else if Instant::now() > *deadline {
                    let res = self.mcp_timeout(op);
                    let (content, is_error) = tools::mcp_result_to_content(res, shot);
                    self.assistant_complete_tool(
                        &active.thread_id,
                        active.msg_index,
                        active.tool_index,
                        content,
                        is_error,
                    );
                } else {
                    self.assistant.active_tool = Some(active);
                }
            }
            ActiveToolKind::BgWait { deadline } => {
                if Instant::now() > *deadline {
                    self.assistant_complete_tool(
                        &active.thread_id,
                        active.msg_index,
                        active.tool_index,
                        vec![json!({ "type": "text", "text": "Timed out waiting for Roblox web request." })],
                        true,
                    );
                } else {
                    self.assistant.active_tool = Some(active);
                }
            }
            ActiveToolKind::Questions { .. } => {
                // Handled interactively by the UI (`assistant_submit_questions`).
                self.assistant.active_tool = Some(active);
            }
        }
    }

    fn assistant_advance_tool_queue(&mut self) {
        if self.assistant.stream.is_some() || self.assistant.active_tool.is_some() {
            return;
        }
        let Some((thread_id, msg_index)) = self.assistant.pending_turn_after_tools.clone() else {
            return;
        };

        // Find the next tool call in this message that hasn't finished yet.
        let next = self
            .assistant
            .threads
            .iter()
            .find(|t| t.id == thread_id)
            .and_then(|t| t.messages.get(msg_index))
            .and_then(|m| {
                m.tool_calls
                    .iter()
                    .enumerate()
                    .find(|(_, tc)| {
                        matches!(
                            tc.status,
                            ToolCallStatus::AwaitingApproval | ToolCallStatus::Running
                        )
                    })
                    .map(|(i, tc)| (i, tc.id.clone(), tc.name.clone(), tc.input.clone(), tc.status.clone()))
            });

        match next {
            Some((_, _, _, _, ToolCallStatus::AwaitingApproval)) => {
                // Wait for the user to click Allow or Deny in the UI.
            }
            Some((tool_idx, tool_id, tool_name, tool_input, ToolCallStatus::Running)) => {
                self.assistant_run_one_tool(&thread_id, msg_index, tool_idx, &tool_id, &tool_name, &tool_input);
            }
            None => {
                // Every tool call in this turn has completed! Send results back to the LLM.
                self.assistant.pending_turn_after_tools = None;
                if self.assistant.active_thread_id == thread_id {
                    self.assistant_dispatch_turn(false);
                }
            }
            _ => {}
        }
    }

    fn assistant_run_one_tool(
        &mut self,
        thread_id: &str,
        msg_index: usize,
        tool_index: usize,
        tool_call_id: &str,
        name: &str,
        input: &J,
    ) {
        match tools::execute_tool(self, name, input) {
            tools::ToolExec::Done { content, is_error } => {
                if (name == "screen_capture" || name == "screenshot") && !is_error {
                    let active = ActiveToolOp {
                        thread_id: thread_id.to_string(),
                        msg_index,
                        tool_index,
                        tool_call_id: tool_call_id.to_string(),
                        kind: ActiveToolKind::BgWait {
                            deadline: Instant::now() + Duration::from_secs(35),
                        },
                    };
                    self.assistant_handle_screenshot_result(active, content);
                } else {
                    self.assistant_complete_tool(thread_id, msg_index, tool_index, content, is_error);
                }
            }
            tools::ToolExec::McpOp {
                op,
                timeout_secs,
                is_screenshot,
            } => {
                self.assistant.active_tool = Some(ActiveToolOp {
                    thread_id: thread_id.to_string(),
                    msg_index,
                    tool_index,
                    tool_call_id: tool_call_id.to_string(),
                    kind: ActiveToolKind::Mcp {
                        op,
                        deadline: Instant::now() + Duration::from_secs(timeout_secs),
                        is_screenshot,
                    },
                });
            }
            tools::ToolExec::BgSearchAsset {
                query,
                asset_type,
                limit,
            } => {
                if let Some(w) = &self.assistant.worker {
                    let _ = w.tx.send(WorkerCmd::SearchAsset {
                        tool_call_id: tool_call_id.to_string(),
                        query,
                        asset_type,
                        limit,
                    });
                    self.assistant.active_tool = Some(ActiveToolOp {
                        thread_id: thread_id.to_string(),
                        msg_index,
                        tool_index,
                        tool_call_id: tool_call_id.to_string(),
                        kind: ActiveToolKind::BgWait {
                            deadline: Instant::now() + Duration::from_secs(25),
                        },
                    });
                } else {
                    self.assistant_complete_tool(
                        thread_id,
                        msg_index,
                        tool_index,
                        vec![json!({ "type": "text", "text": "Not signed in to Roblox." })],
                        true,
                    );
                }
            }
            tools::ToolExec::BgInsertAsset {
                asset_id,
                asset_name,
                asset_type,
                parent_path,
            } => {
                if let Some(w) = &self.assistant.worker {
                    let _ = w.tx.send(WorkerCmd::DownloadAsset {
                        tool_call_id: tool_call_id.to_string(),
                        asset_id,
                        asset_name,
                        asset_type,
                        parent_path,
                    });
                    self.assistant.active_tool = Some(ActiveToolOp {
                        thread_id: thread_id.to_string(),
                        msg_index,
                        tool_index,
                        tool_call_id: tool_call_id.to_string(),
                        kind: ActiveToolKind::BgWait {
                            deadline: Instant::now() + Duration::from_secs(45),
                        },
                    });
                } else {
                    self.assistant_complete_tool(
                        thread_id,
                        msg_index,
                        tool_index,
                        vec![json!({ "type": "text", "text": "Not signed in to Roblox." })],
                        true,
                    );
                }
            }
            tools::ToolExec::AwaitUserQuestions { questions } => {
                self.assistant.active_tool = Some(ActiveToolOp {
                    thread_id: thread_id.to_string(),
                    msg_index,
                    tool_index,
                    tool_call_id: tool_call_id.to_string(),
                    kind: ActiveToolKind::Questions { questions },
                });
            }
        }
    }

    fn assistant_handle_screenshot_result(&mut self, active: ActiveToolOp, content: Vec<J>) {
        let mut img_data: Option<(String, String)> = None;
        let mut dimensions = String::new();
        for blk in &content {
            match blk.get("type").and_then(|v| v.as_str()) {
                Some("image") => {
                    if let Some(data) = blk.get("data").and_then(|v| v.as_str()) {
                        let mime = blk
                            .get("mimeType")
                            .and_then(|v| v.as_str())
                            .unwrap_or("image/png")
                            .to_string();
                        img_data = Some((mime, data.to_string()));
                    }
                }
                Some("text") => {
                    if let Some(t) = blk.get("text").and_then(|v| v.as_str()) {
                        if dimensions.is_empty() {
                            dimensions = t.to_string();
                        }
                    }
                }
                _ => {}
            }
        }

        let Some((mime_type, data_b64)) = img_data else {
            self.assistant_complete_tool(
                &active.thread_id,
                active.msg_index,
                active.tool_index,
                content,
                false,
            );
            return;
        };

        // BYOK providers (Anthropic / OpenAI / Gemini) support vision natively — compress to
        // compact JPEG and hand the image straight to the active model without a Roblox round-trip.
        if self.assistant.byok.provider.is_byok() {
            let (send_mime, send_b64) =
                transcode_screenshot_to_jpeg(&data_b64).unwrap_or((mime_type, data_b64));
            let note = if dimensions.is_empty() {
                "Captured viewport screenshot.".to_string()
            } else {
                format!("Captured viewport screenshot ({dimensions}).")
            };
            self.assistant_complete_tool(
                &active.thread_id,
                active.msg_index,
                active.tool_index,
                vec![
                    json!({ "type": "image", "mimeType": send_mime, "data": send_b64 }),
                    json!({ "type": "text", "text": note }),
                ],
                false,
            );
            return;
        }

        // Gather any explicit `question` arg on the screen_capture tool call + the latest user prompt
        // so the vision subagent directly answers what the user/assistant is checking.
        let mut focus_parts: Vec<String> = Vec::new();
        if let Some(t) = self.assistant.threads.iter().find(|t| t.id == active.thread_id) {
            if let Some(q) = t
                .messages
                .get(active.msg_index)
                .and_then(|m| m.tool_calls.get(active.tool_index))
                .and_then(|tc| tc.input.get("question"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                focus_parts.push(format!("Tool focus: {q}"));
            }
            if let Some(last_user) = t
                .messages
                .iter()
                .rev()
                .find(|m| m.role == "user" && !m.text.trim().is_empty())
            {
                let snippet: String = last_user.text.trim().chars().take(400).collect();
                focus_parts.push(format!("User's latest request: {snippet}"));
            }
        }
        let user_question = focus_parts.join("\n");

        if let Some(w) = &self.assistant.worker {
            let _ = w.tx.send(WorkerCmd::AnalyzeScreenshot {
                tool_call_id: active.tool_call_id.clone(),
                mime_type,
                data_b64,
                dimensions,
                user_question,
            });
            self.assistant.active_tool = Some(ActiveToolOp {
                thread_id: active.thread_id,
                msg_index: active.msg_index,
                tool_index: active.tool_index,
                tool_call_id: active.tool_call_id,
                kind: ActiveToolKind::BgWait {
                    deadline: Instant::now() + Duration::from_secs(35),
                },
            });
        } else {
            self.assistant_complete_tool(
                &active.thread_id,
                active.msg_index,
                active.tool_index,
                vec![json!({
                    "type": "text",
                    "text": "Captured viewport screenshot, but not signed in to Roblox to run visual analysis."
                })],
                true,
            );
        }
    }

    fn assistant_complete_tool(
        &mut self,
        thread_id: &str,
        msg_index: usize,
        tool_index: usize,
        content: Vec<J>,
        is_error: bool,
    ) {
        let preview = summarize_tool_content(&content);
        if let Some(t) = self.assistant.threads.iter_mut().find(|t| t.id == thread_id) {
            if let Some(m) = t.messages.get_mut(msg_index) {
                if let Some(tc) = m.tool_calls.get_mut(tool_index) {
                    tc.status = if is_error {
                        ToolCallStatus::Error
                    } else {
                        ToolCallStatus::Done
                    };
                    tc.is_error = is_error;
                    tc.output_preview = preview;
                    tc.result_content = content;
                }
            }
        }
        self.assistant.save_store();
    }

    /// User clicked Allow / Deny / Always Allow on a pending tool call card.
    pub fn assistant_decide_tool(&mut self, msg_index: usize, tool_index: usize, allow: bool, always: bool) {
        if always {
            self.assistant.auto_approve = true;
        }
        let thread_id = self.assistant.active_thread_id.clone();
        if let Some(t) = self.assistant.threads.iter_mut().find(|t| t.id == thread_id) {
            if let Some(m) = t.messages.get_mut(msg_index) {
                if let Some(tc) = m.tool_calls.get_mut(tool_index) {
                    if allow {
                        tc.status = ToolCallStatus::Running;
                    } else {
                        tc.status = ToolCallStatus::Denied;
                        tc.is_error = true;
                        tc.output_preview = "The user declined this tool call.".into();
                        tc.result_content = vec![json!({
                            "type": "text",
                            "text": "The tool call was declined by the user."
                        })];
                    }
                }
                if always {
                    for tc in &mut m.tool_calls {
                        if tc.status == ToolCallStatus::AwaitingApproval {
                            tc.status = ToolCallStatus::Running;
                        }
                    }
                }
            }
        }
        self.assistant.save_store();
    }

    /// User submitted answers for an interactive `ask_questions` card.
    pub fn assistant_submit_questions(&mut self) {
        let Some(active) = self.assistant.active_tool.take() else {
            return;
        };
        if let ActiveToolKind::Questions { questions } = active.kind {
            let formatted: Vec<J> = questions
                .iter()
                .map(|q| json!({ "question": q.question, "answer": q.answer }))
                .collect();
            let text = serde_json::to_string_pretty(&formatted).unwrap_or_default();
            self.assistant_complete_tool(
                &active.thread_id,
                active.msg_index,
                active.tool_index,
                vec![json!({ "type": "text", "text": text })],
                false,
            );
        }
    }
}

struct VisionSubagentStream {
    tool_call_id: String,
    dimensions: String,
    seq: SequenceBuffer,
    text: String,
}

/// Background worker owning the persistent Roblox SignalR connection and HTTP calls (native).
#[cfg(not(target_arch = "wasm32"))]
fn run_worker(
    session: rustudio_account::Session,
    cmd_rx: Receiver<WorkerCmd>,
    evt_tx: Sender<WorkerEvt>,
    ctx: egui::Context,
) {
    let mut rt: Option<RealtimeConnection> = None;
    let mut last_connect_attempt: Option<Instant> = None;
    let mut last_keepalive = Instant::now();
    let mut prompt_cache: HashMap<AssistantMode, String> = HashMap::new();
    let mut active_streams: HashMap<String, SequenceBuffer> = HashMap::new();
    let mut vision_streams: HashMap<String, VisionSubagentStream> = HashMap::new();

    let notify = |evt: WorkerEvt| {
        let _ = evt_tx.send(evt);
        ctx.request_repaint();
    };

    // Initial quota fetch (`product=2` = Studio Assistant)
    if let Ok(q) = api::fetch_quota_summary(&session, api::ASSISTANT_QUOTA_PRODUCT) {
        notify(WorkerEvt::Quota(q));
    }

    loop {
        // Ensure SignalR connection is up (with 5s reconnect backoff).
        if rt.is_none()
            && last_connect_attempt.map_or(true, |t| t.elapsed() >= Duration::from_secs(5))
        {
            last_connect_attempt = Some(Instant::now());
            notify(WorkerEvt::ConnState(ConnState::Connecting));
            match RealtimeConnection::connect(&session) {
                Ok(mut conn) => {
                    conn.set_read_timeout(Some(Duration::from_millis(80)));
                    // Wait briefly for the Subscribed lifecycle frame
                    let dl = Instant::now() + Duration::from_secs(3);
                    while !conn.is_subscribed() && Instant::now() < dl {
                        if conn.poll_assistant_events().is_err() {
                            break;
                        }
                    }
                    notify(WorkerEvt::ConnState(ConnState::Connected));
                    rt = Some(conn);
                    last_keepalive = Instant::now();
                }
                Err(e) => {
                    notify(WorkerEvt::ConnState(ConnState::Error(e.to_string())));
                }
            }
        }

        // Drain all queued commands.
        loop {
            match cmd_rx.try_recv() {
                Ok(WorkerCmd::Shutdown) | Err(mpsc::TryRecvError::Disconnected) => {
                    if let Some(mut c) = rt.take() {
                        c.close();
                    }
                    return;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Ok(WorkerCmd::FetchQuota) => {
                    if let Ok(q) = api::fetch_quota_summary(&session, api::ASSISTANT_QUOTA_PRODUCT) {
                        notify(WorkerEvt::Quota(q));
                    }
                }
                Ok(WorkerCmd::CancelTurn { request_id }) => {
                    active_streams.remove(&request_id);
                }
                Ok(WorkerCmd::SendTurn {
                    request_id,
                    thread_id,
                    message_id,
                    mode,
                    first_message,
                    use_agentic_mode,
                    place_id,
                    universe_id,
                    messages,
                    tools: tool_defs,
                }) => {
                    // Make sure realtime is connected before posting the turn.
                    if rt.is_none() {
                        match RealtimeConnection::connect(&session) {
                            Ok(mut conn) => {
                                conn.set_read_timeout(Some(Duration::from_millis(80)));
                                let dl = Instant::now() + Duration::from_secs(3);
                                while !conn.is_subscribed() && Instant::now() < dl {
                                    if conn.poll_assistant_events().is_err() {
                                        break;
                                    }
                                }
                                notify(WorkerEvt::ConnState(ConnState::Connected));
                                rt = Some(conn);
                            }
                            Err(e) => {
                                notify(WorkerEvt::TurnSendError {
                                    request_id,
                                    message: format!("Could not connect to Roblox Realtime: {e}"),
                                });
                                continue;
                            }
                        }
                    }

                    // Fetch & cache Roblox's official system prompt for this mode.
                    let system = if let Some(cached) = prompt_cache.get(&mode) {
                        cached.clone()
                    } else {
                        let sp_req = SystemPromptRequest {
                            model: "auto".into(),
                            assistant_mode: mode.as_str().into(),
                            is_debug_mode: false,
                            tools: tool_defs.clone(),
                        };
                        match api::fetch_system_prompt(&session, &sp_req) {
                            Ok(p) => {
                                prompt_cache.insert(mode, p.clone());
                                p
                            }
                            Err(_) => String::new(),
                        }
                    };

                    active_streams.insert(request_id.clone(), SequenceBuffer::new());
                    let req = CreateConversationRequest {
                        thread_id,
                        message_id,
                        request_id: request_id.clone(),
                        conversation: ConversationPayload {
                            system,
                            llm_config: LlmConfig::default(),
                            messages,
                            tools: tool_defs,
                        },
                        first_message,
                        use_agentic_mode,
                        assistant_mode: mode.as_str().into(),
                        new_quota_checking: Some(true),
                        place_id,
                        universe_id,
                    };
                    if let Err(e) = api::send_conversation(&session, &req) {
                        active_streams.remove(&request_id);
                        notify(WorkerEvt::TurnSendError {
                            request_id,
                            message: e.to_string(),
                        });
                    }
                }
                Ok(WorkerCmd::SearchAsset {
                    tool_call_id,
                    query,
                    asset_type,
                    limit,
                }) => {
                    let result = tools::run_bg_asset_search(&session, &query, &asset_type, limit);
                    notify(WorkerEvt::AssetSearchDone {
                        tool_call_id,
                        result,
                    });
                }
                Ok(WorkerCmd::DownloadAsset {
                    tool_call_id,
                    asset_id,
                    asset_name,
                    asset_type,
                    parent_path,
                }) => {
                    let result = session
                        .download_asset(asset_id, None)
                        .map_err(|e| format!("Failed to download asset {asset_id}: {e}"));
                    notify(WorkerEvt::AssetDownloadDone {
                        tool_call_id,
                        asset_id,
                        asset_name,
                        asset_type,
                        parent_path,
                        result,
                    });
                }
                Ok(WorkerCmd::AnalyzeScreenshot {
                    tool_call_id,
                    mime_type,
                    data_b64,
                    dimensions,
                    user_question,
                }) => {
                    // Ensure realtime SignalR is connected so we receive the subagent stream.
                    if rt.is_none() {
                        match RealtimeConnection::connect(&session) {
                            Ok(mut conn) => {
                                conn.set_read_timeout(Some(Duration::from_millis(80)));
                                let dl = Instant::now() + Duration::from_secs(3);
                                while !conn.is_subscribed() && Instant::now() < dl {
                                    if conn.poll_assistant_events().is_err() {
                                        break;
                                    }
                                }
                                notify(WorkerEvt::ConnState(ConnState::Connected));
                                rt = Some(conn);
                            }
                            Err(e) => {
                                notify(WorkerEvt::VisionAnalysisDone {
                                    tool_call_id,
                                    dimensions,
                                    result: Err(format!("Could not connect to Roblox Realtime: {e}")),
                                });
                                continue;
                            }
                        }
                    }

                    // Compress large PNGs down to crisp <=1280px JPEG for fast upload & vision latency.
                    let (send_mime, send_b64) =
                        transcode_screenshot_to_jpeg(&data_b64).unwrap_or((mime_type, data_b64));

                    let ts = now_ms();
                    let req_id = format!("rs-vis-{ts}");
                    let mut user_prompt = String::from(
                        "Describe concisely and accurately what is shown in this Roblox Studio 3D viewport screenshot, including exact colors, materials, lighting, visible 3D objects, and any 2D UI. Only describe what is genuinely visible in the image.",
                    );
                    if !user_question.trim().is_empty() {
                        user_prompt.push_str("\n\n");
                        user_prompt.push_str(user_question.trim());
                    }

                    let build_req = |model: &str| CreateConversationRequest {
                        thread_id: format!("rs-vis-thread-{ts}"),
                        message_id: format!("rs-vis-msg-{ts}"),
                        request_id: req_id.clone(),
                        conversation: ConversationPayload {
                            system: "You are a specialized datamodel viewport Screen Capture and Analysis subagent for Roblox Studio Assistant.\n- Your job is to accurately describe what is shown in the captured viewport image and answer any visual questions about it.\n- Be concrete and precise about colors, shapes, positions, lighting, and UI.\n- Only talk about the datamodel viewport (3D content and 2D UIs); ignore anything outside it.\n- Never guess or invent details that are not clearly visible in the image.".into(),
                            llm_config: LlmConfig {
                                model: model.to_string(),
                                thinking_mode: None,
                                max_tokens: Some(1024),
                                ..Default::default()
                            },
                            messages: vec![ApiMessage {
                                role: "user".into(),
                                content: vec![
                                    ContentBlock::Image {
                                        mime_type: send_mime.clone(),
                                        data: send_b64.clone(),
                                    },
                                    ContentBlock::Text {
                                        text: user_prompt.clone(),
                                    },
                                ],
                            }],
                            tools: Vec::new(),
                        },
                        first_message: true,
                        use_agentic_mode: false,
                        assistant_mode: AssistantMode::Agent.as_str().into(),
                        new_quota_checking: Some(true),
                        place_id: None,
                        universe_id: None,
                    };

                    let send_res = api::send_subagent_conversation(
                        &session,
                        &build_req(api::VISION_SUBAGENT_MODEL),
                    )
                    .or_else(|_| {
                        api::send_subagent_conversation(
                            &session,
                            &build_req(api::VISION_SUBAGENT_FALLBACK_MODEL),
                        )
                    });

                    match send_res {
                        Ok(()) => {
                            vision_streams.insert(
                                req_id,
                                VisionSubagentStream {
                                    tool_call_id,
                                    dimensions,
                                    seq: SequenceBuffer::new(),
                                    text: String::new(),
                                },
                            );
                        }
                        Err(e) => {
                            notify(WorkerEvt::VisionAnalysisDone {
                                tool_call_id,
                                dimensions,
                                result: Err(e.to_string()),
                            });
                        }
                    }
                }
            }
        }

        // Poll SignalR stream frames.
        if let Some(conn) = rt.as_mut() {
            if last_keepalive.elapsed() >= Duration::from_secs(15) {
                last_keepalive = Instant::now();
                if conn.keepalive().is_err() {
                    rt = None;
                    notify(WorkerEvt::ConnState(ConnState::Disconnected));
                    continue;
                }
            }
            match conn.poll_assistant_events() {
                Ok(envelopes) => {
                    for env in envelopes {
                        let mut finished = false;
                        if let Some(buf) = active_streams.get_mut(&env.request_id) {
                            for ev in buf.push(env.sequence_number, env.event) {
                                if ev.is_terminal() {
                                    finished = true;
                                }
                                notify(WorkerEvt::Stream {
                                    request_id: env.request_id.clone(),
                                    event: ev,
                                });
                            }
                            if finished {
                                active_streams.remove(&env.request_id);
                            }
                        } else if let Some(vs) = vision_streams.get_mut(&env.request_id) {
                            let mut vision_done: Option<Result<String, String>> = None;
                            for ev in vs.seq.push(env.sequence_number, env.event) {
                                match ev {
                                    StreamEvent::TextDelta { text, .. } => vs.text.push_str(&text),
                                    StreamEvent::MessageStop => {
                                        let trimmed = vs.text.trim().to_string();
                                        vision_done = Some(if trimmed.is_empty() {
                                            Err("Vision subagent returned an empty description.".into())
                                        } else {
                                            Ok(trimmed)
                                        });
                                    }
                                    StreamEvent::Error { code, message } => {
                                        vision_done = Some(Err(format!("{code}: {message}")));
                                    }
                                    _ => {}
                                }
                            }
                            if let Some(result) = vision_done {
                                if let Some(done_vs) = vision_streams.remove(&env.request_id) {
                                    notify(WorkerEvt::VisionAnalysisDone {
                                        tool_call_id: done_vs.tool_call_id,
                                        dimensions: done_vs.dimensions,
                                        result,
                                    });
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    rt = None;
                    notify(WorkerEvt::ConnState(ConnState::Disconnected));
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(100));
        }

        // Poll gap recovery on any active streams.
        let mut finished_ids = Vec::new();
        for (req_id, buf) in &mut active_streams {
            for ev in buf.poll_gap_recovery() {
                if ev.is_terminal() {
                    finished_ids.push(req_id.clone());
                }
                notify(WorkerEvt::Stream {
                    request_id: req_id.clone(),
                    event: ev,
                });
            }
        }
        for id in finished_ids {
            active_streams.remove(&id);
        }

        let mut finished_vision_ids = Vec::new();
        for (req_id, vs) in &mut vision_streams {
            for ev in vs.seq.poll_gap_recovery() {
                match ev {
                    StreamEvent::TextDelta { text, .. } => vs.text.push_str(&text),
                    StreamEvent::MessageStop => {
                        let trimmed = vs.text.trim().to_string();
                        finished_vision_ids.push((
                            req_id.clone(),
                            if trimmed.is_empty() {
                                Err("Vision subagent returned an empty description.".into())
                            } else {
                                Ok(trimmed)
                            },
                        ));
                    }
                    StreamEvent::Error { code, message } => {
                        finished_vision_ids.push((req_id.clone(), Err(format!("{code}: {message}"))));
                    }
                    _ => {}
                }
            }
        }
        for (req_id, result) in finished_vision_ids {
            if let Some(done_vs) = vision_streams.remove(&req_id) {
                notify(WorkerEvt::VisionAnalysisDone {
                    tool_call_id: done_vs.tool_call_id,
                    dimensions: done_vs.dimensions,
                    result,
                });
            }
        }
    }
}

/// Browser (`wasm32`) async worker owning the Roblox SignalR WebSocket (via `/__rbx_ws/` relay)
/// and async `/__rbx/` HTTP calls.
#[cfg(target_arch = "wasm32")]
async fn run_web_worker(
    session: rustudio_account::Session,
    cmd_rx: Receiver<WorkerCmd>,
    evt_tx: Sender<WorkerEvt>,
    ctx: egui::Context,
) {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;
    use wasm_bindgen::closure::Closure;
    use wasm_bindgen::JsCast as _;

    let notify = |evt: WorkerEvt| {
        let _ = evt_tx.send(evt);
        ctx.request_repaint();
    };

    enum WsMsg {
        Ready,
        Text(String),
        Closed,
    }

    struct WebRt {
        ws: web_sys::WebSocket,
        rx: Rc<RefCell<VecDeque<WsMsg>>>,
        ready: bool,
        subscribed: bool,
        _onopen: Closure<dyn FnMut()>,
        _onmessage: Closure<dyn FnMut(web_sys::MessageEvent)>,
        _onclose: Closure<dyn FnMut(web_sys::CloseEvent)>,
        _onerror: Closure<dyn FnMut(web_sys::ErrorEvent)>,
    }

    impl WebRt {
        fn send_text(&self, s: &str) -> bool {
            self.ws.ready_state() == web_sys::WebSocket::OPEN && self.ws.send_with_str(s).is_ok()
        }
        fn close(&self) {
            let _ = self.ws.close();
        }
    }

    async fn connect_web_rt(session: &rustudio_account::Session) -> Result<WebRt, String> {
        let path = api::negotiate_realtime_path_async(session)
            .await
            .unwrap_or_else(|_| "/userhub".into());
        let win = web_sys::window().ok_or("No browser window")?;
        let loc = win.location();
        let proto = loc.protocol().unwrap_or_else(|_| "https:".into());
        let host = loc.host().unwrap_or_default();
        let ws_scheme = if proto == "http:" { "ws" } else { "wss" };
        let url = format!("{ws_scheme}://{host}/__rbx_ws/realtime-signalr.roblox.com{path}");

        let ws = web_sys::WebSocket::new(&url)
            .map_err(|e| format!("WebSocket open failed: {e:?}"))?;
        let queue: Rc<RefCell<VecDeque<WsMsg>>> = Rc::new(RefCell::new(VecDeque::new()));

        let ws_open = ws.clone();
        let cookie = session.cookie_value();
        let onopen = Closure::wrap(Box::new(move || {
            let auth = json!({
                "__rsw_auth": true,
                "cookie": cookie,
                "userAgent": api::STUDIO_USER_AGENT,
            });
            let _ = ws_open.send_with_str(&auth.to_string());
        }) as Box<dyn FnMut()>);
        ws.set_onopen(Some(onopen.as_ref().unchecked_ref()));

        let q_msg = queue.clone();
        let ws_msg = ws.clone();
        let onmessage = Closure::wrap(Box::new(move |ev: web_sys::MessageEvent| {
            if let Some(txt) = ev.data().as_string() {
                if txt == r#"{"__rsw_ready":true}"# {
                    let _ = ws_msg.send_with_str("{\"protocol\":\"json\",\"version\":1}\u{1e}");
                    q_msg.borrow_mut().push_back(WsMsg::Ready);
                } else {
                    q_msg.borrow_mut().push_back(WsMsg::Text(txt));
                }
            }
        }) as Box<dyn FnMut(web_sys::MessageEvent)>);
        ws.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));

        let q_close = queue.clone();
        let onclose = Closure::wrap(Box::new(move |_ev: web_sys::CloseEvent| {
            q_close.borrow_mut().push_back(WsMsg::Closed);
        }) as Box<dyn FnMut(web_sys::CloseEvent)>);
        ws.set_onclose(Some(onclose.as_ref().unchecked_ref()));

        let q_err = queue.clone();
        let onerror = Closure::wrap(Box::new(move |_ev: web_sys::ErrorEvent| {
            q_err.borrow_mut().push_back(WsMsg::Closed);
        }) as Box<dyn FnMut(web_sys::ErrorEvent)>);
        ws.set_onerror(Some(onerror.as_ref().unchecked_ref()));

        let mut rt = WebRt {
            ws,
            rx: queue,
            ready: false,
            subscribed: false,
            _onopen: onopen,
            _onmessage: onmessage,
            _onclose: onclose,
            _onerror: onerror,
        };

        // Wait up to 8s for relay + SignalR subscription.
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            let mut closed = false;
            while let Some(m) = rt.rx.borrow_mut().pop_front() {
                match m {
                    WsMsg::Ready => rt.ready = true,
                    WsMsg::Text(s) => {
                        let b = api::parse_signalr_text_frame(&s);
                        if b.subscribed {
                            rt.subscribed = true;
                        }
                        if b.ping {
                            let _ = rt.send_text("{\"type\":6}\u{1e}");
                        }
                    }
                    WsMsg::Closed => closed = true,
                }
            }
            if closed {
                return Err("Realtime relay closed during connect".into());
            }
            if rt.subscribed || (rt.ready && Instant::now() + Duration::from_secs(4) > deadline) {
                return Ok(rt);
            }
            rustudio_account::web::web_http::sleep_ms(60).await;
        }
        if rt.ready {
            Ok(rt)
        } else {
            rt.close();
            Err("Timed out connecting to Roblox Realtime relay".into())
        }
    }

    let mut rt: Option<WebRt> = None;
    let mut last_connect_attempt: Option<Instant> = None;
    let mut last_keepalive = Instant::now();
    let mut prompt_cache: HashMap<AssistantMode, String> = HashMap::new();
    let mut active_streams: HashMap<String, SequenceBuffer> = HashMap::new();
    let mut vision_streams: HashMap<String, VisionSubagentStream> = HashMap::new();

    if let Ok(q) = api::fetch_quota_summary_async(&session, api::ASSISTANT_QUOTA_PRODUCT).await {
        notify(WorkerEvt::Quota(q));
    }

    loop {
        if rt.is_none()
            && last_connect_attempt.map_or(true, |t| t.elapsed() >= Duration::from_secs(5))
        {
            last_connect_attempt = Some(Instant::now());
            notify(WorkerEvt::ConnState(ConnState::Connecting));
            match connect_web_rt(&session).await {
                Ok(conn) => {
                    notify(WorkerEvt::ConnState(ConnState::Connected));
                    rt = Some(conn);
                    last_keepalive = Instant::now();
                }
                Err(e) => {
                    notify(WorkerEvt::ConnState(ConnState::Error(e)));
                }
            }
        }

        loop {
            match cmd_rx.try_recv() {
                Ok(WorkerCmd::Shutdown) | Err(mpsc::TryRecvError::Disconnected) => {
                    if let Some(conn) = rt.take() {
                        conn.close();
                    }
                    return;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Ok(WorkerCmd::FetchQuota) => {
                    if let Ok(q) =
                        api::fetch_quota_summary_async(&session, api::ASSISTANT_QUOTA_PRODUCT).await
                    {
                        notify(WorkerEvt::Quota(q));
                    }
                }
                Ok(WorkerCmd::CancelTurn { request_id }) => {
                    active_streams.remove(&request_id);
                }
                Ok(WorkerCmd::SendTurn {
                    request_id,
                    thread_id,
                    message_id,
                    mode,
                    first_message,
                    use_agentic_mode,
                    place_id,
                    universe_id,
                    messages,
                    tools: tool_defs,
                }) => {
                    if rt.is_none() {
                        match connect_web_rt(&session).await {
                            Ok(conn) => {
                                notify(WorkerEvt::ConnState(ConnState::Connected));
                                rt = Some(conn);
                                last_keepalive = Instant::now();
                            }
                            Err(e) => {
                                notify(WorkerEvt::TurnSendError {
                                    request_id,
                                    message: e,
                                });
                                continue;
                            }
                        }
                    }

                    let system = if let Some(cached) = prompt_cache.get(&mode) {
                        cached.clone()
                    } else {
                        let sp_req = SystemPromptRequest {
                            model: "auto".into(),
                            assistant_mode: mode.as_str().into(),
                            is_debug_mode: false,
                            tools: tool_defs.clone(),
                        };
                        match api::fetch_system_prompt_async(&session, &sp_req).await {
                            Ok(p) => {
                                prompt_cache.insert(mode, p.clone());
                                p
                            }
                            Err(_) => String::new(),
                        }
                    };

                    active_streams.insert(request_id.clone(), SequenceBuffer::new());
                    let req = CreateConversationRequest {
                        thread_id,
                        message_id,
                        request_id: request_id.clone(),
                        conversation: ConversationPayload {
                            system,
                            llm_config: LlmConfig::default(),
                            messages,
                            tools: tool_defs,
                        },
                        first_message,
                        use_agentic_mode,
                        assistant_mode: mode.as_str().into(),
                        new_quota_checking: Some(true),
                        place_id,
                        universe_id,
                    };
                    if let Err(e) = api::send_conversation_async(&session, &req).await {
                        active_streams.remove(&request_id);
                        notify(WorkerEvt::TurnSendError {
                            request_id,
                            message: e.to_string(),
                        });
                    }
                }
                Ok(WorkerCmd::SearchAsset {
                    tool_call_id,
                    query,
                    asset_type,
                    limit,
                }) => {
                    let result =
                        tools::run_bg_asset_search_async(&session, &query, &asset_type, limit).await;
                    notify(WorkerEvt::AssetSearchDone {
                        tool_call_id,
                        result,
                    });
                }
                Ok(WorkerCmd::DownloadAsset {
                    tool_call_id,
                    asset_id,
                    asset_name,
                    asset_type,
                    parent_path,
                }) => {
                    let result = session
                        .download_asset_async(asset_id, None)
                        .await
                        .map_err(|e| format!("Failed to download asset {asset_id}: {e}"));
                    notify(WorkerEvt::AssetDownloadDone {
                        tool_call_id,
                        asset_id,
                        asset_name,
                        asset_type,
                        parent_path,
                        result,
                    });
                }
                Ok(WorkerCmd::AnalyzeScreenshot {
                    tool_call_id,
                    mime_type,
                    data_b64,
                    dimensions,
                    user_question,
                }) => {
                    if rt.is_none() {
                        match connect_web_rt(&session).await {
                            Ok(conn) => {
                                notify(WorkerEvt::ConnState(ConnState::Connected));
                                rt = Some(conn);
                                last_keepalive = Instant::now();
                            }
                            Err(e) => {
                                notify(WorkerEvt::VisionAnalysisDone {
                                    tool_call_id,
                                    dimensions,
                                    result: Err(e),
                                });
                                continue;
                            }
                        }
                    }

                    let (send_mime, send_b64) =
                        transcode_screenshot_to_jpeg(&data_b64).unwrap_or((mime_type, data_b64));
                    let ts = now_ms();
                    let req_id = format!("rs-vis-{ts}");
                    let mut user_prompt = String::from(
                        "Describe concisely and accurately what is shown in this Roblox Studio 3D viewport screenshot, including exact colors, materials, lighting, visible 3D objects, and any 2D UI. Only describe what is genuinely visible in the image.",
                    );
                    if !user_question.trim().is_empty() {
                        user_prompt.push_str("\n\n");
                        user_prompt.push_str(user_question.trim());
                    }
                    let build_req = |model: &str| CreateConversationRequest {
                        thread_id: format!("rs-vis-thread-{ts}"),
                        message_id: format!("rs-vis-msg-{ts}"),
                        request_id: req_id.clone(),
                        conversation: ConversationPayload {
                            system: "You are a specialized datamodel viewport Screen Capture and Analysis subagent for Roblox Studio Assistant.\n- Your job is to accurately describe what is shown in the captured viewport image and answer any visual questions about it.\n- Be concrete and precise about colors, shapes, positions, lighting, and UI.\n- Only talk about the datamodel viewport (3D content and 2D UIs); ignore anything outside it.\n- Never guess or invent details that are not clearly visible in the image.".into(),
                            llm_config: LlmConfig {
                                model: model.to_string(),
                                thinking_mode: None,
                                max_tokens: Some(1024),
                                ..Default::default()
                            },
                            messages: vec![ApiMessage {
                                role: "user".into(),
                                content: vec![
                                    ContentBlock::Image {
                                        mime_type: send_mime.clone(),
                                        data: send_b64.clone(),
                                    },
                                    ContentBlock::Text {
                                        text: user_prompt.clone(),
                                    },
                                ],
                            }],
                            tools: Vec::new(),
                        },
                        first_message: true,
                        use_agentic_mode: false,
                        assistant_mode: AssistantMode::Agent.as_str().into(),
                        new_quota_checking: Some(true),
                        place_id: None,
                        universe_id: None,
                    };

                    let send_res = match api::send_subagent_conversation_async(
                        &session,
                        &build_req(api::VISION_SUBAGENT_MODEL),
                    )
                    .await
                    {
                        Ok(()) => Ok(()),
                        Err(_) => {
                            api::send_subagent_conversation_async(
                                &session,
                                &build_req(api::VISION_SUBAGENT_FALLBACK_MODEL),
                            )
                            .await
                        }
                    };
                    match send_res {
                        Ok(()) => {
                            vision_streams.insert(
                                req_id,
                                VisionSubagentStream {
                                    tool_call_id,
                                    dimensions,
                                    seq: SequenceBuffer::new(),
                                    text: String::new(),
                                },
                            );
                        }
                        Err(e) => {
                            notify(WorkerEvt::VisionAnalysisDone {
                                tool_call_id,
                                dimensions,
                                result: Err(e.to_string()),
                            });
                        }
                    }
                }
            }
        }

        if let Some(conn) = rt.as_mut() {
            if last_keepalive.elapsed() >= Duration::from_secs(15) {
                last_keepalive = Instant::now();
                if !conn.send_text("{\"type\":6}\u{1e}") {
                    conn.close();
                    rt = None;
                    notify(WorkerEvt::ConnState(ConnState::Disconnected));
                    continue;
                }
            }
            let drained: Vec<WsMsg> = conn.rx.borrow_mut().drain(..).collect();
            let mut disconnected = false;
            for msg in drained {
                match msg {
                    WsMsg::Ready => conn.ready = true,
                    WsMsg::Closed => disconnected = true,
                    WsMsg::Text(raw) => {
                        let batch = api::parse_signalr_text_frame(&raw);
                        if batch.subscribed {
                            conn.subscribed = true;
                        }
                        if batch.ping {
                            let _ = conn.send_text("{\"type\":6}\u{1e}");
                        }
                        for env in batch.envelopes {
                            let mut finished = false;
                            if let Some(buf) = active_streams.get_mut(&env.request_id) {
                                for ev in buf.push(env.sequence_number, env.event) {
                                    if ev.is_terminal() {
                                        finished = true;
                                    }
                                    notify(WorkerEvt::Stream {
                                        request_id: env.request_id.clone(),
                                        event: ev,
                                    });
                                }
                                if finished {
                                    active_streams.remove(&env.request_id);
                                }
                            } else if let Some(vs) = vision_streams.get_mut(&env.request_id) {
                                let mut vision_done: Option<Result<String, String>> = None;
                                for ev in vs.seq.push(env.sequence_number, env.event) {
                                    match ev {
                                        StreamEvent::TextDelta { text, .. } => {
                                            vs.text.push_str(&text)
                                        }
                                        StreamEvent::MessageStop => {
                                            let trimmed = vs.text.trim().to_string();
                                            vision_done = Some(if trimmed.is_empty() {
                                                Err("Vision subagent returned an empty description."
                                                    .into())
                                            } else {
                                                Ok(trimmed)
                                            });
                                        }
                                        StreamEvent::Error { code, message } => {
                                            vision_done = Some(Err(format!("{code}: {message}")));
                                        }
                                        _ => {}
                                    }
                                }
                                if let Some(result) = vision_done {
                                    if let Some(done_vs) = vision_streams.remove(&env.request_id) {
                                        notify(WorkerEvt::VisionAnalysisDone {
                                            tool_call_id: done_vs.tool_call_id,
                                            dimensions: done_vs.dimensions,
                                            result,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if disconnected {
                conn.close();
                rt = None;
                notify(WorkerEvt::ConnState(ConnState::Disconnected));
            }
        }

        // Poll gap recovery on active streams.
        let mut finished_ids = Vec::new();
        for (req_id, buf) in &mut active_streams {
            for ev in buf.poll_gap_recovery() {
                if ev.is_terminal() {
                    finished_ids.push(req_id.clone());
                }
                notify(WorkerEvt::Stream {
                    request_id: req_id.clone(),
                    event: ev,
                });
            }
        }
        for id in finished_ids {
            active_streams.remove(&id);
        }

        let mut finished_vision_ids = Vec::new();
        for (req_id, vs) in &mut vision_streams {
            for ev in vs.seq.poll_gap_recovery() {
                match ev {
                    StreamEvent::TextDelta { text, .. } => vs.text.push_str(&text),
                    StreamEvent::MessageStop => {
                        let trimmed = vs.text.trim().to_string();
                        finished_vision_ids.push((
                            req_id.clone(),
                            if trimmed.is_empty() {
                                Err("Vision subagent returned an empty description.".into())
                            } else {
                                Ok(trimmed)
                            },
                        ));
                    }
                    StreamEvent::Error { code, message } => {
                        finished_vision_ids.push((req_id.clone(), Err(format!("{code}: {message}"))));
                    }
                    _ => {}
                }
            }
        }
        for (req_id, result) in finished_vision_ids {
            if let Some(done_vs) = vision_streams.remove(&req_id) {
                notify(WorkerEvt::VisionAnalysisDone {
                    tool_call_id: done_vs.tool_call_id,
                    dimensions: done_vs.dimensions,
                    result,
                });
            }
        }

        rustudio_account::web::web_http::sleep_ms(40).await;
    }
}

/// Decodes a base64 PNG/image screenshot, downscales to at most 1280px wide, and
/// re-encodes as quality-85 JPEG base64 so vision subagent uploads stay tiny (~60–100 KB) and fast.
fn transcode_screenshot_to_jpeg(b64: &str) -> Option<(String, String)> {
    let raw = base64_decode(b64)?;
    let img = image::load_from_memory(&raw).ok()?;
    let (w, h) = (img.width(), img.height());
    let rgb = if w > 1280 {
        let new_h = ((h as f64 * 1280.0) / w as f64).round().max(1.0) as u32;
        img.resize_exact(1280, new_h, image::imageops::FilterType::Triangle)
            .to_rgb8()
    } else {
        img.to_rgb8()
    };
    let mut out = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85);
    enc.encode_image(&rgb).ok()?;
    Some(("image/jpeg".to_string(), base64_encode(&out)))
}

fn base64_encode(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18 & 63) as usize] as char);
        out.push(T[(n >> 12 & 63) as usize] as char);
        out.push(if c.len() > 1 { T[(n >> 6 & 63) as usize] as char } else { '=' });
        out.push(if c.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for b in s.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return None,
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

fn summarize_tool_content(content: &[J]) -> String {
    let mut parts = Vec::new();
    let mut has_image = false;
    for block in content {
        match block.get("type").and_then(|v| v.as_str()) {
            Some("text") => {
                if let Some(t) = block.get("text").and_then(|v| v.as_str()) {
                    if !t.trim().is_empty() {
                        parts.push(t.to_string());
                    }
                }
            }
            Some("image") => {
                has_image = true;
            }
            _ => {}
        }
    }
    if has_image && parts.is_empty() {
        parts.push("Captured viewport screenshot.".into());
    }
    let joined = parts.join("\n");
    if joined.len() > 2400 {
        let end = joined.floor_char_boundary(2400);
        format!("{}… ({} chars)", &joined[..end], joined.len())
    } else {
        joined
    }
}

fn make_thread_title(prompt: &str) -> String {
    let first_line = prompt.lines().next().unwrap_or(prompt).trim();
    let mut title: String = first_line.chars().take(42).collect();
    if first_line.chars().count() > 42 {
        title.push('…');
    }
    if title.is_empty() {
        "New chat".into()
    } else {
        title
    }
}

/// Sanitizes a single tool result block before sending it back to an LLM API:
/// strips raw `image` blocks unless `keep_img` is true, drops empty text blocks
/// (which upstream Anthropic/Roblox rejects with HTTP 400), drops unrecognized
/// block types, and truncates oversized text payloads safely on a UTF-8 boundary.
fn sanitize_tool_result_block(b: &J, keep_img: bool) -> Option<J> {
    match b.get("type").and_then(|v| v.as_str()) {
        Some("image") if keep_img => {
            let data = b.get("data").and_then(|v| v.as_str()).filter(|s| !s.is_empty())?;
            let mime = b.get("mimeType").and_then(|v| v.as_str()).unwrap_or("image/png");
            Some(json!({ "type": "image", "mimeType": mime, "data": data }))
        }
        Some("text") => {
            let text = b.get("text").and_then(|v| v.as_str())?;
            if text.is_empty() {
                return None;
            }
            if text.len() > MAX_TOOL_RESULT_CHARS {
                let end = text.floor_char_boundary(MAX_TOOL_RESULT_CHARS);
                let omitted = text.len() - end;
                Some(json!({
                    "type": "text",
                    "text": format!("{}\n… [truncated {omitted} chars]", &text[..end])
                }))
            } else {
                Some(json!({ "type": "text", "text": text }))
            }
        }
        _ => None,
    }
}

/// Returns true when a stream error is likely a transient upstream failure
/// (e.g. Roblox's `api_status_error`, provider 5xx/529 overload) that is safe
/// to automatically retry after a brief backoff.
fn is_retryable_stream_error(code: &str, message: &str) -> bool {
    let code_lc = code.to_ascii_lowercase();
    let msg_lc = message.to_ascii_lowercase();

    // Never auto-retry auth, quota, billing, safety, or explicit client-side 400 errors.
    if msg_lc.contains("quota")
        || msg_lc.contains("credit")
        || msg_lc.contains("unauthorized")
        || msg_lc.contains("forbidden")
        || msg_lc.contains("api key")
        || msg_lc.contains("http 400")
        || msg_lc.contains("http 401")
        || msg_lc.contains("http 403")
        || msg_lc.contains("invalid_request")
        || msg_lc.contains("content policy")
        || msg_lc.contains("safety")
    {
        return false;
    }

    matches!(
        code_lc.as_str(),
        "api_status_error"
            | "overloaded_error"
            | "internal_error"
            | "server_error"
            | "api_error"
            | "rate_limit_error"
            | "unavailable"
    ) || msg_lc.contains("http 5")
        || msg_lc.contains("http 429")
        || msg_lc.contains("overloaded")
        || msg_lc.contains("temporarily unavailable")
}

/// Cleans up an assistant message whose stream aborted with an error: drops any
/// half-streamed, never-executed tool calls so they don't spin forever or
/// poison subsequent turns, and removes the message entirely if nothing remains.
fn cleanup_failed_assistant_turn(thread: &mut Thread, msg_index: usize) {
    let Some(msg) = thread.messages.get_mut(msg_index) else {
        return;
    };
    if msg.role != "assistant" {
        return;
    }
    msg.tool_calls.retain(|tc| {
        matches!(
            tc.status,
            ToolCallStatus::Done | ToolCallStatus::Error | ToolCallStatus::Denied
        )
    });
    if msg.text.is_empty() && msg.thinking.is_empty() && msg.tool_calls.is_empty() {
        thread.messages.remove(msg_index);
    }
}

fn now_ms() -> u64 {
    #[cfg(not(target_arch = "wasm32"))]
    {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
    #[cfg(target_arch = "wasm32")]
    {
        js_sys::Date::now().max(0.0) as u64
    }
}

fn build_local_extractive_summary(
    prior_summary: Option<&str>,
    items: &[ApiMessage],
    focus: Option<&str>,
) -> String {
    let mut out = String::from("## Conversation Summary (Extractive)\n");
    if let Some(prior) = prior_summary.filter(|s| !s.trim().is_empty()) {
        out.push_str("\n### Prior Context\n");
        let snippet: String = prior.chars().take(1500).collect();
        out.push_str(&snippet);
        out.push('\n');
    }
    if let Some(f) = focus.filter(|s| !s.trim().is_empty()) {
        out.push_str(&format!("\n### User Focus\n{}\n", f.trim()));
    }
    out.push_str("\n### User Requests & Key Outcomes\n");
    let formatted = compaction::format_messages_for_summary(items);
    let mut kept = 0usize;
    for line in formatted.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let max_chars = 280;
        let snippet: String = trimmed.chars().take(max_chars).collect();
        let ellipsis = if trimmed.chars().count() > max_chars {
            "..."
        } else {
            ""
        };
        out.push_str(&format!("- {snippet}{ellipsis}\n"));
        kept += 1;
        if kept >= 28 {
            break;
        }
    }
    out
}

fn combine_compaction_history(prior: Option<&str>, history_text: &str) -> String {
    match prior.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => format!(
            "### Prior Compacted Context\n{p}\n\n### New Conversation Segment to Compact\n{history_text}"
        ),
        None => history_text.to_string(),
    }
}

fn find_safe_api_split(slice: &[ApiMessage]) -> usize {
    let mid = slice.len() / 2;
    for offset in 0..slice.len() {
        let right = mid + offset;
        if right < slice.len() && right > 0 && !compaction::is_tool_result_carrier_api(&slice[right])
        {
            return right;
        }
        if mid > offset {
            let left = mid - offset;
            if left > 0 && !compaction::is_tool_result_carrier_api(&slice[left]) {
                return left;
            }
        }
    }
    mid.max(1)
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
fn run_compaction_task_native(
    byok_target: Option<(providers::CustomProviderConfig, String)>,
    system_prompt: String,
    prior_summary: Option<String>,
    items: Vec<ApiMessage>,
    focus: Option<String>,
    last_compacted_msg_id: String,
    compacted_count: usize,
    model_id: String,
    tokens_before: u32,
    chunk_budget: u32,
    created_ms: u64,
    cancel: Arc<AtomicBool>,
    tx: mpsc::Sender<CompactionEvt>,
    ctx_opt: Option<egui::Context>,
) {
    let notify = |ev: CompactionEvt| {
        let _ = tx.send(ev);
        if let Some(c) = &ctx_opt {
            c.request_repaint();
        }
    };

    if cancel.load(Ordering::Relaxed) {
        notify(CompactionEvt::Canceled);
        return;
    }

    let make_marker = |summary: String| {
        let tokens_after = compaction::estimate_api_messages_tokens(
            &[ApiMessage {
                role: "user".into(),
                content: vec![ContentBlock::Text {
                    text: compaction::compact_summary_wrapped_text(&summary),
                }],
            }],
            false,
        );
        compaction::CompactMarker {
            id: format!("cmp-{created_ms}"),
            summary,
            last_compacted_msg_id: last_compacted_msg_id.clone(),
            compacted_count,
            created_ms,
            model_id: model_id.clone(),
            tokens_before,
            tokens_after,
        }
    };

    let Some((ref provider_cfg, ref active_model_id)) = byok_target else {
        let summary = build_local_extractive_summary(
            prior_summary.as_deref(),
            &items,
            focus.as_deref(),
        );
        notify(CompactionEvt::Completed(make_marker(summary)));
        return;
    };

    #[allow(clippy::too_many_arguments)]
    fn summarize_recursive(
        provider_cfg: &providers::CustomProviderConfig,
        model_id: &str,
        system_prompt: &str,
        prior: Option<&str>,
        slice: &[ApiMessage],
        focus: Option<&str>,
        chunk_budget: u32,
        depth: u8,
        cancel: &Arc<AtomicBool>,
        notify: &dyn Fn(CompactionEvt),
    ) -> Result<String, String> {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let est_tokens = compaction::estimate_api_messages_tokens(slice, false)
            .saturating_add(compaction::estimate_wire_tokens(prior.unwrap_or_default()));
        if depth < 3 && slice.len() >= 4 && est_tokens > chunk_budget.max(4_000) {
            let mid = find_safe_api_split(slice);
            notify(CompactionEvt::Progress(format!(
                "Splitting large history chunk (depth {})...",
                depth + 1
            )));
            let first = summarize_recursive(
                provider_cfg,
                model_id,
                system_prompt,
                prior,
                &slice[..mid],
                focus,
                chunk_budget,
                depth + 1,
                cancel,
                notify,
            )?;
            return summarize_recursive(
                provider_cfg,
                model_id,
                system_prompt,
                Some(&first),
                &slice[mid..],
                focus,
                chunk_budget,
                depth + 1,
                cancel,
                notify,
            );
        }

        let history_text = compaction::format_messages_for_summary(slice);
        let combined = combine_compaction_history(prior, &history_text);
        let prompt = compaction::build_compaction_user_message(&combined, focus);
        let resp_msgs = vec![responses::ResponsesInputMessage {
            role: "user".into(),
            content: vec![ContentBlock::Text { text: prompt }],
            reasoning_echo: None,
        }];
        let mut summary_text = String::new();
        let mut stream_err: Option<String> = None;

        let res = byok::stream_turn_native_v2(
            provider_cfg,
            model_id,
            system_prompt,
            &resp_msgs,
            &[],
            ThinkingLevel::Off,
            None,
            cancel,
            |ev| match ev {
                byok::TurnEvent::Stream(StreamEvent::TextDelta { text, .. }) => {
                    summary_text.push_str(&text);
                }
                byok::TurnEvent::Stream(StreamEvent::Error { code, message }) => {
                    stream_err = Some(format!("{code}: {message}"));
                }
                _ => {}
            },
        );

        let outcome = match (res, stream_err) {
            (_, Some(e)) => Err(e),
            (Err(e), _) => Err(e),
            (Ok(()), None) => {
                let trimmed = summary_text.trim().to_string();
                if trimmed.is_empty() {
                    Err("Model returned an empty compaction summary.".into())
                } else {
                    Ok(trimmed)
                }
            }
        };

        match outcome {
            Ok(ok) => Ok(ok),
            Err(err) if depth < 3 && slice.len() >= 4 && compaction::is_context_overflow(&err) => {
                let mid = find_safe_api_split(slice);
                notify(CompactionEvt::Progress(format!(
                    "Context overflow during compaction — splitting chunk (depth {})...",
                    depth + 1
                )));
                let first = summarize_recursive(
                    provider_cfg,
                    model_id,
                    system_prompt,
                    prior,
                    &slice[..mid],
                    focus,
                    chunk_budget,
                    depth + 1,
                    cancel,
                    notify,
                )?;
                summarize_recursive(
                    provider_cfg,
                    model_id,
                    system_prompt,
                    Some(&first),
                    &slice[mid..],
                    focus,
                    chunk_budget,
                    depth + 1,
                    cancel,
                    notify,
                )
            }
            Err(err) => Err(err),
        }
    }

    notify(CompactionEvt::Progress(
        "Generating conversation summary...".into(),
    ));
    match summarize_recursive(
        provider_cfg,
        active_model_id,
        &system_prompt,
        prior_summary.as_deref(),
        &items,
        focus.as_deref(),
        chunk_budget,
        0,
        &cancel,
        &notify,
    ) {
        Ok(summary) => {
            if cancel.load(Ordering::Relaxed) {
                notify(CompactionEvt::Canceled);
                return;
            }
            notify(CompactionEvt::Completed(make_marker(summary)));
        }
        Err(err) if err == "cancelled" || cancel.load(Ordering::Relaxed) => {
            notify(CompactionEvt::Canceled);
        }
        Err(err) => {
            notify(CompactionEvt::Failed(err));
        }
    }
}

#[cfg(target_arch = "wasm32")]
#[allow(clippy::too_many_arguments)]
fn run_compaction_task_web(
    byok_target: Option<(providers::CustomProviderConfig, String)>,
    system_prompt: String,
    prior_summary: Option<String>,
    items: Vec<ApiMessage>,
    focus: Option<String>,
    last_compacted_msg_id: String,
    compacted_count: usize,
    model_id: String,
    tokens_before: u32,
    _chunk_budget: u32,
    created_ms: u64,
    cancel: Arc<AtomicBool>,
    tx: mpsc::Sender<CompactionEvt>,
    ctx_opt: Option<egui::Context>,
) {
    wasm_bindgen_futures::spawn_local(async move {
        let notify = |ev: CompactionEvt| {
            let _ = tx.send(ev);
            if let Some(c) = &ctx_opt {
                c.request_repaint();
            }
        };
        if cancel.load(Ordering::Relaxed) {
            notify(CompactionEvt::Canceled);
            return;
        }
        let make_marker = |summary: String| {
            let tokens_after = compaction::estimate_api_messages_tokens(
                &[ApiMessage {
                    role: "user".into(),
                    content: vec![ContentBlock::Text {
                        text: compaction::compact_summary_wrapped_text(&summary),
                    }],
                }],
                false,
            );
            compaction::CompactMarker {
                id: format!("cmp-{created_ms}"),
                summary,
                last_compacted_msg_id: last_compacted_msg_id.clone(),
                compacted_count,
                created_ms,
                model_id: model_id.clone(),
                tokens_before,
                tokens_after,
            }
        };

        let Some((ref provider_cfg, ref active_model_id)) = byok_target else {
            let summary = build_local_extractive_summary(
                prior_summary.as_deref(),
                &items,
                focus.as_deref(),
            );
            notify(CompactionEvt::Completed(make_marker(summary)));
            return;
        };

        notify(CompactionEvt::Progress(
            "Generating conversation summary...".into(),
        ));
        let history_text = compaction::format_messages_for_summary(&items);
        let combined = combine_compaction_history(prior_summary.as_deref(), &history_text);
        let prompt = compaction::build_compaction_user_message(&combined, focus.as_deref());
        let resp_msgs = vec![responses::ResponsesInputMessage {
            role: "user".into(),
            content: vec![ContentBlock::Text { text: prompt }],
            reasoning_echo: None,
        }];
        let mut summary_text = String::new();
        let mut stream_err: Option<String> = None;

        let res = byok::stream_turn_web_v2(
            provider_cfg,
            active_model_id,
            &system_prompt,
            &resp_msgs,
            &[],
            ThinkingLevel::Off,
            None,
            &cancel,
            |ev| match ev {
                byok::TurnEvent::Stream(StreamEvent::TextDelta { text, .. }) => {
                    summary_text.push_str(&text);
                }
                byok::TurnEvent::Stream(StreamEvent::Error { code, message }) => {
                    stream_err = Some(format!("{code}: {message}"));
                }
                _ => {}
            },
        )
        .await;

        if cancel.load(Ordering::Relaxed) {
            notify(CompactionEvt::Canceled);
            return;
        }
        match (res, stream_err) {
            (_, Some(e)) | (Err(e), _) => notify(CompactionEvt::Failed(e)),
            (Ok(()), None) => {
                let trimmed = summary_text.trim().to_string();
                if trimmed.is_empty() {
                    notify(CompactionEvt::Failed(
                        "Model returned an empty compaction summary.".into(),
                    ));
                } else {
                    notify(CompactionEvt::Completed(make_marker(trimmed)));
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_converts_assistant_tool_calls_to_api_messages() {
        let mut t = Thread::new(AssistantMode::Agent);
        t.messages.push(ChatMessage {
            id: "u1".into(),
            role: "user".into(),
            text: "Inspect Workspace".into(),
            thinking: String::new(),
            thinking_signature: None,
            thinking_blocks: Vec::new(),
            tool_calls: Vec::new(),
            model_name: None,
            context_note: Some("<system-reminder>Edit</system-reminder>".into()),
            thinking_expanded: false,
            reasoning_echo: None,
        });
        t.messages.push(ChatMessage {
            id: "a1".into(),
            role: "assistant".into(),
            text: String::new(),
            thinking: "Checking workspace".into(),
            thinking_signature: Some("sig-1".into()),
            thinking_blocks: Vec::new(),
            tool_calls: vec![ToolCallRecord {
                id: "call_1".into(),
                name: "search_game_tree".into(),
                input: json!({ "path": "Workspace" }),
                thought_signature: Some("tsig-1".into()),
                status: ToolCallStatus::Done,
                output_preview: "[]".into(),
                result_content: vec![json!({ "type": "text", "text": "[]" })],
                is_error: false,
                expanded: false,
            }],
            model_name: Some("Assistant/test".into()),
            context_note: None,
            thinking_expanded: false,
            reasoning_echo: None,
        });

        let api_msgs = t.to_api_messages(false);
        assert_eq!(api_msgs.len(), 3);
        assert_eq!(api_msgs[0].role, "user");
        assert_eq!(api_msgs[1].role, "assistant");
        assert_eq!(api_msgs[1].content.len(), 2); // Thinking + ToolUse
        assert_eq!(api_msgs[2].role, "user");
        assert!(matches!(
            &api_msgs[2].content[0],
            ContentBlock::ToolResult { id, name, is_error: Some(false), .. }
            if id == "call_1" && name == "search_game_tree"
        ));
    }

    #[test]
    fn tool_definitions_hide_mutating_tools_in_plan_mode() {
        let agent = tools::tool_definitions(false);
        let plan = tools::tool_definitions(true);
        assert!(agent.iter().any(|t| t.name == "multi_edit"));
        assert!(agent.iter().any(|t| t.name == "execute_luau"));
        assert!(!plan.iter().any(|t| t.name == "multi_edit"));
        assert!(!plan.iter().any(|t| t.name == "execute_luau"));
        assert!(plan.iter().any(|t| t.name == "finalize_plan"));
    }

    #[test]
    fn to_api_messages_strips_raw_image_blocks_from_tool_results() {
        let mut t = Thread::new(AssistantMode::Agent);
        t.messages.push(ChatMessage {
            id: "a1".into(),
            role: "assistant".into(),
            text: String::new(),
            thinking: String::new(),
            thinking_signature: None,
            thinking_blocks: Vec::new(),
            tool_calls: vec![ToolCallRecord {
                id: "call_img".into(),
                name: "screen_capture".into(),
                input: json!({}),
                thought_signature: None,
                status: ToolCallStatus::Done,
                output_preview: "Bright red baseplate".into(),
                result_content: vec![
                    json!({ "type": "image", "mimeType": "image/png", "data": "AAAA" }),
                    json!({ "type": "text", "text": "Viewport screenshot: bright red baseplate" }),
                ],
                is_error: false,
                expanded: false,
            }],
            model_name: None,
            context_note: None,
            thinking_expanded: false,
            reasoning_echo: None,
        });
        let msgs = t.to_api_messages(false);
        assert_eq!(msgs.len(), 2);
        match &msgs[1].content[0] {
            ContentBlock::ToolResult { content, .. } => {
                assert_eq!(content.len(), 1);
                assert_eq!(content[0]["type"], "text");
                assert_eq!(content[0]["text"], "Viewport screenshot: bright red baseplate");
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
        // BYOK mode preserves the latest screenshot image block for native vision models.
        let byok_msgs = t.to_api_messages(true);
        match &byok_msgs[1].content[0] {
            ContentBlock::ToolResult { content, .. } => {
                assert_eq!(content.len(), 2);
                assert_eq!(content[0]["type"], "image");
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[test]
    fn transcode_screenshot_to_jpeg_roundtrips_valid_png() {
        let red_png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAIAAAACACAIAAABMXPacAAABLUlEQVR4nO3TMREAMAwDsST8ObcwtLwIePjzvol0dD0F0HoAVgCsAFgBsAJgBcAKgBUAKwBWAKwAWAGwAmAFwAqAFQArAFYArABYAbACYAXACoAVACsAVgCsAFgBsAJgBcAKgBUAKwBWAKwAWAGwAmAFwAqAFQArAFYArABYAbACYAXACoAVACsAVgCsAFgBsAJgBcAKgBUAKwBWAKwAWAGwAmAFwAqAFQArAFYArABYAbACYAXACoAVACsAVgCsAFgBsAJgBcAKgBUAKwBWAKwAWAGwAmAFwAqAFQArAFYArABYAbACYAXACoAVACsAVgCsAFgBsAJgBcAKgBUAKwBWAKwAWAGwAmAFwAqAFQArAFYArABYAbACYAXACoAVACsAVgCsAFgBsAKM9QHP4QH/xCXf5QAAAABJRU5ErkJggg==";
        let (mime, jpg_b64) = transcode_screenshot_to_jpeg(red_png_b64).expect("transcode failed");
        assert_eq!(mime, "image/jpeg");
        let bytes = base64_decode(&jpg_b64).expect("decode failed");
        assert!(bytes.starts_with(&[0xFF, 0xD8, 0xFF]));
    }

    #[test]
    fn failed_stream_cleanup_and_to_api_messages_never_poison_thread() {
        let mut t = Thread::new(AssistantMode::Agent);
        t.messages.push(ChatMessage {
            id: "u1".into(),
            role: "user".into(),
            text: "make me a sword".into(),
            thinking: String::new(),
            thinking_signature: None,
            thinking_blocks: Vec::new(),
            tool_calls: Vec::new(),
            model_name: None,
            context_note: None,
            thinking_expanded: false,
            reasoning_echo: None,
        });
        // Simulated mid-stream `api_status_error`: unsigned thinking + partial text
        // + half-streamed `ask_questions` still in `Running`.
        t.messages.push(ChatMessage {
            id: "a1".into(),
            role: "assistant".into(),
            text: "I want to make sure I fix the right thing.".into(),
            thinking: "partial thought without signature".into(),
            thinking_signature: None,
            thinking_blocks: Vec::new(),
            tool_calls: vec![ToolCallRecord {
                id: "call_q".into(),
                name: "ask_questions".into(),
                input: json!({}),
                thought_signature: None,
                status: ToolCallStatus::Running,
                output_preview: String::new(),
                result_content: Vec::new(),
                is_error: false,
                expanded: false,
            }],
            model_name: Some("Assistant/test".into()),
            context_note: None,
            thinking_expanded: false,
            reasoning_echo: None,
        });

        // Even before cleanup, to_api_messages must strip unsigned Thinking and
        // dangling Running ToolUse blocks so upstream API never gets HTTP 400.
        let before = t.to_api_messages(false);
        assert_eq!(before.len(), 2);
        assert_eq!(before[1].role, "assistant");
        assert_eq!(before[1].content.len(), 1);
        assert!(matches!(&before[1].content[0], ContentBlock::Text { .. }));

        // Cleanup removes the stuck spinning tool call while keeping streamed text.
        cleanup_failed_assistant_turn(&mut t, 1);
        assert_eq!(t.messages.len(), 2);
        assert!(t.messages[1].tool_calls.is_empty());

        // An assistant turn with ONLY a half-streamed tool call is popped completely,
        // and a follow-up user message merges cleanly rather than creating invalid history.
        t.messages.push(ChatMessage {
            id: "a2".into(),
            role: "assistant".into(),
            text: String::new(),
            thinking: String::new(),
            thinking_signature: None,
            thinking_blocks: Vec::new(),
            tool_calls: vec![ToolCallRecord {
                id: "call_q2".into(),
                name: "ask_questions".into(),
                input: json!({}),
                thought_signature: None,
                status: ToolCallStatus::Running,
                output_preview: String::new(),
                result_content: Vec::new(),
                is_error: false,
                expanded: false,
            }],
            model_name: None,
            context_note: None,
            thinking_expanded: false,
            reasoning_echo: None,
        });
        cleanup_failed_assistant_turn(&mut t, 2);
        assert_eq!(t.messages.len(), 2);
    }

    #[test]
    fn to_api_messages_preserves_multi_thinking_blocks_and_sanitizes_payloads() {
        let mut t = Thread::new(AssistantMode::Agent);
        t.messages.push(ChatMessage {
            id: "u1".into(),
            role: "user".into(),
            text: "check torso weld".into(),
            thinking: String::new(),
            thinking_signature: None,
            thinking_blocks: Vec::new(),
            tool_calls: Vec::new(),
            model_name: None,
            context_note: None,
            thinking_expanded: false,
            reasoning_echo: None,
        });
        t.messages.push(ChatMessage {
            id: "a1".into(),
            role: "assistant".into(),
            text: "Checking torso".into(),
            thinking: "thought one\n\nthought two".into(),
            thinking_signature: None,
            thinking_blocks: vec![
                ThinkingBlock {
                    thinking: "thought one".into(),
                    signature: Some("sig-1".into()),
                },
                ThinkingBlock {
                    thinking: "unsigned thought".into(),
                    signature: None,
                },
                ThinkingBlock {
                    thinking: "thought two".into(),
                    signature: Some("sig-2".into()),
                },
            ],
            tool_calls: vec![ToolCallRecord {
                id: "tc1".into(),
                name: "execute_luau".into(),
                input: json!("not-an-object"),
                thought_signature: None,
                status: ToolCallStatus::Done,
                output_preview: String::new(),
                result_content: vec![
                    json!({ "type": "text", "text": "" }),
                    json!({ "type": "text", "text": "x".repeat(MAX_TOOL_RESULT_CHARS + 500) }),
                ],
                is_error: false,
                expanded: false,
            }],
            model_name: None,
            context_note: None,
            thinking_expanded: false,
            reasoning_echo: None,
        });
        // Two consecutive assistant messages without a user turn in between must merge.
        t.messages.push(ChatMessage {
            id: "a2".into(),
            role: "assistant".into(),
            text: "Part 1".into(),
            thinking: String::new(),
            thinking_signature: None,
            thinking_blocks: Vec::new(),
            tool_calls: Vec::new(),
            model_name: None,
            context_note: None,
            thinking_expanded: false,
            reasoning_echo: None,
        });
        t.messages.push(ChatMessage {
            id: "a3".into(),
            role: "assistant".into(),
            text: "Part 2".into(),
            thinking: String::new(),
            thinking_signature: None,
            thinking_blocks: Vec::new(),
            tool_calls: Vec::new(),
            model_name: None,
            context_note: None,
            thinking_expanded: false,
            reasoning_echo: None,
        });

        let api = t.to_api_messages(false);
        assert_eq!(api.len(), 4); // user, assistant(a1), user(tool_result), assistant(a2+a3 merged)
        // a1 must contain 2 distinct signed Thinking blocks + Text + ToolUse with coerced object input
        assert_eq!(api[1].content.len(), 4);
        assert!(matches!(&api[1].content[0], ContentBlock::Thinking { thinking, signature } if thinking == "thought one" && signature == "sig-1"));
        assert!(matches!(&api[1].content[1], ContentBlock::Thinking { thinking, signature } if thinking == "thought two" && signature == "sig-2"));
        assert!(matches!(&api[1].content[3], ContentBlock::ToolUse { input, .. } if input.is_object()));
        // ToolResult must drop empty text block and truncate the oversized one.
        match &api[2].content[0] {
            ContentBlock::ToolResult { content, .. } => {
                assert_eq!(content.len(), 1);
                let txt = content[0]["text"].as_str().unwrap();
                assert!(txt.contains("truncated 500 chars"));
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
        // Consecutive assistant messages a2 + a3 merged into one assistant message.
        assert_eq!(api[3].role, "assistant");
        assert_eq!(api[3].content.len(), 2);
    }

    #[test]
    fn retryable_stream_error_classification() {
        assert!(is_retryable_stream_error("api_status_error", ""));
        assert!(is_retryable_stream_error("api_status_error", "HTTP 529"));
        assert!(is_retryable_stream_error("overloaded_error", "Overloaded"));
        assert!(!is_retryable_stream_error("api_status_error", "HTTP 400"));
        assert!(!is_retryable_stream_error("api_status_error", "Quota exceeded"));
        assert!(!is_retryable_stream_error("invalid_request_error", "bad input"));
    }

    #[test]
    fn summarize_tool_content_avoids_duplicate_screenshot_placeholder() {
        let with_note = vec![
            json!({ "type": "image", "mimeType": "image/jpeg", "data": "abc" }),
            json!({ "type": "text", "text": "Captured viewport screenshot (1620x749)." }),
        ];
        assert_eq!(
            summarize_tool_content(&with_note),
            "Captured viewport screenshot (1620x749)."
        );

        let image_only = vec![json!({ "type": "image", "mimeType": "image/jpeg", "data": "abc" })];
        assert_eq!(
            summarize_tool_content(&image_only),
            "Captured viewport screenshot."
        );
    }

    #[test]
    fn effective_messages_respect_compaction_markers_and_revert() {
        let mut t = Thread::new(AssistantMode::Agent);
        t.messages.push(ChatMessage {
            id: "u1".into(),
            role: "user".into(),
            text: "Build an obby game".into(),
            ..Default::default()
        });
        t.messages.push(ChatMessage {
            id: "a1".into(),
            role: "assistant".into(),
            text: "Created Stage 1".into(),
            ..Default::default()
        });
        t.messages.push(ChatMessage {
            id: "u2".into(),
            role: "user".into(),
            text: "Now add checkpoints".into(),
            ..Default::default()
        });
        t.messages.push(ChatMessage {
            id: "a2".into(),
            role: "assistant".into(),
            text: "Added checkpoint script".into(),
            ..Default::default()
        });

        t.compact_markers.push(compaction::CompactMarker {
            id: "cmp-1".into(),
            summary: "User wants an obby; Stage 1 built.".into(),
            last_compacted_msg_id: "a1".into(),
            compacted_count: 2,
            created_ms: 100,
            model_id: "gpt-6.1-sol".into(),
            tokens_before: 500,
            tokens_after: 120,
        });

        let api = t.effective_api_messages(true);
        // Consecutive user turns are merged: [summary + u2 (one user turn), a2].
        assert_eq!(api.len(), 2);
        assert!(matches!(
            &api[0].content[0],
            ContentBlock::Text { text } if text.contains("Stage 1 built")
        ));
        assert!(matches!(
            &api[0].content[1],
            ContentBlock::Text { text } if text == "Now add checkpoints"
        ));

        // Repeated compaction uses only the newest marker.
        t.messages.push(ChatMessage {
            id: "u3".into(),
            role: "user".into(),
            text: "Add coins".into(),
            ..Default::default()
        });
        t.compact_markers.push(compaction::CompactMarker {
            id: "cmp-2".into(),
            summary: "Stage 1 and checkpoints ready.".into(),
            last_compacted_msg_id: "a2".into(),
            compacted_count: 4,
            created_ms: 200,
            model_id: "gpt-6.1-sol".into(),
            tokens_before: 800,
            tokens_after: 140,
        });
        let api2 = t.effective_api_messages(true);
        assert_eq!(api2.len(), 1); // cmp-2 summary merged with u3

        // Reverting latest marker restores a2/u2 tail; popping both restores full original chat.
        t.compact_markers.pop();
        assert_eq!(t.effective_api_messages(true).len(), 3); // (cmp-1 + u2), a2, u3
        t.compact_markers.pop();
        assert_eq!(t.effective_api_messages(true).len(), 5); // all original messages intact
    }

    #[test]
    fn reasoning_echo_preserved_in_effective_responses_messages() {
        let mut t = Thread::new(AssistantMode::Agent);
        t.messages.push(ChatMessage {
            id: "u1".into(),
            role: "user".into(),
            text: "Inspect lighting".into(),
            ..Default::default()
        });
        t.messages.push(ChatMessage {
            id: "a1".into(),
            role: "assistant".into(),
            text: "Lighting checked.".into(),
            reasoning_echo: Some(responses::ReasoningEcho {
                provider_kind: responses::RESPONSES_PROVIDER_KIND.into(),
                model_id: "gpt-6.1-sol".into(),
                upstream_identity: Some("https://api.xingchiapi.com".into()),
                items: vec![responses::ReasoningEchoItem {
                    id: "rs_123".into(),
                    encrypted_content: Some("enc_blob".into()),
                    summary: vec!["Checked ShadowSoftness".into()],
                }],
            }),
            ..Default::default()
        });

        let resp_msgs = t.effective_responses_messages(true);
        assert!(resp_msgs.iter().any(|m| {
            m.reasoning_echo.as_ref().is_some_and(|echo| {
                echo.items.iter().any(|it| {
                    it.id == "rs_123" && it.encrypted_content.as_deref() == Some("enc_blob")
                })
            })
        }));
    }

    #[test]
    fn calibration_and_overflow_detection_update_model_ratio() {
        let mut cal = compaction::ModelCalibration::default();
        cal.record_dispatch("gpt-6.1-sol", 128_000, 10_000);
        cal.record_reported_usage("gpt-6.1-sol", 20_000);
        assert!(cal.ratio_for("gpt-6.1-sol") >= 1.9);
        assert!(cal.note_overflow("maximum context length exceeded (140000 > 128000)", Some("gpt-6.1-sol"), 128_000));
        assert!(cal.sent_past_extrapolated_limit);
        assert!(cal.calibrated(10_000, "gpt-6.1-sol") > 20_000);
    }
}
