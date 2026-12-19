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
const LINUX_X64: &str = "x86_64-unknown-linux-gnu";
const BINARIES: [&str; 3] = ["eawf", "eawfd", "eawf-hook"];

/// The tools the script calls; each is linked into the sandbox `PATH`.
const TOOLS: [&str; 12] = [
    "awk", "curl", "grep", "gzip", "head", "mkdir", "mktemp", "mv", "rm", "sed", "tar", "tr",
];

/// The uname pairs the script accepts, with the triple each must map to.
const ACCEPTED: [(&str, &str, &str); 5] = [
    ("Linux", "x86_64", "x86_64-unknown-linux-gnu"),
    ("Linux", "amd64", "x86_64-unknown-linux-gnu"),
    ("Linux", "aarch64", "aarch64-unknown-linux-gnu"),
    ("Linux", "arm64", "aarch64-unknown-linux-gnu"),
    ("Darwin", "arm64", "aarch64-apple-darwin"),
];

/// One release platform as `crates/eawf-release` declares it.
#[derive(Debug, Clone)]
struct Platform {
    triple: String,
    archive: String,
}

/// Reads the release platform table from the `eawf-release` source, so the
/// script's platform map is checked against the one the release builds.
fn release_platforms() -> Result<Vec<Platform>> {
    let path = workspace_root().join("crates/eawf-release/src/platform.rs");
    let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let row = Regex::new(
        r#"triple: "([^"]+)",\s*package: "[^"]+",\s*os: "[^"]+",\s*cpu: "[^"]+",\s*archive: "([^"]+)""#,
    )?;
    let platforms: Vec<Platform> = row
        .captures_iter(&text)
        .map(|caps| Platform {
            triple: caps[1].to_owned(),
            archive: caps[2].to_owned(),
        })
        .collect();
    ensure!(
        platforms.len() == 4,
        "PLATFORMS has four rows, read {platforms:?}"
    );
    Ok(platforms)
}

fn platform(triple: &str) -> Result<Platform> {
    release_platforms()?
        .into_iter()
        .find(|p| p.triple == triple)
        .with_context(|| format!("PLATFORMS has no row {triple}"))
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

/// A set of fixture releases served under `/download/v<version>/` and a
/// releases API under `/api/`.
struct Fixture {
    dir: TempDir,
    routes: HashMap<String, Vec<u8>>,
}

impl Fixture {
    fn new() -> Result<Self> {
        Ok(Self {
            dir: tempfile::tempdir().context("create the temporary folder")?,
            routes: HashMap::new(),
        })
    }

    /// Adds release `version` with a real `.tar.gz` archive for each of
    /// `triples`, laid out as the gate's package step builds it, its
    /// `release-manifest.json` and its `SHA256SUMS`.
    fn release(&mut self, version: &str, triples: &[&str]) -> Result<&mut Self> {
        let mut artefacts = Vec::new();
        let mut sums = String::new();
        for triple in triples {
            let platform = platform(triple)?;
            let stage = self.dir.path().join(format!("stage-{version}-{triple}"));
            let folder = stage.join(format!("eawf-{triple}"));
            fs::create_dir_all(&folder)?;
            for bin in BINARIES {
                let path = folder.join(bin);
                fs::write(&path, fake_binary(bin, version))?;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
            }
            let archive = self.dir.path().join(&platform.archive);
            let status = Command::new("tar")
                .arg("-C")
                .arg(&stage)
                .arg("-czf")
                .arg(&archive)
                .arg(format!("eawf-{triple}"))
                .status()
                .context("start tar")?;
            ensure!(status.success(), "tar exited with {status}");
            let bytes = fs::read(&archive)?;
            let digest = sha256_hex(&bytes);
            sums.push_str(&format!("{digest}  {}\n", platform.archive));
            artefacts.push(json!({
                "name": platform.archive,
                "target": platform.triple,
                "bytes": bytes.len(),
                "sha256": digest,
            }));
            self.routes.insert(asset(version, &platform.archive), bytes);
        }
        // A Windows archive and an npm tarball beside the real archives, so
        // the manifest has the shape the gate writes.
        artefacts.push(json!({
            "name": "eawf-x86_64-pc-windows-msvc.zip",
            "target": "x86_64-pc-windows-msvc",
            "bytes": 4,
            "sha256": sha256_hex(b"zip\n"),
        }));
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
            "npm": [{
                "name": "@elementarno/eawf",
                "version": version,
                "tarball": "elementarno-eawf.tgz",
                "integrity": "sha512-AAAA",
            }],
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

/// Asserts the prefix holds exactly the three binaries of `version`, each
/// executable and byte-equal to the release's.
fn assert_installed(sandbox: &Sandbox, version: &str) -> Result<()> {
    let names: BTreeSet<String> = fs::read_dir(sandbox.prefix())?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_>>()?;
    assert_eq!(
        names,
        BINARIES.iter().map(|b| (*b).to_owned()).collect(),
        "the prefix holds the three binaries and nothing else"
    );
    for bin in BINARIES {
        let path = sandbox.prefix().join(bin);
        assert_eq!(fs::read_to_string(&path)?, fake_binary(bin, version));
        assert_ne!(fs::metadata(&path)?.permissions().mode() & 0o111, 0);
    }
    Ok(())
}

#[test]
fn install_sh_installs_the_three_binaries_from_a_fixture_release() -> Result<()> {
    let version = "0.1.0-dev.1";
    let mut fixture = Fixture::new()?;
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
    assert_installed(&sandbox, version)?;
    assert!(!sandbox.calls().exists(), "--no-setup runs no eawf setup");
    let archive = platform(LINUX_X64)?.archive;
    assert_eq!(
        server.requests(),
        [
            asset(version, "release-manifest.json"),
            asset(version, &archive),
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
    let mut fixture = Fixture::new()?;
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
    let archive = platform(LINUX_X64)?.archive;
    let fields: Vec<&str> = args.split_whitespace().collect();
    assert_eq!(fields.len(), 5, "{args:?}");
    assert_eq!(fields[..2], ["attestation", "verify"]);
    assert!(fields[2].ends_with(&format!("/{archive}")), "{args:?}");
    assert_eq!(fields[3..], ["--repo", "Elementarno9/eawf"]);
    assert_installed(&sandbox, version)
}

#[test]
fn install_sh_checksum_mismatch_exits_1_and_leaves_the_prefix_unchanged() -> Result<()> {
    let version = "0.1.0-dev.1";
    let archive = platform(LINUX_X64)?.archive;
    let mut fixture = Fixture::new()?;
    fixture.release(version, &[LINUX_X64])?;
    let bytes = fixture.body_mut(version, &archive)?;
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
            format!("checksum mismatch for {archive}; nothing installed\n")
        );
        assert_eq!(snapshot(&sandbox.prefix())?, before);
        assert!(!sandbox.calls().exists());
    }
    Ok(())
}

#[test]
fn install_sh_checksum_missing_for_the_archive_exits_1() -> Result<()> {
    let version = "0.1.0-dev.1";
    let archive = platform(LINUX_X64)?.archive;
    let mut fixture = Fixture::new()?;
    fixture.release(version, &[LINUX_X64])?;
    *fixture.body_mut(version, "SHA256SUMS")? =
        format!("{}  other.tar.gz\n", "0".repeat(64)).into_bytes();
    let server = fixture.serve()?;
    let sandbox = Sandbox::new("Linux", "x86_64")?;

    let output = sandbox.install_version(&server, version)?;

    assert_exit(&output, 1);
    assert_eq!(
        text(&output.stderr)?,
        format!("no checksum for {archive} in SHA256SUMS; nothing installed\n")
    );
    assert_eq!(snapshot(&sandbox.prefix())?, None);
    Ok(())
}

#[test]
fn install_sh_unsupported_platform_exits_1_naming_the_supported_platforms() -> Result<()> {
    let mut fixture = Fixture::new()?;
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
        .map(|p| p.triple.as_str())
        .filter(|triple| !triple.contains("windows"))
        .collect();
    let mapped: BTreeSet<&str> = ACCEPTED.iter().map(|(_, _, triple)| *triple).collect();
    assert_eq!(mapped, unix, "the script maps to every Unix release triple");

    let mut fixture = Fixture::new()?;
    fixture.release(version, &unix.iter().copied().collect::<Vec<_>>())?;
    let server = fixture.serve()?;
    for (os, arch, triple) in ACCEPTED {
        let sandbox = Sandbox::new(os, arch)?;
        let seen = server.requests().len();
        let output = sandbox.install_version(&server, version)?;
        assert_exit(&output, 0);
        assert_installed(&sandbox, version)?;
        let archive = platform(triple)?.archive;
        assert_eq!(
            server.requests()[seen + 1],
            asset(version, &archive),
            "{os} {arch} fetches the {triple} archive"
        );
    }
    Ok(())
}

/// Releases 0.1.0-dev.1, 0.2.0 (latest), 0.3.0-dev.9 and 0.3.0-dev.10, a
/// draft 0.4.0 that `next` must skip, and the releases API over them.
fn channel_fixture() -> Result<Fixture> {
    let mut fixture = Fixture::new()?;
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
    assert_installed(&sandbox, "0.2.0")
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
    assert_installed(&sandbox, "0.3.0-dev.10")
}

#[test]
fn install_sh_channel_resolution_next_is_never_older_than_latest() -> Result<()> {
    let mut fixture = Fixture::new()?;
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
    assert_installed(&sandbox, "0.1.0-dev.1")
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
