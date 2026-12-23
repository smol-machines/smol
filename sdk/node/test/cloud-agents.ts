/** Managed agents against a mock control plane that cuts streams off, refuses
 *  while a session is busy, and retires sessions. */
import { createServer, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import { AgentClient, SmolError, type AgentTurnEvent } from "../index";

let failures = 0;
function check(label: string, actual: unknown, expected: unknown): void {
  const [a, e] = [JSON.stringify(actual), JSON.stringify(expected)];
  const ok = a === e;
  console.log(`${ok ? "ok  " : "FAIL"} ${label}${ok ? "" : `: got ${a}, want ${e}`}`);
  if (!ok) failures++;
}

/** The answers one route gives, in order; the last one repeats. */
type Answer = [status: number, body?: unknown] | ((res: ServerResponse) => void);
const routes = new Map<string, Answer[]>();
let calls: { call: string; body: any; key: string | undefined }[] = [];

const server = createServer(async (req, res) => {
  const chunks: Buffer[] = [];
  for await (const chunk of req) chunks.push(chunk as Buffer);
  const url = new URL(req.url ?? "/", "http://mock");
  const route = `${req.method} ${url.pathname.replace("/v1/", "")}`;
  calls.push({
    call: `${route}${url.search}`,
    body: chunks.length ? JSON.parse(Buffer.concat(chunks).toString()) : undefined,
    key: req.headers["idempotency-key"] as string | undefined,
  });
  const answers = routes.get(route) ?? [[404, { code: "not_found" }]];
  const answer = answers.length > 1 ? answers.shift()! : answers[0]!;
  if (typeof answer === "function") return answer(res);
  res.writeHead(answer[0], { "content-type": "application/json" });
  res.end(answer[1] === undefined ? undefined : JSON.stringify(answer[1]));
});

function mock(answers: Record<string, Answer[]>): void {
  routes.clear();
  calls = [];
  for (const [route, list] of Object.entries(answers)) routes.set(route, list);
}

const frame = (event: string, id: string, data: unknown) =>
  `event: ${event}\nid: ${id}\ndata: ${JSON.stringify(data)}\n\n`;

/** Drops the connection of the stream left `open`. */
let cutOff = (): void => {};

/** A stream of `text` that then closes, or stays open until `cutOff`: a client may drop what it had not read. */
const stream = (text: string, open = false): Answer => (res) => {
  res.writeHead(200, { "content-type": "text/event-stream" });
  cutOff = () => void res.destroy();
  res.write(text, () => open || res.end());
};

const session = (status: string, more: object = {}) => ({
  name: "s", harness: "command", status, series: "support", turns: [], createdAt: "t", ...more,
});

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

async function turns(agents: AgentClient): Promise<void> {
  const text = (t: string) => ({ type: "text", text: t });
  const done = { index: 1, status: "done", result: "abc", checkpointed: true };
  mock({
    "POST agents/s/turns": [[503, { code: "unavailable" }], [202, { turn: 1 }]],
    "GET agents/s/turns/1/events": [
      stream(frame("event", "0", text("a")) + frame("event", "1", text("b")) + "event: event\nid: 2\ndata: {", true),
      stream(": keep-alive\n\nevent: error\ndata: read failed\n\n"),
      stream(frame("event", "2", text("c\u2028")) + "event: done\nid: 3\ndata: {"),
      stream(frame("done", "2", done)),
    ],
  });
  const items: AgentTurnEvent[] = [];
  for await (const item of agents.stream("s", "hi")) if (items.push(item) === 2) cutOff();
  check(
    "a turn's stream cut off three times gives every event once, then the turn",
    items.map((i) => (i.kind === "event" ? (i.event as { text: string }).text : i.turn.result)),
    ["a", "b", "c\u2028", "abc"],
  );
  check(
    "each reconnect asks only for what came after the last event",
    calls.filter((c) => c.call.startsWith("GET")).map((c) => c.call.split("?")[1]),
    [undefined, "after=1", "after=1", "after=2"],
  );
  const posts = calls.filter((c) => c.call.startsWith("POST"));
  check(
    "a prompt whose answer was lost is sent again as the same turn",
    [posts.length, posts[0]!.key !== undefined, posts[0]!.key === posts[1]!.key],
    [2, true, true],
  );

  const pending = { reason: "machine_error", recoveryPending: true };
  mock({
    "POST agents/s/turns": [[409, { code: "machine_error", ...pending }], [202, { turn: 4 }]],
    "GET agents/s": [
      [200, session("failed", pending)],
      [404, { code: "not_found" }],
      [200, session("starting")],
      [404, { code: "not_found" }],
      [200, session("ready")],
    ],
    "GET agents/s/turns/4/events": [stream(frame("done", "0", { ...done, index: 4 }))],
  });
  check("a prompt sent while recovery is pending waits for it", (await agents.send("s", "hi")).index, 4);

  const next = [{ action: "delete", method: "DELETE", path: "/v1/agents/s" }];
  mock({
    "POST agents/s/turns": [
      [409, { detail: "session 's' is not ready", reason: "version_retired", message: "its version was replaced", next }],
    ],
    "GET agents/s": [[200, session("retired")]],
  });
  const retired = await refusal(agents.send("s", "hi"));
  check(
    "a retired session is told apart from a busy one, with the reason in words",
    [retired.code, retired.reason, retired.detail, retired.next, retired.status],
    ["RETIRED", "version_retired", "its version was replaced", next, 409],
  );
}

async function following(agents: AgentClient): Promise<void> {
  const event = (turn: number, seq: number, at: string) =>
    frame("event", `${turn}:${seq}:${at}`, { turn, seq, event: { type: "text", text: at } });
  const done = (turn: number, at: string) => frame("done", `${turn}:done:${at}`, { index: turn });
  mock({
    "GET agents/s/events": [
      stream(event(1, 0, "t1:00Z") + done(1, "t1:00Z") + event(2, 0, "t2:00Z"), true),
      // Turn 2 was rewound and sent again, so the server starts over.
      stream(event(1, 0, "t1:00Z") + done(1, "t1:00Z") + event(2, 0, "t3:00Z") + done(2, "t3:00Z")),
      [404, { code: "not_found" }],
    ],
  });
  const ids: string[] = [];
  for await (const item of agents.events("s")) if (item.kind !== "session" && ids.push(item.id) === 3) cutOff();
  check(
    "following a session across a rewind repeats nothing and misses nothing",
    ids,
    ["1:0:t1:00Z", "1:done:t1:00Z", "2:0:t2:00Z", "2:0:t3:00Z", "2:done:t3:00Z"],
  );
}

async function lifecycle(agents: AgentClient): Promise<void> {
  const made = () => calls.filter((c) => !c.call.startsWith("GET")).map((c) => c.call);
  mock({
    "DELETE agents/s": [[409, { code: "conflict" }], [409, { code: "conflict" }], [204]],
    "GET agents/s": [[200, session("turning", { runningTurn: 3 })], [404, { code: "not_found" }]],
    "POST agents/s/turns/3/cancel": [[204]],
  });
  await agents.end("s");
  check(
    "ending a busy session stops its turn first and deletes it once its name answers",
    made(),
    ["DELETE agents/s", "POST agents/s/turns/3/cancel", "DELETE agents/s", "DELETE agents/s"],
  );

  mock({
    "GET agents/s": [[200, session("interrupted", { turns: [{ index: 0, status: "done" }, { index: 1, status: "interrupted" }] })]],
    "POST agents/s/turns/1/cancel": [[204]],
  });
  await agents.cancel("s");
  check("cancel ends the turn an interrupted session was cut off in", made(), ["POST agents/s/turns/1/cancel"]);

  const gone = { action: "delete", method: "DELETE", path: "/v1/agents/s" };
  const cases: [string, object, string | undefined, string[]][] = [
    [
      "recover continues from the turn the session offers",
      session("failed", { next: [{ action: "recover", method: "POST", path: "/v1/agents/s/branch", turn: 2 }, gone] }),
      undefined,
      ["POST agents/s/branch"],
    ],
    [
      "recover starts over when no turn finished",
      session("failed", { next: [gone], turns: [{ index: 0, status: "interrupted" }] }),
      undefined,
      ["DELETE agents/s", "POST agents"],
    ],
    [
      "recover keeps a session whose finished turns have no checkpoint",
      session("failed", { message: "no recovery offered", next: [gone], turns: [{ index: 0, status: "done" }] }),
      "no recovery offered",
      [],
    ],
    [
      "recover leaves a working session alone",
      session("ready", { next: [{ action: "turn", method: "POST", path: "/v1/agents/s/turns" }, gone] }),
      "there is nothing to recover",
      [],
    ],
  ];
  for (const [label, before, refused, expected] of cases) {
    mock({
      "GET agents/s": [[200, before]],
      "POST agents/s/branch": [[201, session("ready", { name: "s-r1" })]],
      "DELETE agents/s": [[204]],
      "POST agents": [[202, session("ready")]],
    });
    const error = refused === undefined ? await agents.recover("s") && undefined : await refusal(agents.recover("s"));
    check(label, [made(), error?.detail], [expected, refused]);
  }
  const cut = session("interrupted", { turns: [{ index: 3, status: "running" }] });
  mock({
    "GET agents/s": [[200, cut], [200, cut], [200, cases[0]![1]]],
    "POST agents/s/turns/3/cancel": [[204]],
    "POST agents/s/branch": [[201, session("ready")]],
  });
  await agents.recover("s");
  check("recover ends an interrupted turn first", made(), ["POST agents/s/turns/3/cancel", "POST agents/s/branch"]);
  mock({
    "GET agents/s": [[200, cut], [200, cut], [200, session("ready")]],
    "POST agents/s/turns/3/cancel": [[204]],
  });
  check("recover returns a session its cancel made ready", (await agents.recover("s")).status, "ready");
  const names: [string, string][] = [
    ["s", "s-r1"],
    ["s-r1-failed-agt-0123456789abcdef0123456789abcdef", "s-r2"],
    ["u".repeat(48), `${"u".repeat(45)}-r1`],
  ];
  for (const [name, expected] of names) {
    mock({
      [`GET agents/${name}`]: [[200, { ...cases[0]![1], name }]],
      [`POST agents/${name}/branch`]: [[201, session("ready")]],
    });
    await agents.recover(name);
    check("a recovered session's name is new and one the server takes", calls[1]?.body, { name: expected, turn: 2 });
  }
  const kept = "s-failed-agt-0123456789abcdef0123456789abcdef";
  mock({ [`GET agents/${kept}`]: [[200, session("failed", { name: kept, next: [gone] })]] });
  await refusal(agents.restart(kept));
  check("a kept failed session, whose name cannot start, is not deleted", made(), []);
}

async function pendingRecovery(agents: AgentClient): Promise<void> {
  const cases: [string, () => Promise<unknown>, string[]][] = [
    ["restart waits for a pending recovery before it deletes", () => agents.restart("s"), ["DELETE agents/s", "POST agents"]],
    ["recover returns the session automatic recovery made", () => agents.recover("s"), []],
  ];
  for (const [label, run, expected] of cases) {
    mock({
      "GET agents/s": [[200, session("failed", { recoveryPending: true })], [200, session("ready")]],
      "DELETE agents/s": [[204]],
      "POST agents": [[202, session("ready")]],
    });
    await run();
    const [first, second, ...rest] = calls.map((c) => c.call);
    check(label, [first, second, rest], ["GET agents/s", "GET agents/s", expected]);
  }
}

async function main(): Promise<void> {
  await new Promise<void>((r) => server.listen(0, "127.0.0.1", () => r()));
  const baseUrl = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  const agents = new AgentClient({ baseUrl, apiKey: "smk_test123" });
  await publishing(agents);
  await lifecycle(agents);
  await pendingRecovery(agents);
  await turns(agents);
  await following(agents);
  server.close();
  if (failures > 0) process.exit(1);
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
