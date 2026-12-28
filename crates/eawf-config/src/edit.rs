//! Editing one key of a layer file in place: the TOML document is edited
//! through `toml_edit`, so every comment, blank line, key order and value
//! format outside the edited value stays as written.

use toml::Value;
use toml_edit::{DocumentMut, Item, Table};

use crate::catalogue::{Catalogue, ValueType};
use crate::load::is_key;

/// A value given as a TOML literal, such as `3`, `"ask"` or `["a"]`.
#[derive(Debug, Clone)]
pub struct Literal {
    /// The value as written, for the document.
    written: toml_edit::Value,
    /// The value it stands for, for comparisons.
    value: Value,
}

/// One change to one key.
#[derive(Debug, Clone)]
pub enum Change {
    /// Sets the key to the value, keeping the comments around it.
    Set(Literal),
    /// Removes the key.
    Unset,
    /// Appends the value to the key's list unless the list holds it;
    /// creates the list when the key is unset.
    Add(Literal),
    /// Removes every item equal to the value from the key's list.
    Remove(Literal),
}

/// Why a change could not be made.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EditError {
    /// The value is not one TOML literal.
    #[error("{text} is not a TOML literal: {reason}")]
    Literal {
        /// The text given.
        text: String,
        /// The parser's description of the fault.
        reason: String,
    },
    /// The file is not TOML.
    #[error("the file is not TOML: {reason}")]
    Parse {
        /// The parser's description of the fault.
        reason: String,
    },
    /// The key is not set, so it cannot be unset or have an item removed.
    #[error("{key} is not set in this file")]
    NotSet {
        /// The dotted key.
        key: String,
    },
    /// The key, or a table on its path, holds a value of another kind.
    #[error("{key} does not hold a {expected}")]
    WrongKind {
        /// The dotted key or table.
        key: String,
        /// What the change needs there: `list` or `table`.
        expected: &'static str,
    },
}

/// Parses `text` as one TOML literal.
///
/// # Errors
///
/// Returns [`EditError::Literal`] for text that is not exactly one TOML
/// value, such as a bare word.
pub fn literal(text: &str) -> Result<Literal, EditError> {
    let refused = |reason: String| EditError::Literal {
        text: text.to_owned(),
        reason,
    };
    let written = text
        .trim()
        .parse::<toml_edit::Value>()
        .map_err(|error| refused(error.message().to_owned()))?;
    let value = meaning(&written).map_err(refused)?;
    Ok(Literal { written, value })
}

/// Returns the TOML literal that `text` means as the value of `key`.
///
/// Text that is a TOML literal stays as written, so `true` is a boolean for
/// a string key too. Other text, such as a plain word, becomes a quoted
/// string when the setting of `key` in `catalogue` holds a string or one of
/// a set of names. It stays as written for every other setting and for an
/// unknown key, and [`literal`] then refuses it.
#[must_use]
pub fn set_literal(catalogue: &Catalogue<'_>, key: &str, text: &str) -> String {
    let holds_string = catalogue.settings.iter().any(|setting| {
        is_key(setting.key, key)
            && matches!(
                setting.value_type,
                ValueType::Choice(_)
                    | ValueType::ProviderChoice { .. }
                    | ValueType::SchemaVersion
                    | ValueType::ProjectCode
                    | ValueType::OperatorKey
                    | ValueType::Text { .. }
                    | ValueType::BranchName
                    | ValueType::DirectoryPath
            )
    });
    if holds_string && literal(text).is_err() {
        Value::from(text).to_string()
    } else {
        text.to_owned()
    }
}

/// Returns the value a written TOML value stands for.
fn meaning(written: &toml_edit::Value) -> Result<Value, String> {
    let mut bare = written.clone();
    bare.decor_mut().clear();
    toml::from_str::<toml::Table>(&format!("v = {bare}"))
        .map_err(|error| error.message().to_owned())?
        .remove("v")
        .ok_or_else(|| "no value".to_owned())
}

/// Applies `change` to the key at `path` in the TOML document `text` and
/// returns the new document.
///
/// `path` is the key's segments, such as `["approvals", "accept"]`; the
/// key is found through standard tables, dotted keys and inline tables
/// alike, and the tables a set or an add needs are created as standard
/// tables, intermediate ones left implicit. A set keeps the decoration of
/// the value it replaces, so a trailing comment stays.
///
/// # Errors
///
/// Returns [`EditError::Parse`] when `text` is not TOML,
/// [`EditError::NotSet`] for an unset or remove of a key the file does
/// not set or for an empty `path`, and [`EditError::WrongKind`] when a
/// table on the path is a value, or an add or remove meets a key that is
/// not a list.
pub fn apply(text: &str, path: &[&str], change: &Change) -> Result<String, EditError> {
    let mut document = text
        .parse::<DocumentMut>()
        .map_err(|error| EditError::Parse {
            reason: error.message().to_owned(),
        })?;
    let dotted = path.join(".");
    let Some((leaf, tables)) = path.split_last() else {
        return Err(EditError::NotSet { key: dotted });
    };
    let creates = matches!(change, Change::Set(_) | Change::Add(_));
    let mut table: &mut dyn toml_edit::TableLike = document.as_table_mut();
    for (depth, segment) in tables.iter().enumerate() {
        if !table.contains_key(segment) {
            if !creates {
                return Err(EditError::NotSet { key: dotted });
            }
            let mut created = Table::new();
            created.set_implicit(depth + 1 < tables.len());
            table.insert(segment, Item::Table(created));
        }
        table = table
            .get_mut(segment)
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| EditError::WrongKind {
                key: path[..=depth].join("."),
                expected: "table",
            })?;
    }
    match change {
        Change::Set(literal) => {
            let mut value = literal.written.clone();
            match table.get_mut(leaf).and_then(Item::as_value_mut) {
                Some(old) => {
                    *value.decor_mut() = old.decor().clone();
                    *old = value;
                }
                None => {
                    value.decor_mut().clear();
                    table.insert(leaf, Item::Value(value));
                }
            }
        }
        Change::Unset => {
            if table.remove(leaf).is_none() {
                return Err(EditError::NotSet { key: dotted });
            }
        }
        Change::Add(literal) => {
            if !table.contains_key(leaf) {
                table.insert(leaf, Item::Value(toml_edit::Array::new().into()));
            }
            let list = list(table, leaf, &dotted)?;
            if !list
                .iter()
                .any(|item| meaning(item).ok() == Some(literal.value.clone()))
            {
                let mut item = literal.written.clone();
                item.decor_mut().clear();
                list.push_formatted(item);
                list.fmt();
            }
        }
        Change::Remove(literal) => {
            if !table.contains_key(leaf) {
                return Err(EditError::NotSet { key: dotted });
            }
            list(table, leaf, &dotted)?
                .retain(|item| meaning(item).ok() != Some(literal.value.clone()));
        }
    }
    Ok(document.to_string())
}

/// Returns the list at `leaf` of `table`.
fn list<'t>(
    table: &'t mut dyn toml_edit::TableLike,
    leaf: &str,
    key: &str,
) -> Result<&'t mut toml_edit::Array, EditError> {
    table
        .get_mut(leaf)
        .and_then(Item::as_array_mut)
        .ok_or_else(|| EditError::WrongKind {
            key: key.to_owned(),
            expected: "list",
        })
}

#[cfg(test)]
mod tests {
    use super::{Change, EditError, apply, literal, set_literal};
    use crate::catalogue::CATALOGUE;
    use crate::load::{self, LayerInputs, LayerText, LoadError};

    const FILE: &str = "\
schema_version = \"2.0\"

# Acceptance asks.
[approvals]
# Ask before every acceptance.
accept = \"ask\"   # strictest
fix_loop.max_rounds = 3
routes = { default = \"claude\" }

[network.allow]
run = [\"github.com\"]
";

    fn set(text: &str) -> Result<Change, EditError> {
        literal(text).map(Change::Set)
    }

    #[test]
    fn set_keeps_the_comment_above_and_beside_the_key() -> Result<(), EditError> {
        let edited = apply(FILE, &["approvals", "accept"], &set("\"auto_when_green\"")?)?;
        assert_eq!(
            edited,
            FILE.replace("accept = \"ask\"", "accept = \"auto_when_green\"")
        );
        Ok(())
    }

    #[test]
    fn set_reaches_dotted_keys_and_inline_tables() -> Result<(), EditError> {
        let dotted = apply(FILE, &["approvals", "fix_loop", "max_rounds"], &set("1")?)?;
        assert_eq!(dotted, FILE.replace("max_rounds = 3", "max_rounds = 1"));
        let inline = apply(
            FILE,
            &["approvals", "routes", "default"],
            &set("\"codex\"")?,
        )?;
        assert!(inline.contains("default = \"codex\""), "{inline}");
        assert_eq!(inline.lines().count(), FILE.lines().count());
        Ok(())
    }

    #[test]
    fn set_creates_missing_tables_leaving_intermediate_ones_implicit() -> Result<(), EditError> {
        let edited = apply(
            FILE,
            &["projects", "ABC", "approvals", "accept"],
            &set("\"ask\"")?,
        )?;
        assert!(edited.starts_with(FILE), "{edited}");
        assert!(
            edited.contains("[projects.ABC.approvals]\naccept = \"ask\"\n"),
            "{edited}"
        );
        assert!(!edited.contains("[projects]\n"), "{edited}");
        Ok(())
    }

    #[test]
    fn unset_removes_the_key_and_refuses_one_not_set() -> Result<(), EditError> {
        let edited = apply(FILE, &["approvals", "accept"], &Change::Unset)?;
        assert!(!edited.contains("accept ="), "{edited}");
        assert!(edited.contains("fix_loop.max_rounds = 3"), "{edited}");
        for path in [&["approvals", "accept"][..], &["hub", "max_runs"], &[]] {
            assert!(matches!(
                apply(&edited, path, &Change::Unset),
                Err(EditError::NotSet { .. })
            ));
        }
        Ok(())
    }

    #[test]
    fn add_appends_once_and_remove_takes_every_equal_item() -> Result<(), EditError> {
        let item = || literal("\"crates.io\"");
        let added = apply(FILE, &["network", "allow", "run"], &Change::Add(item()?))?;
        assert!(
            added.contains("run = [\"github.com\", \"crates.io\"]"),
            "{added}"
        );
        let again = apply(&added, &["network", "allow", "run"], &Change::Add(item()?))?;
        assert_eq!(again, added);
        let removed = apply(
            &added,
            &["network", "allow", "run"],
            &Change::Remove(literal("'crates.io'")?),
        )?;
        assert!(removed.contains("run = [\"github.com\"]"), "{removed}");
        let created = apply(FILE, &["network", "allow", "gate"], &Change::Add(item()?))?;
        assert!(created.contains("gate = [\"crates.io\"]"), "{created}");
        Ok(())
    }

    #[test]
    fn add_and_remove_refuse_a_key_that_is_not_a_list_or_not_set() -> Result<(), EditError> {
        let item = literal("\"x\"")?;
        assert!(matches!(
            apply(FILE, &["approvals", "accept"], &Change::Add(item.clone())),
            Err(EditError::WrongKind {
                expected: "list",
                ..
            })
        ));
        assert!(matches!(
            apply(
                FILE,
                &["approvals", "accept", "deeper"],
                &Change::Add(item.clone())
            ),
            Err(EditError::WrongKind {
                expected: "table",
                ..
            })
        ));
        assert!(matches!(
            apply(FILE, &["network", "allow", "gate"], &Change::Remove(item)),
            Err(EditError::NotSet { .. })
        ));
        Ok(())
    }

    #[test]
    fn literal_and_apply_refuse_text_that_is_not_toml() {
        for text in ["ask", "", "1 2", "[1,"] {
            assert!(
                matches!(literal(text), Err(EditError::Literal { .. })),
                "{text}"
            );
        }
        assert!(matches!(
            literal("1").and_then(|value| apply("[broken", &["a"], &Change::Set(value))),
            Err(EditError::Parse { .. })
        ));
    }

    /// A user file with `text` set as the value of `key`, loaded.
    fn set_in_user_file(key: &str, text: &str) -> Result<String, LoadError> {
        let invalid = |error: EditError| LoadError::Invalid {
            file: "config.toml".to_owned(),
            line: None,
            message: error.to_string(),
        };
        let path: Vec<&str> = key.split('.').collect();
        let edited = set(&set_literal(&CATALOGUE, key, text))
            .and_then(|change| apply("schema_version = \"2.0\"\n", &path, &change))
            .map_err(invalid)?;
        let user = Some(LayerText {
            file: "config.toml",
            text: &edited,
        });
        load::layers(
            &CATALOGUE,
            &LayerInputs {
                user,
                ..LayerInputs::default()
            },
        )?;
        Ok(edited)
    }

    #[test]
    fn a_plain_word_sets_a_string_or_a_name() -> Result<(), LoadError> {
        for (key, word) in [
            ("accounts.claude.auth", "subscription"),
            ("accounts.codex.auth", "api_key"),
            ("providers.claude.driver", "cli"),
            ("vcs.integration_branch", "release/next"),
            ("local.scratch_root", "~/scratch"),
            ("operator.principal", "OP-0001"),
        ] {
            let edited = set_in_user_file(key, word)?;
            assert!(edited.contains(&format!(" = \"{word}\"\n")), "{edited}");
        }
        Ok(())
    }

    #[test]
    fn a_toml_literal_keeps_its_meaning_for_every_setting() -> Result<(), LoadError> {
        for setting in CATALOGUE.settings {
            for text in ["\"cli\"", "'cli'", "3", "true", "[\"a\"]", "2026-01-01"] {
                assert_eq!(set_literal(&CATALOGUE, setting.key, text), text);
            }
        }
        assert!(set_in_user_file("providers.claude.driver", "\"cli\"")?.contains("\"cli\""));
        assert!(set_in_user_file("hub.max_runs", "6")?.contains("max_runs = 6"));
        assert!(matches!(
            set_in_user_file("vcs.integration_branch", "true"),
            Err(LoadError::Invalid { .. })
        ));
        Ok(())
    }

    #[test]
    fn a_plain_word_stays_refused_where_no_string_belongs() {
        for key in ["hub.max_runs", "rules.profiles", "routing.routes", "no.key"] {
            let text = set_literal(&CATALOGUE, key, "core");
            assert!(
                matches!(literal(&text), Err(EditError::Literal { .. })),
                "{key}"
            );
        }
    }

    #[test]
    fn a_word_outside_the_names_is_refused_with_the_names() {
        let refused = set_in_user_file("accounts.claude.auth", "plan");
        assert!(
            matches!(
                &refused,
                Err(LoadError::Invalid { message, .. })
                    if ["subscription", "api_key", "none"]
                        .iter()
                        .all(|name| message.contains(name))
            ),
            "{refused:?}"
        );
    }

    #[test]
    fn text_with_quotes_or_no_characters_becomes_one_string() {
        for text in ["", "two words", "a \"b\" \\ c", "\"open"] {
            let written = set_literal(&CATALOGUE, "project.name", text);
            let value = literal(&written).map(|literal| literal.value);
            assert_eq!(value, Ok(toml::Value::from(text)), "{written}");
        }
    }
}
