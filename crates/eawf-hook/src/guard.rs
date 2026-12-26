//! The guard: typed denies of the data-loss patterns in a managed
//! repository. Each refusal names its `guard.<pattern>` row of the closed
//! tier 1 rule table the hook shares with the jail, a reason and a remedy.
//!
//! The judge reads the tool call, the session's folders and a few small
//! files (`.git` markers, `HEAD`, the repository settings), so it needs
//! neither the hub nor a git process. A shell line is lexed here, quotes,
//! escapes, operators, redirections, heredoc bodies and command
//! substitutions included, far enough to find each simple command's
//! program and the files it writes or removes. A line that ends inside a
//! quote or a substitution, or nests too deep, cannot be judged and is
//! denied. Paths are judged by their spelling, so a Windows 8.3 short
//! name of a protected folder (`EA~1`) is not recognised.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use eawf_hook::rules::RuleId;
use eawf_layout::{Repo, UserRoots};
use serde_json::{Value, json};

use crate::catalogue::{self, Message};
use crate::health::Health;
use crate::payload::Payload;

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
    /// Returns the pattern's row of the shared rule table.
    #[must_use]
    pub const fn rule(self) -> RuleId {
        match self {
            Self::CanonicalStoreEdit => RuleId::GuardCanonicalStoreEdit,
            Self::OutOfRootWorktree => RuleId::GuardOutOfRootWorktree,
            Self::ForeignWorktreeMutation => RuleId::GuardForeignWorktreeMutation,
            Self::DriftedCommit => RuleId::GuardDriftedCommit,
            Self::HookBypass => RuleId::GuardHookBypass,
            Self::ProtectedPush => RuleId::GuardProtectedPush,
            Self::EawfConfigEdit => RuleId::GuardEawfConfigEdit,
            Self::Unjudged => RuleId::GuardUnjudged,
        }
    }

    /// Returns the rule id of the pattern's table row.
    #[must_use]
    pub const fn rule_id(self) -> &'static str {
        self.rule().row().id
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
            "tier": self.pattern.rule().row().tier.number(),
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
    pub cwd: NormalPath,
    /// The folder the session started in; a drifted commit leaves its work
    /// tree.
    pub anchor: NormalPath,
    /// The main checkout of the managed repository.
    pub main_root: NormalPath,
    /// The user's home folder, for `~`.
    pub home: Option<PathBuf>,
    /// The user configuration file.
    pub user_file: NormalPath,
    /// The hub home.
    pub hub_home: NormalPath,
    /// The integration branch and the release branch when set.
    pub branches: Vec<String>,
}

impl Scope {
    /// Returns the scope of a session in `repo` whose payload names
    /// `cwd`: the process folder when `cwd` is absent or no folder, the
    /// host's project folder as the anchor when it names one, else the
    /// current folder. Every path is read by the rules of the file system
    /// holding the main checkout.
    fn of_session(repo: &Repo, roots: &UserRoots, cwd: Option<&Path>) -> Self {
        let flavour = Flavour::of_host(&repo.main_root);
        let process_dir = std::env::current_dir().unwrap_or_default();
        let cwd = cwd
            .map(|cwd| process_dir.join(cwd))
            .filter(|cwd| cwd.is_dir())
            .unwrap_or(process_dir);
        let cwd = NormalPath::of_host(flavour, &cwd);
        let anchor = std::env::var_os(PROJECT_DIR_VAR)
            .map(PathBuf::from)
            .filter(|dir| dir.is_dir())
            .map_or_else(|| cwd.clone(), |dir| NormalPath::of_host(flavour, &dir));
        let as_given = |path: &Path| NormalPath::parse(flavour, &path.to_string_lossy());
        Self {
            cwd,
            anchor,
            main_root: NormalPath::of_host(flavour, &repo.main_root),
            home: std::env::home_dir(),
            user_file: as_given(&roots.config.join(USER_FILE)),
            hub_home: as_given(&roots.hub_home),
            branches: protected_branches(repo),
        }
    }

    /// The folders of the hub's state under the main checkout.
    fn store_roots(&self) -> [NormalPath; 2] {
        [Repo::SEAL_DIR_REL, Repo::RUNTIME_DIR_REL].map(|rel| self.main_root.join(rel))
    }

    /// The folder of the managed worktrees.
    fn worktrees_root(&self) -> NormalPath {
        self.main_root.join(Repo::WORKTREES_DIR_REL)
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
            write_refusal(&scope.cwd.join(raw), &format!("a {tool} of"), scope)
        }
        "apply_patch" => judge_patch(input, scope),
        "Bash" | "shell" | "exec_command" | "local_shell" => judge_shell(input, scope),
        _ => None,
    }
}

// ------------------------------------------------------------- paths

/// The rules a path is spelled by. The guard reads every path by the
/// host's rules, but by its own code rather than [`Path`]'s, so a Windows
/// judgement is reproducible on any host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavour {
    /// `/` separates names and starts the root; names keep their case.
    Posix {
        /// Whether the file system finds a name in any case, as the
        /// default APFS volume of macOS does: names then compare as
        /// Windows names do.
        caseless: bool,
    },
    /// `/` and `\` both separate names; a root is a drive `C:` or a share
    /// `\\server\share`, also behind a `\\?\` or `\\.\` prefix; a POSIX
    /// shell's drive spelling (`/c/x`, `/cygdrive/c/x`, the WSL `mnt` form)
    /// names that drive, as the host's Bash tool there is Git Bash; names
    /// compare without case and lose their trailing dots and spaces.
    Windows,
}

impl Flavour {
    /// The rules of the host the guard runs on, for the file system holding
    /// `dir`: under POSIX caseless when it finds `dir` spelled in another
    /// case.
    fn of_host(dir: &Path) -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Posix {
                caseless: ignores_case(dir),
            }
        }
    }

    /// Whether `a` and `b` name one file.
    fn same(self, a: &str, b: &str) -> bool {
        match self {
            Self::Posix { caseless: false } => a == b,
            Self::Posix { caseless: true } | Self::Windows => {
                a.chars().map(upper).eq(b.chars().map(upper))
            }
        }
    }

    /// Whether `c` separates names.
    const fn separates(self, c: char) -> bool {
        match self {
            Self::Posix { .. } => c == '/',
            Self::Windows => matches!(c, '/' | '\\'),
        }
    }

    /// `name` as the file system stores it: Windows reads `x:stream` and
    /// `x::$DATA` as streams of `x` and drops trailing dots and spaces, so
    /// `x.` names `x`; a name of nothing else stays whole.
    fn trimmed(self, name: &str) -> &str {
        match self {
            Self::Posix { .. } => name,
            Self::Windows => {
                let file = name.split_once(':').map_or(name, |(file, _)| file);
                Some(file.trim_end_matches(['.', ' ']))
                    .filter(|trimmed| !trimmed.is_empty())
                    .unwrap_or(name)
            }
        }
    }
}

/// `c` by its one-character upper case, as Windows compares names; a
/// character whose upper case is longer stays as it is.
fn upper(c: char) -> char {
    let mut cased = c.to_uppercase();
    match (cased.next(), cased.next()) {
        (Some(single), None) => single,
        _ => c,
    }
}

/// Whether the file system holding `dir` finds it under its name in
/// another case: both spellings exist and are one file. A `dir` with no
/// cased letter counts as found, which only ever widens what is refused.
#[cfg(unix)]
fn ignores_case(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let text = dir.to_string_lossy();
    let upper = text.to_uppercase();
    let other = if upper == text {
        text.to_lowercase()
    } else {
        upper
    };
    match (fs::metadata(dir), fs::metadata(other)) {
        (Ok(given), Ok(other)) => (given.dev(), given.ino()) == (other.dev(), other.ino()),
        _ => false,
    }
}

/// Windows names are read by their own rules, which compare without case,
/// so its file system is not asked.
#[cfg(not(unix))]
const fn ignores_case(_dir: &Path) -> bool {
    false
}

/// A path in the guard's normal form: a root and its names, with `.` and
/// `..` folded and every separator dropped, compared by its flavour's
/// rules.
#[derive(Debug, Clone)]
pub struct NormalPath {
    flavour: Flavour,
    /// `/` under POSIX; under Windows `C:`, `\\server\share`, or a device
    /// root such as `\\?\Volume{...}`; empty for a relative path.
    root: String,
    names: Vec<String>,
    /// Whether the names sit below the root at an unknown depth: `D:x`
    /// names `x` in drive `D:`'s current folder, which only the current
    /// drive's is known.
    floating: bool,
}

impl NormalPath {
    /// Reads `raw` by `flavour`'s rules; a relative `raw` stays relative.
    fn parse(flavour: Flavour, raw: &str) -> Self {
        Self {
            flavour,
            root: String::new(),
            names: Vec::new(),
            floating: false,
        }
        .join(raw)
    }

    /// Reads a path of the host by `flavour`, through its symlinks when it
    /// exists.
    fn of_host(flavour: Flavour, path: &Path) -> Self {
        Self::parse(flavour, &real(path).to_string_lossy())
    }

    /// Resolves `raw` against this folder as a shell would, without the
    /// disk.
    fn join(&self, raw: &str) -> Self {
        let mut path = self.clone();
        let rest = match self.flavour {
            Flavour::Posix { .. } => match raw.strip_prefix('/') {
                Some(rest) => {
                    path.set_root("/".to_owned(), false);
                    rest.to_owned()
                }
                None => raw.to_owned(),
            },
            Flavour::Windows => path.take_windows_root(raw),
        };
        for name in rest.split(|c| self.flavour.separates(c)) {
            match name {
                "" | "." => {}
                ".." => {
                    path.names.pop();
                }
                _ => path.names.push(self.flavour.trimmed(name).to_owned()),
            }
        }
        path
    }

    /// Moves this path to `root` with no names.
    fn set_root(&mut self, root: String, floating: bool) {
        self.root = root;
        self.names.clear();
        self.floating = floating;
    }

    /// Sets the root `raw` names, if any, and returns the rest of `raw`.
    fn take_windows_root(&mut self, raw: &str) -> String {
        let raw = posix_drive(raw).unwrap_or_else(|| raw.to_owned());
        let sep = |c: char| Flavour::Windows.separates(c);
        let mut chars = raw.chars();
        // `\\?\`, `\\.\` and the NT `\??\` prefix the object namespace.
        let prefixed = match (chars.next(), chars.next(), chars.next(), chars.next()) {
            (Some(a), Some(b), Some(c), Some(d))
                if sep(a)
                    && sep(d)
                    && ((sep(b) && matches!(c, '?' | '.')) || (b == '?' && c == '?')) =>
            {
                Some(chars.as_str().to_owned())
            }
            _ => None,
        };
        let raw = match prefixed {
            Some(rest) => {
                let drive =
                    matches!(rest.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic());
                let share = rest
                    .get(..3)
                    .filter(|unc| unc.eq_ignore_ascii_case("UNC"))
                    .and_then(|_| rest[3..].strip_prefix(sep));
                match share {
                    Some(share) => format!(r"\\{share}"),
                    None if drive => rest,
                    // A volume or device root, which is no drive.
                    None => {
                        let (device, names) = rest.split_once(sep).unwrap_or((rest.as_str(), ""));
                        self.set_root(format!(r"\\?\{device}"), false);
                        return names.to_owned();
                    }
                }
            }
            None => raw,
        };
        let rest = match raw.as_bytes() {
            [a, b, ..] if sep(char::from(*a)) && sep(char::from(*b)) => {
                let mut parts = raw[2..].splitn(3, sep);
                let server = parts.next().unwrap_or_default();
                let share = parts.next().unwrap_or_default();
                self.set_root(format!(r"\\{server}\{share}"), false);
                parts.next().unwrap_or_default()
            }
            [letter, b':', after @ ..] if letter.is_ascii_alphabetic() => {
                let drive = &raw[..2];
                let relative = !after.first().is_some_and(|c| sep(char::from(*c)));
                // `D:x` names `x` in the drive's current folder: this
                // folder on its own drive, an unknown one on another.
                if !(relative && self.flavour.same(&self.root, drive)) {
                    self.set_root(drive.to_owned(), relative);
                }
                &raw[2..]
            }
            [first, ..] if sep(char::from(*first)) => {
                self.set_root(self.root.clone(), false);
                &raw[1..]
            }
            _ => raw.as_str(),
        };
        rest.to_owned()
    }

    /// Whether this path is `base` or lies below it.
    fn starts_with(&self, base: &Self) -> bool {
        self.below(base).is_some()
    }

    /// How many of this path's names lie below `base`, or `None` when the
    /// path is neither `base` nor below it. A floating path may sit at any
    /// depth, so it lies below `base` wherever its first names continue
    /// `base`'s last ones, taking the placement that leaves the fewest
    /// names below but at least one when any does; a floating `base` lies
    /// wherever its names run inside this path, taking the deepest. A path
    /// on a volume root is placed as a floating one against a path on
    /// another root, as the volume may be mounted as any drive or in any
    /// folder.
    fn below(&self, base: &Self) -> Option<usize> {
        let same_root = self.flavour.same(&self.root, &base.root);
        if !(same_root || self.on_volume() || base.on_volume()) {
            return None;
        }
        let floats = |path: &Self| path.floating || (!same_root && path.on_volume());
        let same = |a: &[String], b: &[String]| {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| self.flavour.same(x, y))
        };
        let (names, base_names) = (self.names.as_slice(), base.names.as_slice());
        match (floats(self), floats(base)) {
            (true, false) if !base_names.is_empty() => (1..=names.len().min(base_names.len()))
                .filter(|&k| same(&names[..k], &base_names[base_names.len() - k..]))
                .map(|k| names.len() - k)
                .min_by_key(|&left| (left == 0, left)),
            (false, true) => (0..=names.len().checked_sub(base_names.len())?)
                .rev()
                .find(|&at| same(&names[at..at + base_names.len()], base_names))
                .map(|at| names.len() - at - base_names.len()),
            _ => (names.len() >= base_names.len() && same(&names[..base_names.len()], base_names))
                .then(|| names.len() - base_names.len()),
        }
    }

    /// Whether the root is a volume root `\\?\Volume{...}`.
    fn on_volume(&self) -> bool {
        self.flavour == Flavour::Windows
            && self
                .root
                .get(4..11)
                .is_some_and(|device| device.eq_ignore_ascii_case("Volume{"))
    }

    /// This path cut to its first `len` names.
    fn truncated(&self, len: usize) -> Self {
        let mut path = self.clone();
        path.names.truncate(len);
        path
    }

    /// The path as the host's file system names it.
    fn to_host(&self) -> PathBuf {
        PathBuf::from(self.to_string())
    }
}

impl PartialEq for NormalPath {
    /// Whether the paths can name one file: a floating path equals a fixed
    /// one that ends in its names.
    fn eq(&self, other: &Self) -> bool {
        if self.floating && !other.floating {
            other.below(self) == Some(0)
        } else {
            self.below(other) == Some(0)
        }
    }
}

impl Eq for NormalPath {}

impl std::fmt::Display for NormalPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let separator = match self.flavour {
            Flavour::Posix { .. } => "/",
            Flavour::Windows => "\\",
        };
        let names = self.names.join(separator);
        match self.flavour {
            Flavour::Windows if !self.root.is_empty() && !self.floating => {
                write!(f, "{}\\{names}", self.root)
            }
            Flavour::Posix { .. } | Flavour::Windows => write!(f, "{}{names}", self.root),
        }
    }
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
/// name holding `*`, `?` or `[`.
fn glob_base(path: &NormalPath) -> NormalPath {
    let fixed = path
        .names
        .iter()
        .take_while(|name| !name.contains(['*', '?', '[']))
        .count();
    path.truncated(fixed)
}

/// The names of `path` after its last `.ea` name, or `None` when it has
/// none.
fn after_ea(path: &NormalPath) -> Option<&[String]> {
    let ea = Repo::EA_DIR_REL.trim_end_matches('/');
    let last = path
        .names
        .iter()
        .rposition(|name| path.flavour.same(name, ea))?;
    Some(&path.names[last + 1..])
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

/// Whether `rest` and `tail` agree on every name both have.
fn agree(flavour: Flavour, rest: &[String], tail: &[&str]) -> bool {
    rest.iter()
        .zip(tail)
        .all(|(name, tail_name)| flavour.same(name, tail_name))
}

/// Whether `path` lies in a state folder of any repository's `.ea`.
fn in_store(path: &NormalPath) -> bool {
    after_ea(path).is_some_and(|rest| {
        store_tails()
            .iter()
            .any(|tail| rest.len() >= tail.len() && agree(path.flavour, rest, tail))
    })
}

/// Whether removing `path` takes state with it: it lies in a state
/// folder, is an `.ea` folder or a folder above a state folder in one, or
/// holds the managed repository's state folders.
fn holds_store(path: &NormalPath, scope: &Scope) -> bool {
    let above_tail = after_ea(path).is_some_and(|rest| {
        store_tails()
            .iter()
            .any(|tail| rest.len() < tail.len() && agree(path.flavour, rest, tail))
    });
    above_tail
        || in_store(path)
        || scope
            .store_roots()
            .iter()
            .any(|root| root.starts_with(path))
}

/// Whether a write to `path` changes the user file or the hub home.
fn is_config(path: &NormalPath, scope: &Scope) -> bool {
    *path == scope.user_file || path.starts_with(&scope.hub_home)
}

/// The managed worktree `path` lies in, if any.
fn managed_worktree(path: &NormalPath, scope: &Scope) -> Option<NormalPath> {
    let below = path
        .below(&scope.worktrees_root())
        .filter(|&below| below > 0)?;
    Some(path.truncated(path.names.len() - below + 1))
}

/// The refusal a write to `path` earns; `action` names the writer.
fn write_refusal(path: &NormalPath, action: &str, scope: &Scope) -> Option<Refusal> {
    let base = glob_base(path);
    if in_store(&base) {
        return Some(Refusal::store(action));
    }
    is_config(&base, scope).then(Refusal::config)
}

/// The refusal a removal or move of `path` earns: state, the user file or
/// hub home, or a whole managed worktree.
fn removal_refusal(path: &NormalPath, action: &str, scope: &Scope) -> Option<Refusal> {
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
fn work_tree(path: &NormalPath) -> Option<NormalPath> {
    (0..=path.names.len())
        .rev()
        .map(|len| path.truncated(len))
        .find(|dir| dir.to_host().join(".git").exists())
}

/// The branch checked out in the work tree holding `path`, read from its
/// `HEAD`; `None` for a detached head or an unreadable tree.
fn current_branch(path: &NormalPath) -> Option<String> {
    let tree = work_tree(path)?;
    let marker = tree.to_host().join(".git");
    let git_dir = if marker.is_dir() {
        marker
    } else {
        let text = fs::read_to_string(&marker).ok()?;
        tree.join(text.trim().strip_prefix("gitdir:")?.trim())
            .to_host()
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
        write_refusal(&scope.cwd.join(target.trim()), "a patch to", scope)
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
    cwd: NormalPath,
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

/// The reserved word that opens a function definition after which its
/// name follows.
const FUNCTION_KEYWORD: &str = "function";

/// A command prefix that runs the rest of the words after its own
/// options.
struct Wrapper {
    name: &'static str,
    /// The letters of its short options that take a value.
    short: &'static str,
    /// Its long options that take the next word as their value.
    long: &'static [&'static str],
    /// Its short and long option naming the folder the command runs in.
    chdir: Option<(&'static str, &'static str)>,
}

impl Wrapper {
    const fn new(name: &'static str, short: &'static str, long: &'static [&'static str]) -> Self {
        Self {
            name,
            short,
            long,
            chdir: None,
        }
    }

    /// This wrapper with `short` and `long` naming the folder its command
    /// runs in.
    const fn with_chdir(self, short: &'static str, long: &'static str) -> Self {
        Self {
            chdir: Some((short, long)),
            ..self
        }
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
    )
    .with_chdir("D", "--chdir"),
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

/// The options of `env` that take a value: its folder, its split
/// string, a variable to unset and the name to run the command under.
const ENV: Wrapper = Wrapper::new(
    "env",
    "CSua",
    &["--chdir", "--split-string", "--unset", "--argv0"],
);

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
/// besides `-c`, `--config-env`, `-C`, `--work-tree` and `--git-dir`.
const GIT_VALUED: [&str; 2] = ["--namespace", "--exec-path"];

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
        shell.cwd = scope.cwd.join(dir);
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
                let refusal = write_refusal(&shell.cwd.join(&target), "a redirect to", scope);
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
            "PWD" => Some(shell.cwd.to_string()),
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

/// The option of `wrapper` that `arg` names and that takes a value, with
/// that value: the rest of `arg` when it holds one, else the word at
/// `index`, which `index` then steps past. In a cluster of short options
/// the first that takes a value takes the rest of the cluster, or the
/// next word at its end. `None` when no option of `arg` takes a value.
fn valued_option<'a>(
    arg: &'a str,
    words: &'a [String],
    index: &mut usize,
    wrapper: &Wrapper,
) -> Option<(&'a str, Option<&'a str>)> {
    let (option, attached) = match arg.strip_prefix("--") {
        Some(_) => match arg.split_once('=') {
            Some((option, value)) => (option, Some(value)),
            None if wrapper.long.contains(&arg) => (arg, None),
            None => return None,
        },
        None => {
            let (at, option) = arg
                .get(1..)?
                .char_indices()
                .find(|(_, option)| wrapper.short.contains(*option))?;
            let end = 1 + at + option.len_utf8();
            let rest = &arg[end..];
            (
                &arg[1 + at..end],
                Some(rest).filter(|rest| !rest.is_empty()),
            )
        }
    };
    let value = attached.or_else(|| {
        *index += 1;
        words.get(*index - 1).map(String::as_str)
    });
    Some((option, value))
}

/// The index of the first word at or after `index` that is not an option
/// of `wrapper`, each option's separate value skipped, and the value of
/// the last option naming the folder the command runs in.
fn past_options<'a>(
    words: &'a [String],
    mut index: usize,
    wrapper: &Wrapper,
) -> (usize, Option<&'a str>) {
    let mut chdir = None;
    while let Some(arg) = words.get(index).filter(|arg| arg.starts_with('-')) {
        index += 1;
        let Some((option, value)) = valued_option(arg, words, &mut index, wrapper) else {
            continue;
        };
        if wrapper
            .chdir
            .is_some_and(|(short, long)| option == short || option == long)
        {
            chdir = value;
        }
    }
    (index, chdir)
}

/// A simple command with its prefixes dropped.
struct Unwrapped<'a> {
    /// The command and its arguments.
    command: &'a [String],
    /// The folders an `env -C` or a `sudo -D` runs the command in, the
    /// outermost first, each relative to the one before.
    chdirs: Vec<&'a str>,
    /// The string an `env -S` splits into words in front of `command`.
    split: Option<&'a str>,
}

/// Drops assignments, reserved words, a `function` name and the prefixes
/// that run the rest of the words; stops at an `env -S`, whose string
/// is read as words of its own.
fn unwrap(words: &[String]) -> Unwrapped<'_> {
    let mut chdirs = Vec::new();
    let mut index = 0;
    let rest = |index: usize| words.get(index..).unwrap_or_default();
    while let Some(word) = words.get(index) {
        let name = program_name(word);
        if is_assignment(word) || KEYWORDS.contains(&word.as_str()) {
            index += 1;
        } else if word == FUNCTION_KEYWORD {
            index += 2;
        } else if let Some(wrapper) = WRAPPERS.iter().find(|wrapper| wrapper.name == name) {
            let (next, chdir) = past_options(words, index + 1, wrapper);
            chdirs.extend(chdir);
            index = next;
        } else if name == ENV.name {
            index += 1;
            while let Some(arg) = words.get(index) {
                if !(arg.starts_with('-') || is_assignment(arg)) {
                    break;
                }
                index += 1;
                if !arg.starts_with('-') {
                    continue;
                }
                match valued_option(arg, words, &mut index, &ENV) {
                    Some(("S" | "--split-string", split)) => {
                        return Unwrapped {
                            command: rest(index),
                            chdirs,
                            split,
                        };
                    }
                    Some(("C" | "--chdir", dir)) => chdirs.extend(dir),
                    _ => {}
                }
            }
        } else if name == TIMEOUT.name {
            // The duration follows the options.
            index = past_options(words, index + 1, &TIMEOUT).0 + 1;
        } else {
            break;
        }
    }
    Unwrapped {
        command: rest(index),
        chdirs,
        split: None,
    }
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
    let Unwrapped {
        command,
        chdirs,
        split,
    } = unwrap(words);
    let mut moved;
    let shell = if chdirs.is_empty() {
        shell
    } else {
        // `env -C` and `sudo -D` move only the command they run.
        moved = Shell {
            cwd: chdirs
                .iter()
                .fold(shell.cwd.clone(), |cwd, dir| cwd.join(dir)),
            moved: true,
            vars: shell.vars.clone(),
        };
        &mut moved
    };
    if let Some(split) = split {
        // `env -S` reads the words of its string as its own arguments,
        // options included, in front of the words after it; what they run
        // moves nothing here.
        let after: Vec<String> = command.iter().map(|word| shell_quote(word)).collect();
        let line = format!("env {split} {}", after.join(" "));
        return judge_line(&line, &mut shell.clone(), scope, depth + 1);
    }
    let (program, args) = command.split_first()?;
    let name = program_name(program);
    match name {
        "cd" | "pushd" => {
            let target = args
                .iter()
                .find(|arg| !arg.starts_with('-'))
                .map(String::as_str)
                .or_else(|| scope.home.as_deref().and_then(Path::to_str));
            if let Some(target) = target {
                shell.cwd = shell.cwd.join(target);
            }
            shell.moved = true;
            None
        }
        "eval" => judge_line(&args.join(" "), shell, scope, depth + 1),
        _ if name == XARGS.name => {
            let start = past_options(args, 0, &XARGS).0.min(args.len());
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
        let refusal = removal_refusal(&shell.cwd.join(operand), action, scope);
        if refusal.is_some() {
            return refusal;
        }
    }
    let action = format!("{name} writing");
    written_files(name, args)
        .into_iter()
        .find_map(|target| write_refusal(&shell.cwd.join(target), &action, scope))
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

/// Judges one git invocation. A `core.hooksPath` setting by `-c` or
/// `--config-env` on a commit, merge or push skips the hooks.
fn judge_git(args: &[String], shell: &Shell, scope: &Scope) -> Option<Refusal> {
    let mut place = shell.cwd.clone();
    let mut explicit = shell.moved;
    let mut hooks_path = false;
    // Config keys ignore case; a `-c` key with no value sets it to true.
    let sets_hooks_path = |setting: &str| {
        let key = setting.split_once('=').map_or(setting, |(key, _)| key);
        key.eq_ignore_ascii_case(HOOKS_PATH_KEY)
    };
    let mut index = 0;
    while let Some(arg) = args.get(index).filter(|arg| arg.starts_with('-')) {
        index += 1;
        if matches!(arg.as_str(), "-c" | "--config-env") {
            hooks_path |= args
                .get(index)
                .is_some_and(|setting| sets_hooks_path(setting));
            index += 1;
        } else if let Some(setting) = arg.strip_prefix("--config-env=") {
            hooks_path |= sets_hooks_path(setting);
        } else if matches!(arg.as_str(), "-C" | "--work-tree") {
            if let Some(dir) = args.get(index) {
                place = place.join(dir);
            }
            explicit = true;
            index += 1;
        } else if let Some(dir) = arg.strip_prefix("--work-tree=") {
            place = place.join(dir);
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
    dir: &'a NormalPath,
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
fn push_refusal(args: &[String], place: &NormalPath, scope: &Scope) -> Option<Refusal> {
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
fn judge_git_worktree(args: &[String], place: &NormalPath, scope: &Scope) -> Option<Refusal> {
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
    let target = place.join(operands.first()?);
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
    place: &NormalPath,
    scope: &Scope,
) -> Option<Refusal> {
    let restores = subcommand == "restore" || args.iter().any(|arg| arg == "--");
    if matches!(subcommand, "checkout" | "restore") && restores {
        let paths = match args.iter().position(|arg| arg == "--") {
            Some(split) => args[split + 1..].iter().map(String::as_str).collect(),
            None => operands(args),
        };
        let refusal = paths.into_iter().find_map(|raw| {
            in_store(&glob_base(&place.join(raw)))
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
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    use eawf_hook::rules::RuleId;
    use eawf_layout::Repo;
    use serde_json::{Value, json};

    use super::{
        Flavour, NormalPath, PUSH_REMEDY, Pattern, Scope, Segment, Token, commit_bypass, expand,
        judge, lex, posix_drive, segments, toml_string, vcs_branches,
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
            let flavour = Flavour::of_host(&self.0);
            let at = |raw: &str| NormalPath::parse(flavour, raw);
            let root = NormalPath::of_host(flavour, &self.0);
            Scope {
                cwd: root.clone(),
                anchor: root.clone(),
                main_root: root,
                home: Some(PathBuf::from("/u")),
                user_file: at("/u/.config/eawf/dev/config.toml"),
                hub_home: at("/u/.local/state/eawf/dev"),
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

    /// `raw` joined to `base` by `flavour`'s rules, in normal form.
    fn normal(flavour: Flavour, base: &str, raw: &str) -> String {
        NormalPath::parse(flavour, base).join(raw).to_string()
    }

    /// A session standing in the main checkout `C:\Repo` of a Windows
    /// host, its user folders under `C:\Home\U`.
    fn windows_scope() -> Scope {
        let at = |raw: &str| NormalPath::parse(Flavour::Windows, raw);
        Scope {
            cwd: at(r"C:\Repo"),
            anchor: at(r"C:\Repo"),
            main_root: at(r"C:\Repo"),
            home: Some(PathBuf::from(r"C:\Home\U")),
            user_file: at(r"C:\Home\U\AppData\Roaming\eawf\dev\config.toml"),
            hub_home: at(r"C:\Home\U\AppData\Local\eawf\dev"),
            branches: vec!["dev".to_owned(), "main".to_owned()],
        }
    }

    /// The cases of `table` whose `raw`, joined to `base` by `flavour`,
    /// misses its normal form.
    fn misjoined(flavour: Flavour, base: &str, table: &[(&str, &str)]) -> Vec<String> {
        table
            .iter()
            .filter_map(|(raw, want)| {
                let got = normal(flavour, base, raw);
                (got != *want).then(|| format!("{raw}: {got}, want {want}"))
            })
            .collect()
    }

    #[test]
    fn join_folds_dots_and_keeps_absolute_posix_paths() {
        let table = [
            ("x/../y/./z", "/w/r/y/z"),
            ("/a/b", "/a/b"),
            ("/c/x", "/c/x"),
            (r"a\b", r"/w/r/a\b"),
            ("a//b/", "/w/r/a/b"),
            ("../../../..", "/"),
            ("", "/w/r"),
        ];
        let wrong = misjoined(Flavour::Posix { caseless: false }, "/w/r", &table);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn join_reads_every_windows_spelling_on_every_host() {
        let table = [
            ("x/../y/./z", r"C:\w\r\y\z"),
            (r"x\..\y\.\z", r"C:\w\r\y\z"),
            ("/a/b", r"A:\b"),
            ("/c/w/x", r"C:\w\x"),
            ("/cygdrive/d/x", r"D:\x"),
            (r"D:\x\", r"D:\x"),
            ("d:/x", r"d:\x"),
            ("C:x", r"C:\w\r\x"),
            ("c:x/../y", r"C:\w\r\y"),
            ("D:x", "D:x"),
            (r"\x", r"C:\x"),
            (r"\\?\C:\x", r"C:\x"),
            ("//?/C:/x", r"C:\x"),
            (r"\??\C:\x", r"C:\x"),
            (r"\\?\Volume{1}\x", r"\\?\Volume{1}\x"),
            (r"\\?\GLOBALROOT\Device\x", r"\\?\GLOBALROOT\Device\x"),
            (r"x\config.toml::$DATA", r"C:\w\r\x\config.toml"),
            (r"x\a:s\b.:s", r"C:\w\r\x\a\b"),
            (r"\\?\UNC\host\share\x", r"\\host\share\x"),
            (r"\\host\share\x\..\..", r"\\host\share\"),
            ("//host/share/x", r"\\host\share\x"),
            (r"..\..\..\..", r"C:\"),
            ("", r"C:\w\r"),
            (r"a.\b. ", r"C:\w\r\a\b"),
            ("...", r"C:\w\r\..."),
        ];
        let wrong = misjoined(Flavour::Windows, r"C:\w\r", &table);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn windows_paths_compare_without_case_and_posix_paths_with_it() {
        let windows = |raw: &str| NormalPath::parse(Flavour::Windows, raw);
        assert_eq!(windows(r"C:\Repo\x"), windows("c:/REPO/x/"));
        assert_eq!(windows(r"\\?\C:\Repo"), windows("/c/repo"));
        assert_eq!(windows(r"\\?\UNC\Host\Share\x"), windows("//host/share/X"));
        assert!(windows(r"C:\Repo\x\y").starts_with(&windows("c:/repo")));
        assert!(windows(r"C:\Repo").starts_with(&windows(r"C:\Repo")));
        assert!(!windows(r"C:\Repository").starts_with(&windows(r"C:\Repo")));
        assert!(!windows(r"D:\Repo\x").starts_with(&windows(r"C:\Repo")));
        assert!(!windows(r"C:\Repo").starts_with(&windows(r"C:\Repo\x")));
        assert_eq!(windows(r"C:\Repo\x::$DATA"), windows(r"C:\Repo\x"));
        let volume = windows(r"\\?\Volume{1}\a\b");
        assert!(volume.starts_with(&windows(r"C:\a")));
        assert!(volume.starts_with(&windows(r"D:\x\a")));
        assert!(!volume.starts_with(&windows(r"C:\b")));
        assert!(volume.starts_with(&windows(r"\\?\Volume{1}\a")));
        assert!(!volume.starts_with(&windows(r"\\?\Volume{1}\b")));
        assert!(windows(r"C:\x\a\b\c").starts_with(&volume));
        assert!(!windows(r"\\?\GLOBALROOT\a\b").starts_with(&windows(r"C:\a")));
        let floating = windows("D:b/c");
        assert!(floating.starts_with(&windows(r"D:\a\b")));
        assert!(!floating.starts_with(&windows(r"D:\a\c")));
        assert!(windows(r"D:\a\b\c\d").starts_with(&floating));
        assert!(!windows(r"D:\a\c\b").starts_with(&floating));
        assert_eq!(floating, windows(r"D:\a\b\c"));
        assert_ne!(floating, windows(r"D:\a\b\c\d"));
        assert!(!floating.starts_with(&windows(r"C:\a\b")));
        let posix = |raw: &str| NormalPath::parse(Flavour::Posix { caseless: false }, raw);
        assert_eq!(posix("/repo/x/"), posix("/repo//x"));
        assert_ne!(posix("/Repo"), posix("/repo"));
        assert!(posix("/repo/x").starts_with(&posix("/repo")));
        assert!(!posix("/repository").starts_with(&posix("/repo")));
        assert!(!posix(r"/repo\x").starts_with(&posix("/repo")));
    }

    #[test]
    fn windows_spellings_of_protected_paths_are_refused_on_every_host() {
        let scope = windows_scope();
        let store = Some("guard.canonical_store_edit");
        let config = Some("guard.eawf_config_edit");
        let foreign = Some("guard.foreign_worktree_mutation");
        let upper = ea("@").to_uppercase();
        let shouted = format!(r"C:\REPO\{upper}\STATE\x");
        let cases = [
            ("Write", r"C:\Repo\@\state\MLS-0001.json", store),
            ("Write", "c:/repo/@/local/runtime/log/state.jsonl", store),
            ("Write", "/c/Repo/@/state/x", store),
            ("Write", r"\\?\C:\Repo\@\state\x", store),
            ("Write", r"@\state\x", store),
            ("Write", r"\Repo\@\state\x", store),
            ("Write", &shouted, store),
            ("Write", r"C:\Repo\@.\state\x", store),
            (
                "Edit",
                r"C:\Home\U\AppData\Roaming\eawf\dev\config.toml",
                config,
            ),
            (
                "Edit",
                "/c/home/u/appdata/roaming/eawf/dev/CONFIG.TOML",
                config,
            ),
            (
                "Write",
                r"C:\Home\U\AppData\Local\eawf\dev\registry.json",
                config,
            ),
            ("Write", r"C:\Repo\@\local\research\x.md", None),
            (
                "Write",
                r"C:\Home\U\AppData\Roaming\eawf\dev\rules.yaml",
                None,
            ),
            ("Bash", r"echo x > 'C:\Repo\@\state\x'", store),
            ("Bash", "echo x >> /c/repo/@/state/decisions.jsonl", store),
            (
                "Bash",
                r"cd /c/repo/@ && echo x > 'local\runtime\owner.json'",
                store,
            ),
            ("Bash", r"rm -rf 'C:\Repo'", store),
            (
                "Bash",
                "echo a=1 >> ~/AppData/Roaming/eawf/dev/config.toml",
                config,
            ),
            ("Bash", "rm -rf /c/home/u/appdata/local/eawf", config),
            ("Bash", r"rm -rf 'C:\Repo\@\worktrees\x'", foreign),
            ("Bash", "git worktree remove c:/repo/@/worktrees/x", foreign),
            ("Bash", r"rm -rf 'C:\Repo\@\worktrees\x\target'", None),
            ("Bash", r"echo x > 'D:\Other\notes.md'", None),
            ("Bash", "rm -rf C:@/worktrees/x", foreign),
            ("Bash", "echo x > C:@/state/x", store),
            (
                "Write",
                r"C:\Home\U\AppData\Roaming\eawf\dev\config.toml::$DATA",
                config,
            ),
            ("Write", r"C:\Repo\@::$INDEX_ALLOCATION\state\x", store),
            ("Bash", r"rm -rf 'C:\Repo\@::$INDEX_ALLOCATION'", store),
            ("Write", r"C:\Repo\@\state:x", store),
            ("Write", r"\\?\Volume{1}\Repo\@\local\research\x.md", None),
        ];
        let wrong = misjudged(&scope, &cases);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn drive_relative_paths_on_another_drive_match_where_their_names_can_overlap() {
        let mut scope = windows_scope();
        scope.cwd = NormalPath::parse(Flavour::Windows, r"D:\Work");
        scope.anchor = scope.cwd.clone();
        let store = Some("guard.canonical_store_edit");
        let config = Some("guard.eawf_config_edit");
        let foreign = Some("guard.foreign_worktree_mutation");
        let cases = [
            ("Bash", "rm -rf C:@/worktrees/x", foreign),
            ("Bash", "git worktree remove C:@/worktrees/x", foreign),
            ("Bash", "rm -rf C:Repo", store),
            ("Bash", r"echo x > 'C:@\state\x'", store),
            ("Bash", r"echo a=1 >> 'C:eawf\dev\config.toml'", config),
            (
                "Bash",
                r"echo x > 'C:AppData\Local\eawf\dev\registry.json'",
                config,
            ),
            ("Bash", "rm -rf C:x", None),
            ("Bash", "echo x > C:notes.md", None),
            ("Bash", "rm -rf C:@/worktrees/x/target", None),
            ("Bash", "echo x > D:@/worktrees/x", None),
        ];
        let wrong = misjudged(&scope, &cases);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The cases of `cases`, each a tool, its path or command line and the
    /// rule it should earn, that `scope` judges otherwise.
    fn misjudged(scope: &Scope, cases: &[(&str, &str, Option<&str>)]) -> Vec<String> {
        cases
            .iter()
            .filter_map(|(tool, text, want)| {
                let input = if *tool == "Bash" {
                    bash(text)
                } else {
                    json!({ "file_path": ea(text), "content": "" })
                };
                let got = judge(tool, &input, scope).map(|refusal| refusal.pattern.rule_id());
                (got != *want).then(|| format!("{tool} {text}: {got:?}, want {want:?}"))
            })
            .collect()
    }

    #[test]
    fn expand_fills_home_pwd_and_known_variables_only() {
        let tree = Tree::new("dev");
        let scope = tree.scope();
        let mut shell = super::Shell {
            cwd: NormalPath::parse(Flavour::Posix { caseless: false }, "/w"),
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
        // Quoted, as a Windows path holds backslashes.
        let inside = scope.main_root.join(&ea("@/worktrees/x"));
        let outside = format!("git -C '{inside}' reset --hard");
        assert_eq!(shell_rule(&outside, &scope), foreign);
        let mut session = tree.scope();
        session.cwd.clone_from(&inside);
        assert_eq!(shell_rule("git reset --hard", &session), None);
        assert_eq!(
            shell_rule(&format!("git -C '{inside}' status"), &scope),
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
    fn protected_push_refusals_carry_the_id_and_tier_of_their_table_row() {
        let tree = Tree::new("feature");
        let scope = tree.scope();
        let row = RuleId::GuardProtectedPush.row();
        for (line, reason) in [
            ("git push --force", "a force push is refused"),
            (
                "git push origin :feature",
                "a push that deletes a remote branch is refused",
            ),
            (
                "git push origin HEAD:dev",
                "a push to the protected branch dev is refused",
            ),
        ] {
            let refusal = judge("Bash", &bash(line), &scope).unwrap();
            assert_eq!(
                refusal.to_value(),
                json!({
                    "denied": true,
                    "rule_id": row.id,
                    "tier": row.tier.number(),
                    "reason": reason,
                    "remedy": PUSH_REMEDY,
                }),
                "{line}"
            );
        }
        assert_eq!(row.id, "guard.protected_push");
    }

    #[test]
    fn protected_push_and_every_other_pattern_map_to_distinct_guard_rows() {
        let patterns = [
            Pattern::CanonicalStoreEdit,
            Pattern::OutOfRootWorktree,
            Pattern::ForeignWorktreeMutation,
            Pattern::DriftedCommit,
            Pattern::HookBypass,
            Pattern::ProtectedPush,
            Pattern::EawfConfigEdit,
            Pattern::Unjudged,
        ];
        let mut ids: Vec<&str> = patterns
            .iter()
            .map(|pattern| pattern.rule().row().id)
            .collect();
        assert!(ids.iter().all(|id| id.starts_with("guard.")), "{ids:?}");
        assert!(
            patterns
                .iter()
                .all(|pattern| pattern.rule_id() == pattern.rule().row().id)
        );
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), patterns.len());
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
        let there = other.scope().cwd;
        scope.cwd.clone_from(&there);
        let drifted = Some("guard.drifted_commit");
        assert_eq!(shell_rule("git commit -m x", &scope), drifted);
        assert_eq!(shell_rule("git push origin feature", &scope), drifted);
        // Quoted, as a Windows path holds backslashes.
        let named = format!("git -C '{there}' commit -m x");
        assert_eq!(shell_rule(&named, &scope), None);
        let moved = format!("cd '{there}' && git commit -m x");
        assert_eq!(shell_rule(&moved, &scope), None);
        let workdir = json!({ "command": "git commit -m x", "workdir": there.to_string() });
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

    #[test]
    fn a_config_env_hooks_path_override_is_a_hook_bypass() {
        let tree = Tree::new("feature");
        let scope = tree.scope();
        let bypass = Some("guard.hook_bypass");
        for line in [
            "git --config-env core.hooksPath=HOOKS commit -m x",
            "git --config-env=core.hooksPath=HOOKS commit -m x",
            "git --config-env CORE.HOOKSPATH=X merge y",
            "git -C . --config-env=core.hookspath=X push origin feature",
        ] {
            assert_eq!(shell_rule(line, &scope), bypass, "{line}");
        }
        for line in [
            "git --config-env core.editor=E commit -m x",
            "git --config-env=core.hooksPath=X status",
            "git --config-env core.hooksPath=X log",
        ] {
            assert_eq!(shell_rule(line, &scope), None, "{line}");
        }
    }

    #[test]
    fn env_split_string_is_judged_as_the_words_it_splits_into() {
        let tree = Tree::new("feature");
        let scope = tree.scope();
        let bypass = Some("guard.hook_bypass");
        for line in [
            "env -S 'git commit --no-verify -m x'",
            "env -S'git commit -n'",
            "env --split-string='git commit -n'",
            "env --split-string 'git commit -n'",
            "env -i -S 'A=1 git' commit --no-verify",
            "env -S 'env -S \"git commit -n\"'",
            "env -iS 'git commit --no-verify'",
            "env -vS 'git commit -n'",
            "env -iS'git commit -n'",
            "env -0ivS 'git commit -n'",
            "env -i -vS 'A=1 git' commit --no-verify",
        ] {
            assert_eq!(shell_rule(line, &scope), bypass, "{line}");
        }
        assert_eq!(
            shell_rule("env -S '-C @ rm -rf state'", &scope),
            Some("guard.canonical_store_edit")
        );
        assert_eq!(
            shell_rule("env -iC @ rm -rf state", &scope),
            Some("guard.canonical_store_edit")
        );
        assert_eq!(shell_rule("env -iS 'git commit -m x'", &scope), None);
        assert_eq!(shell_rule("env -S 'git commit -m x'", &scope), None);
        assert_eq!(shell_rule("env -S 'echo --no-verify'", &scope), None);
    }

    #[test]
    fn sudo_chdir_moves_the_command_it_runs() {
        let tree = Tree::new("feature");
        let scope = tree.scope();
        let foreign = Some("guard.foreign_worktree_mutation");
        for line in [
            "sudo -D @/worktrees rm -rf x",
            "sudo -D@/worktrees rm -rf x",
            "sudo --chdir @/worktrees rm -rf x",
            "sudo --chdir=@/worktrees rm -rf x",
            "sudo -u me -D @/worktrees rm -rf x",
            "sudo -ED @/worktrees rm -rf x",
            "env -C @ sudo -D worktrees rm -rf x",
            "sudo -D @ sudo --chdir worktrees rm -rf x",
        ] {
            assert_eq!(shell_rule(line, &scope), foreign, "{line}");
        }
        assert_eq!(
            shell_rule("sudo -D @ rm -rf state", &scope),
            Some("guard.canonical_store_edit")
        );
        assert_eq!(
            shell_rule("sudo -D @/worktrees rm -rf x/target", &scope),
            None
        );
        assert_eq!(shell_rule("sudo -D /elsewhere rm -rf x", &scope), None);
    }

    #[test]
    fn sudo_chdir_names_the_folder_of_a_commit() {
        let home = Tree::new("dev");
        let other = Tree::new("feature");
        let mut scope = home.scope();
        let there = other.scope().cwd;
        scope.cwd.clone_from(&there);
        let named = format!("sudo -D '{}' git commit -m x", home.scope().cwd);
        assert_eq!(shell_rule(&named, &scope), None);
        assert_eq!(
            shell_rule("sudo git commit -m x", &scope),
            Some("guard.drifted_commit")
        );
    }

    #[test]
    fn a_function_keyword_body_is_judged_as_its_commands() {
        let tree = Tree::new("feature");
        let scope = tree.scope();
        let bypass = Some("guard.hook_bypass");
        for line in [
            "function f { git commit --no-verify; }",
            "function f() { git commit -n; }",
            "function f\n{\n  git commit -n\n}",
            "function f { true; git push --no-verify origin feature; }",
        ] {
            assert_eq!(shell_rule(line, &scope), bypass, "{line}");
        }
        for line in ["function f { git commit -m x; }", "echo function"] {
            assert_eq!(shell_rule(line, &scope), None, "{line}");
        }
    }

    #[test]
    fn windows_volume_roots_may_name_the_worktrees_root() {
        let scope = windows_scope();
        let store = Some("guard.canonical_store_edit");
        let foreign = Some("guard.foreign_worktree_mutation");
        let cases = [
            (
                "Bash",
                r"rm -rf '\\?\Volume{1}\Repo\@\worktrees\x'",
                foreign,
            ),
            (
                "Bash",
                r"rm -rf '\\?\volume{1}\repo\@\WORKTREES\x'",
                foreign,
            ),
            (
                "Bash",
                r"rm -rf '//?/Volume{1}/Repo/@/worktrees/x'",
                foreign,
            ),
            ("Bash", r"rm -rf '\\?\Volume{1}\Repo\@\worktrees'", foreign),
            (
                "Bash",
                r"git worktree remove '\\?\Volume{1}\Repo\@\worktrees\x'",
                foreign,
            ),
            // A volume mounted on the main checkout's folder.
            ("Bash", r"rm -rf '\\?\Volume{1}\@\worktrees\x'", foreign),
            ("Bash", r"rm -rf '\\?\Volume{1}\Repo'", store),
            (
                "Bash",
                r"rm -rf '\\?\Volume{1}\Repo\@\worktrees\x\target'",
                None,
            ),
            ("Bash", r"rm -rf '\\?\Volume{1}\Other\x'", None),
            ("Write", r"\\?\Volume{1}\Repo\@\local\research\x.md", None),
        ];
        let wrong = misjudged(&scope, &cases);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The scope of a session in the main checkout `root` of a POSIX host
    /// whose file system compares names without case when `caseless`.
    fn posix_scope(root: &str, caseless: bool) -> Scope {
        let at = |raw: &str| NormalPath::parse(Flavour::Posix { caseless }, raw);
        Scope {
            cwd: at(root),
            anchor: at(root),
            main_root: at(root),
            home: Some(PathBuf::from("/u")),
            user_file: at("/u/.config/eawf/dev/config.toml"),
            hub_home: at("/u/.local/state/eawf/dev"),
            branches: vec!["dev".to_owned(), "main".to_owned()],
        }
    }

    #[test]
    fn a_case_variant_of_a_protected_path_matches_where_the_file_system_ignores_case() {
        let store = "guard.canonical_store_edit";
        let config = "guard.eawf_config_edit";
        let foreign = "guard.foreign_worktree_mutation";
        let upper = ea("@").to_uppercase();
        let cases = [
            ("Write", format!("/W/Repo/{upper}/STATE/x"), store),
            ("Write", ea("/w/repo/@/Local/Runtime/x"), store),
            ("Bash", ea("rm -rf /W/REPO/@/Worktrees/x"), foreign),
            ("Bash", ea("rm -rf /w/repo/@/WORKTREES"), foreign),
            (
                "Bash",
                "echo a=1 >> /U/.CONFIG/eawf/DEV/Config.toml".to_owned(),
                config,
            ),
            (
                "Bash",
                "touch /u/.Local/State/EAWF/dev/registry.json".to_owned(),
                config,
            ),
            ("Bash", "rm -rf /U/.local".to_owned(), config),
        ];
        for caseless in [true, false] {
            let scope = posix_scope("/W/Repo", caseless);
            let table: Vec<(&str, &str, Option<&str>)> = cases
                .iter()
                .map(|(tool, text, rule)| (*tool, text.as_str(), caseless.then_some(*rule)))
                .collect();
            let wrong = misjudged(&scope, &table);
            assert!(wrong.is_empty(), "caseless {caseless}: {wrong:#?}");
        }
        let caseless = |raw: &str| NormalPath::parse(Flavour::Posix { caseless: true }, raw);
        assert_eq!(caseless("/Repo/X"), caseless("/repo/x"));
        assert!(caseless("/REPO/x/y").starts_with(&caseless("/repo")));
        assert!(!caseless("/repository").starts_with(&caseless("/REPO")));
        assert!(!caseless(r"/repo\x").starts_with(&caseless("/repo")));
    }

    #[cfg(unix)]
    #[test]
    fn the_host_flavour_follows_the_case_rule_of_the_file_system() {
        let tree = Tree::new("dev");
        let folder = tree.0.join("Probe");
        fs::create_dir(&folder).unwrap();
        let ignores_case = fs::metadata(tree.0.join("PROBE")).is_ok();
        let expected = Flavour::Posix {
            caseless: cfg!(target_os = "macos") && ignores_case,
        };
        assert_eq!(Flavour::of_host(&folder), expected);
    }

    #[test]
    fn a_drive_relative_path_joins_the_current_folder_only_on_the_current_drive() {
        let from_drive = [
            ("C:x", r"C:\w\r\x"),
            ("c:x", r"C:\w\r\x"),
            ("C:", r"C:\w\r"),
            ("C:..", r"C:\w"),
            ("D:x", "D:x"),
            ("d:x", "d:x"),
            (r"C:\x", r"C:\x"),
        ];
        let wrong = misjoined(Flavour::Windows, r"C:\w\r", &from_drive);
        assert!(wrong.is_empty(), "{wrong:#?}");
        let from_share = [("C:x", "C:x"), (r"\x", r"\\host\share\x")];
        let wrong = misjoined(Flavour::Windows, r"\\host\share\w", &from_share);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
}
