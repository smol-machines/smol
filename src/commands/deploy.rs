//! smol deploy — deploy a .smolmachine artifact to smolfleet.

use super::cloud;
use crate::commands::pack::split_command;
use clap::Args;
use std::path::PathBuf;

#[derive(Args, Debug)]
pub struct DeployCmd {
    /// Attach a persistent volume at a guest path. Use NAME:/ for the machine disk
    #[arg(long, value_name = "NAME:/PATH", value_parser = super::volume::mount)]
    pub volume: Option<serde_json::Value>,
    /// Mount one of your filesystems at a path in the machine (repeatable).
    /// The machine writes it until it stops; add `:ro` to only read it.
    /// Turns on networking.
    #[arg(
        long = "fs",
        value_name = "NAME:/PATH[:ro]",
        value_parser = filesystem_mount,
        conflicts_with_all = ["branchable", "allow_cidr", "allow_host"]
    )]
    pub filesystems: Vec<serde_json::Value>,
    /// Artifact reference, e.g. `myapp:v1` or
    /// `registry.smolmachines.com/library/alpine:latest`.
    #[arg(value_name = "REFERENCE")]
    pub reference: Option<String>,

    /// Deprecated alias — pass the reference positionally instead. `--image`
    /// is accepted too: it is what `smol run -I` and most docs and agents use.
    #[arg(
        short = 'r',
        long = "ref",
        alias = "image",
        value_name = "REFERENCE",
        conflicts_with = "reference",
        hide = true
    )]
    pub ref_flag: Option<String>,

    /// Machine name (default: derived from the artifact, e.g. `alpine`). Set a
    /// distinct name to run several machines from the same image.
    #[arg(short = 'n', long, value_name = "NAME")]
    pub name: Option<String>,

    /// Publish this guest port and wait for it to accept connections before
    /// reporting the deployment ready.
    ///
    /// Opt-in on purpose. Readiness for a machine with a published port means
    /// that port is serving, so defaulting to one made every deployment whose
    /// app does not listen there — any non-web image — wait out the full
    /// readiness timeout and then report a healthy machine as unconfirmed.
    #[arg(long)]
    pub port: Option<u16>,

    /// Number of vCPUs
    #[arg(long, default_value = "1")]
    pub cpus: u8,

    /// Memory in MiB
    #[arg(long, default_value = "512")]
    pub memory: u32,

    /// Enable outbound networking
    #[arg(long)]
    pub network: bool,

    /// Disk durability: `full` (default), a guest fsync waits for the host's
    /// disk; `deferred`, guest writes reach the host's disk on the host's
    /// schedule, so database commits and other fsync-heavy work run far faster
    /// and a host crash can lose the most recent writes.
    #[arg(long = "disk-durability", value_enum, value_name = "MODE")]
    pub disk_durability: Option<smolvm::data::resources::DiskDurability>,

    /// Make the machine branchable (copy-on-write memory and disks) so
    /// `smol machine branch --cloud` can fork it. Branchability is decided
    /// when the machine is created and cannot be turned on later.
    #[arg(long = "branchable", visible_alias = "forkable")]
    pub branchable: bool,

    /// Scope egress to these CIDR ranges (repeatable). Implies `--network`;
    /// the machine can reach only the listed CIDRs (plus any `--allow-host`).
    #[arg(long = "allow-cidr", value_name = "CIDR")]
    pub allow_cidr: Vec<String>,

    /// Scope egress to these hostnames and their subdomains (repeatable).
    /// Implies `--network`; the machine can reach only the listed hosts
    /// (plus any `--allow-cidr`). Example: `--allow-host api.anthropic.com`.
    #[arg(long = "allow-host", value_name = "HOSTNAME")]
    pub allow_host: Vec<String>,

    /// Let ANY signed-in smolmachines user reach the app's URL. Without
    /// `--public` the URL works only for you, the owner. Either way the app sits
    /// behind a smolmachines login — it is never reachable anonymously.
    #[arg(long)]
    pub public: bool,

    /// Push a local .smolmachine file before deploying
    #[arg(short = 'f', long, value_name = "PATH")]
    pub file: Option<PathBuf>,

    /// Set an environment variable in the deployed machine (KEY=VALUE, repeatable)
    #[arg(short = 'e', long = "env", value_name = "KEY=VALUE")]
    pub env: Vec<String>,

    /// Inject a secret from a host env var (GUEST_VAR=HOST_VAR), resolved on the
    /// host at deploy time; the value is set in the machine, never persisted to
    /// disk on the host (repeatable)
    #[arg(long = "secret-env", value_name = "GUEST_VAR=HOST_VAR")]
    pub secret_env: Vec<String>,

    /// Inject a secret from a host file (GUEST_VAR=/abs/path), resolved on the
    /// host at deploy time (repeatable)
    #[arg(long = "secret-file", value_name = "GUEST_VAR=/abs/path")]
    pub secret_file: Vec<String>,

    /// Command to run on start, overriding the source image's own entrypoint/cmd
    /// so an off-the-shelf image can be told what to serve (e.g.
    /// `--command "python3 -m http.server 8080"`). Shell-split into argv.
    #[arg(long, value_name = "CMD")]
    pub command: Option<String>,
}

/// `NAME:/PATH[:ro]` as the API takes it.
fn filesystem_mount(spec: &str) -> Result<serde_json::Value, String> {
    let (rest, readonly) = match spec.strip_suffix(":ro") {
        Some(rest) => (rest, true),
        None => (spec, false),
    };
    let (name, path) = rest
        .split_once(':')
        .filter(|(_, path)| path.len() > 1 && path.starts_with('/'))
        .ok_or("say where in the machine to mount it, e.g. work:/work")?;
    smol_cloud::filesystem::validate(name)
        .map_err(|e| format!("'{name}' is not a filesystem name. {e}"))?;
    if path[1..]
        .trim_end_matches('/')
        .split('/')
        .any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(format!("'{path}' is not a plain absolute path"));
    }
    Ok(serde_json::json!({
        "source": format!("fs://{name}"),
        "mountPath": path.trim_end_matches('/'),
        "readonly": readonly,
    }))
}

/// Sync-resolved inputs for the push step. Resolved outside the runtime so
/// the silent-refresh path inside `build_registry_client` is free to run its
/// own `block_on` without nesting under our outer runtime.
struct PushInputs {
    client: smolvm_registry::RegistryClient,
    reference: smolvm::registry::Reference,
    /// Tenant-namespaced repo for the push (e.g. `tenants/<id>/doom`). The
    /// registry token only grants the caller's own namespace, so a bare repo
    /// must be scoped exactly as `smol pack push` does — otherwise the push
    /// targets a path the token doesn't grant and 401s.
    repo: String,
}

impl DeployCmd {
    pub fn run(self) -> anyhow::Result<()> {
        let reference =
            super::common::require_ref(self.reference.as_deref(), self.ref_flag.as_deref())?
                .to_string();
        // Phase 1 (sync): resolve everything that might trigger a token refresh
        // BEFORE entering the tokio runtime. `build_registry_client` and
        // `cloud_client` may spawn their own runtime+block_on to refresh an
        // expired Auth0 token; doing that inside an active runtime panics with
        // "Cannot start a runtime from within a runtime".
        let push_inputs = if self.file.is_some() {
            let parsed = smolvm::registry::Reference::parse(&reference)
                .map_err(|e| anyhow::anyhow!("{}", e))?;
            let settings = smolvm::SmolSettings::load()?;
            let client = super::common::build_registry_client(
                &parsed.registry,
                &settings.machines,
                &settings.cloud,
            )?;
            let repo = super::common::namespaced_repo(
                &parsed.registry,
                &parsed.repository(),
                &settings.machines,
            );
            Some(PushInputs {
                client,
                reference: parsed,
                repo,
            })
        } else {
            None
        };
        let (http, cloud_config) = cloud::cloud_client()?;

        // Phase 2 (async): all I/O against the registry and smolfleet.
        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(self.run_async(push_inputs, http, cloud_config, reference))
    }

    async fn run_async(
        self,
        push_inputs: Option<PushInputs>,
        http: reqwest::Client,
        cloud_config: smolvm::settings::CloudSection,
        reference: String,
    ) -> anyhow::Result<()> {
        // If -f provided, push first then deploy
        if let (Some(ref file), Some(inputs)) = (&self.file, push_inputs) {
            let tag = inputs.reference.tag.as_deref().unwrap_or("latest");
            eprintln!("Pushing {} to {}:{}...", file.display(), inputs.repo, tag);
            smolvm_registry::push(&inputs.client, &inputs.repo, tag, file).await?;
            eprintln!("Pushed.");
        }

        let endpoint = cloud_config.endpoint()?;

        // Derive a valid machine name from the reference's repository (its last
        // path segment). The naive `split(':')` breaks on a `host:port/repo`
        // registry reference — it would yield the host (e.g. "127.0.0.1"),
        // which the server rejects for containing '.'.
        let parsed_ref = smolvm::registry::Reference::parse(&reference)
            .map_err(|e| anyhow::anyhow!("invalid reference: {}", e))?;
        let repo = parsed_ref.repository();
        // Name: explicit --name wins; otherwise derive from the artifact repo.
        let derived = repo.rsplit('/').next().unwrap_or(repo.as_str());
        let name = self.name.as_deref().map(str::trim).unwrap_or(derived);
        if name.is_empty() {
            anyhow::bail!("machine name cannot be empty");
        }
        super::common::validate_machine_name(name)?;
        let network = if !self.allow_cidr.is_empty() || !self.allow_host.is_empty() {
            serde_json::json!({"mode": "allowCidrs", "cidrs": self.allow_cidr, "hosts": self.allow_host})
        } else if self.network || !self.filesystems.is_empty() {
            serde_json::json!({"mode": "open"})
        } else {
            serde_json::json!({"mode": "blocked"})
        };

        // Decide the source kind. A `.smolmachine` artifact is either pushed from
        // a local file (`-f`) or referenced from the smolmachines artifact
        // registry; anything else is a plain OCI container image. This matters:
        // labelling an OCI image as a `.smolmachine` makes the control plane mint
        // a smolmachines pull token that the node then sends as a Bearer
        // credential to the image registry's token service (e.g. docker.io),
        // which rejects it ("unsupported authentication scheme: Bearer"). An
        // `image` source is pulled by the node with its image-registry
        // credentials instead.
        let is_smolmachine =
            self.file.is_some() || parsed_ref.registry == smolvm::registry::SMOLMACHINES_REGISTRY;
        let source = if is_smolmachine {
            // A `.smolmachine` is single-arch; declare its arch so the control
            // plane never schedules it onto a mismatched node. Read it from the
            // local artifact's manifest (`platform` is e.g. "linux/arm64") when
            // `-f` was given; otherwise leave it unset (no constraint).
            let mut source = serde_json::json!({
                "type": "smolmachine",
                "reference": reference,
            });
            if let Some(file) = &self.file {
                let sidecar = smolvm_pack::sidecar_path_for(file);
                let path = if sidecar.exists() {
                    sidecar
                } else {
                    file.clone()
                };
                if let Ok(manifest) = smolvm_pack::read_manifest_from_sidecar(&path) {
                    let arch = manifest
                        .platform
                        .rsplit('/')
                        .next()
                        .unwrap_or(&manifest.platform);
                    source["arch"] = serde_json::json!(arch);
                }
            }
            source
        } else {
            serde_json::json!({
                "type": "image",
                "reference": reference,
            })
        };

        // Machine env: plain --env plus host-resolved --secret-env/--secret-file.
        // Resolved on the host at deploy time; secret values are set in the
        // machine but never written to the host disk.
        let mut env_pairs = smolvm::util::parse_env_list(&self.env);
        env_pairs.extend(crate::commands::common::resolve_cli_secrets(
            &self.secret_env,
            &self.secret_file,
        )?);
        let env: std::collections::BTreeMap<String, String> = env_pairs.into_iter().collect();

        let mut body = serde_json::json!({
            "name": name,
            "source": source,
            "resources": {
                "cpus": self.cpus,
                "memoryMb": self.memory,
            },
            "network": network,
            "env": env,
            "public": self.public,
        });
        if !self.filesystems.is_empty() {
            body["remoteMounts"] = serde_json::json!(self.filesystems);
        }
        if let Some(mount) = self.volume {
            body["mounts"] = serde_json::json!([mount]);
        }
        // Publish the service port only when asked. Send just the guest port; the
        // control plane allocates the node host port. The app's URL always requires
        // a smolmachines login: owner-only by default, any signed-in user when
        // `--public` is set (never anonymous).
        if let Some(port) = self.port {
            body["ports"] = serde_json::json!([{ "port": port }]);
        }
        // Only sent when asked: a branchable machine backs its guest RAM with a
        // memfd and keeps a control socket, which an ordinary deploy does not
        // need. Same field name the fork request uses.
        if self.branchable {
            body["branchable"] = serde_json::json!(true);
        }
        if let Some(durability) = self.disk_durability {
            body["resources"]["diskDurability"] = serde_json::json!(durability);
        }
        // Optional command override, shell-split into argv. Omitted when unset so
        // the machine runs the source image's/artifact's own entrypoint (default).
        if let Some(cmd) = &self.command {
            body["command"] = serde_json::json!(split_command(cmd));
        }

        eprintln!("Deploying {} to {}...", reference, endpoint);

        let resp = http
            .post(format!("{}/v1/machines", endpoint))
            .json(&body)
            .send()
            .await?;

        let resp = cloud::check_response(resp, "deploy").await?;

        let machine: cloud::CloudMachine = resp.json().await?;

        eprintln!(
            "Created: {} (id: {})",
            machine.name.as_deref().unwrap_or("-"),
            machine.id
        );
        eprintln!("Starting {}...", machine.id);

        let start_resp = http
            .post(format!("{}/v1/machines/{}/start", endpoint, machine.id))
            .timeout(std::time::Duration::from_secs(
                super::common::HTTP_LONG_OPERATION_TIMEOUT_SECS,
            ))
            .send()
            .await?;

        if !start_resp.status().is_success() {
            let status = start_resp.status();
            let text = start_resp.text().await.unwrap_or_default();
            // Roll back the just-created machine so a failed deploy doesn't leave
            // a leaked `error`-state machine behind for the user to clean up.
            let _ = http
                .delete(format!("{}/v1/machines/{}", endpoint, machine.id))
                .send()
                .await;
            // A bare single-segment name resolves to the caller's own registry
            // namespace; if it wasn't found there, point at the public form.
            let not_found = status == reqwest::StatusCode::NOT_FOUND
                || text.to_lowercase().contains("not found");
            let hint = if not_found && is_smolmachine && !reference.contains('/') {
                format!(
                    "\nhint: '{reference}' was looked up in your own registry namespace. \
                     For a public image, use 'library/{reference}' (or a full reference \
                     like 'docker.io/library/{reference}')."
                )
            } else {
                String::new()
            };
            anyhow::bail!("deploy failed: {}{hint}", smol_cloud::body_sentence(&text));
        }

        let started: cloud::CloudMachine = start_resp.json().await?;
        if started.state == "started" {
            eprintln!(
                "VM launched: {} (id: {}, state: started)",
                machine.name.as_deref().unwrap_or("-"),
                machine.id,
            );
        } else {
            eprintln!(
                "Start accepted: {} (id: {}, state: {})",
                machine.name.as_deref().unwrap_or("-"),
                machine.id,
                started.state
            );
        }
        // `started` only confirms that the VM process launched. Poll the control
        // plane's readiness signal. With a published port the control plane only
        // reports ready once that port accepts connections, so the URL is worth
        // waiting for; without one, the agent answering is the whole contract and
        // waiting for a URL that will never arrive would hang every deployment.
        let wants_url = self.port.is_some();
        let mut ready = started.ready == Some(true);
        let mut url = started.url.clone();
        let mut last_state = started.state.clone();
        if !ready || (wants_url && url.is_none()) {
            eprintln!(
                "{}",
                match self.port {
                    Some(p) => format!("Waiting until ready (guest agent and port {p})..."),
                    None => "Waiting until ready (guest agent)...".to_string(),
                }
            );
            // Machines answer in about a second, so poll quickly at first and back
            // off; a flat two-second tick spent most of its budget on quantisation.
            let mut delay = std::time::Duration::from_millis(250);
            for _ in 0..30 {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(std::time::Duration::from_secs(2));
                let Ok(resp) = http
                    .get(format!("{}/v1/machines/{}", endpoint, machine.id))
                    .send()
                    .await
                else {
                    continue;
                };
                if let Ok(m) = resp.json::<cloud::CloudMachine>().await {
                    last_state = m.state;
                    ready = m.ready == Some(true);
                    if m.url.is_some() {
                        url = m.url;
                    }
                    if ready && (!wants_url || url.is_some()) {
                        break;
                    }
                    if matches!(last_state.as_str(), "error" | "stopped" | "deleted") {
                        break;
                    }
                }
            }
        }
        if ready {
            eprintln!("Ready for work.");
        } else {
            eprintln!(
                "VM launched, but readiness was not confirmed (state: {}).{} \
                 Wait for ready=true before exec, connect, or expecting the app to respond.",
                last_state,
                match self.port {
                    // The likeliest cause by far, and the one worth naming: the
                    // machine is up but nothing is listening where we were told.
                    Some(p) => format!(" Nothing is accepting connections on port {p} yet."),
                    None => String::new(),
                }
            );
        }
        match url.as_deref() {
            Some(url) => {
                println!("{url}");
                if self.public {
                    eprintln!(
                        "Reachable by ANY signed-in smolmachines user — send your token as \
                         `Authorization: Bearer <smolmachines-token>`. Never anonymous."
                    );
                } else {
                    eprintln!(
                        "Reachable with YOUR smolmachines login only (owner-scoped) — send your token \
                         as `Authorization: Bearer <smolmachines-token>`. Re-deploy with `--public` \
                         to allow any smolmachines user."
                    );
                }
            }
            None => {
                let who = machine.name.as_deref().unwrap_or(&machine.id);
                // Without `--port` there is no URL to be waiting for, so saying one
                // is on its way would send people back to `ls` for nothing.
                match self.port {
                    Some(_) => eprintln!(
                        "No URL yet (the port may still be starting) — check `smol machine ls`. \
                         Reach it meanwhile with `smol machine exec --cloud --name {who}` / \
                         `smol machine shell --cloud --name {who}`."
                    ),
                    None => eprintln!(
                        "No port published — pass `--port <PORT>` to expose one. \
                         Use `smol machine exec --cloud --name {who}` / \
                         `smol machine shell --cloud --name {who}`."
                    ),
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        deploy: super::DeployCmd,
    }

    // The console quickstart and most docs wrote `--image`; it must keep working
    // alongside the positional reference.
    #[test]
    fn deploy_accepts_image_ref_and_positional_forms() {
        for argv in [
            &["smol", "--image", "library/alpine"][..],
            &["smol", "--ref", "library/alpine"],
            &["smol", "library/alpine"],
        ] {
            let cli = Cli::try_parse_from(argv).unwrap();
            let reference = cli.deploy.reference.or(cli.deploy.ref_flag);
            assert_eq!(reference.as_deref(), Some("library/alpine"), "{argv:?}");
        }
        assert!(Cli::try_parse_from(["smol", "--image", "a", "b"]).is_err());
    }

    #[test]
    fn a_filesystem_mount_names_a_filesystem_and_an_absolute_path() {
        let mount = |spec| super::filesystem_mount(spec);
        assert_eq!(
            mount("work:/home/me/work/").unwrap(),
            serde_json::json!({"source": "fs://work", "mountPath": "/home/me/work", "readonly": false})
        );
        assert_eq!(mount("work:/w:ro").unwrap()["readonly"], true);
        for bad in [
            "work",
            "work:",
            "work:/",
            "work:w",
            "work:/a/../b",
            "work:/a//b",
            "W!:/w",
            ":/w",
        ] {
            assert!(mount(bad).is_err(), "{bad}");
        }
        let args = ["smol", "alpine", "--fs", "a:/a", "--fs", "b:/b:ro"];
        assert_eq!(
            Cli::try_parse_from(args).unwrap().deploy.filesystems.len(),
            2
        );
        let limited = ["smol", "alpine", "--fs", "a:/a", "--allow-host", "x.com"];
        assert!(Cli::try_parse_from(limited).is_err());
    }
}
