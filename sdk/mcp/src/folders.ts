/**
 * Which host folders the tools may touch. The model names the path, and what it
 * reads can steer it, so the person running the server decides: the folders in
 * SMOL_MCP_FOLDERS, or else the project the server was started in and the ones
 * the client says are open.
 */

import { realpath } from "node:fs/promises";
import path from "node:path";

/** Folders of keys, never shared when they are inside an allowed one. */
export const KEY_FOLDERS = [".ssh", ".aws", ".gnupg", ".kube", ".azure"];

const inside = (child: string, parent: string) => {
  const relative = path.relative(parent, child);
  return relative === "" || (!relative.startsWith(`..${path.sep}`) && relative !== ".." && !path.isAbsolute(relative));
};

/** `folder` with every link resolved; the parts that do not exist yet are kept as they are. */
async function resolved(folder: string): Promise<string> {
  try {
    return await realpath(folder);
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ENOENT" || path.dirname(folder) === folder) throw error;
    return path.join(await resolved(path.dirname(folder)), path.basename(folder));
  }
}

/**
 * The folders to allow when SMOL_MCP_FOLDERS names none. A desktop client starts
 * its servers in `/` or the home folder, which is no project: allowing it would
 * allow everything the person has.
 */
export function projectFolders(cwd: string, home: string, open: string[]): string[] {
  return [cwd, ...open].filter((folder) => !inside(home, folder));
}

/** `folder` resolved, if it is inside one of `allowed`; an error saying how to allow it otherwise. */
export async function allowedFolder(folder: string, allowed: string[]): Promise<string> {
  if (!path.isAbsolute(folder)) throw new Error(`the host path must be absolute: ${folder}`);
  // `a/../b` is what the system would open, not what it looks like.
  const target = await resolved(path.normalize(folder));
  const roots: string[] = [];
  for (const root of allowed) {
    // An allowed folder that is gone allows nothing.
    const real = await realpath(root).catch(() => undefined);
    if (real) roots.push(real);
  }
  const root = roots.find((candidate) => inside(target, candidate));
  if (!root) {
    throw new Error(
      `${target} is outside the folders this server may use (${roots.join(", ") || "none"}); ` +
        "the person running it can allow more with SMOL_MCP_FOLDERS",
    );
  }
  const keys = path.relative(root, target).split(path.sep).find((part) => KEY_FOLDERS.includes(part));
  if (keys) throw new Error(`${target} is in a folder of keys (${keys}), which is never shared with a machine`);
  return target;
}

/** SMOL_MCP_FOLDERS: folders apart from each other by the system's path separator. */
export function namedFolders(value: string | undefined): string[] | undefined {
  const folders = value?.split(path.delimiter).filter(Boolean);
  if (!folders?.length) return undefined;
  const relative = folders.find((folder) => !path.isAbsolute(folder));
  if (relative) throw new Error(`SMOL_MCP_FOLDERS: ${relative} is not an absolute path`);
  return folders;
}
