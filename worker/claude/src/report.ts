import type {
  AccountInfo,
  SDKAssistantMessage,
  SDKMessage,
  SDKResultMessage,
} from "@anthropic-ai/claude-agent-sdk";

import type { AgentReport } from "./generated/AgentReport.js";
import type { WorkerToHub } from "./generated/WorkerToHub.js";

/** The worker protocol version this worker speaks. */
const PROTOCOL = "1.0";

/** The `hello` message of the worker protocol. */
type Hello = Extract<WorkerToHub, { kind: "hello" }>;

/** The login names of `hello`'s `auth_source`. */
type AuthSource = Hello["auth_source"];

/** The prompt cache lifetimes of `hello`'s `cache_ttl`. */
export type CacheTtl = Hello["cache_ttl"];

/** A session that ended without the structured output a report needs. */
export class NoReportError extends Error {
  override name = "NoReportError";
}

/**
 * Maps the account Claude Code reports to the login the Run used. A plan
 * login stored by `/login` carries a `subscriptionType` and no
 * `tokenSource`; an API key outranks a plan login stored beside it, so
 * `apiKeySource` is read first; any credential that is neither, such as a
 * bearer token or a cloud provider, is `third_party`, which never equals a
 * configured login. No usable login at all is `none`.
 *
 * @param account What `accountInfo()` returned.
 * @returns The login.
 */
function authSource(account: AccountInfo): AuthSource {
  if (account.apiProvider !== undefined && account.apiProvider !== "firstParty") {
    return "third_party";
  }
  if (account.apiKeySource !== undefined && account.apiKeySource !== "none") { // pragma: allowlist secret
    return "api_key";
  }
  if (account.tokenSource === "claude.ai" || account.tokenSource === "CLAUDE_CODE_OAUTH_TOKEN") {
    return "subscription";
  }
  if (account.tokenSource === undefined && account.subscriptionType !== undefined) {
    return "subscription";
  }
  return account.tokenSource === "none" ? "none" : "third_party";
}

/**
 * Returns the prompt cache lifetime a model reply applied, from the bucket
 * its cache write went to. A reply that wrote no cache shows none, which
 * reads as the API default of five minutes.
 *
 * @param reply The session's first model reply.
 * @returns The lifetime.
 */
export function cacheTtl(reply: SDKAssistantMessage): CacheTtl {
  const written = reply.message.usage.cache_creation?.ephemeral_1h_input_tokens ?? 0;
  return written > 0 ? "1h" : "5m";
}

/** What `hello` reports, gathered from the session. */
export interface HelloFacts {
  /** The account of the initialize answer. */
  account: AccountInfo;
  /** The Claude Code version of the session's `system/init` message. */
  cliVersion: string;
  /** The model of the session's `system/init` message. */
  model: string;
  /** The effort the Run contract asked for; Claude Code does not echo it. */
  effort: string;
  /** The version of the loaded Agent SDK. */
  sdkVersion: string;
  /** The prompt cache lifetime applied. */
  cacheTtl: CacheTtl;
}

/**
 * Builds the `hello` message.
 *
 * @param facts What the session showed.
 * @returns The message.
 */
export function hello(facts: HelloFacts): Hello {
  return {
    kind: "hello",
    protocol: PROTOCOL,
    effort_applied: facts.effort,
    model_applied: facts.model,
    sdk_version: facts.sdkVersion,
    cli_version: facts.cliVersion,
    auth_source: authSource(facts.account),
    cache_ttl: facts.cacheTtl,
  };
}

/**
 * Wraps one SDK message, forwarded whole, as an `event` message.
 *
 * @param message The SDK message.
 * @returns The message.
 */
export function event(message: SDKMessage): WorkerToHub {
  return { kind: "event", payload: message as unknown as Record<string, unknown> };
}

/** A session result that carries the structured output a report needs. */
type ReportingResult = Extract<SDKResultMessage, { subtype: "success" }>;

/**
 * Tells whether a result carries the structured output a report needs.
 *
 * @param result The result message.
 * @returns Whether `report` can build the report from it.
 */
export function hasReport(result: SDKResultMessage): result is ReportingResult {
  return result.subtype === "success" && result.structured_output !== undefined;
}

/**
 * Builds the `report` message from the session's result. The structured
 * output is forwarded as Claude Code returned it: the hub parses the
 * report against the closed `AgentReport` model, so the worker adds no
 * second check that could disagree with it.
 *
 * @param result The session's result message.
 * @returns The message.
 * @throws {NoReportError} When the result is an error or carries no
 *   structured output, naming the result's subtype.
 */
export function report(result: SDKResultMessage): WorkerToHub {
  if (!hasReport(result)) {
    throw new NoReportError(
      `the session ended without a structured report (result ${result.subtype})`,
    );
  }
  return { kind: "report", report: result.structured_output as AgentReport };
}
