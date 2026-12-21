//! `eawf statusline install` against the Claude Code settings file, and
//! `eawf hook run`, the stand-down for hook entries of an eawf 0.7 plugin,
//! run against the built binaries. `eawf hook run` runs the `eawf-hook`
//! beside `eawf`, so the tests build it into the folder of the `eawf`
//! under test when no run has.
#![cfg(unix)]

use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;

use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// The binary under test.
const EAWF: &str = env!("CARGO_BIN_EXE_eawf");

/// The settings line `install` writes, as `--print` shows it.
const LINE: &str = "\"statusLine\": {\"type\": \"command\", \"command\": \"eawf cc statusline\", \"refreshInterval\": 30}\n";

/// Runs `eawf` with `args` in `cwd`, with a cleared environment holding
/// `PATH` and `HOME`, and `stdin` written to it.
fn eawf(home: &Path, cwd: &Path, args: &[&str], stdin: &[u8]) -> io::Result<Output> {
    let mut child = Command::new(EAWF)
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut input) = child.stdin.take() {
        let _ = input.write_all(stdin);
    }
    child.wait_with_output()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The `eawf-hook` binary in the folder of [`EAWF`], built once per
/// process with the Cargo that runs the tests.
///
/// [`EAWF`] is `<target-dir>/<profile-folder>/eawf`, so the build takes
/// its target folder and profile from that path: a run with its own target
/// folder (`--target-dir`, cargo llvm-cov) then gets `eawf-hook` beside
/// `eawf` instead of in Cargo's default folder.
///
/// # Errors
///
/// The build failing or yielding no `eawf-hook`, or the built `eawf-hook`
/// landing outside the folder of [`EAWF`].
fn build_hook() -> Result<(), Box<dyn Error>> {
    static BUILT: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    let built = BUILT.get_or_init(|| {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
        let profile_dir = Path::new(EAWF)
            .parent()
            .ok_or_else(|| format!("{EAWF} has no folder"))?;
        let target_dir = profile_dir
            .parent()
            .ok_or_else(|| format!("{EAWF} has no target folder"))?;
        let profile = match profile_dir.file_name().and_then(|name| name.to_str()) {
            Some("debug") | None => "dev",
            Some(name) => name,
        };
        let output = Command::new(cargo)
            .args(["build", "--locked", "-p", "eawf-hook", "--bin", "eawf-hook"])
            .args(["--profile", profile])
            .arg("--target-dir")
            .arg(target_dir)
            .arg("--message-format=json")
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .stdin(Stdio::null())
            .stderr(Stdio::inherit())
            .output()
            .map_err(|error| error.to_string())?;
        if !output.status.success() {
            return Err(format!("building eawf-hook exited with {}", output.status));
        }
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|message| {
                message["reason"] == "compiler-artifact" && message["target"]["name"] == "eawf-hook"
            })
            .find_map(|message| message["executable"].as_str().map(PathBuf::from))
            .ok_or_else(|| "cargo built no eawf-hook executable".to_owned())
    });
    let path = built.clone()?;
    if path.parent() != Path::new(EAWF).parent() {
        return Err(format!("{} is not beside {EAWF}", path.display()).into());
    }
    Ok(())
}

/// A managed repository in a new folder `name` under `root`.
fn managed(root: &Path, name: &str) -> io::Result<PathBuf> {
    let dir = root.join(name);
    fs::create_dir(&dir)?;
    let status = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", root)
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!("git init exited {status}")));
    }
    fs::create_dir_all(dir.join(".ea/state"))?;
    fs::write(dir.join(".ea/state/decisions.jsonl"), "")?;
    fs::write(
        dir.join(".ea/config.toml"),
        "schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n",
    )?;
    Ok(dir)
}

/// The rows of `repo`'s health log.
fn health_rows(repo: &Path) -> Result<Vec<Value>, Box<dyn Error>> {
    let path = repo.join(".ea/local/runtime/hooks/health.jsonl");
    if !path.exists() {
        return Ok(Vec::new());
    }
    fs::read_to_string(path)?
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

#[test]
fn statusline_and_hook_run_install_respects_the_settings_file() -> TestResult {
    let root = TempDir::new()?;
    let home = root.path().join("home");
    let settings = home.join(".claude/settings.json");
    fs::create_dir_all(home.join(".claude"))?;
    let install = |args: &[&str]| -> io::Result<Output> {
        let mut all = vec!["statusline", "install"];
        all.extend(args);
        eawf(&home, root.path(), &all, b"")
    };

    // No file yet: written.
    let fresh = install(&[])?;
    assert_eq!(fresh.status.code(), Some(0), "{fresh:?}");
    let written: Value = serde_json::from_slice(&fs::read(&settings)?)?;
    assert_eq!(written["statusLine"]["command"], "eawf cc statusline");
    assert_eq!(written["statusLine"]["refreshInterval"], 30);

    // --print writes nothing.
    let other = "{\n  \"model\": \"opus\",\n  \"statusLine\": {\"type\": \"command\", \"command\": \"mine\"},\n  \"env\": {\"A\": \"1\"}\n}\n";
    fs::write(&settings, other)?;
    let printed = install(&["--print"])?;
    assert_eq!(printed.status.code(), Some(0));
    assert_eq!(text(&printed.stdout), LINE);
    assert_eq!(fs::read_to_string(&settings)?, other);

    // Another value: refused without --yes, replaced in place with it.
    let refused = install(&[])?;
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(text(&refused.stdout).contains("\"mine\""));
    assert_eq!(fs::read_to_string(&settings)?, other);
    let replaced = install(&["--yes"])?;
    assert_eq!(replaced.status.code(), Some(0), "{replaced:?}");
    let expected = other.replace(
        "{\"type\": \"command\", \"command\": \"mine\"}",
        LINE.trim_end().trim_start_matches("\"statusLine\": "),
    );
    assert_eq!(fs::read_to_string(&settings)?, expected);

    // The same value, in any key order: nothing to do.
    let same = "{\"statusLine\": {\"refreshInterval\": 30, \"command\": \"eawf cc statusline\", \"type\": \"command\"}}";
    fs::write(&settings, same)?;
    let unchanged = install(&[])?;
    assert_eq!(unchanged.status.code(), Some(0));
    assert_eq!(fs::read_to_string(&settings)?, same);

    // Read-only: exit 6, the line on stdout, the file untouched.
    let bare = "{\"model\": \"opus\"}\n";
    fs::write(&settings, bare)?;
    fs::set_permissions(&settings, fs::Permissions::from_mode(0o444))?;
    let blocked = install(&[])?;
    fs::set_permissions(&settings, fs::Permissions::from_mode(0o644))?;
    assert_eq!(blocked.status.code(), Some(6), "{blocked:?}");
    assert_eq!(text(&blocked.stdout), LINE);
    let stderr = text(&blocked.stderr);
    assert!(
        stderr.starts_with("error: statusline not installed: "),
        "{stderr}"
    );
    assert!(
        stderr.ends_with("exit_code: 6 (NEEDS_OPERATOR)\n"),
        "{stderr}"
    );
    assert_eq!(fs::read_to_string(&settings)?, bare);
    Ok(())
}

/// All of `output`'s stdout, parsed as one JSON document.
fn document(output: &Output) -> Result<Value, Box<dyn Error>> {
    serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("stdout is not one JSON document: {error}: {output:?}").into())
}

/// Runs `eawf statusline install --json` with `args` against a test home
/// whose user settings file holds `settings` when given, and returns the
/// run and the settings file.
fn install_json(
    root: &TempDir,
    settings: Option<&str>,
    args: &[&str],
) -> Result<(Output, PathBuf), Box<dyn Error>> {
    let home = root.path().join("home");
    let path = home.join(".claude/settings.json");
    fs::create_dir_all(home.join(".claude"))?;
    if let Some(settings) = settings {
        fs::write(&path, settings)?;
    }
    let mut all = vec!["statusline", "install", "--json"];
    all.extend(args);
    Ok((eawf(&home, root.path(), &all, b"")?, path))
}

/// A settings file holding a status line of another command.
const OTHER: &str = "{\"statusLine\": {\"type\": \"command\", \"command\": \"mine\"}}\n";

#[test]
fn statusline_install_print_under_json_prints_exactly_one_document() -> TestResult {
    let root = TempDir::new()?;
    let (printed, _) = install_json(&root, None, &["--print"])?;
    assert_eq!(printed.status.code(), Some(0), "{printed:?}");
    let envelope = document(&printed)?;
    assert_eq!(envelope["status"], "ok", "{envelope}");
    assert_eq!(envelope["result"]["outcome"], "printed", "{envelope}");
    Ok(())
}

#[test]
fn statusline_install_refusing_another_line_under_json_prints_exactly_one_document() -> TestResult {
    let root = TempDir::new()?;
    let (refused, settings) = install_json(&root, Some(OTHER), &[])?;
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    let envelope = document(&refused)?;
    assert_eq!(envelope["status"], "refused", "{envelope}");
    assert_eq!(envelope["errors"][0]["code"], "usage_error", "{envelope}");
    assert!(
        envelope["errors"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("\"mine\"")),
        "{envelope}"
    );
    assert_eq!(fs::read_to_string(settings)?, OTHER);
    Ok(())
}

#[test]
fn statusline_install_of_a_read_only_file_under_json_prints_exactly_one_document() -> TestResult {
    let root = TempDir::new()?;
    let home = root.path().join("home");
    let settings = home.join(".claude/settings.json");
    fs::create_dir_all(home.join(".claude"))?;
    fs::write(&settings, OTHER)?;
    fs::set_permissions(&settings, fs::Permissions::from_mode(0o444))?;
    let (blocked, _) = install_json(&root, None, &["--yes"])?;
    fs::set_permissions(&settings, fs::Permissions::from_mode(0o644))?;
    assert_eq!(blocked.status.code(), Some(6), "{blocked:?}");
    let envelope = document(&blocked)?;
    assert_eq!(envelope["status"], "refused", "{envelope}");
    assert_eq!(envelope["exit_name"], "NEEDS_OPERATOR", "{envelope}");
    assert_eq!(text(&blocked.stderr), "");
    assert_eq!(fs::read_to_string(&settings)?, OTHER);
    Ok(())
}

#[test]
fn statusline_install_and_hook_health_ack_honour_the_workspace_flag() -> TestResult {
    build_hook()?;
    let root = TempDir::new()?;
    let home = root.path().join("home");
    fs::create_dir(&home)?;
    let repo = managed(root.path(), "main")?;
    let plain = root.path().join("plain");
    fs::create_dir(&plain)?;
    let workspace = repo.to_string_lossy().into_owned();

    let args = [
        "statusline",
        "install",
        "--scope",
        "local",
        "-w",
        &workspace,
    ];
    let installed = eawf(&home, &plain, &args, b"")?;
    assert_eq!(installed.status.code(), Some(0), "{installed:?}");
    let written: Value =
        serde_json::from_slice(&fs::read(repo.join(".claude/settings.local.json"))?)?;
    assert_eq!(written["statusLine"]["command"], "eawf cc statusline");

    let args = ["hook", "health", "ack", "--json", "-w", &workspace];
    let acked = eawf(&home, &plain, &args, b"")?;
    assert_eq!(acked.status.code(), Some(0), "{acked:?}");
    assert_eq!(document(&acked)?["result"]["acknowledged"], 0);
    assert!(repo.join(".ea/local/runtime/hooks/ack.json").is_file());
    Ok(())
}

#[test]
fn statusline_and_hook_run_stands_down_old_plugins() -> TestResult {
    build_hook()?;
    let root = TempDir::new()?;
    let home = root.path().join("home");
    fs::create_dir(&home)?;
    let repo = managed(root.path(), "main")?;
    let payload = |session: &str| json!({ "session_id": session, "cwd": repo }).to_string();
    let hook_run = |event: &str, session: &str| -> io::Result<Output> {
        let args = [
            "hook",
            "run",
            event,
            "--runtime",
            "claude",
            "--target-epoch",
            "2",
        ];
        eawf(&home, &repo, &args, payload(session).as_bytes())
    };

    for _ in 0..2 {
        let output = hook_run("pre_tool_use", "session-1")?;
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert_eq!(text(&output.stdout), "");
    }
    let rows = health_rows(&repo)?;
    assert_eq!(rows.len(), 1, "one row per session: {rows:?}");
    assert_eq!(rows[0]["code"], "stale_plugin_bundle");
    assert_eq!(rows[0]["event"], "pre_tool_use");
    assert_eq!(rows[0]["session_id"], "session-1");

    let start = hook_run("session_start", "session-2")?;
    assert_eq!(start.status.code(), Some(0));
    let answer: Value = serde_json::from_slice(&start.stdout)?;
    assert_eq!(
        answer["hookSpecificOutput"]["additionalContext"],
        "eawf: plugin 0.7 installed; update the eawf plugin"
    );
    assert_eq!(health_rows(&repo)?.len(), 2);

    let plain = root.path().join("plain");
    fs::create_dir(&plain)?;
    let outside = eawf(&home, &plain, &["hook", "run", "pre_tool_use"], b"{}")?;
    assert_eq!(outside.status.code(), Some(0));
    assert_eq!(text(&outside.stdout), "");
    assert_eq!(text(&outside.stderr), "");
    Ok(())
}
