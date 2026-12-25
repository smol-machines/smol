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
        /// Local cache target for clean files, such as 20GiB. Cached files can
        /// be evicted. By default an eighth of the free disk space, at most 20GiB.
        #[arg(long)]
        cache_size: Option<String>,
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
    /// Download files into the local cache so they open at local speed, also offline
    Prefetch {
        directory: PathBuf,
        /// Files or folders inside the mount to download (default: all of it)
        paths: Vec<PathBuf>,
    },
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
                let cache_size = cache_size.unwrap_or_else(default_cache);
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
                    mount.watch_handoff(&name, || client(tenant).ok())?;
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
            Action::Prefetch { directory, paths } => prefetch(&directory, &paths)?,
        }
        Ok(())
    }
}
/// Read every selected file through the mount, which fills its cache. Refuse
/// a selection larger than the cache: the first files would be evicted again.
fn prefetch(directory: &Path, paths: &[PathBuf]) -> Result<()> {
    let status = filesystem::control("status", directory)?;
    let cache = status
        .split_whitespace()
        .find_map(|field| field.strip_prefix("cache_bytes="))
        .and_then(|v| v.parse::<u64>().ok())
        .context("This directory is not a mounted filesystem")?;
    let root = directory.canonicalize()?;
    let selected: Vec<PathBuf> = if paths.is_empty() {
        vec![root.clone()]
    } else {
        paths
            .iter()
            .map(|p| {
                let path = root.join(p).canonicalize()?;
                if !path.starts_with(&root) {
                    bail!("{} is outside the mount", p.display());
                }
                Ok(path)
            })
            .collect::<Result<_>>()?
    };
    let files = files_under(&selected)?;
    let total: u64 = files.iter().map(|(_, size)| size).sum();
    if total > cache {
        bail!(
            "These files total {} but the cache holds {}. Prefetch a smaller folder, or remount with a larger --cache-size.",
            super::common::format_bytes(total),
            super::common::format_bytes(cache)
        );
    }
    let started = std::time::Instant::now();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let failed = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some((path, _)) = files.get(i) else { break };
                let read = std::fs::File::open(path)
                    .and_then(|mut f| std::io::copy(&mut f, &mut std::io::sink()));
                if read.is_err() {
                    failed.lock().unwrap().push(path.clone());
                }
            });
        }
    });
    let failed = failed.into_inner().unwrap();
    println!(
        "Prefetched {} files ({}) in {:.0}s. They open from this computer, also offline, until the cache needs their space.",
        files.len() - failed.len(),
        super::common::format_bytes(total),
        started.elapsed().as_secs_f64()
    );
    if let Some(first) = failed.first() {
        bail!(
            "{} files could not be read, for example {}. Check your connection and run prefetch again.",
            failed.len(),
            first.display()
        );
    }
    Ok(())
}

/// Regular files under each path with their sizes. Symlinks are not followed.
fn files_under(paths: &[PathBuf]) -> Result<Vec<(PathBuf, u64)>> {
    let mut files = Vec::new();
    let mut pending = paths.to_vec();
    while let Some(path) = pending.pop() {
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            for entry in std::fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
        } else if meta.is_file() {
            files.push((path, meta.len()));
        }
    }
    Ok(files)
}

fn client(tenant: Option<&str>) -> Result<smol_cloud::blocking::Client> {
    let api = super::cloud::cloud_api()?;
    match tenant {
        Some(id) => Ok(api.with_tenant(id)?),
        None => Ok(api),
    }
}
/// The cache target of a mount that names none: a share of what the disk has
/// free, so that a folder mounted to save space does not fill the disk.
fn default_cache() -> String {
    let free = dirs::home_dir().and_then(|home| fs4::available_space(home).ok());
    format!("{}MiB", cache_from_free(free))
}

/// In MiB, an eighth of the free bytes above a 1 GiB reserve, as Mighty's own
/// mounts have it.
fn cache_from_free(free: Option<u64>) -> u64 {
    free.map_or(256, |bytes| (bytes >> 20).saturating_sub(1024) / 8)
        .clamp(2, 20 * 1024)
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
    fn the_default_cache_leaves_room_on_the_disk() {
        assert_eq!(super::cache_from_free(Some(15 << 30)), 1792);
        assert_eq!(super::cache_from_free(Some(512 << 20)), 2);
        assert_eq!(super::cache_from_free(Some(1 << 40)), 20 * 1024);
        assert_eq!(super::cache_from_free(None), 256);
    }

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
            &["prefetch", "my work"],
            &["prefetch", "my work", "src", "docs/guide"],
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

#[cfg(test)]
mod prefetch_tests {
    #[test]
    fn walks_files_without_following_links() {
        let dir = std::env::temp_dir().join(format!("smol-prefetch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        std::fs::write(dir.join("top"), b"12").unwrap();
        std::fs::write(dir.join("a/b/deep"), b"12345").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&dir, dir.join("a/loop")).unwrap();
        let mut files = super::files_under(std::slice::from_ref(&dir)).unwrap();
        files.sort();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(files, [(dir.join("a/b/deep"), 5), (dir.join("top"), 2)]);
    }
}
