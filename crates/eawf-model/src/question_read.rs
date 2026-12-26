//! The requests and answers of `question.open` and `question.read`. A
//! question set the hub opened reads as the set with its questions; an
//! imported pending action or open question reads as the legacy row it
//! is, never dressed as a question set.

use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::keys::{QuestionKey, QuestionSetKey};
use crate::question::{Question, QuestionSet};

/// The request of `question.open`. The hub gives the set and each of its
/// questions the next free key, so the keys sent only tie the questions
/// to the set's list and to each other's `depends_on`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionOpenParams {
    /// The absolute working directory of the client, which selects the
    /// repository.
    pub cwd: PathBuf,
    /// The client's name for this request.
    pub idempotency_key: String,
    /// The set to open.
    pub set: QuestionSet,
    /// Its questions, in the set's order.
    pub questions: Vec<Question>,
}

/// What `question.open` did with a set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OpenOutcome {
    /// The set is open and waits for the operator.
    Asked,
}

/// The answer of `question.open`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionOpenAnswer {
    /// The key the hub gave the set.
    pub set_key: QuestionSetKey,
    /// The keys the hub gave its questions, in the set's order.
    pub questions: Vec<QuestionKey>,
    /// What the hub did with the set.
    pub outcome: OpenOutcome,
    /// Whether this answer repeats the first answer to the same key.
    pub replayed: bool,
}

/// The request of `question.read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionReadParams {
    /// The absolute working directory of the client, which selects the
    /// repository.
    pub cwd: PathBuf,
    /// The question to read; `None` lists the questions.
    #[serde(default)]
    pub key: Option<String>,
    /// The questions a list holds: `waiting`, the default, those that wait
    /// for an answer; `sealed` the answered ones.
    #[serde(default)]
    pub status: Option<QuestionFilter>,
    /// The surface a question page is rendered for; no page is rendered
    /// for a legacy question.
    #[serde(default)]
    pub render: Render,
    /// Whether a question page carries the explanations of its terms.
    #[serde(default)]
    pub explain: bool,
}

/// Which questions a list holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum QuestionFilter {
    /// Questions that wait for an answer.
    Waiting,
    /// Questions already answered.
    Sealed,
}

/// The surface a question page is rendered for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Render {
    /// Plain text.
    Text,
    /// JSON.
    #[default]
    Json,
    /// Markdown.
    Md,
    /// An HTML page.
    Html,
    /// The Claude Code question dialog.
    ClaudeAsk,
    /// The Codex MCP form.
    McpForm,
}

/// The answer of `question.read`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum QuestionView {
    /// A question set the hub opened, read by its key.
    Set(Box<OpenedSet>),
    /// One legacy question, read by key.
    One(LegacyQuestion),
    /// The questions of a list, read without a key.
    List(LegacyQuestions),
}

/// A question set the hub opened, with its questions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OpenedSet {
    /// The set.
    pub set: QuestionSet,
    /// Its questions, in the set's order.
    pub questions: Vec<Question>,
    /// Whether no question of the set waits for an answer.
    pub done: bool,
}

/// One legacy question.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LegacyQuestion {
    /// The pending action or open question row as the importer stored it.
    pub legacy: Value,
    /// Whether it no longer waits for an answer.
    pub done: bool,
}

/// The legacy questions of a list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LegacyQuestions {
    /// The rows as the importer stored them: the pending actions, then
    /// the open questions, each by key.
    pub legacy: Vec<Value>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::QuestionView;

    #[test]
    fn question_view_reads_one_question_or_a_list_by_shape() {
        let one: QuestionView =
            serde_json::from_value(json!({"legacy": {"id": "ACT-0001"}, "done": false})).unwrap();
        assert!(matches!(one, QuestionView::One(_)));
        let list: QuestionView =
            serde_json::from_value(json!({"legacy": [{"id": "ACT-0001"}]})).unwrap();
        assert!(matches!(list, QuestionView::List(_)));
        let extra = json!({"legacy": [], "page": null});
        assert!(serde_json::from_value::<QuestionView>(extra).is_err());
    }
}
