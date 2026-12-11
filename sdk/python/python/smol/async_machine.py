"""Async wrapper over :class:`Machine` — the same API, but every call that does
I/O is awaitable and runs off the event loop, so nothing blocks.

The sync :class:`Machine` (and its transports) is the single source of truth for
behaviour; ``AsyncMachine`` just offloads each blocking call to a worker thread
via :func:`asyncio.to_thread`. That keeps one implementation of the wire
protocol, readiness gating, and capability rules, while letting callers drive
many machines concurrently::

    import asyncio
    from smol import AsyncMachine, MachineConfig, ConnectOptions, PortSpec

    async def main():
        # Launch a fleet of disposable workers concurrently — none blocks the loop.
        cfg = MachineConfig(image="alpine:3.20", ports=[PortSpec(host=8080, guest=8080)])
        conn = ConnectOptions(target="cloud")
        machines = await asyncio.gather(*(AsyncMachine.create(cfg, conn) for _ in range(8)))
        try:
            await asyncio.gather(*(m.wait_until_ready() for m in machines))
            outs = await asyncio.gather(*(m.exec(["echo", "hi"]) for m in machines))
        finally:
            await asyncio.gather(*(m.delete() for m in machines))

    asyncio.run(main())
"""

from __future__ import annotations

import asyncio
from typing import Any, AsyncIterator, Optional

from .machine import Job, Machine
from .types import (
    MachineMetrics,
    CredentialSpec,
    JobInfo,
    JobOutput,
    MachineSummary,
    CacheDiskRef,
    PublishedCacheDisk,
    ConnectOptions,
    EgressInterceptor,
    ExecOptions,
    ExecResult,
    ImageInfo,
    MachineConfig,
    MachineUsageReport,
    ShareLink,
    PortableCheckpointInfo,
    MachineResources,
    PortEndpoint,
    PortSpec,
    PublishedPort,
)

__all__ = ["AsyncMachine"]


class AsyncMachine:
    """An awaitable view of a :class:`Machine`. Construct with :meth:`create`
    (or :meth:`connect`); clean up with :meth:`delete` (or ``async with``).

    Every I/O method mirrors :class:`Machine` but is a coroutine that runs the
    underlying blocking call in a thread — so a single event loop can create,
    drive, and tear down many machines at once without blocking."""

    def __init__(self, machine: Machine) -> None:
        self._m = machine

    def tunnel(self, port: int):
        """Return an async context manager for a private local TCP endpoint."""
        from .tunnel import open_tunnel
        return open_tunnel(self._m, port)

    @classmethod
    async def create(
        cls,
        config: Optional[MachineConfig] = None,
        conn: Optional[ConnectOptions] = None,
    ) -> "AsyncMachine":
        """Create and start a machine (awaits readiness, off the event loop)."""
        m = await asyncio.to_thread(Machine.create, config, conn)
        return cls(m)

    @classmethod
    async def connect(
        cls,
        machine_id: str,
        conn: Optional[ConnectOptions] = None,
    ) -> "AsyncMachine":
        """Attach to an EXISTING machine without creating a new one.

        This does not wait for cloud readiness; await :meth:`wait_until_ready`
        before doing work."""
        m = await asyncio.to_thread(Machine.connect, machine_id, conn)
        return cls(m)

    @classmethod
    async def open(cls, machine_id: str, conn: Optional[ConnectOptions] = None) -> "AsyncMachine":
        """Open a handle to an EXISTING machine without starting it; see
        :meth:`Machine.open`."""
        return cls(await asyncio.to_thread(Machine.open, machine_id, conn))

    @staticmethod
    async def delete_by_name(
        machine_id: str, conn: Optional[ConnectOptions] = None, drain_secs: Optional[float] = None
    ) -> None:
        """Delete a machine by name without booting it; see
        :meth:`Machine.delete_by_name`."""
        await asyncio.to_thread(Machine.delete_by_name, machine_id, conn, drain_secs)

    @classmethod
    async def restore_checkpoint(
        cls,
        checkpoint_id: str,
        name: str,
        conn: Optional[ConnectOptions] = None,
        network: Optional[bool] = None,
        cache_disk: Optional[CacheDiskRef] = None,
    ) -> "AsyncMachine":
        """Restore a local artifact or durable cloud checkpoint and await readiness.
        With a cloud target, a local checkpoint file is uploaded first.
        ``cache_disk`` fills the checkpoint's cache slot (cloud only)."""
        machine = await asyncio.to_thread(
            Machine.restore_checkpoint, checkpoint_id, name, conn, network, cache_disk
        )
        return cls(machine)

    @staticmethod
    async def delete_checkpoint(checkpoint_id: str, conn: Optional[ConnectOptions] = None) -> None:
        """Delete a local checkpoint file or a durable cloud checkpoint by id."""
        await asyncio.to_thread(Machine.delete_checkpoint, checkpoint_id, conn)

    @staticmethod
    async def list(
        conn: Optional[ConnectOptions] = None, labels: Optional[dict[str, str]] = None
    ) -> "list[MachineSummary]":
        """The cloud account's machines, optionally filtered by labels."""
        return await asyncio.to_thread(Machine.list, conn, labels)

    @staticmethod
    async def probe(conn: Optional[ConnectOptions] = None) -> None:
        """Check that a cloud connection works."""
        await asyncio.to_thread(Machine.probe, conn)

    @staticmethod
    async def upload_checkpoint(
        path: str,
        conn: Optional[ConnectOptions] = None,
    ) -> dict:
        """Upload a ``.checkpoint`` file taken on this computer to the cloud."""
        return await asyncio.to_thread(Machine.upload_checkpoint, path, conn)

    @classmethod
    async def restore(
        cls,
        checkpoint_id: str,
        name: str,
        conn: Optional[ConnectOptions] = None,
    ) -> "AsyncMachine":
        """Restore a local artifact or cloud checkpoint; alias of ``restore_checkpoint``."""
        return await cls.restore_checkpoint(checkpoint_id, name, conn)

    @staticmethod
    async def export_checkpoint(source: str, output: str) -> int:
        """Export a local stored checkpoint directory as one portable file."""
        return await asyncio.to_thread(Machine.export_checkpoint, source, output)

    @staticmethod
    async def prune_checkpoint_store(store: str) -> int:
        """Remove objects unreferenced by retained checkpoints in a local store."""
        return await asyncio.to_thread(Machine.prune_checkpoint_store, store)

    @property
    def name(self) -> str:
        """The machine's name / identifier."""
        return self._m.name

    @property
    def id(self) -> str:
        """The machine's id (cloud ``mach-…`` id, or the name on local)."""
        return self._m.id

    async def state(self) -> str:
        """Current lifecycle state. Cloud ``"started"`` means the VM process
        launched, not that it is ready for work."""
        return await asyncio.to_thread(self._m.state)

    async def info(self) -> dict:
        """The machine's full cloud record. Cloud only."""
        return await asyncio.to_thread(self._m.info)

    async def logs(self, tail: int = 100) -> str:
        """The last ``tail`` lines of the console log. Cloud only."""
        return await asyncio.to_thread(self._m.logs, tail)

    async def export_artifact(self) -> dict:
        """Export this stopped machine as a ``.smolmachine``. Cloud only."""
        return await asyncio.to_thread(self._m.export_artifact)

    async def start_job(
        self,
        command: "list[str] | str",
        *,
        workdir: Optional[str] = None,
        env: Optional[dict] = None,
        timeout: Optional[int] = None,
        user: Optional[str] = None,
    ) -> "AsyncJob":
        """Start a detached job (see :meth:`Machine.start_job`). Cloud only."""
        job = await asyncio.to_thread(
            lambda: self._m.start_job(command, workdir=workdir, env=env, timeout=timeout, user=user)
        )
        return AsyncJob(job)

    async def jobs(self) -> "list[JobInfo]":
        """This machine's jobs, newest first. Cloud only."""
        return await asyncio.to_thread(self._m.jobs)

    def job(self, job_id: str) -> "AsyncJob":
        """A handle to an existing job by id. Makes no request. Cloud only."""
        return AsyncJob(self._m.job(job_id))

    async def ready(self) -> bool:
        """Whether the machine is READY to do work (see :meth:`Machine.ready`)."""
        return await asyncio.to_thread(self._m.ready)

    async def ready_at(self) -> Optional[str]:
        """When the machine first became ready (RFC3339), or ``None``."""
        return await asyncio.to_thread(self._m.ready_at)

    async def wait_until_ready(self, timeout_s: float = 120.0, interval_s: float = 1.0) -> None:
        """Await readiness (or raise on a failed/stopped state or timeout)."""
        await asyncio.to_thread(self._m.wait_until_ready, timeout_s, interval_s)

    def endpoint(self, port: int, path: Optional[str] = None) -> PortEndpoint:
        """Build an authenticated connect-bridge endpoint (URL + headers) for a
        published guest port. Pure URL construction — no I/O — so it is a plain
        (non-awaitable) method. See :meth:`Machine.endpoint`. (cloud)"""
        return self._m.endpoint(port, path)

    async def request(
        self,
        port: int,
        path: Optional[str] = None,
        method: str = "GET",
        data: Optional[bytes] = None,
        timeout_s: float = 30.0,
    ) -> bytes:
        """Authenticated HTTP request to a published guest port via the connect
        bridge; returns the raw response body bytes. (cloud)"""
        return await asyncio.to_thread(self._m.request, port, path, method, data, timeout_s)

    async def url(self) -> Optional[str]:
        """Public ingress URL for the machine's first published port (cloud)."""
        return await asyncio.to_thread(self._m.url)

    async def exec(self, command: list[str], opts: Optional[ExecOptions] = None) -> ExecResult:
        """Execute a command directly in the machine.

        Cancelling the awaiting task kills a local command; on the cloud the
        request is abandoned and the command runs to its own end."""
        cancel, run = self._m._exec_cancellable(command, opts)
        if cancel is None:
            return await asyncio.to_thread(self._m.exec, command, opts)
        try:
            return await asyncio.to_thread(run)
        except asyncio.CancelledError:
            cancel.cancel()
            raise

    async def run(self, image: str, command: list[str], opts: Optional[ExecOptions] = None) -> ExecResult:
        """Pull an image (if needed) and run a command in a container. (local)"""
        return await asyncio.to_thread(self._m.run, image, command, opts)

    async def exec_stream(
        self, command: list[str], opts: Optional[ExecOptions] = None
    ) -> AsyncIterator[dict]:
        """Execute a command and yield its output events LIVE.

        Bridges the sync stream to async by pulling each event off the event
        loop, so streaming never blocks other coroutines. Stopping early —
        ``break``, cancelling the task, or closing the generator — kills the
        command."""
        stream = await asyncio.to_thread(self._m.exec_stream, command, opts)
        sentinel = object()

        def _next():
            try:
                return next(stream)
            except StopIteration:
                return sentinel

        try:
            while True:
                event = await asyncio.to_thread(_next)
                if event is sentinel:
                    return
                yield event
        finally:
            # A no-op once the command has exited; otherwise this wakes the
            # worker thread still blocked on the next event.
            stream.close()

    async def read_file(self, path: str) -> bytes:
        """Read a file from the machine."""
        return await asyncio.to_thread(self._m.read_file, path)

    async def write_file(self, path: str, data: bytes | str, mode: Optional[int] = None) -> None:
        """Write a file into the machine."""
        await asyncio.to_thread(self._m.write_file, path, data, mode)

    async def pull_image(self, image: str) -> ImageInfo:
        """Pull an OCI image into the machine's storage. (local)"""
        return await asyncio.to_thread(self._m.pull_image, image)

    async def list_images(self) -> list[ImageInfo]:
        """List cached OCI images. (local)"""
        return await asyncio.to_thread(self._m.list_images)

    async def sync(self) -> None:
        """Copy guest-local staged mounts back to their host directories without stopping."""
        await asyncio.to_thread(self._m.sync)

    async def stop(self, drain_secs: Optional[float] = None, timeout_secs: Optional[float] = None) -> None:
        """Stop the machine; see :meth:`Machine.stop`."""
        await asyncio.to_thread(self._m.stop, drain_secs, timeout_secs)

    async def set_network_policy(self, policy: Any) -> None:
        """Replace the machine's outbound network policy; see :meth:`Machine.set_network_policy`."""
        await asyncio.to_thread(self._m.set_network_policy, policy)

    async def set_env(self, env: "dict[str, str]") -> None:
        """Replace the machine's environment while it runs; see :meth:`Machine.set_env`."""
        await asyncio.to_thread(self._m.set_env, env)

    async def set_labels(self, labels: "dict[str, Optional[str]]") -> None:
        """Change the machine's labels; see :meth:`Machine.set_labels`."""
        await asyncio.to_thread(self._m.set_labels, labels)

    async def metrics(self) -> "MachineMetrics":
        """Read the machine's live figures; see :meth:`Machine.metrics`."""
        return await asyncio.to_thread(self._m.metrics)

    async def set_credentials(self, credentials: "list[CredentialSpec]") -> None:
        """Replace the machine's credential bindings; see :meth:`Machine.set_credentials`."""
        await asyncio.to_thread(self._m.set_credentials, credentials)

    async def update_credential_values(self, values: "dict[str, str]") -> None:
        """Hand the machine new credential values; see :meth:`Machine.update_credential_values`."""
        await asyncio.to_thread(self._m.update_credential_values, values)

    async def ports(self) -> "list[PublishedPort]":
        """The machine's published ports, whether or not it runs; see :meth:`Machine.ports`."""
        return await asyncio.to_thread(self._m.ports)

    async def publish(self, guest: int, host: Optional[int] = None, protocol: str = "tcp") -> PublishedPort:
        """Publish a guest port on the host; see :meth:`Machine.publish`."""
        return await asyncio.to_thread(self._m.publish, guest, host, protocol)

    async def publish_atomic(self, guest: int) -> PublishedPort:
        """Allocate and retain a local loopback TCP listener atomically."""
        return await asyncio.to_thread(self._m.publish_atomic, guest)

    async def unpublish(
        self, guest: Optional[int] = None, host: Optional[int] = None, protocol: str = "tcp"
    ) -> None:
        """Stop publishing a port; see :meth:`Machine.unpublish`."""
        await asyncio.to_thread(self._m.unpublish, guest, host, protocol)

    async def pack(self, path: str) -> str:
        """Pack this stopped machine into a ``.smolmachine``; see :meth:`Machine.pack`."""
        return await asyncio.to_thread(self._m.pack, path)

    async def pause(self) -> None:
        """Save RAM and disk durably, then stop."""
        await asyncio.to_thread(self._m.pause)

    async def resume(
        self, wait_until_ready: bool = True, egress_interceptor: Optional[EgressInterceptor] = None
    ) -> None:
        """Resume saved execution in this machine.

        A local machine that needs an egress interceptor is given its binding
        again: the handle reuses the one it has, or accepts a fresh one.
        """
        await asyncio.to_thread(self._m.resume, wait_until_ready, egress_interceptor)

    async def start(
        self, egress_interceptor: Optional[EgressInterceptor] = None, wait_until_ready: bool = True
    ) -> None:
        """Start (resume) a stopped machine, waiting until its agent is ready. The
        counterpart to :meth:`stop`; disk state is preserved across the cycle."""
        await asyncio.to_thread(self._m.start, egress_interceptor, wait_until_ready)

    async def delete(
        self, include_usage: bool = False, drain_secs: Optional[float] = None
    ) -> Optional[MachineUsageReport]:
        """Stop the machine and delete its storage. On the cloud target, pass
        ``include_usage=True`` to also get the fully settled usage + cost back
        in one call."""
        return await asyncio.to_thread(self._m.delete, include_usage, drain_secs)

    async def usage(self) -> MachineUsageReport:
        """Metered usage + cost for this machine (cloud target); readable up to
        30 days after deletion."""
        return await asyncio.to_thread(self._m.usage)

    async def share(self) -> ShareLink:
        """Mint an anonymous share link for this machine's published app (cloud
        target). Anyone holding the URL reaches the app without a smolmachines
        account, so treat it as a credential."""
        return await asyncio.to_thread(self._m.share)

    async def unshare(self) -> None:
        """Revoke this machine's anonymous share link (cloud target)."""
        await asyncio.to_thread(self._m.unshare)

    async def port_links(self) -> "dict[int, str]":
        """A login-free URL for each published port; see :meth:`Machine.port_links`."""
        return await asyncio.to_thread(self._m.port_links)

    async def revoke_port_links(self) -> None:
        """Revoke this machine's port links; see :meth:`Machine.revoke_port_links`."""
        await asyncio.to_thread(self._m.revoke_port_links)

    async def publish_cache_disk(self) -> "PublishedCacheDisk":
        """Publish this machine's cache disk as its cache disk's next version
        (cloud target). Stop the machine first."""
        return await asyncio.to_thread(self._m.publish_cache_disk)

    async def checkpoint(
        self, output: Optional[str] = None, *, store: Optional[str] = None
    ) -> PortableCheckpointInfo:
        """Capture this machine, optionally reusing a local checkpoint store."""
        return await asyncio.to_thread(self._m.checkpoint, output, store=store)

    async def checkpoints(self) -> "list[PortableCheckpointInfo]":
        """List durable portable checkpoints captured from this machine."""
        return await asyncio.to_thread(self._m.checkpoints)

    async def resize(
        self,
        *,
        cpus: Optional[int] = None,
        memory_mb: Optional[int] = None,
        storage_gb: Optional[int] = None,
        overlay_gb: Optional[int] = None,
    ) -> MachineResources:
        """Add CPUs, RAM or disk to this running machine without rebooting it.
        Sizes are totals, checked together, then applied RAM first. On the cloud the
        machine has one disk, set with ``storage_gb``."""
        return await asyncio.to_thread(
            lambda: self._m.resize(
                cpus=cpus, memory_mb=memory_mb, storage_gb=storage_gb, overlay_gb=overlay_gb
            )
        )

    async def fork(
        self,
        name: str,
        ports: Optional[list[PortSpec]] = None,
        *,
        checkpointable: bool = False,
    ) -> "AsyncMachine":
        """Deprecated alias for :meth:`branch`."""
        return await self.branch(
            name,
            ports,
            checkpointable=checkpointable,
        )

    async def branch(
        self,
        name: str,
        ports: Optional[list[PortSpec]] = None,
        *,
        branchable: bool = False,
        checkpointable: Optional[bool] = None,
        freeze_source: bool = False,
        keep_machine_id: bool = False,
    ) -> "AsyncMachine":
        """Branch an independent copy-on-write child from this running source.

        ``freeze_source=True`` keeps the source paused as a reusable branch
        base. ``keep_machine_id=True`` keeps the source's machine-id in the
        child so Nx-style caches keyed by it survive.
        """
        clone = await asyncio.to_thread(
            self._m.branch,
            name,
            ports,
            branchable=branchable,
            checkpointable=checkpointable,
            freeze_source=freeze_source,
            keep_machine_id=keep_machine_id,
        )
        return AsyncMachine(clone)

    async def fork_batch(
        self,
        count: Optional[int] = None,
        *,
        names: Optional[list[str]] = None,
        name_prefix: Optional[str] = None,
        ports: Optional[list[PortSpec]] = None,
    ) -> "list[AsyncMachine]":
        """Deprecated alias for :meth:`branch_batch`."""
        return await self.branch_batch(
            count, names=names, name_prefix=name_prefix, ports=ports
        )

    async def branch_batch(
        self,
        count: Optional[int] = None,
        *,
        names: Optional[list[str]] = None,
        name_prefix: Optional[str] = None,
        ports: Optional[list[PortSpec]] = None,
        freeze_source: bool = False,
        keep_machine_id: bool = False,
    ) -> "list[AsyncMachine]":
        """Branch this source into many independent children in one call.

        ``freeze_source=True`` keeps the source paused as a reusable branch
        base. ``keep_machine_id=True`` keeps the source's machine-id in every
        child.
        """
        children = await asyncio.to_thread(
            self._m.branch_batch,
            count,
            names=names,
            name_prefix=name_prefix,
            ports=ports,
            freeze_source=freeze_source,
            keep_machine_id=keep_machine_id,
        )
        return [AsyncMachine(child) for child in children]

    async def assign(
        self,
        lease_id: str,
        *,
        task: object = None,
        files: Optional[dict[str, bytes]] = None,
        secrets: Optional[dict[str, str]] = None,
        ports: Optional[list[PortSpec]] = None,
        ttl_secs: Optional[int] = None,
        heartbeat_secs: Optional[int] = None,
    ) -> "AsyncEpisode":
        """Assign an RL episode (cloud target only): fork + provision a clone under
        an idempotent lease. See :meth:`Machine.assign`. Returns an
        :class:`AsyncEpisode` usable as an async context manager for guaranteed
        teardown."""
        ep = await asyncio.to_thread(
            self._m.assign,
            lease_id,
            task=task,
            files=files,
            secrets=secrets,
            ports=ports,
            ttl_secs=ttl_secs,
            heartbeat_secs=heartbeat_secs,
        )
        return AsyncEpisode(AsyncMachine(ep.machine), ep)

    async def reward_fork(
        self,
        command: list[str],
        opts: Optional[ExecOptions] = None,
        name: Optional[str] = None,
    ) -> ExecResult:
        """Score this machine's state WITHOUT mutating it: fork an ephemeral clone,
        run the grader ``command`` in it, then destroy it. The returned
        :class:`ExecResult` is your reward signal. RL "reward judging without side
        effects" as one call; the clone is always cleaned up. Requires this machine
        to be ``forkable``. See :meth:`Machine.reward_fork`."""
        return await asyncio.to_thread(self._m.reward_fork, command, opts, name)

    # -- async context manager: auto-delete on exit --
    async def __aenter__(self) -> "AsyncMachine":
        return self

    async def __aexit__(self, *exc: object) -> None:
        await self.delete()


class AsyncJob:
    """Async view of a detached job (see :class:`smol.Job`)."""

    def __init__(self, job: Job) -> None:
        self._j = job

    @property
    def id(self) -> str:
        return self._j.id

    async def info(self) -> JobInfo:
        return await asyncio.to_thread(self._j.info)

    async def output(self, *, stream: str = "stdout", offset: int = 0, limit: Optional[int] = None) -> JobOutput:
        return await asyncio.to_thread(lambda: self._j.output(stream=stream, offset=offset, limit=limit))

    async def read_all(self, stream: str = "stdout") -> bytes:
        return await asyncio.to_thread(self._j.read_all, stream)

    async def cancel(self) -> JobInfo:
        return await asyncio.to_thread(self._j.cancel)

    async def wait(self, *, poll_s: float = 1.0, timeout_s: Optional[float] = None) -> JobInfo:
        """Poll until the job is no longer running, sleeping on the event loop
        between polls rather than in a thread."""
        loop = asyncio.get_running_loop()
        deadline = None if timeout_s is None else loop.time() + timeout_s
        while True:
            info = await self.info()
            if info.state != "running":
                return info
            delay = poll_s
            if deadline is not None:
                left = deadline - loop.time()
                if left <= 0:
                    from .errors import SmolError
                    raise SmolError("TIMEOUT", f"job {self.id} still running after {timeout_s:g}s")
                delay = min(poll_s, left)
            await asyncio.sleep(delay)


class AsyncEpisode:
    """Async view of a leased RL episode (see :class:`smol.Episode`). Created by
    :meth:`AsyncMachine.assign`; use as an async context manager for guaranteed
    teardown."""

    def __init__(self, machine: "AsyncMachine", episode: object) -> None:
        self._machine = machine
        self._ep = episode  # the underlying sync smol.Episode

    @property
    def machine(self) -> "AsyncMachine":
        """The episode's provisioned clone."""
        return self._machine

    @property
    def lease_id(self) -> str:
        return self._ep.lease_id

    async def exec(self, command: list[str], opts: Optional[ExecOptions] = None) -> ExecResult:
        """Run a command in the episode's machine."""
        return await self._machine.exec(command, opts)

    async def heartbeat(self) -> None:
        """Keep the lease alive (call within your ``heartbeat_secs`` cadence)."""
        await asyncio.to_thread(self._ep.heartbeat)

    async def complete(
        self,
        reason: str = "done",
        *,
        score: Optional[float] = None,
        result: Any = None,
    ) -> None:
        """Finish the episode with a termination reason and tear its clone down;
        optionally record a ``score`` + JSON ``result`` (read back via
        :meth:`status`). Idempotent."""
        await asyncio.to_thread(
            lambda: self._ep.complete(reason, score=score, result=result)
        )

    async def status(self) -> "dict[str, Any]":
        """Read the lease's status/outcome (state, reason, score, result)."""
        return await asyncio.to_thread(self._ep.status)

    async def __aenter__(self) -> "AsyncEpisode":
        return self

    async def __aexit__(self, exc_type: object, *_: object) -> None:
        try:
            await self.complete("done" if exc_type is None else "agent_failed")
        except Exception:
            pass
