//! Shared non-UI core for My Pocket Vocabulary and My Pocket Library:
//! online catalogue sync and verified downloads (`pocketlibrary.cc`),
//! writable profile data paths, atomic cross-platform file replacement,
//! Gizlet OS power/volume integration, natural sorting, and image decoding.

pub mod catalog;
pub mod images;
pub mod natural;
pub mod power;
mod shared;
pub mod volume;

pub use shared::{content_dir, shared_dir};

use std::path::{Path, PathBuf};

/// Where a My Pocket app keeps the active profile's files:
/// `GIZLET_SAVE_DIR`, or `./save`.
pub fn save_dir() -> PathBuf {
    std::env::var_os("GIZLET_SAVE_DIR").map(Into::into).unwrap_or_else(|| "save".into())
}

/// The writable `library[/<subdir>]` folder under the selected [`content_dir`].
pub fn library_root(content: &Path, subdir: Option<&str>) -> PathBuf {
    let base = content.join("library");
    match subdir {
        Some(sub) if !sub.is_empty() => base.join(sub),
        _ => base,
    }
}

/// Ensures [`library_root`] exists on disk and returns its path.
pub fn ensure_library_root(save: &Path, subdir: Option<&str>) -> std::io::Result<PathBuf> {
    let root = library_root(save, subdir);
    std::fs::create_dir_all(&root)?;
    Ok(root)
}

/// Seconds since the Unix epoch.
pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Replaces `to` with `from` atomically where the OS supports it. Unlike
/// `std::fs::rename`, this overwrites an existing destination file on Windows.
pub fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        extern "system" {
            fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
        }
        let src: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
        let dst: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
        let ok = unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) };
        if ok != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(from, to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_root_and_replace_file_work() {
        let base = std::env::temp_dir().join(format!("my-pocket-core-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(library_root(&base, None), base.join("library"));
        assert_eq!(library_root(&base, Some("")), base.join("library"));
        assert_eq!(library_root(&base, Some("lingo")), base.join("library").join("lingo"));

        let root = ensure_library_root(&base, Some("lingo")).unwrap();
        assert!(root.is_dir());

        let dst = root.join("file.txt");
        let tmp = root.join("file.txt.part");
        std::fs::write(&dst, b"old").unwrap();
        std::fs::write(&tmp, b"new").unwrap();
        replace_file(&tmp, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"new");
        assert!(!tmp.exists());

        std::fs::remove_dir_all(base).unwrap();
    }
}
