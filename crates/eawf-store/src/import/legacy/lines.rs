//! Reads 0.7.4 JSON files closed: every line or document is checked for a
//! duplicate key at any depth before it is parsed into its type, because
//! serde keeps the last value of a repeated key in a map or a raw value.

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::{self, DeserializeOwned, Deserializer, MapAccess, SeqAccess, Visitor};

use super::error::{LegacyError, RowDefect};
use crate::log::sha256_hex;

/// The rows of one source file, in file order.
#[derive(Debug, Clone, PartialEq)]
pub struct Source<T> {
    /// The file, relative to the main checkout.
    pub path: PathBuf,
    /// One row per line; their number equals the file's line count.
    pub rows: Vec<T>,
}

/// A source file whose lines are counted and never parsed, such as the Run
/// ledger, which the importer archives instead of converting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Counted {
    /// The file, relative to the main checkout.
    pub path: PathBuf,
    /// The file's line count.
    pub rows: usize,
}

/// Reads every line of `root/rel` into `T`.
///
/// `root` is the main checkout and `rel` the file relative to it, which the
/// refusal names.
///
/// # Errors
///
/// [`LegacyError::Missing`] or [`LegacyError::Io`] when the file cannot be
/// read, and [`LegacyError::Row`] for the first line that is torn, holds a
/// duplicate key or fails `T`.
pub(super) fn read_rows<T: DeserializeOwned>(
    root: &Path,
    rel: PathBuf,
) -> Result<Source<T>, LegacyError> {
    let bytes = read_bytes(root, &rel)?;
    let rows = split_lines(&rel, &bytes)?
        .into_iter()
        .enumerate()
        .map(|(index, line)| {
            parse(line).map_err(|defect| LegacyError::Row {
                file: rel.clone(),
                line: index + 1,
                defect,
            })
        })
        .collect::<Result<_, _>>()?;
    Ok(Source { path: rel, rows })
}

/// Counts the lines of `root/rel` without parsing them.
///
/// # Errors
///
/// [`LegacyError::Missing`] or [`LegacyError::Io`] when the file cannot be
/// read, and [`LegacyError::Row`] with [`RowDefect::Unterminated`] when its
/// last line has no newline.
pub(super) fn count_rows(root: &Path, rel: PathBuf) -> Result<Counted, LegacyError> {
    let bytes = read_bytes(root, &rel)?;
    let rows = split_lines(&rel, &bytes)?.len();
    Ok(Counted { path: rel, rows })
}

/// Reads the JSON document `root/rel` into `T`.
///
/// # Errors
///
/// [`LegacyError::Missing`] or [`LegacyError::Io`] when the file cannot be
/// read, and [`LegacyError::Document`] when it holds a duplicate key or
/// fails `T`.
pub(super) fn read_document<T: DeserializeOwned>(
    root: &Path,
    rel: PathBuf,
) -> Result<T, LegacyError> {
    let bytes = read_bytes(root, &rel)?;
    parse(&bytes).map_err(|defect| LegacyError::Document { file: rel, defect })
}

/// Reads the JSON document `root/rel` into `T` with the lowercase hex
/// sha256 of its bytes, which a 0.7.4 status projection is bound to.
///
/// # Errors
///
/// As [`read_document`].
pub(super) fn read_document_with_digest<T: DeserializeOwned>(
    root: &Path,
    rel: PathBuf,
) -> Result<(T, String), LegacyError> {
    let bytes = read_bytes(root, &rel)?;
    let digest = sha256_hex(&bytes);
    let document = parse(&bytes).map_err(|defect| LegacyError::Document { file: rel, defect })?;
    Ok((document, digest))
}

fn read_bytes(root: &Path, rel: &Path) -> Result<Vec<u8>, LegacyError> {
    fs::read(root.join(rel)).map_err(|error| {
        if error.kind() == ErrorKind::NotFound {
            LegacyError::Missing {
                file: rel.to_path_buf(),
            }
        } else {
            LegacyError::Io {
                path: rel.to_path_buf(),
                reason: error.to_string(),
            }
        }
    })
}

/// Splits a file into its newline-terminated lines; an empty file has none.
fn split_lines<'a>(rel: &Path, bytes: &'a [u8]) -> Result<Vec<&'a [u8]>, LegacyError> {
    match bytes.strip_suffix(b"\n") {
        Some(body) => Ok(body.split(|byte| *byte == b'\n').collect()),
        None if bytes.is_empty() => Ok(Vec::new()),
        None => Err(LegacyError::Row {
            file: rel.to_path_buf(),
            line: bytes.split(|byte| *byte == b'\n').count(),
            defect: RowDefect::Unterminated,
        }),
    }
}

fn parse<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, RowDefect> {
    let text = std::str::from_utf8(bytes).map_err(shape)?;
    if let Some(key) = serde_json::from_str::<FirstDuplicate>(text)
        .map_err(shape)?
        .0
    {
        return Err(RowDefect::DuplicateKey { key });
    }
    serde_json::from_str(text).map_err(shape)
}

fn shape(error: impl fmt::Display) -> RowDefect {
    RowDefect::Shape {
        reason: error.to_string(),
    }
}

/// The first key found twice in one object of a JSON value, searched depth
/// first; `None` when every object's keys are distinct.
struct FirstDuplicate(Option<String>);

impl<'de> Deserialize<'de> for FirstDuplicate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(DuplicateVisitor)
    }
}

struct DuplicateVisitor;

impl<'de> Visitor<'de> for DuplicateVisitor {
    type Value = FirstDuplicate;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(FirstDuplicate(None))
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(FirstDuplicate(None))
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(FirstDuplicate(None))
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(FirstDuplicate(None))
    }

    fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok(FirstDuplicate(None))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(FirstDuplicate(None))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut found = None;
        while let Some(FirstDuplicate(nested)) = seq.next_element()? {
            found = found.or(nested);
        }
        Ok(FirstDuplicate(found))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut seen = HashSet::new();
        let mut found = None;
        while let Some(key) = map.next_key::<String>()? {
            let FirstDuplicate(nested) = map.next_value()?;
            if seen.contains(&key) {
                found = found.or(Some(key));
            } else {
                found = found.or(nested);
                seen.insert(key);
            }
        }
        Ok(FirstDuplicate(found))
    }
}
