//! `eawf question reply` and `eawf question list` through the built binary:
//! an agent session is refused before anything is read, and a plain
//! terminal answers the login question of a running test hub.

use std::error::Error;
use std::path::Path;
use std::process::{Output, Stdio};

use eawf_layout::process::command;
use eawf_testkit::TestHome;
use serde_json::Value;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The variables that mark an agent session.
const SESSIONS: [&str; 2] = ["CLAUDECODE", "CODEX_THREAD_ID"];

/// Runs `eawf` with `args` in `dir` against `home`, in the agent session
/// `session` marks or in a plain terminal.
fn eawf(home: &TestHome, dir: &Path, args: &[&str], session: Option<&str>) -> TestResult<Output> {
    let mut command = command(env!("CARGO_BIN_EXE_eawf"));
    home.select(&mut command)
        .args(args)
        .current_dir(dir)
        .env_remove("EAWF_ROOT")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null());
    for variable in SESSIONS {
        command.env_remove(variable);
    }
    if let Some(variable) = session {
        command.env(variable, "1");
    }
    Ok(command.output()?)
}

/// The JSON document `output` holds.
fn document(output: &Output) -> TestResult<Value> {
    serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("{error}: {}", text(output)).into())
}

/// Both streams of `output`.
fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn question_reply_in_an_agent_session_exits_2_before_it_looks_for_a_hub() -> TestResult {
    let home = TestHome::new()?;
    let folder = tempfile::tempdir()?;
    let args = ["--json", "question", "reply", "ACT-0001", "--pick", "none"];
    for variable in SESSIONS {
        let output = eawf(&home, folder.path(), &args, Some(variable))?;
        assert_eq!(output.status.code(), Some(2), "{}", text(&output));
        let error = &document(&output)?["errors"][0];
        assert_eq!(error["code"], "operator_identity_refused");
        let said = error["message"].as_str().unwrap_or_default();
        assert!(said.contains(variable), "{said}");
        let fix = error["remediation"].as_str().unwrap_or_default();
        assert!(
            fix.contains("eawf question reply ACT-0001") && fix.contains("your own terminal"),
            "{fix}"
        );
        assert!(!fix.contains(['|', '<']), "{fix}");
    }
    Ok(())
}

#[test]
fn question_reply_needs_a_pick_and_a_valid_revision() -> TestResult {
    let home = TestHome::new()?;
    let folder = tempfile::tempdir()?;
    for (args, names) in [
        (&["question", "reply", "ACT-0001"][..], "--pick"),
        (
            &["question", "reply", "ACT-0001", "--note", "why"][..],
            "--pick",
        ),
        (
            &[
                "question", "reply", "ACT-0001", "--pick", "none", "--rev", "0",
            ][..],
            "--rev",
        ),
    ] {
        let output = eawf(&home, folder.path(), args, None)?;
        assert_eq!(output.status.code(), Some(1), "{args:?}: {}", text(&output));
        assert!(text(&output).contains(names), "{args:?}: {}", text(&output));
    }
    Ok(())
}

/// The replies to a running hub, whose test client is a Unix socket's.
#[cfg(unix)]
mod hub {
    use std::fs;
    use std::path::PathBuf;

    use eawf_layout::{Class, GITIGNORE_BLOCK, Instance, Repo};
    use eawf_model::question::login_question;
    use eawf_store::log::{Log, NewRecord};
    use eawf_store::record::{Body, QuestionSetOpened, RequestStamp, WriterInfo};
    use eawf_store::registry::{Registry, RepoEntry, repo_id};
    use eawf_testkit::Hub;
    use serde_json::json;
    use tempfile::TempDir;

    use super::{SESSIONS, TestHome, TestResult, command, document, eawf, text};

    /// The user file of the test's operator.
    const USER: &str = "schema_version = \"2.0\"\n\n[operator]\nprincipal = \"OP-0001\"\n";

    /// A hub with the login question open in one managed repository.
    struct Asked {
        hub: Hub,
        repo: PathBuf,
        _folder: TempDir,
    }

    impl Asked {
        fn new() -> TestResult<Self> {
            let folder = tempfile::tempdir()?;
            let main = fs::canonicalize(folder.path())?.join("main");
            fs::create_dir_all(&main)?;
            let init = command("git")
                .args(["init", "--quiet", "--initial-branch=main"])
                .arg(&main)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()?;
            assert!(init.success(), "git init failed");
            let repo = Repo {
                main_root: main.clone(),
                class: Class::Managed,
            };
            if let Some(records) = repo.decisions().parent() {
                fs::create_dir_all(records)?;
            }
            fs::write(repo.decisions(), "")?;
            fs::write(
                repo.config(),
                "schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n",
            )?;
            fs::write(main.join(".gitignore"), GITIGNORE_BLOCK)?;
            let common_dir = main.join(".git");
            let entry = RepoEntry {
                code: "ABC".parse()?,
                repo_id: repo_id(&common_dir)?,
                main_root: main.clone(),
                common_dir: Some(common_dir),
                workspace: None,
                registered_at: "2026-01-01T00:00:00Z".parse()?,
            };
            let home = TestHome::new()?;
            Registry {
                repos: [("ABC".to_owned(), entry)].into_iter().collect(),
                ..Registry::default()
            }
            .write(&home.roots().hub_home.join("registry.json"))?;
            fs::create_dir_all(&home.roots().config)?;
            fs::write(home.roots().config.join("config.toml"), USER)?;
            // Only the hub opens the login question, so its record is there
            // before the hub starts.
            let (set, question) = login_question("claude.ai").map_err(|error| error.message)?;
            let writer = WriterInfo {
                version: env!("CARGO_PKG_VERSION").parse()?,
                instance: Instance::parse("test-reply")?,
            };
            let mut log = Log::open(&repo, "ABC".parse()?, writer, |_| {})?;
            log.append(NewRecord {
                actor: "hub".to_owned(),
                body: Body::QuestionSet(Box::new(QuestionSetOpened {
                    request: RequestStamp::new("question.open", "open-1", &json!({}))?,
                    set,
                    questions: vec![question],
                })),
            })?;
            drop(log);
            Ok(Self {
                hub: home.spawn()?,
                repo: main,
                _folder: folder,
            })
        }

        /// Runs `eawf` in the repository from a plain terminal.
        fn run(&self, args: &[&str]) -> TestResult<std::process::Output> {
            eawf(self.hub.home(), &self.repo, args, None)
        }

        /// The operator's user file.
        fn user(&self) -> TestResult<String> {
            Ok(fs::read_to_string(
                self.hub.home().roots().config.join("config.toml"),
            )?)
        }
    }

    #[test]
    fn question_reply_from_a_plain_terminal_seals_the_answer_and_prints_it() -> TestResult {
        let asked = Asked::new()?;

        let list = asked.run(&["question", "list"])?;
        assert_eq!(list.status.code(), Some(0), "{}", text(&list));
        for part in [
            "ACT-0001",
            "Who pays for the Claude workers",
            "    eawf question reply ACT-0001 --pick subscription\n",
            "    eawf question reply ACT-0001 --pick api_key\n",
            "    eawf question reply ACT-0001 --pick none\n",
        ] {
            assert!(text(&list).contains(part), "{part}: {}", text(&list));
        }
        assert!(!text(&list).contains('|'), "{}", text(&list));
        let list = document(&asked.run(&["--json", "question", "list"])?)?;
        assert_eq!(list["result"]["sets"][0]["set"]["key"], "QSET-0001");
        assert_eq!(list["result"]["legacy"], json!([]));

        for variable in SESSIONS {
            let args = ["question", "reply", "ACT-0001", "--pick", "none"];
            let refused = eawf(asked.hub.home(), &asked.repo, &args, Some(variable))?;
            assert_eq!(refused.status.code(), Some(2), "{}", text(&refused));
        }
        assert_eq!(asked.user()?, USER);

        let reply = |args: &[&str]| {
            let mut words = vec!["question", "reply", "ACT-0001", "--idempotency-key", "k-1"];
            words.extend_from_slice(args);
            asked.run(&words)
        };
        let sealed = reply(&["--pick", "subscription"])?;
        assert_eq!(sealed.status.code(), Some(0), "{}", text(&sealed));
        for part in [
            "ACT-0001",
            "subscription",
            "OP-0001",
            "accounts.claude.auth",
            // The home holds no token, which the answer cannot make.
            "claude setup-token",
            "eawf setup --claude-token",
        ] {
            assert!(text(&sealed).contains(part), "{part}: {}", text(&sealed));
        }
        assert!(asked.user()?.contains("auth = \"subscription\""));

        let again = reply(&["--pick", "subscription"])?;
        assert_eq!(again.status.code(), Some(0), "{}", text(&again));
        assert!(text(&again).contains("(replayed)"), "{}", text(&again));

        let list = asked.run(&["question", "list"])?;
        assert_eq!(text(&list), "no questions\n");
        let other = asked.run(&["--json", "question", "reply", "ACT-0001", "--pick", "none"])?;
        assert_eq!(other.status.code(), Some(3), "{}", text(&other));
        assert_eq!(document(&other)?["errors"][0]["code"], "illegal_transition");
        Ok(())
    }

    #[test]
    fn question_reply_reads_its_revision_and_leaves_the_question_to_a_pick() -> TestResult {
        let asked = Asked::new()?;
        let stale = asked.run(&[
            "--json",
            "question",
            "reply",
            "QSET-0001",
            "--pick",
            "none",
            "--rev",
            "4",
        ])?;
        assert_eq!(stale.status.code(), Some(3), "{}", text(&stale));
        assert_eq!(document(&stale)?["errors"][0]["code"], "revision_conflict");
        let unknown = asked.run(&["question", "reply", "ACT-0001", "--pick", "bedrock"])?;
        assert_eq!(unknown.status.code(), Some(1), "{}", text(&unknown));
        assert!(
            text(&unknown).contains("subscription, api_key, none"),
            "{}",
            text(&unknown)
        );
        let bulk = asked.run(&["question", "reply", "QSET-0001", "--all-recommended"])?;
        assert_eq!(bulk.status.code(), Some(0), "{}", text(&bulk));
        assert!(
            text(&bulk).contains("ACT-0001 --pick none\n") && !text(&bulk).contains('|'),
            "{}",
            text(&bulk)
        );
        assert_eq!(asked.user()?, USER);

        // The key of the set answers its one question.
        let reply = asked.run(&["--json", "question", "reply", "QSET-0001", "--pick", "none"])?;
        assert_eq!(reply.status.code(), Some(0), "{}", text(&reply));
        let result = &document(&reply)?["result"];
        assert_eq!(result["set_key"], "QSET-0001");
        assert_eq!(result["resolutions"][0]["principal"], "OP-0001");
        assert!(asked.user()?.contains("auth = \"none\""));
        Ok(())
    }
}
