import type { McpSdkServerConfigWithInstance } from "@anthropic-ai/claude-agent-sdk";
import { z } from "zod";

import type { HubLink } from "./hub.js";
import type { Sdk } from "./sdk.js";

/** What a tool handler answers, as the SDK's `tool()` takes it. */
type CallToolResult = Awaited<ReturnType<Parameters<Sdk["tool"]>[3]>>;

/** The name of the Run's own MCP server; its tools are `mcp__eawf__<name>`. */
export const SERVER = "eawf";

/**
 * Returns a tool handler that forwards its arguments to the hub as one
 * `tool.call` of `operation` and answers with the hub's reply as JSON: the
 * operation's result, or the typed refusal marked as an error. The hub
 * socket is not visible inside the jail, so the worker's own channel
 * carries the call.
 *
 * @param link The hub's request channel.
 * @param operation The hub operation the tool calls.
 * @returns The handler.
 */
function forward(link: HubLink, operation: string) {
  return (params: Record<string, unknown>): Promise<CallToolResult> =>
    new Promise((settle) => {
      const id = link.request({ kind: "tool.call", operation, params }, (reply) => {
        // A judgement answers no tool call, so the call goes on waiting.
        if ("judgement" in reply) {
          return;
        }
        link.forget(id);
        if ("refusal" in reply) {
          settle({ content: [{ type: "text", text: JSON.stringify(reply.refusal) }], isError: true });
        } else {
          settle({ content: [{ type: "text", text: JSON.stringify(reply.result) }] });
        }
      });
    });
}

/**
 * Builds the Run's in-process MCP server, whose tools ask the hub to move
 * the jail's boundary.
 *
 * @param sdk The loaded Agent SDK.
 * @param link The hub's request channel.
 * @returns The server's entry for the `mcpServers` option.
 */
export function eawfServer(sdk: Sdk, link: HubLink): McpSdkServerConfigWithInstance {
  return sdk.createSdkMcpServer({
    name: SERVER,
    tools: [
      sdk.tool(
        "egress_request",
        "Ask the hub to open one host for this Run. The answer says whether it was granted.",
        {
          host: z.string().describe("The host name, without scheme or path."),
          port: z.number().int().describe("The TCP port."),
          purpose: z.string().describe("One sentence on why the Run needs the host."),
        },
        forward(link, "egress.request"),
      ),
      sdk.tool(
        "path_request",
        "Ask the hub for read access to one more path. The answer says whether it was granted.",
        {
          path: z.string().describe("The path to read."),
          purpose: z.string().describe("One sentence on why the Run needs the path."),
        },
        forward(link, "path.request"),
      ),
    ],
  });
}
