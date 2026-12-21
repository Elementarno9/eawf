//! The conversion of the 0.7.4 configuration files to TOML: every legacy
//! key has exactly one row in the importer's table, the converted files
//! load through eawf-config with the generation document's project, a
//! rerun reports nothing, the rule source is copied unread and a tree with
//! branch overrides is refused.
//!
//! Each test writes its source tree, user file and output repository into
//! a temporary folder, so the fixtures folder is only read.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use eawf_config::catalogue::{CATALOGUE, DefaultValue};
use eawf_config::load::{self, LayerInputs, LayerText, Layers, LoadError};
use eawf_config::model::{RouteChoice, Selector};
use eawf_layout::{Class, CommittedWriter, Repo};
use eawf_model::yaml::YamlError;
use eawf_store::import::config::{
    Action, ConfigError, ConfigImport, LEGACY_KEYS, LegacyKey, ReportRow, import_config,
    merge_config,
};
use eawf_store::import::legacy::ProjectName;
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/import-config");

const REPOSITORY_SOURCE: &str = ".ea/config.yaml";
const LOCAL_SOURCE: &str = ".ea/local/config.yaml";
const USER_SOURCE: &str = "config.yaml (user)";
const REPORT: &str = ".ea/local/runtime/import/config-report.json";

fn fixture(name: &str) -> Result<String, Box<dyn Error>> {
    Ok(fs::read_to_string(Path::new(FIXTURES).join(name))?)
}

/// Joins a `/`-separated relative path onto `root` component by component.
fn under(root: &Path, rel: &str) -> PathBuf {
    rel.split('/')
        .fold(root.to_path_buf(), |path, part| path.join(part))
}

/// The generation document's project the converted repository file takes.
fn project() -> ProjectName {
    ProjectName {
        code: "ABC".to_owned(),
        name: "Synthetic project".to_owned(),
    }
}

/// A 0.7.4 source tree, its user file, and a separate output repository
/// with the importing instance's user file.
struct Fixture {
    _dir: TempDir,
    source: PathBuf,
    output: Repo,
    user_source: PathBuf,
    user_output: PathBuf,
}

impl Fixture {
    fn empty() -> Result<Self, Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        let out = dir.path().join("out");
        fs::create_dir_all(source.join(".ea"))?;
        fs::create_dir_all(out.join(".ea"))?;
        Ok(Self {
            source,
            output: Repo {
                main_root: out,
                class: Class::Legacy07,
            },
            user_source: dir.path().join("legacy-user").join("config.yaml"),
            user_output: dir.path().join("instance").join("config.toml"),
            _dir: dir,
        })
    }

    /// A source tree holding the three fixture configuration files and the
    /// fixture rule source, and the fixture user file.
    fn with_fixture_files() -> Result<Self, Box<dyn Error>> {
        let fixture_tree = Self::empty()?;
        fixture_tree.write_source(REPOSITORY_SOURCE, &fixture("repository.yaml")?)?;
        fixture_tree.write_source(LOCAL_SOURCE, &fixture("local.yaml")?)?;
        fixture_tree.write_source(".ea/rules.yaml", &fixture("rules.yaml")?)?;
        fixture_tree.write_user(&fixture("user.yaml")?)?;
        Ok(fixture_tree)
    }

    fn write_source(&self, rel: &str, text: &str) -> TestResult {
        let path = under(&self.source, rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, text)?;
        Ok(())
    }

    fn write_user(&self, text: &str) -> TestResult {
        if let Some(parent) = self.user_source.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&self.user_source, text)?;
        Ok(())
    }

    fn import(&self) -> Result<Vec<ReportRow>, ConfigError> {
        self.import_from(&self.source)
    }

    fn import_from(&self, source: &Path) -> Result<Vec<ReportRow>, ConfigError> {
        let project = project();
        let writer = CommittedWriter::import();
        import_config(&ConfigImport {
            source,
            output: &self.output,
            user_source: &self.user_source,
            user_output: &self.user_output,
            project: &project,
            writer: &writer,
        })
    }

    fn out(&self, rel: &str) -> PathBuf {
        under(&self.output.main_root, rel)
    }

    fn read_out(&self, rel: &str) -> Result<String, Box<dyn Error>> {
        Ok(fs::read_to_string(self.out(rel))?)
    }

    /// Loads the three written files through eawf-config, as the hub does.
    fn load(&self) -> Result<Layers, Box<dyn Error>> {
        let repository = self.read_out(".ea/config.toml")?;
        let local = self.read_out(".ea/local/config.toml")?;
        let user = fs::read_to_string(&self.user_output)?;
        Ok(load::layers(
            &CATALOGUE,
            &LayerInputs {
                user: Some(LayerText {
                    file: "config.toml",
                    text: &user,
                }),
                repository: Some(LayerText {
                    file: ".ea/config.toml",
                    text: &repository,
                }),
                local: Some(LayerText {
                    file: ".ea/local/config.toml",
                    text: &local,
                }),
            },
        )?)
    }
}

/// Returns the row of `key` read from `file`; each key read yields one row.
fn row<'r>(rows: &'r [ReportRow], file: &str, key: &str) -> Result<&'r ReportRow, String> {
    let mut found = rows.iter().filter(|row| row.file == file && row.key == key);
    match (found.next(), found.next()) {
        (Some(row), None) => Ok(row),
        _ => Err(format!("expected one row for {key} of {file} in {rows:#?}")),
    }
}

// The legacy key list and the importer's table.

/// Reads the fixture list: each key with its class.
fn fixture_keys() -> Result<Vec<(String, String)>, Box<dyn Error>> {
    let text = fixture("legacy-keys.tsv")?;
    let mut keys = Vec::new();
    for line in text.lines().filter(|line| !line.starts_with('#')) {
        let (key, class) = line
            .split_once('\t')
            .ok_or_else(|| format!("no tab in {line:?}"))?;
        keys.push((key.to_owned(), class.to_owned()));
    }
    Ok(keys)
}

/// Returns each legacy key that has not exactly one row in `table`, and
/// each row whose key is not a legacy key.
fn incomplete(table: &[LegacyKey], keys: &[(String, String)]) -> Vec<String> {
    let mut rows: BTreeMap<&str, usize> = BTreeMap::new();
    for legacy in table {
        *rows.entry(legacy.key).or_default() += 1;
    }
    let listed: BTreeSet<&str> = keys.iter().map(|(key, _)| key.as_str()).collect();
    let mut faults: Vec<String> = keys
        .iter()
        .filter(|(key, _)| rows.get(key.as_str()).copied() != Some(1))
        .map(|(key, _)| key.clone())
        .collect();
    faults.extend(
        rows.keys()
            .filter(|key| !listed.contains(*key))
            .map(|key| (*key).to_owned()),
    );
    faults
}

#[test]
fn legacy_keys_complete() -> TestResult {
    let keys = fixture_keys()?;
    let mut classes: BTreeMap<&str, usize> = BTreeMap::new();
    for (_, class) in &keys {
        *classes.entry(class.as_str()).or_default() += 1;
    }
    assert_eq!(
        classes,
        BTreeMap::from([("deprecated", 10), ("leaf", 75), ("retired", 158)])
    );
    let distinct: BTreeSet<&str> = keys.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(distinct.len(), 243);
    assert_eq!(incomplete(&LEGACY_KEYS, &keys), Vec::<String>::new());
    Ok(())
}

#[test]
fn legacy_keys_complete_fails_without_the_governor_row() -> TestResult {
    let keys = fixture_keys()?;
    let without: Vec<LegacyKey> = LEGACY_KEYS
        .iter()
        .filter(|legacy| legacy.key != "economics.governor")
        .copied()
        .collect();
    assert_eq!(incomplete(&without, &keys), ["economics.governor"]);

    let mut doubled = LEGACY_KEYS.to_vec();
    doubled.extend(LEGACY_KEYS.iter().filter(|l| l.key == "ui.theme").copied());
    assert_eq!(incomplete(&doubled, &keys), ["ui.theme"]);
    Ok(())
}

// Conversion of the fixture files.

#[test]
fn import_config_convert_loads_with_the_generation_project() -> TestResult {
    let tree = Fixture::with_fixture_files()?;
    let user_before = fs::read(&tree.user_source)?;
    let rows = tree.import()?;

    let layers = tree.load()?;
    let repository = layers.repository.ok_or("no repository file")?.model;
    assert_eq!(load::store_format(&repository), 2);
    assert_eq!(repository.project.code.as_str(), "ABC");
    assert_eq!(
        repository.project.name.as_ref().map(|name| name.as_str()),
        Some("Synthetic project")
    );
    for file in [
        tree.read_out(".ea/config.toml")?,
        tree.read_out(".ea/local/config.toml")?,
        fs::read_to_string(&tree.user_output)?,
    ] {
        let first = file.lines().next().unwrap_or_default();
        assert!(
            first.starts_with("#:schema https://github.com/")
                && first.ends_with("/config.schema.json"),
            "{first}"
        );
        assert!(file.contains("\nschema_version = \"2.0\"\n"), "{file}");
    }

    assert!(
        rows.iter().all(|row| row.action != Action::Unmapped),
        "{rows:#?}"
    );
    let report: Vec<ReportRow> = serde_json::from_str(&tree.read_out(REPORT)?)?;
    assert_eq!(report, rows);
    assert_eq!(fs::read(&tree.user_source)?, user_before);
    Ok(())
}

#[test]
fn import_config_convert_reports_user_only_keys_in_the_repository_file() -> TestResult {
    let tree = Fixture::with_fixture_files()?;
    let rows = tree.import()?;
    let layers = tree.load()?;

    for (key, target) in [
        ("operator.principal", "operator.principal"),
        ("economics.governor.max_concurrent_runs", "hub.max_runs"),
        (
            "economics.governor.max_in_flight_tokens",
            "budget.inflight_tokens",
        ),
    ] {
        let found = row(&rows, REPOSITORY_SOURCE, key)?;
        assert_eq!(found.action, Action::Reported, "{found:?}");
        assert_eq!(found.target.as_deref(), Some(target));
        let applied = row(&rows, USER_SOURCE, key)?;
        assert_eq!(applied.action, Action::Applied, "{applied:?}");
    }
    let repository = tree.read_out(".ea/config.toml")?;
    assert!(!repository.contains("OP-0002") && !repository.contains("max_runs"));

    let user = layers.user.ok_or("no user file")?.model;
    let hub = user.hub.ok_or("no hub table")?;
    assert_eq!(hub.max_runs.map(|runs| runs.get()), Some(6));
    let budget = user.budget.ok_or("no budget table")?;
    assert_eq!(budget.inflight_tokens.map(|t| t.get()), Some(2_000_000));
    Ok(())
}

#[test]
fn import_config_convert_applies_each_pinned_row() -> TestResult {
    let tree = Fixture::with_fixture_files()?;
    let rows = tree.import()?;
    use Action::{Applied, Dropped, Reported};
    for (file, key, target, action) in [
        (
            REPOSITORY_SOURCE,
            "schema_version",
            Some("schema_version"),
            Applied,
        ),
        (
            REPOSITORY_SOURCE,
            "project.code",
            Some("project.code"),
            Reported,
        ),
        (
            REPOSITORY_SOURCE,
            "project.title",
            Some("project.name"),
            Reported,
        ),
        (REPOSITORY_SOURCE, "project.domains", None, Dropped),
        (
            REPOSITORY_SOURCE,
            "runtime.preference",
            Some("routing.routes.default"),
            Applied,
        ),
        (
            REPOSITORY_SOURCE,
            "research.agent_count",
            Some("research.agent_count"),
            Applied,
        ),
        (REPOSITORY_SOURCE, "research.default_depth", None, Dropped),
        (
            REPOSITORY_SOURCE,
            "preferences.auto_choose",
            Some("approvals.forks"),
            Applied,
        ),
        (
            REPOSITORY_SOURCE,
            "verify.juror_wall_clock_seconds",
            None,
            Dropped,
        ),
        (
            REPOSITORY_SOURCE,
            "economics.governor.admission",
            None,
            Dropped,
        ),
        (REPOSITORY_SOURCE, "vcs.auto_push", None, Dropped),
        (
            REPOSITORY_SOURCE,
            "vcs.coauthor.mode",
            Some("vcs.coauthor.mode"),
            Reported,
        ),
        (REPOSITORY_SOURCE, "estimation.buckets", None, Dropped),
        (REPOSITORY_SOURCE, "flow.auto_accept.ship", None, Dropped),
        (LOCAL_SOURCE, "ui.glyphs", Some("console.glyphs"), Applied),
        (
            LOCAL_SOURCE,
            "local.scratch_root",
            Some("local.scratch_root"),
            Reported,
        ),
        (
            LOCAL_SOURCE,
            "runtime.auto_certify",
            Some("hub.auto_certify"),
            Reported,
        ),
        (
            LOCAL_SOURCE,
            "vcs.coauthor.mode",
            Some("vcs.coauthor.mode"),
            Applied,
        ),
        (USER_SOURCE, "runtime.preference", None, Dropped),
        (
            USER_SOURCE,
            "runtime.models.claude",
            Some("providers.claude.models"),
            Applied,
        ),
        (
            USER_SOURCE,
            "runtime.claude.stall_interval_s",
            Some("providers.claude.stall_seconds"),
            Reported,
        ),
        (
            USER_SOURCE,
            "runtime.codex.stall_interval_s",
            Some("providers.codex.stall_seconds"),
            Applied,
        ),
        (
            USER_SOURCE,
            "runtime.claude.permission_wait_s",
            Some("providers.claude.permission_wait_seconds"),
            Reported,
        ),
        (
            USER_SOURCE,
            "economics.governor.max_in_flight_cost_microusd",
            None,
            Dropped,
        ),
        (
            USER_SOURCE,
            "local.scratch_root",
            Some("local.scratch_root"),
            Dropped,
        ),
        (
            USER_SOURCE,
            "preferences.auto_choose",
            Some("approvals.forks"),
            Reported,
        ),
        (USER_SOURCE, "ui.theme", Some("console.theme"), Applied),
        (
            USER_SOURCE,
            "reflect.pricing.overrides",
            Some("reflect.pricing.overrides"),
            Applied,
        ),
        (
            USER_SOURCE,
            "agents.extra_tools",
            Some("agents.extra_tools"),
            Applied,
        ),
    ] {
        let found = row(&rows, file, key)?;
        assert_eq!(
            (found.target.as_deref(), found.action),
            (target, action),
            "{found:?}"
        );
        if action != Applied {
            assert!(found.reason.is_some(), "{found:?}");
        }
    }

    let layers = tree.load()?;
    let repository = layers.repository.ok_or("no repository file")?.model;
    let profiles: Vec<&str> = repository
        .rules
        .as_ref()
        .and_then(|rules| rules.profiles.as_ref())
        .ok_or("no rules.profiles")?
        .iter()
        .map(|profile| profile.as_str())
        .collect();
    assert_eq!(profiles, ["core"]);
    let profile_rows: Vec<(Action, Option<&str>)> = rows
        .iter()
        .filter(|row| row.file == REPOSITORY_SOURCE && row.key == "profiles.enabled")
        .map(|row| (row.action, row.reason.as_deref()))
        .collect();
    assert_eq!(
        profile_rows,
        [
            (Applied, None),
            (Reported, Some("not a built-in profile in 0.1.0: docs")),
        ]
    );

    // The default route keeps the built-in effort and takes the first
    // model of the built-in Codex ladder.
    let codex_models = CATALOGUE
        .settings
        .iter()
        .filter(|setting| setting.key == "providers.<p>.models")
        .find_map(|setting| match setting.default {
            DefaultValue::PerProvider { codex, .. } => codex,
            DefaultValue::Unset | DefaultValue::Literal(_) | DefaultValue::Derived(_) => None,
        })
        .ok_or("no built-in Codex models")?;
    let first_model = codex_models.split('"').nth(1).ok_or("no model id")?;
    let routes = repository
        .routing
        .and_then(|routing| routing.routes)
        .ok_or("no routing.routes")?;
    let default = Selector::try_from("default".to_owned())?;
    let Some(RouteChoice::One(route)) = routes.get(&default) else {
        return Err("no single default route".into());
    };
    assert_eq!(
        (route.model.as_str(), route.effort.as_str()),
        (first_model, "high")
    );
    assert!(
        tree.read_out(".ea/config.toml")?
            .contains("provider = \"codex\"")
    );

    let user = fs::read_to_string(&tree.user_output)?;
    assert!(
        user.contains("[reflect.pricing.overrides.\"gpt-6.1-sol\"]"),
        "{user}"
    );
    assert!(user.contains("effective_from = \"2026-01-01\""), "{user}");
    assert!(user.contains("\"*\" = [\"Bash\"]"), "{user}");
    assert!(!user.contains(".eawf"), "{user}");
    Ok(())
}

#[test]
fn import_config_convert_rerun_reports_nothing() -> TestResult {
    let tree = Fixture::with_fixture_files()?;
    assert!(!tree.import()?.is_empty());
    let written = [
        tree.read_out(".ea/config.toml")?,
        tree.read_out(".ea/local/config.toml")?,
        fs::read_to_string(&tree.user_output)?,
        tree.read_out(REPORT)?,
    ];

    assert_eq!(tree.import()?, Vec::<ReportRow>::new());
    // Converting the output tree, which holds no YAML file, reports nothing
    // either.
    assert_eq!(
        tree.import_from(&tree.output.main_root)?,
        Vec::<ReportRow>::new()
    );

    let after = [
        tree.read_out(".ea/config.toml")?,
        tree.read_out(".ea/local/config.toml")?,
        fs::read_to_string(&tree.user_output)?,
        tree.read_out(REPORT)?,
    ];
    assert_eq!(after, written);
    Ok(())
}

#[test]
fn import_config_convert_reports_an_unknown_key_as_unmapped() -> TestResult {
    let tree = Fixture::empty()?;
    tree.write_source(
        REPOSITORY_SOURCE,
        "colour: blue\nruntime:\n  colour: red\n  claude: 7\nresearch:\n  agent_count: null\nruntime_x:\n  a: 1\n",
    )?;
    let rows = tree.import()?;

    for key in ["colour", "runtime.colour", "runtime.claude", "runtime_x"] {
        let found = row(&rows, REPOSITORY_SOURCE, key)?;
        assert_eq!(
            (found.target.as_deref(), found.action),
            (None, Action::Unmapped)
        );
    }
    let unset = row(&rows, REPOSITORY_SOURCE, "research.agent_count")?;
    assert_eq!(unset.action, Action::Dropped);
    assert_eq!(rows.len(), 5, "{rows:#?}");
    let repository = tree.read_out(".ea/config.toml")?;
    assert!(!repository.contains("colour") && !repository.contains("agent_count"));
    Ok(())
}

#[test]
fn import_config_convert_writes_schema_and_project_for_an_empty_mapping() -> TestResult {
    let tree = Fixture::empty()?;
    tree.write_source(REPOSITORY_SOURCE, "{}\n")?;
    assert_eq!(tree.import()?, Vec::<ReportRow>::new());
    let repository = tree.read_out(".ea/config.toml")?;
    let body: Vec<&str> = repository.lines().skip(1).collect();
    assert_eq!(
        body,
        [
            "schema_version = \"2.0\"",
            "",
            "[project]",
            "code = \"ABC\"",
            "name = \"Synthetic project\"",
        ]
    );
    assert_eq!(tree.read_out(REPORT)?.trim(), "[]");
    assert!(!tree.out(".ea/local/config.toml").exists());
    assert!(!tree.user_output.exists());
    Ok(())
}

#[test]
fn import_config_convert_writes_nothing_without_a_source_file() -> TestResult {
    let tree = Fixture::empty()?;
    assert_eq!(tree.import()?, Vec::<ReportRow>::new());
    for rel in [
        ".ea/config.toml",
        ".ea/local/config.toml",
        ".ea/rules.yaml",
        REPORT,
    ] {
        assert!(!tree.out(rel).exists(), "{rel}");
    }
    assert!(!tree.user_output.exists());
    Ok(())
}

#[test]
fn import_config_convert_refuses_yaml_outside_the_subset() -> TestResult {
    let tree = Fixture::empty()?;
    tree.write_source(REPOSITORY_SOURCE, "base: &base\n  a: 1\n")?;
    let refused = tree.import();
    assert!(
        matches!(
            refused,
            Err(ConfigError::Yaml(YamlError::FeatureRefused { ref file, .. })) if file == REPOSITORY_SOURCE
        ),
        "{refused:?}"
    );
    assert!(!tree.out(".ea/config.toml").exists());
    Ok(())
}

#[test]
fn import_config_convert_refuses_a_value_its_key_does_not_admit() -> TestResult {
    let tree = Fixture::with_fixture_files()?;
    tree.write_source(LOCAL_SOURCE, "research:\n  agent_count: 40\n")?;
    let refused = tree.import();
    assert!(
        matches!(
            refused,
            Err(ConfigError::Load(LoadError::Invalid { ref file, .. })) if file == ".ea/local/config.toml"
        ),
        "{refused:?}"
    );
    for rel in [
        ".ea/config.toml",
        ".ea/local/config.toml",
        ".ea/rules.yaml",
        REPORT,
    ] {
        assert!(!tree.out(rel).exists(), "{rel}");
    }
    assert!(!tree.user_output.exists());
    Ok(())
}

#[test]
fn import_config_convert_merge_reports_differences_and_keeps_the_config() -> TestResult {
    let tree = Fixture::with_fixture_files()?;
    let existing = "#:schema https://example.invalid/config.schema.json\n\
        schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n\n\
        [research]\nagent_count = 6\n\n[rules]\nprofiles = [\"core\", \"python\"]\n";
    fs::write(tree.out(".ea/config.toml"), existing)?;

    let rows = merge_config(&tree.source, &tree.output, &project())?;

    assert_eq!(tree.read_out(".ea/config.toml")?, existing);
    assert!(
        rows.iter().all(|row| row.action != Action::Applied),
        "{rows:#?}"
    );
    for (key, reason) in [
        ("profiles.enabled", "differs from .ea/config.toml"),
        ("preferences.auto_choose", "absent from .ea/config.toml"),
        ("runtime.preference", "absent from .ea/config.toml"),
        (
            "vcs.coauthor.require_trailer",
            "absent from .ea/config.toml",
        ),
    ] {
        let found: Vec<&ReportRow> = rows
            .iter()
            .filter(|row| row.file == REPOSITORY_SOURCE && row.key == key)
            .filter(|row| row.reason.as_deref().is_some_and(|r| r.starts_with(reason)))
            .collect();
        assert!(
            matches!(found.as_slice(), [row] if row.action == Action::Reported),
            "{key}: {rows:#?}"
        );
    }
    // Values the kept file already holds are not listed; dropped keys are.
    for key in ["research.agent_count", "schema_version"] {
        assert!(rows.iter().all(|row| row.key != key), "{key} in {rows:#?}");
    }
    assert_eq!(
        row(&rows, REPOSITORY_SOURCE, "research.default_depth")?.action,
        Action::Dropped
    );
    let report: Vec<ReportRow> = serde_json::from_str(&tree.read_out(REPORT)?)?;
    assert_eq!(report, rows);
    assert!(!tree.out(".ea/local/config.toml").exists());
    assert!(!tree.out(".ea/rules.yaml").exists());
    Ok(())
}

#[test]
fn import_config_convert_keeps_only_built_in_profiles_of_f5() -> TestResult {
    let archive = fs::File::open(Path::new(FIXTURES).join("../legacy/F5.tar.gz"))?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    let mut config = None;
    for entry in tar.entries()? {
        let mut entry = entry?;
        if entry.path()?.ends_with(".ea/config.yaml") {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut entry, &mut text)?;
            config = Some(text);
        }
    }
    let tree = Fixture::empty()?;
    tree.write_source(
        REPOSITORY_SOURCE,
        &config.ok_or("F5 has no .ea/config.yaml")?,
    )?;
    let rows = tree.import()?;

    let repository = tree.read_out(".ea/config.toml")?;
    let layers = load::layers(
        &CATALOGUE,
        &LayerInputs {
            repository: Some(LayerText {
                file: ".ea/config.toml",
                text: &repository,
            }),
            ..LayerInputs::default()
        },
    )?;
    let model = layers.repository.ok_or("no repository file")?.model;
    let profiles: Vec<&str> = model
        .rules
        .as_ref()
        .and_then(|rules| rules.profiles.as_ref())
        .ok_or("no rules.profiles")?
        .iter()
        .map(|profile| profile.as_str())
        .collect();
    assert_eq!(profiles, ["core", "python"]);
    let reported: Vec<&str> = rows
        .iter()
        .filter(|row| row.key == "profiles.enabled" && row.action == Action::Reported)
        .filter_map(|row| row.reason.as_deref())
        .collect();
    assert_eq!(
        reported,
        [
            "not a built-in profile in 0.1.0: research",
            "not a built-in profile in 0.1.0: agent_driven",
            "not a built-in profile in 0.1.0: quality",
        ]
    );
    assert!(
        rows.iter().all(|row| row.action != Action::Unmapped),
        "{rows:#?}"
    );
    Ok(())
}

// The rule source and branch overrides.

#[test]
fn import_config_rules_copy_is_byte_for_byte() -> TestResult {
    let tree = Fixture::with_fixture_files()?;
    let mut source = fixture("rules.yaml")?.into_bytes();
    source.extend_from_slice(b"# crlf\r\n# trailing space \t\n\xef\xbb\xbf# no final newline");
    fs::write(under(&tree.source, ".ea/rules.yaml"), &source)?;
    tree.import()?;
    assert_eq!(fs::read(tree.out(".ea/rules.yaml"))?, source);

    // In place, the rule source is left as it is.
    let in_place = Fixture::with_fixture_files()?;
    let in_place_tree = Fixture {
        output: Repo {
            main_root: in_place.source.clone(),
            class: Class::Legacy07,
        },
        ..in_place
    };
    let before = fs::read(under(&in_place_tree.source, ".ea/rules.yaml"))?;
    in_place_tree.import()?;
    assert_eq!(
        fs::read(under(&in_place_tree.source, ".ea/rules.yaml"))?,
        before
    );
    assert!(in_place_tree.out(".ea/config.toml").exists());
    Ok(())
}

#[test]
fn import_config_rules_copy_refuses_branch_overrides_listing_each_file() -> TestResult {
    let tree = Fixture::with_fixture_files()?;
    tree.write_source(".ea/branches/release.yaml", "research:\n  agent_count: 2\n")?;
    tree.write_source(".ea/branches/main/config.yaml", "vcs: {}\n")?;
    let refused = tree.import();
    let Err(ConfigError::BranchOverrides { files }) = &refused else {
        return Err(format!("expected a refusal, got {refused:?}").into());
    };
    let expected = [".ea/branches/main/config.yaml", ".ea/branches/release.yaml"];
    assert_eq!(files, &expected);
    let message = refused
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default();
    for file in expected {
        assert!(message.contains(file), "{message}");
    }
    for rel in [
        ".ea/config.toml",
        ".ea/local/config.toml",
        ".ea/rules.yaml",
        REPORT,
    ] {
        assert!(!tree.out(rel).exists(), "{rel}");
    }
    assert!(!tree.user_output.exists());
    Ok(())
}

#[test]
fn import_config_rules_copy_refuses_an_empty_branches_folder() -> TestResult {
    let tree = Fixture::with_fixture_files()?;
    fs::create_dir_all(under(&tree.source, ".ea/branches"))?;
    let refused = tree.import();
    assert!(
        matches!(&refused, Err(ConfigError::BranchOverrides { files }) if files.is_empty()),
        "{refused:?}"
    );
    assert!(!tree.out(".ea/config.toml").exists());
    Ok(())
}

#[test]
fn import_config_convert_reports_every_key_against_a_config_it_keeps() -> TestResult {
    let tree = Fixture::with_fixture_files()?;
    let existing = "schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n\n\
        [research]\nagent_count = 6\n";
    fs::write(tree.out(".ea/config.toml"), existing)?;

    let rows = tree.import()?;

    assert_eq!(tree.read_out(".ea/config.toml")?, existing);
    let repository: Vec<&ReportRow> = rows
        .iter()
        .filter(|row| row.file == REPOSITORY_SOURCE)
        .collect();
    assert!(!repository.is_empty(), "{rows:#?}");
    assert!(
        repository.iter().all(|row| row.action != Action::Applied),
        "{rows:#?}"
    );
    let absent = row(&rows, REPOSITORY_SOURCE, "preferences.auto_choose")?;
    assert_eq!(absent.action, Action::Reported);
    assert!(
        absent
            .reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with("absent from .ea/config.toml"))
    );
    assert_eq!(
        row(&rows, REPOSITORY_SOURCE, "research.default_depth")?.action,
        Action::Dropped
    );
    // The local file had no target, so it is converted as before.
    assert!(tree.out(".ea/local/config.toml").is_file());
    let report: Vec<ReportRow> = serde_json::from_str(&tree.read_out(REPORT)?)?;
    assert_eq!(report, rows);

    // A rerun finds every file reported before and reports nothing.
    assert_eq!(tree.import()?, Vec::<ReportRow>::new());
    let report: Vec<ReportRow> = serde_json::from_str(&tree.read_out(REPORT)?)?;
    assert_eq!(report, rows);
    Ok(())
}

#[test]
fn import_config_convert_reports_a_kept_file_beside_one_it_converts() -> TestResult {
    let tree = Fixture::with_fixture_files()?;
    assert!(!tree.import()?.is_empty());
    let first: Vec<ReportRow> = serde_json::from_str(&tree.read_out(REPORT)?)?;
    // A new 0.7.4 local file meets the local file the first run wrote,
    // which is kept; the earlier rows of the other files stay listed.
    fs::remove_file(tree.out(REPORT))?;
    fs::write(
        tree.out(REPORT),
        serde_json::to_vec(
            &first
                .iter()
                .filter(|row| row.file != LOCAL_SOURCE)
                .cloned()
                .collect::<Vec<_>>(),
        )?,
    )?;
    let rows = tree.import()?;
    assert!(!rows.is_empty(), "the kept local file is compared");
    assert!(rows.iter().all(|row| row.file == LOCAL_SOURCE), "{rows:#?}");
    assert!(
        rows.iter().all(|row| row.action != Action::Applied),
        "{rows:#?}"
    );
    assert!(report_lists(&tree, LOCAL_SOURCE)?);
    assert!(report_lists(&tree, REPOSITORY_SOURCE)?);
    assert!(report_lists(&tree, USER_SOURCE)?);
    Ok(())
}

/// Whether the written report holds a row read from `file`.
fn report_lists(tree: &Fixture, file: &str) -> Result<bool, Box<dyn Error>> {
    let report: Vec<ReportRow> = serde_json::from_str(&tree.read_out(REPORT)?)?;
    Ok(report.iter().any(|row| row.file == file))
}
