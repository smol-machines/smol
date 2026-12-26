//! Native (pyo3) core for the smol Python SDK — embeds the smolvm engine.
//!
//! Python analogue of the sibling `smol-node` crate (NAPI). It drives the same
//! `smolvm::embedded` runtime, which is synchronous, so the Python `Machine`
//! API is synchronous too (unlike Node, which must be async).
//!
//! `transport.py`'s `LocalTransport` expects exactly this surface:
//!   Machine(config: dict) / Machine.connect(name) -> instance / Machine.list() -> summaries
//!   .name (property), .state(), .start(), .stop(), .delete()
//!   .fork(name, ports) / .fork_batch(names, ports, parallel) -> Machine(s)
//!   .exec(command, options) / .run(image, command, options) -> ExecResult
//!   .read_file(path) -> bytes / .write_file(path, data, mode)
//!   .pull_image(image) / .list_images() -> ImageInfo(s)
//!
//! Errors are formatted `"[CODE] message"` so the Python `wrap_native_error`
//! parses them into typed `SmolError`s (parity with smol-node).

use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict};
use smolvm::agent::ExecEvent;
use smolvm::embedded::{runtime, ExecCancel, ExecOptions, ForkSourcePolicy};
use smolvm::error::{AgentErrorKind, Error as SmolvmError};

#[cfg(windows)]
#[path = "../../rust/src/windows_host.rs"]
mod windows_host;

#[path = "../../shared/exec_stream_utf8.rs"]
mod exec_stream_utf8;
use exec_stream_utf8::Utf8ExecStream;

// Error codes exposed to Python as `SmolError.code` (parity with smol-node's
// `errors.rs`). The pure-Python `wrap_native_error` parses the `[CODE]` prefix.
const NOT_FOUND: &str = "NOT_FOUND";
const INVALID_STATE: &str = "INVALID_STATE";
const HYPERVISOR_UNAVAILABLE: &str = "HYPERVISOR_UNAVAILABLE";
const CONFLICT: &str = "CONFLICT";
const FORBIDDEN: &str = "FORBIDDEN";
const STORAGE_ERROR: &str = "STORAGE_ERROR";
const MOUNT_ERROR: &str = "MOUNT_ERROR";
const CONFIG_ERROR: &str = "CONFIG_ERROR";
const COMMAND_FAILED: &str = "COMMAND_FAILED";
const KVM_UNAVAILABLE: &str = "KVM_UNAVAILABLE";
const SMOLVM_ERROR: &str = "SMOLVM_ERROR";

fn parse_interceptor(
    address: Option<String>,
    token: Option<String>,
) -> PyResult<Option<smolvm_protocol::InterceptEndpoint>> {
    match (address, token) {
        (None, None) => Ok(None),
        (Some(address), Some(token)) => smolvm::embedded::interceptor_endpoint(&address, &token)
            .map(Some)
            .map_err(err),
        _ => Err(PyRuntimeError::new_err(
            "[CONFIG_ERROR] egress interceptor requires both address and token",
        )),
    }
}

/// Map an engine `smolvm::error::Error` to a `"[CODE] message"` PyErr, mirroring
/// smol-node's `to_napi_error` so both SDKs surface identical error codes. The
/// Python `wrap_native_error` parses the prefix back into a typed `SmolError`.
fn err(e: SmolvmError) -> PyErr {
    let (code, msg) = code_and_message(&e);
    PyRuntimeError::new_err(format!("[{code}] {msg}"))
}

/// The SDK error code and message for an engine error.
fn code_and_message(e: &SmolvmError) -> (&'static str, String) {
    match e {
        SmolvmError::VmNotFound { name } => (NOT_FOUND, format!("VM not found: {name}")),
        SmolvmError::Interrupted { .. } => ("INTERRUPTED", e.to_string()),
        SmolvmError::InvalidState { expected, actual } => (
            INVALID_STATE,
            format!("Invalid state: expected {expected}, got {actual}"),
        ),
        SmolvmError::HypervisorUnavailable(reason) => (
            HYPERVISOR_UNAVAILABLE,
            format!("Hypervisor unavailable: {reason}"),
        ),
        SmolvmError::Agent {
            operation,
            reason,
            kind,
        } => {
            let code = match kind {
                AgentErrorKind::NotFound => NOT_FOUND,
                AgentErrorKind::Conflict => CONFLICT,
                AgentErrorKind::Forbidden => FORBIDDEN,
                AgentErrorKind::Other => SMOLVM_ERROR,
            };
            (code, format!("Agent error ({operation}): {reason}"))
        }
        SmolvmError::RootfsNotFound { path } => {
            (NOT_FOUND, format!("Rootfs not found: {}", path.display()))
        }
        SmolvmError::DiskNotFound { path } => {
            (NOT_FOUND, format!("Disk not found: {}", path.display()))
        }
        SmolvmError::MountSourceNotFound { path } => (
            NOT_FOUND,
            format!("Mount source not found: {}", path.display()),
        ),
        SmolvmError::Storage { operation, reason } => {
            (STORAGE_ERROR, format!("Storage ({operation}): {reason}"))
        }
        SmolvmError::Mount { operation, reason } => {
            (MOUNT_ERROR, format!("Mount ({operation}): {reason}"))
        }
        SmolvmError::InvalidMountPath { reason } => {
            (MOUNT_ERROR, format!("Invalid mount path: {reason}"))
        }
        SmolvmError::Config { operation, reason } => {
            (CONFIG_ERROR, format!("Config ({operation}): {reason}"))
        }
        SmolvmError::CommandFailed { command, reason } => (
            COMMAND_FAILED,
            format!("Command '{command}' failed: {reason}"),
        ),
        SmolvmError::KvmUnavailable(reason) => {
            (KVM_UNAVAILABLE, format!("KVM unavailable: {reason}"))
        }
        SmolvmError::KvmPermission(reason) => {
            (KVM_UNAVAILABLE, format!("KVM permission denied: {reason}"))
        }
        _ => (SMOLVM_ERROR, e.to_string()),
    }
}

/// Result of a command execution (mirrors smol-node's `ExecResult`).
#[pyclass]
#[derive(Clone)]
struct ExecResult {
    #[pyo3(get)]
    exit_code: i32,
    #[pyo3(get)]
    stdout: String,
    #[pyo3(get)]
    stderr: String,
}

/// Cached OCI image metadata (mirrors smol-node's `ImageInfo`).
#[pyclass]
#[derive(Clone)]
struct ImageInfo {
    #[pyo3(get)]
    reference: String,
    #[pyo3(get)]
    digest: String,
    #[pyo3(get)]
    size: u64,
    #[pyo3(get)]
    architecture: String,
    #[pyo3(get)]
    os: String,
}

/// One local machine in the shared embedded engine database. This mirrors
/// the Node binding's native listing; Python applies label filters to both
/// this and the Cloud listing after converting them to MachineSummary.
#[pyclass]
struct LocalMachineSummary {
    #[pyo3(get)]
    name: String,
    #[pyo3(get)]
    state: String,
    #[pyo3(get)]
    labels: std::collections::HashMap<String, String>,
    #[pyo3(get)]
    image: Option<String>,
    #[pyo3(get)]
    persistent: bool,
    #[pyo3(get)]
    detached: bool,
    #[pyo3(get)]
    branchable: bool,
    #[pyo3(get)]
    created_at: u64,
    #[pyo3(get)]
    pid: Option<i32>,
    #[pyo3(get)]
    cpus: u32,
    #[pyo3(get)]
    memory_mib: u32,
    #[pyo3(get)]
    storage_gib: u64,
    /// `(host, guest, protocol)` for each published port.
    #[pyo3(get)]
    ports: Vec<(u16, u16, String)>,
}

/// `(host, guest, protocol)` for each port `record` publishes.
fn record_ports(record: &smolvm::config::VmRecord) -> Vec<(u16, u16, String)> {
    record
        .ports
        .iter()
        .map(|&(h, g)| (h, g, "tcp".to_string()))
        .chain(
            record
                .udp_ports
                .iter()
                .map(|&(h, g)| (h, g, "udp".to_string())),
        )
        .collect()
}

/// Engine stop options from seconds a caller passed, ignoring negatives.
fn stop_options(
    drain_secs: Option<f64>,
    timeout_secs: Option<f64>,
) -> smolvm::embedded::StopOptions {
    let secs = |s: Option<f64>| {
        s.filter(|s| s.is_finite() && *s >= 0.0)
            .map(std::time::Duration::from_secs_f64)
    };
    smolvm::embedded::StopOptions {
        drain: secs(drain_secs),
        stop_timeout: secs(timeout_secs),
    }
}

/// Result of writing a portable live checkpoint to local disk.
#[pyclass]
#[derive(Clone)]
struct LocalCheckpointResult {
    #[pyo3(get)]
    size_bytes: u64,
    #[pyo3(get)]
    reused_bytes: u64,
    #[pyo3(get)]
    source_pause_ms: f64,
    #[pyo3(get)]
    elapsed_ms: f64,
}

fn to_image_info(i: smolvm_protocol::ImageInfo) -> ImageInfo {
    ImageInfo {
        reference: i.reference,
        digest: i.digest,
        size: i.size,
        architecture: i.architecture,
        os: i.os,
    }
}

/// Parse the Python `{env: [{key,value}], workdir, timeout_ms, user}` options
/// dict into the engine's `ExecOptions`.
fn parse_exec_opts(options: Option<&Bound<'_, PyDict>>) -> PyResult<ExecOptions> {
    let mut opts = ExecOptions::default();
    if let Some(d) = options {
        if let Some(w) = d.get_item("workdir")? {
            if !w.is_none() {
                opts.workdir = Some(w.extract()?);
            }
        }
        if let Some(t) = d.get_item("timeout_ms")? {
            if !t.is_none() {
                let ms: u64 = t.extract()?;
                if ms == 0 {
                    return Err(PyRuntimeError::new_err(format!(
                        "[{CONFIG_ERROR}] an exec timeout must be greater than zero"
                    )));
                }
                opts.timeout = Some(std::time::Duration::from_millis(ms));
            }
        }
        if let Some(u) = d.get_item("user")? {
            if !u.is_none() {
                opts.user = Some(u.extract()?);
            }
        }
        if let Some(i) = d.get_item("stdin")? {
            if !i.is_none() {
                opts.stdin = Some(i.extract()?);
            }
        }
        if let Some(e) = d.get_item("env")? {
            if !e.is_none() {
                for item in e.iter()? {
                    let kv = item?;
                    let kv = kv.downcast::<PyDict>()?;
                    let k: String = kv.get_item("key")?.unwrap().extract()?;
                    let v: String = kv.get_item("value")?.unwrap().extract()?;
                    opts.env.push((k, v));
                }
            }
        }
    }
    Ok(opts)
}

fn lossy(v: Vec<u8>) -> String {
    String::from_utf8_lossy(&v).into_owned()
}

/// Convert an engine `ExecEvent` into a Python dict the SDK layer yields:
/// `{kind: "stdout"|"stderr", data}` / `{kind: "exit", exit_code}` /
/// `{kind: "error", message}`. Mirrors smol-node's `ExecEvent` shape.
fn exec_event_to_dict(py: Python<'_>, ev: ExecEvent) -> PyResult<Py<PyDict>> {
    let d = PyDict::new_bound(py);
    match ev {
        ExecEvent::Stdout(b) => {
            d.set_item("kind", "stdout")?;
            d.set_item("data", lossy(b))?;
        }
        ExecEvent::Stderr(b) => {
            d.set_item("kind", "stderr")?;
            d.set_item("data", lossy(b))?;
        }
        ExecEvent::Exit(code) => {
            d.set_item("kind", "exit")?;
            d.set_item("exit_code", code)?;
        }
        ExecEvent::Error(m) => {
            d.set_item("kind", "error")?;
            d.set_item("message", m)?;
        }
    }
    Ok(d.into())
}

/// A live, incremental exec stream: a Python iterator whose `__next__` blocks
/// (off-GIL) for the next event from a worker thread driving the engine's
/// `exec_streaming_with_options`. Iteration ends (StopIteration) when the
/// command exits and the channel closes, or once the stream is killed.
#[pyclass]
struct ExecStream {
    // Mutex makes `&Receiver` Send so __next__ can recv inside `allow_threads`.
    rx: std::sync::Mutex<ExecStreamReceiver>,
    cancel: ExecCancel,
}

struct ExecStreamReceiver {
    rx: std::sync::mpsc::Receiver<ExecEvent>,
    decoder: Utf8ExecStream,
    done: bool,
}

impl ExecStreamReceiver {
    fn next(&mut self) -> Option<ExecEvent> {
        loop {
            if let Some(event) = self.decoder.pop() {
                return Some(event);
            }
            if self.done {
                return None;
            }
            match self.rx.recv() {
                Ok(event) => self.decoder.push(event),
                Err(_) => {
                    self.done = true;
                    self.decoder.finish();
                }
            }
        }
    }
}

fn source_policy(freeze_source: bool) -> ForkSourcePolicy {
    if freeze_source {
        ForkSourcePolicy::Freeze
    } else {
        ForkSourcePolicy::PlatformDefault
    }
}

#[pymethods]
impl ExecStream {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__(&self, py: Python<'_>) -> PyResult<Option<Py<PyDict>>> {
        if self.cancel.is_cancelled() {
            return Ok(None);
        }
        let received = py.allow_threads(|| self.rx.lock().expect("exec stream lock").next());
        match received {
            // A kill that raced this event wins: what the teardown produced is
            // not the command's output.
            Some(_) if self.cancel.is_cancelled() => Ok(None),
            Some(ev) => Ok(Some(exec_event_to_dict(py, ev)?)),
            None => Ok(None), // channel closed → command finished → StopIteration
        }
    }

    /// Kill the command (its whole process tree, or its container on an image
    /// machine) and end the stream. Safe from any thread, idempotent, and
    /// harmless once the command has exited.
    fn kill(&self) {
        self.cancel.cancel();
    }
}

/// Cancels a running `Machine.exec` from another thread.
#[pyclass]
#[derive(Clone, Default)]
struct ExecCanceller {
    cancel: ExecCancel,
}

#[pymethods]
impl ExecCanceller {
    #[new]
    fn new() -> Self {
        Self::default()
    }

    /// Kill the command, or keep it from starting. Idempotent.
    fn cancel(&self) {
        self.cancel.cancel();
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

/// Start `command` streaming on a worker thread, feeding `tx`.
fn spawn_exec_stream(
    name: String,
    command: Vec<String>,
    opts: ExecOptions,
    cancel: ExecCancel,
    tx: std::sync::mpsc::Sender<ExecEvent>,
) {
    std::thread::spawn(move || {
        let err_tx = tx.clone();
        let outcome = runtime().and_then(|rt| {
            rt.exec_streaming_with_options(&name, command, opts, &cancel, move |ev| {
                let _ = tx.send(ev);
            })
        });
        if let Err(e) = outcome {
            let (code, msg) = code_and_message(&e);
            let _ = err_tx.send(ExecEvent::Error(format!("[{code}] {msg}")));
        }
        // Senders drop here → channel closes → iterator raises StopIteration.
    });
}

/// The engine's credential policy for `config["credentials"]`, a list of
/// `{name, env_var, hosts, methods, value}` dicts, and the values supplied
/// with them by binding name.
#[allow(clippy::type_complexity)]
fn credential_policy(
    config: &Bound<'_, PyDict>,
) -> PyResult<(
    Option<smolvm_protocol::credentials::CredentialPolicy>,
    std::collections::BTreeMap<String, String>,
)> {
    let Some(list) = config.get_item("credentials")?.filter(|v| !v.is_none()) else {
        return Ok((None, Default::default()));
    };
    let entries: Vec<Bound<'_, PyDict>> = list.extract()?;
    if entries.is_empty() {
        return Ok((None, Default::default()));
    }
    let mut values = std::collections::BTreeMap::new();
    let mut credentials = Vec::with_capacity(entries.len());
    for entry in entries {
        let field = |key: &str| -> PyResult<Bound<'_, PyAny>> {
            entry
                .get_item(key)?
                .filter(|v| !v.is_none())
                .ok_or_else(|| {
                    PyRuntimeError::new_err(format!("[INVALID_CONFIG] a credential needs '{key}'"))
                })
        };
        let name: String = field("name")?.extract()?;
        let hosts: Vec<String> = field("hosts")?.extract()?;
        let methods: Option<Vec<String>> = entry
            .get_item("methods")?
            .filter(|v| !v.is_none())
            .map(|v| v.extract())
            .transpose()?;
        if let Some(value) = entry.get_item("value")?.filter(|v| !v.is_none()) {
            values.insert(name.clone(), value.extract::<String>()?);
        }
        credentials.push(smolvm_protocol::credentials::CredentialBinding {
            environment_variable: field("env_var")?.extract()?,
            allowed_hosts: hosts
                .into_iter()
                .map(|host| host.trim().to_ascii_lowercase())
                .collect(),
            injection_location: Default::default(),
            set_header: None,
            methods: methods.unwrap_or_else(|| {
                smolvm_protocol::credentials::DEFAULT_METHODS
                    .iter()
                    .map(|method| method.to_string())
                    .collect()
            }),
            name,
        });
    }
    Ok((
        Some(smolvm_protocol::credentials::CredentialPolicy { credentials }),
        values,
    ))
}

/// The machine a Python config dict asks for, as the spec the engine resolves
/// on every creation path, and the credential values it supplies. One
/// conversion for an image and a `.smolmachine` alike, so an option cannot
/// reach one and miss the other. Unset resources stay unset, so a pack's own
/// apply.
fn create_spec_from_config(
    config: &Bound<'_, PyDict>,
) -> PyResult<(
    String,
    smolvm::machine_spec::CreateSpec,
    std::collections::BTreeMap<String, String>,
)> {
    let name: String = config
        .get_item("name")?
        .ok_or_else(|| PyRuntimeError::new_err("[INVALID_CONFIG] config['name'] is required"))?
        .extract()?;
    let persistent: bool = match config.get_item("persistent")? {
        Some(v) if !v.is_none() => v.extract()?,
        _ => false,
    };
    let detached: bool = match config.get_item("detached")? {
        Some(value) if !value.is_none() => value.extract()?,
        _ => false,
    };
    let forkable: bool = match config.get_item("forkable")? {
        Some(v) if !v.is_none() => v.extract()?,
        _ => false,
    };
    // Map the Python `resources` dict → engine `VmResources` (mirrors
    // smol-node's `to_vm_resources`). `network`/`cpus`/`memory_mib` are
    // load-bearing — without `network=true` the guest can't pull images.
    let mut spec = smolvm::machine_spec::CreateSpec::default();
    if let Some(r) = config.get_item("resources")? {
        if let Ok(rd) = r.downcast::<PyDict>() {
            if let Some(v) = rd.get_item("cpus")? {
                if !v.is_none() {
                    spec.cpus = Some(v.extract()?);
                }
            }
            if let Some(v) = rd.get_item("memory_mib")? {
                if !v.is_none() {
                    spec.mem = Some(v.extract()?);
                }
            }
            if let Some(v) = rd.get_item("network")? {
                if !v.is_none() {
                    spec.net = v.extract()?;
                }
            }
            if let Some(v) = rd.get_item("allowed_cidrs")? {
                if !v.is_none() {
                    spec.allowed_cidrs = Some(v.extract()?);
                }
            }
            if let Some(v) = rd.get_item("allowed_hosts")? {
                if !v.is_none() {
                    spec.allowed_hosts = Some(v.extract()?);
                }
            }
            if let Some(v) = rd.get_item("storage_gib")? {
                if !v.is_none() {
                    spec.storage_gb = Some(v.extract()?);
                }
            }
            if let Some(v) = rd.get_item("overlay_gib")? {
                if !v.is_none() {
                    spec.overlay_gb = Some(v.extract()?);
                }
            }
            if let Some(v) = rd.get_item("gpu")? {
                if !v.is_none() {
                    spec.gpu = v.extract()?;
                }
            }
            if let Some(v) = rd.get_item("gpu_vram_mib")? {
                if !v.is_none() {
                    spec.gpu_vram_mib = Some(v.extract()?);
                }
            }
            if let Some(v) = rd.get_item("disk_durability")? {
                if !v.is_none() {
                    spec.disk_durability = Some(match v.extract::<String>()?.as_str() {
                        "full" => smolvm::data::resources::DiskDurability::Full,
                        "deferred" => smolvm::data::resources::DiskDurability::Deferred,
                        other => {
                            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                                "disk_durability must be \"full\" or \"deferred\", not {other:?}"
                            )))
                        }
                    });
                }
            }
            if let Some(v) = rd.get_item("cuda")? {
                if !v.is_none() {
                    spec.cuda = v.extract()?;
                }
            }
            if let Some(v) = rd.get_item("no_workspace")? {
                if !v.is_none() {
                    spec.no_workspace = v.extract()?;
                }
            }
        }
    }
    // Map the Python `mounts` list (dicts of {source, target, read_only, staged})
    // → engine `HostMount` (mirrors smol-node's `HostMount::try_from`).
    // `HostMount::new` validates the paths, so config errors surface here.
    let mut mounts: Vec<smolvm::agent::HostMount> = Vec::new();
    let mut remote_volumes: Vec<smolvm::remote_volume::RemoteVolume> = Vec::new();
    if let Some(m) = config.get_item("mounts")? {
        if !m.is_none() {
            for item in m.iter()? {
                let d = item?;
                let d = d.downcast::<PyDict>()?;
                let source: String = d
                    .get_item("source")?
                    .ok_or_else(|| {
                        PyRuntimeError::new_err("[CONFIG_ERROR] mount requires 'source'")
                    })?
                    .extract()?;
                let target: String = d
                    .get_item("target")?
                    .ok_or_else(|| {
                        PyRuntimeError::new_err("[CONFIG_ERROR] mount requires 'target'")
                    })?
                    .extract()?;
                let read_only: bool = match d.get_item("read_only")? {
                    Some(v) if !v.is_none() => v.extract()?,
                    _ => true,
                };
                let staged: bool = match d.get_item("staged")? {
                    Some(v) if !v.is_none() => v.extract()?,
                    _ => false,
                };
                if read_only && staged {
                    return Err(PyRuntimeError::new_err(
                        "[MOUNT_ERROR] a staged mount is writable and cannot also be read-only",
                    ));
                }
                // An `s3://` source is mounted inside the guest by the
                // agent, not bind-mounted from the host, so it must not go
                // through the host-directory validation below — which would
                // reject it as a missing directory.
                if smolvm::remote_volume::is_remote_source(&source) {
                    if staged {
                        return Err(PyRuntimeError::new_err(
                                "[MOUNT_ERROR] staged mode is only supported for local host directories",
                            ));
                    }
                    remote_volumes.push(
                        smolvm::remote_volume::from_parts(&source, &target, read_only)
                            .map_err(err)?,
                    );
                } else {
                    let mut mount =
                        smolvm::agent::HostMount::new(&source, &target, read_only).map_err(err)?;
                    mount.staged = staged;
                    mounts.push(mount);
                }
            }
        }
    }

    // Map the Python `ports` list (dicts of {host, guest}) → engine `PortMapping`.
    let mut ports: Vec<smolvm::data::network::PortMapping> = Vec::new();
    if let Some(p) = config.get_item("ports")? {
        if !p.is_none() {
            for item in p.iter()? {
                let d = item?;
                let d = d.downcast::<PyDict>()?;
                let host: u16 = d
                    .get_item("host")?
                    .ok_or_else(|| PyRuntimeError::new_err("[CONFIG_ERROR] port requires 'host'"))?
                    .extract()?;
                let guest: u16 = d
                    .get_item("guest")?
                    .ok_or_else(|| PyRuntimeError::new_err("[CONFIG_ERROR] port requires 'guest'"))?
                    .extract()?;
                ports.push(smolvm::data::network::PortMapping::new(host, guest));
            }
        }
    }

    let mut env = Vec::new();
    if let Some(value) = config.get_item("env")? {
        if !value.is_none() {
            let values = value.downcast::<PyDict>()?;
            for (key, value) in values.iter() {
                env.push((key.extract()?, value.extract()?));
            }
        }
    }
    let workdir = config
        .get_item("workdir")?
        .filter(|value| !value.is_none())
        .map(|value| value.extract())
        .transpose()?;
    let user = config
        .get_item("user")?
        .filter(|value| !value.is_none())
        .map(|value| value.extract())
        .transpose()?;
    let command: Vec<String> = config
        .get_item("command")?
        .filter(|value| !value.is_none())
        .map(|value| value.extract())
        .transpose()?
        .unwrap_or_default();

    let (credentials, credential_values) = credential_policy(config)?;
    let labels = match config.get_item("labels")? {
        Some(value) if !value.is_none() => value.extract()?,
        _ => std::collections::BTreeMap::new(),
    };
    spec.labels = labels;
    spec.mounts = mounts;
    spec.remote_volumes = remote_volumes;
    spec.ports = ports;
    spec.env = env;
    spec.workdir = workdir;
    spec.user = user;
    spec.cmd = (!command.is_empty()).then_some(command);
    spec.credentials = credentials;
    spec.forkable = forkable;
    spec.ephemeral = !persistent;
    spec.detached = detached;
    Ok((name, spec, credential_values))
}

/// A microVM sandbox handle. Mirrors `smol-node`'s `NapiMachine`.
#[pyclass]
struct Machine {
    name: String,
}

#[pymethods]
impl Machine {
    /// Create (and register) a machine. Does not boot until `start()`.
    #[new]
    fn new(py: Python<'_>, config: &Bound<'_, PyDict>) -> PyResult<Self> {
        let (name, spec, credential_values) = create_spec_from_config(config)?;
        let image: Option<String> = match config.get_item("image")? {
            Some(v) if !v.is_none() => {
                let image: String = v.extract()?;
                Some(
                    py.allow_threads(|| {
                        use smolvm::data::image_source::{classify, resolve, ResolvedImage};
                        resolve(classify(&image)).map(|resolved| match resolved {
                            ResolvedImage::Registry(reference)
                            | ResolvedImage::Local { reference, .. } => reference,
                        })
                    })
                    .map_err(err)?,
                )
            }
            _ => None,
        };
        let runtime = runtime().map_err(err)?;
        py.allow_threads(|| runtime.create_machine_with_spec(&name, image.as_deref(), &spec))
            .map_err(err)?;
        // Held in memory for this machine's starts in this process; a binding
        // without a value is read from this process's environment instead.
        if !credential_values.is_empty() {
            runtime
                .supply_credential_values(&name, credential_values)
                .map_err(err)?;
        }
        Ok(Self { name })
    }

    /// Whether this host can run local machines, answered without booting
    /// one: `/dev/kvm` access on Linux and a locatable libkrun everywhere, the
    /// checks a start would fail on. Returns `(available, code, reason)`.
    #[staticmethod]
    fn check_host() -> (bool, Option<String>, Option<String>) {
        let unavailable = |e: SmolvmError| {
            let (code, reason) = code_and_message(&e);
            (false, Some(code.to_string()), Some(reason))
        };
        #[cfg(target_os = "linux")]
        if let Err(e) = smolvm::platform::linux::check_kvm_available() {
            return unavailable(e);
        }
        #[cfg(windows)]
        if let Err(err) = crate::windows_host::check_whp() {
            return unavailable(smolvm::Error::HypervisorUnavailable(err));
        }
        if smolvm::agent::find_lib_dir().is_none() {
            return unavailable(SmolvmError::HypervisorUnavailable(
                "libkrun was not found; reinstall the SDK or set SMOLVM_LIB_DIR".into(),
            ));
        }
        (true, None, None)
    }

    /// Attach to an existing machine by name, starting it if stopped
    /// (start-or-reconnect). Re-opens a persisted machine in a new process —
    /// backs the SDK's local `Machine.connect()`.
    #[staticmethod]
    #[pyo3(signature = (name, interceptor_address=None, interceptor_token=None))]
    fn connect(
        py: Python<'_>,
        name: String,
        interceptor_address: Option<String>,
        interceptor_token: Option<String>,
    ) -> PyResult<Self> {
        let interceptor = parse_interceptor(interceptor_address, interceptor_token)?;
        let runtime = runtime().map_err(err)?;
        // Attach to saved execution without starting a fresh VM over its checkpoint.
        // Restoring the paused VM remains an explicit resume operation.
        let has_saved_execution = matches!(runtime.state(&name).as_str(), "paused" | "pausing")
            && runtime
                .list_machines()
                .map_err(err)?
                .iter()
                .any(|record| record.name == name && record.paused_checkpoint.is_some());
        if has_saved_execution {
            // The binding was checked above and is the caller's to give again
            // at `resume`, which is what installs it: a paused machine has no
            // VMM to bind.
            return Ok(Self { name });
        }
        py.allow_threads(|| runtime.connect_or_start_machine_with_interceptor(&name, interceptor))
            .map_err(err)?;
        Ok(Self { name })
    }

    /// Open a handle to an existing machine without starting it. Raises
    /// `[NOT_FOUND]` when no machine has that name.
    #[staticmethod]
    fn open(name: String) -> PyResult<Self> {
        let runtime = runtime().map_err(err)?;
        match runtime.machine_record(&name).map_err(err)? {
            Some(_) => Ok(Self { name }),
            None => Err(PyRuntimeError::new_err(format!(
                "[NOT_FOUND] machine '{name}' not found"
            ))),
        }
    }

    /// Delete a machine by name, running or not, without booting it. One
    /// that does not exist is already deleted.
    #[staticmethod]
    #[pyo3(signature = (name, drain_secs=None))]
    fn delete_by_name(py: Python<'_>, name: String, drain_secs: Option<f64>) -> PyResult<()> {
        let runtime = runtime().map_err(err)?;
        let options = stop_options(drain_secs, None);
        py.allow_threads(|| runtime.delete_machine_with(&name, &options))
            .map_err(err)
    }

    /// Create the stopped machine `name` from a `.smolmachine` artifact. The
    /// pack supplies defaults and `config` overrides them, by the rules the
    /// engine applies on every creation path; an option a live checkpoint
    /// cannot take is refused by name. `config["image"]` names the pack and is
    /// otherwise ignored.
    #[staticmethod]
    #[pyo3(signature = (name, pack, config=None))]
    fn create_from_pack(
        py: Python<'_>,
        name: String,
        pack: String,
        config: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        let network_disabled = match config {
            Some(c) => match c.get_item("resources")? {
                Some(r) => match r.downcast::<PyDict>() {
                    Ok(rd) => match rd.get_item("network")? {
                        Some(v) if !v.is_none() => !v.extract::<bool>()?,
                        _ => false,
                    },
                    Err(_) => false,
                },
                None => false,
            },
            None => false,
        };
        let (mut spec, credential_values) = match config {
            Some(config) => {
                let (_, spec, values) = create_spec_from_config(config)?;
                (spec, values)
            }
            None => Default::default(),
        };
        // A pack carries its own outbound policy, and `net: false` in a spec
        // only says the caller did not ask for networking, so it inherits the
        // pack's. A caller who said `network=False` gets egress off, set by
        // the create itself: the machine never exists with the pack's policy.
        if network_disabled {
            spec.egress = Some(smolvm::data::network::EgressPolicy {
                network: false,
                cidrs: Vec::new(),
                hosts: Vec::new(),
            });
        }
        let runtime = runtime().map_err(err)?;
        py.allow_threads(|| {
            runtime.create_machine_from_pack_with(&name, std::path::Path::new(&pack), &spec)
        })
        .map_err(err)?;
        if !credential_values.is_empty() {
            runtime
                .supply_credential_values(&name, credential_values)
                .map_err(err)?;
        }
        Ok(Self { name })
    }

    /// `(host, guest, protocol)` for each published port, running or not.
    fn published_ports(&self) -> PyResult<Vec<(u16, u16, String)>> {
        let runtime = runtime().map_err(err)?;
        let record = runtime
            .machine_record(&self.name)
            .map_err(err)?
            .ok_or_else(|| {
                PyRuntimeError::new_err(format!("[NOT_FOUND] machine '{}' not found", self.name))
            })?;
        Ok(record_ports(&record))
    }

    /// Make `ports` (`(host, guest, protocol)` tuples) the published set. A
    /// running machine changes TCP ports now; UDP ones need it stopped.
    fn set_ports(&self, py: Python<'_>, ports: Vec<(u16, u16, String)>) -> PyResult<()> {
        let mappings = ports
            .into_iter()
            .map(|(host, guest, protocol)| {
                let protocol = match protocol.as_str() {
                    "tcp" | "" => smolvm::data::network::PortProtocol::Tcp,
                    "udp" => smolvm::data::network::PortProtocol::Udp,
                    other => {
                        return Err(PyRuntimeError::new_err(format!(
                            "[{CONFIG_ERROR}] unknown port protocol '{other}': use tcp or udp"
                        )))
                    }
                };
                Ok(smolvm::data::network::PortMapping::with_protocol(
                    host, guest, protocol,
                ))
            })
            .collect::<PyResult<Vec<_>>>()?;
        let runtime = runtime().map_err(err)?;
        py.allow_threads(|| runtime.set_ports(&self.name, &mappings))
            .map_err(err)
    }

    /// Replace this stopped machine's outbound network policy: networking off,
    /// or on with an allow list of `cidrs` and `hosts` (both empty allows any
    /// host).
    fn set_egress_policy(
        &self,
        py: Python<'_>,
        network: bool,
        cidrs: Vec<String>,
        hosts: Vec<String>,
    ) -> PyResult<()> {
        let runtime = runtime().map_err(err)?;
        let policy = smolvm::data::network::EgressPolicy {
            network,
            cidrs,
            hosts,
        };
        py.allow_threads(|| runtime.set_egress_policy(&self.name, &policy))
            .map_err(err)
    }

    /// Replace this machine's credential bindings, created or running, with
    /// `credentials` (dicts as in a create config). A binding's `value` is
    /// held in this process's memory; values held for a binding that stays
    /// are kept. A running machine takes the change at once, unless it booted
    /// without bindings: then it takes them from its next start.
    fn set_credentials(&self, py: Python<'_>, credentials: Bound<'_, PyAny>) -> PyResult<()> {
        let config = PyDict::new_bound(py);
        config.set_item("credentials", credentials)?;
        let (policy, values) = credential_policy(&config)?;
        let runtime = runtime().map_err(err)?;
        py.allow_threads(|| {
            runtime.set_credential_bindings(&self.name, policy.unwrap_or_default(), values)
        })
        .map(drop)
        .map_err(err)
    }

    /// Hand this machine new values for its credential bindings, by binding
    /// name, held in this process's memory. A running machine's next request
    /// to a bound host carries them, with no restart.
    fn update_credential_values(
        &self,
        py: Python<'_>,
        values: std::collections::BTreeMap<String, String>,
    ) -> PyResult<()> {
        let runtime = runtime().map_err(err)?;
        py.allow_threads(|| runtime.supply_credential_values(&self.name, values))
            .map_err(err)
    }

    /// Publish a new loopback TCP listener with no free-port probe/rebind gap.
    fn publish_atomic(&self, py: Python<'_>, guest: u16) -> PyResult<u16> {
        let runtime = runtime().map_err(err)?;
        py.allow_threads(|| runtime.publish_atomic(&self.name, guest))
            .map_err(err)
    }

    /// Pack this stopped machine into a `.smolmachine`; returns its path.
    fn pack(&self, py: Python<'_>, output: String) -> PyResult<String> {
        let runtime = runtime().map_err(err)?;
        py.allow_threads(|| runtime.pack_machine(&self.name, std::path::Path::new(&output)))
            .map_err(err)
            .map(|path| path.to_string_lossy().into_owned())
    }

    /// List every machine in the host's shared database, without starting it.
    #[staticmethod]
    fn list(py: Python<'_>) -> PyResult<Vec<LocalMachineSummary>> {
        let runtime = runtime().map_err(err)?;
        py.allow_threads(|| {
            runtime.list_machines().map(|records| {
                records
                    .into_iter()
                    .map(|record| {
                        let state = runtime.state(&record.name);
                        // The record keeps its last PID after the process is
                        // gone; report one only while the state says it runs.
                        let pid = record.pid.filter(|_| state == "running");
                        LocalMachineSummary {
                            cpus: u32::from(record.cpus),
                            memory_mib: record.mem,
                            storage_gib: record
                                .storage_gb
                                .unwrap_or(smolvm::storage::DEFAULT_STORAGE_SIZE_GIB),
                            ports: record_ports(&record),
                            state,
                            pid,
                            detached: record.detached,
                            labels: record
                                .labels
                                .iter()
                                .map(|(k, v)| (k.clone(), v.clone()))
                                .collect(),
                            branchable: record.forkable_on_start(),
                            persistent: !record.ephemeral,
                            image: record.display_image().map(str::to_owned),
                            created_at: record.created_at,
                            name: record.name,
                        }
                    })
                    .collect()
            })
        })
        .map_err(err)
    }

    /// Create a stopped machine from a portable live checkpoint on disk.
    #[staticmethod]
    fn restore_checkpoint(py: Python<'_>, name: String, artifact: String) -> PyResult<Self> {
        let runtime = runtime().map_err(err)?;
        py.allow_threads(|| {
            runtime.restore_checkpoint_machine(&name, std::path::Path::new(&artifact))
        })
        .map_err(err)?;
        Ok(Self { name })
    }

    /// Export a stored checkpoint directory as one portable checkpoint file.
    #[staticmethod]
    fn export_checkpoint(source: String, output: String) -> PyResult<u64> {
        smolvm::checkpoint_store::export(
            std::path::Path::new(&source),
            std::path::Path::new(&output),
        )
        .map_err(|error| PyRuntimeError::new_err(format!("export checkpoint: {error}")))
    }

    /// Trust an image digest resolved at most `seconds` ago instead of asking the
    /// registry on every first start; 0 turns it off. Applies to this process.
    #[staticmethod]
    fn set_seed_digest_ttl(seconds: u64) {
        smolvm::embedded::set_seed_digest_ttl(seconds);
    }

    /// Remove objects that no retained checkpoint in a local store references.
    #[staticmethod]
    fn prune_checkpoint_store(store: String) -> PyResult<u64> {
        smolvm::checkpoint_store::prune(std::path::Path::new(&store))
            .map_err(|error| PyRuntimeError::new_err(format!("prune checkpoint store: {error}")))
    }

    #[getter]
    fn name(&self) -> String {
        self.name.clone()
    }

    fn state(&self, py: Python<'_>) -> PyResult<String> {
        let runtime = runtime().map_err(err)?;
        Ok(py.allow_threads(|| runtime.state(&self.name)))
    }

    fn host_port(&self, py: Python<'_>, guest_port: u16) -> PyResult<Option<u16>> {
        let runtime = runtime().map_err(err)?;
        py.allow_threads(|| runtime.host_port(&self.name, guest_port))
            .map_err(err)
    }

    fn guest_ports(&self, py: Python<'_>) -> PyResult<Vec<u16>> {
        let runtime = runtime().map_err(err)?;
        py.allow_threads(|| runtime.guest_ports(&self.name))
            .map_err(err)
    }

    #[pyo3(signature = (interceptor_address=None, interceptor_token=None))]
    fn start(
        &self,
        py: Python<'_>,
        interceptor_address: Option<String>,
        interceptor_token: Option<String>,
    ) -> PyResult<()> {
        let interceptor = parse_interceptor(interceptor_address, interceptor_token)?;
        let runtime = runtime().map_err(err)?;
        py.allow_threads(|| runtime.start_machine_with_interceptor(&self.name, interceptor))
            .map_err(err)
    }

    /// Start this machine as a forkable fork base (memfd-backed guest RAM +
    /// control socket) so it can later be `fork()`-ed.
    fn start_forkable(&self, py: Python<'_>) -> PyResult<()> {
        let runtime = runtime().map_err(err)?;
        py.allow_threads(|| runtime.start_forkable_machine(&self.name))
            .map_err(err)
    }

    /// Capture this running checkpointable machine to local disk.
    #[pyo3(signature = (output, store=None))]
    fn checkpoint(
        &self,
        py: Python<'_>,
        output: String,
        store: Option<String>,
    ) -> PyResult<LocalCheckpointResult> {
        let runtime = runtime().map_err(err)?;
        let result = py
            .allow_threads(|| {
                let options = smolvm::portable_checkpoint::CaptureOptions {
                    store_dir: store.map(std::path::PathBuf::from),
                    rootfs_dir: Some(smolvm::agent::AgentManager::default_rootfs_path()?),
                    ..Default::default()
                };
                runtime.checkpoint_machine(&self.name, std::path::Path::new(&output), &options)
            })
            .map_err(err)?;
        Ok(LocalCheckpointResult {
            size_bytes: result.size_bytes,
            reused_bytes: result.reused_bytes,
            source_pause_ms: result.source_pause.as_secs_f64() * 1000.0,
            elapsed_ms: result.elapsed.as_secs_f64() * 1000.0,
        })
    }

    /// Grow this running machine without rebooting it. Sizes are totals.
    /// Every target is checked before anything changes, then RAM, CPUs and
    /// disks are applied in that order.
    /// Returns `(cpus, memory_mib, storage_gib, overlay_gib)` afterwards.
    #[pyo3(signature = (cpus=None, memory_mib=None, storage_gib=None, overlay_gib=None))]
    fn resize(
        &self,
        py: Python<'_>,
        cpus: Option<u8>,
        memory_mib: Option<u32>,
        storage_gib: Option<u64>,
        overlay_gib: Option<u64>,
    ) -> PyResult<(u8, u32, Option<u64>, Option<u64>)> {
        use smolvm::embedded::ResizeSpec;
        // RAM first: its host headroom check is the likeliest refusal, and it
        // refuses before anything changes.
        let mut steps = Vec::new();
        if let Some(memory_mib) = memory_mib {
            steps.push(ResizeSpec {
                memory_mib: Some(memory_mib),
                ..Default::default()
            });
        }
        if let Some(cpus) = cpus {
            steps.push(ResizeSpec {
                cpus: Some(cpus),
                ..Default::default()
            });
        }
        if storage_gib.is_some() || overlay_gib.is_some() {
            steps.push(ResizeSpec {
                storage_gib,
                overlay_gib,
                ..Default::default()
            });
        }
        if steps.is_empty() {
            return Err(PyRuntimeError::new_err(
                "resize needs at least one of cpus, memory_mb, storage_gb or overlay_gb",
            ));
        }
        let runtime = runtime().map_err(err)?;
        let record = py
            .allow_threads(|| {
                smolvm::agent::live_resize::check_targets(
                    &smolvm::db::SmolvmDb::open()?,
                    &self.name,
                    cpus,
                    memory_mib,
                    storage_gib,
                    overlay_gib,
                )?;
                let mut record = None;
                for step in steps {
                    record = Some(runtime.resize_machine(&self.name, step)?);
                }
                Ok::<_, SmolvmError>(record)
            })
            .map_err(err)?
            .expect("at least one resize step");
        Ok((
            record.cpus,
            record.mem,
            record.storage_gb,
            record.overlay_gb,
        ))
    }

    /// Copy guest-local staged mounts back to their host sources.
    fn sync(&self, py: Python<'_>) -> PyResult<()> {
        let runtime = runtime().map_err(err)?;
        py.allow_threads(|| runtime.sync_machine(&self.name))
            .map_err(err)
    }

    /// Fork this running, forkable machine into a new clone via copy-on-write
    /// live RAM + disks (same host). `ports` are `(host, guest)` inbound forwards
    /// for the clone. `freeze_source` keeps this machine paused as a reusable
    /// branch base. Returns a handle to the running clone.
    #[pyo3(signature = (name, ports=None, checkpointable=false, freeze_source=false, keep_machine_id=false))]
    fn fork(
        &self,
        py: Python<'_>,
        name: String,
        ports: Option<Vec<(u16, u16)>>,
        checkpointable: bool,
        freeze_source: bool,
        keep_machine_id: bool,
    ) -> PyResult<Self> {
        let pinned = ports.unwrap_or_default();
        let runtime = runtime().map_err(err)?;
        py.allow_threads(|| {
            runtime.fork_machine_opts(
                &self.name,
                &name,
                &pinned,
                smolvm::embedded::ForkOptions {
                    checkpointable,
                    keep_machine_id,
                    source_policy: source_policy(freeze_source),
                    ..Default::default()
                },
            )
        })
        .map_err(err)?;
        Ok(Machine { name })
    }

    /// Fork many clones from one snapshot and boot them in bounded parallel
    /// waves. Transactional: an error removes every clone in this call.
    #[pyo3(signature = (names, ports=None, parallel=8, freeze_source=false, keep_machine_id=false))]
    fn fork_batch(
        &self,
        py: Python<'_>,
        names: Vec<String>,
        ports: Option<Vec<(u16, u16)>>,
        parallel: usize,
        freeze_source: bool,
        keep_machine_id: bool,
    ) -> PyResult<Vec<Self>> {
        let pinned = ports.unwrap_or_default();
        let runtime = runtime().map_err(err)?;
        py.allow_threads(|| {
            runtime.fork_machines_opts(
                &self.name,
                &names,
                &pinned,
                parallel,
                smolvm::embedded::ForkOptions {
                    keep_machine_id,
                    source_policy: source_policy(freeze_source),
                    ..Default::default()
                },
            )
        })
        .map_err(err)?;
        Ok(names.into_iter().map(|name| Machine { name }).collect())
    }

    /// Start a command without waiting for it and return its guest pid. It
    /// keeps running after this returns; it takes no stdin and no timeout.
    #[pyo3(signature = (command, options=None))]
    fn exec_background(
        &self,
        py: Python<'_>,
        command: Vec<String>,
        options: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<u32> {
        let opts = parse_exec_opts(options)?;
        let runtime = runtime().map_err(err)?;
        py.allow_threads(|| runtime.exec_background(&self.name, command, opts))
            .map_err(err)
    }

    /// Run a command and wait for it. With `cancel`, another thread can kill
    /// it through that `ExecCanceller`; the call then raises `[CANCELLED]`.
    #[pyo3(signature = (command, options=None, cancel=None))]
    fn exec(
        &self,
        py: Python<'_>,
        command: Vec<String>,
        options: Option<&Bound<'_, PyDict>>,
        cancel: Option<ExecCanceller>,
    ) -> PyResult<ExecResult> {
        let opts = parse_exec_opts(options)?;
        let runtime = runtime().map_err(err)?;
        let Some(cancel) = cancel else {
            let (code, out, errb) = py
                .allow_threads(|| runtime.exec_with_options(&self.name, command, opts))
                .map_err(err)?;
            return Ok(ExecResult {
                exit_code: code,
                stdout: lossy(out),
                stderr: lossy(errb),
            });
        };
        // The streaming path is the cancellable one; gather its output here.
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut exit_code = None;
        let mut failure = None;
        py.allow_threads(|| {
            runtime.exec_streaming_with_options(&self.name, command, opts, &cancel.cancel, |ev| {
                match ev {
                    ExecEvent::Stdout(b) => stdout.extend_from_slice(&b),
                    ExecEvent::Stderr(b) => stderr.extend_from_slice(&b),
                    ExecEvent::Exit(code) => exit_code = Some(code),
                    ExecEvent::Error(m) => failure = Some(m),
                }
            })
        })
        .map_err(err)?;
        if cancel.cancel.is_cancelled() {
            return Err(PyRuntimeError::new_err(
                "[CANCELLED] the command was killed",
            ));
        }
        if let Some(message) = failure {
            return Err(PyRuntimeError::new_err(format!(
                "[{SMOLVM_ERROR}] {message}"
            )));
        }
        Ok(ExecResult {
            exit_code: exit_code.unwrap_or(-1),
            stdout: lossy(stdout),
            stderr: lossy(stderr),
        })
    }

    #[pyo3(signature = (image, command, options=None))]
    fn run(
        &self,
        py: Python<'_>,
        image: String,
        command: Vec<String>,
        options: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<ExecResult> {
        let opts = parse_exec_opts(options)?;
        if opts.user.is_some() {
            return Err(PyRuntimeError::new_err(format!(
                "[{CONFIG_ERROR}] a per-command user is not supported by run(image, ...); \
                 create a machine from the image and exec as the user instead"
            )));
        }
        let runtime = runtime().map_err(err)?;
        let (code, out, errb) = py
            .allow_threads(|| {
                runtime.run(
                    &self.name,
                    &image,
                    command,
                    opts.env,
                    opts.workdir,
                    opts.timeout,
                )
            })
            .map_err(err)?;
        Ok(ExecResult {
            exit_code: code,
            stdout: lossy(out),
            stderr: lossy(errb),
        })
    }

    /// Execute a command and stream its output LIVE. Returns an `ExecStream`
    /// iterator yielding `{kind, ...}` dicts as output arrives (no buffering).
    /// A worker thread drives the engine and feeds an mpsc channel; the iterator
    /// blocks off-GIL for each event and stops when the command exits.
    /// `ExecStream.kill()` kills the command.
    #[pyo3(signature = (command, options=None))]
    fn exec_stream(
        &self,
        command: Vec<String>,
        options: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<ExecStream> {
        let opts = parse_exec_opts(options)?;
        let cancel = ExecCancel::new();
        let (tx, rx) = std::sync::mpsc::channel::<ExecEvent>();
        spawn_exec_stream(self.name.clone(), command, opts, cancel.clone(), tx);
        Ok(ExecStream {
            rx: std::sync::Mutex::new(ExecStreamReceiver {
                rx,
                decoder: Utf8ExecStream::default(),
                done: false,
            }),
            cancel,
        })
    }

    fn read_file<'py>(&self, py: Python<'py>, path: String) -> PyResult<Bound<'py, PyBytes>> {
        let runtime = runtime().map_err(err)?;
        let data = py
            .allow_threads(|| runtime.read_file(&self.name, &path))
            .map_err(err)?;
        Ok(PyBytes::new_bound(py, &data))
    }

    #[pyo3(signature = (path, data, mode=None))]
    fn write_file(
        &self,
        py: Python<'_>,
        path: String,
        data: Vec<u8>,
        mode: Option<u32>,
    ) -> PyResult<()> {
        let runtime = runtime().map_err(err)?;
        py.allow_threads(|| runtime.write_file(&self.name, &path, data, mode))
            .map_err(err)
    }

    fn pull_image(&self, py: Python<'_>, image: String) -> PyResult<ImageInfo> {
        let runtime = runtime().map_err(err)?;
        let i = py
            .allow_threads(|| runtime.pull_image(&self.name, &image))
            .map_err(err)?;
        Ok(to_image_info(i))
    }

    fn list_images(&self, py: Python<'_>) -> PyResult<Vec<ImageInfo>> {
        let runtime = runtime().map_err(err)?;
        let imgs = py
            .allow_threads(|| runtime.list_images(&self.name))
            .map_err(err)?;
        Ok(imgs.into_iter().map(to_image_info).collect())
    }

    #[pyo3(signature = (drain_secs=None, timeout_secs=None))]
    fn stop(
        &self,
        py: Python<'_>,
        drain_secs: Option<f64>,
        timeout_secs: Option<f64>,
    ) -> PyResult<()> {
        let runtime = runtime().map_err(err)?;
        let options = stop_options(drain_secs, timeout_secs);
        py.allow_threads(|| runtime.stop_machine_with(&self.name, &options))
            .map_err(err)
    }

    fn pause(&self, py: Python<'_>) -> PyResult<()> {
        let runtime = runtime().map_err(err)?;
        py.allow_threads(|| runtime.pause_machine(&self.name))
            .map_err(err)
    }

    /// Resume saved execution. A machine that needs an egress interceptor
    /// takes its binding again here: it is never saved with the pause.
    #[pyo3(signature = (interceptor_address=None, interceptor_token=None))]
    fn resume(
        &self,
        py: Python<'_>,
        interceptor_address: Option<String>,
        interceptor_token: Option<String>,
    ) -> PyResult<()> {
        let interceptor = parse_interceptor(interceptor_address, interceptor_token)?;
        let runtime = runtime().map_err(err)?;
        py.allow_threads(|| {
            runtime
                .resume_machine_with(
                    &self.name,
                    smolvm::embedded::ResumeOptions {
                        external_interceptor: interceptor,
                        ..Default::default()
                    },
                )
                .map(|_| ())
        })
        .map_err(err)
    }

    #[pyo3(signature = (drain_secs=None))]
    fn delete(&self, py: Python<'_>, drain_secs: Option<f64>) -> PyResult<()> {
        let runtime = runtime().map_err(err)?;
        let options = stop_options(drain_secs, None);
        py.allow_threads(|| runtime.delete_machine_with(&self.name, &options))
            .map_err(err)
    }
}

/// Register the boot helper, library directory and agent rootfs tarball bundled in the wheel
/// with the engine, in-process. Replaces exporting SMOLVM_BOOT_BINARY / SMOLVM_LIB_DIR /
/// SMOLVM_AGENT_ROOTFS_TAR into the environment, which every subprocess the embedding program
/// started inherited: a `smolvm` CLI spawned from Python then booted machines with this
/// wheel's helper, which exits when its parent does.
#[pyfunction]
#[pyo3(signature = (boot_binary=None, lib_dir=None, agent_rootfs_tar=None, data_dir=None))]
fn configure_bundle(
    boot_binary: Option<String>,
    lib_dir: Option<String>,
    agent_rootfs_tar: Option<String>,
    data_dir: Option<String>,
) -> PyResult<()> {
    // Select the constructor's data root before the engine resolves any paths.
    // Without the option, use the engine default.
    if let Some(data_dir) = data_dir {
        smolvm::process::apply_data_root(std::path::Path::new(&data_dir));
    }
    let bundle = smolvm::embedded::bundle::Bundle {
        boot_binary: boot_binary.map(Into::into),
        lib_dir: lib_dir.map(Into::into),
        agent_rootfs_tar: agent_rootfs_tar.map(Into::into),
    };
    smolvm::embedded::bundle::set_bundle(bundle).map_err(|rejected| {
        PyRuntimeError::new_err(format!(
            "the engine's bundle paths were already set differently: {rejected:?}"
        ))
    })
}

#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(configure_bundle, m)?)?;
    m.add_class::<Machine>()?;
    m.add_class::<LocalMachineSummary>()?;
    m.add_class::<ExecResult>()?;
    m.add_class::<ImageInfo>()?;
    m.add_class::<LocalCheckpointResult>()?;
    m.add_class::<ExecStream>()?;
    m.add_class::<ExecCanceller>()?;
    Ok(())
}
