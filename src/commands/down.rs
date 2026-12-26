//! smol file down — stop the machine started by `smol file up`.

use clap::Args;
use smolvm::config::SmolvmConfig;
use std::path::PathBuf;

#[derive(Args, Debug)]
pub struct DownCmd {
    /// Smolfile path (default: ./Smolfile)
    #[arg(short = 's', long, value_name = "PATH")]
    pub smolfile: Option<PathBuf>,
}

impl DownCmd {
    pub fn run(self) -> anyhow::Result<()> {
        // Derive machine name from directory name (same as `up`)
        let name = super::common::name_from_cwd()?;

        if SmolvmConfig::load()?.get_vm(&name).is_none() {
            println!(
                "No machine '{}' found (was it started with 'smol file up'?)",
                name
            );
            return Ok(());
        }
        // `machine stop`'s path, which syncs `:staged` mounts back to the host first.
        super::stop::StopCmd {
            name: Some(name),
            cloud: false,
            local: true,
        }
        .run()
    }
}
