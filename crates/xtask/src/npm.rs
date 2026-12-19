//! `cargo xtask npm-stage`: stamps the five npm package folders of a release
//! from its archives, ready for `npm pack`.
//!
//! `@elementarno/eawf` carries only the launcher `bin/eawf.js` and pins one
//! optional dependency per platform; npm installs the one whose `os` and
//! `cpu` match the machine. Each platform package carries the binaries of
//! its archive under `bin/`. The static fields come from the templates under
//! `npm/`; the names, `os`, `cpu` and every version come from the platform
//! map and `--version`, so one release cannot publish mismatched packages.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use eawf_release::{PLATFORMS, Platform, ReleaseVersion};
use serde_json::{Map, Value, json};

/// The binaries every platform archive and platform package carries.
const BINARIES: [&str; 3] = ["eawf", "eawfd", "eawf-hook"];

/// Arguments of `cargo xtask npm-stage`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// The release version every package gets, for example `0.1.0-dev.1`.
    #[arg(long)]
    pub version: ReleaseVersion,
    /// The folder holding the four release archives under their platform map names.
    #[arg(long)]
    pub archives: PathBuf,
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
/// Exit status 0 when all five folders are written, and 1 when an archive is
/// missing, unreadable or lacks one of the binaries, or a folder cannot be
/// written (the reason goes to standard error). Every archive is read before
/// any folder is written, so a refused archive leaves nothing staged.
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
        .map(|platform| Ok((platform, read_binaries(&args.archives, platform)?)))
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

    for (platform, files) in binaries {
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
        for (name, bytes) in files {
            let path = bin.join(name);
            fs::write(&path, bytes).with_context(|| format!("write {}", path.display()))?;
            if platform.os != "win32" {
                make_executable(&path)?;
            }
        }
    }
    Ok(())
}

/// Reads the three binaries of `platform` from its archive in `archives`.
///
/// The archive holds them under the folder `eawf-<triple>`, with `.exe`
/// on Windows.
///
/// # Returns
///
/// Each binary's file name and bytes, in the order of [`BINARIES`].
///
/// # Errors
///
/// Returns an error naming the archive when it cannot be read, and naming
/// the archive and the binary when one of the three is missing.
fn read_binaries(archives: &Path, platform: &Platform) -> Result<Vec<(String, Vec<u8>)>> {
    let path = archives.join(platform.archive);
    let suffix = if platform.os == "win32" { ".exe" } else { "" };
    let prefix = format!("eawf-{}/", platform.triple);
    let names: Vec<String> = BINARIES
        .iter()
        .map(|name| format!("{name}{suffix}"))
        .collect();
    let mut found: Vec<(String, Vec<u8>)> = Vec::new();
    let file = File::open(&path).with_context(|| format!("open the archive {}", path.display()))?;
    let unreadable = || format!("read the archive {}", platform.archive);

    // Every other archive of the platform map is a gzip tarball.
    if platform.archive.ends_with(".zip") {
        let mut archive = zip::ZipArchive::new(file).with_context(unreadable)?;
        for name in &names {
            if let Some(index) = archive.index_for_name(&format!("{prefix}{name}")) {
                let mut bytes = Vec::new();
                archive
                    .by_index(index)
                    .with_context(unreadable)?
                    .read_to_end(&mut bytes)
                    .with_context(unreadable)?;
                found.push((name.clone(), bytes));
            }
        }
    } else {
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
        for entry in archive.entries().with_context(unreadable)? {
            let mut entry = entry.with_context(unreadable)?;
            let entry_path = entry.path().with_context(unreadable)?;
            let Some(name) = entry_path
                .to_str()
                .and_then(|text| text.strip_prefix(&prefix))
                .filter(|name| names.iter().any(|wanted| wanted == name))
                .map(str::to_owned)
            else {
                continue;
            };
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).with_context(unreadable)?;
            found.push((name, bytes));
        }
    }

    names
        .into_iter()
        .map(
            |name| match found.iter().position(|(have, _)| *have == name) {
                Some(index) => Ok(found.swap_remove(index)),
                None => bail!("the archive {} lacks {prefix}{name}", platform.archive),
            },
        )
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
