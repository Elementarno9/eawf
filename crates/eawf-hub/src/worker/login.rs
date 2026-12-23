//! The login gate a Claude worker launch passes first, and the login
//! question the hub raises while no Claude login is chosen.

use std::ffi::OsStr;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use eawf_config::model::ClaudeAuth;
use eawf_jail::env::HubEnv;
use eawf_model::error::{DomainError, ErrorCode};
use eawf_model::question::{Gate, QuestionStatus, login_question};
use eawf_model::question_read::QuestionOpenParams;
use eawf_store::record::RequestStamp;

use crate::ops::domain::Stop;
use crate::ops::question::opened;
use crate::registry::Refusal;
use crate::resolve::repo_for;
use crate::server::Hub;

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

/// Checks that a Claude worker may launch on the login `auth`, the value of
/// `accounts.claude.auth`, with the hub's environment `env`, which the jail
/// passes the `ANTHROPIC_*` names of to the worker.
///
/// # Errors
///
/// Returns `login_unset` for `none`, under which the hub starts no Claude
/// worker, and `auth_source_mismatch` for `subscription` while `env` holds
/// `ANTHROPIC_API_KEY`, which the worker would use in place of the plan
/// login.
pub fn gate(auth: ClaudeAuth, env: &HubEnv) -> Result<(), DomainError> {
    match auth {
        ClaudeAuth::Subscription if env.contains_key(OsStr::new(API_KEY)) => Err(DomainError {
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
        ClaudeAuth::Subscription | ClaudeAuth::ApiKey => Ok(()),
        ClaudeAuth::None => Err(DomainError {
            code: ErrorCode::LoginUnset,
            message: "accounts.claude.auth chose no Claude workers".to_owned(),
            entity_ref: None,
            guard: None,
            remediation: "run the Task in your own session, or answer the login question again with eawf config set --user accounts.claude.auth subscription".to_owned(),
        }),
    }
}

/// Opens the login question in the repository `cwd` lies in, unless one
/// opened there still waits for its answer, which this dispatch then
/// joins. The question names the `authMethod` that `claude auth status`
/// prints, run with the hub's environment.
///
/// # Errors
///
/// Refuses with the refusal of the repository lookup and the first
/// refusal of `question.open`, and with an internal error when the
/// request does not encode or `question.open` fails.
pub(crate) async fn raise(hub: &Arc<Hub>, cwd: &Path) -> Result<(), Refusal> {
    let state = repo_for(hub, cwd).await?;
    let (waiting, asked) = state.read(|index| {
        let logins: Vec<QuestionStatus> = index
            .question_sets()
            .values()
            .flat_map(|opened| &opened.questions)
            .filter(|question| question.gate == Gate::Login)
            .map(|question| question.status)
            .collect();
        (logins.contains(&QuestionStatus::Waiting), logins.len())
    });
    if waiting {
        return Ok(());
    }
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
        .map(drop)
        .map_err(|stop| match stop {
            Stop::Refused(errors) => errors.into_iter().next().map_or_else(
                || Refusal::Internal(format!("{OPEN} refused with no error")),
                Refusal::Domain,
            ),
            Stop::Internal(message) => Refusal::Internal(message),
        })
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
mod tests {
    use std::error::Error;
    use std::ffi::OsString;
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;

    use eawf_layout::{Class, Instance, Repo};
    use eawf_model::question::{OnSeal, Question};
    use eawf_store::log::Log;
    use eawf_store::record::WriterInfo;
    use eawf_store::registry::{Registry, RepoEntry, repo_id};
    use tempfile::TempDir;

    use super::*;
    use crate::registry::{Identity, REGISTRY_FILE, RegistryTask};
    use crate::repo_state::{Repos, Settings};
    use crate::server::HubParts;
    use crate::transport::PeerIdentity;

    type TestResult = Result<(), Box<dyn Error>>;

    /// The project code of the test repository.
    const CODE: &str = "LOGIN";

    /// One registered managed repository and the hub serving it.
    struct Fixture {
        _root: TempDir,
        /// The only folder on the hub's `PATH`.
        bin: PathBuf,
        repo: PathBuf,
        hub: Arc<Hub>,
    }

    impl Fixture {
        fn new() -> Result<Self, Box<dyn Error>> {
            let root = tempfile::tempdir()?;
            let base = fs::canonicalize(root.path())?;
            let repo = base.join("repo");
            let home = base.join("home");
            fs::create_dir_all(&home)?;
            fs::create_dir_all(repo.join("sub"))?;
            let layout = Repo {
                main_root: repo.clone(),
                class: Class::Managed,
            };
            fs::create_dir_all(layout.decisions().parent().ok_or("no parent")?)?;
            fs::write(
                layout.config(),
                format!("schema_version = \"2.0\"\n\n[project]\ncode = \"{CODE}\"\n"),
            )?;
            let writer = WriterInfo {
                version: env!("CARGO_PKG_VERSION").parse()?,
                instance: Instance::parse("test-login")?,
            };
            drop(Log::open(&layout, CODE.parse()?, writer.clone(), |_| {})?);
            let status = Command::new("git")
                .arg("-C")
                .arg(&repo)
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
            let entry = RepoEntry {
                code: CODE.parse()?,
                repo_id: repo_id(&common_dir)?,
                main_root: repo.clone(),
                common_dir: Some(common_dir),
                workspace: None,
                registered_at: "2026-01-01T00:00:00Z".parse()?,
            };
            Registry {
                repos: [(CODE.to_owned(), entry)].into_iter().collect(),
                ..Registry::default()
            }
            .write(&home.join(REGISTRY_FILE))?;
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
            Ok(Self {
                _root: root,
                bin,
                repo,
                hub: Arc::new(Hub::new(parts)),
            })
        }

        /// The login questions the repository's question sets hold.
        async fn logins(&self) -> Result<Vec<Question>, Box<dyn Error>> {
            let state = repo_for(&self.hub, &self.repo)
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
    async fn raise_opens_one_login_question_and_a_second_dispatch_joins_it() -> TestResult {
        let fixture = Fixture::new()?;
        raise(&fixture.hub, &fixture.repo)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        raise(&fixture.hub, &fixture.repo.join("sub"))
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let logins = fixture.logins().await?;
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

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn raise_shows_only_the_auth_method_claude_auth_status_prints() -> TestResult {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new()?;
        let claude = fixture.bin.join(CLAUDE);
        fs::write(
            &claude,
            "#!/bin/sh\n[ \"$1 $2\" = \"auth status\" ] || exit 2\necho '{\"authMethod\":\"claude.ai\",\"apiKeySource\":\"none\",\"subscriptionType\":\"max\"}'\nexit 1\n",
        )?;
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o755))?;
        raise(&fixture.hub, &fixture.repo)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let logins = fixture.logins().await?;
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
        let refused = gate(ClaudeAuth::Subscription, &env(&[API_KEY])).unwrap_err();
        assert_eq!(refused.code, ErrorCode::AuthSourceMismatch);
        let mut empty = env(&[]);
        empty.insert(OsString::from(API_KEY), OsString::new());
        assert_eq!(
            gate(ClaudeAuth::Subscription, &empty).unwrap_err().code,
            ErrorCode::AuthSourceMismatch
        );
    }

    #[test]
    fn gate_passes_subscription_without_an_api_key_and_api_key_with_one() {
        assert_eq!(gate(ClaudeAuth::Subscription, &env(&[])), Ok(()));
        let others = env(&[
            "ANTHROPIC_BASE_URL",
            "anthropic_api_key",
            "ANTHROPIC_API_KEY_FILE",
        ]);
        assert_eq!(gate(ClaudeAuth::Subscription, &others), Ok(()));
        assert_eq!(gate(ClaudeAuth::ApiKey, &env(&[API_KEY])), Ok(()));
        assert_eq!(gate(ClaudeAuth::ApiKey, &env(&[])), Ok(()));
    }

    #[test]
    fn gate_starts_no_claude_worker_under_none() {
        assert_eq!(
            gate(ClaudeAuth::None, &env(&[])).unwrap_err().code,
            ErrorCode::LoginUnset
        );
        assert_eq!(
            gate(ClaudeAuth::None, &env(&[API_KEY])).unwrap_err().code,
            ErrorCode::LoginUnset
        );
    }
}
