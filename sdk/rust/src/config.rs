//! Describing a machine before it exists.
//!
//! [`MachineConfig`] is a plain struct with a builder in front of it, so simple
//! cases stay one chained expression and complex ones can still be assembled
//! field by field and reused.

use crate::error::{Error, ErrorKind, Result};

/// A credential the workload uses without ever seeing it, like the CLI's
/// `--credential`. The guest variable `env_var` holds a placeholder; the real
/// value is substituted only in the headers of HTTPS requests to `hosts`, so no
/// other destination can receive it.
#[derive(Clone, PartialEq, Eq)]
pub struct Credential {
    /// Binding name: 1-64 lowercase letters, digits, `-` and `_`. On the cloud
    /// it names the credential stored for your account.
    pub name: String,
    /// Guest environment variable that holds the placeholder.
    pub env_var: String,
    /// Exact host names the value may be sent to. No wildcards.
    pub hosts: Vec<String>,
    /// The real value. Locally it reaches only the engine processes this SDK
    /// runs; when unset, this process's own `env_var` is read at each start.
    /// On the cloud it is stored sealed under `name`; when unset, the
    /// credential already stored under `name` is used.
    pub value: Option<String>,
    /// HTTP methods the value may be used with. Every method when empty.
    /// Local only.
    pub methods: Vec<String>,
}

impl Credential {
    /// Bind `name` to `env_var` for these hosts.
    pub fn new<I, S>(name: impl Into<String>, env_var: impl Into<String>, hosts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            name: name.into(),
            env_var: env_var.into(),
            hosts: hosts.into_iter().map(Into::into).collect(),
            value: None,
            methods: Vec::new(),
        }
    }

    /// Supply the value rather than reading it from this process's environment.
    pub fn value(mut self, value: impl Into<String>) -> Self {
        self.value = Some(value.into());
        self
    }

    /// Allow only these HTTP methods, e.g. `["GET", "HEAD"]` for a read-only token.
    pub fn methods<I, S>(mut self, methods: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.methods = methods.into_iter().map(Into::into).collect();
        self
    }
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential")
            .field("name", &self.name)
            .field("env_var", &self.env_var)
            .field("hosts", &self.hosts)
            .field("value", &self.value.as_ref().map(|_| "<redacted>"))
            .field("methods", &self.methods)
            .finish()
    }
}

/// Trusted loopback egress service for one local machine launch.
#[derive(Clone, PartialEq, Eq)]
pub struct EgressInterceptor {
    /// Host loopback listener.
    pub address: std::net::SocketAddr,
    /// 64 hexadecimal digits. This is passed to the CLI through its environment.
    pub token: String,
}

impl std::fmt::Debug for EgressInterceptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EgressInterceptor")
            .field("address", &self.address)
            .field("token", &"<redacted>")
            .finish()
    }
}

impl EgressInterceptor {
    /// Supply the host service address and its shared token.
    pub fn new(address: std::net::SocketAddr, token: impl Into<String>) -> Self {
        Self {
            address,
            token: token.into(),
        }
    }
}

/// A directory exposed inside the guest.
///
/// A local `source` is bind-mounted from the host. An `s3://` source is fetched
/// by the in-guest agent instead, and is routed to the engine's remote-volume
/// list automatically, so both kinds are declared the same way here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    /// Host directory, or an `s3://` URL.
    pub source: String,
    /// Absolute path inside the guest.
    pub target: String,
    /// Mount the guest view read-only.
    pub read_only: bool,
    /// Copy the source into guest-local storage at start, rather than sharing
    /// it live. Fast for build trees; call [`crate::Machine::sync`] to copy
    /// changes back. Local sources only.
    pub staged: bool,
}

impl Mount {
    /// A writable, live-shared mount.
    pub fn new(source: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            target: target.into(),
            read_only: false,
            staged: false,
        }
    }

    /// Make the guest view read-only.
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    /// Stage the source into guest-local storage instead of sharing it live.
    pub fn staged(mut self) -> Self {
        self.staged = true;
        self
    }

    fn is_remote(&self) -> bool {
        // The engine treats these schemes as agent-fetched volumes.
        let source = self.source.as_str();
        source.starts_with("s3://")
            || source.starts_with("gs://")
            || source.starts_with("r2://")
            || source.starts_with("rclone://")
    }
}

/// A filesystem of your account mounted in a cloud machine. See
/// [`crate::Filesystem`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilesystemMount {
    /// The filesystem's name.
    pub name: String,
    /// Absolute path inside the machine.
    pub mount_path: String,
    /// Mount it read-only.
    pub read_only: bool,
}

impl FilesystemMount {
    /// A writable mount.
    pub fn new(name: impl Into<String>, mount_path: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            mount_path: mount_path.into(),
            read_only: false,
        }
    }

    /// Make it read-only.
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }
}

/// A volume of your account attached to a cloud machine. See
/// [`crate::Volume`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeMount {
    /// The volume's name.
    pub name: String,
    /// Absolute path inside the machine.
    pub mount_path: String,
    /// Mount it read-only.
    pub read_only: bool,
}

impl VolumeMount {
    /// A writable mount.
    pub fn new(name: impl Into<String>, mount_path: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            mount_path: mount_path.into(),
            read_only: false,
        }
    }

    /// Make it read-only.
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }
}

/// An inbound port forward from the host into the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Port {
    /// Port listened on by the host.
    pub host: u16,
    /// Port the guest serves on.
    pub guest: u16,
}

impl Port {
    /// Forward `host` on the host to `guest` in the VM.
    pub fn new(host: u16, guest: u16) -> Self {
        Self { host, guest }
    }

    /// Forward a port straight through, host and guest alike.
    pub fn same(port: u16) -> Self {
        Self::new(port, port)
    }
}

/// What a stopped machine's guest may reach once it starts, set exactly by
/// [`crate::Machine::update_network`] and read back by [`crate::Machine::network`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkPolicy {
    /// No network device: nothing leaves the guest.
    Blocked,
    /// Outbound networking to every host.
    Open,
    /// Outbound networking to these hosts only, each an exact hostname or a
    /// `*.domain` pattern for its subdomains, enforced for every connection the
    /// guest makes. The engine refuses an empty list; use [`Self::Blocked`].
    AllowHosts(Vec<String>),
}

/// How a local machine's network is provided, like the CLI's `--net-backend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkBackend {
    /// libkrun TSI: outbound only, the engine's default for plain networking.
    Tsi,
    /// virtio-net with the host-side network stack: published ports, egress
    /// policy and interception. The engine's default once any of them is set.
    VirtioNet,
}

impl NetworkBackend {
    /// The CLI's name for this backend.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tsi => "tsi",
            Self::VirtioNet => "virtio-net",
        }
    }
}

/// Whether a guest flush waits for the host's disk, like the CLI's
/// `--disk-durability`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskDurability {
    /// A guest `fsync` waits for the host's disk. The engine's default.
    Full,
    /// Guest writes reach the host's disk on the host's schedule: fsync-heavy
    /// work such as database commits runs far faster, and a crash of the host,
    /// not of the machine, can lose the most recent writes.
    Deferred,
}

impl DiskDurability {
    /// The CLI's and API's name for this mode.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Deferred => "deferred",
        }
    }
}

/// What the VM is given. Every field falls back to the engine's default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resources {
    /// Virtual CPUs.
    pub cpus: Option<u8>,
    /// Guest RAM in MiB.
    pub memory_mib: Option<u32>,
    /// Give the guest outbound networking.
    pub network: Option<bool>,
    /// Size of the machine's persistent data disk, in GiB.
    pub storage_gib: Option<u64>,
    /// Size of the image overlay, in GiB.
    pub overlay_gib: Option<u64>,
    /// Expose a GPU to the guest.
    pub gpu: Option<bool>,
    /// GPU video memory in MiB.
    pub gpu_vram_mib: Option<u32>,
    /// Expose CUDA via API remoting.
    pub cuda: Option<bool>,
    /// Networking backend. Local only.
    pub network_backend: Option<NetworkBackend>,
    /// Whether a guest flush waits for the host's disk.
    pub disk_durability: Option<DiskDurability>,
    /// Leave `/workspace` to the image: no storage-disk workspace is bound
    /// there and no `/workspace` link is made.
    pub no_workspace: Option<bool>,
}

/// Everything needed to create a machine.
#[derive(Debug, Clone, Default)]
pub struct MachineConfig {
    /// Local trusted egress binding, reused by this handle on later starts.
    pub egress_interceptor: Option<EgressInterceptor>,
    /// Cloud creation waits for published services by default. Set false to
    /// wait only for guest exec, then install or start the service yourself.
    /// Local creation remains stopped until `start()`.
    pub wait_for_ports: Option<bool>,
    /// Unique machine name.
    pub name: String,
    /// OCI image to boot. Without one the guest comes up as a bare VM.
    pub image: Option<String>,
    /// Command overriding the image entrypoint.
    pub command: Vec<String>,
    /// Environment for the workload.
    pub env: Vec<(String, String)>,
    /// Working directory for the workload.
    pub workdir: Option<String>,
    /// User the workload runs as.
    pub user: Option<String>,
    /// Directories exposed in the guest.
    pub mounts: Vec<Mount>,
    /// Unix sockets the guest listens on, reachable from the host as
    /// `(guest_path, host_path)`. Carried over vsock, so a machine without
    /// networking keeps no network device for them. Local only.
    pub exposed_sockets: Vec<(String, String)>,
    /// Credentials the workload uses without seeing them. Implies networking.
    pub credentials: Vec<Credential>,
    /// Start from a published version of one of your cache disks (cloud only).
    pub cache_disk: Option<smol_cloud::types::MachineCacheDisk>,
    /// Filesystems of your account to mount (cloud only). The machine needs open
    /// network access and cannot be branched or paused.
    pub filesystems: Vec<FilesystemMount>,
    /// Volumes of your account to attach (cloud only).
    pub volumes: Vec<VolumeMount>,
    /// Inbound port forwards.
    pub ports: Vec<Port>,
    /// VM sizing and devices.
    pub resources: Resources,
    /// Caller metadata. The engine never interprets these.
    pub labels: Vec<(String, String)>,
    /// Hostnames the egress filter permits, each with its subdomains.
    pub allowed_hosts: Vec<String>,
    /// Exact host patterns the egress filter permits: `api.example.com` for
    /// that name only, `*.example.com` for its subdomains only. Local only.
    pub allowed_host_patterns: Vec<String>,
    /// Keep the machine's disks across stop and start.
    pub persistent: bool,
    /// Back guest RAM with a memfd on every start, so the machine can be
    /// branched.
    pub branchable: bool,
    /// CIDRs the machine may reach, on the local and cloud targets alike.
    pub allowed_cidrs: Vec<String>,
    /// Resolver the guest uses instead of the host's. Local only.
    pub dns: Option<std::net::Ipv4Addr>,
    /// Forward the host's SSH agent into the guest. Local only.
    pub ssh_agent: bool,
    /// Idle seconds before the machine stops on its own. Cloud only.
    pub auto_stop_seconds: Option<u64>,
    /// Hard lifetime, after which the machine is deleted. Cloud only.
    pub ttl_seconds: Option<u64>,
    /// CPU architecture to run on, `arm64` or `amd64`.
    ///
    /// On the cloud this places the machine. Locally there is only the host's
    /// architecture, so asking for a different one is rejected rather than
    /// quietly ignored.
    pub arch: Option<String>,
}

/// The canonical name for an architecture, so `aarch64` and `arm64` — or
/// `x86_64` and `amd64` — are not treated as two different places.
fn canonical_arch(arch: &str) -> &str {
    match arch {
        "aarch64" | "arm64" => "arm64",
        "x86_64" | "amd64" | "x86-64" => "amd64",
        other => other,
    }
}

impl MachineConfig {
    /// Start a config for a machine of this name.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Default::default()
        }
    }

    /// Translate into `smolvm machine create` arguments.
    ///
    /// The SDK drives the installed CLI rather than linking the engine, so a
    /// local machine is described in the same flags a person would type. That
    /// is what keeps this crate publishable.
    pub(crate) fn into_local_args(self) -> Result<(Vec<String>, Vec<Port>)> {
        if self.cache_disk.is_some() {
            return Err(Error::new(
                ErrorKind::NotSupported,
                "cache_disk is cloud-only for now; locally, pass the base with \
                 `smolvm machine create --cache-disk`",
            ));
        }
        if !self.filesystems.is_empty() {
            return Err(Error::new(
                ErrorKind::NotSupported,
                "filesystems are cloud-only; locally, open one with `smol fs mount` and \
                 pass the folder to mount()",
            ));
        }
        if !self.volumes.is_empty() {
            return Err(Error::new(
                ErrorKind::NotSupported,
                "volumes are cloud-only",
            ));
        }
        if self.egress_interceptor.is_some() && self.branchable {
            return Err(Error::new(
                ErrorKind::Config,
                "egress interceptor cannot be combined with branchable machines",
            ));
        }
        if let Some(arch) = &self.arch {
            let host = canonical_arch(std::env::consts::ARCH);
            if canonical_arch(arch) != host {
                return Err(Error::new(
                    ErrorKind::Config,
                    format!(
                        "this machine runs on the host, which is {host}, so it cannot be {arch}; \
                         drop .arch(), or create it on the cloud where placement is a choice"
                    ),
                ));
            }
        }

        let mut args: Vec<String> = vec![
            "machine".into(),
            "create".into(),
            "--name".into(),
            self.name.clone(),
        ];
        if let Some(image) = &self.image {
            args.push("--image".into());
            args.push(image.clone());
        }
        if let Some(cpus) = self.resources.cpus {
            args.push("--cpus".into());
            args.push(cpus.to_string());
        }
        if let Some(memory) = self.resources.memory_mib {
            args.push("--mem".into());
            args.push(memory.to_string());
        }
        if self.resources.network.unwrap_or(false) {
            args.push("--net".into());
        }
        if let Some(backend) = self.resources.network_backend {
            args.push("--net-backend".into());
            args.push(backend.as_str().into());
        }
        if let Some(dns) = self.dns {
            args.push("--dns".into());
            args.push(dns.to_string());
        }
        if self.ssh_agent {
            args.push("--ssh-agent".into());
        }
        if let Some(storage) = self.resources.storage_gib {
            args.push("--storage".into());
            args.push(storage.to_string());
        }
        if let Some(durability) = self.resources.disk_durability {
            args.push("--disk-durability".into());
            args.push(durability.as_str().into());
        }
        if self.resources.no_workspace.unwrap_or(false) {
            args.push("--no-workspace".into());
        }
        if self.resources.gpu.unwrap_or(false) {
            args.push("--gpu".into());
        }
        for host in &self.allowed_hosts {
            args.push("--allow-host".into());
            args.push(host.clone());
        }
        for pattern in &self.allowed_host_patterns {
            args.push("--allow-host-pattern".into());
            args.push(pattern.clone());
        }
        for cidr in &self.allowed_cidrs {
            args.push("--allow-cidr".into());
            args.push(cidr.clone());
        }
        for (guest, host) in &self.exposed_sockets {
            args.push("--expose-socket".into());
            args.push(format!("{guest}:{host}"));
        }
        // The flag carries no method list; a restricted binding goes through
        // a Smolfile, which never holds the value.
        for credential in self.credentials.iter().filter(|c| c.methods.is_empty()) {
            args.push("--credential".into());
            args.push(format!(
                "{}={}@{}",
                credential.name,
                credential.env_var,
                credential.hosts.join(",")
            ));
        }
        for port in &self.ports {
            args.push("-p".into());
            args.push(format!("{}:{}", port.host, port.guest));
        }
        for mount in &self.mounts {
            if mount.read_only && mount.staged {
                return Err(Error::new(
                    ErrorKind::Mount,
                    "a staged mount is writable and cannot also be read-only",
                ));
            }
            // One flag for every kind of volume, with the mode as a suffix:
            // `-v HOST|REMOTE:GUEST[:ro|rw|staged]`. The CLI takes s3 sources
            // here too, so a remote volume needs no special case.
            let mode = if mount.staged {
                ":staged"
            } else if mount.read_only {
                ":ro"
            } else {
                ""
            };
            args.push("-v".into());
            args.push(format!("{}:{}{mode}", mount.source, mount.target));
        }
        for (key, value) in &self.env {
            args.push("--env".into());
            args.push(format!("{key}={value}"));
        }
        if let Some(workdir) = &self.workdir {
            args.push("--workdir".into());
            args.push(workdir.clone());
        }
        if let Some(user) = &self.user {
            args.push("--user".into());
            args.push(user.clone());
        }
        for (key, value) in &self.labels {
            args.push("--label".into());
            args.push(format!("{key}={value}"));
        }
        if !self.command.is_empty() {
            args.push("--".into());
            args.extend(self.command.iter().cloned());
        }
        Ok((args, self.ports))
    }
}

impl MachineConfig {
    /// The `(variable, value)` pairs the engine reads a supplied credential
    /// value from: the CLI resolves a binding from its own environment.
    pub(crate) fn credential_env(&self) -> Vec<(String, String)> {
        self.credentials
            .iter()
            .filter_map(|c| Some((c.env_var.clone(), c.value.clone()?)))
            .collect()
    }

    /// The credentials that carry a value, as the cloud stores them.
    pub(crate) fn cloud_credentials(&self) -> Vec<(String, smol_cloud::types::SetCredential)> {
        self.credentials
            .iter()
            .filter_map(|c| {
                Some((
                    c.name.clone(),
                    smol_cloud::types::SetCredential {
                        env_var: c.env_var.clone(),
                        hosts: c.hosts.clone(),
                        value: c.value.clone()?,
                    },
                ))
            })
            .collect()
    }

    /// A Smolfile declaring the credentials that restrict their methods,
    /// which the `--credential` flag cannot express. It names hosts and
    /// methods only; values never go in it.
    pub(crate) fn credential_smolfile(&self) -> Option<String> {
        let quote = |s: &str| serde_json::to_string(s).unwrap_or_default();
        let list = |items: &[String]| {
            format!(
                "[{}]",
                items
                    .iter()
                    .map(|i| quote(i))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let entries: Vec<String> = self
            .credentials
            .iter()
            .filter(|c| !c.methods.is_empty())
            .map(|c| {
                format!(
                    "[[network.credentials]]\nname = {}\nenvironment_variable = {}\nallowed_hosts = {}\nmethods = {}\n",
                    quote(&c.name),
                    quote(&c.env_var),
                    list(&c.hosts),
                    list(&c.methods)
                )
            })
            .collect();
        (!entries.is_empty()).then(|| entries.join("\n"))
    }

    /// Translate into the control plane's create request.
    ///
    /// Two things are rejected rather than silently dropped. A cloud machine
    /// has to come from an image, because there is no local rootfs to fall back
    /// on. And a host bind-mount has no meaning on a machine with no access to
    /// your filesystem — the API has no field for one, so sending the config
    /// anyway would quietly produce a machine missing the data it was supposed
    /// to have.
    pub(crate) fn into_cloud_request(self) -> Result<smol_cloud::types::CreateMachine> {
        if !self.allowed_host_patterns.is_empty() {
            return Err(Error::new(
                ErrorKind::NotSupported,
                "allow_host_pattern() is local only; the cloud takes allow_host()",
            ));
        }
        if self.resources.network_backend.is_some() {
            return Err(Error::new(
                ErrorKind::NotSupported,
                "network_backend() is local only; the cloud picks the backend",
            ));
        }
        if self.dns.is_some() {
            return Err(Error::new(
                ErrorKind::NotSupported,
                "dns() is local only; a cloud machine uses the node's resolver",
            ));
        }
        if self.ssh_agent {
            return Err(Error::new(
                ErrorKind::NotSupported,
                "ssh_agent() is local only; a cloud machine has no host agent to forward",
            ));
        }
        use smol_cloud::types as wire;

        if self.egress_interceptor.is_some() {
            return Err(Error::new(
                ErrorKind::NotSupported,
                "egress interception is local-only",
            ));
        }
        if !self.exposed_sockets.is_empty() {
            return Err(Error::new(
                ErrorKind::NotSupported,
                "exposing a guest Unix socket is local-only",
            ));
        }
        if let Some(credential) = self.credentials.iter().find(|c| !c.methods.is_empty()) {
            return Err(Error::new(
                ErrorKind::NotSupported,
                format!(
                    "credential \"{}\": methods are enforced on the local target only; \
                     omit them for a cloud machine",
                    credential.name
                ),
            ));
        }

        let image = self.image.ok_or_else(|| {
            Error::new(
                ErrorKind::Config,
                "a cloud machine needs an image; pass .image(\"…\") to the builder",
            )
        })?;
        if self.mounts.iter().any(|mount| !mount.is_remote()) {
            return Err(Error::new(
                ErrorKind::NotSupported,
                "host mounts are local-only and are not applied on the cloud target; \
                 use filesystems or volumes for persistent storage instead",
            ));
        }
        if let Some(mount) = self
            .mounts
            .iter()
            .find(|mount| !mount.source.starts_with("s3://"))
        {
            return Err(Error::new(
                ErrorKind::NotSupported,
                format!(
                    "the cloud target mounts s3:// buckets only, not {}",
                    mount.source
                ),
            ));
        }

        if self.user.is_some() {
            return Err(Error::new(
                ErrorKind::NotSupported,
                "a machine-wide user is local-only: the cloud API has no field for it, so \
                 the machine would run as the image's default account; pass the user per \
                 command with ExecOptions::user instead",
            ));
        }

        let mode = |mode: &str| wire::Network {
            mode: Some(mode.to_string()),
            cidrs: Vec::new(),
            hosts: Vec::new(),
        };
        let network = if !self.allowed_cidrs.is_empty() || !self.allowed_hosts.is_empty() {
            Some(wire::Network {
                mode: Some("allowCidrs".to_string()),
                cidrs: self.allowed_cidrs,
                hosts: self.allowed_hosts,
            })
        } else {
            match self.resources.network {
                Some(true) => Some(mode("open")),
                // The control plane opens egress when the field is absent, so
                // an explicit "no network" has to be sent as `blocked`.
                Some(false) => Some(mode("blocked")),
                // Unset keeps the control plane's own default.
                None => None,
            }
        };

        Ok(wire::CreateMachine {
            name: Some(self.name),
            source: Some(wire::Source {
                source_type: "image".to_string(),
                reference: Some(image),
                arch: self.arch,
            }),
            resources: Some(wire::Resources {
                cpus: self.resources.cpus.map(u32::from),
                memory_mb: self.resources.memory_mib,
                disk_gb: self.resources.storage_gib.map(|gib| gib as u32),
                disk_durability: self
                    .resources
                    .disk_durability
                    .map(|d| d.as_str().to_string()),
            }),
            network,
            // Supply only the guest port: the control plane allocates the node
            // host port, so a host port chosen here would be ignored.
            ports: self
                .ports
                .into_iter()
                .map(|port| wire::Port {
                    port: port.guest,
                    host_port: None,
                })
                .collect(),
            env: (!self.env.is_empty()).then(|| self.env.into_iter().collect()),
            workdir: self.workdir,
            command: self.command,
            auto_stop_seconds: self.auto_stop_seconds,
            ttl_seconds: self.ttl_seconds,
            branchable: self.branchable,
            labels: self.labels.into_iter().collect(),
            credentials: self.credentials.into_iter().map(|c| c.name).collect(),
            cache_disk: self.cache_disk,
            mounts: self
                .volumes
                .into_iter()
                .map(|volume| wire::VolumeMount {
                    volume: volume.name,
                    mount_path: volume.mount_path,
                    readonly: volume.read_only,
                })
                .collect(),
            remote_mounts: self
                .filesystems
                .into_iter()
                .map(|fs| wire::RemoteMount {
                    source: format!("fs://{}", fs.name),
                    mount_path: fs.mount_path,
                    readonly: fs.read_only,
                })
                .chain(self.mounts.into_iter().map(|bucket| wire::RemoteMount {
                    source: bucket.source,
                    mount_path: bucket.target,
                    readonly: bucket.read_only,
                }))
                .collect(),
            // Only sent when asked for: a control plane without workspace-less
            // create ignores the field.
            no_workspace: self.resources.no_workspace.filter(|on| *on),
        })
    }
}

/// Fluent front end for [`MachineConfig`], returned by
/// [`crate::Machine::builder`].
#[derive(Debug, Clone)]
pub struct MachineBuilder {
    config: MachineConfig,
}

impl MachineBuilder {
    pub(crate) fn new(name: impl Into<String>) -> Self {
        Self {
            config: MachineConfig::new(name),
        }
    }

    /// Boot this OCI image.
    pub fn image(mut self, image: impl Into<String>) -> Self {
        self.config.image = Some(image.into());
        self
    }

    /// Override the image entrypoint.
    pub fn command<I, S>(mut self, command: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.config.command = command.into_iter().map(Into::into).collect();
        self
    }

    /// Set one environment variable for the workload.
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.config.env.push((key.into(), value.into()));
        self
    }

    /// Working directory for the workload.
    pub fn workdir(mut self, workdir: impl Into<String>) -> Self {
        self.config.workdir = Some(workdir.into());
        self
    }

    /// User the workload runs as.
    pub fn user(mut self, user: impl Into<String>) -> Self {
        self.config.user = Some(user.into());
        self
    }

    /// Expose a directory in the guest.
    pub fn mount(mut self, mount: Mount) -> Self {
        self.config.mounts.push(mount);
        self
    }

    /// Mount a filesystem of your account. Cloud only.
    pub fn filesystem(mut self, filesystem: FilesystemMount) -> Self {
        self.config.filesystems.push(filesystem);
        self
    }

    /// Attach a volume of your account. Cloud only.
    pub fn volume(mut self, volume: VolumeMount) -> Self {
        self.config.volumes.push(volume);
        self
    }

    /// Bind a credential the workload uses without seeing it.
    pub fn credential(mut self, credential: Credential) -> Self {
        self.config.credentials.push(credential);
        self
    }

    /// Start from the latest version of cache disk `cache` (id or name),
    /// mounted at its own mount path. Cloud only.
    pub fn cache_disk(mut self, cache: impl Into<String>) -> Self {
        self.config.cache_disk = Some(smol_cloud::types::MachineCacheDisk {
            cache: cache.into(),
            version: None,
            mount_path: None,
            slot: false,
        });
        self
    }

    /// Attach cache disk `cache` (id or name) unmounted, as a slot. Restoring
    /// a checkpoint of this machine with
    /// [`Machine::restore_cloud_checkpoint_with_cache_disk`] mounts any cache
    /// no larger than `cache` there, at `cache`'s mount path, so one
    /// checkpoint serves many caches. Cloud only.
    pub fn cache_slot(mut self, cache: impl Into<String>) -> Self {
        self.config.cache_disk = Some(smol_cloud::types::MachineCacheDisk {
            cache: cache.into(),
            slot: true,
            ..Default::default()
        });
        self
    }

    /// Start from cache disk `cache` at a specific version and/or mount path.
    /// Cloud only.
    pub fn cache_disk_at(
        mut self,
        cache: impl Into<String>,
        version: Option<u32>,
        mount_path: Option<String>,
    ) -> Self {
        self.config.cache_disk = Some(smol_cloud::types::MachineCacheDisk {
            cache: cache.into(),
            version,
            mount_path,
            slot: false,
        });
        self
    }

    /// Make a Unix socket the guest listens on at `guest_path` reachable on
    /// the host at `host_path`. It crosses vsock, not the network.
    pub fn expose_socket(
        mut self,
        guest_path: impl Into<String>,
        host_path: impl Into<String>,
    ) -> Self {
        self.config
            .exposed_sockets
            .push((guest_path.into(), host_path.into()));
        self
    }

    /// Forward a host port into the guest.
    pub fn port(mut self, port: Port) -> Self {
        self.config.ports.push(port);
        self
    }

    /// Whether cloud creation waits for published services (default true).
    pub fn wait_for_ports(mut self, wait: bool) -> Self {
        self.config.wait_for_ports = Some(wait);
        self
    }

    /// Virtual CPUs.
    pub fn cpus(mut self, cpus: u8) -> Self {
        self.config.resources.cpus = Some(cpus);
        self
    }

    /// Guest RAM in MiB.
    pub fn memory_mib(mut self, memory_mib: u32) -> Self {
        self.config.resources.memory_mib = Some(memory_mib);
        self
    }

    /// Give the guest outbound networking, or deny it. Unset means off locally
    /// and the control plane's default (open) on the cloud; `false` blocks
    /// egress on both. A blocked cloud machine cannot pull an image the node
    /// has not cached.
    pub fn network(mut self, network: bool) -> Self {
        self.config.resources.network = Some(network);
        self
    }

    /// Provide the network through this backend. Local only.
    pub fn network_backend(mut self, backend: NetworkBackend) -> Self {
        self.config.resources.network_backend = Some(backend);
        self
    }

    /// Choose whether a guest flush waits for the host's disk. Local and cloud.
    pub fn disk_durability(mut self, durability: DiskDurability) -> Self {
        self.config.resources.disk_durability = Some(durability);
        self
    }

    /// Leave `/workspace` to the image: no storage-disk workspace is bound
    /// there and no `/workspace` link is made, for a tool that manages
    /// `/workspace` itself. Local and cloud (cloud needs a control plane with
    /// workspace-less create).
    pub fn no_workspace(mut self, on: bool) -> Self {
        self.config.resources.no_workspace = Some(on);
        self
    }

    /// Give the guest this resolver instead of the host's. Implies networking.
    /// Local only.
    pub fn dns(mut self, resolver: std::net::Ipv4Addr) -> Self {
        self.config.dns = Some(resolver);
        self
    }

    /// Forward the host's SSH agent into the guest, so git and ssh work there
    /// without the keys. Local only.
    pub fn ssh_agent(mut self, forward: bool) -> Self {
        self.config.ssh_agent = forward;
        self
    }

    /// Route local outbound TCP through a trusted host service on each start.
    pub fn egress_interceptor(mut self, binding: EgressInterceptor) -> Self {
        self.config.egress_interceptor = Some(binding);
        self
    }

    /// Size the persistent data disk, in GiB.
    pub fn storage_gib(mut self, storage_gib: u64) -> Self {
        self.config.resources.storage_gib = Some(storage_gib);
        self
    }

    /// Size the image overlay, in GiB.
    pub fn overlay_gib(mut self, overlay_gib: u64) -> Self {
        self.config.resources.overlay_gib = Some(overlay_gib);
        self
    }

    /// Expose a GPU to the guest.
    pub fn gpu(mut self, gpu: bool) -> Self {
        self.config.resources.gpu = Some(gpu);
        self
    }

    /// GPU video memory in MiB.
    pub fn gpu_vram_mib(mut self, vram_mib: u32) -> Self {
        self.config.resources.gpu_vram_mib = Some(vram_mib);
        self
    }

    /// Expose CUDA via API remoting.
    pub fn cuda(mut self, cuda: bool) -> Self {
        self.config.resources.cuda = Some(cuda);
        self
    }

    /// Replace the whole resource block.
    pub fn resources(mut self, resources: Resources) -> Self {
        self.config.resources = resources;
        self
    }

    /// Attach caller metadata. The engine never interprets it, but it is the
    /// only way to recognise your own machines after the creating process dies.
    pub fn label(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.config.labels.push((key.into(), value.into()));
        self
    }

    /// Permit a hostname and its subdomains through the egress filter.
    pub fn allow_host(mut self, host: impl Into<String>) -> Self {
        self.config.allowed_hosts.push(host.into());
        self
    }

    /// Permit exactly this pattern through the egress filter: a bare name
    /// matches only that host, `*.example.com` only its subdomains. Local only.
    pub fn allow_host_pattern(mut self, pattern: impl Into<String>) -> Self {
        self.config.allowed_host_patterns.push(pattern.into());
        self
    }

    /// Keep the machine's disks across stop and start.
    pub fn persistent(mut self, persistent: bool) -> Self {
        self.config.persistent = persistent;
        self
    }

    /// Back guest RAM with a memfd so the machine can be branched.
    pub fn branchable(mut self, branchable: bool) -> Self {
        self.config.branchable = branchable;
        self
    }

    /// Permit a CIDR through the egress filter.
    pub fn allow_cidr(mut self, cidr: impl Into<String>) -> Self {
        self.config.allowed_cidrs.push(cidr.into());
        self
    }

    /// Stop the machine after this many idle seconds. Cloud only.
    ///
    /// Worth setting on anything disposable: without it an idle machine runs,
    /// and bills, until something stops it.
    pub fn auto_stop_seconds(mut self, seconds: u64) -> Self {
        self.config.auto_stop_seconds = Some(seconds);
        self
    }

    /// Delete the machine after this many seconds, idle or not. Cloud only.
    pub fn ttl_seconds(mut self, seconds: u64) -> Self {
        self.config.ttl_seconds = Some(seconds);
        self
    }

    /// Run on this CPU architecture, `arm64` or `amd64`.
    ///
    /// Worth setting when something downstream cares which one you got — a
    /// checkpoint only restores on the architecture it was taken on. Leaving it
    /// unset lets the cloud place the machine wherever it has room.
    pub fn arch(mut self, arch: impl Into<String>) -> Self {
        self.config.arch = Some(arch.into());
        self
    }

    /// The config assembled so far.
    pub fn build(self) -> MachineConfig {
        self.config
    }

    /// Create the machine locally. It is not started yet.
    pub fn create(self) -> Result<crate::Machine> {
        crate::Machine::create(self.config)
    }

    /// Create the machine on the target these options select.
    pub fn create_with(self, connect: &crate::ConnectOptions) -> Result<crate::Machine> {
        crate::Machine::create_with(self.config, connect)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_volume_goes_through_one_flag_with_its_mode_as_a_suffix() {
        let (args, _) = MachineConfig {
            name: "m".into(),
            mounts: vec![
                Mount::new("/src", "/work"),
                Mount::new("/data", "/ro").read_only(),
                Mount::new("/cache", "/staged").staged(),
                Mount::new("s3://bucket/prefix", "/models"),
            ],
            ..Default::default()
        }
        .into_local_args()
        .expect("the CLI takes host and remote volumes through the same flag");
        let joined = args.join(" ");
        assert!(joined.contains("-v /src:/work"), "{joined}");
        assert!(joined.contains("-v /data:/ro:ro"), "{joined}");
        assert!(joined.contains("-v /cache:/staged:staged"), "{joined}");
        assert!(joined.contains("-v s3://bucket/prefix:/models"), "{joined}");
        // `--mount` does not exist; emitting it made every mounted machine fail.
        assert!(!joined.contains("--mount"), "{joined}");
    }

    #[test]
    fn an_exposed_socket_reaches_the_host_through_its_own_flag() {
        let (args, _) = MachineBuilder::new("sock")
            .expose_socket("/run/app/control.sock", "/tmp/app-control.sock")
            .build()
            .into_local_args()
            .expect("an exposed socket translates locally");
        let joined = args.join(" ");
        assert!(
            joined.contains("--expose-socket /run/app/control.sock:/tmp/app-control.sock"),
            "{joined}"
        );
        assert!(!joined.contains("--net"), "{joined}");
    }

    fn credentialed() -> MachineConfig {
        MachineBuilder::new("creds")
            .image("alpine")
            .credential(
                Credential::new(
                    "notion",
                    "NOTION_API_KEY",
                    ["api.notion.com", "files.notion.com"],
                )
                .value("secret_x"),
            )
            .credential(
                Credential::new("github", "GITHUB_TOKEN", ["api.github.com"])
                    .methods(["GET", "HEAD"]),
            )
            .build()
    }

    #[test]
    fn a_credential_reaches_the_engine_as_a_flag_and_its_value_as_a_variable() {
        let config = credentialed();
        assert_eq!(
            config.credential_env(),
            vec![("NOTION_API_KEY".to_string(), "secret_x".to_string())]
        );
        let (args, _) = config.into_local_args().unwrap();
        let joined = args.join(" ");
        assert!(
            joined.contains("--credential notion=NOTION_API_KEY@api.notion.com,files.notion.com"),
            "{joined}"
        );
        assert!(
            !joined.contains("secret_x"),
            "the value never goes on the command line: {joined}"
        );
        assert!(
            !joined.contains("github="),
            "a method restriction goes through the Smolfile: {joined}"
        );
    }

    #[test]
    fn a_method_restriction_goes_through_a_smolfile_without_the_value() {
        let smolfile = credentialed()
            .credential_smolfile()
            .expect("one restricted binding");
        assert!(smolfile.contains("[[network.credentials]]"), "{smolfile}");
        assert!(smolfile.contains(r#"name = "github""#), "{smolfile}");
        assert!(
            smolfile.contains(r#"environment_variable = "GITHUB_TOKEN""#),
            "{smolfile}"
        );
        assert!(
            smolfile.contains(r#"allowed_hosts = ["api.github.com"]"#),
            "{smolfile}"
        );
        assert!(
            smolfile.contains(r#"methods = ["GET", "HEAD"]"#),
            "{smolfile}"
        );
        assert!(
            !smolfile.contains("notion"),
            "unrestricted bindings use the flag: {smolfile}"
        );
        assert!(!smolfile.contains("secret_x"), "{smolfile}");
        assert!(MachineBuilder::new("m")
            .build()
            .credential_smolfile()
            .is_none());
    }

    #[test]
    fn a_cloud_machine_binds_credentials_by_name_and_refuses_methods() {
        let config = MachineBuilder::new("creds")
            .image("alpine")
            .credential(
                Credential::new("notion", "NOTION_API_KEY", ["api.notion.com"]).value("secret_x"),
            )
            .credential(Credential::new("stored", "STORED_KEY", ["api.example.com"]))
            .build();
        let stored = config.cloud_credentials();
        assert_eq!(stored.len(), 1, "only a credential with a value is stored");
        assert_eq!(stored[0].0, "notion");
        assert_eq!(stored[0].1.value, "secret_x");
        let request = config.into_cloud_request().unwrap();
        assert_eq!(request.credentials, vec!["notion", "stored"]);

        let error = credentialed().into_cloud_request().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NotSupported);
    }

    #[test]
    fn a_cloud_machine_mounts_filesystems_volumes_and_buckets() {
        let build = || {
            MachineBuilder::new("m")
                .image("alpine")
                .filesystem(FilesystemMount::new("project", "/work"))
                .volume(VolumeMount::new("pgdata", "/data").read_only())
        };
        let mut config = build().config;
        config
            .mounts
            .push(Mount::new("s3://b/p", "/bucket").read_only());
        let body = serde_json::to_value(config.into_cloud_request().unwrap()).unwrap();
        assert_eq!(
            body["remoteMounts"],
            serde_json::json!([
                {"source": "fs://project", "mountPath": "/work", "readonly": false},
                {"source": "s3://b/p", "mountPath": "/bucket", "readonly": true},
            ])
        );
        assert_eq!(
            body["mounts"],
            serde_json::json!([{"volume": "pgdata", "mountPath": "/data", "readonly": true}])
        );

        // A bucket the cloud cannot mount is refused, not dropped.
        let mut config = build().config;
        config.mounts.push(Mount::new("gs://b", "/bucket"));
        let refused = config.into_cloud_request().unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::NotSupported);

        for local in [
            MachineBuilder::new("m").filesystem(FilesystemMount::new("project", "/work")),
            MachineBuilder::new("m").volume(VolumeMount::new("pgdata", "/data")),
        ] {
            let refused = local.config.into_local_args().unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::NotSupported);
        }
    }

    #[test]
    fn a_credential_value_never_shows_in_debug_output() {
        let config = credentialed();
        assert!(!format!("{config:?}").contains("secret_x"));
        assert!(!format!("{:?}", config.cloud_credentials()).contains("secret_x"));
    }

    #[test]
    fn an_exposed_socket_is_refused_on_the_cloud() {
        let error = MachineBuilder::new("sock")
            .image("alpine")
            .expose_socket("/run/app/control.sock", "/tmp/app-control.sock")
            .build()
            .into_cloud_request()
            .expect_err("a cloud machine has no host to expose a socket on");
        assert_eq!(error.kind(), ErrorKind::NotSupported);
    }

    #[test]
    fn a_staged_mount_cannot_also_be_read_only() {
        let error = MachineConfig {
            name: "conflict".into(),
            mounts: vec![Mount::new("/tmp", "/data").staged().read_only()],
            ..Default::default()
        }
        .into_local_args()
        .expect_err("staged writes back, so read-only is a contradiction");

        assert_eq!(error.kind(), ErrorKind::Mount);
    }

    #[test]
    fn the_builder_carries_every_field_into_the_spec() {
        let (args, ports) = built_config()
            .into_local_args()
            .expect("a config with no mounts always translates");
        let joined = args.join(" ");

        assert!(joined.contains("--name built"), "{joined}");
        assert!(joined.contains("--image alpine:latest"), "{joined}");
        assert!(joined.contains("--cpus 4"), "{joined}");
        assert!(joined.contains("--mem 2048"), "{joined}");
        assert!(joined.contains("--env KEY=value"), "{joined}");
        assert!(joined.contains("--workdir /work"), "{joined}");
        assert!(joined.contains("--user nobody"), "{joined}");
        assert!(joined.contains("--label team=qa"), "{joined}");
        assert!(joined.contains("--allow-host example.com"), "{joined}");
        assert!(joined.contains("-- sleep infinity"), "{joined}");
        assert_eq!(ports.len(), 1);
    }

    #[test]
    fn host_patterns_become_allow_host_pattern_flags_locally_and_are_refused_on_cloud() {
        let config = crate::Machine::builder("m")
            .image("alpine")
            .allow_host("example.com")
            .allow_host_pattern("api.example.com")
            .allow_host_pattern("*.files.example.com")
            .build();
        let (args, _) = config.clone().into_local_args().unwrap();
        let joined = args.join(" ");
        assert!(joined.contains("--allow-host example.com"), "{joined}");
        assert!(
            joined.contains("--allow-host-pattern api.example.com"),
            "{joined}"
        );
        assert!(
            joined.contains("--allow-host-pattern *.files.example.com"),
            "{joined}"
        );
        let error = config.into_cloud_request().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NotSupported);
    }

    #[test]
    fn backend_resolver_and_ssh_agent_become_create_flags_locally() {
        let config = crate::Machine::builder("m")
            .image("alpine")
            .network_backend(NetworkBackend::VirtioNet)
            .dns("10.0.0.53".parse().unwrap())
            .ssh_agent(true)
            .build();
        let (args, _) = config.into_local_args().unwrap();
        let joined = args.join(" ");
        assert!(joined.contains("--net-backend virtio-net"), "{joined}");
        assert!(joined.contains("--dns 10.0.0.53"), "{joined}");
        assert!(joined.contains("--ssh-agent"), "{joined}");

        let (args, _) = crate::Machine::builder("m")
            .network_backend(NetworkBackend::Tsi)
            .build()
            .into_local_args()
            .unwrap();
        assert!(args.join(" ").contains("--net-backend tsi"));

        let (args, _) = crate::Machine::builder("m")
            .build()
            .into_local_args()
            .unwrap();
        let joined = args.join(" ");
        assert!(!joined.contains("--net-backend"), "{joined}");
        assert!(!joined.contains("--dns"), "{joined}");
        assert!(!joined.contains("--ssh-agent"), "{joined}");
    }

    #[test]
    fn disk_durability_reaches_the_engine_flag_and_the_cloud_request() {
        let deferred = || {
            crate::Machine::builder("m")
                .image("alpine")
                .disk_durability(DiskDurability::Deferred)
                .build()
        };
        let (args, _) = deferred().into_local_args().unwrap();
        let joined = args.join(" ");
        assert!(joined.contains("--disk-durability deferred"), "{joined}");
        let request = deferred().into_cloud_request().unwrap();
        let body = serde_json::to_value(&request).unwrap();
        assert_eq!(body["resources"]["diskDurability"], "deferred", "{body}");

        // Unset leaves the engine's and the control plane's default alone.
        let plain = || crate::Machine::builder("m").image("alpine").build();
        let (args, _) = plain().into_local_args().unwrap();
        assert!(!args.join(" ").contains("--disk-durability"));
        let body = serde_json::to_value(plain().into_cloud_request().unwrap()).unwrap();
        assert!(body["resources"].get("diskDurability").is_none(), "{body}");
    }

    #[test]
    fn no_workspace_reaches_the_engine_flag_and_the_cloud_request() {
        let bare = || {
            crate::Machine::builder("m")
                .image("alpine")
                .no_workspace(true)
                .build()
        };
        let (args, _) = bare().into_local_args().unwrap();
        assert!(args.join(" ").contains("--no-workspace"));
        let body = serde_json::to_value(bare().into_cloud_request().unwrap()).unwrap();
        assert_eq!(body["noWorkspace"], true, "{body}");

        // Off or unset sends nothing, so an older control plane sees no new field.
        for builder in [
            crate::Machine::builder("m").image("alpine"),
            crate::Machine::builder("m")
                .image("alpine")
                .no_workspace(false),
        ] {
            let (args, _) = builder.clone().build().into_local_args().unwrap();
            assert!(!args.join(" ").contains("--no-workspace"));
            let body = serde_json::to_value(builder.build().into_cloud_request().unwrap()).unwrap();
            assert!(body.get("noWorkspace").is_none(), "{body}");
        }
    }

    #[test]
    fn backend_resolver_and_ssh_agent_are_refused_on_cloud() {
        let cloud = |builder: MachineBuilder| builder.image("alpine").build().into_cloud_request();
        for builder in [
            crate::Machine::builder("m").network_backend(NetworkBackend::VirtioNet),
            crate::Machine::builder("m").dns("10.0.0.53".parse().unwrap()),
            crate::Machine::builder("m").ssh_agent(true),
        ] {
            assert_eq!(cloud(builder).unwrap_err().kind(), ErrorKind::NotSupported);
        }
        assert!(cloud(crate::Machine::builder("m").ssh_agent(false)).is_ok());
    }

    fn built_config() -> MachineConfig {
        MachineBuilder::new("built")
            .image("alpine:latest")
            .command(["sleep", "infinity"])
            .env("KEY", "value")
            .workdir("/work")
            .user("nobody")
            .port(Port::same(8080))
            .cpus(4)
            .memory_mib(2048)
            .label("team", "qa")
            .allow_host("example.com")
            .persistent(true)
            .branchable(true)
            .build()
    }
}
