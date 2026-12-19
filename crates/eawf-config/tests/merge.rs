//! The layer merge: precedence with provenance, the map, list and route
//! rules, the guarded-key ratchet and its strictness orders, and the named
//! environment overrides.

use std::collections::BTreeMap;

use eawf_config::catalogue::{CATALOGUE, Catalogue, DefaultValue, Guard, Layer, ValueType};
use eawf_config::load::{self, LayerInputs, LayerText, LoadError};
use eawf_config::merge::{
    self, Effective, Position, RatchetOutcome, RatchetStep, Setter, Source, Strictness,
};
use toml::Value;

const USER: &str = "config.toml";
const REPOSITORY: &str = ".ea/config.toml";
const LOCAL: &str = ".ea/local/config.toml";

/// The layer files of one resolution; a file left `None` does not exist.
#[derive(Debug, Clone, Copy, Default)]
struct Files<'a> {
    user: Option<&'a str>,
    repository: Option<&'a str>,
    local: Option<&'a str>,
}

fn resolve(files: Files<'_>, env: &[(&str, &str)]) -> Result<Effective, LoadError> {
    resolve_with(&CATALOGUE, files, env)
}

fn resolve_with(
    catalogue: &Catalogue<'_>,
    files: Files<'_>,
    env: &[(&str, &str)],
) -> Result<Effective, LoadError> {
    let Files {
        user,
        repository,
        local,
    } = files;
    let inputs = LayerInputs {
        user: user.map(|text| LayerText { file: USER, text }),
        repository: repository.map(|text| LayerText {
            file: REPOSITORY,
            text,
        }),
        local: local.map(|text| LayerText { file: LOCAL, text }),
    };
    let layers = load::layers(catalogue, &inputs)?;
    let env: BTreeMap<String, String> = env
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    Ok(merge::resolve(catalogue, &layers, &env))
}

fn at(file: &str, line: usize) -> Position {
    Position {
        file: file.to_owned(),
        line,
    }
}

fn text(value: &str) -> Value {
    Value::String(value.to_owned())
}

fn set(source: Source, value: Value) -> Setter {
    Setter { source, value }
}

fn builtin(value: Value) -> Setter {
    set(Source::Builtin, value)
}

/// Parses one TOML literal, such as `["tag"]`.
fn literal(text: &str) -> Option<Value> {
    toml::from_str::<toml::Table>(&format!("v = {text}"))
        .ok()?
        .remove("v")
}

fn step(setter: Setter, outcome: RatchetOutcome) -> RatchetStep {
    RatchetStep { setter, outcome }
}

/// A user file with `lines` after its `schema_version` line, so the first
/// of them is on line 2.
fn user_file(lines: &[&str]) -> String {
    file(&["schema_version = \"2.0\""], lines)
}

/// A repository file of project `code` with `lines` from line 3 on.
fn repository_file(code: &str, lines: &[&str]) -> String {
    let code = format!("project.code = \"{code}\"");
    file(&["schema_version = \"2.0\"", &code], lines)
}

/// A local file with `lines` from line 2 on.
fn local_file(lines: &[&str]) -> String {
    user_file(lines)
}

/// `Some(text)`, or `None` for an empty text, which stands for an absent
/// file.
fn present(text: &str) -> Option<&str> {
    (!text.is_empty()).then_some(text)
}

fn file(head: &[&str], lines: &[&str]) -> String {
    head.iter()
        .chain(lines)
        .map(|line| format!("{line}\n"))
        .collect()
}

mod config_merge_precedence {
    use super::*;

    #[test]
    fn takes_the_highest_layer_and_names_its_file_line_and_every_overridden_value() {
        let user = user_file(&[
            "dispatch.driver = \"session\"",
            "vcs.coauthor.mode = \"disabled\"",
        ]);
        let repository = repository_file(
            "ABC",
            &[
                "dispatch.driver = \"hub\"",
                "vcs.coauthor.mode = \"runtime\"",
            ],
        );
        let local = local_file(&[
            "dispatch.driver = \"session\"",
            "vcs.coauthor.mode = \"disabled\"",
        ]);
        let files = Files {
            user: Some(&user),
            repository: Some(&repository),
            local: Some(&local),
        };
        let effective =
            resolve(files, &[("EAWF_COAUTHOR_MODE", "runtime")]).expect("the layers load");

        let mode = &effective.settings["vcs.coauthor.mode"];
        assert_eq!(mode.value, Some(text("runtime")));
        assert_eq!(mode.winner, Source::Env("EAWF_COAUTHOR_MODE"));
        assert_eq!(
            mode.overridden,
            vec![
                builtin(text("runtime")),
                set(Source::User(at(USER, 3)), text("disabled")),
                set(Source::Repository(at(REPOSITORY, 4)), text("runtime")),
                set(Source::Local(at(LOCAL, 3)), text("disabled")),
            ]
        );
        assert!(mode.ratchet.is_empty());

        let driver = &effective.settings["dispatch.driver"];
        assert_eq!(driver.value, Some(text("session")));
        assert_eq!(driver.winner, Source::Local(at(LOCAL, 2)));
        assert_eq!(
            driver.overridden,
            vec![
                builtin(text("hub")),
                set(Source::User(at(USER, 2)), text("session")),
                set(Source::Repository(at(REPOSITORY, 3)), text("hub")),
            ]
        );
    }

    #[test]
    fn falls_back_to_the_next_layer_down_and_to_the_built_in_value() {
        let user = user_file(&["dispatch.driver = \"session\""]);
        let repository = repository_file("ABC", &["dispatch.driver = \"hub\""]);
        let files = Files {
            user: Some(&user),
            repository: Some(&repository),
            local: None,
        };
        let effective = resolve(files, &[]).expect("the layers load");
        let driver = &effective.settings["dispatch.driver"];
        assert_eq!(driver.winner, Source::Repository(at(REPOSITORY, 3)));
        assert_eq!(driver.value, Some(text("hub")));

        let effective = resolve(Files::default(), &[]).expect("no file loads");
        let driver = &effective.settings["dispatch.driver"];
        assert_eq!(driver.winner, Source::Builtin);
        assert_eq!(driver.value, Some(text("hub")));
        assert!(driver.overridden.is_empty());
        let auth = &effective.settings["accounts.claude.auth"];
        assert_eq!((&auth.winner, &auth.value), (&Source::Builtin, &None));
        assert_eq!(
            effective.settings["accounts.codex.auth"].value,
            Some(text("subscription"))
        );
    }

    #[test]
    fn deep_merges_a_map_key_by_key() {
        let repository = repository_file("ABC", &["routing.fallback = { on = [\"entitlement\"] }"]);
        let user = user_file(&["statusline.limit_scale = { Opus = 0.25 }"]);
        let local = local_file(&["statusline.limit_scale = { Fable = 0.75 }"]);
        let files = Files {
            user: Some(&user),
            repository: Some(&repository),
            local: Some(&local),
        };
        let effective = resolve(files, &[]).expect("the layers load");

        let fallback = &effective.settings["routing.fallback"];
        assert_eq!(
            fallback.value,
            literal("{ on = [\"entitlement\"], to = [\"codex\", \"claude\"] }")
        );
        assert_eq!(fallback.winner, Source::Repository(at(REPOSITORY, 3)));
        assert_eq!(
            fallback.entries["on"].winner,
            Source::Repository(at(REPOSITORY, 3))
        );
        assert_eq!(
            fallback.entries["on"].overridden,
            vec![builtin(
                literal("[\"rate_limited\", \"unavailable\"]").expect("a literal")
            )]
        );
        assert_eq!(fallback.entries["to"].winner, Source::Builtin);

        let scales = &effective.settings["statusline.limit_scale"];
        let scale = |name: &str| {
            scales
                .value
                .as_ref()
                .and_then(|value| value.get(name))
                .and_then(Value::as_float)
        };
        assert!(scale("Fable").is_some_and(|f| (f - 0.75).abs() < 1e-9));
        assert!(scale("Opus").is_some_and(|f| (f - 0.25).abs() < 1e-9));
        assert_eq!(scales.winner, Source::Local(at(LOCAL, 2)));
        assert_eq!(scales.entries["Fable"].winner, Source::Local(at(LOCAL, 2)));
        assert_eq!(scales.entries["Fable"].overridden.len(), 1);
        assert_eq!(
            scales.entries["Fable"].overridden[0].source,
            Source::Builtin
        );
        assert_eq!(scales.entries["Opus"].winner, Source::User(at(USER, 2)));
        let sources: Vec<&Source> = scales.overridden.iter().map(|s| &s.source).collect();
        assert_eq!(sources, [&Source::Builtin, &Source::User(at(USER, 2))]);
    }

    #[test]
    fn replaces_a_user_list_with_the_repository_list_and_never_appends() {
        let user = user_file(&["release.targets = [\"github\", \"npm\"]"]);
        let repository = repository_file("ABC", &["release.targets = [\"tag\"]"]);
        let files = Files {
            user: Some(&user),
            repository: Some(&repository),
            local: None,
        };
        let effective = resolve(files, &[]).expect("the layers load");
        let targets = &effective.settings["release.targets"];
        assert_eq!(targets.value, literal("[\"tag\"]"));
        assert_eq!(targets.winner, Source::Repository(at(REPOSITORY, 3)));
        assert_eq!(
            targets.overridden,
            vec![
                builtin(literal("[]").expect("a literal")),
                set(
                    Source::User(at(USER, 2)),
                    literal("[\"github\", \"npm\"]").expect("a literal")
                ),
            ]
        );
        assert!(targets.entries.is_empty());
    }

    #[test]
    fn replaces_a_route_selector_value_as_a_whole() {
        let user = user_file(&[
            "routing.routes.implement = { provider = \"claude\", model = \"claude-opus-5-5\", effort = \"high\", max_turns = 9 }",
        ]);
        let repository = repository_file(
            "ABC",
            &[
                "",
                "[routing.routes]",
                "implement = { provider = \"codex\", model = \"gpt-6.1-sol\", effort = \"low\" }",
                "",
                "[[routing.routes.review]]",
                "provider = \"codex\"",
                "model = \"gpt-6.1-sol\"",
                "effort = \"high\"",
            ],
        );
        let files = Files {
            user: Some(&user),
            repository: Some(&repository),
            local: None,
        };
        let effective = resolve(files, &[]).expect("the layers load");
        let routes = &effective.settings["routing.routes"];
        let implement = &routes.entries["implement"];
        assert_eq!(
            implement.value,
            literal("{ provider = \"codex\", model = \"gpt-6.1-sol\", effort = \"low\" }")
        );
        let Source::Repository(position) = &implement.winner else {
            unreachable!("implement is won by {:?}", implement.winner);
        };
        assert_eq!(position.file, REPOSITORY);
        let sources: Vec<&Source> = implement.overridden.iter().map(|s| &s.source).collect();
        assert_eq!(sources, [&Source::Builtin, &Source::User(at(USER, 2))]);

        let review = routes.entries["review"].value.as_ref();
        let review = review.and_then(Value::as_array).map(Vec::len);
        assert_eq!(review, Some(1), "the list replaced the built-in pair");
        assert_eq!(routes.entries["default"].winner, Source::Builtin);
        let merged = routes.value.as_ref().and_then(Value::as_table);
        assert_eq!(merged.map(|table| table.len()), Some(7));
    }

    #[test]
    fn resolves_every_key_from_the_layer_that_sets_it() {
        for setting in CATALOGUE.settings {
            if matches!(setting.key, "schema_version" | "project.code") {
                continue;
            }
            for (key, sample) in samples(setting.key, setting.default, setting.value_type) {
                let expected = literal(&sample).expect("a literal");
                let line = format!("{key} = {sample}");
                for layer in setting.layers {
                    let (user, repository, local, source);
                    match layer {
                        Layer::User => {
                            user = user_file(&[&line]);
                            (repository, local) = (String::new(), String::new());
                            source = Source::User(at(USER, 2));
                        }
                        Layer::Project => {
                            user = user_file(&[&format!("projects.ABC.{line}")]);
                            repository = repository_file("ABC", &[]);
                            local = String::new();
                            source = Source::Project(at(USER, 2));
                        }
                        Layer::Repository => {
                            repository = repository_file("ABC", &[&line]);
                            (user, local) = (String::new(), String::new());
                            source = Source::Repository(at(REPOSITORY, 3));
                        }
                        Layer::Local => {
                            local = local_file(&[&line]);
                            (user, repository) = (String::new(), String::new());
                            source = Source::Local(at(LOCAL, 2));
                        }
                        Layer::Env => continue,
                    }
                    let files = Files {
                        user: present(&user),
                        repository: present(&repository),
                        local: present(&local),
                    };
                    let effective = resolve(files, &[])
                        .unwrap_or_else(|error| unreachable!("{key} in {layer:?}: {error}"));
                    let resolved = &effective.settings[&key];
                    assert_eq!(resolved.winner, source, "{key} in {layer:?}");
                    // A map key merges with the built-in entries, so
                    // only the entries the layer wrote are its own.
                    let written = expected.as_table().filter(|_| !resolved.entries.is_empty());
                    let Some(written) = written else {
                        assert_eq!(
                            resolved.value.as_ref(),
                            Some(&expected),
                            "{key} in {layer:?}"
                        );
                        continue;
                    };
                    for (name, value) in written {
                        let entry = &resolved.entries[name];
                        assert_eq!(entry.winner, source, "{key}.{name} in {layer:?}");
                        assert_eq!(
                            entry.value.as_ref(),
                            Some(value),
                            "{key}.{name} in {layer:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn spells_every_allowed_value_as_the_files_write_it() {
        for setting in CATALOGUE.settings {
            let values: Vec<(String, String)> = match setting.value_type {
                ValueType::Choice(choices) => choices
                    .iter()
                    .map(|choice| (setting.key.to_owned(), format!("\"{choice}\"")))
                    .collect(),
                ValueType::ProviderChoice { claude, codex } => {
                    let spell = |provider: &str, choices: &[&str]| -> Vec<(String, String)> {
                        choices
                            .iter()
                            .map(|choice| {
                                (
                                    setting.key.replace("<p>", provider),
                                    format!("\"{choice}\""),
                                )
                            })
                            .collect()
                    };
                    [spell("claude", claude), spell("codex", codex)].concat()
                }
                ValueType::ChoiceList(choices) => {
                    let list: Vec<String> = choices.iter().map(|c| format!("\"{c}\"")).collect();
                    vec![(setting.key.to_owned(), format!("[{}]", list.join(", ")))]
                }
                ValueType::Bool
                | ValueType::Integer { .. }
                | ValueType::SchemaVersion
                | ValueType::ProjectCode
                | ValueType::OperatorKey
                | ValueType::Text { .. }
                | ValueType::BranchName
                | ValueType::DirectoryPath
                | ValueType::ModelIds
                | ValueType::HostPatterns
                | ValueType::Profiles
                | ValueType::RoleTools
                | ValueType::Routes
                | ValueType::Fallback
                | ValueType::LimitScales
                | ValueType::PriceOverrides => continue,
            };
            for (key, value) in values {
                let line = format!("{key} = {value}");
                let (user, repository, local);
                let files = if setting.layers.contains(&Layer::User) {
                    user = user_file(&[&line]);
                    Files {
                        user: Some(&user),
                        ..Files::default()
                    }
                } else if setting.layers.contains(&Layer::Repository) {
                    repository = repository_file("ABC", &[&line]);
                    Files {
                        repository: Some(&repository),
                        ..Files::default()
                    }
                } else {
                    local = local_file(&[&line]);
                    Files {
                        local: Some(&local),
                        ..Files::default()
                    }
                };
                let effective =
                    resolve(files, &[]).unwrap_or_else(|error| unreachable!("{line}: {error}"));
                assert_eq!(effective.settings[&key].value, literal(&value), "{line}");
            }
        }
        let user = user_file(&[
            "routing.fallback = { on = [\"rate_limited\", \"unavailable\", \"entitlement\"], to = [\"claude\", \"codex\"] }",
        ]);
        let files = Files {
            user: Some(&user),
            ..Files::default()
        };
        let effective = resolve(files, &[]).expect("the user file loads");
        assert_eq!(
            effective.settings["routing.fallback"].value,
            literal(
                "{ on = [\"rate_limited\", \"unavailable\", \"entitlement\"], to = [\"claude\", \"codex\"] }"
            )
        );
    }

    /// Each key `pattern` stands for, `<p>` spelled out, with a valid TOML
    /// value: its default literal, or a sample of its type.
    fn samples(
        pattern: &str,
        default: DefaultValue,
        value_type: ValueType,
    ) -> Vec<(String, String)> {
        let providers: &[&str] = if pattern.contains("<p>") {
            &["claude", "codex"]
        } else {
            &[""]
        };
        providers
            .iter()
            .map(|provider| {
                let key = pattern.replace("<p>", provider);
                let default = match default {
                    DefaultValue::Literal(literal) => Some(literal),
                    DefaultValue::PerProvider { claude, codex } => {
                        if *provider == "claude" { claude } else { codex }
                    }
                    DefaultValue::Unset | DefaultValue::Derived(_) => None,
                };
                let sample = if matches!(value_type, ValueType::Routes) {
                    // The built-in table holds an array of inline tables,
                    // which the file subset refuses.
                    "{ default = { provider = \"claude\", model = \"claude-opus-5-5\", effort = \"high\" } }"
                } else if let Some(default) = default {
                    default
                } else {
                    match value_type {
                        ValueType::OperatorKey => "\"OP-0001\"",
                        ValueType::Text { .. } => "\"Example service\"",
                        ValueType::BranchName => "\"main\"",
                        ValueType::DirectoryPath => "\"~/scratch\"",
                        ValueType::ChoiceList(_) => "[\"claude\"]",
                        ValueType::ProviderChoice { .. } => "\"api_key\"",
                        ValueType::PriceOverrides => {
                            "{ m = { rates = { input = 1.0, output = 2.0, cache_read = 0.25, cache_write = { \"5m\" = 1.25 } }, effective_from = \"2026-11-10\", note = \"n\" } }"
                        }
                        ValueType::Bool
                        | ValueType::Integer { .. }
                        | ValueType::Choice(_)
                        | ValueType::SchemaVersion
                        | ValueType::ProjectCode
                        | ValueType::ModelIds
                        | ValueType::HostPatterns
                        | ValueType::Profiles
                        | ValueType::RoleTools
                        | ValueType::Routes
                        | ValueType::Fallback
                        | ValueType::LimitScales => unreachable!("{key} has no sample"),
                    }
                };
                (key, sample.to_owned())
            })
            .collect()
    }
}

mod config_guarded_ratchet {
    use super::*;

    fn ratchet(user: &[&str], repository: &[&str], local: &[&str]) -> Effective {
        ratchet_for("ABC", user, repository, local)
    }

    fn ratchet_for(code: &str, user: &[&str], repository: &[&str], local: &[&str]) -> Effective {
        let user = user_file(user);
        let repository = repository_file(code, repository);
        let local = local_file(local);
        let files = Files {
            user: Some(&user),
            repository: Some(&repository),
            local: Some(&local),
        };
        resolve(files, &[]).unwrap_or_else(|error| unreachable!("{error}"))
    }

    #[test]
    fn keeps_the_user_ask_and_records_auto_when_green_as_a_recommendation() {
        let effective = ratchet(
            &["approvals.accept = \"ask\""],
            &["approvals.accept = \"auto_when_green\""],
            &[],
        );
        let accept = &effective.settings["approvals.accept"];
        assert_eq!(accept.value, Some(text("ask")));
        assert_eq!(accept.winner, Source::User(at(USER, 2)));
        assert_eq!(
            accept.ratchet,
            vec![step(
                set(
                    Source::Repository(at(REPOSITORY, 3)),
                    text("auto_when_green")
                ),
                RatchetOutcome::HeldLooser
            )]
        );
        assert_eq!(accept.overridden, vec![builtin(text("ask"))]);
    }

    #[test]
    fn keeps_a_standard_jail_under_a_trusting_repository_value() {
        let effective = ratchet(
            &["jail.profile = \"standard\""],
            &["jail.profile = \"trusting\""],
            &[],
        );
        let profile = &effective.settings["jail.profile"];
        assert_eq!(profile.value, Some(text("standard")));
        assert_eq!(profile.ratchet.len(), 1);
        assert_eq!(profile.ratchet[0].outcome, RatchetOutcome::HeldLooser);
        assert_eq!(profile.ratchet[0].setter.value, text("trusting"));
    }

    #[test]
    fn keeps_an_agent_count_of_4_under_a_repository_16() {
        let effective = ratchet(
            &["research.agent_count = 4"],
            &["research.agent_count = 16"],
            &[],
        );
        let count = &effective.settings["research.agent_count"];
        assert_eq!(count.value, Some(Value::Integer(4)));
        assert_eq!(count.winner, Source::User(at(USER, 2)));
        assert_eq!(
            count.ratchet,
            vec![step(
                set(Source::Repository(at(REPOSITORY, 3)), Value::Integer(16)),
                RatchetOutcome::HeldLooser
            )]
        );
    }

    #[test]
    fn applies_a_stricter_repository_value() {
        let effective = ratchet(
            &["approvals.accept = \"auto_when_green\""],
            &["approvals.accept = \"ask\""],
            &[],
        );
        let accept = &effective.settings["approvals.accept"];
        assert_eq!(accept.value, Some(text("ask")));
        assert_eq!(accept.winner, Source::Repository(at(REPOSITORY, 3)));
        assert_eq!(accept.ratchet[0].outcome, RatchetOutcome::Applied);
        assert_eq!(
            accept.overridden,
            vec![
                builtin(text("ask")),
                set(Source::User(at(USER, 2)), text("auto_when_green")),
            ]
        );
    }

    #[test]
    fn never_loosens_from_the_local_file() {
        let effective = ratchet(
            &["approvals.accept = \"auto_when_green\""],
            &["approvals.accept = \"ask\""],
            &[
                "approvals.accept = \"auto_when_green\"",
                "approvals.plan_auto_max_eu = 2",
            ],
        );
        let accept = &effective.settings["approvals.accept"];
        assert_eq!(accept.value, Some(text("ask")));
        assert_eq!(accept.winner, Source::Repository(at(REPOSITORY, 3)));
        let outcomes: Vec<RatchetOutcome> = accept.ratchet.iter().map(|s| s.outcome).collect();
        assert_eq!(
            outcomes,
            [RatchetOutcome::Applied, RatchetOutcome::HeldLooser]
        );
        assert_eq!(accept.ratchet[1].setter.source, Source::Local(at(LOCAL, 2)));

        let max_eu = &effective.settings["approvals.plan_auto_max_eu"];
        assert_eq!(max_eu.value, Some(Value::Integer(2)));
        assert_eq!(max_eu.winner, Source::Local(at(LOCAL, 3)));

        let effective = ratchet(&[], &[], &["jail.profile = \"trusting\""]);
        let profile = &effective.settings["jail.profile"];
        assert_eq!(profile.value, Some(text("standard")));
        assert_eq!(profile.winner, Source::Builtin);
        assert_eq!(profile.ratchet[0].outcome, RatchetOutcome::HeldLooser);
    }

    #[test]
    fn raises_the_ceiling_from_a_projects_table_for_its_repository_only() {
        let user = [
            "approvals.prerelease = \"ask\"",
            "projects.ABC.approvals.prerelease = \"auto\"",
        ];
        let repository = ["approvals.prerelease = \"auto\""];

        let effective = ratchet_for("ABC", &user, &repository, &[]);
        let prerelease = &effective.settings["approvals.prerelease"];
        assert_eq!(prerelease.value, Some(text("auto")));
        assert_eq!(prerelease.winner, Source::Repository(at(REPOSITORY, 3)));
        assert_eq!(
            prerelease.overridden,
            vec![
                builtin(text("with_accept")),
                set(Source::User(at(USER, 2)), text("ask")),
                set(Source::Project(at(USER, 3)), text("auto")),
            ]
        );
        assert_eq!(prerelease.ratchet[0].outcome, RatchetOutcome::Applied);

        let effective = ratchet_for("XYZ", &user, &repository, &[]);
        let prerelease = &effective.settings["approvals.prerelease"];
        assert_eq!(prerelease.value, Some(text("ask")));
        assert_eq!(prerelease.winner, Source::User(at(USER, 2)));
        assert_eq!(prerelease.ratchet[0].outcome, RatchetOutcome::HeldLooser);

        let user = user_file(&user);
        let files = Files {
            user: Some(&user),
            ..Files::default()
        };
        let effective = resolve(files, &[]).expect("the user file loads");
        let prerelease = &effective.settings["approvals.prerelease"];
        assert_eq!(prerelease.value, Some(text("ask")));
        assert_eq!(prerelease.winner, Source::User(at(USER, 2)));
    }

    #[test]
    fn applies_a_subset_of_the_user_list_and_holds_any_other_list() {
        let user = [
            "network.allow.run = [\"a.example.com\", \"b.example.com\"]",
            "agents.extra_tools = { \"*\" = [\"WebFetch\"], executor = [\"Bash\"] }",
        ];
        let effective = ratchet(
            &user,
            &[
                "network.allow.run = [\"a.example.com\"]",
                "agents.extra_tools = { executor = [\"WebFetch\", \"Bash\"] }",
            ],
            &[],
        );
        let run = &effective.settings["network.allow.run"];
        assert_eq!(run.value, literal("[\"a.example.com\"]"));
        assert_eq!(run.ratchet[0].outcome, RatchetOutcome::Applied);
        let tools = &effective.settings["agents.extra_tools"];
        assert_eq!(
            tools.value,
            literal("{ executor = [\"WebFetch\", \"Bash\"] }")
        );
        assert_eq!(tools.ratchet[0].outcome, RatchetOutcome::Applied);

        let effective = ratchet(
            &user,
            &[
                "network.allow.run = [\"c.example.com\"]",
                "agents.extra_tools = { reviewer = [\"Bash\"] }",
            ],
            &[],
        );
        let run = &effective.settings["network.allow.run"];
        assert_eq!(run.value, literal("[\"a.example.com\", \"b.example.com\"]"));
        assert_eq!(run.ratchet[0].outcome, RatchetOutcome::HeldLooser);
        let tools = &effective.settings["agents.extra_tools"];
        assert_eq!(tools.winner, Source::User(at(USER, 3)));
        assert_eq!(tools.ratchet[0].outcome, RatchetOutcome::HeldLooser);
    }
}

mod config_strictness_orders {
    use super::*;
    use Strictness::{HigherIsStricter, LowerIsStricter, Order, Subset, SubsetPerRole};

    const ASK_AUTO: &[&str] = &["ask", "auto"];

    /// The strictness table of the configuration spec, strictest first.
    const SPEC_TABLE: [(&str, Strictness); 25] = [
        ("approvals.plan", Order(&["ask", "auto_patch"])),
        ("approvals.plan_auto_max_eu", LowerIsStricter),
        ("approvals.ship_open", Order(ASK_AUTO)),
        ("approvals.accept", Order(&["ask", "auto_when_green"])),
        (
            "approvals.prerelease",
            Order(&["ask", "with_accept", "auto"]),
        ),
        ("approvals.forks", Order(&["ask", "recommended_after"])),
        ("approvals.forks_window_minutes", HigherIsStricter),
        ("approvals.fix_loop.max_rounds", LowerIsStricter),
        ("approvals.fix_loop.effort_percent", LowerIsStricter),
        ("approvals.budget_overrun", Order(&["pause", "ask"])),
        ("rules.review.apply_idle", Order(ASK_AUTO)),
        ("research.default_rounds", LowerIsStricter),
        ("research.reviewers", LowerIsStricter),
        ("research.agent_count", LowerIsStricter),
        ("memory.consolidate.max_tokens", LowerIsStricter),
        ("memory.approve.project", Order(ASK_AUTO)),
        ("memory.approve.behaviour", Order(ASK_AUTO)),
        ("memory.approve.retire", Order(ASK_AUTO)),
        ("memory.approve.widen", Order(ASK_AUTO)),
        ("jail.profile", Order(&["strict", "standard", "trusting"])),
        ("network.allow.run", Subset),
        ("network.allow.gate", Subset),
        ("agents.extra_tools", SubsetPerRole),
        ("dispatch.helper_max_turns", LowerIsStricter),
        ("dispatch.helper_max_tokens", LowerIsStricter),
    ];

    #[test]
    fn equal_the_spec_table_for_every_guarded_key() {
        let mut guarded: Vec<&str> = CATALOGUE
            .settings
            .iter()
            .filter(|setting| setting.guard == Guard::Guarded)
            .map(|setting| setting.key)
            .collect();
        let mut listed: Vec<&str> = SPEC_TABLE.iter().map(|(key, _)| *key).collect();
        guarded.sort_unstable();
        listed.sort_unstable();
        assert_eq!(guarded, listed);
        for (key, expected) in SPEC_TABLE {
            assert_eq!(merge::strictness(key), Some(expected), "{key}");
        }
        for setting in CATALOGUE.settings {
            if setting.guard != Guard::Guarded {
                assert_eq!(merge::strictness(setting.key), None, "{}", setting.key);
            }
        }
    }

    #[test]
    fn order_every_allowed_value_of_each_choice_key() {
        for setting in CATALOGUE.settings {
            let Some(Order(order)) = merge::strictness(setting.key) else {
                continue;
            };
            let ValueType::Choice(choices) = setting.value_type else {
                unreachable!("{} has an order but no choices", setting.key);
            };
            let mut order = order.to_vec();
            let mut choices = choices.to_vec();
            order.sort_unstable();
            choices.sort_unstable();
            assert_eq!(order, choices, "{}", setting.key);
        }
    }

    #[test]
    fn decide_which_repository_value_the_ratchet_applies() {
        for setting in CATALOGUE.settings {
            let key = setting.key;
            let cases: Vec<(String, String, RatchetOutcome)> = match merge::strictness(key) {
                Some(Order(order)) => {
                    let (strictest, loosest) = (order[0], order[order.len() - 1]);
                    let quoted = |value: &str| format!("\"{value}\"");
                    vec![
                        (quoted(loosest), quoted(strictest), RatchetOutcome::Applied),
                        (
                            quoted(strictest),
                            quoted(loosest),
                            RatchetOutcome::HeldLooser,
                        ),
                    ]
                }
                Some(direction @ (LowerIsStricter | HigherIsStricter)) => {
                    let ValueType::Integer { min, .. } = setting.value_type else {
                        unreachable!("{key} is ordered by number but is no integer");
                    };
                    let (lower, upper) = if direction == LowerIsStricter {
                        (RatchetOutcome::Applied, RatchetOutcome::HeldLooser)
                    } else {
                        (RatchetOutcome::HeldLooser, RatchetOutcome::Applied)
                    };
                    let ceiling = (min + 1).to_string();
                    vec![
                        (ceiling.clone(), min.to_string(), lower),
                        (ceiling, (min + 2).to_string(), upper),
                    ]
                }
                Some(Subset | SubsetPerRole) | None => continue,
            };
            for (ceiling, candidate, outcome) in cases {
                let user = user_file(&[&format!("{key} = {ceiling}")]);
                let repository = repository_file("ABC", &[&format!("{key} = {candidate}")]);
                let files = Files {
                    user: Some(&user),
                    repository: Some(&repository),
                    local: None,
                };
                let effective =
                    resolve(files, &[]).unwrap_or_else(|error| unreachable!("{key}: {error}"));
                let resolved = &effective.settings[key];
                let case = format!("{key}: {candidate} under {ceiling}");
                assert_eq!(resolved.ratchet.len(), 1, "{case}");
                assert_eq!(resolved.ratchet[0].outcome, outcome, "{case}");
                let expected = if outcome == RatchetOutcome::Applied {
                    &candidate
                } else {
                    &ceiling
                };
                assert_eq!(resolved.value, literal(expected), "{case}");
            }
        }
    }
}

mod config_env_overrides {
    use super::*;

    fn files<'a>(user: &'a str, repository: &'a str, local: &'a str) -> Files<'a> {
        Files {
            user: Some(user),
            repository: Some(repository),
            local: Some(local),
        }
    }

    #[test]
    fn override_their_keys_from_the_four_named_variables_as_layer_env() {
        let user = user_file(&["statusline.glyphs = \"unicode\""]);
        let repository = repository_file("ABC", &["vcs.coauthor.mode = \"runtime\""]);
        let local = local_file(&["statusline.theme = \"ansi\""]);
        let env = [
            ("EAWF_STATUSLINE_THEME", "dark"),
            ("EAWF_STATUSLINE_GLYPHS", "ascii"),
            ("EAWF_COAUTHOR_MODE", " Disabled "),
        ];
        let effective = resolve(files(&user, &repository, &local), &env).expect("the layers load");

        let theme = &effective.settings["statusline.theme"];
        assert_eq!(theme.value, Some(text("catppuccin-mocha")));
        assert_eq!(theme.winner, Source::Env("EAWF_STATUSLINE_THEME"));
        assert_eq!(
            theme.overridden,
            vec![
                builtin(text("ansi")),
                set(Source::Local(at(LOCAL, 2)), text("ansi")),
            ]
        );
        let glyphs = &effective.settings["statusline.glyphs"];
        assert_eq!(glyphs.value, Some(text("ascii")));
        assert_eq!(glyphs.winner, Source::Env("EAWF_STATUSLINE_GLYPHS"));
        let mode = &effective.settings["vcs.coauthor.mode"];
        assert_eq!(mode.value, Some(text("disabled")));
        assert_eq!(mode.winner, Source::Env("EAWF_COAUTHOR_MODE"));
        assert_eq!(
            mode.overridden.last().map(|setter| &setter.source),
            Some(&Source::Repository(at(REPOSITORY, 3)))
        );

        let env = [("NO_COLOR", "1"), ("EAWF_STATUSLINE_THEME", "dark")];
        let effective = resolve(files(&user, &repository, &local), &env).expect("the layers load");
        let theme = &effective.settings["statusline.theme"];
        assert_eq!(theme.value, Some(text("none")));
        assert_eq!(theme.winner, Source::Env("NO_COLOR"));

        let env = [("NO_COLOR", ""), ("EAWF_STATUSLINE_THEME", "light")];
        let effective = resolve(Files::default(), &env).expect("no file loads");
        let theme = &effective.settings["statusline.theme"];
        assert_eq!(theme.value, Some(text("catppuccin-latte")));
        assert_eq!(theme.winner, Source::Env("EAWF_STATUSLINE_THEME"));
    }

    #[test]
    fn ignore_a_named_variable_that_names_no_allowed_value() {
        let local = local_file(&["statusline.theme = \"catppuccin-frappe\""]);
        let files = Files {
            local: Some(&local),
            ..Files::default()
        };
        let env = [
            ("EAWF_STATUSLINE_THEME", "solarized"),
            ("EAWF_STATUSLINE_GLYPHS", "emoji"),
            ("EAWF_COAUTHOR_MODE", "off"),
        ];
        assert_eq!(
            resolve(files, &env).expect("the local file loads"),
            resolve(files, &[]).expect("the local file loads")
        );
    }

    #[test]
    fn leave_every_key_untouched_by_any_other_variable() {
        let user = user_file(&["approvals.accept = \"ask\"", "hub.max_runs = 4"]);
        let repository = repository_file("ABC", &["jail.profile = \"strict\""]);
        let local = local_file(&["statusline.ink = \"auto\""]);
        let env = [
            ("EAWF_APPROVALS__ACCEPT", "auto_when_green"),
            ("EAWF_APPROVALS_ACCEPT", "auto_when_green"),
            ("EAWF_JAIL__PROFILE", "trusting"),
            ("EAWF_HUB__MAX_RUNS", "9"),
            ("EAWF_STATUSLINE__THEME", "none"),
            ("EAWF_STATUSLINE_INK", "97"),
            ("EAWF_VCS__COAUTHOR__MODE", "disabled"),
            ("EAWF_ACCOUNTS__CLAUDE__AUTH", "api_key"),
            ("TERM", "linux"),
            ("LANG", "C"),
        ];
        let files = files(&user, &repository, &local);
        assert_eq!(
            resolve(files, &env).expect("the layers load"),
            resolve(files, &[]).expect("the layers load")
        );
    }

    #[test]
    fn never_override_a_guarded_or_user_only_key() {
        let mut settings = CATALOGUE.settings.to_vec();
        for setting in &mut settings {
            match setting.key {
                "statusline.theme" => setting.guard = Guard::Guarded,
                "statusline.glyphs" | "vcs.coauthor.mode" => setting.guard = Guard::UserOnly,
                _ => {}
            }
        }
        let catalogue = Catalogue {
            settings: &settings,
            ..CATALOGUE
        };
        let env = [
            ("NO_COLOR", "1"),
            ("EAWF_STATUSLINE_GLYPHS", "ascii"),
            ("EAWF_COAUTHOR_MODE", "disabled"),
        ];
        let open = resolve(Files::default(), &env).expect("no file loads");
        let guarded = resolve_with(&catalogue, Files::default(), &env).expect("no file loads");
        for (key, builtin_value, variable) in [
            ("statusline.theme", "ansi", "NO_COLOR"),
            ("statusline.glyphs", "nerd", "EAWF_STATUSLINE_GLYPHS"),
            ("vcs.coauthor.mode", "runtime", "EAWF_COAUTHOR_MODE"),
        ] {
            assert_eq!(open.settings[key].winner, Source::Env(variable), "{key}");
            let resolved = &guarded.settings[key];
            assert_eq!(resolved.winner, Source::Builtin, "{key}");
            assert_eq!(resolved.value, Some(text(builtin_value)), "{key}");
        }
    }
}
