/** Managed agents against a mock control plane. */
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { AgentClient, SmolError } from "../index";

let failures = 0;
function check(label: string, actual: unknown, expected: unknown): void {
  const [a, e] = [JSON.stringify(actual), JSON.stringify(expected)];
  const ok = a === e;
  console.log(`${ok ? "ok  " : "FAIL"} ${label}${ok ? "" : `: got ${a}, want ${e}`}`);
  if (!ok) failures++;
}

/** The answers one route gives, in order; the last one repeats. */
type Answer = [status: number, body?: unknown];
const routes = new Map<string, Answer[]>();

const server = createServer((req, res) => {
  const url = new URL(req.url ?? "/", "http://mock");
  const route = `${req.method} ${url.pathname.replace("/v1/", "")}`;
  const answers = routes.get(route) ?? [[404, { code: "not_found" }]];
  const answer = answers.length > 1 ? answers.shift()! : answers[0]!;
  res.writeHead(answer[0], { "content-type": "application/json" });
  res.end(answer[1] === undefined ? undefined : JSON.stringify(answer[1]));
});

function mock(answers: Record<string, Answer[]>): void {
  routes.clear();
  for (const [route, list] of Object.entries(answers)) routes.set(route, list);
}

async function refusal(run: Promise<unknown>): Promise<SmolError> {
  try {
    await run;
  } catch (error) {
    if (error instanceof SmolError) return error;
    throw error;
  }
  throw new Error("the call was not refused");
}

async function publishing(agents: AgentClient): Promise<void> {
  const version = (status: string, more: object = {}) => ({ version: 2, status, current: false, ...more });
  mock({
    "POST agent-series/support/versions": [[202, version("building")]],
    "GET agent-series/support/versions/2": [
      [200, version("building")],
      [200, version("ready")],
      [200, version("ready", { current: true })],
    ],
  });
  const published = await agents.series.publish("support", { harness: "claude-code" });
  check("a published version is current when publish returns", published.current, true);

  mock({
    "POST agent-series/support/versions": [[202, version("building")]],
    "GET agent-series/support/versions/2": [
      [200, version("failed", { error: "setup exited 1: npm: not found" })],
    ],
  });
  const failed = await refusal(agents.series.publish("support", { setup: "npm ci" }));
  check(
    "a build that fails throws with its output",
    [failed.code, failed.detail],
    ["BUILD_FAILED", "setup exited 1: npm: not found"],
  );
}

async function main(): Promise<void> {
  await new Promise<void>((r) => server.listen(0, "127.0.0.1", () => r()));
  const baseUrl = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  const agents = new AgentClient({ baseUrl, apiKey: "smk_test123" });
  await publishing(agents);
  server.close();
  if (failures > 0) process.exit(1);
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
