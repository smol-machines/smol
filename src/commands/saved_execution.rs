use clap::builder::TypedValueParser;
use clap::Args;

#[derive(Args, Debug)]
pub struct SavedExecutionCmd {
    #[arg(short = 'n', long)]
    pub name: String,
    #[arg(long, conflicts_with = "local")]
    pub cloud: bool,
    #[arg(long)]
    pub local: bool,
    /// Return the local machine identity and saved checkpoint path as JSON.
    #[arg(long, requires = "local")]
    pub json: bool,

    /// Route outbound TCP through a host interceptor on this resume (local).
    /// A pause never saves the binding, so a machine that needs one is given
    /// it again. Set SMOLVM_INTERCEPTOR_TOKEN to 64 hex digits.
    #[arg(long, value_name = "ADDR")]
    pub egress_interceptor: Option<std::net::SocketAddr>,

    #[arg(
        long,
        env = "SMOLVM_INTERCEPTOR_TOKEN",
        hide = true,
        hide_env_values = true,
        value_parser = clap::builder::StringValueParser::new().map(smolvm::secrets::Secret::new)
    )]
    pub egress_interceptor_token: Option<smolvm::secrets::Secret>,
}

impl SavedExecutionCmd {
    pub fn run(self, resume: bool) -> anyhow::Result<()> {
        use super::resolve::{self, Location, Target};
        // Pausing a moved machine pauses it where it runs now; resuming one
        // brings the paused copy here back.
        let target = Target::from_flags(self.local, self.cloud)?;
        let (location, name) = if resume {
            resolve::route_here(Some(&self.name), target)?
        } else {
            resolve::route(Some(&self.name), target)?
        };
        let operation = if resume { "resume" } else { "pause" };
        anyhow::ensure!(
            resume || self.egress_interceptor.is_none(),
            "--egress-interceptor applies to resume: a paused machine has no launch to bind"
        );
        anyhow::ensure!(
            location != Location::Cloud || self.egress_interceptor.is_none(),
            "--egress-interceptor is only supported for local machines"
        );
        if self.json && location == Location::Cloud {
            anyhow::bail!("structured saved execution is available for local machines only");
        }
        if location == Location::Cloud {
            return super::cloud::run_cloud_command(
                Some(name),
                move |http, endpoint, id| async move {
                    let response = http
                        .post(format!("{endpoint}/v1/machines/{id}/{operation}"))
                        .timeout(std::time::Duration::from_secs(1800))
                        .send()
                        .await?;
                    super::cloud::check_response(response, operation).await?;
                    Ok(())
                },
            );
        }
        let runtime = smolvm::embedded::EmbeddedRuntime::new()?;
        if resume {
            let interceptor = self
                .egress_interceptor
                .map(|addr| {
                    smolvm::embedded::interceptor_endpoint(
                        &addr.to_string(),
                        self.egress_interceptor_token
                            .as_ref()
                            .ok_or_else(|| {
                                smolvm::Error::config(
                                    "egress interceptor",
                                    "set SMOLVM_INTERCEPTOR_TOKEN to 64 random hex digits",
                                )
                            })?
                            .expose(),
                    )
                })
                .transpose()?;
            runtime.resume_machine_with(
                &name,
                smolvm::embedded::ResumeOptions {
                    detached: true,
                    external_interceptor: interceptor,
                    ..Default::default()
                },
            )?;
            if let Some(moved) = super::moved::clear(&name)? {
                eprintln!(
                    "note: '{name}' runs here again, and its cloud copy cloud/{} ({}) is still \
                     running; stop it with `smol machine stop --name cloud/{}` if you no longer need it.",
                    moved.name, moved.id, moved.name
                );
            }
        } else {
            runtime.pause_machine(&name)?;
        }
        if self.json {
            let record = runtime
                .list_machines()?
                .into_iter()
                .find(|record| record.name == name)
                .ok_or_else(|| anyhow::anyhow!("machine disappeared after {operation}"))?;
            if !resume && record.paused_checkpoint.is_none() {
                anyhow::bail!("machine paused without a saved checkpoint path");
            }
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
                    "name": record.name,
                    "created_at": record.created_at,
                    "state": record.state.to_string(),
                    "checkpoint": record.paused_checkpoint,
                }))?
            );
            return Ok(());
        }
        println!(
            "Machine '{name}' {}",
            if resume { "resumed" } else { "paused" }
        );
        Ok(())
    }
}
