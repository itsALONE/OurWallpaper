use anyhow::{Context, Result};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegDeleteValueW,
    RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::core::w;

const RUN_SUBKEY: windows::core::PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const VALUE_NAME: windows::core::PCWSTR = w!("OurWallpaper");

/// Check whether OurWallpaper is configured to launch automatically at Windows login.
pub fn is_start_with_windows_enabled() -> bool {
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_SUBKEY, Some(0), KEY_QUERY_VALUE, &mut hkey).is_err()
        {
            return false;
        }
        let exists = RegQueryValueExW(hkey, VALUE_NAME, None, None, None, None).is_ok();
        let _ = RegCloseKey(hkey);
        exists
    }
}

/// Enable or disable Windows startup via `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
pub fn set_start_with_windows(enable: bool) -> Result<()> {
    unsafe {
        let mut hkey = HKEY::default();
        RegOpenKeyExW(HKEY_CURRENT_USER, RUN_SUBKEY, Some(0), KEY_SET_VALUE, &mut hkey)
            .ok()
            .context("Failed to open HKCU Run registry key")?;

        let result = if enable {
            let exe = std::env::current_exe().context("Failed to locate ourwallpaper.exe path")?;
            let command = format!("\"{}\" --daemon", exe.display());
            let mut wide: Vec<u16> = command.encode_utf16().collect();
            wide.push(0);
            let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
            RegSetValueExW(hkey, VALUE_NAME, Some(0), REG_SZ, Some(bytes))
                .ok()
                .context("Failed to write OurWallpaper startup registry value")
        } else {
            match RegDeleteValueW(hkey, VALUE_NAME).ok() {
                Ok(()) => Ok(()),
                Err(_) => Ok(()), // Already absent.
            }
        };

        let _ = RegCloseKey(hkey);
        result
    }
}
