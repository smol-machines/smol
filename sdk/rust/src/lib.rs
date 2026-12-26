//! Embed smol machines microVMs directly in a Rust process.
//!
//! This is the Rust face of the same embedded engine the Node and Python SDKs
//! wrap. There is no daemon and no socket: the VM is a child of your process,
//! and every call here is a direct call into the engine.
//!
//! # A machine, start to finish
//!
//! ```no_run
//! use smolmachines::{Machine, Port};
//!
//! # fn main() -> smolmachines::Result<()> {
//! let machine = Machine::builder("hello")
//!     .image("alpine:latest")
//!     .cpus(2)
//!     .memory_mib(1024)
//!     .network(true)
//!     .port(Port::new(8080, 80))
//!     .create()?;
//!
//! machine.start()?;
//! let result = machine.exec(["uname", "-a"])?;
//! println!("{}", result.stdout_utf8());
//! machine.delete()?;
//! # Ok(())
//! # }
//! ```
//!
//! # Branching
//!
//! A machine started with [`Machine::start_branchable`] can be branched.
//! Branches share the source's guest RAM and disks copy-on-write, so a branch
//! costs a fraction of a boot and starts from the exact state the source was
//! in.
//!
//! ```no_run
//! use smolmachines::{BranchOptions, Machine};
//!
//! # fn main() -> smolmachines::Result<()> {
//! let source = Machine::builder("source")
//!     .image("alpine:latest")
//!     .branchable(true)
//!     .create()?;
//! source.start_branchable()?;
//!
//! let names: Vec<String> = (0..16).map(|i| format!("worker-{i}")).collect();
//! let workers = source.branch_batch(names, BranchOptions::new().parallel(8))?;
//! for worker in &workers {
//!     worker.exec(["true"])?;
//! }
//! # Ok(())
//! # }
//! ```
//!
//! # Local or cloud
//!
//! The same [`Machine`] drives both. [`ConnectOptions`] chooses which, and the
//! default is local: only an explicit API key or `SMOL_CLOUD_TOKEN` selects the
//! cloud, so a `smol auth login` session on disk never silently redirects a
//! program that meant to run locally.
//!
//! ```no_run
//! use smolmachines::{ConnectOptions, Machine};
//!
//! # fn main() -> smolmachines::Result<()> {
//! let machine = Machine::builder("remote")
//!     .image("alpine:latest")
//!     .auto_stop_seconds(300)
//!     .create_with(&ConnectOptions::cloud())?;
//!
//! // Creating on the cloud also starts it and waits for readiness.
//! println!("{}", machine.exec(["uname", "-a"])?.stdout_utf8());
//! println!("this machine has cost {} µ$", machine.usage()?.cost.total_micros);
//! machine.delete()?;
//! # Ok(())
//! # }
//! ```
//!
//! The two targets are not one machine at a different address, and the SDK does
//! not pretend otherwise. A local machine can bind host directories and pull
//! images into its own store; a cloud machine cannot. A cloud machine reports
//! usage and cost and can be shared over public ingress; a local one has
//! neither. Asking for the wrong one returns [`ErrorKind::NotSupported`] naming
//! the target it needs, instead of failing obscurely later.
//!
//! # Blocking
//!
//! Machine operations block. The engine is synchronous, so an async caller
//! should run them on a blocking pool, the way [`tokio::task::spawn_blocking`]
//! does. That is exactly what the Node and Python SDKs do internally; in Rust
//! the choice is left to you rather than made for you. For gateways that already
//! own an async runtime, [`TunnelTarget::connect`] opens a local/cloud byte
//! stream on that runtime without a listener or an additional runtime thread.
//!
//! [`tokio::task::spawn_blocking`]: https://docs.rs/tokio/latest/tokio/task/fn.spawn_blocking.html
//!
//! # What you need on the host
//!
//! The engine needs a hypervisor: KVM on Linux, the Hypervisor framework on
//! macOS. It also needs a boot helper, and that one is worth knowing about: to
//! boot a VM the engine re-executes a binary that knows how to be a VM. In a
//! CLI that binary is the CLI itself. In an embedded process it is your
//! program, which does not, so the boot fails.
//!
//! Point the engine at a real helper once, before the first machine:
//!
//! ```no_run
//! use smolmachines::{configure_runtime_assets, RuntimeAssets};
//!
//! # fn main() -> smolmachines::Result<()> {
//! // Borrow an installed smolvm of this SDK's version, if one is on PATH.
//! if let Some(assets) = RuntimeAssets::from_path_lookup() {
//!     configure_runtime_assets(assets)?;
//! }
//! # Ok(())
//! # }
//! ```
//!
//! A program shipping its own engine names the paths itself instead. See
//! [`RuntimeAssets`].

#![warn(missing_docs)]

mod assets;
mod availability;
pub mod bootstrap;
mod config;
mod connect;
mod error;
mod exec;
/// Managed Kubernetes clusters backed by persistent Smol machines.
pub mod kubernetes;
mod machine;
mod transport;
mod tunnel;
#[cfg(windows)]
mod windows_host;

pub use assets::{configure_runtime_assets, RuntimeAssets};
pub use availability::local_availability;
pub use config::{
    Credential, DiskDurability, EgressInterceptor, FilesystemMount, MachineBuilder, MachineConfig,
    Mount, NetworkBackend, NetworkPolicy, Port, Resources, VolumeMount,
};
pub use connect::{ConnectOptions, Target};
pub use error::{Error, ErrorKind, Result};
pub use exec::{ExecEvent, ExecOptions, ExecResult, ExecStream, KillHandle};
pub use machine::{
    list_cloud_machines, BranchOptions, CacheDisk, Checkpoint, CheckpointOptions, CheckpointResult,
    CloudCheckpoint, CostBreakdown, Filesystem, ImageInfo, Machine, MachineResources, MachineState,
    MachineSummary, PackOptions, PortEndpoint, Resize, ShareLink, SshConnection, UsageReport,
    UsageTotals, Volume,
};
pub use smol_cloud::filesystem::FilesystemVolume as FilesystemInfo;
pub use smol_cloud::types::{
    CacheDisk as CacheDiskInfo, CacheDiskVersion, MachineCacheDisk as CacheDiskRef, MachineMetrics,
    MachineVolume as VolumeInfo, PublishedCacheDisk,
};
pub use transport::ReadyOptions;
pub use tunnel::{Tunnel, TunnelStream, TunnelTarget};

/// The engine binary this SDK drives for local machines: the one `SMOLVM`
/// names, else the engine inside an installed `smol` CLI of this crate's
/// version, else a compatible `smolvm` install, else the release this crate
/// was built against, fetched into the cache if needed.
///
/// The result takes the `smolvm` binary's arguments (`machine exec …`),
/// whichever of those it is: for an installed `smol` it is a small script in
/// the SDK's cache that runs `smol _engine …`. For programs that embed the
/// engine's interactive exec in their own terminal, such as an editor
/// spawning `smolvm machine exec -t …` in a pty while this SDK manages the
/// machine's lifecycle.
pub fn engine_cli() -> Result<std::path::PathBuf> {
    transport::local::resolve_cli()
}

/// A native command for the local engine, including any bundled CLI prefix.
/// Add engine arguments before spawning; no shell wrapper is required.
pub fn engine_command() -> Result<std::process::Command> {
    Ok(transport::local::resolve_engine()?.command())
}

/// Fix the CLI used by this process before creating local machine handles.
/// This overrides environment and PATH discovery, checks engine compatibility,
/// and refuses to switch to another CLI once set. Existing handles are unchanged.
pub fn set_local_cli(path: impl AsRef<std::path::Path>) -> Result<()> {
    transport::local::set_local_cli(path.as_ref())
}

/// The shared control-plane crate, re-exported so a caller can reach the raw
/// API without taking a second dependency on it.
pub use smol_cloud;

/// The SDK version, which tracks the engine it embeds.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
