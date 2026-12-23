/** Managed agents on smol cloud: agent series with their versions.
 *  Cloud only. */

import { SmolError } from "./errors";
import {
  CLOUD_START_TIMEOUT_MS,
  cloudConnFor,
  cloudFetch,
  sleepUnlessAborted,
  type CloudConn,
} from "./transport";
import type { ConnectOptions } from "./types";
import type { components } from "./generated/smolfleet";

type Schemas = components["schemas"];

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

/** How often a build is read again (ms). */
const POLL_MS = 1_000;

function seriesPath(name: string): string {
  return `/v1/agent-series/${encodeURIComponent(name)}`;
}

function query(fields: Record<string, string | number | boolean | undefined>): string {
  const set = Object.entries(fields).filter(([, value]) => value !== undefined);
  return set.length ? `?${new URLSearchParams(set.map(([key, value]) => [key, String(value)]))}` : "";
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
 * Managed agents on smol cloud: name an agent once as a series and publish
 * versions of it.
 *
 * ```ts
 * const agents = new AgentClient();
 * await agents.series.create({ name: "support", project: "agents", credentials: ["anthropic"] });
 * await agents.series.publish("support", { harness: "claude-code", instructions: "Be brief." });
 * ```
 */
export class AgentClient {
  readonly series: AgentSeriesClient;

  constructor(conn: ConnectOptions = {}) {
    const cloud = cloudConnFor(conn, "managed agents run on smol cloud only: AgentClient");
    this.series = new AgentSeriesClient(cloud);
  }
}
