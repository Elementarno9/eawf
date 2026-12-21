//! The local tier stays out of git: status-only writes to the `state` and
//! `run` streams leave `git status` clean under the managed `.gitignore`
//! block, and neither a stash round trip nor a cherry-pick touches them.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::Display;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use eawf_layout::{Class, CommittedWriter, GITIGNORE_BLOCK, Instance, Repo, RuntimeKind};
use eawf_model::keys::{ProjectCode, RunKey, TaskKey};
use eawf_model::seal::Version;
use eawf_model::status::{Lifecycle as _, RunStatus, TaskStatus};
use eawf_store::committed::append_decisions;
use eawf_store::error::StoreError;
use eawf_store::log::{Log, NewRecord};
use eawf_store::record::{Body, RunStatusSet, TaskStatusSet, WriterInfo};
use eawf_store::writer::Writer;

/// A test that stops at the first fixture step that fails.
type TestResult = Result<(), Box<dyn Error>>;

/// Runs git in `dir` with no global or system configuration, no hooks and
/// a fixed identity, so the machine's own git setup cannot change the
/// fixture, and fails unless it succeeds.
fn git(dir: &Path, args: &[&str]) -> io::Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=eawf test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", dir.join("no-global-config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    Err(io::Error::other(format!(
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    )))
}

fn encode(error: &impl Display) -> StoreError {
    StoreError::Encode {
        kind: "fixture",
        reason: error.to_string(),
    }
}

fn writer_info() -> Result<WriterInfo, StoreError> {
    Ok(WriterInfo {
        version: "0.1.0-dev.1".parse::<Version>().map_err(|e| encode(&e))?,
        instance: Instance::parse("default").map_err(|e| encode(&e))?,
    })
}

/// Every file of the log folder with its bytes: the `state` stream and
/// each `run` segment.
fn streams(repo: &Repo) -> Result<BTreeMap<PathBuf, Vec<u8>>, Box<dyn Error>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(repo.runtime(RuntimeKind::Log)?)? {
        let path = entry?.path();
        files.insert(path.clone(), fs::read(&path)?);
    }
    Ok(files)
}

/// The porcelain status of every path under `.ea/`, untracked files listed
/// one by one.
fn ea_status(root: &Path) -> io::Result<String> {
    git(
        root,
        &[
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--",
            ".ea",
        ],
    )
}

#[test]
fn local_split_untracked_status_only_writes_survive_stash_and_cherry_pick() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path().to_path_buf();
    let repo = Repo {
        main_root: root.clone(),
        class: Class::Managed,
    };
    git(&root, &["init", "-q", "-b", "main"])?;
    fs::write(root.join(".gitignore"), GITIGNORE_BLOCK)?;
    fs::write(root.join("README.md"), "base\n")?;
    append_decisions(&repo, &[], &CommittedWriter::init())?;
    git(&root, &["add", "-A"])?;
    git(&root, &["commit", "-q", "-m", "base"])?;

    let project: ProjectCode = "ABC".parse().map_err(|e| encode(&e))?;
    let writer = Writer::spawn(Log::open(&repo, project, writer_info()?, |_| ())?, ())?;
    let mut pending = Vec::new();
    for number in 1..=4_u32 {
        let index = number as usize;
        for body in [
            Body::TaskStatus(TaskStatusSet {
                task: format!("ABC-{number:04}").parse::<TaskKey>()?,
                status: TaskStatus::ALL[index % TaskStatus::ALL.len()],
                request: None,
            }),
            Body::RunStatus(RunStatusSet {
                run: format!("RUN-{number:08}").parse::<RunKey>()?,
                status: RunStatus::ALL[index % RunStatus::ALL.len()],
                request: None,
            }),
        ] {
            pending.push(writer.submit(NewRecord {
                actor: "test".to_owned(),
                body,
            })?);
        }
    }
    for answer in pending {
        answer.wait()?;
    }
    assert_eq!(ea_status(&root)?, "", "a status-only write shows in git");
    writer.stop();

    let written = streams(&repo)?;
    let names: Vec<String> = written
        .keys()
        .filter_map(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    assert!(names.iter().any(|name| name == "state.jsonl"), "{names:?}");
    assert!(
        names.iter().any(|name| name.starts_with("run-")),
        "{names:?}"
    );

    fs::write(root.join("README.md"), "changed\n")?;
    fs::write(root.join("scratch.txt"), "untracked\n")?;
    git(&root, &["stash", "push", "-q", "-u"])?;
    assert!(!root.join("scratch.txt").exists(), "the stash took nothing");
    assert_eq!(streams(&repo)?, written, "git stash -u touched a stream");
    git(&root, &["stash", "pop", "-q"])?;
    assert_eq!(fs::read_to_string(root.join("scratch.txt"))?, "untracked\n");
    assert_eq!(streams(&repo)?, written, "git stash pop touched a stream");

    git(&root, &["add", "-A"])?;
    git(&root, &["commit", "-q", "-m", "work"])?;
    git(&root, &["switch", "-q", "-c", "side", "HEAD~1"])?;
    fs::write(root.join("other.txt"), "unrelated\n")?;
    git(&root, &["add", "other.txt"])?;
    git(&root, &["commit", "-q", "-m", "unrelated"])?;
    git(&root, &["switch", "-q", "main"])?;
    assert_eq!(streams(&repo)?, written, "a branch switch touched a stream");
    git(&root, &["cherry-pick", "side"])?;
    assert_eq!(fs::read_to_string(root.join("other.txt"))?, "unrelated\n");
    assert_eq!(streams(&repo)?, written, "git cherry-pick touched a stream");
    assert_eq!(ea_status(&root)?, "");
    Ok(())
}
