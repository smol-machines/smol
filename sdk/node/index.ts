/**
 * smol — embed isolated microVM sandboxes directly in your code.
 *
 * ```ts
 * import { Machine } from 'smolmachines';
 *
 * const m = await Machine.create({ resources: { cpus: 2, memoryMb: 1024 } });
 * try {
 *   const res = await m.run('python:3.12', ['python', '-c', 'print(2 ** 10)']);
 *   console.log(res.stdout); // 1024
 * } finally {
 *   await m.delete();
 * }
 * ```
 *
 * Runs against the local embedded engine (default, no server) or smol
 * cloud — same API, backend selected via ConnectOptions / SMOL_CLOUD_TOKEN.
 */

export { Machine, Episode, CacheDisk, Filesystem, Volume, Job } from './machine';
export { RolloutClient, RolloutError, adapterSha256 } from './rollout';
export type {
  BuildRolloutJobOptions,
  EnsureRolloutExecutorOptions,
  RolloutBatchItem,
  RolloutClientOptions,
  RolloutCompletion,
  RolloutExecutorInfo,
  RolloutGenerateResponse,
  RolloutJob,
  RolloutPolicyInfo,
  RolloutPrompt,
  RolloutSampling,
} from './rollout';
export { AgentClient } from './agent';
export type {
  AgentEvent,
  AgentNextAction,
  AgentReason,
  AgentSeries,
  AgentSession,
  AgentSessionEvent,
  AgentSessionSummary,
  AgentStatus,
  AgentTurn,
  AgentTurnEvent,
  AgentTurnOptions,
  AgentUsage,
  AgentVersion,
  AgentVersionSpec,
  AgentViewToken,
  AgentViewTokenOptions,
  CreateAgentSeriesOptions,
  PublishAgentVersionOptions,
  StartAgentOptions,
  UpdateAgentSeriesOptions,
} from './agent';
export { SmolError, NotSupportedError, InvalidConfigError, ExecutionError } from './errors';
export type { SmolErrorCode } from './errors';
export type { CloudCheckpointInfo } from './transport';
export type { LocalAvailability, LocalUnavailableCode } from './availability';
export type {
  MachineConfig,
  CredentialSpec,
  CacheDiskRef,
  CacheDiskInfo,
  CacheDiskVersion,
  CreateCacheDiskOptions,
  PublishedCacheDisk,
  FilesystemInfo,
  FilesystemMount,
  CreateFilesystemOptions,
  VolumeInfo,
  VolumeMount,
  CreateVolumeOptions,
  NetworkPolicy,
  RestoreCheckpointOptions,
  MachineState,
  ResourceSpec,
  MountSpec,
  PortSpec,
  BranchOptions,
  BranchBatchOptions,
  CheckpointOptions,
  ResizeOptions,
  MachineResources,
  ForkOptions,
  ForkBatchOptions,
  AssignOptions,
  ExecOptions,
  JobInfo,
  JobOptions,
  JobOutput,
  JobOutputOptions,
  JobState,
  JobWaitOptions,
  ExecResult,
  MachineUsageReport,
  ShareLink,
  PortableCheckpointInfo,
  MachineUsageTotals,
  MachineCostBreakdown,
  ImageInfo,
  MachineSummary,
  MachineSizes,
  PublishedPort,
  MachineMetrics,
  StopOptions,
  ListOptions,
  ExecEvent,
  ConnectOptions,
  EgressInterceptor,
  StartOptions,
  ResumeOptions,
  WaitReadyOptions,
  PortEndpoint,
} from './types';
