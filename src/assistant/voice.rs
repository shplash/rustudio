//! Thread-safe ingress for GPT-Live client-delegated user requests.
//!
//! Audio/network callbacks never touch Editor. They enqueue a transcript here;
//! assistant_tick drains one command on the editor thread only after the existing
//! agent/tool lifecycle is idle. In particular, enqueueing or interrupting speech
//! never cancels an active Roblox task.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};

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
