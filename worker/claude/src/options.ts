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
  /** The first user message of a session that starts new. */
  prompt: string;
  /**
   * The user message a session that is resumed goes on with; `null` for a
   * `fresh` turn.
   */
  resume_prompt: string | null;
  /** The session's working directory: the worktree or the Run home. */
  cwd: string;
  /** The `sessionId` of the Run record, a UUID. */
  session_id: string;
  /**
   * How the session opens: `fresh` starts it under `session_id`, while
   * `resumed` and `salvage` go on with the one an earlier worker began.
   */
  turn: TurnKind;
  /** The model the route resolved. */
  model: string;
  /** The effort the route resolved. */
  effort: EffortLevel;
  /**
   * Every tool the session has, by built-in name, for a Run whose tools are
   * limited: a reviewer's reading tools, or none. `null` leaves Claude
   * Code's own list and the Run's eawf tools.
   */
  tools: string[] | null;
  /**
   * The turns the session may take, a turn being one model reply with its
   * tool calls; `null` means no limit.
   */
  max_turns: number | null;
  /** The rules projection appended to Claude Code's preset system prompt. */
  system_prompt_append: string;
  /** The JSON Schema of the `AgentReport` the session must return. */
  output_schema: Record<string, unknown>;
  /** The `claude` program the SDK starts. */
  claude_executable: string;
  /** The jail's part of the SDK options. */
  jail: JailOptions;
}

const TURNS = ["fresh", "resumed", "salvage"] as const;

/** The kind of a worker's turn, in the hub's words. */
export type TurnKind = (typeof TURNS)[number];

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

const FIELDS: readonly string[] = [
  ...STRING_FIELDS,
  "resume_prompt",
  "turn",
  "effort",
  "tools",
  "max_turns",
  "output_schema",
  "jail",
];

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function hasOnlyKeys(value: Record<string, unknown>, keys: readonly string[]): boolean {
  const actual = Object.keys(value).sort();
  const expected = [...keys].sort();
  return actual.length === expected.length && actual.every((key, i) => key === expected[i]);
}

function isToolList(value: unknown): value is string[] {
  return Array.isArray(value) && value.every((tool) => typeof tool === "string");
}

function isTurnLimit(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 1;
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
  if (!TURNS.some((turn) => turn === value.turn)) {
    throw new ContractError(`the Run contract field turn is not one of ${TURNS.join(", ")}`);
  }
  if (value.turn === "fresh" ? value.resume_prompt !== null : typeof value.resume_prompt !== "string") {
    throw new ContractError(
      "the Run contract field resume_prompt is not null for a fresh turn or a string for any other",
    );
  }
  if (typeof value.effort !== "string" || !EFFORTS.includes(value.effort)) {
    throw new ContractError(`the Run contract field effort is not one of ${EFFORTS.join(", ")}`);
  }
  if (value.tools !== null && !isToolList(value.tools)) {
    throw new ContractError("the Run contract field tools is not null or a list of tool names");
  }
  if (value.max_turns !== null && !isTurnLimit(value.max_turns)) {
    throw new ContractError("the Run contract field max_turns is not null or a whole number from 1");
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

/** The options that name the session a turn starts or resumes. */
export type SessionOptions = Pick<Options, "resume" | "sessionId">;

/**
 * Returns the options that name the session of the contract's turn. Claude
 * Code refuses to start a session under an id it has a transcript of, and to
 * resume one it has no message of. A `resumed` turn whose session is not
 * there starts a new one: it is under an id of Claude Code's own, as a
 * transcript without a message still holds the old id. A `salvage` turn has
 * nothing to report without its session, so it is left to fail.
 *
 * @param contract The Run contract.
 * @param exists Tells whether the home of the Run holds a session.
 * @returns The options.
 */
export async function sessionOf(
  contract: RunContract,
  exists: (session: string) => Promise<boolean>,
): Promise<SessionOptions> {
  const session = contract.session_id;
  if (contract.turn === "fresh") {
    return { sessionId: session };
  }
  return contract.turn === "salvage" || (await exists(session)) ? { resume: session } : {};
}

/**
 * Returns the first user message of the turn. A session that is resumed
 * holds the contract's prompt already, and any other needs it, also the one
 * a `resumed` turn starts in place of a missing session.
 *
 * @param contract The Run contract.
 * @param session The options that name the session, from `sessionOf`.
 * @returns The message.
 */
export function openingPrompt(contract: RunContract, session: SessionOptions): string {
  return session.resume === undefined
    ? contract.prompt
    : (contract.resume_prompt ?? contract.prompt);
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
 * The `tools` option names the built-in tools that exist in the session,
 * where `allowedTools` would only run some unasked and leave the rest there.
 * Claude Code adds the tool that returns the report to any list.
 *
 * Permission mode `default` keeps every prompt with the worker; left
 * unset, Claude Code may start in `auto`, which approves calls by itself.
 *
 * @param contract The Run contract.
 * @param session The options that name the session, from `sessionOf`.
 * @returns The options.
 */
export function sessionOptions(contract: RunContract, session: SessionOptions): Options {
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
    ...session,
    model: contract.model,
    effort: contract.effort,
    ...(contract.tools === null ? {} : { tools: contract.tools }),
    ...(contract.max_turns === null ? {} : { maxTurns: contract.max_turns }),
    pathToClaudeCodeExecutable: contract.claude_executable,
  };
}
