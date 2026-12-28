// The worker-claude entry point: `worker-claude --sdk-dir <folder>`, with
// the Run contract as the first line of standard input.
//
// Exit status 2 means the arguments or the Run contract were wrong; 1 means
// the Agent SDK could not be loaded or the session ended without a report.
// Standard input closing before a contract arrives is the hub cancelling
// the Run before it started, which exits 0 with nothing written. Each
// failure is reported on stderr.
//
// Every later line of standard input is a hub message: an answer to a
// worker request, or a control message for the session.

import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { parseArgs } from "node:util";

import type { Query, SDKMessage, SDKResultMessage, SDKSystemMessage } from "@anthropic-ai/claude-agent-sdk";

import type { WorkerToHub } from "./generated/WorkerToHub.js";
import { guard } from "./guard.js";
import { HubLink } from "./hub.js";
import {
  ContractError,
  openingPrompt,
  parseContract,
  sessionOf,
  sessionOptions,
  type RunContract,
} from "./options.js";
import { NoReportError, cacheTtl, event, hello, report, type CacheTtl } from "./report.js";
import { loadSdk, type Sdk } from "./sdk.js";
import { Steering, openStream, parseHubLine, userMessage } from "./steer.js";
import { SERVER, eawfServer } from "./tools.js";

const USAGE = "usage: worker-claude --sdk-dir <folder>";

function fail(message: string, status: number): never {
  process.stderr.write(`worker-claude: ${message}\n`);
  process.exit(status);
}

function write(message: WorkerToHub): void {
  process.stdout.write(`${JSON.stringify(message)}\n`);
}

const input = createInterface({ input: process.stdin });
const lines = input[Symbol.asyncIterator]();

/**
 * Passes each hub line after the contract to the session until standard
 * input closes or the reader is closed. A line that is no hub message is
 * reported on stderr and ignored.
 */
async function readHub(link: HubLink, steering: Steering): Promise<void> {
  for (let next = await lines.next(); next.done !== true; next = await lines.next()) {
    const message = parseHubLine(next.value);
    if (message === undefined) {
      process.stderr.write("worker-claude: ignored a hub line that is no control message or answer\n");
    } else if ("answer" in message) {
      link.answer(message);
    } else {
      steering.control(message).catch((error: unknown) => {
        process.stderr.write(`worker-claude: ${message.kind} failed: ${(error as Error).message}\n`);
      });
    }
  }
}

/**
 * Runs the Run's session and writes `hello`, one `event` per SDK message
 * and the `report`. `hello` waits for the first model reply, whose usage
 * shows the cache lifetime applied, so the messages before it are held and
 * written after it. Every tool call passes the guard; the session reads
 * its input as streams that stay open until the Run's last result, so the
 * hub can steer and interrupt it. A result that ends an interrupted turn
 * is not the last.
 *
 * @param sdk The loaded Agent SDK.
 * @param sdkVersion Its package version, which `hello` reports.
 * @param contract The Run contract.
 * @param run The Run key, which `guard.judge` names.
 * @returns The exit status: 0 once the report is written, 1 when the
 *   session ended without one.
 * @throws When the SDK fails the session, as the SDK raised it.
 */
async function runSession(
  sdk: Sdk,
  sdkVersion: string,
  contract: RunContract,
  run: string,
): Promise<number> {
  const link = new HubLink(write);
  const checks = guard(link, run, contract.cwd, contract.tools);
  const named = await sessionOf(
    contract,
    async (id) => (await sdk.getSessionInfo(id)) !== undefined,
  );
  let endRun = (): void => undefined;
  const over = new Promise<void>((resolve) => {
    endRun = resolve;
  });
  const session = sdk.query({
    prompt: openStream(userMessage(openingPrompt(contract, named)), over),
    options: {
      ...sessionOptions(contract, named),
      canUseTool: checks.canUseTool,
      hooks: { PreToolUse: [checks.preToolUse] },
      // The `tools` option limits built-in tools only, and a Run with a list
      // has no other tool.
      mcpServers: contract.tools === null ? { [SERVER]: eawfServer(sdk, link) } : {},
    },
  });
  const steering = new Steering(session);
  void readHub(link, steering);
  try {
    return await relay(session, sdkVersion, contract, steering, link);
  } finally {
    steering.close();
    endRun();
    input.close();
  }
}

/**
 * Writes the session's messages to the hub as `runSession` describes.
 *
 * @param session The running session.
 * @param sdkVersion The Agent SDK version, which `hello` reports.
 * @param contract The Run contract.
 * @param steering The session's steering, which tells an interrupted
 *   turn's result from the last.
 * @param link The hub's request channel, opened once `hello` is written.
 * @returns The exit status of `runSession`.
 */
async function relay(
  session: Query,
  sdkVersion: string,
  contract: RunContract,
  steering: Steering,
  link: HubLink,
): Promise<number> {
  const held: SDKMessage[] = [];
  let init: SDKSystemMessage | undefined;
  let helloSent = false;
  for await (const message of session) {
    if (message.type === "system" && message.subtype === "init") {
      init = message;
    }
    if (!helloSent) {
      let ttl: CacheTtl | undefined;
      if (message.type === "assistant") {
        ttl = cacheTtl(message);
      } else if (message.type === "result") {
        ttl = "5m";
      }
      if (ttl === undefined) {
        held.push(message);
        continue;
      }
      if (init === undefined) {
        process.stderr.write("worker-claude: the session sent no system/init message\n");
        return 1;
      }
      write(
        hello({
          account: await session.accountInfo(),
          cliVersion: init.claude_code_version,
          model: init.model,
          effort: contract.effort,
          sdkVersion,
          cacheTtl: ttl,
        }),
      );
      helloSent = true;
      held.forEach((heldMessage) => write(event(heldMessage)));
      link.open();
    }
    write(event(message));
    if (message.type === "result" && !steering.wasCut(message)) {
      // Leaving the loop waits for the session to clean up, which a late
      // hub message may disturb, so the report goes out before that.
      steering.close();
      return writeReport(message);
    }
  }
  process.stderr.write("worker-claude: the session ended without a result\n");
  return 1;
}

/**
 * Writes the `report` of the Run's last result, or says on stderr why it
 * holds none.
 *
 * @param result The result.
 * @returns The exit status of `runSession`.
 */
function writeReport(result: SDKResultMessage): number {
  try {
    write(report(result));
  } catch (error) {
    if (error instanceof NoReportError) {
      process.stderr.write(`worker-claude: ${error.message}\n`);
      return 1;
    }
    throw error;
  }
  return 0;
}

let sdkDir: string | undefined;
try {
  sdkDir = parseArgs({ options: { "sdk-dir": { type: "string" } } }).values["sdk-dir"];
} catch (error) {
  fail(`${(error as Error).message}\n${USAGE}`, 2);
}
if (sdkDir === undefined) {
  fail(`--sdk-dir is required\n${USAGE}`, 2);
}

let sdk: Sdk;
try {
  sdk = await loadSdk(sdkDir);
} catch (error) {
  fail(`cannot load the Agent SDK from ${sdkDir}: ${(error as Error).message}`, 1);
}

const first = await lines.next();
if (first.done !== true) {
  const line = first.value;
  let contract: RunContract;
  try {
    contract = parseContract(line);
  } catch (error) {
    if (error instanceof ContractError) {
      fail(error.message, 2);
    }
    throw error;
  }
  const manifest = join(sdkDir, "node_modules", "@anthropic-ai", "claude-agent-sdk", "package.json");
  const { version } = JSON.parse(await readFile(manifest, "utf8")) as { version: string };
  // The hub sets EAWF_RUN for every Run; a guard request without it fails
  // the hub's parse of the line.
  const run = process.env.EAWF_RUN ?? "";
  // A write to the hub's pipe may still be pending here, and exiting would
  // drop it, so the status is set and the process ends by itself.
  process.exitCode = await runSession(sdk, version, contract, run);
}
