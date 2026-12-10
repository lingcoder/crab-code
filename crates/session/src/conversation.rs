use crab_core::message::{ContentBlock, Message, Role};
use crab_core::model::TokenUsage;

/// Session conversation: message history with turn tracking plus session
/// metadata (id, system prompt, context window, cumulative usage).
#[derive(Debug)]
pub struct Conversation {
    pub id: String,
    pub system_prompt: String,
    messages: Vec<Message>,
    turns: Vec<TurnRange>,
    /// Cumulative token usage across all API calls in this session.
    pub total_usage: TokenUsage,
    /// Input tokens reported by the most recent API response. This is the
    /// authoritative measure of how full the context window is right now —
    /// the char-based estimate is only a fallback for content added since.
    pub last_input_tokens: u64,
    /// Number of messages present when `last_input_tokens` was recorded, so
    /// the context check can estimate only the messages appended since.
    pub messages_at_last_usage: usize,
    /// Maximum context window size (in tokens) for the active model.
    pub context_window: u64,
}

/// Index range of the messages belonging to one turn. A turn starts at a
/// `User` message and extends over every message that follows it.
#[derive(Debug, Clone, Copy)]
struct TurnRange {
    start: usize,
    end: usize,
}

impl Default for Conversation {
    fn default() -> Self {
        Self::new(String::new(), String::new(), 0)
    }
}

impl Conversation {
    pub fn new(id: String, system_prompt: String, context_window: u64) -> Self {
        Self {
            id,
            system_prompt,
            messages: Vec::new(),
            turns: Vec::new(),
            total_usage: TokenUsage::default(),
            last_input_tokens: 0,
            messages_at_last_usage: 0,
            context_window,
        }
    }

    /// Append a message. A `User` message starts a new turn; any other
    /// message extends the current one.
    pub fn push(&mut self, message: Message) {
        if message.role == Role::User {
            self.turns.push(TurnRange {
                start: self.messages.len(),
                end: self.messages.len() + 1,
            });
        } else if let Some(last_turn) = self.turns.last_mut() {
            last_turn.end = self.messages.len() + 1;
        }
        self.messages.push(message);
    }

    /// Drop every message from the conversation while keeping the system
    /// prompt, id, and context window intact. Cumulative usage is preserved
    /// so `/clear` does not reset the cost accumulator.
    pub fn clear(&mut self) {
        self.clear_messages();
        // The prior input-token anchor referred to messages that no longer
        // exist; without resetting it, `effective_token_estimate` would keep
        // reporting the old (full) occupancy over an empty conversation.
        self.last_input_tokens = 0;
        self.messages_at_last_usage = 0;
    }

    /// Drop every message and turn, leaving usage tracking untouched. Used
    /// by compaction to rebuild the history in place.
    pub fn clear_messages(&mut self) {
        self.messages.clear();
        self.turns.clear();
    }

    /// Push a user text message.
    pub fn push_user(&mut self, text: impl Into<String>) {
        self.push(Message::user(text));
    }

    /// Push an assistant text message.
    pub fn push_assistant(&mut self, text: impl Into<String>) {
        self.push(Message::assistant(text));
    }

    /// Push an assistant message containing tool use blocks.
    pub fn push_assistant_tool_use(&mut self, blocks: Vec<ContentBlock>) {
        self.push(Message::new(Role::Assistant, blocks));
    }

    /// Push a tool result as a user message.
    pub fn push_tool_result(
        &mut self,
        tool_use_id: impl Into<String>,
        content: impl Into<String>,
        is_error: bool,
    ) {
        self.push(Message::tool_result(tool_use_id, content, is_error));
    }

    /// Access all messages as a slice.
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// Get the last message, if any.
    pub fn last(&self) -> Option<&Message> {
        self.messages.last()
    }

    /// Remove the most recent turn — the last `User` message and everything
    /// after it (including an empty assistant placeholder left by a cancelled
    /// turn). Undoes a just-submitted prompt when the user cancels before the
    /// model replied. No-op when there is no user turn to remove.
    pub fn pop_last_turn(&mut self) {
        let Some(start) = self.messages.iter().rposition(|m| m.role == Role::User) else {
            return;
        };
        self.messages.truncate(start);
        self.turns.retain(|range| range.start < start);
    }

    /// Mutable access to the underlying messages vec.
    pub fn messages_mut(&mut self) -> &mut Vec<Message> {
        &mut self.messages
    }

    /// Number of messages.
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// Whether the conversation is empty.
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Number of turns.
    pub fn turn_count(&self) -> usize {
        self.turns.len()
    }

    /// Rough token estimate for the entire conversation.
    pub fn estimated_tokens(&self) -> u64 {
        self.messages.iter().map(Message::estimated_tokens).sum()
    }

    /// Remove messages from the beginning to stay within a token budget.
    ///
    /// Keeps at least the most recent message. Returns the number of
    /// messages removed.
    pub fn truncate_to_budget(&mut self, max_tokens: u64) -> usize {
        if self.estimated_tokens() <= max_tokens {
            return 0;
        }

        let mut budget = max_tokens;
        let mut keep_from = self.messages.len();

        for (i, msg) in self.messages.iter().enumerate().rev() {
            let cost = msg.estimated_tokens();
            if budget >= cost {
                budget -= cost;
                keep_from = i;
            } else {
                break;
            }
        }

        if keep_from == 0 {
            return 0;
        }

        let removed = keep_from;
        self.messages.drain(..keep_from);

        self.turns.retain_mut(|range| {
            if range.end <= removed {
                return false;
            }
            range.start = range.start.saturating_sub(removed);
            range.end -= removed;
            true
        });

        removed
    }

    /// Whether the context window usage exceeds 80%, triggering compaction.
    pub fn needs_compaction(&self) -> bool {
        if self.context_window == 0 {
            return false;
        }
        self.estimated_tokens() > self.context_window * 80 / 100
    }

    /// Record token usage from an API response.
    ///
    /// Besides accumulating the session total, this captures the response's
    /// `input_tokens` as the authoritative size of the prompt at this point,
    /// along with the message count, so [`effective_token_estimate`] can fold
    /// in only what was appended afterwards.
    ///
    /// [`effective_token_estimate`]: Self::effective_token_estimate
    pub fn record_usage(&mut self, usage: TokenUsage) {
        if usage.input_tokens > 0 {
            self.last_input_tokens = usage.input_tokens;
            self.messages_at_last_usage = self.messages.len();
        }
        self.total_usage += usage;
    }

    /// Best available estimate of current context-window occupancy in tokens.
    ///
    /// Prefers the real `input_tokens` from the most recent API response (which
    /// reflects the provider's own tokenizer, including CJK that the chars/4
    /// heuristic underestimates by 3-4x), then adds a char-based estimate for
    /// only the messages appended since that response. Before any API call has
    /// reported usage, falls back entirely to the char-based estimate.
    pub fn effective_token_estimate(&self) -> u64 {
        if self.last_input_tokens == 0 {
            return self.estimated_tokens();
        }
        let appended: u64 = self
            .messages()
            .iter()
            .skip(self.messages_at_last_usage)
            .map(Message::estimated_tokens)
            .sum();
        self.last_input_tokens.saturating_add(appended)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_conv() -> Conversation {
        Conversation::new("sess-1".into(), "You are helpful.".into(), 100_000)
    }

    #[test]
    fn push_user_and_assistant() {
        let mut c = make_conv();
        c.push_user("Hello");
        c.push_assistant("Hi there!");
        assert_eq!(c.len(), 2);
        assert_eq!(c.turn_count(), 1);
        assert_eq!(c.messages()[0].role, Role::User);
        assert_eq!(c.messages()[1].role, Role::Assistant);
    }

    #[test]
    fn push_tool_result_creates_user_message() {
        let mut c = make_conv();
        c.push_user("Do something");
        c.push_tool_result("tc_1", "file contents", false);
        assert_eq!(c.len(), 2);
        assert_eq!(c.messages()[1].role, Role::User);
        assert!(c.messages()[1].content[0].is_tool_result());
    }

    #[test]
    fn push_assistant_tool_use() {
        let mut c = make_conv();
        c.push_user("Read a file");
        c.push_assistant_tool_use(vec![
            ContentBlock::text("Let me read that."),
            ContentBlock::tool_use("tc_1", "read_file", serde_json::json!({"path": "/tmp/x"})),
        ]);
        assert_eq!(c.len(), 2);
        assert!(c.messages()[1].has_tool_use());
    }

    #[test]
    fn record_usage_accumulates() {
        let mut c = make_conv();
        c.record_usage(TokenUsage {
            input_tokens: 100,
            output_tokens: 50,
            ..Default::default()
        });
        c.record_usage(TokenUsage {
            input_tokens: 200,
            output_tokens: 100,
            ..Default::default()
        });
        assert_eq!(c.total_usage.input_tokens, 300);
        assert_eq!(c.total_usage.output_tokens, 150);
    }

    #[test]
    fn needs_compaction_false_when_empty() {
        let c = make_conv();
        assert!(!c.needs_compaction());
    }

    #[test]
    fn needs_compaction_false_when_zero_window() {
        let c = Conversation::new("s".into(), String::new(), 0);
        assert!(!c.needs_compaction());
    }

    #[test]
    fn is_empty_and_len() {
        let mut c = make_conv();
        assert!(c.is_empty());
        assert_eq!(c.len(), 0);
        c.push_user("hi");
        assert!(!c.is_empty());
        assert_eq!(c.len(), 1);
    }

    #[test]
    fn default_conversation() {
        let c = Conversation::default();
        assert!(c.id.is_empty());
        assert!(c.system_prompt.is_empty());
        assert_eq!(c.context_window, 0);
        assert!(c.is_empty());
        assert_eq!(c.turn_count(), 0);
    }

    #[test]
    fn estimated_tokens_increases_with_content() {
        let mut c = make_conv();
        let t0 = c.estimated_tokens();
        c.push_user("Hello world, this is a test message");
        let t1 = c.estimated_tokens();
        assert!(t1 > t0);
        c.push_assistant("Thank you for your message, I'll help with that.");
        let t2 = c.estimated_tokens();
        assert!(t2 > t1);
    }

    #[test]
    fn needs_compaction_true_for_large_conversation() {
        // context_window = 100, fill with lots of content
        let mut c = Conversation::new("s".into(), String::new(), 100);
        let big_text = "x".repeat(500); // ~125 tokens >> 80% of 100
        c.push_user(&big_text);
        assert!(c.needs_compaction());
    }

    #[test]
    fn turn_count_tracks_user_assistant_pairs() {
        let mut c = make_conv();
        assert_eq!(c.turn_count(), 0);
        c.push_user("q1");
        c.push_assistant("a1");
        assert_eq!(c.turn_count(), 1);
        c.push_user("q2");
        c.push_assistant("a2");
        assert_eq!(c.turn_count(), 2);
    }

    #[test]
    fn messages_returns_correct_slice() {
        let mut c = make_conv();
        c.push_user("first");
        c.push_assistant("second");
        let msgs = c.messages();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].role, Role::User);
        assert_eq!(msgs[1].role, Role::Assistant);
    }

    #[test]
    fn assistant_before_user_starts_no_turn() {
        let mut c = make_conv();
        c.push_assistant("I'll help you!");
        assert_eq!(c.len(), 1);
        assert_eq!(c.turn_count(), 0);
    }

    #[test]
    fn tool_result_starts_new_turn() {
        let mut c = make_conv();
        c.push_user("list files");
        c.push_assistant("Sure, let me check.");
        c.push_tool_result("t1", "file1.txt", false);
        assert_eq!(c.turn_count(), 2);
    }

    #[test]
    fn last_returns_most_recent() {
        let mut c = make_conv();
        assert!(c.last().is_none());
        c.push_user("first");
        assert_eq!(c.last().unwrap().text(), "first");
        c.push_assistant("second");
        assert_eq!(c.last().unwrap().text(), "second");
    }

    #[test]
    fn truncate_to_budget_removes_oldest() {
        let mut c = make_conv();
        for i in 0..10 {
            c.push_user(format!("Message {i} with some content"));
            c.push_assistant(format!("Response {i}"));
        }
        let before = c.len();
        let removed = c.truncate_to_budget(50);
        assert!(removed > 0);
        assert_eq!(c.len(), before - removed);
        assert!(c.estimated_tokens() <= 50);
    }

    #[test]
    fn truncate_noop_within_budget() {
        let mut c = make_conv();
        c.push_user("hi");
        c.push_assistant("hello");
        assert_eq!(c.truncate_to_budget(1_000_000), 0);
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn truncate_to_budget_very_tight_keeps_last_message() {
        let mut c = make_conv();
        c.push_user("a");
        c.push_assistant("b");
        let removed = c.truncate_to_budget(1);
        assert!(removed <= 1);
        assert!(!c.is_empty());
    }

    #[test]
    fn truncate_rebases_turn_ranges() {
        let mut c = make_conv();
        c.push_user("old question");
        c.push_assistant("old answer");
        c.push_user("new question");
        c.push_assistant("new answer");
        let last_turn_tokens: u64 = c.messages()[2..]
            .iter()
            .map(Message::estimated_tokens)
            .sum();
        assert_eq!(c.truncate_to_budget(last_turn_tokens), 2);
        assert_eq!(c.turn_count(), 1);
        assert_eq!(c.messages()[0].text(), "new question");
        c.pop_last_turn();
        assert!(c.is_empty());
        assert_eq!(c.turn_count(), 0);
    }

    #[test]
    fn clear_resets_messages_and_usage_anchor() {
        let mut c = make_conv();
        c.push_user("hello");
        c.record_usage(TokenUsage {
            input_tokens: 500,
            ..Default::default()
        });
        c.clear();
        assert!(c.is_empty());
        assert_eq!(c.turn_count(), 0);
        assert_eq!(c.last_input_tokens, 0);
        assert_eq!(c.total_usage.input_tokens, 500);
        c.push_user("fresh start");
        assert_eq!(c.turn_count(), 1);
    }

    #[test]
    fn clear_messages_keeps_usage_anchor() {
        let mut c = make_conv();
        c.push_user("hello");
        c.record_usage(TokenUsage {
            input_tokens: 500,
            ..Default::default()
        });
        c.clear_messages();
        assert!(c.is_empty());
        assert_eq!(c.turn_count(), 0);
        assert_eq!(c.last_input_tokens, 500);
    }

    #[test]
    fn messages_mut_allows_modification() {
        let mut c = make_conv();
        c.push_user("hello");
        c.messages_mut()[0] = Message::user("modified");
        assert_eq!(c.messages()[0].text(), "modified");
    }

    #[test]
    fn pop_last_turn_removes_trailing_user_turn() {
        let mut c = make_conv();
        c.push_user("first");
        c.push_assistant("answer");
        c.push_user("second");

        c.pop_last_turn();
        assert_eq!(c.len(), 2);
        assert_eq!(c.turn_count(), 1);
        assert_eq!(c.last().unwrap().text(), "answer");

        c.pop_last_turn();
        assert!(c.is_empty());
        assert_eq!(c.turn_count(), 0);

        c.pop_last_turn();
        assert!(c.is_empty());
    }

    #[test]
    fn pop_last_turn_strips_trailing_empty_assistant() {
        let mut c = make_conv();
        c.push_user("hi");
        c.push(Message::new(Role::Assistant, vec![]));
        c.pop_last_turn();
        assert!(c.is_empty());
        assert_eq!(c.turn_count(), 0);
    }
}
