//! Certifying a Claude Code version for the `claude -p` driver.
//!
//! The installed program updates itself, and a vendor change such as
//! making `--bare` the `-p` default would move headless Runs off the plan
//! login, so a version runs `cli` Runs only after one probe of it passed:
//! `--version` prints a version, `--help` lists the flags of the Run's
//! argument vector, `auth status` names a plan login, and one turn on that
//! vector ends in success with no key source. Passed versions are kept in
//! [`FILE`] under the hub home, matched by the program's resolved path,
//! length and modification time, so an update of the program needs a new
//! probe before its next Run.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, UNIX_EPOCH};

use eawf_config::model::{AtLeastOne, Provider};
use eawf_jail::env::HubEnv;
use eawf_model::runtime_ops::{
    CertifiedRuntime, CertifyOutcome, CertifyStageResult, ProbeCheck, ProbeFailure,
};
use eawf_model::seal::UtcTimestamp;
use eawf_model::worker::AuthSource;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use crate::route::Launch;
use crate::worker::cli::adapter;
use crate::worker::cli::argv::TurnKind;

/// The file under the hub home that lists the certified versions.
pub const FILE: &str = "certifications.json";

/// How long one probe may take: under the command line's 30 s answer
/// timeout, so the operator reads the outcome rather than a timeout.
const PROBE_WAIT: Duration = Duration::from_secs(25);

/// The flags of the argument vector that the program accepts but its
/// `--help` does not list as options; the probe turn passes both, so a
/// program that refuses either fails the turn instead.
const UNLISTED_FLAGS: [&str; 2] = ["--max-turns", "--permission-prompt-tool"];

/// The `apiKeySource` of `system/init` that names no key.
const NO_KEY: &str = "none";

/// The model of the probe turn: the cheapest, as the turn proves the
/// argument vector and the login, not the model.
const PROBE_MODEL: &str = "haiku";

/// The effort of the probe turn.
const PROBE_EFFORT: &str = "low";

/// The turn limit of the probe: the structured report needs two turns.
const PROBE_TURNS: i64 = 3;

/// The probe turn's prompt.
const PROBE_PROMPT: &str = "This is a probe turn. Use no tool. Report verdict pass with no \
     criteria, no changed paths, no artifacts, no followups, the summary \"probe\" and no \
     question set.";

/// The certified versions, as [`FILE`] holds them.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Certifications {
    /// One entry per program whose last probe passed.
    certified: Vec<Certified>,
}

/// One program whose last probe passed.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Certified {
    /// The program, its links resolved.
    program: PathBuf,
    /// The version it printed.
    version: String,
    /// Its length in bytes when probed.
    len: u64,
    /// Its modification time when probed, in nanoseconds since
    /// 1970-01-01T00:00:00Z.
    modified_ns: u64,
    /// When the probe ran.
    probed_at: UtcTimestamp,
}

/// The identity of a program file a certification is bound to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Identity {
    len: u64,
    modified_ns: u64,
}

impl Identity {
    /// Reads the identity of the file `program`.
    fn of(program: &Path) -> io::Result<Self> {
        let metadata = std::fs::metadata(program)?;
        let modified = metadata
            .modified()?
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        Ok(Self {
            len: metadata.len(),
            modified_ns: u64::try_from(modified.as_nanos()).map_err(io::Error::other)?,
        })
    }
}

/// Returns whether the certifications file `file` holds a passed probe of
/// the program `claude`, a resolved path, as it is on disk now. A missing
/// or unreadable file, or a program changed since its probe, admits
/// nothing.
#[must_use]
pub fn admits(file: &Path, claude: &Path) -> bool {
    let Ok(identity) = Identity::of(claude) else {
        return false;
    };
    read(file).is_ok_and(|certifications| {
        certifications.certified.iter().any(|entry| {
            entry.program == claude
                && Identity {
                    len: entry.len,
                    modified_ns: entry.modified_ns,
                } == identity
        })
    })
}

/// Probes the program `claude`, a resolved path, run with the hub's
/// environment `env`, in the scratch folder `folder`, and records the
/// outcome in the certifications file `file`: a passed probe replaces the
/// program's entry, a failed one removes it. `folder` is emptied first
/// and removed after.
///
/// Returns what the probe found, stamped `probed_at`.
///
/// # Errors
///
/// Returns the I/O error of preparing `folder`, reading the program's
/// file, or reading or writing `file`; a `file` that fails its model is
/// replaced. A check that fails is a failure of the result, not an
/// error.
pub async fn certify(
    claude: &Path,
    env: &HubEnv,
    folder: &Path,
    file: &Path,
    probed_at: UtcTimestamp,
) -> io::Result<CertifyStageResult> {
    let identity = Identity::of(claude)?;
    match std::fs::remove_dir_all(folder) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => std::fs::create_dir_all(folder)?,
    }
    let probed = tokio::time::timeout(PROBE_WAIT, probe(claude, env, folder)).await;
    std::fs::remove_dir_all(folder)?;
    let (version, failures) = probed.unwrap_or_else(|_| {
        (
            String::new(),
            vec![ProbeFailure {
                check: ProbeCheck::Turn,
                detail: format!("the probe did not finish within {} s", PROBE_WAIT.as_secs()),
            }],
        )
    });
    let outcome = if failures.is_empty() {
        CertifyOutcome::Passed
    } else {
        CertifyOutcome::Failed
    };
    // Only the hub writes the file, so one that fails its model holds
    // nothing worth keeping: it starts over rather than block every probe.
    let mut certifications = match read(file) {
        Ok(certifications) => certifications,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData
            ) =>
        {
            Certifications::default()
        }
        Err(error) => return Err(error),
    };
    certifications
        .certified
        .retain(|entry| entry.program != claude);
    if outcome == CertifyOutcome::Passed {
        certifications.certified.push(Certified {
            program: claude.to_owned(),
            version: version.clone(),
            len: identity.len,
            modified_ns: identity.modified_ns,
            probed_at: probed_at.clone(),
        });
    }
    write(file, &certifications)?;
    Ok(CertifyStageResult {
        runtime: CertifiedRuntime::ClaudeCode,
        version,
        program: claude.to_owned(),
        outcome,
        failures,
        probed_at,
    })
}

/// Runs every check on `claude` in `folder`; returns the version printed
/// and the failed checks, in probe order. The turn runs only on a plan
/// login, as on any other login it could not prove the plan login.
async fn probe(claude: &Path, env: &HubEnv, folder: &Path) -> (String, Vec<ProbeFailure>) {
    let mut failures = Vec::new();
    let mut fail = |check, detail| failures.push(ProbeFailure { check, detail });
    let version = output(claude, &["--version"], env).await;
    let version = match version
        .as_deref()
        .map(str::split_whitespace)
        .map(|mut words| words.next())
    {
        Ok(Some(version)) if version.starts_with(|c: char| c.is_ascii_digit()) => {
            version.to_owned()
        }
        Ok(_) => {
            fail(
                ProbeCheck::Version,
                "--version printed no version".to_owned(),
            );
            String::new()
        }
        Err(error) => {
            fail(
                ProbeCheck::Version,
                format!("--version did not run: {error}"),
            );
            String::new()
        }
    };
    let route = probe_route();
    let session = session_id();
    let launched = adapter::command(
        claude.as_os_str(),
        &route,
        folder,
        folder,
        &session,
        TurnKind::Fresh,
        env,
    )
    .await;
    let launch = match launched {
        Ok(launch) => launch,
        Err(error @ adapter::CommandError::LoginMissing { .. }) => {
            fail(ProbeCheck::Login, error.to_string());
            return (version, failures);
        }
        Err(error) => {
            fail(ProbeCheck::Turn, error.to_string());
            return (version, failures);
        }
    };
    match output(claude, &["--help"], env).await {
        Ok(help) => {
            let listed = listed_flags(&help);
            let missing: Vec<&str> = argv_flags(&launch.program.args)
                .into_iter()
                .filter(|flag| !UNLISTED_FLAGS.contains(flag) && !listed.contains(flag))
                .collect();
            if !missing.is_empty() {
                fail(
                    ProbeCheck::HelpFlags,
                    format!("--help lists no {}", missing.join(", ")),
                );
            }
        }
        Err(error) => fail(
            ProbeCheck::HelpFlags,
            format!("--help did not run: {error}"),
        ),
    }
    if launch.login != AuthSource::Subscription {
        fail(
            ProbeCheck::Login,
            "auth status names no plan login; the probe proves the plan login only".to_owned(),
        );
        return (version, failures);
    }
    if let Err(detail) = turn(&launch.program.program, &launch.program.args, env, folder).await {
        fail(ProbeCheck::Turn, detail);
    }
    (version, failures)
}

/// The route of the probe turn.
fn probe_route() -> Launch {
    Launch {
        provider: Provider::Claude,
        model: PROBE_MODEL.to_owned(),
        effort_requested: PROBE_EFFORT.to_owned(),
        effort: PROBE_EFFORT.to_owned(),
        max_turns: AtLeastOne::try_from(PROBE_TURNS).ok(),
        fallback: None,
    }
}

/// Runs `program` with `args` and the environment `env` and returns its
/// standard output, whatever its exit status.
async fn output(program: &Path, args: &[&str], env: &HubEnv) -> io::Result<String> {
    let output = tokio::process::Command::from(eawf_layout::process::command(program))
        .args(args)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Returns every flag the option rows of `help` name: a row starts with a
/// short indent and a dash, and names its flags before its description.
/// A wrapped description line is indented deeper, so it names none.
fn listed_flags(help: &str) -> BTreeSet<&str> {
    help.lines()
        .filter(|line| {
            let indent = line.len() - line.trim_start().len();
            indent < 8 && line.trim_start().starts_with('-')
        })
        .flat_map(|line| {
            let row = line.trim_start();
            let names = row.split("  ").next().unwrap_or(row);
            names.split([' ', ',']).filter(|word| word.starts_with('-'))
        })
        .collect()
}

/// Returns the flags of the argument vector `args`, in order: every
/// argument that starts with a dash.
fn argv_flags(args: &[OsString]) -> Vec<&str> {
    args.iter()
        .filter_map(|arg| arg.to_str())
        .filter(|arg| arg.starts_with('-'))
        .collect()
}

/// Runs the probe turn: `program` with `args`, the environment `env` and
/// the working folder `folder`, given one user line. A permission request
/// is denied, as the probe asks for no tool.
///
/// # Errors
///
/// Returns what the program gave when the turn did not end in a `result`
/// of subtype `success` with `is_error` false, or when `system/init`
/// named a key source.
async fn turn(
    program: &std::ffi::OsStr,
    args: &[OsString],
    env: &HubEnv,
    folder: &Path,
) -> Result<(), String> {
    let mut child = tokio::process::Command::from(eawf_layout::process::command(program))
        .args(args)
        .env_clear()
        .envs(env)
        .current_dir(folder)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("the probe turn did not start: {error}"))?;
    let (Some(mut input), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err("the probe turn has no standard streams".to_owned());
    };
    let prompt = json!({
        "type": "user",
        "message": {"role": "user", "content": PROBE_PROMPT},
    });
    let written = format!("{prompt}\n");
    input
        .write_all(written.as_bytes())
        .await
        .map_err(|error| format!("the probe turn took no input: {error}"))?;
    let mut lines = BufReader::new(stdout).lines();
    let mut key_source = None;
    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|error| format!("the probe turn's output is unreadable: {error}"))?
    {
        let Ok(line) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match (line["type"].as_str(), line["subtype"].as_str()) {
            (Some("system"), Some("init")) => {
                key_source = line["apiKeySource"].as_str().map(str::to_owned);
            }
            (Some("control_request"), _) => {
                let denied = json!({
                    "type": "control_response",
                    "response": {
                        "subtype": "success",
                        "request_id": line["request_id"],
                        "response": {"behavior": "deny", "message": "the probe turn uses no tool"},
                    },
                });
                let written = format!("{denied}\n");
                input
                    .write_all(written.as_bytes())
                    .await
                    .map_err(|error| format!("the probe turn took no input: {error}"))?;
            }
            (Some("result"), subtype) => {
                drop(input);
                return judge(subtype, &line, key_source.as_deref());
            }
            _ => {}
        }
    }
    Err("the probe turn ended without a result line".to_owned())
}

/// Judges the `result` line `result` of subtype `subtype`, after a
/// `system/init` that named the key source `key_source`.
fn judge(subtype: Option<&str>, result: &Value, key_source: Option<&str>) -> Result<(), String> {
    let is_error = result["is_error"].as_bool();
    if subtype != Some("success") || is_error != Some(false) {
        return Err(format!(
            "the probe turn ended {} with is_error {}: {}",
            subtype.unwrap_or("without a subtype"),
            is_error.map_or_else(|| "unset".to_owned(), |flag| flag.to_string()),
            result["result"].as_str().unwrap_or(""),
        ));
    }
    match key_source {
        Some(NO_KEY) => Ok(()),
        Some(source) => Err(format!(
            "system/init names the key source {source}, not the plan login"
        )),
        None => Err("the probe turn wrote no system/init key source".to_owned()),
    }
}

/// A new provider session id for the probe: a version 4 UUID from the
/// process's random hash keys, so no probe resumes an earlier one.
fn session_id() -> String {
    use std::hash::{BuildHasher as _, Hasher as _};
    let bits = |salt: u64| {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u64(salt);
        hasher.finish()
    };
    let high = (bits(0) & !0xf000) | 0x4000;
    let low = (bits(1) & 0x3fff_ffff_ffff_ffff) | 0x8000_0000_0000_0000;
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        high >> 32,
        (high >> 16) & 0xffff,
        high & 0xffff,
        low >> 48,
        low & 0xffff_ffff_ffff
    )
}

/// Records the program `claude`, a resolved path, as it is on disk now,
/// as certified in the certifications file `file`, for a test that runs
/// `cli` Runs on a fake `claude` without probing it.
#[cfg(test)]
pub(crate) fn record_for_test(file: &Path, claude: &Path) -> io::Result<()> {
    let identity = Identity::of(claude)?;
    let certifications = Certifications {
        certified: vec![Certified {
            program: claude.to_owned(),
            version: "0.0.0".to_owned(),
            len: identity.len,
            modified_ns: identity.modified_ns,
            probed_at: "2026-01-01T00:00:00Z".parse().map_err(io::Error::other)?,
        }],
    };
    write(file, &certifications)
}

/// Reads the certifications file `file`.
fn read(file: &Path) -> io::Result<Certifications> {
    let text = std::fs::read_to_string(file)?;
    serde_json::from_str(&text).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Writes `certifications` to `file` through a staged file renamed over
/// it, so a reader sees the old list or the new one.
fn write(file: &Path, certifications: &Certifications) -> io::Result<()> {
    let mut staged = file.as_os_str().to_owned();
    staged.push(".staged");
    let staged = PathBuf::from(staged);
    let text = serde_json::to_string_pretty(certifications).map_err(io::Error::other)?;
    std::fs::write(&staged, text).and_then(|()| std::fs::rename(&staged, file))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{judge, listed_flags};

    #[test]
    fn listed_flags_reads_option_rows_only() {
        let help = "Usage: claude [options]\n\
                    \n\
                    Options:\n  \
                    -p, --print                 Print.\n  \
                    --disallowedTools, --disallowed-tools <tools...>\n                              \
                    Deny tools.\n  \
                    --permission-prompts <target>  Who answers: the host or\n                              \
                    --permission-prompt-tool.\n";
        let listed = listed_flags(help);
        assert_eq!(
            listed.into_iter().collect::<Vec<_>>(),
            [
                "--disallowed-tools",
                "--disallowedTools",
                "--permission-prompts",
                "--print",
                "-p"
            ]
        );
        assert!(listed_flags("").is_empty());
    }

    #[test]
    fn judge_passes_only_a_success_without_error_and_without_a_key_source() {
        let success = json!({"type": "result", "subtype": "success", "is_error": false});
        assert_eq!(judge(Some("success"), &success, Some("none")), Ok(()));
        assert!(judge(Some("success"), &success, Some("apiKeyHelper")).is_err());
        assert!(judge(Some("success"), &success, None).is_err());
        let unset = json!({"type": "result", "subtype": "success"});
        assert!(judge(Some("success"), &unset, Some("none")).is_err());
        let maxed = json!({"type": "result", "subtype": "error_max_turns", "is_error": false});
        assert!(judge(Some("error_max_turns"), &maxed, Some("none")).is_err());
        assert!(judge(None, &maxed, Some("none")).is_err());
    }
}

/// The probe of a fake `claude`, a shell script, so Unix only.
#[cfg(test)]
#[cfg(unix)]
mod probe_tests {
    use std::error::Error;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    use eawf_jail::env::HubEnv;
    use eawf_model::runtime_ops::{CertifyOutcome, CertifyStageResult, ProbeCheck};
    use eawf_model::seal::UtcTimestamp;
    use serde_json::{Value, json};

    use super::{FILE, admits, certify};
    use crate::worker::cli::adapter;
    use crate::worker::supervise::DriverNotCertified;

    type TestResult = Result<(), Box<dyn Error>>;

    /// The option names the `--help` of Claude Code 2.1.355 lists for the
    /// argument vector: every flag but `--max-turns` and
    /// `--permission-prompt-tool`, which it accepts without listing.
    const LISTED: [&str; 24] = [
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
        "--fallback-model <model>",
        "--json-schema <schema>",
    ];

    /// What the fake `claude` of one test plays.
    struct Fake {
        /// What `--version` prints.
        version: &'static str,
        /// The option rows `--help` prints.
        listed: Vec<&'static str>,
        /// The `authMethod` of `auth status`.
        auth_method: &'static str,
        /// The lines the probe turn prints.
        turn: Vec<Value>,
    }

    impl Fake {
        /// A version whose probe passes: the recorded plan login turn of
        /// Claude Code 2.1.355.
        fn passing() -> Self {
            Self {
                version: "2.1.355 (Claude Code)",
                listed: LISTED.to_vec(),
                auth_method: "claude.ai",
                turn: transcript("plan-login-init.jsonl"),
            }
        }

        /// Writes the fake as the executable `claude` in a new `bin/` under
        /// `root`; returns its resolved path and a hub environment whose
        /// `PATH` is that folder, then the system folders of `cat`. A turn without `--max-turns` or
        /// `--permission-prompt-tool stdio` ends in an error, as a
        /// program that refused either would; a turn records its arguments
        /// in `turn-args` under `root`.
        fn install(&self, root: &Path) -> Result<(PathBuf, HubEnv), Box<dyn Error>> {
            use std::os::unix::fs::PermissionsExt as _;
            let root = std::fs::canonicalize(root)?;
            let bin = root.join("bin");
            std::fs::create_dir_all(&bin)?;
            let help: String = self
                .listed
                .iter()
                .map(|row| format!("  {row:<38}  A flag.\n"))
                .collect();
            std::fs::write(
                root.join("help.txt"),
                format!("Usage: claude [options]\n\nOptions:\n{help}"),
            )?;
            let turn: String = self.turn.iter().map(|line| format!("{line}\n")).collect();
            std::fs::write(root.join("turn.jsonl"), turn)?;
            let root = root.display();
            let script = format!(
                "#!/bin/sh\n\
                 case \"$1\" in\n\
                 --version) echo '{version}'; exit 0;;\n\
                 --help) cat '{root}/help.txt'; exit 0;;\n\
                 auth) echo '{{\"authMethod\":\"{auth}\"}}'; exit 0;;\n\
                 esac\n\
                 echo \"$*\" > '{root}/turn-args'\n\
                 read -r prompt\n\
                 case \" $* \" in\n\
                 *' --max-turns '*' --permission-prompt-tool stdio '*|*' --permission-prompt-tool stdio '*' --max-turns '*) ;;\n\
                 *) echo '{{\"type\":\"result\",\"subtype\":\"error_during_execution\",\"is_error\":true,\"result\":\"unknown option\"}}'; exit 1;;\n\
                 esac\n\
                 cat '{root}/turn.jsonl'\n",
                version = self.version,
                auth = self.auth_method,
            );
            let claude = bin.join("claude");
            std::fs::write(&claude, script)?;
            std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755))?;
            let path =
                std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")])?;
            let env = [(OsString::from("PATH"), path)].into_iter().collect();
            Ok((claude, env))
        }
    }

    fn transcript(name: &str) -> Vec<Value> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/claude-p")
            .join(name);
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The recorded plan login turn with its `result` line replaced by
    /// `result`.
    fn ending_with(result: Value) -> Vec<Value> {
        let mut lines = transcript("plan-login-init.jsonl");
        *lines.last_mut().unwrap() = result;
        lines
    }

    fn stamp() -> UtcTimestamp {
        "2026-12-22T10:00:00Z".parse().unwrap()
    }

    /// Installs `fake` under `root` and probes it; returns the result, the
    /// program and the certifications file.
    async fn probe_of(
        fake: &Fake,
        root: &Path,
    ) -> Result<(CertifyStageResult, PathBuf, PathBuf, HubEnv), Box<dyn Error>> {
        let (claude, env) = fake.install(root)?;
        let file = root.join(FILE);
        let folder = root.join("certify");
        let result = certify(&claude, &env, &folder, &file, stamp()).await?;
        assert!(!folder.exists(), "the scratch folder is removed");
        Ok((result, claude, file, env))
    }

    #[tokio::test]
    async fn a_passed_probe_certifies_the_version_and_only_then_launch_admits_it() -> TestResult {
        let root = tempfile::tempdir()?;
        let fake = Fake::passing();
        let (claude, env) = fake.install(root.path())?;
        let file = root.path().join(FILE);
        assert_eq!(
            adapter::launch(&env, &file),
            Err(DriverNotCertified { driver: "cli" }),
            "an unprobed version is refused"
        );

        let (result, claude_probed, file, env) = probe_of(&fake, root.path()).await?;
        assert_eq!(claude_probed, claude);
        assert_eq!(result.outcome, CertifyOutcome::Passed, "{result:?}");
        assert!(result.failures.is_empty());
        assert_eq!(result.version, "2.1.355");
        assert_eq!(result.program, claude);
        assert_eq!(result.probed_at, stamp());
        assert!(admits(&file, &claude));
        assert_eq!(
            adapter::launch(&env, &file)?.program,
            claude.clone().into_os_string()
        );

        let args = std::fs::read_to_string(root.path().join("turn-args"))?;
        assert!(args.starts_with("-p --input-format stream-json"), "{args}");
        assert!(
            args.contains("--model haiku") && args.contains("--max-turns 3"),
            "{args}"
        );
        let stored: Value = serde_json::from_str(&std::fs::read_to_string(&file)?)?;
        assert_eq!(stored["certified"].as_array().map(Vec::len), Some(1));
        assert_eq!(stored["certified"][0]["version"], "2.1.355");
        Ok(())
    }

    #[tokio::test]
    async fn a_help_that_lists_no_argv_flag_fails_the_probe() -> TestResult {
        let root = tempfile::tempdir()?;
        let mut fake = Fake::passing();
        fake.listed
            .retain(|row| !row.starts_with("--json-schema") && !row.starts_with("--restricted"));
        let (result, claude, file, env) = probe_of(&fake, root.path()).await?;
        assert_eq!(result.outcome, CertifyOutcome::Failed);
        assert_eq!(result.failures.len(), 1, "{result:?}");
        assert_eq!(result.failures[0].check, ProbeCheck::HelpFlags);
        assert_eq!(
            result.failures[0].detail,
            "--help lists no --restricted, --json-schema"
        );
        assert!(!admits(&file, &claude));
        assert_eq!(
            adapter::launch(&env, &file),
            Err(DriverNotCertified { driver: "cli" })
        );
        Ok(())
    }

    #[tokio::test]
    async fn bare_mode_as_the_default_fails_the_turn_on_the_plan_login() -> TestResult {
        let root = tempfile::tempdir()?;
        let mut fake = Fake::passing();
        fake.turn = ending_with(json!({
            "type": "result",
            "subtype": "success",
            "is_error": true,
            "result": "Not logged in · Please run /login",
        }));
        let (result, claude, file, env) = probe_of(&fake, root.path()).await?;
        assert_eq!(result.outcome, CertifyOutcome::Failed);
        assert_eq!(result.failures.len(), 1, "{result:?}");
        assert_eq!(result.failures[0].check, ProbeCheck::Turn);
        assert!(
            result.failures[0].detail.contains("Not logged in"),
            "{result:?}"
        );
        assert_eq!(
            adapter::launch(&env, &file),
            Err(DriverNotCertified { driver: "cli" })
        );
        assert!(!admits(&file, &claude));
        Ok(())
    }

    #[tokio::test]
    async fn a_turn_that_names_a_key_source_fails_the_probe() -> TestResult {
        let root = tempfile::tempdir()?;
        let mut fake = Fake::passing();
        fake.turn[0]["apiKeySource"] = json!("ANTHROPIC_API_KEY");
        let (result, _, _, _) = probe_of(&fake, root.path()).await?;
        assert_eq!(result.failures.len(), 1, "{result:?}");
        assert_eq!(result.failures[0].check, ProbeCheck::Turn);
        assert!(result.failures[0].detail.contains("ANTHROPIC_API_KEY"));
        Ok(())
    }

    #[tokio::test]
    async fn a_login_other_than_the_plan_login_fails_without_a_turn() -> TestResult {
        for method in ["api_key", "none"] {
            let root = tempfile::tempdir()?;
            let mut fake = Fake::passing();
            fake.auth_method = method;
            let (result, _, _, _) = probe_of(&fake, root.path()).await?;
            assert_eq!(result.outcome, CertifyOutcome::Failed, "{method}");
            assert_eq!(
                result
                    .failures
                    .iter()
                    .map(|failure| failure.check)
                    .collect::<Vec<_>>(),
                [ProbeCheck::Login],
                "{method}: {result:?}"
            );
            assert!(
                !root.path().join("turn-args").exists(),
                "{method}: no turn ran"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_version_line_without_a_version_fails_the_probe() -> TestResult {
        let root = tempfile::tempdir()?;
        let mut fake = Fake::passing();
        fake.version = "Claude Code";
        let (result, _, _, _) = probe_of(&fake, root.path()).await?;
        assert_eq!(result.version, "");
        assert_eq!(
            result
                .failures
                .iter()
                .map(|failure| failure.check)
                .collect::<Vec<_>>(),
            [ProbeCheck::Version]
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_turn_without_a_result_line_fails_the_probe() -> TestResult {
        let root = tempfile::tempdir()?;
        let mut fake = Fake::passing();
        fake.turn.truncate(1);
        let (result, _, _, _) = probe_of(&fake, root.path()).await?;
        assert_eq!(result.failures.len(), 1, "{result:?}");
        assert_eq!(
            result.failures[0].detail,
            "the probe turn ended without a result line"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_probe_removes_the_earlier_certification() -> TestResult {
        let root = tempfile::tempdir()?;
        let (passed, claude, file, _) = probe_of(&Fake::passing(), root.path()).await?;
        assert_eq!(passed.outcome, CertifyOutcome::Passed);
        let mut fake = Fake::passing();
        fake.auth_method = "api_key";
        let (failed, _, _, _) = probe_of(&fake, root.path()).await?;
        assert_eq!(failed.outcome, CertifyOutcome::Failed);
        assert!(!admits(&file, &claude));
        let stored: Value = serde_json::from_str(&std::fs::read_to_string(&file)?)?;
        assert_eq!(stored, json!({"certified": []}));
        Ok(())
    }

    #[tokio::test]
    async fn an_updated_program_is_no_longer_admitted() -> TestResult {
        let root = tempfile::tempdir()?;
        let (_, claude, file, _) = probe_of(&Fake::passing(), root.path()).await?;
        assert!(admits(&file, &claude));
        let mut script = std::fs::read_to_string(&claude)?;
        script.push_str("# 2.1.356\n");
        std::fs::write(&claude, script)?;
        assert!(
            !admits(&file, &claude),
            "a changed length needs a new probe"
        );
        assert!(
            !admits(&file, &root.path().join("bin/other")),
            "another program is not certified"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_malformed_certifications_file_admits_nothing_and_is_replaced() -> TestResult {
        let root = tempfile::tempdir()?;
        let (claude, env) = Fake::passing().install(root.path())?;
        let file = root.path().join(FILE);
        std::fs::write(&file, r#"{"certified": [], "extra": 1}"#)?;
        assert!(!admits(&file, &claude));
        let result = certify(&claude, &env, &root.path().join("certify"), &file, stamp()).await?;
        assert_eq!(result.outcome, CertifyOutcome::Passed);
        assert!(admits(&file, &claude));
        Ok(())
    }

    #[tokio::test]
    async fn certify_of_a_missing_program_is_an_io_error() -> TestResult {
        let root = tempfile::tempdir()?;
        let missing = root.path().join("bin/claude");
        let error = certify(
            &missing,
            &HubEnv::new(),
            &root.path().join("certify"),
            &root.path().join(FILE),
            stamp(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert!(!root.path().join(FILE).exists());
        Ok(())
    }
}
