//! Answering the permission requests `claude -p` sends over its stream.
//!
//! Under `--permission-prompt-tool stdio` the program writes a
//! `can_use_tool` control request before a tool call its own permission
//! check does not pass, then waits for the answer on its input. The call
//! is classed with the worker's table, as the Agent SDK worker classes
//! it: a tier 0 call is allowed at once, and any other is sent to the hub
//! as `guard.judge`, which records the decision, and answered with the
//! hub's judgement. A refusal reaches the agent as the typed refusal's
//! JSON. The answer is one line on the program's input, so no process
//! starts for a call.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use eawf_model::keys::RunKey;
use eawf_model::worker::{Denied, GuardJudge, HubAnswer, Judgement, Refusal, RefusalTier, Reply};
use eawf_store::error::StoreError;
use eawf_store::record::RequestStamp;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use crate::worker::guard::{self, Crossing, OUTSIDE_WRITE, READING_TOOLS, UNJUDGED};

/// How long a call waits for the hub's judgement before it is refused.
pub(crate) const JUDGE_WAIT: Duration = Duration::from_secs(30);

/// The subtype of a permission request.
pub(crate) const CAN_USE_TOOL: &str = "can_use_tool";

/// The rule a call the hub did not judge within [`JUDGE_WAIT`] is refused
/// under.
const JUDGE_TIMEOUT: &str = "eawf.guard.judge-timeout";

/// Tools that run unjudged whatever their input: they act inside the Run,
/// or, for reads and web searches, the jail and the egress proxy hold the
/// boundary themselves.
const INSIDE_TOOLS: [&str; 12] = [
    "Agent",
    "Task",
    "TodoWrite",
    "StructuredOutput",
    "ToolSearch",
    "Read",
    "Glob",
    "Grep",
    "LS",
    "NotebookRead",
    "WebFetch",
    "WebSearch",
];

/// The tool that carries the report of a Run back, which Claude Code adds
/// for a session with an output schema.
const REPORT_TOOL: &str = "StructuredOutput";

/// The prefix of the tools of the Run's own MCP server, which the hub
/// serves and judges itself.
const HUB_TOOLS: &str = "mcp__eawf__";

/// Tools that write the path their input names.
const WRITE_TOOLS: [&str; 4] = ["Edit", "MultiEdit", "Write", "NotebookEdit"];

/// Tools whose `command` input is a shell line.
const SHELL_TOOLS: [&str; 2] = ["Bash", "PowerShell"];

/// The body of a `can_use_tool` control request: the fields its answer
/// is built from.
#[derive(Debug, Deserialize)]
pub(crate) struct CanUseTool {
    tool_name: String,
    input: Map<String, Value>,
}

/// What the session does with one permission request.
#[derive(Debug, PartialEq)]
pub(crate) enum Asked {
    /// Write this control response to the program now.
    Answer(Value),
    /// Send this request to the hub; the program's request waits for the
    /// hub's judgement.
    Judge(GuardJudge),
}

/// A permission request waiting for the hub's judgement.
#[derive(Debug)]
struct Held {
    /// The program's id for the request.
    request_id: String,
    /// The call's input, which an allow hands back unchanged.
    input: Map<String, Value>,
    /// When the call is refused unjudged; none once the hub sent it to
    /// review, which has no limit.
    deadline: Option<Instant>,
}

/// The permission requests of one `claude -p` Run, and those that wait
/// for the hub, by the id of their judge request.
#[derive(Debug)]
pub(crate) struct Permissions {
    run: RunKey,
    cwd: PathBuf,
    /// The folders a write may name without asking the hub, normalised.
    writable: [PathBuf; 3],
    /// Whether the Run is a reviewer Run, whose agent only reads.
    reviewer: bool,
    next: u64,
    held: HashMap<u64, Held>,
}

impl Permissions {
    /// Starts the permission requests of the Run `run`, whose program
    /// works in `cwd` with the home `home` and the temporary folder `tmp`,
    /// each as the program sees it, and is a reviewer Run when `reviewer`.
    pub(crate) fn new(run: RunKey, cwd: PathBuf, home: &Path, tmp: &Path, reviewer: bool) -> Self {
        let writable = [guard::normal(&cwd), guard::normal(home), guard::normal(tmp)];
        Self {
            run,
            cwd,
            writable,
            reviewer,
            next: 0,
            held: HashMap::new(),
        }
    }

    /// Answers the permission request `request_id` asking for `asked`, or
    /// holds it from `now` for the hub's judgement.
    ///
    /// Returns the control response to write, or the judge request to
    /// send to the hub.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Encode`] when the digest of the call's input
    /// does not form.
    pub(crate) fn ask(
        &mut self,
        request_id: &str,
        asked: CanUseTool,
        now: Instant,
    ) -> Result<Asked, StoreError> {
        let Some(crossing) = self.classify(&asked.tool_name, &asked.input) else {
            return Ok(Asked::Answer(allow(request_id, asked.input)));
        };
        let input_digest =
            RequestStamp::new(CAN_USE_TOOL, "", &Value::Object(asked.input.clone()))?.digest;
        self.next += 1;
        self.held.insert(
            self.next,
            Held {
                request_id: request_id.to_owned(),
                input: asked.input,
                deadline: Some(now + JUDGE_WAIT),
            },
        );
        Ok(Asked::Judge(GuardJudge {
            id: self.next,
            run: self.run.clone(),
            tool: asked.tool_name,
            class: crossing.class.to_owned(),
            target_class: crossing.target_class.to_owned(),
            input_digest,
        }))
    }

    /// Takes the hub's answer `answer` to a judge request.
    ///
    /// Returns the control response to write: the call allowed on
    /// `allow`, refused with the typed refusal on `deny`. `review` returns
    /// none and keeps the request waiting, with no limit, for the
    /// reviewer's decision under the same id; so does an answer to no
    /// held request, or one that is no judgement.
    pub(crate) fn judgement(&mut self, answer: HubAnswer) -> Option<Value> {
        let Reply::Judgement(judgement) = answer.reply else {
            return None;
        };
        match judgement {
            Judgement::Allow { .. } => {
                let held = self.held.remove(&answer.answer)?;
                Some(allow(&held.request_id, held.input))
            }
            Judgement::Deny { refusal } => {
                let held = self.held.remove(&answer.answer)?;
                Some(deny(&held.request_id, &refusal))
            }
            Judgement::Review { .. } => {
                if let Some(held) = self.held.get_mut(&answer.answer) {
                    held.deadline = None;
                }
                None
            }
        }
    }

    /// Returns when the next held request runs out of time, if one waits
    /// on a clock.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.held.values().filter_map(|held| held.deadline).min()
    }

    /// Refuses every held request whose time ran out by `now` under
    /// `eawf.guard.judge-timeout`; a later answer from the hub to one of
    /// them is dropped.
    ///
    /// Returns the control responses to write, in the order the requests
    /// came.
    pub(crate) fn expire(&mut self, now: Instant) -> Vec<Value> {
        let mut expired: Vec<u64> = self
            .held
            .iter()
            .filter(|(_, held)| held.deadline.is_some_and(|deadline| deadline <= now))
            .map(|(id, _)| *id)
            .collect();
        expired.sort_unstable();
        expired
            .into_iter()
            .filter_map(|id| self.held.remove(&id))
            .map(|held| deny(&held.request_id, &judge_timeout()))
            .collect()
    }

    /// Classes one tool call with the worker's table.
    ///
    /// Returns the crossing, or none for a tier 0 call. A write tool
    /// crosses when its path, resolved against the working folder, lies
    /// outside the workspace, the home and the temporary folder; a shell
    /// tool when its line does; a tool the table does not know, or one a
    /// reviewer Run was not given, is sent as `guard.unjudged`, which the hub
    /// refuses.
    fn classify(&self, tool: &str, input: &Map<String, Value>) -> Option<Crossing> {
        if self.reviewer && tool != REPORT_TOOL && !READING_TOOLS.contains(&tool) {
            return Some(UNJUDGED);
        }
        if INSIDE_TOOLS.contains(&tool) || tool.starts_with(HUB_TOOLS) {
            return None;
        }
        if WRITE_TOOLS.contains(&tool) {
            let named = input
                .get("file_path")
                .or_else(|| input.get("notebook_path"))
                .and_then(Value::as_str);
            let target =
                guard::normal(&named.map_or_else(|| self.cwd.clone(), |path| self.cwd.join(path)));
            let inside = self.writable.iter().any(|root| target.starts_with(root));
            return (!inside).then_some(OUTSIDE_WRITE);
        }
        if SHELL_TOOLS.contains(&tool) {
            return input
                .get("command")
                .and_then(Value::as_str)
                .and_then(guard::classify_shell);
        }
        Some(UNJUDGED)
    }
}

/// The refusal of a call the hub did not judge within [`JUDGE_WAIT`].
fn judge_timeout() -> Refusal {
    Refusal {
        denied: Denied,
        rule_id: JUDGE_TIMEOUT.to_owned(),
        tier: RefusalTier::Rule,
        reason: "the hub gave no judgement on this call within 30 seconds, so the call is refused"
            .to_owned(),
        remedy: "the hub did not answer; retry the call once, then report".to_owned(),
    }
}

/// The control response that allows the call `request_id` with its input
/// `input` unchanged.
fn allow(request_id: &str, input: Map<String, Value>) -> Value {
    success(
        request_id,
        &json!({"behavior": "allow", "updatedInput": input}),
    )
}

/// The control response that refuses the call `request_id`; the agent
/// reads `refusal` as JSON in its tool result.
fn deny(request_id: &str, refusal: &Refusal) -> Value {
    success(
        request_id,
        &json!({"behavior": "deny", "message": json!(refusal).to_string()}),
    )
}

/// The control response answering `request_id` with `response`.
fn success(request_id: &str, response: &Value) -> Value {
    json!({
        "type": "control_response",
        "response": {"subtype": "success", "request_id": request_id, "response": response},
    })
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use std::error::Error;
    use std::path::Path;
    use std::time::Duration;

    use eawf_jail::policy::Profile;
    use eawf_model::worker::{
        AuthSource, GuardJudge, HubAnswer, HubToWorker, Judgement, Refusal, Reply, WorkerToHub,
    };
    use serde_json::{Map, Value, json};
    use tokio::io::{
        AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream, Lines, ReadHalf,
        WriteHalf,
    };
    use tokio::task::JoinHandle;

    use super::{OUTSIDE_WRITE, Permissions, UNJUDGED};
    use crate::jail::{judge, review};
    use crate::worker::cli::adapter::{CliRun, SessionError, drive};
    use crate::worker::guard::Crossing;

    #[cfg(target_os = "linux")]
    type TestResult = Result<(), Box<dyn Error>>;

    const BUFFER: usize = 1 << 20;
    const RUN: &str = "RUN-00000009";
    const CWD: &str = "/jail/worktree";
    const HOME: &str = "/jail/home";
    const TMP: &str = "/jail/tmp";

    fn run() -> CliRun {
        CliRun {
            login: AuthSource::Subscription,
            effort: "high".to_owned(),
            prompt: "Work on Task DEMO-0001.".to_owned(),
            // No test of a pure stream cancels, so no process is signalled.
            pid: u32::MAX,
            jailed: false,
            run: RUN.parse().unwrap(),
            reviewer: false,
            cwd: CWD.into(),
            home: HOME.into(),
            tmp: TMP.into(),
        }
    }

    /// The recorded transcript of one allowed `can_use_tool` call.
    fn transcript() -> Vec<Value> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/claude-p/can-use-tool.jsonl");
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The recorded `can_use_tool` request, asking under `request_id` for
    /// the tool `tool` with `input`.
    fn asking(request_id: &str, tool: &str, input: Value) -> Value {
        let mut request = transcript()
            .into_iter()
            .find(|line| line["type"] == "control_request")
            .unwrap();
        request["request_id"] = json!(request_id);
        request["request"]["tool_name"] = json!(tool);
        request["request"]["input"] = input;
        request
    }

    fn bash(command: &str) -> Value {
        json!({"command": command, "description": "Run it"})
    }

    /// One session between the test, playing the program on one side and
    /// the supervisor on the other.
    struct Harness {
        /// The lines the session writes to the program's input.
        input: Lines<BufReader<ReadHalf<DuplexStream>>>,
        output: WriteHalf<DuplexStream>,
        hub_read: Lines<BufReader<ReadHalf<DuplexStream>>>,
        hub_write: WriteHalf<DuplexStream>,
        session: JoinHandle<Result<(), SessionError>>,
    }

    impl Harness {
        /// Starts the session and writes the recorded opening, which
        /// gives the hello.
        async fn start() -> Self {
            let (claude, program) = tokio::io::duplex(BUFFER);
            let (claude_out, claude_in) = tokio::io::split(claude);
            let (hub, session_side) = tokio::io::duplex(BUFFER);
            let run = run();
            let session =
                tokio::spawn(async move { drive(&run, claude_out, claude_in, session_side).await });
            let (input, output) = tokio::io::split(program);
            let (hub_read, hub_write) = tokio::io::split(hub);
            let mut harness = Self {
                input: BufReader::new(input).lines(),
                output,
                hub_read: BufReader::new(hub_read).lines(),
                hub_write,
                session,
            };
            let packet = harness.next_input().await.unwrap();
            assert_eq!(packet["type"], "user", "the Task packet comes first");
            harness.emit(&transcript()[..2]).await;
            harness
        }

        /// The next line the session wrote to the program; `None` once the
        /// input is closed.
        async fn next_input(&mut self) -> Option<Value> {
            let line = self.input.next_line().await.unwrap()?;
            Some(serde_json::from_str(&line).unwrap())
        }

        async fn emit(&mut self, lines: &[Value]) {
            for line in lines {
                self.output
                    .write_all(format!("{line}\n").as_bytes())
                    .await
                    .unwrap();
            }
        }

        /// The next judge request the session sent to the hub, past the
        /// hello and the events.
        async fn next_judge(&mut self) -> GuardJudge {
            loop {
                let line = self.hub_read.next_line().await.unwrap().unwrap();
                match WorkerToHub::parse(&line).unwrap() {
                    WorkerToHub::GuardJudge(request) => return request,
                    WorkerToHub::Hello(_)
                    | WorkerToHub::Event(_)
                    | WorkerToHub::ToolCall(_)
                    | WorkerToHub::Report(_) => {}
                }
            }
        }

        /// Answers the judge request `id` with `judgement`, as the hub.
        async fn answer(&mut self, id: u64, judgement: Judgement) {
            let line = serde_json::to_string(&HubToWorker::Answer(HubAnswer {
                answer: id,
                reply: Reply::Judgement(judgement),
            }))
            .unwrap();
            self.hub_write
                .write_all(format!("{line}\n").as_bytes())
                .await
                .unwrap();
        }

        /// Ends the program's output and returns the session's result and
        /// every judge request it sent that was not read yet.
        async fn end(mut self) -> (Result<(), SessionError>, Vec<GuardJudge>) {
            self.output.shutdown().await.unwrap();
            let result = self.session.await.unwrap();
            let mut judged = Vec::new();
            while let Ok(Some(line)) = self.hub_read.next_line().await {
                if let Ok(WorkerToHub::GuardJudge(request)) = WorkerToHub::parse(&line) {
                    judged.push(request);
                }
            }
            (result, judged)
        }
    }

    /// The hub's own answers under the default profile, as its judge arm
    /// sends them: the rule's judgement, then the decision of a review.
    fn policy(request: &GuardJudge) -> Vec<Judgement> {
        let answer = judge::answer(request, Profile::Standard);
        let mut judgements = vec![answer.judgement()];
        if let judge::Answer::Review { rule, tier } = answer {
            judgements.push(review::unavailable(request, rule, tier));
        }
        judgements
    }

    /// The control response `request_id` gets with `response`.
    fn answered(request_id: &str, response: &Value) -> Value {
        json!({
            "type": "control_response",
            "response": {"subtype": "success", "request_id": request_id, "response": response},
        })
    }

    /// The refusal a deny answer carries in its message.
    fn refusal(answer: &Value) -> Refusal {
        let response = &answer["response"]["response"];
        assert_eq!(response["behavior"], "deny", "{answer}");
        serde_json::from_str(response["message"].as_str().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn three_calls_in_one_turn_are_judged_by_the_hub_and_get_three_answers() {
        let calls = [
            (
                "call-1",
                "Bash",
                bash("git push origin main"),
                "git.publish",
                "git_remote",
            ),
            (
                "call-2",
                "Bash",
                bash("sudo apt install demo"),
                "proc.privilege",
                "system",
            ),
            (
                "call-3",
                "Write",
                json!({"file_path": "/etc/demo.conf", "content": "x"}),
                "fs.outside_writable",
                "outside",
            ),
        ];
        let mut harness = Harness::start().await;
        let asked: Vec<Value> = calls
            .iter()
            .map(|(id, tool, input, _, _)| asking(id, tool, input.clone()))
            .collect();
        harness.emit(&asked).await;
        let mut judged = Vec::new();
        for _ in &calls {
            judged.push(harness.next_judge().await);
        }
        for request in &judged {
            for judgement in policy(request) {
                harness.answer(request.id, judgement).await;
            }
        }
        let mut answers = Vec::new();
        for _ in &calls {
            answers.push(harness.next_input().await.unwrap());
        }
        for (at, (id, tool, _, class, target)) in calls.iter().enumerate() {
            let request = &judged[at];
            assert_eq!(request.id, u64::try_from(at + 1).unwrap());
            assert_eq!(request.run.as_str(), RUN);
            assert_eq!(request.tool, *tool);
            assert_eq!(
                (request.class.as_str(), request.target_class.as_str()),
                (*class, *target)
            );
            assert!(request.input_digest.as_str().starts_with("sha256:"));
            assert_eq!(answers[at]["response"]["request_id"], *id, "{answers:?}");
            let Some(Judgement::Deny { refusal: expected }) = policy(request).pop() else {
                unreachable!("{class} is refused under the default profile")
            };
            assert_eq!(refusal(&answers[at]), expected, "{id}");
        }
        let (result, more) = harness.end().await;
        result.unwrap();
        assert!(more.is_empty(), "one judge request per call: {more:?}");
    }

    #[tokio::test]
    async fn tier_zero_calls_are_allowed_at_once_and_a_hub_allow_hands_back_the_input() {
        let mut harness = Harness::start().await;
        let inside = [
            ("in-1", "Bash", bash("touch permission-probe.txt")),
            (
                "in-2",
                "Write",
                json!({"file_path": "src/lib.rs", "content": "x"}),
            ),
            (
                "in-3",
                "Edit",
                json!({"file_path": "/jail/home/.cache/notes", "old_string": "a", "new_string": "b"}),
            ),
            (
                "in-4",
                "Write",
                json!({"file_path": "/jail/tmp/scratch.txt", "content": "x"}),
            ),
            ("in-5", "Read", json!({"file_path": "/etc/hosts"})),
            ("in-6", "mcp__eawf__task_show", json!({})),
        ];
        for (id, tool, input) in &inside {
            harness.emit(&[asking(id, tool, input.clone())]).await;
            assert_eq!(
                harness.next_input().await.unwrap(),
                answered(id, &json!({"behavior": "allow", "updatedInput": input})),
                "{tool}"
            );
        }
        let input = bash("git commit -m done");
        harness
            .emit(&[asking("out-1", "Bash", input.clone())])
            .await;
        let request = harness.next_judge().await;
        assert_eq!((request.id, request.class.as_str()), (1, "git.write"));
        harness
            .answer(
                1,
                Judgement::Allow {
                    rule_id: "test.allow".to_owned(),
                },
            )
            .await;
        assert_eq!(
            harness.next_input().await.unwrap(),
            answered(
                "out-1",
                &json!({"behavior": "allow", "updatedInput": input})
            )
        );
        let (result, more) = harness.end().await;
        result.unwrap();
        assert!(
            more.is_empty(),
            "tier 0 calls ask the hub nothing: {more:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_unanswered_request_is_denied_with_judge_timeout_after_thirty_seconds() {
        let mut harness = Harness::start().await;
        harness
            .emit(&[asking("late-1", "Bash", bash("git push"))])
            .await;
        let request = harness.next_judge().await;
        let early = tokio::time::timeout(Duration::from_secs(29), harness.next_input()).await;
        assert!(early.is_err(), "no answer before the wait ends: {early:?}");
        let answer = tokio::time::timeout(Duration::from_secs(2), harness.next_input())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(answer["response"]["request_id"], "late-1");
        let refused = refusal(&answer);
        assert_eq!(refused.rule_id, "eawf.guard.judge-timeout");
        assert!(!refused.reason.is_empty() && !refused.remedy.is_empty());

        harness
            .answer(
                request.id,
                Judgement::Allow {
                    rule_id: "test.allow".to_owned(),
                },
            )
            .await;
        let dropped = tokio::time::timeout(Duration::from_secs(60), harness.next_input()).await;
        assert!(dropped.is_err(), "a late judgement is dropped: {dropped:?}");
        harness.end().await.0.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn review_stops_the_clock_until_the_reviewer_decides() {
        let mut harness = Harness::start().await;
        harness
            .emit(&[asking("rev-1", "Bash", bash("git push"))])
            .await;
        let request = harness.next_judge().await;
        harness
            .answer(
                request.id,
                Judgement::Review {
                    rule_id: "fs.config_write".to_owned(),
                },
            )
            .await;
        let waiting = tokio::time::timeout(Duration::from_secs(120), harness.next_input()).await;
        assert!(waiting.is_err(), "review has no time limit: {waiting:?}");
        let decided = review::unavailable(
            &request,
            eawf_hook::rules::RuleId::FsConfigWrite,
            eawf_hook::rules::Tier::Reviewer,
        );
        harness.answer(request.id, decided.clone()).await;
        let answer = harness.next_input().await.unwrap();
        let Judgement::Deny { refusal: expected } = decided else {
            unreachable!("a review refuses until a reviewer Run exists")
        };
        assert_eq!(answer["response"]["request_id"], "rev-1");
        assert_eq!(refusal(&answer), expected);
        harness.end().await.0.unwrap();
    }

    #[tokio::test]
    async fn a_permission_request_without_its_tool_ends_the_session_with_a_protocol_error() {
        let mut harness = Harness::start().await;
        let mut asked = asking("bad-1", "Bash", bash("ls"));
        asked["request"]
            .as_object_mut()
            .unwrap()
            .remove("tool_name");
        harness.emit(&[asked]).await;
        let (result, judged) = harness.end().await;
        assert!(
            matches!(result, Err(SessionError::Protocol(_))),
            "{result:?}"
        );
        assert!(judged.is_empty());
    }

    fn classify(tool: &str, input: Value) -> Option<Crossing> {
        classify_in(false, tool, input)
    }

    /// Classes a call of a reviewer Run when `reviewer`, else of a worker's.
    fn classify_in(reviewer: bool, tool: &str, input: Value) -> Option<Crossing> {
        let Value::Object(input) = input else {
            unreachable!("a tool input is an object")
        };
        Permissions::new(
            RUN.parse().unwrap(),
            CWD.into(),
            Path::new(HOME),
            Path::new(TMP),
            reviewer,
        )
        .classify(tool, &input)
    }

    #[test]
    fn classify_keeps_inside_tools_and_writes_in_the_writable_folders_at_tier_zero() {
        for (tool, input) in [
            ("Read", json!({"file_path": "/etc/shadow"})),
            ("Glob", json!({"pattern": "**"})),
            ("WebSearch", json!({"query": "rust"})),
            ("mcp__eawf__task_show", json!({})),
            ("Write", json!({"file_path": "src/main.rs"})),
            ("Write", json!({"file_path": "/jail/worktree"})),
            ("Write", json!({"file_path": "./a/../b.txt"})),
            ("Write", json!({})),
            ("Edit", json!({"file_path": "/jail/home/.config/x"})),
            (
                "NotebookEdit",
                json!({"notebook_path": "/jail/tmp/n.ipynb"}),
            ),
            ("Bash", json!({"command": "cargo test -p demo"})),
            ("Bash", json!({})),
        ] {
            assert_eq!(classify(tool, input.clone()), None, "{tool} {input}");
        }
    }

    #[test]
    fn reviewer_tools_not_given_to_it_go_to_the_hub_from_claude_p() {
        let input = json!({"command": "ls", "file_path": "src/main.rs"});
        for tool in ["Glob", "Grep", "Read", "StructuredOutput"] {
            assert_eq!(classify_in(true, tool, input.clone()), None, "{tool}");
        }
        for tool in [
            "Bash",
            "PowerShell",
            "Edit",
            "Write",
            "NotebookEdit",
            "Task",
            "WebFetch",
            "WebSearch",
            "mcp__eawf__egress_request",
        ] {
            let crossing = classify_in(true, tool, input.clone());
            assert_eq!(crossing, Some(UNJUDGED), "{tool}");
        }
    }

    #[test]
    fn classify_sends_outside_writes_shell_crossings_and_unknown_tools_to_the_hub() {
        let mut input = Map::new();
        input.insert("command".to_owned(), json!("docker run demo"));
        for (tool, input, crossing) in [
            (
                "Write",
                json!({"file_path": "../elsewhere/x"}),
                OUTSIDE_WRITE,
            ),
            (
                "Write",
                json!({"file_path": "/jail/worktree-2/x"}),
                OUTSIDE_WRITE,
            ),
            (
                "MultiEdit",
                json!({"file_path": "src/../../x"}),
                OUTSIDE_WRITE,
            ),
            (
                "NotebookEdit",
                json!({"notebook_path": "/jail/homes/n.ipynb"}),
                OUTSIDE_WRITE,
            ),
            (
                "PowerShell",
                Value::Object(input),
                Crossing {
                    class: "proc.container",
                    target_class: "system",
                },
            ),
            (
                "Bash",
                bash("git commit --no-verify -m x"),
                Crossing {
                    class: "guard.hook_bypass",
                    target_class: "git_local",
                },
            ),
            ("Monitor", json!({"command": "ls"}), UNJUDGED),
            ("mcp__other__tool", json!({}), UNJUDGED),
            ("", json!({}), UNJUDGED),
        ] {
            assert_eq!(
                classify(tool, input.clone()),
                Some(crossing),
                "{tool} {input}"
            );
        }
    }

    // The fake claude writes three permission requests in one turn and
    // reads their answers from its input before it ends the turn.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cli_run_records_one_decision_per_crossing_call_under_the_supervisor() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        use crate::worker::supervise::Launcher;
        use crate::worker::supervise::tests::{Fixture, SUBSCRIPTION};

        let root = tempfile::tempdir()?;
        let bin = std::fs::canonicalize(root.path())?.join("bin");
        std::fs::create_dir_all(&bin)?;
        let claude = bin.join("claude");
        std::fs::write(
            &claude,
            "#!/bin/sh\n\
             [ \"$1 $2\" = \"auth status\" ] && { echo '{\"authMethod\":\"claude.ai\"}'; exit 0; }\n\
             here=$(dirname \"$0\")\n\
             IFS= read -r prompt\n\
             cat \"$here/opening.jsonl\"\n\
             for n in 1 2 3; do IFS= read -r answer; printf '%s\\n' \"$answer\" >> \"$here/answers.jsonl\"; done\n\
             cat \"$here/closing.jsonl\"\n\
             cat > /dev/null\n",
        )?;
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755))?;
        let lines = transcript();
        let calls = [
            (
                "call-1",
                "Bash",
                bash("git push origin main"),
                "git.publish",
            ),
            ("call-2", "Bash", bash("sudo true"), "proc.privilege"),
            (
                "call-3",
                "Write",
                json!({"file_path": "/etc/demo.conf"}),
                "fs.outside_writable",
            ),
        ];
        let jsonl =
            |lines: &[Value]| -> String { lines.iter().map(|line| format!("{line}\n")).collect() };
        let mut opening = lines[..2].to_vec();
        opening.extend(
            calls
                .iter()
                .map(|(id, tool, input, _)| asking(id, tool, input.clone())),
        );
        std::fs::write(bin.join("opening.jsonl"), jsonl(&opening))?;
        std::fs::write(bin.join("closing.jsonl"), jsonl(&lines[3..]))?;
        let env = [(
            std::ffi::OsString::from("PATH"),
            bin.clone().into_os_string(),
        )]
        .into_iter()
        .collect();
        let layer = format!("{SUBSCRIPTION}[providers.claude]\ndriver = \"cli\"\n");
        let fixture = Fixture::with(Launcher::Drivers, &layer, |workers| workers.env = env).await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;
        assert!(ended["status"].is_string(), "{ended}");
        assert_eq!(
            fixture.of("run.launch", &run)?.len(),
            1,
            "one program for the Run"
        );
        let rows = fixture.of("sandbox_decision", &run)?;
        let decided: Vec<(&Value, &Value)> = rows
            .iter()
            .map(|row| (&row["decision"], &row["rule_id"]))
            .collect();
        let expected: Vec<(Value, Value)> = calls
            .iter()
            .map(|(_, _, _, class)| (json!("deny"), json!(class)))
            .collect();
        assert_eq!(
            decided,
            expected.iter().map(|(a, b)| (a, b)).collect::<Vec<_>>()
        );
        let answers: Vec<Value> = std::fs::read_to_string(bin.join("answers.jsonl"))?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert_eq!(answers.len(), 3, "{answers:?}");
        for (answer, (id, _, _, class)) in answers.iter().zip(&calls) {
            assert_eq!(answer["response"]["request_id"], *id);
            assert_eq!(
                refusal(answer).rule_id,
                *class,
                "the agent reads the typed refusal"
            );
        }
        Ok(())
    }
}
