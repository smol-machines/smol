//! Persistent storage attached to a single cloud machine.
use anyhow::{bail, Result};
use clap::{Args, Subcommand};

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
        /// Capacity in GB
        #[arg(long, default_value = "20", value_parser = clap::value_parser!(u32).range(1..=1000))]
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
