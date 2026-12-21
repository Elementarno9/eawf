//! The guard: typed denies of the data-loss patterns in a managed
//! repository. Each refusal names its `guard.<pattern>` row of the jail's
//! closed tier 1 rule table, a reason and a remedy.
//!
//! The judge reads the tool call, the session's folders and a few small
//! files (`.git` markers, `HEAD`, the repository settings), so it needs
//! neither the hub nor a git process. A shell line is lexed here, quotes,
//! escapes, operators, redirections, heredoc bodies and command
//! substitutions included, far enough to find each simple command's
//! program and the files it writes or removes. A line that ends inside a
//! quote or a substitution, or nests too deep, cannot be judged and is
//! denied.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};

use eawf_layout::{Repo, UserRoots};
use serde_json::{Value, json};

use crate::catalogue::{self, Message};
use crate::health::Health;
use crate::payload::Payload;

/// The tier every guard rule decides in: a deterministic deny.
const TIER: u8 = 1;

/// The user configuration file's name in the configuration folder.
const USER_FILE: &str = "config.toml";

/// The variable Claude Code sets to the folder a session started in.
const PROJECT_DIR_VAR: &str = "CLAUDE_PROJECT_DIR";

/// The integration branch of a repository whose settings name none.
const DEFAULT_INTEGRATION_BRANCH: &str = "main";

/// The deepest nesting of `sh -c`, `eval` and substitutions judged; a
/// line nested deeper cannot be judged and is denied.
const DEPTH_MAX: usize = 8;

/// A guard pattern: one `guard.<pattern>` row of the rule table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pattern {
    /// A write to the hub's state, or a removal of it.
    CanonicalStoreEdit,
    /// A worktree eawf did not create.
    OutOfRootWorktree,
    /// A managed worktree removed, moved or reset from outside eawf.
    ForeignWorktreeMutation,
    /// A commit or push from a folder outside the session's work tree.
    DriftedCommit,
    /// A commit, merge or push that skips the git hooks.
    HookBypass,
    /// A force push, a remote delete, or a push of a protected branch.
    ProtectedPush,
    /// A write to the user configuration file or the hub home.
    EawfConfigEdit,
    /// A shell line the guard cannot judge, as it nests too deep.
    Unjudged,
}

impl Pattern {
    /// Returns the rule id of the pattern's table row.
    #[must_use]
    pub const fn rule_id(self) -> &'static str {
        match self {
            Self::CanonicalStoreEdit => "guard.canonical_store_edit",
            Self::OutOfRootWorktree => "guard.out_of_root_worktree",
            Self::ForeignWorktreeMutation => "guard.foreign_worktree_mutation",
            Self::DriftedCommit => "guard.drifted_commit",
            Self::HookBypass => "guard.hook_bypass",
            Self::ProtectedPush => "guard.protected_push",
            Self::EawfConfigEdit => "guard.eawf_config_edit",
            Self::Unjudged => "guard.unjudged",
        }
    }
}

/// The remedy of every `canonical_store_edit` refusal.
const STORE_REMEDY: &str = "change project state through the eawf verbs, which go through the hub";

/// The remedy of a raw `git worktree add`.
const WORKTREE_CREATE_REMEDY: &str = "use `eawf worktree create <TASK>`";

/// The remedy of a removal or move of a managed worktree.
const WORKTREE_REMOVE_REMEDY: &str = "eawf removes a landed, clean worktree itself; list candidates with `eawf worktree gc --dry-run`";

/// The remedy of every `protected_push` refusal.
const PUSH_REMEDY: &str =
    "only the hub pushes the integration and stable branches, as the effect of a sealed answer";

/// Why one tool call is refused: the typed refusal of the rule table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// The pattern the call matches.
    pub pattern: Pattern,
    /// One sentence naming what the call would do.
    pub reason: String,
    /// One sentence naming what to do instead.
    pub remedy: &'static str,
}

impl Refusal {
    fn new(pattern: Pattern, reason: impl Into<String>, remedy: &'static str) -> Self {
        Self {
            pattern,
            reason: reason.into(),
            remedy,
        }
    }

    fn store(action: &str) -> Self {
        Self::new(
            Pattern::CanonicalStoreEdit,
            format!("{action} a canonical state or store file is refused"),
            STORE_REMEDY,
        )
    }

    fn config() -> Self {
        Self::new(
            Pattern::EawfConfigEdit,
            "a write to the eawf user configuration file or the hub home is refused",
            "change settings through the eawf settings skill",
        )
    }

    fn worktree_removal(action: &str) -> Self {
        Self::new(
            Pattern::ForeignWorktreeMutation,
            format!("{action} a managed worktree outside eawf is refused"),
            WORKTREE_REMOVE_REMEDY,
        )
    }

    /// Returns the refusal as its typed object
    /// `{denied, rule_id, tier, reason, remedy}`.
    #[must_use]
    pub fn to_value(&self) -> Value {
        json!({
            "denied": true,
            "rule_id": self.pattern.rule_id(),
            "tier": TIER,
            "reason": self.reason,
            "remedy": self.remedy,
        })
    }
}

/// Judges one PreToolUse call of a managed repository. On a refusal it
/// writes the host's deny and keeps the refusal in a `denial_unrecorded`
/// health row, as no hub records denials yet.
pub fn check(repo: &Repo, roots: &UserRoots, health: &Health<'_>, payload: &Payload) {
    let Some(tool) = payload.tool_name.as_deref() else {
        return;
    };
    let scope = Scope::of_session(repo, roots, payload.cwd.as_deref());
    if let Some(refusal) = judge(tool, &payload.tool_input, &scope) {
        catalogue::emit_deny(&Message::GuardDenied {
            rule_id: refusal.pattern.rule_id(),
            reason: &refusal.reason,
            remedy: refusal.remedy,
        });
        health.record_denial(refusal.to_value());
    }
}

/// What a judgement needs besides the call: where the session stands and
/// what the guard protects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    /// The session's current folder, through its symlinks.
    pub cwd: PathBuf,
    /// The folder the session started in; a drifted commit leaves its work
    /// tree.
    pub anchor: PathBuf,
    /// The main checkout of the managed repository.
    pub main_root: PathBuf,
    /// The user's home folder, for `~`.
    pub home: Option<PathBuf>,
    /// The user configuration file.
    pub user_file: PathBuf,
    /// The hub home.
    pub hub_home: PathBuf,
    /// The integration branch and the release branch when set.
    pub branches: Vec<String>,
}

impl Scope {
    /// Returns the scope of a session in `repo` whose payload names
    /// `cwd`: the process folder when `cwd` is absent or no folder, the
    /// host's project folder as the anchor when it names one, else the
    /// current folder.
    fn of_session(repo: &Repo, roots: &UserRoots, cwd: Option<&Path>) -> Self {
        let process_dir = std::env::current_dir().unwrap_or_default();
        let cwd = cwd
            .map(|cwd| process_dir.join(cwd))
            .filter(|cwd| cwd.is_dir())
            .unwrap_or(process_dir);
        let cwd = real(&cwd);
        let anchor = std::env::var_os(PROJECT_DIR_VAR)
            .map(PathBuf::from)
            .filter(|dir| dir.is_dir())
            .map_or_else(|| cwd.clone(), |dir| real(&dir));
        Self {
            cwd,
            anchor,
            main_root: real(&repo.main_root),
            home: std::env::home_dir(),
            user_file: roots.config.join(USER_FILE),
            hub_home: roots.hub_home.clone(),
            branches: protected_branches(repo),
        }
    }

    /// The folders of the hub's state under the main checkout.
    fn store_roots(&self) -> [PathBuf; 2] {
        [Repo::SEAL_DIR_REL, Repo::RUNTIME_DIR_REL].map(|rel| self.main_root.join(rel_path(rel)))
    }

    /// The folder of the managed worktrees.
    fn worktrees_root(&self) -> PathBuf {
        self.main_root.join(rel_path(Repo::WORKTREES_DIR_REL))
    }
}

/// `path` through its symlinks, or as given when it cannot be resolved.
fn real(path: &Path) -> PathBuf {
    fs::canonicalize(path).map_or_else(|_| path.to_path_buf(), Repo::without_verbatim_prefix)
}

/// A repository-relative layout path as a relative [`PathBuf`].
fn rel_path(rel: &str) -> PathBuf {
    rel.split('/').filter(|part| !part.is_empty()).collect()
}

/// Returns the refusal one host tool call earns, or `None` when it may
/// run. A call whose input lacks the field the guard reads is not judged.
#[must_use]
pub fn judge(tool: &str, input: &Value, scope: &Scope) -> Option<Refusal> {
    match tool {
        "EnterWorktree" => Some(Refusal::new(
            Pattern::OutOfRootWorktree,
            "host-native worktrees are refused",
            "create one with `eawf worktree create <TASK>` (or `--scratch`) and work in its path",
        )),
        "Agent" | "Task" => (input.get("isolation").and_then(Value::as_str) == Some("worktree"))
            .then(|| {
                Refusal::new(
                    Pattern::OutOfRootWorktree,
                    "worktree isolation creates a worktree eawf does not own",
                    "create it with `eawf worktree create <TASK>` and give the subagent its \
                     absolute path, without isolation",
                )
            }),
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => {
            let key = if tool == "NotebookEdit" {
                "notebook_path"
            } else {
                "file_path"
            };
            let raw = input.get(key).and_then(Value::as_str)?;
            write_refusal(&resolve(&scope.cwd, raw), &format!("a {tool} of"), scope)
        }
        "apply_patch" => judge_patch(input, scope),
        "Bash" | "shell" | "exec_command" | "local_shell" => judge_shell(input, scope),
        _ => None,
    }
}

// ------------------------------------------------------------- paths

/// Resolves `raw` against `base` as a shell would, without the disk: `.`
/// and `..` are folded lexically. On Windows a POSIX shell's drive
/// spelling (`/c/x`, `/cygdrive/c/x` and the WSL `mnt` form) names that
/// drive, as the host's Bash tool there is Git Bash.
fn resolve(base: &Path, raw: &str) -> PathBuf {
    let mapped = if cfg!(windows) {
        posix_drive(raw)
    } else {
        None
    };
    let path = PathBuf::from(mapped.as_deref().unwrap_or(raw));
    let joined = if path.is_absolute() {
        path
    } else {
        base.join(path)
    };
    let mut folded = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                folded.pop();
            }
            Component::Normal(_) | Component::RootDir | Component::Prefix(_) => {
                folded.push(component);
            }
        }
    }
    folded
}

/// `X:/rest` for a POSIX shell's spelling of drive `X`, or `None`.
fn posix_drive(raw: &str) -> Option<String> {
    let rest = raw.strip_prefix('/')?;
    let rest = rest
        .strip_prefix("cygdrive/")
        .or_else(|| rest.strip_prefix("mnt/"))
        .unwrap_or(rest);
    let mut chars = rest.chars();
    let letter = chars.next().filter(char::is_ascii_alphabetic)?;
    let tail = chars.as_str();
    (tail.is_empty() || tail.starts_with('/')).then(|| {
        format!(
            "{}:/{}",
            letter.to_ascii_uppercase(),
            tail.trim_start_matches('/')
        )
    })
}

/// The fixed folder a glob expands under: `path` cut before its first
/// component holding `*`, `?` or `[`.
fn glob_base(path: &Path) -> PathBuf {
    path.components()
        .take_while(|part| !part.as_os_str().to_string_lossy().contains(['*', '?', '[']))
        .collect()
}

/// The components of `path` after its last `.ea` component, or `None`
/// when it has none.
fn after_ea(path: &Path) -> Option<Vec<&OsStr>> {
    let ea = rel_path(Repo::EA_DIR_REL);
    let parts: Vec<&OsStr> = path.iter().collect();
    let last = parts.iter().rposition(|part| Path::new(part) == ea)?;
    Some(parts[last + 1..].to_vec())
}

/// The tails, below `.ea`, of the folders that hold the hub's state.
fn store_tails() -> [Vec<&'static str>; 2] {
    [Repo::SEAL_DIR_REL, Repo::RUNTIME_DIR_REL].map(|rel| {
        rel.split('/')
            .filter(|part| !part.is_empty())
            .skip(1)
            .collect()
    })
}

/// Whether `rest` and `tail` agree on every component both have.
fn agree(rest: &[&OsStr], tail: &[&str]) -> bool {
    rest.iter().zip(tail).all(|(part, name)| **part == **name)
}

/// Whether `path` lies in a state folder of any repository's `.ea`.
fn in_store(path: &Path) -> bool {
    after_ea(path).is_some_and(|rest| {
        store_tails()
            .iter()
            .any(|tail| rest.len() >= tail.len() && agree(&rest, tail))
    })
}

/// Whether removing `path` takes state with it: it lies in a state
/// folder, is an `.ea` folder or a folder above a state folder in one, or
/// holds the managed repository's state folders.
fn holds_store(path: &Path, scope: &Scope) -> bool {
    let above_tail = after_ea(path).is_some_and(|rest| {
        store_tails()
            .iter()
            .any(|tail| rest.len() < tail.len() && agree(&rest, tail))
    });
    above_tail
        || in_store(path)
        || scope
            .store_roots()
            .iter()
            .any(|root| root.starts_with(path))
}

/// Whether a write to `path` changes the user file or the hub home.
fn is_config(path: &Path, scope: &Scope) -> bool {
    path == scope.user_file || path.starts_with(&scope.hub_home)
}

/// The managed worktree `path` lies in, if any.
fn managed_worktree(path: &Path, scope: &Scope) -> Option<PathBuf> {
    let root = scope.worktrees_root();
    let name = path.strip_prefix(&root).ok()?.iter().next()?;
    Some(root.join(name))
}

/// The refusal a write to `path` earns; `action` names the writer.
fn write_refusal(path: &Path, action: &str, scope: &Scope) -> Option<Refusal> {
    let base = glob_base(path);
    if in_store(&base) {
        return Some(Refusal::store(action));
    }
    is_config(&base, scope).then(Refusal::config)
}

/// The refusal a removal or move of `path` earns: state, the user file or
/// hub home, or a whole managed worktree.
fn removal_refusal(path: &Path, action: &str, scope: &Scope) -> Option<Refusal> {
    let base = glob_base(path);
    if holds_store(&base, scope) {
        return Some(Refusal::store(action));
    }
    if scope.user_file.starts_with(&base)
        || scope.hub_home.starts_with(&base)
        || is_config(&base, scope)
    {
        return Some(Refusal::config());
    }
    let whole = managed_worktree(&base, scope).is_some_and(|tree| tree == base);
    (whole || scope.worktrees_root().starts_with(&base)).then(|| Refusal::worktree_removal(action))
}

/// The top of the git work tree holding `path`: the nearest folder at or
/// above it with a `.git` entry.
fn work_tree(path: &Path) -> Option<&Path> {
    path.ancestors().find(|dir| dir.join(".git").exists())
}

/// The branch checked out in the work tree holding `path`, read from its
/// `HEAD`; `None` for a detached head or an unreadable tree.
fn current_branch(path: &Path) -> Option<String> {
    let tree = work_tree(path)?;
    let marker = tree.join(".git");
    let git_dir = if marker.is_dir() {
        marker
    } else {
        let text = fs::read_to_string(&marker).ok()?;
        resolve(tree, text.trim().strip_prefix("gitdir:")?.trim())
    };
    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .map(str::to_owned)
}

// ------------------------------------------------------------ settings

/// The integration branch and, when set, the release branch: the local
/// settings over the repository settings, `main` when neither names an
/// integration branch.
fn protected_branches(repo: &Repo) -> Vec<String> {
    let (mut integration, mut release) = (None, None);
    for path in [
        repo.config(),
        repo.main_root.join(rel_path(Repo::LOCAL_CONFIG_REL)),
    ] {
        if let Ok(text) = fs::read_to_string(path) {
            let (found_integration, found_release) = vcs_branches(&text);
            integration = found_integration.or(integration);
            release = found_release.or(release);
        }
    }
    let mut branches = vec![integration.unwrap_or_else(|| DEFAULT_INTEGRATION_BRANCH.to_owned())];
    branches.extend(release);
    branches
}

/// `vcs.integration_branch` and `vcs.release_branch` from a settings
/// file, by a line scan of the TOML subset eawf writes: under `[vcs]` or
/// as dotted keys before any table.
fn vcs_branches(text: &str) -> (Option<String>, Option<String>) {
    let mut table = "";
    let (mut integration, mut release) = (None, None);
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            table = line;
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match (table, key.trim()) {
            ("[vcs]", "integration_branch") | ("", "vcs.integration_branch") => {
                integration = toml_string(value);
            }
            ("[vcs]", "release_branch") | ("", "vcs.release_branch") => {
                release = toml_string(value);
            }
            _ => {}
        }
    }
    (integration, release)
}

/// The content of a TOML basic or literal string value, without escapes.
fn toml_string(value: &str) -> Option<String> {
    let value = value.trim();
    let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let inner = &value[1..];
    let end = inner.find(quote)?;
    Some(inner[..end].to_owned()).filter(|name| !name.is_empty())
}

// ------------------------------------------------------------- patches

/// Judges an `apply_patch` call by each file its patch adds, updates,
/// deletes or moves to.
fn judge_patch(input: &Value, scope: &Scope) -> Option<Refusal> {
    let text = ["input", "patch", "command"]
        .iter()
        .find_map(|key| match input.get(key)? {
            Value::String(text) => Some(text.clone()),
            Value::Array(lines) => lines
                .iter()
                .map(|line| line.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
                .map(|lines| lines.join("\n")),
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => None,
        })?;
    text.lines().find_map(|line| {
        let target = [
            "*** Add File: ",
            "*** Update File: ",
            "*** Delete File: ",
            "*** Move to: ",
        ]
        .iter()
        .find_map(|prefix| line.strip_prefix(prefix))?;
        write_refusal(&resolve(&scope.cwd, target.trim()), "a patch to", scope)
    })
}

// ---------------------------------------------------------------- lexer

/// A shell word with its quotes removed, or an operator.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word(String),
    Op(&'static str),
}

/// The operators, longest first so a prefix never wins.
const OPERATORS: [&str; 21] = [
    "&>>", "<<<", "<<-", "&&", "||", "|&", ";;", ">>", ">|", ">&", "&>", "<<", "<&", "<>", "|",
    "&", ";", "<", ">", "(", ")",
];

/// The redirections that write their target.
const REDIRECT_OUT: [&str; 7] = [">", ">>", ">|", "&>", "&>>", "<>", ">&"];

/// The redirections that read their target.
const REDIRECT_IN: [&str; 5] = ["<", "<<", "<<<", "<<-", "<&"];

/// A lexed line: its tokens and the command lines of its substitutions.
#[derive(Debug, Default, PartialEq, Eq)]
struct Lexed {
    tokens: Vec<Token>,
    substitutions: Vec<String>,
    /// Whether the line ends inside a quote or a substitution.
    unfinished: bool,
}

/// Lexes one shell line. An open quote or substitution closes at the end
/// of the line and marks it unfinished; a trailing backslash is dropped.
fn lex(line: &str) -> Lexed {
    let mut lexer = Lexer {
        chars: line.chars().collect(),
        at: 0,
        word: None,
        heredocs: Vec::new(),
        delimiter_next: false,
        out: Lexed::default(),
    };
    lexer.run();
    lexer.out
}

struct Lexer {
    chars: Vec<char>,
    at: usize,
    /// The word being read; `Some` once a character or a quote began it.
    word: Option<String>,
    /// The delimiters of heredocs whose bodies start after the next line
    /// break.
    heredocs: Vec<String>,
    /// Whether the next word is a heredoc delimiter.
    delimiter_next: bool,
    out: Lexed,
}

impl Lexer {
    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.at + offset).copied()
    }

    fn push(&mut self, c: char) {
        self.word.get_or_insert_with(String::new).push(c);
    }

    fn end_word(&mut self) {
        if let Some(word) = self.word.take() {
            if self.delimiter_next {
                self.heredocs.push(word.clone());
                self.delimiter_next = false;
            }
            self.out.tokens.push(Token::Word(word));
        }
    }

    fn run(&mut self) {
        while let Some(c) = self.peek_at(0) {
            match c {
                ' ' | '\t' | '\r' => {
                    self.end_word();
                    self.at += 1;
                }
                '\n' => {
                    self.end_word();
                    self.at += 1;
                    self.out.tokens.push(Token::Op("\n"));
                    self.skip_heredoc_bodies();
                }
                '\\' => {
                    match self.peek_at(1) {
                        Some('\n') | None => {}
                        Some(escaped) => self.push(escaped),
                    }
                    self.at += 2;
                }
                '\'' => {
                    self.at += 1;
                    self.word.get_or_insert_with(String::new);
                    let mut closed = false;
                    while let Some(quoted) = self.peek_at(0) {
                        self.at += 1;
                        if quoted == '\'' {
                            closed = true;
                            break;
                        }
                        self.push(quoted);
                    }
                    self.out.unfinished |= !closed;
                }
                '"' => {
                    self.at += 1;
                    self.word.get_or_insert_with(String::new);
                    self.double_quoted();
                }
                '$' if self.peek_at(1) == Some('(') => self.substitution(2, ')'),
                '`' => self.substitution(1, '`'),
                '#' if self.word.is_none() => {
                    while self.peek_at(0).is_some_and(|next| next != '\n') {
                        self.at += 1;
                    }
                }
                _ => match self.operator() {
                    Some(op) => self.take_operator(op),
                    None => {
                        self.push(c);
                        self.at += 1;
                    }
                },
            }
        }
        self.end_word();
    }

    fn operator(&self) -> Option<&'static str> {
        OPERATORS.into_iter().find(|op| {
            op.chars()
                .enumerate()
                .all(|(offset, c)| self.peek_at(offset) == Some(c))
        })
    }

    fn take_operator(&mut self, op: &'static str) {
        // Digits right before a redirection name a descriptor, not a word.
        let descriptor = op.starts_with(['<', '>'])
            && self
                .word
                .as_deref()
                .is_some_and(|word| !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit()));
        if descriptor {
            self.word = None;
        } else {
            self.end_word();
        }
        self.out.tokens.push(Token::Op(op));
        self.at += op.len();
        if op == "<<" || op == "<<-" {
            self.delimiter_next = true;
        }
    }

    /// Reads a double-quoted part after its opening quote.
    fn double_quoted(&mut self) {
        while let Some(c) = self.peek_at(0) {
            match c {
                '"' => {
                    self.at += 1;
                    return;
                }
                '\\' => match self.peek_at(1) {
                    Some(escaped @ ('"' | '\\' | '$' | '`')) => {
                        self.push(escaped);
                        self.at += 2;
                    }
                    Some('\n') => self.at += 2,
                    _ => {
                        self.push('\\');
                        self.at += 1;
                    }
                },
                '$' if self.peek_at(1) == Some('(') => self.substitution(2, ')'),
                '`' => self.substitution(1, '`'),
                _ => {
                    self.push(c);
                    self.at += 1;
                }
            }
        }
        self.out.unfinished = true;
    }

    /// Reads a `$(...)` or backtick substitution whose opening is `open`
    /// characters long. Its line is judged on its own; the word keeps
    /// `$PWD` for a `pwd` and the substitution's text otherwise.
    fn substitution(&mut self, open: usize, close: char) {
        self.at += open;
        let start = self.at;
        let mut depth = 1_usize;
        let mut quote: Option<char> = None;
        let mut end = self.chars.len();
        let mut closed = false;
        while let Some(c) = self.peek_at(0) {
            self.at += 1;
            match quote {
                Some(q) if c == q => quote = None,
                Some('"') if c == '\\' => self.at += 1,
                Some(_) => {}
                None if c == '\\' => self.at += 1,
                None if close == ')' && matches!(c, '\'' | '"') => quote = Some(c),
                None if close == ')' && c == '(' => depth += 1,
                None if c == close => {
                    depth -= 1;
                    if depth == 0 {
                        end = self.at - 1;
                        closed = true;
                        break;
                    }
                }
                None => {}
            }
        }
        self.out.unfinished |= !closed;
        self.at = self.at.min(self.chars.len());
        let inner: String = self.chars[start..end.max(start)].iter().collect();
        let text = if matches!(inner.trim(), "pwd" | "pwd -L" | "pwd -P") {
            "$PWD".to_owned()
        } else {
            let text = if close == ')' {
                format!("$({inner})")
            } else {
                format!("`{inner}`")
            };
            self.out.substitutions.push(inner);
            text
        };
        self.word.get_or_insert_with(String::new).push_str(&text);
    }

    /// Skips the bodies of the heredocs opened on the line just ended:
    /// each runs to a line that is its delimiter.
    fn skip_heredoc_bodies(&mut self) {
        for delimiter in std::mem::take(&mut self.heredocs) {
            while self.at < self.chars.len() {
                let end = self.chars[self.at..]
                    .iter()
                    .position(|c| *c == '\n')
                    .map_or(self.chars.len(), |offset| self.at + offset);
                let line: String = self.chars[self.at..end].iter().collect();
                self.at = (end + 1).min(self.chars.len());
                if line.trim() == delimiter {
                    break;
                }
            }
        }
        self.delimiter_next = false;
    }
}

/// One simple command: its words and its redirections with their targets.
#[derive(Debug, Default, PartialEq, Eq)]
struct Segment {
    words: Vec<String>,
    redirects: Vec<(&'static str, String)>,
}

/// Splits tokens into simple commands at every operator that is no
/// redirection.
fn segments(tokens: Vec<Token>) -> Vec<Segment> {
    let mut found = Vec::new();
    let mut current = Segment::default();
    let mut pending: Option<&'static str> = None;
    for token in tokens {
        match token {
            Token::Word(word) => match pending.take() {
                Some(op) => current.redirects.push((op, word)),
                None => current.words.push(word),
            },
            Token::Op(op) if REDIRECT_OUT.contains(&op) || REDIRECT_IN.contains(&op) => {
                pending = Some(op);
            }
            Token::Op(_) => {
                pending = None;
                if !current.words.is_empty() || !current.redirects.is_empty() {
                    found.push(std::mem::take(&mut current));
                }
            }
        }
    }
    if !current.words.is_empty() || !current.redirects.is_empty() {
        found.push(current);
    }
    found
}

// --------------------------------------------------------------- shell

/// Where a line runs, as the line itself moves it.
#[derive(Debug, Clone)]
struct Shell {
    cwd: PathBuf,
    /// Whether the line named its folder: a `cd`, an `env -C` or the
    /// tool's own working folder.
    moved: bool,
    /// The variables the line set for itself.
    vars: HashMap<String, String>,
}

/// The reserved words that may stand before a command in command
/// position: the openers of groups, conditions and loops, and `!`.
const KEYWORDS: [&str; 9] = [
    "{", "!", "if", "then", "elif", "else", "while", "until", "do",
];

/// A command prefix that runs the rest of the words after its own
/// options.
struct Wrapper {
    name: &'static str,
    /// The letters of its short options that take a value.
    short: &'static str,
    /// Its long options that take the next word as their value.
    long: &'static [&'static str],
}

impl Wrapper {
    const fn new(name: &'static str, short: &'static str, long: &'static [&'static str]) -> Self {
        Self { name, short, long }
    }
}

/// The command prefixes that run the rest of the words.
const WRAPPERS: [Wrapper; 10] = [
    Wrapper::new(
        "sudo",
        "ughpCDrtUTR",
        &[
            "--user",
            "--group",
            "--host",
            "--prompt",
            "--close-from",
            "--chdir",
            "--role",
            "--type",
            "--other-user",
            "--command-timeout",
            "--chroot",
        ],
    ),
    Wrapper::new("command", "", &[]),
    Wrapper::new("builtin", "", &[]),
    Wrapper::new("exec", "a", &[]),
    Wrapper::new("nohup", "", &[]),
    Wrapper::new("time", "fo", &["--format", "--output"]),
    Wrapper::new("nice", "n", &["--adjustment"]),
    Wrapper::new("rtk", "", &[]),
    Wrapper::new("stdbuf", "ioe", &["--input", "--output", "--error"]),
    Wrapper::new("caffeinate", "tw", &[]),
];

/// The options of `timeout` before its duration.
const TIMEOUT: Wrapper = Wrapper::new("timeout", "sk", &["--signal", "--kill-after"]);

/// The options of `xargs` before its command.
const XARGS: Wrapper = Wrapper::new(
    "xargs",
    "adEILnPs",
    &[
        "--arg-file",
        "--delimiter",
        "--max-args",
        "--max-procs",
        "--max-chars",
        "--process-slot-var",
    ],
);

/// The shells whose `-c` script is judged as a line.
const SHELLS: [&str; 5] = ["bash", "sh", "zsh", "dash", "ksh"];

/// The programs that remove their operands.
const REMOVERS: [&str; 6] = ["rm", "rmdir", "unlink", "shred", "trash", "srm"];

/// The programs that write their last operand, or the folder of `-t`.
const COPIERS: [&str; 5] = ["cp", "install", "rsync", "ln", "ditto"];

/// The programs that edit their operands in place under `-i`.
const IN_PLACE_EDITORS: [&str; 3] = ["sed", "gsed", "perl"];

/// The git options before the subcommand that take a separate value,
/// besides `-c`, `-C`, `--work-tree` and `--git-dir`.
const GIT_VALUED: [&str; 3] = ["--namespace", "--exec-path", "--config-env"];

/// The git setting that moves the hooks folder; any value skips the
/// repository's hooks.
const HOOKS_PATH_KEY: &str = "core.hooksPath";

/// The option that skips the hooks of `git commit`, `merge` and `push`.
const NO_VERIFY: &str = "--no-verify";

/// The shortest abbreviation of [`NO_VERIFY`] git accepts: `--no-veri`,
/// as a shorter one also abbreviates `--no-verbose`.
const NO_VERIFY_MIN: usize = 9;

/// The command line a shell tool runs: `command` or `cmd`, as a string or
/// as words.
fn command_text(input: &Value) -> Option<String> {
    match input.get("command").or_else(|| input.get("cmd"))? {
        Value::String(line) => Some(line.clone()),
        Value::Array(words) => words
            .iter()
            .map(|word| word.as_str().map(shell_quote))
            .collect::<Option<Vec<_>>>()
            .map(|words| words.join(" ")),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => None,
    }
}

/// `word` quoted so the lexer reads it back as one word.
fn shell_quote(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:@%+,".contains(c));
    if plain {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// Judges a shell tool's line, in the tool's working folder when it names
/// one.
fn judge_shell(input: &Value, scope: &Scope) -> Option<Refusal> {
    let line = command_text(input)?;
    let mut shell = Shell {
        cwd: scope.cwd.clone(),
        moved: false,
        vars: HashMap::new(),
    };
    let workdir = input
        .get("workdir")
        .or_else(|| input.get("working_directory"))
        .and_then(Value::as_str)
        .filter(|dir| !dir.is_empty());
    if let Some(dir) = workdir {
        shell.cwd = resolve(&scope.cwd, dir);
        shell.moved = true;
    }
    judge_line(&line, &mut shell, scope, 0)
}

/// Judges every substitution of a line, then each simple command in order.
/// A line nested past [`DEPTH_MAX`] or ending unfinished is denied as
/// unjudged.
fn judge_line(line: &str, shell: &mut Shell, scope: &Scope, depth: usize) -> Option<Refusal> {
    if depth > DEPTH_MAX {
        return Some(Refusal::new(
            Pattern::Unjudged,
            format!(
                "a command nested deeper than {DEPTH_MAX} levels of sh -c, eval or command \
                 substitution cannot be judged and is refused"
            ),
            "run the inner command directly",
        ));
    }
    let lexed = lex(line);
    if lexed.unfinished {
        return Some(Refusal::new(
            Pattern::Unjudged,
            "a command that ends inside an open quote or command substitution cannot be \
             judged and is refused",
            "close every quote and substitution of the command",
        ));
    }
    for inner in &lexed.substitutions {
        // A substitution runs in a subshell: its `cd` moves nothing here.
        let refusal = judge_line(inner, &mut shell.clone(), scope, depth + 1);
        if refusal.is_some() {
            return refusal;
        }
    }
    for segment in segments(lexed.tokens) {
        let words: Vec<String> = segment
            .words
            .iter()
            .map(|word| expand(word, shell, scope))
            .collect();
        for (op, target) in &segment.redirects {
            let target = expand(target, shell, scope);
            if REDIRECT_OUT.contains(op)
                && target != "-"
                && !target.bytes().all(|b| b.is_ascii_digit())
            {
                let refusal = write_refusal(&resolve(&shell.cwd, &target), "a redirect to", scope);
                if refusal.is_some() {
                    return refusal;
                }
            }
        }
        let assigned = match words.split_first() {
            Some((first, rest)) if first == "export" => rest,
            _ => &words[..],
        };
        if !assigned.is_empty() && assigned.iter().all(|word| is_assignment(word)) {
            for word in assigned {
                if let Some((name, value)) = word.split_once('=') {
                    shell.vars.insert(name.to_owned(), value.to_owned());
                }
            }
            continue;
        }
        let refusal = judge_words(&words, shell, scope, depth);
        if refusal.is_some() {
            return refusal;
        }
    }
    None
}

/// Whether `word` is a `NAME=value` assignment.
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        name.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// `word` with `~`, `$PWD` and the variables the line or the hook's
/// environment set filled in; an unknown variable stays as written.
fn expand(word: &str, shell: &Shell, scope: &Scope) -> String {
    let mut word = word.to_owned();
    if let Some(home) = &scope.home
        && (word == "~" || word.starts_with("~/"))
    {
        word = format!("{}{}", home.display(), &word[1..]);
    }
    let mut text = String::new();
    let mut rest = word.as_str();
    while let Some(at) = rest.find('$') {
        text.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let (name, tail) = match after.strip_prefix('{') {
            Some(braced) => match braced.find('}') {
                Some(close) => (&braced[..close], &braced[close + 1..]),
                None => ("", after),
            },
            None => {
                let len = after
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(after.len());
                (&after[..len], &after[len..])
            }
        };
        let value = match name {
            "" => None,
            "PWD" => Some(shell.cwd.to_string_lossy().into_owned()),
            _ => shell
                .vars
                .get(name)
                .cloned()
                .or_else(|| std::env::var(name).ok()),
        };
        match value {
            Some(value) => {
                text.push_str(&value);
                rest = tail;
            }
            None => {
                text.push('$');
                rest = after;
            }
        }
    }
    text.push_str(rest);
    text
}

/// The program name of `word`: the part after its last separator.
fn program_name(word: &str) -> &str {
    word.rsplit(['/', '\\']).next().unwrap_or(word)
}

/// The index of the first word at or after `index` that is not an option
/// of `wrapper`, each option's separate value skipped.
fn past_options(words: &[String], mut index: usize, wrapper: &Wrapper) -> usize {
    while let Some(arg) = words.get(index).filter(|arg| arg.starts_with('-')) {
        index += 1;
        let separate_value = match arg.strip_prefix("--") {
            Some(_) => wrapper.long.contains(&arg.as_str()),
            // In a cluster of short options, the first that takes a value
            // takes the rest of the cluster, or the next word at its end.
            None => arg[1..]
                .char_indices()
                .find(|(_, option)| wrapper.short.contains(*option))
                .is_some_and(|(at, option)| at + option.len_utf8() == arg.len() - 1),
        };
        if separate_value {
            index += 1;
        }
    }
    index
}

/// Drops assignments, reserved words and the prefixes that run the rest
/// of the words; returns the command and the folder an `env -C` runs it
/// in.
fn unwrap(words: &[String]) -> (&[String], Option<&str>) {
    let mut chdir = None;
    let mut index = 0;
    while let Some(word) = words.get(index) {
        let name = program_name(word);
        if is_assignment(word) || KEYWORDS.contains(&word.as_str()) {
            index += 1;
        } else if let Some(wrapper) = WRAPPERS.iter().find(|wrapper| wrapper.name == name) {
            index = past_options(words, index + 1, wrapper);
        } else if name == "env" {
            index += 1;
            while let Some(arg) = words.get(index) {
                if !(arg.starts_with('-') || is_assignment(arg)) {
                    break;
                }
                index += 1;
                if matches!(arg.as_str(), "-C" | "--chdir" | "-u" | "--unset") {
                    if matches!(arg.as_str(), "-C" | "--chdir") {
                        chdir = words.get(index).map(String::as_str);
                    }
                    index += 1;
                } else if let Some(dir) = arg.strip_prefix("--chdir=") {
                    chdir = Some(dir);
                } else if let Some(dir) = arg.strip_prefix("-C") {
                    chdir = Some(dir);
                }
            }
        } else if name == TIMEOUT.name {
            // The duration follows the options.
            index = past_options(words, index + 1, &TIMEOUT) + 1;
        } else {
            break;
        }
    }
    (words.get(index..).unwrap_or_default(), chdir)
}

/// The non-option arguments; every argument after `--` is one.
fn operands(args: &[String]) -> Vec<&str> {
    match args.iter().position(|arg| arg == "--") {
        Some(split) => args[..split]
            .iter()
            .filter(|arg| !arg.starts_with('-'))
            .chain(&args[split + 1..])
            .map(String::as_str)
            .collect(),
        None => args
            .iter()
            .filter(|arg| !arg.starts_with('-'))
            .map(String::as_str)
            .collect(),
    }
}

/// Judges one simple command.
fn judge_words(
    words: &[String],
    shell: &mut Shell,
    scope: &Scope,
    depth: usize,
) -> Option<Refusal> {
    let (command, chdir) = unwrap(words);
    let (program, args) = command.split_first()?;
    let mut moved;
    let shell = match chdir {
        // `env -C` moves only the command it runs.
        Some(dir) => {
            moved = Shell {
                cwd: resolve(&shell.cwd, dir),
                moved: true,
                vars: shell.vars.clone(),
            };
            &mut moved
        }
        None => shell,
    };
    let name = program_name(program);
    match name {
        "cd" | "pushd" => {
            let target = args
                .iter()
                .find(|arg| !arg.starts_with('-'))
                .map(String::as_str)
                .or_else(|| scope.home.as_deref().and_then(Path::to_str));
            if let Some(target) = target {
                shell.cwd = resolve(&shell.cwd, target);
            }
            shell.moved = true;
            None
        }
        "eval" => judge_line(&args.join(" "), shell, scope, depth + 1),
        _ if name == XARGS.name => {
            let start = past_options(args, 0, &XARGS).min(args.len());
            judge_words(&args[start..], shell, scope, depth + 1)
        }
        "eawf" => None,
        "git" => judge_git(args, shell, scope),
        _ if SHELLS.contains(&name) => {
            let script = shell_script(args)?;
            judge_line(script, shell, scope, depth + 1)
        }
        _ => judge_file_command(name, args, shell, scope),
    }
}

/// The script of a `sh -c` style call, if it runs one.
fn shell_script(args: &[String]) -> Option<&str> {
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        if arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('c') {
            return args.get(index + 1).map(String::as_str);
        }
        if !arg.starts_with(['-', '+']) {
            return None;
        }
        index += if matches!(
            arg.as_str(),
            "-o" | "+o" | "-O" | "+O" | "--rcfile" | "--init-file"
        ) {
            2
        } else {
            1
        };
    }
    None
}

/// Judges a command that removes, moves or writes files.
fn judge_file_command(
    name: &str,
    args: &[String],
    shell: &Shell,
    scope: &Scope,
) -> Option<Refusal> {
    let (removed, action) = if REMOVERS.contains(&name) {
        (operands(args), "removing")
    } else if name == "mv" {
        (mv_operands(args).0, "moving")
    } else {
        (Vec::new(), "removing")
    };
    for operand in removed {
        let refusal = removal_refusal(&resolve(&shell.cwd, operand), action, scope);
        if refusal.is_some() {
            return refusal;
        }
    }
    let action = format!("{name} writing");
    written_files(name, args)
        .into_iter()
        .find_map(|target| write_refusal(&resolve(&shell.cwd, target), &action, scope))
}

/// The files a writing command names as its targets.
fn written_files<'a>(name: &str, args: &'a [String]) -> Vec<&'a str> {
    if COPIERS.contains(&name) {
        return match args.iter().position(|arg| arg == "-t") {
            Some(at) => args.get(at + 1).map(String::as_str).into_iter().collect(),
            None => operands(args).last().copied().into_iter().collect(),
        };
    }
    match name {
        "tee" | "truncate" | "touch" => operands(args),
        "mv" => mv_operands(args).1.into_iter().collect(),
        "dd" => args
            .iter()
            .filter_map(|arg| arg.strip_prefix("of="))
            .collect(),
        _ if IN_PLACE_EDITORS.contains(&name) && args.iter().any(|arg| in_place_flag(arg)) => {
            operands(args)
        }
        _ => Vec::new(),
    }
}

/// Whether `arg` asks sed or perl to edit its files in place.
fn in_place_flag(arg: &str) -> bool {
    match arg.strip_prefix("--") {
        Some(long) => long == "in-place" || long.starts_with("in-place="),
        None => arg.starts_with('-') && arg[1..].contains('i'),
    }
}

/// What an `mv` moves away and where it moves it.
fn mv_operands(args: &[String]) -> (Vec<&str>, Option<&str>) {
    for (at, arg) in args.iter().enumerate() {
        if arg == "-t" {
            let destination = args.get(at + 1).map(String::as_str);
            let moved = operands(args)
                .into_iter()
                .filter(|operand| Some(*operand) != destination)
                .collect();
            return (moved, destination);
        }
        if let Some(destination) = arg.strip_prefix("--target-directory=") {
            return (operands(args), Some(destination));
        }
    }
    let mut moved = operands(args);
    if moved.len() < 2 {
        return (moved, None);
    }
    let destination = moved.pop();
    (moved, destination)
}

// ------------------------------------------------------------------ git

/// Judges one git invocation. A `-c core.hooksPath` setting on a commit,
/// merge or push skips the hooks.
fn judge_git(args: &[String], shell: &Shell, scope: &Scope) -> Option<Refusal> {
    let mut place = shell.cwd.clone();
    let mut explicit = shell.moved;
    let mut hooks_path = false;
    let mut index = 0;
    while let Some(arg) = args.get(index).filter(|arg| arg.starts_with('-')) {
        index += 1;
        if arg == "-c" {
            // Config keys ignore case; a key with no value sets it to true.
            hooks_path |= args.get(index).is_some_and(|setting| {
                let key = setting
                    .split_once('=')
                    .map_or(setting.as_str(), |(key, _)| key);
                key.eq_ignore_ascii_case(HOOKS_PATH_KEY)
            });
            index += 1;
        } else if matches!(arg.as_str(), "-C" | "--work-tree") {
            if let Some(dir) = args.get(index) {
                place = resolve(&place, dir);
            }
            explicit = true;
            index += 1;
        } else if let Some(dir) = arg.strip_prefix("--work-tree=") {
            place = resolve(&place, dir);
            explicit = true;
        } else if arg == "--git-dir" {
            explicit = true;
            index += 1;
        } else if arg.starts_with("--git-dir=") {
            explicit = true;
        } else if GIT_VALUED.contains(&arg.as_str()) {
            index += 1;
        }
    }
    let (subcommand, rest) = args.get(index..)?.split_first()?;
    let at = Place {
        dir: &place,
        explicit,
    };
    let skips_hooks = |rest: &[String]| {
        before_dashes(rest)
            .iter()
            .any(|arg| names(arg, NO_VERIFY, NO_VERIFY_MIN))
    };
    if hooks_path && matches!(subcommand.as_str(), "commit" | "merge" | "push") {
        return Some(hook_bypass());
    }
    match subcommand.as_str() {
        "worktree" => judge_git_worktree(rest, &place, scope),
        "commit" => commit_bypass(rest)
            .then(hook_bypass)
            .or_else(|| drifted("commit", &at, scope)),
        "merge" => skips_hooks(rest).then(hook_bypass),
        "push" => skips_hooks(rest)
            .then(hook_bypass)
            .or_else(|| push_refusal(rest, &place, scope))
            .or_else(|| drifted("push", &at, scope)),
        "checkout" | "restore" | "reset" | "clean" | "stash" | "switch" => {
            judge_discard(subcommand, rest, &place, scope)
        }
        _ => None,
    }
}

/// Where a git command runs and whether the line named that folder.
struct Place<'a> {
    dir: &'a Path,
    explicit: bool,
}

/// Whether `arg` names the long option `long`, whole or by a prefix of at
/// least `min` characters, as git's option parser accepts an unambiguous
/// abbreviation; a `=value` is left out of the comparison.
fn names(arg: &str, long: &str, min: usize) -> bool {
    let name = arg.split_once('=').map_or(arg, |(name, _)| name);
    name.len() >= min && long.starts_with(name)
}

/// The arguments before a `--`.
fn before_dashes(args: &[String]) -> Vec<&str> {
    args.iter()
        .map(String::as_str)
        .take_while(|arg| *arg != "--")
        .collect()
}

fn hook_bypass() -> Refusal {
    Refusal::new(
        Pattern::HookBypass,
        "commit hooks are required",
        "fix the failure and commit again without `--no-verify`",
    )
}

/// Whether a `git commit` skips its hooks: `--no-verify` or an
/// abbreviation of it, or `n` in a cluster of short options before one
/// that takes a value.
fn commit_bypass(args: &[String]) -> bool {
    const LONG_VALUED: [&str; 12] = [
        "--message",
        "--file",
        "--author",
        "--date",
        "--reuse-message",
        "--reedit-message",
        "--fixup",
        "--squash",
        "--template",
        "--cleanup",
        "--trailer",
        "--pathspec-from-file",
    ];
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        index += 1;
        if arg == "--" {
            return false;
        }
        if names(arg, NO_VERIFY, NO_VERIFY_MIN) {
            return true;
        }
        if LONG_VALUED.contains(&arg.as_str()) {
            index += 1;
            continue;
        }
        let Some(cluster) = arg.strip_prefix('-').filter(|rest| !rest.starts_with('-')) else {
            continue;
        };
        for (at, option) in cluster.char_indices() {
            match option {
                'n' => return true,
                'm' | 'F' | 'C' | 'c' | 't' => {
                    if at + 1 == cluster.len() {
                        index += 1;
                    }
                    break;
                }
                'S' | 'u' => break,
                _ => {}
            }
        }
    }
    false
}

/// The refusal a commit or push earns when it names no folder while the
/// session's folder lies in another work tree than the one it started in.
fn drifted(subcommand: &str, at: &Place<'_>, scope: &Scope) -> Option<Refusal> {
    if at.explicit {
        return None;
    }
    let here = work_tree(at.dir)?;
    let home = work_tree(&scope.anchor)?;
    (here != home).then(|| {
        Refusal::new(
            Pattern::DriftedCommit,
            format!(
                "git {subcommand} from a working directory that drifted out of the session's \
                 work tree is refused"
            ),
            "name the tree explicitly with git -C <path>",
        )
    })
}

/// The refusal a `git push` earns: a force form, a delete form, or a
/// destination that is a protected branch.
fn push_refusal(args: &[String], place: &Path, scope: &Scope) -> Option<Refusal> {
    let mut positionals = Vec::new();
    let (mut force, mut delete, mut all, mut tags) = (false, false, false, false);
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        index += 1;
        match arg.as_str() {
            "--" => {
                positionals.extend(args[index..].iter().map(String::as_str));
                break;
            }
            // Each shortest abbreviation is the one no other push option
            // shares; the three force options share `--for`.
            long if ["--force", "--force-with-lease", "--force-if-includes"]
                .iter()
                .any(|option| names(long, option, 5))
                || names(long, "--mirror", 3) =>
            {
                force = true;
            }
            long if names(long, "--delete", 4) || names(long, "--prune", 5) => delete = true,
            long if names(long, "--all", 4) || names(long, "--branches", 3) => all = true,
            long if names(long, "--tags", 4) => tags = true,
            long if !long.contains('=')
                && [
                    ("--repo", 5),
                    ("--push-option", 4),
                    ("--receive-pack", 6),
                    ("--exec", 3),
                ]
                .iter()
                .any(|(option, min)| names(long, option, *min)) =>
            {
                index += 1;
            }
            long if long.starts_with("--") => {}
            short if short.len() > 1 && short.starts_with('-') => {
                for (at, option) in short[1..].char_indices() {
                    match option {
                        'f' => force = true,
                        'd' => delete = true,
                        'o' => {
                            if at + 2 == short.len() {
                                index += 1;
                            }
                            break;
                        }
                        _ => {}
                    }
                }
            }
            positional => positionals.push(positional),
        }
    }
    let refspecs = positionals.get(1..).unwrap_or_default();
    force |= refspecs.iter().any(|refspec| refspec.starts_with('+'));
    delete |= refspecs.iter().any(|refspec| refspec.starts_with(':'));
    if force {
        return Some(Refusal::new(
            Pattern::ProtectedPush,
            "a force push is refused",
            PUSH_REMEDY,
        ));
    }
    if delete {
        return Some(Refusal::new(
            Pattern::ProtectedPush,
            "a push that deletes a remote branch is refused",
            PUSH_REMEDY,
        ));
    }
    let protected = |branch: &str| scope.branches.iter().any(|name| name == branch);
    let destination = if all {
        scope.branches.first().cloned()
    } else if refspecs.is_empty() {
        current_branch(place).filter(|branch| !tags && protected(branch))
    } else {
        refspecs.iter().find_map(|refspec| {
            let refspec = refspec.trim_start_matches('+');
            let dst = refspec.rsplit_once(':').map_or(refspec, |(_, dst)| dst);
            let dst = dst.strip_prefix("refs/heads/").unwrap_or(dst);
            let dst = if dst == "HEAD" {
                current_branch(place)?
            } else {
                dst.to_owned()
            };
            protected(&dst).then_some(dst)
        })
    };
    destination.map(|branch| {
        Refusal::new(
            Pattern::ProtectedPush,
            format!("a push to the protected branch {branch} is refused"),
            PUSH_REMEDY,
        )
    })
}

/// Judges a raw `git worktree` action: every `add` is refused, and a
/// `remove` or `move` of a managed worktree.
fn judge_git_worktree(args: &[String], place: &Path, scope: &Scope) -> Option<Refusal> {
    let (action, rest) = args.split_first()?;
    let mut operands = Vec::new();
    let mut skip = false;
    for arg in rest {
        if skip {
            skip = false;
        } else if matches!(arg.as_str(), "-b" | "-B" | "--reason") {
            skip = true;
        } else if !arg.starts_with('-') {
            operands.push(arg.as_str());
        }
    }
    let target = resolve(place, operands.first()?);
    match action.as_str() {
        "add" => {
            let root = scope.worktrees_root();
            Some(if target != root && target.starts_with(&root) {
                Refusal::new(
                    Pattern::OutOfRootWorktree,
                    "eawf creates every worktree",
                    WORKTREE_CREATE_REMEDY,
                )
            } else {
                Refusal::new(
                    Pattern::OutOfRootWorktree,
                    format!(
                        "creating a worktree outside {} is refused",
                        Repo::WORKTREES_DIR_REL.trim_end_matches('/')
                    ),
                    WORKTREE_CREATE_REMEDY,
                )
            })
        }
        "remove" | "move" => {
            let action = if action == "remove" {
                "removing"
            } else {
                "moving"
            };
            let managed = managed_worktree(&target, scope).is_some()
                || scope.worktrees_root().starts_with(&target);
            managed.then(|| Refusal::worktree_removal(action))
        }
        _ => None,
    }
}

/// Judges a git command that may rewrite a state file or discard work: a
/// checkout or restore of a state file, a `git clean` of ignored files in
/// the main checkout, or discarding work in a managed worktree from
/// outside it.
fn judge_discard(
    subcommand: &str,
    args: &[String],
    place: &Path,
    scope: &Scope,
) -> Option<Refusal> {
    let restores = subcommand == "restore" || args.iter().any(|arg| arg == "--");
    if matches!(subcommand, "checkout" | "restore") && restores {
        let paths = match args.iter().position(|arg| arg == "--") {
            Some(split) => args[split + 1..].iter().map(String::as_str).collect(),
            None => operands(args),
        };
        let refusal = paths.into_iter().find_map(|raw| {
            in_store(&glob_base(&resolve(place, raw)))
                .then(|| Refusal::store(&format!("git {subcommand} of")))
        });
        if refusal.is_some() {
            return refusal;
        }
    }
    if !discards(subcommand, args) {
        return None;
    }
    let in_main = work_tree(place).is_some_and(|tree| tree == scope.main_root);
    let ignored = args
        .iter()
        .any(|arg| arg.starts_with('-') && !arg.starts_with("--") && arg.contains(['x', 'X']));
    if subcommand == "clean" && ignored && in_main {
        return Some(Refusal::new(
            Pattern::CanonicalStoreEdit,
            format!(
                "git clean of ignored files in the main checkout is refused: it removes {}",
                Repo::LOCAL_DIR_REL.trim_end_matches('/')
            ),
            STORE_REMEDY,
        ));
    }
    let tree = managed_worktree(place, scope)?;
    (!scope.cwd.starts_with(&tree)).then(|| {
        Refusal::new(
            Pattern::ForeignWorktreeMutation,
            format!(
                "git {subcommand} discarding work in a managed worktree from outside it is refused"
            ),
            "run it from inside that worktree",
        )
    })
}

/// Whether a git command throws uncommitted work away.
fn discards(subcommand: &str, args: &[String]) -> bool {
    let has = |options: &[&str]| args.iter().any(|arg| options.contains(&arg.as_str()));
    match subcommand {
        "reset" => has(&["--hard"]),
        "clean" => args.iter().any(|arg| {
            arg == "--force"
                || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('f'))
        }),
        "checkout" => has(&["--", ".", "-f", "--force"]),
        "restore" => !(has(&["--staged", "-S"]) && !has(&["--worktree", "-W"])),
        "stash" => args
            .first()
            .is_some_and(|action| matches!(action.as_str(), "drop" | "clear")),
        "switch" => has(&["-f", "--force", "--discard-changes"]),
        _ => false,
    }
}

#[cfg(test)]
mod guard_patterns {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    use eawf_layout::Repo;
    use serde_json::{Value, json};

    use super::{
        Pattern, Scope, Segment, Token, commit_bypass, expand, judge, lex, posix_drive, resolve,
        segments, toml_string, vcs_branches,
    };

    /// A main checkout in a temporary folder with a `.git` folder whose
    /// `HEAD` names `branch`, removed on drop.
    struct Tree(PathBuf);

    impl Tree {
        fn new(branch: &str) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "eawf-guard-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(dir.join(".git")).unwrap();
            fs::write(dir.join(".git/HEAD"), format!("ref: refs/heads/{branch}\n")).unwrap();
            Self(fs::canonicalize(dir).unwrap())
        }

        /// The scope of a session started and standing in the checkout,
        /// with a home, user file and hub home that need not exist.
        fn scope(&self) -> Scope {
            Scope {
                cwd: self.0.clone(),
                anchor: self.0.clone(),
                main_root: self.0.clone(),
                home: Some(PathBuf::from("/u")),
                user_file: PathBuf::from("/u/.config/eawf/dev/config.toml"),
                hub_home: PathBuf::from("/u/.local/state/eawf/dev"),
                branches: vec!["dev".to_owned(), "main".to_owned()],
            }
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// `text` with each `@` spelled as the `.ea` folder name.
    fn ea(text: &str) -> String {
        text.replace('@', Repo::EA_DIR_REL.trim_end_matches('/'))
    }

    fn bash(line: &str) -> Value {
        json!({ "command": ea(line) })
    }

    /// The rule id `line` earns as a Bash call in `scope`.
    fn shell_rule(line: &str, scope: &Scope) -> Option<&'static str> {
        judge("Bash", &bash(line), scope).map(|refusal| refusal.pattern.rule_id())
    }

    fn words(line: &str) -> Vec<Token> {
        lex(line).tokens
    }

    fn word(text: &str) -> Token {
        Token::Word(text.to_owned())
    }

    #[test]
    fn lex_removes_quotes_and_escapes_and_splits_operators() {
        assert_eq!(words(""), []);
        assert_eq!(words("a"), [word("a")]);
        assert_eq!(
            words(r#"echo 'a b' "c \"d\" \q" e\ f''"#),
            [word("echo"), word("a b"), word(r#"c "d" \q"#), word("e f")]
        );
        assert_eq!(
            words("a&&b||c;d|e>f 2>&1 &>g"),
            [
                word("a"),
                Token::Op("&&"),
                word("b"),
                Token::Op("||"),
                word("c"),
                Token::Op(";"),
                word("d"),
                Token::Op("|"),
                word("e"),
                Token::Op(">"),
                word("f"),
                Token::Op(">&"),
                word("1"),
                Token::Op("&>"),
                word("g"),
            ]
        );
        assert_eq!(words("''"), [word("")]);
        assert_eq!(words("a # b > c"), [word("a")]);
        assert_eq!(words("a\\\nb"), [word("ab")]);
    }

    #[test]
    fn lex_closes_an_open_quote_at_the_end_marks_the_line_unfinished_and_drops_a_trailing_backslash()
     {
        assert_eq!(words("echo 'a b"), [word("echo"), word("a b")]);
        assert_eq!(words("echo \"a"), [word("echo"), word("a")]);
        assert_eq!(words("echo a\\"), [word("echo"), word("a")]);
        assert_eq!(lex("echo $(git").substitutions, ["git"]);
        for open in [
            "echo 'a",
            "echo \"a",
            "echo $(git",
            "echo `git",
            "echo \"$(a \")\"",
        ] {
            assert!(lex(open).unfinished, "{open}");
        }
        for closed in ["", "echo 'a' \"b\" $(c) `d`", "echo a\\", "cat <<EOF\nx"] {
            assert!(!lex(closed).unfinished, "{closed}");
        }
    }

    #[test]
    fn lex_skips_heredoc_bodies_and_collects_substitutions() {
        let lexed = lex("cat > f <<'EOF'\nrm -rf x > y\nEOF\nls");
        assert_eq!(
            lexed.tokens,
            [
                word("cat"),
                Token::Op(">"),
                word("f"),
                Token::Op("<<"),
                word("EOF"),
                Token::Op("\n"),
                word("ls"),
            ]
        );
        let nested = lex(r#"echo "$(a "$(b)")" `c` $(pwd)/x"#);
        assert_eq!(nested.substitutions, [r#"a "$(b)""#, "c"]);
        assert_eq!(nested.tokens.last(), Some(&word("$PWD/x")));
    }

    #[test]
    fn segments_split_at_operators_and_keep_redirect_targets() {
        let found = segments(lex("a b > c; d < e | f").tokens);
        assert_eq!(
            found,
            [
                Segment {
                    words: vec!["a".to_owned(), "b".to_owned()],
                    redirects: vec![(">", "c".to_owned())],
                },
                Segment {
                    words: vec!["d".to_owned()],
                    redirects: vec![("<", "e".to_owned())],
                },
                Segment {
                    words: vec!["f".to_owned()],
                    redirects: Vec::new(),
                },
            ]
        );
        assert_eq!(segments(Vec::new()), []);
        assert_eq!(segments(lex(";;").tokens), []);
    }

    #[test]
    fn resolve_folds_dots_and_keeps_absolute_paths() {
        let base = Path::new("/w/r");
        assert_eq!(resolve(base, "x/../y/./z"), PathBuf::from("/w/r/y/z"));
        assert_eq!(resolve(base, "/a/b"), PathBuf::from("/a/b"));
        assert_eq!(resolve(base, "../../../.."), PathBuf::from("/"));
        assert_eq!(resolve(base, ""), PathBuf::from("/w/r"));
    }

    #[test]
    fn posix_drive_maps_git_bash_cygwin_and_wsl_spellings() {
        assert_eq!(posix_drive("/c/w/x").as_deref(), Some("C:/w/x"));
        assert_eq!(posix_drive("/d").as_deref(), Some("D:/"));
        assert_eq!(posix_drive("/cygdrive/e/x").as_deref(), Some("E:/x"));
        let wsl = ["/", "mnt/f/x"].concat();
        assert_eq!(posix_drive(&wsl).as_deref(), Some("F:/x"));
        assert_eq!(posix_drive("/usr/bin"), None);
        assert_eq!(posix_drive("c/x"), None);
        assert_eq!(posix_drive(""), None);
    }

    #[test]
    fn expand_fills_home_pwd_and_known_variables_only() {
        let tree = Tree::new("dev");
        let scope = tree.scope();
        let mut shell = super::Shell {
            cwd: PathBuf::from("/w"),
            moved: false,
            vars: [("F".to_owned(), "v".to_owned())].into(),
        };
        assert_eq!(expand("~/x", &shell, &scope), "/u/x");
        assert_eq!(expand("a~/x", &shell, &scope), "a~/x");
        assert_eq!(expand("$PWD/${F}/$F", &shell, &scope), "/w/v/v");
        assert_eq!(
            expand("$EAWF_GUARD_UNSET_9/$", &shell, &scope),
            "$EAWF_GUARD_UNSET_9/$"
        );
        assert_eq!(expand("${F", &shell, &scope), "${F");
        shell.vars.clear();
        assert_eq!(expand("$F", &shell, &scope), "$F");
    }

    #[test]
    fn commit_bypass_finds_no_verify_and_n_in_a_short_cluster() {
        let args = |line: &str| -> Vec<String> { line.split(' ').map(str::to_owned).collect() };
        assert!(commit_bypass(&args("--no-verify -m x")));
        assert!(commit_bypass(&args("-n")));
        assert!(commit_bypass(&args("-anm x")));
        assert!(!commit_bypass(&args("-m -n")));
        assert!(!commit_bypass(&args("-mn")));
        assert!(!commit_bypass(&args("--message -n")));
        assert!(!commit_bypass(&args("-- --no-verify")));
        assert!(!commit_bypass(&[]));
    }

    #[test]
    fn settings_scan_reads_vcs_branches_in_both_spellings() {
        assert_eq!(
            vcs_branches("[vcs]\nintegration_branch = \"dev\"\nrelease_branch = 'main'\n"),
            (Some("dev".to_owned()), Some("main".to_owned()))
        );
        assert_eq!(
            vcs_branches("vcs.integration_branch = \"trunk\"\n[project]\ncode = \"A\"\n"),
            (Some("trunk".to_owned()), None)
        );
        assert_eq!(
            vcs_branches("[other]\nintegration_branch = \"x\"\n"),
            (None, None)
        );
        assert_eq!(toml_string("\"\""), None);
        assert_eq!(toml_string("\"open"), None);
        assert_eq!(toml_string("bare"), None);
    }

    #[test]
    fn refusal_value_has_the_typed_fields() {
        let tree = Tree::new("dev");
        let refusal = judge("EnterWorktree", &Value::Null, &tree.scope()).unwrap();
        let value = refusal.to_value();
        let mut keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["denied", "reason", "remedy", "rule_id", "tier"]);
        assert_eq!(value["denied"], true);
        assert_eq!(value["tier"], 1);
        assert_eq!(value["rule_id"], "guard.out_of_root_worktree");
    }

    #[test]
    fn worktree_creation_is_refused_inside_and_outside_the_root() {
        let tree = Tree::new("dev");
        let scope = tree.scope();
        let inside = judge("Bash", &bash("git worktree add @/worktrees/x -b y"), &scope).unwrap();
        assert_eq!(inside.pattern, Pattern::OutOfRootWorktree);
        assert_eq!(inside.reason, "eawf creates every worktree");
        let outside = judge("Bash", &bash("git -C . worktree add ../x"), &scope).unwrap();
        assert!(outside.reason.starts_with("creating a worktree outside"));
        assert_eq!(shell_rule("git worktree add", &scope), None);
        assert_eq!(shell_rule("git worktree list", &scope), None);
        let isolated = json!({ "isolation": "worktree", "prompt": "p" });
        assert_eq!(
            judge("Agent", &isolated, &scope).map(|r| r.pattern),
            Some(Pattern::OutOfRootWorktree)
        );
        assert_eq!(judge("Task", &json!({ "prompt": "p" }), &scope), None);
    }

    #[test]
    fn worktree_removal_is_refused_for_managed_trees_only() {
        let tree = Tree::new("dev");
        let scope = tree.scope();
        let foreign = Some("guard.foreign_worktree_mutation");
        assert_eq!(
            shell_rule("git worktree remove @/worktrees/x", &scope),
            foreign
        );
        assert_eq!(
            shell_rule("git worktree move @/worktrees/x ../y", &scope),
            foreign
        );
        assert_eq!(shell_rule("rm -rf @/worktrees/x", &scope), foreign);
        assert_eq!(shell_rule("rm -rf @/worktrees", &scope), foreign);
        assert_eq!(shell_rule("mv @/worktrees/x /tmp/x", &scope), foreign);
        assert_eq!(shell_rule("rm -rf @/worktrees/x/target", &scope), None);
        assert_eq!(shell_rule("git worktree remove ../elsewhere", &scope), None);
        let inside = tree.0.join(ea("@/worktrees/x"));
        let outside = format!("git -C {} reset --hard", inside.display());
        assert_eq!(shell_rule(&outside, &scope), foreign);
        let mut session = tree.scope();
        session.cwd.clone_from(&inside);
        assert_eq!(shell_rule("git reset --hard", &session), None);
        assert_eq!(
            shell_rule(&format!("git -C {} status", inside.display()), &scope),
            None
        );
    }

    #[test]
    fn store_writes_and_removals_are_refused() {
        let tree = Tree::new("dev");
        let scope = tree.scope();
        let store = Some("guard.canonical_store_edit");
        let write = |path: &str| json!({ "file_path": ea(path), "content": "" });
        for tool in ["Write", "Edit", "MultiEdit"] {
            assert_eq!(
                judge(tool, &write("@/local/runtime/log/state.jsonl"), &scope).map(|r| r.pattern),
                Some(Pattern::CanonicalStoreEdit),
                "{tool}"
            );
        }
        assert_eq!(
            judge("Write", &write("@/local/research/x.md"), &scope),
            None
        );
        assert_eq!(judge("Write", &write("@/state.md"), &scope), None);
        assert_eq!(judge("Write", &json!({}), &scope), None);
        let notebook = json!({ "notebook_path": ea("@/state/MLS-0001.json") });
        assert!(judge("NotebookEdit", &notebook, &scope).is_some());
        assert_eq!(
            shell_rule("echo x >> @/state/decisions.jsonl", &scope),
            store
        );
        assert_eq!(
            shell_rule("cd @/local && echo x > runtime/owner.json", &scope),
            store
        );
        assert_eq!(shell_rule("rm -rf @/local/runtime/*", &scope), store);
        assert_eq!(shell_rule("rm -rf @", &scope), store);
        assert_eq!(shell_rule("rm -rf .", &scope), store);
        assert_eq!(shell_rule("cp x @/local/runtime/log/", &scope), store);
        assert_eq!(
            shell_rule("git checkout -- @/state/MLS-0001.json", &scope),
            store
        );
        assert_eq!(shell_rule("git clean -fdx", &scope), store);
        assert_eq!(shell_rule("git clean -fd", &scope), None);
        assert_eq!(
            shell_rule("cat @/local/runtime/log/state.jsonl", &scope),
            None
        );
        assert_eq!(shell_rule("echo x > @/local/reports/a.txt", &scope), None);
        let patch =
            json!({ "input": ea("*** Begin Patch\n*** Update File: @/state/decisions.jsonl\n") });
        assert!(judge("apply_patch", &patch, &scope).is_some());
        assert_eq!(shell_rule("echo 'rm -rf @'", &scope), None);
        assert_eq!(shell_rule("sh -c 'rm -rf @/state'", &scope), store);
        assert_eq!(shell_rule("echo $(rm -rf @/state)", &scope), store);
        assert_eq!(
            shell_rule("eawf task show ABC-0001 > @/state/x", &scope),
            store
        );
        assert_eq!(shell_rule("D=@/state; echo x > $D/x", &scope), store);
    }

    #[test]
    fn user_file_and_hub_home_writes_are_refused() {
        let tree = Tree::new("dev");
        let scope = tree.scope();
        let config = Some("guard.eawf_config_edit");
        assert_eq!(
            shell_rule("echo a=1 >> ~/.config/eawf/dev/config.toml", &scope),
            config
        );
        assert_eq!(
            shell_rule("sed -i 's/a/b/' /u/.config/eawf/dev/config.toml", &scope),
            config
        );
        assert_eq!(
            shell_rule("echo x | tee -a ~/.config/eawf/dev/config.toml", &scope),
            config
        );
        assert_eq!(shell_rule("rm -rf ~/.local/state", &scope), config);
        assert_eq!(
            shell_rule("touch /u/.local/state/eawf/dev/registry.json", &scope),
            config
        );
        let edit = json!({ "file_path": "/u/.config/eawf/dev/config.toml" });
        assert_eq!(
            judge("Edit", &edit, &scope).map(|r| r.pattern),
            Some(Pattern::EawfConfigEdit)
        );
        assert_eq!(
            shell_rule("sed 's/a/b/' /u/.config/eawf/dev/config.toml", &scope),
            None
        );
        assert_eq!(
            shell_rule("cat /u/.config/eawf/dev/config.toml", &scope),
            None
        );
        assert_eq!(
            shell_rule("echo x > /u/.config/eawf/dev/rules.yaml", &scope),
            None
        );
    }

    #[test]
    fn hook_bypass_is_refused_on_commit_merge_and_push() {
        let tree = Tree::new("feature");
        let scope = tree.scope();
        let bypass = Some("guard.hook_bypass");
        assert_eq!(shell_rule("git commit --no-verify -m x", &scope), bypass);
        assert_eq!(shell_rule("git -c a=b commit -nm x", &scope), bypass);
        assert_eq!(shell_rule("git merge --no-verify x", &scope), bypass);
        assert_eq!(
            shell_rule("git push --no-verify origin feature", &scope),
            bypass
        );
        assert_eq!(
            shell_rule("git commit -m 'no --no-verify here'", &scope),
            None
        );
        assert_eq!(shell_rule("git log --no-verify", &scope), None);
    }

    #[test]
    fn force_delete_and_protected_pushes_are_refused() {
        let tree = Tree::new("feature");
        let scope = tree.scope();
        let push = Some("guard.protected_push");
        for line in [
            "git push --force",
            "git push -f origin feature",
            "git push -uf origin feature",
            "git push --force-with-lease=feature origin feature",
            "git push --force-if-includes",
            "git push --mirror",
            "git push origin +feature",
            "git push -d origin feature",
            "git push --delete origin feature",
            "git push origin :feature",
            "git push --prune origin",
            "git push origin HEAD:main",
            "git push origin feature:refs/heads/dev",
            "git push origin main",
            "git push --all",
        ] {
            assert_eq!(shell_rule(line, &scope), push, "{line}");
        }
        for line in [
            "git push",
            "git push origin",
            "git push origin feature",
            "git push origin HEAD",
            "git push -o ci.skip origin feature",
            "git push origin v1.0.0",
            "git push --tags",
        ] {
            assert_eq!(shell_rule(line, &scope), None, "{line}");
        }
    }

    #[test]
    fn a_push_with_no_refspec_reads_the_current_branch() {
        let tree = Tree::new("dev");
        let scope = tree.scope();
        let push = Some("guard.protected_push");
        assert_eq!(shell_rule("git push", &scope), push);
        assert_eq!(shell_rule("git push origin", &scope), push);
        assert_eq!(shell_rule("git push origin HEAD", &scope), push);
        assert_eq!(shell_rule("git push --tags", &scope), None);
        fs::write(tree.0.join(".git/HEAD"), "0123456789abcdef\n").unwrap();
        assert_eq!(shell_rule("git push", &scope), None);
    }

    #[test]
    fn a_commit_from_another_work_tree_is_drifted_unless_named() {
        let home = Tree::new("dev");
        let other = Tree::new("feature");
        let mut scope = home.scope();
        scope.cwd.clone_from(&other.0);
        let drifted = Some("guard.drifted_commit");
        assert_eq!(shell_rule("git commit -m x", &scope), drifted);
        assert_eq!(shell_rule("git push origin feature", &scope), drifted);
        let named = format!("git -C {} commit -m x", other.0.display());
        assert_eq!(shell_rule(&named, &scope), None);
        let moved = format!("cd {} && git commit -m x", other.0.display());
        assert_eq!(shell_rule(&moved, &scope), None);
        let workdir = json!({ "command": "git commit -m x", "workdir": other.0 });
        assert_eq!(judge("shell", &workdir, &scope), None);
        assert_eq!(shell_rule("git commit -m x", &home.scope()), None);
    }

    #[test]
    fn wrappers_word_arrays_and_other_tools_are_judged_as_their_command() {
        let tree = Tree::new("feature");
        let scope = tree.scope();
        let push = Some("guard.protected_push");
        assert_eq!(shell_rule("FOO=1 env -u X nohup git push -f", &scope), push);
        assert_eq!(shell_rule("timeout 5 git push -f", &scope), push);
        assert_eq!(shell_rule("bash -lc 'git push -f'", &scope), push);
        assert_eq!(shell_rule("eval git push -f", &scope), push);
        assert_eq!(shell_rule("echo x | xargs git push -f", &scope), push);
        let words = json!({ "command": ["bash", "-lc", "git push --force"] });
        assert_eq!(
            judge("shell", &words, &scope).map(|r| r.pattern),
            Some(Pattern::ProtectedPush)
        );
        assert!(judge("exec_command", &json!({ "cmd": "git push -f" }), &scope).is_some());
        assert_eq!(judge("Bash", &json!({ "command": 7 }), &scope), None);
        assert_eq!(judge("Bash", &json!({}), &scope), None);
        assert_eq!(judge("Read", &bash("git push -f"), &scope), None);
        assert_eq!(shell_rule("eawf git push -- --force", &scope), None);
    }

    #[test]
    fn shell_keywords_and_groups_are_judged_as_their_command() {
        let tree = Tree::new("feature");
        let scope = tree.scope();
        let bypass = Some("guard.hook_bypass");
        for line in [
            "{ git commit --no-verify; }",
            "if true; then git commit --no-verify; fi",
            "if git commit --no-verify; then :; fi",
            "if false; then :; elif true; then git commit -n; fi",
            "if false; then :; else git commit -n; fi",
            "for x in a; do git commit --no-verify; done",
            "while true; do git commit --no-verify; done",
            "while git commit -n; do :; done",
            "until false; do git commit --no-verify; done",
            "! git commit --no-verify",
            "f() { git commit --no-verify; }",
            "( git commit --no-verify )",
            "if true\nthen\n  git commit -n\nfi",
        ] {
            assert_eq!(shell_rule(line, &scope), bypass, "{line}");
        }
        for line in [
            "{ git commit -m x; }",
            "if true; then echo --no-verify; fi",
            "for git in commit; do :; done",
            "! true",
            "{",
        ] {
            assert_eq!(shell_rule(line, &scope), None, "{line}");
        }
    }

    #[test]
    fn a_hooks_path_override_is_a_hook_bypass() {
        let tree = Tree::new("feature");
        let scope = tree.scope();
        let bypass = Some("guard.hook_bypass");
        for line in [
            "git -c core.hooksPath=/dev/null commit -m x",
            "git -c core.hookspath=x merge y",
            "git -c CORE.HOOKSPATH= push origin feature",
            "git -C . -c core.hooksPath commit -m x",
        ] {
            assert_eq!(shell_rule(line, &scope), bypass, "{line}");
        }
        for line in [
            "git -c core.hooksPath=/dev/null status",
            "git -c core.editor=vi commit -m x",
            "git commit -m core.hooksPath=x",
        ] {
            assert_eq!(shell_rule(line, &scope), None, "{line}");
        }
    }

    #[test]
    fn unambiguous_abbreviations_of_long_options_are_judged_as_the_option() {
        let tree = Tree::new("feature");
        let scope = tree.scope();
        let bypass = Some("guard.hook_bypass");
        for line in [
            "git commit --no-veri -m x",
            "git commit --no-verif",
            "git merge --no-verif x",
            "git push --no-veri origin feature",
        ] {
            assert_eq!(shell_rule(line, &scope), bypass, "{line}");
        }
        assert_eq!(shell_rule("git commit --no-ver -m x", &scope), None);
        let push = Some("guard.protected_push");
        for line in [
            "git push --forc",
            "git push --for origin feature",
            "git push --force-with-lea=feature origin feature",
            "git push --force-w origin feature",
            "git push --force-if origin feature",
            "git push --mirr",
            "git push --del origin feature",
            "git push --pru origin",
            "git push --al",
            "git push --bra",
        ] {
            assert_eq!(shell_rule(line, &scope), push, "{line}");
        }
        assert_eq!(shell_rule("git push --fo origin feature", &scope), None);
        let dev = Tree::new("dev");
        let on_dev = dev.scope();
        assert_eq!(shell_rule("git push --ta", &on_dev), None);
        assert_eq!(shell_rule("git push --rep x origin", &on_dev), push);
        assert_eq!(
            shell_rule("git push --push-o ci.skip origin", &on_dev),
            push
        );
        assert_eq!(shell_rule("git push --rece x origin", &on_dev), push);
        assert_eq!(shell_rule("git push --ex x origin", &on_dev), push);
    }

    #[test]
    fn wrapper_options_that_take_a_value_skip_it() {
        let tree = Tree::new("feature");
        let scope = tree.scope();
        let push = Some("guard.protected_push");
        for line in [
            "sudo -u me git push -f",
            "sudo -Eu me git push -f",
            "sudo --user me git push -f",
            "sudo --user=me git push -f",
            "nice -n 5 git push -f",
            "nice -n5 git push -f",
            "nice --adjustment 5 git push -f",
            "nice -5 git push -f",
            "env -u X git push -f",
            "timeout 5 git push -f",
            "timeout -s KILL 5 git push -f",
            "timeout -k 1 --signal KILL 5 git push -f",
            "timeout --signal=KILL 5 git push -f",
            "stdbuf -o L git push -f",
            "time -f %e git push -f",
            "exec -a x git push -f",
            "xargs -n 1 git push -f",
            "xargs -I {} git push -f",
            "nohup nice -n 1 sudo -u me git push -f",
        ] {
            assert_eq!(shell_rule(line, &scope), push, "{line}");
        }
        assert_eq!(shell_rule("sudo -u git push -f", &scope), None);
    }

    #[test]
    fn a_line_the_lexer_cannot_finish_is_denied_as_unjudged() {
        let tree = Tree::new("feature");
        let scope = tree.scope();
        let unjudged = Some("guard.unjudged");
        for line in [
            "git commit --no-verify 'oops",
            "git commit --no-verify \"oops",
            "echo 'a b",
            "git commit -m \"open",
            "echo $(true",
            "echo `true",
            "echo \"$(echo \")\"",
            "sh -c 'echo \"a'",
            "eval \"echo 'a\"",
            "git push -f 'x",
        ] {
            assert_eq!(shell_rule(line, &scope), unjudged, "{line}");
        }
        for line in [
            "echo 'a b'",
            "echo a\\",
            "echo \"it's\"",
            "echo $(echo ')')",
            "cat <<EOF\nx",
        ] {
            assert_eq!(shell_rule(line, &scope), None, "{line}");
        }
        assert_eq!(judge("Bash", &json!({ "command": 7 }), &scope), None);
    }

    #[test]
    fn a_line_nested_past_the_depth_limit_is_denied_as_unjudged() {
        let tree = Tree::new("feature");
        let scope = tree.scope();
        let unjudged = Some("guard.unjudged");
        let shells = |depth: usize, line: &str| {
            (0..depth).fold(line.to_owned(), |inner, _| {
                format!("sh -c {}", super::shell_quote(&inner))
            })
        };
        assert_eq!(
            shell_rule(&shells(8, "git push -f"), &scope),
            Some("guard.protected_push")
        );
        assert_eq!(shell_rule(&shells(8, "true"), &scope), None);
        assert_eq!(shell_rule(&shells(9, "true"), &scope), unjudged);
        let evals = |depth: usize| format!("{}true", "eval ".repeat(depth));
        assert_eq!(shell_rule(&evals(8), &scope), None);
        assert_eq!(shell_rule(&evals(9), &scope), unjudged);
        let substitutions = |depth: usize| {
            (0..depth).fold("true".to_owned(), |inner, _| format!("echo $({inner})"))
        };
        assert_eq!(shell_rule(&substitutions(8), &scope), None);
        assert_eq!(shell_rule(&substitutions(9), &scope), unjudged);
    }
}
