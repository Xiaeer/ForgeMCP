use crate::FileIdentity;
use std::fs::File;
use std::io;
use std::path::PathBuf;

/// A verified set of names for one project file. Keep this guard alive through
/// the read: on Windows it pins the file, its aliases, and their parent paths.
pub struct ProjectFileLinks {
    relative_paths: Vec<PathBuf>,
    _handles: Vec<File>,
}

impl ProjectFileLinks {
    pub fn relative_paths(&self) -> &[PathBuf] {
        &self.relative_paths
    }
}

/// Verify every hard link against a live project root handle. The caller must
/// also apply its own reserved-path policy to the returned relative names and
/// recheck file identity/link count after I/O. No authorization is cached.
#[cfg(windows)]
pub fn project_file_links(
    root: &File,
    file: &File,
    expected: FileIdentity,
) -> io::Result<ProjectFileLinks> {
    windows::verify(root, file, expected)
}

#[cfg(not(windows))]
pub fn project_file_links(
    _root: &File,
    _file: &File,
    _expected: FileIdentity,
) -> io::Result<ProjectFileLinks> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Complete hard-link enumeration is unavailable on this platform.",
    ))
}

#[cfg(windows)]
mod windows {
    use super::*;
    use crate::{file_identity, file_inspection, open_directory_no_follow, open_read_no_follow};
    use std::collections::HashSet;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::path::{Component, Path};
    use windows_sys::Win32::Foundation::{
        ERROR_HANDLE_EOF, ERROR_MORE_DATA, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FindClose, FindFirstFileNameW, FindNextFileNameW, GetFinalPathNameByHandleW, ReOpenFile,
        VOLUME_NAME_GUID, VOLUME_NAME_NONE,
    };

    const MAX_PATH_UNITS: usize = 32_768;
    const MAX_LINKS: u64 = 1024;
    const MAX_PARENT_DIRECTORIES: usize = 4096;

    fn denied() -> io::Error {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "File links could not be confined to the project.",
        )
    }

    pub(super) fn verify(
        root: &File,
        file: &File,
        expected: FileIdentity,
    ) -> io::Result<ProjectFileLinks> {
        if !(2..=MAX_LINKS).contains(&expected.links) || expected.reparse_point {
            return Err(denied());
        }
        let root_info = file_inspection(root)?;
        if !root_info.is_directory
            || root_info.identity.reparse_point
            || root_info.identity.device != expected.device
        {
            return Err(denied());
        }
        let pinned_file = pin_file(file)?;
        let mut handles = vec![pinned_file];
        if file_identity(&handles[0])? != expected {
            return Err(denied());
        }
        // Volume GUIDs avoid drive aliases; volume-relative names are what the
        // link enumeration returns. Unsupported filesystems fail closed.
        let root_path = final_path(root, VOLUME_NAME_GUID)?;
        let root_volume_path = final_path(root, VOLUME_NAME_NONE)?;
        let file_path = final_path(file, VOLUME_NAME_GUID)?;
        if file_path.strip_prefix(&root_path).is_err() {
            return Err(denied());
        }
        let root_pin = open_directory_no_follow(&root_path)?;
        if file_identity(&root_pin)? != root_info.identity {
            return Err(denied());
        }
        handles.push(root_pin);
        let names = link_names(&file_path, expected.links)?;
        let mut relative_paths = Vec::with_capacity(names.len());
        let mut directories = HashSet::new();
        let mut unique_names = HashSet::new();
        for name in names {
            let relative = name.strip_prefix(&root_volume_path).map_err(|_| denied())?;
            if relative.as_os_str().is_empty()
                || !relative
                    .components()
                    .all(|component| matches!(component, Component::Normal(_)))
                || relative
                    .as_os_str()
                    .encode_wide()
                    .any(|unit| unit == u16::from(b':'))
                || !unique_names.insert(relative.to_path_buf())
            {
                return Err(denied());
            }
            let mut parent = root_path.clone();
            for component in relative.parent().ok_or_else(denied)?.components() {
                parent.push(component);
                if directories.insert(parent.clone()) {
                    if directories.len() > MAX_PARENT_DIRECTORIES {
                        return Err(denied());
                    }
                    let directory = open_directory_no_follow(&parent)?;
                    let info = file_inspection(&directory)?;
                    if !info.is_directory
                        || info.identity.reparse_point
                        || info.identity.device != expected.device
                    {
                        return Err(denied());
                    }
                    handles.push(directory);
                }
            }
            let alias = open_read_no_follow(&root_path.join(relative))?;
            if file_identity(&alias)? != expected {
                return Err(denied());
            }
            handles.push(alias);
            relative_paths.push(relative.to_path_buf());
        }
        if relative_paths.len() as u64 != expected.links
            || file_identity(file)? != expected
            || final_path(root, VOLUME_NAME_GUID)? != root_path
        {
            return Err(denied());
        }
        Ok(ProjectFileLinks {
            relative_paths,
            _handles: handles,
        })
    }

    fn pin_file(file: &File) -> io::Result<File> {
        // SAFETY: the original handle is borrowed and live. ReOpenFile returns a
        // distinct owned handle; omitting FILE_SHARE_DELETE pins its identity.
        let handle = unsafe {
            ReOpenFile(
                file.as_raw_handle(),
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                FILE_FLAG_OPEN_REPARSE_POINT,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: this successful ReOpenFile handle is owned exactly once.
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    fn final_path(file: &File, flags: u32) -> io::Result<PathBuf> {
        let mut buffer = vec![0u16; 512];
        loop {
            // SAFETY: the borrowed handle is live and buffer is writable for
            // the advertised UTF-16 length. No pointer is retained by the API.
            let length = unsafe {
                GetFinalPathNameByHandleW(
                    file.as_raw_handle(),
                    buffer.as_mut_ptr(),
                    buffer.len() as u32,
                    flags,
                )
            } as usize;
            if length == 0 {
                return Err(io::Error::last_os_error());
            }
            if length < buffer.len() {
                let text = String::from_utf16(&buffer[..length]).map_err(|_| denied())?;
                return Ok(PathBuf::from(text));
            }
            if length >= MAX_PATH_UNITS {
                return Err(denied());
            }
            buffer.resize(length + 1, 0);
        }
    }

    struct LinkSearch(HANDLE);

    impl Drop for LinkSearch {
        fn drop(&mut self) {
            // SAFETY: this is the owned search handle returned by FindFirstFileNameW.
            unsafe {
                FindClose(self.0);
            }
        }
    }

    fn link_names(path: &Path, expected_count: u64) -> io::Result<Vec<PathBuf>> {
        let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut buffer = vec![0u16; 512];
        let search = loop {
            let mut length = buffer.len() as u32;
            // SAFETY: path is terminated UTF-16, and both output buffers are
            // initialized writable storage valid until this call returns.
            let handle =
                unsafe { FindFirstFileNameW(path.as_ptr(), 0, &mut length, buffer.as_mut_ptr()) };
            if handle != INVALID_HANDLE_VALUE {
                break LinkSearch(handle);
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_MORE_DATA as i32) {
                return Err(error);
            }
            grow_link_buffer(&mut buffer, length)?;
        };
        let mut names = Vec::new();
        loop {
            let length = buffer
                .iter()
                .position(|unit| *unit == 0)
                .ok_or_else(denied)?;
            if length == 0 || names.len() as u64 >= expected_count {
                return Err(denied());
            }
            names.push(PathBuf::from(
                String::from_utf16(&buffer[..length]).map_err(|_| denied())?,
            ));
            loop {
                buffer.fill(0);
                let mut length = buffer.len() as u32;
                // SAFETY: search owns a live enumeration handle; buffer and
                // length are writable and no references escape the call.
                if unsafe { FindNextFileNameW(search.0, &mut length, buffer.as_mut_ptr()) } != 0 {
                    break;
                }
                let error = io::Error::last_os_error();
                match error.raw_os_error() {
                    Some(code) if code == ERROR_HANDLE_EOF as i32 => return Ok(names),
                    Some(code) if code == ERROR_MORE_DATA as i32 => {
                        grow_link_buffer(&mut buffer, length)?
                    }
                    _ => return Err(error),
                }
            }
        }
    }

    fn grow_link_buffer(buffer: &mut Vec<u16>, length: u32) -> io::Result<()> {
        let length = length as usize;
        if length <= buffer.len() || length > MAX_PATH_UNITS {
            return Err(denied());
        }
        buffer.resize(length, 0);
        Ok(())
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::{file_identity, open_directory_no_follow, open_read_no_follow};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static FIXTURE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let sequence = FIXTURE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let base = std::env::temp_dir().join(format!(
                "forgemcp-file-links-{}-{unique}-{sequence}",
                std::process::id()
            ));
            fs::create_dir(&base).unwrap();
            fs::create_dir_all(base.join("project/nested")).unwrap();
            fs::write(base.join("project/value.txt"), b"value").unwrap();
            fs::hard_link(
                base.join("project/value.txt"),
                base.join("project/nested/alias.txt"),
            )
            .unwrap();
            Self(base)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn verifies_and_pins_project_internal_links() {
        let fixture = Fixture::new();
        let root = open_directory_no_follow(&fixture.0.join("project")).unwrap();
        let file = open_read_no_follow(&fixture.0.join("project/value.txt")).unwrap();
        let identity = file_identity(&file).unwrap();
        let links = project_file_links(&root, &file, identity).unwrap();
        assert_eq!(links.relative_paths().len(), 2);
        assert!(fs::remove_file(fixture.0.join("project/nested/alias.txt")).is_err());
        assert!(fs::rename(fixture.0.join("project/nested"), fixture.0.join("outside")).is_err());
        drop(links);
        drop(file);
        fs::rename(fixture.0.join("project/nested"), fixture.0.join("outside")).unwrap();
        let file = open_read_no_follow(&fixture.0.join("project/value.txt")).unwrap();
        assert!(project_file_links(&root, &file, identity).is_err());
    }

    #[test]
    fn verifies_long_unicode_aliases_and_normalized_root_case() {
        let fixture = Fixture::new();
        let project = fixture.0.join("project");
        let mut relative = PathBuf::new();
        for index in 0..6 {
            relative.push(format!("directory-{index}-{}", "文".repeat(80)));
        }
        fs::create_dir_all(project.join(&relative)).unwrap();
        relative.push("别名.txt");
        fs::hard_link(project.join("value.txt"), project.join(&relative)).unwrap();
        // The caller may register a differently-cased spelling of the same root.
        let root =
            open_directory_no_follow(&PathBuf::from(project.to_str().unwrap().to_uppercase()))
                .unwrap();
        let file = open_read_no_follow(&project.join("value.txt")).unwrap();
        let links = project_file_links(&root, &file, file_identity(&file).unwrap()).unwrap();
        assert!(links.relative_paths().contains(&relative));
        assert_eq!(links.relative_paths().len(), 3);
    }

    #[test]
    fn rejects_changed_link_counts_and_a_sibling_project_prefix() {
        let fixture = Fixture::new();
        let project = fixture.0.join("project");
        let root = open_directory_no_follow(&project).unwrap();
        let file = open_read_no_follow(&project.join("value.txt")).unwrap();
        let old_identity = file_identity(&file).unwrap();
        let sibling = fixture.0.join("project-sibling");
        fs::create_dir(&sibling).unwrap();
        fs::hard_link(project.join("value.txt"), sibling.join("outside.txt")).unwrap();
        assert!(project_file_links(&root, &file, old_identity).is_err());
        assert!(project_file_links(&root, &file, file_identity(&file).unwrap()).is_err());
        assert_eq!(fs::read(sibling.join("outside.txt")).unwrap(), b"value");
    }

    #[test]
    fn rejects_hard_links_created_through_a_junction_to_outside() {
        let fixture = Fixture::new();
        let project = fixture.0.join("project");
        let outside = fixture.0.join("outside");
        fs::create_dir(&outside).unwrap();
        let junction = project.join("escape");
        crate::create_directory_junction(&junction, &outside).unwrap();
        fs::hard_link(project.join("value.txt"), junction.join("alias.txt")).unwrap();
        let root = open_directory_no_follow(&project).unwrap();
        let file = open_read_no_follow(&project.join("value.txt")).unwrap();
        assert!(project_file_links(&root, &file, file_identity(&file).unwrap()).is_err());
        assert_eq!(fs::read(outside.join("alias.txt")).unwrap(), b"value");
        fs::remove_dir(&junction).unwrap();
    }
}
