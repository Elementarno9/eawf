import type { Query, SDKUserMessage } from "@anthropic-ai/claude-agent-sdk";

import type { HubToWorker } from "./generated/HubToWorker.js";

/** A control message of the hub: steer, interrupt or cancel. */
export type HubControl = Extract<HubToWorker, { kind: string }>;

/** The session methods steering drives. */
export type Steerable = Pick<Query, "close" | "interrupt" | "streamInput">;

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
 * Carries the hub's control messages into a session, in the order they
 * arrive. Steer messages go through one input stream given to
 * `streamInput`; `now` interrupts the turn before its message is queued.
 */
export class Steering {
  private readonly queued: SDKUserMessage[] = [];
  private wake: (() => void) | undefined;
  private closed = false;
  private chain: Promise<void> = Promise.resolve();
  private interrupts = 0;

  /**
   * @param session The session, which reads the steer stream from now on.
   */
  constructor(private readonly session: Steerable) {
    void session.streamInput(this.stream());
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
    // Counted before the request goes out, as the turn's result may come
    // before the request's answer.
    this.interrupts += 1;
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
   * Called for each result: whether it ended a turn the hub interrupted,
   * which is not the Run's last, as the Run goes on with the next steer.
   * Each interrupt accounts for one result.
   *
   * @returns Whether the result is skipped.
   */
  takeInterrupted(): boolean {
    if (this.interrupts === 0) {
      return false;
    }
    this.interrupts -= 1;
    return true;
  }

  /** Ends the steer stream once the Run is over. */
  close(): void {
    this.closed = true;
    this.wake?.();
  }
}
