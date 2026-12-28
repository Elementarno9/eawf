//! `eawf runtime certify` through the built binary against a real hub in a
//! test home, whose `PATH` holds a fake `claude`: a shell script that
//! answers `--version`, `--help` and `auth status` and plays the recorded
//! plan login turn of Claude Code 2.1.355, so no real Claude Code runs.
#![cfg(unix)]

use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use eawf_layout::Endpoint;
use eawf_layout::process::command;
use eawf_model::error::{ErrorCode, OkStatus, RefusalEnvelope, SuccessEnvelope};
use eawf_model::runtime_ops::{CertifyOutcome, CertifyStageResult};
use eawf_testkit::{Client, TestHome};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The certifications file under the hub home.
const CERTIFICATIONS: &str = "certifications.json";

/// The option rows the fake's `--help` prints: those Claude Code 2.1.355
/// lists for the `claude -p` argument vector.
const LISTED: [&str; 23] = [
    "-p, --print",
    "--input-format <format>",
    "--output-format <format>",
    "--verbose",
    "--include-partial-messages",
    "--include-hook-events",
    "--replay-user-messages",
    "--forward-subagent-text",
    "--session-id <uuid>",
    "-r, --resume [value]",
    "--setting-sources <sources>",
    "--settings <file-or-json>",
    "--strict-mcp-config",
    "--restricted",
    "--tools <tools...>",
    "--disallowedTools, --disallowed-tools <tools...>",
    "--permission-mode <mode>",
    "--permission-prompts <target>",
    "--system-prompt-snapshot <mode>",
    "--exclude-dynamic-system-prompt-sections",
    "--model <model>",
    "--effort <level>",
    "--json-schema <schema>",
];

/// Writes the fake `claude` into `bin/` under `root`, its `--help` listing
/// the option rows `listed`; returns its resolved path.
fn fake_claude(root: &Path, listed: &[&str]) -> TestResult<PathBuf> {
    let root = fs::canonicalize(root)?;
    let bin = root.join("bin");
    fs::create_dir_all(&bin)?;
    let help: String = listed
        .iter()
        .map(|row| format!("  {row:<38}  A flag.\n"))
        .collect();
    fs::write(root.join("help.txt"), format!("Options:\n{help}"))?;
    let transcript = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../eawf-hub/tests/fixtures/claude-p/plan-login-init.jsonl");
    let script = format!(
        "#!/bin/sh\n\
         case \"$1\" in\n\
         --version) echo '2.1.355 (Claude Code)'; exit 0;;\n\
         --help) cat '{help}'; exit 0;;\n\
         auth) [ \"$CLAUDE_CODE_OAUTH_TOKEN\" = made-up-token ] || exit 1\n\
         echo '{{\"authMethod\":\"oauth_token\"}}'; exit 0;;\n\
         esac\n\
         read -r prompt\n\
         cat '{transcript}'\n",
        help = root.join("help.txt").display(),
        transcript = fs::canonicalize(transcript)?.display(),
    );
    let claude = bin.join("claude");
    fs::write(&claude, script)?;
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o755))?;
    Ok(claude)
}

/// An `eawfd` running in a test home with its own `PATH`; dropping it
/// kills the process.
struct RunningHub {
    child: Child,
    home: TestHome,
}

impl RunningHub {
    /// Starts the hub of `home`, which holds a saved Claude token, with
    /// `PATH` set to `path`, and waits until `daemon.ping` answers ready.
    fn start(home: TestHome, path: OsString) -> TestResult<Self> {
        let token = &home.roots().claude_token;
        fs::create_dir_all(token.parent().ok_or("the token file has a folder")?)?;
        fs::write(token, "made-up-token")?;
        let child = home.eawfd().env("PATH", path).spawn()?;
        let hub = Self { child, home };
        let Endpoint::Socket(socket) = &hub.home.roots().endpoint else {
            return Err("a test home has a socket".into());
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(mut client) = Client::connect(socket)
                && let Ok(answer) = client.call("daemon.ping", &json!({}))
                && answer["result"]["state"] == "ready"
            {
                return Ok(hub);
            }
            thread::sleep(Duration::from_millis(5));
        }
        Err("eawfd did not answer ready within 10 s".into())
    }

    /// Returns the `eawf` command that runs `args` in `cwd` against this
    /// hub.
    fn eawf(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut command = command(env!("CARGO_BIN_EXE_eawf"));
        self.home
            .select(&mut command)
            .args(args)
            .current_dir(cwd)
            .env_remove("EAWF_ROOT")
            .stdin(Stdio::null());
        command
    }
}

impl Drop for RunningHub {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The `PATH` of a hub with `bin` first, then the system folders the fake
/// script's `cat` lives in.
fn path_with(bin: &Path) -> TestResult<OsString> {
    Ok(std::env::join_paths([
        bin,
        Path::new("/usr/bin"),
        Path::new("/bin"),
    ])?)
}

fn output(mut command: Command) -> TestResult<Output> {
    Ok(command.output()?)
}

#[test]
fn certify_prints_the_certified_version_and_records_it() -> TestResult {
    let scratch = TempDir::new()?;
    let claude = fake_claude(scratch.path(), &LISTED)?;
    let bin = claude.parent().ok_or("the fake has a folder")?;
    let hub = RunningHub::start(TestHome::new()?, path_with(bin)?)?;

    let text = output(hub.eawf(scratch.path(), &["runtime", "certify", "claude-code"]))?;
    assert_eq!(text.status.code(), Some(0), "{text:?}");
    assert_eq!(
        String::from_utf8(text.stdout)?,
        format!("claude-code 2.1.355 at {}: certified\n", claude.display())
    );

    let json_output = output(hub.eawf(
        scratch.path(),
        &[
            "--json",
            "runtime",
            "certify",
            "claude-code",
            "--idempotency-key",
            "certify-1",
        ],
    ))?;
    assert_eq!(json_output.status.code(), Some(0), "{json_output:?}");
    let envelope: SuccessEnvelope<CertifyStageResult> =
        serde_json::from_slice(&json_output.stdout)?;
    assert_eq!(envelope.status, OkStatus::Ok);
    assert_eq!(envelope.operation, "runtime certify");
    assert_eq!(envelope.result.outcome, CertifyOutcome::Passed);
    assert_eq!(envelope.result.version, "2.1.355");
    assert_eq!(envelope.result.program, claude);
    assert!(envelope.result.failures.is_empty());

    let recorded: Value = serde_json::from_str(&fs::read_to_string(
        hub.home.roots().hub_home.join(CERTIFICATIONS),
    )?)?;
    assert_eq!(recorded["certified"].as_array().map(Vec::len), Some(1));
    assert_eq!(recorded["certified"][0]["program"], json!(claude));
    Ok(())
}

#[test]
fn runtime_certify_not_certified_exits_3() -> TestResult {
    let scratch = TempDir::new()?;
    let listed: Vec<&str> = LISTED
        .into_iter()
        .filter(|row| !row.starts_with("--json-schema"))
        .collect();
    let claude = fake_claude(scratch.path(), &listed)?;
    let bin = claude.parent().ok_or("the fake has a folder")?;
    let hub = RunningHub::start(TestHome::new()?, path_with(bin)?)?;

    let text = output(hub.eawf(scratch.path(), &["runtime", "certify", "claude-code"]))?;
    assert_eq!(text.status.code(), Some(3), "{text:?}");
    assert_eq!(
        String::from_utf8(text.stderr)?,
        "error: providers.claude.driver = cli is not certified for Claude Code 2.1.355: help_flags: --help lists no --json-schema\n\
         hint: repair what the failed checks name, then certify again\n\
         exit_code: 3 (STATE_CONFLICT)\n"
    );
    assert_eq!(
        String::from_utf8(text.stdout)?,
        format!(
            "claude-code 2.1.355 at {}: not certified\n  help_flags: --help lists no --json-schema\n",
            claude.display()
        )
    );
    let json_output = output(hub.eawf(
        scratch.path(),
        &["--json", "runtime", "certify", "claude-code"],
    ))?;
    assert_eq!(json_output.status.code(), Some(3), "{json_output:?}");
    let envelope: RefusalEnvelope = serde_json::from_slice(&json_output.stdout)?;
    assert_eq!(envelope.operation, "runtime certify");
    let [error] = envelope.errors.as_slice() else {
        return Err(format!("not one error: {:?}", envelope.errors).into());
    };
    assert_eq!(error.code, ErrorCode::DriverNotCertified);
    assert_eq!(error.entity_ref.as_deref(), claude.to_str());
    assert!(
        error
            .message
            .ends_with("Claude Code 2.1.355: help_flags: --help lists no --json-schema"),
        "{}",
        error.message
    );
    let recorded: Value = serde_json::from_str(&fs::read_to_string(
        hub.home.roots().hub_home.join(CERTIFICATIONS),
    )?)?;
    assert_eq!(recorded, json!({"certified": []}));
    Ok(())
}

#[test]
fn certify_without_claude_on_the_hub_path_is_refused_driver_not_certified() -> TestResult {
    let scratch = TempDir::new()?;
    let empty = fs::canonicalize(scratch.path())?.join("empty");
    fs::create_dir_all(&empty)?;
    let hub = RunningHub::start(TestHome::new()?, OsString::from(empty))?;

    let json_output = output(hub.eawf(
        scratch.path(),
        &["--json", "runtime", "certify", "claude-code"],
    ))?;
    let envelope: RefusalEnvelope = serde_json::from_slice(&json_output.stdout)?;
    assert_eq!(
        json_output.status.code(),
        Some(i32::from(envelope.exit.code())),
        "{json_output:?}"
    );
    assert_ne!(json_output.status.code(), Some(0));
    let [error] = envelope.errors.as_slice() else {
        return Err(format!("not one error: {:?}", envelope.errors).into());
    };
    assert_eq!(error.code, ErrorCode::DriverNotCertified);
    assert!(
        !hub.home.roots().hub_home.join(CERTIFICATIONS).exists(),
        "nothing is recorded"
    );
    Ok(())
}

#[test]
fn certify_of_another_runtime_or_a_dropped_flag_is_a_usage_error() -> TestResult {
    let scratch = TempDir::new()?;
    let home = TestHome::new()?;
    for args in [
        &["--json", "runtime", "certify", "codex"][..],
        &[
            "--json",
            "runtime",
            "certify",
            "claude-code",
            "--task",
            "ABC-0001",
        ],
    ] {
        let mut eawf = command(env!("CARGO_BIN_EXE_eawf"));
        home.select(&mut eawf)
            .args(args)
            .current_dir(scratch.path())
            .env_remove("EAWF_ROOT")
            .stdin(Stdio::null());
        let refused = output(eawf)?;
        assert_eq!(refused.status.code(), Some(1), "{args:?}: {refused:?}");
        let document: Value = serde_json::from_slice(&refused.stdout)?;
        assert_eq!(document["errors"][0]["code"], "usage_error", "{args:?}");
    }
    Ok(())
}
