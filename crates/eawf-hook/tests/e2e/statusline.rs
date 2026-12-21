//! The status line through both entry points, `eawf-hook statusline` and
//! `eawf cc statusline`, against the 0.7.2 goldens, and the hooks segment
//! against the health log and its acknowledgement. Every run gets its own
//! home, hub home and work folder.
//!
//! `eawf cc statusline` runs the `eawf-hook` beside it, so the tests build
//! `eawf` into the folder of the hook under test when no run has.
#![cfg(unix)]

use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn Error>>;

/// The hook binary under test.
const HOOK: &str = env!("CARGO_BIN_EXE_eawf-hook");

/// The instance the fixture's hub home records.
const INSTANCE: &str = "test-0000c0de";

/// The fixed clock of the goldens, 2026-11-06T12:00:00Z.
const GOLDEN_NOW: i64 = 1_793_966_400;

/// The hook failures the goldens show.
const GOLDEN_HOOKS: usize = 12;

/// A folder removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> io::Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.subsec_nanos());
        let dir = std::env::temp_dir().join(format!(
            "eawf-statusline-{}-{}-{nanos:x}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir)?;
        Ok(Self(fs::canonicalize(dir)?))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A home, a hub home whose install record names a fake `eawfd` that
/// leaves a marker when run, and a work folder.
struct Fixture {
    scratch: Scratch,
    home: PathBuf,
    eawf_home: PathBuf,
    bin: PathBuf,
    work: PathBuf,
}

impl Fixture {
    fn new() -> io::Result<Self> {
        let scratch = Scratch::new()?;
        let [home, eawf_home, bin, work] =
            ["home", "eawf-home", "bin", "work"].map(|name| scratch.0.join(name));
        for dir in [&home, &eawf_home, &bin, &work] {
            fs::create_dir(dir)?;
        }
        let record = json!({ "instance": INSTANCE, "bin_dir": bin });
        fs::write(eawf_home.join("instance.json"), record.to_string())?;
        let fake = bin.join("eawfd");
        let marker = scratch.0.join("eawfd-ran");
        fs::write(&fake, format!("#!/bin/sh\n: > '{}'\n", marker.display()))?;
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755))?;
        Ok(Self {
            scratch,
            home,
            eawf_home,
            bin,
            work,
        })
    }

    fn eawfd_ran(&self) -> bool {
        self.scratch.0.join("eawfd-ran").exists()
    }

    /// `program` with `args` in `cwd`, with a cleared environment holding
    /// only `PATH` (the fake `eawfd` first), `HOME`, `EAWF_HOME` and
    /// `vars`.
    fn command(
        &self,
        program: &Path,
        args: &[&str],
        cwd: &Path,
        vars: &[(&str, &str)],
    ) -> io::Result<Command> {
        let mut dirs = vec![self.bin.clone()];
        dirs.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let path: OsString = std::env::join_paths(dirs).map_err(io::Error::other)?;
        let mut command = Command::new(program);
        command
            .args(args)
            .env_clear()
            .env("PATH", path)
            .env("HOME", &self.home)
            .env("EAWF_HOME", &self.eawf_home)
            .envs(vars.iter().copied())
            .current_dir(cwd);
        crate::coverage_profile(&mut command)?;
        Ok(command)
    }

    /// A managed repository `name`, registered with the fixture's hub.
    fn managed(&self, name: &str) -> io::Result<PathBuf> {
        let dir = self.work.join(name);
        fs::create_dir(&dir)?;
        let status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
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
        let registry = json!({
            "format": 2,
            "repos": { "ABC": {
                "code": "ABC",
                "repo_id": "0123456789abcdef",
                "main_root": dir,
                "common_dir": dir.join(".git"),
                "workspace": null,
                "registered_at": "2026-01-01T00:00:00Z",
            } },
            "workspaces": {},
        });
        fs::write(self.eawf_home.join("registry.json"), registry.to_string())?;
        Ok(dir)
    }

    /// Runs the hook for `event` in `repo`: an event the hook does not
    /// serve appends one `event_unknown` row, a served one in a repository
    /// with no hub one `hub_unsupervised` row.
    fn hook_event(&self, event: &str, repo: &Path, session: &str) -> io::Result<Output> {
        let payload = json!({ "session_id": session, "cwd": repo, "hook_event_name": event });
        run(
            self.command(Path::new(HOOK), &[event], repo, &[])?,
            payload.to_string().as_bytes(),
        )
    }
}

/// Runs `command` with `stdin` written to it.
fn run(mut command: Command, stdin: &[u8]) -> io::Result<Output> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut input) = child.stdin.take() {
        let _ = input.write_all(stdin);
    }
    child.wait_with_output()
}

/// The `eawf` binary in the folder of [`HOOK`], built once per process
/// with the Cargo that runs the tests.
///
/// [`HOOK`] is `<target-dir>/<profile-folder>/eawf-hook`, so the build
/// takes its target folder and profile from that path: a run with its own
/// target folder (`--target-dir`, cargo llvm-cov) then gets `eawf` beside
/// the hook instead of in Cargo's default folder.
///
/// # Errors
///
/// The build failing or yielding no `eawf`, or the built `eawf` landing
/// outside the folder of [`HOOK`].
fn eawf() -> Result<PathBuf, Box<dyn Error>> {
    static BUILT: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    let built = BUILT.get_or_init(|| {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
        let profile_dir = Path::new(HOOK)
            .parent()
            .ok_or_else(|| format!("{HOOK} has no folder"))?;
        let target_dir = profile_dir
            .parent()
            .ok_or_else(|| format!("{HOOK} has no target folder"))?;
        let profile = match profile_dir.file_name().and_then(|name| name.to_str()) {
            Some("debug") | None => "dev",
            Some(name) => name,
        };
        let output = Command::new(cargo)
            .args(["build", "--locked", "-p", "eawf-cli", "--bin", "eawf"])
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
            return Err(format!("building eawf exited with {}", output.status));
        }
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|message| {
                message["reason"] == "compiler-artifact" && message["target"]["name"] == "eawf"
            })
            .find_map(|message| message["executable"].as_str().map(PathBuf::from))
            .ok_or_else(|| "cargo built no eawf executable".to_owned())
    });
    let path = built.clone()?;
    if path.parent() != Path::new(HOOK).parent() {
        return Err(format!("{} is not beside {HOOK}", path.display()).into());
    }
    Ok(path)
}

/// The Unix seconds of `YYYY-MM-DDTHH:MM:SS+00:00`.
fn utc_seconds(text: &str) -> Option<i64> {
    let number = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    let days = eawf_layout::civil::days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

/// One golden case: its payload with each readable reset moved by the
/// time since the goldens' clock, its environment and the bytes the
/// entry points print.
struct Case {
    name: String,
    stdin: Vec<u8>,
    vars: Vec<(String, String)>,
    expected: String,
}

fn cases() -> Result<Vec<Case>, Box<dyn Error>> {
    let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/statusline");
    let mut dirs: Vec<PathBuf> = fs::read_dir(&root)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<_, _>>()?;
    dirs.sort();
    let mut cases = Vec::new();
    for dir in dirs {
        let mut payload: Value = serde_json::from_slice(&fs::read(dir.join("stdin.json"))?)?;
        for window in ["five_hour", "seven_day"] {
            let pointer = format!("/rate_limits/{window}/resets_at");
            if let Some(reset) = payload.pointer_mut(&pointer)
                && let Some(at) = reset.as_str().and_then(utc_seconds)
            {
                *reset = json!(now + at - GOLDEN_NOW);
            }
        }
        let vars = fs::read_to_string(dir.join("env"))?
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect();
        // No source of this release states MCP health, so the entry points
        // print the golden without its MCP segment where it shows one.
        let expected = fs::read_to_string(dir.join("entry.out"))
            .or_else(|_| fs::read_to_string(dir.join("expected.out")))?;
        cases.push(Case {
            name: dir.file_name().unwrap_or_default().to_string_lossy().into(),
            stdin: serde_json::to_vec(&payload)?,
            vars,
            expected,
        });
    }
    Ok(cases)
}

/// Renders `stdin` with both entry points and returns both outputs.
fn render_both(
    fixture: &Fixture,
    cwd: &Path,
    vars: &[(&str, &str)],
    stdin: &[u8],
) -> Result<[Output; 2], Box<dyn Error>> {
    let hook = run(
        fixture.command(Path::new(HOOK), &["statusline"], cwd, vars)?,
        stdin,
    )?;
    let cli = run(
        fixture.command(&eawf()?, &["cc", "statusline"], cwd, vars)?,
        stdin,
    )?;
    Ok([hook, cli])
}

#[test]
fn statusline_goldens_match_both_entry_points() -> TestResult {
    let fixture = Fixture::new()?;
    let repo = fixture.managed("main")?;
    for _ in 0..GOLDEN_HOOKS {
        fixture.hook_event("NoSuchEvent", &repo, "session-1")?;
    }
    // The cases move each reset by the clock; a build after that would
    // shift the countdown the entry points print.
    eawf()?;
    let cases = cases()?;
    assert_eq!(cases.len(), 10);
    for case in &cases {
        let mut vars: Vec<(&str, &str)> = vec![("EAWF_INSTANCE", "default")];
        vars.extend(
            case.vars
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        );
        for (output, entry) in render_both(&fixture, &repo, &vars, &case.stdin)?
            .iter()
            .zip(["eawf-hook statusline", "eawf cc statusline"])
        {
            let what = format!("{} via {entry}", case.name);
            assert_eq!(output.status.code(), Some(0), "{what}");
            assert_eq!(String::from_utf8_lossy(&output.stderr), "", "{what}");
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                case.expected,
                "{what}"
            );
            if vars.contains(&("NO_COLOR", "1")) {
                assert!(!output.stdout.contains(&0x1b), "{what}");
            }
        }
    }
    Ok(())
}

#[test]
fn statusline_goldens_fit_columns_less_the_settings_padding() -> TestResult {
    let fixture = Fixture::new()?;
    let repo = fixture.managed("main")?;
    for _ in 0..GOLDEN_HOOKS {
        fixture.hook_event("NoSuchEvent", &repo, "session-1")?;
    }
    fs::create_dir(fixture.home.join(".claude"))?;
    let settings = json!({ "statusLine": { "type": "command", "command": "eawf cc statusline",
        "padding": 2 } });
    fs::write(
        fixture.home.join(".claude/settings.json"),
        settings.to_string(),
    )?;
    eawf()?;
    let cases = cases()?;
    let case = cases
        .iter()
        .find(|case| case.name == "ansi-40")
        .ok_or("no ansi-40 case")?;
    let mut vars: Vec<(&str, &str)> = vec![("EAWF_INSTANCE", "default")];
    vars.extend(case.vars.iter().map(|(key, value)| {
        (
            key.as_str(),
            if key == "COLUMNS" {
                "44"
            } else {
                value.as_str()
            },
        )
    }));
    for output in render_both(&fixture, &repo, &vars, &case.stdin)? {
        assert_eq!(String::from_utf8_lossy(&output.stdout), case.expected);
    }
    Ok(())
}

/// The processes whose environment holds `EAWF_HOME=<home>`.
#[cfg(target_os = "linux")]
fn processes_with_home(home: &Path) -> io::Result<Vec<u32>> {
    let mut needle = b"EAWF_HOME=".to_vec();
    needle.extend_from_slice(home.as_os_str().as_encoded_bytes());
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        let Ok(environ) = fs::read(entry.path().join("environ")) else {
            continue;
        };
        if environ.split(|byte| *byte == 0).any(|var| var == needle) {
            found.push(pid);
        }
    }
    Ok(found)
}

#[test]
fn statusline_health_renders_never_start_a_hub_or_any_process() -> TestResult {
    let fixture = Fixture::new()?;
    let repo = fixture.managed("main")?;
    let plain = fixture.work.join("plain");
    fs::create_dir(&plain)?;
    let payload = json!({ "model": { "display_name": "Opus" }, "session_id": "s" });
    for cwd in [&repo, &plain] {
        for output in render_both(&fixture, cwd, &[], payload.to_string().as_bytes())? {
            assert_eq!(output.status.code(), Some(0));
            assert_eq!(String::from_utf8_lossy(&output.stderr), "");
            assert!(String::from_utf8_lossy(&output.stdout).contains("Opus"));
        }
    }
    assert!(!fixture.eawfd_ran(), "a render started eawfd");
    assert!(
        !fixture.eawf_home.join("run").exists(),
        "a render touched the hub endpoint"
    );
    #[cfg(target_os = "linux")]
    assert_eq!(processes_with_home(&fixture.eawf_home)?, Vec::<u32>::new());
    Ok(())
}

#[test]
fn statusline_health_ack_hides_hooks_until_a_fresh_failure() -> TestResult {
    let fixture = Fixture::new()?;
    let repo = fixture.managed("main")?;
    fixture.hook_event("NoSuchEvent", &repo, "session-1")?;
    fixture.hook_event("NoSuchEvent", &repo, "session-1")?;
    // A hub row, which the hooks segment leaves out.
    fixture.hook_event("PreToolUse", &repo, "session-1")?;
    let line = || -> Result<String, Box<dyn Error>> {
        let payload = json!({ "model": "Opus", "session_id": "s" }).to_string();
        let [hook, cli] = render_both(&fixture, &repo, &[("NO_COLOR", "1")], payload.as_bytes())?;
        assert_eq!(hook.stdout, cli.stdout);
        Ok(String::from_utf8(hook.stdout)?)
    };
    assert!(line()?.contains(" | hooks!2"), "{}", line()?);

    let ack = run(
        fixture.command(&eawf()?, &["hook", "health", "ack"], &repo, &[])?,
        b"",
    )?;
    assert_eq!(ack.status.code(), Some(0), "{ack:?}");
    assert_eq!(
        String::from_utf8(ack.stdout)?,
        "acknowledged 2 hook failures\n"
    );
    assert!(repo.join(".ea/local/runtime/hooks/ack.json").is_file());
    assert!(!line()?.contains("hooks!"), "{}", line()?);

    fixture.hook_event("NoSuchEvent", &repo, "session-2")?;
    assert!(line()?.contains(" | hooks!1"), "{}", line()?);

    let plain = fixture.work.join("plain");
    fs::create_dir(&plain)?;
    let outside = run(
        fixture.command(&eawf()?, &["hook", "health", "ack"], &plain, &[])?,
        b"",
    )?;
    assert_eq!(outside.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&outside.stdout), "");
    Ok(())
}
