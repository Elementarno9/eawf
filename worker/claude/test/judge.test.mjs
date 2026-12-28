// Runs the bundled worker between a stub hub, the test, and a fake
// `claude` that sends the SDK the control requests a script names, so
// these tests need `npm run build` first. The timeout tests import the
// guard module itself, bundled here, to run it on a paused clock.
//
// The fake replays `c4-json-schema.jsonl` of the claude -p fixtures around
// its script: the lines up to the first model reply, the script, then the
// rest, whose structured output is swapped for an AgentReport. An
// interrupted turn ends with the result line of `interrupt.jsonl`.
//
// CLAUDE_P_FIXTURES names the fixture folder when the package is not run
// from its checkout; WORKER_CLAUDE_LINES names a file the canUseTool and
// steer tests write the worker's standard output to, for a caller to parse.

import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { appendFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { mock, test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

import { build } from "esbuild-wasm";

const BUNDLE = fileURLToPath(new URL("../dist/worker-claude.mjs", import.meta.url));
const PACKAGE = fileURLToPath(new URL("..", import.meta.url));
const FIXTURES =
  process.env.CLAUDE_P_FIXTURES ??
  fileURLToPath(new URL("../../../crates/eawf-hub/tests/fixtures/claude-p/", import.meta.url));

const RUN = "RUN-00000042";

// A worker that never answers fails its test instead of hanging the run.
const E2E_TIMEOUT_MS = 20_000;

// Answers initialize, then plays the script once the first user message
// arrives. Each step either sends the SDK a control request and logs its
// answer, or waits for a user message or an interrupt and logs it; a step
// may then write `then`, lines of its own. Every line read is logged; one
// a step waits for may arrive before the step.
const FAKE_CLAUDE = `
import { appendFileSync, readFileSync } from "node:fs";
import { createInterface } from "node:readline";
const log = (record) => appendFileSync(process.env.FAKE_CLAUDE_LOG, JSON.stringify(record) + "\\n");
const send = (message) => process.stdout.write(JSON.stringify(message) + "\\n");
const script = JSON.parse(readFileSync(process.env.FAKE_CLAUDE_SCRIPT, "utf8"));
const inbox = [];
const waiting = [];
let hookId;
let started = false;
function expect(match) {
  const at = inbox.findIndex(match);
  if (at >= 0) {
    return Promise.resolve(inbox.splice(at, 1)[0]);
  }
  return new Promise((resolve) => waiting.push({ match, resolve }));
}
async function play() {
  script.prefix.forEach(send);
  for (const [index, step] of script.steps.entries()) {
    if (step.ask !== undefined) {
      const request_id = "fake-" + index;
      const request = step.ask.subtype === "hook_callback" ? { ...step.ask, callback_id: hookId } : step.ask;
      const answer = expect((m) => m.type === "control_response" && m.response.request_id === request_id);
      send({ type: "control_request", request_id, request });
      log({ step: index, answer: (await answer).response });
    } else if (step.wait === "interrupt") {
      const request = await expect((m) => m.type === "control_request" && m.request.subtype === "interrupt");
      send({ type: "control_response", response: { subtype: "success", request_id: request.request_id, response: { still_queued: [] } } });
      log({ step: index, interrupt: request.request_id });
    } else {
      log({ step: index, user: (await expect((m) => m.type === "user")).message });
    }
    (step.then ?? []).forEach(send);
  }
  script.rest.forEach(send);
}
for await (const line of createInterface({ input: process.stdin })) {
  const message = JSON.parse(line);
  log({ stdin: message });
  const waiter = waiting.findIndex((w) => w.match(message));
  if (waiter >= 0) {
    waiting.splice(waiter, 1)[0].resolve(message);
  } else if (message.type === "control_request" && message.request.subtype === "initialize") {
    hookId = message.request.hooks?.PreToolUse?.[0]?.hookCallbackIds?.[0];
    const response = {
      account: { subscriptionType: "<plan>", apiProvider: "firstParty" },
      claude_code_version: "2.1.355",
      settings_applied: true,
      pid: process.pid,
    };
    send({ type: "control_response", response: { subtype: "success", request_id: message.request_id, response } });
  } else if (message.type === "user" && !started) {
    started = true;
    play();
  } else {
    inbox.push(message);
  }
}
`;

const REPORT = {
  verdict: "pass",
  criteria: [{ id: "c1", outcome: "met", evidence_refs: ["just test exited 0"] }],
  changed_paths: ["src/lib.rs"],
  artifacts: [],
  followups: [],
  summary: "Implemented the change.",
};

function fixture(name) {
  return readFileSync(join(FIXTURES, name), "utf8")
    .split("\n")
    .filter((line) => line !== "")
    .map((line) => JSON.parse(line));
}

// The recorded transcript, split after its first model reply, with the
// report as its structured output.
function transcript() {
  const lines = fixture("c4-json-schema.jsonl");
  for (const message of lines) {
    if (message.type === "assistant") {
      for (const block of message.message.content) {
        if (block.type === "tool_use" && block.name === "StructuredOutput") {
          block.input = REPORT;
        }
      }
    }
    if (message.type === "result") {
      message.result = JSON.stringify(REPORT);
      message.structured_output = REPORT;
    }
  }
  const split = lines.findIndex((message) => message.type === "assistant") + 1;
  return { prefix: lines.slice(0, split), rest: lines.slice(split) };
}

// A copy of the first model reply with `uuid`, which tells the stub hub
// where the fake's script is.
function marker(uuid) {
  return { ...transcript().prefix.at(-1), uuid };
}

// The result line of a turn ended by an interrupt, with `uuid`.
function interrupted(uuid) {
  return { ...fixture("interrupt.jsonl").find((message) => message.type === "result"), uuid };
}

function stage(t) {
  const dir = mkdtempSync(join(tmpdir(), "worker-claude-judge-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  writeFileSync(join(dir, "claude.mjs"), FAKE_CLAUDE);
  return dir;
}

function contract(dir) {
  return {
    prompt: "Implement the change.",
    resume_prompt: null,
    cwd: dir,
    session_id: "6f9619ff-8b86-4d01-b42d-00cf4fc964ff",
    turn: "fresh",
    model: "claude-haiku-5-5",
    effort: "low",
    tools: null,
    max_turns: null,
    system_prompt_append: "# Rules",
    output_schema: { type: "object" },
    claude_executable: join(dir, "claude.mjs"),
    jail: { sandbox: { enabled: false }, settingSources: [], strictMcpConfig: true },
  };
}

// Runs the worker against the fake playing `steps`. `hub(message, answer,
// writeLine)` is the stub hub: it sees each line the worker writes and may
// write messages back with `answer`, or any text with `writeLine`. Resolves
// once the worker exits.
function worker(t, steps, hub) {
  const dir = stage(t);
  const { prefix, rest } = transcript();
  writeFileSync(join(dir, "script.json"), JSON.stringify({ prefix, steps, rest }));
  const child = spawn(process.execPath, [BUNDLE, "--sdk-dir", PACKAGE], {
    env: {
      ...process.env,
      EAWF_RUN: RUN,
      FAKE_CLAUDE_LOG: join(dir, "claude.log"),
      FAKE_CLAUDE_SCRIPT: join(dir, "script.json"),
    },
  });
  t.after(() => child.kill());
  const writeLine = (line) => child.stdin.write(`${line}\n`);
  const answer = (message) => writeLine(JSON.stringify(message));
  answer(contract(dir));
  const lines = [];
  let stdout = "";
  let stderr = "";
  child.stderr.on("data", (chunk) => {
    stderr += chunk;
  });
  createInterface({ input: child.stdout }).on("line", (line) => {
    stdout += `${line}\n`;
    const message = JSON.parse(line);
    lines.push(message);
    hub(message, answer, writeLine);
  });
  return new Promise((resolve) => {
    child.on("close", (status) => {
      const log = () =>
        readFileSync(join(dir, "claude.log"), "utf8")
          .split("\n")
          .filter((line) => line !== "")
          .map((line) => JSON.parse(line));
      resolve({ status, stdout, stderr, lines, log, dir });
    });
  });
}

function keepLines(run) {
  if (process.env.WORKER_CLAUDE_LINES !== undefined) {
    appendFileSync(process.env.WORKER_CLAUDE_LINES, run.stdout);
  }
}

const REFUSAL = {
  denied: true,
  rule_id: "git.publish",
  tier: 1,
  reason: "a push leaves the jail, and only the hub publishes",
  remedy: "the hub publishes and merges under the approval classes of spec 28",
};

// The stub hub's answers to the judged calls, in order; `review` answers
// review and, once `release` is called, the decision after it.
function judgeHub(decisions) {
  const judged = [];
  let release;
  const released = new Promise((resolve) => {
    release = resolve;
  });
  const hub = (message, answer) => {
    if (message.kind !== "guard.judge") {
      return;
    }
    const decision = decisions[judged.length];
    judged.push(message);
    const reply = (judgement) => answer({ answer: message.id, reply: { judgement } });
    if (decision === "allow") {
      reply({ decision: "allow", rule_id: "deps.add" });
    } else if (decision === "deny") {
      reply({ decision: "deny", refusal: REFUSAL });
    } else {
      reply({ decision: "review", rule_id: "repeat.denied" });
      released.then(() => reply({ decision: "allow", rule_id: "repeat.denied" }));
    }
  };
  return { hub, judged, release };
}

// The report of a hub line the worker's parser refused.
const IGNORED = /^worker-claude: ignored a hub line/m;

function canUseTool(command) {
  return { subtype: "can_use_tool", tool_name: "Bash", input: { command }, tool_use_id: "toolu_1" };
}

function preToolUse(tool_name, tool_input) {
  return {
    subtype: "hook_callback",
    input: { hook_event_name: "PreToolUse", tool_name, tool_input, tool_use_id: "toolu_1", session_id: "s" },
    tool_use_id: "toolu_1",
  };
}

function answers(run) {
  return run
    .log()
    .filter((record) => record.answer !== undefined)
    .map((record) => record.answer.response);
}

test("judge: canUseTool sends guard.judge and obeys allow, deny and review", { timeout: E2E_TIMEOUT_MS }, async (t) => {
  const { hub, judged, release } = judgeHub(["allow", "deny", "review"]);
  const steps = [
    { ask: canUseTool("cargo test") },
    { ask: canUseTool("npm publish") },
    { ask: canUseTool("git push origin HEAD") },
    { ask: canUseTool("git commit -m change") },
  ];
  const watch = (message, answer) => {
    hub(message, answer);
    if (judged.length === 3 && message.kind === "guard.judge") {
      // The review answer must not settle the call: the fake has the
      // first three answers only once the reviewer's decision is out.
      setTimeout(() => release(), 300);
    }
  };
  const run = await worker(t, steps, watch);
  keepLines(run);
  assert.equal(run.status, 0, run.stderr);
  assert.doesNotMatch(run.stderr, IGNORED, "every judgement, review too, is a hub message");
  assert.equal(run.lines[0].kind, "hello", "the hub refuses any line before hello");
  assert.deepEqual(
    judged.map(({ kind, run: key, tool, class: cls, target_class }) => [kind, key, tool, cls, target_class]),
    [
      ["guard.judge", RUN, "Bash", "git.publish", "registry"],
      ["guard.judge", RUN, "Bash", "git.publish", "git_remote"],
      ["guard.judge", RUN, "Bash", "git.write", "git_local"],
    ],
  );
  for (const message of judged) {
    assert.match(message.input_digest, /^sha256:[0-9a-f]{64}$/);
  }
  assert.equal(new Set(judged.map((message) => message.id)).size, 3, "each request has its own id");
  assert.deepEqual(answers(run), [
    { behavior: "allow", toolUseID: "toolu_1" },
    { behavior: "allow", toolUseID: "toolu_1" },
    { behavior: "deny", message: JSON.stringify(REFUSAL), toolUseID: "toolu_1" },
    { behavior: "allow", toolUseID: "toolu_1" },
  ]);
  assert.deepEqual(run.lines.at(-1), { kind: "report", report: REPORT });
});

test("judge: PreToolUse sends guard.judge and obeys allow, deny and review", { timeout: E2E_TIMEOUT_MS }, async (t) => {
  const { hub, judged, release } = judgeHub(["allow", "deny", "review"]);
  const steps = [
    { ask: preToolUse("Read", { file_path: "src/lib.rs" }) },
    { ask: preToolUse("Write", { file_path: "/etc/hosts", content: "x" }) },
    { ask: preToolUse("Bash", { command: "git tag v1" }) },
    { ask: preToolUse("Bash", { command: "sudo true" }) },
  ];
  const watch = (message, answer) => {
    hub(message, answer);
    if (judged.length === 3 && message.kind === "guard.judge") {
      setTimeout(() => release(), 300);
    }
  };
  const run = await worker(t, steps, watch);
  assert.equal(run.status, 0, run.stderr);
  assert.deepEqual(
    judged.map((message) => [message.tool, message.class, message.target_class]),
    [
      ["Write", "fs.outside_writable", "outside"],
      ["Bash", "git.write", "git_local"],
      ["Bash", "proc.privilege", "system"],
    ],
  );
  const decision = (permissionDecision, permissionDecisionReason) => ({
    hookSpecificOutput: { hookEventName: "PreToolUse", permissionDecision, permissionDecisionReason },
  });
  assert.deepEqual(answers(run), [
    {},
    decision("allow", "deps.add"),
    decision("deny", JSON.stringify(REFUSAL)),
    decision("allow", "repeat.denied"),
  ]);
});

// The guard module, bundled from its source, and a stub hub link that
// records each request and never answers it.
async function guardModule(t) {
  const dir = mkdtempSync(join(tmpdir(), "worker-claude-guard-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const outfile = join(dir, "guard.mjs");
  await build({
    entryPoints: [fileURLToPath(new URL("../src/guard.ts", import.meta.url))],
    bundle: true,
    platform: "node",
    format: "esm",
    outfile,
    logLevel: "silent",
  });
  const module = await import(pathToFileURL(outfile).href);
  const requests = [];
  const forgotten = [];
  const link = {
    request(request, onReply) {
      requests.push({ request, onReply });
      return requests.length;
    },
    forget(id) {
      forgotten.push(id);
    },
  };
  return { module, requests, forgotten, link };
}

// Whether `promise` has settled once pending callbacks have run.
async function settled(promise) {
  let done = false;
  promise.then(() => {
    done = true;
  });
  for (let turn = 0; turn < 10; turn += 1) {
    await Promise.resolve();
  }
  return done;
}

const TIMEOUT = {
  denied: true,
  rule_id: "eawf.guard.judge-timeout",
  tier: 1,
  reason: "the hub gave no judgement on this call within 30 seconds, so the call is refused",
  remedy: "the hub did not answer; retry the call once, then report",
};

test("judge: canUseTool denies a call the hub leaves unanswered for 30 s", async (t) => {
  const { module, requests, forgotten, link } = await guardModule(t);
  mock.timers.enable({ apis: ["setTimeout"] });
  t.after(() => mock.timers.reset());
  const { canUseTool } = module.guard(link, RUN, PACKAGE, null);
  const signal = new AbortController().signal;
  const call = canUseTool("Bash", { command: "git push" }, { signal });
  assert.equal(requests.length, 1);
  assert.equal(requests[0].request.kind, "guard.judge");
  mock.timers.tick(29_999);
  assert.equal(await settled(call), false, "still waiting one millisecond before the limit");
  mock.timers.tick(1);
  assert.deepEqual(await call, { behavior: "deny", message: JSON.stringify(TIMEOUT) });
  assert.deepEqual(forgotten, [1], "a late answer is dropped");
});

test("judge: PreToolUse denies a call the hub leaves unanswered for 30 s", async (t) => {
  const { module, link } = await guardModule(t);
  mock.timers.enable({ apis: ["setTimeout"] });
  t.after(() => mock.timers.reset());
  const { preToolUse } = module.guard(link, RUN, PACKAGE, null);
  const signal = new AbortController().signal;
  const input = { hook_event_name: "PreToolUse", tool_name: "Bash", tool_input: { command: "git push" } };
  const call = preToolUse.hooks[0](input, "toolu_1", { signal });
  mock.timers.tick(29_999);
  assert.equal(await settled(call), false);
  mock.timers.tick(1);
  assert.deepEqual(await call, {
    hookSpecificOutput: {
      hookEventName: "PreToolUse",
      permissionDecision: "deny",
      permissionDecisionReason: JSON.stringify(TIMEOUT),
    },
  });
});

test("judge: a review answer stops the 30 s limit", async (t) => {
  const { module, requests, link } = await guardModule(t);
  mock.timers.enable({ apis: ["setTimeout"] });
  t.after(() => mock.timers.reset());
  const { canUseTool } = module.guard(link, RUN, PACKAGE, null);
  const call = canUseTool("Bash", { command: "git push" }, { signal: new AbortController().signal });
  requests[0].onReply({ judgement: { decision: "review", rule_id: "repeat.denied" } });
  mock.timers.tick(60_000);
  assert.equal(await settled(call), false, "the call waits for the reviewer");
  requests[0].onReply({ judgement: { decision: "deny", refusal: REFUSAL } });
  assert.deepEqual(await call, { behavior: "deny", message: JSON.stringify(REFUSAL) });
});

test("judge: classifies tier 0 calls as inside and sends nothing for them", async (t) => {
  const { module, requests, link } = await guardModule(t);
  const { canUseTool } = module.guard(link, RUN, PACKAGE, null);
  const signal = new AbortController().signal;
  const inside = [
    ["Read", { file_path: join(PACKAGE, "src/main.ts") }],
    ["Edit", { file_path: "src/main.ts", old_string: "a", new_string: "b" }],
    ["Glob", { pattern: "**/*.ts" }],
    ["Bash", { command: "cargo test && git status && git branch -a" }],
    ["Agent", { prompt: "look" }],
    ["Read", { file_path: "/etc/hosts" }],
    ["WebFetch", { url: "https://example.org/", prompt: "read" }],
    ["WebSearch", { query: "docs" }],
    ["mcp__eawf__egress_request", { host: "example.org", port: 443, purpose: "docs" }],
  ];
  for (const [tool, input] of inside) {
    assert.deepEqual(await canUseTool(tool, input, { signal }), { behavior: "allow" }, tool);
  }
  assert.equal(requests.length, 0);
  const crossing = [
    ["Bash", "FOO=1 git -C sub commit -m x", "git.write"],
    ["Bash", "cargo build; git commit --no-verify -m x", "guard.hook_bypass"],
    ["Bash", "docker run x", "proc.container"],
    ["Bash", "git branch -D old", "git.write"],
    ["Write", "/etc/hosts", "fs.outside_writable"],
    ["CronCreate", "x", "guard.unjudged"],
  ];
  for (const [tool, value, expected] of crossing) {
    const input = tool === "Bash" ? { command: value } : { file_path: value };
    assert.equal(module.classify(tool, input, PACKAGE, null)?.class, expected, `${tool} ${value}`);
  }
});

test("reviewer tools: a tool outside the session's list goes to the hub", async (t) => {
  const { module, requests, link } = await guardModule(t);
  const { canUseTool, preToolUse } = module.guard(link, RUN, PACKAGE, ["Glob", "Grep", "Read"]);
  const signal = new AbortController().signal;
  const input = { command: "ls", file_path: "src/main.ts" };
  for (const tool of ["Glob", "Grep", "Read", "StructuredOutput"]) {
    assert.deepEqual(await canUseTool(tool, input, { signal }), { behavior: "allow" }, tool);
  }
  assert.equal(requests.length, 0);
  for (const tool of ["Bash", "PowerShell", "Edit", "Write", "Agent", "WebFetch", "mcp__eawf__egress_request"]) {
    requests.length = 0;
    const asked = canUseTool(tool, input, { signal });
    const hooked = preToolUse.hooks[0](
      { hook_event_name: "PreToolUse", tool_name: tool, tool_input: input },
      "toolu_1",
      { signal },
    );
    assert.deepEqual(
      requests.map(({ request }) => [request.tool, request.class]),
      [[tool, "guard.unjudged"], [tool, "guard.unjudged"]],
    );
    requests.forEach(({ onReply }) => onReply({ judgement: { decision: "deny", refusal: REFUSAL } }));
    assert.equal((await asked).behavior, "deny", tool);
    assert.equal((await hooked).hookSpecificOutput.permissionDecision, "deny", tool);
  }
});

// Shell lines and the crossing each is judged under; `null` is tier 0. The
// hub's own classifier of the other workers is held to the same table, in
// the tests of crates/eawf-hub/src/worker/guard.rs: change both together.
const PUSH = ["git.publish", "git_remote"];
const SHELL_LINES = [
  ["git --no-pager push", PUSH],
  ["git -P push", PUSH],
  ["git --git-dir=.git push", PUSH],
  ["git -C sub push", PUSH],
  ['bash -c "git push"', PUSH],
  ["sh -lc 'git push origin main'", PUSH],
  ["env git push", PUSH],
  ["env -i A=1 git push", PUSH],
  ["command git push", PUSH],
  ["exec git push", PUSH],
  ["nohup git push", PUSH],
  ["git --git-dir .git --work-tree . --namespace n -c a=b push", PUSH],
  ["env -u HOME -C sub A=1 git push", PUSH],
  ["exec -a name git push", PUSH],
  ["command -p nohup env zsh -c 'cd sub && git push'", PUSH],
  ["env --chdir sub git push", PUSH],
  ["env --unset HOME git push", PUSH],
  ["bash -ec 'git push'", PUSH],
  ["bash -x -c 'git push'", PUSH],
  ["bash --login -c 'git push'", PUSH],
  ["bash -euo pipefail -c 'git push'", PUSH],
  ["bash -c -e 'git push'", PUSH],
  ["bash -co pipefail 'git push'", PUSH],
  ["env FOO=1 npm publish", ["git.publish", "registry"]],
  ["nohup sudo true", ["proc.privilege", "system"]],
  ["git --no-pager commit --no-verify -m x", ["guard.hook_bypass", "git_local"]],
  ["git --no-pager stash push", ["git.write", "git_local"]],
  ["git --no-pager log", null],
  ["git log --grep push", null],
  ["git -C push status", null],
  ["git --namespace push log", null],
  ["git", null],
  ["git -C", null],
  ["env FOO=1 cargo test", null],
  ["env", null],
  ["env -u", null],
  ["command -v git", null],
  ["command -v sudo", null],
  ["command -pv git", null],
  ["command -pv sudo", null],
  ["command -pV sudo", null],
  ["command -V sudo", null],
  ["bash -x git push", null],
  ["bash --norc git push", null],
  ["bash -o pipefail git push", null],
  ["bash -ec", null],
  ["bash -euo", null],
  ["bash -c", null],
  ["bash -c 'echo git push'", null],
  ["bash push.sh", null],
  ["echo git push", null],
];

test("judge: guard classes every git push form", async (t) => {
  const { module, requests, link } = await guardModule(t);
  const { canUseTool } = module.guard(link, RUN, PACKAGE, null);
  const signal = new AbortController().signal;
  for (const [command, expected] of SHELL_LINES) {
    requests.length = 0;
    const call = canUseTool("Bash", { command }, { signal });
    assert.deepEqual(
      requests.map(({ request }) => [request.kind, request.class, request.target_class]),
      expected === null ? [] : [["guard.judge", ...expected]],
      command,
    );
    requests[0]?.onReply({ judgement: { decision: "allow", rule_id: "git.publish" } });
    assert.deepEqual(await call, { behavior: "allow" }, command);
  }
});

test("judge: an aborted call settles at once", async (t) => {
  const { module, requests, link } = await guardModule(t);
  // The clock stands still, so only a call that waits for nothing settles.
  mock.timers.enable({ apis: ["setTimeout"] });
  t.after(() => mock.timers.reset());
  const { canUseTool, preToolUse } = module.guard(link, RUN, PACKAGE, null);
  const signal = AbortSignal.abort();
  const call = canUseTool("Bash", { command: "git push" }, { signal });
  assert.equal(await settled(call), true, "the permission prompt settles");
  assert.deepEqual(await call, { behavior: "deny", message: JSON.stringify(TIMEOUT) });
  const input = { hook_event_name: "PreToolUse", tool_name: "Bash", tool_input: { command: "git push" } };
  const hook = preToolUse.hooks[0](input, "toolu_1", { signal });
  assert.equal(await settled(hook), true, "the hook settles");
  assert.equal((await hook).hookSpecificOutput.permissionDecision, "deny");
  assert.equal(requests.length, 0, "the hub is not asked");
});

test("judge: holds guard requests until hello is written", async (t) => {
  const dir = mkdtempSync(join(tmpdir(), "worker-claude-hub-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const outfile = join(dir, "hub.mjs");
  await build({
    entryPoints: [fileURLToPath(new URL("../src/hub.ts", import.meta.url))],
    bundle: true,
    platform: "node",
    format: "esm",
    outfile,
    logLevel: "silent",
  });
  const { HubLink } = await import(pathToFileURL(outfile).href);
  const written = [];
  const link = new HubLink((message) => written.push(message));
  const judge = { kind: "guard.judge", run: RUN, tool: "Bash", class: "git.write", target_class: "git_local" };
  const replies = [];
  link.request({ ...judge, input_digest: "sha256:0" }, (reply) => replies.push(reply));
  assert.deepEqual(written, [], "nothing goes out before hello");
  link.open();
  link.request({ kind: "tool.call", operation: "path.request", params: {} }, () => undefined);
  assert.deepEqual(
    written.map((message) => [message.kind, message.id]),
    [
      ["guard.judge", 1],
      ["tool.call", 2],
    ],
  );
  link.answer({ answer: 1, reply: { judgement: { decision: "allow", rule_id: "deps.add" } } });
  link.forget(1);
  link.answer({ answer: 1, reply: { judgement: { decision: "allow", rule_id: "deps.add" } } });
  link.answer({ answer: 9, reply: { result: {} } });
  assert.equal(replies.length, 1, "a forgotten or unknown id is dropped");
});

// The steps of the steer test: the hub steers `next`, interrupts, then
// steers `now`, and the agent calls an eawf tool. Each step marks where it
// is with a line the worker relays, at which the stub hub sends the next.
const STEER_STEPS = [
  { wait: "user", then: [marker("after-next")] },
  { wait: "interrupt", then: [interrupted("after-interrupt")] },
  { wait: "interrupt", then: [interrupted("after-now-interrupt")] },
  { wait: "user" },
  {
    ask: {
      subtype: "mcp_message",
      server_name: "eawf",
      message: {
        jsonrpc: "2.0",
        id: 1,
        method: "initialize",
        params: { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "fake", version: "0" } },
      },
    },
  },
  {
    ask: {
      subtype: "mcp_message",
      server_name: "eawf",
      message: {
        jsonrpc: "2.0",
        id: 2,
        method: "tools/call",
        params: { name: "egress_request", arguments: { host: "docs.rs", port: 443, purpose: "read the docs" } },
      },
    },
  },
];

test("steer: queues next, interrupts before now, interrupts, and forwards an eawf tool call", { timeout: E2E_TIMEOUT_MS }, async (t) => {
  const first = transcript().prefix.at(-1).uuid;
  const toolCalls = [];
  const run = await worker(t, STEER_STEPS, (message, answer) => {
    if (message.kind === "event" && message.payload.uuid === first) {
      answer({ kind: "steer", priority: "next", text: "Also run the linter." });
    } else if (message.kind === "event" && message.payload.uuid === "after-next") {
      answer({ kind: "interrupt" });
    } else if (message.kind === "event" && message.payload.uuid === "after-interrupt") {
      answer({ kind: "steer", priority: "now", text: "Stop and report." });
    } else if (message.kind === "tool.call") {
      toolCalls.push(message);
      answer({ answer: message.id, reply: { result: { granted: true } } });
    }
  });
  keepLines(run);
  assert.equal(run.status, 0, run.stderr);
  const log = run.log();
  const stdin = log.filter((record) => record.stdin !== undefined).map((record) => record.stdin);
  const users = stdin.filter((message) => message.type === "user");
  assert.deepEqual(
    users.map((message) => [message.message.content, message.priority]),
    [
      ["Implement the change.", undefined],
      ["Also run the linter.", "next"],
      ["Stop and report.", "now"],
    ],
  );
  const interrupts = stdin
    .map((message, at) => [message, at])
    .filter(([message]) => message.type === "control_request" && message.request.subtype === "interrupt");
  assert.equal(interrupts.length, 2, "one for interrupt, one for steer now");
  assert.ok(interrupts[1][1] < stdin.indexOf(users[2]), "steer now interrupts the turn first");
  assert.deepEqual(toolCalls, [
    {
      kind: "tool.call",
      id: toolCalls[0]?.id,
      operation: "egress.request",
      params: { host: "docs.rs", port: 443, purpose: "read the docs" },
    },
  ]);
  const toolAnswer = log.find((record) => record.step === 5).answer.response.mcp_response;
  assert.deepEqual(toolAnswer.result.content, [{ type: "text", text: JSON.stringify({ granted: true }) }]);
  assert.equal(
    run.lines.filter((message) => message.kind === "event" && message.payload.type === "result").length,
    3,
    "the two interrupted turns' results are relayed, and the last ends the Run",
  );
  assert.deepEqual(run.lines.at(-1), { kind: "report", report: REPORT });
});

test("steer: answers an eawf tool call the hub refuses as a tool error", { timeout: E2E_TIMEOUT_MS }, async (t) => {
  const steps = [
    STEER_STEPS[4],
    {
      ask: {
        subtype: "mcp_message",
        server_name: "eawf",
        message: {
          jsonrpc: "2.0",
          id: 2,
          method: "tools/call",
          params: { name: "path_request", arguments: { path: "/opt/sdk", purpose: "read headers" } },
        },
      },
    },
  ];
  const toolCalls = [];
  const run = await worker(t, steps, (message, answer) => {
    if (message.kind === "tool.call") {
      toolCalls.push(message);
      answer({ answer: message.id, reply: { refusal: REFUSAL } });
    }
  });
  assert.equal(run.status, 0, run.stderr);
  assert.deepEqual(
    toolCalls.map((message) => [message.operation, message.params]),
    [["path.request", { path: "/opt/sdk", purpose: "read headers" }]],
  );
  const result = run.log().find((record) => record.step === 1).answer.response.mcp_response.result;
  assert.equal(result.isError, true);
  assert.deepEqual(result.content, [{ type: "text", text: JSON.stringify(REFUSAL) }]);
});

// The uuids of the results the worker relayed, in order.
function results(run) {
  return run.lines
    .filter((message) => message.kind === "event" && message.payload.type === "result")
    .map((message) => message.payload.uuid);
}

// Runs `steps` with a stub hub that calls `replies[uuid]` once the worker
// relays the session message `uuid`.
function steered(t, steps, replies) {
  return worker(t, steps, (message, answer, writeLine) => {
    if (message.kind === "event") {
      replies[message.payload.uuid]?.(answer, writeLine);
    }
  });
}

const FIRST_REPLY = transcript().prefix.at(-1).uuid;
const LAST_RESULT = transcript().rest.at(-1).uuid;

// The last result with `uuid` and no report, as an agent that never calls
// StructuredOutput leaves it.
function unreported(uuid) {
  const { structured_output: _, ...result } = transcript().rest.at(-1);
  return { ...result, uuid };
}

// Asserts that the Run ended with the report of its last result, after the
// results `cut` were relayed and skipped.
function assertReported(run, cut) {
  assert.equal(run.status, 0, run.stderr);
  assert.deepEqual(results(run), [...cut, LAST_RESULT]);
  assert.deepEqual(run.lines.at(-1), { kind: "report", report: REPORT });
}

test("steer: an interrupt mid turn skips its result", { timeout: E2E_TIMEOUT_MS }, async (t) => {
  const steps = [{ wait: "interrupt", then: [interrupted("cut")] }, { wait: "user" }];
  const run = await steered(t, steps, {
    [FIRST_REPLY]: (answer) => answer({ kind: "interrupt" }),
    cut: (answer) => answer({ kind: "steer", priority: "next", text: "Report." }),
  });
  assertReported(run, ["cut"]);
});

test("steer: two interrupts in one turn skip one result", { timeout: E2E_TIMEOUT_MS }, async (t) => {
  const steps = [{ wait: "interrupt" }, { wait: "interrupt", then: [interrupted("cut")] }, { wait: "user" }];
  const run = await steered(t, steps, {
    [FIRST_REPLY]: (answer) => {
      answer({ kind: "interrupt" });
      answer({ kind: "interrupt" });
    },
    cut: (answer) => answer({ kind: "steer", priority: "next", text: "Report." }),
  });
  assertReported(run, ["cut"]);
});

test("steer: a late interrupt after a relayed result ends the run at its result", { timeout: E2E_TIMEOUT_MS }, async (t) => {
  const steps = [
    { wait: "interrupt", then: [interrupted("cut")] },
    { wait: "interrupt" },
    { wait: "user" },
  ];
  const run = await steered(t, steps, {
    [FIRST_REPLY]: (answer) => answer({ kind: "interrupt" }),
    // The worker has relayed the turn's result, and no turn runs until the
    // steer after the interrupt reaches the session.
    cut: (answer) => {
      answer({ kind: "interrupt" });
      answer({ kind: "steer", priority: "next", text: "Report." });
    },
  });
  assertReported(run, ["cut"]);
});

// Claude Code may fold a steer into the turn in progress, so that the two
// user messages end in one result, as c5-steer-priority-next.jsonl shows.
const FOLDED_STEER = { wait: "user", then: [marker("folded")] };

test("steer: a late interrupt after a folded steer ends the run at its result", { timeout: E2E_TIMEOUT_MS }, async (t) => {
  const steps = [
    FOLDED_STEER,
    { wait: "interrupt", then: [interrupted("cut")] },
    { wait: "interrupt" },
    { wait: "user" },
  ];
  const run = await steered(t, steps, {
    [FIRST_REPLY]: (answer) => answer({ kind: "steer", priority: "next", text: "Also lint." }),
    folded: (answer) => answer({ kind: "interrupt" }),
    cut: (answer) => {
      answer({ kind: "interrupt" });
      answer({ kind: "steer", priority: "next", text: "Report." });
    },
  });
  assertReported(run, ["cut"]);
});

test("steer: two interrupts after a folded steer skip one result", { timeout: E2E_TIMEOUT_MS }, async (t) => {
  const steps = [
    FOLDED_STEER,
    { wait: "interrupt" },
    { wait: "interrupt", then: [interrupted("cut")] },
    { wait: "user" },
  ];
  const run = await steered(t, steps, {
    [FIRST_REPLY]: (answer) => answer({ kind: "steer", priority: "next", text: "Also lint." }),
    folded: (answer) => {
      answer({ kind: "interrupt" });
      answer({ kind: "interrupt" });
    },
    cut: (answer) => answer({ kind: "steer", priority: "next", text: "Report." }),
  });
  assertReported(run, ["cut"]);
});

test("steer: two interrupts that cut two turns skip both results", { timeout: E2E_TIMEOUT_MS }, async (t) => {
  const steps = [
    { wait: "user" },
    { wait: "interrupt" },
    {
      wait: "interrupt",
      then: [interrupted("cut"), { ...interrupted("cut-queued"), terminal_reason: "aborted_streaming" }],
    },
    { wait: "user" },
  ];
  const run = await steered(t, steps, {
    [FIRST_REPLY]: (answer) => {
      answer({ kind: "steer", priority: "next", text: "Also lint." });
      answer({ kind: "interrupt" });
      answer({ kind: "interrupt" });
    },
    "cut-queued": (answer) => answer({ kind: "steer", priority: "next", text: "Report." }),
  });
  assertReported(run, ["cut", "cut-queued"]);
});

test("steer: a turn that reports as the interrupt lands ends the run", { timeout: E2E_TIMEOUT_MS }, async (t) => {
  // The interrupt lands after the turn's end, or once its report is given.
  const aborted = { ...transcript().rest.at(-1), terminal_reason: "aborted_tools" };
  for (const then of [[], [aborted]]) {
    const run = await steered(t, [{ wait: "interrupt", then }], {
      [FIRST_REPLY]: (answer) => answer({ kind: "interrupt" }),
    });
    assertReported(run, []);
  }
});

test("steer: a result without a report ends the run unless an interrupt cut its turn", { timeout: E2E_TIMEOUT_MS }, async (t) => {
  const uncut = await steered(t, [{ wait: "user", then: [interrupted("cut-by-none")] }], {
    [FIRST_REPLY]: (answer) => answer({ kind: "steer", priority: "next", text: "Report." }),
  });
  assert.equal(uncut.status, 1, uncut.stderr);
  assert.match(uncut.stderr, /ended without a structured report/);
  const steps = [
    { wait: "interrupt", then: [interrupted("cut")] },
    { wait: "interrupt" },
    { wait: "user", then: [unreported("unreported")] },
  ];
  const stale = await steered(t, steps, {
    [FIRST_REPLY]: (answer) => answer({ kind: "interrupt" }),
    cut: (answer) => {
      answer({ kind: "interrupt" });
      answer({ kind: "steer", priority: "next", text: "Report." });
    },
  });
  assert.equal(stale.status, 1, stale.stderr);
  assert.match(stale.stderr, /ended without a structured report/);
  assert.deepEqual(results(stale), ["cut", "unreported"]);
});

test("steer: an interrupt during the stop hooks skips the result", { timeout: E2E_TIMEOUT_MS }, async (t) => {
  // Claude Code ends such a turn as a success, with the agent's last text.
  const cut = { ...unreported("cut"), terminal_reason: "stop_hook_prevented" };
  const run = await steered(t, [{ wait: "interrupt", then: [cut] }, { wait: "user" }], {
    [FIRST_REPLY]: (answer) => answer({ kind: "interrupt" }),
    cut: (answer) => answer({ kind: "steer", priority: "next", text: "Report." }),
  });
  assertReported(run, ["cut"]);
});

test("steer: cancel closes the session", { timeout: E2E_TIMEOUT_MS }, async (t) => {
  // The fake waits for a message that never comes, so only the close ends it.
  const run = await steered(t, [{ wait: "user" }], {
    [FIRST_REPLY]: (answer) => answer({ kind: "cancel" }),
  });
  assert.equal(run.status, 1, run.stderr);
  assert.doesNotMatch(run.stderr, IGNORED);
  assert.deepEqual(results(run), []);
  assert.ok(run.lines.every((message) => message.kind !== "report"));
});

// Runs the worker with a stand-in Agent SDK, for orders the real SDK leaves
// to chance. `session` is the source of the object `query` returns, less
// its account; there `prompt` is the session's input and `messages` the
// recorded transcript. `hub` is the stub hub, as in `worker`, and writes
// `opening` right after the contract.
async function standIn(t, session, hub, opening = []) {
  const dir = stage(t);
  const sdk = join(dir, "node_modules", "@anthropic-ai", "claude-agent-sdk");
  mkdirSync(sdk, { recursive: true });
  const { prefix, rest } = transcript();
  writeFileSync(
    join(sdk, "sdk.mjs"),
    `
export const tool = () => ({});
export const createSdkMcpServer = () => ({});
const messages = ${JSON.stringify([...prefix, ...rest])};
const cut = ${JSON.stringify(interrupted("cut"))};
function gate() {
  let open;
  const opened = new Promise((resolve) => {
    open = resolve;
  });
  return { open, opened };
}
export function query({ prompt }) {
  const session = (() => {${session}})();
  return {
    close: () => undefined,
    accountInfo: async () => ({ subscriptionType: "<plan>", apiProvider: "firstParty" }),
    ...session,
  };
}
`,
  );
  writeFileSync(join(sdk, "package.json"), JSON.stringify({ version: "0.0.0" }));
  const child = spawn(process.execPath, [BUNDLE, "--sdk-dir", dir], { env: { ...process.env, EAWF_RUN: RUN } });
  t.after(() => child.kill());
  const answer = (message) => child.stdin.write(`${JSON.stringify(message)}\n`);
  // A line for a worker that has ended is lost, as it is for the real hub.
  child.stdin.on("error", () => undefined);
  const lines = [];
  let stderr = "";
  child.stderr.on("data", (chunk) => {
    stderr += chunk;
  });
  createInterface({ input: child.stdout }).on("line", (line) => {
    lines.push(JSON.parse(line));
    hub(lines.at(-1), answer);
  });
  const closed = new Promise((resolve) => child.on("close", resolve));
  [contract(dir), ...opening].forEach(answer);
  return { status: await closed, lines, stderr };
}

test("steer: a late interrupt before the first message ends the run at its result", { timeout: E2E_TIMEOUT_MS }, async (t) => {
  const session = `
    const interrupt = gate();
    return {
      streamInput: async (stream) => { for await (const _ of stream); },
      interrupt: async () => interrupt.open(),
      async *[Symbol.asyncIterator]() {
        await interrupt.opened;
        await prompt[Symbol.asyncIterator]().next();
        yield* messages;
      },
    };`;
  const run = await standIn(t, session, () => undefined, [{ kind: "interrupt" }]);
  assertReported(run, []);
});

test("steer: a result ahead of the interrupt's answer is still skipped", { timeout: E2E_TIMEOUT_MS }, async (t) => {
  const session = `
    const interrupt = gate();
    const answer = gate();
    return {
      streamInput: async (stream) => { for await (const _ of stream); },
      interrupt: async () => {
        interrupt.open();
        await answer.opened;
      },
      async *[Symbol.asyncIterator]() {
        await interrupt.opened;
        yield* messages.slice(0, -1);
        yield cut;
        // The worker asks for the next message once it is done with this one.
        answer.open();
        yield messages.at(-1);
      },
    };`;
  const run = await standIn(t, session, () => undefined, [{ kind: "interrupt" }]);
  assertReported(run, ["cut"]);
});

test("steer: a steer as the last result is relayed leaves the report", { timeout: E2E_TIMEOUT_MS }, async (t) => {
  // The session cleans up until its steer stream is read or ended, and
  // refuses the stream either way. `cleaned` marks the cleanup's end.
  const session = `
    const stream = gate();
    return {
      streamInput: async (steers) => {
        await steers.next();
        stream.open();
        throw new Error("the session is closed");
      },
      interrupt: async () => undefined,
      async *[Symbol.asyncIterator]() {
        try {
          yield* messages;
        } finally {
          await stream.opened;
          // Node reports an unhandled rejection before this resolves.
          await new Promise((resolve) => setImmediate(resolve));
          process.stdout.write('{"kind":"cleaned"}\\n');
        }
      },
    };`;
  const run = await standIn(t, session, (message, answer) => {
    if (message.kind === "event" && message.payload.uuid === LAST_RESULT) {
      answer({ kind: "steer", priority: "next", text: "Too late." });
    }
  });
  assert.equal(run.status, 0, run.stderr);
  assert.deepEqual(run.lines.slice(-2), [{ kind: "report", report: REPORT }, { kind: "cleaned" }]);
  assert.equal(run.stderr, "", "a refusal after the Run's end is expected");
});

test("steer: a steer stream refused while the run goes on is reported", { timeout: E2E_TIMEOUT_MS }, async (t) => {
  const session = `
    return {
      streamInput: async () => {
        throw new Error("no more input");
      },
      interrupt: async () => undefined,
      async *[Symbol.asyncIterator]() {
        yield* messages;
      },
    };`;
  const run = await standIn(t, session, () => undefined);
  assertReported(run, []);
  assert.match(run.stderr, /^worker-claude: steering failed: no more input$/m);
});

test("steer: ignores a malformed hub line", { timeout: E2E_TIMEOUT_MS }, async (t) => {
  const refusal = { ...REFUSAL, tier: "1" };
  const malformed = [
    "not json",
    "null",
    JSON.stringify({ kind: "pause" }),
    JSON.stringify({ kind: "interrupt", now: true }),
    JSON.stringify({ kind: "cancel", now: true }),
    JSON.stringify({ kind: "steer", priority: "later", text: "Wait." }),
    JSON.stringify({ kind: "steer", priority: "next" }),
    JSON.stringify({ answer: 1 }),
    JSON.stringify({ answer: 1, reply: {} }),
    JSON.stringify({ answer: 1, reply: { judgement: { decision: "maybe", rule_id: "x" } } }),
    JSON.stringify({ answer: 1, reply: { refusal } }),
  ];
  const run = await steered(t, [{ wait: "user" }], {
    [FIRST_REPLY]: (answer, writeLine) => {
      malformed.forEach(writeLine);
      answer({ kind: "steer", priority: "next", text: "Report." });
    },
  });
  assert.equal(run.status, 0, run.stderr);
  const reported = run.stderr.split("\n").filter((line) => line.startsWith("worker-claude: ignored a hub line"));
  assert.equal(reported.length, malformed.length, run.stderr);
  const users = run.log().filter((record) => record.stdin?.type === "user");
  assert.equal(users.length, 2, "only the well-formed steer reaches the session");
  assert.deepEqual(run.lines.at(-1), { kind: "report", report: REPORT });
});
