//! Portable workspaces. VM disks keep their existing attachment semantics.
use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use smol_cloud::workspaces::{self, Mount};
use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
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
    /// Create an isolated writable branch and optionally mount it immediately
    Fork {
        name: String,
        branch: String,
        directory: Option<PathBuf>,
        #[arg(long, default_value = "20GiB")]
        cache_size: String,
    },
    /// Inspect branches, base revisions, immutable IDs and published heads
    Branches {
        name: String,
        #[arg(long)]
        json: bool,
    },
    /// Replace an unchanged parent with an idle branch and retire that branch
    Promote {
        target: String,
        /// Require the immutable branch ID returned by branches --json
        #[arg(long)]
        if_id: Option<String>,
        #[arg(long)]
        if_head: Option<String>,
    },
    /// Remove an idle branch after checking the expected snapshot
    Discard {
        target: String,
        /// Require the immutable branch ID returned by branches --json
        #[arg(long)]
        if_id: Option<String>,
        #[arg(long)]
        if_head: String,
    },
    /// Mount NAME or NAME@BRANCH, following read-only if another writer is active
    Mount {
        name: String,
        directory: PathBuf,
        #[arg(long, default_value = "20GiB")]
        cache_size: String,
        /// Follow published changes without requesting ownership
        #[arg(long)]
        read_only: bool,
        /// Fail instead of following an existing writer
        #[arg(long, conflicts_with = "read_only")]
        require_writer: bool,
        #[arg(long, hide = true)]
        branch_id: Option<String>,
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
            Action::Fork {
                name,
                branch,
                directory,
                cache_size,
            } => {
                let b = client(tenant)?.fork_workspace(&name, &branch)?;
                let display = format!("{name}@{branch}");
                println!("Forked {display} from revision {}", b.base_revision);
                if let Some(dir) = directory {
                    return detach(
                        &display,
                        &dir,
                        &cache_size,
                        tenant,
                        false,
                        true,
                        Some(&b.id),
                    );
                }
            }
            Action::Branches { name, json } => {
                let list = client(tenant)?.workspace_branches(&name)?;
                if json {
                    println!("{}", serde_json::to_string(&list)?);
                } else {
                    println!("BRANCH\tBASE\tREVISION\tBUSY\tHEAD");
                    for b in list {
                        println!(
                            "{}@{}\t{}\t{}\t{}\t{}",
                            name, b.name, b.base_revision, b.revision, b.busy, b.head
                        );
                    }
                }
            }
            Action::Promote {
                target,
                if_head,
                if_id,
            } => finish(tenant, &target, if_id.as_deref(), if_head.as_deref(), true)?,
            Action::Discard {
                target,
                if_head,
                if_id,
            } => finish(tenant, &target, if_id.as_deref(), Some(&if_head), false)?,
            Action::Mount {
                name,
                directory,
                cache_size,
                read_only,
                foreground,
                supervisor,
                require_writer,
                branch_id,
            } => {
                let (workspace, branch) = parse_target(&name)?;
                if branch_id.is_some() && (!supervisor || branch.is_none()) {
                    bail!("Unexpected branch identity");
                }
                if !foreground {
                    return detach(
                        &name,
                        &directory,
                        &cache_size,
                        tenant,
                        read_only,
                        require_writer,
                        None,
                    );
                }
                let started = (|| -> Result<_> {
                    let cloud = client(tenant)?;
                    let target = if let Some(b) = branch {
                        let info = find(&cloud, workspace, b)?;
                        if branch_id.as_ref().is_some_and(|id| id != &info.id) {
                            bail!("Branch was replaced before mounting.");
                        }
                        info.target(workspace)?
                    } else {
                        name.clone()
                    };
                    let mut busy = false;
                    let mount =
                        Mount::attach(None, &target, &directory, &cache_size, read_only, |msg| {
                            let response = cloud.workspace_message(&target, read_only, msg).ok()?;
                            if require_writer && response["writer"] == false {
                                busy = true;
                                return None;
                            }
                            Some(response)
                        });
                    if busy {
                        bail!("Workspace is busy. Use a separate branch or mount read-only.");
                    }
                    Ok((mount?, target, cloud))
                })();
                let (mut mount, target, cloud) = match started {
                    Ok(data) => data,
                    Err(e) => {
                        if supervisor {
                            println!("error {e}")
                        }
                        return Err(e);
                    }
                };
                let access = if mount.initially_writable() {
                    "writer"
                } else {
                    "read-only"
                };
                println!("Mounted {name} at {} ({access})", directory.display());
                std::io::stdout().flush()?;
                let hints = mount
                    .supports_hints()
                    .then(|| watch(cloud.clone(), target.clone()));
                while mount.service(|msg| cloud.workspace_message(&target, read_only, msg).ok())? {
                    if hints
                        .as_ref()
                        .is_some_and(|rx| rx.swap(false, Ordering::AcqRel))
                    {
                        mount.changed()?;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            Action::Status { directory } => {
                println!("{}", workspaces::control("status", &directory)?)
            }
            Action::Take { directory } => println!("{}", workspaces::control("take", &directory)?),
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
fn parse_target(name: &str) -> Result<(&str, Option<&str>)> {
    if let Some((workspace, branch)) = name.split_once('@') {
        workspaces::validate(workspace)?;
        workspaces::validate(branch)?;
        Ok((workspace, Some(branch)))
    } else {
        workspaces::validate(name)?;
        Ok((name, None))
    }
}
fn find(c: &smol_cloud::blocking::Client, name: &str, branch: &str) -> Result<workspaces::Branch> {
    c.workspace_branches(name)?
        .into_iter()
        .find(|b| b.name == branch)
        .context("Branch does not exist")
}
fn finish(
    tenant: Option<&str>,
    target: &str,
    id: Option<&str>,
    expected: Option<&str>,
    promote: bool,
) -> Result<()> {
    let (name, branch) = parse_target(target)?;
    let c = client(tenant)?;
    let info = find(&c, name, branch.context("Expected NAME@BRANCH")?)?;
    if id.is_some_and(|id| id != info.id) {
        bail!("Branch was replaced. Inspect the new branch before retrying.");
    }
    if expected.is_some_and(|h| h != info.head) {
        bail!("Branch head changed. Inspect the latest revision before retrying.");
    }
    if info.busy {
        bail!("Unmount the branch writer first.");
    }
    c.finish_branch(name, &info, promote)?;
    if promote {
        println!("Promoted {target} to {name}")
    } else {
        println!("Discarded {target}")
    }
    Ok(())
}
fn watch(cloud: smol_cloud::blocking::Client, name: String) -> Arc<AtomicBool> {
    let flag = Arc::new(AtomicBool::new(false));
    let receiver = Arc::downgrade(&flag);
    std::thread::spawn(move || {
        while receiver.strong_count() > 0 {
            match cloud.workspace_changed(&name) {
                Ok(true) => {
                    if let Some(flag) = receiver.upgrade() {
                        flag.store(true, Ordering::Release);
                    }
                }
                Ok(false) => {}
                Err(_) => std::thread::sleep(Duration::from_secs(5)),
            }
        }
    });
    flag
}
fn detach(
    name: &str,
    dir: &Path,
    cache: &str,
    tenant: Option<&str>,
    reader: bool,
    require_writer: bool,
    branch_id: Option<&str>,
) -> Result<()> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(["volume", "mount", name])
        .arg(dir)
        .args(["--cache-size", cache, "--foreground", "--supervisor"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if require_writer {
        cmd.arg("--require-writer");
    }
    if let Some(id) = branch_id {
        cmd.args(["--branch-id", id]);
    }
    if reader {
        cmd.arg("--read-only");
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_both_parts_before_requesting_access() {
        assert_eq!(
            parse_target("build@job-1").unwrap(),
            ("build", Some("job-1"))
        );
        for bad in ["build@", "@job", "a@b@c", "build@../job", "build/other"] {
            assert!(parse_target(bad).is_err());
        }
    }
}
