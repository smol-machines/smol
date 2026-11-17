//! NAPI-visible types mirroring smolvm Rust types.
//!
//! These structs are exposed to JavaScript via `#[napi(object)]` and include
//! conversion impls to/from the corresponding smolvm types.

use std::collections::HashMap;

use napi_derive::napi;
use smolvm::agent::{ExecEvent as AgentExecEvent, HostMount, VmResources};
use smolvm::data::network::PortMapping;
use smolvm::data::resources::{DEFAULT_MICROVM_CPU_COUNT, DEFAULT_MICROVM_MEMORY_MIB};

// ============================================================================
// Input types (JS → Rust)
// ============================================================================

/// Paths to the runtime assets bundled with the JavaScript package.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct RuntimeAssets {
    /// `_boot-vm`-capable helper executable.
    pub boot_binary: Option<String>,
    /// Directory containing libkrun and libkrunfw.
    pub lib_dir: Option<String>,
    /// Already-extracted guest agent rootfs.
    pub agent_rootfs: Option<String>,
    /// Guest agent rootfs tarball to extract on first use.
    pub agent_rootfs_tar: Option<String>,
}

/// Configuration for creating a machine.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct MachineConfig {
    /// Unique machine name. Used as the VM identifier.
    pub name: String,
    /// OCI image to boot, when creating an image-backed machine.
    pub image: Option<String>,
    /// Environment for the image workload launched at machine start.
    pub env: Option<Vec<EnvVar>>,
    /// Working directory for the image workload.
    pub workdir: Option<String>,
    /// Run the workload as this user (image user name or `uid[:gid]`).
    pub user: Option<String>,
    /// Host directories to mount into the VM.
    pub mounts: Option<Vec<HostMountConfig>>,
    /// Port mappings from host to guest.
    pub ports: Option<Vec<PortMappingConfig>>,
    /// VM resource allocation.
    pub resources: Option<VmResourcesConfig>,
    /// If true, the DB record is kept as a persistent machine.
    pub persistent: Option<bool>,
    /// If true, every start uses cloneable, memfd-backed guest RAM.
    pub forkable: Option<bool>,
    /// If true, the VM outlives this process: its boot subprocess does not
    /// watch the parent, so it keeps running when this process exits or
    /// crashes, and a later process reattaches with `connect`. Remembered by
    /// the machine, so later starts are detached too.
    pub detached: Option<bool>,
    /// Caller metadata stored with the machine and returned by `list`; the
    /// engine never interprets it.
    pub labels: Option<HashMap<String, String>>,
    /// Credentials the workload uses without seeing them, as the CLI's
    /// `--credential`.
    pub credentials: Option<Vec<CredentialConfig>>,
}

/// One machine from this host's shared machine database.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct MachineSummary {
    /// Machine name.
    pub name: String,
    /// Lifecycle state as `state()` reports it: `running`, `stopped`,
    /// `frozen`, `paused`, `failed`, ...
    pub state: String,
    /// OCI image the machine boots, when it is an image machine.
    pub image: Option<String>,
    /// Caller metadata given at create.
    pub labels: HashMap<String, String>,
    /// Host PID of the VM process while it is running.
    pub pid: Option<i32>,
    /// Whether the record outlives the process that created it.
    pub persistent: bool,
    /// Whether the VM outlives the process that starts it.
    pub detached: bool,
    /// Whether it starts as a live branch source.
    pub branchable: bool,
    /// Creation time, seconds since the Unix epoch.
    pub created_at: f64,
    /// CPU, memory and disk sizes, readable whether or not it runs.
    pub resources: MachineSizes,
    /// Published ports, readable whether or not it runs.
    pub ports: Vec<PublishedPort>,
}

impl MachineSummary {
    /// Summarize `record`, whose state `state` is (the runtime's view).
    pub fn from_record(record: smolvm::config::VmRecord, state: String) -> Self {
        // The record keeps its last PID after the process is gone; report one
        // only while the state says it is alive.
        let pid = record.pid.filter(|_| state == "running");
        let ports = record
            .ports
            .iter()
            .map(|&(host, guest)| PublishedPort {
                host,
                guest,
                protocol: "tcp".into(),
            })
            .chain(record.udp_ports.iter().map(|&(host, guest)| PublishedPort {
                host,
                guest,
                protocol: "udp".into(),
            }))
            .collect();
        MachineSummary {
            state,
            pid,
            image: record.display_image().map(str::to_owned),
            labels: record
                .labels
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            persistent: !record.ephemeral,
            detached: record.detached,
            branchable: record.forkable_on_start(),
            created_at: record.created_at as f64,
            resources: MachineSizes {
                cpus: u32::from(record.cpus),
                memory_mib: record.mem,
                storage_gib: record
                    .storage_gb
                    .unwrap_or(smolvm::storage::DEFAULT_STORAGE_SIZE_GIB)
                    as f64,
                overlay_gib: record
                    .overlay_gb
                    .unwrap_or(smolvm::storage::DEFAULT_OVERLAY_SIZE_GIB)
                    as f64,
            },
            ports,
            name: record.name,
        }
    }
}

/// Whether this host can run local machines, from the engine's own checks.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct HostAvailability {
    /// True when a local machine can boot here.
    pub available: bool,
    /// The `error.code` a failing `create()` would report (e.g.
    /// `KVM_UNAVAILABLE`, `HYPERVISOR_UNAVAILABLE`); unset when available.
    pub code: Option<String>,
    /// Human-readable cause and remedy; unset when available.
    pub reason: Option<String>,
}

/// A host directory mount specification.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct HostMountConfig {
    /// Absolute path on the host.
    pub source: String,
    /// Absolute path inside the guest.
    pub target: String,
    /// Mount as read-only (default: false — writable, matching the CLI).
    pub read_only: Option<bool>,
    /// Use a guest-local working copy and synchronize changes in batches.
    pub staged: Option<bool>,
}

/// A port mapping from host to guest.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct PortMappingConfig {
    /// Port on the host.
    pub host: u16,
    /// Port inside the guest.
    pub guest: u16,
}

/// Totals to grow a running machine to. Unset fields are left unchanged.
#[napi(object)]
#[derive(Debug, Clone, Default)]
pub struct ResizeConfig {
    /// Total vCPUs.
    pub cpus: Option<u8>,
    /// Total RAM in MiB (grow only).
    pub memory_mib: Option<u32>,
    /// Storage disk size in GiB (grow only).
    pub storage_gib: Option<f64>,
    /// Overlay disk size in GiB (grow only).
    pub overlay_gib: Option<f64>,
}

/// A machine's resources after a resize.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct MachineResources {
    /// Online vCPUs.
    pub cpus: u32,
    /// Guest RAM in MiB.
    pub memory_mib: u32,
    /// Storage disk size in GiB, or unset while it has the default size.
    pub storage_gib: Option<f64>,
    /// Overlay disk size in GiB, or unset while it has the default size.
    pub overlay_gib: Option<f64>,
}

/// A credential the workload uses without seeing it: the guest variable
/// `env_var` holds a placeholder, and the host substitutes the real value in
/// request headers of HTTPS requests to `hosts` only.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct CredentialConfig {
    /// Binding name.
    pub name: String,
    /// Guest environment variable that holds the placeholder.
    pub env_var: String,
    /// Exact host names the value may be sent to.
    pub hosts: Vec<String>,
    /// HTTP methods the value may be used with; all supported ones when unset.
    pub methods: Option<Vec<String>>,
    /// The value, held in this process's memory only. When unset, this
    /// process's own variable named `env_var` is read at each start.
    pub value: Option<String>,
}

/// VM resource allocation.
#[napi(object)]
#[derive(Debug, Clone, Default)]
pub struct VmResourcesConfig {
    /// Number of vCPUs (default: src/data/resources.rs default).
    pub cpus: Option<u8>,
    /// Memory in MiB (default: src/data/resources.rs default).
    pub memory_mib: Option<u32>,
    /// Enable outbound network access (default: false).
    pub network: Option<bool>,
    /// Scope egress to these CIDR ranges. A non-empty list enables networking
    /// on its own and is enforced by the engine (mirrors the Python SDK and the
    /// CLI's `--allow-cidr`).
    pub allowed_cidrs: Option<Vec<String>>,
    /// Scope egress to these hostnames. A non-empty list enables networking on
    /// its own; the engine's DNS filter resolves and enforces it at runtime
    /// (mirrors the Python SDK and the CLI's `--allow-host`).
    pub allowed_hosts: Option<Vec<String>>,
    /// Storage disk size in GiB (default: 20).
    pub storage_gib: Option<f64>,
    /// Overlay disk size in GiB (default: 10).
    pub overlay_gib: Option<f64>,
    /// Enable GPU acceleration (virtio-gpu/venus). Local target only (default: false).
    pub gpu: Option<bool>,
    /// GPU VRAM in MiB (default: engine default when GPU is enabled).
    pub gpu_vram_mib: Option<u32>,
    /// Disk durability: `"full"` (default), a guest flush waits for the host's
    /// disk; or `"deferred"`, guest writes reach the host's disk on the host's
    /// schedule, so fsync-heavy work (database commits) runs much faster and a
    /// host crash can lose recent writes.
    pub disk_durability: Option<String>,
    /// Run the guest's unmodified CUDA/PyTorch code on the host's NVIDIA GPU by
    /// remoting CUDA calls over vsock (distinct from `gpu`, which is Vulkan; no
    /// CUDA toolkit needed in the image). Local target only (default: false).
    pub cuda: Option<bool>,
    /// Leave `/workspace` to the image: no storage-disk workspace is bound
    /// there and no `/workspace` link is made (default: false).
    pub no_workspace: Option<bool>,
    /// Run x86_64 binaries through Rosetta 2 on Apple Silicon, and pull the image
    /// for `linux/amd64`. Local target only (default: false).
    pub rosetta: Option<bool>,
    /// Network backend: `"tsi"` (outbound-only, the default for plain network
    /// access) or `"virtio-net"`. A machine that will be checkpointed and have
    /// its egress policy changed later needs virtio-net, since the policy is
    /// enforced by virtio-net's host-side stack and a restore keeps the backend.
    pub network_backend: Option<String>,
}

/// A replacement outbound network policy for a stopped machine.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct EgressPolicyConfig {
    /// Outbound network access at all.
    pub network: bool,
    /// Addresses the machine may reach; empty means no address restriction.
    pub cidrs: Option<Vec<String>>,
    /// Host names (`api.github.com`, or `*.github.com` for subdomains only).
    pub hosts: Option<Vec<String>>,
}

/// Options for executing a command.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct ExecOptions {
    /// Environment variables as key-value pairs.
    pub env: Option<Vec<EnvVar>>,
    /// Working directory inside the VM/container.
    pub workdir: Option<String>,
    /// Timeout in seconds.
    pub timeout_secs: Option<u32>,
    /// Run the command as this user (image user name or `uid[:gid]`). Image
    /// machines only; a bare VM rejects it rather than run as root.
    pub user: Option<String>,
    /// Text written to the command's stdin, which is then closed. It is
    /// passed over the agent connection and never written to the guest disk.
    pub stdin: Option<String>,
}

/// How a stop or delete treats work still running on the machine.
#[napi(object)]
#[derive(Debug, Clone, Default)]
pub struct StopOptions {
    /// Wait up to this many seconds for running commands and file transfers
    /// to finish first. What is still running then fails with code
    /// `INTERRUPTED`. Default: stop at once.
    pub drain_secs: Option<f64>,
    /// Seconds the workload gets to exit after its stop signal, instead of
    /// the machine's stop timeout; 0 kills it at once. Stop only.
    pub timeout_secs: Option<f64>,
}

impl StopOptions {
    pub fn to_engine(options: Option<StopOptions>) -> smolvm::embedded::StopOptions {
        let options = options.unwrap_or_default();
        let secs = |s: Option<f64>| {
            s.filter(|s| s.is_finite() && *s >= 0.0)
                .map(std::time::Duration::from_secs_f64)
        };
        smolvm::embedded::StopOptions {
            drain: secs(options.drain_secs),
            stop_timeout: secs(options.timeout_secs),
        }
    }
}

/// CPU, memory and disk sizes of a machine.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct MachineSizes {
    /// vCPUs.
    pub cpus: u32,
    /// Memory in MiB.
    pub memory_mib: u32,
    /// Storage disk in GiB.
    pub storage_gib: f64,
    /// Container overlay disk in GiB.
    pub overlay_gib: f64,
}

/// One published port of a machine.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct PublishedPort {
    /// Host port.
    pub host: u16,
    /// Guest port.
    pub guest: u16,
    /// `"tcp"` or `"udp"`.
    pub protocol: String,
}

/// Options for writing a file into the VM.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct FileWriteOptions {
    /// Optional octal file mode (for example, 0o644).
    pub mode: Option<u32>,
}

/// An environment variable key-value pair.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct EnvVar {
    pub key: String,
    pub value: String,
}

// ============================================================================
// Output types (Rust → JS)
// ============================================================================

/// Result of executing a command.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct ExecResult {
    /// Process exit code.
    pub exit_code: i32,
    /// Standard output.
    pub stdout: String,
    /// Standard error.
    pub stderr: String,
}

/// Information about a pulled/cached OCI image.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct ImageInfo {
    /// Image reference (e.g., "alpine:latest").
    pub reference: String,
    /// Image digest (sha256:...).
    pub digest: String,
    /// Image size in bytes.
    pub size: f64,
    /// Platform architecture (e.g., "arm64").
    pub architecture: String,
    /// Platform OS (e.g., "linux").
    pub os: String,
}

/// Result of writing a portable live checkpoint to local disk.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct LocalCheckpointResult {
    /// Compressed artifact bytes written by this capture.
    pub size_bytes: f64,
    /// Logical bytes reused from earlier checkpoints in the store.
    pub reused_bytes: f64,
    /// Source pause at the RAM/disk consistency boundary, in milliseconds.
    pub source_pause_ms: f64,
    /// Complete capture and compression time, in milliseconds.
    pub elapsed_ms: f64,
}

/// Event from a streaming exec session.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct ExecStreamEvent {
    /// Event kind: stdout, stderr, exit, or error.
    pub kind: String,
    /// Text payload for stdout/stderr events.
    pub data: Option<String>,
    /// Exit code for exit events.
    pub exit_code: Option<i32>,
    /// Error message for error events.
    pub message: Option<String>,
}

// ============================================================================
// Conversion impls
// ============================================================================

impl TryFrom<&HostMountConfig> for HostMount {
    type Error = smolvm::error::Error;

    fn try_from(m: &HostMountConfig) -> Result<Self, Self::Error> {
        // Default writable, matching the engine's own `HostMount::parse`
        // (host:guest[:ro|:rw] defaults to writable) and the `smol -v` CLI. A
        // read-only mount is opt-in via read_only: true.
        let read_only = m.read_only.unwrap_or(false);
        let staged = m.staged.unwrap_or(false);
        if read_only && staged {
            return Err(smolvm::Error::invalid_mount_path(
                "a staged mount is writable and cannot also be read-only",
            ));
        }
        let mut mount = HostMount::new(&m.source, &m.target, read_only)?;
        mount.staged = staged;
        Ok(mount)
    }
}

impl From<&PortMappingConfig> for PortMapping {
    fn from(p: &PortMappingConfig) -> Self {
        PortMapping::new(p.host, p.guest)
    }
}

impl VmResourcesConfig {
    pub fn to_vm_resources(&self) -> napi::Result<VmResources> {
        let network_backend = match self.network_backend.as_deref() {
            None => None,
            Some("tsi") => Some(smolvm::network::NetworkBackend::Tsi),
            Some("virtio-net") => Some(smolvm::network::NetworkBackend::VirtioNet),
            Some(other) => {
                return Err(napi::Error::from_reason(format!(
                    "[CONFIG_ERROR] networkBackend must be \"tsi\" or \"virtio-net\", not {other:?}"
                )))
            }
        };
        let disk_durability = match self.disk_durability.as_deref() {
            None | Some("full") => smolvm::data::resources::DiskDurability::Full,
            Some("deferred") => smolvm::data::resources::DiskDurability::Deferred,
            Some(other) => {
                return Err(napi::Error::from_reason(format!(
                    "[CONFIG_ERROR] diskDurability must be \"full\" or \"deferred\", not {other:?}"
                )))
            }
        };
        Ok(VmResources {
            disk_durability,
            network_backend,
            cpus: self.cpus.unwrap_or(DEFAULT_MICROVM_CPU_COUNT),
            memory_mib: self.memory_mib.unwrap_or(DEFAULT_MICROVM_MEMORY_MIB),
            network: self.network.unwrap_or(false),
            allowed_cidrs: self.allowed_cidrs.clone(),
            storage_gib: self.storage_gib.map(|g| g as u64),
            overlay_gib: self.overlay_gib.map(|g| g as u64),
            gpu: self.gpu.unwrap_or(false),
            gpu_vram_mib: self.gpu_vram_mib,
            cuda: self.cuda.unwrap_or(false),
            no_workspace: self.no_workspace.unwrap_or(false),
            ..Default::default()
        })
    }
}

impl From<smolvm_protocol::ImageInfo> for ImageInfo {
    fn from(info: smolvm_protocol::ImageInfo) -> Self {
        ImageInfo {
            reference: info.reference,
            digest: info.digest,
            size: info.size as f64,
            architecture: info.architecture,
            os: info.os,
        }
    }
}

impl From<AgentExecEvent> for ExecStreamEvent {
    fn from(event: AgentExecEvent) -> Self {
        match event {
            AgentExecEvent::Stdout(data) => Self {
                kind: "stdout".to_string(),
                data: Some(String::from_utf8_lossy(&data).into_owned()),
                exit_code: None,
                message: None,
            },
            AgentExecEvent::Stderr(data) => Self {
                kind: "stderr".to_string(),
                data: Some(String::from_utf8_lossy(&data).into_owned()),
                exit_code: None,
                message: None,
            },
            AgentExecEvent::Exit(exit_code) => Self {
                kind: "exit".to_string(),
                data: None,
                exit_code: Some(exit_code),
                message: None,
            },
            AgentExecEvent::Error(message) => Self {
                kind: "error".to_string(),
                data: None,
                exit_code: None,
                message: Some(message),
            },
        }
    }
}

/// Parse ExecOptions into the components needed by AgentClient::vm_exec().
pub fn parse_exec_options(options: Option<ExecOptions>) -> smolvm::embedded::ExecOptions {
    let Some(opts) = options else {
        return smolvm::embedded::ExecOptions::default();
    };
    smolvm::embedded::ExecOptions {
        env: opts
            .env
            .map(|vars| vars.into_iter().map(|v| (v.key, v.value)).collect())
            .unwrap_or_default(),
        workdir: opts.workdir,
        timeout: opts
            .timeout_secs
            .map(|s| std::time::Duration::from_secs(s as u64)),
        user: opts.user,
        stdin: opts.stdin,
    }
}
