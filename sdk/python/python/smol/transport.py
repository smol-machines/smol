"""Transport layer — one ``Machine`` API over local (embedded) or smol cloud.

Mirrors the Node SDK's ``transport.ts``:

* ``LocalTransport`` wraps the native extension (``smol._native``) that links the
  smolvm engine in-process — no server.
* ``CloudTransport`` is a pure-Python REST client to smol cloud ``/v1`` (Bearer
  ``smk_…``); request/response shapes match smol cloud's OpenAPI contract.

The HTTP layer uses only the stdlib (``urllib``) so the cloud path has zero
third-party dependencies.
"""

from __future__ import annotations

import atexit
import base64
import http.client
import json
import math
import os
import platform
import re
import select
import socket
import ssl
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import weakref
from concurrent.futures import ThreadPoolExecutor
from collections.abc import Mapping, Sequence
from typing import Any, Callable, Iterable, Iterator, Optional, Protocol, Union
from urllib.parse import quote

from .errors import InvalidConfigError, NotSupportedError, SmolError, wrap_native_error
from .types import (
    AgentNextAction,
    ConnectOptions,
    MachineMetrics,
    JobInfo,
    JobOutput,
    MachineSummary,
    CacheDiskInfo,
    CacheDiskRef,
    CacheDiskVersion,
    PublishedCacheDisk,
    CredentialSpec,
    EgressInterceptor,
    ExecOptions,
    ExecResult,
    ImageInfo,
    MachineConfig,
    MachineUsageReport,
    ShareLink,
    PortableCheckpointInfo,
    MachineResources,
    MachineSizes,
    PortEndpoint,
    PortSpec,
    PublishedPort,
    FilesystemInfo,
    VolumeInfo,
)

DEFAULT_CLOUD_URL = "https://api.smolmachines.com"
CLOUD_TIMEOUT_S = 30.0
# A file transfer is given time for the slowest link it should survive: a
# large file over a slow uplink must not fail at CLOUD_TIMEOUT_S while it is
# still moving. Python's socket timeout caps the whole send, not each chunk.
CLOUD_TRANSFER_FLOOR_BYTES_PER_S = 256 * 1024
# The largest file the cloud's file routes accept. The control fetches a whole
# file from the node before it answers a read, so a read waits that long.
CLOUD_MAX_FILE_BYTES = 100 * 1024 * 1024


def _transfer_timeout(nbytes: int) -> float:
    """How long moving ``nbytes`` may take: the request timeout plus the time
    ``nbytes`` needs at the floor rate."""
    return CLOUD_TIMEOUT_S + -(-nbytes // CLOUD_TRANSFER_FLOOR_BYTES_PER_S)
# Starting can include a cold image pull. Keep ordinary API calls short, but
# give this explicitly long-running operation the same bounded window already
# used by checkpoint restore.
CLOUD_START_TIMEOUT_S = 30 * 60.0
# Sent on a start or resume that `_wait_for_ready` follows: the control plane
# then checks readiness at once and answers with it, instead of leaving it to a
# periodic pass seconds later. It bounds the wait, so the poll still decides.
_WAIT_READY = "?waitReady=true"
# Grace before falling back to the guest-agent probe for a machine with no
# published port: give the `ready` flag time to flip first, so the probe stays a
# last resort and never preempts a machine that is legitimately about to become
# ready (e.g. a published port that is still coming up).
_NO_PORT_READY_PROBE_GRACE_S = 2.0
# Extra slack added on top of a command's own timeout when sizing the exec HTTP
# read timeout, covering network round-trip and server-side overhead so the
# client never aborts before the server has had a chance to finish the command.
CLOUD_EXEC_TIMEOUT_HEADROOM_S = 30.0


def _decode_exec_bytes(raw: dict[str, Any], b64_key: str, text: str) -> bytes:
    """Byte-exact exec output from a cloud response. Prefers the base64 field
    (binary-safe, untruncated); falls back to the UTF-8 bytes of the lossy text
    when a control predates it or the field is malformed."""
    b64 = raw.get(b64_key)
    # An empty base64 field alongside non-empty text means the b64 family was
    # dropped (`?output=text`), not that the output was empty — use the text.
    if isinstance(b64, str) and (b64 or not text):
        try:
            return base64.b64decode(b64, validate=True)
        except Exception:  # noqa: BLE001 - any decode failure → fall back to text
            pass
    return text.encode("utf-8", "replace")


def _usage_report_from(r: dict[str, Any], machine_id: str) -> MachineUsageReport:
    """Shape a MachineUsageResponse body into the SDK dataclass."""
    return MachineUsageReport(
        machine_id=str(r.get("machineId", machine_id)),
        from_ts=str(r.get("from", "")),
        to_ts=str(r.get("to", "")),
        usage=dict(r.get("usage") or {}),
        cost=dict(r.get("cost") or {}),
    )


def _next_actions_from(calls: list[dict[str, Any]]) -> list[AgentNextAction]:
    return [AgentNextAction(c["action"], c["method"], c["path"], c.get("turn")) for c in calls]


def _checkpoint_from(r: dict[str, Any]) -> PortableCheckpointInfo:
    return PortableCheckpointInfo(
        id=str(r.get("id", "")),
        machine_id=str(r.get("machineId", "")),
        status=str(r.get("status", "")),
        size_bytes=int(r.get("sizeBytes", 0)),
        reused_bytes=(
            int(r["reusedBytes"]) if r.get("reusedBytes") is not None else None
        ),
        arch=str(r.get("arch", "")),
        created_at=str(r.get("createdAt", "")),
        download_url=str(r.get("downloadUrl", "")),
    )


class Transport(Protocol):
    @property
    def name(self) -> str: ...
    @property
    def machine_id(self) -> str: ...
    def state(self) -> str: ...
    def ready(self) -> bool: ...
    def ready_at(self) -> Optional[str]: ...
    def wait_until_ready(self, timeout_s: float = 120.0, interval_s: float = 1.0) -> None: ...
    def endpoint(self, port: int, path: Optional[str] = None) -> PortEndpoint: ...
    def request(
        self,
        port: int,
        path: Optional[str] = None,
        method: str = "GET",
        data: Optional[bytes] = None,
        timeout_s: float = CLOUD_TIMEOUT_S,
    ) -> bytes: ...
    def url(self) -> Optional[str]: ...
    def exec(self, command: list[str], opts: Optional[ExecOptions] = None) -> ExecResult: ...
    def run(self, image: str, command: list[str], opts: Optional[ExecOptions] = None) -> ExecResult: ...
    def exec_stream(self, command: list[str], opts: Optional[ExecOptions] = None): ...
    def read_file(self, path: str) -> bytes: ...
    def write_file(self, path: str, data: bytes, mode: Optional[int] = None) -> None: ...
    def pull_image(self, image: str) -> ImageInfo: ...
    def list_images(self) -> list[ImageInfo]: ...
    def stop(self, drain_secs: Optional[float] = None, timeout_secs: Optional[float] = None) -> None: ...
    def ports(self) -> "list[PublishedPort]": ...
    def set_ports(self, ports: "list[PublishedPort]") -> None: ...
    def set_network_policy(self, policy: "NetworkPolicy") -> None: ...
    def set_env(self, env: "dict[str, str]") -> None: ...
    def set_labels(self, labels: "dict[str, Optional[str]]") -> None: ...
    def metrics(self) -> MachineMetrics: ...
    def set_credentials(self, credentials: "list[CredentialSpec]") -> None: ...
    def update_credential_values(self, values: "dict[str, str]") -> None: ...
    def pack(self, output: str) -> str: ...
    def pause(self) -> None: ...
    def resume(self, wait_until_ready: bool = True, interceptor: Optional[EgressInterceptor] = None) -> None: ...
    def sync(self) -> None: ...
    def start(self, interceptor: Optional[EgressInterceptor] = None, wait_until_ready: bool = True) -> None: ...
    def delete(self, drain_secs: Optional[float] = None) -> None: ...
    def delete_with_usage(self) -> MachineUsageReport: ...
    def usage(self) -> MachineUsageReport: ...
    def share(self) -> ShareLink: ...
    def port_links(self) -> "dict[int, str]": ...
    def revoke_port_links(self) -> None: ...
    def unshare(self) -> None: ...
    def publish_cache_disk(self) -> PublishedCacheDisk: ...
    def checkpoint(
        self, output: Optional[str] = None, *, store: Optional[str] = None
    ) -> PortableCheckpointInfo: ...
    def checkpoints(self) -> "list[PortableCheckpointInfo]": ...
    def resize(
        self,
        *,
        cpus: Optional[int] = None,
        memory_mb: Optional[int] = None,
        storage_gb: Optional[int] = None,
        overlay_gb: Optional[int] = None,
    ) -> MachineResources: ...
    def fork(
        self,
        name: str,
        ports: Optional[list[PortSpec]] = None,
        *,
        checkpointable: bool = False,
        freeze_source: bool = False,
        keep_machine_id: bool = False,
    ) -> "Transport": ...

    def fork_batch(
        self,
        count: Optional[int] = None,
        *,
        names: Optional[list[str]] = None,
        name_prefix: Optional[str] = None,
        ports: Optional[list[PortSpec]] = None,
        freeze_source: bool = False,
        keep_machine_id: bool = False,
    ) -> "list[Transport]": ...

    def assign(
        self,
        lease_id: str,
        *,
        task: Any = None,
        files: Optional[dict[str, bytes]] = None,
        secrets: Optional[dict[str, str]] = None,
        ports: Optional[list[PortSpec]] = None,
        ttl_secs: Optional[int] = None,
        heartbeat_secs: Optional[int] = None,
    ) -> "tuple[Transport, str, str]": ...

    def heartbeat_lease(self, lease_id: str, owner_token: str) -> None: ...

    def complete_lease(
        self,
        lease_id: str,
        owner_token: str,
        reason: str,
        score: Optional[float] = None,
        result: Any = None,
    ) -> None: ...

    def get_lease(self, lease_id: str) -> "dict[str, Any]": ...


def _encode_path(p: str) -> str:
    """Percent-encode each segment but keep ``/`` (smol cloud files route is a
    wildcard ``/files/<path>``); escapes spaces / ? / # / % in filenames."""
    return "/".join(quote(seg, safe="") for seg in p.split("/"))


# ---------------------------------------------------------------------------
# Local (embedded engine via the native extension)
# ---------------------------------------------------------------------------
def _bundled_paths() -> "tuple[Optional[str], str, Optional[str]]":
    """(boot helper, lib dir, agent rootfs tarball) bundled in this wheel; a helper or
    tarball that is not shipped reads as None."""
    pkg = os.path.dirname(os.path.realpath(__file__))
    helper = os.path.join(pkg, "smol-vmm.exe" if os.name == "nt" else "smol-vmm")
    # Shipped zstd-compressed; an older or locally built wheel has the plain tar.
    rootfs_tar = os.path.join(pkg, "agent-rootfs.tar.zst")
    if not os.path.exists(rootfs_tar):
        rootfs_tar = os.path.join(pkg, "agent-rootfs.tar")
    return (
        helper if os.path.exists(helper) else None,
        pkg,
        rootfs_tar if os.path.exists(rootfs_tar) and "SMOLVM_AGENT_ROOTFS" not in os.environ else None,
    )


def _wire_bundled_native(native: Any) -> None:
    """Point the embedded engine at the boot helper + libs bundled in this wheel.

    Mirrors the Node SDK's ``assets.ts``. On macOS the hypervisor entitlement
    lives on ``smol-vmm`` (spawned as a subprocess), so the engine must launch the
    bundled, signed helper rather than call the hypervisor from the unentitled
    python process. No-op (cloud still works) if the helper isn't present.

    The paths are handed to the engine in-process, never exported into
    ``os.environ``: every subprocess this program starts would inherit them, and a
    ``smolvm`` CLI run from Python then booted its machines with this wheel's
    helper, which exits as soon as its parent does — the machine died within
    seconds. An engine too old to take them in-process gets the environment
    variables as before. An explicitly set variable always wins, so
    ``SMOLVM_BOOT_BINARY=…`` stays an override.
    """
    helper, pkg, rootfs_tar = _bundled_paths()
    boot = os.environ.get("SMOLVM_BOOT_BINARY") or helper
    lib_dir = os.environ.get("SMOLVM_LIB_DIR") or pkg
    tar = os.environ.get("SMOLVM_AGENT_ROOTFS_TAR") or rootfs_tar
    if hasattr(native, "configure_bundle"):
        native.configure_bundle(boot_binary=boot, lib_dir=lib_dir, agent_rootfs_tar=tar)
        return
    if boot:
        os.environ.setdefault("SMOLVM_BOOT_BINARY", boot)
    os.environ.setdefault("SMOLVM_LIB_DIR", lib_dir)
    if tar:
        os.environ.setdefault("SMOLVM_AGENT_ROOTFS_TAR", tar)


def _wire_default_hardening() -> None:
    """Confine the spawned VMM by default on Linux.

    ``smol-vmm _boot-vm`` reads SMOLVM_SECCOMP / SMOLVM_LANDLOCK and treats
    unset as OFF, which ``smolvm serve`` compensates for by defaulting both to
    "enforce". An embedding app got neither, so the SDK — whose whole purpose is
    running untrusted code — was the least confined way to boot a VM. Default
    them on here; an explicitly-set value always wins, so ``SMOLVM_SECCOMP=off``
    remains the escape hatch for a workload the allowlist does not cover. Linux
    only: seccomp filtering is x86_64-Linux and Landlock is Linux, so setting
    them elsewhere would only mislead.
    """
    if not sys.platform.startswith("linux"):
        return
    os.environ.setdefault("SMOLVM_SECCOMP", "enforce")
    os.environ.setdefault("SMOLVM_LANDLOCK", "enforce")


_native_wired = False
_native_wire_lock = threading.Lock()


def _load_native() -> Any:
    """Load the native engine and register bundled assets on first local use.

    Bundle paths stay in-process so child processes do not inherit them.
    Explicit hardening overrides still use the environment."""
    global _native_wired
    try:
        from . import _native  # type: ignore[attr-defined]
    except ImportError as e:  # native ext not built/installed for this platform
        raise NotSupportedError(
            "the local engine native extension is not available — build it with "
            "`maturin develop` (or install a prebuilt wheel), or use the cloud "
            "target via Machine.create(..., ConnectOptions(target='cloud'))."
        ) from e
    with _native_wire_lock:
        if not _native_wired:
            _wire_bundled_native(_native)
            _wire_default_hardening()
            _native_wired = True
    return _native


# Hosts with a prebuilt local engine: (sys.platform, machine) pairs.
_SUPPORTED_LOCAL = {("win32", "amd64"), ("win32", "x86_64"), ("darwin", "arm64"), ("linux", "x86_64"), ("linux", "aarch64")}
# Oldest glibc the Linux prebuilt engine runs on.
_MIN_GLIBC = (2, 28)


def local_availability() -> "tuple[bool, Optional[str], Optional[str]]":
    """Whether this host can run local machines, answered without booting one.

    Returns ``(available, code, reason)``. A framework choosing a sandbox ("a
    local microVM if possible, otherwise something else") would otherwise learn
    the answer only from a failed start. This runs the checks a start would fail
    on and reports the same error ``code``, in order:

    1. a prebuilt engine exists for this OS/architecture (and, on Linux, a new
       enough glibc) — ``UNSUPPORTED_PLATFORM``;
    2. the native engine loads — ``RUNTIME_NOT_INSTALLED``;
    3. the engine's own host checks pass — ``KVM_UNAVAILABLE`` (Linux, no
       usable ``/dev/kvm``) or ``HYPERVISOR_UNAVAILABLE``.

    Never raises. The cloud target has no host requirements.
    """
    machine = platform.machine().lower()
    if (sys.platform, machine) not in _SUPPORTED_LOCAL:
        return (
            False,
            "UNSUPPORTED_PLATFORM",
            f"no prebuilt local engine for {sys.platform}/{machine} (supported: macOS "
            "Apple Silicon, Windows x64, Linux x86_64/aarch64 with glibc); the cloud target works "
            "on any platform",
        )
    if sys.platform.startswith("linux"):
        libc, version = platform.libc_ver()
        if libc != "glibc":
            return (
                False,
                "UNSUPPORTED_PLATFORM",
                "the local engine needs glibc; this Linux uses another libc (e.g. musl/Alpine)",
            )
        try:
            have = tuple(int(part) for part in version.split(".")[:2])
        except ValueError:
            have = _MIN_GLIBC
        if have < _MIN_GLIBC:
            return (
                False,
                "UNSUPPORTED_PLATFORM",
                f"the local engine needs glibc >= {'.'.join(map(str, _MIN_GLIBC))}; "
                f"this host has {version}",
            )
    try:
        native = _load_native()
    except NotSupportedError as e:
        return (False, "RUNTIME_NOT_INSTALLED", str(e))
    try:
        available, code, reason = native.Machine.check_host()
    except Exception as e:  # noqa: BLE001 - never raise
        return (False, "RUNTIME_NOT_INSTALLED", f"the local engine could not check this host: {e}")
    if available:
        return (True, None, None)
    return (False, code or "HYPERVISOR_UNAVAILABLE", reason or "this host cannot run local machines")


def set_seed_digest_ttl(seconds: int) -> None:
    """Let new local machines start from an image already on this host without
    asking its registry, for ``seconds`` after the registry last resolved it.

    Without it every machine's first start asks, and fails if the registry
    cannot be reached. Within the window a moved tag or a revoked credential is
    not noticed. Applies to this process; 0 (the default) turns it off. Set it
    before the start that first fetches the image, which is what records it.
    """
    if isinstance(seconds, bool) or not isinstance(seconds, int) or not 0 <= seconds <= 0xFFFFFFFF:
        raise InvalidConfigError(f"the seed digest TTL must be a whole number of seconds, got {seconds!r}")
    _load_native().Machine.set_seed_digest_ttl(seconds)


def _validate_exec_options(opts: Optional[ExecOptions]) -> None:
    """Refuse options no target could honor, before anything runs."""
    if opts is None:
        return
    if opts.timeout is not None and not opts.timeout > 0:
        raise InvalidConfigError(f"an exec timeout must be greater than zero, got {opts.timeout!r}")
    if opts.user is not None and not opts.user.strip():
        raise InvalidConfigError("an exec user must not be empty")


def _native_exec_options(opts: Optional[ExecOptions]) -> Optional[dict]:
    if opts is None:
        return None
    _validate_exec_options(opts)
    out: dict[str, Any] = {}
    if opts.workdir is not None:
        out["workdir"] = opts.workdir
    if opts.timeout is not None:
        # Whole milliseconds, rounded up so a tiny timeout never becomes zero.
        out["timeout_ms"] = max(1, math.ceil(opts.timeout * 1000))
    if opts.user is not None:
        out["user"] = opts.user
    if opts.env is not None:
        out["env"] = [{"key": k, "value": v} for k, v in opts.env.items()]
    if opts.stdin is not None:
        out["stdin"] = _stdin_text(opts.stdin)
    return out


def _stdin_text(stdin: "str | bytes") -> str:
    """``ExecOptions.stdin`` as the text the agent protocol carries."""
    if isinstance(stdin, str):
        return stdin
    try:
        return stdin.decode("utf-8")
    except UnicodeDecodeError as e:
        raise InvalidConfigError("exec stdin must be UTF-8 text") from e


def _refuse_cloud_stop_options(drain_secs: Optional[float], timeout_secs: Optional[float]) -> None:
    """The cloud stop and delete take no drain or stop timeout yet; say so
    rather than ignore them."""
    if drain_secs is not None or timeout_secs is not None:
        raise NotSupportedError("drain_secs and timeout_secs are local-only")


def _ports_from_native(ports: "list[tuple[int, int, str]]") -> "list[PublishedPort]":
    return [PublishedPort(guest=g, host=h, protocol="udp" if p == "udp" else "tcp") for h, g, p in ports]


def _native_credentials(credentials: "list[CredentialSpec]") -> "list[dict[str, Any]]":
    """Credentials as the native module takes them."""
    return [
        {
            "name": c.name,
            "env_var": c.env_var,
            "hosts": list(c.hosts),
            "methods": list(c.methods) if c.methods is not None else None,
            "value": c.value,
        }
        for c in credentials
    ]


def _store_cloud_credentials(
    base_url: str, api_key: str, credentials: Optional[list[CredentialSpec]]
) -> None:
    """Store each credential that carries a value for the account, so a cloud
    machine can bind it by name. One without a value refers to a credential
    already stored. The cloud enforces hosts but not methods, so a method
    restriction is refused rather than silently dropped."""
    for credential in credentials or []:
        if credential.methods:
            raise NotSupportedError(
                f'credential "{credential.name}": methods are enforced on the local '
                "target only; omit methods for a cloud machine."
            )
    for credential in credentials or []:
        if credential.value is None:
            continue
        _cloud_fetch(
            base_url,
            api_key,
            "PUT",
            f"/v1/credentials/{quote(credential.name, safe='')}",
            json_body={
                "envVar": credential.env_var,
                "hosts": list(credential.hosts),
                "value": credential.value,
            },
        )


def _native_config(name: str, config: MachineConfig) -> dict:
    if config.cache_disk is not None:
        raise NotSupportedError(
            "cache_disk is cloud-only for now; locally, pass the base with "
            "`smolvm machine create --cache-disk`."
        )
    if config.filesystems:
        raise NotSupportedError(
            "filesystems are cloud-only; locally, open one with `smol fs mount` and "
            "pass the folder in mounts."
        )
    if config.volumes:
        raise NotSupportedError("volumes are cloud-only.")
    cfg: dict[str, Any] = {
        "name": name,
        "persistent": config.persistent,
        "forkable": config.forkable,
        "detached": config.detach,
    }
    if config.image is not None:
        cfg["image"] = config.image
    if config.labels is not None:
        cfg["labels"] = dict(config.labels)
    if config.command is not None:
        cfg["command"] = list(config.command)
    if config.env:
        cfg["env"] = dict(config.env)
    if config.workdir is not None:
        cfg["workdir"] = config.workdir
    if config.user is not None:
        cfg["user"] = config.user
    if config.mounts:
        cfg["mounts"] = [
            {
                "source": m.source,
                "target": m.target,
                "read_only": m.effective_read_only,
                "staged": m.staged,
            }
            for m in config.mounts
        ]
    if config.ports:
        cfg["ports"] = [{"host": p.host, "guest": p.guest} for p in config.ports]
    if config.credentials:
        cfg["credentials"] = _native_credentials(config.credentials)
    r = config.resources
    network = resolve_network(config)
    # A top-level `network` alone must still produce a resources block, so the
    # assignment below is keyed on the RESOLVED value rather than on `resources`
    # being present.
    if r is not None or network is not None:
        res: dict[str, Any] = {}
        if network is not None:
            res["network"] = network
        if r is not None:
            if r.cpus is not None:
                res["cpus"] = r.cpus
            if r.memory_mb is not None:
                res["memory_mib"] = r.memory_mb
            if network is not False:
                has_allow_list = r.allow_cidrs is not None or r.allow_hosts is not None
                empty_allow_list = (
                    has_allow_list and not r.allow_cidrs and not r.allow_hosts
                )
                if empty_allow_list:
                    res["allowed_cidrs"] = ["127.0.0.0/8", "::1/128"]
                    res["allowed_hosts"] = []
                else:
                    if r.allow_cidrs is not None:
                        res["allowed_cidrs"] = list(r.allow_cidrs)
                    if r.allow_hosts is not None:
                        res["allowed_hosts"] = list(r.allow_hosts)
            if r.storage_gb is not None:
                res["storage_gib"] = r.storage_gb
            if r.overlay_gb is not None:
                res["overlay_gib"] = r.overlay_gb
            if r.gpu is not None:
                res["gpu"] = r.gpu
            if r.gpu_vram_mib is not None:
                res["gpu_vram_mib"] = r.gpu_vram_mib
            if r.disk_durability is not None:
                res["disk_durability"] = r.disk_durability
            if r.cuda is not None:
                res["cuda"] = r.cuda
            if r.no_workspace is not None:
                res["no_workspace"] = r.no_workspace
        cfg["resources"] = res
    return cfg


def _image_info(d: Any) -> ImageInfo:
    # The native extension returns pyclass ImageInfo objects (attribute access);
    # the cloud transport never calls this (its image ops raise NotSupported).
    return ImageInfo(
        reference=d.reference,
        digest=d.digest,
        size=d.size,
        architecture=d.architecture,
        os=d.os,
    )


# Live local machines, stopped on interpreter exit so a script that forgets
# delete()/stop() — or exits via Ctrl-C (SIGINT raises KeyboardInterrupt, which
# on shutdown runs atexit) or an uncaught exception — doesn't leave the VM
# running until the engine's parent-death watchdog reaps it. This is best-effort
# GRACEFUL teardown (faster + cleaner); the watchdog remains the net for
# SIGKILL/crash. WeakSet so GC'd machines drop out on their own. Local only —
# cloud machines are remote and intentionally outlive this process.
_live_local: "weakref.WeakSet[LocalTransport]" = weakref.WeakSet()
_atexit_registered = False


def _stop_all_local() -> None:
    for t in list(_live_local):
        try:
            t._inner.stop()
        except Exception:  # noqa: BLE001 - best-effort teardown; never raise on exit
            pass


def _register_local(t: "LocalTransport") -> None:
    global _atexit_registered
    _live_local.add(t)
    if not _atexit_registered:
        atexit.register(_stop_all_local)
        _atexit_registered = True


class ExecStream:
    """A command's output as it arrives.

    Iterate for event dicts: ``{"kind": "stdout"|"stderr", "data": str}``,
    ``{"kind": "exit", "exit_code": int}`` (always last) or
    ``{"kind": "error", "message": str}``.

    :meth:`kill` stops the command from any thread and ends the iteration.
    Stopping early any other way — ``break``, :meth:`close`, leaving a ``with``
    block, or dropping the stream — kills it too, so an abandoned command never
    keeps running unseen. Locally the command and everything it started are
    killed in the machine; on the cloud the stream's connection is closed and
    whether the command keeps running is up to the control plane.
    """

    def __init__(self, events: Iterable[dict], kill: Callable[[], None]) -> None:
        self._events: Iterator[dict] = iter(events)
        self._kill = kill
        self._lock = threading.Lock()
        self._killed = False
        self._finished = False

    def __iter__(self) -> "ExecStream":
        return self

    def __next__(self) -> dict:
        if self._killed or self._finished:
            raise StopIteration
        try:
            event = next(self._events)
        except StopIteration:
            self._finished = True
            raise
        except Exception:
            # Killing tears the connection down under the reader; that is the
            # kill working, not a failure to report.
            if self._killed:
                raise StopIteration from None
            raise
        # A kill that raced this event wins: what the teardown produced (a
        # closed connection, an exit by signal) is not the command's output.
        if self._killed:
            raise StopIteration
        if event.get("kind") == "exit":
            self._finished = True
        return event

    def kill(self) -> None:
        """Kill the command and end the stream. Idempotent, safe from any
        thread, and a no-op once the command has exited."""
        with self._lock:
            if self._killed or self._finished:
                return
            self._killed = True
        self._kill()

    def close(self) -> None:
        """Stop reading; kills the command if it is still running."""
        self.kill()

    def __enter__(self) -> "ExecStream":
        return self

    def __exit__(self, *exc: Any) -> None:
        self.close()

    def __del__(self) -> None:
        try:
            self.close()
        except Exception:  # noqa: BLE001 - nothing to report to at teardown
            pass


class LocalTransport:
    def __init__(self, inner: Any, *, cleanup_on_exit: bool = True, interceptor: Optional[EgressInterceptor] = None) -> None:
        self._inner = inner
        self._interceptor = interceptor
        self._cleanup_on_exit = cleanup_on_exit
        if cleanup_on_exit:
            _register_local(self)

    @property
    def name(self) -> str:
        return self._inner.name

    @property
    def machine_id(self) -> str:
        # Local machines are identified by their name (there's no cloud `mach-…`).
        return self._inner.name

    def state(self) -> str:
        return str(self._inner.state())

    def ready(self) -> bool:
        if str(self._inner.state()) != "running":
            return False
        for guest_port in self._inner.guest_ports():
            host_port = self._inner.host_port(guest_port)
            if host_port is None:
                return False
            try:
                with socket.create_connection(("127.0.0.1", host_port), timeout=0.25) as probe:
                    # The host forwarder accepts before a guest listener exists.
                    # An unavailable guest immediately resets/closes the relay;
                    # a connection stable for 100ms proves it is really ready.
                    probe.settimeout(0.1)
                    try:
                        if probe.recv(1, socket.MSG_PEEK) == b"":
                            return False
                    except TimeoutError:
                        pass
            except OSError:
                return False
        return True

    def ready_at(self) -> Optional[str]:
        # No readiness timestamp for the embedded engine.
        return None

    def wait_until_ready(self, timeout_s: float = 120.0, interval_s: float = 1.0) -> None:
        deadline = time.monotonic() + timeout_s
        while time.monotonic() <= deadline:
            if self.ready():
                return
            time.sleep(interval_s)
        raise SmolError(
            "TIMEOUT", f"machine '{self.name}' did not become ready within {timeout_s:g}s"
        )

    def endpoint(self, port: int, path: Optional[str] = None) -> PortEndpoint:
        host_port = self._inner.host_port(port)
        if host_port is None:
            raise InvalidConfigError(
                f"guest port {port} is not published by local machine '{self.name}'"
            )
        suffix = f"/{(path or '').lstrip('/')}" if path else ""
        return PortEndpoint(
            http_url=f"http://127.0.0.1:{host_port}{suffix}",
            ws_url=f"ws://127.0.0.1:{host_port}{suffix}",
            headers={},
        )

    def request(
        self,
        port: int,
        path: Optional[str] = None,
        method: str = "GET",
        data: Optional[bytes] = None,
        timeout_s: float = CLOUD_TIMEOUT_S,
    ) -> bytes:
        ep = self.endpoint(port, path)
        request = urllib.request.Request(ep.http_url, data=data, method=method)
        try:
            with urllib.request.urlopen(request, timeout=timeout_s) as response:
                return response.read()
        except (urllib.error.URLError, OSError) as error:
            raise SmolError("NETWORK_ERROR", str(error)) from error

    def url(self) -> Optional[str]:
        # Local machines have no public ingress URL — that's a cloud feature.
        return None

    def exec(
        self, command: list[str], opts: Optional[ExecOptions] = None, cancel: Any = None
    ) -> ExecResult:
        """Run a command and wait. ``cancel`` (from :meth:`canceller`) lets
        another thread kill it."""
        options = _native_exec_options(opts)
        if opts is not None and opts.background:
            return self._exec_background(command, options, cancel)
        try:
            if cancel is None:
                r = self._inner.exec(command, options)
            else:
                r = self._inner.exec(command, options, cancel)
        except Exception as e:  # noqa: BLE001 - re-typed below
            raise wrap_native_error(e) from e
        return ExecResult(
            exit_code=r.exit_code,
            stdout=r.stdout,
            stderr=r.stderr,
            stdout_bytes=r.stdout.encode("utf-8", "replace"),
            stderr_bytes=r.stderr.encode("utf-8", "replace"),
        )

    def _exec_background(self, command: list[str], options: Optional[dict], cancel: Any) -> ExecResult:
        """Start a command and return at once, as the cloud does: its pid in
        ``pid`` and as ``pid=<n>`` on stdout."""
        if cancel is not None:
            raise InvalidConfigError("a background command cannot be cancelled; kill its pid instead")
        try:
            pid = self._inner.exec_background(command, options)
        except Exception as e:  # noqa: BLE001 - re-typed below
            raise wrap_native_error(e) from e
        stdout = f"pid={pid}\n"
        return ExecResult(exit_code=0, stdout=stdout, stderr="", stdout_bytes=stdout.encode(), pid=pid)

    def canceller(self) -> Any:
        """A token that kills an :meth:`exec` from another thread."""
        return _load_native().ExecCanceller()

    def run(self, image: str, command: list[str], opts: Optional[ExecOptions] = None) -> ExecResult:
        if opts is not None and opts.user is not None:
            raise NotSupportedError(
                "a per-command user is not supported by run(image, ...); create a "
                "machine from the image and exec as the user instead"
            )
        options = _native_exec_options(opts)
        try:
            r = self._inner.run(image, command, options)
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e
        return ExecResult(
            exit_code=r.exit_code,
            stdout=r.stdout,
            stderr=r.stderr,
            stdout_bytes=r.stdout.encode("utf-8", "replace"),
            stderr_bytes=r.stderr.encode("utf-8", "replace"),
        )

    def exec_stream(self, command: list[str], opts: Optional[ExecOptions] = None) -> ExecStream:
        options = _native_exec_options(opts)
        try:
            stream = self._inner.exec_stream(command, options)
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e
        # The native stream is a live iterator of event dicts.
        return ExecStream(stream, stream.kill)

    def read_file(self, path: str) -> bytes:
        try:
            return bytes(self._inner.read_file(path))
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e

    def write_file(self, path: str, data: bytes, mode: Optional[int] = None) -> None:
        try:
            self._inner.write_file(path, data, mode)
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e

    def pull_image(self, image: str) -> ImageInfo:
        try:
            return _image_info(self._inner.pull_image(image))
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e

    def list_images(self) -> list[ImageInfo]:
        try:
            return [_image_info(i) for i in self._inner.list_images()]
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e

    def sync(self) -> None:
        try:
            self._inner.sync()
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e

    def stop(self, drain_secs: Optional[float] = None, timeout_secs: Optional[float] = None) -> None:
        _live_local.discard(self)
        try:
            self._inner.stop(drain_secs, timeout_secs)
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e

    def ports(self) -> "list[PublishedPort]":
        try:
            return _ports_from_native(self._inner.published_ports())
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e

    def publish_atomic(self, guest: int) -> PublishedPort:
        try:
            host = self._inner.publish_atomic(guest)
        except AttributeError:
            raise NotSupportedError("reinstall a smolmachines wheel with atomic local port publication") from None
        except Exception as error:
            raise wrap_native_error(error) from error
        return PublishedPort(guest=guest, host=host, protocol="tcp")

    def set_ports(self, ports: "list[PublishedPort]") -> None:
        for p in ports:
            if p.host is None:
                raise InvalidConfigError(f"port {p.guest} has no host port")
        try:
            self._inner.set_ports([(p.host, p.guest, p.protocol) for p in ports])
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e

    def set_network_policy(self, policy: "NetworkPolicy") -> None:
        network, cidrs, hosts = egress_policy(policy)
        try:
            self._inner.set_egress_policy(network, cidrs, hosts)
        except AttributeError:
            raise NotSupportedError("reinstall a smolmachines wheel with set_network_policy") from None
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e

    def set_credentials(self, credentials: "list[CredentialSpec]") -> None:
        try:
            self._inner.set_credentials(_native_credentials(credentials))
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e

    def update_credential_values(self, values: "dict[str, str]") -> None:
        try:
            self._inner.update_credential_values(dict(values))
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e

    def pack(self, output: str) -> str:
        try:
            return self._inner.pack(os.path.abspath(output))
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e

    def pause(self) -> None:
        try:
            self._inner.pause()
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e
        _live_local.discard(self)

    def resume(self, wait_until_ready: bool = True, interceptor: Optional[EgressInterceptor] = None) -> None:
        try:
            # The binding is never saved with a pause, so the handle gives its
            # own again unless the caller brings a fresh one (a rotated token).
            binding = interceptor or self._interceptor
            if binding is None:
                self._inner.resume()
            else:
                self._inner.resume(binding.address, binding.token)
            if interceptor is not None:
                self._interceptor = interceptor
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e
        if self._cleanup_on_exit:
            _live_local.add(self)
        if wait_until_ready:
            self.wait_until_ready()

    def start(self, interceptor: Optional[EgressInterceptor] = None, wait_until_ready: bool = True) -> None:
        try:
            binding = interceptor or self._interceptor
            if binding is None:
                self._inner.start()
            else:
                self._inner.start(binding.address, binding.token)
            if interceptor is not None:
                self._interceptor = interceptor
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e
        if self._cleanup_on_exit:
            _live_local.add(self)
        if wait_until_ready:
            self.wait_until_ready()

    def delete(self, drain_secs: Optional[float] = None) -> None:
        _live_local.discard(self)
        try:
            self._inner.delete(drain_secs)
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e

    def delete_with_usage(self) -> MachineUsageReport:
        raise NotSupportedError(
            "delete(include_usage=True) is a cloud-only metering feature; the local target has no billing."
        )

    def usage(self) -> MachineUsageReport:
        raise NotSupportedError(
            "usage() is a cloud-only metering feature; the local target has no billing."
        )

    def share(self) -> ShareLink:
        raise NotSupportedError(
            "share() is cloud-only; a local machine has no published app URL to hand out."
        )

    def port_links(self) -> "dict[int, str]":
        raise NotSupportedError(
            "port_links() is cloud-only; a local machine's ports are on this host (see endpoint())."
        )

    def revoke_port_links(self) -> None:
        raise NotSupportedError("revoke_port_links() is cloud-only; a local machine has no port links.")

    def set_env(self, env: "dict[str, str]") -> None:
        raise NotSupportedError(
            "set_env() is cloud-only for now; for a local machine use "
            "`smol machine update --name <name> -e KEY=VALUE`."
        )

    def set_labels(self, labels: "dict[str, Optional[str]]") -> None:
        raise NotSupportedError("set_labels() is cloud-only for now.")

    def metrics(self) -> MachineMetrics:
        raise NotSupportedError("metrics() is cloud-only for now.")

    def unshare(self) -> None:
        raise NotSupportedError(
            "unshare() is cloud-only; a local machine has no share link to revoke."
        )

    def publish_cache_disk(self) -> PublishedCacheDisk:
        raise NotSupportedError(
            "publish_cache_disk() is cloud-only; a local machine has no cache disk."
        )

    def checkpoint(
        self, output: Optional[str] = None, *, store: Optional[str] = None
    ) -> PortableCheckpointInfo:
        if not output:
            raise InvalidConfigError(
                "local checkpoint capture requires an output .smolcheckpoint path."
            )
        path = os.path.abspath(os.fspath(output))
        try:
            store_path = os.path.abspath(os.fspath(store)) if store else None
            result = self._inner.checkpoint(path, store_path)
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e
        return PortableCheckpointInfo(
            id=path,
            machine_id=self.name,
            status="available",
            size_bytes=int(result.size_bytes),
            reused_bytes=int(result.reused_bytes),
            arch=platform.machine(),
            created_at=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            download_url="",
            path=path,
            source_pause_ms=float(result.source_pause_ms),
            elapsed_ms=float(result.elapsed_ms),
        )

    def checkpoints(self) -> "list[PortableCheckpointInfo]":
        raise NotSupportedError(
            "durable portable checkpoint listing is currently available on the cloud target."
        )

    def resize(
        self,
        *,
        cpus: Optional[int] = None,
        memory_mb: Optional[int] = None,
        storage_gb: Optional[int] = None,
        overlay_gb: Optional[int] = None,
    ) -> MachineResources:
        try:
            cpus_now, mem, storage, overlay = self._inner.resize(
                cpus, memory_mb, storage_gb, overlay_gb
            )
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e
        return MachineResources(
            cpus=cpus_now, memory_mb=mem, storage_gb=storage, overlay_gb=overlay
        )

    def fork(
        self,
        name: str,
        ports: Optional[list[PortSpec]] = None,
        *,
        checkpointable: bool = False,
        freeze_source: bool = False,
        keep_machine_id: bool = False,
    ) -> "Transport":
        # Local live-RAM CoW clone via the embedded engine. The golden must have
        # been started forkable (MachineConfig(forkable=True)).
        pinned = [(p.host, p.guest) for p in (ports or [])]
        try:
            clone_inner = self._inner.fork(
                name, pinned, checkpointable, freeze_source, keep_machine_id
            )
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e
        # LocalTransport.__init__ registers the clone for atexit cleanup.
        clone = LocalTransport(clone_inner)
        try:
            clone.wait_until_ready()
        except BaseException:
            try:
                clone.delete()
            except Exception:  # noqa: BLE001 - preserve the readiness failure
                pass
            raise
        return clone

    def fork_batch(
        self,
        count: Optional[int] = None,
        *,
        names: Optional[list[str]] = None,
        name_prefix: Optional[str] = None,
        ports: Optional[list[PortSpec]] = None,
        freeze_source: bool = False,
        keep_machine_id: bool = False,
    ) -> "list[Transport]":
        # The embedded engine freezes once, prepares the whole group from that
        # retained snapshot, and boots clones in bounded parallel waves. It is
        # transactional before returning; readiness below preserves that same
        # all-or-nothing behavior for agent/service probes.
        resolved = _resolve_batch_names(count, names, name_prefix, "branch")
        pinned = [(p.host, p.guest) for p in (ports or [])]
        forks: list[LocalTransport] = []
        try:
            try:
                inners = self._inner.fork_batch(
                    resolved,
                    pinned,
                    min(8, len(resolved)),
                    freeze_source,
                    keep_machine_id,
                )
            except Exception as e:  # noqa: BLE001 - normalize native engine errors
                raise wrap_native_error(e) from e
            forks = [LocalTransport(inner) for inner in inners]
            for fork in forks:
                fork.wait_until_ready()
        except BaseException:
            for f in forks:
                try:
                    f.delete()
                except Exception:
                    pass
            raise
        return list(forks)

    def assign(
        self,
        lease_id: str,
        *,
        task: Any = None,
        files: Optional[dict[str, bytes]] = None,
        secrets: Optional[dict[str, str]] = None,
        ports: Optional[list[PortSpec]] = None,
        ttl_secs: Optional[int] = None,
        heartbeat_secs: Optional[int] = None,
    ) -> "tuple[Transport, str, str]":
        raise NotSupportedError(
            "assign() is a cloud feature: episode leases (idempotent assignment, "
            "heartbeat, TTL reclaim) live in the control plane. On the local target "
            "use fork()/fork_batch() directly."
        )

    def heartbeat_lease(self, lease_id: str, owner_token: str) -> None:
        raise NotSupportedError("heartbeat_lease() is a cloud-only lease feature.")

    def complete_lease(
        self,
        lease_id: str,
        owner_token: str,
        reason: str,
        score: Optional[float] = None,
        result: Any = None,
    ) -> None:
        raise NotSupportedError("complete_lease() is a cloud-only lease feature.")

    def get_lease(self, lease_id: str) -> "dict[str, Any]":
        raise NotSupportedError("get_lease() is a cloud-only lease feature.")


# ---------------------------------------------------------------------------
# Cloud (smolfleet /v1)
# ---------------------------------------------------------------------------
class CloudTransport:
    def __init__(self, base_url: str, api_key: str, machine_id: str, name: str) -> None:
        self._base = base_url
        self._key = api_key
        self._id = machine_id
        self._name = name
        # Users this control plane has been shown to apply (see _ensure_user).
        self._verified_users: set[str] = set()
        self._users_lock = threading.Lock()

    def _command_body(self, command: list[str], opts: Optional[ExecOptions]) -> dict:
        _validate_exec_options(opts)
        body: dict[str, Any] = {
            "command": command,  # CommandSpec: argv array
            "env": (opts.env if opts else None) or {},
            "cwd": opts.workdir if opts else None,
            # Whole seconds, rounded up: rounding down would turn a sub-second
            # timeout into zero and cut every other one short.
            "timeoutSeconds": math.ceil(opts.timeout) if opts and opts.timeout is not None else None,
        }
        if opts is not None and opts.user is not None:
            body["user"] = opts.user
        if opts is not None and opts.background:
            body["background"] = True
        if opts is not None and opts.stdin is not None:
            body["stdin"] = _stdin_text(opts.stdin)
        return body

    def _ensure_user(self, user: str) -> None:
        """Check, once per user, that this control plane applies a per-command
        user before running anything as one.

        A control plane that predates the field ignores it and runs the command
        as the image's default account — the dangerous direction for a sandbox
        to fail in. The ones that support it echo the user back, so a harmless
        ``true`` proves it before the real command runs; a stream has no
        response body to carry the echo, so this is its only check."""
        with self._users_lock:
            if user in self._verified_users:
                return
        probe = {"command": ["true"], "env": {}, "cwd": None, "timeoutSeconds": 30, "user": user}
        r = _cloud_fetch(self._base, self._key, "POST", f"/v1/machines/{self._id}/exec", json_body=probe)
        _check_user_echo(r, user)
        with self._users_lock:
            self._verified_users.add(user)

    @property
    def name(self) -> str:
        return self._name

    @property
    def machine_id(self) -> str:
        return self._id

    def state(self) -> str:
        m = _cloud_fetch(self._base, self._key, "GET", f"/v1/machines/{self._id}")
        return str((m or {}).get("state", "unknown"))

    def ready(self) -> bool:
        m = _cloud_fetch(self._base, self._key, "GET", f"/v1/machines/{self._id}")
        return bool((m or {}).get("ready") is True)

    def ready_at(self) -> Optional[str]:
        m = _cloud_fetch(self._base, self._key, "GET", f"/v1/machines/{self._id}")
        return (m or {}).get("readyAt")

    def wait_until_ready(self, timeout_s: float = 120.0, interval_s: float = 1.0) -> None:
        _wait_for_ready(self._base, self._key, self._id, timeout_s, interval_s)

    def endpoint(self, port: int, path: Optional[str] = None) -> PortEndpoint:
        # Reach a PUBLISHED guest port through the control plane's authenticated
        # connect bridge — no tunnel, no public exposure. The server maps the
        # guest port to its node host-port (404 if the port isn't published, 503
        # if the machine isn't started) and forwards WebSocket upgrades or HTTP.
        rel = f"/v1/machines/{self._id}/connect/{port}"
        # Only append a sub-path when there's a non-empty segment: a bare "/"
        # (or "") must stay `connect/<port>` (no trailing slash), which the
        # control routes; `connect/<port>/` matches no route and 404s.
        sub = path.lstrip("/") if path else ""
        if sub:
            rel = f"{rel}/{sub}"
        ws_base = self._base
        if ws_base.startswith("http"):
            ws_base = "ws" + ws_base[len("http"):]
        return PortEndpoint(
            http_url=f"{self._base}{rel}",
            ws_url=f"{ws_base}{rel}",
            headers={"authorization": f"Bearer {self._key}"},
        )

    def request(
        self,
        port: int,
        path: Optional[str] = None,
        method: str = "GET",
        data: Optional[bytes] = None,
        timeout_s: float = CLOUD_TIMEOUT_S,
    ) -> bytes:
        """Convenience: an authenticated HTTP request to a published guest port
        via the connect bridge. Returns the raw response body bytes."""
        ep = self.endpoint(port, path)
        rel = ep.http_url[len(self._base):]
        return _cloud_fetch(
            self._base, self._key, method, rel, raw_body=data, accept="bytes", timeout=timeout_s
        )

    def url(self) -> Optional[str]:
        # Public ingress URL for the first published port; None until the machine
        # is started with an allocated host port (and the control plane advertises
        # a public base URL).
        m = _cloud_fetch(self._base, self._key, "GET", f"/v1/machines/{self._id}")
        return (m or {}).get("url")

    def exec(self, command: list[str], opts: Optional[ExecOptions] = None) -> ExecResult:
        body = self._command_body(command, opts)
        user = opts.user if opts else None
        # A resumable exec where the control plane has them: a dropped
        # connection or a control restart while the command runs costs a
        # retry, never output.
        if not (opts and opts.background):
            resumed = self._exec_resumable(body)
            if resumed is not None:
                return resumed
        if user is not None:
            self._ensure_user(user)
        # The command may legitimately run far longer than the default cloud
        # timeout, so size the HTTP read timeout off the request's own timeout
        # (plus headroom) — never below the default. The server-sent
        # timeoutSeconds above is left untouched.
        http_timeout = CLOUD_TIMEOUT_S
        if opts and opts.timeout is not None:
            http_timeout = max(CLOUD_TIMEOUT_S, opts.timeout + CLOUD_EXEC_TIMEOUT_HEADROOM_S)
        # `?output=` trims the response to one output family (see
        # ExecOptions.output); older control planes ignore it and send both.
        output_query = f"?output={opts.output}" if opts and opts.output else ""
        r = _cloud_fetch(
            self._base,
            self._key,
            "POST",
            f"/v1/machines/{self._id}/exec{output_query}",
            json_body=body,
            timeout=http_timeout,
        )
        if user is not None:
            _check_user_echo(r, user)
        r = r or {}
        stdout = str(r.get("stdout", ""))
        stderr = str(r.get("stderr", ""))
        # A detached command reports its pid as `pid=<n>` on stdout.
        pid_match = re.search(r"^pid=(\d+)", stdout, re.M) if opts and opts.background else None
        return ExecResult(
            pid=int(pid_match.group(1)) if pid_match else None,
            exit_code=int(r.get("exitCode", 0)),
            stdout=stdout,
            stderr=stderr,
            # The cloud caps the text fields at 1 MiB and flags the cut
            # (camelCase per smolfleet's MachineExecResponse).
            stdout_truncated=bool(r.get("stdoutTruncated", False)),
            stderr_truncated=bool(r.get("stderrTruncated", False)),
            # Byte-exact, untruncated output from the base64 fields when present.
            stdout_bytes=_decode_exec_bytes(r, "stdoutB64", stdout),
            stderr_bytes=_decode_exec_bytes(r, "stderrB64", stderr),
        )

    def _exec_resumable(self, body: dict) -> Optional[ExecResult]:
        run = _ResumableExec(self._base, self._key, self._id, body)
        if not run.start():
            return None
        out: list[bytes] = []
        err: list[bytes] = []
        lost = 0
        for piece in run.pieces():
            if piece[0] == "stdout":
                out.append(piece[1])
            elif piece[0] == "stderr":
                err.append(piece[1])
            elif piece[0] == "lost":
                lost += piece[2] - piece[1]
            else:
                _, exit_code, error = piece
                if exit_code is None:
                    raise SmolError(
                        "MACHINE_INTERRUPTED",
                        f"the command ended without an exit code: {error or 'no reason given'}",
                    )
                if lost:
                    raise SmolError(
                        "SMOLVM_ERROR",
                        f"the command exited {exit_code}, but {lost} bytes of its output were "
                        "dropped by the machine's node before this client read them",
                    )
                stdout_bytes = b"".join(out)
                stderr_bytes = b"".join(err)
                return ExecResult(
                    exit_code=int(exit_code),
                    stdout=stdout_bytes.decode("utf-8", "replace"),
                    stderr=stderr_bytes.decode("utf-8", "replace"),
                    stdout_truncated=False,
                    stderr_truncated=False,
                    stdout_bytes=stdout_bytes,
                    stderr_bytes=stderr_bytes,
                )
        raise SmolError("SMOLVM_ERROR", "the exec ended without its exit status")

    def run(self, image: str, command: list[str], opts: Optional[ExecOptions] = None) -> ExecResult:
        raise NotSupportedError(
            "run(image, …) is not available on the cloud target; create a machine "
            "from an image via Machine.create(MachineConfig(image=...), "
            "ConnectOptions(target='cloud')) and use exec()."
        )

    def exec_stream(self, command: list[str], opts: Optional[ExecOptions] = None) -> ExecStream:
        body = self._command_body(command, opts)
        # A resumable exec where the control plane has them: a dropped
        # connection or a control restart mid-command resumes from the last
        # byte received. Killing the stream kills the command.
        if not (opts and opts.background):
            run = _ResumableExec(self._base, self._key, self._id, body)
            if run.start():

                def kill() -> None:
                    run.cancelled.set()
                    run.forget()

                return ExecStream(self._resumable_events(run), kill)
        if opts is not None and opts.user is not None:
            self._ensure_user(opts.user)
        headers = {
            "authorization": f"Bearer {self._key}",
            "content-type": "application/json",
            "accept": "text/event-stream",
        }
        req = urllib.request.Request(
            f"{self._base}/v1/machines/{self._id}/exec/stream",
            data=json.dumps(body).encode(),
            headers=headers,
            method="POST",
        )
        resp = _cloud_open(req, CLOUD_TIMEOUT_S, "cloud POST exec/stream")

        # The timeout above bounds the connect and the wait for headers. The body
        # lasts as long as the command, which may run — and stay quiet — far
        # longer, so reads must not inherit it.
        sock = _response_socket(resp)
        if sock is not None:
            sock.settimeout(None)

        def kill() -> None:
            # Shutting the socket down wakes a reader blocked in recv on another
            # thread; closing alone would not.
            try:
                if sock is not None:
                    sock.shutdown(socket.SHUT_RDWR)
                else:
                    resp.close()
            except OSError:
                pass

        return ExecStream(self._sse_events(resp), kill)

    @staticmethod
    def _resumable_events(run: "_ResumableExec") -> Iterator[dict]:
        """Event dicts from a resumable exec, decoded without breaking a
        character split across two pieces."""
        import codecs

        decoders = {
            "stdout": codecs.getincrementaldecoder("utf-8")("replace"),
            "stderr": codecs.getincrementaldecoder("utf-8")("replace"),
        }
        for piece in run.pieces():
            kind = piece[0]
            if kind in ("stdout", "stderr"):
                text = decoders[kind].decode(piece[1])
                if text:
                    yield {"kind": kind, "data": text}
            elif kind == "lost":
                yield {
                    "kind": "stderr",
                    "lost": piece[2] - piece[1],
                    "data": f"[smol: {piece[2] - piece[1]} bytes of output were dropped by the "
                    "machine's node before this client read them]\n",
                }
            else:
                for name, decoder in decoders.items():
                    rest = decoder.decode(b"", final=True)
                    if rest:
                        yield {"kind": name, "data": rest}
                _, exit_code, error = piece
                if exit_code is None:
                    yield {"kind": "error", "message": error or "the command ended without an exit code"}
                else:
                    yield {"kind": "exit", "exit_code": int(exit_code)}

    @staticmethod
    def _sse_events(resp: Any) -> Iterator[dict]:
        """Event dicts from an exec/stream response; closes it when done."""
        # Parse the server's SSE stream: each event is `event: <kind>` + one or
        # more `data:` lines, terminated by a blank line. Multiple data lines join
        # with `\n` (SSE spec); the `exit` event's data is JSON `{ "exitCode": N }`.
        event = ""
        data_lines: list[str] = []

        def _flush():
            nonlocal event, data_lines
            kind = event
            payload = "\n".join(data_lines)
            event = ""
            data_lines = []
            if kind == "stdout":
                return {"kind": "stdout", "data": payload}
            if kind == "stderr":
                return {"kind": "stderr", "data": payload}
            if kind == "error":
                return {"kind": "error", "message": payload}
            if kind == "exit":
                try:
                    ec = int(json.loads(payload).get("exitCode", 0))
                except Exception:  # noqa: BLE001
                    ec = 0
                return {"kind": "exit", "exit_code": ec}
            return None

        try:
            for raw in _read_lines(resp):
                line = raw.decode("utf-8", "replace").rstrip("\n")
                if line.endswith("\r"):
                    line = line[:-1]
                if line == "":
                    ev = _flush()
                    if ev is not None:
                        yield ev
                elif line.startswith("event:"):
                    event = line[6:].strip()
                elif line.startswith("data:"):
                    s = line[5:]
                    if s.startswith(" "):
                        s = s[1:]
                    data_lines.append(s)
            ev = _flush()
            if ev is not None:
                yield ev
        finally:
            resp.close()

    def read_file(self, path: str) -> bytes:
        return _cloud_fetch(
            self._base,
            self._key,
            "GET",
            f"/v1/machines/{self._id}/files/{_encode_path(path)}",
            accept="bytes",
            timeout=_transfer_timeout(CLOUD_MAX_FILE_BYTES),
        )

    def write_file(self, path: str, data: bytes, mode: Optional[int] = None) -> None:
        if len(data) > CLOUD_MAX_FILE_BYTES:
            # Refuse what the cloud would refuse, before sending any of it.
            raise SmolError(
                "SMOLVM_ERROR",
                f"{path} is {len(data) / (1 << 20):.1f} MiB; cloud machines accept files up to "
                f"{CLOUD_MAX_FILE_BYTES >> 20} MiB",
            )
        _cloud_fetch(
            self._base,
            self._key,
            "PUT",
            f"/v1/machines/{self._id}/files/{_encode_path(path)}",
            raw_body=data,
            timeout=_transfer_timeout(len(data)),
        )
        # The cloud /files PUT carries no file mode, so apply it with chmod when
        # requested — e.g. writing an executable script the caller then runs.
        if mode is not None:
            self.exec(["chmod", format(mode, "o"), path])

    def pull_image(self, image: str) -> ImageInfo:
        raise NotSupportedError("pull_image is not available on the cloud target.")

    def list_images(self) -> list[ImageInfo]:
        raise NotSupportedError("list_images is not available on the cloud target.")

    def sync(self) -> None:
        raise NotSupportedError(
            "sync() is local-only because cloud machines cannot carry host-directory mounts."
        )

    def stop(self, drain_secs: Optional[float] = None, timeout_secs: Optional[float] = None) -> None:
        _refuse_cloud_stop_options(drain_secs, timeout_secs)
        # A busy machine can take minutes to save its data.
        _cloud_fetch(
            self._base, self._key, "POST", f"/v1/machines/{self._id}/stop",
            timeout=CLOUD_START_TIMEOUT_S, idempotent=True,
        )

    def ports(self) -> "list[PublishedPort]":
        m = _cloud_fetch(self._base, self._key, "GET", f"/v1/machines/{self._id}") or {}
        # A port not placed on a node yet has no host port, reported as 0.
        return [
            PublishedPort(guest=p["port"], host=p.get("hostPort") or 0, protocol="tcp")
            for p in (m.get("ports") or [])
        ]

    def set_ports(self, ports: "list[PublishedPort]") -> None:
        # The cloud publishes TCP guest ports and picks each one's host port on
        # the machine's node; clients reach them through connect and the proxy.
        if any(p.protocol == "udp" for p in ports):
            raise NotSupportedError("UDP ports are local-only; the cloud publishes TCP ports")
        guests = list(dict.fromkeys(p.guest for p in ports))
        _cloud_fetch(
            self._base,
            self._key,
            "PUT",
            f"/v1/machines/{self._id}/ports",
            json_body={"ports": [{"port": g} for g in guests]},
        )

    def set_credentials(self, credentials: "list[CredentialSpec]") -> None:
        # Values are stored for the account first, so the binding change can
        # hand a running machine the ones it now needs.
        _store_cloud_credentials(self._base, self._key, credentials)
        _cloud_fetch(
            self._base,
            self._key,
            "PUT",
            f"/v1/machines/{self._id}/credentials",
            json_body={"credentials": [c.name for c in credentials]},
        )

    def update_credential_values(self, values: "dict[str, str]") -> None:
        # A cloud value belongs to the account's credential of that name, so it
        # changes for every machine bound to it; running ones take it at once.
        if not values:
            return
        stored = {c["name"]: c for c in _cloud_fetch(self._base, self._key, "GET", "/v1/credentials")}
        for name, value in values.items():
            credential = stored.get(name)
            if credential is None:
                raise InvalidConfigError(f'no stored credential "{name}"; bind it with set_credentials first')
            _cloud_fetch(
                self._base,
                self._key,
                "PUT",
                f"/v1/credentials/{quote(name, safe='')}",
                json_body={"envVar": credential["envVar"], "hosts": list(credential["hosts"]), "value": value},
            )

    def set_network_policy(self, policy: "NetworkPolicy") -> None:
        # A running machine takes a new allow list at once; switching it to or
        # from "allow-all" needs it stopped first (409). "deny-all" is refused on
        # a machine that has run (422).
        _cloud_fetch(
            self._base,
            self._key,
            "PUT",
            f"/v1/machines/{self._id}/network",
            json_body=cloud_network(policy),
        )

    def set_env(self, env: "dict[str, str]") -> None:
        # Replaces every variable; commands started from now on get the new set.
        _cloud_fetch(self._base, self._key, "PUT", f"/v1/machines/{self._id}/env", json_body={"env": dict(env)})

    def set_labels(self, labels: "dict[str, Optional[str]]") -> None:
        _cloud_fetch(
            self._base, self._key, "PATCH", f"/v1/machines/{self._id}/labels", json_body={"labels": dict(labels)}
        )

    def metrics(self) -> MachineMetrics:
        m = _cloud_fetch(self._base, self._key, "GET", f"/v1/machines/{self._id}/metrics")

        def opt(key: str) -> Optional[int]:
            value = m.get(key)
            return value if isinstance(value, int) else None

        return MachineMetrics(
            machine_id=str(m["machineId"]),
            at=str(m["at"]),
            state=str(m["state"]),
            vcpus=int(m["vcpus"]),
            memory_limit_mb=int(m["memoryLimitMb"]),
            cpu_millis=opt("cpuMillis"),
            cpu_limit_millicpus=opt("cpuLimitMillicpus"),
            memory_mb=opt("memoryMb"),
            rss_mb=opt("rssMb"),
            disk_gb=opt("diskGb"),
            disk_used_mb=opt("diskUsedMb"),
            egress_bytes=opt("egressBytes"),
        )

    def pack(self, output: str) -> str:
        raise NotSupportedError("pack() is local-only; use checkpoint() on the cloud")

    def pause(self) -> None:
        _cloud_fetch(self._base, self._key, "POST", f"/v1/machines/{self._id}/pause", timeout=CLOUD_START_TIMEOUT_S)

    def resume(self, wait_until_ready: bool = True, interceptor: Optional[EgressInterceptor] = None) -> None:
        if interceptor is not None:
            raise NotSupportedError("egress_interceptor is local-only")
        _cloud_fetch(
            self._base, self._key, "POST", f"/v1/machines/{self._id}/resume{_WAIT_READY if wait_until_ready else ''}",
            timeout=CLOUD_START_TIMEOUT_S, idempotent=True,
        )
        if wait_until_ready:
            _wait_for_ready(self._base, self._key, self._id)

    def info(self) -> dict:
        """The machine's full record as the control plane returns it."""
        return _cloud_fetch(self._base, self._key, "GET", f"/v1/machines/{self._id}") or {}

    def logs(self, tail: int) -> str:
        """The last ``tail`` lines of the machine's console log."""
        return _cloud_fetch(
            self._base, self._key, "GET", f"/v1/machines/{self._id}/logs?tail={int(tail)}", accept="text"
        ) or ""

    def export_artifact(self) -> dict:
        """Export the stopped machine as a ``.smolmachine`` in the registry."""
        return _cloud_fetch(
            self._base, self._key, "POST", f"/v1/machines/{self._id}/export", json_body={},
            timeout=CLOUD_START_TIMEOUT_S,
        ) or {}

    def start_job(
        self,
        command: "list[str] | str",
        *,
        workdir: Optional[str] = None,
        env: Optional[dict] = None,
        timeout: Optional[int] = None,
        user: Optional[str] = None,
    ) -> JobInfo:
        """Start a detached job. Not idempotent: a resend could start it twice."""
        body: dict = {"command": command, "env": env or {}}
        if workdir is not None:
            body["cwd"] = workdir
        if timeout is not None:
            body["timeoutSeconds"] = int(timeout)
        if user is not None:
            body["user"] = user
        r = _cloud_fetch(
            self._base, self._key, "POST", f"/v1/machines/{self._id}/jobs",
            json_body=body, timeout=CLOUD_START_TIMEOUT_S,
        )
        return _job_info(r)

    def list_jobs(self) -> "list[JobInfo]":
        r = _cloud_fetch(self._base, self._key, "GET", f"/v1/machines/{self._id}/jobs") or {}
        return [_job_info(j) for j in r.get("jobs", [])]

    def get_job(self, job_id: str) -> JobInfo:
        r = _cloud_fetch(
            self._base, self._key, "GET", f"/v1/machines/{self._id}/jobs/{urllib.parse.quote(job_id, safe='')}"
        )
        return _job_info(r)

    def job_output(
        self, job_id: str, *, stream: str = "stdout", offset: int = 0, limit: Optional[int] = None
    ) -> JobOutput:
        q = {"stream": stream, "offset": str(int(offset))}
        if limit is not None:
            q["limit"] = str(int(limit))
        r = _cloud_fetch(
            self._base, self._key, "GET",
            f"/v1/machines/{self._id}/jobs/{urllib.parse.quote(job_id, safe='')}/output?{urllib.parse.urlencode(q)}",
        ) or {}
        text = r.get("data", "")
        b64 = r.get("dataB64")
        data = base64.b64decode(b64) if b64 is not None else text.encode()
        return JobOutput(
            stream=r.get("stream", stream),
            offset=int(r.get("offset", offset)),
            next_offset=int(r.get("nextOffset", offset + len(data))),
            data=data,
            text=text,
            eof=bool(r.get("eof", False)),
        )

    def cancel_job(self, job_id: str) -> JobInfo:
        # Cancelling twice is harmless, so a 503 may be resent.
        r = _cloud_fetch(
            self._base, self._key, "POST",
            f"/v1/machines/{self._id}/jobs/{urllib.parse.quote(job_id, safe='')}/cancel",
            idempotent=True,
        )
        return _job_info(r)

    def start(self, interceptor: Optional[EgressInterceptor] = None, wait_until_ready: bool = True) -> None:
        if interceptor is not None:
            raise NotSupportedError("egress_interceptor is local-only")
        # Resume a stopped machine, then wait for its agent so the returned handle
        # is usable (the control plane returns as soon as it's `started`).
        _cloud_fetch(
            self._base,
            self._key,
            "POST",
            f"/v1/machines/{self._id}/start{_WAIT_READY if wait_until_ready else ''}",
            timeout=CLOUD_START_TIMEOUT_S,
            idempotent=True,
        )
        if wait_until_ready:
            _wait_for_ready(self._base, self._key, self._id)

    def delete(self, drain_secs: Optional[float] = None) -> None:
        _refuse_cloud_stop_options(drain_secs, None)
        _cloud_fetch(self._base, self._key, "DELETE", f"/v1/machines/{self._id}")

    def delete_with_usage(self) -> MachineUsageReport:
        # The control plane takes a synchronous final usage sample before the
        # teardown, so the returned report is fully settled — no need to wait
        # for the periodic metering rollup.
        r = (
            _cloud_fetch(
                self._base, self._key, "DELETE", f"/v1/machines/{self._id}?includeUsage=true"
            )
            or {}
        )
        return _usage_report_from(r, self._id)

    def usage(self) -> MachineUsageReport:
        r = _cloud_fetch(self._base, self._key, "GET", f"/v1/machines/{self._id}/usage") or {}
        return _usage_report_from(r, self._id)

    def share(self) -> ShareLink:
        r = _cloud_fetch(self._base, self._key, "POST", f"/v1/machines/{self._id}/share") or {}
        # The control plane omits ``url`` when there is no apps domain or the
        # name is not DNS-safe; report None rather than inventing a URL.
        return ShareLink(token=str(r.get("token", "")), url=r.get("url") or None)

    def unshare(self) -> None:
        _cloud_fetch(self._base, self._key, "DELETE", f"/v1/machines/{self._id}/share")

    def port_links(self) -> "dict[int, str]":
        r = _cloud_fetch(self._base, self._key, "POST", f"/v1/machines/{self._id}/port-links") or {}
        return {int(port): url for port, url in (r.get("urls") or {}).items()}

    def revoke_port_links(self) -> None:
        _cloud_fetch(self._base, self._key, "DELETE", f"/v1/machines/{self._id}/port-links")

    def publish_cache_disk(self) -> PublishedCacheDisk:
        r = _cloud_fetch(
            self._base, self._key, "POST", f"/v1/machines/{self._id}/cache-disk/publish"
        ) or {}
        return PublishedCacheDisk(
            cache_disk=_cache_disk_from(r.get("cacheDisk") or {}),
            version=_cache_disk_version_from(r.get("version") or {}),
        )

    def checkpoint(
        self, output: Optional[str] = None, *, store: Optional[str] = None
    ) -> PortableCheckpointInfo:
        if store:
            raise InvalidConfigError(
                "checkpoint stores are local-only; cloud checkpoints are managed by Smol Cloud."
            )
        if output:
            raise InvalidConfigError(
                "cloud checkpoint capture returns durable metadata; use its download_url to save an artifact."
            )
        r = _cloud_fetch(
            self._base,
            self._key,
            "POST",
            f"/v1/machines/{self._id}/checkpoints",
            timeout=30 * 60,
        ) or {}
        return _checkpoint_from(r)

    def checkpoints(self) -> "list[PortableCheckpointInfo]":
        rows = _cloud_fetch(
            self._base, self._key, "GET", f"/v1/machines/{self._id}/checkpoints"
        ) or []
        return [_checkpoint_from(row) for row in rows]

    def resize(
        self,
        *,
        cpus: Optional[int] = None,
        memory_mb: Optional[int] = None,
        storage_gb: Optional[int] = None,
        overlay_gb: Optional[int] = None,
    ) -> MachineResources:
        # The control plane applies RAM, then CPUs, then disk on the running
        # machine. A cloud machine has one disk, so its size is `storage_gb`.
        if overlay_gb is not None:
            raise InvalidConfigError(
                "a cloud machine has a single disk; resize it with storage_gb, not overlay_gb"
            )
        body: dict[str, int] = {}
        for field, key, value in (
            ("cpus", "cpus", cpus),
            ("memory_mb", "memoryMb", memory_mb),
            ("storage_gb", "diskGb", storage_gb),
        ):
            if value is None:
                continue
            if isinstance(value, bool) or not isinstance(value, int) or value < 1:
                raise InvalidConfigError(f"resize {field} must be a positive whole number")
            body[key] = value
        m = _cloud_fetch(
            self._base,
            self._key,
            "POST",
            f"/v1/machines/{self._id}/resize",
            json_body=body,
        ) or {}
        resources = m.get("resources") or {}
        return MachineResources(
            cpus=int(resources.get("cpus") or 1),
            memory_mb=int(resources.get("memoryMb") or 0),
            storage_gb=resources.get("diskGb"),
        )

    def fork(
        self,
        name: str,
        ports: Optional[list[PortSpec]] = None,
        *,
        checkpointable: bool = False,
        freeze_source: bool = False,
        keep_machine_id: bool = False,
    ) -> "CloudTransport":
        # Live-RAM CoW clone on the golden's node. The control plane returns the
        # running clone; wait for its agent so the returned handle is usable.
        port_body = [{"port": p.guest, "hostPort": p.host} for p in (ports or [])]
        try:
            clone = _cloud_fetch(
                self._base,
                self._key,
                "POST",
                f"/v1/machines/{self._id}/branches",
                # Waits out the control plane's per-source branch queue.
                timeout=CLOUD_START_TIMEOUT_S,
                json_body={
                    "name": name,
                    "ports": port_body,
                    **({"branchable": True} if checkpointable else {}),
                    **({"freezeSource": True} if freeze_source else {}),
                    **({"keepMachineId": True} if keep_machine_id else {}),
                },
            )
        except SmolError as error:
            if error.code != "NOT_FOUND":
                raise
            # Compatibility with control planes from before branch routes.
            clone = _cloud_fetch(
                self._base,
                self._key,
                "POST",
                f"/v1/machines/{self._id}/fork",
                # Waits out the control plane's per-source branch queue.
                timeout=CLOUD_START_TIMEOUT_S,
                json_body={
                    "name": name,
                    "ports": port_body,
                    **({"forkable": True} if checkpointable else {}),
                    **({"freezeSource": True} if freeze_source else {}),
                },
            )
        clone = clone or {}
        clone_id = clone["id"]
        clone_name = clone.get("name") or name
        _wait_for_ready(self._base, self._key, clone_id)
        return CloudTransport(self._base, self._key, clone_id, clone_name)

    def fork_batch(
        self,
        count: Optional[int] = None,
        *,
        names: Optional[list[str]] = None,
        name_prefix: Optional[str] = None,
        ports: Optional[list[PortSpec]] = None,
        freeze_source: bool = False,
        keep_machine_id: bool = False,
    ) -> "list[CloudTransport]":
        # One transactional call: the control plane forks all clones (or none)
        # off the golden. Send the size spec raw so the server resolves names
        # uniformly with the single-fork path.
        port_body = [{"port": p.guest, "hostPort": p.host} for p in (ports or [])]
        body: dict[str, Any] = {"ports": port_body}
        if names:
            body["names"] = names
        if count is not None:
            body["count"] = count
        if name_prefix is not None:
            body["namePrefix"] = name_prefix
        if freeze_source:
            body["freezeSource"] = True
        if keep_machine_id:
            body["keepMachineId"] = True
        try:
            resp = _cloud_fetch(
                self._base,
                self._key,
                "POST",
                f"/v1/machines/{self._id}/branches/batch",
                json_body=body,
                timeout=CLOUD_START_TIMEOUT_S,
            )
        except SmolError as error:
            if error.code != "NOT_FOUND":
                raise
            resp = _cloud_fetch(
                self._base,
                self._key,
                "POST",
                f"/v1/machines/{self._id}/fork-batch",
                json_body=body,
                timeout=CLOUD_START_TIMEOUT_S,
            )
        resp = resp or {}
        clones = resp.get("clones") or []
        transports = [
            CloudTransport(self._base, self._key, c["id"], c.get("name") or c["id"])
            for c in clones
        ]
        # Clones come back already forked/started; wait for them in parallel, as the
        # Node and Go SDKs do, so a batch costs one readiness wait rather than one
        # round trip per child.
        if transports:
            with ThreadPoolExecutor(max_workers=min(32, len(transports))) as pool:
                waits = [pool.submit(_wait_for_ready, self._base, self._key, t._id) for t in transports]
                for wait in waits:
                    wait.result()
        return transports

    def assign(
        self,
        lease_id: str,
        *,
        task: Any = None,
        files: Optional[dict[str, bytes]] = None,
        secrets: Optional[dict[str, str]] = None,
        ports: Optional[list[PortSpec]] = None,
        ttl_secs: Optional[int] = None,
        heartbeat_secs: Optional[int] = None,
    ) -> "tuple[CloudTransport, str, str]":
        # One idempotent call: the control plane forks + provisions ONE clone and
        # returns it only once fully installed, plus the owner token. Files are
        # base64-encoded for a binary-safe hop.
        body: dict[str, Any] = {"leaseId": lease_id}
        if task is not None:
            body["task"] = task
        if files:
            body["files"] = [
                {"path": p, "contentB64": base64.b64encode(c).decode()}
                for p, c in files.items()
            ]
        if secrets:
            body["secrets"] = secrets
        if ports:
            body["ports"] = [{"port": p.guest, "hostPort": p.host} for p in ports]
        if ttl_secs is not None:
            body["ttlSecs"] = ttl_secs
        if heartbeat_secs is not None:
            body["heartbeatSecs"] = heartbeat_secs
        resp = (
            _cloud_fetch(
                self._base,
                self._key,
                "POST",
                f"/v1/machines/{self._id}/assign",
                json_body=body,
            )
            or {}
        )
        machine_id = resp["machineId"]
        owner_token = resp["ownerToken"]
        info = resp.get("machine") or {}
        clone_name = info.get("name") or machine_id
        clone = CloudTransport(self._base, self._key, machine_id, clone_name)
        _wait_for_ready(self._base, self._key, machine_id)
        return (clone, lease_id, owner_token)

    def heartbeat_lease(self, lease_id: str, owner_token: str) -> None:
        _cloud_fetch(
            self._base,
            self._key,
            "POST",
            f"/v1/leases/{lease_id}/heartbeat",
            json_body={"ownerToken": owner_token},
        )

    def complete_lease(
        self,
        lease_id: str,
        owner_token: str,
        reason: str,
        score: Optional[float] = None,
        result: Any = None,
    ) -> None:
        body: dict[str, Any] = {"ownerToken": owner_token, "reason": reason}
        if score is not None:
            body["score"] = score
        if result is not None:
            body["result"] = result
        _cloud_fetch(
            self._base,
            self._key,
            "POST",
            f"/v1/leases/{lease_id}/complete",
            json_body=body,
        )

    def get_lease(self, lease_id: str) -> "dict[str, Any]":
        return (
            _cloud_fetch(self._base, self._key, "GET", f"/v1/leases/{lease_id}")
            or {}
        )


def _resolve_batch_names(
    count: Optional[int],
    names: Optional[list[str]],
    name_prefix: Optional[str],
    default_prefix: str,
) -> list[str]:
    """Resolve a batch fork's clone names + size, mirroring the control plane:
    explicit ``names`` win, otherwise ``count`` clones are named ``{prefix}-{n}``.
    Used by the local target (the cloud target lets the server resolve)."""
    if names:
        return names
    if not count or count < 1:
        raise ValueError("fork_batch requires `count` >= 1 or a non-empty `names`")
    prefix = name_prefix or default_prefix
    return [f"{prefix}-{i}" for i in range(1, count + 1)]


def _check_user_echo(response: Any, user: str) -> None:
    """Refuse a response that does not echo the requested user: the control
    plane ignored it, so the command ran (or would run) as someone else."""
    if not isinstance(response, dict) or response.get("user") != user:
        raise NotSupportedError(
            f'the control plane did not honor user "{user}": it predates per-command '
            "users and would run the command as the image's default account"
        )


def _response_socket(resp: Any) -> Optional[socket.socket]:
    """The socket under a urllib response, to adjust its timeout or shut it
    down from another thread. ``None`` if this Python lays it out differently."""
    raw = getattr(getattr(resp, "fp", None), "raw", None)
    sock = getattr(raw, "_sock", None)
    return sock if isinstance(sock, socket.socket) else None


def _cloud_open(req: urllib.request.Request, timeout: float, what: str) -> Any:
    """The response to ``req`` with its body still to read, for a stream."""
    try:
        return urllib.request.urlopen(req, timeout=timeout)
    except urllib.error.HTTPError as e:
        raw = ""
        try:
            raw = e.read().decode(errors="replace")
        except Exception:  # noqa: BLE001
            pass
        raise _cloud_error(e.code, raw, e.headers, what) from e
    except urllib.error.URLError as e:
        raise SmolError("CONNECTION", f"{what} failed: {getattr(e, 'reason', e)}") from e
    except TimeoutError as e:
        raise SmolError("TIMEOUT", f"{what} timed out after {timeout}s") from e
    except (http.client.HTTPException, ConnectionError) as e:
        raise SmolError("CONNECTION", f"{what} was cut off: {e}") from e


def _read_lines(resp: Any) -> Iterator[bytes]:
    """Lines of a streaming response, with a dropped connection reported as a
    typed error rather than a bare socket exception."""
    while True:
        try:
            line = resp.readline()
        except (OSError, ValueError) as e:
            # ValueError: read from a response closed under the reader.
            raise SmolError("CONNECTION", f"cloud stream connection lost: {e}") from e
        if not line:
            return
        yield line


# Retries for a retryable response when the caller sets none.
DEFAULT_CLOUD_RETRIES = 3
# Longest single wait between retries, whatever ``Retry-After`` asks.
MAX_RETRY_WAIT_S = 30.0
# ``ConnectOptions.max_retries`` per connection, keyed by where it points: the
# request helpers take a base URL and key rather than the options themselves.
_CLOUD_RETRIES: dict[tuple[str, str], int] = {}


def _remember_retries(base_url: str, api_key: str, conn: ConnectOptions) -> None:
    if conn.max_retries is not None:
        _CLOUD_RETRIES[(base_url, api_key)] = max(0, conn.max_retries)


def _retry_after_s(header: Optional[str]) -> Optional[float]:
    """Parse a ``Retry-After`` header (delta-seconds or an HTTP date)."""
    if not header:
        return None
    value = header.strip()
    if value.isdigit():
        return float(value)
    try:
        from email.utils import parsedate_to_datetime

        at = parsedate_to_datetime(value)
        return max(0.0, at.timestamp() - time.time())
    except (TypeError, ValueError):
        return None


def _retryable_status(status: int) -> bool:
    return status in (408, 429, 502, 503, 504)


def _sdk_may_retry(status: int, method: str, idempotent: bool) -> bool:
    """Whether the SDK may resend on its own. A rate-limited request never ran,
    so it is always safe; an unavailable one may have, so only a call that is
    safe to repeat is sent again."""
    if status == 429:
        return True
    if not _retryable_status(status):
        return False
    return idempotent or method in ("GET", "HEAD", "PUT", "DELETE")


def _cloud_error(status: int, raw: str, headers: Any, what: str) -> SmolError:
    """The typed error for a failed cloud response, carrying what its problem
    body and headers say about retrying."""
    problem: dict = {}
    try:
        parsed = json.loads(raw)
        if isinstance(parsed, dict):
            problem = parsed
    except ValueError:
        pass
    # The sentence a person should read, as the CLI and Node show it: the
    # problem's `detail` (older builds: `error`, `message`, `title`), else the text.
    text = next(
        (problem[k].strip() for k in ("detail", "error", "message", "title") if isinstance(problem.get(k), str)),
        raw.strip(),
    )
    problem_code = problem.get("code") if isinstance(problem.get("code"), str) else None
    reason = problem.get("reason") if isinstance(problem.get("reason"), str) else None
    if problem_code == "machine_interrupted":
        code = "MACHINE_INTERRUPTED"
    elif reason == "version_retired":
        code = "RETIRED"
    else:
        code = "NOT_FOUND" if status == 404 else "UNAUTHORIZED" if status == 401 else "SMOLVM_ERROR"
    # Surface the server's `x-request-id` correlation id — the error body is
    # visible to callers but the response headers aren't, so without this the
    # id is invisible and support can't correlate the failed call.
    rid = headers.get("x-request-id") if headers else None
    suffix = f" [request id: {rid}]" if rid else ""
    retryable = problem.get("retryable")
    return SmolError(
        code,
        f"{what} → {status}{(': ' + text) if text else ''}{suffix}",
        status=status,
        problem_code=problem_code,
        retryable=retryable if isinstance(retryable, bool) else _retryable_status(status),
        retry_after_s=_retry_after_s(headers.get("retry-after") if headers else None),
        detail=str(problem.get("message") or problem.get("detail") or raw),
        reason=reason,
        next=_next_actions_from(problem["next"]) if isinstance(problem.get("next"), list) else None,
        recovery_pending=problem.get("recoveryPending") is True,
    )


# ---------------------------------------------------------------------------
# Resumable execs
#
# A resumable exec (``/v1/machines/{id}/execs``) is a command the machine's node
# owns rather than the connection that started it. The client names it before
# the first try (a retried start is then the same start) and reads its output
# by offset: ``GET .../execs/{exec}?after=<next>`` answers with the output after
# ``next``, and asking with ``after = next`` also tells the node it may drop what
# came before. A dropped connection or a control restart costs a retry: the
# same read returns the same bytes, so each byte arrives once, and the exit
# code with the last of them.
# ---------------------------------------------------------------------------

# Seconds a read asks the control to wait for output when there is none yet.
_RESUMABLE_WAIT_S = 20
# One read's budget on the wire: its wait plus room for the answer.
_RESUMABLE_READ_TIMEOUT_S = _RESUMABLE_WAIT_S + 30
# How long failures in a row are retried before the exec is given up on (the
# command keeps running on the node meanwhile).
_RESUMABLE_BUDGET_S = 600.0

_UNSUPPORTED = object()


def _resumable_verdict(status: int, code: Optional[str], starting: bool) -> str:
    """``retry``, ``unsupported`` (a start on a control plane without
    resumable execs: use the plain exec) or ``fail``. A read is safe to repeat
    whatever happened; a start only when it cannot have reached a node (a
    gateway error, a draining control, a rate limit)."""
    if status in (408, 429, 502, 504):
        return "retry"
    if status == 503:
        if code == "machine_interrupted":
            return "fail"
        if not starting or code in (None, "control_draining"):
            return "retry"
        return "fail"
    if starting and status in (404, 405, 501):
        return "unsupported"
    return "fail"


class _ResumableExec:
    """Follows one resumable exec: start it, then read its output once each
    byte, riding out dropped connections and control restarts."""

    def __init__(self, base: str, key: str, machine_id: str, body: dict) -> None:
        self._base = base
        self._key = key
        self._machine = machine_id
        self.exec_id = os.urandom(16).hex()
        self._body = {k: v for k, v in body.items() if k not in ("background", "stream")}
        self._body["execId"] = self.exec_id
        self._body["waitSeconds"] = _RESUMABLE_WAIT_S
        self._next = 0
        self._answer: Any = None
        self.cancelled = threading.Event()

    def _request(self, method: str, path: str, body: Optional[dict], starting: bool) -> Any:
        failing_since: Optional[float] = None
        attempt = 0

        def failed(retry_after: Optional[float] = None) -> bool:
            nonlocal failing_since, attempt
            if failing_since is None:
                failing_since = time.monotonic()
            if time.monotonic() - failing_since >= _RESUMABLE_BUDGET_S or self.cancelled.is_set():
                return False
            step = min(0.1 * (2 ** min(attempt, 5)), 2.0)
            attempt += 1
            wait = step if retry_after is None else min(max(retry_after, 0.05), 5.0)
            self.cancelled.wait(wait)
            return not self.cancelled.is_set()

        while True:
            try:
                return _cloud_fetch_once(
                    self._base, self._key, method, path,
                    json_body=body, timeout=_RESUMABLE_READ_TIMEOUT_S,
                )
            except SmolError as error:
                if error.status is None:
                    # The connection dropped or timed out: the control may be
                    # restarting; the load balancer sends the next try to one
                    # that serves.
                    if failed():
                        continue
                    raise
                verdict = _resumable_verdict(error.status, error.problem_code, starting)
                if verdict == "unsupported":
                    return _UNSUPPORTED
                if verdict == "retry" and failed(error.retry_after_s):
                    continue
                raise
            except (OSError, http.client.HTTPException, ValueError) as error:
                # A body cut off on the way, or unreadable: read again.
                if failed():
                    continue
                raise SmolError("CONNECTION", f"cloud {method} {path} kept failing: {error}") from error

    def start(self) -> bool:
        """Start the exec; False when the control plane has no resumable execs."""
        answer = self._request("POST", f"/v1/machines/{self._machine}/execs", self._body, True)
        # An answer that is not an exec's (a catch-all route) means the
        # control plane has none.
        if answer is _UNSUPPORTED or not isinstance(answer, dict) or "execId" not in answer:
            return False
        self._answer = answer or {}
        return True

    def pieces(self) -> Iterator[tuple]:
        """``("stdout"|"stderr", bytes)``, ``("lost", from, to)``, and last
        ``("end", exit_code_or_None, error_or_None)``."""
        answer = self._answer
        while True:
            if self.cancelled.is_set():
                return
            lost = answer.get("lost") or None
            if lost and int(lost.get("to", 0)) > self._next:
                yield ("lost", max(int(lost.get("from", 0)), self._next), int(lost["to"]))
                self._next = int(lost["to"])
            for chunk in answer.get("output") or []:
                data = base64.b64decode(chunk.get("data") or "")
                offset = int(chunk.get("offset", 0))
                end = offset + len(data)
                if end <= self._next:
                    continue
                if offset > self._next:
                    break  # never out of order: read again from `next`
                fresh = data[self._next - offset:]
                self._next = end
                yield ("stderr" if chunk.get("stream") == "stderr" else "stdout", fresh)
            if answer.get("done") and int(answer.get("next", 0)) <= self._next:
                self.forget()
                yield ("end", answer.get("exitCode"), answer.get("error"))
                return
            path = (
                f"/v1/machines/{self._machine}/execs/{self.exec_id}"
                f"?after={self._next}&wait={_RESUMABLE_WAIT_S}"
            )
            answer = self._request("GET", path, None, False)
            if not isinstance(answer, dict) or "next" not in answer:
                raise SmolError("SMOLVM_ERROR", "the control plane stopped serving this exec")

    def forget(self) -> None:
        """Delete the exec: once its end was read, or to kill it."""
        try:
            _cloud_fetch_once(
                self._base, self._key, "DELETE",
                f"/v1/machines/{self._machine}/execs/{self.exec_id}", timeout=10,
            )
        except Exception:  # noqa: BLE001 - it expires on its own
            pass


def _job_info(r: Any) -> JobInfo:
    r = r or {}
    return JobInfo(
        id=str(r.get("id", "")),
        machine_id=str(r.get("machineId", "")),
        command=list(r.get("command", [])),
        state=str(r.get("state", "")),
        created_at=str(r.get("createdAt", "")),
        exit_code=r.get("exitCode"),
        finished_at=r.get("finishedAt"),
        stdout_bytes=r.get("stdoutBytes"),
        stderr_bytes=r.get("stderrBytes"),
    )


def _cloud_fetch(
    base_url: str,
    api_key: str,
    method: str,
    path: str,
    *,
    json_body: Optional[dict] = None,
    raw_body: Optional[bytes] = None,
    accept: str = "json",
    timeout: float = CLOUD_TIMEOUT_S,
    idempotent: bool = False,
    headers: Optional[dict[str, str]] = None,
    once: bool = False,
) -> Any:
    retries = 0 if once else _CLOUD_RETRIES.get((base_url, api_key), DEFAULT_CLOUD_RETRIES)
    attempt = 0
    while True:
        try:
            return _cloud_fetch_once(
                base_url, api_key, method, path,
                json_body=json_body, raw_body=raw_body, accept=accept, timeout=timeout, once=once,
                headers=headers,
            )
        except SmolError as error:
            # A connection cut off (a control restarting, a dropped network) is
            # sent again when the call is safe to repeat, like a 502/503/504.
            cut_off = error.status is None and error.code == "CONNECTION" and (
                idempotent or method in ("GET", "HEAD", "PUT", "DELETE")
            )
            if attempt >= retries or (
                not cut_off
                and (error.status is None or not _sdk_may_retry(error.status, method, idempotent))
            ):
                raise
            backoff = 0.5 * (2 ** attempt)
            wait = error.retry_after_s if error.retry_after_s is not None else backoff
            time.sleep(min(wait, MAX_RETRY_WAIT_S))
            attempt += 1


def _cloud_fetch_once(
    base_url: str,
    api_key: str,
    method: str,
    path: str,
    *,
    json_body: Optional[dict] = None,
    raw_body: Optional[bytes] = None,
    accept: str = "json",
    timeout: float = CLOUD_TIMEOUT_S,
    headers: Optional[dict[str, str]] = None,
    once: bool = False,
) -> Any:
    headers = {**(headers or {}), "authorization": f"Bearer {api_key}"}
    data: Optional[bytes] = None
    if json_body is not None:
        headers["content-type"] = "application/json"
        data = json.dumps(json_body).encode()
    elif raw_body is not None:
        headers["content-type"] = "application/octet-stream"
        data = raw_body

    url = f"{base_url}{path}"
    # A kept connection may be sent on twice, when the server had closed it.
    if not once and _CLOUD_POOL.can_pool(url):
        return _cloud_fetch_pooled(url, method, path, data, headers, accept, timeout)
    return _cloud_fetch_urllib(url, method, path, data, headers, accept, timeout)


def _cloud_fetch_urllib(
    url: str,
    method: str,
    path: str,
    data: Optional[bytes],
    headers: dict[str, str],
    accept: str,
    timeout: float,
) -> Any:
    """``_cloud_fetch_once`` over a new urllib connection: for proxies and
    redirects, which the pooled path leaves to urllib."""
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            payload = resp.read()
            if accept == "bytes":
                return payload
            if accept == "text":
                return payload.decode(errors="replace")
            ct = resp.headers.get("content-type", "")
            if resp.status == 204 or not payload:
                return None
            return json.loads(payload) if "application/json" in ct else None
    except urllib.error.HTTPError as e:
        raw = ""
        try:
            raw = e.read().decode(errors="replace")
        except Exception:  # noqa: BLE001
            pass
        raise _cloud_error(e.code, raw, e.headers, f"cloud {method} {path}") from e
    except urllib.error.URLError as e:
        reason = getattr(e, "reason", e)
        raise SmolError("CONNECTION", f"cloud request failed: {reason}") from e
    except TimeoutError as e:
        raise SmolError("TIMEOUT", f"cloud {method} {path} timed out after {timeout}s") from e
    except (http.client.HTTPException, ConnectionError) as e:
        # The answer was cut off midway (a control restarting, a dropped
        # connection): a connection failure, which a safe call is retried on.
        raise SmolError("CONNECTION", f"cloud {method} {path} was cut off: {e}") from e


# How long a pooled connection may sit idle before it is dropped instead of
# reused. Well inside the keep-alive windows of the load balancer and proxy in
# front of the API, so a reused connection is rarely one the server has closed.
_POOL_IDLE_S = 30.0
# Idle connections kept per host; more open as needed and close when done.
_POOL_MAX_IDLE = 64
# Methods the server treats as idempotent: safe to send again when a reused
# connection turns out to have been closed by the server.
_IDEMPOTENT_METHODS = frozenset({"GET", "HEAD", "PUT", "DELETE"})


class _CloudConnectionPool:
    """Keep-alive connections to the cloud API, reused across calls.

    A new connection costs a TCP and a TLS handshake, three round trips before
    the request is sent: from a laptop, 193 ms per call against 64 ms on a kept
    connection. Each connection serves one call at a time and returns to the
    pool only after its response is read in full."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._idle: dict[tuple[str, str, int], list[tuple[http.client.HTTPConnection, float]]] = {}
        self._tls = ssl.create_default_context()

    def can_pool(self, url: str) -> bool:
        """Whether ``url`` can go over a pooled connection. Requests urllib
        would send through a proxy keep using urllib."""
        parts = urllib.parse.urlsplit(url)
        if parts.scheme not in ("http", "https") or not parts.hostname:
            return False
        proxies = urllib.request.getproxies()
        return parts.scheme not in proxies or bool(urllib.request.proxy_bypass(parts.hostname))

    def take(self, scheme: str, host: str, port: int, timeout: float) -> tuple[http.client.HTTPConnection, bool]:
        """An idle connection to the host, or a new one. Returns whether it was
        reused."""
        key = (scheme, host, port)
        now = time.monotonic()
        with self._lock:
            idle = self._idle.get(key, [])
            while idle:
                conn, since = idle.pop()
                if now - since < _POOL_IDLE_S and not _server_closed(conn):
                    conn.timeout = timeout
                    if conn.sock is not None:
                        conn.sock.settimeout(timeout)
                    return conn, True
                conn.close()
        if scheme == "https":
            return http.client.HTTPSConnection(host, port, timeout=timeout, context=self._tls), False
        return http.client.HTTPConnection(host, port, timeout=timeout), False

    def give_back(self, scheme: str, host: str, port: int, conn: http.client.HTTPConnection) -> None:
        with self._lock:
            idle = self._idle.setdefault((scheme, host, port), [])
            if len(idle) < _POOL_MAX_IDLE:
                idle.append((conn, time.monotonic()))
                return
        conn.close()

    def clear(self) -> None:
        """Forget every idle connection without closing it: after a fork the
        parent still owns those sockets."""
        with self._lock:
            self._idle = {}


def _server_closed(conn: http.client.HTTPConnection) -> bool:
    """Whether the server has closed an idle connection. An idle keep-alive
    connection has nothing to read until the next request, so a readable socket
    means the server has closed it (or is closing it)."""
    if conn.sock is None:
        return True
    try:
        readable, _, _ = select.select([conn.sock], [], [], 0)
    except (OSError, ValueError):
        return True
    return bool(readable)


_CLOUD_POOL = _CloudConnectionPool()
if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_CLOUD_POOL.clear)


def _cloud_fetch_pooled(
    url: str,
    method: str,
    path: str,
    data: Optional[bytes],
    headers: dict[str, str],
    accept: str,
    timeout: float,
) -> Any:
    """``_cloud_fetch_once`` over a pooled keep-alive connection, with the same
    results and errors as the urllib path."""
    parts = urllib.parse.urlsplit(url)
    scheme, host = parts.scheme, parts.hostname or ""
    port = parts.port or (443 if scheme == "https" else 80)
    target = urllib.parse.urlunsplit(("", "", parts.path or "/", parts.query, ""))
    headers = {"user-agent": _URLLIB_USER_AGENT, **headers}
    while True:
        conn, reused = _CLOUD_POOL.take(scheme, host, port, timeout)
        try:
            conn.request(method, target, body=data, headers=headers)
            resp = conn.getresponse()
            payload = resp.read()
        except (TimeoutError, socket.timeout) as e:
            conn.close()
            raise SmolError("TIMEOUT", f"cloud {method} {path} timed out after {timeout}s") from e
        except (http.client.HTTPException, OSError) as e:
            conn.close()
            # The server closes idle keep-alive connections on its own. Sending
            # on one fails before the server reads the request, so a fresh
            # connection is safe for requests that may be repeated anyway.
            if reused and method in _IDEMPOTENT_METHODS:
                continue
            raise SmolError("CONNECTION", f"cloud request failed: {e}") from e
        if resp.will_close:
            conn.close()
        else:
            _CLOUD_POOL.give_back(scheme, host, port, conn)
        if 300 <= resp.status < 400:
            # urllib follows redirects; let it, so a redirect behaves as before.
            return _cloud_fetch_urllib(url, method, path, data, headers, accept, timeout)
        if resp.status >= 400:
            raise _cloud_error(resp.status, payload.decode(errors="replace"), resp.headers, f"cloud {method} {path}")
        if accept == "bytes":
            return payload
        if accept == "text":
            return payload.decode(errors="replace")
        ct = resp.headers.get("content-type", "")
        if resp.status == 204 or not payload:
            return None
        return json.loads(payload) if "application/json" in ct else None


# urllib's default user agent, kept so the pooled path looks the same to the
# server as the urllib path it replaces.
_URLLIB_USER_AGENT = f"Python-urllib/{sys.version_info.major}.{sys.version_info.minor}"


def _cli_config_api_key() -> Optional[str]:
    """API key from the smol CLI's stored login — ``smol login`` writes
    ``api_key`` under ``[cloud]`` in ``<config-dir>/smolvm/config.toml``
    (``$XDG_CONFIG_HOME``, defaulting to ``~/.config``). Returns ``None`` when
    the file or key is absent or unreadable."""
    base = os.environ.get("XDG_CONFIG_HOME") or os.path.join(os.path.expanduser("~"), ".config")
    path = os.path.join(base, "smolvm", "config.toml")
    try:
        with open(path, encoding="utf-8") as f:
            text = f.read()
    except OSError:
        return None
    try:
        # Stdlib TOML parser on Python 3.11+; the hand parse below covers
        # 3.9/3.10 (the package supports >=3.9) and malformed files.
        import tomllib

        cloud = tomllib.loads(text).get("cloud")
        key = cloud.get("api_key") if isinstance(cloud, dict) else None
        return key if isinstance(key, str) and key else None
    except ModuleNotFoundError:
        pass
    except Exception:  # noqa: BLE001 - malformed TOML: fall through to the line parse
        pass
    in_cloud = False
    for raw in text.splitlines():
        line = raw.strip()
        if line.startswith("["):
            in_cloud = line == "[cloud]"
        elif in_cloud and line.startswith("api_key"):
            rest = line[len("api_key"):].lstrip()
            if not rest.startswith("="):
                continue
            val = rest[1:].strip()
            if len(val) >= 2 and val[0] == val[-1] and val[0] in "\"'":
                val = val[1:-1]
            return val or None
    return None


def _agent_reachable(base_url: str, api_key: str, machine_id: str) -> bool:
    """Best-effort readiness probe: a trivial in-guest exec that only succeeds
    once the agent is up. Used for machines with no published port, where the
    ``ready`` flag never flips on control planes that gate readiness on a port
    accepting a connection. Any failure (agent not up yet, transient) → not
    ready; the caller keeps polling until this passes or the deadline hits."""
    try:
        _cloud_fetch(
            base_url,
            api_key,
            "POST",
            f"/v1/machines/{machine_id}/exec",
            json_body={"command": ["sh", "-c", "true"]},
            timeout=15.0,
        )
        return True
    except SmolError:
        return False


# Why waiting on a stopped cloud machine fails, and what to do instead.
_STOPPED_HINT = (
    "a stopped machine never becomes ready by waiting, so call start() first "
    "(a machine created with POST /v1/machines stays stopped until started)"
)


def _wait_for_ready(
    base_url: str,
    api_key: str,
    machine_id: str,
    timeout_s: float = 120.0,
    interval_s: float = 1.0,
) -> None:
    """Poll until the machine is READY to do work; raise on error/terminal state
    or timeout. Auth/not-found errors are fatal; others are transient booting.

    Readiness is the machine's ``ready`` flag — true only once the guest agent
    is reachable (and any published port accepts). Reaching state ``started`` is
    NOT enough: the guest is still booting, and acting then is the classic
    teardown race (works on a slow cold start, times out on a warm one). Older
    control planes omit ``ready``; there we fall back to the coarse
    ``started``/``running`` state so this never hangs against them."""
    start = time.monotonic()
    deadline = start + timeout_s
    while True:
        m: Optional[dict] = None
        try:
            m = _cloud_fetch(base_url, api_key, "GET", f"/v1/machines/{machine_id}")
        except SmolError as e:
            if e.code in ("UNAUTHORIZED", "NOT_FOUND"):
                raise
            # transient while booting
        m = m or {}
        state = m.get("state")
        # Prefer the unambiguous readiness signal.
        if m.get("ready") is True:
            return
        if state == "error":
            raise SmolError("SMOLVM_ERROR", f"machine {machine_id} entered error state while starting")
        if state in ("stopped", "deleted"):
            message = f"machine {machine_id} entered {state} before becoming ready"
            if state == "stopped":
                message += "; " + _STOPPED_HINT
            raise SmolError("SMOLVM_ERROR", message)
        # Back-compat: `ready` absent entirely → old server, gate on state.
        if "ready" not in m and state in ("started", "running"):
            return
        # A machine with NO published port never flips `ready` on control planes
        # whose readiness gates on a port accepting a connection — it would hang
        # the full timeout on the most basic create (a compute sandbox you only
        # exec into). Confirm the guest agent is reachable directly (a trivial
        # exec) and treat that as ready.
        if (
            state in ("started", "running")
            and not m.get("ports")
            and time.monotonic() - start >= _NO_PORT_READY_PROBE_GRACE_S
            and _agent_reachable(base_url, api_key, machine_id)
        ):
            return
        if time.monotonic() >= deadline:
            raise SmolError("TIMEOUT", f"machine {machine_id} not ready after {timeout_s}s (state={state})")
        time.sleep(interval_s)


# ---------------------------------------------------------------------------
# Factory
# ---------------------------------------------------------------------------
def _cli_config_path() -> str:
    """Path the `smol` CLI persists its config to — `~/.config/smolvm/config.toml`
    on every platform (the CLI uses `home/.config/smolvm`, not XDG or ~/Library)."""
    return os.path.join(os.path.expanduser("~"), ".config", "smolvm", "config.toml")


def _read_cli_cloud_table() -> dict[str, Any]:
    """Best-effort read of the `[cloud]` table the CLI writes on `smol auth login`,
    so an SDK process inherits that session without re-specifying credentials.
    Returns {} on any problem (missing file, no TOML parser, malformed)."""
    try:
        with open(_cli_config_path(), "rb") as f:
            raw = f.read()
    except OSError:
        return {}
    text = raw.decode("utf-8", "replace")
    for mod_name in ("tomllib", "tomli"):  # tomllib is stdlib on 3.11+
        try:
            mod = __import__(mod_name)
        except ModuleNotFoundError:
            continue
        try:
            return mod.loads(text).get("cloud", {}) or {}
        except Exception:  # noqa: BLE001 — malformed file, fall through
            return {}
    # No TOML parser available (Python <3.11 without `tomli`): scan the flat,
    # tool-written `[cloud]` table for the two string keys we need.
    return _scan_cloud_table(text)


def _scan_cloud_table(text: str) -> dict[str, Any]:
    out: dict[str, Any] = {}
    in_cloud = False
    for line in text.splitlines():
        s = line.strip()
        if s.startswith("[") and s.endswith("]"):
            in_cloud = s == "[cloud]"
            continue
        if not in_cloud or "=" not in s or s.startswith("#"):
            continue
        key, _, val = s.partition("=")
        out[key.strip()] = val.strip().strip('"').strip("'")
    return out


def _token_is_expired(expires_at: Any) -> bool:
    """True only when `token_expires_at` parses cleanly AND is in the past.
    Conservative: any parse failure returns False so a valid key is never
    blocked over a formatting quirk."""
    if not expires_at or not isinstance(expires_at, str):
        return False
    try:
        import datetime

        ts = expires_at.replace("Z", "+00:00")
        dt = datetime.datetime.fromisoformat(ts)
        if dt.tzinfo is None:
            dt = dt.replace(tzinfo=datetime.timezone.utc)
        return dt <= datetime.datetime.now(datetime.timezone.utc)
    except Exception:  # noqa: BLE001
        return False


def resolve_network(config: MachineConfig) -> Optional[bool]:
    """The effective network setting for a config.

    `resources.network` is canonical; a top-level `network` is the shape callers
    reach for first. Reading only the canonical one dropped the other in
    silence. `resources.network` still wins when both are present, so no
    existing config changes meaning. Mirrors `resolveNetwork` in the Node SDK.
    """
    r = config.resources
    canonical = r.network if r is not None else None
    return canonical if canonical is not None else config.network


def _cli_session() -> tuple[Optional[str], Optional[str]]:
    """`(api_key, endpoint)` from the CLI's login session, or `(None, None)`.
    An expired access token is treated as absent so the caller surfaces an
    honest "run `smol auth login`" message rather than a raw 401 later."""
    cloud = _read_cli_cloud_table()
    key = cloud.get("api_key")
    if not key or _token_is_expired(cloud.get("token_expires_at")):
        return (None, None)
    return (key, cloud.get("endpoint") or None)


# Shared, accurate guidance for the missing-credential errors below. The old
# text said "run `smol login`" — but that command doesn't exist (it's
# `smol auth login`) and it writes the token to config.toml, which the SDK now
# reads. Point users at the real, working path.
_NO_KEY_HINT = (
    "pass ConnectOptions(api_key=...), set SMOL_CLOUD_TOKEN, or run "
    "`smol auth login` to create a CLI session the SDK reuses"
)


def make_transport(config: MachineConfig, conn: Optional[ConnectOptions] = None) -> Transport:
    conn = conn or ConnectOptions()
    # Only an EXPLICIT credential may select the cloud target. `conn.api_key`
    # and SMOL_CLOUD_TOKEN are deliberate acts by the caller; a CLI session on
    # disk is a side effect of `smol auth login` and must not flip the default
    # away from local. Reading it here is what made every default create on a
    # machine that had ever logged in go to the cloud — and fail outright once
    # that stored key expired.
    explicit_key = conn.api_key or os.environ.get("SMOL_CLOUD_TOKEN")
    use_cloud = conn.target == "cloud" or (conn.target != "local" and bool(explicit_key))

    if use_cloud:
        if config.egress_interceptor is not None or conn.egress_interceptor is not None:
            raise NotSupportedError("egress_interceptor is local-only")
        # Cloud is settled: NOW the CLI's stored login may supply the
        # credential and endpoint, which is the reuse `smol auth login`
        # promises.
        cli_key, cli_url = _cli_session()
        api_key = explicit_key or cli_key or _cli_config_api_key()
        if not api_key:
            raise InvalidConfigError(f"cloud target requires an api_key — {_NO_KEY_HINT}.")
        if not config.image:
            raise InvalidConfigError(
                "cloud target requires an image — pass MachineConfig(image=...)."
            )
        # Host bind-mounts are a local-only concept: a remote machine has no host
        # filesystem to bind. The cloud API has no field for them, so rather than
        # silently dropping them, reject up front. (Cloud persistent storage is
        # `filesystems` and `volumes`, not host mounts.) Published ports, by
        # contrast, ARE a cloud feature — the control plane allocates a node host
        # port for each guest port and routes ingress to it.
        if config.mounts:
            raise NotSupportedError(
                "host mounts are local-only and are not applied on the cloud target; "
                "use filesystems or volumes for persistent storage instead."
            )
        if config.user is not None:
            raise NotSupportedError(
                "a machine-wide user is local-only: the cloud API has no field for it, "
                "so the machine would run as the image's default account; pass the "
                "user per command with ExecOptions(user=...) instead."
            )
        base_url = (conn.base_url or os.environ.get("SMOL_CLOUD_URL") or cli_url or DEFAULT_CLOUD_URL).rstrip("/")
        _remember_retries(base_url, api_key, conn)
        _store_cloud_credentials(base_url, api_key, config.credentials)

        r = config.resources
        resources: dict[str, Any] = {"diskGb": r.storage_gb if r else None}
        if r and r.cpus is not None:
            resources["cpus"] = r.cpus
        if r and r.memory_mb is not None:
            resources["memoryMb"] = r.memory_mb
        if r and r.disk_durability is not None:
            resources["diskDurability"] = r.disk_durability
        body: dict[str, Any] = {
            "name": config.name,
            "source": {"type": "image", "reference": config.image},
            "resources": resources,
            "autoStopSeconds": config.auto_stop_seconds,
            **({"noWorkspace": True} if r and r.no_workspace else {}),
            "ttlSeconds": config.ttl_seconds,
            # Forkable is a CREATE-time property: the control plane persists it and
            # the fork endpoint checks the stored flag, so it MUST be sent here.
            # (The `?forkable=true` start param only affects the boot; without this
            # field the golden is stored non-forkable and every fork() 409s.)
            "forkable": config.forkable,
        }
        if r and (r.allow_cidrs or r.allow_hosts):
            body["network"] = {
                "mode": "allowCidrs",
                "cidrs": r.allow_cidrs or [],
                "hosts": r.allow_hosts or [],
            }
        else:
            network = resolve_network(config)
            if network is True:
                body["network"] = {"mode": "open"}
            elif network is False:
                # The control plane opens egress when `network` is absent, so an
                # explicit "no network" has to be sent as `blocked`.
                body["network"] = {"mode": "blocked"}
        # Publish ports: supply only the guest port; the control plane allocates
        # the node host port (read the allocated hostPort back from the machine
        # info after start). Publishing a port implies the virtio-net backend.
        if config.ports:
            body["ports"] = [{"port": p.guest} for p in config.ports]
        # Machine-level workload env/workdir (the same shape the CLI's deploy
        # sends: env as a plain map). Omitted entirely when unset so the server
        # applies its own defaults.
        if config.env:
            body["env"] = dict(config.env)
        if config.workdir is not None:
            body["workdir"] = config.workdir
        if config.command is not None:
            body["command"] = list(config.command)
        if config.credentials:
            body["credentials"] = [c.name for c in config.credentials]
        if config.labels:
            body["labels"] = dict(config.labels)
        if config.cache_disk is not None:
            body["cacheDisk"] = _cache_disk_body(config.cache_disk)
        if config.filesystems:
            body["remoteMounts"] = [
                {"source": f"fs://{f.name}", "mountPath": f.mount_path, "readonly": f.read_only}
                for f in config.filesystems
            ]
        if config.volumes:
            body["mounts"] = [
                {"volume": v.name, "mountPath": v.mount_path, "readonly": v.read_only}
                for v in config.volumes
            ]

        created = _cloud_fetch(base_url, api_key, "POST", "/v1/machines", json_body=body) or {}
        machine_id = created["id"]
        name = created.get("name") or config.name or machine_id
        # The machine now exists on the cloud. If start/readiness fails, delete it
        # before propagating — otherwise it leaks (and bills) as an orphan.
        # A forkable golden boots with its guest RAM in a cloneable memfd so it
        # can later be forked with Machine.fork (live-RAM CoW, RL rollouts).
        params = {}
        if config.forkable:
            params["forkable"] = "true"
        if config.wait_for_ports:
            params["waitReady"] = "true"
        start_path = f"/v1/machines/{machine_id}/start"
        if params:
            start_path += "?" + urllib.parse.urlencode(params)
        start_error: Optional[str] = None
        try:
            try:
                _cloud_fetch(
                    base_url,
                    api_key,
                    "POST",
                    start_path,
                    timeout=CLOUD_START_TIMEOUT_S,
                )
            except SmolError as e:
                # Best-effort; _wait_for_ready is the gate. Remember the reason so
                # a subsequent readiness failure can surface WHY start failed — the
                # machine record carries no error detail of its own.
                start_error = str(e)
            try:
                if config.wait_for_ports:
                    _wait_for_ready(
                        base_url, api_key, machine_id,
                        timeout_s=config.ready_timeout_seconds,
                    )
                else:
                    _wait_for_execution(
                        CloudTransport(base_url, api_key, machine_id, name),
                        config.ready_timeout_seconds,
                    )
            except SmolError as e:
                if start_error is not None:
                    raise SmolError(e.code, f"{e} (start failed: {start_error})") from e
                raise
        except BaseException:
            try:
                _cloud_fetch(base_url, api_key, "DELETE", f"/v1/machines/{machine_id}")
            except Exception:  # noqa: BLE001 - cleanup is best-effort; surface the original error
                pass
            raise
        return CloudTransport(base_url, api_key, machine_id, name)

    # Local embedded engine. Image machines launch their default workload before
    # create returns, with env/workdir applied just like the cloud target.
    binding = config.egress_interceptor or conn.egress_interceptor
    if binding is not None and config.forkable:
        raise InvalidConfigError("egress_interceptor cannot be combined with branchable machines")
    native = _load_native()
    name = config.name or _generate_name()
    transport: Optional[LocalTransport] = None
    try:
        native_config = _native_config(name, config)
        if config.image is not None and config.image.endswith(".smolmachine"):
            # A packed machine (as `smolvm machine create --from`): the pack
            # supplies defaults and this config overrides them, by the engine's
            # rules for every creation path, so an option is applied or refused
            # by name, never dropped.
            inner = native.Machine.create_from_pack(name, os.path.abspath(config.image), native_config)
        else:
            inner = native.Machine(native_config)
        # A detached machine is meant to outlive this process, so the exit
        # hook that stops this process's machines leaves it running.
        transport = LocalTransport(inner, cleanup_on_exit=not config.detach, interceptor=binding)
        # A forkable golden boots with memfd-backed guest RAM + a control socket
        # so it can be cloned with Machine.fork (local live-RAM fork).
        if config.forkable:
            inner.start_forkable()
        else:
            if binding is None:
                inner.start()
            else:
                inner.start(binding.address, binding.token)
        if config.wait_for_ports:
            transport.wait_until_ready(config.ready_timeout_seconds)
        else:
            _wait_for_execution(transport, config.ready_timeout_seconds)
        return transport
    except BaseException as e:
        if transport is not None:
            try:
                transport.delete()
            except Exception:  # noqa: BLE001 - preserve the start/readiness failure
                pass
        if isinstance(e, Exception):
            raise wrap_native_error(e) from e
        raise


def _wait_for_execution(transport: Transport, timeout_s: float) -> None:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        try:
            result = transport.exec(["/bin/sh", "-c", "true"], ExecOptions(timeout=2))
            if result.exit_code == 0:
                return
        except SmolError as error:
            if error.code in {"AUTH", "UNAUTHORIZED", "FORBIDDEN", "NOT_FOUND"}:
                raise
        time.sleep(min(0.2, max(0, deadline - time.monotonic())))
    raise SmolError("TIMEOUT", "guest execution did not become ready before the deadline")


def _cloud_sizes(resources: Optional[dict]) -> "Optional[MachineSizes]":
    if not resources or resources.get("cpus") is None or resources.get("memoryMb") is None:
        return None
    return MachineSizes(
        cpus=resources["cpus"],
        memory_mib=resources["memoryMb"],
        storage_gib=resources.get("diskGb") or 20,
    )


def open_transport(machine_id: str, conn: Optional[ConnectOptions] = None) -> Transport:
    """A handle to an existing machine that does not start it or wait for it.

    * local: by name; raises ``NOT_FOUND`` when no machine has that name.
    * cloud: by id, as :func:`connect_transport` (which does not wait there).
    """
    conn = conn or ConnectOptions()
    explicit_key = conn.api_key or os.environ.get("SMOL_CLOUD_TOKEN")
    use_cloud = conn.target == "cloud" or (conn.target != "local" and bool(explicit_key))
    if not use_cloud:
        try:
            inner = _load_native().Machine.open(machine_id)
        except Exception as e:  # noqa: BLE001 - native errors carry typed codes
            raise wrap_native_error(e) from e
        return LocalTransport(inner, cleanup_on_exit=False)
    return connect_transport(machine_id, conn)


def delete_machine_transport(
    machine_id: str, conn: Optional[ConnectOptions] = None, drain_secs: Optional[float] = None
) -> None:
    """Delete a machine by name or id without a handle and without booting
    it. Deleting one that does not exist succeeds."""
    conn = conn or ConnectOptions()
    explicit_key = conn.api_key or os.environ.get("SMOL_CLOUD_TOKEN")
    use_cloud = conn.target == "cloud" or (conn.target != "local" and bool(explicit_key))
    if not use_cloud:
        try:
            _load_native().Machine.delete_by_name(machine_id, drain_secs)
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e
        return
    _refuse_cloud_stop_options(drain_secs, None)
    open_transport(machine_id, conn).delete()


def connect_transport(machine_id: str, conn: Optional[ConnectOptions] = None) -> Transport:
    """Attach to an EXISTING machine without creating a new one — to drive a
    machine made elsewhere (another process, the console, the REST API).

    * local: re-opens a persisted machine by NAME, starting it if stopped.
    * cloud: looks up the machine by id (raises NOT_FOUND otherwise).
    """
    conn = conn or ConnectOptions()
    # Only an EXPLICIT credential may select the cloud target. `conn.api_key`
    # and SMOL_CLOUD_TOKEN are deliberate acts by the caller; a CLI session on
    # disk is a side effect of `smol auth login` and must not flip the default
    # away from local. Reading it here is what made every default create on a
    # machine that had ever logged in go to the cloud — and fail outright once
    # that stored key expired.
    explicit_key = conn.api_key or os.environ.get("SMOL_CLOUD_TOKEN")
    use_cloud = conn.target == "cloud" or (conn.target != "local" and bool(explicit_key))
    if not use_cloud:
        # Local: start-or-reconnect to the named machine via the native engine.
        native = _load_native()
        try:
            # Connecting borrows an existing machine. The caller may still
            # stop/delete it explicitly, but interpreter shutdown must not stop
            # a durable checkpoint owned by another process or controller.
            binding = conn.egress_interceptor
            inner = (
                native.Machine.connect(machine_id, binding.address, binding.token)
                if binding else native.Machine.connect(machine_id)
            )
            transport = LocalTransport(inner, cleanup_on_exit=False, interceptor=binding)
            # Frozen and durably paused machines are not agent-ready. A paused
            # machine must be resumed explicitly before it can serve work.
            if transport.state() not in ("frozen", "paused", "pausing"):
                if conn.wait_for_ports:
                    transport.wait_until_ready()
                else:
                    # Management and cleanup can precede the workload listener
                    # startup (or follow its shutdown). Wait only for guest exec.
                    _wait_for_execution(transport, 120.0)
            return transport
        except Exception as e:  # noqa: BLE001
            raise wrap_native_error(e) from e
    if conn.egress_interceptor is not None:
        raise NotSupportedError("egress_interceptor is local-only")
    if not conn.wait_for_ports:
        raise NotSupportedError("wait_for_ports=False is local-only")
    # As in make_transport: the CLI-login fallback applies only once the cloud
    # target is already selected.
    cli_key, cli_url = _cli_session()
    api_key = explicit_key or cli_key or _cli_config_api_key()
    if not api_key:
        raise InvalidConfigError(f"connect requires an api_key — {_NO_KEY_HINT}.")
    base_url = (conn.base_url or os.environ.get("SMOL_CLOUD_URL") or cli_url or DEFAULT_CLOUD_URL).rstrip("/")
    _remember_retries(base_url, api_key, conn)
    # Resolve like the CLI does: try the id path first, and when that 404s,
    # list machines and match by NAME. `machine.name` returns the human name,
    # so `Machine.connect(other.name)` — the natural composition of this API —
    # must work, not just the raw `mach-…` id.
    try:
        m = _cloud_fetch(base_url, api_key, "GET", f"/v1/machines/{machine_id}") or {}
    except SmolError as e:
        if "404" not in str(e):
            raise
        listed = _cloud_fetch(base_url, api_key, "GET", "/v1/machines") or {}
        machines = listed.get("machines", listed) if isinstance(listed, dict) else listed
        hit = next(
            (x for x in (machines or []) if x.get("name") == machine_id or x.get("id") == machine_id),
            None,
        )
        if hit is None:
            raise
        m = hit
    return CloudTransport(base_url, api_key, str(m.get("id", machine_id)), str(m.get("name", machine_id)))


_UPLOAD_PARALLELISM = 4
_UPLOAD_PART_ATTEMPTS = 4


class _PartReader:
    """Reads one slice of a file for an upload request, counting bytes sent."""

    def __init__(self, path: str, start: int, length: int, on_read: Callable[[int], None]):
        self._file = open(path, "rb")
        self._file.seek(start)
        self._left = length
        self._on_read = on_read

    def read(self, size: int = -1) -> bytes:
        if self._left <= 0:
            return b""
        if size < 0 or size > self._left:
            size = self._left
        chunk = self._file.read(size)
        self._left -= len(chunk)
        self._on_read(len(chunk))
        return chunk

    def close(self) -> None:
        self._file.close()


def _put_part(url: str, path: str, start: int, length: int, on_read: Callable[[int], None]) -> None:
    reader = _PartReader(path, start, length, on_read)
    try:
        req = urllib.request.Request(
            url, data=reader, method="PUT", headers={"content-length": str(length)}
        )
        with urllib.request.urlopen(req, timeout=6 * 60 * 60) as resp:
            resp.read()
    except urllib.error.HTTPError as e:
        body = e.read().decode(errors="replace")[:300]
        raise SmolError("CONNECTION", f"upload part at byte {start} failed: {e.code} {body}") from e
    except urllib.error.URLError as e:
        raise SmolError("CONNECTION", f"upload part at byte {start} failed: {e.reason}") from e
    finally:
        reader.close()


def _cloud_upload_checkpoint(
    base_url: str,
    api_key: str,
    path: str,
    on_progress: Optional[Callable[[int, int], None]] = None,
) -> dict:
    """Upload a checkpoint file straight to object storage in parallel parts,
    then have the control plane read its manifest and make it restorable."""
    size = os.path.getsize(path)
    upload = _cloud_fetch(base_url, api_key, "POST", "/v1/checkpoints", json_body={"sizeBytes": size})
    urls = upload["uploadUrls"]
    part_size = int(upload["partSizeBytes"])
    sent = [0] * len(urls)
    lock = threading.Lock()
    errors: list = []
    next_part = [0]

    def worker() -> None:
        while True:
            with lock:
                if errors or next_part[0] >= len(urls):
                    return
                part = next_part[0]
                next_part[0] += 1
            start = part * part_size
            length = min(part_size, size - start)
            for attempt in range(_UPLOAD_PART_ATTEMPTS):
                sent[part] = 0

                def count(n: int, part: int = part) -> None:
                    sent[part] += n

                try:
                    _put_part(urls[part], path, start, length, count)
                    break
                except Exception as e:  # noqa: BLE001 - retried, then surfaced
                    if attempt + 1 >= _UPLOAD_PART_ATTEMPTS:
                        with lock:
                            errors.append(e)
                        return
                    time.sleep(2 * 2**attempt)

    threads = [threading.Thread(target=worker, daemon=True) for _ in range(min(_UPLOAD_PARALLELISM, len(urls)))]
    for t in threads:
        t.start()
    while any(t.is_alive() for t in threads):
        if on_progress is not None:
            on_progress(min(sum(sent), size), size)
        time.sleep(0.25)
    if errors:
        raise errors[0]
    if on_progress is not None:
        on_progress(size, size)
    checkpoint_id = quote(str(upload["checkpoint"]["id"]), safe="")
    return _cloud_fetch(
        base_url, api_key, "POST", f"/v1/checkpoints/{checkpoint_id}/complete", timeout=30 * 60
    )


def _cloud_credentials(conn: ConnectOptions, operation: str) -> tuple:
    explicit_key = conn.api_key or os.environ.get("SMOL_CLOUD_TOKEN")
    cli_key, cli_url = _cli_session()
    api_key = explicit_key or cli_key or _cli_config_api_key()
    if not api_key:
        raise InvalidConfigError(f"{operation} requires an api_key — {_NO_KEY_HINT}.")
    base_url = (
        conn.base_url or os.environ.get("SMOL_CLOUD_URL") or cli_url or DEFAULT_CLOUD_URL
    ).rstrip("/")
    _remember_retries(base_url, api_key, conn)
    return base_url, api_key


def _cache_disk_body(ref: CacheDiskRef) -> dict[str, Any]:
    body: dict[str, Any] = {"cache": ref.cache}
    if ref.version is not None:
        body["version"] = ref.version
    if ref.mount_path is not None:
        body["mountPath"] = ref.mount_path
    if ref.slot:
        body["slot"] = True
    return body


def _cache_disk_version_from(r: dict[str, Any]) -> CacheDiskVersion:
    return CacheDiskVersion(
        version=int(r.get("version", 0)),
        size_bytes=int(r.get("sizeBytes", 0)),
        sha256=str(r.get("sha256", "")),
        created_at=str(r.get("createdAt", "")),
        source_machine_id=r.get("sourceMachineId"),
    )


def _cache_disk_from(r: dict[str, Any]) -> CacheDiskInfo:
    return CacheDiskInfo(
        id=str(r.get("id", "")),
        name=str(r.get("name", "")),
        size_gb=int(r.get("sizeGb", 0)),
        mount_path=str(r.get("mountPath", "")),
        latest_version=int(r.get("latestVersion", 0)),
        versions=[_cache_disk_version_from(v) for v in r.get("versions") or []],
        created_at=str(r.get("createdAt", "")),
    )


def create_cache_disk(
    name: str,
    size_gb: Optional[int] = None,
    mount_path: Optional[str] = None,
    conn: Optional[ConnectOptions] = None,
) -> CacheDiskInfo:
    """Create a cache disk; its version 0 is an empty filesystem. Cloud only."""
    base_url, api_key = _cloud_credentials(conn or ConnectOptions(target="cloud"), "CacheDisk.create")
    body: dict[str, Any] = {"name": name}
    if size_gb is not None:
        body["sizeGb"] = size_gb
    if mount_path is not None:
        body["mountPath"] = mount_path
    return _cache_disk_from(_cloud_fetch(base_url, api_key, "POST", "/v1/cache-disks", json_body=body) or {})


def list_cache_disks(conn: Optional[ConnectOptions] = None) -> list[CacheDiskInfo]:
    """Every cache disk in the account, versions newest first. Cloud only."""
    base_url, api_key = _cloud_credentials(conn or ConnectOptions(target="cloud"), "CacheDisk.list")
    r = _cloud_fetch(base_url, api_key, "GET", "/v1/cache-disks") or {}
    return [_cache_disk_from(d) for d in r.get("cacheDisks") or []]


def get_cache_disk(id_or_name: str, conn: Optional[ConnectOptions] = None) -> CacheDiskInfo:
    """One cache disk by id or name. Cloud only."""
    base_url, api_key = _cloud_credentials(conn or ConnectOptions(target="cloud"), "CacheDisk.get")
    return _cache_disk_from(
        _cloud_fetch(base_url, api_key, "GET", f"/v1/cache-disks/{quote(id_or_name, safe='')}") or {}
    )


def delete_cache_disk(id_or_name: str, conn: Optional[ConnectOptions] = None) -> None:
    """Delete a cache disk and all its versions; refused while a machine uses it. Cloud only."""
    base_url, api_key = _cloud_credentials(conn or ConnectOptions(target="cloud"), "CacheDisk.delete")
    _cloud_fetch(base_url, api_key, "DELETE", f"/v1/cache-disks/{quote(id_or_name, safe='')}")


def create_filesystem(name: str, single_writer: bool = False, conn: Optional[ConnectOptions] = None) -> None:
    """Create an empty filesystem. Cloud only."""
    base_url, api_key = _cloud_credentials(conn or ConnectOptions(target="cloud"), "Filesystem.create")
    _cloud_fetch(
        base_url, api_key, "POST", "/v1/filesystems", json_body={"name": name, "shared": not single_writer}
    )


def list_filesystems(conn: Optional[ConnectOptions] = None) -> list[FilesystemInfo]:
    """Every filesystem in the account. Cloud only."""
    base_url, api_key = _cloud_credentials(conn or ConnectOptions(target="cloud"), "Filesystem.list")
    return [
        FilesystemInfo(
            name=str(f.get("name", "")),
            stored_bytes=int(f.get("storedBytes", 0)),
            retention_days=int(f.get("retentionDays", 0)),
            shared=bool(f.get("shared", False)),
        )
        for f in _cloud_fetch(base_url, api_key, "GET", "/v1/filesystems") or []
    ]


def delete_filesystem(name: str, force: bool = False, conn: Optional[ConnectOptions] = None) -> None:
    """Delete a filesystem and its files. Cloud only."""
    base_url, api_key = _cloud_credentials(conn or ConnectOptions(target="cloud"), "Filesystem.delete")
    query = "?force=true" if force else ""
    # Once: a repeat could delete a filesystem made again under the name.
    _cloud_fetch(base_url, api_key, "DELETE", f"/v1/filesystems/{quote(name, safe='')}{query}", once=True)


def _volume_from(r: dict[str, Any]) -> VolumeInfo:
    return VolumeInfo(
        id=str(r.get("id", "")),
        name=str(r.get("name", "")),
        size_gb=int(r.get("sizeGb", 0)),
        status=str(r.get("status", "")),
        durability=str(r.get("durability", "")),
        created_at=str(r.get("createdAt", "")),
        machine_id=r.get("machineId"),
    )


def create_volume(name: str, size_gb: int, conn: Optional[ConnectOptions] = None) -> VolumeInfo:
    """Create an empty volume. Cloud only."""
    base_url, api_key = _cloud_credentials(conn or ConnectOptions(target="cloud"), "Volume.create")
    # Named, so a service without durable volumes refuses rather than handing
    # back one that is lost with its host.
    body = {"name": name, "sizeGb": size_gb, "backend": "mighty"}
    return _volume_from(_cloud_fetch(base_url, api_key, "POST", "/v1/volumes", json_body=body) or {})


def list_volumes(conn: Optional[ConnectOptions] = None) -> list[VolumeInfo]:
    """Every volume in the account. Cloud only."""
    base_url, api_key = _cloud_credentials(conn or ConnectOptions(target="cloud"), "Volume.list")
    return [_volume_from(v) for v in _cloud_fetch(base_url, api_key, "GET", "/v1/volumes") or []]


def get_volume(volume_id: str, conn: Optional[ConnectOptions] = None) -> VolumeInfo:
    """One volume by id. Cloud only."""
    base_url, api_key = _cloud_credentials(conn or ConnectOptions(target="cloud"), "Volume.get")
    return _volume_from(
        _cloud_fetch(base_url, api_key, "GET", f"/v1/volumes/{quote(volume_id, safe='')}") or {}
    )


def delete_volume(volume_id: str, conn: Optional[ConnectOptions] = None) -> None:
    """Delete a volume and its data by id. Cloud only."""
    base_url, api_key = _cloud_credentials(conn or ConnectOptions(target="cloud"), "Volume.delete")
    _cloud_fetch(base_url, api_key, "DELETE", f"/v1/volumes/{quote(volume_id, safe='')}")


def upload_checkpoint(
    path: str,
    conn: Optional[ConnectOptions] = None,
    on_progress: Optional[Callable[[int, int], None]] = None,
) -> dict:
    """Upload a ``.checkpoint`` file taken on this computer so it can be
    restored in the cloud. Returns the checkpoint as the cloud describes it."""
    base_url, api_key = _cloud_credentials(conn or ConnectOptions(target="cloud"), "upload_checkpoint")
    return _cloud_upload_checkpoint(base_url, api_key, os.path.abspath(os.fspath(path)), on_progress)


def list_machines_transport(
    conn: Optional[ConnectOptions] = None, labels: Optional[dict[str, str]] = None
) -> list[MachineSummary]:
    """Every machine on the chosen target, optionally filtered by labels.

    Local listing reads the shared embedded-engine database without starting
    machines. A malformed cloud response raises instead of appearing empty.
    """
    conn = conn or ConnectOptions(target="cloud")
    if conn.target == "local":
        from datetime import datetime, timezone

        try:
            records = _load_native().Machine.list()
        except Exception as e:  # noqa: BLE001 - native errors carry typed codes
            raise wrap_native_error(e) from e
        machines = [
            MachineSummary(
                id=m.name,
                name=m.name,
                state=m.state,
                labels=dict(m.labels),
                image=m.image,
                persistent=m.persistent,
                detached=m.detached,
                branchable=m.branchable,
                created_at=datetime.fromtimestamp(m.created_at, timezone.utc).isoformat(),
                pid=m.pid,
                resources=MachineSizes(cpus=m.cpus, memory_mib=m.memory_mib, storage_gib=m.storage_gib),
                ports=_ports_from_native(list(m.ports)),
            )
            for m in records
        ]
        want = (labels or {}).items()
        return [m for m in machines if all(m.labels.get(k) == v for k, v in want)]
    base_url, api_key = _cloud_credentials(conn, "list")
    query = "&".join(f"label={quote(f'{k}={v}', safe='')}" for k, v in (labels or {}).items())
    listed = _cloud_fetch(base_url, api_key, "GET", f"/v1/machines{'?' + query if query else ''}")
    rows = listed if isinstance(listed, list) else (listed or {}).get("machines") if isinstance(listed, dict) else None
    if not isinstance(rows, list):
        raise SmolError("SMOLVM_ERROR", f"cloud GET /v1/machines at {base_url} did not return a machine list")
    out = []
    for m in rows:
        source = m.get("source") or {}
        out.append(
            MachineSummary(
                id=m["id"],
                name=m.get("name") or m["id"],
                state=m.get("state", "unknown"),
                labels=dict(m.get("labels") or {}),
                image=source.get("reference") if source.get("type") == "image" else None,
                persistent=not m.get("ephemeral", False),
                branchable=bool(m.get("branchable", m.get("forkable", False))),
                created_at=m.get("createdAt"),
                resources=_cloud_sizes(m.get("resources")),
                ports=[
                    PublishedPort(
                        guest=p["port"],
                        host=p.get("hostPort"),
                        protocol="udp" if p.get("protocol") == "udp" else "tcp",
                    )
                    for p in (m.get("ports") or [])
                    if "port" in p
                ]
                if m.get("ports") is not None
                else None,
            )
        )
    # Backstop for a control plane that ignores the label filter.
    want = (labels or {}).items()
    return [m for m in out if all(m.labels.get(k) == v for k, v in want)]


def delete_checkpoint_transport(checkpoint_id: str, conn: Optional[ConnectOptions] = None) -> None:
    """Delete one local checkpoint artifact or durable cloud checkpoint."""
    if not checkpoint_id:
        raise InvalidConfigError("checkpoint id is required.")
    if conn is None:
        local_path = os.fspath(checkpoint_id)
        looks_local = (
            os.path.isfile(local_path)
            or local_path.endswith(".smolcheckpoint")
            or os.path.isabs(local_path)
            or os.path.dirname(local_path) != ""
        )
        conn = ConnectOptions(target="local" if looks_local else "cloud")
    explicit_key = conn.api_key or os.environ.get("SMOL_CLOUD_TOKEN")
    use_cloud = conn.target == "cloud" or (conn.target != "local" and bool(explicit_key))
    if not use_cloud:
        try:
            os.remove(os.fspath(checkpoint_id))
        except FileNotFoundError:
            raise SmolError("NOT_FOUND", f"no checkpoint at {checkpoint_id}") from None
        return
    base_url, api_key = _cloud_credentials(conn, "delete_checkpoint")
    _cloud_fetch(base_url, api_key, "DELETE", f"/v1/checkpoints/{quote(checkpoint_id, safe='')}")


def restore_checkpoint_transport(
    checkpoint_id: str,
    name: str,
    conn: Optional[ConnectOptions] = None,
    network: Optional[bool] = None,
    cache_disk: Optional[CacheDiskRef] = None,
) -> Transport:
    """Restore one local artifact or durable cloud checkpoint and return it ready.

    With a cloud target, a checkpoint file on this computer is uploaded first.
    ``network`` opens or blocks a cloud machine's network (blocked when unset).
    ``cache_disk`` mounts that cache in the slot the checkpoint's machine was
    created with, in place of the cache it was captured with.
    """
    if not checkpoint_id or not name:
        raise InvalidConfigError("checkpoint id and restored machine name are required.")
    if conn is None:
        local_path = os.fspath(checkpoint_id)
        looks_local = (
            os.path.isfile(local_path)
            or local_path.endswith(".smolcheckpoint")
            or os.path.isabs(local_path)
            or os.path.dirname(local_path) != ""
        )
        conn = ConnectOptions(target="local" if looks_local else "cloud")
    explicit_key = conn.api_key or os.environ.get("SMOL_CLOUD_TOKEN")
    use_cloud = conn.target == "cloud" or (conn.target != "local" and bool(explicit_key))
    if not use_cloud:
        if cache_disk is not None:
            raise InvalidConfigError("cache_disk is cloud-only; a local restore has no cache slot.")
        native = _load_native()
        path = os.path.abspath(os.fspath(checkpoint_id))
        transport: Optional[LocalTransport] = None
        try:
            transport = LocalTransport(
                native.Machine.restore_checkpoint(name, path)
            )
            transport.start()
            return transport
        except BaseException as e:
            if transport is not None:
                try:
                    transport.delete()
                except Exception:  # noqa: BLE001 - preserve restore failure
                    pass
            if isinstance(e, Exception):
                raise wrap_native_error(e) from e
            raise
    base_url, api_key = _cloud_credentials(conn, "restore_checkpoint")
    if os.path.isfile(os.fspath(checkpoint_id)):
        uploaded = _cloud_upload_checkpoint(base_url, api_key, os.path.abspath(os.fspath(checkpoint_id)))
        checkpoint_id = str(uploaded["id"])
    checkpoint_path = quote(checkpoint_id, safe="")
    body: dict = {"name": name}
    if network is not None:
        body["network"] = {"mode": "open" if network else "blocked"}
    if cache_disk is not None:
        body["cacheDisk"] = _cache_disk_body(cache_disk)
    created = _cloud_fetch(
        base_url,
        api_key,
        "POST",
        f"/v1/checkpoints/{checkpoint_path}/restore",
        json_body=body,
    ) or {}
    machine_id = str(created["id"])
    try:
        _cloud_fetch(
            base_url,
            api_key,
            "POST",
            f"/v1/machines/{machine_id}/start{_WAIT_READY}",
            timeout=30 * 60,
        )
        _wait_for_ready(base_url, api_key, machine_id)
    except BaseException:
        try:
            _cloud_fetch(base_url, api_key, "DELETE", f"/v1/machines/{machine_id}")
        except Exception:  # noqa: BLE001 - preserve the restore failure
            pass
        raise
    return CloudTransport(
        base_url,
        api_key,
        machine_id,
        str(created.get("name") or name),
    )


def _generate_name() -> str:
    import secrets

    return f"smol-{secrets.token_hex(4)}"


# An outbound network policy: "allow-all", "deny-all", or a mapping with
# "allow_hosts" (exact names, or "*.domain" for subdomains only) and
# "allow_cidrs". An allow list that names nothing allows nothing.
NetworkPolicy = Union[str, Mapping[str, Sequence[str]]]


def _allow_lists(policy: Any) -> "tuple[list[str], list[str]]":
    if not isinstance(policy, Mapping):
        raise InvalidConfigError(
            'network policy must be "allow-all", "deny-all" or {"allow_hosts": [...], "allow_cidrs": [...]}'
        )
    unknown = set(policy) - {"allow_hosts", "allow_cidrs"}
    if unknown:
        raise InvalidConfigError(f"unknown network policy keys: {sorted(unknown)}")
    return list(policy.get("allow_cidrs") or []), list(policy.get("allow_hosts") or [])


def egress_policy(policy: Any) -> "tuple[bool, list[str], list[str]]":
    """The local engine's form of a network policy: (network, cidrs, hosts)."""
    if policy == "allow-all":
        return True, [], []
    # Loopback only keeps the network device a checkpointed machine expects,
    # unlike turning networking off.
    if policy == "deny-all":
        return True, ["127.0.0.0/8", "::1/128"], []
    cidrs, hosts = _allow_lists(policy)
    if not cidrs and not hosts:
        return egress_policy("deny-all")
    return True, cidrs, hosts


def cloud_network(policy: Any) -> "dict[str, Any]":
    """The cloud API's form of a network policy."""
    if policy == "allow-all":
        return {"mode": "open"}
    if policy == "deny-all":
        return {"mode": "blocked"}
    cidrs, hosts = _allow_lists(policy)
    if not cidrs and not hosts:
        return {"mode": "blocked"}
    return {"mode": "allowCidrs", "cidrs": cidrs, "hosts": hosts}

