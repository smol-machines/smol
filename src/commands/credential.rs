//! Credentials stored on Smol Cloud, which machines and agents use without seeing the value.
use anyhow::{anyhow, bail, Result};
use clap::{Args, Subcommand};
use smol_cloud::types::SetCredential;

#[derive(Args)]
pub struct CredentialCmd {
    /// Select an organization by its Smol tenant ID
    #[arg(long, global = true)]
    tenant: Option<String>,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Store a credential, replacing the one already under its name
    ///
    /// The value is read from ENV_VAR in this command's environment. A machine
    /// or agent that uses the credential sees a placeholder in ENV_VAR, and the
    /// value goes only to the hosts named.
    Set {
        /// For example anthropic=ANTHROPIC_API_KEY@api.anthropic.com
        #[arg(value_name = "NAME=ENV_VAR@HOST[,HOST...]")]
        spec: String,
    },
    /// List stored credentials, without their values
    #[command(alias = "list")]
    Ls,
    /// Delete a stored credential
    #[command(alias = "delete")]
    Rm { name: String },
}

impl CredentialCmd {
    pub fn run(self) -> Result<()> {
        let api = super::fs::client(self.tenant.as_deref())?;
        match self.command {
            Action::Set { spec } => {
                let (name, credential) = parse(&spec, |variable| std::env::var(variable).ok())?;
                api.set_credential(&name, &credential)?;
                println!(
                    "Stored {name}; its value goes only to {}",
                    credential.hosts.join(", ")
                );
            }
            Action::Ls => {
                println!("{:<32} {:<32} HOSTS", "NAME", "VARIABLE");
                for c in api.stored_credentials()? {
                    println!("{:<32} {:<32} {}", c.name, c.env_var, c.hosts.join(", "));
                }
            }
            Action::Rm { name } => {
                api.delete_credential(&name)?;
                println!("Deleted {name}");
            }
        }
        Ok(())
    }
}

/// The name and credential `spec` describes, with its value from `environment`.
fn parse(
    spec: &str,
    environment: impl Fn(&str) -> Option<String>,
) -> Result<(String, SetCredential)> {
    let binding = smolvm::credentials::parse_credential_flag(spec).map_err(|e| anyhow!(e))?;
    if binding.injection_location.body || binding.set_header.is_some() {
        bail!(
            "Use NAME=ENV_VAR@HOST here; a credential that sets a header is added in the console"
        );
    }
    let variable = binding.environment_variable;
    let value = environment(&variable)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("{variable} is not set; export it with the value to store"))?;
    let credential = SetCredential {
        env_var: variable,
        hosts: binding.allowed_hosts,
        value,
    };
    Ok((binding.name, credential))
}

/// A value is never typed on the command line, and a part the cloud would drop is refused.
#[test]
fn a_credential_takes_its_value_from_the_environment() {
    let environment = |name: &str| (name == "KEY").then(|| "secret".to_string());
    let (name, stored) = parse("model=KEY@api.example.com,eu.example.com", environment).unwrap();
    assert_eq!(
        (name.as_str(), serde_json::to_value(&stored).unwrap()),
        (
            "model",
            serde_json::json!({"envVar": "KEY", "hosts": ["api.example.com", "eu.example.com"],
                               "value": "secret"})
        )
    );
    for (spec, refusal) in [
        ("model=OTHER@api.example.com", "OTHER is not set"),
        ("model=KEY", "expected NAME=ENV_VAR@HOST"),
        ("model=KEY@api.example.com:body", "Use NAME=ENV_VAR@HOST"),
        (
            "model=KEY@api.example.com:set-header=x-key",
            "in the console",
        ),
    ] {
        let error = parse(spec, environment).unwrap_err().to_string();
        assert!(error.contains(refusal), "{spec}: {error}");
    }
}
