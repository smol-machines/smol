//! `smol machine move` — move a running local machine to Smol Cloud.

use clap::Args;
use std::time::Duration;

#[derive(Args, Debug)]
pub struct MoveCmd {
    /// Running local machine to move.
    #[arg(short = 'n', long = "name")]
    pub machine: String,

    /// Name for the cloud machine (default: the local name).
    #[arg(long = "as", value_name = "NAME")]
    pub cloud_name: Option<String>,

    /// Request open outbound access for the cloud machine (default: open if the
    /// local machine has outbound access, else blocked). A machine that limits
    /// its outbound access needs this or `--no-net`: a move does not carry the
    /// limit over.
    #[arg(long, conflicts_with = "no_net")]
    pub net: bool,

    /// Request a blocked network for the cloud machine.
    #[arg(long)]
    pub no_net: bool,

    /// Keep the local machine running; the cloud gets a copy as of now.
    #[arg(long)]
    pub keep_local: bool,
}

impl MoveCmd {
    pub fn run(self) -> anyhow::Result<()> {
        let runtime = smolvm::embedded::EmbeddedRuntime::new()?;
        let name = self.machine.as_str();
        let cloud_name = self.cloud_name.clone().unwrap_or_else(|| name.to_string());
        let record = runtime
            .list_machines()?
            .into_iter()
            .find(|record| record.name == name)
            .ok_or_else(|| anyhow::anyhow!("no local machine named '{name}'"))?;

        if !self.net && !self.no_net && limits_outbound(&record) {
            anyhow::bail!(
                "'{name}' limits its outbound access, and a move does not carry that limit \
                 over; pass `--net` to request open outbound access for the cloud machine, or \
                 `--no-net` to request a blocked network. '{name}' is unchanged here"
            );
        }

        // Refuse a taken name before touching the machine: finding it after
        // pausing and uploading wastes the upload and stops the work.
        let client = super::cloud::cloud_api()?;
        if client
            .machines()?
            .iter()
            .any(|machine| machine.name.as_deref() == Some(cloud_name.as_str()))
        {
            anyhow::bail!(
                "a cloud machine named '{cloud_name}' already exists; pick another name with \
                 `--as <name>`, or remove it with `smol machine rm --name cloud/{cloud_name}`"
            );
        }

        #[cfg(not(unix))]
        let moves_disks = false;
        #[cfg(unix)]
        let moves_disks = {
            let mounts = smolvm::mighty_volume::recorded_mounts(&smolvm::agent::vm_data_dir(name))?;
            if !self.keep_local {
                for mount in &mounts {
                    mount.volume.check_handoff()?;
                }
            }
            let names: Vec<_> = mounts.iter().map(|m| m.volume.name.as_str()).collect();
            client
                .check_handoff(&names, !self.keep_local)
                .map_err(|e| {
                    anyhow::anyhow!(
                        "cannot move the attached disks: {e}. The local machine is unchanged."
                    )
                })?;
            !self.keep_local && !names.is_empty()
        };

        // The checkpoint the cloud resumes. Moving pauses the local machine
        // at that exact point, so nothing it does afterwards is lost and a
        // failed move can resume it right where it was. A copy captures it
        // while it keeps running.
        let staged = tempfile::Builder::new().prefix("smol-move-").tempdir()?;
        let artifact = staged.path().join("move.smolcheckpoint");
        if self.keep_local {
            eprintln!("Checkpointing '{name}'...");
            let options = smolvm::portable_checkpoint::CaptureOptions {
                rootfs_dir: Some(smolvm::agent::AgentManager::default_rootfs_path()?),
                ..Default::default()
            };
            runtime.checkpoint_machine(name, &artifact, &options)?;
        } else {
            eprintln!("Pausing '{name}' and saving its execution...");
            runtime.pause_machine(name)?;
        }

        let moved = (|| {
            if !self.keep_local {
                runtime.export_paused_checkpoint(name, &artifact)?;
            }
            let net = if self.net {
                true
            } else if self.no_net {
                false
            } else {
                had_network(&artifact)
            };
            let image = cloud_image(&record);
            upload_and_resume(&client, &artifact, name, image.as_deref(), &cloud_name, net)
        })();
        let (checkpoint_id, machine_id) = match moved {
            Ok(ids) => ids,
            Err(error) if moves_disks => {
                anyhow::bail!("{error:#}\nThe local machine is paused. Check whether the cloud machine took its disks before resuming here. A stale pause cannot be resumed.");
            }
            Err(error) if !self.keep_local => {
                anyhow::bail!(
                    "{error:#}\n'{name}' is paused locally with its execution saved; \
                     `smol machine resume --name {name}` continues it on this computer"
                );
            }
            Err(error) => return Err(error),
        };
        drop(staged);
        println!(
            "Moved '{name}' to Smol Cloud as '{cloud_name}' ({machine_id}), from checkpoint {checkpoint_id}"
        );
        if self.keep_local {
            println!("'{name}' is still running here; the cloud copy is cloud/{cloud_name}.");
        } else {
            super::moved::record(name, &cloud_name, &machine_id)?;
            if moves_disks {
                println!("Commands on '{name}' now reach cloud/{cloud_name}. Its disks moved with it. The old local pause cannot be resumed.");
                return Ok(());
            }
            println!(
                "Commands on '{name}' now reach the cloud machine. The paused copy here is \
                 'local/{name}': `smol machine resume --name {name}` runs it here again, \
                 `smol machine rm --name {name}` removes it."
            );
        }
        Ok(())
    }
}

/// Upload a checkpoint file and resume it as a running cloud machine.
/// Returns the checkpoint and machine ids.
fn upload_and_resume(
    client: &smol_cloud::blocking::Client,
    artifact: &std::path::Path,
    name: &str,
    image: Option<&str>,
    cloud_name: &str,
    net: bool,
) -> anyhow::Result<(String, String)> {
    let checkpoint = super::cloud::upload_checkpoint_named(artifact, &format!("'{name}'"), image)?;
    let network = smol_cloud::types::Network {
        mode: Some(if net { "open" } else { "blocked" }.to_string()),
        cidrs: Vec::new(),
        hosts: Vec::new(),
    };
    eprintln!("Resuming it in the cloud as '{cloud_name}'...");
    let machine = client.restore_checkpoint_with_network(&checkpoint.id, cloud_name, &network)?;
    // The work is paused until this returns, so ask the control plane to
    // answer once the machine is ready rather than polling for it.
    let started = client.start_ready(&machine.id).and_then(|()| {
        client.wait_until_ready(
            &machine.id,
            Duration::from_secs(10 * 60),
            Duration::from_millis(250),
        )
    });
    if let Err(error) = started {
        // The work is still saved here; a cloud machine that never resumed
        // would only hold the name and block the next attempt.
        if let Err(cleanup) = client.delete(&machine.id) {
            eprintln!("could not remove the failed cloud machine '{cloud_name}': {cleanup}");
        }
        return Err(error.into());
    }
    Ok((checkpoint.id, machine.id))
}

/// The image to name to the cloud, chosen as a checkpoint records it: a machine
/// whose image the host fetched boots a `local:` copy, so its registry origin
/// is named instead.
fn cloud_image(record: &smolvm::config::VmRecord) -> Option<String> {
    record
        .host_fetched_origin()
        .or_else(|| record.image.clone())
        .filter(|image| registry_image(image))
}

/// Whether the cloud can pull `image`: a registry reference, not a local
/// archive, rootfs directory or resolved local source.
fn registry_image(image: &str) -> bool {
    use smolvm::data::image_source::{classify, is_local_ref, ImageSource};
    !is_local_ref(image) && matches!(classify(image), ImageSource::Registry(_))
}

/// Whether `record` has a network with less than open outbound access, which the
/// `open` or `blocked` a move requests cannot describe.
fn limits_outbound(record: &smolvm::config::VmRecord) -> bool {
    use smolvm_protocol::RuleAction;
    let plan = record.launch_network_plan();
    // An empty allow list denies everything, so its presence is the limit.
    record.allowed_cidrs.is_some()
        || record.dns_filter_hosts.is_some()
        || record.block_private.is_some()
        || record
            .egress_rules
            .iter()
            .any(|rule| rule.action != RuleAction::Allow)
        // Published ports without `--net` accept connections but open none.
        || (plan.has_network() && !plan.outbound)
}

/// Whether the checkpointed machine had network access, from its manifest.
fn had_network(artifact: &std::path::Path) -> bool {
    smolvm_pack::packer::read_manifest_from_sidecar(artifact)
        .ok()
        .and_then(|manifest| manifest.checkpoint)
        .and_then(|checkpoint| checkpoint.network)
        .is_some_and(|network| network.enabled)
}

#[cfg(test)]
mod tests {
    use super::{cloud_image, limits_outbound, registry_image};
    use smolvm::config::VmRecord;
    use smolvm_protocol::{EgressRule, RuleAction};

    #[test]
    fn only_registry_images_are_named_to_the_cloud() {
        for image in ["alpine", "python:3.12-alpine", "ghcr.io/org/app@sha256:ab"] {
            assert!(registry_image(image), "{image}");
        }
        for image in [
            "-",
            "./app.tar",
            "../rootfs/",
            "/abs/img.tgz",
            "img.tar.gz",
            "local:fb22a65e",
            "local-dir:/srv/rootfs",
        ] {
            assert!(!registry_image(image), "{image}");
        }
    }

    // A machine with no network boots a copy the host fetched; naming that copy
    // made the cloud refuse every move of such a machine.
    #[test]
    fn a_host_fetched_image_is_named_by_its_registry_origin() {
        let mut record = VmRecord::new("m".into(), 1, 512, vec![], vec![], false);
        record.image = Some("alpine:latest".into());
        assert_eq!(cloud_image(&record).as_deref(), Some("alpine:latest"));
        record.pin_host_fetched_image("local:fb22a65e".into(), "sha256:aa".into());
        assert_eq!(
            cloud_image(&record).as_deref(),
            Some("alpine:latest@sha256:aa")
        );
        record.image = Some("local:fb22a65e".into());
        record.image_origin = Some("./app.tar".into());
        assert_eq!(cloud_image(&record), None);
    }

    // A limit missed here moves to a cloud machine requested as open.
    #[test]
    fn a_limit_on_outbound_access_is_seen_before_a_move() {
        let machine = |network: bool, ports: &[(u16, u16)]| {
            VmRecord::new("m".into(), 1, 512, vec![], ports.to_vec(), network)
        };
        let open_but = |change: &dyn Fn(&mut VmRecord)| {
            let mut record = machine(true, &[]);
            change(&mut record);
            record
        };
        let rule = |action| EgressRule {
            transport: None,
            cidr: Some("192.0.2.0/24".into()),
            ports: None,
            action,
        };
        for (limit, record) in [
            (
                "CIDRs",
                open_but(&|r| r.allowed_cidrs = Some(vec!["10.0.0.0/8".into()])),
            ),
            ("deny all", open_but(&|r| r.allowed_cidrs = Some(vec![]))),
            (
                "hosts",
                open_but(&|r| r.dns_filter_hosts = Some(vec!["example.com".into()])),
            ),
            (
                "private ranges",
                open_but(&|r| r.block_private = Some(vec![])),
            ),
            (
                "denied CIDR",
                open_but(&|r| r.egress_rules = vec![rule(RuleAction::Deny)]),
            ),
            ("published ports only", machine(false, &[(8080, 80)])),
        ] {
            assert!(limits_outbound(&record), "{limit}");
        }
        for (network, record) in [
            ("none", machine(false, &[])),
            ("open", machine(true, &[(8080, 80)])),
            (
                "open, UDP allow",
                open_but(&|r| r.egress_rules = vec![rule(RuleAction::Allow)]),
            ),
        ] {
            assert!(!limits_outbound(&record), "{network}");
        }
    }
}
