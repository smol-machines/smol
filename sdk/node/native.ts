/** Typed bridge to the generated NAPI addon.
 *
 *  At runtime this loads `./binding.js` (produced by `napi build` and copied
 *  into `dist/` by the `bundle:native` step). The native interface is declared
 *  here so the TypeScript layer type-checks **without** requiring the native
 *  build to have run — the generated `binding.d.ts` is not part of `tsc`'s graph.
 *
 *  Field names use napi-rs's default snake_case→camelCase conversion.
 */

export interface NativeEnvVar {
  key: string;
  value: string;
}

export interface NativeExecOptions {
  env?: NativeEnvVar[] | undefined;
  workdir?: string | undefined;
  timeoutSecs?: number | undefined;
  user?: string | undefined;
  stdin?: string | undefined;
}

export interface NativeStopOptions {
  drainSecs?: number | undefined;
  timeoutSecs?: number | undefined;
}

export interface NativeHostMount {
  source: string;
  target: string;
  readOnly?: boolean | undefined;
  staged?: boolean | undefined;
}

export interface NativePortMapping {
  host: number;
  guest: number;
}

export interface NativeResources {
  cpus?: number | undefined;
  memoryMib?: number | undefined;
  network?: boolean | undefined;
  allowedCidrs?: string[] | undefined;
  allowedHosts?: string[] | undefined;
  storageGib?: number | undefined;
  overlayGib?: number | undefined;
  gpu?: boolean | undefined;
  gpuVramMib?: number | undefined;
  diskDurability?: "full" | "deferred" | undefined;
  cuda?: boolean | undefined;
  noWorkspace?: boolean | undefined;
  networkBackend?: string | undefined;
}

export interface NativeMachineConfig {
  name: string;
  image?: string | undefined;
  env?: NativeEnvVar[] | undefined;
  workdir?: string | undefined;
  user?: string | undefined;
  mounts?: NativeHostMount[] | undefined;
  ports?: NativePortMapping[] | undefined;
  resources?: NativeResources | undefined;
  persistent?: boolean | undefined;
  forkable?: boolean | undefined;
  detached?: boolean | undefined;
  labels?: Record<string, string> | undefined;
  credentials?: NativeCredential[] | undefined;
}

export interface NativeCredential {
  name: string;
  envVar: string;
  hosts: string[];
  methods?: string[] | undefined;
  value?: string | undefined;
}

export interface NativeMachineSummary {
  name: string;
  state: string;
  image?: string | undefined;
  labels: Record<string, string>;
  pid?: number | undefined;
  persistent: boolean;
  detached: boolean;
  branchable: boolean;
  createdAt: number;
  resources: { cpus: number; memoryMib: number; storageGib: number; overlayGib: number };
  ports: { host: number; guest: number; protocol: string }[];
}

export interface NativeExecResult {
  exitCode: number;
  stdout: string;
  stderr: string;
}

export interface NativeImageInfo {
  reference: string;
  digest: string;
  size: number;
  architecture: string;
  os: string;
}

export interface NativeCheckpointResult {
  sizeBytes: number;
  reusedBytes: number;
  sourcePauseMs: number;
  elapsedMs: number;
}

export interface NativeResizeConfig {
  cpus?: number;
  memoryMib?: number;
  storageGib?: number;
  overlayGib?: number;
}

export interface NativeMachineResources {
  cpus: number;
  memoryMib: number;
  storageGib?: number;
  overlayGib?: number;
}

export interface NativeExecStreamEvent {
  kind: string;
  data?: string;
  exitCode?: number;
  message?: string;
}

/** A live exec stream: `next()` resolves the next event, or `null` at end. */
export interface NativeExecStream {
  next(): Promise<NativeExecStreamEvent | null>;
  /** Kill the command; pending and later `next()` calls resolve `null`. */
  kill(): void;
}

export interface NapiMachine {
  readonly name: string;
  readonly pid?: number;
  readonly isRunning: boolean;
  state(): string;
  hostPort(guestPort: number): number | null;
  guestPorts(): number[];
  start(interceptorAddress?: string, interceptorToken?: string): Promise<void>;
  startForkable(): Promise<void>;
  checkpoint(output: string, store?: string): Promise<NativeCheckpointResult>;
  resize(spec: NativeResizeConfig): Promise<NativeMachineResources>;
  fork(
    name: string,
    ports?: NativePortMapping[],
    checkpointable?: boolean,
    freezeSource?: boolean,
    keepMachineId?: boolean,
  ): Promise<NapiMachine>;
  forkBatch(
    names: string[],
    ports?: NativePortMapping[],
    parallel?: number,
    freezeSource?: boolean,
    keepMachineId?: boolean,
  ): Promise<NapiMachine[]>;
  exec(
    command: string[],
    options?: NativeExecOptions,
  ): Promise<NativeExecResult>;
  execBackground(command: string[], options?: NativeExecOptions): Promise<number>;
  run(
    image: string,
    command: string[],
    options?: NativeExecOptions,
  ): Promise<NativeExecResult>;
  pullImage(image: string): Promise<NativeImageInfo>;
  listImages(): Promise<NativeImageInfo[]>;
  writeFile(
    path: string,
    data: Buffer,
    options?: { mode?: number },
  ): Promise<void>;
  readFile(path: string): Promise<Buffer>;
  execStream(command: string[], options?: NativeExecOptions): NativeExecStream;
  sync(): Promise<void>;
  setEgressPolicy(policy: { network: boolean; cidrs?: string[]; hosts?: string[] }): void;
  setCredentials(credentials: NativeCredential[]): Promise<void>;
  updateCredentialValues(values: Record<string, string>): Promise<void>;
  stop(options?: NativeStopOptions): Promise<void>;
  publishedPorts(): { host: number; guest: number; protocol: string }[];
  setPorts(ports: { host: number; guest: number; protocol: string }[]): Promise<void>;
  pack(output: string): Promise<string>;
  pause(): Promise<void>;
  resume(interceptorAddress?: string, interceptorToken?: string): Promise<void>;
  delete(options?: NativeStopOptions): Promise<void>;
}

export interface NapiMachineCtor {
  new (config: NativeMachineConfig): NapiMachine;
  prepareImage(image: string): Promise<string>;
  connect(name: string, interceptorAddress?: string, interceptorToken?: string): Promise<NapiMachine>;
  open(name: string): NapiMachine;
  deleteByName(name: string, options?: NativeStopOptions): Promise<void>;
  createFromPack(name: string, pack: string, config?: NativeMachineConfig): Promise<NapiMachine>;
  list(): Promise<NativeMachineSummary[]>;
  restoreCheckpoint(name: string, artifact: string, keepIdentity?: boolean): NapiMachine;
  exportCheckpoint(source: string, output: string): number;
  pruneCheckpointStore(store: string): number;
  setSeedDigestTtl(seconds: number): void;
  checkHost(): NativeHostAvailability;
}

export interface NativeHostAvailability {
  available: boolean;
  code?: string | undefined;
  reason?: string | undefined;
}

import { PLATFORM_PACKAGES, wireBundledAssets, type RuntimeAssets } from "./assets";
import { InvalidConfigError } from "./errors";
import { requireFrom, sdkDir } from "./runtime-require";

/** Explain a failed addon load in terms of the per-platform package that
 *  carries it. The usual causes are an unsupported platform, an install with
 *  `--omit=optional`, or a lockfile written on another OS/arch that recorded no
 *  entry for this platform's package (a long-standing npm behavior with
 *  platform-gated optional dependencies). */
function missingPlatformPackageError(cause: unknown): Error {
  const platformArch = `${process.platform}-${process.arch}`;
  const pkg = PLATFORM_PACKAGES[platformArch];
  const detail = cause instanceof Error ? cause.message : String(cause);
  const hint = pkg
    ? `The local engine for ${platformArch} ships in the optional package "${pkg}", ` +
      `which is not installed. Reinstall without --omit=optional, or add it ` +
      `explicitly (npm install ${pkg}); if your lockfile was generated on another ` +
      `platform, regenerate it on this one.`
    : `No prebuilt local engine exists for ${platformArch}. The cloud transport ` +
      `(ConnectOptions({ target: "cloud" })) works on any platform.`;
  return new Error(`smolmachines: cannot load the native engine. ${hint}\n(${detail})`);
}

interface NativeBinding {
  NapiMachine: NapiMachineCtor;
  configureRuntimeAssets(assets: RuntimeAssets): void;
}

let cachedCtor: NapiMachineCtor | undefined;
let cachedDataDir: string | undefined;

/** Lazily load the native NAPI addon, caching it after the first call.
 *
 *  Deferred (rather than required at module load) so that importing the SDK for
 *  CLOUD-ONLY use never needs the platform-native binary to be present — the
 *  addon is loaded on first LOCAL machine create/connect. A pure cloud consumer
 *  on a platform with no prebuilt addon can therefore `import`/`require` the SDK
 *  and use `ConnectOptions({ target: "cloud" })` with no native build at all. */
export function getNapiMachine(dataDir?: string): NapiMachineCtor {
  if (dataDir === "") throw new InvalidConfigError("dataDir must not be empty.");
  if (cachedCtor) {
    if (dataDir !== undefined && dataDir !== cachedDataDir) {
      throw new InvalidConfigError(
        `dataDir cannot change after the local engine is initialized (currently ${cachedDataDir ?? "the default data directory"}).`,
      );
    }
    return cachedCtor;
  }
  // Wire the bundled boot helper + libs into the environment BEFORE the addon
  // loads, so the engine (which reads SMOLVM_BOOT_BINARY / SMOLVM_LIB_DIR at
  // spawn time) uses them.
  const assets = wireBundledAssets();
  let binding: NativeBinding;
  try {
    // Loaded through Node's own loader so a bundler never follows it into
    // the `.node` addon (see runtime-require.ts).
    const dir = sdkDir();
    if (!dir) throw new Error("the smolmachines package was not found on disk");
    binding = requireFrom(dir)("./binding.js") as NativeBinding;
  } catch (error) {
    throw missingPlatformPackageError(error);
  }
  binding.configureRuntimeAssets({ ...assets, ...(dataDir !== undefined ? { dataDir } : {}) });
  cachedDataDir = dataDir;
  cachedCtor = binding.NapiMachine;
  return cachedCtor;
}
