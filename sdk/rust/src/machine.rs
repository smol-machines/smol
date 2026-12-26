//! The machine handle, and the values its operations return.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::{EgressInterceptor, MachineBuilder, MachineConfig, Port};
use crate::connect::{ConnectOptions, Target};
use crate::error::{Error, ErrorKind, Result};
use crate::exec::{ExecOptions, ExecResult, ExecStream};
use crate::transport::{cloud, local::LocalTransport, ReadyOptions, Transport};
use smol_cloud::types::MachineMetrics;

/// How long a restore waits for its machine, matching [`ReadyOptions`].
const READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
/// How often a restore looks.
const READY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// A private, machine-specific configuration for standard SSH clients.
/// Pass `config` to `ssh -F` and connect to `host`. The connection starts or
/// resumes the environment on demand without a listening host daemon.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct SshConnection {
    /// Host alias in the generated configuration.
    pub host: String,
    /// Absolute path to the generated OpenSSH configuration.
    pub config: PathBuf,
}

/// Where a machine is in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MachineState {
    /// Created or stopped; nothing is running.
    Stopped,
    /// Saving execution before releasing compute resources.
    Pausing,
    /// Execution saved durably; use resume, not start.
    Paused,
    /// Being created or booted.
    Starting,
    /// The VM process launched. This does *not* mean the guest is usable yet —
    /// see [`Machine::ready`].
    Started,
    /// Booted, with the guest agent connected.
    Running,
    /// Shutting down.
    Stopping,
    /// Failed. Waiting will not help.
    Error,
    /// Gone.
    Deleted,
    /// The target reported something this SDK does not know.
    Unknown,
}

impl MachineState {
    pub(crate) fn parse(state: &str) -> Self {
        match state {
            "created" | "stopped" => Self::Stopped,
            "paused" => Self::Paused,
            "pausing" => Self::Pausing,
            "creating" | "starting" => Self::Starting,
            "started" => Self::Started,
            "running" => Self::Running,
            "stopping" => Self::Stopping,
            "error" | "failed" => Self::Error,
            "deleted" => Self::Deleted,
            _ => Self::Unknown,
        }
    }

    /// The target's own name for this state.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Paused => "paused",
            Self::Pausing => "pausing",
            Self::Starting => "starting",
            Self::Started => "started",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Error => "error",
            Self::Deleted => "deleted",
            Self::Unknown => "unknown",
        }
    }
}

impl std::fmt::Display for MachineState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An OCI image cached in a machine's storage.
#[derive(Debug, Clone)]
pub struct ImageInfo {
    /// Image reference, as pulled.
    pub reference: String,
    /// Content digest.
    pub digest: String,
    /// Size on disk in bytes.
    pub size: u64,
    /// Image architecture.
    pub architecture: String,
    /// Image OS.
    pub os: String,
}

/// How to reach a published guest port.
#[derive(Debug, Clone)]
pub struct PortEndpoint {
    /// HTTP URL for the port.
    pub http_url: String,
    /// WebSocket URL for the same port.
    pub ws_url: String,
    /// Headers the request must carry. Empty locally, a bearer token on the
    /// cloud, whose bridge is authenticated.
    pub headers: Vec<(String, String)>,
}

/// A shareable link to a machine.
#[derive(Debug, Clone)]
pub struct ShareLink {
    /// Bearer token for the link.
    pub token: String,
    /// Full URL, absent when there is no apps domain or the name is not
    /// DNS-safe. The token can still be attached as `?t=`.
    pub url: Option<String>,
}

/// Metered usage for one machine.
#[derive(Debug, Clone, Default)]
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
#[derive(Debug, Clone, Default)]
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
#[derive(Debug, Clone)]
pub struct UsageReport {
    /// The machine this reports on.
    pub machine_id: String,
    /// Start of the reported window.
    pub from: String,
    /// End of the reported window.
    pub to: String,
    /// Metered totals.
    pub usage: UsageTotals,
    /// What those totals cost.
    pub cost: CostBreakdown,
}

/// Where a checkpoint writes, and what it may reuse.
#[derive(Debug, Clone, Default)]
pub struct CheckpointOptions {
    /// A content-addressed store to write chunks into. Reusing one store across
    /// captures of the same machine makes each later capture incremental: only
    /// changed chunks are written, and the rest are hard-linked. Local only —
    /// a cloud capture is stored by the control plane.
    pub store_dir: Option<PathBuf>,
    /// Scratch directory for capture. Defaults to the store's staging area.
    pub staging_dir: Option<PathBuf>,
    /// Cap on the prepared-chunk cache, in bytes.
    pub prepared_cache_budget_bytes: Option<u64>,
}

impl CheckpointOptions {
    /// Options with nothing set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Write chunks into this store, reusing anything already there.
    pub fn store_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.store_dir = Some(dir.into());
        self
    }

    /// Use this scratch directory during capture.
    pub fn staging_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.staging_dir = Some(dir.into());
        self
    }

    /// Cap the prepared-chunk cache.
    pub fn prepared_cache_budget_bytes(mut self, bytes: u64) -> Self {
        self.prepared_cache_budget_bytes = Some(bytes);
        self
    }
}

/// Totals to grow a running machine to. Unset fields stay unchanged. RAM and
/// disks only grow; CPUs can also shrink on Linux x86_64.
#[derive(Debug, Clone, Default)]
pub struct Resize {
    /// Total vCPUs.
    pub cpus: Option<u8>,
    /// Total guest RAM in MiB.
    pub memory_mib: Option<u32>,
    /// Storage disk size in GiB.
    pub storage_gib: Option<u64>,
    /// Overlay disk size in GiB.
    pub overlay_gib: Option<u64>,
}

impl Resize {
    /// A resize with nothing set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Grow or shrink to this many vCPUs.
    pub fn cpus(mut self, cpus: u8) -> Self {
        self.cpus = Some(cpus);
        self
    }

    /// Grow guest RAM to this many MiB.
    pub fn memory_mib(mut self, mib: u32) -> Self {
        self.memory_mib = Some(mib);
        self
    }

    /// Grow the storage disk to this many GiB.
    pub fn storage_gib(mut self, gib: u64) -> Self {
        self.storage_gib = Some(gib);
        self
    }

    /// Grow the overlay disk to this many GiB.
    pub fn overlay_gib(mut self, gib: u64) -> Self {
        self.overlay_gib = Some(gib);
        self
    }
}

/// A machine's resources after a resize.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineResources {
    /// Online vCPUs.
    pub cpus: u8,
    /// Guest RAM in MiB.
    pub memory_mib: u32,
    /// Storage disk size in GiB, or `None` while it has the default size.
    pub storage_gib: Option<u64>,
    /// Overlay disk size in GiB, or `None` while it has the default size.
    pub overlay_gib: Option<u64>,
}

/// What a local capture cost and produced.
#[derive(Debug, Clone)]
pub struct CheckpointResult {
    /// Size of the artifact in bytes.
    pub size_bytes: u64,
    /// Bytes served from the store rather than written again. Zero without a
    /// store, and most of the artifact on a warm incremental capture.
    pub reused_bytes: u64,
    /// How long the source machine was paused. This is the only part the
    /// workload notices.
    pub source_pause: std::time::Duration,
    /// Wall-clock time for the whole capture.
    pub elapsed: std::time::Duration,
}

/// A capture the control plane is holding.
#[derive(Debug, Clone)]
pub struct CloudCheckpoint {
    /// Capture id.
    pub id: String,
    /// The machine this captures.
    pub machine_id: String,
    /// Capture status, `ready` once it can be restored from.
    pub status: String,
    /// Size of the stored artifact.
    pub size_bytes: u64,
    /// Architecture the capture was taken on. A capture only restores on its
    /// own architecture.
    pub arch: String,
    /// When the capture was taken.
    pub created_at: String,
    /// Pre-signed URL to download the artifact.
    pub download_url: Option<String>,
}

/// A capture, which is a different object on each target.
///
/// Locally it is a file you chose the path for, and the interesting part is
/// what it cost. On the cloud it is a durable object the control plane holds,
/// and the interesting part is how to get it back.
#[derive(Debug, Clone)]
pub enum Checkpoint {
    /// Written to the path you gave.
    Local(CheckpointResult),
    /// Stored by the control plane.
    Cloud(CloudCheckpoint),
}

impl Checkpoint {
    /// The local capture, if this was one.
    pub fn local(&self) -> Option<&CheckpointResult> {
        match self {
            Self::Local(result) => Some(result),
            Self::Cloud(_) => None,
        }
    }

    /// The cloud capture, if this was one.
    pub fn cloud(&self) -> Option<&CloudCheckpoint> {
        match self {
            Self::Cloud(info) => Some(info),
            Self::Local(_) => None,
        }
    }

    /// Size of the artifact, whichever kind it is.
    pub fn size_bytes(&self) -> u64 {
        match self {
            Self::Local(result) => result.size_bytes,
            Self::Cloud(info) => info.size_bytes,
        }
    }
}

/// What a `.smolmachine` export of a machine carries.
#[derive(Debug, Clone, Default)]
pub struct PackOptions {
    /// Include the `/workspace` mount's contents, not only the machine's disks.
    pub include_workspace: bool,
    /// Write one self-contained file instead of a stub plus assets.
    pub single_file: bool,
}

impl PackOptions {
    /// Options with nothing set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Include the workspace mount's contents.
    pub fn include_workspace(mut self, include: bool) -> Self {
        self.include_workspace = include;
        self
    }

    /// Write one self-contained file.
    pub fn single_file(mut self, single: bool) -> Self {
        self.single_file = single;
        self
    }
}

/// How a branch is made.
#[derive(Debug, Clone, Default)]
pub struct BranchOptions {
    /// Inbound port forwards for the branch. A branch does not inherit its
    /// source's forwards, because two machines cannot listen on one host port.
    pub ports: Vec<Port>,
    /// Make the branch itself checkpointable, at some cost to branch time.
    pub checkpointable: bool,
    /// How many branches to boot at once in [`Machine::branch_batch`].
    pub parallel: usize,
    /// Keep the source paused as a reusable branch base instead of resuming
    /// it. Later branches start from that same state, and on the cloud a
    /// frozen source no longer counts toward the concurrency cap. The source
    /// cannot run commands again; work in its branches, or stop it.
    pub freeze_source: bool,
    /// Labels set on the branch over the ones it inherits from its source.
    /// Needs an engine with `machine branch --label`.
    pub labels: Vec<(String, String)>,
}

impl BranchOptions {
    /// Options with nothing set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Forward a host port into the branch.
    pub fn port(mut self, port: Port) -> Self {
        self.ports.push(port);
        self
    }

    /// Make the branch checkpointable in turn.
    pub fn checkpointable(mut self, checkpointable: bool) -> Self {
        self.checkpointable = checkpointable;
        self
    }

    /// Boot this many branches at once during a batch branch.
    pub fn parallel(mut self, parallel: usize) -> Self {
        self.parallel = parallel;
        self
    }

    /// Keep the source paused as a reusable branch base.
    pub fn freeze_source(mut self, freeze_source: bool) -> Self {
        self.freeze_source = freeze_source;
        self
    }

    /// Set a label on the branch, replacing an inherited value of the same key.
    pub fn label(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.labels.push((key.into(), value.into()));
        self
    }
}

/// A handle to one machine, wherever it runs.
///
/// The handle owns nothing: dropping it neither stops nor deletes the machine.
/// Cloning is cheap, and every clone drives the same machine.
#[derive(Debug, Clone)]
pub struct Machine {
    transport: Arc<dyn Transport>,
}

impl Machine {
    pub(crate) fn from_transport(transport: Box<dyn Transport>) -> Self {
        Self {
            transport: Arc::from(transport),
        }
    }

    /// Start describing a machine of this name.
    pub fn builder(name: impl Into<String>) -> MachineBuilder {
        MachineBuilder::new(name)
    }

    /// Create a machine locally. The VM is not started yet.
    pub fn create(config: MachineConfig) -> Result<Self> {
        Self::create_with(config, &ConnectOptions::local())
    }

    /// Create a machine on the target these options select.
    ///
    /// Locally the machine is created stopped, and [`Machine::start`] boots it.
    /// On the cloud, create also starts and waits for readiness, because a
    /// cloud machine that exists but never became ready is an orphan that
    /// bills.
    pub fn create_with(config: MachineConfig, connect: &ConnectOptions) -> Result<Self> {
        match connect.target() {
            Target::Local => {
                let name = config.name.clone();
                let interceptor = config
                    .egress_interceptor
                    .clone()
                    .or_else(|| connect.egress_interceptor.clone());
                if interceptor.is_some() && config.branchable {
                    return Err(Error::new(
                        ErrorKind::Config,
                        "egress interceptor cannot be combined with branchable machines",
                    ));
                }
                // Validate the config before looking for the CLI: a bad config
                // is a bad config whether or not an engine is installed, and
                // reporting "no smolvm on PATH" for it sends the caller to fix
                // the wrong thing.
                let credential_env = config.credential_env();
                let smolfile = config.credential_smolfile();
                let (mut args, ports) = config.into_local_args()?;
                let cli = crate::transport::local::resolve_engine()?;
                let smolfile = smolfile
                    .map(crate::transport::local::TempSmolfile::write)
                    .transpose()?;
                if let Some(file) = &smolfile {
                    // Right after `--name NAME`, ahead of any `-- command`.
                    args.splice(4..4, ["-s".to_string(), file.path().display().to_string()]);
                }
                let mut transport = crate::transport::local::create(
                    &cli,
                    args,
                    &name,
                    ports,
                    crate::transport::local::CredentialEnv::new(credential_env),
                )?;
                drop(smolfile);
                if let Some(binding) = interceptor {
                    transport.set_interceptor(binding)?;
                }
                Ok(Self::from_transport(Box::new(transport)))
            }
            Target::Cloud => {
                if connect.egress_interceptor.is_some() {
                    return Err(Error::new(
                        ErrorKind::NotSupported,
                        "egress interception is local-only",
                    ));
                }
                let branchable = config.branchable;
                let wait_for_ports = config.wait_for_ports.unwrap_or(true);
                let credentials = config.cloud_credentials();
                let request = config.into_cloud_request()?;
                let client = connect.client()?;
                for (name, credential) in &credentials {
                    client.set_credential(name, credential)?;
                }
                Ok(Self::from_transport(Box::new(cloud::create(
                    &client,
                    &request,
                    branchable,
                    wait_for_ports,
                )?)))
            }
        }
    }

    /// Attach to an existing local machine that is running or starting.
    ///
    /// Connecting starts nothing: a stopped machine is an
    /// [`ErrorKind::InvalidState`] error that says how to start it, returned
    /// at once rather than after a start that may take seconds or fail. To
    /// start it as part of connecting, use [`Machine::connect_with`] and
    /// [`ConnectOptions::start_if_stopped`]; to get a handle without any check,
    /// use [`Machine::attach`].
    pub fn connect(name: impl Into<String>) -> Result<Self> {
        Self::connect_with(name, &ConnectOptions::local())
    }

    /// Attach to an existing machine on the target these options select.
    ///
    /// Locally this re-opens a persisted machine by name. It must be running
    /// or starting; a stopped or paused one is an [`ErrorKind::InvalidState`]
    /// error naming the state and the fix, unless
    /// [`ConnectOptions::start_if_stopped`] is set, in which case it is started
    /// (or resumed) here. On the cloud it looks the machine up by id, or by
    /// name, and never starts it: a machine created through the REST API
    /// (`POST /v1/machines`) or the console is stopped until started, so call
    /// [`Machine::start`] rather than waiting for readiness.
    pub fn connect_with(name: impl Into<String>, connect: &ConnectOptions) -> Result<Self> {
        let name = name.into();
        match connect.target() {
            Target::Local => {
                let mut transport = LocalTransport::new(&name)?;
                if let Some(binding) = connect.egress_interceptor.clone() {
                    transport.set_interceptor(binding)?;
                }
                transport.require_running(connect.start_if_stopped)?;
                Ok(Self::from_transport(Box::new(transport)))
            }
            Target::Cloud => {
                if connect.egress_interceptor.is_some() {
                    return Err(Error::new(
                        ErrorKind::NotSupported,
                        "egress interception is local-only",
                    ));
                }
                let client = connect.client()?;
                Ok(Self::from_transport(Box::new(cloud::connect(
                    &client, &name,
                )?)))
            }
        }
    }

    /// Attach to a local machine without starting it.
    ///
    /// Use this to inspect or delete a stopped machine, or to get a handle for
    /// one you know is already running.
    pub fn attach(name: impl Into<String>) -> Result<Self> {
        Ok(Self::from_transport(Box::new(LocalTransport::new(name)?)))
    }

    /// Create a stopped local machine from a portable checkpoint on disk.
    pub fn restore_checkpoint(name: impl Into<String>, artifact: impl AsRef<Path>) -> Result<Self> {
        let name = name.into();
        let cli = crate::transport::local::resolve_engine()?;
        let args = vec![
            "machine".to_string(),
            "create".to_string(),
            "--name".to_string(),
            name.clone(),
            "--from".to_string(),
            artifact.as_ref().to_string_lossy().to_string(),
        ];
        Ok(Self::from_transport(Box::new(
            crate::transport::local::create(
                &cli,
                args,
                &name,
                Vec::new(),
                crate::transport::local::CredentialEnv::default(),
            )?,
        )))
    }

    /// Create a machine from a capture the control plane is holding.
    ///
    /// `checkpoint` is the id from [`Machine::checkpoint`] or
    /// [`Machine::checkpoints`], not a path — the artifact never touches your
    /// disk. Unlike the local restore, this also starts the machine and waits
    /// for it, because a cloud machine that exists but never became ready is an
    /// orphan that bills.
    ///
    /// A capture only restores on the architecture it was taken on.
    pub fn restore_cloud_checkpoint(
        name: impl Into<String>,
        checkpoint: &str,
        connect: &ConnectOptions,
    ) -> Result<Self> {
        Self::restore_cloud(name.into(), checkpoint, None, connect)
    }

    /// [`Machine::restore_cloud_checkpoint`] with `cache_disk` mounted in
    /// place of the cache the checkpoint was captured with. The checkpoint's
    /// machine must have been created with [`crate::MachineBuilder::cache_slot`],
    /// and the cache must be no larger than that slot and mount at its path.
    /// One base checkpoint then resumes with each project's own cache.
    pub fn restore_cloud_checkpoint_with_cache_disk(
        name: impl Into<String>,
        checkpoint: &str,
        cache_disk: smol_cloud::types::MachineCacheDisk,
        connect: &ConnectOptions,
    ) -> Result<Self> {
        Self::restore_cloud(name.into(), checkpoint, Some(&cache_disk), connect)
    }

    fn restore_cloud(
        name: String,
        checkpoint: &str,
        cache_disk: Option<&smol_cloud::types::MachineCacheDisk>,
        connect: &ConnectOptions,
    ) -> Result<Self> {
        if connect.target() != Target::Cloud {
            return Err(Error::new(
                ErrorKind::NotSupported,
                "restoring by checkpoint id is a cloud operation; \
                 a local capture is a file, so pass its path to restore_checkpoint",
            ));
        }
        let client = connect.client()?;
        let restored = match cache_disk {
            Some(cache_disk) => {
                client.restore_checkpoint_with_cache_disk(checkpoint, &name, cache_disk)?
            }
            None => client.restore_checkpoint(checkpoint, &name)?,
        };
        let transport = crate::transport::cloud::CloudTransport::new(
            client.clone(),
            restored.display_name(),
            restored.id.clone(),
        );

        // Same bargain as create: if it cannot be made ready, do not hand back
        // a machine that quietly bills.
        if let Err(error) = client
            .start(&restored.id, false)
            .and_then(|()| client.wait_until_ready(&restored.id, READY_TIMEOUT, READY_INTERVAL))
        {
            let _ = client.delete(&restored.id);
            return Err(error.into());
        }
        Ok(Self::from_transport(Box::new(transport)))
    }

    /// Check that a cloud connection works: the key is accepted and the base
    /// URL answers with a machine list. Errors otherwise, including when a
    /// proxy or a wrong URL answers with something that is not a machine list.
    pub fn probe(connect: &ConnectOptions) -> Result<()> {
        if connect.target() != Target::Cloud {
            return Err(Error::new(ErrorKind::NotSupported, "probe is cloud-only"));
        }
        connect.client()?.machines()?;
        Ok(())
    }

    /// Delete a capture the control plane is holding, by the id from
    /// [`Machine::checkpoint`] or [`Machine::checkpoints`]. A local capture is a
    /// file; remove it like any other.
    pub fn delete_cloud_checkpoint(checkpoint: &str, connect: &ConnectOptions) -> Result<()> {
        if connect.target() != Target::Cloud {
            return Err(Error::new(
                ErrorKind::NotSupported,
                "deleting by checkpoint id is a cloud operation; a local capture is a file",
            ));
        }
        Ok(connect.client()?.delete_checkpoint(checkpoint)?)
    }

    /// Upload a `.checkpoint` file taken on this computer, such as one from
    /// [`Machine::checkpoint`], so it can be restored in the cloud with
    /// [`Machine::restore_cloud_checkpoint`]. Returns the cloud checkpoint id.
    ///
    /// The bytes go straight to object storage; the cloud then reads the
    /// checkpoint's own manifest and refuses a file it cannot run.
    pub fn upload_checkpoint(
        artifact: impl AsRef<Path>,
        connect: &ConnectOptions,
    ) -> Result<String> {
        if connect.target() != Target::Cloud {
            return Err(Error::new(
                ErrorKind::NotSupported,
                "uploading a checkpoint is a cloud operation; connect with the cloud target",
            ));
        }
        let client = connect.client()?;
        Ok(client
            .upload_checkpoint(artifact.as_ref(), &mut |_, _| {})?
            .id)
    }

    /// Resume a checkpoint file taken on this computer as a running cloud
    /// machine: upload it, restore it with outbound network access when
    /// `network` is set, start it and wait for it.
    pub fn restore_checkpoint_in_cloud(
        name: impl Into<String>,
        artifact: impl AsRef<Path>,
        connect: &ConnectOptions,
        network: bool,
    ) -> Result<Self> {
        let checkpoint = Self::upload_checkpoint(artifact, connect)?;
        let name = name.into();
        let client = connect.client()?;
        let policy = smol_cloud::types::Network {
            mode: Some(if network { "open" } else { "blocked" }.to_string()),
            cidrs: Vec::new(),
            hosts: Vec::new(),
        };
        let restored = client.restore_checkpoint_with_network(&checkpoint, &name, &policy)?;
        let transport = crate::transport::cloud::CloudTransport::new(
            client.clone(),
            restored.display_name(),
            restored.id.clone(),
        );
        if let Err(error) = client
            .start(&restored.id, false)
            .and_then(|()| client.wait_until_ready(&restored.id, READY_TIMEOUT, READY_INTERVAL))
        {
            let _ = client.delete(&restored.id);
            return Err(error.into());
        }
        Ok(Self::from_transport(Box::new(transport)))
    }

    /// The machine's name.
    pub fn name(&self) -> &str {
        self.transport.name()
    }

    /// The machine's identifier on its target: the name locally, the
    /// control-plane id on the cloud.
    pub fn id(&self) -> &str {
        self.transport.id()
    }

    /// Where this machine runs.
    pub fn target(&self) -> Target {
        self.transport.target()
    }

    /// Prepare SSH access for an editor or another standard SSH client.
    ///
    /// This does not start the environment, change the user's SSH configuration,
    /// or access their SSH agent. The client starts or resumes the machine when
    /// it connects. Currently local-only; cloud returns `NotSupported`.
    pub fn ssh_connection(&self) -> Result<SshConnection> {
        self.transport.ssh_connection()
    }

    /// The VM process id. Always `None` for a cloud machine, whose process
    /// lives on a node you do not own.
    pub fn pid(&self) -> Option<i32> {
        self.transport.pid()
    }

    /// Whether the VM is alive.
    pub fn is_running(&self) -> bool {
        self.transport.is_running()
    }

    /// Where the machine is in its lifecycle.
    pub fn state(&self) -> MachineState {
        self.transport.state()
    }

    /// The machine's full cloud record, every field the control plane returns
    /// (env, readiness, ports, …). Cloud only.
    pub fn info(&self) -> Result<serde_json::Value> {
        self.transport.info()
    }

    /// The last `tail` lines of the machine's console log. Cloud only.
    pub fn logs(&self, tail: u32) -> Result<String> {
        self.transport.logs(tail)
    }

    /// Export this stopped machine as a `.smolmachine` in your registry
    /// namespace. Distinct from a portable checkpoint, which also keeps live
    /// memory. Cloud only.
    pub fn export_artifact(&self) -> Result<serde_json::Value> {
        self.transport.export_artifact()
    }

    /// Write this machine's disks (and optionally its workspace) as a pack.
    /// `output` names the `.smolmachine` sidecar or the executable stub; the
    /// returned path is the file that exists. The machine must be stopped.
    /// Local only.
    pub fn export_pack(&self, output: impl AsRef<Path>, options: PackOptions) -> Result<PathBuf> {
        self.transport.export_pack(output.as_ref(), &options)
    }

    /// Whether the machine is ready to do work.
    ///
    /// This is strictly later than running: a started machine is still booting,
    /// and acting then is the race that passes on a slow cold start and fails
    /// on a warm one.
    pub fn ready(&self) -> Result<bool> {
        self.transport.ready()
    }

    /// Block until the machine is ready to do work.
    pub fn wait_until_ready(&self) -> Result<()> {
        self.transport.wait_until_ready(ReadyOptions::default())
    }

    /// Block until the machine is ready, with your own deadline.
    pub fn wait_until_ready_with(&self, options: ReadyOptions) -> Result<()> {
        self.transport.wait_until_ready(options)
    }

    /// The host port forwarding to a published guest port.
    pub fn host_port(&self, guest_port: u16) -> Result<Option<u16>> {
        self.transport.host_port(guest_port)
    }

    /// Every published guest port.
    pub fn guest_ports(&self) -> Result<Vec<u16>> {
        self.transport.guest_ports()
    }

    /// How to reach a published guest port over HTTP or WebSocket.
    pub fn endpoint(&self, port: u16, path: &str) -> Result<PortEndpoint> {
        self.transport.endpoint(port, path)
    }

    /// Open a loopback TCP tunnel to a published guest port.
    /// Closing or dropping the handle disconnects its clients.
    pub fn tunnel(&self, port: u16) -> Result<crate::Tunnel> {
        if port == 0 {
            return Err(Error::new(ErrorKind::Config, "guest port must be nonzero"));
        }
        crate::Tunnel::open(self.transport.tunnel_target(port)?)
    }

    /// The machine's public URL, if its target publishes one.
    pub fn url(&self) -> Result<Option<String>> {
        self.transport.url()
    }

    /// Boot the machine and wait for the guest agent to answer.
    pub fn start(&self) -> Result<()> {
        self.transport.start()
    }

    /// Start a stopped machine and return once the start is accepted, without
    /// waiting for readiness: for starting many machines and polling
    /// [`Machine::ready`] yourself.
    pub fn start_without_waiting(&self) -> Result<()> {
        self.transport.start_without_waiting()
    }

    /// Start a local machine with a trusted host egress interceptor.
    /// The handle reuses this binding on its later starts.
    pub fn start_with_interceptor(&self, binding: &EgressInterceptor) -> Result<()> {
        self.transport.start_with_interceptor(binding)
    }

    /// Boot the machine as a branch source, with cloneable guest RAM, so
    /// [`Machine::branch`] can clone it later.
    pub fn start_branchable(&self) -> Result<()> {
        self.transport.start_branchable()
    }

    /// Run a command in the guest and wait for it.
    pub fn exec<I, S>(&self, command: I) -> Result<ExecResult>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.exec_with(command, ExecOptions::new())
    }

    /// Run a command with explicit environment, directory, timeout or user.
    pub fn exec_with<I, S>(&self, command: I, options: ExecOptions) -> Result<ExecResult>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        options.validate()?;
        if options.needs_stream() {
            return Err(crate::Error::new(
                crate::ErrorKind::Config,
                "a tty or an open stdin needs exec_stream()",
            ));
        }
        self.transport
            .exec(command.into_iter().map(Into::into).collect(), options)
    }

    /// Run a command and read its output as it arrives. The stream can kill
    /// the command; see [`ExecStream::kill`].
    pub fn exec_stream<I, S>(&self, command: I, options: ExecOptions) -> Result<ExecStream>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        options.validate()?;
        self.transport
            .exec_stream(command.into_iter().map(Into::into).collect(), options)
    }

    /// Pull an OCI image if needed, run a command inside it on an overlay
    /// rootfs, then clean up. Local only: a cloud machine is created from its
    /// image instead.
    pub fn run<I, S>(&self, image: &str, command: I) -> Result<ExecResult>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.run_with(image, command, ExecOptions::new())
    }

    /// [`Machine::run`] with explicit environment, directory, timeout or user.
    pub fn run_with<I, S>(
        &self,
        image: &str,
        command: I,
        options: ExecOptions,
    ) -> Result<ExecResult>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        options.validate()?;
        self.transport.run(
            image,
            command.into_iter().map(Into::into).collect(),
            options,
        )
    }

    /// Pull an OCI image into the machine's storage. Local only.
    pub fn pull_image(&self, image: &str) -> Result<ImageInfo> {
        self.transport.pull_image(image)
    }

    /// Every OCI image cached in the machine's storage. Local only.
    pub fn list_images(&self) -> Result<Vec<ImageInfo>> {
        self.transport.list_images()
    }

    /// Write a file into the running guest.
    pub fn write_file(&self, path: &str, data: impl Into<Vec<u8>>) -> Result<()> {
        self.transport.write_file(path, data.into(), None)
    }

    /// Write a file into the running guest with an explicit mode.
    pub fn write_file_with_mode(
        &self,
        path: &str,
        data: impl Into<Vec<u8>>,
        mode: u32,
    ) -> Result<()> {
        self.transport.write_file(path, data.into(), Some(mode))
    }

    /// Read a file out of the running guest.
    pub fn read_file(&self, path: &str) -> Result<Vec<u8>> {
        self.transport.read_file(path)
    }

    /// Copy a file out of the running guest to `host_path`, without holding
    /// it in memory. Local only; on the cloud use [`Machine::read_file`].
    pub fn copy_out(&self, guest_path: &str, host_path: impl AsRef<Path>) -> Result<()> {
        self.transport.copy_out(guest_path, host_path.as_ref())
    }

    /// Copy a host file or directory into the running guest at `guest_path`,
    /// without holding it in memory. A directory is copied the way `cp -r`
    /// does, into `guest_path` under its own name when that is an existing
    /// directory and as `guest_path` otherwise, with an engine of 1.34 or
    /// later; an older engine refuses a directory. Local only; on the cloud
    /// use [`Machine::write_file`] per file.
    pub fn copy_in(&self, host_path: impl AsRef<Path>, guest_path: &str) -> Result<()> {
        self.transport.copy_in(host_path.as_ref(), guest_path)
    }

    /// The host directory the engine keeps this machine's disks, sockets and
    /// logs in, such as `egress-denials.log`. Local only.
    pub fn data_dir(&self) -> Result<PathBuf> {
        self.transport.data_dir()
    }

    /// Capture this running machine.
    ///
    /// Locally this writes to `output`. On the cloud, pass `None`: the control
    /// plane stores the capture and hands back a download URL.
    pub fn checkpoint(&self, output: Option<&Path>) -> Result<Checkpoint> {
        self.checkpoint_with(output, CheckpointOptions::new())
    }

    /// Capture this running machine, reusing a content-addressed store.
    ///
    /// Pointing every local capture of a machine at the same store makes all
    /// but the first incremental.
    pub fn checkpoint_with(
        &self,
        output: Option<&Path>,
        options: CheckpointOptions,
    ) -> Result<Checkpoint> {
        self.transport.checkpoint(output, options)
    }

    /// Every stored capture of this machine. Cloud only: a local capture is a
    /// file you chose the path for, so the engine keeps no list.
    pub fn checkpoints(&self) -> Result<Vec<Checkpoint>> {
        self.transport.checkpoints()
    }

    /// Branch this running, branchable machine, sharing its live RAM and disks
    /// copy-on-write.
    pub fn branch(&self, name: impl AsRef<str>) -> Result<Machine> {
        self.branch_with(name, BranchOptions::new())
    }

    /// [`Machine::branch`] with port forwards, or a branch that is itself
    /// checkpointable.
    pub fn branch_with(&self, name: impl AsRef<str>, options: BranchOptions) -> Result<Machine> {
        Ok(Machine::from_transport(
            self.transport.branch(name.as_ref(), &options)?,
        ))
    }

    /// Branch this machine many times, booting the branches in bounded waves.
    ///
    /// The call is transactional: if any branch fails, every branch made by
    /// this call is removed before the error returns.
    pub fn branch_batch<I, S>(&self, names: I, options: BranchOptions) -> Result<Vec<Machine>>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let names: Vec<String> = names.into_iter().map(Into::into).collect();
        Ok(self
            .transport
            .branch_batch(&names, &options)?
            .into_iter()
            .map(Machine::from_transport)
            .collect())
    }

    /// Copy guest-local staged mounts back to their host sources. Local only.
    pub fn sync(&self) -> Result<()> {
        self.transport.sync()
    }

    /// Metered usage and cost so far. Cloud only.
    pub fn usage(&self) -> Result<UsageReport> {
        self.transport.usage()
    }

    /// Publish a shareable link to the machine. Cloud only.
    pub fn share(&self) -> Result<ShareLink> {
        self.transport.share()
    }

    /// Withdraw a previously published link. Cloud only.
    pub fn unshare(&self) -> Result<()> {
        self.transport.unshare()
    }

    /// Publish this machine's cache disk, the version it started from plus
    /// everything it wrote, as its cache disk's next version. Stop the machine
    /// first: a running machine is still writing it. Cloud only.
    pub fn publish_cache_disk(&self) -> Result<smol_cloud::types::PublishedCacheDisk> {
        self.transport.publish_cache_disk()
    }

    /// Shut the machine down, keeping its disks.
    pub fn stop(&self) -> Result<()> {
        self.transport.stop()
    }

    /// Add CPUs, RAM or disk to this running machine without rebooting it.
    ///
    /// Sizes are totals. Every target is checked before anything changes, then
    /// RAM, CPUs and disks are applied in that order. On the cloud the machine
    /// has one disk, set with `storage_gib`, and memory and disk only grow.
    pub fn resize(&self, resize: &Resize) -> Result<MachineResources> {
        self.transport.resize(resize)
    }

    /// Replace this stopped machine's network policy with exactly `policy`:
    /// no network, every host, or an allow-list that drops whatever the machine
    /// allowed before. Takes effect on the next start. Local only; a cloud
    /// machine's network is set when it is created. Needs engine 1.28 or newer.
    pub fn update_network(&self, policy: &crate::config::NetworkPolicy) -> Result<()> {
        self.transport.update_network(policy)
    }

    /// Replace this machine's environment with exactly `env`. A running
    /// machine's next command sees the new values, with no restart. Cloud
    /// only for now; locally use `smol machine update -e`.
    pub fn set_env(&self, env: &std::collections::BTreeMap<String, String>) -> Result<()> {
        self.transport.set_env(env)
    }

    /// Merge `labels` into this machine's labels; a `None` value removes
    /// that label. Cloud only for now.
    pub fn set_labels(
        &self,
        labels: &std::collections::BTreeMap<String, Option<String>>,
    ) -> Result<()> {
        self.transport.set_labels(labels)
    }

    /// This machine's live resource use: CPU, memory, disk and egress.
    /// Cloud only for now.
    pub fn metrics(&self) -> Result<MachineMetrics> {
        self.transport.metrics()
    }

    /// Replace this machine's credential bindings with exactly
    /// `credentials`, while it is created, stopped or running. A running
    /// machine takes the change at once: a new host is trusted and a removed
    /// binding stops being substituted, with no restart.
    ///
    /// Locally a binding's `value` reaches only the engine processes this SDK
    /// runs, and methods are fixed at create; a machine that booted with no
    /// bindings takes them from its next start. Needs engine 1.36.1 or newer.
    /// On the cloud each `value` is stored for your account first, and a
    /// binding without one uses the credential already stored.
    pub fn set_credentials(&self, credentials: &[crate::config::Credential]) -> Result<()> {
        self.transport.set_credentials(credentials)
    }

    /// Hand this machine new values for its credential bindings, by binding
    /// name; its next request to a bound host carries them, with no restart.
    /// On the cloud a value belongs to your account's credential of that
    /// name, so every machine bound to it gets the new value.
    pub fn update_credential_values<I, K, V>(&self, values: I) -> Result<()>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let values = values
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        self.transport.update_credential_values(&values)
    }

    /// The network policy this machine starts with.
    pub fn network(&self) -> Result<crate::config::NetworkPolicy> {
        self.transport.network()
    }

    /// Save RAM and disk durably, then stop at that boundary.
    pub fn pause(&self) -> Result<()> {
        self.transport.pause()
    }

    /// Resume saved execution in this machine.
    pub fn resume(&self) -> Result<()> {
        self.transport.resume()
    }

    /// Resume saved execution and return without waiting for readiness.
    pub fn resume_without_waiting(&self) -> Result<()> {
        self.transport.resume_without_waiting()
    }

    /// Stop the machine and remove its storage. Not reversible.
    pub fn delete(&self) -> Result<()> {
        self.transport.delete()
    }

    /// Delete the machine and take a final, settled usage reading. Cloud only.
    ///
    /// The control plane samples usage synchronously before teardown, so this
    /// is the last chance to learn what a machine cost — after the delete there
    /// is nothing left to ask.
    pub fn delete_with_usage(&self) -> Result<UsageReport> {
        self.transport.delete_with_usage()
    }
}

/// One machine as a listing reports it, without attaching to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineSummary {
    /// Machine name.
    pub name: String,
    /// The cloud `mach-…` id, or the name on local.
    pub id: String,
    /// Lifecycle state, as [`Machine::state`] would report it.
    pub state: MachineState,
    /// Base image, when the machine boots one.
    pub image: Option<String>,
    /// Caller metadata given at create. Local only; empty on cloud.
    pub labels: std::collections::BTreeMap<String, String>,
    /// Host PID of the VM process while it runs. Local only.
    pub pid: Option<i32>,
    /// Whether the record outlives the process that created it.
    pub persistent: bool,
    /// Whether the VM outlives the process that starts it. Always true on cloud.
    pub detached: bool,
    /// Whether the machine can be branched.
    pub branchable: bool,
}

impl MachineSummary {
    fn from_local_row(row: &serde_json::Value) -> Option<Self> {
        let name = row.get("name")?.as_str()?.to_string();
        let flag = |key: &str| row.get(key).and_then(|v| v.as_bool()).unwrap_or(false);
        Some(Self {
            id: name.clone(),
            name,
            state: MachineState::parse(row.get("state").and_then(|v| v.as_str()).unwrap_or("")),
            image: row
                .get("image")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            labels: row
                .get("labels")
                .and_then(|v| v.as_object())
                .map(|labels| {
                    labels
                        .iter()
                        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                        .collect()
                })
                .unwrap_or_default(),
            pid: row
                .get("pid")
                .and_then(|v| v.as_i64())
                .and_then(|pid| i32::try_from(pid).ok()),
            persistent: !flag("ephemeral"),
            detached: flag("detached"),
            branchable: flag("branchable") || flag("forkable"),
        })
    }

    fn carries(&self, labels: &[(&str, &str)]) -> bool {
        labels
            .iter()
            .all(|(key, value)| self.labels.get(*key).map(String::as_str) == Some(*value))
    }
}

impl Machine {
    /// List every machine the target knows about, including ones created by
    /// other processes or by this one before it restarted. Locally that is the
    /// engine's own database, the one `smolvm machine ls` reads; on the cloud,
    /// the account's machines. Keep only machines carrying every one of
    /// `labels`, then [`Machine::connect`] to pick one up.
    pub fn list(connect: &ConnectOptions, labels: &[(&str, &str)]) -> Result<Vec<MachineSummary>> {
        let all = if connect.target() == Target::Cloud {
            connect
                .client()?
                .machines_labeled(labels)?
                .into_iter()
                .map(|machine| MachineSummary {
                    name: machine.display_name().to_string(),
                    state: MachineState::parse(&machine.state),
                    image: machine.source.as_ref().and_then(|s| s.reference.clone()),
                    id: machine.id,
                    labels: machine.labels,
                    pid: None,
                    persistent: !machine.ephemeral.unwrap_or(false),
                    detached: true,
                    branchable: false,
                })
                .collect::<Vec<_>>()
        } else {
            crate::transport::local::list_rows()?
                .iter()
                .filter_map(MachineSummary::from_local_row)
                .collect()
        };
        Ok(all.into_iter().filter(|m| m.carries(labels)).collect())
    }
}

/// Every machine in a cloud account, attached. [`Machine::list`] lists either
/// target without attaching, and can keep only machines carrying given labels.
pub fn list_cloud_machines(connect: &ConnectOptions) -> Result<Vec<Machine>> {
    if connect.target() != Target::Cloud {
        return Err(Error::new(
            ErrorKind::NotSupported,
            "listing machines is a cloud operation; pass ConnectOptions::cloud()",
        ));
    }
    let client = connect.client()?;
    Ok(client
        .machines()?
        .into_iter()
        .map(|machine| {
            let name = machine.display_name().to_string();
            Machine::from_transport(Box::new(crate::transport::cloud::CloudTransport::new(
                client.clone(),
                name,
                machine.id,
            )))
        })
        .collect())
}

/// Cache disks: disk images many machines start from, each through its own
/// copy-on-write layer, published in immutable versions. Cloud only.
///
/// ```no_run
/// # fn main() -> smolmachines::Result<()> {
/// use smolmachines::{CacheDisk, ConnectOptions, Machine};
/// let cloud = ConnectOptions::cloud();
/// CacheDisk::create(&cloud, "deps", None, None)?;              // v0: empty
/// let m = Machine::builder("dev").image("node:22").cache_disk("deps").create_with(&cloud)?;
/// m.exec(["sh", "-c", "cd /cache && npm install"])?;
/// m.stop()?;
/// m.publish_cache_disk()?;                                      // v1
/// # Ok(()) }
/// ```
pub struct CacheDisk;

impl CacheDisk {
    fn client(connect: &ConnectOptions) -> Result<smol_cloud::blocking::Client> {
        if connect.target() != Target::Cloud {
            return Err(Error::new(
                ErrorKind::NotSupported,
                "cache disks are a cloud target feature",
            ));
        }
        connect.client()
    }

    /// Create a cache disk; its version 0 is an empty filesystem.
    pub fn create(
        connect: &ConnectOptions,
        name: &str,
        size_gb: Option<u32>,
        mount_path: Option<&str>,
    ) -> Result<smol_cloud::types::CacheDisk> {
        Ok(
            Self::client(connect)?.create_cache_disk(&smol_cloud::types::CreateCacheDisk {
                name: name.to_string(),
                size_gb,
                mount_path: mount_path.map(str::to_string),
            })?,
        )
    }

    /// Every cache disk in the account, versions newest first.
    pub fn list(connect: &ConnectOptions) -> Result<Vec<smol_cloud::types::CacheDisk>> {
        Ok(Self::client(connect)?.cache_disks()?)
    }

    /// One cache disk by id or name.
    pub fn get(connect: &ConnectOptions, id_or_name: &str) -> Result<smol_cloud::types::CacheDisk> {
        Ok(Self::client(connect)?.cache_disk(id_or_name)?)
    }

    /// Delete a cache disk and all its versions; refused while a machine uses it.
    pub fn delete(connect: &ConnectOptions, id_or_name: &str) -> Result<()> {
        Ok(Self::client(connect)?.delete_cache_disk(id_or_name)?)
    }
}

fn storage_client(connect: &ConnectOptions, what: &str) -> Result<smol_cloud::blocking::Client> {
    if connect.target() != Target::Cloud {
        return Err(Error::new(
            ErrorKind::NotSupported,
            format!("{what} are a cloud target feature"),
        ));
    }
    connect.client()
}

/// Filesystems: files that many cloud machines and computers can read and write
/// at the same time. Each sees what the others write a few seconds later, and
/// `smol fs` opens the same files on a computer. Cloud only.
///
/// ```no_run
/// # fn main() -> smolmachines::Result<()> {
/// use smolmachines::{ConnectOptions, Filesystem, FilesystemMount, Machine};
/// let cloud = ConnectOptions::cloud();
/// Filesystem::create(&cloud, "project")?;
/// let m = Machine::builder("dev")
///     .image("rust:1.90")
///     .filesystem(FilesystemMount::new("project", "/work"))
///     .create_with(&cloud)?;
/// # Ok(()) }
/// ```
pub struct Filesystem;

impl Filesystem {
    /// Create an empty filesystem that many can write at once.
    pub fn create(connect: &ConnectOptions, name: &str) -> Result<()> {
        Ok(storage_client(connect, "filesystems")?.create_filesystem_volume(name, true)?)
    }

    /// Create an empty filesystem that one machine or computer writes at a
    /// time. That cannot be changed later.
    pub fn create_single_writer(connect: &ConnectOptions, name: &str) -> Result<()> {
        Ok(storage_client(connect, "filesystems")?.create_filesystem_volume(name, false)?)
    }

    /// Every filesystem in the account.
    pub fn list(connect: &ConnectOptions) -> Result<Vec<smol_cloud::filesystem::FilesystemVolume>> {
        Ok(storage_client(connect, "filesystems")?.filesystem_volumes()?)
    }

    /// Delete a filesystem and its files. Refused while something is writing to
    /// it, unless `force`.
    pub fn delete(connect: &ConnectOptions, name: &str, force: bool) -> Result<()> {
        Ok(storage_client(connect, "filesystems")?.delete_filesystem_volume(name, force)?)
    }
}

/// Volumes: disks that outlive the machine they are attached to, used by one
/// machine at a time. To share files between machines use a [`Filesystem`].
/// Cloud only.
///
/// ```no_run
/// # fn main() -> smolmachines::Result<()> {
/// use smolmachines::{ConnectOptions, Machine, Volume, VolumeMount};
/// let cloud = ConnectOptions::cloud();
/// Volume::create(&cloud, "pgdata", 20)?;
/// let db = Machine::builder("db")
///     .image("postgres:17")
///     .volume(VolumeMount::new("pgdata", "/var/lib/postgresql"))
///     .create_with(&cloud)?;
/// # Ok(()) }
/// ```
pub struct Volume;

impl Volume {
    /// Create an empty volume.
    pub fn create(
        connect: &ConnectOptions,
        name: &str,
        size_gb: u32,
    ) -> Result<smol_cloud::types::MachineVolume> {
        Ok(storage_client(connect, "volumes")?.create_machine_volume(name, size_gb)?)
    }

    /// Every volume in the account.
    pub fn list(connect: &ConnectOptions) -> Result<Vec<smol_cloud::types::MachineVolume>> {
        Ok(storage_client(connect, "volumes")?.machine_volumes()?)
    }

    /// One volume by id.
    pub fn get(connect: &ConnectOptions, id: &str) -> Result<smol_cloud::types::MachineVolume> {
        Ok(storage_client(connect, "volumes")?.machine_volume(id)?)
    }

    /// Delete a volume and its data. Takes the id, not the name, so a name used
    /// again cannot delete the wrong one.
    pub fn delete(connect: &ConnectOptions, id: &str) -> Result<()> {
        Ok(storage_client(connect, "volumes")?.delete_machine_volume(id)?)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn exec_options_needing_a_stream_are_named() {
        assert!(!crate::ExecOptions::new().needs_stream());
        assert!(crate::ExecOptions::new().tty(true).needs_stream());
        assert!(crate::ExecOptions::new().stdin(true).needs_stream());
    }

    use super::*;

    /// A row as `smolvm machine ls --json` prints it.
    fn local_row(name: &str, labels: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "name": name,
            "state": "running",
            "image": "nvcr.io/nvidia/base/ubuntu:24.04",
            "labels": labels,
            "pid": 4242,
            "ephemeral": false,
            "detached": true,
            "branchable": false,
            "forkable": true,
            "cpus": 2,
            "memory_mib": 2048
        })
    }

    #[test]
    fn a_local_row_becomes_a_summary() {
        let summary = MachineSummary::from_local_row(&local_row(
            "os-1",
            serde_json::json!({"openshell.sandbox": "abc", "team": "qa"}),
        ))
        .expect("a row with a name is a machine");
        assert_eq!(summary.name, "os-1");
        assert_eq!(summary.id, "os-1");
        assert_eq!(summary.state, MachineState::Running);
        assert_eq!(
            summary.image.as_deref(),
            Some("nvcr.io/nvidia/base/ubuntu:24.04")
        );
        assert_eq!(
            summary.labels.get("openshell.sandbox").map(String::as_str),
            Some("abc")
        );
        assert_eq!(summary.pid, Some(4242));
        assert!(summary.persistent);
        assert!(summary.detached);
        assert!(
            summary.branchable,
            "the engine's older forkable flag counts"
        );
        assert!(MachineSummary::from_local_row(&serde_json::json!({"state": "running"})).is_none());
    }

    #[test]
    fn a_label_filter_keeps_machines_carrying_every_label() {
        let summary = MachineSummary::from_local_row(&local_row(
            "os-1",
            serde_json::json!({"owner": "openshell", "gateway": "a"}),
        ))
        .unwrap();
        assert!(summary.carries(&[]));
        assert!(summary.carries(&[("owner", "openshell")]));
        assert!(summary.carries(&[("owner", "openshell"), ("gateway", "a")]));
        assert!(!summary.carries(&[("owner", "openshell"), ("gateway", "b")]));
        assert!(!summary.carries(&[("missing", "x")]));
    }

    #[test]
    fn a_state_this_sdk_does_not_know_reads_as_unknown_not_stopped() {
        assert_eq!(MachineState::parse("running"), MachineState::Running);
        assert_eq!(MachineState::parse("started"), MachineState::Started);
        assert_eq!(MachineState::parse("creating"), MachineState::Starting);
        assert_eq!(MachineState::parse("error"), MachineState::Error);
        // Guessing "stopped" for an unrecognised state would read as a verdict
        // the target never gave.
        assert_eq!(MachineState::parse("who knows"), MachineState::Unknown);
    }

    #[test]
    fn a_machine_created_but_never_started_reads_as_stopped() {
        assert_eq!(MachineState::parse("created"), MachineState::Stopped);
    }

    #[test]
    fn every_state_round_trips_through_its_wire_name() {
        for state in [
            MachineState::Stopped,
            MachineState::Started,
            MachineState::Running,
            MachineState::Stopping,
            MachineState::Error,
            MachineState::Deleted,
            MachineState::Unknown,
        ] {
            assert_eq!(MachineState::parse(state.as_str()), state);
        }
    }

    #[test]
    fn a_batch_branch_without_a_width_still_boots_in_waves() {
        assert_eq!(BranchOptions::new().parallel, 0);
        assert_eq!(BranchOptions::new().parallel(4).parallel, 4);
        let ports = BranchOptions::new().port(Port::new(9000, 80)).ports;
        assert_eq!((ports[0].host, ports[0].guest), (9000, 80));
    }

    #[test]
    fn a_handle_never_owns_the_machine_it_names() {
        // Attaching only needs the CLI to exist; skip where it does not.
        let Ok(machine) = Machine::attach("detached") else {
            return;
        };
        assert_eq!(machine.name(), "detached");
        assert_eq!(machine.target(), Target::Local);
        assert_eq!(machine.clone().name(), "detached");
    }

    #[test]
    fn a_checkpoint_reports_its_size_whichever_kind_it_is() {
        let local = Checkpoint::Local(CheckpointResult {
            size_bytes: 10,
            reused_bytes: 4,
            source_pause: std::time::Duration::from_millis(80),
            elapsed: std::time::Duration::from_secs(2),
        });
        assert_eq!(local.size_bytes(), 10);
        assert!(local.local().is_some());
        assert!(local.cloud().is_none());
    }
}
