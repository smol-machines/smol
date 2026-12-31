//! smol — ship and run software with isolation by default.

use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

mod commands;

/// `smol --version` names the bundled engine too: the CLI and engine versions
/// can differ, and the engine's is the one that matters when debugging.
fn version_line() -> &'static str {
    static LINE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    LINE.get_or_init(|| {
        format!(
            "{} (engine smolvm {})",
            env!("CARGO_PKG_VERSION"),
            smolvm::VERSION
        )
    })
}

#[derive(Parser)]
// The release wrapper runs this binary as `smol-bin`; name usage lines after
// the command users type.
#[command(name = "smol", bin_name = "smol")]
#[command(about = "Ship and run software with isolation by default")]
#[command(version = version_line())]
struct Cli {
    /// Increase log verbosity (repeatable): -v info, -vv debug, -vvv trace.
    /// Logs go to stderr. Overridden by SMOL_LOG / RUST_LOG when either is set.
    ///
    /// Note: the short `-v` is intentionally omitted at the top level because
    /// `run` and `create` already use `-v` for `--volume`; use `--verbose`.
    #[arg(long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run a command in an ephemeral VM (cleaned up after exit)
    Run(commands::run::RunCmd),

    /// Scaffold a new project: app code, Smolfile, and a README (templates: flask, node)
    New(commands::new::NewCmd),

    /// Manage machines: create, start, stop, rm, ls, status, exec, shell, logs, cp, fork
    Machine(commands::machine::MachineCmd),

    /// Manage persistent development Kubernetes clusters
    Kubernetes(commands::kubernetes::KubernetesCmd),

    /// Work with a Smolfile: init, up, down
    File(commands::file::FileCmd),

    /// Build + publish portable .smolmachine artifacts (create, push, pull, inspect)
    #[command(subcommand)]
    Pack(commands::pack::PackCmd),

    /// Work with registries: ls, catalog, tags, login, logout
    Registry(commands::registry::RegistryCmd),

    /// Registry + cloud authentication (login, logout)
    Auth(commands::auth::AuthCmd),

    /// Manage machines on smol cloud (deploy, ls, rm, scale, shell)
    Cloud(commands::cloud::CloudCmd),

    /// Publish and run managed agents on Smol Cloud
    // Out of the command list while managed agents are tested.
    #[command(hide = true)]
    Agent(commands::agent::AgentCmd),

    /// Mount and manage Smol Cloud filesystems
    #[command(visible_alias = "filesystem")]
    Fs(commands::fs::FsCmd),

    /// Manage persistent volumes for Smol Cloud machines
    Volume(commands::volume::VolumeCmd),

    /// Store credentials that cloud machines and agents use without seeing them
    Credential(commands::credential::CredentialCmd),

    /// Manage CLI configuration
    Config(commands::config::ConfigCmd),

    /// Manage framework-aware fused rollout executors and policy versions
    Rollout(commands::rollout::RolloutCmd),

    /// Internal: boot a VM subprocess (not for direct use)
    #[command(name = "_boot-vm", hide = true)]
    BootVm {
        /// Path to boot config JSON file
        config: std::path::PathBuf,
    },

    /// Internal: boot a VM with its engine-issued ownership ticket.
    #[command(name = "_boot-vm-owned", hide = true)]
    BootVmOwned {
        config: std::path::PathBuf,
        token: String,
    },

    /// Internal: the shared CUDA daemon (not for direct use). The engine
    /// spawns `current_exe() _cuda-daemon <socket>` on first CUDA use, and
    /// current_exe is THIS binary — without this arm, CUDA machines silently
    /// fall back to per-VM in-process serving, which breaks fork clones (their
    /// warm GPU state lives in the shared daemon, not the golden's VMM).
    #[cfg(legacy_cuda_daemon)]
    #[command(name = "_cuda-daemon", hide = true)]
    CudaDaemon {
        /// Unix socket path to listen on
        socket: std::path::PathBuf,
    },

    /// Internal: serve one isolating fork-clone connection in this dedicated
    /// worker process (own CUDA context/UVA). Spawned by the daemon.
    #[cfg(legacy_cuda_daemon)]
    #[command(name = "_cuda-clone-worker", hide = true)]
    CudaCloneWorker {
        /// Inherited connection file descriptor
        fd: i32,
    },
}

/// `smol _engine …`: the bundled engine's own command line, exactly as the
/// `smolvm` binary of the same release runs it. The Rust SDK drives this when
/// `smol` is installed, so a machine the CLI started and a branch the SDK asks
/// for come from one engine install instead of two binaries of the same
/// version. Parsed on its own, ahead of [`Cli`], because the engine's commands
/// carry their own `--verbose` and the global one here would clash with it.
/// `smol _engine --version` prints the engine's version.
#[derive(Parser)]
#[command(name = "smol _engine", bin_name = "smol _engine", version = smolvm::VERSION)]
#[command(about = "The bundled smolvm engine's command line (internal; used by the Rust SDK)")]
struct EngineCli {
    #[command(subcommand)]
    command: EngineCommand,
}

/// The engine's top-level commands, reused from the engine crate so the
/// surface here is the engine's own and never a copy that drifts.
#[derive(Subcommand)]
enum EngineCommand {
    /// Manage machines (create, start, stop, exec)
    #[command(subcommand, visible_alias = "vm")]
    Machine(Box<smolvm::cli::machine::MachineCmd>),

    /// Package and run self-contained VM executables
    #[command(subcommand)]
    Pack(Box<smolvm::cli::pack::PackCmd>),

    /// Manage engine configuration (registries, defaults)
    #[command(subcommand)]
    Config(smolvm::cli::config::ConfigCmd),
}

impl EngineCommand {
    fn run(self) -> smolvm::Result<()> {
        match self {
            Self::Machine(cmd) => (*cmd).run(),
            Self::Pack(cmd) => (*cmd).run(),
            Self::Config(cmd) => cmd.run(),
        }
    }
}

/// Build the tracing `EnvFilter` for the CLI.
///
/// Precedence: an explicit `SMOL_LOG` (preferred) or `RUST_LOG` env var always
/// wins; only when neither is set do we derive a filter from the `-v` count.
///
/// The verbosity ladder targets the app crates so output stays useful instead
/// of drowning in dependency trace:
/// - 0 (no -v): `warn` (unchanged default)
/// - 1 (-v):    `smol=info,smolvm=info` (warn for everything else)
/// - 2 (-vv):   `smol=debug,smolvm=debug`
/// - 3+ (-vvv): `smol=trace,smolvm=trace`
fn verbosity_filter(verbose: u8) -> EnvFilter {
    if let Ok(s) = std::env::var("SMOL_LOG") {
        return EnvFilter::new(s);
    }
    if std::env::var("RUST_LOG").is_ok() {
        return EnvFilter::from_default_env();
    }
    let directive = match verbose {
        0 => "warn",
        1 => "warn,smol=info,smolvm=info",
        2 => "warn,smol=debug,smolvm=debug",
        _ => "warn,smol=trace,smolvm=trace",
    };
    EnvFilter::new(directive)
}

/// Initialize the tracing subscriber. Logs are written to stderr so stdout
/// stays clean for piped command output.
fn init_logging(verbose: u8) {
    tracing_subscriber::fmt()
        .with_env_filter(verbosity_filter(verbose))
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();
}

fn main() {
    smolvm::cli::broken_pipe::install();
    smolvm::cli::broken_pipe::run(run_cli);
}

fn run_cli() {
    if let Err(error) = smolvm::engine_cli::register(&["_engine"]) {
        eprintln!("Engine startup failed: {error}");
        std::process::exit(2);
    }
    // Generated SSH clients may run outside the shell which selected the data
    // root. Restore that non-secret context before resolving any paths.
    if let Err(error) =
        smolvm::ssh::apply_proxy_context(&std::env::args_os().skip(1).collect::<Vec<_>>())
    {
        eprintln!("SSH startup failed: {error:#}");
        std::process::exit(2);
    }
    // tokio-tungstenite (interactive cloud exec/shell) builds its rustls config
    // from the process-default CryptoProvider; with both ring and aws-lc-rs in
    // the tree, rustls 0.23 can't auto-pick one, so install ring explicitly.
    let _ = rustls::crypto::ring::default_provider().install_default();
    #[cfg(feature = "linked-volumes")]
    smol_cloud::filesystem::register_runtime(mighty::client::run);

    // Honor SMOLVM_DATA_DIR before anything computes a path, as the engine
    // binary does, so a scratch data root keeps this run off the real one.
    // Still single-threaded here, so moving HOME is safe.
    smolvm::process::apply_system_data_root(/* allow_auto */ false);

    // Fast-path: handle the internal _boot-vm subcommand before clap parsing
    // so that the subprocess spawned by start_via_subprocess() can boot the VM.
    // std::env::current_exe() resolves to this binary (smol), so smol must
    // handle _boot-vm or all VM launches fail immediately. This path never
    // sees the parsed `--verbose` flag, so it uses an env-only filter.
    {
        let args: Vec<String> = std::env::args().collect();
        if args.get(1).map(|s| s.as_str()) == Some("_boot-vm") {
            init_logging(0);
            if let Some(config_path) = args.get(2) {
                let result = boot_vm(std::path::PathBuf::from(config_path));
                if let Err(e) = result {
                    eprintln!("Error: {}", e);
                    std::process::exit(1);
                }
                std::process::exit(0);
            } else {
                eprintln!("Error: _boot-vm requires a config path argument");
                std::process::exit(1);
            }
        }
    }

    // `_engine`: the engine's own command line, parsed by its own parser (see
    // `EngineCli`). Logging is env-only here, as on the engine binary.
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("_engine")) {
        let engine = EngineCli::parse_from(
            std::iter::once(std::ffi::OsString::from("smol _engine"))
                .chain(std::env::args_os().skip(2)),
        );
        init_logging(0);
        if let Err(e) = engine.command.run() {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
        return;
    }

    let cli = Cli::parse();

    // Initialize logging from the parsed verbosity count (env vars override).
    init_logging(cli.verbose);

    let result = match cli.command {
        Commands::Run(cmd) => cmd.run(),
        Commands::New(cmd) => cmd.run(),
        Commands::Machine(cmd) => cmd.run(),
        Commands::Kubernetes(cmd) => cmd.run(),
        Commands::File(cmd) => cmd.run(),
        Commands::Pack(cmd) => cmd.run(),
        Commands::Registry(cmd) => cmd.run(),
        Commands::Auth(cmd) => cmd.run(),
        Commands::Cloud(cmd) => cmd.run(),
        Commands::Agent(cmd) => cmd.run(),
        Commands::Fs(cmd) => cmd.run(),
        Commands::Volume(cmd) => cmd.run(),
        Commands::Credential(cmd) => cmd.run(),
        Commands::Config(cmd) => cmd.run(),
        Commands::Rollout(cmd) => cmd.run(),
        Commands::BootVmOwned { config, token } => {
            smolvm::internal_boot::run_owned(config, token).map_err(anyhow::Error::from)
        }
        Commands::BootVm { config } => boot_vm(config).map_err(|e| anyhow::anyhow!("{}", e)),
        #[cfg(all(legacy_cuda_daemon, unix))]
        Commands::CudaDaemon { socket } => {
            smolvm::cuda_daemon::run(&socket).map_err(|e| anyhow::anyhow!("cuda daemon: {e}"))
        }
        #[cfg(all(legacy_cuda_daemon, not(unix)))]
        Commands::CudaDaemon { .. } => Err(anyhow::anyhow!("the shared CUDA daemon is unix-only")),
        #[cfg(all(legacy_cuda_daemon, unix))]
        Commands::CudaCloneWorker { fd } => smolvm::cuda_daemon::run_clone_worker(fd)
            .map_err(|e| anyhow::anyhow!("cuda clone worker: {e}")),
        #[cfg(all(legacy_cuda_daemon, not(unix)))]
        Commands::CudaCloneWorker { .. } => {
            Err(anyhow::anyhow!("the CUDA clone worker is unix-only"))
        }
    };

    if let Err(e) = result {
        eprintln!("Error: {}", e);
        std::process::exit(1);
    }
}

/// Boot the VM described by `config_path` in this (subprocess) context.
///
/// Delegates to the engine's own boot path so `smol` never re-implements disk
/// opening, DNS filtering, CUDA host setup or the launch configuration — every
/// launch-time feature the engine adds is available here without a matching
/// change in this crate.
fn boot_vm(config_path: std::path::PathBuf) -> smolvm::Result<()> {
    smolvm::internal_boot::run(config_path)
}
