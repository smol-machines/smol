//! Reject untrusted jobs before touching the checkout or resolving runner credentials.
#[test]
fn actions_build_requires_protected_event_and_explicit_token() {
    let root = tempfile::tempdir().unwrap();
    for (event, protected, flag, reason) in [
        ("pull_request", "true", "--from", "protected push"),
        ("pull_request_target", "true", "--from", "protected push"),
        ("push", "false", "--from", "protected push"),
        ("push", "true", "--image", "protected push"),
        ("push", "true", "--from", "SMOL_CLOUD_TOKEN"),
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_smol"))
            .current_dir(root.path())
            .args(["build", flag, "unused", "--", "true"])
            .env("GITHUB_ACTIONS", "true")
            .env("GITHUB_EVENT_NAME", event)
            .env("GITHUB_REF_PROTECTED", protected)
            .env_remove("SMOL_CLOUD_TOKEN")
            .output()
            .unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(reason), "{error}");
    }
}
