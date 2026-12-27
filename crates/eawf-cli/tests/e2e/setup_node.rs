//! `eawf setup` item `node`: the Node minimum the bundled lockfile names,
//! and the Claude worker SDK folder installed from that lockfile by a fake
//! `npm`, so no real one runs: a failed npm leaves no folder, a passing
//! one installs into a temporary folder that is renamed into place and
//! left read-only. Each test runs a copy of the binary with its own worker
//! bundle beside it.
#![cfg(unix)]

use std::error::Error;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};

use eawf_cli::setup::SETUP_FILE;
use eawf_layout::process::command;
use eawf_model::setup::{SetupAction, SetupEnvelope, SetupRecord, SetupRow, SetupStatus};
use serde_json::{Map, Value, json};
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The SDK version the bundled lockfile pins.
const VERSION: &str = "0.3.354";

/// The Agent SDK package and its per-platform packages.
const SDK: &str = "@anthropic-ai/claude-agent-sdk";
const PLATFORMS: [&str; 8] = [
    "darwin-arm64",
    "darwin-x64",
    "linux-arm64",
    "linux-arm64-musl",
    "linux-x64",
    "linux-x64-musl",
    "win32-arm64",
    "win32-x64",
];

/// A lockfile shaped as the bundled one: the SDK with one optional
/// package per platform, a development package, and Node 20 as the
/// minimum.
fn lockfile() -> TestResult<Vec<u8>> {
    let mut packages = Map::new();
    packages.insert(
        String::new(),
        json!({
            "name": "worker-claude",
            "version": "0.0.0",
            "dependencies": {SDK: VERSION},
            "devDependencies": {"typescript": "6.0.3"},
            "engines": {"node": ">=20"},
        }),
    );
    let optional: Map<String, Value> = PLATFORMS
        .iter()
        .map(|platform| (format!("{SDK}-{platform}"), json!(VERSION)))
        .collect();
    packages.insert(
        format!("node_modules/{SDK}"),
        json!({"version": VERSION, "optionalDependencies": optional}),
    );
    for name in optional.keys() {
        packages.insert(
            format!("node_modules/{name}"),
            json!({"version": VERSION, "optional": true}),
        );
    }
    packages.insert(
        "node_modules/typescript".to_owned(),
        json!({"version": "6.0.3", "dev": true}),
    );
    let lock = json!({
        "name": "worker-claude",
        "version": "0.0.0",
        "lockfileVersion": 3,
        "requires": true,
        "packages": packages,
    });
    let mut bytes = serde_json::to_vec_pretty(&lock)?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// This platform's SDK package, as the hub launches it.
fn own_platform() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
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
    format!("{SDK}-{os}-{arch}{musl}")
}

/// A copy of the binary with a worker bundle beside it, a home, a hub
/// home and a `PATH` of one folder that holds only the fake programs a
/// test puts there.
struct World {
    dir: TempDir,
    lock: Vec<u8>,
}

impl World {
    fn new() -> TestResult<Self> {
        let dir = TempDir::new()?;
        let lock = lockfile()?;
        for folder in ["home", "hub", "bin", "app/worker-claude"] {
            fs::create_dir_all(dir.path().join(folder))?;
        }
        let world = Self { dir, lock };
        fs::copy(env!("CARGO_BIN_EXE_eawf"), world.eawf())?;
        fs::write(
            world.path("app/worker-claude/package-lock.json"),
            &world.lock,
        )?;
        Ok(world)
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.dir.path().join(relative)
    }

    fn eawf(&self) -> PathBuf {
        self.path("app/eawf")
    }

    /// The shared SDK root of the test home.
    fn sdk_root(&self) -> PathBuf {
        self.path("hub/sdk/claude")
    }

    fn stub(&self, name: &str, body: &str) -> TestResult {
        let file = self.path("bin").join(name);
        fs::write(&file, format!("#!/bin/sh\nPATH=/usr/bin:/bin\n{body}"))?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    /// A `node` that prints `release` for `--version`.
    fn node(&self, release: &str) -> TestResult {
        self.stub(
            "node",
            &format!("[ \"$1\" = --version ] || exit 2\necho {release}\n"),
        )
    }

    /// Runs `eawf --json setup` with `args` and returns its output.
    fn setup(&self, args: &[&str]) -> TestResult<Output> {
        Ok(command(self.eawf())
            .args(["--json", "setup"])
            .args(args)
            .current_dir(self.path("home"))
            .env("PATH", self.path("bin"))
            .env("HOME", self.path("home"))
            .env("XDG_CONFIG_HOME", self.path("home/xdg"))
            .env("EAWF_HOME", self.path("hub"))
            .env_remove("EAWF_INSTANCE")
            .env_remove("EAWF_ROOT")
            .stdin(Stdio::null())
            .output()?)
    }

    /// The `node` row of `eawf --json setup` with `args`.
    fn row(&self, args: &[&str]) -> TestResult<SetupRow> {
        let output = self.setup(args)?;
        let document: Value = serde_json::from_slice(&output.stdout)
            .map_err(|error| format!("{error}: {output:?}"))?;
        let envelope: SetupEnvelope = serde_json::from_value(document["result"].clone())?;
        Ok(envelope
            .rows
            .into_iter()
            .find(|row| row.item == "node")
            .ok_or_else(|| format!("no node row: {document}"))?)
    }

    /// The names in the SDK root; none when it does not exist.
    fn sdk_entries(&self) -> TestResult<Vec<String>> {
        let Ok(entries) = fs::read_dir(self.sdk_root()) else {
            return Ok(Vec::new());
        };
        Ok(entries
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect::<Result<_, _>>()?)
    }
}

impl Drop for World {
    /// Gives the read-only SDK folder its write bits back, so the
    /// temporary folder can be removed.
    fn drop(&mut self) {
        fn writable(path: &Path) {
            let Ok(metadata) = fs::symlink_metadata(path) else {
                return;
            };
            if metadata.is_dir() {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
                for entry in fs::read_dir(path).into_iter().flatten().flatten() {
                    writable(&entry.path());
                }
            }
        }
        writable(&self.sdk_root());
    }
}

#[test]
fn setup_node_below_the_minimum_or_absent_is_missing_and_degraded_with_codex() -> TestResult {
    let world = World::new()?;
    world.node("v19.9.0")?;
    let row = world.row(&[])?;
    assert_eq!(row.status, SetupStatus::Missing, "{row:?}");
    assert!(
        row.detail
            .contains("v19.9.0 is below the Claude worker's minimum 20"),
        "{row:?}"
    );
    assert_eq!(row.fix.as_deref(), Some("install Node 20 or later"));
    assert_eq!((row.question, row.action), (None, SetupAction::None));

    fs::remove_file(world.path("bin/node"))?;
    let row = world.row(&[])?;
    assert_eq!(row.status, SetupStatus::Missing, "{row:?}");
    assert!(row.detail.contains("no node on PATH"), "{row:?}");

    // Codex workers can still run.
    world.stub("codex", "exit 0\n")?;
    assert_eq!(world.row(&[])?.status, SetupStatus::Degraded);

    // At the minimum the SDK folder is what is missing.
    fs::remove_file(world.path("bin/codex"))?;
    world.node("v20.0.0")?;
    let row = world.row(&[])?;
    assert_eq!(
        (row.status, row.action),
        (SetupStatus::Missing, SetupAction::Planned),
        "{row:?}"
    );
    assert_eq!(row.fix.as_deref(), Some("eawf setup --answer node=install"));
    let question = row.question.ok_or("no question")?;
    assert!(question.text.contains(VERSION), "{question:?}");
    let install = &question.options[0];
    assert_eq!(
        (install.id.as_str(), install.recommended),
        ("install", true)
    );
    assert!(
        install.label.contains("npm ci --ignore-scripts"),
        "{install:?}"
    );
    assert!(world.sdk_entries()?.is_empty());
    Ok(())
}

#[test]
fn setup_node_failing_npm_fails_the_action_with_its_error_and_leaves_no_sdk_folder() -> TestResult {
    let world = World::new()?;
    world.node("v22.22.1")?;
    world.stub(
        "npm",
        "echo 'npm error code ENOTFOUND: registry.npmjs.org unreachable' >&2\nexit 1\n",
    )?;

    let row = world.row(&["--answer", "node=install"])?;
    assert_eq!(
        (row.status, row.action),
        (SetupStatus::Missing, SetupAction::Failed),
        "{row:?}"
    );
    assert!(
        row.detail
            .contains("npm error code ENOTFOUND: registry.npmjs.org unreachable"),
        "{row:?}"
    );
    assert_eq!(world.sdk_entries()?, Vec::<String>::new());
    assert!(!world.path("hub").join(SETUP_FILE).exists());
    Ok(())
}

#[test]
fn setup_node_passing_npm_installs_through_a_temporary_folder_renamed_read_only() -> TestResult {
    let world = World::new()?;
    world.node("v22.22.1")?;
    let log = world.path("npm.log");
    let seen = world.path("seen-lock.json");
    let manifest = world.path("seen-package.json");
    let own = own_platform();
    world.stub(
        "npm",
        &format!(
            "[ -f package.json ] || {{ echo 'npm error code EUSAGE' >&2; exit 1; }}\ncp package.json '{manifest}'\necho \"$(pwd) $*\" >> '{log}'\ncp package-lock.json '{seen}'\nmkdir -p node_modules/{SDK} node_modules/{own}\necho '{{}}' > node_modules/{SDK}/package.json\necho claude > node_modules/{own}/claude\nln -s ../{SDK} node_modules/link\n",
            manifest = manifest.display(),
            log = log.display(),
            seen = seen.display(),
        ),
    )?;

    let row = world.row(&["--answer", "node=install"])?;
    assert_eq!(
        (row.status, row.action),
        (SetupStatus::Ok, SetupAction::Fixed),
        "{row:?}"
    );
    let folder = world.sdk_root().join(VERSION);
    assert!(
        row.detail.contains(&folder.display().to_string()),
        "{row:?}"
    );

    // npm ran once, in a temporary folder beside the SDK folder that is
    // gone now.
    let calls = fs::read_to_string(&log)?;
    let calls: Vec<&str> = calls.lines().collect();
    let [call] = calls.as_slice() else {
        return Err(format!("npm calls: {calls:?}").into());
    };
    let (cwd, args) = call.split_once(' ').ok_or("no npm arguments")?;
    assert_eq!(args, "ci --ignore-scripts --omit=dev");
    // A current npm refuses a folder without the package it installs.
    let manifest: Value = serde_json::from_slice(&fs::read(&manifest)?)?;
    let bundled: Value = serde_json::from_slice(&world.lock)?;
    assert_eq!(manifest, bundled["packages"][""]);
    let cwd = Path::new(cwd);
    assert_eq!(
        cwd.parent().map(Path::to_path_buf),
        Some(fs::canonicalize(world.sdk_root())?)
    );
    assert_ne!(cwd, fs::canonicalize(&folder)?);
    assert!(!cwd.exists(), "{}", cwd.display());
    assert_eq!(world.sdk_entries()?, [VERSION]);

    // npm saw this platform's SDK package alone; the folder keeps the
    // bundled lockfile byte for byte.
    let seen: Value = serde_json::from_slice(&fs::read(&seen)?)?;
    let platforms: Vec<&String> = seen["packages"]
        .as_object()
        .ok_or("no packages")?
        .keys()
        .filter(|key| key.contains(&format!("{SDK}-")))
        .collect();
    assert_eq!(platforms, [&format!("node_modules/{own}")]);
    // A current npm refuses a lockfile whose SDK names a package it lacks.
    let named = &seen["packages"][format!("node_modules/{SDK}")]["optionalDependencies"];
    assert_eq!(named, &json!({own.as_str(): VERSION}));
    assert_eq!(fs::read(folder.join("package-lock.json"))?, world.lock);

    // Read-only, folders and files alike.
    for path in [
        folder.clone(),
        folder.join("package-lock.json"),
        folder.join("node_modules").join(SDK),
        folder.join("node_modules").join(SDK).join("package.json"),
        folder.join("node_modules").join(&own).join("claude"),
    ] {
        assert!(
            fs::metadata(&path)?.permissions().readonly(),
            "{}",
            path.display()
        );
    }
    let record: SetupRecord =
        serde_json::from_slice(&fs::read(world.path("hub").join(SETUP_FILE))?)?;
    assert!(
        record
            .written
            .iter()
            .any(|row| row.item == "node" && row.path == folder),
        "{record:?}"
    );

    // Installed, the item asks nothing and npm does not run again.
    let row = world.row(&["--answer", "node=install"])?;
    assert_eq!(
        (row.status, row.action, row.question),
        (SetupStatus::Ok, SetupAction::None, None)
    );
    assert_eq!(fs::read_to_string(&log)?.lines().count(), 1);
    Ok(())
}

#[test]
fn setup_node_without_a_worker_bundle_names_the_reinstall() -> TestResult {
    let world = World::new()?;
    world.node("v22.22.1")?;
    fs::remove_file(world.path("app/worker-claude/package-lock.json"))?;
    let row = world.row(&["--answer", "node=install"])?;
    assert_eq!(
        (row.status, row.action, row.question.is_none()),
        (SetupStatus::Missing, SetupAction::None, true),
        "{row:?}"
    );
    assert_eq!(row.fix.as_deref(), Some("reinstall eawf"));
    assert!(world.sdk_entries()?.is_empty());
    Ok(())
}

#[test]
fn setup_node_version_that_hangs_gives_a_missing_row_within_the_time_limit() -> TestResult {
    let world = World::new()?;
    world.stub("node", "exec sleep 40\n")?;
    let started = Instant::now();
    let row = world.row(&[])?;
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "took {:?}",
        started.elapsed()
    );
    assert_eq!(row.status, SetupStatus::Missing, "{row:?}");
    assert!(
        row.detail.contains("--version did not answer within 5 s"),
        "{row:?}"
    );
    assert_eq!(row.fix.as_deref(), Some("install Node 20 or later"));
    Ok(())
}
