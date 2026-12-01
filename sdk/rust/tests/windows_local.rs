//! Run on a Windows x64 WHP host with SMOL_E2E=1.
#![cfg(all(windows, target_arch = "x86_64"))]

use smolmachines::{Machine, Mount};

#[test]
fn local_machine_shares_files_and_restarts() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("SMOL_E2E").as_deref() != Ok("1") {
        return Ok(());
    }
    smolmachines::local_availability()?;
    let folder = tempfile::Builder::new().prefix("smol project ").tempdir()?;
    std::fs::write(folder.path().join("input"), "host")?;
    let machine = Machine::builder(format!("rust-windows-{}", std::process::id()))
        .memory_mib(512)
        .mount(Mount::new(folder.path().display().to_string(), "/project"))
        .create()
        .map_err(|e| format!("create machine: {e}"))?;
    let exercise = || -> Result<(), Box<dyn std::error::Error>> {
        machine.start().map_err(|e| format!("start machine: {e}"))?;
        let result = machine.exec([
            "sh",
            "-ec",
            "cat /project/input && printf guest >/project/output",
        ])?;
        if !result.success()
            || result.stdout_utf8() != "host"
            || std::fs::read(folder.path().join("output"))? != b"guest"
        {
            return Err(format!("mounted file round trip failed: {result:?}").into());
        }
        machine.stop().map_err(|e| format!("stop machine: {e}"))?;
        machine
            .start()
            .map_err(|e| format!("restart machine: {e}"))?;
        let result = machine.exec(["uname", "-s"])?;
        if !result.success() || result.stdout_utf8().trim() != "Linux" {
            return Err(format!("guest restart failed: {result:?}").into());
        }
        Ok(())
    };
    let result = exercise();
    let cleanup = machine.delete();
    result?;
    cleanup.map_err(|e| format!("delete machine: {e}"))?;
    Ok(())
}
