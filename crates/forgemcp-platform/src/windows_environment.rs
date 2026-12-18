use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

/// Search hints shared by local diagnostics and the isolated launcher.
/// Consumers must still authorize and pin the real directories.
pub fn windows_program_roots() -> Vec<PathBuf> {
    let mut bases = Vec::new();
    for dir in ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
    {
        if dir.is_absolute() && !bases.contains(&dir) {
            bases.push(dir);
        }
    }
    bases
}

pub fn windows_program_search_paths(bases: &[PathBuf]) -> impl Iterator<Item = PathBuf> {
    bases
        .iter()
        .flat_map(|base| [base.join(r"PowerShell\7"), base.join(r"Git\cmd")])
}

/// The controlled Git executable is selected only from a permitted product
/// root, independently of PATH order and manually added command shims.
pub fn windows_git_executable(
    bases: &[PathBuf],
    permitted: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    bases
        .iter()
        .map(|base| base.join("Git"))
        .filter(|root| permitted(root))
        .map(|root| root.join(r"cmd\git.exe"))
        .find(|exe| exe.is_file())
}

/// Read the current user's Windows environment, without inheriting this
/// process's potentially stale environment. Resolve PATH and its narrow
/// per-user installation base from the same token and environment block.
#[cfg(windows)]
pub fn current_user_tool_paths() -> io::Result<(OsString, Option<OsString>)> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Security::{TOKEN_DUPLICATE, TOKEN_QUERY};
    use windows_sys::Win32::System::Environment::{
        CreateEnvironmentBlock, DestroyEnvironmentBlock,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    struct Environment(*mut std::ffi::c_void);
    impl Drop for Environment {
        fn drop(&mut self) {
            // SAFETY: this block was allocated by CreateEnvironmentBlock.
            unsafe { DestroyEnvironmentBlock(self.0) };
        }
    }

    let mut token = std::ptr::null_mut();
    // SAFETY: token points to writable storage; GetCurrentProcess is borrowed.
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_DUPLICATE,
            &mut token,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcessToken returned an owned handle.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut environment = std::ptr::null_mut();
    // SAFETY: the current user's primary token has QUERY and DUPLICATE access.
    if unsafe { CreateEnvironmentBlock(&mut environment, token.as_raw_handle(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let environment = Environment(environment);
    let block = environment.0.cast::<u16>();
    let mut offset = 0;
    let mut path = None;
    let mut local = None;
    // Windows provides a double-NUL-terminated block. Bound traversal as well
    // as individual values; never copy or expose unrelated environment values.
    const MAX_ENVIRONMENT_UNITS: usize = 1024 * 1024;
    while offset < MAX_ENVIRONMENT_UNITS {
        let start = offset;
        // SAFETY: each entry and the block are NUL terminated by Windows.
        while offset < MAX_ENVIRONMENT_UNITS && unsafe { *block.add(offset) } != 0 {
            offset += 1;
        }
        if offset == MAX_ENVIRONMENT_UNITS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Windows environment is too large",
            ));
        }
        if offset == start {
            return path.map(|value| (value, local)).ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "Windows user PATH is unavailable")
            });
        }
        // SAFETY: this slice contains the just-scanned entry, excluding NUL.
        let entry = unsafe { std::slice::from_raw_parts(block.add(start), offset - start) };
        if let Some(value) = environment_value(entry, b"path") {
            path = Some(OsString::from_wide(value));
        } else if let Some(value) = environment_value(entry, b"localappdata") {
            local = Some(OsString::from_wide(value));
        }
        offset += 1;
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "Windows environment is too large",
    ))
}

#[cfg(windows)]
fn environment_value<'a>(entry: &'a [u16], key: &[u8]) -> Option<&'a [u16]> {
    (entry.get(key.len()) == Some(&u16::from(b'='))
        && entry.iter().zip(key).all(|(&actual, &expected)| {
            actual == u16::from(expected) || actual == u16::from(expected.to_ascii_uppercase())
        }))
    .then(|| &entry[key.len() + 1..])
}

#[cfg(not(windows))]
pub fn current_user_tool_paths() -> io::Result<(OsString, Option<OsString>)> {
    std::env::var_os("PATH")
        .map(|path| (path, None))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Host PATH is unavailable"))
}

pub fn current_user_path() -> io::Result<OsString> {
    current_user_tool_paths().map(|(path, _)| path)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn extracts_only_requested_tool_paths_case_insensitively() {
        let local = "LocalAppData=C:/Local".encode_utf16().collect::<Vec<_>>();
        assert_eq!(
            String::from_utf16(environment_value(&local, b"localappdata").unwrap()).unwrap(),
            "C:/Local"
        );
        assert!(environment_value(&local, b"path").is_none());
        let entry = "pAtH=C:\\工具;D:\\bin".encode_utf16().collect::<Vec<_>>();
        assert_eq!(
            String::from_utf16(environment_value(&entry, b"path").unwrap()).unwrap(),
            "C:\\工具;D:\\bin"
        );
        for other in ["PATHEXT=.EXE", "TOKEN=private", "=C:=C:\\", "PATHLESS=x"] {
            assert!(
                environment_value(&other.encode_utf16().collect::<Vec<_>>(), b"path").is_none()
            );
        }
    }

    #[test]
    fn reads_current_user_path_without_modifying_environment() {
        let before = std::env::var_os("PATH");
        assert!(
            !current_user_path()
                .expect("current Windows user environment")
                .is_empty()
        );
        assert_eq!(std::env::var_os("PATH"), before);
    }
}
