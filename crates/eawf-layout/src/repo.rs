//! Repository identity: the main checkout that holds a repository's `.ea/`,
//! found from any directory of it, and the class of that `.ea/` tree.

use std::fmt;
use std::fs;
use std::path::{MAIN_SEPARATOR_STR, Path, PathBuf};
use std::process::Stdio;

use crate::Env;
use crate::process::command;

/// The variable that names the main checkout before the cwd is looked at.
const ROOT_VAR: &str = "EAWF_ROOT";

/// The variables that point git at a repository from outside its folders.
const GIT_PLACING_VARS: [&str; 2] = ["GIT_DIR", "GIT_WORK_TREE"];

/// The exit status `git` gives when the directory is in no repository.
const NOT_A_REPOSITORY: i32 = 128;

/// The words git reads as a true boolean.
const TRUE_WORDS: [&str; 4] = ["true", "yes", "on", "1"];

/// The layout generation of a main checkout's `.ea/` tree.
///
/// A tree that is none of these is refused as
/// [`DiscoverError::NotManaged`], so a found [`Repo`] always has one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// `.ea/state/` is a directory and `.ea/generations` does not exist.
    Managed,
    /// `.ea/generations` exists: an eawf 0.7 tree.
    Legacy07,
    /// `.ea/state.json` exists and `.ea/generations` does not: an eawf 0.6
    /// tree.
    Legacy06,
}

impl Class {
    /// Applies the managed test to the `.ea/` folder of `main_root`.
    ///
    /// The generations folder is tested first: an import in progress holds
    /// both `.ea/state/` and `.ea/generations/`, and stays a 0.7 tree until
    /// the importer removes the generations.
    fn of(main_root: &Path) -> Option<Self> {
        let ea = main_root.join(".ea");
        if ea.join("generations").exists() {
            Some(Self::Legacy07)
        } else if ea.join("state").is_dir() {
            Some(Self::Managed)
        } else if ea.join("state.json").exists() {
            Some(Self::Legacy06)
        } else {
            None
        }
    }
}

/// A repository found by [`Repo::discover`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    /// The main checkout, whose `.ea/` holds the repository's state; never
    /// a linked worktree.
    pub main_root: PathBuf,
    /// The class of `<main_root>/.ea/`.
    pub class: Class,
}

impl Repo {
    /// Finds the main checkout of the repository `cwd` lies in and classifies
    /// its `.ea/` tree.
    ///
    /// `EAWF_ROOT` in `env`, when set, names the main checkout and the cwd is
    /// not looked at. Otherwise one `git rev-parse` names the common git
    /// directory: one named `.git` sits in the main checkout, any other name
    /// (a submodule, a separate git directory) names it through
    /// `core.worktree`. Outside git the nearest folder at or above `cwd`
    /// holding `.ea/` is the main checkout. A linked worktree's own `.ea/` is
    /// never used.
    ///
    /// `cwd` is the absolute directory the caller runs in; `env` supplies
    /// `EAWF_ROOT`. Runs `git` at most once, and not at all when `EAWF_ROOT`
    /// is unset, the process has neither `GIT_DIR` nor `GIT_WORK_TREE` set
    /// and no folder at or above `cwd` holds `.git` or `.ea/` or is a git
    /// directory: such a cwd is outside git and holds no `.ea/` to find.
    ///
    /// # Errors
    ///
    /// Returns [`DiscoverError::LinkedWorktree`] when `EAWF_ROOT` lies in a
    /// linked worktree, [`DiscoverError::Bare`] for a repository with no main
    /// checkout, [`DiscoverError::NotManaged`] when the main checkout's
    /// `.ea/` is of no [`Class`] or absent, and [`DiscoverError::Git`] when
    /// `git` cannot be run or fails other than by finding no repository.
    pub fn discover(cwd: &Path, env: &Env) -> Result<Self, DiscoverError> {
        let main_root = match env.get(ROOT_VAR) {
            Some(root) => named_root(&cwd.join(root))?,
            None => found_root(cwd)?,
        };
        match Class::of(&main_root) {
            Some(class) => Ok(Self { main_root, class }),
            None => Err(DiscoverError::NotManaged { main_root }),
        }
    }

    /// Returns `path` without the Windows verbatim prefix:
    /// `\\?\C:\x` becomes `C:\x`, `\\?\UNC\server\share\x` becomes
    /// `\\server\share\x`, and any other path, a non-UTF-8 one included,
    /// is returned unchanged.
    ///
    /// `std::fs::canonicalize` gives the verbatim form on Windows, which git
    /// refuses as an argument and never prints, and which compares unequal
    /// to the plain form of the same folder. The text is matched on every
    /// OS, so the mapping holds wherever it is built.
    #[must_use]
    pub fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
        let Some(text) = path.to_str() else {
            return path;
        };
        if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        let drive = text.strip_prefix(r"\\?\").filter(|rest| {
            matches!(rest.as_bytes(), [letter, b':'] | [letter, b':', b'\\', ..]
                if letter.is_ascii_alphabetic())
        });
        match drive {
            Some(rest) => PathBuf::from(rest),
            None => path,
        }
    }
}

/// Why no managed main checkout was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoverError {
    /// `EAWF_ROOT` names a directory inside a linked worktree, whose `.ea/`
    /// is a frozen copy.
    LinkedWorktree {
        /// The directory `EAWF_ROOT` names.
        dir: PathBuf,
    },
    /// The repository is bare, or names no main checkout.
    Bare,
    /// The main checkout holds no `.ea/` of a known class.
    NotManaged {
        /// The main checkout, or the cwd when nothing at or above it holds
        /// `.ea/` outside git.
        main_root: PathBuf,
    },
    /// `git rev-parse` could not be run, failed, or printed something other
    /// than its three lines.
    Git {
        /// What went wrong, with git's own message where it gave one.
        detail: String,
    },
}

impl DiscoverError {
    /// Returns the status the process exits with: 1 for every variant, as
    /// each is a tree the operator pointed at or ran in.
    #[must_use]
    pub const fn exit(&self) -> u8 {
        1
    }
}

impl fmt::Display for DiscoverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LinkedWorktree { dir } => write!(
                f,
                "{} is a linked worktree; its .ea is never used. Unset it or point it at the main checkout",
                dir.display()
            ),
            Self::Bare => f.write_str("bare repository: pass -w <checkout> or set EAWF_ROOT"),
            Self::NotManaged { main_root } => {
                write!(f, "not an eawf repository: {}", main_root.display())
            }
            Self::Git { detail } => write!(f, "git rev-parse failed: {detail}"),
        }
    }
}

impl std::error::Error for DiscoverError {}

/// The three lines of `git rev-parse --is-bare-repository
/// --path-format=absolute --git-common-dir --git-dir`.
struct RevParse {
    bare: bool,
    common_dir: PathBuf,
    git_dir: PathBuf,
}

impl RevParse {
    /// A linked worktree has its own git directory under the common one.
    fn linked(&self) -> bool {
        self.common_dir != self.git_dir
    }
}

/// Runs the one `git rev-parse` of a discovery in `dir`; `None` when `dir`
/// lies in no repository.
fn rev_parse(dir: &Path) -> Result<Option<RevParse>, DiscoverError> {
    let output = command("git")
        .arg("-C")
        .arg(dir)
        .args([
            "rev-parse",
            "--is-bare-repository",
            "--path-format=absolute",
            "--git-common-dir",
            "--git-dir",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| DiscoverError::Git {
            detail: format!("cannot run git: {err}"),
        })?;
    if output.status.code() == Some(NOT_A_REPOSITORY) {
        return Ok(None);
    }
    if !output.status.success() {
        return Err(DiscoverError::Git {
            detail: format!(
                "{}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        });
    }
    let unexpected = || DiscoverError::Git {
        detail: format!(
            "unexpected output {:?}",
            String::from_utf8_lossy(&output.stdout)
        ),
    };
    let stdout = std::str::from_utf8(&output.stdout).map_err(|_| unexpected())?;
    let lines: Vec<&str> = stdout.lines().collect();
    let [bare, common_dir, git_dir] = lines.as_slice() else {
        return Err(unexpected());
    };
    Ok(Some(RevParse {
        bare: *bare == "true",
        common_dir: native_path(common_dir),
        git_dir: native_path(git_dir),
    }))
}

/// Rebuilds a path git printed or stored with the platform separator.
///
/// Git for Windows writes `/` (`C:/repo/main`); the path compares equal to
/// `C:\repo\main` but displays as printed, so a message would name the
/// folder unlike every other path. `/` cannot occur in a Windows file name,
/// so the replacement keeps the path; on Unix it changes nothing.
fn native_path(text: &str) -> PathBuf {
    PathBuf::from(text.replace('/', MAIN_SEPARATOR_STR))
}

/// Takes `EAWF_ROOT` as the main checkout unless it lies in a linked
/// worktree. A bare repository or a git-less folder is accepted: naming a
/// tree git cannot place is what the variable is for.
fn named_root(root: &Path) -> Result<PathBuf, DiscoverError> {
    match rev_parse(root)? {
        Some(probe) if probe.linked() => Err(DiscoverError::LinkedWorktree {
            dir: root.to_path_buf(),
        }),
        Some(_) | None => Ok(root.to_path_buf()),
    }
}

/// Finds the main checkout from the cwd through git, or by the upward walk
/// outside git.
fn found_root(cwd: &Path) -> Result<PathBuf, DiscoverError> {
    // The hook stands down in every unmanaged folder; skipping the git
    // process there keeps that within its startup budget.
    let probe = if git_may_place(cwd) {
        rev_parse(cwd)?
    } else {
        None
    };
    let Some(probe) = probe else {
        let holder = cwd.ancestors().find(|dir| dir.join(".ea").is_dir());
        return Ok(holder.unwrap_or(cwd).to_path_buf());
    };
    if probe.bare {
        return Err(DiscoverError::Bare);
    }
    let is_dot_git = probe
        .common_dir
        .file_name()
        .is_some_and(|name| name == ".git");
    // A main checkout's own rev-parse already reported bareness; only a
    // linked worktree can sit on a common directory configured bare.
    if is_dot_git && !probe.linked() {
        return Ok(main_of_dot_git(&probe.common_dir));
    }
    // A missing or unreadable config sets nothing, which refuses below as
    // bare for any name other than `.git`.
    let config = fs::read_to_string(probe.common_dir.join("config")).unwrap_or_default();
    let core = CoreConfig::parse(&config);
    if core.bare {
        return Err(DiscoverError::Bare);
    }
    if is_dot_git {
        return Ok(main_of_dot_git(&probe.common_dir));
    }
    let worktree = core.worktree.ok_or(DiscoverError::Bare)?;
    // core.worktree is relative to the git directory; resolve it so the
    // main root reads the same from every tree. A folder that no longer
    // exists stays as joined and is then refused as not managed.
    let joined = probe.common_dir.join(native_path(&worktree));
    Ok(fs::canonicalize(&joined).map_or(joined, Repo::without_verbatim_prefix))
}

/// Whether git could place `cwd` in a repository, or an `.ea/` lies above
/// it: a git variable is set, or a folder at or above `cwd` holds a `.git`
/// entry or an `.ea/` folder or is itself a git directory. The folders
/// are those of the resolved cwd, and a cwd that cannot be resolved asks
/// git.
fn git_may_place(cwd: &Path) -> bool {
    if GIT_PLACING_VARS.iter().any(|name| process_var_set(name)) {
        return true;
    }
    // Git walks up from the folder a symlinked cwd names, not from the
    // link; an `.ea/` above the link alone is still found by the walk
    // outside git.
    let Ok(resolved) = fs::canonicalize(cwd) else {
        return true;
    };
    resolved
        .ancestors()
        .any(|dir| dir.join(".git").exists() || dir.join(".ea").is_dir() || is_git_directory(dir))
}

/// Whether git takes `dir` itself as a git directory, as a bare repository
/// or a separate git directory: it holds a `HEAD` file and either a
/// `commondir` entry or `refs/` with `objects/`, for which a set
/// `GIT_OBJECT_DIRECTORY` stands in. Git also reads `HEAD`; a folder that
/// only looks like a git directory costs one git run, not a wrong answer.
fn is_git_directory(dir: &Path) -> bool {
    dir.join("HEAD").is_file()
        && (dir.join("commondir").exists()
            || dir.join("refs").is_dir()
                && (dir.join("objects").is_dir() || process_var_set("GIT_OBJECT_DIRECTORY")))
}

/// Whether the process environment sets `name` to a value that is not
/// empty; git inherits the process environment, not the Env of the
/// discovery.
fn process_var_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

/// The main checkout of a common directory named `.git` is its parent.
fn main_of_dot_git(common_dir: &Path) -> PathBuf {
    common_dir.parent().unwrap_or(common_dir).to_path_buf()
}

/// The two `core` keys of a git config file that place the main checkout.
#[derive(Debug, Default, PartialEq, Eq)]
struct CoreConfig {
    bare: bool,
    worktree: Option<String>,
}

impl CoreConfig {
    /// Reads `core.bare` and `core.worktree` from the text of a git config
    /// file; the last value of a key wins, as in git.
    ///
    /// Section and key names are matched case-insensitively. A key with no
    /// `=` is a true boolean. A value loses a trailing `#` or `;` comment
    /// outside double quotes, and its double quotes.
    fn parse(text: &str) -> Self {
        let mut core = Self::default();
        let mut in_core = false;
        for line in text.lines() {
            let line = line.trim();
            if let Some(header) = line.strip_prefix('[') {
                let name = header.split(']').next().unwrap_or_default();
                in_core = name.trim().eq_ignore_ascii_case("core");
                continue;
            }
            if !in_core {
                continue;
            }
            let (key, value) = match line.split_once('=') {
                Some((key, value)) => (key.trim(), Some(config_value(value))),
                None => (line, None),
            };
            if key.eq_ignore_ascii_case("bare") {
                core.bare = value.is_none_or(|value| {
                    TRUE_WORDS
                        .iter()
                        .any(|word| value.eq_ignore_ascii_case(word))
                });
            } else if key.eq_ignore_ascii_case("worktree") {
                core.worktree = value.filter(|value| !value.is_empty());
            }
        }
        core
    }
}

/// Strips a trailing comment and the double quotes from a config value.
fn config_value(raw: &str) -> String {
    let mut value = String::new();
    let mut quoted = false;
    for ch in raw.chars() {
        match ch {
            '"' => quoted = !quoted,
            '#' | ';' if !quoted => break,
            _ => value.push(ch),
        }
    }
    value.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{CoreConfig, Repo, native_path};

    #[test]
    fn without_verbatim_prefix_maps_drive_and_unc_and_keeps_every_other_path() {
        let table = [
            (r"\\?\C:\repo\main", r"C:\repo\main"),
            (r"\\?\d:\", r"d:\"),
            (r"\\?\C:", r"C:"),
            (r"\\?\UNC\server\share\main", r"\\server\share\main"),
            (r"C:\repo\main", r"C:\repo\main"),
            (r"\\server\share\main", r"\\server\share\main"),
            ("/tmp/eawf/main", "/tmp/eawf/main"),
            ("relative/main", "relative/main"),
            ("", ""),
            (r"\\?\", r"\\?\"),
            (r"\\?\C:main", r"\\?\C:main"),
            (r"\\?\1:\main", r"\\?\1:\main"),
            (r"\\?\Volume{0}\main", r"\\?\Volume{0}\main"),
            (r"\\.\C:\main", r"\\.\C:\main"),
        ];
        for (input, expected) in table {
            assert_eq!(
                Repo::without_verbatim_prefix(PathBuf::from(input)).to_str(),
                Some(expected),
                "{input}"
            );
        }
    }

    #[test]
    fn native_path_uses_the_platform_separator_and_keeps_unix_paths() {
        // (git text, Unix result, Windows result)
        let table = [
            ("/tmp/main/.git", "/tmp/main/.git", r"\tmp\main\.git"),
            ("C:/repo/.git", "C:/repo/.git", r"C:\repo\.git"),
            ("//host/share/a", "//host/share/a", r"\\host\share\a"),
            ("../../main", "../../main", r"..\..\main"),
            (r"C:\repo\main", r"C:\repo\main", r"C:\repo\main"),
            ("main", "main", "main"),
            ("", "", ""),
        ];
        for (text, unix, windows) in table {
            let expected = if cfg!(windows) { windows } else { unix };
            assert_eq!(native_path(text).to_str(), Some(expected), "{text}");
        }
    }

    #[test]
    fn core_config_reads_bare_and_worktree_from_the_core_section_only() {
        let core = CoreConfig::parse(
            "[remote \"origin\"]\n\tworktree = /elsewhere\n[Core]\n\tBare = yes\n\tworktree = \"../../a b\" ; moved\n",
        );
        assert_eq!(
            core,
            CoreConfig {
                bare: true,
                worktree: Some("../../a b".to_owned()),
            }
        );
    }

    #[test]
    fn core_config_key_without_a_value_is_true_and_the_last_value_wins() {
        assert!(CoreConfig::parse("[core]\n\tbare\n").bare);
        assert!(!CoreConfig::parse("[core]\n\tbare = true\n\tbare = false\n").bare);
    }

    #[test]
    fn core_config_of_empty_text_or_empty_worktree_sets_nothing() {
        assert_eq!(CoreConfig::parse(""), CoreConfig::default());
        assert_eq!(
            CoreConfig::parse("[core]\n\tworktree =\n"),
            CoreConfig::default()
        );
    }
}
