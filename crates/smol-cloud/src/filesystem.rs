//! Mighty Volumes shared by the CLI and desktop. Only short-lived
//! volume capabilities travel to the provider over an anonymous pipe.
use crate::{Error, ErrorKind, Result};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::Duration,
};

/// A volume registered to one account.
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FilesystemVolume {
    /// Stable name within the account.
    pub name: String,
    /// Stored object bytes across all versions.
    pub stored_bytes: u64,
    /// Several writers commit to it, each from its own branch.
    pub shared: bool,
}

fn failure(message: &str) -> Error {
    Error::new(ErrorKind::Other, message.to_string())
}
/// Validate before using a name as a URL segment or command argument.
pub fn validate(name: &str) -> Result<()> {
    if !name.starts_with('-')
        && (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        Ok(())
    } else {
        Err(failure(
            "Use 1 to 64 lowercase letters, numbers, hyphens or underscores.",
        ))
    }
}

pub(crate) fn validate_shared(name: &str) -> Result<()> {
    validate(name)?;
    if name.len() > 57 {
        return Err(failure(
            "Shared filesystem names allow up to 57 characters.",
        ));
    }
    Ok(())
}

const RUNTIME_ARG: &str = "_volume-runtime";
static LINKED_RUNTIME: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// Call once at CLI startup, before parsing user commands. The same executable
/// serves the mount in a separate process with grants supplied only over stdin.
pub fn register_runtime(run: fn(Vec<String>) -> std::process::ExitCode) {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new(RUNTIME_ARG)) {
        let code = run(std::env::args().skip(2).collect());
        std::process::exit(if code == std::process::ExitCode::SUCCESS {
            0
        } else {
            1
        });
    }
    let _ = LINKED_RUNTIME.set(());
}

fn helper(bundled: Option<&Path>) -> Result<Command> {
    let mut command = provider(bundled, LINKED_RUNTIME.get().is_some())?;
    for (key, _) in std::env::vars_os() {
        let k = key.to_string_lossy().to_ascii_uppercase();
        if ["SMOL", "MIGHTY_", "AWS_", "GOOGLE_"]
            .iter()
            .any(|p| k.starts_with(p))
        {
            command.env_remove(key);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    Ok(command)
}

fn provider(bundled: Option<&Path>, linked: bool) -> Result<Command> {
    if linked && bundled.is_none() {
        let path = std::env::current_exe()
            .map_err(|_| failure("Cannot locate the current executable."))?;
        let mut command = Command::new(path);
        command.arg(RUNTIME_ARG);
        return Ok(command);
    }
    let exe = if cfg!(windows) {
        "mighty.exe"
    } else {
        "mighty"
    };
    let sibling = std::env::current_exe().ok().map(|p| {
        let client = p.with_file_name(format!("mighty-client{}", std::env::consts::EXE_SUFFIX));
        if client.is_file() {
            client
        } else {
            p.with_file_name(exe)
        }
    });
    let path = bundled
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("SMOL_MIGHTY_BIN").map(PathBuf::from))
        .or_else(|| {
            sibling
                .into_iter()
                .chain(
                    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                        .filter(|p| p.is_absolute())
                        .map(|p| p.join(exe)),
                )
                .find(|p| p.is_file())
        })
        .filter(|p| p.is_absolute() && p.is_file())
        .ok_or_else(|| {
            failure("Install Mighty next to this app or set SMOL_MIGHTY_BIN to its absolute path.")
        })?;
    Ok(Command::new(path))
}

/// Query or control a local mount even after logout.
pub fn control(action: &str, directory: &Path) -> Result<String> {
    control_with(None, action, directory)
}

/// Use a packaged provider when supplied, without searching PATH or the environment.
pub fn control_with(bundled: Option<&Path>, action: &str, directory: &Path) -> Result<String> {
    run_control(bundled, action, directory, false, false)
}

/// Save a rejected private snapshot before refreshing a shared mount.
pub fn reload(directory: &Path, keep_private: bool) -> Result<String> {
    run_control(None, "reload", directory, keep_private, false)
}

/// Ask the provider for terminal guidance. Older providers return raw fields.
pub fn status_summary(directory: &Path) -> Result<String> {
    run_control(None, "status", directory, false, true)
}

fn run_control(
    bundled: Option<&Path>,
    action: &str,
    directory: &Path,
    keep_private: bool,
    summary: bool,
) -> Result<String> {
    if !matches!(
        action,
        "status" | "flush" | "unmount" | "take" | "commit" | "reload"
    ) {
        return Err(failure("Unknown mount action."));
    }
    let mut command = helper(bundled)?;
    // Saving edits outlives a Ctrl-C meant for the command that asked for it.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    if summary {
        command.env("MIGHTY_STATUS_FORMAT", "smol");
    }
    let output = command
        .args(["managed-control", action])
        .arg(directory)
        .args(keep_private.then_some("--keep-private"))
        .stdin(Stdio::null())
        .output()
        .map_err(|_| failure("Could not start Mighty."))?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        let message = message.trim().trim_start_matches("Error: ");
        if message.contains("shared conflict at ") {
            return Err(failure(&message.replace(
                "run mighty reload DIRECTORY",
                "run smol fs reload DIRECTORY",
            )));
        }
        if matches!(action, "reload" | "commit") && !message.is_empty() {
            return Err(failure(message));
        }
        if message.contains("another handoff is in progress") {
            return Err(failure(
                "This filesystem is still being written somewhere else. A cloud machine keeps \
                 writing until it stops: stop it, then run this again.",
            ));
        }
        return Err(failure(
            "Check the mount path and connection. Pending writes may still need a flush.",
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().into())
}

/// Access and durability policy for a coordinated volume.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MountMode {
    /// Independent Linux and macOS writers publishing to a shared revision.
    Shared,
    /// Request ownership and publish in the background.
    Writer,
    /// Follow published snapshots without requesting ownership.
    Reader,
    /// Require exclusive ownership and a synchronous store replica.
    Replicated,
    /// Replay an interrupted replica only after stopping the previous writer.
    RecoverReplica,
}

impl MountMode {
    /// The flags `mighty-client managed-mount` takes for this mode.
    fn flags(self) -> Result<&'static [&'static str]> {
        match self {
            Self::Shared if cfg!(any(target_os = "linux", target_os = "macos")) => {
                Ok(&["--shared"])
            }
            Self::Shared => Err(failure("Shared filesystems require Linux FUSE or macOS.")),
            Self::Reader => Ok(&["--reader"]),
            Self::Writer => Ok(&[]),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Replicated => Ok(&["--replica"]),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::RecoverReplica => Ok(&["--replica", "--recover-replica"]),
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            _ => Err(failure("Managed replication requires Linux or macOS.")),
        }
    }
}

/// The supervisor is the sole writer to the provider pipe. Only send a hint
/// when both ends advertised support. Never block a grant on a long poll.
#[derive(Default)]
struct Hints {
    owner: Option<String>,
    pending: Option<Receiver<bool>>,
    retry: Option<std::time::Instant>,
}

impl Hints {
    fn observe(&mut self, req: Option<String>, reply: Option<&Value>) {
        let Some(session) = req else { return };
        self.owner = reply
            .filter(|r| r["writer"] == true && r["handoffWatch"] == true && r["handoff"] == false)
            .map(|_| session);
    }

    fn poll(&mut self, start: impl FnOnce(String) -> Option<Receiver<bool>>) -> bool {
        if let Some(rx) = &self.pending {
            let changed = match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return false,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.retry = Some(std::time::Instant::now() + Duration::from_secs(30));
                    false
                }
                Ok(changed) => changed,
            };
            self.pending = None;
            if changed {
                // Rearm only after the provider checks the lease again.
                return self.owner.take().is_some();
            }
        }
        if self.retry.is_some_and(|at| at > std::time::Instant::now()) {
            return false;
        }
        if let Some(owner) = &self.owner {
            self.retry = Some(std::time::Instant::now() + Duration::from_secs(5));
            self.pending = start(owner.clone());
        }
        false
    }
}
/// Keep the handle alive to service credential requests.
pub struct Mount {
    hints: Hints,
    child: Child,
    input: ChildStdin,
    messages: Receiver<String>,
    /// The provider's last stderr line, shown when the mount fails.
    last_error: std::sync::Arc<std::sync::Mutex<String>>,
}
impl Mount {
    /// Start a volume and service control-plane requests until ready.
    /// None requests a storage grant. Some carries a lease or shared revision request for this volume.
    pub fn attach(
        bundled: Option<&Path>,
        name: &str,
        path: &Path,
        cache: &str,
        reader: bool,
        broker: impl FnMut(Option<Value>) -> Option<Value>,
    ) -> Result<Self> {
        let mode = if reader {
            MountMode::Reader
        } else {
            MountMode::Writer
        };
        Self::attach_with_mode(bundled, name, path, cache, mode, broker)
    }
    /// Start a mount in exactly this mode, never falling back to a weaker one.
    pub fn attach_with_mode(
        bundled: Option<&Path>,
        name: &str,
        path: &Path,
        cache: &str,
        mode: MountMode,
        broker: impl FnMut(Option<Value>) -> Option<Value>,
    ) -> Result<Self> {
        if mode == MountMode::Shared {
            validate_shared(name)?;
        }
        Self::spawn(
            bundled,
            name,
            path,
            cache,
            "managed-mount",
            mode.flags()?,
            broker,
        )
    }
    /// Export a pinned shared snapshot, renewing scoped access until completion.
    pub fn checkout_shared(
        name: &str,
        path: &Path,
        snapshot: &str,
        mut renew: impl FnMut() -> Option<Value>,
    ) -> Result<()> {
        validate_shared(name)?;
        MountMode::Shared.flags()?;
        if snapshot.len() != 64 || !snapshot.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(failure("Expected a saved snapshot hash."));
        }
        let mut broker = |msg: Option<Value>| if msg.is_none() { renew() } else { None };
        let mut job = Self::spawn(
            None,
            name,
            path,
            snapshot,
            "managed-checkout",
            &[],
            &mut broker,
        )?;
        while job.service(&mut broker).map_err(|_| {
            failure(
                "Shared checkout failed. Check the saved hash, account and destination directory.",
            )
        })? {
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    fn spawn(
        bundled: Option<&Path>,
        name: &str,
        path: &Path,
        cache: &str,
        command: &str,
        flags: &[&str],
        mut broker: impl FnMut(Option<Value>) -> Option<Value>,
    ) -> Result<Self> {
        validate(name)?;
        let mut provider = helper(bundled)?;
        // Ctrl-C in a terminal is for the supervisor, which then closes the mount.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut provider, 0);
        let mut child = provider
            .args([command, name])
            .arg(path)
            .arg(cache)
            .args(flags)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| failure("Could not start Mighty."))?;
        let input = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        // Drained for the mount's lifetime so the provider never blocks on a full pipe.
        let stderr = child.stderr.take().unwrap();
        let last_error = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let keep = last_error.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr)
                .lines()
                .map_while(std::result::Result::ok)
            {
                let line = line.trim();
                if !line.is_empty() {
                    if let Ok(mut last) = keep.lock() {
                        *last = line.chars().take(300).collect();
                    }
                }
            }
        });
        let (tx, rx) = mpsc::sync_channel(2);
        std::thread::spawn(move || {
            for line in BufReader::new(stdout)
                .lines()
                .map_while(std::result::Result::ok)
            {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut mount = Self {
            hints: Hints::default(),
            child,
            input,
            messages: rx,
            last_error,
        };
        if let Err(e) = mount.handshake(&mut broker) {
            let _ = mount.child.kill();
            let _ = mount.child.wait();
            return Err(e);
        }
        Ok(mount)
    }
    fn handshake(&mut self, broker: &mut impl FnMut(Option<Value>) -> Option<Value>) -> Result<()> {
        let start = std::time::Instant::now();
        loop {
            let timeout = Duration::from_secs(90)
                .checked_sub(start.elapsed())
                .ok_or_else(|| failure("Filesystem mount timed out."))?;
            let msg = match self.messages.recv_timeout(timeout) {
                Ok(msg) => msg,
                Err(_) => return Err(self.mount_failed()),
            };
            if msg == "ready" {
                return Ok(());
            }
            self.answer(msg, &mut *broker)?;
        }
    }
    /// The provider exited or went quiet before mounting: report its own reason.
    fn mount_failed(&mut self) -> Error {
        // Its last stderr line arrives just after stdout closes.
        for _ in 0..20 {
            if !matches!(self.child.try_wait(), Ok(None)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(50));
        let reason = self
            .last_error
            .lock()
            .map(|l| {
                l.trim_start_matches("Error: ")
                    .trim_end_matches('.')
                    .to_string()
            })
            .unwrap_or_default();
        if reason.is_empty() {
            failure(
                "Mount failed. Check the Mighty version, permissions, network and pending edits.",
            )
        } else {
            failure(&format!("Mount failed: {reason}."))
        }
    }
    fn answer(
        &mut self,
        msg: String,
        mut broker: impl FnMut(Option<Value>) -> Option<Value>,
    ) -> Result<()> {
        let request: Option<Value> = if msg == "grant" {
            None
        } else {
            Some(
                msg.strip_prefix("session ")
                    .and_then(|s| serde_json::from_str(s).ok())
                    .ok_or_else(|| failure("Unexpected provider message."))?,
            )
        };
        let hints = request
            .as_ref()
            .filter(|r| r["supportsHints"] == true)
            .and_then(|r| r["session"].as_str())
            .map(str::to_owned);
        let grant = broker(request);
        self.hints.observe(hints, grant.as_ref());
        let mut line = serde_json::to_vec(&grant).map_err(|_| failure("Invalid volume grant."))?;
        line.push(b'\n');
        self.input
            .write_all(&line)
            .map_err(|_| failure("Volume provider stopped."))
    }
    /// Optionally accelerate a writer handoff. The normal lease timer is
    /// sufficient when the control is old, unreachable or saturated.
    pub fn watch_handoff(
        &mut self,
        name: &str,
        client: impl FnOnce() -> Option<crate::blocking::Client>,
    ) -> Result<()> {
        let changed = self.hints.poll(|owner| {
            let client = client()?.with_max_retries(0);
            let name = name.to_owned();
            let (tx, rx) = mpsc::channel();
            std::thread::Builder::new()
                .name("filesystem-watch".into())
                .spawn(move || {
                    if let Ok(changed) = client.watch_writer(&name, &owner) {
                        let _ = tx.send(changed);
                    }
                })
                .ok()?;
            Some(rx)
        });
        if changed {
            self.input
                .write_all(b"handoff\n")
                .map_err(|_| failure("Volume provider stopped."))?;
        }
        Ok(())
    }
    /// Service grants and ownership requests for a mount.
    pub fn service(&mut self, broker: impl FnMut(Option<Value>) -> Option<Value>) -> Result<bool> {
        if let Some(status) = self
            .child
            .try_wait()
            .map_err(|_| failure("Cannot check volume provider."))?
        {
            return if status.success() {
                Ok(false)
            } else {
                Err(failure(
                    "Filesystem provider stopped. Reopen the same filesystem and directory to recover.",
                ))
            };
        }
        if let Ok(message) = self.messages.try_recv() {
            self.answer(message, broker)?;
        }
        Ok(true)
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn dropped_watch_does_not_block_or_immediately_retry() {
        let mut hints = Hints {
            owner: Some("session".into()),
            ..Hints::default()
        };
        assert!(!hints.poll(|_| Some(mpsc::channel().1)));
        hints.retry = None;
        assert!(!hints.poll(|_| panic!("retried a dropped watch immediately")));
        assert!(hints.pending.is_none());
        assert!(hints.retry.is_some());
    }

    #[test]
    fn hints_need_both_capabilities_and_cannot_queue_or_outlive_ownership() {
        let mut hints = Hints::default();
        let active = serde_json::json!({"writer":true,"handoffWatch":true,"handoff":false});
        let session = || Some("s".repeat(64));
        hints.observe(None, Some(&active));
        hints.observe(session(), Some(&serde_json::json!({"writer":true})));
        assert!(!hints.poll(|_| panic!("old provider or server")));
        hints.observe(session(), Some(&active));
        let (tx, rx) = mpsc::channel();
        assert!(!hints.poll(|owner| {
            assert_eq!(owner, "s".repeat(64));
            Some(rx)
        }));
        assert!(!hints.poll(|_| panic!("second outstanding request")));
        tx.send(true).unwrap();
        assert!(hints.poll(|_| unreachable!()));
        assert!(!hints.poll(|_| panic!("rearmed before authoritative reply")));
        hints.retry = None;
        hints.observe(session(), Some(&active));
        let (tx, rx) = mpsc::channel();
        assert!(!hints.poll(|_| Some(rx)));
        hints.observe(session(), Some(&serde_json::json!({"writer":false})));
        tx.send(true).unwrap();
        assert!(!hints.poll(|_| unreachable!()));
    }
    use super::*;
    #[test]
    fn linked_runtime_reexecutes_only_the_current_binary() {
        let command = provider(None, true).unwrap();
        assert_eq!(command.get_program(), std::env::current_exe().unwrap());
        assert_eq!(command.get_args().collect::<Vec<_>>(), [RUNTIME_ARG]);
        assert!(provider(Some(Path::new("missing")), true).is_err());
    }
    #[test]
    fn missing_bundle_never_falls_back_to_a_system_provider() {
        let dir = tempfile::tempdir().unwrap();
        assert!(helper(Some(&dir.path().join("missing"))).is_err());
        let provider = dir.path().join("provider");
        std::fs::write(&provider, []).unwrap();
        assert_eq!(helper(Some(&provider)).unwrap().get_program(), provider);
    }
    #[test]
    fn each_mode_mounts_with_its_own_flags() {
        let unix = cfg!(any(target_os = "linux", target_os = "macos"));
        assert_eq!(MountMode::Writer.flags().unwrap(), &[] as &[&str]);
        assert_eq!(MountMode::Reader.flags().unwrap(), &["--reader"]);
        for (mode, expected) in [
            (MountMode::Shared, &["--shared"][..]),
            (MountMode::Replicated, &["--replica"][..]),
            (
                MountMode::RecoverReplica,
                &["--replica", "--recover-replica"][..],
            ),
        ] {
            if unix {
                assert_eq!(mode.flags().unwrap(), expected);
            } else {
                assert!(mode.flags().is_err());
            }
        }
    }
    #[test]
    fn names_are_single_components() {
        for bad in ["", "-n", "../a", "a/b", "a?b", "%2f", "A", "a b"] {
            assert!(validate(bad).is_err())
        }
        assert!(validate("dev-cache_2").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn only_terminal_status_requests_provider_guidance() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let provider = dir.path().join("provider");
        std::fs::write(
            &provider,
            r#"#!/bin/sh
test "$1" = managed-control && test "$2" = status && test "$#" = 3 || exit 1
echo "${MIGHTY_STATUS_FORMAT:-raw}"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&provider, std::fs::Permissions::from_mode(0o700)).unwrap();
        let bin = Some(provider.as_path());
        let path = Path::new("my work");
        assert_eq!(control_with(bin, "status", path).unwrap(), "raw");
        assert_eq!(
            run_control(bin, "status", path, false, true).unwrap(),
            "smol"
        );
    }
}
