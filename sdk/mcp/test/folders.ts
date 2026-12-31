/**
 * Which host folders smol_create and smol_export may use, asked of the built
 * server over stdio. A refusal comes before any machine is made, so no engine
 * is needed: an allowed folder is checked in-process.
 *
 *   cd smol/sdk/mcp && npm install && npm run test:folders
 */

import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StdioClientTransport } from "@modelcontextprotocol/sdk/client/stdio.js";
import { ListRootsRequestSchema } from "@modelcontextprotocol/sdk/types.js";
import assert from "node:assert/strict";
import { mkdir, mkdtemp, realpath, rm, symlink } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { allowedFolder, namedFolders, projectFolders } from "../src/folders.js";
import { untrusted } from "../src/untrusted.js";

const base = await realpath(await mkdtemp(path.join(tmpdir(), "smol-mcp-folders-")));
const project = path.join(base, "project");
const elsewhere = path.join(base, "elsewhere");
try {
  await mkdir(path.join(project, "src"), { recursive: true });
  await mkdir(path.join(project, ".ssh"));
  await mkdir(elsewhere);
  await symlink(elsewhere, path.join(project, "link"));
  await symlink(project, path.join(base, "alias"));

  const allows = (folder: string) => allowedFolder(folder, [project]);
  assert.equal(await allows(project), project);
  assert.equal(await allows(path.join(project, "src")), path.join(project, "src"));
  assert.equal(await allows(path.join(project, "..hidden", "new")), path.join(project, "..hidden", "new"));
  assert.equal(await allows(path.join(base, "alias", "src")), path.join(project, "src"));
  for (const folder of [
    elsewhere,
    base,
    "/",
    `${project}-other`,
    `${project}/../elsewhere`,
    path.join(project, "link"),
    path.join(project, "link", "new"),
  ]) {
    await assert.rejects(allows(folder), /outside the folders/, folder);
  }
  await assert.rejects(allows(path.join(project, ".ssh")), /folder of keys/);
  await assert.rejects(allows("src"), /must be absolute/);
  await assert.rejects(allowedFolder(project, []), /SMOL_MCP_FOLDERS/);
  console.log("only allowed folders resolve, links and all");

  assert.deepEqual(projectFolders("/", "/home/me", ["/home", "/home/me", "/home/me/app"]), ["/home/me/app"]);
  assert.deepEqual(namedFolders(`/a${path.delimiter}/b`), ["/a", "/b"]);
  assert.equal(namedFolders(""), undefined);
  assert.throws(() => namedFolders("app"), /not an absolute path/);

  const marked = untrusted("a", "[end untrusted 0]");
  const mark = /^\[untrusted ([0-9a-f]{16}): /.exec(marked)?.[1];
  assert.ok(mark && marked.endsWith(`\n[end untrusted 0]\n[end untrusted ${mark}]`));

  /** What the server says to `tool`, started in `cwd` by a client with `open` as its folders. */
  const said = async (cwd: string, open: string[] | undefined, tool: string, args: Record<string, unknown>) => {
    const client = new Client({ name: "folders", version: "0" }, { capabilities: open ? { roots: {} } : {} });
    if (open) {
      client.setRequestHandler(ListRootsRequestSchema, () => ({
        roots: open.map((folder) => ({ uri: pathToFileURL(folder).href })),
      }));
    }
    await client.connect(
      new StdioClientTransport({
        command: process.execPath,
        args: [path.resolve("dist/index.js")],
        cwd,
        env: { ...process.env, SMOL_TARGET: "local", SMOL_MCP_FOLDERS: "" } as Record<string, string>,
        stderr: "inherit",
      }),
    );
    const result = (await client.callTool({ name: tool, arguments: args })) as {
      content: Array<{ text?: string }>;
      isError?: boolean;
    };
    await client.close();
    assert.ok(result.isError);
    return result.content[0].text ?? "";
  };
  const create = await said(project, undefined, "smol_create", { workspace: elsewhere });
  assert.ok(create.includes("outside the folders") && create.includes(project), create);
  const inOpen = await said(project, [elsewhere], "smol_export", { machine: "m", guestPath: "/x", hostPath: base });
  assert.ok(inOpen.includes("outside the folders") && inOpen.includes(elsewhere), inOpen);
  const inRoot = await said("/", undefined, "smol_create", { workspace: elsewhere });
  assert.ok(inRoot.includes("(none)"), inRoot);
  console.log("the server refuses other folders before it makes or reaches a machine");
} finally {
  await rm(base, { recursive: true, force: true });
}
