// Runs the bundled worker against a fake `claude` that keeps a transcript
// for each session and takes a session id by the rules of Claude Code
// 2.1.354, so these tests need `npm run build` first: `--session-id` is
// refused once a transcript of that id is there, even an empty one, and
// `--resume` while the home holds no transcript of that id with a message.
// The Agent SDK that looks for a session is the real one.

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { cpSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const BUNDLE = fileURLToPath(new URL("../dist/worker-claude.mjs", import.meta.url));
const PACKAGE = fileURLToPath(new URL("..", import.meta.url));

const SESSION = "6f9619ff-8b86-4d01-b42d-00cf4fc964ff";

const REPORT = {
  verdict: "pass-with-followups",
  criteria: [{ id: "c1", outcome: "not_attempted", evidence_refs: [] }],
  changed_paths: [],
  artifacts: [],
  followups: [],
  summary: "Stopped at the turn limit.",
};

// A session with tools ends at its turn limit; one without gives the report.
const FAKE_CLAUDE = `
import { randomUUID } from "node:crypto";
import { appendFileSync, existsSync, mkdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { createInterface } from "node:readline";
const argv = process.argv.slice(2);
const value = (flag) => {
  const at = argv.findIndex((arg) => arg === flag || arg.startsWith(flag + "="));
  return at < 0 ? undefined : argv[at] === flag ? argv[at + 1] : argv[at].slice(flag.length + 1);
};
const folder = join(process.env.CLAUDE_CONFIG_DIR, "projects", "a-worktree");
mkdirSync(folder, { recursive: true });
const file = (id) => join(folder, id + ".jsonl");
const [started, resumed] = [value("--session-id"), value("--resume")];
if (started !== undefined && existsSync(file(started))) {
  console.error("Error: Session ID " + started + " is already in use.");
  process.exit(1);
}
const write = (message) => process.stdout.write(JSON.stringify(message) + "\\n");
const session_id = resumed ?? started ?? randomUUID();
const held = existsSync(file(session_id)) ? readFileSync(file(session_id), "utf8") : "";
const usage = { input_tokens: 10, output_tokens: 5 };
if (resumed !== undefined && !held.includes('"type":"user"')) {
  const errors = ["No conversation found with session ID: " + resumed];
  write({ type: "result", subtype: "error_during_execution", is_error: true, num_turns: 0, errors, session_id, usage });
  process.exit(1);
}
for await (const line of createInterface({ input: process.stdin })) {
  const message = JSON.parse(line);
  if (message.type === "control_request" && message.request.subtype === "initialize") {
    const response = { account: { subscriptionType: "<plan>", apiProvider: "firstParty" }, settings_applied: true, pid: process.pid };
    write({ type: "control_response", response: { subtype: "success", request_id: message.request_id, response } });
  } else if (message.type === "user") {
    appendFileSync(file(session_id), JSON.stringify({
      parentUuid: null, isSidechain: false, type: "user", message: message.message, uuid: randomUUID(),
      timestamp: new Date().toISOString(), sessionId: session_id, cwd: process.cwd(),
    }) + "\\n");
    write({ type: "system", subtype: "init", session_id, claude_code_version: "2.1.354", model: "m", tools: [] });
    const reply = { role: "assistant", content: [{ type: "text", text: "Working." }], usage };
    write({ type: "assistant", message: reply, session_id });
    const end = value("--tools") === ""
      ? { subtype: "success", is_error: false, result: "", structured_output: ${JSON.stringify(REPORT)} }
      : { subtype: "error_max_turns", is_error: true, errors: ["Reached maximum number of turns (2)"] };
    write({ type: "result", num_turns: 2, session_id, usage, ...end });
  }
}
`;

// A folder with the fake claude and an empty home, removed when `t` ends.
function stage(t) {
  const dir = mkdtempSync(join(tmpdir(), "worker-claude-session-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  writeFileSync(join(dir, "claude.mjs"), FAKE_CLAUDE);
  mkdirSync(join(dir, "home"));
  return dir;
}

const PACKET = "Implement the change.";
const GO_ON = "Continue where you stopped.";

// Plays `turn` of the session in the home folder `home` of `dir`. Returns
// the session ids of its messages, and the report or none.
function play(dir, turn, home = "home") {
  const contract = {
    prompt: PACKET,
    resume_prompt: turn === "resumed" || turn === "salvage" ? GO_ON : null,
    cwd: dir,
    session_id: SESSION,
    turn,
    model: "claude-haiku-5-5",
    effort: "low",
    tools: turn === "salvage" ? [] : null,
    max_turns: 2,
    system_prompt_append: "",
    output_schema: { type: "object" },
    claude_executable: join(dir, "claude.mjs"),
    jail: { sandbox: { enabled: false }, settingSources: [], strictMcpConfig: true },
  };
  const run = spawnSync(process.execPath, [BUNDLE, "--sdk-dir", PACKAGE], {
    input: `${JSON.stringify(contract)}\n`,
    encoding: "utf8",
    env: { ...process.env, HOME: join(dir, home), CLAUDE_CONFIG_DIR: join(dir, home) },
  });
  const lines = run.stdout
    .split("\n")
    .filter((line) => line !== "")
    .map((line) => JSON.parse(line));
  const sessions = [...new Set(lines.flatMap((line) => line.payload?.session_id ?? []))];
  return { ...run, sessions, report: lines.find((line) => line.kind === "report")?.report };
}

const transcripts = (dir, home = "home") => join(dir, home, "projects", "a-worktree");

// The texts the user sent in the session `id`, in order.
function sent(dir, id, home) {
  return readFileSync(join(transcripts(dir, home), `${id}.jsonl`), "utf8")
    .split("\n")
    .filter((line) => line.includes('"type":"user"'))
    .map((line) => [JSON.parse(line).message.content].flat().map((part) => part.text ?? part).join(""));
}

test("session: a salvage turn resumes the session its turn limit cut and reports", (t) => {
  const dir = stage(t);
  const cut = play(dir, "fresh");
  assert.equal(cut.status, 1, cut.stderr);
  assert.match(cut.stderr, /result error_max_turns/);
  assert.deepEqual(cut.sessions, [SESSION]);

  const salvage = play(dir, "salvage");
  assert.equal(salvage.status, 0, salvage.stderr);
  assert.deepEqual(salvage.sessions, [SESSION], "the session keeps its id");
  assert.deepEqual(salvage.report, REPORT);
  assert.deepEqual(sent(dir, SESSION), [PACKET, GO_ON]);
});

test("session: a resumed turn finds its session in the home it was moved to", (t) => {
  const dir = stage(t);
  play(dir, "fresh");
  cpSync(join(dir, "home"), join(dir, "moved"), { recursive: true });
  assert.deepEqual(play(dir, "resumed", "moved").sessions, [SESSION]);
  assert.deepEqual(sent(dir, SESSION, "moved"), [PACKET, GO_ON]);
});

test("session: a resumed turn without its session starts a new one with the whole prompt", (t) => {
  for (const held of [undefined, "", '{"type":"queue-operation"}\n']) {
    const dir = stage(t);
    if (held !== undefined) {
      mkdirSync(transcripts(dir), { recursive: true });
      writeFileSync(join(transcripts(dir), `${SESSION}.jsonl`), held);
    }
    const run = play(dir, "resumed");
    assert.match(run.stderr, /result error_max_turns/, "the session worked");
    assert.equal(run.sessions.length, 1);
    assert.notEqual(run.sessions[0], SESSION);
    assert.ok(readdirSync(transcripts(dir)).includes(`${run.sessions[0]}.jsonl`));
    assert.deepEqual(sent(dir, run.sessions[0]), [PACKET]);
  }
});

test("session: a salvage turn without its session ends with status 1 and no report", (t) => {
  const run = play(stage(t), "salvage");
  assert.equal(run.status, 1);
  assert.equal(run.report, undefined);
});

test("session: a contract without the kind of its turn is refused", (t) => {
  for (const turn of [undefined, "again"]) {
    const run = play(stage(t), turn);
    assert.equal(run.status, 2);
    assert.match(run.stderr, /field turn is not one of fresh, resumed, salvage/);
  }
});
