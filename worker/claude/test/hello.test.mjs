// Runs the bundled worker against a fake `claude` that replays a recorded
// stream-json transcript, so these tests need `npm run build` first.
//
// The transcript is `c4-json-schema.jsonl` of the claude -p fixtures: a
// structured-output turn recorded on Claude Code 2.1.355, whose two-field
// structured output is swapped for an AgentReport here. The fake answers
// the SDK's initialize request with the account fields Claude Code 2.1.355
// sends for each kind of login, with the account's own values left out.
//
// CLAUDE_P_FIXTURES names the fixture folder when the package is not run
// from its checkout; WORKER_CLAUDE_LINES names a file the first hello test
// writes the worker's standard output to, for a caller to parse.

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const BUNDLE = fileURLToPath(new URL("../dist/worker-claude.mjs", import.meta.url));
const PACKAGE = fileURLToPath(new URL("..", import.meta.url));
const FIXTURES =
  process.env.CLAUDE_P_FIXTURES ??
  fileURLToPath(new URL("../../../crates/eawf-hub/tests/fixtures/claude-p/", import.meta.url));

// Logs its arguments and every line it reads, answers initialize, and
// writes the stream file once the user message arrives. The SDK closes its
// standard input after the result, which ends the fake; a stream with no
// result ends it by exiting, as a crashed claude would.
const FAKE_CLAUDE = `
import { appendFileSync, readFileSync } from "node:fs";
import { createInterface } from "node:readline";
const log = (record) => appendFileSync(process.env.FAKE_CLAUDE_LOG, JSON.stringify(record) + "\\n");
log({ argv: process.argv.slice(2) });
for await (const line of createInterface({ input: process.stdin })) {
  const message = JSON.parse(line);
  log({ stdin: message });
  if (message.type === "control_request" && message.request.subtype === "initialize") {
    const response = { ...JSON.parse(process.env.FAKE_CLAUDE_INITIALIZE), pid: process.pid };
    const answer = { subtype: "success", request_id: message.request_id, response };
    process.stdout.write(JSON.stringify({ type: "control_response", response: answer }) + "\\n");
  } else if (message.type === "user") {
    const stream = readFileSync(process.env.FAKE_CLAUDE_STREAM, "utf8");
    process.stdout.write(stream);
    if (!stream.includes('"type":"result"')) {
      process.exit(0);
    }
  }
}
`;

// The account of a plan login stored by /login.
const PLAN_LOGIN = { subscriptionType: "<plan>", apiProvider: "firstParty" };

const REPORT = {
  verdict: "pass",
  criteria: [{ id: "c1", outcome: "met", evidence_refs: ["just test exited 0"] }],
  changed_paths: ["src/lib.rs"],
  artifacts: [],
  followups: [],
  summary: "Implemented the change.",
};

// The jail's part of the SDK options, as the hub serializes it.
const JAIL = { sandbox: { enabled: false }, settingSources: [], strictMcpConfig: true };

const SCHEMA = {
  type: "object",
  properties: { verdict: { type: "string" } },
  required: ["verdict"],
};

// The recorded transcript with `report` as its structured output, or, for
// `report` null, ending in an error result that carries none.
function transcript(report) {
  const lines = readFileSync(join(FIXTURES, "c4-json-schema.jsonl"), "utf8")
    .split("\n")
    .filter((line) => line !== "")
    .map((line) => JSON.parse(line));
  for (const message of lines) {
    if (message.type === "assistant") {
      for (const block of message.message.content) {
        if (block.type === "tool_use" && block.name === "StructuredOutput") {
          block.input = report ?? {};
        }
      }
    }
    if (message.type === "result") {
      if (report === null) {
        message.subtype = "error_max_turns";
        message.is_error = true;
        delete message.result;
        delete message.structured_output;
      } else {
        message.result = JSON.stringify(report);
        message.structured_output = report;
      }
    }
  }
  return lines;
}

// A folder holding the fake claude, removed when test `t` ends.
function stage(t) {
  const dir = mkdtempSync(join(tmpdir(), "worker-claude-hello-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  writeFileSync(join(dir, "claude.mjs"), FAKE_CLAUDE);
  return dir;
}

function contract(dir, overrides = {}) {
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
    system_prompt_append: "# Rules\n\nFollow the rules.",
    output_schema: SCHEMA,
    claude_executable: join(dir, "claude.mjs"),
    jail: JAIL,
    ...overrides,
  };
}

// Runs the worker on `input`, the stdin text, against the fake claude in
// `dir` replaying `stream` and answering initialize with `account`.
function worker(dir, input, { stream = transcript(REPORT), account = PLAN_LOGIN } = {}) {
  const streamFile = join(dir, "stream.jsonl");
  writeFileSync(streamFile, stream.map((line) => `${JSON.stringify(line)}\n`).join(""));
  const initialize = { account, claude_code_version: "2.1.355", settings_applied: true };
  const run = spawnSync(process.execPath, [BUNDLE, "--sdk-dir", PACKAGE], {
    input,
    encoding: "utf8",
    env: {
      ...process.env,
      FAKE_CLAUDE_LOG: join(dir, "claude.log"),
      FAKE_CLAUDE_STREAM: streamFile,
      FAKE_CLAUDE_INITIALIZE: JSON.stringify(initialize),
    },
  });
  const lines = run.stdout
    .split("\n")
    .filter((line) => line !== "")
    .map((line) => JSON.parse(line));
  return { ...run, lines };
}

function runContract(t, overrides, options) {
  const dir = stage(t);
  return { dir, ...worker(dir, `${JSON.stringify(contract(dir, overrides))}\n`, options) };
}

// What the fake claude logged: its arguments and the initialize request.
function claudeLog(dir) {
  const records = readFileSync(join(dir, "claude.log"), "utf8")
    .split("\n")
    .filter((line) => line !== "")
    .map((line) => JSON.parse(line));
  const initialize = records.find(
    (record) => record.stdin?.type === "control_request" && record.stdin.request.subtype === "initialize",
  );
  return { argv: records[0].argv, initialize: initialize.stdin.request };
}

test("hello: writes hello, one event per SDK message and the report", (t) => {
  const run = runContract(t);
  if (process.env.WORKER_CLAUDE_LINES !== undefined) {
    writeFileSync(process.env.WORKER_CLAUDE_LINES, run.stdout);
  }
  assert.equal(run.stderr, "");
  assert.equal(run.status, 0);
  assert.deepEqual(run.lines[0], {
    kind: "hello",
    protocol: "1.0",
    effort_applied: "low",
    model_applied: "claude-haiku-5-5",
    sdk_version: "0.3.354",
    cli_version: "2.1.355",
    auth_source: "subscription",
    cache_ttl: "1h",
  });
  assert.deepEqual(
    run.lines.slice(1, -1),
    transcript(REPORT).map((payload) => ({ kind: "event", payload })),
  );
  assert.deepEqual(run.lines.at(-1), { kind: "report", report: REPORT });
});

test("hello: maps each measured account to its auth_source", async (t) => {
  const cases = [
    ["plan login stored by /login", PLAN_LOGIN, "subscription"],
    [
      "plan token in CLAUDE_CODE_OAUTH_TOKEN",
      { tokenSource: "CLAUDE_CODE_OAUTH_TOKEN", apiProvider: "firstParty" },
      "subscription",
    ],
    [
      "API key beside a plan login",
      { tokenSource: "claude.ai", apiKeySource: "ANTHROPIC_API_KEY", apiProvider: "firstParty" }, // pragma: allowlist secret
      "api_key",
    ],
    ["API key helper", { apiKeySource: "apiKeyHelper", apiProvider: "firstParty" }, "api_key"], // pragma: allowlist secret
    ["bearer token", { tokenSource: "ANTHROPIC_AUTH_TOKEN", apiProvider: "firstParty" }, "third_party"],
    ["cloud provider", { apiProvider: "bedrock" }, "third_party"],
    ["no login", { tokenSource: "none", apiProvider: "firstParty" }, "none"],
  ];
  for (const [name, account, expected] of cases) {
    await t.test(name, (t) => {
      const run = runContract(t, {}, { account });
      assert.equal(run.status, 0, run.stderr);
      assert.equal(run.lines[0].auth_source, expected);
    });
  }
});

test("hello: reads a five-minute cache from a reply that wrote none to the hour bucket", (t) => {
  const stream = transcript(REPORT);
  for (const message of stream) {
    if (message.type === "assistant") {
      message.message.usage.cache_creation = {
        ephemeral_5m_input_tokens: 19144,
        ephemeral_1h_input_tokens: 0,
      };
    }
  }
  const run = runContract(t, {}, { stream });
  assert.equal(run.status, 0, run.stderr);
  assert.equal(run.lines[0].cache_ttl, "5m");
});

test("hello: ends with status 1 and no report when the result has no structured output", (t) => {
  const run = runContract(t, {}, { stream: transcript(null) });
  assert.equal(run.status, 1);
  assert.match(run.stderr, /without a structured report \(result error_max_turns\)/);
  assert.equal(run.lines[0].kind, "hello");
  assert.deepEqual(
    run.lines.slice(1),
    transcript(null).map((payload) => ({ kind: "event", payload })),
  );
});

test("hello: ends with status 1 when the session sends no system/init message", (t) => {
  const stream = transcript(REPORT).filter((message) => message.subtype !== "init");
  const run = runContract(t, {}, { stream });
  assert.equal(run.status, 1);
  assert.match(run.stderr, /no system\/init message/);
  assert.equal(run.stdout, "");
});

test("hello: ends with status 1 when claude exits before a result", (t) => {
  const stream = transcript(REPORT).filter((message) => message.type !== "result");
  const run = runContract(t, {}, { stream });
  assert.equal(run.status, 1);
  assert.match(run.stderr, /the session ended without a result/);
  assert.ok(run.lines.every((line) => line.kind !== "report"));
});

// Runs each case as a subtest: a Run contract the worker refuses to start from.
async function refused(t, cases) {
  for (const [name, build, message] of cases) {
    await t.test(name, (t) => {
      const dir = stage(t);
      const built = build(dir);
      const input = typeof built === "string" ? built : JSON.stringify(built);
      const run = worker(dir, `${input}\n`);
      assert.equal(run.status, 2);
      assert.match(run.stderr, message);
      assert.equal(run.stdout, "");
    });
  }
}

test("hello: refuses a Run contract it cannot start from", async (t) => {
  const jail = (dir, change) => contract(dir, { jail: { ...JAIL, ...change } });
  const cases = [
    ["not JSON", () => "{", /is not JSON/],
    ["not an object", () => "[]", /is not a JSON object/],
    ["a missing field", (dir) => ({ ...contract(dir), prompt: undefined }), /field prompt is not a string/],
    ["an unknown field", (dir) => contract(dir, { resume: "x" }), /unknown field resume/],
    ["no resume prompt field", (dir) => contract(dir, { resume_prompt: undefined }), /field resume_prompt is not/],
    ["a fresh turn with one", (dir) => contract(dir, { resume_prompt: "x" }), /field resume_prompt is not/],
    ["a resumed turn without one", (dir) => contract(dir, { turn: "resumed" }), /field resume_prompt is not/],
    ["an unknown effort", (dir) => contract(dir, { effort: "huge" }), /field effort is not one of/],
    ["a schema that is no object", (dir) => contract(dir, { output_schema: [] }), /output_schema is not/],
    ["Claude's sandbox on", (dir) => jail(dir, { sandbox: { enabled: true } }), /field jail/],
    ["a settings source", (dir) => jail(dir, { settingSources: ["user"] }), /field jail/],
    ["ambient MCP servers", (dir) => jail(dir, { strictMcpConfig: false }), /field jail/],
    ["an extra jail option", (dir) => jail(dir, { skills: [] }), /field jail/],
  ];
  await refused(t, cases);
});

test("isolation: turns off settings files, ambient MCP servers and the permission auto mode", (t) => {
  const run = runContract(t);
  assert.equal(run.status, 0, run.stderr);
  const { argv } = claudeLog(run.dir);
  assert.ok(argv.includes("--setting-sources="), argv.join(" "));
  assert.ok(argv.includes("--strict-mcp-config"), argv.join(" "));
  assert.ok(argv.includes("--permission-mode=default"), argv.join(" "));
  assert.ok(argv.includes("--initialize-fields=settings"), argv.join(" "));
  assert.ok(!argv.some((arg) => arg.startsWith("--settings")), argv.join(" "));
});

// The value the arguments `argv` give `flag`, in either form.
function flagValue(argv, flag) {
  const at = argv.findIndex((arg) => arg === flag || arg.startsWith(`${flag}=`));
  if (at < 0) {
    return undefined;
  }
  return argv[at] === flag ? argv[at + 1] : argv[at].slice(flag.length + 1);
}

const READING = ["Glob", "Grep", "Read"];

test("tools and turn limit: refuses a contract field that is missing or malformed", async (t) => {
  await refused(t, [
    ["no tools field", (dir) => contract(dir, { tools: undefined }), /field tools is not null/],
    ["tools that are no list", (dir) => contract(dir, { tools: "Read" }), /field tools is not null/],
    ["a tool that is no name", (dir) => contract(dir, { tools: ["Read", 1] }), /field tools is not null/],
    ["no turn limit field", (dir) => contract(dir, { max_turns: undefined }), /field max_turns is not/],
    ["a turn limit of zero", (dir) => contract(dir, { max_turns: 0 }), /field max_turns is not/],
    ["a turn limit in part", (dir) => contract(dir, { max_turns: 1.5 }), /field max_turns is not/],
  ]);
});

test("reviewer tools: the session of a list has only the tools of its list", (t) => {
  const run = runContract(t, { tools: READING });
  assert.equal(run.status, 0, run.stderr);
  const { argv, initialize } = claudeLog(run.dir);
  assert.equal(flagValue(argv, "--tools"), "Glob,Grep,Read", argv.join(" "));
  // A list of tools that run unasked would leave the others in the session.
  assert.equal(flagValue(argv, "--allowedTools"), undefined, argv.join(" "));
  assert.deepEqual(initialize.sdkMcpServers ?? [], [], "no MCP server");
  assert.equal(flagValue(argv, "--mcp-config"), undefined, argv.join(" "));
  assert.deepEqual(run.lines.at(-1), { kind: "report", report: REPORT }, "the report still comes back");
});

test("reviewer tools: an empty list leaves the session no tool", (t) => {
  const run = runContract(t, { tools: [] });
  assert.equal(run.status, 0, run.stderr);
  assert.equal(flagValue(claudeLog(run.dir).argv, "--tools"), "");
});

test("reviewer tools: a worker keeps every built-in tool and gets no MCP server", (t) => {
  const run = runContract(t);
  assert.equal(run.status, 0, run.stderr);
  const { argv, initialize } = claudeLog(run.dir);
  assert.equal(flagValue(argv, "--tools"), undefined, argv.join(" "));
  assert.deepEqual(initialize.sdkMcpServers ?? [], [], "the hub serves no tool");
  assert.equal(flagValue(argv, "--mcp-config"), undefined, argv.join(" "));
});

test("turn limit: the session gets the limit of the contract, or none", (t) => {
  const limited = runContract(t, { max_turns: 2 });
  assert.equal(limited.status, 0, limited.stderr);
  assert.equal(flagValue(claudeLog(limited.dir).argv, "--max-turns"), "2");
  const unlimited = runContract(t);
  assert.equal(flagValue(claudeLog(unlimited.dir).argv, "--max-turns"), undefined);
});

test("isolation: sends auto memory and Claude's sandbox off in the initialize settings", (t) => {
  const run = runContract(t);
  assert.equal(run.status, 0, run.stderr);
  const { initialize } = claudeLog(run.dir);
  assert.deepEqual(initialize.settings, { autoMemoryEnabled: false, sandbox: { enabled: false } });
});

test("isolation: sends the contract's system prompt and output schema", (t) => {
  const run = runContract(t);
  assert.equal(run.status, 0, run.stderr);
  const { argv, initialize } = claudeLog(run.dir);
  assert.equal(initialize.appendSystemPrompt, "# Rules\n\nFollow the rules.");
  assert.equal(initialize.excludeDynamicSections, true);
  assert.equal(initialize.systemPromptSnapshot, true);
  assert.equal(initialize.systemPrompt, undefined, "the preset prompt is Claude Code's own");
  assert.deepEqual(initialize.jsonSchema, SCHEMA);
  const session = "--session-id=6f9619ff-8b86-4d01-b42d-00cf4fc964ff";
  for (const arg of ["--model=claude-haiku-5-5", "--effort=low", session]) {
    assert.ok(argv.includes(arg), `${arg} in ${argv.join(" ")}`);
  }
});
