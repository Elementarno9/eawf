//! The requests and answers of `question.open`, `question.read` and
//! `question.answer`. A question set the hub opened reads as the set with
//! its questions; an imported pending action or open question reads as the
//! legacy row it is, never dressed as a question set.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::job::JobRef;
use crate::keys::{QuestionKey, QuestionSetKey};
use crate::question::{Channel, Question, QuestionSet, Resolution};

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

/// The request of `question.answer`. It names no principal: the hub seals
/// under the operator identity of the user file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionAnswerParams {
    /// The absolute working directory of the client, which selects the
    /// repository.
    pub cwd: PathBuf,
    /// The key of the question set, or of one question of it.
    pub key: String,
    /// The ids of the options picked for each question answered.
    pub option_ids: BTreeMap<QuestionKey, Vec<String>>,
    /// The labels of the options the operator adds to each question.
    pub added_options: BTreeMap<QuestionKey, Vec<String>>,
    /// The operator's free note on each question.
    pub note: BTreeMap<QuestionKey, String>,
    /// Whether every question that a bulk answer may cover takes its
    /// recommended options; an approval and a question answered in
    /// `option_ids` never do.
    pub all_recommended: bool,
    /// The questions the bulk answer leaves out.
    pub except: Vec<QuestionKey>,
    /// The surface that carries the answer.
    pub channel: Channel,
    /// The revision of the set the operator saw.
    pub expected_revision: NonZeroU32,
    /// The client's name for this request.
    pub idempotency_key: String,
}

/// The answer of `question.answer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionAnswer {
    /// The key of the set that holds the questions.
    pub set_key: QuestionSetKey,
    /// The answers taken, in the set's order, that of a question withdrawn
    /// for a revision included; empty when a bulk answer covered no question
    /// and left each open.
    pub resolutions: Vec<Resolution>,
    /// The jobs the answers started; none for a login answer, whose setting
    /// is written before the seal, nor for a plan answer, whose plan is
    /// applied before this answer is sent.
    pub jobs: Vec<JobRef>,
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
    /// The question set or question to read; `None` lists the questions. The
    /// key of a question the hub opened reads the set that holds it.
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
    /// A question set the hub opened, read by its key or by the key of one
    /// of its questions.
    Set(Box<OpenedSet>),
    /// One legacy question, read by key.
    One(LegacyQuestion),
    /// The questions of a list, read without a key.
    List(ListedQuestions),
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

/// The questions of a list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListedQuestions {
    /// The question sets the hub opened, by key.
    pub sets: Vec<OpenedSet>,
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
            serde_json::from_value(json!({"sets": [], "legacy": [{"id": "ACT-0001"}]})).unwrap();
        assert!(matches!(list, QuestionView::List(_)));
        let extra = json!({"sets": [], "legacy": [], "page": null});
        assert!(serde_json::from_value::<QuestionView>(extra).is_err());
    }
}
