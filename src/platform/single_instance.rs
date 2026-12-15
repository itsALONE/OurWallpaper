use anyhow::{Context, Result};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::core::w;

/// Guards single-instance execution of the OurWallpaper daemon using a Windows Named Mutex.
pub struct SingleInstanceGuard {
    handle: HANDLE,
}

pub enum InstanceCheck {
    Primary(SingleInstanceGuard),
    AlreadyRunning,
}

impl SingleInstanceGuard {
    pub fn acquire() -> Result<InstanceCheck> {
        Self::acquire_named(w!("Local\\OurWallpaper_Daemon_SingleInstance_v1"))
    }

    /// Single-instance mutex for the Control Panel UI (`--ui`) so simultaneous double-clicks
    /// or tray bursts can never spawn duplicate Control Panel windows.
    pub fn acquire_ui() -> Result<InstanceCheck> {
        Self::acquire_named(w!("Local\\OurWallpaper_UI_SingleInstance_v1"))
    }

    fn acquire_named(name: windows::core::PCWSTR) -> Result<InstanceCheck> {
        unsafe {
            let handle = match CreateMutexW(None, false, name) {
                Ok(h) => h,
                Err(err) if err.code() == ERROR_ACCESS_DENIED.to_hresult() => {
                    // An elevated instance already owns this mutex.
                    return Ok(InstanceCheck::AlreadyRunning);
                }
                Err(err) => return Err(err).context("CreateMutexW failed"),
            };

            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(handle);
                return Ok(InstanceCheck::AlreadyRunning);
            }

            Ok(InstanceCheck::Primary(Self { handle }))
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            if !self.handle.is_invalid() {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}
