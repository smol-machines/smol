"""The public ``Machine`` API — one interface over local (embedded) or cloud.

Mirrors the Node SDK's ``machine.ts`` (sync, since the embedded engine blocks)::

    from smol import Machine, MachineConfig, ResourceSpec

    with Machine.create(MachineConfig(resources=ResourceSpec(cpus=2, memory_mb=1024))) as m:
        res = m.run("python:3.12", ["python", "-c", "print(2 ** 10)"])
        res.assert_success()
        print(res.stdout)  # 1024
"""

from __future__ import annotations

import os
import time
import uuid
from typing import Any, Callable, Optional

from .transport import (
    ExecStream,
    LocalTransport,
    Transport,
    _load_native,
    connect_transport,
    delete_machine_transport,
    open_transport,
    create_cache_disk,
    create_filesystem,
    create_volume,
    delete_cache_disk,
    delete_filesystem,
    delete_volume,
    get_cache_disk,
    get_volume,
    list_cache_disks,
    list_filesystems,
    list_volumes,
    delete_checkpoint_transport,
    list_machines_transport,
    make_transport,
    restore_checkpoint_transport,
    upload_checkpoint,
)
from .errors import InvalidConfigError, NotSupportedError, SmolError, wrap_native_error
from .types import (
    CredentialSpec,
    MachineMetrics,
    JobInfo,
    JobOutput,
    MachineSummary,
    CacheDiskInfo,
    CacheDiskRef,
    FilesystemInfo,
    VolumeInfo,
    ConnectOptions,
    PublishedCacheDisk,
    ExecOptions,
    ExecResult,
    EgressInterceptor,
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

__all__ = ["Machine"]


def _free_host_port() -> int:
    """A host port free right now on loopback, for a publish that names none."""
    import socket

    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Machine:
    """A running microVM sandbox. Create with :meth:`create`; clean up with
    :meth:`delete` (or use it as a context manager)."""

    def __init__(self, transport: Transport) -> None:
        self._t = transport

    @classmethod
    def create(
        cls,
        config: Optional[MachineConfig] = None,
        conn: Optional[ConnectOptions] = None,
    ) -> "Machine":
        """Create and start a machine.

        On the cloud target, this does not return until the machine is ready for
        work: the guest agent is reachable and any published port is accepting
        connections. Cloud state ``"started"`` alone means only that the VM
        process launched.

        :param config: machine configuration (a name is generated if omitted;
            ``image`` is required for the cloud target, optional for local).
        :param conn: backend selection (local embedded by default).
        """
        return cls(make_transport(config or MachineConfig(), conn))

    @classmethod
    def connect(
        cls,
        machine_id: str,
        conn: Optional[ConnectOptions] = None,
    ) -> "Machine":
        """Attach to an EXISTING machine without creating a new one — to drive a
        machine made elsewhere (another process, the console, the REST API).

        * local (default): re-opens a persisted machine by NAME, starting it if
          stopped — pairs with ``Machine.create(MachineConfig(name=…),
          persistent=True)``. A paused machine stays paused until you call
          :meth:`resume` to restore its saved execution. Set
          ``ConnectOptions(wait_for_ports=False)`` to attach once guest execution
          works when an application port is closed.
        * cloud: looks up the machine by id; raises if it doesn't exist.

          This does not wait for readiness; call :meth:`wait_until_ready`
          before ``exec``, using a connect endpoint, or expecting the workload
          to respond. It does not start a stopped machine either, and a machine
          created through the REST API (``POST /v1/machines``) or the console
          is stopped until started: call :meth:`start`, which waits for
          readiness, instead.

        :param machine_id: local machine name, or cloud machine id (``mach-…``).
        :param conn: backend selection (local by default; cloud via
            ``ConnectOptions(target='cloud', api_key=…)`` or ``SMOL_CLOUD_TOKEN``).
        """
        return cls(connect_transport(machine_id, conn))

    @classmethod
    def restore_checkpoint(
        cls,
        checkpoint_id: str,
        name: str,
        conn: Optional[ConnectOptions] = None,
        network: Optional[bool] = None,
        cache_disk: Optional[CacheDiskRef] = None,
    ) -> "Machine":
        """Restore a local artifact or durable cloud checkpoint and await readiness.

        With a cloud target, a checkpoint file on this computer is uploaded
        first, so a machine checkpointed here resumes in the cloud.
        ``network`` gives a cloud machine outbound access (blocked when unset).
        ``cache_disk`` mounts that cache in the slot the checkpoint's machine
        was created with (``CacheDiskRef(..., slot=True)``); it must be no
        larger than the slot and mount at the slot's path. Cloud only.
        """
        return cls(
            restore_checkpoint_transport(
                checkpoint_id,
                name,
                conn,
                network,
                cache_disk,
            )
        )

    @staticmethod
    def delete_checkpoint(checkpoint_id: str, conn: Optional[ConnectOptions] = None) -> None:
        """Delete a local checkpoint file or a durable cloud checkpoint by id.

        A cloud checkpoint that a machine was restored from, or that holds a
        paused machine's saved execution, is refused until that machine is gone.
        """
        delete_checkpoint_transport(checkpoint_id, conn)

    @classmethod
    def open(cls, machine_id: str, conn: Optional[ConnectOptions] = None) -> "Machine":
        """Open a handle to an EXISTING machine without starting it or waiting
        for it — to describe, stop, resize or delete it, including one that can
        no longer boot. ``state()`` reports ``"stopped"`` for a stopped one;
        :meth:`start` boots it.

        * local: by name; raises ``SmolError`` with code ``NOT_FOUND`` when
          none exists.
        * cloud: by id, as :meth:`connect`.
        """
        return cls(open_transport(machine_id, conn))

    @staticmethod
    def delete_by_name(
        machine_id: str, conn: Optional[ConnectOptions] = None, drain_secs: Optional[float] = None
    ) -> None:
        """Delete a machine by name (cloud: id) without a handle and without
        booting it, running or not. Deleting one that does not exist succeeds.
        ``drain_secs`` lets running commands and transfers finish first (local)."""
        delete_machine_transport(machine_id, conn, drain_secs)

    @staticmethod
    def list(
        conn: Optional[ConnectOptions] = None, labels: Optional[dict[str, str]] = None
    ) -> "list[MachineSummary]":
        """List machines on the selected target without starting them.

        Local listing sees the shared host database; Cloud listing sees the
        account's machines. ``labels`` filters on every given key/value.
        """
        return list_machines_transport(conn, labels)

    @staticmethod
    def probe(conn: Optional[ConnectOptions] = None) -> None:
        """Check that a cloud connection works: the key is accepted and the base
        URL answers with a machine list. Raises otherwise."""
        list_machines_transport(conn)

    @staticmethod
    def upload_checkpoint(
        path: str,
        conn: Optional[ConnectOptions] = None,
        on_progress: Optional[Callable[[int, int], None]] = None,
    ) -> dict:
        """Upload a ``.checkpoint`` file taken on this computer to the cloud.

        Returns the checkpoint (``id``, ``status``, ``sizeBytes``, ``arch``);
        restore it by id with a cloud target. ``on_progress(sent, total)``
        reports bytes uploaded so far.
        """
        return upload_checkpoint(path, conn, on_progress)

    @staticmethod
    def export_checkpoint(source: str, output: str) -> int:
        """Export a local stored checkpoint directory as one portable file."""
        try:
            return int(
                _load_native().Machine.export_checkpoint(
                    os.path.abspath(source),
                    os.path.abspath(output),
                )
            )
        except Exception as error:  # noqa: BLE001
            raise wrap_native_error(error) from error

    @staticmethod
    def prune_checkpoint_store(store: str) -> int:
        """Remove objects unreferenced by retained checkpoints in a local store."""
        try:
            return int(
                _load_native().Machine.prune_checkpoint_store(
                    os.path.abspath(store)
                )
            )
        except Exception as error:  # noqa: BLE001
            raise wrap_native_error(error) from error

    @classmethod
    def restore(
        cls,
        checkpoint_id: str,
        name: str,
        conn: Optional[ConnectOptions] = None,
    ) -> "Machine":
        """Restore a local artifact or cloud checkpoint; alias of ``restore_checkpoint``."""
        return cls.restore_checkpoint(checkpoint_id, name, conn)

    @property
    def name(self) -> str:
        """The machine's name / identifier."""
        return self._t.name

    @property
    def id(self) -> str:
        """The machine's id — the cloud ``mach-…`` id (or the name on local). Handy
        right after :meth:`create`/:meth:`fork` so you don't have to list the
        tenant to find the machine you just made."""
        return self._t.machine_id

    def state(self) -> str:
        """Current lifecycle state. On cloud, ``"started"`` means only that the
        VM process launched; use :meth:`ready` or :meth:`wait_until_ready`
        before doing work."""
        return self._t.state()

    def info(self) -> dict:
        """The machine's full cloud record, every field the control plane
        returns (env, readiness, ports, …). Cloud only."""
        if not hasattr(self._t, "info"):
            raise NotSupportedError("info is cloud-only")
        return self._t.info()

    def logs(self, tail: int = 100) -> str:
        """The last ``tail`` lines of the machine's console log. Cloud only."""
        if not hasattr(self._t, "logs"):
            raise NotSupportedError("logs is cloud-only")
        return self._t.logs(tail)

    def export_artifact(self) -> dict:
        """Export this stopped machine as a ``.smolmachine`` in your registry
        namespace. Distinct from a portable checkpoint, which also keeps live
        memory. Cloud only."""
        if not hasattr(self._t, "export_artifact"):
            raise NotSupportedError("export_artifact is cloud-only")
        return self._t.export_artifact()

    def start_job(
        self,
        command: "list[str] | str",
        *,
        workdir: Optional[str] = None,
        env: Optional[dict] = None,
        timeout: Optional[int] = None,
        user: Optional[str] = None,
    ) -> "Job":
        """Start ``command`` as a detached job and return at once. Its output
        and exit code are kept in the machine, so the caller can disconnect and
        come back: poll with :meth:`Job.wait`, read output from an offset with
        :meth:`Job.output`. The machine does not auto-stop while the job runs.
        A string runs through ``sh -c``; the image needs ``sh``. ``timeout``
        stops the job with SIGTERM after that many seconds (exit 143). Cloud
        only.

        Unlike :meth:`exec`, a job survives a dropped connection, so prefer it
        for anything that runs longer than a few minutes."""
        if not hasattr(self._t, "start_job"):
            raise NotSupportedError("start_job is cloud-only")
        info = self._t.start_job(command, workdir=workdir, env=env, timeout=timeout, user=user)
        return Job(self._t, info.id)

    def jobs(self) -> "list[JobInfo]":
        """This machine's jobs, newest first, as last recorded (up to 100).
        Use :meth:`Job.info` for a job's live state. Cloud only."""
        if not hasattr(self._t, "list_jobs"):
            raise NotSupportedError("jobs is cloud-only")
        return self._t.list_jobs()

    def job(self, job_id: str) -> "Job":
        """A handle to an existing job by id, for example one started by another
        process. Makes no request. Cloud only."""
        if not hasattr(self._t, "get_job"):
            raise NotSupportedError("job is cloud-only")
        return Job(self._t, job_id)

    def ready(self) -> bool:
        """Whether the machine is READY to do work. :meth:`state` becoming
        ``"started"`` means only that the VM process launched — the guest is
        still booting and is NOT yet usable. ``ready`` becomes true once the
        in-VM agent is reachable (an ``exec``/``connect`` will succeed) and any
        published port accepts connections. Gate on this, not ``state``, before
        driving the machine. (cloud; local reports ready once running.)"""
        return self._t.ready()

    def ready_at(self) -> Optional[str]:
        """When the machine first became ready (RFC3339), or ``None`` if not yet."""
        return self._t.ready_at()

    def wait_until_ready(self, timeout_s: float = 120.0, interval_s: float = 1.0) -> None:
        """Block until the machine is ``ready`` (or raise on a failed/stopped
        state or timeout). :meth:`create` already waits for readiness, so this is
        for machines attached via :meth:`connect`, or to re-assert readiness."""
        self._t.wait_until_ready(timeout_s, interval_s)

    def endpoint(self, port: int, path: Optional[str] = None) -> PortEndpoint:
        """An authenticated endpoint (URL + headers) to reach a PUBLISHED guest
        port through the control plane's connect bridge — no Cloudflare/
        localhost.run tunnel, no public exposure, no egress allow-list. Have the
        in-VM worker LISTEN on the port and connect *inbound*: plug ``ws_url``
        into a WebSocket client (passing ``headers``) or ``http_url`` into an
        HTTP client. The machine must publish the port
        (``ports=[PortSpec(...)]`` at create). (cloud)"""
        return self._t.endpoint(port, path)

    def request(
        self,
        port: int,
        path: Optional[str] = None,
        method: str = "GET",
        data: Optional[bytes] = None,
        timeout_s: float = 30.0,
    ) -> bytes:
        """Convenience: an authenticated HTTP request to a published guest port
        via the connect bridge; returns the raw response body bytes. (cloud)"""
        return self._t.request(port, path, method, data, timeout_s)

    def url(self) -> Optional[str]:
        """Public ingress URL for the machine's first published port (cloud).

        ``None`` until the machine is started with an allocated host port, for
        machines with no published port, or on the local target (no public
        ingress). Reach the deployed app over HTTPS at the returned URL.
        """
        return self._t.url()

    def exec(self, command: list[str], opts: Optional[ExecOptions] = None) -> ExecResult:
        """Execute a command directly in the machine."""
        return self._t.exec(command, opts)

    def run(self, image: str, command: list[str], opts: Optional[ExecOptions] = None) -> ExecResult:
        """Pull an image (if needed) and run a command in a container of it. (local)"""
        return self._t.run(image, command, opts)

    def exec_stream(self, command: list[str], opts: Optional[ExecOptions] = None) -> ExecStream:
        """Execute a command and stream its output LIVE as it is produced.

        Returns an :class:`ExecStream` yielding event dicts:
        ``{"kind": "stdout"|"stderr", "data": str}``,
        ``{"kind": "exit", "exit_code": int}``, or
        ``{"kind": "error", "message": str}``.

        ``stream.kill()`` stops the command from any thread; stopping early any
        other way (``break``, ``close()``, leaving a ``with`` block, dropping the
        stream) kills it too.
        """
        return self._t.exec_stream(command, opts)

    def _exec_cancellable(self, command: list[str], opts: Optional[ExecOptions]) -> "tuple[Any, Any]":
        """``(canceller, run)`` for an exec another thread can kill, or
        ``(None, None)`` where the transport cannot (the cloud)."""
        make = getattr(self._t, "canceller", None)
        if make is None:
            return None, None
        cancel = make()
        return cancel, lambda: self._t.exec(command, opts, cancel)

    def read_file(self, path: str) -> bytes:
        """Read a file from the machine."""
        return self._t.read_file(path)

    def write_file(self, path: str, data: bytes | str, mode: Optional[int] = None) -> None:
        """Write a file into the machine."""
        payload = data.encode() if isinstance(data, str) else data
        self._t.write_file(path, payload, mode)

    def pull_image(self, image: str) -> ImageInfo:
        """Pull an OCI image into the machine's storage. (local)"""
        return self._t.pull_image(image)

    def list_images(self) -> list[ImageInfo]:
        """List cached OCI images. (local)"""
        return self._t.list_images()

    def sync(self) -> None:
        """Copy guest-local staged mounts back to their host directories without stopping."""
        self._t.sync()

    def stop(self, drain_secs: Optional[float] = None, timeout_secs: Optional[float] = None) -> None:
        """Stop the machine. Its workload is sent its stop signal and given its
        stop timeout (``timeout_secs`` overrides it; ``0`` kills at once) to
        save state and exit first. A command or file transfer still running
        raises ``SmolError`` code ``INTERRUPTED`` unless ``drain_secs`` lets it
        finish; new ones are refused while the stop runs. (options: local)"""
        self._t.stop(drain_secs, timeout_secs)

    def set_network_policy(self, policy: Any) -> None:
        """Replace this machine's outbound network policy (what it may reach):
        ``"allow-all"``, ``"deny-all"``, or ``{"allow_hosts": [...],
        "allow_cidrs": [...]}``. Host names are exact (``api.github.com``) or
        ``*.domain`` for subdomains only; an allow list that names nothing
        allows nothing.

        Locally the machine must be stopped. On the cloud a running machine
        takes a new allow list at once; switching it to or from
        ``"allow-all"`` needs it stopped first, and ``"deny-all"`` is refused
        once the machine has run."""
        if not hasattr(self._t, "set_network_policy"):
            raise NotSupportedError("set_network_policy is not supported on this target")
        self._t.set_network_policy(policy)

    def set_env(self, env: "dict[str, str]") -> None:
        """Replace every environment variable the machine's commands start
        with, while it runs. Commands started from now on get the new set;
        processes already running keep theirs. (cloud)"""
        self._t.set_env(env)

    def set_labels(self, labels: "dict[str, Optional[str]]") -> None:
        """Change this machine's labels: a string sets or replaces that key,
        ``None`` removes it, and keys not named are kept. (cloud)"""
        self._t.set_labels(labels)

    def metrics(self) -> MachineMetrics:
        """Read the machine's live CPU, memory, disk and egress figures. (cloud)"""
        return self._t.metrics()

    def set_credentials(self, credentials: "list[CredentialSpec]") -> None:
        """Replace this machine's credential bindings with ``credentials``,
        while it is created, stopped or running. A running machine takes the
        change at once: a new host is trusted and a removed binding stops
        being substituted, with no restart.

        Locally a binding's ``value`` is held in this process's memory, and
        values already held for a binding that stays are kept; a machine that
        booted with no bindings takes them from its next start. On the cloud
        each ``value`` is stored for your account first, and a binding without
        one uses the credential already stored."""
        if not hasattr(self._t, "set_credentials"):
            raise NotSupportedError("set_credentials is not supported on this target")
        self._t.set_credentials(list(credentials))

    def update_credential_values(self, values: "dict[str, str]") -> None:
        """Hand this machine new values for its credential bindings, by
        binding name; its next request to a bound host carries them, with no
        restart. On the cloud a value belongs to your account's credential of
        that name, so every machine bound to it gets the new value."""
        if not hasattr(self._t, "update_credential_values"):
            raise NotSupportedError("update_credential_values is not supported on this target")
        self._t.update_credential_values(dict(values))

    def ports(self) -> "list[PublishedPort]":
        """The machine's published ports, whether or not it runs. On the cloud
        each host port is the node's, and a port not placed yet reports host 0."""
        return self._t.ports()

    def publish(
        self, guest: int, host: Optional[int] = None, protocol: str = "tcp"
    ) -> PublishedPort:
        """Publish a guest port on the host — on a running machine too,
        without a restart. Without ``host``, a free host port is picked.
        Returns the mapping now in effect. A running machine takes a TCP port
        now; a UDP port, or a machine not on virtio-net, needs it stopped. On
        the cloud the machine's node picks the host port (``host`` is ignored)
        and ports are TCP; reach the port with ``connect`` or the machine's URL."""
        if protocol not in ("tcp", "udp"):
            raise InvalidConfigError(f"unknown port protocol {protocol!r}: use tcp or udp")
        mapping = PublishedPort(guest=guest, host=host or _free_host_port(), protocol=protocol)  # type: ignore[arg-type]
        current = [p for p in self._t.ports() if not (p.host == mapping.host and p.protocol == protocol)]
        self._t.set_ports([*current, mapping])
        # Report what took effect: on the cloud the node chose the host port.
        now = [p for p in self._t.ports() if p.guest == guest and p.protocol == protocol]
        return next((p for p in now if p.host == mapping.host), now[0] if now else mapping)

    def publish_atomic(self, guest: int) -> PublishedPort:
        """Publish a local guest TCP port on an OS-allocated loopback listener.

        The engine owns the listener continuously, including during allocation.
        No free-port probe releases the port before publication. The machine
        must be running. Cloud and UDP publication use :meth:`publish` instead.
        """
        if not isinstance(self._t, LocalTransport):
            raise NotSupportedError("atomic loopback publication is local-only")
        if isinstance(guest, bool) or not isinstance(guest, int) or not 1 <= guest <= 65535:
            raise InvalidConfigError("guest must be a TCP port in 1..65535")
        return self._t.publish_atomic(guest)

    def unpublish(
        self, guest: Optional[int] = None, host: Optional[int] = None, protocol: str = "tcp"
    ) -> None:
        """Stop publishing a port, matched by ``guest`` port (every host port
        forwarding to it) or by ``host`` port. Connections already open carry
        on."""
        if guest is None and host is None:
            raise InvalidConfigError("unpublish needs a guest or a host port")
        current = self._t.ports()
        keep = [
            p
            for p in current
            if p.protocol != protocol
            or (guest is not None and p.guest != guest)
            or (host is not None and p.host != host)
        ]
        if len(keep) != len(current):
            self._t.set_ports(keep)

    def pack(self, path: str) -> str:
        """Pack this stopped machine into a ``.smolmachine`` at ``path``: its
        disks and configuration in one artifact that stays on this host.
        Create machines from it with ``Machine.create(MachineConfig(image=path))``.
        Returns the artifact's path. (local)"""
        return self._t.pack(path)

    def start(
        self, egress_interceptor: Optional[EgressInterceptor] = None, wait_until_ready: bool = True
    ) -> None:
        """Boot a stopped machine with its disk state, not its previous RAM.
        The local handle reuses its interceptor binding or accepts a fresh one.
        ``wait_until_ready=False`` returns once the start is accepted."""
        self._t.start(egress_interceptor, wait_until_ready)

    def pause(self) -> None:
        """Save RAM and disk durably, then stop at that execution boundary."""
        self._t.pause()

    def resume(
        self, wait_until_ready: bool = True, egress_interceptor: Optional[EgressInterceptor] = None
    ) -> None:
        """Resume saved execution in this machine.

        A local machine that needs an egress interceptor is given its binding
        again, since a pause never saves it: the handle reuses the one it has,
        or accepts a fresh one.
        """
        self._t.resume(wait_until_ready, egress_interceptor)

    def delete(
        self, include_usage: bool = False, drain_secs: Optional[float] = None
    ) -> Optional[MachineUsageReport]:
        """Stop the machine and delete its storage. On the cloud target, pass
        ``include_usage=True`` to also get the fully settled usage + cost back
        in one call — the control plane takes a final metering sample before
        teardown, so nothing accrues after the returned report."""
        if include_usage:
            return self._t.delete_with_usage()
        self._t.delete(drain_secs)
        return None

    def usage(self) -> MachineUsageReport:
        """Metered usage + cost for this machine (cloud target). Usage records
        survive deletion for 30 days. CPU/memory accrue via a rollup that
        samples every few minutes, so a mid-life read is a lower bound; the
        report is final once the machine stops or is deleted."""
        return self._t.usage()

    def share(self) -> ShareLink:
        """Mint an anonymous share link for this machine's published app (cloud
        target). Anyone holding the URL reaches the app without a smolmachines
        account, so treat it as a credential. Minting again replaces the
        previous token; :meth:`unshare` revokes it."""
        return self._t.share()

    def unshare(self) -> None:
        """Revoke this machine's anonymous share link (cloud target). The
        existing URL immediately stops granting access."""
        self._t.unshare()

    def port_links(self) -> "dict[int, str]":
        """A URL for each published port that reaches it with no login (cloud
        target), keyed by guest port: for a client that cannot send an API key,
        such as a sandbox framework calling its tunnel URLs. Anyone holding a
        link reaches the port, so treat it as a credential. The machine keeps one
        token, so calling again returns the same links; a port published later
        appears on the next call. :meth:`revoke_port_links` revokes them."""
        return self._t.port_links()

    def revoke_port_links(self) -> None:
        """Revoke this machine's port links (cloud target): every link stops
        working at once, and the next :meth:`port_links` issues new ones."""
        self._t.revoke_port_links()

    def publish_cache_disk(self) -> PublishedCacheDisk:
        """Publish this machine's cache disk, the version it started from plus
        everything it wrote, as its cache disk's next version (cloud target).
        Stop the machine first: a running machine is still writing it."""
        return self._t.publish_cache_disk()

    def checkpoint(
        self, output: Optional[str] = None, *, store: Optional[str] = None
    ) -> PortableCheckpointInfo:
        """Capture this machine, optionally reusing a local checkpoint store."""
        return self._t.checkpoint(output, store=store)

    def checkpoints(self) -> "list[PortableCheckpointInfo]":
        """List durable portable checkpoints captured from this machine."""
        return self._t.checkpoints()

    def resize(
        self,
        *,
        cpus: Optional[int] = None,
        memory_mb: Optional[int] = None,
        storage_gb: Optional[int] = None,
        overlay_gb: Optional[int] = None,
    ) -> MachineResources:
        """Add CPUs, RAM or disk to this running machine without rebooting it.
        Sizes are totals. Every target is checked before anything changes, then
        RAM, CPUs and disks are applied in that order. On the cloud the machine
        has one disk, set with ``storage_gb``, and memory and disk only grow."""
        return self._t.resize(
            cpus=cpus, memory_mb=memory_mb, storage_gb=storage_gb, overlay_gb=overlay_gb
        )

    def fork(
        self,
        name: str,
        ports: Optional[list[PortSpec]] = None,
        *,
        checkpointable: bool = False,
    ) -> "Machine":
        """Deprecated alias for :meth:`branch`.

        ``checkpointable=True`` retains the legacy spelling for creating a child
        that can itself become a branch source.
        """
        return self.branch(name, ports, checkpointable=checkpointable)

    def branch(
        self,
        name: str,
        ports: Optional[list[PortSpec]] = None,
        *,
        branchable: bool = False,
        checkpointable: Optional[bool] = None,
        freeze_source: bool = False,
        keep_machine_id: bool = False,
    ) -> "Machine":
        """Branch an independent child from this running source. The child
        inherits warm RAM and disk through copy-on-write while the source remains
        available for more branches. Create the source with
        ``MachineConfig(branchable=True)``.

        ``freeze_source=True`` keeps the source paused as a reusable branch
        base: later branches start from that same state, and a frozen source no
        longer counts toward the concurrency cap. The source cannot run
        commands again; work in its branches, or stop it.

        ``keep_machine_id=True`` keeps the source's ``/etc/machine-id`` in the
        child (hostname and SSH host keys are still re-minted), so tools that key
        a per-machine cache by it, such as Nx, keep seeing the source's cache.
        """
        promote = branchable or bool(checkpointable)
        extra: dict[str, bool] = {}
        if freeze_source:
            extra["freeze_source"] = True
        if keep_machine_id:
            extra["keep_machine_id"] = True
        return Machine(self._t.fork(name, ports, checkpointable=promote, **extra))

    def fork_batch(
        self,
        count: Optional[int] = None,
        *,
        names: Optional[list[str]] = None,
        name_prefix: Optional[str] = None,
        ports: Optional[list[PortSpec]] = None,
    ) -> "list[Machine]":
        """Deprecated alias for :meth:`branch_batch`."""
        return self.branch_batch(count, names=names, name_prefix=name_prefix, ports=ports)

    def branch_batch(
        self,
        count: Optional[int] = None,
        *,
        names: Optional[list[str]] = None,
        name_prefix: Optional[str] = None,
        ports: Optional[list[PortSpec]] = None,
        freeze_source: bool = False,
        keep_machine_id: bool = False,
    ) -> "list[Machine]":
        """Branch this source into many independent children in one call.

        The cloud operation is transactional: callers receive every child or
        none. Create the source with ``MachineConfig(branchable=True)``.

        ``freeze_source=True`` keeps the source paused as a reusable branch
        base: later branches start from that same state, and a frozen source no
        longer counts toward the concurrency cap. The source cannot run
        commands again; work in its branches, or stop it.
        ``keep_machine_id=True`` applies to every child, as for :meth:`branch`.
        """
        extra: dict[str, bool] = {}
        if freeze_source:
            extra["freeze_source"] = True
        if keep_machine_id:
            extra["keep_machine_id"] = True
        return [
            Machine(t)
            for t in self._t.fork_batch(
                count, names=names, name_prefix=name_prefix, ports=ports, **extra
            )
        ]

    def assign(
        self,
        lease_id: str,
        *,
        task: object = None,
        files: Optional[dict[str, bytes]] = None,
        secrets: Optional[dict[str, str]] = None,
        ports: Optional[list[PortSpec]] = None,
        ttl_secs: Optional[int] = None,
        heartbeat_secs: Optional[int] = None,
    ) -> "Episode":
        """Assign an RL episode: fork + provision a clone of this forkable golden
        under an idempotent lease, and get it back only once fully installed —
        with lifecycle control (:meth:`Episode.heartbeat`, :meth:`Episode.complete`).
        The scheduler's "give me one clean worker for this task, exactly once"
        call. **Cloud target only** (leases live in the control plane).

        Idempotent on ``lease_id``: a retried ``assign`` with the same key returns
        the SAME episode instead of forking a second one. The ``task`` payload is
        staged into the clone at ``/run/smol-task.json``, ``secrets`` at
        ``/run/smol-secrets.json``, and ``files`` at their given paths — all before
        the episode is handed back, so a returned :class:`Episode` is always fully
        provisioned. Use it as a context manager to guarantee teardown::

            with golden.assign("task-42", task={"seed": 7}) as ep:
                ep.exec(["python", "rollout.py"])   # clone auto-completed on exit

        :param lease_id: caller-chosen idempotency key.
        :param task: JSON-serializable task payload.
        :param files: ``{guest_path: bytes}`` to stage into the clone.
        :param secrets: ``{name: value}`` staged as a JSON file, never persisted.
        :param ports: optional pinned inbound port forwards.
        :param ttl_secs: lease time-to-live; the clone is reclaimed past it.
        :param heartbeat_secs: expected heartbeat cadence; reclaimed if missed.
        :returns: an :class:`Episode` handle.
        """
        clone_t, lid, owner_token = self._t.assign(
            lease_id,
            task=task,
            files=files,
            secrets=secrets,
            ports=ports,
            ttl_secs=ttl_secs,
            heartbeat_secs=heartbeat_secs,
        )
        return Episode(Machine(clone_t), lid, owner_token, self._t)

    def reward_fork(
        self,
        command: list[str],
        opts: Optional[ExecOptions] = None,
        name: Optional[str] = None,
    ) -> ExecResult:
        """Score this machine's state WITHOUT mutating it.

        Forks an ephemeral clone, runs the grader ``command`` in the clone, then
        destroys it — so grading never touches this machine. The returned
        :class:`ExecResult` is your reward signal (``.exit_code == 0`` for
        pass/fail, ``.stdout`` for a parsed score). This is the RL "reward judging
        without
        side effects" primitive (grade the end of a rollout, or run a verifier)
        as one call; the throwaway clone is always cleaned up, even if the grader
        raises. Requires this machine to be ``forkable`` (like :meth:`fork`).

        :param command: the grader/verifier argv to run in the clone.
        :param opts: exec options (env, cwd, timeout, …).
        :param name: optional clone name (default: a generated unique name).
        :returns: the grader's :class:`ExecResult`.
        """
        clone = self.fork(name or f"{self.name}-rf-{uuid.uuid4().hex[:8]}")
        try:
            return clone.exec(command, opts)
        finally:
            # Best-effort teardown — never mask the grader's result/error.
            try:
                clone.delete()
            except Exception:
                pass

    # -- context manager: auto-delete on exit (ergonomic for ephemeral use) --
    def __enter__(self) -> "Machine":
        return self

    def __exit__(self, *exc: object) -> None:
        self.delete()


class Job:
    """A detached command in a cloud machine, from :meth:`Machine.start_job`."""

    def __init__(self, transport: Any, job_id: str) -> None:
        self._t = transport
        self.id = job_id

    def info(self) -> JobInfo:
        """The job's live state. A running job's machine is asked whether it
        has finished; ``"lost"`` means the machine stopped or restarted under
        it."""
        return self._t.get_job(self.id)

    def output(self, *, stream: str = "stdout", offset: int = 0, limit: Optional[int] = None) -> JobOutput:
        """A slice of ``stream`` from ``offset``. The server returns up to 256
        KiB by default and at most 1 MiB."""
        return self._t.job_output(self.id, stream=stream, offset=offset, limit=limit)

    def read_all(self, stream: str = "stdout") -> bytes:
        """Everything written to ``stream`` so far. On a finished job, that is
        all of it."""
        chunks = []
        offset = 0
        while True:
            out = self.output(stream=stream, offset=offset, limit=1024 * 1024)
            chunks.append(out.data)
            offset = out.next_offset
            if out.eof or not out.data:
                break
        return b"".join(chunks)

    def cancel(self) -> JobInfo:
        """Stop the job with SIGTERM. It is recorded as exited with code 143."""
        return self._t.cancel_job(self.id)

    def wait(self, *, poll_s: float = 1.0, timeout_s: Optional[float] = None) -> JobInfo:
        """Poll until the job is no longer running and return its final state:
        ``"exited"`` with ``exit_code``, or ``"lost"``. Raises ``SmolError``
        ``TIMEOUT`` after ``timeout_s``; the job keeps running."""
        deadline = None if timeout_s is None else time.monotonic() + timeout_s
        while True:
            info = self.info()
            if info.state != "running":
                return info
            if deadline is not None:
                left = deadline - time.monotonic()
                if left <= 0:
                    raise SmolError("TIMEOUT", f"job {self.id} still running after {timeout_s:g}s")
                time.sleep(min(poll_s, left))
            else:
                time.sleep(poll_s)


class Episode:
    """A leased RL episode: a freshly-provisioned clone plus its lease. Created by
    :meth:`Machine.assign`. Use it as a context manager so the clone is always torn
    down when the block exits (even on error) — the RL "one clean worker per task,
    guaranteed reclaimed" pattern. Cloud target only.
    """

    def __init__(
        self,
        machine: Machine,
        lease_id: str,
        owner_token: str,
        lease_transport: "Transport",
    ) -> None:
        self._machine = machine
        self.lease_id = lease_id
        self._owner_token = owner_token
        self._lease_t = lease_transport
        self._completed = False

    @property
    def machine(self) -> Machine:
        """The episode's provisioned clone."""
        return self._machine

    def exec(self, command: list[str], opts: Optional[ExecOptions] = None) -> ExecResult:
        """Run a command in the episode's machine (shortcut for ``.machine.exec``)."""
        return self._machine.exec(command, opts)

    def heartbeat(self) -> None:
        """Keep the lease alive. Call within the ``heartbeat_secs`` cadence you
        requested, or the episode is reclaimed as ``heartbeat_lost``."""
        self._lease_t.heartbeat_lease(self.lease_id, self._owner_token)

    def complete(
        self,
        reason: str = "done",
        *,
        score: Optional[float] = None,
        result: Any = None,
    ) -> None:
        """Finish the episode with a typed termination reason (e.g. ``done``,
        ``agent_failed``, ``infra_failed``, ``cancelled``) and tear its clone down.
        Optionally record a ``score`` (the per-task reward / pass-rate) and an
        arbitrary JSON ``result`` — the "did it improve?" number, read back later
        via :meth:`status`. Idempotent — a second call is a no-op."""
        if self._completed:
            return
        self._lease_t.complete_lease(
            self.lease_id, self._owner_token, reason, score=score, result=result
        )
        self._completed = True

    def status(self) -> "dict[str, Any]":
        """Read this lease's current status and, once completed, its outcome
        (``state``, ``reason``, ``score``, ``result``) — how a trainer collects the
        per-task score after the episode ends."""
        return self._lease_t.get_lease(self.lease_id)

    def __enter__(self) -> "Episode":
        return self

    def __exit__(self, exc_type: object, *_: object) -> None:
        # Always release the episode; a clean exit is `done`, an exception is
        # `agent_failed` so a trainer can tell task failure from infra failure.
        try:
            self.complete("done" if exc_type is None else "agent_failed")
        except Exception:
            pass


class CacheDisk:
    """Cache disks: disk images many machines start from, each through its own
    copy-on-write layer, published in immutable versions (cloud target).

    .. code-block:: python

        CacheDisk.create("deps")                                  # v0: empty
        m = Machine.create(MachineConfig(image="node:22", cache_disk=CacheDiskRef("deps")), conn)
        m.exec(["sh", "-c", "cd /cache && npm install"])
        m.stop()
        m.publish_cache_disk()                                    # v1
    """

    @staticmethod
    def create(
        name: str,
        size_gb: Optional[int] = None,
        mount_path: Optional[str] = None,
        conn: Optional[ConnectOptions] = None,
    ) -> CacheDiskInfo:
        """Create a cache disk; its version 0 is an empty filesystem."""
        return create_cache_disk(name, size_gb, mount_path, conn)

    @staticmethod
    def list(conn: Optional[ConnectOptions] = None) -> list[CacheDiskInfo]:
        """Every cache disk in the account, versions newest first."""
        return list_cache_disks(conn)

    @staticmethod
    def get(id_or_name: str, conn: Optional[ConnectOptions] = None) -> CacheDiskInfo:
        """One cache disk by id or name."""
        return get_cache_disk(id_or_name, conn)

    @staticmethod
    def delete(id_or_name: str, conn: Optional[ConnectOptions] = None) -> None:
        """Delete a cache disk and all its versions; refused while a machine uses it."""
        delete_cache_disk(id_or_name, conn)


class Filesystem:
    """Filesystems: files that many cloud machines and computers can read and
    write at the same time (cloud target).

    .. code-block:: python

        Filesystem.create("project")
        m = Machine.create(
            MachineConfig(image="python:3.12", filesystems=[FilesystemMount("project", "/work")]), conn
        )

    Each machine sees what the others write a few seconds later. ``smol fs``
    opens the same files on a computer.
    """

    @staticmethod
    def create(name: str, single_writer: bool = False, conn: Optional[ConnectOptions] = None) -> None:
        """Create an empty filesystem. With ``single_writer`` one machine or
        computer writes at a time; that cannot be changed later."""
        create_filesystem(name, single_writer, conn)

    @staticmethod
    def list(conn: Optional[ConnectOptions] = None) -> list[FilesystemInfo]:
        """Every filesystem in the account."""
        return list_filesystems(conn)

    @staticmethod
    def delete(name: str, force: bool = False, conn: Optional[ConnectOptions] = None) -> None:
        """Delete a filesystem and its files. Refused while something is
        writing to it, unless ``force``."""
        delete_filesystem(name, force, conn)


class Volume:
    """Volumes: disks that outlive the machine they are attached to, used by
    one machine at a time (cloud target). To share files between machines use
    a :class:`Filesystem`.

    .. code-block:: python

        Volume.create("pgdata", size_gb=20)
        m = Machine.create(
            MachineConfig(image="postgres:17", volumes=[VolumeMount("pgdata", "/var/lib/postgresql")]), conn
        )
    """

    @staticmethod
    def create(name: str, size_gb: int, conn: Optional[ConnectOptions] = None) -> VolumeInfo:
        """Create an empty volume."""
        return create_volume(name, size_gb, conn)

    @staticmethod
    def list(conn: Optional[ConnectOptions] = None) -> list[VolumeInfo]:
        """Every volume in the account."""
        return list_volumes(conn)

    @staticmethod
    def get(volume_id: str, conn: Optional[ConnectOptions] = None) -> VolumeInfo:
        """One volume by id."""
        return get_volume(volume_id, conn)

    @staticmethod
    def delete(volume_id: str, conn: Optional[ConnectOptions] = None) -> None:
        """Delete a volume and its data. Takes the id, not the name, so a
        name used again cannot delete the wrong one."""
        delete_volume(volume_id, conn)
