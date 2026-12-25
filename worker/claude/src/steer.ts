import type { Query, SDKResultMessage, SDKUserMessage } from "@anthropic-ai/claude-agent-sdk";
import { z } from "zod";

import type { HubToWorker, Refusal } from "./generated/HubToWorker.js";
import { hasReport } from "./report.js";

/** A control message of the hub: steer, interrupt or cancel. */
export type HubControl = Extract<HubToWorker, { kind: string }>;

/** The session methods steering drives. */
export type Steerable = Pick<Query, "close" | "interrupt" | "streamInput">;

const REFUSAL: z.ZodType<Refusal> = z.strictObject({
  denied: z.literal(true),
  reason: z.string(),
  remedy: z.string(),
  rule_id: z.string(),
  tier: z.number().int(),
});

/** The closed shapes of a hub line, as the generated `HubToWorker` names them. */
const HUB_LINE: z.ZodType<HubToWorker> = z.union([
  z.strictObject({ kind: z.literal("steer"), priority: z.enum(["next", "now"]), text: z.string() }),
  z.strictObject({ kind: z.literal("interrupt") }),
  z.strictObject({ kind: z.literal("cancel") }),
  z.strictObject({
    answer: z.number().int().nonnegative(),
    reply: z.union([
      z.strictObject({
        judgement: z.union([
          z.strictObject({ decision: z.enum(["allow", "review"]), rule_id: z.string() }),
          z.strictObject({ decision: z.literal("deny"), refusal: REFUSAL }),
        ]),
      }),
      z.strictObject({ result: z.unknown() }),
      z.strictObject({ refusal: REFUSAL }),
    ]),
  }),
]);

/**
 * Parses one line the hub wrote after the Run contract.
 *
 * @param line The line, without its line ending.
 * @returns The message, or none when the line is no JSON or has none of
 *   the protocol's shapes.
 */
export function parseHubLine(line: string): HubToWorker | undefined {
  let value: unknown;
  try {
    value = JSON.parse(line);
  } catch {
    return undefined;
  }
  // The parsed copy has its keys in the schema's order; the line's own value
  // reaches the agent as the hub wrote it.
  return HUB_LINE.safeParse(value).success ? (value as HubToWorker) : undefined;
}

/**
 * Builds a user message. A message without priority starts the session; a
 * steer's priority tells Claude Code when it reaches the agent.
 *
 * @param text The message.
 * @param priority When it reaches the agent, if it is a steer.
 * @returns The message.
 */
export function userMessage(text: string, priority?: "next" | "now"): SDKUserMessage {
  return {
    type: "user",
    message: { role: "user", content: text },
    parent_tool_use_id: null,
    ...(priority === undefined ? {} : { priority }),
  };
}

/**
 * Yields `first` and then waits for `end`. An input stream that ends makes
 * the SDK close Claude Code's input once the turn ends, so each stream the
 * session reads stays open until the Run is over.
 *
 * @param first The message to yield.
 * @param end Resolves when the Run is over.
 */
export async function* openStream(
  first: SDKUserMessage,
  end: Promise<void>,
): AsyncGenerator<SDKUserMessage> {
  yield first;
  await end;
}

/**
 * The `terminal_reason` values of a turn an interrupt cut off: while the
 * model replied, while a tool ran, and while the stop hooks ran.
 */
const CUT_REASONS: ReadonlySet<string | undefined> = new Set([
  "aborted_streaming",
  "aborted_tools",
  "stop_hook_prevented",
]);

/**
 * Carries the hub's control messages into a session, in the order they
 * arrive. Steer messages go through one input stream given to
 * `streamInput`; `now` interrupts the turn before its message is queued.
 */
export class Steering {
  private readonly queued: SDKUserMessage[] = [];
  private wake: (() => void) | undefined;
  private closed = false;
  private chain: Promise<void> = Promise.resolve();
  private interrupted = false;

  /**
   * @param session The session, which reads the steer stream from now on.
   */
  constructor(private readonly session: Steerable) {
    session.streamInput(this.stream()).catch((error: unknown) => {
      // A session that is over refuses a steer still on its way.
      if (!this.closed) {
        process.stderr.write(`worker-claude: steering failed: ${(error as Error).message}\n`);
      }
    });
  }

  private async *stream(): AsyncGenerator<SDKUserMessage> {
    while (!this.closed) {
      const message = this.queued.shift();
      if (message !== undefined) {
        yield message;
      } else {
        await new Promise<void>((resolve) => {
          this.wake = resolve;
        });
      }
    }
  }

  private queue(message: SDKUserMessage): void {
    this.queued.push(message);
    this.wake?.();
  }

  private async interrupt(): Promise<void> {
    // Set before the request goes out, as the turn's result may come before
    // the request's answer.
    this.interrupted = true;
    await this.session.interrupt();
  }

  /**
   * Applies one control message after those before it.
   *
   * @param message The message.
   * @returns Resolves once it is applied.
   * @throws When the SDK refuses the interrupt, as the SDK raised it.
   */
  control(message: HubControl): Promise<void> {
    const applied = this.chain.then(async () => {
      if (message.kind === "steer") {
        if (message.priority === "now") {
          await this.interrupt();
        }
        this.queue(userMessage(message.text, message.priority));
      } else if (message.kind === "interrupt") {
        await this.interrupt();
      } else {
        this.session.close();
      }
    });
    // A failed message is the caller's to report; the next still applies.
    this.chain = applied.catch(() => undefined);
    return applied;
  }

  /**
   * Tells whether a result ended a turn the hub interrupted, which is not
   * the Run's last, as the Run goes on with the next steer. The result
   * itself says so: Claude Code folds steers into a running turn and
   * answers an interrupt that finds no turn with no result, so neither
   * messages nor interrupts can be matched to results by counting.
   *
   * @param result The result.
   * @returns Whether an interrupt cut its turn off before it reported.
   */
  wasCut(result: SDKResultMessage): boolean {
    return this.interrupted && CUT_REASONS.has(result.terminal_reason) && !hasReport(result);
  }

  /** Ends the steer stream once the Run is over. */
  close(): void {
    this.closed = true;
    this.wake?.();
  }
}
