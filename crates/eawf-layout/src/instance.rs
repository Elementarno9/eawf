//! The instance name every per-user root carries.

use std::fmt;

/// The longest instance name, in characters.
const MAX_LEN: usize = 16;

/// The name of one eawf instance, such as `default` for the released build
/// or `dev` for a development build.
///
/// The name lands in folder names on every system and in a Windows pipe
/// name, so it is held to lowercase ASCII letters, digits and hyphens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instance(String);

impl Instance {
    /// Parses an instance name matching `[a-z][a-z0-9-]{0,15}`.
    ///
    /// `name` is the name as the operator or the environment gave it; it is
    /// never trimmed or case-folded.
    ///
    /// # Errors
    ///
    /// Returns [`InstanceError::Empty`] for an empty name,
    /// [`InstanceError::BadStart`] when the first character is not a
    /// lowercase ASCII letter, [`InstanceError::BadChar`] for a later
    /// character outside `a-z`, `0-9` and `-`, and
    /// [`InstanceError::TooLong`] for more than 16 characters.
    pub fn parse(name: &str) -> Result<Self, InstanceError> {
        let mut chars = name.chars();
        let first = chars.next().ok_or(InstanceError::Empty)?;
        if !first.is_ascii_lowercase() {
            return Err(InstanceError::BadStart { found: first });
        }
        for (index, found) in chars.enumerate() {
            if !(found.is_ascii_lowercase() || found.is_ascii_digit() || found == '-') {
                return Err(InstanceError::BadChar {
                    found,
                    index: index + 1,
                });
            }
        }
        // Every character is ASCII by now, so the byte length is the
        // character count.
        if name.len() > MAX_LEN {
            return Err(InstanceError::TooLong { len: name.len() });
        }
        Ok(Self(name.to_owned()))
    }

    /// Returns the name as parsed.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Why a string is not an instance name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstanceError {
    /// The name is empty.
    Empty,
    /// The first character is not a lowercase ASCII letter.
    BadStart {
        /// The first character.
        found: char,
    },
    /// A character after the first is not a lowercase ASCII letter, an
    /// ASCII digit or a hyphen.
    BadChar {
        /// The first offending character.
        found: char,
        /// Its 0-based character position.
        index: usize,
    },
    /// The name has more than 16 characters.
    TooLong {
        /// The name's length in characters.
        len: usize,
    },
}

impl fmt::Display for InstanceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("instance name is empty"),
            Self::BadStart { found } => {
                write!(f, "instance name starts with {found:?}, not a letter a-z")
            }
            Self::BadChar { found, index } => write!(
                f,
                "instance name holds {found:?} at position {index}; only a-z, 0-9 and - are allowed"
            ),
            Self::TooLong { len } => {
                write!(
                    f,
                    "instance name has {len} characters; at most {MAX_LEN} are allowed"
                )
            }
        }
    }
}

impl std::error::Error for InstanceError {}
