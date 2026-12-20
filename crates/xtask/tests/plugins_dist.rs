//! The Codex plugin distribution: `scripts/plugins-dist.sh` run on fixture
//! repositories, the `plugins-dist` job of the release workflow, and the two
//! committed marketplace files that point at what the job and the npm
//! publish produce.
//!
//! The script and the job's step scripts run on unix only (`/bin/sh`,
//! `bash`, `tar` and a bash stand-in for npm); the job shape and the
//! marketplace files are checked everywhere.

#[cfg(unix)]
mod common;

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use regex::Regex;
use saphyr::{LoadableYamlNode, YamlOwned};
use serde_json::{Value, json};

/// The condition of the publish-npm job, which plugins-dist repeats.
const RELEASE_IF: &str =
    "github.event_name == 'release' || github.event_name == 'workflow_dispatch'";

/// The call of the step that lays the tree: the version publish-npm
/// published and the Codex tree inside its extracted main tarball.
const SCRIPT_CALL: &str =
    r#"sh scripts/plugins-dist.sh "$VERSION" "$RUNNER_TEMP/npm/package/codex/plugins/eawf""#;

/// The download of the published main tarball.
const PACK_CALL: &str = r#"npm pack "@elementarno/eawf@$VERSION" --ignore-scripts --pack-destination "$RUNNER_TEMP/npm""#;

fn workspace_root() -> Result<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")
}

fn release_text() -> Result<String> {
    let path = workspace_root()?.join(".github/workflows/release.yaml");
    fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))
}

fn parse(text: &str) -> Result<YamlOwned> {
    YamlOwned::load_from_str(text)?
        .into_iter()
        .next()
        .context("the text holds a YAML document")
}

fn job<'a>(workflow: &'a YamlOwned, name: &str) -> Result<&'a YamlOwned> {
    workflow
        .as_mapping_get("jobs")
        .and_then(|jobs| jobs.as_mapping_get(name))
        .with_context(|| format!("the workflow has job {name}"))
}

fn text<'a>(node: &'a YamlOwned, key: &str) -> Option<&'a str> {
    node.as_mapping_get(key).and_then(YamlOwned::as_str)
}

/// The keys of the mapping `node`, in document order.
fn keys(node: &YamlOwned) -> Vec<&str> {
    node.as_mapping()
        .map(|mapping| mapping.keys().filter_map(YamlOwned::as_str).collect())
        .unwrap_or_default()
}

fn steps(job: &YamlOwned) -> Result<&[YamlOwned]> {
    job.as_mapping_get("steps")
        .and_then(YamlOwned::as_sequence)
        .map(Vec::as_slice)
        .context("the job has a steps list")
}

/// The position of the step of `job` named `name`.
fn step_index(job: &YamlOwned, name: &str) -> Result<usize> {
    steps(job)?
        .iter()
        .position(|step| text(step, "name") == Some(name))
        .with_context(|| format!("the job has a step named {name}"))
}

fn step<'a>(job: &'a YamlOwned, name: &str) -> Result<&'a YamlOwned> {
    Ok(&steps(job)?[step_index(job, name)?])
}

fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Checks the plugins-dist job: its trigger condition, its place after
/// publish-npm, a token that may write contents and nothing else, and steps
/// that pack the published main package before laying its Codex tree.
fn check_job(workflow: &YamlOwned) -> Result<()> {
    let dist = job(workflow, "plugins-dist")?;
    ensure!(
        squash(text(dist, "if").unwrap_or_default()) == RELEASE_IF,
        "plugins-dist runs on {:?}",
        text(dist, "if")
    );
    ensure!(
        text(dist, "needs") == Some("publish-npm"),
        "plugins-dist needs {:?}",
        dist.as_mapping_get("needs")
    );
    let permissions = dist
        .as_mapping_get("permissions")
        .context("plugins-dist has permissions")?;
    ensure!(
        keys(permissions) == ["contents"] && text(permissions, "contents") == Some("write"),
        "plugins-dist has permissions {:?}",
        keys(permissions)
    );
    ensure!(
        text(dist, "environment").is_none(),
        "plugins-dist runs in an environment"
    );
    let version = dist
        .as_mapping_get("env")
        .and_then(|env| text(env, "VERSION"));
    ensure!(
        version == Some("${{ needs.publish-npm.outputs.version }}"),
        "plugins-dist takes its version from {version:?}"
    );
    let checkout = steps(dist)?
        .first()
        .context("plugins-dist has a first step")?;
    ensure!(
        text(checkout, "uses").is_some_and(|uses| uses.starts_with("actions/checkout@"))
            && checkout
                .as_mapping_get("with")
                .and_then(|with| with.as_mapping_get("persist-credentials"))
                .and_then(YamlOwned::as_bool)
                == Some(false),
        "plugins-dist does not start with a checkout that keeps no credentials"
    );
    let pack = text(step(dist, "package")?, "run").unwrap_or_default();
    ensure!(
        pack.contains(PACK_CALL),
        "the package step does not pack the published main package"
    );
    let lay = text(step(dist, "plugins-dist")?, "run").unwrap_or_default();
    ensure!(
        lay.contains(SCRIPT_CALL),
        "the plugins-dist step does not run the script on the packed Codex tree"
    );
    ensure!(
        step_index(dist, "package")? < step_index(dist, "plugins-dist")?,
        "the tree is laid before the package is packed"
    );
    ensure!(
        !lay.contains("--force") && !lay.contains(" -f "),
        "the plugins-dist step may force its push"
    );
    Ok(())
}

/// The release workflow with `from` replaced by `to`, parsed.
fn defect(from: &str, to: &str) -> Result<YamlOwned> {
    let text = release_text()?;
    ensure!(text.contains(from), "release.yaml holds {from:?}");
    parse(&text.replacen(from, to, 1))
}

#[test]
fn release_yaml_plugins_dist_job_runs_after_publish_npm_and_may_write_only_contents() -> Result<()>
{
    check_job(&parse(&release_text()?)?)
}

#[test]
fn release_yaml_plugins_dist_check_refuses_another_job_shape() -> Result<()> {
    for (from, to) in [
        (
            "      contents: write # push the plugins-dist branch",
            "      contents: write\n      id-token: write",
        ),
        (
            "      contents: write # push the plugins-dist branch",
            "      contents: read",
        ),
        (
            "    needs: publish-npm\n    runs-on: ubuntu-24.04\n    timeout-minutes: 30",
            "    needs: prepare\n    runs-on: ubuntu-24.04\n    timeout-minutes: 30",
        ),
        (
            "    if: github.event_name == 'release' || github.event_name == 'workflow_dispatch'\n    needs: publish-npm",
            "    if: github.event_name == 'release'\n    needs: publish-npm",
        ),
        (
            "/npm/package/codex/plugins/eawf",
            "/npm/package/plugins/eawf",
        ),
        ("--ignore-scripts ", ""),
        (
            "refs/heads/plugins-dist:refs/heads/plugins-dist\n",
            "--force plugins-dist\n",
        ),
    ] {
        ensure!(
            check_job(&defect(from, to)?).is_err(),
            "the check passed {to:?}"
        );
    }
    Ok(())
}

/// Checks that the package step retries its pack 40 times 30 seconds apart,
/// as the registry may take 20 minutes to serve a new version, and that the
/// job's timeout outlasts that wait.
fn check_registry_wait(workflow: &YamlOwned) -> Result<()> {
    let dist = job(workflow, "plugins-dist")?;
    let pack = text(step(dist, "package")?, "run").unwrap_or_default();
    let wait = Regex::new(&format!(
        r#"(?s)for attempt in \$\(seq 1 (?P<attempts>\d+)\); do\s+if {}; then.*?"\$attempt" -eq (?P<last>\d+) \].*?sleep (?P<pause>\d+)\s+done"#,
        regex::escape(PACK_CALL)
    ))?;
    let caps = wait
        .captures(pack)
        .context("the package step packs without a retry loop")?;
    ensure!(
        (&caps["attempts"], &caps["last"], &caps["pause"]) == ("40", "40", "30"),
        "the package step tries {} times, gives up after {}, {} s apart",
        &caps["attempts"],
        &caps["last"],
        &caps["pause"]
    );
    let timeout = dist
        .as_mapping_get("timeout-minutes")
        .and_then(YamlOwned::as_integer);
    ensure!(
        timeout.is_some_and(|minutes| minutes > 20),
        "plugins-dist times out after {timeout:?} minutes, within the registry wait"
    );
    Ok(())
}

#[test]
fn release_yaml_plugins_dist_package_waits_20_minutes_for_the_registry() -> Result<()> {
    check_registry_wait(&parse(&release_text()?)?)
}

#[test]
fn release_yaml_plugins_dist_registry_wait_check_refuses_a_shorter_wait() -> Result<()> {
    for (from, to) in [
        (
            "for attempt in $(seq 1 40); do\n            if npm pack \"@elementarno/eawf@$VERSION\" --ignore-scripts --pack-destination \"$RUNNER_TEMP/npm\"; then\n              break\n            fi\n            if [ \"$attempt\" -eq 40 ]; then",
            "for attempt in $(seq 1 10); do\n            if npm pack \"@elementarno/eawf@$VERSION\" --ignore-scripts --pack-destination \"$RUNNER_TEMP/npm\"; then\n              break\n            fi\n            if [ \"$attempt\" -eq 10 ]; then",
        ),
        (
            "for attempt in $(seq 1 40); do\n            if npm pack",
            "for attempt in $(seq 1 10); do\n            if npm pack",
        ),
        (
            "            sleep 30\n          done\n          tar -xzf",
            "            sleep 5\n          done\n          tar -xzf",
        ),
        (
            "    runs-on: ubuntu-24.04\n    timeout-minutes: 30\n    permissions:\n      contents: write # push",
            "    runs-on: ubuntu-24.04\n    timeout-minutes: 15\n    permissions:\n      contents: write # push",
        ),
    ] {
        ensure!(
            check_registry_wait(&defect(from, to)?).is_err(),
            "the check passed {to:?}"
        );
    }
    Ok(())
}

/// The `eawf` entry of the marketplace file at `path`.
fn marketplace_entry(path: &str) -> Result<Value> {
    let path = workspace_root()?.join(path);
    let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let market: Value = serde_json::from_str(&text)?;
    market["plugins"]
        .as_array()
        .and_then(|plugins| plugins.iter().find(|plugin| plugin["name"] == "eawf"))
        .cloned()
        .with_context(|| format!("{} lists plugin eawf", path.display()))
}

/// Checks that the Codex entry is a git-subdir source at ./plugins/eawf on
/// ref plugins-dist, where the job lays the tree.
fn check_codex(entry: &Value) -> Result<()> {
    let source = &entry["source"];
    ensure!(
        source["source"] == "git-subdir"
            && source["path"] == "./plugins/eawf"
            && source["ref"] == "plugins-dist",
        "the Codex source is {source}"
    );
    Ok(())
}

/// Checks that the Claude entry is the npm package publish-npm publishes.
fn check_claude(entry: &Value) -> Result<()> {
    let source = &entry["source"];
    ensure!(
        source["source"] == "npm" && source["package"] == "@elementarno/eawf",
        "the Claude source is {source}"
    );
    Ok(())
}

#[test]
fn release_yaml_plugins_dist_marketplace_files_name_the_branch_and_the_package() -> Result<()> {
    check_codex(&marketplace_entry(".agents/plugins/marketplace.json")?)?;
    check_claude(&marketplace_entry(".claude-plugin/marketplace.json")?)
}

#[test]
fn release_yaml_plugins_dist_marketplace_checks_refuse_another_source() -> Result<()> {
    let codex = marketplace_entry(".agents/plugins/marketplace.json")?;
    for (key, value) in [
        ("source", "git"),
        ("path", "./plugins/other"),
        ("ref", "main"),
    ] {
        let mut changed = codex.clone();
        changed["source"][key] = json!(value);
        ensure!(
            check_codex(&changed).is_err(),
            "the check passed {key} {value}"
        );
    }
    let claude = marketplace_entry(".claude-plugin/marketplace.json")?;
    for (key, value) in [("source", "github"), ("package", "eawf")] {
        let mut changed = claude.clone();
        changed["source"][key] = json!(value);
        ensure!(
            check_claude(&changed).is_err(),
            "the check passed {key} {value}"
        );
    }
    Ok(())
}

#[cfg(unix)]
mod script {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

    use anyhow::{Context, Result, ensure};
    use tempfile::TempDir;

    use super::common::TempRepo;
    use super::{job, parse, release_text, step, text, workspace_root};

    const BRANCH: &str = "refs/heads/plugins-dist";

    fn script_path() -> Result<PathBuf> {
        Ok(workspace_root()?.join("scripts/plugins-dist.sh"))
    }

    /// A git configuration path that never exists, so no git call of the
    /// script reads the machine's global configuration.
    fn no_global_config(dir: &Path) -> PathBuf {
        dir.join(".git").join("no-global-config")
    }

    /// A repository on `main` with one commit, as a release checkout is.
    fn checkout() -> Result<TempRepo> {
        let repo = TempRepo::init()?;
        fs::write(repo.path().join("README.md"), "eawf\n")?;
        repo.git(&["add", "README.md"])?;
        repo.git(&["commit", "--quiet", "--message", "init"])?;
        Ok(repo)
    }

    /// A rendered plugin tree under `dir`: a manifest, an executable hook
    /// and a `.gitignore` that would hide every file from a plain `git add`.
    fn plugin_tree(dir: &Path, manifest: &str) -> Result<PathBuf> {
        let tree = dir.join("tree");
        fs::create_dir_all(tree.join(".codex-plugin"))?;
        fs::create_dir_all(tree.join("bin"))?;
        fs::write(tree.join(".codex-plugin/plugin.json"), manifest)?;
        fs::write(tree.join("bin/eawf-hook"), "#!/bin/sh\n")?;
        fs::set_permissions(
            tree.join("bin/eawf-hook"),
            fs::Permissions::from_mode(0o755),
        )?;
        fs::write(tree.join(".gitignore"), "*\n")?;
        Ok(tree)
    }

    fn run(repo: &TempRepo, args: &[&str]) -> Result<Output> {
        Command::new("sh")
            .arg(script_path()?)
            .args(args)
            .current_dir(repo.path())
            .env("GIT_CONFIG_GLOBAL", no_global_config(repo.path()))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .context("start sh")
    }

    fn lay(repo: &TempRepo, version: &str, tree: &Path) -> Result<Output> {
        run(repo, &[version, tree.to_str().context("a UTF-8 path")?])
    }

    /// The tip of plugins-dist, or `None` when the branch is absent.
    fn tip(repo: &TempRepo) -> Result<Option<String>> {
        let refs = repo.git(&["for-each-ref", "--format=%(objectname)", BRANCH])?;
        Ok(refs.lines().next().map(str::to_owned))
    }

    /// Every `<mode> <path>` on plugins-dist, in git's path order.
    fn files(repo: &TempRepo) -> Result<Vec<String>> {
        let listing = repo.git(&["ls-tree", "-r", "--format=%(objectmode) %(path)", BRANCH])?;
        Ok(listing.lines().map(str::to_owned).collect())
    }

    /// The files of [`plugin_tree`] under each of `prefixes`, given in path
    /// order.
    fn expected(prefixes: &[&str]) -> Vec<String> {
        prefixes
            .iter()
            .flat_map(|prefix| {
                [
                    format!("100644 {prefix}/.codex-plugin/plugin.json"),
                    format!("100644 {prefix}/.gitignore"),
                    format!("100755 {prefix}/bin/eawf-hook"),
                ]
            })
            .collect()
    }

    fn stdout(output: &Output) -> String {
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn stderr(output: &Output) -> String {
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    #[test]
    fn plugins_dist_script_starts_an_orphan_branch_holding_the_tree_at_both_paths() -> Result<()> {
        let repo = checkout()?;
        let scratch = tempfile::tempdir()?;
        let tree = plugin_tree(scratch.path(), "{}\n")?;
        fs::write(repo.path().join("staged.txt"), "staged\n")?;
        repo.git(&["add", "staged.txt"])?;
        let head = repo.git(&["rev-parse", "HEAD"])?;

        let output = lay(&repo, "0.1.0-dev.1", &tree)?;

        ensure!(output.status.code() == Some(0), "exit: {}", stderr(&output));
        let tip = tip(&repo)?.context("plugins-dist exists")?;
        ensure!(
            stdout(&output)
                == format!("published the Codex plugin of 0.1.0-dev.1 to plugins-dist at {tip}\n"),
            "stdout: {}",
            stdout(&output)
        );
        ensure!(
            repo.git(&["rev-list", "--count", BRANCH])?.trim() == "1"
                && repo
                    .git(&["rev-list", "--parents", "-n", "1", BRANCH])?
                    .trim()
                    == tip,
            "plugins-dist is not one orphan commit"
        );
        ensure!(
            files(&repo)? == expected(&["plugins/eawf", "versions/0.1.0-dev.1/plugins/eawf"]),
            "plugins-dist holds {:?}",
            files(&repo)?
        );
        ensure!(
            repo.git(&["symbolic-ref", "HEAD"])?.trim() == "refs/heads/main"
                && repo.git(&["rev-parse", "HEAD"])? == head,
            "HEAD moved"
        );
        ensure!(
            repo.git(&["status", "--porcelain"])? == "A  staged.txt\n",
            "the index or the work tree changed"
        );
        Ok(())
    }

    #[test]
    fn plugins_dist_script_extends_the_branch_and_moves_the_pointer_to_the_new_tree() -> Result<()>
    {
        let repo = checkout()?;
        let scratch = tempfile::tempdir()?;
        let tree = plugin_tree(scratch.path(), "{}\n")?;
        ensure!(lay(&repo, "0.1.0", &tree)?.status.code() == Some(0));
        let first = tip(&repo)?.context("plugins-dist exists")?;
        fs::write(tree.join(".codex-plugin/plugin.json"), "{\"v\": 2}\n")?;
        fs::write(tree.join("bin/extra"), "extra\n")?;
        fs::remove_file(tree.join(".gitignore"))?;

        let output = lay(&repo, "0.2.0", &tree)?;

        ensure!(output.status.code() == Some(0), "exit: {}", stderr(&output));
        let second = tip(&repo)?.context("plugins-dist exists")?;
        ensure!(
            repo.git(&["rev-parse", &format!("{second}^")])?.trim() == first,
            "the second commit does not sit on the first"
        );
        let pointer = repo.git(&["ls-tree", "-r", "--name-only", BRANCH, "plugins/eawf"])?;
        ensure!(
            pointer
                == "plugins/eawf/.codex-plugin/plugin.json\nplugins/eawf/bin/eawf-hook\nplugins/eawf/bin/extra\n",
            "plugins/eawf holds {pointer}"
        );
        ensure!(
            repo.git(&[
                "show",
                &format!("{BRANCH}:plugins/eawf/.codex-plugin/plugin.json")
            ])? == "{\"v\": 2}\n"
                && repo.git(&[
                    "show",
                    &format!("{BRANCH}:versions/0.1.0/plugins/eawf/.codex-plugin/plugin.json")
                ])? == "{}\n",
            "the pointer or the kept version holds another manifest"
        );
        ensure!(
            repo.git(&[
                "diff",
                "--quiet",
                &format!("{BRANCH}:plugins/eawf"),
                &format!("{BRANCH}:versions/0.2.0/plugins/eawf")
            ])
            .is_ok(),
            "versions/0.2.0 differs from the pointer"
        );
        Ok(())
    }

    #[test]
    fn plugins_dist_script_refuses_to_republish_a_version_on_the_branch() -> Result<()> {
        let repo = checkout()?;
        let scratch = tempfile::tempdir()?;
        let tree = plugin_tree(scratch.path(), "{}\n")?;
        ensure!(lay(&repo, "0.1.0", &tree)?.status.code() == Some(0));
        let before = tip(&repo)?;
        fs::write(tree.join(".codex-plugin/plugin.json"), "{\"v\": 2}\n")?;

        let output = lay(&repo, "0.1.0", &tree)?;

        ensure!(output.status.code() == Some(1), "exit {:?}", output.status);
        ensure!(
            stderr(&output) == "refusing to republish: versions/0.1.0 already on plugins-dist\n",
            "stderr: {}",
            stderr(&output)
        );
        ensure!(tip(&repo)? == before, "plugins-dist moved");
        Ok(())
    }

    #[test]
    fn plugins_dist_script_skips_a_release_without_a_tree_and_makes_no_commit() -> Result<()> {
        let repo = checkout()?;
        let scratch = tempfile::tempdir()?;
        let missing = scratch.path().join("tree");

        let absent = lay(&repo, "0.1.0", &missing)?;

        ensure!(absent.status.code() == Some(0), "exit {:?}", absent.status);
        ensure!(
            stdout(&absent) == "no Codex plugin tree in 0.1.0\n",
            "stdout: {}",
            stdout(&absent)
        );
        ensure!(tip(&repo)?.is_none(), "plugins-dist was created");

        let tree = plugin_tree(scratch.path(), "{}\n")?;
        ensure!(lay(&repo, "0.1.0", &tree)?.status.code() == Some(0));
        let before = tip(&repo)?;
        fs::remove_dir_all(&tree)?;
        let later = lay(&repo, "0.2.0", &missing)?;
        ensure!(
            later.status.code() == Some(0) && stdout(&later) == "no Codex plugin tree in 0.2.0\n",
            "a later release without a tree: {:?} {}",
            later.status,
            stdout(&later)
        );
        ensure!(tip(&repo)? == before, "plugins-dist moved");
        Ok(())
    }

    #[test]
    fn plugins_dist_script_refuses_a_wrong_argument_count_or_a_path_like_version() -> Result<()> {
        let repo = checkout()?;
        let scratch = tempfile::tempdir()?;
        let tree = plugin_tree(scratch.path(), "{}\n")?;
        let tree = tree.to_str().context("a UTF-8 path")?;
        let usage = "usage: plugins-dist.sh <version> <tree>\n";
        for (args, message) in [
            (vec![], usage.to_owned()),
            (vec!["0.1.0"], usage.to_owned()),
            (vec!["0.1.0", tree, "extra"], usage.to_owned()),
            (vec!["", tree], "not a version: \n".to_owned()),
            (vec!["0.1.0/x", tree], "not a version: 0.1.0/x\n".to_owned()),
            (vec!["..", tree], "not a version: ..\n".to_owned()),
        ] {
            let output = run(&repo, &args)?;
            ensure!(
                output.status.code() == Some(2) && stderr(&output) == message,
                "{args:?} exited {:?}: {}",
                output.status,
                stderr(&output)
            );
            ensure!(
                output.stdout.is_empty(),
                "{args:?} printed {}",
                stdout(&output)
            );
        }
        ensure!(tip(&repo)?.is_none(), "plugins-dist was created");
        Ok(())
    }

    /// A bare origin, a release checkout cloned from it holding the script,
    /// and a runner temporary folder, with the URL the step pushes to
    /// redirected to the origin.
    struct Release {
        scratch: TempDir,
        checkout: TempRepo,
    }

    const REPOSITORY: &str = "owner/eawf";
    const TOKEN: &str = "fixture-token";

    impl Release {
        fn new() -> Result<Self> {
            let scratch = tempfile::tempdir()?;
            let checkout = checkout()?;
            let origin = scratch.path().join("origin.git");
            let origin_text = origin.to_str().context("a UTF-8 path")?;
            checkout.git(&["clone", "--quiet", "--bare", ".", origin_text])?;
            fs::create_dir(checkout.path().join("scripts"))?;
            fs::copy(
                script_path()?,
                checkout.path().join("scripts/plugins-dist.sh"),
            )?;
            fs::create_dir_all(scratch.path().join("bin"))?;
            fs::create_dir_all(scratch.path().join("runner-temp"))?;
            Ok(Self { scratch, checkout })
        }

        fn origin(&self) -> PathBuf {
            self.scratch.path().join("origin.git")
        }

        fn runner_temp(&self) -> PathBuf {
            self.scratch.path().join("runner-temp")
        }

        /// The tip of plugins-dist on the origin, or `None` when absent.
        fn origin_tip(&self) -> Result<Option<String>> {
            let output = Command::new("git")
                .args(["--git-dir"])
                .arg(self.origin())
                .args(["for-each-ref", "--format=%(objectname)", BRANCH])
                .env("GIT_CONFIG_GLOBAL", no_global_config(self.checkout.path()))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()?;
            ensure!(output.status.success(), "git for-each-ref on the origin");
            Ok(String::from_utf8(output.stdout)?
                .lines()
                .next()
                .map(str::to_owned))
        }

        /// Runs the `run:` script of the step `name` of the plugins-dist job
        /// in the checkout as the runner's `shell: bash` does, after making
        /// a fresh `$RUNNER_TEMP`. Every variable the job's or the step's
        /// `env` declares is set: the job's from the test, the step's as the
        /// workflow writes them.
        fn step(&self, name: &str) -> Result<Output> {
            let workflow = parse(&release_text()?)?;
            let dist = job(&workflow, "plugins-dist")?;
            let step = step(dist, name)?;
            let script = text(step, "run").context("the step has a run script")?;
            let job_env = dist.as_mapping_get("env").context("the job has env")?;
            ensure!(
                super::keys(job_env) == ["GH_TOKEN", "VERSION"],
                "the job declares {:?}",
                super::keys(job_env)
            );
            let file = self.scratch.path().join("step.sh");
            fs::write(&file, script)?;
            let mut path = vec![self.scratch.path().join("bin")];
            path.extend(std::env::split_paths(
                &std::env::var_os("PATH").unwrap_or_default(),
            ));
            let origin = self.origin();
            let mut command = Command::new("bash");
            command
                .args(["--noprofile", "--norc", "-eo", "pipefail"])
                .arg(&file)
                .current_dir(self.checkout.path())
                .env_clear()
                .env("PATH", std::env::join_paths(path)?)
                .env("HOME", self.scratch.path())
                .env("RUNNER_TEMP", self.runner_temp())
                .env("GITHUB_REPOSITORY", REPOSITORY)
                .env("GH_TOKEN", TOKEN)
                .env("VERSION", "0.1.0-dev.1")
                .env("GIT_CONFIG_GLOBAL", no_global_config(self.checkout.path()))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_COUNT", "1")
                .env(
                    "GIT_CONFIG_KEY_0",
                    format!("url.{}.insteadOf", origin.display()),
                )
                .env(
                    "GIT_CONFIG_VALUE_0",
                    format!("https://x-access-token:{TOKEN}@github.com/{REPOSITORY}.git"),
                );
            if let Some(declared) = step.as_mapping_get("env") {
                for key in super::keys(declared) {
                    command.env(key, text(declared, key).context("a string value")?);
                }
            }
            command.output().context("start bash")
        }

        /// Installs an npm stand-in whose `pack` writes a main tarball that
        /// holds `tree` at `package/codex/plugins/eawf`, or no Codex tree
        /// when `tree` is `None`, and logs its arguments.
        fn npm(&self, tree: Option<&Path>) -> Result<()> {
            let stage = self.scratch.path().join("stage");
            if stage.exists() {
                fs::remove_dir_all(&stage)?;
            }
            fs::create_dir_all(stage.join("package/bin"))?;
            fs::write(
                stage.join("package/package.json"),
                "{\"name\": \"@elementarno/eawf\"}\n",
            )?;
            if let Some(tree) = tree {
                fs::create_dir_all(stage.join("package/codex/plugins"))?;
                let status = Command::new("cp")
                    .arg("-R")
                    .arg(tree)
                    .arg(stage.join("package/codex/plugins/eawf"))
                    .status()?;
                ensure!(status.success(), "copy the tree");
            }
            let tarball = self.scratch.path().join("eawf.tgz");
            let status = Command::new("tar")
                .arg("-czf")
                .arg(&tarball)
                .arg("-C")
                .arg(&stage)
                .arg("package")
                .status()?;
            ensure!(status.success(), "tar the package");
            let log = self.scratch.path().join("npm.log");
            let fake = format!(
                "#!/usr/bin/env bash\nset -eu\necho \"$*\" >> '{}'\n\
                 [ \"$1\" = pack ] || exit 2\n\
                 while [ \"$#\" -gt 0 ]; do\n\
                 if [ \"$1\" = --pack-destination ]; then cp '{}' \"$2/elementarno-eawf-0.1.0-dev.1.tgz\"; fi\n\
                 shift\ndone\n",
                log.display(),
                tarball.display()
            );
            let npm = self.scratch.path().join("bin/npm");
            fs::write(&npm, fake)?;
            fs::set_permissions(&npm, fs::Permissions::from_mode(0o755))?;
            Ok(())
        }

        /// Runs the package and plugins-dist steps of one release.
        fn publish(&self) -> Result<Output> {
            let temp = self.runner_temp();
            if temp.exists() {
                fs::remove_dir_all(&temp)?;
            }
            fs::create_dir(&temp)?;
            let package = self.step("package")?;
            ensure!(
                package.status.success(),
                "the package step failed: {}",
                stderr(&package)
            );
            self.step("plugins-dist")
        }
    }

    #[test]
    fn release_yaml_plugins_dist_steps_push_the_packed_codex_tree_to_the_origin() -> Result<()> {
        let release = Release::new()?;
        let scratch = tempfile::tempdir()?;
        let tree = plugin_tree(scratch.path(), "{}\n")?;

        release.npm(None)?;
        let skipped = release.publish()?;
        ensure!(skipped.status.success(), "exit: {}", stderr(&skipped));
        ensure!(
            stdout(&skipped).contains("no Codex plugin tree in 0.1.0-dev.1\n"),
            "stdout: {}",
            stdout(&skipped)
        );
        ensure!(
            release.origin_tip()?.is_none(),
            "a branch was pushed without a tree"
        );

        release.npm(Some(&tree))?;
        let first = release.publish()?;
        ensure!(first.status.success(), "exit: {}", stderr(&first));
        let pushed = release
            .origin_tip()?
            .context("plugins-dist reached the origin")?;
        ensure!(
            tip(&release.checkout)?.as_deref() == Some(pushed.as_str()),
            "the origin holds another commit than the script made"
        );
        let log = fs::read_to_string(release.scratch.path().join("npm.log"))?;
        ensure!(
            log.lines().all(
                |line| line.starts_with("pack @elementarno/eawf@0.1.0-dev.1 --ignore-scripts ")
            ),
            "npm was called as {log}"
        );

        // A rerun in a fresh checkout fetches the published branch and is
        // refused, leaving the origin as it was.
        release.checkout.git(&["update-ref", "-d", BRANCH])?;
        let again = release.publish()?;
        ensure!(again.status.code() == Some(1), "exit {:?}", again.status);
        ensure!(
            stderr(&again)
                .contains("refusing to republish: versions/0.1.0-dev.1 already on plugins-dist"),
            "stderr: {}",
            stderr(&again)
        );
        ensure!(release.origin_tip()? == Some(pushed), "the origin moved");
        Ok(())
    }
}
