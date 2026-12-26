//! Tests of `cargo xtask npm-stage` and of the launcher `npm/eawf/bin/eawf.js`,
//! run through the built binary and through `node`, so exit statuses, staged
//! files and the launcher's pass-through are the contract under test.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result};
use eawf_release::{PLATFORMS, Platform};
use serde_json::{Value, json};
use tempfile::TempDir;

const VERSION: &str = "0.1.0-dev.1";
const REPOSITORY_URL: &str = "git+https://github.com/Elementarno9/eawf.git";

fn npm_templates() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../npm")
}

/// The bytes the fixture binary `binary` of `platform` holds; distinct per
/// platform and binary, and not valid UTF-8, so a mix-up or a text
/// conversion shows.
fn binary_bytes(platform: &Platform, binary: &str) -> Vec<u8> {
    let mut bytes = format!("{} {binary}\n", platform.triple).into_bytes();
    bytes.extend([0x00, 0xff, 0x7f, 0x80, b'\r', b'\n']);
    bytes
}

/// The binaries the package of `platform` carries: the jail relay only on
/// Linux.
fn binary_names(platform: &Platform) -> &'static [&'static str] {
    match platform.os {
        "linux" => &["eawf", "eawfd", "eawf-hook", "eawf-jail-relay"],
        "win32" => &["eawf.exe", "eawfd.exe", "eawf-hook.exe"],
        _ => &["eawf", "eawfd", "eawf-hook"],
    }
}

/// The files of the Claude worker bundle in every platform package, by
/// their path under `bin/`.
const BUNDLE: [&str; 2] = [
    "worker-claude/worker-claude.mjs",
    "worker-claude/package-lock.json",
];

/// Writes each platform's release binaries and worker bundle into
/// `dir/<triple>/`, as the gate's dist job downloads them, leaving out the
/// file `omit` names for its triple. Each folder also holds a file npm-stage must not pick up,
/// and on Unix every binary lacks the executable bit, as artifact downloads
/// leave it.
fn write_binaries(dir: &Path, omit: Option<(&str, &str)>) -> Result<()> {
    for platform in &PLATFORMS {
        let folder = dir.join(platform.triple);
        fs::create_dir_all(folder.join("worker-claude"))?;
        for name in binary_names(platform).iter().chain(&BUNDLE) {
            if omit != Some((platform.triple, *name)) {
                let path = folder.join(name);
                fs::write(&path, binary_bytes(platform, name))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
                }
            }
        }
        fs::write(folder.join("LICENSE"), b"MIT\n")?;
    }
    Ok(())
}

struct Staging {
    _dir: TempDir,
    binaries: PathBuf,
    out: PathBuf,
}

impl Staging {
    fn new(omit: Option<(&str, &str)>) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let binaries = dir.path().join("build");
        fs::create_dir(&binaries)?;
        write_binaries(&binaries, omit)?;
        let out = dir.path().join("out");
        Ok(Self {
            _dir: dir,
            binaries,
            out,
        })
    }

    fn stage(&self, version: &str) -> Result<Output> {
        Command::new(env!("CARGO_BIN_EXE_xtask"))
            .arg("npm-stage")
            .args(["--version", version, "--binaries"])
            .arg(&self.binaries)
            .arg("--out")
            .arg(&self.out)
            .output()
            .context("run xtask npm-stage")
    }

    fn folders(&self) -> Result<BTreeSet<String>> {
        if !self.out.exists() {
            return Ok(BTreeSet::new());
        }
        fs::read_dir(&self.out)?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect()
    }
}

fn package_folder(platform: &Platform) -> &'static str {
    platform
        .package
        .strip_prefix("@elementarno/")
        .unwrap_or(platform.package)
}

fn read_json(path: &Path) -> Result<Value> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    Ok(serde_json::from_str(&text)?)
}

fn keys(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .into_iter()
        .flat_map(|object| object.keys().map(String::as_str))
        .collect()
}

#[test]
fn npm_stage_packages_writes_five_folders_with_the_pinned_fields() -> Result<()> {
    let staging = Staging::new(None)?;
    let output = staging.stage(VERSION)?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mut expected: BTreeSet<String> = PLATFORMS
        .iter()
        .map(|platform| package_folder(platform).to_owned())
        .collect();
    expected.insert("eawf".to_owned());
    assert_eq!(staging.folders()?, expected);
    assert_eq!(expected.len(), 5);

    for platform in &PLATFORMS {
        let package = read_json(
            &staging
                .out
                .join(package_folder(platform))
                .join("package.json"),
        )?;
        assert_eq!(package["name"], platform.package);
        assert_eq!(package["version"], VERSION);
        assert_eq!(package["os"], json!([platform.os]));
        assert_eq!(package["cpu"], json!([platform.cpu]));
        assert_eq!(package["license"], "MIT");
        assert_eq!(package["repository"]["url"], REPOSITORY_URL);
        assert_eq!(package["files"], json!(["bin/"]));
        let description = package["description"].as_str().unwrap_or_default();
        for name in binary_names(platform).iter().chain(&["worker-claude"]) {
            let name = name.trim_end_matches(".exe");
            assert!(description.contains(name), "{description} lacks {name}");
        }
        assert_eq!(
            keys(&package),
            BTreeSet::from([
                "cpu",
                "description",
                "files",
                "license",
                "name",
                "os",
                "repository",
                "version"
            ])
        );
    }

    let main = read_json(&staging.out.join("eawf/package.json"))?;
    assert_eq!(main["name"], "@elementarno/eawf");
    assert_eq!(main["version"], VERSION);
    assert_eq!(main["bin"], json!({"eawf": "bin/eawf.js"}));
    assert_eq!(main["license"], "MIT");
    assert_eq!(main["repository"]["url"], REPOSITORY_URL);
    let pins: serde_json::Map<String, Value> = PLATFORMS
        .iter()
        .map(|platform| (platform.package.to_owned(), Value::from(VERSION)))
        .collect();
    assert_eq!(main["optionalDependencies"], Value::Object(pins));
    assert!(main.get("dependencies").is_none());
    assert_eq!(
        fs::read(staging.out.join("eawf/bin/eawf.js"))?,
        fs::read(npm_templates().join("eawf/bin/eawf.js"))?
    );
    Ok(())
}

#[test]
fn npm_stage_packages_pin_a_stable_version_exactly() -> Result<()> {
    let staging = Staging::new(None)?;
    assert_eq!(staging.stage("1.0.0")?.status.code(), Some(0));
    let main = read_json(&staging.out.join("eawf/package.json"))?;
    for platform in &PLATFORMS {
        assert_eq!(main["optionalDependencies"][platform.package], "1.0.0");
    }
    Ok(())
}

#[test]
fn npm_stage_packages_refuses_a_version_that_is_not_semver() -> Result<()> {
    for version in ["", "v0.1.0", "0.1", "0.1.0 "] {
        let staging = Staging::new(None)?;
        let output = staging.stage(version)?;
        assert_eq!(output.status.code(), Some(2), "version {version:?}");
        assert!(staging.folders()?.is_empty());
    }
    Ok(())
}

#[test]
fn npm_stage_packages_refuses_a_package_folder_that_exists() -> Result<()> {
    let staging = Staging::new(None)?;
    fs::create_dir_all(staging.out.join("eawf-win32-x64"))?;
    let output = staging.stage(VERSION)?;
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("eawf-win32-x64"));
    Ok(())
}

#[test]
fn npm_stage_binaries_are_byte_identical_to_the_built_binaries() -> Result<()> {
    let staging = Staging::new(None)?;
    assert_eq!(staging.stage(VERSION)?.status.code(), Some(0));
    for platform in &PLATFORMS {
        let bin = staging.out.join(package_folder(platform)).join("bin");
        assert_eq!(
            names_in(&bin)?,
            binary_names(platform)
                .iter()
                .chain(&["worker-claude"])
                .map(|name| (*name).to_owned())
                .collect::<BTreeSet<_>>()
        );
        for name in binary_names(platform) {
            let path = bin.join(name);
            assert_eq!(fs::read(&path)?, binary_bytes(platform, name), "{name}");
            #[cfg(unix)]
            if platform.os != "win32" {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&path)?.permissions().mode();
                assert_eq!(mode & 0o111, 0o111, "{} is executable", path.display());
            }
        }
    }
    Ok(())
}

/// The names in the folder `dir`.
fn names_in(dir: &Path) -> Result<BTreeSet<String>> {
    fs::read_dir(dir)
        .with_context(|| format!("list {}", dir.display()))?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect()
}

#[test]
fn npm_stage_puts_the_worker_bundle_in_every_platform_package() -> Result<()> {
    let staging = Staging::new(None)?;
    let output = staging.stage(VERSION)?;
    assert_eq!(output.status.code(), Some(0));
    for platform in &PLATFORMS {
        let bin = staging.out.join(package_folder(platform)).join("bin");
        assert_eq!(
            names_in(&bin.join("worker-claude"))?,
            BTreeSet::from([
                "package-lock.json".to_owned(),
                "worker-claude.mjs".to_owned()
            ])
        );
        for name in BUNDLE {
            assert_eq!(
                fs::read(bin.join(name))?,
                binary_bytes(platform, name),
                "{} {name}",
                platform.triple
            );
        }
    }
    assert!(!staging.out.join("eawf/bin/worker-claude").exists());
    Ok(())
}

#[test]
fn npm_stage_refuses_a_missing_worker_bundle_file_and_stages_nothing() -> Result<()> {
    for platform in &PLATFORMS {
        for name in BUNDLE {
            let staging = Staging::new(Some((platform.triple, name)))?;
            let output = staging.stage(VERSION)?;
            assert_eq!(output.status.code(), Some(1), "{} {name}", platform.triple);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let missing = staging
                .binaries
                .join(platform.triple)
                .join("worker-claude")
                .join(name.trim_start_matches("worker-claude/"));
            assert!(
                stderr.contains(&format!("{} is missing", missing.display())),
                "{stderr}"
            );
            assert!(staging.folders()?.is_empty(), "nothing is staged");
        }
    }
    Ok(())
}

/// npm leaves a lockfile at a package's root out of its tarball, so the
/// tarball itself is read.
#[test]
fn npm_pack_keeps_the_worker_bundle_of_a_staged_platform_package() -> Result<()> {
    let staging = Staging::new(None)?;
    assert_eq!(staging.stage(VERSION)?.status.code(), Some(0));
    let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };
    for platform in &PLATFORMS {
        let output = Command::new(npm)
            .args(["pack", "--ignore-scripts", "--dry-run", "--json"])
            .current_dir(staging.out.join(package_folder(platform)))
            .output()
            .context("run npm, a test prerequisite")?;
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let packed: Value = serde_json::from_slice(&output.stdout)?;
        let files: BTreeSet<&str> = packed[0]["files"]
            .as_array()
            .context("npm pack lists the files")?
            .iter()
            .filter_map(|file| file["path"].as_str())
            .collect();
        for name in BUNDLE {
            let path = format!("bin/{name}");
            assert!(files.contains(path.as_str()), "{files:?} lacks {path}");
        }
    }
    Ok(())
}

#[test]
fn npm_stage_binaries_refuses_a_missing_binary() -> Result<()> {
    for (triple, binary) in [
        ("aarch64-unknown-linux-gnu", "eawfd"),
        ("x86_64-pc-windows-msvc", "eawf-hook.exe"),
        ("x86_64-unknown-linux-gnu", "eawf"),
        ("x86_64-unknown-linux-gnu", "eawf-jail-relay"),
        ("aarch64-unknown-linux-gnu", "eawf-jail-relay"),
    ] {
        let staging = Staging::new(Some((triple, binary)))?;
        let output = staging.stage(VERSION)?;
        assert_eq!(output.status.code(), Some(1), "{triple} without {binary}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let missing = staging.binaries.join(triple).join(binary);
        assert!(
            stderr.contains(&format!("{} is missing", missing.display())),
            "{stderr}"
        );
        assert!(staging.folders()?.is_empty(), "nothing is staged");
    }
    Ok(())
}

#[test]
fn npm_stage_binaries_refuses_a_missing_platform_folder() -> Result<()> {
    let staging = Staging::new(None)?;
    let triple = PLATFORMS[2].triple;
    fs::remove_dir_all(staging.binaries.join(triple))?;
    let output = staging.stage(VERSION)?;
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains(triple));
    assert!(staging.folders()?.is_empty());
    Ok(())
}

fn node(args: &[&str]) -> Result<String> {
    let output = Command::new("node")
        .args(args)
        .output()
        .context("run node, a test prerequisite")?;
    anyhow::ensure!(output.status.success(), "node {args:?} failed");
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// A `node_modules` tree holding `@elementarno/eawf` with the launcher and,
/// when `with_platform`, the platform package of the running Node, whose
/// `eawf` binary runs Node: a copy of `node.exe` on Windows, and on Unix a
/// shell script that execs Node, because a copied Node cannot find the
/// shared libraries it links by a relative path (libnode on macOS).
fn installed(with_platform: bool) -> Result<(TempDir, PathBuf, String)> {
    let dir = tempfile::tempdir()?;
    let scope = dir.path().join("node_modules/@elementarno");
    let launcher = scope.join("eawf/bin/eawf.js");
    fs::create_dir_all(scope.join("eawf/bin"))?;
    fs::copy(npm_templates().join("eawf/bin/eawf.js"), &launcher)?;
    fs::write(
        scope.join("eawf/package.json"),
        r#"{"name": "@elementarno/eawf"}"#,
    )?;
    let target = node(&["-p", "process.platform + '-' + process.arch"])?;
    let package = format!("@elementarno/eawf-{target}");
    if with_platform {
        let root = scope.join(format!("eawf-{target}"));
        fs::create_dir_all(root.join("bin"))?;
        fs::write(
            root.join("package.json"),
            format!(r#"{{"name": "{package}"}}"#),
        )?;
        let node_path = node(&["-p", "process.execPath"])?;
        #[cfg(windows)]
        fs::copy(&node_path, root.join("bin/eawf.exe"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let wrapper = root.join("bin/eawf");
            let quoted = node_path.replace('\'', r"'\''");
            fs::write(&wrapper, format!("#!/bin/sh\nexec '{quoted}' \"$@\"\n"))?;
            fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755))?;
        }
    }
    Ok((dir, launcher, package))
}

/// Run by Node as the platform binary: prints its arguments and
/// standard input as JSON, writes one line to standard error and exits 3.
const STUB: &str = r#"let input = "";
process.stdin.on("data", (chunk) => (input += chunk)).on("end", () => {
  process.stdout.write(JSON.stringify({ args: process.argv.slice(1), input }));
  process.stderr.write("stub stderr\n");
  process.exit(3);
});"#;

#[test]
fn npm_launcher_spawns_the_platform_binary_with_args_streams_and_exit_code() -> Result<()> {
    let (_dir, launcher, _) = installed(true)?;
    let mut child = Command::new("node")
        .arg(&launcher)
        .args(["-e", STUB, "--", "a b", "", "--flag=x", "-e"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .context("the launcher's stdin")?
        .write_all(b"from the test")?;
    let output = child.wait_with_output()?;
    assert_eq!(
        output.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let printed: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        printed,
        json!({"args": ["a b", "", "--flag=x", "-e"], "input": "from the test"})
    );
    assert_eq!(String::from_utf8(output.stderr)?, "stub stderr\n");
    Ok(())
}

#[test]
fn npm_launcher_spawns_nothing_and_names_a_missing_platform_package() -> Result<()> {
    let (_dir, launcher, package) = installed(false)?;
    let output = Command::new("node")
        .arg(&launcher)
        .arg("--version")
        .output()?;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains(&package), "{stderr}");
    Ok(())
}
