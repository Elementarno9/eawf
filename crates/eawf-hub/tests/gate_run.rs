//! The gates of a Task as the hub runs them over a commit, with no live Run:
//! what they leave as evidence, that each finds the worktree as the commit has
//! it, and that none runs without a jail.
//!
//! Gates run on Linux only. These tests start them with the jail off and show
//! what the hub does around a gate; what the jail keeps from one is shown beside
//! the supervisor, whose ignored tests the gate jobs run.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use eawf_git::worktree::TaskWorktree;
use eawf_hub::jail::egress::Egress;
use eawf_hub::jail::gates::{GATE_LIMIT, GateError, GateSettings, Proof, run_gates};
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{RepoState, Repos, Settings};
use eawf_hub::resolve::repo_for;
use eawf_hub::server::{Hub, HubParts};
use eawf_hub::transport::PeerIdentity;
use eawf_hub::worker::supervise::Workers;
use eawf_jail::activity::Activity;
use eawf_jail::policy::Profile;
use eawf_layout::{Class, GITIGNORE_BLOCK, Instance, Repo};
use eawf_store::log::NewRecord;
use eawf_store::record::{Body, GatedRef, ObjectId, Payload, PlanApplied, WriterInfo};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

const TASK: &str = "ABC-0001";

const BATCH: &str = "BAT-0001";

const RUN: &str = "RUN-00000001";

/// What the commit's own rules ignore.
const IGNORED: &str = "target/\n*.log\n";

/// `git <args>` in `dir`, its standard output.
fn git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = eawf_layout::process::command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        let printed = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git {} failed: {printed}", args.join(" ")).into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

/// A repository whose plan holds ABC-0001 with the gates and the criteria of a
/// test, that Task's worktree, and the workers of a hub with the jail on.
struct Fixture {
    _root: TempDir,
    base: PathBuf,
    repo: Repo,
    tree: TaskWorktree,
    state: Arc<RepoState>,
    workers: Workers,
}

impl Fixture {
    /// A fixture whose Task has no gate yet; [`Fixture::plan`] gives it some.
    async fn new() -> Result<Self, Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        // git cannot add a linked worktree under a Windows `\\?\` path.
        let base = Repo::without_verbatim_prefix(fs::canonicalize(root.path())?);
        let main = base.join("main");
        fs::create_dir_all(&main)?;
        git(&main, &["init", "--quiet", "--initial-branch=feature/abc"])?;
        for (name, value) in [
            ("user.name", "eawf fixture"),
            ("user.email", ""),
            ("core.autocrlf", "false"),
        ] {
            git(&main, &["config", name, value])?;
        }
        let repo = Repo {
            main_root: main.clone(),
            class: Class::Managed,
        };
        let decisions = repo.decisions();
        fs::create_dir_all(decisions.parent().ok_or("no parent")?)?;
        fs::write(decisions, "")?;
        fs::write(
            repo.config(),
            "schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n",
        )?;
        fs::write(
            main.join(".gitignore"),
            format!("{GITIGNORE_BLOCK}{IGNORED}"),
        )?;
        for file in ["src/a", "src/deep/b", "docs/page"] {
            let path = main.join(file);
            fs::create_dir_all(path.parent().ok_or("no parent")?)?;
            fs::write(path, format!("the text of {file}\n"))?;
        }
        git(&main, &["add", "--all"])?;
        // A repository of its own, of which a worktree has the empty folder.
        let gitlink = format!("160000,{},vendor", "1".repeat(40));
        git(&main, &["update-index", "--add", "--cacheinfo", &gitlink])?;
        git(&main, &["commit", "--quiet", "-m", "managed tree"])?;
        let common_dir = main.join(".git");
        let entry = RepoEntry {
            code: "ABC".parse()?,
            repo_id: repo_id(&common_dir)?,
            main_root: main.clone(),
            common_dir: Some(common_dir),
            workspace: None,
            registered_at: "2026-01-01T00:00:00Z".parse()?,
        };
        let home = base.join("hub");
        fs::create_dir_all(&home)?;
        Registry {
            repos: [("ABC".to_owned(), entry)].into_iter().collect(),
            ..Registry::default()
        }
        .write(&home.join(REGISTRY_FILE))?;
        // A recovery test of any run on this host stops the scopes of the
        // instance the other tests share.
        let instance = Instance::parse(&format!("gates-{}", std::process::id()))?;
        let identity = Identity::running(instance.clone(), home);
        let mut workers = Workers::host(&identity);
        workers.operator_home = base.join("operator");
        workers.user_config = base.join("config.toml");
        workers.claude_token = base.join("token");
        workers.env.clear();
        fs::create_dir_all(&workers.operator_home)?;
        let settings = Settings::new(WriterInfo {
            version: env!("CARGO_PKG_VERSION").parse()?,
            instance,
        });
        let hub = Arc::new(Hub::new(HubParts::new(
            PeerIdentity::Uid(0),
            Repos::new(settings),
            RegistryTask::load(identity),
        )));
        let state = repo_for(&hub, &main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let tree = eawf_git::worktree::ensure(&main, &repo.worktree("abc-0001"), &TASK.parse()?)?;
        Ok(Self {
            _root: root,
            base,
            repo,
            tree,
            state,
            workers,
        })
    }

    /// Plans the Task with `gates`, the ids and command lines, and `criteria`,
    /// the ids with the gates each names.
    async fn plan(&self, gates: &[(&str, &[&str])], criteria: &[(&str, &[&str])]) -> TestResult {
        self.plan_task(TASK, gates, criteria).await
    }

    /// [`Fixture::plan`] for the Task `task` of the same Batch.
    async fn plan_task(
        &self,
        task: &str,
        gates: &[(&str, &[&str])],
        criteria: &[(&str, &[&str])],
    ) -> TestResult {
        let gates: Vec<Value> = gates
            .iter()
            .map(|(id, argv)| json!({"id": id, "argv": argv}))
            .collect();
        let criteria: Vec<Value> = criteria
            .iter()
            .map(|(id, gates)| json!({"id": id, "text": "it works", "gate_ids": gates}))
            .collect();
        let applied: PlanApplied = serde_json::from_value(json!({
            "plan": "PRV-0001",
            "milestone": {
                "key": "MLS-0001", "track": "TRK-CORE", "title": "m", "description": "",
                "status": "ACTIVE", "branch": "feature/abc", "base": self.head()?.as_str(),
            },
            "batches": [{
                "key": BATCH, "milestone": "MLS-0001", "status": "ACTIVE", "title": "b",
            }],
            "tasks": [{
                "key": task, "title": "t", "kind": "feature", "origin": null, "intent": "i",
                "criteria": criteria, "write_claims": ["src"],
                "batch": BATCH, "gates": gates, "status": "RUNNING",
            }],
            "cancelled": [],
        }))?;
        self.state
            .submit(NewRecord {
                actor: "hub".to_owned(),
                body: Body::PlanApplied(Box::new(applied)),
            })?
            .await?;
        Ok(())
    }

    /// Where the Task branch is.
    fn head(&self) -> Result<ObjectId, Box<dyn Error>> {
        let branch = format!("refs/heads/{}", self.tree.branch);
        let head = git(&self.repo.main_root, &["rev-parse", &branch])?;
        Ok(ObjectId::try_from(head.trim().to_owned())?)
    }

    fn proof(&self) -> Result<Proof, Box<dyn Error>> {
        Ok(Proof {
            task: TASK.parse()?,
            run: RUN.parse()?,
            commit: self.head()?,
            tree: self.tree.clone(),
            settings: GateSettings {
                activity: Activity::Implement,
                profile: Profile::Standard,
                egress: Egress {
                    git_remote: Vec::new(),
                    granted: Vec::new(),
                    gate_granted: Vec::new(),
                },
                folders: Vec::new(),
            },
            limit: GATE_LIMIT,
        })
    }

    async fn run(&self) -> Result<Result<GatedRef, GateError>, Box<dyn Error>> {
        let proof = self.proof()?;
        Ok(run_gates(&self.workers, &self.state, &proof, std::future::pending()).await)
    }

    /// The evidence rows of every criterion, oldest first.
    fn evidence_rows(&self) -> Result<Vec<Value>, Box<dyn Error>> {
        let mut found = Vec::new();
        for record in eawf_store::committed::read(&self.repo)?.state {
            if let Payload::Inline(Body::CriterionEvidence(row)) = record.payload {
                found.push(serde_json::to_value(row)?);
            }
        }
        Ok(found)
    }
}

/// A shell script that notes in `file` that it ran.
fn noting(file: &Path) -> String {
    format!("echo ran >> '{}'", file.display())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gate_run_passes_a_task_that_declares_no_gate() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.plan(&[], &[("c1", &[])]).await?;
    let gated = fixture.run().await??;
    assert!(gated.passed && gated.failed.is_empty(), "{gated:?}");
    assert_eq!(gated.commit, Some(fixture.head()?));
    assert!(fixture.evidence_rows()?.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gate_jail_that_cannot_be_made_starts_no_gate() -> TestResult {
    let mut fixture = Fixture::new().await?;
    let ran = fixture.base.join("ran");
    let gate = noting(&ran);
    fixture
        .plan(&[("G-01", &["sh", "-c", &gate])], &[("c1", &["G-01"])])
        .await?;
    fixture.workers = without_a_jail(fixture.workers);

    let error = fixture.run().await?.err().ok_or("the gates ran")?;

    assert!(matches!(error, GateError::Jail(_)), "{error}");
    assert!(
        error.to_string().starts_with("jail_unavailable: "),
        "{error}"
    );
    assert!(!ran.exists());
    assert!(fixture.evidence_rows()?.is_empty());
    Ok(())
}

/// The workers of a host that has the relay and no jail program.
#[cfg(target_os = "linux")]
fn without_a_jail(mut workers: Workers) -> Workers {
    workers.relay = std::env::current_exe().unwrap_or_default();
    workers.bwrap = workers.runs.join("no-bwrap");
    workers
}

/// The workers of a host whose jail runs no gate.
#[cfg(not(target_os = "linux"))]
fn without_a_jail(workers: Workers) -> Workers {
    workers
}

#[cfg(target_os = "linux")]
mod linux {
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::time::{Duration, Instant, SystemTime};

    use eawf_hub::jail::gates::prove;
    use eawf_hub::journal;
    use eawf_jail::Confinement;
    use eawf_layout::{LocalKind, RuntimeKind};
    use eawf_store::log::sha256_hex;
    use eawf_store::record::{
        BatchStepDone, CommittedRef, DispatchedRef, ReportedRef, RequestStamp, Verdict,
    };

    use super::*;

    /// The longest a test waits for a process to come to a point.
    const PATIENCE: Duration = Duration::from_secs(30);

    /// A fixture whose gates start with no jail around them.
    async fn unjailed() -> Result<Fixture, Box<dyn Error>> {
        let mut fixture = Fixture::new().await?;
        fixture.workers.confinement = Confinement::Off;
        Ok(fixture)
    }

    impl Fixture {
        /// Plans the Task with `gates`, the ids and shell scripts, all named
        /// by the criterion `c1`.
        async fn scripts(&self, gates: &[(&str, &str)]) -> TestResult {
            let argv: Vec<[&str; 3]> = gates.iter().map(|gate| ["sh", "-c", gate.1]).collect();
            let ids: Vec<&str> = gates.iter().map(|gate| gate.0).collect();
            let gates: Vec<(&str, &[&str])> = ids
                .iter()
                .zip(&argv)
                .map(|(id, argv)| (*id, &argv[..]))
                .collect();
            self.plan(&gates, &[("c1", &ids)]).await
        }

        /// The data of each record of `kind` in the run stream.
        fn records(&self, kind: &str) -> Result<Vec<Value>, Box<dyn Error>> {
            let mut found = Vec::new();
            for file in fs::read_dir(self.repo.runtime_path(RuntimeKind::Log))? {
                let file = file?.path();
                let name = file.file_name().unwrap_or_default().to_string_lossy();
                if !name.starts_with("run-") {
                    continue;
                }
                for line in fs::read_to_string(&file)?.lines() {
                    let mut record: Value = serde_json::from_str(line)?;
                    if record["kind"] == kind {
                        found.push(record["data"].take());
                    }
                }
            }
            Ok(found)
        }

        fn path(&self, file: &str) -> PathBuf {
            self.tree.path.join(file)
        }

        fn write(&self, file: &str, text: &str) -> TestResult {
            let path = self.path(file);
            fs::create_dir_all(path.parent().ok_or("no parent")?)?;
            Ok(fs::write(path, text)?)
        }

        fn mode(&self, file: &str, mode: u32) -> TestResult {
            let mode = fs::Permissions::from_mode(mode);
            Ok(fs::set_permissions(self.path(file), mode)?)
        }

        fn git(&self, args: &[&str]) -> Result<String, Box<dyn Error>> {
            git(&self.tree.path, args)
        }

        fn evidence_folder(&self) -> Result<PathBuf, Box<dyn Error>> {
            Ok(self.repo.local(LocalKind::Evidence)?.join(RUN).join(TASK))
        }

        /// The names and texts of the evidence files.
        fn evidence(&self) -> Result<Vec<(String, String)>, Box<dyn Error>> {
            let mut found = Vec::new();
            for file in fs::read_dir(self.evidence_folder()?)? {
                let file = file?;
                let name = file.file_name().to_string_lossy().into_owned();
                found.push((name, fs::read_to_string(file.path())?));
            }
            found.sort();
            Ok(found)
        }

        /// The evidence of the gate `id`.
        fn evidence_of(&self, id: &str) -> Result<String, Box<dyn Error>> {
            let file = self.evidence_folder()?.join(format!("{id}.txt"));
            Ok(fs::read_to_string(file)?)
        }

        /// Runs the gates and returns the ids of those that failed.
        async fn failed(&self) -> Result<Vec<String>, Box<dyn Error>> {
            let gated = self.run().await??;
            assert_eq!(gated.passed, gated.failed.is_empty());
            assert_eq!(gated.commit, Some(self.head()?));
            Ok(gated.failed)
        }

        /// Asserts that the branch and the worktree are at `commit` and that
        /// the worktree holds nothing git would name, seen through an index of
        /// the test's own that has no mark of the other one.
        fn assert_as_committed(&self, commit: &ObjectId, about: &str) -> TestResult {
            assert_eq!(self.head()?, *commit, "{about}");
            assert_eq!(
                self.git(&["symbolic-ref", "HEAD"])?.trim(),
                format!("refs/heads/{}", self.tree.branch),
                "{about}"
            );
            let index = tempfile::tempdir()?;
            let run = |args: &[&str]| -> Result<String, Box<dyn Error>> {
                let output = eawf_layout::process::command("git")
                    .arg("-C")
                    .arg(&self.tree.path)
                    .args(args)
                    .env("GIT_INDEX_FILE", index.path().join("index"))
                    .stdin(Stdio::null())
                    .output()?;
                assert!(output.status.success(), "{about}: {output:?}");
                Ok(String::from_utf8(output.stdout)?)
            };
            run(&["read-tree", "--no-sparse-checkout", commit.as_str()])?;
            let status = run(&["status", "--porcelain=v1", "--untracked-files=all"])?;
            assert_eq!(status, "", "{about}");
            Ok(())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_run_records_evidence_for_each_criterion_that_names_a_gate() -> TestResult {
        let fixture = unjailed().await?;
        fixture
            .plan(
                &[
                    ("G-01", &["sh", "-c", "echo out; echo err >&2"]),
                    ("G-02", &["echo", "second gate"]),
                ],
                &[("c1", &["G-01"]), ("c2", &["G-02"]), ("c3", &[])],
            )
            .await?;
        let commit = fixture.head()?;
        for step in [
            BatchStepDone::Dispatched(DispatchedRef {
                provider_session: "session".to_owned(),
                head: Some(commit.clone()),
                had_changes: false,
            }),
            BatchStepDone::Reported(ReportedRef {
                verdict: Verdict::Pass,
            }),
            BatchStepDone::Committed(CommittedRef {
                sha: commit.clone(),
                tree: commit.clone(),
            }),
        ] {
            let (task, run) = (Some(TASK.parse()?), Some(RUN.parse()?));
            journal::append(&fixture.state, BATCH.parse()?, task, run, step).await?;
        }

        let gated = prove(
            &fixture.workers,
            &fixture.state,
            BATCH.parse()?,
            &fixture.proof()?,
            std::future::pending(),
        )
        .await?;

        assert!(gated.passed && gated.failed.is_empty(), "{gated:?}");
        let steps = fixture.records("batch.step")?;
        let last = steps.last().ok_or("no step")?;
        assert_eq!(last["step"], "gated");
        assert_eq!(
            last["ref"],
            json!({"commit": commit.as_str(), "passed": true})
        );
        let evidence = fixture.evidence()?;
        let names: Vec<&str> = evidence.iter().map(|file| file.0.as_str()).collect();
        assert_eq!(names, ["G-01.txt", "G-02.txt"]);
        let first = &evidence[0].1;
        let head = "argv: [\"sh\",\"-c\",\"echo out; echo err >&2\"]\nresult: exit 0\nduration: ";
        assert!(first.starts_with(head), "{first}");
        assert!(
            first.contains("out\n") && first.contains("err\n"),
            "{first}"
        );
        let rows = fixture.evidence_rows()?;
        assert_eq!(rows.len(), 2, "{rows:?}");
        for (row, (criterion, (_, text))) in rows.iter().zip(["c1", "c2"].iter().zip(&evidence)) {
            assert_eq!(row["task"], TASK);
            assert_eq!(row["criterion"], *criterion);
            let sha256 = format!("sha256:{}", sha256_hex(text.as_bytes()));
            assert_eq!(row["sha256"], sha256);
            let path = row["path"].as_str().ok_or("no path")?;
            let cited = fixture.repo.main_root.join(path);
            assert_eq!(fs::read_to_string(cited)?, *text);
        }
        Ok(())
    }

    /// An audit runs the gates of every Task of its Batch in one Run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_run_keeps_apart_the_evidence_of_two_tasks_with_one_gate_id() -> TestResult {
        let fixture = unjailed().await?;
        let tasks = [(TASK, "first"), ("ABC-0002", "second")];
        for (task, printed) in tasks {
            fixture
                .plan_task(task, &[("G-01", &["echo", printed])], &[("c1", &["G-01"])])
                .await?;
        }
        for (task, _) in tasks {
            let mut proof = fixture.proof()?;
            proof.task = task.parse()?;
            let pending = std::future::pending();
            let gated = run_gates(&fixture.workers, &fixture.state, &proof, pending).await?;
            assert!(gated.passed, "{gated:?}");
        }

        let rows = fixture.evidence_rows()?;
        assert_eq!(rows.len(), 2, "{rows:?}");
        for (row, (task, printed)) in rows.iter().zip(tasks) {
            assert_eq!(row["task"], task);
            let path = row["path"].as_str().ok_or("no path")?;
            let folder = format!("/{RUN}/{task}/G-01.txt");
            assert!(path.ends_with(&folder), "{path}");
            let text = fs::read_to_string(fixture.repo.main_root.join(path))?;
            assert!(text.ends_with(&format!("output:\n{printed}\n")), "{text}");
            let sha256 = format!("sha256:{}", sha256_hex(text.as_bytes()));
            assert_eq!(row["sha256"], sha256);
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_run_goes_on_after_a_gate_that_failed_and_names_it() -> TestResult {
        let fixture = unjailed().await?;
        fixture
            .scripts(&[("G-01", "echo why; exit 3"), ("G-02", "echo ok")])
            .await?;
        assert_eq!(fixture.failed().await?, ["G-01"]);
        let first = fixture.evidence_of("G-01")?;
        assert!(first.contains("\nresult: exit 3\n") && first.ends_with("why\n"));
        assert!(fixture.evidence_of("G-02")?.contains("\nresult: exit 0\n"));
        assert_eq!(fixture.evidence_rows()?.len(), 2);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_run_fails_a_gate_that_a_signal_ended() -> TestResult {
        let fixture = unjailed().await?;
        fixture.scripts(&[("G-01", "kill -9 $$")]).await?;
        assert_eq!(fixture.failed().await?, ["G-01"]);
        let text = fixture.evidence_of("G-01")?;
        assert!(text.contains("\nresult: ended by a signal\n"), "{text}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_run_starts_a_gate_two_criteria_name_once() -> TestResult {
        let fixture = unjailed().await?;
        let ran = fixture.base.join("ran");
        let gate = noting(&ran);
        fixture
            .plan(
                &[("G-01", &["sh", "-c", &gate])],
                &[("c1", &["G-01"]), ("c2", &["G-01"])],
            )
            .await?;
        assert!(fixture.failed().await?.is_empty());
        assert_eq!(fs::read_to_string(ran)?, "ran\n");
        let rows = fixture.evidence_rows()?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["path"], rows[1]["path"]);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_run_fails_a_gate_whose_program_is_missing_and_says_so() -> TestResult {
        let fixture = unjailed().await?;
        fixture
            .plan(&[("G-01", &["no-such-program"])], &[("c1", &["G-01"])])
            .await?;
        assert_eq!(fixture.failed().await?, ["G-01"]);
        let text = fixture.evidence_of("G-01")?;
        assert!(text.contains("\nresult: not started: "), "{text}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_run_keeps_the_evidence_of_a_hostile_id_in_its_folder() -> TestResult {
        let fixture = unjailed().await?;
        fixture
            .scripts(&[("../../../escaped", "true"), ("/escaped", "true")])
            .await?;
        assert!(fixture.failed().await?.is_empty());
        let names: Vec<String> = fixture.evidence()?.into_iter().map(|file| file.0).collect();
        assert_eq!(names, ["%2fescaped.txt", "..%2f..%2f..%2fescaped.txt"]);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_run_refuses_a_commit_the_branch_is_not_at() -> TestResult {
        let fixture = unjailed().await?;
        fixture.scripts(&[("G-01", "true")]).await?;
        let old = fixture.proof()?;
        fixture.write("src/a", "new\n")?;
        fixture.git(&["commit", "--quiet", "--no-verify", "-a", "-m", "work"])?;
        fixture.write("src/a", "newer\n")?;

        let pending = std::future::pending();
        let gated = run_gates(&fixture.workers, &fixture.state, &old, pending).await;

        assert!(
            matches!(gated, Err(GateError::HeadMoved { .. })),
            "{gated:?}"
        );
        assert_eq!(fs::read_to_string(fixture.path("src/a"))?, "newer\n");
        assert!(!fixture.evidence_folder()?.exists());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_jail_passes_shell_metacharacters_on_as_arguments() -> TestResult {
        let printed = "$(touch planted) `touch planted`; touch planted | cat > planted && *";
        let fixture = unjailed().await?;
        fixture
            .plan(&[("G-01", &["echo", printed])], &[("c1", &["G-01"])])
            .await?;
        assert!(fixture.failed().await?.is_empty());
        let text = fixture.evidence_of("G-01")?;
        assert!(text.ends_with(&format!("output:\n{printed}\n")), "{text}");
        assert!(!fixture.path("planted").exists());
        Ok(())
    }

    /// The gate passes as long as the hidden folder is there.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_run_removes_a_folder_that_hides_itself_so_the_gate_fails() -> TestResult {
        let fixture = unjailed().await?;
        fixture
            .scripts(&[("G-01", "test -e hidden/passes")])
            .await?;
        fixture.write("hidden/.gitignore", "*\n")?;
        fixture.write("hidden/passes", "")?;
        assert_eq!(fixture.git(&["status", "--porcelain"])?, "");
        assert_eq!(fixture.failed().await?, ["G-01"]);
        assert!(!fixture.path("hidden").exists());
        Ok(())
    }

    /// What a worker can leave in its worktree, and the name of it.
    type Leaves = (&'static str, fn(&Fixture, &Path) -> TestResult);

    /// The path is a folder outside the worktree with files like those of
    /// `src`.
    const LEFT: [Leaves; 19] = [
        ("a changed tracked rule file", |fixture, _| {
            fixture.write(".gitignore", "*\n")?;
            fixture.write("new/file", "")
        }),
        ("a mark that a file need not be there", |fixture, _| {
            fixture.git(&["update-index", "--skip-worktree", "src/a"])?;
            fixture.write("src/a", "changed\n")
        }),
        ("a mark that a file did not change", |fixture, _| {
            fixture.git(&["update-index", "--assume-unchanged", "src/a"])?;
            fixture.write("src/a", "changed\n")
        }),
        ("a sparse checkout", |fixture, _| {
            let rules = fixture.tree.git_dir.join("info").join("sparse-checkout");
            fs::create_dir_all(rules.parent().ok_or("no parent")?)?;
            fs::write(rules, "/docs/\n")?;
            fixture.git(&["update-index", "--skip-worktree", "src/a"])?;
            Ok(fs::remove_file(fixture.path("src/a"))?)
        }),
        ("changed modes", |fixture, _| {
            fixture.mode("src/a", 0o755)?;
            fixture.mode("docs/page", 0o000)
        }),
        ("a folder nobody can list", |fixture, _| {
            fixture.write("shut/file", "")?;
            fixture.mode("shut", 0o311)
        }),
        ("a link in place of a folder", |fixture, outside| {
            fs::remove_dir_all(fixture.path("src"))?;
            Ok(symlink(outside, fixture.path("src"))?)
        }),
        ("a new link to a folder outside", |fixture, outside| {
            Ok(symlink(outside, fixture.path("link"))?)
        }),
        ("a FIFO in place of a file", |fixture, _| {
            fs::remove_file(fixture.path("src/a"))?;
            let made = eawf_layout::process::command("mkfifo")
                .args([fixture.path("src/a"), fixture.path("src/deep/fifo")])
                .status()?;
            assert!(made.success());
            Ok(())
        }),
        ("an empty folder", |fixture, _| {
            Ok(fs::create_dir_all(fixture.path("empty/deep"))?)
        }),
        ("a repository of its own", |fixture, _| {
            fixture.write("nested/file", "")?;
            git(&fixture.path("nested"), &["init", "--quiet"])?;
            Ok(())
        }),
        ("files in the folder of a gitlink", |fixture, _| {
            fixture.write("vendor/file", "")?;
            git(&fixture.path("vendor"), &["init", "--quiet"])?;
            Ok(())
        }),
        ("a commit in the folder of a gitlink", |fixture, _| {
            fixture.write("vendor/file", "")?;
            let vendor = fixture.path("vendor");
            git(&vendor, &["init", "--quiet"])?;
            git(&vendor, &["add", "file"])?;
            let own = [
                "-c",
                "user.name=w",
                "-c",
                "user.email=",
                "commit",
                "--quiet",
                "-m",
                "own",
            ];
            git(&vendor, &own)?;
            Ok(())
        }),
        ("a file in place of a gitlink's folder", |fixture, _| {
            fs::remove_dir(fixture.path("vendor"))?;
            fixture.write("vendor", "")
        }),
        ("no folder for a gitlink", |fixture, _| {
            Ok(fs::remove_dir(fixture.path("vendor"))?)
        }),
        ("a tracked folder nobody can list", |fixture, _| {
            fixture.write("src/new", "")?;
            fixture.mode("src", 0o311)
        }),
        ("attributes that git would wait on", |fixture, _| {
            let made = eawf_layout::process::command("mkfifo")
                .arg(fixture.path("src/.gitattributes"))
                .status()?;
            assert!(made.success());
            Ok(())
        }),
        ("attributes that change what git writes", |fixture, _| {
            fixture.write(".gitattributes", "* text eol=crlf\n")?;
            fixture.write("src/a", "the text of src/a\r\n")
        }),
        ("staged work", |fixture, _| {
            fixture.write("staged", "")?;
            fixture.git(&["add", "staged"])?;
            fixture.git(&["rm", "--quiet", "--cached", "src/a"])?;
            Ok(())
        }),
    ];

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_run_sets_back_everything_a_worker_can_leave() -> TestResult {
        let fixture = unjailed().await?;
        fixture.scripts(&[("G-01", "true")]).await?;
        let commit = fixture.head()?;
        let outside = fixture.base.join("outside");
        fs::create_dir_all(outside.join("deep"))?;
        fs::write(outside.join("a"), "the text of src/a\n")?;
        fs::write(outside.join("deep").join("b"), "the text of src/deep/b\n")?;
        for (about, leave) in LEFT {
            leave(&fixture, &outside).map_err(|error| format!("{about}: {error}"))?;
            let gated = fixture.run().await?;
            let gated = gated.map_err(|error| format!("{about}: {error}"))?;
            assert!(gated.passed, "{about}");
            fixture.assert_as_committed(&commit, about)?;
            for gone in ["empty", "nested", "vendor/file", "vendor/.git", "link"] {
                let found = fs::symlink_metadata(fixture.path(gone));
                assert!(found.is_err(), "{about}: {gone} stays");
            }
            assert!(fixture.path("vendor").is_dir(), "{about}");
            let text = fs::read_to_string(fixture.path("src/a"))?;
            assert_eq!(text, "the text of src/a\n", "{about}");
            assert_eq!(fs::read_dir(&outside)?.count(), 2, "{about}");
            assert_eq!(fs::read_dir(outside.join("deep"))?.count(), 1, "{about}");
        }
        Ok(())
    }

    /// The attributes may decide what a checkout writes, so no rule keeps them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_run_removes_attributes_that_the_operator_ignores() -> TestResult {
        let fixture = unjailed().await?;
        fixture.scripts(&[("G-01", "true")]).await?;
        let info = fixture.repo.main_root.join(".git").join("info");
        fs::create_dir_all(&info)?;
        fs::write(info.join("exclude"), ".gitattributes\n")?;
        fixture.write("src/.gitattributes", "* text eol=crlf\n")?;
        fixture.write("src/a", "the text of src/a\r\n")?;
        assert!(fixture.failed().await?.is_empty());
        assert!(!fixture.path("src/.gitattributes").exists());
        let text = fs::read_to_string(fixture.path("src/a"))?;
        assert_eq!(text, "the text of src/a\n");
        Ok(())
    }

    /// To git such a file is the one of the commit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_run_gives_each_file_the_line_ends_of_a_checkout() -> TestResult {
        let fixture = unjailed().await?;
        fixture.scripts(&[("G-01", "true")]).await?;
        fixture.write(".gitattributes", "src/** text\ndocs/** text eol=crlf\n")?;
        fixture.git(&["add", ".gitattributes"])?;
        fixture.git(&["commit", "--quiet", "--no-verify", "-m", "attributes"])?;
        fixture.write("src/a", "the text of src/a\r\n")?;
        fixture.write("docs/page", "the text of docs/page\n")?;
        fixture.git(&["add", "src/a", "docs/page"])?;
        assert_eq!(fixture.git(&["diff", "HEAD", "--name-only"])?, "");
        assert!(fixture.failed().await?.is_empty());
        for (file, text) in [
            ("src/a", "the text of src/a\n"),
            ("docs/page", "the text of docs/page\r\n"),
        ] {
            assert_eq!(fs::read_to_string(fixture.path(file))?, text);
        }
        Ok(())
    }

    /// The first gate changes the file of the worker, and the second one
    /// would pass by it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_run_removes_what_a_worker_left_in_the_git_folder() -> TestResult {
        let fixture = unjailed().await?;
        let left = ["MERGE_HEAD", "BISECT_LOG", "refs/worktree/left"];
        let git_dir = &fixture.tree.git_dir;
        let any = left.map(|file| format!("test -e '{}'", git_dir.join(file).display()));
        let any = any.join(" || ");
        let changes = format!(
            "{any}; status=$?; echo x > '{}/MERGE_HEAD'; exit $status",
            git_dir.display()
        );
        fixture
            .scripts(&[("G-01", &changes), ("G-02", &any)])
            .await?;
        let head = fixture.head()?;
        for file in left {
            let file = git_dir.join(file);
            fs::create_dir_all(file.parent().ok_or("no parent")?)?;
            fs::write(file, format!("{}\n", head.as_str()))?;
        }
        assert_eq!(fixture.failed().await?, ["G-01", "G-02"]);
        for file in left {
            assert!(!git_dir.join(file).exists(), "{file}");
        }
        for file in ["HEAD", "commondir", "gitdir", "index"] {
            assert!(git_dir.join(file).is_file(), "{file}");
        }
        fixture.assert_as_committed(&head, "after the gates")
    }

    /// A build tool finds its output and the sources as it left them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_run_keeps_what_the_rules_of_the_commit_ignore() -> TestResult {
        let fixture = unjailed().await?;
        fixture
            .scripts(&[("G-01", "test -e target/out && test -e src/x.log")])
            .await?;
        let info = fixture.repo.main_root.join(".git").join("info");
        fs::create_dir_all(&info)?;
        fs::write(info.join("exclude"), "operator-notes\n")?;
        let old = SystemTime::now() - Duration::from_secs(3600);
        let kept = ["target/out", "src/x.log", "operator-notes"];
        for file in kept {
            fixture.write(file, "")?;
        }
        for file in kept.iter().chain(&["src/a"]) {
            let file = fs::File::options().append(true).open(fixture.path(file))?;
            file.set_modified(old)?;
        }
        assert!(fixture.failed().await?.is_empty());
        for file in kept.iter().chain(&["src/a"]) {
            let found = fs::metadata(fixture.path(file))?.modified()?;
            assert_eq!(found, old, "{file}");
        }
        Ok(())
    }

    /// Each first gate leaves something the second one would fail by.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_repeat_gives_the_next_gate_the_worktree_of_the_commit() -> TestResult {
        let git_dir = "\"$(git rev-parse --absolute-git-dir)\"";
        let merge = format!("git rev-parse HEAD > {git_dir}/MERGE_HEAD");
        let index = format!("echo x > {git_dir}/index; echo x > src/a");
        for (about, leaves) in [
            ("files", "echo x > new; mkdir -p deep/er; echo x > src/a"),
            (
                "a commit",
                "echo x > src/a; git -c user.name=g -c user.email= commit -qam gate",
            ),
            ("a detached head", "git checkout -q --detach; echo x > new"),
            ("another branch", "git checkout -q -b other; echo x > src/a"),
            ("a broken index", &index),
            ("a merge that is under way", &merge),
            ("no tracked file", "rm -rf src docs .gitignore"),
        ] {
            let fixture = unjailed().await?;
            let commit = fixture.head()?;
            let clean = format!(
                "test ! -e new && test \"$(cat src/a)\" = 'the text of src/a' && \
                 test \"$(git rev-parse HEAD)\" = {} && test ! -e {git_dir}/MERGE_HEAD",
                commit.as_str()
            );
            fixture
                .scripts(&[("G-01", leaves), ("G-02", &clean)])
                .await?;
            let failed = fixture.failed().await?;
            let texts = fixture.evidence()?;
            assert!(failed.is_empty(), "{about}: {texts:?}");
            fixture.assert_as_committed(&commit, about)?;
        }
        Ok(())
    }

    /// With no jail the first gate can write the file that says where the
    /// shared git directory is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_repeat_starts_no_gate_over_a_worktree_that_is_not_set_back() -> TestResult {
        let fixture = unjailed().await?;
        let second = fixture.base.join("second");
        let spoils = "echo elsewhere > \"$(git rev-parse --absolute-git-dir)\"/commondir";
        fixture
            .scripts(&[("G-01", spoils), ("G-02", &noting(&second))])
            .await?;

        let gated = fixture.run().await?;

        assert!(matches!(gated, Err(GateError::Worktree(_))), "{gated:?}");
        assert!(!second.exists());
        assert!(!fixture.evidence_folder()?.exists());
        assert!(fixture.evidence_rows()?.is_empty());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_repeat_over_the_same_commit_writes_the_files_anew() -> TestResult {
        let fixture = unjailed().await?;
        fixture
            .scripts(&[("G-01", "echo one; exit 1"), ("G-02", "echo two")])
            .await?;
        // The duration alone may differ.
        let lines = |fixture: &Fixture| -> Result<Vec<String>, Box<dyn Error>> {
            let files = fixture.evidence()?;
            let lines = files.iter().flat_map(|(name, text)| {
                let lines = text.lines().filter(|line| !line.starts_with("duration: "));
                lines.map(move |line| format!("{name}: {line}"))
            });
            Ok(lines.collect())
        };
        let first = fixture.run().await??;
        let before = lines(&fixture)?;
        for (name, _) in fixture.evidence()? {
            fs::write(fixture.evidence_folder()?.join(name), "stale")?;
        }

        assert_eq!(fixture.run().await??, first);

        assert_eq!(lines(&fixture)?, before);
        let rows = fixture.evidence_rows()?;
        assert_eq!(rows.len(), 4);
        let text = fixture.evidence_of("G-02")?;
        let sha256 = format!("sha256:{}", sha256_hex(text.as_bytes()));
        assert_eq!(rows[3]["sha256"], sha256);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_repeat_ends_a_hanging_gate_at_its_limit_and_runs_the_next() -> TestResult {
        let fixture = unjailed().await?;
        fixture
            .scripts(&[
                ("G-01", "echo begun; exec sleep 600"),
                ("G-02", "echo next"),
            ])
            .await?;
        let mut proof = fixture.proof()?;
        proof.limit = Duration::from_secs(2);
        let pending = std::future::pending();
        let gated = run_gates(&fixture.workers, &fixture.state, &proof, pending).await?;
        assert_eq!(gated.failed, ["G-01"]);
        let text = fixture.evidence_of("G-01")?;
        assert!(text.contains("\nresult: timed out after 2 s\n"), "{text}");
        assert!(text.ends_with("begun\n"), "{text}");
        assert!(fixture.evidence_of("G-02")?.ends_with("next\n"));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_repeat_records_nothing_after_a_cancel() -> TestResult {
        let fixture = unjailed().await?;
        let (pid, second) = (fixture.base.join("pid"), fixture.base.join("second"));
        let hangs = format!(
            "echo x > new; echo $$ > '{0}.part'; mv '{0}.part' '{0}'; exec sleep 600",
            pid.display()
        );
        fixture
            .scripts(&[
                ("G-00", "true"),
                ("G-01", &hangs),
                ("G-02", &noting(&second)),
            ])
            .await?;
        let request = RequestStamp::new("runtime.run.control", "cancel", &json!({}))?;
        let cancelled = async {
            let deadline = Instant::now() + PATIENCE;
            while !pid.exists() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            request.clone()
        };
        let proof = fixture.proof()?;

        let gated = run_gates(&fixture.workers, &fixture.state, &proof, cancelled).await;

        let Err(GateError::Cancelled { request: found }) = gated else {
            return Err(format!("not cancelled: {gated:?}").into());
        };
        assert_eq!(found, request);
        let pid = fs::read_to_string(pid)?;
        assert!(!Path::new("/proc").join(pid.trim()).exists(), "it runs on");
        assert!(!second.exists());
        assert!(!fixture.evidence_folder()?.exists());
        assert!(fixture.evidence_rows()?.is_empty());
        fixture.assert_as_committed(&proof.commit, "after a cancel")
    }

    /// The second call comes while the gate of the first one runs, which goes
    /// on until the second one has its answer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_repeat_in_a_worktree_other_gates_run_in_is_refused_at_once() -> TestResult {
        for run in [RUN, "RUN-00000002"] {
            let fixture = unjailed().await?;
            let (started, finish) = (fixture.base.join("started"), fixture.base.join("finish"));
            let waits = format!(
                "echo x > new; echo ran >> '{}'; until [ -e '{}' ]; do sleep 0.02; done; test -e new",
                started.display(),
                finish.display()
            );
            fixture.scripts(&[("G-01", &waits)]).await?;
            let mut other = fixture.proof()?;
            other.run = run.parse()?;
            let second = async {
                let deadline = Instant::now() + PATIENCE;
                while !started.exists() && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                let pending = std::future::pending();
                let call = run_gates(&fixture.workers, &fixture.state, &other, pending);
                let gated = tokio::time::timeout(PATIENCE / 3, call).await;
                fs::write(&finish, "").map(|()| gated)
            };

            let (first, second) = tokio::join!(fixture.run(), second);

            let second = second?.map_err(|_| format!("{run}: the second call waits"))?;
            assert!(
                matches!(second, Err(GateError::Busy(_))),
                "{run}: {second:?}"
            );
            let first = first??;
            assert!(first.passed, "{run}: {first:?}");
            assert_eq!(fs::read_to_string(&started)?, "ran\n", "{run}");
            // The worktree is free again.
            let pending = std::future::pending();
            let third = run_gates(&fixture.workers, &fixture.state, &other, pending).await?;
            assert!(third.passed, "{run}: {third:?}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_repeat_runs_after_a_call_that_was_cancelled_or_dropped() -> TestResult {
        for dropped in [false, true] {
            let fixture = unjailed().await?;
            let started = fixture.base.join("started");
            let hangs_once = format!(
                "[ -e '{0}' ] || {{ : > '{0}'; exec sleep 600; }}",
                started.display()
            );
            fixture.scripts(&[("G-01", &hangs_once)]).await?;
            let request = RequestStamp::new("runtime.run.control", "cancel", &json!({}))?;
            let begun = || async {
                let deadline = Instant::now() + PATIENCE;
                while !started.exists() && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            let proof = fixture.proof()?;
            let (workers, state) = (&fixture.workers, &fixture.state);
            if dropped {
                let call = run_gates(workers, state, &proof, std::future::pending());
                tokio::select! {
                    gated = call => return Err(format!("it ended: {gated:?}").into()),
                    () = begun() => {}
                }
            } else {
                let cancelled = async {
                    begun().await;
                    request
                };
                let gated = run_gates(workers, state, &proof, cancelled).await;
                assert!(
                    matches!(gated, Err(GateError::Cancelled { .. })),
                    "{gated:?}"
                );
            }
            assert!(fixture.failed().await?.is_empty(), "dropped {dropped}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_repeat_runs_after_a_call_that_panicked() -> TestResult {
        let fixture = Arc::new(unjailed().await?);
        let started = fixture.base.join("started");
        let hangs_once = format!(
            "[ -e '{0}' ] || {{ : > '{0}'; exec sleep 600; }}",
            started.display()
        );
        fixture.scripts(&[("G-01", &hangs_once)]).await?;
        let (of_call, proof) = (Arc::clone(&fixture), fixture.proof()?);
        let call = tokio::spawn(async move {
            let panics = async move {
                let deadline = Instant::now() + PATIENCE;
                while !started.exists() && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                std::panic::resume_unwind(Box::new("the call panics"));
            };
            let gated = run_gates(&of_call.workers, &of_call.state, &proof, panics).await;
            gated.is_ok()
        });
        assert!(call.await.is_err_and(|error| error.is_panic()));
        assert!(fixture.failed().await?.is_empty());
        Ok(())
    }

    /// A FIFO that a git of the hub waits on, by two names of it. git has a
    /// process group of its own, so the kill of a test that hangs misses it.
    struct Held {
        fifo: PathBuf,
        held: PathBuf,
    }

    impl Drop for Held {
        /// Lets git go on: later calls read an empty file, and the one that
        /// waits reads to the end of the FIFO.
        fn drop(&mut self) {
            let empty = self.fifo.with_extension("empty");
            let _ = fs::write(&empty, "").and_then(|()| fs::rename(&empty, &self.fifo));
            let _ = fs::File::options().read(true).write(true).open(&self.held);
        }
    }

    /// Setting the worktree back goes on off the async threads. Its first git
    /// call waits on a FIFO that the configuration includes, so it cannot end
    /// before the test lets it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_repeat_is_refused_while_a_dropped_call_sets_the_worktree_back() -> TestResult {
        let fixture = unjailed().await?;
        let [started, fifo, held] = ["started", "fifo", "held"].map(|name| fixture.base.join(name));
        let waits = Held { fifo, held };
        let left = fixture.tree.git_dir.join("left");
        let holds_once = format!(
            "[ -e '{started}' ] || {{ mkfifo '{fifo}'; ln '{fifo}' '{held}'; \
             printf '[include]\\n\\tpath = {fifo}\\n' >> '{config}'; \
             : > '{left}'; : > '{started}'; }}",
            started = started.display(),
            fifo = waits.fifo.display(),
            held = waits.held.display(),
            left = left.display(),
            config = fixture.repo.main_root.join(".git").join("config").display(),
        );
        fixture.scripts(&[("G-01", &holds_once)]).await?;
        let proof = fixture.proof()?;
        // Not through the fixture, whose own git would wait as well.
        let run = || {
            let pending = std::future::pending();
            run_gates(&fixture.workers, &fixture.state, &proof, pending)
        };
        // What a gate left in the git directory goes first.
        let begun = async {
            while !started.exists() || left.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            gated = run() => return Err(format!("it ended: {gated:?}").into()),
            begun = tokio::time::timeout(Duration::from_secs(5), begun) => {
                begun.map_err(|_| "the set-back did not begin")?;
            }
        }

        let refused = tokio::time::timeout(Duration::from_secs(5), run()).await;

        drop(waits);
        assert!(
            matches!(refused, Ok(Err(GateError::Busy(_)))),
            "{refused:?}"
        );
        let deadline = Instant::now() + PATIENCE;
        let gated = loop {
            match run().await {
                Err(GateError::Busy(_)) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                gated => break gated?,
            }
        };
        assert!(gated.passed, "{gated:?}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_repeat_that_is_cancelled_keeps_the_evidence_of_the_first_call() -> TestResult {
        let fixture = unjailed().await?;
        fixture
            .scripts(&[("G-01", "echo one"), ("G-02", "echo two")])
            .await?;
        assert!(fixture.failed().await?.is_empty());
        let before = (fixture.evidence()?, fixture.evidence_rows()?);
        let request = RequestStamp::new("runtime.run.control", "cancel", &json!({}))?;

        let cancelled = std::future::ready(request);
        let proof = fixture.proof()?;
        let gated = run_gates(&fixture.workers, &fixture.state, &proof, cancelled).await;

        assert!(
            matches!(gated, Err(GateError::Cancelled { .. })),
            "{gated:?}"
        );
        assert_eq!((fixture.evidence()?, fixture.evidence_rows()?), before);
        Ok(())
    }
}
