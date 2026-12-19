//! The layout-literal scan: finds Rust string literals that spell a `.ea`
//! path in the workspace crates other than this one, so every such path is
//! built here and nowhere else.
//!
//! The scan lexes just enough Rust to tell string literals from comments,
//! character literals and lifetimes; it needs no parser, so it stays on the
//! standard library like the rest of the crate.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The folder of the workspace members, as named by the root manifest's
/// `members = ["crates/*"]`.
const MEMBERS: &str = "crates";

/// Members whose sources may spell `.ea` paths: this crate, which owns
/// them, and the repository tooling crate, whose guards name the paths of
/// the previous release.
const EXEMPT: [&str; 2] = ["eawf-layout", "xtask"];

/// One string literal that spells a `.ea` path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// The file holding the literal, as reached from the scanned root.
    pub file: PathBuf,
    /// The 1-based line the literal starts on.
    pub line: usize,
    /// The literal's value, with its escapes decoded.
    pub literal: String,
}

/// A folder or file the scan could not read.
#[derive(Debug)]
pub struct ScanError {
    /// The folder or file that failed.
    pub path: PathBuf,
    /// Why it failed; [`io::ErrorKind::InvalidData`] for a file that is not
    /// UTF-8.
    pub source: io::Error,
}

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot read {}: {}", self.path.display(), self.source)
    }
}

impl std::error::Error for ScanError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Scans the workspace rooted at `root`: every `.rs` file below `src/` of
/// each member under `crates/` except `eawf-layout` and `xtask`.
///
/// Returns the findings ordered by file path, then by line. Tests, benches,
/// examples and build scripts are outside `src/` and are not scanned.
///
/// # Errors
///
/// Returns [`ScanError`] naming the first folder or file that cannot be
/// read, including a missing `crates/` folder and a source that is not
/// UTF-8.
pub fn scan(root: &Path) -> Result<Vec<Finding>, ScanError> {
    let mut findings = Vec::new();
    for member in sorted_entries(&root.join(MEMBERS))? {
        let exempt = member
            .file_name()
            .is_some_and(|name| EXEMPT.iter().any(|e| name == *e));
        let src = member.join("src");
        if !exempt && src.is_dir() {
            scan_tree(&src, &mut findings)?;
        }
    }
    Ok(findings)
}

/// Scans the one file at `path`, whatever its extension, so an uncompiled
/// fixture can be checked too.
///
/// Returns the file's findings ordered by line.
///
/// # Errors
///
/// Returns [`ScanError`] when the file cannot be read or is not UTF-8.
pub fn scan_file(path: &Path) -> Result<Vec<Finding>, ScanError> {
    let source = fs::read_to_string(path).map_err(|source| ScanError {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(scan_source(path, &source))
}

/// Scans `source`, the text of `file`, for string literals that spell a
/// `.ea` path: a value equal to `.ea` or holding `.ea/` or `.ea\`.
///
/// Line, block and doc comments are skipped; plain, raw, byte and C string
/// literals are read with their escapes decoded. `file` only labels the
/// findings.
///
/// Returns the findings ordered by line.
#[must_use]
pub fn scan_source(file: &Path, source: &str) -> Vec<Finding> {
    string_literals(source)
        .into_iter()
        .filter(|(_, value)| spells_layout_path(value))
        .map(|(line, literal)| Finding {
            file: file.to_path_buf(),
            line,
            literal,
        })
        .collect()
}

/// Maps a scan result to the exit status of the lint verb.
///
/// Returns 1 when there is any finding and 0 when there is none.
#[must_use]
pub fn exit_code(findings: &[Finding]) -> u8 {
    u8::from(!findings.is_empty())
}

/// Appends the findings of every `.rs` file below `dir`, visiting entries
/// in path order.
fn scan_tree(dir: &Path, findings: &mut Vec<Finding>) -> Result<(), ScanError> {
    for path in sorted_entries(dir)? {
        if path.is_dir() {
            scan_tree(&path, findings)?;
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            findings.extend(scan_file(&path)?);
        }
    }
    Ok(())
}

/// The entries of `dir`, sorted so the findings come out in a stable order.
fn sorted_entries(dir: &Path) -> Result<Vec<PathBuf>, ScanError> {
    let error = |source| ScanError {
        path: dir.to_path_buf(),
        source,
    };
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir).map_err(error)? {
        paths.push(entry.map_err(error)?.path());
    }
    paths.sort();
    Ok(paths)
}

fn spells_layout_path(value: &str) -> bool {
    value == ".ea" || value.contains(".ea/") || value.contains(".ea\\")
}

/// Every string literal of `source`, as the line it starts on and its
/// decoded value.
fn string_literals(source: &str) -> Vec<(usize, String)> {
    let mut lexer = Lexer {
        chars: source.chars().collect(),
        at: 0,
        line: 1,
    };
    let mut literals = Vec::new();
    while let Some(c) = lexer.peek(0) {
        match c {
            '/' if lexer.peek(1) == Some('/') => lexer.line_comment(),
            '/' if lexer.peek(1) == Some('*') => lexer.block_comment(),
            '"' => {
                let line = lexer.line;
                lexer.bump();
                literals.push((line, lexer.quoted()));
            }
            '\'' => lexer.char_or_lifetime(),
            c if c.is_alphabetic() || c == '_' => literals.extend(lexer.word()),
            c if c.is_ascii_digit() => lexer.number(),
            _ => lexer.bump(),
        }
    }
    literals
}

/// A cursor over the characters of one source text that counts lines.
struct Lexer {
    chars: Vec<char>,
    at: usize,
    line: usize,
}

impl Lexer {
    /// The character `ahead` places past the cursor, if any.
    fn peek(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.at + ahead).copied()
    }

    /// Moves past one character and returns it.
    fn advance(&mut self) -> Option<char> {
        let c = self.peek(0)?;
        self.at += 1;
        if c == '\n' {
            self.line += 1;
        }
        Some(c)
    }

    fn bump(&mut self) {
        let _ = self.advance();
    }

    /// Skips `//`, `///` and `//!` comments up to the end of the line.
    fn line_comment(&mut self) {
        while let Some(c) = self.advance() {
            if c == '\n' {
                break;
            }
        }
    }

    /// Skips a `/* */` or `/** */` comment; Rust block comments nest.
    fn block_comment(&mut self) {
        self.bump();
        self.bump();
        let mut depth = 1_usize;
        while depth > 0 {
            match (self.peek(0), self.peek(1)) {
                (None, _) => break,
                (Some('/'), Some('*')) => {
                    self.bump();
                    self.bump();
                    depth += 1;
                }
                (Some('*'), Some('/')) => {
                    self.bump();
                    self.bump();
                    depth -= 1;
                }
                _ => self.bump(),
            }
        }
    }

    /// Skips a character literal such as `'"'` or `'\''`, or the quote of a
    /// lifetime or label such as `'a`, without opening a string.
    fn char_or_lifetime(&mut self) {
        if self.peek(1) == Some('\\') {
            self.bump();
            self.bump();
            self.bump();
            while let Some(c) = self.advance() {
                if c == '\'' {
                    break;
                }
            }
        } else if self.peek(2) == Some('\'') {
            self.bump();
            self.bump();
            self.bump();
        } else {
            self.bump();
        }
    }

    /// Skips a number with its suffix, so a suffix letter is not read as a
    /// string prefix.
    fn number(&mut self) {
        while self
            .peek(0)
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
        {
            self.bump();
        }
    }

    /// Reads an identifier or keyword; when it is a string prefix (`b`, `c`,
    /// `r`, `br`, `cr`) directly followed by its literal, reads that literal
    /// too and returns it with its starting line.
    fn word(&mut self) -> Option<(usize, String)> {
        let line = self.line;
        let mut word = String::new();
        while let Some(c) = self.peek(0).filter(|c| c.is_alphanumeric() || *c == '_') {
            word.push(c);
            self.bump();
        }
        match (word.as_str(), self.peek(0)?) {
            ("r" | "br" | "cr", '"' | '#') => {
                let hashes = (0..).take_while(|&i| self.peek(i) == Some('#')).count();
                if self.peek(hashes) != Some('"') {
                    // A raw identifier such as `r#type`.
                    return None;
                }
                for _ in 0..=hashes {
                    self.bump();
                }
                Some((line, self.raw(hashes)))
            }
            ("b" | "c", '"') => {
                self.bump();
                Some((line, self.quoted()))
            }
            ("b", '\'') => {
                self.char_or_lifetime();
                None
            }
            _ => None,
        }
    }

    /// Reads the rest of a string with escapes, after its opening quote.
    fn quoted(&mut self) -> String {
        let mut value = String::new();
        while let Some(c) = self.advance() {
            match c {
                '"' => break,
                '\\' => self.escape(&mut value),
                c => value.push(c),
            }
        }
        value
    }

    /// Decodes one escape after its backslash into `value`.
    fn escape(&mut self, value: &mut String) {
        let Some(c) = self.advance() else { return };
        let decoded = match c {
            'n' => Some('\n'),
            'r' => Some('\r'),
            't' => Some('\t'),
            '0' => Some('\0'),
            '\\' | '\'' | '"' => Some(c),
            'x' => {
                let digits: String = [self.advance(), self.advance()]
                    .into_iter()
                    .flatten()
                    .collect();
                u8::from_str_radix(&digits, 16).ok().map(char::from)
            }
            'u' => {
                let mut digits = String::new();
                while let Some(d) = self.advance() {
                    match d {
                        '{' => {}
                        '}' => break,
                        d => digits.push(d),
                    }
                }
                u32::from_str_radix(&digits.replace('_', ""), 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            '\n' | '\r' => {
                // A line continuation drops the line break and the
                // indentation after it.
                while self.peek(0).is_some_and(char::is_whitespace) {
                    self.bump();
                }
                None
            }
            c => {
                value.push('\\');
                Some(c)
            }
        };
        value.extend(decoded);
    }

    /// Reads the rest of a raw string after its opening quote; it ends at a
    /// quote followed by `hashes` hash signs.
    fn raw(&mut self, hashes: usize) -> String {
        let mut value = String::new();
        while let Some(c) = self.advance() {
            if c == '"' && (0..hashes).all(|i| self.peek(i) == Some('#')) {
                for _ in 0..hashes {
                    self.bump();
                }
                break;
            }
            value.push(c);
        }
        value
    }
}
