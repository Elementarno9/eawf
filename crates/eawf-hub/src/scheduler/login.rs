//! Pausing admission on a login that is rate-limited or expired.
//!
//! A login is a provider with its `accounts.<provider>.auth` value on this
//! hub. A rejected rate limit pauses admission on it until the provider's
//! reset, or for 15 minutes when the provider names none; an expired
//! Claude login pauses it until the login question is answered. Each
//! pause is one `login.paused` record. While a login is paused, admission
//! starts no Run on it: a waiting Run is rerouted by `routing.fallback`
//! when another provider can take it, and waits otherwise. A rate-limit
//! pause files one notice, filed again in place as Runs are rerouted. The
//! pause ends at the provider's own reset, so it is no standing cap.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eawf_config::model::{ClaudeAuth, ClaudeDriver, FallbackCause, Provider};
use eawf_jail::credential::Credential;
use eawf_model::run::RunExitClass;
use eawf_model::urn::{Urn, UrnTarget};
use eawf_store::log::NewRecord;
use eawf_store::record::{
    self, Body, Driver, LoginAuth, LoginPaused, Notice, PauseCause, UtcMillis,
};
use serde::Deserialize as _;
use serde_json::Value;
use tokio::sync::watch;

use crate::notice::{self, Cause};
use crate::ops::dispatch;
use crate::repo_state::RepoState;
use crate::route::{self, Outcome, Role, RouteQuery, RouteSettings};
use crate::server::Hub;
use crate::worker::codex::types::{AccountRateLimitsUpdatedNotification, method};
use crate::worker::login::{self, Asked};
use crate::worker::supervise::{self, Start};

/// How long a rate limit pauses its login when the provider names no
/// reset.
const DEFAULT_PAUSE: Duration = Duration::from_secs(15 * 60);

/// How often a waiter looks again whether a pause still stands, besides
/// each change of the pauses.
const RECHECK: Duration = Duration::from_secs(30);

/// How often an expired login's pause looks whether its question still
/// waits for an answer.
const QUESTION_POLL: Duration = Duration::from_secs(2);

/// The actor of the records a pause writes.
const HUB_ACTOR: &str = "hub";

/// The logins admission is paused on, shared by every repository of the
/// hub.
pub(crate) struct Logins {
    shared: Arc<Shared>,
}

struct Shared {
    pauses: Mutex<Vec<Pause>>,
    /// Bumped at each pause and each end of one, so admission asks again.
    changed: watch::Sender<u64>,
}

/// One standing pause.
struct Pause {
    provider: Provider,
    auth: LoginAuth,
    /// When admission resumes; `None` waits for the login question.
    until: Option<SystemTime>,
    /// The repository of the Run that hit it, which holds its record and
    /// its notice or question.
    state: Arc<RepoState>,
    /// The Runs rerouted off the login during the pause.
    rerouted: usize,
    /// The notice text last filed; `None` for an expired login, whose
    /// question is its inbox item.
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

/// One notice a reroute pass files: the rate-limit notice of a pause
/// with its counts.
pub(crate) struct Filing {
    state: Arc<RepoState>,
    provider: Provider,
    text: String,
}

impl Default for Logins {
    fn default() -> Self {
        Self {
            shared: Arc::new(Shared {
                pauses: Mutex::new(Vec::new()),
                changed: watch::Sender::new(0),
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

    /// Waits until admission on the login of `provider` with `auth` is no
    /// longer paused.
    pub(crate) async fn resumed(&self, provider: Provider, auth: LoginAuth) {
        let mut changed = self.subscribe();
        while self.paused(provider, auth) {
            tokio::select! {
                _ = changed.changed() => {}
                () = tokio::time::sleep(RECHECK) => {}
            }
        }
    }

    /// Reroutes each of `waiting`, a waiting Run of its repository, whose
    /// login is paused, as its dispatch would route it with every paused
    /// login held; a Run no other provider can take keeps its route and
    /// waits. Runs under the admission queue's lock, so it only reads
    /// settings files and writes nothing.
    ///
    /// Returns the rate-limit notices whose counts changed, which
    /// [`file`] then files.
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
        for (state, start) in waiting {
            let Some(at) = pauses
                .iter()
                .position(|pause| pause.is(start.route.provider, start.auth) && pause.holds(now))
            else {
                continue;
            };
            if reroute_start(hub, state, start, &held) {
                pauses[at].rerouted += 1;
            } else {
                still_waiting[at] += 1;
            }
        }
        let mut filings = Vec::new();
        for (pause, waiting) in pauses.iter_mut().zip(still_waiting) {
            let (Some(filed), Some(until)) = (&pause.filed, pause.until) else {
                continue;
            };
            if !pause.holds(now) {
                continue;
            }
            let text = rate_limit_text(pause.provider, until, pause.rerouted, waiting);
            if *filed != text {
                pause.filed = Some(text.clone());
                filings.push(Filing {
                    state: Arc::clone(&pause.state),
                    provider: pause.provider,
                    text,
                });
            }
        }
        filings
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
                    until: Some(until),
                    state: Arc::clone(state),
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
    let shared = Arc::clone(&logins.shared);
    tokio::spawn(async move { end_rate_limit(&shared, provider, auth).await });
}

/// Before the retry of a Run of `start` that ended with `class`: an
/// expired Claude login pauses admission on its login with no end and
/// raises the login question from `state`'s repository, unless a pause
/// holds the login already. Then waits while the Run's login is paused,
/// so no retry starts on a paused login.
pub(crate) async fn before_retry(
    hub: &Arc<Hub>,
    state: &Arc<RepoState>,
    start: &Start,
    class: RunExitClass,
) {
    let logins = &hub.scheduler.logins;
    let (provider, auth) = (start.route.provider, start.auth);
    if class == RunExitClass::LoginExpired
        && provider == Provider::Claude
        && !logins.paused(provider, auth)
    {
        paused(state, provider, auth, None, PauseCause::LoginExpired).await;
        match login::raise(hub, &state.repo().main_root).await {
            Ok(asked) => {
                {
                    let mut pauses = logins.shared.lock();
                    pauses.retain(|pause| !pause.is(provider, auth));
                    pauses.push(Pause {
                        provider,
                        auth,
                        until: None,
                        state: Arc::clone(state),
                        rerouted: 0,
                        filed: None,
                    });
                }
                logins.shared.bump();
                let hub = Arc::clone(hub);
                tokio::spawn(async move { end_on_answer(&hub, provider, auth, &asked).await });
            }
            // With no question to answer the pause would never end, so
            // admission goes on.
            Err(refusal) => {
                tracing::error!(
                    ?refusal,
                    "the login question was not raised; admission is not paused"
                );
            }
        }
    }
    logins.resumed(provider, auth).await;
}

/// Files each of `filings` in place of the notice before it.
pub(crate) async fn file(filings: Vec<Filing>) {
    for filing in filings {
        let filed = notice::file(
            &filing.state,
            Cause::RateLimited,
            subject(filing.provider),
            filing.text,
        )
        .await;
        if let Err(error) = filed {
            tracing::error!(%error, "the rate_limited notice was not filed again");
        }
    }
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
    let written = match pause.state.submit(NewRecord {
        actor: HUB_ACTOR.to_owned(),
        body: Body::Notice(cleared),
    }) {
        Ok(acknowledgement) => acknowledgement.await.map(drop),
        Err(error) => Err(error),
    };
    if let Err(error) = written {
        tracing::error!(%error, "the rate_limited notice was not cleared");
    }
    shared.bump();
}

/// Ends the expired-login pause of `provider` with `auth` once the login
/// question `asked`, which may be in another repository of `hub`, is known
/// to wait no longer.
async fn end_on_answer(hub: &Arc<Hub>, provider: Provider, auth: LoginAuth, asked: &Asked) {
    loop {
        tokio::time::sleep(QUESTION_POLL).await;
        if !login::still_waits(hub, asked).await {
            break;
        }
    }
    let shared = &hub.scheduler.logins.shared;
    shared
        .lock()
        .retain(|pause| !(pause.is(provider, auth) && pause.until.is_none()));
    shared.bump();
}

/// Routes `start`, a waiting Run of `state`, again with `held` held, as
/// its dispatch would: the route, then the driver's program, the login
/// and the credential of the provider it lands on.
///
/// Returns whether it moved to another provider; on any refusal it keeps
/// its route.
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
    let Ok((auth, login)) = dispatch::login_of(&start.task, launch.provider, &logins) else {
        return false;
    };
    let provider = dispatch::jail_provider(launch.provider);
    let env = &hub.workers.env;
    let Ok(credential) = Credential::resolve(provider, login, env, &hub.workers.operator_home)
    else {
        return false;
    };
    start.driver = (launch.provider == Provider::Claude).then_some(match logins.driver {
        ClaudeDriver::Sdk => Driver::Sdk,
        ClaudeDriver::Cli => Driver::Cli,
    });
    start.route = launch;
    start.auth = auth;
    start.credential = credential;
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
    use eawf_store::record::{Body, LoginAuth, RequestStamp, WriterInfo};
    use serde_json::{Value, json};

    use super::{QUESTION_POLL, end_on_answer, observe};
    use crate::repo_state::RepoState;
    use crate::resolve::repo_for;
    use crate::scheduler::queue::testing::{Fixture, SUBSCRIPTION, TestResult, WAIT, task};
    use crate::worker::login::tests::managed;
    use crate::worker::login::{Asked, raise};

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
        let fixture = Fixture::with("rate_limit", BOTH, 3, PLENTY_MB, |workers| {
            workers.certified = vec![Provider::Claude, Provider::Codex];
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
        assert_eq!(launched_on(&fixture, &first)?, ["claude"]);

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

    /// Whether an expired login's pause that waits on `asked` ends within
    /// several looks at the question, on a clock that skips the waits.
    async fn ends(fixture: &Fixture, asked: &Asked) -> bool {
        tokio::time::pause();
        let (provider, auth) = (Provider::Claude, LoginAuth::Subscription);
        let end = end_on_answer(&fixture.hub, provider, auth, asked);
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
}
