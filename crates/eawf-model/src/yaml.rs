//! The loader of `rules.yaml`: YAML 1.2 with the core schema, read into a
//! closed serde type, with anchors, aliases, merge keys and tags refused.

use std::fmt;

use serde::de::DeserializeOwned;
use serde_saphyr::granit_parser::{self, ScalarStyle, Scanner, StrInput, TokenType};

use crate::error::ErrorCode;

/// A YAML feature the rules subset refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusedFeature {
    /// An anchor such as `&base`.
    Anchor,
    /// An alias such as `*base`.
    Alias,
    /// A merge key `<<`.
    MergeKey,
    /// A tag such as `!custom` or `!!str`.
    Tag,
}

impl fmt::Display for RefusedFeature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Anchor => "anchor",
            Self::Alias => "alias",
            Self::MergeKey => "merge key",
            Self::Tag => "tag",
        })
    }
}

/// Why a YAML text did not load.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum YamlError {
    /// The text uses a feature outside the rules subset.
    #[error("rules_yaml_feature_refused: {file}:{line} uses a YAML {feature}")]
    FeatureRefused {
        /// The file label the caller passed.
        file: String,
        /// The 1-based line of the feature.
        line: usize,
        /// The refused feature.
        feature: RefusedFeature,
    },
    /// The text is not YAML, or does not fit the closed type: a bool
    /// outside `true` and `false`, an unknown or missing field, a wrong
    /// value type.
    #[error("schema_validation_failed: {file}{} {message}", line.map_or_else(String::new, |line| format!(":{line}")))]
    Invalid {
        /// The file label the caller passed.
        file: String,
        /// The 1-based line of the fault, when the parser knows it.
        line: Option<usize>,
        /// The parser's description of the fault, naming the field.
        message: String,
    },
}

impl YamlError {
    /// Returns the refusal code the error carries.
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::FeatureRefused { .. } => ErrorCode::RulesYamlFeatureRefused,
            Self::Invalid { .. } => ErrorCode::SchemaValidationFailed,
        }
    }
}

/// Reads one YAML document into the closed type `T`.
///
/// `file_label` names the text in every error, such as `rules.yaml` or a
/// repository-relative path.
///
/// # Errors
///
/// Returns [`YamlError::FeatureRefused`] at the first anchor, alias, merge
/// key or tag, and [`YamlError::Invalid`] when the text is not YAML or does
/// not deserialize into `T`; only `true` and `false` (in any of the core
/// schema's three cases) read as booleans.
pub fn from_str<T: DeserializeOwned>(file_label: &str, text: &str) -> Result<T, YamlError> {
    refuse_features(file_label, text)?;
    let mut options = serde_saphyr::Options::default();
    options.strict_booleans = true;
    // The scan above already refused every plain `<<` key; a quoted one is
    // an ordinary key, as in YAML 1.2.
    options.merge_keys = serde_saphyr::MergeKeyPolicy::AsOrdinary;
    serde_saphyr::from_str_with_options(text, options).map_err(|error| {
        let error = error.without_snippet();
        YamlError::Invalid {
            file: file_label.to_owned(),
            line: error
                .location()
                .and_then(|location| usize::try_from(location.line()).ok()),
            message: error.to_string(),
        }
    })
}

/// Reads the token stream and refuses the first anchor, alias, merge key
/// or tag. serde-saphyr has no switch that refuses anchors or every tag,
/// and parser events carry the line of a node rather than of the tag or
/// anchor written before it, so the tokens are read before deserializing.
fn refuse_features(file_label: &str, text: &str) -> Result<(), YamlError> {
    let mut scanner_options = granit_parser::Options::default();
    scanner_options.emit_comments = false;
    let scanner = Scanner::with_options(StrInput::new(text), scanner_options);
    // A merge key is a plain `<<` right after the token that opens a key.
    let mut after_key = false;
    for token in scanner {
        let token = token.map_err(|error| YamlError::Invalid {
            file: file_label.to_owned(),
            line: Some(error.marker().line()),
            message: error.info(),
        })?;
        let (span, token_type) = token.into_parts();
        let feature = match &token_type {
            TokenType::Anchor(_) => Some(RefusedFeature::Anchor),
            TokenType::Alias(_) => Some(RefusedFeature::Alias),
            TokenType::Tag(..) => Some(RefusedFeature::Tag),
            TokenType::Scalar(ScalarStyle::Plain, value) if after_key && value == "<<" => {
                Some(RefusedFeature::MergeKey)
            }
            TokenType::StreamStart
            | TokenType::StreamEnd
            | TokenType::VersionDirective(..)
            | TokenType::TagDirective(..)
            | TokenType::DocumentStart
            | TokenType::DocumentEnd
            | TokenType::BlockSequenceStart
            | TokenType::BlockMappingStart
            | TokenType::BlockEnd
            | TokenType::FlowSequenceStart
            | TokenType::FlowSequenceEnd
            | TokenType::FlowMappingStart
            | TokenType::FlowMappingEnd
            | TokenType::BlockEntry
            | TokenType::FlowEntry
            | TokenType::Key
            | TokenType::Value
            | TokenType::Scalar(..)
            | TokenType::Comment(_)
            | TokenType::ReservedDirective(..)
            | _ => None,
        };
        if let Some(feature) = feature {
            return Err(YamlError::FeatureRefused {
                file: file_label.to_owned(),
                line: span.start.line(),
                feature,
            });
        }
        after_key = matches!(token_type, TokenType::Key);
    }
    Ok(())
}
