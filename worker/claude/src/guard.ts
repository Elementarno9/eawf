import { createHash } from "node:crypto";
import { homedir, tmpdir } from "node:os";
import { basename, isAbsolute, relative, resolve } from "node:path";

import type {
  CanUseTool,
  HookCallbackMatcher,
  HookJSONOutput,
  PermissionResult,
} from "@anthropic-ai/claude-agent-sdk";

import type { Refusal } from "./generated/HubToWorker.js";
import type { HubLink } from "./hub.js";

/** How long a call waits for the hub's judgement before it is refused. */
const JUDGE_TIMEOUT_MS = 30_000;

/** The refusal of a call the hub did not judge within `JUDGE_TIMEOUT_MS`. */
const JUDGE_TIMEOUT_REFUSAL: Refusal = {
  denied: true,
  rule_id: "eawf.guard.judge-timeout",
  tier: 1,
  reason: "the hub gave no judgement on this call within 30 seconds, so the call is refused",
  remedy: "the hub did not answer; retry the call once, then report",
};

/** The class a call outside tier 0 is judged under. */
export interface Crossing {
  /** The action class, named after the rule that decides it. */
  class: string;
  /** The host class or path class the call targets. */
  target_class: string;
}

/**
 * The tool that returns the report, which Claude Code adds to the tools of
 * a session with an output schema.
 */
const REPORT_TOOL = "StructuredOutput";

/** The class of a call the worker cannot judge, which the hub refuses. */
const UNJUDGED: Crossing = { class: "guard.unjudged", target_class: "none" };

/**
 * Tools that run unjudged whatever their input: they act inside the Run,
 * or, for reads and web fetches, the jail and the egress proxy enforce
 * the boundary themselves.
 */
const INSIDE_TOOLS: ReadonlySet<string> = new Set([
  "Agent",
  "Task",
  "TodoWrite",
  REPORT_TOOL,
  "ToolSearch",
  "Read",
  "Glob",
  "Grep",
  "LS",
  "NotebookRead",
  "WebFetch",
  "WebSearch",
]);

/** Tools that write the path their input names. */
const WRITE_TOOLS: ReadonlySet<string> = new Set(["Edit", "MultiEdit", "Write", "NotebookEdit"]);

/** Tools whose `command` input is a shell line. */
const SHELL_TOOLS: ReadonlySet<string> = new Set(["Bash", "PowerShell"]);

/** The shells whose `-c` script is classed as the command it runs. */
const SHELLS: ReadonlySet<string> = new Set(["bash", "dash", "sh", "zsh"]);

/**
 * The programs that run the command after their own options, each with the
 * options that take the next word as their value.
 */
const WRAPPERS: ReadonlyMap<string, readonly string[]> = new Map([
  ["command", []],
  ["env", ["-u", "--unset", "-C", "--chdir"]],
  ["exec", ["-a"]],
  ["nohup", []],
]);

/** The git options before the subcommand that take the next word as their value. */
const GIT_VALUE_OPTIONS: readonly string[] = ["-C", "-c", "--git-dir", "--work-tree", "--namespace"];

/** The git subcommands that write an object or a ref. */
const GIT_WRITES: ReadonlySet<string> = new Set([
  "add",
  "am",
  "branch",
  "cherry-pick",
  "commit",
  "merge",
  "rebase",
  "revert",
  "stash",
  "tag",
]);

/** The git subcommands whose hooks `--no-verify` skips. */
const GIT_HOOKED: ReadonlySet<string> = new Set(["commit", "merge", "push"]);

const PRIVILEGE_TOOLS: ReadonlySet<string> = new Set(["sudo", "su", "doas", "pkexec"]);

const CONTAINER_TOOLS: ReadonlySet<string> = new Set(["docker", "podman", "nerdctl", "systemd-run"]);

const PACKAGE_TOOLS: ReadonlySet<string> = new Set(["cargo", "npm", "uv"]);

/** Whether `path`, resolved against `cwd`, lies in one of `roots`. */
function insideAny(path: string, cwd: string, roots: readonly string[]): boolean {
  const target = resolve(cwd, path);
  return roots.some((root) => {
    const rest = relative(root, target);
    return rest === "" || (!rest.startsWith("..") && !isAbsolute(rest));
  });
}

/**
 * Returns `words` from the first that is no option; an option in
 * `valued` takes the next word with it.
 */
function afterOptions(words: readonly string[], valued: readonly string[]): readonly string[] {
  let at = 0;
  while (words[at]?.startsWith("-")) {
    at += valued.includes(words[at] ?? "") ? 2 : 1;
  }
  return words.slice(at);
}

/**
 * Returns the words of the script a shell's arguments give with `-c`,
 * alone or among other flags as in `-lc`; none when they name no script.
 */
function shellScript(args: readonly string[]): readonly string[] {
  let at = 0;
  let script = false;
  for (let word = args[at]; word?.startsWith("-"); word = args[at]) {
    const flags = word.startsWith("--") ? "" : word;
    script ||= flags.includes("c");
    // `-o` takes an option's name, as in `-euo pipefail`.
    at += flags.endsWith("o") ? 2 : 1;
  }
  return script ? args.slice(at) : [];
}

/**
 * Classifies one simple command, its words already split, by its program
 * and first argument. A wrapper such as `env`, and a shell's `-c` script,
 * is classified as the command it runs.
 */
function classifyCommand(words: readonly string[]): Crossing | undefined {
  let at = 0;
  while (at < words.length && /^[A-Za-z_][A-Za-z0-9_]*=/.test(words[at] ?? "")) {
    at += 1;
  }
  const program = basename(words[at] ?? "");
  const args = words.slice(at + 1);
  const valued = WRAPPERS.get(program);
  if (valued !== undefined) {
    // `command -v` and `-V` name the program and do not run it.
    if (program === "command" && /^-p?[vV]$/.test(args[0] ?? "")) {
      return undefined;
    }
    return classifyCommand(afterOptions(args, valued));
  }
  if (SHELLS.has(program)) {
    return classifyCommand(shellScript(args));
  }
  if (PRIVILEGE_TOOLS.has(program)) {
    return { class: "proc.privilege", target_class: "system" };
  }
  if (CONTAINER_TOOLS.has(program)) {
    return { class: "proc.container", target_class: "system" };
  }
  if (PACKAGE_TOOLS.has(program) && args[0] === "publish") {
    return { class: "git.publish", target_class: "registry" };
  }
  if (program !== "git") {
    return undefined;
  }
  const [subcommand = "", ...rest] = afterOptions(args, GIT_VALUE_OPTIONS);
  const noVerify = rest.includes("--no-verify") || (subcommand === "commit" && rest.includes("-n"));
  if (GIT_HOOKED.has(subcommand) && noVerify) {
    return { class: "guard.hook_bypass", target_class: "git_local" };
  }
  if (subcommand === "push") {
    return { class: "git.publish", target_class: "git_remote" };
  }
  // `git branch` alone, or with only listing flags, reads.
  if (subcommand === "branch" && rest.every((arg) => arg.startsWith("-") && arg !== "-d" && arg !== "-D")) {
    return undefined;
  }
  if (GIT_WRITES.has(subcommand)) {
    return { class: "git.write", target_class: "git_local" };
  }
  return undefined;
}

/**
 * Classifies a shell line by the first crossing among its simple
 * commands. The split is lexical, on `;`, `&`, `|` and line ends, with
 * quotes taken off: a line the split misreads still runs inside the jail,
 * which enforces the boundary.
 */
function classifyShell(line: string): Crossing | undefined {
  for (const command of line.split(/[;&|\n]+/)) {
    const words = command
      .trim()
      .split(/\s+/)
      .filter((word) => word !== "")
      .map((word) => word.replace(/^["']|["']$/g, ""));
    const crossing = classifyCommand(words);
    if (crossing !== undefined) {
      return crossing;
    }
  }
  return undefined;
}

/**
 * Classifies one tool call with the worker's compiled table: tool name,
 * path class and command family. Each class is a row id of the shared
 * rule table, which the hub judges by; a tool the table does not know is
 * sent as `guard.unjudged`, which the hub refuses, and so is one the
 * session was not given.
 *
 * @param tool The tool's name.
 * @param input The call's input.
 * @param cwd The session's working directory, the Run's workspace.
 * @param offered Every tool the session has, or `null` when none is left out.
 * @returns The crossing, or none for a tier 0 call, which runs unjudged.
 */
export function classify(
  tool: string,
  input: Record<string, unknown>,
  cwd: string,
  offered: readonly string[] | null,
): Crossing | undefined {
  if (offered !== null && tool !== REPORT_TOOL && !offered.includes(tool)) {
    return UNJUDGED;
  }
  if (INSIDE_TOOLS.has(tool) || tool.startsWith("mcp__eawf__")) {
    return undefined;
  }
  if (WRITE_TOOLS.has(tool)) {
    const named = input.file_path ?? input.notebook_path;
    const path = typeof named === "string" ? named : cwd;
    if (insideAny(path, cwd, [cwd, homedir(), tmpdir()])) {
      return undefined;
    }
    return { class: "fs.outside_writable", target_class: "outside" };
  }
  if (SHELL_TOOLS.has(tool)) {
    return typeof input.command === "string" ? classifyShell(input.command) : undefined;
  }
  return UNJUDGED;
}

/**
 * Returns `sha256:` and the lowercase hex SHA-256 of the call's input as
 * JSON, which lets the hub match a repeated call without seeing it.
 */
function inputDigest(input: Record<string, unknown>): string {
  return `sha256:${createHash("sha256").update(JSON.stringify(input)).digest("hex")}`;
}

/** The outcome of a judged call: the rule that allowed it, or the refusal. */
type Outcome = { allow: string } | { deny: Refusal };

/**
 * Sends `guard.judge` for one crossing call and waits for the hub's
 * judgement. `review` is an answer, so it stops the timer: the call then
 * waits, with no limit, for the reviewer's `allow` or `deny`, which the hub
 * sends under the same id. A reply that is no judgement leaves the call
 * waiting.
 *
 * @param link The hub's request channel.
 * @param run The Run key.
 * @param tool The tool's name.
 * @param crossing The call's class.
 * @param input The call's input.
 * @param signal Aborted when the SDK drops the call, which ends the wait;
 *   a call dropped already is not sent.
 * @returns The outcome; `JUDGE_TIMEOUT_REFUSAL` when no judgement came
 *   within `JUDGE_TIMEOUT_MS` or the call was dropped.
 */
function judge(
  link: HubLink,
  run: string,
  tool: string,
  crossing: Crossing,
  input: Record<string, unknown>,
  signal: AbortSignal,
): Promise<Outcome> {
  // An aborted signal fires no more events, so the wait would never end.
  if (signal.aborted) {
    return Promise.resolve({ deny: JUDGE_TIMEOUT_REFUSAL });
  }
  return new Promise((settle) => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    const finish = (outcome: Outcome): void => {
      clearTimeout(timer);
      link.forget(id);
      signal.removeEventListener("abort", onAbort);
      settle(outcome);
    };
    // The SDK sends no answer for a dropped call, so the outcome only
    // ends the wait and clears the timer.
    const onAbort = (): void => finish({ deny: JUDGE_TIMEOUT_REFUSAL });
    const id = link.request(
      { kind: "guard.judge", run, tool, ...crossing, input_digest: inputDigest(input) },
      (reply) => {
        if (!("judgement" in reply)) {
          return;
        }
        const { judgement } = reply;
        if (judgement.decision === "allow") {
          finish({ allow: judgement.rule_id });
        } else if (judgement.decision === "deny") {
          finish({ deny: judgement.refusal });
        } else {
          clearTimeout(timer);
        }
      },
    );
    timer = setTimeout(() => finish({ deny: JUDGE_TIMEOUT_REFUSAL }), JUDGE_TIMEOUT_MS);
    signal.addEventListener("abort", onAbort, { once: true });
  });
}

/** The two check points the guard gives the session's options. */
export interface Guard {
  /** The permission prompt callback. */
  canUseTool: CanUseTool;
  /** The in-process `PreToolUse` hook, which sees every tool call. */
  preToolUse: HookCallbackMatcher;
}

/**
 * Builds the guard of one Run. Both check points classify the call: a
 * tier 0 call runs without a word to the hub, and any other is judged by
 * it. The hook leaves a tier 0 call to Claude Code's own permission check,
 * which asks `canUseTool` only for calls that need approval; a refusal
 * reaches the agent as the typed refusal's JSON.
 *
 * @param link The hub's request channel.
 * @param run The Run key.
 * @param cwd The session's working directory, the Run's workspace.
 * @param offered Every tool the session has, or `null` when none is left out.
 * @returns The guard.
 */
export function guard(
  link: HubLink,
  run: string,
  cwd: string,
  offered: readonly string[] | null,
): Guard {
  const canUseTool: CanUseTool = async (tool, input, { signal }): Promise<PermissionResult> => {
    const crossing = classify(tool, input, cwd, offered);
    if (crossing === undefined) {
      return { behavior: "allow" };
    }
    const outcome = await judge(link, run, tool, crossing, input, signal);
    if ("allow" in outcome) {
      return { behavior: "allow" };
    }
    return { behavior: "deny", message: JSON.stringify(outcome.deny) };
  };
  const hook = async (
    hookInput: Parameters<HookCallbackMatcher["hooks"][number]>[0],
    _toolUseId: string | undefined,
    { signal }: { signal: AbortSignal },
  ): Promise<HookJSONOutput> => {
    if (hookInput.hook_event_name !== "PreToolUse") {
      return {};
    }
    const input = hookInput.tool_input as Record<string, unknown>;
    const crossing = classify(hookInput.tool_name, input, cwd, offered);
    if (crossing === undefined) {
      return {};
    }
    const outcome = await judge(link, run, hookInput.tool_name, crossing, input, signal);
    return {
      hookSpecificOutput: {
        hookEventName: "PreToolUse",
        ...("allow" in outcome
          ? { permissionDecision: "allow", permissionDecisionReason: outcome.allow }
          : { permissionDecision: "deny", permissionDecisionReason: JSON.stringify(outcome.deny) }),
      },
    };
  };
  return { canUseTool, preToolUse: { hooks: [hook] } };
}
