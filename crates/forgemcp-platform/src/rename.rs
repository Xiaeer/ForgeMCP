use crate::file_inspection;
use std::ffi::OsStr;
use std::fs::File;
use std::io;

/// Rename one directory entry without replacing an entry at the destination.
///
/// Both names must be single portable path components relative to the supplied
/// directory handles. The rename remains on one filesystem; unsupported kernels
/// or filesystems fail instead of falling back to a racy existence check.
/// Windows additionally pins the resolved parent directories during the call.
pub fn rename_noreplace(
    source_parent: &File,
    source_leaf: &OsStr,
    target_parent: &File,
    target_leaf: &OsStr,
) -> io::Result<()> {
    validate_leaf(source_leaf)?;
    validate_leaf(target_leaf)?;
    for parent in [source_parent, target_parent] {
        let inspection = file_inspection(parent)?;
        if !inspection.is_directory || inspection.identity.reparse_point {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Rename parents must be real directory handles.",
            ));
        }
    }
    rename_impl(source_parent, source_leaf, target_parent, target_leaf)
}

fn validate_leaf(leaf: &OsStr) -> io::Result<()> {
    let bytes = leaf.as_encoded_bytes();
    if bytes.is_empty()
        || matches!(bytes, b"." | b"..")
        || bytes.last().is_some_and(|byte| matches!(byte, b'.' | b' '))
        || bytes.iter().any(|byte| {
            *byte <= 0x1f
                || matches!(
                    byte,
                    b'/' | b'\\' | b':' | b'<' | b'>' | b'"' | b'|' | b'?' | b'*'
                )
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Rename names must be single portable path components.",
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn rename_impl(
    source_parent: &File,
    source_leaf: &OsStr,
    target_parent: &File,
    target_leaf: &OsStr,
) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};

    let (source_path, _source_pin) = pinned_parent_path(source_parent)?;
    let (target_path, _target_pin) = pinned_parent_path(target_parent)?;
    let source = source_path
        .join(source_leaf)
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let target = target_path
        .join(target_leaf)
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    // SAFETY: both buffers are live, NUL-terminated UTF-16 paths under pinned
    // directory handles. Omitting REPLACE_EXISTING and COPY_ALLOWED makes this
    // one rename that cannot overwrite an existing destination or copy across
    // volumes. The API does not retain either pointer.
    let renamed = unsafe { MoveFileExW(source.as_ptr(), target.as_ptr(), MOVEFILE_WRITE_THROUGH) };
    if renamed == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(windows)]
fn pinned_parent_path(parent: &File) -> io::Result<(std::path::PathBuf, File)> {
    use crate::open_directory_no_follow;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::PathBuf;
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;

    let expected = file_inspection(parent)?;
    let mut buffer = vec![0u16; 512];
    let path = loop {
        // SAFETY: parent remains live and the writable UTF-16 buffer has the
        // advertised capacity. Zero flags request the normalized DOS path,
        // including its extended prefix; no pointer escapes the call.
        let length = unsafe {
            GetFinalPathNameByHandleW(
                parent.as_raw_handle(),
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                0,
            )
        } as usize;
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        if length < buffer.len() {
            break PathBuf::from(OsString::from_wide(&buffer[..length]));
        }
        if length >= 32_768 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Rename parent path exceeds the supported length.",
            ));
        }
        buffer.resize(length + 1, 0);
    };
    let pin = open_directory_no_follow(&path)?;
    let actual = file_inspection(&pin)?;
    if !actual.is_directory
        || actual.identity.reparse_point
        || actual.identity.device != expected.identity.device
        || actual.identity.file != expected.identity.file
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Rename parent changed while its path was pinned.",
        ));
    }
    Ok((path, pin))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_impl(
    source_parent: &File,
    source_leaf: &OsStr,
    target_parent: &File,
    target_leaf: &OsStr,
) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    let source = CString::new(source_leaf.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Rename name contains NUL."))?;
    let target = CString::new(target_leaf.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Rename name contains NUL."))?;
    // SAFETY: the borrowed directory descriptors remain live, and both names
    // are validated single components in live, NUL-terminated buffers. These
    // APIs atomically refuse an existing destination and retain no pointers.
    let renamed = unsafe {
        #[cfg(target_os = "linux")]
        {
            libc::renameat2(
                source_parent.as_raw_fd(),
                source.as_ptr(),
                target_parent.as_raw_fd(),
                target.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        }
        #[cfg(target_os = "macos")]
        {
            libc::renameatx_np(
                source_parent.as_raw_fd(),
                source.as_ptr(),
                target_parent.as_raw_fd(),
                target.as_ptr(),
                libc::RENAME_EXCL,
            )
        }
    };
    if renamed == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn rename_impl(
    _source_parent: &File,
    _source_leaf: &OsStr,
    _target_parent: &File,
    _target_leaf: &OsStr,
) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Atomic rename without replacement is unavailable on this platform.",
    ))
}

#[cfg(all(test, any(windows, target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::{file_identity, open_directory_no_follow};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "forgemcp-rename-test-{}-{unique}-{sequence}",
                std::process::id()
            ));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn existing_file_destination_and_source_are_preserved() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("source"), b"source bytes").unwrap();
        fs::write(fixture.0.join("target"), b"concurrent target bytes").unwrap();
        let parent = open_directory_no_follow(&fixture.0).unwrap();

        assert!(
            rename_noreplace(&parent, OsStr::new("source"), &parent, OsStr::new("target")).is_err()
        );
        assert_eq!(fs::read(fixture.0.join("source")).unwrap(), b"source bytes");
        assert_eq!(
            fs::read(fixture.0.join("target")).unwrap(),
            b"concurrent target bytes"
        );
    }

    #[test]
    fn existing_empty_directory_destination_is_not_replaced() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.0.join("source")).unwrap();
        fs::write(fixture.0.join("source/value"), b"source bytes").unwrap();
        fs::create_dir(fixture.0.join("target")).unwrap();
        let parent = open_directory_no_follow(&fixture.0).unwrap();
        let previous =
            file_identity(&open_directory_no_follow(&fixture.0.join("target")).unwrap()).unwrap();

        assert!(
            rename_noreplace(&parent, OsStr::new("source"), &parent, OsStr::new("target")).is_err()
        );
        assert_eq!(
            fs::read(fixture.0.join("source/value")).unwrap(),
            b"source bytes"
        );
        assert_eq!(fs::read_dir(fixture.0.join("target")).unwrap().count(), 0);
        assert_eq!(
            file_identity(&open_directory_no_follow(&fixture.0.join("target")).unwrap()).unwrap(),
            previous
        );
    }

    #[test]
    fn missing_file_and_directory_destinations_are_installed_between_parents() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.0.join("left")).unwrap();
        fs::create_dir(fixture.0.join("right")).unwrap();
        fs::write(fixture.0.join("left/source-file"), b"source bytes").unwrap();
        fs::create_dir(fixture.0.join("left/source-dir")).unwrap();
        fs::write(fixture.0.join("left/source-dir/child"), b"child bytes").unwrap();
        let source = open_directory_no_follow(&fixture.0.join("left")).unwrap();
        let target = open_directory_no_follow(&fixture.0.join("right")).unwrap();

        rename_noreplace(
            &source,
            OsStr::new("source-file"),
            &target,
            OsStr::new("target-file"),
        )
        .unwrap();
        rename_noreplace(
            &source,
            OsStr::new("source-dir"),
            &target,
            OsStr::new("target-dir"),
        )
        .unwrap();
        assert!(!fixture.0.join("left/source-file").exists());
        assert!(!fixture.0.join("left/source-dir").exists());
        assert_eq!(
            fs::read(fixture.0.join("right/target-file")).unwrap(),
            b"source bytes"
        );
        assert_eq!(
            fs::read(fixture.0.join("right/target-dir/child")).unwrap(),
            b"child bytes"
        );
    }

    #[test]
    fn names_cannot_escape_parent_handles_or_select_streams() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("source"), b"source bytes").unwrap();
        let parent = open_directory_no_follow(&fixture.0).unwrap();
        for invalid in [
            "",
            ".",
            "..",
            "../outside",
            "nested/value",
            "nested\\value",
            "/absolute",
            "C:relative",
            "file:stream",
            "nul\0suffix",
            "trailing.",
            "trailing ",
        ] {
            for (source, target) in [(invalid, "target"), ("source", invalid)] {
                assert_eq!(
                    rename_noreplace(&parent, OsStr::new(source), &parent, OsStr::new(target))
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::InvalidInput
                );
            }
        }
        assert_eq!(fs::read(fixture.0.join("source")).unwrap(), b"source bytes");
        assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 1);
    }

    #[test]
    fn regular_file_handles_cannot_be_used_as_parents() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("source"), b"source bytes").unwrap();
        let parent = open_directory_no_follow(&fixture.0).unwrap();
        let file = File::open(fixture.0.join("source")).unwrap();
        for (source, target) in [(&file, &parent), (&parent, &file)] {
            assert_eq!(
                rename_noreplace(source, OsStr::new("source"), target, OsStr::new("target"))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(fs::read(fixture.0.join("source")).unwrap(), b"source bytes");
    }
}
