use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path};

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

// Check every directory component. Junctions have FILE_ATTRIBUTE_REPARSE_POINT
// even when FileType::is_symlink() returns false.
pub(crate) fn ordinary(path: &Path) -> bool {
    local_path(path)
        && path.ancestors().all(|part| match part.symlink_metadata() {
            Ok(meta) => meta.file_attributes() & 0x400 == 0,
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        })
}

pub(crate) fn inside(root: &Path, path: &Path) -> bool {
    path != root
        && path.starts_with(root)
        && ordinary(path)
        && root.canonicalize().is_ok_and(|base| {
            path.canonicalize()
                .is_ok_and(|real| real != base && real.starts_with(base))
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
    fn confined_assets_and_byte_limit() {
        let dir = std::env::temp_dir().join(format!("studio-path-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("scene")).unwrap();
        let file = dir.join("asset.bin");
        std::fs::write(&file, b"demo").unwrap();
        assert!(inside(&dir, &file));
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
