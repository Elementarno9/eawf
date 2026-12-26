//! Tests of `scripts/install.sh`, run under `/bin/sh` against releases
//! served from a loopback HTTP server the test owns, so no test reaches the
//! network. The script sees a `PATH` holding only the tools it needs and a
//! `uname` shim, which fixes the platform it detects and keeps any `gh` of
//! the machine out of reach.
#![cfg(unix)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde_json::json;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const SUPPORTED: &str = "linux x86_64, linux arm64, macos arm64, windows x86_64";
const LINUX_X64: &str = "linux-x64";
const BINARIES: [&str; 3] = ["eawf", "eawfd", "eawf-hook"];
const RELAY: &str = "eawf-jail-relay";

/// The binaries the platform package `platform` carries: the jail relay
/// only on Linux.
fn shipped(platform: &str) -> Vec<&'static str> {
    let mut bins = BINARIES.to_vec();
    if platform.starts_with("linux-") {
        bins.push(RELAY);
    }
    bins
}

/// The folder of the Claude worker bundle and its files.
const BUNDLE_DIR: &str = "worker-claude";
const BUNDLE: [&str; 2] = [
    "worker-claude/worker-claude.mjs",
    "worker-claude/package-lock.json",
];

/// The bytes the bundle file `file` holds in a release at `version`.
fn bundle_text(file: &str, version: &str) -> String {
    format!("{file} {version}\n")
}

/// Gives the files under `package/bin` for a platform name.
type Files = fn(&str) -> Vec<&'static str>;

/// The files the platform package `platform` carries under `package/bin`.
fn shipped_files(platform: &str) -> Vec<&'static str> {
    let mut files = shipped(platform);
    files.extend(BUNDLE);
    files
}

/// The tools the script calls; each is linked into the sandbox `PATH`.
const TOOLS: [&str; 12] = [
    "awk", "curl", "grep", "gzip", "head", "mkdir", "mktemp", "mv", "rm", "sed", "tar", "tr",
];

/// The uname pairs the script accepts, with the npm platform each must map to.
const ACCEPTED: [(&str, &str, &str); 5] = [
    ("Linux", "x86_64", "linux-x64"),
    ("Linux", "amd64", "linux-x64"),
    ("Linux", "aarch64", "linux-arm64"),
    ("Linux", "arm64", "linux-arm64"),
    ("Darwin", "arm64", "darwin-arm64"),
];

/// The npm package of the launcher, which carries no binaries.
const MAIN_PACKAGE: &str = "@elementarno/eawf";

/// One release platform as `crates/eawf-release` declares it.
#[derive(Debug, Clone)]
struct Platform {
    /// The npm platform name, `<os>-<cpu>`.
    name: String,
    /// The npm package that carries the platform's binaries.
    package: String,
    /// The Rust target triple, which the release manifest names as the
    /// target of the platform's tarball.
    triple: String,
}

impl Platform {
    /// The file name `npm pack` gives the package's tarball at `version`.
    fn tarball(&self, version: &str) -> String {
        tarball_name(&self.package, version)
    }
}

/// The file name `npm pack` gives the tarball of `package` at `version`.
fn tarball_name(package: &str, version: &str) -> String {
    format!(
        "{}-{version}.tgz",
        package.trim_start_matches('@').replace('/', "-")
    )
}

/// Reads the release platform table from the `eawf-release` source, so the
/// script's platform map is checked against the one the release builds.
fn release_platforms() -> Result<Vec<Platform>> {
    let path = workspace_root().join("crates/eawf-release/src/platform.rs");
    let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let row = Regex::new(
        r#"triple: "([^"]+)",\s*package: "([^"]+)",\s*os: "([^"]+)",\s*cpu: "([^"]+)""#,
    )?;
    let mut platforms = Vec::new();
    for caps in row.captures_iter(&text) {
        let name = format!("{}-{}", &caps[3], &caps[4]);
        ensure!(
            caps[2] == format!("{MAIN_PACKAGE}-{name}"),
            "package {} is not named after {name}",
            &caps[2]
        );
        platforms.push(Platform {
            name,
            package: caps[2].to_owned(),
            triple: caps[1].to_owned(),
        });
    }
    ensure!(
        platforms.len() == 4,
        "PLATFORMS has four rows, read {platforms:?}"
    );
    Ok(platforms)
}

fn platform(name: &str) -> Result<Platform> {
    release_platforms()?
        .into_iter()
        .find(|p| p.name == name)
        .with_context(|| format!("PLATFORMS has no row {name}"))
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A loopback HTTP server answering GET requests from a fixed map of
/// request targets (path and query) to bodies; any other target is a 404.
/// It records every target it was asked for and stops on drop.
struct Server {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Server {
    fn start(routes: HashMap<String, Vec<u8>>) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").context("bind a loopback port")?;
        let addr = listener.local_addr()?;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let handle = {
            let requests = Arc::clone(&requests);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Ok(stream) = stream {
                        let _ = serve(stream, &routes, &requests);
                    }
                }
            })
        };
        Ok(Self {
            addr,
            requests,
            stop,
            handle: Some(handle),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn requests(&self) -> Vec<String> {
        self.requests
            .lock()
            .map(|requests| requests.clone())
            .unwrap_or_default()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve(
    stream: TcpStream,
    routes: &HashMap<String, Vec<u8>>,
    requests: &Mutex<Vec<String>>,
) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(&stream);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let target = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    let mut header = String::new();
    while reader.read_line(&mut header)? > 2 {
        header.clear();
    }
    if let Ok(mut requests) = requests.lock() {
        requests.push(target.clone());
    }
    let mut writer = &stream;
    match routes.get(&target) {
        Some(body) => {
            write!(
                writer,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )?;
            writer.write_all(body)?;
        }
        None => write!(
            writer,
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )?,
    }
    writer.flush()?;
    Ok(())
}

/// The fake binaries of a release: each prints its name and version;
/// `eawf` with any argument but `--version` records the call, so a test can
/// see whether the installer ran `eawf setup`.
fn fake_binary(bin: &str, version: &str) -> String {
    format!(
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo \"{bin} {version}\"; exit 0; fi\n\
         echo \"$*\" >> \"$EAWF_FAKE_CALLS\"\n"
    )
}

/// An `npm pack` tarball of the platform package `package` at `version`
/// holding `shipped` under `package/bin`: a bundle file with mode 0644, any
/// other a program with mode 0755, as npm packs them.
fn npm_tarball(package: &str, version: &str, shipped: &[&str]) -> Result<Vec<u8>> {
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut tar = tar::Builder::new(gzip);
    let manifest = serde_json::to_vec_pretty(&json!({"name": package, "version": version}))?;
    let mut files = vec![("package/package.json".to_owned(), manifest, 0o644)];
    for name in shipped {
        let (text, mode) = if BUNDLE.contains(name) {
            (bundle_text(name, version), 0o644)
        } else {
            (fake_binary(name, version), 0o755)
        };
        files.push((format!("package/bin/{name}"), text.into_bytes(), mode));
    }
    for (path, bytes, mode) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(u64::try_from(bytes.len())?);
        header.set_mode(mode);
        tar.append_data(&mut header, path, bytes.as_slice())?;
    }
    Ok(tar.into_inner()?.finish()?)
}

/// A set of fixture releases served under `/download/v<version>/` and a
/// releases API under `/api/`.
struct Fixture {
    routes: HashMap<String, Vec<u8>>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            routes: HashMap::new(),
        }
    }

    /// Adds release `version` with a real npm tarball of the platform
    /// package of each of `platforms`, its `release-manifest.json` and its
    /// `SHA256SUMS`.
    fn release(&mut self, version: &str, platforms: &[&str]) -> Result<&mut Self> {
        self.release_with(version, platforms, shipped_files)
    }

    /// Adds release `version` as [`Fixture::release`] does, with the
    /// files `files` gives for a platform name in that platform's tarball.
    fn release_with(
        &mut self,
        version: &str,
        platforms: &[&str],
        files: Files,
    ) -> Result<&mut Self> {
        // The launcher package and the Windows package are listed but not
        // served, so the manifest has the shape the gate writes, with the
        // launcher's entry first as its tarball name sorts first. A
        // platform tarball's target is its triple, the launcher's `npm`.
        let windows = platform("win32-x64")?;
        let mut tarballs = vec![
            (
                MAIN_PACKAGE.to_owned(),
                "npm".to_owned(),
                b"launcher\n".to_vec(),
                false,
            ),
            (
                windows.package,
                windows.triple,
                b"windows\n".to_vec(),
                false,
            ),
        ];
        for name in platforms {
            let Platform {
                package, triple, ..
            } = platform(name)?;
            let bytes = npm_tarball(&package, version, &files(name))?;
            tarballs.push((package, triple, bytes, true));
        }
        let mut artefacts = Vec::new();
        let mut npm = Vec::new();
        let mut sums = String::new();
        for (package, target, bytes, served) in tarballs {
            let tarball = tarball_name(&package, version);
            let digest = sha256_hex(&bytes);
            sums.push_str(&format!("{digest}  {tarball}\n"));
            artefacts.push(json!({
                "name": tarball,
                "target": target,
                "bytes": bytes.len(),
                "sha256": digest,
            }));
            npm.push(json!({
                "name": package,
                "version": version,
                "tarball": tarball,
                "integrity": "sha512-AAAA",
            }));
            if served {
                self.routes.insert(asset(version, &tarball), bytes);
            }
        }
        let channel = if version.contains('-') {
            "prerelease"
        } else {
            "stable"
        };
        let manifest = json!({
            "schema": "eawf.release-manifest/1",
            "repository": "Elementarno9/eawf",
            "version": version,
            "channel": channel,
            "sha": "1".repeat(40),
            "tree": "2".repeat(40),
            "milestone": null,
            "seal_sha256": null,
            "gate": {"workflow": "gate.yaml", "run_id": 1, "run_attempt": 1},
            "artefacts": artefacts,
            "npm": npm,
        });
        self.routes.insert(
            asset(version, "release-manifest.json"),
            serde_json::to_vec_pretty(&manifest)?,
        );
        self.routes
            .insert(asset(version, "SHA256SUMS"), sums.into_bytes());
        Ok(self)
    }

    fn api(&mut self, path: &str, body: String) -> &mut Self {
        self.routes.insert(format!("/api{path}"), body.into_bytes());
        self
    }

    fn body_mut(&mut self, version: &str, name: &str) -> Result<&mut Vec<u8>> {
        self.routes
            .get_mut(&asset(version, name))
            .with_context(|| format!("no asset {name} in release {version}"))
    }

    fn serve(&self) -> Result<Server> {
        Server::start(self.routes.clone())
    }
}

fn asset(version: &str, name: &str) -> String {
    format!("/download/v{version}/{name}")
}

/// A release object of the GitHub releases API, with the nested objects
/// whose keys a text reader must not confuse with the release's own.
fn api_release(tag: &str, draft: bool, prerelease: bool) -> serde_json::Value {
    json!({
        "id": 1,
        "name": format!("Eä {tag}"),
        "tag_name": tag,
        "draft": draft,
        "prerelease": prerelease,
        "author": {"login": "fixture", "id": 2},
        "assets": [{"name": "SHA256SUMS", "uploader": {"login": "fixture"}}],
        "body": "notes with a quoted \"tag_name\": \"v9.9.9\" inside",
    })
}

/// The machine the script runs on: an empty home, a temporary folder, the
/// sandbox `PATH` and a `uname` shim.
struct Sandbox {
    dir: TempDir,
}

impl Sandbox {
    fn new(os: &str, arch: &str) -> Result<Self> {
        let sandbox = Self {
            dir: tempfile::tempdir().context("create the temporary folder")?,
        };
        let bin = sandbox.bin();
        for folder in [bin.clone(), sandbox.home(), sandbox.tmp()] {
            fs::create_dir_all(folder)?;
        }
        for tool in TOOLS {
            let found = which(tool).with_context(|| format!("{tool} is on PATH"))?;
            std::os::unix::fs::symlink(found, bin.join(tool))?;
        }
        let sums: Vec<_> = ["sha256sum", "shasum"]
            .into_iter()
            .filter_map(|tool| which(tool).map(|found| (tool, found)))
            .collect();
        ensure!(!sums.is_empty(), "sha256sum or shasum is on PATH");
        for (tool, found) in sums {
            std::os::unix::fs::symlink(found, bin.join(tool))?;
        }
        sandbox.shim(
            "uname",
            &format!(
                "#!/bin/sh\ncase $1 in -s) echo {os} ;; -m) echo {arch} ;; *) exit 1 ;; esac\n"
            ),
        )?;
        Ok(sandbox)
    }

    fn bin(&self) -> PathBuf {
        self.dir.path().join("bin")
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn tmp(&self) -> PathBuf {
        self.dir.path().join("tmp")
    }

    fn calls(&self) -> PathBuf {
        self.dir.path().join("calls")
    }

    fn prefix(&self) -> PathBuf {
        self.dir.path().join("prefix")
    }

    fn shim(&self, name: &str, script: &str) -> Result<()> {
        let path = self.bin().join(name);
        fs::write(&path, script)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    /// Runs the script with `args` against `server`.
    fn install(&self, server: &Server, args: &[&str]) -> Result<Output> {
        Command::new("/bin/sh")
            .arg(workspace_root().join("scripts/install.sh"))
            .args(args)
            .env_clear()
            .env("PATH", self.bin())
            .env("HOME", self.home())
            .env("TMPDIR", self.tmp())
            .env("SHELL", "/bin/bash")
            .env("LC_ALL", "C")
            .env("EAWF_FAKE_CALLS", self.calls())
            .env("EAWF_INSTALL_BASE_URL", server.url("/download"))
            .env("EAWF_INSTALL_API_URL", server.url("/api"))
            .stdin(Stdio::null())
            .output()
            .context("start /bin/sh")
    }

    /// Installs `version` into the sandbox prefix with setup off.
    fn install_version(&self, server: &Server, version: &str) -> Result<Output> {
        let prefix = self.prefix().display().to_string();
        self.install(
            server,
            &["--version", version, "--prefix", &prefix, "--no-setup"],
        )
    }
}

fn which(tool: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(tool))
        .find(|path| path.is_file())
}

/// Every file and folder under `root` with the bytes of each file, or
/// `None` when `root` does not exist.
fn snapshot(root: &Path) -> Result<Option<BTreeMap<PathBuf, Option<Vec<u8>>>>> {
    if !root.exists() {
        return Ok(None);
    }
    let mut entries = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            let relative = path.strip_prefix(root)?.to_path_buf();
            if path.is_dir() {
                entries.insert(relative, None);
                pending.push(path);
            } else {
                entries.insert(relative, Some(fs::read(&path)?));
            }
        }
    }
    Ok(Some(entries))
}

fn text(bytes: &[u8]) -> Result<String> {
    Ok(String::from_utf8(bytes.to_vec())?)
}

fn assert_exit(output: &Output, code: i32) {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
}

/// Asserts the prefix holds exactly the binaries and the worker bundle the
/// package of `platform` carries at `version`, byte-equal to the release's,
/// and each binary executable.
fn assert_installed(sandbox: &Sandbox, platform: &str, version: &str) -> Result<()> {
    let bins = shipped(platform);
    let names: BTreeSet<String> = fs::read_dir(sandbox.prefix())?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_>>()?;
    assert_eq!(
        names,
        bins.iter()
            .chain(&[BUNDLE_DIR])
            .map(|name| (*name).to_owned())
            .collect(),
        "the prefix holds what the platform's package ships and nothing else"
    );
    let bundle = snapshot(&sandbox.prefix().join(BUNDLE_DIR))?;
    let wanted = BUNDLE
        .iter()
        .map(|file| {
            let name = file.trim_start_matches("worker-claude/");
            (
                PathBuf::from(name),
                Some(bundle_text(file, version).into_bytes()),
            )
        })
        .collect();
    assert_eq!(
        bundle,
        Some(wanted),
        "the bundle is whole and of one version"
    );
    for bin in bins {
        let path = sandbox.prefix().join(bin);
        assert_eq!(fs::read_to_string(&path)?, fake_binary(bin, version));
        assert_ne!(fs::metadata(&path)?.permissions().mode() & 0o111, 0);
    }
    Ok(())
}

#[test]
fn install_sh_fixture_manifest_names_each_platform_tarball_by_its_triple() -> Result<()> {
    let version = "0.1.0-dev.1";
    let mut fixture = Fixture::new();
    fixture.release(version, &[LINUX_X64])?;
    let manifest: serde_json::Value =
        serde_json::from_slice(fixture.body_mut(version, "release-manifest.json")?)?;
    let targets: Vec<(String, String)> = manifest["artefacts"]
        .as_array()
        .context("the manifest lists artefacts")?
        .iter()
        .map(|artefact| {
            (
                artefact["name"].as_str().unwrap_or_default().to_owned(),
                artefact["target"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    let mut wanted = vec![(tarball_name(MAIN_PACKAGE, version), "npm".to_owned())];
    for package in [platform("win32-x64")?.package, platform(LINUX_X64)?.package] {
        let triple = eawf_release::PLATFORMS
            .iter()
            .find(|row| row.package == package)
            .context("a release platform")?
            .triple;
        wanted.push((tarball_name(&package, version), triple.to_owned()));
    }
    assert_eq!(targets, wanted);
    Ok(())
}

#[test]
fn install_sh_installs_the_binaries_from_a_fixture_release() -> Result<()> {
    let version = "0.1.0-dev.1";
    let mut fixture = Fixture::new();
    fixture.release(version, &[LINUX_X64])?;
    let server = fixture.serve()?;
    let sandbox = Sandbox::new("Linux", "x86_64")?;

    let output = sandbox.install_version(&server, version)?;

    assert_exit(&output, 0);
    let stdout = text(&output.stdout)?;
    let prefix = sandbox.prefix().display().to_string();
    assert_eq!(
        stdout,
        format!(
            "build attestation not checked: gh not found\neawf {version}\n\
             {prefix} is not on PATH; add this line to ~/.bashrc:\n  export PATH=\"{prefix}:$PATH\"\n"
        )
    );
    assert_installed(&sandbox, LINUX_X64, version)?;
    assert!(!sandbox.calls().exists(), "--no-setup runs no eawf setup");
    let tarball = platform(LINUX_X64)?.tarball(version);
    assert_eq!(
        server.requests(),
        [
            asset(version, "release-manifest.json"),
            asset(version, &tarball),
            asset(version, "SHA256SUMS"),
        ]
    );
    assert_eq!(
        fs::read_dir(sandbox.tmp())?.count(),
        0,
        "the download folder is removed"
    );
    Ok(())
}

#[test]
fn install_sh_installs_after_gh_verifies_the_build_attestation() -> Result<()> {
    let version = "0.1.0-dev.1";
    let mut fixture = Fixture::new();
    fixture.release(version, &[LINUX_X64])?;
    let server = fixture.serve()?;
    let sandbox = Sandbox::new("Linux", "x86_64")?;
    let gh_args = sandbox.dir.path().join("gh-args");
    sandbox.shim(
        "gh",
        &format!("#!/bin/sh\necho \"$*\" > '{}'\n", gh_args.display()),
    )?;

    let output = sandbox.install_version(&server, version)?;

    assert_exit(&output, 0);
    assert!(!text(&output.stdout)?.contains("build attestation not checked"));
    let args = fs::read_to_string(&gh_args)?;
    let tarball = platform(LINUX_X64)?.tarball(version);
    let fields: Vec<&str> = args.split_whitespace().collect();
    assert_eq!(fields.len(), 5, "{args:?}");
    assert_eq!(fields[..2], ["attestation", "verify"]);
    assert!(fields[2].ends_with(&format!("/{tarball}")), "{args:?}");
    assert_eq!(fields[3..], ["--repo", "Elementarno9/eawf"]);
    assert_installed(&sandbox, LINUX_X64, version)
}

#[test]
fn install_sh_checksum_mismatch_exits_1_and_leaves_the_prefix_unchanged() -> Result<()> {
    let version = "0.1.0-dev.1";
    let tarball = platform(LINUX_X64)?.tarball(version);
    let mut fixture = Fixture::new();
    fixture.release(version, &[LINUX_X64])?;
    let bytes = fixture.body_mut(version, &tarball)?;
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x01;
    let server = fixture.serve()?;

    // An existing install and a file of the operator's, and a prefix that
    // does not exist yet: neither may change.
    let sandbox = Sandbox::new("Linux", "x86_64")?;
    fs::create_dir_all(sandbox.prefix().join("sub"))?;
    fs::write(sandbox.prefix().join("eawf"), "old eawf\n")?;
    fs::write(sandbox.prefix().join("sub/notes.txt"), "keep\n")?;
    let fresh = Sandbox::new("Linux", "x86_64")?;

    for sandbox in [&sandbox, &fresh] {
        let before = snapshot(&sandbox.prefix())?;
        let output = sandbox.install_version(&server, version)?;
        assert_exit(&output, 1);
        assert_eq!(
            text(&output.stderr)?,
            format!("checksum mismatch for {tarball}; nothing installed\n")
        );
        assert_eq!(snapshot(&sandbox.prefix())?, before);
        assert!(!sandbox.calls().exists());
    }
    Ok(())
}

#[test]
fn install_sh_checksum_missing_for_the_tarball_exits_1() -> Result<()> {
    let version = "0.1.0-dev.1";
    let tarball = platform(LINUX_X64)?.tarball(version);
    let mut fixture = Fixture::new();
    fixture.release(version, &[LINUX_X64])?;
    *fixture.body_mut(version, "SHA256SUMS")? =
        format!("{}  other.tgz\n", "0".repeat(64)).into_bytes();
    let server = fixture.serve()?;
    let sandbox = Sandbox::new("Linux", "x86_64")?;

    let output = sandbox.install_version(&server, version)?;

    assert_exit(&output, 1);
    assert_eq!(
        text(&output.stderr)?,
        format!("no checksum for {tarball} in SHA256SUMS; nothing installed\n")
    );
    assert_eq!(snapshot(&sandbox.prefix())?, None);
    Ok(())
}

#[test]
fn install_sh_refuses_a_release_without_the_platform_package() -> Result<()> {
    let version = "0.1.0-dev.1";
    let mut fixture = Fixture::new();
    fixture.release(version, &[LINUX_X64])?;
    let server = fixture.serve()?;
    let sandbox = Sandbox::new("Linux", "aarch64")?;

    let output = sandbox.install_version(&server, version)?;

    assert_exit(&output, 1);
    assert_eq!(
        text(&output.stderr)?,
        format!("release v{version} has no npm package @elementarno/eawf-linux-arm64\n")
    );
    assert_eq!(server.requests(), [asset(version, "release-manifest.json")]);
    assert_eq!(snapshot(&sandbox.prefix())?, None);
    Ok(())
}

#[test]
fn install_sh_refuses_a_tarball_missing_a_binary_and_keeps_the_old_install() -> Result<()> {
    let version = "0.1.0-dev.1";
    let tarball = platform(LINUX_X64)?.tarball(version);
    let mut fixture = Fixture::new();
    fixture.release_with(version, &[LINUX_X64], |name| {
        let mut files = shipped_files(name);
        files.retain(|file| *file != "eawfd");
        files
    })?;
    let server = fixture.serve()?;
    let sandbox = Sandbox::new("Linux", "x86_64")?;
    fs::create_dir_all(sandbox.prefix())?;
    fs::write(sandbox.prefix().join("eawf"), "old eawf\n")?;
    let before = snapshot(&sandbox.prefix())?;

    let output = sandbox.install_version(&server, version)?;

    assert_exit(&output, 1);
    assert_eq!(
        text(&output.stderr)?,
        format!("tarball {tarball} has no package/bin/eawfd; nothing installed\n")
    );
    assert_eq!(snapshot(&sandbox.prefix())?, before);
    Ok(())
}

#[test]
fn install_sh_relay_is_replaced_by_an_upgrade_on_linux() -> Result<()> {
    let versions = ["0.1.0-dev.1", "0.1.0-dev.2"];
    let mut fixture = Fixture::new();
    for version in versions {
        fixture.release(version, &[LINUX_X64])?;
    }
    let server = fixture.serve()?;
    let sandbox = Sandbox::new("Linux", "x86_64")?;
    for version in versions {
        assert_exit(&sandbox.install_version(&server, version)?, 0);
        let relay = sandbox.prefix().join(RELAY);
        assert_eq!(fs::read_to_string(&relay)?, fake_binary(RELAY, version));
        assert_ne!(fs::metadata(&relay)?.permissions().mode() & 0o111, 0);
        assert_installed(&sandbox, LINUX_X64, version)?;
    }
    Ok(())
}

#[test]
fn install_sh_relay_is_not_installed_on_macos() -> Result<()> {
    let version = "0.1.0-dev.1";
    let mut fixture = Fixture::new();
    fixture.release(version, &["darwin-arm64"])?;
    let server = fixture.serve()?;
    let sandbox = Sandbox::new("Darwin", "arm64")?;
    assert_exit(&sandbox.install_version(&server, version)?, 0);
    assert!(!sandbox.prefix().join(RELAY).exists());
    assert_installed(&sandbox, "darwin-arm64", version)
}

#[test]
fn install_sh_relay_missing_from_a_linux_tarball_stops_the_install() -> Result<()> {
    let version = "0.1.0-dev.1";
    let tarball = platform(LINUX_X64)?.tarball(version);
    let mut fixture = Fixture::new();
    fixture.release_with(version, &[LINUX_X64], |_| [&BINARIES[..], &BUNDLE].concat())?;
    let server = fixture.serve()?;
    let sandbox = Sandbox::new("Linux", "x86_64")?;
    fs::create_dir_all(sandbox.prefix())?;
    fs::write(sandbox.prefix().join("eawfd"), "old eawfd\n")?;
    let before = snapshot(&sandbox.prefix())?;

    let output = sandbox.install_version(&server, version)?;

    assert_exit(&output, 1);
    assert_eq!(
        text(&output.stderr)?,
        format!("tarball {tarball} has no package/bin/{RELAY}; nothing installed\n")
    );
    assert_eq!(snapshot(&sandbox.prefix())?, before);
    Ok(())
}

#[test]
fn install_sh_worker_bundle_replaces_an_older_one_as_a_whole() -> Result<()> {
    let versions = ["0.1.0-dev.1", "0.1.0-dev.2"];
    let mut fixture = Fixture::new();
    for version in versions {
        fixture.release(version, &[LINUX_X64, "darwin-arm64"])?;
    }
    let server = fixture.serve()?;
    for (os, arch, name) in [
        ("Linux", "x86_64", LINUX_X64),
        ("Darwin", "arm64", "darwin-arm64"),
    ] {
        let sandbox = Sandbox::new(os, arch)?;
        assert_exit(&sandbox.install_version(&server, versions[0])?, 0);
        // A file only the older bundle holds must not stay beside the new.
        let left = sandbox.prefix().join(BUNDLE_DIR).join("chunk.mjs");
        fs::write(&left, "older\n")?;
        for version in [versions[1], versions[1], versions[0]] {
            assert_exit(&sandbox.install_version(&server, version)?, 0);
            assert_installed(&sandbox, name, version)?;
        }
    }
    Ok(())
}

#[test]
fn install_sh_worker_bundle_is_added_to_an_install_that_has_none() -> Result<()> {
    let version = "0.1.0-dev.2";
    let mut fixture = Fixture::new();
    fixture.release(version, &[LINUX_X64])?;
    let server = fixture.serve()?;
    let sandbox = Sandbox::new("Linux", "x86_64")?;
    fs::create_dir_all(sandbox.prefix())?;
    for bin in BINARIES {
        fs::write(sandbox.prefix().join(bin), fake_binary(bin, "0.1.0-dev.1"))?;
    }
    assert_exit(&sandbox.install_version(&server, version)?, 0);
    assert_installed(&sandbox, LINUX_X64, version)
}

#[test]
fn install_sh_worker_bundle_missing_from_the_tarball_keeps_the_old_install() -> Result<()> {
    let (old, new) = ("0.1.0-dev.1", "0.1.0-dev.2");
    let tarball = platform(LINUX_X64)?.tarball(new);
    let without: [(&str, Files); 2] = [
        (BUNDLE[0], |name| {
            [&shipped(name)[..], &BUNDLE[1..]].concat()
        }),
        (BUNDLE[1], |name| {
            [&shipped(name)[..], &BUNDLE[..1]].concat()
        }),
    ];
    for (missing, files) in without {
        let mut fixture = Fixture::new();
        fixture.release(old, &[LINUX_X64])?;
        fixture.release_with(new, &[LINUX_X64], files)?;
        let server = fixture.serve()?;
        let sandbox = Sandbox::new("Linux", "x86_64")?;
        assert_exit(&sandbox.install_version(&server, old)?, 0);
        let before = snapshot(&sandbox.prefix())?;

        let output = sandbox.install_version(&server, new)?;

        assert_exit(&output, 1);
        assert_eq!(
            text(&output.stderr)?,
            format!("tarball {tarball} has no package/bin/{missing}; nothing installed\n")
        );
        assert_eq!(snapshot(&sandbox.prefix())?, before);
    }
    Ok(())
}

/// The bundle is swapped with two moves. When the second fails, or the
/// installer is stopped after the first, the older bundle comes back and no
/// program is replaced.
#[test]
fn install_sh_worker_bundle_cut_off_between_its_moves_keeps_the_old_install() -> Result<()> {
    let (old, new) = ("0.1.0-dev.1", "0.1.0-dev.2");
    let mut fixture = Fixture::new();
    for version in [old, new] {
        fixture.release(version, &[LINUX_X64])?;
    }
    let server = fixture.serve()?;
    let mv = which("mv").context("mv is on PATH")?;
    for cut in ["exit 1", "kill -TERM $PPID; exit 0"] {
        let sandbox = Sandbox::new("Linux", "x86_64")?;
        assert_exit(&sandbox.install_version(&server, old)?, 0);
        let before = snapshot(&sandbox.prefix())?;
        // Stands in for the move of the new bundle out of the tarball only.
        fs::remove_file(sandbox.bin().join("mv"))?;
        let seen = sandbox.dir.path().join("cut");
        sandbox.shim(
            "mv",
            &format!(
                "#!/bin/sh\ncase \"$*\" in *package/bin/worker-claude\\ *) : > '{}'; {cut} ;; esac\nexec '{}' \"$@\"\n",
                seen.display(),
                mv.display()
            ),
        )?;

        let output = sandbox.install_version(&server, new)?;

        assert!(seen.exists(), "the move of the new bundle ran");
        assert_exit(&output, 1);
        assert_eq!(snapshot(&sandbox.prefix())?, before, "{cut}");
    }
    Ok(())
}

#[test]
fn install_sh_unsupported_platform_exits_1_naming_the_supported_platforms() -> Result<()> {
    let mut fixture = Fixture::new();
    fixture.release("0.1.0-dev.1", &[LINUX_X64])?;
    let server = fixture.serve()?;
    for (os, arch) in [
        ("Darwin", "x86_64"),
        ("Darwin", "aarch64"),
        ("Linux", "i686"),
        ("Linux", "armv7l"),
        ("FreeBSD", "amd64"),
        ("MINGW64_NT-10.0", "x86_64"),
    ] {
        let sandbox = Sandbox::new(os, arch)?;
        let output = sandbox.install_version(&server, "0.1.0-dev.1")?;
        assert_exit(&output, 1);
        assert_eq!(
            text(&output.stderr)?,
            format!("unsupported platform: {os} {arch}; supported: {SUPPORTED}\n")
        );
        assert_eq!(snapshot(&sandbox.prefix())?, None, "{os} {arch}");
    }
    assert!(server.requests().is_empty(), "nothing is downloaded");
    Ok(())
}

#[test]
fn install_sh_unsupported_platform_check_accepts_each_supported_uname_pair() -> Result<()> {
    let version = "0.1.0-dev.1";
    let platforms = release_platforms()?;
    let unix: BTreeSet<&str> = platforms
        .iter()
        .map(|p| p.name.as_str())
        .filter(|name| !name.starts_with("win32-"))
        .collect();
    let mapped: BTreeSet<&str> = ACCEPTED.iter().map(|(_, _, name)| *name).collect();
    assert_eq!(
        mapped, unix,
        "the script maps to every Unix release platform"
    );

    let mut fixture = Fixture::new();
    fixture.release(version, &unix.iter().copied().collect::<Vec<_>>())?;
    let server = fixture.serve()?;
    for (os, arch, name) in ACCEPTED {
        let sandbox = Sandbox::new(os, arch)?;
        let seen = server.requests().len();
        let output = sandbox.install_version(&server, version)?;
        assert_exit(&output, 0);
        assert_installed(&sandbox, name, version)?;
        let tarball = platform(name)?.tarball(version);
        assert_eq!(
            server.requests()[seen + 1],
            asset(version, &tarball),
            "{os} {arch} fetches the {name} tarball"
        );
    }
    Ok(())
}

/// Releases 0.1.0-dev.1, 0.2.0 (latest), 0.3.0-dev.9 and 0.3.0-dev.10, a
/// draft 0.4.0 that `next` must skip, and the releases API over them.
fn channel_fixture() -> Result<Fixture> {
    let mut fixture = Fixture::new();
    for version in [
        "0.1.0-dev.1",
        "0.2.0",
        "0.3.0-dev.9",
        "0.3.0-dev.10",
        "0.4.0",
    ] {
        fixture.release(version, &[LINUX_X64])?;
    }
    // One object written by hand puts tag_name before draft; serde_json
    // writes keys sorted, which puts draft first in the others.
    let listed: Vec<String> = [
        api_release("v0.4.0", true, false),
        api_release("v0.3.0-dev.9", false, true),
        api_release("v0.2.0", false, false),
        api_release("v0.1.0-dev.1", false, true),
    ]
    .iter()
    .map(serde_json::to_string_pretty)
    .collect::<Result<_, _>>()?;
    let by_hand = "{\n  \"tag_name\": \"v0.3.0-dev.10\",\n  \"name\": \"v0.3.0-dev.10\",\n  \
                   \"draft\": false,\n  \"prerelease\": true\n}";
    fixture
        .api(
            "/releases/latest",
            serde_json::to_string_pretty(&api_release("v0.2.0", false, false))?,
        )
        .api(
            "/releases?per_page=30",
            format!("[{by_hand},\n{}]", listed.join(",\n")),
        );
    Ok(fixture)
}

fn installed_version(output: &Output) -> Result<Option<String>> {
    Ok(text(&output.stdout)?
        .lines()
        .find_map(|line| line.strip_prefix("eawf ").map(str::to_owned)))
}

#[test]
fn install_sh_channel_resolution_defaults_to_the_latest_release() -> Result<()> {
    let server = channel_fixture()?.serve()?;
    let sandbox = Sandbox::new("Linux", "x86_64")?;
    let prefix = sandbox.prefix().display().to_string();

    let output = sandbox.install(&server, &["--prefix", &prefix, "--no-setup"])?;

    assert_exit(&output, 0);
    assert_eq!(installed_version(&output)?.as_deref(), Some("0.2.0"));
    assert_eq!(server.requests()[0], "/api/releases/latest");
    assert_installed(&sandbox, LINUX_X64, "0.2.0")
}

#[test]
fn install_sh_channel_resolution_next_takes_the_highest_non_draft_release() -> Result<()> {
    let server = channel_fixture()?.serve()?;
    let sandbox = Sandbox::new("Linux", "x86_64")?;
    let prefix = sandbox.prefix().display().to_string();

    let output = sandbox.install(
        &server,
        &["--channel", "next", "--prefix", &prefix, "--no-setup"],
    )?;

    assert_exit(&output, 0);
    assert_eq!(installed_version(&output)?.as_deref(), Some("0.3.0-dev.10"));
    assert_eq!(server.requests()[0], "/api/releases?per_page=30");
    assert_installed(&sandbox, LINUX_X64, "0.3.0-dev.10")
}

#[test]
fn install_sh_channel_resolution_next_is_never_older_than_latest() -> Result<()> {
    let mut fixture = Fixture::new();
    for version in ["0.3.0-dev.10", "0.3.0"] {
        fixture.release(version, &[LINUX_X64])?;
    }
    let listed = json!([
        api_release("v0.3.0-dev.10", false, true),
        api_release("v0.3.0", false, false),
        api_release("v0.2.9", false, false),
    ]);
    fixture.api("/releases?per_page=30", listed.to_string());
    let server = fixture.serve()?;
    let sandbox = Sandbox::new("Linux", "x86_64")?;
    let prefix = sandbox.prefix().display().to_string();

    let output = sandbox.install(
        &server,
        &["--channel", "next", "--prefix", &prefix, "--no-setup"],
    )?;

    assert_exit(&output, 0);
    assert_eq!(installed_version(&output)?.as_deref(), Some("0.3.0"));
    Ok(())
}

#[test]
fn install_sh_channel_resolution_version_overrides_the_channel() -> Result<()> {
    let server = channel_fixture()?.serve()?;
    let sandbox = Sandbox::new("Linux", "x86_64")?;
    let prefix = sandbox.prefix().display().to_string();

    let output = sandbox.install(
        &server,
        &[
            "--channel",
            "next",
            "--version",
            "0.1.0-dev.1",
            "--prefix",
            &prefix,
            "--no-setup",
        ],
    )?;

    assert_exit(&output, 0);
    assert_eq!(installed_version(&output)?.as_deref(), Some("0.1.0-dev.1"));
    assert!(
        server.requests().iter().all(|r| !r.starts_with("/api/")),
        "--version reads no releases API: {:?}",
        server.requests()
    );
    assert_installed(&sandbox, LINUX_X64, "0.1.0-dev.1")
}

#[test]
fn install_sh_channel_resolution_refuses_usage_errors_with_exit_1() -> Result<()> {
    let server = channel_fixture()?.serve()?;
    let sandbox = Sandbox::new("Linux", "x86_64")?;
    for (args, message) in [
        (&["--bogus"][..], "unknown option: --bogus"),
        (
            &["--channel", "beta"][..],
            "unknown channel: beta; expected latest or next",
        ),
        (&["--channel"][..], "--channel needs a value"),
        (&["--version"][..], "--version needs a value"),
        (
            &["--version", "v0.1.0"][..],
            "invalid version: v0.1.0; expected a SemVer version such as 0.1.0",
        ),
        (&["--prefix", ""][..], "--prefix needs a value"),
        (&["--no-setup", "extra"][..], "unknown option: extra"),
    ] {
        let output = sandbox.install(&server, args)?;
        assert_exit(&output, 1);
        let stderr = text(&output.stderr)?;
        assert_eq!(
            stderr.lines().collect::<Vec<_>>(),
            [
                message,
                "usage: install.sh [--channel latest|next] [--version <semver>] [--prefix <dir>] [--no-setup]",
            ],
            "{args:?}"
        );
        assert!(output.stdout.is_empty(), "{args:?}");
    }
    assert!(
        server.requests().is_empty(),
        "a usage error downloads nothing"
    );
    assert!(!sandbox.home().join(".local").exists());
    Ok(())
}
