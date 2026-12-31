/**
 * What every tool tells a client about its effects, read from the built server
 * over stdio. A client decides from these when to ask the person first, so a
 * tool added without them, or with others, fails here. No engine needed.
 *
 *   cd smol/sdk/mcp && npm install && npm run test:tools
 */

import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StdioClientTransport } from "@modelcontextprotocol/sdk/client/stdio.js";
import assert from "node:assert/strict";
import path from "node:path";

const hints = (readOnlyHint: boolean, destructiveHint: boolean, idempotentHint: boolean) => ({
  readOnlyHint,
  destructiveHint,
  idempotentHint,
});

const expected = {
  smol_branch: hints(false, false, false),
  smol_checkpoint: hints(false, false, false),
  smol_create: hints(false, false, false),
  smol_credentials: hints(false, true, true),
  smol_delete: hints(false, true, true),
  smol_exec: hints(false, true, false),
  smol_export: hints(false, true, false),
  smol_list: hints(true, false, true),
  smol_publish_port: hints(false, false, false),
  smol_read_file: hints(false, false, true),
  smol_restore: hints(false, false, false),
  smol_set_network: hints(false, true, true),
  smol_unpublish_port: hints(false, true, true),
  smol_write_file: hints(false, true, true),
};

async function offered(env: Record<string, string> = {}) {
  const client = new Client({ name: "tools", version: "0" });
  await client.connect(
    new StdioClientTransport({
      command: process.execPath,
      args: [path.resolve("dist/index.js")],
      env: { ...process.env, ...env } as Record<string, string>,
      stderr: "inherit",
    }),
  );
  const { tools } = await client.listTools();
  await client.close();
  return tools;
}

const tools = await offered();
assert.deepEqual(Object.fromEntries(tools.map((t) => [t.name, t.annotations])), expected);
console.log(`${tools.length} tools state the expected hints`);

const some = await offered({ SMOL_MCP_TOOLS: "smol_create, smol_exec" });
assert.deepEqual(some.map((t) => t.name).sort(), ["smol_create", "smol_exec"]);
console.log("only the tools named in SMOL_MCP_TOOLS are offered");
