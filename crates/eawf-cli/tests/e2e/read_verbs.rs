//! The read, lifecycle and payload verbs of the built `eawf` against a
//! test hub over an imported fixture repository: status and every served
//! entity group read through the binary, payload `--check` with the hub
//! stopped and the plan dry run with the hub up, and the repository
//! identity refusals of the exit table.
#![cfg(unix)]

use std::error::Error;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use eawf_layout::process::command;
use eawf_layout::{Class, Instance, LocalKind, Repo};
use eawf_model::format::FORMAT_WRITE;
use eawf_model::keys::{ProjectCode, RunKey, TaskKey};
use eawf_model::release::{ApprovalClass, GateRun, ReleaseApproval, ReleaseCacheFile};
use eawf_model::status::{Lifecycle as _, RunStatus, TaskStatus};
use eawf_model::urn::{EntityKey, Urn, UrnTarget};
use eawf_store::format::FormatPolicy;
use eawf_store::import::convert::{Counterpart, prepare};
use eawf_store::import::legacy::read_tree;
use eawf_store::import::{self, Options, Outcome};
use eawf_store::log::{Log, NewRecord, SystemClock};
use eawf_store::record::{Body, RunStatusSet, TaskStatusSet, WriterInfo};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use eawf_testkit::TestHome;
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// Environment variables set for one run of the binary.
type Vars<'a> = &'a [(&'a str, &'a OsStr)];

/// The legacy fixture trees of the store's importer tests.
const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../eawf-store/tests/fixtures/legacy"
);

/// The legacy fixture whose import holds a record in every entity group.
const FIXTURE: &str = "F5-phases";

/// The Run the fixture moves, so the Run group holds a record.
const RUN: &str = "RUN-00000001";

/// The hub's registry file in its home.
const REGISTRY_FILE: &str = "registry.json";

/// The entity groups the hub serves, each with the collection its list
/// rows sit in when the group reads a projection route.
const GROUPS: [(&str, Option<&str>); 10] = [
    ("milestone", None),
    ("plan", None),
    ("batch", Some("batch")),
    ("task", None),
    ("run", Some("run")),
    ("track", Some("track")),
    ("decision", None),
    ("action", None),
    ("question", None),
    ("release", None),
];

/// A key the fixture holds for no PlanRevision.
const FREE_PLAN: &str = "PRV-0900";

fn git(dir: &Path, args: &[&str]) -> TestResult<String> {
    let output = command("git")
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

/// Makes `dir` a git repository with an identity and one commit of
/// everything in it, `.ea/` included.
fn commit_all(dir: &Path) -> TestResult {
    git(dir, &["init", "--quiet", "--initial-branch=main"])?;
    git(dir, &["config", "user.name", "eawf fixture"])?;
    git(dir, &["config", "user.email", ""])?;
    git(dir, &["add", "--all", "--force"])?;
    git(
        dir,
        &["commit", "--quiet", "--allow-empty", "-m", "fixture"],
    )?;
    Ok(())
}

fn writer(home: &TestHome) -> TestResult<WriterInfo> {
    Ok(WriterInfo {
        version: env!("CARGO_PKG_VERSION").parse()?,
        instance: Instance::parse(home.instance())?,
    })
}

/// The registry entry of the git repository at `root` under `code`.
fn entry(root: &Path, code: &str) -> TestResult<RepoEntry> {
    let common_dir = root.join(".git");
    Ok(RepoEntry {
        code: code.parse()?,
        repo_id: repo_id(&common_dir)?,
        main_root: root.to_path_buf(),
        common_dir: Some(common_dir),
        workspace: None,
        registered_at: "2026-01-01T00:00:00Z".parse()?,
    })
}

/// Writes the registry of `home` holding `entries`.
fn register(home: &TestHome, entries: Vec<RepoEntry>) -> TestResult {
    Registry {
        repos: entries
            .into_iter()
            .map(|entry| (entry.code.as_str().to_owned(), entry))
            .collect(),
        ..Registry::default()
    }
    .write(&home.roots().hub_home.join(REGISTRY_FILE))?;
    Ok(())
}

/// Imports [`FIXTURE`] into a committed git repository under `parent`,
/// moves [`RUN`] to RUNNING and caches its first release, so every entity
/// group holds a record and every show answers. Returns the main checkout
/// and the project code.
fn imported(home: &TestHome, parent: &Path) -> TestResult<(PathBuf, String)> {
    let root = parent.join("main");
    fs::create_dir_all(&root)?;
    let root = fs::canonicalize(root)?;
    let archive = File::open(Path::new(FIXTURES).join(format!("{FIXTURE}.tar.gz")))?;
    let status = command("tar")
        .args(["-xzf", "-"])
        .current_dir(&root)
        .stdin(Stdio::from(archive))
        .status()?;
    if !status.success() {
        return Err(format!("tar could not unpack {FIXTURE}: {status}").into());
    }
    let legacy = Repo {
        main_root: root.clone(),
        class: Class::Legacy07,
    };
    let tree = read_tree(&legacy)?;
    let code = tree.project.code.clone();
    let conversion = prepare(&tree, Counterpart::Alone)?;
    let log = Log::open(&legacy, code.parse()?, writer(home)?, |_| {})?;
    conversion.write_state(&legacy, log)?;
    conversion.write_committed(&legacy)?;
    fs::remove_dir_all(root.join(".ea").join("generations"))?;
    let repo = Repo {
        main_root: root.clone(),
        class: Class::Managed,
    };
    Log::open(&repo, code.parse()?, writer(home)?, |_| {})?.append(NewRecord {
        actor: "hub".to_owned(),
        body: Body::RunStatus(RunStatusSet::moved(
            RUN.parse::<RunKey>()?,
            RunStatus::Running,
            None,
        )),
    })?;
    commit_all(&root)?;
    Ok((root, code))
}

/// Writes the release cache file of `version` in `root`, as the hub's
/// release step would.
fn cache_release(root: &Path, version: &str) -> TestResult {
    let repo = Repo {
        main_root: root.to_path_buf(),
        class: Class::Managed,
    };
    let file = ReleaseCacheFile {
        version: version.parse()?,
        sha: "0".repeat(40),
        tag: format!("v{version}"),
        gate: GateRun {
            run_id: "1".to_owned(),
            conclusion: "success".to_owned(),
        },
        manifest_digest: None,
        approval: ReleaseApproval {
            principal: "OP-0001".to_owned(),
            question_id: "ACT-0001".to_owned(),
            approved_at: "2026-01-01T00:00:00Z".to_owned(),
            class: ApprovalClass::Asked,
            approval_digest: "sha256:0".to_owned(),
        },
        windows_jail: None,
        targets: Vec::new(),
        steps: Vec::new(),
    };
    let folder = repo.local(LocalKind::Release)?;
    fs::write(
        folder.join(format!("{version}.json")),
        serde_json::to_vec(&file)?,
    )?;
    Ok(())
}

/// Runs the built `eawf` in `cwd` against the hub home `home`, with
/// `extra` set in its environment.
fn eawf(home: &Path, cwd: &Path, args: &[&str], extra: Vars<'_>) -> TestResult<Output> {
    let mut eawf = command(env!("CARGO_BIN_EXE_eawf"));
    eawf.args(args)
        .current_dir(cwd)
        .env("EAWF_HOME", home)
        .env_remove("EAWF_INSTANCE")
        .env_remove("EAWF_ROOT")
        .stdin(Stdio::null());
    for (name, value) in extra {
        eawf.env(name, value);
    }
    Ok(eawf.output()?)
}

/// Returns the one JSON document `output` printed on stdout.
fn document(output: &Output) -> TestResult<Value> {
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Runs `eawf <args> --json`, checks it exits 0 with the success
/// envelope, and returns the result.
fn read_ok(home: &Path, cwd: &Path, args: &[&str]) -> TestResult<Value> {
    let mut args = args.to_vec();
    args.push("--json");
    let output = eawf(home, cwd, &args, &[])?;
    let shown = String::from_utf8_lossy(&output.stdout).into_owned();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{args:?}: {shown}{}",
        stderr(&output)
    );
    let mut envelope = document(&output)?;
    assert_eq!(envelope["status"], "ok", "{args:?}");
    Ok(envelope["result"].take())
}

/// Returns the first key a list result holds for `group`.
fn first_key(result: &Value, collection: Option<&str>) -> Option<String> {
    result["rows"]
        .as_array()?
        .iter()
        .find(|row| collection.is_none_or(|collection| row["collection"] == collection))
        .and_then(|row| row["key"].as_str())
        .map(str::to_owned)
}

#[test]
fn read_verbs_status_and_every_served_group_list_and_show_through_the_binary() -> TestResult {
    let home = TestHome::new()?;
    let dir = TempDir::new()?;
    let (root, code) = imported(&home, dir.path())?;
    register(&home, vec![entry(&root, &code)?])?;
    let hub = home.spawn()?;
    let home = hub.home().path();

    let status = read_ok(home, &root, &["status"])?;
    assert!(status["native"]["open_task_count"].is_u64(), "{status}");

    let mut releases = Vec::new();
    for (group, collection) in GROUPS {
        let listed = read_ok(home, &root, &[group, "list"])?;
        let key = match group {
            // The question reads answer legacy rows; a pending action's
            // key is a question key.
            "question" => first_key(&read_ok(home, &root, &["action", "list"])?, None),
            _ => first_key(&listed, collection),
        }
        .ok_or_else(|| format!("the fixture lists no {group}: {listed}"))?;
        if group == "release" {
            cache_release(&root, &key)?;
            releases.push(key.clone());
        }
        let shown = read_ok(home, &root, &[group, "show", &key])?;
        let text = shown.to_string();
        assert!(text.contains(&key), "{group} show {key}: {text}");
    }
    assert_eq!(releases.len(), 1);

    // Text mode prints the human rendering on stdout and nothing on stderr.
    let output = eawf(home, &root, &["task", "list"], &[])?;
    assert_eq!(output.status.code(), Some(0));
    assert!(!output.stdout.is_empty());
    assert_eq!(stderr(&output), "");
    let output = eawf(home, &root, &["status"], &[])?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        text.starts_with("hub: eawfd ") && text.contains("open tasks: "),
        "{text}"
    );
    Ok(())
}

#[test]
fn read_verbs_unknown_key_exits_1_with_identity_not_found() -> TestResult {
    let home = TestHome::new()?;
    let dir = TempDir::new()?;
    let (root, code) = imported(&home, dir.path())?;
    register(&home, vec![entry(&root, &code)?])?;
    let hub = home.spawn()?;
    let output = eawf(
        hub.home().path(),
        &root,
        &["milestone", "show", "MLS-0999", "--json"],
        &[],
    )?;
    assert_eq!(output.status.code(), Some(1));
    let refused = document(&output)?;
    assert_eq!(refused["errors"][0]["code"], "identity_not_found");
    assert_eq!(stderr(&output), "");
    Ok(())
}

/// A copy of the plan example whose proposal is keyed [`FREE_PLAN`], has
/// the code of the fixture's repository and names the Track it holds.
fn plan_example(home: &Path, cwd: &Path) -> TestResult<Value> {
    let output = eawf(home, cwd, &["plan", "submit", "--example"], &[])?;
    assert_eq!(output.status.code(), Some(0));
    let example = document(&output)?.to_string();
    let mut plan: Value = serde_json::from_str(&example.replace("ABC", "EAWF"))?;
    plan["proposal"]["key"] = json!(FREE_PLAN);
    let track = &mut plan["proposal"]["body"]["milestone"]["primary_track_ref"];
    let urn = track.as_str().ok_or("primary_track_ref")?;
    *track = json!(urn.replace("TRK-CORE", "TRK-EAWF-CORE"));
    Ok(plan)
}

/// One criterion of a planned Task, binding the gates `gate_ids`.
fn criterion(id: &str, gate_ids: &[&str]) -> Value {
    json!({
        "id": id,
        "text": "the build passes",
        "kind": "behavioral",
        "acceptance_style": "binary",
        "evidence_kind": "deterministic",
        "gate_ids": gate_ids,
        "required": true,
        "waiver_reason": null,
        "quality_dimension": "functional_suitability",
        "measurable_signal": "just test exits 0",
        "response": null,
        "oracle_tier": null,
        "contract_refs": [],
        "accepted_risk_decision_ref": null,
    })
}

#[test]
fn payload_check_with_the_hub_stopped_and_plan_submit_dry_run_with_it_up() -> TestResult {
    // With no hub at all: each payload verb but plan submit checks its own
    // example, and a file with two violations lists both.
    let stopped = TestHome::new()?;
    let dir = TempDir::new()?;
    let example = eawf(stopped.path(), dir.path(), &["ask", "--example"], &[])?;
    assert_eq!(example.status.code(), Some(0), "{}", stderr(&example));
    let file = dir.path().join("ask.json");
    fs::write(&file, &example.stdout)?;
    let spec = file.to_string_lossy().into_owned();
    let checked = eawf(
        stopped.path(),
        dir.path(),
        &["ask", "--from-spec", &spec, "--check"],
        &[],
    )?;
    assert_eq!(checked.status.code(), Some(0), "{}", stderr(&checked));

    let mut broken: Value = serde_json::from_slice(&example.stdout)?;
    broken["revision"] = json!(0);
    broken["colour"] = json!("blue");
    fs::write(&file, broken.to_string())?;
    let refused = eawf(
        stopped.path(),
        dir.path(),
        &["ask", "--from-spec", &spec, "--check", "--json"],
        &[],
    )?;
    assert_eq!(refused.status.code(), Some(2));
    let errors = document(&refused)?["errors"].clone();
    let fields: Vec<&str> = errors
        .as_array()
        .ok_or("errors[]")?
        .iter()
        .filter_map(|error| error["entity_ref"].as_str())
        .collect();
    assert_eq!(fields, ["colour", "revision"]);

    // With the hub up: plan submit --check runs every plan rule as a dry
    // run and files nothing.
    let home = TestHome::new()?;
    let (root, code) = imported(&home, dir.path())?;
    register(&home, vec![entry(&root, &code)?])?;
    let hub = home.spawn()?;
    let home = hub.home().path();
    let before = read_ok(home, &root, &["plan", "list"])?;

    let project: ProjectCode = code.parse()?;
    let urn = |key: EntityKey| -> TestResult<String> {
        Ok(Urn::new(UrnTarget::Entity {
            workspace: project.clone(),
            project: project.clone(),
            repository: project.clone(),
            key,
        })?
        .to_string())
    };
    let task = |criteria: Value, gates: Value| -> TestResult<Value> {
        Ok(json!({
            "urn": urn(EntityKey::Task(format!("{code}-0900").parse::<TaskKey>()?))?,
            "batch_ref": urn(EntityKey::Batch("BAT-0900".parse()?))?,
            "priority": "P1",
            "intent": "Ship the first release.",
            "criteria": criteria,
            "gates": gates,
            "run_purpose": null,
        }))
    };
    // The example has no Batch, and a first plan needs one with a Task.
    let mut valid = plan_example(home, &root)?;
    let milestone = valid["proposal"]["body"]["milestone_urn"]
        .as_str()
        .ok_or("milestone_urn")?;
    let repository = milestone.replace("milestone/MLS-0001", &format!("repository/{code}"));
    valid["proposal"]["body"]["batches"] = json!([{
        "urn": urn(EntityKey::Batch("BAT-0900".parse()?))?,
        "repository_ref": repository,
    }]);
    valid["proposal"]["body"]["tasks"] = json!([task(
        json!([criterion("c1", &["g1"])]),
        json!([{"id": "g1", "argv": ["just", "test"]}]),
    )?]);
    let file = dir.path().join("plan.json");
    fs::write(&file, valid.to_string())?;
    let spec = file.to_string_lossy().into_owned();
    let output = eawf(
        home,
        &root,
        &["plan", "submit", "--from-spec", &spec, "--check", "--json"],
        &[],
    )?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(document(&output)?["result"]["result"]["dry_run"], true);

    let mut invalid = valid.clone();
    invalid["proposal"]["body"]["tasks"] = json!([task(
        json!([criterion("c1", &[]), criterion("c2", &["g9"])]),
        json!([]),
    )?]);
    fs::write(&file, invalid.to_string())?;
    let output = eawf(
        home,
        &root,
        &["plan", "submit", "--from-spec", &spec, "--check", "--json"],
        &[],
    )?;
    assert_eq!(
        output.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let refused = document(&output)?;
    let guards: Vec<&str> = refused["errors"]
        .as_array()
        .ok_or("errors[]")?
        .iter()
        .filter_map(|error| error["guard"].as_str())
        .collect();
    assert_eq!(guards, ["ungated_criterion", "unresolved_gate"]);
    assert!(refused["correlation_id"].is_string(), "the hub answered");

    let after = read_ok(home, &root, &["plan", "list"])?;
    assert_eq!(before, after, "a dry run files no PlanRevision");
    Ok(())
}

/// A registered repository of project `NEW` whose store a newer build
/// wrote, in a format above this binary's.
fn newer_store(home: &TestHome, parent: &Path) -> TestResult<PathBuf> {
    let root = parent.join("newer");
    fs::create_dir_all(root.join(".ea").join("state"))?;
    let root = fs::canonicalize(root)?;
    let repo = Repo {
        main_root: root.clone(),
        class: Class::Managed,
    };
    // Only the segment headers state a format: a repository file would
    // state the current one and the log would refuse to write over it.
    let policy = FormatPolicy {
        read_min: FORMAT_WRITE + 1,
        write: FORMAT_WRITE + 1,
    };
    let newer = WriterInfo {
        version: "9.0.0".parse()?,
        instance: Instance::parse(home.instance())?,
    };
    Log::with_policy(&repo, "NEW".parse()?, newer, SystemClock, policy, |_| {})?.append(
        NewRecord {
            actor: "operator:OP-0001".to_owned(),
            body: Body::TaskStatus(TaskStatusSet {
                task: "NEW-0001".parse::<TaskKey>()?,
                status: TaskStatus::ALL[0],
                request: None,
            }),
        },
    )?;
    commit_all(&root)?;
    Ok(root)
}

#[test]
fn status_identity_resolves_the_main_checkout_and_refuses_bad_roots() -> TestResult {
    let home = TestHome::new()?;
    let dir = TempDir::new()?;
    let (root, code) = imported(&home, dir.path())?;
    let newer = newer_store(&home, dir.path())?;
    register(&home, vec![entry(&root, &code)?, entry(&newer, "NEW")?])?;
    let linked = dir.path().join("linked");
    git(
        &root,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "linked",
            &linked.to_string_lossy(),
        ],
    )?;
    let bare = dir.path().join("bare.git");
    fs::create_dir_all(&bare)?;
    git(&bare, &["init", "--quiet", "--bare"])?;
    let plain = dir.path().join("plain");
    fs::create_dir_all(&plain)?;
    git(&plain, &["init", "--quiet"])?;
    let hub = home.spawn()?;
    let home = hub.home().path();

    // From the main checkout and from a linked worktree: one status.
    let main = read_ok(home, &root, &["status"])?;
    let worktree = read_ok(home, &linked, &["status"])?;
    let native = &main["native"];
    assert!(
        native["open_task_count"]
            .as_u64()
            .is_some_and(|count| count > 0),
        "{main}"
    );
    assert_eq!(
        worktree["native"]["active_milestone"],
        native["active_milestone"]
    );
    assert_eq!(
        worktree["native"]["open_task_count"],
        native["open_task_count"]
    );

    // The identity refusals exit 1 with the texts of repository discovery.
    let cases: [(&Path, Vars<'_>, &str); 3] = [
        (
            &root,
            &[("EAWF_ROOT", linked.as_os_str())],
            "is a linked worktree; its .ea is never used",
        ),
        (
            &bare,
            &[],
            "bare repository: pass -w <checkout> or set EAWF_ROOT",
        ),
        (&plain, &[], "not an eawf repository"),
    ];
    for (cwd, extra, text) in cases {
        let output = eawf(home, cwd, &["status"], extra)?;
        assert_eq!(output.status.code(), Some(1), "{text}");
        assert!(stderr(&output).contains(text), "{}", stderr(&output));
        assert!(stderr(&output).contains("exit_code: 1 (USER_ERROR)"));
        assert!(output.stdout.is_empty());
    }

    // A store of a newer format exits 6, the status its code maps to.
    let output = eawf(home, &newer, &["status", "--json"], &[])?;
    assert_eq!(
        output.status.code(),
        Some(6),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let refused = document(&output)?;
    assert_eq!(refused["errors"][0]["code"], "store_format_newer");
    assert_eq!(refused["exit_code"], 6);
    Ok(())
}

#[test]
fn status_identity_refuses_a_configuration_key_outside_its_layer_with_exit_2() -> TestResult {
    let home = TestHome::new()?;
    let dir = TempDir::new()?;
    let cases = [
        (
            Repo::CONFIG_REL,
            "schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n\n[accounts.claude]\nauth = \"oauth\"\n",
        ),
        (
            Repo::LOCAL_CONFIG_REL,
            "schema_version = \"2.0\"\n\n[local]\nscratch_root = \"/x\"\n",
        ),
    ];
    for (index, (file, text)) in cases.into_iter().enumerate() {
        let root = dir.path().join(format!("tree-{index}"));
        fs::create_dir_all(root.join(Repo::SEAL_DIR_REL))?;
        git(&root, &["init", "--quiet"])?;
        if file != Repo::CONFIG_REL {
            fs::write(
                root.join(Repo::CONFIG_REL),
                "schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n",
            )?;
        }
        let path = root.join(file);
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(&path, text)?;
        let output = eawf(home.path(), &root, &["status", "--json"], &[])?;
        assert_eq!(
            output.status.code(),
            Some(2),
            "{file}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        let refused = document(&output)?;
        assert_eq!(
            refused["errors"][0]["code"], "config_layer_refused",
            "{file}"
        );
        assert_eq!(
            refused["correlation_id"],
            Value::Null,
            "{file}: no hub call"
        );
    }
    Ok(())
}

#[test]
fn read_verbs_refuse_an_unbuilt_flag_or_argument_as_not_built() -> TestResult {
    let home = TempDir::new()?;
    let cwd = TempDir::new()?;
    for (args, word) in [
        (&["hub", "logs", "--tail", "5"][..], "--tail"),
        (&["task", "list", "--status", "PLANNED"], "--status"),
        (&["validate", "state.json"], "<path>"),
        (&["schema", "dump", "--schema-only"], "--schema-only"),
        (&["help", "exit-codes"], "<topic>"),
        (&["config", "check", "--composed"], "--composed"),
    ] {
        let mut argv = vec!["--json"];
        argv.extend_from_slice(args);
        let output = eawf(home.path(), cwd.path(), &argv, &[])?;
        assert_eq!(
            output.status.code(),
            Some(1),
            "{args:?}: {}",
            stderr(&output)
        );
        let refused = document(&output)?;
        let error = &refused["errors"][0];
        assert_eq!(error["code"], "usage_error", "{args:?}");
        assert_eq!(error["entity_ref"], word, "{args:?}");
        assert_eq!(
            error["remediation"],
            format!(
                "not built in {}; planned for 0.1.0-dev.7",
                env!("CARGO_PKG_VERSION")
            ),
            "{args:?}"
        );
    }
    Ok(())
}

#[test]
fn read_verbs_help_prints_one_json_document_with_json() -> TestResult {
    let home = TempDir::new()?;
    let cwd = TempDir::new()?;
    let output = eawf(home.path(), cwd.path(), &["--json", "help"], &[])?;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let envelope = document(&output)?;
    assert_eq!(envelope["status"], "ok");
    assert_eq!(envelope["operation"], "help");
    let text = envelope["result"]["text"].as_str().unwrap_or_default();
    assert!(text.contains("eawf verbs --json"), "{text}");
    let plain = eawf(home.path(), cwd.path(), &["help"], &[])?;
    assert_eq!(String::from_utf8_lossy(&plain.stdout), text);
    Ok(())
}

#[test]
fn workspace_status_on_a_shadow_import_answers_no_member_rows() -> TestResult {
    let home = TestHome::new()?;
    let dir = TempDir::new()?;
    let source = fs::canonicalize(dir.path())?.join("source");
    fs::create_dir_all(&source)?;
    let archive = File::open(Path::new(FIXTURES).join(format!("{FIXTURE}.tar.gz")))?;
    let status = command("tar")
        .args(["-xzf", "-"])
        .current_dir(&source)
        .stdin(Stdio::from(archive))
        .status()?;
    assert!(status.success(), "tar could not unpack {FIXTURE}: {status}");
    commit_all(&source)?;
    let hub_home = home.roots().hub_home.clone();
    let outcome = import::run(&Options {
        repo: source,
        from: None,
        shadow: true,
        dry_run: false,
        allow_old_clients: true,
        hub_home: hub_home.clone(),
        instance: Instance::parse(home.instance())?,
    })?;
    assert!(matches!(outcome, Outcome::Imported(_)), "{outcome:?}");
    let shadow = fs::read_dir(hub_home.join("shadow"))?
        .next()
        .ok_or("the shadow import published no folder")??
        .path();
    let instance = home.instance().to_owned();
    let hub = home.spawn()?;
    let vars: Vars<'_> = &[
        ("EAWF_INSTANCE", OsStr::new(&instance)),
        ("EAWF_ROOT", shadow.as_os_str()),
    ];

    // Spec 06 shadow rule 4: repo_not_registered does not apply to the
    // reads of a shadow, which belongs to no workspace.
    let output = eawf(
        hub.home().path(),
        &shadow,
        &["--json", "workspace", "status"],
        vars,
    )?;
    let envelope = document(&output)?;
    assert_eq!(output.status.code(), Some(0), "{envelope}");
    assert_eq!(envelope["status"], "ok", "{envelope}");
    assert_eq!(
        envelope["result"],
        json!({"route": "workspace", "cursor": "0", "rows": []})
    );
    let text = eawf(hub.home().path(), &shadow, &["workspace", "status"], vars)?;
    assert_eq!(text.status.code(), Some(0), "{}", stderr(&text));
    assert!(String::from_utf8_lossy(&text.stdout).starts_with("CODE "));
    Ok(())
}

#[test]
fn task_edit_takes_the_revision_entity_show_answers_on_each_transition() -> TestResult {
    let home = TestHome::new()?;
    let dir = TempDir::new()?;
    let root = fs::canonicalize(dir.path())?.join("abc");
    fs::create_dir_all(&root)?;
    let repo = Repo {
        main_root: root.clone(),
        class: Class::Managed,
    };
    if let Some(folder) = repo.decisions().parent() {
        fs::create_dir_all(folder)?;
    }
    fs::write(repo.decisions(), "")?;
    fs::write(
        repo.config(),
        "schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n",
    )?;
    commit_all(&root)?;
    register(&home, vec![entry(&root, "ABC")?])?;
    let hub = home.spawn()?;
    let home = hub.home().path();
    let actor = "operator:OP-0001";

    for args in [
        &[
            "track", "create", "TRK-CORE", "--name", "Core", "--actor", actor,
        ][..],
        &[
            "milestone",
            "create",
            "MLS-0001",
            "--track",
            "TRK-CORE",
            "--title",
            "M",
            "--actor",
            actor,
        ],
        &[
            "task", "create", "ABC-0001", "--title", "Ship", "--intent", "Ship it.", "--actor",
            actor,
        ],
    ] {
        let output = eawf(home, &root, args, &[])?;
        assert_eq!(
            output.status.code(),
            Some(0),
            "{args:?}: {}",
            stderr(&output)
        );
    }
    // A Track and a Milestone the hub created are listed and shown.
    for (group, key) in [("track", "TRK-CORE"), ("milestone", "MLS-0001")] {
        let listed = read_ok(home, &root, &[group, "list"])?;
        assert_eq!(first_key(&listed, None).as_deref(), Some(key), "{listed}");
        read_ok(home, &root, &[group, "show", key])?;
    }
    // Each edit reads the Task's revision through entity.show.
    for to in ["PLANNED", "DRAFT", "PLANNED"] {
        let output = eawf(
            home,
            &root,
            &["--json", "task", "edit", "ABC-0001", "--to", to],
            &[],
        )?;
        assert_eq!(
            output.status.code(),
            Some(0),
            "edit to {to}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
    Ok(())
}
