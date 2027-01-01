//! The entity reads of the hub on an imported 0.7.4 tree: show and list of
//! every entity group with their typed refusals, the status read, the ten
//! entity routes of `projection.read`, the display status of imported
//! seals, and a read held on the blocking pool beside fast pings.

use std::collections::BTreeSet;
use std::error::Error;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use eawf_hub::index::{Index, RunsLoaded};
use eawf_hub::ops::read::collection;
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{Repos, Settings};
use eawf_hub::resolve::repo_for;
use eawf_hub::server::{Hub, HubParts, answer};
use eawf_hub::transport::PeerIdentity;
use eawf_layout::{Class, Instance, Repo};
use eawf_model::entity_read::EntityGroup as Group;
use eawf_model::error::{ErrorCode, ExitCode};
use eawf_model::keys::{RunKey, TaskKey};
use eawf_model::status::{RunStatus, TaskStatus};
use eawf_model::urn::Urn;
use eawf_store::import::convert::{Counterpart, prepare};
use eawf_store::import::legacy::read_tree;
use eawf_store::log::{Log, NewRecord};
use eawf_store::record::{Body, RunStatusSet, TaskStatusSet, WriterInfo};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// The legacy fixture trees of the store's importer tests.
const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../eawf-store/tests/fixtures/legacy"
);

/// The Run the fixtures move, so the Run group holds a record.
const RUN: &str = "RUN-00000001";

/// The entity routes and the collections each may render.
const ROUTES: [(&str, &[&str]); 10] = [
    ("batch.detail", &["batch", "task", "run"]),
    ("history", &["track", "milestone", "batch", "task", "run"]),
    (
        "history.diff",
        &["track", "milestone", "batch", "task", "run"],
    ),
    ("milestone", &["milestone", "batch", "task"]),
    ("milestone.acceptance", &["milestone"]),
    ("run.detail", &["run"]),
    ("scope.home", &["track", "milestone", "batch", "task"]),
    ("search", &["track", "milestone", "batch", "task", "run"]),
    ("task.detail", &["task", "run"]),
    ("track", &["track", "milestone", "batch"]),
];

fn writer_info() -> Result<WriterInfo, Box<dyn Error>> {
    Ok(WriterInfo {
        version: env!("CARGO_PKG_VERSION").parse()?,
        instance: Instance::parse("test-reads")?,
    })
}

fn git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    if output.status.success() {
        Ok(String::from_utf8(output.stdout)?)
    } else {
        Err(format!("git {} failed", args.join(" ")).into())
    }
}

/// Unpacks the legacy fixture `name` into `dir` with the system `tar`,
/// fed through standard input so no path reaches it.
fn unpack(name: &str, dir: &Path) -> TestResult {
    let archive = File::open(Path::new(FIXTURES).join(format!("{name}.tar.gz")))?;
    let status = Command::new("tar")
        .args(["-xzf", "-"])
        .current_dir(dir)
        .stdin(Stdio::from(archive))
        .status()?;
    if !status.success() {
        return Err(format!("tar could not unpack {name}: {status}").into());
    }
    Ok(())
}

/// A hub of its own over a registered repository.
struct Fixture {
    _home: TempDir,
    _dir: TempDir,
    root: PathBuf,
    hub: Arc<Hub>,
}

impl Fixture {
    /// Imports the legacy fixture `name` into a git repository whose one
    /// commit holds the seals, registers it with a new hub and moves
    /// [`RUN`] to RUNNING, so every entity group holds a record.
    async fn imported(name: &str) -> Result<Self, Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let root = fs::canonicalize(dir.path())?;
        unpack(name, &root)?;
        let legacy = Repo {
            main_root: root.clone(),
            class: Class::Legacy07,
        };
        let tree = read_tree(&legacy)?;
        let project = tree.project.code.parse()?;
        let conversion = prepare(&tree, Counterpart::Alone)?;
        let log = Log::open(&legacy, project, writer_info()?, |_| {})?;
        conversion.write_state(&legacy, log)?;
        conversion.write_committed(&legacy)?;
        fs::remove_dir_all(root.join(".ea").join("generations"))?;
        git(&root, &["init", "--quiet", "--initial-branch=main"])?;
        git(&root, &["config", "user.name", "eawf fixture"])?;
        git(&root, &["config", "user.email", ""])?;
        git(&root, &["add", "--all", "--force"])?;
        git(&root, &["commit", "--quiet", "-m", "import"])?;
        let fixture = Self::registered(dir, root, &tree.project.code, true)?;
        let state = repo_for(&fixture.hub, &fixture.root)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        state
            .submit(NewRecord {
                actor: "hub".to_owned(),
                body: Body::RunStatus(RunStatusSet::moved(
                    RUN.parse::<RunKey>()?,
                    RunStatus::Running,
                    None,
                )),
            })?
            .await?;
        Ok(fixture)
    }

    /// Registers the tree at `root` under `code` with a new hub.
    fn registered(
        dir: TempDir,
        root: PathBuf,
        code: &str,
        in_git: bool,
    ) -> Result<Self, Box<dyn Error>> {
        let home = tempfile::tempdir()?;
        let common_dir = in_git.then(|| root.join(".git"));
        let entry = RepoEntry {
            code: code.parse()?,
            repo_id: repo_id(common_dir.as_deref().unwrap_or(&root))?,
            main_root: root.clone(),
            common_dir,
            workspace: None,
            registered_at: "2026-01-01T00:00:00Z".parse()?,
        };
        Registry {
            repos: [(code.to_owned(), entry)].into_iter().collect(),
            ..Registry::default()
        }
        .write(&home.path().join(REGISTRY_FILE))?;
        let instance = Instance::parse("test-reads")?;
        let hub = Arc::new(Hub::new(HubParts::new(
            PeerIdentity::Uid(0),
            Repos::new(Settings::new(writer_info()?)),
            RegistryTask::load(Identity::running(instance, home.path().to_path_buf())),
        )));
        Ok(Self {
            _home: home,
            _dir: dir,
            root,
            hub,
        })
    }

    /// Sends `method` with `params` and the fixture's `cwd`; returns the
    /// result, or the JSON-RPC error object as an `Err`.
    async fn call(&self, method: &str, mut params: Value) -> Result<Value, Box<dyn Error>> {
        params["cwd"] = json!(self.root);
        let frame = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let line = answer(&self.hub, frame.to_string().as_bytes())
            .await
            .ok_or("no answer")?;
        let mut reply: Value = serde_json::from_str(&line)?;
        if let Some(error) = reply.get("error") {
            return Err(format!("rpc error {error}").into());
        }
        Ok(reply["result"].take())
    }

    /// Runs `read` on the fixture repository's index.
    async fn index<T>(&self, read: impl FnOnce(&Index) -> T) -> Result<T, Box<dyn Error>> {
        let state = repo_for(&self.hub, &self.root)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        Ok(state.read(read))
    }

    /// Runs `read` on the index once its run stream is loaded.
    async fn index_with_runs<T>(
        &self,
        read: impl FnOnce(&Index, RunsLoaded) -> T,
    ) -> Result<T, Box<dyn Error>> {
        let state = repo_for(&self.hub, &self.root)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let runs = state.load_runs().await?;
        Ok(state.read(|index| read(index, runs)))
    }
}

/// Returns the code of the single refusal in `result`.
fn refusal(result: &Value) -> Result<ErrorCode, Box<dyn Error>> {
    assert_eq!(result["status"], "refused", "{result}");
    let errors = result["errors"].as_array().ok_or("errors[]")?;
    assert_eq!(errors.len(), 1);
    Ok(serde_json::from_value(errors[0]["code"].clone())?)
}

/// How many records of `group` the index holds, counted from its own
/// queries.
fn held(index: &Index, group: Group, runs: RunsLoaded) -> usize {
    match group {
        Group::Task => index.tasks().count(),
        Group::Run => index.runs(runs).count(),
        Group::Decision => index.decisions().count(),
        // A release is a version an imported seal names or the last
        // 0.7.4 release the import kept as a legacy record.
        Group::Release => index
            .seals()
            .filter_map(|seal| Some(seal.imported.as_ref()?.version.as_ref()?.as_str()))
            .chain(
                index
                    .entities(collection(group))
                    .map(|(version, _)| version),
            )
            .collect::<BTreeSet<_>>()
            .len(),
        Group::Milestone
        | Group::Plan
        | Group::Batch
        | Group::Track
        | Group::Action
        | Group::Question => index.entities(collection(group)).count(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entity_reads_show_and_list_every_group_with_typed_refusals() -> TestResult {
    let fixture = Fixture::imported("F5-phases").await?;
    let mut task_key = None;
    for group in Group::ALL {
        let name = group.as_str();
        let expected = fixture
            .index_with_runs(|index, runs| held(index, group, runs))
            .await?;
        assert!(expected > 0, "the fixture holds no {name}");
        let listed = fixture.call("entity.list", json!({"group": group})).await?;
        assert_eq!(listed["group"], name);
        let rows = listed["rows"].as_array().ok_or("a list of rows")?;
        assert_eq!(rows.len(), expected, "{name}");
        let keys: Vec<&str> = rows.iter().filter_map(|row| row["key"].as_str()).collect();
        assert!(
            keys.windows(2).all(|pair| pair[0] < pair[1]),
            "{name} in key order"
        );
        for row in rows {
            let key = row["key"].as_str().ok_or("a key")?;
            let shown = fixture
                .call("entity.show", json!({"group": group, "key": key}))
                .await?;
            let record = &shown["record"];
            assert_eq!(record["key"], key);
            for field in ["urn", "revision", "status", "title", "parent"] {
                assert_eq!(record[field], row[field], "{name} {key} {field}");
            }
            assert!(
                row["revision"]
                    .as_u64()
                    .is_some_and(|revision| revision > 0)
            );
            let detail = record["detail"].as_object().ok_or("a detail")?;
            assert_eq!(detail.keys().collect::<Vec<_>>(), [name], "{key}");
        }
        if group == Group::Task {
            task_key = keys.first().map(|key| (*key).to_owned());
            // A legacy row's URN is answered only when it parses, else it is
            // built from the key, so a key outside the Task grammar has none.
            for row in rows {
                let key = row["key"].as_str().unwrap_or_default();
                let typed = key.parse::<TaskKey>().is_ok();
                assert_eq!(row["urn"].is_string(), typed, "{key}");
                if let Some(urn) = row["urn"].as_str() {
                    assert!(urn.ends_with(&format!("/task/{key}")), "{urn}");
                }
            }
        }
    }
    let unknown = fixture
        .call(
            "entity.show",
            json!({"group": "milestone", "key": "MLS-9999"}),
        )
        .await?;
    let code = refusal(&unknown)?;
    assert_eq!(code, ErrorCode::IdentityNotFound);
    assert_eq!(code.exit(), Some(ExitCode::UserError));
    let task_key = task_key.ok_or("a Task key")?;
    let mismatch = fixture
        .call(
            "entity.show",
            json!({"group": "milestone", "key": task_key}),
        )
        .await?;
    let code = refusal(&mismatch)?;
    assert_eq!(code, ErrorCode::IdentityKindMismatch);
    assert_eq!(code.exit(), Some(ExitCode::UserError));
    assert_eq!(ExitCode::UserError as u8, 1);
    // event.show keeps its 0.7.4 meaning and is not served by this build.
    let event = fixture
        .call("event.show", json!({"event_id": "evt-1"}))
        .await;
    assert!(
        event
            .as_ref()
            .is_err_and(|error| error.to_string().contains("-32601")),
        "{event:?}"
    );
    Ok(())
}

/// Returns the field `name` a legacy row of `group` stores: beside its
/// URN in a 0.7.4 row, inside its `record` in a migrated 0.6 one.
fn stored<'a>(index: &'a Index, group: Group, key: &str, name: &str) -> Option<&'a str> {
    let row = index.entity(collection(group), key)?;
    let fields = if row.get("urn").is_none() {
        row.get("record").unwrap_or(row)
    } else {
        row
    };
    fields.get(name)?.as_str()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entity_show_answers_the_stored_urn_byte_for_byte_and_an_actions_question() -> TestResult {
    let fixture = Fixture::imported("F4").await?;
    let (mut collapsible, mut actions) = (0, 0);
    for group in Group::ALL {
        let listed = fixture.call("entity.list", json!({"group": group})).await?;
        for row in listed["rows"].as_array().ok_or("a list of rows")? {
            let key = row["key"].as_str().ok_or("a key")?;
            let shown = fixture
                .call("entity.show", json!({"group": group, "key": key}))
                .await?;
            let record = &shown["record"];
            let (urn, question) = fixture
                .index(|index| {
                    (
                        stored(index, group, key, "urn").map(str::to_owned),
                        stored(index, group, key, "question").map(str::to_owned),
                    )
                })
                .await?;
            if let Some(urn) = urn
                && let Ok(typed) = urn.parse::<Urn>()
            {
                assert_eq!(record["urn"], urn.as_str(), "{group:?} {key}");
                assert_eq!(row["urn"], urn.as_str(), "{group:?} {key}");
                if typed.to_string() != urn {
                    collapsible += 1;
                }
            }
            if group == Group::Action {
                actions += 1;
                let question = question.ok_or_else(|| format!("{key} stores no question"))?;
                assert_eq!(record["title"], question.trim(), "{key}");
                assert_eq!(row["title"], question.trim(), "{key}");
            }
        }
    }
    assert!(
        collapsible > 0,
        "no stored URN the canonical spelling folds"
    );
    assert!(actions > 0, "the fixture holds no pending action");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entity_show_answers_the_effort_of_an_imported_task() -> TestResult {
    let fixture = Fixture::imported("F5").await?;
    let listed = fixture
        .call("entity.list", json!({"group": Group::Task}))
        .await?;
    let mut sized = 0;
    for row in listed["rows"].as_array().ok_or("a list of rows")? {
        let key = row["key"].as_str().ok_or("a key")?;
        let effort = fixture
            .index(|index| stored(index, Group::Task, key, "effort").map(str::to_owned))
            .await?;
        let shown = fixture
            .call("entity.show", json!({"group": Group::Task, "key": key}))
            .await?;
        assert_eq!(
            shown["record"]["detail"]["task"]["effort_bucket"],
            json!(effort),
            "{key}"
        );
        sized += usize::from(effort.is_some());
    }
    assert!(sized > 0, "no Task of the fixture states an effort");
    Ok(())
}

/// The open Tasks of `index` by key, and the first ACTIVE Milestone.
fn expected_status(index: &Index) -> (Vec<String>, Option<String>) {
    let closed = ["COMPLETED", "CANCELLED", "FAILED", "DROPPED"];
    let open = index
        .tasks()
        .filter(|(_, status)| !closed.contains(status))
        .map(|(key, _)| key.to_owned())
        .collect();
    let active = index
        .entities("milestone")
        .find(|(key, row)| index.seal(key).is_none() && row["status"] == "ACTIVE")
        .map(|(key, _)| key.to_owned());
    (open, active)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entity_reads_status_answers_the_active_milestone_and_open_task_count() -> TestResult {
    let fixture = Fixture::imported("F5").await?;
    let (open, active) = fixture.index(expected_status).await?;
    assert!(!open.is_empty(), "the fixture holds an open Task");
    let status = fixture.call("daemon.status", json!({})).await?;
    let native = &status["native"];
    assert_eq!(native["open_task_count"], json!(open.len()));
    assert_eq!(native["active_milestone"], json!(active));
    assert_eq!(native["open_tasks"], json!(open));
    assert_eq!(status["protocol_version"], eawf_model::protocol::PROTOCOL);
    assert!(status["pid"].as_u64().is_some_and(|pid| pid > 0));

    // A Task moved to COMPLETED leaves the count.
    let state = repo_for(&fixture.hub, &fixture.root)
        .await
        .map_err(|refusal| format!("{refusal:?}"))?;
    state
        .submit(NewRecord {
            actor: "operator:OP-0001".to_owned(),
            body: Body::TaskStatus(TaskStatusSet {
                task: open[0].parse::<TaskKey>()?,
                status: TaskStatus::Completed,
                request: None,
            }),
        })?
        .await?;
    let after = fixture.call("daemon.status", json!({})).await?;
    assert_eq!(after["native"]["open_task_count"], json!(open.len() - 1));
    assert_ne!(after["last_event_id"], status["last_event_id"]);
    // The Task reads with the status it moved to, over its stored one.
    let moved = fixture
        .call("entity.show", json!({"group": "task", "key": open[0]}))
        .await?;
    assert_eq!(moved["record"]["status"], "COMPLETED");

    // Without a working directory only the hub answers.
    let frame = json!({"jsonrpc": "2.0", "id": 2, "method": "daemon.status"});
    let line = answer(&fixture.hub, frame.to_string().as_bytes())
        .await
        .ok_or("no answer")?;
    let bare: Value = serde_json::from_str(&line)?;
    let fields: BTreeSet<&str> = bare["result"]
        .as_object()
        .ok_or("a status object")?
        .keys()
        .map(String::as_str)
        .collect();
    let telemetry = [
        "last_event_id",
        "pid",
        "protocol_version",
        "started_at",
        "uptime_seconds",
        "version",
    ];
    assert_eq!(
        fields,
        telemetry.into_iter().collect(),
        "the hub fields alone"
    );
    assert_eq!(
        bare["result"]["last_event_id"], after["last_event_id"],
        "the newest cursor of the open repositories"
    );
    assert!(
        bare["result"]["uptime_seconds"]
            .as_f64()
            .is_some_and(|up| up >= 0.0)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entity_routes_answer_the_ten_routes_with_rows_and_a_cursor() -> TestResult {
    let fixture = Fixture::imported("F5").await?;
    let cursor = fixture
        .index(|index| index.last_seq().unwrap_or(0).to_string())
        .await?;
    for (route, collections) in ROUTES {
        let read = fixture
            .call("projection.read", json!({"route": route}))
            .await?;
        assert_eq!(read["route"], route);
        assert_eq!(read["cursor"], cursor.as_str(), "{route}");
        let rows = read["rows"].as_array().ok_or("rows")?;
        assert!(!rows.is_empty(), "{route} answers rows");
        for row in rows {
            let collection = row["collection"].as_str().ok_or("collection")?;
            assert!(
                collections.contains(&collection),
                "{route} rendered {collection}"
            );
            let status = &row["status"];
            match status["state"].as_str() {
                Some("known") => {
                    assert!(status["value"].is_string());
                    assert_eq!(status["missing_reason"], Value::Null);
                }
                Some("unknown") => {
                    assert_eq!(status["value"], Value::Null);
                    assert!(status["missing_reason"].is_string());
                }
                other => return Err(format!("{route}: status state {other:?}").into()),
            }
            assert!(
                row["revision"]
                    .as_u64()
                    .is_some_and(|revision| revision > 0)
            );
        }
    }

    // A key narrows a detail route to its record and what is filed under it.
    let milestone = fixture
        .call("projection.read", json!({"route": "milestone"}))
        .await?;
    let batch = milestone["rows"]
        .as_array()
        .ok_or("rows")?
        .iter()
        .find(|row| row["collection"] == "batch" && row["parent_key"].is_string())
        .ok_or("a Batch filed under a Milestone")?;
    let parent = batch["parent_key"].as_str().ok_or("parent")?;
    let narrowed = fixture
        .call(
            "projection.read",
            json!({"route": "milestone", "key": parent}),
        )
        .await?;
    // milestone is a list route: a key does not narrow it.
    assert_eq!(narrowed["rows"], milestone["rows"]);
    let key = batch["key"].as_str().ok_or("a Batch key")?;
    let every = fixture
        .call("projection.read", json!({"route": "batch.detail"}))
        .await?;
    let narrowed = fixture
        .call(
            "projection.read",
            json!({"route": "batch.detail", "key": key}),
        )
        .await?;
    let rows = narrowed["rows"].as_array().ok_or("rows")?;
    assert_eq!(rows[0]["key"], key);
    assert!(rows.len() < every["rows"].as_array().map_or(0, Vec::len));

    let task = fixture
        .call("projection.read", json!({"route": "search", "filter": RUN}))
        .await?;
    assert_eq!(task["rows"].as_array().map(Vec::len), Some(1));
    let limited = fixture
        .call("projection.read", json!({"route": "history", "limit": 2}))
        .await?;
    assert_eq!(limited["rows"].as_array().map(Vec::len), Some(2));

    let unknown = fixture
        .call(
            "projection.read",
            json!({"route": "task.detail", "key": "EAWF-9999"}),
        )
        .await?;
    assert_eq!(refusal(&unknown)?, ErrorCode::IdentityNotFound);
    let windowed = fixture
        .call(
            "projection.read",
            json!({"route": "track", "window": {"from": 0}}),
        )
        .await?;
    assert_eq!(refusal(&windowed)?, ErrorCode::SchemaValidationFailed);
    let backlog = fixture
        .call("projection.read", json!({"route": "backlog"}))
        .await;
    assert!(
        backlog
            .as_ref()
            .is_err_and(|error| error.to_string().contains("-32602")),
        "{backlog:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entity_routes_imported_seals_read_released_or_accepted_whatever_the_tag() -> TestResult {
    let fixture = Fixture::imported("F5-phases").await?;
    git(&fixture.root, &["tag", "v0.1.0"])?;
    let (released, accepted) = fixture
        .index(|index| {
            let with = |versioned: bool| {
                index
                    .seals()
                    .find(|seal| {
                        seal.imported
                            .as_ref()
                            .is_some_and(|imported| imported.version.is_some() == versioned)
                    })
                    .map(|seal| seal.milestone.as_str().to_owned())
            };
            (with(true), with(false))
        })
        .await?;
    let released = released.ok_or("an imported seal naming a version")?;
    let accepted = accepted.ok_or("an imported seal with version null")?;
    // The v-tag contains the commit that added the version-null seal.
    let seal_path = format!(".ea/state/{accepted}.json");
    let added = git(
        &fixture.root,
        &[
            "log",
            "-1",
            "--diff-filter=A",
            "--format=%H",
            "--",
            &seal_path,
        ],
    )?;
    let tags = git(&fixture.root, &["tag", "--contains", added.trim()])?;
    assert_eq!(tags.trim(), "v0.1.0");

    for (key, status) in [(&released, "RELEASED"), (&accepted, "ACCEPTED")] {
        let shown = fixture
            .call("entity.show", json!({"group": "milestone", "key": key}))
            .await?;
        assert_eq!(shown["record"]["status"], status, "{key}");
        assert_eq!(
            shown["record"]["detail"]["milestone"]["sealed"], true,
            "{key}"
        );
        let read = fixture
            .call("projection.read", json!({"route": "milestone", "key": key}))
            .await?;
        let row = read["rows"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["key"] == json!(key)))
            .ok_or_else(|| format!("no row {key} in {read}"))?;
        assert_eq!(row["status"]["value"], status, "{key}");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn slow_read_does_not_stall_ping() -> TestResult {
    held_read::pings_beside_held_reads()
}

#[cfg(unix)]
mod held_read {
    use std::error::Error;
    use std::fs;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use eawf_hub::jsonrpc::RpcError;
    use eawf_hub::ops::read::read_index;
    use eawf_hub::ops::{Call, Dispatch, Method, Reply, TABLES};
    use eawf_hub::resolve::repo_for;
    use eawf_hub::runtime::{self, WORKER_THREADS};
    use eawf_hub::server::{Hub, HubParts, serve};
    use eawf_hub::transport::PeerIdentity;
    use eawf_hub::transport::unix;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::UnixStream;

    use super::Fixture;

    /// How long the held read keeps its blocking thread.
    const HOLD: Duration = Duration::from_secs(2);

    /// How many pings are timed while the read is held.
    const PINGS: usize = 100;

    /// The p99 a ping must stay under.
    const PING_P99: Duration = Duration::from_millis(10);

    /// A read of the fixture repository's index that holds its thread for
    /// [`HOLD`], through the helper every entity read runs on.
    fn held_read(call: Call) -> Reply {
        Box::pin(async move {
            let cwd: std::path::PathBuf = call.params["cwd"]
                .as_str()
                .ok_or_else(|| RpcError::InvalidParams("cwd".to_owned()))?
                .into();
            let state = repo_for(&call.hub, &cwd)
                .await
                .map_err(|refusal| RpcError::Internal(format!("{refusal:?}")))?;
            read_index(state, |index, _, _| {
                std::thread::sleep(HOLD);
                index.last_seq()
            })
            .await?;
            Ok(Value::Null)
        })
    }

    const HELD: &[Method] = &[Method {
        name: "test.held_read",
        handler: held_read,
    }];

    async fn send(stream: &mut UnixStream, frame: &Value) -> std::io::Result<()> {
        stream.write_all(format!("{frame}\n").as_bytes()).await
    }

    async fn reply(stream: &mut BufReader<UnixStream>) -> Result<Value, Box<dyn Error>> {
        let mut line = String::new();
        stream.read_line(&mut line).await?;
        Ok(serde_json::from_str(&line)?)
    }

    /// Times pings on one connection while a read is held on each worker
    /// thread's worth of other connections.
    pub fn pings_beside_held_reads() -> Result<(), Box<dyn Error>> {
        runtime::build()?.block_on(async {
            let dir = tempfile::tempdir()?;
            let root = fs::canonicalize(dir.path())?;
            fs::create_dir_all(root.join(".ea").join("state"))?;
            let fixture = Fixture::registered(dir, root, "ABC", false)?;
            let mut tables: Vec<&[Method]> = TABLES.to_vec();
            tables.push(HELD);
            let owner = PeerIdentity::Uid(eawf_platform::process::effective_uid());
            let hub = Arc::new(Hub::new(HubParts {
                dispatch: Dispatch::new(&tables),
                ..HubParts::new(
                    owner,
                    Arc::clone(&fixture.hub.repos),
                    eawf_hub::registry::RegistryTask::load(fixture.hub.registry.identity().clone()),
                )
            }));
            let socket_dir = tempfile::tempdir()?;
            let path = socket_dir.path().join("hub.sock");
            let server = tokio::spawn(serve(unix::bind(&path)?, hub));

            // One held read per worker thread: a read run on a worker
            // would leave none for the pings.
            let held_frame = json!({"jsonrpc": "2.0", "id": 1, "method": "test.held_read",
                "params": {"cwd": fixture.root}});
            let mut held = Vec::new();
            for _ in 0..WORKER_THREADS {
                let mut stream = unix::connect(&path).await?;
                send(&mut stream, &held_frame).await?;
                held.push(BufReader::new(stream));
            }
            let started = Instant::now();
            tokio::time::sleep(Duration::from_millis(200)).await;

            let mut pinger = BufReader::new(unix::connect(&path).await?);
            let ping = json!({"jsonrpc": "2.0", "id": 2, "method": "daemon.ping", "params": {}});
            let mut latencies = Vec::with_capacity(PINGS);
            for _ in 0..PINGS {
                let sent = Instant::now();
                send(pinger.get_mut(), &ping).await?;
                let answered = reply(&mut pinger).await?;
                latencies.push(sent.elapsed());
                assert_eq!(
                    answered["result"]["protocol"],
                    eawf_model::protocol::PROTOCOL
                );
            }
            let pinged_by = started.elapsed();
            for stream in &mut held {
                let answered = reply(stream).await?;
                assert_eq!(answered["result"], Value::Null, "{answered}");
            }
            let held_for = started.elapsed();
            server.abort();

            latencies.sort();
            let p99 = latencies[PINGS * 99 / 100 - 1];
            assert!(
                pinged_by < HOLD,
                "the pings ran after the read ended: {pinged_by:?}"
            );
            assert!(held_for >= HOLD, "the read was not held: {held_for:?}");
            assert!(p99 < PING_P99, "ping p99 {p99:?} while a read is held");
            Ok(())
        })
    }
}
