//! `cargo xtask dist-manifest`: describes the release files the gate builds
//! once for the commit it tested.
//!
//! Each platform ships one file, its npm platform tarball, which npm and
//! both install scripts use. `dist-manifest` describes the assembled dist
//! folder in `release-manifest.json`, against which the release later
//! checks every downloaded asset.

use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use eawf_release::{
    Artefact, GateRun, ManifestFields, ManifestSchema, NpmPackage, PLATFORMS, ReleaseManifest,
    ReleaseVersion,
};
use serde_json::Value;
use sha2::{Digest, Sha256, Sha512};

/// The install scripts, copied into the dist folder from the gated commit.
const INSTALLERS: [&str; 2] = ["install.sh", "install.ps1"];

/// The npm package that carries the launcher; the platform packages come
/// from the platform map.
const MAIN_PACKAGE: &str = "@elementarno/eawf";

/// The file `dist-manifest` writes into the dist folder.
const MANIFEST: &str = "release-manifest.json";

/// The head of the TraceLogging metadata of mxc-sdk's `Microsoft.MXC`
/// provider in a build that embedded a telemetry routing component: the
/// 35-byte blob's little-endian size, the provider name with its NUL and
/// the head of the provider group trait (size 19, type 1) that carries the
/// routing group. An unrouted build compiles the 16-byte blob without the
/// trait, so it never holds these bytes.
const MXC_ROUTED_PROVIDER: &[u8] = b"\x23\x00Microsoft.MXC\x00\x13\x00\x01";

/// Arguments of `cargo xtask dist-manifest`.
#[derive(Debug, clap::Args)]
pub struct ManifestArgs {
    /// The dist folder: the five npm tarballs and the two install scripts.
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
/// a file that is not a release file (a plain `.tar.gz` or `.zip` archive
/// among them), lacks one, holds an npm tarball of
/// another version or one with a file that embeds an MXC telemetry routing
/// component, or a file cannot be read, or the commit or tree is not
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
        // A platform tarball is the platform's one release file, so it
        // carries the platform's triple; the main tarball is `npm`.
        let target = if INSTALLERS.contains(&name.as_str()) {
            "installer"
        } else if name.ends_with(".tgz") {
            refuse_mxc_routing(name, &bytes)?;
            let package = npm_package(name, &bytes, &args.version)?;
            let target = PLATFORMS
                .iter()
                .find(|platform| platform.package == package.name)
                .map_or("npm", |platform| platform.triple);
            npm.push(package);
            target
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

    for file in INSTALLERS {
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

/// Refuses an npm tarball with a file that holds mxc-sdk's routed provider
/// metadata, so no release ships a build that routes MXC's Required
/// telemetry.
///
/// # Errors
///
/// Returns an error naming the tarball when it is not a readable gzip
/// tarball, or naming the tarball and the file that embeds the routing
/// component.
fn refuse_mxc_routing(tarball: &str, bytes: &[u8]) -> Result<()> {
    let unreadable = || format!("read the npm tarball {tarball}");
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
    for entry in archive.entries().with_context(unreadable)? {
        let mut entry = entry.with_context(unreadable)?;
        let mut contents = Vec::new();
        entry.read_to_end(&mut contents).with_context(unreadable)?;
        if contents
            .windows(MXC_ROUTED_PROVIDER.len())
            .any(|window| window == MXC_ROUTED_PROVIDER)
        {
            let path = entry.path().with_context(unreadable)?;
            bail!(
                "{} in the npm tarball {tarball} embeds an MXC telemetry routing component",
                path.display()
            );
        }
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
