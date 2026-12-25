//! Persistent storage attached to a single cloud machine.
use anyhow::{bail, Result};
use clap::{Args, Subcommand};

/// The largest volume the cloud makes, in GB: 128 TiB.
const MAX_GB: i64 = 128 * 1024;

#[derive(Args)]
pub struct VolumeCmd {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Create a persistent volume for use with smol cloud deploy --volume
    Create {
        name: String,
        /// Capacity in GB, up to 131072 (128 TiB). You pay for what is stored,
        /// and can make it larger later
        #[arg(long, default_value = "20", value_parser = clap::value_parser!(u32).range(1..=MAX_GB))]
        size: u32,
    },
    /// Make a volume larger. A machine that mounts it has the new size the next
    /// time it starts
    Resize {
        /// Name or ID from smol volume ls
        volume: String,
        /// New capacity in GB. A volume cannot be made smaller
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=MAX_GB))]
        size: u32,
    },
    /// List machine volumes in this account
    Ls,
    /// Permanently delete an available volume by its ID from smol volume ls
    Rm {
        id: String,
        /// Confirm permanent deletion
        #[arg(long, required = true)]
        yes: bool,
    },
}

impl VolumeCmd {
    pub fn run(self) -> Result<()> {
        let api = super::cloud::cloud_api()?;
        match self.command {
            Action::Create { name, size } => {
                let volume = api.create_machine_volume(&name, size)?;
                println!(
                    "Created {} ({} GB, {})",
                    volume.name, volume.size_gb, volume.id
                );
            }
            Action::Ls => {
                println!("NAME\tSIZE\tSTATUS\tDURABILITY\tID");
                for v in api.machine_volumes()? {
                    println!(
                        "{}\t{} GB\t{}\t{}\t{}",
                        v.name, v.size_gb, v.status, v.durability, v.id
                    );
                }
            }
            Action::Resize { volume, size } => {
                let found = api
                    .machine_volumes()?
                    .into_iter()
                    .find(|v| v.id == volume || v.name == volume);
                let Some(found) = found else {
                    bail!("No volume named '{volume}'. See smol volume ls");
                };
                let resized = api.resize_machine_volume(&found.id, size)?;
                println!("{} is now {} GB", resized.name, resized.size_gb);
                if found.status != "available" {
                    println!("The machine using it has the new size after a restart");
                }
            }
            Action::Rm { id, yes } => {
                if !yes {
                    bail!("Pass --yes to permanently delete this volume");
                }
                api.delete_machine_volume(&id)?;
                println!("Deleted {id}");
            }
        }
        Ok(())
    }
}

pub fn mount(spec: &str) -> Result<serde_json::Value, String> {
    let (name, path) = spec
        .split_once(':')
        .ok_or("Use NAME:/workspace or NAME:/")?;
    if name.trim().is_empty()
        || !path.starts_with('/')
        || (path != "/"
            && path[1..]
                .split('/')
                .any(|part| matches!(part, "" | "." | "..")))
    {
        return Err("Use a volume name and an absolute guest path, e.g. work:/workspace".into());
    }
    Ok(serde_json::json!({"volume":name, "mountPath":path}))
}

#[test]
fn explicit_machine_volume_path() {
    for path in ["/", "/workspace", "/mnt/cache"] {
        assert_eq!(
            mount(&format!("dev:{path}")).unwrap(),
            serde_json::json!({"volume":"dev","mountPath":path})
        );
    }
    for spec in [
        "dev",
        "dev:",
        ":/work",
        "dev:relative",
        "dev:/data/..",
        "dev://",
    ] {
        assert!(mount(spec).is_err());
    }
}
