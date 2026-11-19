//! smol file up — start a machine from a Smolfile.

use clap::Args;
use smolvm::agent::{AgentManager, LaunchFeatures, RunConfig, VmResources};
use smolvm::config::{RecordState, SmolvmConfig, VmRecord};
use smolvm::data::network::PortMapping;
use smolvm::data::resources::default_microvm_memory_mib;
use smolvm::data::storage::HostMount;
use smolvm::smolfile::{self, Smolfile};
use std::path::PathBuf;

fn resolve_fork_config(
    fork: smolvm::smolfile::ForkConfig,
    cuda: bool,
) -> anyhow::Result<(bool, Option<u32>, Option<u64>)> {
    if fork.pool_size == Some(0) {
        anyhow::bail!("Smolfile [branch] pool_size must be greater than zero");
    }
    if fork.cuda_vram_limit_mib == Some(0) {
        anyhow::bail!("Smolfile [branch] cuda_vram_limit_mib must be greater than zero");
    }
    if fork.pool_size.is_some() && !cuda {
        anyhow::bail!("Smolfile [branch] pool_size requires cuda = true or auto_graph = true");
    }
    if fork.cuda_vram_limit_mib.is_some() && fork.pool_size.is_none() {
        anyhow::bail!("Smolfile [branch] cuda_vram_limit_mib requires pool_size");
    }
    Ok((
        fork.enabled.unwrap_or(false) || fork.pool_size.is_some(),
        fork.pool_size,
        fork.cuda_vram_limit_mib,
    ))
}

#[derive(Args, Debug)]
pub struct UpCmd {
    /// Run in background
    #[arg(short = 'd', long)]
    pub detach: bool,

    /// Smolfile path (default: ./Smolfile)
    #[arg(short = 's', long, value_name = "PATH")]
    pub smolfile: Option<PathBuf>,

    /// Let the Smolfile share a host directory outside its own project
    /// directory (repeatable). Without it, such a volume is refused.
    #[arg(long = "allow-mount", value_name = "PATH")]
    pub allow_mount: Vec<PathBuf>,

    /// Approve the Smolfile's host mounts without asking
    #[arg(short = 'y', long)]
    pub yes: bool,
}

impl UpCmd {
    pub fn run(self) -> anyhow::Result<()> {
        let smolfile_path = self.smolfile.unwrap_or_else(|| PathBuf::from("Smolfile"));

        if !smolfile_path.exists() {
            anyhow::bail!(
                "Smolfile not found at '{}'. Run 'smol file init' to create one.",
                smolfile_path.display()
            );
        }

        let sf: Smolfile = smolfile::load(&smolfile_path)?;

        // Derive machine name from directory name
        let name = super::common::name_from_cwd()?;

        let mut config = SmolvmConfig::load()?;

        // Check if already running
        if let Some(record) = config.get_vm(&name) {
            if record.actual_state() == RecordState::Running {
                println!("Machine '{}' already running", name);
                return Ok(());
            }
        }

        // Resolve [dev] fields, falling back to top-level
        let dev = sf.dev.unwrap_or_default();

        // Ports: [dev].ports > top-level ports
        let port_strs = if !dev.ports.is_empty() {
            &dev.ports
        } else {
            &sf.ports
        };
        let mounts_strs = if !dev.volumes.is_empty() {
            &dev.volumes
        } else {
            &sf.volumes
        };
        let init_cmds = if !dev.init.is_empty() {
            &dev.init
        } else {
            &sf.init
        };

        // Remote volumes are mounted inside the guest by the agent, so peel
        // them off before the host-directory parse, which would reject an
        // `s3://` source as a missing directory.
        let (host_volume_specs, remote_volumes) = smolvm::remote_volume::split_specs(mounts_strs)?;
        // The Smolfile ships with the code the machine contains, so its host
        // mounts are vetted and approved before anything is shared.
        let project_dir = match smolfile_path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
            _ => PathBuf::from("."),
        };
        super::common::refuse_named_volumes(&host_volume_specs, "up")?;
        let vetted =
            super::smolfile_mounts::vet(&host_volume_specs, &project_dir, &self.allow_mount)?;
        super::smolfile_mounts::confirm(&smolfile_path, &vetted, self.yes)?;
        let mounts = HostMount::parse(
            &vetted
                .iter()
                .map(super::smolfile_mounts::VettedMount::spec)
                .collect::<Vec<_>>(),
        )?;
        let ports: Vec<PortMapping> = port_strs
            .iter()
            .map(|s| PortMapping::parse(s).map_err(|e| anyhow::anyhow!("{}", e)))
            .collect::<Result<Vec<_>, _>>()?;

        let cpus = sf.cpus.unwrap_or(4);
        let mem = sf.memory.unwrap_or_else(default_microvm_memory_mib);
        let net = sf.net.unwrap_or(false) || !ports.is_empty();
        let gpu = sf.gpu.unwrap_or(false);
        let gpu_vram_mib = sf.gpu_vram;
        let auto_graph = sf.auto_graph.unwrap_or(false);
        let cuda = sf.cuda.unwrap_or(false) || auto_graph;
        let (forkable, cuda_fork_pool_size, cuda_vram_limit_mib) =
            resolve_fork_config(sf.fork.unwrap_or_default(), cuda)?;

        // Resolve [network] section for egress policy
        let network_config = sf.network.unwrap_or_default();
        let mut allowed_cidrs: Vec<String> = Vec::new();
        for host in &network_config.allow_hosts {
            let cidrs =
                smolfile::resolve_host_to_cidrs(host).map_err(|e| anyhow::anyhow!("{}", e))?;
            allowed_cidrs.extend(cidrs);
        }
        for cidr in &network_config.allow_cidrs {
            let parsed = smolfile::parse_cidr(cidr).map_err(|e| anyhow::anyhow!("{}", e))?;
            allowed_cidrs.push(parsed);
        }
        let net = net || !allowed_cidrs.is_empty();
        let dns_filter_hosts: Option<Vec<String>> = if network_config.allow_hosts.is_empty() {
            None
        } else {
            Some(network_config.allow_hosts)
        };

        let disk_durability = match sf.disk_durability.as_deref() {
            None | Some("full") => smolvm::data::resources::DiskDurability::Full,
            Some("deferred") => smolvm::data::resources::DiskDurability::Deferred,
            Some(other) => {
                anyhow::bail!(
                    "Smolfile disk_durability must be \"full\" or \"deferred\", not {other:?}"
                )
            }
        };
        let resources = VmResources {
            cpus,
            memory_mib: mem,
            network: net,
            disk_durability,
            storage_gib: sf.storage,
            overlay_gib: sf.overlay,
            allowed_cidrs: if allowed_cidrs.is_empty() {
                None
            } else {
                Some(allowed_cidrs)
            },
            gpu,
            gpu_vram_mib,
            rosetta: sf.rosetta.unwrap_or(false),
            cuda,
            ..Default::default()
        };

        // Resolve [auth] for SSH agent
        let ssh_agent = sf.auth.as_ref().and_then(|a| a.ssh_agent).unwrap_or(false);
        let ssh_agent_socket = if ssh_agent {
            match std::env::var("SSH_AUTH_SOCK") {
                Ok(path) => Some(std::path::PathBuf::from(path)),
                Err(_) => {
                    anyhow::bail!("SSH_AUTH_SOCK not set. Start an SSH agent with: eval $(ssh-agent) && ssh-add");
                }
            }
        } else {
            None
        };

        // Merge env: top-level + [dev]
        let mut all_env = sf.env.clone();
        all_env.extend(dev.env.clone());
        if auto_graph {
            smolvm::util::enable_cuda_auto_graph_env_specs(&mut all_env);
        }
        let env = smolvm::util::parse_env_list(&all_env);

        // Workdir: [dev].workdir > top-level workdir
        let workdir = dev.workdir.or(sf.workdir);
        // User: same precedence, so a checked-in Smolfile can run the workload
        // as the account that owns a mounted host directory.
        let user = dev.user.or(sf.user);

        // Create or update record
        let (ports_tuples, udp_ports) = PortMapping::split_tuples(&ports);
        let (mounts_tuples, staged_mounts) = HostMount::split_storage_tuples(&mounts);
        // Virtiofs binding form (tag, guest_target, read_only) for running init
        // inside the image container — computed before `mounts` is consumed by
        // `ensure_running_with_full_config` below.
        let mount_bindings: Vec<(String, String, bool)> = mounts
            .iter()
            .enumerate()
            .map(|(i, m)| {
                (
                    m.runtime_mount_tag(i),
                    m.target.to_string_lossy().into_owned(),
                    m.read_only,
                )
            })
            .collect();

        if config.get_vm(&name).is_none() {
            let mut record =
                VmRecord::new(name.clone(), cpus, mem, mounts_tuples, ports_tuples, net);
            record.staged_mounts = staged_mounts;
            record.udp_ports = udp_ports;
            record.image = sf.image.clone();
            record.env = env.clone();
            record.workdir = workdir.clone();
            record.user = user.clone();
            record.init = init_cmds.clone();
            record.entrypoint = sf.entrypoint.clone();
            record.cmd = sf.cmd.clone();
            record.storage_gb = sf.storage;
            record.overlay_gb = sf.overlay;
            record.disk_durability = disk_durability;
            record.ssh_agent = ssh_agent;
            record.dns_filter_hosts = dns_filter_hosts.clone();
            // The engine mounts these itself on every start, so persisting them
            // is all that is needed for the volume to come back after a stop.
            record.remote_volumes = remote_volumes.clone();
            record.validate_remote_volumes()?;
            // Persist the Smolfile's [secrets] so they are resolved and injected
            // into the machine's execs (matching the engine's Smolfile path).
            // Without this the declared secrets are parsed then silently dropped,
            // and the workload runs without the credentials it asked for.
            record.secret_refs = sf.secrets.clone();

            // Runtime toggles from the Smolfile that would otherwise be silently
            // dropped: Rosetta x86 emulation, CUDA, and exposing the Docker socket
            // all have record fields the engine's own Smolfile path wires — mirror
            // it here so `file up` honors them.
            record.rosetta = sf.rosetta;
            record.cuda = cuda;
            record.forkable = forkable;
            record.cuda_fork_pool_size = cuda_fork_pool_size;
            record.cuda_vram_limit_mib = cuda_vram_limit_mib;
            record.docker_socket = sf.docker_socket.unwrap_or(false);

            // Wire [restart] policy into record.
            if let Some(ref r) = sf.restart {
                if let Some(ref policy) = r.policy {
                    record.restart.policy = policy
                        .parse()
                        .map_err(|e| anyhow::anyhow!("Smolfile [restart] policy: {e}"))?;
                }
                if let Some(mr) = r.max_retries {
                    record.restart.max_retries = mr;
                }
                if let Some(secs) = r
                    .max_backoff
                    .as_deref()
                    .and_then(smolfile::parse_duration_secs)
                {
                    record.restart.max_backoff_secs = secs;
                }
            }

            // Wire [health] into record
            if let Some(ref h) = sf.health {
                if !h.exec.is_empty() {
                    record.health_cmd = Some(h.exec.clone());
                }
                record.health_interval_secs = h
                    .interval
                    .as_ref()
                    .and_then(|s| smolfile::parse_duration_secs(s));
                record.health_timeout_secs = h
                    .timeout
                    .as_ref()
                    .and_then(|s| smolfile::parse_duration_secs(s));
                record.health_retries = h.retries;
                record.health_startup_grace_secs = h
                    .startup_grace
                    .as_ref()
                    .and_then(|s| smolfile::parse_duration_secs(s));
            }

            config.insert_vm(name.clone(), record)?;
        }

        // Start the VM
        let manager = AgentManager::for_vm_with_sizes(&name, sf.storage, sf.overlay)?;

        println!("Starting machine '{}' from Smolfile...", name);

        let features = LaunchFeatures {
            ssh_agent_socket,
            dns_filter_hosts,
            cuda,
            forkable,
            cuda_fork_pool_size,
            cuda_vram_limit_mib,
            expose_docker: sf.docker_socket.unwrap_or(false),
            ..Default::default()
        };

        manager.ensure_running_with_full_config(mounts, ports, resources, features)?;

        let pid = manager.child_pid();

        // Pull the image BEFORE running init: init for an image machine must run
        // inside the image's container (see below), so the layers have to be in
        // place first. (Previously init ran before the pull and in the bare agent
        // rootfs, so `apk add`/`pip install` etc. either had no image or landed in
        // a filesystem `machine exec` never sees.)
        if let Some(ref image) = sf.image {
            let mut client = smolvm::AgentClient::connect_with_retry(manager.vsock_socket())?;
            print!("Pulling {}...", image);
            let _ = std::io::Write::flush(&mut std::io::stdout());
            client.pull_with_registry_config(image)?;
            println!(" done.");
        }

        // Run init commands. For an image machine, run them INSIDE the image's
        // persistent overlay (keyed by the machine name) — the same container a
        // later `machine exec` joins — so package installs and file writes made by
        // init are visible to exec. Without an image, fall back to the bare agent.
        if !init_cmds.is_empty() {
            println!("Running {} init command(s)...", init_cmds.len());
            let mut client = smolvm::AgentClient::connect_with_retry(manager.vsock_socket())?;
            for (i, cmd) in init_cmds.iter().enumerate() {
                let argv = vec!["sh".into(), "-c".into(), cmd.clone()];
                let (exit_code, _stdout, stderr) = if let Some(ref image) = sf.image {
                    let config = RunConfig::new(image, argv)
                        .with_env(env.clone())
                        .with_workdir(workdir.clone())
                        .with_user(user.clone())
                        .with_mounts(mount_bindings.clone())
                        .with_s3_volumes(smolvm::remote_volume::to_s3_volumes(
                            &remote_volumes,
                            &env,
                        ))
                        .with_persistent_overlay(Some(name.clone()));
                    client.run_non_interactive(config)?
                } else {
                    client.vm_exec(argv, env.clone(), workdir.clone(), None, None)?
                };
                if exit_code != 0 {
                    if let Err(e) = manager.stop() {
                        eprintln!("Warning: failed to stop machine after init failure: {}", e);
                    }
                    anyhow::bail!(
                        "init[{}] failed (exit {}): {}",
                        i,
                        exit_code,
                        String::from_utf8_lossy(&stderr).trim()
                    );
                }
            }
        }

        // Image machines are services, not just image caches: launch the image
        // workload before `file up` reports success so published ports become
        // useful and a later fork inherits the live process.
        if sf.image.is_some() {
            let record = smolvm::db::SmolvmDb::open()?
                .get_vm(&name)?
                .ok_or_else(|| anyhow::anyhow!("machine record disappeared during start"))?;
            let mut client = smolvm::AgentClient::connect_with_retry(manager.vsock_socket())?;
            if let Err(error) =
                smolvm::workload::launch_image_workload(&mut client, &name, &record, env.clone())
            {
                let _ = manager.stop();
                return Err(error.into());
            }
        }

        // Update DB state. Mark init as completed so a later start doesn't re-run
        // it (init effects now persist in the overlay).
        let pid_start_time = pid.and_then(smolvm::process::process_start_time);
        if let Ok(db) = smolvm::db::SmolvmDb::open() {
            if let Err(e) = db.update_vm(&name, |r| {
                r.state = RecordState::Running;
                r.pid = pid;
                r.pid_start_time = pid_start_time;
                if !init_cmds.is_empty() {
                    r.init_completed = true;
                }
            }) {
                eprintln!("Warning: failed to persist VM state: {}", e);
            }
        }

        println!("Machine '{}' running (PID: {})", name, pid.unwrap_or(0));

        manager.detach();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_size_implies_forkable_launch() {
        let fork = smolvm::smolfile::ForkConfig {
            enabled: None,
            pool_size: Some(8),
            cuda_vram_limit_mib: Some(6144),
        };
        assert_eq!(
            resolve_fork_config(fork, true).unwrap(),
            (true, Some(8), Some(6144))
        );
    }

    #[test]
    fn cuda_pool_validation_matches_the_engine() {
        let fork = smolvm::smolfile::ForkConfig {
            enabled: None,
            pool_size: Some(8),
            cuda_vram_limit_mib: None,
        };
        assert!(resolve_fork_config(fork, false)
            .unwrap_err()
            .to_string()
            .contains("requires cuda"));
    }
}
