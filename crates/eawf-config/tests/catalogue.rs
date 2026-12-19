//! The settings catalogue against the spec 22 fixture, the reader gate, the
//! guarded and user-only key sets, and the file models against the layers
//! and value types of every catalogue key.

use std::collections::BTreeSet;

use eawf_config::catalogue::{
    CATALOGUE, Catalogue, DefaultValue, Group, Guard, Layer, Scope, Setting, Stage, ValueType,
};
use eawf_config::load::store_format;
use eawf_config::model::{LocalFile, RepositoryFile, UserFile};
use eawf_model::urn::Urn;

const FIXTURE: &str = include_str!("data/keys.txt");

const GROUP_COUNTS: [(&str, usize); 10] = [
    ("hub", 4),
    ("projects", 3),
    ("approvals", 10),
    ("questions", 3),
    ("dispatch and routing", 15),
    ("jail", 4),
    ("rules and memory", 18),
    ("version control and release", 8),
    ("status line and console", 9),
    ("telemetry and reflect", 4),
];

const GUARDED_KEYS: [&str; 25] = [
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
    "rules.review.apply_idle",
    "research.default_rounds",
    "research.reviewers",
    "research.agent_count",
    "memory.consolidate.max_tokens",
    "memory.approve.project",
    "memory.approve.behaviour",
    "memory.approve.retire",
    "memory.approve.widen",
    "jail.profile",
    "network.allow.run",
    "network.allow.gate",
    "agents.extra_tools",
    "dispatch.helper_max_turns",
    "dispatch.helper_max_tokens",
];

const USER_ONLY_KEYS: [&str; 17] = [
    "hub.max_runs",
    "hub.auto_certify",
    "operator.principal",
    "budget.inflight_tokens",
    "questions.page.publish",
    "providers.<p>.models",
    "providers.<p>.stall_seconds",
    "providers.<p>.wall_seconds",
    "providers.claude.permission_wait_seconds",
    "accounts.<p>.auth",
    "providers.claude.driver",
    "local.scratch_root",
    "memory.providers",
    "memory.mirror.hosts",
    "telemetry.enabled",
    "reflect.pricing.overrides",
    "reflect.pricing.fetch",
];

fn group_name(group: Group) -> &'static str {
    match group {
        Group::Hub => "hub",
        Group::Projects => "projects",
        Group::Approvals => "approvals",
        Group::Questions => "questions",
        Group::DispatchRouting => "dispatch and routing",
        Group::Jail => "jail",
        Group::RulesMemory => "rules and memory",
        Group::VcsRelease => "version control and release",
        Group::StatuslineConsole => "status line and console",
        Group::TelemetryReflect => "telemetry and reflect",
    }
}

fn layer_code(layer: Layer) -> &'static str {
    match layer {
        Layer::User => "U",
        Layer::Project => "P",
        Layer::Repository => "R",
        Layer::Local => "L",
        Layer::Env => "env",
    }
}

fn guard_name(guard: Guard) -> &'static str {
    match guard {
        Guard::Guarded => "guarded",
        Guard::UserOnly => "user-only",
        Guard::No => "no",
    }
}

/// The fixture rows, `key | group | layers | guard`, in file order.
fn fixture_rows(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .map(str::to_owned)
        .collect()
}

/// One fixture-shaped row per catalogue key, in catalogue order.
fn catalogue_rows(catalogue: &Catalogue<'_>) -> Vec<String> {
    catalogue
        .settings
        .iter()
        .map(|setting| {
            let layers: Vec<&str> = setting.layers.iter().copied().map(layer_code).collect();
            format!(
                "{} | {} | {} | {}",
                setting.key,
                group_name(setting.group),
                layers.join(" "),
                guard_name(setting.guard)
            )
        })
        .collect()
}

/// Every row that is in one list and not at the same place in the other.
fn row_differences(catalogue: &[String], fixture: &[String]) -> Vec<String> {
    let mut differences = Vec::new();
    for index in 0..catalogue.len().max(fixture.len()) {
        let left = catalogue.get(index);
        let right = fixture.get(index);
        if left != right {
            differences.push(format!(
                "row {index}: catalogue {left:?}, fixture {right:?}"
            ));
        }
    }
    differences
}

fn flow_budget_enforce() -> Setting {
    Setting {
        key: "flow.budget.enforce",
        group: Group::Hub,
        value_type: ValueType::Bool,
        default: DefaultValue::Literal("false"),
        scope: Scope::Repo,
        layers: &[Layer::User, Layer::Repository, Layer::Local],
        guard: Guard::No,
        reader: "eawf::runtime::budget::service::load_budget_config",
        stage: Stage::S1Batch2,
    }
}

#[test]
fn catalogue_keys_complete_equals_the_fixture_in_ten_groups() {
    let fixture = fixture_rows(FIXTURE);
    let rows = catalogue_rows(&CATALOGUE);
    assert_eq!(row_differences(&rows, &fixture), Vec::<String>::new());
    assert_eq!(CATALOGUE.settings.len(), 78);

    for (group, count) in GROUP_COUNTS {
        let in_catalogue = CATALOGUE
            .settings
            .iter()
            .filter(|setting| group_name(setting.group) == group)
            .count();
        let in_fixture = fixture
            .iter()
            .filter(|row| row.split(" | ").nth(1) == Some(group))
            .count();
        assert_eq!((in_catalogue, in_fixture), (count, count), "group {group}");
    }

    let keys: BTreeSet<&str> = CATALOGUE.settings.iter().map(|s| s.key).collect();
    assert_eq!(keys.len(), 78, "a key is listed twice");
    assert!(CATALOGUE.renamed.is_empty());
    assert!(CATALOGUE.retired.is_empty());
}

#[test]
fn catalogue_keys_complete_fails_on_a_79th_key() {
    let fixture = fixture_rows(FIXTURE);
    let rows = catalogue_rows(&CATALOGUE);

    let mut longer_fixture = fixture.clone();
    longer_fixture.push("flow.budget.enforce | hub | U R L | no".to_owned());
    assert_eq!(row_differences(&rows, &longer_fixture).len(), 1);

    let mut settings = CATALOGUE.settings.to_vec();
    settings.push(flow_budget_enforce());
    let longer = Catalogue {
        settings: &settings,
        ..CATALOGUE
    };
    assert_eq!(row_differences(&catalogue_rows(&longer), &fixture).len(), 1);

    let mut shorter_fixture = fixture;
    shorter_fixture.pop();
    assert_eq!(row_differences(&rows, &shorter_fixture).len(), 1);
}

#[test]
fn catalogue_keys_complete_gives_every_entry_type_default_scope_reader_and_stage() {
    for setting in CATALOGUE.settings {
        assert!(!setting.reader.is_empty(), "{} has no reader", setting.key);
        assert!(!setting.layers.is_empty(), "{} has no layer", setting.key);
        let file_layers: Vec<Layer> = setting
            .layers
            .iter()
            .copied()
            .filter(|layer| *layer != Layer::Env)
            .collect();
        let (expected_guard, expected_layers): (Guard, &[Layer]) = match setting.scope {
            Scope::Guarded => (
                Guard::Guarded,
                &[Layer::User, Layer::Project, Layer::Repository, Layer::Local],
            ),
            Scope::User => (Guard::UserOnly, &[Layer::User]),
            Scope::Personal => (Guard::No, &[Layer::User, Layer::Local]),
            Scope::Repo if setting.key.starts_with("project.") => (Guard::No, &[Layer::Repository]),
            Scope::Repo => (Guard::No, &[Layer::User, Layer::Repository, Layer::Local]),
        };
        assert_eq!(setting.guard, expected_guard, "{}", setting.key);
        assert_eq!(file_layers, expected_layers, "{}", setting.key);

        let literals: Vec<&str> = match setting.default {
            DefaultValue::Literal(literal) => vec![literal],
            DefaultValue::PerProvider { claude, codex } => {
                claude.into_iter().chain(codex).collect()
            }
            DefaultValue::Unset | DefaultValue::Derived(_) => Vec::new(),
        };
        for literal in literals {
            assert!(
                toml::from_str::<toml::Table>(&format!("v = {literal}")).is_ok(),
                "{}: default {literal} is not a TOML literal",
                setting.key
            );
        }
    }
}

/// A reader proven to read its key: `read` calls the reader on a fixture
/// value and returns what it read.
struct Probe {
    key: &'static str,
    reader: &'static str,
    read: fn() -> Result<String, String>,
    expected: &'static str,
}

const REPOSITORY_FIXTURE: &str = "schema_version = \"3.0\"\n\n[project]\ncode = \"ABC\"\n";

fn read_store_format() -> Result<String, String> {
    let file: RepositoryFile = toml::from_str(REPOSITORY_FIXTURE).map_err(|e| e.to_string())?;
    Ok(store_format(&file).to_string())
}

fn read_urn_scope() -> Result<String, String> {
    let file: RepositoryFile = toml::from_str(REPOSITORY_FIXTURE).map_err(|e| e.to_string())?;
    Urn::new(file.urn_scope())
        .map(|urn| urn.to_string())
        .map_err(|e| e.to_string())
}

const PROBES: [Probe; 2] = [
    Probe {
        key: "schema_version",
        reader: "eawf_config::load::store_format",
        read: read_store_format,
        expected: "3",
    },
    Probe {
        key: "project.code",
        reader: "eawf_config::model::RepositoryFile::urn_scope",
        read: read_urn_scope,
        expected: "eawf://ABC",
    },
];

/// Every key whose reader ships in this crate's Batch and is not proven
/// by a probe that calls it.
fn unread_keys(catalogue: &Catalogue<'_>, probes: &[Probe]) -> Vec<String> {
    catalogue
        .settings
        .iter()
        .filter(|setting| setting.stage == Stage::S1Batch2)
        .filter_map(|setting| {
            let Some(probe) = probes
                .iter()
                .find(|p| p.key == setting.key && p.reader == setting.reader)
            else {
                return Some(format!(
                    "{}: reader {} has no caller",
                    setting.key, setting.reader
                ));
            };
            match (probe.read)() {
                Ok(value) if value == probe.expected => None,
                Ok(value) => Some(format!(
                    "{}: read {value}, not {}",
                    setting.key, probe.expected
                )),
                Err(error) => Some(format!("{}: {error}", setting.key)),
            }
        })
        .collect()
}

#[test]
fn key_readers_call_the_reader_of_every_key_built_in_this_batch() {
    let built_here: BTreeSet<&str> = CATALOGUE
        .settings
        .iter()
        .filter(|setting| setting.stage == Stage::S1Batch2)
        .map(|setting| setting.key)
        .collect();
    assert_eq!(
        built_here,
        BTreeSet::from(["schema_version", "project.code"])
    );
    assert_eq!(unread_keys(&CATALOGUE, &PROBES), Vec::<String>::new());
}

#[test]
fn key_readers_fail_on_a_reader_without_a_caller() {
    let mut settings = CATALOGUE.settings.to_vec();
    settings.push(flow_budget_enforce());
    let fixture = Catalogue {
        settings: &settings,
        ..CATALOGUE
    };
    assert_eq!(
        unread_keys(&fixture, &PROBES),
        vec![
            "flow.budget.enforce: reader eawf::runtime::budget::service::load_budget_config has no caller"
                .to_owned()
        ]
    );
}

#[test]
fn key_readers_fail_when_a_reader_reads_another_value() {
    let wrong = [Probe {
        expected: "2",
        ..PROBES[0]
    }];
    let only_schema_version: Vec<Setting> = CATALOGUE
        .settings
        .iter()
        .copied()
        .filter(|setting| setting.key == "schema_version")
        .collect();
    let fixture = Catalogue {
        settings: &only_schema_version,
        ..CATALOGUE
    };
    assert_eq!(
        unread_keys(&fixture, &wrong),
        vec!["schema_version: read 3, not 2".to_owned()]
    );
}

#[test]
fn catalogue_guarded_keys_equal_the_ratchet_table() {
    let guarded: BTreeSet<&str> = CATALOGUE
        .settings
        .iter()
        .filter(|setting| setting.guard == Guard::Guarded)
        .map(|setting| setting.key)
        .collect();
    assert_eq!(guarded, BTreeSet::from(GUARDED_KEYS));
    let by_scope: BTreeSet<&str> = CATALOGUE
        .settings
        .iter()
        .filter(|setting| setting.scope == Scope::Guarded)
        .map(|setting| setting.key)
        .collect();
    assert_eq!(by_scope, guarded);
}

#[test]
fn catalogue_user_only_keys_equal_the_spec_and_project_keys_are_repository_only() {
    let user_only: BTreeSet<&str> = CATALOGUE
        .settings
        .iter()
        .filter(|setting| setting.guard == Guard::UserOnly)
        .map(|setting| setting.key)
        .collect();
    assert_eq!(user_only, BTreeSet::from(USER_ONLY_KEYS));
    for setting in CATALOGUE.settings {
        assert_eq!(
            setting.layers == [Layer::User],
            user_only.contains(setting.key),
            "{}",
            setting.key
        );
    }

    let repository_only: BTreeSet<&str> = CATALOGUE
        .settings
        .iter()
        .filter(|setting| setting.layers == [Layer::Repository])
        .map(|setting| setting.key)
        .collect();
    assert_eq!(
        repository_only,
        BTreeSet::from(["project.code", "project.name"])
    );
}

/// The three files and the `projects.<CODE>` table a key may be set in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum File {
    User,
    Project,
    Repository,
    Local,
}

const FILES: [(File, Layer); 4] = [
    (File::User, Layer::User),
    (File::Project, Layer::Project),
    (File::Repository, Layer::Repository),
    (File::Local, Layer::Local),
];

/// Parses a file that sets `key = value` on top of the keys the file
/// requires.
fn parse(file: File, key: &str, value: &str) -> Result<(), String> {
    let mut text = String::from("schema_version = \"2.0\"\n");
    if file == File::Repository && !key.starts_with("project.") {
        text.push_str("project.code = \"ABC\"\n");
    }
    if file == File::Repository && key == "project.name" {
        text.push_str("project.code = \"ABC\"\n");
    }
    if key != "schema_version" || file == File::Project {
        let prefix = if file == File::Project {
            "projects.ABC."
        } else {
            ""
        };
        text.push_str(&format!("{prefix}{key} = {value}\n"));
    }
    let parsed = match file {
        File::User | File::Project => toml::from_str::<UserFile>(&text).map(drop),
        File::Repository => toml::from_str::<RepositoryFile>(&text).map(drop),
        File::Local => toml::from_str::<LocalFile>(&text).map(drop),
    };
    parsed.map_err(|error| format!("{text}{error}"))
}

/// The concrete keys of a catalogue key: one per provider for `<p>`.
fn concrete_keys(key: &str) -> Vec<(String, &'static str)> {
    if key.contains("<p>") {
        ["claude", "codex"]
            .into_iter()
            .map(|provider| (key.replace("<p>", provider), provider))
            .collect()
    } else {
        vec![(key.to_owned(), "")]
    }
}

/// A valid TOML value for `setting` and `provider`: its default literal,
/// or a sample of its type when it has none.
fn sample(setting: &Setting, provider: &str) -> Option<String> {
    let literal = match setting.default {
        DefaultValue::Literal(literal) => Some(literal),
        DefaultValue::PerProvider { claude, codex } => {
            if provider == "claude" {
                claude
            } else {
                codex
            }
        }
        DefaultValue::Unset | DefaultValue::Derived(_) => None,
    };
    if let Some(literal) = literal {
        return Some(literal.to_owned());
    }
    let sample = match setting.value_type {
        ValueType::OperatorKey => "\"OP-0001\"",
        ValueType::ProjectCode => "\"ABC\"",
        ValueType::Text { .. } => "\"Example service\"",
        ValueType::BranchName => "\"main\"",
        ValueType::DirectoryPath => "\"~/scratch\"",
        ValueType::ChoiceList(_) => "[\"claude\"]",
        ValueType::ProviderChoice { .. } => "\"api_key\"",
        ValueType::PriceOverrides => {
            "{ m = { rates = { input = 1.0, output = 2.0, cache_read = 0.1, cache_write = { \"5m\" = 1.25 } }, effective_from = \"2026-11-10\", note = \"n\" } }"
        }
        ValueType::Bool
        | ValueType::Integer { .. }
        | ValueType::Choice(_)
        | ValueType::SchemaVersion
        | ValueType::ModelIds
        | ValueType::HostPatterns
        | ValueType::Profiles
        | ValueType::RoleTools
        | ValueType::Routes
        | ValueType::Fallback
        | ValueType::LimitScales => return None,
    };
    Some(sample.to_owned())
}

#[test]
fn file_models_admit_each_key_in_its_layers_only() {
    for setting in CATALOGUE.settings {
        for (key, provider) in concrete_keys(setting.key) {
            let value = sample(setting, provider).expect("every key has a sample");
            for (file, layer) in FILES {
                let result = parse(file, &key, &value);
                assert_eq!(
                    result.is_ok(),
                    setting.layers.contains(&layer),
                    "{key} in {file:?}: {result:?}"
                );
            }
        }
    }
}

#[test]
fn file_models_admit_each_allowed_value_and_refuse_others() {
    for setting in CATALOGUE.settings {
        let file = if setting.layers.contains(&Layer::User) {
            File::User
        } else {
            File::Repository
        };
        for (key, provider) in concrete_keys(setting.key) {
            let (admitted, refused): (Vec<String>, Vec<String>) = match setting.value_type {
                ValueType::Bool => (vec!["true".into(), "false".into()], vec!["\"yes\"".into()]),
                ValueType::Integer { min, max } => {
                    let mut admitted = vec![min.to_string()];
                    let mut refused = vec![(min - 1).to_string(), "\"1\"".into()];
                    match max {
                        Some(max) => {
                            admitted.push(max.to_string());
                            refused.push((max + 1).to_string());
                        }
                        None => admitted.push(i64::MAX.to_string()),
                    }
                    (admitted, refused)
                }
                ValueType::Choice(values) => (
                    values.iter().map(|v| format!("\"{v}\"")).collect(),
                    vec!["\"bogus\"".into()],
                ),
                ValueType::ProviderChoice { claude, codex } => {
                    let (own, other) = if provider == "claude" {
                        (claude, codex)
                    } else {
                        (codex, claude)
                    };
                    (
                        own.iter().map(|v| format!("\"{v}\"")).collect(),
                        other
                            .iter()
                            .filter(|v| !own.contains(v))
                            .map(|v| format!("\"{v}\""))
                            .chain(["\"bogus\"".to_owned()])
                            .collect(),
                    )
                }
                ValueType::ChoiceList(values) => (
                    values
                        .iter()
                        .map(|v| format!("[\"{v}\"]"))
                        .chain(["[]".to_owned()])
                        .collect(),
                    vec!["[\"bogus\"]".into(), "\"claude\"".into()],
                ),
                ValueType::SchemaVersion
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
                | ValueType::PriceOverrides => (
                    vec![sample(setting, provider).expect("every key has a sample")],
                    structured_refusals(setting),
                ),
            };
            for value in admitted {
                assert!(parse(file, &key, &value).is_ok(), "{key} = {value} refused");
            }
            for value in refused {
                assert!(
                    parse(file, &key, &value).is_err(),
                    "{key} = {value} admitted"
                );
            }
        }
    }
}

/// Values of the right TOML shape that the structured types refuse.
fn structured_refusals(setting: &Setting) -> Vec<String> {
    let refusals: &[&str] = match setting.value_type {
        ValueType::ProjectCode => &["\"abc\"", "\"A\""],
        ValueType::OperatorKey => &["\"OP-1\""],
        ValueType::Text { .. } => {
            &["\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\""]
        }
        ValueType::BranchName => &["\"a..b\""],
        ValueType::DirectoryPath => &["\"scratch\""],
        ValueType::ModelIds => &["[]"],
        ValueType::HostPatterns => &["[\"https://example.com\"]"],
        ValueType::Profiles => &["[\"Core\"]"],
        ValueType::RoleTools => &["{ judge = [\"Bash\"] }"],
        ValueType::Routes => &[
            "{ \"implement@XXL\" = { provider = \"claude\", model = \"m\", effort = \"high\" } }",
            "{ default = { provider = \"gemini\", model = \"m\", effort = \"high\" } }",
            "{ default = { provider = \"claude\", model = \"m\", effort = \"high\", account = \"a\" } }",
        ],
        ValueType::Fallback => &["{ on = [\"timeout\"] }"],
        ValueType::LimitScales => &["{ Fable = 0.0 }", "{ Fable = 1.5 }"],
        ValueType::PriceOverrides => &[
            "{ m = { rates = { input = 1.0, output = 2.0, cache_read = 0.1, cache_write = {} }, effective_from = \"2026-13-10\", note = \"n\" } }",
        ],
        // The value-checked types never reach here; the schema version is
        // the base line of every parsed file.
        ValueType::SchemaVersion
        | ValueType::Bool
        | ValueType::Integer { .. }
        | ValueType::Choice(_)
        | ValueType::ProviderChoice { .. }
        | ValueType::ChoiceList(_) => &[],
    };
    refusals.iter().map(|value| (*value).to_owned()).collect()
}
