//! The guards of a dispatch: a Task of a Batch that does not meet one is
//! refused with the guard's name and the key it met, and nothing is written.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eawf_hub::ops::Call;
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{RepoState, Repos, Settings};
use eawf_hub::resolve::repo_for;
use eawf_hub::server::{Hub, HubParts};
use eawf_hub::transport::PeerIdentity;
use eawf_layout::{Class, Instance, Repo};
use eawf_model::question::QuestionStatus;
use eawf_model::run::{RunBinding, RunRecord};
use eawf_model::status::RunStatus;
use eawf_model::urn::{EntityKey, Urn, UrnTarget};
use eawf_store::committed;
use eawf_store::log::NewRecord;
use eawf_store::record::{
    Body, EntityCreated, EntityRow, PlanApplied, QuestionSetOpened, RequestStamp, WriterInfo,
};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// A question set record, whose question the tests ask about their Task.
const QUESTION_SET: &str =
    include_str!("../../eawf-store/tests/fixtures/run-records/question.set.jsonl");

/// The project code of the fixture repository.
const PROJECT: &str = "ABC";

/// The commit the fixture Milestone is based on.
const BASE: &str = "0123456789abcdef0123456789abcdef01234567";

/// The longest a test waits for the store lock of a stopped hub.
const PATIENCE: Duration = Duration::from_secs(20);

/// A managed repository outside git, registered in a hub home.
struct Fixture {
    root: TempDir,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let fixture = Self {
            root: tempfile::tempdir()?,
        };
        let main = fixture.home()?.join("main");
        fs::create_dir_all(&main)?;
        let repo = repo_at(&main);
        if let Some(folder) = repo.decisions().parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(repo.decisions(), "")?;
        fs::write(
            repo.config(),
            format!("schema_version = \"2.0\"\n\n[project]\ncode = \"{PROJECT}\"\n"),
        )?;
        let entry = RepoEntry {
            code: PROJECT.parse()?,
            repo_id: repo_id(&main)?,
            main_root: main,
            common_dir: None,
            workspace: None,
            registered_at: "2026-01-01T00:00:00Z".parse()?,
        };
        Registry {
            repos: [(PROJECT.to_owned(), entry)].into_iter().collect(),
            ..Registry::default()
        }
        .write(&fixture.home()?.join(REGISTRY_FILE))?;
        Ok(fixture)
    }

    fn home(&self) -> Result<PathBuf, Box<dyn Error>> {
        Ok(fs::canonicalize(self.root.path())?)
    }

    fn main(&self) -> Result<PathBuf, Box<dyn Error>> {
        Ok(fs::canonicalize(self.root.path().join("main"))?)
    }

    /// Starts a hub over the repository.
    fn hub(&self) -> Result<Arc<Hub>, Box<dyn Error>> {
        let instance = Instance::parse("test")?;
        let settings = Settings::new(WriterInfo {
            version: env!("CARGO_PKG_VERSION").parse()?,
            instance: instance.clone(),
        });
        Ok(Arc::new(Hub::new(HubParts::new(
            PeerIdentity::Uid(0),
            Repos::new(settings),
            RegistryTask::load(Identity::running(instance, self.home()?)),
        ))))
    }

    /// Opens the repository in `hub`, waiting while a stopped hub still
    /// holds its store.
    async fn state(&self, hub: &Arc<Hub>) -> Result<Arc<RepoState>, Box<dyn Error>> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            match repo_for(hub, &self.main()?).await {
                Ok(state) => return Ok(state),
                Err(refusal) if Instant::now() > deadline => {
                    return Err(format!("{refusal:?}").into());
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    }

    async fn call(
        &self,
        hub: &Arc<Hub>,
        method: &str,
        mut params: Value,
    ) -> Result<Value, Box<dyn Error>> {
        params["cwd"] = json!(self.main()?);
        let call = Call {
            hub: Arc::clone(hub),
            params,
        };
        hub.dispatch
            .call(method, call)
            .await
            .map_err(|error| format!("{method}: {error:?}").into())
    }
}

fn repo_at(dir: &Path) -> Repo {
    Repo {
        main_root: dir.to_path_buf(),
        class: Class::Managed,
    }
}

/// A question set whose one question is about ABC-0001 and is open.
fn question() -> Result<Body, Box<dyn Error>> {
    let record: Value = serde_json::from_str(QUESTION_SET)?;
    let mut opened: QuestionSetOpened = serde_json::from_value(record["data"].clone())?;
    let asked = opened.questions.first_mut().ok_or("no question")?;
    asked.key = "ACT-0007".parse()?;
    asked.status = QuestionStatus::Waiting;
    asked.resolution = None;
    asked.subject_ref = Urn::new(UrnTarget::Entity {
        workspace: PROJECT.parse()?,
        project: PROJECT.parse()?,
        repository: PROJECT.parse()?,
        key: EntityKey::Task("ABC-0001".parse()?),
    })?;
    Ok(Body::QuestionSet(Box::new(opened)))
}

/// The plan the guards read: ABC-0001 in BAT-0001, which a test dispatches,
/// and ABC-0002 beside it, both PLANNED with claims apart.
struct Plan {
    milestone: Value,
    batch: Value,
    task: Value,
    other: Value,
    /// Whether an open question is about ABC-0001.
    asked: bool,
    /// Whether ABC-0002 has a Run that waits to start.
    working: bool,
}

impl Plan {
    fn new() -> Self {
        let task = |key: &str, claim: &str| {
            json!({
                "key": key,
                "title": "t",
                "kind": "feature",
                "origin": null,
                "intent": "i",
                "criteria": [{"id": "c1", "text": "it works", "gate_ids": ["G-01"]}],
                "write_claims": [claim],
                "batch": "BAT-0001",
                "gates": [{"id": "G-01", "argv": ["just", "test"]}],
                "status": "PLANNED",
            })
        };
        Self {
            milestone: json!({
                "key": "MLS-0001",
                "track": "TRK-CORE",
                "title": "m",
                "description": "",
                "status": "ACTIVE",
                "branch": "feature/parser",
                "base": BASE,
            }),
            batch: json!({
                "key": "BAT-0001",
                "milestone": "MLS-0001",
                "status": "ACTIVE",
                "title": "b",
            }),
            task: task("ABC-0001", "src/a"),
            other: task("ABC-0002", "docs"),
            asked: false,
            working: false,
        }
    }

    /// Dispatches ABC-0001 under this plan, which must be refused with
    /// nothing written.
    ///
    /// Returns the name of the guard and the message.
    async fn refused(self) -> Result<(String, String), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let hub = fixture.hub()?;
        let state = fixture.state(&hub).await?;
        let applied: PlanApplied = serde_json::from_value(json!({
            "plan": "PRV-0001",
            "milestone": self.milestone,
            "batches": [self.batch],
            "tasks": [self.task, self.other],
            "cancelled": [],
        }))?;
        state
            .submit(NewRecord {
                actor: "hub".to_owned(),
                body: Body::PlanApplied(Box::new(applied)),
            })?
            .await?;
        if self.asked {
            state
                .submit(NewRecord {
                    actor: "hub".to_owned(),
                    body: question()?,
                })?
                .await?;
        }
        if self.working {
            state
                .submit(NewRecord {
                    actor: "hub".to_owned(),
                    body: Body::EntityCreated(EntityCreated {
                        request: RequestStamp::new("runtime.task.dispatch", "other", &json!({}))?,
                        entity: EntityRow::Run(RunRecord {
                            key: "RUN-00000001".parse()?,
                            binding: RunBinding::Task("ABC-0002".parse()?),
                            status: RunStatus::Queued,
                            exit_class: None,
                            salvaged: false,
                            retry_of: None,
                            interrupted_cause: None,
                            worktree_disposition: None,
                        }),
                    }),
                })?
                .await?;
        }
        let written = || -> Result<usize, Box<dyn Error>> {
            Ok(committed::read(&repo_at(&fixture.main()?))?.state.len())
        };
        let before = written()?;

        let answer = fixture
            .call(
                &hub,
                "runtime.task.dispatch",
                json!({"task": "ABC-0001", "idempotency_key": "dispatch"}),
            )
            .await?;

        assert_eq!(answer["status"], "refused", "{answer}");
        let error = &answer["errors"][0];
        assert_eq!(error["code"], "transition_guard_failed", "{answer}");
        assert_eq!(error["entity_ref"], "ABC-0001", "{answer}");
        assert_eq!(written()?, before, "a refusal writes no record");
        let runs = state.load_runs().await?;
        let found = state.read(|index| index.runs(runs).count());
        assert_eq!(found, usize::from(self.working), "no new Run");
        let text = |field: &str| error[field].as_str().map(str::to_owned).ok_or("no text");
        Ok((text("guard")?, text("message")?))
    }

    /// Asserts that the dispatch is refused by `guard` and its message names
    /// each of `named`.
    async fn refused_by(self, guard: &str, named: &[&str]) -> TestResult {
        let (found, message) = self.refused().await?;
        assert_eq!(found, guard, "{message}");
        for name in named {
            assert!(message.contains(name), "{name} is not in: {message}");
        }
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispatch_guards_refuse_a_milestone_or_batch_that_is_not_active() -> TestResult {
    let mut plan = Plan::new();
    plan.milestone["status"] = json!("PLANNED");
    plan.batch["status"] = json!("PLANNED");
    plan.refused_by("milestone_active", &["MLS-0001", "PLANNED"])
        .await?;
    let mut plan = Plan::new();
    plan.batch["status"] = json!("PLANNED");
    plan.refused_by("batch_active", &["BAT-0001", "PLANNED"])
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispatch_guards_refuse_a_task_that_is_not_planned() -> TestResult {
    for status in ["CLAIMED", "RUNNING", "FAILED", "COMPLETED"] {
        let mut plan = Plan::new();
        plan.task["status"] = json!(status);
        plan.refused_by("task_planned", &["ABC-0001", status])
            .await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispatch_guards_name_the_open_question_of_a_failed_task() -> TestResult {
    let mut plan = Plan::new();
    plan.task["status"] = json!("FAILED");
    plan.asked = true;
    plan.refused_by("task_planned", &["ABC-0001", "FAILED", "ACT-0007"])
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispatch_guards_refuse_a_task_whose_dependency_is_not_completed() -> TestResult {
    let mut plan = Plan::new();
    plan.task["depends_on"] = json!(["ABC-0002"]);
    plan.other["status"] = json!("READY_TO_INTEGRATE");
    plan.refused_by(
        "dependencies_completed",
        &["ABC-0002", "READY_TO_INTEGRATE"],
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispatch_guards_refuse_claims_that_overlap_a_task_being_delivered() -> TestResult {
    for (claim, status) in [
        ("src/a", "CLAIMED"),
        ("src/a/b.rs", "RUNNING"),
        ("src/", "READY_TO_INTEGRATE"),
    ] {
        let mut plan = Plan::new();
        plan.other["write_claims"] = json!(["docs", claim]);
        plan.other["status"] = json!(status);
        plan.refused_by("claims_free", &["ABC-0002", status, "src/a", claim])
            .await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispatch_guards_refuse_claims_that_differ_only_in_letter_case() -> TestResult {
    for claim in ["SRC/A", "Src/a/B.rs", "SRC"] {
        let mut plan = Plan::new();
        plan.other["write_claims"] = json!([claim]);
        plan.other["status"] = json!("RUNNING");
        plan.refused_by("claims_free", &["ABC-0002", "src/a", claim])
            .await?;
    }
    Ok(())
}

/// The write of the other Task's claim failed, so its status says PLANNED.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispatch_guards_count_a_task_whose_run_has_not_ended() -> TestResult {
    let mut plan = Plan::new();
    plan.other["write_claims"] = json!(["src/a"]);
    plan.working = true;
    plan.refused_by("claims_free", &["ABC-0002", "RUN-00000001"])
        .await?;
    let mut plan = Plan::new();
    plan.task["exclusive"] = json!(true);
    plan.working = true;
    plan.refused_by("exclusive", &["ABC-0002", "RUN-00000001"])
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispatch_guards_refuse_an_exclusive_task_beside_another() -> TestResult {
    for (exclusive, status) in [("task", "CLAIMED"), ("other", "RUNNING")] {
        let mut plan = Plan::new();
        plan.other["status"] = json!(status);
        match exclusive {
            "task" => plan.task["exclusive"] = json!(true),
            _ => plan.other["exclusive"] = json!(true),
        }
        plan.refused_by("exclusive", &["ABC-0002", status]).await?;
    }
    Ok(())
}
