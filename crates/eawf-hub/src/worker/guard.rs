//! Classing a worker's tool call for the hub's judge: the worker's table
//! of tool names, path classes and command families, the same for every
//! provider. A call the table keeps inside the Run is tier 0 and runs
//! unjudged; any other crosses under a row id of the shared rule table.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

/// A write outside the writable set.
pub(crate) const OUTSIDE_WRITE: Crossing = Crossing {
    class: "fs.outside_writable",
    target_class: "outside",
};

/// A request the table cannot class, which the hub refuses.
pub(crate) const UNJUDGED: Crossing = Crossing {
    class: "guard.unjudged",
    target_class: "none",
};

/// The programs that take root.
const PRIVILEGE_TOOLS: [&str; 4] = ["sudo", "su", "doas", "pkexec"];

/// The programs that start containers or units outside the jail's tree.
const CONTAINER_TOOLS: [&str; 4] = ["docker", "podman", "nerdctl", "systemd-run"];

/// The programs whose `publish` reaches a registry.
const PACKAGE_TOOLS: [&str; 3] = ["cargo", "npm", "uv"];

/// The shells a command line may be wrapped in, with `-c` or `-lc`.
const SHELLS: [&str; 4] = ["bash", "dash", "sh", "zsh"];

/// The git subcommands that write an object or a ref.
const GIT_WRITES: [&str; 10] = [
    "add",
    "am",
    "branch",
    "cherry-pick",
    "commit",
    "merge",
    "rebase",
    "revert",
    "stash",
    "tag",
];

/// The git subcommands whose hooks `--no-verify` skips.
const GIT_HOOKED: [&str; 3] = ["commit", "merge", "push"];

/// The class a call outside tier 0 is judged under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Crossing {
    /// The action class, a row id of the shared rule table.
    pub(crate) class: &'static str,
    /// The host class or path class the call targets.
    pub(crate) target_class: &'static str,
}

/// Classes a shell line by the first crossing among its simple commands.
/// The split is lexical, on `;`, `&`, `|` and line ends, with one quote
/// taken off each end of a word: a line the split misreads still runs
/// inside the jail, which holds the boundary.
///
/// Returns the crossing, or none for a line of tier 0 commands.
pub(crate) fn classify_shell(line: &str) -> Option<Crossing> {
    line.split([';', '&', '|', '\n']).find_map(|command| {
        let words: Vec<&str> = command
            .split_whitespace()
            .map(|word| {
                let word = word.strip_prefix(['"', '\'']).unwrap_or(word);
                word.strip_suffix(['"', '\'']).unwrap_or(word)
            })
            .collect();
        classify_command(&words)
    })
}

/// Classes one simple command, its words split, by its program and first
/// argument; a shell's `-c` script is classed as the command it runs.
fn classify_command(words: &[&str]) -> Option<Crossing> {
    let words = &words[words.iter().take_while(|word| is_assignment(word)).count()..];
    let (program, args) = words.split_first()?;
    let program = Path::new(program)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or(program);
    if SHELLS.contains(&program)
        && let Some((flag, script)) = args.split_first()
        && (*flag == "-c" || *flag == "-lc")
    {
        return classify_command(script);
    }
    if PRIVILEGE_TOOLS.contains(&program) {
        return Some(Crossing {
            class: "proc.privilege",
            target_class: "system",
        });
    }
    if CONTAINER_TOOLS.contains(&program) {
        return Some(Crossing {
            class: "proc.container",
            target_class: "system",
        });
    }
    if PACKAGE_TOOLS.contains(&program) && args.first() == Some(&"publish") {
        return Some(Crossing {
            class: "git.publish",
            target_class: "registry",
        });
    }
    if program != "git" {
        return None;
    }
    let mut at = 0;
    while args.get(at).is_some_and(|arg| *arg == "-C" || *arg == "-c") {
        at += 2;
    }
    let subcommand = args.get(at).copied().unwrap_or("");
    let rest = args.get(at + 1..).unwrap_or(&[]);
    let no_verify =
        rest.contains(&"--no-verify") || (subcommand == "commit" && rest.contains(&"-n"));
    if GIT_HOOKED.contains(&subcommand) && no_verify {
        return Some(Crossing {
            class: "guard.hook_bypass",
            target_class: "git_local",
        });
    }
    if subcommand == "push" {
        return Some(Crossing {
            class: "git.publish",
            target_class: "git_remote",
        });
    }
    // `git branch` alone, or with only listing flags, reads.
    if subcommand == "branch"
        && rest
            .iter()
            .all(|arg| arg.starts_with('-') && *arg != "-d" && *arg != "-D")
    {
        return None;
    }
    GIT_WRITES.contains(&subcommand).then_some(Crossing {
        class: "git.write",
        target_class: "git_local",
    })
}

/// Whether `word` is an environment assignment such as `NAME=value`.
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        name.chars()
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
            && name
                .chars()
                .all(|char| char.is_ascii_alphanumeric() || char == '_')
    })
}

/// Returns `path` with `.` dropped and each `..` taking off the component
/// before it, without reading the file system.
pub(crate) fn normal(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component);
                }
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                out.push(component);
            }
        }
    }
    out
}
