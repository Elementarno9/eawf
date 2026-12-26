//! The guard, run against the built `eawf-hook` binary in managed
//! fixtures with no hub: the typed denies of the worktree, hook-bypass,
//! push, store and configuration patterns, the stand-down outside a
//! managed repository, and the `denial_unrecorded` row each denial keeps.
//! Every run gets its own home, hub home and work folder.
#![cfg(unix)]

use std::error::Error;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use eawf_layout::process::command;
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn Error>>;

/// The binary under test.
const HOOK: &str = env!("CARGO_BIN_EXE_eawf-hook");

/// The instance the fixture's hub home records.
const INSTANCE: &str = "test-0000c0de";

/// The project code of the managed fixture.
const CODE: &str = "ABC";

/// The keys of the typed refusal.
const REFUSAL_KEYS: [&str; 5] = ["denied", "reason", "remedy", "rule_id", "tier"];

/// A home, a hub home with its install record, and a registered managed
/// repository on branch `main`, removed on drop.
struct Fixture {
    root: PathBuf,
    home: PathBuf,
    eawf_home: PathBuf,
    repo: PathBuf,
}

impl Fixture {
    fn new() -> io::Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.subsec_nanos());
        let dir = std::env::temp_dir().join(format!(
            "eawf-guard-{}-{}-{nanos:x}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir)?;
        let root = fs::canonicalize(dir)?;
        let [home, eawf_home, work] = ["home", "eawf-home", "work"].map(|name| root.join(name));
        for dir in [&home, &eawf_home, &work] {
            fs::create_dir(dir)?;
        }
        let record = json!({ "instance": INSTANCE });
        fs::write(eawf_home.join("instance.json"), record.to_string())?;
        let fixture = Self {
            repo: work.join("repo"),
            root,
            home,
            eawf_home,
        };
        fixture.git_init(&fixture.repo)?;
        fs::create_dir_all(fixture.repo.join(".ea/state"))?;
        fs::write(fixture.repo.join(".ea/state/decisions.jsonl"), "")?;
        fs::write(
            fixture.repo.join(".ea/config.toml"),
            format!("schema_version = \"2.0\"\n\n[project]\ncode = \"{CODE}\"\n"),
        )?;
        fixture.register()?;
        Ok(fixture)
    }

    /// `git init` on branch `main` in a new folder `dir`.
    fn git_init(&self, dir: &Path) -> io::Result<()> {
        fs::create_dir_all(dir)?;
        let status = command("git")
            .args(["init", "-q", "-b", "main"])
            .current_dir(dir)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdout(Stdio::null())
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!("git init exited {status}")))
        }
    }

    /// Writes the hub home's registry with the repository registered.
    fn register(&self) -> io::Result<()> {
        let registry = json!({
            "format": 2,
            "repos": {
                CODE: {
                    "code": CODE,
                    "repo_id": "0123456789abcdef",
                    "main_root": self.repo,
                    "common_dir": self.repo.join(".git"),
                    "workspace": null,
                    "registered_at": "2026-01-01T00:00:00Z",
                }
            },
            "workspaces": {},
        });
        fs::write(self.eawf_home.join("registry.json"), registry.to_string())
    }

    /// The user configuration file of the fixture's hub home.
    fn user_file(&self) -> PathBuf {
        self.eawf_home.join("config/config.toml")
    }

    /// Runs PreToolUse for `tool` with `input` in `cwd`, with a cleared
    /// environment holding only `PATH`, `HOME` and `EAWF_HOME`.
    fn pre_tool(&self, cwd: &Path, tool: &str, input: &Value) -> io::Result<Output> {
        let payload = json!({
            "session_id": "s-guard",
            "transcript_path": "/nonexistent/transcript.jsonl",
            "cwd": cwd,
            "hook_event_name": "PreToolUse",
            "tool_name": tool,
            "tool_input": input,
        });
        self.pre_tool_bytes(cwd, payload.to_string().as_bytes())
    }

    /// Runs PreToolUse with `payload` as given on standard input in
    /// `cwd`, with the environment of [`Fixture::pre_tool`].
    fn pre_tool_bytes(&self, cwd: &Path, payload: &[u8]) -> io::Result<Output> {
        let mut child = crate::coverage_profile(
            command(HOOK)
                .arg("PreToolUse")
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("HOME", &self.home)
                .env("EAWF_HOME", &self.eawf_home)
                .current_dir(cwd),
        )?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            // A hook that stands down before reading may close its end first.
            let _ = stdin.write_all(payload);
        }
        child.wait_with_output()
    }

    /// Runs a Bash call of `line` in the repository.
    fn bash(&self, line: &str) -> io::Result<Output> {
        self.pre_tool(&self.repo, "Bash", &json!({ "command": line }))
    }

    /// The typed refusals of the repository's `denial_unrecorded` rows.
    fn unrecorded(&self) -> io::Result<Vec<Value>> {
        let path = self.repo.join(".ea/local/runtime/hooks/health.jsonl");
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut refusals = Vec::new();
        for line in text.lines() {
            let row: Value = serde_json::from_str(line).map_err(io::Error::other)?;
            if row["code"] == "denial_unrecorded" {
                refusals.push(row["refusal"].clone());
            }
        }
        Ok(refusals)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Asserts that `output` is the host's PreToolUse deny naming `rule_id`,
/// with exit 0.
fn assert_denied(output: &Output, rule_id: &str, what: &str) -> TestResult {
    assert_eq!(output.status.code(), Some(0), "{what}: exit status");
    let stdout = String::from_utf8(output.stdout.clone())?;
    assert_eq!(stdout.lines().count(), 1, "{what}: one document: {stdout}");
    let answer: Value = serde_json::from_str(&stdout)?;
    let specific = &answer["hookSpecificOutput"];
    assert_eq!(specific["hookEventName"], "PreToolUse", "{what}");
    assert_eq!(specific["permissionDecision"], "deny", "{what}");
    let reason = specific["permissionDecisionReason"]
        .as_str()
        .ok_or("no permissionDecisionReason")?;
    // The guard_denied entry of the message catalogue.
    let prefix = format!("eawf: {rule_id} refused this call: ");
    assert!(reason.starts_with(&prefix), "{what}: {reason}");
    assert!(reason.contains("; "), "{what}: no remedy in {reason}");
    Ok(())
}

/// Asserts that `output` allows the call: exit 0 and nothing on stdout.
fn assert_allowed(output: &Output, what: &str) {
    assert_eq!(output.status.code(), Some(0), "{what}: exit status");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "",
        "{what}: stdout"
    );
}

/// Asserts that `refusal` is the typed refusal of `rule_id`.
fn assert_refusal(refusal: &Value, rule_id: &str) -> TestResult {
    let object = refusal.as_object().ok_or("the refusal is no object")?;
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, REFUSAL_KEYS);
    assert_eq!(refusal["denied"], true);
    assert_eq!(refusal["rule_id"], rule_id);
    assert_eq!(refusal["tier"], 1);
    for text in ["reason", "remedy"] {
        assert!(
            refusal[text].as_str().is_some_and(|text| !text.is_empty()),
            "{text} of {refusal}"
        );
    }
    Ok(())
}

mod guard_patterns {
    use super::{Fixture, TestResult, assert_allowed, assert_denied};

    #[test]
    fn worktree_add_into_the_worktree_root_is_denied() -> TestResult {
        let fixture = Fixture::new()?;
        let output = fixture.bash("git worktree add .ea/worktrees/x -b y")?;
        assert_denied(&output, "guard.out_of_root_worktree", "add inside")?;
        let output = fixture.bash("git worktree add ../x")?;
        assert_denied(&output, "guard.out_of_root_worktree", "add outside")?;
        assert_allowed(&fixture.bash("git worktree list")?, "worktree list");
        Ok(())
    }

    #[test]
    fn commit_without_hooks_is_denied() -> TestResult {
        let fixture = Fixture::new()?;
        let output = fixture.bash("git commit --no-verify -m x")?;
        assert_denied(&output, "guard.hook_bypass", "no-verify")?;
        let output = fixture.bash("git commit -nm x")?;
        assert_denied(&output, "guard.hook_bypass", "-n")?;
        assert_allowed(&fixture.bash("git commit -m x")?, "plain commit");
        Ok(())
    }

    #[test]
    fn forced_push_and_push_of_head_to_main_are_denied() -> TestResult {
        let fixture = Fixture::new()?;
        let output = fixture.bash("git push --force")?;
        assert_denied(&output, "guard.protected_push", "force")?;
        let output = fixture.bash("git push origin HEAD:main")?;
        assert_denied(&output, "guard.protected_push", "HEAD:main")?;
        assert_allowed(
            &fixture.bash("git push origin HEAD:feature")?,
            "push of a feature branch",
        );
        Ok(())
    }

    #[test]
    fn hook_skips_and_worktree_removals_behind_other_spellings_are_denied() -> TestResult {
        let fixture = Fixture::new()?;
        std::fs::create_dir_all(fixture.repo.join(".ea/worktrees/x"))?;
        let bypass = "guard.hook_bypass";
        let foreign = "guard.foreign_worktree_mutation";
        for (line, rule) in [
            ("git --config-env core.hooksPath=HOOKS commit -m x", bypass),
            ("git --config-env=core.hooksPath=HOOKS push", bypass),
            ("env -S 'git commit --no-verify -m x'", bypass),
            ("function f { git commit --no-verify -m x; }", bypass),
            ("sudo -D .ea/worktrees rm -rf x", foreign),
            ("sudo --chdir=.ea/worktrees rm -rf x", foreign),
        ] {
            assert_denied(&fixture.bash(line)?, rule, line)?;
        }
        assert_allowed(
            &fixture.bash("sudo -D .ea/worktrees rm -rf x/target")?,
            "removal inside a worktree",
        );
        Ok(())
    }

    #[test]
    fn a_case_variant_of_a_protected_path_is_denied_where_the_file_system_ignores_case()
    -> TestResult {
        let fixture = Fixture::new()?;
        std::fs::create_dir_all(fixture.repo.join(".ea/worktrees/x"))?;
        let store = fixture.repo.join(".EA/State/decisions.jsonl");
        // The fixture holds the file under its lower case name only.
        let ignores_case = store.exists();
        let write = serde_json::json!({ "file_path": store, "content": "" });
        let shouted = fixture.repo.to_string_lossy().to_uppercase();
        let removal = format!("rm -rf '{shouted}/.ea/Worktrees/x'");
        let written = fixture.pre_tool(&fixture.repo, "Write", &write)?;
        let removed = fixture.bash(&removal)?;
        if ignores_case {
            assert_denied(&written, "guard.canonical_store_edit", "Write")?;
            assert_denied(&removed, "guard.foreign_worktree_mutation", &removal)?;
        } else {
            assert_allowed(&written, "Write");
            assert_allowed(&removed, &removal);
        }
        Ok(())
    }
}

mod guard_recording {
    use serde_json::json;

    use super::{Fixture, TestResult, assert_allowed, assert_denied, assert_refusal};

    #[test]
    fn store_write_is_denied_and_kept_as_one_row() -> TestResult {
        let fixture = Fixture::new()?;
        let target = fixture.repo.join(".ea/local/runtime/log/state.jsonl");
        let input = json!({ "file_path": target, "content": "{}" });
        let output = fixture.pre_tool(&fixture.repo, "Write", &input)?;
        assert_denied(&output, "guard.canonical_store_edit", "Write")?;
        let refusals = fixture.unrecorded()?;
        assert_eq!(refusals.len(), 1, "{refusals:?}");
        assert_refusal(&refusals[0], "guard.canonical_store_edit")?;
        assert!(!target.exists());
        Ok(())
    }

    #[test]
    fn config_writes_by_redirection_sed_and_tee_are_denied() -> TestResult {
        let fixture = Fixture::new()?;
        let file = fixture.user_file();
        let file = file.display();
        let lines = [
            format!("echo 'a = 1' >> {file}"),
            format!("sed -i 's/a/b/' {file}"),
            format!("echo 'a = 1' | tee -a {file}"),
        ];
        for line in &lines {
            assert_denied(&fixture.bash(line)?, "guard.eawf_config_edit", line)?;
        }
        let refusals = fixture.unrecorded()?;
        assert_eq!(refusals.len(), lines.len(), "{refusals:?}");
        for refusal in &refusals {
            assert_refusal(refusal, "guard.eawf_config_edit")?;
        }
        Ok(())
    }

    #[test]
    fn an_unfinished_line_is_denied_as_unjudged_and_kept() -> TestResult {
        let fixture = Fixture::new()?;
        let lines = [
            "git commit --no-verify 'oops",
            "git commit --no-verify \"oops",
        ];
        for line in lines {
            assert_denied(&fixture.bash(line)?, "guard.unjudged", line)?;
        }
        let refusals = fixture.unrecorded()?;
        assert_eq!(refusals.len(), lines.len(), "{refusals:?}");
        for refusal in &refusals {
            assert_refusal(refusal, "guard.unjudged")?;
        }
        Ok(())
    }

    #[test]
    fn a_payload_that_is_no_json_gets_no_deny() -> TestResult {
        let fixture = Fixture::new()?;
        let cut = br#"{"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": "echo 'a"#;
        assert_allowed(&fixture.pre_tool_bytes(&fixture.repo, cut)?, "cut payload");
        assert_eq!(fixture.unrecorded()?, Vec::<serde_json::Value>::new());
        Ok(())
    }

    #[test]
    fn an_allowed_call_keeps_no_row() -> TestResult {
        let fixture = Fixture::new()?;
        assert_allowed(&fixture.bash("git status")?, "git status");
        let input = json!({ "file_path": fixture.repo.join("src/lib.rs"), "content": "" });
        assert_allowed(&fixture.pre_tool(&fixture.repo, "Write", &input)?, "Write");
        assert_eq!(fixture.unrecorded()?, Vec::<serde_json::Value>::new());
        Ok(())
    }

    #[test]
    fn nothing_is_denied_outside_a_managed_repository() -> TestResult {
        let fixture = Fixture::new()?;
        let plain = fixture.root.join("work/plain");
        fixture.git_init(&plain)?;
        let legacy = fixture.root.join("work/legacy");
        fixture.git_init(&legacy)?;
        std::fs::create_dir_all(legacy.join(".ea/generations"))?;
        for dir in [&plain, &legacy] {
            for line in [
                "git worktree add .ea/worktrees/x -b y",
                "git commit --no-verify -m x",
                "git push --force",
                "echo x > .ea/local/runtime/log/state.jsonl",
            ] {
                let output = fixture.pre_tool(dir, "Bash", &json!({ "command": line }))?;
                assert_allowed(&output, line);
                assert_eq!(
                    String::from_utf8_lossy(&output.stderr),
                    "",
                    "{line}: stderr"
                );
            }
            assert!(!dir.join(".ea/local").exists(), "{}", dir.display());
        }
        Ok(())
    }

    #[test]
    fn each_denial_appends_one_row() -> TestResult {
        let fixture = Fixture::new()?;
        for _ in 0..3 {
            assert_denied(
                &fixture.bash("git push -f")?,
                "guard.protected_push",
                "push",
            )?;
        }
        let refusals = fixture.unrecorded()?;
        assert_eq!(refusals.len(), 3, "{refusals:?}");
        for refusal in &refusals {
            assert_refusal(refusal, "guard.protected_push")?;
        }
        Ok(())
    }
}
