//! Portable mounts shared by the CLI and desktop. Only short-lived
//! workspace capabilities travel to the provider over an anonymous pipe.
use crate::{Error, ErrorKind, Result};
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
    if !matches!(action, "status" | "flush" | "unmount") {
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
        validate(name)?;
        let mut child = helper(bundled)?
            .args(["managed", name])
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
        };
        let result = (|| {
            mount.expect("grant")?;
            mount.reply(Some(grant))?;
            mount.expect("ready")
        })();
        if let Err(e) = result {
            let _ = mount.child.kill();
            let _ = mount.child.wait();
            return Err(e);
        }
        Ok(mount)
    }
    fn expect(&self, event: &str) -> Result<()> {
        match self.messages.recv_timeout(Duration::from_secs(65)) {
            Ok(msg) if msg == event => Ok(()),
            _ => Err(failure(
                "Mount failed. Check the Mighty version, folder, operating system permissions and storage access.",
            )),
        }
    }
    fn reply(&mut self, grant: Option<Grant>) -> Result<()> {
        let mut line =
            serde_json::to_vec(&grant).map_err(|_| failure("Invalid workspace grant."))?;
        line.push(b'\n');
        self.input
            .write_all(&line)
            .map_err(|_| failure("Workspace provider stopped."))
    }
    /// Service a pending renewal. Returns false when the provider exits.
    pub fn poll(&mut self, renew: impl FnOnce() -> Option<Grant>) -> Result<bool> {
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
            if message != "grant" {
                return Err(failure("Unexpected mount response."));
            }
            self.reply(renew())?;
        }
        Ok(true)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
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
