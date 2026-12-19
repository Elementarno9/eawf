//! The read verbs of `eawf config`: list, get, explain, check and schema,
//! their exit statuses, their text renderings and their `--json`
//! envelopes.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use eawf_config::catalogue::{CATALOGUE, Catalogue, Group, Retired};
use eawf_config::load::{LayerInputs, LayerText};
use eawf_config::verbs::{self, FileScope, FindingCode, LayerName, Outcome, Ratchet};
use eawf_model::error::{ErrorCode, ExitCode, RefusalEnvelope, render_json};
use eawf_model::schema;
use toml::Value;

const USER: &str = "config.toml";
const REPOSITORY: &str = ".ea/config.toml";
const LOCAL: &str = ".ea/local/config.toml";

const FOUR_USER: &str = include_str!("fixtures/verbs/user.toml");
const FOUR_REPOSITORY: &str = include_str!("fixtures/verbs/repository.toml");
const FOUR_LOCAL: &str = include_str!("fixtures/verbs/local.toml");
const CLEAN_USER: &str = include_str!("fixtures/verbs/user_clean.toml");

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/verbs")
}

fn bless() -> bool {
    std::env::var_os("EAWF_BLESS").is_some_and(|value| value == "1")
}

/// The layer files of one call; a file left `None` does not exist.
fn inputs<'a>(
    user: Option<&'a str>,
    repository: Option<&'a str>,
    local: Option<&'a str>,
) -> LayerInputs<'a> {
    LayerInputs {
        user: user.map(|text| LayerText { file: USER, text }),
        repository: repository.map(|text| LayerText {
            file: REPOSITORY,
            text,
        }),
        local: local.map(|text| LayerText { file: LOCAL, text }),
    }
}

/// The built-in layer and the three files of the four-layer fixture.
fn four_layers() -> LayerInputs<'static> {
    inputs(Some(FOUR_USER), Some(FOUR_REPOSITORY), Some(FOUR_LOCAL))
}

fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

/// The result of a verb that succeeded, after checking its exit and
/// operation; `None` when it was refused.
fn result<T: std::fmt::Debug>(outcome: Outcome<T>, operation: &str, exit: ExitCode) -> Option<T> {
    assert_eq!(outcome.exit, exit, "{outcome:?}");
    let envelope = outcome.document.ok()?;
    assert_eq!(envelope.operation, operation);
    Some(envelope.result)
}

/// The refusal of a verb that was refused, after checking its exit; `None`
/// when it succeeded.
fn refusal<T: std::fmt::Debug>(outcome: Outcome<T>) -> Option<RefusalEnvelope> {
    assert_eq!(outcome.exit, ExitCode::ValidationError, "{outcome:?}");
    outcome.document.err()
}

fn string(text: &str) -> Option<Value> {
    Some(Value::String(text.to_owned()))
}

mod config_verb_list {
    use super::*;

    #[test]
    fn lists_every_key_with_its_columns() {
        let listing = result(
            verbs::list(&CATALOGUE, &four_layers(), &env(&[]), None),
            "config list",
            ExitCode::Ok,
        )
        .unwrap();
        assert_eq!(listing.keys.len(), 78);
        let catalogue_keys: Vec<&str> = CATALOGUE.settings.iter().map(|s| s.key).collect();
        let listed_keys: Vec<&str> = listing.keys.iter().map(|row| row.key).collect();
        assert_eq!(listed_keys, catalogue_keys);
        for row in &listing.keys {
            assert!(!row.scope.is_empty(), "{row:?}");
            assert!(!row.value_type.is_empty(), "{row:?}");
            assert!(!row.default.is_empty(), "{row:?}");
            assert!(!row.reader.is_empty(), "{row:?}");
            let expected = if row.key.contains("<p>") { 2 } else { 1 };
            assert_eq!(row.values.len(), expected, "{row:?}");
        }

        let accept = listing
            .keys
            .iter()
            .find(|row| row.key == "approvals.accept")
            .unwrap();
        assert_eq!(accept.scope, "guarded");
        assert_eq!(accept.value_type, "one of ask, auto_when_green");
        assert_eq!(accept.default, "\"ask\"");
        assert_eq!(accept.values[0].value, string("ask"));
        assert_eq!(accept.values[0].layer.layer, LayerName::User);
        assert_eq!(accept.values[0].layer.file.as_deref(), Some(USER));
        assert_eq!(accept.values[0].layer.line, Some(5));

        let theme = listing
            .keys
            .iter()
            .find(|row| row.key == "statusline.theme")
            .unwrap();
        assert_eq!(theme.values[0].value, string("catppuccin-latte"));
        assert_eq!(theme.values[0].layer.layer, LayerName::Local);

        let auth = listing
            .keys
            .iter()
            .find(|row| row.key == "accounts.<p>.auth")
            .unwrap();
        let spelled: Vec<&str> = auth.values.iter().map(|v| v.key.as_str()).collect();
        assert_eq!(spelled, ["accounts.claude.auth", "accounts.codex.auth"]);
        assert_eq!(auth.values[0].value, None);
        assert_eq!(auth.default, "unset for claude; \"subscription\" for codex");

        let max_runs = listing
            .keys
            .iter()
            .find(|row| row.key == "hub.max_runs")
            .unwrap();
        assert_eq!(max_runs.values[0].layer.layer, LayerName::Builtin);
        assert_eq!(max_runs.values[0].value, Some(Value::Integer(4)));
        assert_eq!(max_runs.value_type, "integer at least 1");
    }

    #[test]
    fn group_approvals_lists_exactly_its_ten_keys() {
        let listing = result(
            verbs::list(
                &CATALOGUE,
                &four_layers(),
                &env(&[]),
                Some(Group::Approvals),
            ),
            "config list",
            ExitCode::Ok,
        )
        .unwrap();
        let keys: Vec<&str> = listing.keys.iter().map(|row| row.key).collect();
        assert_eq!(
            keys,
            [
                "approvals.plan",
                "approvals.plan_auto_max_eu",
                "approvals.ship_open",
                "approvals.accept",
                "approvals.prerelease",
                "approvals.forks",
                "approvals.forks_window_minutes",
                "approvals.fix_loop.max_rounds",
                "approvals.fix_loop.effort_percent",
                "approvals.budget_overrun",
            ]
        );
    }

    #[test]
    fn json_is_the_sorted_success_envelope() {
        let outcome = verbs::list(&CATALOGUE, &four_layers(), &env(&[]), None);
        let json = render_json(&outcome.document.unwrap()).unwrap();
        assert!(
            json.starts_with(
                "{\n  \"operation\": \"config list\",\n  \"result\": {\n    \"keys\": ["
            ),
            "{json}"
        );
        assert!(
            json.ends_with("\n    ]\n  },\n  \"status\": \"ok\"\n}"),
            "{json}"
        );
        // The fields of each row sit at an indent of 8.
        for field in ["key", "scope", "type", "default", "reader", "values"] {
            let column = format!("\n        \"{field}\": ");
            assert_eq!(json.matches(&column).count(), 78, "{field}");
        }

        let approvals = verbs::list(
            &CATALOGUE,
            &four_layers(),
            &env(&[]),
            Some(Group::Approvals),
        );
        let rendered = format!("{}\n", render_json(&approvals.document.unwrap()).unwrap());
        let golden = fixtures().join("list_approvals.json");
        if bless() {
            fs::write(&golden, &rendered).unwrap();
        }
        assert_eq!(rendered, fs::read_to_string(&golden).unwrap());
    }

    #[test]
    fn text_prints_one_line_per_spelled_key() {
        let listing = result(
            verbs::list(&CATALOGUE, &four_layers(), &env(&[]), None),
            "config list",
            ExitCode::Ok,
        )
        .unwrap();
        let text = listing.to_string();
        assert_eq!(text.lines().count(), 82);
        assert!(
            text.contains(
                "approvals.accept = \"ask\"  [user config.toml:5]  scope guarded; type one of ask, auto_when_green; default \"ask\"; reader "
            ),
            "{text}"
        );
    }

    #[test]
    fn refuses_a_layer_that_does_not_load() {
        let refused = refusal(verbs::list(
            &CATALOGUE,
            &inputs(
                None,
                None,
                Some(include_str!("fixtures/verbs/check_local.toml")),
            ),
            &env(&[]),
            None,
        ))
        .unwrap();
        assert_eq!(refused.operation, "config list");
        assert_eq!(refused.errors.len(), 1);
        assert_eq!(refused.errors[0].code, ErrorCode::ConfigLayerRefused);
        assert_eq!(
            refused.errors[0].entity_ref.as_deref(),
            Some("local.scratch_root")
        );
    }
}

mod config_verb_get {
    use super::*;

    #[test]
    fn prints_the_ratcheted_value() {
        let got = result(
            verbs::get(&CATALOGUE, &four_layers(), &env(&[]), "approvals.accept"),
            "config get",
            ExitCode::Ok,
        )
        .unwrap();
        assert_eq!(got.value, string("ask"));
        assert_eq!(got.to_string(), "ask\n");
    }

    #[test]
    fn prints_unset_and_the_builtin_default_on_a_clean_user_file() {
        let clean = inputs(Some(CLEAN_USER), None, None);
        let auth = result(
            verbs::get(&CATALOGUE, &clean, &env(&[]), "accounts.claude.auth"),
            "config get",
            ExitCode::Ok,
        )
        .unwrap();
        assert_eq!(auth.value, None);
        assert_eq!(auth.to_string(), "unset\n");
        let max_runs = result(
            verbs::get(&CATALOGUE, &clean, &env(&[]), "hub.max_runs"),
            "config get",
            ExitCode::Ok,
        )
        .unwrap();
        assert_eq!(max_runs.to_string(), "4\n");
    }

    #[test]
    fn prints_a_list_as_its_toml_literal() {
        let got = result(
            verbs::get(
                &CATALOGUE,
                &inputs(None, None, None),
                &env(&[]),
                "providers.codex.models",
            ),
            "config get",
            ExitCode::Ok,
        )
        .unwrap();
        assert_eq!(got.to_string(), "[\"gpt-6.1-sol\", \"gpt-6.1-terra\"]\n");
    }

    #[test]
    fn refuses_an_unknown_key_with_exit_2_naming_the_nearest_key() {
        let refused =
            refusal(verbs::get(&CATALOGUE, &four_layers(), &env(&[]), "foo.bar")).unwrap();
        assert_eq!(refused.operation, "config get");
        assert_eq!(refused.exit, ExitCode::ValidationError);
        assert_eq!(refused.errors[0].code, ErrorCode::SchemaValidationFailed);
        assert_eq!(refused.errors[0].entity_ref.as_deref(), Some("foo.bar"));
        assert!(
            refused.errors[0].message.contains("nearest valid key: "),
            "{:?}",
            refused.errors[0]
        );

        let refused = refusal(verbs::get(
            &CATALOGUE,
            &four_layers(),
            &env(&[]),
            "research.default_depth",
        ))
        .unwrap();
        assert!(
            refused.errors[0]
                .message
                .ends_with("nearest valid key: research.default_rounds"),
            "{:?}",
            refused.errors[0]
        );
    }

    #[test]
    fn refuses_an_empty_key_and_a_provider_pattern() {
        for key in ["", "providers.<p>.models", "approvals"] {
            let refused = refusal(verbs::get(&CATALOGUE, &four_layers(), &env(&[]), key)).unwrap();
            assert_eq!(
                refused.errors[0].code,
                ErrorCode::SchemaValidationFailed,
                "{key}"
            );
        }
    }

    #[test]
    fn json_is_the_success_envelope() {
        let outcome = verbs::get(&CATALOGUE, &four_layers(), &env(&[]), "hub.max_runs");
        assert_eq!(
            render_json(&outcome.document.unwrap()).unwrap(),
            "{\n  \"operation\": \"config get\",\n  \"result\": {\n    \"key\": \"hub.max_runs\",\n    \"value\": 4\n  },\n  \"status\": \"ok\"\n}"
        );
    }
}

mod config_verb_explain {
    use super::*;

    #[test]
    fn shows_the_winner_with_file_and_line_and_the_repository_recommendation() {
        let explained = result(
            verbs::explain(&CATALOGUE, &four_layers(), &env(&[]), "approvals.accept"),
            "config explain",
            ExitCode::Ok,
        )
        .unwrap();
        assert_eq!(explained.value, string("ask"));
        assert_eq!(explained.winner.layer, LayerName::User);
        assert_eq!(explained.winner.file.as_deref(), Some(USER));
        assert_eq!(explained.winner.line, Some(5));
        assert_eq!(explained.overridden.len(), 1);
        assert_eq!(explained.overridden[0].layer.layer, LayerName::Builtin);
        assert_eq!(explained.ratchet.len(), 1);
        assert_eq!(explained.ratchet[0].outcome, Ratchet::HeldLooser);
        let recommendation = explained.recommendation.clone().unwrap();
        assert_eq!(recommendation.layer.layer, LayerName::Repository);
        assert_eq!(recommendation.layer.file.as_deref(), Some(REPOSITORY));
        assert_eq!(recommendation.layer.line, Some(8));
        assert_eq!(recommendation.value.as_str(), Some("auto_when_green"));
        assert!(
            explained.reader.starts_with("eawf-hub acceptance question"),
            "{explained:?}"
        );

        let text = explained.to_string();
        assert!(text.starts_with("approvals.accept = \"ask\"\n"), "{text}");
        assert!(
            text.contains("  winner      user config.toml:5\n"),
            "{text}"
        );
        assert!(text.contains("  overridden  builtin \"ask\"\n"), "{text}");
        assert!(
            text.contains(
                "  repository recommends \"auto_when_green\" (.ea/config.toml:8): looser, not applied\n"
            ),
            "{text}"
        );
        assert!(
            text.contains("  reader      eawf-hub acceptance question"),
            "{text}"
        );
    }

    #[test]
    fn shows_trusting_held_under_standard_for_the_jail_profile() {
        let explained = result(
            verbs::explain(&CATALOGUE, &four_layers(), &env(&[]), "jail.profile"),
            "config explain",
            ExitCode::Ok,
        )
        .unwrap();
        assert_eq!(explained.value, string("standard"));
        assert_eq!(explained.winner.layer, LayerName::User);
        assert_eq!(explained.winner.line, Some(8));
        let recommendation = explained.recommendation.clone().unwrap();
        assert_eq!(recommendation.value.as_str(), Some("trusting"));
        assert_eq!(recommendation.layer.line, Some(11));
        assert!(!explained.reader.is_empty());
        assert!(
            explained.to_string().contains(
                "  repository recommends \"trusting\" (.ea/config.toml:11): looser, not applied\n"
            ),
            "{explained}"
        );
    }

    #[test]
    fn shows_an_applied_tightening_without_a_recommendation() {
        let explained = result(
            verbs::explain(
                &CATALOGUE,
                &inputs(
                    Some(FOUR_USER),
                    Some(include_str!("fixtures/verbs/repository_tightens.toml")),
                    None,
                ),
                &env(&[]),
                "jail.profile",
            ),
            "config explain",
            ExitCode::Ok,
        )
        .unwrap();
        assert_eq!(explained.value, string("strict"));
        assert_eq!(explained.winner.layer, LayerName::Repository);
        assert_eq!(explained.ratchet[0].outcome, Ratchet::Applied);
        assert_eq!(explained.recommendation, None);
        assert!(
            explained
                .to_string()
                .contains("  ratchet     repository \"strict\" (.ea/config.toml:10): applied\n"),
            "{explained}"
        );
    }

    #[test]
    fn names_an_overriding_variable_as_layer_env() {
        let explained = result(
            verbs::explain(
                &CATALOGUE,
                &four_layers(),
                &env(&[("EAWF_STATUSLINE_THEME", "dark")]),
                "statusline.theme",
            ),
            "config explain",
            ExitCode::Ok,
        )
        .unwrap();
        assert_eq!(explained.value, string("catppuccin-mocha"));
        assert_eq!(explained.winner.layer, LayerName::Env);
        assert_eq!(explained.winner.variable, Some("EAWF_STATUSLINE_THEME"));
        let lower: Vec<LayerName> = explained.overridden.iter().map(|v| v.layer.layer).collect();
        assert_eq!(lower, [LayerName::Builtin, LayerName::Local]);
        assert!(
            explained
                .to_string()
                .contains("  winner      env EAWF_STATUSLINE_THEME\n"),
            "{explained}"
        );
    }

    #[test]
    fn refuses_an_unknown_key_with_exit_2() {
        let refused = refusal(verbs::explain(
            &CATALOGUE,
            &four_layers(),
            &env(&[]),
            "foo.bar",
        ))
        .unwrap();
        assert_eq!(refused.operation, "config explain");
        assert_eq!(refused.errors[0].code, ErrorCode::SchemaValidationFailed);
        assert_eq!(refused.errors[0].entity_ref.as_deref(), Some("foo.bar"));
    }

    #[test]
    fn json_names_the_ratchet_outcome() {
        let outcome = verbs::explain(&CATALOGUE, &four_layers(), &env(&[]), "approvals.accept");
        let json = render_json(&outcome.document.unwrap()).unwrap();
        assert!(json.contains("\"outcome\": \"held_looser\""), "{json}");
        assert!(json.contains("\"operation\": \"config explain\""), "{json}");
        assert!(json.contains("\"recommendation\": {"), "{json}");
    }
}

mod config_verb_check {
    use super::*;

    const RETIRED: [Retired; 1] = [Retired {
        key: "flow.budget.enforce",
        reason: "the budget interlock replaces it",
        since: "0.1.0",
    }];

    const WITH_RETIRED: Catalogue<'static> = Catalogue {
        settings: CATALOGUE.settings,
        renamed: &[],
        retired: &RETIRED,
    };

    #[test]
    fn is_clean_on_a_valid_four_layer_fixture() {
        let report = result(
            verbs::check(
                &WITH_RETIRED,
                &inputs(
                    Some(FOUR_USER),
                    Some(include_str!("fixtures/verbs/repository_tightens.toml")),
                    Some(FOUR_LOCAL),
                ),
            ),
            "config check",
            ExitCode::Ok,
        )
        .unwrap();
        assert_eq!(report.findings, []);
        assert_eq!(report.to_string(), "no findings\n");
    }

    #[test]
    fn is_clean_without_any_file() {
        let report = result(
            verbs::check(&CATALOGUE, &inputs(None, None, None)),
            "config check",
            ExitCode::Ok,
        )
        .unwrap();
        assert_eq!(report.findings, []);
    }

    #[test]
    fn lists_the_four_finding_kinds_with_file_and_line_and_exit_2() {
        let report = result(
            verbs::check(
                &WITH_RETIRED,
                &inputs(
                    Some(include_str!("fixtures/verbs/check_user.toml")),
                    Some(include_str!("fixtures/verbs/check_repository.toml")),
                    Some(include_str!("fixtures/verbs/check_local.toml")),
                ),
            ),
            "config check",
            ExitCode::ValidationError,
        )
        .unwrap();
        let found: Vec<(&str, &str, Option<usize>)> = report
            .findings
            .iter()
            .map(|finding| (finding.code.as_str(), finding.file.as_str(), finding.line))
            .collect();
        assert_eq!(
            found,
            [
                ("schema_validation_failed", USER, Some(3)),
                ("config_key_retired", REPOSITORY, Some(3)),
                ("config_layer_refused", LOCAL, Some(2)),
                ("config_ratchet_held_looser", REPOSITORY, Some(4)),
            ]
        );
        assert_eq!(
            report.findings[0].code,
            FindingCode::Refused(ErrorCode::SchemaValidationFailed)
        );
        assert_eq!(report.findings[3].code, FindingCode::HeldLooser);
        let text = report.to_string();
        assert!(
            text.contains(".ea/config.toml:4: config_ratchet_held_looser: approvals.accept = \"auto_when_green\""),
            "{text}"
        );
        let json = render_json(
            &verbs::check(
                &WITH_RETIRED,
                &inputs(
                    None,
                    Some(include_str!("fixtures/verbs/check_repository.toml")),
                    None,
                ),
            )
            .document
            .unwrap(),
        )
        .unwrap();
        assert!(json.contains("\"code\": \"config_key_retired\""), "{json}");
        assert!(
            json.contains("\"code\": \"config_ratchet_held_looser\""),
            "{json}"
        );
    }

    #[test]
    fn reports_each_unknown_key_of_a_table_once() {
        let report = result(
            verbs::check(
                &CATALOGUE,
                &inputs(
                    Some(include_str!("fixtures/verbs/check_unknown_table.toml")),
                    None,
                    None,
                ),
            ),
            "config check",
            ExitCode::ValidationError,
        )
        .unwrap();
        let lines: Vec<Option<usize>> = report.findings.iter().map(|f| f.line).collect();
        assert_eq!(lines, [Some(4), Some(5)]);
    }

    #[test]
    fn reports_a_file_without_schema_version_once() {
        let report = result(
            verbs::check(
                &CATALOGUE,
                &inputs(None, None, Some("statusline.theme = \"ansi\"\n")),
            ),
            "config check",
            ExitCode::ValidationError,
        )
        .unwrap();
        assert_eq!(report.findings.len(), 1, "{report:?}");
        assert_eq!(
            report.findings[0].code,
            FindingCode::Refused(ErrorCode::SchemaValidationFailed)
        );
    }

    #[test]
    fn reports_the_keys_before_a_value_that_fails_its_type() {
        let text = "schema_version = \"2.0\"\nfoo = 1\nhub.max_runs = \"many\"\n";
        let report = result(
            verbs::check(&CATALOGUE, &inputs(Some(text), None, None)),
            "config check",
            ExitCode::ValidationError,
        )
        .unwrap();
        let lines: Vec<Option<usize>> = report.findings.iter().map(|f| f.line).collect();
        assert_eq!(lines, [Some(2), Some(3)], "{report:?}");
    }
}

mod config_verb_schema {
    use super::*;

    const SCOPES: [(FileScope, &str); 3] = [
        (FileScope::User, "user"),
        (FileScope::Repo, "repo"),
        (FileScope::Local, "local"),
    ];

    fn checked_in(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../schemas/config")
            .join(format!("{name}.schema.json"))
    }

    #[test]
    fn every_object_is_closed() {
        for (scope, name) in SCOPES {
            let generated = verbs::schema(scope);
            assert_eq!(
                schema::closed_objects(generated.as_value()),
                Vec::<String>::new(),
                "{name}"
            );
        }
    }

    #[test]
    fn matches_the_checked_in_copies() {
        for (scope, name) in SCOPES {
            let rendered = schema::render(&verbs::schema(scope));
            let path = checked_in(name);
            if bless() {
                fs::write(&path, &rendered).unwrap();
            }
            assert_eq!(
                rendered,
                fs::read_to_string(&path).unwrap(),
                "schemas/config/{name}.schema.json differs; run the test with EAWF_BLESS=1"
            );
        }
    }

    #[test]
    fn each_scope_has_its_own_schema() {
        let user = schema::render(&verbs::schema(FileScope::User));
        let repo = schema::render(&verbs::schema(FileScope::Repo));
        let local = schema::render(&verbs::schema(FileScope::Local));
        assert!(user.contains("\"projects\": {"));
        assert!(!repo.contains("\"projects\": {"));
        assert!(!local.contains("\"projects\": {"));
        assert!(repo.contains("\"title\": \"RepositoryFile\""));
        assert_ne!(repo, local);
    }
}
