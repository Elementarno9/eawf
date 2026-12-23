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
import { appendFileSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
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
    cwd: dir,
    session_id: "6f9619ff-8b86-4d01-b42d-00cf4fc964ff",
    model: "claude-haiku-5-5",
    effort: "low",
    system_prompt_append: "# Rules",
    output_schema: { type: "object" },
    claude_executable: join(dir, "claude.mjs"),
    jail: { sandbox: { enabled: false }, settingSources: [], strictMcpConfig: true },
  };
}

// Runs the worker against the fake playing `steps`. `hub(message, answer)`
// is the stub hub: it sees each line the worker writes and may write lines
// back with `answer`. Resolves once the worker exits.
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
  const answer = (message) => child.stdin.write(`${JSON.stringify(message)}\n`);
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
    hub(message, answer);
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
  const { canUseTool } = module.guard(link, RUN, PACKAGE);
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
  const { preToolUse } = module.guard(link, RUN, PACKAGE);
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
  const { canUseTool } = module.guard(link, RUN, PACKAGE);
  const call = canUseTool("Bash", { command: "git push" }, { signal: new AbortController().signal });
  requests[0].onReply({ judgement: { decision: "review", rule_id: "repeat.denied" } });
  mock.timers.tick(60_000);
  assert.equal(await settled(call), false, "the call waits for the reviewer");
  requests[0].onReply({ judgement: { decision: "deny", refusal: REFUSAL } });
  assert.deepEqual(await call, { behavior: "deny", message: JSON.stringify(REFUSAL) });
});

test("judge: classifies tier 0 calls as inside and sends nothing for them", async (t) => {
  const { module, requests, link } = await guardModule(t);
  const { canUseTool } = module.guard(link, RUN, PACKAGE);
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
    assert.equal(module.classify(tool, input, PACKAGE)?.class, expected, `${tool} ${value}`);
  }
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
