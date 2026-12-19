//! A background mount re-enters the public CLI before requesting Cloud access.
#[test]
fn filesystem_supervisor_reports_sign_in_instead_of_losing_the_error() {
    let root = tempfile::tempdir().unwrap();
    let settings = root.path().join("settings.toml");
    std::fs::write(&settings, "[cloud]\n").unwrap();
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_smol"))
        .args(["fs", "mount", "project"])
        .arg(root.path().join("my work"))
        .env("SMOLVM_CONFIG", &settings)
        .env("SMOLVM_DATA_DIR", root.path())
        .env_remove("SMOL_CLOUD_TOKEN")
        .output()
        .unwrap();
    assert!(!result.status.success());
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(error.contains("smol auth login"), "{error}");
}
