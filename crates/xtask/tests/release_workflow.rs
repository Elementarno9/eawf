//! The release workflow against its contract: the triggers and permissions,
//! and the prepare, publish-npm and smoke jobs.
//!
//! The workflow is parsed as YAML. Its bash step scripts are run as the
//! runner's `shell: bash` runs them, with stand-ins for gh, just, cargo,
//! npm, rustup and sleep ahead of PATH, on fixture release files that the
//! real `dist-manifest` verb lists. The prepare and publish-npm scripts run
//! on Linux only, where those jobs run: they use GNU bash and tools that
//! macOS and Windows lack. The smoke job's sh steps run on every Unix host,
//! as the job does. The Windows install check runs under PowerShell on the
//! hosted image only, so its script is checked as text.

#[cfg(target_os = "linux")]
mod common;

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use eawf_release::notes::WINDOWS_NOTICE;
use regex::Regex;
use saphyr::{LoadableYamlNode, YamlOwned};

/// The condition of the prepare job: a successful gate run of a push to
/// this repository.
const PREPARE_IF: &str = "github.event_name == 'workflow_run' \
    && github.event.workflow_run.conclusion == 'success' \
    && github.event.workflow_run.event == 'push' \
    && github.event.workflow_run.head_repository.full_name == github.repository";

/// The condition of the publish-npm job.
const PUBLISH_IF: &str =
    "github.event_name == 'release' || github.event_name == 'workflow_dispatch'";

/// The hosted images the smoke job installs on.
const SMOKE_IMAGES: [&str; 4] = [
    "ubuntu-24.04",
    "ubuntu-24.04-arm",
    "macos-15",
    "windows-2025",
];

fn workspace_root() -> Result<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")
}

/// The text of `.github/workflows/<name>`.
fn workflow_text(name: &str) -> Result<String> {
    let path = workspace_root()?.join(".github/workflows").join(name);
    fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))
}

fn parse(text: &str) -> Result<YamlOwned> {
    YamlOwned::load_from_str(text)?
        .into_iter()
        .next()
        .context("the text holds a YAML document")
}

fn release() -> Result<YamlOwned> {
    parse(&workflow_text("release.yaml")?)
}

/// The name and text of every file under `.github/workflows`, sorted.
fn workflow_files() -> Result<Vec<(String, String)>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(workspace_root()?.join(".github/workflows"))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        files.push((name, fs::read_to_string(entry.path())?));
    }
    files.sort();
    Ok(files)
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

/// The keys of the mapping `node`, in document order.
fn keys(node: &YamlOwned) -> Vec<&str> {
    node.as_mapping()
        .map(|mapping| mapping.keys().filter_map(YamlOwned::as_str).collect())
        .unwrap_or_default()
}

/// The strings of the list at `key` of the mapping `node`.
fn list<'a>(node: &'a YamlOwned, key: &str) -> Vec<&'a str> {
    node.as_mapping_get(key)
        .and_then(YamlOwned::as_sequence)
        .map(|items| items.iter().filter_map(YamlOwned::as_str).collect())
        .unwrap_or_default()
}

/// The permissions of `node` as sorted `scope: access` pairs.
fn permissions(node: &YamlOwned) -> Result<Vec<(String, String)>> {
    let mapping = node
        .as_mapping_get("permissions")
        .and_then(YamlOwned::as_mapping)
        .context("permissions is a mapping")?;
    let mut pairs = mapping
        .iter()
        .map(|(scope, access)| {
            Ok((
                scope.as_str().context("a scope is a string")?.to_owned(),
                access.as_str().context("an access is a string")?.to_owned(),
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    pairs.sort();
    Ok(pairs)
}

fn steps(job: &YamlOwned) -> Result<&[YamlOwned]> {
    job.as_mapping_get("steps")
        .and_then(YamlOwned::as_sequence)
        .map(Vec::as_slice)
        .context("the job has a steps list")
}

/// The position of the step of `job` whose name or id is `key`.
fn step_index(job: &YamlOwned, key: &str) -> Result<usize> {
    steps(job)?
        .iter()
        .position(|step| text(step, "name") == Some(key) || text(step, "id") == Some(key))
        .with_context(|| format!("the job has a step named {key}"))
}

fn step<'a>(job: &'a YamlOwned, key: &str) -> Result<&'a YamlOwned> {
    Ok(&steps(job)?[step_index(job, key)?])
}

/// Every string in `node`, mapping keys included.
fn strings<'a>(node: &'a YamlOwned, out: &mut Vec<&'a str>) {
    if let Some(value) = node.as_str() {
        out.push(value);
    } else if let Some(items) = node.as_sequence() {
        for item in items {
            strings(item, out);
        }
    } else if let Some(mapping) = node.as_mapping() {
        for (key, value) in mapping {
            strings(key, out);
            strings(value, out);
        }
    }
}

fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Checks the triggers: the completed gate run of dev and main, a published
/// release and a manual start with a required version.
fn check_triggers(workflow: &YamlOwned, gate_name: &str) -> Result<()> {
    let on = workflow
        .as_mapping_get("on")
        .context("the workflow has triggers")?;
    ensure!(
        keys(on) == ["workflow_run", "release", "workflow_dispatch"],
        "the triggers are {:?}",
        keys(on)
    );
    let run = on.as_mapping_get("workflow_run").context("workflow_run")?;
    ensure!(
        keys(run) == ["workflows", "types", "branches"],
        "workflow_run is {:?}",
        keys(run)
    );
    ensure!(
        list(run, "workflows") == [gate_name],
        "workflow_run follows {:?}",
        list(run, "workflows")
    );
    ensure!(
        list(run, "types") == ["completed"],
        "workflow_run types {:?}",
        list(run, "types")
    );
    ensure!(
        list(run, "branches") == ["dev", "main"],
        "workflow_run branches {:?}",
        list(run, "branches")
    );
    let published = on.as_mapping_get("release").context("release")?;
    ensure!(
        keys(published) == ["types"],
        "release is {:?}",
        keys(published)
    );
    ensure!(
        list(published, "types") == ["published"],
        "release types {:?}",
        list(published, "types")
    );
    let inputs = on
        .as_mapping_get("workflow_dispatch")
        .and_then(|dispatch| dispatch.as_mapping_get("inputs"))
        .context("workflow_dispatch has inputs")?;
    ensure!(
        keys(inputs) == ["version"],
        "workflow_dispatch inputs {:?}",
        keys(inputs)
    );
    let version = inputs
        .as_mapping_get("version")
        .context("the version input")?;
    ensure!(
        version
            .as_mapping_get("required")
            .and_then(YamlOwned::as_bool)
            == Some(true),
        "the version input is not required"
    );
    Ok(())
}

/// Checks the job conditions, permissions and environment.
fn check_jobs(workflow: &YamlOwned) -> Result<()> {
    let top = workflow
        .as_mapping_get("permissions")
        .and_then(YamlOwned::as_mapping)
        .context("top-level permissions is a mapping")?;
    ensure!(top.is_empty(), "the top-level permissions are not empty");

    let prepare = job(workflow, "prepare")?;
    ensure!(
        squash(text(prepare, "if").unwrap_or_default()) == squash(PREPARE_IF),
        "prepare runs on {:?}",
        text(prepare, "if")
    );
    ensure!(
        permissions(prepare)?
            == [
                ("actions".to_owned(), "read".to_owned()),
                ("contents".to_owned(), "write".to_owned())
            ],
        "prepare has permissions {:?}",
        permissions(prepare)?
    );

    let publish = job(workflow, "publish-npm")?;
    ensure!(
        squash(text(publish, "if").unwrap_or_default()) == PUBLISH_IF,
        "publish-npm runs on {:?}",
        text(publish, "if")
    );
    ensure!(
        text(publish, "environment") == Some("release"),
        "publish-npm runs in environment {:?}",
        text(publish, "environment")
    );
    let granted = permissions(publish)?;
    for wanted in [("contents", "read"), ("id-token", "write")] {
        ensure!(
            granted
                .iter()
                .any(|(scope, access)| (scope.as_str(), access.as_str()) == wanted),
            "publish-npm lacks {}: {}",
            wanted.0,
            wanted.1
        );
    }
    ensure!(
        granted
            .iter()
            .all(|(scope, access)| access != "write" || scope == "id-token"),
        "publish-npm may write more than its id token: {granted:?}"
    );

    let smoke = job(workflow, "smoke")?;
    ensure!(
        text(smoke, "needs") == Some("publish-npm"),
        "smoke needs {:?}",
        smoke.as_mapping_get("needs")
    );
    ensure!(
        permissions(smoke)?
            .iter()
            .all(|(_, access)| access != "write"),
        "smoke may write"
    );
    Ok(())
}

/// The release workflow text with `from` replaced by `to`, parsed.
fn defect(from: &str, to: &str) -> Result<YamlOwned> {
    let text = workflow_text("release.yaml")?;
    ensure!(text.contains(from), "release.yaml holds {from:?}");
    parse(&text.replacen(from, to, 1))
}

fn gate_name() -> Result<String> {
    let gate = parse(&workflow_text("gate.yaml")?)?;
    Ok(text(&gate, "name")
        .context("gate.yaml has a name")?
        .to_owned())
}

#[test]
fn release_yaml_triggers_are_the_gate_run_a_published_release_and_a_manual_start() -> Result<()> {
    let gate = gate_name()?;
    ensure!(gate == "gate", "gate.yaml is named {gate}");
    check_triggers(&release()?, &gate)
}

#[test]
fn release_yaml_triggers_check_refuses_another_trigger_set() -> Result<()> {
    for (from, to) in [
        ("    types: [published]", "    types: [created]"),
        ("    branches: [dev, main]", "    branches: [dev]"),
        ("    workflows: [gate]", "    workflows: [ci]"),
        ("        required: true", "        required: false"),
        ("\non:\n", "\non:\n  push:\n    branches: [dev]\n"),
    ] {
        ensure!(
            check_triggers(&defect(from, to)?, "gate").is_err(),
            "the check passed {to:?}"
        );
    }
    Ok(())
}

#[test]
fn release_yaml_triggers_jobs_run_on_their_own_event_with_least_permissions() -> Result<()> {
    check_jobs(&release()?)
}

#[test]
fn release_yaml_triggers_check_refuses_wider_permissions_or_another_condition() -> Result<()> {
    for (from, to) in [
        ("permissions: {}", "permissions:\n  contents: read"),
        ("      actions: read", "      actions: write"),
        (
            "      contents: read\n      id-token",
            "      contents: write\n      id-token",
        ),
        ("    environment: release", "    environment: staging"),
        ("      && github.event.workflow_run.event == 'push'\n", ""),
        ("    needs: publish-npm", "    needs: prepare"),
    ] {
        ensure!(
            check_jobs(&defect(from, to)?).is_err(),
            "the check passed {to:?}"
        );
    }
    Ok(())
}

#[test]
fn release_yaml_triggers_prepare_drafts_only_after_a_preflight_that_found_a_release() -> Result<()>
{
    let workflow = release()?;
    let prepare = job(&workflow, "prepare")?;
    let preflight = step_index(prepare, "preflight")?;
    for name in ["gated files", "notes", "draft release"] {
        ensure!(
            step_index(prepare, name)? > preflight,
            "{name} runs before the preflight"
        );
        ensure!(
            text(step(prepare, name)?, "if") == Some("steps.preflight.outputs.release == 'true'"),
            "{name} does not wait for the preflight's verdict"
        );
    }
    Ok(())
}

/// A token-based npm login: a secret or variable for the token, or an
/// `.npmrc` auth line.
fn npm_token() -> Result<Regex> {
    Ok(Regex::new(
        r"(?i)npm_token|node_auth_token|_authtoken|secrets\.[a-z0-9_]*npm",
    )?)
}

#[test]
fn release_yaml_exit_check_10_publish_npm_uses_trusted_publishing_with_provenance() -> Result<()> {
    let workflow = release()?;
    let publish = job(&workflow, "publish-npm")?;
    ensure!(
        text(publish, "environment") == Some("release"),
        "environment"
    );
    ensure!(
        permissions(publish)?.contains(&("id-token".to_owned(), "write".to_owned())),
        "publish-npm cannot request an id token"
    );
    let script = text(step(publish, "publish")?, "run").context("the publish script")?;
    ensure!(
        script.contains(r#"npm publish "$f" --access public --tag "$tag" --provenance"#),
        "publish does not publish with provenance under the channel's dist-tag"
    );
    ensure!(
        step_index(publish, "npm floor")? < step_index(publish, "publish")?,
        "npm is not raised to the trusted publishing floor before publish"
    );
    let floor = text(step(publish, "npm floor")?, "run").context("the floor script")?;
    ensure!(floor.contains("npm@^11.5.1"), "the npm floor is not 11.5.1");
    Ok(())
}

#[test]
fn release_yaml_exit_check_10_no_workflow_names_an_npm_token() -> Result<()> {
    let token = npm_token()?;
    ensure!(token.is_match("NODE_AUTH_TOKEN: ${{ secrets.NPM_TOKEN }}"));
    ensure!(token.is_match("//registry.npmjs.org/:_authToken=abc"));
    ensure!(!token.is_match("id-token: write # npm trusted publishing"));
    for (name, text) in workflow_files()? {
        ensure!(!token.is_match(&text), "{name} names an npm token");
    }
    Ok(())
}

#[test]
fn release_yaml_smoke_installs_on_four_hosted_images() -> Result<()> {
    let workflow = release()?;
    let smoke = job(&workflow, "smoke")?;
    let matrix = smoke
        .as_mapping_get("strategy")
        .and_then(|strategy| strategy.as_mapping_get("matrix"))
        .context("smoke has a matrix")?;
    ensure!(
        list(matrix, "os") == SMOKE_IMAGES,
        "smoke runs on {:?}",
        list(matrix, "os")
    );
    ensure!(
        text(smoke, "runs-on") == Some("${{ matrix.os }}"),
        "runs-on"
    );
    ensure!(
        smoke
            .as_mapping_get("strategy")
            .and_then(|strategy| strategy.as_mapping_get("fail-fast"))
            .and_then(YamlOwned::as_bool)
            == Some(false),
        "one failed image cancels the others"
    );
    ensure!(
        text(step(smoke, "install script")?, "if") == Some("runner.os != 'Windows'"),
        "install.sh runs on Windows"
    );
    ensure!(
        step_index(smoke, "npm")? > step_index(smoke, "B-2")?,
        "npm before B-2"
    );
    Ok(())
}

#[test]
fn release_yaml_smoke_starts_the_installed_relay_on_linux() -> Result<()> {
    let workflow = release()?;
    let smoke = job(&workflow, "smoke")?;
    ensure!(
        text(step(smoke, "relay")?, "if") == Some("runner.os == 'Linux'"),
        "the relay ships on Linux only"
    );
    ensure!(
        step_index(smoke, "relay")? > step_index(smoke, "install script")?,
        "the relay starts before its install"
    );
    for step in steps(smoke)? {
        ensure!(
            step.as_mapping_get("continue-on-error").is_none(),
            "a smoke step may fail"
        );
    }
    Ok(())
}

#[test]
fn release_yaml_smoke_windows_runs_check_b2_with_install_ps1() -> Result<()> {
    let workflow = release()?;
    let check = step(job(&workflow, "smoke")?, "B-2")?;
    ensure!(
        text(check, "if") == Some("runner.os == 'Windows'"),
        "B-2 runs off Windows"
    );
    ensure!(
        text(check, "shell") == Some("pwsh"),
        "B-2 is not a PowerShell step"
    );
    let script = text(check, "run").context("the B-2 script")?;
    let (_, notice_tail) = WINDOWS_NOTICE
        .split_once(' ')
        .context("the notice has words")?;
    for needle in [
        "@('worker-claude.mjs', 'package-lock.json')",
        "(Join-Path $prefix \"worker-claude\\$file\") -PathType Leaf",
        "Fail \"the prefix holds no worker-claude\\$file\"",
        "'--pattern', 'install.ps1'",
        "-NoSetup",
        &format!(" {notice_tail}"),
        "'eawf.exe', 'eawfd.exe', 'eawf-hook.exe'",
        "--version",
        "Get-PrefixEntries",
        "added $prefix to your user Path",
        "Microsoft.PowerShell.Utility\\Invoke-WebRequest",
        "(Split-Path -Leaf $OutFile) -like '*-win32-x64-*.tgz'",
        "AppendAllText",
        "checksum mismatch",
        "$tampered.Code -ne 1",
        "Get-Snapshot",
    ] {
        ensure!(script.contains(needle), "B-2 lacks {needle:?}");
    }
    ensure!(!script.contains(".zip"), "B-2 tampers with a plain archive");
    Ok(())
}

/// A retry loop around an npm call that names the released version of the
/// main package: its attempt count, the attempt it gives up after, and the
/// pause in seconds between two attempts.
fn registry_wait() -> Result<Regex> {
    Ok(Regex::new(
        r#"(?s)for attempt in \$\(seq 1 (?P<attempts>\d+)\); do\s+if npm (?:install|pack) [^\n]*"@elementarno/eawf@\$VERSION"[^\n]*; then.*?"\$attempt" -eq (?P<last>\d+) \].*?sleep (?P<pause>\d+)\s+done"#,
    )?)
}

/// Checks that every step of the job `name` that asks npm for the released
/// version of the main package retries 40 times 30 seconds apart, as the
/// registry may take 20 minutes to serve a new version, and that the job's
/// timeout outlasts that wait.
fn check_registry_waits(workflow: &YamlOwned, name: &str) -> Result<()> {
    let wait = registry_wait()?;
    let job = job(workflow, name)?;
    let mut waits = 0;
    for step in steps(job)? {
        let script = text(step, "run").unwrap_or_default();
        if !script.contains(r#""@elementarno/eawf@$VERSION""#) {
            continue;
        }
        let step_name = text(step, "name").unwrap_or_default();
        let caps = wait
            .captures(script)
            .with_context(|| format!("{name} step {step_name} asks npm without a retry loop"))?;
        ensure!(
            (&caps["attempts"], &caps["last"], &caps["pause"]) == ("40", "40", "30"),
            "{name} step {step_name} tries {} times, gives up after {}, {} s apart",
            &caps["attempts"],
            &caps["last"],
            &caps["pause"]
        );
        waits += 1;
    }
    ensure!(waits > 0, "{name} has no step that waits for the registry");
    let timeout = job
        .as_mapping_get("timeout-minutes")
        .and_then(YamlOwned::as_integer);
    ensure!(
        timeout.is_some_and(|minutes| minutes > 20),
        "{name} times out after {timeout:?} minutes, within the registry wait"
    );
    Ok(())
}

#[test]
fn release_yaml_smoke_npm_waits_20_minutes_for_the_registry() -> Result<()> {
    check_registry_waits(&release()?, "smoke")
}

#[test]
fn release_yaml_smoke_registry_wait_check_refuses_a_shorter_wait() -> Result<()> {
    for (from, to) in [
        (
            "for attempt in $(seq 1 40); do\n            if npm install --global \"@elementarno/eawf@$VERSION\"; then\n              break\n            fi\n            if [ \"$attempt\" -eq 40 ]; then",
            "for attempt in $(seq 1 10); do\n            if npm install --global \"@elementarno/eawf@$VERSION\"; then\n              break\n            fi\n            if [ \"$attempt\" -eq 10 ]; then",
        ),
        (
            "for attempt in $(seq 1 40); do\n            if npm install",
            "for attempt in $(seq 1 10); do\n            if npm install",
        ),
        (
            "            sleep 30\n          done\n          printed=$(eawf --version)",
            "            sleep 5\n          done\n          printed=$(eawf --version)",
        ),
        (
            "    runs-on: ${{ matrix.os }}\n    timeout-minutes: 75",
            "    runs-on: ${{ matrix.os }}\n    timeout-minutes: 20",
        ),
    ] {
        ensure!(
            check_registry_waits(&defect(from, to)?, "smoke").is_err(),
            "the check passed {to:?}"
        );
    }
    Ok(())
}

/// The state verbs no workflow may run.
fn state_verb() -> Result<Regex> {
    Ok(Regex::new(r"eawf\s+(release|milestone|batch|ship)\b")?)
}

/// The path test that keeps state-only changes out of the test lanes.
fn path_test() -> Result<Regex> {
    Ok(Regex::new(r"grep -qv '\^\\\.ea/'")?)
}

/// The jobs of `workflow` whose strings mention `.ea/`, as `<file> <job>`.
fn state_readers(name: &str, text: &str) -> Result<Vec<String>> {
    let workflow = parse(text)?;
    let mapping = workflow.as_mapping().context("a workflow is a mapping")?;
    let mut readers = Vec::new();
    for (key, value) in mapping {
        let mut values = Vec::new();
        strings(value, &mut values);
        if key.as_str() == Some("jobs") {
            for job in keys(value) {
                let mut values = Vec::new();
                strings(value.as_mapping_get(job).context("the job")?, &mut values);
                if values.iter().any(|value| value.contains(".ea/")) {
                    readers.push(format!("{name} {job}"));
                }
            }
        } else if values.iter().any(|value| value.contains(".ea/")) {
            readers.push(format!("{name} top level"));
        }
    }
    Ok(readers)
}

#[test]
fn workflows_no_state_verbs_appear_in_any_workflow_file() -> Result<()> {
    let verb = state_verb()?;
    ensure!(verb.is_match("run: eawf ship check"));
    ensure!(verb.is_match("eawf release pipeline 0.1.0 --publish"));
    ensure!(!verb.is_match("just release-facts \"$SHA\""));
    ensure!(!verb.is_match("npm install --global \"@elementarno/eawf@$VERSION\""));
    for (name, text) in workflow_files()? {
        for line in text.lines() {
            ensure!(
                !verb.is_match(line),
                "{name} names an eawf state verb: {line}"
            );
        }
    }
    Ok(())
}

#[test]
fn workflows_no_state_verbs_and_the_state_folder_only_in_two_path_tests() -> Result<()> {
    let test = path_test()?;
    let mut readers = Vec::new();
    for (name, text) in workflow_files()? {
        for line in text.lines().filter(|line| line.contains(".ea/")) {
            ensure!(
                test.is_match(line),
                "{name} reads .ea/ outside a path test: {line}"
            );
        }
        if name.ends_with(".yaml") || name.ends_with(".yml") {
            readers.extend(state_readers(&name, &text)?);
        }
    }
    readers.sort();
    ensure!(
        readers == ["ci.yaml changes", "gate.yaml plan"],
        "the jobs that mention .ea/ are {readers:?}"
    );

    let release = workflow_text("release.yaml")?;
    let leaked = release.replacen(
        "just release-facts",
        "cat .ea/state.json; just release-facts",
        1,
    );
    ensure!(
        state_readers("release.yaml", &leaked)? == ["release.yaml prepare"],
        "a state read in prepare goes unseen"
    );
    ensure!(!test.is_match("cat .ea/state.json"));
    Ok(())
}

#[cfg(unix)]
mod scripts {
    //! A runner for the step scripts of the release workflow, with
    //! stand-ins for the tools they call.

    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use anyhow::{Context, Result, ensure};
    use saphyr::YamlOwned;
    use tempfile::TempDir;

    use super::{step, text};

    const FAKE_GH: &str = r#"#!/usr/bin/env bash
set -euo pipefail
printf 'gh %s\n' "$*" >> "$FAKE_LOG"
dir=""
patterns=()
case "$1 $2" in
  "api "*)
    for sha in ${FAKE_GH_DIST_SHAS:-}; do
      case "$2" in *"name=dist-$sha") echo 4242 ;; esac
    done
    ;;
  "run download"|"release download")
    while [ $# -gt 0 ]; do
      case "$1" in
        --dir) dir=$2; shift ;;
        --pattern) patterns+=("$2"); shift ;;
      esac
      shift
    done
    mkdir -p "$dir"
    if [ ${#patterns[@]} -eq 0 ]; then
      cp -R "$FAKE_GH_FILES"/. "$dir"/
    else
      for pattern in "${patterns[@]}"; do cp "$FAKE_GH_FILES/$pattern" "$dir"/; done
    fi
    ;;
  "release verify") exit "${FAKE_GH_VERIFY_EXIT:-0}" ;;
  "release create"|"attestation verify") ;;
  *) echo "fake gh: unexpected call: $*" >&2; exit 2 ;;
esac
"#;

    const FAKE_JUST: &str = r#"#!/usr/bin/env bash
set -euo pipefail
printf 'just %s\n' "$*" >> "$FAKE_LOG"
case "$1" in
  release-facts) printf '%s\n' "$FAKE_FACTS"; exit "${FAKE_FACTS_EXIT:-0}" ;;
  metadata) printf '{"packages":[{"version":"%s"},{"version":"%s"}]}\n' "$FAKE_VERSION" "$FAKE_VERSION" ;;
  *) echo "fake just: unexpected recipe: $*" >&2; exit 2 ;;
esac
"#;

    const FAKE_CARGO: &str = r#"#!/usr/bin/env bash
set -euo pipefail
printf 'cargo %s\n' "$*" >> "$FAKE_LOG"
[ "$1" = xtask ] || { echo "fake cargo: unexpected call: $*" >&2; exit 2; }
shift
exec "$XTASK_BIN" "$@"
"#;

    const FAKE_NPM: &str = r#"#!/usr/bin/env bash
set -euo pipefail
printf 'npm %s\n' "$*" >> "$FAKE_LOG"
# npm reads a tarball path that starts with neither ./, ../ nor / as a
# GitHub owner/repository shorthand and asks git for it over ssh.
for arg in "$@"; do
  case "$arg" in
    ./*|../*|/*) ;;
    *.tgz)
      echo "npm error code 128" >&2
      echo "npm error An unknown git error occurred" >&2
      echo "npm error command git --no-replace-objects ls-remote ssh://git@github.com/$arg.git" >&2 # eawf: allow-leak
      exit 128
      ;;
  esac
done
case "$1" in
  --version) echo 11.6.2 ;;
  root) echo "$FAKE_BIN/../node_modules" ;;
  view)
    case "$3" in
      dist.integrity)
        line=$(cat "${FAKE_NPM_SERVED:-/dev/null}" "$FAKE_BIN/../npm-published" 2>/dev/null | grep -F -- "$2 " || true)
        [ -n "$line" ] || { echo "npm error code E404" >&2; exit 1; }
        echo "${line#* }"
        ;;
      dist-tags.next)
        [ -n "${FAKE_NPM_NEXT:-}" ] || exit 1
        echo "$FAKE_NPM_NEXT"
        ;;
    esac
    ;;
  publish)
    package=$(tar -xzOf "$2" package/package.json | jq -r '"\(.name)@\(.version)"')
    echo "$package sha512-$(openssl dgst -sha512 -binary "$2" | openssl base64 -A)" >> "$FAKE_BIN/../npm-published"
    ;;
  dist-tag) ;;
  install)
    case "$3" in npm@*) exit 0 ;; esac
    count=$(( $(cat "$FAKE_BIN/../npm-installs" 2>/dev/null || echo 0) + 1 ))
    echo "$count" > "$FAKE_BIN/../npm-installs"
    [ "$count" -gt "${FAKE_NPM_INSTALL_FAILS:-0}" ] || { echo "npm error code E404" >&2; exit 1; }
    printf '#!/bin/sh\necho "eawf %s"\n' "$FAKE_EAWF_VERSION" > "$FAKE_BIN/eawf"
    chmod +x "$FAKE_BIN/eawf"
    bundle="$FAKE_BIN/../node_modules/@elementarno/eawf/node_modules/@elementarno/eawf-linux-x64/bin/worker-claude"
    mkdir -p "$bundle"
    for file in ${FAKE_BUNDLE-worker-claude.mjs package-lock.json}; do echo x > "$bundle/$file"; done
    ;;
  *) echo "fake npm: unexpected call: $*" >&2; exit 2 ;;
esac
"#;

    const FAKE_LOGGED: &str = r#"#!/usr/bin/env bash
printf '%s %s\n' "$(basename "$0")" "$*" >> "$FAKE_LOG"
"#;

    /// An install.sh that installs a stand-in eawf printing
    /// `eawf $FAKE_EAWF_VERSION` and the worker bundle files
    /// `$FAKE_BUNDLE` names, both when it is unset.
    pub(super) const FAKE_INSTALL_SH: &str = r#"#!/bin/sh
prefix=""
while [ $# -gt 0 ]; do
  [ "$1" = --prefix ] && prefix=$2
  shift
done
mkdir -p "$prefix"
printf '#!/bin/sh\necho "eawf %s"\n' "$FAKE_EAWF_VERSION" > "$prefix/eawf"
chmod +x "$prefix/eawf"
mkdir "$prefix/worker-claude"
for file in ${FAKE_BUNDLE-worker-claude.mjs package-lock.json}; do echo x > "$prefix/worker-claude/$file"; done
"#;

    /// A step script that ran.
    #[derive(Debug)]
    pub(super) struct Ran {
        pub(super) code: Option<i32>,
        pub(super) stdout: String,
        pub(super) stderr: String,
        #[cfg_attr(
            not(target_os = "linux"),
            expect(dead_code, reason = "only the Linux job tests read step outputs")
        )]
        pub(super) outputs: BTreeMap<String, String>,
        #[cfg_attr(
            not(target_os = "linux"),
            expect(dead_code, reason = "only the Linux job tests read the step summary")
        )]
        pub(super) summary: String,
    }

    /// A scratch runner: the stand-in tools, the runner's temporary folder
    /// and the log every stand-in appends its call to.
    pub(super) struct Runner {
        scratch: TempDir,
    }

    impl Runner {
        pub(super) fn new() -> Result<Self> {
            let runner = Self {
                scratch: tempfile::tempdir()?,
            };
            fs::create_dir(runner.bin())?;
            fs::create_dir(runner.temp())?;
            for (tool, script) in [
                ("gh", FAKE_GH),
                ("just", FAKE_JUST),
                ("cargo", FAKE_CARGO),
                ("npm", FAKE_NPM),
                ("rustup", FAKE_LOGGED),
                ("sleep", FAKE_LOGGED),
            ] {
                let path = runner.bin().join(tool);
                fs::write(&path, script)?;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
            }
            fs::write(runner.log(), "")?;
            Ok(runner)
        }

        fn bin(&self) -> PathBuf {
            self.scratch.path().join("bin")
        }

        /// The runner's `RUNNER_TEMP`.
        pub(super) fn temp(&self) -> PathBuf {
            self.scratch.path().join("runner-temp")
        }

        fn log(&self) -> PathBuf {
            self.scratch.path().join("calls.log")
        }

        /// The calls the stand-ins recorded, one per line.
        pub(super) fn calls(&self) -> Result<Vec<String>> {
            Ok(fs::read_to_string(self.log())?
                .lines()
                .map(str::to_owned)
                .collect())
        }

        /// Runs the `run:` script of the step `name` of `job` in `cwd` as the
        /// runner's `shell: bash` does, with only `env`, the runner's
        /// variables and the stand-ins ahead of PATH. Every variable the
        /// step's or the job's `env` declares must be in `env`, so a renamed
        /// variable fails here instead of reading as empty.
        pub(super) fn run(
            &self,
            job: &YamlOwned,
            name: &str,
            cwd: &Path,
            env: &[(&str, &str)],
        ) -> Result<Ran> {
            let step = step(job, name)?;
            let script = text(step, "run").context("the step has a run script")?;
            for declared in [job.as_mapping_get("env"), step.as_mapping_get("env")]
                .into_iter()
                .flatten()
            {
                for key in super::keys(declared) {
                    ensure!(
                        env.iter().any(|(variable, _)| *variable == key),
                        "step {name} reads {key}, which the test does not set"
                    );
                }
            }
            let file = self.scratch.path().join("step.sh");
            fs::write(&file, script)?;
            let outputs = self.scratch.path().join("github-output");
            let summary = self.scratch.path().join("step-summary");
            fs::write(&outputs, "")?;
            fs::write(&summary, "")?;
            let mut path = vec![self.bin()];
            path.extend(std::env::split_paths(
                &std::env::var_os("PATH").unwrap_or_default(),
            ));

            let output = Command::new("bash")
                .args(["--noprofile", "--norc", "-eo", "pipefail"])
                .arg(&file)
                .current_dir(cwd)
                .env_clear()
                .env("PATH", std::env::join_paths(path)?)
                .env("HOME", self.scratch.path())
                .env(
                    "GIT_CONFIG_GLOBAL",
                    self.scratch.path().join("no-global-config"),
                )
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GITHUB_OUTPUT", &outputs)
                .env("GITHUB_STEP_SUMMARY", &summary)
                .env("GITHUB_REPOSITORY", "fixture/eawf")
                .env("RUNNER_TEMP", self.temp())
                .env("FAKE_LOG", self.log())
                .env("FAKE_BIN", self.bin())
                .env("XTASK_BIN", env!("CARGO_BIN_EXE_xtask"))
                .envs(env.iter().copied())
                .output()
                .context("start bash")?;
            Ok(Ran {
                code: output.status.code(),
                stdout: String::from_utf8(output.stdout)?,
                stderr: String::from_utf8(output.stderr)?,
                outputs: fs::read_to_string(&outputs)?
                    .lines()
                    .filter_map(|line| line.split_once('='))
                    .map(|(key, value)| (key.to_owned(), value.to_owned()))
                    .collect(),
                summary: fs::read_to_string(&summary)?,
            })
        }
    }
}

#[cfg(target_os = "linux")]
mod jobs {
    //! The bash steps of the prepare and publish-npm jobs, run on fixtures.

    use std::fs;
    use std::io::Write;
    use std::path::Path;
    use std::process::Command;

    use anyhow::{Context, Result, ensure};
    use eawf_release::PLATFORMS;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use tempfile::TempDir;

    use super::common::TempRepo;
    use super::scripts::{FAKE_INSTALL_SH, Ran, Runner};
    use super::{job, release, workspace_root};

    const MAIN_PACKAGE: &str = "@elementarno/eawf";

    /// Writes an `npm pack` style tarball of the package `name` at
    /// `version`.
    fn tarball(path: &Path, name: &str, version: &str) -> Result<()> {
        let json = serde_json::json!({"name": name, "version": version}).to_string();
        let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
        let mut header = tar::Header::new_gnu();
        header.set_size(u64::try_from(json.len())?);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, "package/package.json", json.as_bytes())?;
        let bytes = builder.into_inner()?.finish()?;
        fs::File::create(path)?.write_all(&bytes)?;
        Ok(())
    }

    /// The tarball file name of the package at position `index` of the
    /// main package followed by the platform packages.
    fn tarball_name(index: usize) -> String {
        format!("package-{index}.tgz")
    }

    fn package_names() -> Vec<&'static str> {
        std::iter::once(MAIN_PACKAGE)
            .chain(PLATFORMS.iter().map(|platform| platform.package))
            .collect()
    }

    /// Writes the release files of `version` into `dir` as the gate's dist
    /// job does: the installers and the five tarballs, then
    /// `release-manifest.json` by the real `dist-manifest` verb and
    /// `SHA256SUMS` over everything.
    fn release_files(dir: &Path, version: &str, sha: &str, tree: &str) -> Result<()> {
        fs::create_dir_all(dir)?;
        fs::write(dir.join("install.sh"), FAKE_INSTALL_SH)?;
        fs::write(dir.join("install.ps1"), "# installer\n")?;
        for (index, name) in package_names().into_iter().enumerate() {
            tarball(&dir.join(tarball_name(index)), name, version)?;
        }
        let made = Command::new(env!("CARGO_BIN_EXE_xtask"))
            .arg("dist-manifest")
            .arg("--dir")
            .arg(dir)
            .args(["--sha", sha, "--tree", tree, "--version", version])
            .args([
                "--repository",
                "fixture/eawf",
                "--run-id",
                "4242",
                "--run-attempt",
                "1",
            ])
            .output()?;
        ensure!(
            made.status.success(),
            "dist-manifest failed: {}",
            String::from_utf8_lossy(&made.stderr)
        );
        sums(dir)
    }

    /// Rewrites `dir/SHA256SUMS` over every other file of `dir`.
    fn sums(dir: &Path) -> Result<()> {
        let _ = fs::remove_file(dir.join("SHA256SUMS"));
        let summed = Command::new("sh")
            .args([
                "-c",
                "sha256sum -- * > SHA256.tmp && mv SHA256.tmp SHA256SUMS",
            ])
            .current_dir(dir)
            .status()?;
        ensure!(summed.success(), "sha256sum failed");
        Ok(())
    }

    const OBJECT: &str = "0123456789abcdef0123456789abcdef01234567";

    // prepare

    #[test]
    fn release_yaml_smoke_prepare_version_step_reads_the_workspace_version() -> Result<()> {
        let workflow = release()?;
        let prepare = job(&workflow, "prepare")?;
        let runner = Runner::new()?;
        let tree = tempfile::tempdir()?;
        let env = [
            ("GH_TOKEN", "t"),
            ("SHA", OBJECT),
            ("FAKE_VERSION", "0.1.0-dev.1"),
        ];

        let ran = runner.run(prepare, "version", tree.path(), &env)?;
        ensure!(ran.code == Some(0), "{}", ran.stderr);
        ensure!(ran.outputs.get("release").map(String::as_str) == Some("false"));
        ensure!(
            ran.summary
                .contains("nothing to release: no Rust workspace")
        );

        fs::write(tree.path().join("Cargo.toml"), "[workspace]\n")?;
        let ran = runner.run(prepare, "version", tree.path(), &env)?;
        ensure!(ran.code == Some(0), "{}", ran.stderr);
        ensure!(ran.outputs.get("release").map(String::as_str) == Some("true"));
        ensure!(ran.outputs.get("version").map(String::as_str) == Some("0.1.0-dev.1"));
        Ok(())
    }

    #[test]
    fn release_yaml_smoke_prepare_preflight_stops_on_nothing_to_release_and_fails_on_a_fact()
    -> Result<()> {
        let workflow = release()?;
        let prepare = job(&workflow, "prepare")?;
        let runner = Runner::new()?;
        let tree = tempfile::tempdir()?;
        for (facts, exit, code, verdict) in [
            ("P1 passed\nP2 passed", "0", 0, Some("true")),
            (
                "nothing to release: release.targets is empty",
                "0",
                0,
                Some("false"),
            ),
            (
                "nothing to release: v0.1.0-dev.1 exists",
                "0",
                0,
                Some("false"),
            ),
            (
                "P1 passed\nP2 failed: CHANGELOG.md has no section",
                "1",
                1,
                None,
            ),
            ("release-facts: gh failed", "3", 3, None),
        ] {
            let ran = runner.run(
                prepare,
                "preflight",
                tree.path(),
                &[
                    ("GH_TOKEN", "t"),
                    ("SHA", OBJECT),
                    ("FAKE_FACTS", facts),
                    ("FAKE_FACTS_EXIT", exit),
                ],
            )?;
            ensure!(ran.code == Some(code), "{facts}: exit {:?}", ran.code);
            ensure!(
                ran.outputs.get("release").map(String::as_str) == verdict,
                "{facts}: {:?}",
                ran.outputs
            );
            if verdict == Some("false") {
                ensure!(
                    ran.summary.contains(facts),
                    "{facts}: summary {:?}",
                    ran.summary
                );
            }
        }
        ensure!(
            runner
                .calls()?
                .iter()
                .all(|call| call == &format!("just release-facts {OBJECT}"))
        );
        Ok(())
    }

    /// A repository whose head is a state-only commit over the gated commit,
    /// with the gated commit's release files where the gh stand-in serves
    /// them.
    struct Gated {
        repo: TempRepo,
        files: TempDir,
        gated: String,
        head: String,
    }

    fn gated(version: &str, changelog: &str) -> Result<Gated> {
        let repo = TempRepo::init()?;
        fs::write(repo.path().join("CHANGELOG.md"), changelog)?;
        repo.git(&["add", "--all"])?;
        repo.git(&["commit", "--quiet", "--message", "gated"])?;
        let gated = repo.git(&["rev-parse", "HEAD"])?.trim().to_owned();
        let tree = repo.git(&["rev-parse", "HEAD^{tree}"])?.trim().to_owned();
        fs::create_dir(repo.path().join(".ea"))?;
        fs::write(repo.path().join(".ea/profile.yaml"), "a: 1\n")?;
        repo.git(&["add", "--all"])?;
        repo.git(&["commit", "--quiet", "--message", "state only"])?;
        let head = repo.git(&["rev-parse", "HEAD"])?.trim().to_owned();
        let files = tempfile::tempdir()?;
        release_files(files.path(), version, &gated, &tree)?;
        Ok(Gated {
            repo,
            files,
            gated,
            head,
        })
    }

    const CHANGELOG: &str = "# Changelog\n\n## [Unreleased]\n\n## [0.1.0-dev.1] - 2026-12-18\n\n### Added\n\n- The release jobs.\n\n## [0.1.0] - 2027-01-01\n\n### Added\n\n- Stable.\n";

    /// Runs the gated files, notes and draft release steps of prepare.
    ///
    /// # Returns
    ///
    /// The fixture, the gh call that drafts the release and the notes.
    fn draft(version: &str) -> Result<(Gated, String, String)> {
        let workflow = release()?;
        let prepare = job(&workflow, "prepare")?;
        let runner = Runner::new()?;
        let fixture = gated(version, CHANGELOG)?;
        let files = fixture.files.path().to_str().context("a UTF-8 path")?;
        let base = [
            ("GH_TOKEN", "t"),
            ("SHA", fixture.head.as_str()),
            ("FAKE_GH_FILES", files),
            ("FAKE_GH_DIST_SHAS", fixture.gated.as_str()),
        ];
        let ran = runner.run(prepare, "gated files", fixture.repo.path(), &base)?;
        ensure!(ran.code == Some(0), "gated files: {}", ran.stderr);
        let gated_sha = ran.outputs.get("sha").context("the gated sha")?.clone();
        ensure!(gated_sha == fixture.gated, "gated files picked {gated_sha}");

        let mut env = base.to_vec();
        env.push(("VERSION", version));
        let ran = runner.run(prepare, "notes", fixture.repo.path(), &env)?;
        ensure!(ran.code == Some(0), "notes: {}", ran.stderr);
        let notes = fs::read_to_string(runner.temp().join("notes.md"))?;

        env.push(("GATED_SHA", gated_sha.as_str()));
        let ran = runner.run(prepare, "draft release", fixture.repo.path(), &env)?;
        ensure!(ran.code == Some(0), "draft release: {}", ran.stderr);
        let create = runner
            .calls()?
            .into_iter()
            .find(|call| call.starts_with("gh release create"))
            .context("a release was drafted")?;
        Ok((fixture, create, notes))
    }

    #[test]
    fn release_yaml_smoke_prepare_drafts_a_prerelease_from_the_gated_files() -> Result<()> {
        let (fixture, create, notes) = draft("0.1.0-dev.1")?;
        let notes_file = create
            .split_once("--notes-file ")
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .context("the draft names a notes file")?;
        let expected = format!(
            "gh release create v0.1.0-dev.1 --draft --target {} --prerelease --title v0.1.0-dev.1 --notes-file {notes_file} ",
            fixture.gated
        );
        ensure!(create.starts_with(&expected), "{create}");
        let mut uploaded: Vec<&str> = create[expected.len()..].split(' ').collect();
        uploaded.sort_unstable();
        let mut wanted: Vec<String> = fs::read_dir(fixture.files.path())?
            .map(|entry| Ok(format!("dist/{}", entry?.file_name().to_string_lossy())))
            .collect::<Result<_>>()?;
        wanted.sort();
        ensure!(uploaded == wanted, "uploaded {uploaded:?}");
        ensure!(
            notes.starts_with("### Added\n\n- The release jobs.\n\n### Windows\n"),
            "{notes}"
        );
        ensure!(
            notes.contains("\nGate-Run: 4242\nManifest: sha256:"),
            "{notes}"
        );
        Ok(())
    }

    #[test]
    fn release_yaml_smoke_prepare_drafts_a_stable_release_without_the_prerelease_flag() -> Result<()>
    {
        let (fixture, create, notes) = draft("0.1.0")?;
        ensure!(
            create.starts_with(&format!(
                "gh release create v0.1.0 --draft --target {} --title v0.1.0 ",
                fixture.gated
            )),
            "{create}"
        );
        ensure!(notes.starts_with("### Added\n\n- Stable.\n"), "{notes}");
        Ok(())
    }

    #[test]
    fn release_yaml_smoke_prepare_notes_step_refuses_a_missing_changelog_section() -> Result<()> {
        let workflow = release()?;
        let prepare = job(&workflow, "prepare")?;
        let runner = Runner::new()?;
        let fixture = gated("0.1.0-dev.2", CHANGELOG)?;
        let files = fixture.files.path().to_str().context("a UTF-8 path")?;
        let env = [
            ("GH_TOKEN", "t"),
            ("SHA", fixture.head.as_str()),
            ("FAKE_GH_FILES", files),
            ("FAKE_GH_DIST_SHAS", fixture.gated.as_str()),
            ("VERSION", "0.1.0-dev.2"),
        ];
        let ran = runner.run(prepare, "gated files", fixture.repo.path(), &env)?;
        ensure!(ran.code == Some(0), "gated files: {}", ran.stderr);
        let ran = runner.run(prepare, "notes", fixture.repo.path(), &env)?;
        ensure!(ran.code == Some(1), "notes exited {:?}", ran.code);
        ensure!(ran.stderr.contains("## [0.1.0-dev.2]"), "{}", ran.stderr);
        Ok(())
    }

    #[test]
    fn release_yaml_smoke_prepare_refuses_without_dist_files_or_with_another_commits_files()
    -> Result<()> {
        let workflow = release()?;
        let prepare = job(&workflow, "prepare")?;
        let fixture = gated("0.1.0-dev.1", CHANGELOG)?;
        let files = fixture.files.path().to_str().context("a UTF-8 path")?;

        let runner = Runner::new()?;
        let ran = runner.run(
            prepare,
            "gated files",
            fixture.repo.path(),
            &[
                ("GH_TOKEN", "t"),
                ("SHA", fixture.head.as_str()),
                ("FAKE_GH_FILES", files),
                ("FAKE_GH_DIST_SHAS", ""),
            ],
        )?;
        ensure!(ran.code == Some(1), "no dist: exit {:?}", ran.code);
        ensure!(
            ran.stdout.contains("no dist artifact"),
            "{}{}",
            ran.stdout,
            ran.stderr
        );

        // The head's artefact holds the gated commit's manifest.
        let runner = Runner::new()?;
        let ran = runner.run(
            prepare,
            "gated files",
            fixture.repo.path(),
            &[
                ("GH_TOKEN", "t"),
                ("SHA", fixture.head.as_str()),
                ("FAKE_GH_FILES", files),
                ("FAKE_GH_DIST_SHAS", fixture.head.as_str()),
            ],
        )?;
        ensure!(ran.code == Some(1), "other commit: exit {:?}", ran.code);
        ensure!(
            ran.stdout.contains("is not the manifest of"),
            "{}{}",
            ran.stdout,
            ran.stderr
        );
        Ok(())
    }

    // publish-npm

    /// A folder holding the release's assets where the gh stand-in serves
    /// them, and the folder the publish-npm steps run in.
    struct Assets {
        served: TempDir,
        cwd: TempDir,
    }

    impl Assets {
        fn new(version: &str) -> Result<Self> {
            let served = tempfile::tempdir()?;
            release_files(served.path(), version, OBJECT, OBJECT)?;
            let cwd = tempfile::tempdir()?;
            fs::create_dir(cwd.path().join("scripts"))?;
            fs::copy(
                workspace_root()?.join("scripts/npm-wait.sh"),
                cwd.path().join("scripts/npm-wait.sh"),
            )?;
            Ok(Self { served, cwd })
        }

        fn served(&self) -> Result<&str> {
            self.served.path().to_str().context("a UTF-8 path")
        }

        /// Runs the download step, then the step `name` of publish-npm.
        fn run(&self, runner: &Runner, name: &str, env: &[(&str, &str)]) -> Result<Ran> {
            let workflow = release()?;
            let publish = job(&workflow, "publish-npm")?;
            let mut all = vec![("GH_TOKEN", "t"), ("FAKE_GH_FILES", self.served()?)];
            all.extend_from_slice(env);
            let ran = runner.run(publish, "download", self.cwd.path(), &all)?;
            ensure!(ran.code == Some(0), "download: {}", ran.stderr);
            runner.run(publish, name, self.cwd.path(), &all)
        }

        fn manifest(&self) -> Result<serde_json::Value> {
            let text = fs::read_to_string(self.served.path().join("release-manifest.json"))?;
            Ok(serde_json::from_str(&text)?)
        }
    }

    #[test]
    fn release_yaml_smoke_publish_npm_downloads_only_a_verified_release() -> Result<()> {
        let assets = Assets::new("0.1.0-dev.1")?;
        let workflow = release()?;
        let publish = job(&workflow, "publish-npm")?;
        let runner = Runner::new()?;
        let ran = runner.run(
            publish,
            "download",
            assets.cwd.path(),
            &[
                ("GH_TOKEN", "t"),
                ("FAKE_GH_FILES", assets.served()?),
                ("FAKE_GH_VERIFY_EXIT", "1"),
                ("VERSION", "0.1.0-dev.1"),
            ],
        )?;
        ensure!(ran.code == Some(1), "an unverified release was downloaded");
        ensure!(
            !assets.cwd.path().join("assets").exists(),
            "assets were downloaded"
        );
        Ok(())
    }

    #[test]
    fn release_yaml_smoke_publish_npm_compares_every_asset_with_the_manifest() -> Result<()> {
        let version = [("VERSION", "0.1.0-dev.1")];
        let assets = Assets::new("0.1.0-dev.1")?;
        let ran = assets.run(&Runner::new()?, "compare with manifest", &version)?;
        ensure!(
            ran.code == Some(0),
            "intact release refused: {}{}",
            ran.stdout,
            ran.stderr
        );
        ensure!(
            ran.stdout
                .contains("every asset matches release-manifest.json")
        );

        // Each defect keeps SHA256SUMS consistent, so only the manifest
        // comparison can catch it.
        let platform_tarball = tarball_name(1);
        type Defect = fn(&Path) -> Result<()>;
        let defects: [(&str, Defect); 4] = [
            ("altered platform tarball", |dir| {
                Ok(fs::write(dir.join(tarball_name(1)), "other bytes\n")?)
            }),
            ("extra asset", |dir| {
                Ok(fs::write(dir.join("extra.txt"), "x\n")?)
            }),
            ("missing asset", |dir| {
                Ok(fs::remove_file(dir.join("install.ps1"))?)
            }),
            ("altered integrity", |dir| {
                let path = dir.join("release-manifest.json");
                let mut manifest: serde_json::Value =
                    serde_json::from_str(&fs::read_to_string(&path)?)?;
                manifest["npm"][1]["integrity"] = serde_json::json!("sha512-AAAA");
                Ok(fs::write(path, serde_json::to_string_pretty(&manifest)?)?)
            }),
        ];
        for (what, apply) in defects {
            let assets = Assets::new("0.1.0-dev.1")?;
            apply(assets.served.path())?;
            sums(assets.served.path())?;
            let ran = assets.run(&Runner::new()?, "compare with manifest", &version)?;
            ensure!(ran.code == Some(1), "{what}: exit {:?}", ran.code);
            ensure!(
                ran.stdout.contains("::error::"),
                "{what}: {}{}",
                ran.stdout,
                ran.stderr
            );
        }

        let assets = Assets::new("0.1.0-dev.1")?;
        fs::write(
            assets.served.path().join(&platform_tarball),
            "other bytes\n",
        )?;
        let ran = assets.run(&Runner::new()?, "compare with manifest", &version)?;
        ensure!(ran.code == Some(1), "a file SHA256SUMS disowns passed");

        let assets = Assets::new("0.1.0-dev.1")?;
        let ran = assets.run(
            &Runner::new()?,
            "compare with manifest",
            &[("VERSION", "0.1.0-dev.2")],
        )?;
        ensure!(ran.code == Some(1), "another version's manifest passed");
        Ok(())
    }

    /// The `npm publish` calls the stand-in recorded, by tarball.
    fn publishes(runner: &Runner) -> Result<Vec<String>> {
        Ok(runner
            .calls()?
            .into_iter()
            .filter(|call| call.starts_with("npm publish "))
            .collect())
    }

    #[test]
    fn release_yaml_exit_check_10_publishes_platform_packages_then_main_under_next() -> Result<()> {
        let assets = Assets::new("0.1.0-dev.1")?;
        let runner = Runner::new()?;
        let ran = assets.run(&runner, "publish", &[("VERSION", "0.1.0-dev.1")])?;
        ensure!(ran.code == Some(0), "{}{}", ran.stdout, ran.stderr);
        let calls = publishes(&runner)?;
        ensure!(calls.len() == 5, "{calls:?}");
        for call in &calls {
            ensure!(
                call.ends_with(" --access public --tag next --provenance"),
                "{call}"
            );
        }
        ensure!(
            calls.last().is_some_and(
                |call| call.starts_with(&format!("npm publish ./assets/{} ", tarball_name(0)))
            ),
            "the main package is not published last: {calls:?}"
        );
        Ok(())
    }

    #[test]
    fn release_yaml_exit_check_10_publishes_a_stable_version_under_latest() -> Result<()> {
        let assets = Assets::new("0.1.0")?;
        let runner = Runner::new()?;
        let ran = assets.run(&runner, "publish", &[("VERSION", "0.1.0")])?;
        ensure!(ran.code == Some(0), "{}{}", ran.stdout, ran.stderr);
        let calls = publishes(&runner)?;
        ensure!(calls.len() == 5, "{calls:?}");
        ensure!(
            calls
                .iter()
                .all(|call| call.contains(" --tag latest --provenance")),
            "{calls:?}"
        );
        Ok(())
    }

    #[test]
    fn release_yaml_exit_check_10_skips_equal_integrity_and_stops_on_a_different_one() -> Result<()>
    {
        let assets = Assets::new("0.1.0-dev.1")?;
        let manifest = assets.manifest()?;
        let integrity = |tarball: &str| -> Result<String> {
            manifest["npm"]
                .as_array()
                .context("npm list")?
                .iter()
                .find(|package| package["tarball"] == tarball)
                .and_then(|package| package["integrity"].as_str())
                .map(str::to_owned)
                .context("the tarball is listed")
        };
        let platform = PLATFORMS[0].package;
        let served = assets.cwd.path().join("served-integrity");

        fs::write(
            &served,
            format!("{platform}@0.1.0-dev.1 {}\n", integrity(&tarball_name(1))?),
        )?;
        let runner = Runner::new()?;
        let env = [
            ("VERSION", "0.1.0-dev.1"),
            ("FAKE_NPM_SERVED", served.to_str().context("a UTF-8 path")?),
        ];
        let ran = assets.run(&runner, "publish", &env)?;
        ensure!(ran.code == Some(0), "{}{}", ran.stdout, ran.stderr);
        ensure!(
            ran.stdout
                .contains("already published with equal integrity"),
            "{}{}",
            ran.stdout,
            ran.stderr
        );
        let calls = publishes(&runner)?;
        ensure!(calls.len() == 4, "{calls:?}");
        ensure!(
            !calls.iter().any(|call| call.contains(&tarball_name(1))),
            "{calls:?}"
        );

        fs::write(&served, format!("{platform}@0.1.0-dev.1 sha512-other\n"))?;
        let runner = Runner::new()?;
        let ran = assets.run(&runner, "publish", &env)?;
        ensure!(ran.code == Some(1), "a differing integrity was not refused");
        ensure!(
            ran.stdout.contains("different integrity"),
            "{}{}",
            ran.stdout,
            ran.stderr
        );
        ensure!(
            !publishes(&runner)?
                .iter()
                .any(|call| call.contains(&tarball_name(0))),
            "the main package was published over a refused platform package"
        );
        Ok(())
    }

    #[test]
    fn release_yaml_exit_check_10_stable_moves_next_on_all_five_packages_when_newer() -> Result<()>
    {
        for (version, next, moved) in [
            ("0.1.0", "0.1.0-dev.3", true),
            ("0.1.0", "", true),
            ("0.1.0", "0.0.9", true),
            ("0.1.0", "0.1.0", false),
            ("0.1.0", "0.2.0-dev.1", false),
            ("0.1.0-dev.3", "0.1.0-dev.2", false),
        ] {
            let assets = Assets::new(version)?;
            let runner = Runner::new()?;
            let ran = assets.run(
                &runner,
                "keep next at or above latest",
                &[("VERSION", version), ("FAKE_NPM_NEXT", next)],
            )?;
            ensure!(ran.code == Some(0), "{version} over {next}: {}", ran.stderr);
            let mut tagged: Vec<String> = runner
                .calls()?
                .into_iter()
                .filter_map(|call| call.strip_prefix("npm dist-tag add ").map(str::to_owned))
                .collect();
            tagged.sort();
            let mut wanted: Vec<String> = if moved {
                package_names()
                    .into_iter()
                    .map(|name| format!("{name}@{version} next"))
                    .collect()
            } else {
                Vec::new()
            };
            wanted.sort();
            ensure!(tagged == wanted, "{version} over {next}: {tagged:?}");
        }
        Ok(())
    }
}

#[cfg(unix)]
mod smoke {
    //! The sh steps of the smoke job, which run on every Unix host.

    use std::fs;

    use anyhow::{Context, Result, ensure};

    use super::scripts::{FAKE_INSTALL_SH, Runner};
    use super::{job, release};

    #[test]
    fn release_yaml_smoke_install_script_checks_the_printed_version() -> Result<()> {
        let workflow = release()?;
        let smoke = job(&workflow, "smoke")?;
        let served = tempfile::tempdir()?;
        fs::write(served.path().join("install.sh"), FAKE_INSTALL_SH)?;
        let served = served.path().to_str().context("a UTF-8 path")?;
        for (installed, code) in [("0.1.0-dev.1", 0), ("0.1.0-dev.0", 1)] {
            let runner = Runner::new()?;
            let cwd = tempfile::tempdir()?;
            let ran = runner.run(
                smoke,
                "install script",
                cwd.path(),
                &[
                    ("GH_TOKEN", "t"),
                    ("VERSION", "0.1.0-dev.1"),
                    ("FAKE_GH_FILES", served),
                    ("FAKE_EAWF_VERSION", installed),
                ],
            )?;
            ensure!(
                ran.code == Some(code),
                "installed {installed}: {}{}",
                ran.stdout,
                ran.stderr
            );
        }
        Ok(())
    }

    #[test]
    fn release_yaml_smoke_install_script_and_npm_find_the_worker_bundle() -> Result<()> {
        let workflow = release()?;
        let smoke = job(&workflow, "smoke")?;
        let served = tempfile::tempdir()?;
        fs::write(served.path().join("install.sh"), FAKE_INSTALL_SH)?;
        let served = served.path().to_str().context("a UTF-8 path")?;
        for name in ["install script", "npm"] {
            for (bundle, code) in [
                ("worker-claude.mjs package-lock.json", 0),
                ("worker-claude.mjs", 1),
                ("package-lock.json", 1),
                ("", 1),
            ] {
                let runner = Runner::new()?;
                let cwd = tempfile::tempdir()?;
                let ran = runner.run(
                    smoke,
                    name,
                    cwd.path(),
                    &[
                        ("GH_TOKEN", "t"),
                        ("VERSION", "0.1.0-dev.1"),
                        ("FAKE_GH_FILES", served),
                        ("FAKE_EAWF_VERSION", "0.1.0-dev.1"),
                        ("FAKE_BUNDLE", bundle),
                    ],
                )?;
                ensure!(
                    ran.code == Some(code),
                    "{name} with {bundle:?}: {}{}",
                    ran.stdout,
                    ran.stderr
                );
            }
        }
        Ok(())
    }

    #[test]
    fn release_yaml_smoke_relay_step_wants_the_usage_line_and_exit_2() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let workflow = release()?;
        let smoke = job(&workflow, "smoke")?;
        let usage = "echo 'usage: eawf-jail-relay <proxy-socket> <listen-address>' >&2";
        for (relay, code) in [
            (Some(format!("{usage}; exit 2")), 0),
            (Some(format!("{usage}; exit 0")), 1),
            (Some("exit 2".to_owned()), 1),
            (Some("echo 'cannot execute' >&2; exit 126".to_owned()), 1),
            (None, 1),
        ] {
            let runner = Runner::new()?;
            let cwd = tempfile::tempdir()?;
            let prefix = runner.temp().join("eawf-bin");
            fs::create_dir(&prefix)?;
            if let Some(body) = &relay {
                let path = prefix.join("eawf-jail-relay");
                fs::write(&path, format!("#!/bin/sh\n{body}\n"))?;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
            }
            let ran = runner.run(
                smoke,
                "relay",
                cwd.path(),
                &[("GH_TOKEN", "t"), ("VERSION", "0.1.0-dev.1")],
            )?;
            ensure!(
                ran.code == Some(code),
                "{relay:?}: {:?} {}{}",
                ran.code,
                ran.stdout,
                ran.stderr
            );
        }
        Ok(())
    }

    #[test]
    fn release_yaml_smoke_npm_retries_until_the_registry_serves_the_version() -> Result<()> {
        let workflow = release()?;
        let smoke = job(&workflow, "smoke")?;
        for (fails, installed, code, sleeps) in [
            ("0", "0.1.0-dev.1", 0, 0),
            ("2", "0.1.0-dev.1", 0, 2),
            ("0", "0.1.0", 1, 0),
            ("39", "0.1.0-dev.1", 0, 39),
            ("40", "0.1.0-dev.1", 1, 39),
        ] {
            let runner = Runner::new()?;
            let cwd = tempfile::tempdir()?;
            let ran = runner.run(
                smoke,
                "npm",
                cwd.path(),
                &[
                    ("GH_TOKEN", "t"),
                    ("VERSION", "0.1.0-dev.1"),
                    ("FAKE_NPM_INSTALL_FAILS", fails),
                    ("FAKE_EAWF_VERSION", installed),
                ],
            )?;
            ensure!(
                ran.code == Some(code),
                "{fails} failures, {installed}: {}{}",
                ran.stdout,
                ran.stderr
            );
            let slept = runner
                .calls()?
                .iter()
                .filter(|call| call.starts_with("sleep "))
                .count();
            ensure!(slept == sleeps, "{fails} failures slept {slept} times");
        }
        Ok(())
    }
}
