//! `cargo xtask dist-archive` and `cargo xtask dist-manifest`: the release
//! files the gate builds once for the commit it tested.
//!
//! `dist-archive` packs one platform's three binaries into the archive the
//! platform map names, under the folder `eawf-<triple>/` that npm-stage and
//! both install scripts read. `dist-manifest` describes the assembled dist
//! folder in `release-manifest.json`, against which the release later
//! checks every downloaded asset.

use std::env;
use std::fs;
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use eawf_release::{
    Artefact, GateRun, ManifestFields, ManifestSchema, NpmPackage, PLATFORMS, Platform,
    ReleaseManifest, ReleaseVersion,
};
use serde_json::Value;
use sha2::{Digest, Sha256, Sha512};

/// The binaries every platform archive carries.
const BINARIES: [&str; 3] = ["eawf", "eawfd", "eawf-hook"];

/// The install scripts, copied into the dist folder from the gated commit.
const INSTALLERS: [&str; 2] = ["install.sh", "install.ps1"];

/// The npm package that carries the launcher; the platform packages come
/// from the platform map.
const MAIN_PACKAGE: &str = "@elementarno/eawf";

/// The file `dist-manifest` writes into the dist folder.
const MANIFEST: &str = "release-manifest.json";

/// Arguments of `cargo xtask dist-archive`.
#[derive(Debug, clap::Args)]
pub struct ArchiveArgs {
    /// The target triple whose release binaries are packed; one of the platform map.
    #[arg(long, value_parser = Platform::for_triple)]
    pub target: &'static Platform,
    /// The folder the archive is written into; created when missing.
    #[arg(long)]
    pub out: PathBuf,
}

/// Runs `cargo xtask dist-archive`.
///
/// Reads `<target dir>/<triple>/release/{eawf,eawfd,eawf-hook}` (with `.exe`
/// on Windows), where the target dir is `CARGO_TARGET_DIR` when set, as
/// cargo itself resolves it, and the workspace `target/` otherwise. Writes
/// `<out>/<archive>` and prints its path.
///
/// # Returns
///
/// Exit status 0 when the archive is written, and 1 when a binary is
/// missing or a file cannot be read or written (the reason goes to standard
/// error). Every binary is read before the archive is written, so a missing
/// one leaves no archive.
pub fn run_archive(args: ArchiveArgs) -> ExitCode {
    match archive(&args) {
        Ok(path) => {
            println!("{}", path.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("dist-archive: {error:#}");
            ExitCode::from(1)
        }
    }
}

fn archive(args: &ArchiveArgs) -> Result<PathBuf> {
    let platform = args.target;
    let release = env::var_os("CARGO_TARGET_DIR")
        .map_or_else(
            || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"),
            PathBuf::from,
        )
        .join(platform.triple)
        .join("release");
    let suffix = if platform.os == "win32" { ".exe" } else { "" };
    let folder = format!("eawf-{}", platform.triple);
    let mut files = Vec::new();
    for binary in BINARIES {
        let name = format!("{binary}{suffix}");
        let path = release.join(&name);
        match fs::read(&path) {
            Ok(bytes) => files.push((format!("{folder}/{name}"), bytes)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                bail!("the binary {} is missing", path.display())
            }
            Err(error) => {
                return Err(error).with_context(|| format!("read {}", path.display()));
            }
        }
    }

    // Every other archive of the platform map is a gzip tarball.
    let bytes = if platform.archive.ends_with(".zip") {
        zip_bytes(&folder, &files)?
    } else {
        tar_gz_bytes(&folder, &files)?
    };
    fs::create_dir_all(&args.out)
        .with_context(|| format!("create the folder {}", args.out.display()))?;
    let path = args.out.join(platform.archive);
    fs::write(&path, bytes).with_context(|| format!("write {}", path.display()))?;
    Ok(path)
}

/// A gzip tarball of the folder `folder` holding `files`, each executable.
/// Owner, group and times are zero so the bytes depend only on the files.
fn tar_gz_bytes(folder: &str, files: &[(String, Vec<u8>)]) -> Result<Vec<u8>> {
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::best(),
    ));
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_mode(0o755);
    header.set_size(0);
    header.set_mtime(0);
    tar.append_data(&mut header, format!("{folder}/"), io::empty())?;
    for (name, bytes) in files {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o755);
        header.set_size(u64::try_from(bytes.len())?);
        header.set_mtime(0);
        tar.append_data(&mut header, name, bytes.as_slice())?;
    }
    Ok(tar.into_inner()?.finish()?)
}

/// A zip archive of the folder `folder` holding `files`, deflated. Every
/// entry is marked as made on Unix, because the zip crate marks entries
/// written on Windows as DOS, and readers then derive the mode from DOS
/// attributes instead of the 0o755 set here.
fn zip_bytes(folder: &str, files: &[(String, Vec<u8>)]) -> Result<Vec<u8>> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .system(zip::System::Unix)
        .unix_permissions(0o755);
    zip.add_directory(format!("{folder}/"), options)?;
    for (name, bytes) in files {
        zip.start_file(name.as_str(), options)?;
        zip.write_all(bytes)?;
    }
    Ok(zip.finish()?.into_inner())
}

/// Arguments of `cargo xtask dist-manifest`.
#[derive(Debug, clap::Args)]
pub struct ManifestArgs {
    /// The dist folder: the four archives, the five npm tarballs and the two install scripts.
    #[arg(long)]
    pub dir: PathBuf,
    /// The gated commit, 40 lowercase hex digits.
    #[arg(long)]
    pub sha: String,
    /// The tree of the gated commit, 40 lowercase hex digits.
    #[arg(long)]
    pub tree: String,
    /// The workspace version at the gated commit; every npm tarball must carry it.
    #[arg(long)]
    pub version: ReleaseVersion,
    /// The repository as `owner/name`.
    #[arg(long, value_parser = repository)]
    pub repository: String,
    /// The GitHub Actions run id of the gate run.
    #[arg(long)]
    pub run_id: u64,
    /// The attempt number of that run, counted from 1.
    #[arg(long)]
    pub run_attempt: u32,
}

/// Parses `owner/name`: two non-empty parts and exactly one slash.
fn repository(text: &str) -> Result<String, String> {
    match text.split_once('/') {
        Some((owner, name)) if !owner.is_empty() && !name.is_empty() && !name.contains('/') => {
            Ok(text.to_owned())
        }
        _ => Err(format!("{text:?} is not owner/name")),
    }
}

/// Runs `cargo xtask dist-manifest`.
///
/// Writes `<dir>/release-manifest.json`. Its `milestone` and `seal_sha256`
/// are null, because no seal file is committed in this repository yet.
///
/// # Returns
///
/// Exit status 0 when the manifest is written, and 1 when the folder holds
/// a file that is not a release file, lacks one, holds an npm tarball of
/// another version, or a file cannot be read, or the commit or tree is not
/// a full object id (the reason goes to standard error). Nothing is written
/// then.
pub fn run_manifest(args: ManifestArgs) -> ExitCode {
    match manifest(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("dist-manifest: {error:#}");
            ExitCode::from(1)
        }
    }
}

fn manifest(args: &ManifestArgs) -> Result<()> {
    let mut names = Vec::new();
    for entry in fs::read_dir(&args.dir)
        .with_context(|| format!("read the folder {}", args.dir.display()))?
    {
        let entry = entry?;
        let name = entry.file_name().into_string().map_err(|name| {
            anyhow::anyhow!("the file name {} is not UTF-8", name.to_string_lossy())
        })?;
        if !entry.file_type()?.is_file() {
            bail!("{name} is not a file");
        }
        names.push(name);
    }
    names.sort();

    let mut artefacts = Vec::new();
    let mut npm = Vec::new();
    for name in &names {
        let path = args.dir.join(name);
        let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        let target = if let Some(platform) = PLATFORMS.iter().find(|p| p.archive == name) {
            platform.triple
        } else if INSTALLERS.contains(&name.as_str()) {
            "installer"
        } else if name.ends_with(".tgz") {
            npm.push(npm_package(name, &bytes, &args.version)?);
            "npm"
        } else {
            bail!("{name} is not a release file");
        };
        artefacts.push(Artefact {
            name: name.clone(),
            target: target.to_owned(),
            bytes: u64::try_from(bytes.len())?,
            sha256: hex(&Sha256::digest(&bytes)),
        });
    }

    let wanted = PLATFORMS
        .iter()
        .map(|platform| platform.archive)
        .chain(INSTALLERS);
    for file in wanted {
        if !names.iter().any(|name| name == file) {
            bail!("the folder lacks {file}");
        }
    }
    let packages = std::iter::once(MAIN_PACKAGE).chain(PLATFORMS.iter().map(|p| p.package));
    for package in packages {
        let count = npm.iter().filter(|tarball| tarball.name == package).count();
        if count != 1 {
            bail!("the folder holds {count} npm tarballs of {package}, expected 1");
        }
    }
    if let Some(extra) = npm.iter().find(|tarball| {
        tarball.name != MAIN_PACKAGE && !PLATFORMS.iter().any(|p| p.package == tarball.name)
    }) {
        bail!(
            "{} is the tarball of {}, not a release package",
            extra.tarball,
            extra.name
        );
    }

    let manifest = ReleaseManifest::new(ManifestFields {
        schema: ManifestSchema::V1,
        repository: args.repository.clone(),
        version: args.version.clone(),
        channel: args.version.channel(),
        sha: args.sha.clone(),
        tree: args.tree.clone(),
        milestone: None,
        seal_sha256: None,
        gate: GateRun {
            workflow: "gate.yaml".to_owned(),
            run_id: args.run_id,
            run_attempt: args.run_attempt,
        },
        artefacts,
        npm,
    })?;
    let mut text = serde_json::to_string_pretty(&manifest)?;
    text.push('\n');
    let path = args.dir.join(MANIFEST);
    fs::write(&path, text).with_context(|| format!("write {}", path.display()))
}

/// The npm package an `npm pack` tarball holds, read from its
/// `package/package.json`.
///
/// # Errors
///
/// Returns an error naming the tarball when it is not a gzip tarball, has
/// no `package/package.json` with a string `name` and `version`, or its
/// version is not `version`.
fn npm_package(tarball: &str, bytes: &[u8], version: &ReleaseVersion) -> Result<NpmPackage> {
    let unreadable = || format!("read the npm tarball {tarball}");
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
    let mut package = None;
    for entry in archive.entries().with_context(unreadable)? {
        let mut entry = entry.with_context(unreadable)?;
        if entry.path().with_context(unreadable)?.as_os_str() == "package/package.json" {
            let mut text = String::new();
            entry.read_to_string(&mut text).with_context(unreadable)?;
            package = Some(serde_json::from_str::<Value>(&text).with_context(unreadable)?);
            break;
        }
    }
    let Some(package) = package else {
        bail!("the npm tarball {tarball} has no package/package.json");
    };
    let field = |key: &str| {
        package
            .get(key)
            .and_then(Value::as_str)
            .with_context(|| format!("the package.json of {tarball} has no string {key}"))
    };
    let name = field("name")?.to_owned();
    let found: ReleaseVersion = field("version")?.parse()?;
    if found != *version {
        bail!("the npm tarball {tarball} is version {found}, expected {version}");
    }
    Ok(NpmPackage {
        name,
        version: found,
        tarball: tarball.to_owned(),
        integrity: format!("sha512-{}", BASE64_STANDARD.encode(Sha512::digest(bytes))),
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
