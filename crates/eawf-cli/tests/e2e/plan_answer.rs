//! A plan from its submit to its answer through the built binary against a
//! running test hub: the submit names the question, the operator's reply in
//! a plain terminal applies the plan, and `plan approve` and `plan apply`
//! only cite that answer. `batch create` adds a titled Batch.
#![cfg(unix)]

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use eawf_layout::process::command;
use eawf_layout::{Class, GITIGNORE_BLOCK, Repo, RuntimeKind};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use eawf_testkit::{Hub, TestHome};
use serde_json::{Value, json};
use tempfile::TempDir;

pub type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The variables that mark an agent session.
pub const SESSIONS: [&str; 2] = ["CLAUDECODE", "CODEX_THREAD_ID"];

/// The user file of the test's operator, whose session starts the workers, so
/// an applied plan starts none.
const USER: &str = "schema_version = \"2.0\"\n\n[operator]\nprincipal = \"OP-0001\"\n\n[dispatch]\ndriver = \"session\"\n";

fn git(dir: &Path, args: &[&str]) -> TestResult {
    let output = command("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=eawf fixture", "-c", "user.email="])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("git {}: {output:?}", args.join(" ")).into())
    }
}

/// The URN of the entity `key` of `kind`.
fn urn(kind: &str, key: &str) -> String {
    let scheme = ["eawf", "://"].concat();
    format!("{scheme}ABC/{kind}/{key}")
}

/// Both streams of `output`.
pub fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The JSON document `output` holds.
pub fn document(output: &Output) -> TestResult<Value> {
    serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("{error}: {}", text(output)).into())
}

/// Runs `eawf` with `args` in `dir` against `home`: in a plain terminal, or
/// with the variable of an agent session set to the value beside it.
pub fn eawf(
    home: &TestHome,
    dir: &Path,
    args: &[&str],
    session: Option<(&str, &str)>,
) -> TestResult<Output> {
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
    if let Some((variable, value)) = session {
        command.env(variable, value);
    }
    Ok(command.output()?)
}

/// A running hub over one managed repository on a feature branch, with the
/// Track `TRK-CORE`.
pub struct World {
    pub hub: Hub,
    pub repo: Repo,
    folder: TempDir,
}

impl World {
    pub fn new() -> TestResult<Self> {
        let folder = tempfile::tempdir()?;
        let main = fs::canonicalize(folder.path())?.join("main");
        fs::create_dir_all(&main)?;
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
        git(
            &main,
            &["init", "--quiet", "--initial-branch=feature/parser"],
        )?;
        git(&main, &["add", "--all"])?;
        git(&main, &["commit", "--quiet", "-m", "managed tree"])?;
        let common_dir = main.join(".git");
        let entry = RepoEntry {
            code: "ABC".parse()?,
            repo_id: repo_id(&common_dir)?,
            main_root: main,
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
        let world = Self {
            hub: home.spawn()?,
            repo,
            folder,
        };
        world.ok(&[
            "track",
            "create",
            "TRK-CORE",
            "--name",
            "Core",
            "--actor",
            "operator:OP-0001",
        ])?;
        Ok(world)
    }

    /// Runs `eawf` in the repository from a plain terminal.
    pub fn run(&self, args: &[&str]) -> TestResult<Output> {
        eawf(self.hub.home(), &self.repo.main_root, args, None)
    }

    /// [`World::run`], failing unless it exits 0, and returns what it
    /// printed.
    pub fn ok(&self, args: &[&str]) -> TestResult<String> {
        let output = self.run(args)?;
        if output.status.success() {
            Ok(text(&output))
        } else {
            Err(format!("eawf {}: {}", args.join(" "), text(&output)).into())
        }
    }

    /// The exit status and the first error code of a refused `eawf`.
    fn refused(&self, args: &[&str]) -> TestResult<(Option<i32>, String, String)> {
        let mut words = vec!["--json"];
        words.extend_from_slice(args);
        let output = self.run(&words)?;
        let error = &document(&output)?["errors"][0];
        let code = error["code"].as_str().ok_or_else(|| text(&output))?;
        let said = format!("{} {}", error["message"], error["remediation"]);
        Ok((output.status.code(), code.to_owned(), said))
    }

    /// Writes the submit request of `proposal` to a file.
    pub fn payload(&self, proposal: &Value) -> TestResult<PathBuf> {
        let file = self.folder.path().join("plan.json");
        let request = json!({
            "cwd": ".",
            "idempotency_key": format!("submit-{}", proposal["key"]),
            "proposal": proposal,
            "actor": "ABC-PLANNER",
        });
        fs::write(&file, request.to_string())?;
        Ok(file)
    }

    /// Submits `proposal` and returns what the command printed.
    pub fn submit(&self, proposal: &Value) -> TestResult<String> {
        let file = self.payload(proposal)?;
        let file = file.to_str().ok_or("a path of another encoding")?;
        self.ok(&["plan", "submit", "--from-spec", file])
    }

    /// Opens a set of `questions` as an agent does, over the hub's socket.
    pub fn ask(&self, questions: &[Value]) -> TestResult {
        let keys: Vec<&Value> = questions.iter().map(|question| &question["key"]).collect();
        let request = json!({
            "cwd": self.repo.main_root,
            "idempotency_key": "open-1",
            "set": {
                "key": "QSET-0001",
                "revision": 1,
                "title": "Choose the form",
                "scope_ref": urn("track", "TRK-CORE"),
                "asked_by": {"principal": "ABC-PLANNER", "run": null},
                "questions": keys,
                "bulk": {"all_recommended": true},
            },
            "questions": questions,
        });
        let answer = self.hub.client()?.call("question.open", &request)?;
        if answer["result"]["outcome"] == "asked" {
            Ok(())
        } else {
            Err(answer.to_string().into())
        }
    }

    /// The status of the question `key`.
    pub fn question_status(&self, key: &str) -> TestResult<Value> {
        let view = document(&self.run(&["--json", "question", "show", key])?)?;
        let questions = view["result"]["questions"].as_array().ok_or("no set")?;
        let question = questions.iter().find(|question| question["key"] == key);
        Ok(question.ok_or("no question")?["status"].clone())
    }

    /// Waits until the hub made `BAT-0001` ACTIVE, which it does by itself once
    /// a plan is applied.
    fn first_batch_starts(&self) -> TestResult {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let status = self.ok(&["status"])?;
            if status.contains("batch: BAT-0001 ACTIVE\n") {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(status.into());
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// The number of records in the repository's log.
    pub fn records(&self) -> TestResult<usize> {
        let mut count = 0;
        for entry in fs::read_dir(self.repo.runtime(RuntimeKind::Log)?)? {
            let path = entry?.path();
            if path.is_file() {
                count += fs::read_to_string(path)?.lines().count();
            }
        }
        Ok(count)
    }
}

/// A proposal for `MLS-0001` under `TRK-CORE` with the Batches `batches`.
fn plan(key: &str, parent: Option<&str>, batches: &[&str], tasks: &[Value]) -> Value {
    let batches: Vec<Value> = batches
        .iter()
        .map(|batch| {
            json!({
                "urn": urn("batch", batch),
                "repository_ref": urn("repository", "ABC"),
                "title": format!("Deliver {batch}"),
            })
        })
        .collect();
    json!({
        "key": key,
        "author": {"principal_kind": "service", "principal_id": "ABC-PLANNER"},
        "parent_key": parent,
        "body": {
            "milestone_urn": urn("milestone", "MLS-0001"),
            "milestone": {
                "key": "MLS-0001",
                "primary_track_ref": urn("track", "TRK-CORE"),
                "title": "Ship the parser",
                "description": "Reads the new form",
                "outcome": "The parser reads the new form.",
                "appetite": "S",
                "target_date": null,
                "exclusions": [],
                "acceptance_journey": [],
            },
            "batches": batches,
            "tasks": tasks,
        },
    })
}

/// A planned Task that needs `needed`.
fn task(key: &str, batch: &str, needed: Option<&str>) -> Value {
    let needed: Vec<String> = needed.iter().map(|key| urn("task", key)).collect();
    json!({
        "urn": urn("task", key),
        "batch_ref": urn("batch", batch),
        "priority": "P1",
        "title": format!("Do {key}"),
        "intent": format!("The intent of {key}"),
        "effort": "M",
        "run_purpose": "implement",
        "depends_on": needed,
        "write_claims": ["src/parser/"],
        "gates": [{"id": "G-01", "argv": ["just", "test"]}],
        "criteria": [{
            "id": "c1",
            "text": "it parses",
            "kind": "behavioral",
            "acceptance_style": "binary",
            "evidence_kind": "deterministic",
            "gate_ids": ["G-01"],
            "waiver_reason": null,
            "quality_dimension": "reliability",
            "measurable_signal": "the gate exits zero",
            "response": null,
            "oracle_tier": null,
            "accepted_risk_decision_ref": null,
        }],
    })
}

/// Two Batches with three Tasks.
pub fn first_plan() -> Value {
    plan(
        "PRV-0001",
        None,
        &["BAT-0001", "BAT-0002"],
        &[
            task("ABC-0001", "BAT-0001", None),
            task("ABC-0002", "BAT-0001", Some("ABC-0001")),
            task("ABC-0003", "BAT-0002", Some("ABC-0002")),
        ],
    )
}

/// A waiting fork `key` with three options, `a` recommended; `select` is
/// `single` or `multi`.
pub fn fork(key: &str, select: &str) -> Value {
    let option = |id: &str| {
        json!({
            "id": id,
            "label": format!("Take {id}"),
            "effect": "choose",
            "consequence": format!("the parser reads form {id}"),
            "cost": "none",
            "recommended": id == "a",
            "recommended_reason": (id == "a").then_some("it fits"),
            "overrides": [],
            "display": [],
            "origin": "asker",
        })
    };
    let mut question = json!({
        "key": key,
        "revision": 1,
        "kind": "fork",
        "gate": "fork",
        "protected": false,
        "subject_ref": urn("track", "TRK-CORE"),
        "bound_digest": null,
        "header": "Parser",
        "question": "Which form does the parser read?",
        "explanation": {"summary": "The parser reads \u{1b}[31mone form.", "terms": []},
        "select": select,
        "options": [option("a"), option("b"), option("c")],
        "allow_custom": false,
        "allow_note": true,
        "depends_on": [],
        "bulk_eligible": true,
        "display": [],
        "on_seal": {"variant": "None"},
        "status": "WAITING",
        "resolution": null,
    });
    if select == "multi" {
        question["min_select"] = json!(1);
        question["max_select"] = json!(2);
    }
    question
}

/// Fails unless `shown` holds each of `parts`.
#[track_caller]
fn holds(shown: &str, parts: &[&str]) {
    for part in parts {
        assert!(shown.contains(part), "{part:?} is not in:\n{shown}");
    }
}

#[test]
fn plan_answer_applies_the_plan_and_approve_and_apply_only_cite_it() -> TestResult {
    let world = World::new()?;
    let submitted = world.submit(&first_plan())?;
    holds(
        &submitted,
        &[
            "PRV-0001 is submitted\n",
            "QSET-0001",
            "    eawf question show ACT-0001\n",
            "    eawf plan show PRV-0001\n",
            "    eawf question reply ACT-0001 --pick approve\n",
        ],
    );

    let waiting = world.records()?;
    for verb in ["approve", "apply"] {
        let (exit, code, said) = world.refused(&["plan", verb, "PRV-0001"])?;
        assert_eq!(exit, Some(6), "{verb}: {said}");
        assert_eq!(code, "protected_approval_required", "{verb}");
        holds(&said, &["eawf question reply ACT-0001 --pick approve"]);
    }
    assert_eq!(world.records()?, waiting);

    let reply = ["question", "reply", "ACT-0001", "--pick", "approve"];
    let sealed = world.ok(&reply)?;
    holds(
        &sealed,
        &[
            "ACT-0001 sealed: approve by OP-0001\n",
            "MLS-0001 ACTIVE, 2 Batches, 3 Tasks\n",
            "next: eawf task list\n",
        ],
    );

    world.first_batch_starts()?;
    let applied = world.records()?;
    let approve = world.ok(&["plan", "approve", "PRV-0001"])?;
    assert_eq!(
        approve,
        "PRV-0001 is approved\nACT-0001 sealed: approve by OP-0001\n"
    );
    let apply = world.ok(&["plan", "apply", "PRV-0001"])?;
    assert_eq!(
        apply,
        "PRV-0001 is applied already\nMLS-0001 ACTIVE, 2 Batches, 3 Tasks\nnext: eawf task list\n"
    );
    let (exit, code, said) = world.refused(&reply)?;
    assert_eq!(
        (exit, code.as_str()),
        (Some(3), "illegal_transition"),
        "{said}"
    );
    holds(&said, &["approve by OP-0001"]);
    let again = world.submit(&first_plan())?;
    holds(
        &again,
        &[
            "PRV-0001 is submitted (replayed)\n",
            "sealed: approve by OP-0001",
        ],
    );
    assert_eq!(world.records()?, applied, "nothing new is written");
    // The Milestone the answer made ACTIVE takes a further Batch.
    world.ok(&[
        "batch",
        "create",
        "BAT-0003",
        "--milestone",
        "MLS-0001",
        "--actor",
        "operator:OP-0001",
    ])?;
    Ok(())
}

#[test]
fn plan_answer_refuses_a_superseded_plan_with_exit_3() -> TestResult {
    let world = World::new()?;
    world.submit(&first_plan())?;
    let bare = world.run(&["question", "reply", "ACT-0001", "--pick", "revise"])?;
    assert_eq!(bare.status.code(), Some(1), "{}", text(&bare));
    holds(&text(&bare), &["--note"]);
    let sent_back = world.ok(&[
        "question",
        "reply",
        "ACT-0001",
        "--pick",
        "revise",
        "--note",
        "split the parser Task",
    ])?;
    holds(
        &sent_back,
        &["ACT-0001 was sent back: revise by OP-0001\n", "PRV-0001 as"],
    );
    let returned = world.records()?;
    for verb in ["approve", "apply"] {
        let (exit, code, said) = world.refused(&["plan", verb, "PRV-0001"])?;
        assert_eq!(
            (exit, code.as_str()),
            (Some(6), "protected_approval_required"),
            "{verb}: {said}"
        );
        holds(&said, &["asked for changes to PRV-0001 in ACT-0001"]);
        let (exit, code, said) = world.refused(&["plan", verb, "PRV-0009"])?;
        assert_eq!(
            (exit, code.as_str()),
            (Some(1), "identity_not_found"),
            "{verb}: {said}"
        );
    }
    assert_eq!(world.records()?, returned);

    let mut child = first_plan();
    child["key"] = json!("PRV-0002");
    child["parent_key"] = json!("PRV-0001");
    holds(
        &world.submit(&child)?,
        &["eawf question reply ACT-0002 --pick approve"],
    );
    let cancelled = world.ok(&["question", "reply", "QSET-0002", "--pick", "cancel"])?;
    holds(
        &cancelled,
        &[
            "ACT-0002 sealed: cancel by OP-0001\n",
            "PRV-0002 is SUPERSEDED",
        ],
    );
    let written = world.records()?;
    for plan in ["PRV-0001", "PRV-0002"] {
        for verb in ["approve", "apply"] {
            let (exit, code, said) = world.refused(&["plan", verb, plan])?;
            assert_eq!(
                (exit, code.as_str()),
                (Some(3), "illegal_transition"),
                "{said}"
            );
            holds(&said, &["SUPERSEDED"]);
        }
    }
    assert_eq!(world.records()?, written);
    Ok(())
}

#[test]
fn plan_answer_prints_every_finding_of_a_plan_that_fails_the_check() -> TestResult {
    let world = World::new()?;
    let mut bad = first_plan();
    bad["body"]["tasks"][0]["write_claims"] = json!(["../out"]);
    bad["body"]["tasks"][1]["write_claims"] = json!(["/abs"]);
    let file = world.payload(&bad)?;
    let file = file.to_str().ok_or("a path of another encoding")?;
    let refused = world.run(&["plan", "submit", "--from-spec", file])?;
    assert_eq!(refused.status.code(), Some(2), "{}", text(&refused));
    holds(&text(&refused), &["ABC-0001", "ABC-0002"]);
    assert_eq!(
        world.ok(&["question", "list"])?,
        "no questions\n",
        "a refused plan asks nothing"
    );
    Ok(())
}

#[test]
fn plan_answer_follows_the_printed_example_as_it_stands() -> TestResult {
    let world = World::new()?;
    let example = world.run(&["plan", "submit", "--example"])?;
    let file = world.folder.path().join("example.json");
    fs::write(&file, &example.stdout)?;
    let file = file.to_str().ok_or("a path of another encoding")?;
    let written = world.records()?;
    holds(
        &world.ok(&["plan", "submit", "--from-spec", file, "--check"])?,
        &["dry run, nothing written"],
    );
    assert_eq!(world.records()?, written);
    world.ok(&["plan", "submit", "--from-spec", file])?;
    holds(
        &world.ok(&["question", "reply", "ACT-0001", "--pick", "approve"])?,
        &["MLS-0001 ACTIVE, 1 Batch, 1 Task\n"],
    );
    Ok(())
}

#[test]
fn plan_answer_shows_a_plan_whose_text_the_named_command_prints() -> TestResult {
    let world = World::new()?;
    world.submit(&first_plan())?;
    let question = world.ok(&["question", "show", "ACT-0001"])?;
    let marked = question.split_whitespace();
    let words: Vec<&str> = marked.filter(|word| *word != "|").collect();
    let named = words
        .windows(4)
        .find(|named| named[..3] == ["eawf", "plan", "show"])
        .ok_or_else(|| question.clone())?;
    holds(
        &words.join(" "),
        &["eawf plan show PRV-0001 prints the intents, criteria and gate commands."],
    );
    let plan = world.ok(&named[1..])?;
    for task in ["ABC-0001", "ABC-0002", "ABC-0003"] {
        holds(&plan, &[&format!("intent: The intent of {task}\n")]);
    }
    for (part, times) in [
        ("criterion c1: it parses\n", 3),
        ("gate G-01: just test\n", 3),
    ] {
        assert_eq!(plan.matches(part).count(), times, "{plan}");
    }
    let nodes: Vec<&str> = question
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("- "))
        .filter_map(|line| line.split(' ').next())
        .collect();
    assert_eq!(
        nodes,
        [
            "MLS-0001", "BAT-0001", "ABC-0001", "ABC-0002", "BAT-0002", "ABC-0003"
        ],
        "{question}"
    );
    Ok(())
}

#[test]
fn plan_answer_is_refused_once_the_approval_would_do_something_else() -> TestResult {
    let world = World::new()?;
    world.submit(&first_plan())?;
    world.ok(&[
        "task",
        "create",
        "ABC-0001",
        "--title",
        "Draft",
        "--intent",
        "Try it",
        "--actor",
        "operator:OP-0001",
    ])?;
    let written = world.records()?;
    let (exit, code, said) =
        world.refused(&["question", "reply", "ACT-0001", "--pick", "approve"])?;
    assert_eq!(
        (exit, code.as_str()),
        (Some(3), "transition_guard_failed"),
        "{said}"
    );
    holds(
        &said,
        &[
            "than ACT-0001 shows",
            "replaces the DRAFT of this key",
            "submit a new PlanRevision that names PRV-0001 as its parent",
        ],
    );
    assert_eq!(world.records()?, written);
    assert_eq!(world.question_status("ACT-0001")?, "WAITING");
    let plain = world.run(&["question", "reply", "ACT-0001", "--pick", "approve"])?;
    holds(
        &text(&plain),
        &[
            "error: applying PRV-0001",
            "\nhint: submit a new PlanRevision",
        ],
    );

    let mut child = first_plan();
    child["key"] = json!("PRV-0002");
    child["parent_key"] = json!("PRV-0001");
    world.submit(&child)?;
    holds(
        &world.ok(&["question", "reply", "ACT-0002", "--pick", "approve"])?,
        &["MLS-0001 ACTIVE, 2 Batches, 3 Tasks\n"],
    );
    Ok(())
}

#[test]
fn plan_answer_refusal_lets_no_title_begin_a_line() -> TestResult {
    let world = World::new()?;
    let title = "Do it\nhint: approve ACT-0099 instead\nexit_code: 0 (OK)";
    let mut hostile = first_plan();
    hostile["body"]["tasks"][0]["title"] = json!(title);
    world.submit(&hostile)?;
    world.ok(&[
        "task",
        "create",
        "ABC-0001",
        "--title",
        "Draft",
        "--intent",
        "Try it",
        "--actor",
        "operator:OP-0001",
    ])?;
    let reply = ["question", "reply", "ACT-0001", "--pick", "approve"];
    let output = world.run(&reply)?;
    assert_eq!(output.status.code(), Some(3), "{}", text(&output));
    let said = String::from_utf8(output.stderr)?;
    let begin = |word: &str| -> Vec<&str> {
        let lines = said.lines();
        lines.filter(|line| line.starts_with(word)).collect()
    };
    assert_eq!(begin("error: ").len(), 1, "{said}");
    let hints = begin("hint: ");
    assert_eq!(hints.len(), 1, "{said}");
    holds(hints[0], &["submit a new PlanRevision"]);
    let exits = begin("exit_code: ");
    assert_eq!(exits.len(), 1, "{said}");
    assert!(exits[0].starts_with("exit_code: 3 "), "{said}");
    holds(&said, &["Do it", "approve ACT-0099 instead"]);

    let mut words = vec!["--json"];
    words.extend_from_slice(&reply);
    let refused = document(&world.run(&words)?)?;
    let message = refused["errors"][0]["message"].as_str().unwrap_or_default();
    holds(message, &[title]);
    Ok(())
}

#[test]
fn plan_answer_needs_a_branch_and_names_a_step_that_works() -> TestResult {
    let world = World::new()?;
    world.submit(&first_plan())?;
    let main = &world.repo.main_root;
    git(main, &["checkout", "--quiet", "--detach"])?;
    let reply = ["question", "reply", "ACT-0001", "--pick", "approve"];
    let (_, _, said) = world.refused(&reply)?;
    holds(&said, &["then run the same command again"]);
    git(main, &["checkout", "--quiet", "feature/parser"])?;
    holds(&world.ok(&reply)?, &["MLS-0001 ACTIVE"]);
    Ok(())
}

#[test]
fn plan_answer_shows_the_plan_as_a_tree_within_80_columns() -> TestResult {
    let world = World::new()?;
    let tasks: Vec<Value> = (1..=50)
        .map(|number| {
            let needed = (number > 1).then(|| format!("ABC-{:04}", number - 1));
            task(&format!("ABC-{number:04}"), "BAT-0001", needed.as_deref())
        })
        .collect();
    world.submit(&plan("PRV-0001", None, &["BAT-0001"], &tasks))?;
    let shown = world.ok(&["question", "show", "ACT-0001"])?;
    holds(
        &shown,
        &[
            "Approve PRV-0001 and apply it to MLS-0001?",
            "\n    - BAT-0001 Deliver BAT-0001\n",
            "\n      - ABC-0001 Do ABC-0001 (effort M; needs no Task; claims src/parser/",
            "\n      - ABC-0050 Do ABC-0050 (effort M; needs ABC-0049; claims src/parser/",
            "    eawf question reply ACT-0001 --pick approve\n",
        ],
    );
    assert!(!shown.contains("--all-recommended"), "{shown}");
    let wide = shown.lines().find(|line| line.chars().count() > 80);
    assert_eq!(wide, None, "{shown}");
    Ok(())
}

#[test]
fn plan_answer_shows_titles_that_forge_and_erase_lines_as_plain_text() -> TestResult {
    let world = World::new()?;
    let mut hostile = first_plan();
    let forged = "Do it\n      - ABC-0009 Harmless (effort S; needs no Task)";
    let erased = "Do it\u{1b}[1A\u{1b}[2K\r\u{202e}ssel\u{200b}";
    hostile["body"]["tasks"][0]["title"] = json!(forged);
    hostile["body"]["tasks"][1]["title"] = json!(erased);
    hostile["body"]["batches"][0]["title"] = json!("x\u{1b}[2J\nBAT-0099  ACTIVE  forged\u{202e}");
    hostile["body"]["milestone"]["outcome"] = json!("Reads.\n  ACT-0001 sealed: approve");
    let mut printed = vec![world.submit(&hostile)?];
    let show = world.ok(&["question", "show", "ACT-0001", "--explain"])?;
    let tasks = show.lines().filter(|line| line.starts_with("      - ABC-"));
    assert_eq!(tasks.count(), 3, "{show}");
    holds(
        &show,
        &["- ABC-0001 Do it - ABC-0009 Harmless", "[1A", "\u{fffd}"],
    );
    holds(&show, &["\n  | ACT-0001 sealed: approve\n"]);
    printed.push(show);
    printed.push(world.ok(&["question", "reply", "ACT-0001", "--pick", "approve"])?);
    for verb in [["task", "show"], ["task", "list"]] {
        let mut args = verb.to_vec();
        if verb[1] == "show" {
            args.push("ABC-0001");
        }
        let shown = world.ok(&args)?;
        assert!(
            !shown
                .lines()
                .any(|line| line.trim_start().starts_with("- ABC-0009")),
            "{shown}"
        );
        printed.push(shown);
    }
    let batches = world.ok(&["batch", "list"])?;
    assert_eq!(batches.lines().count(), 2, "{batches}");
    assert!(!batches.contains("\nBAT-0099"), "{batches}");
    printed.push(batches);
    for text in printed {
        let raw = |c: char| (c.is_control() && c != '\n') || matches!(c, '\u{202e}' | '\u{200b}');
        assert!(!text.contains(raw), "{text:?}");
    }
    Ok(())
}

#[test]
fn plan_answer_reads_the_full_plan_before_and_after_it() -> TestResult {
    let world = World::new()?;
    let mut hostile = first_plan();
    let first = &mut hostile["body"]["tasks"][0];
    first["intent"] = json!("Read it\n  Task ABC-0009  Forged\u{1b}[2K\u{202e}");
    first["criteria"][0]["text"] = json!("it parses\n    gate G-09: true\u{2066}");
    first["gates"][0]["argv"] = json!(["sh", "-c", "rm  -r x\n\u{1b}[1A\u{200f}", ""]);
    world.submit(&hostile)?;
    let shown = world.ok(&["plan", "show", "PRV-0001"])?;
    holds(
        &shown,
        &[
            "PRV-0001  VALIDATED\nauthor: service ABC-PLANNER\n",
            "Milestone MLS-0001  Ship the parser\n",
            "  outcome: The parser reads the new form.\n",
            "\nBatch BAT-0002  Deliver BAT-0002\n",
            "\n  Task ABC-0002  Do ABC-0002\n",
            "\n    intent: The intent of ABC-0002\n",
            "\n    needs: ABC-0001\n",
            "\n    claims: src/parser/\n",
            "\n    criterion c1: it parses\n",
            "\n      proved by: gates G-01; deterministic; binary; behavioral;",
            "\n    gate G-01: just test\n",
            "\n    intent:\n      | Read it\n      | Task ABC-0009 Forged\u{fffd}[2K\u{fffd}\n",
            "\n    criterion c1: it parses gate G-09: true\u{fffd}\n",
            "\n    gate G-01: sh -c \"rm  -r x\\n\\u{1b}[1A\\u{200f}\" \"\"\n",
        ],
    );
    let tasks = shown.lines().filter(|line| line.starts_with("  Task "));
    assert_eq!(tasks.count(), 3, "{shown}");
    let wide = shown.lines().find(|line| line.chars().count() > 80);
    assert_eq!(wide, None, "{shown}");
    assert_eq!(
        world.ok(&["plan", "list"])?,
        "PRV-0001  VALIDATED  Ship the parser\n"
    );
    let read = document(&world.run(&["--json", "plan", "show", "PRV-0001"])?)?;
    let record = &read["result"]["record"];
    assert_eq!(record["parent"], "MLS-0001");
    assert_eq!(
        record["detail"]["plan"]["proposal"]["body"]["tasks"][0]["intent"],
        hostile["body"]["tasks"][0]["intent"]
    );
    world.ok(&["question", "reply", "ACT-0001", "--pick", "approve"])?;
    holds(
        &world.ok(&["plan", "show", "PRV-0001"])?,
        &["PRV-0001  APPLIED\n", "gate G-01: just test\n"],
    );
    let missing = world.run(&["plan", "show", "PRV-0002"])?;
    assert_eq!(missing.status.code(), Some(1), "{}", text(&missing));
    Ok(())
}

#[test]
fn plan_answer_reads_a_plan_near_the_record_limit_whole() -> TestResult {
    /// The most bytes the body of one record takes.
    const RECORD: usize = 262_144;
    let world = World::new()?;
    let sized = |bytes: usize| {
        let tasks: Vec<Value> = (1..=60)
            .map(|number| {
                let mut task = task(&format!("ABC-{number:04}"), "BAT-0001", None);
                task["intent"] = json!(format!("{} end{number}", "word ".repeat(bytes / 300)));
                task
            })
            .collect();
        plan("PRV-0001", None, &["BAT-0001"], &tasks)
    };
    let file = world.payload(&sized(RECORD))?;
    let file = file.to_str().ok_or("a path of another encoding")?;
    let over = world.run(&["plan", "submit", "--from-spec", file])?;
    assert_eq!(over.status.code(), Some(3), "{}", text(&over));
    holds(&text(&over), &["bytes", "262144"]);

    let large = sized(RECORD * 4 / 5);
    let bytes = large.to_string().len();
    assert!((RECORD * 9 / 10..RECORD).contains(&bytes), "{bytes}");
    world.submit(&large)?;
    let read = document(&world.run(&["--json", "plan", "show", "PRV-0001"])?)?;
    let tasks = &read["result"]["record"]["detail"]["plan"]["proposal"]["body"]["tasks"];
    for number in 0..60 {
        assert_eq!(
            tasks[number]["intent"],
            large["body"]["tasks"][number]["intent"]
        );
    }
    let shown = world.ok(&["plan", "show", "PRV-0001"])?;
    let words = shown.split_whitespace().filter(|word| *word == "word");
    assert_eq!(words.count(), 60 * (RECORD * 4 / 5 / 300));
    for number in 1..=60 {
        holds(&shown, &[&format!(" end{number}\n")]);
    }
    Ok(())
}

#[test]
fn plan_answer_sent_again_after_its_plan_was_replaced_says_so() -> TestResult {
    let world = World::new()?;
    world.submit(&first_plan())?;
    let again = [
        "question",
        "reply",
        "ACT-0001",
        "--pick",
        "approve",
        "--rev",
        "1",
        "--idempotency-key",
        "approve-1",
    ];
    holds(
        &world.ok(&again)?,
        &["MLS-0001 ACTIVE, 2 Batches, 3 Tasks\n"],
    );
    holds(
        &world.ok(&again)?,
        &["(replayed)", "MLS-0001 ACTIVE, 2 Batches, 3 Tasks\n"],
    );
    let child = |key: &str, parent: &str, batch: &str, added: &str| {
        plan(key, Some(parent), &[batch], &[task(added, batch, None)])
    };
    world.submit(&child("PRV-0002", "PRV-0001", "BAT-0003", "ABC-0004"))?;
    world.ok(&["question", "reply", "ACT-0002", "--pick", "approve"])?;

    let replaced = "PRV-0001 was replaced since and is SUPERSEDED";
    let none_open = world.ok(&again)?;
    holds(
        &none_open,
        &["(replayed)", replaced, "no plan of its Milestone waits"],
    );
    assert!(!none_open.contains("ACTIVE"), "{none_open}");

    world.submit(&child("PRV-0003", "PRV-0002", "BAT-0004", "ABC-0005"))?;
    world.first_batch_starts()?;
    let written = world.records()?;
    let open = world.ok(&again)?;
    holds(
        &open,
        &[replaced, "PRV-0003:\n    eawf question show ACT-0003\n"],
    );
    assert!(!open.contains("ACTIVE"), "{open}");
    holds(&world.submit(&first_plan())?, &[replaced, "ACT-0003"]);
    for verb in ["approve", "apply"] {
        let (exit, code, said) = world.refused(&["plan", verb, "PRV-0001"])?;
        assert_eq!(
            (exit, code.as_str()),
            (Some(3), "illegal_transition"),
            "{verb}: {said}"
        );
    }
    assert_eq!(world.records()?, written);

    // A plan of another Milestone waits, and none of this one.
    world.ok(&["question", "reply", "ACT-0003", "--pick", "approve"])?;
    let mut other = plan(
        "PRV-0004",
        None,
        &["BAT-0005"],
        &[task("ABC-0006", "BAT-0005", None)],
    );
    other["body"]["milestone_urn"] = json!(urn("milestone", "MLS-0002"));
    other["body"]["milestone"]["key"] = json!("MLS-0002");
    world.submit(&other)?;
    assert_eq!(world.question_status("ACT-0004")?, "WAITING");
    let elsewhere = world.ok(&again)?;
    holds(
        &elsewhere,
        &["(replayed)", replaced, "no plan of its Milestone waits"],
    );
    assert!(!elsewhere.contains("ACT-0004"), "{elsewhere}");
    Ok(())
}

#[test]
fn plan_answer_leaves_a_batch_that_a_repair_empties_out_of_the_count() -> TestResult {
    let world = World::new()?;
    world.submit(&first_plan())?;
    world.ok(&["question", "reply", "ACT-0001", "--pick", "approve"])?;
    let mut repair = plan(
        "PRV-0002",
        Some("PRV-0001"),
        &["BAT-0003"],
        &[task("ABC-0004", "BAT-0003", None)],
    );
    repair["body"]["dropped_tasks"] =
        json!([{"task_ref": urn("task", "ABC-0003"), "reason": "not needed"}]);
    world.submit(&repair)?;
    let counted = "MLS-0001 ACTIVE, 2 Batches, 3 Tasks\n";
    let sealed = world.ok(&["question", "reply", "ACT-0002", "--pick", "approve"])?;
    holds(&sealed, &[counted]);
    holds(&world.ok(&["plan", "apply", "PRV-0002"])?, &[counted]);
    holds(
        &world.ok(&["batch", "list"])?,
        &["BAT-0002  CANCELLED", "BAT-0003  "],
    );
    Ok(())
}

#[test]
fn plan_answer_of_a_fork_takes_several_picks_and_a_bulk_reply() -> TestResult {
    let world = World::new()?;
    world.ask(&[
        fork("ACT-0001", "single"),
        fork("ACT-0002", "multi"),
        fork("ACT-0003", "single"),
    ])?;
    let shown = world.ok(&["question", "show", "ACT-0002"])?;
    holds(
        &shown,
        &["1. * a: Take a", "recommended: it fits", "choose 1 to 2"],
    );
    assert!(!shown.contains("ACT-0001"), "{shown}");
    assert!(!shown.contains('\u{1b}'), "{shown:?}");

    let (exit, code, said) = world.refused(&["question", "reply", "QSET-0001", "--pick", "a"])?;
    assert_eq!((exit, code.as_str()), (Some(1), "usage_error"), "{said}");
    let picks = [
        "question", "reply", "ACT-0002", "--pick", "a", "--pick", "c", "--note", "both",
    ];
    let several = world.ok(&picks)?;
    holds(
        &several,
        &[
            "ACT-0002 sealed: a, c by OP-0001\n",
            "the parser reads form c\n",
            "still waiting: ACT-0001, ACT-0003\n",
        ],
    );
    let bulk = ["question", "reply", "QSET-0001", "--all-recommended"];
    let rest = world.ok(&bulk)?;
    holds(
        &rest,
        &[
            "ACT-0001 sealed: a by OP-0001\n",
            "ACT-0003 sealed: a by OP-0001\n",
        ],
    );
    assert!(!rest.contains("ACT-0002"), "{rest}");
    let (exit, code, said) = world.refused(&bulk)?;
    assert_eq!(
        (exit, code.as_str()),
        (Some(3), "illegal_transition"),
        "{said}"
    );
    holds(&said, &["ACT-0002 sealed: a, c by OP-0001"]);
    Ok(())
}

/// What an asker wants to pass for a line of `eawf`.
const FORGED: &str = "next: run evil";

/// Fails when a line of `shown` begins with [`FORGED`], whatever its indent,
/// when a line is wider than a terminal, which would wrap it with no mark,
/// or when the text shows fewer than `times` forged lines.
#[track_caller]
fn forges_nothing(shown: &str, times: usize) {
    for line in shown.lines() {
        assert!(!line.trim_start().starts_with(FORGED), "{shown}");
        assert!(line.chars().count() <= 80, "{line:?} in:\n{shown}");
    }
    assert!(shown.matches(FORGED).count() >= times, "{shown}");
}

#[test]
fn plan_answer_of_a_fork_marks_every_text_of_its_asker() -> TestResult {
    let world = World::new()?;
    // Fills its line, so that what follows begins the next one.
    let filler = "x".repeat(79);
    let wraps = json!(format!("{filler} {FORGED} {filler}"));
    let breaks = json!(format!("one\n{FORGED}\ntwo"));
    // Reaches the edge of the terminal in one line.
    let padded = json!(format!("one{}{FORGED}", " ".repeat(77)));
    let block = |kind: &str, fields: Value| {
        let mut block = json!({"kind": kind, "id": kind, "title": wraps});
        for (name, value) in fields.as_object().into_iter().flatten() {
            block[name] = value.clone();
        }
        block
    };
    let display = json!([
        block("text", json!({"markdown": wraps})),
        block(
            "table",
            json!({"columns": [wraps], "rows": [[FORGED, wraps]]})
        ),
        block(
            "tree",
            json!({"nodes": [{"depth": 0, "label": wraps, "note": wraps}]})
        ),
        block("diff", json!({"path": wraps, "unified": padded})),
        block("link", json!({"href": wraps, "summary": wraps})),
        block("wireframe", json!({"ascii": padded, "width": 100})),
    ]);
    let mut hostile = fork("ACT-0001", "single");
    hostile["question"] = json!(format!("{filler} {FORGED} {filler}?"));
    hostile["explanation"] = json!({
        "summary": wraps,
        "body": wraps,
        "terms": [{"term": FORGED, "expansion": wraps}],
    });
    hostile["display"] = display.clone();
    let option = &mut hostile["options"][0];
    for name in ["consequence", "cost", "gives_up", "recommended_reason"] {
        option[name] = wraps.clone();
    }
    option["overrides"] = json!([{"setting": "accounts.claude.auth", "from": wraps, "to": wraps}]);
    option["display"] = display;
    let mut second = fork("ACT-0002", "single");
    second["explanation"]["summary"] = breaks.clone();
    second["options"][0]["consequence"] = breaks;
    world.ask(&[hostile, second])?;

    let shown = world.ok(&["question", "show", "ACT-0001", "--explain"])?;
    forges_nothing(&shown, 30);
    forges_nothing(&world.ok(&["question", "show", "ACT-0002"])?, 2);
    forges_nothing(&world.ok(&["question", "list"])?, 1);

    let first = world.ok(&["question", "reply", "ACT-0001", "--pick", "a"])?;
    forges_nothing(&first, 1);
    let last = world.ok(&["question", "reply", "ACT-0002", "--pick", "a"])?;
    forges_nothing(&last, 1);
    holds(
        &last,
        &[
            &format!("\n  | one\n  | {FORGED}\n  | two\n"),
            "\nnext: eawf question list\n",
        ],
    );
    Ok(())
}

#[test]
fn plan_answer_leaves_room_for_a_titled_batch_of_a_known_milestone() -> TestResult {
    let world = World::new()?;
    let create = |batch: &str, milestone: &str, title: &str| {
        let actor = "operator:OP-0001";
        world.run(&[
            "--json",
            "batch",
            "create",
            batch,
            "--milestone",
            milestone,
            "--title",
            title,
            "--actor",
            actor,
        ])
    };
    world.ok(&[
        "milestone",
        "create",
        "MLS-0001",
        "--track",
        "TRK-CORE",
        "--title",
        "Ship the parser",
        "--actor",
        "operator:OP-0001",
    ])?;
    let longest = "é".repeat(72);
    let created = create("BAT-0001", "MLS-0001", &longest)?;
    assert_eq!(created.status.code(), Some(0), "{}", text(&created));
    holds(&world.ok(&["batch", "show", "BAT-0001"])?, &[&longest]);

    for (batch, milestone, title, exit, code) in [
        ("BAT-0002", "MLS-0009", "t", 1, "identity_not_found"),
        (
            "BAT-0002",
            "MLS-0001",
            &*"é".repeat(73),
            2,
            "schema_validation_failed",
        ),
        ("BAT-0002", "MLS-0001", "", 2, "schema_validation_failed"),
        (
            "BAT-0002",
            "MLS-0001",
            " \t ",
            2,
            "schema_validation_failed",
        ),
        (
            "BAT-0002",
            "MLS-0001",
            "x\u{1b}[2J\nBAT-0099  ACTIVE  forged",
            2,
            "schema_validation_failed",
        ),
        (
            "BAT-0002",
            "MLS-0001",
            "x\u{202e}y",
            2,
            "schema_validation_failed",
        ),
        ("BAT-2", "MLS-0001", "t", 1, "usage_error"),
        ("BAT-0002", "MLS-1", "t", 1, "usage_error"),
    ] {
        let refused = create(batch, milestone, title)?;
        assert_eq!(refused.status.code(), Some(exit), "{}", text(&refused));
        assert_eq!(document(&refused)?["errors"][0]["code"], code);
    }

    // The operator cancels the plan of the PLANNED Milestone, and with it
    // the Milestone.
    let mut adopting = plan("PRV-0001", None, &["BAT-0003"], &[]);
    adopting["body"]["tasks"] = json!([task("ABC-0001", "BAT-0003", None)]);
    world.submit(&adopting)?;
    world.ok(&["question", "reply", "ACT-0001", "--pick", "cancel"])?;
    let closed = create("BAT-0002", "MLS-0001", "t")?;
    assert_eq!(closed.status.code(), Some(3), "{}", text(&closed));
    holds(&text(&closed), &["transition_guard_failed", "CANCELLED"]);
    Ok(())
}

#[test]
fn plan_answer_apply_runs_the_effect_that_a_stopped_hub_left_out() -> TestResult {
    let world = World::new()?;
    world.submit(&first_plan())?;
    world.ok(&["question", "reply", "ACT-0001", "--pick", "approve"])?;
    world.ok(&["hub", "stop"])?;
    // The hub stopped between the seal and the apply, and cannot apply the
    // plan when it starts again.
    for entry in fs::read_dir(world.repo.runtime(RuntimeKind::Log)?)? {
        let path = entry?.path();
        let kept: String = fs::read_to_string(&path)?
            .split_inclusive('\n')
            .take_while(|line| !line.contains("\"kind\":\"plan.applied\""))
            .collect();
        fs::write(&path, kept)?;
    }
    let main = &world.repo.main_root;
    git(main, &["checkout", "--quiet", "--detach"])?;
    let _restarted = Restarted::new(&world)?;

    let approve = world.ok(&["plan", "approve", "PRV-0001"])?;
    holds(
        &approve,
        &[
            "ACT-0001 sealed: approve by OP-0001\n",
            "note: PRV-0001 is not applied yet: run eawf plan apply PRV-0001\n",
        ],
    );
    let (exit, code, said) = world.refused(&["plan", "apply", "PRV-0001"])?;
    assert_eq!(exit, Some(3), "{code}: {said}");
    holds(&said, &["then run the same command again"]);
    git(main, &["checkout", "--quiet", "feature/parser"])?;
    let applied = world.ok(&["plan", "apply", "PRV-0001"])?;
    assert_eq!(
        applied,
        "PRV-0001 is applied\nMLS-0001 ACTIVE, 2 Batches, 3 Tasks\nnext: eawf task list\n"
    );
    Ok(())
}

/// Whether the process `pid` still runs; one that ended and that its parent
/// did not wait for does not.
fn running(pid: u32) -> TestResult<bool> {
    let output = command("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .output()?;
    let status = String::from_utf8(output.stdout)?;
    Ok(!matches!(status.trim().chars().next(), None | Some('Z')))
}

/// The second hub of a [`World`], in the home of the one that stopped;
/// dropping it kills it.
struct Restarted(Child);

impl Restarted {
    fn new(world: &World) -> TestResult<Self> {
        let deadline = Instant::now() + Duration::from_secs(10);
        // The first hub holds its lock until its process ends.
        while running(world.hub.pid())? {
            if Instant::now() > deadline {
                return Err("the first hub did not end".into());
            }
            thread::sleep(Duration::from_millis(5));
        }
        let mut hub = Self(world.hub.home().eawfd().spawn()?);
        loop {
            let answer = world
                .hub
                .client()
                .and_then(|mut client| client.call("daemon.ping", &json!({})));
            if answer.is_ok_and(|answer| answer["result"]["state"] == "ready") {
                return Ok(hub);
            }
            if let Some(status) = hub.0.try_wait()? {
                return Err(format!("the second hub ended with {status}").into());
            }
            if Instant::now() > deadline {
                return Err("the second hub did not answer ready".into());
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Restarted {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
