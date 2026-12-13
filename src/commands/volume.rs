//! Portable workspaces. VM disks keep their existing attachment semantics.
use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use smol_cloud::workspaces::{self, Mount};
use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

#[derive(Args)]
pub struct VolumeCmd {
    /// Select an organization by its Smol tenant ID
    #[arg(long, global = true)]
    tenant: Option<String>,
    #[command(subcommand)]
    command: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Register an empty managed workspace
    Create { name: String },
    /// List portable workspaces and stored bytes
    #[command(alias = "list")]
    Ls,
    /// Attach a workspace to an empty or new directory
    Mount {
        name: String,
        directory: PathBuf,
        #[arg(long, default_value = "20GiB")]
        cache_size: String,
        /// Stay attached to the terminal (for service managers)
        #[arg(long)]
        foreground: bool,
        #[arg(long, hide = true, requires = "foreground")]
        supervisor: bool,
    },
    /// Show the state of this local mount
    Status { directory: PathBuf },
    /// Publish pending edits
    Flush { directory: PathBuf },
    /// Publish and detach
    Unmount { directory: PathBuf },
}
impl VolumeCmd {
    pub fn run(self) -> Result<()> {
        let tenant = self.tenant.as_deref();
        match self.command {
            Action::Create { name } => {
                client(tenant)?.create_workspace(&name)?;
                println!("Created {name}");
            }
            Action::Ls => {
                println!("NAME\tSTORED BYTES");
                for item in client(tenant)?.workspaces()? {
                    println!("{}\t{}", item.name, item.stored_bytes)
                }
            }
            Action::Mount {
                name,
                directory,
                cache_size,
                foreground,
                supervisor,
            } => {
                workspaces::validate(&name)?;
                if !foreground {
                    return detach(&name, &directory, &cache_size, tenant);
                }
                let mut mount = match start(&name, &directory, &cache_size, tenant) {
                    Ok(mount) => mount,
                    Err(e) => {
                        if supervisor {
                            println!("error {e}")
                        }
                        return Err(e);
                    }
                };
                println!("Mounted {name} at {}", directory.display());
                std::io::stdout().flush()?;
                while mount.poll(|| client(tenant).ok()?.workspace_grant(&name).ok())? {
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
            Action::Status { directory } => {
                println!("{}", workspaces::control("status", &directory)?)
            }
            Action::Flush { directory } => {
                println!("{}", workspaces::control("flush", &directory)?)
            }
            Action::Unmount { directory } => {
                println!("{}", workspaces::control("unmount", &directory)?)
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
fn start(name: &str, dir: &Path, cache: &str, tenant: Option<&str>) -> Result<Mount> {
    let grant = client(tenant)?.workspace_grant(name)?;
    Ok(Mount::start(name, dir, cache, grant)?)
}
fn detach(name: &str, dir: &Path, cache: &str, tenant: Option<&str>) -> Result<()> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(["volume", "mount", name])
        .arg(dir)
        .args(["--cache-size", cache, "--foreground", "--supervisor"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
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
    let mut child = cmd.spawn().context("Starting the workspace supervisor")?;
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
