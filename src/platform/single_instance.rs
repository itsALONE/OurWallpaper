use anyhow::{Context, Result};
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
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
        unsafe {
            let handle = CreateMutexW(None, false, w!("Local\\OurWallpaper_Daemon_SingleInstance_v1"))
                .context("CreateMutexW failed")?;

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
