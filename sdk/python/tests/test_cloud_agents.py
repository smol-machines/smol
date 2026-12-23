"""Managed agents against a mock control plane.

    python tests/test_cloud_agents.py
"""

import json
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python"))

from smol import AgentClient, AgentVersionSpec, ConnectOptions, SmolError  # noqa: E402

failures = 0
# The answers each route gives, in order; the last one repeats.
routes: dict = {}
calls: list = []


def check(label, actual, expected) -> None:
    global failures
    ok = actual == expected
    print(f"{'ok  ' if ok else 'FAIL'} {label}{'' if ok else f': got {actual}, want {expected}'}")
    failures += not ok


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):  # silence
        pass

    def _answer(self) -> None:
        body = self.rfile.read(int(self.headers.get("content-length") or 0))
        path, _, query = self.path.replace("/v1/", "").partition("?")
        route = f"{self.command} {path}"
        calls.append((route, query, json.loads(body or b"null")))
        answers = routes.get(route, [(404, {"code": "not_found"})])
        status, answer = answers.pop(0) if len(answers) > 1 else answers[0]
        self.send_response(status)
        data = b"" if answer is None else json.dumps(answer).encode()
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    do_GET = do_POST = _answer


def mock(answers: dict) -> None:
    routes.clear()
    routes.update(answers)
    calls.clear()


def refusal(run) -> SmolError:
    try:
        run()
    except SmolError as error:
        return error
    raise AssertionError("the call was not refused")


def publishing(agents: AgentClient) -> None:
    def version(status: str, **more) -> dict:
        base = {"version": 2, "status": status, "current": False, "spec": {}}
        return {**base, "createdAt": "t", **more}

    ends = [version("building"), version("ready"), version("ready", current=True)]
    mock(
        {
            "POST agent-series/support/versions": [(202, version("building"))],
            "GET agent-series/support/versions/2": [(200, v) for v in ends],
        }
    )
    published = agents.series.publish("support", AgentVersionSpec(memory_mb=512))
    check("a published version is current when publish returns", published.current, True)
    check("a spec sends only the fields that were set", calls[0][2], {"memoryMb": 512})

    failed = version("failed", error="setup exited 1: npm: not found")
    mock(
        {
            "POST agent-series/support/versions": [(202, version("building"))],
            "GET agent-series/support/versions/2": [(200, failed)],
        }
    )
    error = refusal(lambda: agents.series.publish("support", AgentVersionSpec(setup="npm ci")))
    check(
        "a build that fails raises with its output",
        (error.code, error.detail),
        ("BUILD_FAILED", "setup exited 1: npm: not found"),
    )


def main() -> None:
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{server.server_address[1]}"
    agents = AgentClient(ConnectOptions(base_url=base, api_key="smk_test123"))
    publishing(agents)
    server.shutdown()
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
