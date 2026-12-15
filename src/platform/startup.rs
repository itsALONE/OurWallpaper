use anyhow::{Context, Result};
use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE,
    REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW,
};
use windows::core::w;

const RUN_SUBKEY: windows::core::PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const VALUE_NAME: windows::core::PCWSTR = w!("OurWallpaper");

/// Read the exact startup command string stored under `HKCU\...\Run\OurWallpaper`, if present.
pub fn read_start_with_windows_command() -> Option<String> {
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_SUBKEY, Some(0), KEY_QUERY_VALUE, &mut hkey).is_err()
        {
            return None;
        }
        let mut val_type = REG_VALUE_TYPE(0);
        let mut byte_len = 0u32;
        let query_len = RegQueryValueExW(
            hkey,
            VALUE_NAME,
            None,
            Some(&mut val_type),
            None,
            Some(&mut byte_len),
        );
        let result = if query_len.is_ok()
            && byte_len >= 2
            && (val_type == REG_SZ || val_type == REG_EXPAND_SZ)
        {
            let mut bytes = vec![0u8; byte_len as usize];
            if RegQueryValueExW(
                hkey,
                VALUE_NAME,
                None,
                Some(&mut val_type),
                Some(bytes.as_mut_ptr()),
                Some(&mut byte_len),
            )
            .is_ok()
            {
                let wide: Vec<u16> = bytes[..byte_len as usize]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                let nul = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
                let s = String::from_utf16_lossy(&wide[..nul]).trim().to_string();
                if s.is_empty() { None } else { Some(s) }
            } else {
                None
            }
        } else {
            None
        };
        let _ = RegCloseKey(hkey);
        result
    }
}

/// Check whether OurWallpaper is configured to launch automatically at Windows login.
pub fn is_start_with_windows_enabled() -> bool {
    read_start_with_windows_command().is_some()
}

/// Enable or disable Windows startup via `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
pub fn set_start_with_windows(enable: bool) -> Result<()> {
    if enable {
        let exe = std::env::current_exe().context("Failed to locate ourwallpaper.exe path")?;
        let exe_str = exe.display().to_string();
        let clean_exe = exe_str.strip_prefix(r"\\?\").unwrap_or(&exe_str);
        let command = format!("\"{clean_exe}\" --daemon");
        write_start_with_windows_command(Some(&command))
    } else {
        write_start_with_windows_command(None)
    }
}

/// Write an explicit startup command string or remove the registry value (`None`),
/// allowing automated tests to restore the user's exact prior registry state cleanly.
pub fn write_start_with_windows_command(command: Option<&str>) -> Result<()> {
    unsafe {
        let mut hkey = HKEY::default();
        if command.is_some() {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                RUN_SUBKEY,
                Some(0),
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut hkey,
                None,
            )
            .ok()
            .context("Failed to create or open HKCU Run registry key")?;
        } else {
            let status =
                RegOpenKeyExW(HKEY_CURRENT_USER, RUN_SUBKEY, Some(0), KEY_SET_VALUE, &mut hkey);
            if status == ERROR_FILE_NOT_FOUND {
                return Ok(());
            }
            status
                .ok()
                .context("Failed to open HKCU Run registry key")?;
        }

        let result = if let Some(cmd) = command {
            let mut wide: Vec<u16> = cmd.encode_utf16().collect();
            wide.push(0);
            let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
            RegSetValueExW(hkey, VALUE_NAME, Some(0), REG_SZ, Some(bytes))
                .ok()
                .context("Failed to write OurWallpaper startup registry value")
        } else {
            let status = RegDeleteValueW(hkey, VALUE_NAME);
            if status == ERROR_FILE_NOT_FOUND {
                Ok(())
            } else {
                status
                    .ok()
                    .context("Failed to remove OurWallpaper startup registry value")
            }
        };

        let _ = RegCloseKey(hkey);
        result
    }
}
