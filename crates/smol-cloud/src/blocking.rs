//! A synchronous client for the control plane.
//!
//! Blocking because the callers that needed this crate extracted were not
//! already async. An async caller can use [`crate::types`] and
//! [`crate::credentials`] with its own HTTP client.

mod download;
mod placement;
mod preflight;
#[cfg(test)]
mod tenant_tests;
mod upload;

use std::io::{BufRead, BufReader, Read};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;

use crate::credentials::Credentials;
use crate::error::{Error, ErrorKind, Result};
use crate::types::{
    BranchBatch, Checkpoint, CheckpointExecution, CheckpointRestore, CheckpointUpload, Command,
    CommandOutput, CreateMachine, CredentialInfo, IdleAction, JobOutput, JobRequest, Machine,
    MachineCacheDisk, MachineJob, Network, Port, SetCredential, Share, Usage,
};

/// Ordinary calls are short: a hung request must not block a caller forever.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The slowest link a file transfer is given time for: a large file over a
/// slow uplink must not fail at [`REQUEST_TIMEOUT`] while it is still moving.
pub const TRANSFER_FLOOR_BYTES_PER_SEC: u64 = 256 * 1024;

/// The largest file the cloud's file routes accept.
pub const MAX_FILE_BYTES: u64 = 100 * 1024 * 1024;

/// How long a transfer of `bytes` may take: [`REQUEST_TIMEOUT`] plus the time
/// `bytes` needs at [`TRANSFER_FLOOR_BYTES_PER_SEC`].
pub fn transfer_timeout(bytes: u64) -> Duration {
    REQUEST_TIMEOUT + Duration::from_secs(bytes.div_ceil(TRANSFER_FLOOR_BYTES_PER_SEC))
}
/// Starting can include a cold image pull, so it gets its own long window.
pub const START_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Capture can take minutes on a large machine.
pub const CHECKPOINT_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Parts of a checkpoint upload in flight at once.
const UPLOAD_PARALLELISM: usize = 4;
/// Tries per part before an upload gives up.
const UPLOAD_PART_ATTEMPTS: u32 = 4;
/// One part is at most a few GiB; allow for a slow home uplink.
const UPLOAD_PART_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);
/// Grace before the agent probe stands in for `ready`, so the flag keeps first
/// refusal and the probe never preempts a machine about to flip.
const NO_PORT_PROBE_GRACE: Duration = Duration::from_secs(2);
/// Retries for a retryable response when the caller sets none.
pub const DEFAULT_MAX_RETRIES: u32 = 3;
/// Longest single wait between retries, whatever `Retry-After` asks.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(30);

/// One event from a running command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    /// A chunk of stdout.
    Stdout(String),
    /// A chunk of stderr.
    Stderr(String),
    /// The command exited. Always last.
    Exit(i32),
    /// The stream itself failed.
    Error(String),
}

/// What a request carries, if anything.
enum Body<'a> {
    None,
    Json(serde_json::Value),
    Bytes(&'a [u8]),
}

/// A client for one control plane.
#[derive(Debug, Clone)]
pub struct Client {
    credentials: Credentials,
    tenant: Option<reqwest::header::HeaderValue>,
    http: reqwest::blocking::Client,
    /// Streams and uploads: async so network waits can be cancelled.
    stream_http: reqwest::Client,
    max_retries: u32,
}

impl Client {
    /// Build a client for these credentials.
    pub fn new(credentials: Credentials) -> Result<Self> {
        let http = reqwest::blocking::Client::builder().build().map_err(|e| {
            Error::new(ErrorKind::Connection, format!("build the HTTP client: {e}"))
        })?;
        // Each stream runs on its own short-lived runtime, and a pooled
        // connection is bound to the runtime that opened it, so never reuse one.
        let stream_http = reqwest::Client::builder()
            .connect_timeout(REQUEST_TIMEOUT)
            .pool_max_idle_per_host(0)
            .build()
            .map_err(|e| {
                Error::new(ErrorKind::Connection, format!("build the HTTP client: {e}"))
            })?;
        Ok(Self {
            credentials,
            tenant: None,
            http,
            stream_http,
            max_retries: DEFAULT_MAX_RETRIES,
        })
    }

    /// How many times a request the server marks retryable is sent again,
    /// waiting as its `Retry-After` asks. A 429 is retried for any call; a
    /// 502/503/504 only for calls that are safe to repeat (reads, deletes,
    /// start/stop/resume), never for exec or create, which could run twice.
    /// Default [`DEFAULT_MAX_RETRIES`]; 0 turns retries off.
    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    /// Scope every control-plane call to this account's stable tenant ID.
    /// Clones and streams keep the selection; a refusal never falls back to
    /// the credential's personal account. Object-storage uploads carry neither
    /// this header nor the API credential. Scoped clients refuse redirects so
    /// account headers cannot follow a response to another origin.
    pub fn with_tenant(mut self, tenant: &str) -> Result<Self> {
        if tenant.is_empty()
            || tenant.len() > 256
            || !tenant.is_ascii()
            || tenant
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err(Error::new(ErrorKind::Other, "Invalid cloud tenant ID"));
        }
        let value = reqwest::header::HeaderValue::from_str(tenant)
            .map_err(|_| Error::new(ErrorKind::Other, "Invalid cloud tenant ID"))?;
        self.http = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| {
                Error::new(ErrorKind::Connection, format!("build the HTTP client: {e}"))
            })?;
        self.stream_http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(REQUEST_TIMEOUT)
            .pool_max_idle_per_host(0)
            .build()
            .map_err(|e| {
                Error::new(ErrorKind::Connection, format!("build the HTTP client: {e}"))
            })?;
        self.tenant = Some(value);
        Ok(self)
    }

    /// Build a client, resolving credentials from the environment and the CLI
    /// session.
    pub fn resolve(base_url: Option<String>, api_key: Option<String>) -> Result<Self> {
        Self::new(Credentials::resolve(base_url, api_key)?)
    }

    /// The credentials this client uses.
    pub fn credentials(&self) -> &Credentials {
        &self.credentials
    }

    /// The account selected with [`Self::with_tenant`], or the credential's
    /// default account when absent. Companion transports must retain this scope.
    pub fn tenant(&self) -> Option<&str> {
        self.tenant
            .as_ref()
            .map(|tenant| tenant.to_str().expect("validated tenant ID"))
    }

    // -- plumbing ----------------------------------------------------------

    fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Body<'_>,
        timeout: Duration,
    ) -> Result<reqwest::blocking::Response> {
        let mut attempt = 0;
        loop {
            match self.send_checked(&method, path, &body, timeout) {
                Err(error)
                    if attempt < self.max_retries
                        && error
                            .status()
                            .is_some_and(|status| sdk_may_retry(status, &method, path)) =>
                {
                    let backoff = Duration::from_millis(500 * 2_u64.pow(attempt));
                    std::thread::sleep(error.retry_after().unwrap_or(backoff).min(MAX_RETRY_WAIT));
                    attempt += 1;
                }
                result => return result,
            }
        }
    }

    fn send_checked(
        &self,
        method: &reqwest::Method,
        path: &str,
        body: &Body<'_>,
        timeout: Duration,
    ) -> Result<reqwest::blocking::Response> {
        let method = method.clone();
        self.credentials.renew_if_expiring()?;
        let key = self.credentials.api_key();
        let response = self.send_once(&method, path, body, timeout, &key)?;
        // A CLI session the control plane stopped honouring before its
        // recorded expiry gets one renewal and one retry; any other 401 is a
        // verdict.
        if response.status() == reqwest::StatusCode::UNAUTHORIZED
            && self.credentials.renew_after_rejection(&key)?
        {
            let key = self.credentials.api_key();
            let response = self.send_once(&method, path, body, timeout, &key)?;
            return check_status(response, &method, path);
        }
        check_status(response, &method, path)
    }

    fn send_once(
        &self,
        method: &reqwest::Method,
        path: &str,
        body: &Body<'_>,
        timeout: Duration,
        key: &str,
    ) -> Result<reqwest::blocking::Response> {
        let mut request = self
            .http
            .request(
                method.clone(),
                format!("{}{path}", self.credentials.base_url()),
            )
            .bearer_auth(key)
            .timeout(timeout);
        if let Some(tenant) = &self.tenant {
            request = request.header("Smol-Tenant", tenant);
        }
        match body {
            Body::None => {}
            Body::Json(value) => request = request.json(value),
            Body::Bytes(bytes) => {
                request = request
                    .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                    .body(bytes.to_vec())
            }
        }
        request.send().map_err(|e| {
            if e.is_timeout() {
                Error::new(
                    ErrorKind::Timeout,
                    format!("{method} {path} timed out after {timeout:?}"),
                )
            } else {
                Error::new(
                    ErrorKind::Connection,
                    format!("{method} {path} failed: {e}"),
                )
            }
        })
    }

    fn json<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Body<'_>,
        timeout: Duration,
    ) -> Result<T> {
        let response = self.send(method.clone(), path, body, timeout)?;
        response.json::<T>().map_err(|e| {
            Error::new(
                ErrorKind::Other,
                format!("{method} {path} returned an unreadable body: {e}"),
            )
        })
    }

    fn empty(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Body<'_>,
        timeout: Duration,
    ) -> Result<()> {
        self.send(method, path, body, timeout).map(|_| ())
    }

    // -- machines ----------------------------------------------------------

    /// Fetch one machine.
    pub fn machine(&self, id: &str) -> Result<Machine> {
        self.json(
            reqwest::Method::GET,
            &format!("/v1/machines/{id}"),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// The account's shared filesystems.
    pub fn shared_volumes(&self) -> Result<Vec<crate::filesystem::FilesystemVolume>> {
        Ok(self
            .filesystem_volumes()?
            .into_iter()
            .filter(|volume| volume.shared)
            .collect())
    }

    /// Register a shared filesystem: several writers, each committing from its own branch.
    pub fn create_shared_volume(&self, name: &str) -> Result<()> {
        crate::filesystem::validate_shared(name)?;
        self.send(
            reqwest::Method::POST,
            "/v1/filesystems",
            Body::Json(serde_json::json!({"name":name,"shared":true})),
            REQUEST_TIMEOUT,
        )?;
        Ok(())
    }

    /// Relay a mount's request. Shared and single-writer filesystems use the same
    /// routes; the filesystem's own mode decides how the Cloud answers.
    pub fn mount_message(
        &self,
        name: &str,
        mode: crate::filesystem::MountMode,
        message: Option<serde_json::Value>,
    ) -> Result<serde_json::Value> {
        use crate::filesystem::MountMode;
        if mode == MountMode::Shared {
            crate::filesystem::validate_shared(name)?;
        }
        self.filesystem_message(name, mode == MountMode::Reader, message)
    }

    /// Pin the published revision. No local mount or payload transfer is required.
    pub fn shared_snapshot(&self, name: &str) -> Result<String> {
        use crate::filesystem::MountMode;
        let grant = self.mount_message(name, MountMode::Shared, None)?;
        let result = self.mount_message(
            name,
            MountMode::Shared,
            Some(serde_json::json!({
                "bucket":grant["bucket"],"prefix":grant["prefix"],"request":{"action":"snapshot"}
            })),
        )?;
        result["snapshot"]
            .as_str()
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(str::to_owned)
            .ok_or_else(|| crate::Error::new(crate::ErrorKind::Other, "Invalid snapshot reply."))
    }

    /// Resolve a disk on a host already configured for the shared block store.
    pub fn resolve_disk(&self, name: &str) -> Result<(String, String, u64)> {
        self.json(
            reqwest::Method::POST,
            "/v1/volumes/block/resolve",
            Body::Json(serde_json::json!(name)),
            REQUEST_TIMEOUT,
        )
    }

    /// Check account access before pausing or streaming a checkpoint.
    pub fn check_handoff(&self, names: &[&str], moves: bool) -> Result<()> {
        if names.is_empty() {
            return Ok(());
        }
        let disks: Vec<_> = names
            .iter()
            .map(|name| serde_json::json!({"name":name,"moves":moves}))
            .collect();
        self.send(
            reqwest::Method::POST,
            "/v1/volumes/block/handoff",
            Body::Json(serde_json::Value::Array(disks)),
            REQUEST_TIMEOUT,
        )?;
        Ok(())
    }

    /// List the active account's filesystem volumes.
    pub fn filesystem_volumes(&self) -> Result<Vec<crate::filesystem::FilesystemVolume>> {
        self.json(
            reqwest::Method::GET,
            "/v1/filesystems",
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// List the current account's machine volumes.
    pub fn machine_volumes(&self) -> Result<Vec<crate::types::MachineVolume>> {
        self.json(
            reqwest::Method::GET,
            "/v1/volumes",
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// Request persistent storage explicitly. The server default is node-local.
    pub fn create_machine_volume(
        &self,
        name: &str,
        size_gb: u32,
    ) -> Result<crate::types::MachineVolume> {
        self.json(
            reqwest::Method::POST,
            "/v1/volumes",
            Body::Json(serde_json::json!({"name":name,"sizeGb":size_gb,"backend":"mighty"})),
            REQUEST_TIMEOUT,
        )
    }

    /// Delete by immutable volume ID so a reused name cannot target another volume.
    pub fn delete_machine_volume(&self, id: &str) -> Result<()> {
        self.empty(
            reqwest::Method::DELETE,
            &format!("/v1/volumes/{}", encode_path(id)),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// Delete a filesystem and its data. Refused while a writer is attached unless
    /// `force`. Sent once: a retry could delete a filesystem recreated under the name.
    pub fn delete_filesystem_volume(&self, name: &str, force: bool) -> Result<()> {
        crate::filesystem::validate(name)?;
        let path = if force {
            format!("/v1/filesystems/{name}?force=true")
        } else {
            format!("/v1/filesystems/{name}")
        };
        self.send_checked(
            &reqwest::Method::DELETE,
            &path,
            &Body::None,
            REQUEST_TIMEOUT,
        )?;
        Ok(())
    }

    /// Register an empty filesystem volume.
    pub fn create_filesystem_volume(&self, name: &str) -> Result<()> {
        crate::filesystem::validate(name)?;
        let mut body = serde_json::json!({"name":name});
        if let Some(region) = placement::preferred(self.credentials.base_url()) {
            body["preferredRegion"] = region.into();
        }
        self.send(
            reqwest::Method::POST,
            "/v1/filesystems",
            Body::Json(body),
            REQUEST_TIMEOUT,
        )?;
        Ok(())
    }

    pub(crate) fn watch_writer(&self, name: &str, owner: &str) -> Result<bool> {
        crate::filesystem::validate(name)?;
        let reply: serde_json::Value = self.json(
            reqwest::Method::POST,
            &format!("/v1/filesystems/{name}/session"),
            Body::Json(serde_json::json!({"watch":owner})),
            Duration::from_secs(30),
        )?;
        Ok(reply["changed"] == true)
    }
    /// Serve a supervised volume request without sending account credentials to Mighty.
    pub fn filesystem_message(
        &self,
        name: &str,
        reader: bool,
        message: Option<serde_json::Value>,
    ) -> Result<serde_json::Value> {
        crate::filesystem::validate(name)?;
        let (path, body) = match message {
            None => (
                format!("/v1/filesystems/{name}/access?protocol=2&reader={reader}"),
                Body::None,
            ),
            Some(message) => (
                format!("/v1/filesystems/{name}/session"),
                Body::Json(message),
            ),
        };
        self.json(
            reqwest::Method::POST,
            &path,
            body,
            std::time::Duration::from_secs(15),
        )
    }

    /// Every machine in the account.
    pub fn machines(&self) -> Result<Vec<Machine>> {
        self.json(
            reqwest::Method::GET,
            "/v1/machines",
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// Machines carrying every one of `labels`, filtered by the control plane.
    pub fn machines_labeled(&self, labels: &[(&str, &str)]) -> Result<Vec<Machine>> {
        let query: Vec<String> = labels
            .iter()
            .map(|(k, v)| format!("label={}", percent_encode(&format!("{k}={v}"))))
            .collect();
        let path = if query.is_empty() {
            "/v1/machines".to_string()
        } else {
            format!("/v1/machines?{}", query.join("&"))
        };
        self.json(reqwest::Method::GET, &path, Body::None, REQUEST_TIMEOUT)
    }

    /// One machine's full record, every field the control plane returns.
    pub fn machine_record(&self, id: &str) -> Result<serde_json::Value> {
        self.json(
            reqwest::Method::GET,
            &format!("/v1/machines/{id}"),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// The last `tail` lines of a machine's console log.
    pub fn logs(&self, id: &str, tail: u32) -> Result<String> {
        let path = format!("/v1/machines/{id}/logs?tail={tail}");
        let response = self.send(reqwest::Method::GET, &path, Body::None, REQUEST_TIMEOUT)?;
        response.text().map_err(|e| {
            Error::new(
                ErrorKind::Other,
                format!("GET {path} returned an unreadable body: {e}"),
            )
        })
    }

    /// Export a stopped machine as a `.smolmachine` in the registry.
    pub fn export(&self, id: &str) -> Result<serde_json::Value> {
        self.json(
            reqwest::Method::POST,
            &format!("/v1/machines/{id}/export"),
            Body::Json(serde_json::json!({})),
            START_TIMEOUT,
        )
    }

    /// Create a machine. It is not started: follow with [`Self::start_ready`],
    /// or [`Self::start`] and [`Self::wait_until_ready`], before using it.
    pub fn create_machine(&self, request: &CreateMachine) -> Result<Machine> {
        self.json(
            reqwest::Method::POST,
            "/v1/machines",
            Body::Json(serde_json::to_value(request).map_err(serialize_error)?),
            REQUEST_TIMEOUT,
        )
    }

    /// Start a machine and return once it is ready: its published port
    /// accepts connections or, without one, its guest agent answers. The
    /// control plane bounds the wait; follow with [`Self::wait_until_ready`]
    /// for anything slower.
    pub fn start_ready(&self, id: &str) -> Result<()> {
        self.empty(
            reqwest::Method::POST,
            &format!("/v1/machines/{id}/start?waitReady=true"),
            Body::None,
            START_TIMEOUT,
        )
    }

    /// Start a machine. `branchable` asks for cloneable guest RAM.
    pub fn start(&self, id: &str, branchable: bool) -> Result<()> {
        let path = if branchable {
            format!("/v1/machines/{id}/start?forkable=true")
        } else {
            format!("/v1/machines/{id}/start")
        };
        self.empty(reqwest::Method::POST, &path, Body::None, START_TIMEOUT)
    }

    /// Stop a machine, keeping its disks.
    pub fn stop(&self, id: &str) -> Result<()> {
        self.empty(
            reqwest::Method::POST,
            &format!("/v1/machines/{id}/stop"),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// Change a running machine's size in place. Fields left `None` keep their
    /// current value; memory and disk only grow.
    pub fn resize(
        &self,
        id: &str,
        cpus: Option<u8>,
        memory_mb: Option<u32>,
        disk_gb: Option<u64>,
    ) -> Result<Machine> {
        let mut body = serde_json::Map::new();
        if let Some(cpus) = cpus {
            body.insert("cpus".into(), cpus.into());
        }
        if let Some(memory_mb) = memory_mb {
            body.insert("memoryMb".into(), memory_mb.into());
        }
        if let Some(disk_gb) = disk_gb {
            body.insert("diskGb".into(), disk_gb.into());
        }
        self.json(
            reqwest::Method::POST,
            &format!("/v1/machines/{id}/resize"),
            Body::Json(serde_json::Value::Object(body)),
            START_TIMEOUT,
        )
    }

    /// Make `guest_ports` the machine's published ports, the whole set. A
    /// running machine serves new ports at once and stops serving removed
    /// ones; the machine's node picks each host port.
    pub fn set_ports(&self, id: &str, guest_ports: &[u16]) -> Result<Machine> {
        let ports: Vec<serde_json::Value> = guest_ports
            .iter()
            .map(|port| serde_json::json!({ "port": port }))
            .collect();
        self.json(
            reqwest::Method::PUT,
            &format!("/v1/machines/{id}/ports"),
            Body::Json(serde_json::json!({ "ports": ports })),
            REQUEST_TIMEOUT,
        )
    }

    /// Save execution durably and stop the machine.
    pub fn pause(&self, id: &str) -> Result<()> {
        self.empty(
            reqwest::Method::POST,
            &format!("/v1/machines/{id}/pause"),
            Body::None,
            START_TIMEOUT,
        )
    }

    /// Read the exact checkpoint linked to a machine's pause, without capturing
    /// new state or guessing from checkpoint timestamps. Older control planes
    /// can return 405; callers should check support before pausing for a move.
    pub fn saved_execution(&self, id: &str) -> Result<crate::types::SavedExecution> {
        self.json(
            reqwest::Method::GET,
            &format!("/v1/machines/{}/pause", encode_path(id)),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// Resume saved execution in the same machine.
    pub fn resume(&self, id: &str) -> Result<()> {
        self.empty(
            reqwest::Method::POST,
            &format!("/v1/machines/{id}/resume"),
            Body::None,
            START_TIMEOUT,
        )
    }

    /// Check whether the original node confirms a deleted machine is gone.
    /// A 404 (including an older server without this endpoint) is an error,
    /// never permission to resume a retained copy elsewhere.
    pub fn deletion_status(&self, id: &str) -> Result<crate::types::MachineDeletion> {
        self.json(
            reqwest::Method::GET,
            &format!(
                "/v1/machines/{}/deletion",
                encode_path(id).replace('/', "%2F")
            ),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// Delete a machine.
    pub fn delete(&self, id: &str) -> Result<()> {
        self.empty(
            reqwest::Method::DELETE,
            &format!("/v1/machines/{id}"),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// Resolve a machine name to its id, since the API addresses machines by
    /// id and people address them by name.
    pub fn resolve_id(&self, name_or_id: &str) -> Result<String> {
        match self.machine(name_or_id) {
            Ok(_) => return Ok(name_or_id.to_string()),
            // Only a genuine miss is worth a name search. Reporting an expired
            // key or an unreachable control plane as "no such machine" sends
            // the caller looking for the wrong problem.
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
            Err(_) => {}
        }
        self.machines()?
            .into_iter()
            .find(|machine| machine.name.as_deref() == Some(name_or_id))
            .map(|machine| machine.id)
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::NotFound,
                    format!("no machine named {name_or_id}"),
                )
            })
    }

    /// Wait until a machine is ready to do work.
    ///
    /// Readiness is later than `started`: a started machine is still booting,
    /// and acting then is the race that passes on a slow cold start and fails
    /// on a warm one. A machine with no published port never flips `ready` on
    /// control planes that gate it on a port accepting, so after a grace this
    /// falls back to asking the guest agent directly.
    pub fn wait_until_ready(&self, id: &str, timeout: Duration, interval: Duration) -> Result<()> {
        let start = Instant::now();
        loop {
            let machine = match self.machine(id) {
                Ok(machine) => Some(machine),
                // Auth and not-found are verdicts, not weather.
                Err(error)
                    if matches!(error.kind(), ErrorKind::Unauthorized | ErrorKind::NotFound) =>
                {
                    return Err(error)
                }
                Err(_) => None,
            };

            if let Some(machine) = &machine {
                if machine.ready == Some(true) {
                    return Ok(());
                }
                if machine.is_terminal() {
                    let hint = if machine.state == "stopped" {
                        "; a stopped machine never becomes ready by waiting, so call start() \
                         first (a machine created with POST /v1/machines stays stopped until \
                         started)"
                    } else {
                        ""
                    };
                    return Err(Error::new(
                        ErrorKind::Other,
                        format!(
                            "machine {id} entered {} before becoming ready{hint}",
                            machine.state
                        ),
                    ));
                }
                // An older control plane omits `ready` entirely.
                if machine.ready.is_none() && machine.is_started() {
                    return Ok(());
                }
                // A machine with no published port never flips `ready` on a
                // control plane that gates readiness on a port accepting a
                // connection. Gate this on having *started*, not on readiness:
                // readiness is the thing that is stuck.
                if machine.is_started()
                    && machine.ports.is_empty()
                    && start.elapsed() >= NO_PORT_PROBE_GRACE
                    && self.agent_reachable(id)
                {
                    return Ok(());
                }
            }

            if start.elapsed() >= timeout {
                let state = machine
                    .map(|machine| machine.state)
                    .unwrap_or_else(|| "unknown".into());
                return Err(Error::new(
                    ErrorKind::Timeout,
                    format!("machine {id} not ready after {timeout:?} (state={state})"),
                ));
            }
            std::thread::sleep(interval);
        }
    }

    /// A trivial in-guest command that only succeeds once the agent answers.
    fn agent_reachable(&self, id: &str) -> bool {
        self.empty(
            reqwest::Method::POST,
            &format!("/v1/machines/{id}/exec"),
            Body::Json(serde_json::json!({ "command": ["sh", "-c", "true"] })),
            Duration::from_secs(15),
        )
        .is_ok()
    }

    // -- work --------------------------------------------------------------

    /// Run a command and wait for it.
    ///
    /// It runs as a resumable exec where the control plane has them: the
    /// machine's node owns the command, so a dropped connection or a control
    /// restart while it runs is retried without losing or repeating output.
    /// A control plane without them gets the plain exec, bounded by `timeout`.
    pub fn exec(&self, id: &str, command: &Command, timeout: Duration) -> Result<CommandOutput> {
        if !command.background {
            if let Some(output) = self.exec_resumable(id, command)? {
                return Ok(output);
            }
        }
        self.json(
            reqwest::Method::POST,
            &format!("/v1/machines/{id}/exec"),
            Body::Json(serde_json::to_value(command).map_err(serialize_error)?),
            timeout,
        )
    }

    /// [`Self::exec`] as a resumable exec; `None` when the control plane (or
    /// the machine's node) has none.
    fn exec_resumable(&self, id: &str, command: &Command) -> Result<Option<CommandOutput>> {
        let cancel = StreamCancel::new();
        let Some(mut events) = self.start_resumable(id, command, &cancel)? else {
            return Ok(None);
        };
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut lost = Vec::new();
        let outcome = loop {
            match events.step()? {
                Step::Piece(crate::resumable::Piece::Stdout(b)) => stdout.extend(b),
                Step::Piece(crate::resumable::Piece::Stderr(b)) => stderr.extend(b),
                Step::Lost(from, to) => lost.push((from, to)),
                Step::Done(outcome) => break outcome,
                Step::Cancelled => unreachable!("nothing cancels a buffered exec"),
            }
        };
        let Some(exit_code) = outcome.exit_code else {
            return Err(Error::new(
                ErrorKind::MachineInterrupted,
                format!(
                    "the command ended without an exit code: {}",
                    outcome.error.unwrap_or_else(|| "no reason given".into())
                ),
            ));
        };
        if let Some((from, _)) = lost.first() {
            return Err(Error::new(
                ErrorKind::Other,
                format!(
                    "the command exited {exit_code}, but {} bytes of its output (from offset {from}) were dropped by the machine's node before this client read them",
                    lost.iter().map(|(f, t)| t - f).sum::<u64>()
                ),
            ));
        }
        use base64::Engine as _;
        let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        Ok(Some(CommandOutput {
            exit_code: Some(exit_code),
            stdout: Some(String::from_utf8_lossy(&stdout).into_owned()),
            stderr: Some(String::from_utf8_lossy(&stderr).into_owned()),
            stdout_b64: Some(b64(&stdout)),
            stderr_b64: Some(b64(&stderr)),
            stdout_truncated: Some(false),
            stderr_truncated: Some(false),
            // A control plane with resumable execs runs the command as the
            // user it was asked for.
            user: command.user.clone(),
        }))
    }

    /// Start `command` as a resumable exec in machine `id`. `None` when the
    /// control plane (or the machine's node) has no resumable execs.
    fn start_resumable(
        &self,
        id: &str,
        command: &Command,
        cancel: &StreamCancel,
    ) -> Result<Option<ResumableEvents>> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| Error::new(ErrorKind::Other, format!("start a stream runtime: {e}")))?;
        let mut run = ResumableRun {
            runtime,
            http: self.stream_http.clone(),
            credentials: self.credentials.clone(),
            tenant: self.tenant.clone(),
            cancelled: cancel.subscribe(),
        };
        let exec_id = crate::resumable::new_exec_id();
        let body = crate::resumable::start_body(
            serde_json::to_value(command).map_err(serialize_error)?,
            &exec_id,
        );
        let path = crate::resumable::start_path(id);
        let answer = match run.send_retrying(
            reqwest::Method::POST,
            &path,
            Some(&body),
            crate::resumable::READ_TIMEOUT,
            true,
        )? {
            Sent::Answer(answer) if crate::resumable::is_exec_answer(&answer.body) => answer,
            Sent::Answer(_) | Sent::Unsupported => return Ok(None),
            Sent::Cancelled => {
                return Ok(Some(ResumableEvents::cancelled(run, id, &exec_id)));
            }
        };
        let mut events = ResumableEvents::new(run, id, &exec_id);
        events.absorb_answer(&answer)?;
        Ok(Some(events))
    }

    /// Run a command and read its output as it arrives.
    ///
    /// The returned iterator ends when the command exits, after the final
    /// [`StreamEvent::Exit`].
    pub fn exec_stream(
        &self,
        id: &str,
        command: &Command,
    ) -> Result<impl Iterator<Item = StreamEvent>> {
        self.exec_stream_cancellable(id, command, &StreamCancel::new())
    }

    /// [`Self::exec_stream`], ended early by `cancel` from any thread.
    ///
    /// A command can run, and stay quiet, for longer than any fixed request
    /// window, so only the wait for the response headers is bounded (by
    /// [`REQUEST_TIMEOUT`]); the body is read for as long as the command runs.
    /// Cancelling closes the connection at once, even while a reader is blocked
    /// waiting for the next event, and the iterator then ends. Whether the
    /// command keeps running is up to the control plane.
    pub fn exec_stream_cancellable(
        &self,
        id: &str,
        command: &Command,
        cancel: &StreamCancel,
    ) -> Result<impl Iterator<Item = StreamEvent>> {
        // A resumable exec where the control plane has them: a dropped
        // connection or a control restart mid-command is picked up again from
        // the last byte received.
        if !command.background {
            if let Some(events) = self.start_resumable(id, command, cancel)? {
                return Ok(ExecEvents::Resumable(Box::new(events)));
            }
        }
        self.exec_stream_plain(id, command, cancel)
            .map(|events| ExecEvents::Plain(Box::new(events)))
    }

    /// The plain streaming exec, for a control plane without resumable execs.
    fn exec_stream_plain(
        &self,
        id: &str,
        command: &Command,
        cancel: &StreamCancel,
    ) -> Result<SseEvents<StreamBody>> {
        let path = format!("/v1/machines/{id}/exec/stream");
        // A private runtime per stream: the blocking client's reads cannot be
        // interrupted from another thread, and an async read raced against the
        // cancel token can.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| Error::new(ErrorKind::Other, format!("start a stream runtime: {e}")))?;
        self.credentials.renew_if_expiring()?;
        let mut request = self
            .stream_http
            .post(format!("{}{path}", self.credentials.base_url()))
            .bearer_auth(self.credentials.api_key())
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(command);
        if let Some(tenant) = &self.tenant {
            request = request.header("Smol-Tenant", tenant);
        }
        let mut cancelled = cancel.subscribe();
        let sent = runtime.block_on(async {
            tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancelled) => None,
                sent = tokio::time::timeout(REQUEST_TIMEOUT, request.send()) => Some(sent),
            }
        });
        let response = match sent {
            None => None,
            Some(Err(_)) => {
                return Err(Error::new(
                    ErrorKind::Timeout,
                    format!("POST {path} timed out after {REQUEST_TIMEOUT:?}"),
                ))
            }
            Some(Ok(Err(e))) => {
                return Err(Error::new(
                    ErrorKind::Connection,
                    format!("POST {path} failed: {e}"),
                ))
            }
            Some(Ok(Ok(response))) if response.status().is_success() => Some(response),
            Some(Ok(Ok(response))) => {
                let status = response.status();
                let request_id = request_id(response.headers());
                let retry_after = retry_after(response.headers());
                let text = runtime
                    .block_on(async {
                        tokio::time::timeout(REQUEST_TIMEOUT, response.text()).await
                    })
                    .ok()
                    .and_then(|text| text.ok())
                    .unwrap_or_default();
                return Err(status_error(
                    status,
                    &reqwest::Method::POST,
                    &path,
                    &text,
                    retry_after,
                )
                .with_request_id(request_id));
            }
        };
        Ok(SseEvents::new(StreamBody {
            runtime,
            response,
            cancelled,
            pending: Vec::new(),
            offset: 0,
        }))
    }

    /// Read a file out of a machine. Its size is not known up front, so the
    /// read is given the time the largest file needs.
    pub fn read_file(&self, id: &str, path: &str) -> Result<Vec<u8>> {
        let response = self.send(
            reqwest::Method::GET,
            &format!("/v1/machines/{id}/files/{}", encode_path(path)),
            Body::None,
            transfer_timeout(MAX_FILE_BYTES),
        )?;
        response
            .bytes()
            .map(|bytes| bytes.to_vec())
            .map_err(|e| Error::new(ErrorKind::Connection, format!("read {path}: {e}")))
    }

    /// Write a file into a machine. The route carries no mode.
    pub fn write_file(&self, id: &str, path: &str, data: &[u8]) -> Result<()> {
        if data.len() as u64 > MAX_FILE_BYTES {
            // Refuse what the cloud would refuse, before sending any of it.
            return Err(Error::new(
                ErrorKind::Other,
                format!(
                    "{path} is {:.1} MiB; cloud machines accept files up to {} MiB",
                    data.len() as f64 / (1 << 20) as f64,
                    MAX_FILE_BYTES >> 20
                ),
            ));
        }
        self.empty(
            reqwest::Method::PUT,
            &format!("/v1/machines/{id}/files/{}", encode_path(path)),
            Body::Bytes(data),
            transfer_timeout(data.len() as u64),
        )
    }

    /// Store a credential under `name` for the account, replacing any value
    /// stored there, so machines can bind it by name.
    pub fn set_credential(&self, name: &str, credential: &SetCredential) -> Result<()> {
        self.empty(
            reqwest::Method::PUT,
            &format!("/v1/credentials/{}", encode_path(name)),
            Body::Json(serde_json::to_value(credential).map_err(serialize_error)?),
            REQUEST_TIMEOUT,
        )
    }

    /// The credentials stored for the account, without their values.
    pub fn stored_credentials(&self) -> Result<Vec<CredentialInfo>> {
        self.json(
            reqwest::Method::GET,
            "/v1/credentials",
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// Bind machine `id` to exactly these stored credentials, by name. A
    /// running machine takes the change at once where its node can.
    pub fn set_machine_credentials(&self, id: &str, names: &[String]) -> Result<()> {
        self.empty(
            reqwest::Method::PUT,
            &format!("/v1/machines/{id}/credentials"),
            Body::Json(serde_json::json!({ "credentials": names })),
            REQUEST_TIMEOUT,
        )
    }

    /// Make `env` the machine's whole environment. A running machine's
    /// next command sees the new values, with no restart.
    pub fn set_env(
        &self,
        id: &str,
        env: &std::collections::BTreeMap<String, String>,
    ) -> Result<()> {
        self.empty(
            reqwest::Method::PUT,
            &format!("/v1/machines/{id}/env"),
            Body::Json(serde_json::json!({ "env": env })),
            REQUEST_TIMEOUT,
        )
    }

    /// Merge `labels` into the machine's labels; a `None` value removes
    /// that label.
    pub fn set_labels(
        &self,
        id: &str,
        labels: &std::collections::BTreeMap<String, Option<String>>,
    ) -> Result<()> {
        self.empty(
            reqwest::Method::PATCH,
            &format!("/v1/machines/{id}/labels"),
            Body::Json(serde_json::json!({ "labels": labels })),
            REQUEST_TIMEOUT,
        )
    }

    /// The machine's live resource use.
    pub fn metrics(&self, id: &str) -> Result<crate::types::MachineMetrics> {
        self.json(
            reqwest::Method::GET,
            &format!("/v1/machines/{id}/metrics"),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    // -- branches and checkpoints -----------------------------------------

    /// Branch a machine into one live copy-on-write clone.
    pub fn branch(
        &self,
        id: &str,
        name: &str,
        ports: &[Port],
        branchable: bool,
        freeze_source: bool,
    ) -> Result<Machine> {
        let ports = port_bodies(ports);
        let mut branch_body = serde_json::json!({ "name": name, "ports": ports });
        if freeze_source {
            branch_body["freezeSource"] = true.into();
        }
        let mut fork_body = branch_body.clone();
        if branchable {
            branch_body["branchable"] = true.into();
            fork_body["forkable"] = true.into();
        }
        self.branch_call(
            &format!("/v1/machines/{id}/branches"),
            branch_body,
            &format!("/v1/machines/{id}/fork"),
            fork_body,
        )
    }

    /// Branch a machine into many clones in one transactional call: all of
    /// them, or none.
    pub fn branch_batch(
        &self,
        id: &str,
        names: &[String],
        ports: &[Port],
        freeze_source: bool,
    ) -> Result<Vec<Machine>> {
        let mut body = serde_json::json!({ "names": names, "ports": port_bodies(ports) });
        if freeze_source {
            body["freezeSource"] = true.into();
        }
        let batch: BranchBatch = self.branch_call(
            &format!("/v1/machines/{id}/branches/batch"),
            body.clone(),
            &format!("/v1/machines/{id}/fork-batch"),
            body,
        )?;
        Ok(batch.clones)
    }

    /// Try the branch route, falling back to the older fork route.
    ///
    /// The control plane is mid-rollout from fork to branch vocabulary, and an
    /// older one answers 404 on the new path.
    fn branch_call<T: DeserializeOwned>(
        &self,
        branch_path: &str,
        branch_body: serde_json::Value,
        fork_path: &str,
        fork_body: serde_json::Value,
    ) -> Result<T> {
        match self.json::<T>(
            reqwest::Method::POST,
            branch_path,
            Body::Json(branch_body),
            START_TIMEOUT,
        ) {
            Err(error) if error.kind() == ErrorKind::NotFound => self.json(
                reqwest::Method::POST,
                fork_path,
                Body::Json(fork_body),
                START_TIMEOUT,
            ),
            other => other,
        }
    }

    /// Capture a machine. The control plane stores the artifact.
    pub fn checkpoint(&self, id: &str) -> Result<Checkpoint> {
        self.json(
            reqwest::Method::POST,
            &format!("/v1/machines/{id}/checkpoints"),
            Body::None,
            CHECKPOINT_TIMEOUT,
        )
    }

    /// Inspect a stored capture or an upload, including after an interrupted
    /// transfer or a completion request whose response was lost.
    pub fn get_checkpoint(&self, checkpoint_id: &str) -> Result<Checkpoint> {
        self.json(
            reqwest::Method::GET,
            &format!("/v1/checkpoints/{}", encode_path(checkpoint_id)),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// Delete a stored capture. The control plane refuses one that a machine
    /// was restored from, or that holds a paused machine's saved execution,
    /// until that machine is gone.
    pub fn delete_checkpoint(&self, checkpoint_id: &str) -> Result<()> {
        self.empty(
            reqwest::Method::DELETE,
            &format!("/v1/checkpoints/{}", encode_path(checkpoint_id)),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// Create a machine from a stored capture.
    ///
    /// The new machine comes back stopped; start it and wait for readiness the
    /// way [`Client::start`] and [`Client::wait_until_ready`] do. A capture
    /// only restores on the architecture it was taken on.
    pub fn restore_checkpoint(&self, checkpoint_id: &str, name: &str) -> Result<Machine> {
        self.json(
            reqwest::Method::POST,
            &format!("/v1/checkpoints/{}/restore", encode_path(checkpoint_id)),
            Body::Json(serde_json::json!({ "name": name })),
            CHECKPOINT_TIMEOUT,
        )
    }

    /// Create a machine from a stored capture with a network policy. Without
    /// one the control plane restores it with networking blocked.
    pub fn restore_checkpoint_with_network(
        &self,
        checkpoint_id: &str,
        name: &str,
        network: &Network,
    ) -> Result<Machine> {
        self.json(
            reqwest::Method::POST,
            &format!("/v1/checkpoints/{}/restore", encode_path(checkpoint_id)),
            Body::Json(serde_json::json!({ "name": name, "network": network })),
            CHECKPOINT_TIMEOUT,
        )
    }

    /// Restore with an account-scoped recovery key persisted by the caller
    /// before this call. Keys contain 1–128 ASCII letters, digits, `-` or `_`.
    ///
    /// A lost response is ambiguous: use [`Self::checkpoint_restore`] to find
    /// the committed machine instead of submitting another restore. A reused
    /// key returns a conflict while its machine or deletion history exists.
    /// Servers predating recovery receipts may ignore the key; an unavailable
    /// receipt must never be treated as proof that creation did not happen.
    pub fn restore_checkpoint_tracked(
        &self,
        checkpoint_id: &str,
        name: &str,
        network: &Network,
        request_id: &str,
    ) -> Result<Machine> {
        self.restore_checkpoint_tracked_request(checkpoint_id, name, network, request_id, None)
    }

    /// Restore with a recovery key and an explicit idle policy. `Pause` saves
    /// memory when the platform idle timeout applies, and requires checkpoint
    /// storage on the server. It never falls back to a stop policy.
    ///
    /// Persist the returned machine ID before checking its `idle_action`:
    /// older servers may ignore the request field, but still create a machine.
    /// The idle timeout itself keeps the platform default.
    pub fn restore_checkpoint_tracked_with_idle_action(
        &self,
        checkpoint_id: &str,
        name: &str,
        network: &Network,
        request_id: &str,
        idle_action: IdleAction,
    ) -> Result<Machine> {
        self.restore_checkpoint_tracked_request(
            checkpoint_id,
            name,
            network,
            request_id,
            Some(idle_action),
        )
    }

    fn restore_checkpoint_tracked_request(
        &self,
        checkpoint_id: &str,
        name: &str,
        network: &Network,
        request_id: &str,
        idle_action: Option<IdleAction>,
    ) -> Result<Machine> {
        validate_restore_request_id(request_id)?;
        let mut body = serde_json::json!({
            "name": name, "network": network, "requestId": request_id
        });
        if let Some(action) = idle_action {
            body["idleAction"] = serde_json::to_value(action).map_err(serialize_error)?;
        }
        self.json(
            reqwest::Method::POST,
            &format!("/v1/checkpoints/{}/restore", percent_encode(checkpoint_id)),
            Body::Json(body),
            CHECKPOINT_TIMEOUT,
        )
    }

    /// Find a committed restore by the exact checkpoint and recovery key in
    /// this client's selected account. This does not create or start a machine.
    /// A 404 can mean the original request is still in flight, so it does not
    /// authorize retrying creation or resuming the source elsewhere.
    pub fn checkpoint_restore(
        &self,
        checkpoint_id: &str,
        request_id: &str,
    ) -> Result<CheckpointRestore> {
        validate_restore_request_id(request_id)?;
        let receipt: CheckpointRestore = self.json(
            reqwest::Method::GET,
            &format!(
                "/v1/checkpoints/{}/restores/{}",
                percent_encode(checkpoint_id),
                request_id
            ),
            Body::None,
            REQUEST_TIMEOUT,
        )?;
        if receipt.checkpoint_id != checkpoint_id
            || receipt.request_id != request_id
            || receipt.machine_id.is_empty()
            || receipt
                .pending_checkpoint_id
                .as_deref()
                .is_some_and(|id| id != checkpoint_id)
            || receipt
                .paused_checkpoint_id
                .as_deref()
                .is_some_and(|id| id.trim().is_empty())
            || (receipt.pending_checkpoint_id.is_some() && receipt.paused_checkpoint_id.is_some())
        {
            return Err(Error::new(
                ErrorKind::Other,
                "cloud returned a mismatched checkpoint restore receipt",
            ));
        }
        Ok(receipt)
    }

    /// Resume the currently saved execution of a tracked restore. The saved
    /// checkpoint can differ from the original capture after the guest ran.
    /// The server claims that exact pause atomically; old servers refuse it.
    /// Never falls back to ordinary start/resume or retries an ambiguous POST.
    /// Inspect the receipt and machine state if the response is lost.
    pub fn resume_checkpoint_restore(
        &self,
        checkpoint_id: &str,
        request_id: &str,
        paused_checkpoint_id: &str,
    ) -> Result<Machine> {
        validate_restore_request_id(request_id)?;
        if paused_checkpoint_id.trim().is_empty() || paused_checkpoint_id.len() > 256 {
            return Err(Error::new(
                ErrorKind::Other,
                "expected saved checkpoint is required",
            ));
        }
        self.clone().with_max_retries(0).json(
            reqwest::Method::POST,
            &format!(
                "/v1/checkpoints/{}/restores/{}/resume",
                percent_encode(checkpoint_id),
                request_id
            ),
            Body::Json(serde_json::json!({"checkpointId": paused_checkpoint_id})),
            START_TIMEOUT,
        )
    }

    /// Observe the guest boot identity of an exact restore without starting or
    /// resuming it. Requires machine:read and machine:exec. Older servers refuse
    /// the request; there is no fallback to auto-starting exec or file APIs.
    pub fn checkpoint_execution(
        &self,
        checkpoint_id: &str,
        request_id: &str,
    ) -> Result<CheckpointExecution> {
        validate_restore_request_id(request_id)?;
        let observed: CheckpointExecution = self.json(
            reqwest::Method::GET,
            &format!(
                "/v1/checkpoints/{}/restores/{}/execution",
                percent_encode(checkpoint_id),
                request_id
            ),
            Body::None,
            REQUEST_TIMEOUT,
        )?;
        let boot = observed.boot_id.as_bytes();
        if observed.checkpoint_id != checkpoint_id
            || observed.request_id != request_id
            || observed.machine_id.is_empty()
            || boot.len() != 36
            || !boot.iter().enumerate().all(|(i, b)| {
                if [8, 13, 18, 23].contains(&i) {
                    *b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
            || !boot.iter().any(|b| b.is_ascii_hexdigit() && *b != b'0')
        {
            return Err(Error::new(
                ErrorKind::Other,
                "cloud returned an invalid restore execution identity",
            ));
        }
        Ok(observed)
    }

    /// Start only the saved execution named by a restore receipt. The server
    /// atomically claims the pending checkpoint and refuses a fresh boot if it
    /// was consumed or replaced. Older servers return 404; there is deliberately
    /// no fallback to the ordinary machine start endpoint.
    ///
    /// If the response is lost, inspect [`Self::checkpoint_restore`] and the
    /// machine's state. An accepted boot continues after disconnection.
    pub fn start_checkpoint_restore(
        &self,
        checkpoint_id: &str,
        request_id: &str,
    ) -> Result<Machine> {
        validate_restore_request_id(request_id)?;
        self.clone().with_max_retries(0).json(
            reqwest::Method::POST,
            &format!(
                "/v1/checkpoints/{}/restores/{}/start",
                percent_encode(checkpoint_id),
                request_id
            ),
            Body::None,
            START_TIMEOUT,
        )
    }

    /// Create a machine from a stored capture whose machine was created with a
    /// cache slot, with `cache_disk` mounted in that slot in place of the one
    /// it was captured with. The cache must be no larger than the slot and
    /// mount at the slot's path; the control plane refuses anything else.
    pub fn restore_checkpoint_with_cache_disk(
        &self,
        checkpoint_id: &str,
        name: &str,
        cache_disk: &MachineCacheDisk,
    ) -> Result<Machine> {
        self.json(
            reqwest::Method::POST,
            &format!("/v1/checkpoints/{}/restore", encode_path(checkpoint_id)),
            Body::Json(serde_json::json!({ "name": name, "cacheDisk": cache_disk })),
            CHECKPOINT_TIMEOUT,
        )
    }

    /// Upload a `.checkpoint` file captured outside the cloud, such as a
    /// machine checkpointed on a laptop, and make it restorable.
    ///
    /// The bytes go straight to object storage in parallel parts, never
    /// through the control plane. `on_progress` is called with the bytes sent
    /// so far and the total. The control plane then reads the checkpoint's
    /// own manifest; a file that is not a restorable checkpoint is refused.
    pub fn upload_checkpoint(
        &self,
        path: &std::path::Path,
        on_progress: &mut dyn FnMut(u64, u64),
    ) -> Result<Checkpoint> {
        self.upload_checkpoint_of_image(path, None, on_progress)
    }

    /// [`Self::upload_checkpoint`], naming the OCI image the checkpointed
    /// machine was created from. A checkpoint records only its machine, so
    /// this is how the cloud machine restored from it knows its image.
    pub fn upload_checkpoint_of_image(
        &self,
        path: &std::path::Path,
        image: Option<&str>,
        on_progress: &mut dyn FnMut(u64, u64),
    ) -> Result<Checkpoint> {
        let upload = self.begin_checkpoint_upload(path, image)?;
        self.send_checkpoint_upload(path, &upload, on_progress)?;
        self.complete_checkpoint_upload(&upload.checkpoint.id)
    }

    /// Allocate an upload before sending any file data. Persist the returned
    /// checkpoint id with the selected account before calling
    /// [`Self::send_checkpoint_upload`], so an interrupted transfer can be
    /// inspected or removed with [`Self::delete_checkpoint`].
    ///
    /// The returned URLs are temporary credentials; keep them in memory, not
    /// logs or a durable operation journal. Allocation itself can have an
    /// ambiguous outcome if the server's response is lost.
    pub fn begin_checkpoint_upload(
        &self,
        path: &std::path::Path,
        image: Option<&str>,
    ) -> Result<CheckpointUpload> {
        let metadata = std::fs::metadata(path)
            .map_err(|e| Error::new(ErrorKind::Other, format!("read {}: {e}", path.display())))?;
        if !metadata.is_file() || metadata.len() == 0 {
            return Err(Error::new(
                ErrorKind::Other,
                "checkpoint must be a nonempty file",
            ));
        }
        self.json(
            reqwest::Method::POST,
            "/v1/checkpoints",
            Body::Json(serde_json::json!({ "sizeBytes": metadata.len(), "image": image })),
            REQUEST_TIMEOUT,
        )
    }

    /// Validate and finalize a fully uploaded checkpoint. Keep its id if the
    /// response is lost: query the checkpoint before retrying or restoring it.
    /// Use the same account-scoped client as for allocation.
    pub fn complete_checkpoint_upload(&self, checkpoint_id: &str) -> Result<Checkpoint> {
        self.json(
            reqwest::Method::POST,
            &format!("/v1/checkpoints/{}/complete", encode_path(checkpoint_id)),
            Body::None,
            CHECKPOINT_TIMEOUT,
        )
    }

    /// Send one slice of the file to its pre-signed URL, retrying a few times:
    /// a multi-gigabyte upload over a home connection will see a dropped
    /// request now and then.
    /// Delete a machine and take a final, settled usage reading.
    ///
    /// The control plane samples usage synchronously before the teardown, so
    /// the report is complete — no waiting for the periodic metering rollup.
    pub fn delete_with_usage(&self, id: &str) -> Result<Usage> {
        self.json(
            reqwest::Method::DELETE,
            &format!("/v1/machines/{id}?includeUsage=true"),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// Every stored capture of a machine.
    pub fn checkpoints(&self, id: &str) -> Result<Vec<Checkpoint>> {
        self.json(
            reqwest::Method::GET,
            &format!("/v1/machines/{id}/checkpoints"),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    // -- jobs --------------------------------------------------------------

    /// Start a detached job and return at once. Never resent on a 5xx: the
    /// job may already be running.
    pub fn start_job(&self, id: &str, request: &JobRequest) -> Result<MachineJob> {
        self.json(
            reqwest::Method::POST,
            &format!("/v1/machines/{id}/jobs"),
            Body::Json(serde_json::to_value(request).map_err(serialize_error)?),
            START_TIMEOUT,
        )
    }

    /// A machine's jobs, newest first, as last recorded.
    pub fn jobs(&self, id: &str) -> Result<Vec<MachineJob>> {
        let list: crate::types::JobList = self.json(
            reqwest::Method::GET,
            &format!("/v1/machines/{id}/jobs"),
            Body::None,
            REQUEST_TIMEOUT,
        )?;
        Ok(list.jobs)
    }

    /// One job's live state.
    pub fn job(&self, id: &str, job_id: &str) -> Result<MachineJob> {
        self.json(
            reqwest::Method::GET,
            &format!("/v1/machines/{id}/jobs/{}", encode_path(job_id)),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// A slice of a job's `stdout` or `stderr` from `offset`; `limit: None`
    /// takes the server default (256 KiB, at most 1 MiB).
    pub fn job_output(
        &self,
        id: &str,
        job_id: &str,
        stream: &str,
        offset: u64,
        limit: Option<u64>,
    ) -> Result<JobOutput> {
        let mut path = format!(
            "/v1/machines/{id}/jobs/{}/output?stream={stream}&offset={offset}",
            encode_path(job_id)
        );
        if let Some(limit) = limit {
            path.push_str(&format!("&limit={limit}"));
        }
        self.json(reqwest::Method::GET, &path, Body::None, REQUEST_TIMEOUT)
    }

    /// Everything a job has written to `stream` so far; on a finished job,
    /// all of it.
    pub fn job_output_all(&self, id: &str, job_id: &str, stream: &str) -> Result<Vec<u8>> {
        let mut all = Vec::new();
        let mut offset = 0;
        loop {
            let slice = self.job_output(id, job_id, stream, offset, Some(1024 * 1024))?;
            let bytes = slice.bytes();
            all.extend_from_slice(&bytes);
            offset = slice.next_offset;
            if slice.eof || bytes.is_empty() {
                return Ok(all);
            }
        }
    }

    /// Stop a job with SIGTERM; it is recorded as exited 143.
    pub fn cancel_job(&self, id: &str, job_id: &str) -> Result<MachineJob> {
        self.json(
            reqwest::Method::POST,
            &format!("/v1/machines/{id}/jobs/{}/cancel", encode_path(job_id)),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// Poll until a job is no longer running and return its final state.
    /// Fails with [`ErrorKind::Timeout`] after `timeout`; the job keeps
    /// running.
    pub fn wait_job(
        &self,
        id: &str,
        job_id: &str,
        timeout: Duration,
        interval: Duration,
    ) -> Result<MachineJob> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let job = self.job(id, job_id)?;
            if !job.is_running() {
                return Ok(job);
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Err(Error::new(
                    ErrorKind::Timeout,
                    format!("job {job_id} still running after {timeout:?}"),
                ));
            }
            std::thread::sleep(interval.min(left));
        }
    }

    // -- account -----------------------------------------------------------

    /// Metered usage and cost for a machine.
    pub fn usage(&self, id: &str) -> Result<Usage> {
        self.json(
            reqwest::Method::GET,
            &format!("/v1/machines/{id}/usage"),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// Publish a shareable link.
    pub fn share(&self, id: &str) -> Result<Share> {
        self.json(
            reqwest::Method::POST,
            &format!("/v1/machines/{id}/share"),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// Withdraw a shareable link.
    pub fn unshare(&self, id: &str) -> Result<()> {
        self.empty(
            reqwest::Method::DELETE,
            &format!("/v1/machines/{id}/share"),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// Create a cache disk; its version 0 is an empty filesystem.
    pub fn create_cache_disk(
        &self,
        request: &crate::types::CreateCacheDisk,
    ) -> Result<crate::types::CacheDisk> {
        self.json(
            reqwest::Method::POST,
            "/v1/cache-disks",
            Body::Json(serde_json::to_value(request).map_err(serialize_error)?),
            REQUEST_TIMEOUT,
        )
    }

    /// Every cache disk in the account, versions newest first.
    pub fn cache_disks(&self) -> Result<Vec<crate::types::CacheDisk>> {
        let list: crate::types::CacheDiskList = self.json(
            reqwest::Method::GET,
            "/v1/cache-disks",
            Body::None,
            REQUEST_TIMEOUT,
        )?;
        Ok(list.cache_disks)
    }

    /// One cache disk by id or name.
    pub fn cache_disk(&self, id_or_name: &str) -> Result<crate::types::CacheDisk> {
        self.json(
            reqwest::Method::GET,
            &format!("/v1/cache-disks/{}", encode_path(id_or_name)),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// Delete a cache disk and all its versions; refused while a machine uses it.
    pub fn delete_cache_disk(&self, id_or_name: &str) -> Result<()> {
        self.empty(
            reqwest::Method::DELETE,
            &format!("/v1/cache-disks/{}", encode_path(id_or_name)),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// Publish a stopped machine's cache disk as its cache disk's next version.
    pub fn publish_cache_disk(&self, id: &str) -> Result<crate::types::PublishedCacheDisk> {
        // Flattening and uploading a large cache can take minutes.
        self.json(
            reqwest::Method::POST,
            &format!("/v1/machines/{id}/cache-disk/publish"),
            Body::None,
            std::time::Duration::from_secs(30 * 60),
        )
    }

    /// The authenticated bridge URL for a published guest port.
    ///
    /// A bare path must stay `connect/<port>` with no trailing slash — that is
    /// the route that exists; `connect/<port>/` matches nothing and 404s.
    pub fn connect_url(&self, id: &str, port: u16, path: &str) -> String {
        let suffix = path.trim_start_matches('/');
        let base = self.credentials.base_url();
        if suffix.is_empty() {
            format!("{base}/v1/machines/{id}/connect/{port}")
        } else {
            format!("{base}/v1/machines/{id}/connect/{port}/{suffix}")
        }
    }
}

fn serialize_error(e: serde_json::Error) -> Error {
    Error::new(ErrorKind::Other, format!("encode the request body: {e}"))
}

fn port_bodies(ports: &[Port]) -> Vec<serde_json::Value> {
    ports
        .iter()
        .map(|port| serde_json::json!({ "port": port.port, "hostPort": port.host_port }))
        .collect()
}

/// Turn a non-2xx response into an error naming the status, the server's
/// explanation and the correlation id support will ask for.
fn check_status(
    response: reqwest::blocking::Response,
    method: &reqwest::Method,
    path: &str,
) -> Result<reqwest::blocking::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let request_id = request_id(response.headers());
    let retry_after = retry_after(response.headers());
    let text = response.text().unwrap_or_default();
    Err(status_error(status, method, path, &text, retry_after).with_request_id(request_id))
}

/// Parse `Retry-After` given in delta-seconds, the form the control plane sends.
fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

fn validate_restore_request_id(request_id: &str) -> Result<()> {
    if request_id.is_empty()
        || request_id.len() > 128
        || !request_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(Error::new(
            ErrorKind::Other,
            "restore request ID must contain 1–128 ASCII letters, digits, '-' or '_'",
        ));
    }
    Ok(())
}

fn retryable_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 502 | 503 | 504)
}

/// Whether the client may resend on its own. A rate-limited request never
/// ran, so it is always safe; an unavailable one may have, so only a call that
/// is safe to repeat is sent again.
fn sdk_may_retry(status: u16, method: &reqwest::Method, path: &str) -> bool {
    if status == 429 {
        return true;
    }
    if !retryable_status(status) {
        return false;
    }
    match *method {
        reqwest::Method::GET
        | reqwest::Method::HEAD
        | reqwest::Method::PUT
        | reqwest::Method::DELETE => true,
        reqwest::Method::POST => {
            let route = path.split('?').next().unwrap_or(path);
            ["/start", "/stop", "/resume", "/cancel"]
                .iter()
                .any(|lifecycle| route.ends_with(lifecycle))
        }
        _ => false,
    }
}

fn request_id(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn status_error(
    status: reqwest::StatusCode,
    method: &reqwest::Method,
    path: &str,
    text: &str,
    retry_after: Option<Duration>,
) -> Error {
    let mut message = format!("{method} {path} → {status}");
    let sentence = crate::error::body_sentence(text);
    if !sentence.is_empty() {
        message.push_str(&format!(": {sentence}"));
    }
    let problem = serde_json::from_str::<serde_json::Value>(text.trim()).ok();
    let problem_code = problem
        .as_ref()
        .and_then(|p| p.get("code"))
        .and_then(|c| c.as_str())
        .map(str::to_owned);
    let retryable = problem
        .as_ref()
        .and_then(|p| p.get("retryable"))
        .and_then(|r| r.as_bool())
        .unwrap_or_else(|| retryable_status(status.as_u16()));
    let kind = if problem_code.as_deref() == Some("machine_interrupted") {
        ErrorKind::MachineInterrupted
    } else {
        ErrorKind::from_status(status.as_u16())
    };
    Error::new(kind, message).with_response(status.as_u16(), problem_code, retryable, retry_after)
}

/// The events of a streamed exec: resumable, or the plain stream.
enum ExecEvents {
    Resumable(Box<ResumableEvents>),
    Plain(Box<SseEvents<StreamBody>>),
}

impl Iterator for ExecEvents {
    type Item = StreamEvent;

    fn next(&mut self) -> Option<StreamEvent> {
        match self {
            ExecEvents::Resumable(events) => events.next(),
            ExecEvents::Plain(events) => events.next(),
        }
    }
}

/// One answer to a resumable-exec request.
struct Answer {
    body: Vec<u8>,
}

/// How a request ended.
enum Sent {
    Answer(Answer),
    Unsupported,
    Cancelled,
}

/// The private runtime and plumbing one resumable exec runs on: async, so a
/// read waiting for output can be cut short by a cancel from another thread.
struct ResumableRun {
    runtime: tokio::runtime::Runtime,
    http: reqwest::Client,
    credentials: Credentials,
    tenant: Option<reqwest::header::HeaderValue>,
    cancelled: tokio::sync::watch::Receiver<bool>,
}

impl ResumableRun {
    /// Send one request until it gets an answer that is not worth retrying.
    /// A dropped connection, a timeout and a retryable status (a control
    /// restarting answers 503) are retried, quickly and for up to
    /// [`crate::resumable::RECONNECT_BUDGET`]: every request here is safe to
    /// repeat (a start is idempotent on its exec id, a read on its offset).
    fn send_retrying(
        &mut self,
        method: reqwest::Method,
        path: &str,
        body: Option<&serde_json::Value>,
        timeout: Duration,
        starting: bool,
    ) -> Result<Sent> {
        use crate::resumable::{Backoff, Verdict};
        let mut backoff = Backoff::default();
        loop {
            self.credentials.renew_if_expiring()?;
            let mut request = self
                .http
                .request(
                    method.clone(),
                    format!("{}{path}", self.credentials.base_url()),
                )
                .bearer_auth(self.credentials.api_key())
                .timeout(timeout);
            if let Some(tenant) = &self.tenant {
                request = request.header("Smol-Tenant", tenant);
            }
            if let Some(body) = body {
                request = request.json(body);
            }
            let mut cancelled = self.cancelled.clone();
            let outcome = self.runtime.block_on(async {
                tokio::select! {
                    biased;
                    _ = wait_cancelled(&mut cancelled) => None,
                    r = async {
                        let response = request.send().await?;
                        let status = response.status();
                        let retry = retry_after(response.headers());
                        let rid = request_id(response.headers());
                        let bytes = response.bytes().await?;
                        Ok::<_, reqwest::Error>((status, retry, rid, bytes))
                    } => Some(r),
                }
            });
            let (status, retry, rid, bytes) = match outcome {
                None => return Ok(Sent::Cancelled),
                Some(Ok(answer)) => answer,
                Some(Err(e)) => {
                    // The connection dropped or timed out: the control may be
                    // restarting. Try again; the load balancer picks a control.
                    match backoff.after_failure(None) {
                        Some(wait) => {
                            std::thread::sleep(wait);
                            continue;
                        }
                        None => {
                            return Err(Error::new(
                                ErrorKind::Connection,
                                format!(
                                    "{method} {path} kept failing for {:?}; the command may still be running: {e}",
                                    backoff.failing_for()
                                ),
                            ))
                        }
                    }
                }
            };
            if status.is_success() {
                return Ok(Sent::Answer(Answer {
                    body: bytes.to_vec(),
                }));
            }
            if status == reqwest::StatusCode::UNAUTHORIZED
                && self
                    .credentials
                    .renew_after_rejection(&self.credentials.api_key())
                    .unwrap_or(false)
            {
                continue;
            }
            let code = crate::resumable::problem_code(&bytes);
            match crate::resumable::verdict(status.as_u16(), code.as_deref(), starting) {
                Verdict::Unsupported => return Ok(Sent::Unsupported),
                Verdict::Retry => {
                    if let Some(wait) = backoff.after_failure(retry) {
                        std::thread::sleep(wait);
                        continue;
                    }
                }
                Verdict::Fail => {}
            }
            let text = String::from_utf8_lossy(&bytes);
            return Err(status_error(status, &method, path, &text, retry).with_request_id(rid));
        }
    }
}

/// One step of a resumable exec.
enum Step {
    Piece(crate::resumable::Piece),
    Lost(u64, u64),
    Done(crate::resumable::Outcome),
    Cancelled,
}

/// A resumable exec being followed: reads its output by offset until its end,
/// riding out dropped connections and control restarts.
struct ResumableEvents {
    run: ResumableRun,
    reader: crate::resumable::Reader,
    steps: std::collections::VecDeque<Step>,
    finished: bool,
    stdout: crate::resumable::Utf8Text,
    stderr: crate::resumable::Utf8Text,
}

impl ResumableEvents {
    fn new(run: ResumableRun, machine: &str, exec_id: &str) -> Self {
        Self {
            run,
            reader: crate::resumable::Reader::new(machine, exec_id),
            steps: Default::default(),
            finished: false,
            stdout: Default::default(),
            stderr: Default::default(),
        }
    }

    fn cancelled(run: ResumableRun, machine: &str, exec_id: &str) -> Self {
        let mut events = Self::new(run, machine, exec_id);
        events.steps.push_back(Step::Cancelled);
        events.finished = true;
        events
    }

    /// Queue what one answer carried.
    fn absorb_answer(&mut self, answer: &Answer) -> Result<()> {
        let absorbed = self
            .reader
            .absorb(&answer.body)
            .map_err(|e| Error::new(ErrorKind::Other, e))?;
        if let Some((from, to)) = absorbed.lost {
            self.steps.push_back(Step::Lost(from, to));
        }
        self.steps
            .extend(absorbed.pieces.into_iter().map(Step::Piece));
        if let Some(outcome) = absorbed.done {
            self.steps.push_back(Step::Done(outcome));
            self.finished = true;
            self.forget();
        }
        Ok(())
    }

    /// Delete the exec once its end was read; it would expire on its own.
    fn forget(&mut self) {
        let path = self.reader.delete_path();
        let mut request = self
            .run
            .http
            .delete(format!("{}{path}", self.run.credentials.base_url()))
            .bearer_auth(self.run.credentials.api_key())
            .timeout(Duration::from_secs(10));
        if let Some(tenant) = &self.run.tenant {
            request = request.header("Smol-Tenant", tenant);
        }
        // `send` arms the request's timeout, which needs the runtime.
        let _ = self
            .run
            .runtime
            .block_on(async move { request.send().await });
    }

    /// The next step, reading more when none is queued.
    fn step(&mut self) -> Result<Step> {
        loop {
            if let Some(step) = self.steps.pop_front() {
                return Ok(step);
            }
            if self.finished {
                return Ok(Step::Cancelled);
            }
            let path = self.reader.read_path();
            match self.run.send_retrying(
                reqwest::Method::GET,
                &path,
                None,
                crate::resumable::READ_TIMEOUT,
                false,
            )? {
                Sent::Answer(answer) => self.absorb_answer(&answer)?,
                Sent::Cancelled | Sent::Unsupported => {
                    self.finished = true;
                    return Ok(Step::Cancelled);
                }
            }
        }
    }
}

impl Iterator for ResumableEvents {
    type Item = StreamEvent;

    fn next(&mut self) -> Option<StreamEvent> {
        loop {
            match self.step() {
                Ok(Step::Piece(crate::resumable::Piece::Stdout(b))) => {
                    let text = self.stdout.push(&b);
                    if !text.is_empty() {
                        return Some(StreamEvent::Stdout(text));
                    }
                }
                Ok(Step::Piece(crate::resumable::Piece::Stderr(b))) => {
                    let text = self.stderr.push(&b);
                    if !text.is_empty() {
                        return Some(StreamEvent::Stderr(text));
                    }
                }
                Ok(Step::Lost(from, to)) => {
                    return Some(StreamEvent::Stderr(format!(
                        "[smol: {} bytes of output (offsets {from}..{to}) were dropped by the machine's node before this client read them]\n",
                        to - from
                    )))
                }
                Ok(Step::Done(outcome)) => {
                    let (out, err) = (self.stdout.finish(), self.stderr.finish());
                    if !out.is_empty() {
                        self.steps.push_front(Step::Done(outcome));
                        return Some(StreamEvent::Stdout(out));
                    }
                    if !err.is_empty() {
                        self.steps.push_front(Step::Done(outcome));
                        return Some(StreamEvent::Stderr(err));
                    }
                    self.steps.clear();
                    return Some(match outcome.exit_code {
                        Some(code) => StreamEvent::Exit(code),
                        None => StreamEvent::Error(
                            outcome
                                .error
                                .unwrap_or_else(|| "the command ended without an exit code".into()),
                        ),
                    });
                }
                Ok(Step::Cancelled) => return None,
                Err(e) => {
                    self.finished = true;
                    self.steps.clear();
                    return Some(StreamEvent::Error(e.to_string()));
                }
            }
        }
    }
}

/// Ends a live stream or checkpoint upload from any thread.
/// Clones share one token; cancelling twice is harmless.
#[derive(Debug, Clone)]
pub struct StreamCancel(Arc<tokio::sync::watch::Sender<bool>>);

impl Default for StreamCancel {
    fn default() -> Self {
        Self(Arc::new(tokio::sync::watch::channel(false).0))
    }
}

impl StreamCancel {
    /// A token that has not been cancelled.
    pub fn new() -> Self {
        Self::default()
    }

    /// End the stream: close its connection, or keep it from being opened.
    pub fn cancel(&self) {
        self.0.send_replace(true);
    }

    /// Whether [`Self::cancel`] has been called.
    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }

    fn subscribe(&self) -> tokio::sync::watch::Receiver<bool> {
        self.0.subscribe()
    }
}

/// Resolves once the token is cancelled.
async fn wait_cancelled(cancelled: &mut tokio::sync::watch::Receiver<bool>) {
    // The stream holds a receiver, not the sender, so the sender can go away
    // with the caller's token; that is not a cancel, so wait forever then.
    if cancelled.wait_for(|cancelled| *cancelled).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// A streaming response body, read chunk by chunk on the stream's runtime and
/// abandoned the moment its token is cancelled.
struct StreamBody {
    runtime: tokio::runtime::Runtime,
    /// None once the body ended or was cancelled; dropping it closes the
    /// connection.
    response: Option<reqwest::Response>,
    cancelled: tokio::sync::watch::Receiver<bool>,
    pending: Vec<u8>,
    /// How much of `pending` has been handed out.
    offset: usize,
}

impl Read for StreamBody {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.offset == self.pending.len() {
            let Some(response) = self.response.as_mut() else {
                return Ok(0);
            };
            let cancelled = &mut self.cancelled;
            let next = self.runtime.block_on(async {
                tokio::select! {
                    biased;
                    _ = wait_cancelled(cancelled) => None,
                    chunk = response.chunk() => Some(chunk),
                }
            });
            match next {
                Some(Ok(Some(chunk))) => {
                    self.pending = chunk.to_vec();
                    self.offset = 0;
                }
                Some(Err(e)) => {
                    self.response = None;
                    return Err(std::io::Error::other(e));
                }
                // The body ended, or the caller cancelled: either way close the
                // connection now rather than when the reader is dropped.
                Some(Ok(None)) | None => {
                    self.response = None;
                    return Ok(0);
                }
            }
        }
        let rest = &self.pending[self.offset..];
        let n = buf.len().min(rest.len());
        buf[..n].copy_from_slice(&rest[..n]);
        self.offset += n;
        Ok(n)
    }
}

/// Percent-encode each path segment but keep the separators: the files route is
/// a wildcard, so slashes are structural while spaces and `?`, `#`, `%` in a
/// filename are not.
pub fn encode_path(path: &str) -> String {
    path.split('/')
        .map(|segment| {
            segment
                .bytes()
                .map(|byte| match byte {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                        (byte as char).to_string()
                    }
                    other => format!("%{other:02X}"),
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Server-sent events, parsed off a reader.
///
/// Each event is an `event:` line naming the kind and one or more `data:` lines
/// carrying the payload, ended by a blank line.
struct SseEvents<R: Read> {
    reader: BufReader<R>,
    kind: String,
    data: Vec<String>,
    finished: bool,
}

impl<R: Read> SseEvents<R> {
    fn new(reader: R) -> Self {
        Self {
            reader: BufReader::new(reader),
            kind: String::new(),
            data: Vec::new(),
            finished: false,
        }
    }

    fn take_event(&mut self) -> Option<StreamEvent> {
        let event = sse_event(&self.kind, &self.data.join("\n"));
        self.kind.clear();
        self.data.clear();
        event
    }
}

impl<R: Read> Iterator for SseEvents<R> {
    type Item = StreamEvent;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished {
            return None;
        }
        let mut line = String::new();
        loop {
            line.clear();
            match self.reader.read_line(&mut line) {
                Ok(0) => {
                    self.finished = true;
                    // A stream that ended mid-event still owes that event.
                    return self.take_event();
                }
                Ok(_) => {}
                Err(error) => {
                    self.finished = true;
                    return Some(StreamEvent::Error(error.to_string()));
                }
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                if let Some(event) = self.take_event() {
                    return Some(event);
                }
            } else if let Some(rest) = trimmed.strip_prefix("event:") {
                self.kind = rest.trim().to_string();
            } else if let Some(rest) = trimmed.strip_prefix("data:") {
                self.data
                    .push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
            }
        }
    }
}

fn sse_event(kind: &str, data: &str) -> Option<StreamEvent> {
    match kind {
        "stdout" => Some(StreamEvent::Stdout(data.to_string())),
        "stderr" => Some(StreamEvent::Stderr(data.to_string())),
        "error" => Some(StreamEvent::Error(data.to_string())),
        "exit" => Some(StreamEvent::Exit(
            serde_json::from_str::<serde_json::Value>(data)
                .ok()
                .and_then(|value| value.get("exitCode").and_then(serde_json::Value::as_i64))
                .unwrap_or(0) as i32,
        )),
        _ => None,
    }
}

/// Percent-encode a query value (RFC 3986 unreserved characters pass through).
fn percent_encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    /// A large file over a slow link is given time to arrive; a small one keeps
    /// the ordinary request timeout.
    #[test]
    fn a_transfer_is_given_time_in_proportion_to_its_size() {
        assert_eq!(transfer_timeout(0), REQUEST_TIMEOUT);
        assert_eq!(
            transfer_timeout(1),
            REQUEST_TIMEOUT + Duration::from_secs(1)
        );
        // The cloud's largest file at the floor rate: 400 s on top.
        assert_eq!(
            transfer_timeout(MAX_FILE_BYTES),
            REQUEST_TIMEOUT + Duration::from_secs(400)
        );
    }
    use super::*;

    /// One server standing in for both the control plane and the identity
    /// provider: it rejects `jwt-old`, accepts `jwt-new`, and hands out
    /// `jwt-new` for a refresh. Returns its URL and how many 401s it sent.
    fn rejecting_then_renewing_server() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>)
    {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let rejected = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = rejected.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut request = vec![0_u8; 8192];
                let read = stream.read(&mut request).unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).to_lowercase();
                let (status, body) = if request.starts_with("post /oauth/token") {
                    (
                        "200 OK",
                        r#"{"access_token":"jwt-new","refresh_token":"rt-new","expires_in":86400}"#,
                    )
                } else if request.contains("authorization: bearer jwt-new") {
                    ("200 OK", "[]")
                } else {
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    ("401 Unauthorized", r#"{"error":"unauthorized"}"#)
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (url, rejected)
    }

    #[test]
    fn a_rejected_cli_session_is_renewed_and_the_request_retried_once() {
        let (url, rejected) = rejecting_then_renewing_server();
        let dir = std::env::temp_dir().join(format!("smol-cloud-retry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.toml");
        std::fs::write(
            &config,
            "[cloud]\napi_key = \"jwt-old\"\nrefresh_token = \"rt-old\"\n",
        )
        .unwrap();
        let client = Client::new(Credentials::test_session(
            &url, "jwt-old", "rt-old", &config, &url,
        ))
        .unwrap();

        assert!(client.machines().unwrap().is_empty());
        assert_eq!(rejected.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(client.credentials().api_key(), "jwt-new");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disk_routes_check_before_move() {
        let (url, seen) = scripted_routes(
            &[
                "POST /v1/volumes/block/resolve",
                "POST /v1/volumes/block/handoff",
                "POST /v1/volumes/block/handoff",
            ],
            vec![
                ("200 OK", "", r#"["tenant","vol-1",8]"#),
                ("204 No Content", "", ""),
                ("422 Unprocessable Entity", "", "wrong disk"),
            ],
        );
        let client = Client::new(Credentials::new(url, "test")).unwrap();
        client.check_handoff(&[], true).unwrap();
        assert_eq!(
            client.resolve_disk("work").unwrap(),
            ("tenant".into(), "vol-1".into(), 8)
        );
        client.check_handoff(&["tenant.vol-1"], true).unwrap();
        assert!(client.check_handoff(&["work"], true).is_err());
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn shared_volume_routes() {
        use crate::filesystem::MountMode;
        let (url, seen) = scripted_routes(
            &[
                "POST /v1/filesystems",
                "GET /v1/filesystems",
                "POST /v1/filesystems/dev/access?protocol=2&reader=false",
                "POST /v1/filesystems/dev/session",
            ],
            vec![
                ("201 Created", "", ""),
                (
                    "200 OK",
                    "",
                    r#"[{"name":"dev","storedBytes":1,"shared":true},{"name":"solo","storedBytes":1,"shared":false}]"#,
                ),
                ("200 OK", "", r#"{"bucket":"bucket","prefix":"a/"}"#),
                (
                    "200 OK",
                    "",
                    r#"{"snapshot":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#,
                ),
            ],
        );
        let client = Client::new(Credentials::new(url, "test")).unwrap();
        assert!(client.create_shared_volume(&"x".repeat(58)).is_err());
        assert!(client
            .mount_message(&"x".repeat(58), MountMode::Shared, None)
            .is_err());
        client.create_shared_volume("dev").unwrap();
        let shared = client.shared_volumes().unwrap();
        assert_eq!(shared.len(), 1);
        assert_eq!(shared[0].name, "dev");
        assert_eq!(client.shared_snapshot("dev").unwrap(), "a".repeat(64));
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    #[test]
    fn filesystem_delete_is_sent_once() {
        let (url, seen) = scripted_routes(
            &[
                "DELETE /v1/filesystems/dev",
                "DELETE /v1/filesystems/dev?force=true",
                "DELETE /v1/filesystems/dev",
            ],
            vec![
                (
                    "409 Conflict",
                    "",
                    r#"{"status":409,"code":"conflict","detail":"unmount the writer before deleting this filesystem"}"#,
                ),
                ("202 Accepted", "", ""),
                UNAVAILABLE,
            ],
        );
        let client = Client::new(Credentials::new(url, "test")).unwrap();
        assert!(client.delete_filesystem_volume("dev", false).is_err());
        client.delete_filesystem_volume("dev", true).unwrap();
        // A retried delete could remove a filesystem recreated under the same name.
        assert!(client.delete_filesystem_volume("dev", false).is_err());
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn machine_volume_routes() {
        let (url, seen) = scripted_routes(
            &[
                "POST /v1/volumes",
                "GET /v1/volumes",
                "DELETE /v1/volumes/vol-1",
            ],
            vec![
                (
                    "201 Created",
                    "",
                    r#"{"id":"vol-1","name":"work","status":"available","sizeGb":20,"durability":"durable"}"#,
                ),
                ("200 OK", "", "[]"),
                ("204 No Content", "", ""),
            ],
        );
        let client = Client::new(Credentials::new(url, "test")).unwrap();
        let v = client.create_machine_volume("work", 20).unwrap();
        assert_eq!(v.size_gb, 20);
        assert!(client.machine_volumes().unwrap().is_empty());
        client.delete_machine_volume(&v.id).unwrap();
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn filesystem_volume_routes() {
        let (url, seen) = scripted_routes(
            &[
                "POST /v1/filesystems",
                "GET /v1/filesystems",
                "POST /v1/filesystems/dev/access?protocol=2&reader=true",
                "POST /v1/filesystems/dev/session",
            ],
            vec![
                ("201 Created", "", ""),
                (
                    "200 OK",
                    "",
                    r#"[{"name":"dev","storedBytes":42,"shared":false}]"#,
                ),
                ("200 OK", "", "{}"),
                ("200 OK", "", "{}"),
            ],
        );
        let client = Client::new(Credentials::new(url, "test")).unwrap();
        assert!(client
            .mount_message("../dev", crate::filesystem::MountMode::Reader, None)
            .is_err());
        client.create_filesystem_volume("dev").unwrap();
        let items = client.filesystem_volumes().unwrap();
        assert_eq!(items[0].stored_bytes, 42);
        client
            .mount_message("dev", crate::filesystem::MountMode::Reader, None)
            .unwrap();
        client
            .mount_message(
                "dev",
                crate::filesystem::MountMode::Writer,
                Some(serde_json::json!({"action":"resume"})),
            )
            .unwrap();
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    /// A server that answers each request with the next canned response
    /// (status line, extra headers, body), repeating the last one. Returns its
    /// URL and how many requests it has seen.
    fn scripted_server(
        responses: Vec<(&'static str, &'static str, &'static str)>,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        scripted_routes(&[], responses)
    }

    fn scripted_routes(
        routes: &'static [&'static str],
        responses: Vec<(&'static str, &'static str, &'static str)>,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let n = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if let Some(route) = routes.get(n) {
                    let mut line = String::new();
                    std::io::BufRead::read_line(&mut std::io::BufReader::new(&stream), &mut line)
                        .unwrap();
                    assert_eq!(line.trim_end(), format!("{route} HTTP/1.1"));
                } else {
                    let mut request = vec![0_u8; 8192];
                    let _ = stream.read(&mut request);
                }
                let (status, headers, body) = responses[n.min(responses.len() - 1)];
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (url, seen)
    }

    /// What a control plane without resumable execs answers their start.
    const NO_RESUMABLE_EXECS: (&str, &str, &str) = (
        "404 Not Found",
        "",
        r#"{"status":404,"code":"not_found","detail":"no such route"}"#,
    );

    const UNAVAILABLE: (&str, &str, &str) = (
        "503 Service Unavailable",
        "retry-after: 0\r\n",
        r#"{"status":503,"code":"unavailable","detail":"node restarting","retryable":true}"#,
    );

    const JOB_RUNNING: (&str, &str, &str) = (
        "200 OK",
        "",
        r#"{"id":"j1","machineId":"mach-x","command":["make"],"state":"running","createdAt":"t0"}"#,
    );

    #[test]
    fn a_job_is_polled_until_it_exits_and_its_output_read_to_eof() {
        let (url, seen) = scripted_server(vec![
            ("202 Accepted", "", JOB_RUNNING.2),
            JOB_RUNNING,
            (
                "200 OK",
                "",
                r#"{"id":"j1","machineId":"mach-x","command":["make"],"state":"exited","exitCode":2,"createdAt":"t0","finishedAt":"t1"}"#,
            ),
            // "ok\n" then the byte 0xff, which only the base64 field carries.
            (
                "200 OK",
                "",
                r#"{"stream":"stdout","offset":0,"nextOffset":3,"data":"ok\n","dataB64":"b2sK","eof":false}"#,
            ),
            (
                "200 OK",
                "",
                r#"{"stream":"stdout","offset":3,"nextOffset":4,"data":"\ufffd","dataB64":"/w==","eof":true}"#,
            ),
        ]);
        let client = Client::new(Credentials::new(&url, "smk_test")).unwrap();
        let job = client
            .start_job(
                "mach-x",
                &JobRequest {
                    command: vec!["make".to_string()],
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(job.is_running());
        let done = client
            .wait_job(
                "mach-x",
                &job.id,
                Duration::from_secs(5),
                Duration::from_millis(1),
            )
            .unwrap();
        assert_eq!((done.state.as_str(), done.exit_code), ("exited", Some(2)));
        let out = client.job_output_all("mach-x", &job.id, "stdout").unwrap();
        assert_eq!(out, b"ok\n\xff");
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 5);
    }

    #[test]
    fn a_job_start_is_not_resent_but_a_cancel_is() {
        let (url, seen) = scripted_server(vec![UNAVAILABLE]);
        let client = Client::new(Credentials::new(&url, "smk_test")).unwrap();
        let error = client
            .start_job(
                "mach-x",
                &JobRequest {
                    command: vec!["make".to_string()],
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(error.retryable());
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 1);

        let (url, seen) = scripted_server(vec![UNAVAILABLE, ("202 Accepted", "", JOB_RUNNING.2)]);
        let client = Client::new(Credentials::new(&url, "smk_test")).unwrap();
        client.cancel_job("mach-x", "j1").unwrap();
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn waiting_on_a_job_gives_up_with_a_timeout() {
        let (url, _) = scripted_server(vec![JOB_RUNNING]);
        let client = Client::new(Credentials::new(&url, "smk_test")).unwrap();
        let error = client
            .wait_job(
                "mach-x",
                "j1",
                Duration::from_millis(5),
                Duration::from_millis(1),
            )
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Timeout);
    }

    #[test]
    fn waiting_on_a_stopped_machine_says_to_start_it() {
        let (url, seen) = scripted_server(vec![(
            "200 OK",
            "",
            r#"{"id":"mach-x","state":"stopped","ready":false}"#,
        )]);
        let client = Client::new(Credentials::new(&url, "smk_test")).unwrap();
        let error = client
            .wait_until_ready("mach-x", Duration::from_secs(5), Duration::from_millis(1))
            .unwrap_err();
        assert!(
            error.message().contains("call start() first"),
            "{}",
            error.message()
        );
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn a_read_retries_through_brief_unavailability() {
        let (url, seen) = scripted_server(vec![UNAVAILABLE, UNAVAILABLE, ("200 OK", "", "[]")]);
        let client = Client::new(Credentials::new(&url, "smk_test")).unwrap();
        assert!(client.machines().unwrap().is_empty());
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn an_interrupted_exec_is_typed_retryable_and_not_resent() {
        // A control plane without resumable execs, which then refuses the plain exec.
        let (url, seen) = scripted_server(vec![
            NO_RESUMABLE_EXECS,
            (
                "503 Service Unavailable",
                "retry-after: 2\r\n",
                r#"{"status":503,"code":"machine_interrupted","detail":"the machine stopped","retryable":true}"#,
            ),
        ]);
        let client = Client::new(Credentials::new(&url, "smk_test")).unwrap();
        let error = client
            .exec(
                "mach-x",
                &Command {
                    command: vec!["true".to_string()],
                    ..Default::default()
                },
                REQUEST_TIMEOUT,
            )
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::MachineInterrupted);
        assert!(error.retryable());
        assert_eq!(error.status(), Some(503));
        assert_eq!(error.problem_code(), Some("machine_interrupted"));
        assert_eq!(error.retry_after(), Some(Duration::from_secs(2)));
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn a_rate_limited_exec_is_sent_again_and_zero_retries_turns_it_off() {
        let limited = (
            "429 Too Many Requests",
            "retry-after: 0\r\n",
            r#"{"status":429,"code":"too_many_requests","detail":"rate limit exceeded","retryable":true}"#,
        );
        let (url, seen) = scripted_server(vec![NO_RESUMABLE_EXECS, limited, UNAVAILABLE]);
        let client = Client::new(Credentials::new(&url, "smk_test")).unwrap();
        // The plain exec's 429 is resent; the 503 that follows is not, because
        // a plain exec could run twice.
        let error = client
            .exec(
                "mach-x",
                &Command {
                    command: vec!["true".to_string()],
                    ..Default::default()
                },
                REQUEST_TIMEOUT,
            )
            .unwrap_err();
        assert_eq!(error.status(), Some(503));
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 3);

        let (url, seen) = scripted_server(vec![UNAVAILABLE]);
        let client = Client::new(Credentials::new(&url, "smk_test"))
            .unwrap()
            .with_max_retries(0);
        assert_eq!(client.machines().unwrap_err().status(), Some(503));
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn a_rejected_api_key_is_not_retried() {
        let (url, rejected) = rejecting_then_renewing_server();
        let client = Client::new(Credentials::new(&url, "smk_revoked")).unwrap();

        let error = client.machines().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unauthorized);
        assert_eq!(rejected.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn a_file_over_the_cloud_limit_is_refused_before_it_is_sent() {
        // Nothing listens here: reaching the network would be a Connection error.
        let client = Client::new(Credentials::new("http://127.0.0.1:9", "smk_test")).unwrap();
        let error = client
            .write_file(
                "mach-x",
                "/tmp/big.bin",
                &vec![0; MAX_FILE_BYTES as usize + 1],
            )
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Other);
        assert!(
            error.to_string().contains("accept files up to 100 MiB"),
            "{error}"
        );
    }

    #[test]
    fn a_status_error_shows_the_sentence_not_the_problem_json() {
        let post = reqwest::Method::POST;
        let problem = r#"{"type":"about:blank","title":"Payment Required","status":402,"detail":"this organization has no credit yet","code":"payment_required"}"#;
        let err = status_error(
            reqwest::StatusCode::PAYMENT_REQUIRED,
            &post,
            "/v1/machines",
            problem,
            None,
        );
        assert_eq!(
            err.message(),
            "POST /v1/machines → 402 Payment Required: this organization has no credit yet"
        );
        let old = r#"{"error":"API key has expired","code":"expired_key"}"#;
        let err = status_error(
            reqwest::StatusCode::UNAUTHORIZED,
            &post,
            "/v1/machines",
            old,
            None,
        );
        assert_eq!(
            err.message(),
            "POST /v1/machines → 401 Unauthorized: API key has expired"
        );
        assert_eq!(err.kind(), ErrorKind::from_status(401));
        let text = status_error(
            reqwest::StatusCode::CONFLICT,
            &post,
            "/v1/machines",
            "name taken",
            None,
        );
        assert_eq!(
            text.message(),
            "POST /v1/machines → 409 Conflict: name taken"
        );
        let empty = status_error(
            reqwest::StatusCode::BAD_GATEWAY,
            &post,
            "/v1/machines",
            "",
            None,
        );
        assert_eq!(empty.message(), "POST /v1/machines → 502 Bad Gateway");
    }

    #[test]
    fn a_files_path_keeps_its_separators_and_escapes_the_rest() {
        assert_eq!(encode_path("/tmp/a b.txt"), "/tmp/a%20b.txt");
        assert_eq!(encode_path("/var/log/x?y"), "/var/log/x%3Fy");
        assert_eq!(encode_path("/plain/path"), "/plain/path");
    }

    #[test]
    fn an_exit_event_carries_its_code_out_of_the_json_payload() {
        assert_eq!(
            sse_event("exit", r#"{"exitCode":7}"#),
            Some(StreamEvent::Exit(7))
        );
        // A malformed payload must not lose the exit event itself.
        assert_eq!(sse_event("exit", "not json"), Some(StreamEvent::Exit(0)));
        assert_eq!(sse_event("unknown", "x"), None);
    }

    #[test]
    fn a_stream_is_parsed_event_by_event() {
        let raw = "event: stdout\ndata: hello\n\nevent: stderr\ndata: oops\n\nevent: exit\ndata: {\"exitCode\":3}\n\n";
        let events: Vec<_> = SseEvents::new(raw.as_bytes()).collect();
        assert_eq!(
            events,
            vec![
                StreamEvent::Stdout("hello".into()),
                StreamEvent::Stderr("oops".into()),
                StreamEvent::Exit(3),
            ]
        );
    }

    #[test]
    fn multiple_data_lines_join_the_way_the_spec_says() {
        let raw = "event: stdout\ndata: one\ndata: two\n\n";
        let events: Vec<_> = SseEvents::new(raw.as_bytes()).collect();
        assert_eq!(events, vec![StreamEvent::Stdout("one\ntwo".into())]);
    }

    #[test]
    fn a_stream_cut_short_still_yields_its_last_event() {
        // No trailing blank line: the server died mid-event.
        let raw = "event: stdout\ndata: partial\n";
        let events: Vec<_> = SseEvents::new(raw.as_bytes()).collect();
        assert_eq!(events, vec![StreamEvent::Stdout("partial".into())]);
    }

    /// A control plane with resumable execs whose output is `lines` lines,
    /// served a few bytes per read. Every `drop_every`-th request is cut off
    /// without an answer, as a control restarting does; the first start may be
    /// refused as draining. Returns the URL and every request line seen.
    fn resumable_server(
        lines: usize,
        drop_every: usize,
        refuse_first_start: bool,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use base64::Engine as _;
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        let output: Vec<u8> = (0..lines)
            .flat_map(|i| format!("line {i}\n").into_bytes())
            .collect();
        std::thread::spawn(move || {
            let mut n = 0usize;
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut buf = vec![0_u8; 16384];
                let read = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]).to_string();
                let first = request.lines().next().unwrap_or_default().to_string();
                let body = request
                    .split("\r\n\r\n")
                    .nth(1)
                    .unwrap_or_default()
                    .to_string();
                n += 1;
                log.lock().unwrap().push(format!("{first} {body}"));
                if drop_every > 0 && n.is_multiple_of(drop_every) {
                    drop(stream); // cut off, no answer
                    continue;
                }
                let starts = log
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|l| l.starts_with("POST"))
                    .count();
                let (status, body) = if first.starts_with("POST")
                    && refuse_first_start
                    && starts == 1
                {
                    (
                        "503 Service Unavailable",
                        r#"{"code":"control_draining","retryable":true}"#.to_string(),
                    )
                } else if first.starts_with("DELETE") {
                    ("204 No Content", String::new())
                } else {
                    let after: usize = first
                        .split("after=")
                        .nth(1)
                        .and_then(|v| v.split(['&', ' ']).next())
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    let end = (after + 7).min(output.len());
                    let done = end == output.len();
                    let data =
                        base64::engine::general_purpose::STANDARD.encode(&output[after..end]);
                    (
                        if first.starts_with("POST") { "201 Created" } else { "200 OK" },
                        serde_json::json!({
                            "execId": "x", "state": if done {"exited"} else {"running"},
                            "done": done, "exitCode": if done { serde_json::json!(4) } else { serde_json::Value::Null },
                            "output": [{"stream": if after.is_multiple_of(2) {"stdout"} else {"stderr"}, "offset": after, "data": data}],
                            "next": end, "start": after, "end": output.len(),
                        })
                        .to_string(),
                    )
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (url, seen)
    }

    fn command() -> Command {
        Command {
            command: vec!["build".to_string()],
            ..Default::default()
        }
    }

    /// Connections cut off mid-command (every third request, start included)
    /// cost retries only: every byte arrives once, in order, with the exit code.
    #[test]
    fn a_resumable_exec_rides_out_dropped_connections() {
        let (url, seen) = resumable_server(30, 3, true);
        let client = Client::new(Credentials::new(&url, "smk_test")).unwrap();
        let out = client.exec("mach-r", &command(), REQUEST_TIMEOUT).unwrap();
        use base64::Engine as _;
        let mut bytes = base64::engine::general_purpose::STANDARD
            .decode(out.stdout_b64.unwrap())
            .unwrap();
        bytes.extend(
            base64::engine::general_purpose::STANDARD
                .decode(out.stderr_b64.unwrap())
                .unwrap(),
        );
        let mut all: Vec<u8> = Vec::new();
        let expected: Vec<u8> = (0..30)
            .flat_map(|i| format!("line {i}\n").into_bytes())
            .collect();
        // Stdout and stderr were split by offset; together they are the output.
        all.extend(bytes);
        all.sort_unstable();
        let mut want = expected.clone();
        want.sort_unstable();
        assert_eq!(all, want, "every byte exactly once");
        assert_eq!(out.exit_code, Some(4));
        let seen = seen.lock().unwrap();
        let starts: Vec<_> = seen.iter().filter(|l| l.starts_with("POST")).collect();
        assert!(starts.len() >= 2, "the draining refusal was retried");
        let id = |l: &str| {
            let v: serde_json::Value = serde_json::from_str(
                l.split_once(' ')
                    .unwrap()
                    .1
                    .split_once(' ')
                    .unwrap()
                    .1
                    .split_once(' ')
                    .unwrap()
                    .1,
            )
            .unwrap();
            v["execId"].as_str().unwrap().to_string()
        };
        assert!(
            starts.iter().all(|l| id(l) == id(starts[0])),
            "every start names the same exec"
        );
        assert!(
            seen.iter().any(|l| l.starts_with("DELETE")),
            "the collected exec is deleted"
        );
    }

    /// The streamed form delivers the same bytes in order, as events.
    #[test]
    fn a_streamed_resumable_exec_delivers_output_in_order_across_drops() {
        let (url, _) = resumable_server(20, 4, false);
        let client = Client::new(Credentials::new(&url, "smk_test")).unwrap();
        let mut text = String::new();
        let mut exit = None;
        for event in client.exec_stream("mach-s", &command()).unwrap() {
            match event {
                StreamEvent::Stdout(t) | StreamEvent::Stderr(t) => text.push_str(&t),
                StreamEvent::Exit(code) => exit = Some(code),
                StreamEvent::Error(e) => panic!("{e}"),
            }
        }
        let expected: String = (0..20).map(|i| format!("line {i}\n")).collect();
        assert_eq!(text, expected);
        assert_eq!(exit, Some(4));
    }
}
