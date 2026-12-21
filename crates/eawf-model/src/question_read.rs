//! The request and answer of `question.read`. Until the store holds
//! question set records, the questions read are the imported pending
//! actions and open questions, answered as the legacy rows they are and
//! never dressed as a question set.

use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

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
    /// One question, read by key.
    One(LegacyQuestion),
    /// The questions of a list, read without a key.
    List(LegacyQuestions),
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
