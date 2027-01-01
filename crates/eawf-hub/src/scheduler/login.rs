//! Pausing admission on a login that is rate-limited or expired.
//!
//! A login is a provider with its `accounts.<provider>.auth` value on this
//! hub. A rejected rate limit pauses admission on it until the provider's
//! reset, or for 15 minutes when the provider names none; an expired
//! Claude login pauses it until the login question is answered or the
//! operator saves a new token. Each pause is one `login.paused` record. While
//! a login is paused, admission starts no Run on it: a waiting Run is
//! rerouted by `routing.fallback` when another provider can take it, and
//! waits otherwise. A rate-limit pause files one notice, filed again in
//! place as Runs are rerouted. The pause ends at the provider's own reset,
//! so it is no standing cap. A hub that starts takes up the last pause of
//! each login again: until its reset, or while a login question waits for
//! its answer and the login was not renewed since.
//!
//! A waiting Run follows a change of `accounts.claude.auth`, as the answer
//! to the login question makes: it is routed again on the login named now,
//! and cancelled with the error [`LOGIN_CHANGED`] when nothing can take it,
//! as under `none`. Its Task can then be dispatched again.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eawf_config::model::{ClaudeAuth, ClaudeDriver, FallbackCause, Provider};
use eawf_jail::credential::ClaudeToken;
use eawf_layout::{Class, Repo, RuntimeKind};
use eawf_model::keys::ProjectCode;
use eawf_model::question::Gate;
use eawf_model::run::RunExitClass;
use eawf_model::runtime_ops::RunControl;
use eawf_model::urn::{Urn, UrnTarget};
use eawf_store::log::{NewRecord, replay_state};
use eawf_store::record::{
    self, Body, Driver, ErrorSide, LoginAuth, LoginPaused, Notice, PauseCause, Payload,
    RequestStamp, RunError, UtcMillis,
};
use serde::Deserialize as _;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::notice::{self, Cause};
use crate::ops::dispatch;
use crate::repo_state::RepoState;
use crate::resolve::repo_for;
use crate::route::{self, Outcome, Role, RouteQuery, RouteSettings};
use crate::server::Hub;
use crate::worker::codex::types::{AccountRateLimitsUpdatedNotification, method};
use crate::worker::login::{self, Asked, Look};
use crate::worker::supervise::{self, Left, Start};

/// How long a rate limit pauses its login when the provider names no
/// reset.
const DEFAULT_PAUSE: Duration = Duration::from_secs(15 * 60);

/// How often an expired login's pause looks whether its question still
/// waits for an answer and whether the operator saved a new token.
const QUESTION_POLL: Duration = Duration::from_secs(2);

/// The actor of the records a pause writes.
const HUB_ACTOR: &str = "hub";

/// The operation a cancel of a waiting Run is stamped with, as one the
/// operator sends.
const CONTROL: &str = "runtime.run.control.request";

/// The `run.error` code of a waiting Run cancelled as the login it waited
/// for is no longer the one chosen and no other can take it.
const LOGIN_CHANGED: &str = "login_changed";

/// The logins admission is paused on, shared by every repository of the
/// hub.
pub(crate) struct Logins {
    shared: Arc<Shared>,
}

struct Shared {
    pauses: Mutex<Vec<Pause>>,
    /// Bumped at each pause and each end of one, so admission asks again.
    changed: watch::Sender<u64>,
    /// The idempotency key of each cancel sent, as admission passes that
    /// overlap can find the same Run waiting.
    cancelled: Mutex<BTreeSet<String>>,
}

/// One standing pause.
struct Pause {
    provider: Provider,
    auth: LoginAuth,
    /// When it began. Two pauses can wait on the same question, as a new
    /// token ends a pause and leaves its question open.
    since: SystemTime,
    /// When admission resumes; `None` waits for the login question or a
    /// new token.
    until: Option<SystemTime>,
    /// The login question whose answer ends it; `None` for a rate limit.
    asked: Option<Asked>,
    /// The repository a rate-limit pause has its notice in; `None` for an
    /// expired login, and once a drain, which waits for every holder of the
    /// repository, began.
    state: Option<Arc<RepoState>>,
    /// The Runs rerouted off the login during the pause.
    rerouted: usize,
    /// The notice text last filed; `None` for an expired login, whose
    /// question is its inbox item, and for a pause a restart took up,
    /// whose notice stands from before.
    filed: Option<String>,
}

impl Pause {
    fn is(&self, provider: Provider, auth: LoginAuth) -> bool {
        self.provider == provider && self.auth == auth
    }

    /// Whether the pause holds its login at `now`; an expired login's
    /// pause holds until it is removed.
    fn holds(&self, now: SystemTime) -> bool {
        self.until.is_none_or(|until| now < until)
    }
}

/// One record a reroute pass leaves for [`file`].
pub(crate) enum Filing {
    /// The rate-limit notice of a pause with its counts.
    Notice {
        state: Arc<RepoState>,
        provider: Provider,
        text: String,
    },
    /// Why a waiting Run was cancelled.
    Cancelled {
        state: Arc<RepoState>,
        error: RunError,
    },
}

impl Default for Logins {
    fn default() -> Self {
        Self {
            shared: Arc::new(Shared {
                pauses: Mutex::new(Vec::new()),
                changed: watch::Sender::new(0),
                cancelled: Mutex::new(BTreeSet::new()),
            }),
        }
    }
}

impl fmt::Debug for Logins {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Logins")
            .field("pauses", &self.shared.lock().len())
            .finish_non_exhaustive()
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Vec<Pause>> {
        self.pauses.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn bump(&self) {
        self.changed.send_modify(|generation| *generation += 1);
    }
}

impl Logins {
    /// Whether admission on the login of `provider` with `auth` is paused
    /// now.
    pub(crate) fn paused(&self, provider: Provider, auth: LoginAuth) -> bool {
        let now = SystemTime::now();
        self.shared
            .lock()
            .iter()
            .any(|pause| pause.is(provider, auth) && pause.holds(now))
    }

    /// Returns when the rate-limit pause of the login of `provider` with
    /// `auth` ends; `None` when no such pause holds it now.
    pub(crate) fn rate_limited_until(
        &self,
        provider: Provider,
        auth: LoginAuth,
    ) -> Option<SystemTime> {
        let now = SystemTime::now();
        self.shared
            .lock()
            .iter()
            .filter(|pause| pause.is(provider, auth) && pause.holds(now))
            .find_map(|pause| pause.until)
    }

    /// A receiver that changes at each pause and each end of one.
    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.shared.changed.subscribe()
    }

    /// Reroutes each of `waiting`, a waiting Run of its repository, whose
    /// login is paused, as its dispatch would route it with every paused
    /// login held; a Run no other provider can take keeps its route and
    /// waits, and so does one that goes on with a session of its provider.
    /// Runs under the admission queue's lock, so it only reads
    /// settings files and writes nothing.
    ///
    /// Each Run whose Claude login the settings no longer name is first
    /// routed on the one they name now, or sent a cancel, which the next
    /// admission pass acts on.
    ///
    /// Returns the rate-limit notices whose counts changed and the errors
    /// of the Runs cancelled, which [`file`] then files.
    pub(crate) fn reroute<'w>(
        &self,
        hub: &Hub,
        waiting: impl Iterator<Item = (&'w Arc<RepoState>, &'w mut Start)>,
    ) -> Vec<Filing> {
        let now = SystemTime::now();
        let mut pauses = self.shared.lock();
        let held: Vec<(Provider, FallbackCause)> = pauses
            .iter()
            .filter(|pause| pause.holds(now))
            .map(|pause| {
                let cause = match pause.until {
                    Some(_) => FallbackCause::RateLimited,
                    // An expired login has no fall-back cause of its own;
                    // the provider cannot take a Run, as if unavailable.
                    None => FallbackCause::Unavailable,
                };
                (pause.provider, cause)
            })
            .collect();
        let mut still_waiting = vec![0_usize; pauses.len()];
        let mut filings = Vec::new();
        for (state, start) in waiting {
            if renamed(hub, state, start.route.provider, start.auth) && !follow(hub, state, start) {
                filings.extend(self.cancel(hub, state, start));
                continue;
            }
            let Some(at) = pauses
                .iter()
                .position(|pause| pause.is(start.route.provider, start.auth) && pause.holds(now))
            else {
                continue;
            };
            if start.holds_session() {
                continue;
            }
            if reroute_start(hub, state, start, &held) {
                pauses[at].rerouted += 1;
            } else {
                still_waiting[at] += 1;
            }
        }
        for (pause, waiting) in pauses.iter_mut().zip(still_waiting) {
            let (Some(filed), Some(until), Some(state)) = (&pause.filed, pause.until, &pause.state)
            else {
                continue;
            };
            if !pause.holds(now) {
                continue;
            }
            let text = rate_limit_text(pause.provider, until, pause.rerouted, waiting);
            if *filed != text {
                filings.push(Filing::Notice {
                    state: Arc::clone(state),
                    provider: pause.provider,
                    text: text.clone(),
                });
                pause.filed = Some(text);
            }
        }
        filings
    }

    /// Sends the waiting Run of `start` in `state` a cancel, as the Claude
    /// login changed and nothing can take the Run, and asks admission again
    /// to act on it.
    ///
    /// Returns the error to file; `None` when the Run is no longer live or
    /// was sent this cancel before.
    fn cancel(&self, hub: &Hub, state: &Arc<RepoState>, start: &Start) -> Option<Filing> {
        let (run, project) = (&start.run, state.project());
        let key = format!("hub-login-{project}-{run}");
        let request = json!({"run": run, "control": "cancel"});
        let stamp = RequestStamp::new(CONTROL, &key, &request).ok()?;
        hub.workers
            .send(run, project, &stamp, RunControl::Cancel)
            .ok()?;
        let first = self
            .shared
            .cancelled
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key);
        if !first {
            return None;
        }
        self.shared.bump();
        Some(Filing::Cancelled {
            state: Arc::clone(state),
            error: RunError {
                run: run.clone(),
                code: LOGIN_CHANGED.to_owned(),
                class: ErrorSide::Hub,
                message: format!(
                    "{LOGIN_CHANGED}: accounts.claude.auth changed while {run} waited, and it cannot start on the login set now; dispatch {} again",
                    start.task
                ),
                diagnostic_ref: None,
            },
        })
    }

    /// Starts the rate-limit pause of the login of `provider` with `auth`
    /// until `until`, hit by a Run of `state`, unless a pause that ends no
    /// earlier already holds it.
    ///
    /// Returns the text of the notice to file when the pause is new or
    /// lasts longer.
    fn pause_until(
        &self,
        state: &Arc<RepoState>,
        provider: Provider,
        auth: LoginAuth,
        until: SystemTime,
    ) -> Option<String> {
        let now = SystemTime::now();
        let mut pauses = self.shared.lock();
        pauses.retain(|pause| pause.holds(now));
        match pauses.iter_mut().find(|pause| pause.is(provider, auth)) {
            Some(pause) if pause.until.is_none_or(|standing| standing >= until) => None,
            Some(pause) => {
                pause.until = Some(until);
                let text = rate_limit_text(provider, until, pause.rerouted, 0);
                pause.filed = Some(text.clone());
                Some(text)
            }
            None => {
                let text = rate_limit_text(provider, until, 0, 0);
                pauses.push(Pause {
                    provider,
                    auth,
                    since: now,
                    until: Some(until),
                    asked: None,
                    state: Some(Arc::clone(state)),
                    rerouted: 0,
                    filed: Some(text.clone()),
                });
                Some(text)
            }
        }
    }
}

/// Pauses admission on the login of `provider` with `auth` when the
/// provider message `payload`, which a Run of `state` forwarded, is a
/// rejected rate limit: writes `login.paused`, files the pause's notice,
/// asks admission again so queued Runs reroute, and ends the pause at the
/// reset. A message of any other kind, or a limit no later than the pause
/// standing, changes nothing.
pub(crate) async fn observe(
    logins: &Logins,
    state: &Arc<RepoState>,
    provider: Provider,
    auth: LoginAuth,
    payload: &Value,
) {
    let Some(resets_at) = rejection(provider, payload) else {
        return;
    };
    let now = SystemTime::now();
    let until = resets_at.unwrap_or(now + DEFAULT_PAUSE);
    if until <= now {
        return;
    }
    let Some(text) = logins.pause_until(state, provider, auth, until) else {
        return;
    };
    paused(state, provider, auth, Some(until), PauseCause::RateLimited).await;
    if let Err(error) = notice::file(state, Cause::RateLimited, subject(provider), text).await {
        tracing::error!(%error, "the rate_limited notice was not filed");
    }
    logins.shared.bump();
    end_at_reset(logins, state, provider, auth);
}

/// Ends the rate-limit pause of the login of `provider` with `auth` at its
/// reset, on its own task. Once the hub of `state` drains, the pause lets
/// go of its repository and stays until the hub exits.
fn end_at_reset(logins: &Logins, state: &RepoState, provider: Provider, auth: LoginAuth) {
    let shared = Arc::clone(&logins.shared);
    let draining = state.draining();
    tokio::spawn(async move {
        tokio::select! {
            () = end_rate_limit(&shared, provider, auth) => {}
            () = draining => {
                for pause in shared.lock().iter_mut() {
                    if pause.is(provider, auth) {
                        pause.state = None;
                    }
                }
            }
        }
    });
}

/// Whether a login question of a repository `hub` registers was opened or
/// answered at `since` or later, as the repositories' logs say. A log that
/// cannot be read is logged and holds none. The logs share no sequence with
/// the record `since` is the time of, so the times are compared.
pub(crate) async fn asked_since(hub: &Hub, since: &UtcMillis) -> bool {
    let entries = match hub.registry.list() {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(?error, "no login question is looked for");
            return false;
        }
    };
    let since = since.clone();
    let read = tokio::task::spawn_blocking(move || {
        let mut asked = false;
        for entry in entries {
            let repo = Repo {
                main_root: entry.main_root,
                class: Class::Managed,
            };
            let replayed = replay_state(&repo.runtime_path(RuntimeKind::Log), |record| {
                if let Payload::Inline(Body::QuestionSet(opened)) = &record.payload {
                    // The fixed-width UTC form sorts as the time it names.
                    asked |= record.at.as_str() >= since.as_str()
                        && opened
                            .questions
                            .iter()
                            .any(|question| question.gate == Gate::Login);
                }
            });
            if let Err(error) = replayed {
                tracing::warn!(project = entry.code.as_str(), %error, "no login question is looked for in the repository");
            }
        }
        asked
    });
    read.await.unwrap_or_else(|error| {
        tracing::warn!(%error, "the look for a login question did not finish");
        false
    })
}

/// Before the retry of a Run of `start` that ended with `class`: an
/// expired Claude login pauses admission on its login with no end and
/// raises the login question from `state`'s repository, unless a pause
/// holds the login already or the settings name another login since. The
/// retry then waits in the queue until the question is answered or the
/// operator signs in again.
pub(crate) async fn before_retry(
    hub: &Arc<Hub>,
    state: &Arc<RepoState>,
    start: &Start,
    class: RunExitClass,
) {
    let (provider, auth) = (start.route.provider, start.auth);
    if class != RunExitClass::LoginExpired
        || provider != Provider::Claude
        || hub.scheduler.logins.paused(provider, auth)
        || renamed(hub, state, provider, auth)
    {
        return;
    }
    // Taken before the question is raised, which can last seconds, so a
    // new token meanwhile ends the pause.
    let since = SystemTime::now();
    paused(state, provider, auth, None, PauseCause::LoginExpired).await;
    match login::raise(hub, &state.repo().main_root).await {
        Ok(asked) => hold_for_answer(hub, provider, auth, since, asked, state.project().clone()),
        // With no question nothing would tell the operator of the pause,
        // so admission goes on.
        Err(refusal) => {
            tracing::error!(
                ?refusal,
                "the login question was not raised; admission is not paused"
            );
        }
    }
}

/// Pauses admission on the login of `provider` with `auth`, expired at
/// `since`, until the login question `asked` waits no longer or the operator
/// signs in again, for a Run of the repository `project`.
fn hold_for_answer(
    hub: &Arc<Hub>,
    provider: Provider,
    auth: LoginAuth,
    since: SystemTime,
    asked: Asked,
    project: ProjectCode,
) {
    let shared = &hub.scheduler.logins.shared;
    {
        let mut pauses = shared.lock();
        pauses.retain(|pause| !pause.is(provider, auth));
        pauses.push(Pause {
            provider,
            auth,
            since,
            until: None,
            asked: Some(asked.clone()),
            state: None,
            rerouted: 0,
            filed: None,
        });
    }
    shared.bump();
    let hub = Arc::clone(hub);
    tokio::spawn(async move {
        end_expired(&hub, provider, auth, since, &asked, &project).await;
    });
}

/// Whether the operator saved a Claude token after `since`, when the plan
/// login expired or a Run that found it expired was launched; never for an
/// API key, which no file holds.
///
/// The token file's modification time tells it, as `eawf setup
/// --claude-token` writes the file anew; a file that holds no usable token
/// never counts. A time equal to `since` is not newer, as a coarse file
/// system rounds it down. A time still to come, as after the clock was set
/// back, does not count until it has passed: it would end every later pause
/// at once.
pub(crate) fn signed_in_since(hub: &Hub, auth: LoginAuth, since: SystemTime) -> bool {
    let file = &hub.workers.claude_token;
    auth == LoginAuth::Subscription
        && ClaudeToken::read(file).is_ok()
        && std::fs::metadata(file)
            .and_then(|token| token.modified())
            .is_ok_and(|modified| since < modified && modified <= SystemTime::now())
}

/// Whether the Claude login with `auth` that expired at `at`, or in a Run
/// launched then, under the last hub, may work again for this one: the
/// operator saved a token since, or the login is an API key, which a hub
/// reads only at its start.
pub(crate) fn renewed_since(hub: &Hub, auth: LoginAuth, at: &UtcMillis) -> bool {
    match auth {
        LoginAuth::ApiKey => true,
        LoginAuth::Subscription => {
            system_time(at).is_some_and(|since| signed_in_since(hub, auth, since))
        }
    }
}

/// One `login.paused` record of a repository, read at the hub's start.
pub(crate) struct Recorded {
    /// The repository that holds it.
    pub state: Arc<RepoState>,
    /// When it was written, by the clock of then.
    pub at: UtcMillis,
    /// The pause.
    pub pause: LoginPaused,
}

/// Takes up the pauses the last hub held, from the records `recorded` of
/// every repository: the last record of each login pauses admission on it
/// until its end, and one with no end while a login question waits for its
/// answer, unless the login was renewed since. The last hub may have
/// stopped before it raised that question, which is raised here then.
/// Writes no pause and files no notice, as both stand from before.
///
/// `recorded` holds the records of each repository in the order of its log,
/// which decides within one repository, as the clock may have been set
/// back. Two repositories share no sequence, so between their last records
/// the times decide.
pub(crate) async fn restore(hub: &Arc<Hub>, recorded: Vec<Recorded>) {
    let login = |record: &Recorded| (record.pause.provider, record.pause.auth);
    let mut last: Vec<Recorded> = Vec::new();
    for record in recorded {
        last.retain(|other| {
            login(other) != login(&record) || !Arc::ptr_eq(&other.state, &record.state)
        });
        last.push(record);
    }
    // The fixed-width UTC form sorts as the time it names.
    last.sort_by(|a, b| a.at.as_str().cmp(b.at.as_str()));
    let last = last.iter().enumerate().filter(|(at, record)| {
        !last[at + 1..]
            .iter()
            .any(|later| login(later) == login(record))
    });
    let logins = &hub.scheduler.logins;
    let now = SystemTime::now();
    for (_, Recorded { state, at, pause }) in last {
        let provider = match pause.provider {
            record::Provider::Claude => Provider::Claude,
            record::Provider::Codex => Provider::Codex,
        };
        let auth = pause.auth;
        if let Some(until) = &pause.until {
            let Some(until) = system_time(until).filter(|until| *until > now) else {
                continue;
            };
            logins.shared.lock().push(Pause {
                provider,
                auth,
                since: now,
                until: Some(until),
                asked: None,
                state: Some(Arc::clone(state)),
                rerouted: 0,
                filed: None,
            });
            end_at_reset(logins, state, provider, auth);
        } else if !renewed_since(hub, auth, at) {
            let asked = match login::waiting_anywhere(hub).await {
                Ok(None) if !asked_since(hub, at).await => {
                    login::raise(hub, &state.repo().main_root).await.map(Some)
                }
                asked => asked,
            };
            match asked {
                Ok(Some(asked)) => {
                    let since = system_time(at).unwrap_or(now);
                    hold_for_answer(hub, provider, auth, since, asked, state.project().clone());
                }
                Ok(None) => {}
                Err(refusal) => {
                    tracing::error!(
                        ?refusal,
                        "the login question was not found or raised; admission is not paused"
                    );
                }
            }
        }
    }
    logins.shared.bump();
}

/// Files each of `filings`: a notice in place of the one before it, an
/// error with its Run.
pub(crate) async fn file(filings: Vec<Filing>) {
    for filing in filings {
        match filing {
            Filing::Notice {
                state,
                provider,
                text,
            } => {
                let filed = notice::file(&state, Cause::RateLimited, subject(provider), text).await;
                if let Err(error) = filed {
                    tracing::error!(%error, "the rate_limited notice was not filed again");
                }
            }
            Filing::Cancelled { state, error } => {
                let run = error.run.clone();
                let written = match state.submit(NewRecord {
                    actor: HUB_ACTOR.to_owned(),
                    body: Body::RunError(error),
                }) {
                    Ok(acknowledgement) => acknowledgement.await.map(drop),
                    Err(error) => Err(error),
                };
                if let Err(error) = written {
                    tracing::error!(run = run.as_str(), %error, "the reason of the Run's cancel was not written");
                }
            }
        }
    }
}

/// Whether the settings name now another login for the Claude Runs of
/// `state` than `auth`, on which a Run of `provider` was routed; never for
/// Codex, and not while the login is unset or the settings cannot be read.
fn renamed(hub: &Hub, state: &RepoState, provider: Provider, auth: LoginAuth) -> bool {
    provider == Provider::Claude
        && dispatch::effective(&hub.workers.user_config, state.repo())
            .ok()
            .and_then(|effective| dispatch::logins(&effective).ok()?.claude)
            .is_some_and(|now| {
                !matches!(
                    (now, auth),
                    (ClaudeAuth::Subscription, LoginAuth::Subscription)
                        | (ClaudeAuth::ApiKey, LoginAuth::ApiKey)
                )
            })
}

/// Routes `start`, a waiting Run of `state`, on the login the settings name
/// now, where it starts a new session: none resumes across a change of
/// login.
///
/// Returns whether the Run can start so. One that goes on with its own
/// session after a hub restart cannot, nor can one whose opening is written
/// for a provider it would leave.
fn follow(hub: &Hub, state: &RepoState, start: &mut Start) -> bool {
    let provider = start.route.provider;
    if start.resume.is_some() || !reroute_start(hub, state, start, &[]) {
        return false;
    }
    if let Some(retry) = &mut start.retry_of {
        retry.left = Left::default();
    }
    start.opened.is_none() || start.route.provider == provider
}

/// Reads whether the provider message `payload` of a `provider` worker is
/// a rejected rate limit: a Claude `rate_limit_event` with status
/// `rejected`, or a Codex `account/rateLimits/updated` that names a
/// `rateLimitReachedType`.
///
/// Returns `None` for any other message, else the reset the provider
/// names: Claude's `resetsAt`, or the latest of Codex's windows.
fn rejection(provider: Provider, payload: &Value) -> Option<Option<SystemTime>> {
    let seconds: Option<i64> = match provider {
        Provider::Claude => {
            if payload.get("type").and_then(Value::as_str) != Some("rate_limit_event") {
                return None;
            }
            let info = payload.get("rate_limit_info")?;
            if info.get("status").and_then(Value::as_str) != Some("rejected") {
                return None;
            }
            info.get("resetsAt").and_then(Value::as_i64)
        }
        Provider::Codex => {
            if payload.get("method").and_then(Value::as_str)
                != Some(method::ACCOUNT_RATE_LIMITS_UPDATED)
            {
                return None;
            }
            let params = payload.get("params")?;
            let snapshot = AccountRateLimitsUpdatedNotification::deserialize(params)
                .ok()?
                .rate_limits;
            snapshot.rate_limit_reached_type?;
            [snapshot.primary, snapshot.secondary]
                .into_iter()
                .flatten()
                .filter_map(|window| window.resets_at)
                .max()
        }
    };
    Some(
        seconds
            .and_then(|seconds| u64::try_from(seconds).ok())
            .and_then(|seconds| UNIX_EPOCH.checked_add(Duration::from_secs(seconds))),
    )
}

/// Ends the rate-limit pause of the login of `provider` with `auth` once
/// the wall clock passes its end, which a longer limit may move: clears
/// its notice and asks admission again. Returns at once when no such
/// pause holds the login.
async fn end_rate_limit(shared: &Shared, provider: Provider, auth: LoginAuth) {
    let pause = loop {
        let now = SystemTime::now();
        let remaining = {
            let mut pauses = shared.lock();
            let Some(at) = pauses
                .iter()
                .position(|pause| pause.is(provider, auth) && pause.until.is_some())
            else {
                return;
            };
            match pauses[at]
                .until
                .and_then(|until| until.duration_since(now).ok())
            {
                Some(remaining) if !remaining.is_zero() => remaining,
                Some(_) | None => break pauses.remove(at),
            }
        };
        // The monotonic sleep can end before the wall clock reaches the
        // end, so the end is read again after it.
        tokio::time::sleep(remaining).await;
    };
    let about = subject(provider);
    let cleared = Notice {
        key: notice::key(Cause::RateLimited, about.as_ref()),
        code: Cause::RateLimited.as_str().to_owned(),
        text: format!(
            "{} login is no longer rate limited",
            provider_name(provider)
        ),
        subject: about,
        cleared: true,
    };
    shared.bump();
    let Some(state) = pause.state else {
        return;
    };
    let written = match state.submit(NewRecord {
        actor: HUB_ACTOR.to_owned(),
        body: Body::Notice(cleared),
    }) {
        Ok(acknowledgement) => acknowledgement.await.map(drop),
        Err(error) => Err(error),
    };
    if let Err(error) = written {
        tracing::error!(%error, "the rate_limited notice was not cleared");
    }
}

/// Ends the expired-login pause of `provider` with `auth` that began at
/// `since` once the operator saved a new token, or once the login question
/// `asked`, which may be in another repository of `hub`, is known to wait no
/// longer; a pause that began later stays. When
/// the folder of the question's repository is gone, nobody can answer it,
/// so the end is logged and a notice tells the operator, in the repository
/// `project`, whose Run hit the pause.
async fn end_expired(
    hub: &Arc<Hub>,
    provider: Provider,
    auth: LoginAuth,
    since: SystemTime,
    asked: &Asked,
    project: &ProjectCode,
) {
    let gone = loop {
        tokio::time::sleep(QUESTION_POLL).await;
        if signed_in_since(hub, auth, since) {
            break false;
        }
        match login::look(hub, asked).await {
            Look::Waits => {}
            Look::Settled => break false,
            Look::FolderGone => break true,
        }
    };
    let shared = &hub.scheduler.logins.shared;
    let ended = shared
        .lock()
        .extract_if(.., |pause| {
            pause.is(provider, auth) && pause.since == since && pause.asked.as_ref() == Some(asked)
        })
        .count()
        > 0;
    if ended && gone {
        let text = format!(
            "the folder of repository {} is gone with the open login question of {}; admission goes on; run eawf repo prune; if Runs still fail, make a new token with claude setup-token, save it with eawf setup --claude-token and answer the next login question with a command that eawf question list prints for it",
            asked.project(),
            provider_name(provider)
        );
        tracing::warn!("{text}");
        tell(hub, project, subject(provider), text).await;
    }
    shared.bump();
}

/// Files the `login_expired` notice `text` about `about` in the repository
/// `project`, or in the first registered one that opens when that one does
/// not. A notice no repository takes is logged, as the pause ended either
/// way.
async fn tell(hub: &Arc<Hub>, project: &ProjectCode, about: Option<Urn>, text: String) {
    let mut entries = match hub.registry.list() {
        Ok(entries) => entries,
        Err(refusal) => {
            tracing::error!(?refusal, "the login_expired notice was not filed");
            return;
        }
    };
    entries.sort_by_key(|entry| entry.code != *project);
    for entry in entries {
        let Ok(state) = repo_for(hub, &entry.main_root).await else {
            continue;
        };
        match notice::file(&state, Cause::LoginExpired, about.clone(), text.clone()).await {
            Ok(_) => return,
            Err(error) => {
                tracing::error!(project = entry.code.as_str(), %error, "the login_expired notice was not filed");
            }
        }
    }
}

/// Routes `start`, a waiting Run of `state`, again with `held` held, as
/// its dispatch would: the route, then the driver's program, the login
/// and the credential of the provider it lands on.
///
/// Returns whether it was routed; on any refusal it keeps its route.
fn reroute_start(
    hub: &Hub,
    state: &RepoState,
    start: &mut Start,
    held: &[(Provider, FallbackCause)],
) -> bool {
    let Ok(effective) = dispatch::effective(&hub.workers.user_config, state.repo()) else {
        return false;
    };
    let (Ok(settings), Ok(logins)) = (
        RouteSettings::read(&effective),
        dispatch::logins(&effective),
    ) else {
        return false;
    };
    let mut availability = hub.workers.availability();
    availability.held.extend_from_slice(held);
    let query = RouteQuery {
        activity: Some(dispatch::route_activity(start.activity)),
        role: Role::Executor,
        size: None,
        other_than: None,
    };
    let Some(Outcome::Launch(launch)) = route::resolve(&settings, &availability, &query)
        .outcomes
        .into_iter()
        .next()
    else {
        return false;
    };
    let claude = logins.claude.unwrap_or(ClaudeAuth::None);
    let Ok(Ok(program)) = supervise::prepare(&hub.workers, &launch, claude, logins.driver) else {
        return false;
    };
    let Ok(auth) = dispatch::login_of(&start.task, launch.provider, &logins) else {
        return false;
    };
    if hub.workers.credential(launch.provider, auth).is_err() {
        return false;
    }
    start.driver = (launch.provider == Provider::Claude).then_some(match logins.driver {
        ClaudeDriver::Sdk => Driver::Sdk,
        ClaudeDriver::Cli => Driver::Cli,
    });
    start.route = launch;
    start.auth = auth;
    start.program = program;
    true
}

/// Writes the `login.paused` record of the login of `provider` with
/// `auth` into `state`; a store failure is logged, as the pause holds
/// either way.
async fn paused(
    state: &RepoState,
    provider: Provider,
    auth: LoginAuth,
    until: Option<SystemTime>,
    cause: PauseCause,
) {
    let record = LoginPaused {
        provider: match provider {
            Provider::Claude => record::Provider::Claude,
            Provider::Codex => record::Provider::Codex,
        },
        auth,
        until: until.and_then(utc_millis),
        cause,
    };
    let written = match state.submit(NewRecord {
        actor: HUB_ACTOR.to_owned(),
        body: Body::LoginPaused(record),
    }) {
        Ok(acknowledgement) => acknowledgement.await.map(drop),
        Err(error) => Err(error),
    };
    if let Err(error) = written {
        tracing::error!(%error, "the login.paused record was not written");
    }
}

/// The text of a rate-limit pause's notice.
fn rate_limit_text(
    provider: Provider,
    until: SystemTime,
    rerouted: usize,
    waiting: usize,
) -> String {
    format!(
        "{} login is rate limited until {}; {rerouted} Tasks rerouted, {waiting} waiting",
        provider_name(provider),
        utc_seconds(until)
    )
}

/// The URN of the setting that names `provider`'s login, which a
/// rate-limit notice is about; `None` would file the notice about the
/// repository as a whole.
fn subject(provider: Provider) -> Option<Urn> {
    let leaf = format!("accounts.{}.auth", provider_name(provider));
    Urn::new(UrnTarget::Setting(leaf.parse().ok()?)).ok()
}

const fn provider_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "claude",
        Provider::Codex => "codex",
    }
}

/// `time` as RFC 3339 UTC with seconds.
fn utc_seconds(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    eawf_layout::civil::rfc3339_seconds(seconds)
}

/// `time` as a record's millisecond time; `None` before 1970 or past
/// 9999.
fn utc_millis(time: SystemTime) -> Option<UtcMillis> {
    let since = time.duration_since(UNIX_EPOCH).ok()?;
    let text = eawf_layout::civil::rfc3339_millis(since.as_secs(), since.subsec_millis());
    UtcMillis::try_from(text).ok()
}

/// The time a record's `at` names; `None` before 1970.
pub(super) fn system_time(at: &UtcMillis) -> Option<SystemTime> {
    let text = at.as_str();
    let number = |range: std::ops::Range<usize>| text.get(range)?.parse::<u32>().ok();
    let days = eawf_layout::civil::days_from_civil(
        number(0..4)?.into(),
        number(5..7)?.into(),
        number(8..10)?.into(),
    );
    let of_day = u64::from(number(11..13)?) * 3_600
        + u64::from(number(14..16)?) * 60
        + u64::from(number(17..19)?);
    let millis = u64::from(number(20..23)?);
    let seconds = u64::try_from(days).ok()? * 86_400 + of_day;
    UNIX_EPOCH.checked_add(Duration::from_millis(seconds * 1_000 + millis))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use eawf_config::model::Provider;
    use serde_json::json;

    use super::rejection;

    fn at(seconds: u64) -> Option<SystemTime> {
        Some(UNIX_EPOCH + Duration::from_secs(seconds))
    }

    #[test]
    fn rejection_reads_a_rejected_claude_event_with_its_reset() {
        let event = json!({
            "type": "rate_limit_event",
            "rate_limit_info": {"status": "rejected", "resetsAt": 1_800_000_000},
        });
        assert_eq!(rejection(Provider::Claude, &event), Some(at(1_800_000_000)));
        let no_reset =
            json!({"type": "rate_limit_event", "rate_limit_info": {"status": "rejected"}});
        assert_eq!(rejection(Provider::Claude, &no_reset), Some(None));
        let negative = json!({
            "type": "rate_limit_event",
            "rate_limit_info": {"status": "rejected", "resetsAt": -1},
        });
        assert_eq!(rejection(Provider::Claude, &negative), Some(None));
    }

    #[test]
    fn rejection_ignores_allowed_limits_other_messages_and_the_other_provider() {
        for payload in [
            json!({"type": "rate_limit_event", "rate_limit_info": {"status": "allowed", "resetsAt": 1}}),
            json!({"type": "rate_limit_event", "rate_limit_info": {"status": "allowed_warning"}}),
            json!({"type": "rate_limit_event"}),
            json!({"type": "assistant", "error": "rate_limit"}),
            json!({"type": "result", "subtype": "success"}),
            json!(null),
            json!([]),
        ] {
            assert_eq!(rejection(Provider::Claude, &payload), None, "{payload}");
            assert_eq!(rejection(Provider::Codex, &payload), None, "{payload}");
        }
    }

    #[test]
    fn rejection_reads_a_reached_codex_limit_with_its_latest_window() {
        let updated = |reached: serde_json::Value| {
            json!({
                "method": "account/rateLimits/updated",
                "params": {"rateLimits": {
                    "primary": {"usedPercent": 100, "resetsAt": 1_800_000_000},
                    "secondary": {"usedPercent": 40, "resetsAt": 1_800_003_600},
                    "rateLimitReachedType": reached,
                }},
            })
        };
        let reached = updated(json!("rate_limit_reached"));
        assert_eq!(
            rejection(Provider::Codex, &reached),
            Some(at(1_800_003_600))
        );
        assert_eq!(rejection(Provider::Claude, &reached), None);
        assert_eq!(rejection(Provider::Codex, &updated(json!(null))), None);
        let bare = json!({
            "method": "account/rateLimits/updated",
            "params": {"rateLimits": {"rateLimitReachedType": "rate_limit_reached"}},
        });
        assert_eq!(rejection(Provider::Codex, &bare), Some(None));
        let unknown = json!({
            "method": "account/rateLimits/updated",
            "params": {"rateLimits": {"rateLimitReachedType": "rate_limit_reached", "extra": 1}},
        });
        assert_eq!(rejection(Provider::Codex, &unknown), None);
    }
}

/// The admission tests of a paused login, on hubs whose Runs launch the
/// fake worker; the jail-off back end runs on Linux only.
#[cfg(all(test, target_os = "linux"))]
mod admission_tests {
    use std::error::Error;
    use std::fs;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use eawf_config::model::Provider;
    use eawf_model::question::{Gate, QuestionStatus};
    use eawf_store::log::NewRecord;
    use eawf_store::record::{
        self, Body, LoginAuth, LoginPaused, PauseCause, RequestStamp, WriterInfo,
    };
    use serde_json::{Value, json};

    use super::{QUESTION_POLL, Recorded, end_expired, observe, restore, utc_millis};
    use crate::repo_state::RepoState;
    use crate::resolve::repo_for;
    use crate::scheduler::queue::testing::{Fixture, SUBSCRIPTION, TestResult, WAIT, task};
    use crate::worker::codex::session::tests as codex;
    use crate::worker::login::tests::managed;
    use crate::worker::login::{Asked, raise};
    use crate::worker::supervise::Launcher;

    /// Claude on the plan login and Codex on an API key.
    const BOTH: &str = "schema_version = \"2.0\"\n[accounts.claude]\nauth = \"subscription\"\n[accounts.codex]\nauth = \"api_key\"\n";

    /// [`BOTH`] with no fall-back to Codex.
    const NO_FALLBACK: &str = "schema_version = \"2.0\"\n[accounts.claude]\nauth = \"subscription\"\n[accounts.codex]\nauth = \"api_key\"\n[routing]\nfallback = { on = [\"rate_limited\", \"unavailable\"], to = [\"claude\"] }\n";

    /// Memory no admission refuses, in MB.
    const PLENTY_MB: u64 = 1 << 30;

    async fn repository(fixture: &Fixture) -> Result<Arc<RepoState>, Box<dyn Error>> {
        repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}").into())
    }

    /// Waits until `ready` holds, looking every 50 ms up to [`WAIT`].
    async fn until(
        what: &str,
        mut ready: impl FnMut() -> Result<bool, Box<dyn Error>>,
    ) -> TestResult {
        let deadline = tokio::time::Instant::now() + WAIT;
        while !ready()? {
            if tokio::time::Instant::now() > deadline {
                return Err(format!("{what} did not happen").into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }

    /// The Run the dispatch answer `answer` names.
    fn run_of(answer: &Value) -> Result<String, Box<dyn Error>> {
        answer["run"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("the dispatch named no Run: {answer}").into())
    }

    /// The providers of the `run.launch` records of `run`.
    fn launched_on(fixture: &Fixture, run: &str) -> Result<Vec<String>, Box<dyn Error>> {
        Ok(fixture
            .of("run.launch")?
            .into_iter()
            .filter(|launch| launch["run"] == run)
            .filter_map(|launch| launch["provider"].as_str().map(str::to_owned))
            .collect())
    }

    /// The waiting cause of `run` in the repository's queue.
    async fn waiting(fixture: &Fixture, run: &str) -> Result<Value, Box<dyn Error>> {
        let queue = fixture.queue().await?;
        Ok(queue["runs"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|entry| entry["run"] == run)
            .map_or(Value::Null, |entry| entry["waiting"].clone()))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rejected_rate_limit_pauses_the_login_reroutes_queued_tasks_and_files_one_notice()
    -> TestResult {
        let marks = tempfile::tempdir()?;
        let transcript = marks.path().join("transcript.jsonl");
        fs::write(&transcript, codex::keyed_transcript())?;
        let fixture = Fixture::with("rate_limit", BOTH, 3, PLENTY_MB, |workers| {
            workers.certified = vec![Provider::Claude, Provider::Codex];
            workers.env.insert("OPENAI_API_KEY".into(), "a-key".into());
            // One program plays every Run: Codex's app-server on a Codex
            // home, else the fake worker.
            if let Launcher::Program(worker) = &mut workers.launcher {
                let script = format!(
                    "if [ -z \"$CODEX_HOME\" ]; then shift; exec \"$@\"; fi\n{}",
                    codex::FAKE_APP_SERVER
                );
                let mut args = vec!["-c".into(), script.into(), "sh".into(), transcript.into()];
                args.push(std::mem::replace(&mut worker.program, "/bin/sh".into()));
                args.append(&mut worker.args);
                worker.args = args;
            }
        })
        .await?;
        let first = run_of(&fixture.dispatch(&task(1)).await?)?;
        until("the pause", || Ok(!fixture.of("login.paused")?.is_empty())).await?;
        let pauses = fixture.of("login.paused")?;
        assert_eq!(pauses.len(), 1, "{pauses:?}");
        assert_eq!(pauses[0]["provider"], "claude");
        assert_eq!(pauses[0]["auth"], "subscription");
        assert_eq!(pauses[0]["cause"], "rate_limited");
        assert!(pauses[0]["until"].is_string(), "{pauses:?}");
        assert!(
            fixture
                .hub
                .scheduler
                .logins
                .paused(Provider::Claude, LoginAuth::Subscription)
        );

        // A Task routed to Claude now launches on the fall-back, Codex.
        let second = run_of(&fixture.dispatch(&task(2)).await?)?;
        until("the rerouted launch", || {
            Ok(!launched_on(&fixture, &second)?.is_empty())
        })
        .await?;
        assert_eq!(launched_on(&fixture, &second)?, ["codex"]);
        until("the end of the rerouted Run", || {
            Ok(!endings(&fixture, &second)?.is_empty())
        })
        .await?;
        assert_eq!(endings(&fixture, &second)?, ["COMPLETED"]);
        assert_eq!(launched_on(&fixture, &first)?, ["claude"]);
        let causes: Vec<Value> = fixture
            .of("run.launch")?
            .into_iter()
            .filter(|launch| launch["run"] == second.as_str())
            .map(|launch| launch["fallback"].clone())
            .collect();
        assert_eq!(causes, ["rate_limited"]);
        assert!(fixture.of("question.set")?.is_empty());

        // With no fall-back the Task waits on the paused login.
        fs::write(&fixture.hub.workers.user_config, NO_FALLBACK)?;
        let third = run_of(&fixture.dispatch(&task(3)).await?)?;
        assert_eq!(waiting(&fixture, &third).await?, "login_paused");
        assert!(launched_on(&fixture, &third)?.is_empty());

        let notices: Vec<Value> = fixture
            .of("notice")?
            .into_iter()
            .filter(|notice| notice["code"] == "rate_limited")
            .collect();
        assert!(!notices.is_empty());
        assert!(
            notices
                .iter()
                .all(|notice| notice["key"] == notices[0]["key"]),
            "{notices:?}"
        );
        assert!(
            notices.iter().all(|notice| notice["cleared"] == false),
            "{notices:?}"
        );
        let last = notices
            .last()
            .map_or("", |notice| notice["text"].as_str().unwrap_or(""));
        assert!(
            last.starts_with("claude login is rate limited until "),
            "{last}"
        );
        assert!(last.ends_with("; 1 Tasks rerouted, 1 waiting"), "{last}");
        Ok(())
    }

    /// The ending statuses of `run`.
    fn endings(fixture: &Fixture, run: &str) -> Result<Vec<String>, Box<dyn Error>> {
        Ok(fixture
            .of("run.status")?
            .into_iter()
            .filter(|set| set["run"] == run)
            .filter_map(|set| set["status"].as_str().map(str::to_owned))
            .filter(|status| ["COMPLETED", "FAILED", "CANCELLED"].contains(&status.as_str()))
            .collect())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_waiting_run_whose_fall_back_has_no_key_waits_on_its_own_login() -> TestResult {
        let fixture = Fixture::with("rate_limit", BOTH, 2, PLENTY_MB, |workers| {
            workers.certified = vec![Provider::Claude, Provider::Codex];
            workers.env.remove(std::ffi::OsStr::new("OPENAI_API_KEY"));
        })
        .await?;
        fixture.dispatch(&task(1)).await?;
        until("the pause", || Ok(!fixture.of("login.paused")?.is_empty())).await?;

        let second = run_of(&fixture.dispatch(&task(2)).await?)?;

        assert_eq!(waiting(&fixture, &second).await?, "login_paused");
        assert!(launched_on(&fixture, &second)?.is_empty());
        assert!(endings(&fixture, &second)?.is_empty());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn admission_on_the_login_resumes_at_the_reset() -> TestResult {
        let fixture = Fixture::new("report", NO_FALLBACK, 1, PLENTY_MB).await?;
        let state = repository(&fixture).await?;
        let reset = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 2;
        let event = json!({
            "type": "rate_limit_event",
            "rate_limit_info": {"status": "rejected", "resetsAt": reset},
        });
        let logins = &fixture.hub.scheduler.logins;
        observe(
            logins,
            &state,
            Provider::Claude,
            LoginAuth::Subscription,
            &event,
        )
        .await;
        // The same limit again is the pause that stands: no second record.
        observe(
            logins,
            &state,
            Provider::Claude,
            LoginAuth::Subscription,
            &event,
        )
        .await;
        assert_eq!(fixture.of("login.paused")?.len(), 1);

        let run = run_of(&fixture.dispatch(&task(1)).await?)?;
        assert_eq!(waiting(&fixture, &run).await?, "login_paused");
        until("the launch after the reset", || {
            Ok(!launched_on(&fixture, &run)?.is_empty())
        })
        .await?;
        assert!(SystemTime::now() >= UNIX_EPOCH + Duration::from_secs(reset));
        assert!(!logins.paused(Provider::Claude, LoginAuth::Subscription));
        let notices = fixture.of("notice")?;
        assert_eq!(
            notices.last().map(|notice| notice["cleared"].clone()),
            Some(json!(true)),
            "{notices:?}"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_later_limit_extends_the_pause_and_an_allowed_one_changes_nothing() -> TestResult {
        let fixture = Fixture::new("report", SUBSCRIPTION, 0, PLENTY_MB).await?;
        let state = repository(&fixture).await?;
        let logins = &fixture.hub.scheduler.logins;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let rejected = |reset: u64| json!({"type": "rate_limit_event", "rate_limit_info": {"status": "rejected", "resetsAt": reset}});
        let allowed = json!({"type": "rate_limit_event", "rate_limit_info": {"status": "allowed"}});
        observe(
            logins,
            &state,
            Provider::Claude,
            LoginAuth::Subscription,
            &allowed,
        )
        .await;
        observe(
            logins,
            &state,
            Provider::Claude,
            LoginAuth::Subscription,
            &rejected(now - 1),
        )
        .await;
        assert!(fixture.of("login.paused")?.is_empty());
        assert!(!logins.paused(Provider::Claude, LoginAuth::Subscription));

        observe(
            logins,
            &state,
            Provider::Claude,
            LoginAuth::Subscription,
            &rejected(now + 600),
        )
        .await;
        observe(
            logins,
            &state,
            Provider::Claude,
            LoginAuth::Subscription,
            &rejected(now + 300),
        )
        .await;
        observe(
            logins,
            &state,
            Provider::Claude,
            LoginAuth::Subscription,
            &rejected(now + 900),
        )
        .await;
        assert_eq!(fixture.of("login.paused")?.len(), 2);
        assert!(logins.paused(Provider::Claude, LoginAuth::Subscription));
        assert!(!logins.paused(Provider::Claude, LoginAuth::ApiKey));
        assert!(!logins.paused(Provider::Codex, LoginAuth::Subscription));
        let until = logins.rate_limited_until(Provider::Claude, LoginAuth::Subscription);
        assert_eq!(until, Some(UNIX_EPOCH + Duration::from_secs(now + 900)));
        let notices = fixture.of("notice")?;
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert_eq!(notices[0]["key"], notices[1]["key"]);
        Ok(())
    }

    /// Writes the first question set of `state` with every question sealed,
    /// as the record of its answer would.
    async fn answer(state: &RepoState) -> TestResult {
        let mut opened = state
            .read(|index| index.question_sets().values().next().cloned())
            .ok_or("no question set")?;
        for question in &mut opened.questions {
            question.status = QuestionStatus::Sealed;
        }
        opened.request = RequestStamp::new("question.answer", "test-answer", &json!({}))?;
        state
            .submit(NewRecord {
                actor: "operator:OP-0001".to_owned(),
                body: Body::QuestionSet(Box::new(opened)),
            })?
            .await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn expired_login_pause_holds_while_its_question_waits_in_another_repository() -> TestResult
    {
        let fixture = Fixture::new("auth_failure", SUBSCRIPTION, 1, PLENTY_MB).await?;
        let hub = &fixture.hub;
        let folder = tempfile::tempdir()?;
        let other = fs::canonicalize(folder.path())?.join("OTHER");
        let writer = WriterInfo {
            version: env!("CARGO_PKG_VERSION").parse()?,
            instance: hub.workers.instance.clone(),
        };
        let entry = managed(&other, "OTHER", &writer)?;
        hub.registry
            .update(|registry| {
                registry.repos.insert("OTHER".to_owned(), entry);
                Ok(())
            })
            .map_err(|refusal| format!("{refusal:?}"))?;
        crate::worker::login::raise(hub, &other)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;

        run_of(&fixture.dispatch(&task(1)).await?)?;
        let logins = &hub.scheduler.logins;
        let paused = || logins.paused(Provider::Claude, LoginAuth::Subscription);
        until("the expired pause", || Ok(paused())).await?;
        let state = repository(&fixture).await?;
        assert!(
            state.read(|index| index.question_sets().is_empty()),
            "the expired login joined the waiting question"
        );
        // Long enough for a look at the question after the pause began.
        tokio::time::sleep(2 * QUESTION_POLL).await;
        assert!(paused(), "the pause ended before the answer");
        assert_eq!(fixture.of("run.launch")?.len(), 1);

        let asked = repo_for(hub, &other)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        answer(&asked).await?;
        until("the retry after the answer", || {
            Ok(fixture.of("run.launch")?.len() == 2)
        })
        .await
    }

    /// Whether a plan login's pause that begins now and waits on `asked`
    /// ends within several looks.
    async fn ends(fixture: &Fixture, asked: &Asked) -> bool {
        ends_since(fixture, LoginAuth::Subscription, SystemTime::now(), asked).await
    }

    /// Whether the pause of the Claude login `auth` that began at `since`
    /// and waits on `asked` ends within several looks, on a clock that skips
    /// the waits.
    async fn ends_since(
        fixture: &Fixture,
        auth: LoginAuth,
        since: SystemTime,
        asked: &Asked,
    ) -> bool {
        tokio::time::pause();
        let provider = Provider::Claude;
        let end = end_expired(&fixture.hub, provider, auth, since, asked, asked.project());
        let ended = tokio::time::timeout(4 * QUESTION_POLL, end).await.is_ok();
        tokio::time::resume();
        ended
    }

    /// Raises the login question in the fixture's repository.
    async fn asked(fixture: &Fixture) -> Result<Asked, Box<dyn Error>> {
        raise(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}").into())
    }

    /// Saves a Claude token as of `at`: gives the token file that time.
    fn save_token(fixture: &Fixture, at: SystemTime) -> TestResult {
        let file = &fixture.hub.workers.claude_token;
        fs::File::options()
            .write(true)
            .open(file)?
            .set_modified(at)?;
        Ok(())
    }

    #[tokio::test]
    async fn expired_login_pause_ends_only_at_a_token_newer_than_it() -> TestResult {
        let fixture = Fixture::new("report", SUBSCRIPTION, 0, PLENTY_MB).await?;
        let asked = asked(&fixture).await?;
        let second = Duration::from_secs(1);
        let since = SystemTime::now() - 60 * second;
        let plan = LoginAuth::Subscription;

        for (file, at) in [
            ("older", since - second),
            ("as old", since),
            ("of a time to come", since + 3600 * second),
        ] {
            save_token(&fixture, at)?;
            assert!(!ends_since(&fixture, plan, since, &asked).await, "{file}");
        }
        save_token(&fixture, since + second)?;
        assert!(ends_since(&fixture, plan, since, &asked).await, "newer");
        let key = LoginAuth::ApiKey;
        assert!(!ends_since(&fixture, key, since, &asked).await, "API key");
        fs::write(&fixture.hub.workers.claude_token, "")?;
        assert!(!ends_since(&fixture, plan, since, &asked).await, "empty");
        fs::remove_file(&fixture.hub.workers.claude_token)?;
        assert!(!ends_since(&fixture, plan, since, &asked).await, "missing");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_second_login_expiry_after_a_new_token_pauses_until_the_next_one() -> TestResult {
        let fixture = Fixture::new("auth_failure", SUBSCRIPTION, 2, PLENTY_MB).await?;
        let state = repository(&fixture).await?;
        let logins = &fixture.hub.scheduler.logins;
        let paused = || logins.paused(Provider::Claude, LoginAuth::Subscription);
        let launches = || Ok::<_, Box<dyn Error>>(fixture.of("run.launch")?.len());
        run_of(&fixture.dispatch(&task(1)).await?)?;
        until("the first pause", || Ok(paused())).await?;

        save_token(&fixture, SystemTime::now())?;
        until("the retry after the new token", || Ok(launches()? == 2)).await?;
        run_of(&fixture.dispatch(&task(2)).await?)?;
        until("the second pause", || {
            Ok(fixture.of("login.paused")?.len() == 2 && paused())
        })
        .await?;

        // Long enough for a look at the token file after the pause began.
        tokio::time::sleep(2 * QUESTION_POLL).await;
        assert!(paused(), "the first token ended the second pause");
        assert_eq!(state.read(|index| index.question_sets().len()), 1);
        let before = launches()?;
        save_token(&fixture, SystemTime::now())?;
        until("the retry after the second token", || {
            Ok(launches()? > before)
        })
        .await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_a_run_launched_after_the_last_token_pauses_the_login() -> TestResult {
        let marks = tempfile::tempdir()?;
        let mark = |name: &str| marks.path().join(name);
        fs::write(mark("go3"), "")?;
        let fixture = Fixture::with("auth_failure", SUBSCRIPTION, 3, PLENTY_MB, |workers| {
            // The first two workers each wait for their mark; later ones
            // go on at once.
            if let Launcher::Program(worker) = &mut workers.launcher {
                let script = "marks=$1; shift; n=3; \
                    for i in 1 2; do if mkdir \"$marks/$i\" 2>/dev/null; then n=$i; break; fi; done; \
                    while [ ! -e \"$marks/go$n\" ]; do sleep 0.05; done; exec \"$@\"";
                let mut args = vec!["-c".into(), script.into(), "sh".into(), marks.path().into()];
                args.push(std::mem::replace(&mut worker.program, "/bin/sh".into()));
                args.append(&mut worker.args);
                worker.args = args;
            }
        })
        .await?;
        let state = repository(&fixture).await?;
        let logins = &fixture.hub.scheduler.logins;
        let paused = || logins.paused(Provider::Claude, LoginAuth::Subscription);
        let launches = || Ok::<_, Box<dyn Error>>(fixture.of("run.launch")?.len());
        for number in [1, 2] {
            run_of(&fixture.dispatch(&task(number)).await?)?;
        }
        until("the start of both workers", || Ok(mark("2").exists())).await?;

        fs::write(mark("go1"), "")?;
        until("the pause of the first expiry", || Ok(paused())).await?;
        save_token(&fixture, SystemTime::now())?;
        until("the retry after the new token", || Ok(launches()? == 3)).await?;
        fs::write(mark("go2"), "")?;
        until("the retry of the second Run", || Ok(launches()? == 4)).await?;

        assert!(!paused(), "a Run on the old login paused the new one");
        assert_eq!(fixture.of("login.paused")?.len(), 1);
        assert_eq!(state.read(|index| index.question_sets().len()), 1);

        run_of(&fixture.dispatch(&task(3)).await?)?;
        until("the pause of the new login", || {
            Ok(fixture.of("login.paused")?.len() == 2 && paused())
        })
        .await?;
        // The retries expired too, and a Run gets one only.
        assert_eq!(launches()?, 5);
        Ok(())
    }

    #[tokio::test]
    async fn restore_takes_up_an_expired_login_pause_unless_the_login_was_renewed() -> TestResult {
        let second = Duration::from_secs(1);
        let since = SystemTime::now() - 60 * second;
        for (case, auth, file, held) in [
            (
                "newer",
                LoginAuth::Subscription,
                Some(since + second),
                false,
            ),
            ("older", LoginAuth::Subscription, Some(since - second), true),
            ("missing", LoginAuth::Subscription, None, true),
            ("API key", LoginAuth::ApiKey, Some(since - second), false),
        ] {
            let fixture = Fixture::new("report", SUBSCRIPTION, 0, PLENTY_MB).await?;
            asked(&fixture).await?;
            match file {
                Some(at) => save_token(&fixture, at)?,
                None => fs::remove_file(&fixture.hub.workers.claude_token)?,
            }
            let recorded = Recorded {
                state: repository(&fixture).await?,
                at: utc_millis(since).ok_or("no time")?,
                pause: LoginPaused {
                    provider: record::Provider::Claude,
                    auth,
                    until: None,
                    cause: PauseCause::LoginExpired,
                },
            };

            restore(&fixture.hub, vec![recorded]).await;

            let logins = &fixture.hub.scheduler.logins;
            assert_eq!(logins.paused(Provider::Claude, auth), held, "{case}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn expired_login_pause_holds_through_a_drain() -> TestResult {
        let fixture = Fixture::new("report", SUBSCRIPTION, 0, PLENTY_MB).await?;
        let asked = asked(&fixture).await?;
        fixture.hub.repos.drain().await;
        assert!(!ends(&fixture, &asked).await);
        Ok(())
    }

    #[tokio::test]
    async fn expired_login_pause_holds_while_its_repository_is_closed() -> TestResult {
        let fixture = Fixture::new("report", SUBSCRIPTION, 0, PLENTY_MB).await?;
        let asked = asked(&fixture).await?;
        let closed = fixture.hub.repos.close(&"ABC".parse()?).await?;
        assert!(!ends(&fixture, &asked).await, "closed");
        drop(closed);
        assert!(fixture.hub.repos.loaded().is_empty());
        assert!(!ends(&fixture, &asked).await, "not loaded");
        Ok(())
    }

    #[tokio::test]
    async fn expired_login_pause_holds_while_the_registry_cannot_be_read() -> TestResult {
        let fixture = Fixture::new("report", SUBSCRIPTION, 0, PLENTY_MB).await?;
        let asked = asked(&fixture).await?;
        // Answered, so only the unread registry holds the pause.
        let state = repository(&fixture).await?;
        answer(&state).await?;
        let registry = fixture
            .hub
            .registry
            .identity()
            .hub_home
            .join(crate::registry::REGISTRY_FILE);
        let kept = fs::read(&registry)?;
        fs::write(&registry, "{")?;
        assert!(!ends(&fixture, &asked).await, "unread");
        fs::write(&registry, kept)?;
        assert!(ends(&fixture, &asked).await, "read again");
        Ok(())
    }

    #[tokio::test]
    async fn expired_login_pause_ends_once_its_repository_is_removed() -> TestResult {
        let fixture = Fixture::new("report", SUBSCRIPTION, 0, PLENTY_MB).await?;
        let asked = asked(&fixture).await?;
        let closed = fixture.hub.repos.close(&"ABC".parse()?).await?;
        fixture
            .hub
            .registry
            .update(|registry| {
                registry.repos.remove("ABC");
                Ok(())
            })
            .map_err(|refusal| format!("{refusal:?}"))?;
        drop(closed);
        assert!(ends(&fixture, &asked).await);
        Ok(())
    }

    #[tokio::test]
    async fn an_answered_question_ends_no_pause_of_a_newer_one() -> TestResult {
        let fixture = Fixture::new("auth_failure", SUBSCRIPTION, 1, PLENTY_MB).await?;
        let first = asked(&fixture).await?;
        let state = repository(&fixture).await?;
        answer(&state).await?;
        run_of(&fixture.dispatch(&task(1)).await?)?;
        let logins = &fixture.hub.scheduler.logins;
        let paused = || logins.paused(Provider::Claude, LoginAuth::Subscription);
        until("the pause of the second question", || Ok(paused())).await?;

        // The watcher of the first question looks late.
        assert!(ends(&fixture, &first).await);

        assert!(paused(), "the first answer ended the second pause");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_login_pause_whose_repository_folder_is_gone_ends_with_a_notice() -> TestResult {
        let fixture = Fixture::new("auth_failure", SUBSCRIPTION, 1, PLENTY_MB).await?;
        let hub = &fixture.hub;
        let folder = tempfile::tempdir()?;
        let other = fs::canonicalize(folder.path())?.join("OTHER");
        let writer = WriterInfo {
            version: env!("CARGO_PKG_VERSION").parse()?,
            instance: hub.workers.instance.clone(),
        };
        let entry = managed(&other, "OTHER", &writer)?;
        hub.registry
            .update(|registry| {
                registry.repos.insert("OTHER".to_owned(), entry);
                Ok(())
            })
            .map_err(|refusal| format!("{refusal:?}"))?;
        raise(hub, &other)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        run_of(&fixture.dispatch(&task(1)).await?)?;
        let logins = &hub.scheduler.logins;
        until("the expired pause", || {
            Ok(logins.paused(Provider::Claude, LoginAuth::Subscription))
        })
        .await?;

        folder.close()?;

        let deadline = tokio::time::Instant::now() + 5 * QUESTION_POLL;
        let notice = loop {
            let filed = fixture
                .of("notice")?
                .into_iter()
                .find(|notice| notice["code"] == "login_expired");
            if let Some(notice) = filed {
                break notice;
            }
            assert!(tokio::time::Instant::now() < deadline, "no notice came");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let text = notice["text"].as_str().unwrap_or_default();
        assert!(text.contains("OTHER"), "{text}");
        assert!(!logins.paused(Provider::Claude, LoginAuth::Subscription));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn expired_login_pauses_admission_until_its_one_question_is_answered() -> TestResult {
        let fixture = Fixture::new("auth_failure", SUBSCRIPTION, 2, PLENTY_MB).await?;
        let state = repository(&fixture).await?;
        let first = run_of(&fixture.dispatch(&task(1)).await?)?;
        let logins = &fixture.hub.scheduler.logins;
        until("the expired pause", || {
            Ok(logins.paused(Provider::Claude, LoginAuth::Subscription))
        })
        .await?;
        let pauses = fixture.of("login.paused")?;
        assert_eq!(pauses.len(), 1, "{pauses:?}");
        assert_eq!(pauses[0]["cause"], "login_expired");
        assert_eq!(pauses[0]["until"], Value::Null);

        let second = run_of(&fixture.dispatch(&task(2)).await?)?;
        assert_eq!(waiting(&fixture, &second).await?, "login_paused");
        let questions = |status: QuestionStatus| {
            state.read(|index| {
                index
                    .question_sets()
                    .values()
                    .flat_map(|opened| &opened.questions)
                    .filter(|question| question.gate == Gate::Login && question.status == status)
                    .count()
            })
        };
        assert_eq!(questions(QuestionStatus::Waiting), 1);
        // Only the expired Run launched: its retry waits too.
        assert_eq!(fixture.of("run.launch")?.len(), 1);
        assert_eq!(launched_on(&fixture, &first)?, ["claude"]);

        answer(&state).await?;
        until("the launch after the answer", || {
            Ok(!launched_on(&fixture, &second)?.is_empty())
        })
        .await
    }

    /// [`SUBSCRIPTION`] in a user file that names its operator.
    const OPERATED: &str = "schema_version = \"2.0\"\n[operator]\nprincipal = \"OP-0001\"\n[accounts.claude]\nauth = \"subscription\"\n";

    /// Answers the login question of the repository at `cwd` with `option`
    /// through `question.answer`.
    async fn reply(fixture: &Fixture, cwd: &std::path::Path, option: &str) -> TestResult {
        let params = json!({
            "cwd": cwd,
            "key": "ACT-0001",
            "option_ids": {"ACT-0001": [option]},
            "added_options": {},
            "note": {},
            "all_recommended": false,
            "except": [],
            "channel": "cli",
            "expected_revision": 1,
            "idempotency_key": format!("reply-{option}"),
        });
        let hub = Arc::clone(&fixture.hub);
        let call = crate::ops::Call { hub, params };
        let answer = fixture.hub.dispatch.call("question.answer", call).await?;
        if answer["resolutions"][0]["option_ids"] != json!([option]) {
            return Err(format!("the reply was not sealed: {answer}").into());
        }
        Ok(())
    }

    /// A hub whose first Run found the plan login expired: its retry and a
    /// second Run wait on the paused login. Returns the second Run.
    async fn expired() -> Result<(Fixture, String), Box<dyn Error>> {
        let fixture = Fixture::new("auth_failure", OPERATED, 2, PLENTY_MB).await?;
        run_of(&fixture.dispatch(&task(1)).await?)?;
        let logins = &fixture.hub.scheduler.logins;
        until("the expired pause", || {
            Ok(logins.paused(Provider::Claude, LoginAuth::Subscription))
        })
        .await?;
        let second = run_of(&fixture.dispatch(&task(2)).await?)?;
        assert_eq!(waiting(&fixture, &second).await?, "login_paused");
        Ok((fixture, second))
    }

    /// The Runs of the queue that wait.
    async fn queued(fixture: &Fixture) -> Result<usize, Box<dyn Error>> {
        let queue = fixture.queue().await?;
        Ok(queue["runs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|entry| !entry["waiting"].is_null())
            .count())
    }

    /// The codes of the `run.error` records.
    fn error_codes(fixture: &Fixture) -> Result<Vec<Value>, Box<dyn Error>> {
        Ok(fixture
            .of("run.error")?
            .into_iter()
            .map(|error| error["code"].clone())
            .collect())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn question_answer_ends_the_pause_of_a_run_in_another_repository() -> TestResult {
        let fixture = Fixture::new("auth_failure", OPERATED, 1, PLENTY_MB).await?;
        let hub = &fixture.hub;
        let folder = tempfile::tempdir()?;
        let other = fs::canonicalize(folder.path())?.join("OTHER");
        let writer = WriterInfo {
            version: env!("CARGO_PKG_VERSION").parse()?,
            instance: hub.workers.instance.clone(),
        };
        let entry = managed(&other, "OTHER", &writer)?;
        hub.registry
            .update(|registry| {
                registry.repos.insert("OTHER".to_owned(), entry);
                Ok(())
            })
            .map_err(|refusal| format!("{refusal:?}"))?;
        raise(hub, &other)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        run_of(&fixture.dispatch(&task(1)).await?)?;
        let logins = &hub.scheduler.logins;
        until("the expired pause", || {
            Ok(logins.paused(Provider::Claude, LoginAuth::Subscription))
        })
        .await?;
        assert_eq!(fixture.of("run.launch")?.len(), 1);

        reply(&fixture, &other, "subscription").await?;

        until("the retry after the answer", || {
            Ok(fixture.of("run.launch")?.len() == 2)
        })
        .await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn question_answer_api_key_without_a_key_cancels_the_waiting_runs_without_a_launch()
    -> TestResult {
        let (fixture, second) = expired().await?;
        reply(&fixture, &fixture.main, "api_key").await?;
        until("the cancel of both waiting Runs", || {
            let codes = error_codes(&fixture)?;
            Ok(codes
                .iter()
                .filter(|code| **code == "login_changed")
                .count()
                == 2)
        })
        .await?;
        until("the end of the waiting Run", || {
            Ok(!endings(&fixture, &second)?.is_empty())
        })
        .await?;
        assert_eq!(endings(&fixture, &second)?, ["CANCELLED"]);
        assert_eq!(fixture.of("run.launch")?.len(), 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn question_answer_none_cancels_the_waiting_runs_without_a_launch() -> TestResult {
        let (fixture, second) = expired().await?;
        reply(&fixture, &fixture.main, "none").await?;
        until("the end of the waiting Run", || {
            Ok(!endings(&fixture, &second)?.is_empty())
        })
        .await?;
        assert_eq!(endings(&fixture, &second)?, ["CANCELLED"]);
        let deadline = tokio::time::Instant::now() + WAIT;
        while queued(&fixture).await? > 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "a Run waits for ever"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(fixture.of("run.launch")?.len(), 1);
        let codes = error_codes(&fixture)?;
        assert_eq!(
            codes
                .iter()
                .filter(|code| **code == "login_changed")
                .count(),
            2,
            "{codes:?}"
        );
        // Nothing asks again for a login the operator turned off.
        assert_eq!(fixture.of("login.paused")?.len(), 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn question_answer_subscription_without_a_token_fails_each_waiting_run_once() -> TestResult
    {
        let (fixture, second) = expired().await?;
        fs::remove_file(&fixture.hub.workers.claude_token)?;
        reply(&fixture, &fixture.main, "subscription").await?;
        until("the end of the waiting Run", || {
            Ok(!endings(&fixture, &second)?.is_empty())
        })
        .await?;
        let missing = || -> Result<usize, Box<dyn Error>> {
            Ok(error_codes(&fixture)?
                .iter()
                .filter(|code| **code == "login_missing")
                .count())
        };
        until("the end of the retry", || Ok(missing()? == 2)).await?;
        // Long enough for another round, had one been queued.
        tokio::time::sleep(2 * QUESTION_POLL).await;
        assert_eq!(endings(&fixture, &second)?, ["FAILED"]);
        assert_eq!(missing()?, 2);
        assert_eq!(queued(&fixture).await?, 0);
        assert_eq!(fixture.of("login.paused")?.len(), 1);
        assert_eq!(fixture.of("question.set")?.len(), 2);
        Ok(())
    }
}
