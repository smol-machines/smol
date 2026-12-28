"""Cloud-transport test against a local mock of smolfleet /v1 (no VM, no real net).

Mirrors the Node ``test/cloud-mock.ts``: verifies the wire shapes the SDK sends
(tagged source, nested camelCase resources, network.mode, argv command, camelCase
exec response) and the routes/verbs, plus NotSupported gating.
"""

import asyncio
import base64
import json
import sys
import threading
import urllib.parse
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python"))

from smol import AsyncMachine, ConnectOptions, ExecOptions, InvalidConfigError, Machine, MachineConfig, MountSpec, NotSupportedError, PortSpec, ResourceSpec, SmolError  # noqa: E402
from smol.transport import _cloud_fetch  # noqa: E402  (internal — asserts request-id surfacing)

MACHINE_ID = "mach-test123"
CLONE_ID = "mach-clone456"
captured: dict = {"hits": [], "create_body": None, "exec_body": None, "file": None}
readiness_gets: dict[str, int] = {}


def readiness_response(machine_id: str, ready_after: int, state: str = "started") -> dict:
    readiness_gets[machine_id] = readiness_gets.get(machine_id, 0) + 1
    ready = readiness_gets[machine_id] >= ready_after
    return {
        "id": machine_id,
        "state": state,
        "ready": ready,
        "readyAt": "2026-07-22T20:01:41.152Z" if ready else None,
    }


def cache_disk_info(version: int) -> dict:
    return {
        "id": "cdisk-1", "name": "deps", "sizeGb": 20, "mountPath": "/cache",
        "latestVersion": version,
        "versions": [{"version": version, "sizeBytes": 262144, "sha256": "ab" * 32, "createdAt": ""}],
        "createdAt": "",
    }


def volume_info() -> dict:
    return {"id": "vol-1", "name": "pgdata", "nodeId": "", "sizeGb": 20, "status": "available",
            "createdAt": "2026-12-26T00:00:00Z", "durability": "durable"}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *a):  # silence
        pass

    def _auth_ok(self) -> bool:
        return self.headers.get("authorization") == "Bearer smk_testkey"

    def _send(self, code: int, body: bytes = b"", ctype: str = "application/json", headers: dict | None = None):
        self.send_response(code)
        # The real control plane sets x-request-id on every response; mirror it
        # so the SDK's error-message surfacing can be asserted.
        self.send_header("x-request-id", "req-test-xyz")
        for name, value in (headers or {}).items():
            self.send_header(name, value)
        if body:
            self.send_header("content-type", ctype)
        self.end_headers()
        if body:
            self.wfile.write(body)

    def _read(self) -> bytes:
        n = int(self.headers.get("content-length", 0))
        return self.rfile.read(n) if n else b""

    def _problem(self, status: int, code: str, detail: str, retry_after: str) -> None:
        body = json.dumps({"status": status, "code": code, "detail": detail, "retryable": True}).encode()
        self._send(status, body, "application/problem+json", {"retry-after": retry_after})

    def _jobs(self, method: str):
        """mach-jobs keeps detached jobs: j1 runs until its third status read,
        and its stdout ends in a byte that is not UTF-8."""
        jobs = captured.setdefault("jobs", {})
        stdout = b"line1\nline2\n\xff"
        public = lambda j: {k: v for k, v in j.items() if k != "reads"}
        path, _, query = self.path.partition("?")
        if path == "/v1/machines/mach-jobs":
            return self._send(200, json.dumps({"id": "mach-jobs", "name": "jobs", "state": "started", "ready": True}).encode())
        if path == "/v1/machines/mach-jobs/jobs" and method == "POST":
            captured["job_creates"] = captured.get("job_creates", 0) + 1
            body = json.loads(self._read() or b"{}")
            captured["job_body"] = body
            if body.get("command") == "flaky":
                return self._problem(503, "unavailable", "node restarting", "0")
            cmd = body["command"] if isinstance(body["command"], list) else ["sh", "-c", body["command"]]
            job = {"id": f"j{len(jobs) + 1}", "machineId": "mach-jobs", "command": cmd, "state": "running",
                   "createdAt": "2026-10-12T06:00:00Z", "reads": 0}
            jobs[job["id"]] = job
            return self._send(202, json.dumps(public(job)).encode())
        if path == "/v1/machines/mach-jobs/jobs":
            return self._send(200, json.dumps({"jobs": [public(j) for j in reversed(list(jobs.values()))]}).encode())
        parts = path.split("/")[5:]
        job = jobs.get(parts[0]) if parts else None
        if job is None:
            return self._send(404, json.dumps({"status": 404, "code": "not_found", "detail": "no such job"}).encode())
        tail = parts[1] if len(parts) > 1 else ""
        if method == "GET" and not tail:
            job["reads"] += 1
            if job["state"] == "running" and job["reads"] >= 3:
                job.update(state="exited", exitCode=0, finishedAt="2026-10-12T06:00:05Z")
            return self._send(200, json.dumps({**public(job), "stdoutBytes": len(stdout), "stderrBytes": 0}).encode())
        if method == "GET" and tail == "output":
            q = dict(urllib.parse.parse_qsl(query))
            captured.setdefault("output_queries", []).append(query)
            data = stdout if q.get("stream", "stdout") == "stdout" else b""
            offset = int(q.get("offset", 0))
            chunk = data[offset:offset + min(int(q.get("limit", 5)), 5)]
            nxt = offset + len(chunk)
            return self._send(200, json.dumps({
                "stream": q.get("stream", "stdout"), "offset": offset, "nextOffset": nxt,
                "data": chunk.decode("utf-8", "replace"), "dataB64": base64.b64encode(chunk).decode(),
                "eof": job["state"] != "running" and nxt >= len(data),
            }).encode())
        if method == "POST" and tail == "cancel":
            captured["job_cancels"] = captured.get("job_cancels", 0) + 1
            if captured["job_cancels"] == 1:
                return self._problem(503, "unavailable", "node restarting", "0")
            job.update(state="exited", exitCode=143, finishedAt="2026-10-12T06:00:09Z")
            return self._send(202, json.dumps(public(job)).encode())
        return self._send(404, b"no route")

    def do_POST(self):
        captured["hits"].append(f"POST {self.path}")
        if not self._auth_ok():
            return self._send(401, b"bad token")
        if self.path.startswith("/v1/machines/mach-jobs"):
            return self._jobs("POST")
        # mach-flaky: an exec is rate limited once, then its machine goes away
        # under the next one.
        if self.path == "/v1/machines/mach-flaky/exec":
            # Drain the body: closing with it unread can reset the connection
            # before the client reads the answer.
            self._read()
            captured["flaky_execs"] = captured.get("flaky_execs", 0) + 1
            if captured["flaky_execs"] == 1:
                return self._problem(429, "too_many_requests", "rate limit exceeded", "0")
            if captured["flaky_execs"] == 2:
                return self._send(200, json.dumps({"exitCode": 0, "stdout": "ok\n", "stderr": ""}).encode())
            return self._problem(
                503, "machine_interrupted",
                "exec failed: the machine stopped or became unreachable while the command was running", "2",
            )
        if self.path in ("/v1/filesystems", "/v1/volumes"):
            captured[self.path] = json.loads(self._read() or b"{}")
            if self.path == "/v1/filesystems":
                return self._send(201)  # the control plane answers with no body
            return self._send(200, json.dumps(volume_info()).encode())
        if self.path == "/v1/cache-disks":
            captured["cache_disk_create"] = json.loads(self._read() or b"{}")
            return self._send(201, json.dumps(cache_disk_info(0)).encode())
        if self.path.endswith("/cache-disk/publish"):
            captured["cache_disk_publish"] = self.path
            return self._send(200, json.dumps({"cacheDisk": cache_disk_info(1),
                                               "version": cache_disk_info(1)["versions"][0]}).encode())
        if self.path == "/v1/machines":
            captured["create_body"] = json.loads(self._read() or b"{}")
            return self._send(201, json.dumps({
                "id": MACHINE_ID, "name": captured["create_body"].get("name") or "auto",
                "source": captured["create_body"].get("source"), "state": "stopped",
                "resources": {"cpus": 1, "memoryMb": 512}, "network": {"mode": "blocked"},
                "env": {}, "ephemeral": False,
                "createdAt": "2026-05-30T00:00:00Z", "updatedAt": "2026-05-30T00:00:00Z",
            }).encode())
        if self.path.startswith(f"/v1/machines/{MACHINE_ID}/start"):
            captured["start_path"] = self.path  # carries ?forkable=true when set
            return self._send(200, json.dumps({"id": MACHINE_ID, "state": "started"}).encode())
        if self.path == f"/v1/machines/{MACHINE_ID}/checkpoints":
            captured["checkpoint_created"] = True
            return self._send(201, json.dumps({
                "id": "ckpt-1", "machineId": MACHINE_ID, "status": "available",
                "sizeBytes": 4096, "arch": "amd64", "createdAt": "2026-08-26T00:00:00Z",
                "downloadUrl": "/v1/checkpoints/ckpt-1/download",
            }).encode())
        if self.path == "/v1/checkpoints":
            captured["upload_body"] = json.loads(self._read() or b"{}")
            base = f"http://{self.headers.get('host')}"
            return self._send(201, json.dumps({
                "checkpoint": {"id": "ckpt-up", "machineId": "", "status": "uploading",
                               "sizeBytes": captured["upload_body"]["sizeBytes"], "arch": "",
                               "createdAt": "2026-10-04T00:00:00Z"},
                "partSizeBytes": 6,
                "uploadUrls": [f"{base}/upload/1", f"{base}/upload/2"],
                "expiresAt": "2026-10-04T06:00:00Z",
            }).encode())
        if self.path == "/v1/checkpoints/ckpt-up/complete":
            parts = captured.get("parts", {})
            captured["uploaded"] = parts.get("/upload/1", b"") + parts.get("/upload/2", b"")
            return self._send(200, json.dumps({
                "id": "ckpt-up", "machineId": "", "status": "available",
                "sizeBytes": len(captured["uploaded"]), "arch": "arm64",
                "createdAt": "2026-10-04T00:00:00Z",
            }).encode())
        if self.path == "/v1/checkpoints/ckpt-up/restore":
            captured["upload_restore_body"] = json.loads(self._read() or b"{}")
            return self._send(201, json.dumps({
                "id": "mach-restored", "name": captured["upload_restore_body"]["name"], "state": "stopped"
            }).encode())
        if self.path == "/v1/checkpoints/ckpt-1/restore":
            captured["restore_body"] = json.loads(self._read() or b"{}")
            return self._send(201, json.dumps({
                "id": "mach-restored", "name": captured["restore_body"]["name"], "state": "stopped"
            }).encode())
        if self.path == "/v1/machines/mach-restored/start?waitReady=true":
            return self._send(200, json.dumps({"id": "mach-restored", "state": "started"}).encode())
        if self.path == f"/v1/machines/{MACHINE_ID}/port-links":
            captured["port_links_posts"] = captured.get("port_links_posts", 0) + 1
            return self._send(200, json.dumps({"urls": {
                "3000": "https://p3000-tok.apps.example", "8080": "https://p8080-tok.apps.example",
            }}).encode())
        if self.path == f"/v1/machines/{MACHINE_ID}/resize":
            captured["resize_body"] = json.loads(self._read() or b"{}")
            body = captured["resize_body"]
            return self._send(200, json.dumps({
                "id": MACHINE_ID, "name": "py-golden", "state": "started",
                "source": {"type": "image", "reference": "alpine:latest"},
                "resources": {"cpus": body.get("cpus", 2), "memoryMb": body.get("memoryMb", 1024),
                              "diskGb": body.get("diskGb")},
                "network": {"mode": "blocked"}, "env": {}, "ephemeral": False, "ports": [],
            }).encode())
        if self.path == f"/v1/machines/{MACHINE_ID}/branches":
            captured["fork_body"] = json.loads(self._read() or b"{}")
            if captured["fork_body"].get("name") == "legacy-branch":
                captured["new_branch_returned_404"] = True
                return self._send(404, json.dumps({
                    "code": "NOT_FOUND", "error": "route not found"
                }).encode())
            return self._send(201, json.dumps({
                "id": CLONE_ID, "name": captured["fork_body"].get("name") or "clone",
                "source": {"type": "image", "reference": "alpine:3.20"}, "state": "started",
                "resources": {"cpus": 2, "memoryMb": 1024}, "network": {"mode": "open"},
                "env": {}, "ephemeral": False, "ports": captured["fork_body"].get("ports") or [],
                "createdAt": "2026-05-30T00:00:00Z", "updatedAt": "2026-05-30T00:00:00Z",
            }).encode())
        if self.path == f"/v1/machines/{MACHINE_ID}/share":
            return self._send(200, json.dumps({
                "token": "msh_tok123",
                "url": "https://app-abc.apps.smolmachines.com?t=msh_tok123",
            }).encode())
        if self.path == f"/v1/machines/{CLONE_ID}/share":
            # No apps domain configured: a token and no url.
            return self._send(200, json.dumps({"token": "msh_tok456"}).encode())
        if self.path == f"/v1/machines/{MACHINE_ID}/fork":
            captured["legacy_fork_body"] = json.loads(self._read() or b"{}")
            return self._send(201, json.dumps({
                "id": CLONE_ID, "name": captured["legacy_fork_body"]["name"],
                "source": {"type": "image", "reference": "alpine:3.20"}, "state": "started",
                "resources": {"cpus": 2, "memoryMb": 1024}, "network": {"mode": "open"},
                "env": {}, "ephemeral": False, "ports": [],
                "createdAt": "2026-05-30T00:00:00Z", "updatedAt": "2026-05-30T00:00:00Z",
            }).encode())
        if self.path == f"/v1/machines/{MACHINE_ID}/branches/batch":
            captured["fork_batch_body"] = json.loads(self._read() or b"{}")
            body = captured["fork_batch_body"]
            if body.get("namePrefix") == "legacy":
                captured["new_branch_batch_returned_404"] = True
                return self._send(404, json.dumps({
                    "code": "NOT_FOUND", "error": "route not found"
                }).encode())
            names = body.get("names")
            n = body.get("count") or len(names or [])
            prefix = body.get("namePrefix") or "golden"
            clones = []
            for i in range(n):
                clones.append({
                    "id": f"mach-b{i + 1}",
                    "name": names[i] if names else f"{prefix}-{i + 1}",
                    "source": {"type": "image", "reference": "alpine:3.20"}, "state": "started",
                    "resources": {"cpus": 2, "memoryMb": 1024}, "network": {"mode": "open"},
                    "env": {}, "ephemeral": False, "ports": body.get("ports") or [],
                    "createdAt": "2026-05-30T00:00:00Z", "updatedAt": "2026-05-30T00:00:00Z",
                })
            return self._send(201, json.dumps({"clones": clones}).encode())
        if self.path == f"/v1/machines/{MACHINE_ID}/fork-batch":
            captured["legacy_fork_batch_body"] = json.loads(self._read() or b"{}")
            body = captured["legacy_fork_batch_body"]
            clones = [{
                "id": f"mach-b{i + 1}", "name": f"legacy-{i + 1}",
                "source": {"type": "image", "reference": "alpine:3.20"}, "state": "started",
                "resources": {"cpus": 2, "memoryMb": 1024}, "network": {"mode": "open"},
                "env": {}, "ephemeral": False, "ports": [],
                "createdAt": "2026-05-30T00:00:00Z", "updatedAt": "2026-05-30T00:00:00Z",
            } for i in range(body.get("count") or 0)]
            return self._send(201, json.dumps({"clones": clones}).encode())
        if self.path == f"/v1/machines/{MACHINE_ID}/assign":
            captured["assign_body"] = json.loads(self._read() or b"{}")
            return self._send(201, json.dumps({
                "leaseId": captured["assign_body"].get("leaseId"),
                "machineId": "mach-ep1", "ownerToken": "tok_secret", "state": "ready",
                "machine": {
                    "id": "mach-ep1", "name": "ep-1",
                    "source": {"type": "image", "reference": "alpine:3.20"}, "state": "started",
                    "resources": {"cpus": 2, "memoryMb": 1024}, "network": {"mode": "open"},
                    "env": {}, "ephemeral": False, "ports": [],
                    "createdAt": "2026-05-30T00:00:00Z", "updatedAt": "2026-05-30T00:00:00Z",
                },
            }).encode())
        if self.path.startswith("/v1/leases/") and self.path.endswith("/heartbeat"):
            captured["heartbeat_body"] = json.loads(self._read() or b"{}")
            return self._send(200, json.dumps(
                {"leaseId": "task-99", "machineId": "mach-ep1", "state": "ready"}).encode())
        if self.path.startswith("/v1/leases/") and self.path.endswith("/complete"):
            captured["complete_body"] = json.loads(self._read() or b"{}")
            return self._send(200, json.dumps(
                {"leaseId": "task-99", "machineId": "mach-ep1", "state": "completed"}).encode())
        if self.path == f"/v1/machines/{MACHINE_ID}/export":
            self._read()
            captured["exported"] = True
            return self._send(200, json.dumps({"reference": "registry.smolmachines.com/t/cloud-test:latest"}).encode())
        if self.path == f"/v1/machines/{MACHINE_ID}/exec":
            captured["exec_body"] = json.loads(self._read() or b"{}")
            if captured["exec_body"].get("background"):
                return self._send(200, json.dumps({"stdout": "pid=4242\n", "stderr": "", "exitCode": 0}).encode())
            return self._send(200, json.dumps({
                "stdout": "hello\n", "stderr": "", "exitCode": 0,
                "durationMs": 12, "machineId": MACHINE_ID,
                "stdoutTruncated": True, "stderrTruncated": False,
                # Byte-exact output includes a non-UTF-8 byte (0xFF) the lossy text
                # can't hold — proves the SDK decodes b64, not the text.
                "stdoutB64": base64.b64encode(bytes([0x68, 0x69, 0xFF])).decode(),
            }).encode())
        # Clone exec — reward_fork forks MACHINE_ID -> CLONE_ID, grades in the
        # clone, then deletes it. Distinct stdout proves the grader ran in the
        # CLONE, not the parent.
        if self.path == f"/v1/machines/{CLONE_ID}/exec":
            captured["reward_exec_body"] = json.loads(self._read() or b"{}")
            return self._send(200, json.dumps({
                "stdout": "reward-clone-exec-ok\n", "stderr": "", "exitCode": 0,
                "durationMs": 5, "machineId": CLONE_ID,
                "stdoutTruncated": False, "stderrTruncated": False,
            }).encode())
        if self.path == f"/v1/machines/{MACHINE_ID}/stop":
            return self._send(200, json.dumps({"id": MACHINE_ID, "state": "stopped"}).encode())
        return self._send(404, b"no route")

    def do_GET(self):
        captured["hits"].append(f"GET {self.path}")
        if not self._auth_ok():
            return self._send(401, b"bad token")
        if self.path.startswith("/v1/machines/mach-jobs"):
            return self._jobs("GET")
        if self.path == f"/v1/machines/{MACHINE_ID}/metrics":
            return self._send(200, json.dumps({
                "machineId": MACHINE_ID, "at": "2026-11-23T10:00:00.000Z", "state": "started",
                "vcpus": 2, "memoryLimitMb": 4096, "cpuMillis": 1500, "memoryMb": 812,
                "rssMb": None, "diskGb": 20, "egressBytes": 4096,
            }).encode())
        if self.path == "/v1/credentials":
            return self._send(200, json.dumps([{"name": "gh", "envVar": "GH_TOKEN", "hosts": ["api.github.com"],
                                                "createdAt": "", "updatedAt": ""}]).encode())
        # mach-flaky: reads are briefly unavailable twice, then answer.
        if self.path == "/v1/machines/mach-flaky":
            captured["flaky_gets"] = captured.get("flaky_gets", 0) + 1
            if captured["flaky_gets"] <= 2:
                return self._problem(503, "unavailable", "node restarting", "0")
            return self._send(200, json.dumps({"id": "mach-flaky", "name": "flaky", "state": "started", "ready": True}).encode())
        if self.path == "/v1/machines" or self.path.startswith("/v1/machines?"):
            captured["list_path"] = self.path
            return self._send(200, json.dumps({"machines": [{
                "id": MACHINE_ID, "name": "cloud-test", "state": "started", "ephemeral": False,
                "labels": {"team": "x"}, "source": {"type": "image", "reference": "alpine"},
            }]}).encode())
        if self.path.startswith(f"/v1/machines/{MACHINE_ID}/logs"):
            captured["logs_path"] = self.path
            return self._send(200, b"boot ok\nserving\n", ctype="text/plain; charset=utf-8")
        if self.path == "/v1/filesystems":
            return self._send(200, json.dumps([
                {"name": "project", "storedBytes": 42, "retentionDays": 30, "shared": True}]).encode())
        if self.path == "/v1/volumes":
            return self._send(200, json.dumps([volume_info()]).encode())
        if self.path == "/v1/volumes/vol-1":
            return self._send(200, json.dumps(volume_info()).encode())
        if self.path == "/v1/cache-disks":
            return self._send(200, json.dumps({"cacheDisks": [cache_disk_info(0)]}).encode())
        if self.path.startswith("/v1/cache-disks/"):
            captured["cache_disk_get"] = self.path[len("/v1/cache-disks/"):]
            return self._send(200, json.dumps(cache_disk_info(0)).encode())
        if self.path == f"/v1/machines/{MACHINE_ID}":
            return self._send(200, json.dumps({**readiness_response(MACHINE_ID, 2),
                                               "ports": captured.get("ports", [])}).encode())
        if self.path == f"/v1/machines/{MACHINE_ID}/checkpoints":
            return self._send(200, json.dumps([{
                "id": "ckpt-1", "machineId": MACHINE_ID, "status": "available",
                "sizeBytes": 4096, "arch": "amd64", "createdAt": "2026-08-26T00:00:00Z",
                "downloadUrl": "/v1/checkpoints/ckpt-1/download",
            }]).encode())
        if self.path == "/v1/machines/mach-restored":
            return self._send(200, json.dumps({
                "id": "mach-restored", "state": "running", "ready": True
            }).encode())
        if self.path == "/v1/machines/mach-wait":
            return self._send(200, json.dumps(readiness_response("mach-wait", 5)).encode())
        if self.path == "/v1/machines/mach-timeout":
            return self._send(200, json.dumps(readiness_response("mach-timeout", sys.maxsize)).encode())
        if self.path == "/v1/machines/mach-stopped":
            return self._send(
                200,
                json.dumps(readiness_response("mach-stopped", sys.maxsize, "stopped")).encode(),
            )
        if self.path == f"/v1/machines/{CLONE_ID}":
            return self._send(200, json.dumps({"id": CLONE_ID, "state": "started", "ready": True}).encode())
        # Lease status read (GET /v1/leases/:id) — outcome after completion.
        if self.path.startswith("/v1/leases/"):
            return self._send(200, json.dumps({
                "leaseId": "task-100", "machineId": "mach-ep1", "state": "completed",
                "reason": "done", "score": 0.9, "result": {"passed": 3},
            }).encode())
        # Readiness for the assigned episode clone.
        if self.path.startswith("/v1/machines/mach-ep"):
            mid = self.path.rsplit("/", 1)[-1]
            return self._send(200, json.dumps({"id": mid, "state": "started", "ready": True}).encode())
        # Readiness for batch-fork clones (mach-b1, mach-b2, …).
        if self.path.startswith("/v1/machines/mach-b"):
            mid = self.path.rsplit("/", 1)[-1]
            return self._send(200, json.dumps({"id": mid, "state": "started", "ready": True}).encode())
        # The connect bridge: GET /v1/machines/:id/connect/:port[/rest]. Echo the
        # path + auth so the SDK's endpoint()/request() wiring can be asserted.
        if self.path.startswith(f"/v1/machines/{MACHINE_ID}/connect/"):
            captured["connect_path"] = self.path
            return self._send(200, json.dumps({"ok": True, "path": self.path}).encode())
        if self.path.startswith(f"/v1/machines/{MACHINE_ID}/files/"):
            return self._send(200, captured.get("file") or b"", "application/octet-stream")
        return self._send(404, b"no route")

    def do_PATCH(self):
        captured["hits"].append(f"PATCH {self.path}")
        if not self._auth_ok():
            return self._send(401, b"bad token")
        if self.path == f"/v1/machines/{MACHINE_ID}/labels":
            captured.setdefault("label_bodies", []).append(json.loads(self._read() or b"{}"))
            return self._send(200, json.dumps({"id": MACHINE_ID, "state": "started"}).encode())
        return self._send(404, b"not found")

    def do_PUT(self):
        captured["hits"].append(f"PUT {self.path}")
        if self.path.startswith("/upload/"):
            # Pre-signed storage URLs carry no API key.
            captured["upload_auth"] = self.headers.get("authorization")
            captured.setdefault("parts", {})[self.path] = self._read()
            return self._send(200)
        if not self._auth_ok():
            return self._send(401, b"bad token")
        if self.path.startswith(f"/v1/machines/{MACHINE_ID}/files/"):
            captured["file"] = self._read()
            return self._send(200, b"{}")
        if self.path == f"/v1/machines/{MACHINE_ID}/env":
            captured.setdefault("env_bodies", []).append(json.loads(self._read() or b"{}"))
            return self._send(200, json.dumps({"id": MACHINE_ID, "state": "started"}).encode())
        if self.path == f"/v1/machines/{MACHINE_ID}/network":
            asked = json.loads(self._read() or b"{}")
            captured.setdefault("network_bodies", []).append(asked)
            return self._send(200, json.dumps({"id": MACHINE_ID, "state": "started",
                                               "network": asked}).encode())
        if self.path == f"/v1/machines/{MACHINE_ID}/ports":
            asked = json.loads(self._read() or b"{}")
            captured.setdefault("ports_bodies", []).append(asked)
            # The node picks host ports; a kept port keeps its own.
            current = captured.get("ports", [])
            captured["ports"] = [
                {"port": p["port"],
                 "hostPort": next((c["hostPort"] for c in current if c["port"] == p["port"]),
                                  31000 + len(current) + i)}
                for i, p in enumerate(asked["ports"])
            ]
            return self._send(200, json.dumps({"id": MACHINE_ID, "state": "started",
                                               "ports": captured["ports"]}).encode())
        if self.path == f"/v1/machines/{MACHINE_ID}/credentials":
            captured.setdefault("machine_credential_bodies", []).append(json.loads(self._read() or b"{}"))
            return self._send(200, json.dumps({"id": MACHINE_ID, "state": "started"}).encode())
        if self.path.startswith("/v1/credentials/"):
            captured.setdefault("credential_puts", []).append(
                {"name": self.path[len("/v1/credentials/"):], "body": json.loads(self._read() or b"{}")}
            )
            return self._send(200, b'{"name":"n","envVar":"K","hosts":[],"createdAt":"","updatedAt":""}')
        return self._send(404, b"no route")

    def do_DELETE(self):
        captured["hits"].append(f"DELETE {self.path}")
        if not self._auth_ok():
            return self._send(401, b"bad token")
        if self.path == "/v1/filesystems/busy":
            return self._problem(503, "unavailable", "try again", "0")
        if self.path.startswith("/v1/filesystems/"):
            return self._send(202)
        if self.path == "/v1/volumes/vol-1":
            return self._send(204)
        if self.path.startswith("/v1/cache-disks/"):
            captured["cache_disk_delete"] = self.path[len("/v1/cache-disks/"):]
            return self._send(204)
        if self.path == f"/v1/machines/{MACHINE_ID}/share":
            captured["unshared"] = True
            return self._send(204)
        if self.path == f"/v1/machines/{MACHINE_ID}/port-links":
            return self._send(204)
        if self.path == "/v1/checkpoints/ckpt-old":
            return self._send(204)
        if self.path == f"/v1/machines/{MACHINE_ID}":
            return self._send(204)
        if self.path == f"/v1/machines/{CLONE_ID}":
            captured["clone_deleted"] = True
            return self._send(204)
        return self._send(404, b"no route")


def main() -> int:
    server = HTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    t = threading.Thread(target=server.serve_forever, daemon=True)
    t.start()
    base = f"http://127.0.0.1:{port}"

    passed = failed = 0

    def check(name: str, cond: bool, detail: str = ""):
        nonlocal passed, failed
        if cond:
            passed += 1
            print(f"  ok {name}")
        else:
            failed += 1
            print(f"  FAIL {name} {detail}")

    try:
        m = Machine.create(
            MachineConfig(image="alpine:3.20", command=["sleep", "infinity"],
                          forkable=True, env={"FOO": "bar"}, workdir="/app",
                          resources=ResourceSpec(cpus=2, memory_mb=1024, network=True)),
            ConnectOptions(target="cloud", base_url=base, api_key="smk_testkey"),
        )
        cb = captured["create_body"]
        check("create hit POST /v1/machines", "POST /v1/machines" in captured["hits"])
        check("source is tagged image reference",
              cb["source"] == {"type": "image", "reference": "alpine:3.20"}, str(cb.get("source")))
        check("resources nested camelCase", cb["resources"].get("cpus") == 2 and cb["resources"].get("memoryMb") == 1024,
              str(cb.get("resources")))
        check("network mode open", cb.get("network") == {"mode": "open"}, str(cb.get("network")))
        check("create sends env as a plain map", cb.get("env") == {"FOO": "bar"}, str(cb.get("env")))
        check("create sends workdir", cb.get("workdir") == "/app", str(cb.get("workdir")))
        check("create sends command override",
              cb.get("command") == ["sleep", "infinity"], str(cb.get("command")))
        check("waited for ready (GET machine)", any(h.startswith(f"GET /v1/machines/{MACHINE_ID}") for h in captured["hits"]))
        check("Machine.create() waited past started/ready=false",
              readiness_gets.get(MACHINE_ID, 0) >= 2, str(readiness_gets.get(MACHINE_ID, 0)))
        check("name from response", m.name == "auto", m.name)
        check("forkable start passes ?forkable=true", "forkable=true" in captured.get("start_path", ""),
              captured.get("start_path"))

        # --- readiness: `started` but the unambiguous ready flag is separate ---
        check("state() over REST", m.state() == "started", m.state())
        check("ready() reads the readiness flag", m.ready() is True)
        check("ready_at() reads the readiness timestamp",
              m.ready_at() == "2026-07-22T20:01:41.152Z", str(m.ready_at()))

        checkpoint = m.checkpoint()
        check("checkpoint() captures durable live state",
              captured.get("checkpoint_created") is True
              and checkpoint.id == "ckpt-1" and checkpoint.size_bytes == 4096,
              str(checkpoint))
        checkpoints = m.checkpoints()
        check("checkpoints() lists captured state",
              len(checkpoints) == 1 and checkpoints[0].arch == "amd64", str(checkpoints))
        restored = Machine.restore_checkpoint(
            "ckpt-1", "restored",
            ConnectOptions(target="cloud", base_url=base, api_key="smk_testkey"),
        )
        check("restore_checkpoint() returns a ready machine",
              captured.get("restore_body", {}).get("name") == "restored"
              and restored.id == "mach-restored" and restored.ready(),
              str(captured.get("restore_body")))
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            laptop = Path(tmp) / "laptop.checkpoint"
            laptop.write_bytes(b"0123456789")
            progress: list = []
            info = Machine.upload_checkpoint(
                str(laptop),
                ConnectOptions(target="cloud", base_url=base, api_key="smk_testkey"),
                lambda sent, total: progress.append((sent, total)),
            )
            check("upload_checkpoint() sends each slice and completes",
                  info["id"] == "ckpt-up" and captured.get("uploaded") == b"0123456789"
                  and captured["upload_body"] == {"sizeBytes": 10},
                  str(captured.get("uploaded")))
            check("...without sending the API key to storage", captured.get("upload_auth") is None)
            check("...and reports progress to the end", progress[-1] == (10, 10), str(progress[-3:]))
            captured["parts"] = {}
            moved = Machine.restore_checkpoint(
                str(laptop), "moved",
                ConnectOptions(target="cloud", base_url=base, api_key="smk_testkey"),
                network=True,
            )
            body = captured.get("upload_restore_body", {})
            check("restoring a local file in the cloud uploads it and opens the network",
                  moved.id == "mach-restored" and captured.get("uploaded") == b"0123456789"
                  and body.get("name") == "moved" and body.get("network") == {"mode": "open"},
                  str(body))
        m.wait_until_ready(timeout_s=2, interval_s=0.05)
        check("wait_until_ready() resolves on ready", True)

        # connect() only attaches. A caller must explicitly wait, and "started"
        # must not short-circuit the control plane's ready=False signal.
        connected = Machine.connect(
            "mach-wait", ConnectOptions(target="cloud", base_url=base, api_key="smk_testkey")
        )
        check("connected started machine is not yet usable",
              connected.state() == "started" and connected.ready() is False)
        before_wait = readiness_gets["mach-wait"]
        connected.wait_until_ready(timeout_s=0.5, interval_s=0.01)
        check("wait_until_ready() polls through started/ready=false",
              readiness_gets["mach-wait"] - before_wait >= 2,
              str(readiness_gets["mach-wait"] - before_wait))

        never_ready = Machine.connect(
            "mach-timeout", ConnectOptions(target="cloud", base_url=base, api_key="smk_testkey")
        )
        timeout_error = None
        try:
            never_ready.wait_until_ready(timeout_s=0.025, interval_s=0.005)
        except SmolError as e:
            timeout_error = e
        timeout_message = str(timeout_error)
        check("readiness timeout reports machine, state, and duration",
              timeout_error is not None
              and timeout_error.code == "TIMEOUT"
              and "mach-timeout" in timeout_message
              and "0.025s" in timeout_message
              and "state=started" in timeout_message,
              timeout_message)

        stopped = Machine.connect(
            "mach-stopped", ConnectOptions(target="cloud", base_url=base, api_key="smk_testkey")
        )
        terminal_error = None
        try:
            stopped.wait_until_ready(timeout_s=0.1, interval_s=0.005)
        except SmolError as e:
            terminal_error = e
        terminal_message = str(terminal_error)
        check("terminal state fails readiness with a useful error",
              terminal_error is not None
              and "mach-stopped" in terminal_message
              and "stopped before becoming ready" in terminal_message,
              terminal_message)
        check("waiting on a stopped machine says to start it",
              "call start() first" in terminal_message, terminal_message)

        # --- connect bridge: authed endpoint URL + request to a published port ---
        ep = m.endpoint(80)
        check("endpoint() builds the connect-bridge http_url",
              ep.http_url == f"{base}/v1/machines/{MACHINE_ID}/connect/80", ep.http_url)
        check("endpoint() derives a ws url",
              ep.ws_url == f"{base.replace('http', 'ws', 1)}/v1/machines/{MACHINE_ID}/connect/80", ep.ws_url)
        check("endpoint() carries Bearer auth", ep.headers.get("authorization") == "Bearer smk_testkey",
              str(ep.headers))
        check("endpoint(port, path) appends the sub-path",
              m.endpoint(80, "/healthz").http_url == f"{base}/v1/machines/{MACHINE_ID}/connect/80/healthz",
              m.endpoint(80, "/healthz").http_url)
        body = json.loads(m.request(80, "healthz").decode())
        check("request() reaches the guest port through the authed bridge",
              body.get("ok") is True and captured.get("connect_path") == f"/v1/machines/{MACHINE_ID}/connect/80/healthz",
              str(captured.get("connect_path")))

        # --- delete a stored checkpoint by id ---
        Machine.delete_checkpoint("ckpt-old", ConnectOptions(target="cloud", base_url=base, api_key="smk_testkey"))
        check("delete_checkpoint sends DELETE /v1/checkpoints/<id>",
              "DELETE /v1/checkpoints/ckpt-old" in captured["hits"])

        # --- resize: grow the running machine in place ---
        grown = m.resize(cpus=4, memory_mb=4096, storage_gb=40)
        check("resize hit POST /resize", f"POST /v1/machines/{MACHINE_ID}/resize" in captured["hits"])
        check("resize sends the cloud field names (diskGb for the one disk)",
              captured.get("resize_body") == {"cpus": 4, "memoryMb": 4096, "diskGb": 40},
              str(captured.get("resize_body")))
        check("resize returns the new size",
              (grown.cpus, grown.memory_mb, grown.storage_gb) == (4, 4096, 40), str(grown))
        try:
            m.resize(overlay_gb=10)
            check("resize refuses overlay_gb on the cloud", False, "did not raise")
        except SmolError:
            check("resize refuses overlay_gb on the cloud", True)

        # --- ports: publish and unpublish on the running machine ---
        port = m.publish(3000, host=9999)
        check("publish sends the guest port to PUT /ports",
              captured["ports_bodies"][-1] == {"ports": [{"port": 3000}]}, str(captured.get("ports_bodies")))
        check("publish returns the host port the node picked, not the one asked for",
              (port.guest, port.host, port.protocol) == (3000, 31000, "tcp"), str(port))
        m.publish(8080)
        listed = m.ports()
        check("ports lists both, and 3000 kept its host port",
              len(listed) == 2 and any(p.guest == 3000 and p.host == 31000 for p in listed), str(listed))
        try:
            m.publish(53, protocol="udp")
            check("publish refuses UDP on the cloud", False, "did not raise")
        except SmolError:
            check("publish refuses UDP on the cloud", True)
        m.unpublish(guest=3000)
        check("unpublish sends the remaining set",
              captured["ports_bodies"][-1] == {"ports": [{"port": 8080}]}, str(captured["ports_bodies"][-1]))

        # --- env, labels and metrics on a running machine ---
        m.set_env({"APP_MODE": "prod", "LOG": "debug"})
        check("set_env sends the whole set to PUT /env",
              captured["env_bodies"][-1] == {"env": {"APP_MODE": "prod", "LOG": "debug"}},
              str(captured.get("env_bodies")))
        m.set_labels({"team": "infra", "stale": None})
        check("set_labels sends set and remove to PATCH /labels",
              captured["label_bodies"][-1] == {"labels": {"team": "infra", "stale": None}},
              str(captured.get("label_bodies")))
        metrics = m.metrics()
        check("metrics reads GET /metrics; a reading the node could not take is None",
              metrics.machine_id == MACHINE_ID and metrics.vcpus == 2 and metrics.memory_mb == 812
              and metrics.cpu_millis == 1500 and metrics.rss_mb is None and metrics.disk_used_mb is None,
              str(metrics))

        # --- network policy: replace what an existing machine may reach ---
        m.set_network_policy({"allow_hosts": ["api.github.com"], "allow_cidrs": ["10.0.0.0/8"]})
        check("set_network_policy sends an allow list to PUT /network",
              captured["network_bodies"][-1] == {"mode": "allowCidrs", "cidrs": ["10.0.0.0/8"], "hosts": ["api.github.com"]},
              str(captured.get("network_bodies")))
        m.set_network_policy("allow-all")
        check("allow-all is the open mode", captured["network_bodies"][-1] == {"mode": "open"})
        m.set_network_policy("deny-all")
        check("deny-all is the blocked mode", captured["network_bodies"][-1] == {"mode": "blocked"})
        m.set_network_policy({"allow_hosts": []})
        check("an allow list that names nothing allows nothing",
              captured["network_bodies"][-1] == {"mode": "blocked"})
        try:
            m.set_network_policy({"allowHosts": ["x.com"]})
            check("set_network_policy refuses unknown keys", False, "did not raise")
        except SmolError:
            check("set_network_policy refuses unknown keys", True)

        # --- port links: a login-free URL per published port ---
        links = m.port_links()
        check("port_links returns each port's URL, keyed by int",
              links == {3000: "https://p3000-tok.apps.example", 8080: "https://p8080-tok.apps.example"}, str(links))
        m.revoke_port_links()
        check("revoke_port_links sends DELETE /port-links",
              f"DELETE /v1/machines/{MACHINE_ID}/port-links" in captured["hits"])

        # --- branch: live-RAM child over the cloud ---
        clone = m.branch(
            "rollout-1",
            ports=[PortSpec(host=18080, guest=80)],
            branchable=True,
        )
        check("branch hit POST /branches", f"POST /v1/machines/{MACHINE_ID}/branches" in captured["hits"])
        check("fork body carries clone name", captured["fork_body"].get("name") == "rollout-1",
              str(captured.get("fork_body")))
        check("fork ports mapped guest+hostPort",
              captured["fork_body"].get("ports") == [{"port": 80, "hostPort": 18080}],
              str(captured["fork_body"].get("ports")))
        check("branch can promote the child to another branch source",
              captured["fork_body"].get("branchable") is True,
              str(captured.get("fork_body")))
        check("fork returns running clone handle", clone.name == "rollout-1" and clone.state() == "started",
              f"{clone.name}/{clone.state()}")
        check("branch leaves the source running by default",
              "freezeSource" not in captured["fork_body"], str(captured.get("fork_body")))
        check("branch omits keepMachineId unless asked",
              "keepMachineId" not in captured["fork_body"], str(captured.get("fork_body")))
        m.branch("kept-id", keep_machine_id=True)
        check("branch(keep_machine_id=True) forwards it",
              captured["fork_body"].get("name") == "kept-id"
              and captured["fork_body"].get("keepMachineId") is True,
              str(captured.get("fork_body")))
        m.branch("frozen-1", freeze_source=True)
        check("branch(freeze_source=True) asks to keep the source as a branch base",
              captured["fork_body"].get("freezeSource") is True, str(captured.get("fork_body")))
        legacy_branch = m.branch("legacy-branch", branchable=True)
        check("branch falls back to legacy /fork",
              captured.get("new_branch_returned_404") is True
              and captured.get("legacy_fork_body", {}).get("forkable") is True
              and legacy_branch.name == "legacy-branch",
              str(captured.get("legacy_fork_body")))

        # --- branch_batch: fan out N children in one transactional call ---
        batch = m.branch_batch(count=3, name_prefix="rollout")
        check("branch_batch hit POST /branches/batch",
              f"POST /v1/machines/{MACHINE_ID}/branches/batch" in captured["hits"])
        check("fork_batch sent the size spec",
              captured["fork_batch_body"].get("count") == 3
              and captured["fork_batch_body"].get("namePrefix") == "rollout",
              str(captured.get("fork_batch_body")))
        check("fork_batch returns N clones in request order",
              len(batch) == 3 and batch[0].name == "rollout-1" and batch[2].name == "rollout-3",
              ",".join(c.name for c in batch))
        check("branch_batch leaves the source running by default",
              "freezeSource" not in captured["fork_batch_body"], str(captured.get("fork_batch_body")))
        m.branch_batch(count=2, name_prefix="kept", keep_machine_id=True)
        check("branch_batch(keep_machine_id=True) forwards it",
              captured["fork_batch_body"].get("keepMachineId") is True,
              str(captured.get("fork_batch_body")))
        m.branch_batch(count=2, name_prefix="frozen", freeze_source=True)
        check("branch_batch(freeze_source=True) asks to keep the source as a branch base",
              captured["fork_batch_body"].get("freezeSource") is True,
              str(captured.get("fork_batch_body")))
        legacy_batch = m.branch_batch(count=2, name_prefix="legacy")
        check("branch_batch falls back to legacy /fork-batch",
              captured.get("new_branch_batch_returned_404") is True
              and captured.get("legacy_fork_batch_body", {}).get("count") == 2
              and len(legacy_batch) == 2,
              str(captured.get("legacy_fork_batch_body")))

        # --- assign: lease an RL episode, heartbeat, auto-complete on context exit ---
        with m.assign("task-99", task={"seed": 7}, secrets={"KEY": "v"}) as ep:
            check("assign hit POST /assign", f"POST /v1/machines/{MACHINE_ID}/assign" in captured["hits"])
            check("assign sent leaseId + task + secrets",
                  captured["assign_body"].get("leaseId") == "task-99"
                  and captured["assign_body"].get("task") == {"seed": 7}
                  and captured["assign_body"].get("secrets") == {"KEY": "v"},
                  str(captured.get("assign_body")))
            check("episode exposes the provisioned clone", ep.machine.name == "ep-1", ep.machine.name)
            ep.heartbeat()
            check("heartbeat hit POST /leases/:id/heartbeat",
                  "POST /v1/leases/task-99/heartbeat" in captured["hits"])
            check("heartbeat sent the owner token",
                  captured.get("heartbeat_body", {}).get("ownerToken") == "tok_secret",
                  str(captured.get("heartbeat_body")))
        check("complete hit POST /leases/:id/complete on context exit",
              "POST /v1/leases/task-99/complete" in captured["hits"])
        check("complete sent owner token + 'done' reason on clean exit",
              captured.get("complete_body", {}).get("ownerToken") == "tok_secret"
              and captured.get("complete_body", {}).get("reason") == "done",
              str(captured.get("complete_body")))

        # --- Machine.id + Machine.start (resume a stopped machine) ---
        check("machine exposes its id (mach-…)", m.id == MACHINE_ID, m.id)
        m.start()  # POST /start + wait-ready (both mocked) — must not raise
        check("start() resumes a stopped machine without error", True)

        # --- complete with a score/result, read the outcome back via status() ---
        ep2 = m.assign("task-100")
        ep2.complete(reason="done", score=0.9, result={"passed": 3})
        check("complete sent score + result",
              captured["complete_body"].get("score") == 0.9
              and captured["complete_body"].get("result") == {"passed": 3},
              str(captured.get("complete_body")))
        st = ep2.status()
        check("status() reads the lease outcome (state + score)",
              st.get("state") == "completed" and st.get("score") == 0.9, str(st))

        # reward_fork: grade in a throwaway clone without touching the original.
        captured["clone_deleted"] = False
        reward = m.reward_fork(["python", "grade.py"])
        check("reward_fork grades in the CLONE (not the parent)",
              reward.stdout.strip() == "reward-clone-exec-ok", reward.stdout)
        check("reward_fork sent the grader command to the clone",
              captured.get("reward_exec_body", {}).get("command") == ["python", "grade.py"],
              str(captured.get("reward_exec_body")))
        check("reward_fork destroys the throwaway clone (cleanup)",
              captured.get("clone_deleted") is True)

        r = m.exec(["echo", "hello"], )
        check("exec hit POST /exec", f"POST /v1/machines/{MACHINE_ID}/exec" in captured["hits"])
        check("exec command sent as argv array", captured["exec_body"]["command"] == ["echo", "hello"],
              str(captured["exec_body"].get("command")))
        check("exec result maps camelCase", r.exit_code == 0 and r.stdout == "hello\n" and r.success is True)
        check("exec surfaces truncation flags",
              r.stdout_truncated is True and r.stderr_truncated is False,
              f"{r.stdout_truncated}/{r.stderr_truncated}")
        check("exec exposes byte-exact stdout_bytes from base64",
              r.stdout_bytes == bytes([0x68, 0x69, 0xFF]),
              r.stdout_bytes.hex())

        m.write_file("/tmp/a b.txt", "payload")
        back = m.read_file("/tmp/a b.txt")
        check("file round-trip over REST (encoded path)", back == b"payload", repr(back))

        try:
            m.run("alpine", ["echo", "x"])
            check("run gated NotSupported on cloud", False, "did not raise")
        except NotSupportedError:
            check("run gated NotSupported on cloud", True)

        try:
            Machine.create(
                MachineConfig(image="alpine:3.20", mounts=[MountSpec(source="/data", target="/data")]),
                ConnectOptions(target="cloud", base_url=base, api_key="smk_testkey"),
            )
            check("cloud create rejects host mounts", False, "did not raise")
        except NotSupportedError:
            check("cloud create rejects host mounts", True)

        try:
            m.sync()
            check("cloud sync is gated as NotSupported", False, "did not raise")
        except NotSupportedError:
            check("cloud sync is gated as NotSupported", True)

        # A credential with a value is stored for the account first; the machine
        # then binds every credential by name, including one already stored.
        from smol import CredentialSpec

        captured["credential_puts"] = []
        bound = Machine.create(
            MachineConfig(
                image="alpine:3.20",
                credentials=[
                    CredentialSpec(
                        name="notion",
                        env_var="NOTION_API_KEY",
                        hosts=["api.notion.com", "files.notion.com"],
                        value="secret_x",
                    ),
                    CredentialSpec(name="github", env_var="GITHUB_TOKEN", hosts=["api.github.com"]),
                ],
            ),
            ConnectOptions(target="cloud", base_url=base, api_key="smk_testkey"),
        )
        check("cloud create stores a credential that carries a value",
              captured["credential_puts"] == [{
                  "name": "notion",
                  "body": {"envVar": "NOTION_API_KEY", "hosts": ["api.notion.com", "files.notion.com"],
                           "value": "secret_x"},
              }],
              str(captured["credential_puts"]))
        check("cloud create binds every credential by name",
              captured["create_body"].get("credentials") == ["notion", "github"],
              str(captured["create_body"].get("credentials")))

        # A machine's bindings change by name after create; a value given is
        # stored for the account first.
        captured["credential_puts"] = []
        bound.set_credentials([
            CredentialSpec(name="gh", env_var="GH_TOKEN", hosts=["api.github.com"], value="ghp_new"),
            CredentialSpec(name="notion", env_var="NOTION_API_KEY", hosts=["api.notion.com"]),
        ])
        check("set_credentials stores the given value, then binds the names",
              [p["name"] for p in captured["credential_puts"]] == ["gh"]
              and captured["machine_credential_bodies"][-1] == {"credentials": ["gh", "notion"]},
              str(captured.get("machine_credential_bodies")))
        bound.update_credential_values({"gh": "ghp_rotated"})
        check("update_credential_values re-stores the credential with its variable and hosts",
              captured["credential_puts"][-1] == {
                  "name": "gh", "body": {"envVar": "GH_TOKEN", "hosts": ["api.github.com"], "value": "ghp_rotated"}},
              str(captured["credential_puts"][-1]))
        try:
            bound.update_credential_values({"stripe": "sk"})
            unknown = ""
        except InvalidConfigError as e:
            unknown = str(e)
        check("update_credential_values refuses a credential not stored",
              'no stored credential "stripe"' in unknown, unknown)
        captured["credential_puts"] = []
        try:
            Machine.create(
                MachineConfig(image="alpine:3.20", credentials=[
                    CredentialSpec(name="gh", env_var="GH", hosts=["api.github.com"], methods=["GET"], value="v")
                ]),
                ConnectOptions(target="cloud", base_url=base, api_key="smk_testkey"),
            )
            refused = False
        except NotSupportedError:
            refused = True
        check("a method restriction is refused on the cloud before anything is stored",
              refused and captured["credential_puts"] == [],
              f"{refused} {captured['credential_puts']}")

        # Published ports ARE a cloud feature: create sends only the guest port;
        # the control plane allocates the node host port. (Contrast: mounts above.)
        Machine.create(
            MachineConfig(image="alpine:3.20", ports=[PortSpec(host=8080, guest=80)]),
            ConnectOptions(target="cloud", base_url=base, api_key="smk_testkey"),
        )
        check("cloud create publishes ports (guest port only; hostPort allocated)",
              captured["create_body"].get("ports") == [{"port": 80}],
              str(captured["create_body"].get("ports")))
        check("env/workdir omitted from the body when unset",
              "env" not in captured["create_body"] and "workdir" not in captured["create_body"],
              str(captured["create_body"]))

        # Errors surface the server's x-request-id so support can correlate the
        # call (clients see the error body but not response headers).
        rid_msg = ""
        try:
            _cloud_fetch(base, "smk_testkey", "GET", "/v1/does-not-exist")
        except SmolError as e:
            rid_msg = str(e)
        check("error surfaces x-request-id", "[request id: req-test-xyz]" in rid_msg, rid_msg)

        link = m.share()
        check("share() returns the token and the ready-to-use URL",
              link.token == "msh_tok123"
              and link.url == "https://app-abc.apps.smolmachines.com?t=msh_tok123",
              f"{link.token} {link.url}")
        # No apps domain configured: a token and no url. The SDK must report
        # None rather than inventing a URL.
        bare = Machine.connect(
            CLONE_ID, ConnectOptions(target="cloud", base_url=base, api_key="smk_testkey")
        ).share()
        check("share() reports url=None when the control plane omits it",
              bare.token == "msh_tok456" and bare.url is None,
              f"{bare.token} {bare.url}")
        m.unshare()
        check("unshare() issues DELETE on the share route",
              captured.get("unshared") is True)

        m.stop()
        check("stop hit POST /stop", f"POST /v1/machines/{MACHINE_ID}/stop" in captured["hits"])
        m.delete()
        check("delete uses DELETE /v1/machines/{id}", f"DELETE /v1/machines/{MACHINE_ID}" in captured["hits"])
        # Cache disks: the account API, a machine started from one, and publishing.
        from smol import CacheDisk, CacheDiskRef, NotSupportedError as _NSE

        cloud = ConnectOptions(target="cloud", base_url=base, api_key="smk_testkey")
        created = CacheDisk.create("deps", size_gb=10, conn=cloud)
        check("CacheDisk.create posts name and size",
              captured["cache_disk_create"] == {"name": "deps", "sizeGb": 10} and created.latest_version == 0,
              str(captured.get("cache_disk_create")))
        listed = CacheDisk.list(cloud)
        check("CacheDisk.list unwraps cacheDisks", len(listed) == 1 and listed[0].name == "deps")
        CacheDisk.get("deps", cloud)
        check("CacheDisk.get addresses by name", captured.get("cache_disk_get") == "deps")
        with_cache = Machine.create(
            MachineConfig(image="alpine:3.20", cache_disk=CacheDiskRef("deps", version=0, mount_path="/deps")),
            cloud,
        )
        check("cloud create sends cacheDisk",
              captured["create_body"].get("cacheDisk") == {"cache": "deps", "version": 0, "mountPath": "/deps"},
              str(captured["create_body"].get("cacheDisk")))
        Machine.create(MachineConfig(image="alpine:3.20", cache_disk=CacheDiskRef("slot-20g", slot=True)), cloud)
        check("cloud create sends a cache slot",
              captured["create_body"].get("cacheDisk") == {"cache": "slot-20g", "slot": True},
              str(captured["create_body"].get("cacheDisk")))
        Machine.restore_checkpoint("ckpt-1", "proj", cloud, cache_disk=CacheDiskRef("project-a", version=3))
        check("restore_checkpoint sends the cache to fill the slot with",
              captured.get("restore_body", {}).get("cacheDisk") == {"cache": "project-a", "version": 3},
              str(captured.get("restore_body")))
        published = with_cache.publish_cache_disk()
        check("publish_cache_disk posts to the machine and returns the new version",
              str(captured.get("cache_disk_publish", "")).endswith("/cache-disk/publish")
              and published.version.version == 1 and published.cache_disk.latest_version == 1)
        CacheDisk.delete("deps", cloud)
        check("CacheDisk.delete addresses by name", captured.get("cache_disk_delete") == "deps")
        local_refused = False
        try:
            Machine.create(MachineConfig(image="alpine:3.20", cache_disk=CacheDiskRef("deps")),
                           ConnectOptions(target="local"))
        except _NSE:
            local_refused = True
        except Exception as e:  # noqa: BLE001 - report what was raised instead
            print("   local raised", type(e).__name__, e)
        check("a local cache_disk is refused as NotSupported", local_refused)

        # Filesystems and volumes: the account API, and a machine that has both.
        from smol import Filesystem, FilesystemMount, Volume, VolumeMount

        check("Filesystem.create makes one many can write",
              Filesystem.create("project", conn=cloud) is None
              and captured["/v1/filesystems"] == {"name": "project", "shared": True})
        Filesystem.create("notes", single_writer=True, conn=cloud)
        check("a single-writer filesystem is asked for",
              captured["/v1/filesystems"] == {"name": "notes", "shared": False})
        fs = Filesystem.list(cloud)[0]
        check("Filesystem.list", (fs.name, fs.stored_bytes, fs.retention_days, fs.shared) == ("project", 42, 30, True))
        Filesystem.delete("project", conn=cloud)
        Filesystem.delete("project", force=True, conn=cloud)
        check("Filesystem.delete forces only when asked",
              captured["hits"][-2:] == ["DELETE /v1/filesystems/project", "DELETE /v1/filesystems/project?force=true"])
        try:
            Filesystem.delete("busy", conn=cloud)
        except SmolError:
            pass
        check("a failed filesystem delete is not sent again", captured["hits"].count("DELETE /v1/filesystems/busy") == 1)
        vol = Volume.create("pgdata", size_gb=20, conn=cloud)
        check("Volume.create asks for the durable store",
              captured["/v1/volumes"] == {"name": "pgdata", "sizeGb": 20, "backend": "mighty"}
              and (vol.id, vol.durability, vol.machine_id) == ("vol-1", "durable", None))
        check("Volume.list and get", Volume.list(cloud) == [vol] and Volume.get("vol-1", cloud) == vol)
        Volume.delete("vol-1", cloud)
        check("Volume.delete addresses by id", captured["hits"][-1] == "DELETE /v1/volumes/vol-1")
        Machine.create(MachineConfig(
            image="alpine:3.20",
            filesystems=[FilesystemMount("project", "/work"), FilesystemMount("notes", "/notes", read_only=True)],
            volumes=[VolumeMount("pgdata", "/data")],
        ), cloud)
        check("cloud create mounts filesystems", captured["create_body"].get("remoteMounts") == [
            {"source": "fs://project", "mountPath": "/work", "readonly": False},
            {"source": "fs://notes", "mountPath": "/notes", "readonly": True},
        ], str(captured["create_body"]))
        check("cloud create attaches volumes", captured["create_body"].get("mounts") == [
            {"volume": "pgdata", "mountPath": "/data", "readonly": False}], str(captured["create_body"]))
        for field, mount in (("filesystems", FilesystemMount("project", "/work")), ("volumes", VolumeMount("pgdata", "/data"))):
            refused = False
            try:
                Machine.create(MachineConfig(image="alpine:3.20", **{field: [mount]}), ConnectOptions(target="local"))
            except _NSE:
                refused = True
            check(f"local {field} are refused as NotSupported", refused)

        # ---- platform surface a customer patched into the Node SDK ----
        Machine.probe(cloud)
        check("probe accepts a machine list", "list_path" in captured)
        labelled = Machine.list(cloud, {"team": "x"})
        check("cloud list asks the server to filter by label",
              "label=team%3Dx" in str(captured.get("list_path")), str(captured.get("list_path")))
        check("cloud list keeps the server's labels",
              len(labelled) == 1 and labelled[0].labels.get("team") == "x", repr(labelled))
        lm = Machine.create(MachineConfig(image="alpine:3.20", labels={"team": "x"}), cloud)
        check("cloud create sends labels", (captured["create_body"] or {}).get("labels") == {"team": "x"},
              str((captured["create_body"] or {}).get("labels")))
        bg = lm.exec(["sleep", "999"], ExecOptions(background=True))
        check("background exec sends background and returns the pid",
              captured["exec_body"].get("background") is True and bg.pid == 4242, f"{captured['exec_body']} pid={bg.pid}")
        check("logs returns the console text",
              lm.logs(5) == "boot ok\nserving\n" and str(captured.get("logs_path")).endswith("tail=5"),
              str(captured.get("logs_path")))
        check("export_artifact posts to export", isinstance(lm.export_artifact().get("reference"), str)
              and captured.get("exported") is True)
        check("info returns the raw cloud record", lm.info().get("id") == MACHINE_ID)
        polls = readiness_gets.get(MACHINE_ID, 0)
        lm.start(wait_until_ready=False)
        check("start(wait_until_ready=False) does not poll readiness", readiness_gets.get(MACHINE_ID, 0) == polls,
              f"{polls} -> {readiness_gets.get(MACHINE_ID, 0)}")

        # ---- retries: what the server marks retryable, when safe to repeat ----
        flaky = Machine.connect("mach-flaky", cloud)
        check("a read retries through brief 503s", captured.get("flaky_gets") == 3, str(captured.get("flaky_gets")))
        ok = flaky.exec(["true"])
        check("a rate-limited exec is sent again", ok.exit_code == 0 and captured.get("flaky_execs") == 2,
              str(captured.get("flaky_execs")))
        interrupted = None
        try:
            flaky.exec(["python3", "job.py"])
        except SmolError as e:
            interrupted = e
        check("an interrupted exec is typed, retryable, and not resent",
              interrupted is not None and interrupted.code == "MACHINE_INTERRUPTED" and interrupted.retryable
              and interrupted.retry_after_s == 2.0 and interrupted.status == 503
              and interrupted.problem_code == "machine_interrupted" and captured.get("flaky_execs") == 3,
              repr(interrupted and (interrupted.code, interrupted.retryable, interrupted.retry_after_s)))
        captured["flaky_gets"] = 0
        no_retry = None
        try:
            Machine.connect("mach-flaky", ConnectOptions(target="cloud", base_url=base, api_key="smk_testkey", max_retries=0))
        except SmolError as e:
            no_retry = e
        check("max_retries=0 surfaces the first 503",
              no_retry is not None and no_retry.status == 503 and captured.get("flaky_gets") == 1,
              str(captured.get("flaky_gets")))

        # Jobs: a detached command polled by id and read from an offset. Retry
        # settings are kept per API key, so undo the max_retries=0 above.
        cloud = ConnectOptions(target="cloud", base_url=base, api_key="smk_testkey", max_retries=3)
        jm = Machine.connect("mach-jobs", cloud)
        job = jm.start_job(["python3", "train.py"], workdir="/work", env={"A": "1"}, timeout=60)
        check("start_job sends the command, cwd, env and timeout",
              job.id == "j1" and captured.get("job_body") == {
                  "command": ["python3", "train.py"], "env": {"A": "1"}, "cwd": "/work", "timeoutSeconds": 60},
              str(captured.get("job_body")))
        done = job.wait(poll_s=0.001)
        check("wait polls until the job exits", done.state == "exited" and done.exit_code == 0, str(done))
        first = job.output(limit=4)
        check("output reads a slice and says where to read next",
              first.text == "line" and first.next_offset == 4 and not first.eof
              and captured["output_queries"][-1] == "stream=stdout&offset=0&limit=4",
              f"{first} {captured['output_queries'][-1]}")
        everything = job.read_all()
        check("read_all follows offsets to eof, byte-exact", everything == b"line1\nline2\n\xff", repr(everything))
        check("read_all of an empty stream is empty", job.read_all("stderr") == b"")
        listed_jobs = jm.jobs()
        check("jobs lists the machine's jobs", [j.id for j in listed_jobs] == ["j1"], str(listed_jobs))
        shell = jm.start_job("sleep 600")
        timed_out = None
        try:
            shell.wait(poll_s=0.001, timeout_s=0.001)
        except SmolError as e:
            timed_out = e
        check("wait gives up with TIMEOUT", timed_out is not None and timed_out.code == "TIMEOUT", str(timed_out))
        cancelled = jm.job(shell.id).cancel()
        check("cancel is resent through a 503 and records 143",
              cancelled.exit_code == 143 and captured.get("job_cancels") == 2,
              f"cancels={captured.get('job_cancels')} {cancelled}")
        creates_before = captured["job_creates"]
        flaky_job = None
        try:
            jm.start_job("flaky")
        except SmolError as e:
            flaky_job = e
        check("a 503 on start_job is not resent, since the job may have started",
              flaky_job is not None and flaky_job.retryable and captured["job_creates"] == creates_before + 1,
              f"creates={captured['job_creates'] - creates_before}")

        async def async_jobs():
            am = await AsyncMachine.connect("mach-jobs", cloud)
            aj = await am.start_job(["true"])
            final = await aj.wait(poll_s=0.001)
            return final, await aj.read_all()

        a_final, a_out = asyncio.run(async_jobs())
        check("AsyncJob waits and reads like Job", a_final.state == "exited" and a_out == b"line1\nline2\n\xff",
              f"{a_final} {a_out!r}")
    finally:
        server.shutdown()

    print(f"\n{passed} passed, {failed} failed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
