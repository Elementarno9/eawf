//! The projection routes over imported fixture trees: `projection.read`
//! answers each route of the closed set and refuses any other, the
//! `workspace` route reports each member truthfully, and `question.read`
//! and `release.show` answer by key and as lists.

use std::error::Error;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use eawf_hub::ops::{Dispatch, TABLES};
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{Repos, Settings};
use eawf_hub::routes::ROUTES;
use eawf_hub::server::{Hub, answer};
use eawf_hub::transport::PeerIdentity;
use eawf_layout::{Class, Instance, LocalKind, Repo};
use eawf_model::keys::{ProjectCode, TaskKey};
use eawf_model::status::TaskStatus;
use eawf_store::import::convert::{Counterpart, prepare};
use eawf_store::import::legacy::read_tree;
use eawf_store::log::{Clock, Log, NewRecord, SystemClock};
use eawf_store::record::{Body, LegacyEntity, TaskStatusSet, WriterInfo};
use eawf_store::registry::{Registry, RepoEntry, Workspace, repo_id};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// The legacy fixture trees of the store's importer tests.
const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../eawf-store/tests/fixtures/legacy"
);

/// The workspace of the fixture registry.
const WORKSPACE: &str = "WS";

fn writer_info() -> Result<WriterInfo, Box<dyn Error>> {
    Ok(WriterInfo {
        version: env!("CARGO_PKG_VERSION").parse()?,
        instance: Instance::parse("test-routes")?,
    })
}

fn git(dir: &Path, args: &[&str]) -> TestResult {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("git {} failed", args.join(" ")).into())
    }
}

/// Unpacks the legacy fixture `name` into `dir` with the system `tar`,
/// fed through standard input so no path reaches it.
fn unpack(name: &str, dir: &Path) -> TestResult {
    fs::create_dir_all(dir)?;
    let archive = File::open(Path::new(FIXTURES).join(format!("{name}.tar.gz")))?;
    let status = Command::new("tar")
        .args(["-xzf", "-"])
        .current_dir(dir)
        .stdin(Stdio::from(archive))
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("tar could not unpack {name}: {status}").into())
    }
}

fn repo_at(dir: &Path) -> Repo {
    Repo {
        main_root: dir.to_path_buf(),
        class: Class::Managed,
    }
}

/// Imports the legacy fixture `name` into `dir`, a git repository, as the
/// importer's convert step does, and returns its project code.
fn import(name: &str, dir: &Path) -> Result<ProjectCode, Box<dyn Error>> {
    unpack(name, dir)?;
    let legacy = Repo {
        main_root: dir.to_path_buf(),
        class: Class::Legacy07,
    };
    let tree = read_tree(&legacy)?;
    let project: ProjectCode = tree.project.code.parse()?;
    let conversion = prepare(&tree, Counterpart::Alone)?;
    let log = Log::open(&legacy, project.clone(), writer_info()?, |_| {})?;
    conversion.write_state(&legacy, log)?;
    conversion.write_committed(&legacy)?;
    fs::remove_dir_all(dir.join(".ea").join("generations"))?;
    fs::write(
        repo_at(dir).config(),
        format!(
            "schema_version = \"2.0\"\n\n[project]\ncode = \"{project}\"\nname = \"Fixture {project}\"\n"
        ),
    )?;
    git(dir, &["init", "--quiet", "--initial-branch=main"])?;
    Ok(project)
}

/// A clock stopped at one instant.
struct Stopped(SystemTime);

impl Clock for Stopped {
    fn now(&self) -> SystemTime {
        self.0
    }
}

/// Makes `dir` a native managed tree outside git, with no `.ea/state.json`,
/// whose log holds one record written at the time `clock` reads.
fn native(dir: &Path, code: &str, clock: impl Clock) -> TestResult {
    let repo = repo_at(dir);
    fs::create_dir_all(dir.join(".ea").join("state"))?;
    fs::write(
        repo.config(),
        format!("schema_version = \"2.0\"\n\n[project]\ncode = \"{code}\"\n"),
    )?;
    let mut log = Log::with_clock(&repo, code.parse()?, writer_info()?, clock, |_| {})?;
    log.append(NewRecord {
        actor: "operator:OP-0001".to_owned(),
        body: Body::TaskStatus(TaskStatusSet {
            task: format!("{code}-0001").parse::<TaskKey>()?,
            status: TaskStatus::Planned,
            request: None,
        }),
    })?;
    Ok(())
}

fn entry(dir: &Path, code: &str, in_git: bool) -> Result<RepoEntry, Box<dyn Error>> {
    let common_dir = in_git.then(|| dir.join(".git"));
    Ok(RepoEntry {
        code: code.parse()?,
        repo_id: repo_id(common_dir.as_deref().unwrap_or(dir))?,
        main_root: dir.to_path_buf(),
        common_dir,
        workspace: Some(WORKSPACE.parse()?),
        registered_at: "2026-01-01T00:00:00Z".parse()?,
    })
}

/// The registered trees of one test: the imported F2 (`PRFB`) and F4
/// (`PRFD`), the native `FRESH` written today and `OLD` written 30 days
/// ago, and `GONE`, whose folder is deleted after it is registered. All
/// five are members of the workspace `WS`.
struct Fixture {
    _root: TempDir,
    f2: PathBuf,
    f4: PathBuf,
    hub: Arc<Hub>,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let base = fs::canonicalize(root.path())?;
        let f2 = base.join("f2");
        let f4 = base.join("f4");
        let fresh = base.join("fresh");
        let old = base.join("old");
        let gone = base.join("gone");
        let home = base.join("home");
        fs::create_dir_all(&home)?;
        let f2_code = import("F2", &f2)?;
        let f4_code = import("F4", &f4)?;
        native(&fresh, "FRESH", SystemClock)?;
        let month_ago = SystemTime::now() - Duration::from_secs(30 * 86_400);
        native(&old, "OLD", Stopped(month_ago))?;
        fs::create_dir_all(&gone)?;
        let entries = vec![
            entry(&f2, f2_code.as_str(), true)?,
            entry(&f4, f4_code.as_str(), true)?,
            entry(&fresh, "FRESH", false)?,
            entry(&old, "OLD", false)?,
            entry(&gone, "GONE", false)?,
        ];
        fs::remove_dir_all(&gone)?;
        let mut members: Vec<ProjectCode> =
            entries.iter().map(|entry| entry.code.clone()).collect();
        members.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        Registry {
            repos: entries
                .into_iter()
                .map(|entry| (entry.code.as_str().to_owned(), entry))
                .collect(),
            workspaces: [(
                WORKSPACE.to_owned(),
                Workspace {
                    key: WORKSPACE.parse()?,
                    title: None,
                    charter: None,
                    members,
                },
            )]
            .into_iter()
            .collect(),
            ..Registry::default()
        }
        .write(&home.join(REGISTRY_FILE))?;
        let instance = Instance::parse("test-routes")?;
        let hub = Arc::new(Hub {
            owner: PeerIdentity::Uid(0),
            started_at: SystemTime::now(),
            dispatch: Dispatch::new(&TABLES),
            repos: Repos::new(Settings::new(writer_info()?)),
            registry: RegistryTask::load(Identity::running(instance, home)),
        });
        Ok(Self {
            _root: root,
            f2,
            f4,
            hub,
        })
    }

    /// Sends `method` with `params` and returns the whole answer frame.
    async fn call(&self, method: &str, params: Value) -> Result<Value, Box<dyn Error>> {
        let frame = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let reply = answer(&self.hub, frame.to_string().as_bytes())
            .await
            .ok_or("no answer")?;
        Ok(serde_json::from_str(&reply)?)
    }

    /// Sends `method` and returns its result, failing on an error frame or
    /// a refused result.
    async fn result(&self, method: &str, params: Value) -> Result<Value, Box<dyn Error>> {
        let reply = self.call(method, params).await?;
        let result = reply
            .get("result")
            .cloned()
            .ok_or_else(|| format!("{method} answered {reply}"))?;
        if result.get("status") == Some(&json!("refused")) {
            return Err(format!("{method} refused: {result}").into());
        }
        Ok(result)
    }

    /// Writes a release cache file of `version` into F2 with one target of
    /// `status`.
    fn cache_release(&self, version: &str, status: &str) -> TestResult {
        let folder = repo_at(&self.f2).local(LocalKind::Release)?;
        let record = json!({
            "version": version,
            "sha": "a".repeat(40),
            "tag": format!("v{version}"),
            "gate": {"run_id": "1", "conclusion": "success"},
            "manifest_digest": null,
            "approval": {
                "principal": "operator:OP-0001",
                "question_id": "ACT-0009",
                "approved_at": "2026-12-01T00:00:00Z",
                "class": "asked",
                "approval_digest": "fixture",
            },
            "windows_jail": null,
            "targets": [{"name": "github", "status": status, "url": null, "observed_at": null}],
            "steps": [{"step": "publish", "status": "done", "at": "2026-12-01T00:00:00Z"}],
        });
        fs::write(folder.join(format!("{version}.json")), record.to_string())?;
        Ok(())
    }
}

fn rows(projection: &Value) -> Result<&Vec<Value>, Box<dyn Error>> {
    Ok(projection
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("no rows in {projection}"))?)
}

fn row<'a>(projection: &'a Value, key: &str) -> Result<&'a Value, Box<dyn Error>> {
    rows(projection)?
        .iter()
        .find(|row| row.get("key") == Some(&json!(key)))
        .ok_or_else(|| format!("no row {key} in {projection}").into())
}

fn fact<'a>(row: &'a Value, name: &str) -> Option<&'a str> {
    row.get("facts")?.get(name)?.as_str()
}

fn status(row: &Value) -> Option<&str> {
    row.get("status")?.get("value")?.as_str()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn projection_routes_answer_each_of_the_25_routes_on_f2() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.cache_release("0.1.0", "observed")?;
    let cwd = fixture.f2.display().to_string();
    for (route, _) in ROUTES {
        let mut params = json!({"route": route, "cwd": cwd});
        if route == "workspace" {
            params["key"] = json!(WORKSPACE);
        }
        let projection = fixture.result("projection.read", params).await?;
        assert_eq!(projection.get("route"), Some(&json!(route)), "{projection}");
        assert!(
            projection.get("cursor").is_some_and(Value::is_string),
            "{projection}"
        );
        rows(&projection)?;
    }

    let config = fixture
        .result("projection.read", json!({"route": "config", "cwd": cwd}))
        .await?;
    let code = row(&config, "project.code")?;
    assert_eq!(status(code), Some("repository"));
    assert_eq!(fact(code, "value"), Some("\"PRFB\""));
    assert_eq!(fact(code, "line"), Some("4"));

    let repos = fixture
        .result("projection.read", json!({"route": "repo.list", "cwd": cwd}))
        .await?;
    assert_eq!(rows(&repos)?.len(), 5);
    assert_eq!(status(row(&repos, "PRFB")?), Some("ready"));
    assert_eq!(status(row(&repos, "FRESH")?), Some("idle"));
    assert_eq!(status(row(&repos, "GONE")?), Some("missing"));

    let release = fixture
        .result("projection.read", json!({"route": "release", "cwd": cwd}))
        .await?;
    let cached = row(&release, "0.1.0")?;
    assert_eq!(status(cached), Some("RELEASED"));
    assert_eq!(fact(cached, "tag"), Some("v0.1.0"));
    assert_eq!(fact(cached, "targets"), Some("github=observed"));
    assert_eq!(fact(cached, "release_record_id"), Some("REL-0.1.0"));

    let worktrees = fixture
        .result("projection.read", json!({"route": "worktrees", "cwd": cwd}))
        .await?;
    let main = row(&worktrees, ".")?;
    assert_eq!(status(main), Some("attached"));
    assert_eq!(fact(main, "branch"), Some("refs/heads/main"));

    let attention = fixture
        .result(
            "projection.read",
            json!({"route": "attention", "cwd": fixture.f4.display().to_string()}),
        )
        .await?;
    let action = row(&attention, "ACT-0001")?;
    assert_eq!(action.get("collection"), Some(&json!("pending_action")));
    assert_eq!(status(action), Some("WAITING"));

    let limited = fixture
        .result(
            "projection.read",
            json!({"route": "config", "cwd": cwd, "limit": 2}),
        )
        .await?;
    assert_eq!(rows(&limited)?.len(), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn projection_routes_refuse_an_unknown_field_with_validation_failed() -> TestResult {
    let fixture = Fixture::new()?;
    let cwd = fixture.f2.display().to_string();
    // The projection and question reads answer -32002, as 0.7.4's
    // projection and runtime reads did; daemon.ping keeps -32602.
    for (method, params) in [
        (
            "projection.read",
            json!({"route": "track", "cwd": cwd, "extra": 1}),
        ),
        (
            "projection.subscribe",
            json!({"route": "track", "cwd": cwd, "extra": 1}),
        ),
        ("question.read", json!({"cwd": cwd, "extra": 1})),
    ] {
        let reply = fixture.call(method, params).await?;
        assert_eq!(
            reply.pointer("/error/code"),
            Some(&json!(-32_002)),
            "{method}: {reply}"
        );
    }
    let ping = fixture.call("daemon.ping", json!({"extra": 1})).await?;
    assert_eq!(ping.pointer("/error/code"), Some(&json!(-32_602)), "{ping}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn projection_routes_refuse_a_route_outside_the_closed_set() -> TestResult {
    let fixture = Fixture::new()?;
    let cwd = fixture.f2.display().to_string();
    let reply = fixture
        .call("projection.read", json!({"route": "backlog", "cwd": cwd}))
        .await?;
    assert_eq!(
        reply.pointer("/error/code"),
        Some(&json!(-32_602)),
        "{reply}"
    );

    let refused = |reply: Value| reply.pointer("/result/errors/0/code").cloned();
    let windowed = fixture
        .call(
            "projection.read",
            json!({"route": "config", "cwd": cwd, "window": {"run": "RUN-00000001"}}),
        )
        .await?;
    assert_eq!(refused(windowed), Some(json!("schema_validation_failed")));
    let long = fixture
        .call(
            "projection.read",
            json!({"route": "library.item", "cwd": cwd,
                   "window": {"key": "R-1", "file": "brief.md", "from_line": 1, "lines": 201}}),
        )
        .await?;
    assert_eq!(refused(long), Some(json!("schema_validation_failed")));
    let keyless = fixture
        .call("projection.read", json!({"route": "workspace", "cwd": cwd}))
        .await?;
    assert_eq!(refused(keyless), Some(json!("schema_validation_failed")));
    let stranger = fixture
        .call(
            "projection.read",
            json!({"route": "workspace", "cwd": cwd, "key": "NOPE"}),
        )
        .await?;
    assert_eq!(refused(stranger), Some(json!("workspace_not_registered")));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_route_holds_one_row_per_member_without_a_stale_idle_flag() -> TestResult {
    let fixture = Fixture::new()?;
    let cwd = fixture.f2.display().to_string();
    // Loads F2, so its row is read from its index.
    fixture
        .result("projection.read", json!({"route": "activity", "cwd": cwd}))
        .await?;
    let workspace = fixture
        .result(
            "projection.read",
            json!({"route": "workspace", "cwd": cwd, "key": WORKSPACE}),
        )
        .await?;
    let keys: Vec<&str> = rows(&workspace)?
        .iter()
        .filter_map(|row| row.get("key").and_then(Value::as_str))
        .collect();
    assert_eq!(keys, ["FRESH", "GONE", "OLD", "PRFB", "PRFD"]);

    let fresh = row(&workspace, "FRESH")?;
    assert_eq!(status(fresh), Some("idle"));
    assert_eq!(fact(fresh, "flags"), None, "{fresh}");
    let today = eawf_hub::registry::now()
        .map_err(|refusal| format!("{refusal:?}"))?
        .to_string();
    assert_eq!(
        fact(fresh, "last_activity_at").map(|at| &at[..10]),
        Some(&today[..10])
    );
    // No snapshot was written for an idle member: its counts are unknown,
    // so absent, never zero.
    assert_eq!(fact(fresh, "tasks_open"), None);

    let gone = row(&workspace, "GONE")?;
    assert_eq!(status(gone), Some("missing"));
    assert_eq!(fact(gone, "flags"), Some("missing"));

    let old = row(&workspace, "OLD")?;
    assert_eq!(fact(old, "flags"), Some("idle_14d"));

    let prfb = row(&workspace, "PRFB")?;
    assert_eq!(status(prfb), Some("ready"));
    assert_eq!(prfb.get("title"), Some(&json!("Fixture PRFB")));
    assert!(fact(prfb, "tasks_open").is_some(), "{prfb}");
    assert_eq!(fact(prfb, "flags"), None);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_release_reads_answer_a_question_by_key_and_the_waiting_questions() -> TestResult {
    let fixture = Fixture::new()?;
    let cwd = fixture.f4.display().to_string();
    let one = fixture
        .result("question.read", json!({"cwd": cwd, "key": "ACT-0001"}))
        .await?;
    assert_eq!(one.pointer("/legacy/id"), Some(&json!("ACT-0001")));
    assert_eq!(one.pointer("/legacy/status"), Some(&json!("WAITING")));
    assert_eq!(one.get("done"), Some(&json!(false)));
    assert!(
        one.get("set").is_none() && one.get("page").is_none(),
        "{one}"
    );

    let waiting = fixture.result("question.read", json!({"cwd": cwd})).await?;
    let ids: Vec<&Value> = waiting
        .get("legacy")
        .and_then(Value::as_array)
        .ok_or("no legacy rows")?
        .iter()
        .filter_map(|row| row.get("id"))
        .collect();
    assert_eq!(ids, [&json!("ACT-0001")]);
    let sealed = fixture
        .result("question.read", json!({"cwd": cwd, "status": "sealed"}))
        .await?;
    assert_eq!(sealed.get("legacy"), Some(&json!([])));

    let missing = fixture
        .call("question.read", json!({"cwd": cwd, "key": "ACT-0404"}))
        .await?;
    assert_eq!(
        missing.pointer("/result/errors/0/code"),
        Some(&json!("identity_not_found"))
    );
    let stranger = fixture
        .call("question.read", json!({"cwd": cwd, "render": "fax"}))
        .await?;
    assert_eq!(stranger.pointer("/error/code"), Some(&json!(-32_002)));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_release_reads_answer_a_named_and_the_newest_release() -> TestResult {
    let fixture = Fixture::new()?;
    let cwd = fixture.f2.display().to_string();
    let none = fixture.call("release.show", json!({"cwd": cwd})).await?;
    assert_eq!(
        none.pointer("/result/errors/0/code"),
        Some(&json!("identity_not_found")),
        "{none}"
    );

    fixture.cache_release("0.1.0-dev.3", "observed")?;
    fixture.cache_release("0.1.0-dev.10", "published")?;
    fixture.cache_release("0.0.9", "observed")?;
    let newest = fixture.result("release.show", json!({"cwd": cwd})).await?;
    assert_eq!(
        newest.pointer("/release/version"),
        Some(&json!("0.1.0-dev.10"))
    );
    assert_eq!(
        newest.get("release_record_id"),
        Some(&json!("REL-0.1.0-dev.10"))
    );
    assert_eq!(
        newest.pointer("/targets/0/status"),
        Some(&json!("published"))
    );

    let named = fixture
        .result("release.show", json!({"cwd": cwd, "version": "0.0.9"}))
        .await?;
    assert_eq!(named.pointer("/release/tag"), Some(&json!("v0.0.9")));
    assert!(named.pointer("/release/targets").is_none(), "{named}");

    let unknown = fixture
        .call("release.show", json!({"cwd": cwd, "version": "9.9.9"}))
        .await?;
    assert_eq!(
        unknown.pointer("/result/errors/0/code"),
        Some(&json!("identity_not_found"))
    );
    let malformed = fixture
        .call("release.show", json!({"cwd": cwd, "version": "nine"}))
        .await?;
    assert_eq!(malformed.pointer("/error/code"), Some(&json!(-32_602)));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn projection_routes_keep_the_imported_urn_and_the_stored_facts_of_each_row() -> TestResult {
    let fixture = Fixture::new()?;
    let cwd = fixture.f2.display().to_string();
    let home = fixture
        .result(
            "projection.read",
            json!({"route": "scope.home", "cwd": cwd}),
        )
        .await?;

    // Spec 24: an imported record keeps its URN as minted.
    let track = row(&home, "TRK-PRFB")?;
    let minted = "eawf://PRFB/PRFB/PRFB/track/TRK-PRFB";
    assert_eq!(track.get("urn"), Some(&json!(minted)), "{track}");
    assert_eq!(
        track.pointer("/status/provenance_refs/0"),
        Some(&json!(minted))
    );

    // Spec 23 M1: each route's rows carry the 0.7.4 declared fields.
    let task = row(&home, "PRFB-0001")?;
    assert_eq!(fact(task, "criteria"), Some("1"), "{task}");
    assert!(
        fact(task, "criterion.1").is_some_and(|text| text.starts_with("CR-01 · ")),
        "{task}"
    );
    assert_eq!(fact(task, "write_claims"), Some("notes/1.txt"), "{task}");
    assert_eq!(fact(task, "due"), Some("MLS-0001"), "{task}");
    let batch = row(&home, "BAT-0001")?;
    assert_eq!(fact(batch, "track"), Some("TRK-PRFB"), "{batch}");
    assert_eq!(fact(batch, "repository"), Some("PRFB"), "{batch}");
    assert_eq!(fact(batch, "tasks"), Some("1"), "{batch}");

    // A pending action states its question as a fact, not as its title.
    let attention = fixture
        .result(
            "projection.read",
            json!({"route": "attention", "cwd": fixture.f4.display().to_string()}),
        )
        .await?;
    let action = row(&attention, "ACT-0001")?;
    assert_eq!(action.get("title"), Some(&Value::Null), "{action}");
    assert_eq!(fact(action, "kind"), Some("operator_decision"), "{action}");
    assert!(fact(action, "question").is_some(), "{action}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_release_reads_answer_the_legacy_release_record() -> TestResult {
    let fixture = Fixture::new()?;
    let cwd = fixture.f2.display().to_string();
    let mut log = Log::open(
        &repo_at(&fixture.f2),
        "PRFB".parse()?,
        writer_info()?,
        |_| {},
    )?;
    log.append(NewRecord {
        actor: "hub".to_owned(),
        body: Body::LegacyEntity(LegacyEntity {
            collection: "release".to_owned(),
            key: "0.7.3".to_owned(),
            row: json!({
                "key": "REL-0.7.3",
                "version": "0.7.3",
                "channel": "stable",
                "tag": "v0.7.3",
                "sha": null,
            }),
        }),
    })?;
    drop(log);

    let release = fixture
        .result("projection.read", json!({"route": "release", "cwd": cwd}))
        .await?;
    let kept = row(&release, "0.7.3")?;
    assert_eq!(status(kept), Some("RELEASED"), "{kept}");
    assert_eq!(fact(kept, "tag"), Some("v0.7.3"), "{kept}");
    assert_eq!(fact(kept, "channel"), Some("stable"), "{kept}");
    assert_eq!(fact(kept, "release_record_id"), Some("REL-0.7.3"), "{kept}");

    // The legacy record is no release cache: release.show names it.
    let shown = fixture.call("release.show", json!({"cwd": cwd})).await?;
    assert_eq!(
        shown.pointer("/result/errors/0/code"),
        Some(&json!("identity_not_found")),
        "{shown}"
    );
    assert_eq!(
        shown.pointer("/result/errors/0/entity_ref"),
        Some(&json!("0.7.3")),
        "{shown}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn projection_routes_list_every_record_of_the_list_routes_as_0_7_4_did() -> TestResult {
    let fixture = Fixture::new()?;
    let cwd = fixture.f2.display().to_string();
    let keys = |projection: &Value| -> Result<Vec<String>, Box<dyn Error>> {
        Ok(rows(projection)?
            .iter()
            .filter_map(|row| row.get("key").and_then(Value::as_str).map(str::to_owned))
            .collect())
    };
    for route in ["milestone", "history", "history.diff"] {
        let listed = fixture
            .result(
                "projection.read",
                json!({"route": route, "cwd": cwd, "key": "MLS-0001"}),
            )
            .await?;
        let listed = keys(&listed)?;
        for key in ["MLS-0001", "MLS-0002", "PRFB-0004", "PRFB-0005"] {
            assert!(
                listed.iter().any(|held| held == key),
                "{route} lacks {key}: {listed:?}"
            );
        }
        assert!(
            !listed.iter().any(|held| held == "PRFB-0003"),
            "{route}: {listed:?}"
        );
    }
    let history = fixture
        .result(
            "projection.read",
            json!({"route": "history", "cwd": cwd, "key": "MLS-0001"}),
        )
        .await?;
    assert!(keys(&history)?.iter().any(|key| key == "TRK-PRFB"));
    let search = fixture
        .result("projection.read", json!({"route": "search", "cwd": cwd}))
        .await?;
    assert!(!keys(&search)?.iter().any(|key| key == "PRFB-0003"));

    // A detail route still narrows to its key.
    let detail = fixture
        .result(
            "projection.read",
            json!({"route": "task.detail", "cwd": cwd, "key": "PRFB-0001"}),
        )
        .await?;
    assert_eq!(keys(&detail)?, ["PRFB-0001"]);
    Ok(())
}
