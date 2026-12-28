//! `eawf setup --claude-token` as a program: refused in an agent session,
//! without a terminal and beside a flag that contradicts it, and on a real
//! terminal saved with nothing of the token shown. Every token here is made
//! up and joined at run time.

use std::error::Error;
use std::fs;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use eawf_layout::process::command;
use serde_json::Value;
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The variables that mark an agent session.
const AGENT_SESSIONS: [&str; 2] = ["CLAUDECODE", "CODEX_THREAD_ID"];

/// What the token file holds before a refused run.
const EARLIER: &str = "earlier";

fn token() -> String {
    ["sk-", "ant-", "oat01-", "made-up"].concat()
}

/// A fresh home folder and a fresh hub home.
struct World {
    home: TempDir,
    hub: TempDir,
}

impl World {
    fn new() -> TestResult<Self> {
        Ok(Self {
            home: TempDir::new()?,
            hub: TempDir::new()?,
        })
    }

    fn token_file(&self) -> PathBuf {
        self.hub.path().join("claude-token")
    }

    /// Sets `program` up to act for this user, outside any agent session.
    fn user(&self, mut program: Command) -> Command {
        program
            .current_dir(self.home.path())
            .env("HOME", self.home.path())
            .env("USERPROFILE", self.home.path())
            .env("EAWF_HOME", self.hub.path())
            .env_remove("EAWF_INSTANCE")
            .env_remove("EAWF_ROOT");
        for variable in AGENT_SESSIONS {
            program.env_remove(variable);
        }
        program
    }

    /// Runs `eawf` with `args` and `variable` set, the token on a pipe as
    /// its standard input.
    fn piped(&self, args: &[&str], variable: Option<&str>) -> TestResult<Output> {
        let mut eawf = self.user(command(env!("CARGO_BIN_EXE_eawf")));
        eawf.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(variable) = variable {
            eawf.env(variable, "1");
        }
        let mut child = eawf.spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            // A refusal may exit before it reads.
            let _ = writeln!(stdin, "{}", token());
        }
        Ok(child.wait_with_output()?)
    }

    /// Asserts that `output` holds nothing of the token and that the run
    /// left the hub home as it was.
    fn refused(&self, output: &Output) -> TestResult {
        for stream in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(stream);
            assert!(!text.contains("made-up"), "{text}");
        }
        assert_eq!(fs::read_to_string(self.token_file())?, EARLIER);
        assert_eq!(fs::read_dir(self.hub.path())?.count(), 1);
        Ok(())
    }
}

#[test]
fn claude_token_from_an_agent_session_exits_2_with_operator_identity_refused() -> TestResult {
    let world = World::new()?;
    fs::write(world.token_file(), EARLIER)?;
    for variable in AGENT_SESSIONS {
        let output = world.piped(&["--json", "setup", "--claude-token"], Some(variable))?;
        assert_eq!(output.status.code(), Some(2), "{variable}: {output:?}");
        let document: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(document["status"], "refused", "{document}");
        assert_eq!(
            document["errors"][0]["code"], "operator_identity_refused",
            "{document}"
        );
        world.refused(&output)?;
    }
    Ok(())
}

#[test]
fn claude_token_from_a_pipe_is_refused() -> TestResult {
    let world = World::new()?;
    fs::write(world.token_file(), EARLIER)?;
    let output = world.piped(&["setup", "--claude-token"], None)?;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(text.contains("standard input is no terminal"), "{text}");
    world.refused(&output)
}

#[test]
fn claude_token_beside_a_flag_that_contradicts_it_is_a_usage_error() -> TestResult {
    let world = World::new()?;
    fs::write(world.token_file(), EARLIER)?;
    for (flag, args) in [
        ("--plan", &["setup", "--claude-token", "--plan"][..]),
        ("--json", &["--json", "setup", "--claude-token"][..]),
        ("--no-input", &["--no-input", "setup", "--claude-token"][..]),
        (
            "--answer",
            &["setup", "--claude-token", "--answer", "accounts=none"][..],
        ),
    ] {
        let output = world.piped(args, None)?;
        assert_eq!(output.status.code(), Some(1), "{flag}: {output:?}");
        let text = [output.stdout.as_slice(), output.stderr.as_slice()].concat();
        let text = String::from_utf8_lossy(&text);
        assert!(
            text.contains(&format!("--claude-token takes no {flag}")),
            "{text}"
        );
        world.refused(&output)?;
    }
    Ok(())
}

/// `script`, which every Linux system of the gate has, gives the program a
/// terminal; the one of macOS takes other arguments.
#[cfg(target_os = "linux")]
mod on_a_terminal {
    use std::io::Read as _;

    use super::*;

    /// The end of the prompt, after which the terminal no longer echoes.
    const PROMPT_END: &str = "It is not shown: ";

    /// Types `typed` at the prompt of `eawf setup --claude-token` and
    /// returns the exit status and everything the terminal showed.
    fn type_in(world: &World, typed: &str) -> TestResult<(Option<i32>, String)> {
        let mut script = world.user(Command::new("script"));
        script
            .args(["--quiet", "--return", "--command"])
            .arg(format!(
                "'{}' setup --claude-token",
                env!("CARGO_BIN_EXE_eawf")
            ))
            .arg("/dev/null")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut child = script.spawn()?;
        let mut keyboard = child.stdin.take().ok_or("no keyboard")?;
        let mut screen = child.stdout.take().ok_or("no screen")?;
        let mut shown = Vec::new();
        while !shown.ends_with(PROMPT_END.as_bytes()) {
            let mut byte = [0];
            if screen.read(&mut byte)? == 0 {
                return Err(format!("no prompt: {}", String::from_utf8_lossy(&shown)).into());
            }
            shown.push(byte[0]);
        }
        keyboard.write_all(typed.as_bytes())?;
        screen.read_to_end(&mut shown)?;
        let status = child.wait()?;
        Ok((status.code(), String::from_utf8(shown)?))
    }

    #[test]
    fn claude_token_is_saved_owner_only_and_never_shown() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let world = World::new()?;
        fs::write(
            world.token_file(),
            "an earlier and much longer token than this",
        )?;
        fs::set_permissions(world.token_file(), fs::Permissions::from_mode(0o644))?;

        let (code, shown) = type_in(&world, &format!("{}\n", token()))?;

        assert_eq!(code, Some(0), "{shown}");
        assert!(!shown.contains("made-up"), "{shown}");
        assert_eq!(fs::read_to_string(world.token_file())?, token());
        let mode = fs::metadata(world.token_file())?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let record = fs::read_to_string(world.hub.path().join("setup.json"))?;
        assert!(record.contains("claude-token"), "{record}");
        assert!(!record.contains("made-up"), "{record}");
        Ok(())
    }

    #[test]
    fn claude_token_pasted_with_a_line_break_is_refused_whole() -> TestResult {
        let world = World::new()?;
        fs::write(world.token_file(), EARLIER)?;
        let (code, shown) = type_in(&world, &format!("{}\nmade-up-rest", token()))?;
        assert_eq!(code, Some(1), "{shown}");
        assert!(shown.contains("more than one line"), "{shown}");
        assert!(!shown.contains("made-up"), "{shown}");
        assert_eq!(fs::read_to_string(world.token_file())?, EARLIER);
        Ok(())
    }

    #[test]
    fn claude_token_ended_by_control_c_saves_nothing() -> TestResult {
        let world = World::new()?;
        let (code, shown) = type_in(&world, "made-up\u{3}")?;
        assert_eq!(code, Some(1), "{shown}");
        assert!(!shown.contains("made-up"), "{shown}");
        assert!(!world.token_file().exists());
        Ok(())
    }
}
