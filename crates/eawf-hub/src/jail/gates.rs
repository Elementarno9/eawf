//! Running a Task's gates on the hub, over the commit the hub made.
//!
//! A gate is a command a Task declares; its exit status proves the criteria
//! that name it. The hub runs each gate of a Task in declared order in the
//! Task's worktree, started from its argument list with no shell, in a jail
//! as the pre-commit hook has: a home, a temporary folder and a tool cache
//! made for this gate alone and a proxy that opens the hosts of a gate. All
//! gates run, also after one failed. Where there is no such jail, as on macOS
//! and Windows, none starts.
//!
//! A gate has to prove the commit and nothing else, so before the first gate
//! and after each one the worktree is set back to the commit. A file git does
//! not track stays only when a rule file of the commit, or the operator's
//! `info/exclude`, ignores it: the worker could hide a file with a rule file
//! of its own.
//!
//! What each gate printed goes into one evidence file, which the criteria
//! that name the gate cite. The files and their rows are written once every
//! gate has ended, so a cancelled Run leaves none.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use eawf_git::GitError;
use eawf_git::worktree::{TaskWorktree, WorktreeError};
use eawf_jail::LaunchError;
use eawf_jail::activity::Activity;
use eawf_jail::policy::Profile;
use eawf_model::keys::{BatchKey, RunKey, TaskKey};
use eawf_model::urn::{EntityKey, Urn, UrnTarget};
use eawf_store::error::StoreError;
use eawf_store::record::{BatchStepDone, EntityRow, GatedRef, ObjectId, RequestStamp};

use crate::index::EntityKind;
use crate::jail::egress::Egress;
use crate::jail::record::Unrecorded;
use crate::journal;
use crate::notice::{self, Cause};
use crate::repo_state::RepoState;
use crate::worker::supervise::Workers;

/// How long one gate may run.
pub const GATE_LIMIT: Duration = Duration::from_secs(30 * 60);

/// What the jail of a gate, or of a pre-commit hook, is made from besides
/// the worktree, as the dispatch of the Run read it.
#[derive(Debug, Clone)]
pub struct GateSettings {
    /// The activity of the Run whose work is proved.
    pub activity: Activity,
    /// The jail profile.
    pub profile: Profile,
    /// The hosts the proxy decides with.
    pub egress: Egress,
    /// The tool folders the jail shows and puts on the `PATH`.
    pub folders: Vec<PathBuf>,
}

/// The commit whose gates run, and how.
#[derive(Debug, Clone)]
pub struct Proof {
    /// The Task whose gates run.
    pub task: TaskKey,
    /// The Run the proof is recorded under, which need not be live: it names
    /// the evidence folder and the jail's scope.
    pub run: RunKey,
    /// The commit the gates run on, which the Task branch is at.
    pub commit: ObjectId,
    /// The Task worktree. The caller keeps all but other gates out of it.
    pub tree: TaskWorktree,
    /// What the jails are made from.
    pub settings: GateSettings,
    /// How long each gate may run, [`GATE_LIMIT`] but in a test.
    pub limit: Duration,
}

/// Why the gates have no result.
#[derive(Debug, thiserror::Error)]
pub enum GateError {
    /// The hub has no row of the Task, so its gates are not known.
    #[error("no plan or request made {0}, so its gates are not known")]
    UnknownTask(TaskKey),
    /// There is no jail to run a gate in, or it does not start.
    #[error(transparent)]
    Jail(#[from] LaunchError),
    /// Other gates run in the Task worktree just now.
    #[error("gates_running: other gates run in the worktree of {0} just now")]
    Busy(TaskKey),
    /// The Task branch is not at the commit to prove.
    #[error("head_moved: the branch of {task} is at {found} and not at the commit to prove, {}", commit.as_str())]
    HeadMoved {
        /// The Task.
        task: TaskKey,
        /// The commit to prove.
        commit: ObjectId,
        /// Where the branch is.
        found: String,
    },
    /// A pointer file of the Task worktree was changed, so the hub's git
    /// would read a configuration the hub did not write.
    #[error(transparent)]
    Worktree(#[from] WorktreeError),
    /// git could not set the worktree back.
    #[error("the worktree is not set back to the commit: {0}")]
    Git(#[from] GitError),
    /// The worktree could not be set back, or a file the gates need not be
    /// made.
    #[error("{what}: {error}")]
    Files {
        /// What the hub was doing.
        what: String,
        /// The operating system's message.
        error: String,
    },
    /// Files still differ from the commit after the worktree was set back.
    #[error("these files cannot be set back to the commit: {0}")]
    Differs(String),
    /// The output of a gate could not be read.
    #[error("cannot read what {program:?} prints: {error}")]
    Unread {
        /// The program of the gate.
        program: String,
        /// The operating system's message.
        error: String,
    },
    /// A refusal of a gate's proxy was not recorded.
    #[error(transparent)]
    Unrecorded(#[from] Unrecorded),
    /// The Run was cancelled before its gates ended.
    #[error("the Run was cancelled before its gates ended")]
    Cancelled {
        /// The cancel request.
        request: RequestStamp,
    },
    /// The gates ran and their result was not recorded.
    #[error("their result was not recorded: {0}")]
    Store(#[from] StoreError),
    /// A blocking step did not finish.
    #[error("a step did not finish: {0}")]
    Joined(String),
}

impl GateError {
    /// What the operator can do about it.
    const fn advice(&self) -> &'static str {
        match self {
            Self::Jail(_) => "eawf doctor checks the jail of this host",
            Self::Busy(_) => "run the gates again once the others ended",
            Self::HeadMoved { .. } => "look at what moved the Task branch",
            Self::Worktree(_)
            | Self::Git(_)
            | Self::Files { .. }
            | Self::Differs(_)
            | Self::Unread { .. } => "look at the Task's worktree and at the free disk space",
            Self::UnknownTask(_)
            | Self::Unrecorded(_)
            | Self::Cancelled { .. }
            | Self::Store(_)
            | Self::Joined(_) => "look at the free disk space and at the log of the hub",
        }
    }
}

/// The worktrees of one hub that gates run in.
#[derive(Debug, Clone, Default)]
pub(crate) struct Occupied(Arc<Mutex<BTreeSet<PathBuf>>>);

impl Occupied {
    /// Takes the worktree at `path` for one call, until the last clone of
    /// what this returns is dropped; `None` when another call has it.
    pub(crate) fn take(&self, path: &Path) -> Option<Arc<Occupant>> {
        let mut paths = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        paths.insert(path.to_path_buf()).then(|| {
            Arc::new(Occupant {
                all: self.clone(),
                path: path.to_path_buf(),
            })
        })
    }
}

/// The one call that runs gates in a worktree. Each step that changes the
/// worktree holds it, as one off the async threads goes on when the call is
/// dropped.
#[derive(Debug)]
pub(crate) struct Occupant {
    all: Occupied,
    path: PathBuf,
}

impl Drop for Occupant {
    fn drop(&mut self) {
        let mut paths = self.all.0.lock().unwrap_or_else(PoisonError::into_inner);
        paths.remove(&self.path);
    }
}

/// Files the notice that no result of the gates of `proof` is recorded
/// because of `error`; a gate can have failed before it. They can run again
/// on the same commit.
///
/// Returns the text of the notice, for the record of the Run.
pub(crate) async fn file_not_run(state: &RepoState, proof: &Proof, error: &GateError) -> String {
    let (task, project) = (&proof.task, state.project());
    let text = format!(
        "{}: the gates of {task} have no result recorded on commit {} of {}: {error}; {}",
        Cause::GatesNotRun,
        proof.commit.as_str(),
        proof.run,
        error.advice(),
    );
    let subject = Urn::new(UrnTarget::Entity {
        workspace: project.clone(),
        project: project.clone(),
        repository: project.clone(),
        key: EntityKey::Task(task.clone()),
    });
    let filed = match subject {
        Ok(subject) => notice::file(state, Cause::GatesNotRun, Some(subject), text.clone())
            .await
            .map(drop)
            .map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    if let Err(error) = filed {
        tracing::warn!(task = task.as_str(), %error, "the notice that gates did not run is not filed");
    }
    text
}

/// Runs the gates of `proof` as [`run_gates`] does and journals the result as
/// the `gated` step of its Task in `batch`. The caller keeps a worker and a
/// commit out of the Task's worktree until this returns, and the Task's status
/// is the caller's to move.
///
/// Returns the step.
///
/// # Errors
///
/// As [`run_gates`], with no step written, and [`GateError::Store`] when the
/// step is not written, as when the last one of the Task is not `committed`.
pub async fn prove(
    workers: &Workers,
    state: &Arc<RepoState>,
    batch: BatchKey,
    proof: &Proof,
    cancelled: impl Future<Output = RequestStamp>,
) -> Result<GatedRef, GateError> {
    let gated = run_gates(workers, state, proof, cancelled).await?;
    let (task, run) = (Some(proof.task.clone()), Some(proof.run.clone()));
    journal::append(state, batch, task, run, BatchStepDone::Gated(gated.clone())).await?;
    Ok(gated)
}

/// Runs each gate the Task of `proof` declares over its commit, in the
/// repository `state`, and records what each printed as evidence of the
/// criteria that name it. A gate passes when it exits 0 within its time; one
/// that is too long is ended with every process it started. When `cancelled`
/// gives a request, the running gate is ended and nothing is recorded; what an
/// earlier call recorded stays. A repeat over the same commit writes the same
/// files anew once its last gate ended. While one call runs gates in a
/// worktree, any other one there is refused at once, also for another Run.
/// The caller keeps a worker and a commit out of the worktree until this
/// returns.
///
/// Returns the commit with the gates that failed; a Task that declares no
/// gate passes.
///
/// # Errors
///
/// Returns [`GateError::Jail`] when there is no jail for a gate or a program
/// that always exits 0 does not in it, which is tried before the first gate
/// and after each one that failed,
/// [`GateError::Busy`] when another call runs gates in the worktree,
/// [`GateError::HeadMoved`] when the Task branch is not at the commit, or moved
/// once more while it was set back,
/// [`GateError::Worktree`], [`GateError::Git`], [`GateError::Files`] and
/// [`GateError::Differs`] when the worktree cannot be set back,
/// [`GateError::Unread`] when a gate's output cannot be read,
/// [`GateError::Unrecorded`] when a refusal of a proxy was not recorded,
/// [`GateError::Cancelled`] for a cancel, [`GateError::UnknownTask`] for a
/// Task the hub has no row of, [`GateError::Joined`] when a blocking step
/// panicked and [`GateError::Store`] when an evidence row or the notice of a kept
/// commit is not written.
pub async fn run_gates(
    workers: &Workers,
    state: &Arc<RepoState>,
    proof: &Proof,
    cancelled: impl Future<Output = RequestStamp>,
) -> Result<GatedRef, GateError> {
    let row = state.read(
        |index| match index.row(EntityKind::Task, proof.task.as_str()) {
            Some(EntityRow::Task(row)) => Some(row.clone()),
            _ => None,
        },
    );
    let row = row.ok_or_else(|| GateError::UnknownTask(proof.task.clone()))?;
    let failed = if row.gates.is_empty() {
        Vec::new()
    } else {
        let occupant = workers.gated.take(&proof.tree.path);
        let occupant = occupant.ok_or_else(|| GateError::Busy(proof.task.clone()))?;
        jailed::run_all(workers, state, proof, &row, &occupant, cancelled).await?
    };
    Ok(GatedRef {
        commit: Some(proof.commit.clone()),
        passed: failed.is_empty(),
        failed,
    })
}

/// Where no jail runs a gate.
#[cfg(not(target_os = "linux"))]
mod jailed {
    use std::sync::Arc;

    use eawf_jail::{Backend, LaunchError};
    use eawf_model::rows::TaskRow;
    use eawf_store::record::RequestStamp;

    use super::{GateError, Occupant, Proof};
    use crate::repo_state::RepoState;
    use crate::worker::supervise::Workers;

    /// Runs no gate.
    ///
    /// # Errors
    ///
    /// Returns [`GateError::Jail`] each time.
    #[expect(clippy::unused_async, reason = "the Linux function of this name waits")]
    pub(super) async fn run_all(
        _workers: &Workers,
        _state: &Arc<RepoState>,
        proof: &Proof,
        _row: &TaskRow,
        _occupant: &Arc<Occupant>,
        _cancelled: impl Future<Output = RequestStamp>,
    ) -> Result<Vec<String>, GateError> {
        Err(GateError::Jail(LaunchError::JailUnavailable {
            backend: Backend::for_host(),
            reason: format!(
                "the gates of {} run in a jail that Eä has on Linux only",
                proof.task
            ),
        }))
    }
}

/// The gates in their bubblewrap jails.
#[cfg(target_os = "linux")]
mod jailed {
    use std::pin::Pin;
    use std::process::Child;
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::{Duration, Instant};

    use eawf_jail::linux::is_expanded;
    use eawf_jail::policy::JailPolicy;
    use eawf_jail::{Backend, Confinement, LaunchError};
    use eawf_layout::{LocalKind, Repo, evidence_file_name};
    use eawf_model::keys::Digest;
    use eawf_model::rows::{TaskGate, TaskRow};
    use eawf_model::run::RunBinding;
    use eawf_store::error::StoreError;
    use eawf_store::log::{NewRecord, sha256_hex};
    use eawf_store::record::{Body, CriterionEvidence, Kind, RequestStamp};
    use eawf_store::relpath::RelPath;
    use tokio::io::{AsyncRead, AsyncReadExt as _};

    use super::worktree::Site;
    use super::{GateError, Occupant, Proof};
    use crate::jail::commit::{EXIT_POLL, Hook};
    use crate::jail::record::{Decisions, REFUSAL_FILE};
    use crate::notice::{self, Cause};
    use crate::repo_state::RepoState;
    use crate::scheduler::queue;
    use crate::worker::error_output::{self, Secrets};
    use crate::worker::supervise::{self, Workers};

    /// The actor of an evidence row.
    const HUB_ACTOR: &str = "hub";

    /// How much of a gate's output its evidence keeps from the start, and as
    /// much again from the end.
    const OUTPUT_KEPT: usize = 32 << 10;

    /// The longest line of a gate's output that is kept in one piece, so the
    /// lines of its two streams do not break into each other.
    const LINE_MAX: usize = 8 << 10;

    /// A program that exits 0 in any jail that starts.
    const TRUE: &str = "/usr/bin/true";

    /// How a gate ended.
    enum End {
        /// It exited with this status; `None` when a signal ended it.
        Exited(Option<i32>),
        /// It was still running at its limit and was ended.
        TimedOut(Duration),
        /// It did not start, for this reason.
        NotStarted(String),
    }

    impl End {
        const fn passed(&self) -> bool {
            matches!(self, Self::Exited(Some(0)))
        }

        fn text(&self) -> String {
            match self {
                Self::Exited(Some(code)) => format!("exit {code}"),
                Self::Exited(None) => "ended by a signal".to_owned(),
                Self::TimedOut(limit) => format!("timed out after {} s", limit.as_secs_f32()),
                Self::NotStarted(reason) => format!("not started: {reason}"),
            }
        }
    }

    /// What one gate gave.
    struct Ran<'a> {
        gate: &'a TaskGate,
        passed: bool,
        /// The text of its evidence file.
        evidence: String,
    }

    /// How a command in a gate's jail ended.
    struct Ended {
        end: End,
        duration: Duration,
        /// What it printed, scrubbed.
        printed: String,
    }

    fn unavailable(reason: String) -> GateError {
        GateError::Jail(LaunchError::JailUnavailable {
            backend: Backend::for_host(),
            reason,
        })
    }

    fn files(what: impl Into<String>, error: &impl ToString) -> GateError {
        GateError::Files {
            what: what.into(),
            error: error.to_string(),
        }
    }

    /// Runs the gates of `row`, the Task of `proof`, for the call `occupant`
    /// and writes their evidence.
    ///
    /// Returns the ids of those that failed.
    ///
    /// # Errors
    ///
    /// As [`super::run_gates`].
    pub(super) async fn run_all(
        workers: &Workers,
        state: &Arc<RepoState>,
        proof: &Proof,
        row: &TaskRow,
        occupant: &Arc<Occupant>,
        cancelled: impl Future<Output = RequestStamp>,
    ) -> Result<Vec<String>, GateError> {
        crate::jail::backend_ready(workers.confinement, &workers.bwrap)?;
        supervise::checkout_checked(workers, state.repo())
            .map_err(|refused| unavailable(refused.message))?;
        // A live Run has its Run home, which goes with the Run.
        let home = workers.run_home(state.project(), &proof.run);
        let made = !home.exists();
        supervise::private_folders()
            .create(&home)
            .map_err(|error| files("cannot make the folder of the gates", &error))?;
        let ran = run_each(workers, state, proof, row, occupant, cancelled).await;
        if made {
            workers.remove_run_home(state.project(), &proof.run).await;
        }
        let ran = ran?;
        for ran in &ran {
            record(state, proof, row, ran).await?;
        }
        Ok(ran
            .into_iter()
            .filter(|ran| !ran.passed)
            .map(|ran| ran.gate.id.clone())
            .collect())
    }

    /// Runs each gate of `row` over a worktree that holds the commit.
    ///
    /// # Errors
    ///
    /// As [`super::run_gates`].
    async fn run_each<'a>(
        workers: &Workers,
        state: &Arc<RepoState>,
        proof: &Proof,
        row: &'a TaskRow,
        occupant: &Arc<Occupant>,
        cancelled: impl Future<Output = RequestStamp>,
    ) -> Result<Vec<Ran<'a>>, GateError> {
        let settings = &proof.settings;
        let binding = RunBinding::Task(proof.task.clone());
        let policy = JailPolicy::compile(settings.profile, settings.activity, &binding);
        let home = workers.run_home(state.project(), &proof.run);
        let decisions = Arc::new(Decisions::new(
            proof.run.clone(),
            supervise::store_activity(settings.activity),
            policy
                .digest()
                .map_err(|error| unavailable(error.to_string()))?,
            Arc::clone(state),
            home.join(supervise::GATE_HOME)
                .join(supervise::GATE_FOLDERS[0])
                .join(REFUSAL_FILE),
        ));
        let site = {
            let (proof, main) = (proof.clone(), state.repo().main_root.clone());
            let occupant = Arc::clone(occupant);
            blocking(move || Site::of(&proof, main, occupant)).await?
        };
        let site = Arc::new(site);
        tokio::pin!(cancelled);
        let probe = probe(&row.gates);
        try_jail(
            workers,
            state,
            proof,
            &probe,
            &decisions,
            cancelled.as_mut(),
        )
        .await?;
        let mut all = Vec::new();
        for gate in &row.gates {
            let argv: Vec<&str> = gate.argv.as_slice().iter().map(AsRef::as_ref).collect();
            let ran = run_one(workers, state, proof, &argv, &decisions, cancelled.as_mut()).await;
            // Also after a cancel, so the next Run finds no file of the gate.
            let after = set_back(Arc::clone(state), proof.clone(), Arc::clone(&site));
            // A task of its own goes on to its end when this call is dropped.
            let set_back = tokio::spawn(after)
                .await
                .unwrap_or_else(|error| Err(GateError::Joined(error.to_string())));
            let ended = match ran {
                Ok(ended) => ended,
                Err(error) => {
                    if let Err(left) = set_back {
                        tracing::warn!(task = proof.task.as_str(), %left, "a gate that has no result left changes in the worktree");
                    }
                    return Err(error);
                }
            };
            set_back?;
            let passed = ended.end.passed();
            if !passed {
                // The jail may have stopped working since the last try.
                try_jail(
                    workers,
                    state,
                    proof,
                    &probe,
                    &decisions,
                    cancelled.as_mut(),
                )
                .await?;
            }
            all.push(Ran {
                gate,
                passed,
                evidence: format!(
                    "argv: {}\nresult: {}\nduration: {:.3} s\noutput:\n{}",
                    serde_json::json!(argv),
                    ended.end.text(),
                    ended.duration.as_secs_f64(),
                    ended.printed,
                ),
            });
        }
        decisions.seal()?;
        Ok(all)
    }

    /// Sets the worktree of `proof` back as [`Site::set_back`] does. A commit
    /// that the branch moved to is kept first, and the operator is told where.
    ///
    /// # Errors
    ///
    /// Returns [`GateError::Worktree`] when the commit cannot be kept and
    /// [`GateError::Store`] when the notice is not filed, both with nothing set
    /// back, and as [`Site::set_back`].
    async fn set_back(
        state: Arc<RepoState>,
        proof: Proof,
        site: Arc<Site>,
    ) -> Result<(), GateError> {
        let looks = Arc::clone(&site);
        let (moved, kept) = blocking(move || looks.keep_moved()).await?;
        if !kept.is_empty() {
            let text = format!(
                "the branch {} was moved while the gates of {} ran on {}, and is set back to it: what it was at is kept at {}; a next worker of the Task is told of it, and nothing of it lands by itself",
                proof.tree.branch,
                proof.task,
                proof.commit.as_str(),
                kept.join(" and ")
            );
            let subject = queue::run_urn(state.project(), &proof.run).ok();
            notice::file(&state, Cause::WorkKept, subject, text).await?;
        }
        blocking(move || site.set_back(moved.as_deref())).await
    }

    /// Runs `probe`, the command line of [`probe`], in the jail of a gate: what
    /// makes the jail exits 1 when it cannot, as a gate that failed does.
    ///
    /// # Errors
    ///
    /// Returns [`GateError::Jail`] when it does not exit 0, and as
    /// [`run_one`].
    async fn try_jail<C: Future<Output = RequestStamp>>(
        workers: &Workers,
        state: &RepoState,
        proof: &Proof,
        probe: &[&str],
        decisions: &Arc<Decisions>,
        cancelled: Pin<&mut C>,
    ) -> Result<(), GateError> {
        let ended = run_one(workers, state, proof, probe, decisions, cancelled).await?;
        if ended.end.passed() {
            return Ok(());
        }
        Err(unavailable(no_jail(&ended.end, &ended.printed)))
    }

    /// Says that the jail of a gate does not start, by how the program tried
    /// in it ended and what was `printed`.
    fn no_jail(end: &End, printed: &str) -> String {
        let mut text = format!("{TRUE} does not run in the jail of a gate, {}", end.text());
        let printed: Vec<&str> = printed.lines().collect();
        if !printed.is_empty() {
            text.push_str(": ");
            text.push_str(&printed.join("; "));
        }
        text
    }

    /// Returns the command line that is tried in the jail before `gates` and
    /// after one that failed. Its argument, which the program ignores, has
    /// `systemd-run` started with the same options as for the gates, as an
    /// older one refuses the one that some words need.
    fn probe(gates: &[TaskGate]) -> Vec<&'static str> {
        let mut words = gates.iter().flat_map(|gate| gate.argv.as_slice());
        match words.any(|word| is_expanded(word.as_ref())) {
            true => vec![TRUE, "$$"],
            false => vec![TRUE],
        }
    }

    /// Runs `step` off the async threads.
    ///
    /// # Errors
    ///
    /// Returns the error of `step`, and [`GateError::Joined`] when it
    /// panicked.
    async fn blocking<T: Send + 'static>(
        step: impl FnOnce() -> Result<T, GateError> + Send + 'static,
    ) -> Result<T, GateError> {
        tokio::task::spawn_blocking(step)
            .await
            .unwrap_or_else(|error| Err(GateError::Joined(error.to_string())))
    }

    /// Runs the command line `argv` in a new jail with a proxy of its own
    /// until it ends, the time of a gate is over or `cancelled` gives a
    /// request.
    ///
    /// # Errors
    ///
    /// Returns [`GateError::Jail`] when no jail can be made,
    /// [`GateError::Unread`] when the output cannot be read,
    /// [`GateError::Cancelled`] and [`GateError::Joined`].
    async fn run_one<C: Future<Output = RequestStamp>>(
        workers: &Workers,
        state: &RepoState,
        proof: &Proof,
        argv: &[&str],
        decisions: &Arc<Decisions>,
        cancelled: Pin<&mut C>,
    ) -> Result<Ended, GateError> {
        let (made, proxy) = supervise::gate_jail(
            workers,
            &state.repo().main_root,
            &workers.run_home(state.project(), &proof.run),
            &proof.tree,
            (state.project(), &proof.run),
            &proof.settings,
            decisions,
        )?;
        let program = argv.first().copied().unwrap_or_default();
        let args: Vec<_> = argv.iter().skip(1).map(Into::into).collect();
        if made.confinement == Confinement::Jail {
            // Says why no jail can be made, so what stops the launch below
            // is the gate's own command line.
            made.jail.command(&made.hub, program.as_ref(), &args)?;
        }
        let environment = made
            .jail
            .env(&made.hub)
            .map_err(|error| unavailable(error.to_string()))?;
        let secrets = Secrets::of(&environment);
        let output = Mutex::new(Output::default());
        let started = Instant::now();
        let launched = eawf_jail::linux::launch_worker(
            &made.jail,
            &made.hub,
            program.as_ref(),
            &args,
            made.confinement,
        );
        let end = match launched {
            Ok(child) => watch(child, program, proof.limit, &output, cancelled).await?,
            Err(LaunchError::JailUnavailable { reason, .. }) => End::NotStarted(reason),
        };
        let duration = started.elapsed();
        drop(proxy);
        let output = output.into_inner().unwrap_or_else(PoisonError::into_inner);
        let printed = tokio::task::spawn_blocking(move || output.text(&secrets))
            .await
            .map_err(|error| GateError::Joined(error.to_string()))?;
        Ok(Ended {
            end,
            duration,
            printed,
        })
    }

    /// Waits for `child`, which runs `program`, to end, its input closed, for at
    /// most `limit` and until `cancelled` gives a request, and collects what
    /// it prints in `output`. It is stopped with its jail then.
    ///
    /// # Errors
    ///
    /// Returns [`GateError::Unread`] when its output cannot be read and
    /// [`GateError::Cancelled`] for a cancel, which goes first.
    async fn watch<C: Future<Output = RequestStamp>>(
        child: Child,
        program: &str,
        limit: Duration,
        output: &Mutex<Output>,
        mut cancelled: Pin<&mut C>,
    ) -> Result<End, GateError> {
        let mut running = Hook(child);
        drop(running.0.stdin.take());
        let unread = |error: std::io::Error| GateError::Unread {
            program: program.to_owned(),
            error: error.to_string(),
        };
        let ended = async {
            let stdout = running.0.stdout.take();
            let stderr = running.0.stderr.take();
            let stdout = stdout
                .map(tokio::process::ChildStdout::from_std)
                .transpose()?;
            let stderr = stderr
                .map(tokio::process::ChildStderr::from_std)
                .transpose()?;
            tokio::try_join!(collect(stdout, output, 0), collect(stderr, output, 1))?;
            loop {
                if let Some(status) = running.0.try_wait()? {
                    return Ok(status.code());
                }
                tokio::time::sleep(EXIT_POLL).await;
            }
        };
        tokio::select! {
            biased;
            request = cancelled.as_mut() => Err(GateError::Cancelled { request }),
            ended = ended => ended.map(End::Exited).map_err(unread),
            () = tokio::time::sleep(limit) => Ok(End::TimedOut(limit)),
        }
    }

    /// Reads `stream`, the stream number `of` of a gate, into `output` until
    /// it closes.
    ///
    /// # Errors
    ///
    /// Returns the error of a read.
    async fn collect(
        stream: Option<impl AsyncRead + Unpin>,
        output: &Mutex<Output>,
        of: usize,
    ) -> std::io::Result<()> {
        let Some(mut stream) = stream else {
            return Ok(());
        };
        let mut chunk = vec![0; LINE_MAX];
        loop {
            let count = stream.read(&mut chunk).await?;
            if count == 0 {
                return Ok(());
            }
            output
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .read(of, &chunk[..count]);
        }
    }

    /// The first and the last [`OUTPUT_KEPT`] bytes a gate printed on its two
    /// streams, in the order its lines came.
    #[derive(Default)]
    struct Output {
        head: Vec<u8>,
        tail: Vec<u8>,
        /// How many bytes between them were dropped.
        left_out: usize,
        /// The line each stream has begun.
        begun: [Vec<u8>; 2],
    }

    impl Output {
        /// Takes `bytes`, just read from the stream number `of`.
        fn read(&mut self, of: usize, bytes: &[u8]) {
            let mut line = std::mem::take(&mut self.begun[of]);
            line.extend_from_slice(bytes);
            let whole = match line.iter().rposition(|byte| *byte == b'\n') {
                Some(end) => end + 1,
                None if line.len() > LINE_MAX => line.len(),
                None => 0,
            };
            self.begun[of] = line.split_off(whole);
            self.keep(&line);
        }

        fn keep(&mut self, bytes: &[u8]) {
            let room = OUTPUT_KEPT.saturating_sub(self.head.len()).min(bytes.len());
            let (first, rest) = bytes.split_at(room);
            self.head.extend_from_slice(first);
            self.tail.extend_from_slice(rest);
            let over = self.tail.len().saturating_sub(OUTPUT_KEPT);
            self.tail.drain(..over);
            self.left_out += over;
        }

        /// Returns the output with no control character and none of
        /// `secrets`, and a line in place of what was left out.
        fn text(mut self, secrets: &Secrets) -> String {
            for line in std::mem::take(&mut self.begun) {
                self.keep(&line);
            }
            if self.left_out == 0 {
                self.head.append(&mut self.tail);
                return error_output::scrubbed(&self.head, false, secrets);
            }
            // The cuts may have gone through a character.
            let mut head = &self.head[..];
            let last = head.iter().rposition(|byte| byte & 0xc0 != 0x80);
            if let Some(last) = last
                && let Err(error) = std::str::from_utf8(&head[last..])
                && error.error_len().is_none()
            {
                head = &head[..last];
            }
            let begun = self.tail.iter().take(3);
            let begun = begun.take_while(|byte| **byte & 0xc0 == 0x80).count();
            format!(
                "{}\n[{} bytes left out]\n{}",
                error_output::scrubbed(head, false, secrets),
                self.left_out + self.head.len() - head.len() + begun,
                error_output::scrubbed(&self.tail[begun..], true, secrets),
            )
        }
    }

    /// Writes the evidence file of `ran`, a gate of `proof`, and one row for
    /// each criterion of `row` that names the gate.
    ///
    /// # Errors
    ///
    /// Returns [`GateError::Files`] when the file cannot be written and
    /// [`GateError::Store`] when a row cannot.
    async fn record(
        state: &RepoState,
        proof: &Proof,
        row: &TaskRow,
        ran: &Ran<'_>,
    ) -> Result<(), GateError> {
        let path = evidence_file(state.repo(), proof, &ran.gate.id, &ran.evidence)
            .map_err(|error| files("cannot write the evidence of a gate", &error))?;
        let not_encoded = |reason: String| {
            GateError::Store(StoreError::Encode {
                kind: Kind::CriterionEvidence.as_str(),
                reason,
            })
        };
        let digest = format!("sha256:{}", sha256_hex(ran.evidence.as_bytes()));
        let sha256 = Digest::try_from(digest).map_err(|error| not_encoded(error.to_string()))?;
        let path = RelPath::try_from(path).map_err(|error| not_encoded(error.to_string()))?;
        for criterion in &row.criteria {
            if !criterion.gate_ids.contains(&ran.gate.id) {
                continue;
            }
            state
                .submit(NewRecord {
                    actor: HUB_ACTOR.to_owned(),
                    body: Body::CriterionEvidence(CriterionEvidence {
                        task: proof.task.clone(),
                        criterion: criterion.id.clone(),
                        path: path.clone(),
                        sha256: sha256.clone(),
                    }),
                })?
                .await?;
        }
        Ok(())
    }

    /// Writes `text` as the evidence of the gate `id` of `proof`, in the place
    /// of an earlier one. Each Task has its own folder in that of the Run, as
    /// one Run can run the gates of several Tasks.
    ///
    /// Returns the file, relative to the main checkout of `repo`.
    ///
    /// # Errors
    ///
    /// Returns the file system's error.
    fn evidence_file(repo: &Repo, proof: &Proof, id: &str, text: &str) -> std::io::Result<String> {
        let folder = repo
            .local(LocalKind::Evidence)?
            .join(proof.run.as_str())
            .join(proof.task.as_str());
        std::fs::create_dir_all(&folder)?;
        let file = folder.join(evidence_file_name(id, sha256_hex));
        let partial = file.with_extension("partial");
        std::fs::write(&partial, text)?;
        std::fs::rename(&partial, &file)?;
        let file = file
            .strip_prefix(&repo.main_root)
            .map_err(std::io::Error::other)?;
        let steps: Vec<_> = file.iter().map(|step| step.to_string_lossy()).collect();
        Ok(steps.join("/"))
    }

    #[cfg(test)]
    mod tests {
        use std::collections::BTreeMap;

        use eawf_jail::linux::is_expanded;
        use eawf_model::rows::TaskGate;

        use super::{End, LINE_MAX, OUTPUT_KEPT, Output, Secrets, no_jail, probe};

        #[test]
        fn gate_jail_that_does_not_start_is_named_with_what_it_printed() {
            let end = End::Exited(Some(1));
            let bare = "/usr/bin/true does not run in the jail of a gate, exit 1";
            assert_eq!(no_jail(&end, ""), bare);
            assert_eq!(no_jail(&end, "one\ntwo\n"), format!("{bare}: one; two"));
        }

        /// Whether `systemd-run` gets the option that keeps a `$`.
        #[test]
        fn gate_jail_is_tried_with_the_options_that_some_gate_needs() {
            let gates = |last: &str| -> Vec<TaskGate> {
                [["sh", "-c", "a $NAME"], ["sh", "-c", last]]
                    .map(|argv| TaskGate {
                        id: "G-01".to_owned(),
                        argv: argv.map(str::to_owned).to_vec().try_into().unwrap(),
                    })
                    .to_vec()
            };
            for (last, needs) in [
                ("a$", false),
                ("$NAME", true),
                ("a ${B}", true),
                ("a $$", true),
            ] {
                let tried = probe(&gates(last));
                assert_eq!(tried[0], "/usr/bin/true");
                let has = tried.iter().any(|word| is_expanded(word.as_ref()));
                assert_eq!(has, needs, "{last}");
            }
        }

        fn no_secrets() -> Secrets {
            Secrets::of(&BTreeMap::new())
        }

        #[test]
        fn gate_run_output_keeps_both_ends_and_cuts_no_character() {
            let mut output = Output::default();
            // Each character takes three bytes, which 32 KiB is no multiple of.
            let line = "\u{20ac}".repeat(100_000);
            for chunk in line.as_bytes().chunks(LINE_MAX) {
                output.read(0, chunk);
            }
            let text = output.text(&no_secrets());
            let (head, rest) = text.split_once("\n[").unwrap();
            let (count, tail) = rest.split_once(" bytes left out]\n").unwrap();
            assert!(head.len() > OUTPUT_KEPT - 4 && tail.len() > OUTPUT_KEPT - 4);
            assert!(head.chars().chain(tail.chars()).all(|c| c == '\u{20ac}'));
            let count: usize = count.parse().unwrap();
            assert_eq!(head.len() + count + tail.len(), line.len());
        }

        #[test]
        fn gate_run_output_keeps_the_lines_of_both_streams_whole() {
            let mut output = Output::default();
            output.read(0, b"one ");
            output.read(1, b"first\nsec");
            output.read(0, b"line\n");
            output.read(1, b"ond");
            assert_eq!(output.text(&no_secrets()), "first\none line\nsecond");
        }

        #[test]
        fn gate_run_output_holds_no_secret_that_a_cut_goes_through() {
            let token = ["sk-", "ant-", "oat", "01-", "Zq7Wm3Kx9Rt5Vb2N"].concat();
            let env = [("CLAUDE_CODE_OAUTH_TOKEN".into(), token.clone().into())];
            let secrets = Secrets::of(&env.into_iter().collect());
            for before in OUTPUT_KEPT - token.len()..=OUTPUT_KEPT {
                let mut output = Output::default();
                output.keep(&vec![b'.'; before]);
                output.keep(token.as_bytes());
                output.keep(&vec![b'.'; OUTPUT_KEPT]);
                let text = output.text(&secrets);
                let secret = &token[token.len() - 16..];
                for at in 0..=secret.len() - 6 {
                    assert!(!text.contains(&secret[at..at + 6]), "{before}");
                }
            }
        }
    }
}

/// Setting a Task worktree back to its commit.
#[cfg(target_os = "linux")]
mod worktree {
    use std::collections::BTreeMap;
    use std::ffi::{OsStr, OsString};
    use std::fs::{self, Permissions};
    use std::io;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use eawf_git::GitError;
    use eawf_git::worktree::{
        ADD_LIMIT, TaskWorktree, clear_own_locks, keep_stray, stray_refs, verify_pointers,
    };
    use eawf_model::keys::TaskKey;
    use eawf_platform::folder::Folder;
    use eawf_store::record::ObjectId;

    use super::{GateError, Occupant, Proof};
    use crate::jail::claims;

    /// The entry of the worktree that names its git directory.
    const DOT_GIT: &str = ".git";

    /// The file git reads attributes from, which change what it writes into
    /// the files it tracks.
    const ATTRIBUTES: &str = ".gitattributes";

    /// The file git reads ignore rules from.
    const RULES: &str = ".gitignore";

    /// The mode git gives a repository of its own in a listing.
    const GITLINK: &[u8] = b"160000";

    /// The entries of a worktree's own git directory that stay: the files that
    /// make it one, the index, which is made anew, and the log of its HEAD. Any
    /// other one, as the state of a merge or a bisection or a reference of the
    /// worktree's own, tells a gate more than the commit does.
    const KEPT: [&str; 6] = [
        "HEAD",
        "commondir",
        "gitdir",
        "config.worktree",
        "index",
        "logs",
    ];

    /// A Task worktree whose branch is at the commit to prove.
    pub(super) struct Site {
        task: TaskKey,
        main: PathBuf,
        tree: TaskWorktree,
        commit: ObjectId,
        _occupant: Arc<Occupant>,
    }

    /// What becomes of a path the commit or its rules name.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Known {
        /// The commit has it as a file or a link.
        Tracked,
        /// The commit has a repository of its own there, of which the hub's
        /// worktrees hold the empty folder.
        Gitlink,
        /// The rules of the commit ignore it, with all it holds.
        Ignored,
        /// It is a folder with one of the others in it.
        Above,
    }

    impl Site {
        /// Checks the worktree of `proof`, which belongs to the main checkout
        /// `main`, and sets it back to the commit, for the call `occupant`.
        ///
        /// # Errors
        ///
        /// Returns [`GateError::HeadMoved`] when the branch is not at the
        /// commit, which nothing is changed for, and as [`Site::restore`].
        pub(super) fn of(
            proof: &Proof,
            main: PathBuf,
            occupant: Arc<Occupant>,
        ) -> Result<Self, GateError> {
            let site = Self {
                task: proof.task.clone(),
                main,
                tree: proof.tree.clone(),
                commit: proof.commit.clone(),
                _occupant: occupant,
            };
            verify_pointers(&site.tree, &site.main)?;
            clear_own_locks(&site.tree);
            let found = site.branch_commit()?;
            if found.as_deref() != Some(site.commit.as_str()) {
                return Err(site.head_moved(found));
            }
            site.clear_git_dir()?;
            site.restore()?;
            Ok(site)
        }

        /// Clears the worktree's git directory of what a gate left, before any
        /// git runs, and keeps the commit the Task branch is at when it is
        /// another one than the gates prove. Only git run outside a jail
        /// moves the branch, so it is somebody's work.
        ///
        /// Returns that commit and every reference that keeps one of the Task;
        /// none when the branch did not move.
        ///
        /// # Errors
        ///
        /// Returns [`GateError::Files`] when an entry there cannot be removed,
        /// [`GateError::Worktree`] when the commit cannot be kept and
        /// [`GateError::Git`] when another git call fails.
        pub(super) fn keep_moved(&self) -> Result<(Option<String>, Vec<String>), GateError> {
            self.clear_git_dir()?;
            let found = self.branch_commit()?;
            let Some(moved) = found.filter(|found| found != self.commit.as_str()) else {
                return Ok((None, Vec::new()));
            };
            keep_stray(&self.main, &self.task, &moved, self.commit.as_str())?;
            let kept = stray_refs(&self.main, &self.task)?;
            Ok((Some(moved), kept))
        }

        /// Sets the worktree, its `HEAD` and the Task branch back after a gate,
        /// which nothing of runs any more, once [`Site::keep_moved`] kept
        /// `moved`.
        ///
        /// # Errors
        ///
        /// Returns [`GateError::HeadMoved`] when the branch is at another
        /// commit than `moved` by now, which stays there,
        /// [`GateError::Worktree`] when a pointer file does not hold, and as
        /// [`Site::restore`].
        pub(super) fn set_back(&self, moved: Option<&str>) -> Result<(), GateError> {
            let git_dir = &self.tree.git_dir;
            let head = git_dir.join("HEAD");
            let named = format!("ref: refs/heads/{}\n", self.tree.branch);
            let is_named = fs::symlink_metadata(&head).is_ok_and(|found| found.is_file())
                && fs::read(&head).is_ok_and(|text| text == named.as_bytes());
            if !is_named {
                if fs::symlink_metadata(&head).is_ok() {
                    remove(git_dir, OsStr::new("HEAD"))?;
                }
                fs::write(&head, named).map_err(|error| failed("write", &head, &error))?;
            }
            let found = self.branch_commit()?;
            if found.as_deref() != Some(self.commit.as_str()) {
                if found.is_some() && found.as_deref() != moved {
                    return Err(self.head_moved(found));
                }
                let none = "0".repeat(self.commit.as_str().len());
                let branch = self.branch();
                let args = [
                    "update-ref",
                    "--no-deref",
                    "-m",
                    "eawf: set back after a gate",
                    &branch,
                    self.commit.as_str(),
                    found.as_deref().unwrap_or(&none),
                ];
                run(&self.main, &args.map(OsStr::new))?;
            }
            verify_pointers(&self.tree, &self.main)?;
            clear_own_locks(&self.tree);
            self.restore()
        }

        /// Removes every entry of the worktree's git directory that is not one
        /// of [`KEPT`].
        ///
        /// # Errors
        ///
        /// Returns [`GateError::Files`].
        fn clear_git_dir(&self) -> Result<(), GateError> {
            let git_dir = &self.tree.git_dir;
            for name in names(git_dir)? {
                if !KEPT.iter().any(|kept| name == *kept) {
                    remove(git_dir, &name)?;
                }
            }
            Ok(())
        }

        /// The refusal of a branch that is at `found`.
        fn head_moved(&self, found: Option<String>) -> GateError {
            GateError::HeadMoved {
                task: self.task.clone(),
                commit: self.commit.clone(),
                found: found.unwrap_or_else(|| "no commit".to_owned()),
            }
        }

        fn branch(&self) -> String {
            format!("refs/heads/{}", self.tree.branch)
        }

        fn branch_commit(&self) -> Result<Option<String>, GitError> {
            eawf_git::repo::branch_commit(&self.main, &self.branch(), eawf_git::CALL_LIMIT)
        }

        /// Runs the closed git call `args` in the worktree.
        ///
        /// # Errors
        ///
        /// As [`run`].
        fn git(&self, args: &[&str]) -> Result<Vec<u8>, GitError> {
            let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
            run(&self.tree.path, &args)
        }

        /// Makes the worktree hold the commit, and besides it only what the
        /// rules of the commit ignore. A file that holds the commit's content
        /// already is not written, so a build tool finds it unchanged.
        ///
        /// # Errors
        ///
        /// Returns [`GateError::Git`] when a git call fails,
        /// [`GateError::Files`] when an entry cannot be read or removed and
        /// [`GateError::Differs`] when a file still differs.
        fn restore(&self) -> Result<(), GateError> {
            open_up(&self.tree.path)?;
            self.check_out()?;
            // The attributes of a file that is gone now may have decided what
            // the first checkout wrote.
            if self.sweep()? {
                self.check_out()?;
            }
            Ok(())
        }

        /// Writes each tracked file that differs from the commit. The index is
        /// made anew, as a gate can write the old one, and an entry of it can
        /// say that a changed file did not change or need not be there.
        ///
        /// # Errors
        ///
        /// Returns [`GateError::Git`], [`GateError::Files`] and
        /// [`GateError::Differs`].
        fn check_out(&self) -> Result<(), GateError> {
            let commit = self.commit.as_str();
            let write = ["read-tree", "--reset", "-u", "--no-sparse-checkout", commit];
            self.git(&["read-tree", "--empty"])?;
            self.git(&["read-tree", "--no-sparse-checkout", commit])?;
            // Notes in the index which files are the commit's already.
            self.git(&["diff", "--name-only"])?;
            self.git(&write)?;
            // To git a file with other line ends is the same one. It is not
            // what a checkout of the commit has.
            let mut other_ends = false;
            for entry in entries(&self.git(&["ls-files", "--eol", "-z"])?) {
                if let Some(path) = with_other_ends(entry) {
                    let file = self.tree.path.join(path);
                    fs::remove_file(&file).map_err(|error| failed("remove", &file, &error))?;
                    other_ends = true;
                }
            }
            if other_ends {
                self.git(&write)?;
            }
            // A repository in the folder of a gitlink is no difference here:
            // [`Site::sweep`] empties the folder.
            let left = self.git(&[
                "diff",
                "--name-only",
                "-z",
                "--no-renames",
                "--ignore-submodules=all",
            ])?;
            match claims::named(entries(&left)) {
                Some(paths) => Err(GateError::Differs(paths)),
                None => Ok(()),
            }
        }

        /// Removes every entry of the worktree that is neither in the commit
        /// nor ignored by its rules, a repository inside the worktree
        /// included. Whatever git did not name goes, so an entry it does not
        /// list, as an empty folder or a socket, does not stay unseen.
        ///
        /// Returns whether a file with git attributes went.
        ///
        /// # Errors
        ///
        /// Returns [`GateError::Git`] and [`GateError::Files`].
        fn sweep(&self) -> Result<bool, GateError> {
            let mut known = BTreeMap::new();
            let mut rules = Vec::new();
            for entry in entries(&self.git(&["ls-files", "--stage", "-z"])?) {
                let Some(tab) = entry.iter().position(|byte| *byte == b'\t') else {
                    continue;
                };
                let path = PathBuf::from(eawf_git::os_name(&entry[tab + 1..]));
                let kind = if entry.starts_with(GITLINK) {
                    Known::Gitlink
                } else {
                    Known::Tracked
                };
                // git reads no rules through a link.
                if entry.starts_with(b"100") && path.file_name() == Some(OsStr::new(RULES)) {
                    rules.push(path.clone());
                }
                learn(&mut known, path, kind);
            }
            for path in self.ignored(&rules)? {
                learn(&mut known, path, Known::Ignored);
            }
            let mut attributes = false;
            let mut folders = vec![PathBuf::new()];
            while let Some(folder) = folders.pop() {
                let at = self.tree.path.join(&folder);
                for name in names(&at)? {
                    let path = folder.join(&name);
                    if path == Path::new(DOT_GIT) {
                        continue;
                    }
                    let is_folder =
                        fs::symlink_metadata(at.join(&name)).is_ok_and(|found| found.is_dir());
                    match known.get(&path) {
                        Some(Known::Tracked) => {}
                        Some(Known::Ignored) if name != ATTRIBUTES => {}
                        Some(Known::Above) if is_folder => folders.push(path),
                        Some(Known::Gitlink) if is_folder => {
                            let inside = at.join(&name);
                            for name in names(&inside)? {
                                remove(&inside, &name)?;
                            }
                        }
                        _ => {
                            remove(&at, &name)?;
                            attributes |= name == ATTRIBUTES;
                        }
                    }
                }
            }
            Ok(attributes)
        }

        /// Lists what git does not track and the rule files `rules` of the
        /// commit or the operator's `info/exclude` ignore; a folder that is
        /// ignored with all it holds is one path. The worker cannot write
        /// `info/exclude`, which is in the main checkout.
        ///
        /// git is given the rules under a name of their own: it would read any
        /// file with the usual one, also one the commit does not have.
        ///
        /// # Errors
        ///
        /// Returns [`GateError::Git`] and [`GateError::Files`].
        fn ignored(&self, rules: &[PathBuf]) -> Result<Vec<PathBuf>, GateError> {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let name = format!(".eawf-rules-{}", stamp.as_nanos());
            let copies: Vec<PathBuf> = rules
                .iter()
                .map(|rules| self.tree.path.join(rules).with_file_name(&name))
                .collect();
            let listed = rules
                .iter()
                .zip(&copies)
                .try_for_each(|(rules, copy)| {
                    let rules = self.tree.path.join(rules);
                    let text = fs::read(&rules).map_err(|error| failed("read", &rules, &error))?;
                    fs::write(copy, text).map_err(|error| failed("write", copy, &error))
                })
                .and_then(|()| {
                    let mut args: Vec<OsString> =
                        ["ls-files", "-z", "--others", "--ignored", "--directory"]
                            .map(OsString::from)
                            .to_vec();
                    args.push(format!("--exclude-per-directory={name}").into());
                    let exclude = self.main.join(DOT_GIT).join("info").join("exclude");
                    if exclude.is_file() {
                        let mut from = OsString::from("--exclude-from=");
                        from.push(exclude);
                        args.push(from);
                    }
                    Ok(run(&self.tree.path, &args)?)
                });
            for copy in &copies {
                match fs::remove_file(copy) {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => {
                        return Err(failed("remove", copy, &error));
                    }
                    Ok(()) | Err(_) => {}
                }
            }
            Ok(entries(&listed?)
                .map(|path| eawf_git::os_name(path.strip_suffix(b"/").unwrap_or(path)).into())
                .collect())
        }
    }

    /// Notes that `path` is of the kind `kind`, and that each folder above it
    /// holds one that is known.
    fn learn(known: &mut BTreeMap<PathBuf, Known>, path: PathBuf, kind: Known) {
        for above in path.ancestors().skip(1) {
            if known.contains_key(above) {
                break;
            }
            known.insert(above.to_path_buf(), Known::Above);
        }
        known.insert(path, kind);
    }

    /// The entries of `printed`, which end with a NUL each.
    fn entries(printed: &[u8]) -> impl Iterator<Item = &[u8]> {
        printed
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
    }

    /// Returns the path of `entry`, a line of `git ls-files --eol`, when the
    /// file has other line ends than a checkout writes: those of the commit,
    /// or CRLF where an attribute asks for it.
    fn with_other_ends(entry: &[u8]) -> Option<OsString> {
        let tab = entry.iter().position(|byte| *byte == b'\t')?;
        let says = String::from_utf8_lossy(&entry[..tab]);
        let mut says = says.split_whitespace();
        let in_commit = says.next()?.strip_prefix("i/")?;
        let in_worktree = says.next()?.strip_prefix("w/")?;
        let expected = match says.any(|word| word == "eol=crlf") {
            true if in_commit == "lf" => "crlf",
            _ => in_commit,
        };
        // A link has no line ends.
        (!in_worktree.is_empty() && in_worktree != expected)
            .then(|| eawf_git::os_name(&entry[tab + 1..]))
    }

    /// Runs the closed git call `args` in `dir` and returns what it printed.
    ///
    /// # Errors
    ///
    /// Returns [`GitError`] when git cannot be started, fails or does not end.
    fn run<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<Vec<u8>, GitError> {
        let output = eawf_git::closed(dir, args, ADD_LIMIT)?;
        if output.status.success() {
            return Ok(output.stdout);
        }
        let command: Vec<_> = args
            .iter()
            .map(|arg| arg.as_ref().to_string_lossy())
            .collect();
        Err(GitError::Failed {
            command: command.join(" "),
            status: output
                .status
                .code()
                .map_or_else(|| "signal".to_owned(), |code| code.to_string()),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }

    /// Lets the owner read every folder and file below `root`, itself
    /// included, and removes what is neither a file, a folder nor a link: git
    /// passes over a folder it cannot list, whose files a gate may still open
    /// by name, and waits on a FIFO it opens. No link is followed.
    ///
    /// # Errors
    ///
    /// Returns [`GateError::Files`].
    fn open_up(root: &Path) -> Result<(), GateError> {
        let let_in = |path: &Path, needs: u32| {
            let mode = fs::symlink_metadata(path)?.permissions().mode();
            if mode & needs == needs {
                return Ok(());
            }
            fs::set_permissions(path, Permissions::from_mode(mode | needs))
        };
        let mut folders = vec![root.to_path_buf()];
        while let Some(folder) = folders.pop() {
            let_in(&folder, 0o700).map_err(|error| failed("open", &folder, &error))?;
            for name in names(&folder)? {
                let path = folder.join(&name);
                let found = fs::symlink_metadata(&path)
                    .map_err(|error| failed("read", &path, &error))?
                    .file_type();
                if found.is_dir() {
                    folders.push(path);
                } else if found.is_file() {
                    let_in(&path, 0o400).map_err(|error| failed("open", &path, &error))?;
                } else if !found.is_symlink() {
                    remove(&folder, &name)?;
                }
            }
        }
        Ok(())
    }

    /// Returns the names of the entries of `folder`.
    ///
    /// # Errors
    ///
    /// Returns [`GateError::Files`].
    fn names(folder: &Path) -> Result<Vec<OsString>, GateError> {
        fs::read_dir(folder)
            .and_then(|found| found.map(|entry| Ok(entry?.file_name())).collect())
            .map_err(|error| failed("list", folder, &error))
    }

    /// Removes the entry `name` of `folder` with all it holds, following no
    /// link.
    ///
    /// # Errors
    ///
    /// Returns [`GateError::Files`].
    fn remove(folder: &Path, name: &OsStr) -> Result<(), GateError> {
        Folder::open(folder)
            .and_then(|open| open.remove_all(name))
            .map_err(|error| failed("remove", &folder.join(name), &error))
    }

    fn failed(what: &str, path: &Path, error: &io::Error) -> GateError {
        let shown = claims::named([path.as_os_str().as_bytes()].into_iter());
        GateError::Files {
            what: format!("cannot {what} {}", shown.unwrap_or_default()),
            error: error.to_string(),
        }
    }

    #[cfg(test)]
    mod tests {
        use std::fs;

        use super::super::{GateError, Occupied};
        use super::Site;

        /// Git of the operator can move it at any time.
        #[test]
        fn gate_worktree_is_not_set_back_from_a_commit_that_was_not_kept()
        -> Result<(), Box<dyn std::error::Error>> {
            let root = tempfile::tempdir()?;
            let main = fs::canonicalize(root.path())?.join("main");
            fs::create_dir(&main)?;
            let git = |args: &[&str]| -> Result<String, Box<dyn std::error::Error>> {
                let output = eawf_layout::process::command("git")
                    .arg("-C")
                    .arg(&main)
                    .args(args)
                    .output()?;
                if !output.status.success() {
                    return Err(format!("git {args:?}: {output:?}").into());
                }
                Ok(String::from_utf8(output.stdout)?.trim().to_owned())
            };
            git(&["init", "--quiet", "--initial-branch=feature/abc"])?;
            git(&["config", "user.name", "n"])?;
            git(&["config", "user.email", ""])?;
            let commit = |what: &str| -> Result<String, Box<dyn std::error::Error>> {
                git(&["commit", "--quiet", "--allow-empty", "-m", what])?;
                git(&["rev-parse", "HEAD"])
            };
            let proved = commit("proved")?;
            let task = "ABC-0001".parse()?;
            let path = root.path().join("abc-0001");
            let tree = eawf_git::worktree::ensure(&main, &path, &task)?;
            let (kept, later) = (commit("kept")?, commit("later")?);
            let occupant = Occupied::default().take(&path).ok_or("occupied")?;
            let site = Site {
                task,
                main: main.clone(),
                tree,
                commit: proved.try_into()?,
                _occupant: occupant,
            };
            git(&["update-ref", &site.branch(), &kept])?;
            let (moved, _) = site.keep_moved()?;
            assert_eq!(moved.as_ref(), Some(&kept));
            git(&["update-ref", &site.branch(), &later])?;

            let refused = site.set_back(moved.as_deref());

            assert!(
                matches!(&refused, Err(GateError::HeadMoved { found, .. }) if *found == later),
                "{refused:?}"
            );
            assert_eq!(site.branch_commit()?, Some(later));
            Ok(())
        }
    }
}
