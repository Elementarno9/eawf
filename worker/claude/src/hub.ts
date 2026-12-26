import type { HubAnswer } from "./generated/HubToWorker.js";
import type { WorkerToHub } from "./generated/WorkerToHub.js";

type GuardJudge = Extract<WorkerToHub, { kind: "guard.judge" }>;
type ToolCall = Extract<WorkerToHub, { kind: "tool.call" }>;

/** A worker request without its id, which the link assigns. */
export type HubRequest = Omit<GuardJudge, "id"> | Omit<ToolCall, "id">;

/** The body of one hub answer. */
export type Reply = HubAnswer["reply"];

/**
 * The worker's end of the request channel to the hub: each request gets an
 * id unique within the Run, and each answer goes to the request whose id
 * it repeats. The hub refuses any line before `hello`, and the SDK may ask
 * for a permission before `hello` is out, so requests are held until
 * `open` is called.
 */
export class HubLink {
  private next = 1;
  private readonly pending = new Map<number, (reply: Reply) => void>();
  private held: WorkerToHub[] | undefined = [];

  /**
   * @param write Writes one message to the hub.
   */
  constructor(private readonly write: (message: WorkerToHub) => void) {}

  /**
   * Writes `request` with a fresh id.
   *
   * @param request The request.
   * @param onReply Called with every answer carrying the id until
   *   `forget` is called with it.
   * @returns The id.
   */
  request(request: HubRequest, onReply: (reply: Reply) => void): number {
    const id = this.next;
    this.next += 1;
    this.pending.set(id, onReply);
    const message: WorkerToHub = { ...request, id };
    if (this.held === undefined) {
      this.write(message);
    } else {
      this.held.push(message);
    }
    return id;
  }

  /** Writes the held requests, and each later one at once; call it once `hello` is written. */
  open(): void {
    const held = this.held ?? [];
    this.held = undefined;
    held.forEach(this.write);
  }

  /**
   * Stops passing answers to a request; a later answer is dropped.
   *
   * @param id The request's id.
   */
  forget(id: number): void {
    this.pending.delete(id);
  }

  /**
   * Passes one answer to its request. An answer to a request already
   * decided, such as one the timeout refused, is dropped.
   *
   * @param answer The answer line.
   */
  answer(answer: HubAnswer): void {
    this.pending.get(answer.answer)?.(answer.reply);
  }
}
