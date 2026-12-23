"""Public types for the ``smol`` SDK — backend-agnostic, mirroring ``types.ts``."""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, Callable, Literal, Optional

__all__ = [
    "ResourceSpec",
    "MountSpec",
    "PortSpec",
    "MachineConfig",
    "EgressInterceptor",
    "ExecOptions",
    "ExecResult",
    "ImageInfo",
    "ConnectOptions",
    "MachineState",
    "MachineUsageReport",
    "PortableCheckpointInfo",
    "MachineResources",
    "PortEndpoint",
]

# Lifecycle state. Cloud "started" means the VM process launched, not that the
# guest agent or workload is ready; use ready()/wait_until_ready() before work.
MachineState = str  # "created" | "started" | "running" | "stopped"


@dataclass
class ResourceSpec:
    cpus: Optional[int] = None
    """Number of vCPUs."""
    memory_mb: Optional[int] = None
    """Memory in MB."""
    network: Optional[bool] = None
    """Enable unrestricted outbound network access (TSI). Default: False. To
    allow only specific destinations, set ``allow_hosts`` or ``allow_cidrs``
    instead of this flag; either one enables networking scoped to its list."""
    allow_cidrs: Optional[list[str]] = None
    """Scope egress to these CIDR ranges. Setting this (or allow_hosts) enables
    networking and restricts it to the listed CIDRs. Enforced on both the local
    and cloud targets."""
    allow_hosts: Optional[list[str]] = None
    """Scope egress to these hostnames and their subdomains (e.g.
    api.anthropic.com). Setting this (or allow_cidrs) enables networking and
    restricts it to the listed hosts; names are enforced at DNS inside the
    machine, so a host served from another domain (a CDN) needs its own entry.
    Enforced on both the local and cloud targets."""
    storage_gb: Optional[int] = None
    """Storage disk size in GB."""
    overlay_gb: Optional[int] = None
    """Overlay disk size in GB."""
    gpu: Optional[bool] = None
    """Enable GPU acceleration (virtio-gpu/venus). Local target only. Default: False."""
    gpu_vram_mib: Optional[int] = None
    """GPU VRAM in MiB (default: engine default when GPU is enabled). Local target only."""
    disk_durability: Optional[str] = None
    """``"full"`` (default): a guest ``fsync`` waits for the host's disk.
    ``"deferred"``: guest writes reach the host's disk on the host's schedule, so
    fsync-heavy work such as database commits runs far faster (Postgres commits
    about 19x on Linux), and a crash of the host, not of the machine, can lose
    the most recent writes. Local and cloud targets."""
    cuda: Optional[bool] = None
    """Run the guest's unmodified CUDA/PyTorch code on the host's NVIDIA GPU by
    remoting CUDA Driver-API calls to the host over vsock (distinct from ``gpu``,
    which is Vulkan; no CUDA toolkit needed in the image). Local target only."""
    no_workspace: Optional[bool] = None
    """Leave ``/workspace`` to the image: no storage-disk workspace is bound
    there and no ``/workspace`` link is made, for a tool that manages
    ``/workspace`` itself (syncs a folder into it or mounts its own disk there).
    Local and cloud targets (cloud needs a control plane with workspace-less
    create). Default: False."""


@dataclass
class MountSpec:
    source: str
    """Absolute path on the host."""
    target: str
    """Absolute path inside the machine."""
    read_only: bool = False
    """Mount read-only. Default: False (writable), matching the ``smol -v`` CLI."""
    readonly: Optional[bool] = None
    """Deprecated alias for :attr:`read_only`; kept for backwards compatibility."""
    staged: bool = False
    """Use a guest-local working copy and copy changes back on :meth:`Machine.sync`,
    graceful stop, or delete. Local only; incompatible with read-only mode."""

    @property
    def effective_read_only(self) -> bool:
        """Resolve the read-only flag, preferring the deprecated ``readonly``
        alias when explicitly set, else ``read_only``."""
        return self.readonly if self.readonly is not None else self.read_only


@dataclass
class PortSpec:
    """Host/guest port mapping. On cloud, readiness includes the published
    guest port accepting connections."""

    host: int
    guest: int


@dataclass
class EgressInterceptor:
    """Per-launch trusted host egress service. Keep the token out of logs and files."""

    address: str
    token: str = field(repr=False)


@dataclass
class CredentialSpec:
    """A credential the workload uses without ever seeing it, like the CLI's
    ``--credential``. The guest variable ``env_var`` holds a placeholder; the
    real value is substituted only in the headers of HTTPS requests to
    ``hosts``, so no other destination can receive it."""

    name: str
    """Binding name: 1-64 lowercase letters, digits, ``-`` and ``_``. On the
    cloud it names the credential stored for your account."""
    env_var: str
    """Guest environment variable that holds the placeholder."""
    hosts: list[str]
    """Exact host names the value may be sent to. No wildcards: list each
    subdomain."""
    value: Optional[str] = field(default=None, repr=False)
    """The real value. Locally it is held in this process's memory only;
    when omitted, this process's own ``env_var`` is read at each start. On the
    cloud it is stored sealed under ``name``; when omitted, the credential
    already stored under ``name`` is used."""
    methods: Optional[list[str]] = None
    """HTTP methods the value may be used with, e.g. ``["GET", "HEAD"]`` for a
    read-only token. Every method when omitted (local)."""


@dataclass
class MachineConfig:
    """Configuration for creating a machine."""

    name: Optional[str] = None
    egress_interceptor: Optional[EgressInterceptor] = field(default=None, repr=False)
    """Machine name (auto-generated if omitted)."""
    image: Optional[str] = None
    """Base image. Required for the cloud target; optional for local."""
    labels: Optional[dict[str, str]] = None
    """Caller metadata for finding the machine again with :meth:`Machine.list`."""
    command: Optional[list[str]] = None
    """Workload argv overriding the image entrypoint/CMD."""
    mounts: Optional[list[MountSpec]] = None
    ports: Optional[list[PortSpec]] = None
    resources: Optional[ResourceSpec] = None
    network: Optional[bool] = None
    """Give the guest network access. :attr:`ResourceSpec.network` is canonical;
    this is the shape callers reach for first (and the one the Node SDK already
    accepts). Reading only the canonical one meant this was dropped in silence,
    so a config that plainly asked for network produced a machine without it —
    and an image pull then failed with an unreachable-network error that reads
    like a broken VM. ``resources.network`` still wins when both are given, so
    no existing config changes meaning. For an allowlist rather than open
    access, set ``resources.allow_hosts`` or ``resources.allow_cidrs``."""
    persistent: bool = False
    """Keep the machine record after the process exits (local), so a later
    process can :meth:`Machine.connect` to it. The VM itself still shuts down
    when this process exits (cleanly, so what it wrote is kept) unless
    :attr:`detach` is set; ``connect`` boots it again."""
    detach: bool = False
    """Keep the VM running after this process exits or crashes (local). Its
    boot process stops watching this one, and the machine remembers it, so
    later starts are detached too. A later process reattaches with
    :meth:`Machine.connect`; stop or delete it when done. Cloud machines always
    outlive the process that made them."""
    auto_stop_seconds: Optional[int] = None
    """Auto-stop after N idle seconds (cloud)."""
    ttl_seconds: Optional[int] = None
    """Delete after N seconds (cloud)."""
    ready_timeout_seconds: float = 120.0
    """Maximum time creation waits for the guest and published services to
    become ready. Increase this for large images or heavily prepared sandbox
    workloads; the default preserves the SDK's existing two-minute behavior."""
    wait_for_ports: bool = True
    """Wait for published services at creation. Set false when installing a
    service through exec after boot; creation still verifies guest execution."""
    branchable: Optional[bool] = None
    """Start as a live-RAM branch source so the machine can produce independent
    copy-on-write children with :meth:`Machine.branch`."""
    forkable: bool = False
    """Deprecated alias for :attr:`branchable`."""
    checkpoint: bool = False
    """Deprecated alias for :attr:`branchable`; checkpoints are durable artifacts."""
    env: Optional[dict[str, str]] = None
    """Environment variables for the image workload launched at create."""
    credentials: Optional[list[CredentialSpec]] = None
    """Credentials the workload uses without seeing them. Implies network
    access. See :class:`CredentialSpec`."""
    cache_disk: Optional["CacheDiskRef"] = None
    """Start from a published version of one of your cache disks, mounted at
    its mount path (or ``mount_path``) through the machine's own copy-on-write
    layer. Cloud only. See :class:`smol.CacheDisk`."""
    filesystems: Optional[list["FilesystemMount"]] = None
    """Filesystems of your account to mount. Cloud only; the machine needs open
    network access and cannot be branched or paused. See
    :class:`smol.Filesystem`."""
    volumes: Optional[list["VolumeMount"]] = None
    """Volumes of your account to attach. Cloud only. See :class:`smol.Volume`."""
    workdir: Optional[str] = None
    """Working directory for the image workload, set at create. Overrides the
    image's own workdir."""
    user: Optional[str] = None
    """Run the workload as this user: a name from the image or a numeric
    ``uid[:gid]``. Overrides the image's USER, so a workload can match the owner
    of a mounted host directory."""

    def __post_init__(self) -> None:
        # Native/cloud transports retain the compatibility `forkable` field.
        if self.branchable is not None:
            self.forkable = self.branchable
        elif self.checkpoint:
            self.forkable = True
        # A str would pass the per-element check one character at a time.
        if self.command is not None and (
            isinstance(self.command, str)
            or not self.command
            or any(not isinstance(arg, str) or not arg for arg in self.command)
        ):
            raise ValueError("command must be a non-empty list of non-empty strings")
        if self.ready_timeout_seconds <= 0:
            raise ValueError("ready_timeout_seconds must be > 0")


@dataclass
class ExecOptions:
    env: Optional[dict[str, str]] = None
    workdir: Optional[str] = None
    timeout: Optional[float] = None
    """Kill the command after this many seconds. Fractions are honored: locally
    to the millisecond, on the cloud rounded up to a whole second. Must be > 0."""
    user: Optional[str] = None
    """Run the command as this user: a name from the image or a numeric
    ``uid[:gid]``. Image machines only — a bare VM runs every command as root, so
    asking for a user there is an error rather than a silent root. On the cloud
    the SDK first checks that the control plane applies it and raises
    :class:`NotSupportedError` before running anything if it would not. Not
    supported by local ``run(image, ...)``."""
    stdin: Optional[str | bytes] = None
    """Text written to the command's stdin, which is then closed. Passed over
    the agent connection and never written to the machine's disk, so it can
    carry a script or a secret. ``bytes`` must be UTF-8."""
    output: Optional[Literal["text", "b64", "both"]] = None
    """Cloud target only: which output encodings the server returns. The default
    carries both the capped UTF-8 text fields and the byte-exact base64 fields;
    ``"text"`` or ``"b64"`` halves the response payload by dropping the other
    family. With ``"text"``, :attr:`ExecResult.stdout_bytes` degrades to the
    lossy text re-encoded; with ``"b64"``, :attr:`ExecResult.stdout` is empty.
    Ignored (both families, as before) on older control planes and locally."""
    background: bool = False
    """Start the command detached and return at once with its
    :attr:`ExecResult.pid`, leaving it running (a dev server, an agent). It
    takes no stdin and no timeout."""


@dataclass
class ExecResult:
    exit_code: int
    stdout: str
    """Captured stdout as text (UTF-8; invalid bytes replaced), truncated to ~1 MiB
    on the cloud target (see :attr:`stdout_truncated`). This conversion is lossy for
    binary output — use :attr:`stdout_bytes` for byte-exact, untruncated output, or
    ``exec_stream`` to stream very large output."""
    stderr: str
    stdout_truncated: bool = False
    """True when the cloud capped the text :attr:`stdout` (1 MiB). :attr:`stdout_bytes`
    is still complete; or fetch big output via ``exec_stream`` / ``read_file``. Always
    False on the local target (the embedded engine streams unbounded)."""
    stderr_truncated: bool = False
    """True when the cloud capped the text :attr:`stderr` (1 MiB); see :attr:`stdout_truncated`."""
    stdout_bytes: bytes = b""
    """Byte-exact, untruncated stdout. Populated from the cloud's base64 output when
    the control provides it (older controls fall back to the UTF-8 bytes of the lossy
    :attr:`stdout`); on the local target it is the UTF-8 encoding of :attr:`stdout`.
    Prefer this over :attr:`stdout` for binary or >1 MiB output."""
    stderr_bytes: bytes = b""
    """Byte-exact, untruncated stderr; see :attr:`stdout_bytes`."""
    pid: Optional[int] = None
    """The detached process's pid, for an exec run with ``background=True``."""

    @property
    def success(self) -> bool:
        return self.exit_code == 0

    @property
    def output(self) -> str:
        """stdout + stderr concatenated."""
        if self.stderr:
            return self.stdout + ("\n" if self.stdout else "") + self.stderr
        return self.stdout

    def assert_success(self, command: list[str] | str = "") -> "ExecResult":
        """Raise ``ExecutionError`` if the command exited non-zero."""
        if not self.success:
            from .errors import ExecutionError

            raise ExecutionError(command, self.exit_code, self.stdout, self.stderr)
        return self


@dataclass
class ImageInfo:
    reference: str
    digest: str
    size: int
    architecture: str
    os: str


@dataclass
class ShareLink:
    """An anonymous share link for a machine's published app (cloud target).

    Anyone holding ``url`` reaches the app without a smolmachines account, so
    treat it as a credential. ``url`` is ``None`` when the tenant has no apps
    domain configured or the machine name is not DNS-safe; attach ``token`` as
    ``?t=<token>`` in that case. Minting again replaces the previous token.
    """

    token: str
    url: Optional[str] = None


@dataclass
class MachineUsageReport:
    """Per-machine usage + cost report (cloud target). Returned by
    :meth:`Machine.usage` and ``Machine.delete(include_usage=True)``; usage
    records survive deletion for 30 days.

    ``usage`` carries the metered totals (``totalUptimeSeconds``, ``cpuHours``,
    ``memoryGbHours``, ``diskGbHours``, ``egressGb``) and ``cost`` the
    micro-dollar breakdown (``cpuMicros`` … ``totalMicros``,
    ``amountDueMicros``), both keyed exactly as the API returns them."""

    machine_id: str
    from_ts: str
    """Report window start (RFC 3339) — the current billing period."""
    to_ts: str
    usage: dict[str, float]
    cost: dict[str, int]


@dataclass
class PortableCheckpointInfo:
    """Portable live machine checkpoint stored locally or by the cloud."""

    id: str
    machine_id: str
    status: str
    size_bytes: int
    arch: str
    created_at: str
    download_url: str
    reused_bytes: Optional[int] = None
    path: Optional[str] = None
    source_pause_ms: Optional[float] = None
    elapsed_ms: Optional[float] = None


@dataclass
class MachineResources:
    """A machine's resources after a resize."""

    cpus: int
    """Online vCPUs."""
    memory_mb: int
    """Memory in MB."""
    storage_gb: Optional[int] = None
    """Storage disk size in GB, or None while it has the default size."""
    overlay_gb: Optional[int] = None
    """Overlay disk size in GB, or None while it has the default size."""


@dataclass
class ConnectOptions:
    """Selects and configures the backend. Local (embedded) is the default."""

    target: Optional[Literal["local", "cloud"]] = None
    base_url: Optional[str] = None
    api_key: Optional[str] = None
    egress_interceptor: Optional[EgressInterceptor] = field(default=None, repr=False)
    wait_for_ports: bool = True
    """When connecting locally, wait for published applications as well as the agent."""
    max_retries: Optional[int] = None
    """Cloud only: how many times a request the server marks retryable is sent
    again, waiting as its ``Retry-After`` asks. A 429 is retried for any call; a
    502/503/504 only for calls that are safe to repeat (reads, deletes,
    start/stop/resume), never for exec or create, which could run twice.
    Default 3; 0 turns retries off. It applies to every connection that uses
    the same base URL and API key."""


@dataclass
class MachineSizes:
    """CPU, memory and disk sizes of a machine, as ``Machine.list()`` reports them."""

    cpus: int
    memory_mib: int
    storage_gib: int


@dataclass
class MachineMetrics:
    """Live resource readings for a machine, from :meth:`Machine.metrics`. A
    reading the node could not take is ``None``."""

    machine_id: str
    at: str
    state: str
    vcpus: int
    memory_limit_mb: int
    cpu_millis: Optional[int] = None
    cpu_limit_millicpus: Optional[int] = None
    memory_mb: Optional[int] = None
    rss_mb: Optional[int] = None
    disk_gb: Optional[int] = None
    disk_used_mb: Optional[int] = None
    egress_bytes: Optional[int] = None


@dataclass
class PublishedPort:
    """A published port. ``host`` is the host port forwarding to ``guest``; on
    the cloud it is the node port, set once the machine is placed."""

    guest: int
    host: Optional[int] = None
    protocol: Literal["tcp", "udp"] = "tcp"


@dataclass
class MachineSummary:
    """One machine as :meth:`Machine.list` reports it."""

    id: str
    name: str
    state: str
    labels: dict[str, str]
    image: Optional[str] = None
    persistent: bool = True
    detached: bool = False
    """Whether the VM outlives the process that starts it (local)."""
    branchable: bool = False
    created_at: Optional[str] = None
    pid: Optional[int] = None
    resources: Optional["MachineSizes"] = None
    """CPU, memory and disk sizes, whether or not the machine runs."""
    ports: Optional[list["PublishedPort"]] = None
    """Published ports, whether or not the machine runs."""
    """Host PID of the VM process while it is running (local)."""


@dataclass
class PortEndpoint:
    """A way to reach a PUBLISHED guest port. Local endpoints use the current
    localhost host-port mapping; cloud endpoints use the authenticated bridge."""

    http_url: str
    """``https://…/v1/machines/:id/connect/:port[/path]`` — for HTTP requests."""
    ws_url: str
    """``wss://…/v1/machines/:id/connect/:port[/path]`` — for WebSocket upgrades."""
    headers: dict
    """Headers to send (the tenant Bearer token)."""


@dataclass
class FilesystemMount:
    """A filesystem of your account mounted in a cloud machine."""

    name: str
    mount_path: str
    """Absolute path inside the machine."""
    read_only: bool = False


@dataclass
class FilesystemInfo:
    """A filesystem: files many machines and computers can use at once."""

    name: str
    stored_bytes: int
    """Bytes stored, earlier versions included."""
    retention_days: int
    """Days earlier versions are kept; 0 keeps them all."""
    shared: bool
    """Whether many can write at once. Otherwise one does at a time."""


@dataclass
class VolumeMount:
    """A volume of your account attached to a cloud machine."""

    name: str
    mount_path: str
    """Absolute path inside the machine."""
    read_only: bool = False


@dataclass
class VolumeInfo:
    """A volume: a disk one machine uses at a time, kept when it is deleted."""

    id: str
    name: str
    size_gb: int
    status: str
    durability: str
    """``durable``, or ``ephemeral`` for one lost with the host it is on."""
    created_at: str
    machine_id: Optional[str] = None
    """The machine whose own disk this is; ``None`` for one created by name."""


@dataclass
class CacheDiskRef:
    """Which cache disk a machine starts from."""

    cache: str
    """The cache disk's id or name."""
    version: Optional[int] = None
    """Version to start from; the latest when ``None``."""
    mount_path: Optional[str] = None
    """Absolute guest path to mount it at; the cache disk's own when ``None``."""
    slot: bool = False
    """On create, attach the cache unmounted as a slot: restoring a checkpoint
    of the machine with ``restore_checkpoint(..., cache_disk=…)`` mounts any
    cache no larger than this one there, at this one's mount path."""


@dataclass
class CacheDiskVersion:
    """One immutable version of a cache disk."""

    version: int
    """0 is the empty filesystem a cache disk starts as; each publish adds one."""
    size_bytes: int
    sha256: str
    created_at: str
    source_machine_id: Optional[str] = None
    """The machine this version was published from; ``None`` for v0."""


@dataclass
class CacheDiskInfo:
    """A cache disk: a disk image many machines start from, each through its
    own copy-on-write layer, published in immutable versions."""

    id: str
    name: str
    size_gb: int
    mount_path: str
    latest_version: int
    versions: list[CacheDiskVersion]
    """Newest first."""
    created_at: str


@dataclass
class PublishedCacheDisk:
    """What publishing a machine's cache disk created."""

    cache_disk: CacheDiskInfo
    version: CacheDiskVersion


@dataclass
class JobInfo:
    """A detached job and what is known about it (cloud target).

    ``state`` is ``"running"``, ``"exited"`` (see ``exit_code``; 143 when it was
    cancelled or hit its timeout), or ``"lost"`` when the machine stopped or
    restarted while the job ran, so it never finished."""

    id: str
    machine_id: str
    command: list[str]
    state: str
    created_at: str
    exit_code: Optional[int] = None
    finished_at: Optional[str] = None
    stdout_bytes: Optional[int] = None
    stderr_bytes: Optional[int] = None


@dataclass
class JobOutput:
    """A slice of a job's stdout or stderr. Pass ``next_offset`` back to read
    on; ``eof`` is true once the job has finished and the slice reaches the end
    of the stream."""

    stream: str
    offset: int
    next_offset: int
    data: bytes
    text: str
    eof: bool


@dataclass
class AgentIdlePause:
    """When an agent series' session machines pause by themselves."""

    mode: str
    """``platform`` (after ``seconds`` without activity) or ``off``."""
    seconds: int


@dataclass
class AgentRollout:
    """What happens to sessions on a version that is no longer current."""

    mode: str
    """``gradual`` (retired at an idle moment ``grace_days`` later) or ``manual``."""
    grace_days: int


@dataclass
class AgentSeries:
    """An agent named once in the account, living in one project."""

    id: str
    """What a series key's scope names, as in ``agent:run:<id>``."""
    name: str
    project: dict[str, str]
    """The project its sessions' machines land in: ``id`` and ``name``."""
    credentials: list[str]
    recovery: str
    """``auto`` or ``manual``."""
    rollout: AgentRollout
    idle_pause: AgentIdlePause
    created_at: str
    current_version: Optional[int] = None
    """The version new sessions start from; ``None`` until one is built."""
    image: Optional[str] = None
    sessions_by_version: Optional[dict[str, int]] = None
    """Live sessions per version; on a single series read only."""


@dataclass
class AgentVersionSpec:
    """What a version builds: the agent and its environment. A field left
    ``None`` takes the server's default."""

    harness: Optional[str] = None
    """``claude-code``, ``codex``, ``opencode`` or ``command``."""
    model: Optional[str] = None
    instructions: Optional[str] = None
    setup: Optional[str] = None
    """A shell script run once in ``/workspace`` at build time."""
    program: Optional[list[str]] = None
    """For the ``command`` harness; the prompt is appended."""
    allow_hosts: Optional[list[str]] = None
    build_hosts: Optional[list[str]] = None
    """Hosts only the build may reach."""
    open_network: Optional[bool] = None
    cpus: Optional[int] = None
    memory_mb: Optional[int] = None
    arch: Optional[str] = None
    desktop: Optional[bool] = None
    checkpoints: Optional[bool] = None
    build_timeout_seconds: Optional[int] = None


@dataclass
class AgentVersion:
    """One immutable, numbered version of a series."""

    version: int
    status: str
    """``building``, ``ready``, ``failed`` or ``pruned``."""
    current: bool
    spec: AgentVersionSpec
    created_at: str
    error: Optional[str] = None
    """Why the build failed, with its output."""


@dataclass
class AgentVersionPage:
    items: list[AgentVersion]
    """Newest first."""
    next_cursor: Optional[int] = None
    """Pass as ``after`` for the next page; ``None`` on the last."""


@dataclass
class AgentNextAction:
    """One call a session takes in its present state."""

    action: str
    """``turn``, ``cancel``, ``pause``, ``resume``, ``rewind``, ``branch``,
    ``recover``, ``detach`` or ``delete``; a newer control plane may add to it."""
    method: str
    path: str
    turn: Optional[int] = None
    """For ``recover``: the turn it continues from."""


@dataclass
class AgentTurn:
    """One prompt and its result."""

    index: int
    prompt: str
    status: str
    """``preparing``, ``running``, ``cancelling``, ``cancelled``, ``done``,
    ``failed`` or ``interrupted``."""
    started_at: str
    is_error: bool
    checkpointed: bool
    """Whether the session can be rewound or branched to this turn."""
    result: Optional[str] = None
    """The agent's final answer, or why the turn failed."""
    cost_usd: Optional[float] = None
    finished_at: Optional[str] = None


@dataclass
class AgentMachine:
    """The machine under a session."""

    id: str
    state: str
    cpus: Optional[int] = None
    memory_mb: Optional[int] = None
    paused_by: Optional[str] = None
    last_activity_at: Optional[str] = None


@dataclass
class AgentUsage(AgentMachine):
    """A session's machine with its usage and cost so far this billing period."""

    usage: Optional[MachineUsageReport] = None
    """``None`` when the key may not read it."""
    turn_cost_usd: float = 0.0
    """What the session's turns cost at the model provider."""


@dataclass
class AgentSession:
    """A session: one running copy of an agent, addressed by its name."""

    name: str
    status: str
    """``starting``, ``ready``, ``turning``, ``cancelling``, ``rewinding``,
    ``forking``, ``pausing``, ``resuming``, ``deleting``, ``interrupted``,
    ``failed``, ``retired`` or ``detached``."""
    harness: str
    created_at: str
    reason: Optional[str] = None
    """A closed code for why it is in that status, e.g. ``machine_paused``."""
    message: Optional[str] = None
    """One sentence on the cause and the way forward."""
    next: list[AgentNextAction] = field(default_factory=list)
    """The calls the session takes now."""
    recovery_pending: bool = False
    """Whether automatic recovery of the session is queued or running."""
    turns: list[AgentTurn] = field(default_factory=list)
    """Its turns; ``list`` leaves them out."""
    running_turn: Optional[int] = None
    series: Optional[str] = None
    series_id: Optional[str] = None
    version: Optional[int] = None
    model: Optional[str] = None
    desktop: bool = False
    error: Optional[str] = None
    machine_id: Optional[str] = None
    machine: Optional[AgentMachine] = None
    recovered_as: Optional[str] = None
    """On a session automatic recovery replaced: the name of the new one."""
    detached_machine_id: Optional[str] = None
    retires_after: Optional[str] = None


@dataclass
class AgentSessionPage:
    items: list[AgentSession]
    next_cursor: Optional[str] = None
    """Pass as ``after`` for the next page; ``None`` on the last."""


@dataclass
class AgentStreamItem:
    """One item of a turn's or a session's stream, by ``kind``."""

    kind: str
    """``event``: the agent did something in turn ``index``. ``done``: ``turn``
    finished. ``session``: ``session`` changed (``events`` only)."""
    index: Optional[int] = None
    seq: Optional[int] = None
    event: Optional[dict[str, Any]] = None
    """What it did, by its ``type``: ``started``, ``text``, ``tool_use``,
    ``tool_result``, ``finished``, ``stderr`` or ``other``."""
    turn: Optional[AgentTurn] = None
    session: Optional[AgentSession] = None
    id: Optional[str] = None
    """What ``events`` resumes ``after``."""


@dataclass
class AgentViewToken:
    """A short-lived token that reads one session."""

    id: str
    token: str
    agent: str
    expires_at: str
    control: bool = False
    desktop: bool = False
