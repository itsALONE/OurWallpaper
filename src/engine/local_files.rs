use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
// Microsoft's IsReparseTagNameSurrogate(tag) bit: set on symlinks (0xA000000C) and
// mount points / directory junctions (0xA0000003), clear on OneDrive / Cloud Files
// placeholders (IO_REPARSE_TAG_CLOUD* = 0x9000xxxx) and WOF/dedup tags.
const IO_REPARSE_TAG_NAME_SURROGATE_BIT: u32 = 0x2000_0000;
const INVALID_HANDLE_VALUE: isize = -1;

#[repr(C)]
struct Win32FindDataW {
    dw_file_attributes: u32,
    ft_creation_time: [u32; 2],
    ft_last_access_time: [u32; 2],
    ft_last_write_time: [u32; 2],
    n_file_size_high: u32,
    n_file_size_low: u32,
    dw_reserved0: u32,
    dw_reserved1: u32,
    c_file_name: [u16; 260],
    c_alternate_file_name: [u16; 14],
}

const _: () = assert!(std::mem::size_of::<Win32FindDataW>() == 592);

#[link(name = "kernel32")]
unsafe extern "system" {
    fn FindFirstFileW(lp_file_name: *const u16, lp_find_file_data: *mut Win32FindDataW) -> isize;
    fn FindClose(h_find_file: isize) -> i32;
}

/// Inspect a Windows reparse point's `dwReserved0` tag via `FindFirstFileW` without following it.
/// Returns `None` on failure (fail-closed for security checks).
fn reparse_tag(path: &Path) -> Option<u32> {
    // Drive roots like `C:\` have no leaf component and cannot be passed to FindFirstFileW.
    path.file_name()?;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    while wide.last().is_some_and(|&c| c == b'\\' as u16 || c == b'/' as u16) {
        wide.pop();
    }
    if wide.is_empty() {
        return None;
    }
    wide.push(0);
    let mut data: Win32FindDataW = unsafe { std::mem::zeroed() };
    let handle = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    unsafe {
        FindClose(handle);
    }
    if data.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        Some(data.dw_reserved0)
    } else {
        Some(0)
    }
}

fn is_name_surrogate_reparse_tag(tag: u32) -> bool {
    (tag & IO_REPARSE_TAG_NAME_SURROGATE_BIT) != 0
}

pub(crate) fn valid_leaf(name: &str) -> bool {
    !name.is_empty()
        && !name.ends_with([' ', '.'])
        && !name.chars().any(|c| {
            c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        })
        && !crate::config::is_reserved_windows_device_name(name)
}

pub(crate) fn local_path(path: &Path) -> bool {
    use std::path::Prefix;
    path.is_absolute()
        && path.file_name().is_some()
        && path.components().all(|part| match part {
            Component::Prefix(p) => matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)),
            Component::RootDir => true,
            Component::Normal(s) => s.to_str().is_some_and(valid_leaf),
            _ => false,
        })
}

/// Case-insensitive Windows directory containment check with strict path-separator boundary
/// (`C:\Walls2\a.mp4` is NOT inside `C:\Walls`; `c:\walls\a.mp4` IS inside `C:\Walls`).
pub(crate) fn path_is_inside_dir(root: &Path, path: &Path) -> bool {
    if !local_path(path) {
        return false;
    }
    let root_key = crate::config::normalize_dir_key(&root.to_string_lossy());
    let path_key = crate::config::normalize_dir_key(&path.to_string_lossy());
    !root_key.is_empty()
        && path_key
            .strip_prefix(&root_key)
            .is_some_and(|rest| rest.starts_with('\\') && rest.len() > 1)
}

// Check every directory component. Reject symbolic links and directory junctions
// (`IsReparseTagNameSurrogate`), while allowing non-surrogate Windows cloud-sync
// reparse points such as OneDrive Known Folder Move (`IO_REPARSE_TAG_CLOUD*`).
pub(crate) fn ordinary(path: &Path) -> bool {
    local_path(path)
        && path.ancestors().all(|part| match part.symlink_metadata() {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return false;
                }
                if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
                    true
                } else {
                    // Fail closed if the reparse tag cannot be inspected.
                    reparse_tag(part).is_some_and(|tag| !is_name_surrogate_reparse_tag(tag))
                }
            }
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        })
}

pub(crate) fn inside(root: &Path, path: &Path) -> bool {
    path_is_inside_dir(root, path)
        && ordinary(path)
        && root.canonicalize().is_ok_and(|base| {
            path.canonicalize()
                .is_ok_and(|real| path_is_inside_dir(&base, &real))
        })
}

/// Like `inside`, for a destination file path that does not yet exist on disk (verifies
/// lexical containment, zero symlink/junction ancestors, and canonical containment of its parent).
pub(crate) fn inside_for_create(root: &Path, path: &Path) -> bool {
    path_is_inside_dir(root, path)
        && ordinary(path)
        && path.parent().is_some_and(|parent| {
            root.canonicalize().is_ok_and(|base| {
                parent.canonicalize().is_ok_and(|real_parent| {
                    real_parent == base || path_is_inside_dir(&base, &real_parent)
                })
            })
        })
}

pub(crate) fn read_small(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut data = Vec::new();
    std::fs::File::open(path)?
        .take(limit + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "File exceeds the allowed size",
        ));
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_names_and_device_aliases() {
        for leaf in [
            "CON.mp4",
            "aux",
            "prn.txt",
            "Lpt2.JPG",
            "NUL",
            "COM¹",
            "file:stream",
            "../movie",
            "end. ",
            "..",
        ] {
            assert!(!valid_leaf(leaf), "{leaf}");
        }
        assert!(valid_leaf("سماء 🌙.webp"));
        assert!(!local_path(Path::new(r"C:\Wallpapers\..\other.jpg")));
        assert!(!local_path(Path::new(r"\\server\share\clip.mp4")));
    }

    #[test]
    fn reparse_tag_classification_allows_cloud_and_rejects_surrogates() {
        // OneDrive / Cloud Files tags (bit 29 = 0)
        assert!(!is_name_surrogate_reparse_tag(0x9000_001A)); // IO_REPARSE_TAG_CLOUD
        assert!(!is_name_surrogate_reparse_tag(0x9000_101A)); // IO_REPARSE_TAG_CLOUD_1
        assert!(!is_name_surrogate_reparse_tag(0x9000_601A)); // IO_REPARSE_TAG_CLOUD_6
        // Junctions & symlinks (bit 29 = 1)
        assert!(is_name_surrogate_reparse_tag(0xA000_0003)); // IO_REPARSE_TAG_MOUNT_POINT
        assert!(is_name_surrogate_reparse_tag(0xA000_000C)); // IO_REPARSE_TAG_SYMLINK
    }

    #[test]
    fn ordinary_allows_onedrive_and_rejects_directory_junctions() {
        let base = std::env::temp_dir().join(format!("ow-reparse-test-{}", std::process::id()));
        let target = base.join("real_target");
        let junction = base.join("junc_link");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&target).unwrap();
        let real_file = target.join("clip.mp4");
        std::fs::write(&real_file, b"ok").unwrap();
        assert!(ordinary(&real_file));

        // Create a real NTFS directory junction (requires no admin elevation on Windows).
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &junction.to_string_lossy(),
                &target.to_string_lossy(),
            ])
            .status()
            .expect("cmd mklink /J");
        assert!(status.success(), "mklink /J failed");

        let via_junction = junction.join("clip.mp4");
        assert!(!ordinary(&junction), "junction directory itself must be rejected");
        assert!(!ordinary(&via_junction), "file behind junction must be rejected");
        assert!(!inside(&base, &via_junction), "inside() must reject junction escape");

        // Verify real OneDrive folder (if present on this machine) passes ordinary()!
        if let Ok(od) = std::env::var("OneDrive") {
            let od_path = Path::new(&od);
            if od_path.is_dir() {
                let candidate = od_path.join("OurWallpaperTestCheck.mp4");
                assert!(
                    ordinary(&candidate),
                    "OneDrive cloud folder '{}' must be accepted by ordinary()",
                    od_path.display()
                );
            }
        }

        let _ = std::fs::remove_dir(&junction);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn path_is_inside_dir_handles_case_differences_and_sibling_prefixes() {
        let root = Path::new(r"C:\Users\Test\Videos\OurWallpaper");
        assert!(path_is_inside_dir(root, Path::new(r"c:\users\test\videos\ourwallpaper\clip.mp4")));
        assert!(path_is_inside_dir(root, Path::new(r"C:\USERS\TEST\VIDEOS\OURWALLPAPER\sub\a.glb")));
        assert!(!path_is_inside_dir(root, root));
        assert!(!path_is_inside_dir(root, Path::new(r"C:\Users\Test\Videos\OurWallpaper2\clip.mp4")));
        assert!(!path_is_inside_dir(root, Path::new(r"C:\Users\Test\Videos\OurWallpaper\..\other.mp4")));
    }

    #[test]
    fn confined_assets_and_byte_limit() {
        let dir = std::env::temp_dir().join(format!("studio-path-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("scene")).unwrap();
        let file = dir.join("asset.bin");
        std::fs::write(&file, b"demo").unwrap();
        assert!(inside(&dir, &file));
        // Mismatched casing between root and file path must still be recognized as inside().
        let upper_dir = std::path::PathBuf::from(dir.to_string_lossy().to_uppercase());
        assert!(inside(&upper_dir, &file));
        assert!(!inside(&dir.join("scene"), &file));
        assert!(!inside(
            &dir.join("scene"),
            &dir.join(r"scene\..\asset.bin")
        ));
        assert!(read_small(&file, 3).is_err());
        assert_eq!(read_small(&file, 4).unwrap(), b"demo");
        std::fs::remove_file(file).unwrap();
        std::fs::remove_dir(dir.join("scene")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
