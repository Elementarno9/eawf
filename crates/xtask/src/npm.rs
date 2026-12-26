//! `cargo xtask npm-stage`: stamps the five npm package folders of a release
//! from its release binaries, ready for `npm pack`.
//!
//! `@elementarno/eawf` carries only the launcher `bin/eawf.js` and pins one
//! optional dependency per platform; npm installs the one whose `os` and
//! `cpu` match the machine. Each platform package carries the release
//! binaries of its target triple under `bin/`, the Linux ones the jail
//! relay too, and beside them the Claude worker bundle, where eawfd looks
//! for it. The static fields come from the templates under `npm/`; the
//! names, `os`, `cpu` and every version come from the platform map and
//! `--version`, so one release cannot publish mismatched packages.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use eawf_release::{PLATFORMS, Platform, ReleaseVersion};
use serde_json::{Map, Value, json};

/// The binaries every platform package carries.
const BINARIES: [&str; 3] = ["eawf", "eawfd", "eawf-hook"];

/// The binary only the Linux packages carry: a jailed Run on macOS and
/// Windows reaches the proxy on a loopback port with no relay.
const LINUX_RELAY: &str = "eawf-jail-relay";

/// The folder of the Claude worker bundle, which every platform package
/// carries beside its binaries.
const BUNDLE_DIR: &str = "worker-claude";

/// The files of the worker bundle: the bundled program and the lockfile
/// `eawf setup` installs its Agent SDK from.
const BUNDLE: [&str; 2] = ["worker-claude.mjs", "package-lock.json"];

/// Arguments of `cargo xtask npm-stage`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// The release version every package gets, for example `0.1.0-dev.1`.
    #[arg(long)]
    pub version: ReleaseVersion,
    /// The folder holding each platform's release binaries, with `.exe` on Windows, and its `worker-claude` folder under `<triple>/`.
    #[arg(long)]
    pub binaries: PathBuf,
    /// The folder the package folders are written into; none of them may exist yet.
    #[arg(long)]
    pub out: PathBuf,
}

/// Runs `cargo xtask npm-stage`.
///
/// Writes `<out>/eawf` and one `<out>/eawf-<os>-<cpu>` folder per platform.
///
/// # Returns
///
/// Exit status 0 when all five folders are written, and 1 when a binary or
/// a worker bundle file is missing or a file or folder cannot be written
/// (the reason goes to standard error). Every one of them is found before
/// any folder is written, so a missing one leaves nothing staged.
pub fn run(args: Args) -> ExitCode {
    match stage(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("npm-stage: {error:#}");
            ExitCode::from(1)
        }
    }
}

fn stage(args: &Args) -> Result<()> {
    let templates = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../npm");
    let binaries = PLATFORMS
        .iter()
        .map(|platform| {
            Ok((
                platform,
                find_binaries(&args.binaries, platform)?,
                find_bundle(&args.binaries, platform)?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    fs::create_dir_all(&args.out)
        .with_context(|| format!("create the folder {}", args.out.display()))?;
    let version = Value::from(args.version.to_string());

    let pins: Map<String, Value> = PLATFORMS
        .iter()
        .map(|platform| (platform.package.to_owned(), version.clone()))
        .collect();
    let main = args.out.join("eawf");
    write_package(
        &templates.join("eawf/package.json"),
        &main,
        [
            ("version", version.clone()),
            ("optionalDependencies", Value::Object(pins)),
        ],
    )?;
    let launcher = main.join("bin");
    fs::create_dir(&launcher)
        .with_context(|| format!("create the folder {}", launcher.display()))?;
    fs::copy(templates.join("eawf/bin/eawf.js"), launcher.join("eawf.js"))
        .with_context(|| format!("copy the launcher into {}", launcher.display()))?;

    for (platform, files, bundle) in binaries {
        let folder = platform
            .package
            .rsplit_once('/')
            .map_or(platform.package, |(_, name)| name);
        let dir = args.out.join(folder);
        write_package(
            &templates.join("platform/package.json"),
            &dir,
            [
                ("name", Value::from(platform.package)),
                ("version", version.clone()),
                ("os", json!([platform.os])),
                ("cpu", json!([platform.cpu])),
            ],
        )?;
        let bin = dir.join("bin");
        fs::create_dir(&bin).with_context(|| format!("create the folder {}", bin.display()))?;
        for (name, source) in files {
            let path = bin.join(name);
            fs::copy(&source, &path)
                .with_context(|| format!("copy {} to {}", source.display(), path.display()))?;
            if platform.os != "win32" {
                make_executable(&path)?;
            }
        }
        let worker = bin.join(BUNDLE_DIR);
        fs::create_dir(&worker)
            .with_context(|| format!("create the folder {}", worker.display()))?;
        for (name, source) in bundle {
            let path = worker.join(name);
            fs::copy(&source, &path)
                .with_context(|| format!("copy {} to {}", source.display(), path.display()))?;
        }
    }
    Ok(())
}

/// Finds the binaries of `platform` in `<binaries>/<triple>/`, with
/// `.exe` on Windows.
///
/// # Returns
///
/// Each binary's file name and path, in the order of [`BINARIES`],
/// then [`LINUX_RELAY`] on Linux.
///
/// # Errors
///
/// Returns an error naming the path of the first binary that is not a file.
fn find_binaries(binaries: &Path, platform: &Platform) -> Result<Vec<(String, PathBuf)>> {
    let suffix = if platform.os == "win32" { ".exe" } else { "" };
    let dir = binaries.join(platform.triple);
    BINARIES
        .into_iter()
        .chain((platform.os == "linux").then_some(LINUX_RELAY))
        .map(|binary| {
            let name = format!("{binary}{suffix}");
            let path = dir.join(&name);
            if !path.is_file() {
                bail!("the binary {} is missing", path.display());
            }
            Ok((name, path))
        })
        .collect()
}

/// Finds the worker bundle of `platform` in
/// `<binaries>/<triple>/worker-claude/`.
///
/// # Returns
///
/// Each bundle file's name and path, in the order of [`BUNDLE`].
///
/// # Errors
///
/// Returns an error naming the path of the first of them that is not a
/// file.
fn find_bundle(binaries: &Path, platform: &Platform) -> Result<Vec<(&'static str, PathBuf)>> {
    let dir = binaries.join(platform.triple).join(BUNDLE_DIR);
    BUNDLE
        .into_iter()
        .map(|name| {
            let path = dir.join(name);
            if !path.is_file() {
                bail!("the worker bundle file {} is missing", path.display());
            }
            Ok((name, path))
        })
        .collect()
}

/// Writes `dir/package.json`: the template at `template` with `fields` set.
///
/// # Errors
///
/// Returns an error when the template is not a JSON object, or `dir`
/// already exists or cannot be written.
fn write_package<const N: usize>(
    template: &Path,
    dir: &Path,
    fields: [(&str, Value); N],
) -> Result<()> {
    let text = fs::read_to_string(template)
        .with_context(|| format!("read the template {}", template.display()))?;
    let Value::Object(mut package) = serde_json::from_str(&text)
        .with_context(|| format!("parse the template {}", template.display()))?
    else {
        bail!("the template {} is not a JSON object", template.display());
    };
    for (key, value) in fields {
        package.insert(key.to_owned(), value);
    }
    fs::create_dir(dir).with_context(|| format!("create the folder {}", dir.display()))?;
    let path = dir.join("package.json");
    let mut text = serde_json::to_string_pretty(&Value::Object(package))?;
    text.push('\n');
    fs::write(&path, text).with_context(|| format!("write {}", path.display()))
}

/// Marks a staged binary executable, since npm packs the file mode it finds.
#[cfg(unix)]
fn make_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .with_context(|| format!("make {} executable", path.display()))
}

/// Windows has no executable bit; the platform packages are staged on Unix.
#[cfg(not(unix))]
fn make_executable(_path: &Path) -> Result<()> {
    Ok(())
}
