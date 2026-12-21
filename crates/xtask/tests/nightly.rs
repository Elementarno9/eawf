//! The nightly scale job of `nightly.yaml`: it doubles the committed
//! 0.7.4 seed tree, imports the doubled tree as a shadow and runs hub perf
//! checks 1, 2, 3, 6 and 7 against that shadow, every step through a just
//! recipe, and no required check waits on it.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use regex::Regex;
use saphyr::{LoadableYamlNode, YamlOwned};

/// The job under test.
const JOB: &str = "nightly-scale";

/// The hub checks the job measures against the doubled tree.
const CHECKS: [&str; 5] = ["1", "2", "3", "6", "7"];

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

fn steps(job: &YamlOwned) -> Result<&[YamlOwned]> {
    job.as_mapping_get("steps")
        .and_then(YamlOwned::as_sequence)
        .map(Vec::as_slice)
        .context("the job has a steps list")
}

/// The position and step of the only step of `job` whose script runs the
/// just recipe `recipe`.
fn recipe_step<'a>(job: &'a YamlOwned, recipe: &str) -> Result<(usize, &'a YamlOwned)> {
    let call = Regex::new(&format!(r"(^|\s)just {}(\s|$)", regex::escape(recipe)))?;
    let found: Vec<(usize, &YamlOwned)> = steps(job)?
        .iter()
        .enumerate()
        .filter(|(_, step)| text(step, "run").is_some_and(|run| call.is_match(run)))
        .collect();
    match found.as_slice() {
        [one] => Ok(*one),
        _ => anyhow::bail!("{} steps run just {recipe}", found.len()),
    }
}

/// The variable `name` of the `env` mapping of `node`.
fn env<'a>(node: &'a YamlOwned, name: &str) -> Option<&'a str> {
    node.as_mapping_get("env").and_then(|env| text(env, name))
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

/// The body lines of the justfile recipe `name`, trimmed.
fn recipe(name: &str) -> Result<Vec<String>> {
    let text = fs::read_to_string(workspace_root()?.join("justfile"))?;
    let mut lines = text.lines().skip_while(|line| {
        line.split([' ', ':'])
            .next()
            .is_none_or(|head| head != name || line.starts_with(' '))
    });
    lines
        .next()
        .with_context(|| format!("the justfile defines {name}"))?;
    Ok(lines
        .map_while(|line| line.strip_prefix("    "))
        .map(|line| line.trim().to_owned())
        .collect())
}

#[test]
fn nightly_scale_job_runs_the_generator_import_and_perf_checks_through_just() -> Result<()> {
    let nightly = workflow("nightly.yaml")?;
    let scale = job(&nightly, JOB)?;
    assert!(
        text(scale, "runs-on").is_some_and(|image| image.starts_with("ubuntu-")),
        "{JOB} runs on Linux"
    );
    assert_eq!(text(scale, "needs"), Some("nightly-plan"));
    assert_eq!(
        text(scale, "if"),
        Some("needs.nightly-plan.outputs.has_workspace == 'true'")
    );

    let cargo = Regex::new(r"(?m)(^|[\s;&|(`])cargo(\s|$)")?;
    for step in steps(scale)? {
        if let Some(run) = text(step, "run") {
            assert!(!cargo.is_match(run), "a step calls cargo directly: {run}");
        }
    }

    let (seed_at, seed) = steps(scale)?
        .iter()
        .enumerate()
        .find(|(_, step)| text(step, "run").is_some_and(|run| run.contains("tar -xzf")))
        .context("a step unpacks the seed tree")?;
    let archive = env(scale, "SEED").context("the job names its seed archive")?;
    assert!(
        workspace_root()?.join(archive).is_file(),
        "the seed {archive} is committed"
    );
    assert!(text(seed, "run").is_some_and(|run| run.contains("\"$SEED\"")));

    let (fixture_at, fixture) = recipe_step(scale, "scale-fixture")?;
    let run = text(fixture, "run").context("the fixture step runs a script")?;
    // A doubled tree inside the checkout would be read as the checkout's
    // own tree, so it is written under the runner's temporary folder.
    assert!(
        run.contains("--from \"$RUNNER_TEMP/") && run.contains("--out \"$RUNNER_TEMP/"),
        "{run}"
    );

    let (import_at, import) = recipe_step(scale, "import-shadow")?;
    let home = env(import, "EAWF_HOME").context("the import names its hub home")?;
    assert!(home.starts_with("${{ runner.temp }}/"), "{home}");

    let (perf_at, perf) = recipe_step(scale, "perf")?;
    assert_eq!(
        env(perf, "EAWF_PERF_TREE").map(str::to_owned),
        Some(format!("{home}/shadow/EAWF")),
        "check 2 measures the doubled shadow"
    );
    assert_eq!(
        env(perf, "EAWF_HOME"),
        None,
        "the probes keep their own homes"
    );
    let run = text(perf, "run").context("the perf step runs a script")?;
    let checks: BTreeSet<&str> = Regex::new(r"--check (\d+)")?
        .captures_iter(run)
        .filter_map(|found| found.get(1).map(|number| number.as_str()))
        .collect();
    assert_eq!(checks, CHECKS.into_iter().collect());
    assert!(
        seed_at < fixture_at && fixture_at < import_at && import_at < perf_at,
        "seed, fixture, import, then perf"
    );

    assert_eq!(
        recipe("scale-fixture")?,
        ["cargo run --locked --release -p eawf-testkit --bin scale-fixture -- \"$@\""]
    );
    assert_eq!(
        recipe("import-shadow")?,
        ["cargo run --locked --release -p eawf-cli --bin eawf -- import --shadow --repo \"$1\""]
    );
    assert_eq!(recipe("perf")?, ["cargo xtask perf \"$@\""]);
    Ok(())
}

#[test]
fn nightly_scale_job_backs_no_required_check_and_its_perf_rows_only_report() -> Result<()> {
    let nightly = workflow("nightly.yaml")?;
    let scale = job(&nightly, JOB)?;
    let (_, perf) = recipe_step(scale, "perf")?;
    assert_eq!(
        perf.as_mapping_get("continue-on-error")
            .and_then(YamlOwned::as_bool),
        Some(true),
        "a hosted perf row reports only"
    );

    for name in ["ci.yaml", "gate.yaml", "release.yaml"] {
        let parsed = workflow(name)?;
        let mut values = Vec::new();
        strings(&parsed, &mut values);
        assert!(
            !values.iter().any(|value| value.contains(JOB)),
            "{name} names {JOB}"
        );
    }
    let jobs = nightly
        .as_mapping_get("jobs")
        .and_then(YamlOwned::as_mapping)
        .context("nightly.yaml has jobs")?;
    for (name, other) in jobs {
        let mut needs = Vec::new();
        if let Some(node) = other.as_mapping_get("needs") {
            strings(node, &mut needs);
        }
        assert!(!needs.contains(&JOB), "{name:?} needs {JOB}");
    }
    Ok(())
}
