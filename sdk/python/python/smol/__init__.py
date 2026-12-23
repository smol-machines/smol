"""smol — embed isolated microVM sandboxes directly in your Python code.

Same API local (embedded engine, no server) or smol cloud — the backend
is chosen via :class:`ConnectOptions` / ``SMOL_CLOUD_TOKEN``. Mirrors the Node SDK.

>>> from smol import Machine, MachineConfig
>>> with Machine.create(MachineConfig(image="python:3.12")) as m:    # doctest: +SKIP
...     print(m.run("python:3.12", ["python", "-c", "print(2 ** 10)"]).stdout)
"""

from __future__ import annotations

from .errors import (
    ExecutionError,
    InvalidConfigError,
    NotSupportedError,
    SmolError,
    wrap_native_error,
)
from .agent import AgentClient
from .async_machine import AsyncEpisode, AsyncJob, AsyncMachine
from .device_handoff import (
    DeviceAdapterBundle,
    DeviceAdapterServer,
    DeviceTensor,
    publish_device_adapter,
)
from .machine import CacheDisk, Episode, Filesystem, Job, Machine, Volume
from .transport import ExecStream, local_availability, set_seed_digest_ttl
from .rollout import RolloutClient, RolloutError, adapter_sha256
from .types import (
    AgentIdlePause,
    AgentRollout,
    AgentSeries,
    AgentVersion,
    AgentVersionPage,
    AgentVersionSpec,
    CacheDiskInfo,
    CacheDiskRef,
    CacheDiskVersion,
    ConnectOptions,
    CredentialSpec,
    PublishedCacheDisk,
    EgressInterceptor,
    ExecOptions,
    ExecResult,
    FilesystemInfo,
    FilesystemMount,
    ImageInfo,
    JobInfo,
    JobOutput,
    MachineConfig,
    MachineSummary,
    MachineSizes,
    PublishedPort,
    MachineMetrics,
    MachineUsageReport,
    ShareLink,
    PortableCheckpointInfo,
    MachineResources,
    MountSpec,
    PortEndpoint,
    PortSpec,
    ResourceSpec,
    VolumeInfo,
    VolumeMount,
)

__version__ = "1.46.4"

__all__ = [
    "Machine",
    "AsyncMachine",
    "Episode",
    "AsyncEpisode",
    "Job",
    "AsyncJob",
    "JobInfo",
    "JobOutput",
    "MachineConfig",
    "MachineSummary",
    "MachineSizes",
    "PublishedPort",
    "MachineMetrics",
    "CredentialSpec",
    "CacheDisk",
    "CacheDiskInfo",
    "CacheDiskRef",
    "CacheDiskVersion",
    "PublishedCacheDisk",
    "Filesystem",
    "FilesystemInfo",
    "FilesystemMount",
    "Volume",
    "VolumeInfo",
    "VolumeMount",
    "ResourceSpec",
    "MountSpec",
    "PortSpec",
    "PortEndpoint",
    "ExecOptions",
    "ExecResult",
    "ExecStream",
    "local_availability",
    "set_seed_digest_ttl",
    "ImageInfo",
    "MachineUsageReport",
    "ShareLink",
    "PortableCheckpointInfo",
    "MachineResources",
    "ConnectOptions",
    "EgressInterceptor",
    "SmolError",
    "NotSupportedError",
    "InvalidConfigError",
    "ExecutionError",
    "wrap_native_error",
    "AgentClient",
    "AgentIdlePause",
    "AgentRollout",
    "AgentSeries",
    "AgentVersion",
    "AgentVersionPage",
    "AgentVersionSpec",
    "RolloutClient",
    "RolloutError",
    "adapter_sha256",
    "DeviceAdapterBundle",
    "DeviceAdapterServer",
    "DeviceTensor",
    "publish_device_adapter",
]
