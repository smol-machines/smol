/**
 * Cloud-transport test against a localhost mock of the smolfleet `/v1` API.
 *
 * Verifies the CloudTransport wiring — request paths, Bearer auth, JSON/byte
 * round-trips, and capability gating — WITHOUT needing the real cloud.
 *
 *   npx tsx test/cloud-mock.ts
 */

import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { inspect } from "node:util";
import { CacheDisk, Filesystem, Machine, Volume, NotSupportedError, SmolError } from "../index";

let passed = 0;
let failed = 0;
const check = (label: string, ok: boolean, detail = "") => {
  if (ok) {
    passed++;
    console.log(`  ✓ ${label}`);
  } else {
    failed++;
    console.error(`  ✗ ${label}${detail ? ` — ${detail}` : ""}`);
  }
};

// --- in-memory mock cloud ---
const seen: any = { auth: null, execBody: null, execBodies: [] as any[], lifecycle: [] as string[] };
// Whether the mock control plane echoes a per-command `user` (a current one
// does; one that predates the field silently drops it and echoes nothing).
let echoUser = true;
const files = new Map<string, Buffer>();
// m1's published ports as the control plane stores them: the node picks host ports.
let m1Ports: { port: number; hostPort: number }[] = [];
const readinessGets: Record<string, number> = {};

function readinessResponse(id: string, readyAfter: number, state = "started") {
  readinessGets[id] = (readinessGets[id] ?? 0) + 1;
  return {
    id,
    state,
    ready: readinessGets[id] >= readyAfter,
    readyAt:
      readinessGets[id] >= readyAfter ? "2026-07-22T20:01:41.152Z" : null,
  };
}

function readBody(req: any): Promise<Buffer> {
  return new Promise((resolve) => {
    const chunks: Buffer[] = [];
    req.on("data", (c: Buffer) => chunks.push(c));
    req.on("end", () => resolve(Buffer.concat(chunks)));
  });
}

const server = createServer(async (req, res) => {
  const url = req.url ?? "";
  const method = req.method ?? "GET";
  seen.auth = req.headers["authorization"] ?? seen.auth;
  // The real control plane sets x-request-id on every response; mirror it so the
  // SDK's error-message surfacing can be asserted.
  res.setHeader("x-request-id", "req-test-abc");
  const json = (code: number, obj: unknown) => {
    res.writeHead(code, { "content-type": "application/json" });
    res.end(JSON.stringify(obj));
  };

  if (method === "PUT" && url.startsWith("/v1/credentials/")) {
    seen.credentialPuts = seen.credentialPuts ?? [];
    seen.credentialPuts.push({
      name: decodeURIComponent(url.slice("/v1/credentials/".length)),
      body: JSON.parse((await readBody(req)).toString() || "{}"),
    });
    return json(200, { name: "notion", envVar: "NOTION_API_KEY", hosts: [], createdAt: "", updatedAt: "" });
  }
  const cacheDiskInfo = (version: number) => ({
    id: "cdisk-1",
    name: "deps",
    sizeGb: 20,
    mountPath: "/cache",
    latestVersion: version,
    versions: [{ version, sizeBytes: 262144, sha256: "ab".repeat(32), createdAt: "" }],
    createdAt: "",
  });
  const volumeInfo = { id: "vol-1", name: "pgdata", nodeId: "", sizeGb: 20, status: "available", createdAt: "", durability: "durable" };
  if (url.startsWith("/v1/filesystems") || url.startsWith("/v1/volumes")) {
    const raw = (await readBody(req)).toString();
    seen.storage = [...(seen.storage ?? []), raw ? `${method} ${url} ${raw}` : `${method} ${url}`];
    if (url === "/v1/filesystems/busy") return json(503, { status: 503, code: "unavailable", detail: "try again" });
    if (method === "GET") {
      if (url === "/v1/filesystems") {
        return json(200, [{ name: "project", storedBytes: 42, retentionDays: 30, shared: true }]);
      }
      return json(200, url === "/v1/volumes" ? [volumeInfo] : volumeInfo);
    }
    if (method === "POST" && url === "/v1/volumes") return json(200, volumeInfo);
    // Creating a filesystem and both deletes answer with no body.
    res.statusCode = method === "POST" ? 201 : url.startsWith("/v1/filesystems") ? 202 : 204;
    return res.end();
  }
  if (method === "POST" && url === "/v1/cache-disks") {
    seen.cacheDiskCreate = JSON.parse((await readBody(req)).toString() || "{}");
    return json(201, cacheDiskInfo(0));
  }
  if (method === "GET" && url === "/v1/cache-disks") {
    return json(200, { cacheDisks: [cacheDiskInfo(0)] });
  }
  if (method === "GET" && url.startsWith("/v1/cache-disks/")) {
    seen.cacheDiskGet = decodeURIComponent(url.slice("/v1/cache-disks/".length));
    return json(200, cacheDiskInfo(0));
  }
  if (method === "DELETE" && url.startsWith("/v1/cache-disks/")) {
    seen.cacheDiskDelete = decodeURIComponent(url.slice("/v1/cache-disks/".length));
    res.statusCode = 204;
    return res.end();
  }
  if (method === "POST" && /^\/v1\/machines\/[^/]+\/cache-disk\/publish$/.test(url)) {
    seen.cacheDiskPublish = url;
    return json(200, { cacheDisk: cacheDiskInfo(1), version: cacheDiskInfo(1).versions[0] });
  }
  if (method === "POST" && url === "/v1/machines") {
    seen.createBody = JSON.parse((await readBody(req)).toString() || "{}");
    return json(200, { id: "m1", name: "cloud-test", state: "created" });
  }
  if (method === "POST" && url.startsWith("/v1/machines/m1/start")) {
    seen.startUrl = url;
    seen.lifecycle.push(`${method} ${url}`);
    return json(200, { state: "started", ready: false });
  }
  if (method === "POST" && url === "/v1/machines/m1/branches") {
    seen.forkBody = JSON.parse((await readBody(req)).toString() || "{}");
    if (seen.forkBody.name === "legacy-branch") {
      seen.newBranchReturned404 = true;
      return json(404, { code: "NOT_FOUND", error: "route not found" });
    }
    return json(201, {
      id: "m2",
      name: seen.forkBody.name ?? "clone",
      state: "started",
      source: { type: "image", reference: "alpine" },
      resources: { cpus: 2, memoryMb: 1024 },
      network: { mode: "open" },
      env: {},
      ephemeral: false,
      ports: seen.forkBody.ports ?? [],
    });
  }
  if (method === "POST" && url === "/v1/machines/m1/fork") {
    seen.legacyForkBody = JSON.parse((await readBody(req)).toString() || "{}");
    return json(201, {
      id: "m2",
      name: seen.legacyForkBody.name,
      state: "started",
      source: { type: "image", reference: "alpine" },
      resources: { cpus: 2, memoryMb: 1024 },
      network: { mode: "open" },
      env: {},
      ephemeral: false,
      ports: seen.legacyForkBody.ports ?? [],
    });
  }
  if (method === "POST" && url === "/v1/machines/m1/checkpoints") {
    seen.checkpointCreate = true;
    return json(201, {
      id: "ckpt-1",
      machineId: "m1",
      status: "available",
      sizeBytes: 4096,
      arch: "amd64",
      createdAt: "2026-08-26T00:00:00Z",
      downloadUrl: "/v1/checkpoints/ckpt-1/download",
    });
  }
  if (method === "GET" && url === "/v1/machines/m1/checkpoints") {
    return json(200, [{
      id: "ckpt-1",
      machineId: "m1",
      status: "available",
      sizeBytes: 4096,
      arch: "amd64",
      createdAt: "2026-08-26T00:00:00Z",
      downloadUrl: "/v1/checkpoints/ckpt-1/download",
    }]);
  }
  if (method === "POST" && url === "/v1/checkpoints") {
    seen.uploadBody = JSON.parse((await readBody(req)).toString() || "{}");
    const base = `http://${req.headers.host}`;
    return json(201, {
      checkpoint: { id: "ckpt-up", machineId: "", status: "uploading", sizeBytes: seen.uploadBody.sizeBytes, arch: "", createdAt: "2026-10-04T00:00:00Z" },
      partSizeBytes: 6,
      uploadUrls: [`${base}/upload/1`, `${base}/upload/2`],
      expiresAt: "2026-10-04T06:00:00Z",
    });
  }
  if (method === "PUT" && url.startsWith("/upload/")) {
    seen.uploadAuth = req.headers["authorization"] ?? null;
    files.set(url, await readBody(req));
    res.writeHead(200);
    return res.end();
  }
  if (method === "POST" && url === "/v1/checkpoints/ckpt-up/complete") {
    seen.uploaded = Buffer.concat([files.get("/upload/1") ?? Buffer.alloc(0), files.get("/upload/2") ?? Buffer.alloc(0)]);
    return json(200, { id: "ckpt-up", machineId: "", status: "available", sizeBytes: seen.uploaded.length, arch: "arm64", createdAt: "2026-10-04T00:00:00Z" });
  }
  if (method === "POST" && url === "/v1/checkpoints/ckpt-up/restore") {
    seen.uploadRestoreBody = JSON.parse((await readBody(req)).toString() || "{}");
    return json(201, { id: "m-restored", name: seen.uploadRestoreBody.name, state: "stopped" });
  }
  if (method === "POST" && url === "/v1/checkpoints/ckpt-1/restore") {
    seen.restoreBody = JSON.parse((await readBody(req)).toString() || "{}");
    return json(201, { id: "m-restored", name: seen.restoreBody.name, state: "stopped" });
  }
  if (method === "POST" && url === "/v1/machines/m-restored/start?waitReady=true") {
    return json(200, { id: "m-restored", state: "started" });
  }
  if (method === "POST" && url === "/v1/machines/m1/port-links") {
    seen.portLinksPosts = (seen.portLinksPosts ?? 0) + 1;
    return json(200, { urls: { "3000": "https://p3000-tok.apps.example", "8080": "https://p8080-tok.apps.example" } });
  }
  if (method === "DELETE" && url === "/v1/machines/m1/port-links") {
    seen.portLinksRevoked = true;
    res.writeHead(204);
    return res.end();
  }
  if (method === "POST" && url === "/v1/machines/m1/resize") {
    seen.resizeBody = JSON.parse((await readBody(req)).toString() || "{}");
    return json(200, {
      id: "m1",
      name: "golden",
      state: "started",
      resources: {
        cpus: seen.resizeBody.cpus ?? 2,
        memoryMb: seen.resizeBody.memoryMb ?? 1024,
        diskGb: seen.resizeBody.diskGb ?? null,
      },
      ports: [],
    });
  }
  if (method === "POST" && url === "/v1/machines/m1/branches/batch") {
    seen.forkBatchBody = JSON.parse((await readBody(req)).toString() || "{}");
    if (seen.forkBatchBody.namePrefix === "legacy") {
      seen.newBranchBatchReturned404 = true;
      return json(404, { code: "NOT_FOUND", error: "route not found" });
    }
    const n = seen.forkBatchBody.count ?? seen.forkBatchBody.names?.length ?? 0;
    const prefix = seen.forkBatchBody.namePrefix ?? "golden";
    const clones = Array.from({ length: n }, (_, i) => ({
      id: `b${i + 1}`,
      name: seen.forkBatchBody.names?.[i] ?? `${prefix}-${i + 1}`,
      state: "started",
      source: { type: "image", reference: "alpine" },
      resources: { cpus: 2, memoryMb: 1024 },
      network: { mode: "open" },
      env: {},
      ephemeral: false,
      ports: seen.forkBatchBody.ports ?? [],
    }));
    return json(201, { clones });
  }
  if (method === "POST" && url === "/v1/machines/m1/fork-batch") {
    seen.legacyForkBatchBody = JSON.parse((await readBody(req)).toString() || "{}");
    const n = seen.legacyForkBatchBody.count ?? 0;
    const prefix = seen.legacyForkBatchBody.namePrefix ?? "fork";
    return json(201, {
      clones: Array.from({ length: n }, (_, i) => ({
        id: `b${i + 1}`,
        name: `${prefix}-${i + 1}`,
        state: "started",
        source: { type: "image", reference: "alpine" },
        resources: { cpus: 2, memoryMb: 1024 },
        network: { mode: "open" },
        env: {},
        ephemeral: false,
        ports: [],
      })),
    });
  }
  if (method === "POST" && url === "/v1/machines/m1/assign") {
    seen.assignBody = JSON.parse((await readBody(req)).toString() || "{}");
    return json(201, {
      leaseId: seen.assignBody.leaseId,
      machineId: "ep1",
      ownerToken: "tok_secret",
      state: "ready",
      machine: {
        id: "ep1",
        name: "ep-1",
        state: "started",
        source: { type: "image", reference: "alpine" },
        resources: { cpus: 2, memoryMb: 1024 },
        network: { mode: "open" },
        env: {},
        ephemeral: false,
        ports: [],
      },
    });
  }
  if (method === "POST" && /^\/v1\/leases\/[^/]+\/heartbeat$/.test(url)) {
    seen.heartbeatBody = JSON.parse((await readBody(req)).toString() || "{}");
    return json(200, { leaseId: "task-99", machineId: "ep1", state: "ready" });
  }
  if (method === "POST" && /^\/v1\/leases\/[^/]+\/complete$/.test(url)) {
    seen.completeBody = JSON.parse((await readBody(req)).toString() || "{}");
    return json(200, { leaseId: "task-99", machineId: "ep1", state: "completed" });
  }
  if (method === "GET" && /^\/v1\/leases\/[^/]+$/.test(url)) {
    return json(200, {
      leaseId: "task-100",
      machineId: "ep1",
      state: "completed",
      reason: "done",
      score: 0.9,
      result: { passed: 3 },
    });
  }
  // Readiness for batch-fork clones (b1, b2, …) and the episode clone (ep1).
  if (method === "GET" && /^\/v1\/machines\/(b\d+|ep\d+)$/.test(url)) {
    return json(200, { id: url.split("/").pop(), state: "running" });
  }
  // m-jobs keeps detached jobs: j1 runs until its third status read, and its
  // stdout ends in a byte that is not UTF-8.
  if (method === "GET" && url === "/v1/machines/m-jobs") {
    return json(200, { id: "m-jobs", state: "started", ready: true });
  }
  if (url.startsWith("/v1/machines/m-jobs/jobs")) {
    const jobs: Map<string, any> = (seen.jobs ??= new Map());
    const problem = (code: number, detail: string) => {
      res.writeHead(code, { "content-type": "application/problem+json", "retry-after": "0" });
      return res.end(JSON.stringify({ status: code, code: "unavailable", detail, retryable: true }));
    };
    if (method === "POST" && url === "/v1/machines/m-jobs/jobs") {
      seen.jobCreates = (seen.jobCreates ?? 0) + 1;
      const body = JSON.parse((await readBody(req)).toString());
      seen.jobBody = body;
      if (body.command === "flaky") return problem(503, "node restarting");
      const id = `j${jobs.size + 1}`;
      const argv = Array.isArray(body.command) ? body.command : ["sh", "-c", body.command];
      const job = { id, machineId: "m-jobs", command: argv, state: "running", createdAt: "2026-10-12T06:00:00Z", reads: 0 };
      jobs.set(id, job);
      res.writeHead(202, { "content-type": "application/json" });
      const { reads: _r, ...pub } = job;
      return res.end(JSON.stringify(pub));
    }
    if (method === "GET" && url === "/v1/machines/m-jobs/jobs") {
      return json(200, { jobs: [...jobs.values()].reverse().map(({ reads: _r, ...j }) => j) });
    }
    const m = url.match(/^\/v1\/machines\/m-jobs\/jobs\/([^/?]+)(\/output|\/cancel)?(?:\?(.*))?$/);
    const job = m && jobs.get(decodeURIComponent(m[1]));
    if (!job) return json(404, { status: 404, code: "not_found", detail: "no such job" });
    const stdout = Buffer.concat([Buffer.from("line1\nline2\n"), Buffer.from([0xff])]);
    if (method === "GET" && !m[2]) {
      job.reads++;
      if (job.state === "running" && job.reads >= 3) {
        Object.assign(job, { state: "exited", exitCode: 0, finishedAt: "2026-10-12T06:00:05Z" });
      }
      const { reads: _r, ...pub } = job;
      return json(200, { ...pub, stdoutBytes: stdout.length, stderrBytes: 0 });
    }
    if (method === "GET" && m[2] === "/output") {
      const q = new URLSearchParams(m[3] ?? "");
      seen.outputQueries = [...(seen.outputQueries ?? []), m[3]];
      const stream = q.get("stream") ?? "stdout";
      const all = stream === "stdout" ? stdout : Buffer.alloc(0);
      const offset = Number(q.get("offset") ?? 0);
      const limit = Number(q.get("limit") ?? 5);
      const slice = all.subarray(offset, offset + Math.min(limit, 5));
      const next = offset + slice.length;
      return json(200, {
        stream,
        offset,
        nextOffset: next,
        data: slice.toString("utf8"),
        dataB64: slice.toString("base64"),
        eof: job.state !== "running" && next >= all.length,
      });
    }
    if (method === "POST" && m[2] === "/cancel") {
      seen.jobCancels = (seen.jobCancels ?? 0) + 1;
      if (seen.jobCancels === 1) return problem(503, "node restarting");
      Object.assign(job, { state: "exited", exitCode: 143, finishedAt: "2026-10-12T06:00:09Z" });
      const { reads: _r, ...pub } = job;
      res.writeHead(202, { "content-type": "application/json" });
      return res.end(JSON.stringify(pub));
    }
  }
  // m-flaky answers like a control plane under load: reads are briefly
  // unavailable, an exec is rate limited once, then its machine goes away
  // under the next one.
  if (method === "GET" && url === "/v1/machines/m-flaky") {
    seen.flakyGets = (seen.flakyGets ?? 0) + 1;
    if (seen.flakyGets <= 2) {
      res.writeHead(503, { "content-type": "application/problem+json", "retry-after": "0" });
      return res.end(JSON.stringify({ status: 503, code: "unavailable", detail: "node restarting", retryable: true }));
    }
    return json(200, { id: "m-flaky", state: "started", ready: true });
  }
  if (method === "POST" && url === "/v1/machines/m-flaky/exec") {
    seen.flakyExecs = (seen.flakyExecs ?? 0) + 1;
    if (seen.flakyExecs === 1) {
      res.writeHead(429, { "content-type": "application/problem+json", "retry-after": "0" });
      return res.end(JSON.stringify({ status: 429, code: "too_many_requests", detail: "rate limit exceeded", retryable: true }));
    }
    if (seen.flakyExecs === 2) return json(200, { exitCode: 0, stdout: "ok\n", stderr: "" });
    res.writeHead(503, { "content-type": "application/problem+json", "retry-after": "2" });
    return res.end(
      JSON.stringify({
        status: 503,
        code: "machine_interrupted",
        detail: "exec failed: the machine stopped or became unreachable while the command was running, so the command may have partly run",
        retryable: true,
      }),
    );
  }
  if (method === "GET" && url === "/v1/machines/m1")
    return json(200, { ...readinessResponse("m1", 2), ports: m1Ports });
  if (method === "PUT" && url === "/v1/machines/m1/credentials") {
    seen.machineCredentialBodies = [
      ...(seen.machineCredentialBodies ?? []),
      JSON.parse((await readBody(req)).toString() || "{}"),
    ];
    return json(200, { id: "m1", name: "golden", state: "started" });
  }
  if (method === "GET" && url === "/v1/credentials") {
    return json(200, [
      { name: "gh", envVar: "GH_TOKEN", hosts: ["api.github.com"], createdAt: "", updatedAt: "" },
    ]);
  }
  if (method === "PUT" && url === "/v1/machines/m1/env") {
    seen.envBodies = [...(seen.envBodies ?? []), JSON.parse((await readBody(req)).toString() || "{}")];
    return json(200, { id: "m1", name: "golden", state: "started" });
  }
  if (method === "PATCH" && url === "/v1/machines/m1/labels") {
    seen.labelBodies = [...(seen.labelBodies ?? []), JSON.parse((await readBody(req)).toString() || "{}")];
    return json(200, { id: "m1", name: "golden", state: "started" });
  }
  if (method === "GET" && url === "/v1/machines/m1/metrics") {
    return json(200, {
      machineId: "m1",
      at: "2026-11-23T10:00:00.000Z",
      state: "started",
      vcpus: 2,
      memoryLimitMb: 4096,
      cpuMillis: 1500,
      memoryMb: 812,
      rssMb: null,
      diskGb: 20,
      egressBytes: 4096,
    });
  }
  if (method === "PUT" && url === "/v1/machines/m1/network") {
    seen.networkBodies = [...(seen.networkBodies ?? []), JSON.parse((await readBody(req)).toString() || "{}")];
    return json(200, { id: "m1", name: "golden", state: "started", network: seen.networkBodies.at(-1) });
  }
  if (method === "PUT" && url === "/v1/machines/m1/ports") {
    seen.portsBodies = [...(seen.portsBodies ?? []), JSON.parse((await readBody(req)).toString() || "{}")];
    const asked: { port: number }[] = seen.portsBodies.at(-1).ports;
    m1Ports = asked.map((p, i) => ({
      port: p.port,
      hostPort: m1Ports.find((c) => c.port === p.port)?.hostPort ?? 31000 + m1Ports.length + i,
    }));
    return json(200, { id: "m1", name: "golden", state: "started", ports: m1Ports });
  }
  if (method === "GET" && url === "/v1/machines/m-restored")
    return json(200, { id: "m-restored", state: "running", ready: true });
  if (method === "GET" && url === "/v1/machines/m-wait")
    return json(200, readinessResponse("m-wait", 5));
  if (method === "GET" && url === "/v1/machines/m-timeout")
    return json(200, readinessResponse("m-timeout", Number.POSITIVE_INFINITY));
  if (method === "GET" && url === "/v1/machines/m-stopped")
    return json(200, readinessResponse("m-stopped", Number.POSITIVE_INFINITY, "stopped"));
  // The connect bridge: GET /v1/machines/:id/connect/:port[/rest]. Echo the
  // path + auth so the SDK's endpoint()/fetch() wiring can be asserted.
  if (method === "GET" && url.startsWith("/v1/machines/m1/connect/")) {
    seen.connectUrl = url;
    return json(200, { ok: true, path: url });
  }
  if (method === "GET" && url === "/v1/machines/m2")
    return json(200, { id: "m2", state: "running" });
  // Clone (fork) exec + delete — reward_fork forks m1 -> m2, grades in m2,
  // then deletes m2. Distinct stdout proves the GRADER ran in the clone, and
  // the DELETE proves the throwaway clone is always cleaned up.
  if (method === "POST" && url === "/v1/machines/m2/exec") {
    seen.rewardExecBody = JSON.parse((await readBody(req)).toString() || "{}");
    return json(200, {
      exitCode: 0,
      stdout: "reward-clone-exec-ok\n",
      stderr: "",
      stdoutTruncated: false,
      stderrTruncated: false,
    });
  }
  if (method === "DELETE" && url === "/v1/machines/m2") {
    seen.cloneDeleted = true;
    res.writeHead(204);
    return res.end();
  }
  if (method === "GET" && url.startsWith("/v1/machines?") || (method === "GET" && url === "/v1/machines")) {
    seen.listUrl = url;
    return json(200, {
      machines: [
        { id: "m1", name: "cloud-test", state: "started", ephemeral: false, labels: { team: "x" },
          source: { type: "image", reference: "alpine" } },
      ],
    });
  }
  if (method === "GET" && url.startsWith("/v1/machines/m1/logs")) {
    seen.logsUrl = url;
    res.writeHead(200, { "content-type": "text/plain; charset=utf-8" });
    return res.end("boot ok\nserving\n");
  }
  if (method === "POST" && url === "/v1/machines/m1/export") {
    seen.exported = true;
    return json(200, { reference: "registry.smolmachines.com/t/cloud-test:latest" });
  }
  if (method === "POST" && url === "/v1/machines/m1/exec") {
    seen.execBody = JSON.parse((await readBody(req)).toString() || "{}");
    seen.execBodies.push(seen.execBody);
    if (seen.execBody.background) {
      return json(200, { exitCode: 0, stdout: "pid=4242\n", stderr: "" });
    }
    return json(200, {
      ...(echoUser && seen.execBody.user !== undefined ? { user: seen.execBody.user } : {}),
      exitCode: 0,
      stdout: "cloud-exec-ok\n",
      stderr: "",
      stdoutTruncated: true,
      stderrTruncated: false,
      // Byte-exact output includes a non-UTF-8 byte (0xFF) that the lossy text
      // field can't represent — proves the SDK decodes b64, not the text.
      stdoutB64: Buffer.from([0x68, 0x69, 0xff]).toString("base64"),
    });
  }
  if (method === "PUT" && url.startsWith("/v1/machines/m1/files/")) {
    files.set(url, await readBody(req));
    res.writeHead(204);
    return res.end();
  }
  if (method === "GET" && url.startsWith("/v1/machines/m1/files/")) {
    const b = files.get(url);
    if (!b) {
      res.writeHead(404);
      return res.end();
    }
    res.writeHead(200, { "content-type": "application/octet-stream" });
    return res.end(b);
  }
  if (method === "POST" && url === "/v1/machines/m1/share")
    return json(200, {
      token: "msh_tok123",
      url: "https://app-abc.apps.smolmachines.com?t=msh_tok123",
    });
  // A tenant with no apps domain (or a name that is not DNS-safe) gets a token
  // and no URL; the SDK must surface null rather than inventing one.
  if (method === "POST" && url === "/v1/machines/m2/share")
    return json(200, { token: "msh_tok456" });
  if (method === "DELETE" && url === "/v1/checkpoints/ckpt-old") {
    seen.deletedCheckpoint = true;
    return json(204, {});
  }
  if (method === "DELETE" && url === "/v1/machines/m1/share") {
    seen.unshared = true;
    res.writeHead(204);
    return res.end();
  }
  if (method === "POST" && url === "/v1/machines/m1/stop") {
    seen.lifecycle.push(`${method} ${url}`);
    return json(200, { state: "stopped" });
  }
  if (method === "POST" && url === "/v1/machines/m1/pause") {
    seen.lifecycle.push(`${method} ${url}`);
    return json(200, { state: "paused" });
  }
  if (method === "POST" && url === "/v1/machines/m1/resume?waitReady=true") {
    seen.lifecycle.push(`${method} ${url}`);
    return json(200, { state: "started" });
  }
  if (method === "DELETE" && url === "/v1/machines/m1") {
    seen.lifecycle.push(`${method} ${url}`);
    res.writeHead(204);
    return res.end();
  }
  res.writeHead(404);
  res.end("no route");
});

async function main(): Promise<void> {
  console.log("smol SDK cloud-transport test (mock /v1)\n");
  await new Promise<void>((r) => server.listen(0, "127.0.0.1", r));
  const port = (server.address() as AddressInfo).port;
  const baseUrl = `http://127.0.0.1:${port}`;

  const m = await Machine.create(
    {
      image: "alpine",
      forkable: true,
      env: { FOO: "bar" },
      workdir: "/app",
      resources: { cpus: 2, memoryMb: 1024 },
    },
    { target: "cloud", baseUrl, apiKey: "smk_test123" },
  );
  check("created via cloud (name from API)", m.name === "cloud-test", m.name);
  check(
    "Machine.create() waited past started/ready=false",
    readinessGets.m1 >= 2,
    `${readinessGets.m1} readiness GET(s)`,
  );
  check(
    "create sends env as a plain map + workdir",
    JSON.stringify(seen.createBody?.env) === JSON.stringify({ FOO: "bar" }) &&
      seen.createBody?.workdir === "/app",
    JSON.stringify({ env: seen.createBody?.env, workdir: seen.createBody?.workdir }),
  );
  check(
    "sent Bearer auth",
    seen.auth === "Bearer smk_test123",
    String(seen.auth),
  );
  check(
    "the API key never shows when the machine is logged or serialized",
    !inspect(m, { depth: null }).includes("smk_test123") && !JSON.stringify(m).includes("smk_test123"),
  );
  check("state() over REST", (await m.state()) === "started");
  // Readiness: the machine can be `started` yet report `ready` separately — the
  // SDK surfaces the unambiguous signal (gate on this, not state).
  check("ready() reads the readiness flag", (await m.ready()) === true);
  check(
    "readyAt() reads the readiness timestamp",
    (await m.readyAt()) === "2026-07-22T20:01:41.152Z",
    String(await m.readyAt()),
  );
  await m.waitUntilReady({ timeoutMs: 2000, intervalMs: 50 });
  check("waitUntilReady() resolves on ready", true);
  check(
    "forkable start passes ?forkable=true",
    String(seen.startUrl ?? "").includes("forkable=true"),
    String(seen.startUrl),
  );

  // Machine.connect() only attaches. Its caller must explicitly wait, and a
  // lifecycle state of "started" must not short-circuit ready=false.
  const connected = await Machine.connect("m-wait", {
    target: "cloud",
    baseUrl,
    apiKey: "smk_test123",
  });
  check(
    "connected started machine is not yet usable",
    (await connected.state()) === "started" && (await connected.ready()) === false,
  );
  const beforeWait = readinessGets["m-wait"];
  await connected.waitUntilReady({ timeoutMs: 500, intervalMs: 10 });
  check(
    "waitUntilReady() polls through started/ready=false",
    readinessGets["m-wait"] - beforeWait >= 2,
    `${readinessGets["m-wait"] - beforeWait} readiness GET(s)`,
  );

  const neverReady = await Machine.connect("m-timeout", {
    target: "cloud",
    baseUrl,
    apiKey: "smk_test123",
  });
  let timeoutError: unknown;
  try {
    await neverReady.waitUntilReady({ timeoutMs: 25, intervalMs: 5 });
  } catch (e) {
    timeoutError = e;
  }
  check(
    "readiness timeout reports machine, state, and duration",
    timeoutError instanceof SmolError &&
      timeoutError.code === "TIMEOUT" &&
      timeoutError.message.includes("m-timeout") &&
      timeoutError.message.includes("25ms") &&
      timeoutError.message.includes("state=started"),
    String(timeoutError),
  );

  const stopped = await Machine.connect("m-stopped", {
    target: "cloud",
    baseUrl,
    apiKey: "smk_test123",
  });
  let terminalError: unknown;
  try {
    await stopped.waitUntilReady({ timeoutMs: 100, intervalMs: 5 });
  } catch (e) {
    terminalError = e;
  }
  check(
    "terminal state fails readiness with a useful error",
    terminalError instanceof SmolError &&
      terminalError.message.includes("m-stopped") &&
      terminalError.message.includes("stopped before becoming ready"),
    String(terminalError),
  );
  check(
    "waiting on a stopped machine says to start it",
    terminalError instanceof SmolError && terminalError.message.includes("call start() first"),
    String(terminalError),
  );

  // --- connect bridge: authed endpoint URL + fetch to a published guest port ---
  const ep = m.endpoint(80);
  check(
    "endpoint() builds the connect-bridge httpUrl",
    ep.httpUrl === `${baseUrl}/v1/machines/m1/connect/80`,
    ep.httpUrl,
  );
  check(
    "endpoint() derives a wss/ws URL from the base",
    ep.wsUrl === `${baseUrl.replace(/^http/, "ws")}/v1/machines/m1/connect/80`,
    ep.wsUrl,
  );
  check(
    "endpoint() carries the Bearer auth header",
    ep.headers.authorization === "Bearer smk_test123",
    ep.headers.authorization,
  );
  check(
    "endpoint(port, path) appends the sub-path",
    m.endpoint(80, "/healthz").httpUrl ===
      `${baseUrl}/v1/machines/m1/connect/80/healthz`,
    m.endpoint(80, "/healthz").httpUrl,
  );
  const bridged = await m.fetch(80, "healthz");
  const bridgedBody = (await bridged.json()) as { ok?: boolean; path?: string };
  check(
    "fetch() reaches the guest port through the authed bridge",
    bridged.ok &&
      bridgedBody.ok === true &&
      seen.connectUrl === "/v1/machines/m1/connect/80/healthz",
    String(seen.connectUrl),
  );

  const r = await m.exec(["echo", "hi"], { env: { A: "b" }, timeout: 5 });
  check("exec stdout mapped", r.stdout.trim() === "cloud-exec-ok");
  check(
    "exec surfaces truncation flags",
    r.stdoutTruncated === true && r.stderrTruncated === false,
    `${r.stdoutTruncated}/${r.stderrTruncated}`,
  );
  check(
    "exec exposes byte-exact stdoutBytes from base64",
    Buffer.from(r.stdoutBytes).equals(Buffer.from([0x68, 0x69, 0xff])),
    Buffer.from(r.stdoutBytes).toString("hex"),
  );
  check(
    "exec sent command array",
    JSON.stringify(seen.execBody?.command) === JSON.stringify(["echo", "hi"]),
  );
  check(
    "exec sent env + timeoutSeconds",
    seen.execBody?.env?.A === "b" && seen.execBody?.timeoutSeconds === 5,
  );

  await m.writeFile("/tmp/x", "cloud-rt");
  const back = await m.readFile("/tmp/x");
  check(
    "file round-trip over REST",
    back.toString() === "cloud-rt",
    back.toString(),
  );

  const payload = Buffer.alloc(512 * 1024 + 17);
  for (let i = 0; i < payload.length; i++) payload[i] = i % 251;
  await m.writeFile("/tmp/large byte stream", payload);
  const chunks: Uint8Array[] = [];
  for await (const chunk of m.readFileStream("/tmp/large byte stream")) chunks.push(chunk);
  check(
    "Cloud readFileStream yields the exact bytes without truncation",
    chunks.length > 0 && Buffer.concat(chunks).equals(payload),
    `${chunks.length} chunks`,
  );

  let streamCancelled = false;
  const hookFetch: typeof fetch = async (url, init) => {
    if (String(url).endsWith("/files//early")) {
      return new Response(new ReadableStream<Uint8Array>({
        pull(controller) { controller.enqueue(new Uint8Array([42])); },
        cancel() { streamCancelled = true; },
      }), { status: 200 });
    }
    return fetch(url, init);
  };
  const hookedMachine = await Machine.connect("m1", {
    target: "cloud", baseUrl, apiKey: "smk_test123", fetch: hookFetch,
  });
  let firstChunk = 0;
  for await (const chunk of hookedMachine.readFileStream("/early")) {
    firstChunk = chunk[0] ?? 0;
    break;
  }
  check(
    "readFileStream stops the Cloud HTTP body when iteration stops early",
    firstChunk === 42 && streamCancelled,
  );

  const transformed = await Machine.connect("m1", {
    target: "cloud", baseUrl, apiKey: "smk_test123",
    readResponseBytes: async (_response) => new Uint8Array([4, 5]),
  });
  const transformedChunks: Uint8Array[] = [];
  for await (const chunk of transformed.readFileStream("/tmp/x")) transformedChunks.push(chunk);
  check(
    "readFileStream honors an injected byte reader even if a body is available",
    Buffer.concat(transformedChunks).equals(Buffer.from([4, 5])),
  );

  const unstreamable = await Machine.connect("m1", {
    target: "cloud", baseUrl, apiKey: "smk_test123",
    fetch: (async (url, init) =>
      String(url).endsWith("/files//unstreamable")
        ? new Response(null, { status: 200 })
        : fetch(url, init)) as typeof fetch,
    readResponseBytes: async () => new Uint8Array([8, 9]),
  });
  const fallbackChunks: Uint8Array[] = [];
  for await (const chunk of unstreamable.readFileStream("/unstreamable")) fallbackChunks.push(chunk);
  check(
    "readFileStream retains the byte-reader hook for unstreamable fetch responses",
    Buffer.concat(fallbackChunks).equals(Buffer.from([8, 9])),
  );

  let runGated = false;
  try {
    await m.run("alpine", ["echo", "x"]);
  } catch (e) {
    runGated = e instanceof NotSupportedError;
  }
  check("run() gated as NotSupported on cloud", runGated);

  let mountsGated = false;
  try {
    await Machine.create(
      { image: "alpine", mounts: [{ source: "/data", target: "/data" }] },
      { target: "cloud", baseUrl, apiKey: "smk_test123" },
    );
  } catch (e) {
    mountsGated = e instanceof NotSupportedError;
  }
  check("cloud create rejects host mounts as NotSupported", mountsGated);

  let syncGated = false;
  try {
    await m.sync();
  } catch (e) {
    syncGated = e instanceof NotSupportedError;
  }
  check("cloud sync is gated as NotSupported", syncGated);

  // A credential with a value is stored for the account first; the machine
  // then binds every credential by name, including one already stored.
  seen.credentialPuts = [];
  await Machine.create(
    {
      image: "alpine",
      credentials: [
        { name: "notion", envVar: "NOTION_API_KEY", hosts: ["api.notion.com", "files.notion.com"], value: "secret_x" },
        { name: "github", envVar: "GITHUB_TOKEN", hosts: ["api.github.com"] },
      ],
    },
    { target: "cloud", baseUrl, apiKey: "smk_test123" },
  );
  check(
    "cloud create stores a credential that carries a value",
    JSON.stringify(seen.credentialPuts) ===
      JSON.stringify([
        {
          name: "notion",
          body: { envVar: "NOTION_API_KEY", hosts: ["api.notion.com", "files.notion.com"], value: "secret_x" },
        },
      ]),
    JSON.stringify(seen.credentialPuts),
  );
  check(
    "cloud create binds every credential by name",
    JSON.stringify(seen.createBody?.credentials) === JSON.stringify(["notion", "github"]),
    JSON.stringify(seen.createBody?.credentials),
  );
  let methodsRefused = false;
  seen.credentialPuts = [];
  try {
    await Machine.create(
      { image: "alpine", credentials: [{ name: "gh", envVar: "GH", hosts: ["api.github.com"], methods: ["GET"], value: "v" }] },
      { target: "cloud", baseUrl, apiKey: "smk_test123" },
    );
  } catch (e) {
    methodsRefused = e instanceof NotSupportedError;
  }
  check(
    "a method restriction is refused on the cloud before anything is stored",
    methodsRefused && seen.credentialPuts.length === 0,
    `${methodsRefused} ${JSON.stringify(seen.credentialPuts)}`,
  );

  // Published ports ARE a cloud feature: create sends only the guest port; the
  // control plane allocates the node host port. (Contrast: host mounts above.)
  await Machine.create(
    { image: "alpine", ports: [{ host: 8080, guest: 80 }] },
    { target: "cloud", baseUrl, apiKey: "smk_test123" },
  );
  check(
    "cloud create publishes ports (guest port only; hostPort allocated)",
    JSON.stringify(seen.createBody?.ports) === JSON.stringify([{ port: 80 }]),
    JSON.stringify(seen.createBody?.ports),
  );
  check(
    "env/workdir omitted from the body when unset",
    !("env" in (seen.createBody ?? {})) && !("workdir" in (seen.createBody ?? {})),
    JSON.stringify(seen.createBody),
  );

  // The control plane opens egress when `network` is absent, so an explicit
  // "no network" must be sent as `blocked`, and unset must stay absent.
  await Machine.create(
    { image: "alpine", resources: { network: false } },
    { target: "cloud", baseUrl, apiKey: "smk_test123" },
  );
  check(
    "network: false is sent as blocked",
    JSON.stringify(seen.createBody?.network) === JSON.stringify({ mode: "blocked" }),
    JSON.stringify(seen.createBody?.network),
  );
  await Machine.create(
    { image: "alpine", network: true },
    { target: "cloud", baseUrl, apiKey: "smk_test123" },
  );
  check(
    "network: true is sent as open",
    JSON.stringify(seen.createBody?.network) === JSON.stringify({ mode: "open" }),
    JSON.stringify(seen.createBody?.network),
  );
  await Machine.create({ image: "alpine" }, { target: "cloud", baseUrl, apiKey: "smk_test123" });
  check(
    "unset network is left to the control plane",
    !("network" in (seen.createBody ?? {})),
    JSON.stringify(seen.createBody),
  );

  // --- branch: live-RAM child over the cloud ---
  const clone = await m.branch("rollout-1", {
    ports: [{ host: 18080, guest: 80 }],
    branchable: true,
  });

  const checkpoint = await m.checkpoint();
  check(
    "checkpoint captures durable live state",
    seen.checkpointCreate === true && checkpoint.id === "ckpt-1" && checkpoint.sizeBytes === 4096,
    JSON.stringify(checkpoint),
  );
  const checkpoints = await m.checkpoints();
  check("checkpoints lists captured state", checkpoints.length === 1 && checkpoints[0].arch === "amd64");
  const restored = await Machine.restoreCheckpoint(
    "ckpt-1",
    "restored",
    { target: "cloud", baseUrl, apiKey: "smk_test123" },
  );
  check(
    "restoreCheckpoint returns a ready machine",
    seen.restoreBody?.name === "restored" && restored.id === "m-restored" && await restored.ready(),
    JSON.stringify(seen.restoreBody),
  );
  {
    const { mkdtempSync, writeFileSync } = await import("node:fs");
    const { tmpdir } = await import("node:os");
    const { join } = await import("node:path");
    const file = join(mkdtempSync(join(tmpdir(), "smol-upload-")), "laptop.checkpoint");
    writeFileSync(file, Buffer.from("0123456789"));
    let lastProgress = [0, 0];
    const info = await Machine.uploadCheckpoint(
      file,
      { target: "cloud", baseUrl, apiKey: "smk_test123" },
      (sent, total) => (lastProgress = [sent, total]),
    );
    check(
      "uploadCheckpoint sends each slice to its URL and completes",
      info.id === "ckpt-up" && seen.uploaded?.toString() === "0123456789" && seen.uploadBody?.sizeBytes === 10,
      `${seen.uploaded} ${JSON.stringify(seen.uploadBody)}`,
    );
    check("...without sending the API key to storage", seen.uploadAuth === null, String(seen.uploadAuth));
    check("...and reports progress to the end", lastProgress[0] === 10 && lastProgress[1] === 10, String(lastProgress));
    files.clear();
    const moved = await Machine.restoreCheckpoint(
      file,
      "moved",
      { target: "cloud", baseUrl, apiKey: "smk_test123" },
      { networkPolicy: "allow-all" },
    );
    check(
      "restoring a local file in the cloud uploads it and keeps the network policy",
      moved.id === "m-restored" &&
        seen.uploaded?.toString() === "0123456789" &&
        seen.uploadRestoreBody?.name === "moved" &&
        seen.uploadRestoreBody?.network?.mode === "open",
      JSON.stringify(seen.uploadRestoreBody),
    );
  }
  check(
    "branch uses POST /branches with the child name",
    seen.forkBody?.name === "rollout-1",
    JSON.stringify(seen.forkBody),
  );
  check(
    "fork ports mapped guest+hostPort",
    JSON.stringify(seen.forkBody?.ports) ===
      JSON.stringify([{ port: 80, hostPort: 18080 }]),
    JSON.stringify(seen.forkBody?.ports),
  );
  check(
    "branch can promote the child to another branch source",
    seen.forkBody?.branchable === true,
    JSON.stringify(seen.forkBody),
  );
  check(
    "branch returns a running child handle",
    clone.name === "rollout-1" && (await clone.state()) === "running",
    clone.name,
  );
  check(
    "branch leaves the source running by default",
    seen.forkBody?.freezeSource === undefined,
    JSON.stringify(seen.forkBody),
  );
  check(
    "branch omits keepMachineId unless asked",
    seen.forkBody?.keepMachineId === undefined,
    JSON.stringify(seen.forkBody),
  );
  await m.branch("kept-id", { keepMachineId: true });
  check(
    "branch({ keepMachineId: true }) forwards it",
    seen.forkBody?.name === "kept-id" && seen.forkBody?.keepMachineId === true,
    JSON.stringify(seen.forkBody),
  );
  await m.branch("frozen-1", { freezeSource: true });
  check(
    "branch({ freezeSource: true }) asks to keep the source as a branch base",
    seen.forkBody?.freezeSource === true,
    JSON.stringify(seen.forkBody),
  );
  const legacyBranch = await m.branch("legacy-branch", { branchable: true });
  check(
    "branch falls back to a legacy /fork control plane",
    seen.newBranchReturned404 === true &&
      seen.legacyForkBody?.name === "legacy-branch" &&
      seen.legacyForkBody?.forkable === true &&
      legacyBranch.name === "legacy-branch",
    JSON.stringify(seen.legacyForkBody),
  );

  // --- delete a stored checkpoint by id ---
  await Machine.deleteCheckpoint("ckpt-old", { target: "cloud", baseUrl, apiKey: "smk_test123" });
  check("deleteCheckpoint sends DELETE /v1/checkpoints/<id>", seen.deletedCheckpoint === true);

  // --- resize: grow the running machine in place ---
  const grown = await m.resize({ cpus: 4, memoryMb: 4096, storageGb: 40 });
  check(
    "resize sends the cloud field names (diskGb for the one disk)",
    JSON.stringify(seen.resizeBody) === JSON.stringify({ cpus: 4, memoryMb: 4096, diskGb: 40 }),
    JSON.stringify(seen.resizeBody),
  );
  check(
    "resize returns the new size",
    grown.cpus === 4 && grown.memoryMb === 4096 && grown.storageGb === 40,
    JSON.stringify(grown),
  );
  let overlayRefused = false;
  try {
    await m.resize({ overlayGb: 10 });
  } catch (e) {
    overlayRefused = e instanceof SmolError;
  }
  check("resize refuses overlayGb on the cloud", overlayRefused);

  // --- port links: a login-free URL per published port ---
  const links = await m.portLinks();
  check(
    "portLinks returns each port's URL, keyed by number",
    links[3000] === "https://p3000-tok.apps.example" && links[8080] === "https://p8080-tok.apps.example" && seen.portLinksPosts === 1,
    JSON.stringify(links),
  );
  await m.revokePortLinks();
  check("revokePortLinks sends DELETE /port-links", seen.portLinksRevoked === true);

  // --- ports: publish and unpublish on the running machine ---
  const publishedPort = await m.publish({ guest: 3000, host: 9999 });
  check(
    "publish sends the guest port to PUT /ports",
    JSON.stringify(seen.portsBodies?.at(-1)) === JSON.stringify({ ports: [{ port: 3000 }] }),
    JSON.stringify(seen.portsBodies),
  );
  check(
    "publish returns the host port the node picked, not the one asked for",
    publishedPort.guest === 3000 && publishedPort.host === 31000 && publishedPort.protocol === "tcp",
    JSON.stringify(publishedPort),
  );
  await m.publish({ guest: 8080 });
  const portList = await m.ports();
  check(
    "ports lists both, and 3000 kept its host port",
    portList.length === 2 && portList.some((p) => p.guest === 3000 && p.host === 31000) && portList.some((p) => p.guest === 8080),
    JSON.stringify(portList),
  );
  let udpRefused = false;
  try {
    await m.publish({ guest: 53, protocol: "udp" });
  } catch (e) {
    udpRefused = e instanceof SmolError;
  }
  check("publish refuses UDP on the cloud", udpRefused);
  await m.unpublish({ guest: 3000 });
  check(
    "unpublish sends the remaining set",
    JSON.stringify(seen.portsBodies?.at(-1)) === JSON.stringify({ ports: [{ port: 8080 }] }),
    JSON.stringify(seen.portsBodies?.at(-1)),
  );

  // --- network policy: replace what an existing machine may reach ---
  await m.setNetworkPolicy({ allowHosts: ["api.github.com"], allowCidrs: ["10.0.0.0/8"] });
  check(
    "setNetworkPolicy sends an allow list to PUT /network",
    JSON.stringify(seen.networkBodies?.at(-1)) ===
      JSON.stringify({ mode: "allowCidrs", cidrs: ["10.0.0.0/8"], hosts: ["api.github.com"] }),
    JSON.stringify(seen.networkBodies),
  );
  await m.setNetworkPolicy("allow-all");
  check("allow-all is the open mode", JSON.stringify(seen.networkBodies?.at(-1)) === JSON.stringify({ mode: "open" }));
  await m.setNetworkPolicy("deny-all");
  check("deny-all is the blocked mode", JSON.stringify(seen.networkBodies?.at(-1)) === JSON.stringify({ mode: "blocked" }));

  // --- env, labels and metrics on a running machine ---
  await m.setEnv({ APP_MODE: "prod", LOG: "debug" });
  check(
    "setEnv sends the whole set to PUT /env",
    JSON.stringify(seen.envBodies?.at(-1)) === JSON.stringify({ env: { APP_MODE: "prod", LOG: "debug" } }),
    JSON.stringify(seen.envBodies),
  );
  await m.setLabels({ team: "infra", stale: null });
  check(
    "setLabels sends set and remove to PATCH /labels",
    JSON.stringify(seen.labelBodies?.at(-1)) === JSON.stringify({ labels: { team: "infra", stale: null } }),
    JSON.stringify(seen.labelBodies),
  );
  const metrics = await m.metrics();
  check(
    "metrics reads GET /metrics and leaves out readings the node could not take",
    metrics.machineId === "m1" &&
      metrics.vcpus === 2 &&
      metrics.memoryMb === 812 &&
      metrics.cpuMillis === 1500 &&
      !("rssMb" in metrics) &&
      !("diskUsedMb" in metrics),
    JSON.stringify(metrics),
  );

  // --- credentials: change a machine's bindings and their values ---
  const putsBefore = seen.credentialPuts?.length ?? 0;
  await m.setCredentials([
    { name: "gh", envVar: "GH_TOKEN", hosts: ["api.github.com"], value: "ghp_new" },
    { name: "notion", envVar: "NOTION_API_KEY", hosts: ["api.notion.com"] },
  ]);
  check(
    "setCredentials stores the given value, then binds the names",
    seen.credentialPuts.length === putsBefore + 1 &&
      seen.credentialPuts.at(-1).name === "gh" &&
      JSON.stringify(seen.machineCredentialBodies?.at(-1)) === JSON.stringify({ credentials: ["gh", "notion"] }),
    JSON.stringify(seen.machineCredentialBodies),
  );
  await m.updateCredentialValues({ gh: "ghp_rotated" });
  check(
    "updateCredentialValues re-stores the credential with its variable and hosts",
    JSON.stringify(seen.credentialPuts.at(-1)) ===
      JSON.stringify({ name: "gh", body: { envVar: "GH_TOKEN", hosts: ["api.github.com"], value: "ghp_rotated" } }),
    JSON.stringify(seen.credentialPuts.at(-1)),
  );
  const unknownValue = await m.updateCredentialValues({ stripe: "sk" }).then(
    () => "",
    (e: Error) => e.message,
  );
  check("updateCredentialValues refuses a credential not stored", unknownValue.includes('no stored credential "stripe"'), unknownValue);

  // --- branch batch: fan out N children in one transactional call ---
  const batch = await m.branchBatch({ count: 3, namePrefix: "rollout" });
  check(
    "branchBatch uses POST /branches/batch with the size spec",
    seen.forkBatchBody?.count === 3 &&
      seen.forkBatchBody?.namePrefix === "rollout",
    JSON.stringify(seen.forkBatchBody),
  );
  check(
    "branchBatch returns N child handles in request order",
    batch.length === 3 &&
      batch[0].name === "rollout-1" &&
      batch[2].name === "rollout-3",
    batch.map((c) => c.name).join(","),
  );
  check(
    "branchBatch leaves the source running by default",
    seen.forkBatchBody?.freezeSource === undefined,
    JSON.stringify(seen.forkBatchBody),
  );
  await m.branchBatch({ count: 2, namePrefix: "kept", keepMachineId: true });
  check(
    "branchBatch({ keepMachineId: true }) forwards it",
    seen.forkBatchBody?.keepMachineId === true,
    JSON.stringify(seen.forkBatchBody),
  );
  await m.branchBatch({ count: 2, namePrefix: "frozen", freezeSource: true });
  check(
    "branchBatch({ freezeSource: true }) asks to keep the source as a branch base",
    seen.forkBatchBody?.freezeSource === true,
    JSON.stringify(seen.forkBatchBody),
  );
  const legacyBatch = await m.branchBatch({ count: 2, namePrefix: "legacy" });
  check(
    "branchBatch falls back to a legacy /fork-batch control plane",
    seen.newBranchBatchReturned404 === true &&
      seen.legacyForkBatchBody?.count === 2 &&
      legacyBatch.length === 2,
    JSON.stringify(seen.legacyForkBatchBody),
  );

  // --- assign: lease an RL episode, heartbeat, complete ---
  const episode = await m.assign({
    leaseId: "task-99",
    task: { seed: 7 },
    secrets: { KEY: "v" },
  });
  check(
    "assign hit POST /assign with leaseId + task + secrets",
    seen.assignBody?.leaseId === "task-99" &&
      JSON.stringify(seen.assignBody?.task) === JSON.stringify({ seed: 7 }) &&
      JSON.stringify(seen.assignBody?.secrets) === JSON.stringify({ KEY: "v" }),
    JSON.stringify(seen.assignBody),
  );
  check(
    "episode exposes the provisioned clone",
    episode.machine.name === "ep-1",
    episode.machine.name,
  );
  await episode.heartbeat();
  check(
    "heartbeat sent the owner token to /leases/:id/heartbeat",
    seen.heartbeatBody?.ownerToken === "tok_secret",
    JSON.stringify(seen.heartbeatBody),
  );
  await episode.complete("done");
  check(
    "complete sent owner token + reason to /leases/:id/complete",
    seen.completeBody?.ownerToken === "tok_secret" && seen.completeBody?.reason === "done",
    JSON.stringify(seen.completeBody),
  );

  // --- Machine.id + Machine.start (resume a stopped machine) ---
  check("machine exposes its id", m.id === "m1", m.id);
  seen.lifecycle = [];
  await m.start(); // POST /start + wait-ready (both mocked) — must not throw
  check(
    "start() resumes a stopped machine without error",
    JSON.stringify(seen.lifecycle) === JSON.stringify(["POST /v1/machines/m1/start?waitReady=true"]),
    JSON.stringify(seen.lifecycle),
  );
  seen.lifecycle = [];
  await m.pause();
  await m.resume();
  check(
    "pause/resume use their explicit REST routes",
    JSON.stringify(seen.lifecycle) ===
      JSON.stringify(["POST /v1/machines/m1/pause", "POST /v1/machines/m1/resume?waitReady=true"]),
    JSON.stringify(seen.lifecycle),
  );

  // --- complete with score/result, read the outcome back via status() ---
  const episode2 = await m.assign({ leaseId: "task-100" });
  await episode2.complete("done", { score: 0.9, result: { passed: 3 } });
  check(
    "complete sent score + result",
    seen.completeBody?.score === 0.9 &&
      JSON.stringify(seen.completeBody?.result) === JSON.stringify({ passed: 3 }),
    JSON.stringify(seen.completeBody),
  );
  const st = await episode2.status();
  check(
    "status() reads the lease outcome (state + score)",
    st.state === "completed" && st.score === 0.9,
    JSON.stringify(st),
  );

  // --- reward_fork: grade in a throwaway clone without touching the original ---
  seen.cloneDeleted = false;
  const reward = await m.rewardFork(["python", "grade.py"]);
  check(
    "reward_fork grades in the CLONE (not the parent)",
    reward.stdout.trim() === "reward-clone-exec-ok",
    reward.stdout,
  );
  check(
    "reward_fork sent the grader command to the clone",
    JSON.stringify(seen.rewardExecBody?.command) ===
      JSON.stringify(["python", "grade.py"]),
    JSON.stringify(seen.rewardExecBody),
  );
  check(
    "reward_fork destroys the throwaway clone (cleanup)",
    seen.cloneDeleted === true,
  );

  // Errors surface the server's x-request-id so support can correlate the call
  // (clients see the error body but not response headers).
  let ridErrMsg = "";
  try {
    await m.readFile("/does-not-exist");
  } catch (e) {
    ridErrMsg = String((e as Error).message);
  }
  check(
    "error message surfaces x-request-id",
    ridErrMsg.includes("[request id: req-test-abc]"),
    ridErrMsg,
  );

  let streamRidErr: unknown;
  try {
    for await (const _chunk of m.readFileStream("/does-not-exist")) { /* no data */ }
  } catch (e) { streamRidErr = e; }
  check(
    "readFileStream preserves Cloud 404 and the request id",
    streamRidErr instanceof SmolError &&
      streamRidErr.code === "NOT_FOUND" &&
      streamRidErr.message.includes("[request id: req-test-abc]"),
    String(streamRidErr),
  );

  const link = await m.share();
  check(
    "share() returns the token and the ready-to-use URL",
    link.token === "msh_tok123" &&
      link.url === "https://app-abc.apps.smolmachines.com?t=msh_tok123",
    JSON.stringify(link),
  );
  // No apps domain configured: the control plane sends a token and no url, and
  // the SDK must report null rather than fabricating a URL.
  const m2 = await Machine.connect("m2", {
    target: "cloud",
    baseUrl,
    apiKey: "smk_test123",
  });
  const bare = await m2.share();
  check(
    "share() reports url=null when the control plane omits it",
    bare.token === "msh_tok456" && bare.url === null,
    JSON.stringify(bare),
  );
  await m.unshare();
  check("unshare() issues DELETE on the share route", seen.unshared === true);

  // --- per-command user: probe the control plane before running as a user ---
  const cloudConn = { target: "cloud" as const, baseUrl, apiKey: "smk_test123" };
  seen.execBodies = [];
  const asUser = await m.exec(["id", "-u"], { user: "nobody" });
  const firstRun = seen.execBodies.map((b: any) => [b.command.join(" "), b.user]);
  check(
    "a user-bearing exec probes with a harmless `true` first, then runs as the user",
    JSON.stringify(firstRun) === JSON.stringify([["true", "nobody"], ["id -u", "nobody"]]) &&
      asUser.exitCode === 0,
    JSON.stringify(firstRun),
  );
  seen.execBodies = [];
  await m.exec(["id", "-u"], { user: "nobody" });
  check(
    "a proven user is not probed again on the same handle",
    seen.execBodies.length === 1 && seen.execBodies[0].command[0] === "id",
    `${seen.execBodies.length} request(s)`,
  );
  // A control plane that predates per-command users drops the field: the SDK
  // must refuse BEFORE the real command runs as the default account.
  echoUser = false;
  const old = await Machine.connect("m1", cloudConn);
  seen.execBodies = [];
  let oldErr: unknown;
  try {
    await old.exec(["rm", "-rf", "/data"], { user: "app" });
  } catch (e) {
    oldErr = e;
  }
  check(
    "an old control plane is refused with NotSupportedError",
    oldErr instanceof NotSupportedError,
    String(oldErr),
  );
  check(
    "...and the real command never reaches it",
    seen.execBodies.length === 1 && seen.execBodies[0].command[0] === "true",
    JSON.stringify(seen.execBodies.map((b: any) => b.command)),
  );
  let streamErr: unknown;
  try {
    for await (const _ of old.execStream(["id"], { user: "app" })) {
      /* unreachable */
    }
  } catch (e) {
    streamErr = e;
  }
  check("execStream is refused the same way", streamErr instanceof NotSupportedError, String(streamErr));
  echoUser = true;

  seen.lifecycle = [];
  await m.stop();
  await m.delete();
  check(
    "stop + delete over REST",
    JSON.stringify(seen.lifecycle) === JSON.stringify(["POST /v1/machines/m1/stop", "DELETE /v1/machines/m1"]),
    JSON.stringify(seen.lifecycle),
  );

  // Cache disks: the account API, a machine started from one, and publishing.
  const cloud = { target: "cloud" as const, baseUrl, apiKey: "smk_test123" };
  const created = await CacheDisk.create({ name: "deps", sizeGb: 10 }, cloud);
  check(
    "CacheDisk.create posts name and size",
    JSON.stringify(seen.cacheDiskCreate) === JSON.stringify({ name: "deps", sizeGb: 10 }) && created.latestVersion === 0,
    JSON.stringify(seen.cacheDiskCreate),
  );
  const listed = await CacheDisk.list(cloud);
  check("CacheDisk.list unwraps cacheDisks", listed.length === 1 && listed[0].name === "deps");
  await CacheDisk.get("deps", cloud);
  check("CacheDisk.get addresses by name", seen.cacheDiskGet === "deps", String(seen.cacheDiskGet));
  const withCache = await Machine.create(
    { image: "alpine", cacheDisk: { cache: "deps", version: 0, mountPath: "/deps" } },
    cloud,
  );
  check(
    "cloud create sends cacheDisk",
    JSON.stringify(seen.createBody?.cacheDisk) === JSON.stringify({ cache: "deps", version: 0, mountPath: "/deps" }),
    JSON.stringify(seen.createBody?.cacheDisk),
  );
  await Machine.create({ image: "alpine", cacheDisk: { cache: "slot-20g", slot: true } }, cloud);
  check(
    "cloud create sends a cache slot",
    JSON.stringify(seen.createBody?.cacheDisk) === JSON.stringify({ cache: "slot-20g", slot: true }),
    JSON.stringify(seen.createBody?.cacheDisk),
  );
  await Machine.restoreCheckpoint("ckpt-1", "proj", cloud, { cacheDisk: { cache: "project-a", version: 3 } });
  check(
    "restoreCheckpoint sends the cache to fill the slot with",
    JSON.stringify(seen.restoreBody?.cacheDisk) === JSON.stringify({ cache: "project-a", version: 3 }),
    JSON.stringify(seen.restoreBody),
  );
  const published = await withCache.publishCacheDisk();
  check(
    "publishCacheDisk posts to the machine and returns the new version",
    String(seen.cacheDiskPublish).endsWith("/cache-disk/publish") && published.version.version === 1,
    String(seen.cacheDiskPublish),
  );
  await CacheDisk.delete("deps", cloud);
  check("CacheDisk.delete addresses by name", seen.cacheDiskDelete === "deps", String(seen.cacheDiskDelete));
  let localCacheRefused = false;
  try {
    await Machine.create({ image: "alpine", cacheDisk: { cache: "deps" } }, { target: "local" });
  } catch (e) {
    localCacheRefused = e instanceof NotSupportedError;
  }
  check("a local cacheDisk is refused as NotSupported", localCacheRefused);

  // Filesystems and volumes: the account API, and a machine that has both.
  await Filesystem.create({ name: "project" }, cloud);
  await Filesystem.create({ name: "notes", singleWriter: true }, cloud);
  const [fsInfo] = await Filesystem.list(cloud);
  await Filesystem.delete("project", {}, cloud);
  await Filesystem.delete("project", { force: true }, cloud);
  await Filesystem.delete("busy", {}, cloud).catch(() => {});
  const vol = await Volume.create({ name: "pgdata", sizeGb: 20 }, cloud);
  const vols = await Volume.list(cloud);
  const got = await Volume.get("vol-1", cloud);
  await Volume.delete("vol-1", cloud);
  check(
    "filesystems and volumes use the account API, and a failed filesystem delete is sent once",
    JSON.stringify(seen.storage) === JSON.stringify([
      'POST /v1/filesystems {"name":"project","shared":true}',
      'POST /v1/filesystems {"name":"notes","shared":false}',
      "GET /v1/filesystems",
      "DELETE /v1/filesystems/project",
      "DELETE /v1/filesystems/project?force=true",
      "DELETE /v1/filesystems/busy",
      'POST /v1/volumes {"name":"pgdata","sizeGb":20,"backend":"mighty"}',
      "GET /v1/volumes",
      "GET /v1/volumes/vol-1",
      "DELETE /v1/volumes/vol-1",
    ]),
    JSON.stringify(seen.storage),
  );
  check("filesystem and volume details are returned",
    fsInfo.shared && fsInfo.storedBytes === 42 && vol.id === "vol-1" && vols[0].durability === "durable" && got.sizeGb === 20);
  await Machine.create(
    {
      image: "alpine",
      filesystems: [{ name: "project", mountPath: "/work" }, { name: "notes", mountPath: "/notes", readOnly: true }],
      volumes: [{ name: "pgdata", mountPath: "/data" }],
    },
    cloud,
  );
  check(
    "cloud create mounts filesystems and attaches volumes",
    JSON.stringify(seen.createBody?.remoteMounts) === JSON.stringify([
      { source: "fs://project", mountPath: "/work", readonly: false },
      { source: "fs://notes", mountPath: "/notes", readonly: true },
    ]) && JSON.stringify(seen.createBody?.mounts) === JSON.stringify([{ volume: "pgdata", mountPath: "/data", readonly: false }]),
    JSON.stringify(seen.createBody),
  );
  for (const local of [
    { filesystems: [{ name: "project", mountPath: "/work" }] },
    { volumes: [{ name: "pgdata", mountPath: "/data" }] },
  ]) {
    const error = await Machine.create({ image: "alpine", ...local }, { target: "local" }).catch((e) => e);
    check(`local ${Object.keys(local)[0]} are refused as NotSupported`, error instanceof NotSupportedError, String(error));
  }

  // ---- platform surface Gini patched into 1.22.1 ----
  let viaHook = 0;
  const hooked = { ...cloud, fetch: (async (u: any, i: any) => { viaHook++; return fetch(u, i); }) as typeof fetch };
  await Machine.probe(hooked);
  check("a caller's fetch carries cloud requests", viaHook > 0, String(viaHook));
  class HookError extends Error {}
  let hookErr: unknown;
  try {
    await Machine.probe({ ...cloud, fetch: (async () => { throw new HookError("proxy down"); }) as typeof fetch });
  } catch (e) { hookErr = e; }
  check("a caller's fetch error reaches the caller unchanged", hookErr instanceof HookError);
  let notAList: unknown;
  try {
    await Machine.probe({ ...cloud, fetch: (async () => new Response("{}", { headers: { "content-type": "application/json" } })) as typeof fetch });
  } catch (e) { notAList = e; }
  check("probe rejects a reply that is not a machine list", notAList instanceof SmolError);
  const labelled = await Machine.list(cloud, { labels: { team: "x" } });
  check("cloud list asks the server to filter by label", String(seen.listUrl).includes("label=team%3Dx"), String(seen.listUrl));
  check("cloud list keeps the server's labels", labelled.length === 1 && labelled[0]!.labels.team === "x", JSON.stringify(labelled));
  const lm = await Machine.create({ image: "alpine", labels: { team: "x" } }, cloud);
  check("cloud create sends labels", seen.createBody?.labels?.team === "x", JSON.stringify(seen.createBody?.labels));
  const bg = await lm.exec(["sleep", "999"], { background: true });
  check("background exec sends background and returns the pid", seen.execBody.background === true && bg.pid === 4242, `${JSON.stringify(seen.execBody)} pid=${bg.pid}`);
  const logText = await lm.logs(5);
  check("logs returns the console text", logText === "boot ok\nserving\n" && String(seen.logsUrl).endsWith("tail=5"), String(seen.logsUrl));
  const exported = await lm.exportArtifact();
  check("exportArtifact posts to export", seen.exported === true && typeof exported.reference === "string");
  const fullRecord = await lm.info();
  check("info returns the raw cloud record", fullRecord.id === "m1", JSON.stringify(fullRecord));
  const pollsBefore = readinessGets["m1"] ?? 0;
  await lm.start({ waitUntilReady: false });
  check("start({ waitUntilReady: false }) does not poll readiness", (readinessGets["m1"] ?? 0) === pollsBefore, `${pollsBefore} -> ${readinessGets["m1"]}`);

  // Retries: the SDK waits out what the server marks retryable when the call is
  // safe to repeat, and leaves a command that may have partly run to the caller.
  const flaky = await Machine.connect("m-flaky", cloud);
  check("a read retries through brief 503s", seen.flakyGets === 3, `gets=${seen.flakyGets}`);
  const afterLimit = await flaky.exec(["true"]);
  check("a rate-limited exec is sent again", afterLimit.exitCode === 0 && seen.flakyExecs === 2, `execs=${seen.flakyExecs}`);
  let interrupted: unknown;
  try {
    await flaky.exec(["python3", "job.py"]);
  } catch (e) {
    interrupted = e;
  }
  const ie = interrupted as SmolError;
  check(
    "an interrupted exec is typed, retryable, and not resent",
    ie instanceof SmolError &&
      ie.code === "MACHINE_INTERRUPTED" &&
      ie.retryable === true &&
      ie.retryAfterMs === 2000 &&
      ie.status === 503 &&
      seen.flakyExecs === 3,
    `${ie?.code} retryable=${ie?.retryable} after=${ie?.retryAfterMs} execs=${seen.flakyExecs}`,
  );
  seen.flakyGets = 0;
  let noRetry: unknown;
  try {
    await Machine.connect("m-flaky", { ...cloud, maxRetries: 0 });
  } catch (e) {
    noRetry = e;
  }
  check("maxRetries: 0 surfaces the first 503", (noRetry as SmolError)?.status === 503 && seen.flakyGets === 1, `gets=${seen.flakyGets}`);

  // Jobs: a detached command polled by id and read from an offset.
  const jm = await Machine.connect("m-jobs", cloud);
  const job = await jm.startJob(["python3", "train.py"], { workdir: "/work", env: { A: "1" }, timeout: 60 });
  check(
    "startJob sends the command, cwd, env and timeout",
    job.id === "j1" &&
      JSON.stringify(seen.jobBody) === JSON.stringify({ command: ["python3", "train.py"], cwd: "/work", env: { A: "1" }, timeoutSeconds: 60 }),
    JSON.stringify(seen.jobBody),
  );
  const done = await job.wait({ pollMs: 1 });
  check("wait polls until the job exits", done.state === "exited" && done.exitCode === 0, JSON.stringify(done));
  const first = await job.output({ limit: 4 });
  check(
    "output reads a slice and says where to read next",
    first.text === "line" && first.nextOffset === 4 && !first.eof && seen.outputQueries.at(-1) === "stream=stdout&offset=0&limit=4",
    `${JSON.stringify(first)} ${seen.outputQueries.at(-1)}`,
  );
  const all = await job.readAll();
  check(
    "readAll follows offsets to eof, byte-exact",
    all.equals(Buffer.concat([Buffer.from("line1\nline2\n"), Buffer.from([0xff])])),
    all.toString("hex"),
  );
  check("readAll of an empty stream is empty", (await job.readAll("stderr")).length === 0);
  const jobList = await jm.jobs();
  check("jobs lists the machine's jobs", jobList.length === 1 && jobList[0].id === "j1", JSON.stringify(jobList));
  const shell = await jm.startJob("sleep 600");
  let timedOut: unknown;
  try {
    await shell.wait({ pollMs: 1, timeoutMs: 1 });
  } catch (e) {
    timedOut = e;
  }
  check("wait gives up with TIMEOUT", (timedOut as SmolError)?.code === "TIMEOUT", String(timedOut));
  const cancelled = await jm.job(shell.id).cancel();
  check(
    "cancel is resent through a 503 and records 143",
    cancelled.exitCode === 143 && seen.jobCancels === 2,
    `cancels=${seen.jobCancels} ${JSON.stringify(cancelled)}`,
  );
  const createsBefore = seen.jobCreates;
  let flakyJob: unknown;
  try {
    await jm.startJob("flaky");
  } catch (e) {
    flakyJob = e;
  }
  check(
    "a 503 on startJob is not resent, since the job may have started",
    (flakyJob as SmolError)?.retryable === true && seen.jobCreates === createsBefore + 1,
    `creates=${seen.jobCreates - createsBefore}`,
  );

  console.log(`\n${passed} passed, ${failed} failed`);
  server.close();
  if (failed > 0) process.exit(1);
}

main().catch((e) => {
  console.error("cloud-mock crashed:", e);
  server.close();
  process.exit(1);
});
