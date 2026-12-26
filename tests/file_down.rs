//! `smol file down` brings a staged mount's guest writes back to the host, as `machine stop` does.
#![cfg(unix)]

use std::path::PathBuf;
use std::process::{Command, Output};

const NAME: &str = "file-down-staged";

struct Project(tempfile::TempDir);
impl Project {
    fn dir(&self) -> PathBuf {
        self.0.path().join(NAME)
    }
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_smol"))
            .args(args)
            .current_dir(self.dir())
            .env("SMOLVM_DATA_DIR", self.0.path())
            .env("SMOLVM_CONFIG", self.0.path().join("settings.toml"))
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
    }
    fn ok(&self, args: &[&str]) {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
impl Drop for Project {
    fn drop(&mut self) {
        let _ = self.run(&["machine", "stop", "--local", "--name", NAME]);
        let _ = self.run(&["machine", "rm", "--local", "--name", NAME, "--yes"]);
    }
}

#[test]
#[ignore = "boots an isolated image machine; requires a hypervisor, guest rootfs and registry access"]
fn file_down_copies_staged_guest_writes_back_to_the_host() {
    let project = Project(
        tempfile::Builder::new()
            .prefix("fd-")
            .tempdir_in("/tmp")
            .unwrap(),
    );
    std::fs::create_dir_all(project.dir().join("src")).unwrap();
    std::fs::write(
        project.dir().join("Smolfile"),
        "image = \"alpine\"\nnet = true\n\n[dev]\nvolumes = [\"./src:/app:staged\"]\n",
    )
    .unwrap();
    project.ok(&["file", "up", "--yes"]);
    let write = "echo from-guest > /app/note.txt";
    project.ok(&[
        "machine", "exec", "--local", "--name", NAME, "--", "sh", "-c", write,
    ]);
    project.ok(&["file", "down"]);
    // Without the sync the write stays on the guest's overlay, out of the user's sight.
    assert_eq!(
        std::fs::read_to_string(project.dir().join("src/note.txt")).ok(),
        Some("from-guest\n".to_string())
    );
}
