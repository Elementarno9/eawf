//! Typed entity keys: one validated newtype per key form, so a key that
//! does not match its grammar never enters a record. The digit width is
//! part of each grammar: `RUN-0001` is not a Run key, and no number has
//! two spellings. Every key serialises as its plain string.

use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The kind of key a [`KeyError`] refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyKind {
    /// `MLS-<NNNN>`.
    Milestone,
    /// `BAT-<NNNN>`.
    Batch,
    /// `<PROJECT>-<NNNN>`.
    Task,
    /// `PRV-<NNNN>`.
    PlanRevision,
    /// `D<N>`.
    Decision,
    /// `TRK-<NAME>`.
    Track,
    /// `c<N>`, local to its Task.
    Criterion,
    /// `ACT-<NNNN>`.
    Question,
    /// `QSET-<NNNN>`.
    QuestionSet,
    /// `OP-<NNNN>`.
    Operator,
    /// `RUN-` plus 8 digits.
    Run,
    /// `JOB-<NNNN>`.
    Job,
    /// `R<round>-<NN>`.
    Finding,
    /// `sha256:` plus 64 lowercase hex.
    Digest,
    /// One capital, then 1 to 15 capitals, digits, `_` or `-`.
    ProjectCode,
    /// Dotted lowercase configuration leaf, such as `approvals.accept`.
    SettingLeaf,
}

impl KeyKind {
    /// Returns the name a refusal shows for this kind.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Milestone => "Milestone",
            Self::Batch => "Batch",
            Self::Task => "Task",
            Self::PlanRevision => "PlanRevision",
            Self::Decision => "Decision",
            Self::Track => "Track",
            Self::Criterion => "Criterion",
            Self::Question => "question",
            Self::QuestionSet => "question set",
            Self::Operator => "operator principal",
            Self::Run => "Run",
            Self::Job => "skill job",
            Self::Finding => "Finding",
            Self::Digest => "digest",
            Self::ProjectCode => "project code",
            Self::SettingLeaf => "setting leaf",
        }
    }

    /// Returns the grammar a refusal shows as the expected form.
    #[must_use]
    pub const fn grammar(self) -> &'static str {
        match self {
            Self::Milestone => "MLS-<NNNN>",
            Self::Batch => "BAT-<NNNN>",
            Self::Task => "<PROJECT>-<NNNN>",
            Self::PlanRevision => "PRV-<NNNN>",
            Self::Decision => "D<N>",
            Self::Track => "TRK-<NAME>, NAME 2 to 32 capitals, digits or hyphens",
            Self::Criterion => "c<N>",
            Self::Question => "ACT-<NNNN>",
            Self::QuestionSet => "QSET-<NNNN>",
            Self::Operator => "OP-<NNNN>",
            Self::Run => "RUN- plus 8 digits",
            Self::Job => "JOB-<NNNN>",
            Self::Finding => "R<round>-<NN>",
            Self::Digest => "sha256: plus 64 lowercase hex",
            Self::ProjectCode => "one capital, then 1 to 15 capitals, digits, _ or -",
            Self::SettingLeaf => {
                "dot-separated segments of a lowercase letter, then lowercase letters, digits or _"
            }
        }
    }
}

impl fmt::Display for KeyKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A string that does not match the grammar of the key kind it was parsed
/// as.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{value:?} is not a {kind} key: expected {}", kind.grammar())]
pub struct KeyError {
    /// The kind the string was parsed as.
    pub kind: KeyKind,
    /// The refused string.
    pub value: String,
}

/// Declares one key newtype over `String`, accepted only when `$valid`
/// holds, so every key type parses, prints and serialises the same way.
macro_rules! key_type {
    ($(#[$doc:meta])* $name:ident, $kind:expr, $valid:expr) => {
        $(#[$doc])*
        #[derive(
            Debug,
            Clone,
            PartialEq,
            Eq,
            PartialOrd,
            Ord,
            Hash,
            Serialize,
            Deserialize,
            JsonSchema,
        )]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            /// Returns the key as written.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = KeyError;

            /// Accepts `value` when it matches the grammar of this key.
            ///
            /// # Errors
            ///
            /// Returns a [`KeyError`] naming this key kind otherwise.
            fn try_from(value: String) -> Result<Self, Self::Error> {
                let valid: fn(&str) -> bool = $valid;
                if valid(&value) {
                    Ok(Self(value))
                } else {
                    Err(KeyError { kind: $kind, value })
                }
            }
        }

        impl FromStr for $name {
            type Err = KeyError;

            /// Parses `value` as this key.
            ///
            /// # Errors
            ///
            /// Returns a [`KeyError`] naming this key kind when `value`
            /// does not match its grammar.
            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::try_from(value.to_owned())
            }
        }

        impl From<$name> for String {
            fn from(key: $name) -> Self {
                key.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

key_type!(
    /// A Milestone key, `MLS-<NNNN>`.
    MilestoneKey,
    KeyKind::Milestone,
    |s| fixed_width(s, "MLS-", 4)
);
key_type!(
    /// A Batch key, `BAT-<NNNN>`.
    BatchKey,
    KeyKind::Batch,
    |s| fixed_width(s, "BAT-", 4)
);
key_type!(
    /// A Task key, `<PROJECT>-<NNNN>`, prefixed by its project's code.
    TaskKey,
    KeyKind::Task,
    |s| s
        .rsplit_once('-')
        .is_some_and(|(code, number)| is_project_code(code) && is_digits(number, 4))
);
key_type!(
    /// A PlanRevision key, `PRV-<NNNN>`.
    PlanRevisionKey,
    KeyKind::PlanRevision,
    |s| fixed_width(s, "PRV-", 4)
);
key_type!(
    /// A Decision key, `D<N>`.
    DecisionKey,
    KeyKind::Decision,
    |s| s.strip_prefix('D').is_some_and(is_ordinal)
);
key_type!(
    /// A Track key, `TRK-<NAME>`, chosen by the operator.
    TrackKey,
    KeyKind::Track,
    |s| s.strip_prefix("TRK-").is_some_and(is_track_name)
);
key_type!(
    /// A Criterion id, `c<N>`, unique only inside its Task.
    CriterionKey,
    KeyKind::Criterion,
    |s| s.strip_prefix('c').is_some_and(is_ordinal)
);
key_type!(
    /// A question key, `ACT-<NNNN>`.
    QuestionKey,
    KeyKind::Question,
    |s| fixed_width(s, "ACT-", 4)
);
key_type!(
    /// A question set key, `QSET-<NNNN>`.
    QuestionSetKey,
    KeyKind::QuestionSet,
    |s| fixed_width(s, "QSET-", 4)
);
key_type!(
    /// An operator principal, `OP-<NNNN>`, minted once per machine and
    /// instance.
    OperatorKey,
    KeyKind::Operator,
    |s| fixed_width(s, "OP-", 4)
);
key_type!(
    /// A Run key, `RUN-` plus 8 digits.
    RunKey,
    KeyKind::Run,
    |s| fixed_width(s, "RUN-", 8)
);
key_type!(
    /// A skill job key, `JOB-<NNNN>`.
    JobKey,
    KeyKind::Job,
    |s| fixed_width(s, "JOB-", 4)
);
key_type!(
    /// A review Finding id, `R<round>-<NN>`.
    FindingKey,
    KeyKind::Finding,
    |s| s
        .strip_prefix('R')
        .and_then(|rest| rest.split_once('-'))
        .is_some_and(|(round, number)| is_ordinal(round) && is_digits(number, 2))
);
key_type!(
    /// A digest, `sha256:` plus 64 lowercase hex.
    Digest,
    KeyKind::Digest,
    |s| s.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
);
key_type!(
    /// A project code: one capital, then 1 to 15 capitals, digits, `_` or
    /// `-`. It names a repository and fills the container slots of a URN.
    ProjectCode,
    KeyKind::ProjectCode,
    is_project_code
);
key_type!(
    /// A configuration leaf, such as `accounts.claude.auth`.
    SettingLeaf,
    KeyKind::SettingLeaf,
    |s| s.split('.').all(is_leaf_segment)
);

impl TaskKey {
    /// Returns the code of the project the Task belongs to, the part
    /// before the last hyphen.
    #[must_use]
    pub fn project(&self) -> &str {
        // The grammar ends in an ASCII `-NNNN`: five bytes.
        &self.0[..self.0.len() - 5]
    }
}

fn is_digits(s: &str, width: usize) -> bool {
    s.len() == width && s.bytes().all(|b| b.is_ascii_digit())
}

fn fixed_width(s: &str, prefix: &str, width: usize) -> bool {
    s.strip_prefix(prefix)
        .is_some_and(|number| is_digits(number, width))
}

/// A positive number without leading zeros, so each number has one
/// spelling.
fn is_ordinal(s: &str) -> bool {
    !s.starts_with('0') && !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_project_code(s: &str) -> bool {
    let mut bytes = s.bytes();
    (2..=16).contains(&s.len())
        && bytes.next().is_some_and(|b| b.is_ascii_uppercase())
        && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn is_track_name(s: &str) -> bool {
    let mut bytes = s.bytes();
    (2..=32).contains(&s.len())
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
}

fn is_leaf_segment(s: &str) -> bool {
    let mut bytes = s.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}
