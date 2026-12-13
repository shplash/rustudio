//! Thread-safe ingress for GPT-Live client-delegated user requests.
//!
//! Audio/network callbacks never touch Editor. They enqueue a transcript here;
//! assistant_tick drains one command on the editor thread only after the existing
//! agent/tool lifecycle is idle. In particular, enqueueing or interrupting speech
//! never cancels an active Roblox task.

use std::collections::{HashSet, VecDeque};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde_json::{json, Value as JsonValue};
use std::sync::{Arc, Mutex};

pub fn validate_gateway_url(raw: &str) -> Result<(), String> {
    let parsed = url::Url::parse(raw.trim())
        .map_err(|error| format!("Invalid GPT-Live gateway URL: {error}"))?;
    if !matches!(parsed.scheme(), "wss" | "ws") || parsed.host_str().is_none() {
        return Err("GPT-Live gateway must be a ws:// or wss:// URL.".into());
    }
    if parsed.scheme() == "ws"
        && !matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "::1"))
    {
        return Err("Unencrypted ws:// is allowed only for a loopback development gateway. Use wss:// for remote servers.".into());
    }
    if parsed.path() != "/v1/live/sessions" || parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("GPT-Live gateway URL must use the exact /v1/live/sessions path without query or fragment.".into());
    }
    Ok(())
}

pub const GPT_LIVE_MODEL: &str = "gpt-live-1.1";
pub const GPT_LIVE_SAMPLE_RATE: u32 = 24_000;
pub const GPT_LIVE_VOICE: &str = "marin";

/// Build the first event for a primary GPT-Live WebSocket. Client delegation is
/// explicit: the existing Rustudio editor agent remains the reasoning backend.
pub fn session_start_event(event_id: &str) -> JsonValue {
    json!({
        "type": "session.start",
        "event_id": event_id,
        "session": {
            "model": GPT_LIVE_MODEL,
            "instructions": "You are Rustudio's spoken interface and audio transport, not its reasoning or coding agent. Listen naturally and acknowledge briefly. Delegate all substantive reasoning, planning, coding, Roblox Studio inspection, tool use, approvals, and project changes to the existing Rustudio client agent loop. That loop retains the active conversation, provider selection, tools, approvals, history, and streaming; Xingchi GPT-6.1 Sol remains the reasoning and coding model for this project. Never execute Roblox tools yourself or change the backend provider. A spoken yes or no is not tool approval; only Rustudio's existing approval UI can authorize a mutating action. Do not claim a task is complete until the client backend returns a completed result. A user interruption may stop your speech, but it must never cancel or restart an in-flight backend task; queue the next request.",
            "audio": {
                "format": { "type": "audio/pcm", "rate": GPT_LIVE_SAMPLE_RATE },
                "output": { "voice": GPT_LIVE_VOICE }
            },
            "delegation": { "type": "client" }
        }
    })
}

/// GPT-Live WebSocket audio is raw mono PCM16 at 24 kHz, base64 encoded
/// without a WAV/container header.
pub fn input_audio_append_event(event_id: &str, pcm16: &[u8]) -> Result<JsonValue, String> {
    if pcm16.is_empty() {
        return Err("Cannot append an empty GPT-Live audio chunk.".into());
    }
    if pcm16.len() % 2 != 0 {
        return Err("GPT-Live PCM16 audio chunks must contain complete 16-bit samples.".into());
    }
    Ok(json!({
        "type": "session.input_audio.append",
        "event_id": event_id,
        "audio": BASE64.encode(pcm16)
    }))
}

pub fn commentary_append_event(event_id: &str, delegation_id: &str, content: &str) -> Result<JsonValue, String> {
    if delegation_id.trim().is_empty() || content.trim().is_empty() {
        return Err("GPT-Live commentary requires a delegation ID and non-empty content.".into());
    }
    Ok(json!({
        "type": "session.commentary.append",
        "event_id": event_id,
        "delegation_id": delegation_id,
        "content": content
    }))
}

pub fn session_close_event(event_id: &str) -> JsonValue {
    json!({ "type": "session.close", "event_id": event_id })
}
/// Keep commentary below the API's 500-token per-event limit. A conservative
/// character bound avoids requiring a tokenizer in the iOS binary.
pub fn split_commentary_chunks(content: &str) -> Vec<String> {
    const MAX_CHARS: usize = 1400;
    let mut chunks = Vec::new();
    let mut current = String::new();
    for word in content.split_whitespace() {
        if word.len() > MAX_CHARS {
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
            }
            let mut piece = String::new();
            for character in word.chars() {
                if piece.len() + character.len_utf8() > MAX_CHARS {
                    chunks.push(std::mem::take(&mut piece));
                }
                piece.push(character);
            }
            current = piece;
            continue;
        }
        if !current.is_empty() && current.len() + word.len() + 1 > MAX_CHARS {
            chunks.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}


#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveServerEvent {
    SessionStarted { session_id: String },
    InputTranscriptDelta { start_ms: u64, end_ms: u64, delta: String },
    OutputTranscriptDelta { start_ms: u64, end_ms: u64, delta: String },
    DelegationCreated { delegation_id: String, target: String, offset_ms: u64 },
    OutputAudioDelta { audio_b64: String },
    SessionClosed { reason: Option<String>, usage_seconds: Option<f64> },
    Error { code: String, message: String },
    Other(String),
}

/// Parse only the event fields Rustudio needs. Unknown event types remain
/// forward-compatible and do not terminate the Live session.
pub fn parse_server_event(raw: &str) -> Result<LiveServerEvent, String> {
    let value: JsonValue = serde_json::from_str(raw)
        .map_err(|error| format!("Invalid GPT-Live event JSON: {error}"))?;
    let kind = value.get("type").and_then(JsonValue::as_str).unwrap_or("");
    let number = |key: &str| value.get(key).and_then(JsonValue::as_u64).unwrap_or(0);
    let string = |key: &str| value.get(key).and_then(JsonValue::as_str).unwrap_or("").to_string();
    Ok(match kind {
        "session.started" => {
            let id = value.pointer("/session/id").and_then(JsonValue::as_str).unwrap_or("").to_string();
            if id.is_empty() { return Err("GPT-Live session.started omitted session.id.".into()); }
            LiveServerEvent::SessionStarted { session_id: id }
        }
        "session.input_transcript.delta" => LiveServerEvent::InputTranscriptDelta {
            start_ms: number("start_ms"), end_ms: number("end_ms"), delta: string("delta"),
        },
        "session.output_transcript.delta" => LiveServerEvent::OutputTranscriptDelta {
            start_ms: number("start_ms"), end_ms: number("end_ms"), delta: string("delta"),
        },
        "session.delegation.created" => {
            let delegation_id = value.pointer("/delegation/id").and_then(JsonValue::as_str).unwrap_or("").to_string();
            let target = value.pointer("/delegation/target").and_then(JsonValue::as_str).unwrap_or("").to_string();
            if delegation_id.is_empty() { return Err("GPT-Live delegation.created omitted delegation.id.".into()); }
            LiveServerEvent::DelegationCreated { delegation_id, target, offset_ms: number("offset_ms") }
        }
        "session.output_audio.delta" => {
            let audio_b64 = string("delta");
            if audio_b64.is_empty() { return Err("GPT-Live output audio event omitted delta.".into()); }
            LiveServerEvent::OutputAudioDelta { audio_b64 }
        }
        "session.closed" => LiveServerEvent::SessionClosed {
            reason: value.get("reason").and_then(JsonValue::as_str).map(str::to_string),
            usage_seconds: value.pointer("/usage/seconds").and_then(JsonValue::as_f64),
        },
        "error" => LiveServerEvent::Error {
            code: value.pointer("/error/code").and_then(JsonValue::as_str).unwrap_or("unknown_error").to_string(),
            message: value.pointer("/error/message").and_then(JsonValue::as_str).unwrap_or("GPT-Live reported an error.").to_string(),
        },
        other => LiveServerEvent::Other(other.to_string()),
    })
}

#[derive(Clone, Debug)]
struct TranscriptFragment {
    start_ms: u64,
    end_ms: u64,
    text: String,
}

/// Keeps transcript fragments until the matching delegation offset arrives.
/// A delegation event carries an ID and timestamp, not the user's task text.
#[derive(Default)]
pub struct LiveTranscriptBuffer {
    fragments: VecDeque<TranscriptFragment>,
    last_consumed_ms: u64,
}

impl LiveTranscriptBuffer {
    pub fn push(&mut self, start_ms: u64, end_ms: u64, delta: String) {
        if !delta.is_empty() {
            self.fragments.push_back(TranscriptFragment { start_ms, end_ms, text: delta });
        }
        while self.fragments.len() > 256 {
            self.fragments.pop_front();
        }
    }

    pub fn take_for_delegation(&mut self, offset_ms: u64) -> Option<String> {
        let mut text = String::new();
        let mut consumed = self.last_consumed_ms;
        let mut retained = VecDeque::new();

        while let Some(fragment) = self.fragments.pop_front() {
            if fragment.end_ms <= self.last_consumed_ms {
                continue;
            }
            if fragment.start_ms >= offset_ms {
                retained.push_back(fragment);
                retained.append(&mut self.fragments);
                break;
            }

            // Include a fragment that overlaps the delegation offset in full.
            // The API provides fragment-level, not word-level, timestamps.
            text.push_str(&fragment.text);
            consumed = consumed.max(fragment.end_ms);
            if fragment.end_ms > offset_ms {
                retained.append(&mut self.fragments);
                break;
            }
        }

        self.fragments = retained;
        if text.trim().is_empty() {
            return None;
        }
        self.last_consumed_ms = consumed;
        Some(text.trim().to_string())
    }
}

const MAX_PENDING_COMMANDS: usize = 32;
const MAX_SEEN_IDS: usize = 256;
const MAX_COMMAND_CHARS: usize = 16_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceCommand {
    /// Stable ID from the live session/delegation event, used for deduplication.
    pub id: String,
    /// Thread active when the user utterance was accepted.
    pub thread_id: String,
    /// Finalized transcript, not a partial transcript delta.
    pub text: String,
    /// GPT-Live delegation ID, retained for result routing.
    pub delegation_id: Option<String>,
}

#[derive(Default)]
struct QueueState {
    pending: VecDeque<VoiceCommand>,
    seen_order: VecDeque<String>,
    seen: HashSet<String>,
}

/// Cloneable producer/consumer handle. All access is serialized and bounded.
#[derive(Clone, Default)]
pub struct InboundCommandQueue {
    state: Arc<Mutex<QueueState>>,
}

impl InboundCommandQueue {
    /// Enqueue one finalized transcript. Duplicate IDs are treated as successful
    /// no-ops so retransmitted Live events cannot create duplicate agent turns.
    pub fn enqueue(&self, mut command: VoiceCommand) -> Result<(), String> {
        command.id = command.id.trim().to_string();
        command.thread_id = command.thread_id.trim().to_string();
        command.text = command.text.trim().to_string();

        if command.id.is_empty() || command.thread_id.is_empty() {
            return Err("Voice command is missing its ID or target thread.".into());
        }
        if command.text.is_empty() {
            return Err("Voice command transcript is empty.".into());
        }
        if command.text.chars().count() > MAX_COMMAND_CHARS {
            return Err("Voice command transcript exceeds the 16,000-character limit.".into());
        }

        let mut state = self.state.lock().map_err(|_| "Voice command queue is unavailable.".to_string())?;
        if state.seen.contains(&command.id) {
            return Ok(());
        }
        if state.pending.len() >= MAX_PENDING_COMMANDS {
            return Err("Voice command queue is full; wait for the current Roblox task to finish.".into());
        }

        state.seen.insert(command.id.clone());
        state.seen_order.push_back(command.id.clone());
        while state.seen_order.len() > MAX_SEEN_IDS {
            if let Some(expired) = state.seen_order.pop_front() {
                state.seen.remove(&expired);
            }
        }
        state.pending.push_back(command);
        Ok(())
    }

    /// Called only by the editor thread after checking Assistant::is_busy().
    pub fn pop_front(&self) -> Option<VoiceCommand> {
        self.state.lock().ok()?.pending.pop_front()
    }

    pub fn pending_len(&self) -> usize {
        self.state.lock().map(|state| state.pending.len()).unwrap_or(0)
    }

    /// Discard commands that have not yet reached the editor. A currently
    /// running agent turn has already been popped and is deliberately unaffected.
    pub fn clear_pending(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.pending.clear();
        }
    }

    /// Reset session-scoped deduplication when a Live session is closed.
    pub fn clear_session(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.pending.clear();
            state.seen.clear();
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DelegationRouteResult {
    TranscriptBuffered,
    CommandQueued { delegation_id: String },
    Ignored,
}

/// Correlates GPT-Live transcript deltas with client-delegation offsets and
/// forwards only finalized, matching utterances into Rustudio's thread queue.
pub struct LiveClientDelegationRouter {
    thread_id: String,
    transcripts: LiveTranscriptBuffer,
}

impl LiveClientDelegationRouter {
    pub fn new(thread_id: String) -> Result<Self, String> {
        if thread_id.trim().is_empty() {
            return Err("Voice session requires an active Rustudio conversation.".into());
        }
        Ok(Self { thread_id, transcripts: LiveTranscriptBuffer::default() })
    }

    pub fn handle(
        &mut self,
        event: LiveServerEvent,
        queue: &InboundCommandQueue,
    ) -> Result<DelegationRouteResult, String> {
        match event {
            LiveServerEvent::InputTranscriptDelta { start_ms, end_ms, delta } => {
                self.transcripts.push(start_ms, end_ms, delta);
                Ok(DelegationRouteResult::TranscriptBuffered)
            }
            LiveServerEvent::DelegationCreated { delegation_id, target, offset_ms } => {
                if target != "client" {
                    return Ok(DelegationRouteResult::Ignored);
                }
                let text = self.transcripts.take_for_delegation(offset_ms)
                    .ok_or_else(|| "GPT-Live delegated without a matching user transcript.".to_string())?;
                queue.enqueue(VoiceCommand {
                    id: delegation_id.clone(),
                    thread_id: self.thread_id.clone(),
                    text,
                    delegation_id: Some(delegation_id.clone()),
                })?;
                Ok(DelegationRouteResult::CommandQueued { delegation_id })
            }
            _ => Ok(DelegationRouteResult::Ignored),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceReplyStatus {
    Progress,
    Completed,
    Cancelled,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceReply {
    pub delegation_id: String,
    pub status: VoiceReplyStatus,
    pub text: String,
}

#[derive(Default)]
struct ReplyState {
    pending: VecDeque<VoiceReply>,
}

/// Agent-to-GPT-Live result channel. The Live transport drains this queue and
/// sends each item as session.commentary.append for its matching delegation.
#[derive(Clone, Default)]
pub struct OutboundReplyQueue {
    state: Arc<Mutex<ReplyState>>,
}

impl OutboundReplyQueue {
    pub fn push(&self, reply: VoiceReply) -> Result<(), String> {
        if reply.delegation_id.trim().is_empty() || reply.text.trim().is_empty() {
            return Err("Voice reply is missing its delegation ID or text.".into());
        }
        let mut state = self.state.lock().map_err(|_| "Voice reply queue is unavailable.".to_string())?;
        if state.pending.len() >= 64 {
            return Err("Voice reply queue is full.".into());
        }
        state.pending.push_back(reply);
        Ok(())
    }

    pub fn pop_front(&self) -> Option<VoiceReply> {
        self.state.lock().ok()?.pending.pop_front()
    }

    pub fn pending_len(&self) -> usize {
        self.state.lock().map(|state| state.pending.len()).unwrap_or(0)
    }

    pub fn clear_pending(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.pending.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(id: &str, text: &str) -> VoiceCommand {
        VoiceCommand {
            id: id.into(),
            thread_id: "thread-a".into(),
            text: text.into(),
            delegation_id: Some(format!("delegation-{id}")),
        }
    }

    #[test]
    fn commands_are_fifo_and_preserve_delegation_metadata() {
        let queue = InboundCommandQueue::default();
        queue.enqueue(command("one", "first")).unwrap();
        queue.enqueue(command("two", "second")).unwrap();

        assert_eq!(queue.pop_front().unwrap().text, "first");
        let second = queue.pop_front().unwrap();
        assert_eq!(second.text, "second");
        assert_eq!(second.delegation_id.as_deref(), Some("delegation-two"));
        assert_eq!(queue.pending_len(), 0);
    }

    #[test]
    fn duplicate_delegation_events_do_not_duplicate_agent_turns() {
        let queue = InboundCommandQueue::default();
        queue.enqueue(command("same", "build a tower")).unwrap();
        queue.enqueue(command("same", "build a tower again")).unwrap();

        assert_eq!(queue.pending_len(), 1);
        assert_eq!(queue.pop_front().unwrap().text, "build a tower");
    }

    #[test]
    fn rejects_empty_oversized_and_unscoped_commands() {
        let queue = InboundCommandQueue::default();
        assert!(queue.enqueue(command("", "hello")).is_err());
        assert!(queue.enqueue(command("empty", "   ")).is_err());

        let mut unscoped = command("unscoped", "hello");
        unscoped.thread_id.clear();
        assert!(queue.enqueue(unscoped).is_err());

        let oversized = "x".repeat(MAX_COMMAND_CHARS + 1);
        assert!(queue.enqueue(command("large", &oversized)).is_err());
        assert_eq!(queue.pending_len(), 0);
    }

    #[test]
    fn queue_is_bounded_without_discarding_accepted_work() {
        let queue = InboundCommandQueue::default();
        for index in 0..MAX_PENDING_COMMANDS {
            queue.enqueue(command(&format!("id-{index}"), "task")).unwrap();
        }
        assert!(queue.enqueue(command("overflow", "extra task")).is_err());
        assert_eq!(queue.pending_len(), MAX_PENDING_COMMANDS);
    }

    #[test]
    fn gateway_url_requires_secure_remote_transport_and_live_path() {
        assert!(validate_gateway_url("wss://voice.example.com/v1/live/sessions").is_ok());
        assert!(validate_gateway_url("ws://127.0.0.1:8787/v1/live/sessions").is_ok());
        assert!(validate_gateway_url("ws://voice.example.com/v1/live/sessions").is_err());
        assert!(validate_gateway_url("https://voice.example.com/v1/live/sessions").is_err());
        assert!(validate_gateway_url("wss://voice.example.com/").is_err());
        assert!(validate_gateway_url("wss://voice.example.com/proxy/v1/live/sessions").is_err());
        assert!(validate_gateway_url("wss://voice.example.com/v1/live/sessions?x=1").is_err());
    }

    #[test]
    fn session_start_selects_gpt_live_and_client_delegation() {
        let event = session_start_event("start-1");
        assert_eq!(event["type"], "session.start");
        assert_eq!(event["session"]["model"], GPT_LIVE_MODEL);
        assert_eq!(event["session"]["delegation"]["type"], "client");
        assert_eq!(event["session"]["audio"]["format"]["rate"], GPT_LIVE_SAMPLE_RATE);
    }

    #[test]
    fn commentary_is_split_into_safe_chunks_without_losing_words() {
        let source = format!("{} finish", vec!["word"; 400].join(" "));
        let chunks = split_commentary_chunks(&source);
        assert!(chunks.iter().all(|chunk| chunk.len() <= 1400));
        assert!(chunks.join(" ").ends_with("finish"));
    }

    #[test]
    fn commentary_chunker_splits_unbroken_payloads() {
        let source = "x".repeat(4_000);
        let chunks = split_commentary_chunks(&source);
        assert!(chunks.iter().all(|chunk| chunk.len() <= 1400));
        assert_eq!(chunks.concat(), source);
    }

    #[test]
    fn session_closed_parser_preserves_final_usage() {
        let event = parse_server_event(r#"{"type":"session.closed","reason":"close_requested","usage":{"seconds":42.5}}"#).unwrap();
        assert_eq!(event, LiveServerEvent::SessionClosed {
            reason: Some("close_requested".into()),
            usage_seconds: Some(42.5),
        });
    }

    #[test]
    fn audio_and_commentary_events_validate_and_encode_payloads() {
        let audio = input_audio_append_event("audio-1", &[1, 2, 3, 4]).unwrap();
        assert_eq!(audio["audio"], "AQIDBA==");
        assert!(input_audio_append_event("odd", &[1]).is_err());
        assert!(input_audio_append_event("empty", &[]).is_err());

        let commentary = commentary_append_event("reply-1", "delegation-1", "Finished.").unwrap();
        assert_eq!(commentary["type"], "session.commentary.append");
        assert_eq!(commentary["delegation_id"], "delegation-1");
        assert!(commentary_append_event("bad", "", "text").is_err());
    }

    #[test]
    fn server_events_parse_and_unknown_types_are_forward_compatible() {
        let started = parse_server_event(r#"{"type":"session.started","session":{"id":"live_123"}}"#).unwrap();
        assert_eq!(started, LiveServerEvent::SessionStarted { session_id: "live_123".into() });
        let delegated = parse_server_event(r#"{"type":"session.delegation.created","offset_ms":1000,"delegation":{"id":"item_123","target":"client"}}"#).unwrap();
        assert_eq!(delegated, LiveServerEvent::DelegationCreated { delegation_id: "item_123".into(), target: "client".into(), offset_ms: 1000 });
        assert_eq!(parse_server_event(r#"{"type":"future.event"}"#).unwrap(), LiveServerEvent::Other("future.event".into()));
        assert!(parse_server_event(r#"{"type":"session.started","session":{}}"#).is_err());
    }

    #[test]
    fn transcript_buffer_consumes_fragment_overlapping_delegation_offset() {
        let mut buffer = LiveTranscriptBuffer::default();
        buffer.push(100, 200, "please ".into());
        buffer.push(190, 260, "open the project".into());
        buffer.push(270, 320, "and run tests".into());
        assert_eq!(buffer.take_for_delegation(220).as_deref(), Some("please open the project"));
        assert_eq!(buffer.take_for_delegation(350).as_deref(), Some("and run tests"));
    }

    #[test]
    fn transcript_buffer_correlates_fragments_to_delegation_offsets() {
        let mut buffer = LiveTranscriptBuffer::default();
        buffer.push(100, 400, "Build ".into());
        buffer.push(400, 700, "a bridge".into());
        buffer.push(900, 1200, " in Roblox".into());
        assert_eq!(buffer.take_for_delegation(1200).as_deref(), Some("Build a bridge in Roblox"));
        buffer.push(1500, 1800, "make it red".into());
        assert_eq!(buffer.take_for_delegation(1800).as_deref(), Some("make it red"));
    }

    #[test]
    fn client_delegation_routes_only_matching_transcript_into_editor_queue() {
        let queue = InboundCommandQueue::default();
        let mut router = LiveClientDelegationRouter::new("thread-1".into()).unwrap();
        router.handle(
            LiveServerEvent::InputTranscriptDelta { start_ms: 100, end_ms: 500, delta: "Create a ".into() },
            &queue,
        ).unwrap();
        router.handle(
            LiveServerEvent::InputTranscriptDelta { start_ms: 500, end_ms: 900, delta: "new part".into() },
            &queue,
        ).unwrap();
        let result = router.handle(
            LiveServerEvent::DelegationCreated { delegation_id: "item_123".into(), target: "client".into(), offset_ms: 900 },
            &queue,
        ).unwrap();
        assert_eq!(result, DelegationRouteResult::CommandQueued { delegation_id: "item_123".into() });
        let command = queue.pop_front().unwrap();
        assert_eq!(command.thread_id, "thread-1");
        assert_eq!(command.text, "Create a new part");
        assert_eq!(command.delegation_id.as_deref(), Some("item_123"));
    }

    #[test]
    fn outbound_replies_preserve_delegation_order_and_status() {
        let queue = OutboundReplyQueue::default();
        queue.push(VoiceReply {
            delegation_id: "delegation-1".into(),
            status: VoiceReplyStatus::Completed,
            text: "The edit is complete.".into(),
        }).unwrap();
        queue.push(VoiceReply {
            delegation_id: "delegation-2".into(),
            status: VoiceReplyStatus::Cancelled,
            text: "The task was cancelled.".into(),
        }).unwrap();

        assert_eq!(queue.pop_front().unwrap().delegation_id, "delegation-1");
        let second = queue.pop_front().unwrap();
        assert_eq!(second.status, VoiceReplyStatus::Cancelled);
        assert_eq!(second.text, "The task was cancelled.");
        assert_eq!(queue.pending_len(), 0);
    }

    #[test]
    fn clearing_a_voice_session_resets_deduplication_for_the_next_session() {
        let queue = InboundCommandQueue::default();
        queue.enqueue(command("same-id", "first session")).unwrap();
        queue.clear_session();
        queue.enqueue(command("same-id", "second session")).unwrap();
        assert_eq!(queue.pop_front().unwrap().text, "second session");
    }

    #[test]
    fn clearing_pending_voice_commands_does_not_affect_already_popped_work() {
        let queue = InboundCommandQueue::default();
        queue.enqueue(command("active", "currently running")).unwrap();
        queue.enqueue(command("pending", "waiting")).unwrap();
        let active = queue.pop_front().unwrap();
        queue.clear_pending();
        assert_eq!(active.text, "currently running");
        assert_eq!(queue.pending_len(), 0);
    }

    #[test]
    fn cloned_handles_share_the_same_queue() {
        let producer = InboundCommandQueue::default();
        let consumer = producer.clone();
        producer.enqueue(command("cross-thread", "inspect the place")).unwrap();
        assert_eq!(consumer.pop_front().unwrap().text, "inspect the place");
    }
}

#[cfg(target_os = "ios")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VoiceSessionStatus {
    Connecting,
    Listening { session_id: String },
    Closing,
    Closed,
    Failed(String),
}

#[cfg(target_os = "ios")]
#[derive(Clone, Debug)]
pub struct VoiceSessionSnapshot {
    pub status: VoiceSessionStatus,
    pub user_transcript: String,
    pub assistant_transcript: String,
    pub usage_seconds: Option<f64>,
    pub close_reason: Option<String>,
}

#[cfg(target_os = "ios")]
pub struct VoiceSessionHandle {
    stop_tx: std::sync::mpsc::Sender<()>,
    snapshot: std::sync::Arc<std::sync::Mutex<VoiceSessionSnapshot>>,
    commands: InboundCommandQueue,
}

#[cfg(target_os = "ios")]
impl VoiceSessionHandle {
    pub fn start(
        gateway_url: String,
        gateway_token: String,
        thread_id: String,
        commands: InboundCommandQueue,
        replies: OutboundReplyQueue,
    ) -> Result<Self, String> {
        validate_gateway_url(&gateway_url)?;
        if gateway_token.trim().len() < 16 {
            return Err("The GPT-Live gateway token is missing or too short.".into());
        }
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        let snapshot = std::sync::Arc::new(std::sync::Mutex::new(VoiceSessionSnapshot {
            status: VoiceSessionStatus::Connecting,
            user_transcript: String::new(),
            assistant_transcript: String::new(),
            usage_seconds: None,
            close_reason: None,
        }));
        let worker_snapshot = snapshot.clone();
        let worker_commands = commands.clone();
        let handle_commands = commands.clone();
        std::thread::Builder::new()
            .name("rustudio-gpt-live".into())
            .spawn(move || {
                let result = run_live_session(gateway_url, gateway_token, thread_id, commands, replies, stop_rx, worker_snapshot.clone());
                worker_commands.clear_session();
                if let Err(error) = result {
                    update_voice_snapshot(&worker_snapshot, |state| {
                        state.status = VoiceSessionStatus::Failed(error);
                    });
                }
                rustudio_core::ios_ffi::voice_stop_capture();
            })
            .map_err(|error| format!("Could not start GPT-Live worker: {error}"))?;
        Ok(Self { stop_tx, snapshot, commands: handle_commands })
    }

    pub fn stop(&self) {
        // Pending utterances from a closed session must not leak into a later
        // session. A command already dispatched to the editor is untouched.
        self.commands.clear_session();
        let _ = self.stop_tx.send(());
    }

    pub fn snapshot(&self) -> VoiceSessionSnapshot {
        self.snapshot.lock().map(|state| state.clone()).unwrap_or(VoiceSessionSnapshot {
            status: VoiceSessionStatus::Failed("Voice session state is unavailable.".into()),
            user_transcript: String::new(),
            assistant_transcript: String::new(),
            usage_seconds: None,
            close_reason: None,
        })
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.snapshot().status,
            VoiceSessionStatus::Connecting | VoiceSessionStatus::Listening { .. } | VoiceSessionStatus::Closing
        )
    }

    pub fn is_listening(&self) -> bool {
        matches!(self.snapshot().status, VoiceSessionStatus::Listening { .. })
    }
}

#[cfg(target_os = "ios")]
impl Drop for VoiceSessionHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(target_os = "ios")]
fn append_bounded_transcript(target: &mut String, delta: &str) {
    const MAX_CHARS: usize = 8_000;
    target.push_str(delta);
    if target.len() > MAX_CHARS {
        let mut trim_to = target.len() - MAX_CHARS;
        while !target.is_char_boundary(trim_to) {
            trim_to += 1;
        }
        target.drain(..trim_to);
    }
}

#[cfg(target_os = "ios")]
fn update_voice_snapshot(
    snapshot: &std::sync::Arc<std::sync::Mutex<VoiceSessionSnapshot>>,
    update: impl FnOnce(&mut VoiceSessionSnapshot),
) {
    if let Ok(mut state) = snapshot.lock() {
        update(&mut state);
    }
}

#[cfg(target_os = "ios")]
type LiveSocket = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>;

#[cfg(target_os = "ios")]
fn send_live_json(socket: &mut LiveSocket, event: JsonValue) -> Result<(), String> {
    socket
        .send(tungstenite::Message::Text(event.to_string().into()))
        .map_err(|error| format!("GPT-Live send failed: {error}"))
}

#[cfg(target_os = "ios")]
fn set_live_read_timeout(socket: &mut LiveSocket) {
    use tungstenite::stream::MaybeTlsStream;
    let timeout = Some(std::time::Duration::from_millis(25));
    match socket.get_mut() {
        MaybeTlsStream::Plain(stream) => { let _ = stream.set_read_timeout(timeout); }
        MaybeTlsStream::Rustls(stream) => { let _ = stream.sock.set_read_timeout(timeout); }
        _ => {}
    }
}

#[cfg(target_os = "ios")]
fn next_live_event_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!("rustudio-live-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

#[cfg(target_os = "ios")]
fn run_live_session(
    gateway_url: String,
    gateway_token: String,
    thread_id: String,
    commands: InboundCommandQueue,
    replies: OutboundReplyQueue,
    stop_rx: std::sync::mpsc::Receiver<()>,
    snapshot: std::sync::Arc<std::sync::Mutex<VoiceSessionSnapshot>>,
) -> Result<(), String> {
    use base64::engine::general_purpose::STANDARD as BASE64;
    use base64::Engine as _;
    use std::time::{Duration, Instant};
    use tungstenite::client::IntoClientRequest;
    use tungstenite::http::HeaderValue;
    use tungstenite::{connect, Message};

    let mut request = gateway_url.trim()
        .into_client_request()
        .map_err(|error| format!("Invalid GPT-Live gateway WebSocket URL: {error}"))?;
    let authorization = HeaderValue::from_str(&format!("Bearer {}", gateway_token.trim()))
        .map_err(|error| format!("Invalid GPT-Live gateway token header: {error}"))?;
    request.headers_mut().insert("Authorization", authorization);

    let (mut socket, _) = connect(request)
        .map_err(|error| format!("Could not connect to GPT-Live: {error}"))?;
    set_live_read_timeout(&mut socket);
    send_live_json(&mut socket, session_start_event(&next_live_event_id()))?;

    let mut router = LiveClientDelegationRouter::new(thread_id)?;
    let startup_deadline = Instant::now() + Duration::from_secs(30);
    let mut started = false;
    let mut closing = false;
    let mut close_deadline = None;
    let mut pending_failure: Option<String> = None;

    loop {
        if !closing && stop_rx.try_recv().is_ok() {
            rustudio_core::ios_ffi::voice_stop_capture();
            if started {
                send_live_json(&mut socket, session_close_event(&next_live_event_id()))?;
                closing = true;
                close_deadline = Some(Instant::now() + Duration::from_secs(15));
                update_voice_snapshot(&snapshot, |state| state.status = VoiceSessionStatus::Closing);
            } else {
                return Err("Voice Mode was stopped before GPT-Live finished starting.".into());
            }
        }

        if started && !closing {
            while let Some(encoded) = rustudio_core::ios_ffi::voice_pop_audio_chunk() {
                let pcm = BASE64.decode(encoded.as_bytes())
                    .map_err(|error| format!("Invalid native microphone chunk: {error}"))?;
                let event = input_audio_append_event(&next_live_event_id(), &pcm)?;
                send_live_json(&mut socket, event)?;
            }
            while let Some(reply) = replies.pop_front() {
                for chunk in split_commentary_chunks(&reply.text) {
                    let event = commentary_append_event(
                        &next_live_event_id(),
                        &reply.delegation_id,
                        &chunk,
                    )?;
                    send_live_json(&mut socket, event)?;
                }
            }
        }

        match socket.read() {
            Ok(Message::Text(text)) => {
                let event = parse_server_event(text.as_ref())?;
                match event {
                    LiveServerEvent::SessionStarted { session_id } => {
                        if started { continue; }
                        started = true;
                        match rustudio_core::ios_ffi::voice_start_capture() {
                            Ok(()) => update_voice_snapshot(&snapshot, |state| {
                                state.status = VoiceSessionStatus::Listening { session_id };
                            }),
                            Err(error) => {
                                pending_failure = Some(error);
                                send_live_json(&mut socket, session_close_event(&next_live_event_id()))?;
                                closing = true;
                                close_deadline = Some(Instant::now() + Duration::from_secs(15));
                                update_voice_snapshot(&snapshot, |state| state.status = VoiceSessionStatus::Closing);
                            }
                        }
                    }
                    LiveServerEvent::InputTranscriptDelta { start_ms, end_ms, delta } => {
                        update_voice_snapshot(&snapshot, |state| append_bounded_transcript(&mut state.user_transcript, &delta));
                        router.handle(
                            LiveServerEvent::InputTranscriptDelta { start_ms, end_ms, delta },
                            &commands,
                        )?;
                    }
                    LiveServerEvent::OutputTranscriptDelta { delta, .. } => {
                        update_voice_snapshot(&snapshot, |state| append_bounded_transcript(&mut state.assistant_transcript, &delta));
                    }
                    LiveServerEvent::DelegationCreated { delegation_id, target, offset_ms } => {
                        match router.handle(
                            LiveServerEvent::DelegationCreated { delegation_id: delegation_id.clone(), target, offset_ms },
                            &commands,
                        ) {
                            Ok(DelegationRouteResult::CommandQueued { .. }) => {
                                let _ = replies.push(VoiceReply {
                                    delegation_id,
                                    status: VoiceReplyStatus::Progress,
                                    text: "I'm sending that to the Studio agent now. I'll report back when it finishes.".into(),
                                });
                            }
                            Err(error) => {
                                let _ = replies.push(VoiceReply {
                                    delegation_id,
                                    status: VoiceReplyStatus::Failed,
                                    text: format!("I couldn't safely route that request to Studio: {error}"),
                                });
                            }
                            _ => {}
                        }
                    }
                    LiveServerEvent::OutputAudioDelta { audio_b64 } => {
                        let pcm = BASE64.decode(audio_b64.as_bytes())
                            .map_err(|error| format!("Invalid GPT-Live output audio: {error}"))?;
                        rustudio_core::ios_ffi::voice_play_audio(&pcm);
                    }
                    LiveServerEvent::SessionClosed { reason, usage_seconds } => {
                        rustudio_core::ios_ffi::voice_stop_capture();
                        let _ = socket.close(None);
                        if let Some(error) = pending_failure.take() {
                            update_voice_snapshot(&snapshot, |state| {
                                state.status = VoiceSessionStatus::Failed(error.clone());
                                state.usage_seconds = usage_seconds;
                                state.close_reason = reason.clone();
                            });
                            return Err(error);
                        }
                        if !closing || reason.as_deref() != Some("close_requested") {
                            let error = format!(
                                "GPT-Live session ended unexpectedly (reason: {}). Final usage may be incomplete.",
                                reason.as_deref().unwrap_or("unknown")
                            );
                            update_voice_snapshot(&snapshot, |state| {
                                state.status = VoiceSessionStatus::Failed(error.clone());
                                state.usage_seconds = usage_seconds;
                                state.close_reason = reason.clone();
                            });
                            return Err(error);
                        }
                        update_voice_snapshot(&snapshot, |state| {
                            state.status = VoiceSessionStatus::Closed;
                            state.usage_seconds = usage_seconds;
                            state.close_reason = reason;
                        });
                        return Ok(());
                    }
                    LiveServerEvent::Error { code, message } => {
                        let error = format!("GPT-Live error ({code}): {message}");
                        if started && !closing {
                            pending_failure = Some(error);
                            rustudio_core::ios_ffi::voice_stop_capture();
                            send_live_json(&mut socket, session_close_event(&next_live_event_id()))?;
                            closing = true;
                            close_deadline = Some(Instant::now() + Duration::from_secs(15));
                            update_voice_snapshot(&snapshot, |state| state.status = VoiceSessionStatus::Closing);
                        } else {
                            return Err(error);
                        }
                    }
                    LiveServerEvent::Other(_) => {}
                }
            }
            Ok(Message::Ping(payload)) => {
                socket.send(Message::Pong(payload))
                    .map_err(|error| format!("GPT-Live ping response failed: {error}"))?;
            }
            Ok(Message::Close(_)) => {
                if closing {
                    return Err("GPT-Live disconnected before confirming session.closed.".into());
                }
                return Err("GPT-Live disconnected unexpectedly.".into());
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(error))
                if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) if closing => {
                return Err("GPT-Live disconnected before confirming session.closed.".into());
            }
            Err(error) => return Err(format!("GPT-Live receive failed: {error}")),
        }

        if !started && Instant::now() >= startup_deadline {
            return Err("Timed out waiting for GPT-Live session.started.".into());
        }
        if closing && close_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err("GPT-Live did not confirm session.closed within 15 seconds.".into());
        }
    }
}
