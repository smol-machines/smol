"""Managed agents on smol cloud: agent series with their versions.
Mirrors the Node SDK's ``agent.ts``. Cloud only."""

from __future__ import annotations

import re
import time
import urllib.parse
from dataclasses import fields
from typing import Any, Optional, TypeVar

from .errors import SmolError
from .transport import (
    CLOUD_START_TIMEOUT_S,
    _cloud_credentials,
    _cloud_fetch,
)
from .types import (
    AgentIdlePause,
    AgentRollout,
    AgentSeries,
    AgentVersion,
    AgentVersionPage,
    AgentVersionSpec,
    ConnectOptions,
)

__all__ = ["AgentClient"]

T = TypeVar("T")

# How often a build is read again.
_POLL_S = 1.0


def _camel(name: str) -> str:
    return re.sub(r"_(.)", lambda m: m[1].upper(), name)


def _from_wire(cls: type[T], raw: dict[str, Any], **nested: Any) -> T:
    """``cls`` from the wire's camelCase object, ``nested`` fields already read."""
    named = {f.name: raw[_camel(f.name)] for f in fields(cls) if _camel(f.name) in raw}  # type: ignore[arg-type]
    return cls(**{**named, **nested})


def _to_wire(values: dict[str, Any]) -> dict[str, Any]:
    """The wire's camelCase object of the fields that were set."""
    return {_camel(k): v for k, v in values.items() if v is not None}


def _series_from(raw: dict[str, Any]) -> AgentSeries:
    return _from_wire(
        AgentSeries,
        raw,
        rollout=_from_wire(AgentRollout, raw["rollout"]),
        idle_pause=_from_wire(AgentIdlePause, raw["idlePause"]),
    )


def _version_from(raw: dict[str, Any]) -> AgentVersion:
    return _from_wire(AgentVersion, raw, spec=_from_wire(AgentVersionSpec, raw["spec"]))


def _query(**values: Any) -> str:
    query = urllib.parse.urlencode({k: v for k, v in values.items() if v is not None})
    return f"?{query}" if query else ""


def _series_path(name: str) -> str:
    return f"/v1/agent-series/{urllib.parse.quote(name, safe='')}"


class _Cloud:
    """The control plane and key every call of a client uses."""

    def __init__(self, conn: Optional[ConnectOptions]) -> None:
        self._base, self._key = _cloud_credentials(
            conn or ConnectOptions(), "managed agents run on smol cloud only: AgentClient"
        )

    def fetch(self, method: str, path: str, body: Any = None, **options: Any) -> Any:
        return _cloud_fetch(self._base, self._key, method, path, json_body=body, **options)


class _AgentSeriesClient:
    """The series of an :class:`AgentClient`."""

    def __init__(self, cloud: _Cloud) -> None:
        self._cloud = cloud

    def create(
        self,
        name: str,
        project: str,
        credentials: Optional[list[str]] = None,
        image: Optional[str] = None,
    ) -> AgentSeries:
        """Name an agent and fix the project its sessions land in."""
        body = _to_wire({"name": name, "project": project, "credentials": credentials, "image": image})
        return _series_from(self._cloud.fetch("POST", "/v1/agent-series", body))

    def list(self) -> list[AgentSeries]:
        """The series this key reaches."""
        return [_series_from(raw) for raw in self._cloud.fetch("GET", "/v1/agent-series")]

    def get(self, name: str) -> AgentSeries:
        return _series_from(self._cloud.fetch("GET", _series_path(name)))

    def update(
        self,
        name: str,
        recovery: Optional[str] = None,
        rollout: Optional[AgentRollout] = None,
        idle_pause: Optional[AgentIdlePause] = None,
    ) -> AgentSeries:
        """Change how the platform manages the series' sessions; a switch left
        out keeps its value."""
        body = _to_wire(
            {
                "recovery": recovery,
                "rollout": rollout and _to_wire(vars(rollout)),
                "idle_pause": idle_pause and _to_wire(vars(idle_pause)),
            }
        )
        return _series_from(self._cloud.fetch("PATCH", _series_path(name), body))

    def delete(self, name: str) -> None:
        """Delete a series and its versions; refused while a session of it exists."""
        self._cloud.fetch("DELETE", _series_path(name), timeout=CLOUD_START_TIMEOUT_S)

    def publish(
        self, name: str, spec: AgentVersionSpec, promote: bool = True, wait: bool = True
    ) -> AgentVersion:
        """Build ``spec`` as the series' next version and make it current unless
        ``promote`` is false. Waits for the build unless ``wait`` is false; one
        that fails raises ``BUILD_FAILED`` with its error and output."""
        path = f"{_series_path(name)}/versions{'' if promote else '?promote=false'}"
        version = _version_from(self._cloud.fetch("POST", path, _to_wire(vars(spec))))
        # The server promotes a version just after it reads `ready`, and not at
        # all when a newer one is current, so wait for that only briefly.
        unpromoted = 5 if promote else 0
        while wait and (
            version.status == "building"
            or (version.status == "ready" and not version.current and unpromoted > 0)
        ):
            unpromoted -= version.status == "ready"
            time.sleep(_POLL_S)
            version = self.version(name, version.version)
        if wait and version.status == "failed":
            why = version.error or "the build failed"
            raise SmolError(
                "BUILD_FAILED",
                f"version {version.version} of agent series '{name}' did not build: {why}",
                detail=why,
            )
        return version

    def version(self, name: str, version: int) -> AgentVersion:
        return _version_from(self._cloud.fetch("GET", f"{_series_path(name)}/versions/{version}"))

    def versions(
        self, name: str, after: Optional[int] = None, limit: Optional[int] = None
    ) -> AgentVersionPage:
        """A page of the series' versions, newest first."""
        page = self._cloud.fetch("GET", f"{_series_path(name)}/versions{_query(after=after, limit=limit)}")
        return AgentVersionPage([_version_from(raw) for raw in page["items"]], page.get("nextCursor"))

    def promote(self, name: str, version: int) -> AgentVersion:
        """Make a ready version, newer or older, the one new sessions start from."""
        return _version_from(
            self._cloud.fetch("POST", f"{_series_path(name)}/promote", {"version": version})
        )


class AgentClient:
    """Managed agents on smol cloud: name an agent once as a series and publish
    versions of it.

    .. code-block:: python

        agents = AgentClient()
        agents.series.create("support", project="agents", credentials=["anthropic"])
        agents.series.publish("support", AgentVersionSpec(harness="claude-code", instructions="Be brief."))
    """

    def __init__(self, conn: Optional[ConnectOptions] = None) -> None:
        self.series = _AgentSeriesClient(_Cloud(conn))
