//! Item `node`: the Node runtime of the Claude worker and the worker's
//! Agent SDK folder, installed from the lockfile bundled beside this
//! binary. This is the only place eawf runs npm; the hub only reads the
//! folder.
//!
//! The install runs `npm ci --ignore-scripts --omit=dev` in a temporary
//! folder beside the SDK folder, renames it to `<sdk root>/<sdk version>`
//! and then makes it read-only, so a failed npm leaves no SDK folder. The
//! lockfile lists one Agent SDK package per platform as optional, and
//! records no C library for the Linux ones, so even an npm that honours
//! `libc` would install both Linux variants, each over 300 MB. npm is
//! therefore handed the bundled lockfile without the other platforms'
//! packages, and the bundled lockfile is put back after it, as the hub
//! accepts a folder only when its lockfile is the bundled one byte for
//! byte.

use std::fs;
use std::io::{self, Read as _};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use eawf_layout::process::command;
use eawf_model::setup::{SetupOption, SetupQuestion, SetupStatus};
use serde_json::Value;

use super::{Check, Context, Fix, Item, Outcome};

/// The folder beside this binary that holds the Claude worker bundle.
const BUNDLE_DIR: &str = "worker-claude";

/// The lockfile's name, in the worker bundle and in every SDK folder.
const LOCKFILE: &str = "package-lock.json";

/// The package description npm wants beside the lockfile.
const MANIFEST: &str = "package.json";

/// The Agent SDK package, whose version names the SDK folder and whose
/// optional dependencies are its per-platform packages.
const SDK_PACKAGE: &str = "@anthropic-ai/claude-agent-sdk";

/// The programs the item looks for on `PATH`.
const NODE: &str = "node";
const NPM: &str = if cfg!(windows) { "npm.cmd" } else { "npm" };
const CODEX: &str = "codex";

/// The npm command line that installs the SDK folder: from the lockfile
/// alone, with no package script run and no development package.
const NPM_ARGS: [&str; 3] = ["ci", "--ignore-scripts", "--omit=dev"];

/// How long a status command of a program the setup items look for may
/// take, and how often it is polled meanwhile.
pub(super) const PROBE_WAIT: Duration = Duration::from_secs(5);
const PROBE_POLL: Duration = Duration::from_millis(10);

/// The option that installs the SDK folder, and the one that leaves it.
const INSTALL: &str = "install";
const SKIP: &str = "skip";

/// Returns the item.
pub(super) const fn item() -> Option<Item> {
    Some(Item {
        id: "node",
        check,
        fix: Some(Fix {
            options: &[INSTALL, SKIP],
            apply,
        }),
    })
}

/// A release number, compared part by part.
type Release = (u64, u64, u64);

/// The bundled lockfile and what it pins.
struct Bundle {
    /// The lockfile as shipped.
    bytes: Vec<u8>,
    /// The lockfile parsed.
    lock: Value,
    /// The Agent SDK version, one plain path component.
    version: String,
    /// The lowest Node release the worker runs on, as written after `>=`.
    node_min: String,
}

/// Ok when Node runs at or above the worker's minimum and the SDK folder
/// of the bundled lockfile holds that lockfile. Otherwise the Claude
/// worker cannot run: the row is missing, or degraded when Codex can still
/// run. A missing SDK folder asks to install it.
fn check(context: &Context) -> Check {
    let short = if context.first_on_path(CODEX).is_some() {
        SetupStatus::Degraded
    } else {
        SetupStatus::Missing
    };
    let report = |detail: String, fix: &str| Check {
        status: short,
        detail,
        fix: Some(fix.to_owned()),
        question: None,
    };
    let bundle = match bundle(context) {
        Ok(bundle) => bundle,
        Err(detail) => return report(detail, "reinstall eawf"),
    };
    let min = &bundle.node_min;
    let install_node = format!("install Node {min} or later");
    let node = match node(context) {
        Ok(node) => node,
        Err(detail) => return report(detail, &install_node),
    };
    if release(&node)
        .zip(release(min))
        .is_none_or(|(at, min)| at < min)
    {
        return report(
            format!("Node {node} is below the Claude worker's minimum {min}"),
            &install_node,
        );
    }
    let folder = context.user.claude_sdk_root().join(&bundle.version);
    let installed = fs::read(folder.join(LOCKFILE)).ok();
    if installed.as_deref() == Some(bundle.bytes.as_slice()) {
        return Check {
            status: SetupStatus::Ok,
            detail: format!(
                "Node {node}; Claude worker SDK {} in {}",
                bundle.version,
                folder.display()
            ),
            fix: None,
            question: None,
        };
    }
    let found = if installed.is_some() {
        "holds another lockfile"
    } else {
        "is not installed"
    };
    let option = |id: &str, label: String, recommended| SetupOption {
        id: id.to_owned(),
        label,
        recommended,
    };
    Check {
        status: short,
        detail: format!(
            "Node {node}; the Claude worker SDK {} in {} {found}",
            bundle.version,
            folder.display()
        ),
        fix: Some(format!("eawf setup --answer node={INSTALL}")),
        question: Some(SetupQuestion {
            id: "node".to_owned(),
            text: format!(
                "Install the Claude worker SDK {} from the bundled lockfile?",
                bundle.version
            ),
            options: vec![
                option(
                    INSTALL,
                    format!("run npm {} into {}", NPM_ARGS.join(" "), folder.display()),
                    true,
                ),
                option(SKIP, "install nothing".to_owned(), false),
            ],
        }),
    }
}

/// Installs the SDK folder of the bundled lockfile: npm runs in a
/// temporary folder beside it, which is renamed into place and then made
/// read-only. A failed npm leaves no folder behind.
fn apply(context: &Context, option: &str) -> Result<Outcome, String> {
    if option == SKIP {
        return Ok(Outcome::Declined);
    }
    let bundle = bundle(context)?;
    let npm = context
        .path_dirs()
        .into_iter()
        .map(|dir| dir.join(NPM))
        .find(|file| file.is_file())
        .ok_or_else(|| format!("no {NPM} on PATH; install Node with npm, then run again"))?;
    let lock = platform_lock(&bundle)?;
    let root = context.user.claude_sdk_root();
    let folder = root.join(&bundle.version);
    if fs::symlink_metadata(&folder).is_ok() {
        // Setup made the folder read-only, so removing it fails until it is
        // writable again.
        return Err(format!(
            "{} exists and holds another lockfile; make it writable with {}, remove it, then run eawf setup --answer node={INSTALL}",
            folder.display(),
            writable_command(&folder)
        ));
    }
    let partial = root.join(format!(".{}.partial", bundle.version));
    // A partial folder is left only by an install that was cut off; it is
    // never read-only, so it can be removed.
    if fs::symlink_metadata(&partial).is_ok() {
        fs::remove_dir_all(&partial)
            .map_err(|error| format!("cannot remove {}: {error}", partial.display()))?;
    }
    fs::create_dir_all(&partial)
        .map_err(|error| format!("cannot create {}: {error}", partial.display()))?;
    let manifest = &bundle.lock["packages"][""];
    let installed = install(&npm, &partial, manifest, &lock, &bundle.bytes)
        .and_then(|()| fs::rename(&partial, &folder).map_err(|error| error.to_string()));
    if let Err(error) = installed {
        // The install's own error is the one reported.
        let _ = fs::remove_dir_all(&partial);
        return Err(error);
    }
    read_only(&folder)
        .map_err(|error| format!("cannot make {} read-only: {error}", folder.display()))?;
    Ok(Outcome::Fixed(vec![folder]))
}

/// The command that makes `folder` and everything under it writable. On
/// Windows `attrib` with `/S` takes only what is under the folder, so a
/// second call takes the folder itself.
fn writable_command(folder: &Path) -> String {
    let folder = folder.display();
    if cfg!(windows) {
        format!("attrib -R \"{folder}\\*\" /S /D and attrib -R \"{folder}\"")
    } else {
        format!("chmod -R u+w \"{folder}\"")
    }
}

/// Runs npm in `partial` over the lockfile `lock`, then writes the
/// bundled lockfile `bundled` in its place. npm 11.12 and later refuse
/// `npm ci` in a folder without a `package.json`, so the package `manifest`
/// the lockfile describes at its root is written beside it.
///
/// # Errors
///
/// Returns npm's exit status with what it printed on stderr, or the I/O
/// error of a file that cannot be written or an npm that does not start.
fn install(
    npm: &Path,
    partial: &Path,
    manifest: &Value,
    lock: &[u8],
    bundled: &[u8],
) -> Result<(), String> {
    let file = partial.join(MANIFEST);
    fs::write(&file, manifest.to_string())
        .map_err(|error| format!("cannot write {}: {error}", file.display()))?;
    let file = partial.join(LOCKFILE);
    fs::write(&file, lock).map_err(|error| format!("cannot write {}: {error}", file.display()))?;
    let output = command(npm)
        .args(NPM_ARGS)
        .current_dir(partial)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("cannot run {}: {error}", npm.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "npm {} failed with {}: {}",
            NPM_ARGS.join(" "),
            output.status,
            stderr.trim()
        ));
    }
    fs::write(&file, bundled).map_err(|error| format!("cannot write {}: {error}", file.display()))
}

/// Reads the lockfile of the worker bundle beside this binary.
///
/// # Errors
///
/// Returns, in one sentence, why the lockfile is unreadable, is not JSON,
/// pins no Agent SDK version that is one plain path component, or names
/// no Node minimum of the form `>=<release>`.
fn bundle(context: &Context) -> Result<Bundle, String> {
    let file = context.bin_dir.join(BUNDLE_DIR).join(LOCKFILE);
    let refused = || {
        format!(
            "{} names no Agent SDK version and Node minimum of the Claude worker; reinstall eawf",
            file.display()
        )
    };
    let bytes =
        fs::read(&file).map_err(|error| format!("cannot read {}: {error}", file.display()))?;
    let lock: Value = serde_json::from_slice(&bytes).map_err(|_| refused())?;
    let packages = &lock["packages"];
    let version = packages[format!("node_modules/{SDK_PACKAGE}")]["version"]
        .as_str()
        .filter(|version| {
            version.chars().any(|c| c.is_ascii_alphanumeric())
                && version
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
        })
        .ok_or_else(refused)?
        .to_owned();
    let node_min = packages[""]["engines"]["node"]
        .as_str()
        .and_then(|range| range.trim().strip_prefix(">="))
        .map(str::trim)
        .filter(|min| release(min).is_some())
        .ok_or_else(refused)?
        .to_owned();
    Ok(Bundle {
        bytes,
        lock,
        version,
        node_min,
    })
}

/// Returns the bundled lockfile without the Agent SDK packages of other
/// platforms, so npm installs only this platform's.
///
/// # Errors
///
/// Returns why the lockfile names no SDK package for this platform.
fn platform_lock(bundle: &Bundle) -> Result<Vec<u8>, String> {
    let own = platform_package();
    let mut lock = bundle.lock.clone();
    let platforms: Vec<String> =
        lock["packages"][format!("node_modules/{SDK_PACKAGE}")]["optionalDependencies"]
            .as_object()
            .map(|names| names.keys().cloned().collect())
            .unwrap_or_default();
    if !platforms.contains(&own) {
        return Err(format!(
            "the Agent SDK {} has no package {own} for this platform",
            bundle.version
        ));
    }
    if let Some(packages) = lock["packages"].as_object_mut() {
        for name in platforms.iter().filter(|name| **name != own) {
            packages.remove(&format!("node_modules/{name}"));
            // A current npm refuses a lockfile that lacks a package another
            // one names, so the SDK names its own platform's only.
            if let Some(named) = packages
                .get_mut(&format!("node_modules/{SDK_PACKAGE}"))
                .and_then(|sdk| sdk["optionalDependencies"].as_object_mut())
            {
                named.remove(name);
            }
        }
    }
    serde_json::to_vec_pretty(&lock).map_err(|error| error.to_string())
}

/// Returns the Agent SDK package of this platform, the one the hub
/// launches: on Linux the C library variant of this build.
fn platform_package() -> String {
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
    let variant = if os == "linux" && cfg!(target_env = "musl") {
        "-musl"
    } else {
        ""
    };
    format!("{SDK_PACKAGE}-{os}-{arch}{variant}")
}

/// Returns the release the first `node` on `PATH` prints, such as
/// `v22.22.1`.
///
/// # Errors
///
/// Returns, in one sentence, that no `node` is on `PATH`, that it does not
/// answer within [`PROBE_WAIT`], or that it exits non-zero or prints no
/// release.
fn node(context: &Context) -> Result<String, String> {
    let Some(program) = context.first_on_path(NODE) else {
        return Err("no node on PATH; the Claude worker runs on Node".to_owned());
    };
    let mut version = command(&program);
    version.arg("--version");
    let (exit, stdout) = probe(version).ok_or_else(|| {
        format!(
            "{} --version did not answer within {} s",
            program.display(),
            PROBE_WAIT.as_secs()
        )
    })?;
    let printed = String::from_utf8_lossy(&stdout).trim().to_owned();
    if exit.success() && release(&printed).is_some() {
        Ok(printed)
    } else {
        Err(format!(
            "{} --version printed no Node release",
            program.display()
        ))
    }
}

/// Runs the status command `command` with no input and its stderr
/// discarded, and returns its exit status and what it printed on stdout.
/// `None` when it does not start, or does not exit and close its stdout
/// within [`PROBE_WAIT`]; it is then killed, so a hung program never
/// stalls setup.
pub(super) fn probe(mut command: Command) -> Option<(ExitStatus, Vec<u8>)> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (sender, receiver) = mpsc::channel();
    // A program's own children may keep its stdout open after it exits,
    // so the reader is waited for only until the deadline, never joined.
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        let _ = sender.send(bytes);
    });
    let deadline = Instant::now() + PROBE_WAIT;
    let exit = loop {
        match child.try_wait() {
            Ok(Some(exit)) => break exit,
            Ok(None) if Instant::now() < deadline => thread::sleep(PROBE_POLL),
            Ok(None) | Err(_) => {
                // The kill's own failure leaves nothing to report: the
                // program is counted as not answering either way.
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let bytes = receiver
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()?;
    Some((exit, bytes))
}

/// Parses a release such as `v22.22.1`, `20` or `18.14.0`, ignoring a
/// leading `v` and anything after a `-` or `+`; a missing minor or patch
/// counts as 0.
fn release(text: &str) -> Option<Release> {
    let core = text.trim().trim_start_matches('v');
    let core = core.split(['-', '+']).next().unwrap_or_default();
    let mut parts = core.split('.').map(str::parse::<u64>);
    let major = parts.next()?.ok()?;
    let minor = parts.next().transpose().ok()?.unwrap_or(0);
    let patch = parts.next().transpose().ok()?.unwrap_or(0);
    parts.next().is_none().then_some((major, minor, patch))
}

/// Makes `path` and everything under it read-only, leaving links as they
/// are, since setting a link's permissions would set its target's.
fn read_only(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Ok(());
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            read_only(&entry?.path())?;
        }
    }
    let mut permissions = metadata.permissions();
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use eawf_layout::{Env, Instance, System, User};
    use serde_json::json;
    use tempfile::TempDir;

    use super::super::Context;
    use super::{
        BUNDLE_DIR, INSTALL, LOCKFILE, NPM, SDK_PACKAGE, apply, platform_package, release,
    };

    /// The context of a machine under `root` whose binary has a worker
    /// bundle beside it and whose `PATH` holds an `npm`.
    fn context(root: &Path) -> Context {
        let (app, bin) = (root.join("app"), root.join("bin"));
        fs::create_dir_all(app.join(BUNDLE_DIR)).unwrap();
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join(NPM), "").unwrap();
        let lock = json!({"packages": {
            "": {"engines": {"node": ">=20"}},
            format!("node_modules/{SDK_PACKAGE}"): {
                "version": "0.3.354",
                "optionalDependencies": {platform_package(): "0.3.354"},
            },
        }});
        fs::write(app.join(BUNDLE_DIR).join(LOCKFILE), lock.to_string()).unwrap();
        let user = User {
            system: System::host(),
            env: Env::from_iter([("EAWF_HOME", root.join("hub"))]),
            home: root.to_path_buf(),
        };
        Context {
            instance: "test".to_owned(),
            version: "0.1.0-dev.1".parse().unwrap(),
            roots: user.roots(&Instance::parse("test").unwrap()),
            user,
            exe: app.join("eawf"),
            bin_dir: app,
            path: Some(bin.into_os_string()),
        }
    }

    #[test]
    fn node_existing_folder_fix_text_makes_the_folder_writable_first() {
        let root = TempDir::new().unwrap();
        let context = context(root.path());
        let folder = context.user.claude_sdk_root().join("0.3.354");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(LOCKFILE), "another").unwrap();

        let refused = apply(&context, INSTALL).unwrap_err();

        let shown = folder.display();
        let writable = if cfg!(windows) {
            format!("attrib -R \"{shown}\\*\" /S /D and attrib -R \"{shown}\"")
        } else {
            format!("chmod -R u+w \"{shown}\"")
        };
        assert!(refused.starts_with(&format!("{shown} exists")), "{refused}");
        let order = [
            writable.as_str(),
            "remove it",
            "eawf setup --answer node=install",
        ]
        .map(|part| refused.find(part));
        assert!(order.iter().all(Option::is_some), "{refused}");
        assert!(order.is_sorted(), "{refused}");
        assert!(folder.join(LOCKFILE).is_file(), "setup removes nothing");
    }

    #[test]
    fn release_reads_node_and_engines_forms() {
        assert_eq!(release("v22.22.1"), Some((22, 22, 1)));
        assert_eq!(release("20"), Some((20, 0, 0)));
        assert_eq!(release("18.14"), Some((18, 14, 0)));
        assert_eq!(release("v23.0.0-nightly2026"), Some((23, 0, 0)));
        assert!(release("v20.0.0") >= release("20"));
        assert!(release("v19.9.9") < release("20"));
    }

    #[test]
    fn release_refuses_text_that_is_no_release() {
        // Four parts, joined at run time so the source holds no dotted
        // quad.
        let four_parts = ["1", "2", "3", "4"].join(".");
        for text in ["", "v", "x20", "20.x", &four_parts, "20..1", "-1"] {
            assert_eq!(release(text), None, "{text:?}");
        }
    }
}
