import type { EffortLevel, Options } from "@anthropic-ai/claude-agent-sdk";

/**
 * The jail's part of the SDK options, in the SDK's field names, as the hub
 * serializes it from the jail's Claude settings. Each field has the one
 * value that keeps Claude Code's own sandbox and every ambient setting out
 * of a jailed Run, so the contract is refused when it holds another.
 */
export interface JailOptions {
  /** Claude Code's own sandbox, off: the jail confines the Run. */
  sandbox: { enabled: false };
  /** No user, project or local settings file, hook or `CLAUDE.md`. */
  settingSources: [];
  /** Only the MCP servers the options name, never a `.mcp.json` one. */
  strictMcpConfig: true;
}

/**
 * The Run contract the hub writes as the first line of the worker's
 * standard input: everything the session needs that is not the protocol.
 */
export interface RunContract {
  /** The first user message of the session. */
  prompt: string;
  /** The session's working directory: the worktree or the Run home. */
  cwd: string;
  /** The `sessionId` of the Run record, a UUID. */
  session_id: string;
  /** The model the route resolved. */
  model: string;
  /** The effort the route resolved. */
  effort: EffortLevel;
  /** The rules projection appended to Claude Code's preset system prompt. */
  system_prompt_append: string;
  /** The JSON Schema of the `AgentReport` the session must return. */
  output_schema: Record<string, unknown>;
  /** The `claude` program the SDK starts. */
  claude_executable: string;
  /** The jail's part of the SDK options. */
  jail: JailOptions;
}

/** A Run contract line the worker cannot start a session from. */
export class ContractError extends Error {
  override name = "ContractError";
}

const EFFORTS: readonly string[] = ["low", "medium", "high", "xhigh", "max"];

const STRING_FIELDS = [
  "prompt",
  "cwd",
  "session_id",
  "model",
  "system_prompt_append",
  "claude_executable",
] as const;

const FIELDS: readonly string[] = [...STRING_FIELDS, "effort", "output_schema", "jail"];

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function hasOnlyKeys(value: Record<string, unknown>, keys: readonly string[]): boolean {
  const actual = Object.keys(value).sort();
  const expected = [...keys].sort();
  return actual.length === expected.length && actual.every((key, i) => key === expected[i]);
}

function isJailOptions(value: unknown): value is JailOptions {
  return (
    isObject(value) &&
    hasOnlyKeys(value, ["sandbox", "settingSources", "strictMcpConfig"]) &&
    isObject(value.sandbox) &&
    hasOnlyKeys(value.sandbox, ["enabled"]) &&
    value.sandbox.enabled === false &&
    Array.isArray(value.settingSources) &&
    value.settingSources.length === 0 &&
    value.strictMcpConfig === true
  );
}

/**
 * Parses the Run contract line. The line is closed like the protocol: a
 * missing, unknown or mistyped field refuses it.
 *
 * @param line The first line of standard input, without its line ending.
 * @returns The contract.
 * @throws {ContractError} When the line is not JSON or not a Run contract,
 *   naming the first field at fault.
 */
export function parseContract(line: string): RunContract {
  let value: unknown;
  try {
    value = JSON.parse(line);
  } catch (error) {
    throw new ContractError(`the Run contract is not JSON: ${(error as Error).message}`);
  }
  if (!isObject(value)) {
    throw new ContractError("the Run contract is not a JSON object");
  }
  const unknown = Object.keys(value).find((key) => !FIELDS.includes(key));
  if (unknown !== undefined) {
    throw new ContractError(`the Run contract has an unknown field ${unknown}`);
  }
  for (const field of STRING_FIELDS) {
    if (typeof value[field] !== "string") {
      throw new ContractError(`the Run contract field ${field} is not a string`);
    }
  }
  if (typeof value.effort !== "string" || !EFFORTS.includes(value.effort)) {
    throw new ContractError(`the Run contract field effort is not one of ${EFFORTS.join(", ")}`);
  }
  if (!isObject(value.output_schema)) {
    throw new ContractError("the Run contract field output_schema is not a JSON object");
  }
  if (!isJailOptions(value.jail)) {
    throw new ContractError(
      "the Run contract field jail is not " +
        "{sandbox: {enabled: false}, settingSources: [], strictMcpConfig: true}",
    );
  }
  return value as unknown as RunContract;
}

/**
 * Returns the options of the Run's `query()` call. The SDK loads user,
 * project and local settings and auto memory unless told otherwise, so
 * each is set off here: the jail's options turn off the settings files,
 * ambient MCP servers and Claude Code's sandbox, and the inline settings
 * turn off auto memory, which is on by default with no settings file
 * loaded. The inline settings travel in the initialize request, not on
 * the command line, where other users of the machine can read them.
 *
 * Permission mode `default` keeps every prompt with the worker; left
 * unset, Claude Code may start in `auto`, which approves calls by itself.
 *
 * @param contract The Run contract.
 * @returns The options.
 */
export function sessionOptions(contract: RunContract): Options {
  return {
    ...contract.jail,
    settings: { autoMemoryEnabled: false },
    settingsDelivery: "initialize",
    permissionMode: "default",
    systemPrompt: {
      type: "preset",
      preset: "claude_code",
      append: contract.system_prompt_append,
      excludeDynamicSections: true,
      snapshot: true,
    },
    outputFormat: { type: "json_schema", schema: contract.output_schema },
    cwd: contract.cwd,
    sessionId: contract.session_id,
    model: contract.model,
    effort: contract.effort,
    pathToClaudeCodeExecutable: contract.claude_executable,
  };
}
