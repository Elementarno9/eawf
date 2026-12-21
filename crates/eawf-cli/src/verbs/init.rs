//! `eawf init`: create the project in this repository, or register a
//! managed clone, through the hub.

use std::io::{self, BufRead as _, IsTerminal as _, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use eawf_cli::decode::Answer;
use eawf_layout::{Class, DiscoverError, Env, Repo};
use eawf_model::error::ExitCode;
use eawf_model::repo_ops::{
    Classified, InitQuestion, InitWorkspace, RepoInitAnswer, RepoInitParams,
};
use serde::Serialize;

use super::Invocation;
use super::repo::{fallback, route_read};
use crate::cli::{print_envelope, print_text};
use crate::hub_call::{self, Hub, Retry, idempotency_key};
use crate::usage::{Failure, UsageError};

/// Arguments of `eawf init`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// Take every question's default without asking.
    #[arg(long)]
    pub yes: bool,

    /// Print the files and the registry change and write nothing; works
    /// without the hub.
    #[arg(long)]
    pub dry_run: bool,

    /// The idempotency key of a retried call.
    #[command(flatten)]
    pub retry: Retry,
}

/// The longest project code a folder name gives.
const DERIVED_CODE_MAX: usize = 16;

/// The files a new project gets besides the two committed `.ea/` files.
const GIT_FILES: [&str; 2] = [".gitignore", ".gitattributes"];

/// Runs `eawf init`: asks the hub for the questions and their defaults,
/// takes the defaults with `--yes` or asks each on the terminal, then has
/// the hub write, register and commit. With `--dry-run` it prints what
/// would change; when no hub can be reached, from the tree alone.
///
/// # Errors
///
/// Returns a usage error when stdin is not a terminal and `--yes` is not
/// given, or when the working directory or instance name is unusable;
/// [`Failure::Exit`] with exit 6 under `--no-input` without `--yes`, and
/// with the exit status of a refused or unanswered operation, such as 4
/// when no hub runs, which writes nothing; and a
/// defect when the outcome cannot be printed or the hub answers another
/// type.
pub fn handle(args: Args, invocation: &Invocation) -> Result<(), Failure> {
    let cwd = hub_call::repo_home(invocation)?;
    let request = RepoInitParams {
        idempotency_key: idempotency_key(invocation, args.retry.idempotency_key),
        cwd: cwd.clone(),
        code: None,
        name: None,
        profiles: Vec::new(),
        integration_branch: None,
        workspace: InitWorkspace::None,
        commit: false,
        plan_only: false,
        dry_run: args.dry_run,
    };
    if args.dry_run {
        // Any hub that cannot be reached or used leaves the preview the
        // tree alone gives.
        return match hub_call::try_connect(invocation)? {
            Ok(hub) => hub.finish("repo.init", &request, print_preview),
            Err(_) => local_preview(&cwd, invocation),
        };
    }
    let mut hub = Hub::connect(invocation)?;
    let plan_request = RepoInitParams {
        idempotency_key: idempotency_key(invocation, None),
        plan_only: true,
        ..request.clone()
    };
    let plan = hub.ask("repo.init", &plan_request)?;
    let Answer::RepoInit(plan) = plan else {
        return Err(Failure::Defect(format!(
            "repo.init answered another type: {plan:?}"
        )));
    };
    let mut request = request;
    if plan.classified == Classified::NotManaged {
        let branch = default_of(&plan.questions, "integration_branch").unwrap_or_default();
        request.commit = commit_default(&plan.entry.main_root, branch);
    }
    if !args.yes {
        if invocation.no_input {
            return Err(hub_call::refuse_exit(
                invocation,
                ExitCode::NeedsOperator,
                "eawf init needs answers and --no-input forbids prompting; pass --yes to take every default",
            ));
        }
        if !io::stdin().is_terminal() {
            return Err(UsageError {
                message: "eawf init asks its questions on a terminal, and stdin is not one"
                    .to_owned(),
                entity_ref: None,
                remediation: "pass --yes to take every default, or --dry-run to preview".to_owned(),
            }
            .into());
        }
        ask(&mut hub, &plan, &mut request, invocation)?;
    }
    hub.finish("repo.init", &request, print_init)
}

/// Returns the default the hub computed for the question `id`.
fn default_of<'a>(questions: &'a [InitQuestion], id: &str) -> Option<&'a str> {
    questions
        .iter()
        .find(|question| question.id == id)
        .map(|question| question.default.as_str())
}

/// Returns whether `eawf init` commits by default: it only stages when the
/// current branch is the integration branch and the repository has a
/// remote, so a shared branch never gets an unreviewed commit.
fn commit_default(main_root: &Path, integration_branch: &str) -> bool {
    let branch = git(main_root, &["symbolic-ref", "--quiet", "--short", "HEAD"]);
    let remote = git(main_root, &["remote"]).is_some_and(|remotes| !remotes.is_empty());
    !(remote && branch.as_deref() == Some(integration_branch))
}

/// Runs git in `dir` and returns its trimmed standard output, or `None`
/// when it cannot run or fails, as on a detached HEAD.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = eawf_layout::process::command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Asks each question of `plan` on the terminal, showing its default, and
/// writes the answers into `request`; a managed tree gets one question,
/// whether to register it. An empty answer takes the default.
///
/// # Errors
///
/// Returns a usage error when stdin cannot be read or the operator
/// declines the registration, and the failures of the `repo.list` read a
/// workspace answer needs.
fn ask(
    hub: &mut Hub<'_>,
    plan: &RepoInitAnswer,
    request: &mut RepoInitParams,
    invocation: &Invocation,
) -> Result<(), Failure> {
    if plan.classified == Classified::Managed {
        let question = format!(
            "register {} at {}",
            plan.entry.code,
            plan.entry.main_root.display()
        );
        if !yes(&prompt(&question, "yes")?) {
            return Err(UsageError {
                message: format!("{} was not registered", plan.entry.code),
                entity_ref: None,
                remediation: "run eawf init again when you want it registered".to_owned(),
            }
            .into());
        }
        return Ok(());
    }
    for question in &plan.questions {
        let default = if question.id == "commit" {
            request.commit.to_string()
        } else {
            question.default.clone()
        };
        let answer = prompt(&question.id, &default)?;
        match question.id.as_str() {
            "code" => request.code = Some(answer),
            "name" => request.name = Some(answer),
            "profiles" => {
                request.profiles = answer
                    .split(',')
                    .map(str::trim)
                    .filter(|profile| !profile.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
            "integration_branch" => request.integration_branch = Some(answer),
            "workspace" if answer != "none" => {
                request.workspace = workspace_choice(hub, answer, invocation)?;
            }
            "commit" => request.commit = yes(&answer),
            _ => {}
        }
    }
    Ok(())
}

/// Returns the workspace choice of the answer `key`: joining it when a
/// registered repository belongs to it, as a workspace always has a
/// member, else creating it.
fn workspace_choice(
    hub: &mut Hub<'_>,
    key: String,
    invocation: &Invocation,
) -> Result<InitWorkspace, Failure> {
    let listed = hub.ask(
        "projection.read",
        &route_read(invocation, "repo.list", None)?,
    )?;
    let Answer::Projection(listed) = listed else {
        return Err(Failure::Defect(format!(
            "repo.list answered no projection: {listed:?}"
        )));
    };
    let exists = listed
        .rows
        .iter()
        .any(|row| row.facts.get("workspace") == Some(&key));
    Ok(if exists {
        InitWorkspace::Join(key)
    } else {
        InitWorkspace::Create(key)
    })
}

/// Prints `question [default]: ` on stderr and returns the line read from
/// stdin, or `default` for an empty one.
fn prompt(question: &str, default: &str) -> Result<String, Failure> {
    let unreadable = |error: io::Error| UsageError {
        message: format!("cannot read the answer: {error}"),
        entity_ref: None,
        remediation: "pass --yes to take every default".to_owned(),
    };
    let mut stderr = io::stderr().lock();
    write!(stderr, "{question} [{default}]: ").map_err(unreadable)?;
    stderr.flush().map_err(unreadable)?;
    let mut line = String::new();
    io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(unreadable)?;
    let answer = line.trim();
    Ok(if answer.is_empty() {
        default.to_owned()
    } else {
        answer.to_owned()
    })
}

/// Whether `answer` reads as yes.
fn yes(answer: &str) -> bool {
    matches!(
        answer.to_ascii_lowercase().as_str(),
        "y" | "yes" | "true" | "commit"
    )
}

/// Prints what `repo.init` did.
fn print_init(answer: &Answer, out: &mut dyn Write) -> io::Result<()> {
    let Answer::RepoInit(init) = answer else {
        return fallback(answer, out);
    };
    let root = init.entry.main_root.display();
    if init.classified == Classified::Managed {
        return writeln!(out, "registered {} at {root}", init.entry.code);
    }
    writeln!(out, "initialised {} at {root}", init.entry.code)?;
    writeln!(out, "wrote: {}", init.files_written.join(", "))?;
    match &init.commit {
        Some(commit) => writeln!(out, "committed {commit}: {}", init.staged.join(", ")),
        None => writeln!(
            out,
            "staged: {}; commit them with git commit",
            init.staged.join(", ")
        ),
    }
}

/// Prints what `repo.init` would do.
fn print_preview(answer: &Answer, out: &mut dyn Write) -> io::Result<()> {
    let Answer::RepoInit(preview) = answer else {
        return fallback(answer, out);
    };
    if !preview.files_written.is_empty() {
        writeln!(out, "would write: {}", preview.files_written.join(", "))?;
    }
    writeln!(
        out,
        "would register {} at {}",
        preview.entry.code,
        preview.entry.main_root.display()
    )
}

/// What `eawf init --dry-run` finds from the tree alone when no hub
/// answers: the registry is not checked.
#[derive(Debug, Serialize)]
struct LocalPreview {
    /// The main checkout.
    main_root: PathBuf,
    /// The class of its `.ea/`: `NotManaged`, `Managed`, `Legacy07` or
    /// `Legacy06`.
    classified: &'static str,
    /// The files a new project would get, relative to the main checkout.
    files_written: Vec<String>,
    /// The project code a new project would get; `None` for a tree that
    /// has one already.
    code: Option<String>,
    /// Always false: without a hub the registry is not read.
    registry_checked: bool,
}

/// Prints the preview of `eawf init --dry-run` read from the tree at `cwd`
/// alone.
///
/// # Errors
///
/// Returns a usage error for a bare repository or one git cannot read,
/// and a defect when the JSON document does not serialize.
fn local_preview(cwd: &Path, invocation: &Invocation) -> Result<(), Failure> {
    let (main_root, class) = match Repo::discover(cwd, &Env::from_process()) {
        Ok(repo) => (repo.main_root, Some(repo.class)),
        Err(DiscoverError::NotManaged { main_root }) => (main_root, None),
        Err(error) => {
            return Err(UsageError {
                message: error.to_string(),
                entity_ref: None,
                remediation: "run eawf init in a checkout of a git repository".to_owned(),
            }
            .into());
        }
    };
    let preview = match class {
        None => {
            let repo = Repo {
                main_root: main_root.clone(),
                class: Class::Managed,
            };
            let mut files: Vec<String> = [repo.config(), repo.decisions()]
                .iter()
                .filter_map(|path| path.strip_prefix(&main_root).ok())
                .map(|path| {
                    path.components()
                        .map(|part| part.as_os_str().to_string_lossy())
                        .collect::<Vec<_>>()
                        .join("/")
                })
                .collect();
            files.extend(GIT_FILES.map(str::to_owned));
            let folder = main_root
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            LocalPreview {
                main_root,
                classified: "NotManaged",
                files_written: files,
                code: Some(derived_code(&folder)),
                registry_checked: false,
            }
        }
        Some(class) => LocalPreview {
            main_root,
            classified: match class {
                Class::Managed => "Managed",
                Class::Legacy07 => "Legacy07",
                Class::Legacy06 => "Legacy06",
            },
            files_written: Vec::new(),
            code: None,
            registry_checked: false,
        },
    };
    if invocation.json {
        return print_envelope(&invocation.verb, &preview);
    }
    let mut text = String::from("no hub answers: the registry is not checked\n");
    if !preview.files_written.is_empty() {
        text.push_str(&format!(
            "would write: {}\n",
            preview.files_written.join(", ")
        ));
    }
    text.push_str(&match &preview.code {
        Some(code) => format!("would register {code} at {}\n", preview.main_root.display()),
        None => format!(
            "{} is {}; nothing would be written\n",
            preview.main_root.display(),
            preview.classified
        ),
    });
    print_text(&text);
    Ok(())
}

/// Returns the project code a folder name gives, as the hub derives it:
/// upper-cased, every other character mapped to `-`, `P` put first when it
/// starts with a digit, cut at 16 characters.
fn derived_code(folder: &str) -> String {
    let mut code: String = folder
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '-'
            }
        })
        .collect();
    if code.starts_with(|c: char| c.is_ascii_digit()) {
        code.insert(0, 'P');
    }
    code.chars().take(DERIVED_CODE_MAX).collect()
}

#[cfg(test)]
mod tests {
    use super::{derived_code, yes};

    #[test]
    fn derived_code_matches_the_hubs_rule_for_empty_digit_and_long_names() {
        assert_eq!(derived_code(""), "");
        assert_eq!(derived_code("a"), "A");
        assert_eq!(derived_code("my repo.rs"), "MY-REPO-RS");
        assert_eq!(derived_code("9lives"), "P9LIVES");
        assert_eq!(derived_code("abcdefghijklmnop"), "ABCDEFGHIJKLMNOP");
        assert_eq!(derived_code("abcdefghijklmnopq"), "ABCDEFGHIJKLMNOP");
    }

    #[test]
    fn yes_reads_only_the_affirmative_words() {
        assert!(yes("Y") && yes("yes") && yes("true") && yes("commit"));
        assert!(!yes("") && !yes("n") && !yes("stage") && !yes("yess"));
    }
}
