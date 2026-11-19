//! smol run — ephemeral VM execution.

use clap::Args;
use smolvm::agent::{AgentClient, AgentManager, LaunchFeatures, RunConfig, VmResources};
use smolvm::data::network::PortMapping;
use smolvm::data::resources::default_microvm_memory_mib;
use smolvm::data::storage::HostMount;
use smolvm::DEFAULT_SHELL_CMD;

#[derive(Args, Debug)]
pub struct RunCmd {
    /// Container image. Can also be given first, before `--`:
    /// `smol run python:3.12 -- python -V`.
    #[arg(short = 'I', long, value_name = "IMAGE")]
    pub image: Option<String>,

    /// `[IMAGE] -- COMMAND`: the command to execute, after `--`, optionally
    /// preceded by the image.
    #[arg(trailing_var_arg = true, value_name = "COMMAND")]
    pub command: Vec<String>,

    /// Keep stdin open for interactive input
    #[arg(short = 'i', long)]
    pub interactive: bool,

    /// Allocate a pseudo-TTY
    #[arg(short = 't', long)]
    pub tty: bool,

    /// Set environment variable (KEY=VALUE)
    #[arg(short = 'e', long = "env", value_name = "KEY=VALUE")]
    pub env: Vec<String>,

    /// Set working directory
    #[arg(short = 'w', long, value_name = "DIR")]
    pub workdir: Option<String>,

    /// Run as this user (a name from the image or a numeric `uid[:gid]`),
    /// overriding the image's USER.
    #[arg(short = 'u', long, value_name = "USER")]
    pub user: Option<String>,

    /// Mount a host directory. `:staged` uses a guest-local working copy and syncs on exit.
    #[arg(short = 'v', long = "volume", value_name = "HOST:GUEST[:ro|rw|staged]")]
    pub volume: Vec<String>,

    /// Expose port (HOST:GUEST)
    #[arg(short = 'p', long = "port", value_parser = PortMapping::parse, value_name = "HOST:GUEST[/udp]")]
    pub port: Vec<PortMapping>,

    /// Enable outbound network access
    #[arg(long)]
    pub net: bool,

    /// Number of vCPUs
    #[arg(long, value_name = "N")]
    pub cpus: Option<u8>,

    /// Memory in MiB [default: half the host's RAM, at most 8192]
    #[arg(long, value_name = "MiB")]
    pub mem: Option<u32>,

    /// Enable GPU acceleration (Vulkan via virtio-gpu)
    #[arg(long)]
    pub gpu: bool,

    /// GPU VRAM in MiB (requires --gpu)
    #[arg(long, value_name = "MiB")]
    pub gpu_vram: Option<u32>,

    /// Disk durability: `full` (default), a guest fsync waits for the host's
    /// disk; `deferred`, guest writes reach the host's disk on the host's
    /// schedule, so database commits and other fsync-heavy work run far faster
    /// and a host crash can lose the most recent writes.
    #[arg(long = "disk-durability", value_enum, value_name = "MODE")]
    pub disk_durability: Option<smolvm::data::resources::DiskDurability>,

    /// Run unmodified CUDA/PyTorch code on the host's NVIDIA GPU by remoting the
    /// guest's CUDA calls to the host over vsock (distinct from --gpu, which is
    /// Vulkan). No CUDA toolkit needed in the image.
    #[arg(long)]
    pub cuda: bool,

    /// Leave /workspace to the image: bind no storage-disk workspace there and
    /// make no /workspace link, for a tool that manages /workspace itself.
    #[arg(long)]
    pub no_workspace: bool,
}

impl RunCmd {
    pub fn run(mut self) -> anyhow::Result<()> {
        // `smol run IMAGE -- CMD`, the Docker shape people type (and our own
        // README showed): one word before `--` is the image, not the command.
        if self.image.is_none() {
            if let Some(fixed) = options_after_image(&self.command) {
                anyhow::bail!("options go before the image, as with `docker run`:\n  smol {fixed}");
            }
            if let Some((image, rest)) = split_positional_image(&self.command) {
                self.image = Some(image);
                self.command = rest;
            }
        }
        let command = strip_separator(&self.command);

        // Require explicit command or -it
        if !self.interactive && !self.tty && command.is_empty() {
            anyhow::bail!(
                "no command specified.\n\
                 Use: smol run <IMAGE> -- <command>\n\
                 Or:  smol run -it <IMAGE>"
            );
        }

        // Remote volumes are mounted inside the guest by the agent, so peel
        // them off before the host-directory parse, which would reject an
        // `s3://` source as a missing directory.
        let (host_volume_specs, remote_volumes) = smolvm::remote_volume::split_specs(&self.volume)?;
        // `run` is ephemeral and boots the default machine, so it has no
        // persistent overlay — and the engine only mounts remote volumes into
        // a container it establishes for one. Refuse rather than start with the
        // volume silently missing, which would let a workload read an empty
        // directory and produce wrong results.
        if !remote_volumes.is_empty() {
            anyhow::bail!(
                "remote volumes are not supported by ephemeral `run` yet; \
                 create a machine instead: smol create --image <IMAGE> --net -v {}",
                self.volume
                    .iter()
                    .find(|v| v.starts_with("s3://"))
                    .cloned()
                    .unwrap_or_default()
            );
        }
        super::common::refuse_named_volumes(&host_volume_specs, "run")?;
        let mounts = HostMount::parse(&host_volume_specs)?;
        // Virtiofs binding form the agent uses to bind each mount into the
        // container: (tag, guest_target, read_only). The tag is `smolvm{i}` and
        // must match the virtiofs device order libkrun exposes at VM start, i.e.
        // the order of `mounts` passed to `ensure_running_with_full_config`
        // below. Without this the mounts reach the VM but are never bound into
        // the container, so `-v host:/path` doesn't appear inside the image.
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
        let ports = self.port.clone();

        let resources = self.vm_resources();

        // Resolve the image: a registry reference is pulled in-guest, while a
        // local source — a docker/podman `save` archive (`-I ./img.tar`), stdin
        // (`-I -`), or an unpacked rootfs dir — is staged on the host and mounted
        // into the VM via virtiofs (no registry needed). Mirrors `smolvm machine
        // run`'s image handling so the bundled engine's local-image support is
        // exposed through `smol`.
        let (resolved_image, packed_layers_dir) = match self.image.as_deref() {
            Some(img) => {
                // A registry `--image` can name a smolmachine PACK artifact
                // (e.g. registry.smolmachines.com/library/enforra-node:0.1.0)
                // whose single "layer" is a complete .smolmachine sidecar, not
                // an OCI filesystem layer. The in-guest OCI puller would unpack
                // its multi-GiB storage.ext4 into the guest disk and stall the
                // boot. Unlike `machine create`, `run` is ephemeral and has no
                // packed-layers cache to route a sidecar through, so probe the
                // manifest on the host and refuse rather than start a doomed
                // run — directing the user to the persistent pack flow. The
                // probe fails open: a non-pack ref (or any probe error) returns
                // None and falls through to normal resolution, so ordinary
                // registry/local images are untouched.
                if smolvm::data::pack_ref::resolve_pack_ref_blocking(img)?.is_some() {
                    anyhow::bail!(
                        "'{img}' is a smolmachine pack artifact, which `smol run` \
                         cannot execute ephemerally.\n\
                         Create a persistent machine from it instead:\n  \
                         smol machine create --image {img}\n  \
                         smol machine start\n\
                         Or deploy it to the cloud:\n  \
                         smol cloud deploy {img}"
                    );
                }
                use smolvm::data::image_source::{classify, resolve, ResolvedImage};
                match resolve(classify(img))? {
                    // Without outbound network the guest cannot pull, so fetch
                    // the image on the host and boot it offline, exactly as
                    // `smol machine start` does for a machine with no network.
                    // With --net the guest pulls it itself, as before.
                    ResolvedImage::Registry(reference) if !self.net => {
                        let local = fetch_on_host(&reference)?;
                        let dir = smolvm::data::image_source::packed_layers_dir_for_ref(&local)
                            .ok_or_else(|| {
                                anyhow::anyhow!("host-fetched image {local} has no local layers")
                            })?;
                        (Some(local), Some(dir))
                    }
                    ResolvedImage::Registry(reference) => (Some(reference), None),
                    ResolvedImage::Local {
                        reference,
                        packed_layers_dir,
                    } => (Some(reference), Some(packed_layers_dir)),
                }
            }
            None => (None, None),
        };
        let uses_packed_layers = packed_layers_dir.is_some();

        // Open for launch: an observe-only manager never creates the disks a
        // fresh install needs, so the first boot would fail with "no disks yet".
        let manager = AgentManager::new_default_with_sizes(None, None)?;

        eprintln!("Starting ephemeral machine...");

        let features = LaunchFeatures {
            ssh_agent_socket: None,
            dns_filter_hosts: None,
            packed_layers_dir,
            ..Default::default()
        };

        manager.ensure_running_with_full_config(mounts.clone(), ports, resources, features)?;

        let mut client = AgentClient::connect_with_retry(manager.vsock_socket())?;

        // Propagate host edits under -v mounts into the guest as fsnotify events
        // so inotify-based hot-reload (Vite, webpack, nodemon) fires when a file
        // is changed on the host. Held for the command's lifetime; dropped (which
        // stops the watcher) when this scope exits. No-op without mounts or on a
        // guest kernel that lacks the /proc/smolvm-fsnotify interface.
        let _fs_watcher = if mounts.is_empty() {
            None
        } else {
            smolvm::agent::FsNotifyWatcher::start(manager.vsock_socket().to_path_buf(), &mounts)
        };

        // Registry images pull in-guest; a local image is already staged on the
        // host (mounted via packed_layers_dir), so skip the pull for it.
        if let Some(ref img) = resolved_image {
            if !uses_packed_layers {
                print!("Pulling {}...", img);
                let _ = std::io::Write::flush(&mut std::io::stdout());
                client.pull_with_registry_config(img)?;
                println!(" done.");
            }
        }

        // Resolve command — default to shell for interactive
        let command = if !command.is_empty() {
            command
        } else {
            vec![DEFAULT_SHELL_CMD.to_string()]
        };

        let env = smolvm::util::parse_env_list(&self.env);

        // Execute
        let exit_code = if let Some(ref img) = resolved_image {
            if self.interactive || self.tty {
                let config = RunConfig::new(img, command)
                    .with_env(env)
                    .with_workdir(self.workdir)
                    .with_user(self.user.clone())
                    .with_mounts(mount_bindings.clone())
                    .with_tty(self.tty);
                client.run_interactive(config)?
            } else {
                let config = RunConfig::new(img, command)
                    .with_env(env)
                    .with_workdir(self.workdir)
                    .with_user(self.user.clone())
                    .with_mounts(mount_bindings.clone());
                let (exit_code, stdout, stderr) = client.run_non_interactive(config)?;
                if !stdout.is_empty() {
                    print!("{}", String::from_utf8_lossy(&stdout));
                }
                if !stderr.is_empty() {
                    eprint!("{}", String::from_utf8_lossy(&stderr));
                }
                exit_code
            }
        } else {
            // Bare VM mode
            let program = command[0].clone();
            let explain = |error: smolvm::Error| missing_program_hint(&program, error);
            if self.interactive || self.tty {
                client
                    .vm_exec_interactive(command, env, self.workdir, None, self.tty)
                    .map_err(explain)?
            } else {
                let (exit_code, stdout, stderr) = client
                    .vm_exec(command, env, self.workdir, None, None)
                    .map_err(explain)?;
                if !stdout.is_empty() {
                    print!("{}", String::from_utf8_lossy(&stdout));
                }
                if !stderr.is_empty() {
                    eprint!("{}", String::from_utf8_lossy(&stderr));
                }
                exit_code
            }
        };

        if mounts.iter().any(|mount| mount.staged) {
            if let Err(error) = smolvm::staged_mount::sync_mounts(&mounts, &mut client) {
                manager.detach();
                return Err(anyhow::anyhow!(
                    "sync staged mounts: {error}; the ephemeral machine was left running so its guest-local data remains recoverable"
                ));
            }
        }
        manager.kill();
        std::process::exit(exit_code);
    }

    fn vm_resources(&self) -> VmResources {
        VmResources {
            cpus: self.cpus.unwrap_or(4),
            memory_mib: self.mem.unwrap_or_else(default_microvm_memory_mib),
            network: self.net || !self.port.is_empty(),
            gpu: self.gpu,
            gpu_vram_mib: self.gpu_vram,
            cuda: self.cuda,
            disk_durability: self.disk_durability.unwrap_or_default(),
            no_workspace: self.no_workspace,
            ..Default::default()
        }
    }
}

/// `IMAGE -- CMD...` -> `(IMAGE, CMD...)`: exactly one word before the first
/// `--` is an image. Anything else (no `--`, `--` first, several words before
/// it) is left alone, so `smol run -- echo hi` still runs in the base machine.
fn split_positional_image(args: &[String]) -> Option<(String, Vec<String>)> {
    let separator = args.iter().position(|arg| arg == "--")?;
    if separator != 1 {
        return None;
    }
    Some((args[0].clone(), args[2..].to_vec()))
}

/// `IMAGE --net -- CMD`: clap hands everything after the image word to the
/// command, so options placed there would be run as the program. Return the
/// line with those options moved before the image, to tell the user.
fn options_after_image(args: &[String]) -> Option<String> {
    let separator = args.iter().position(|arg| arg == "--")?;
    let (image, options) = args[..separator].split_first()?;
    if image.starts_with('-') || !options.first()?.starts_with('-') {
        return None;
    }
    let mut line = vec!["run".to_string()];
    line.extend(options.iter().cloned());
    line.push(image.clone());
    line.extend(args[separator..].iter().cloned());
    Some(line.join(" "))
}

/// Fetch a registry image on the host into the local image cache, returning
/// the `local:` reference the guest boots from offline.
fn fetch_on_host(reference: &str) -> anyhow::Result<String> {
    print!("Pulling {reference}...");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let fetched = runtime.block_on(smolvm::image_store::fetch_image_archive(
        reference,
        &smolvm::registry::PullAuth::FromConfig,
    ))?;
    println!(" done.");
    Ok(fetched.local)
}

/// The base machine is a minimal Linux without the user's tools; when a
/// program is not there, say so and point at running it from an image.
fn missing_program_hint(program: &str, error: smolvm::Error) -> anyhow::Error {
    let message = error.to_string();
    if message.contains("No such file or directory") && message.contains("spawn") {
        return anyhow::anyhow!(
            "`{program}` is not installed in the base machine (no image was given).\n\
             Run it from an image instead, for example:\n  \
             smol run python:3.12 -- {program} ...\n\
             ({message})"
        );
    }
    error.into()
}

/// Strip a leading `--` separator from a command vec if present.
fn strip_separator(args: &[String]) -> Vec<String> {
    if args.first().map(|s| s.as_str()) == Some("--") {
        args[1..].to_vec()
    } else {
        args.to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::split_positional_image;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    // The README form `smol run IMAGE -- CMD` names the image; every other
    // shape keeps its meaning (a command for the base machine).
    #[test]
    fn one_word_before_the_separator_is_the_image() {
        assert_eq!(
            split_positional_image(&args(&["python:3.12", "--", "python", "-c", "print(1)"])),
            Some((
                "python:3.12".to_string(),
                args(&["python", "-c", "print(1)"])
            ))
        );
        assert_eq!(
            split_positional_image(&args(&["alpine", "--", "ls", "--", "-la"])),
            Some(("alpine".to_string(), args(&["ls", "--", "-la"])))
        );
        assert_eq!(split_positional_image(&args(&["--", "echo", "hi"])), None);
        assert_eq!(split_positional_image(&args(&["echo", "hi"])), None);
        assert_eq!(split_positional_image(&args(&["a", "b", "--", "c"])), None);
    }

    // `smol run IMAGE --net -- CMD` is refused with the corrected line rather
    // than running `IMAGE` as a program in the base machine.
    #[test]
    fn options_after_the_image_get_the_corrected_line() {
        use super::options_after_image;
        assert_eq!(
            options_after_image(&args(&[
                "python:3.12",
                "--net",
                "-e",
                "A=1",
                "--",
                "python",
                "-V"
            ]))
            .as_deref(),
            Some("run --net -e A=1 python:3.12 -- python -V")
        );
        assert_eq!(
            options_after_image(&args(&["python:3.12", "--", "python"])),
            None
        );
        assert_eq!(options_after_image(&args(&["--", "echo", "hi"])), None);
        assert_eq!(options_after_image(&args(&["echo", "hi"])), None);
    }

    // What clap actually hands `run` for the README line, so the split above
    // sees the image word and the separator.
    #[test]
    fn clap_passes_the_image_word_and_separator_through() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            run: super::RunCmd,
        }
        let cli =
            Cli::try_parse_from(["smol", "python:3.12", "--", "python", "-c", "print(2**10)"])
                .unwrap();
        assert_eq!(cli.run.image, None);
        assert_eq!(
            split_positional_image(&cli.run.command),
            Some((
                "python:3.12".to_string(),
                args(&["python", "-c", "print(2**10)"])
            ))
        );
        let bare = Cli::try_parse_from(["smol", "--", "echo", "hi"]).unwrap();
        assert_eq!(split_positional_image(&bare.run.command), None);
        let flag = Cli::try_parse_from(["smol", "-I", "alpine", "--", "echo"]).unwrap();
        assert_eq!(flag.run.image.as_deref(), Some("alpine"));
    }

    // Without `--mem` the machine gets what the engine gives a new machine on
    // this host, not a fixed 8192 MiB a smaller host cannot back.
    #[test]
    fn an_unset_mem_takes_the_engine_default() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            run: super::RunCmd,
        }
        let mem = |argv: &[&str]| {
            Cli::try_parse_from(argv)
                .unwrap()
                .run
                .vm_resources()
                .memory_mib
        };
        assert_eq!(
            mem(&["smol", "--", "true"]),
            super::default_microvm_memory_mib()
        );
        assert_eq!(mem(&["smol", "--mem", "512", "--", "true"]), 512);
    }

    /// Bare / Docker-convention image names must never be treated as smolmachine
    /// packs: the probe short-circuits them to `None` (no registry round-trip),
    /// so `run`/`create` fall through to the ordinary image path instead of
    /// rerouting a Docker Hub pull into the pack flow. This guards the invariant
    /// that only explicit-registry refs are probed.
    #[test]
    fn bare_and_hub_refs_are_not_rerouted_as_packs() {
        for img in ["alpine", "alpine:3.20", "library/ubuntu:24.04"] {
            let probed = smolvm::data::pack_ref::resolve_pack_ref_blocking(img)
                .expect("probe fails open, never errors on a bare name");
            assert!(
                probed.is_none(),
                "bare ref {img:?} must not be rerouted through the pack flow"
            );
        }
    }
}
