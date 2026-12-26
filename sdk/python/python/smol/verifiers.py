"""Use smol as a `verifiers` runtime — the RL rollout execution backend.

`verifiers` (Prime Intellect) decomposes an RL environment into a *taskset*, a
*harness*, and a *runtime*: the runtime is *where* a rollout's code executes, and the
framework provisions an isolated one per rollout. :class:`SmolRuntime` is a runtime
backend that runs each rollout in its own smol microVM.

Select it from an env's config by import path::

    [env.agent.runtime]
    type = "custom"
    import_path = "smol.verifiers.SmolRuntime"
    image = "python:3.12-slim"
    target = "cloud"                  # or "local"

or from Python, wherever verifiers takes a runtime config::

    from smol.verifiers import SmolConfig

    SmolConfig(image="python:3.12-slim", target="local")

**Fork mode (the smol edge).** Point ``golden`` at a *running, forkable* smol golden
and every rollout is a copy-on-write clone of it — sub-second, dense (clones share
the golden's RAM/disk), and starting from the exact same prepared state::

    SmolConfig(golden="mach-…")   # each rollout = one fork of the golden

A running command takes no stdin, so harnesses that talk to their agent over stdin
(verifiers' ACP harnesses, such as ``codex`` and ``claude_code``) fail with an error
that says so. Harnesses that run a program to completion (``null``, ``bash``) work.

Requires ``verifiers`` 0.4.1 or later, below 0.6: ``pip install smolmachines[verifiers]``.
Only the pure config->resources mapping is importable without it.
"""

from __future__ import annotations

import asyncio
import contextlib
import logging
import posixpath
import shlex
import threading
import uuid
from typing import Any, AsyncIterator, Callable, ClassVar, Literal, Optional

from .errors import NotSupportedError, SmolError
from .machine import Machine
from .types import ConnectOptions, ExecOptions, MachineConfig, ResourceSpec

logger = logging.getLogger(__name__)


def _resources(
    cpu: float,
    memory_gb: float,
    disk_gb: float,
    network_access: bool,
    allow_hosts: Optional[list[str]] = None,
    allow_cidrs: Optional[list[str]] = None,
) -> ResourceSpec:
    """Map a runtime config to a smol :class:`ResourceSpec`. verifiers uses a single
    ``network_access`` boolean; smol additionally supports scoping egress to specific
    hosts/CIDRs, so ``allow_hosts``/``allow_cidrs`` (a smol extra) enable networking
    and restrict it when set."""
    scoped = bool(allow_hosts or allow_cidrs)
    return ResourceSpec(
        cpus=int(cpu),
        memory_mb=int(memory_gb * 1024),
        storage_gb=int(disk_gb),
        network=True if scoped else network_access,
        allow_hosts=allow_hosts,
        allow_cidrs=allow_cidrs,
    )


try:
    from verifiers.v1.configs.runtime import CustomRuntimeConfig
    from verifiers.v1.errors import SandboxError
    from verifiers.v1.runtimes.backends.custom import CustomRuntimeInfo
    from verifiers.v1.runtimes.base import RuntimeBackend, RuntimeProcess
    from verifiers.v1.utils.aio import run_shielded
except ImportError as _error:
    _cause = _error

    def __getattr__(name: str) -> Any:
        if name not in ("SmolConfig", "SmolRuntime"):
            raise AttributeError(f"module {__name__!r} has no attribute {name!r}")
        from importlib import metadata

        try:
            found = f"verifiers {metadata.version('verifiers')} is installed"
        except metadata.PackageNotFoundError:
            found = "verifiers is not installed"
        raise ImportError(
            f"{name} works with verifiers >=0.4.1,<0.6, but {found} ({_cause}): "
            "pip install 'smolmachines[verifiers]'"
        ) from _cause

else:

    class SmolConfig(CustomRuntimeConfig):
        """Configuration for a :class:`SmolRuntime` (mirrors the other verifiers
        runtime configs; units follow ``TaskData.resources``)."""

        import_path: str = "smol.verifiers.SmolRuntime"
        image: str = "python:3.11-slim"
        workdir: Optional[str] = None
        """Where commands run and relative paths resolve, created if missing. ``None``
        uses the task's workdir, or the image's."""
        network_access: bool = True
        cpu: float = 1.0
        """CPU cores."""
        memory: float = 2.0
        """Memory in GB."""
        disk: float = 5.0
        """Disk in GB."""
        forkable: bool = False
        golden: Optional[str] = None
        """A running, forkable smol golden to fork per rollout (fork mode). When set,
        each rollout is a CoW clone of it and image/cpu/memory are inherited."""
        target: Literal["local", "cloud"] = "cloud"
        allow_hosts: Optional[list[str]] = None
        """smol extra: scope egress to these hostnames (and subdomains)."""
        allow_cidrs: Optional[list[str]] = None
        """smol extra: scope egress to these CIDR ranges."""

    # verifiers times rollouts itself, and the cloud ends a command with no timeout at 10 minutes.
    _EXEC_TIMEOUT_S = 7 * 24 * 3600

    async def _sdk(call: Callable[..., Any], *args: Any) -> Any:
        """Run a blocking SDK call off the event loop, raising what verifiers
        attributes to the runtime rather than to the task or harness."""
        try:
            return await asyncio.to_thread(call, *args)
        except SmolError as error:
            raise SandboxError(f"smol: {error}") from error

    async def _chunks(queue: "asyncio.Queue[bytes | None]") -> AsyncIterator[bytes]:
        while (data := await queue.get()) is not None:
            yield data

    class SmolProcess(RuntimeProcess):
        """A running command. A thread of its own follows the output, so long commands
        cannot use up the pool that the SDK calls stopping them need."""

        def __init__(self, stream: Any) -> None:
            self._stream = stream
            self._loop = asyncio.get_running_loop()
            self._ended = asyncio.Event()
            # What `wait` gives when the stream stops without an exit code.
            self._result: "int | SandboxError" = SandboxError("smol: the command ended without an exit code")
            self._out: "asyncio.Queue[bytes | None]" = asyncio.Queue()
            self._err: "asyncio.Queue[bytes | None]" = asyncio.Queue()
            self.stdout, self.stderr = _chunks(self._out), _chunks(self._err)
            threading.Thread(target=self._follow, daemon=True).start()

        def _follow(self) -> None:
            result: "int | SandboxError | None" = None
            # A closed loop has nobody left to tell.
            with contextlib.suppress(RuntimeError):
                try:
                    for event in self._stream:
                        if event["kind"] == "error" or event.get("lost"):
                            result = SandboxError(f"smol: {event.get('message') or event['data']}")
                        elif event["kind"] == "exit":
                            result = event["exit_code"] if result is None else result
                        else:
                            queue = self._out if event["kind"] == "stdout" else self._err
                            self._loop.call_soon_threadsafe(queue.put_nowait, event["data"].encode())
                except Exception as error:  # noqa: BLE001 - reported by `wait`
                    result = SandboxError(f"smol: {error}")
                self._loop.call_soon_threadsafe(self._end, result)

        def _end(self, result: "int | SandboxError | None" = None) -> None:
            if not self._ended.is_set():
                if result is not None:
                    self._result = result
                self._ended.set()
                self._out.put_nowait(None)
                self._err.put_nowait(None)

        async def write(self, data: bytes) -> None:
            raise NotSupportedError(
                "a command in a smol machine takes no stdin while it runs, so a harness that "
                "talks to its agent over stdin (an ACP harness) cannot use this runtime"
            )

        async def wait(self) -> int:
            await self._ended.wait()
            if isinstance(self._result, SandboxError):
                raise self._result
            return self._result

        async def poll(self) -> "int | None":
            return await self.wait() if self._ended.is_set() else None

        async def kill(self) -> None:
            if not self._ended.is_set():
                self._result = 137
                await _sdk(self._stream.kill)
                self._end()

        # The SDK has one way to stop a command.
        terminate = kill

    class SmolRuntime(RuntimeBackend):
        """A verifiers runtime that executes each rollout in an isolated smol
        microVM — a fresh machine, or a CoW fork of a golden when ``golden`` is set.
        """

        config_class = SmolConfig
        SUPPORTS_TASK_IMAGES: ClassVar[bool] = True

        def __init__(self, config: "SmolConfig | None" = None, name: "str | None" = None) -> None:
            super().__init__(name)
            self.config = config or SmolConfig()
            self.info = CustomRuntimeInfo(**self.config.model_dump())
            self._machine: "Machine | None" = None
            self._workdir = "/"

        async def start(self) -> None:
            # Shielded: a cancelled create still makes the machine, and would lose its handle.
            await run_shielded(_sdk(self._boot))

        def _boot(self) -> None:
            config = self.config
            conn = ConnectOptions(target=config.target)
            if config.golden:
                # Fork mode: one CoW clone of the prepared golden per rollout.
                golden = Machine.connect(config.golden, conn)
                self._machine = golden.branch(f"vf-{uuid.uuid4().hex[:12]}")
            else:
                self._machine = Machine.create(
                    MachineConfig(
                        image=config.image,
                        workdir=config.workdir,
                        forkable=config.forkable,
                        resources=_resources(
                            config.cpu,
                            config.memory,
                            config.disk,
                            config.network_access,
                            config.allow_hosts,
                            config.allow_cidrs,
                        ),
                    ),
                    conn,
                )
            self.info.id = self._machine.id
            # File calls resolve a relative path against `/`, commands against the image's workdir.
            workdir = self._machine.exec(
                ["sh", "-c", 'mkdir -p "$1" && cd "$1" && pwd', "sh", config.workdir or "."]
            )
            workdir.assert_success()
            self._workdir = workdir.stdout.rstrip("\n")

        def _live(self) -> Machine:
            if self._machine is None:
                raise SandboxError("smol: the machine is not running")
            return self._machine

        async def exec(self, runtime: Any, argv: "list[str]", env: "dict[str, str]") -> SmolProcess:
            # The inherited `run` drains this handle and kills it on cancellation, which the
            # SDK's blocking exec cannot do on the cloud.
            opts = ExecOptions(
                env=runtime.process_env(env), workdir=self._workdir, timeout=_EXEC_TIMEOUT_S
            )
            starting = asyncio.ensure_future(_sdk(self._live().exec_stream, list(argv), opts))
            try:
                return SmolProcess(await run_shielded(starting))
            except asyncio.CancelledError:
                # The command may have started already: the cloud answers at its first output.
                if starting.exception() is None:
                    await run_shielded(_sdk(starting.result().kill))
                raise

        async def run_background(
            self, runtime: Any, argv: "list[str]", env: "dict[str, str]", log: str
        ) -> None:
            script = f'exec "$@" > {shlex.quote(log)} 2>&1 < /dev/null'
            opts = ExecOptions(env=runtime.process_env(env), workdir=self._workdir, background=True)
            await _sdk(self._live().exec, ["sh", "-c", script, "sh", *argv], opts)

        async def read(self, runtime: Any, path: str, max_bytes: "int | None" = None) -> bytes:
            if max_bytes is not None:
                return await super().read(runtime, path, max_bytes)
            return await _sdk(self._live().read_file, posixpath.join(self._workdir, path))

        async def write(self, runtime: Any, path: str, data: bytes) -> None:
            await _sdk(self._live().write_file, posixpath.join(self._workdir, path), data)

        def cleanup(self) -> None:
            # The handle goes only once the machine has, so the exit hook can try again.
            if self._machine is None:
                return
            try:
                self._machine.delete()
            except Exception as error:  # noqa: BLE001 - best-effort, but a leak must show
                if getattr(error, "code", None) != "NOT_FOUND":
                    logger.warning("could not delete smol machine %s: %s", self._machine.id, error)
                    return
            self._machine = None
