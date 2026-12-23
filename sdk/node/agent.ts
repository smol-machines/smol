/** Managed agents on smol cloud: agent series with their versions, and the
 *  sessions started from them. Cloud only. */

import { randomUUID } from "node:crypto";
import { SmolError } from "./errors";
import {
  CLOUD_START_TIMEOUT_MS,
  RESUMABLE_BUDGET_MS,
  cloudConnFor,
  cloudFetch,
  sleepUnlessAborted,
  type CloudConn,
} from "./transport";
import type { ConnectOptions } from "./types";
import type { components } from "./generated/smolfleet";

type Schemas = components["schemas"];

/** What a session is doing. A newer control plane may add to it. */
export type AgentStatus =
  | "starting"
  | "ready"
  | "turning"
  | "cancelling"
  | "rewinding"
  | "forking"
  | "pausing"
  | "resuming"
  | "deleting"
  | "interrupted"
  | "failed"
  | "retired"
  | "detached"
  | (string & {});

/** Why a session is in its status. A newer control plane may add to it. */
export type AgentReason =
  | "machine_paused"
  | "machine_stopped"
  | "machine_host_down"
  | "machine_lost"
  | "machine_deleted"
  | "machine_error"
  | "machine_unsettled"
  | "machine_stopped_during_turn"
  | "machine_credentials_changed"
  | "retiring"
  | "setup_interrupted"
  | "turn_interrupted"
  | "turn_unconfirmed_exit"
  | "recovering"
  | "recovered"
  | "recovery_exhausted"
  | "recovery_failed"
  | "recovery_lost_name"
  | "no_checkpoint"
  | "version_retired"
  | "detached"
  | (string & {});

/** One call a session takes in its present state. */
export type AgentNextAction = Omit<Schemas["AgentNextAction"], "action"> & {
  action:
    | "turn"
    | "cancel"
    | "pause"
    | "resume"
    | "rewind"
    | "branch"
    | "recover"
    | "detach"
    | "delete"
    | (string & {});
};

interface Explained {
  status: AgentStatus;
  reason?: AgentReason | null;
  next?: AgentNextAction[];
}

/** A session: one running copy of an agent, addressed by its name. */
export type AgentSession = Omit<Schemas["AgentInfo"], keyof Explained> & Explained;
/** A session as `list` returns it, without its turns. */
export type AgentSessionSummary = Omit<Schemas["AgentSummary"], keyof Explained> & Explained;
/** One prompt and its result. */
export type AgentTurn = Schemas["AgentTurnInfo"];
/** A session's machine with its usage and cost so far this billing period. */
export type AgentUsage = Schemas["AgentMachineDetail"];
export type AgentViewToken = Schemas["AgentViewToken"];
export type AgentViewTokenOptions = Schemas["CreateAgentViewTokenRequest"];

/** An agent named once in the account, living in one project. */
export type AgentSeries = Schemas["AgentSeriesInfo"];
export type CreateAgentSeriesOptions = Schemas["CreateAgentSeriesRequest"];
/** The switches to change; one left out keeps its value. */
export type UpdateAgentSeriesOptions = Schemas["UpdateAgentSeriesRequest"];
/** What a version builds: the agent and its environment. */
export type AgentVersionSpec = Schemas["AgentVersionSpec"];
export type AgentVersion = Schemas["AgentVersionInfo"];

export interface PublishAgentVersionOptions {
  /** Pass false to leave the current version as it is once this one is built. */
  promote?: boolean;
  /** Pass false to return while the version is still `building`. */
  wait?: boolean;
  signal?: AbortSignal;
}

export interface StartAgentOptions {
  /** A ready version to start from instead of the current one. */
  version?: number;
  /** Pass false to return while the session is still `starting`. */
  wait?: boolean;
  signal?: AbortSignal;
}

export interface AgentTurnOptions {
  /** Environment for this turn's process. */
  env?: Record<string, string>;
  timeoutSeconds?: number;
  /** Sending the same prompt with the same key again returns the same turn,
   *  e.g. after this process restarted, until a recovery drops that turn.
   *  Default: a new key per call. */
  idempotencyKey?: string;
  /** Stops waiting; the turn runs on until `cancel`. */
  signal?: AbortSignal;
}

/** Something the agent did during a turn, as its harness reported it. */
export type AgentEvent =
  | { type: "started"; session_id: string }
  | { type: "text"; text: string }
  | { type: "tool_use"; name: string; input: unknown }
  | { type: "tool_result"; output: string; is_error: boolean }
  | { type: "finished"; result: string | null; is_error: boolean; cost_usd: number | null }
  | { type: "stderr"; line: string }
  | { type: "other"; [field: string]: unknown };

/** One item of a turn's stream: each event as it happens, then the finished
 *  turn. `index` is the turn's number, as `AgentTurn.index`. */
export type AgentTurnEvent =
  | { kind: "event"; index: number; seq: number; event: AgentEvent }
  | { kind: "done"; turn: AgentTurn };

/** One item of a session's stream: its turns' events, and the session itself
 *  whenever it changes. `id` is what `events` resumes `after`. */
export type AgentSessionEvent =
  | (AgentTurnEvent & { id: string })
  | { kind: "session"; session: AgentSession };

/** How often a build or a session being set up is read again (ms). */
const POLL_MS = 1_000;
/** A stream sends a comment every 15 s; one quiet for this long is dead (ms). */
const STREAM_STALL_MS = 60_000;

function seriesPath(name: string): string {
  return `/v1/agent-series/${encodeURIComponent(name)}`;
}

function sessionPath(name: string): string {
  return `/v1/agents/${encodeURIComponent(name)}`;
}

function query(fields: Record<string, string | number | boolean | undefined>): string {
  const set = Object.entries(fields).filter(([, value]) => value !== undefined);
  return set.length ? `?${new URLSearchParams(set.map(([key, value]) => [key, String(value)]))}` : "";
}

function isConflict(error: unknown): boolean {
  return error instanceof SmolError && error.status === 409;
}

/** The error for a session whose state does not allow a call. */
function sessionError(session: AgentSession, otherwise: string): SmolError {
  const why = session.message ?? otherwise;
  return new SmolError(
    session.status === "retired" ? "RETIRED" : "INVALID_STATE",
    `agent session '${session.name}' is ${session.status}: ${why}`,
    {
      detail: why,
      reason: session.reason ?? undefined,
      next: session.next,
      recoveryPending: session.recoveryPending,
    },
  );
}

interface Frame {
  event: string;
  id: string;
  data: string;
}

/** The server-sent events of one response, until it closes. A frame cut off by
 *  the close is dropped: the server sends it again on the next request. */
async function* readFrames(res: Response, signal: AbortSignal | undefined): AsyncGenerator<Frame> {
  if (!res.body) return;
  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  const stop = () => void reader.cancel().catch(() => {});
  signal?.addEventListener("abort", stop, { once: true });
  let buffer = "";
  let frame: Frame = { event: "", id: "", data: "" };
  try {
    for (;;) {
      signal?.throwIfAborted();
      const stalled = setTimeout(stop, STREAM_STALL_MS);
      let chunk: ReadableStreamReadResult<Uint8Array>;
      try {
        chunk = await reader.read();
      } catch (e) {
        throw new SmolError("CONNECTION", `agent event stream was cut off: ${(e as Error).message}`);
      } finally {
        clearTimeout(stalled);
      }
      signal?.throwIfAborted();
      if (chunk.done) return;
      const lines = (buffer + decoder.decode(chunk.value, { stream: true })).split("\n");
      buffer = lines.pop() ?? "";
      for (const raw of lines) {
        const line = raw.endsWith("\r") ? raw.slice(0, -1) : raw;
        const [, field, value = ""] = /^(event|id|data): ?(.*)$/s.exec(line) ?? [];
        if (line === "") {
          if (frame.event) yield frame;
          frame = { event: "", id: "", data: "" };
        } else if (field === "data") {
          frame.data += frame.data ? `\n${value}` : value;
        } else if (field === "event" || field === "id") {
          frame[field] = value;
        }
      }
    }
  } finally {
    signal?.removeEventListener("abort", stop);
    await reader.cancel().catch(() => {});
  }
}

/** Follow an event stream across dropped connections: each time it closes it
 *  is opened again after the last `id` received. The caller stops at its end. */
async function* follow(
  conn: CloudConn,
  path: string,
  after: string | undefined,
  signal: AbortSignal | undefined,
): AsyncGenerator<Frame> {
  let failingSince: number | undefined;
  for (let attempt = 0; ; attempt++) {
    let failure = new SmolError("CONNECTION", `cloud GET ${path} kept closing`);
    try {
      const res = await cloudFetch<Response>(conn, "GET", `${path}${query({ after })}`, {
        accept: "response",
        signal,
      });
      for await (const frame of readFrames(res, signal)) {
        // The server ends a stream it could not read on with; read it again.
        if (frame.event === "error") throw new SmolError("CONNECTION", frame.data);
        failingSince = undefined;
        attempt = 0;
        if (frame.id) after = frame.id;
        yield frame;
      }
    } catch (error) {
      // A 409 here is a view token's session being recovered.
      const again =
        error instanceof SmolError &&
        (error.retryable || isConflict(error) || ["CONNECTION", "TIMEOUT"].includes(error.code));
      if (!again) throw error;
      failure = error;
    }
    failingSince ??= Date.now();
    if (Date.now() - failingSince >= RESUMABLE_BUDGET_MS) throw failure;
    await sleepUnlessAborted(failure.retryAfterMs ?? Math.min(500 * 2 ** attempt, 10_000), signal);
  }
}

/** The series of an {@link AgentClient}. */
class AgentSeriesClient {
  readonly #conn: CloudConn;

  constructor(conn: CloudConn) {
    this.#conn = conn;
  }

  /** Name an agent and fix the project its sessions land in. */
  create(options: CreateAgentSeriesOptions): Promise<AgentSeries> {
    return cloudFetch<AgentSeries>(this.#conn, "POST", "/v1/agent-series", { json: options });
  }

  /** The series this key reaches. */
  list(): Promise<AgentSeries[]> {
    return cloudFetch<AgentSeries[]>(this.#conn, "GET", "/v1/agent-series");
  }

  get(name: string): Promise<AgentSeries> {
    return cloudFetch<AgentSeries>(this.#conn, "GET", seriesPath(name));
  }

  /** Change how the platform manages the series' sessions. */
  update(name: string, options: UpdateAgentSeriesOptions): Promise<AgentSeries> {
    return cloudFetch<AgentSeries>(this.#conn, "PATCH", seriesPath(name), { json: options });
  }

  /** Delete a series and its versions; refused while a session of it exists. */
  async delete(name: string): Promise<void> {
    await cloudFetch(this.#conn, "DELETE", seriesPath(name), { timeoutMs: CLOUD_START_TIMEOUT_MS });
  }

  /** Build `spec` as the series' next version and make it current. Waits for
   *  the build; one that fails throws `BUILD_FAILED` with its error and output. */
  async publish(
    name: string,
    spec: AgentVersionSpec,
    options: PublishAgentVersionOptions = {},
  ): Promise<AgentVersion> {
    const { promote, wait = true, signal } = options;
    let version = await cloudFetch<AgentVersion>(
      this.#conn,
      "POST",
      `${seriesPath(name)}/versions${query({ promote })}`,
      { json: spec, signal },
    );
    // The server promotes a version just after it reads `ready`, and not at
    // all when a newer one is current, so wait for that only briefly.
    let unpromoted = promote === false ? 0 : 5;
    while (
      wait &&
      (version.status === "building" ||
        (version.status === "ready" && !version.current && unpromoted-- > 0))
    ) {
      await sleepUnlessAborted(POLL_MS, signal);
      version = await this.version(name, version.version);
    }
    if (wait && version.status === "failed") {
      const why = version.error ?? "the build failed";
      throw new SmolError(
        "BUILD_FAILED",
        `version ${version.version} of agent series '${name}' did not build: ${why}`,
        { detail: why },
      );
    }
    return version;
  }

  version(name: string, version: number): Promise<AgentVersion> {
    return cloudFetch<AgentVersion>(this.#conn, "GET", `${seriesPath(name)}/versions/${version}`);
  }

  /** A page of the series' versions, newest first. */
  versions(
    name: string,
    page: { after?: number; limit?: number } = {},
  ): Promise<Schemas["AgentVersionListPage"]> {
    return cloudFetch(this.#conn, "GET", `${seriesPath(name)}/versions${query(page)}`);
  }

  /** Make a ready version, newer or older, the one new sessions start from. */
  promote(name: string, version: number): Promise<AgentVersion> {
    return cloudFetch<AgentVersion>(this.#conn, "POST", `${seriesPath(name)}/promote`, {
      json: { version },
    });
  }
}

/**
 * Managed agents on smol cloud: name an agent once as a series, publish
 * versions of it, and give each user a session of their own.
 *
 * ```ts
 * const agents = new AgentClient();
 * await agents.series.create({ name: "support", project: "agents", credentials: ["anthropic"] });
 * await agents.series.publish("support", { harness: "claude-code", instructions: "Be brief." });
 *
 * await agents.start("support", "support-u123");
 * const turn = await agents.send("support-u123", "Where is my order?");
 * console.log(turn.result);
 * await agents.end("support-u123");
 * ```
 *
 * A refused call throws a `SmolError`; for a session it carries the API's
 * `reason`, and in `next` the calls the session takes now.
 */
export class AgentClient {
  readonly series: AgentSeriesClient;
  readonly #conn: CloudConn;

  constructor(conn: ConnectOptions = {}) {
    this.#conn = cloudConnFor(conn, "managed agents run on smol cloud only: AgentClient");
    this.series = new AgentSeriesClient(this.#conn);
  }

  /** Start session `name` from the series' current version and wait until it
   *  is ready. A session of that series already under the name is returned. */
  async start(series: string, name: string, options: StartAgentOptions = {}): Promise<AgentSession> {
    const { version, wait = true, signal } = options;
    let session = await cloudFetch<AgentSession>(this.#conn, "POST", "/v1/agents", {
      json: { name, series, ...(version !== undefined ? { version } : {}) },
      idempotent: true,
      signal,
    });
    if (wait) session = await this.#settled(session, signal);
    if (session.status === "failed" || session.status === "retired") {
      throw sessionError(session, "it did not start");
    }
    return session;
  }

  /** Read a session until it is neither being set up nor recovered. */
  async #settled(session: AgentSession, signal?: AbortSignal): Promise<AgentSession> {
    const deadline = Date.now() + RESUMABLE_BUDGET_MS;
    let recovering = false;
    while (session.status === "starting" || session.recoveryPending) {
      recovering ||= session.recoveryPending ?? false;
      if (recovering && Date.now() >= deadline) {
        throw sessionError(session, "its automatic recovery has not finished");
      }
      await sleepUnlessAborted(POLL_MS, signal);
      try {
        session = await this.get(session.name);
      } catch (error) {
        // Recovery frees the name for a moment before the new session takes it.
        const missing = error instanceof SmolError && error.code === "NOT_FOUND";
        if (!(recovering && missing)) throw error;
      }
    }
    return session;
  }

  /** The session, its turns, and what it takes next. */
  async get(name: string): Promise<AgentSession> {
    const deadline = Date.now() + RESUMABLE_BUDGET_MS;
    for (;;) {
      try {
        return await cloudFetch<AgentSession>(this.#conn, "GET", sessionPath(name));
      } catch (error) {
        // Only a view token meets a 409 here, while its session is recovered.
        if (!isConflict(error) || Date.now() >= deadline) throw error;
        await sleepUnlessAborted(POLL_MS, undefined);
      }
    }
  }

  /** A page of the sessions this key reaches; `project` is a project id, `series` a name. */
  list(
    page: { after?: string; limit?: number; project?: string; series?: string } = {},
  ): Promise<{ items: AgentSessionSummary[]; nextCursor?: string | null }> {
    return cloudFetch(this.#conn, "GET", `/v1/agents${query(page)}`);
  }

  /** Send a prompt and wait for the finished turn. Check its `status`: a turn
   *  that failed or was cancelled is returned, not thrown. */
  async send(name: string, prompt: string, options: AgentTurnOptions = {}): Promise<AgentTurn> {
    for await (const item of this.stream(name, prompt, options)) {
      if (item.kind === "done") return item.turn;
    }
    throw new SmolError("CONNECTION", "agent event stream ended before the turn did");
  }

  /** Send a prompt and yield the turn's events as they happen, then the
   *  finished turn. A dropped connection resumes after the last event. */
  async *stream(
    name: string,
    prompt: string,
    options: AgentTurnOptions = {},
  ): AsyncGenerator<AgentTurnEvent> {
    const { idempotencyKey = randomUUID(), signal, ...rest } = options;
    const index = await this.#startTurn(name, { prompt, ...rest }, idempotencyKey, signal);
    const path = `${sessionPath(name)}/turns/${index}/events`;
    for await (const { event, id, data } of follow(this.#conn, path, undefined, signal)) {
      if (event === "event") yield { kind: "event", index, seq: Number(id), event: JSON.parse(data) };
      if (event === "done") {
        yield { kind: "done", turn: JSON.parse(data) };
        return;
      }
    }
  }

  async #startTurn(
    name: string,
    json: Schemas["SendAgentTurnRequest"],
    key: string,
    signal: AbortSignal | undefined,
  ): Promise<number> {
    const deadline = Date.now() + RESUMABLE_BUDGET_MS;
    for (;;) {
      try {
        const accepted = await cloudFetch<Schemas["AgentTurnAccepted"]>(
          this.#conn,
          "POST",
          `${sessionPath(name)}/turns`,
          {
            json,
            headers: { "idempotency-key": key },
            idempotent: true,
            timeoutMs: CLOUD_START_TIMEOUT_MS,
            signal,
          },
        );
        return accepted.turn;
      } catch (error) {
        // A session being set up or recovered takes the turn once that is done.
        if (!isConflict(error) || Date.now() >= deadline) throw error;
        const session = await this.get(name);
        const settled = await this.#settled(session, signal);
        if (settled === session && !(error as SmolError).recoveryPending) throw error;
      }
    }
  }

  /** Follow the whole session: its turns so far, the running one, and those
   *  after it, until the session is deleted. Pass the last `id` received as
   *  `after` to carry on from there. */
  async *events(
    name: string,
    options: { after?: string; signal?: AbortSignal } = {},
  ): AsyncGenerator<AgentSessionEvent> {
    // The last event held of each turn, known by its number and its start: after a rewind
    // the server sends everything again, and a number may name another turn.
    const held = new Map<string, number>();
    let opened = false;
    try {
      for await (const { event, id, data } of follow(
        this.#conn,
        `${sessionPath(name)}/events`,
        options.after,
        options.signal,
      )) {
        opened = true;
        if (event === "session") yield { kind: "session", session: JSON.parse(data) };
        if (event !== "event" && event !== "done") continue;
        const [index, at, ...start] = id.split(":");
        const turn = [index, ...start].join(":");
        const seq = at === "done" ? Infinity : Number(at);
        if (seq <= (held.get(turn) ?? -1)) continue;
        held.set(turn, seq);
        if (event === "done") {
          yield { kind: "done", id, turn: JSON.parse(data) };
        } else {
          const item = JSON.parse(data) as { turn: number; seq: number; event: AgentEvent };
          yield { kind: "event", id, index: item.turn, seq: item.seq, event: item.event };
        }
      }
    } catch (error) {
      if (!(opened && error instanceof SmolError && error.code === "NOT_FOUND")) throw error;
    }
  }

  #post<T>(name: string, action: string, json?: unknown): Promise<T> {
    const path = `${sessionPath(name)}/${action}`;
    return cloudFetch<T>(this.#conn, "POST", path, { json, timeoutMs: CLOUD_START_TIMEOUT_MS });
  }

  /** Stop the running turn, or `turn`; the next turn starts the machine again. */
  async cancel(name: string, turn?: number): Promise<void> {
    const session = turn == null ? await this.get(name) : undefined;
    // An interrupted session has none running, and its newest turn is what a cancel ends.
    const cut = session?.status === "interrupted" ? session.turns.at(-1)?.index : undefined;
    const running = turn ?? session?.runningTurn ?? cut;
    if (running == null) {
      throw new SmolError("CONFLICT", `agent session '${name}' has no running turn`);
    }
    await this.#post(name, `turns/${running}/cancel`);
  }

  /** Save the session's machine and stop it; the next turn resumes it. */
  async pause(name: string): Promise<void> {
    await this.#post(name, "pause");
  }

  /** Start a paused session's machine ahead of its next turn. */
  async resume(name: string): Promise<void> {
    await this.#post(name, "resume");
  }

  /** Return the session to the moment after `turn`, forgetting later turns. */
  rewind(name: string, turn: number): Promise<AgentSession> {
    return this.#post<AgentSession>(name, "rewind", { turn });
  }

  /** Start session `newName` from the moment after `turn` of this one. */
  branch(name: string, turn: number, newName: string): Promise<AgentSession> {
    return this.#post<AgentSession>(name, "branch", { name: newName, turn });
  }

  /** Continue a failed session from its newest checkpointed turn, in a new
   *  session named `newName` (default `<name>-r1`, `-r2`, ...); use the name on
   *  the returned session from then on, and `end` the failed one when done with
   *  it. With no finished turn to lose, this is `restart`; otherwise a session
   *  with no checkpoint left is refused. An interrupted turn is cancelled first,
   *  which may be all the session needs: it is then returned under its own name.
   *  While automatic recovery is pending, waits for it and returns its session. */
  async recover(name: string, newName?: string): Promise<AgentSession> {
    let failed = await this.get(name);
    const interrupted = failed.status === "interrupted";
    if (interrupted) {
      await this.cancel(name);
      failed = await this.get(name);
    }
    const session = await this.#settled(failed);
    if ((interrupted || failed.recoveryPending) && session.status !== "failed") return session;
    const next = session.next ?? [];
    const offers = (action: string) => next.find((call) => call.action === action);
    const turn = offers("recover")?.turn;
    if (turn != null) {
      // Automatic recovery keeps a session as `<name>-failed-agt-<id>`; a name holds 48 characters.
      const [, base = name, count = 0] = /^(.*?)(?:-r(\d+))?(?:-failed-agt-.*)?$/.exec(name) ?? [];
      const suffix = `-r${Number(count) + 1}`;
      return this.branch(name, turn, newName ?? base.slice(0, 48 - suffix.length) + suffix);
    }
    const over = offers("delete") && !offers("turn") && !offers("cancel");
    const finished = session.turns.some((t) => t.status === "done" || t.status === "failed");
    if (!over || session.status === "detached" || finished) {
      throw sessionError(session, "there is nothing to recover");
    }
    return this.restart(name);
  }

  /** Delete the session and start the same name from its series' current
   *  version, with an empty history. A failed session that automatic recovery
   *  kept under a longer name is refused: that name cannot be started. */
  async restart(name: string): Promise<AgentSession> {
    // A recovery still pending would bring the name back after the delete.
    const session = await this.#settled(await this.get(name));
    if (!session.series) throw sessionError(session, "only a session of a series restarts");
    if (name.includes("-failed-agt-")) {
      throw sessionError(session, "it is the record of a recovery; start its series under another name");
    }
    await this.end(name);
    return this.start(session.series, name);
  }

  /** Cancel the running turn, if any, and delete the session with its machine,
   *  turns and checkpoints. */
  async end(name: string): Promise<void> {
    const deadline = Date.now() + RESUMABLE_BUDGET_MS;
    for (;;) {
      try {
        await cloudFetch(this.#conn, "DELETE", sessionPath(name), { timeoutMs: CLOUD_START_TIMEOUT_MS });
        return;
      } catch (error) {
        if (!isConflict(error) || Date.now() >= deadline) throw error;
      }
      // Busy: stop the turn if one runs, then wait for what it is doing.
      try {
        const { runningTurn } = await this.get(name);
        if (runningTurn != null) await this.cancel(name, runningTurn);
      } catch (error) {
        // The turn ended first, or a recovery holds the name for a moment.
        const passing = error instanceof SmolError && [404, 409].includes(error.status ?? 0);
        if (!passing) throw error;
      }
      await sleepUnlessAborted(POLL_MS, undefined);
    }
  }

  /** Take the session's machine out of management: it stays as the plain machine
   *  `detachedMachineId`, and the session takes no more turns. One way. */
  detach(name: string): Promise<AgentSession> {
    return this.#post<AgentSession>(name, "detach");
  }

  /** The session's machine, with its usage and cost when this key may read it. */
  usage(name: string): Promise<AgentUsage> {
    return cloudFetch<AgentUsage>(this.#conn, "GET", `${sessionPath(name)}/usage`);
  }

  /** The last `tail` lines of the machine's console log, setup included. */
  logs(name: string, tail = 100): Promise<string> {
    return cloudFetch<string>(this.#conn, "GET", `${sessionPath(name)}/logs${query({ tail })}`, {
      accept: "text",
    });
  }

  /** Mint a short-lived token that reads this one session, for a browser. */
  viewToken(name: string, options: AgentViewTokenOptions = {}): Promise<AgentViewToken> {
    return cloudFetch<AgentViewToken>(this.#conn, "POST", `${sessionPath(name)}/view-token`, {
      json: options,
    });
  }
}
