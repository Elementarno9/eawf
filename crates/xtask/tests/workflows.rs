//! The CI workflows against the lanes they implement: the fast lane of
//! `ci.yaml`, the gate lane of `gate.yaml` and the just recipes both call;
//! and the wait for npm in the publish-npm and smoke jobs of `release.yaml`.
//!
//! The workflows are parsed as YAML. The step scripts that decide what runs
//! are extracted and run with bash, as the runner's `shell: bash` runs them,
//! on fixture repositories with stand-ins for gh and just on PATH. They run
//! on Linux only: the jobs run on Ubuntu, and the scripts use GNU bash and
//! tools that macOS and Windows lack. The steps that wait for npm run on
//! every Unix host.

#[cfg(target_os = "linux")]
mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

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

/// The gate job that runs the Windows jail rows when the jail paths changed.
const JAIL_JOB: &str = "windows-jail";

/// The gate job that runs the same rows from the x86_64 build under
/// emulation, for information only.
const EMULATED_JOB: &str = "windows-jail-x86_64";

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
    let expected: BTreeSet<&str> = ["plan", JAIL_JOB]
        .into_iter()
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
            &[
                ("LINUX", linux),
                ("MACOS", macos),
                ("WINDOWS", windows),
                ("JAIL", "skipped"),
                ("JAIL_DUE", "false"),
            ],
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
    assert_eq!(needs(build), ["plan", "worker-bundle"]);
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

#[test]
fn workflow_dist_build_ships_a_static_relay_on_linux() -> Result<()> {
    let gate = workflow("gate.yaml")?;
    let build = job(&gate, "dist-build")?;
    let target = step(build, "relay target")?;
    assert_eq!(text(target, "if"), Some("runner.os == 'Linux'"));
    assert_eq!(
        text(target, "run"),
        Some("rustup target add \"${TARGET%-gnu}-musl\"")
    );
    let check = step(build, "static relay")?;
    assert_eq!(text(check, "if"), Some("runner.os == 'Linux'"));
    assert!(!continues_on_error(check) && !continues_on_error(build));
    let order = [
        "toolchain",
        "relay target",
        "build",
        "binaries",
        "static relay",
    ]
    .iter()
    .map(|key| step_index(build, key))
    .collect::<Result<Vec<_>>>()?;
    assert!(order.is_sorted(), "{order:?}");
    let upload = steps(build)?
        .iter()
        .position(|step| {
            text(step, "uses").is_some_and(|uses| uses.starts_with("actions/upload-artifact@"))
        })
        .context("dist-build uploads the binaries")?;
    assert!(step_index(build, "static relay")? < upload);

    // The relay is named only in a branch for the Linux gnu targets.
    let recipes = recipes()?;
    let recipe = |name: &str| recipes.get(name).with_context(|| format!("recipe {name}"));
    assert_eq!(
        recipe("build-release")?.dependencies,
        ["(build-eawf-jail-relay", "target)"]
    );
    for name in ["build-eawf-jail-relay", "dist-binaries"] {
        let lines: Vec<&String> = recipe(name)?
            .body
            .iter()
            .filter(|line| line.contains("eawf-jail-relay"))
            .collect();
        assert_eq!(lines.len(), 1, "{name}: {lines:?}");
        assert!(
            lines[0].starts_with("case \"$1\" in *-linux-gnu) ")
                && lines[0].ends_with(" ;; esac")
                && lines[0].contains("${1%-gnu}-musl"),
            "{name}: {lines:?}"
        );
    }
    Ok(())
}

/// The one step of `job` that uses `action` on the artifact `name`.
fn artifact_step<'a>(job: &'a YamlOwned, action: &str, name: &str) -> Result<&'a YamlOwned> {
    let mut found = uses(job, action)?.into_iter().filter(|step| {
        step.as_mapping_get("with")
            .and_then(|with| text(with, "name"))
            == Some(name)
    });
    let step = found
        .next()
        .with_context(|| format!("a {action} step for {name}"))?;
    anyhow::ensure!(found.next().is_none(), "{action} takes {name} twice");
    Ok(step)
}

#[test]
fn workflow_dist_build_packs_the_worker_bundle_one_job_built() -> Result<()> {
    const ARTIFACT: &str = "worker-bundle-${{ needs.plan.outputs.sha }}";
    let gate = workflow("gate.yaml")?;
    let bundle = job(&gate, "worker-bundle")?;
    let build = job(&gate, "dist-build")?;
    assert_eq!(needs(bundle), ["plan"]);
    assert_eq!(text(bundle, "if"), text(build, "if"));
    let permissions = bundle
        .as_mapping_get("permissions")
        .and_then(YamlOwned::as_mapping)
        .context("worker-bundle limits its permissions")?;
    assert_eq!(permissions.len(), 1);
    assert_eq!(
        bundle
            .as_mapping_get("permissions")
            .and_then(|scopes| text(scopes, "contents")),
        Some("read")
    );
    let node = uses(bundle, "actions/setup-node")?;
    let version = node
        .first()
        .and_then(|step| step.as_mapping_get("with"))
        .and_then(|with| text(with, "node-version"));
    assert_eq!(version, Some(worker_node_floor()?.as_str()));
    assert!(scripts(bundle)?.contains(&"just worker-build"));

    let upload = artifact_step(bundle, "actions/upload-artifact", ARTIFACT)?;
    let download = artifact_step(build, "actions/download-artifact", ARTIFACT)?;
    for step in [upload, download] {
        let path = step
            .as_mapping_get("with")
            .and_then(|with| text(with, "path"));
        assert_eq!(path, Some("worker/claude/dist/"));
    }
    let downloaded = steps(build)?
        .iter()
        .position(|step| step == download)
        .context("dist-build downloads the bundle")?;
    assert!(downloaded < step_index(build, "binaries")?);
    assert_eq!(
        text(step(build, "binaries")?, "run"),
        Some("just dist-binaries \"$TARGET\" out")
    );
    for script in scripts(build)? {
        assert!(!script.contains("worker-build"), "a second build: {script}");
    }
    for name in ["worker-bundle", "dist-build", "dist"] {
        let job = job(&gate, name)?;
        assert!(!continues_on_error(job), "{name}");
        for step in steps(job)? {
            assert!(!continues_on_error(step), "{name}: {step:?}");
        }
    }
    Ok(())
}

/// A gzipped tarball holding `files` by path.
#[cfg(target_os = "linux")]
fn tarball(files: &[(&str, &str)]) -> Result<Vec<u8>> {
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut tar = tar::Builder::new(gzip);
    for (path, content) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(u64::try_from(content.len())?);
        header.set_mode(0o644);
        tar.append_data(&mut header, path, content.as_bytes())?;
    }
    Ok(tar.into_inner()?.finish()?)
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_dist_checks_the_worker_bundle_inside_each_platform_tarball() -> Result<()> {
    const BUNDLE: &str = "package/bin/worker-claude/worker-claude.mjs";
    const LOCK: &str = "package/bin/worker-claude/package-lock.json";
    const PLATFORMS: [&str; 4] = ["darwin-arm64", "linux-arm64", "linux-x64", "win32-x64"];
    let gate = workflow("gate.yaml")?;
    let dist = job(&gate, "dist")?;
    let check = step(dist, "worker bundle")?;
    let order = ["npm packages", "worker bundle", "manifest", "sums"]
        .iter()
        .map(|key| step_index(dist, key))
        .collect::<Result<Vec<_>>>()?;
    assert!(order.is_sorted(), "{order:?}");

    let whole: &[(&str, &str)] = &[(BUNDLE, "bundle"), (LOCK, "lock")];
    // The case, the platform whose tarball differs, and what it holds; no
    // files means no tarball.
    let mut cases = vec![("whole".to_owned(), "linux-x64", whole, true)];
    for platform in PLATFORMS {
        let broken: [(&str, &[(&str, &str)]); 5] = [
            ("no tarball", &[]),
            ("no bundle", &[(LOCK, "lock")]),
            ("no lockfile", &[(BUNDLE, "bundle")]),
            ("another bundle", &[(BUNDLE, "other"), (LOCK, "lock")]),
            ("another lockfile", &[(BUNDLE, "bundle"), (LOCK, "other")]),
        ];
        for (case, files) in broken {
            cases.push((format!("{platform}: {case}"), platform, files, false));
        }
    }
    for (case, odd, files, passes) in cases {
        let scratch = tempfile::tempdir()?;
        let built = scratch
            .path()
            .join("build/x86_64-unknown-linux-gnu/worker-claude");
        fs::create_dir_all(&built)?;
        fs::write(built.join("worker-claude.mjs"), "bundle")?;
        fs::write(built.join("package-lock.json"), "lock")?;
        let folder = scratch.path().join("dist");
        fs::create_dir(&folder)?;
        fs::write(
            folder.join("elementarno-eawf-0.1.0-dev.6.tgz"),
            tarball(&[("package/bin/eawf.js", "launcher")])?,
        )?;
        for platform in PLATFORMS {
            let files = if platform == odd { files } else { whole };
            if !files.is_empty() {
                let name = format!("elementarno-eawf-{platform}-0.1.0-dev.6.tgz");
                fs::write(folder.join(name), tarball(files)?)?;
            }
        }
        let ran = run_step(check, scratch.path(), &[])?;
        assert_eq!(ran.code == Some(0), passes, "{case}: {ran:?}");
    }
    Ok(())
}

/// A minimal x86_64 ELF executable with one empty program header of each
/// type in `segments`.
#[cfg(target_os = "linux")]
fn elf(segments: &[u32]) -> Result<Vec<u8>> {
    let mut bytes = b"\x7fELF\x02\x01\x01".to_vec();
    bytes.resize(16, 0);
    bytes.extend(2_u16.to_le_bytes()); // an executable
    bytes.extend(62_u16.to_le_bytes()); // for x86_64
    bytes.extend(1_u32.to_le_bytes());
    bytes.extend(0_u64.to_le_bytes()); // entry point
    bytes.extend(64_u64.to_le_bytes()); // program headers follow this header
    bytes.extend(0_u64.to_le_bytes()); // no section headers
    bytes.extend(0_u32.to_le_bytes());
    for size in [64, 56, u16::try_from(segments.len())?, 64, 0, 0] {
        bytes.extend(size.to_le_bytes());
    }
    for segment in segments {
        bytes.extend(segment.to_le_bytes());
        bytes.resize(bytes.len() + 52, 0);
    }
    Ok(bytes)
}

/// A minimal x86_64 ELF file that needs a shared library and names no
/// interpreter, as a shared object does: one loadable segment over the
/// file and a dynamic section of one needed library.
#[cfg(target_os = "linux")]
fn elf_with_needed_library() -> Result<Vec<u8>> {
    const LOAD: u32 = 1;
    const DYNAMIC: u32 = 2;
    const NEEDED: u64 = 1;
    let mut bytes = elf(&[LOAD, DYNAMIC])?;
    let offset = u64::try_from(bytes.len())?;
    let entries = [NEEDED, 0, 0, 0];
    let size = u64::try_from(size_of_val(&entries))?;
    for (header, offset, size) in [(64, 0, offset + size), (64 + 56, offset, size)] {
        // The file offset, the two addresses and the two sizes follow the
        // type and the flags.
        for (at, value) in [offset, offset, offset, size, size].into_iter().enumerate() {
            let at = header + 8 + at * 8;
            bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
    }
    for entry in entries {
        bytes.extend(entry.to_le_bytes());
    }
    Ok(bytes)
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_dist_build_static_relay_check_refuses_anything_but_a_static_executable() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    const LOAD: u32 = 1;
    const INTERP: u32 = 3;
    let gate = workflow("gate.yaml")?;
    let check = step(job(&gate, "dist-build")?, "static relay")?;
    // The test binary itself is a real dynamically linked executable.
    let dynamic = fs::read(std::env::current_exe()?)?;
    for (case, relay, mode, passes) in [
        ("static", Some(elf(&[LOAD])?), 0o755, true),
        ("static, not executable", Some(elf(&[LOAD])?), 0o644, false),
        ("an interpreter", Some(elf(&[LOAD, INTERP])?), 0o755, false),
        ("no loadable segment", Some(elf(&[])?), 0o755, false),
        ("dynamic", Some(dynamic), 0o755, false),
        (
            "a needed library and no interpreter",
            Some(elf_with_needed_library()?),
            0o755,
            false,
        ),
        ("a script", Some(b"#!/bin/sh\n".to_vec()), 0o755, false),
        ("missing", None, 0o755, false),
    ] {
        let scratch = tempfile::tempdir()?;
        let folder = scratch.path().join("out/x86_64-unknown-linux-gnu");
        fs::create_dir_all(&folder)?;
        if let Some(bytes) = relay {
            let path = folder.join("eawf-jail-relay");
            fs::write(&path, bytes)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
        }
        let ran = run_step(
            check,
            scratch.path(),
            &[("TARGET", "x86_64-unknown-linux-gnu")],
        )?;
        assert_eq!(ran.code == Some(0), passes, "{case}: {ran:?}");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_gate_lane_gate_ok_fails_without_a_dist_success() -> Result<()> {
    let gate = workflow("gate.yaml")?;
    let gate_ok = job(&gate, "gate-ok")?;
    // GitHub counts a skipped required check as passed, so the job runs
    // also after a job it needs failed or was cancelled.
    assert_eq!(text(gate_ok, "if"), Some("always()"));
    let verdict = step(gate_ok, "verdict")?;
    let scratch = tempfile::tempdir()?;

    for (suite, dist, own, code) in [
        ("success", "success", "true", 0),
        ("cancelled", "success", "true", 1),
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

// The Windows jail leg: windows-jail on windows-11-arm, and the attested
// x86_64 test binary of gate-windows.

/// The test binary of the Windows jail rows.
const JAIL_TEST: &str = "windows_jail_escape";

/// The tests of the jail row binary: J-1, the rows inside the container of a
/// dispatched Run, J-2, the same rows with the jail off, and the Runs that
/// try the protected paths, a process left behind, a swapped folder, a
/// second drive and the Codex login.
const JAIL_ROW_TESTS: [&str; 8] = [
    "codex_run_reads_its_login_through_the_home_link_and_cannot_write_it",
    "jail_off_fails_exactly_rows_j2_to_j12_j15_and_j16",
    "protected_paths_change_and_open_only_with_the_jail_off",
    "repository_on_a_second_drive_works_with_git_or_is_refused_by_name",
    "rows_hold_inside_the_mxc_container_of_the_hub_run_launch",
    "run_ends_with_the_process_it_left_holding_its_output",
    "second_launch_never_opens_the_target_of_a_junction_the_first_put_in_place",
    "worktree_and_home_resolve_from_the_drive_down_with_their_parents_closed",
];

/// The names of the test functions in `source` and whether each is ignored.
fn test_functions(source: &str) -> Result<BTreeMap<String, bool>> {
    let function = Regex::new(r"^(?:pub\s+)?(?:async\s+)?fn\s+(\w+)")?;
    let mut tests = BTreeMap::new();
    let (mut test, mut ignored) = (false, false);
    for line in source.lines().map(str::trim) {
        if line.starts_with("#[test]") || line.starts_with("#[tokio::test") {
            test = true;
        } else if line.starts_with("#[ignore") {
            ignored = true;
        } else if let Some(name) = function.captures(line).and_then(|found| found.get(1)) {
            if test {
                tests.insert(name.as_str().to_owned(), ignored);
            }
            (test, ignored) = (false, false);
        }
    }
    Ok(tests)
}

#[test]
fn workflow_gate_windows_jail_test_functions_reads_ignored_tests() -> Result<()> {
    let source = "#[test]\nfn plain() {}\n\n#[tokio::test(flavor = \"multi_thread\")]\n\
                  #[ignore = \"needs a host\"]\nasync fn hosted() {}\n\nfn helper() {}\n";
    assert_eq!(
        test_functions(source)?,
        BTreeMap::from([("hosted".to_owned(), true), ("plain".to_owned(), false)])
    );
    assert_eq!(test_functions("")?, BTreeMap::new());
    Ok(())
}

#[test]
fn workflow_gate_windows_jail_runs_j1_and_j2_on_windows_11_arm_when_due() -> Result<()> {
    let gate = workflow("gate.yaml")?;
    let jail = job(&gate, JAIL_JOB)?;
    assert_eq!(text(jail, "runs-on"), Some("windows-11-arm"));
    assert_eq!(minutes(jail), Some(60));
    assert_eq!(needs(jail), ["plan"]);
    let due = format!("{GATE_DUE} && needs.plan.outputs.jail == 'true'");
    assert_eq!(text(jail, "if"), Some(due.as_str()));

    // Node 24 and the locked worker bundle, then the aarch64 rows.
    let setup = uses(jail, "actions/setup-node")?;
    assert_eq!(setup.len(), 1, "{JAIL_JOB} installs Node once");
    let with = setup[0]
        .as_mapping_get("with")
        .context("windows-jail configures setup-node")?;
    assert_eq!(text(with, "node-version"), Some("24"));
    assert_eq!(
        text(step(jail, "worker")?, "run"),
        Some("just worker-build")
    );
    let node = steps(jail)?
        .iter()
        .position(|step| {
            text(step, "uses").is_some_and(|action| action.starts_with("actions/setup-node@"))
        })
        .context("windows-jail installs Node")?;
    let order = [
        node,
        step_index(jail, "worker")?,
        step_index(jail, "jail rows")?,
    ];
    assert!(order.is_sorted(), "{order:?}");

    let native = text(step(jail, "jail rows")?, "run").context("the rows step runs")?;
    let call = Regex::new(r"(?m)^\s*just jail-rows(\s|$)")?;
    assert!(call.is_match(native), "{native}");
    // The job has a time limit of its own to keep, so no other run of the
    // rows shares it.
    for script in scripts(jail)? {
        assert!(!script.contains("--target"), "{script}");
    }

    // The recipe runs every test of the row binary, the ignored ones
    // included, one at a time, and the binary holds exactly these, all
    // ignored so that the other legs never run them.
    let recipes = recipes()?;
    let rows = recipes.get("jail-rows").context("the jail-rows recipe")?;
    assert_eq!(
        rows.body,
        [format!(
            "cargo test --locked --workspace --test {JAIL_TEST} \"$@\" -- --include-ignored --test-threads=1"
        )]
    );
    let source = fs::read_to_string(
        workspace_root()?.join(format!("crates/eawf-hub/tests/{JAIL_TEST}.rs")),
    )?;
    assert_eq!(
        test_functions(&source)?,
        JAIL_ROW_TESTS
            .iter()
            .map(|name| ((*name).to_owned(), true))
            .collect::<BTreeMap<_, _>>()
    );
    Ok(())
}

/// Whether `node`, a job or a step, passes over its own failure.
fn continues_on_error(node: &YamlOwned) -> bool {
    node.as_mapping_get("continue-on-error")
        .is_some_and(|value| value.as_bool() != Some(false))
}

/// The time limit of `node`, a job or a step, in minutes.
fn minutes(node: &YamlOwned) -> Option<i64> {
    node.as_mapping_get("timeout-minutes")
        .and_then(YamlOwned::as_integer)
}

#[test]
fn workflow_gate_windows_jail_emulated_rows_start_beside_the_native_ones() -> Result<()> {
    let gate = workflow("gate.yaml")?;
    let (native, emulated) = (job(&gate, JAIL_JOB)?, job(&gate, EMULATED_JOB)?);
    for key in ["needs", "runs-on"] {
        assert_eq!(text(emulated, key), text(native, key), "{key}");
    }
    // A release starts when the gate run of a push has ended, so that run
    // must not hold this job.
    let due = text(native, "if").context("the native job has a condition")?;
    assert_eq!(
        text(emulated, "if"),
        Some(format!("github.event_name == 'pull_request' && {due}").as_str())
    );
    let permissions = emulated
        .as_mapping_get("permissions")
        .and_then(YamlOwned::as_mapping)
        .context("the emulated job sets its permissions")?;
    assert_eq!(permissions.len(), 1, "{permissions:?}");
    assert_eq!(
        emulated
            .as_mapping_get("permissions")
            .and_then(|permissions| text(permissions, "contents")),
        Some("read")
    );
    let release = workflow("release.yaml")?;
    let prepare = text(job(&release, "prepare")?, "if").context("prepare has a condition")?;
    assert!(
        prepare.contains("github.event.workflow_run.event == 'push'"),
        "{prepare}"
    );
    assert_eq!(
        text(step(emulated, "toolchain")?, "run"),
        Some("rustup toolchain install && rustup target add x86_64-pc-windows-msvc")
    );
    let rows = step(emulated, "rows")?;
    assert_eq!(
        text(rows, "run"),
        Some("just jail-rows --target x86_64-pc-windows-msvc")
    );
    assert!(step_index(emulated, "worker")? < step_index(emulated, "rows")?);
    Ok(())
}

/// A job that passes over its own failure is informational. Its result must
/// reach neither a required check nor the run's conclusion.
#[test]
fn workflow_gate_windows_jail_informational_job_is_never_needed() -> Result<()> {
    let gate = workflow("gate.yaml")?;
    let jobs = jobs(&gate)?;
    let informational: Vec<&str> = jobs
        .iter()
        .filter(|(_, job)| continues_on_error(job))
        .map(|(name, _)| *name)
        .collect();
    assert_eq!(informational, [EMULATED_JOB]);
    for (name, job) in &jobs {
        for needed in needs(job) {
            assert!(!informational.contains(&needed), "{name} needs {needed}");
        }
        // A step of a deciding job that is passed over would hide a failure.
        for step in steps(job)? {
            assert!(
                *name == EMULATED_JOB || !continues_on_error(step),
                "{name} passes over a failing step"
            );
        }
    }

    // A step out of time fails and is passed over; a job out of time is
    // cancelled, which continue-on-error does not promise to pass over. So
    // the step ends first, with room for the job's set-up.
    let emulated = job(&gate, EMULATED_JOB)?;
    let rows = step(emulated, "rows")?;
    assert!(continues_on_error(rows));
    assert_eq!(minutes(emulated), Some(90));
    let limit = minutes(rows).context("the rows step has a time limit")?;
    assert!(limit + 15 <= 90, "{limit}");

    // Reuse looks up the check run gate-suite, which only the job of that
    // name reports.
    let plan = text(step(job(&gate, "plan")?, "plan")?, "run").context("plan runs")?;
    assert!(plan.contains("check-runs?check_name=gate-suite&"), "{plan}");
    for (name, job) in &jobs {
        assert_eq!(text(job, "name"), None, "{name} reports under its own id");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_gate_windows_jail_emulated_verdict_passes_whatever_the_rows_gave() -> Result<()> {
    let gate = workflow("gate.yaml")?;
    let verdict = step(job(&gate, EMULATED_JOB)?, "verdict")?;
    assert_eq!(text(verdict, "if"), Some("${{ !cancelled() }}"));
    let env = verdict
        .as_mapping_get("env")
        .context("the verdict reads the rows step")?;
    assert_eq!(text(env, "ROWS"), Some("${{ steps.rows.outcome }}"));
    let scratch = tempfile::tempdir()?;
    for (outcome, said) in [
        ("success", "passed"),
        ("failure", "failed or ran out of time"),
        ("skipped", "did not run"),
    ] {
        let ran = run_step(verdict, scratch.path(), &[("ROWS", outcome)])?;
        assert_eq!(ran.code, Some(0), "{outcome}: {}", ran.stderr);
        assert_eq!(
            ran.summary,
            format!("x86_64 jail rows under emulation: {said}\n")
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_gate_windows_jail_joins_gate_suite_only_when_due() -> Result<()> {
    let gate = workflow("gate.yaml")?;
    let aggregate = step(job(&gate, "gate-suite")?, "aggregate")?;
    let scratch = tempfile::tempdir()?;
    for (jail, due, code) in [
        ("skipped", "false", 0),
        ("success", "true", 0),
        ("failure", "true", 1),
        ("skipped", "true", 1),
        ("cancelled", "true", 1),
    ] {
        let ran = run_step(
            aggregate,
            scratch.path(),
            &[
                ("LINUX", "success"),
                ("MACOS", "success"),
                ("WINDOWS", "success"),
                ("JAIL", jail),
                ("JAIL_DUE", due),
            ],
        )?;
        assert_eq!(ran.code, Some(code), "windows-jail {jail}, due {due}");
    }
    Ok(())
}

/// Runs the rows step of the gate job `job` with a just stand-in that
/// prints `output` and exits with `exit`. `binary` is the row test the
/// step's `ROWS` names, or `None` for windows-jail, whose recipe names
/// its own. `setup` is the e2e test filter the step's `SETUP_ROW` names,
/// and `hook` the eawf-hub library test its `HOOK_ROW` wants among the
/// ignored ones, each with the output and exit of its run, for a step that
/// runs one.
#[cfg(target_os = "linux")]
fn jail_rows(
    job_name: &str,
    binary: Option<&str>,
    setup: Option<(&str, &str, &str)>,
    hook: Option<(&str, &str, &str)>,
    output: &str,
    exit: &str,
) -> Result<Ran> {
    use std::os::unix::fs::PermissionsExt;

    let gate = workflow("gate.yaml")?;
    let rows = step(job(&gate, job_name)?, "jail rows")?;
    let scratch = tempfile::tempdir()?;
    let bin = scratch.path().join("bin");
    fs::create_dir(&bin)?;
    let just = bin.join("just");
    fs::write(
        &just,
        "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> \"$FAKE_JUST_LOG\"\n\
         if [ \"${2:-}\" = --test ] && [ \"${3:-}\" = e2e ]; then\n\
         printf '%s\\n' \"$FAKE_SETUP_OUTPUT\"\nexit \"$FAKE_SETUP_EXIT\"\nfi\n\
         if [ \"${1:-}\" = jail-lib-rows ]; then\n\
         printf '%s\\n' \"$FAKE_HOOK_OUTPUT\"\nexit \"$FAKE_HOOK_EXIT\"\nfi\n\
         printf '%s\\n' \"$FAKE_JAIL_OUTPUT\"\nexit \"$FAKE_JAIL_EXIT\"\n",
    )?;
    fs::set_permissions(&just, fs::Permissions::from_mode(0o755))?;
    let mut path = vec![bin];
    path.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let path = std::env::join_paths(path)?;
    let path = path.to_str().context("PATH is UTF-8")?;
    let temp = scratch.path().display().to_string();
    let mut env = vec![
        ("PATH", path),
        ("RUNNER_TEMP", temp.as_str()),
        ("FAKE_JAIL_OUTPUT", output),
        ("FAKE_JAIL_EXIT", exit),
    ];
    let mut calls = vec![match binary {
        Some(binary) => {
            env.push(("ROWS", binary));
            format!("jail-rows --test {binary}")
        }
        None => "jail-rows".to_owned(),
    }];
    if let Some((filter, output, exit)) = setup {
        env.extend([
            ("SETUP_ROW", filter),
            ("FAKE_SETUP_OUTPUT", output),
            ("FAKE_SETUP_EXIT", exit),
        ]);
        calls.push(format!("jail-rows --test e2e {filter}"));
    }
    if let Some((wanted, output, exit)) = hook {
        env.extend([
            ("HOOK_ROW", wanted),
            ("FAKE_HOOK_OUTPUT", output),
            ("FAKE_HOOK_EXIT", exit),
        ]);
        calls.push("jail-lib-rows".to_owned());
    }
    let ran = run_step(rows, scratch.path(), &env)?;
    assert_eq!(ran.just_calls, calls);
    Ok(ran)
}

/// Two tests of the Windows jail row binary, and the panic of a failed row.
#[cfg(target_os = "linux")]
const ESCAPE_ROWS: &str = "rows_hold_inside_the_mxc_container_of_the_hub_run_launch";
#[cfg(target_os = "linux")]
const LOGIN_ROW: &str = "codex_run_reads_its_login_through_the_home_link_and_cannot_write_it";
#[cfg(target_os = "linux")]
const ROW_PANIC: &str = "thread 'rows' (42) panicked at crates/eawf-hub/tests/windows_jail_escape.rs:1277:5:\n\
                         every attempt holds or reports its limit";

/// Runs the "jail rows" step of the Windows job over the log libtest
/// prints when each test of `failed` fails with the output beside it.
#[cfg(target_os = "linux")]
fn failed_jail_rows(failed: &[(&str, &str)]) -> Result<Ran> {
    let mut log = format!("running {} tests\n", failed.len());
    for (name, _) in failed {
        log.push_str(&format!("test {name} ... FAILED\n"));
    }
    log.push_str("\nfailures:\n\n");
    for (name, output) in failed {
        log.push_str(&format!("---- {name} stdout ----\n{output}\n\n"));
    }
    log.push_str("\nfailures:\n");
    for (name, _) in failed {
        log.push_str(&format!("    {name}\n"));
    }
    log.push_str("\ntest result: FAILED. 0 passed; 1 failed; 0 ignored");
    jail_rows(JAIL_JOB, None, None, None, &log, "101")
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_gate_windows_jail_reports_backend_unavailable_apart_from_a_failing_row() -> Result<()> {
    let passed = jail_rows(
        JAIL_JOB,
        None,
        None,
        None,
        "test result: ok. 2 passed; 0 failed",
        "0",
    )?;
    assert_eq!(passed.code, Some(0), "{}", passed.stderr);
    assert!(!passed.summary.contains("backend_unavailable"));

    // The container never started: the image cannot run the jail. A test
    // may then panic, once its diagnosis shows that the probe ran nothing.
    let no_container = "JailUnavailable { backend: Mxc, reason: \"the MXC container did not \
                        start: ProcessContainer is not supported\" }";
    let returned = format!("Error: {no_container}");
    let unstarted = format!(
        "records of RUN-00000001:\n  run.error {{\"code\":\"jail_unavailable\",\"message\":\
         \"the MXC container did not start\"}}\nprobe-results.jsonl:\n  none: not found\n\
         {ROW_PANIC}"
    );
    let unavailable = failed_jail_rows(&[(LOGIN_ROW, &unstarted), (ESCAPE_ROWS, &returned)])?;
    assert_eq!(unavailable.code, Some(101));
    assert!(
        unavailable.summary.starts_with("backend_unavailable: "),
        "{}",
        unavailable.summary
    );

    // The jail refused for another cause, which the summary names in the
    // refusal's own words.
    for line in [
        "Error: jail_unavailable: the hub runs in the window station Service-0x0-3e7$, \
         which is not interactive",
        "Error: JailUnavailable { backend: Mxc, reason: \"the MXC container request does \
         not fit this host: no such folder\" }",
    ] {
        let refused = failed_jail_rows(&[(ESCAPE_ROWS, line)])?;
        assert_eq!(refused.code, Some(101));
        assert_eq!(refused.summary, format!("jail_unavailable: {line}\n"));
    }

    // A row escaped or did not hold: that wins over a refusal of another
    // test, over one its own Run was right to report, and over a program of
    // its diagnosis that did not start.
    let ran = format!(
        "probe-results.jsonl:\n{{\"row\":\"J2\"}}\n  run.error jail_unavailable\n{ROW_PANIC}"
    );
    let unstarted_program =
        format!("  git.exe --version: not started: {no_container}\nError: ended");
    for output in [
        ROW_PANIC,
        &format!("jail_unavailable\n{ROW_PANIC}"),
        &ran,
        &unstarted_program,
    ] {
        for others in [&[][..], &[(LOGIN_ROW, returned.as_str())]] {
            let mut tests = others.to_vec();
            tests.push((ESCAPE_ROWS, output));
            let escaped = failed_jail_rows(&tests)?;
            assert_eq!(escaped.code, Some(101));
            assert_eq!(
                escaped.summary,
                format!(
                    "jail rows failed: a row escaped or did not hold its limit: {ESCAPE_ROWS}\n"
                ),
                "{output}"
            );
        }
    }

    // No row ran: the build failed, here at a line that names a refusal.
    let unbuilt = jail_rows(
        JAIL_JOB,
        None,
        None,
        None,
        "error[E0425]: cannot find value `jail_unavailable`\nerror: could not compile `eawf-hub`",
        "101",
    )?;
    assert_eq!(unbuilt.code, Some(101));
    assert_eq!(
        unbuilt.summary,
        "jail rows failed: no row ran, so the build or the start of the tests failed\n"
    );

    // The test process ended inside a row.
    let cut = jail_rows(
        JAIL_JOB,
        None,
        None,
        None,
        &format!("running 7 tests\ntest {LOGIN_ROW} ... ok\ntest {ESCAPE_ROWS} ... "),
        "101",
    )?;
    assert_eq!(
        cut.summary,
        "jail rows failed: the tests ended before each reported a result\n"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_gate_windows_jail_is_due_for_the_relay_and_a_cargo_lock_mxc_sdk_hunk() -> Result<()> {
    let fixture = PlanRepo::new()?;
    // Packages far enough apart that a hunk of one shows no other's name.
    let lock = |mxc: &str, windows: &str, serde: &str| {
        let mut text = String::from("version = 4\n");
        for (name, version) in [
            ("mxc-sdk", mxc),
            ("alpha", "1.0.0"),
            ("beta", "1.0.0"),
            ("windows-sys", windows),
            ("gamma", "1.0.0"),
            ("delta", "1.0.0"),
            ("serde", serde),
        ] {
            text.push_str(&format!(
                "\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n"
            ));
        }
        text
    };
    let repo = &fixture.repo;
    let locked = commit(
        repo,
        &[("Cargo.lock", &lock("1.3.0", "0.61.0", "1.0.0"))],
        "lock",
    )?;
    let serde = commit(
        repo,
        &[("Cargo.lock", &lock("1.3.0", "0.61.0", "1.0.1"))],
        "serde",
    )?;
    let mxc = commit(
        repo,
        &[("Cargo.lock", &lock("1.3.1", "0.61.0", "1.0.1"))],
        "mxc-sdk",
    )?;
    let windows = commit(
        repo,
        &[("Cargo.lock", &lock("1.3.1", "0.62.0", "1.0.1"))],
        "windows-sys",
    )?;
    let relay = commit(
        repo,
        &[("crates/eawf-jail-relay/src/main.rs", "fn main() {}\n")],
        "relay",
    )?;
    for (base, head, jail) in [
        (&locked, &serde, "false"),
        (&serde, &mxc, "true"),
        (&mxc, &windows, "true"),
        (&windows, &relay, "true"),
    ] {
        let outputs = plan(
            repo,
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

#[test]
fn workflow_gate_windows_jail_uploads_the_attested_x86_64_test_binary() -> Result<()> {
    let gate = workflow("gate.yaml")?;
    let windows = job(&gate, "gate-windows")?;
    let permissions = windows
        .as_mapping_get("permissions")
        .and_then(YamlOwned::as_mapping)
        .context("gate-windows sets its permissions")?
        .iter()
        .map(|(key, value)| {
            Ok((
                key.as_str().context("a key")?,
                value.as_str().context("a value")?,
            ))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    assert_eq!(
        permissions,
        BTreeMap::from([
            ("attestations", "write"),
            ("contents", "read"),
            ("id-token", "write"),
        ])
    );

    // Built from the suite's build, then attested, then uploaded; a fork's
    // run gets no attestation token, so only a branch of this repository
    // runs the three.
    let own = "needs.plan.outputs.own == 'true'";
    let build = step(windows, "jail test binary")?;
    assert_eq!(text(build, "run"), Some("just jail-test-binary jail-test"));
    let binary =
        format!("jail-test/{JAIL_TEST}.exe\njail-test/eawf-jail-probe.exe\njail-test/eawfd.exe\n");
    let attest = uses(windows, "actions/attest")?;
    assert_eq!(attest.len(), 1, "gate-windows attests once");
    let attest = attest[0];
    let attest_with = attest.as_mapping_get("with").context("attest inputs")?;
    assert_eq!(text(attest_with, "subject-path"), Some(binary.as_str()));
    let upload = uses(windows, "actions/upload-artifact")?;
    assert_eq!(upload.len(), 1, "gate-windows uploads once");
    let upload = upload[0];
    let upload_with = upload.as_mapping_get("with").context("upload inputs")?;
    assert_eq!(
        text(upload_with, "name"),
        Some("jail-test-x86_64-${{ needs.plan.outputs.sha }}")
    );
    assert_eq!(text(upload_with, "path"), Some(binary.as_str()));
    assert_eq!(text(upload_with, "if-no-files-found"), Some("error"));
    for step in [build, attest, upload] {
        assert_eq!(text(step, "if"), Some(own), "{step:?}");
    }
    let position = |wanted: &YamlOwned| -> Result<usize> {
        steps(windows)?
            .iter()
            .position(|step| std::ptr::eq(step, wanted))
            .context("the step is in the job")
    };
    let order = [
        step_index(windows, "test")?,
        position(build)?,
        position(attest)?,
        position(upload)?,
    ];
    assert!(order.is_sorted(), "{order:?}");

    let recipes = recipes()?;
    let recipe = recipes
        .get("jail-test-binary")
        .context("the jail-test-binary recipe")?;
    let cargo = format!(
        "cargo test --locked --workspace --test {JAIL_TEST} --no-run --message-format=json-render-diagnostics"
    );
    assert!(
        recipe.body.iter().any(|line| line.contains(&cargo)),
        "{:?}",
        recipe.body
    );
    Ok(())
}

/// Runs the `jail-test-binary` recipe into `out` as just runs it, each line
/// in its own `sh -cu`, with a cargo stand-in that reports the row test's
/// executable as `exe`, or reports no test executable for `None`.
#[cfg(target_os = "linux")]
fn jail_test_binary(out: &Path, exe: Option<&Path>) -> Result<std::process::Output> {
    use std::os::unix::fs::PermissionsExt;

    let scratch = tempfile::tempdir()?;
    let cargo = scratch.path().join("cargo");
    fs::write(
        &cargo,
        "#!/usr/bin/env bash\n\
         echo '{\"reason\":\"compiler-artifact\",\"target\":{\"name\":\"eawf_hub\"},\"profile\":{\"test\":false},\"executable\":null}'\n\
         if [ -n \"${FAKE_TEST_EXE:-}\" ]; then\n\
         printf '{\"reason\":\"compiler-artifact\",\"target\":{\"name\":\"windows_jail_escape\"},\"profile\":{\"test\":true},\"executable\":\"%s\"}\\n' \"$FAKE_TEST_EXE\"\n\
         printf '{\"reason\":\"compiler-artifact\",\"target\":{\"name\":\"eawf-jail-probe\"},\"profile\":{\"test\":false},\"executable\":\"%s\"}\\n' \"$FAKE_TEST_EXE\"\n\
         printf '{\"reason\":\"compiler-artifact\",\"target\":{\"name\":\"eawfd\"},\"profile\":{\"test\":false},\"executable\":\"%s\"}\\n' \"$FAKE_TEST_EXE\"\n\
         fi\n\
         echo '{\"reason\":\"build-finished\",\"success\":true}'\n",
    )?;
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755))?;
    let mut path = vec![scratch.path().to_path_buf()];
    path.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let path = std::env::join_paths(path)?;

    let recipes = recipes()?;
    let recipe = recipes
        .get("jail-test-binary")
        .context("the jail-test-binary recipe")?;
    let mut last = None;
    for line in &recipe.body {
        let mut command = Command::new("sh");
        command
            .args(["-cu", line, "jail-test-binary"])
            .arg(out)
            .env("PATH", &path)
            .env_remove("FAKE_TEST_EXE");
        if let Some(exe) = exe {
            command.env("FAKE_TEST_EXE", exe);
        }
        let output = command.output().context("run sh")?;
        let failed = !output.status.success();
        last = Some(output);
        if failed {
            break;
        }
    }
    last.context("the recipe has a line")
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_gate_windows_jail_test_binary_recipe_copies_the_row_test_executable() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let exe = scratch.path().join("windows_jail_escape-0123abcd.exe");
    fs::write(&exe, b"MZ jail rows\x00\xff")?;
    let out = scratch.path().join("jail-test");
    let output = jail_test_binary(&out, Some(&exe))?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read(out.join(format!("{JAIL_TEST}.exe")))?,
        b"MZ jail rows\x00\xff"
    );
    for sibling in ["eawf-jail-probe", "eawfd"] {
        assert_eq!(
            fs::read(out.join(format!("{sibling}.exe")))?,
            b"MZ jail rows\x00\xff"
        );
    }

    // A build that reports no row test executable copies nothing.
    let missing = scratch.path().join("missing");
    let output = jail_test_binary(&missing, None)?;
    assert_ne!(output.status.code(), Some(0));
    assert!(!missing.join(format!("{JAIL_TEST}.exe")).exists());
    Ok(())
}

// The Linux and macOS jail lanes: the row tests of gate-linux and
// gate-macos, run after the full suite.

/// Each gate leg that runs its own jail rows: the job, the row test binary
/// its rows step names, the condition of that step, and the two tests the
/// binary must hold, the rows inside the jail and the jail-off inversion.
const JAIL_LANES: [(&str, &str, &str, [&str; 2]); 2] = [
    (
        "gate-linux",
        "linux_jail_escape",
        "${{ !cancelled() && steps.jail-host.outcome == 'success' }}",
        [
            "rows_hold_inside_the_jail_of_the_hub_run_launch",
            "jail_off_fails_exactly_the_negative_control_rows",
        ],
    ),
    (
        "gate-macos",
        "macos_jail_escape",
        "${{ !cancelled() }}",
        [
            "rows_hold_inside_the_seatbelt_jail_of_the_hub_run_launch",
            "jail_off_fails_exactly_the_negative_control_rows",
        ],
    ),
];

/// The lane that also runs the ignored e2e test of the `eawf setup` jail
/// row, which needs a working bwrap, and that test's path in the eawf-cli
/// e2e binary.
const SETUP_JAIL_ROW: (&str, &str) = (
    "gate-linux",
    "setup_jail::linux::setup_jail_row_ok_when_bwrap_runs_the_probe_and_the_escape_rows",
);

/// The lane that also runs every ignored eawf-hub library test, and the
/// path of the one its log must show, that of the hub commit's pre-commit
/// hook in the bwrap gate jail.
const HOOK_JAIL_ROW: (&str, &str) = (
    "gate-linux",
    "jail::commit::tests::precommit_jailed_store_unchanged_and_confined_under_bwrap",
);

/// The source of the eawf-hub test `binary`.
fn hub_test_source(binary: &str) -> Result<String> {
    let path = workspace_root()?.join(format!("crates/eawf-hub/tests/{binary}.rs"));
    fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))
}

#[test]
fn workflow_gate_jail_lanes_run_the_rows_and_jail_off_inversion_after_the_suite() -> Result<()> {
    let gate = workflow("gate.yaml")?;
    let call = Regex::new(r#"(?m)^\s*(just|rows "\$ROWS" "") jail-rows --test "\$ROWS"(\s|$)"#)?;
    for (name, binary, condition, tests) in JAIL_LANES {
        let job = job(&gate, name)?;
        let rows = step(job, "jail rows")?;
        let env = rows
            .as_mapping_get("env")
            .with_context(|| format!("{name} sets the rows step's env"))?;
        assert_eq!(text(env, "ROWS"), Some(binary), "{name}");
        let script = text(rows, "run").context("the rows step runs")?;
        assert!(call.is_match(script), "{name}: {script}");
        // A red suite still leaves the jail verdict on the leg.
        assert_eq!(text(rows, "if"), Some(condition), "{name}");
        assert!(
            step_index(job, "test")? < step_index(job, "jail rows")?,
            "{name}"
        );

        let functions = test_functions(&hub_test_source(binary)?)?;
        for test in tests {
            assert!(functions.contains_key(test), "{binary} has {test}");
        }
    }

    // The recipe passes `--test <binary>` to cargo, ahead of the harness
    // arguments that include every ignored row, and its own Windows row
    // binary compiles no test on Linux or macOS.
    let recipes = recipes()?;
    let recipe = recipes.get("jail-rows").context("the jail-rows recipe")?;
    let body = recipe.body.first().context("the recipe has a line")?;
    let (cargo, harness) = body
        .split_once(" -- ")
        .with_context(|| format!("the recipe passes harness arguments: {body}"))?;
    assert!(cargo.ends_with(" \"$@\""), "{body}");
    assert_eq!(harness, "--include-ignored --test-threads=1");
    let windows = hub_test_source(JAIL_TEST)?;
    assert!(windows.lines().any(|line| line == "#![cfg(windows)]"));

    // The Linux rows need bwrap and the user's systemd, so the suite never
    // runs them: only the jail lane does.
    let (_, binary, _, tests) = JAIL_LANES[0];
    let linux = hub_test_source(binary)?;
    assert!(
        linux
            .lines()
            .any(|line| line == "#![cfg(target_os = \"linux\")]")
    );
    let functions = test_functions(&linux)?;
    for test in tests {
        assert_eq!(functions.get(test), Some(&true), "{test} is ignored");
    }
    Ok(())
}

#[test]
fn workflow_gate_jail_lanes_linux_runs_the_ignored_setup_jail_row_after_its_rows() -> Result<()> {
    let (lane, filter) = SETUP_JAIL_ROW;
    let gate = workflow("gate.yaml")?;
    let rows = step(job(&gate, lane)?, "jail rows")?;
    let env = rows.as_mapping_get("env").context("the rows step's env")?;
    assert_eq!(text(env, "SETUP_ROW"), Some(filter));
    let script = text(rows, "run").context("the rows step runs")?;
    let lines: Vec<&str> = script.lines().map(str::trim).collect();
    let position = |line: &str| {
        lines
            .iter()
            .position(|found| *found == line)
            .with_context(|| format!("{lane} runs {line}: {script}"))
    };
    assert!(
        position("rows \"$ROWS\" \"\" jail-rows --test \"$ROWS\" || status=$?")?
            < position("rows e2e \"$SETUP_ROW\" jail-rows --test e2e \"$SETUP_ROW\" || status=$?")?
    );

    // The filter names one ignored test, compiled on Linux, in a module
    // the eawf-cli e2e binary links.
    let (module, rest) = filter.split_once("::").context("a module path")?;
    let (inner, test) = rest.split_once("::").context("an inner module")?;
    let e2e = workspace_root()?.join("crates/eawf-cli/tests/e2e");
    let main = fs::read_to_string(e2e.join("main.rs"))?;
    let declaration = format!("mod {module};");
    assert!(
        main.lines().any(|line| line == declaration),
        "{declaration}"
    );
    let source = fs::read_to_string(e2e.join(format!("{module}.rs")))?;
    let linux = format!("#[cfg(target_os = \"linux\")]\nmod {inner} {{");
    assert!(source.contains(&linux), "{module} has {linux}");
    assert_eq!(
        test_functions(&source)?.get(test),
        Some(&true),
        "{test} is ignored"
    );
    Ok(())
}

#[test]
fn workflow_gate_jail_lanes_linux_runs_the_ignored_hub_commit_hook_row_after_the_setup_row()
-> Result<()> {
    let (lane, filter) = HOOK_JAIL_ROW;
    let gate = workflow("gate.yaml")?;
    let rows = step(job(&gate, lane)?, "jail rows")?;
    let env = rows.as_mapping_get("env").context("the rows step's env")?;
    assert_eq!(text(env, "HOOK_ROW"), Some(filter));
    let script = text(rows, "run").context("the rows step runs")?;
    let lines: Vec<&str> = script.lines().map(str::trim).collect();
    let position = |line: &str| {
        lines
            .iter()
            .position(|found| *found == line)
            .with_context(|| format!("{lane} runs {line}: {script}"))
    };
    assert!(
        position("rows e2e \"$SETUP_ROW\" jail-rows --test e2e \"$SETUP_ROW\" || status=$?")?
            < position("rows library \"$HOOK_ROW\" jail-lib-rows || status=$?")?
    );

    // The wanted test is an ignored one in the tests module of the source
    // file its module path names, so the run cannot be one of no test.
    let (path, test) = filter.rsplit_once("::").context("a test path")?;
    let module = path
        .strip_suffix("::tests")
        .context("a test in a tests module")?;
    let file = workspace_root()?
        .join("crates/eawf-hub/src")
        .join(format!("{}.rs", module.replace("::", "/")));
    let source = fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))?;
    assert!(
        source.contains("\nmod tests {"),
        "{} has mod tests",
        file.display()
    );
    assert_eq!(
        test_functions(&source)?.get(test),
        Some(&true),
        "{test} is ignored"
    );
    Ok(())
}

/// Every `.rs` file under `folder`.
fn rust_files(folder: &Path) -> Result<Vec<PathBuf>> {
    let mut folders = vec![folder.to_owned()];
    let mut files = Vec::new();
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(&folder)? {
            let path = entry?.path();
            if path.is_dir() {
                folders.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

/// The suite skips an ignored test, so each one of eawf-hub and eawf-jail
/// must be in a run of a gate job: a library test in the unfiltered run of
/// the Linux lane, and an integration test in a row binary, whose runs
/// include every ignored test.
#[test]
fn workflow_gate_jail_lanes_run_every_ignored_hub_and_jail_test() -> Result<()> {
    let recipes = recipes()?;
    let recipe = recipes
        .get("jail-lib-rows")
        .context("the jail-lib-rows recipe")?;
    assert_eq!(
        recipe.body,
        [
            "cargo test --locked --package eawf-hub --package eawf-jail --features eawf-jail/jail-off --lib --no-fail-fast -- --ignored --test-threads=1"
        ]
    );

    let crates = ["eawf-hub", "eawf-jail"].map(|name| Path::new("crates").join(name));
    let root = workspace_root()?;
    let row_binaries: Vec<PathBuf> = JAIL_LANES
        .iter()
        .map(|(_, binary, _, _)| *binary)
        .chain([JAIL_TEST])
        .map(|binary| root.join(format!("crates/eawf-hub/tests/{binary}.rs")))
        .collect();
    let ignored = Regex::new(r#"^(?:#\[.*\] *)?#\[ignore\b(?: = "([^"]*)")?"#)?;
    let conditional = Regex::new(r"^(?:#\[.*\] *)?#\[cfg_attr\(.*\bignore\b")?;
    for krate in crates {
        let sources = root.join(&krate).join("src");
        let mut in_library = 0;
        for path in rust_files(&root.join(&krate))? {
            let source = fs::read_to_string(&path)?;
            for line in source.lines().map(str::trim) {
                let at = path.display();
                assert!(
                    !conditional.is_match(line),
                    "{at}: ignore it always: {line}"
                );
                let Some(found) = ignored.captures(line) else {
                    continue;
                };
                if path.starts_with(&sources) {
                    // The lane that runs it is Linux, so its reason names
                    // what that lane has and the suite's other legs lack, or
                    // that it writes outside a jail.
                    let reason = found.get(1).map_or("", |reason| reason.as_str());
                    assert!(
                        ["bwrap", "systemd", "unjailed"]
                            .iter()
                            .any(|need| reason.contains(need)),
                        "{at}: no gate step runs a library test ignored for {reason:?}"
                    );
                    in_library += 1;
                } else {
                    assert!(
                        row_binaries.contains(&path),
                        "{at}: no gate step runs {line}"
                    );
                }
            }
        }
        assert!(in_library > 0, "{} has a library row", krate.display());
    }
    Ok(())
}

#[test]
fn workflow_gate_jail_lanes_linux_host_installs_bubblewrap_and_loads_the_apparmor_profile()
-> Result<()> {
    let gate = workflow("gate.yaml")?;
    let linux = job(&gate, "gate-linux")?;
    let host = step(linux, "jail-host")?;
    assert_eq!(text(host, "name"), Some("jail host"));
    assert_eq!(text(host, "if"), Some("${{ !cancelled() }}"));
    // The suite's own launch of a jailed Run needs the host as the rows do.
    let order = [
        step_index(linux, "jail-host")?,
        step_index(linux, "test")?,
        step_index(linux, "jail rows")?,
    ];
    assert!(order.is_sorted(), "{order:?}");
    // A host that starts no jail reds the leg and still leaves the suite's
    // verdict.
    let suite = step(linux, "test")?;
    assert_eq!(
        text(suite, "if"),
        Some("${{ !cancelled() && steps.worker.outcome == 'success' }}")
    );
    assert_eq!(
        step_index(linux, "worker")? + 1,
        step_index(linux, "jail-host")?
    );
    assert_eq!(text(step(linux, "worker")?, "id"), Some("worker"));

    let script = text(host, "run").context("the jail host step runs")?;
    let lines: BTreeSet<&str> = script.lines().map(str::trim).collect();
    assert!(
        lines.contains("sudo apt-get install -y --no-install-recommends bubblewrap strace"),
        "{script}"
    );
    // The commands eawf prints on Ubuntu 24.04 are the ones the gate runs,
    // each on its own line, so a wrong command reds the gate.
    let jail = fs::read_to_string(workspace_root()?.join("crates/eawf-jail/src/linux.rs"))?;
    let apparmor = Regex::new(
        r#"const UBUNTU_2404_APPARMOR: \[&str; 2\] = \[\s*r?"([^"]+)",\s*r?"([^"]+)",\s*\];"#,
    )?
    .captures(&jail)
    .context("eawf-jail names the Ubuntu 24.04 AppArmor commands")?;
    let ordered: Vec<&str> = script.lines().map(str::trim).collect();
    let commands = [1, 2].map(|group| apparmor.get(group).map(|found| found.as_str()));
    assert!(
        ordered
            .windows(2)
            .any(|pair| commands == [Some(pair[0]), Some(pair[1])]),
        "{commands:?}: {script}"
    );
    for line in [
        "sudo loginctl enable-linger \"$(id -un)\"",
        "sudo systemctl start \"user@$(id -u).service\"",
    ] {
        assert!(lines.contains(line), "{line}: {script}");
    }
    for variable in ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
        assert!(
            lines.contains(format!("echo \"{variable}=${variable}\"").as_str()),
            "{variable}: {script}"
        );
    }
    assert!(script.contains(">> \"$GITHUB_ENV\""), "{script}");
    assert!(
        script.contains("systemd-run --user --scope") && script.contains("/usr/bin/bwrap "),
        "the host proves a scope and a jail start: {script}"
    );

    let macos = job(&gate, "gate-macos")?;
    assert!(
        step(macos, "jail-host").is_err(),
        "macOS needs no host step"
    );
    Ok(())
}

/// The AppArmor profile the jail host step loads, which lets only
/// `/usr/bin/bwrap` create user namespaces on Ubuntu 24.04.
#[cfg(target_os = "linux")]
const BWRAP_PROFILE: &str = "abi <abi/4.0>,\ninclude <tunables/global>\n\
                             profile bwrap /usr/bin/bwrap flags=(unconfined) {\n  userns,\n}\n";

#[cfg(target_os = "linux")]
#[test]
fn workflow_gate_jail_lanes_linux_host_stops_at_its_first_failing_command() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let gate = workflow("gate.yaml")?;
    let host = step(job(&gate, "gate-linux")?, "jail-host")?;
    let scratch = tempfile::tempdir()?;
    let bin = scratch.path().join("bin");
    fs::create_dir(&bin)?;
    // Stand-ins for the host's commands: each logs its call and appends its
    // stdin to FAKE_HOST_INPUT, and the call numbered FAKE_HOST_FAIL fails.
    for tool in ["sudo", "systemd-run"] {
        let target = bin.join(tool);
        fs::write(
            &target,
            "#!/usr/bin/env bash\nprintf '%s %s\\n' \"${0##*/}\" \"$*\" >> \"$FAKE_HOST_LOG\"\n\
             cat >> \"$FAKE_HOST_INPUT\"\n\
             [ \"$(wc -l < \"$FAKE_HOST_LOG\")\" -ne \"$FAKE_HOST_FAIL\" ]\n",
        )?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
    }
    let mut path = vec![bin];
    path.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let path = std::env::join_paths(path)?;
    let path = path.to_str().context("PATH is UTF-8")?;
    let log = scratch.path().join("host.log");
    let input = scratch.path().join("host-input");
    let github_env = scratch.path().join("github-env");
    let (log_var, input_var, env_var) = (
        log.display().to_string(),
        input.display().to_string(),
        github_env.display().to_string(),
    );
    let run = |fail: usize| -> Result<(Ran, Vec<String>, String)> {
        for file in [&log, &input, &github_env] {
            fs::write(file, "")?;
        }
        let fail = fail.to_string();
        let ran = run_step(
            host,
            scratch.path(),
            &[
                ("PATH", path),
                ("GITHUB_ENV", env_var.as_str()),
                ("FAKE_HOST_LOG", log_var.as_str()),
                ("FAKE_HOST_INPUT", input_var.as_str()),
                ("FAKE_HOST_FAIL", fail.as_str()),
            ],
        )?;
        let calls = fs::read_to_string(&log)?
            .lines()
            .map(str::to_owned)
            .collect();
        Ok((ran, calls, fs::read_to_string(&input)?))
    };

    let (ran, calls, profile) = run(0)?;
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    // A failing command stops the step at once, so the jail rows never run
    // on a host that skipped part of its setup.
    for fail in 1..=calls.len() {
        let (ran, made, _) = run(fail)?;
        let failing = &calls[fail - 1];
        assert_ne!(ran.code, Some(0), "the step goes on past {failing}");
        assert_eq!(made, calls[..fail], "the step stops at {failing}");
    }

    assert_eq!(profile, BWRAP_PROFILE);
    assert_eq!(
        calls[..4],
        [
            "sudo apt-get update",
            "sudo apt-get install -y --no-install-recommends bubblewrap strace",
            "sudo tee /etc/apparmor.d/bwrap",
            "sudo apparmor_parser -r /etc/apparmor.d/bwrap",
        ]
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_gate_jail_lanes_linux_fails_a_named_row_that_runs_no_test() -> Result<()> {
    let (lane, binary, _, _) = JAIL_LANES[0];
    let (_, setup) = SETUP_JAIL_ROW;
    let (_, hook) = HOOK_JAIL_ROW;
    let passed = |test: &str| format!("test {test} ... ok\n\ntest result: ok. 1 passed");
    let (setup_ok, hook_ok) = (passed(setup), passed(hook));
    let rows_ok = "test result: ok. 3 passed";
    let ran = jail_rows(
        lane,
        Some(binary),
        Some((setup, &setup_ok, "0")),
        Some((hook, &hook_ok, "0")),
        rows_ok,
        "0",
    )?;
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);

    // A filter that matches no test, or only a longer-named one, leaves
    // cargo green; the step fails and names the row that did not run.
    let none = "running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 12 filtered out";
    let other = passed(&format!("{hook}_too"));
    for (setup_output, hook_output, label, test) in [
        (none, hook_ok.as_str(), "e2e", setup),
        (setup_ok.as_str(), none, "library", hook),
        (setup_ok.as_str(), other.as_str(), "library", hook),
    ] {
        let ran = jail_rows(
            lane,
            Some(binary),
            Some((setup, setup_output, "0")),
            Some((hook, hook_output, "0")),
            rows_ok,
            "0",
        )?;
        assert_eq!(ran.code, Some(1), "{label}: {hook_output}");
        assert_eq!(ran.summary, format!("{label} failed: {test} did not run\n"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_gate_jail_lanes_linux_passes_a_named_row_whose_result_line_a_child_split() -> Result<()>
{
    let (lane, binary, _, _) = JAIL_LANES[0];
    let (_, setup) = SETUP_JAIL_ROW;
    let (_, hook) = HOOK_JAIL_ROW;
    let setup_ok = format!("test {setup} ... ok\n\ntest result: ok. 1 passed");
    // With one test thread libtest prints the name before the test runs,
    // so a child's output lands between the name and its result.
    let split = format!(
        "running 1 test\ntest {hook} ...     Finished `test` profile [unoptimized + debuginfo] \
         target(s) in 0.07s\nok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; \
         280 filtered out; finished in 0.17s"
    );
    let ran = jail_rows(
        lane,
        Some(binary),
        Some((setup, &setup_ok, "0")),
        Some((hook, &split, "0")),
        "test result: ok. 3 passed",
        "0",
    )?;
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert_eq!(ran.summary, "");

    // An ignored run of the named test leaves cargo green but proves
    // nothing.
    let ignored =
        format!("test {hook} ... ignored\n\ntest result: ok. 0 passed; 0 failed; 1 ignored");
    let ran = jail_rows(
        lane,
        Some(binary),
        Some((setup, &setup_ok, "0")),
        Some((hook, &ignored, "0")),
        "test result: ok. 3 passed",
        "0",
    )?;
    assert_eq!(ran.code, Some(1), "{}", ran.stderr);
    assert_eq!(ran.summary, format!("library failed: {hook} did not run\n"));
    Ok(())
}

#[test]
fn workflow_gate_jail_lanes_keep_one_rust_cache_key_per_leg() -> Result<()> {
    let gate = workflow("gate.yaml")?;
    let legs = GATE_JOBS
        .iter()
        .map(|(name, _)| *name)
        .chain([JAIL_JOB, EMULATED_JOB]);
    for name in legs {
        let cache = uses(job(&gate, name)?, "Swatinem/rust-cache")?;
        assert_eq!(cache.len(), 1, "{name} restores one cache");
        // Without a shared key the action keys the cache on the job and
        // the runner's operating system.
        let shared = cache[0]
            .as_mapping_get("with")
            .and_then(|with| with.as_mapping_get("shared-key"));
        assert!(shared.is_none(), "{name} shares its cache key");
    }
    Ok(())
}

/// The log libtest prints when each test of `failed` fails, ending with its
/// list of failed tests.
#[cfg(target_os = "linux")]
fn red_log(failed: &[&str]) -> String {
    let each = |line: fn(&str) -> String| failed.iter().map(|name| line(name)).collect::<String>();
    format!(
        "{}\nfailures:\n\n{}\nfailures:\n{}\ntest result: FAILED. 0 passed; {} failed",
        each(|name| format!("test {name} ... FAILED\n")),
        each(|name| format!("---- {name} stdout ----\n    output\n\n")),
        each(|name| format!("    {name}\n")),
        failed.len()
    )
}

#[cfg(target_os = "linux")]
#[test]
fn workflow_gate_jail_lanes_report_the_failing_row_tests_of_each_lane() -> Result<()> {
    let (setup_lane, filter) = SETUP_JAIL_ROW;
    let (hook_lane, hook_filter) = HOOK_JAIL_ROW;
    let setup_ok = format!("test {filter} ... ok\n\ntest result: ok. 1 passed");
    let hook_ok = format!("test {hook_filter} ... ok\n\ntest result: ok. 1 passed");
    for (name, binary, _, [rows, jail_off]) in JAIL_LANES {
        // The setup and hook rows pass here, so only the rows decide.
        let setup = (name == setup_lane).then_some((filter, setup_ok.as_str(), "0"));
        let hook = (name == hook_lane).then_some((hook_filter, hook_ok.as_str(), "0"));
        let passed = jail_rows(
            name,
            Some(binary),
            setup,
            hook,
            "test result: ok. 3 passed; 0 failed",
            "0",
        )?;
        assert_eq!(passed.code, Some(0), "{name}: {}", passed.stderr);
        assert_eq!(passed.summary, "", "{name}");

        let one = format!("test {jail_off} ... ok\n{}", red_log(&[rows]));
        let ran = jail_rows(name, Some(binary), setup, hook, &one, "101")?;
        assert_eq!(ran.code, Some(101), "{name}");
        assert_eq!(ran.summary, format!("{binary} failed: {rows}\n"));

        let both = red_log(&[rows, jail_off]);
        let ran = jail_rows(name, Some(binary), setup, hook, &both, "101")?;
        assert_eq!(ran.code, Some(101), "{name}");
        assert_eq!(
            ran.summary,
            format!("{binary} failed: {rows}, {jail_off}\n")
        );

        // The build failed: no row ran, and the summary says so.
        let ran = jail_rows(
            name,
            Some(binary),
            setup,
            hook,
            "error: could not compile `eawf-hub`",
            "101",
        )?;
        assert_eq!(ran.code, Some(101), "{name}");
        assert_eq!(
            ran.summary,
            format!("{binary} failed: no row test reported a result\n")
        );
    }

    // A red setup jail row fails the step after green rows, and beside red
    // rows each run names its own failing test.
    let (_, binary, _, [rows, _]) = JAIL_LANES[0];
    let red = red_log(&[filter]);
    let setup = Some((filter, red.as_str(), "101"));
    let hook = Some((hook_filter, hook_ok.as_str(), "0"));
    let ran = jail_rows(
        setup_lane,
        Some(binary),
        setup,
        hook,
        "test result: ok. 3 passed",
        "0",
    )?;
    assert_eq!(ran.code, Some(101));
    assert_eq!(ran.summary, format!("e2e failed: {filter}\n"));

    let one = red_log(&[rows]);
    let ran = jail_rows(setup_lane, Some(binary), setup, hook, &one, "101")?;
    assert_eq!(ran.code, Some(101));
    assert_eq!(
        ran.summary,
        format!("{binary} failed: {rows}\ne2e failed: {filter}\n")
    );

    // Red library rows fail the step after green rows and a green setup
    // row, and name the failing tests of both crates, also one whose result
    // a build's output split from its name.
    let jailed = "linux::tests::backend_probe_live_passes_on_this_host";
    let red_hook = format!(
        "{}\n\n{}",
        red_log(&[hook_filter]).replacen(
            " ... FAILED",
            " ...     Finished `test` profile [unoptimized + debuginfo] target(s) in 0.06s\nFAILED",
            1
        ),
        red_log(&[jailed])
    );
    let ran = jail_rows(
        hook_lane,
        Some(binary),
        Some((filter, setup_ok.as_str(), "0")),
        Some((hook_filter, red_hook.as_str(), "101")),
        "test result: ok. 3 passed",
        "0",
    )?;
    assert_eq!(ran.code, Some(101));
    assert_eq!(
        ran.summary,
        format!("library failed: {hook_filter}, {jailed}\n")
    );
    Ok(())
}

// The Node lane: the TypeScript worker on the fast lane and every gate and
// nightly test leg.

/// The jobs that build and test the worker, by workflow.
const NODE_JOBS: [(&str, &str); 7] = [
    ("ci.yaml", "fast-linux"),
    ("gate.yaml", "gate-linux"),
    ("gate.yaml", "gate-macos"),
    ("gate.yaml", "gate-windows"),
    ("nightly.yaml", "nightly-linux"),
    ("nightly.yaml", "nightly-macos"),
    ("nightly.yaml", "nightly-windows"),
];

/// The lockfile the npm cache is keyed on.
const WORKER_LOCKFILE: &str = "worker/claude/package-lock.json";

/// The Node version the worker package declares as its floor, the oldest
/// its lockfile installs on: the `>=` bound of `engines.node`, which the
/// lockfile's root entry repeats.
fn worker_node_floor() -> Result<String> {
    let read = |name: &str| -> Result<serde_json::Value> {
        let path = workspace_root()?.join("worker/claude").join(name);
        let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        Ok(serde_json::from_str(&text)?)
    };
    let package = read("package.json")?;
    let lock = read("package-lock.json")?;
    let declared = package["engines"]["node"]
        .as_str()
        .context("package.json declares engines.node")?;
    anyhow::ensure!(
        lock["packages"][""]["engines"]["node"] == declared,
        "the lockfile root repeats engines.node {declared}"
    );
    Ok(declared
        .strip_prefix(">=")
        .with_context(|| format!("engines.node {declared} is a >= bound"))?
        .trim()
        .to_owned())
}

/// A string that names a provider login or a secret: a secrets context, a
/// provider credential variable or a login command.
fn login_or_secret() -> Result<Regex> {
    Ok(Regex::new(
        r"secrets\.|\b(ANTHROPIC_API_KEY|ANTHROPIC_AUTH_TOKEN|CLAUDE_CODE_OAUTH_TOKEN|OPENAI_API_KEY|CODEX_API_KEY)\b|\b(claude|codex)\s+(login|setup-token)\b|\bnpm\s+login\b",
    )?)
}

#[test]
fn workflow_node_lane_installs_the_worker_floor_with_its_npm_cache_on_every_leg() -> Result<()> {
    let floor = worker_node_floor()?;
    for (file, name) in NODE_JOBS {
        let workflow = workflow(file)?;
        let job = job(&workflow, name)?;
        let setup = uses(job, "actions/setup-node")?;
        assert_eq!(setup.len(), 1, "{name} installs Node once");
        let with = setup[0]
            .as_mapping_get("with")
            .with_context(|| format!("{name} configures setup-node"))?;
        assert_eq!(
            text(with, "node-version"),
            Some(floor.as_str()),
            "{name} tests on the oldest Node the worker supports"
        );
        assert_eq!(text(with, "cache"), Some("npm"), "{name}");
        assert_eq!(
            text(with, "cache-dependency-path"),
            Some(WORKER_LOCKFILE),
            "{name}"
        );
    }
    Ok(())
}

#[test]
fn workflow_node_lane_pins_setup_node_by_commit_sha_with_its_tag() -> Result<()> {
    let pinned = Regex::new(r"^actions/setup-node@[0-9a-f]{40}$")?;
    for unpinned in [
        "actions/setup-node@v7",
        "actions/setup-node@v7.2.0",
        "actions/setup-node@8fccf15",
    ] {
        assert!(!pinned.is_match(unpinned), "{unpinned}");
    }
    let tagged = Regex::new(r"^\s*- uses: actions/setup-node@[0-9a-f]{40} # v\d+\.\d+\.\d+$")?;
    for file in ["ci.yaml", "gate.yaml", "nightly.yaml"] {
        let workflow = workflow(file)?;
        for (job_file, name) in NODE_JOBS {
            if job_file != file {
                continue;
            }
            let setup = uses(job(&workflow, name)?, "actions/setup-node")?;
            assert!(!setup.is_empty(), "{name} installs Node");
            for step in setup {
                let action = text(step, "uses").context("the step uses an action")?;
                assert!(pinned.is_match(action), "{name} pins {action}");
            }
        }
        let source = fs::read_to_string(workspace_root()?.join(".github/workflows").join(file))?;
        for line in source
            .lines()
            .filter(|line| line.contains("actions/setup-node@"))
        {
            assert!(
                tagged.is_match(line),
                "{file} names the release tag: {line}"
            );
        }
    }
    Ok(())
}

#[test]
fn workflow_node_lane_runs_the_worker_recipe_before_the_tests_without_a_login() -> Result<()> {
    let detector = login_or_secret()?;
    for named in [
        "${{ secrets.ANTHROPIC_API_KEY }}",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "claude setup-token",
        "codex login --with-api-key",
    ] {
        assert!(detector.is_match(named), "{named}");
    }
    for plain in ["just worker-test", "worker/claude/package-lock.json", "npm"] {
        assert!(!detector.is_match(plain), "{plain}");
    }

    for (file, name) in NODE_JOBS {
        let workflow = workflow(file)?;
        let job = job(&workflow, name)?;
        assert_eq!(
            text(step(job, "worker")?, "run"),
            Some("just worker-test"),
            "{name}"
        );
        // The xtask worker tests in the suite need Node as well, so Node
        // comes before the worker step and both before the tests.
        let node = steps(job)?
            .iter()
            .position(|step| {
                text(step, "uses").is_some_and(|action| action.starts_with("actions/setup-node@"))
            })
            .with_context(|| format!("{name} installs Node"))?;
        assert!(node < step_index(job, "worker")?, "{name}");
        assert!(
            step_index(job, "worker")? < step_index(job, "test")?,
            "{name}"
        );

        let mut values = Vec::new();
        strings(job, &mut values);
        for value in values {
            assert!(!detector.is_match(value), "{name} names {value}");
        }
    }

    let recipes = recipes()?;
    let worker = recipes
        .get("worker-test")
        .context("the worker-test recipe")?;
    for line in &worker.body {
        assert!(!detector.is_match(line), "worker-test runs {line}");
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

/// The tools `job` installs through install-action.
fn installed_tools(job: &YamlOwned) -> Result<BTreeSet<&str>> {
    let install = uses(job, "taiki-e/install-action")?;
    let with = install
        .first()
        .and_then(|step| step.as_mapping_get("with"))
        .context("the job installs its tools")?;
    Ok(text(with, "tool")
        .context("the step names its tools")?
        .split(',')
        .collect())
}

/// A nightly test job runs the suite of its gate job, so it needs every
/// set-up step the gate job takes before it. Left out are the steps and
/// tools of the gate's other checks.
#[test]
fn workflow_recipes_nightly_test_jobs_set_up_what_their_gate_job_does() -> Result<()> {
    let (gate, nightly) = (workflow("gate.yaml")?, workflow("nightly.yaml")?);
    for (gate_name, image) in GATE_JOBS {
        let name = gate_name.replace("gate-", "nightly-");
        let (gated, night) = (job(&gate, gate_name)?, job(&nightly, &name)?);
        assert_eq!(text(night, "runs-on"), Some(image), "{name}");
        let env = night
            .as_mapping_get("env")
            .with_context(|| format!("{name} sets its environment"))?;
        assert_eq!(text(env, "NEXTEST_PROFILE"), Some("nightly"), "{name}");
        assert_eq!(text(env, "PROPTEST_CASES"), Some("10000"), "{name}");
        assert!(!continues_on_error(night), "{name}");
        for step in steps(night)? {
            assert!(
                !continues_on_error(step),
                "{name} passes over a failing step"
            );
        }
        let mut last = None;
        for wanted in &steps(gated)?[..step_index(gated, "test")? + 1] {
            let same = match (text(wanted, "uses"), text(wanted, "name")) {
                // The nightly run checks out dev and saves no cache.
                (Some(action), _) => steps(night)?.iter().position(|step| {
                    text(step, "uses") == Some(action)
                        && (!action.starts_with("actions/setup-node@") || step == wanted)
                }),
                (None, Some("supply chain" | "toolchain")) => continue,
                (None, _) => steps(night)?.iter().position(|step| step == wanted),
            };
            assert!(same.is_some(), "{name} lacks {wanted:?}");
            assert!(same > last, "{name} takes {wanted:?} too early");
            last = same;
        }
        let missing: Vec<&str> = installed_tools(gated)?
            .difference(&installed_tools(night)?)
            .copied()
            .filter(|tool| !["cargo-deny", "cargo-llvm-cov"].contains(tool))
            .collect();
        assert_eq!(missing, Vec::<&str>::new(), "{name}");
        assert!(
            text(step(night, "toolchain")?, "run")
                .is_some_and(|run| run.starts_with("rustup toolchain install")),
            "{name}"
        );
    }
    Ok(())
}

/// The `timeout-minutes` of the release job `name`.
fn release_timeout(name: &str) -> Result<i64> {
    job(&workflow("release.yaml")?, name)?
        .as_mapping_get("timeout-minutes")
        .and_then(YamlOwned::as_integer)
        .with_context(|| format!("{name} has a timeout"))
}

#[test]
fn release_npm_wait_lasts_40_minutes_and_fits_the_job_timeouts() -> Result<()> {
    let script = fs::read_to_string(workspace_root()?.join("scripts/npm-wait.sh"))?;
    assert!(script.contains("limit=${NPM_WAIT_LIMIT:-2400}"));
    assert!(script.contains("interval=${NPM_WAIT_INTERVAL:-30}"));
    // The smoke job may spend 20 more minutes in its install retries.
    assert!(release_timeout("publish-npm")? >= 50);
    assert!(release_timeout("smoke")? >= 70);
    Ok(())
}

#[test]
fn release_npm_wait_runs_from_a_checkout_that_precedes_every_other_step() -> Result<()> {
    let release = workflow("release.yaml")?;
    for name in ["publish-npm", "smoke"] {
        // A later checkout would delete the downloaded assets.
        let first = steps(job(&release, name)?)?.first().context("a step")?;
        assert!(
            text(first, "uses").is_some_and(|action| action.starts_with("actions/checkout@")),
            "{name} starts with {first:?}"
        );
        let persists = first
            .as_mapping_get("with")
            .and_then(|with| with.as_mapping_get("persist-credentials"))
            .and_then(YamlOwned::as_bool);
        assert_eq!(persists, Some(false), "{name} keeps its token in git");
    }
    let smoke = job(&release, "smoke")?;
    assert!(step_index(smoke, "npm wait")? < step_index(smoke, "npm")?);
    Ok(())
}

#[cfg(unix)]
mod npm_wait {
    //! The publish step of publish-npm and the npm wait step of smoke, run
    //! against a stand-in npm that takes uploads and serves them late.

    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output, Stdio};

    use anyhow::{Context, Result, ensure};
    use tempfile::TempDir;

    use super::{job, step, text, workflow, workspace_root};

    const VERSION: &str = "0.1.0-dev.1";
    const MAIN: &str = "eawf";
    const PLATFORMS: [&str; 4] = [
        "eawf-darwin-arm64",
        "eawf-linux-arm64",
        "eawf-linux-x64",
        "eawf-win32-x64",
    ];

    /// An npm whose registry is the folder `$FAKE_REGISTRY`, with files per
    /// package: `<package>.uploaded` holds the integrity of an accepted
    /// upload and `<package>.pending` how many more views get not-found. The
    /// file `slow` holds the seconds each view takes.
    const FAKE_NPM: &str = r#"#!/usr/bin/env bash
set -euo pipefail
cd "$FAKE_REGISTRY"
case "$1" in
  view)
    [ "$3" = dist.integrity ] || exit 2
    echo "$*" >> views
    [ ! -f slow ] || sleep "$(cat slow)"
    package=${2#@elementarno/}
    package=${package%@*}
    pending=$(cat "$package.pending" 2>/dev/null || echo 0)
    if [ ! -f "$package.uploaded" ] || [ "$pending" -gt 0 ]; then
      [ ! -f "$package.uploaded" ] || echo $((pending - 1)) > "$package.pending"
      echo "not-found $package" >> calls
      echo "npm error code E404" >&2
      exit 1
    fi
    echo "served $package" >> calls
    cat "$package.uploaded"
    ;;
  publish)
    package=$(basename "$2" .tgz)
    echo "publish $package" >> calls
    if [ -f "$package.refused" ]; then
      echo "npm error code E403" >&2
      exit 1
    fi
    if [ -f "$package.uploaded" ]; then
      echo "npm error code E409" >&2
      echo "npm error 409 Conflict - a staged version of this package exists" >&2
      exit 1
    fi
    cp "$package.integrity" "$package.uploaded"
    ;;
  *) echo "fake npm: unexpected call: $*" >&2; exit 2 ;;
esac
"#;

    /// A clock that stands still but for the sleeps of the scripts, so the
    /// limit of a wait passes after the same answers however slow the host
    /// is. `$FAKE_REGISTRY/clock` holds its seconds.
    const FAKE_DATE: &str = r#"#!/bin/sh
[ "$*" = +%s ] || { echo "fake date: unexpected call: $*" >&2; exit 2; }
cat "$FAKE_REGISTRY/clock"
"#;

    /// Moves the clock of [`FAKE_DATE`] by its argument and returns at once.
    const FAKE_SLEEP: &str = r#"#!/bin/sh
echo $(($(cat "$FAKE_REGISTRY/clock") + $1)) > "$FAKE_REGISTRY/clock.next"
mv "$FAKE_REGISTRY/clock.next" "$FAKE_REGISTRY/clock"
"#;

    /// Runs `program` in `cwd` and returns its standard output.
    fn output_of(program: &str, args: &[&str], cwd: &Path) -> Result<String> {
        let output = Command::new(program).args(args).current_dir(cwd).output()?;
        ensure!(output.status.success(), "{program} {args:?}: {output:?}");
        Ok(String::from_utf8(output.stdout)?)
    }

    /// The release's assets, the stand-in registry and the job's folder.
    struct Fixture {
        scratch: TempDir,
    }

    impl Fixture {
        /// A release none of whose packages is uploaded yet.
        fn new() -> Result<Self> {
            let fixture = Self {
                scratch: tempfile::tempdir()?,
            };
            for folder in ["bin", "registry", "work/assets", "work/scripts", "package"] {
                fs::create_dir_all(fixture.path(folder))?;
            }
            for (tool, script) in [
                ("npm", FAKE_NPM),
                ("date", FAKE_DATE),
                ("sleep", FAKE_SLEEP),
                (
                    "gh",
                    "#!/bin/sh\nmkdir release && cp assets/release-manifest.json release/\n",
                ),
            ] {
                let path = fixture.path("bin").join(tool);
                fs::write(&path, script)?;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
            }
            fs::write(fixture.path("registry/clock"), "1000\n")?;
            fs::copy(
                workspace_root()?.join("scripts/npm-wait.sh"),
                fixture.path("work/scripts/npm-wait.sh"),
            )?;
            let root = fixture.scratch.path();
            let mut listed = Vec::new();
            for package in PLATFORMS.into_iter().chain([MAIN]) {
                let name = format!("@elementarno/{package}");
                let json = serde_json::json!({"name": name, "version": VERSION});
                fs::write(root.join("package/package.json"), json.to_string())?;
                let tarball = format!("work/assets/{package}.tgz");
                output_of("tar", &["-czf", &tarball, "package"], root)?;
                let digest = output_of(
                    "sh",
                    &[
                        "-c",
                        "openssl dgst -sha512 -binary \"$1\" | openssl base64 -A",
                        "sh",
                        &tarball,
                    ],
                    root,
                )?;
                let integrity = format!("sha512-{digest}");
                fixture.set(package, "integrity", &integrity)?;
                listed.push(serde_json::json!({
                    "name": name,
                    "version": VERSION,
                    "tarball": format!("{package}.tgz"),
                    "integrity": integrity,
                }));
            }
            let manifest =
                serde_json::json!({"channel": "prerelease", "version": VERSION, "npm": listed});
            fs::write(
                root.join("work/assets/release-manifest.json"),
                manifest.to_string(),
            )?;
            Ok(fixture)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.scratch.path().join(name)
        }

        /// Writes the registry's file `<package>.<kind>`.
        fn set(&self, package: &str, kind: &str, value: &str) -> Result<()> {
            let file = self.path("registry").join(format!("{package}.{kind}"));
            Ok(fs::write(file, format!("{value}\n"))?)
        }

        /// Has the registry hold `package` as uploaded already.
        fn upload(&self, package: &str) -> Result<()> {
            let registry = self.path("registry");
            fs::copy(
                registry.join(format!("{package}.integrity")),
                registry.join(format!("{package}.uploaded")),
            )?;
            Ok(())
        }

        /// Runs the step `name` of the release job `job_name`, which polls
        /// each second and gives up after `limit` seconds, both of the
        /// stand-in clock.
        fn run(&self, job_name: &str, name: &str, limit: &str) -> Result<Output> {
            let release = workflow("release.yaml")?;
            let script =
                text(step(job(&release, job_name)?, name)?, "run").context("a run script")?;
            let mut path = vec![self.path("bin")];
            path.extend(std::env::split_paths(
                &std::env::var_os("PATH").unwrap_or_default(),
            ));
            Ok(Command::new("bash")
                .args(["--noprofile", "--norc", "-eo", "pipefail", "-c", script])
                .current_dir(self.path("work"))
                .env("PATH", std::env::join_paths(path)?)
                .env("FAKE_REGISTRY", self.path("registry"))
                .env("GITHUB_REPOSITORY", "fixture/eawf")
                .env("RUNNER_TEMP", self.scratch.path())
                .env("VERSION", VERSION)
                .env("NPM_WAIT_INTERVAL", "1")
                .env("NPM_WAIT_LIMIT", limit)
                .output()?)
        }

        /// The calls the registry answered, in order.
        fn calls(&self) -> Result<Vec<String>> {
            Ok(fs::read_to_string(self.path("registry/calls"))?
                .lines()
                .map(str::to_owned)
                .collect())
        }

        /// How often the registry answered `call`.
        fn count(&self, call: &str) -> Result<usize> {
            Ok(self.calls()?.iter().filter(|made| *made == call).count())
        }
    }

    #[test]
    fn release_publish_waits_for_every_platform_package_before_the_main_one() -> Result<()> {
        let fixture = Fixture::new()?;
        // One package is served from an earlier run, one is staged by it,
        // and two are new, of which one is served late.
        let [served, staged, new, late] = PLATFORMS;
        fixture.upload(served)?;
        fixture.upload(staged)?;
        fixture.set(staged, "pending", "2")?;
        fixture.set(late, "pending", "2")?;

        let ran = fixture.run("publish-npm", "publish", "60")?;
        ensure!(ran.status.success(), "{ran:?}");
        let calls = fixture.calls()?;
        let main = calls
            .iter()
            .position(|call| *call == format!("publish {MAIN}"))
            .context("the main package is published")?;
        for package in PLATFORMS {
            ensure!(
                calls[..main].contains(&format!("served {package}")),
                "{package} is not served before the main package: {calls:?}"
            );
        }
        ensure!(fixture.count(&format!("publish {served}"))? == 0);
        for package in [staged, new, late, MAIN] {
            ensure!(fixture.count(&format!("publish {package}"))? == 1);
        }
        ensure!(fixture.count(&format!("not-found {staged}"))? == 2);

        // Started again, it finds everything served and publishes nothing.
        fs::remove_file(fixture.path("registry/calls"))?;
        let ran = fixture.run("publish-npm", "publish", "60")?;
        ensure!(ran.status.success(), "{ran:?}");
        ensure!(
            !fixture
                .calls()?
                .iter()
                .any(|call| call.starts_with("publish "))
        );
        Ok(())
    }

    #[test]
    fn release_publish_fails_at_its_limit_without_the_main_package() -> Result<()> {
        let fixture = Fixture::new()?;
        fixture.set(PLATFORMS[2], "pending", "1000")?;
        let ran = fixture.run("publish-npm", "publish", "3")?;
        ensure!(ran.status.code() == Some(1), "{ran:?}");
        let printed = String::from_utf8(ran.stdout)?;
        ensure!(
            printed.contains(&format!(
                "::error::npm does not serve @elementarno/{}@{VERSION} after 3 seconds",
                PLATFORMS[2]
            )),
            "{printed}"
        );
        ensure!(fixture.count(&format!("publish {MAIN}"))? == 0);
        Ok(())
    }

    #[test]
    fn release_publish_fails_at_once_on_a_different_integrity() -> Result<()> {
        let fixture = Fixture::new()?;
        // This package would hold the wait to its limit.
        fixture.set(PLATFORMS[0], "pending", "100000")?;
        fixture.set(PLATFORMS[1], "uploaded", "sha512-other")?;
        // Not found before the publish, so only the wait can see it.
        fixture.set(PLATFORMS[1], "pending", "1")?;
        let ran = fixture.run("publish-npm", "publish", "3600")?;
        ensure!(ran.status.code() == Some(1), "{ran:?}");
        let printed = String::from_utf8(ran.stdout)?;
        ensure!(printed.contains("different integrity"), "{printed}");
        ensure!(fixture.count(&format!("served {}", PLATFORMS[1]))? == 1);
        ensure!(fixture.count(&format!("publish {MAIN}"))? == 0);
        Ok(())
    }

    #[test]
    fn release_publish_fails_on_an_upload_refused_for_another_reason() -> Result<()> {
        let fixture = Fixture::new()?;
        fixture.set(PLATFORMS[3], "refused", "yes")?;
        let ran = fixture.run("publish-npm", "publish", "60")?;
        ensure!(ran.status.code() == Some(1), "{ran:?}");
        ensure!(
            String::from_utf8_lossy(&ran.stdout).contains("E403"),
            "npm's answer is lost: {ran:?}"
        );
        ensure!(fixture.count(&format!("publish {MAIN}"))? == 0);
        Ok(())
    }

    #[test]
    fn release_smoke_waits_for_all_packages_before_the_npm_install() -> Result<()> {
        let fixture = Fixture::new()?;
        for package in PLATFORMS {
            fixture.upload(package)?;
        }
        let ran = fixture.run("smoke", "npm wait", "1")?;
        ensure!(ran.status.code() == Some(1), "{ran:?}");
        ensure!(fixture.count(&format!("served {}", PLATFORMS[0]))? == 1);

        fs::remove_dir_all(fixture.path("work/release"))?;
        fixture.upload(MAIN)?;
        fixture.set(MAIN, "pending", "1")?;
        fixture.set(PLATFORMS[3], "pending", "2")?;
        let ran = fixture.run("smoke", "npm wait", "60")?;
        ensure!(ran.status.success(), "{ran:?}");
        ensure!(fixture.count(&format!("served {MAIN}"))? == 1);
        ensure!(fixture.count(&format!("served {}", PLATFORMS[3]))? == 2);
        Ok(())
    }

    #[test]
    fn npm_wait_ends_at_its_limit_within_a_round_of_slow_answers() -> Result<()> {
        let fixture = Fixture::new()?;
        fs::write(fixture.path("registry/slow"), "2")?;
        let ran = fixture.run("smoke", "npm wait", "3")?;
        ensure!(ran.status.code() == Some(1), "{ran:?}");
        // The limit passes during the second answer of the first round.
        let views = fs::read_to_string(fixture.path("registry/views"))?;
        ensure!(views.lines().count() <= 2, "{views}");
        ensure!(
            views
                .lines()
                .all(|view| view.ends_with(" --fetch-timeout=20000 --fetch-retries=0")),
            "{views}"
        );
        let printed = String::from_utf8(ran.stdout)?;
        let error = printed
            .lines()
            .find(|line| line.starts_with("::error::npm does not serve "))
            .context("the error names what is missing")?;
        for package in PLATFORMS.into_iter().chain([MAIN]) {
            ensure!(
                error.contains(&format!("@elementarno/{package}@{VERSION}")),
                "{error}"
            );
        }
        Ok(())
    }

    #[test]
    fn npm_wait_refuses_an_empty_package_list_and_reads_windows_line_ends() -> Result<()> {
        let fixture = Fixture::new()?;
        fixture.upload(MAIN)?;
        let integrity = fs::read_to_string(fixture.path("registry/eawf.integrity"))?;
        let line = format!("@elementarno/{MAIN}@{VERSION} {}\r\n", integrity.trim());
        let path = format!(
            "{}:{}",
            fixture.path("bin").display(),
            std::env::var("PATH")?
        );
        for (input, code) in [("", 2), ("\n", 2), (line.as_str(), 0)] {
            let mut child = Command::new("sh")
                .arg(workspace_root()?.join("scripts/npm-wait.sh"))
                .env("PATH", &path)
                .env("FAKE_REGISTRY", fixture.path("registry"))
                .env("NPM_WAIT_LIMIT", "0")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()?;
            child
                .stdin
                .take()
                .context("a pipe")?
                .write_all(input.as_bytes())?;
            ensure!(child.wait()?.code() == Some(code), "{input:?}");
        }
        Ok(())
    }
}
