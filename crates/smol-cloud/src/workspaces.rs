//! Portable mounts shared by the CLI and desktop. Only short-lived
//! workspace capabilities travel to the provider over an anonymous pipe.
use crate::{Error, ErrorKind, Result};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::Duration,
};

/// Portable storage in one account.
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Workspace {
    /// Stable name within the account.
    pub name: String,
    /// Stored object bytes across all versions.
    pub stored_bytes: u64,
}

/// An independently writable snapshot inside the same workspace.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Branch {
    /// User-selected name.
    pub name: String,
    /// Permanent identity, even if the name is reused.
    pub id: String,
    /// Revision of the parent at fork time.
    pub base_revision: u64,
    /// Current branch revision.
    pub revision: u64,
    /// Published snapshot digest.
    pub head: String,
    /// A writer or handoff currently holds the branch.
    pub busy: bool,
}
impl Branch {
    /// Bind a mount to the exact branch, not a mutable display name.
    pub fn target(&self, workspace: &str) -> Result<String> {
        validate(workspace)?;
        let name = format!("{workspace}@{}", self.id);
        target(&name)?;
        Ok(name)
    }
}
pub(crate) fn target(name: &str) -> Result<(&str, Option<&str>)> {
    match name.split_once('@') {
        Some((base, id))
            if id.len() == 32
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) =>
        {
            validate(base)?;
            Ok((base, Some(id)))
        }
        Some(_) => Err(failure("Invalid branch ID.")),
        None => {
            validate(name)?;
            Ok((name, None))
        }
    }
}
/// Route one provider message under a verified mount identity.
pub fn broker_request(
    target_name: &str,
    reader: bool,
    mut message: Option<Value>,
) -> Result<(String, Option<Value>)> {
    let (name, id) = target(target_name)?;
    let path = if let Some(msg) = message.as_mut() {
        let fields = msg
            .as_object_mut()
            .ok_or_else(|| failure("Invalid workspace message."))?;
        if fields.remove("branchId") != id.map(Value::from) {
            return Err(failure("Workspace branch identity changed."));
        }
        fields.remove("supportsHints");
        match id {
            Some(id) => format!("/v1/workspaces/{name}/branches/{id}/session"),
            None => format!("/v1/workspaces/{name}/session"),
        }
    } else {
        format!("/v1/workspaces/{name}/access?protocol=2&reader={reader}")
    };
    Ok((path, message))
}
/// The authenticated long-poll endpoint for this specific mount.
pub fn changes_path(name: &str) -> Result<String> {
    let (name, id) = target(name)?;
    let query = id.map(|id| format!("?branchId={id}")).unwrap_or_default();
    Ok(format!("/v1/workspaces/{name}/changes{query}"))
}
/// Keep this capability in memory only. Never print it.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Grant {
    bucket: String,
    prefix: String,
    access_token: String,
    expires_in: u64,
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

fn helper(bundled: Option<&Path>) -> Result<Command> {
    let exe = if cfg!(windows) {
        "mighty.exe"
    } else {
        "mighty"
    };
    let sibling = std::env::current_exe().ok().map(|p| p.with_file_name(exe));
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
    let mut command = Command::new(path);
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

/// Query or control a local mount even after logout.
pub fn control(action: &str, directory: &Path) -> Result<String> {
    control_with(None, action, directory)
}

/// Use a packaged provider when supplied, without searching PATH or the environment.
pub fn control_with(bundled: Option<&Path>, action: &str, directory: &Path) -> Result<String> {
    if !matches!(action, "status" | "flush" | "unmount" | "take") {
        return Err(failure("Unknown mount action."));
    }
    let output = helper(bundled)?
        .args(["drive", action])
        .arg(directory)
        .stdin(Stdio::null())
        .output()
        .map_err(|_| failure("Could not start Mighty."))?;
    if !output.status.success() {
        return Err(failure(
            "Check the mount path and connection. Pending writes may still need a flush.",
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().into())
}

/// Keep the handle alive to service credential requests.
pub struct Mount {
    child: Child,
    input: ChildStdin,
    messages: Receiver<String>,
    writable: bool,
    hints: bool,
}
impl Mount {
    /// Wait until the provider confirms the directory is mounted.
    pub fn start(name: &str, path: &Path, cache: &str, grant: Grant) -> Result<Self> {
        Self::start_with(None, name, path, cache, grant)
    }
    /// Use the host application’s bundled Mighty binary when available.
    pub fn start_with(
        bundled: Option<&Path>,
        name: &str,
        path: &Path,
        cache: &str,
        grant: Grant,
    ) -> Result<Self> {
        let mut first = Some(grant);
        Self::spawn(bundled, name, path, cache, "managed", |_| {
            serde_json::to_value(first.take()?).ok()
        })
    }

    /// Start a mobile workspace and service control-plane requests until ready.
    /// None requests a storage grant. Some carries a lease operation for this workspace.
    pub fn attach(
        bundled: Option<&Path>,
        name: &str,
        path: &Path,
        cache: &str,
        reader: bool,
        broker: impl FnMut(Option<Value>) -> Option<Value>,
    ) -> Result<Self> {
        Self::spawn(
            bundled,
            name,
            path,
            cache,
            if reader {
                "managed-reader"
            } else {
                "managed-mobile"
            },
            broker,
        )
    }
    fn spawn(
        bundled: Option<&Path>,
        name: &str,
        path: &Path,
        cache: &str,
        mode: &str,
        mut broker: impl FnMut(Option<Value>) -> Option<Value>,
    ) -> Result<Self> {
        if mode == "managed" {
            validate(name)?;
        } else {
            target(name)?;
        }
        let mut child = helper(bundled)?
            .args([mode, name])
            .arg(path)
            .arg(cache)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| failure("Could not start Mighty."))?;
        let input = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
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
            child,
            input,
            messages: rx,
            writable: false,
            hints: false,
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
                .ok_or_else(|| failure("Workspace mount timed out."))?;
            let msg=self.messages.recv_timeout(timeout).map_err(|_|failure("Mount failed. Check the Mighty version, permissions, network and pending edits."))?;
            if msg == "ready" {
                return Ok(());
            }
            let mut writable = self.writable;
            let mut hints = self.hints;
            self.answer(msg, |mut request| {
                if let Some(r) = request.as_mut() {
                    hints |= r["supportsHints"] == true;
                    if r["action"] == "acquire" {
                        r["action"] = "resume".into();
                    }
                }
                let response = broker(request)?;
                if let Some(writer) = response["writer"].as_bool() {
                    writable = writer;
                }
                Some(response)
            })?;
            self.writable = writable;
            self.hints = hints;
        }
    }
    /// Whether the provider acquired the writer lease at mount time.
    pub fn initially_writable(&self) -> bool {
        self.writable
    }
    /// Older providers only support polling.
    pub fn supports_hints(&self) -> bool {
        self.hints
    }
    /// Wake the provider to revalidate its lease without trusting the hint.
    pub fn changed(&mut self) -> Result<()> {
        if self.hints {
            self.input
                .write_all(b"changed\n")
                .map_err(|_| failure("Workspace provider stopped."))?;
        }
        Ok(())
    }
    fn answer(
        &mut self,
        msg: String,
        mut broker: impl FnMut(Option<Value>) -> Option<Value>,
    ) -> Result<()> {
        let request = if msg == "grant" {
            None
        } else {
            Some(
                msg.strip_prefix("session ")
                    .and_then(|s| serde_json::from_str(s).ok())
                    .ok_or_else(|| failure("Unexpected provider message."))?,
            )
        };
        let grant = broker(request);
        let mut line =
            serde_json::to_vec(&grant).map_err(|_| failure("Invalid workspace grant."))?;
        line.push(b'\n');
        self.input
            .write_all(&line)
            .map_err(|_| failure("Workspace provider stopped."))
    }
    /// Service a pending renewal. Returns false when the provider exits.
    pub fn poll(&mut self, renew: impl FnOnce() -> Option<Grant>) -> Result<bool> {
        let mut renew = Some(renew);
        self.service(|_| serde_json::to_value(renew.take()?()?).ok())
    }
    /// Service grants and ownership requests for a mobile mount.
    pub fn service(&mut self, broker: impl FnMut(Option<Value>) -> Option<Value>) -> Result<bool> {
        if let Some(status) = self
            .child
            .try_wait()
            .map_err(|_| failure("Cannot check workspace provider."))?
        {
            return if status.success() {
                Ok(false)
            } else {
                Err(failure("Workspace provider stopped. Reopen the same workspace and directory to recover."))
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
    use super::*;
    #[test]
    fn branch_sessions_are_bound_to_the_selected_identity() {
        let id = "a".repeat(32);
        let name = format!("dev@{id}");
        let body = serde_json::json!({"branchId":id,"action":"resume"});
        assert!(broker_request("dev", false, Some(body.clone())).is_err());
        assert!(
            broker_request(&name, false, Some(serde_json::json!({"action":"observe"}))).is_err()
        );
        let (path, data) = broker_request(&name, false, Some(body)).unwrap();
        assert_eq!(path, format!("/v1/workspaces/dev/branches/{id}/session"));
        assert!(data.unwrap().get("branchId").is_none());
        assert_eq!(
            changes_path(&name).unwrap(),
            format!("/v1/workspaces/dev/changes?branchId={id}")
        );
        assert!(changes_path("foo@../bar").is_err());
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
    fn names_are_single_components() {
        for bad in ["", "-n", "../a", "a/b", "a?b", "%2f", "A", "a b"] {
            assert!(validate(bad).is_err())
        }
        assert!(validate("dev-cache_2").is_ok());
    }
}
