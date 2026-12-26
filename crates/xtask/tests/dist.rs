//! Tests of the `dist-binaries` recipe, `cargo xtask dist-manifest` and the
//! gate's `dist-build` and `dist` jobs. The recipe runs under sh as just
//! runs it and the verbs through the built binary, on fixture folders; the
//! jobs are read from the parsed workflow, and the sums step runs under
//! bash as the runner runs it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context, Result};
#[cfg(unix)]
use eawf_release::Platform;
use eawf_release::{Channel, PLATFORMS, ReleaseManifest};
use regex::Regex;
use saphyr::{LoadableYamlNode, YamlOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const VERSION: &str = "0.1.0-dev.1";
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const TREE: &str = "89abcdef0123456789abcdef0123456789abcdef";
const REPOSITORY: &str = "owner/eawf";
const MAIN_PACKAGE: &str = "@elementarno/eawf";

fn workspace_root() -> Result<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")
}

fn xtask(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xtask"));
    command.args(args);
    command
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[cfg(unix)]
fn exe_suffix(platform: &Platform) -> &'static str {
    if platform.os == "win32" { ".exe" } else { "" }
}

#[cfg(unix)]
fn binary_names(platform: &Platform) -> Vec<String> {
    let mut names: Vec<String> = ["eawf", "eawfd", "eawf-hook"]
        .iter()
        .map(|name| format!("{name}{}", exe_suffix(platform)))
        .collect();
    if platform.os == "linux" {
        names.push(RELAY.to_owned());
    }
    names
}

/// The jail relay, which only the Linux platforms ship.
#[cfg(unix)]
const RELAY: &str = "eawf-jail-relay";

/// The target `name` of `platform` is built for: the matching musl target
/// for the relay, which links it statically, and the platform's own for
/// every other binary.
#[cfg(unix)]
fn build_triple(platform: &Platform, name: &str) -> String {
    if name == RELAY {
        platform.triple.replace("-gnu", "-musl")
    } else {
        platform.triple.to_owned()
    }
}

/// The files of the Claude worker bundle, by their path in a platform's
/// folder, each with its path in the checkout after `just worker-build`.
#[cfg(unix)]
const BUNDLE: [(&str, &str); 2] = [
    (
        "worker-claude/worker-claude.mjs",
        "worker/claude/dist/worker-claude.mjs",
    ),
    (
        "worker-claude/package-lock.json",
        "worker/claude/package-lock.json",
    ),
];

/// Distinct per platform and binary, and not valid UTF-8, so a mix-up or a
/// text conversion shows.
#[cfg(unix)]
fn binary_bytes(platform: &Platform, name: &str) -> Vec<u8> {
    let mut bytes = format!("{} {name}\n", platform.triple).into_bytes();
    bytes.extend([0x00, 0xff, 0x7f, 0x80, b'\r', b'\n']);
    bytes
}

fn hex_sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

// The dist-binaries recipe

/// The command lines of the justfile recipe whose header is `head`.
fn recipe_lines(head: &str) -> Result<Vec<String>> {
    let justfile = fs::read_to_string(workspace_root()?.join("justfile"))?;
    let start = justfile
        .find(&format!("\n{head}\n"))
        .with_context(|| format!("the justfile has the recipe {head}"))?;
    Ok(justfile[start + head.len() + 2..]
        .lines()
        .map_while(|line| line.strip_prefix("    "))
        .map(str::to_owned)
        .collect())
}

/// A checkout holding the built worker bundle and a cargo target folder
/// with the release binaries of every platform, leaving out the binary
/// `omit` names for its triple.
#[cfg(unix)]
struct TargetDir {
    dir: TempDir,
}

#[cfg(unix)]
impl TargetDir {
    fn new(omit: Option<(&str, &str)>) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        for platform in &PLATFORMS {
            for name in binary_names(platform) {
                let release = dir
                    .path()
                    .join("target")
                    .join(build_triple(platform, &name))
                    .join("release");
                fs::create_dir_all(&release)?;
                if omit != Some((platform.triple, name.as_str())) {
                    fs::write(release.join(&name), binary_bytes(platform, &name))?;
                }
            }
        }
        // A workspace build also leaves a dynamic relay among the gnu
        // binaries, which must not be the one shipped.
        for platform in PLATFORMS.iter().filter(|p| p.os == "linux") {
            let release = dir.path().join("target").join(platform.triple);
            fs::write(release.join("release").join(RELAY), "dynamic relay")?;
        }
        fs::create_dir_all(dir.path().join("worker/claude/dist"))?;
        for (name, source) in BUNDLE {
            fs::write(dir.path().join(source), name)?;
        }
        Ok(Self { dir })
    }

    fn out(&self) -> PathBuf {
        self.dir.path().join("out")
    }

    /// Runs the `dist-binaries` recipe for `triple` as just runs it: each
    /// line in its own `sh -cu` with the recipe arguments as positional
    /// parameters, stopping at the first line that fails.
    fn binaries(&self, triple: &str) -> Result<Output> {
        let mut last = None;
        for line in recipe_lines("dist-binaries target out:")? {
            let output = Command::new("sh")
                .args(["-cu", &line, "dist-binaries", triple])
                .arg(self.out())
                .env("CARGO_TARGET_DIR", self.dir.path().join("target"))
                .current_dir(self.dir.path())
                .output()
                .context("run sh")?;
            let failed = !output.status.success();
            last = Some(output);
            if failed {
                break;
            }
        }
        last.context("the recipe has a line")
    }
}

#[cfg(unix)]
#[test]
fn dist_binaries_recipe_copies_the_binaries_of_each_platform() -> Result<()> {
    let target = TargetDir::new(None)?;
    for platform in &PLATFORMS {
        let output = target.binaries(platform.triple)?;
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let folder = target.out().join(platform.triple);
        let copied: BTreeSet<String> = fs::read_dir(&folder)?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect::<Result<_>>()?;
        let mut expected: BTreeSet<String> = binary_names(platform).into_iter().collect();
        expected.insert("worker-claude".to_owned());
        assert_eq!(copied, expected);
        assert_eq!(fs::read_dir(folder.join("worker-claude"))?.count(), 2);
        for (name, _) in BUNDLE {
            assert_eq!(fs::read_to_string(folder.join(name))?, name);
        }
        for name in binary_names(platform) {
            let bytes = fs::read(folder.join(&name))?;
            assert_eq!(bytes, binary_bytes(platform, &name), "{}", platform.triple);
        }
    }
    let triples: BTreeSet<String> = fs::read_dir(target.out())?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_>>()?;
    assert_eq!(
        triples,
        PLATFORMS.iter().map(|p| p.triple.to_owned()).collect()
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn dist_binaries_recipe_feeds_npm_stage() -> Result<()> {
    let target = TargetDir::new(None)?;
    for platform in &PLATFORMS {
        let output = target.binaries(platform.triple)?;
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    }
    let staged = target.dir.path().join("npm");
    let output = xtask(&["npm-stage", "--version", VERSION, "--binaries"])
        .arg(target.out())
        .arg("--out")
        .arg(&staged)
        .output()?;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    for platform in &PLATFORMS {
        let folder = platform
            .package
            .strip_prefix("@elementarno/")
            .context("a platform package is scoped")?;
        for name in binary_names(platform) {
            let staged_bytes = fs::read(staged.join(folder).join("bin").join(&name))?;
            assert_eq!(
                staged_bytes,
                binary_bytes(platform, &name),
                "{folder} {name}"
            );
        }
        for (name, _) in BUNDLE {
            let staged_text = fs::read_to_string(staged.join(folder).join("bin").join(name))?;
            assert_eq!(staged_text, name, "{folder}");
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn dist_binaries_recipe_fails_on_a_missing_binary() -> Result<()> {
    for platform in [&PLATFORMS[0], &PLATFORMS[3]] {
        for name in binary_names(platform) {
            let target = TargetDir::new(Some((platform.triple, &name)))?;
            let output = target.binaries(platform.triple)?;
            assert_ne!(output.status.code(), Some(0), "{} {name}", platform.triple);
            assert!(stderr(&output).contains(&name), "{}", stderr(&output));
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn dist_binaries_recipe_fails_on_a_missing_worker_bundle_file() -> Result<()> {
    for platform in &PLATFORMS {
        for (_, source) in BUNDLE {
            let target = TargetDir::new(None)?;
            fs::remove_file(target.dir.path().join(source))?;
            let output = target.binaries(platform.triple)?;
            assert_ne!(
                output.status.code(),
                Some(0),
                "{} {source}",
                platform.triple
            );
            assert!(stderr(&output).contains(source), "{}", stderr(&output));
        }
    }
    Ok(())
}

// The worker-build recipe

/// The line of the `worker-build` recipe that holds `part`.
#[cfg(unix)]
fn worker_build_line(part: &str) -> Result<String> {
    recipe_lines("worker-build:")?
        .into_iter()
        .find(|line| line.contains(part))
        .with_context(|| format!("worker-build has a line with {part}"))
}

/// Runs the recipe line `line` in the checkout `root`.
#[cfg(unix)]
fn run_line(line: &str, root: &Path) -> Result<Output> {
    Command::new("sh")
        .args(["-cu", line])
        .current_dir(root)
        .output()
        .context("run sh")
}

/// The part of the `worker-build` recipe that adds the licences.
#[cfg(unix)]
const LICENCES: &str = "LICENSE";

#[cfg(unix)]
#[test]
fn worker_build_recipe_adds_the_licence_of_each_package_the_metafile_lists() -> Result<()> {
    let line = worker_build_line(LICENCES)?;
    let dir = tempfile::tempdir()?;
    let package = dir.path().join("worker/claude");
    let file = package.join("dist/worker-claude.mjs");
    fs::create_dir_all(package.join("dist"))?;
    // In the order the notices must have, which is not that of the metafile.
    let packages = [
        "node_modules/@scope/two",
        "node_modules/one",
        "node_modules/one/node_modules/three",
    ];
    for name in packages.iter().chain(&["node_modules/not-bundled"]) {
        fs::create_dir_all(package.join(name))?;
        let text = format!("licence of {name}\r\nsecond line\r\n");
        fs::write(package.join(name).join("LICENSE"), text)?;
    }
    // Written as text, as serde_json would sort the keys.
    let metafile = r#"{
        "inputs": {"node_modules/not-bundled/x.js": {}},
        "outputs": {"dist/worker-claude.mjs": {"inputs": {
            "node_modules/one/node_modules/three/d.js": {},
            "node_modules/one/lib/b.js": {},
            "node_modules/one/a.js": {},
            "node_modules/@scope/two/c.js": {},
            "src/main.ts": {}
        }}}
    }"#;
    fs::write(
        package.join("node_modules/worker-claude.meta.json"),
        metafile,
    )?;
    fs::write(&file, "main();\n")?;
    let output = run_line(&line, dir.path())?;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let notices: String = packages
        .iter()
        .map(|name| format!("\n/* {name}\n\nlicence of {name}\nsecond line\n*/\n"))
        .collect();
    assert_eq!(
        fs::read_to_string(&file)?,
        format!("main();\n{notices}"),
        "each bundled package once, sorted, with LF line ends"
    );
    Ok(())
}

/// Copies the worker package from `from` to `to` without its installed
/// packages and build output.
#[cfg(unix)]
fn copy_worker(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (path, name) = (entry.path(), entry.file_name());
        if name == "node_modules" || name == "dist" {
            continue;
        }
        if path.is_dir() {
            copy_worker(&path, &to.join(name))?;
        } else {
            fs::copy(&path, to.join(name))?;
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn worker_build_recipe_ends_the_real_bundle_with_the_zod_licence_or_fails() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let package = dir.path().join("worker/claude");
    copy_worker(&workspace_root()?.join("worker/claude"), &package)?;
    let bundle = package.join("dist/worker-claude.mjs");
    let lines = recipe_lines("worker-build:")?;
    let (_, build) = lines[0]
        .split_once("--ignore-scripts && ")
        .context("the recipe installs, then builds")?;
    // The second build reuses the installed packages.
    let again = format!("cd worker/claude && {build}");
    let mut built = Vec::new();
    for build in [&lines[0], &again] {
        for line in [build, &lines[1]] {
            let output = run_line(line, dir.path())?;
            assert_eq!(output.status.code(), Some(0), "{line}: {}", stderr(&output));
        }
        built.push(fs::read_to_string(&bundle)?);
    }
    assert_eq!(built[0], built[1], "two builds give the same bytes");
    let (_, notices) = built[0]
        .split_once("\n/* node_modules/")
        .context("the bundle ends with notices")?;
    assert!(notices.starts_with("zod\n"), "{notices}");
    assert!(
        notices.contains("Copyright (c) 2025 Colin McDonnell"),
        "{notices}"
    );
    assert!(!notices.contains("claude-agent-sdk"), "{notices}");
    assert!(!built[0].contains('\r'));

    fs::remove_file(package.join("node_modules/zod/LICENSE"))?;
    let output = run_line(&worker_build_line(LICENCES)?, dir.path())?;
    assert_ne!(output.status.code(), Some(0));
    assert!(
        stderr(&output).contains("node_modules/zod/LICENSE"),
        "{}",
        stderr(&output)
    );
    Ok(())
}

// dist-manifest

/// An `npm pack` tarball of the package `name` at `version`.
fn npm_tarball(name: &str, version: &str) -> Result<Vec<u8>> {
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut tar = tar::Builder::new(gzip);
    let files = [
        (
            "package/package.json",
            serde_json::to_vec_pretty(
                &json!({"name": name, "version": version, "license": "MIT"}),
            )?,
        ),
        ("package/bin/eawf", format!("{name} binary\n").into_bytes()),
    ];
    for (path, bytes) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(u64::try_from(bytes.len())?);
        header.set_mode(0o644);
        tar.append_data(&mut header, path, bytes.as_slice())?;
    }
    Ok(tar.into_inner()?.finish()?)
}

/// The file name `npm pack` gives the tarball of `package` at `version`.
fn tarball_name(package: &str, version: &str) -> String {
    format!(
        "{}-{version}.tgz",
        package.trim_start_matches('@').replace('/', "-")
    )
}

fn packages() -> Vec<&'static str> {
    std::iter::once(MAIN_PACKAGE)
        .chain(PLATFORMS.iter().map(|p| p.package))
        .collect()
}

/// A dist folder as the dist job assembles it before the manifest step.
struct DistDir {
    dir: TempDir,
}

impl DistDir {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        for package in packages() {
            let bytes = npm_tarball(package, VERSION)?;
            fs::write(dir.path().join(tarball_name(package, VERSION)), bytes)?;
        }
        let scripts = workspace_root()?.join("scripts");
        for installer in ["install.sh", "install.ps1"] {
            fs::copy(scripts.join(installer), dir.path().join(installer))?;
        }
        Ok(Self { dir })
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn manifest_path(&self) -> PathBuf {
        self.path().join("release-manifest.json")
    }

    fn run(&self, sha: &str, repository: &str) -> Result<Output> {
        xtask(&["dist-manifest", "--dir"])
            .arg(self.path())
            .args(["--sha", sha, "--tree", TREE, "--version", VERSION])
            .args(["--repository", repository, "--run-id", "4242"])
            .args(["--run-attempt", "2"])
            .output()
            .context("run xtask dist-manifest")
    }
}

/// npm's integrity string of each file, as node computes it.
fn node_integrity(paths: &[PathBuf]) -> Result<Vec<String>> {
    let script = "const c=require('crypto'),f=require('fs');\
        for(const p of process.argv.slice(1))\
        console.log('sha512-'+c.createHash('sha512').update(f.readFileSync(p)).digest('base64'))";
    let output = Command::new("node")
        .args(["-e", script])
        .args(paths)
        .output()
        .context("run node")?;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    Ok(String::from_utf8(output.stdout)?
        .lines()
        .map(str::to_owned)
        .collect())
}

#[test]
fn dist_manifest_lists_assets_with_matching_bytes_digests_and_integrity() -> Result<()> {
    let dist = DistDir::new()?;
    let output = dist.run(SHA, REPOSITORY)?;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    let text = fs::read_to_string(dist.manifest_path())?;
    let manifest = ReleaseManifest::from_json(&text)?;
    let fields = manifest.fields();
    assert_eq!(fields.repository, REPOSITORY);
    assert_eq!(fields.version.to_string(), VERSION);
    assert_eq!(fields.channel, Channel::Prerelease);
    assert_eq!((fields.sha.as_str(), fields.tree.as_str()), (SHA, TREE));
    assert_eq!(
        (
            fields.gate.workflow.as_str(),
            fields.gate.run_id,
            fields.gate.run_attempt
        ),
        ("gate.yaml", 4242, 2)
    );

    // Both seal keys are present and null.
    let raw: Value = serde_json::from_str(&text)?;
    assert_eq!(raw.get("milestone"), Some(&Value::Null));
    assert_eq!(raw.get("seal_sha256"), Some(&Value::Null));

    let mut expected = BTreeMap::new();
    for entry in fs::read_dir(dist.path())? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name == "release-manifest.json" {
            continue;
        }
        let bytes = fs::read(dist.path().join(&name))?;
        let platform = PLATFORMS
            .iter()
            .find(|p| tarball_name(p.package, VERSION) == name);
        let target = match platform {
            Some(platform) => platform.triple,
            None if name == tarball_name(MAIN_PACKAGE, VERSION) => "npm",
            None => "installer",
        };
        let row = (
            target.to_owned(),
            u64::try_from(bytes.len())?,
            hex_sha256(&bytes),
        );
        expected.insert(name, row);
    }
    assert_eq!(expected.len(), 7, "five tarballs, two scripts");
    let listed: BTreeMap<String, (String, u64, String)> = fields
        .artefacts
        .iter()
        .map(|a| {
            (
                a.name.clone(),
                (a.target.clone(), a.bytes, a.sha256.clone()),
            )
        })
        .collect();
    assert_eq!(
        listed.len(),
        fields.artefacts.len(),
        "each file is listed once"
    );
    assert_eq!(listed, expected);

    // Release preflight finds one artefact per Rust triple of the platform map.
    for platform in &PLATFORMS {
        let count = fields
            .artefacts
            .iter()
            .filter(|artefact| artefact.target == platform.triple)
            .count();
        assert_eq!(count, 1, "{}", platform.triple);
    }

    let tarballs: Vec<String> = packages()
        .into_iter()
        .map(|package| tarball_name(package, VERSION))
        .collect();
    let paths: Vec<PathBuf> = tarballs.iter().map(|name| dist.path().join(name)).collect();
    let integrity = node_integrity(&paths)?;
    let expected: BTreeSet<(String, String, String, String)> = packages()
        .into_iter()
        .zip(tarballs)
        .zip(integrity)
        .map(|((package, tarball), integrity)| {
            (package.to_owned(), VERSION.to_owned(), tarball, integrity)
        })
        .collect();
    let listed: BTreeSet<(String, String, String, String)> = fields
        .npm
        .iter()
        .map(|p| {
            let row = (p.name.clone(), p.version.to_string(), p.tarball.clone());
            (row.0, row.1, row.2, p.integrity.clone())
        })
        .collect();
    assert_eq!(fields.npm.len(), 5);
    assert_eq!(listed, expected);
    Ok(())
}

#[test]
fn dist_manifest_lists_assets_only_from_a_complete_release_folder() -> Result<()> {
    type Change = fn(&Path) -> Result<()>;
    let cases: [(&str, Change); 11] = [
        ("a platform tarball missing", |dir| {
            Ok(fs::remove_file(
                dir.join(tarball_name(PLATFORMS[3].package, VERSION)),
            )?)
        }),
        ("a plain tar.gz archive", |dir| {
            Ok(fs::write(
                dir.join("eawf-x86_64-unknown-linux-gnu.tar.gz"),
                "archive",
            )?)
        }),
        ("a plain zip archive", |dir| {
            Ok(fs::write(
                dir.join("eawf-x86_64-pc-windows-msvc.zip"),
                "archive",
            )?)
        }),
        ("an installer missing", |dir| {
            Ok(fs::remove_file(dir.join("install.ps1"))?)
        }),
        ("a tarball missing", |dir| {
            Ok(fs::remove_file(
                dir.join(tarball_name(MAIN_PACKAGE, VERSION)),
            )?)
        }),
        ("an unknown file", |dir| {
            Ok(fs::write(dir.join("notes.txt"), "x")?)
        }),
        ("a folder", |dir| Ok(fs::create_dir(dir.join("extra"))?)),
        ("a tarball of another version", |dir| {
            let package = PLATFORMS[1].package;
            fs::remove_file(dir.join(tarball_name(package, VERSION)))?;
            let bytes = npm_tarball(package, "0.1.0-dev.2")?;
            Ok(fs::write(
                dir.join(tarball_name(package, "0.1.0-dev.2")),
                bytes,
            )?)
        }),
        ("a second tarball of one package", |dir| {
            let bytes = npm_tarball(MAIN_PACKAGE, VERSION)?;
            Ok(fs::write(dir.join("copy.tgz"), bytes)?)
        }),
        ("a foreign package", |dir| {
            let bytes = npm_tarball("left-pad", VERSION)?;
            Ok(fs::write(
                dir.join(tarball_name("left-pad", VERSION)),
                bytes,
            )?)
        }),
        ("a tarball that is no gzip tarball", |dir| {
            Ok(fs::write(dir.join("broken.tgz"), b"not a tarball")?)
        }),
    ];
    for (case, change) in cases {
        let dist = DistDir::new()?;
        change(dist.path())?;
        let output = dist.run(SHA, REPOSITORY)?;
        assert_eq!(output.status.code(), Some(1), "{case}: {}", stderr(&output));
        assert!(!dist.manifest_path().exists(), "{case}");
    }

    let dist = DistDir::new()?;
    let output = dist.run(&SHA[..39], REPOSITORY)?;
    assert_eq!(output.status.code(), Some(1), "a short sha");
    assert!(!dist.manifest_path().exists());

    for repository in ["owner", "/eawf", "owner/", "a/b/c"] {
        let output = dist.run(SHA, repository)?;
        assert_eq!(output.status.code(), Some(2), "{repository}");
    }
    assert!(!dist.manifest_path().exists());

    // A second run finds the first run's manifest, which is no release file.
    assert_eq!(dist.run(SHA, REPOSITORY)?.status.code(), Some(0));
    let first = fs::read(dist.manifest_path())?;
    assert_eq!(dist.run(SHA, REPOSITORY)?.status.code(), Some(1));
    assert_eq!(fs::read(dist.manifest_path())?, first);
    Ok(())
}

// No MXC telemetry routing in a release build.

/// The TraceLogging provider metadata mxc-sdk compiles in for its
/// `Microsoft.MXC` provider: a little-endian 16-bit total size, the
/// provider name and its NUL, then for a routed build the provider group
/// trait (16-bit size 19, type 1, the 16-byte group GUID).
fn mxc_provider_metadata(group: Option<[u8; 16]>) -> Vec<u8> {
    let mut meta = vec![0, 0];
    meta.extend_from_slice(b"Microsoft.MXC\0");
    if let Some(group) = group {
        meta.extend_from_slice(&[19, 0, 1]);
        meta.extend_from_slice(&group);
    }
    let size = u16::try_from(meta.len()).unwrap_or(u16::MAX).to_le_bytes();
    meta[..2].copy_from_slice(&size);
    meta
}

/// A Windows binary holding the MXC provider metadata among other bytes.
fn windows_binary(group: Option<[u8; 16]>) -> Vec<u8> {
    let mut bytes = b"MZ\x90\x00 eawfd.exe ".to_vec();
    bytes.extend(mxc_provider_metadata(group));
    bytes.extend([0x00, 0xff, 0x7f, 0x80]);
    bytes
}

/// The npm platform tarball of `package` with `bin/<name>` holding `binary`.
fn platform_tarball(package: &str, name: &str, binary: &[u8]) -> Result<Vec<u8>> {
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut tar = tar::Builder::new(gzip);
    let manifest = serde_json::to_vec(&json!({"name": package, "version": VERSION}))?;
    let bin = format!("package/bin/{name}");
    for (path, bytes) in [
        ("package/package.json", manifest.as_slice()),
        (bin.as_str(), binary),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(u64::try_from(bytes.len())?);
        header.set_mode(0o755);
        tar.append_data(&mut header, path, bytes)?;
    }
    Ok(tar.into_inner()?.finish()?)
}

#[test]
fn dist_no_mxc_routing_manifest_refuses_a_tarball_whose_binary_embeds_the_routing_group()
-> Result<()> {
    let windows = PLATFORMS
        .iter()
        .find(|platform| platform.triple == "x86_64-pc-windows-msvc")
        .context("the platform map ships Windows x86_64")?;
    let group = [
        0x82, 0x92, 0x3b, 0xf7, 0x10, 0xf6, 0xa7, 0x4f, 0xba, 0x62, 0x70, 0x83, 0x53, 0xd1, 0x62,
        0xc4,
    ];
    // The unrouted metadata is a strict prefix of the routed one but for
    // its size, so only the group trait tells them apart.
    assert_eq!(mxc_provider_metadata(None).len(), 16);
    assert_eq!(mxc_provider_metadata(Some(group)).len(), 35);

    for (case, binary, code) in [
        ("an unrouted build", windows_binary(None), 0),
        ("a routed build", windows_binary(Some(group)), 1),
        (
            "a routed build with a zero group",
            windows_binary(Some([0; 16])),
            1,
        ),
    ] {
        for name in ["eawfd.exe", "eawf-hook.exe"] {
            let dist = DistDir::new()?;
            let tarball = tarball_name(windows.package, VERSION);
            fs::write(
                dist.path().join(&tarball),
                platform_tarball(windows.package, name, &binary)?,
            )?;
            let output = dist.run(SHA, REPOSITORY)?;
            assert_eq!(
                output.status.code(),
                Some(code),
                "{case} {name}: {}",
                stderr(&output)
            );
            assert_eq!(dist.manifest_path().exists(), code == 0, "{case} {name}");
            if code != 0 {
                let message = stderr(&output);
                assert!(
                    message.contains(&tarball) && message.contains(name),
                    "{case}: {message}"
                );
            }
        }
    }
    Ok(())
}

/// Runs the `build-release` recipe for `triple` as just runs it, the recipe
/// it depends on first and each line in its own `sh -cu`, with a cargo stand-in that records whether
/// `MXC_TELEMETRY_COMPONENT_PATH` is set and empty, and writes one mxc-sdk
/// build script output per value of `eligible`, as cargo lays them out.
#[cfg(unix)]
fn build_release(triple: &str, eligible: &[&str]) -> Result<(Output, String)> {
    use std::os::unix::fs::PermissionsExt;

    let scratch = tempfile::tempdir()?;
    let bin = scratch.path().join("bin");
    fs::create_dir(&bin)?;
    let cargo = bin.join("cargo");
    fs::write(
        &cargo,
        "#!/bin/sh\n\
         if [ \"${MXC_TELEMETRY_COMPONENT_PATH+set}\" = set ]; then\n\
         printf 'component path [%s]\\n' \"$MXC_TELEMETRY_COMPONENT_PATH\" >> \"$FAKE_CARGO_LOG\"\n\
         else\n\
         echo 'component path unset' >> \"$FAKE_CARGO_LOG\"\n\
         fi\n\
         printf '%s\\n' \"$*\" >> \"$FAKE_CARGO_LOG\"\n\
         n=0\n\
         for value in $FAKE_ELIGIBLE; do\n\
         n=$((n + 1))\n\
         run=\"$CARGO_TARGET_DIR/$FAKE_TRIPLE/release/build/mxc-sdk/hash$n/run\"\n\
         mkdir -p \"$run\"\n\
         printf 'cargo::rustc-env=MXC_BUILD_EVENT_KEYWORD=1\\ncargo::rustc-env=MXC_BUILD_REQUIRED_COLLECTION_ELIGIBLE=%s\\n' \"$value\" > \"$run/stdout\"\n\
         done\n",
    )?;
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755))?;
    let log = scratch.path().join("cargo.log");
    fs::write(&log, "")?;
    let mut path = vec![bin];
    path.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));

    let mut last = None;
    let mut lines = recipe_lines("build-eawf-jail-relay target:")?;
    lines.extend(recipe_lines(
        "build-release target: (build-eawf-jail-relay target)",
    )?);
    for line in lines {
        let output = Command::new("sh")
            .args(["-cu", &line, "build-release", triple])
            .env("PATH", std::env::join_paths(&path)?)
            .env("CARGO_TARGET_DIR", scratch.path().join("target"))
            .env_remove("MXC_TELEMETRY_COMPONENT_PATH")
            .env("FAKE_CARGO_LOG", &log)
            .env("FAKE_TRIPLE", triple)
            .env("FAKE_ELIGIBLE", eligible.join(" "))
            .output()
            .context("run sh")?;
        let failed = !output.status.success();
        last = Some(output);
        if failed {
            break;
        }
    }
    Ok((
        last.context("the recipe has a line")?,
        fs::read_to_string(&log)?,
    ))
}

#[cfg(unix)]
#[test]
fn dist_no_mxc_routing_build_release_builds_unrouted_and_requires_collection_eligible_0()
-> Result<()> {
    let windows = "x86_64-pc-windows-msvc";
    let (output, log) = build_release(windows, &["0"])?;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        log,
        format!("component path []\nbuild --locked --release --bins --target {windows}\n")
    );

    for (case, eligible) in [
        ("an eligible build", &["1"][..]),
        (
            "an eligible build beside an ineligible one",
            &["0", "1"][..],
        ),
        ("no mxc-sdk build output", &[][..]),
    ] {
        let (output, _) = build_release(windows, eligible)?;
        assert_ne!(output.status.code(), Some(0), "{case}");
        assert!(
            stderr(&output).contains("MXC_BUILD_REQUIRED_COLLECTION_ELIGIBLE"),
            "{case}: {}",
            stderr(&output)
        );
    }

    // mxc-sdk is a Windows dependency only, so no other build has its output.
    for platform in PLATFORMS.iter().filter(|p| p.triple != windows) {
        let (output, _) = build_release(platform.triple, &[])?;
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}: {}",
            platform.triple,
            stderr(&output)
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn dist_build_release_builds_the_relay_for_the_musl_target_of_each_linux_target() -> Result<()> {
    for (triple, relay) in [
        (
            "x86_64-unknown-linux-gnu",
            Some("x86_64-unknown-linux-musl"),
        ),
        (
            "aarch64-unknown-linux-gnu",
            Some("aarch64-unknown-linux-musl"),
        ),
        ("aarch64-apple-darwin", None),
        ("x86_64-pc-windows-msvc", None),
    ] {
        let (output, log) = build_release(triple, &["0"])?;
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let calls: Vec<&str> = log.lines().filter(|l| l.starts_with("build ")).collect();
        let mut wanted: Vec<String> = relay
            .iter()
            .map(|musl| format!("build --locked --release -p {RELAY} --target {musl}"))
            .collect();
        wanted.push(format!("build --locked --release --bins --target {triple}"));
        assert_eq!(calls, wanted, "{triple}");
    }
    Ok(())
}

// The gate's dist-build and dist jobs.

const DIST_DUE: &str = "needs.plan.outputs.run == 'true' && needs.plan.outputs.reuse != 'true' \
    && needs.plan.outputs.own == 'true'";

fn gate() -> Result<YamlOwned> {
    let path = workspace_root()?.join(".github/workflows/gate.yaml");
    let text = fs::read_to_string(&path)?;
    YamlOwned::load_from_str(&text)?
        .into_iter()
        .next()
        .context("gate.yaml holds a YAML document")
}

fn job<'a>(workflow: &'a YamlOwned, name: &str) -> Result<&'a YamlOwned> {
    workflow
        .as_mapping_get("jobs")
        .and_then(|jobs| jobs.as_mapping_get(name))
        .with_context(|| format!("gate.yaml has job {name}"))
}

fn text<'a>(node: &'a YamlOwned, key: &str) -> Option<&'a str> {
    node.as_mapping_get(key).and_then(YamlOwned::as_str)
}

fn steps(job: &YamlOwned) -> Result<&[YamlOwned]> {
    job.as_mapping_get("steps")
        .and_then(YamlOwned::as_sequence)
        .map(Vec::as_slice)
        .context("the job has a steps list")
}

/// The position of the first step whose name or id is `key`, or which uses
/// the action `key` at a pinned version.
fn position(job: &YamlOwned, key: &str) -> Result<usize> {
    let action = format!("{key}@");
    steps(job)?
        .iter()
        .position(|step| {
            text(step, "name") == Some(key)
                || text(step, "id") == Some(key)
                || text(step, "uses").is_some_and(|uses| uses.starts_with(&action))
        })
        .with_context(|| format!("the job has a step {key}"))
}

fn step<'a>(job: &'a YamlOwned, key: &str) -> Result<&'a YamlOwned> {
    let index = position(job, key)?;
    steps(job)?.get(index).context("the step exists")
}

/// The key and value pairs of the mapping `node`, both as strings.
fn pairs(node: &YamlOwned) -> Result<BTreeMap<&str, &str>> {
    node.as_mapping()
        .context("a mapping")?
        .iter()
        .map(|(key, value)| {
            Ok((
                key.as_str().context("a string key")?,
                value.as_str().context("a string value")?,
            ))
        })
        .collect()
}

/// Every `uses` value of every step of every job.
fn every_uses(workflow: &YamlOwned) -> Result<Vec<&str>> {
    let jobs = workflow
        .as_mapping_get("jobs")
        .and_then(YamlOwned::as_mapping)
        .context("gate.yaml has jobs")?;
    let mut found = Vec::new();
    for job in jobs.values() {
        found.extend(steps(job)?.iter().filter_map(|step| text(step, "uses")));
    }
    Ok(found)
}

#[test]
fn gate_dist_job_shape_builds_the_four_pinned_platforms() -> Result<()> {
    let gate = gate()?;
    let build = job(&gate, "dist-build")?;
    assert_eq!(text(build, "if"), Some(DIST_DUE));
    let rows: Vec<(&str, &str)> = build
        .as_mapping_get("strategy")
        .and_then(|strategy| strategy.as_mapping_get("matrix"))
        .and_then(|matrix| matrix.as_mapping_get("include"))
        .and_then(YamlOwned::as_sequence)
        .context("dist-build has a target matrix")?
        .iter()
        .map(|row| {
            let pairs = pairs(row)?;
            assert_eq!(pairs.len(), 2, "{pairs:?}");
            Ok((
                *pairs.get("target").context("a target")?,
                *pairs.get("os").context("an os")?,
            ))
        })
        .collect::<Result<_>>()?;
    assert_eq!(
        rows,
        [
            ("x86_64-unknown-linux-gnu", "ubuntu-24.04"),
            ("aarch64-unknown-linux-gnu", "ubuntu-24.04-arm"),
            ("aarch64-apple-darwin", "macos-15"),
            ("x86_64-pc-windows-msvc", "windows-2025"),
        ]
    );
    let triples: Vec<&str> = PLATFORMS.iter().map(|p| p.triple).collect();
    let built: Vec<&str> = rows.iter().map(|(target, _)| *target).collect();
    assert_eq!(built, triples, "the matrix is the platform map");

    assert!(position(build, "build")? < position(build, "binaries")?);
    assert!(position(build, "binaries")? < position(build, "actions/upload-artifact")?);
    assert_eq!(
        text(step(build, "binaries")?, "run"),
        Some("just dist-binaries \"$TARGET\" out")
    );
    let upload = step(build, "actions/upload-artifact")?
        .as_mapping_get("with")
        .context("upload inputs")?;
    assert_eq!(text(upload, "path"), Some("out/"));
    Ok(())
}

#[test]
fn gate_dist_job_shape_assembles_attests_and_uploads_the_release_files() -> Result<()> {
    let gate = gate()?;
    let dist = job(&gate, "dist")?;
    let needs: Vec<&str> = dist
        .as_mapping_get("needs")
        .and_then(YamlOwned::as_sequence)
        .context("dist needs a list")?
        .iter()
        .filter_map(YamlOwned::as_str)
        .collect();
    assert_eq!(needs, ["plan", "dist-build"]);
    assert_eq!(text(dist, "if"), Some(DIST_DUE));
    assert_eq!(
        pairs(dist.as_mapping_get("permissions").context("permissions")?)?,
        BTreeMap::from([
            ("contents", "read"),
            ("id-token", "write"),
            ("attestations", "write"),
        ])
    );

    // The files exist before the manifest lists them, and the sums cover
    // the manifest before the attestation covers the sums.
    let order = [
        "actions/download-artifact",
        "npm packages",
        "installers",
        "manifest",
        "sums",
        "actions/attest",
        "actions/upload-artifact",
    ];
    let indexes = order
        .iter()
        .map(|key| position(dist, key))
        .collect::<Result<Vec<_>>>()?;
    assert!(indexes.is_sorted(), "{order:?} at {indexes:?}");

    let download = step(dist, "actions/download-artifact")?
        .as_mapping_get("with")
        .context("download inputs")?;
    assert_eq!(text(download, "path"), Some("build"));
    assert_eq!(
        download
            .as_mapping_get("merge-multiple")
            .and_then(YamlOwned::as_bool),
        Some(true)
    );
    let npm = text(step(dist, "npm packages")?, "run").context("npm packages script")?;
    assert!(
        npm.contains("just npm-stage --version \"$VERSION\" --binaries build "),
        "{npm}"
    );
    assert!(npm.contains("--pack-destination dist"), "{npm}");
    assert_eq!(
        text(step(dist, "installers")?, "run"),
        Some("cp scripts/install.sh scripts/install.ps1 dist/")
    );
    let manifest = text(step(dist, "manifest")?, "run").context("manifest script")?;
    assert!(
        manifest.starts_with("just dist-manifest --dir dist "),
        "{manifest}"
    );
    for option in [
        "--sha \"$SHA\"",
        "--tree \"$TREE\"",
        "--version \"$VERSION\"",
        "--repository \"$GITHUB_REPOSITORY\"",
        "--run-id \"$GITHUB_RUN_ID\"",
        "--run-attempt \"$GITHUB_RUN_ATTEMPT\"",
    ] {
        assert!(manifest.contains(option), "{option}: {manifest}");
    }

    let attest = step(dist, "actions/attest")?
        .as_mapping_get("with")
        .context("attest inputs")?;
    assert_eq!(text(attest, "subject-checksums"), Some("dist/SHA256SUMS"));
    let upload = step(dist, "actions/upload-artifact")?
        .as_mapping_get("with")
        .context("upload inputs")?;
    assert_eq!(
        text(upload, "name"),
        Some("dist-${{ needs.plan.outputs.sha }}")
    );
    assert_eq!(text(upload, "path"), Some("dist/"));
    Ok(())
}

#[test]
fn gate_dist_job_shape_pins_every_action_to_a_full_commit() -> Result<()> {
    let pinned = Regex::new(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_./-]+@[0-9a-f]{40}$")?;
    assert!(!pinned.is_match("actions/attest@v4"));
    assert!(!pinned.is_match("actions/attest@1e69f48acb82d1966a394da916b4c1698aa569d"));
    let gate = gate()?;
    let uses = every_uses(&gate)?;
    assert!(uses.len() > 10, "{uses:?}");
    for action in uses {
        assert!(pinned.is_match(action), "{action}");
    }
    Ok(())
}

#[test]
fn gate_dist_job_shape_recipes_call_the_dist_verbs() -> Result<()> {
    let justfile = fs::read_to_string(workspace_root()?.join("justfile"))?;
    for (head, body) in [
        ("npm-stage *args:", "cargo xtask npm-stage \"$@\""),
        ("dist-manifest *args:", "cargo xtask dist-manifest \"$@\""),
    ] {
        let recipe = format!("\n{head}\n    {body}\n");
        assert!(justfile.contains(&recipe), "{recipe}");
    }
    assert!(!recipe_lines("dist-binaries target out:")?.is_empty());

    // No plain archive is packed anywhere on the way to the dist folder.
    let gate = fs::read_to_string(workspace_root()?.join(".github/workflows/gate.yaml"))?;
    for (file, text) in [("justfile", &justfile), ("gate.yaml", &gate)] {
        for needle in ["dist-archive", "--archives", ".tar.gz", ".zip"] {
            assert!(!text.contains(needle), "{file} names {needle}");
        }
    }
    Ok(())
}

/// Runs the dist job's sums step under bash in `cwd`.
#[cfg(unix)]
fn run_sums(cwd: &Path) -> Result<Output> {
    let gate = gate()?;
    let script = text(step(job(&gate, "dist")?, "sums")?, "run").context("the sums script")?;
    Command::new("bash")
        .args([
            "--noprofile",
            "--norc",
            "-e",
            "-o",
            "pipefail",
            "-c",
            script,
        ])
        .current_dir(cwd)
        .output()
        .context("run bash")
}

#[cfg(unix)]
#[test]
fn gate_dist_job_shape_sums_list_every_file_and_the_manifest() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let dist = scratch.path().join("dist");
    fs::create_dir(&dist)?;
    let files = [
        ("elementarno-eawf-linux-x64-0.1.0-dev.1.tgz", "binaries"),
        ("elementarno-eawf-0.1.0-dev.1.tgz", "tarball"),
        ("install.sh", "script"),
    ];
    for (name, contents) in files {
        fs::write(dist.join(name), contents)?;
    }

    // Without the manifest the step fails, so no attestation omits it.
    let output = run_sums(scratch.path())?;
    assert_ne!(output.status.code(), Some(0));

    fs::remove_file(dist.join("SHA256SUMS"))?;
    fs::write(dist.join("release-manifest.json"), "{}\n")?;
    let output = run_sums(scratch.path())?;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let sums = fs::read_to_string(dist.join("SHA256SUMS"))?;
    let listed: BTreeMap<&str, &str> = sums
        .lines()
        .map(|line| line.split_once("  ").context("a sha256sum line"))
        .map(|pair| pair.map(|(digest, name)| (name, digest)))
        .collect::<Result<_>>()?;
    let mut expected: BTreeMap<&str, String> = files
        .iter()
        .map(|(name, contents)| (*name, hex_sha256(contents.as_bytes())))
        .collect();
    expected.insert("release-manifest.json", hex_sha256(b"{}\n"));
    let listed: BTreeMap<&str, String> = listed
        .into_iter()
        .map(|(name, digest)| (name, digest.to_owned()))
        .collect();
    assert_eq!(listed, expected);
    Ok(())
}
