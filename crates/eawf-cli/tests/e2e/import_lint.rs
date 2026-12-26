//! `eawf import` and `eawf lint` run as the built binary: the lint over the
//! workspace and over fixture trees, the usage errors of the import that
//! write nothing, and the shadow, dry-run and registry imports over copies
//! of the 0.7.4 fixture trees.
//!
//! Every import runs on a copy unpacked into a temporary folder, with a
//! temporary hub home, home folder, plugin cache and runtime folder, so no
//! repository, hub or user file of the machine is read or written. The
//! retired term is joined at run time, so this file does not spell it.

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use eawf_layout::{Class, Repo, RuntimeKind};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

const EAWF: &str = env!("CARGO_BIN_EXE_eawf");

/// The version under test, which the not-built refusals name.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The importer's fixture archives, each holding `.gitignore` and `.ea/`.
const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../eawf-store/tests/fixtures/legacy"
);

/// The retired term.
fn term() -> String {
    ["ep", "och"].concat()
}

/// A temporary world for one test: a hub home, a home folder, an empty
/// Claude configuration folder and an empty runtime folder.
struct World {
    dir: TempDir,
}

impl World {
    fn new() -> Result<Self, Box<dyn Error>> {
        let world = Self {
            dir: tempfile::tempdir()?,
        };
        for folder in ["hub", "home", "claude", "runtime"] {
            fs::create_dir_all(world.path(folder))?;
        }
        Ok(world)
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn hub(&self) -> PathBuf {
        self.path("hub")
    }

    /// Unpacks the fixture archive `name` into the folder `rel`.
    fn unpack(&self, name: &str, rel: &str) -> Result<PathBuf, Box<dyn Error>> {
        let root = self.path(rel);
        fs::create_dir_all(&root)?;
        let status = eawf_layout::process::command("tar")
            .arg("-xzf")
            .arg(Path::new(FIXTURES).join(format!("{name}.tar.gz")))
            .arg("-C")
            .arg(&root)
            .stdin(Stdio::null())
            .status()?;
        if !status.success() {
            return Err(format!("tar exited with {status}").into());
        }
        Ok(root)
    }

    /// Runs `eawf` in `cwd` with this world's folders and `extra` set.
    fn eawf(
        &self,
        cwd: &Path,
        args: &[&str],
        extra: &[(&str, &Path)],
    ) -> Result<Output, Box<dyn Error>> {
        let mut command = eawf_layout::process::command(EAWF);
        command
            .args(args)
            .current_dir(cwd)
            .env("EAWF_HOME", self.hub())
            .env("HOME", self.path("home"))
            .env("USERPROFILE", self.path("home"))
            .env("CLAUDE_CONFIG_DIR", self.path("claude"))
            .env("XDG_RUNTIME_DIR", self.path("runtime"))
            .env("GIT_CONFIG_GLOBAL", null_device())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("EAWF_INSTANCE")
            .env_remove("EAWF_ROOT")
            .stdin(Stdio::null());
        for (name, value) in extra {
            command.env(name, value);
        }
        Ok(command.output()?)
    }
}

fn null_device() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

/// Runs git in `dir` with no global or system configuration.
fn git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = eawf_layout::process::command("git")
        .args(["-c", "user.name=eawf fixture", "-c", "user.email="])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", null_device())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(format!("git {args:?}: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

/// Every file under `dir` with its bytes; an absent folder holds none.
fn snapshot(dir: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>, Box<dyn Error>> {
    let mut files = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(folder) = stack.pop() {
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries {
            let path = entry?.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                files.insert(path.strip_prefix(dir)?.to_path_buf(), fs::read(&path)?);
            }
        }
    }
    Ok(files)
}

fn stdout(output: &Output) -> Result<String, Box<dyn Error>> {
    Ok(String::from_utf8(output.stdout.clone())?)
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn json(output: &Output) -> Result<Value, Box<dyn Error>> {
    Ok(serde_json::from_slice(&output.stdout)?)
}

/// Writes `text` to `rel` under `root`, making its folders.
fn write(root: &Path, rel: &str, text: impl AsRef<[u8]>) -> TestResult {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().ok_or("no parent")?)?;
    fs::write(path, text)?;
    Ok(())
}

/// A working tree for the lint: a folder holding `.git`, so the lint takes
/// it as the top of its working tree.
fn lint_tree() -> Result<TempDir, Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    fs::create_dir_all(dir.path().join(".git"))?;
    Ok(dir)
}

#[test]
fn lint_no_epoch_is_clean_on_the_workspace() -> TestResult {
    let world = World::new()?;
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = world.eawf(&workspace, &["lint", "no-epoch"], &[])?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output)?,
        stderr(&output)
    );
    assert_eq!(stdout(&output)?, "");
    Ok(())
}

#[test]
fn lint_no_epoch_fires_on_the_0_7_1_refusal_text_naming_path_and_line() -> TestResult {
    let world = World::new()?;
    let tree = lint_tree()?;
    let refusal = format!("this eawf bundle targets schema {} 2", term());
    write(
        tree.path(),
        "crates/demo/src/refusal.rs",
        format!("//! Refusals.\n\nconst REFUSAL: &str = \"{refusal}\";\n"),
    )?;
    write(
        tree.path(),
        "docs/old.md",
        format!("# Old\n{}\n", term().to_uppercase()),
    )?;

    let output = world.eawf(tree.path(), &["lint", "no-epoch"], &[])?;
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let line = |path: &str, number: usize| {
        format!(
            "no-{0}: {path}:{number}: \"{0}\" is not an eawf term\n",
            term()
        )
    };
    assert_eq!(
        stdout(&output)?,
        [
            line("crates/demo/src/refusal.rs", 3),
            line("docs/old.md", 2)
        ]
        .concat()
    );

    // With findings, --json prints a refusal naming each one, not a
    // success envelope.
    let output = world.eawf(tree.path(), &["--json", "lint"], &[])?;
    assert_eq!(output.status.code(), Some(1));
    let document = json(&output)?;
    assert_eq!(document["status"], "refused", "{document}");
    assert_eq!(document["operation"], "lint", "{document}");
    assert_eq!(document["exit_name"], "USER_ERROR", "{document}");
    assert_eq!(document["errors"], json!([]), "{document}");
    assert_eq!(
        document["message"],
        format!(
            "no-{}: 2 findings: crates/demo/src/refusal.rs:3, docs/old.md:2",
            term()
        ),
        "{document}"
    );
    assert_eq!(stderr(&output), "");

    // A clean tree still prints the success envelope with no finding.
    fs::remove_dir_all(tree.path().join("crates"))?;
    fs::remove_dir_all(tree.path().join("docs"))?;
    let output = world.eawf(tree.path(), &["--json", "lint"], &[])?;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output)?;
    assert_eq!(document["status"], "ok", "{document}");
    assert_eq!(document["result"]["findings"], json!([]), "{document}");
    Ok(())
}

#[test]
fn lint_no_epoch_skips_allowed_tokens_paths_and_files_not_utf8() -> TestResult {
    let world = World::new()?;
    let tree = lint_tree()?;
    let root = tree.path();
    let term = term();
    write(
        root,
        "crates/demo/src/time.rs",
        "use std::time::UNIX_EPOCH;\n// SOURCE_DATE_EPOCH, source_date_epoch, the Unix epoch\n",
    )?;
    write(
        root,
        "crates/demo/CHANGELOG.md",
        format!("- schema {term} 2\n"),
    )?;
    write(root, "docs/CHANGELOG.md", format!("{term}\n"))?;
    write(
        root,
        "crates/eawf-store/src/import/legacy/marker.rs",
        format!("// {term}2-opt-in.json\n"),
    )?;
    write(
        root,
        "crates/eawf-store/tests/fixtures/legacy/notes.json",
        format!("{{\"{term}\": 2}}\n"),
    )?;
    let mut binary = format!("{term}\n").into_bytes();
    binary.extend([0xff, 0xfe, 0x00]);
    write(root, "crates/demo/data/archive.bin", binary)?;
    write(root, "README.md", format!("{term}\n"))?;

    let output = world.eawf(root, &["lint", "no-epoch"], &[])?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output)?,
        stderr(&output)
    );
    assert_eq!(stdout(&output)?, "");

    // One more line past an allowed token still fires, and so does a test
    // fixture folder the allowlist does not name.
    write(
        root,
        "crates/demo/src/late.rs",
        format!("// UNIX_EPOCH then {term}\n"),
    )?;
    write(
        root,
        "crates/demo/tests/fixtures/rows.jsonl",
        format!("{{\"{term}\": 2}}\n"),
    )?;
    let output = world.eawf(root, &["lint"], &[])?;
    assert_eq!(output.status.code(), Some(1));
    let found: Vec<String> = stdout(&output)?
        .lines()
        .map(|line| line.split(": ").nth(1).unwrap_or_default().to_owned())
        .collect();
    assert_eq!(
        found,
        [
            "crates/demo/src/late.rs:1",
            "crates/demo/tests/fixtures/rows.jsonl:1"
        ]
    );
    Ok(())
}

#[test]
fn lint_no_epoch_runs_over_the_checkout_w_names() -> TestResult {
    let world = World::new()?;
    let tree = lint_tree()?;
    write(tree.path(), "docs/old.md", format!("{}\n", term()))?;
    let elsewhere = world.path("home");
    let finding = format!(
        "no-{0}: docs/old.md:1: \"{0}\" is not an eawf term\n",
        term()
    );

    let checkout = tree.path().display().to_string();
    let output = world.eawf(&elsewhere, &["-w", &checkout, "lint", "no-epoch"], &[])?;
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(stdout(&output)?, finding);

    // EAWF_ROOT comes before -w.
    let home = elsewhere.display().to_string();
    let output = world.eawf(
        &elsewhere,
        &["-w", &home, "lint"],
        &[("EAWF_ROOT", tree.path())],
    )?;
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(stdout(&output)?, finding);
    Ok(())
}

#[test]
fn lint_no_epoch_refuses_an_unknown_lint_and_the_baseline_flags() -> TestResult {
    let world = World::new()?;
    let tree = lint_tree()?;
    for args in [
        &["--json", "lint", "secrets"][..],
        &["--json", "lint", "--baseline", "b.json"],
        &["--json", "lint", "--accept-new"],
    ] {
        let output = world.eawf(tree.path(), args, &[])?;
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let document = json(&output)?;
        assert_eq!(document["errors"][0]["code"], "usage_error", "{args:?}");
        if args[2].starts_with("--") {
            assert_eq!(
                document["errors"][0]["remediation"],
                format!("not built in {VERSION}; planned for 0.1.0-dev.5"),
                "{args:?}"
            );
        }
    }
    Ok(())
}

/// Runs an import usage error in `world` and checks that it exits 1 with
/// `usage_error`, that its message satisfies `message`, and that no file of
/// the folders in `watched` changed.
fn assert_usage_error(
    world: &World,
    cwd: &Path,
    args: &[&str],
    watched: &[&Path],
    message: impl Fn(&str) -> bool,
) -> TestResult {
    let before = watched
        .iter()
        .map(|dir| snapshot(dir))
        .collect::<Result<Vec<_>, _>>()?;
    let output = world.eawf(cwd, args, &[])?;
    assert_eq!(
        output.status.code(),
        Some(1),
        "{args:?}: {}",
        stderr(&output)
    );
    let document = json(&output)?;
    assert_eq!(document["errors"][0]["code"], "usage_error", "{document}");
    let text = document["errors"][0]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(message(text), "{args:?}: {text}");
    for (dir, before) in watched.iter().zip(before) {
        assert_eq!(
            snapshot(dir)?,
            before,
            "{args:?} wrote under {}",
            dir.display()
        );
    }
    Ok(())
}

#[test]
fn import_usage_errors_exit_1_and_write_nothing() -> TestResult {
    let world = World::new()?;
    let repo = world.unpack("F2", "repo")?;
    git(&repo, &["init", "--quiet", "--initial-branch=work"])?;
    let from = world.unpack("F4", "from")?;
    git(&from, &["init", "--quiet", "--initial-branch=work"])?;
    let managed = world.path("managed");
    fs::create_dir_all(managed.join(".ea").join("state"))?;
    git(&managed, &["init", "--quiet", "--initial-branch=work"])?;
    let hub = world.hub();
    let watched = [
        repo.as_path(),
        from.as_path(),
        managed.as_path(),
        hub.as_path(),
    ];
    let path = |dir: &Path| dir.display().to_string();

    assert_usage_error(
        &world,
        &repo,
        &["--json", "import", "--from", &path(&from), "--shadow"],
        &watched,
        |text| text == "--from and --shadow exclude each other",
    )?;
    assert_usage_error(
        &world,
        &repo,
        &["--json", "import", "--from", &path(&repo.join(".ea"))],
        &watched,
        |text| text == "--from names the repository being imported",
    )?;
    assert_usage_error(
        &world,
        &world.path("home"),
        &[
            "--json",
            "import",
            "--repo",
            &path(&repo),
            "--from",
            &path(&managed),
        ],
        &watched,
        |text| text.starts_with("--from needs a 0.7 tree: ") && text.ends_with("is Managed"),
    )?;
    assert_usage_error(
        &world,
        &repo,
        &["--json", "import", "--registry", "--from", &path(&from)],
        &watched,
        |_| true,
    )?;
    assert_usage_error(
        &world,
        &repo,
        &["--json", "import", "--bundle", "b.tar"],
        &watched,
        |text| text.contains("--bundle"),
    )?;
    let output = world.eawf(&repo, &["--json", "import", "--bundle", "b.tar"], &[])?;
    assert_eq!(
        json(&output)?["errors"][0]["remediation"],
        format!("not built in {VERSION}; planned for 0.1.0-dev.6")
    );
    let args = ["--json", "import", "--shadow", "--allow-old-clients"];
    assert_usage_error(&world, &repo, &args, &watched, |text| {
        text == "eawf import --allow-old-clients has no handler in this build"
    })?;
    let output = world.eawf(&repo, &args, &[])?;
    assert_eq!(
        json(&output)?["errors"][0]["remediation"],
        format!("not built in {VERSION}; planned for 0.1.0-dev.5")
    );
    Ok(())
}

#[test]
fn import_verb_old_client_refusal_names_no_unbuilt_flag() -> TestResult {
    let world = World::new()?;
    let repo = world.unpack("F2", "repo")?;
    fs::create_dir_all(
        world
            .path("claude")
            .join("plugins")
            .join("cache")
            .join("eawf")
            .join("eawf")
            .join("0.7.3"),
    )?;
    let checkout = repo.display().to_string();

    let output = world.eawf(
        &world.path("home"),
        &["--json", "import", "--shadow", "--repo", &checkout],
        &[],
    )?;
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let document = json(&output)?;
    assert_eq!(document["errors"][0]["code"], "old_client", "{document}");
    let message = document["errors"][0]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(message.contains("0.7.3"), "{document}");
    assert!(
        !stdout(&output)?.contains("--allow-old-clients"),
        "{document}"
    );

    let output = world.eawf(
        &world.path("home"),
        &["import", "--shadow", "--repo", &checkout],
        &[],
    )?;
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let text = stderr(&output);
    assert!(text.contains("old_client"), "{text}");
    assert!(!text.contains("--allow-old-clients"), "{text}");
    Ok(())
}

#[test]
fn import_verb_summary_lists_each_shortened_title() -> TestResult {
    let world = World::new()?;
    let repo = world.unpack("F5", "repo")?;
    let ledger = repo
        .join(".ea")
        .join("generations")
        .join("gen-ca819f3245bf71a8")
        .join("ledger")
        .join("decision.jsonl");
    let text = fs::read_to_string(&ledger)?;
    let line = text
        .lines()
        .find(|line| line.contains("\"record_key\":\"D74\""))
        .ok_or("F5 holds D74")?;
    let mut row: Value = serde_json::from_str(line)?;
    let title = "Keep the widget catalogue in one sorted file so every reader finds items fast";
    row["record_key"] = "D200".into();
    row["payload"]["payload"]["key"] = "D200".into();
    row["payload"]["payload"]["title"] = title.into();
    fs::write(&ledger, format!("{text}{}\n", serde_json::to_string(&row)?))?;

    let output = world.eawf(
        &world.path("home"),
        &["import", "--shadow", "--repo", &repo.display().to_string()],
        &[],
    )?;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let text = stdout(&output)?;
    let shortened: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("shortened "))
        .collect();
    assert_eq!(
        shortened,
        ["shortened D200 title from 77 characters: title over the 72-character cap"],
        "{text}"
    );
    Ok(())
}

#[test]
fn import_verb_builds_the_shadow_folder_and_leaves_the_source() -> TestResult {
    let world = World::new()?;
    let repo = world.unpack("F2", "repo")?;
    let before = snapshot(&repo)?;
    let output = world.eawf(
        &world.path("home"),
        &[
            "--instance",
            "test-1133",
            "import",
            "--shadow",
            "--repo",
            &repo.display().to_string(),
        ],
        &[],
    )?;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let shadow = world.hub().join("shadow").join("PRFB");
    assert!(
        shadow.join(".ea").join("state").is_dir(),
        "{}",
        stdout(&output)?
    );
    assert!(shadow.join(".ea").join("config.toml").is_file());
    assert!(stdout(&output)?.starts_with("imported gen-5b0ad9062b04c597 (shadow): "));
    assert_eq!(
        snapshot(&repo)?,
        before,
        "the shadow import wrote its source"
    );
    Ok(())
}

#[test]
fn import_verb_leak_gate_prints_each_finding_once_in_both_modes() -> TestResult {
    let world = World::new()?;
    let repo = world.unpack("F2", "repo")?;
    let home_path = ["", "home", "someone", "notes"].join("/");
    write(
        &repo,
        ".ea/rules.yaml",
        format!("# notes kept in {home_path}\n"),
    )?;
    let checkout = repo.display().to_string();

    let cause = "leak gate: 1 findings: .ea/rules.yaml:1";
    let output = world.eawf(
        &world.path("home"),
        &["import", "--shadow", "--repo", &checkout],
        &[],
    )?;
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert_eq!(stdout(&output)?, "");
    let text = stderr(&output);
    let causes: Vec<&str> = text
        .lines()
        .filter_map(|line| line.strip_prefix("error: "))
        .collect();
    assert_eq!(causes, [cause], "{text}");
    assert_eq!(text.matches(".ea/rules.yaml:1").count(), 1, "{text}");
    assert!(
        text.ends_with("exit_code: 2 (VALIDATION_ERROR)\n"),
        "{text}"
    );

    let output = world.eawf(
        &world.path("home"),
        &["--json", "import", "--shadow", "--repo", &checkout],
        &[],
    )?;
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
    let document = json(&output)?;
    assert_eq!(document["status"], "refused", "{document}");
    assert_eq!(document["exit_name"], "VALIDATION_ERROR", "{document}");
    let errors = document["errors"].as_array().ok_or("no errors")?;
    assert_eq!(errors.len(), 1, "{document}");
    assert_eq!(errors[0]["code"], "import_leak_refused", "{document}");
    assert_eq!(errors[0]["message"], cause, "{document}");
    assert_eq!(
        stdout(&output)?.matches(".ea/rules.yaml:1").count(),
        1,
        "{document}"
    );
    Ok(())
}

#[test]
fn import_verb_dry_run_json_prints_one_row_per_action_and_writes_nothing() -> TestResult {
    let world = World::new()?;
    let repo = world.unpack("F2", "repo")?;
    git(&repo, &["init", "--quiet", "--initial-branch=work"])?;
    let before = snapshot(&repo)?;
    let status = git(&repo, &["status", "--porcelain"])?;

    let output = world.eawf(&repo, &["--json", "import", "--dry-run"], &[])?;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output)?;
    assert_eq!(document["operation"], "import");
    assert_eq!(document["result"]["outcome"], "planned");
    let actions = document["result"]["actions"]
        .as_array()
        .ok_or("no actions")?;
    assert!(!actions.is_empty());
    for action in actions {
        for key in ["step", "action", "from", "to", "bytes"] {
            assert!(action.get(key).is_some(), "{action} lacks {key}");
        }
    }
    assert_eq!(snapshot(&repo)?, before, "the dry run wrote the repository");
    assert_eq!(git(&repo, &["status", "--porcelain"])?, status);

    let output = world.eawf(&repo, &["import", "--dry-run"], &[])?;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output)?.lines().count(), actions.len());
    Ok(())
}

/// A 0.7 registry in the world's home folder naming the F2 tree as a main
/// checkout under PRFB and a path that does not exist under GONE.
fn legacy_registry(world: &World) -> Result<PathBuf, Box<dyn Error>> {
    let prfb = world.path("prfb");
    fs::create_dir_all(&prfb)?;
    git(&prfb, &["init", "--quiet", "--initial-branch=main"])?;
    git(&prfb, &["commit", "--quiet", "--allow-empty", "-m", "init"])?;
    world.unpack("F2", "prfb")?;
    let entry = |code: &str, path: PathBuf| json!({"code": code, "path": path, "title": null});
    let registry = json!({
        "version": "1",
        "repos": {
            "GONE": entry("GONE", world.path("gone")),
            "PRFB": entry("PRFB", prfb),
        },
    });
    let source = world.path("home").join(".eawf").join("registry.json");
    write(
        &world.path("home"),
        ".eawf/registry.json",
        serde_json::to_vec_pretty(&registry)?,
    )?;
    Ok(source)
}

#[test]
fn import_verb_registry_dry_run_prints_the_report_and_writes_nothing() -> TestResult {
    let world = World::new()?;
    let source = legacy_registry(&world)?;
    let bytes = fs::read(&source)?;
    let hub_before = snapshot(&world.hub())?;

    let output = world.eawf(
        &world.path("home"),
        &[
            "--instance",
            "test-1133",
            "import",
            "--registry",
            "--dry-run",
        ],
        &[],
    )?;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let text = stdout(&output)?;
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(lines[0].starts_with("GONE: not registered; "), "{text}");
    assert!(lines[1].starts_with("PRFB: registered at "), "{text}");
    assert_eq!(fs::read(&source)?, bytes);
    assert_eq!(
        snapshot(&world.hub())?,
        hub_before,
        "the dry run wrote the hub home"
    );

    let output = world.eawf(
        &world.path("home"),
        &["--json", "import", "--registry"],
        &[],
    )?;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document = json(&output)?;
    assert_eq!(document["result"]["rows"].as_array().map(Vec::len), Some(2));
    let registry: Value = serde_json::from_slice(&fs::read(world.hub().join("registry.json"))?)?;
    assert!(registry["repos"]["PRFB"].is_object(), "{registry}");
    let archive = PathBuf::from(document["result"]["archive"].as_str().ok_or("no archive")?);
    assert_eq!(fs::read(archive)?, bytes);
    assert_eq!(fs::read(&source)?, bytes, "the 0.7 registry changed");
    Ok(())
}

#[test]
fn import_verb_registry_refuses_a_missing_or_broken_source() -> TestResult {
    let world = World::new()?;
    let home = world.path("home");
    let output = world.eawf(&home, &["--json", "import", "--registry", "--dry-run"], &[])?;
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(json(&output)?["errors"][0]["code"], "usage_error");

    write(&home, ".eawf/registry.json", "{\"version\": \"2\"}")?;
    let output = world.eawf(&home, &["--json", "import", "--registry", "--dry-run"], &[])?;
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert_eq!(
        json(&output)?["errors"][0]["code"],
        "schema_validation_failed"
    );
    Ok(())
}

#[test]
fn import_verb_registry_prints_a_codeless_failure_once_in_both_modes() -> TestResult {
    let world = World::new()?;
    legacy_registry(&world)?;
    // A folder where the instance registry belongs cannot be read, a
    // failure no code of the closed set names.
    fs::create_dir(world.hub().join("registry.json"))?;
    let home = world.path("home");

    let output = world.eawf(&home, &["import", "--registry"], &[])?;
    assert_eq!(output.status.code(), Some(5), "{}", stderr(&output));
    let text = stderr(&output);
    let causes: Vec<&str> = text
        .lines()
        .filter_map(|line| line.strip_prefix("error: "))
        .collect();
    assert_eq!(causes.len(), 1, "{text}");
    assert!(causes[0].contains("registry.json"), "{text}");
    assert!(text.ends_with("exit_code: 5 (INTERNAL_ERROR)\n"), "{text}");

    // Under --json the cause is the message of one refusal on stdout.
    let output = world.eawf(&home, &["--json", "import", "--registry"], &[])?;
    assert_eq!(output.status.code(), Some(5), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
    let document = json(&output)?;
    assert_eq!(document["exit_name"], "INTERNAL_ERROR", "{document}");
    assert_eq!(document["errors"], json!([]), "{document}");
    assert!(
        document["message"]
            .as_str()
            .is_some_and(|message| message.contains("registry.json")),
        "{document}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn import_verb_registry_exits_4_while_the_instance_hub_runs() -> TestResult {
    let world = World::new()?;
    let source = legacy_registry(&world)?;
    let hub = eawf_testkit::Hub::spawn()?;
    let home = hub.home();
    let registry = home.path().join("registry.json");
    let before = fs::read(&registry).ok();

    let output = world.eawf(
        &world.path("home"),
        &[
            "--json",
            "--instance",
            home.instance(),
            "import",
            "--registry",
        ],
        &[("EAWF_HOME", home.path())],
    )?;
    assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
    let document = json(&output)?;
    assert_eq!(document["errors"][0]["code"], "hub_running", "{document}");
    assert_eq!(fs::read(&registry).ok(), before, "the registry changed");
    assert!(source.is_file());

    // Every hub verb the hint names is one.
    let hint = document["errors"][0]["remediation"]
        .as_str()
        .ok_or("no remediation")?;
    let verbs: Vec<&str> = hint
        .split("eawf hub ")
        .skip(1)
        .filter_map(|rest| rest.split([' ', ',']).next())
        .collect();
    assert_eq!(verbs.len(), 2, "{hint}");
    for verb in verbs {
        let help = world.eawf(&world.path("home"), &["hub", verb, "--help"], &[])?;
        assert_eq!(
            help.status.code(),
            Some(0),
            "eawf hub {verb}: {}",
            stderr(&help)
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
/// The F2 and F4 trees share two keys, so the merge refuses after step 0;
/// that it gets past step 0 at all proves the hub let the repository go.
fn import_verb_releases_a_repository_its_hub_owns_and_claims_it_back() -> TestResult {
    let world = World::new()?;
    let repo = world.unpack("F2", "repo")?;
    git(&repo, &["init", "--quiet", "--initial-branch=work"])?;
    git(&repo, &["add", "-A"])?;
    git(&repo, &["commit", "--quiet", "-m", "root"])?;
    let output = world.eawf(&repo, &["import"], &[])?;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    git(
        &repo,
        &["commit", "--quiet", "-m", "state: import the 0.7 tree"],
    )?;
    let from = world.unpack("F4", "from")?;
    git(&from, &["init", "--quiet", "--initial-branch=work"])?;

    let hub = eawf_testkit::Hub::spawn()?;
    let home = hub.home();
    let added = hub.client()?.call(
        "repo.add",
        &json!({"idempotency_key": "add-before", "path": repo}),
    )?;
    assert!(added.get("result").is_some(), "{added}");

    let from = from.display().to_string();
    let output = world.eawf(
        &repo,
        &[
            "--json",
            "--instance",
            home.instance(),
            "import",
            "--from",
            &from,
        ],
        &[("EAWF_HOME", home.path())],
    )?;
    assert_eq!(output.status.code(), Some(5), "{}", stderr(&output));
    let document = json(&output)?;
    assert_eq!(
        document["errors"][0]["code"], "import_key_collision",
        "{document}"
    );

    // The hub has the repository registered again after the refusal.
    let registry: Value = serde_json::from_slice(&fs::read(home.path().join("registry.json"))?)?;
    let codes: Vec<&String> = registry["repos"]
        .as_object()
        .ok_or("no repos")?
        .keys()
        .collect();
    assert_eq!(codes, ["PRFB"], "{registry}");
    Ok(())
}

/// Every `writer.instance` named anywhere in `value`.
fn writer_instances(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if let Some(instance) = map
                .get("writer")
                .and_then(|writer| writer.get("instance"))
                .and_then(Value::as_str)
            {
                found.push(instance.to_owned());
            }
            map.values()
                .for_each(|value| writer_instances(value, found));
        }
        Value::Array(items) => items
            .iter()
            .for_each(|value| writer_instances(value, found)),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

#[test]
fn import_verb_records_the_selected_instance_as_the_writer() -> TestResult {
    let world = World::new()?;
    let repo = world.unpack("F2", "repo")?;
    git(&repo, &["init", "--quiet", "--initial-branch=work"])?;
    git(&repo, &["add", "-A"])?;
    git(&repo, &["commit", "--quiet", "-m", "root"])?;

    let output = world.eawf(&repo, &["--instance", "dev", "import"], &[])?;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let log = Repo {
        main_root: repo.clone(),
        class: Class::Managed,
    }
    .runtime(RuntimeKind::Log)?;
    let mut found = Vec::new();
    for (path, bytes) in snapshot(&log)? {
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        for line in text.lines() {
            if let Ok(value) = serde_json::from_str::<Value>(line) {
                writer_instances(&value, &mut found);
            } else {
                assert!(!line.contains("\"writer\""), "{}: {line}", path.display());
            }
        }
    }
    assert!(!found.is_empty(), "no segment header names a writer");
    assert!(found.iter().all(|instance| instance == "dev"), "{found:?}");
    Ok(())
}

#[test]
fn import_verb_config_only_dry_run_reports_what_the_real_run_converts() -> TestResult {
    let world = World::new()?;
    let repo = world.unpack("F2", "repo")?;
    let before = snapshot(&repo)?;
    let hub_before = snapshot(&world.hub())?;

    let output = world.eawf(
        &repo,
        &["--json", "import", "--config-only", "--dry-run"],
        &[],
    )?;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let planned = json(&output)?["result"]["rows"].clone();
    assert!(
        planned.as_array().is_some_and(|rows| !rows.is_empty()),
        "{planned}"
    );
    assert_eq!(snapshot(&repo)?, before, "the dry run wrote the repository");
    assert_eq!(
        snapshot(&world.hub())?,
        hub_before,
        "the dry run left its scratch folder"
    );

    let output = world.eawf(&repo, &["--json", "import", "--config-only"], &[])?;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(json(&output)?["result"]["rows"], planned);
    assert!(repo.join(".ea").join("config.toml").is_file());

    let output = world.eawf(&repo, &["import", "--config-only"], &[])?;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output)?, "", "a second run converted again");
    let output = world.eawf(&repo, &["import", "--config-only", "--dry-run"], &[])?;
    assert_eq!(
        stdout(&output)?,
        "",
        "a dry run after the real run reports rows"
    );

    let managed = world.path("managed");
    fs::create_dir_all(managed.join(".ea").join("state"))?;
    let output = world.eawf(&managed, &["--json", "import", "--config-only"], &[])?;
    assert_eq!(output.status.code(), Some(1));
    let message = json(&output)?["errors"][0]["message"].clone();
    assert!(
        message
            .as_str()
            .is_some_and(|text| text.ends_with("is Managed")),
        "{message}"
    );
    Ok(())
}
