"""Managed agents on smol cloud: agent series with their versions, and the
sessions started from them. Mirrors the Node SDK's ``agent.ts``. Cloud only."""

from __future__ import annotations

import json
import re
import time
import urllib.parse
import urllib.request
import uuid
from collections.abc import Generator
from dataclasses import fields
from typing import Any, NamedTuple, Optional, TypeVar

from .errors import SmolError
from .transport import (
    _RESUMABLE_BUDGET_S,
    CLOUD_START_TIMEOUT_S,
    _cloud_credentials,
    _cloud_fetch,
    _cloud_open,
    _next_actions_from,
    _read_lines,
    _usage_report_from,
)
from .types import (
    AgentIdlePause,
    AgentMachine,
    AgentRollout,
    AgentSeries,
    AgentSession,
    AgentSessionPage,
    AgentStreamItem,
    AgentTurn,
    AgentUsage,
    AgentVersion,
    AgentVersionPage,
    AgentVersionSpec,
    AgentViewToken,
    ConnectOptions,
)

__all__ = ["AgentClient"]

T = TypeVar("T")

# How often a build or a session being set up is read again.
_POLL_S = 1.0
# A stream sends a comment every 15 s; one quiet for this long is dead.
_STREAM_STALL_S = 60.0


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


def _session_from(raw: dict[str, Any]) -> AgentSession:
    machine = raw.get("machine")
    return _from_wire(
        AgentSession,
        raw,
        next=_next_actions_from(raw.get("next") or []),
        turns=[_from_wire(AgentTurn, turn) for turn in raw.get("turns") or []],
        machine=_from_wire(AgentMachine, machine) if machine else None,
    )


def _query(**values: Any) -> str:
    query = urllib.parse.urlencode({k: v for k, v in values.items() if v is not None})
    return f"?{query}" if query else ""


def _series_path(name: str) -> str:
    return f"/v1/agent-series/{urllib.parse.quote(name, safe='')}"


def _session_path(name: str) -> str:
    return f"/v1/agents/{urllib.parse.quote(name, safe='')}"


def _session_error(session: AgentSession, otherwise: str) -> SmolError:
    """The error for a session whose state does not allow a call."""
    why = session.message or otherwise
    return SmolError(
        "RETIRED" if session.status == "retired" else "INVALID_STATE",
        f"agent session '{session.name}' is {session.status}: {why}",
        detail=why,
        reason=session.reason,
        next=session.next,
        recovery_pending=session.recovery_pending,
    )


class _Frame(NamedTuple):
    event: str
    id: str
    data: str


class _Cloud:
    """The control plane and key every call of a client uses."""

    def __init__(self, conn: Optional[ConnectOptions]) -> None:
        self._base, self._key = _cloud_credentials(
            conn or ConnectOptions(), "managed agents run on smol cloud only: AgentClient"
        )

    def fetch(self, method: str, path: str, body: Any = None, **options: Any) -> Any:
        return _cloud_fetch(self._base, self._key, method, path, json_body=body, **options)

    def follow(self, path: str, after: Optional[str] = None) -> Generator[_Frame, None, None]:
        """Follow an event stream across dropped connections: each time it
        closes it is opened again after the last ``id`` received. The caller
        stops at its end."""
        failing_since: Optional[float] = None
        attempt = 0
        while True:
            failure = SmolError("CONNECTION", f"cloud GET {path} kept closing")
            try:
                for frame in self._frames(path + _query(after=after)):
                    # The server ends a stream it could not read on with; read it again.
                    if frame.event == "error":
                        raise SmolError("CONNECTION", frame.data)
                    failing_since, attempt = None, 0
                    after = frame.id or after
                    yield frame
            except SmolError as error:
                # A 409 here is a view token's session being recovered.
                if not (error.retryable or error.status == 409 or error.code in ("CONNECTION", "TIMEOUT")):
                    raise
                failure = error
            failing_since = failing_since or time.monotonic()
            if time.monotonic() - failing_since >= _RESUMABLE_BUDGET_S:
                raise failure
            backoff = min(0.5 * 2**attempt, 10.0)
            time.sleep(backoff if failure.retry_after_s is None else failure.retry_after_s)
            attempt += 1

    def _frames(self, path: str) -> Generator[_Frame, None, None]:
        """The server-sent events of one response, until it closes. A frame cut
        off by the close is dropped: the server sends it again next time."""
        request = urllib.request.Request(
            self._base + path, headers={"authorization": f"Bearer {self._key}"}
        )
        with _cloud_open(request, _STREAM_STALL_S, f"cloud GET {path}") as resp:
            frame: dict[str, str] = {}
            for raw in _read_lines(resp):
                line = raw.decode(errors="replace").rstrip("\r\n")
                name, _, value = line.partition(":")
                value = value[1:] if value.startswith(" ") else value
                if not line and raw.endswith(b"\n"):
                    if "event" in frame:
                        yield _Frame(frame["event"], frame.get("id", ""), frame.get("data", ""))
                    frame = {}
                elif name == "data" and "data" in frame:
                    frame["data"] += f"\n{value}"
                else:
                    frame[name] = value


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
    """Managed agents on smol cloud: name an agent once as a series, publish
    versions of it, and give each user a session of their own.

    .. code-block:: python

        agents = AgentClient()
        agents.series.create("support", project="agents", credentials=["anthropic"])
        agents.series.publish("support", AgentVersionSpec(harness="claude-code", instructions="Be brief."))

        agents.start("support", "support-u123")
        turn = agents.send("support-u123", "Where is my order?")
        print(turn.result)
        agents.end("support-u123")

    A refused call raises a :class:`SmolError`; for a session it carries the
    API's ``reason``, and in ``next`` the calls the session takes now.
    """

    def __init__(self, conn: Optional[ConnectOptions] = None) -> None:
        self._cloud = _Cloud(conn)
        self.series = _AgentSeriesClient(self._cloud)

    def start(
        self, series: str, name: str, version: Optional[int] = None, wait: bool = True
    ) -> AgentSession:
        """Start session ``name`` from the series' current version, or from
        ``version``, and wait until it is ready unless ``wait`` is false. A
        session of that series already under the name is returned."""
        body = _to_wire({"name": name, "series": series, "version": version})
        session = _session_from(self._cloud.fetch("POST", "/v1/agents", body, idempotent=True))
        if wait:
            session = self._settled(session)
        if session.status in ("failed", "retired"):
            raise _session_error(session, "it did not start")
        return session

    def _settled(self, session: AgentSession) -> AgentSession:
        """Read a session until it is neither being set up nor recovered."""
        deadline = time.monotonic() + _RESUMABLE_BUDGET_S
        recovering = False
        while session.status == "starting" or session.recovery_pending:
            recovering = recovering or session.recovery_pending
            if recovering and time.monotonic() >= deadline:
                raise _session_error(session, "its automatic recovery has not finished")
            time.sleep(_POLL_S)
            try:
                session = self.get(session.name)
            except SmolError as error:
                # Recovery frees the name for a moment before the new session takes it.
                if not (recovering and error.code == "NOT_FOUND"):
                    raise
        return session

    def get(self, name: str) -> AgentSession:
        """The session, its turns, and what it takes next."""
        deadline = time.monotonic() + _RESUMABLE_BUDGET_S
        while True:
            try:
                return _session_from(self._cloud.fetch("GET", _session_path(name)))
            except SmolError as error:
                # Only a view token meets a 409 here, while its session is recovered.
                if error.status != 409 or time.monotonic() >= deadline:
                    raise
            time.sleep(_POLL_S)

    def list(
        self,
        after: Optional[str] = None,
        limit: Optional[int] = None,
        project: Optional[str] = None,
        series: Optional[str] = None,
    ) -> AgentSessionPage:
        """A page of the sessions this key reaches; ``project`` is a project id, ``series`` a name."""
        query = _query(after=after, limit=limit, project=project, series=series)
        page = self._cloud.fetch("GET", f"/v1/agents{query}")
        return AgentSessionPage([_session_from(raw) for raw in page["items"]], page.get("nextCursor"))

    def send(
        self,
        name: str,
        prompt: str,
        env: Optional[dict[str, str]] = None,
        timeout_seconds: Optional[int] = None,
        idempotency_key: Optional[str] = None,
    ) -> AgentTurn:
        """Send a prompt and wait for the finished turn; options as ``stream``.
        Check its ``status``: a turn that failed or was cancelled is returned,
        not raised."""
        for item in self.stream(name, prompt, env, timeout_seconds, idempotency_key):
            if item.turn is not None:
                return item.turn
        raise SmolError("CONNECTION", "agent event stream ended before the turn did")

    def stream(
        self,
        name: str,
        prompt: str,
        env: Optional[dict[str, str]] = None,
        timeout_seconds: Optional[int] = None,
        idempotency_key: Optional[str] = None,
    ) -> Generator[AgentStreamItem, None, None]:
        """Send a prompt and yield the turn's events as they happen, then the
        finished turn. A dropped connection resumes after the last event.

        ``env`` is for this turn's process. Sending the same prompt with the
        same ``idempotency_key`` again returns the same turn, e.g. after this
        process restarted, until a recovery drops that turn; by default each
        call has a new one. Closing the generator stops waiting; the turn runs
        on until ``cancel``."""
        body = _to_wire({"prompt": prompt, "env": env, "timeout_seconds": timeout_seconds})
        index = self._start_turn(name, body, idempotency_key or str(uuid.uuid4()))
        for frame in self._cloud.follow(f"{_session_path(name)}/turns/{index}/events"):
            if frame.event == "event":
                yield AgentStreamItem("event", index=index, seq=int(frame.id), event=json.loads(frame.data))
            elif frame.event == "done":
                yield AgentStreamItem("done", turn=_from_wire(AgentTurn, json.loads(frame.data)))
                return

    def _start_turn(self, name: str, body: dict[str, Any], key: str) -> int:
        deadline = time.monotonic() + _RESUMABLE_BUDGET_S
        while True:
            try:
                accepted = self._cloud.fetch(
                    "POST",
                    f"{_session_path(name)}/turns",
                    body,
                    headers={"idempotency-key": key},
                    idempotent=True,
                    timeout=CLOUD_START_TIMEOUT_S,
                )
                return int(accepted["turn"])
            except SmolError as error:
                # A session being set up or recovered takes the turn once that is done.
                if error.status != 409 or time.monotonic() >= deadline:
                    raise
                session = self.get(name)
                if self._settled(session) is session and not error.recovery_pending:
                    raise

    def events(self, name: str, after: Optional[str] = None) -> Generator[AgentStreamItem, None, None]:
        """Follow the whole session: its turns so far, the running one, and
        those after it, until the session is deleted. Pass the last ``id``
        received as ``after`` to carry on from there."""
        # The last event held of each turn, known by its number and its start: after a
        # rewind the server sends everything again, and a number may name another turn.
        held: dict[tuple[str, str], float] = {}
        opened = False
        try:
            for frame in self._cloud.follow(f"{_session_path(name)}/events", after):
                opened = True
                if frame.event == "session":
                    yield AgentStreamItem("session", session=_session_from(json.loads(frame.data)))
                if frame.event not in ("event", "done"):
                    continue
                index, at, start = frame.id.split(":", 2)
                seq = float("inf") if at == "done" else int(at)
                if seq <= held.get((index, start), -1):
                    continue
                held[(index, start)] = seq
                data = json.loads(frame.data)
                if frame.event == "done":
                    yield AgentStreamItem("done", id=frame.id, turn=_from_wire(AgentTurn, data))
                else:
                    yield AgentStreamItem(
                        "event", id=frame.id, index=data["turn"], seq=data["seq"], event=data["event"]
                    )
        except SmolError as error:
            if not (opened and error.code == "NOT_FOUND"):
                raise

    def _post(self, name: str, action: str, body: Optional[dict[str, Any]] = None) -> Any:
        path = f"{_session_path(name)}/{action}"
        return self._cloud.fetch("POST", path, body, timeout=CLOUD_START_TIMEOUT_S)

    def cancel(self, name: str, turn: Optional[int] = None) -> None:
        """Stop the running turn, or ``turn``; the next turn starts the machine again."""
        running = turn
        if running is None:
            session = self.get(name)
            running = session.running_turn
            # An interrupted session has none running, and its newest turn is what a cancel ends.
            if running is None and session.status == "interrupted" and session.turns:
                running = session.turns[-1].index
        if running is None:
            raise SmolError("CONFLICT", f"agent session '{name}' has no running turn")
        self._post(name, f"turns/{running}/cancel")

    def pause(self, name: str) -> None:
        """Save the session's machine and stop it; the next turn resumes it."""
        self._post(name, "pause")

    def resume(self, name: str) -> None:
        """Start a paused session's machine ahead of its next turn."""
        self._post(name, "resume")

    def rewind(self, name: str, turn: int) -> AgentSession:
        """Return the session to the moment after ``turn``, forgetting later turns."""
        return _session_from(self._post(name, "rewind", {"turn": turn}))

    def branch(self, name: str, turn: int, new_name: str) -> AgentSession:
        """Start session ``new_name`` from the moment after ``turn`` of this one."""
        return _session_from(self._post(name, "branch", {"name": new_name, "turn": turn}))

    def recover(self, name: str, new_name: Optional[str] = None) -> AgentSession:
        """Continue a failed session from its newest checkpointed turn, in a new
        session named ``new_name`` (default ``<name>-r1``, ``-r2``, ...); use the
        name on the returned session from then on, and ``end`` the failed one
        when done with it. With no finished turn to lose, this is ``restart``;
        otherwise a session with no checkpoint left is refused. An interrupted
        turn is cancelled first, which may be all the session needs: it is then
        returned under its own name. While automatic recovery is pending, waits
        for it and returns its session."""
        failed = self.get(name)
        interrupted = failed.status == "interrupted"
        if interrupted:
            self.cancel(name)
            failed = self.get(name)
        session = self._settled(failed)
        if (interrupted or failed.recovery_pending) and session.status != "failed":
            return session
        offers = {call.action: call for call in session.next}
        if "recover" in offers and offers["recover"].turn is not None:
            # Automatic recovery keeps a session as `<name>-failed-agt-<id>`; a name holds 48 characters.
            parts = re.fullmatch(r"(.*?)(?:-r(\d+))?(?:-failed-agt-.*)?", name)
            base, count = parts.groups()  # type: ignore[union-attr]
            suffix = f"-r{int(count or 0) + 1}"
            return self.branch(name, offers["recover"].turn, new_name or base[: 48 - len(suffix)] + suffix)
        over = "delete" in offers and "turn" not in offers and "cancel" not in offers
        finished = any(t.status in ("done", "failed") for t in session.turns)
        if not over or session.status == "detached" or finished:
            raise _session_error(session, "there is nothing to recover")
        return self.restart(name)

    def restart(self, name: str) -> AgentSession:
        """Delete the session and start the same name from its series' current
        version, with an empty history. A failed session that automatic recovery
        kept under a longer name is refused: that name cannot be started."""
        # A recovery still pending would bring the name back after the delete.
        session = self._settled(self.get(name))
        if not session.series:
            raise _session_error(session, "only a session of a series restarts")
        if "-failed-agt-" in name:
            raise _session_error(session, "it is the record of a recovery; start its series under another name")
        self.end(name)
        return self.start(session.series, name)

    def end(self, name: str) -> None:
        """Cancel the running turn, if any, and delete the session with its
        machine, turns and checkpoints."""
        deadline = time.monotonic() + _RESUMABLE_BUDGET_S
        while True:
            try:
                self._cloud.fetch("DELETE", _session_path(name), timeout=CLOUD_START_TIMEOUT_S)
                return
            except SmolError as error:
                if error.status != 409 or time.monotonic() >= deadline:
                    raise
            # Busy: stop the turn if one runs, then wait for what it is doing.
            try:
                running = self.get(name).running_turn
                if running is not None:
                    self.cancel(name, running)
            except SmolError as error:
                # The turn ended first, or a recovery holds the name for a moment.
                if error.status not in (404, 409):
                    raise
            time.sleep(_POLL_S)

    def detach(self, name: str) -> AgentSession:
        """Take the session's machine out of management: it stays as the plain
        machine ``detached_machine_id``, and the session takes no more turns.
        One way."""
        return _session_from(self._post(name, "detach"))

    def usage(self, name: str) -> AgentUsage:
        """The session's machine, with its usage and cost when this key may read it."""
        raw = self._cloud.fetch("GET", f"{_session_path(name)}/usage")
        usage = raw.get("usage")
        return _from_wire(AgentUsage, raw, usage=_usage_report_from(usage, raw["id"]) if usage else None)

    def logs(self, name: str, tail: int = 100) -> str:
        """The last ``tail`` lines of the machine's console log, setup included."""
        return self._cloud.fetch("GET", f"{_session_path(name)}/logs{_query(tail=tail)}", accept="text") or ""

    def view_token(
        self,
        name: str,
        ttl_seconds: Optional[int] = None,
        control: Optional[bool] = None,
        desktop: Optional[bool] = None,
    ) -> AgentViewToken:
        """Mint a short-lived token that reads this one session, for a browser.
        ``control`` lets it open a terminal, ``desktop`` watch the screen."""
        body = _to_wire({"ttl_seconds": ttl_seconds, "control": control, "desktop": desktop})
        return _from_wire(AgentViewToken, self._cloud.fetch("POST", f"{_session_path(name)}/view-token", body))
