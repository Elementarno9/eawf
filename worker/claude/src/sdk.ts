import { join } from "node:path";
import { pathToFileURL } from "node:url";

/** The Agent SDK module the worker drives. */
export type Sdk = typeof import("@anthropic-ai/claude-agent-sdk");

/**
 * Loads the Agent SDK from the folder `npm ci` filled from the shipped
 * lockfile. ES modules ignore NODE_PATH, and the jail passes no variable
 * that could name the folder, so the hub passes it as `--sdk-dir` and the
 * SDK's entry module is imported by its file URL.
 *
 * @param sdkDir The SDK folder, holding `node_modules/@anthropic-ai/claude-agent-sdk`.
 * @returns The SDK module.
 * @throws When the folder holds no loadable SDK entry module.
 */
export async function loadSdk(sdkDir: string): Promise<Sdk> {
  const entry = join(sdkDir, "node_modules", "@anthropic-ai", "claude-agent-sdk", "sdk.mjs");
  return (await import(pathToFileURL(entry).href)) as Sdk;
}
