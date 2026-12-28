//! smol cloud, over the shared [`smol_cloud`] client.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{mpsc, Mutex};
use std::thread;
use std::time::Duration;

use smol_cloud::blocking::{Client, StreamCancel, StreamEvent, REQUEST_TIMEOUT};
use smol_cloud::types as wire;

use super::{unsupported, ReadyOptions, Transport};
use crate::connect::Target;
use crate::error::{Error, ErrorKind, Result};
use crate::exec::{ExecEvent, ExecOptions, ExecResult, ExecStream, KillHandle};
use crate::machine::{
    BranchOptions, Checkpoint, CheckpointOptions, CloudCheckpoint, CostBreakdown, ImageInfo,
    MachineResources, MachineState, PortEndpoint, Resize, ShareLink, UsageReport, UsageTotals,
};

/// Slack over a command's own timeout, covering the round trip, so the client
/// never gives up before the server has had its chance.
const EXEC_TIMEOUT_HEADROOM: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub(crate) struct CloudTransport {
    client: Client,
    name: String,
    id: String,
    /// Users this control plane has been shown to apply (see `ensure_user`).
    verified_users: Mutex<HashSet<String>>,
}

impl CloudTransport {
    pub(crate) fn new(client: Client, name: impl Into<String>, id: impl Into<String>) -> Self {
        Self {
            client,
            name: name.into(),
            id: id.into(),
            verified_users: Mutex::new(HashSet::new()),
        }
    }

    fn from_machine(client: Client, machine: wire::Machine) -> Self {
        let name = machine.display_name().to_string();
        Self::new(client, name, machine.id)
    }

    fn command(command: Vec<String>, options: &ExecOptions) -> wire::Command {
        wire::Command {
            command,
            env: options.env.iter().cloned().collect(),
            cwd: options.workdir.clone(),
            // Whole seconds, rounded up: rounding down would turn a sub-second
            // timeout into zero and cut every other one short.
            timeout_seconds: options
                .timeout
                .map(|t| t.as_nanos().div_ceil(1_000_000_000) as u64),
            user: options.user.clone(),
            background: options.background,
            stdin: options.stdin_text.clone(),
        }
    }

    /// Check, once per user, that this control plane applies a per-command
    /// user before running anything as one.
    ///
    /// A control plane that predates the field ignores it and runs the command
    /// as the image's default account, which for a sandbox is the dangerous
    /// direction to fail in. The ones that support it echo the user back, so a
    /// harmless `true` proves it before the real command runs; a stream has no
    /// response body to carry the echo, so this is its only check.
    fn ensure_user(&self, user: &str) -> Result<()> {
        if lock(&self.verified_users).contains(user) {
            return Ok(());
        }
        let probe = wire::Command {
            command: vec!["true".to_string()],
            timeout_seconds: Some(REQUEST_TIMEOUT.as_secs()),
            user: Some(user.to_string()),
            ..Default::default()
        };
        let output = self.client.exec(&self.id, &probe, REQUEST_TIMEOUT)?;
        check_user_echo(&output, user)?;
        lock(&self.verified_users).insert(user.to_string());
        Ok(())
    }

    /// A command may legitimately outlive the default request window, so size
    /// the abort off the command's own timeout plus headroom — never below the
    /// default.
    fn exec_timeout(options: &ExecOptions) -> Duration {
        options
            .timeout
            .map(|t| (t + EXEC_TIMEOUT_HEADROOM).max(REQUEST_TIMEOUT))
            .unwrap_or(REQUEST_TIMEOUT)
    }

    fn ports(options: &BranchOptions) -> Vec<wire::Port> {
        options
            .ports
            .iter()
            .map(|port| wire::Port {
                port: port.guest,
                host_port: Some(port.host),
            })
            .collect()
    }
}

/// Refuse a response that does not echo the requested user: the control plane
/// ignored it, so the command ran (or would run) as someone else.
fn check_user_echo(output: &wire::CommandOutput, user: &str) -> Result<()> {
    if output.user.as_deref() == Some(user) {
        return Ok(());
    }
    Err(Error::new(
        ErrorKind::NotSupported,
        format!(
            "the control plane did not honor user \"{user}\": it predates per-command \
             users and would run the command as the image's default account"
        ),
    ))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Transport for CloudTransport {
    fn name(&self) -> &str {
        &self.name
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn target(&self) -> Target {
        Target::Cloud
    }

    fn state(&self) -> MachineState {
        self.client
            .machine(&self.id)
            .map(|machine| MachineState::parse(&machine.state))
            .unwrap_or(MachineState::Unknown)
    }

    fn is_running(&self) -> bool {
        matches!(self.state(), MachineState::Running | MachineState::Started)
    }

    fn pid(&self) -> Option<i32> {
        // A cloud machine's process lives on a node you do not own.
        None
    }

    fn ready(&self) -> Result<bool> {
        Ok(self.client.machine(&self.id)?.ready == Some(true))
    }

    fn wait_until_ready(&self, options: ReadyOptions) -> Result<()> {
        Ok(self
            .client
            .wait_until_ready(&self.id, options.timeout, options.interval)?)
    }

    fn start(&self) -> Result<()> {
        self.client.start_ready(&self.id)?;
        self.wait_until_ready(ReadyOptions::default())
    }

    fn start_branchable(&self) -> Result<()> {
        // Branchability is a create-time property the control plane persists;
        // this only asks the boot to use cloneable guest RAM.
        self.client.start_branchable_ready(&self.id)?;
        self.wait_until_ready(ReadyOptions::default())
    }

    fn stop(&self) -> Result<()> {
        Ok(self.client.stop(&self.id)?)
    }

    fn resize(&self, resize: &Resize) -> Result<MachineResources> {
        // A cloud machine has one disk, so its size is the storage disk.
        if resize.overlay_gib.is_some() {
            return Err(Error::new(
                ErrorKind::Config,
                "a cloud machine has a single disk; resize it with storage_gib, not overlay_gib",
            ));
        }
        let machine =
            self.client
                .resize(&self.id, resize.cpus, resize.memory_mib, resize.storage_gib)?;
        let resources = machine.resources.unwrap_or_default();
        Ok(MachineResources {
            cpus: resources.cpus.map(|c| c as u8).unwrap_or(1),
            memory_mib: resources.memory_mb.unwrap_or(0),
            storage_gib: resources.disk_gb.map(u64::from),
            overlay_gib: None,
        })
    }

    fn pause(&self) -> Result<()> {
        Ok(self.client.pause(&self.id)?)
    }

    fn resume(&self) -> Result<()> {
        self.client.resume_ready(&self.id)?;
        self.wait_until_ready(ReadyOptions::default())
    }

    fn resume_without_waiting(&self) -> Result<()> {
        Ok(self.client.resume(&self.id)?)
    }

    fn start_without_waiting(&self) -> Result<()> {
        Ok(self.client.start(&self.id, false)?)
    }

    fn info(&self) -> Result<serde_json::Value> {
        Ok(self.client.machine_record(&self.id)?)
    }

    fn logs(&self, tail: u32) -> Result<String> {
        Ok(self.client.logs(&self.id, tail)?)
    }

    fn export_artifact(&self) -> Result<serde_json::Value> {
        Ok(self.client.export(&self.id)?)
    }

    fn delete(&self) -> Result<()> {
        Ok(self.client.delete(&self.id)?)
    }

    fn exec(&self, command: Vec<String>, options: ExecOptions) -> Result<ExecResult> {
        if let Some(user) = &options.user {
            self.ensure_user(user)?;
        }
        let timeout = Self::exec_timeout(&options);
        let output = self
            .client
            .exec(&self.id, &Self::command(command, &options), timeout)?;
        if let Some(user) = &options.user {
            check_user_echo(&output, user)?;
        }
        let stdout = output.stdout_bytes();
        // A detached command reports its pid as `pid=<n>` on stdout.
        let pid = options
            .background
            .then(|| {
                String::from_utf8_lossy(&stdout)
                    .lines()
                    .find_map(|l| l.strip_prefix("pid=")?.trim().parse().ok())
            })
            .flatten();
        Ok(ExecResult {
            exit_code: output.exit_code.unwrap_or(0),
            stdout,
            stderr: output.stderr_bytes(),
            pid,
        })
    }

    fn exec_stream(&self, command: Vec<String>, options: ExecOptions) -> Result<ExecStream> {
        if options.needs_stream() {
            return Err(unsupported(
                "exec_stream() with a tty or stdin",
                "the cloud exec stream carries output only",
            ));
        }
        if let Some(user) = &options.user {
            self.ensure_user(user)?;
        }
        let cancel = StreamCancel::new();
        let events = self.client.exec_stream_cancellable(
            &self.id,
            &Self::command(command, &options),
            &cancel,
        )?;
        let (tx, rx) = mpsc::channel();
        // Drain on a worker so the caller sees each chunk as it arrives rather
        // than when the command ends.
        thread::spawn(move || {
            for event in events {
                let event = match event {
                    StreamEvent::Stdout(data) => ExecEvent::Stdout(data.into_bytes()),
                    StreamEvent::Stderr(data) => ExecEvent::Stderr(data.into_bytes()),
                    StreamEvent::Exit(code) => ExecEvent::Exit(code),
                    StreamEvent::Error(message) => ExecEvent::Error(message),
                };
                if tx.send(event).is_err() {
                    break;
                }
            }
        });
        let kill = KillHandle::new(move || cancel.cancel());
        Ok(ExecStream::new(rx, kill))
    }

    fn run(
        &self,
        _image: &str,
        _command: Vec<String>,
        _options: ExecOptions,
    ) -> Result<ExecResult> {
        Err(unsupported(
            "run(image, …)",
            "a cloud machine is created from its image; create one with that image and exec into it",
        ))
    }

    fn read_file(&self, path: &str) -> Result<Vec<u8>> {
        Ok(self.client.read_file(&self.id, path)?)
    }

    fn write_file(&self, path: &str, data: Vec<u8>, mode: Option<u32>) -> Result<()> {
        self.client.write_file(&self.id, path, &data)?;
        // The files route carries no mode, so apply one with chmod when asked —
        // writing a script the caller then runs is the usual reason.
        if let Some(mode) = mode {
            self.exec(
                vec!["chmod".to_string(), format!("{mode:o}"), path.to_string()],
                ExecOptions::new(),
            )?;
        }
        Ok(())
    }

    fn pull_image(&self, _image: &str) -> Result<ImageInfo> {
        Err(unsupported(
            "pull_image()",
            "a cloud machine has no image store of its own to pull into",
        ))
    }

    fn list_images(&self) -> Result<Vec<ImageInfo>> {
        Err(unsupported(
            "list_images()",
            "a cloud machine has no image store of its own to list",
        ))
    }

    fn sync(&self) -> Result<()> {
        Err(unsupported(
            "sync()",
            "a cloud machine carries no host-directory mounts to sync back",
        ))
    }

    fn host_port(&self, guest_port: u16) -> Result<Option<u16>> {
        Ok(self
            .client
            .machine(&self.id)?
            .ports
            .into_iter()
            .find(|port| port.port == guest_port)
            .and_then(|port| port.host_port))
    }

    fn guest_ports(&self) -> Result<Vec<u16>> {
        Ok(self
            .client
            .machine(&self.id)?
            .ports
            .into_iter()
            .map(|port| port.port)
            .collect())
    }

    fn endpoint(&self, port: u16, path: &str) -> Result<PortEndpoint> {
        // Reach a published port through the control plane's authenticated
        // bridge: no tunnel, nothing exposed publicly.
        let http_url = self.client.connect_url(&self.id, port, path);
        let ws_url = http_url
            .strip_prefix("https")
            .map(|rest| format!("wss{rest}"))
            .or_else(|| {
                http_url
                    .strip_prefix("http")
                    .map(|rest| format!("ws{rest}"))
            })
            .unwrap_or_else(|| http_url.clone());
        // The header outlives this call, so never hand out a lapsed session.
        self.client.credentials().renew_if_expiring()?;
        Ok(PortEndpoint {
            http_url,
            ws_url,
            headers: vec![(
                "authorization".to_string(),
                format!("Bearer {}", self.client.credentials().api_key()),
            )],
        })
    }

    fn tunnel_target(&self, port: u16) -> Result<crate::tunnel::Target> {
        self.client.credentials().renew_if_expiring()?;
        crate::tunnel::Target::cloud(
            self.client.credentials().base_url(),
            &self.id,
            port,
            &self.client.credentials().api_key(),
        )
    }

    fn url(&self) -> Result<Option<String>> {
        Ok(self.client.machine(&self.id)?.url)
    }

    fn checkpoint(&self, output: Option<&Path>, _options: CheckpointOptions) -> Result<Checkpoint> {
        if output.is_some() {
            return Err(Error::new(
                ErrorKind::Config,
                "a cloud capture is stored by the control plane, not written to a path; \
                 use the returned download URL to save an artifact",
            ));
        }
        Ok(Checkpoint::Cloud(self.client.checkpoint(&self.id)?.into()))
    }

    fn set_env(&self, env: &std::collections::BTreeMap<String, String>) -> Result<()> {
        Ok(self.client.set_env(&self.id, env)?)
    }

    fn set_labels(
        &self,
        labels: &std::collections::BTreeMap<String, Option<String>>,
    ) -> Result<()> {
        Ok(self.client.set_labels(&self.id, labels)?)
    }

    fn metrics(&self) -> Result<smol_cloud::types::MachineMetrics> {
        Ok(self.client.metrics(&self.id)?)
    }

    fn set_credentials(&self, credentials: &[crate::config::Credential]) -> Result<()> {
        if let Some(c) = credentials.iter().find(|c| !c.methods.is_empty()) {
            return Err(Error::new(
                ErrorKind::NotSupported,
                format!(
                    "credential \"{}\": methods are enforced on the local target only; \
                     omit them for a cloud machine",
                    c.name
                ),
            ));
        }
        // Values are stored for the account first, so the binding change can
        // hand a running machine the ones it now needs.
        for c in credentials {
            if let Some(value) = &c.value {
                self.client.set_credential(
                    &c.name,
                    &wire::SetCredential {
                        env_var: c.env_var.clone(),
                        hosts: c.hosts.clone(),
                        value: value.clone(),
                    },
                )?;
            }
        }
        let names: Vec<String> = credentials.iter().map(|c| c.name.clone()).collect();
        Ok(self.client.set_machine_credentials(&self.id, &names)?)
    }

    fn update_credential_values(
        &self,
        values: &std::collections::BTreeMap<String, String>,
    ) -> Result<()> {
        // A cloud value belongs to the account's credential of that name, so
        // it changes for every machine bound to it; running ones take it at once.
        if values.is_empty() {
            return Ok(());
        }
        let stored = self.client.stored_credentials()?;
        for (name, value) in values {
            let info = stored.iter().find(|c| &c.name == name).ok_or_else(|| {
                Error::new(
                    ErrorKind::Config,
                    format!("no stored credential \"{name}\"; bind it with set_credentials first"),
                )
            })?;
            self.client.set_credential(
                name,
                &wire::SetCredential {
                    env_var: info.env_var.clone(),
                    hosts: info.hosts.clone(),
                    value: value.clone(),
                },
            )?;
        }
        Ok(())
    }

    fn checkpoints(&self) -> Result<Vec<Checkpoint>> {
        Ok(self
            .client
            .checkpoints(&self.id)?
            .into_iter()
            .map(|info| Checkpoint::Cloud(info.into()))
            .collect())
    }

    fn branch(&self, name: &str, options: &BranchOptions) -> Result<Box<dyn Transport>> {
        let clone = self.client.branch(
            &self.id,
            name,
            &Self::ports(options),
            options.checkpointable,
            options.freeze_source,
        )?;
        let transport = CloudTransport::from_machine(self.client.clone(), clone);
        transport.wait_until_ready(ReadyOptions::default())?;
        Ok(Box::new(transport))
    }

    fn branch_batch(
        &self,
        names: &[String],
        options: &BranchOptions,
    ) -> Result<Vec<Box<dyn Transport>>> {
        let clones = self.client.branch_batch(
            &self.id,
            names,
            &Self::ports(options),
            options.freeze_source,
        )?;
        let mut transports: Vec<Box<dyn Transport>> = Vec::with_capacity(clones.len());
        for clone in clones {
            let transport = CloudTransport::from_machine(self.client.clone(), clone);
            transport.wait_until_ready(ReadyOptions::default())?;
            transports.push(Box::new(transport));
        }
        Ok(transports)
    }

    fn usage(&self) -> Result<UsageReport> {
        Ok(self.client.usage(&self.id)?.into())
    }

    fn delete_with_usage(&self) -> Result<UsageReport> {
        Ok(self.client.delete_with_usage(&self.id)?.into())
    }

    fn share(&self) -> Result<ShareLink> {
        let share = self.client.share(&self.id)?;
        Ok(ShareLink {
            token: share.token,
            url: share.url,
        })
    }

    fn unshare(&self) -> Result<()> {
        Ok(self.client.unshare(&self.id)?)
    }

    fn publish_cache_disk(&self) -> Result<smol_cloud::types::PublishedCacheDisk> {
        Ok(self.client.publish_cache_disk(&self.id)?)
    }
}

impl From<wire::Checkpoint> for CloudCheckpoint {
    fn from(info: wire::Checkpoint) -> Self {
        Self {
            id: info.id,
            machine_id: info.machine_id,
            status: info.status,
            size_bytes: info.size_bytes,
            arch: info.arch,
            created_at: info.created_at,
            download_url: info.download_url,
        }
    }
}

impl From<wire::Usage> for UsageReport {
    fn from(usage: wire::Usage) -> Self {
        Self {
            machine_id: usage.machine_id,
            from: usage.from,
            to: usage.to,
            usage: UsageTotals {
                total_uptime_seconds: usage.usage.total_uptime_seconds,
                cpu_hours: usage.usage.cpu_hours,
                memory_gb_hours: usage.usage.memory_gb_hours,
                disk_gb_hours: usage.usage.disk_gb_hours,
                egress_gb: usage.usage.egress_gb,
            },
            cost: CostBreakdown {
                cpu_micros: usage.cost.cpu_micros,
                memory_micros: usage.cost.memory_micros,
                disk_micros: usage.cost.disk_micros,
                egress_micros: usage.cost.egress_micros,
                base_micros: usage.cost.base_micros,
                total_micros: usage.cost.total_micros,
                amount_due_micros: usage.cost.amount_due_micros,
            },
        }
    }
}

/// Create a machine on the cloud and wait for it to be ready to do work.
///
/// A create that fails after the record exists deletes it before returning:
/// otherwise it leaks, and bills, as an orphan nobody is holding.
pub(crate) fn create(
    client: &Client,
    request: &wire::CreateMachine,
    branchable: bool,
    wait_for_ports: bool,
) -> Result<CloudTransport> {
    let created = client.create_machine(request)?;
    let transport = CloudTransport::from_machine(client.clone(), created);

    // The cloud may auto-start, and readiness is the real gate, so a failed
    // start is remembered rather than raised. It only surfaces if readiness
    // also fails — the machine record carries no error detail of its own.
    let start_error = match (wait_for_ports, branchable) {
        (true, true) => client.start_branchable_ready(&transport.id),
        (true, false) => client.start_ready(&transport.id),
        (false, _) => client.start(&transport.id, branchable),
    }
    .err();

    let ready = if wait_for_ports {
        transport.wait_until_ready(ReadyOptions::default())
    } else {
        wait_for_exec(&transport)
    };
    match ready {
        Ok(()) => Ok(transport),
        Err(error) => {
            let _ = transport.delete();
            Err(match start_error {
                Some(start_error) => Error::new(
                    error.kind(),
                    format!("{} (start failed: {start_error})", error.message()),
                ),
                None => error,
            })
        }
    }
}

fn wait_for_exec(transport: &CloudTransport) -> Result<()> {
    let deadline = std::time::Instant::now() + ReadyOptions::default().timeout;
    let command = CloudTransport::command(
        vec!["/bin/sh".into(), "-c".into(), "true".into()],
        &ExecOptions::new().timeout(Duration::from_secs(2)),
    );
    while let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) {
        match transport.client.exec(
            &transport.id,
            &command,
            remaining.min(Duration::from_secs(2)),
        ) {
            Ok(result) if result.exit_code == Some(0) => return Ok(()),
            Err(error) => {
                let error = Error::from(error);
                if matches!(error.kind(), ErrorKind::Unauthorized | ErrorKind::NotFound) {
                    return Err(error);
                }
            }
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(200).min(remaining));
    }
    Err(Error::new(
        ErrorKind::Timeout,
        "Guest exec did not become ready within 120 seconds",
    ))
}

/// Attach to an existing cloud machine by id or name.
pub(crate) fn connect(client: &Client, name_or_id: &str) -> Result<CloudTransport> {
    let id = client.resolve_id(name_or_id)?;
    let machine = client.machine(&id)?;
    Ok(CloudTransport::from_machine(client.clone(), machine))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exec_timeout_never_shortens_the_default_request_window() {
        assert_eq!(
            CloudTransport::exec_timeout(&ExecOptions::new()),
            REQUEST_TIMEOUT
        );
        // A short command gets its own timeout plus headroom, which is already
        // past the default, so the default never truncates it.
        let brief = ExecOptions::new().timeout(Duration::from_secs(1));
        assert_eq!(
            CloudTransport::exec_timeout(&brief),
            Duration::from_secs(31)
        );
        // A long one gets its own timeout plus headroom.
        let long = ExecOptions::new().timeout(Duration::from_secs(600));
        assert_eq!(
            CloudTransport::exec_timeout(&long),
            Duration::from_secs(630)
        );
    }
}
