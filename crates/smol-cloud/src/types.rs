//! The smol cloud `/v1` wire shapes.
//!
//! Field names are camelCase on the wire and snake_case here. Nearly
//! everything is optional: a machine row can be half-created, an older control
//! plane omits fields a newer one sends, and a single missing value must never
//! fail the parse of a whole list.

use serde::{Deserialize, Serialize};

/// A published port, and the node host port the control plane allocated for it.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Port {
    /// Port the guest serves on.
    pub port: u16,
    /// Port allocated on the node. `None` until the machine is started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_port: Option<u16>,
}

/// What a machine boots from.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Source {
    /// Source kind, `image` or `smolmachine`.
    #[serde(rename = "type")]
    pub source_type: String,
    /// Image reference or pack name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// CPU architecture, `arm64` or `amd64`.
    ///
    /// Requested on the way in, reported on the way out. Leaving it unset lets
    /// the control plane place the machine on whatever it has, which is usually
    /// what you want — set it when something downstream cares, such as a
    /// checkpoint, which only restores on the architecture it was taken on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
}

/// What a machine was given.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Resources {
    /// Virtual CPUs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    /// Guest RAM in MB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u32>,
    /// Data disk in GB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_gb: Option<u32>,
    /// `full` (a guest flush waits for the host's disk) or `deferred` (guest
    /// writes reach it on the host's schedule).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_durability: Option<String>,
}

/// A machine's egress policy.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Network {
    /// `open`, `blocked`, `allowCidrs`, or none at all (the control plane
    /// then defaults to `open`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// CIDRs the machine may reach, under `allowCidrs`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cidrs: Vec<String>,
    /// Hostnames the machine may reach, under `allowCidrs`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
}

/// What happens when a machine reaches its idle timeout.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum IdleAction {
    /// End its processes and retain its disks.
    Stop,
    /// Save memory and disks so processes can resume later.
    Pause,
}

/// One machine, as the control plane describes it.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Machine {
    /// Control-plane id. This, not the name, addresses the machine.
    pub id: String,
    /// Caller-chosen name. A half-created or pool-vended row can have none.
    #[serde(default)]
    pub name: Option<String>,
    /// Lifecycle state. `started` means the VM process launched — it does *not*
    /// mean the guest agent or workload is up. See [`Machine::ready`].
    pub state: String,
    /// Why the machine failed, when `state` is `error`.
    #[serde(default)]
    pub error: Option<String>,
    /// True once the guest agent answers and any published port accepts. This,
    /// not `state`, is what "ready for work" means.
    #[serde(default)]
    pub ready: Option<bool>,
    /// When readiness was first observed.
    #[serde(default)]
    pub ready_at: Option<String>,
    #[serde(default)]
    /// What the machine boots from.
    pub source: Option<Source>,
    #[serde(default)]
    /// What the machine was given.
    pub resources: Option<Resources>,
    #[serde(default)]
    /// The machine's egress policy.
    pub network: Option<Network>,
    /// Published ports.
    #[serde(default)]
    pub ports: Vec<Port>,
    #[serde(default)]
    /// Workload environment, as the server stored it.
    pub env: Option<serde_json::Value>,
    #[serde(default)]
    /// Workload working directory.
    pub workdir: Option<String>,
    #[serde(default)]
    /// Whether the machine is discarded when it stops.
    pub ephemeral: Option<bool>,
    /// Caller labels the machine was created with.
    #[serde(default)]
    pub labels: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    /// Hard lifetime, after which the machine is deleted.
    pub ttl_seconds: Option<u64>,
    #[serde(default)]
    /// Idle seconds before the machine stops on its own.
    pub auto_stop_seconds: Option<u64>,
    /// Confirmed idle behavior (`stop` or `pause`); absent on older servers.
    /// An absent or unknown value does not confirm memory preservation.
    #[serde(default)]
    pub idle_action: Option<String>,
    #[serde(default)]
    /// When the machine was last used.
    pub last_activity_at: Option<String>,
    #[serde(default)]
    /// When the machine was created.
    pub created_at: Option<String>,
    #[serde(default)]
    /// When the record last changed.
    pub updated_at: Option<String>,
    /// Public ingress URL for the first published port, when the control plane
    /// advertises a public base URL.
    #[serde(default)]
    pub url: Option<String>,
}

impl Machine {
    /// The name if it has one, otherwise the id.
    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }

    /// Whether the machine is ready to do work.
    ///
    /// An older control plane omits `ready` entirely; there, a machine that
    /// has started is the best signal available.
    pub fn is_ready(&self) -> bool {
        match self.ready {
            Some(ready) => ready,
            None => self.is_started(),
        }
    }

    /// Whether the VM process has launched.
    ///
    /// This is *not* readiness: the guest is still booting, and the agent has
    /// not answered. Keep the two apart — a machine can be started and not
    /// ready for a long time, which is exactly when the readiness fallbacks
    /// matter.
    pub fn is_started(&self) -> bool {
        matches!(self.state.as_str(), "started" | "running")
    }

    /// Whether waiting could still make this machine ready.
    pub fn is_terminal(&self) -> bool {
        matches!(self.state.as_str(), "error" | "stopped" | "deleted")
    }
}

/// What to create.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateMachine {
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Name for the machine. The server generates one when absent.
    pub name: Option<String>,
    /// What to boot. Required in practice.
    pub source: Option<Source>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Sizing. Unset fields take the server's defaults.
    pub resources: Option<Resources>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Egress policy. Unset means the server's default.
    pub network: Option<Network>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    /// Ports to publish. Supply only the guest port; the control plane
    /// allocates the node host port.
    pub ports: Vec<Port>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Workload environment.
    pub env: Option<std::collections::BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Workload working directory.
    pub workdir: Option<String>,
    /// Command overriding the image entrypoint. Empty keeps the image default.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Idle seconds before the machine stops on its own.
    pub auto_stop_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Hard lifetime, after which the machine is deleted.
    pub ttl_seconds: Option<u64>,
    /// Branchability is a create-time property: the control plane persists it
    /// and the branch endpoint checks the stored flag. Sending it only at start
    /// time stores the source non-branchable and every branch 409s.
    ///
    /// Send this name only. The server accepts the older `forkable` as an alias
    /// for the same field, so a body carrying both is rejected outright as a
    /// duplicate — they are two spellings of one thing, not two fields.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub branchable: bool,
    /// Caller labels, for finding the machine again with a labeled list.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub labels: std::collections::BTreeMap<String, String>,
    /// Names of stored credentials the machine binds. Each gives the guest a
    /// placeholder in the credential's variable; the value is substituted
    /// only on HTTPS requests to the credential's hosts.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub credentials: Vec<String>,
    /// The cache disk the machine starts from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_disk: Option<MachineCacheDisk>,
    /// Volumes of the account to attach.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<VolumeMount>,
    /// Filesystems of the account (`fs://NAME`) and S3 buckets
    /// (`s3://bucket[/prefix]`) to mount.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub remote_mounts: Vec<RemoteMount>,
    /// Leave `/workspace` to the image: no storage-disk workspace there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_workspace: Option<bool>,
}

/// A volume attached to a machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VolumeMount {
    /// The volume's name.
    pub volume: String,
    /// Absolute path inside the machine.
    pub mount_path: String,
    /// Mount it read-only.
    pub readonly: bool,
}

/// A filesystem or bucket mounted in a machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteMount {
    /// `fs://NAME` or `s3://bucket[/prefix]`.
    pub source: String,
    /// Absolute path inside the machine.
    pub mount_path: String,
    /// Mount it read-only.
    pub readonly: bool,
}

/// Which cache disk a machine starts from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineCacheDisk {
    /// The cache disk's id or name.
    pub cache: String,
    /// Version to start from; the latest when `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    /// Absolute guest path to mount it at; the cache disk's own when `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mount_path: Option<String>,
    /// Attach the cache unmounted, as a slot that a restore of this machine's
    /// checkpoints fills with any cache no larger than it, mounted at the
    /// same path. Only on create; a restore always mounts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub slot: bool,
}

/// Create a cache disk.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateCacheDisk {
    /// Unique within the account: lowercase letters, digits, `.`, `_`, `-`.
    pub name: String,
    /// Size of the cache filesystem in GiB (1-500); 20 when `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_gb: Option<u32>,
    /// Guest path machines mount it at by default; `/cache` when `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mount_path: Option<String>,
}

/// One immutable version of a cache disk.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheDiskVersion {
    /// 0 is the empty filesystem a cache disk starts as; each publish adds one.
    pub version: u32,
    /// Bytes the version's disk image occupies.
    pub size_bytes: u64,
    /// SHA-256 (hex) of the version's disk image.
    pub sha256: String,
    /// When the version was created (RFC 3339).
    pub created_at: String,
    /// The machine this version was published from; `None` for v0.
    #[serde(default)]
    pub source_machine_id: Option<String>,
}

/// A cache disk: a disk image many machines start from, each through its own
/// copy-on-write layer, published in immutable versions.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheDisk {
    /// Cache disk id (`cdisk-…`).
    pub id: String,
    /// Name, unique within the account.
    pub name: String,
    /// Size of the cache filesystem in GiB.
    pub size_gb: u32,
    /// Guest path machines mount it at by default.
    pub mount_path: String,
    /// The newest version.
    pub latest_version: u32,
    /// Every version, newest first.
    pub versions: Vec<CacheDiskVersion>,
    /// When the cache disk was created (RFC 3339).
    pub created_at: String,
}

/// `GET /v1/machines/{id}/metrics`: a machine's live resource use. The
/// optional readings are absent while the machine is not running or when
/// its node cannot report them.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineMetrics {
    /// The machine's id.
    pub machine_id: String,
    /// When the reading was taken (RFC 3339).
    pub at: String,
    /// The machine's state at that time.
    pub state: String,
    /// vCPUs the machine was given.
    pub vcpus: u32,
    /// Memory limit in MiB.
    pub memory_limit_mb: u64,
    /// CPU time used, in milliseconds.
    pub cpu_millis: Option<u64>,
    /// CPU limit in millicpus.
    pub cpu_limit_millicpus: Option<u64>,
    /// Guest memory in use, in MiB.
    pub memory_mb: Option<u64>,
    /// Host resident memory of the VM, in MiB.
    pub rss_mb: Option<u64>,
    /// Disk size in GiB.
    pub disk_gb: Option<u64>,
    /// Disk used, in MiB.
    pub disk_used_mb: Option<u64>,
    /// Bytes sent out of the machine.
    pub egress_bytes: Option<u64>,
}

/// What publishing a machine's cache disk created.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishedCacheDisk {
    /// The cache disk, now including the new version.
    pub cache_disk: CacheDisk,
    /// The version the publish created.
    pub version: CacheDiskVersion,
}

/// `GET /v1/cache-disks`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheDiskList {
    /// Every cache disk in the account.
    pub cache_disks: Vec<CacheDisk>,
}

/// A credential stored for the account: its name, variable and hosts. Its
/// value is never returned.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CredentialInfo {
    /// The name machines bind it by.
    pub name: String,
    /// The variable a binding machine sees, holding a placeholder.
    pub env_var: String,
    /// The only hosts the value is ever sent to.
    pub hosts: Vec<String>,
}

/// A credential to store for the account, which machines then bind by name.
/// The value is sealed at rest and never returned.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetCredential {
    /// The variable a binding machine sees, holding a placeholder.
    pub env_var: String,
    /// The only hosts the value is ever sent to.
    pub hosts: Vec<String>,
    /// The value.
    pub value: String,
}

impl std::fmt::Debug for SetCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetCredential")
            .field("env_var", &self.env_var)
            .field("hosts", &self.hosts)
            .field("value", &"<redacted>")
            .finish()
    }
}

/// A command to run in a machine.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Command {
    /// argv, not a shell string.
    pub command: Vec<String>,
    /// Extra environment for this command.
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    /// Working directory.
    pub cwd: Option<String>,
    /// Server-side timeout.
    pub timeout_seconds: Option<u64>,
    /// Run as this user (a name from the image or a numeric `uid[:gid]`).
    /// Control planes that predate the field ignore it, so a caller must check
    /// that [`CommandOutput::user`] echoes it back before trusting it applied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Start the command detached; the response's stdout carries `pid=<n>`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
    /// Text written to the command's stdin, which is then closed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdin: Option<String>,
}

/// What a finished command produced.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandOutput {
    #[serde(default)]
    /// Process exit code.
    pub exit_code: Option<i32>,
    /// Text stdout, capped at 1 MiB by the server.
    #[serde(default)]
    pub stdout: Option<String>,
    /// Text stderr, capped at 1 MiB by the server.
    #[serde(default)]
    pub stderr: Option<String>,
    /// Byte-exact, untruncated stdout. Prefer this where present.
    #[serde(default)]
    pub stdout_b64: Option<String>,
    /// Byte-exact, untruncated stderr. Prefer this where present.
    #[serde(default)]
    pub stderr_b64: Option<String>,
    #[serde(default)]
    /// Whether the text stdout hit the server's cap.
    pub stdout_truncated: Option<bool>,
    #[serde(default)]
    /// Whether the text stderr hit the server's cap.
    pub stderr_truncated: Option<bool>,
    /// The user the command ran as, echoed back when the request named one.
    /// Absent from control planes that do not support a per-command user.
    #[serde(default)]
    pub user: Option<String>,
}

impl CommandOutput {
    /// Stdout as bytes, preferring the untruncated base64 field.
    pub fn stdout_bytes(&self) -> Vec<u8> {
        decode(self.stdout_b64.as_deref(), self.stdout.as_deref())
    }

    /// Stderr as bytes, preferring the untruncated base64 field.
    pub fn stderr_bytes(&self) -> Vec<u8> {
        decode(self.stderr_b64.as_deref(), self.stderr.as_deref())
    }
}

fn decode(b64: Option<&str>, text: Option<&str>) -> Vec<u8> {
    use base64::Engine as _;
    b64.and_then(|value| base64::engine::general_purpose::STANDARD.decode(value).ok())
        .unwrap_or_else(|| text.unwrap_or_default().as_bytes().to_vec())
}

/// A command to start as a detached job: its output and exit code stay in the
/// machine, so the caller can disconnect and poll for it by id.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobRequest {
    /// argv, not a shell string.
    pub command: Vec<String>,
    /// Extra environment for the job.
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    /// Working directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Stop the job with SIGTERM after this many seconds; it then exits 143.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
    /// Run as this user (a name from the image or a numeric `uid[:gid]`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
}

/// A detached job and what is known about it.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineJob {
    /// Job id.
    pub id: String,
    /// The machine it runs in.
    pub machine_id: String,
    /// The command as it was run (argv).
    pub command: Vec<String>,
    /// `running`, `exited` (see `exit_code`), or `lost`: the machine stopped
    /// or restarted while the job ran, so it never finished.
    pub state: String,
    /// The exit code once `exited`; 143 when cancelled or timed out.
    #[serde(default)]
    pub exit_code: Option<i32>,
    /// When the job started.
    pub created_at: String,
    /// When the job finished.
    #[serde(default)]
    pub finished_at: Option<String>,
    /// Bytes of stdout written so far, when the machine was asked.
    #[serde(default)]
    pub stdout_bytes: Option<u64>,
    /// Bytes of stderr written so far, when the machine was asked.
    #[serde(default)]
    pub stderr_bytes: Option<u64>,
}

impl MachineJob {
    /// Whether the job is still running.
    pub fn is_running(&self) -> bool {
        self.state == "running"
    }
}

/// A slice of a job's stdout or stderr.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobOutput {
    /// `stdout` or `stderr`.
    pub stream: String,
    /// Byte offset this slice starts at.
    pub offset: u64,
    /// Byte offset to read from next.
    pub next_offset: u64,
    /// The slice as lossy UTF-8.
    #[serde(default)]
    pub data: String,
    /// The slice, byte-exact (base64).
    #[serde(default)]
    pub data_b64: Option<String>,
    /// True once the job has finished and this slice reaches the end of the
    /// stream: nothing more will be written.
    pub eof: bool,
}

impl JobOutput {
    /// The slice as bytes, preferring the byte-exact field.
    pub fn bytes(&self) -> Vec<u8> {
        decode(self.data_b64.as_deref(), Some(&self.data))
    }
}

#[derive(Deserialize)]
pub(crate) struct JobList {
    pub(crate) jobs: Vec<MachineJob>,
}

/// A stored capture of a machine.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Checkpoint {
    /// Capture id.
    pub id: String,
    /// The machine this captures.
    pub machine_id: String,
    /// Capture status, `available` once it can be restored from.
    pub status: String,
    /// Size of the stored artifact.
    pub size_bytes: u64,
    /// Architecture the capture was taken on. A capture only restores on its
    /// own architecture.
    pub arch: String,
    /// When the capture was taken.
    pub created_at: String,
    /// Authenticated download endpoint for the artifact.
    #[serde(default)]
    pub download_url: Option<String>,
}

/// Receipt of a committed checkpoint restore, scoped to the selected account.
/// The receipt survives consumption of the checkpoint and soft deletion of the
/// machine; it is retained only as long as the machine's deletion history.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointRestore {
    /// Capture used to create the machine.
    pub checkpoint_id: String,
    /// Caller-generated recovery key supplied on creation.
    pub request_id: String,
    /// Immutable identity of the machine created by that request.
    pub machine_id: String,
    /// The checkpoint still awaiting its first start, if any. This is an
    /// observation, not a lease or proof of the machine's current execution.
    pub pending_checkpoint_id: Option<String>,
    /// Saved execution after this machine ran and paused. May differ from the
    /// original checkpoint; resume must atomically claim this observed ID.
    #[serde(default)]
    pub paused_checkpoint_id: Option<String>,
}

/// Guest boot identity observed without starting or resuming the restored machine.
/// Compare with the identity saved before capture; this observation is not a lease.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointExecution {
    /// Capture used by the restore request.
    pub checkpoint_id: String,
    /// Caller-generated key identifying the restore request.
    pub request_id: String,
    /// Machine whose guest was observed.
    pub machine_id: String,
    /// Guest kernel boot UUID, not the host node's boot identity.
    pub boot_id: String,
    /// Current idle behavior (`stop` or `pause`), observed with this execution.
    /// Absent when the server cannot confirm it.
    #[serde(default)]
    pub idle_action: Option<String>,
}

/// Confirmation that a deleted machine's backing execution is gone.
/// A normal machine GET returning 404 is not equivalent to this confirmation.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineDeletion {
    /// Stable identity of the deleted machine.
    pub machine_id: String,
    /// True only after the original node confirms its backing VM is absent.
    pub execution_gone: bool,
}

/// A machine's current pause association, including a pending upload.
/// This read is not a lease; recheck before resuming the checkpoint elsewhere.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedExecution {
    /// Stable identity of the machine whose pause was inspected.
    pub machine_id: String,
    /// Lifecycle state observed with the pause association.
    pub state: String,
    /// Whether ingress may resume this pause automatically. A manual pause
    /// returns false even when the machine is configured to pause when idle.
    pub wake_on_request: bool,
    /// The associated capture, including one whose upload is still pending.
    pub checkpoint: Option<Checkpoint>,
}

/// Reader requirements for a local checkpoint, checked before pausing it.
/// A positive answer reserves no capacity; restore checks the actual worker again.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointRequirements {
    /// Guest architecture (`arm64` or `amd64`).
    pub architecture: String,
    /// Release of the engine capturing the local execution.
    pub engine_version: String,
    /// Checkpoint wire format version.
    pub format_version: u32,
    /// Device and carried-asset profile required by the guest.
    pub device_profile: String,
}

/// Where to send a checkpoint file's bytes, as `POST /v1/checkpoints` returns.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointUpload {
    /// The checkpoint being uploaded, `uploading` until completed.
    pub checkpoint: Checkpoint,
    /// Every part but the last is exactly this long.
    pub part_size_bytes: u64,
    /// One pre-signed `PUT` URL per part, in file order.
    pub upload_urls: Vec<String>,
    /// When the URLs stop working.
    pub expires_at: String,
}

/// What a batch branch returned.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BranchBatch {
    /// The clones the call created.
    #[serde(default)]
    pub clones: Vec<Machine>,
}

/// A shareable link to a machine.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Share {
    /// Bearer token for the link.
    pub token: String,
    /// Full URL, absent when there is no apps domain or the name is not
    /// DNS-safe. The token can still be attached as `?t=`.
    #[serde(default)]
    pub url: Option<String>,
}

/// Metered usage for one machine.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct UsageTotals {
    /// Seconds the machine was running.
    pub total_uptime_seconds: f64,
    /// vCPU-hours consumed.
    pub cpu_hours: f64,
    /// GB-hours of guest RAM.
    pub memory_gb_hours: f64,
    /// GB-hours of disk.
    pub disk_gb_hours: f64,
    /// Gigabytes sent out.
    pub egress_gb: f64,
}

/// Cost for one machine, in micro-dollars (1e-6 USD).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CostBreakdown {
    /// CPU charge.
    pub cpu_micros: i64,
    /// Memory charge.
    pub memory_micros: i64,
    /// Disk charge.
    pub disk_micros: i64,
    /// Egress charge.
    pub egress_micros: i64,
    /// Flat charge for the machine existing.
    pub base_micros: i64,
    /// Everything above, added up.
    pub total_micros: i64,
    /// What is actually owed after credit.
    pub amount_due_micros: i64,
}

/// Usage and cost for one machine over a window.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    /// The machine this reports on.
    pub machine_id: String,
    /// Start of the reported window.
    pub from: String,
    /// End of the reported window.
    pub to: String,
    #[serde(default)]
    /// Metered totals for the window.
    pub usage: UsageTotals,
    #[serde(default)]
    /// What those totals cost.
    pub cost: CostBreakdown,
}

/// A named volume that can be attached to a cloud machine.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineVolume {
    /// Immutable identifier used for deletion.
    pub id: String,
    /// Account-local name used when mounting.
    pub name: String,
    /// Configured capacity in GB.
    pub size_gb: u32,
    /// Current attachment or cleanup state.
    pub status: String,
    /// Whether contents survive loss of the host.
    pub durability: String,
    /// The machine whose own disk this is. `None` for one created by name.
    #[serde(default)]
    pub machine_id: Option<String>,
}

/// An agent series: one named agent in one project, with numbered versions.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSeries {
    /// Series id, the one a series key's scope names.
    pub id: String,
    /// Name, unique in the account.
    pub name: String,
    /// The project its machines land in.
    pub project: ProjectRef,
    /// Stored credentials every session binds.
    #[serde(default)]
    pub credentials: Vec<String>,
    /// The image a `command` harness runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// The version new sessions start from, none until a build is promoted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_version: Option<u64>,
    /// `auto` or `manual`: who continues a failed session.
    pub recovery: String,
    /// When sessions on a replaced version are retired.
    pub rollout: AgentRollout,
    /// When an idle session's machine is paused.
    pub idle_pause: AgentIdlePause,
    /// Live sessions per version, on a single series read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions_by_version: Option<std::collections::BTreeMap<u64, u64>>,
    /// Creation time, RFC 3339.
    pub created_at: String,
}

/// The project a series is in.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ProjectRef {
    /// Project id.
    pub id: String,
    /// Project name.
    pub name: String,
}

/// A series' rollout switch.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentRollout {
    /// `gradual` retires sessions on a replaced version, `manual` never does.
    pub mode: String,
    /// Days a replaced version's sessions are kept under `gradual`.
    pub grace_days: u64,
}

/// A series' idle pause switch.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct AgentIdlePause {
    /// `platform` pauses an idle machine, `off` never does.
    pub mode: String,
    /// Seconds without activity before the pause under `platform`.
    pub seconds: u64,
}

/// A request to define a series.
#[derive(Debug, Clone, Default, Serialize)]
pub struct CreateAgentSeries {
    /// Series name, unique in the account.
    pub name: String,
    /// Project id or name; it never changes.
    pub project: String,
    /// Stored credentials every session binds.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub credentials: Vec<String>,
    /// The image a `command` harness runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
}

/// The switches to change on a series; one left `None` keeps its value.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateAgentSeries {
    /// `auto` or `manual`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery: Option<String>,
    /// Both fields are sent together.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollout: Option<AgentRollout>,
    /// Both fields are sent together.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_pause: Option<AgentIdlePause>,
}

/// What a version builds. An unset field is left out so the server defaults it.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AgentVersionSpec {
    /// `claude-code`, `codex`, `opencode` or `command`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// Model, for the `codex` and `opencode` harnesses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Program for the `command` harness; the prompt is appended.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub program: Vec<String>,
    /// Text the harness reads as its instructions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Shell script run once at build time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setup: Option<String>,
    /// Hosts sessions may reach beyond the model provider and package registry.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow_hosts: Vec<String>,
    /// Hosts only the build may reach.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub build_hosts: Vec<String>,
    /// Allow all outbound traffic.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub open_network: bool,
    /// Longest the build may run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_timeout_seconds: Option<u32>,
    /// Checkpoint sessions after every turn.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoints: Option<bool>,
    /// Give sessions a screen.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub desktop: bool,
    /// Virtual CPUs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    /// Guest RAM in MB.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u32>,
    /// `arm64` or `amd64`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
}

/// One version of a series.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentVersion {
    /// Its number, counting from 1.
    pub version: u64,
    /// `building`, `ready`, `failed`, or `pruned` once its checkpoint is gone.
    pub status: String,
    /// Whether new sessions start from it.
    pub current: bool,
    /// Why the build failed, ending with the build's output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// What it was built from.
    #[serde(default)]
    pub spec: AgentVersionSpec,
    /// When it was published, RFC 3339.
    pub created_at: String,
}

/// A managed agent session.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Agent {
    /// Session name, unique in the account.
    pub name: String,
    /// The series it started from, none for a session created without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series: Option<String>,
    /// The version of the series it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u64>,
    /// The harness it runs.
    pub harness: String,
    /// `starting`, `ready`, `turning`, `failed` and so on.
    pub status: String,
    /// Stable code for why it is in that status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The cause and the way forward, in a sentence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The calls it takes now.
    #[serde(default)]
    pub next: Vec<AgentNext>,
    /// Its machine as it is now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<AgentMachine>,
    /// The turn in progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_turn: Option<u64>,
    /// Its turns, oldest first; empty in a list of sessions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub turns: Vec<AgentTurn>,
    /// When a session on a replaced version is retired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retires_after: Option<String>,
    /// On a failed session kept by automatic recovery: the session that replaced it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovered_as: Option<String>,
    /// Automatic recovery is queued or running: read the session again rather than act.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recovery_pending: bool,
    /// On a detached session: the plain machine it left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detached_machine_id: Option<String>,
    /// Creation time, RFC 3339.
    pub created_at: String,
}

impl Agent {
    /// The call named `action`, when the session takes it now.
    pub fn offers(&self, action: &str) -> Option<&AgentNext> {
        self.next.iter().find(|next| next.action == action)
    }
}

/// One call a session takes in its present state.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AgentNext {
    /// `turn`, `cancel`, `recover`, `detach`, `delete` and so on.
    pub action: String,
    /// HTTP method.
    pub method: String,
    /// Path under the API's base URL.
    pub path: String,
    /// For `recover`: the turn to branch from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<u64>,
}

/// A session's machine.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AgentMachine {
    /// Machine id.
    pub id: String,
    /// The machine's own state, or `deleted`.
    pub state: String,
}

/// One prompt and its result.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentTurn {
    /// Its number, counting from 0.
    pub index: u64,
    /// What was asked.
    pub prompt: String,
    /// `running`, `done`, `failed`, `cancelled`, `interrupted` and so on.
    pub status: String,
    /// The agent's final answer, or why the turn failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// Whether the harness reported an error.
    pub is_error: bool,
    /// What it cost at the model provider, when the harness says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// Whether a branch can start from it.
    pub checkpointed: bool,
    /// Start time, RFC 3339.
    pub started_at: String,
    /// End time, RFC 3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_machine_row_with_a_null_name_still_parses() {
        let machine: Machine =
            serde_json::from_str(r#"{"id":"m-1","name":null,"state":"started"}"#)
                .expect("a half-created row must not fail the whole list");
        assert_eq!(machine.display_name(), "m-1");
        assert!(machine.ports.is_empty());
    }

    #[test]
    fn an_older_control_plane_without_ready_falls_back_to_state() {
        let started: Machine =
            serde_json::from_str(r#"{"id":"m","state":"started"}"#).expect("parse");
        assert!(started.is_ready());
        let booting: Machine =
            serde_json::from_str(r#"{"id":"m","state":"creating"}"#).expect("parse");
        assert!(!booting.is_ready());
        // An explicit false always wins over the state guess.
        let not_yet: Machine =
            serde_json::from_str(r#"{"id":"m","state":"started","ready":false}"#).expect("parse");
        assert!(!not_yet.is_ready());
    }

    #[test]
    fn untruncated_bytes_win_over_the_capped_text() {
        let output = CommandOutput {
            stdout: Some("tru".into()),
            stdout_b64: Some("dHJ1bmNhdGVk".into()),
            ..Default::default()
        };
        assert_eq!(output.stdout_bytes(), b"truncated".to_vec());
        // With no base64 field the text is all there is.
        let text_only = CommandOutput {
            stdout: Some("plain".into()),
            ..Default::default()
        };
        assert_eq!(text_only.stdout_bytes(), b"plain".to_vec());
    }

    #[test]
    fn an_unset_create_field_is_left_out_so_the_server_defaults_it() {
        let body = serde_json::to_value(CreateMachine {
            name: Some("m".into()),
            source: Some(Source {
                source_type: "image".into(),
                reference: Some("alpine".into()),
                arch: None,
            }),
            ..Default::default()
        })
        .expect("serialize");
        assert_eq!(body["name"], "m");
        assert_eq!(body["source"]["type"], "image");
        assert!(body.get("ttlSeconds").is_none());
        assert!(body.get("ports").is_none());
        // False must not be sent either: it is the absence that means default.
        assert!(body.get("branchable").is_none());
        assert!(body.get("command").is_none());
    }

    #[test]
    fn a_cache_disk_is_sent_only_when_asked_for() {
        let plain = serde_json::to_value(CreateMachine::default()).expect("serialize");
        assert!(plain.get("cacheDisk").is_none());
        let request = CreateMachine {
            cache_disk: Some(MachineCacheDisk {
                cache: "deps".into(),
                version: Some(2),
                mount_path: None,
                slot: false,
            }),
            ..Default::default()
        };
        let body = serde_json::to_value(&request).expect("serialize");
        assert_eq!(
            body["cacheDisk"],
            serde_json::json!({"cache": "deps", "version": 2})
        );
    }

    #[test]
    fn a_cache_slot_is_sent_only_when_asked_for() {
        let slot = MachineCacheDisk {
            cache: "deps".into(),
            slot: true,
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&slot).expect("serialize"),
            serde_json::json!({"cache": "deps", "slot": true})
        );
    }

    #[test]
    fn a_published_cache_disk_parses() {
        let published: PublishedCacheDisk = serde_json::from_value(serde_json::json!({
            "cacheDisk": {
                "id": "cdisk-1", "name": "deps", "sizeGb": 20, "mountPath": "/cache",
                "latestVersion": 1, "createdAt": "t",
                "versions": [
                    {"version": 1, "sizeBytes": 10, "sha256": "ab", "createdAt": "t", "sourceMachineId": "mach-1"},
                    {"version": 0, "sizeBytes": 262144, "sha256": "cd", "createdAt": "t"}
                ]
            },
            "version": {"version": 1, "sizeBytes": 10, "sha256": "ab", "createdAt": "t", "sourceMachineId": "mach-1"}
        }))
        .expect("parse");
        assert_eq!(published.cache_disk.latest_version, 1);
        assert_eq!(published.cache_disk.versions[1].source_machine_id, None);
        assert_eq!(
            published.version.source_machine_id.as_deref(),
            Some("mach-1")
        );
    }

    #[test]
    fn a_branchable_machine_is_asked_for_by_one_name_only() {
        let request = CreateMachine {
            branchable: true,
            ..Default::default()
        };
        let body = serde_json::to_value(&request).expect("serialize");
        assert_eq!(body["branchable"], true);
        // `forkable` is the server's alias for the same field, so sending both
        // is a duplicate-field 422 that fails every create.
        assert!(body.get("forkable").is_none());
    }

    #[test]
    fn an_architecture_rides_on_the_source() {
        let body = serde_json::to_value(Source {
            source_type: "image".into(),
            reference: Some("alpine".into()),
            arch: Some("arm64".into()),
        })
        .expect("serialize");
        assert_eq!(body["arch"], "arm64");
        // Unset means "place it wherever", not "amd64".
        let unset = serde_json::to_value(Source {
            source_type: "image".into(),
            reference: Some("alpine".into()),
            arch: None,
        })
        .expect("serialize");
        assert!(unset.get("arch").is_none());
    }
}
