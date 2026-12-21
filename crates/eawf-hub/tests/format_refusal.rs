//! The store format refusal at the hub: the first request for a repository
//! whose store carries a format this build cannot read is refused with
//! `store_format_newer`, exit 6, no writer starts, and no file under
//! `.ea/` changes.

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use eawf_hub::repo_state::{RepoError, Repos, Settings};
use eawf_layout::{Class, Instance, Repo};
use eawf_model::error::{ErrorCode, ExitCode};
use eawf_model::format::{FORMAT_READ_MIN, FORMAT_WRITE};
use eawf_model::keys::{ProjectCode, RunKey, TaskKey};
use eawf_model::status::{Lifecycle as _, RunStatus, TaskStatus};
use eawf_store::error::StoreError;
use eawf_store::format::FormatPolicy;
use eawf_store::log::{Log, NewRecord, SystemClock};
use eawf_store::record::{Body, RunStatusSet, TaskStatusSet, WriterInfo};
use tempfile::TempDir;

/// A test that stops at the first fixture step that fails.
type TestResult = Result<(), Box<dyn Error>>;

/// The binary under test.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The build that wrote the refused store.
const OTHER_VERSION: &str = "0.2.0";

fn writer(version: &str, instance: &str) -> Result<WriterInfo, Box<dyn Error>> {
    Ok(WriterInfo {
        version: version.parse()?,
        instance: Instance::parse(instance)?,
    })
}

fn project() -> Result<ProjectCode, Box<dyn Error>> {
    Ok("ABC".parse()?)
}

/// A managed repository in a temporary folder.
fn managed() -> Result<(TempDir, Repo), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let repo = Repo {
        main_root: dir.path().to_path_buf(),
        class: Class::Managed,
    };
    fs::create_dir_all(dir.path().join(".ea").join("state"))?;
    Ok((dir, repo))
}

/// Writes a store whose segment headers carry `format`, as a build of
/// [`OTHER_VERSION`] on instance `dev` writing that format would: one
/// `state` and one `run` record.
fn store_at(repo: &Repo, format: u32) -> TestResult {
    let policy = FormatPolicy {
        read_min: format,
        write: format,
    };
    let mut log = Log::with_policy(
        repo,
        project()?,
        writer(OTHER_VERSION, "dev")?,
        SystemClock,
        policy,
        |_| {},
    )?;
    log.append(NewRecord {
        actor: "operator:OP-0001".to_owned(),
        body: Body::TaskStatus(TaskStatusSet {
            task: "ABC-0001".parse::<TaskKey>()?,
            status: TaskStatus::ALL[0],
            request: None,
        }),
    })?;
    log.append(NewRecord {
        actor: "hub".to_owned(),
        body: Body::RunStatus(RunStatusSet {
            run: "RUN-00000001".parse::<RunKey>()?,
            status: RunStatus::ALL[0],
            request: None,
        }),
    })?;
    Ok(())
}

/// The bytes of every file under `root/.ea`, by path; equal bytes mean an
/// equal sha256 for every file, and an equal key set means no file was
/// added or removed.
fn ea_files(root: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>, Box<dyn Error>> {
    fn walk(dir: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) -> TestResult {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() {
                walk(&path, files)?;
            } else {
                files.insert(path.clone(), fs::read(&path)?);
            }
        }
        Ok(())
    }
    let mut files = BTreeMap::new();
    walk(&root.join(".ea"), &mut files)?;
    Ok(files)
}

/// Requests the repository twice and checks each refusal: the variant
/// `older` or newer with the found format `found`, code
/// `store_format_newer`, exit 6, the exact `text`, and no writer loaded.
async fn assert_refused_twice(repo: &Repo, older: bool, found: u32, text: &str) -> TestResult {
    let repos = Repos::new(Settings::new(writer(VERSION, "test")?));
    for _ in 0..2 {
        let Err(error) = repos.open(&project()?, repo).await else {
            return Err("a store of an unreadable format was opened".into());
        };
        let refusal = match (&error, older) {
            (RepoError::Store(StoreError::FormatNewer(refusal)), false)
            | (RepoError::Store(StoreError::FormatOlder(refusal)), true) => refusal,
            _ => return Err(format!("expected a format refusal, got {error:?}").into()),
        };
        assert_eq!(refusal.found, found);
        assert_eq!(error.code(), ErrorCode::StoreFormatNewer);
        assert_eq!(error.code().exit(), Some(ExitCode::NeedsOperator));
        assert_eq!(ExitCode::NeedsOperator as u8, 6);
        assert_eq!(error.to_string(), text);
        assert!(repos.loaded().is_empty(), "a refused store got a writer");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn format_refusal_newer_store_is_refused_untouched() -> TestResult {
    let (dir, repo) = managed()?;
    let found = FORMAT_WRITE + 1;
    store_at(&repo, found)?;
    let before = ea_files(dir.path())?;

    let text = format!(
        "store_format_newer: ABC was written by eawf {OTHER_VERSION} (instance dev, format {found}); this eawf {VERSION} reads up to format {FORMAT_WRITE}"
    );
    assert_refused_twice(&repo, false, found, &text).await?;
    assert_eq!(ea_files(dir.path())?, before);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn format_refusal_older_store_is_refused_untouched() -> TestResult {
    let (dir, repo) = managed()?;
    let found = FORMAT_READ_MIN - 1;
    store_at(&repo, found)?;
    let before = ea_files(dir.path())?;

    let text = format!(
        "store_format_newer: ABC was written by eawf {OTHER_VERSION} (instance dev, format {found}); this eawf {VERSION} reads up to format {FORMAT_WRITE}; run eawf store upgrade ABC with a newer eawf"
    );
    assert_refused_twice(&repo, true, found, &text).await?;
    assert_eq!(ea_files(dir.path())?, before);
    Ok(())
}
