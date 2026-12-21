//! The git observers and the hub's one file watch, driven through the
//! hub's repositories as boot builds them: a single inotify instance for
//! every opened repository, a commit seen through the watch, watches
//! removed when a repository closes or goes idle, and an observer without
//! a watch that keeps the ref snapshot fresh through its reads.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eawf_hub::git_observer::{
    CheckError, GIT_CALLS_PER_HUB, GitObserver, Head, MAX_AGE, RefSnapshot,
};
use tokio::sync::Semaphore;
use tokio::time::timeout;

type TestResult = Result<(), Box<dyn Error>>;

/// A repository in a temporary folder with one commit on `main`. Every git
/// call ignores the user's global and system configuration.
struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let fixture = Self {
            dir: tempfile::tempdir()?,
        };
        fixture.git(
            &fixture.main(),
            &["init", "--quiet", "--initial-branch=main"],
        )?;
        fixture.commit(&fixture.main(), "first")?;
        Ok(fixture)
    }

    /// The main checkout.
    fn main(&self) -> PathBuf {
        self.dir.path().join("main")
    }

    /// Adds a linked worktree `name` on a new branch of the same name and
    /// returns its checkout.
    fn worktree(&self, name: &str) -> Result<PathBuf, Box<dyn Error>> {
        let path = self.dir.path().join(name);
        let target = path.to_string_lossy().into_owned();
        self.git(
            &self.main(),
            &["worktree", "add", "--quiet", "-b", name, &target],
        )?;
        Ok(path)
    }

    /// Commits an empty change in the checkout `cwd` and returns the new
    /// commit's id.
    fn commit(&self, cwd: &Path, message: &str) -> Result<String, Box<dyn Error>> {
        self.git(
            cwd,
            &[
                "-c",
                "user.name=eawf fixture",
                "-c",
                "user.email=",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                message,
            ],
        )?;
        Ok(self.git(cwd, &["rev-parse", "HEAD"])?.trim().to_owned())
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
        std::fs::create_dir_all(cwd)?;
        let output = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env(
                "GIT_CONFIG_GLOBAL",
                self.dir.path().join("no-global-config"),
            )
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()?;
        if !output.status.success() {
            return Err(format!(
                "git {} exited with {}: {}",
                args.join(" "),
                output.status,
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(String::from_utf8(output.stdout)?)
    }
}

/// Runs a fixture step that blocks on git off the runtime's workers.
async fn blocking<T: Send + 'static>(
    step: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, Box<dyn Error>> {
    Ok(tokio::task::spawn_blocking(step).await??)
}

fn gate() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(GIT_CALLS_PER_HUB))
}

/// The id `refs/heads/<branch>` points at in `snapshot`.
fn branch<'a>(snapshot: &'a RefSnapshot, branch: &str) -> Option<&'a str> {
    let name = format!("refs/heads/{branch}");
    snapshot
        .refs
        .iter()
        .find(|git_ref| git_ref.name == name)
        .map(|git_ref| git_ref.id.as_str())
}

/// Without a file watch, a read re-checks a snapshot older than
/// [`MAX_AGE`], so a commit reaches the reads within five seconds; a
/// younger snapshot is answered as is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ref_snapshot_poll_only_sees_a_commit_within_five_seconds() -> TestResult {
    let fixture = Arc::new(Fixture::new()?);
    let tree = fixture.worktree("feature")?;
    let observer = GitObserver::start(&fixture.main(), None, gate()).await?;
    let first = observer.fresh().await?;
    assert_eq!(
        first.heads.first().map(|head| &head.head),
        Some(&Head::Symbolic("refs/heads/main".to_owned()))
    );
    assert_eq!(
        first.heads.get(1).map(|head| head.worktree.as_deref()),
        Some(Some("feature"))
    );

    let committer = Arc::clone(&fixture);
    let commit = blocking(move || {
        committer
            .commit(&tree, "second")
            .map_err(|error| error.to_string())
    })
    .await?;
    let committed = Instant::now();

    // A snapshot younger than the bound is answered as is.
    if first.checked_at.elapsed() < MAX_AGE / 2 {
        let read = observer.fresh().await?;
        assert!(
            Arc::ptr_eq(&read, &first),
            "a young snapshot is not re-checked"
        );
    }

    // An older one is re-checked by the next read.
    let seen = timeout(Duration::from_secs(5), async {
        loop {
            let read = observer.fresh().await?;
            if read.digest != first.digest {
                return Ok::<_, CheckError>(read);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await??;
    assert!(committed.elapsed() <= Duration::from_secs(5));
    assert!(seen.checked_at >= first.checked_at + MAX_AGE);
    assert_eq!(branch(&seen, "feature"), Some(commit.as_str()));
    assert_eq!(branch(&seen, "main"), branch(&first, "main"));
    Ok(())
}

#[tokio::test]
async fn observer_refuses_a_folder_outside_git() -> TestResult {
    let dir = tempfile::tempdir()?;
    let started = GitObserver::start(dir.path(), None, gate()).await;
    assert!(
        matches!(
            started,
            Err(CheckError::Git {
                command: "rev-parse",
                ..
            })
        ),
        "{started:?}"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;

    use eawf_hub::repo_state::{IDLE_DROP, Repos, Settings};
    use eawf_layout::{Class, Instance, Repo};
    use eawf_store::record::WriterInfo;

    use super::*;

    /// The descriptors of this process that are inotify instances, with
    /// the number of watches each holds.
    fn inotify_instances() -> std::io::Result<Vec<usize>> {
        let mut instances = Vec::new();
        for entry in fs::read_dir("/proc/self/fd")? {
            let entry = entry?;
            // A descriptor closed between the listing and the read is
            // not an instance of this test.
            let Ok(link) = fs::read_link(entry.path()) else {
                continue;
            };
            if link.as_os_str() != "anon_inode:inotify" {
                continue;
            }
            let fd = entry.file_name();
            let info = fs::read_to_string(Path::new("/proc/self/fdinfo").join(&fd))?;
            let watches = info
                .lines()
                .filter(|line| line.starts_with("inotify wd:"))
                .count();
            instances.push(watches);
        }
        Ok(instances)
    }

    /// The hub's repositories as boot builds them, with `idle_drop` as
    /// the time an unrequested repository stays loaded.
    fn hub_repos(idle_drop: Duration) -> Result<Arc<Repos>, Box<dyn Error>> {
        let mut settings = Settings::new(WriterInfo {
            version: env!("CARGO_PKG_VERSION").parse()?,
            instance: Instance::parse("test")?,
        });
        settings.idle_drop = idle_drop;
        Ok(Repos::new(settings))
    }

    /// Makes the main checkout of `fixture` a managed tree.
    fn managed(fixture: &Fixture) -> Result<Repo, Box<dyn Error>> {
        fs::create_dir_all(fixture.main().join(".ea").join("state"))?;
        Ok(Repo {
            main_root: fixture.main(),
            class: Class::Managed,
        })
    }

    /// Waits until the hub's one instance holds `watches` watches; an
    /// observer's task ends shortly after its repository closes.
    async fn watches_become(watches: usize) -> TestResult {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let instances = inotify_instances()?;
            if instances == [watches] {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!("instances {instances:?}, wanted [{watches}]").into());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The longest a test waits for a snapshot it expects; a loaded host
    /// may take seconds where an idle one takes milliseconds.
    const WAIT: Duration = Duration::from_secs(20);

    /// Returns a snapshot checked after this call began. A read re-checks
    /// only a snapshot older than [`MAX_AGE`], so a change seen within
    /// that age of the returned snapshot came from the watch; starting
    /// from a snapshot taken when the repository opened would leave less.
    async fn checked_now(observer: &GitObserver) -> Result<Arc<RefSnapshot>, Box<dyn Error>> {
        let asked = Instant::now();
        let checked = timeout(WAIT, async {
            loop {
                let read = observer.fresh().await?;
                if read.checked_at >= asked {
                    return Ok::<_, CheckError>(read);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await??;
        Ok(checked)
    }

    /// Reads `observer` until `seen` holds, for at most [`WAIT`], and
    /// returns that snapshot, refusing one a read's re-check took: a read
    /// re-checks only a snapshot older than [`MAX_AGE`], so a snapshot
    /// taken within it of the last one read before came from the watch.
    async fn watched(
        observer: &GitObserver,
        before: &RefSnapshot,
        seen: impl Fn(&RefSnapshot) -> bool,
    ) -> Result<Arc<RefSnapshot>, Box<dyn Error>> {
        let mut last = before.checked_at;
        let found = timeout(WAIT, async {
            loop {
                let read = observer.fresh().await?;
                if seen(&read) {
                    return Ok::<_, CheckError>((read, last));
                }
                last = read.checked_at;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        let (found, last) = found;
        if found.checked_at >= last + MAX_AGE {
            return Err("a read's re-check saw the change, not the watch".into());
        }
        Ok(found)
    }

    /// The branch whose tip is `commit`.
    fn tree_branch<'a>(snapshot: &'a RefSnapshot, commit: &str) -> Option<&'a str> {
        snapshot
            .refs
            .iter()
            .find(|git_ref| git_ref.id == commit)
            .map(|git_ref| git_ref.name.as_str())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watcher_single_instance_serves_two_repositories_with_worktrees() -> TestResult {
        let repos = hub_repos(IDLE_DROP)?;
        assert_eq!(inotify_instances()?, [0], "one idle instance per hub");
        let first = Arc::new(Fixture::new()?);
        let first_tree = first.worktree("one")?;
        let second = Arc::new(Fixture::new()?);
        second.worktree("two")?;
        let second_tree = second.worktree("three")?;

        let first_state = repos.open(&"ABC".parse()?, &managed(&first)?).await?;
        let second_state = repos.open(&"DEF".parse()?, &managed(&second)?).await?;

        // Per repository: the common directory, refs/, refs/heads,
        // refs/tags and worktrees/, plus one per linked worktree.
        let instances = inotify_instances()?;
        assert_eq!(instances, [5 + 1 + 5 + 2], "one instance holds every watch");

        for (fixture, state, tree) in [
            (&first, &first_state, first_tree),
            (&second, &second_state, second_tree),
        ] {
            let observer = state.git().ok_or("an opened repository has no observer")?;
            let before = observer.fresh().await?;
            let committer = Arc::clone(fixture);
            let commit = blocking(move || {
                committer
                    .commit(&tree, "watched")
                    .map_err(|error| error.to_string())
            })
            .await?;
            let committed = Instant::now();
            let seen = watched(observer, &before, |snapshot| {
                snapshot.digest != before.digest
            })
            .await?;
            assert!(committed.elapsed() < Duration::from_secs(1));
            let name = tree_branch(&seen, &commit);
            assert!(name.is_some(), "the new commit is a branch tip: {seen:?}");
        }
        assert_eq!(inotify_instances()?.len(), 1);

        // Closing a repository removes its watches; the instance stays.
        drop((first_state, second_state));
        repos.drain().await;
        watches_become(0).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watcher_drops_the_watches_of_an_idle_repository() -> TestResult {
        let repos = hub_repos(Duration::from_millis(100))?;
        let fixture = Fixture::new()?;
        let state = repos.open(&"ABC".parse()?, &managed(&fixture)?).await?;
        assert_eq!(inotify_instances()?, [4]);
        drop(state);
        watches_become(0).await?;
        assert!(repos.loaded().is_empty(), "the idle repository was dropped");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watcher_follows_a_branch_in_a_new_ref_folder() -> TestResult {
        let repos = hub_repos(IDLE_DROP)?;
        let fixture = Arc::new(Fixture::new()?);
        let state = repos.open(&"ABC".parse()?, &managed(&fixture)?).await?;
        let observer = state.git().ok_or("the opened repository has no observer")?;
        let before = checked_now(observer).await?;

        // `feature/x` creates refs/heads/feature/, which the watch adds
        // once it appears; a later move of the branch is seen through it.
        let maker = Arc::clone(&fixture);
        blocking(move || {
            maker
                .git(&maker.main(), &["branch", "feature/x"])
                .map_err(|error| error.to_string())
        })
        .await?;
        watched(observer, &before, |snapshot| {
            branch(snapshot, "feature/x").is_some()
        })
        .await?;
        let watches = inotify_instances()?;
        assert_eq!(watches, [5], "refs/heads/feature is watched");

        // The commit is made without moving a ref, and the move rewrites
        // refs/heads/feature/x only, so the folder's own watch is what
        // can see it and the window below spans one git call.
        let maker = Arc::clone(&fixture);
        let commit = blocking(move || {
            let main = maker.main();
            maker
                .git(
                    &main,
                    &[
                        "-c",
                        "user.name=eawf fixture",
                        "-c",
                        "user.email=",
                        "commit-tree",
                        "HEAD^{tree}",
                        "-p",
                        "HEAD",
                        "-m",
                        "on feature",
                    ],
                )
                .map(|id| id.trim().to_owned())
                .map_err(|error| error.to_string())
        })
        .await?;
        let created = checked_now(observer).await?;
        assert!(branch(&created, "feature/x").is_some());
        let mover = Arc::clone(&fixture);
        let target = commit.clone();
        blocking(move || {
            mover
                .git(
                    &mover.main(),
                    &["update-ref", "refs/heads/feature/x", &target],
                )
                .map_err(|error| error.to_string())
        })
        .await?;
        watched(observer, &created, |snapshot| {
            branch(snapshot, "feature/x") == Some(commit.as_str())
        })
        .await?;
        Ok(())
    }
}
