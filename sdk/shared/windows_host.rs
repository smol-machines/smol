//! Probe WHP without making WinHvPlatform.dll a load-time dependency of the SDK.
use libloading::os::windows::{Library, Symbol, LOAD_LIBRARY_SEARCH_SYSTEM32};
use smolvm::Error;
use std::ffi::c_void;
use windows_sys::Win32::System::Hypervisor::{WHvCapabilityCodeHypervisorPresent, WHV_CAPABILITY};

pub fn check_whp() -> smolvm::Result<()> {
    type GetCapability = unsafe extern "system" fn(i32, *mut c_void, u32, *mut u32) -> i32;
    let unavailable = |reason: String| {
        Error::HypervisorUnavailable(format!(
            "{reason}. Enable Windows Hypervisor Platform and restart Windows."
        ))
    };

    // Resolve the system DLL explicitly so hosts without the optional feature can
    // still load the addon and get an actionable availability result.
    unsafe {
        let library = Library::load_with_flags("WinHvPlatform.dll", LOAD_LIBRARY_SEARCH_SYSTEM32)
            .map_err(|e| unavailable(e.to_string()))?;
        let query: Symbol<GetCapability> = library
            .get(b"WHvGetCapability\0")
            .map_err(|e| unavailable(e.to_string()))?;
        let mut capability = WHV_CAPABILITY::default();
        let mut written = 0;
        let result = query(
            WHvCapabilityCodeHypervisorPresent,
            (&mut capability as *mut WHV_CAPABILITY).cast(),
            std::mem::size_of_val(&capability) as u32,
            &mut written,
        );
        if result < 0 {
            return Err(unavailable(format!(
                "WHvGetCapability returned {result:#x}"
            )));
        }
        if written < 4 || capability.HypervisorPresent == 0 {
            return Err(unavailable("The Windows hypervisor is unavailable".into()));
        }
    }
    Ok(())
}
