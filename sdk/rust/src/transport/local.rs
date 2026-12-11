//! The local engine, driven through a `smolvm` binary.
//!
//! The SDK deliberately does not link the engine crate. Linking it would make
//! this crate unpublishable: crates.io resolves every dependency, optional
//! ones included, and the engine is not published. Driving the CLI keeps the
//! SDK self-contained on crates.io while still running machines on this host.
//!
//! [`resolve_cli`] picks the binary: the engine inside an installed `smol`
//! CLI when its version matches this SDK, else an installed `smolvm` of that
//! version, otherwise the matching engine release, fetched once and cached.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use super::{unsupported, ReadyOptions, Transport};
use crate::config::{EgressInterceptor, Port};
use crate::connect::Target;
use crate::error::{Error, ErrorKind, Result};
use crate::exec::{ExecEvent, ExecOptions, ExecResult, ExecStream, KillHandle};
use crate::machine::{
    BranchOptions, Checkpoint, CheckpointOptions, CheckpointResult, CloudCheckpoint, ImageInfo,
    MachineResources, MachineState, PackOptions, PortEndpoint, Resize, ShareLink, UsageReport,
};

/// How many branches boot at once when a batch does not say.
const DEFAULT_BRANCH_PARALLEL: usize = 8;

fn transfer_dir() -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("smolmachines-transfer-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder
        .tempdir()
        .map_err(|e| Error::new(ErrorKind::Storage, format!("stage file transfer: {e}")))
}

/// Lock a mutex whose guarded state a panic cannot leave half-updated.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn forward_output(
    mut reader: impl Read,
    tx: mpsc::Sender<ExecEvent>,
    event: fn(Vec<u8>) -> ExecEvent,
) {
    let mut buffer = [0; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                // Keep draining if the stream was dropped: the guest command
                // must not fail or block because its reader went away.
                let _ = tx.send(event(buffer[..n].to_vec()));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                let _ = tx.send(ExecEvent::Error(format!("read exec output: {e}")));
                break;
            }
        }
    }
}

/// A native engine invocation, preserving the bundled CLI argument prefix.
#[derive(Clone, Debug)]
pub(crate) struct Engine {
    path: PathBuf,
    bundled: bool,
}

static SELECTED_CLI: std::sync::OnceLock<Engine> = std::sync::OnceLock::new();

pub(crate) fn set_local_cli(path: &Path) -> Result<()> {
    let path = path
        .canonicalize()
        .map_err(|e| Error::new(ErrorKind::Config, format!("locate Smol CLI: {e}")))?;
    let wanted = crate::bootstrap::engine_version();
    if !smol_engine_version_of(&path)
        .is_some_and(|version| crate::bootstrap::is_compatible_engine(&version, &wanted))
    {
        return Err(Error::new(
            ErrorKind::Config,
            format!("The selected Smol CLI must provide engine {wanted}"),
        ));
    }
    let selected = SELECTED_CLI.get_or_init(|| Engine {
        path: path.clone(),
        bundled: true,
    });
    if selected.path != path {
        return Err(Error::new(
            ErrorKind::Conflict,
            "The local CLI is already fixed for this process",
        ));
    }
    Ok(())
}

impl Engine {
    pub(crate) fn command(&self) -> Command {
        let mut command = Command::new(&self.path);
        if self.bundled {
            command.arg("_engine");
        }
        command
    }

    fn display(&self) -> std::path::Display<'_> {
        self.path.display()
    }
}

pub(crate) fn resolve_cli() -> Result<PathBuf> {
    let engine = resolve_engine()?;
    if engine.bundled {
        #[cfg(not(unix))]
        return Err(Error::new(
            ErrorKind::NotSupported,
            "Use engine_command() to launch the bundled engine on this platform",
        ));
        #[cfg(unix)]
        return engine_shim_for(&engine.path);
    }
    Ok(engine.path)
}

/// Prefer an explicit engine, then a matching CLI, then a matching engine
/// installation, and finally the cached release. Never silently mix versions.
pub(crate) fn resolve_engine() -> Result<Engine> {
    if let Some(engine) = SELECTED_CLI.get() {
        return Ok(engine.clone());
    }
    if let Some(explicit) = std::env::var_os("SMOLVM").map(PathBuf::from) {
        let cli = explicit_cli(explicit)?;
        log::debug!("engine: {} (SMOLVM is set)", cli.display());
        return Ok(Engine {
            path: cli,
            bundled: false,
        });
    }
    let wanted = crate::bootstrap::engine_version();
    let (choice, skipped) = choose_engine(
        smol_candidates(),
        installed_candidates(),
        &wanted,
        smol_engine_version_of,
        engine_version_of,
    );
    log_skipped(&skipped, &wanted);
    match choice {
        EngineChoice::Smol(smol) => {
            log::debug!(
                "engine: {} _engine (installed CLI, version {wanted})",
                smol.display()
            );
            Ok(Engine {
                path: smol,
                bundled: true,
            })
        }
        EngineChoice::Smolvm(cli) => {
            log::debug!(
                "engine: {} (an installed smolvm of version {wanted}; no smol CLI of that version)",
                cli.display()
            );
            Ok(Engine {
                path: cli,
                bundled: false,
            })
        }
        EngineChoice::Fetch => {
            // Nothing usable installed: fetch the engine this SDK was built
            // against. Only a local machine ever gets here, and only once; it
            // is cached after.
            log::debug!(
                "engine: no installed smol or smolvm of version {wanted}; using the cached release"
            );
            crate::bootstrap::ensure_engine()
                .map(|path| Engine {
                    path,
                    bundled: false,
                })
                .map_err(|e| {
                    if skipped.is_empty() {
                        return e;
                    }
                    let found: Vec<String> = skipped
                        .iter()
                        .map(|(path, version)| {
                            let version = version.as_deref().unwrap_or("an unknown version");
                            format!("{} ({version})", path.display())
                        })
                        .collect();
                    Error::new(
                        e.kind(),
                        format!(
                        "{e}; installed CLIs skipped because this SDK needs engine {wanted}: {}",
                        found.join(", ")
                    ),
                    )
                })
        }
    }
}

/// Which installed engine, if any, serves an SDK wanting `wanted`.
#[derive(Debug, PartialEq, Eq)]
enum EngineChoice {
    /// The engine inside this `smol` CLI.
    Smol(PathBuf),
    /// This `smolvm` binary.
    Smolvm(PathBuf),
    /// Nothing installed matches; fetch the release.
    Fetch,
}

/// The first compatible `smol`, else the first compatible `smolvm`, else a
/// fetch, with every candidate passed over and the version it reported.
fn choose_engine(
    smol: Vec<PathBuf>,
    smolvm: Vec<PathBuf>,
    wanted: &str,
    smol_version_of: impl Fn(&Path) -> Option<String>,
    smolvm_version_of: impl Fn(&Path) -> Option<String>,
) -> (EngineChoice, Vec<(PathBuf, Option<String>)>) {
    let (found, mut skipped) = first_compatible(smol, wanted, smol_version_of);
    if let Some(smol) = found {
        return (EngineChoice::Smol(smol), skipped);
    }
    let (found, skipped_smolvm) = first_compatible(smolvm, wanted, smolvm_version_of);
    skipped.extend(skipped_smolvm);
    match found {
        Some(cli) => (EngineChoice::Smolvm(cli), skipped),
        None => (EngineChoice::Fetch, skipped),
    }
}

fn log_skipped(skipped: &[(PathBuf, Option<String>)], wanted: &str) {
    for (path, version) in skipped {
        match version {
            Some(version) => log::debug!(
                "engine: skipped {} (engine {version}; this SDK needs {wanted})",
                path.display()
            ),
            None => log::debug!(
                "engine: skipped {} (no engine version readable; a smol CLI older than \
                 the engine passthrough, or a binary that does not run)",
                path.display()
            ),
        }
    }
}

/// Installed `smol` CLIs, most preferred first: `PATH`, then the installer's
/// default location, then `~/.local/bin`.
fn smol_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    // When the CLI embeds this SDK, prefer its own engine, including when
    // invoked by absolute path outside PATH. Probe it normally before use.
    if let Ok(path) = std::env::current_exe() {
        if matches!(
            path.file_stem().and_then(|s| s.to_str()),
            Some("smol" | "smol-bin")
        ) {
            candidates.push(path);
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(format!("smol{}", std::env::consts::EXE_SUFFIX));
            if candidate.is_file() && !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for suffix in [".smol/smol", ".local/bin/smol"] {
            let candidate = home.join(format!("{suffix}{}", std::env::consts::EXE_SUFFIX));
            if candidate.is_file() && !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
    }
    candidates
}

/// The engine version a `smol` CLI carries, from `smol _engine --version`.
///
/// `None` for a `smol` that predates the engine passthrough (its `--version`
/// names an engine, but nothing here could drive it), so such a CLI is passed
/// over like any other incompatible install.
pub(crate) fn smol_engine_version_of(smol: &Path) -> Option<String> {
    let mut command = Command::new(smol);
    command
        .args(["_engine", "--version"])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    retry_text_busy(|| command.output())
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| parse_version_line(&String::from_utf8_lossy(&out.stdout)))
}

/// A `smolvm` stand-in that runs the engine inside `smol`.
///
/// The SDK, and the programs [`crate::engine_cli`] serves, spawn the engine
/// as a binary taking `machine …` arguments, so the passthrough is wrapped in
/// a one-line script under the SDK's cache, one per `smol` path, rewritten
/// only when its contents would change.
#[cfg(unix)]
pub(crate) fn engine_shim_for(smol: &Path) -> Result<PathBuf> {
    engine_shim_in(&crate::bootstrap::cache_root()?, smol)
}

#[cfg(unix)]
fn engine_shim_in(cache_root: &Path, smol: &Path) -> Result<PathBuf> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    smol.hash(&mut hasher);
    let dir = cache_root
        .join("smol-engine")
        .join(format!("{:016x}", hasher.finish()));
    let shim = dir.join(format!("smolvm{}", std::env::consts::EXE_SUFFIX));
    let wanted = format!(
        "#!/bin/sh\n\
         # Written by the smolmachines crate: the engine inside the installed smol CLI.\n\
         exec {} _engine \"$@\"\n",
        shell_quote(smol)
    );
    if std::fs::read_to_string(&shim).is_ok_and(|current| current == wanted) {
        return Ok(shim);
    }
    let io = |what: &str, e: std::io::Error| {
        Error::new(
            ErrorKind::Storage,
            format!("{what} {}: {e}", shim.display()),
        )
    };
    std::fs::create_dir_all(&dir).map_err(|e| io("create the directory for", e))?;
    let mut temp = tempfile::Builder::new()
        .prefix("smolvm.")
        .tempfile_in(&dir)
        .map_err(|e| io("stage", e))?;
    temp.write_all(wanted.as_bytes())
        .map_err(|e| io("write", e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o755))
            .map_err(|e| io("mark executable", e))?;
    }
    temp.persist(&shim).map_err(|e| io("install", e.error))?;
    Ok(shim)
}

/// `path` as one POSIX shell word.
#[cfg(unix)]
fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"))
}

/// Installed `smolvm` binaries, most preferred first.
fn installed_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(format!("smolvm{}", std::env::consts::EXE_SUFFIX));
            if candidate.is_file() {
                candidates.push(candidate);
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for suffix in [".local/bin/smolvm", ".smolvm/smolvm"] {
            let candidate = home.join(format!("{suffix}{}", std::env::consts::EXE_SUFFIX));
            if candidate.is_file() && !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
    }
    candidates
}

/// The first candidate whose engine version is compatible with `wanted`, and
/// every candidate passed over with the version it reported.
fn first_compatible(
    candidates: Vec<PathBuf>,
    wanted: &str,
    version_of: impl Fn(&Path) -> Option<String>,
) -> (Option<PathBuf>, Vec<(PathBuf, Option<String>)>) {
    let mut skipped = Vec::new();
    for candidate in candidates {
        let version = version_of(&candidate);
        if version
            .as_deref()
            .is_some_and(|v| crate::bootstrap::is_compatible_engine(v, wanted))
        {
            return (Some(candidate), skipped);
        }
        skipped.push((candidate, version));
    }
    (None, skipped)
}

/// The version `smolvm --version` reports (`smolvm 1.18.0` → `1.18.0`),
/// remembered per binary so each machine operation does not re-run it.
pub(crate) fn engine_version_of(cli: &Path) -> Option<String> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<HashMap<PathBuf, Option<String>>>> = OnceLock::new();
    let seen = SEEN.get_or_init(Default::default);
    if let Some(version) = seen.lock().ok().and_then(|s| s.get(cli).cloned()) {
        return version;
    }
    let mut command = Command::new(cli);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    let version = retry_text_busy(|| command.output())
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| parse_version_line(&String::from_utf8_lossy(&out.stdout)));
    if let Ok(mut s) = seen.lock() {
        s.insert(cli.to_path_buf(), version.clone());
    }
    version
}

fn parse_version_line(output: &str) -> Option<String> {
    output
        .lines()
        .next()?
        .split_whitespace()
        .find(|word| {
            word.trim_start_matches('v')
                .starts_with(|c: char| c.is_ascii_digit())
        })
        .map(str::to_string)
}

/// `ETXTBSY`: the same value on Linux and macOS.
const TEXT_FILE_BUSY: i32 = 26;

/// Start a process, retrying briefly while the kernel reports its binary busy.
///
/// A binary written moments ago (the engine this SDK just extracted, or any
/// freshly written executable) can still be open for writing in a child that
/// another thread forked before that child execs. Until the child execs and
/// drops the inherited handle, starting the binary fails with `ETXTBSY`; the
/// window is a few milliseconds, so waiting it out is enough.
fn retry_text_busy<T>(mut start: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut delay = Duration::from_millis(5);
    for _ in 0..8 {
        match start() {
            Err(e) if e.raw_os_error() == Some(TEXT_FILE_BUSY) => {
                thread::sleep(delay);
                delay *= 2;
            }
            other => return other,
        }
    }
    start()
}

pub(crate) fn explicit_cli(path: PathBuf) -> Result<PathBuf> {
    if path.is_file() {
        Ok(path)
    } else {
        Err(Error::new(
            ErrorKind::Config,
            format!("SMOLVM must name an existing binary: {}", path.display()),
        ))
    }
}

/// The one `machine update` call that leaves a stopped machine with exactly
/// `policy`. `--reset-allow-list` drops whatever the machine allowed before, so
/// an earlier, wider grant never lingers beside the new one; `--net` with an
/// empty list is the engine's explicit "every host".
pub(crate) fn update_network_args(
    name: &str,
    policy: &crate::config::NetworkPolicy,
) -> Result<Vec<String>> {
    use crate::config::NetworkPolicy;
    let mut args: Vec<String> = ["machine", "update", "--name", name]
        .into_iter()
        .map(str::to_string)
        .collect();
    match policy {
        NetworkPolicy::Blocked => args.push("--no-net".to_string()),
        NetworkPolicy::Open => args.extend(["--net".to_string(), "--reset-allow-list".to_string()]),
        NetworkPolicy::AllowHosts(hosts) => {
            if hosts.iter().all(|host| host.trim().is_empty()) {
                return Err(Error::new(
                    ErrorKind::Config,
                    "AllowHosts needs at least one host; use NetworkPolicy::Blocked for no network",
                ));
            }
            args.extend(["--net".to_string(), "--reset-allow-list".to_string()]);
            for host in hosts {
                let host = host.trim();
                if host.is_empty() {
                    continue;
                }
                args.push("--allow-host-pattern".to_string());
                args.push(host.to_string());
            }
        }
    }
    Ok(args)
}

/// The policy a `machine ls --json` row describes, with the engine's stored
/// allow-list entries turned back into the patterns `update_network` takes:
/// `=host` (an exact match) becomes `host`, `*.domain` stays, and a bare
/// `host` (the engine's apex-and-subdomains form) becomes `host` plus
/// `*.host`. An engine that predates the `allowed_hosts` field reports a
/// networked machine as open.
pub(crate) fn network_policy_of(row: &serde_json::Value) -> crate::config::NetworkPolicy {
    use crate::config::NetworkPolicy;
    if !row
        .get("network")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return NetworkPolicy::Blocked;
    }
    let mut hosts: Vec<String> = Vec::new();
    for entry in row
        .get("allowed_hosts")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|host| host.as_str())
    {
        if let Some(exact) = entry.strip_prefix('=') {
            hosts.push(exact.to_string());
        } else if entry.starts_with("*.") {
            hosts.push(entry.to_string());
        } else {
            hosts.push(entry.to_string());
            hosts.push(format!("*.{entry}"));
        }
    }
    if hosts.is_empty() {
        NetworkPolicy::Open
    } else {
        NetworkPolicy::AllowHosts(hosts)
    }
}

/// The rows of `machine ls --json`, which older engines wrap in `machines`.
fn machine_rows(out: &[u8]) -> Result<Vec<serde_json::Value>> {
    let rows: serde_json::Value = serde_json::from_slice(out)
        .map_err(|e| Error::new(ErrorKind::Other, format!("read the machine list: {e}")))?;
    Ok(rows
        .as_array()
        .cloned()
        .or_else(|| rows.get("machines").and_then(|m| m.as_array()).cloned())
        .unwrap_or_default())
}

/// Every machine the local engine knows, as `machine ls --json` rows.
pub(crate) fn list_rows() -> Result<Vec<serde_json::Value>> {
    let cli = resolve_engine()?;
    let args = ["machine", "ls", "--json"];
    let output = retry_text_busy(|| {
        cli.command()
            .args(args)
            .stdin(Stdio::null())
            .env_remove("SMOLVM_BOOT_BINARY")
            .output()
    })
    .map_err(|e| Error::new(ErrorKind::Other, format!("run {}: {e}", cli.display())))?;
    if !output.status.success() {
        return Err(cli_error(&args, &output.stderr, &output.stdout));
    }
    machine_rows(&output.stdout)
}

/// Credential values for the engine processes this SDK runs, by variable:
/// the CLI resolves a binding from its own environment. Shown by name only.
#[derive(Clone, Default)]
pub(crate) struct CredentialEnv(Vec<(String, String)>);

impl CredentialEnv {
    pub(crate) fn new(pairs: Vec<(String, String)>) -> Self {
        Self(pairs)
    }

    fn apply(&self, command: &mut Command) {
        command.envs(self.0.iter().map(|(var, value)| (var, value)));
    }

    /// Supply `value` for `var`, replacing what was supplied for it before.
    fn set(&mut self, var: &str, value: &str) {
        self.0.retain(|(v, _)| v != var);
        self.0.push((var.to_string(), value.to_string()));
    }
}

/// A machine's credential bindings as its status row lists them: name,
/// variable and hosts. None from an engine whose rows predate the list.
pub(crate) fn bindings_of(row: &serde_json::Value) -> Option<Vec<(String, String, Vec<String>)>> {
    row.get("credentials")?
        .as_array()?
        .iter()
        .map(|b| {
            let text = |key: &str| b.get(key)?.as_str().map(str::to_string);
            let hosts = b
                .get("hosts")?
                .as_array()?
                .iter()
                .filter_map(|h| h.as_str().map(str::to_string))
                .collect();
            Some((text("name")?, text("env_var")?, hosts))
        })
        .collect()
}

impl std::fmt::Debug for CredentialEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|(var, _)| var))
            .finish()
    }
}

/// A Smolfile written for one `machine create` and removed after it.
pub(crate) struct TempSmolfile(PathBuf);

impl TempSmolfile {
    pub(crate) fn write(contents: String) -> Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "smol-sdk-{}-{}.smolfile",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::write(&path, contents)
            .map_err(|e| Error::new(ErrorKind::Other, format!("write {}: {e}", path.display())))?;
        Ok(Self(path))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempSmolfile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[derive(Debug)]
pub(crate) struct LocalTransport {
    name: String,
    cli: Engine,
    /// Credential values this SDK supplied, applied to every engine call so
    /// any start resolves them.
    credential_env: std::sync::Mutex<CredentialEnv>,
    /// Ports selected at creation; attached handles query the engine's mappings.
    ports: Vec<Port>,
    interceptor: std::sync::Mutex<Option<EgressInterceptor>>,
}

impl LocalTransport {
    pub(crate) fn new(name: impl Into<String>) -> Result<Self> {
        Ok(Self {
            name: name.into(),
            cli: resolve_engine()?,
            credential_env: Default::default(),
            ports: Vec::new(),
            interceptor: std::sync::Mutex::new(None),
        })
    }

    pub(crate) fn set_interceptor(&mut self, binding: EgressInterceptor) -> Result<()> {
        *self
            .interceptor
            .get_mut()
            .map_err(|_| Error::new(ErrorKind::Other, "interceptor lock poisoned"))? =
            Some(binding);
        Ok(())
    }

    /// Run a CLI command and hand back its exit code and streams.
    fn cli(&self, args: &[&str]) -> Result<(i32, Vec<u8>, Vec<u8>)> {
        self.cli_with_token(args, None)
    }

    fn cli_with_token(
        &self,
        args: &[&str],
        token: Option<&str>,
    ) -> Result<(i32, Vec<u8>, Vec<u8>)> {
        let mut command = self.cli.command();
        command
            .args(args)
            .stdin(Stdio::null())
            // See assets.rs: this variable makes the engine tie the VM's life
            // to its parent, and every CLI call here is short-lived.
            .env_remove("SMOLVM_BOOT_BINARY");
        self.credential_env
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .apply(&mut command);
        if let Some(token) = token {
            command.env("SMOLVM_INTERCEPTOR_TOKEN", token);
        }
        let output = retry_text_busy(|| command.output()).map_err(|e| {
            Error::new(ErrorKind::Other, format!("run {}: {e}", self.cli.display()))
        })?;
        Ok((
            output.status.code().unwrap_or(-1),
            output.stdout,
            output.stderr,
        ))
    }

    /// Run a CLI command that is expected to succeed.
    fn run(&self, args: &[&str]) -> Result<Vec<u8>> {
        let (code, stdout, stderr) = self.cli(args)?;
        if code == 0 {
            return Ok(stdout);
        }
        Err(cli_error(args, &stderr, &stdout))
    }

    fn run_with_token(&self, args: &[&str], token: Option<&str>) -> Result<Vec<u8>> {
        let (code, stdout, stderr) = self.cli_with_token(args, token)?;
        if code == 0 {
            return Ok(stdout);
        }
        Err(cli_error(args, &stderr, &stdout))
    }

    /// This machine's row from `machine ls --json`.
    /// The machine's credential bindings, from an engine that lists them.
    fn bindings(&self) -> Result<Vec<(String, String, Vec<String>)>> {
        bindings_of(&self.record()?).ok_or_else(|| {
            Error::new(
                ErrorKind::NotSupported,
                "changing credential bindings needs smolvm 1.36.1 or newer",
            )
        })
    }

    /// Supply these `(variable, value)` pairs to every later engine call.
    fn supply<'a>(&self, values: impl IntoIterator<Item = (&'a str, &'a str)>) {
        let mut env = self
            .credential_env
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (var, value) in values {
            env.set(var, value);
        }
    }

    /// Hand a running machine the supplied values of these bindings; a stopped
    /// one reads them at its next start.
    fn refresh_credentials(&self, names: &[String]) -> Result<()> {
        if names.is_empty() || self.state() != MachineState::Running {
            return Ok(());
        }
        let mut args = vec!["machine", "credentials", "refresh", "--name", &self.name];
        args.extend(names.iter().map(String::as_str));
        self.run(&args).map(|_| ())
    }

    fn record(&self) -> Result<serde_json::Value> {
        let out = self.run(&["machine", "ls", "--json"])?;
        machine_rows(&out)?
            .into_iter()
            .find(|row| row.get("name").and_then(|n| n.as_str()) == Some(&self.name))
            .ok_or_else(|| Error::new(ErrorKind::NotFound, format!("VM not found: {}", self.name)))
    }

    fn published_ports(&self) -> Result<Vec<Port>> {
        if !self.ports.is_empty() {
            return Ok(self.ports.clone());
        }
        let row = self.record()?;
        let ports = row.get("port_mappings").and_then(|p| p.as_array()).ok_or_else(|| {
            Error::new(ErrorKind::NotSupported, "This engine does not expose published port mappings; update Smol before reconnecting to a service")
        })?;
        ports
            .iter()
            .filter(|p| p["protocol"].as_str() == Some("tcp"))
            .map(|p| {
                let port = |key: &str| {
                    p[key]
                        .as_u64()
                        .and_then(|v| u16::try_from(v).ok())
                        .filter(|v| *v != 0)
                        .ok_or_else(|| {
                            Error::new(
                                ErrorKind::Other,
                                "The engine returned an invalid published port",
                            )
                        })
                };
                Ok(Port::new(port("host")?, port("guest")?))
            })
            .collect()
    }

    /// Check that the machine is running or starting, for a connect that must
    /// not start anything on its own.
    ///
    /// With `start_if_stopped`, a stopped machine is started and a paused one
    /// resumed here; otherwise either is an [`ErrorKind::InvalidState`] error
    /// that names the state and the fix. A machine in transition is told to
    /// be waited for, a missing one is [`ErrorKind::NotFound`].
    pub(crate) fn require_running(&self, start_if_stopped: bool) -> Result<()> {
        let row = self.record()?;
        let raw = row.get("state").and_then(|s| s.as_str()).unwrap_or("");
        let name = &self.name;
        let invalid = |message: String| Err(Error::new(ErrorKind::InvalidState, message));
        match MachineState::parse(raw) {
            MachineState::Running | MachineState::Started | MachineState::Starting => Ok(()),
            MachineState::Stopped if start_if_stopped => self.start(),
            MachineState::Paused if start_if_stopped => self.resume(),
            MachineState::Stopped => invalid(format!(
                "machine '{name}' is stopped, and connecting does not start it; start it first \
                 with `smol machine start --name {name}` (add --branchable if it will be \
                 branched), or connect with ConnectOptions::start_if_stopped()"
            )),
            MachineState::Paused => invalid(format!(
                "machine '{name}' is paused, and connecting does not resume it; resume it first \
                 with `smol machine resume --name {name}`, or connect with \
                 ConnectOptions::start_if_stopped()"
            )),
            MachineState::Pausing | MachineState::Stopping => invalid(format!(
                "machine '{name}' is {raw}; wait for it to finish, then connect again"
            )),
            MachineState::Error => invalid(format!(
                "machine '{name}' is in an error state; see `smol machine status --name {name}`, \
                 then start it again"
            )),
            MachineState::Deleted => Err(Error::new(
                ErrorKind::NotFound,
                format!("machine '{name}' has been deleted"),
            )),
            MachineState::Unknown => Err(Error::new(
                ErrorKind::Other,
                format!("machine '{name}' reports a state this SDK does not know: '{raw}'"),
            )),
        }
    }

    /// Start a command and return at once, as the cloud does: its pid in
    /// [`ExecResult::pid`] and as `pid=<n>` on stdout.
    fn exec_background(&self, command: &[String], options: &ExecOptions) -> Result<ExecResult> {
        if options.timeout.is_some() || options.tty || options.stdin || options.stdin_text.is_some()
        {
            return Err(Error::new(
                ErrorKind::Config,
                "a background command takes no timeout, terminal or stdin",
            ));
        }
        let mut args = self.exec_args(command, options);
        args.insert(2, "--detach".into());
        let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, stdout, stderr) = self.cli(&borrowed)?;
        if code != 0 {
            return Err(cli_error(&borrowed, &stderr, &stdout));
        }
        let printed = String::from_utf8_lossy(&stdout);
        let pid: u32 = printed.trim().parse().map_err(|_| {
            Error::new(
                ErrorKind::Other,
                format!("background exec printed no pid: {printed:?}"),
            )
        })?;
        Ok(ExecResult {
            exit_code: 0,
            stdout: format!("pid={pid}\n").into_bytes(),
            stderr: Vec::new(),
            pid: Some(pid),
        })
    }

    fn exec_args<'a>(&'a self, command: &'a [String], options: &'a ExecOptions) -> Vec<String> {
        let mut args = vec![
            "machine".into(),
            "exec".into(),
            "--name".into(),
            self.name.clone(),
        ];
        for (key, value) in &options.env {
            args.push("--env".into());
            args.push(format!("{key}={value}"));
        }
        if let Some(workdir) = &options.workdir {
            args.push("--workdir".into());
            args.push(workdir.clone());
        }
        push_timeout_and_user(&mut args, options);
        if options.tty {
            args.push("--tty".into());
        }
        if options.stdin {
            args.push("--interactive".into());
        }
        args.push("--".into());
        args.extend(command.iter().cloned());
        args
    }
}

/// The CLI flags for a command's timeout and user, shared by `exec` and `run`.
fn push_timeout_and_user(args: &mut Vec<String>, options: &ExecOptions) {
    if let Some(timeout) = options.timeout {
        // Whole milliseconds, rounded up so a sub-second timeout neither turns
        // into zero (which the CLI rejects) nor into a longer whole second.
        let millis = timeout.as_nanos().div_ceil(1_000_000);
        args.push("--timeout".into());
        args.push(format!("{millis}ms"));
    }
    if let Some(user) = &options.user {
        // One argument, so a user that starts with `-` cannot read as a flag.
        args.push(format!("--user={user}"));
    }
}

/// Turn a non-zero CLI exit into an error that keeps what the CLI said.
fn cli_error(args: &[&str], stderr: &[u8], stdout: &[u8]) -> Error {
    let message = String::from_utf8_lossy(if stderr.is_empty() { stdout } else { stderr })
        .trim()
        .to_string();
    let kind = if message.contains("not found") || message.contains("vm not found") {
        ErrorKind::NotFound
    } else if message.contains("already exists") || message.contains("in use") {
        ErrorKind::Conflict
    } else if message.contains("is frozen") || message.contains("not running") {
        ErrorKind::InvalidState
    } else {
        ErrorKind::Other
    };
    Error::new(
        kind,
        if message.is_empty() {
            format!("smolvm {} failed", args.join(" "))
        } else {
            message
        },
    )
}

impl Transport for LocalTransport {
    fn name(&self) -> &str {
        &self.name
    }

    fn id(&self) -> &str {
        &self.name
    }

    fn target(&self) -> Target {
        Target::Local
    }

    fn ssh_connection(&self) -> Result<crate::machine::SshConnection> {
        let output = self.run(&["machine", "ssh-config", "--name", &self.name])?;
        serde_json::from_slice(&output).map_err(|error| {
            Error::new(
                ErrorKind::Other,
                format!("read machine SSH configuration: {error}"),
            )
        })
    }

    fn state(&self) -> MachineState {
        match self.record() {
            Ok(row) => row
                .get("state")
                .and_then(|s| s.as_str())
                .map(MachineState::parse)
                .unwrap_or(MachineState::Unknown),
            Err(e) if e.kind() == ErrorKind::NotFound => MachineState::Deleted,
            Err(_) => MachineState::Unknown,
        }
    }

    fn is_running(&self) -> bool {
        matches!(self.state(), MachineState::Running | MachineState::Started)
    }

    fn pid(&self) -> Option<i32> {
        self.record()
            .ok()
            .and_then(|row| row.get("pid").and_then(|p| p.as_i64()))
            .map(|pid| pid as i32)
    }

    fn ready(&self) -> Result<bool> {
        // A local machine's agent is connected as part of starting it, so
        // running is ready.
        Ok(self.is_running())
    }

    fn wait_until_ready(&self, options: ReadyOptions) -> Result<()> {
        let deadline = Instant::now() + options.timeout;
        loop {
            if self.ready()? {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(Error::new(
                    ErrorKind::Timeout,
                    format!(
                        "machine {} not ready after {:?} (state={})",
                        self.name,
                        options.timeout,
                        self.state()
                    ),
                ));
            }
            thread::sleep(options.interval);
        }
    }

    fn start(&self) -> Result<()> {
        let binding = self
            .interceptor
            .lock()
            .map_err(|_| Error::new(ErrorKind::Other, "interceptor lock poisoned"))?
            .clone();
        match binding {
            Some(binding) => self
                .run_with_token(
                    &[
                        "machine",
                        "start",
                        "--name",
                        &self.name,
                        "--egress-interceptor",
                        &binding.address.to_string(),
                    ],
                    Some(&binding.token),
                )
                .map(|_| ()),
            None => self
                .run(&["machine", "start", "--name", &self.name])
                .map(|_| ()),
        }
    }

    fn start_with_interceptor(&self, binding: &EgressInterceptor) -> Result<()> {
        self.run_with_token(
            &[
                "machine",
                "start",
                "--name",
                &self.name,
                "--egress-interceptor",
                &binding.address.to_string(),
            ],
            Some(&binding.token),
        )?;
        *self
            .interceptor
            .lock()
            .map_err(|_| Error::new(ErrorKind::Other, "interceptor lock poisoned"))? =
            Some(binding.clone());
        Ok(())
    }

    fn start_branchable(&self) -> Result<()> {
        if self
            .interceptor
            .lock()
            .map_err(|_| Error::new(ErrorKind::Other, "interceptor lock poisoned"))?
            .is_some()
        {
            return Err(Error::new(
                ErrorKind::NotSupported,
                "egress interception cannot be combined with branchable machines",
            ));
        }
        self.run(&["machine", "start", "--name", &self.name, "--branchable"])
            .map(|_| ())
    }

    fn stop(&self) -> Result<()> {
        self.run(&["machine", "stop", "--name", &self.name])
            .map(|_| ())
    }

    fn pause(&self) -> Result<()> {
        self.run(&["machine", "pause", "--name", &self.name])
            .map(|_| ())
    }

    fn resume(&self) -> Result<()> {
        // A pause never saves the interceptor binding, so the handle gives
        // its own again, the token in the environment only.
        let binding = self
            .interceptor
            .lock()
            .map_err(|_| Error::new(ErrorKind::Other, "interceptor lock poisoned"))?
            .clone();
        match binding {
            Some(binding) => self
                .run_with_token(
                    &[
                        "machine",
                        "resume",
                        "--name",
                        &self.name,
                        "--egress-interceptor",
                        &binding.address.to_string(),
                    ],
                    Some(&binding.token),
                )
                .map(|_| ()),
            None => self
                .run(&["machine", "resume", "--name", &self.name])
                .map(|_| ()),
        }
    }

    fn delete(&self) -> Result<()> {
        self.run(&["machine", "delete", "--name", &self.name, "--force"])
            .map(|_| ())
    }

    fn exec(&self, command: Vec<String>, options: ExecOptions) -> Result<ExecResult> {
        if options.background {
            return self.exec_background(&command, &options);
        }
        if let Some(text) = options.stdin_text.clone() {
            // The CLI reads stdin only on an interactive exec: stream it in and
            // collect what comes back.
            let mut stream = self.exec_stream(command, options.stdin(true))?;
            if let Some(mut stdin) = stream.stdin() {
                stdin
                    .write_all(text.as_bytes())
                    .map_err(|e| Error::new(ErrorKind::Other, format!("write exec stdin: {e}")))?;
            }
            return Ok(stream.collect_result());
        }
        let args = self.exec_args(&command, &options);
        let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
        let (exit_code, stdout, stderr) = self.cli(&borrowed)?;
        Ok(ExecResult {
            exit_code,
            stdout,
            stderr,
            pid: None,
        })
    }

    fn exec_stream(&self, command: Vec<String>, options: ExecOptions) -> Result<ExecStream> {
        let mut args = self.exec_args(&command, &options);
        // A terminal carries its own framing; `--stream` is for the plain case.
        if !options.tty {
            args.insert(2, "--stream".into());
        }
        let mut command = self.cli.command();
        command
            .args(&args)
            // Give the child no stdin unless asked. Inheriting the caller's
            // makes the CLI treat the exec as interactive and attach a
            // terminal to the guest, which is not what a streaming API asked for.
            .stdin(if options.stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .env_remove("SMOLVM_BOOT_BINARY")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = retry_text_busy(|| command.spawn())
            .map_err(|e| Error::new(ErrorKind::Other, format!("start exec: {e}")))?;
        let stdin = child.stdin.take();

        let (tx, rx) = mpsc::channel();
        let out = child.stdout.take().expect("piped stdout");
        let err = child.stderr.take().expect("piped stderr");
        let out_tx = tx.clone();
        let stdout = thread::spawn(move || forward_output(out, out_tx, ExecEvent::Stdout));
        let err_tx = tx.clone();
        let stderr = thread::spawn(move || forward_output(err, err_tx, ExecEvent::Stderr));
        // The child is shared with the kill handle, so it is reaped by polling
        // rather than a blocking wait that would hold the lock.
        let child = Arc::new(Mutex::new(child));
        let waited = Arc::clone(&child);
        thread::spawn(move || {
            // The CLI closes its output when it exits, so the readers finish
            // first and the poll below is normally answered at once.
            let out_result = stdout.join();
            let err_result = stderr.join();
            let status = loop {
                match lock(&waited).try_wait() {
                    Ok(Some(status)) => break Some(status),
                    Ok(None) => {}
                    Err(_) => break None,
                }
                thread::sleep(Duration::from_millis(10));
            };
            if out_result.is_err() || err_result.is_err() {
                let _ = tx.send(ExecEvent::Error("exec output reader failed".into()));
            }
            let code = status.and_then(|s| s.code()).unwrap_or(-1);
            let _ = tx.send(ExecEvent::Exit(code));
        });
        // Killing the CLI closes its connection to the guest agent, and the
        // agent kills the command's whole process tree when its client goes.
        let kill = KillHandle::new(move || {
            let mut child = lock(&child);
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
            }
        });
        let stream = ExecStream::new(rx, kill);
        Ok(match stdin {
            Some(stdin) => stream.with_stdin(Box::new(stdin)),
            None => stream,
        })
    }

    fn export_pack(&self, output: &Path, options: &PackOptions) -> Result<PathBuf> {
        // The CLI names the executable stub and writes the `.smolmachine`
        // sidecar beside it. Accept either spelling; return the file that exists.
        let output = output.to_string_lossy().into_owned();
        let stub = output
            .strip_suffix(".smolmachine")
            .map(str::to_owned)
            .unwrap_or_else(|| output.clone());
        let mut args = vec![
            "pack",
            "create",
            "--from-vm",
            self.name.as_str(),
            "-o",
            &stub,
        ];
        if options.include_workspace {
            args.push("--include-workspace");
        }
        if options.single_file {
            args.push("--single-file");
        }
        self.run(&args)?;
        Ok(PathBuf::from(if options.single_file {
            stub
        } else {
            format!("{stub}.smolmachine")
        }))
    }

    /// Run a command in a *fresh ephemeral* machine from `image`.
    ///
    /// The CLI's `run` always makes its own throwaway machine, so unlike the
    /// cloud target this does not execute inside this machine — it is the
    /// equivalent of `docker run`, not `docker exec`.
    fn run(&self, image: &str, command: Vec<String>, options: ExecOptions) -> Result<ExecResult> {
        let mut args: Vec<String> = vec![
            "machine".into(),
            "run".into(),
            "--image".into(),
            image.into(),
        ];
        for (key, value) in &options.env {
            args.push("--env".into());
            args.push(format!("{key}={value}"));
        }
        if let Some(workdir) = &options.workdir {
            args.push("--workdir".into());
            args.push(workdir.clone());
        }
        push_timeout_and_user(&mut args, &options);
        args.push("--".into());
        args.extend(command);
        let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
        let (exit_code, stdout, stderr) = self.cli(&borrowed)?;
        Ok(ExecResult {
            exit_code,
            stdout,
            stderr,
            pid: None,
        })
    }

    fn read_file(&self, path: &str) -> Result<Vec<u8>> {
        // `machine cp` writes to a host path, so stage through a temp file.
        let transfer = transfer_dir()?;
        let staged = transfer.path().join("payload");
        self.run(&[
            "machine",
            "cp",
            &format!("{}:{path}", self.name),
            &staged.to_string_lossy(),
        ])?;
        let data = std::fs::read(&staged)
            .map_err(|e| Error::new(ErrorKind::Storage, format!("read {path}: {e}")))?;
        Ok(data)
    }

    fn write_file(&self, path: &str, data: Vec<u8>, mode: Option<u32>) -> Result<()> {
        let transfer = transfer_dir()?;
        let staged = transfer.path().join("payload");
        std::fs::write(&staged, data)
            .map_err(|e| Error::new(ErrorKind::Storage, format!("stage {path}: {e}")))?;
        let staged_arg = staged.to_string_lossy().to_string();
        let target = format!("{}:{path}", self.name);
        let mode_arg = mode.map(|m| format!("{m:o}"));
        let mut args = vec!["machine", "cp", &staged_arg, &target];
        if let Some(mode) = &mode_arg {
            args.push("--mode");
            args.push(mode);
        }
        self.run(&args).map(|_| ())
    }

    fn copy_out(&self, guest_path: &str, host_path: &Path) -> Result<()> {
        self.run(&[
            "machine",
            "cp",
            &format!("{}:{guest_path}", self.name),
            &host_path.to_string_lossy(),
        ])
        .map(|_| ())
    }

    fn copy_in(&self, host_path: &Path, guest_path: &str) -> Result<()> {
        self.run(&[
            "machine",
            "cp",
            &host_path.to_string_lossy(),
            &format!("{}:{guest_path}", self.name),
        ])
        .map(|_| ())
    }

    fn data_dir(&self) -> Result<PathBuf> {
        let out = self.run(&["machine", "data-dir", "--name", &self.name])?;
        Ok(PathBuf::from(String::from_utf8_lossy(&out).trim()))
    }

    fn pull_image(&self, _image: &str) -> Result<ImageInfo> {
        Err(unsupported(
            "pull_image()",
            "the engine fetches an image as part of creating a machine from it, and exposes no \
             way to pull into an existing machine's store — create the machine with that image, \
             or use run(), which pulls into an ephemeral one",
        ))
    }

    fn list_images(&self) -> Result<Vec<ImageInfo>> {
        let out = self.run(&["machine", "images", "--name", &self.name, "--json"])?;
        let parsed: serde_json::Value = serde_json::from_slice(&out)
            .map_err(|e| Error::new(ErrorKind::Other, format!("read the image list: {e}")))?;
        let rows = parsed
            .as_array()
            .cloned()
            .or_else(|| parsed.get("images").and_then(|i| i.as_array()).cloned())
            .unwrap_or_default();
        Ok(rows
            .into_iter()
            .map(|row| {
                let text = |key: &str| {
                    row.get(key)
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string()
                };
                ImageInfo {
                    reference: text("reference"),
                    digest: text("digest"),
                    size: row.get("size").and_then(|s| s.as_u64()).unwrap_or(0),
                    architecture: text("architecture"),
                    os: text("os"),
                }
            })
            .collect())
    }

    fn sync(&self) -> Result<()> {
        self.run(&["machine", "sync", "--name", &self.name])
            .map(|_| ())
    }

    fn host_port(&self, guest_port: u16) -> Result<Option<u16>> {
        Ok(self
            .published_ports()?
            .iter()
            .find(|port| port.guest == guest_port)
            .map(|port| port.host))
    }

    fn guest_ports(&self) -> Result<Vec<u16>> {
        Ok(self
            .published_ports()?
            .iter()
            .map(|port| port.guest)
            .collect())
    }

    fn endpoint(&self, port: u16, path: &str) -> Result<PortEndpoint> {
        let host_port = self.host_port(port)?.ok_or_else(|| {
            Error::new(
                ErrorKind::NotFound,
                format!("guest port {port} is not published by {}", self.name),
            )
        })?;
        let suffix = path.trim_start_matches('/');
        let rel = if suffix.is_empty() {
            String::new()
        } else {
            format!("/{suffix}")
        };
        Ok(PortEndpoint {
            http_url: format!("http://127.0.0.1:{host_port}{rel}"),
            ws_url: format!("ws://127.0.0.1:{host_port}{rel}"),
            headers: Vec::new(),
        })
    }

    fn tunnel_target(&self, port: u16) -> Result<crate::tunnel::Target> {
        let host = self
            .host_port(port)?
            .filter(|p| *p != 0)
            .ok_or_else(|| Error::new(ErrorKind::NotFound, "guest port is not published"))?;
        Ok(crate::tunnel::Target::Local(([127, 0, 0, 1], host).into()))
    }

    fn url(&self) -> Result<Option<String>> {
        Ok(self
            .ports
            .first()
            .map(|port| format!("http://127.0.0.1:{}", port.host)))
    }

    fn checkpoint(&self, output: Option<&Path>, options: CheckpointOptions) -> Result<Checkpoint> {
        let output = output.ok_or_else(|| {
            Error::new(
                ErrorKind::Config,
                "a local checkpoint writes to disk, so it needs an output path",
            )
        })?;
        let output_arg = output.to_string_lossy().to_string();
        let store_arg = options.store_dir.map(|d| d.to_string_lossy().to_string());
        let mut args = vec![
            "machine",
            "checkpoint",
            "--name",
            &self.name,
            "-o",
            &output_arg,
        ];
        if let Some(store) = &store_arg {
            args.push("--store");
            args.push(store);
        }
        let started = Instant::now();
        let out = self.run(&args)?;
        let summary = String::from_utf8_lossy(&out);
        // The CLI reports what the capture cost in prose. Reporting zeros
        // instead would look like a measurement rather than a missing one.
        let (size_bytes, source_pause) = parse_capture_summary(&summary);
        Ok(Checkpoint::Local(CheckpointResult {
            size_bytes: size_bytes
                .unwrap_or_else(|| std::fs::metadata(output).map(|m| m.len()).unwrap_or(0)),
            reused_bytes: parse_reused(&summary).unwrap_or(0),
            source_pause: source_pause.unwrap_or(Duration::ZERO),
            elapsed: started.elapsed(),
        }))
    }

    fn update_network(&self, policy: &crate::config::NetworkPolicy) -> Result<()> {
        let args = update_network_args(&self.name, policy)?;
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.run(&args).map(|_| ())
    }

    fn network(&self) -> Result<crate::config::NetworkPolicy> {
        Ok(network_policy_of(&self.record()?))
    }

    fn set_credentials(&self, credentials: &[crate::config::Credential]) -> Result<()> {
        if let Some(c) = credentials.iter().find(|c| !c.methods.is_empty()) {
            return Err(Error::new(
                ErrorKind::NotSupported,
                format!(
                    "credential \"{}\": methods are set when the machine is created",
                    c.name
                ),
            ));
        }
        let bound = self.bindings()?;
        self.supply(
            credentials
                .iter()
                .filter_map(|c| Some((c.env_var.as_str(), c.value.as_deref()?))),
        );
        let normalized = |hosts: &[String]| -> Vec<String> {
            let mut hosts: Vec<String> = hosts
                .iter()
                .map(|h| h.trim().to_ascii_lowercase())
                .collect();
            hosts.sort();
            hosts
        };
        let unchanged = |c: &crate::config::Credential| {
            bound.iter().any(|(name, var, hosts)| {
                name == &c.name && var == &c.env_var && normalized(hosts) == normalized(&c.hosts)
            })
        };
        // The engine reads an added binding's value from its environment, so
        // only new or changed bindings are added; one that stays as it is
        // takes a new value by refresh.
        let mut add: Vec<String> = ["machine", "credentials", "add", "--name", &self.name]
            .into_iter()
            .map(str::to_string)
            .collect();
        let mut refresh: Vec<String> = Vec::new();
        for c in credentials {
            if !unchanged(c) {
                add.push("--credential".into());
                add.push(format!("{}={}@{}", c.name, c.env_var, c.hosts.join(",")));
            } else if c.value.is_some() {
                refresh.push(c.name.clone());
            }
        }
        if add.len() > 5 {
            let args: Vec<&str> = add.iter().map(String::as_str).collect();
            self.run(&args)?;
        }
        self.refresh_credentials(&refresh)?;
        let removed: Vec<&str> = bound
            .iter()
            .map(|(name, _, _)| name.as_str())
            .filter(|name| !credentials.iter().any(|c| c.name == *name))
            .collect();
        if !removed.is_empty() {
            let mut args = vec!["machine", "credentials", "remove", "--name", &self.name];
            args.extend(removed);
            self.run(&args)?;
        }
        Ok(())
    }

    fn update_credential_values(
        &self,
        values: &std::collections::BTreeMap<String, String>,
    ) -> Result<()> {
        let bound = self.bindings()?;
        let mut supplied = Vec::new();
        for (name, value) in values {
            let (_, var, _) = bound.iter().find(|(n, _, _)| n == name).ok_or_else(|| {
                Error::new(
                    ErrorKind::Config,
                    format!("machine '{}' has no credential binding '{name}'", self.name),
                )
            })?;
            supplied.push((var.as_str(), value.as_str()));
        }
        self.supply(supplied);
        let names: Vec<String> = values.keys().cloned().collect();
        self.refresh_credentials(&names)
    }

    fn resize(&self, resize: &Resize) -> Result<MachineResources> {
        // The engine checks every target first, then applies RAM, CPUs and
        // disks in that order.
        let mut flags: Vec<String> = Vec::new();
        for (flag, value) in [
            ("--cpus", resize.cpus.map(u64::from)),
            ("--mem", resize.memory_mib.map(u64::from)),
            ("--storage", resize.storage_gib),
            ("--overlay", resize.overlay_gib),
        ] {
            if let Some(value) = value {
                flags.extend([flag.to_string(), value.to_string()]);
            }
        }
        if flags.is_empty() {
            return Err(Error::new(
                ErrorKind::Config,
                "resize needs at least one of cpus, memory_mib, storage_gib or overlay_gib",
            ));
        }
        let mut args = vec!["machine", "resize", "--name", &self.name];
        args.extend(flags.iter().map(String::as_str));
        self.run(&args)?;
        let record = self.record()?;
        let number = |key: &str| record.get(key).and_then(serde_json::Value::as_u64);
        Ok(MachineResources {
            cpus: number("cpus")
                .and_then(|n| u8::try_from(n).ok())
                .unwrap_or_default(),
            memory_mib: number("memory_mib")
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or_default(),
            storage_gib: number("storage_gb"),
            overlay_gib: number("overlay_gb"),
        })
    }

    fn checkpoints(&self) -> Result<Vec<Checkpoint>> {
        Err(unsupported(
            "checkpoints()",
            "a local capture is a file you chose the path for, so the engine keeps no list; \
             this is a cloud target operation",
        ))
    }

    fn branch(&self, name: &str, options: &BranchOptions) -> Result<Box<dyn Transport>> {
        let mut args: Vec<String> = vec![
            "machine".into(),
            "branch".into(),
            "--from".into(),
            self.name.clone(),
            "--name".into(),
            name.into(),
        ];
        for port in &options.ports {
            args.push("-p".into());
            args.push(format!("{}:{}", port.host, port.guest));
        }
        if options.freeze_source {
            args.push("--freeze-source".into());
        }
        for (key, value) in &options.labels {
            args.push("--label".into());
            args.push(format!("{key}={value}"));
        }
        let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
        self.run(&borrowed)?;
        Ok(Box::new(LocalTransport {
            name: name.into(),
            cli: self.cli.clone(),
            credential_env: std::sync::Mutex::new(
                self.credential_env
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
            ),
            ports: options.ports.clone(),
            interceptor: std::sync::Mutex::new(None),
        }))
    }

    fn branch_batch(
        &self,
        names: &[String],
        options: &BranchOptions,
    ) -> Result<Vec<Box<dyn Transport>>> {
        let _ = if options.parallel == 0 {
            DEFAULT_BRANCH_PARALLEL
        } else {
            options.parallel
        };
        // The CLI branches one child per call; a batch is those calls in order.
        let mut made: Vec<Box<dyn Transport>> = Vec::with_capacity(names.len());
        for name in names {
            match self.branch(name, options) {
                Ok(child) => made.push(child),
                Err(error) => {
                    // Transactional, like the engine's own batch: keep none.
                    for child in &made {
                        let _ = child.delete();
                    }
                    return Err(error);
                }
            }
        }
        Ok(made)
    }

    fn usage(&self) -> Result<UsageReport> {
        Err(unsupported(
            "usage()",
            "nothing meters a machine running on your own hardware; this is a cloud target \
             operation",
        ))
    }

    fn delete_with_usage(&self) -> Result<UsageReport> {
        Err(unsupported(
            "delete_with_usage()",
            "nothing meters a machine running on your own hardware; this is a cloud target \
             operation",
        ))
    }

    fn share(&self) -> Result<ShareLink> {
        Err(unsupported(
            "share()",
            "a local machine has no public ingress to share; this is a cloud target operation",
        ))
    }

    fn unshare(&self) -> Result<()> {
        Err(unsupported(
            "unshare()",
            "a local machine has no public ingress to share; this is a cloud target operation",
        ))
    }

    fn publish_cache_disk(&self) -> Result<smol_cloud::types::PublishedCacheDisk> {
        Err(unsupported(
            "publish_cache_disk()",
            "a local machine has no cache disk; this is a cloud target operation",
        ))
    }
}

/// Create a machine on this host and return a handle to it.
pub(crate) fn create(
    cli: &Engine,
    args: Vec<String>,
    name: &str,
    ports: Vec<Port>,
    credential_env: CredentialEnv,
) -> Result<LocalTransport> {
    let mut command = cli.command();
    command
        .args(&args)
        .stdin(Stdio::null())
        .env_remove("SMOLVM_BOOT_BINARY");
    credential_env.apply(&mut command);
    let output = retry_text_busy(|| command.output())
        .map_err(|e| Error::new(ErrorKind::Other, format!("run {}: {e}", cli.display())))?;
    if !output.status.success() {
        let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
        return Err(cli_error(&borrowed, &output.stderr, &output.stdout));
    }
    Ok(LocalTransport {
        cli: cli.clone(),
        name: name.into(),
        ports,
        interceptor: std::sync::Mutex::new(None),
        credential_env: std::sync::Mutex::new(credential_env),
    })
}

/// Unused on this transport, kept so the cloud checkpoint type stays shared.
#[allow(dead_code)]
fn _cloud_checkpoint_is_shared(_: CloudCheckpoint) {}

/// Read `(583 MiB written, 5.931s total, 0.521s source pause)` off the CLI's
/// own summary line.
fn parse_capture_summary(text: &str) -> (Option<u64>, Option<Duration>) {
    let size = text
        .split_once(" MiB written")
        .and_then(|(head, _)| head.rsplit(['(', ' ']).next().map(str::to_string))
        .and_then(|n| n.parse::<f64>().ok())
        .map(|mib| (mib * 1024.0 * 1024.0) as u64);
    let pause = text
        .split_once("s source pause")
        .and_then(|(head, _)| head.rsplit([',', ' ']).next().map(str::to_string))
        .and_then(|n| n.parse::<f64>().ok())
        .map(Duration::from_secs_f64);
    (size, pause)
}

/// Read `Reused 1702 MiB from existing checkpoint objects`.
fn parse_reused(text: &str) -> Option<u64> {
    let after = text.split_once("Reused ")?.1;
    let mib: f64 = after.split_whitespace().next()?.parse().ok()?;
    Some((mib * 1024.0 * 1024.0) as u64)
}

#[cfg(test)]
mod capture_summary_tests {
    use super::*;

    #[test]
    fn the_cli_summary_is_read_back_as_numbers() {
        let text = "Checkpointed 'x' to /p (583 MiB written, 5.931s total, 0.521s source pause)\n\
                    Reused 1702 MiB from existing checkpoint objects\n";
        let (size, pause) = parse_capture_summary(text);
        assert_eq!(size, Some(583 * 1024 * 1024));
        assert_eq!(pause, Some(Duration::from_secs_f64(0.521)));
        assert_eq!(parse_reused(text), Some(1702 * 1024 * 1024));
    }

    #[test]
    fn a_summary_without_figures_reports_nothing_rather_than_zero() {
        let (size, pause) = parse_capture_summary("Checkpointed 'x' to /p\n");
        assert!(size.is_none() && pause.is_none());
        assert!(parse_reused("nothing here").is_none());
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[test]
    fn a_busy_binary_is_retried_and_other_errors_are_not() {
        let mut calls = 0;
        let result = retry_text_busy(|| {
            calls += 1;
            if calls < 3 {
                Err(std::io::Error::from_raw_os_error(TEXT_FILE_BUSY))
            } else {
                Ok(calls)
            }
        });
        assert_eq!(result.unwrap(), 3);

        let mut calls = 0;
        let result: std::io::Result<()> = retry_text_busy(|| {
            calls += 1;
            Err(std::io::ErrorKind::NotFound.into())
        });
        assert!(result.is_err());
        assert_eq!(calls, 1, "only a busy binary is retried");

        let mut calls = 0;
        let result: std::io::Result<()> = retry_text_busy(|| {
            calls += 1;
            Err(std::io::Error::from_raw_os_error(TEXT_FILE_BUSY))
        });
        assert!(result.is_err());
        assert_eq!(calls, 9, "a binary that stays busy gives up");
    }
}

#[cfg(test)]
mod engine_selection_tests {
    use super::*;

    #[test]
    fn an_older_install_is_skipped_for_a_matching_one() {
        let candidates = vec![PathBuf::from("/old/smolvm"), PathBuf::from("/new/smolvm")];
        let version = |p: &Path| {
            Some(
                if p.starts_with("/old") {
                    "1.16.1"
                } else {
                    "1.18.0"
                }
                .to_string(),
            )
        };
        let (found, skipped) = first_compatible(candidates, "1.18.0", version);
        assert_eq!(found, Some(PathBuf::from("/new/smolvm")));
        assert_eq!(
            skipped,
            vec![(PathBuf::from("/old/smolvm"), Some("1.16.1".to_string()))]
        );
    }

    #[test]
    fn no_compatible_install_falls_through_to_the_download() {
        let candidates = vec![PathBuf::from("/a/smolvm"), PathBuf::from("/b/smolvm")];
        let (found, skipped) = first_compatible(candidates, "1.18.0", |p: &Path| {
            p.starts_with("/a").then(|| "1.17.0".to_string())
        });
        assert!(found.is_none());
        assert_eq!(skipped.len(), 2);
        assert_eq!(
            skipped[1].1, None,
            "an unreadable version is reported as unknown"
        );
    }

    #[test]
    fn the_version_is_read_from_the_cli_banner() {
        assert_eq!(
            parse_version_line("smolvm 1.18.0\n").as_deref(),
            Some("1.18.0")
        );
        assert_eq!(
            parse_version_line("smolvm v1.18.0 (abc)\n").as_deref(),
            Some("v1.18.0")
        );
        assert_eq!(parse_version_line(""), None);
        assert_eq!(parse_version_line("smolvm dev\n"), None);
    }

    #[test]
    fn a_smol_cli_is_preferred_then_a_smolvm_then_the_download() {
        let smol = vec![PathBuf::from("/old/smol"), PathBuf::from("/new/smol")];
        let smolvm = vec![PathBuf::from("/new/smolvm")];
        let new_only = |p: &Path| p.starts_with("/new").then(|| "1.18.0".to_string());
        let too_old = |_: &Path| Some("1.16.1".to_string());

        let (choice, skipped) =
            choose_engine(smol.clone(), smolvm.clone(), "1.18.0", new_only, new_only);
        assert_eq!(choice, EngineChoice::Smol(PathBuf::from("/new/smol")));
        assert_eq!(skipped, vec![(PathBuf::from("/old/smol"), None)]);

        // No smol of this version (one too old to answer, one reporting an
        // older engine): the installed smolvm serves.
        let (choice, skipped) = choose_engine(
            smol.clone(),
            smolvm.clone(),
            "1.18.0",
            |p: &Path| p.starts_with("/new").then(|| "1.17.0".to_string()),
            new_only,
        );
        assert_eq!(choice, EngineChoice::Smolvm(PathBuf::from("/new/smolvm")));
        assert_eq!(
            skipped,
            vec![
                (PathBuf::from("/old/smol"), None),
                (PathBuf::from("/new/smol"), Some("1.17.0".to_string())),
            ]
        );

        // Nothing matches: fetch, and every candidate is reported.
        let (choice, skipped) = choose_engine(smol, smolvm, "1.18.0", too_old, too_old);
        assert_eq!(choice, EngineChoice::Fetch);
        assert_eq!(skipped.len(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn a_smol_cli_is_asked_for_its_engine_and_wrapped_as_a_smolvm() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        // A smol with the passthrough answers `_engine --version` with the
        // engine's version; one without rejects the subcommand.
        let smol = fake(
            "it's smol",
            "[ \"$1\" = _engine ] || exit 2\n[ \"$2\" = --version ] && { echo 'smol-engine 1.18.0'; exit 0; }\necho \"$@\"",
        );
        let older = fake("older", "echo 'smol 1.18.0 (engine smolvm 1.18.0)'; exit 2");
        assert_eq!(smol_engine_version_of(&smol).as_deref(), Some("1.18.0"));
        assert_eq!(smol_engine_version_of(&older), None);

        let cache = dir.path().join("cache");
        let shim = engine_shim_in(&cache, &smol).unwrap();
        assert_eq!(shim.file_name().unwrap(), "smolvm");
        assert!(shim.starts_with(cache.join("smol-engine")));
        // Use the transport's bounded ETXTBSY handling for a freshly installed executable.
        let out = retry_text_busy(|| {
            Command::new(&shim)
                .args(["machine", "ls", "--json"])
                .output()
        })
        .unwrap();
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "_engine machine ls --json",
            "the shim hands the engine's arguments through the passthrough"
        );
        // Asking again keeps the same script; another smol gets its own.
        assert_eq!(engine_shim_in(&cache, &smol).unwrap(), shim);
        assert_ne!(engine_shim_in(&cache, &older).unwrap(), shim);
        assert_eq!(
            std::fs::read_dir(shim.parent().unwrap()).unwrap().count(),
            1,
            "no staging file is left behind"
        );
    }

    #[cfg(unix)]
    #[test]
    fn installed_binaries_are_asked_for_their_version() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let old = fake("old", "echo smolvm 1.16.1");
        let broken = fake("broken", "exit 3");
        let current = fake("current", "echo smolvm 1.18.0");
        let (found, skipped) = first_compatible(
            vec![old.clone(), broken.clone(), current.clone()],
            "1.18.0",
            engine_version_of,
        );
        assert_eq!(found, Some(current));
        assert_eq!(
            skipped,
            vec![(old, Some("1.16.1".to_string())), (broken, None)]
        );
    }
}

#[cfg(all(test, unix))]
mod io_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn bundled_engine_preserves_literal_arguments_without_a_shell() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("smol 'with spaces'");
        std::fs::write(&path, "#!/bin/sh\nprintf '%s\\0' \"$@\"\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let engine = Engine {
            path,
            bundled: true,
        };
        let output = retry_text_busy(|| {
            engine
                .command()
                .args(["machine", "exec", "--", "$(not-a-command)"])
                .output()
        })
        .unwrap();
        assert!(output.status.success());
        assert_eq!(
            output.stdout,
            b"_engine\0machine\0exec\0--\0$(not-a-command)\0"
        );
    }

    #[test]
    fn attached_machines_read_tcp_mappings_and_report_malformed_ports() {
        let root = tempfile::tempdir().unwrap();
        let transport = cli(
            root.path(),
            r#"echo '[{"name":"test","port_mappings":[{"host":32080,"guest":80,"protocol":"tcp"},{"host":32053,"guest":53,"protocol":"udp"}]}]'"#,
        );
        assert_eq!(transport.host_port(80).unwrap(), Some(32080));
        assert_eq!(transport.host_port(53).unwrap(), None);
        assert_eq!(transport.guest_ports().unwrap(), vec![80]);
        let transport = cli(
            root.path(),
            r#"echo '[{"name":"test","port_mappings":[{"host":65536,"guest":80,"protocol":"tcp"}]}]'"#,
        );
        assert!(transport.host_port(80).is_err());
    }

    fn cli(root: &Path, script: &str) -> LocalTransport {
        let path = root.join("cli");
        std::fs::write(&path, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        LocalTransport {
            name: "test".into(),
            cli: Engine {
                path,
                bundled: false,
            },
            credential_env: Default::default(),
            ports: vec![],
            interceptor: std::sync::Mutex::new(None),
        }
    }

    #[test]
    fn ssh_connection_uses_the_selected_bundled_engine_without_starting_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut transport = cli(
            dir.path(),
            r#"[ "$#" = 5 ]
[ "$1" = _engine ]
[ "$2" = machine ]
[ "$3" = ssh-config ]
[ "$4" = --name ]
[ "$5" = 'test environment' ]
printf '%s\n' '{"host":"test-1234.smol","config":"/private/path with spaces/config"}'"#,
        );
        transport.cli.bundled = true;
        transport.name = "test environment".into();
        let machine = crate::Machine::from_transport(Box::new(transport));
        let connection = machine.ssh_connection().unwrap();
        assert_eq!(connection.host, "test-1234.smol");
        assert_eq!(
            connection.config,
            PathBuf::from("/private/path with spaces/config")
        );
    }

    #[test]
    fn ssh_connection_preserves_engine_errors_and_rejects_incomplete_output() {
        let dir = tempfile::tempdir().unwrap();
        let transport = cli(dir.path(), "echo 'VM not found: test' >&2; exit 1");
        assert!(transport
            .ssh_connection()
            .unwrap_err()
            .to_string()
            .contains("VM not found"));
        let transport = cli(dir.path(), r#"echo '{"host":"test.smol"}'"#);
        assert!(transport
            .ssh_connection()
            .unwrap_err()
            .to_string()
            .contains("configuration"));
    }

    #[test]
    fn stdin_text_is_written_to_the_command_and_closed() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args");
        let transport = cli(dir.path(), &format!("echo \"$*\" > {}\ncat", log.display()));
        let result = transport
            .exec(
                vec!["cat".into()],
                ExecOptions::new().stdin_text("piped text\n"),
            )
            .unwrap();
        assert_eq!(result.exit_code, 0, "{}", result.stderr_utf8());
        assert_eq!(result.stdout_utf8(), "piped text\n");
        let args = std::fs::read_to_string(&log).unwrap();
        assert!(args.contains("--interactive"), "{args}");
    }

    #[test]
    fn a_background_exec_detaches_and_returns_the_pid() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args");
        let transport = cli(
            dir.path(),
            &format!("echo \"$*\" > {}\necho 4242", log.display()),
        );
        let result = transport
            .exec(
                vec!["sleep".into(), "9".into()],
                ExecOptions::new().background(true),
            )
            .unwrap();
        assert_eq!(result.pid, Some(4242));
        assert_eq!(result.stdout_utf8(), "pid=4242\n");
        let args = std::fs::read_to_string(&log).unwrap();
        assert!(
            args.starts_with("machine exec --detach --name test"),
            "{args}"
        );
        let refused = transport.exec(
            vec!["true".into()],
            ExecOptions::new()
                .background(true)
                .timeout(std::time::Duration::from_secs(1)),
        );
        assert_eq!(refused.unwrap_err().kind(), crate::ErrorKind::Config);
    }

    #[test]
    fn a_tty_or_stdin_exec_adds_the_cli_flags_and_opens_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args");
        let transport = cli(dir.path(), &format!("echo \"$*\" > {}\ncat", log.display()));
        use std::io::Write as _;
        let options = ExecOptions::new().tty(true).stdin(true);
        let mut stream = transport.exec_stream(vec!["sh".into()], options).unwrap();
        let mut stdin = stream.stdin().expect("stdin requested");
        stdin.write_all(b"typed\n").unwrap();
        drop(stdin);
        let result = stream.collect_result();
        assert_eq!(result.exit_code, 0, "{}", result.stderr_utf8());
        assert_eq!(result.stdout_utf8(), "typed\n");
        let args = std::fs::read_to_string(&log).unwrap();
        assert!(args.contains("--tty"), "{args}");
        assert!(args.contains("--interactive"), "{args}");
        assert!(
            !args.contains("--stream"),
            "a tty carries its own framing: {args}"
        );

        let mut plain = transport
            .exec_stream(vec!["sh".into()], ExecOptions::new())
            .unwrap();
        assert!(plain.stdin().is_none());
        // With no stdin the script's `cat` ends at once; wait so the log is written.
        assert_eq!(plain.collect_result().exit_code, 0);
        let args = std::fs::read_to_string(&log).unwrap();
        assert!(args.contains("--stream"), "{args}");
        assert!(
            !args.contains("--tty") && !args.contains("--interactive"),
            "{args}"
        );
    }

    #[test]
    fn branch_labels_are_passed_to_the_cli() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args");
        let transport = cli(dir.path(), &format!("echo \"$*\" > {}", log.display()));
        transport
            .branch("child", &BranchOptions::new().label("owner", "child"))
            .unwrap();
        let args = std::fs::read_to_string(&log).unwrap();
        assert!(
            args.contains("--from test --name child --label owner=child"),
            "{args}"
        );
    }

    #[test]
    fn credential_bindings_change_through_add_refresh_and_remove() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args");
        let transport = cli(
            dir.path(),
            &format!(
                r#"if [ "$*" = "machine ls --json" ]; then
  echo '[{{"name":"test","state":"running","credentials":[{{"name":"gh","env_var":"GH_TOKEN","hosts":["api.github.com"]}},{{"name":"old","env_var":"OLD","hosts":["old.example"]}}]}}]'
  exit 0
fi
echo "$* PM=${{PM_AUTH:-}} GH=${{GH_TOKEN:-}}" >> {}"#,
                log.display()
            ),
        );
        transport
            .set_credentials(&[
                crate::config::Credential::new("gh", "GH_TOKEN", ["API.github.com"]).value("gh2"),
                crate::config::Credential::new("pm", "PM_AUTH", ["postman-echo.com"]).value("pm1"),
            ])
            .unwrap();
        let calls = std::fs::read_to_string(&log).unwrap();
        let calls: Vec<&str> = calls.lines().collect();
        assert_eq!(
            calls,
            [
                "machine credentials add --name test --credential pm=PM_AUTH@postman-echo.com PM=pm1 GH=gh2",
                "machine credentials refresh --name test gh PM=pm1 GH=gh2",
                "machine credentials remove --name test old PM=pm1 GH=gh2",
            ],
            "only the new binding is added, the kept one refreshed, the dropped one removed"
        );
        let refused = transport
            .update_credential_values(&std::collections::BTreeMap::from([(
                "stripe".to_string(),
                "sk".to_string(),
            )]))
            .unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("no credential binding 'stripe'"),
            "{refused}"
        );
    }

    #[test]
    fn an_engine_that_does_not_list_bindings_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let transport = cli(dir.path(), r#"echo '[{"name":"test","state":"stopped"}]'"#);
        let err = transport.set_credentials(&[]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotSupported, "{err}");
    }

    #[test]
    fn branches_keep_the_selected_engine_and_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args");
        let mut transport = cli(
            dir.path(),
            &format!(
                "test \"$SMOL_SDK_TEST_CREDENTIAL\" = fixture\necho \"$*\" >> {}",
                log.display()
            ),
        );
        transport.credential_env = std::sync::Mutex::new(CredentialEnv::new(vec![(
            "SMOL_SDK_TEST_CREDENTIAL".into(),
            "fixture".into(),
        )]));
        transport.ports = vec![Port::same(9000)];
        let child = transport
            .branch("child", &BranchOptions::new().port(Port::new(18080, 8080)))
            .unwrap();
        assert_eq!(child.host_port(8080).unwrap(), Some(18080));
        assert_eq!(child.host_port(9000).unwrap(), None);
        let result = child.exec(vec!["true".into()], ExecOptions::new()).unwrap();
        assert_eq!(result.exit_code, 0, "{}", result.stderr_utf8());
        let args = std::fs::read_to_string(&log).unwrap();
        assert!(args.contains("machine branch --from test --name child -p 18080:8080"));
        assert!(args.contains("machine exec --name child -- true"), "{args}");
    }

    #[test]
    fn export_pack_runs_pack_create_from_the_machine() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args");
        let transport = cli(dir.path(), &format!("echo \"$*\" > {}", log.display()));
        let sidecar = dir.path().join("m.smolmachine");
        let stub = dir.path().join("m");
        let written = transport
            .export_pack(&sidecar, &PackOptions::new().include_workspace(true))
            .unwrap();
        assert_eq!(written, sidecar);
        let args = std::fs::read_to_string(&log).unwrap();
        assert!(
            args.starts_with(&format!(
                "pack create --from-vm test -o {} --include-workspace",
                stub.display()
            )),
            "{args}"
        );
        let single = transport
            .export_pack(&stub, &PackOptions::new().single_file(true))
            .unwrap();
        assert_eq!(single, stub);
        let args = std::fs::read_to_string(&log).unwrap();
        assert!(args.ends_with("--single-file\n"), "{args}");
    }

    /// A paused machine that needs an interceptor is resumed with the
    /// handle's binding: the address as a flag, the token in the environment.
    #[test]
    fn resume_gives_the_interceptor_binding_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut transport = cli(dir.path(), "test \"$2\" = resume\ntest \"$5\" = --egress-interceptor\ntest \"$6\" = 127.0.0.1:9000\ntest \"$SMOLVM_INTERCEPTOR_TOKEN\" = abc");
        transport
            .set_interceptor(EgressInterceptor::new(
                "127.0.0.1:9000".parse().unwrap(),
                "abc",
            ))
            .unwrap();
        transport.resume().unwrap();
        // With no binding the command is the plain one.
        let plain = cli(dir.path(), "test \"$2\" = resume\ntest \"$#\" = 4");
        plain.resume().unwrap();
    }

    #[test]
    fn interceptor_token_is_passed_in_environment_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut transport = cli(dir.path(), "test \"$5\" = --egress-interceptor\ntest \"$6\" = 127.0.0.1:9000\ntest \"$SMOLVM_INTERCEPTOR_TOKEN\" = abc");
        let binding = EgressInterceptor::new("127.0.0.1:9000".parse().unwrap(), "abc");
        transport.set_interceptor(binding.clone()).unwrap();
        transport.start().unwrap();
        assert!(!format!("{binding:?}").contains("abc"));
    }

    #[test]
    fn streaming_preserves_bytes_before_exit_and_delivers_partial_lines() {
        let dir = tempfile::tempdir().unwrap();
        let transport = cli(dir.path(), "test \"$3\" = --stream\nprintf 'first\\000'\nsleep 1\nprintf '\\nlast\\n'\nprintf 'error\\n' >&2\nexit 7");
        let mut stream = transport
            .exec_stream(vec!["true".into()], ExecOptions::new())
            .unwrap();
        assert_eq!(stream.next(), Some(ExecEvent::Stdout(b"first\0".to_vec())));
        // Delivered before the script's one-second sleep, not buffered until it
        // exits. Measured from the first chunk, so a slow spawn under a loaded
        // test run cannot fail it.
        let first = Instant::now();
        let events: Vec<_> = stream.collect();
        assert!(first.elapsed() >= Duration::from_millis(800));
        assert_eq!(events.last(), Some(&ExecEvent::Exit(7)));
        let mut out = Vec::new();
        let mut err = Vec::new();
        for event in events {
            match event {
                ExecEvent::Stdout(b) => out.extend(b),
                ExecEvent::Stderr(b) => err.extend(b),
                ExecEvent::Exit(_) => (),
                ExecEvent::Error(e) => panic!("{e}"),
            }
        }
        assert_eq!(out, b"\nlast\n");
        assert_eq!(err, b"error\n");
    }

    #[test]
    fn update_network_sets_the_policy_exactly() {
        use crate::config::NetworkPolicy;
        assert_eq!(
            update_network_args("m", &NetworkPolicy::Blocked).unwrap(),
            ["machine", "update", "--name", "m", "--no-net"]
        );
        assert_eq!(
            update_network_args("m", &NetworkPolicy::Open).unwrap(),
            [
                "machine",
                "update",
                "--name",
                "m",
                "--net",
                "--reset-allow-list"
            ]
        );
        assert_eq!(
            update_network_args(
                "m",
                &NetworkPolicy::AllowHosts(vec!["pypi.org".into(), " *.npmjs.org ".into()])
            )
            .unwrap(),
            [
                "machine",
                "update",
                "--name",
                "m",
                "--net",
                "--reset-allow-list",
                "--allow-host-pattern",
                "pypi.org",
                "--allow-host-pattern",
                "*.npmjs.org",
            ]
        );
        let empty = update_network_args("m", &NetworkPolicy::AllowHosts(vec![" ".into()]));
        assert_eq!(empty.unwrap_err().kind(), ErrorKind::Config);
    }

    #[test]
    fn network_policy_is_read_from_the_machine_row() {
        use crate::config::NetworkPolicy;
        let row = |json: &str| serde_json::from_str::<serde_json::Value>(json).unwrap();
        assert_eq!(
            network_policy_of(&row(
                r#"{"network": false, "allowed_hosts": ["a.example"]}"#
            )),
            NetworkPolicy::Blocked
        );
        assert_eq!(
            network_policy_of(&row(r#"{"network": true}"#)),
            NetworkPolicy::Open
        );
        assert_eq!(
            network_policy_of(&row(r#"{"network": true, "allowed_hosts": []}"#)),
            NetworkPolicy::Open
        );
        // Stored entries come back as patterns: `=exact`, `*.wildcard`, and the
        // bare apex-and-subdomains form as both.
        assert_eq!(
            network_policy_of(&row(
                r#"{"network": true, "allowed_hosts": ["=pypi.org", "*.npmjs.org", "example.com"]}"#
            )),
            NetworkPolicy::AllowHosts(vec![
                "pypi.org".into(),
                "*.npmjs.org".into(),
                "example.com".into(),
                "*.example.com".into(),
            ])
        );
    }

    #[test]
    fn update_network_runs_one_engine_call_and_network_reads_the_record() {
        use crate::config::NetworkPolicy;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("calls");
        let transport = cli(
            dir.path(),
            &format!(
                "echo \"$*\" >> {log}\n\
                 [ \"$2\" = ls ] && printf '%s' '[{{\"name\":\"test\",\"network\":true,\"allowed_hosts\":[\"=pypi.org\"]}}]'\n\
                 exit 0",
                log = log.display()
            ),
        );
        transport
            .update_network(&NetworkPolicy::AllowHosts(vec!["pypi.org".into()]))
            .unwrap();
        assert_eq!(
            transport.network().unwrap(),
            NetworkPolicy::AllowHosts(vec!["pypi.org".into()])
        );
        let calls = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            [
                "machine update --name test --net --reset-allow-list --allow-host-pattern pypi.org",
                "machine ls --json",
            ]
        );
    }

    #[test]
    fn state_reads_the_row_and_a_machine_missing_from_the_list_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let rows = dir.path().join("rows");
        let transport = cli(dir.path(), &format!("cat {}", rows.display()));
        std::fs::write(&rows, r#"[{"name":"test","state":"created"}]"#).unwrap();
        assert_eq!(transport.state(), MachineState::Stopped);
        std::fs::write(&rows, r#"[{"name":"other","state":"running"}]"#).unwrap();
        assert_eq!(transport.state(), MachineState::Deleted);
        std::fs::write(&rows, "not json").unwrap();
        assert_eq!(transport.state(), MachineState::Unknown);
    }

    #[test]
    fn connecting_refuses_a_stopped_machine_and_starts_it_only_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        let rows = dir.path().join("rows");
        let log = dir.path().join("calls");
        let transport = cli(
            dir.path(),
            &format!(
                "echo \"$*\" >> {log}\n[ \"$2\" = ls ] && cat {rows}\nexit 0",
                log = log.display(),
                rows = rows.display()
            ),
        );
        let calls = || std::fs::read_to_string(&log).unwrap_or_default();

        // A stopped machine: an error that names the state and the fix, and
        // nothing but the listing was run.
        std::fs::write(&rows, r#"[{"name":"test","state":"created"}]"#).unwrap();
        let error = transport.require_running(false).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidState);
        let message = error.to_string();
        assert!(message.contains("is stopped"), "{message}");
        assert!(
            message.contains("smol machine start --name test"),
            "{message}"
        );
        assert!(message.contains("start_if_stopped"), "{message}");
        assert_eq!(calls().lines().collect::<Vec<_>>(), ["machine ls --json"]);

        // Opted in: the machine is started.
        transport.require_running(true).unwrap();
        assert_eq!(calls().lines().last(), Some("machine start --name test"));

        // Paused: resume, not start, and only when asked.
        std::fs::write(&rows, r#"[{"name":"test","state":"paused"}]"#).unwrap();
        let error = transport.require_running(false).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidState);
        assert!(error.to_string().contains("is paused"), "{error}");
        transport.require_running(true).unwrap();
        assert_eq!(calls().lines().last(), Some("machine resume --name test"));

        // Running, started or starting: nothing to do.
        for state in ["running", "started", "starting"] {
            std::fs::write(&rows, format!(r#"[{{"name":"test","state":"{state}"}}]"#)).unwrap();
            let before = calls().lines().count();
            transport.require_running(false).unwrap();
            assert_eq!(
                calls().lines().count(),
                before + 1,
                "{state}: only the listing ran"
            );
        }

        // In transition, failed, or gone.
        std::fs::write(&rows, r#"[{"name":"test","state":"stopping"}]"#).unwrap();
        let error = transport.require_running(true).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidState);
        assert!(error.to_string().contains("wait"), "{error}");
        std::fs::write(&rows, r#"[{"name":"test","state":"error"}]"#).unwrap();
        assert_eq!(
            transport.require_running(true).unwrap_err().kind(),
            ErrorKind::InvalidState
        );
        std::fs::write(&rows, r#"[{"name":"other","state":"running"}]"#).unwrap();
        assert_eq!(
            transport.require_running(true).unwrap_err().kind(),
            ErrorKind::NotFound
        );
    }

    #[test]
    fn copy_out_hands_the_host_path_to_machine_cp() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args");
        let transport = cli(dir.path(), &format!("echo \"$*\" > {}", log.display()));
        let host = dir.path().join("rootfs.tar");
        transport.copy_out("/storage/rootfs.tar", &host).unwrap();
        let args = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            args.trim(),
            format!("machine cp test:/storage/rootfs.tar {}", host.display())
        );

        let failing = cli(dir.path(), "echo 'vm not found: test' >&2\nexit 1");
        let error = failing.copy_out("/x", &host).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn copy_in_hands_the_host_path_to_machine_cp() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args");
        let transport = cli(dir.path(), &format!("echo \"$*\" > {}", log.display()));
        let host = dir.path().join("project");
        std::fs::create_dir(&host).unwrap();
        transport.copy_in(&host, "/work").unwrap();
        let args = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            args.trim(),
            format!("machine cp {} test:/work", host.display()),
            "a directory goes to the engine as it is; the engine copies it recursively"
        );

        let failing = cli(dir.path(), "echo 'vm not found: test' >&2\nexit 1");
        let error = failing.copy_in(&host, "/work").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn data_dir_is_the_path_the_engine_prints() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args");
        let transport = cli(
            dir.path(),
            &format!("echo \"$*\" > {}\necho '/data/vms/ab12cd'", log.display()),
        );
        assert_eq!(
            transport.data_dir().unwrap(),
            PathBuf::from("/data/vms/ab12cd")
        );
        let args = std::fs::read_to_string(&log).unwrap();
        assert_eq!(args.trim(), "machine data-dir --name test");

        let missing = cli(dir.path(), "echo 'vm not found: test' >&2\nexit 1");
        assert_eq!(missing.data_dir().unwrap_err().kind(), ErrorKind::NotFound);
    }

    #[test]
    fn resize_sends_every_target_in_one_call_then_reads_the_record() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("calls");
        let transport = cli(
            dir.path(),
            &format!(
                "echo \"$*\" >> {log}\n\
                 [ \"$2\" = ls ] && printf '%s' '[{{\"name\":\"test\",\"cpus\":4,\"memory_mib\":2048,\"storage_gb\":40,\"overlay_gb\":null}}]'\n\
                 exit 0",
                log = log.display()
            ),
        );
        let resources = transport
            .resize(
                &Resize::new()
                    .cpus(4)
                    .memory_mib(2048)
                    .storage_gib(40)
                    .overlay_gib(12),
            )
            .unwrap();
        assert_eq!(
            resources,
            MachineResources {
                cpus: 4,
                memory_mib: 2048,
                storage_gib: Some(40),
                overlay_gib: None,
            }
        );
        let calls = std::fs::read_to_string(&log).unwrap();
        let calls: Vec<_> = calls
            .lines()
            .filter(|line| !line.starts_with("--version"))
            .collect();
        assert_eq!(
            calls,
            [
                "machine resize --name test --cpus 4 --mem 2048 --storage 40 --overlay 12",
                "machine ls --json",
            ]
        );

        let error = transport.resize(&Resize::new()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Config);
    }

    #[test]
    fn exec_and_run_pass_the_user_and_a_millisecond_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let transport = cli(dir.path(), "printf '%s\\n' \"$@\"");
        let options = ExecOptions::new()
            .timeout(Duration::from_millis(1500))
            .user("-nobody");
        let exec = transport.exec(vec!["id".into()], options.clone()).unwrap();
        let args: Vec<_> = exec.stdout_utf8().lines().map(str::to_owned).collect();
        let before_command = &args[..args.iter().position(|a| a == "--").unwrap()];
        assert!(
            before_command
                .windows(2)
                .any(|w| w == ["--timeout", "1500ms"]),
            "{args:?}"
        );
        // One argument, so a user starting with `-` cannot be read as a flag.
        assert!(
            before_command.contains(&"--user=-nobody".to_string()),
            "{args:?}"
        );

        let run = Transport::run(&transport, "alpine", vec!["id".into()], options).unwrap();
        let args: Vec<_> = run.stdout_utf8().lines().map(str::to_owned).collect();
        assert_eq!(&args[..2], ["machine", "run"]);
        assert!(
            args.windows(2).any(|w| w == ["--timeout", "1500ms"]),
            "{args:?}"
        );
        assert!(args.contains(&"--user=-nobody".to_string()), "{args:?}");

        // A sub-millisecond timeout rounds up rather than becoming zero.
        let tiny = transport
            .exec(
                vec!["id".into()],
                ExecOptions::new().timeout(Duration::from_micros(10)),
            )
            .unwrap();
        assert!(
            tiny.stdout_utf8().contains("\n1ms\n"),
            "{}",
            tiny.stdout_utf8()
        );
    }

    #[test]
    fn killing_a_stream_kills_the_command_and_ends_the_stream() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let transport = cli(
            dir.path(),
            &format!(
                "echo $$ > {}\nprintf started\nexec sleep 30",
                pidfile.display()
            ),
        );
        let mut stream = transport
            .exec_stream(vec!["sleep".into()], ExecOptions::new())
            .unwrap();
        assert_eq!(stream.next(), Some(ExecEvent::Stdout(b"started".to_vec())));
        let pid = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .to_string();
        let proc_dir = Path::new("/proc").join(&pid);

        // Kill from another thread while this one waits for the next event.
        let handle = stream.kill_handle();
        let killer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            handle.kill();
        });
        let start = Instant::now();
        assert_eq!(stream.next(), None, "a killed stream ends without an exit");
        assert!(start.elapsed() < Duration::from_secs(5));
        killer.join().unwrap();

        // The process is gone and reaped, not left as a zombie.
        let deadline = Instant::now() + Duration::from_secs(5);
        while proc_dir.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!proc_dir.exists(), "pid {pid} is still around");
        // Killing again, after the command is gone, is harmless.
        stream.kill();
    }

    #[test]
    fn an_unkilled_stream_still_reports_its_exit() {
        let dir = tempfile::tempdir().unwrap();
        let transport = cli(dir.path(), "exit 4");
        let stream = transport
            .exec_stream(vec!["true".into()], ExecOptions::new())
            .unwrap();
        assert_eq!(stream.collect_result().exit_code, 4);
    }

    #[test]
    fn transfers_use_private_independent_staging_and_clean_up_on_failure() {
        let a = transfer_dir().unwrap();
        let b = transfer_dir().unwrap();
        assert_ne!(a.path(), b.path());
        assert_eq!(
            std::fs::metadata(a.path()).unwrap().permissions().mode() & 0o077,
            0
        );
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("staged");
        let transport = cli(
            dir.path(),
            &format!("printf '%s' \"$3\" > '{}'\nexit 1", record.display()),
        );
        assert!(transport
            .write_file("/same", b"data".to_vec(), None)
            .is_err());
        let staged = PathBuf::from(std::fs::read_to_string(&record).unwrap());
        assert!(!staged.parent().unwrap().exists());
        let transport = cli(
            dir.path(),
            &format!("printf '%s' \"$4\" > '{}'\nexit 1", record.display()),
        );
        assert!(transport.read_file("/same").is_err());
        let staged = PathBuf::from(std::fs::read_to_string(record).unwrap());
        assert!(!staged.parent().unwrap().exists());
    }

    #[test]
    fn explicit_runtime_must_exist_and_be_a_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(explicit_cli(dir.path().join("missing")).is_err());
        assert!(explicit_cli(dir.path().into()).is_err());
        let file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        assert_eq!(explicit_cli(file.path().into()).unwrap(), file.path());
    }

    #[test]
    fn output_errors_are_not_overwritten_by_a_successful_exit() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("broken pipe"))
            }
        }
        let (tx, rx) = mpsc::channel();
        forward_output(Broken, tx.clone(), ExecEvent::Stdout);
        tx.send(ExecEvent::Exit(0)).unwrap();
        drop(tx);
        let result = ExecStream::new(rx, KillHandle::new(|| {})).collect_result();
        assert_eq!(result.exit_code, -1);
        assert!(result.stderr_utf8().contains("broken pipe"));
    }
}
