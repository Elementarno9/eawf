//! The `claude -p` argument vector and the files of the Run's home.
//!
//! The vector is the full headless flag set of Claude Code 2.1.354, run
//! on the operator's own login: it never holds `--bare`, because bare
//! mode reads no stored login and the turn ends "Not logged in".

use std::ffi::{OsStr, OsString};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use eawf_config::model::AtLeastOne;
use eawf_jail::Backend;
use eawf_jail::provider::{ClaudeSandbox, claude_settings};
use eawf_platform::replace::put_in_place;
use serde::Serialize;
use serde_json::Value;

use crate::route::Launch;
use crate::worker::guard::READING_TOOLS;
use crate::worker::supervise::WorkerProgram;

/// The longest command line Windows starts a process with, in UTF-16
/// characters, its terminating null included. The inline report schema
/// is the one large value on the command line, so the check holds on
/// every system: a schema that starts a Run on Linux starts it on
/// Windows too.
const COMMAND_LINE_LIMIT: usize = 32_767;

/// The fewest turns a Run with a report needs: the structured output is
/// a tool call, so it takes a turn after the agent's last.
const MIN_TURNS: i64 = 2;

/// The name of the Run settings file in the private home.
pub const SETTINGS_FILE: &str = "claude-settings.json";

/// The name [`SETTINGS_FILE`] has until it is whole.
const STAGED_SETTINGS: &str = "claude-settings.json.new";

/// The built-in tools of a Run's agent on Linux and macOS. Left out are
/// the question tool, as a Run asks through its report; the plan-mode
/// and worktree tools, as the hub owns the plan and the worktree; the
/// scheduling, messaging and notification tools of an interactive
/// session, which has an operator where a Run has none; and the Monitor
/// and Skill tools, whose every call the permission table refuses.
const TOOLS: [&str; 10] = [
    "Bash",
    "Edit",
    "Glob",
    "Grep",
    "NotebookEdit",
    "Read",
    "Task",
    "ToolSearch",
    "WebSearch",
    "Write",
];

/// The tool that would put a question to the operator. Print mode offers
/// it once the Run has a permission host, so it is also disallowed by
/// name, which removes it whatever `--tools` lists.
const QUESTION_TOOL: &str = "AskUserQuestion";

/// What one `claude -p` launch is built from.
#[derive(Debug, Clone, Copy)]
pub struct Invocation<'a> {
    /// The resolved `claude` program.
    pub claude: &'a Path,
    /// The route: its model, effort and turn limit.
    pub route: &'a Launch,
    /// The Run's provider session id, a UUID.
    pub session_id: &'a str,
    /// Whether the launch starts that session, resumes it or plays its
    /// salvage turn.
    pub turn: TurnKind,
    /// Whether the Run is a reviewer Run, whose agent gets reading tools
    /// only.
    pub reviewer: bool,
    /// The Run settings file [`write_settings`] wrote, as the program
    /// sees it.
    pub settings: &'a Path,
    /// The jail back end of the host, which picks the shell tools.
    pub backend: Backend,
    /// The JSON Schema of the `AgentReport` the Run ends with, passed
    /// inline because Claude Code reads the schema from no file.
    pub report_schema: &'a Value,
}

/// How one launch of a Claude worker opens the Run's provider session. The
/// Run contract of the Agent SDK worker names it in these words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnKind {
    /// Starts the session under its id.
    Fresh,
    /// Resumes the session an earlier worker began.
    Resumed,
    /// Resumes the session for its salvage turn: no tools, and only the
    /// turns the report takes.
    Salvage,
}

/// A `claude` command line Windows would not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "command_line_too_long: the claude command line is {length} characters with its terminating null, over the Windows limit of {limit}"
)]
pub struct CommandLineTooLong {
    /// The command line's length in UTF-16 characters, its terminating
    /// null included.
    pub length: usize,
    /// The Windows limit, 32,767.
    pub limit: usize,
}

/// The settings a Run's Claude Code reads from its `--settings` file, in
/// Claude Code's field names.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RunSettings {
    /// Off: a Run keeps no memory of its own between sessions.
    auto_memory_enabled: bool,
    /// On: no claude.ai connector of the operator's account reaches a Run.
    disable_claude_ai_connectors: bool,
    /// Claude Code's own sandbox, as the jail sets it.
    sandbox: ClaudeSandbox,
}

/// Returns the turn limit Claude Code gets for the turn `turn` of a Run
/// whose route sets `limit`; `None` means no limit. A limit of one is
/// raised to two, the fewest that leave room for the report, and a salvage
/// turn has those two whatever the route sets.
pub(crate) fn turn_limit(limit: Option<AtLeastOne>, turn: TurnKind) -> Option<i64> {
    match turn {
        TurnKind::Salvage => Some(MIN_TURNS),
        TurnKind::Fresh | TurnKind::Resumed => limit.map(|turns| turns.get().max(MIN_TURNS)),
    }
}

/// Returns the program and arguments that start the Run `invocation`
/// describes as `claude -p`, reading the Task packet and the hub's answers
/// on standard input and writing stream-json on standard output.
///
/// The jail's Claude settings give the setting sources, the strict MCP
/// configuration and the shell tools of the host. `--tools` names every
/// built-in tool the program has at all, so what it leaves out cannot be
/// called: a reviewer Run gets [`READING_TOOLS`] and a salvage turn none.
/// [`turn_limit`] gives the turn limit. A resumed or salvage turn passes
/// `--resume` in place of `--session-id`.
///
/// # Errors
///
/// Returns [`CommandLineTooLong`] when the command line, quoted as Windows
/// receives it, would exceed the Windows limit; no process starts then.
pub fn argv(invocation: &Invocation<'_>) -> Result<WorkerProgram, CommandLineTooLong> {
    let jail = claude_settings(invocation.backend);
    let route = invocation.route;
    let tools: Vec<&str> = if invocation.turn == TurnKind::Salvage {
        Vec::new()
    } else if invocation.reviewer {
        READING_TOOLS.to_vec()
    } else {
        TOOLS
            .into_iter()
            .filter(|tool| !jail.tools_omitted.contains(tool))
            .chain(jail.tools_added.iter().copied())
            .collect()
    };
    let session_flag = match invocation.turn {
        TurnKind::Fresh => "--session-id",
        TurnKind::Resumed | TurnKind::Salvage => "--resume",
    };
    let mut args: Vec<OsString> = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--include-hook-events",
        "--replay-user-messages",
        "--forward-subagent-text",
        session_flag,
        invocation.session_id,
        "--setting-sources",
        &jail.options.setting_sources.join(","),
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    args.extend([
        OsString::from("--settings"),
        invocation.settings.as_os_str().to_owned(),
    ]);
    if jail.options.strict_mcp_config {
        args.push(OsString::from("--strict-mcp-config"));
    }
    args.extend(
        [
            "--restricted",
            "--tools",
            &tools.join(","),
            "--disallowedTools",
            QUESTION_TOOL,
            "--permission-mode",
            "manual",
            "--permission-prompts",
            "host",
            "--permission-prompt-tool",
            "stdio",
            "--system-prompt-snapshot",
            "on",
            "--exclude-dynamic-system-prompt-sections",
            "--model",
            &route.model,
            "--effort",
            &route.effort,
        ]
        .map(OsString::from),
    );
    if let Some(turns) = turn_limit(route.max_turns, invocation.turn) {
        args.extend([
            OsString::from("--max-turns"),
            OsString::from(turns.to_string()),
        ]);
    }
    args.extend([
        OsString::from("--json-schema"),
        OsString::from(invocation.report_schema.to_string()),
    ]);
    let program = invocation.claude.as_os_str();
    let length = command_line_length(program, &args) + 1;
    if length > COMMAND_LINE_LIMIT {
        return Err(CommandLineTooLong {
            length,
            limit: COMMAND_LINE_LIMIT,
        });
    }
    Ok(WorkerProgram {
        program: program.to_owned(),
        args,
        folders: invocation
            .claude
            .parent()
            .map(Path::to_path_buf)
            .into_iter()
            .collect(),
        contract: None,
    })
}

/// Writes the Run settings file into `home`, the Run's private home that
/// `CLAUDE_CONFIG_DIR` names, readable by the hub's user only, with
/// Claude Code's sandbox as the jail on `backend` sets it.
///
/// A later turn of the same Run, such as its salvage turn, replaces the
/// file with one of the same content. A new file is renamed into place, so a
/// link or a pipe the Run put there is replaced.
///
/// Returns the file's path as the hub sees it; the program finds the file
/// under [`SETTINGS_FILE`] in the home folder it sees.
///
/// # Errors
///
/// Returns the I/O error of creating or writing the file: `NotFound` when
/// `home` does not exist.
pub fn write_settings(home: &Path, backend: Backend) -> io::Result<PathBuf> {
    let settings = RunSettings {
        auto_memory_enabled: false,
        disable_claude_ai_connectors: true,
        sandbox: claude_settings(backend).options.sandbox,
    };
    let mut file = crate::worker::supervise::fresh_file(home, STAGED_SETTINGS)?;
    file.write_all(&serde_json::to_vec(&settings)?)?;
    drop(file);
    let path = home.join(SETTINGS_FILE);
    put_in_place(&home.join(STAGED_SETTINGS), &path)?;
    Ok(path)
}

/// Returns the length of the command line Windows builds from `program`
/// and `args`, in UTF-16 characters without the terminating null, quoted
/// as the standard library quotes it: the program always in quotes, an
/// argument in quotes when it is empty or holds a space or a tab, every
/// quote escaped by a backslash, and every backslash before a quote,
/// escaped or closing, doubled.
fn command_line_length(program: &OsStr, args: &[OsString]) -> usize {
    let program = program.to_string_lossy().encode_utf16().count() + 2;
    args.iter()
        .fold(program, |length, arg| length + 1 + quoted_length(arg))
}

/// Returns the length of `arg` as [`command_line_length`] quotes it.
fn quoted_length(arg: &OsStr) -> usize {
    let text = arg.to_string_lossy();
    let mut length = text.encode_utf16().count();
    let mut backslashes = 0;
    for character in text.chars() {
        match character {
            '\\' => backslashes += 1,
            '"' => {
                length += backslashes + 1;
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
    }
    if text.is_empty() || text.contains([' ', '\t']) {
        length + 2 + backslashes
    } else {
        length
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::io;
    use std::path::Path;

    use eawf_config::model::{AtLeastOne, Provider};
    use eawf_jail::Backend;
    use serde_json::{Value, json};

    use super::{
        COMMAND_LINE_LIMIT, CommandLineTooLong, Invocation, TurnKind, argv, command_line_length,
        write_settings,
    };
    use crate::route::Launch;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// The vector of a Linux Run on Claude Code 2.1.354, flag by flag.
    const GOLDEN: [&str; 39] = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--include-hook-events",
        "--replay-user-messages",
        "--forward-subagent-text",
        "--session-id",
        "0f8fad5b-d9cb-469f-a165-70867728950e",
        "--setting-sources",
        "",
        "--settings",
        "home/claude-settings.json",
        "--strict-mcp-config",
        "--restricted",
        "--tools",
        "Bash,Edit,Glob,Grep,NotebookEdit,Read,Task,ToolSearch,WebSearch,Write",
        "--disallowedTools",
        "AskUserQuestion",
        "--permission-mode",
        "manual",
        "--permission-prompts",
        "host",
        "--permission-prompt-tool",
        "stdio",
        "--system-prompt-snapshot",
        "on",
        "--exclude-dynamic-system-prompt-sections",
        "--model",
        "claude-opus-5-5",
        "--effort",
        "high",
        "--max-turns",
        "40",
        "--json-schema",
        r#"{"type":"object"}"#,
    ];

    fn launch(max_turns: Option<i64>) -> Result<Launch, Box<dyn std::error::Error>> {
        Ok(Launch {
            provider: Provider::Claude,
            model: "claude-opus-5-5".to_owned(),
            effort_requested: "high".to_owned(),
            effort: "high".to_owned(),
            max_turns: max_turns.map(AtLeastOne::try_from).transpose()?,
            fallback: None,
        })
    }

    fn invocation<'a>(
        route: &'a Launch,
        backend: Backend,
        report_schema: &'a Value,
    ) -> Invocation<'a> {
        Invocation {
            claude: Path::new("bin/claude"),
            route,
            session_id: "0f8fad5b-d9cb-469f-a165-70867728950e",
            turn: TurnKind::Fresh,
            reviewer: false,
            settings: Path::new("home/claude-settings.json"),
            backend,
            report_schema,
        }
    }

    fn strings(args: &[OsString]) -> Vec<&str> {
        args.iter().filter_map(|arg| arg.to_str()).collect()
    }

    /// The value after `flag` in `args`, if `flag` is there.
    fn value<'a>(args: &'a [OsString], flag: &str) -> Option<&'a str> {
        let at = args.iter().position(|arg| arg == flag)?;
        args.get(at + 1).and_then(|arg| arg.to_str())
    }

    #[test]
    fn argv_golden_for_claude_code_2_1_354_holds_every_headless_flag_and_no_bare() -> TestResult {
        let route = launch(Some(40))?;
        let schema = json!({"type": "object"});
        let program = argv(&invocation(&route, Backend::Bwrap, &schema))?;
        assert_eq!(program.program, OsStr::new("bin/claude"));
        assert_eq!(strings(&program.args), GOLDEN);
        assert!(!program.args.iter().any(|arg| arg == "--bare"));
        Ok(())
    }

    #[test]
    fn argv_on_windows_gives_the_powershell_tool_for_bash() -> TestResult {
        let route = launch(None)?;
        let schema = json!({});
        let windows = argv(&invocation(&route, Backend::Mxc, &schema))?;
        assert_eq!(
            value(&windows.args, "--tools"),
            Some("Edit,Glob,Grep,NotebookEdit,Read,Task,ToolSearch,WebSearch,Write,PowerShell")
        );
        let macos = argv(&invocation(&route, Backend::Seatbelt, &schema))?;
        assert_eq!(value(&macos.args, "--tools"), Some(GOLDEN[19]));
        Ok(())
    }

    #[test]
    fn reviewer_tools_of_claude_p_only_read_and_a_worker_keeps_its_list() -> TestResult {
        let route = launch(Some(2))?;
        let schema = json!({});
        for backend in [Backend::Bwrap, Backend::Seatbelt, Backend::Mxc] {
            for (reviewer, turn, tools) in [
                (true, TurnKind::Fresh, Some("Glob,Grep,Read")),
                (true, TurnKind::Salvage, Some("")),
                (false, TurnKind::Salvage, Some("")),
            ] {
                let program = argv(&Invocation {
                    reviewer,
                    turn,
                    ..invocation(&route, backend, &schema)
                })?;
                assert_eq!(value(&program.args, "--tools"), tools, "{backend:?}");
                assert!(!program.args.iter().any(|arg| arg == "--mcp-config"));
            }
        }
        let worker = argv(&invocation(&route, Backend::Bwrap, &schema))?;
        assert_eq!(value(&worker.args, "--tools"), Some(GOLDEN[19]));
        Ok(())
    }

    #[test]
    fn argv_raises_a_one_turn_limit_to_the_two_turns_a_report_takes() -> TestResult {
        let schema = json!({});
        for (limit, passed) in [
            (Some(1), Some("2")),
            (Some(2), Some("2")),
            (Some(3), Some("3")),
        ] {
            let route = launch(limit)?;
            let program = argv(&invocation(&route, Backend::Bwrap, &schema))?;
            assert_eq!(value(&program.args, "--max-turns"), passed, "{limit:?}");
        }
        let route = launch(None)?;
        let program = argv(&invocation(&route, Backend::Bwrap, &schema))?;
        assert!(!program.args.iter().any(|arg| arg == "--max-turns"));
        Ok(())
    }

    #[test]
    fn argv_offers_no_refused_tool() -> TestResult {
        let route = launch(Some(40))?;
        let schema = json!({});
        for backend in [Backend::Bwrap, Backend::Seatbelt, Backend::Mxc] {
            for turn in [TurnKind::Fresh, TurnKind::Resumed, TurnKind::Salvage] {
                let program = argv(&Invocation {
                    turn,
                    ..invocation(&route, backend, &schema)
                })?;
                let tools = value(&program.args, "--tools").ok_or("no --tools")?;
                assert!(
                    !tools
                        .split(',')
                        .any(|tool| ["Monitor", "Skill"].contains(&tool)),
                    "{backend:?} {turn:?}: {tools}"
                );
                assert!(!program.args.iter().any(|arg| arg == "--fallback-model"));
            }
        }
        Ok(())
    }

    #[test]
    fn argv_refuses_a_schema_one_character_past_the_windows_limit() -> TestResult {
        let route = launch(Some(40))?;
        let padded = |pad: usize| json!({"description": "a".repeat(pad)});
        let empty = padded(0);
        let base = argv(&invocation(&route, Backend::Mxc, &empty))?;
        let base_length = command_line_length(&base.program, &base.args) + 1;
        let fits = padded(COMMAND_LINE_LIMIT - base_length);
        let at_limit = argv(&invocation(&route, Backend::Mxc, &fits))?;
        assert_eq!(
            command_line_length(&at_limit.program, &at_limit.args) + 1,
            COMMAND_LINE_LIMIT
        );
        let over = padded(COMMAND_LINE_LIMIT - base_length + 1);
        let refused = argv(&invocation(&route, Backend::Mxc, &over));
        assert!(
            matches!(
                refused,
                Err(CommandLineTooLong { length, limit: 32_767 }) if length == COMMAND_LINE_LIMIT + 1
            ),
            "{refused:?}"
        );
        Ok(())
    }

    #[test]
    fn argv_fits_the_agent_report_schema_under_the_windows_limit() -> TestResult {
        let schema = crate::worker::report_schema::claude();
        let route = launch(Some(40))?;
        let program = argv(&invocation(&route, Backend::Mxc, &schema))?;
        assert_eq!(
            value(&program.args, "--json-schema"),
            Some(schema.to_string().as_str())
        );
        Ok(())
    }

    #[test]
    fn argv_command_line_length_counts_windows_quoting() {
        let length = |args: &[&str]| {
            let args: Vec<OsString> = args.iter().map(OsString::from).collect();
            command_line_length(OsStr::new("c"), &args)
        };
        assert_eq!(length(&[]), 3, "the program is always quoted");
        assert_eq!(length(&["ab"]), 6);
        assert_eq!(length(&[""]), 6, "an empty argument is quoted");
        assert_eq!(length(&["a b"]), 9, "a space quotes the argument");
        assert_eq!(length(&["a\tb"]), 9, "a tab quotes the argument");
        assert_eq!(length(&[r#"a"b"#]), 8, r#"a quote is escaped: a\"b"#);
        assert_eq!(
            length(&[r#"a\"b"#]),
            10,
            r#"a backslash before a quote doubles: a\\\"b"#
        );
        assert_eq!(length(&[r"a\b"]), 7, "a backslash elsewhere stays single");
        assert_eq!(
            length(&[r"a b\"]),
            11,
            r#"a closing backslash doubles: "a b\\""#
        );
        assert_eq!(length(&["a", "b"]), 7, "one space between arguments");
    }

    #[test]
    fn argv_write_settings_turns_memory_connectors_and_sandbox_off() -> TestResult {
        let home = tempfile::tempdir()?;
        let path = write_settings(home.path(), Backend::Bwrap)?;
        assert_eq!(path, home.path().join("claude-settings.json"));
        let written: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        assert_eq!(
            written,
            json!({
                "autoMemoryEnabled": false,
                "disableClaudeAiConnectors": true,
                "sandbox": {"enabled": false},
            })
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&path)?.permissions().mode() & 0o777,
                0o600
            );
        }
        Ok(())
    }

    #[test]
    fn argv_write_settings_refuses_a_missing_home_and_rewrites_an_existing_file() -> TestResult {
        let home = tempfile::tempdir()?;
        let missing = write_settings(&home.path().join("absent"), Backend::Bwrap);
        assert_eq!(
            missing.map_err(|error| error.kind()).err(),
            Some(io::ErrorKind::NotFound)
        );
        let path = write_settings(home.path(), Backend::Bwrap)?;
        let first = std::fs::read(&path)?;
        std::fs::write(
            &path,
            b"{\"stale\": true, \"padding\": \"longer than the settings\"}",
        )?;
        assert_eq!(write_settings(home.path(), Backend::Bwrap)?, path);
        assert_eq!(
            std::fs::read(&path)?,
            first,
            "a later turn writes the same content"
        );
        Ok(())
    }

    /// Puts a link, then a named pipe, in place of the file, as a Run may.
    #[cfg(unix)]
    #[test]
    fn run_home_file_settings_replaces_a_link_and_a_pipe() -> TestResult {
        let root = tempfile::tempdir()?;
        let (home, target) = (root.path().join("home"), root.path().join("target"));
        std::fs::create_dir(&home)?;
        std::fs::write(&target, "kept")?;
        let file = home.join("claude-settings.json");
        for pipe in [false, true] {
            if pipe {
                std::fs::remove_file(&file)?;
                let made = std::process::Command::new("mkfifo").arg(&file).status()?;
                assert!(made.success());
            } else {
                std::os::unix::fs::symlink(&target, &file)?;
            }
            let (done, written) = std::sync::mpsc::channel();
            let folder = home.clone();
            std::thread::spawn(move || done.send(write_settings(&folder, Backend::Bwrap)));

            // A write that opened the pipe would wait for a reader.
            written.recv_timeout(std::time::Duration::from_secs(10))??;

            assert!(std::fs::symlink_metadata(&file)?.is_file(), "{pipe}");
            assert_eq!(std::fs::read_to_string(&target)?, "kept", "{pipe}");
            assert_eq!(std::fs::read_dir(&home)?.count(), 1, "{pipe}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn run_home_file_settings_is_whole_while_it_is_written_again() -> TestResult {
        use std::sync::atomic::{AtomicBool, Ordering};

        let home = tempfile::tempdir()?;
        let folder = home.path();
        write_settings(folder, Backend::Bwrap)?;
        let file = folder.join("claude-settings.json");
        let whole = std::fs::read(&file)?;
        let over = AtomicBool::new(false);
        let torn = std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let mut torn = 0;
                while !over.load(Ordering::SeqCst) {
                    torn += u32::from(std::fs::read(&file).ok().as_ref() != Some(&whole));
                }
                torn
            });
            let written: Vec<_> = (0..500)
                .map(|_| write_settings(folder, Backend::Bwrap))
                .collect();
            over.store(true, Ordering::SeqCst);
            assert!(written.iter().all(Result::is_ok), "{written:?}");
            reader.join()
        });
        assert_eq!(torn.ok(), Some(0));
        Ok(())
    }

    #[test]
    fn argv_resumes_the_session_and_a_salvage_turn_has_no_tools_and_two_turns() -> TestResult {
        let route = launch(Some(40))?;
        let schema = json!({});
        let session = "0f8fad5b-d9cb-469f-a165-70867728950e";
        for (turn, tools, turns) in [
            (TurnKind::Resumed, Some(GOLDEN[19]), Some("40")),
            (TurnKind::Salvage, Some(""), Some("2")),
        ] {
            let program = argv(&Invocation {
                turn,
                ..invocation(&route, Backend::Bwrap, &schema)
            })?;
            assert_eq!(value(&program.args, "--resume"), Some(session), "{turn:?}");
            assert!(
                !program.args.iter().any(|arg| arg == "--session-id"),
                "{turn:?}"
            );
            assert_eq!(value(&program.args, "--tools"), tools, "{turn:?}");
            assert_eq!(value(&program.args, "--max-turns"), turns, "{turn:?}");
        }
        let unlimited = launch(None)?;
        let salvage = argv(&Invocation {
            turn: TurnKind::Salvage,
            ..invocation(&unlimited, Backend::Mxc, &schema)
        })?;
        assert_eq!(
            value(&salvage.args, "--tools"),
            Some(""),
            "no PowerShell either"
        );
        assert_eq!(value(&salvage.args, "--max-turns"), Some("2"));
        Ok(())
    }
}
