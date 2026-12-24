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
        /// Logical capacity in GiB. The default 128 TiB disk uses space as you write.
        #[arg(long, default_value_t = 128 * 1024, value_parser = clap::value_parser!(u32).range(1..=131072))]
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

fn capacity(gib: u32) -> String {
    if gib >= 1024 && gib.is_multiple_of(1024) {
        format!("{} TiB", gib / 1024)
    } else {
        format!("{gib} GiB")
    }
}

impl VolumeCmd {
    pub fn run(self) -> Result<()> {
        let api = super::cloud::cloud_api()?;
        match self.command {
            Action::Create { name, size } => {
                let volume = api.create_machine_volume(&name, size)?;
                println!(
                    "Created {} ({} capacity, {})",
                    volume.name,
                    capacity(volume.size_gb),
                    volume.id
                );
            }
            Action::Ls => {
                println!("NAME\tCAPACITY\tSTATUS\tDURABILITY\tID");
                for v in api.machine_volumes()? {
                    println!(
                        "{}\t{}\t{}\t{}\t{}",
                        v.name,
                        capacity(v.size_gb),
                        v.status,
                        v.durability,
                        v.id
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

#[test]
fn sparse_capacity_is_independent_of_included_storage() {
    assert_eq!(capacity(131072), "128 TiB");
    assert_eq!(capacity(1025), "1025 GiB");
    use clap::Parser;
    #[derive(Parser)]
    struct Args {
        #[command(flatten)]
        volume: VolumeCmd,
    }

    for (size, expected) in [(None, 131072), (Some("20"), 20), (Some("2048"), 2048)] {
        let mut argv = vec!["volume", "create", "work"];
        if let Some(size) = size {
            argv.extend(["--size", size]);
        }
        let Action::Create { size, .. } = Args::try_parse_from(argv).unwrap().volume.command else {
            panic!("expected volume create");
        };
        assert_eq!(size, expected);
    }
    for size in ["0", "131073"] {
        assert!(Args::try_parse_from(["volume", "create", "work", "--size", size]).is_err());
    }
}
