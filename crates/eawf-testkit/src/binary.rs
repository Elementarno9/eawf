//! The `eawfd` binary a test or a perf probe runs, and the sibling
//! binaries end-to-end tests build beside the binary under test.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, PoisonError};

use serde_json::Value;

/// The variable naming the release folder that holds the shipped binaries
/// when `cargo xtask perf` runs a probe.
const PERF_BIN_DIR_VAR: &str = "EAWF_PERF_BIN_DIR";

/// The variable naming a folder of prebuilt sibling binaries, for a test
/// binary run where nothing is built, as the Windows jail check on the
/// operator's PC runs one.
const TEST_BIN_DIR_VAR: &str = "EAWF_TEST_BIN_DIR";

/// The variable in which nextest gives every test process of one run the
/// same identifier.
const RUN_ID_VAR: &str = "NEXTEST_RUN_ID";

/// Returns the path of the `eawfd` binary to run, first match wins:
///
/// 1. `eawfd` in the folder `EAWF_PERF_BIN_DIR` names, as `cargo xtask
///    perf` sets it for a probe;
/// 2. `CARGO_BIN_EXE_eawfd`, which Cargo and nextest give the tests of
///    `eawf-hub` when they run;
/// 3. a [`sibling`] of it: the prebuilt one in the folder
///    `EAWF_TEST_BIN_DIR` names, else a build into the folder of the
///    binaries under test, the folder of any `CARGO_BIN_EXE_<name>` the
///    running test has, else the folder of the running executable, as for
///    a perf probe run by hand.
///
/// # Errors
///
/// Returns `NotFound` when `EAWF_PERF_BIN_DIR` holds no `eawfd`, the
/// error of reading the running executable's path, and the errors of
/// [`sibling`].
pub fn eawfd() -> io::Result<PathBuf> {
    let name = format!("eawfd{}", std::env::consts::EXE_SUFFIX);
    if let Some(dir) = std::env::var_os(PERF_BIN_DIR_VAR) {
        let path = Path::new(&dir).join(&name);
        if !path.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{PERF_BIN_DIR_VAR} holds no {name}: {}", path.display()),
            ));
        }
        return Ok(path);
    }
    if let Some(path) = std::env::var_os("CARGO_BIN_EXE_eawfd") {
        return Ok(PathBuf::from(path));
    }
    let under_test = std::env::vars_os()
        .find(|(key, _)| key.to_string_lossy().starts_with("CARGO_BIN_EXE_"))
        .map(|(_, path)| PathBuf::from(path));
    let exe = match under_test {
        Some(path) => path,
        None => std::env::current_exe()?,
    };
    sibling("eawfd", exe.parent().unwrap_or(Path::new("")))
}

/// The outcome of each [`sibling`] build of this process, by binary name
/// and folder.
type Builds = BTreeMap<(String, PathBuf), Result<PathBuf, String>>;

/// Builds the binary `bin` of this workspace into `folder`, the profile
/// folder of the binary under test, once per nextest run and folder, and
/// returns its path; without nextest, once per process. When `EAWF_TEST_BIN_DIR` is set, nothing is built:
/// the binary is the prebuilt one in the folder it names, and `folder`
/// is not used.
///
/// # Errors
///
/// Returns the errors of [`prebuilt`] when `EAWF_TEST_BIN_DIR` is set,
/// otherwise the errors of [`once_per_run`], as `Other`. A failed build is
/// not retried in the same process.
pub fn sibling(bin: &str, folder: &Path) -> io::Result<PathBuf> {
    if let Some(dir) = std::env::var_os(TEST_BIN_DIR_VAR) {
        return prebuilt(Path::new(&dir), bin);
    }
    static BUILT: Mutex<Builds> = Mutex::new(BTreeMap::new());
    let mut built = BUILT.lock().unwrap_or_else(PoisonError::into_inner);
    built
        .entry((bin.to_owned(), folder.to_path_buf()))
        .or_insert_with(|| {
            once_per_run(
                std::env::var(RUN_ID_VAR).ok().as_deref(),
                bin,
                folder,
                || build_in(Path::new(env!("CARGO_MANIFEST_DIR")), bin, folder),
            )
            .map_err(|error| error.to_string())
        })
        .clone()
        .map_err(io::Error::other)
}

/// Returns the executable `bin` in `folder`, built by `build` unless a
/// process of the same nextest run `run` built it before; `None` always
/// builds.
///
/// On macOS Cargo removes and copies the executable of every build, also
/// of one that finds it fresh. A build per test process would take the
/// file away from the tests that start it then, and make a running hub
/// look older than its executable. The first process holds the lock of the
/// run's stamp file while it builds, and the others wait for it.
///
/// # Errors
///
/// Returns the error of opening, locking, reading or writing the stamp
/// file, and the error of `build`, after which the next process builds.
fn once_per_run(
    run: Option<&str>,
    bin: &str,
    folder: &Path,
    build: impl FnOnce() -> io::Result<PathBuf>,
) -> io::Result<PathBuf> {
    let Some(run) = run else {
        return build();
    };
    std::fs::create_dir_all(folder)?;
    let mut stamp = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(folder.join(format!(".{bin}.nextest-run")))?;
    stamp.lock()?;
    let mut built_by = String::new();
    stamp.read_to_string(&mut built_by)?;
    let path = folder.join(format!("{bin}{}", std::env::consts::EXE_SUFFIX));
    if built_by == run && path.is_file() {
        return Ok(path);
    }
    let path = build()?;
    stamp.rewind()?;
    stamp.set_len(0)?;
    stamp.write_all(run.as_bytes())?;
    Ok(path)
}

/// Returns the path of the prebuilt binary `bin` in `dir`.
///
/// # Errors
///
/// Returns `NotFound` when `dir` holds no file of that name.
fn prebuilt(dir: &Path, bin: &str) -> io::Result<PathBuf> {
    let path = dir.join(format!("{bin}{}", std::env::consts::EXE_SUFFIX));
    if !path.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{TEST_BIN_DIR_VAR} holds no {bin}: {}", path.display()),
        ));
    }
    Ok(path)
}

/// Builds the binary `bin` of the Cargo workspace holding `workspace`
/// into `folder`, the profile folder of the binary under test
/// (`<target-dir>/<profile-folder>` or
/// `<target-dir>/<triple>/<profile-folder>`), and returns its path.
///
/// The build resolves dependency features as the workspace test build
/// (`cargo test --no-run --workspace`, which nextest runs) does, so it
/// finds the binary that build linked fresh instead of re-linking it in
/// place while another test runs it: it selects the whole workspace, and
/// `--examples` turns on the features dev-dependencies enable. The
/// workspace has no examples, so that selection builds nothing more.
/// The target folder, a target triple and the profile come from
/// `folder`, so a run with its own target folder (`--target-dir`, cargo
/// llvm-cov) or `--target` builds beside the binary under test.
/// `folder`'s parent is a triple folder when its name is one of the
/// targets `rustc --print target-list` names.
///
/// # Errors
///
/// Returns the error of the build when Cargo or rustc cannot be started,
/// a failed build or one reporting no `bin` executable, and `NotFound`
/// when the built executable lies outside `folder`.
pub fn build_in(workspace: &Path, bin: &str, folder: &Path) -> io::Result<PathBuf> {
    let path = build(workspace, bin, folder).map_err(io::Error::other)?;
    if path.parent() != Some(folder) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} is not in {}", path.display(), folder.display()),
        ));
    }
    Ok(path)
}

/// Builds `bin` of the workspace holding `workspace` into `folder` with
/// the Cargo that runs this process and returns the executable Cargo
/// reports, or why there is none.
fn build(workspace: &Path, bin: &str, folder: &Path) -> Result<PathBuf, String> {
    let Destination {
        profile,
        target_dir,
        triple,
    } = destination(folder, &targets(workspace)?);
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let mut command = eawf_layout::process::command(&cargo);
    command
        .args([
            "build",
            "--locked",
            "--workspace",
            "--examples",
            "--bin",
            bin,
        ])
        .args(["--profile", profile])
        .arg("--target-dir")
        .arg(target_dir);
    if let Some(triple) = triple {
        command.args(["--target", triple]);
    }
    let output = command
        .arg("--message-format=json")
        .current_dir(workspace)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| format!("cannot start {}: {error}", cargo.to_string_lossy()))?;
    if !output.status.success() {
        return Err(format!("building {bin} exited with {}", output.status));
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|message| {
            message["reason"] == "compiler-artifact" && message["target"]["name"] == bin
        })
        .find_map(|message| message["executable"].as_str().map(PathBuf::from))
        .ok_or_else(|| format!("cargo built no {bin} executable"))
}

/// Where Cargo puts a build into a profile folder.
#[derive(Debug, PartialEq, Eq)]
struct Destination<'a> {
    /// The Cargo profile whose output folder is the profile folder.
    profile: &'a str,
    /// The `--target-dir` folder.
    target_dir: &'a Path,
    /// The `--target` triple, when the profile folder sits in a triple
    /// folder.
    triple: Option<&'a str>,
}

/// The destination of a build into `folder`, a profile folder
/// `<target-dir>/<profile-folder>` or
/// `<target-dir>/<triple>/<profile-folder>`, where `targets` lists the
/// known triples one per line.
fn destination<'a>(folder: &'a Path, targets: &str) -> Destination<'a> {
    let profile = match folder.file_name().and_then(|name| name.to_str()) {
        // Cargo writes the `test` profile, which `cargo test` and nextest
        // build with, into the `debug` folder.
        Some("debug") | None => "test",
        Some(name) => name,
    };
    let parent = folder.parent().unwrap_or(Path::new(""));
    let triple = parent
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| targets.lines().any(|target| target == *name));
    let target_dir = match triple {
        Some(_) => parent.parent().unwrap_or(parent),
        None => parent,
    };
    Destination {
        profile,
        target_dir,
        triple,
    }
}

/// The target triples the rustc of the workspace holding `workspace`
/// knows, one per line, from `$RUSTC --print target-list`.
fn targets(workspace: &Path) -> Result<String, String> {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"));
    let output = eawf_layout::process::command(&rustc)
        .args(["--print", "target-list"])
        .current_dir(workspace)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| format!("cannot start {}: {error}", rustc.to_string_lossy()))?;
    if !output.status.success() {
        return Err(format!(
            "rustc --print target-list exited with {}",
            output.status
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;
    use std::path::Path;

    use super::{Destination, destination, once_per_run, prebuilt};

    const TARGETS: &str =
        "aarch64-apple-darwin\nx86_64-pc-windows-msvc\nx86_64-unknown-linux-gnu\n";

    #[test]
    fn destination_of_a_debug_folder_is_the_test_profile_of_its_target_folder() {
        assert_eq!(
            destination(Path::new("work/target/debug"), TARGETS),
            Destination {
                profile: "test",
                target_dir: Path::new("work/target"),
                triple: None,
            }
        );
    }

    #[test]
    fn destination_of_another_profile_folder_is_the_profile_of_that_name() {
        assert_eq!(
            destination(Path::new("work/target/release"), TARGETS).profile,
            "release"
        );
    }

    #[test]
    fn destination_in_a_triple_folder_targets_that_triple_above_it() {
        assert_eq!(
            destination(
                Path::new("work/target/x86_64-unknown-linux-gnu/debug"),
                TARGETS
            ),
            Destination {
                profile: "test",
                target_dir: Path::new("work/target"),
                triple: Some("x86_64-unknown-linux-gnu"),
            }
        );
    }

    #[test]
    fn destination_in_a_target_folder_inside_another_names_no_triple() {
        assert_eq!(
            destination(Path::new("work/target/sibling-check/debug"), TARGETS),
            Destination {
                profile: "test",
                target_dir: Path::new("work/target/sibling-check"),
                triple: None,
            }
        );
    }

    #[test]
    fn destination_matches_a_triple_only_as_a_whole_line() {
        let destination = destination(Path::new("work/x86_64-unknown-linux/debug"), TARGETS);
        assert_eq!(destination.triple, None);
        assert_eq!(
            destination.target_dir,
            Path::new("work/x86_64-unknown-linux")
        );
    }

    #[test]
    fn destination_of_a_bare_profile_folder_is_the_current_folder() {
        assert_eq!(
            destination(Path::new("debug"), ""),
            Destination {
                profile: "test",
                target_dir: Path::new(""),
                triple: None,
            }
        );
    }

    #[test]
    fn a_nextest_run_builds_a_binary_once_and_the_next_run_builds_it_again() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir
            .path()
            .join(format!("eawfd{}", std::env::consts::EXE_SUFFIX));
        let mut builds = 0;
        let mut ask = |run| {
            once_per_run(run, "eawfd", dir.path(), || {
                builds += 1;
                fs::write(&path, b"")?;
                Ok(path.clone())
            })
        };
        for run in [Some("run-1"), Some("run-1"), Some("run-2"), None, None] {
            assert_eq!(ask(run)?, path);
        }
        assert_eq!(builds, 4);
        Ok(())
    }

    #[test]
    fn a_failed_build_or_a_missing_binary_is_built_again_in_the_same_run() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir
            .path()
            .join(format!("eawfd{}", std::env::consts::EXE_SUFFIX));
        let build = || {
            fs::write(&path, b"")?;
            Ok(path.clone())
        };
        let failed = once_per_run(Some("run-1"), "eawfd", dir.path(), || {
            Err(io::Error::other("the build failed"))
        });
        assert!(failed.is_err());
        assert_eq!(
            once_per_run(Some("run-1"), "eawfd", dir.path(), build)?,
            path
        );
        fs::remove_file(&path)?;
        once_per_run(Some("run-1"), "eawfd", dir.path(), build)?;
        assert!(path.is_file());
        Ok(())
    }

    #[test]
    fn prebuilt_returns_the_binary_of_that_name_in_the_folder() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir
            .path()
            .join(format!("eawf-jail-probe{}", std::env::consts::EXE_SUFFIX));
        fs::write(&path, b"")?;
        assert_eq!(prebuilt(dir.path(), "eawf-jail-probe")?, path);
        Ok(())
    }

    #[test]
    fn prebuilt_refuses_a_folder_without_the_binary() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("eawfd-other"), b"")?;
        let error = prebuilt(dir.path(), "eawfd").err();
        assert_eq!(
            error.map(|error| error.kind()),
            Some(io::ErrorKind::NotFound)
        );
        Ok(())
    }

    #[test]
    fn prebuilt_refuses_a_folder_of_the_binary_name() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        fs::create_dir(
            dir.path()
                .join(format!("eawfd{}", std::env::consts::EXE_SUFFIX)),
        )?;
        let error = prebuilt(dir.path(), "eawfd").err();
        assert_eq!(
            error.map(|error| error.kind()),
            Some(io::ErrorKind::NotFound)
        );
        Ok(())
    }
}
