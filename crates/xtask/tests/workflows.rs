//! The CI workflows against the lanes they implement: the fast lane of
//! `ci.yaml`, the gate lane of `gate.yaml` and the just recipes both call.
//!
//! The workflows are parsed as YAML. The step scripts that decide what runs
//! are extracted and run with bash, as the runner's `shell: bash` runs them,
//! on fixture repositories with stand-ins for gh and just on PATH. They run
//! on Linux only: the jobs run on Ubuntu, and the scripts use GNU bash and
//! tools that macOS and Windows lack.

#[cfg(target_os = "linux")]
mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use regex::Regex;
use saphyr::{LoadableYamlNode, YamlOwned};

#[cfg(target_os = "linux")]
use anyhow::ensure;
#[cfg(target_os = "linux")]
use common::TempRepo;
#[cfg(target_os = "linux")]
use std::process::Command;

/// The pull request events the fast lane runs on.
const PR_TYPES: [&str; 4] = ["opened", "synchronize", "reopened", "ready_for_review"];

/// The condition of every test job of the fast lane.
const CODE_CHANGED: &str = "needs.changes.outputs.code == 'true'";

/// The condition of every gate job.
const GATE_DUE: &str = "needs.plan.outputs.run == 'true' && needs.plan.outputs.reuse != 'true'";

/// The gate jobs and the hosted image each runs on.
const GATE_JOBS: [(&str, &str); 3] = [
    ("gate-linux", "ubuntu-24.04"),
    ("gate-macos", "macos-15"),
    ("gate-windows", "windows-2025"),
];

fn workspace_root() -> Result<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")
}

/// The parsed workflow `.github/workflows/<name>`.
fn workflow(name: &str) -> Result<YamlOwned> {
    let path = workspace_root()?.join(".github/workflows").join(name);
    let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    YamlOwned::load_from_str(&text)?
        .into_iter()
        .next()
        .with_context(|| format!("{name} holds a YAML document"))
}

/// The file name of every workflow, sorted.
fn workflow_names() -> Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(workspace_root()?.join(".github/workflows"))? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name.ends_with(".yaml") || name.ends_with(".yml") {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// The jobs of `workflow` in document order, by name.
fn jobs(workflow: &YamlOwned) -> Result<Vec<(&str, &YamlOwned)>> {
    let mapping = workflow
        .as_mapping_get("jobs")
        .and_then(YamlOwned::as_mapping)
        .context("the workflow has a jobs mapping")?;
    mapping
        .iter()
        .map(|(name, job)| Ok((name.as_str().context("a job name is a string")?, job)))
        .collect()
}

fn job<'a>(workflow: &'a YamlOwned, name: &str) -> Result<&'a YamlOwned> {
    workflow
        .as_mapping_get("jobs")
        .and_then(|jobs| jobs.as_mapping_get(name))
        .with_context(|| format!("the workflow has job {name}"))
}

/// The string at `key` of the mapping `node`.
fn text<'a>(node: &'a YamlOwned, key: &str) -> Option<&'a str> {
    node.as_mapping_get(key).and_then(YamlOwned::as_str)
}

/// The jobs a job needs: `needs` is a string or a list.
fn needs(job: &YamlOwned) -> Vec<&str> {
    match job.as_mapping_get("needs") {
        Some(node) => node.as_str().map_or_else(
            || {
                node.as_sequence()
                    .map(|list| list.iter().filter_map(YamlOwned::as_str).collect())
                    .unwrap_or_default()
            },
            |name| vec![name],
        ),
        None => Vec::new(),
    }
}

fn steps(job: &YamlOwned) -> Result<&[YamlOwned]> {
    job.as_mapping_get("steps")
        .and_then(YamlOwned::as_sequence)
        .map(Vec::as_slice)
        .context("the job has a steps list")
}

/// The step of `job` whose name or id is `key`.
fn step<'a>(job: &'a YamlOwned, key: &str) -> Result<&'a YamlOwned> {
    steps(job)?
        .iter()
        .find(|step| text(step, "name") == Some(key) || text(step, "id") == Some(key))
        .with_context(|| format!("the job has a step named {key}"))
}

/// The position of the step of `job` whose name or id is `key`.
fn step_index(job: &YamlOwned, key: &str) -> Result<usize> {
    steps(job)?
        .iter()
        .position(|step| text(step, "name") == Some(key) || text(step, "id") == Some(key))
        .with_context(|| format!("the job has a step named {key}"))
}

/// The `run:` scripts of every step of `job`.
fn scripts(job: &YamlOwned) -> Result<Vec<&str>> {
    Ok(steps(job)?
        .iter()
        .filter_map(|step| text(step, "run"))
        .collect())
}

/// The steps of `job` that use the action `name`, at any pinned version.
fn uses<'a>(job: &'a YamlOwned, name: &str) -> Result<Vec<&'a YamlOwned>> {
    let prefix = format!("{name}@");
    Ok(steps(job)?
        .iter()
        .filter(|step| text(step, "uses").is_some_and(|action| action.starts_with(&prefix)))
        .collect())
}

/// Every string in `node`, mapping keys included.
fn strings<'a>(node: &'a YamlOwned, out: &mut Vec<&'a str>) {
    if let Some(value) = node.as_str() {
        out.push(value);
    } else if let Some(list) = node.as_sequence() {
        for item in list {
            strings(item, out);
        }
    } else if let Some(mapping) = node.as_mapping() {
        for (key, value) in mapping {
            strings(key, out);
            strings(value, out);
        }
    }
}

/// A script line that runs cargo directly instead of through a recipe.
fn cargo_call() -> Result<Regex> {
    Ok(Regex::new(r"(?m)(^|[\s;&|(`])cargo(\s|$)")?)
}

/// One recipe of the justfile.
#[derive(Debug, Default)]
struct Recipe {
    dependencies: Vec<String>,
    body: Vec<String>,
}

/// The recipes of the justfile, by name.
fn recipes() -> Result<BTreeMap<String, Recipe>> {
    let text = fs::read_to_string(workspace_root()?.join("justfile"))?;
    let mut recipes = BTreeMap::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        if let Some(body) = line.strip_prefix("    ") {
            let name = current.as_ref().context("a body line follows a recipe")?;
            let recipe: &mut Recipe = recipes.get_mut(name).context("the recipe is recorded")?;
            recipe.body.push(body.trim().to_owned());
            continue;
        }
        current = None;
        if line.is_empty() || line.starts_with('#') || line.starts_with("set ") {
            continue;
        }
        let (head, dependencies) = line
            .split_once(':')
            .with_context(|| format!("recipe line {line:?} has a colon"))?;
        let name = head
            .split_whitespace()
            .next()
            .with_context(|| format!("recipe line {line:?} has a name"))?
            .to_owned();
        let recipe = Recipe {
            dependencies: dependencies.split_whitespace().map(str::to_owned).collect(),
            body: Vec::new(),
        };
        recipes.insert(name.clone(), recipe);
        current = Some(name);
    }
    Ok(recipes)
}

/// A step script that ran: its exit code, its standard output, what it
/// wrote to `GITHUB_OUTPUT` and `GITHUB_STEP_SUMMARY`, and the just calls
/// the stand-in recorded.
#[cfg(target_os = "linux")]
#[derive(Debug)]
struct Ran {
    code: Option<i32>,
    stderr: String,
    outputs: BTreeMap<String, String>,
    summary: String,
    just_calls: Vec<String>,
}

/// Runs the `run:` script of `step` in `cwd` as the runner's `shell: bash`
/// does, with only `env`, a scratch home and the gh and just stand-ins
/// ahead of PATH. Every variable the step's `env` declares must be in
/// `env`, so a renamed variable fails here instead of reading as empty.
#[cfg(target_os = "linux")]
fn run_step(step: &YamlOwned, cwd: &Path, env: &[(&str, &str)]) -> Result<Ran> {
    use std::os::unix::fs::PermissionsExt;

    let script = text(step, "run").context("the step has a run script")?;
    if let Some(declared) = step.as_mapping_get("env").and_then(YamlOwned::as_mapping) {
        for key in declared.keys() {
            let key = key.as_str().context("an env name is a string")?;
            ensure!(
                env.iter().any(|(name, _)| *name == key),
                "the step reads {key}, which the test does not set"
            );
        }
    }

    let scratch = tempfile::tempdir()?;
    let bin = scratch.path().join("bin");
    fs::create_dir(&bin)?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workflows");
    for tool in ["gh", "just"] {
        let target = bin.join(tool);
        fs::copy(fixtures.join(tool), &target)?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
    }
    let file = scratch.path().join("step.sh");
    fs::write(&file, script)?;
    let outputs = scratch.path().join("github-output");
    let summary = scratch.path().join("step-summary");
    let just_log = scratch.path().join("just.log");
    for path in [&outputs, &summary, &just_log] {
        fs::write(path, "")?;
    }
    let mut path = vec![bin];
    path.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));

    let output = Command::new("bash")
        .args(["--noprofile", "--norc", "-eo", "pipefail"])
        .arg(&file)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", std::env::join_paths(path)?)
        .env("HOME", scratch.path())
        .env("GIT_CONFIG_GLOBAL", scratch.path().join("no-global-config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GITHUB_OUTPUT", &outputs)
        .env("GITHUB_STEP_SUMMARY", &summary)
        .env("FAKE_JUST_LOG", &just_log)
        .envs(env.iter().copied())
        .output()
        .context("start bash")?;

    Ok(Ran {
        code: output.status.code(),
        stderr: String::from_utf8(output.stderr)?,
        outputs: fs::read_to_string(&outputs)?
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect(),
        summary: fs::read_to_string(&summary)?,
        just_calls: fs::read_to_string(&just_log)?
            .lines()
            .map(str::to_owned)
            .collect(),
    })
}

/// Writes `files` into `repo`, commits them and returns the new commit.
#[cfg(target_os = "linux")]
fn commit(repo: &TempRepo, files: &[(&str, &str)], message: &str) -> Result<String> {
    for (path, content) in files {
        let full = repo.path().join(path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(full, content)?;
    }
    repo.git(&["add", "--all"])?;
    repo.git(&["commit", "--quiet", "--message", message])?;
    Ok(repo.git(&["rev-parse", "HEAD"])?.trim().to_owned())
}

// The fast lane: ci.yaml.

#[test]
fn workflow_fast_lane_ci_runs_five_jobs_on_every_pull_request_event() -> Result<()> {
    let ci = workflow("ci.yaml")?;
    let names: Vec<&str> = jobs(&ci)?.into_iter().map(|(name, _)| name).collect();
    assert_eq!(
        names,
        ["changes", "scan", "fast-linux", "fast-windows", "ci-ok"]
    );

    let on = ci.as_mapping_get("on").context("ci.yaml has a trigger")?;
    let triggers: Vec<&str> = on
        .as_mapping()
        .context("the trigger is a mapping")?
        .keys()
        .filter_map(YamlOwned::as_str)
        .collect();
    assert_eq!(triggers, ["pull_request"]);
    let pull_request = on
        .as_mapping_get("pull_request")
        .context("the pull_request trigger")?;
    let keys: Vec<&str> = pull_request
        .as_mapping()
        .context("the pull_request trigger is a mapping")?
        .keys()
        .filter_map(YamlOwned::as_str)
        .collect();
    // Only types: a paths or branches filter would leave ci-ok expected
    // forever on a filtered-out head.
    assert_eq!(keys, ["types"]);
    let types: Vec<&str> = pull_request
        .as_mapping_get("types")
        .and_then(YamlOwned::as_sequence)
        .context("the trigger lists its types")?
        .iter()
        .filter_map(YamlOwned::as_str)
        .collect();
    assert_eq!(types, PR_TYPES);
    Ok(())
}

#[test]
fn workflow_fast_lane_linux_runs_lint_deps_and_affected_tests_through_just() -> Result<()> {
    let ci = workflow("ci.yaml")?;
    let fast = job(&ci, "fast-linux")?;
    assert_eq!(needs(fast), ["changes"]);
    assert_eq!(text(fast, "if"), Some(CODE_CHANGED));
    assert_eq!(text(fast, "runs-on"), Some("ubuntu-24.04"));
    assert_eq!(
        fast.as_mapping_get("env")
            .and_then(|env| text(env, "BASE_SHA")),
        Some("${{ github.event.pull_request.base.sha }}")
    );

    let install = uses(fast, "taiki-e/install-action")?;
    let tools = install
        .first()
        .and_then(|step| step.as_mapping_get("with"))
        .and_then(|with| text(with, "tool"))
        .context("fast-linux installs its tools")?;
    for tool in ["just", "cargo-nextest", "cargo-deny", "cargo-shear"] {
        assert!(
            tools.split(',').any(|name| name == tool),
            "{tool} in {tools}"
        );
    }
    let pre_commit = text(step(fast, "pre-commit")?, "run").context("a run script")?;
    assert!(
        pre_commit.starts_with("pipx install pre-commit"),
        "{pre_commit}"
    );

    assert_eq!(text(step(fast, "lint")?, "run"), Some("just lint"));
    assert_eq!(
        text(step(fast, "deps")?, "run"),
        Some("just deps \"$BASE_SHA\"")
    );
    let test = text(step(fast, "test")?, "run").context("a run script")?;
    for call in [
        "just affected --base \"$BASE_SHA\" --format nextest",
        "just quarantine",
        "just test $crates -E \"$filter\"",
    ] {
        assert!(test.contains(call), "the test step runs {call}");
    }
    // The lint and test steps come after the tools they call are installed.
    assert!(step_index(fast, "pre-commit")? < step_index(fast, "lint")?);
    assert!(step_index(fast, "lint")? < step_index(fast, "test")?);
    Ok(())
}

#[test]
fn workflow_fast_lane_cache_steps_are_keyed_on_the_cache_hit() -> Result<()> {
    let ci = workflow("ci.yaml")?;
    let fast = job(&ci, "fast-linux")?;
    let cache = step(fast, "cache")?;
    assert!(
        text(cache, "uses").is_some_and(|action| action.starts_with("Swatinem/rust-cache@")),
        "the cache step is the Rust cache action"
    );
    assert_eq!(
        text(step(fast, "cache: warm")?, "if"),
        Some("steps.cache.outputs.cache-hit == 'true'")
    );
    assert_eq!(
        text(step(fast, "cache: cold")?, "if"),
        Some("steps.cache.outputs.cache-hit != 'true'")
    );
    assert!(step_index(fast, "cache")? < step_index(fast, "cache: warm")?);
    assert!(step_index(fast, "cache")? < step_index(fast, "cache: cold")?);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_fast_lane_cache_steps_write_their_own_name_to_the_summary() -> Result<()> {
    let ci = workflow("ci.yaml")?;
    let fast = job(&ci, "fast-linux")?;
    let scratch = tempfile::tempdir()?;
    for name in ["cache: warm", "cache: cold"] {
        let ran = run_step(step(fast, name)?, scratch.path(), &[])?;
        assert_eq!(ran.code, Some(0), "{}", ran.stderr);
        assert_eq!(ran.summary, format!("{name}\n"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_fast_lane_test_step_passes_affected_crates_and_the_quarantine_filter() -> Result<()> {
    let ci = workflow("ci.yaml")?;
    let test = step(job(&ci, "fast-linux")?, "test")?;
    let scratch = tempfile::tempdir()?;

    let ran = run_step(
        test,
        scratch.path(),
        &[
            ("BASE_SHA", "base0"),
            ("FAKE_AFFECTED", "-p eawf-model -p xtask"),
        ],
    )?;
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert_eq!(
        ran.just_calls,
        [
            "affected [--base] [base0] [--format] [nextest]",
            "quarantine",
            "test [-p] [eawf-model] [-p] [xtask] [-E] [all()]",
        ]
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_fast_lane_test_step_skips_the_tests_when_no_crate_is_affected() -> Result<()> {
    let ci = workflow("ci.yaml")?;
    let test = step(job(&ci, "fast-linux")?, "test")?;
    let scratch = tempfile::tempdir()?;

    let ran = run_step(
        test,
        scratch.path(),
        &[("BASE_SHA", "base0"), ("FAKE_AFFECTED", "")],
    )?;
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert_eq!(
        ran.just_calls,
        ["affected [--base] [base0] [--format] [nextest]"]
    );
    assert_eq!(ran.summary, "no crate affected: tests skipped\n");
    Ok(())
}

#[test]
fn workflow_fast_lane_windows_checks_the_msvc_target_gated_only_by_changes() -> Result<()> {
    let ci = workflow("ci.yaml")?;
    let windows = job(&ci, "fast-windows")?;
    assert_eq!(needs(windows), ["changes"]);
    assert_eq!(text(windows, "if"), Some(CODE_CHANGED));
    assert_eq!(text(windows, "runs-on"), Some("windows-2025"));
    assert!(
        scripts(windows)?.contains(&"just check --target x86_64-pc-windows-msvc"),
        "fast-windows checks the MSVC target"
    );
    Ok(())
}

#[test]
fn workflow_fast_lane_no_run_script_invokes_cargo() -> Result<()> {
    let cargo = cargo_call()?;
    // The detector fires on each way a script line can start cargo, and not
    // on a tool name that only contains the word.
    for line in [
        "cargo nextest run",
        "just lint && cargo test",
        "x=$(cargo metadata)",
    ] {
        assert!(cargo.is_match(line), "{line}");
    }
    for line in ["just test-all", "taiki-e installs cargo-nextest"] {
        assert!(!cargo.is_match(line), "{line}");
    }

    let ci = workflow("ci.yaml")?;
    for (name, job) in jobs(&ci)? {
        for script in scripts(job)? {
            assert!(!cargo.is_match(script), "{name} runs cargo: {script}");
        }
    }
    Ok(())
}

// State-only pull requests: the changes, scan and ci-ok jobs of ci.yaml.

#[cfg(target_os = "linux")]
#[test]
fn workflow_state_only_changes_step_skips_the_tests_of_a_state_only_range() -> Result<()> {
    let ci = workflow("ci.yaml")?;
    let diff = step(job(&ci, "changes")?, "diff")?;
    let repo = TempRepo::init()?;
    let base = commit(
        &repo,
        &[
            ("Cargo.toml", "[workspace]\n"),
            ("crates/eawf-model/src/lib.rs", "\n"),
        ],
        "root",
    )?;
    let state = commit(&repo, &[(".ea/profile.yaml", "a: 1\n")], "state only")?;
    let mixed = commit(
        &repo,
        &[
            (".ea/profile.yaml", "a: 2\n"),
            ("crates/eawf-model/src/lib.rs", "// changed\n"),
        ],
        "state and code",
    )?;

    for (from, to, code) in [
        (&base, &state, "false"),
        (&state, &mixed, "true"),
        (&base, &mixed, "true"),
    ] {
        let ran = run_step(diff, repo.path(), &[("BASE_SHA", from), ("HEAD_SHA", to)])?;
        assert_eq!(ran.code, Some(0), "{}", ran.stderr);
        assert_eq!(
            ran.outputs.get("code").map(String::as_str),
            Some(code),
            "{from}...{to}"
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_state_only_changes_step_skips_the_tests_without_a_workspace() -> Result<()> {
    let ci = workflow("ci.yaml")?;
    let diff = step(job(&ci, "changes")?, "diff")?;
    let repo = TempRepo::init()?;
    let base = commit(&repo, &[("README.md", "root\n")], "root")?;
    let head = commit(&repo, &[("docs/guide.md", "guide\n")], "docs")?;

    let ran = run_step(
        diff,
        repo.path(),
        &[("BASE_SHA", &base), ("HEAD_SHA", &head)],
    )?;
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert_eq!(ran.outputs.get("code").map(String::as_str), Some("false"));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_state_only_ci_ok_passes_skipped_fast_jobs_and_fails_a_failed_scan() -> Result<()> {
    let ci = workflow("ci.yaml")?;
    let ok = job(&ci, "ci-ok")?;
    assert_eq!(text(ok, "if"), Some("always()"));
    assert_eq!(needs(ok), ["changes", "scan", "fast-linux", "fast-windows"]);
    let verdict = step(ok, "verdict")?;
    let scratch = tempfile::tempdir()?;

    for (scan, fast_linux, fast_windows, code) in [
        ("success", "skipped", "skipped", 0),
        ("success", "success", "success", 0),
        ("failure", "skipped", "skipped", 1),
        ("skipped", "skipped", "skipped", 1),
        ("success", "failure", "success", 1),
        ("success", "success", "cancelled", 1),
    ] {
        let ran = run_step(
            verdict,
            scratch.path(),
            &[
                ("CHANGES", "success"),
                ("SCAN", scan),
                ("FAST_LINUX", fast_linux),
                ("FAST_WINDOWS", fast_windows),
            ],
        )?;
        assert_eq!(
            ran.code,
            Some(code),
            "scan {scan}, fast-linux {fast_linux}, fast-windows {fast_windows}"
        );
    }
    Ok(())
}

#[test]
fn workflow_state_only_scan_runs_unconditionally_through_just() -> Result<()> {
    let ci = workflow("ci.yaml")?;
    let scan = job(&ci, "scan")?;
    assert!(scan.as_mapping_get("needs").is_none(), "scan has no needs");
    assert!(scan.as_mapping_get("if").is_none(), "scan has no if");

    let env = scan.as_mapping_get("env").context("scan has a job env")?;
    assert_eq!(
        text(env, "BASE_SHA"),
        Some("${{ github.event.pull_request.base.sha }}")
    );
    assert_eq!(
        text(env, "HEAD_SHA"),
        Some("${{ github.event.pull_request.head.sha }}")
    );
    let run = step(scan, "scan")?;
    assert_eq!(
        text(run, "run"),
        Some("just scan --base \"$BASE_SHA\" --head \"$HEAD_SHA\"")
    );
    assert_eq!(
        run.as_mapping_get("env")
            .and_then(|env| text(env, "EAWF_LEAK_DENY_SHA256")),
        Some("${{ secrets.LEAK_DENY_SHA256 }}")
    );
    // The scan replaces the interim identity step.
    assert!(step(scan, "identity").is_err(), "scan has no identity step");
    let checkout = uses(scan, "actions/checkout")?;
    assert_eq!(
        checkout
            .first()
            .and_then(|step| step.as_mapping_get("with"))
            .and_then(|with| with.as_mapping_get("fetch-depth"))
            .and_then(YamlOwned::as_integer),
        Some(0),
        "the scan reads the whole range"
    );
    Ok(())
}

// The gate lane: gate.yaml.

#[test]
fn workflow_gate_lane_runs_the_full_suite_on_three_hosted_images() -> Result<()> {
    let gate = workflow("gate.yaml")?;
    for (name, image) in GATE_JOBS {
        let job = job(&gate, name)?;
        assert_eq!(text(job, "runs-on"), Some(image), "{name}");
        assert_eq!(needs(job), ["plan"], "{name}");
        assert_eq!(text(job, "if"), Some(GATE_DUE), "{name}");
        let scripts = scripts(job)?;
        assert!(
            scripts.contains(&"just test-all"),
            "{name} runs just test-all"
        );
    }

    // Compared as sets, so a need added beside the gate jobs fails too.
    let suite_needs: BTreeSet<&str> = needs(job(&gate, "gate-suite")?).into_iter().collect();
    let expected: BTreeSet<&str> = std::iter::once("plan")
        .chain(GATE_JOBS.iter().map(|(name, _)| *name))
        .collect();
    assert_eq!(suite_needs, expected, "gate-suite needs");

    let cargo = cargo_call()?;
    for (name, job) in jobs(&gate)? {
        for script in scripts(job)? {
            assert!(!cargo.is_match(script), "{name} runs cargo: {script}");
        }
    }
    Ok(())
}

#[test]
fn workflow_gate_lane_names_no_self_hosted_runner() -> Result<()> {
    for name in workflow_names()? {
        let workflow = workflow(&name)?;
        for (job_name, job) in jobs(&workflow)? {
            let mut labels = Vec::new();
            for key in ["runs-on", "strategy"] {
                if let Some(node) = job.as_mapping_get(key) {
                    strings(node, &mut labels);
                }
            }
            assert!(!labels.is_empty(), "{name} {job_name} names a runner");
            assert!(
                !labels.iter().any(|label| label.contains("self-hosted")),
                "{name} {job_name} runs on a self-hosted runner"
            );
        }
    }
    Ok(())
}

#[test]
fn workflow_gate_windows_runs_hub_tests_by_name_after_the_full_suite() -> Result<()> {
    let gate = workflow("gate.yaml")?;
    let windows = job(&gate, "gate-windows")?;
    let script = text(step(windows, "hub tests")?, "run").context("the hub tests step runs")?;
    // The package set of test-all, so the step reuses its build, and a
    // filter that selects no test fails the step instead of passing empty.
    let call = Regex::new(r"^just test --workspace --no-tests=fail -E '(.+)'$")?;
    let filter = call
        .captures(script)
        .and_then(|captures| captures.get(1))
        .with_context(|| format!("the hub tests step runs the test recipe: {script}"))?
        .as_str();
    assert!(
        filter.starts_with("binary_id(eawf-cli::e2e) & ("),
        "{filter}"
    );
    let module = Regex::new(r"test\(/\^(\w+)::/\)")?;
    let modules: BTreeSet<&str> = module
        .captures_iter(filter)
        .filter_map(|captures| captures.get(1))
        .map(|name| name.as_str())
        .collect();
    assert_eq!(
        modules,
        BTreeSet::from(["hub_install_windows", "hub_start_windows"])
    );
    assert!(step_index(windows, "test")? < step_index(windows, "hub tests")?);

    // Each selected module is linked into the e2e binary and runs its
    // tests rather than ignoring them.
    let e2e = workspace_root()?.join("crates/eawf-cli/tests/e2e");
    let main = fs::read_to_string(e2e.join("main.rs"))?;
    for name in modules {
        let declaration = format!("mod {name};");
        assert!(main.lines().any(|line| line == declaration), "{name}");
        let source = fs::read_to_string(e2e.join(format!("{name}.rs")))?;
        assert!(source.contains("#[test]"), "{name} has tests");
        assert!(!source.contains("#[ignore"), "{name} ignores a test");
    }
    Ok(())
}

#[test]
fn workflow_gate_lane_linux_reports_coverage_and_uploads_the_parity_report() -> Result<()> {
    let gate = workflow("gate.yaml")?;
    let linux = job(&gate, "gate-linux")?;
    let tools = uses(linux, "taiki-e/install-action")?
        .first()
        .and_then(|step| step.as_mapping_get("with"))
        .and_then(|with| text(with, "tool"))
        .context("gate-linux installs its tools")?;
    assert!(
        tools.split(',').any(|name| name == "cargo-llvm-cov"),
        "{tools}"
    );
    assert_eq!(text(step(linux, "coverage")?, "run"), Some("just coverage"));
    assert!(step_index(linux, "test")? < step_index(linux, "coverage")?);
    assert!(step_index(linux, "coverage")? < step_index(linux, "coverage summary")?);

    let uploaded: BTreeSet<&str> = uses(linux, "actions/upload-artifact")?
        .into_iter()
        .filter_map(|step| {
            step.as_mapping_get("with")
                .and_then(|with| text(with, "path"))
        })
        .collect();
    assert_eq!(
        uploaded,
        BTreeSet::from(["target/lcov.info", "target/parity/report.json"])
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_gate_lane_coverage_summary_prints_one_row_per_crate() -> Result<()> {
    let gate = workflow("gate.yaml")?;
    let summary = step(job(&gate, "gate-linux")?, "coverage summary")?;
    let scratch = tempfile::tempdir()?;
    let root = scratch.path().display();
    // Two files of one crate, a crate with no instrumented line and a file
    // outside crates/, as cargo llvm-cov writes them: absolute SF paths.
    let lcov = [
        ("crates/eawf-model/src/lib.rs", 12, 9),
        ("crates/eawf-model/src/ids.rs", 9, 5),
        ("crates/xtask/src/main.rs", 0, 0),
        ("build/generated.rs", 4, 4),
    ]
    .iter()
    .map(|(path, found, hit)| {
        format!("SF:{root}/{path}\nDA:1,1\nLF:{found}\nLH:{hit}\nend_of_record\n")
    })
    .collect::<String>();
    fs::create_dir(scratch.path().join("target"))?;
    fs::write(scratch.path().join("target/lcov.info"), lcov)?;

    let ran = run_step(summary, scratch.path(), &[])?;
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert_eq!(
        ran.summary,
        "## Line coverage per crate\n\n\
         | Crate | Lines | Covered | Percent |\n\
         | --- | --- | --- | --- |\n\
         | eawf-model | 21 | 14 | 66.7% |\n\
         | other | 4 | 4 | 100.0% |\n\
         | xtask | 0 | 0 | n/a |\n"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_gate_lane_suite_fails_unless_all_three_succeeded() -> Result<()> {
    let gate = workflow("gate.yaml")?;
    let aggregate = step(job(&gate, "gate-suite")?, "aggregate")?;
    let scratch = tempfile::tempdir()?;

    for (linux, macos, windows, code) in [
        ("success", "success", "success", 0),
        ("success", "success", "failure", 1),
        ("success", "skipped", "success", 1),
        ("cancelled", "success", "success", 1),
    ] {
        let ran = run_step(
            aggregate,
            scratch.path(),
            &[("LINUX", linux), ("MACOS", macos), ("WINDOWS", windows)],
        )?;
        assert_eq!(
            ran.code,
            Some(code),
            "linux {linux}, macos {macos}, windows {windows}"
        );
    }
    Ok(())
}

#[test]
fn workflow_gate_lane_keeps_the_dist_build_and_dist_jobs() -> Result<()> {
    let gate = workflow("gate.yaml")?;
    let build = job(&gate, "dist-build")?;
    assert_eq!(needs(build), ["plan"]);
    let targets: Vec<&str> = build
        .as_mapping_get("strategy")
        .and_then(|strategy| strategy.as_mapping_get("matrix"))
        .and_then(|matrix| matrix.as_mapping_get("include"))
        .and_then(YamlOwned::as_sequence)
        .context("dist-build has a target matrix")?
        .iter()
        .filter_map(|row| text(row, "target"))
        .collect();
    assert_eq!(
        targets,
        [
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-gnu",
            "aarch64-apple-darwin",
            "x86_64-pc-windows-msvc",
        ]
    );
    assert!(scripts(build)?.contains(&"just build-release \"$TARGET\""));
    assert_eq!(needs(job(&gate, "dist")?), ["plan", "dist-build"]);
    assert!(needs(job(&gate, "gate-ok")?).contains(&"dist"));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_gate_lane_gate_ok_fails_without_a_dist_success() -> Result<()> {
    let gate = workflow("gate.yaml")?;
    let verdict = step(job(&gate, "gate-ok")?, "verdict")?;
    let scratch = tempfile::tempdir()?;

    for (suite, dist, own, code) in [
        ("success", "success", "true", 0),
        ("success", "failure", "true", 1),
        ("success", "skipped", "true", 1),
        ("failure", "success", "true", 1),
        ("success", "skipped", "false", 1),
    ] {
        let ran = run_step(
            verdict,
            scratch.path(),
            &[
                ("PLAN", "success"),
                ("SUITE", suite),
                ("DIST", dist),
                ("SHA", "abc123"),
                ("RUN", "true"),
                ("REUSE", "false"),
                ("HAS_WORKSPACE", "true"),
                ("OWN", own),
                ("DRAFT", "false"),
            ],
        )?;
        assert_eq!(
            ran.code,
            Some(code),
            "suite {suite}, dist {dist}, own {own}"
        );
    }
    Ok(())
}

// The plan job of gate.yaml against the event table of the PR, CI and
// release spec.

/// One gate.yaml event as the plan step sees it.
#[cfg(target_os = "linux")]
struct PlanEvent<'a> {
    event: &'a str,
    action: &'a str,
    draft: &'a str,
    /// Whether the pull request carries the label `gate`, as the
    /// `contains()` expression renders it.
    labelled: &'a str,
    base: &'a str,
    head: &'a str,
    /// The commits the gh stand-in reports a gate-suite success for.
    gated: &'a [&'a str],
}

/// Runs the plan step of gate.yaml in `repo` for `event`.
///
/// # Returns
///
/// The outputs the step wrote.
#[cfg(target_os = "linux")]
fn plan(repo: &TempRepo, event: &PlanEvent<'_>) -> Result<BTreeMap<String, String>> {
    let gate = workflow("gate.yaml")?;
    let step = step(job(&gate, "plan")?, "plan")?;
    let gated = event.gated.join(" ");
    let ran = run_step(
        step,
        repo.path(),
        &[
            ("GH_TOKEN", "fixture-token"),
            ("GITHUB_REPOSITORY", "fixture/eawf"),
            ("EVENT", event.event),
            ("ACTION", event.action),
            ("LABEL", ""),
            ("DRAFT", event.draft),
            ("LABELLED", event.labelled),
            ("HEAD_REPO", "fixture/eawf"),
            ("HEAD_SHA", event.head),
            ("BASE_SHA", event.base),
            ("FAKE_GH_GATED", &gated),
        ],
    )?;
    ensure!(ran.code == Some(0), "plan failed: {}", ran.stderr);
    Ok(ran.outputs)
}

/// A repository with a workspace and the committed jail path list: a root
/// commit, a docs change, a state-only commit and a jail change, in order.
#[cfg(target_os = "linux")]
struct PlanRepo {
    repo: TempRepo,
    root: String,
    docs: String,
    state: String,
    jail: String,
}

#[cfg(target_os = "linux")]
impl PlanRepo {
    fn new() -> Result<Self> {
        let jail_paths = fs::read_to_string(workspace_root()?.join(".github/jail-paths.txt"))?;
        let repo = TempRepo::init()?;
        let root = commit(
            &repo,
            &[
                ("Cargo.toml", "[workspace]\n"),
                (".github/jail-paths.txt", &jail_paths),
                ("crates/eawf-jail/src/lib.rs", "\n"),
                ("docs/guide.md", "guide\n"),
            ],
            "root",
        )?;
        let docs = commit(&repo, &[("docs/guide.md", "guide, revised\n")], "docs")?;
        let state = commit(&repo, &[(".ea/profile.yaml", "a: 1\n")], "state only")?;
        let jail = commit(
            &repo,
            &[("crates/eawf-jail/src/lib.rs", "// changed\n")],
            "jail",
        )?;
        Ok(Self {
            repo,
            root,
            docs,
            state,
            jail,
        })
    }
}

#[cfg(target_os = "linux")]
fn output<'a>(outputs: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    outputs.get(key).map(String::as_str)
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_gate_plan_runs_the_gate_on_ready_for_review() -> Result<()> {
    let fixture = PlanRepo::new()?;
    let outputs = plan(
        &fixture.repo,
        &PlanEvent {
            event: "pull_request",
            action: "ready_for_review",
            draft: "false",
            labelled: "false",
            base: &fixture.state,
            head: &fixture.jail,
            gated: &[],
        },
    )?;
    assert_eq!(output(&outputs, "run"), Some("true"));
    assert_eq!(output(&outputs, "reuse"), Some("false"));
    assert_eq!(output(&outputs, "sha"), Some(fixture.jail.as_str()));
    assert_eq!(output(&outputs, "has_workspace"), Some("true"));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_gate_plan_skips_synchronize_of_a_ready_code_head() -> Result<()> {
    let fixture = PlanRepo::new()?;
    let outputs = plan(
        &fixture.repo,
        &PlanEvent {
            event: "pull_request",
            action: "synchronize",
            draft: "false",
            labelled: "false",
            base: &fixture.root,
            head: &fixture.docs,
            gated: &[],
        },
    )?;
    assert_eq!(output(&outputs, "run"), Some("false"));
    assert_eq!(output(&outputs, "reuse"), Some("false"));
    assert_eq!(output(&outputs, "sha"), Some(fixture.docs.as_str()));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_gate_regates_labelled_push_of_a_ready_pull_request_only() -> Result<()> {
    // A push to a branch without a pull request starts no gate run at all:
    // the push trigger names only the integration branches.
    let gate = workflow("gate.yaml")?;
    let on = gate
        .as_mapping_get("on")
        .context("gate.yaml has a trigger")?;
    fn keys(node: &YamlOwned) -> Result<Vec<&str>> {
        Ok(node
            .as_mapping()
            .context("a trigger is a mapping")?
            .keys()
            .filter_map(YamlOwned::as_str)
            .collect())
    }
    fn list<'a>(node: &'a YamlOwned, key: &str) -> Result<Vec<&'a str>> {
        Ok(node
            .as_mapping_get(key)
            .and_then(YamlOwned::as_sequence)
            .with_context(|| format!("the trigger lists its {key}"))?
            .iter()
            .filter_map(YamlOwned::as_str)
            .collect())
    }
    assert_eq!(keys(on)?, ["pull_request", "push"]);
    let push = on.as_mapping_get("push").context("the push trigger")?;
    assert_eq!(keys(push)?, ["branches"]);
    assert_eq!(list(push, "branches")?, ["dev", "main"]);
    let pull_request = on
        .as_mapping_get("pull_request")
        .context("the pull_request trigger")?;
    assert_eq!(
        list(pull_request, "types")?,
        ["ready_for_review", "synchronize", "labeled"]
    );

    let fixture = PlanRepo::new()?;
    for (draft, labelled, run) in [
        ("false", "true", "true"),
        ("true", "true", "false"),
        ("false", "false", "false"),
    ] {
        let outputs = plan(
            &fixture.repo,
            &PlanEvent {
                event: "pull_request",
                action: "synchronize",
                draft,
                labelled,
                base: &fixture.root,
                head: &fixture.docs,
                gated: &[],
            },
        )?;
        let row = format!("draft {draft}, labelled {labelled}");
        assert_eq!(output(&outputs, "run"), Some(run), "{row}");
        assert_eq!(output(&outputs, "reuse"), Some("false"), "{row}");
        assert_eq!(
            output(&outputs, "sha"),
            Some(fixture.docs.as_str()),
            "{row}"
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_gate_plan_reuses_the_gated_ancestor_of_a_state_only_head() -> Result<()> {
    let fixture = PlanRepo::new()?;
    let outputs = plan(
        &fixture.repo,
        &PlanEvent {
            event: "pull_request",
            action: "synchronize",
            draft: "false",
            labelled: "false",
            base: &fixture.root,
            head: &fixture.state,
            gated: &[fixture.docs.as_str()],
        },
    )?;
    assert_eq!(output(&outputs, "sha"), Some(fixture.docs.as_str()));
    assert_eq!(output(&outputs, "reuse"), Some("true"));
    assert_eq!(output(&outputs, "run"), Some("false"));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_gate_plan_reuses_a_pushed_gated_commit() -> Result<()> {
    let fixture = PlanRepo::new()?;
    let outputs = plan(
        &fixture.repo,
        &PlanEvent {
            event: "push",
            action: "",
            draft: "",
            labelled: "false",
            base: &fixture.root,
            head: &fixture.docs,
            gated: &[fixture.docs.as_str()],
        },
    )?;
    assert_eq!(output(&outputs, "sha"), Some(fixture.docs.as_str()));
    assert_eq!(output(&outputs, "reuse"), Some("true"));
    assert_eq!(output(&outputs, "run"), Some("true"));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_gate_plan_reports_no_workspace_without_a_root_cargo_toml() -> Result<()> {
    let repo = TempRepo::init()?;
    let root = commit(&repo, &[("README.md", "root\n")], "root")?;
    let outputs = plan(
        &repo,
        &PlanEvent {
            event: "push",
            action: "",
            draft: "",
            labelled: "false",
            base: "0000000000000000000000000000000000000000",
            head: &root,
            gated: &[],
        },
    )?;
    assert_eq!(output(&outputs, "has_workspace"), Some("false"));
    assert_eq!(output(&outputs, "run"), Some("false"));
    assert_eq!(output(&outputs, "sha"), Some(root.as_str()));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_gate_plan_makes_the_jail_due_only_for_a_jail_path() -> Result<()> {
    let fixture = PlanRepo::new()?;
    for (base, head, jail) in [
        (&fixture.state, &fixture.jail, "true"),
        (&fixture.root, &fixture.docs, "false"),
        (&fixture.root, &fixture.state, "false"),
    ] {
        let outputs = plan(
            &fixture.repo,
            &PlanEvent {
                event: "pull_request",
                action: "ready_for_review",
                draft: "false",
                labelled: "false",
                base,
                head,
                gated: &[],
            },
        )?;
        assert_eq!(output(&outputs, "jail"), Some(jail), "{base}...{head}");
    }
    Ok(())
}

// The just recipes the workflows call.

#[test]
fn workflow_recipes_justfile_defines_every_pinned_recipe() -> Result<()> {
    let recipes = recipes()?;
    for name in [
        "test",
        "test-all",
        "fmt-check",
        "clippy",
        "deny",
        "shear",
        "lint",
        "check",
        "build-release",
        "metadata",
        "affected",
        "quarantine",
        "scan",
        "deps",
        "coverage",
    ] {
        assert!(recipes.contains_key(name), "the justfile defines {name}");
    }
    let lint = recipes.get("lint").context("the lint recipe")?;
    assert_eq!(lint.dependencies, ["fmt-check", "clippy", "deny", "shear"]);
    Ok(())
}

#[test]
fn workflow_recipes_lane_recipes_are_thin_locked_cargo_calls() -> Result<()> {
    let recipes = recipes()?;
    let body = |name: &str| -> Result<&[String]> {
        Ok(recipes
            .get(name)
            .with_context(|| format!("the {name} recipe"))?
            .body
            .as_slice())
    };
    assert_eq!(body("test")?, ["cargo nextest run --locked \"$@\""]);
    assert_eq!(body("affected")?, ["cargo xtask affected \"$@\""]);
    assert_eq!(body("quarantine")?, ["cargo xtask quarantine --filter"]);
    assert_eq!(body("scan")?, ["cargo xtask scan \"$@\""]);
    assert_eq!(body("deps")?, ["cargo xtask deps --base \"$1\""]);

    // The xtask recipes get --locked from the cargo alias.
    let config: toml::Table = toml::from_str(&fs::read_to_string(
        workspace_root()?.join(".cargo/config.toml"),
    )?)?;
    let alias = config
        .get("alias")
        .and_then(|alias| alias.get("xtask"))
        .and_then(toml::Value::as_str)
        .context("the cargo xtask alias")?;
    assert!(
        alias.split_whitespace().any(|word| word == "--locked"),
        "{alias}"
    );

    // One locked run that writes the file the gate-linux upload and
    // coverage summary steps read.
    assert_eq!(
        body("coverage")?,
        ["cargo llvm-cov nextest --workspace --locked --lcov --output-path target/lcov.info"]
    );
    Ok(())
}

#[test]
fn workflow_recipes_no_workflow_names_an_eawf_state_verb() -> Result<()> {
    let verb = Regex::new(r"\beawf\s+(release|milestone|batch|ship)\b")?;
    assert!(verb.is_match("run: eawf ship check"));
    assert!(!verb.is_match("just release-facts \"$SHA\""));

    for name in workflow_names()? {
        let workflow = workflow(&name)?;
        let mut values = Vec::new();
        strings(&workflow, &mut values);
        for value in values {
            assert!(
                !verb.is_match(value),
                "{name} names an eawf state verb: {value}"
            );
        }
    }
    Ok(())
}

#[test]
fn workflow_recipes_only_the_changes_and_plan_jobs_read_the_state_folder() -> Result<()> {
    let mut readers = BTreeSet::new();
    for name in workflow_names()? {
        let workflow = workflow(&name)?;
        let mapping = workflow.as_mapping().context("a workflow is a mapping")?;
        for (key, value) in mapping {
            if key.as_str() == Some("jobs") {
                continue;
            }
            let mut values = Vec::new();
            strings(value, &mut values);
            assert!(
                !values.iter().any(|value| value.contains(".ea/")),
                "{name} reads .ea/ outside its jobs"
            );
        }
        for (job_name, job) in jobs(&workflow)? {
            let mut values = Vec::new();
            strings(job, &mut values);
            if values.iter().any(|value| value.contains(".ea/")) {
                readers.insert(format!("{name} {job_name}"));
            }
        }
    }
    assert_eq!(
        readers,
        BTreeSet::from(["ci.yaml changes".to_owned(), "gate.yaml plan".to_owned()])
    );
    Ok(())
}

#[test]
fn workflow_recipes_every_nightly_job_name_starts_nightly() -> Result<()> {
    let nightly = workflow("nightly.yaml")?;
    let names: Vec<&str> = jobs(&nightly)?.into_iter().map(|(name, _)| name).collect();
    assert!(!names.is_empty(), "nightly.yaml has jobs");
    for name in names {
        assert!(name.starts_with("nightly-"), "{name}");
    }
    Ok(())
}
