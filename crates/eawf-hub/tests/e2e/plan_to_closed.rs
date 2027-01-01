//! The way from a plan to closed Batches through the built `eawfd` and
//! `eawf`: a plan is submitted, the operator approves it once, and the hub
//! does the rest, also when it is killed twice on the way.
//!
//! Nothing but the worker is made up: the fake worker stands in for Node.js
//! and knows only the packet it is given. The plan has two Batches. In the
//! first one the Task B depends on A, and the gate of B passes only with the
//! file of A beside its own.
//!
//! A hub makes commits on Linux alone, where bubblewrap jails the worker, the
//! pre-commit hook and the gates. On another machine the same plan goes as far
//! as the jail lets it, and the test checks that the operator is told so. With
//! too little memory for a worker, the first Run waits in the hub's queue.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Output};
use std::thread;
use std::time::{Duration, Instant};

use eawf_layout::{Class, GITIGNORE_BLOCK, LocalKind, Repo, RuntimeKind};
use eawf_testkit::TestHome;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::short_memory;

pub(super) type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// How long the hub may take to come to what a test waits for.
pub(super) const WAIT: Duration = Duration::from_secs(40);

/// The pause between two looks.
pub(super) const POLL: Duration = Duration::from_millis(20);

/// The branch of the Milestone.
const BRANCH: &str = "feature/parser";

/// The Tasks in the order they land, each with its Batch.
const TASKS: [(&str, &str); 3] = [
    ("ABC-0001", "BAT-0001"),
    ("ABC-0002", "BAT-0001"),
    ("ABC-0003", "BAT-0002"),
];

/// The file in git's folder whose presence keeps the gate of B from ending.
/// The jail of a gate shows that folder and no other one a test can write.
const HOLD: &str = "hold-gate";

/// Runs git with `args` in `dir` and returns what it printed.
fn git(dir: &Path, args: &[&str]) -> TestResult<String> {
    let output = eawf_layout::process::command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(std::process::Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(format!("git {}: {}", args.join(" "), text(&output)).into());
    }
    Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
}

/// Both streams of `output`.
pub(super) fn text(output: &Output) -> String {
    let [out, err] = [&output.stdout, &output.stderr].map(|bytes| String::from_utf8_lossy(bytes));
    format!("{out}{err}")
}

/// The URN of the entity `key` of `kind`.
fn urn(kind: &str, key: &str) -> String {
    let scheme = ["eawf", "://"].concat();
    format!("{scheme}ABC/{kind}/{key}")
}

/// The file the Task `key` writes.
fn file_of(key: &str) -> String {
    format!("src/{}.txt", key.to_lowercase())
}

/// The plan: each Task writes one file, which its gate looks for.
pub(super) fn plan() -> Value {
    let of = |key: &str, needs: Option<&str>, gate: String| {
        let batch = TASKS.iter().find(|(task, _)| *task == key);
        json!({
            "urn": urn("task", key),
            "batch_ref": urn("batch", batch.map_or("", |(_, batch)| batch)),
            "priority": "P1",
            "title": format!("Write the file of {key}"),
            "intent": format!("The parser needs the file of {key}."),
            "effort": "S",
            "run_purpose": "implement",
            "depends_on": needs.iter().map(|key| urn("task", key)).collect::<Vec<_>>(),
            // The folder comes first, so a worker has to tell it from a file.
            // Each Task has its own: a shared claim would put the Tasks in
            // order even if nothing looked at what they depend on.
            "write_claims": [format!("notes/{}/", key.to_lowercase()), file_of(key)],
            "gates": [{"id": "G-01", "argv": ["sh", "-c", gate]}],
            "criteria": [{
                "id": "c1",
                "text": "the file is there",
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
    };
    let holds = |key: &str| format!("grep -qx {key} {}", file_of(key));
    let [a, b, c] = TASKS.map(|(key, _)| key);
    let waits =
        format!("while [ -e \"$(git rev-parse --git-common-dir)/{HOLD}\" ]; do sleep 0.02; done");
    let batches = ["BAT-0001", "BAT-0002"].map(|key| {
        json!({
            "urn": urn("batch", key),
            "repository_ref": urn("repository", "ABC"),
            "title": format!("Deliver {key}"),
        })
    });
    json!({
        "key": "PRV-0001",
        "author": {"principal_kind": "service", "principal_id": "ABC-PLANNER"},
        "parent_key": null,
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
            "tasks": [
                of(a, None, holds(a)),
                of(b, Some(a), format!("{waits}; {} && {}", holds(a), holds(b))),
                of(c, None, holds(c)),
            ],
        },
    })
}

/// Makes a managed repository on [`BRANCH`] in `folder`, with one commit.
pub(super) fn repository(folder: &Path) -> TestResult<Repo> {
    // As it is named on Windows, where the resolved form is none that git
    // gives for the root of a repository.
    let main = if cfg!(windows) {
        folder.join("main")
    } else {
        fs::canonicalize(folder)?.join("main")
    };
    fs::create_dir_all(&main)?;
    let repo = Repo {
        main_root: main.clone(),
        class: Class::Managed,
    };
    git(
        &main,
        &["init", "--quiet", &format!("--initial-branch={BRANCH}")],
    )?;
    for (name, value) in [
        ("user.name", "eawf fixture"),
        ("user.email", ""),
        ("core.autocrlf", "false"),
        // Git's own upkeep would change the repository under the test.
        ("maintenance.auto", "false"),
    ] {
        git(&main, &["config", name, value])?;
    }
    fs::create_dir_all(repo.decisions().parent().ok_or("no parent")?)?;
    fs::write(repo.decisions(), "")?;
    fs::write(
        repo.config(),
        "schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n",
    )?;
    fs::write(main.join(".gitignore"), GITIGNORE_BLOCK)?;
    git(&main, &["add", "--all"])?;
    git(&main, &["commit", "--quiet", "-m", "before the plan"])?;
    Ok(repo)
}

/// A hub process, killed on drop.
pub(super) struct Running(pub(super) Child);

impl Drop for Running {
    fn drop(&mut self) {
        // It may have exited already; either way it is gone once wait returns.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A managed repository on [`BRANCH`] and the hub of its operator.
struct World {
    hub: Option<Running>,
    home: TestHome,
    folder: TempDir,
    repo: Repo,
    /// The commit before the plan.
    base: String,
}

impl World {
    /// Makes the repository and its Track, and starts a hub.
    fn new() -> TestResult<Self> {
        let home = TestHome::with_worker()?;
        let folder = tempfile::tempdir()?;
        let repo = repository(folder.path())?;
        let main = &repo.main_root;
        let base = git(main, &["rev-parse", "HEAD"])?;
        let mut world = Self {
            hub: None,
            home,
            folder,
            repo,
            base,
        };
        world.start()?;
        world.ok(&["repo", "add", "."])?;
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

    /// Starts a hub and waits until it answers.
    ///
    /// A process that a killed hub was just starting keeps the lock of that hub
    /// for some milliseconds. A hub that finds it taken takes itself for a
    /// second one and exits with 0, and the supervisor starts it again, as is
    /// done here.
    fn start(&mut self) -> TestResult {
        let mut hub = Running(self.home.eawfd().spawn()?);
        self.until("the hub answers", || {
            if let Some(status) = hub.0.try_wait()? {
                if !status.success() {
                    return Err(format!("the hub ended: {status}").into());
                }
                hub = Running(self.home.eawfd().spawn()?);
            }
            Ok(self.run(&["hub", "ping"])?.status.success())
        })?;
        self.hub = Some(hub);
        Ok(())
    }

    /// Kills the hub, which gets no chance to finish anything.
    fn kill(&mut self) {
        self.hub = None;
    }

    /// Runs `eawf` in the repository as the operator does in a plain terminal.
    fn run(&self, args: &[&str]) -> TestResult<Output> {
        let mut command = self.home.eawf();
        Ok(command
            .args(args)
            .current_dir(&self.repo.main_root)
            .output()?)
    }

    /// [`World::run`], failing unless it exits 0, and returns what it printed.
    fn ok(&self, args: &[&str]) -> TestResult<String> {
        let output = self.run(args)?;
        if output.status.success() {
            Ok(text(&output))
        } else {
            Err(format!("eawf {}: {}", args.join(" "), text(&output)).into())
        }
    }

    /// The JSON document `eawf --json` prints for `args`.
    fn json(&self, args: &[&str]) -> TestResult<Value> {
        let output = self.run(&[&["--json"], args].concat())?;
        serde_json::from_slice(&output.stdout)
            .map_err(|error| format!("{error}: {}", text(&output)).into())
    }

    /// Waits until `is_so`, which `what` names.
    fn until(&self, what: &str, mut is_so: impl FnMut() -> TestResult<bool>) -> TestResult {
        let deadline = Instant::now() + WAIT;
        while !is_so()? {
            if Instant::now() > deadline {
                let log = self.home.roots().hub_home.join("log").join("hub.log");
                return Err(format!(
                    "not so after {} s: {what}\nadmission: {}\n{}\n{}",
                    WAIT.as_secs(),
                    self.home
                        .queue(&self.repo.main_root)
                        .map_or_else(|error| error.to_string(), |told| told.to_string()),
                    text(&self.run(&["status"])?),
                    fs::read_to_string(log).unwrap_or_default(),
                )
                .into());
            }
            thread::sleep(POLL);
        }
        Ok(())
    }

    /// Submits the plan and gives the one answer of the operator.
    fn approve(&self) -> TestResult {
        let file = self.folder.path().join("plan.json");
        let request = json!({
            "cwd": ".",
            "idempotency_key": "submit-1",
            "proposal": plan(),
            "actor": "ABC-PLANNER",
        });
        fs::write(&file, request.to_string())?;
        let file = file.to_str().ok_or("a path of another encoding")?;
        self.ok(&["plan", "submit", "--from-spec", file])?;
        self.ok(&["question", "reply", "ACT-0001", "--pick", "approve"])?;
        Ok(())
    }

    /// The data of each record of `kind` in the log, in order.
    fn records(&self, kind: &str) -> TestResult<Vec<Value>> {
        let mut files: Vec<PathBuf> = fs::read_dir(self.repo.runtime_path(RuntimeKind::Log))?
            .map(|entry| Ok(entry?.path()))
            .collect::<TestResult<_>>()?;
        files.sort();
        let mut found = Vec::new();
        for file in files.iter().filter(|file| file.is_file()) {
            for line in fs::read_to_string(file)?.split_inclusive('\n') {
                // The hub may be in the middle of the last one.
                if !line.ends_with('\n') {
                    continue;
                }
                let mut record: Value = serde_json::from_str(line)?;
                if record["kind"] == kind {
                    found.push(record["data"].take());
                }
            }
        }
        Ok(found)
    }

    /// The data of the steps `name`, in order.
    fn steps(&self, name: &str) -> TestResult<Vec<Value>> {
        let mut steps = self.records("batch.step")?;
        steps.retain(|step| step["step"] == name);
        Ok(steps)
    }

    /// Waits until the Task `key` has its step `name`.
    fn steps_to(&self, key: &str, name: &str) -> TestResult {
        self.until(&format!("{key} is {name}"), || {
            Ok(self.steps(name)?.iter().any(|step| step["task"] == key))
        })
    }

    /// The status of the Milestone or Task `key`, as `eawf` shows it.
    fn status(&self, group: &str, key: &str) -> TestResult<String> {
        let shown = self.json(&[group, "show", key])?;
        let status = shown["result"]["record"]["status"].as_str();
        Ok(status.ok_or_else(|| shown.to_string())?.to_owned())
    }

    /// The status of the Batch `key`, as `eawf` shows it.
    fn batch_status(&self, key: &str) -> TestResult<String> {
        let shown = self.json(&["batch", "show", key])?;
        let rows = shown["result"]["rows"].as_array();
        let row = rows.and_then(|rows| rows.iter().find(|row| row["key"] == key));
        let status = row.and_then(|row| row["status"]["value"].as_str());
        Ok(status.ok_or_else(|| shown.to_string())?.to_owned())
    }

    /// The keys of the Runs, each with its status, as `eawf` lists them.
    fn runs(&self) -> TestResult<Vec<(String, String)>> {
        let shown = self.json(&["run", "list"])?;
        let rows = shown["result"]["rows"].as_array();
        let rows = rows.ok_or_else(|| shown.to_string())?.iter();
        rows.map(|row| {
            let (key, status) = (row["key"].as_str(), row["status"]["value"].as_str());
            let both = key.zip(status).ok_or_else(|| row.to_string())?;
            Ok((both.0.to_owned(), both.1.to_owned()))
        })
        .collect()
    }

    /// The status of each question that was ever asked, as `eawf` shows it.
    fn questions(&self) -> TestResult<Vec<String>> {
        let mut found = Vec::new();
        loop {
            let key = format!("ACT-{:04}", found.len() + 1);
            let shown = self.json(&["question", "show", &key])?;
            if shown["errors"][0]["code"] == "identity_not_found" {
                return Ok(found);
            }
            let all = shown["result"]["questions"].as_array();
            let one = all.and_then(|all| all.iter().find(|one| one["key"] == key.as_str()));
            let status = one.and_then(|one| one["status"].as_str());
            found.push(status.ok_or_else(|| shown.to_string())?.to_owned());
        }
    }

    /// Who starts the workers: the hub, or the operator's session, with which
    /// the hub starts neither a worker nor an auditor.
    fn driver(&self, driver: &str) -> TestResult {
        let file = self.home.roots().config.join("config.toml");
        let text = fs::read_to_string(&file)?;
        let kept = text.split("\n[dispatch]").next().unwrap_or_default();
        Ok(fs::write(
            file,
            format!("{kept}\n[dispatch]\ndriver = \"{driver}\"\n"),
        )?)
    }

    /// What a hub leaves that it should not: locks and refs of its own, the
    /// worktree and the branch of an audit, Run homes, and processes that name
    /// a folder of the test and are not the hub.
    fn leftovers(&self) -> TestResult<Vec<String>> {
        let main = &self.repo.main_root;
        let mut found = Vec::new();
        let mut folders = vec![main.join(".git")];
        while let Some(folder) = folders.pop() {
            // A lock that goes while it is looked for is none that is left.
            for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
                let (path, name) = (entry.path(), entry.file_name());
                let name = name.to_string_lossy();
                if path.is_dir() {
                    folders.push(path);
                } else if name.ends_with(".lock") || name == "locked" {
                    found.push(path.display().to_string());
                }
            }
        }
        let names = ["for-each-ref", "--format=%(refname)"];
        for name in git(main, &names)?.lines() {
            if name.starts_with("refs/eawf/") || name.contains("audit") {
                found.push(name.to_owned());
            }
        }
        for name in git(main, &["worktree", "list", "--porcelain"])?.lines() {
            // The folders above it are the machine's own and may have any name.
            let folder = name.strip_prefix("worktree ").map(Path::new);
            let folder = folder.and_then(Path::file_name).unwrap_or_default();
            if name.starts_with("locked") || folder.to_string_lossy().starts_with("audit-") {
                found.push(name.to_owned());
            }
        }
        let mut homes = vec![self.home.roots().hub_home.join("runs")];
        while let Some(folder) = homes.pop() {
            for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
                if entry.file_name().to_string_lossy().starts_with("RUN-") {
                    found.push(entry.path().display().to_string());
                } else if entry.path().is_dir() {
                    homes.push(entry.path());
                }
            }
        }
        found.extend(self.processes()?);
        Ok(found)
    }

    /// The command line of each process but the hub that names a folder of the
    /// test.
    #[cfg(unix)]
    fn processes(&self) -> TestResult<Vec<String>> {
        let hub = self.hub.as_ref().map(|hub| hub.0.id().to_string());
        let output = eawf_layout::process::command("ps")
            .args(["-A", "-ww", "-o", "pid=,args="])
            .output()?;
        if !output.status.success() {
            return Err(text(&output).into());
        }
        let folders = [self.home.path(), self.folder.path()].map(|at| at.display().to_string());
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| folders.iter().any(|folder| line.contains(folder)))
            .filter(|line| line.split_whitespace().next() != hub.as_deref())
            .map(str::to_owned)
            .collect())
    }

    /// No system tool of Windows lists command lines.
    #[cfg(windows)]
    fn processes(&self) -> TestResult<Vec<String>> {
        Ok(Vec::new())
    }

    /// Checks that `eawf` shows the Batches of the Milestone and the priority of
    /// each Task as the plan states them.
    fn is_as_planned(&self) -> TestResult {
        let shown = self.json(&["milestone", "show", "MLS-0001"])?;
        let batches = &shown["result"]["record"]["detail"]["milestone"]["batches"];
        assert_eq!(batches, &json!(["BAT-0001", "BAT-0002"]), "{shown}");
        for (task, _) in TASKS {
            let shown = self.json(&["task", "show", task])?;
            let priority = &shown["result"]["record"]["detail"]["task"]["priority"];
            assert_eq!(priority, "P1", "{shown}");
        }
        Ok(())
    }

    /// Waits until both Batches are COMPLETED and checks all that the operator
    /// can see of them, and that nothing was done twice.
    fn is_closed(&self) -> TestResult {
        self.until("both Batches are COMPLETED", || {
            Ok(self.batch_status("BAT-0001")? == "COMPLETED"
                && self.batch_status("BAT-0002")? == "COMPLETED")
        })?;
        for (task, _) in TASKS {
            assert_eq!(self.status("task", task)?, "COMPLETED", "{task}");
        }
        // It waits to be shipped.
        assert_eq!(self.status("milestone", "MLS-0001")?, "ACTIVE");
        self.is_as_planned()?;

        let landed = self.commits()?;
        self.is_proved(&landed)?;

        assert_eq!(
            self.questions()?,
            ["SEALED"],
            "the plan is all that was asked"
        );
        assert_eq!(self.records("plan.applied")?.len(), 1);
        for kind in ["notice", "run.error", "finding.recorded"] {
            let found = self.records(kind)?;
            assert!(found.is_empty(), "{kind}: {found:?}");
        }
        self.until("nothing is left over", || Ok(self.leftovers()?.is_empty()))
            .map_err(|error| format!("{:?}\n{error}", self.leftovers()).into())
    }

    /// Checks the commits of the Milestone branch, one for each Task, and
    /// returns their names.
    fn commits(&self) -> TestResult<Vec<String>> {
        let main = &self.repo.main_root;
        assert_eq!(git(main, &["branch", "--show-current"])?, BRANCH);
        let range = format!("{}..HEAD", self.base);
        let names = git(main, &["rev-list", "--reverse", &range])?;
        let names: Vec<String> = names.lines().map(str::to_owned).collect();
        assert_eq!(names.len(), TASKS.len(), "{names:?}");
        let mut parent = &self.base;
        for (name, (task, batch)) in names.iter().zip(TASKS) {
            assert_eq!(&git(main, &["rev-parse", &format!("{name}^@")])?, parent);
            assert_eq!(
                git(main, &["log", "-1", "--format=%s", name])?,
                format!("Write the file of {task}")
            );
            assert_eq!(
                git(main, &["log", "-1", "--format=%(trailers)", name])?,
                format!("Batch: {batch}\nTask: {task}")
            );
            assert_eq!(
                git(main, &["show", "--format=", "--name-status", name])?,
                format!("A\t{}", file_of(task))
            );
            parent = name;
        }
        assert_eq!(git(main, &["status", "--porcelain"])?, "");
        for (task, _) in TASKS {
            let written = fs::read_to_string(main.join(file_of(task)))?;
            assert_eq!(written, format!("{task}\n"));
        }
        Ok(names)
    }

    /// Checks that each Task has one Run, whose commit passed its gate and
    /// became its commit in `landed`, that each Batch has one audit, of its
    /// last commit, and that each of these Runs has one evidence row for each
    /// criterion whose gate it ran.
    fn is_proved(&self, landed: &[String]) -> TestResult {
        let of = |step: &Value, name: &str| step[name].as_str().unwrap_or_default().to_owned();
        let mut workers = Vec::new();
        for name in ["dispatched", "reported", "committed", "gated", "landed"] {
            let steps = self.steps(name)?;
            let tasks: Vec<&Value> = steps.iter().map(|step| &step["task"]).collect();
            assert_eq!(tasks, TASKS.map(|(task, _)| task), "{name}");
            let runs: Vec<String> = steps.iter().map(|step| of(step, "run")).collect();
            if workers.is_empty() {
                // Each Task starts from the landed work of the one before it.
                let heads: Vec<String> =
                    steps.iter().map(|step| of(&step["ref"], "head")).collect();
                let before = [std::slice::from_ref(&self.base), &landed[..2]].concat();
                assert_eq!(heads, before);
                workers = runs;
            } else {
                assert_eq!(runs, workers, "{name}");
            }
        }
        let commits = |name: &str, field: &str| -> TestResult<Vec<String>> {
            let steps = self.steps(name)?;
            Ok(steps.iter().map(|step| of(&step["ref"], field)).collect())
        };
        // Landing makes a commit of its own from the one that passed the gate.
        let committed = commits("committed", "sha")?;
        assert_eq!(commits("gated", "commit")?, committed);
        assert_eq!(commits("landed", "source")?, committed);
        assert_eq!(commits("landed", "sha")?, landed);

        let audits = self.steps("audited")?;
        let audited: Vec<_> = audits
            .iter()
            .map(|step| (of(step, "batch"), of(&step["ref"], "commit")))
            .collect();
        let expected = [("BAT-0001", &landed[1]), ("BAT-0002", &landed[2])]
            .map(|(batch, commit)| (batch.to_owned(), commit.clone()));
        assert_eq!(audited, expected);
        for step in &audits {
            assert_eq!(step["ref"]["verdict"], "pass", "{step}");
        }

        let auditors: Vec<String> = audits.iter().map(|step| of(step, "run")).collect();
        let mut runs: Vec<String> = [&workers[..], &auditors].concat();
        runs.sort();
        let runs: Vec<_> = runs
            .into_iter()
            .map(|run| (run, "COMPLETED".to_owned()))
            .collect();
        assert_eq!(self.runs()?, runs, "the workers and the auditors alone");

        let mut expected = Vec::new();
        for ((task, batch), worker) in TASKS.iter().zip(&workers) {
            let audit = audits.iter().find(|step| step["batch"] == *batch);
            let auditor = audit.map(|step| of(step, "run")).ok_or("no audit")?;
            for run in [worker, &auditor] {
                let file = self.repo.local(LocalKind::Evidence)?.join(run).join(task);
                expected.push((format!("{task} c1"), file.join("G-01.txt")));
            }
        }
        let mut evidence = Vec::new();
        for row in self.records("criterion.evidence")? {
            let file = self.repo.main_root.join(of(&row, "path"));
            let text = fs::read_to_string(&file)?;
            assert!(text.contains("\nresult: exit 0\n"), "{text}");
            evidence.push((
                format!("{} {}", of(&row, "task"), of(&row, "criterion")),
                file,
            ));
        }
        expected.sort();
        evidence.sort();
        assert_eq!(evidence, expected);
        Ok(())
    }

    /// Waits until the Task A is stopped by the jail this machine lacks and
    /// checks that the operator is told so, with nothing committed.
    ///
    /// Where a worker has a jail and a pre-commit hook has none, the work is
    /// there and its commit was refused, which the hub asks about. Where the
    /// worker has none either, no Run starts, and a notice says why.
    fn is_stopped_by_the_jail(&self) -> TestResult {
        let (a, _) = TASKS[0];
        let told = || Ok::<_, Box<dyn Error>>(text(&self.run(&["status"])?));
        self.until("the jail stops A", || {
            Ok(self.questions()?.len() == 2 || told()?.contains("jail_unavailable"))
        })?;
        let runs = self.runs()?;
        if cfg!(target_os = "linux") {
            assert!(runs.is_empty(), "{runs:?}");
        } else if cfg!(target_os = "macos") {
            assert!(!runs.is_empty(), "the worker has a jail on macOS");
        }
        if let Some((run, _)) = runs.first() {
            assert_eq!(runs, [(run.clone(), "COMPLETED".to_owned())]);
            self.until("the hub asks about A", || {
                Ok(self.questions()? == ["SEALED", "WAITING"])
            })?;
            assert_eq!(self.status("task", a)?, "FAILED");
            let shown = self.json(&["run", "show", run])?.to_string();
            assert!(shown.contains("jail_unavailable"), "{shown}");
            let asked = self.json(&["question", "show", "ACT-0002"])?.to_string();
            assert!(
                asked.contains(a) && asked.contains("jail_unavailable"),
                "{asked}"
            );
        } else {
            assert_eq!(self.questions()?, ["SEALED"]);
            assert_eq!(self.status("task", a)?, "PLANNED");
            let told = told()?;
            let why = format!("{a} waits for a worker: jail_unavailable");
            assert!(told.contains(&why), "{told}");
        }
        assert_eq!(self.batch_status("BAT-0001")?, "ACTIVE");
        assert_eq!(self.batch_status("BAT-0002")?, "PLANNED");
        self.is_as_planned()?;
        assert!(self.steps("committed")?.is_empty());
        let main = &self.repo.main_root;
        assert_eq!(git(main, &["rev-parse", "HEAD"])?, self.base);
        assert_eq!(git(main, &["status", "--porcelain"])?, "");
        Ok(())
    }

    /// Dispatches the Task A as the operator and checks that they are told how
    /// much memory there is and how much a worker needs.
    fn is_refused_for_memory(&self) -> TestResult {
        let (a, _) = TASKS[0];
        let output = self.run(&["run", "dispatch", a])?;
        let told = text(&output);
        assert_eq!(output.status.code(), Some(3), "{told}");
        for part in [
            "run_admission_refused: available ",
            " MB, reserve ",
            "estimate ",
        ] {
            assert!(told.contains(part), "{told}");
        }
        println!("the operator reads: {told}");
        Ok(())
    }

    /// Waits until the Run of the Task A waits for memory and checks that the
    /// plan is applied with its one answer and that no worker was started.
    fn is_kept_waiting(&self) -> TestResult {
        let main = &self.repo.main_root;
        short_memory::is_told(&self.home, main)?;
        let queued = (short_memory::FIRST.to_owned(), "QUEUED".to_owned());
        assert_eq!(self.runs()?, [queued]);
        assert_eq!(self.questions()?, ["SEALED"]);
        assert_eq!(self.records("plan.applied")?.len(), 1);
        for kind in ["run.open", "run.launch", "run.error"] {
            let found = self.records(kind)?;
            assert!(found.is_empty(), "{kind}: {found:?}");
        }
        assert_eq!(self.status("milestone", "MLS-0001")?, "ACTIVE");
        assert_eq!(self.batch_status("BAT-0001")?, "ACTIVE");
        assert_eq!(self.batch_status("BAT-0002")?, "PLANNED");
        self.is_as_planned()?;
        let told = self.ok(&["status"])?;
        let why = format!("the Run of {} waits to start", TASKS[0].0);
        assert!(told.contains(&why), "{told}");
        assert_eq!(git(main, &["rev-parse", "HEAD"])?, self.base);
        assert_eq!(git(main, &["status", "--porcelain"])?, "");
        self.until("nothing is left over", || Ok(self.leftovers()?.is_empty()))
            .map_err(|error| format!("{:?}\n{error}", self.leftovers()).into())
    }
}

/// Whether this machine has the jail that a worker runs in. A hub looks for it
/// before it looks at the memory.
fn has_worker_jail() -> bool {
    cfg!(target_os = "macos") || has_hook_jail()
}

/// Whether this machine has the jail that commits and gates run in.
fn has_hook_jail() -> bool {
    cfg!(target_os = "linux") && Path::new("/usr/bin/bwrap").is_file()
}

#[test]
fn plan_to_closed() -> TestResult {
    let world = World::new()?;
    let is_short = has_worker_jail() && short_memory::is_short()?;
    world.approve()?;
    if is_short {
        world.is_kept_waiting()
    } else if has_hook_jail() {
        world.is_closed()
    } else {
        world.is_stopped_by_the_jail()
    }
}

#[test]
fn plan_to_closed_restart() -> TestResult {
    let mut world = World::new()?;
    if has_worker_jail() && short_memory::is_short()? {
        // The operator dispatches A, as only a dispatch of their own is
        // refused in words; the next hub has the Run from the log alone.
        world.driver("session")?;
        world.approve()?;
        world.is_refused_for_memory()?;
        world.is_kept_waiting()?;
        world.kill();
        world.driver("hub")?;
        world.start()?;
        return world.is_kept_waiting();
    }
    let (b, _) = TASKS[1];
    let hold = world.repo.main_root.join(".git").join(HOLD);
    fs::write(&hold, "")?;
    world.approve()?;
    if !has_hook_jail() {
        world.is_stopped_by_the_jail()?;
        world.kill();
        world.start()?;
        return world.is_stopped_by_the_jail();
    }

    world.steps_to(b, "committed")?;
    world.kill();
    assert_eq!(world.steps("gated")?.len(), 1, "only A passed its gate");
    fs::remove_file(hold)?;
    // The hub still gates and lands B for a session, and starts no auditor,
    // so the next stop comes before the audit and not somewhere in it.
    world.driver("session")?;
    world.start()?;

    world.steps_to(b, "landed")?;
    world.kill();
    world.driver("hub")?;
    world.start()?;

    world.is_closed()
}
