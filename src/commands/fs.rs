//! Smol Cloud filesystems. VM disks keep their existing attachment semantics.
use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use smol_cloud::filesystem::{self, Mount, MountMode};
use std::{
    io::{BufRead, BufReader, IsTerminal, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

#[derive(Args)]
pub struct FsCmd {
    /// Select an organization by its Smol tenant ID
    #[arg(long, global = true)]
    tenant: Option<String>,
    #[command(subcommand)]
    command: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Create an empty cloud filesystem
    Create {
        name: String,
        /// Register a shared filesystem for parallel Linux and macOS writers
        #[arg(long)]
        #[cfg_attr(feature = "linked-volumes", arg(hide = true))]
        shared: bool,
    },
    /// List filesystems and stored bytes
    #[command(alias = "list")]
    Ls {
        /// List the shared filesystem namespace
        #[arg(long)]
        #[cfg_attr(feature = "linked-volumes", arg(hide = true))]
        shared: bool,
    },
    /// Permanently delete a filesystem and its data
    #[command(alias = "delete")]
    Rm {
        name: String,
        /// Confirm permanent deletion
        #[arg(long, required = true)]
        yes: bool,
        /// Delete even while a writer is attached; its next publish fails
        #[arg(long)]
        force: bool,
    },
    /// Mount a filesystem at a new or empty directory
    Mount {
        name: String,
        directory: PathBuf,
        /// Local cache target for clean files. Cached files can be evicted.
        #[arg(long, default_value = "20GiB")]
        cache_size: String,
        /// Publish independent changes from parallel Linux and macOS writers
        #[arg(long, conflicts_with_all = ["read_only", "replica", "recover_replica"])]
        #[cfg_attr(feature = "linked-volumes", arg(hide = true))]
        shared: bool,
        /// Follow published changes without requesting ownership
        #[arg(long)]
        read_only: bool,
        /// Replicate writes to cloud storage before acknowledging them (Linux/macOS)
        #[arg(long, value_parser = ["store"], conflicts_with = "read_only")]
        #[cfg_attr(feature = "linked-volumes", arg(hide = true))]
        replica: Option<String>,
        /// Recover an interrupted replica only after stopping the previous writer
        #[arg(long, requires = "replica")]
        #[cfg_attr(feature = "linked-volumes", arg(hide = true))]
        recover_replica: bool,
        /// Stay attached to the terminal (for service managers)
        #[arg(long)]
        foreground: bool,
        #[arg(long, hide = true, requires = "foreground")]
        supervisor: bool,
    },
    /// Show the state of this local mount
    Status { directory: PathBuf },
    /// Ask the current writer to publish and transfer ownership
    Take { directory: PathBuf },
    /// Publish pending edits
    Flush { directory: PathBuf },
    /// Publish a shared writer's changes now
    #[cfg_attr(feature = "linked-volumes", command(hide = true))]
    Commit { directory: PathBuf },
    /// Pin the latest published shared revision and print its snapshot ID
    #[cfg_attr(feature = "linked-volumes", command(hide = true))]
    Snapshot { name: String },
    /// Export a saved shared snapshot into a new local directory
    #[cfg_attr(feature = "linked-volumes", command(hide = true))]
    Checkout {
        name: String,
        snapshot: String,
        directory: PathBuf,
    },
    /// Load the latest shared revision after closing files
    #[cfg_attr(feature = "linked-volumes", command(hide = true))]
    Reload {
        directory: PathBuf,
        /// Preserve a rejected snapshot before switching views
        #[arg(long)]
        keep_private: bool,
    },
    /// Publish and detach
    Unmount { directory: PathBuf },
}
impl FsCmd {
    pub fn run(self) -> Result<()> {
        #[cfg(feature = "linked-volumes")]
        match &self.command {
            Action::Mount {
                replica: Some(_), ..
            } => bail!("Replicated journals require a storage worker. No filesystem was mounted."),
            Action::Create { shared: true, .. }
            | Action::Ls { shared: true }
            | Action::Mount { shared: true, .. }
            | Action::Snapshot { .. }
            | Action::Checkout { .. }
            | Action::Commit { .. }
            | Action::Reload { .. } => bail!("Shared filesystems are unavailable in this build."),
            _ => {}
        }
        let tenant = self.tenant.as_deref();
        match self.command {
            Action::Rm { name, yes, force } => {
                if !yes {
                    bail!("Pass --yes to permanently delete this filesystem");
                }
                client(tenant)?.delete_filesystem_volume(&name, force)?;
                println!("Deleted {name}");
            }
            Action::Create { name, shared } => {
                let cloud = client(tenant)?;
                if shared {
                    cloud.create_shared_volume(&name)?;
                } else {
                    cloud.create_filesystem_volume(&name)?;
                }
                println!("Created {name}");
            }
            Action::Ls { shared } => {
                let cloud = client(tenant)?;
                let items = if shared {
                    cloud.shared_volumes()?
                } else {
                    cloud.filesystem_volumes()?
                };
                println!("NAME\tSTORED BYTES");
                for item in items {
                    println!("{}\t{}", item.name, item.stored_bytes)
                }
            }
            Action::Mount {
                name,
                directory,
                cache_size,
                shared,
                read_only,
                replica,
                recover_replica,
                foreground,
                supervisor,
            } => {
                filesystem::validate(&name)?;
                let mode = if shared {
                    MountMode::Shared
                } else if recover_replica {
                    MountMode::RecoverReplica
                } else if replica.is_some() {
                    MountMode::Replicated
                } else if read_only {
                    MountMode::Reader
                } else {
                    MountMode::Writer
                };
                if !foreground {
                    return detach(&name, &directory, &cache_size, tenant, mode);
                }
                let mut mount = match start(&name, &directory, &cache_size, tenant, mode) {
                    Ok(mount) => mount,
                    Err(e) => {
                        if supervisor {
                            println!("error {e}")
                        }
                        return Err(e);
                    }
                };
                if shared {
                    println!(
                        "Mounted {name} at {}. Use smol fs reload to see other writers' commits.",
                        directory.display()
                    );
                } else {
                    println!(
                        "Mounted {name} at {}. Run smol fs status on this directory to check write access.",
                        directory.display()
                    );
                }
                std::io::stdout().flush()?;
                while mount
                    .service(|msg| client(tenant).ok()?.mount_message(&name, mode, msg).ok())?
                {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            Action::Commit { directory } => {
                println!("{}", filesystem::control("commit", &directory)?)
            }
            Action::Reload {
                directory,
                keep_private,
            } => println!("{}", filesystem::reload(&directory, keep_private)?),
            Action::Snapshot { name } => println!("{}", client(tenant)?.shared_snapshot(&name)?),
            Action::Checkout {
                name,
                snapshot,
                directory,
            } => {
                let cloud = client(tenant)?;
                Mount::checkout_shared(&name, &directory, &snapshot, || {
                    cloud.mount_message(&name, MountMode::Shared, None).ok()
                })?;
                println!("Exported file contents to {}", directory.display());
            }
            Action::Status { directory } if std::io::stdout().is_terminal() => {
                println!("{}", filesystem::status_summary(&directory)?)
            }
            Action::Status { directory } => {
                println!("{}", filesystem::control("status", &directory)?)
            }
            Action::Take { directory } => println!("{}", filesystem::control("take", &directory)?),
            Action::Flush { directory } => {
                println!("{}", filesystem::control("flush", &directory)?)
            }
            Action::Unmount { directory } => {
                println!("{}", filesystem::control("unmount", &directory)?)
            }
        }
        Ok(())
    }
}
fn client(tenant: Option<&str>) -> Result<smol_cloud::blocking::Client> {
    let api = super::cloud::cloud_api()?;
    match tenant {
        Some(id) => Ok(api.with_tenant(id)?),
        None => Ok(api),
    }
}
fn start(
    name: &str,
    dir: &Path,
    cache: &str,
    tenant: Option<&str>,
    mode: MountMode,
) -> Result<Mount> {
    let cloud = client(tenant)?;
    Ok(Mount::attach_with_mode(
        None,
        name,
        dir,
        cache,
        mode,
        |msg| cloud.mount_message(name, mode, msg).ok(),
    )?)
}
fn detach(
    name: &str,
    dir: &Path,
    cache: &str,
    tenant: Option<&str>,
    mode: MountMode,
) -> Result<()> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(["fs", "mount", name])
        .arg(dir)
        .args(["--cache-size", cache, "--foreground", "--supervisor"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if matches!(mode, MountMode::Replicated | MountMode::RecoverReplica) {
        cmd.args(["--replica", "store"]);
        if mode == MountMode::RecoverReplica {
            cmd.arg("--recover-replica");
        }
    }
    if mode == MountMode::Reader {
        cmd.arg("--read-only");
    }
    if mode == MountMode::Shared {
        cmd.arg("--shared");
    }
    if let Some(id) = tenant {
        cmd.arg("--tenant").arg(id);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let mut child = cmd.spawn().context("Starting the filesystem supervisor")?;
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line)?;
    if !line.starts_with("Mounted ") {
        let _ = child.kill();
        let _ = child.wait();
        bail!("Mount failed. {}", line.trim().trim_start_matches("error "));
    }
    print!("{line}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    #[test]
    fn filesystem_commands_accept_names_and_local_paths() {
        for args in [
            &["ls"][..],
            &["create", "project"],
            &["mount", "project", "my work"],
            &["status", "my work"],
            &["take", "my work"],
            &["flush", "my work"],
            &["unmount", "my work"],
        ] {
            for command in ["fs", "filesystem"] {
                let cli = crate::Cli::try_parse_from(["smol", command].iter().chain(args)).unwrap();
                assert!(matches!(cli.command, crate::Commands::Fs(_)));
            }
        }
        let cli = crate::Cli::try_parse_from(["smol", "volume", "ls"]).unwrap();
        assert!(matches!(cli.command, crate::Commands::Volume(_)));
        assert!(crate::Cli::try_parse_from(["smol", "volume", "mount", "project", "dir"]).is_err());
        assert!(crate::Cli::try_parse_from(["smol", "disk", "ls"]).is_err());
    }
}
