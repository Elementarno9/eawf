//! The configuration layer loader: the TOML subset, unknown keys with the
//! nearest valid key, the layer of each scope, `schema_version` per file,
//! and retired and renamed keys.

use eawf_config::catalogue::{CATALOGUE, Catalogue, Renamed, Retired, Scope};
use eawf_config::load::{self, LayerInputs, LayerText, Layers, LoadError, LoadedFile, TomlFeature};
use eawf_config::model::{BUILT_IN_PROFILES, RepositoryFile};
use eawf_model::error::{ErrorCode, ExitCode};

const USER: &str = "config.toml";
const REPOSITORY: &str = ".ea/config.toml";
const LOCAL: &str = ".ea/local/config.toml";

fn user(text: &str) -> Result<Layers, LoadError> {
    load_with(
        &CATALOGUE,
        LayerInputs {
            user: Some(LayerText { file: USER, text }),
            ..LayerInputs::default()
        },
    )
}

fn repository(text: &str) -> Result<Layers, LoadError> {
    repository_with(&CATALOGUE, text)
}

fn repository_with(catalogue: &Catalogue<'_>, text: &str) -> Result<Layers, LoadError> {
    load_with(
        catalogue,
        LayerInputs {
            repository: Some(LayerText {
                file: REPOSITORY,
                text,
            }),
            ..LayerInputs::default()
        },
    )
}

fn local(text: &str) -> Result<Layers, LoadError> {
    load_with(
        &CATALOGUE,
        LayerInputs {
            local: Some(LayerText { file: LOCAL, text }),
            ..LayerInputs::default()
        },
    )
}

fn load_with(catalogue: &Catalogue<'_>, inputs: LayerInputs<'_>) -> Result<Layers, LoadError> {
    load::layers(catalogue, &inputs)
}

/// Returns the refusal of a load, `None` when it was admitted, and checks
/// that the refusal exits 2.
fn refusal(result: Result<Layers, LoadError>) -> Option<LoadError> {
    let error = result.err()?;
    assert_eq!(error.code().exit(), Some(ExitCode::ValidationError));
    Some(error)
}

fn loaded_repository(result: Result<Layers, LoadError>) -> Option<LoadedFile<RepositoryFile>> {
    result.ok()?.repository
}

mod toml_subset_refusals {
    use super::*;

    const MULTI_LINE_INLINE_TABLE: &str = concat!(
        "schema_version = \"2.0\"\n",
        "\n",
        "[project]\n",
        "code = \"ABC\"\n",
        "\n",
        "[routing.routes]\n",
        "test = {\n",
        "  provider = \"codex\", model = \"gpt-6.1-terra\", effort = \"medium\",\n",
        "}\n",
    );

    fn feature_at(error: &LoadError) -> Option<(TomlFeature, &str, usize)> {
        if let LoadError::FeatureRefused {
            feature,
            file,
            line,
        } = error
        {
            Some((*feature, file.as_str(), *line))
        } else {
            None
        }
    }

    #[test]
    fn refuses_a_date_value_at_its_line() {
        let error = refusal(user(include_str!("fixtures/load/feature_date.toml")))
            .expect("the load is refused");
        assert_eq!(
            feature_at(&error).expect("a feature refusal"),
            (TomlFeature::Date, USER, 5)
        );
        assert_eq!(error.code(), ErrorCode::ConfigTomlFeatureRefused);
        assert_eq!(
            error.to_string(),
            "config_toml_feature_refused: date at config.toml:5"
        );
    }

    #[test]
    fn refuses_a_time_value_at_its_line() {
        let error = refusal(repository(include_str!("fixtures/load/feature_time.toml")))
            .expect("the load is refused");
        assert_eq!(
            feature_at(&error).expect("a feature refusal"),
            (TomlFeature::Time, REPOSITORY, 5)
        );
    }

    #[test]
    fn refuses_a_date_time_value_at_its_line() {
        let error = refusal(local(include_str!("fixtures/load/feature_date_time.toml")))
            .expect("the load is refused");
        assert_eq!(
            feature_at(&error).expect("a feature refusal"),
            (TomlFeature::DateTime, LOCAL, 4)
        );
        assert_eq!(
            error.to_string(),
            "config_toml_feature_refused: date-time at .ea/local/config.toml:4"
        );
    }

    #[test]
    fn refuses_an_inline_table_spanning_several_lines_at_its_first_line() {
        let error = refusal(repository(MULTI_LINE_INLINE_TABLE)).expect("the load is refused");
        assert_eq!(
            feature_at(&error).expect("a feature refusal"),
            (TomlFeature::MultiLineInlineTable, REPOSITORY, 7)
        );
    }

    #[test]
    fn refuses_an_array_of_inline_tables_at_its_line() {
        let error = refusal(repository(include_str!(
            "fixtures/load/feature_array_of_inline_tables.toml"
        )))
        .expect("the load is refused");
        assert_eq!(
            feature_at(&error).expect("a feature refusal"),
            (TomlFeature::ArrayOfInlineTables, REPOSITORY, 7)
        );
    }

    #[test]
    fn admits_the_subset_and_keeps_env_syntax_literal() {
        let file = loaded_repository(repository(include_str!(
            "fixtures/load/subset_admitted.toml"
        )))
        .expect("the repository file loads");
        let name = file.model.project.name.as_ref().map(|name| name.as_str());
        assert_eq!(name, Some("${PROJECT_NAME}"));
        let routes = file
            .model
            .routing
            .as_ref()
            .and_then(|routing| routing.routes.as_ref())
            .expect("routing.routes");
        assert_eq!(routes.len(), 2);
        let max_rounds = file
            .model
            .approvals
            .as_ref()
            .and_then(|approvals| approvals.fix_loop.as_ref())
            .and_then(|fix_loop| fix_loop.max_rounds)
            .map(|rounds| rounds.get());
        assert_eq!(max_rounds, Some(2));
        assert_eq!(file.file, REPOSITORY);
        assert!(file.renamed.is_empty());
    }

    #[test]
    fn keeps_the_file_line_of_every_value() {
        let file = loaded_repository(repository(include_str!(
            "fixtures/load/subset_admitted.toml"
        )))
        .expect("the repository file loads");
        let line_of = |key: &str| {
            file.origins
                .iter()
                .find(|origin| origin.key == key)
                .map(|origin| origin.line)
        };
        assert_eq!(line_of("schema_version"), Some(2));
        assert_eq!(line_of("project.code"), Some(3));
        assert_eq!(line_of("project.name"), Some(4));
        assert_eq!(line_of("approvals.accept"), Some(21));
        assert_eq!(line_of("approvals.fix_loop.max_rounds"), Some(22));
        assert!(line_of("routing.routes").is_some());
    }
}

mod config_unknown_key_nearest {
    use super::*;

    fn unknown(error: &LoadError) -> Option<(&str, &str, usize, Option<&str>)> {
        if let LoadError::UnknownKey {
            key,
            file,
            line,
            nearest,
        } = error
        {
            Some((key.as_str(), file.as_str(), *line, nearest.as_deref()))
        } else {
            None
        }
    }

    #[test]
    fn refuses_foo_bar_naming_file_line_and_a_valid_nearest_key() {
        let error = refusal(repository(include_str!("fixtures/load/unknown_key.toml")))
            .expect("the load is refused");
        let (key, file, line, nearest) = unknown(&error).expect("an unknown key refusal");
        assert_eq!((key, file, line), ("foo.bar", REPOSITORY, 2));
        let nearest = nearest.expect("no nearest key");
        assert!(
            CATALOGUE.settings.iter().any(|setting| {
                setting.key == nearest
                    || ["claude", "codex"]
                        .iter()
                        .any(|p| setting.key.replace("<p>", p) == nearest)
            }),
            "{nearest} is not a catalogue key"
        );
        assert_eq!(error.code(), ErrorCode::SchemaValidationFailed);
        assert!(
            error
                .to_string()
                .contains(&format!("nearest valid key: {nearest}"))
        );
    }

    #[test]
    fn refuses_research_default_depth_naming_research_default_rounds() {
        let error = refusal(repository(include_str!(
            "fixtures/load/unknown_key_default_depth.toml"
        )))
        .expect("the load is refused");
        assert_eq!(
            unknown(&error).expect("an unknown key refusal"),
            (
                "research.default_depth",
                REPOSITORY,
                7,
                Some("research.default_rounds")
            )
        );
        assert_eq!(
            error.to_string(),
            "schema_validation_failed: research.default_depth is not a configuration key \
             at .ea/config.toml:7; nearest valid key: research.default_rounds"
        );
    }
}

mod config_layer_scope {
    use super::*;

    fn layer_refused(error: &LoadError) -> Option<(&str, &str, Scope)> {
        if let LoadError::LayerRefused {
            key, file, scope, ..
        } = error
        {
            Some((key.as_str(), file.as_str(), *scope))
        } else {
            None
        }
    }

    #[test]
    fn refuses_accounts_claude_auth_in_the_repository_file() {
        let error = refusal(repository(include_str!(
            "fixtures/load/repository_accounts_auth.toml"
        )))
        .expect("the load is refused");
        assert_eq!(error.code(), ErrorCode::ConfigLayerRefused);
        assert_eq!(
            error.to_string(),
            "config_layer_refused: accounts.claude.auth may not be set in .ea/config.toml (scope user)"
        );
    }

    #[test]
    fn refuses_local_scratch_root_in_the_local_file() {
        let error = refusal(local(include_str!("fixtures/load/local_scratch_root.toml")))
            .expect("the load is refused");
        assert_eq!(
            layer_refused(&error).expect("a layer refusal"),
            ("local.scratch_root", LOCAL, Scope::User)
        );
    }

    #[test]
    fn refuses_providers_claude_driver_in_the_repository_file() {
        let error = refusal(repository(include_str!(
            "fixtures/load/repository_claude_driver.toml"
        )))
        .expect("the load is refused");
        assert_eq!(
            layer_refused(&error).expect("a layer refusal"),
            ("providers.claude.driver", REPOSITORY, Scope::User)
        );
    }

    #[test]
    fn refuses_project_code_in_the_user_file() {
        let error = refusal(user(include_str!("fixtures/load/user_project_code.toml")))
            .expect("the load is refused");
        assert_eq!(
            layer_refused(&error).expect("a layer refusal"),
            ("project.code", USER, Scope::Repo)
        );
    }

    #[test]
    fn refuses_an_unguarded_key_in_a_projects_table() {
        let error = refusal(user(include_str!(
            "fixtures/load/user_projects_unguarded.toml"
        )))
        .expect("the load is refused");
        assert_eq!(
            layer_refused(&error).expect("a layer refusal"),
            ("projects.ABC.vcs.host", USER, Scope::Repo)
        );
        assert!(matches!(error, LoadError::LayerRefused { line: 7, .. }));
    }

    #[test]
    fn admits_a_guarded_key_in_a_projects_table() {
        let layers = user(include_str!("fixtures/load/user_projects_guarded.toml"))
            .expect("the user file loads");
        let file = layers.user.expect("no user layer");
        assert!(file
            .origins
            .iter()
            .any(|origin| origin.key == "projects.ABC.approvals.prerelease" && origin.line == 8));
    }
}

mod config_schema_version_and_retired {
    use super::*;

    const RETIRED: [Retired; 1] = [Retired {
        key: "flow.budget.enforce",
        reason: "its budget reader has no caller",
        since: "0.1.0",
    }];

    const RENAMED: [Renamed; 1] = [Renamed {
        old: "research.default_depth",
        new: "research.default_rounds",
        since: "0.1.0",
    }];

    /// Returns the message of a refusal by the closed model, `None` for an
    /// admitted load or another refusal.
    fn invalid(result: Result<Layers, LoadError>) -> Option<String> {
        let error = refusal(result)?;
        assert_eq!(error.code(), ErrorCode::SchemaValidationFailed);
        matches!(error, LoadError::Invalid { .. }).then(|| error.to_string())
    }

    #[test]
    fn refuses_every_file_without_schema_version() {
        for message in [
            invalid(repository(include_str!(
                "fixtures/load/repository_no_schema_version.toml"
            )))
            .expect("the closed model refuses the file"),
            invalid(user(include_str!(
                "fixtures/load/user_no_schema_version.toml"
            )))
            .expect("the closed model refuses the file"),
            invalid(local(include_str!(
                "fixtures/load/local_no_schema_version.toml"
            )))
            .expect("the closed model refuses the file"),
        ] {
            assert!(message.contains("schema_version"), "{message}");
        }
    }

    #[test]
    fn refuses_schema_version_3_in_the_user_and_local_files() {
        let user_message = invalid(user(include_str!(
            "fixtures/load/user_schema_version_3.toml"
        )))
        .expect("the closed model refuses the file");
        assert!(user_message.starts_with("schema_validation_failed: config.toml:1 "));
        let local_message = invalid(local(include_str!(
            "fixtures/load/local_schema_version_3.toml"
        )))
        .expect("the closed model refuses the file");
        assert!(local_message.starts_with("schema_validation_failed: .ea/local/config.toml:1 "));
    }

    #[test]
    fn hands_the_repository_store_format_to_the_store_check() {
        let two = loaded_repository(repository(include_str!(
            "fixtures/load/repository_schema_version_2.toml"
        )))
        .expect("the repository file loads");
        assert_eq!(load::store_format(&two.model), 2);
        let three = loaded_repository(repository(include_str!(
            "fixtures/load/repository_schema_version_3.toml"
        )))
        .expect("the repository file loads");
        assert_eq!(load::store_format(&three.model), 3);
    }

    #[test]
    fn refuses_a_retired_key_with_its_release_and_reason() {
        let catalogue = Catalogue {
            retired: &RETIRED,
            ..CATALOGUE
        };
        let error = refusal(repository_with(
            &catalogue,
            include_str!("fixtures/load/retired_key.toml"),
        ))
        .expect("the load is refused");
        assert_eq!(error.code(), ErrorCode::ConfigKeyRetired);
        assert!(matches!(error, LoadError::KeyRetired { line: 7, .. }));
        assert_eq!(
            error.to_string(),
            "config_key_retired: flow.budget.enforce was removed in 0.1.0: \
             its budget reader has no caller; run eawf config check --fix"
        );
    }

    #[test]
    fn loads_a_renamed_key_under_its_new_name() {
        let catalogue = Catalogue {
            renamed: &RENAMED,
            ..CATALOGUE
        };
        let file = loaded_repository(repository_with(
            &catalogue,
            include_str!("fixtures/load/renamed_key.toml"),
        ))
        .expect("the repository file loads");
        let rounds = file
            .model
            .research
            .as_ref()
            .and_then(|research| research.default_rounds)
            .map(|rounds| rounds.get());
        assert_eq!(rounds, Some(2));
        let findings: Vec<String> = file.renamed.iter().map(ToString::to_string).collect();
        assert_eq!(
            findings,
            ["config_key_renamed research.default_depth -> research.default_rounds"]
        );
        assert!(
            file.origins
                .iter()
                .any(|origin| origin.key == "research.default_rounds" && origin.line == 7)
        );
    }
}

#[test]
fn rules_profiles_admits_only_built_in_profiles() {
    let file = |id: &str| {
        format!("schema_version = \"2.0\"\nproject.code = \"ABC\"\nrules.profiles = [\"{id}\"]\n")
    };
    for id in BUILT_IN_PROFILES {
        assert_eq!(refusal(repository(&file(id))), None, "{id}");
    }
    for id in ["agent_driven", "research", "docs", "Core", ""] {
        let refused = refusal(repository(&file(id)));
        assert!(
            matches!(&refused, Some(LoadError::Invalid { message, .. })
                if message.contains(&format!("{id:?}")) && message.contains("core, python or plotting")),
            "{id}: {refused:?}"
        );
    }
}

mod repository_own_file {
    use super::*;

    /// This repository's committed configuration file, which every hub that
    /// manages the repository loads.
    const OWN: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../.ea/config.toml"
    ));

    #[test]
    fn loads_this_repositorys_committed_config_toml() {
        let loaded = repository(OWN);
        assert!(loaded.is_ok(), "{loaded:?}");
        let file = loaded_repository(loaded).expect("the repository file loads");
        assert_eq!(file.model.project.code.as_str(), "EAWF");
    }
}
