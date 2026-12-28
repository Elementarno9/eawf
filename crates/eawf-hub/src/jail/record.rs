//! Recording every boundary decision as a sandbox decision row.
//!
//! One [`Decisions`] serves one worker Run. Each tier 1, 2 or 3 decision,
//! a judged `guard.judge` request or an egress decision of the Run's
//! proxy, becomes one `sandbox_decision` row of the Run log, and each
//! refusal is also appended to the Run's refusal file, which the Codex
//! result hook reads to annotate a tool result. The row carries a class
//! and a target class, never the host, the URL or the path of the call. An
//! allow whose row cannot be written becomes a refusal, which counts as no
//! denial; a refusal whose row cannot be written keeps the Run's report
//! from sealing.

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use eawf_hook::rules::RuleId;
use eawf_jail::activity::EgressClass;
use eawf_jail::proxy::rules::{EgressDecision, HostClass, Verdict};
use eawf_jail::proxy::server::{DecisionSink, NotRecorded};
use eawf_model::keys::{Digest, RunKey};
use eawf_model::worker::{GuardJudge, Judgement, Refusal, RefusalTier};
use eawf_store::log::NewRecord;
use eawf_store::record::{
    Activity, Body, DecidedBy, DecisionTier, GrantScope, SandboxDecision, SandboxVerdict,
};

use crate::jail::judge::{unrecorded, wire_refusal};
use crate::repo_state::RepoState;

/// The name of a Run's refusal file in its private temporary folder, one
/// typed refusal per line.
pub const REFUSAL_FILE: &str = "eawf-refusals.jsonl";

/// The actor of every decision row.
const HUB_ACTOR: &str = "hub";

/// The class of an egress decision of the proxy.
pub(crate) const EGRESS: &str = "egress";

/// The class recorded for a class the worker named that no class has, so
/// the row never carries what it sent.
const UNKNOWN: &str = "unknown";

/// The target class of a proxy request whose host did not canonicalise.
const NO_HOST_CLASS: &str = "none";

/// The longest target class name a row records, and the longest tool name
/// a reviewer reads.
const CLASS_MAX: usize = 64;

/// The refusals of a Run whose rows were not written: its report cannot
/// seal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "denial_unrecorded: {count} refusals of this Run were not recorded, so its report cannot seal"
)]
pub struct Unrecorded {
    /// How many refusals were not recorded.
    pub count: usize,
}

/// The decision record of one worker Run.
#[derive(Debug)]
pub struct Decisions {
    run: RunKey,
    activity: Activity,
    policy_digest: Digest,
    state: Arc<RepoState>,
    /// The refusal file, in a folder the Run may write.
    refusal_file: PathBuf,
    /// The hub runtime, on which a proxy thread waits for its row.
    runtime: tokio::runtime::Handle,
    unrecorded: AtomicUsize,
}

/// One decision, before it becomes a row.
struct Decided<'a> {
    verdict: SandboxVerdict,
    rule_id: &'a str,
    class: &'a str,
    target_class: &'a str,
    refusal: Option<&'a Refusal>,
    decided_by: DecidedBy,
    scope: Option<GrantScope>,
}

impl Decisions {
    /// Starts the record of the Run `run`, of the activity `activity`,
    /// whose jail policy has the digest `policy_digest`, writing its rows
    /// through `state` and its refusals to `refusal_file`.
    ///
    /// # Panics
    ///
    /// Panics when not called on the hub's Tokio runtime.
    #[must_use]
    pub fn new(
        run: RunKey,
        activity: Activity,
        policy_digest: Digest,
        state: Arc<RepoState>,
        refusal_file: PathBuf,
    ) -> Self {
        Self {
            run,
            activity,
            policy_digest,
            state,
            refusal_file,
            runtime: tokio::runtime::Handle::current(),
            unrecorded: AtomicUsize::new(0),
        }
    }

    /// Records the hub's `judgement` of the worker's `request`. An allow
    /// or a deny is one row; a review is no decision yet, so it records
    /// nothing until its second answer comes.
    ///
    /// Returns the judgement the worker may be given: `judgement`, or the
    /// hub's refusal in the place of an allow whose row was not written.
    #[must_use = "an allow that was not recorded must not reach the worker"]
    pub async fn judged(&self, request: &GuardJudge, judgement: Judgement) -> Judgement {
        self.decided(request, judgement, DecidedBy::Rule, Some(GrantScope::Once))
            .await
    }

    /// Records the reviewer Run `reviewer`'s `judgement` of the worker's
    /// `request`, given now or kept from an equal call, as one row decided
    /// by that Run, an allow holding for `scope`; `None` for a refusal.
    ///
    /// Returns the judgement the worker may be given, as
    /// [`Decisions::judged`] does.
    #[must_use = "an allow that was not recorded must not reach the worker"]
    pub async fn reviewed(
        &self,
        request: &GuardJudge,
        judgement: Judgement,
        reviewer: &RunKey,
        scope: Option<GrantScope>,
    ) -> Judgement {
        self.decided(
            request,
            judgement,
            DecidedBy::Reviewer(reviewer.clone()),
            scope,
        )
        .await
    }

    /// Records `judgement` of `request`, decided by `decided_by`, an allow
    /// holding for `scope`, and returns the judgement the worker may be
    /// given.
    async fn decided(
        &self,
        request: &GuardJudge,
        judgement: Judgement,
        decided_by: DecidedBy,
        scope: Option<GrantScope>,
    ) -> Judgement {
        let (verdict, rule_id, refusal) = match &judgement {
            Judgement::Allow { rule_id } => (SandboxVerdict::Allow, rule_id, None),
            Judgement::Deny { refusal } => (SandboxVerdict::Deny, &refusal.rule_id, Some(refusal)),
            Judgement::Review { .. } => return judgement,
        };
        let recorded = self
            .write(Decided {
                verdict,
                rule_id,
                class: &request.class,
                target_class: &request.target_class,
                refusal,
                decided_by,
                scope,
            })
            .await;
        if let Judgement::Allow { rule_id } = &judgement
            && recorded.is_err()
        {
            return Judgement::Deny {
                refusal: unrecorded(rule_id),
            };
        }
        judgement
    }

    /// Returns whether the Run's report may seal.
    ///
    /// # Errors
    ///
    /// Returns [`Unrecorded`] when a refusal of the Run was not recorded.
    pub fn seal(&self) -> Result<(), Unrecorded> {
        match self.unrecorded.load(Ordering::SeqCst) {
            0 => Ok(()),
            count => Err(Unrecorded { count }),
        }
    }

    /// Records the proxy's `decision` as one row.
    ///
    /// # Errors
    ///
    /// Returns [`NotRecorded`] when the row was not written.
    pub(crate) async fn egress(&self, decision: &EgressDecision) -> Result<(), NotRecorded> {
        let target_class = decision.target_class.map_or(NO_HOST_CLASS, host_class_name);
        let refusal = match &decision.verdict {
            Verdict::Allow(_) => None,
            // One the hub itself refused is no reviewer's, also under a row
            // that sends the host to one.
            Verdict::Deny(refusal) => Some(match decision.reviewed_by {
                Some(_) => wire_refusal(refusal),
                None => Refusal {
                    tier: RefusalTier::Rule,
                    ..wire_refusal(refusal)
                },
            }),
        };
        let (verdict, rule) = match &decision.verdict {
            Verdict::Allow(rule) => (SandboxVerdict::Allow, *rule),
            Verdict::Deny(refusal) => (SandboxVerdict::Deny, refusal.rule_id),
        };
        let (decided_by, scope) = match &decision.reviewed_by {
            Some(by) if by.for_run => (DecidedBy::Reviewer(by.run.clone()), GrantScope::Run),
            Some(by) => (DecidedBy::Reviewer(by.run.clone()), GrantScope::Once),
            None => (DecidedBy::Rule, GrantScope::Once),
        };
        self.write(Decided {
            verdict,
            rule_id: rule.row().id,
            class: EGRESS,
            target_class,
            refusal: refusal.as_ref(),
            decided_by,
            scope: Some(scope),
        })
        .await
    }

    /// Writes the row of `decided` and waits for it, and appends its
    /// refusal, or the one an unwritten allow becomes, to the refusal file.
    /// A refusal whose row is not written is counted against the seal; a
    /// line the refusal file does not take is only logged, as the file is
    /// the agent's advice, not the record.
    ///
    /// # Errors
    ///
    /// Returns [`NotRecorded`] when the row was not written.
    async fn write(&self, decided: Decided<'_>) -> Result<(), NotRecorded> {
        let row = SandboxDecision {
            run: self.run.clone(),
            activity: self.activity,
            job: None,
            tier: decision_tier(&decided.decided_by),
            decision: decided.verdict,
            rule_id: decided.rule_id.to_owned(),
            class: class_name(decided.class).to_owned(),
            target_class: target_class_name(decided.target_class).to_owned(),
            decided_by: decided.decided_by,
            scope: decided
                .scope
                .filter(|_| decided.verdict == SandboxVerdict::Allow),
            policy_digest: self.policy_digest.clone(),
        };
        let written = match self.state.submit(NewRecord {
            actor: HUB_ACTOR.to_owned(),
            body: Body::SandboxDecision(row),
        }) {
            Ok(acknowledgement) => acknowledgement.await.map(drop),
            Err(error) => Err(error),
        };
        if let Err(error) = &written {
            tracing::error!(run = self.run.as_str(), rule = decided.rule_id, %error, "a sandbox decision was not recorded");
            if decided.verdict == SandboxVerdict::Deny {
                self.unrecorded.fetch_add(1, Ordering::SeqCst);
            }
        }
        let instead = (written.is_err() && decided.verdict == SandboxVerdict::Allow)
            .then(|| unrecorded(decided.rule_id));
        if let Some(refusal) = decided.refusal.or(instead.as_ref())
            && let Err(error) = self.annotate(refusal)
        {
            tracing::warn!(run = self.run.as_str(), %error, "a refusal did not reach the refusal file");
        }
        written.map_err(|_| NotRecorded)
    }

    /// Appends `refusal` as one line to the refusal file. The Run writes
    /// the folder too, so whatever it put in the file's place is refused
    /// and no link is followed.
    fn annotate(&self, refusal: &Refusal) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(refusal)?;
        line.push(b'\n');
        eawf_platform::append::append_only_file(&self.refusal_file)?.write_all(&line)
    }
}

impl DecisionSink for Decisions {
    /// Records `decision` and waits for its row, on a proxy thread, which
    /// runs outside the hub runtime.
    fn record(&self, decision: EgressDecision) -> Result<(), NotRecorded> {
        self.runtime.block_on(self.egress(&decision))
    }
}

/// Returns the tier of a decision `decided_by` made, so no row pairs a
/// tier with a decider of another one.
const fn decision_tier(decided_by: &DecidedBy) -> DecisionTier {
    match decided_by {
        DecidedBy::Rule => DecisionTier::Rule,
        DecidedBy::Reviewer(_) => DecisionTier::Reviewer,
        DecidedBy::Operator => DecisionTier::Operator,
    }
}

const fn host_class_name(class: HostClass) -> &'static str {
    match class {
        HostClass::Open(EgressClass::Provider) => "provider",
        HostClass::Open(EgressClass::Registry) => "registry",
        HostClass::Open(EgressClass::Docs) => "docs",
        HostClass::Open(EgressClass::Granted) => "granted",
        HostClass::Open(EgressClass::Web) => "web",
        HostClass::GitRemote => "git_remote",
        HostClass::Local => "local",
    }
}

/// Returns the action class `text` when it is the id of a row of the
/// shared rule table, such as `git.write`, or [`EGRESS`], and [`UNKNOWN`]
/// otherwise. A worker names the class of its own call, so this is where
/// a host, a URL or a path it sent stops.
pub(crate) fn class_name(text: &str) -> &str {
    if text == EGRESS || RuleId::parse(text).is_some() {
        text
    } else {
        UNKNOWN
    }
}

/// Returns the target class `text` when it is a class name, lowercase
/// ASCII letters, digits and `_` as in `git_local`, and [`UNKNOWN`]
/// otherwise; with no `.`, no host name passes either.
pub(crate) fn target_class_name(text: &str) -> &str {
    name_of(text, |byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'
    })
}

/// Returns the tool name `text` when it is one, ASCII letters, digits, `_`
/// and `-` as in `mcp__docs__read`, and [`UNKNOWN`] otherwise.
pub(crate) fn tool_name(text: &str) -> &str {
    name_of(text, |byte| {
        byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
    })
}

/// Returns `text` when it is 1 to [`CLASS_MAX`] bytes that `allowed` takes,
/// and [`UNKNOWN`] otherwise.
fn name_of(text: &str, allowed: fn(u8) -> bool) -> &str {
    let named = !text.is_empty() && text.len() <= CLASS_MAX && text.bytes().all(allowed);
    if named { text } else { UNKNOWN }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::io::{Read as _, Write as _};
    use std::net::{Ipv4Addr, SocketAddr, TcpListener};
    use std::path::Path;
    use std::sync::Arc;

    use eawf_hook::rules::RuleId;
    use eawf_jail::activity::{Activity as JailActivity, EgressClass};
    use eawf_jail::policy::{JailPolicy, Profile};
    use eawf_jail::provider::Provider;
    use eawf_jail::proxy::host::Host;
    use eawf_jail::proxy::rules::{EgressDecision, EgressRules, Grants, HostClass, Verdict};
    use eawf_jail::proxy::server::{DecisionSink, Dial, Proxy, RunEgress};
    use eawf_layout::{Class, Instance, Repo, RuntimeKind};
    use eawf_model::keys::{Digest, RunKey, TaskKey};
    use eawf_model::run::RunBinding;
    use eawf_model::worker::{Denied, GuardJudge, Judgement, Refusal, RefusalTier};
    use eawf_store::record::{Activity, GrantScope, WriterInfo};
    use serde_json::Value;

    use super::{Decisions, REFUSAL_FILE, Unrecorded, class_name, target_class_name};
    use crate::index::Index;
    use crate::repo_state::{RepoState, Repos, Settings};

    type TestResult = Result<(), Box<dyn Error>>;

    /// Grants no host.
    struct NoGrants;

    impl Grants for NoGrants {
        fn is_granted(&self, _host: &Host, _port: u16) -> bool {
            false
        }
    }

    fn run() -> Result<RunKey, Box<dyn Error>> {
        Ok("RUN-00000001".parse()?)
    }

    fn policy() -> Result<(JailPolicy, Digest), Box<dyn Error>> {
        let binding = RunBinding::Task("ABC-0001".parse::<TaskKey>()?);
        let policy = JailPolicy::compile(Profile::Standard, JailActivity::Implement, &binding);
        let digest = policy.digest()?;
        Ok((policy, digest))
    }

    fn request(class: &str) -> Result<GuardJudge, Box<dyn Error>> {
        Ok(GuardJudge {
            id: 1,
            run: run()?,
            tool: "Bash".to_owned(),
            class: class.to_owned(),
            target_class: "git_local".to_owned(),
            input_digest: format!("sha256:{}", "0".repeat(64)).try_into()?,
        })
    }

    fn git_write_refused() -> Judgement {
        Judgement::Deny {
            refusal: Refusal {
                denied: Denied,
                rule_id: "git.write".to_owned(),
                tier: RefusalTier::Rule,
                reason: "a git ref write is refused".to_owned(),
                remedy: "the hub records your changes; list them in your report".to_owned(),
            },
        }
    }

    fn repo_at(dir: &Path) -> Repo {
        Repo {
            main_root: dir.to_path_buf(),
            class: Class::Managed,
        }
    }

    /// The writable state of a repository `ABC` in `dir`.
    async fn writable(dir: &Path) -> Result<Arc<RepoState>, Box<dyn Error>> {
        let repo = repo_at(dir);
        if let Some(folder) = repo.decisions().parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(repo.decisions(), "")?;
        let repos = Repos::new(Settings::new(WriterInfo {
            version: env!("CARGO_PKG_VERSION").parse()?,
            instance: Instance::parse("test-record")?,
        }));
        Ok(repos.open(&"ABC".parse()?, &repo).await?)
    }

    /// The `data` of every `sandbox_decision` record in the logs of `dir`.
    fn rows(dir: &Path) -> Result<Vec<Value>, Box<dyn Error>> {
        let mut rows = Vec::new();
        for entry in fs::read_dir(repo_at(dir).runtime_path(RuntimeKind::Log))? {
            for line in fs::read_to_string(entry?.path())?.lines() {
                let record: Value = serde_json::from_str(line)?;
                if record["kind"] == "sandbox_decision" {
                    rows.push(record["data"].clone());
                }
            }
        }
        Ok(rows)
    }

    /// Every string in `value`, nested ones included.
    fn strings(value: &Value) -> Vec<String> {
        match value {
            Value::String(text) => vec![text.clone()],
            Value::Array(items) => items.iter().flat_map(strings).collect(),
            Value::Object(fields) => fields.values().flat_map(strings).collect(),
            Value::Null | Value::Bool(_) | Value::Number(_) => Vec::new(),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sandbox_decision_row_shape_after_a_refused_host() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = fs::canonicalize(root.path())?;
        let state = writable(&dir).await?;
        let (policy, digest) = policy()?;
        let decisions = Arc::new(Decisions::new(
            run()?,
            Activity::Implement,
            digest.clone(),
            Arc::clone(&state),
            dir.join(REFUSAL_FILE),
        ));
        let sink: Arc<dyn DecisionSink> = decisions.clone();
        let proxy = Proxy::bind(&dir.join("proxy.sock"))?;
        let handle = proxy.serve(RunEgress {
            rules: EgressRules::new(&policy, Provider::Claude, None),
            grants: Arc::new(NoGrants),
            quota: Arc::default(),
            sink,
            review: None,
            dial: Dial::Fixed(SocketAddr::from((Ipv4Addr::LOCALHOST, 9))),
        })?;
        let endpoint = handle.endpoint().clone();
        let reply = tokio::task::spawn_blocking(move || -> std::io::Result<String> {
            let mut client = endpoint.connect()?;
            client
                .write_all(b"CONNECT example.org:443 HTTP/1.1\r\nHost: example.org:443\r\n\r\n")?;
            let mut reply = String::new();
            client.read_to_string(&mut reply)?;
            Ok(reply)
        })
        .await??;
        handle.stop();
        assert!(reply.starts_with("HTTP/1.1 403"), "{reply}");

        let rows = rows(&dir)?;
        assert_eq!(rows.len(), 1, "{rows:?}");
        let row = &rows[0];
        assert_eq!(row["run"], "RUN-00000001");
        assert_eq!(row["activity"], "implement");
        assert_eq!(row["tier"], 1);
        assert_eq!(row["decision"], "deny");
        assert_eq!(row["rule_id"], "egress.default_deny");
        assert_eq!(row["class"], "egress");
        assert_eq!(row["target_class"], "web");
        assert_eq!(row["decided_by"], "rule");
        assert_eq!(row["scope"], Value::Null);
        assert_eq!(row["policy_digest"], digest.as_str());
        for text in strings(row) {
            assert!(
                !text.contains("://") && !text.starts_with('/') && !text.contains("example.org"),
                "a row field holds a URL, a host or an absolute path: {text}"
            );
        }
        let refusals = fs::read_to_string(dir.join(REFUSAL_FILE))?;
        let lines: Vec<Value> = refusals
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert_eq!(lines.len(), 1, "{refusals}");
        assert_eq!(lines[0]["denied"], true);
        assert_eq!(lines[0]["rule_id"], "egress.default_deny");
        assert_eq!(decisions.seal(), Ok(()));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn judged_writes_one_row_per_allow_or_deny_and_none_for_review() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = fs::canonicalize(root.path())?;
        let state = writable(&dir).await?;
        let (_, digest) = policy()?;
        let decisions = Decisions::new(
            run()?,
            Activity::Implement,
            digest,
            state,
            dir.join(REFUSAL_FILE),
        );
        let mut leaking = request("git.write")?;
        leaking.target_class = "https://example.org/a".to_owned();
        let _ = decisions.judged(&leaking, git_write_refused()).await;
        let _ = decisions
            .judged(
                &request("repeat.denied")?,
                Judgement::Review {
                    rule_id: "repeat.denied".to_owned(),
                },
            )
            .await;
        let _ = decisions
            .judged(
                &request("hub.read_tool")?,
                Judgement::Allow {
                    rule_id: "hub.read_tool".to_owned(),
                },
            )
            .await;
        let _ = decisions
            .judged(&request("host.example")?, git_write_refused())
            .await;

        let rows = rows(&dir)?;
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert_eq!(rows[0]["decision"], "deny");
        assert_eq!(rows[0]["rule_id"], "git.write");
        assert_eq!(rows[0]["class"], "git.write");
        assert_eq!(rows[0]["target_class"], "unknown");
        assert_eq!(rows[1]["decision"], "allow");
        assert_eq!(rows[1]["rule_id"], "hub.read_tool");
        assert_eq!(rows[1]["scope"], "once");
        assert_eq!(rows[2]["class"], "unknown", "the worker named a host");
        assert_eq!(
            fs::read_to_string(dir.join(REFUSAL_FILE))?.lines().count(),
            2
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn egress_refusal_for_review_has_the_tier_of_its_row() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = fs::canonicalize(root.path())?;
        let state = writable(&dir).await?;
        let (_, digest) = policy()?;
        let decisions = Decisions::new(
            run()?,
            Activity::Research,
            digest,
            state,
            dir.join(REFUSAL_FILE),
        );
        let written = decisions
            .egress(&EgressDecision {
                host: "example.org".to_owned(),
                port: Some(443),
                target_class: Some(HostClass::Open(EgressClass::Web)),
                verdict: Verdict::Deny(eawf_jail::refusal::Refusal::new(
                    RuleId::EgressReviewDomain,
                    "the research quota is spent",
                )?),
                reviewed_by: None,
            })
            .await;
        assert_eq!(written, Ok(()));

        let rows = rows(&dir)?;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["rule_id"], "egress.review_domain");
        assert_eq!(rows[0]["decided_by"], "rule");
        assert_eq!(rows[0]["tier"], 1);
        let refusal: Value = serde_json::from_str(&fs::read_to_string(dir.join(REFUSAL_FILE))?)?;
        assert_eq!(refusal["rule_id"], "egress.review_domain");
        assert_eq!(refusal["tier"], rows[0]["tier"]);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unwritten_refusal_blocks_seal() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = fs::canonicalize(root.path())?;
        let state = Arc::new(RepoState::read_only(
            "ABC".parse()?,
            repo_at(&dir),
            Index::default(),
        ));
        let (_, digest) = policy()?;
        let decisions = Decisions::new(
            run()?,
            Activity::Implement,
            digest,
            state,
            dir.join(REFUSAL_FILE),
        );
        let _ = decisions
            .judged(
                &request("hub.read_tool")?,
                Judgement::Allow {
                    rule_id: "hub.read_tool".to_owned(),
                },
            )
            .await;
        assert_eq!(
            decisions.seal(),
            Ok(()),
            "an unwritten allow does not block"
        );

        let _ = decisions
            .judged(&request("git.write")?, git_write_refused())
            .await;
        let _ = decisions
            .judged(&request("git.write")?, git_write_refused())
            .await;
        assert_eq!(decisions.seal(), Err(Unrecorded { count: 2 }));
        assert_eq!(
            fs::read_to_string(dir.join(REFUSAL_FILE))?.lines().count(),
            3,
            "the agent still reads each refusal, the allow's among them"
        );
        Ok(())
    }

    /// The record of a Run whose store refuses every write, in `dir`.
    fn unwritable(dir: &Path) -> Result<Decisions, Box<dyn Error>> {
        let state = Arc::new(RepoState::read_only(
            "ABC".parse()?,
            repo_at(dir),
            Index::default(),
        ));
        let (_, digest) = policy()?;
        Ok(Decisions::new(
            run()?,
            Activity::Implement,
            digest,
            state,
            dir.join(REFUSAL_FILE),
        ))
    }

    /// The refusals in the refusal file of `dir`.
    fn refusals(dir: &Path) -> Result<Vec<Refusal>, Box<dyn Error>> {
        Ok(fs::read_to_string(dir.join(REFUSAL_FILE))?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unwritten_allow_by_rule_or_reviewer_becomes_a_refusal() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = fs::canonicalize(root.path())?;
        let decisions = unwritable(&dir)?;
        let allow = Judgement::Allow {
            rule_id: "fs.read_path".to_owned(),
        };
        let request = request("fs.read_path")?;

        let ruled = decisions.judged(&request, allow.clone()).await;
        let reviewed = decisions
            .reviewed(
                &request,
                allow,
                &"RUN-00000002".parse()?,
                Some(GrantScope::Run),
            )
            .await;

        for answer in [&ruled, &reviewed] {
            let Judgement::Deny { refusal } = answer else {
                return Err(format!("{answer:?}").into());
            };
            assert_eq!(refusal.rule_id, "fs.read_path");
            assert_eq!(refusal.tier, RefusalTier::Rule, "no reviewer refused it");
            assert!(refusal.reason.contains("could not be recorded"));
            assert!(!refusal.remedy.is_empty());
        }
        let told: Vec<Judgement> = refusals(&dir)?
            .into_iter()
            .map(|refusal| Judgement::Deny { refusal })
            .collect();
        assert_eq!(told, [ruled, reviewed], "the agent reads each refusal");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unwritten_allow_leaves_a_recorded_allow_and_every_refusal_as_they_were() -> TestResult
    {
        let root = tempfile::tempdir()?;
        let dir = fs::canonicalize(root.path())?;
        let (_, digest) = policy()?;
        let decisions = Decisions::new(
            run()?,
            Activity::Implement,
            digest,
            writable(&dir).await?,
            dir.join(REFUSAL_FILE),
        );
        let allow = Judgement::Allow {
            rule_id: "hub.read_tool".to_owned(),
        };
        let answer = decisions
            .judged(&request("hub.read_tool")?, allow.clone())
            .await;
        assert_eq!(answer, allow);
        assert_eq!(rows(&dir)?.len(), 1, "the row stands before the answer");

        let answer = unwritable(&dir)?
            .judged(&request("git.write")?, git_write_refused())
            .await;
        assert_eq!(answer, git_write_refused());
        Ok(())
    }

    /// Every jail's proxy decides through this record: a worker's, a
    /// reviewer's and a gate's, by their own rules.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unwritten_allow_of_a_proxy_opens_no_connection_for_any_jail() -> TestResult {
        let binding = RunBinding::Task("ABC-0001".parse::<TaskKey>()?);
        let of = |activity| {
            let policy = JailPolicy::compile(Profile::Standard, activity, &binding);
            EgressRules::new(&policy, Provider::Claude, None)
        };
        for (name, rules, host) in [
            ("worker", of(JailActivity::Implement), "api.anthropic.com"),
            ("reviewer", of(JailActivity::Review), "api.anthropic.com"),
            (
                "gate",
                EgressRules::gate(Profile::Standard, None),
                "index.crates.io",
            ),
        ] {
            let root = tempfile::tempdir()?;
            let dir = fs::canonicalize(root.path())?;
            let decisions = Arc::new(unwritable(&dir)?);
            let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            upstream.set_nonblocking(true)?;
            let handle = Proxy::bind(&dir.join("proxy.sock"))?.serve(RunEgress {
                rules,
                grants: Arc::new(NoGrants),
                quota: Arc::default(),
                sink: decisions.clone(),
                review: None,
                dial: Dial::Fixed(upstream.local_addr()?),
            })?;
            let endpoint = handle.endpoint().clone();
            let reply = tokio::task::spawn_blocking(move || -> std::io::Result<String> {
                let mut client = endpoint.connect()?;
                write!(client, "CONNECT {host}:443 HTTP/1.1\r\n\r\n")?;
                client.shutdown(std::net::Shutdown::Write)?;
                // A tunnel opened by mistake stays open: what came before the
                // time is up is the reply.
                client.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
                let mut reply = Vec::new();
                let _ = client.read_to_end(&mut reply);
                Ok(String::from_utf8_lossy(&reply).into_owned())
            })
            .await??;
            handle.stop();

            let header = format!("\r\nX-Eawf-Denial: egress.allow_list host={host}\r\n");
            assert!(reply.starts_with("HTTP/1.1 403 "), "{name}: {reply}");
            assert!(reply.contains(&header), "{name}: {reply}");
            assert!(
                matches!(upstream.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
                "{name}: the proxy connected"
            );
            let told = refusals(&dir)?;
            assert_eq!(told.len(), 1, "{name}: {told:?}");
            assert_eq!(told[0].rule_id, "egress.allow_list", "{name}");
            assert!(told[0].reason.contains("could not be recorded"), "{name}");
        }
        Ok(())
    }

    /// What a worker may leave where its refusal file goes, so that a line
    /// of the hub would land in `target`.
    #[cfg(unix)]
    type Plant = fn(target: &Path, file: &Path) -> std::io::Result<()>;

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refusal_is_not_written_through_a_planted_file() -> TestResult {
        let symlink: Plant = |target, file| std::os::unix::fs::symlink(target, file);
        let dangling: Plant =
            |target, file| std::os::unix::fs::symlink(target.with_extension("new"), file);
        let hard_link: Plant = |target, file| fs::hard_link(target, file);
        let folder: Plant = |_, file| fs::create_dir(file);
        for (plant, name) in [
            (symlink, "symlink"),
            (dangling, "dangling symlink"),
            (hard_link, "hard link"),
            (folder, "folder"),
        ] {
            let root = tempfile::tempdir()?;
            let dir = fs::canonicalize(root.path())?;
            let state = writable(&dir).await?;
            let tmp = dir.join("tmp");
            fs::create_dir(&tmp)?;
            let target = dir.join("target");
            fs::write(&target, "kept\n")?;
            plant(&target, &tmp.join(REFUSAL_FILE))?;
            let (_, digest) = policy()?;
            let decisions = Decisions::new(
                run()?,
                Activity::Implement,
                digest,
                state,
                tmp.join(REFUSAL_FILE),
            );

            let _ = decisions
                .judged(&request("git.write")?, git_write_refused())
                .await;

            assert_eq!(fs::read_to_string(&target)?, "kept\n", "{name}");
            assert!(!target.with_extension("new").exists(), "{name}");
            assert_eq!(rows(&dir)?.len(), 1, "{name}: the refusal is recorded");
            assert_eq!(decisions.seal(), Ok(()), "{name}");
        }
        Ok(())
    }

    #[test]
    fn target_class_name_keeps_class_names_and_drops_hosts() {
        for kept in ["web", "git_local", "a", &"x".repeat(64)] {
            assert_eq!(target_class_name(kept), kept);
        }
        for dropped in [
            "example.org",
            "git.write",
            "/etc",
            "https://example.org",
            "",
        ] {
            assert_eq!(target_class_name(dropped), "unknown", "{dropped:?}");
        }
    }

    #[test]
    fn class_name_keeps_rule_table_classes_and_drops_hosts() {
        for kept in ["git.publish", "fs.outside_writable", "egress"] {
            assert_eq!(class_name(kept), kept);
        }
        for rule in RuleId::ALL {
            assert_eq!(class_name(rule.row().id), rule.row().id);
        }
        for dropped in [
            "",
            "host.example",
            "https://example.org",
            "/etc",
            "C:\\x",
            "../up",
            "web",
            "tool.unlisted",
            "git.writes",
            "GIT.WRITE",
            " git.write",
        ] {
            assert_eq!(class_name(dropped), "unknown", "{dropped:?}");
        }
    }
}
