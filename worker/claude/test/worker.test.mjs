// Runs the bundled worker, so these tests need `npm run build` first.

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const BUNDLE = fileURLToPath(new URL("../dist/worker-claude.mjs", import.meta.url));

function worker(...args) {
  return spawnSync(process.execPath, [BUNDLE, ...args], { encoding: "utf8" });
}

// An empty folder, removed when test `t` ends.
function emptyDir(t) {
  const dir = mkdtempSync(join(tmpdir(), "worker-claude-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

// A folder laid out as `npm ci` lays out the SDK, holding a stand-in entry
// module that announces itself on stdout when imported.
function standInSdk(t) {
  const dir = emptyDir(t);
  const sdk = join(dir, "node_modules", "@anthropic-ai", "claude-agent-sdk");
  mkdirSync(sdk, { recursive: true });
  writeFileSync(join(sdk, "sdk.mjs"), 'process.stdout.write("stand-in sdk loaded\\n");\n');
  return dir;
}

test("loads the Agent SDK from --sdk-dir", (t) => {
  const run = worker("--sdk-dir", standInSdk(t));
  assert.equal(run.stderr, "");
  assert.equal(run.stdout, "stand-in sdk loaded\n");
  assert.equal(run.status, 0);
});

test("refuses to start without --sdk-dir", () => {
  const run = worker();
  assert.equal(run.status, 2);
  assert.match(run.stderr, /--sdk-dir is required/);
  assert.equal(run.stdout, "");
});

test("reports an --sdk-dir that holds no Agent SDK", (t) => {
  const run = worker("--sdk-dir", emptyDir(t));
  assert.equal(run.status, 1);
  assert.match(run.stderr, /cannot load the Agent SDK from /);
  assert.equal(run.stdout, "");
});
