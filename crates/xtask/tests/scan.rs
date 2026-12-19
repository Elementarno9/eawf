//! `cargo xtask scan` on fixture repositories: the identity gate over
//! commit and tag addresses, the leak scan on stand-ins of the real
//! defects, and the state-only range CI must still scan.
//!
//! The stand-ins are joined at runtime by the `samples` module, so the tree
//! holds no line that reads as a leak; leak-shaped literals in this file
//! are joined from parts for the same reason.

mod common;
mod samples;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use anyhow::{Context, Result};
use common::TempRepo;
use samples::MACHINE;
use saphyr::{LoadableYamlNode, Yaml};
use sha2::{Digest, Sha256};

const NOREPLY: &str = "12345+fixture@users.noreply.github.com";
const BOT: &str = "41898282+github-actions[bot]@users.noreply.github.com";
const GITHUB_NOREPLY: &str = "noreply@github.com";

fn reserved_address() -> String {
    ["someone", "@", "example.com"].concat()
}

fn personal_address() -> String {
    ["fixture.person", "@", "mail-box.co"].concat()
}

/// Runs the xtask binary in `cwd` with git's global and system
/// configuration ignored, as `TempRepo` does, and `deny` as the deny list.
fn xtask(cwd: &Path, args: &[&str], deny: Option<&str>) -> Result<Output> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xtask"));
    command
        .args(args)
        .current_dir(cwd)
        .env(
            "GIT_CONFIG_GLOBAL",
            cwd.join(".git").join("no-global-config"),
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("EAWF_LEAK_DENY_SHA256");
    if let Some(deny) = deny {
        command.env("EAWF_LEAK_DENY_SHA256", deny);
    }
    command.output().context("start the xtask binary")
}

fn stdout(output: &Output) -> Result<Vec<String>> {
    Ok(String::from_utf8(output.stdout.clone())?
        .lines()
        .map(str::to_owned)
        .collect())
}

/// Commits everything staged as `email`, author and committer alike unless
/// `author` is given, and returns the commit id.
fn commit(repo: &TempRepo, email: &str, author: Option<&str>) -> Result<String> {
    let identity = format!("user.email={email}");
    let mut args = vec![
        "-c",
        identity.as_str(),
        "commit",
        "--quiet",
        "--allow-empty",
    ];
    let author = author.map(|address| format!("fixture <{address}>"));
    if let Some(author) = &author {
        args.extend(["--author", author.as_str()]);
    }
    args.extend(["--message", "fixture"]);
    repo.git(&args)?;
    Ok(repo.git(&["rev-parse", "HEAD"])?.trim().to_owned())
}

fn range<'a>(base: &'a str, head: &'a str) -> [&'a str; 5] {
    ["scan", "--base", base, "--head", head]
}

/// Writes every leak stand-in into the working tree of `repo` and stages
/// it.
fn write_leak_fixtures(repo: &TempRepo) -> Result<()> {
    for (name, text) in [
        ("allowed.txt", samples::allowed()),
        ("ledger.jsonl", samples::ledger()),
        ("pyproject.toml", samples::pyproject()),
    ] {
        fs::write(repo.path().join(name), text)?;
    }
    repo.git(&["add", "--all"])?;
    Ok(())
}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The findings of the stand-ins: `pyproject.toml` line 9 carries
/// the author address, the ledger lines the address, the absolute paths
/// and the machine name, and every line of `allowed.txt` passes.
fn expected_leaks(with_deny: bool) -> Vec<String> {
    let mut lines = vec!["ledger.jsonl:1: personal_email".to_owned()];
    for line in 2..=6 {
        lines.push(format!("ledger.jsonl:{line}: absolute_path"));
    }
    let hostnames = if with_deny { 7..=11 } else { 7..=10 };
    for line in hostnames {
        lines.push(format!("ledger.jsonl:{line}: hostname"));
    }
    for kind in ["personal_email", "absolute_path", "hostname"] {
        lines.push(format!("ledger.jsonl:12: {kind}"));
    }
    lines.push("pyproject.toml:9: personal_email".to_owned());
    lines
}

#[test]
fn identity_gate_refuses_a_reserved_domain_author() -> Result<()> {
    let repo = TempRepo::init()?;
    let base = commit(&repo, NOREPLY, None)?;
    let head = commit(&repo, NOREPLY, Some(&reserved_address()))?;

    let output = xtask(repo.path(), &range(&base, &head), None)?;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output)?, [format!("{head}: identity")]);
    Ok(())
}

#[test]
fn identity_gate_refuses_a_reserved_domain_committer() -> Result<()> {
    let repo = TempRepo::init()?;
    let base = commit(&repo, NOREPLY, None)?;
    let head = commit(&repo, &reserved_address(), Some(NOREPLY))?;

    let output = xtask(repo.path(), &range(&base, &head), None)?;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output)?, [format!("{head}: identity")]);
    Ok(())
}

#[test]
fn identity_gate_refuses_an_annotated_tag_tagger() -> Result<()> {
    let repo = TempRepo::init()?;
    let base = commit(&repo, NOREPLY, None)?;
    let head = commit(&repo, NOREPLY, None)?;
    let identity = format!("user.email={}", reserved_address());
    repo.git(&[
        "-c",
        identity.as_str(),
        "tag",
        "--annotate",
        "v1",
        "--message",
        "v1",
    ])?;
    let tag = repo.git(&["rev-parse", "refs/tags/v1"])?.trim().to_owned();

    let output = xtask(repo.path(), &range(&base, &head), None)?;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output)?, [format!("{tag}: identity")]);
    Ok(())
}

#[test]
fn identity_gate_passes_noreply_bot_and_lightweight_tags() -> Result<()> {
    let repo = TempRepo::init()?;
    let base = commit(&repo, NOREPLY, None)?;
    commit(&repo, BOT, None)?;
    commit(&repo, GITHUB_NOREPLY, Some(NOREPLY))?;
    let head = commit(&repo, NOREPLY, Some(BOT))?;
    let identity = format!("user.email={NOREPLY}");
    repo.git(&[
        "-c",
        identity.as_str(),
        "tag",
        "--annotate",
        "v1",
        "--message",
        "v1",
    ])?;
    // A lightweight tag has no tagger; the fixture identity of the
    // repository is empty, which a lightweight tag must not inherit.
    repo.git(&["tag", "light"])?;

    for args in [&range(&base, &head)[..], &["scan", "--all"]] {
        let output = xtask(repo.path(), args, None)?;
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        assert!(stdout(&output)?.is_empty(), "{args:?}");
    }
    Ok(())
}

#[test]
fn identity_gate_all_checks_commits_outside_the_range() -> Result<()> {
    let repo = TempRepo::init()?;
    let base = commit(&repo, NOREPLY, None)?;
    let head = commit(&repo, NOREPLY, None)?;
    repo.git(&["checkout", "--quiet", "-b", "side", base.as_str()])?;
    let side = commit(&repo, &reserved_address(), None)?;

    let in_range = xtask(repo.path(), &range(&base, &head), None)?;
    assert_eq!(in_range.status.code(), Some(0));
    let all = xtask(repo.path(), &["scan", "--all"], None)?;
    assert_eq!(all.status.code(), Some(1));
    assert_eq!(stdout(&all)?, [format!("{side}: identity")]);
    Ok(())
}

#[test]
fn leak_scan_real_defects_report_each_kind_without_the_value() -> Result<()> {
    let repo = TempRepo::init()?;
    let base = commit(&repo, NOREPLY, None)?;
    write_leak_fixtures(&repo)?;
    let head = commit(&repo, NOREPLY, None)?;
    let deny = sha256_hex(MACHINE);

    let output = xtask(repo.path(), &range(&base, &head), Some(&deny))?;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output)?, expected_leaks(true));
    assert!(output.stderr.is_empty());

    // Without the deny list the bare machine name passes; the suffixed
    // names and private addresses do not depend on it.
    let output = xtask(repo.path(), &range(&base, &head), None)?;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output)?, expected_leaks(false));
    Ok(())
}

#[test]
fn leak_scan_real_defects_staged_and_all_match_the_range() -> Result<()> {
    let repo = TempRepo::init()?;
    commit(&repo, NOREPLY, None)?;
    write_leak_fixtures(&repo)?;
    let deny = sha256_hex(MACHINE);

    let staged = xtask(repo.path(), &["scan", "--staged"], Some(&deny))?;
    assert_eq!(staged.status.code(), Some(1));
    assert_eq!(stdout(&staged)?, expected_leaks(true));

    commit(&repo, NOREPLY, None)?;
    let all = xtask(repo.path(), &["scan", "--all"], Some(&deny))?;
    assert_eq!(all.status.code(), Some(1));
    assert_eq!(stdout(&all)?, expected_leaks(true));
    Ok(())
}

#[test]
fn leak_scan_real_defects_only_reports_the_named_kinds() -> Result<()> {
    let repo = TempRepo::init()?;
    commit(&repo, NOREPLY, None)?;
    write_leak_fixtures(&repo)?;

    let emails = xtask(
        repo.path(),
        &["scan", "--staged", "--only", "personal_email"],
        None,
    )?;
    assert_eq!(emails.status.code(), Some(1));
    assert_eq!(
        stdout(&emails)?,
        [
            "ledger.jsonl:1: personal_email",
            "ledger.jsonl:12: personal_email",
            "pyproject.toml:9: personal_email",
        ]
    );
    let args = ["scan", "--staged", "--only", "absolute_path,hostname"];
    let paths = xtask(repo.path(), &args, None)?;
    assert_eq!(paths.status.code(), Some(1));
    let expected: Vec<String> = expected_leaks(false)
        .into_iter()
        .filter(|line| !line.ends_with("personal_email"))
        .collect();
    assert_eq!(stdout(&paths)?, expected);
    Ok(())
}

#[test]
fn leak_scan_real_defects_allowed_lines_pass() -> Result<()> {
    let repo = TempRepo::init()?;
    let allowed = samples::allowed();
    // The allowed lines hold a reserved-domain address and a marked line
    // that carries every kind; without its marker that line is reported.
    assert!(allowed.contains(&["@", "example.com"].concat()));
    let marked = allowed
        .lines()
        .position(|line| line.contains("eawf: allow-leak"))
        .context("allowed.txt has a marked line")?;
    fs::write(repo.path().join("allowed.txt"), &allowed)?;
    repo.git(&["add", "allowed.txt"])?;

    let output = xtask(
        repo.path(),
        &["scan", "--staged"],
        Some(&sha256_hex(MACHINE)),
    )?;
    assert_eq!(output.status.code(), Some(0));
    assert!(stdout(&output)?.is_empty());

    let unmarked = allowed.replace("eawf: allow-leak", "");
    fs::write(repo.path().join("allowed.txt"), unmarked)?;
    repo.git(&["add", "allowed.txt"])?;
    let output = xtask(repo.path(), &["scan", "--staged"], None)?;
    assert_eq!(output.status.code(), Some(1));
    let line = marked + 1;
    assert_eq!(
        stdout(&output)?,
        ["personal_email", "absolute_path", "hostname"]
            .map(|kind| format!("allowed.txt:{line}: {kind}"))
    );
    Ok(())
}

/// A repository whose head changes only one file under `.ea/`, appending
/// `added` to it; returns the repository, base and head.
fn state_only_range(added: &str) -> Result<(TempRepo, String, String)> {
    let repo = TempRepo::init()?;
    fs::create_dir_all(repo.path().join(".ea/state"))?;
    fs::write(repo.path().join("README.md"), "fixture\n")?;
    let rows = repo.path().join(".ea/state/decisions.jsonl");
    fs::write(&rows, "{\"key\":\"D1\",\"by\":\"operator\"}\n")?;
    repo.git(&["add", "--all"])?;
    let base = commit(&repo, NOREPLY, None)?;
    fs::write(
        &rows,
        format!("{{\"key\":\"D1\",\"by\":\"operator\"}}\n{added}\n"),
    )?;
    repo.git(&["add", "--all"])?;
    let head = commit(&repo, NOREPLY, None)?;
    let changed = repo.git(&["diff", "--name-only", &format!("{base}...{head}")])?;
    assert_eq!(changed, ".ea/state/decisions.jsonl\n");
    Ok((repo, base, head))
}

#[test]
fn scan_state_only_range_adding_a_personal_email_exits_1() -> Result<()> {
    let row = format!("{{\"key\":\"D2\",\"by\":\"{}\"}}", personal_address());
    let (repo, base, head) = state_only_range(&row)?;

    let output = xtask(repo.path(), &range(&base, &head), None)?;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stdout(&output)?,
        [".ea/state/decisions.jsonl:2: personal_email"]
    );
    Ok(())
}

#[test]
fn scan_state_only_range_without_the_address_exits_0() -> Result<()> {
    let (repo, base, head) = state_only_range("{\"key\":\"D2\",\"by\":\"operator\"}")?;

    let output = xtask(repo.path(), &range(&base, &head), None)?;
    assert_eq!(output.status.code(), Some(0));
    assert!(stdout(&output)?.is_empty());
    Ok(())
}

#[test]
fn scan_state_only_range_leak_hooks_run_the_staged_scan() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")?;
    let text = fs::read_to_string(root.join(".pre-commit-config.yaml"))?;
    let documents = Yaml::load_from_str(&text)?;
    let repos = documents
        .first()
        .and_then(|config| config.as_mapping_get("repos"))
        .and_then(Yaml::as_sequence)
        .context("the config has a repos list")?;
    let local = repos
        .iter()
        .find(|repo| repo.as_mapping_get("repo").and_then(Yaml::as_str) == Some("local"))
        .and_then(|repo| repo.as_mapping_get("hooks"))
        .and_then(Yaml::as_sequence)
        .context("the config has local hooks")?;

    for (id, entry) in [
        (
            "path-leak-lint",
            "cargo xtask scan --staged --only absolute_path,hostname",
        ),
        (
            "email-leak-lint",
            "cargo xtask scan --staged --only personal_email",
        ),
    ] {
        let hook = local
            .iter()
            .find(|hook| hook.as_mapping_get("id").and_then(Yaml::as_str) == Some(id))
            .with_context(|| format!("the local hook {id}"))?;
        let field = |key: &str| hook.as_mapping_get(key);
        assert_eq!(field("entry").and_then(Yaml::as_str), Some(entry), "{id}");
        assert_eq!(
            field("language").and_then(Yaml::as_str),
            Some("system"),
            "{id}"
        );
        assert_eq!(
            field("pass_filenames").and_then(Yaml::as_bool),
            Some(false),
            "{id}"
        );
    }
    Ok(())
}

#[test]
fn scan_refuses_usage_errors_with_exit_2() -> Result<()> {
    let repo = TempRepo::init()?;
    let head = commit(&repo, NOREPLY, None)?;
    for args in [
        &["scan"][..],
        &["scan", "--base", head.as_str()],
        &["scan", "--head", head.as_str()],
        &["scan", "--all", "--staged"],
        &["scan", "--all", "--only", "secrets"],
        &[
            "scan",
            "--base",
            "no-such-revision",
            "--head",
            head.as_str(),
        ],
    ] {
        let output = xtask(repo.path(), args, None)?;
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
    }
    let output = xtask(repo.path(), &["scan", "--all"], Some("not-a-digest"))?;
    assert_eq!(output.status.code(), Some(2));
    Ok(())
}

#[test]
fn scan_of_an_empty_scope_exits_0() -> Result<()> {
    let repo = TempRepo::init()?;
    let staged = xtask(repo.path(), &["scan", "--staged"], None)?;
    assert_eq!(staged.status.code(), Some(0));
    let head = commit(&repo, NOREPLY, None)?;
    let same = xtask(repo.path(), &range(&head, &head), None)?;
    assert_eq!(same.status.code(), Some(0));
    assert!(stdout(&same)?.is_empty());
    Ok(())
}
