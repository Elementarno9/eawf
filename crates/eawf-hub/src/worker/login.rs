//! The login gate a Claude worker launch passes first, and the login
//! question the hub raises while no Claude login is chosen.

use std::ffi::OsStr;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use eawf_jail::env::HubEnv;
use eawf_layout::{Class, Repo};
use eawf_model::error::{DomainError, ErrorCode};
use eawf_model::keys::ProjectCode;
use eawf_model::question::{Gate, QuestionStatus, login_question};
use eawf_model::question_read::QuestionOpenParams;
use eawf_store::record::{LoginAuth, RequestStamp};

use crate::ops::domain::Stop;
use crate::ops::question::opened;
use crate::registry::Refusal;
use crate::repo_state::{Phase, RepoState};
use crate::resolve::repo_for;
use crate::server::Hub;
use crate::worker::codex;

/// The file name of the program whose `auth status` names how Claude Code
/// is signed in.
const CLAUDE: &str = if cfg!(windows) {
    "claude.exe"
} else {
    "claude"
};

/// How long `claude auth status` may take before the question names the
/// method unknown.
const STATUS_WAIT: Duration = Duration::from_secs(10);

/// What the question shows when `claude auth status` named no method.
const UNKNOWN_METHOD: &str = "unknown";

/// The operation that opens a question set.
const OPEN: &str = "question.open";

/// The idempotency key of the hub's own requests that open the login
/// question, numbered by the login questions the repository has opened.
const RAISE_KEY: &str = "hub-login-question";

/// The variable that makes Claude Code bill an API key in place of the
/// login it holds.
const API_KEY: &str = "ANTHROPIC_API_KEY";

/// The login question a caller of [`raise`] waits on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Asked {
    /// The repository it was opened in.
    project: ProjectCode,
    /// The key of its question set.
    set: String,
}

impl Asked {
    /// Returns the repository the question was opened in.
    pub(crate) const fn project(&self) -> &ProjectCode {
        &self.project
    }
}

/// What a look at a login question found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Look {
    /// It may still wait for its answer.
    Waits,
    /// It is answered, or its repository is no longer registered here.
    Settled,
    /// The folder of its registered repository is gone, so nobody can
    /// answer it.
    FolderGone,
}

/// Checks that a Claude worker may launch on the login `auth` of its route
/// with the hub's environment `env`, which the jail passes the
/// `ANTHROPIC_*` names of to the worker.
///
/// # Errors
///
/// Returns `auth_source_mismatch` for `subscription` while `env` holds
/// `ANTHROPIC_API_KEY`, which the worker would use in place of the plan
/// login, and `login_missing` for `api_key` while `env` holds none, or an
/// empty one.
pub fn gate(auth: LoginAuth, env: &HubEnv) -> Result<(), DomainError> {
    match auth {
        LoginAuth::Subscription if env.contains_key(OsStr::new(API_KEY)) => Err(DomainError {
            code: ErrorCode::AuthSourceMismatch,
            message: format!(
                "auth_source_mismatch: the hub environment sets {API_KEY}, accounts.claude.auth is subscription"
            ),
            entity_ref: None,
            guard: None,
            remediation: format!(
                "unset {API_KEY} where the hub starts, or run eawf config set --user accounts.claude.auth api_key"
            ),
        }),
        LoginAuth::Subscription => Ok(()),
        LoginAuth::ApiKey => key_set("claude", API_KEY, env),
    }
}

/// Checks that `env` holds the API key `name` of `provider`.
///
/// # Errors
///
/// Returns `login_missing` when it holds none, or an empty one.
fn key_set(provider: &str, name: &str, env: &HubEnv) -> Result<(), DomainError> {
    if env.get(OsStr::new(name)).is_some_and(|key| !key.is_empty()) {
        return Ok(());
    }
    Err(DomainError {
        code: ErrorCode::LoginMissing,
        message: format!(
            "login_missing: accounts.{provider}.auth is api_key and the hub environment sets no {name}; the hub reads it at its start"
        ),
        entity_ref: None,
        guard: None,
        remediation: format!(
            "set {name} where the hub starts and restart the hub, or run eawf config set --user accounts.{provider}.auth subscription, then dispatch again"
        ),
    })
}

/// Checks that a Codex worker may launch on the login `auth` with the hub's
/// environment `env`, which the jail passes the `OPENAI_*` names of to the
/// worker.
///
/// # Errors
///
/// Returns `login_missing` for `api_key` while `env` holds no
/// `OPENAI_API_KEY`, or an empty one: the worker would send requests that
/// name no login.
pub(crate) fn codex_gate(auth: LoginAuth, env: &HubEnv) -> Result<(), DomainError> {
    match auth {
        LoginAuth::Subscription => Ok(()),
        LoginAuth::ApiKey => key_set("codex", codex::session::API_KEY, env),
    }
}

/// Opens the login question in the repository `cwd` lies in, unless one
/// still waits for its answer in any repository the hub holds, which the
/// caller then joins: one answer sets the login for all of them. A
/// repository that cannot be read now joins nobody, as a second question
/// is better than none. The question names the `authMethod` that
/// `claude auth status` prints, run with the hub's environment.
///
/// Returns the question opened or joined.
///
/// # Errors
///
/// Refuses with the refusal of the repository lookup, of the registry read
/// and the first refusal of `question.open`, and with an internal error
/// when the request does not encode or `question.open` fails.
pub(crate) async fn raise(hub: &Arc<Hub>, cwd: &Path) -> Result<Asked, Refusal> {
    let state = repo_for(hub, cwd).await?;
    raise_in(hub, &state, cwd).await
}

/// [`raise`] in the repository `state`, which `cwd` lies in.
async fn raise_in(hub: &Arc<Hub>, state: &RepoState, cwd: &Path) -> Result<Asked, Refusal> {
    let _raising = hub.workers.raising_login.lock().await;
    if let Some(asked) = waiting(hub).await? {
        return Ok(asked);
    }
    let asked = logins(state).len();
    let method = signed_in_with(&hub.workers.env).await;
    let (set, question) = login_question(&method).map_err(Refusal::Domain)?;
    let request = QuestionOpenParams {
        cwd: cwd.to_owned(),
        idempotency_key: format!("{RAISE_KEY}-{}", asked + 1),
        set,
        questions: vec![question],
    };
    let encoded =
        serde_json::to_value(&request).map_err(|error| Refusal::Internal(error.to_string()))?;
    let stamp = RequestStamp::new(OPEN, &request.idempotency_key, &encoded)
        .map_err(|error| Refusal::Internal(error.to_string()))?;
    opened(hub, request, stamp)
        .await
        .map(|answer| Asked {
            project: state.project().clone(),
            set: answer.set_key.to_string(),
        })
        .map_err(|stop| match stop {
            Stop::Refused(errors) => errors.into_iter().next().map_or_else(
                || Refusal::Internal(format!("{OPEN} refused with no error")),
                Refusal::Domain,
            ),
            Stop::Internal(message) => Refusal::Internal(message),
        })
}

/// Returns the question set and the status of each login question opened in
/// the repository `state`.
fn logins(state: &RepoState) -> Vec<(String, QuestionStatus)> {
    state.read(|index| {
        index
            .question_sets()
            .iter()
            .flat_map(|(set, opened)| opened.questions.iter().map(move |asked| (set, asked)))
            .filter(|(_, question)| question.gate == Gate::Login)
            .map(|(set, question)| (set.clone(), question.status))
            .collect()
    })
}

/// Returns a login question that waits for its answer in a registered
/// repository `hub` has open and ready; `None` when none does.
///
/// # Errors
///
/// Refuses as the registry read does.
async fn waiting(hub: &Arc<Hub>) -> Result<Option<Asked>, Refusal> {
    let ready: Vec<ProjectCode> = hub
        .repos
        .loaded()
        .into_iter()
        .filter(|(_, phase)| *phase == Phase::Ready)
        .map(|(code, _)| code)
        .collect();
    for entry in hub.registry.list()? {
        if !ready.contains(&entry.code) {
            continue;
        }
        let repo = Repo {
            main_root: entry.main_root,
            class: Class::Managed,
        };
        // A repository closed since the look above is no longer held.
        let Ok(state) = hub.repos.open(&entry.code, &repo).await else {
            continue;
        };
        let asked = logins(&state)
            .into_iter()
            .find(|(_, status)| *status == QuestionStatus::Waiting);
        if let Some((set, _)) = asked {
            return Ok(Some(Asked {
                project: entry.code,
                set,
            }));
        }
    }
    Ok(None)
}

/// As [`waiting`], after opening every registered repository of `hub`, for
/// a hub that has just started; one that does not open holds no question
/// this hub can see answered.
///
/// # Errors
///
/// Refuses as the registry read does.
pub(crate) async fn waiting_anywhere(hub: &Arc<Hub>) -> Result<Option<Asked>, Refusal> {
    for entry in hub.registry.list()? {
        if let Err(refusal) = repo_for(hub, &entry.main_root).await {
            tracing::warn!(
                project = entry.code.as_str(),
                ?refusal,
                "no login question is looked for in the repository"
            );
        }
    }
    waiting(hub).await
}

/// Looks at the login question `asked`. It is settled only once its
/// repository, open and ready, holds it answered, or the registry no longer
/// names the repository, as after its removal or its handover to another
/// hub. While the registry or the repository cannot be read, as in a drain,
/// the question counts as waiting. A repository not loaded is opened again
/// to look.
pub(crate) async fn look(hub: &Arc<Hub>, asked: &Asked) -> Look {
    let Ok(entries) = hub.registry.list() else {
        return Look::Waits;
    };
    let Some(entry) = entries
        .into_iter()
        .find(|entry| entry.code == asked.project)
    else {
        return Look::Settled;
    };
    // A loaded repository answers from memory, so the folder is looked for
    // first. Any other error than its absence may pass.
    if std::fs::metadata(&entry.main_root)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Look::FolderGone;
    }
    let phase = hub
        .repos
        .loaded()
        .into_iter()
        .find_map(|(code, phase)| (code == asked.project).then_some(phase));
    let state = match phase {
        // Waiting here for a repository that is being closed could open one
        // that is being removed, so the next look sees to it.
        Some(Phase::Recovering) => return Look::Waits,
        Some(Phase::Ready) => {
            let repo = Repo {
                main_root: entry.main_root,
                class: Class::Managed,
            };
            hub.repos.open(&entry.code, &repo).await.ok()
        }
        None => repo_for(hub, &entry.main_root).await.ok(),
    };
    let waits = state
        .is_none_or(|state| logins(&state).contains(&(asked.set.clone(), QuestionStatus::Waiting)));
    if waits { Look::Waits } else { Look::Settled }
}

/// Returns the `authMethod` that `claude auth status` prints, run with the
/// environment `env` and found on its `PATH`, or [`UNKNOWN_METHOD`] when
/// no such program is found, it does not start, does not answer within
/// [`STATUS_WAIT`] or prints no such field. A signed-out program exits 1
/// and still prints the field, so the exit status is not read.
async fn signed_in_with(env: &HubEnv) -> String {
    let Some(claude) = env.get(OsStr::new("PATH")).and_then(|path| {
        std::env::split_paths(path)
            .map(|folder| folder.join(CLAUDE))
            .find(|candidate| candidate.is_file())
    }) else {
        return UNKNOWN_METHOD.to_owned();
    };
    let mut status = tokio::process::Command::from(eawf_layout::process::command(claude));
    status
        .args(["auth", "status"])
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(STATUS_WAIT, status.output()).await {
        Ok(Ok(output)) => auth_method(&output.stdout),
        Ok(Err(_)) | Err(_) => None,
    }
    .unwrap_or_else(|| UNKNOWN_METHOD.to_owned())
}

/// Returns the `authMethod` field of the JSON `claude auth status` printed
/// as `status`, the only field read; `None` when `status` is not a JSON
/// object holding it as a string.
fn auth_method(status: &[u8]) -> Option<String> {
    let status: serde_json::Value = serde_json::from_slice(status).ok()?;
    status.get("authMethod")?.as_str().map(str::to_owned)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::error::Error;
    use std::ffi::OsString;
    use std::fs;
    use std::path::PathBuf;
    use std::pin::pin;
    use std::process::Command;
    use std::task::Poll;

    use eawf_jail::Confinement;
    use eawf_layout::Instance;
    use eawf_model::question::{OnSeal, Question};
    use eawf_model::urn::{EntityKey, Urn, UrnTarget};
    use eawf_store::log::Log;
    use eawf_store::record::WriterInfo;
    use eawf_store::registry::{Registry, RepoEntry, repo_id};
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::*;
    use crate::ops::Call;
    use crate::registry::{Identity, REGISTRY_FILE, RegistryTask};
    use crate::repo_state::{Repos, Settings};
    use crate::server::HubParts;
    use crate::transport::PeerIdentity;

    type TestResult = Result<(), Box<dyn Error>>;

    /// The project codes of the test repositories.
    const CODES: [&str; 2] = ["LOGIN", "OTHER"];

    /// Creates the managed repository `code` at `repo`, with its log
    /// written by `writer`, and returns its registry entry.
    pub(crate) fn managed(
        repo: &Path,
        code: &str,
        writer: &WriterInfo,
    ) -> Result<RepoEntry, Box<dyn Error>> {
        fs::create_dir_all(repo.join("sub"))?;
        let layout = Repo {
            main_root: repo.to_owned(),
            class: Class::Managed,
        };
        fs::create_dir_all(layout.decisions().parent().ok_or("no parent")?)?;
        fs::write(
            layout.config(),
            format!("schema_version = \"2.0\"\n\n[project]\ncode = \"{code}\"\n"),
        )?;
        drop(Log::open(&layout, code.parse()?, writer.clone(), |_| {})?);
        let status = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["init", "--quiet", "--initial-branch=main"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if !status.success() {
            return Err("git init failed".into());
        }
        let common_dir = repo.join(".git");
        Ok(RepoEntry {
            code: code.parse()?,
            repo_id: repo_id(&common_dir)?,
            main_root: repo.to_owned(),
            common_dir: Some(common_dir),
            workspace: None,
            registered_at: "2026-01-01T00:00:00Z".parse()?,
        })
    }

    /// Two registered managed repositories and the hub serving them, whose
    /// user layer sets no login.
    struct Fixture {
        _root: TempDir,
        /// The only folder on the hub's `PATH`.
        #[cfg(unix)]
        bin: PathBuf,
        repo: PathBuf,
        other: PathBuf,
        hub: Arc<Hub>,
    }

    impl Fixture {
        fn new() -> Result<Self, Box<dyn Error>> {
            let root = tempfile::tempdir()?;
            let base = fs::canonicalize(root.path())?;
            let home = base.join("home");
            fs::create_dir_all(&home)?;
            let writer = WriterInfo {
                version: env!("CARGO_PKG_VERSION").parse()?,
                instance: Instance::parse("test-login")?,
            };
            let [repo, other] = CODES.map(|code| base.join(code));
            let mut registry = Registry::default();
            for (path, code) in [&repo, &other].into_iter().zip(CODES) {
                registry
                    .repos
                    .insert(code.to_owned(), managed(path, code, &writer)?);
            }
            registry.write(&home.join(REGISTRY_FILE))?;
            let mut parts = HubParts::new(
                PeerIdentity::Uid(0),
                Repos::new(Settings::new(writer)),
                RegistryTask::load(Identity::running(Instance::parse("test-login")?, home)),
            );
            // The hub finds `claude` only in this folder.
            let bin = base.join("bin");
            fs::create_dir_all(&bin)?;
            parts.workers.env = [(OsString::from("PATH"), bin.clone().into_os_string())]
                .into_iter()
                .collect();
            parts.workers.user_config = base.join("config.toml");
            parts.workers.confinement = Confinement::Off;
            Ok(Self {
                _root: root,
                #[cfg(unix)]
                bin,
                repo,
                other,
                hub: Arc::new(Hub::new(parts)),
            })
        }

        /// Writes `script` as the `claude` on the hub's `PATH`.
        #[cfg(unix)]
        fn claude(&self, script: &str) -> TestResult {
            use std::os::unix::fs::PermissionsExt;

            let claude = self.bin.join(CLAUDE);
            fs::write(&claude, script)?;
            fs::set_permissions(&claude, fs::Permissions::from_mode(0o755))?;
            Ok(())
        }

        /// Calls `method` with `params` from the checkout `cwd`.
        async fn call(
            &self,
            method: &str,
            cwd: &Path,
            mut params: Value,
        ) -> Result<Value, Box<dyn Error>> {
            params["cwd"] = json!(cwd);
            let call = Call {
                hub: Arc::clone(&self.hub),
                params,
            };
            Ok(self.hub.dispatch.call(method, call).await?)
        }

        /// The login questions the question sets of the repository at
        /// `repo` hold.
        async fn logins(&self, repo: &Path) -> Result<Vec<Question>, Box<dyn Error>> {
            let state = repo_for(&self.hub, repo)
                .await
                .map_err(|refusal| format!("{refusal:?}"))?;
            Ok(state.read(|index| {
                index
                    .question_sets()
                    .values()
                    .flat_map(|opened| opened.questions.clone())
                    .filter(|question| question.gate == Gate::Login)
                    .collect()
            }))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn login_question_opens_once_per_hub_instance() -> TestResult {
        let fixture = Fixture::new()?;
        for (repo, code) in [&fixture.repo, &fixture.other].into_iter().zip(CODES) {
            let task = format!("{code}-0001");
            let urn = Urn::new(UrnTarget::Entity {
                workspace: code.parse()?,
                project: code.parse()?,
                repository: code.parse()?,
                key: EntityKey::Task(task.parse()?),
            })?;
            let created = fixture
                .call(
                    "domain.task.create",
                    repo,
                    json!({
                        "urn": urn.to_string(),
                        "expected_revision": 0,
                        "idempotency_key": "task",
                        "actor": "operator:OP-0001",
                        "spec": {"key": task, "title": "Do the work", "intent": "The work."},
                    }),
                )
                .await?;
            assert_eq!(created["status"], "ok", "{created}");

            let answer = fixture
                .call(
                    "runtime.task.dispatch",
                    repo,
                    json!({"task": task, "idempotency_key": "dispatch"}),
                )
                .await?;
            assert_eq!(
                answer["driver_fallback"],
                json!({"driver": "session", "cause": "login_unset"}),
                "{answer}"
            );
        }
        let first = fixture.logins(&fixture.repo).await?;
        assert_eq!(first.len(), 1, "{first:?}");
        assert_eq!(first[0].status, QuestionStatus::Waiting);
        assert_eq!(fixture.logins(&fixture.other).await?, []);
        Ok(())
    }

    /// Polls `future` once and returns whether it is still running.
    async fn pends<F: Future>(mut future: std::pin::Pin<&mut F>) -> bool {
        std::future::poll_fn(|context| Poll::Ready(future.as_mut().poll(context).is_pending()))
            .await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn login_question_opens_once_when_two_repositories_raise_it_together() -> TestResult {
        let fixture = Fixture::new()?;
        let (hub, repo, other) = (&fixture.hub, &fixture.repo, &fixture.other);
        let refused = |refusal: Refusal| format!("{refusal:?}");
        let first_state = repo_for(hub, repo).await.map_err(refused)?;
        let second_state = repo_for(hub, other).await.map_err(refused)?;
        let mut first = pin!(raise_in(hub, &first_state, repo));
        let mut second = pin!(raise_in(hub, &second_state, other));
        // With both repositories loaded, the look for a waiting question
        // suspends nowhere: one poll takes each raise past its look, or to
        // the wait for the other, before either has opened a question.
        assert!(pends(first.as_mut()).await);
        assert!(pends(second.as_mut()).await);

        first.await.map_err(refused)?;
        second.await.map_err(refused)?;
        let opened = fixture.logins(repo).await?.len() + fixture.logins(other).await?.len();
        assert_eq!(opened, 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn raise_opens_one_login_question_and_a_second_dispatch_joins_it() -> TestResult {
        let fixture = Fixture::new()?;
        raise(&fixture.hub, &fixture.repo)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        raise(&fixture.hub, &fixture.repo.join("sub"))
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let logins = fixture.logins(&fixture.repo).await?;
        assert_eq!(logins.len(), 1);
        let question = &logins[0];
        assert_eq!(question.status, QuestionStatus::Waiting);
        assert!(question.protected);
        assert!(question.options.iter().all(|option| !option.recommended));
        assert!(
            matches!(&question.on_seal, OnSeal::SetLogin { provider, .. } if provider == "claude")
        );
        let shown = serde_json::to_string(&question.display)?;
        assert!(shown.contains("signed in with: unknown"), "{shown}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn raise_opens_its_own_question_while_the_repository_of_another_is_closed() -> TestResult
    {
        let fixture = Fixture::new()?;
        let refused = |refusal: Refusal| format!("{refusal:?}");
        raise(&fixture.hub, &fixture.other).await.map_err(refused)?;
        let closed = fixture.hub.repos.close(&CODES[1].parse()?).await?;
        raise(&fixture.hub, &fixture.repo).await.map_err(refused)?;
        drop(closed);
        for repo in [&fixture.repo, &fixture.other] {
            let logins = fixture.logins(repo).await?;
            assert_eq!(logins.len(), 1, "{logins:?}");
            assert_eq!(logins[0].status, QuestionStatus::Waiting);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn raise_shows_only_the_auth_method_claude_auth_status_prints() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.claude(
            "#!/bin/sh\n[ \"$1 $2\" = \"auth status\" ] || exit 2\necho '{\"authMethod\":\"claude.ai\",\"apiKeySource\":\"none\",\"subscriptionType\":\"max\"}'\nexit 1\n",
        )?;
        raise(&fixture.hub, &fixture.repo)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let logins = fixture.logins(&fixture.repo).await?;
        assert_eq!(logins.len(), 1);
        let shown = serde_json::to_string(&logins[0].display)?;
        assert!(shown.contains("signed in with: claude.ai\""), "{shown}");
        assert!(
            !shown.contains("max") && !shown.contains("apiKeySource"),
            "{shown}"
        );
        Ok(())
    }

    fn env(names: &[&str]) -> HubEnv {
        names
            .iter()
            .map(|name| (OsString::from(name), OsString::from("value")))
            .collect()
    }

    #[test]
    fn auth_method_reads_only_the_auth_method_field() {
        let plan = br#"{"loggedIn":true,"authMethod":"claude.ai","apiKeySource":"ANTHROPIC_API_KEY","subscriptionType":"max"}"#; // pragma: allowlist secret
        assert_eq!(auth_method(plan).as_deref(), Some("claude.ai"));
        let signed_out = br#"{"loggedIn":false,"authMethod":"none","apiProvider":"firstParty"}"#;
        assert_eq!(auth_method(signed_out).as_deref(), Some("none"));
        assert_eq!(auth_method(br#"{"authMethod":""}"#).as_deref(), Some(""));
    }

    #[test]
    fn auth_method_is_none_without_a_string_field() {
        for status in [
            &b""[..],
            b"not json",
            b"[]",
            br#""claude.ai""#,
            br#"{"apiKeySource":"none"}"#, // pragma: allowlist secret
            br#"{"authMethod":null}"#,
            br#"{"authMethod":1}"#,
            br#"{"auth":{"authMethod":"claude.ai"}}"#,
        ] {
            assert_eq!(
                auth_method(status),
                None,
                "{}",
                String::from_utf8_lossy(status)
            );
        }
    }

    #[test]
    fn gate_refuses_an_api_key_in_the_environment_under_subscription() {
        let refused = gate(LoginAuth::Subscription, &env(&[API_KEY])).unwrap_err();
        assert_eq!(refused.code, ErrorCode::AuthSourceMismatch);
        let mut empty = env(&[]);
        empty.insert(OsString::from(API_KEY), OsString::new());
        assert_eq!(
            gate(LoginAuth::Subscription, &empty).unwrap_err().code,
            ErrorCode::AuthSourceMismatch
        );
    }

    #[test]
    fn gate_passes_subscription_without_an_api_key_and_api_key_with_one() {
        assert_eq!(gate(LoginAuth::Subscription, &env(&[])), Ok(()));
        let others = env(&[
            "ANTHROPIC_BASE_URL",
            "anthropic_api_key",
            "ANTHROPIC_API_KEY_FILE",
        ]);
        assert_eq!(gate(LoginAuth::Subscription, &others), Ok(()));
        assert_eq!(gate(LoginAuth::ApiKey, &env(&[API_KEY])), Ok(()));
    }

    #[test]
    fn gate_refuses_an_api_key_login_without_a_key_as_login_missing() {
        let mut empty = env(&[]);
        empty.insert(OsString::from(API_KEY), OsString::new());
        for none in [env(&[]), env(&["OPENAI_API_KEY"]), empty] {
            let refused = gate(LoginAuth::ApiKey, &none).unwrap_err();
            assert_eq!(refused.code, ErrorCode::LoginMissing);
            assert!(refused.message.contains(API_KEY), "{refused:?}");
            assert!(refused.remediation.contains(API_KEY), "{refused:?}");
        }
    }
}
