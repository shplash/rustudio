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
            "instructions": "You are Rustudio's spoken interface. Listen naturally, acknowledge briefly, and delegate any request that needs Roblox Studio inspection, coding, tool use, or project changes to the client backend. Do not execute Roblox tools yourself. Do not claim a task is complete until the client backend returns a completed result. A user interruption may stop your speech, but it does not cancel backend work.",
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveServerEvent {
    SessionStarted { session_id: String },
    InputTranscriptDelta { start_ms: u64, end_ms: u64, delta: String },
    OutputTranscriptDelta { start_ms: u64, end_ms: u64, delta: String },
    DelegationCreated { delegation_id: String, target: String, offset_ms: u64 },
    OutputAudioDelta { audio_b64: String },
    SessionClosed,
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
        "session.closed" => LiveServerEvent::SessionClosed,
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
        for fragment in &self.fragments {
            if fragment.end_ms > offset_ms {
                continue;
            }
            if fragment.start_ms >= self.last_consumed_ms {
                text.push_str(&fragment.text);
                consumed = consumed.max(fragment.end_ms);
            }
        }
        if text.trim().is_empty() {
            return None;
        }
        self.last_consumed_ms = consumed;
        while self.fragments.front().is_some_and(|fragment| fragment.end_ms <= consumed) {
            self.fragments.pop_front();
        }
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
    fn session_start_selects_gpt_live_and_client_delegation() {
        let event = session_start_event("start-1");
        assert_eq!(event["type"], "session.start");
        assert_eq!(event["session"]["model"], GPT_LIVE_MODEL);
        assert_eq!(event["session"]["delegation"]["type"], "client");
        assert_eq!(event["session"]["audio"]["format"]["rate"], GPT_LIVE_SAMPLE_RATE);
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
    fn cloned_handles_share_the_same_queue() {
        let producer = InboundCommandQueue::default();
        let consumer = producer.clone();
        producer.enqueue(command("cross-thread", "inspect the place")).unwrap();
        assert_eq!(consumer.pop_front().unwrap().text, "inspect the place");
    }
}
