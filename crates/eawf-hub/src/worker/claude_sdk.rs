//! The Claude worker driven through the Agent SDK.
//!
//! The worker is one bundled Node.js file shipped beside the hub with the
//! lockfile it was built against. It loads the Agent SDK from the SDK
//! folder `eawf setup` installed for that lockfile, which the hub names on
//! its command line: the jail lets no `EAWF_*` variable but `EAWF_RUN`
//! through, so no variable can carry the folder. The rest of the session
//! reaches it as the Run contract, the first line of its standard input.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use eawf_config::model::AtLeastOne;
use eawf_jail::Backend;
use eawf_jail::env::HubEnv;
use eawf_jail::provider::{ClaudeOptions, claude_settings};
use eawf_layout::User;
use serde::Serialize;
use serde_json::Value;

use crate::route::Launch;
use crate::worker::cli::argv::{TurnKind, turn_limit};
use crate::worker::guard::READING_TOOLS;
use crate::worker::report_schema;
use crate::worker::sdk_folder::{self, SdkMissing};
use crate::worker::supervise::WorkerProgram;

/// The folder beside the hub's executable that holds the worker bundle.
const BUNDLE_DIR: &str = "worker-claude";

/// The worker bundle's entry file, in the bundle folder.
const ENTRY: &str = "worker-claude.mjs";

/// The Node.js program's name.
const NODE: &str = "node";

/// The folder of the SDK's per-platform packages, in an SDK folder.
const PLATFORM_PACKAGES: [&str; 2] = ["node_modules", "@anthropic-ai"];

/// Where a Claude worker is installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Install {
    /// The folder shipped beside the hub that holds the worker bundle and
    /// the lockfile it was built against; `None` when the hub cannot name
    /// its own executable.
    pub bundle: Option<PathBuf>,
    /// The shared folder holding one SDK folder per SDK version.
    pub sdk_root: PathBuf,
    /// The Node.js program: the first `node` on the hub's `PATH` with its
    /// links resolved, or the bare name for the jail's `PATH` to find.
    pub node: PathBuf,
}

impl Install {
    /// The install of the operator `user` whose hub runs with the
    /// environment `env`: the bundle in `worker-claude/` beside the
    /// running executable, the user's shared SDK root and the `node` of
    /// `env`'s `PATH`.
    #[must_use]
    pub fn new(user: &User, env: &HubEnv) -> Self {
        let bundle = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|folder| folder.join(BUNDLE_DIR)));
        Self {
            bundle,
            sdk_root: user.claude_sdk_root(),
            node: node_on_path(env),
        }
    }
}

/// The parts of a Claude worker's Run contract its launch decides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contract {
    model: String,
    effort: String,
    max_turns: Option<AtLeastOne>,
    claude_executable: PathBuf,
}

impl Contract {
    /// Returns the Run contract line, newline included, of the session
    /// that works in `cwd` under the provider session id `session_id`, for
    /// the turn `turn`. A session that starts new opens with `prompt`, the
    /// Task packet, and one that goes on with `resume_prompt`, which every
    /// turn but a fresh one has. The line carries both, as only the worker
    /// finds out whether the session is there to resume. Its `jail`
    /// field is the jail's Claude options for this host, and no system prompt
    /// is appended yet. Its `turn` field tells the worker whether to start
    /// that session or to resume it.
    ///
    /// Its `tools` field names every tool the session has: the reading tools
    /// when the Run is a `reviewer`, none for a salvage turn, and `null`,
    /// which leaves Claude Code's own list and the Run's eawf tools, for a
    /// worker. Its `max_turns` field is the route's turn limit by the count
    /// [`turn_limit`] describes, `null` without one.
    ///
    /// # Errors
    ///
    /// Returns the serialization error when `cwd` or the `claude` path is
    /// not UTF-8, which JSON cannot carry.
    pub fn line(
        &self,
        prompt: &str,
        resume_prompt: Option<&str>,
        cwd: &Path,
        session_id: &str,
        turn: TurnKind,
        reviewer: bool,
    ) -> Result<Vec<u8>, serde_json::Error> {
        let tools: Option<&[&str]> = match (turn, reviewer) {
            (TurnKind::Salvage, _) => Some(&[]),
            (TurnKind::Fresh | TurnKind::Resumed, true) => Some(&READING_TOOLS),
            (TurnKind::Fresh | TurnKind::Resumed, false) => None,
        };
        let mut line = serde_json::to_vec(&RunContract {
            prompt,
            resume_prompt,
            cwd,
            session_id,
            turn,
            model: &self.model,
            effort: &self.effort,
            tools,
            max_turns: turn_limit(self.max_turns, turn),
            system_prompt_append: "",
            output_schema: report_schema::claude(),
            claude_executable: &self.claude_executable,
            jail: claude_settings(Backend::for_host()).options,
        })?;
        line.push(b'\n');
        Ok(line)
    }
}

/// The Run contract as the worker reads it, every field required.
#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct RunContract<'a> {
    prompt: &'a str,
    resume_prompt: Option<&'a str>,
    cwd: &'a Path,
    session_id: &'a str,
    turn: TurnKind,
    model: &'a str,
    effort: &'a str,
    tools: Option<&'a [&'a str]>,
    max_turns: Option<i64>,
    system_prompt_append: &'a str,
    output_schema: Value,
    claude_executable: &'a Path,
    jail: ClaudeOptions,
}

/// Returns the program that runs a Claude worker of the route `route` on
/// the Agent SDK from `install`: `node <bundle>/worker-claude.mjs
/// --sdk-dir <SDK folder>`, with the `node` folder, the bundle and the SDK
/// folder visible read-only in the jail, and the Run contract of the
/// route's model, effort and turn limit.
///
/// # Errors
///
/// Returns [`SdkMissing`] when the bundle, the SDK folder of its lockfile
/// or the folder's `claude` for this platform is missing, or the folder's
/// lockfile differs from the bundled one; the route then falls back, as
/// no process started.
pub fn launch(install: &Install, route: &Launch) -> Result<WorkerProgram, SdkMissing> {
    let bundle = install
        .bundle
        .as_deref()
        .ok_or_else(|| SdkMissing::Bundle {
            bundle: PathBuf::from(BUNDLE_DIR),
        })?;
    let folder = sdk_folder::find(bundle, &install.sdk_root)?;
    let claude_executable = claude_executable(&folder.path).ok_or_else(|| SdkMissing::Folder {
        version: folder.version.clone(),
    })?;
    let mut folders: Vec<PathBuf> = install
        .node
        .parent()
        .filter(|_| install.node.is_absolute())
        .map(Path::to_path_buf)
        .into_iter()
        .collect();
    folders.extend([bundle.to_path_buf(), folder.path.clone()]);
    Ok(WorkerProgram {
        program: install.node.clone().into_os_string(),
        args: vec![
            bundle.join(ENTRY).into_os_string(),
            OsString::from("--sdk-dir"),
            folder.path.into_os_string(),
        ],
        folders,
        contract: Some(Contract {
            model: route.model.clone(),
            effort: route.effort.clone(),
            max_turns: route.max_turns,
            claude_executable,
        }),
    })
}

/// Returns the `claude` program the SDK folder `folder` holds for this
/// platform, in the per-platform package the Agent SDK itself would pick:
/// on Linux the C library variant of this build first, then the other.
fn claude_executable(folder: &Path) -> Option<PathBuf> {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    let variants: &[&str] = match (os, cfg!(target_env = "musl")) {
        ("linux", false) => &["", "-musl"],
        ("linux", true) => &["-musl", ""],
        _ => &[""],
    };
    let packages = PLATFORM_PACKAGES
        .iter()
        .fold(folder.to_path_buf(), |path, part| path.join(part));
    let program = format!("claude{}", std::env::consts::EXE_SUFFIX);
    variants
        .iter()
        .map(|variant| {
            packages
                .join(format!("claude-agent-sdk-{os}-{arch}{variant}"))
                .join(&program)
        })
        .find(|path| path.is_file())
}

/// Returns the first `node` program on the `PATH` of `env`, with its links
/// resolved, so the folder the jail must show is the one that holds the
/// program; the bare name when no absolute `PATH` folder holds one.
fn node_on_path(env: &HubEnv) -> PathBuf {
    let program = format!("{NODE}{}", std::env::consts::EXE_SUFFIX);
    env.get(OsStr::new("PATH"))
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|folder| folder.is_absolute())
        .map(|folder| folder.join(&program))
        .find(|path| path.is_file())
        .and_then(|path| std::fs::canonicalize(path).ok())
        .unwrap_or_else(|| PathBuf::from(NODE))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::error::Error;
    use std::ffi::OsString;
    use std::fs;
    use std::path::{Path, PathBuf};

    use eawf_config::model::AtLeastOne;
    use eawf_jail::Backend;
    use eawf_jail::env::HubEnv;
    use eawf_jail::provider::claude_settings;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    #[cfg(unix)]
    use super::node_on_path;
    use super::{Install, launch};
    use crate::route::Launch;
    use crate::worker::cli::argv::TurnKind;
    use crate::worker::sdk_folder::{LOCKFILE, SdkMissing};

    type TestResult = Result<(), Box<dyn Error>>;

    /// The SDK version every fake install pins.
    pub(crate) const VERSION: &str = "0.3.354";

    /// The fields of the Run contract the worker accepts, and no other.
    const CONTRACT_FIELDS: [&str; 13] = [
        "claude_executable",
        "cwd",
        "effort",
        "jail",
        "max_turns",
        "model",
        "output_schema",
        "prompt",
        "resume_prompt",
        "session_id",
        "system_prompt_append",
        "tools",
        "turn",
    ];

    /// A worker bundle that writes its arguments, environment and Run
    /// contract to `launch.json` in the contract's `cwd`, then exits 0
    /// with no report.
    const RECORDING_ENTRY: &str = r#"import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { createInterface } from "node:readline";

for await (const line of createInterface({ input: process.stdin })) {
  const contract = JSON.parse(line);
  writeFileSync(
    join(contract.cwd, "launch.json"),
    JSON.stringify({ args: process.argv.slice(1), env: process.env, contract }),
  );
  // The hub keeps standard input open, which would keep Node running.
  process.exit(0);
}
"#;

    /// A worker bundle with its lockfile, an SDK root and, when asked, the
    /// SDK folder installed from that lockfile with this platform's
    /// `claude`, all under one temporary folder.
    pub(crate) struct FakeInstall {
        _dir: TempDir,
        /// The install the hub launches from.
        pub install: Install,
        /// The bundled lockfile.
        pub lock: Vec<u8>,
    }

    impl FakeInstall {
        /// A bundle whose entry is the recording worker, with the SDK
        /// folder installed when `installed`.
        pub(crate) fn new(installed: bool) -> Result<Self, Box<dyn Error>> {
            let dir = tempfile::tempdir()?;
            let base = fs::canonicalize(dir.path())?;
            let bundle = base.join("worker-claude");
            let sdk_root = base.join("sdk").join("claude");
            fs::create_dir_all(&bundle)?;
            fs::create_dir_all(&sdk_root)?;
            let lock = serde_json::to_vec_pretty(&json!({
                "name": "worker-claude",
                "lockfileVersion": 3,
                "packages": {
                    "node_modules/@anthropic-ai/claude-agent-sdk": {"version": VERSION},
                },
            }))?;
            fs::write(bundle.join(LOCKFILE), &lock)?;
            fs::write(bundle.join("worker-claude.mjs"), RECORDING_ENTRY)?;
            let fake = Self {
                _dir: dir,
                install: Install {
                    bundle: Some(bundle),
                    sdk_root,
                    node: PathBuf::from("node"),
                },
                lock,
            };
            if installed {
                fake.install_folder(&fake.lock)?;
                fs::create_dir_all(fake.claude().parent().ok_or("no parent")?)?;
                fs::write(fake.claude(), "")?;
            }
            Ok(fake)
        }

        /// The bundle folder.
        pub(crate) fn bundle(&self) -> &Path {
            self.install.bundle.as_deref().unwrap_or(Path::new(""))
        }

        /// The SDK folder of [`VERSION`].
        pub(crate) fn folder(&self) -> PathBuf {
            self.install.sdk_root.join(VERSION)
        }

        /// Writes the SDK folder of [`VERSION`] with the lockfile `lock`.
        pub(crate) fn install_folder(&self, lock: &[u8]) -> Result<(), Box<dyn Error>> {
            fs::create_dir_all(self.folder())?;
            fs::write(self.folder().join(LOCKFILE), lock)?;
            Ok(())
        }

        /// The `claude` the SDK folder holds for this platform.
        fn claude(&self) -> PathBuf {
            let os = match std::env::consts::OS {
                "macos" => "darwin",
                "windows" => "win32",
                other => other,
            };
            let arch = match std::env::consts::ARCH {
                "x86_64" => "x64",
                "aarch64" => "arm64",
                other => other,
            };
            let musl = if cfg!(target_env = "musl") {
                "-musl"
            } else {
                ""
            };
            self.folder()
                .join("node_modules")
                .join("@anthropic-ai")
                .join(format!("claude-agent-sdk-{os}-{arch}{musl}"))
                .join(format!("claude{}", std::env::consts::EXE_SUFFIX))
        }
    }

    fn route() -> Launch {
        Launch {
            provider: eawf_config::model::Provider::Claude,
            model: "claude-opus-5-5".to_owned(),
            effort_requested: "high".to_owned(),
            effort: "high".to_owned(),
            max_turns: None,
            fallback: None,
        }
    }

    #[test]
    fn claude_sdk_launch_vector_is_node_the_bundle_entry_and_the_sdk_folder() -> TestResult {
        let fake = FakeInstall::new(true)?;

        let program = launch(&fake.install, &route())?;

        assert_eq!(program.program, OsString::from("node"));
        assert_eq!(
            program.args,
            [
                fake.bundle().join("worker-claude.mjs").into_os_string(),
                OsString::from("--sdk-dir"),
                fake.folder().into_os_string(),
            ]
        );
        assert_eq!(
            program.folders,
            [fake.bundle().to_path_buf(), fake.folder()]
        );
        Ok(())
    }

    #[test]
    fn claude_sdk_launch_shows_the_folder_of_an_absolute_node() -> TestResult {
        let mut fake = FakeInstall::new(true)?;
        // A temporary folder is absolute on every platform; `/opt` is not
        // on Windows.
        let node_bin = fake
            .bundle()
            .parent()
            .ok_or("the bundle has no parent")?
            .join("node")
            .join("bin");
        fake.install.node = node_bin.join("node");

        let program = launch(&fake.install, &route())?;

        assert_eq!(program.program, fake.install.node.as_os_str());
        assert_eq!(
            program.folders,
            [node_bin, fake.bundle().to_path_buf(), fake.folder()]
        );
        Ok(())
    }

    #[test]
    fn claude_sdk_contract_carries_the_jail_fragment_and_every_worker_field() -> TestResult {
        let fake = FakeInstall::new(true)?;
        let program = launch(&fake.install, &route())?;
        let contract = program.contract.ok_or("the launch carries no contract")?;

        let line = contract.line(
            "Do the work",
            None,
            Path::new("/w/abc-0001"),
            "session-1",
            TurnKind::Fresh,
            false,
        )?;

        assert_eq!(line.last(), Some(&b'\n'));
        let value: Value = serde_json::from_slice(&line)?;
        let mut fields: Vec<&str> = value
            .as_object()
            .ok_or("not an object")?
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort_unstable();
        assert_eq!(fields, CONTRACT_FIELDS);
        assert_eq!(
            value["jail"],
            serde_json::to_value(claude_settings(Backend::for_host()).options)?
        );
        assert_eq!(
            value["jail"],
            json!({"sandbox": {"enabled": false}, "settingSources": [], "strictMcpConfig": true})
        );
        assert_eq!(value["prompt"], "Do the work");
        assert_eq!(value["resume_prompt"], Value::Null);
        assert_eq!(value["cwd"], "/w/abc-0001");
        assert_eq!(value["session_id"], "session-1");
        assert_eq!(value["model"], "claude-opus-5-5");
        assert_eq!(value["effort"], "high");
        assert_eq!(value["system_prompt_append"], "");
        assert_eq!(value["claude_executable"], json!(fake.claude()));
        assert!(value["output_schema"].is_object());
        assert_eq!(value["tools"], Value::Null, "a worker keeps every tool");
        assert_eq!(value["max_turns"], Value::Null, "no limit is set");
        Ok(())
    }

    #[test]
    fn reviewer_tools_of_the_sdk_contract_only_read() -> TestResult {
        let fake = FakeInstall::new(true)?;
        let program = launch(&fake.install, &route())?;
        let contract = program.contract.ok_or("the launch carries no contract")?;
        let reading = json!(["Glob", "Grep", "Read"]);
        for (turn, word, reviewer, tools) in [
            (TurnKind::Fresh, "fresh", true, reading),
            (TurnKind::Fresh, "fresh", false, Value::Null),
            (TurnKind::Resumed, "resumed", false, Value::Null),
            (TurnKind::Salvage, "salvage", false, json!([])),
        ] {
            let line = contract.line("p", None, Path::new("/w"), "s", turn, reviewer)?;
            let value: Value = serde_json::from_slice(&line)?;
            assert_eq!(value["tools"], tools, "{turn:?} {reviewer}");
            assert_eq!(value["turn"], word, "{turn:?} {reviewer}");
        }
        Ok(())
    }

    #[test]
    fn turn_limit_of_the_route_is_in_the_sdk_contract() -> TestResult {
        let fake = FakeInstall::new(true)?;
        for (limit, turn, passed) in [
            (None, TurnKind::Fresh, None),
            (Some(1), TurnKind::Fresh, Some(2)),
            (Some(2), TurnKind::Fresh, Some(2)),
            (Some(40), TurnKind::Fresh, Some(40)),
            (Some(40), TurnKind::Resumed, Some(40)),
            (Some(40), TurnKind::Salvage, Some(2)),
            (None, TurnKind::Salvage, Some(2)),
        ] {
            let route = Launch {
                max_turns: limit.map(AtLeastOne::try_from).transpose()?,
                ..route()
            };
            let program = launch(&fake.install, &route)?;
            let contract = program.contract.ok_or("the launch carries no contract")?;
            let line = contract.line("p", None, Path::new("/w"), "s", turn, false)?;
            let value: Value = serde_json::from_slice(&line)?;
            assert_eq!(value["max_turns"], json!(passed), "{limit:?} {turn:?}");
        }
        Ok(())
    }

    #[test]
    fn contract_line_carries_the_agent_report_schema() -> TestResult {
        let fake = FakeInstall::new(true)?;
        let program = launch(&fake.install, &route())?;
        let contract = program.contract.ok_or("the launch carries no contract")?;

        let line = contract.line(
            "Do the work",
            None,
            Path::new("/w/abc-0001"),
            "session-1",
            TurnKind::Fresh,
            false,
        )?;

        let value: Value = serde_json::from_slice(&line)?;
        assert_eq!(
            value["output_schema"],
            crate::worker::report_schema::claude()
        );
        Ok(())
    }

    #[test]
    fn claude_sdk_folder_without_this_platforms_claude_refuses() -> TestResult {
        let fake = FakeInstall::new(false)?;
        fake.install_folder(&fake.lock)?;

        assert_eq!(
            launch(&fake.install, &route()),
            Err(SdkMissing::Folder {
                version: VERSION.to_owned()
            })
        );
        Ok(())
    }

    #[test]
    fn claude_sdk_without_a_known_bundle_refuses() -> TestResult {
        let mut fake = FakeInstall::new(true)?;
        fake.install.bundle = None;

        assert!(matches!(
            launch(&fake.install, &route()),
            Err(SdkMissing::Bundle { .. })
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn claude_sdk_node_is_the_first_on_path_with_its_links_resolved() -> TestResult {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let dir = tempfile::tempdir()?;
        let base = fs::canonicalize(dir.path())?;
        let (empty, links, real) = (base.join("empty"), base.join("links"), base.join("real"));
        for folder in [&empty, &links, &real] {
            fs::create_dir_all(folder)?;
        }
        fs::write(real.join("node"), "")?;
        fs::set_permissions(real.join("node"), fs::Permissions::from_mode(0o755))?;
        symlink(real.join("node"), links.join("node"))?;
        let path = std::env::join_paths([Path::new("relative"), &empty, &links, &real])?;
        let env: HubEnv = [(OsString::from("PATH"), path)].into_iter().collect();

        assert_eq!(node_on_path(&env), real.join("node"));
        assert_eq!(node_on_path(&HubEnv::new()), PathBuf::from("node"));
        let only_empty: HubEnv = [(OsString::from("PATH"), empty.into_os_string())]
            .into_iter()
            .collect();
        assert_eq!(node_on_path(&only_empty), PathBuf::from("node"));
        Ok(())
    }

    #[test]
    fn claude_sdk_install_takes_the_users_shared_sdk_root() -> TestResult {
        let user = eawf_layout::User {
            system: eawf_layout::System::host(),
            env: [("EAWF_HOME", "/t/home")].into_iter().collect(),
            home: PathBuf::from("/h/ada"),
        };

        let install = Install::new(&user, &HubEnv::new());

        assert_eq!(install.sdk_root, user.claude_sdk_root());
        assert_eq!(install.node, PathBuf::from("node"));
        let bundle = install.bundle.ok_or("the test binary has a path")?;
        assert!(bundle.ends_with("worker-claude"), "{}", bundle.display());
        Ok(())
    }

    /// What the worker sees when the hub launches it.
    // The supervisor's fixture launches with the jail off, which runs on
    // Linux only.
    #[cfg(target_os = "linux")]
    mod launched {
        use std::collections::BTreeSet;
        use std::error::Error;
        use std::ffi::OsString;
        use std::fs;

        use eawf_jail::Backend;
        use eawf_jail::env::HubEnv;
        use eawf_jail::provider::claude_settings;
        use serde_json::{Value, json};

        use super::FakeInstall;
        use crate::worker::supervise::Launcher;
        use crate::worker::supervise::tests::{Fixture, SUBSCRIPTION, repo_at};

        type TestResult = Result<(), Box<dyn Error>>;

        /// The variables the jail sets for a Claude Run on a subscription
        /// login, plus `LANG`, the one variable of the hub's below that it
        /// passes.
        const RUN_ENV: [&str; 17] = [
            "ALL_PROXY",
            "CARGO_HOME",
            "CLAUDE_CODE_DISABLE_AUTO_MEMORY",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CONFIG_DIR",
            "EAWF_RUN",
            "GIT_CONFIG_GLOBAL",
            "GIT_TERMINAL_PROMPT",
            "HOME",
            "HTTPS_PROXY",
            "HTTP_PROXY",
            "LANG",
            "NO_PROXY",
            "PATH",
            "TMPDIR",
            "UV_CACHE_DIR",
            "npm_config_cache",
        ];

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn claude_sdk_worker_gets_the_vector_the_jail_environment_and_the_contract()
        -> TestResult {
            let fake = FakeInstall::new(true)?;
            let install = fake.install.clone();
            let hub_env: HubEnv = [
                ("LANG", "C.UTF-8"),
                ("GH_TOKEN", "a-token"),
                ("EAWF_HOME", "/elsewhere"),
                ("EAWF_DEBUG", "1"),
                ("OPENAI_API_KEY", "a-key"),
                ("PATH", "/usr/bin"),
            ]
            .into_iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .collect();
            let fixture = Fixture::with(Launcher::Drivers, SUBSCRIPTION, move |workers| {
                workers.claude_sdk = install;
                workers.env = hub_env;
            })
            .await?;

            let run = fixture.run().await?;
            fixture.ended(&run).await?;

            let tree = repo_at(&fixture.main).worktree("abc-0001");
            let seen: Value = serde_json::from_slice(&fs::read(tree.join("launch.json"))?)?;
            assert_eq!(
                seen["args"],
                json!([
                    fake.bundle().join("worker-claude.mjs"),
                    "--sdk-dir",
                    fake.folder()
                ])
            );
            let names: BTreeSet<&str> = seen["env"]
                .as_object()
                .ok_or("no environment")?
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(names, RUN_ENV.into_iter().collect(), "{}", seen["env"]);
            assert_eq!(seen["env"]["EAWF_RUN"], json!(run));
            let contract = &seen["contract"];
            assert_eq!(
                contract["jail"],
                serde_json::to_value(claude_settings(Backend::for_host()).options)?
            );
            assert_eq!(contract["cwd"], json!(tree));
            assert_eq!(contract["prompt"], "Do the work\n\nThe work.");
            let opened = fixture.of("run.open", &run)?;
            assert_eq!(
                contract["session_id"], opened[0]["session_ref"],
                "{opened:?}"
            );
            Ok(())
        }
    }
}
