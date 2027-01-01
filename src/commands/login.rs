//! smol login — authenticate with a registry.
//!
//! Supports three modes:
//! - Interactive device flow (default): opens browser, polls for approval
//! - Direct token (`--token`): deprecated, the token is visible to other local
//!   users in the process list; use `--token-stdin`
//! - Stdin token (`--token-stdin`): piped from secret managers

use super::auth;
use clap::Args;
use smolvm::settings::SmolSettings;

#[derive(Args, Debug)]
pub struct LoginCmd {
    /// Registry hostname (default: registry.smolmachines.com)
    #[arg(long, value_name = "REGISTRY")]
    pub registry: Option<String>,

    /// Provide a token directly. Deprecated: it shows in the process list to
    /// other users on this host; pipe it to --token-stdin instead
    #[arg(long)]
    pub token: Option<String>,

    /// Read token from stdin (for CI/CD: `echo "$TOKEN" | smol auth login --token-stdin`)
    #[arg(long)]
    pub token_stdin: bool,

    /// Do not open the browser automatically (print URL only)
    #[arg(long)]
    pub no_browser: bool,
}

impl LoginCmd {
    pub fn run(self) -> anyhow::Result<()> {
        let registry = self
            .registry
            .clone()
            .unwrap_or_else(|| smolvm::registry::SMOLMACHINES_REGISTRY.to_string());

        if let Some(ref token) = self.token {
            eprintln!(
                "warning: --token puts the token in this process's arguments, readable by \
                 other users on this host; use `--token-stdin` and treat the token as exposed \
                 on a shared host"
            );
            return store_token(&registry, token.clone(), None, None);
        }

        if self.token_stdin {
            let mut input = String::new();
            std::io::stdin().read_line(&mut input)?;
            let token = input.trim().to_string();
            if token.is_empty() {
                anyhow::bail!("token cannot be empty");
            }
            return store_token(&registry, token, None, None);
        }

        // Interactive device flow
        let rt = tokio::runtime::Runtime::new()?;
        let token_response = rt.block_on(auth::device_flow(self.no_browser))?;

        let expires_at = token_response.expires_in.map(auth::expires_at_from_now);

        store_token(
            &registry,
            token_response.access_token,
            token_response.refresh_token,
            expires_at,
        )
    }
}

fn store_token(
    registry: &str,
    access_token: String,
    refresh_token: Option<String>,
    expires_at: Option<i64>,
) -> anyhow::Result<()> {
    if access_token.is_empty() {
        anyhow::bail!("token cannot be empty");
    }

    let mut settings = SmolSettings::load()?;
    let has_refresh_token = refresh_token.is_some();

    if registry == smolvm::registry::SMOLMACHINES_REGISTRY {
        // The smolmachines credential is an Auth0 JWT. The registry does NOT
        // accept it directly — it must be exchanged at the control plane's
        // token service (`/v2/auth`) per operation, so store it as an
        // identity_token (the exchange path), exactly like the silent-refresh
        // path does. Storing it as a direct-bearer password (the old behavior)
        // made every push 401 with zot's opaque "UNSUPPORTED" error.
        settings
            .machines
            .set_identity_token(registry, &access_token);
        if let Some(entry) = settings.machines.registries.get_mut(registry) {
            entry.refresh_token = refresh_token.clone();
            entry.expires_at = expires_at;
        }
        // Keep the cloud section in lockstep — same token, same expiry.
        settings.cloud.api_key = Some(access_token);
        settings.cloud.refresh_token = refresh_token;
        settings.cloud.token_expires_at = expires_at;
    } else {
        // Other registries (GHCR, Harbor, ...): the supplied token IS the
        // registry credential — keep the direct-bearer convention.
        settings.machines.set_token(registry, &access_token);
        if let Some(entry) = settings.machines.registries.get_mut(registry) {
            entry.refresh_token = refresh_token.clone();
            entry.expires_at = expires_at;
        }
    }

    settings.save()?;

    tracing::info!(registry, has_refresh_token, "stored registry credentials");
    eprintln!("Logged in to {}", registry);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `store_token` finds its file through the process-wide `SMOLVM_CONFIG`, so it
    /// runs in a child of this test binary, pointed at a scratch home.
    #[test]
    fn store_token_saves_each_login_where_the_cli_reads_it() {
        const REGISTRY: &str = "SMOL_TEST_LOGIN_REGISTRY";
        if let Ok(registry) = std::env::var(REGISTRY) {
            store_token(
                &registry,
                format!("token-for-{registry}"),
                Some(format!("refresh-for-{registry}")),
                Some(1700000000),
            )
            .unwrap();
            return;
        }

        let home = tempfile::tempdir().unwrap();
        let config = home.path().join("config.toml");
        let log_in = |registry: &str| -> SmolSettings {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("store_token_saves_each_login_where_the_cli_reads_it")
                .env(REGISTRY, registry)
                .env("HOME", home.path())
                .env("SMOLVM_CONFIG", &config)
                .env_remove("SMOL_CLOUD_TOKEN")
                .output()
                .unwrap();
            assert!(child.status.success(), "{child:?}");
            toml::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap()
        };
        let assert_smolmachines_login = |settings: &SmolSettings| {
            let registry = smolvm::registry::SMOLMACHINES_REGISTRY;
            let token = format!("token-for-{registry}");
            let refresh = format!("refresh-for-{registry}");
            // The registry takes this token only after the exchange at /v2/auth, so
            // it must not be offered as a password.
            assert!(settings.machines.get_credentials(registry).is_none());
            let entry = &settings.machines.registries[registry];
            assert_eq!(entry.identity_token.as_ref(), Some(&token));
            assert_eq!(entry.refresh_token.as_ref(), Some(&refresh));
            assert_eq!(entry.expires_at, Some(1700000000));
            assert_eq!(settings.cloud.api_key.as_ref(), Some(&token));
            assert_eq!(settings.cloud.refresh_token.as_ref(), Some(&refresh));
            assert_eq!(settings.cloud.token_expires_at, Some(1700000000));
        };

        assert_smolmachines_login(&log_in(smolvm::registry::SMOLMACHINES_REGISTRY));

        // Another registry's token is its password, and leaves the cloud login alone.
        let settings = log_in("ghcr.io");
        assert_smolmachines_login(&settings);
        let credentials = settings.machines.get_credentials("ghcr.io").unwrap();
        assert_eq!(credentials.password, "token-for-ghcr.io");
        let entry = &settings.machines.registries["ghcr.io"];
        assert_eq!(entry.refresh_token.as_deref(), Some("refresh-for-ghcr.io"));
        assert_eq!(entry.expires_at, Some(1700000000));
    }

    /// Re-login over a legacy direct-bearer entry must switch it to the
    /// identity-token path (the legacy form 401s against the registry).
    #[test]
    fn smolmachines_identity_token_replaces_legacy_direct_bearer() {
        let mut settings = SmolSettings::default();
        let registry = smolvm::registry::SMOLMACHINES_REGISTRY;
        settings.machines.set_token(registry, "stale-direct-bearer");

        settings.machines.set_identity_token(registry, "fresh-jwt");

        let entry = settings.machines.registries.get(registry).unwrap();
        assert_eq!(entry.identity_token.as_deref(), Some("fresh-jwt"));
        assert_eq!(entry.username, None);
        assert_eq!(entry.password, None);
        assert!(settings.machines.get_credentials(registry).is_none());
    }
}
