//! Checks of the TypeScript Claude worker under `worker/claude/`, run from
//! cargo so every worker gate is a `just test` command.
//!
//! Each check that needs the package's tools copies the package into a
//! temporary folder under Cargo's target folder and installs it there
//! with `npm ci --omit=optional --ignore-scripts`, so parallel tests never
//! share a `node_modules` and the checkout stays clean. Node.js and npm are prerequisites: a test
//! fails, naming them, when either is missing.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use eawf_model::worker::{AuthSource, CacheTtl, Verdict, WorkerToHub};
use regex::Regex;
use serde_json::{Value, json};
use tempfile::TempDir;

/// The Agent SDK version the worker is built and certified against.
const SDK_VERSION: &str = "0.3.354";

/// The Agent SDK's npm package name.
const SDK_PACKAGE: &str = "@anthropic-ai/claude-agent-sdk";

/// The install flags every worker recipe passes to `npm ci`: platform
/// packages, which hold the 300 MB `claude` binary, are left out, and no
/// package script runs.
const INSTALL: &str = "npm ci --omit=optional --ignore-scripts";

/// The recipes that install the worker package.
const RECIPES: [&str; 2] = ["worker-build", "worker-test"];

fn workspace_root() -> Result<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")
}

fn package_dir() -> Result<PathBuf> {
    Ok(workspace_root()?.join("worker/claude"))
}

fn read_json(path: &Path) -> Result<Value> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

/// Runs `program` with `args` in `dir` and fails unless it exits 0.
///
/// # Errors
///
/// Returns an error naming the program when it cannot start, which means
/// Node.js or npm is not on `PATH`, or when it exits non-zero; the error
/// carries the program's stdout, and its stderr is the test's.
fn run(dir: &Path, program: &str, args: &[&str]) -> Result<Output> {
    // npm is a batch file on Windows, which a bare name does not find.
    let program = if program == "npm" && cfg!(windows) {
        "npm.cmd"
    } else {
        program
    };
    let output =
        timed_output(Command::new(program).args(args).current_dir(dir)).with_context(|| {
            format!("start {program}; the worker checks need Node.js and npm on PATH")
        })?;
    ensure!(
        output.status.success(),
        "{program} {} exited with {}\nstdout:\n{}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stdout)
    );
    Ok(output)
}

/// Runs `command` to completion and returns its status and stdout. Its
/// stderr is the test's, with npm logging at its verbose level, and the
/// command with its folder is printed there before it starts and its
/// status and time after it ends, so a check the test runner stops at its
/// timeout shows the step it was waiting on and what that step printed.
///
/// # Errors
///
/// Returns the error of starting `command` or of reading its output.
fn timed_output(command: &mut Command) -> std::io::Result<Output> {
    command
        .env("npm_config_loglevel", "verbose")
        .stderr(Stdio::inherit());
    let dir = command
        .get_current_dir()
        .map(|dir| dir.display().to_string())
        .unwrap_or_default();
    eprintln!("worker check: {command:?} in {dir}: started");
    let start = Instant::now();
    let output = command.output();
    let status = match &output {
        Ok(output) => output.status.to_string(),
        Err(error) => error.to_string(),
    };
    eprintln!(
        "worker check: {command:?}: {status} after {:.1?}",
        start.elapsed()
    );
    output
}

/// Copies `from` into `to`, leaving out installed packages and build
/// output a developer's own install may have left in the checkout.
fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to).with_context(|| format!("create {}", to.display()))?;
    for entry in fs::read_dir(from).with_context(|| format!("read {}", from.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        if name == "node_modules" || name == "dist" {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            copy_tree(&path, &to.join(&name))?;
        } else {
            fs::copy(&path, to.join(&name)).with_context(|| format!("copy {}", path.display()))?;
        }
    }
    Ok(())
}

/// A copy of the worker package in a temporary folder, installed with the
/// recipes' `npm ci` flags.
///
/// # Errors
///
/// Returns an error when the copy fails or `npm ci` cannot run or fails.
fn staged() -> Result<TempDir> {
    // Not the system temporary folder: on a hosted Windows runner that is
    // an 8.3 short path on the system drive, unlike the checkout, where
    // the worker recipes install, and the target folder in it.
    let dir =
        tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).context("create the temporary folder")?;
    copy_tree(&package_dir()?, dir.path())?;
    let install: Vec<&str> = INSTALL.split(' ').collect();
    run(dir.path(), install[0], &install[1..])?;
    Ok(dir)
}

/// The modules of `worker/claude/src/generated/` that differ from those the
/// staged package's generator writes from the schema files in `schemas`,
/// with the modules only one side has; sorted by file name.
///
/// # Errors
///
/// Returns an error when the generator fails or a folder cannot be read.
fn stale_modules(stage: &Path, schemas: &Path) -> Result<Vec<String>> {
    let fresh = stage.join("fresh");
    let schemas = schemas.to_str().context("the schema folder is UTF-8")?;
    let fresh_arg = fresh.to_str().context("the temporary folder is UTF-8")?;
    run(
        stage,
        "node",
        &["scripts/generate-types.mjs", schemas, fresh_arg],
    )?;
    let committed = package_dir()?.join("src/generated");
    let mut names = Vec::new();
    for dir in [&committed, &fresh] {
        for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
            names.push(entry?.file_name().to_string_lossy().into_owned());
        }
    }
    names.sort();
    names.dedup();
    let mut stale = Vec::new();
    for name in names {
        if fs::read(committed.join(&name)).ok() != fs::read(fresh.join(&name)).ok() {
            stale.push(name);
        }
    }
    Ok(stale)
}

#[test]
fn worker_claude_types_equal_those_generated_from_the_committed_schemas() -> Result<()> {
    let stage = staged()?;
    let stale = stale_modules(stage.path(), &workspace_root()?.join("schemas"))?;
    assert_eq!(
        stale,
        Vec::<String>::new(),
        "regenerate with `npm run generate` in worker/claude"
    );
    Ok(())
}

#[test]
fn worker_claude_types_go_stale_when_a_schema_file_changes() -> Result<()> {
    let stage = staged()?;
    let schemas = stage.path().join("schemas");
    fs::create_dir(&schemas)?;
    for name in ["AgentReport", "HubToWorker", "WorkerToHub"] {
        let file = format!("{name}.json");
        fs::copy(
            workspace_root()?.join("schemas").join(&file),
            schemas.join(&file),
        )?;
    }
    let report = schemas.join("AgentReport.json");
    let mut schema = read_json(&report)?;
    schema["properties"]
        .as_object_mut()
        .context("the AgentReport schema has properties")?
        .insert("added".to_owned(), json!({ "type": "string" }));
    fs::write(&report, serde_json::to_vec_pretty(&schema)?)?;
    assert_eq!(stale_modules(stage.path(), &schemas)?, ["AgentReport.ts"]);
    Ok(())
}

#[test]
fn worker_claude_types_pass_tsc_over_the_package() -> Result<()> {
    let stage = staged()?;
    run(stage.path(), "npm", &["run", "check"])?;
    Ok(())
}

/// The ways `package` and `lock`, a `package.json` and its
/// `package-lock.json`, fail to pin the Agent SDK and its platform
/// packages at exactly [`SDK_VERSION`] from the npm registry with an
/// integrity hash; empty when the pin holds.
fn sdk_pin_faults(package: &Value, lock: &Value) -> Vec<String> {
    let mut faults = Vec::new();
    for (file, declared) in [
        ("package.json", &package["dependencies"][SDK_PACKAGE]),
        (
            "package-lock.json root",
            &lock["packages"][""]["dependencies"][SDK_PACKAGE],
        ),
    ] {
        if declared != SDK_VERSION {
            faults.push(format!("{file} declares {declared}, not {SDK_VERSION}"));
        }
    }
    let sdk_key = format!("node_modules/{SDK_PACKAGE}");
    let Some(sdk) = lock["packages"].get(&sdk_key) else {
        faults.push(format!("package-lock.json has no {sdk_key}"));
        return faults;
    };
    let mut pinned = vec![(SDK_PACKAGE.to_owned(), sdk)];
    if let Some(platforms) = sdk["optionalDependencies"].as_object() {
        for name in platforms.keys() {
            let key = format!("node_modules/{name}");
            match lock["packages"].get(&key) {
                Some(entry) => pinned.push((name.clone(), entry)),
                None => faults.push(format!("package-lock.json has no {key}")),
            }
        }
    }
    for (name, entry) in pinned {
        if entry["version"] != SDK_VERSION {
            faults.push(format!("{name} is locked at {}", entry["version"]));
        }
        let base = name.rsplit('/').next().unwrap_or(&name);
        let tarball = format!("https://registry.npmjs.org/{name}/-/{base}-{SDK_VERSION}.tgz");
        if entry["resolved"] != tarball.as_str() {
            faults.push(format!("{name} resolves to {}", entry["resolved"]));
        }
        if !entry["integrity"]
            .as_str()
            .is_some_and(|hash| hash.starts_with("sha512-"))
        {
            faults.push(format!("{name} has no sha512 integrity hash"));
        }
    }
    faults
}

#[test]
fn worker_claude_lockfile_pins_the_agent_sdk_exactly() -> Result<()> {
    let dir = package_dir()?;
    let package = read_json(&dir.join("package.json"))?;
    let lock = read_json(&dir.join("package-lock.json"))?;
    assert_eq!(sdk_pin_faults(&package, &lock), Vec::<String>::new());
    let platforms = lock["packages"][format!("node_modules/{SDK_PACKAGE}")]["optionalDependencies"]
        .as_object()
        .map_or(0, serde_json::Map::len);
    assert!(platforms > 0, "the SDK lists its platform packages");
    Ok(())
}

#[test]
fn worker_claude_lockfile_flags_a_ranged_moved_or_unhashed_pin() -> Result<()> {
    let dir = package_dir()?;
    let package = read_json(&dir.join("package.json"))?;
    let lock = read_json(&dir.join("package-lock.json"))?;
    let sdk_key = format!("node_modules/{SDK_PACKAGE}");

    let mut ranged = package.clone();
    ranged["dependencies"][SDK_PACKAGE] = json!(format!("^{SDK_VERSION}"));
    assert_eq!(sdk_pin_faults(&ranged, &lock).len(), 1);

    let mut moved = lock.clone();
    moved["packages"][&sdk_key]["version"] = json!("0.3.355");
    assert_eq!(sdk_pin_faults(&package, &moved).len(), 1);

    let mut unhashed = lock.clone();
    unhashed["packages"][&sdk_key]
        .as_object_mut()
        .context("the SDK entry is an object")?
        .remove("integrity");
    assert_eq!(sdk_pin_faults(&package, &unhashed).len(), 1);

    let mut missing = lock;
    missing["packages"]
        .as_object_mut()
        .context("the lock's packages are an object")?
        .remove(&sdk_key);
    assert_eq!(sdk_pin_faults(&package, &missing).len(), 1);
    Ok(())
}

/// The recipes of [`RECIPES`] that `justfile` lacks, that never run
/// [`INSTALL`], or that install packages any other way; sorted.
fn install_faults(justfile: &str) -> Result<Vec<String>> {
    let other = Regex::new(r"\bnpm\s+(install|i|add|update)\b")?;
    let mut faults = Vec::new();
    for recipe in RECIPES {
        let header = Regex::new(&format!(r"(?m)^{}\s*:.*$", regex::escape(recipe)))?;
        let Some(found) = header.find(justfile) else {
            faults.push(format!("{recipe}: missing"));
            continue;
        };
        let body: Vec<&str> = justfile[found.end()..]
            .lines()
            .skip(1)
            .take_while(|line| line.starts_with(' ') || line.starts_with('\t'))
            .collect();
        let body = body.join("\n");
        if !body.contains(INSTALL) {
            faults.push(format!("{recipe}: does not run `{INSTALL}`"));
        }
        if other.is_match(&body) {
            faults.push(format!("{recipe}: installs packages without `{INSTALL}`"));
        }
    }
    faults.sort();
    Ok(faults)
}

#[test]
fn worker_claude_lockfile_recipes_install_without_optional_or_scripts() -> Result<()> {
    let justfile = fs::read_to_string(workspace_root()?.join("justfile"))?;
    assert_eq!(install_faults(&justfile)?, Vec::<String>::new());
    Ok(())
}

#[test]
fn worker_claude_lockfile_flags_a_recipe_that_installs_otherwise() -> Result<()> {
    let justfile = "\
worker-build:
    cd worker/claude && npm ci --ignore-scripts && npm run build

other:
    true
";
    assert_eq!(
        install_faults(justfile)?,
        [
            "worker-build: does not run `npm ci --omit=optional --ignore-scripts`",
            "worker-test: missing",
        ]
    );
    let justfile = "\
worker-build:
    cd worker/claude && npm ci --omit=optional --ignore-scripts && npm install
worker-test:
    cd worker/claude && npm ci --omit=optional --ignore-scripts
";
    assert_eq!(
        install_faults(justfile)?,
        ["worker-build: installs packages without `npm ci --omit=optional --ignore-scripts`"]
    );
    Ok(())
}

#[test]
fn worker_claude_lockfile_bundle_leaves_the_sdk_external() -> Result<()> {
    let package = read_json(&package_dir()?.join("package.json"))?;
    let build = package["scripts"]["build"]
        .as_str()
        .context("package.json has a build script")?;
    assert!(
        build.contains(&format!("--external:{SDK_PACKAGE}")),
        "the bundle marks the SDK external: {build}"
    );
    let stage = staged()?;
    run(stage.path(), "npm", &["run", "build"])?;
    // The node tests run the bundle against a stand-in SDK folder, which
    // only an SDK left out of the bundle and loaded from --sdk-dir reaches.
    let output = run(
        stage.path(),
        "node",
        &[
            "--test",
            "--test-reporter=tap",
            "--test-name-pattern=--sdk-dir",
            "test/worker.test.mjs",
        ],
    )?;
    let tap = String::from_utf8(output.stdout)?;
    assert!(
        tap.lines().any(|line| line == "# pass 3") && tap.lines().any(|line| line == "# fail 0"),
        "three --sdk-dir tests pass:\n{tap}"
    );
    Ok(())
}

/// The claude -p transcripts eawf-hub recorded, which the node tests'
/// fake `claude` replays.
fn claude_p_fixtures() -> Result<PathBuf> {
    Ok(workspace_root()?.join("crates/eawf-hub/tests/fixtures/claude-p"))
}

/// Builds the staged package and runs the node tests of `file`, a path
/// relative to the package, whose names start with `prefix` and a colon,
/// with `env` set beside the fixture folder; returns their TAP output.
///
/// # Errors
///
/// Returns an error when the build fails, Node.js cannot start or a node
/// test fails; the error carries the TAP output.
fn node_tests(stage: &Path, file: &str, prefix: &str, env: &[(&str, &Path)]) -> Result<String> {
    run(stage, "npm", &["run", "build"])?;
    let pattern = format!("--test-name-pattern=^{prefix}: ");
    let mut command = Command::new("node");
    command
        .args(["--test", "--test-reporter=tap", &pattern, file])
        .current_dir(stage)
        .env("CLAUDE_P_FIXTURES", claude_p_fixtures()?);
    for (name, value) in env {
        command.env(name, value);
    }
    let output =
        timed_output(&mut command).context("start node; the worker checks need Node.js on PATH")?;
    let tap = String::from_utf8(output.stdout)?;
    ensure!(
        output.status.success(),
        "the {prefix} node tests failed:\n{tap}"
    );
    Ok(tap)
}

/// Fails unless `tap` reports `passed` tests passed and none failed, so a
/// renamed or skipped node test cannot pass the gate unseen.
fn assert_tap(tap: &str, passed: usize) {
    assert!(
        tap.lines().any(|line| line == format!("# pass {passed}"))
            && tap.lines().any(|line| line == "# fail 0"),
        "{passed} node tests pass:\n{tap}"
    );
}

#[test]
fn worker_claude_hello_relays_a_recorded_session_as_hello_events_and_report() -> Result<()> {
    let stage = staged()?;
    let lines = stage.path().join("worker-stdout.jsonl");
    let tap = node_tests(
        stage.path(),
        "test/hello.test.mjs",
        "hello",
        &[("WORKER_CLAUDE_LINES", &lines)],
    )?;
    assert_tap(&tap, 24);

    // The hub's own closed parser reads every line the worker wrote.
    let messages = fs::read_to_string(&lines)?
        .lines()
        .map(WorkerToHub::parse)
        .collect::<Result<Vec<_>, _>>()?;
    let recorded = fs::read_to_string(claude_p_fixtures()?.join("c4-json-schema.jsonl"))?
        .lines()
        .count();
    assert_eq!(
        messages.len(),
        recorded + 2,
        "hello, one event per line, report"
    );
    let Some(WorkerToHub::Hello(hello)) = messages.first() else {
        bail!("the first line is not hello: {messages:?}");
    };
    assert_eq!(hello.protocol, "1.0");
    assert_eq!(hello.auth_source, AuthSource::Subscription);
    assert_eq!(hello.cache_ttl, CacheTtl::OneHour);
    assert_eq!(hello.model_applied, "claude-haiku-5-5");
    assert_eq!(hello.effort_applied, "low");
    assert_eq!(hello.cli_version, "2.1.355");
    assert_eq!(hello.sdk_version.as_deref(), Some(SDK_VERSION));
    assert!(
        messages[1..=recorded]
            .iter()
            .all(|message| matches!(message, WorkerToHub::Event(_))),
        "{messages:?}"
    );
    let Some(WorkerToHub::Report(report)) = messages.last() else {
        bail!("the last line is not the report: {messages:?}");
    };
    assert_eq!(report.report.verdict, Verdict::Pass);
    assert_eq!(report.report.criteria.len(), 1);
    assert_eq!(report.report.changed_paths.len(), 1);
    Ok(())
}

#[test]
fn worker_claude_isolation_passes_no_settings_source_memory_or_sandbox() -> Result<()> {
    let stage = staged()?;
    let tap = node_tests(stage.path(), "test/hello.test.mjs", "isolation", &[])?;
    assert_tap(&tap, 3);
    Ok(())
}

/// Parses each line of `path` with the hub's own closed parser.
///
/// # Errors
///
/// Returns an error when the file cannot be read or a line is not a
/// worker message.
fn worker_lines(path: &Path) -> Result<Vec<WorkerToHub>> {
    Ok(fs::read_to_string(path)?
        .lines()
        .map(WorkerToHub::parse)
        .collect::<Result<Vec<_>, _>>()?)
}

#[test]
fn worker_claude_judge_sends_guard_judge_and_obeys_the_hub_or_its_timeout() -> Result<()> {
    let stage = staged()?;
    let lines = stage.path().join("worker-stdout.jsonl");
    let tap = node_tests(
        stage.path(),
        "test/judge.test.mjs",
        "judge",
        &[("WORKER_CLAUDE_LINES", &lines)],
    )?;
    assert_tap(&tap, 9);

    // The canUseTool test's session: three crossing calls, one tier 0 call.
    let messages = worker_lines(&lines)?;
    let judged: Vec<_> = messages
        .iter()
        .filter_map(|message| {
            if let WorkerToHub::GuardJudge(judge) = message {
                Some(judge)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(
        judged
            .iter()
            .map(|judge| (judge.class.as_str(), judge.target_class.as_str()))
            .collect::<Vec<_>>(),
        [
            ("git.publish", "registry"),
            ("git.publish", "git_remote"),
            ("git.write", "git_local"),
        ]
    );
    assert!(
        judged
            .iter()
            .all(|judge| judge.run.as_str() == "RUN-00000042" && judge.tool == "Bash"),
        "{judged:?}"
    );
    assert!(
        matches!(messages.last(), Some(WorkerToHub::Report(_))),
        "{messages:?}"
    );
    Ok(())
}

#[test]
fn worker_claude_steer_queues_steering_interrupts_and_forwards_eawf_tools() -> Result<()> {
    let stage = staged()?;
    let lines = stage.path().join("worker-stdout.jsonl");
    let tap = node_tests(
        stage.path(),
        "test/judge.test.mjs",
        "steer",
        &[("WORKER_CLAUDE_LINES", &lines)],
    )?;
    assert_tap(&tap, 17);

    let messages = worker_lines(&lines)?;
    let calls: Vec<_> = messages
        .iter()
        .filter_map(|message| {
            if let WorkerToHub::ToolCall(call) = message {
                Some(call)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(calls.len(), 1, "one eawf tool call, one tool.call line");
    assert_eq!(calls[0].operation, "egress.request");
    assert_eq!(
        Value::Object(calls[0].params.clone()),
        json!({ "host": "docs.rs", "port": 443, "purpose": "read the docs" })
    );
    assert!(
        matches!(messages.last(), Some(WorkerToHub::Report(_))),
        "{messages:?}"
    );
    Ok(())
}

/// The `class` values of `guard` that are not row ids of `rules`: `guard`
/// is the TypeScript source of the worker's guard, whose every class is a
/// `class: "<id>"` literal, and `rules` is the source of the shared rule
/// table, whose every row is a `row("<id>", ...)` call. Sorted.
fn foreign_classes(guard: &str, rules: &str) -> Result<Vec<String>> {
    let ids: Vec<&str> = Regex::new(r#"row\(\s*"([^"]+)""#)?
        .captures_iter(rules)
        .filter_map(|row| row.get(1).map(|id| id.as_str()))
        .collect();
    let mut foreign: Vec<String> = Regex::new(r#"\bclass: "([^"]+)""#)?
        .captures_iter(guard)
        .filter_map(|class| class.get(1).map(|id| id.as_str()))
        .filter(|class| !ids.contains(class))
        .map(str::to_owned)
        .collect();
    foreign.sort();
    foreign.dedup();
    Ok(foreign)
}

#[test]
fn worker_claude_guard_classes_are_rule_table_ids() -> Result<()> {
    let root = workspace_root()?;
    let guard = fs::read_to_string(root.join("worker/claude/src/guard.ts"))?;
    let rules = fs::read_to_string(root.join("crates/eawf-hook/src/rules.rs"))?;
    assert!(
        Regex::new(r#"row\(\s*""#)?.find_iter(&rules).count() >= 28,
        "the rule table's rows are found"
    );
    assert!(
        guard.contains(r#"class: "git.write""#),
        "the guard's classes are found"
    );
    assert_eq!(foreign_classes(&guard, &rules)?, Vec::<String>::new());
    Ok(())
}

#[test]
fn worker_claude_guard_classes_flag_a_class_outside_the_table() -> Result<()> {
    let rules = r#"Self::GitWrite => row("git.write", Rule, WORKER, None),
        Self::FsOutsideWritable => row(
            "fs.outside_writable","#;
    let guard = r#"return { class: "git.write", target_class: "git_local" };
    return { class: "fs.outside_writable", target_class: "outside" };
    return { class: "egress.web", target_class: "web" };"#;
    assert_eq!(foreign_classes(guard, rules)?, ["egress.web"]);
    Ok(())
}
