"""Managed agents against a mock control plane that refuses while a
session is busy.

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

    do_GET = do_POST = do_DELETE = _answer


def mock(answers: dict) -> None:
    routes.clear()
    routes.update(answers)
    calls.clear()


def writes() -> list:
    return [route for route, *_ in calls if not route.startswith("GET")]


def refusal(run) -> SmolError:
    try:
        run()
    except SmolError as error:
        return error
    raise AssertionError("the call was not refused")


def session(status: str, **more) -> dict:
    return {"name": "s", "harness": "command", "status": status, "series": "support", "createdAt": "t", **more}


def turn(index: int, **more) -> dict:
    base = {"index": index, "prompt": "hi", "status": "done", "startedAt": "t", "isError": False}
    return {**base, "checkpointed": True, **more}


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


def lifecycle(agents: AgentClient) -> None:
    mock(
        {
            "DELETE agents/s": [(409, {}), (409, {}), (204, None)],
            "GET agents/s": [(200, session("turning", runningTurn=3)), (404, {"code": "not_found"})],
            "POST agents/s/turns/3/cancel": [(204, None)],
        }
    )
    agents.end("s")
    check(
        "ending a busy session stops its turn first and deletes it once its name answers",
        writes(),
        ["DELETE agents/s", "POST agents/s/turns/3/cancel", "DELETE agents/s", "DELETE agents/s"],
    )

    cut = session("interrupted", turns=[turn(0), turn(1, status="interrupted")])
    mock({"GET agents/s": [(200, cut)], "POST agents/s/turns/1/cancel": [(204, None)]})
    agents.cancel("s")
    check("cancel ends the turn an interrupted session was cut off in", writes(), ["POST agents/s/turns/1/cancel"])

    gone = {"action": "delete", "method": "DELETE", "path": "/v1/agents/s"}
    recover = {"action": "recover", "method": "POST", "path": "/v1/agents/s/branch", "turn": 2}
    send = {"action": "turn", "method": "POST", "path": "/v1/agents/s/turns"}
    kept = session("failed", message="no recovery offered", next=[gone], turns=[turn(0, checkpointed=False)])
    lost = session("failed", next=[gone], turns=[turn(0, status="interrupted", checkpointed=False)])
    pending = session("failed", recoveryPending=True)
    restarted = ["DELETE agents/s", "POST agents"]
    cases = [
        ("recover continues from the turn the session offers", agents.recover,
         [session("failed", next=[recover, gone])], None, ["POST agents/s/branch"]),
        ("recover starts over when no turn finished", agents.recover, [lost], None, restarted),
        ("recover keeps a session whose finished turns have no checkpoint", agents.recover,
         [kept], "no recovery offered", []),
        ("recover leaves a working session alone", agents.recover,
         [session("ready", next=[send, gone])], "there is nothing to recover", []),
        ("recover returns the session automatic recovery made", agents.recover,
         [pending, session("ready")], None, []),
        ("restart waits for a pending recovery before it deletes", agents.restart,
         [pending, session("ready")], None, restarted),
    ]
    for label, run, reads, refused, expected in cases:
        mock(
            {
                "GET agents/s": [(200, read) for read in reads],
                "POST agents/s/branch": [(201, session("ready"))],
                "DELETE agents/s": [(204, None)],
                "POST agents": [(202, session("ready"))],
            }
        )
        detail = refusal(lambda: run("s")).detail if refused else run("s") and None
        waited = [route for route, *_ in calls[: len(reads)]] == ["GET agents/s"] * len(reads)
        check(label, (writes(), detail, waited), (expected, refused, True))

    cut = session("interrupted", turns=[turn(3, status="running")])
    mock(
        {
            "GET agents/s": [(200, cut), (200, cut), (200, session("failed", next=[recover, gone]))],
            "POST agents/s/turns/3/cancel": [(204, None)],
            "POST agents/s/branch": [(201, session("ready"))],
        }
    )
    agents.recover("s")
    check("recover ends an interrupted turn first", writes(), ["POST agents/s/turns/3/cancel", "POST agents/s/branch"])
    mock(
        {
            "GET agents/s": [(200, cut), (200, cut), (200, session("ready"))],
            "POST agents/s/turns/3/cancel": [(204, None)],
        }
    )
    check("recover returns a session its cancel made ready", agents.recover("s").status, "ready")

    names = [
        ("s", "s-r1"),
        ("s-r1-failed-agt-0123456789abcdef0123456789abcdef", "s-r2"),
        ("u" * 48, "u" * 45 + "-r1"),
    ]
    for name, expected in names:
        failed = session("failed", name=name, next=[recover, gone])
        mock({f"GET agents/{name}": [(200, failed)], f"POST agents/{name}/branch": [(201, session("ready"))]})
        agents.recover(name)
        check("a recovered session's name is new and one the server takes", calls[1][2], {"name": expected, "turn": 2})
    kept = "s-failed-agt-0123456789abcdef0123456789abcdef"
    mock({f"GET agents/{kept}": [(200, session("failed", name=kept, next=[gone]))]})
    refusal(lambda: agents.restart(kept))
    check("a kept failed session, whose name cannot start, is not deleted", writes(), [])


def main() -> None:
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{server.server_address[1]}"
    agents = AgentClient(ConnectOptions(base_url=base, api_key="smk_test123"))
    publishing(agents)
    lifecycle(agents)
    server.shutdown()
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
