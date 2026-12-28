//! Counting the turns of a Codex Run against its turn limit, which the
//! app-server has no option for.
//!
//! The hub starts one app-server turn for a Run, and that turn holds many
//! model replies. A turn of the limit is one model reply with the tool
//! calls it made, as Claude Code counts its own: the app-server reports
//! the thread's token usage once for each, after its tool calls ended.

use eawf_config::model::AtLeastOne;
use serde::Deserialize as _;
use serde_json::Value;

use crate::worker::codex::types::{
    ItemCompletedNotification, MessagePhase, ThreadItem, ThreadTokenUsageUpdatedNotification,
    method,
};

/// The notification that an item of a model reply began.
const ITEM_STARTED: &str = "item/started";

/// The turns one Codex worker took of its Run's turn limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Turns {
    limit: i64,
    taken: i64,
    /// The thread of the Run, once `thread/start` named it: a thread it
    /// opened beside that one counts no turn.
    thread: Option<String>,
    /// The thread's total tokens at the last count. The app-server repeats
    /// a usage report when only the rate limits changed.
    total: i64,
    /// Whether the reply under way called a tool, which another reply
    /// follows, since its last message without a phase.
    called: bool,
    /// Whether the reply under way gave the final answer.
    answered: bool,
}

impl Turns {
    /// Starts the count of a worker whose Run may take `limit` turns.
    pub(crate) fn new(limit: AtLeastOne) -> Self {
        Self {
            limit: limit.get(),
            taken: 0,
            thread: None,
            total: 0,
            called: false,
            answered: false,
        }
    }

    /// Returns the limit.
    pub(crate) fn limit(&self) -> i64 {
        self.limit
    }

    /// Takes in the app-server message `payload` the session forwarded.
    ///
    /// Returns whether the Run took its last turn and needs another: that
    /// turn called a tool, or a reply after it began. A Run whose last turn
    /// gives the answer is left to end by itself.
    pub(crate) fn event(&mut self, payload: &Value) -> bool {
        if self.thread.is_none() {
            self.thread = payload
                .pointer("/result/thread/id")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        let params = payload.get("params").unwrap_or(&Value::Null);
        if self.thread.is_none()
            || params.get("threadId").and_then(Value::as_str) != self.thread.as_deref()
        {
            return false;
        }
        match payload.get("method").and_then(Value::as_str) {
            Some(ITEM_STARTED) => self.taken >= self.limit,
            Some(method::ITEM_COMPLETED) => {
                if let Ok(completed) = ItemCompletedNotification::deserialize(params) {
                    self.item(&completed.item);
                }
                false
            }
            Some(method::THREAD_TOKEN_USAGE_UPDATED) => {
                ThreadTokenUsageUpdatedNotification::deserialize(params)
                    .is_ok_and(|updated| self.reply(updated.token_usage.total.total_tokens))
            }
            Some(_) | None => false,
        }
    }

    /// Notes what the completed `item` says about the reply under way.
    fn item(&mut self, item: &ThreadItem) {
        match item {
            ThreadItem::AgentMessage(message) => match message.phase {
                Some(MessagePhase::FinalAnswer) => self.answered = true,
                Some(MessagePhase::Commentary | MessagePhase::PartialAnswer) => {}
                // It may be the answer, and a call that ended before it may
                // belong to the reply before. Were it no answer, the next
                // reply is stopped as it begins.
                None => self.called = false,
            },
            ThreadItem::CommandExecution(_)
            | ThreadItem::FileChange(_)
            | ThreadItem::McpToolCall(_)
            | ThreadItem::DynamicToolCall(_)
            | ThreadItem::CollabAgentToolCall(_)
            | ThreadItem::FunctionCallOutput(_)
            | ThreadItem::ImageView(_)
            | ThreadItem::Sleep(_) => self.called = true,
            // The provider runs the first two inside the reply; the others
            // call nothing, or are no part of one.
            ThreadItem::WebSearch(_)
            | ThreadItem::ImageGeneration(_)
            | ThreadItem::UserMessage(_)
            | ThreadItem::HookPrompt(_)
            | ThreadItem::Plan(_)
            | ThreadItem::Reasoning(_)
            | ThreadItem::SubAgentActivity(_)
            | ThreadItem::EnteredReviewMode(_)
            | ThreadItem::ExitedReviewMode(_)
            | ThreadItem::ContextCompaction(_) => {}
        }
    }

    /// Counts the reply that brought the thread to `total` tokens.
    ///
    /// Returns whether the Run is over its limit.
    fn reply(&mut self, total: i64) -> bool {
        if total <= self.total {
            return false;
        }
        self.total = total;
        self.taken += 1;
        let another = self.called && !self.answered;
        (self.called, self.answered) = (false, false);
        self.taken > self.limit || (self.taken == self.limit && another)
    }
}

#[cfg(test)]
mod tests {
    use eawf_config::model::AtLeastOne;
    use serde_json::{Value, json};

    use super::Turns;

    const THREAD: &str = "thread-1";

    fn on(thread: &str, method: &str, mut params: Value) -> Value {
        params["threadId"] = json!(thread);
        params["turnId"] = json!("turn-1");
        json!({"method": method, "params": params})
    }

    fn item(item: &Value) -> Value {
        on(
            THREAD,
            "item/completed",
            json!({"completedAtMs": 1, "item": item}),
        )
    }

    fn command() -> Value {
        item(&json!({"type": "commandExecution", "id": "c"}))
    }

    fn message(phase: &str) -> Value {
        item(&json!({"type": "agentMessage", "id": "m", "text": "t", "phase": phase}))
    }

    fn started() -> Value {
        on(
            THREAD,
            "item/started",
            json!({"startedAtMs": 1, "item": {"type": "reasoning", "id": "r"}}),
        )
    }

    fn usage_of(thread: &str, total: i64) -> Value {
        let tokens = json!({
            "inputTokens": total, "cachedInputTokens": 0, "outputTokens": 0,
            "reasoningOutputTokens": 0, "totalTokens": total,
        });
        on(
            thread,
            "thread/tokenUsage/updated",
            json!({"tokenUsage": {"total": tokens, "last": tokens}}),
        )
    }

    fn usage(total: i64) -> Value {
        usage_of(THREAD, total)
    }

    /// The index of the message a worker with the limit `limit` is stopped
    /// at, once its thread started.
    fn stopped_at(limit: i64, messages: &[Value]) -> Option<usize> {
        let mut turns = Turns::new(AtLeastOne::try_from(limit).unwrap());
        assert!(!turns.event(&json!({"id": 3, "result": {"thread": {"id": THREAD}}})));
        messages.iter().position(|message| turns.event(message))
    }

    #[test]
    fn turn_limit_is_reached_once_the_calls_of_the_last_turn_ended() {
        let two = [command(), usage(10), started(), command(), usage(20)];
        assert_eq!(stopped_at(1, &two), Some(1));
        assert_eq!(stopped_at(2, &two), Some(4));
        assert_eq!(stopped_at(3, &two), None);
    }

    #[test]
    fn turn_limit_lets_the_last_turn_answer() {
        let answered = [command(), usage(10), message("final_answer"), usage(20)];
        assert_eq!(stopped_at(2, &answered), None);
        // A command left running ends while the answer is written.
        let late = [message("final_answer"), command(), usage(10)];
        assert_eq!(stopped_at(1, &late), None);
    }

    #[test]
    fn turn_limit_takes_a_last_message_without_a_phase_for_the_answer() {
        let unphased = || item(&json!({"type": "agentMessage", "id": "m", "text": "t"}));
        // The command of the first reply ends after its usage report.
        let late = [command(), usage(10), command(), unphased(), usage(20)];
        assert_eq!(stopped_at(2, &late), None);
        // A call after the message needs one more reply.
        let calls = [command(), usage(10), unphased(), command(), usage(20)];
        assert_eq!(stopped_at(2, &calls), Some(4));
        let phased = [command(), message("commentary"), usage(10)];
        assert_eq!(stopped_at(1, &phased), Some(2));
    }

    #[test]
    fn turn_limit_holds_for_a_worker_whose_messages_have_no_phase() {
        let unphased = || item(&json!({"type": "agentMessage", "id": "m", "text": "t"}));
        // Each reply calls first and speaks after, so none looks unfinished.
        let working = [command(), unphased(), usage(10), started(), usage(20)];
        assert_eq!(stopped_at(1, &working), Some(3));
        let unseen_start = [command(), unphased(), usage(10), usage(20)];
        assert_eq!(stopped_at(1, &unseen_start), Some(3));
    }

    #[test]
    fn turn_limit_stops_a_reply_that_begins_after_the_last_turn() {
        let unseen_call = [message("commentary"), usage(10), started()];
        assert_eq!(stopped_at(1, &unseen_call), Some(2));
        let unseen_start = [message("commentary"), usage(10), usage(20)];
        assert_eq!(stopped_at(1, &unseen_start), Some(2));
    }

    #[test]
    fn turn_limit_counts_no_repeated_report_and_no_other_thread() {
        let repeated = [command(), usage(10), usage(10), usage(10)];
        assert_eq!(stopped_at(2, &repeated), None);
        let other = [
            usage_of("thread-2", 10),
            usage_of("thread-2", 20),
            on("thread-2", "item/started", json!({})),
        ];
        assert_eq!(stopped_at(1, &other), None);
    }
}
