/** Transport layer — the seam that lets one `Machine` API drive either the
 *  embedded local engine or smol cloud, chosen by `ConnectOptions`.
 *
 *  - LocalTransport: in-process engine via the native addon (no server).
 *  - CloudTransport: REST client to smol cloud `/v1` (Bearer `smk_…`).
 *
 *  Cloud-only/local-only capability gaps surface as `NotSupportedError`.
 */

import { randomBytes } from "node:crypto";
import { createReadStream, existsSync, readFileSync, statSync, unlinkSync } from "node:fs";
import { request as httpRequest } from "node:http";
import { request as httpsRequest } from "node:https";
import { createConnection } from "node:net";
import { homedir } from "node:os";
import { join, resolve as resolvePath } from "node:path";
import {
  getNapiMachine,
  type NapiMachine as NapiInstance,
  type NativeResizeConfig,
  type NativeExecOptions,
  type NativeExecStream,
  type NativeMachineConfig,
  type NativeCredential,
} from "./native";
import {
  InvalidConfigError,
  NotSupportedError,
  SmolError,
  wrapNativeError,
} from "./errors";
import type {
  MachineMetrics,
  CheckpointOptions,
  JobInfo,
  JobOptions,
  JobOutput,
  JobOutputOptions,
  CacheDiskInfo,
  CacheDiskRef,
  CreateCacheDiskOptions,
  CreateFilesystemOptions,
  CreateVolumeOptions,
  FilesystemInfo,
  VolumeInfo,
  CredentialSpec,
  PublishedCacheDisk,
  MachineResources,
  ResizeOptions,
  ConnectOptions,
  NetworkPolicy,
  RestoreCheckpointOptions,
  ExecEvent,
  ExecOptions,
  EgressInterceptor,
  AssignOptions,
  ForkBatchOptions,
  ForkOptions,
  ImageInfo,
  ListOptions,
  MachineConfig,
  MachineSummary,
  MachineUsageReport,
  ShareLink,
  PortableCheckpointInfo,
  PortEndpoint,
  PortSpec,
  PublishedPort,
  StopOptions,
  WaitReadyOptions,
} from "./types";
// Cloud wire shapes are generated from smolfleet's OpenAPI document (npm run
// gen:openapi → generated/smolfleet.ts), itself derived from the shared
// `smolfleet-api` Rust types. Typing the cloud payloads against these makes the
// type checker flag any drift from the server contract.
import type { components } from "./generated/smolfleet";
import type { AgentNextAction } from "./agent";

type Schemas = components["schemas"];
type CreateMachineRequest = Schemas["CreateMachineRequest"];
type MachineCommandRequest = Schemas["MachineCommandRequest"];
type MachineExecResponse = Schemas["MachineExecResponse"];

// The server carries an unambiguous readiness signal (`ready`/`readyAt`) that the
// generated OpenAPI snapshot doesn't yet include; extend the type locally. `url`
// is likewise widened where read (see `url()`). `ready` is absent (undefined) on
// older control planes — distinguished from `false` so we can fall back to the
// coarse state gate rather than hanging.
type MachineInfo = Schemas["MachineInfo"] & {
  ready?: boolean;
  readyAt?: string | null;
  url?: string | null;
  ports?: { port: number; hostPort?: number | null }[] | null;
};

/** A cloud machine's published ports, as the SDK reports ports everywhere. A
 *  port not placed on a node yet has no host port, reported as 0. */
function cloudPorts(m: MachineInfo): PublishedPort[] {
  return (m.ports ?? []).map((p) => ({ host: p.hostPort ?? 0, guest: p.port, protocol: "tcp" as const }));
}

/** Raw exec result (the ergonomic wrapper is added in machine.ts). */
export interface RawExec {
  /** The detached process's pid, for a background exec. */
  pid?: number;
  exitCode: number;
  stdout: string;
  stderr: string;
  /** Cloud only: the text field was capped at 1 MiB. Absent on the local target. */
  stdoutTruncated?: boolean;
  stderrTruncated?: boolean;
  /** Cloud only: byte-exact, untruncated output decoded from the base64 fields.
   *  Absent on the local target (machine.ts fills it from the text there). */
  stdoutBytes?: Uint8Array;
  stderrBytes?: Uint8Array;
}

/** Byte-exact exec output from a cloud response: prefer the base64 field
 *  (binary-safe, untruncated), fall back to the UTF-8 bytes of the lossy text
 *  when a control predates it or the value is malformed. */
function decodeExecBytes(b64: unknown, text: string): Uint8Array {
  // An empty base64 field alongside non-empty text means the b64 family was
  // dropped (`?output=text`), not that the output was empty — use the text.
  if (typeof b64 === "string" && (b64 !== "" || text === "")) {
    try {
      return new Uint8Array(Buffer.from(b64, "base64"));
    } catch {
      // fall through to the text fallback
    }
  }
  return new TextEncoder().encode(text);
}

export interface Transport {
  readonly name: string;
  /** Cloud only: the machine's full record as the control plane returns it. */
  info?(): Promise<Record<string, unknown>>;
  /** Cloud only: the last `tail` lines of the machine's console log. */
  logs?(tail: number): Promise<string>;
  /** Cloud only: export the stopped machine as a `.smolmachine` in the registry. */
  exportArtifact?(): Promise<Record<string, unknown>>;
  /** Cloud only: start a detached job. */
  startJob?(command: string[] | string, opts: JobOptions): Promise<JobInfo>;
  /** Cloud only: the machine's jobs, newest first. */
  listJobs?(): Promise<JobInfo[]>;
  /** Cloud only: one job's live state. */
  getJob?(jobId: string): Promise<JobInfo>;
  /** Cloud only: a slice of a job's stdout or stderr. */
  jobOutput?(jobId: string, opts: JobOutputOptions): Promise<JobOutput>;
  /** Cloud only: stop a job with SIGTERM. */
  cancelJob?(jobId: string): Promise<JobInfo>;
  state(): Promise<string>;
  ready(): Promise<boolean>;
  readyAt(): Promise<string | null>;
  waitUntilReady(opts?: WaitReadyOptions): Promise<void>;
  endpoint(port: number, path?: string): PortEndpoint;
  url(): Promise<string | null>;
  exec(command: string[], opts?: ExecOptions): Promise<RawExec>;
  run(image: string, command: string[], opts?: ExecOptions): Promise<RawExec>;
  execStream(command: string[], opts?: ExecOptions): AsyncGenerator<ExecEvent>;
  readFile(path: string): Promise<Buffer>;
  readFileStream(path: string): AsyncGenerator<Uint8Array>;
  writeFile(path: string, data: Buffer, mode?: number): Promise<void>;
  pullImage(image: string): Promise<ImageInfo>;
  listImages(): Promise<ImageInfo[]>;
  readonly machineId: string;
  sync(): Promise<void>;
  setNetworkPolicy(policy: NetworkPolicy): Promise<void>;
  setEnv(env: Record<string, string>): Promise<void>;
  setLabels(labels: Record<string, string | null>): Promise<void>;
  metrics(): Promise<MachineMetrics>;
  setCredentials(credentials: CredentialSpec[]): Promise<void>;
  updateCredentialValues(values: Record<string, string>): Promise<void>;
  /** Published ports, whether or not the machine runs. */
  ports(): Promise<PublishedPort[]>;
  /** Replace the published ports. The cloud takes TCP guest ports and picks host ports. */
  setPorts(ports: PublishedPort[]): Promise<void>;
  /** Pack the stopped machine into a `.smolmachine`. (local) */
  pack(output: string): Promise<string>;
  stop(opts?: StopOptions): Promise<void>;
  pause(): Promise<void>;
  resume(interceptor?: EgressInterceptor, waitUntilReady?: boolean): Promise<void>;
  start(interceptor?: EgressInterceptor, waitUntilReady?: boolean): Promise<void>;
  delete(opts?: StopOptions): Promise<void>;
  /** Cloud only: delete and return the settled usage + cost in one call. */
  deleteWithUsage(): Promise<MachineUsageReport>;
  /** Cloud only: metered usage + cost; readable up to 30 days after delete. */
  usage(): Promise<MachineUsageReport>;
  /** Cloud only: mint an anonymous share link for the machine's published app.
   *  Minting again replaces the previous token. */
  share(): Promise<ShareLink>;
  /** Cloud only: revoke the machine's anonymous share link. */
  unshare(): Promise<void>;
  /** Cloud only: a login-free URL for each published port, by port. */
  portLinks(): Promise<Record<number, string>>;
  /** Cloud only: revoke the machine's port links. */
  revokePortLinks(): Promise<void>;
  /** Cloud only: publish a stopped machine's cache disk as its next version. */
  publishCacheDisk(): Promise<PublishedCacheDisk>;
  checkpoint(output?: string, options?: CheckpointOptions): Promise<PortableCheckpointInfo>;
  checkpoints(): Promise<PortableCheckpointInfo[]>;
  /** Local only: grow the running machine without rebooting it. */
  resize(options: ResizeOptions): Promise<MachineResources>;
  fork(name: string, options?: PortSpec[] | ForkOptions): Promise<Transport>;
  forkBatch(opts: ForkBatchOptions): Promise<Transport[]>;
  assign(
    opts: AssignOptions,
  ): Promise<{ transport: Transport; leaseId: string; ownerToken: string }>;
  heartbeatLease(leaseId: string, ownerToken: string): Promise<void>;
  completeLease(
    leaseId: string,
    ownerToken: string,
    reason: string,
    score?: number,
    result?: unknown,
  ): Promise<void>;
  getLease(leaseId: string): Promise<Record<string, unknown>>;
}

/** Resolve a batch fork's clone names + size, mirroring the control plane:
 *  explicit `names` win, otherwise `count` clones are named `{prefix}-{n}`.
 *  Used by the local target (the cloud target lets the server resolve). */
function resolveBatchNames(
  opts: ForkBatchOptions,
  defaultPrefix: string,
): string[] {
  if (opts.names && opts.names.length > 0) return opts.names;
  const count = opts.count ?? 0;
  if (count < 1) {
    throw new Error("forkBatch requires `count` >= 1 or a non-empty `names`");
  }
  const prefix = opts.namePrefix ?? defaultPrefix;
  return Array.from({ length: count }, (_, i) => `${prefix}-${i + 1}`);
}

function localTcpReady(port: number): Promise<boolean> {
  return new Promise((resolve) => {
    const socket = createConnection({ host: "127.0.0.1", port });
    let settled = false;
    let connected = false;
    const finish = (ready: boolean) => {
      if (settled) return;
      settled = true;
      socket.destroy();
      resolve(ready);
    };
    socket.setTimeout(250);
    socket.once("timeout", () => finish(connected));
    // The host forwarder listens before the guest service does, so a completed
    // host connect alone is a false-positive: the relay immediately resets it
    // when nothing is bound in the guest. A connection that remains stable for
    // this short window proves the guest listener is actually accepting.
    socket.once("connect", () => {
      connected = true;
      socket.setTimeout(100);
      socket.once("close", () => finish(false));
    });
    socket.once("error", () => finish(false));
  });
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

function generateName(): string {
  const rand = Math.random().toString(36).slice(2, 8);
  return `smol-${Date.now().toString(36)}-${rand}`;
}

/** API key from the smol CLI's stored login — `smol login` writes `api_key`
 *  under `[cloud]` in `<config-dir>/smolvm/config.toml` (`$XDG_CONFIG_HOME`,
 *  defaulting to `~/.config`). Tiny line parse so the SDK stays
 *  dependency-free; returns undefined when the file or key is absent. */
export function cliConfigApiKey(): string | undefined {
  const base = process.env.XDG_CONFIG_HOME || join(homedir(), ".config");
  let text: string;
  try {
    text = readFileSync(join(base, "smolvm", "config.toml"), "utf8");
  } catch {
    return undefined;
  }
  let inCloud = false;
  for (const raw of text.split(/\r?\n/)) {
    const line = raw.trim();
    if (line.startsWith("[")) {
      inCloud = line === "[cloud]";
      continue;
    }
    if (!inCloud) continue;
    const m = /^api_key\s*=\s*(?:"([^"]*)"|'([^']*)')/.exec(line);
    if (m) return m[1] || m[2] || undefined;
  }
  return undefined;
}

function toNativeExecOptions(
  opts?: ExecOptions,
): NativeExecOptions | undefined {
  if (!opts) return undefined;
  return {
    workdir: opts.workdir,
    timeoutSecs: opts.timeout,
    user: opts.user,
    stdin: stdinText(opts.stdin),
    env:
      opts.env &&
      Object.entries(opts.env).map(([key, value]) => ({ key, value })),
  };
}

/** `ExecOptions.stdin` as the text the agent protocol carries. */
function stdinText(stdin: string | Uint8Array | undefined): string | undefined {
  if (stdin === undefined || typeof stdin === "string") return stdin;
  try {
    return new TextDecoder("utf-8", { fatal: true }).decode(stdin);
  } catch {
    throw new InvalidConfigError("exec stdin must be UTF-8 text.");
  }
}

/** Drain an exec stream into an exec result, for an `exec` that must be
 *  abortable (only the streaming path can kill a running command). */
async function collectExec(
  events: AsyncGenerator<ExecEvent>,
  signal: AbortSignal,
): Promise<RawExec> {
  let stdout = "";
  let stderr = "";
  for await (const e of events) {
    if (e.kind === "stdout") stdout += e.data;
    else if (e.kind === "stderr") stderr += e.data;
    else if (e.kind === "exit") return { exitCode: e.exitCode, stdout, stderr };
    // An abort tears the connection down; report the abort, not the teardown.
    else if (signal.aborted) throw signal.reason;
    else throw wrapNativeError(new Error(e.message));
  }
  throw new SmolError("SMOLVM_ERROR", "command stream ended without an exit status");
}

/** A cloud exec request carrying the per-command `user`, which the control
 *  plane added after the generated schema. */
type CloudCommandRequest = MachineCommandRequest & { user?: string };

/** The cloud stop and delete take no drain or stop timeout yet; say so
 *  rather than ignore them. */
function refuseCloudStopOptions(opts?: StopOptions): void {
  if (opts?.drainSecs !== undefined || opts?.timeoutSecs !== undefined) {
    throw new NotSupportedError("drainSecs and timeoutSecs are local-only.");
  }
}

/** The control plane echoes the user it ran a command as; an older one, which
 *  predates the field, echoes nothing because it silently dropped it. */
function assertCloudUserEcho(response: unknown, requested: string): void {
  if ((response as { user?: unknown } | undefined)?.user !== requested) {
    throw new NotSupportedError(
      `the control plane did not honour user "${requested}": it predates per-command ` +
        "users and would run the command as the image's default account",
    );
  }
}

/** Whether a machine wants outbound network, from either place it can be asked.
 *
 * `resources.network` is canonical; a top-level `network` is the shape callers
 * reach for first. Reading only the canonical one meant the other was dropped in
 * silence, so a config that plainly asked for network produced a machine without
 * it and no error to explain why. `resources.network` still wins when both are
 * present, so no existing config changes meaning. */
export function resolveNetwork(config: MachineConfig): boolean | undefined {
  return config.resources?.network ?? config.network;
}

/** The cloud create's `network` field for a boolean request. The control plane
 *  opens egress when the field is absent, so an explicit `false` has to be sent
 *  as `blocked` — omitting it would hand the machine the network it was asked
 *  not to have. Unset keeps the control plane's default (open). */
export function networkMode(
  network: boolean | undefined,
): { network: { mode: "open" | "blocked" } } | Record<string, never> {
  if (network === true) return { network: { mode: "open" } };
  if (network === false) return { network: { mode: "blocked" } };
  return {};
}

/** The cloud API's form of a {@link NetworkPolicy}. */
export function cloudNetwork(
  policy: NetworkPolicy,
): { mode: "open" | "blocked" | "allowCidrs"; cidrs?: string[]; hosts?: string[] } {
  if (policy === "allow-all") return { mode: "open" };
  if (policy === "deny-all") return { mode: "blocked" };
  const { cidrs, hosts } = egressPolicy(policy);
  return { mode: "allowCidrs", cidrs, hosts };
}

/** The engine's form of a {@link NetworkPolicy}. */
export function egressPolicy(policy: NetworkPolicy): { network: boolean; cidrs: string[]; hosts: string[] } {
  if (policy === "allow-all") return { network: true, cidrs: [], hosts: [] };
  // Loopback only keeps the network device a checkpointed machine expects,
  // unlike turning networking off.
  if (policy === "deny-all") return { network: true, cidrs: ["127.0.0.0/8", "::1/128"], hosts: [] };
  if (typeof policy !== "object" || policy === null) {
    throw new InvalidConfigError(`network policy must be "allow-all", "deny-all" or { allowHosts, allowCidrs }`);
  }
  const cidrs = [...(policy.allowCidrs ?? [])];
  const hosts = [...(policy.allowHosts ?? [])];
  // An allow list that names nothing allows nothing; empty lists alone would
  // read as unrestricted egress.
  if (cidrs.length === 0 && hosts.length === 0) return egressPolicy("deny-all");
  return { network: true, cidrs, hosts };
}

/** Resolve the primary branch lifecycle name and its compatibility aliases. */
export function resolveBranchable(config: MachineConfig): boolean | undefined {
  return config.branchable ?? config.forkable ?? config.checkpoint;
}

/**
 * Store each credential that carries a value for the account, so a cloud
 * machine can bind it by name. A credential without a value refers to one
 * already stored. The cloud enforces hosts but not methods, so a method
 * restriction is refused rather than silently dropped.
 */
async function storeCloudCredentials(
  conn: CloudConn,
  credentials: CredentialSpec[] | undefined,
): Promise<void> {
  for (const credential of credentials ?? []) {
    if (credential.methods?.length) {
      throw new NotSupportedError(
        `credential "${credential.name}": methods are enforced on the local target only; ` +
          "omit methods for a cloud machine.",
      );
    }
    if (credential.value === undefined) continue;
    await cloudFetch(
      conn,
      "PUT",
      `/v1/credentials/${encodeURIComponent(credential.name)}`,
      {
        json: {
          envVar: credential.envVar,
          hosts: credential.hosts,
          value: credential.value,
        },
      },
    );
  }
}

function toNativeCredential(c: CredentialSpec): NativeCredential {
  return { name: c.name, envVar: c.envVar, hosts: c.hosts, methods: c.methods, value: c.value };
}

export function toNativeConfig(
  name: string,
  config: MachineConfig,
): NativeMachineConfig {
  if (config.cacheDisk) {
    throw new NotSupportedError(
      "cacheDisk is cloud-only for now; locally, pass the base with `smolvm machine create --cache-disk`.",
    );
  }
  if (config.filesystems?.length) {
    throw new NotSupportedError(
      "filesystems are cloud-only; locally, open one with `smol fs mount` and pass the folder in mounts.",
    );
  }
  if (config.volumes?.length) {
    throw new NotSupportedError("volumes are cloud-only.");
  }
  const network = resolveNetwork(config);
  const hasAllowList =
    config.resources?.allowCidrs !== undefined ||
    config.resources?.allowHosts !== undefined;
  const emptyAllowList =
    hasAllowList &&
    (config.resources?.allowCidrs?.length ?? 0) === 0 &&
    (config.resources?.allowHosts?.length ?? 0) === 0;
  return {
    name,
    image: config.image,
    env:
      config.env &&
      Object.entries(config.env).map(([key, value]) => ({ key, value })),
    workdir: config.workdir,
    user: config.user,
    // A machine meant to outlive this process has to outlive its record too.
    persistent: config.detach ? true : config.persistent,
    forkable: resolveBranchable(config),
    detached: config.detach,
    labels: config.labels,
    credentials: config.credentials?.map(toNativeCredential),
    mounts: config.mounts?.map((m) => ({
      source: m.source,
      target: m.target,
      // Prefer the canonical camelCase `readOnly`; fall back to the deprecated
      // lowercase `readonly` for backwards compatibility. Undefined → engine
      // default (writable).
      readOnly: m.readOnly ?? m.readonly,
      staged: m.staged,
    })),
    ports: config.ports?.map((p) => ({ host: p.host, guest: p.guest })),
    resources:
      config.resources || config.network !== undefined
        ? {
            cpus: config.resources?.cpus,
            memoryMib: config.resources?.memoryMb,
            network,
            // Either list enables scoped networking on its own; the engine
            // enforces both (CIDRs directly, hostnames via its DNS filter).
            // Explicit `network: false` wins over an allow list, and an allow
            // list naming nothing restricts egress to loopback rather than
            // reading as unrestricted.
            allowedCidrs:
              network === false
                ? undefined
                : emptyAllowList
                  ? ["127.0.0.0/8", "::1/128"]
                  : config.resources?.allowCidrs,
            allowedHosts:
              network === false
                ? undefined
                : emptyAllowList
                  ? []
                  : config.resources?.allowHosts,
            storageGib: config.resources?.storageGb,
            overlayGib: config.resources?.overlayGb,
            gpu: config.resources?.gpu,
            gpuVramMib: config.resources?.gpuVramMib,
            diskDurability: config.resources?.diskDurability,
            cuda: config.resources?.cuda,
            noWorkspace: config.resources?.noWorkspace,
            networkBackend: config.resources?.networkBackend,
          }
        : undefined,
  };
}

// ---------------------------------------------------------------------------
// Local (embedded engine)
// ---------------------------------------------------------------------------

// Live local machines, stopped if the process is interrupted (Ctrl-C / SIGTERM)
// without an explicit delete()/stop(). The engine's parent-death watchdog
// already prevents a hard leak — it reaps the VMM ~500ms after we die — so this
// is best-effort GRACEFUL teardown: immediate and clean on signals. We hook
// SIGINT/SIGTERM (not 'exit', which is synchronous-only and can't await the
// engine's async stop()); safe because the native calls run on worker threads,
// leaving the event loop free to service the signal even mid-exec. Local only —
// cloud machines are remote and intentionally outlive this process.
const liveLocal = new Set<LocalTransport>();
let cleanupInstalled = false;

async function stopAllLocal(): Promise<void> {
  await Promise.allSettled([...liveLocal].map((t) => t.stop()));
}

function installLocalCleanup(): void {
  if (cleanupInstalled) return;
  cleanupInstalled = true;
  const onSignal = (sig: NodeJS.Signals) => {
    void stopAllLocal().finally(() => {
      // Re-raise: our once-listener is already removed, so the app's own handler
      // (or Node's default termination) now applies, with correct exit code.
      process.kill(process.pid, sig);
    });
  };
  process.once("SIGINT", () => onSignal("SIGINT"));
  process.once("SIGTERM", () => onSignal("SIGTERM"));
}

class LocalTransport implements Transport {
  /**
   * @param cleanupOnExit register THIS machine for signal-driven stop (false
   *   for a borrowed machine from `connect`).
   * @param handleSignals the caller's `ConnectOptions.handleSignals`: whether
   *   machines this process owns, including branches of this one, register.
   */
  constructor(
    private readonly inner: NapiInstance,
    private readonly cleanupOnExit = true,
    private interceptor?: EgressInterceptor,
    private readonly handleSignals = true,
  ) {
    if (cleanupOnExit) {
      liveLocal.add(this);
      installLocalCleanup();
    }
  }

  get name(): string {
    return this.inner.name;
  }

  get machineId(): string {
    // Local machines are identified by their name (no cloud `mach-…` id).
    return this.inner.name;
  }

  async state(): Promise<string> {
    return this.inner.state();
  }

  async ready(): Promise<boolean> {
    if ((await this.inner.state()) !== "running") return false;
    const mappings = this.inner
      .guestPorts()
      .map((guest) => this.inner.hostPort(guest));
    if (mappings.some((host) => host == null)) return false;
    const ready = await Promise.all(
      mappings.map((host) => localTcpReady(host as number)),
    );
    return ready.every(Boolean);
  }

  async readyAt(): Promise<string | null> {
    // No readiness timestamp for the embedded engine.
    return null;
  }

  async waitUntilReady(opts?: WaitReadyOptions): Promise<void> {
    const timeoutMs = opts?.timeoutMs ?? 120_000;
    const intervalMs = opts?.intervalMs ?? 1_000;
    const deadline = Date.now() + timeoutMs;
    while (Date.now() <= deadline) {
      if (await this.ready()) return;
      await new Promise((resolve) => setTimeout(resolve, intervalMs));
    }
    throw new SmolError(
      "TIMEOUT",
      `machine '${this.name}' did not become ready within ${timeoutMs}ms`,
    );
  }

  endpoint(port: number, path = ""): PortEndpoint {
    const hostPort = this.inner.hostPort(port);
    if (hostPort == null) {
      throw new InvalidConfigError(
        `guest port ${port} is not published by local machine '${this.name}'`,
      );
    }
    const suffix = path ? `/${path.replace(/^\/+/, "")}` : "";
    return {
      httpUrl: `http://127.0.0.1:${hostPort}${suffix}`,
      wsUrl: `ws://127.0.0.1:${hostPort}${suffix}`,
      headers: {},
    };
  }

  async url(): Promise<string | null> {
    // Local machines have no public ingress URL — that's a cloud feature.
    return null;
  }

  async exec(command: string[], opts?: ExecOptions): Promise<RawExec> {
    if (opts?.background) return this.execBackground(command, opts);
    if (opts?.signal) return collectExec(this.execStream(command, opts), opts.signal);
    try {
      return await this.inner.exec(command, toNativeExecOptions(opts));
    } catch (e) {
      throw wrapNativeError(e);
    }
  }

  /** Start a command and return at once, as the cloud does: its pid in `pid`
   *  and as `pid=<n>` on stdout. */
  private async execBackground(command: string[], opts: ExecOptions): Promise<RawExec> {
    if (opts.signal) {
      throw new InvalidConfigError("a background command cannot be cancelled; kill its pid instead");
    }
    let pid: number;
    try {
      pid = await this.inner.execBackground(command, toNativeExecOptions(opts));
    } catch (e) {
      throw wrapNativeError(e);
    }
    return { pid, exitCode: 0, stdout: `pid=${pid}\n`, stderr: "" };
  }

  async run(
    image: string,
    command: string[],
    opts?: ExecOptions,
  ): Promise<RawExec> {
    if (opts?.signal) {
      throw new NotSupportedError("signal is not supported by run(); use exec on an image machine.");
    }
    try {
      return await this.inner.run(image, command, toNativeExecOptions(opts));
    } catch (e) {
      throw wrapNativeError(e);
    }
  }

  async *execStream(
    command: string[],
    opts?: ExecOptions,
  ): AsyncGenerator<ExecEvent> {
    const signal = opts?.signal;
    signal?.throwIfAborted();
    let stream: NativeExecStream;
    try {
      stream = this.inner.execStream(command, toNativeExecOptions(opts));
    } catch (e) {
      throw wrapNativeError(e);
    }
    const kill = () => stream.kill();
    signal?.addEventListener("abort", kill, { once: true });
    let ended = false;
    try {
      // Pull events live as they arrive; null marks end-of-stream.
      for (;;) {
        let e;
        try {
          e = await stream.next();
        } catch (err) {
          throw wrapNativeError(err);
        }
        if (e === null) {
          ended = true;
          // A kill ends the stream too; report it as the abort it was.
          if (signal?.aborted) throw signal.reason;
          return;
        }
        if (e.kind === "stdout" || e.kind === "stderr")
          yield { kind: e.kind, data: e.data ?? "" };
        else if (e.kind === "exit")
          yield { kind: "exit", exitCode: e.exitCode ?? 0 };
        else yield { kind: "error", message: e.message ?? "unknown error" };
      }
    } finally {
      signal?.removeEventListener("abort", kill);
      // The consumer stopped early (break/return/throw) — don't leave the
      // command running in the machine. A no-op once it has exited.
      if (!ended) stream.kill();
    }
  }

  async readFile(path: string): Promise<Buffer> {
    try {
      return await this.inner.readFile(path);
    } catch (e) {
      throw wrapNativeError(e);
    }
  }

  // The native local binding currently returns a Buffer; keep the same API
  // across targets until native streaming is available.
  async *readFileStream(path: string): AsyncGenerator<Uint8Array> {
    yield await this.readFile(path);
  }

  async writeFile(path: string, data: Buffer, mode?: number): Promise<void> {
    try {
      await this.inner.writeFile(
        path,
        data,
        mode === undefined ? undefined : { mode },
      );
    } catch (e) {
      throw wrapNativeError(e);
    }
  }

  async pullImage(image: string): Promise<ImageInfo> {
    try {
      return await this.inner.pullImage(image);
    } catch (e) {
      throw wrapNativeError(e);
    }
  }

  async listImages(): Promise<ImageInfo[]> {
    try {
      return await this.inner.listImages();
    } catch (e) {
      throw wrapNativeError(e);
    }
  }

  async sync(): Promise<void> {
    try {
      await this.inner.sync();
    } catch (e) {
      throw wrapNativeError(e);
    }
  }

  async ports(): Promise<PublishedPort[]> {
    try {
      return this.inner.publishedPorts().map((p) => ({
        host: p.host,
        guest: p.guest,
        protocol: p.protocol === "udp" ? ("udp" as const) : ("tcp" as const),
      }));
    } catch (e) {
      throw wrapNativeError(e);
    }
  }

  async setPorts(ports: PublishedPort[]): Promise<void> {
    try {
      await this.inner.setPorts(
        ports.map((p) => {
          if (p.host === undefined) throw new InvalidConfigError(`port ${p.guest} has no host port`);
          return { host: p.host, guest: p.guest, protocol: p.protocol };
        }),
      );
    } catch (e) {
      throw wrapNativeError(e);
    }
  }

  async pack(output: string): Promise<string> {
    try {
      return await this.inner.pack(resolvePath(output));
    } catch (e) {
      throw wrapNativeError(e);
    }
  }

  async setNetworkPolicy(policy: NetworkPolicy): Promise<void> {
    try {
      this.inner.setEgressPolicy(egressPolicy(policy));
    } catch (e) {
      throw wrapNativeError(e);
    }
  }

  async setCredentials(credentials: CredentialSpec[]): Promise<void> {
    try {
      await this.inner.setCredentials(credentials.map(toNativeCredential));
    } catch (e) {
      throw wrapNativeError(e);
    }
  }

  async updateCredentialValues(values: Record<string, string>): Promise<void> {
    try {
      await this.inner.updateCredentialValues(values);
    } catch (e) {
      throw wrapNativeError(e);
    }
  }

  async stop(opts?: StopOptions): Promise<void> {
    liveLocal.delete(this);
    try {
      await this.inner.stop(opts && { drainSecs: opts.drainSecs, timeoutSecs: opts.timeoutSecs });
    } catch (e) {
      throw wrapNativeError(e);
    }
  }

  async pause(): Promise<void> {
    try { await this.inner.pause(); } catch (e) { throw wrapNativeError(e); }
    liveLocal.delete(this);
  }

  async resume(interceptor?: EgressInterceptor, waitUntilReady = true): Promise<void> {
    try {
      // The binding is never saved with a pause, so the handle gives its own
      // again unless the caller brings a fresh one (a rotated token).
      const binding = interceptor ?? this.interceptor;
      if (binding) await this.inner.resume(binding.address, binding.token);
      else await this.inner.resume();
      if (interceptor) this.interceptor = interceptor;
    } catch (e) {
      throw wrapNativeError(e);
    }
    if (this.cleanupOnExit) liveLocal.add(this);
    if (waitUntilReady) await this.waitUntilReady();
  }

  async start(interceptor?: EgressInterceptor, waitUntilReady = true): Promise<void> {
    try {
      const binding = interceptor ?? this.interceptor;
      if (binding) await this.inner.start(binding.address, binding.token);
      else await this.inner.start();
      if (interceptor) this.interceptor = interceptor;
    } catch (e) {
      throw wrapNativeError(e);
    }
    if (this.cleanupOnExit) liveLocal.add(this);
    if (waitUntilReady) await this.waitUntilReady();
  }

  async delete(opts?: StopOptions): Promise<void> {
    liveLocal.delete(this);
    try {
      await this.inner.delete(opts && { drainSecs: opts.drainSecs });
    } catch (e) {
      throw wrapNativeError(e);
    }
  }

  async deleteWithUsage(): Promise<MachineUsageReport> {
    throw new NotSupportedError(
      "delete({ includeUsage: true }) is a cloud-only metering feature; the local target has no billing.",
    );
  }

  async usage(): Promise<MachineUsageReport> {
    throw new NotSupportedError(
      "usage() is a cloud-only metering feature; the local target has no billing.",
    );
  }

  async share(): Promise<ShareLink> {
    throw new NotSupportedError(
      "share() is cloud-only; a local machine has no published app URL to hand out.",
    );
  }

  async unshare(): Promise<void> {
    throw new NotSupportedError(
      "unshare() is cloud-only; a local machine has no share link to revoke.",
    );
  }

  async portLinks(): Promise<Record<number, string>> {
    throw new NotSupportedError(
      "portLinks() is cloud-only; a local machine's ports are on this host (see endpoint()).",
    );
  }

  async setEnv(_env: Record<string, string>): Promise<void> {
    throw new NotSupportedError(
      "setEnv() is cloud-only for now; for a local machine use `smol machine update --name <name> -e KEY=VALUE`.",
    );
  }

  async setLabels(_labels: Record<string, string | null>): Promise<void> {
    throw new NotSupportedError("setLabels() is cloud-only for now.");
  }

  async metrics(): Promise<MachineMetrics> {
    throw new NotSupportedError("metrics() is cloud-only for now.");
  }

  async revokePortLinks(): Promise<void> {
    throw new NotSupportedError("revokePortLinks() is cloud-only; a local machine has no port links.");
  }

  async publishCacheDisk(): Promise<PublishedCacheDisk> {
    throw new NotSupportedError(
      "publishCacheDisk() is cloud-only; a local machine has no cache disk.",
    );
  }

  async checkpoint(
    output?: string,
    options: CheckpointOptions = {},
  ): Promise<PortableCheckpointInfo> {
    if (!output) {
      throw new InvalidConfigError(
        "local checkpoint capture requires an output .smolcheckpoint path.",
      );
    }
    const path = resolvePath(output);
    const store = options.store ? resolvePath(options.store) : undefined;
    const result = await this.inner.checkpoint(path, store);
    return {
      id: path,
      machineId: this.name,
      status: "available",
      sizeBytes: result.sizeBytes,
      reusedBytes: result.reusedBytes,
      arch: process.arch,
      createdAt: new Date().toISOString(),
      downloadUrl: "",
      path,
      sourcePauseMs: result.sourcePauseMs,
      elapsedMs: result.elapsedMs,
    };
  }

  async checkpoints(): Promise<PortableCheckpointInfo[]> {
    throw new NotSupportedError(
      "durable portable checkpoint listing is currently available on the cloud target.",
    );
  }

  async resize(options: ResizeOptions): Promise<MachineResources> {
    for (const [field, value] of Object.entries(options)) {
      if (value !== undefined && (!Number.isInteger(value) || value < 1)) {
        throw new InvalidConfigError(`resize ${field} must be a positive whole number`);
      }
    }
    const spec: NativeResizeConfig = {};
    if (options.cpus !== undefined) spec.cpus = options.cpus;
    if (options.memoryMb !== undefined) spec.memoryMib = options.memoryMb;
    if (options.storageGb !== undefined) spec.storageGib = options.storageGb;
    if (options.overlayGb !== undefined) spec.overlayGib = options.overlayGb;
    let r;
    try {
      r = await this.inner.resize(spec);
    } catch (e) {
      throw wrapNativeError(e);
    }
    const resources: MachineResources = { cpus: r.cpus, memoryMb: r.memoryMib };
    if (r.storageGib != null) resources.storageGb = r.storageGib;
    if (r.overlayGib != null) resources.overlayGb = r.overlayGib;
    return resources;
  }

  async fork(name: string, options?: PortSpec[] | ForkOptions): Promise<Transport> {
    // Local live-RAM CoW clone via the embedded engine. The golden must have been
    // started forkable (MachineConfig({ forkable: true })).
    const opts: ForkOptions = Array.isArray(options) ? { ports: options } : (options ?? {});
    const nativePorts = (opts.ports ?? []).map((p) => ({
      host: p.host,
      guest: p.guest,
    }));
    let clone: LocalTransport | undefined;
    try {
      clone = new LocalTransport(
        await this.inner.fork(
          name,
          nativePorts,
          opts.branchable ?? opts.checkpointable ?? false,
          opts.freezeSource ?? false,
          opts.keepMachineId ?? false,
        ),
        this.handleSignals,
        undefined,
        this.handleSignals,
      );
      await clone.waitUntilReady();
      return clone; // ctor registers for cleanup
    } catch (e) {
      await clone?.delete().catch(() => {});
      throw wrapNativeError(e);
    }
  }

  async forkBatch(opts: ForkBatchOptions): Promise<Transport[]> {
    const names = resolveBatchNames(opts, "branch");
    const nativePorts = (opts.ports ?? []).map((p) => ({
      host: p.host,
      guest: p.guest,
    }));
    const branches: LocalTransport[] = [];
    try {
      const inners = await this.inner.forkBatch(
        names,
        nativePorts,
        Math.min(8, names.length),
        opts.freezeSource ?? false,
        opts.keepMachineId ?? false,
      );
      branches.push(
        ...inners.map(
          (inner) => new LocalTransport(inner, this.handleSignals, undefined, this.handleSignals),
        ),
      );
      for (const branch of branches) {
        await branch.waitUntilReady();
      }
    } catch (e) {
      await Promise.all(branches.map((branch) => branch.delete().catch(() => {})));
      throw wrapNativeError(e);
    }
    return branches;
  }

  async assign(): Promise<{
    transport: Transport;
    leaseId: string;
    ownerToken: string;
  }> {
    throw new NotSupportedError(
      "assign() is a cloud feature: episode leases (idempotent assignment, " +
        "heartbeat, TTL reclaim) live in the control plane. On the local target " +
        "use fork()/forkBatch() directly.",
    );
  }

  async heartbeatLease(): Promise<void> {
    throw new NotSupportedError(
      "heartbeatLease() is a cloud-only lease feature.",
    );
  }

  async completeLease(): Promise<void> {
    throw new NotSupportedError(
      "completeLease() is a cloud-only lease feature.",
    );
  }

  async getLease(): Promise<Record<string, unknown>> {
    throw new NotSupportedError("getLease() is a cloud-only lease feature.");
  }
}

// ---------------------------------------------------------------------------
// Cloud (smolfleet /v1)
// ---------------------------------------------------------------------------

export interface CloudConn {
  baseUrl: string;
  apiKey: string;
  /** The caller's `fetch` (ConnectOptions.fetch), when it supplied one. */
  fetch?: typeof fetch;
  readResponseBytes?: (response: Response) => Promise<Uint8Array>;
  /** ConnectOptions.maxRetries, when the caller set it. */
  maxRetries?: number;
}

/** A cloud connection carrying the caller's transport hooks. */
function cloudConnOf(conn: ConnectOptions, baseUrl: string, apiKey: string): CloudConn {
  const cloud: CloudConn = {
    baseUrl,
    apiKey,
    ...(conn.fetch ? { fetch: conn.fetch } : {}),
    ...(conn.readResponseBytes ? { readResponseBytes: conn.readResponseBytes } : {}),
    ...(conn.maxRetries !== undefined ? { maxRetries: conn.maxRetries } : {}),
  };
  // Not enumerable, so logging or JSON.stringify of a Machine never prints the key.
  Object.defineProperty(cloud, "apiKey", { enumerable: false });
  return cloud;
}

const DEFAULT_CLOUD_URL = "https://api.smolmachines.com";

/** Default per-request timeout for cloud calls (ms). Override via opts.timeoutMs. */
const CLOUD_TIMEOUT_MS = 30_000;
// A file transfer is given time for the slowest link it should survive: a
// large file over a slow uplink must not fail at CLOUD_TIMEOUT_MS while it is
// still moving. Same floor as the Rust and Python SDKs.
const CLOUD_TRANSFER_FLOOR_BYTES_PER_S = 256 * 1024;
/** The largest file the cloud's file routes accept. */
export const CLOUD_MAX_FILE_BYTES = 100 * 1024 * 1024;

/** How long moving `bytes` may take (ms): the request timeout plus the time
 *  `bytes` needs at the floor rate. */
export function transferTimeoutMs(bytes: number): number {
  return CLOUD_TIMEOUT_MS + Math.ceil(bytes / CLOUD_TRANSFER_FLOOR_BYTES_PER_S) * 1_000;
}

/** Refuse a file the cloud would refuse, before sending any of it. */
export function checkCloudFileSize(path: string, bytes: number): void {
  if (bytes > CLOUD_MAX_FILE_BYTES) {
    throw new SmolError(
      "SMOLVM_ERROR",
      `${path} is ${(bytes / (1024 * 1024)).toFixed(1)} MiB; cloud machines accept files up to ${CLOUD_MAX_FILE_BYTES / (1024 * 1024)} MiB`,
    );
  }
}
// Starting can include a cold image pull. Keep ordinary API calls short, but
// give this explicitly long-running operation the same bounded window already
// used by checkpoint restore.
export const CLOUD_START_TIMEOUT_MS = 30 * 60 * 1_000;
// Sent on a start or resume that `waitForReady` follows: the control plane then
// checks readiness at once and answers with it, instead of leaving it to a
// periodic pass seconds later. It bounds the wait, so the poll still decides.
const WAIT_READY = "?waitReady=true";
// Grace before falling back to the guest-agent probe for a machine with no
// published port: give `ready` time to flip first, so the probe stays a last
// resort and never preempts a machine legitimately about to become ready.
const NO_PORT_READY_PROBE_GRACE_MS = 2_000;

/** Extra slack added on top of a command's own timeout when sizing the exec
 *  request timeout (ms), covering network round-trip and server-side overhead so
 *  the client never aborts before the server has had a chance to finish. */
const CLOUD_EXEC_TIMEOUT_HEADROOM_MS = 30_000;

/** The sentence a person should read from a failed response's body. The
 *  control plane answers errors as RFC 9457 problem+json, whose `detail` is the
 *  sentence; older builds sent `{"error": …}` or plain text. A JSON object
 *  yields its first string among detail, error, message and title, so a message
 *  never pastes JSON; anything else is returned trimmed, as before. */
export function errorSentence(body: string): string {
  const trimmed = body.trim();
  try {
    const parsed: unknown = JSON.parse(trimmed);
    if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
      const fields = parsed as Record<string, unknown>;
      for (const key of ["detail", "error", "message", "title"]) {
        const value = fields[key];
        if (typeof value === "string") return value.trim();
      }
    }
  } catch {
    // Not JSON: the text is the message.
  }
  return trimmed;
}

/** Percent-encode each path segment but keep the `/` separators — the smol cloud
 *  files route is a wildcard (`/files/<path>`), so slashes are meaningful while
 *  spaces/?/#/% in a filename must be escaped. */
export function encodePath(p: string): string {
  return p.split("/").map(encodeURIComponent).join("/");
}

/** The typed error for a failed cloud response, carrying what the problem
 *  body and headers say about retrying. */
async function cloudError(res: Response, what: string): Promise<SmolError> {
  const raw = await res.text().catch(() => "");
  const problem = problemOf(raw);
  const text = problem.message ?? errorSentence(raw);
  // Surface the server's correlation id (every response carries `x-request-id`)
  // in the error message — clients see the error body but not headers, so
  // without this the id is invisible and support can't correlate the call.
  const rid = res.headers.get("x-request-id");
  const code =
    problem.code === "machine_interrupted"
      ? "MACHINE_INTERRUPTED"
      : problem.reason === "version_retired"
        ? "RETIRED"
        : res.status === 404
          ? "NOT_FOUND"
          : res.status === 401
            ? "UNAUTHORIZED"
            : "SMOLVM_ERROR";
  return new SmolError(
    code,
    `${what} → ${res.status}${text ? `: ${text}` : ""}${rid ? ` [request id: ${rid}]` : ""}`,
    {
      status: res.status,
      problemCode: problem.code,
      retryable: problem.retryable ?? retryableStatus(res.status),
      retryAfterMs: retryAfterMs(res.headers.get("retry-after")),
      detail: text,
      reason: problem.reason,
      next: problem.next,
      recoveryPending: problem.recoveryPending,
    },
  );
}

/** Retries for a retryable response when the caller sets none. */
const DEFAULT_CLOUD_RETRIES = 3;
/** Longest single wait between retries (ms), whatever `Retry-After` asks. */
const MAX_RETRY_WAIT_MS = 30_000;

/** Parse a `Retry-After` header (delta-seconds or an HTTP date) into ms. */
export function retryAfterMs(header: string | null, now = Date.now()): number | undefined {
  if (!header) return undefined;
  const trimmed = header.trim();
  if (/^\d+$/.test(trimmed)) return Number(trimmed) * 1_000;
  const at = Date.parse(trimmed);
  return Number.isNaN(at) ? undefined : Math.max(0, at - now);
}

/** What a failed response's problem body says, beyond its sentence. */
function problemOf(body: string): {
  code?: string;
  retryable?: boolean;
  reason?: string;
  message?: string;
  next?: AgentNextAction[];
  recoveryPending?: boolean;
} {
  try {
    const parsed: unknown = JSON.parse(body.trim());
    if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
      const fields = parsed as Record<string, unknown>;
      return {
        ...(typeof fields.code === "string" ? { code: fields.code } : {}),
        ...(typeof fields.retryable === "boolean" ? { retryable: fields.retryable } : {}),
        ...(typeof fields.reason === "string" ? { reason: fields.reason } : {}),
        ...(typeof fields.message === "string" ? { message: fields.message } : {}),
        ...(Array.isArray(fields.next) ? { next: fields.next as AgentNextAction[] } : {}),
        ...(fields.recoveryPending === true ? { recoveryPending: true } : {}),
      };
    }
  } catch {
    // Not a problem document.
  }
  return {};
}

/** Statuses the server uses for "try again": rate limited or briefly unavailable. */
function retryableStatus(status: number): boolean {
  return status === 408 || status === 429 || status === 502 || status === 503 || status === 504;
}

/** Whether the SDK may resend a request on its own. A rate-limited request
 *  never ran, so it is always safe; an unavailable one may have, so only a
 *  call that is safe to repeat is sent again. */
export function sdkMayRetry(status: number, method: string, idempotent: boolean): boolean {
  if (status === 429) return true;
  if (!retryableStatus(status)) return false;
  return idempotent || method === "GET" || method === "HEAD" || method === "PUT" || method === "DELETE";
}

export async function cloudFetch<T = unknown>(
  conn: CloudConn,
  method: string,
  path: string,
  opts: {
    json?: unknown;
    headers?: Record<string, string>;
    body?: Buffer;
    accept?: "json" | "bytes" | "text" | "response";
    timeoutMs?: number;
    /** Caller abort; rejects with `signal.reason` rather than TIMEOUT. */
    signal?: AbortSignal | undefined;
    /** A POST that is safe to send twice (start, stop, resume). */
    idempotent?: boolean;
    /** Never send this again, whatever the failure. */
    once?: boolean;
  } = {},
): Promise<T> {
  const retries = opts.once ? 0 : Math.max(0, conn.maxRetries ?? DEFAULT_CLOUD_RETRIES);
  for (let attempt = 0; ; attempt++) {
    try {
      return await cloudFetchOnce<T>(conn, method, path, opts);
    } catch (error) {
      // A connection cut off (a control restarting, a dropped network) is
      // sent again when the call is safe to repeat, like a 502/503/504: the
      // request either never arrived or arrives twice to the same effect.
      const cutOff =
        error instanceof SmolError &&
        error.code === "CONNECTION" &&
        error.status === undefined &&
        (opts.idempotent || ["GET", "HEAD", "PUT", "DELETE"].includes(method));
      if (
        !(error instanceof SmolError) ||
        attempt >= retries ||
        (!cutOff &&
          (error.status === undefined || !sdkMayRetry(error.status, method, opts.idempotent ?? false)))
      ) {
        throw error;
      }
      const backoff = 500 * 2 ** attempt;
      const wait = Math.min(error.retryAfterMs ?? backoff, MAX_RETRY_WAIT_MS);
      await sleepUnlessAborted(wait, opts.signal);
    }
  }
}

/** Sleep `ms`, rejecting with the abort reason if `signal` fires first. */
export function sleepUnlessAborted(ms: number, signal: AbortSignal | undefined): Promise<void> {
  signal?.throwIfAborted();
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      signal?.removeEventListener("abort", onAbort);
      resolve();
    }, ms);
    const onAbort = () => {
      clearTimeout(timer);
      reject(signal?.reason);
    };
    signal?.addEventListener("abort", onAbort, { once: true });
  });
}

async function cloudFetchOnce<T = unknown>(
  conn: CloudConn,
  method: string,
  path: string,
  opts: {
    json?: unknown;
    headers?: Record<string, string>;
    body?: Buffer;
    accept?: "json" | "bytes" | "text" | "response";
    timeoutMs?: number;
    signal?: AbortSignal | undefined;
  },
): Promise<T> {
  const headers: Record<string, string> = {
    ...opts.headers,
    authorization: `Bearer ${conn.apiKey}`,
  };
  let body: BodyInit | undefined;
  if (opts.json !== undefined) {
    headers["content-type"] = "application/json";
    body = JSON.stringify(opts.json);
  } else if (opts.body !== undefined) {
    headers["content-type"] = "application/octet-stream";
    body = opts.body;
  }

  // Bound every request so a hung network call can't block the caller forever.
  opts.signal?.throwIfAborted();
  const controller = new AbortController();
  const timer = setTimeout(
    () => controller.abort(),
    opts.timeoutMs ?? CLOUD_TIMEOUT_MS,
  );
  const onAbort = () => controller.abort();
  opts.signal?.addEventListener("abort", onAbort, { once: true });
  let res: Response;
  try {
    res = await (conn.fetch ?? fetch)(`${conn.baseUrl}${path}`, {
      method,
      headers,
      body: body ?? null,
      signal: controller.signal,
    });
  } catch (e) {
    if (opts.signal?.aborted) throw opts.signal.reason;
    if ((e as Error).name === "AbortError") {
      throw new SmolError(
        "TIMEOUT",
        `cloud ${method} ${path} timed out after ${opts.timeoutMs ?? CLOUD_TIMEOUT_MS}ms`,
      );
    }
    // A caller's own fetch owns its failure modes (retries, typed errors).
    if (conn.fetch) throw e;
    throw new SmolError(
      "CONNECTION",
      `cloud request failed: ${(e as Error).message}`,
    );
  } finally {
    clearTimeout(timer);
    opts.signal?.removeEventListener("abort", onAbort);
  }
  if (!res.ok) throw await cloudError(res, `cloud ${method} ${path}`);
  if (opts.accept === "response") return res as T;
  if (opts.accept === "text") return (await res.text()) as T;
  if (opts.accept === "bytes") {
    if (conn.readResponseBytes) {
      const bytes = await conn.readResponseBytes(res);
      return Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength) as T;
    }
    try {
      return Buffer.from(await res.arrayBuffer()) as T;
    } catch (e) {
      // The body was cut off midway: a connection failure, which a download
      // (safe to repeat) is retried on.
      throw new SmolError("CONNECTION", `cloud ${method} ${path} was cut off: ${(e as Error).message}`);
    }
  }
  if (res.status === 204) return undefined as T;
  const ct = res.headers.get("content-type") ?? "";
  return (ct.includes("application/json") ? await res.json() : undefined) as T;
}

// ---------------------------------------------------------------------------
// Resumable execs
//
// A resumable exec (`/v1/machines/{id}/execs`) is a command the machine's node
// owns rather than the connection that started it. The client names it before
// the first try (a retried start is then the same start) and reads its output
// by offset: `GET .../execs/{exec}?after=<next>` answers with the output after
// `next`, and asking with `after = next` also tells the node it may drop what
// came before. A dropped connection or a control restart costs a retry: the
// same read returns the same bytes, so each byte arrives once, and the exit
// code with the last of them.
// ---------------------------------------------------------------------------

/** Seconds a read asks the control to wait for output when there is none. */
const RESUMABLE_WAIT_S = 20;
/** One read's whole budget on the wire: its wait plus room for the answer. */
const RESUMABLE_READ_TIMEOUT_MS = (RESUMABLE_WAIT_S + 30) * 1000;
/** How long failures in a row are retried before the exec is given up on
 *  (the command keeps running on the node meanwhile). */
export const RESUMABLE_BUDGET_MS = 10 * 60_000;

/** One answer from a start or a read. */
interface ResumableAnswer {
  execId?: string;
  done?: boolean;
  exitCode?: number | null;
  error?: string | null;
  next?: number;
  output?: { stream?: string; offset?: number; data?: string }[];
  lost?: { from: number; to: number } | null;
}

/** What following a resumable exec yields. */
export type ResumablePiece =
  | { kind: "stdout"; data: Buffer }
  | { kind: "stderr"; data: Buffer }
  | { kind: "lost"; from: number; to: number }
  | { kind: "end"; exitCode: number | null; error: string | null };

/** What to do with a refused request: retry it, fall back to the plain exec
 *  (a start on a control plane without resumable execs), or report it. A read
 *  is safe to repeat whatever happened; a start only when it cannot have
 *  reached a node (a gateway error, a draining control, a rate limit). */
export function resumableVerdict(
  status: number,
  code: string | undefined,
  starting: boolean,
): "retry" | "unsupported" | "fail" {
  if ([408, 429, 502, 504].includes(status)) return "retry";
  if (status === 503) {
    if (code === "machine_interrupted") return "fail";
    if (!starting || code === undefined || code === "control_draining") return "retry";
    return "fail";
  }
  if (starting && (status === 404 || status === 405 || status === 501)) return "unsupported";
  return "fail";
}

/** Send one resumable-exec request until it has an answer worth acting on. */
async function resumableRequest(
  conn: CloudConn,
  method: string,
  path: string,
  json: unknown,
  starting: boolean,
  signal: AbortSignal | undefined,
): Promise<ResumableAnswer | "unsupported"> {
  let failingSince: number | undefined;
  let attempt = 0;
  const failed = async (retryAfter?: number): Promise<boolean> => {
    failingSince ??= Date.now();
    if (Date.now() - failingSince >= RESUMABLE_BUDGET_MS) return false;
    const step = Math.min(100 * 2 ** Math.min(attempt, 5), 2_000);
    attempt++;
    const wait = retryAfter === undefined ? step : Math.min(Math.max(retryAfter, 50), 5_000);
    await sleepUnlessAborted(wait, signal);
    return true;
  };
  for (;;) {
    signal?.throwIfAborted();
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), RESUMABLE_READ_TIMEOUT_MS);
    const onAbort = () => controller.abort();
    signal?.addEventListener("abort", onAbort, { once: true });
    let status: number;
    let text: string;
    let retryAfter: number | undefined;
    try {
      const res = await (conn.fetch ?? fetch)(`${conn.baseUrl}${path}`, {
        method,
        headers: {
          authorization: `Bearer ${conn.apiKey}`,
          ...(json !== undefined ? { "content-type": "application/json" } : {}),
        },
        body: json !== undefined ? JSON.stringify(json) : null,
        signal: controller.signal,
      });
      status = res.status;
      retryAfter = retryAfterMs(res.headers.get("retry-after"));
      text = await res.text();
    } catch (e) {
      if (signal?.aborted) throw signal.reason;
      // The connection dropped or timed out: the control may be restarting,
      // and the load balancer sends the next try to a control that serves.
      if (await failed()) continue;
      throw new SmolError(
        "CONNECTION",
        `cloud ${method} ${path} kept failing; the command may still be running: ${(e as Error).message}`,
      );
    } finally {
      clearTimeout(timer);
      signal?.removeEventListener("abort", onAbort);
    }
    if (status >= 200 && status < 300) {
      try {
        failingSince = undefined;
        attempt = 0;
        return JSON.parse(text) as ResumableAnswer;
      } catch {
        // A body cut off on the way: read again.
        if (await failed()) continue;
      }
    }
    const problem = problemOf(text);
    const verdict = resumableVerdict(status, problem.code, starting);
    if (verdict === "unsupported") return "unsupported";
    if (verdict === "retry" && (await failed(retryAfter))) continue;
    throw new SmolError(
      status === 404 ? "NOT_FOUND" : status === 409 ? "CONFLICT" : status === 401 ? "UNAUTHORIZED" : "SMOLVM_ERROR",
      `cloud ${method} ${path} → ${status}: ${text.trim().slice(0, 500)}`,
      {
        status,
        ...(problem.code !== undefined ? { problemCode: problem.code } : {}),
        retryable: false,
      },
    );
  }
}

/** Run `json` (a command request) as a resumable exec in machine `id`,
 *  yielding its output once each, then its end. Yields nothing and returns
 *  `false` when the control plane (or the machine's node) has no resumable
 *  execs: the caller then uses the plain exec. */
async function* resumableExec(
  conn: CloudConn,
  id: string,
  json: Record<string, unknown>,
  signal?: AbortSignal,
): AsyncGenerator<ResumablePiece, boolean> {
  const execId = randomBytes(16).toString("hex");
  const start: Record<string, unknown> = { ...json, execId, waitSeconds: RESUMABLE_WAIT_S };
  delete start.background;
  delete start.stream;
  let answer = await resumableRequest(conn, "POST", `/v1/machines/${id}/execs`, start, true, signal);
  // An answer that is not an exec's (a catch-all route) means the control
  // plane has none.
  if (answer === "unsupported" || typeof (answer as { execId?: unknown }).execId !== "string") return false;
  let next = 0;
  for (;;) {
    if (answer === "unsupported" || typeof answer.next !== "number") {
      throw new SmolError("SMOLVM_ERROR", "the control plane stopped serving this exec");
    }
    if (answer.lost && answer.lost.to > next) {
      yield { kind: "lost", from: Math.max(answer.lost.from, next), to: answer.lost.to };
      next = answer.lost.to;
    }
    for (const chunk of answer.output ?? []) {
      const data = Buffer.from(chunk.data ?? "", "base64");
      const offset = chunk.offset ?? 0;
      const end = offset + data.length;
      if (end <= next) continue;
      if (offset > next) break; // never out of order: read again from `next`
      const fresh = data.subarray(next - offset);
      next = end;
      yield chunk.stream === "stderr" ? { kind: "stderr", data: fresh } : { kind: "stdout", data: fresh };
    }
    if (answer.done && (answer.next ?? 0) <= next) {
      // Collected: the node may forget it now rather than at its TTL.
      await (conn.fetch ?? fetch)(`${conn.baseUrl}/v1/machines/${id}/execs/${execId}`, {
        method: "DELETE",
        headers: { authorization: `Bearer ${conn.apiKey}` },
        signal: AbortSignal.timeout(10_000),
      }).catch(() => {});
      yield { kind: "end", exitCode: answer.exitCode ?? null, error: answer.error ?? null };
      return true;
    }
    answer = await resumableRequest(
      conn,
      "GET",
      `/v1/machines/${id}/execs/${execId}?after=${next}&wait=${RESUMABLE_WAIT_S}`,
      undefined,
      false,
      signal,
    );
  }
}

/** Best-effort readiness probe: a trivial in-guest exec that only succeeds once
 *  the agent is up. Used for machines with no published port, where `ready`
 *  never flips on control planes that gate readiness on a port accepting a
 *  connection. Any failure (agent not up yet, transient) → not ready; the
 *  caller keeps polling until this passes or the deadline hits. */
async function agentReachable(conn: CloudConn, id: string): Promise<boolean> {
  try {
    const result = await cloudFetch<RawExec>(conn, "POST", `/v1/machines/${id}/exec`, {
      json: { command: ["sh", "-c", "true"] },
      timeoutMs: 15_000,
    });
    return result?.exitCode === 0;
  } catch {
    return false;
  }
}

/** Poll a cloud machine until it is READY to do work; throw on error state or
 *  timeout. Mirrors the Python SDK's `_wait_for_ready`. Auth/not-found errors are
 *  fatal (re-thrown immediately); other errors are treated as transient booting.
 *
 *  Readiness is the machine's `ready` flag — true only once the guest agent is
 *  reachable (and any published port accepts). A machine reaching state
 *  `started` is NOT yet usable: the guest is still booting, and acting then is
 *  the classic teardown race (works on a slow cold start, times out on a warm
 *  one). Older control planes omit `ready`; there we fall back to the coarse
 *  `started`/`running` state so this never hangs against them.
 *  With `waitForPorts: false`, probe the agent even if ports are published:
 *  the caller must be able to exec the service before any port can open. */
/** Why waiting on a stopped cloud machine fails, and what to do instead. */
const STOPPED_HINT =
  "a stopped machine never becomes ready by waiting, so call start() first (a machine created with POST /v1/machines stays stopped until started)";

async function waitForReady(
  conn: CloudConn,
  id: string,
  timeoutMs = 120_000,
  intervalMs = 1_000,
  waitForPorts = true,
): Promise<void> {
  const start = Date.now();
  const deadline = start + timeoutMs;
  for (;;) {
    let m: MachineInfo | undefined;
    try {
      m = await cloudFetch<MachineInfo>(conn, "GET", `/v1/machines/${id}`);
    } catch (e) {
      if (
        e instanceof SmolError &&
        (e.code === "UNAUTHORIZED" || e.code === "NOT_FOUND")
      )
        throw e;
      // transient while booting — keep polling
    }
    const state = m?.state ?? undefined;
    // Prefer the unambiguous readiness signal.
    if (m?.ready === true) return;
    if (state === "error") {
      throw new SmolError(
        "SMOLVM_ERROR",
        `machine ${id} entered error state while starting`,
      );
    }
    // A machine that reached a definitively-terminal non-ready state won't
    // become ready by waiting.
    if (state === "stopped" || state === "deleted") {
      throw new SmolError(
        "SMOLVM_ERROR",
        `machine ${id} entered ${state} before becoming ready` +
          (state === "stopped" ? `; ${STOPPED_HINT}` : ""),
      );
    }
    // With deferred ports, even `started` and legacy servers' absent `ready`
    // are insufficient: only a successful in-guest exec proves agent readiness.
    if (!waitForPorts && (state === "started" || state === "running")) {
      if (await agentReachable(conn, id)) return;
    }
    // Back-compat: `ready` absent entirely → old server, gate on state.
    if (
      waitForPorts &&
      m &&
      m.ready === undefined &&
      (state === "started" || state === "running")
    )
      return;
    // A machine with NO published port never flips `ready` on control planes
    // whose readiness gates on a port accepting a connection — it would hang the
    // full timeout on the most basic create (a compute sandbox you only exec
    // into). After a grace (so `ready` can flip first and this never preempts a
    // machine legitimately about to become ready), confirm the guest agent is
    // reachable directly (a trivial exec) and treat that as ready.
    if (
      waitForPorts &&
      (state === "started" || state === "running") &&
      !m?.ports?.length &&
      Date.now() - start >= NO_PORT_READY_PROBE_GRACE_MS &&
      (await agentReachable(conn, id))
    )
      return;
    if (Date.now() >= deadline) {
      throw new SmolError(
        "TIMEOUT",
        `machine ${id} not ready after ${timeoutMs}ms (state=${state ?? "unknown"})`,
      );
    }
    await new Promise((r) => setTimeout(r, intervalMs));
  }
}

class CloudTransport implements Transport {
  /** Users this control plane has been proven to honour (see `ensureUser`). */
  private readonly verifiedUsers = new Set<string>();

  constructor(
    private readonly conn: CloudConn,
    public readonly name: string,
    private readonly id: string,
  ) {}

  /**
   * Prove the control plane honours a per-command `user` before running a real
   * command as it. An older control plane drops the unknown field and would
   * run the command as the image's default account without any sign; checking
   * the echo only after the fact would be too late. A harmless `true` whose
   * response echoes the user settles it, once per user for this handle.
   */
  private async ensureUser(user: string, signal: AbortSignal | undefined): Promise<void> {
    if (this.verifiedUsers.has(user)) return;
    const probe: CloudCommandRequest = {
      command: ["true"],
      env: {},
      cwd: null,
      timeoutSeconds: 30,
      user,
    };
    const response = await cloudFetch<unknown>(
      this.conn,
      "POST",
      `/v1/machines/${this.id}/exec`,
      { json: probe, signal },
    );
    assertCloudUserEcho(response, user);
    this.verifiedUsers.add(user);
  }

  get machineId(): string {
    return this.id;
  }

  async state(): Promise<string> {
    const m = await cloudFetch<MachineInfo>(
      this.conn,
      "GET",
      `/v1/machines/${this.id}`,
    );
    return m?.state ?? "unknown";
  }

  async ready(): Promise<boolean> {
    const m = await cloudFetch<MachineInfo>(
      this.conn,
      "GET",
      `/v1/machines/${this.id}`,
    );
    return m?.ready === true;
  }

  async readyAt(): Promise<string | null> {
    const m = await cloudFetch<MachineInfo>(
      this.conn,
      "GET",
      `/v1/machines/${this.id}`,
    );
    return m?.readyAt ?? null;
  }

  async waitUntilReady(opts?: WaitReadyOptions): Promise<void> {
    await waitForReady(this.conn, this.id, opts?.timeoutMs, opts?.intervalMs);
  }

  endpoint(port: number, path = ""): PortEndpoint {
    // Reach a PUBLISHED guest port through the control plane's authenticated
    // connect bridge — no tunnel, no public exposure. The server maps the guest
    // port to its node host-port (404 if the port isn't published, 503 if the
    // machine isn't started) and forwards WebSocket upgrades or plain HTTP.
    // Only append a sub-path when there's a non-empty segment: a bare "/" (or
    // "") must stay `connect/<port>` (no trailing slash), which the control
    // routes; `connect/<port>/` matches no route and 404s.
    const sub = path.replace(/^\/+/, "");
    const rel = sub
      ? `/v1/machines/${this.id}/connect/${port}/${sub}`
      : `/v1/machines/${this.id}/connect/${port}`;
    return {
      httpUrl: `${this.conn.baseUrl}${rel}`,
      // https → wss, http → ws (local dev endpoints).
      wsUrl: `${this.conn.baseUrl.replace(/^http/, "ws")}${rel}`,
      headers: { authorization: `Bearer ${this.conn.apiKey}` },
    };
  }

  async url(): Promise<string | null> {
    // Public ingress URL for the first published port; null until the machine
    // is started with an allocated host port (and the control plane advertises
    // a public base URL).
    const m = await cloudFetch<MachineInfo & { url?: string | null }>(
      this.conn,
      "GET",
      `/v1/machines/${this.id}`,
    );
    return m?.url ?? null;
  }

  async exec(command: string[], opts?: ExecOptions): Promise<RawExec> {
    if (!opts?.background) {
      const resumed = await this.execResumable(command, opts);
      if (resumed) return resumed;
    }
    if (opts?.user !== undefined) await this.ensureUser(opts.user, opts.signal);
    // smolfleet MachineCommandRequest: command (CommandSpec — argv array),
    // cwd, env, timeoutSeconds, user. (exactOptionalPropertyTypes: coerce undefined → null.)
    const json: CloudCommandRequest = {
      command,
      env: opts?.env ?? {},
      cwd: opts?.workdir ?? null,
      timeoutSeconds: opts?.timeout ?? null,
      ...(opts?.user !== undefined ? { user: opts.user } : {}),
      ...(opts?.background ? { background: true } : {}),
      ...(opts?.stdin !== undefined ? { stdin: stdinText(opts.stdin) ?? null } : {}),
    };
    // The command may legitimately run far longer than the default cloud
    // timeout, so size the request abort timeout off the request's own timeout
    // (plus headroom) — never below the default. The server-sent timeoutSeconds
    // above is left untouched.
    const timeoutMs =
      opts?.timeout !== undefined
        ? Math.max(
            CLOUD_TIMEOUT_MS,
            opts.timeout * 1000 + CLOUD_EXEC_TIMEOUT_HEADROOM_MS,
          )
        : CLOUD_TIMEOUT_MS;
    // `?output=` trims the response to one output family (see
    // ExecOptions.output); older control planes ignore it and send both.
    const outputQuery = opts?.output ? `?output=${opts.output}` : "";
    const r = await cloudFetch<MachineExecResponse>(
      this.conn,
      "POST",
      `/v1/machines/${this.id}/exec${outputQuery}`,
      {
        json,
        timeoutMs,
        signal: opts?.signal,
      },
    );
    // Defense in depth: the probe proved support; confirm this run too.
    if (opts?.user !== undefined) assertCloudUserEcho(r, opts.user);
    const stdout = r.stdout ?? "";
    const stderr = r.stderr ?? "";
    // `stdoutB64`/`stderrB64` are byte-exact and untruncated; the generated
    // schema type may lag the server, so read them off the raw object.
    const raw = r as Record<string, unknown>;
    // A detached command reports its pid as `pid=<n>` on stdout.
    const pidMatch = opts?.background ? /^pid=(\d+)/m.exec(stdout) : null;
    return {
      ...(pidMatch ? { pid: Number(pidMatch[1]) } : {}),
      exitCode: r.exitCode ?? 0,
      stdout,
      stderr,
      // The cloud caps the text fields at 1 MiB and flags the cut (camelCase
      // per smolfleet's MachineExecResponse).
      stdoutTruncated: r.stdoutTruncated ?? false,
      stderrTruncated: r.stderrTruncated ?? false,
      stdoutBytes: decodeExecBytes(raw.stdoutB64, stdout),
      stderrBytes: decodeExecBytes(raw.stderrB64, stderr),
    };
  }

  /** `exec` as a resumable exec: a dropped connection or a control restart
   *  while the command runs costs a retry, never output. `undefined` when the
   *  control plane has no resumable execs. */
  private async execResumable(command: string[], opts?: ExecOptions): Promise<RawExec | undefined> {
    const out: Buffer[] = [];
    const err: Buffer[] = [];
    let lost = 0;
    const gen = resumableExec(this.conn, this.id, this.commandJson(command, opts), opts?.signal);
    for (;;) {
      const step = await gen.next();
      if (step.done) {
        if (!step.value) return undefined;
        break;
      }
      const piece = step.value;
      if (piece.kind === "stdout") out.push(piece.data);
      else if (piece.kind === "stderr") err.push(piece.data);
      else if (piece.kind === "lost") lost += piece.to - piece.from;
      else {
        if (piece.exitCode === null) {
          throw new SmolError(
            "MACHINE_INTERRUPTED",
            `the command ended without an exit code: ${piece.error ?? "no reason given"}`,
          );
        }
        if (lost > 0) {
          throw new SmolError(
            "SMOLVM_ERROR",
            `the command exited ${piece.exitCode}, but ${lost} bytes of its output were dropped by the machine's node before this client read them`,
          );
        }
        const stdoutBytes = Buffer.concat(out);
        const stderrBytes = Buffer.concat(err);
        return {
          exitCode: piece.exitCode,
          stdout: stdoutBytes.toString("utf8"),
          stderr: stderrBytes.toString("utf8"),
          stdoutTruncated: false,
          stderrTruncated: false,
          stdoutBytes: new Uint8Array(stdoutBytes),
          stderrBytes: new Uint8Array(stderrBytes),
        };
      }
    }
    throw new SmolError("SMOLVM_ERROR", "the exec ended without its exit status");
  }

  /** The control plane's command request for `command`. */
  private commandJson(command: string[], opts?: ExecOptions): Record<string, unknown> {
    return {
      command,
      env: opts?.env ?? {},
      cwd: opts?.workdir ?? null,
      timeoutSeconds: opts?.timeout ?? null,
      ...(opts?.user !== undefined ? { user: opts.user } : {}),
      ...(opts?.stdin !== undefined ? { stdin: stdinText(opts.stdin) ?? null } : {}),
    };
  }

  async run(
    _image: string,
    _command: string[],
    _opts?: ExecOptions,
  ): Promise<RawExec> {
    throw new NotSupportedError(
      "run(image, …) is not available on the cloud target; create a machine from an image " +
        "via Machine.create({ image }, { target: 'cloud' }) and use exec() instead.",
    );
  }

  async *execStream(
    command: string[],
    opts?: ExecOptions,
  ): AsyncGenerator<ExecEvent> {
    const signal = opts?.signal;
    signal?.throwIfAborted();
    // A resumable exec where the control plane has them: a dropped connection
    // or a control restart mid-command resumes from the last byte received.
    {
      const gen = resumableExec(this.conn, this.id, this.commandJson(command, opts), signal);
      const decoders = { stdout: new TextDecoder(), stderr: new TextDecoder() };
      let first = true;
      for (;;) {
        const step = await gen.next();
        if (step.done) {
          if (step.value || !first) return;
          break; // no resumable execs: the plain stream below
        }
        first = false;
        const piece = step.value;
        if (piece.kind === "stdout" || piece.kind === "stderr") {
          const data = decoders[piece.kind].decode(piece.data, { stream: true });
          if (data) yield { kind: piece.kind, data };
        } else if (piece.kind === "lost") {
          yield {
            kind: "stderr",
            data: `[smol: ${piece.to - piece.from} bytes of output were dropped by the machine's node before this client read them]\n`,
          };
        } else {
          for (const kind of ["stdout", "stderr"] as const) {
            const rest = decoders[kind].decode();
            if (rest) yield { kind, data: rest };
          }
          if (piece.exitCode === null) {
            yield { kind: "error", message: piece.error ?? "the command ended without an exit code" };
          } else {
            yield { kind: "exit", exitCode: piece.exitCode };
          }
        }
      }
    }
    // A stream's response cannot echo the user, so the probe is the only check.
    if (opts?.user !== undefined) await this.ensureUser(opts.user, signal);
    const json: CloudCommandRequest = {
      command,
      env: opts?.env ?? {},
      cwd: opts?.workdir ?? null,
      timeoutSeconds: opts?.timeout ?? null,
      ...(opts?.user !== undefined ? { user: opts.user } : {}),
    };
    let res: Response;
    try {
      res = await (this.conn.fetch ?? fetch)(
        `${this.conn.baseUrl}/v1/machines/${this.id}/exec/stream`,
        {
          method: "POST",
          headers: {
            authorization: `Bearer ${this.conn.apiKey}`,
            "content-type": "application/json",
            accept: "text/event-stream",
          },
          body: JSON.stringify(json),
          signal: signal ?? null,
        },
      );
    } catch (e) {
      if (signal?.aborted) throw signal.reason;
      throw new SmolError(
        "CONNECTION",
        `cloud exec/stream failed: ${(e as Error).message}`,
      );
    }
    if (!res.ok) throw await cloudError(res, `cloud POST /v1/machines/${this.id}/exec/stream`);
    if (!res.body)
      throw new SmolError(
        "SMOLVM_ERROR",
        "exec/stream returned no response body",
      );

    // Parse the server's SSE stream: each event is `event: <kind>` + one or more
    // `data:` lines, terminated by a blank line. Multiple `data:` lines join with
    // `\n` (SSE spec); the `exit` event's data is JSON `{ exitCode }`.
    const reader = res.body.getReader();
    const decoder = new TextDecoder();
    let buf = "";
    let event = "";
    let dataLines: string[] = [];
    const flush = (): ExecEvent | undefined => {
      const kind = event;
      const data = dataLines.join("\n");
      event = "";
      dataLines = [];
      if (kind === "stdout") return { kind: "stdout", data };
      if (kind === "stderr") return { kind: "stderr", data };
      if (kind === "error") return { kind: "error", message: data };
      if (kind === "exit") {
        let exitCode = 0;
        try {
          exitCode = (JSON.parse(data) as { exitCode?: number }).exitCode ?? 0;
        } catch {
          /* leave 0 */
        }
        return { kind: "exit", exitCode };
      }
      return undefined;
    };
    try {
      for (;;) {
        let chunk: ReadableStreamReadResult<Uint8Array>;
        try {
          chunk = await reader.read();
        } catch (e) {
          if (signal?.aborted) throw signal.reason;
          throw e;
        }
        const { value, done } = chunk;
        if (done) break;
        buf += decoder.decode(value, { stream: true });
        let nl: number;
        while ((nl = buf.indexOf("\n")) >= 0) {
          const raw = buf.slice(0, nl);
          buf = buf.slice(nl + 1);
          const line = raw.endsWith("\r") ? raw.slice(0, -1) : raw;
          if (line === "") {
            const ev = flush();
            if (ev) yield ev;
          } else if (line.startsWith("event:")) {
            event = line.slice(6).trim();
          } else if (line.startsWith("data:")) {
            dataLines.push(line.slice(5).replace(/^ /, ""));
          }
        }
      }
      const ev = flush();
      if (ev) yield ev;
    } finally {
      // Stopping early (break/return/abort) must end the HTTP stream, not just
      // stop reading it.
      await reader.cancel().catch(() => {});
      reader.releaseLock();
    }
  }

  async readFile(path: string): Promise<Buffer> {
    return cloudFetch<Buffer>(
      this.conn,
      "GET",
      `/v1/machines/${this.id}/files/${encodePath(path)}`,
      {
        accept: "bytes",
        timeoutMs: transferTimeoutMs(CLOUD_MAX_FILE_BYTES),
      },
    );
  }

  async *readFileStream(path: string): AsyncGenerator<Uint8Array> {
    const route = `/v1/machines/${this.id}/files/${encodePath(path)}`;
    const res = await cloudFetch<Response>(this.conn, "GET", route, {
      accept: "response",
      timeoutMs: transferTimeoutMs(CLOUD_MAX_FILE_BYTES),
    });
    // A caller-supplied byte reader may transform the response. Honor it just
    // as readFile does, even when the injected fetch exposes a body stream.
    if (this.conn.readResponseBytes) {
      const bytes = await this.conn.readResponseBytes(res);
      if (bytes.length > 0) yield bytes;
      return;
    }
    if (!res.body) return;

    const reader = res.body.getReader();
    try {
      for (;;) {
        let timer: ReturnType<typeof setTimeout> | undefined;
        let chunk: ReadableStreamReadResult<Uint8Array>;
        try {
          chunk = await Promise.race([
            reader.read(),
            new Promise<never>((_, reject) => {
              timer = setTimeout(
                () => reject(new SmolError("TIMEOUT", `cloud GET ${route} stalled for ${CLOUD_TIMEOUT_MS}ms`)),
                CLOUD_TIMEOUT_MS,
              );
            }),
          ]);
        } finally {
          if (timer !== undefined) clearTimeout(timer);
        }
        if (chunk.done) return;
        if (chunk.value.length > 0) yield chunk.value;
      }
    } finally {
      // `break`, a thrown error, or a stalled read must close the HTTP body.
      await reader.cancel().catch(() => {});
      reader.releaseLock();
    }
  }

  async writeFile(path: string, data: Buffer, mode?: number): Promise<void> {
    checkCloudFileSize(path, data.length);
    await cloudFetch(
      this.conn,
      "PUT",
      `/v1/machines/${this.id}/files/${encodePath(path)}`,
      {
        body: data,
        timeoutMs: transferTimeoutMs(data.length),
      },
    );
    // The cloud /files PUT carries no file mode, so apply it with chmod when
    // requested — e.g. writing an executable script the caller then runs.
    if (mode !== undefined) {
      await this.exec(["chmod", mode.toString(8), path]);
    }
  }

  async pullImage(_image: string): Promise<ImageInfo> {
    throw new NotSupportedError(
      "pullImage is not available on the cloud target.",
    );
  }

  async listImages(): Promise<ImageInfo[]> {
    throw new NotSupportedError(
      "listImages is not available on the cloud target.",
    );
  }

  async sync(): Promise<void> {
    throw new NotSupportedError(
      "sync() is local-only because cloud machines cannot carry host-directory mounts.",
    );
  }

  async ports(): Promise<PublishedPort[]> {
    const m = await cloudFetch<MachineInfo>(this.conn, "GET", `/v1/machines/${this.id}`);
    return cloudPorts(m);
  }

  async setPorts(ports: PublishedPort[]): Promise<void> {
    // The cloud publishes TCP guest ports and picks each one's host port on the
    // machine's node; clients reach them through connect, tunnel and the proxy.
    if (ports.some((p) => p.protocol === "udp")) {
      throw new NotSupportedError("UDP ports are local-only; the cloud publishes TCP ports.");
    }
    const guests = [...new Set(ports.map((p) => p.guest))];
    await cloudFetch<MachineInfo>(this.conn, "PUT", `/v1/machines/${this.id}/ports`, {
      json: { ports: guests.map((port) => ({ port })) },
    });
  }

  async pack(): Promise<string> {
    throw new NotSupportedError("pack() is local-only; use checkpoint() on the cloud.");
  }

  async setCredentials(credentials: CredentialSpec[]): Promise<void> {
    // Values are stored for the account first, so the binding change can
    // hand a running machine the ones it now needs.
    await storeCloudCredentials(this.conn, credentials);
    await cloudFetch<MachineInfo>(this.conn, "PUT", `/v1/machines/${this.id}/credentials`, {
      json: { credentials: credentials.map((c) => c.name) },
    });
  }

  async updateCredentialValues(values: Record<string, string>): Promise<void> {
    // A cloud value belongs to the account's credential of that name, so it
    // changes for every machine bound to it; running ones take it at once.
    const names = Object.keys(values);
    if (names.length === 0) return;
    const stored = await cloudFetch<Schemas["CredentialInfo"][]>(this.conn, "GET", "/v1/credentials");
    for (const name of names) {
      const credential = stored.find((c) => c.name === name);
      if (!credential) {
        throw new InvalidConfigError(`no stored credential "${name}"; bind it with setCredentials first.`);
      }
      const body: Schemas["SetCredentialRequest"] = {
        envVar: credential.envVar,
        hosts: credential.hosts,
        value: values[name]!,
      };
      await cloudFetch(this.conn, "PUT", `/v1/credentials/${encodeURIComponent(name)}`, { json: body });
    }
  }

  async setNetworkPolicy(policy: NetworkPolicy): Promise<void> {
    // A running machine takes a new allow list at once; switching it to or from
    // "allow-all" needs it stopped first (409). "deny-all" is refused on a
    // machine that has run (422): restrict it to an allow list instead.
    await cloudFetch<MachineInfo>(this.conn, "PUT", `/v1/machines/${this.id}/network`, {
      json: cloudNetwork(policy),
    });
  }

  async setEnv(env: Record<string, string>): Promise<void> {
    // Replaces every variable; commands started from now on get the new set.
    await cloudFetch<MachineInfo>(this.conn, "PUT", `/v1/machines/${this.id}/env`, { json: { env } });
  }

  async setLabels(labels: Record<string, string | null>): Promise<void> {
    await cloudFetch<MachineInfo>(this.conn, "PATCH", `/v1/machines/${this.id}/labels`, { json: { labels } });
  }

  async metrics(): Promise<MachineMetrics> {
    const m = await cloudFetch<Record<string, unknown>>(this.conn, "GET", `/v1/machines/${this.id}/metrics`);
    const out: MachineMetrics = {
      machineId: String(m.machineId),
      at: String(m.at),
      state: String(m.state),
      vcpus: Number(m.vcpus),
      memoryLimitMb: Number(m.memoryLimitMb),
    };
    // A reading the node could not take comes back null; leave it out.
    for (const key of [
      "cpuMillis",
      "cpuLimitMillicpus",
      "memoryMb",
      "rssMb",
      "diskGb",
      "diskUsedMb",
      "egressBytes",
    ] as const) {
      const value = m[key];
      if (typeof value === "number") out[key] = value;
    }
    return out;
  }

  async stop(opts?: StopOptions): Promise<void> {
    refuseCloudStopOptions(opts);
    // A busy machine can take minutes to save its data.
    await cloudFetch(this.conn, "POST", `/v1/machines/${this.id}/stop`, {
      timeoutMs: CLOUD_START_TIMEOUT_MS,
      idempotent: true,
    });
  }

  async pause(): Promise<void> {
    await cloudFetch(this.conn, "POST", `/v1/machines/${this.id}/pause`, { timeoutMs: CLOUD_START_TIMEOUT_MS });
  }

  async resume(interceptor?: EgressInterceptor, waitUntilReady = true): Promise<void> {
    if (interceptor) throw new NotSupportedError("egressInterceptor is local-only.");
    await cloudFetch(this.conn, "POST", `/v1/machines/${this.id}/resume${waitUntilReady ? WAIT_READY : ""}`, {
      timeoutMs: CLOUD_START_TIMEOUT_MS,
      idempotent: true,
    });
    if (waitUntilReady) await waitForReady(this.conn, this.id);
  }

  async start(interceptor?: EgressInterceptor, waitUntilReady = true): Promise<void> {
    if (interceptor) throw new NotSupportedError("egressInterceptor is local-only.");
    // Resume a stopped machine, then wait for its agent so the handle is usable.
    await cloudFetch(this.conn, "POST", `/v1/machines/${this.id}/start${waitUntilReady ? WAIT_READY : ""}`, {
      timeoutMs: CLOUD_START_TIMEOUT_MS,
      idempotent: true,
    });
    if (waitUntilReady) await waitForReady(this.conn, this.id);
  }

  async info(): Promise<Record<string, unknown>> {
    return cloudFetch<Record<string, unknown>>(this.conn, "GET", `/v1/machines/${this.id}`);
  }

  async logs(tail: number): Promise<string> {
    return cloudFetch<string>(this.conn, "GET", `/v1/machines/${this.id}/logs?tail=${tail}`, {
      accept: "text",
    });
  }

  async exportArtifact(): Promise<Record<string, unknown>> {
    return cloudFetch<Record<string, unknown>>(this.conn, "POST", `/v1/machines/${this.id}/export`, {
      json: {},
      timeoutMs: CLOUD_START_TIMEOUT_MS,
    });
  }

  async startJob(command: string[] | string, opts: JobOptions): Promise<JobInfo> {
    // Not idempotent: a resend could start the command twice.
    return cloudFetch<JobInfo>(this.conn, "POST", `/v1/machines/${this.id}/jobs`, {
      json: {
        command,
        cwd: opts.workdir,
        env: opts.env ?? {},
        timeoutSeconds: opts.timeout,
        user: opts.user,
      },
      timeoutMs: CLOUD_START_TIMEOUT_MS,
    });
  }

  async listJobs(): Promise<JobInfo[]> {
    const out = await cloudFetch<{ jobs: JobInfo[] }>(this.conn, "GET", `/v1/machines/${this.id}/jobs`);
    return out.jobs;
  }

  async getJob(jobId: string): Promise<JobInfo> {
    return cloudFetch<JobInfo>(
      this.conn,
      "GET",
      `/v1/machines/${this.id}/jobs/${encodeURIComponent(jobId)}`,
    );
  }

  async jobOutput(jobId: string, opts: JobOutputOptions): Promise<JobOutput> {
    const q = new URLSearchParams({ stream: opts.stream ?? "stdout", offset: String(opts.offset ?? 0) });
    if (opts.limit !== undefined) q.set("limit", String(opts.limit));
    const out = await cloudFetch<{
      stream: "stdout" | "stderr";
      offset: number;
      nextOffset: number;
      data: string;
      dataB64?: string;
      eof: boolean;
    }>(this.conn, "GET", `/v1/machines/${this.id}/jobs/${encodeURIComponent(jobId)}/output?${q}`);
    const data = out.dataB64 !== undefined ? Buffer.from(out.dataB64, "base64") : Buffer.from(out.data);
    return {
      stream: out.stream,
      offset: out.offset,
      nextOffset: out.nextOffset,
      data,
      text: out.data,
      eof: out.eof,
    };
  }

  async cancelJob(jobId: string): Promise<JobInfo> {
    // Cancelling twice is harmless, so a 503 may be resent.
    return cloudFetch<JobInfo>(
      this.conn,
      "POST",
      `/v1/machines/${this.id}/jobs/${encodeURIComponent(jobId)}/cancel`,
      { idempotent: true },
    );
  }

  async delete(opts?: StopOptions): Promise<void> {
    refuseCloudStopOptions(opts);
    await cloudFetch(this.conn, "DELETE", `/v1/machines/${this.id}`);
  }

  async deleteWithUsage(): Promise<MachineUsageReport> {
    // The control plane takes a synchronous final usage sample before the
    // teardown, so the returned report is fully settled — no need to wait for
    // the periodic metering rollup.
    return await cloudFetch<MachineUsageReport>(
      this.conn,
      "DELETE",
      `/v1/machines/${this.id}?includeUsage=true`,
    );
  }

  async usage(): Promise<MachineUsageReport> {
    return await cloudFetch<MachineUsageReport>(
      this.conn,
      "GET",
      `/v1/machines/${this.id}/usage`,
    );
  }

  async share(): Promise<ShareLink> {
    const out = await cloudFetch<{ token: string; url?: string | null }>(
      this.conn,
      "POST",
      `/v1/machines/${this.id}/share`,
    );
    // The control plane omits `url` when there is no apps domain or the name is
    // not DNS-safe; the caller can still attach the token as `?t=`.
    return { token: out.token, url: out.url ?? null };
  }

  async unshare(): Promise<void> {
    await cloudFetch<unknown>(
      this.conn,
      "DELETE",
      `/v1/machines/${this.id}/share`,
    );
  }

  async portLinks(): Promise<Record<number, string>> {
    const out = await cloudFetch<{ urls?: Record<string, string> }>(
      this.conn,
      "POST",
      `/v1/machines/${this.id}/port-links`,
    );
    return Object.fromEntries(Object.entries(out.urls ?? {}).map(([port, url]) => [Number(port), url]));
  }

  async revokePortLinks(): Promise<void> {
    await cloudFetch<unknown>(this.conn, "DELETE", `/v1/machines/${this.id}/port-links`);
  }

  async publishCacheDisk(): Promise<PublishedCacheDisk> {
    // Flattening and uploading a large cache can take minutes.
    return cloudFetch<PublishedCacheDisk>(
      this.conn,
      "POST",
      `/v1/machines/${this.id}/cache-disk/publish`,
      { timeoutMs: 30 * 60 * 1000 },
    );
  }

  async checkpoint(
    output?: string,
    options: CheckpointOptions = {},
  ): Promise<PortableCheckpointInfo> {
    if (options.store) {
      throw new InvalidConfigError(
        "checkpoint stores are local-only; cloud checkpoints are managed by Smol Cloud.",
      );
    }
    if (output) {
      throw new InvalidConfigError(
        "cloud checkpoint capture returns durable metadata; use its downloadUrl to save an artifact.",
      );
    }
    return cloudFetch<PortableCheckpointInfo>(
      this.conn,
      "POST",
      `/v1/machines/${this.id}/checkpoints`,
      { timeoutMs: 30 * 60 * 1_000 },
    );
  }

  async checkpoints(): Promise<PortableCheckpointInfo[]> {
    return cloudFetch<PortableCheckpointInfo[]>(
      this.conn,
      "GET",
      `/v1/machines/${this.id}/checkpoints`,
    );
  }

  async resize(options: ResizeOptions): Promise<MachineResources> {
    // The control plane applies RAM, then CPUs, then disk on the running
    // machine. A cloud machine has one disk, so its size is `storageGb`.
    if (options.overlayGb !== undefined) {
      throw new InvalidConfigError(
        "a cloud machine has a single disk; resize it with storageGb, not overlayGb",
      );
    }
    for (const [field, value] of Object.entries(options)) {
      if (value !== undefined && (!Number.isInteger(value) || value < 1)) {
        throw new InvalidConfigError(`resize ${field} must be a positive whole number`);
      }
    }
    const body: Record<string, number> = {};
    if (options.cpus !== undefined) body.cpus = options.cpus;
    if (options.memoryMb !== undefined) body.memoryMb = options.memoryMb;
    if (options.storageGb !== undefined) body.diskGb = options.storageGb;
    const m = await cloudFetch<MachineInfo>(
      this.conn,
      "POST",
      `/v1/machines/${this.id}/resize`,
      { json: body },
    );
    const resources: MachineResources = {
      cpus: m.resources.cpus ?? 1,
      memoryMb: m.resources.memoryMb ?? 0,
    };
    if (m.resources.diskGb != null) resources.storageGb = m.resources.diskGb;
    return resources;
  }

  async fork(name: string, options?: PortSpec[] | ForkOptions): Promise<Transport> {
    // Live-RAM CoW clone on the golden's node. The control plane returns the
    // running clone; wait for its agent so the returned handle is usable.
    const opts: ForkOptions = Array.isArray(options) ? { ports: options } : (options ?? {});
    const portBody = (opts.ports ?? []).map((p) => ({
      port: p.guest,
      hostPort: p.host,
    }));
    const branchable = opts.branchable ?? opts.checkpointable ?? false;
    let clone: MachineInfo;
    try {
      clone = await cloudFetch<MachineInfo>(
        this.conn,
        "POST",
        `/v1/machines/${this.id}/branches`,
        {
          // Waits out the control plane's per-source branch queue.
          timeoutMs: CLOUD_START_TIMEOUT_MS,
          json: {
            name,
            ports: portBody,
            ...(branchable ? { branchable: true } : {}),
            ...(opts.freezeSource ? { freezeSource: true } : {}),
            ...(opts.keepMachineId ? { keepMachineId: true } : {}),
          },
        },
      );
    } catch (error) {
      // Older control planes expose only `/fork`. Retain wire compatibility
      // during the branch-vocabulary rollout.
      if (!(error instanceof SmolError) || error.code !== "NOT_FOUND") throw error;
      clone = await cloudFetch<MachineInfo>(
        this.conn,
        "POST",
        `/v1/machines/${this.id}/fork`,
        {
          // Waits out the control plane's per-source branch queue.
          timeoutMs: CLOUD_START_TIMEOUT_MS,
          json: {
            name,
            ports: portBody,
            ...(branchable ? { forkable: true } : {}),
            ...(opts.freezeSource ? { freezeSource: true } : {}),
          },
        },
      );
    }
    const cloneId = clone.id;
    const cloneName = clone.name ?? name;
    await waitForReady(this.conn, cloneId);
    return new CloudTransport(this.conn, cloneName, cloneId);
  }

  async forkBatch(opts: ForkBatchOptions): Promise<Transport[]> {
    // One transactional call: the control plane forks all clones (or none) off
    // the golden. Send the size spec raw so the server resolves names uniformly.
    const portBody = (opts.ports ?? []).map((p) => ({
      port: p.guest,
      hostPort: p.host,
    }));
    const body: Record<string, unknown> = { ports: portBody };
    if (opts.names && opts.names.length > 0) body.names = opts.names;
    if (opts.count !== undefined) body.count = opts.count;
    if (opts.namePrefix !== undefined) body.namePrefix = opts.namePrefix;
    if (opts.freezeSource) body.freezeSource = true;
    if (opts.keepMachineId) body.keepMachineId = true;
    let resp: { clones: MachineInfo[] };
    try {
      resp = await cloudFetch<{ clones: MachineInfo[] }>(
        this.conn,
        "POST",
        `/v1/machines/${this.id}/branches/batch`,
        { json: body, timeoutMs: CLOUD_START_TIMEOUT_MS },
      );
    } catch (error) {
      if (!(error instanceof SmolError) || error.code !== "NOT_FOUND") throw error;
      resp = await cloudFetch<{ clones: MachineInfo[] }>(
        this.conn,
        "POST",
        `/v1/machines/${this.id}/fork-batch`,
        { json: body, timeoutMs: CLOUD_START_TIMEOUT_MS },
      );
    }
    const clones = resp.clones ?? [];
    // Clones come back already forked/started; wait for each in parallel so every
    // returned handle is usable.
    await Promise.all(clones.map((c) => waitForReady(this.conn, c.id)));
    return clones.map(
      (c) => new CloudTransport(this.conn, c.name ?? c.id, c.id),
    );
  }

  async assign(
    opts: AssignOptions,
  ): Promise<{ transport: Transport; leaseId: string; ownerToken: string }> {
    // One idempotent call: the control plane forks + provisions ONE clone and
    // returns it only once fully installed, plus the owner token. Files are
    // base64-encoded for a binary-safe hop.
    const body: Record<string, unknown> = { leaseId: opts.leaseId };
    if (opts.task !== undefined) body.task = opts.task;
    if (opts.files) {
      body.files = Object.entries(opts.files).map(([path, content]) => ({
        path,
        contentB64: Buffer.from(content).toString("base64"),
      }));
    }
    if (opts.secrets) body.secrets = opts.secrets;
    if (opts.ports) {
      body.ports = opts.ports.map((p) => ({ port: p.guest, hostPort: p.host }));
    }
    if (opts.ttlSecs !== undefined) body.ttlSecs = opts.ttlSecs;
    if (opts.heartbeatSecs !== undefined)
      body.heartbeatSecs = opts.heartbeatSecs;
    const resp = await cloudFetch<{
      machineId: string;
      ownerToken: string;
      machine: MachineInfo;
    }>(this.conn, "POST", `/v1/machines/${this.id}/assign`, { json: body });
    await waitForReady(this.conn, resp.machineId);
    const transport = new CloudTransport(
      this.conn,
      resp.machine?.name ?? resp.machineId,
      resp.machineId,
    );
    return { transport, leaseId: opts.leaseId, ownerToken: resp.ownerToken };
  }

  async heartbeatLease(leaseId: string, ownerToken: string): Promise<void> {
    await cloudFetch(this.conn, "POST", `/v1/leases/${leaseId}/heartbeat`, {
      json: { ownerToken },
    });
  }

  async completeLease(
    leaseId: string,
    ownerToken: string,
    reason: string,
    score?: number,
    result?: unknown,
  ): Promise<void> {
    const json: Record<string, unknown> = { ownerToken, reason };
    if (score !== undefined) json.score = score;
    if (result !== undefined) json.result = result;
    await cloudFetch(this.conn, "POST", `/v1/leases/${leaseId}/complete`, {
      json,
    });
  }

  async getLease(leaseId: string): Promise<Record<string, unknown>> {
    return cloudFetch<Record<string, unknown>>(
      this.conn,
      "GET",
      `/v1/leases/${leaseId}`,
    );
  }
}

// ---------------------------------------------------------------------------
// Factory
// ---------------------------------------------------------------------------

/** Build and start the right transport for the requested target. */
// --- CLI session reuse -----------------------------------------------------
// The `smol` CLI persists its login to `~/.config/smolvm/config.toml` (the same
// path on every platform — home/.config/smolvm, not XDG or ~/Library). Reading
// its `[cloud]` table lets an SDK process inherit a `smol auth login` session
// without re-specifying credentials, matching how the CLI authenticates.
interface CliSession {
  apiKey?: string;
  endpoint?: string;
}

function readCliCloudTable(): Record<string, string> {
  let text: string;
  try {
    text = readFileSync(
      join(homedir(), ".config", "smolvm", "config.toml"),
      "utf8",
    );
  } catch {
    return {};
  }
  // Minimal, dependency-free scan of the flat, tool-written `[cloud]` table.
  const out: Record<string, string> = {};
  let inCloud = false;
  for (const raw of text.split(/\r?\n/)) {
    const s = raw.trim();
    if (s.startsWith("[") && s.endsWith("]")) {
      inCloud = s === "[cloud]";
      continue;
    }
    if (!inCloud || s.startsWith("#") || !s.includes("=")) continue;
    const i = s.indexOf("=");
    out[s.slice(0, i).trim()] = s
      .slice(i + 1)
      .trim()
      .replace(/^["']|["']$/g, "");
  }
  return out;
}

function tokenIsExpired(expiresAt: string | undefined): boolean {
  // Conservative: expired only when it parses cleanly AND is in the past, so a
  // valid key is never blocked over a formatting quirk.
  if (!expiresAt) return false;
  const ms = Date.parse(expiresAt);
  return !Number.isNaN(ms) && ms <= Date.now();
}

function cliSession(target: string | undefined): CliSession {
  if (target === "local") return {};
  const cloud = readCliCloudTable();
  const apiKey = cloud.api_key;
  if (!apiKey || tokenIsExpired(cloud.token_expires_at)) return {};
  const session: CliSession = { apiKey };
  if (cloud.endpoint) session.endpoint = cloud.endpoint;
  return session;
}

/** Does this request target the cloud?
 *
 * Only an EXPLICIT credential may select cloud: `conn.apiKey` and
 * SMOL_CLOUD_TOKEN are deliberate acts by the caller, whereas a CLI session on
 * disk is a side effect of `smol auth login` and must never flip the default
 * away from local. Letting the stored session decide sent every default
 * `Machine.create()` on a machine that had ever logged in to the cloud — and
 * failed outright once that key expired.
 */
export function selectsCloud(conn: ConnectOptions): boolean {
  if (conn.target === "cloud") return true;
  if (conn.target === "local") return false;
  return Boolean(conn.apiKey ?? process.env.SMOL_CLOUD_TOKEN);
}

// Accurate guidance for the missing-credential errors. The old text said "run
// 'smol login'" — a command that doesn't exist (it's `smol auth login`) and
// that writes to config.toml, which the SDK now reads. Point at the real path.
const NO_KEY_HINT =
  "pass { apiKey }, set SMOL_CLOUD_TOKEN, or run `smol auth login` to create a CLI session the SDK reuses";

export async function makeTransport(
  config: MachineConfig,
  conn: ConnectOptions,
): Promise<Transport> {
  // Only an EXPLICIT credential may select the cloud target. `conn.apiKey` and
  // SMOL_CLOUD_TOKEN are deliberate acts by the caller; a CLI session on disk is
  // a side effect of `smol auth login` and must not flip the default away from
  // local. Reading it here is what made every default `Machine.create()` on a
  // machine that had ever logged in go to the cloud — and fail outright once
  // that stored key expired.
  const explicitKey = conn.apiKey ?? process.env.SMOL_CLOUD_TOKEN;
  const useCloud = selectsCloud(conn);

  if (useCloud) {
    if (config.egressInterceptor || conn.egressInterceptor) throw new NotSupportedError("egressInterceptor is local-only.");
    // The cloud create API has no workload user; refuse rather than silently
    // run the workload as the image's default user.
    if (config.user !== undefined) throw new NotSupportedError("user is local-only.");
    // Cloud is settled: NOW the CLI's stored login may supply the credential
    // and endpoint, which is the reuse `smol auth login` promises.
    const { apiKey: cliKey, endpoint: cliUrl } = cliSession(conn.target);
    const key = explicitKey ?? cliKey ?? cliConfigApiKey();
    if (!key) {
      throw new InvalidConfigError(
        `cloud target requires an API key — ${NO_KEY_HINT}.`,
      );
    }
    if (!config.image) {
      throw new InvalidConfigError(
        'cloud target requires an image — pass { image } to Machine.create({ image }, { target: "cloud" }).',
      );
    }
    // Host bind-mounts are a local-only concept: a remote machine has no host
    // filesystem to bind. The cloud API has no field for them, so rather than
    // silently dropping them, reject up front. (Cloud persistent storage is
    // `filesystems` and `volumes`, not host mounts.) Published ports, by
    // contrast, ARE a cloud feature — the control plane allocates a node host
    // port for each guest port and routes ingress to it.
    if (config.mounts?.length) {
      throw new NotSupportedError(
        "host mounts are local-only and are not applied on the cloud target; " +
          "use filesystems or volumes for persistent storage instead.",
      );
    }
    const baseUrl = (
      conn.baseUrl ??
      process.env.SMOL_CLOUD_URL ??
      cliUrl ??
      DEFAULT_CLOUD_URL
    ).replace(/\/+$/, "");
    const cloudConn = cloudConnOf(conn, baseUrl, key);
    await storeCloudCredentials(cloudConn, config.credentials);

    // smolfleet CreateMachineRequest (camelCase): source (tagged), nested
    // resources, network {mode}, autoStopSeconds, ttlSeconds. Optional numeric
    // fields are omitted when unset so the server applies its own defaults
    // (exactOptionalPropertyTypes forbids passing `undefined` explicitly).
    // `noWorkspace` is newer than the generated control-plane schema.
    const createBody: CreateMachineRequest & { noWorkspace?: boolean } = {
      name: config.name ?? null,
      ...(config.resources?.noWorkspace ? { noWorkspace: true } : {}),
      ...(config.labels && Object.keys(config.labels).length ? { labels: config.labels } : {}),
      source: { type: "image", reference: config.image },
      resources: {
        ...(config.resources?.cpus !== undefined
          ? { cpus: config.resources.cpus }
          : {}),
        ...(config.resources?.memoryMb !== undefined
          ? { memoryMb: config.resources.memoryMb }
          : {}),
        diskGb: config.resources?.storageGb ?? null,
        ...(config.resources?.diskDurability !== undefined
          ? { diskDurability: config.resources.diskDurability }
          : {}),
      },
      ...(config.resources?.allowCidrs?.length ||
      config.resources?.allowHosts?.length
        ? {
            network: {
              mode: "allowCidrs" as const,
              cidrs: config.resources.allowCidrs ?? [],
              hosts: config.resources.allowHosts ?? [],
            },
          }
        : networkMode(resolveNetwork(config))),
      // Publish ports: supply only the guest port; the control plane allocates
      // the node host port (read it back from the machine info after start).
      // Publishing a port implies the virtio-net backend on the node.
      ...(config.ports?.length
        ? { ports: config.ports.map((p) => ({ port: p.guest })) }
        : {}),
      // Machine-level workload env/workdir (the same shape the CLI's deploy
      // sends: env as a plain map). Omitted entirely when unset so the server
      // applies its own defaults.
      ...(config.env && Object.keys(config.env).length
        ? { env: config.env }
        : {}),
      ...(config.workdir !== undefined ? { workdir: config.workdir } : {}),
      ...(config.credentials?.length
        ? { credentials: config.credentials.map((c) => c.name) }
        : {}),
      ...(config.cacheDisk ? { cacheDisk: cacheDiskBody(config.cacheDisk) } : {}),
      ...(config.filesystems?.length
        ? {
            remoteMounts: config.filesystems.map((f) => ({
              source: `fs://${f.name}`,
              mountPath: f.mountPath,
              readonly: f.readOnly ?? false,
            })),
          }
        : {}),
      ...(config.volumes?.length
        ? {
            mounts: config.volumes.map((v) => ({
              volume: v.name,
              mountPath: v.mountPath,
              readonly: v.readOnly ?? false,
            })),
          }
        : {}),
      autoStopSeconds: config.autoStopSeconds ?? null,
      ttlSeconds: config.ttlSeconds ?? null,
      // Forkable is a CREATE-time property: the control plane persists it and the
      // fork endpoint checks the stored flag, so it MUST be sent here. (The
      // `?forkable=true` start param only affects the boot; without this field the
      // golden is stored non-forkable and every fork() 409s.)
      ...(resolveBranchable(config) ? { forkable: true } : {}),
    };
    const created = await cloudFetch<MachineInfo>(
      cloudConn,
      "POST",
      "/v1/machines",
      {
        json: createBody,
      },
    );
    const id: string = created.id;
    const name: string = created.name ?? config.name ?? id;
    // The machine now exists on the cloud. If start/readiness fails, delete it
    // before propagating — otherwise it leaks (and bills) as an orphan.
    let startError: string | undefined;
    try {
      // Best-effort start (cloud may auto-start; waitForReady is the gate).
      // A forkable golden boots with cloneable guest RAM (memfd) so it can later
      // be forked with Machine.fork (live-RAM CoW, RL rollouts).
      const waitForPorts = (config.waitForPorts ?? conn.waitForPorts) !== false;
      const params = new URLSearchParams();
      if (resolveBranchable(config)) params.set("forkable", "true");
      if (waitForPorts) params.set("waitReady", "true");
      const query = params.toString();
      const startPath = `/v1/machines/${id}/start${query && `?${query}`}`;
      try {
        await cloudFetch(cloudConn, "POST", startPath, {
          timeoutMs: CLOUD_START_TIMEOUT_MS,
        });
      } catch (e) {
        // waitForReady decides readiness; remember why start failed so a
        // subsequent readiness failure can surface it (the machine record
        // carries no error detail of its own).
        startError = e instanceof Error ? e.message : String(e);
      }
      try {
        await waitForReady(cloudConn, id, 120_000, 1_000, waitForPorts);
      } catch (e) {
        if (startError !== undefined && e instanceof SmolError)
          throw new SmolError(
            e.code,
            `${e.message} (start failed: ${startError})`,
          );
        throw e;
      }
    } catch (e) {
      await cloudFetch(cloudConn, "DELETE", `/v1/machines/${id}`).catch(
        () => {},
      );
      throw e;
    }
    return new CloudTransport(cloudConn, name, id);
  }

  // Local embedded engine. Image machines launch their default workload before
  // create resolves, with env/workdir applied just like the cloud target.
  const name = config.name ?? generateName();
  const interceptor = config.egressInterceptor ?? conn.egressInterceptor;
  if (interceptor && resolveBranchable(config)) {
    throw new InvalidConfigError("egressInterceptor cannot be combined with branchable machines.");
  }
  let transport: LocalTransport | undefined;
  try {
    // Validate the config before loading the engine, so a config the local
    // target cannot honour fails the same way whether or not it is installed.
    const nativeConfig = toNativeConfig(name, config);
    let inner: NapiInstance;
    if (config.image?.endsWith(".smolmachine")) {
      // A packed machine (as `smolvm machine create --from`): the pack supplies
      // defaults and this config overrides them, by the engine's rules for every
      // creation path, so an option is applied or refused by name, never dropped.
      inner = await getNapiMachine().createFromPack(name, resolvePath(config.image), nativeConfig);
    } else {
      if (nativeConfig.image) {
        nativeConfig.image = await getNapiMachine().prepareImage(nativeConfig.image);
      }
      inner = new (getNapiMachine())(nativeConfig);
    }
    // A detached machine is nobody's to stop on a signal — it was created to
    // survive this process — and its branches inherit that.
    const owned = !config.detach && (conn.handleSignals ?? true);
    transport = new LocalTransport(inner, owned, interceptor, owned);
    // A forkable golden boots with memfd-backed guest RAM + a control socket so
    // it can be cloned with Machine.fork (local live-RAM fork).
    if (resolveBranchable(config)) {
      await inner.startForkable();
    } else {
      if (interceptor) await inner.start(interceptor.address, interceptor.token);
      else await inner.start();
    }
    // start/startForkable waits for the agent. A caller that must start its
    // own published service via exec cannot wait for the port before create
    // returns; it calls waitUntilReady() after installing the listener.
    if (config.waitForPorts !== false) await transport.waitUntilReady();
    return transport;
  } catch (e) {
    await transport?.delete().catch(() => {});
    throw wrapNativeError(e);
  }
}

/**
 * List the machines the selected target knows about — not only this process's:
 * locally every record in the engine's database, on the cloud every machine of
 * the account. Labels tell one owner's machines from another's.
 */
export async function listMachines(
  conn: ConnectOptions,
  options: ListOptions = {},
): Promise<MachineSummary[]> {
  const explicitKey = conn.apiKey ?? process.env.SMOL_CLOUD_TOKEN;
  let all: MachineSummary[];
  if (!selectsCloud(conn)) {
    let rows;
    try {
      rows = await getNapiMachine().list();
    } catch (e) {
      throw wrapNativeError(e);
    }
    all = rows.map((r) => ({
      name: r.name,
      id: r.name,
      state: r.state,
      ...(r.image != null && { image: r.image }),
      labels: r.labels,
      ...(r.pid != null && { pid: r.pid }),
      persistent: r.persistent,
      detached: r.detached,
      branchable: r.branchable,
      createdAt: new Date(r.createdAt * 1000).toISOString(),
      resources: {
        cpus: r.resources.cpus,
        memoryMib: r.resources.memoryMib,
        storageGib: r.resources.storageGib,
      },
      ports: r.ports.map((p) => ({
        host: p.host,
        guest: p.guest,
        protocol: p.protocol === "udp" ? ("udp" as const) : ("tcp" as const),
      })),
    }));
  } else {
    // As in connectTransport: the CLI-login fallback applies only once the
    // cloud target is already selected.
    const { apiKey: cliKey, endpoint: cliUrl } = cliSession(conn.target);
    const key = explicitKey ?? cliKey ?? cliConfigApiKey();
    if (!key) {
      throw new InvalidConfigError(`list requires an API key — ${NO_KEY_HINT}.`);
    }
    const baseUrl = (
      conn.baseUrl ??
      process.env.SMOL_CLOUD_URL ??
      cliUrl ??
      DEFAULT_CLOUD_URL
    ).replace(/\/+$/, "");
    // The control plane filters by label itself; the client-side filter below
    // stays as the backstop for an older control plane that ignores it.
    const labelQuery = Object.entries(options.labels ?? {})
      .map(([k, v]) => `label=${encodeURIComponent(`${k}=${v}`)}`)
      .join("&");
    const listed = await cloudFetch<{ machines?: MachineInfo[] } | MachineInfo[]>(
      cloudConnOf(conn, baseUrl, key),
      "GET",
      `/v1/machines${labelQuery ? `?${labelQuery}` : ""}`,
    );
    // Anything but a machine list (a proxy's page, a wrong base URL) is an
    // error, not an account with no machines.
    const rows = Array.isArray(listed)
      ? listed
      : Array.isArray((listed as { machines?: unknown } | undefined)?.machines)
        ? (listed as { machines: MachineInfo[] }).machines
        : undefined;
    if (!rows) {
      throw new SmolError("SMOLVM_ERROR", `cloud GET /v1/machines at ${baseUrl} did not return a machine list`);
    }
    all = rows.map((m) => ({
      name: m.name ?? m.id,
      id: m.id,
      state: m.state,
      ...(m.source?.type === "image" && { image: m.source.reference }),
      labels: (m as { labels?: Record<string, string> }).labels ?? {},
      persistent: !m.ephemeral,
      // Remote machines never depend on a client process.
      detached: true,
      branchable: m.branchable ?? m.forkable ?? false,
      createdAt: m.createdAt,
      ...(m.resources?.cpus != null &&
        m.resources.memoryMb != null && {
          resources: {
            cpus: m.resources.cpus,
            memoryMib: m.resources.memoryMb,
            storageGib: m.resources.diskGb ?? 20,
          },
        }),
      ...(m.ports && {
        ports: m.ports.map((p) => ({
          ...(p.hostPort != null && { host: p.hostPort }),
          guest: p.port,
          protocol: (p as { protocol?: string }).protocol === "udp" ? ("udp" as const) : ("tcp" as const),
        })),
      }),
    }));
  }
  const want = Object.entries(options.labels ?? {});
  if (want.length === 0) return all;
  return all.filter((m) => want.every(([k, v]) => m.labels[k] === v));
}

/**
 * A handle to an existing machine that does not start it or wait for it —
 * to read its state, stop, resize or delete it. Locally it fails with
 * `NOT_FOUND` when no machine has that name; on the cloud it looks the
 * machine up by id or name.
 */
export async function openTransport(id: string, conn: ConnectOptions): Promise<Transport> {
  if (!selectsCloud(conn)) {
    try {
      return new LocalTransport(getNapiMachine().open(id), false, undefined, conn.handleSignals ?? true);
    } catch (e) {
      throw wrapNativeError(e);
    }
  }
  // The cloud connect looks the machine up without starting it, and waits
  // for nothing unless asked to.
  const { waitForPorts: _ignored, ...rest } = conn;
  return connectTransport(id, rest);
}

/**
 * Delete a machine by name or id without a handle, whether or not it runs,
 * and without booting it. Deleting a machine that does not exist succeeds.
 */
export async function deleteMachine(
  id: string,
  conn: ConnectOptions,
  opts?: StopOptions,
): Promise<void> {
  if (!selectsCloud(conn)) {
    try {
      await getNapiMachine().deleteByName(id, opts && { drainSecs: opts.drainSecs });
    } catch (e) {
      throw wrapNativeError(e);
    }
    return;
  }
  refuseCloudStopOptions(opts);
  const transport = await openTransport(id, conn);
  await transport.delete();
}

/**
 * Attach to an EXISTING machine without creating a new one — for driving a
 * machine made elsewhere (another process, the console, the API).
 *  - local: re-opens a persisted machine by NAME, starting it if stopped.
 *  - cloud: looks up the machine by id (throws NOT_FOUND otherwise).
 */
export async function connectTransport(
  id: string,
  conn: ConnectOptions,
): Promise<Transport> {
  // Only an EXPLICIT credential may select the cloud target. `conn.apiKey` and
  // SMOL_CLOUD_TOKEN are deliberate acts by the caller; a CLI session on disk is
  // a side effect of `smol auth login` and must not flip the default away from
  // local. Reading it here is what made every default `Machine.create()` on a
  // machine that had ever logged in go to the cloud — and fail outright once
  // that stored key expired.
  const explicitKey = conn.apiKey ?? process.env.SMOL_CLOUD_TOKEN;
  const useCloud = selectsCloud(conn);
  if (!useCloud) {
    // Local: start-or-reconnect to the named machine via the native engine.
    try {
      // Connecting borrows an existing machine. A signal in this client must
      // not stop a durable checkpoint owned by another process/controller.
      // The native connect boots off the JavaScript thread, so a slow boot
      // does not hold the event loop.
      const transport = new LocalTransport(
        conn.egressInterceptor
          ? await getNapiMachine().connect(id, conn.egressInterceptor.address, conn.egressInterceptor.token)
          : await getNapiMachine().connect(id),
        false,
        conn.egressInterceptor,
        conn.handleSignals ?? true,
      );
      // Frozen and durably paused machines are intentionally not agent-ready.
      // A paused machine must be resumed explicitly before it can serve work.
      const state = await transport.state();
      if (state !== "frozen" && state !== "paused" && state !== "pausing" && conn.waitForPorts !== false) {
        await transport.waitUntilReady();
      }
      return transport;
    } catch (e) {
      throw wrapNativeError(e);
    }
  }
  if (conn.egressInterceptor) throw new NotSupportedError("egressInterceptor is local-only.");
  // As in makeTransport: the CLI-login fallback applies only once the cloud
  // target is already selected.
  const { apiKey: cliKey, endpoint: cliUrl } = cliSession(conn.target);
  const key = explicitKey ?? cliKey ?? cliConfigApiKey();
  if (!key) {
    throw new InvalidConfigError(
      `connect requires an API key — ${NO_KEY_HINT}.`,
    );
  }
  const baseUrl = (
    conn.baseUrl ??
    process.env.SMOL_CLOUD_URL ??
    cliUrl ??
    DEFAULT_CLOUD_URL
  ).replace(/\/+$/, "");
  const cloudConn = cloudConnOf(conn, baseUrl, key);
  // Resolve like the CLI does: try the id path first, and when that 404s,
  // list machines and match by NAME. `machine.name` returns the human name,
  // so `Machine.connect(other.name)` — the natural composition of this API —
  // must work, not just the raw `mach-…` id.
  let m: MachineInfo;
  try {
    m = await cloudFetch<MachineInfo>(cloudConn, "GET", `/v1/machines/${id}`);
  } catch (e) {
    if (!/404/.test(String(e))) throw e;
    const listed = await cloudFetch<
      { machines?: MachineInfo[] } | MachineInfo[]
    >(cloudConn, "GET", "/v1/machines");
    const all = Array.isArray(listed) ? listed : (listed.machines ?? []);
    const hit = all.find((x) => x.name === id || x.id === id);
    if (!hit) throw e;
    m = hit;
  }
  const resolvedId = m.id ?? id;
  if (conn.waitForPorts === false && m.state !== "frozen") {
    await waitForReady(cloudConn, resolvedId, 120_000, 1_000, false);
  }
  return new CloudTransport(cloudConn, m.name ?? id, resolvedId);
}

/** Restore a durable cloud checkpoint into a new machine, then return only once
 * the restored guest is ready. */
/** Delete one local checkpoint artifact or durable cloud checkpoint. */
export async function deleteCheckpointTransport(
  checkpointId: string,
  conn?: ConnectOptions,
): Promise<void> {
  if (!checkpointId) throw new InvalidConfigError("checkpoint id is required.");
  conn ??= { target: looksLikeLocalCheckpoint(checkpointId) ? "local" : "cloud" };
  if (!selectsCloud(conn)) {
    try {
      unlinkSync(resolvePath(checkpointId));
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === "ENOENT") {
        throw new SmolError("NOT_FOUND", `no checkpoint at ${checkpointId}`);
      }
      throw error;
    }
    return;
  }
  const cloudConn = cloudConnFor(conn, "deleteCheckpoint");
  await cloudFetch(cloudConn, "DELETE", `/v1/checkpoints/${encodeURIComponent(checkpointId)}`);
}

export async function restoreCheckpointTransport(
  checkpointId: string,
  name: string,
  conn?: ConnectOptions,
  options?: RestoreCheckpointOptions,
): Promise<Transport> {
  if (!checkpointId || !name) {
    throw new InvalidConfigError("checkpoint id and restored machine name are required.");
  }
  conn ??= { target: looksLikeLocalCheckpoint(checkpointId) ? "local" : "cloud" };
  if (!selectsCloud(conn)) {
    if (options?.cacheDisk) {
      throw new InvalidConfigError("cacheDisk is cloud-only: a local restore has no cache slot.");
    }
    const path = resolvePath(checkpointId);
    let restored: LocalTransport | undefined;
    try {
      const handleSignals = conn.handleSignals ?? true;
      restored = new LocalTransport(
        getNapiMachine().restoreCheckpoint(name, path, options?.keepIdentity),
        handleSignals,
        undefined,
        handleSignals,
      );
      // Between install and first boot: the one moment a restored machine's
      // policy can be its own rather than the checkpoint's.
      if (options?.networkPolicy !== undefined) await restored.setNetworkPolicy(options.networkPolicy);
      await restored.start();
      return restored;
    } catch (error) {
      if (restored) await restored.delete().catch(() => {});
      throw wrapNativeError(error);
    }
  }
  if (options?.keepIdentity) {
    throw new InvalidConfigError(
      "keepIdentity is local-only: a cloud restore always gives the new machine its own identity.",
    );
  }
  const cloudConn = cloudConnFor(conn, "restoreCheckpoint");
  // A checkpoint file taken on this computer is uploaded first.
  const checkpoint = isCheckpointFile(checkpointId)
    ? (await uploadCheckpointFile(cloudConn, resolvePath(checkpointId))).id
    : checkpointId;
  const created = await cloudFetch<MachineInfo>(
    cloudConn,
    "POST",
    `/v1/checkpoints/${encodeURIComponent(checkpoint)}/restore`,
    {
      json: {
        name,
        ...(options?.networkPolicy !== undefined
          ? { network: cloudNetwork(options.networkPolicy) }
          : {}),
        ...(options?.cacheDisk ? { cacheDisk: cacheDiskBody(options.cacheDisk) } : {}),
      },
    },
  );
  const id = created.id;
  try {
    await cloudFetch(cloudConn, "POST", `/v1/machines/${id}/start${WAIT_READY}`, {
      timeoutMs: 30 * 60 * 1_000,
    });
    await waitForReady(cloudConn, id);
  } catch (error) {
    await cloudFetch(cloudConn, "DELETE", `/v1/machines/${id}`).catch(() => {});
    throw error;
  }
  return new CloudTransport(cloudConn, created.name ?? name, id);
}

function cacheDiskBody(ref: CacheDiskRef): Schemas["MachineCacheDiskSpec"] {
  return {
    cache: ref.cache,
    ...(ref.version !== undefined ? { version: ref.version } : {}),
    ...(ref.mountPath !== undefined ? { mountPath: ref.mountPath } : {}),
    ...(ref.slot ? { slot: true } : {}),
  };
}

/** The control plane and key a cloud operation uses: explicit options, then
 *  the environment, then the CLI session. */
export function cloudConnFor(conn: ConnectOptions, operation: string): CloudConn {
  const explicitKey = conn.apiKey ?? process.env.SMOL_CLOUD_TOKEN;
  const { apiKey: cliKey, endpoint: cliUrl } = cliSession(conn.target);
  const key = explicitKey ?? cliKey ?? cliConfigApiKey();
  if (!key) {
    throw new InvalidConfigError(`${operation} requires an API key — ${NO_KEY_HINT}.`);
  }
  const baseUrl = (
    conn.baseUrl ??
    process.env.SMOL_CLOUD_URL ??
    cliUrl ??
    DEFAULT_CLOUD_URL
  ).replace(/\/+$/, "");
  return cloudConnOf(conn, baseUrl, key);
}

/** Create a cache disk; its version 0 is an empty filesystem. Cloud only. */
export function createCacheDisk(
  options: CreateCacheDiskOptions,
  conn: ConnectOptions = {},
): Promise<CacheDiskInfo> {
  return cloudFetch<CacheDiskInfo>(cloudConnFor(conn, "CacheDisk.create"), "POST", "/v1/cache-disks", {
    json: {
      name: options.name,
      ...(options.sizeGb !== undefined ? { sizeGb: options.sizeGb } : {}),
      ...(options.mountPath !== undefined ? { mountPath: options.mountPath } : {}),
    },
  });
}

/** Every cache disk in the account, versions newest first. Cloud only. */
export async function listCacheDisks(conn: ConnectOptions = {}): Promise<CacheDiskInfo[]> {
  const out = await cloudFetch<{ cacheDisks: CacheDiskInfo[] }>(
    cloudConnFor(conn, "CacheDisk.list"),
    "GET",
    "/v1/cache-disks",
  );
  return out.cacheDisks;
}

/** One cache disk by id or name. Cloud only. */
export function getCacheDisk(idOrName: string, conn: ConnectOptions = {}): Promise<CacheDiskInfo> {
  return cloudFetch<CacheDiskInfo>(
    cloudConnFor(conn, "CacheDisk.get"),
    "GET",
    `/v1/cache-disks/${encodeURIComponent(idOrName)}`,
  );
}

/** Delete a cache disk and all its versions; refused while a machine uses it. Cloud only. */
export async function deleteCacheDisk(idOrName: string, conn: ConnectOptions = {}): Promise<void> {
  await cloudFetch<unknown>(
    cloudConnFor(conn, "CacheDisk.delete"),
    "DELETE",
    `/v1/cache-disks/${encodeURIComponent(idOrName)}`,
  );
}

/** Create an empty filesystem. Cloud only. */
export async function createFilesystem(
  options: CreateFilesystemOptions,
  conn: ConnectOptions = {},
): Promise<void> {
  await cloudFetch<unknown>(cloudConnFor(conn, "Filesystem.create"), "POST", "/v1/filesystems", {
    json: { name: options.name, shared: !options.singleWriter },
  });
}

/** Every filesystem in the account. Cloud only. */
export function listFilesystems(conn: ConnectOptions = {}): Promise<FilesystemInfo[]> {
  return cloudFetch<FilesystemInfo[]>(cloudConnFor(conn, "Filesystem.list"), "GET", "/v1/filesystems");
}

/** Delete a filesystem and its files. Cloud only. */
export async function deleteFilesystem(
  name: string,
  options: { force?: boolean } = {},
  conn: ConnectOptions = {},
): Promise<void> {
  // Once: a repeat could delete a filesystem made again under the name.
  await cloudFetch<unknown>(
    cloudConnFor(conn, "Filesystem.delete"),
    "DELETE",
    `/v1/filesystems/${encodeURIComponent(name)}${options.force ? "?force=true" : ""}`,
    { once: true },
  );
}

/** Create an empty volume. Cloud only. */
export function createVolume(options: CreateVolumeOptions, conn: ConnectOptions = {}): Promise<VolumeInfo> {
  return cloudFetch<VolumeInfo>(cloudConnFor(conn, "Volume.create"), "POST", "/v1/volumes", {
    // Named, so a service without durable volumes refuses rather than handing
    // back one that is lost with its host.
    json: { name: options.name, sizeGb: options.sizeGb, backend: "mighty" },
  });
}

/** Every volume in the account. Cloud only. */
export function listVolumes(conn: ConnectOptions = {}): Promise<VolumeInfo[]> {
  return cloudFetch<VolumeInfo[]>(cloudConnFor(conn, "Volume.list"), "GET", "/v1/volumes");
}

/** One volume by id. Cloud only. */
export function getVolume(id: string, conn: ConnectOptions = {}): Promise<VolumeInfo> {
  return cloudFetch<VolumeInfo>(
    cloudConnFor(conn, "Volume.get"),
    "GET",
    `/v1/volumes/${encodeURIComponent(id)}`,
  );
}

/** Delete a volume and its data by id. Cloud only. */
export async function deleteVolume(id: string, conn: ConnectOptions = {}): Promise<void> {
  await cloudFetch<unknown>(
    cloudConnFor(conn, "Volume.delete"),
    "DELETE",
    `/v1/volumes/${encodeURIComponent(id)}`,
  );
}

/** Upload a checkpoint file to the cloud; see {@link uploadCheckpointFile}. */
export function uploadCheckpoint(
  path: string,
  conn: ConnectOptions = {},
  onProgress?: (sent: number, total: number) => void,
): Promise<CloudCheckpointInfo> {
  return uploadCheckpointFile(cloudConnFor(conn, "uploadCheckpoint"), resolvePath(path), onProgress);
}

function isCheckpointFile(checkpoint: string): boolean {
  try {
    return statSync(checkpoint).isFile();
  } catch {
    return false;
  }
}

/** A checkpoint as the cloud describes it. */
export interface CloudCheckpointInfo {
  id: string;
  status: string;
  sizeBytes: number;
  arch: string;
  createdAt: string;
}

const UPLOAD_PARALLELISM = 4;
const UPLOAD_PART_ATTEMPTS = 4;

/** Upload a `.checkpoint` file captured on this computer so it can be
 *  restored in the cloud. The bytes go straight to object storage in parallel
 *  parts; the cloud then reads the checkpoint's own manifest. */
export async function uploadCheckpointFile(
  conn: CloudConn,
  path: string,
  onProgress?: (sent: number, total: number) => void,
): Promise<CloudCheckpointInfo> {
  const size = statSync(path).size;
  const upload = await cloudFetch<{
    checkpoint: CloudCheckpointInfo;
    partSizeBytes: number;
    uploadUrls: string[];
  }>(conn, "POST", "/v1/checkpoints", { json: { sizeBytes: size } });
  const sent = new Array<number>(upload.uploadUrls.length).fill(0);
  const report = () => onProgress?.(sent.reduce((a, b) => a + b, 0), size);
  let next = 0;
  const worker = async () => {
    for (;;) {
      const part = next++;
      if (part >= upload.uploadUrls.length) return;
      const start = part * upload.partSizeBytes;
      const length = Math.min(upload.partSizeBytes, size - start);
      for (let attempt = 0; ; attempt++) {
        try {
          await putPart(upload.uploadUrls[part]!, path, start, length, (n) => {
            sent[part] = n;
            report();
          });
          break;
        } catch (error) {
          sent[part] = 0;
          if (attempt + 1 >= UPLOAD_PART_ATTEMPTS) throw error;
          await new Promise((r) => setTimeout(r, 2_000 * 2 ** attempt));
        }
      }
    }
  };
  await Promise.all(
    Array.from({ length: Math.min(UPLOAD_PARALLELISM, upload.uploadUrls.length) }, worker),
  );
  return cloudFetch<CloudCheckpointInfo>(
    conn,
    "POST",
    `/v1/checkpoints/${encodeURIComponent(upload.checkpoint.id)}/complete`,
    { timeoutMs: 30 * 60 * 1_000 },
  );
}

/** PUT one slice of a file to a pre-signed URL. */
function putPart(
  url: string,
  path: string,
  start: number,
  length: number,
  onSent: (bytes: number) => void,
): Promise<void> {
  return new Promise((resolve, reject) => {
    const send = url.startsWith("http://") ? httpRequest : httpsRequest;
    const request = send(url, {
      method: "PUT",
      headers: { "content-length": String(length) },
    });
    request.on("response", (response) => {
      const chunks: Buffer[] = [];
      response.on("data", (chunk: Buffer) => chunks.push(chunk));
      response.on("end", () => {
        const status = response.statusCode ?? 0;
        if (status >= 200 && status < 300) resolve();
        else
          reject(
            new SmolError(
              "CONNECTION",
              `upload part at byte ${start} failed: ${status} ${Buffer.concat(chunks).toString().slice(0, 300)}`,
            ),
          );
      });
    });
    request.on("error", reject);
    if (length === 0) {
      request.end();
      return;
    }
    let sentBytes = 0;
    const stream = createReadStream(path, { start, end: start + length - 1 });
    stream.on("data", (chunk) => {
      sentBytes += chunk.length;
      onSent(sentBytes);
    });
    stream.on("error", reject);
    stream.pipe(request);
  });
}

function looksLikeLocalCheckpoint(checkpoint: string): boolean {
  return (
    existsSync(checkpoint) ||
    checkpoint.endsWith(".smolcheckpoint") ||
    checkpoint.startsWith(".") ||
    checkpoint.startsWith("/") ||
    checkpoint.includes("/") ||
    checkpoint.includes("\\")
  );
}
