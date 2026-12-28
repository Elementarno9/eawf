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

/// The built-in tools a reviewer Run's agent is given: they read files and
/// search, and none runs a command, writes a file, reaches the network or
/// starts another agent.
pub(crate) const READING_TOOLS: [&str; 3] = ["Glob", "Grep", "Read"];

/// The programs that take root.
const PRIVILEGE_TOOLS: [&str; 4] = ["sudo", "su", "doas", "pkexec"];

/// The programs that start containers or units outside the jail's tree.
const CONTAINER_TOOLS: [&str; 4] = ["docker", "podman", "nerdctl", "systemd-run"];

/// The programs whose `publish` reaches a registry.
const PACKAGE_TOOLS: [&str; 3] = ["cargo", "npm", "uv"];

/// The shells whose `-c` script is classed as the command it runs.
const SHELLS: [&str; 4] = ["bash", "dash", "sh", "zsh"];

/// The programs that run the command after their own options, each with the
/// options that take the next word as their value.
const WRAPPERS: [(&str, &[&str]); 4] = [
    ("command", &[]),
    ("env", &["-u", "--unset", "-C", "--chdir"]),
    ("exec", &["-a"]),
    ("nohup", &[]),
];

/// The git options before the subcommand that take the next word as their
/// value.
const GIT_VALUE_OPTIONS: [&str; 5] = ["-C", "-c", "--git-dir", "--work-tree", "--namespace"];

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
/// argument; a wrapper such as `env`, and a shell's `-c` script, is classed
/// as the command it runs.
fn classify_command(words: &[&str]) -> Option<Crossing> {
    let words = &words[words.iter().take_while(|word| is_assignment(word)).count()..];
    let (program, args) = words.split_first()?;
    let program = Path::new(program)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or(program);
    if let Some((_, valued)) = WRAPPERS.iter().find(|(name, _)| *name == program) {
        // `command -v` and `-V` name the program and do not run it.
        if program == "command"
            && args
                .first()
                .is_some_and(|arg| ["-v", "-V", "-pv", "-pV"].contains(arg))
        {
            return None;
        }
        return classify_command(after_options(args, valued));
    }
    if SHELLS.contains(&program) {
        return classify_command(shell_script(args));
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
    let (&subcommand, rest) = after_options(args, &GIT_VALUE_OPTIONS).split_first()?;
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

/// Returns `words` from the first that is no option; an option in `valued`
/// takes the next word with it.
fn after_options<'a, 'b>(words: &'a [&'b str], valued: &[&str]) -> &'a [&'b str] {
    let mut at = 0;
    while let Some(word) = words.get(at).filter(|word| word.starts_with('-')) {
        at += if valued.contains(word) { 2 } else { 1 };
    }
    words.get(at..).unwrap_or(&[])
}

/// Returns the words of the script a shell's arguments give with `-c`,
/// alone or among other flags as in `-lc`; none when they name no script.
fn shell_script<'a, 'b>(args: &'a [&'b str]) -> &'a [&'b str] {
    let mut at = 0;
    let mut script = false;
    while let Some(word) = args.get(at).filter(|word| word.starts_with('-')) {
        let flags = if word.starts_with("--") { "" } else { word };
        script |= flags.contains('c');
        // `-o` takes an option's name, as in `-euo pipefail`.
        at += if flags.ends_with('o') { 2 } else { 1 };
    }
    if script {
        args.get(at..).unwrap_or(&[])
    } else {
        &[]
    }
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

#[cfg(test)]
mod tests {
    use super::classify_shell;

    /// The class and target class of a push.
    const PUSH: Option<(&str, &str)> = Some(("git.publish", "git_remote"));

    /// Shell lines and the crossing each is judged under. The Claude
    /// worker's own classifier is held to the same table, in
    /// `worker/claude/test/judge.test.mjs`: change both together.
    const SHELL_LINES: [(&str, Option<(&str, &str)>); 51] = [
        ("git --no-pager push", PUSH),
        ("git -P push", PUSH),
        ("git --git-dir=.git push", PUSH),
        ("git -C sub push", PUSH),
        ("bash -c \"git push\"", PUSH),
        ("sh -lc 'git push origin main'", PUSH),
        ("env git push", PUSH),
        ("env -i A=1 git push", PUSH),
        ("command git push", PUSH),
        ("exec git push", PUSH),
        ("nohup git push", PUSH),
        (
            "git --git-dir .git --work-tree . --namespace n -c a=b push",
            PUSH,
        ),
        ("env -u HOME -C sub A=1 git push", PUSH),
        ("exec -a name git push", PUSH),
        ("command -p nohup env zsh -c 'cd sub && git push'", PUSH),
        ("env --chdir sub git push", PUSH),
        ("env --unset HOME git push", PUSH),
        ("bash -ec 'git push'", PUSH),
        ("bash -x -c 'git push'", PUSH),
        ("bash --login -c 'git push'", PUSH),
        ("bash -euo pipefail -c 'git push'", PUSH),
        ("bash -c -e 'git push'", PUSH),
        ("bash -co pipefail 'git push'", PUSH),
        ("env FOO=1 npm publish", Some(("git.publish", "registry"))),
        ("nohup sudo true", Some(("proc.privilege", "system"))),
        (
            "git --no-pager commit --no-verify -m x",
            Some(("guard.hook_bypass", "git_local")),
        ),
        (
            "git --no-pager stash push",
            Some(("git.write", "git_local")),
        ),
        ("git --no-pager log", None),
        ("git log --grep push", None),
        ("git -C push status", None),
        ("git --namespace push log", None),
        ("git", None),
        ("git -C", None),
        ("env FOO=1 cargo test", None),
        ("env", None),
        ("env -u", None),
        ("command -v git", None),
        ("command -v sudo", None),
        ("command -pv git", None),
        ("command -pv sudo", None),
        ("command -pV sudo", None),
        ("command -V sudo", None),
        ("bash -x git push", None),
        ("bash --norc git push", None),
        ("bash -o pipefail git push", None),
        ("bash -ec", None),
        ("bash -euo", None),
        ("bash -c", None),
        ("bash -c 'echo git push'", None),
        ("bash push.sh", None),
        ("echo git push", None),
    ];

    #[test]
    fn classify_shell_sends_every_push_form_to_the_judge() {
        for (line, expected) in SHELL_LINES {
            assert_eq!(
                classify_shell(line).map(|crossing| (crossing.class, crossing.target_class)),
                expected,
                "{line}"
            );
        }
    }
}
