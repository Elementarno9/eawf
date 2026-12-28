//! The tokens a Claude Run spent, read from the `result` messages of its
//! workers.
//!
//! A worker gives one result for each turn it ends, and a Run may have more
//! than one worker, so each result counts what was spent since the one
//! before it in the same process, and the counts add up. The result's
//! `modelUsage` cannot be used for that: it is the running total of the
//! session, which a resumed session, also that of a retry Run, goes on with.

use eawf_model::keys::RunKey;
use eawf_model::worker::{CacheTtl, Hello};
use eawf_store::record::{Usage, UsageQuality, UsageSource};
use serde_json::Value;

/// The lane of the Run's one agent session.
const MAIN_LANE: &str = "0";

/// The field of a result that holds what each model spent since the result
/// before it, with the replies an interrupt cut and those of subagents.
const SINCE_LAST: &str = "model_usage_since_last_result";

/// The names one reading has for its input, output, cache read and cache
/// write tokens.
type Names = [&'static str; 4];

/// The names in [`SINCE_LAST`].
const BY_MODEL: Names = [
    "inputTokens",
    "outputTokens",
    "cacheReadInputTokens",
    "cacheCreationInputTokens",
];

/// The names in `usage`.
const OF_TURN: Names = [
    "input_tokens",
    "output_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
];

/// Returns the `usage` rows of the provider message `payload` of `run`,
/// whose worker said `hello`: one for each model a `result` names, and none
/// for any other message.
///
/// A result of a Claude Code that does not name what each model spent gives
/// one row of its `usage`, the turn's own, which leaves out replies an
/// interrupt cut and those of subagents.
pub(crate) fn rows(run: &RunKey, hello: &Hello, payload: &Value) -> Vec<Usage> {
    if payload.get("type").and_then(Value::as_str) != Some("result") {
        return Vec::new();
    }
    let models = payload.get(SINCE_LAST).and_then(Value::as_object);
    match models.filter(|models| !models.is_empty()) {
        Some(models) => models
            .iter()
            .map(|(model, spent)| row(run, hello, model, spent, BY_MODEL))
            .collect(),
        None => {
            let spent = payload.get("usage").unwrap_or(&Value::Null);
            vec![row(run, hello, &hello.model_applied, spent, OF_TURN)]
        }
    }
}

/// Returns the row of the reading `spent` of `model`, whose counts have the
/// names `names`.
fn row(run: &RunKey, hello: &Hello, model: &str, spent: &Value, names: Names) -> Usage {
    let [input, output, read, written] =
        names.map(|name| spent.get(name).and_then(Value::as_u64).unwrap_or(0));
    let (write_5m, write_1h) = match hello.cache_ttl {
        CacheTtl::FiveMinutes => (written, 0),
        CacheTtl::OneHour => (0, written),
    };
    Usage {
        run: run.clone(),
        lane: MAIN_LANE.to_owned(),
        model: model.to_owned(),
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: read,
        cache_write_5m_tokens: write_5m,
        cache_write_1h_tokens: write_1h,
        cache_write_unclassed_tokens: 0,
        reasoning_tokens: 0,
        usage_source: UsageSource::ProviderReceipt,
        is_cumulative: false,
        quality: UsageQuality::Measured,
    }
}

#[cfg(test)]
mod tests {
    use eawf_model::worker::{AuthSource, CacheTtl, Hello};
    use serde_json::{Value, json};

    use super::rows;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// A model and its tokens.
    type Counted = (String, [u64; 4]);

    /// The model, input, output, cache read and one-hour cache write of each
    /// row of `payload`, none of which is a running total.
    fn read(payload: &Value) -> Result<Vec<Counted>, Box<dyn std::error::Error>> {
        let hello = Hello {
            protocol: "1.0".to_owned(),
            auth_source: AuthSource::Subscription,
            cache_ttl: CacheTtl::OneHour,
            model_applied: "model-a".to_owned(),
            effort_applied: "high".to_owned(),
            cli_version: "2.1.354".to_owned(),
            sdk_version: None,
        };
        let rows = rows(&"RUN-00000001".parse()?, &hello, payload);
        assert!(rows.iter().all(|row| !row.is_cumulative), "{rows:?}");
        Ok(rows
            .into_iter()
            .map(|row| {
                let counts = [
                    row.input_tokens,
                    row.output_tokens,
                    row.cache_read_tokens,
                    row.cache_write_1h_tokens,
                ];
                (row.model, counts)
            })
            .collect())
    }

    #[test]
    fn claude_usage_of_a_result_is_what_each_model_spent_since_the_last_one() -> TestResult {
        // An interrupted turn has no `usage`, and `modelUsage` holds the
        // turns before it.
        let interrupted = json!({
            "type": "result",
            "usage": {"input_tokens": 0, "output_tokens": 0},
            "modelUsage": {"model-a": {"inputTokens": 4500, "outputTokens": 82}},
            "model_usage_since_last_result": {
                "model-a": {
                    "inputTokens": 900, "outputTokens": 2,
                    "cacheReadInputTokens": 1000, "cacheCreationInputTokens": 7,
                },
                "model-b": {"inputTokens": 5, "outputTokens": 1},
            },
        });
        assert_eq!(
            read(&interrupted)?,
            [
                ("model-a".to_owned(), [900, 2, 1000, 7]),
                ("model-b".to_owned(), [5, 1, 0, 0]),
            ]
        );
        Ok(())
    }

    #[test]
    fn claude_usage_without_the_models_is_that_of_the_turn() -> TestResult {
        let usage = json!({
            "input_tokens": 3, "output_tokens": 4,
            "cache_read_input_tokens": 5, "cache_creation_input_tokens": 6,
        });
        for models in [Value::Null, json!({})] {
            let result = json!({
                "type": "result", "usage": usage, "model_usage_since_last_result": models,
            });
            assert_eq!(read(&result)?, [("model-a".to_owned(), [3, 4, 5, 6])]);
        }
        let bare = json!({"type": "result"});
        assert_eq!(read(&bare)?, [("model-a".to_owned(), [0; 4])]);
        assert!(read(&json!({"type": "assistant", "usage": usage}))?.is_empty());
        Ok(())
    }

    #[test]
    fn claude_usage_of_a_recorded_result_names_its_model() -> TestResult {
        let recorded = include_str!("../../tests/fixtures/claude-p/interrupt.jsonl");
        let last = recorded.lines().last().ok_or("an empty fixture")?;
        assert_eq!(
            read(&serde_json::from_str(last)?)?,
            [("claude-haiku-5-5".to_owned(), [2, 82, 4184, 869])]
        );
        Ok(())
    }
}
