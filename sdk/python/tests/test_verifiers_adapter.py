"""Tests for the verifiers runtime adapter (`smol.verifiers`).

The pure policy->egress mapping runs everywhere. Where `verifiers` is installed the
adapter must load against it, whatever its version; only without it are the
runtime checks skipped, so this passes on a stock runner.
"""

import asyncio
import os
import sys
import threading
import time
from importlib.util import find_spec
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "python"))

import smol.verifiers as adapter  # noqa: E402
from smol.errors import SmolError  # noqa: E402
from smol.types import ExecResult  # noqa: E402
from smol.verifiers import _resources  # noqa: E402

passed = 0
failed = 0


def check(name: str, cond: bool, detail: str = "") -> None:
    global passed, failed
    if cond:
        passed += 1
        print(f"  ok {name}")
    else:
        failed += 1
        print(f"  FAIL {name}: {detail}")


def _error(call) -> str:
    """The message of what `call` raises, or "" when it returns."""
    try:
        call()
    except Exception as error:  # noqa: BLE001
        return str(error)
    return ""


class _Stream:
    """An SDK exec stream that plays `events`, or without any runs until killed."""

    def __init__(self, *events: dict) -> None:
        self.events, self.killed = events, threading.Event()

    def __iter__(self):
        yield from self.events
        if not self.events:
            self.killed.wait(10)

    def kill(self) -> None:
        self.killed.set()


def _runtime_checks() -> None:
    from verifiers.v1.configs.runtime import CustomRuntimeConfig
    from verifiers.v1.runtimes import provision_runtime

    selected = CustomRuntimeConfig.model_validate(
        {"type": "custom", "import_path": "smol.verifiers.SmolRuntime", "golden": "mach-abc"}
    )
    check(
        "an env's import_path yields the typed config",
        type(selected) is adapter.SmolConfig and selected.golden == "mach-abc",
        repr(selected),
    )

    machine = mock.Mock(id="mach-1")
    machine.exec.return_value = ExecResult(0, "/work\n", "")

    async def rollout():
        async with provision_runtime(adapter.SmolConfig(), env={"TASK": "1", "CALL": "1"}) as rt:

            async def run(*events: dict) -> "tuple":
                machine.exec_stream.return_value = _Stream(*events)
                result = await rt.run(["prog"], {"CALL": "2"})
                return result.stdout, result.stderr, result.exit_code

            out, err = {"kind": "stdout", "data": "out"}, {"kind": "stderr", "data": "err"}
            done = {"kind": "exit", "exit_code": 3}
            check("run returns output and exit code", await run(out, err, done) == ("out", "err", 3))
            opts = machine.exec_stream.call_args.args[1]
            check(
                "run passes the task and call env, in the workdir",
                (opts.env, opts.workdir) == ({"TASK": "1", "CALL": "2"}, "/work"),
                f"{opts}",
            )
            dropped = await asyncio.gather(run({**err, "lost": 2}, done), return_exceptions=True)
            check("run fails when output was dropped", isinstance(dropped[0], Exception), f"{dropped}")
            for when, starting in (("while it runs", 0), ("as it starts", 0.5)):
                machine.exec_stream.side_effect = lambda *_: time.sleep(starting) or mock.DEFAULT
                await asyncio.wait([running := asyncio.ensure_future(run())], timeout=0.2)
                running.cancel()
                await asyncio.wait([running])
                killed = machine.exec_stream.return_value.killed.is_set()
                check(f"a run cancelled {when} kills its command", killed)
            await rt.write("a/f", b"\xff")
            check("a relative path is under the workdir", machine.write_file.call_args.args == ("/work/a/f", b"\xff"))
            machine.delete.side_effect = SmolError("CONNECTION", "down")
            return rt.backend

    with mock.patch.object(adapter.Machine, "create", return_value=machine):
        backend = asyncio.run(rollout())
    check("the machine is deleted when the rollout ends", machine.delete.call_count == 1)
    machine.delete.side_effect = None
    backend.cleanup()
    backend.cleanup()
    check("a delete that failed is tried again at exit, once", machine.delete.call_count == 2, f"{machine.delete.call_count}")


def main() -> int:
    # --- pure config -> smol ResourceSpec mapping (no verifiers needed) ---
    rs = _resources(cpu=2, memory_gb=4, disk_gb=10, network_access=True)
    check("cpu/memory/disk mapped (GB->MB, cores)", rs.cpus == 2 and rs.memory_mb == 4096 and rs.storage_gb == 10, f"{rs.cpus}/{rs.memory_mb}/{rs.storage_gb}")
    check("network_access=True -> network on", rs.network is True and rs.allow_hosts is None)
    check("network_access=False -> network off", _resources(1, 2, 5, False).network is False)
    scoped = _resources(1, 2, 5, False, allow_hosts=["api.anthropic.com"])
    check(
        "allow_hosts scopes egress and forces network on",
        scoped.network is True and scoped.allow_hosts == ["api.anthropic.com"],
        f"{scoped.network}/{scoped.allow_hosts}",
    )

    if find_spec("verifiers") is None:
        print("  (verifiers not installed — runtime checks skipped)")
        message = _error(lambda: adapter.SmolRuntime)
        check("SmolRuntime names the versions that work", ">=0.4.1,<0.6" in message, message)
    else:
        message = _error(lambda: (adapter.SmolRuntime, adapter.SmolConfig))
        check("the adapter loads against the installed verifiers", not message, message)
        if not message:
            _runtime_checks()

    print(f"\n{passed} passed, {failed} failed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
