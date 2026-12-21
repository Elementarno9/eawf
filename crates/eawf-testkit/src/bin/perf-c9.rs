//! The probe of perf check 9: `eawf status` on a tree of a newer store
//! format exits 6 with `store_format_newer` and leaves every file of the
//! tree's state folder as it was, whether this instance claimed the tree
//! or nobody has.
//!
//! Usage: `perf-c9 --json`, as `cargo xtask perf` runs it, with
//! `EAWF_PERF_BIN_DIR` naming the folder that holds `eawfd` and `eawf`.
//! It prints exactly one JSON row; the exit status is that of
//! [`eawf_testkit::perf::main`].
//!
//! Each tree is a registered repository whose log a writer one format
//! above this build's wrote, served by a hub in a temporary home. One is
//! claimed by the same instance as that writer left it; the other has no
//! owner, so the hub would claim it, writing into the state folder, if it
//! did not check the format first. Each state folder is read byte for
//! byte before the hub starts and after `eawf status` returns.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    // The runner and every row hold the threshold for the life of the
    // process, so it is built once and kept.
    let threshold: &'static str = Box::leak(probe::threshold().into_boxed_str());
    eawf_testkit::perf::main(probe::CHECK, threshold, || probe::measure(threshold))
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("perf-c9: the hub probes measure on Linux only");
    std::process::ExitCode::from(2)
}

#[cfg(target_os = "linux")]
mod probe {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;

    use eawf_layout::{Class, Instance, Repo, RuntimeFile, process};
    use eawf_model::format::FORMAT_WRITE;
    use eawf_model::keys::TaskKey;
    use eawf_model::status::{Lifecycle as _, TaskStatus};
    use eawf_store::format::FormatPolicy;
    use eawf_store::log::{Log, NewRecord, SystemClock};
    use eawf_store::record::{Body, TaskStatusSet, WriterInfo};
    use eawf_store::registry::{Registry, RepoEntry, repo_id};
    use eawf_testkit::TestHome;
    use eawf_testkit::perf::Row;
    use eawf_testkit::shipped::shipped;
    use serde_json::{Value, json};

    /// The check number.
    pub const CHECK: u8 = 9;

    /// Returns the pinned threshold, which names the state folder from the
    /// layout crate.
    pub fn threshold() -> String {
        format!(
            "exit 6 with store_format_newer and every file under {} unchanged",
            Repo::EA_DIR_REL
        )
    }

    /// The exit status of a store of a newer format.
    const EXIT_FORMAT: i32 = 6;

    /// The error code of a store of a newer format.
    const FORMAT_NEWER: &str = "store_format_newer";

    /// The registry's file name in the hub home.
    const REGISTRY_FILE: &str = "registry.json";

    /// The version of the newer writer.
    const NEWER_VERSION: &str = "9.0.0";

    /// The project code of the newer tree this instance claimed.
    const CLAIMED: &str = "NEW";

    /// The project code of the newer tree nobody claimed.
    const UNCLAIMED: &str = "UNC";

    /// What `eawf status` did on one newer tree.
    struct Refusal {
        exit: Option<i32>,
        error_code: String,
        files: usize,
        changed: usize,
    }

    /// Writes two registered trees of format `FORMAT_WRITE + 1`, one
    /// claimed and one unclaimed, reads their state folders, starts the
    /// hub, runs `eawf status --json` of the bin folder in each tree, reads
    /// each folder again and judges both runs.
    ///
    /// # Arguments
    ///
    /// * `threshold` - the pinned threshold the row carries.
    ///
    /// # Errors
    ///
    /// Returns the error of a fixture step, a log or registry that cannot
    /// be written, a hub that misses its start wait, an `eawf` that cannot
    /// be started and a state folder that cannot be read.
    pub fn measure(threshold: &'static str) -> io::Result<Row> {
        let eawf = shipped("eawf")?;
        let fixtures = tempfile::Builder::new().prefix("eawf-perf-c9-").tempdir()?;
        let user_home = fixtures.path().join("home");
        fs::create_dir(&user_home)?;
        let home = TestHome::new()?;
        let claimed = newer_tree(&home, &fixtures.path().join("claimed"), CLAIMED, true)?;
        let unclaimed = newer_tree(&home, &fixtures.path().join("unclaimed"), UNCLAIMED, false)?;
        register(&home, &[(CLAIMED, &claimed), (UNCLAIMED, &unclaimed)])?;
        let claimed_before = snapshot(&claimed)?;
        let unclaimed_before = snapshot(&unclaimed)?;
        let hub = home.spawn()?;
        let hub_home = hub.home().path();
        let claimed = status(&eawf, hub_home, &user_home, &claimed, &claimed_before)?;
        let unclaimed = status(&eawf, hub_home, &user_home, &unclaimed, &unclaimed_before)?;
        Ok(row(threshold, &claimed, &unclaimed))
    }

    /// Runs `eawf status --json` in `repo` against the hub in `hub_home`
    /// and compares the state folder with `before`.
    ///
    /// # Errors
    ///
    /// Returns the error of an `eawf` that cannot be started and of a
    /// state folder that cannot be read.
    fn status(
        eawf: &Path,
        hub_home: &Path,
        user_home: &Path,
        repo: &Repo,
        before: &BTreeMap<PathBuf, Vec<u8>>,
    ) -> io::Result<Refusal> {
        let output = process::command(eawf)
            .args(["status", "--json"])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", user_home)
            .env("EAWF_HOME", hub_home)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(&repo.main_root)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()?;
        let after = snapshot(repo)?;
        let error_code = serde_json::from_slice::<Value>(&output.stdout)
            .ok()
            .and_then(|envelope| envelope["errors"][0]["code"].as_str().map(str::to_owned))
            .unwrap_or_default();
        let paths: BTreeSet<&PathBuf> = before.keys().chain(after.keys()).collect();
        Ok(Refusal {
            exit: output.status.code(),
            error_code,
            files: before.len(),
            changed: paths
                .into_iter()
                .filter(|path| before.get(*path) != after.get(*path))
                .count(),
        })
    }

    /// Makes `dir` a committed git repository of project `code` whose log
    /// a writer of format `FORMAT_WRITE + 1` holds one record of; when
    /// `claimed`, that writer's instance, the instance of `home`, claimed
    /// it, else it has no `owner.json`. Returns the repository.
    fn newer_tree(home: &TestHome, dir: &Path, code: &str, claimed: bool) -> io::Result<Repo> {
        let repo = Repo {
            main_root: dir.to_path_buf(),
            class: Class::Managed,
        };
        if let Some(folder) = repo.decisions().parent() {
            fs::create_dir_all(folder)?;
        }
        let repo = Repo {
            main_root: fs::canonicalize(dir)?,
            ..repo
        };
        // Only the segment headers state a format: a repository file would
        // state the current one and the log would refuse to write over it.
        let policy = FormatPolicy {
            read_min: FORMAT_WRITE + 1,
            write: FORMAT_WRITE + 1,
        };
        let writer = WriterInfo {
            version: NEWER_VERSION.parse().map_err(io::Error::other)?,
            instance: Instance::parse(home.instance()).map_err(io::Error::other)?,
        };
        let task: TaskKey = format!("{code}-0001").parse().map_err(io::Error::other)?;
        Log::with_policy(
            &repo,
            code.parse().map_err(io::Error::other)?,
            writer,
            SystemClock,
            policy,
            |_| {},
        )
        .and_then(|mut log| {
            log.append(NewRecord {
                actor: "operator:OP-0001".to_owned(),
                body: Body::TaskStatus(TaskStatusSet {
                    task,
                    status: TaskStatus::ALL[0],
                    request: None,
                }),
            })
        })
        .map_err(io::Error::other)?;
        if claimed {
            let owner = json!({
                "instance": home.instance(),
                "hub_home": home.roots().hub_home,
                "version": NEWER_VERSION,
                "store_format": FORMAT_WRITE + 1,
                "claimed_at": "2026-01-01T00:00:00Z",
            });
            fs::write(repo.runtime_file(RuntimeFile::Owner)?, owner.to_string())?;
        }
        for args in [
            &["init", "--quiet", "--initial-branch=main"][..],
            &["config", "user.name", "eawf perf probe"],
            &["config", "user.email", ""],
            &["add", "--all", "--force"],
            &["commit", "--quiet", "-m", "newer store"],
        ] {
            git(&repo.main_root, args)?;
        }
        Ok(repo)
    }

    /// Runs `git <args>` in `dir`, away from the user's git configuration.
    fn git(dir: &Path, args: &[&str]) -> io::Result<()> {
        let status = process::command("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "git {} exited with {status}",
                args.join(" ")
            )))
        }
    }

    /// Writes the registry of `home` with each `(code, repo)` of `repos`
    /// as a repository.
    fn register(home: &TestHome, repos: &[(&str, &Repo)]) -> io::Result<()> {
        let mut entries = BTreeMap::new();
        for &(code, repo) in repos {
            let common_dir = repo.main_root.join(".git");
            let entry = RepoEntry {
                code: code.parse().map_err(io::Error::other)?,
                repo_id: repo_id(&common_dir).map_err(io::Error::other)?,
                main_root: repo.main_root.clone(),
                common_dir: Some(common_dir),
                workspace: None,
                registered_at: "2026-01-01T00:00:00Z".parse().map_err(io::Error::other)?,
            };
            entries.insert(code.to_owned(), entry);
        }
        Registry {
            repos: entries,
            ..Registry::default()
        }
        .write(&home.roots().hub_home.join(REGISTRY_FILE))
        .map_err(io::Error::other)
    }

    /// Every file below the state folder of `repo` with its bytes.
    fn snapshot(repo: &Repo) -> io::Result<BTreeMap<PathBuf, Vec<u8>>> {
        let mut files = BTreeMap::new();
        let mut pending = vec![repo.main_root.join(Repo::EA_DIR_REL)];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let path = entry.path();
                if entry.file_type()?.is_dir() {
                    pending.push(path);
                } else {
                    let bytes = fs::read(&path)?;
                    files.insert(path, bytes);
                }
            }
        }
        Ok(files)
    }

    /// Judges both runs: a pass needs, for the claimed and the unclaimed
    /// tree alike, exit 6, the error code `store_format_newer` and no file
    /// of the state folder added, removed or changed.
    fn row(threshold: &'static str, claimed: &Refusal, unclaimed: &Refusal) -> Row {
        Row {
            check: CHECK,
            threshold,
            measured: format!(
                "claimed: {}; unclaimed: {}",
                described(claimed),
                described(unclaimed)
            ),
            pass: held(claimed) && held(unclaimed),
        }
    }

    /// Whether `refusal` exited 6 with `store_format_newer` and changed
    /// nothing under the state folder.
    fn held(refusal: &Refusal) -> bool {
        refusal.exit == Some(EXIT_FORMAT)
            && refusal.error_code == FORMAT_NEWER
            && refusal.changed == 0
    }

    /// The exit status, error code and changed-file count of `refusal`, in
    /// words.
    fn described(refusal: &Refusal) -> String {
        let exit = refusal
            .exit
            .map_or("no exit status".to_owned(), |code| format!("exit {code}"));
        let error_code = if refusal.error_code.is_empty() {
            "no error code"
        } else {
            &refusal.error_code
        };
        format!(
            "{exit} with {error_code}, {} of {} files under {} changed",
            refusal.changed,
            refusal.files,
            Repo::EA_DIR_REL
        )
    }
}
