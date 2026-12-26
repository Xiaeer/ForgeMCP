#![cfg_attr(not(any(unix, windows)), forbid(unsafe_code))]

mod file_links;
#[cfg(all(test, windows))]
mod junction;
#[cfg(all(test, windows))]
use junction::create_directory_junction;
mod pe_version;
mod private_token;
mod rename;
mod windows_environment;
pub use pe_version::pe_file_versions;

pub use file_links::{ProjectFileLinks, project_file_links};
pub use private_token::read_private_token_file;
pub use rename::rename_noreplace;
pub use windows_environment::{
    current_user_path, current_user_tool_paths, windows_git_executable, windows_program_roots,
    windows_program_search_paths,
};

use std::fs::{File, OpenOptions};
use std::io;
#[cfg(unix)]
use std::io::Read;
use std::path::Path;

/// Atomically install `source` at `destination`, replacing an existing regular
/// file when one is present. Both paths must be on the same filesystem.
#[cfg(windows)]
pub fn atomic_replace_file(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    let source = source
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let destination = destination
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    // SAFETY: both buffers are live, null-terminated UTF-16 paths. MoveFileExW
    // consumes neither pointer and returns only after the replacement attempt.
    let replaced = unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if replaced == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
pub fn atomic_replace_file(source: &Path, destination: &Path) -> io::Result<()> {
    std::fs::rename(source, destination)
}

#[cfg(unix)]
pub fn current_user_id() -> Option<u64> {
    // SAFETY: geteuid takes no pointers and only reads the calling process identity.
    Some(u64::from(unsafe { libc::geteuid() }))
}

#[cfg(not(unix))]
pub fn current_user_id() -> Option<u64> {
    None
}

#[cfg(windows)]
pub fn is_process_elevated() -> io::Result<bool> {
    use std::mem::{MaybeUninit, size_of};
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut elevation = MaybeUninit::<TOKEN_ELEVATION>::uninit();
    let mut returned = 0u32;
    let result = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            elevation.as_mut_ptr().cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    };
    unsafe { CloseHandle(token) };
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { elevation.assume_init() }.TokenIsElevated != 0)
}

#[cfg(not(windows))]
pub fn is_process_elevated() -> io::Result<bool> {
    Ok(false)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileIdentity {
    pub device: u64,
    pub file: u64,
    pub links: u64,
    pub reparse_point: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileInspection {
    pub identity: FileIdentity,
    pub bytes: u64,
    pub is_file: bool,
    pub is_directory: bool,
}

#[cfg(unix)]
pub fn fill_secure_random(destination: &mut [u8]) -> io::Result<()> {
    File::open("/dev/urandom")?.read_exact(destination)
}

#[cfg(windows)]
pub fn fill_secure_random(destination: &mut [u8]) -> io::Result<()> {
    use windows_sys::Win32::Security::Cryptography::{
        BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
    };
    // SAFETY: a null algorithm handle is required with the system-preferred
    // RNG flag, and `destination` is a valid writable slice for this call.
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            destination.as_mut_ptr(),
            destination.len().try_into().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "random buffer is too large")
            })?,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(status))
    }
}

#[cfg(not(any(unix, windows)))]
pub fn fill_secure_random(_destination: &mut [u8]) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "secure random bytes are unsupported",
    ))
}

/// Apply a hard private-memory ceiling to the current hidden regex worker.
/// This is deliberately an OS-specific primitive so the workspace crate can
/// remain free of unsafe code and platform handles.
#[cfg(windows)]
pub fn constrain_current_regex_worker(memory_bytes: usize) -> io::Result<RegexWorkerLimit> {
    use std::mem::size_of;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    // SAFETY: null security attributes and name request a private unnamed job.
    // The returned owned handle is checked before it is stored in the guard.
    let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let mut information = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    information.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_PROCESS_MEMORY;
    information.ProcessMemoryLimit = memory_bytes;
    // SAFETY: `information` has the exact layout and byte length required by
    // `JobObjectExtendedLimitInformation`, and `handle` is live.
    let configured = unsafe {
        SetInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&information).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    // SAFETY: GetCurrentProcess returns a process pseudo-handle that remains
    // valid for the duration of this call and must not be closed.
    let assigned =
        configured != 0 && unsafe { AssignProcessToJobObject(handle, GetCurrentProcess()) } != 0;
    if !assigned {
        let error = io::Error::last_os_error();
        // SAFETY: `handle` is an owned job handle returned above.
        unsafe { CloseHandle(handle) };
        return Err(error);
    }
    Ok(RegexWorkerLimit { handle })
}

#[cfg(windows)]
pub struct RegexWorkerLimit {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl Drop for RegexWorkerLimit {
    fn drop(&mut self) {
        // SAFETY: the guard uniquely owns the live job handle.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.handle) };
    }
}

#[cfg(unix)]
pub fn constrain_current_regex_worker(memory_bytes: usize) -> io::Result<RegexWorkerLimit> {
    let limit = libc::rlimit {
        rlim_cur: memory_bytes as libc::rlim_t,
        rlim_max: memory_bytes as libc::rlim_t,
    };
    // SAFETY: `limit` points to a fully initialized rlimit structure and the
    // call changes only the current process' data-segment ceiling.
    if unsafe { libc::setrlimit(libc::RLIMIT_DATA, &limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(RegexWorkerLimit)
}

#[cfg(unix)]
pub struct RegexWorkerLimit;

#[cfg(not(any(unix, windows)))]
pub fn constrain_current_regex_worker(_memory_bytes: usize) -> io::Result<RegexWorkerLimit> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "regex worker memory limits are unsupported on this platform",
    ))
}

#[cfg(not(any(unix, windows)))]
pub struct RegexWorkerLimit;

pub fn open_read_no_follow(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    configure_file_no_follow(&mut options);
    options.open(path)
}

/// Publish a short-lived request in a private directory. The kernel removes
/// the file even when the requesting process exits unexpectedly.
#[cfg(windows)]
pub fn create_transient_request(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// A delete-on-close signal needs FILE_SHARE_DELETE on its reader. Keep the
/// stricter pinning behavior of open_read_no_follow for durable data files.
#[cfg(windows)]
pub fn read_transient_request(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// Open a persistent instance-lock file and hold an operating-system lock for
/// the lifetime of the returned handle. The file deliberately remains on disk
/// after the handle is dropped, so a process crash cannot leave an ambiguous
/// sentinel that blocks every later startup.
pub fn open_exclusive_lock_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    configure_exclusive_lock_file(&mut options);
    let file = options.open(path).map_err(map_lock_open_error)?;
    acquire_exclusive_lock(&file)?;
    Ok(file)
}

#[cfg(windows)]
fn configure_exclusive_lock_file(options: &mut OpenOptions) {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    options
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
}

#[cfg(unix)]
fn configure_exclusive_lock_file(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    options.custom_flags(libc::O_NOFOLLOW);
}

#[cfg(not(any(unix, windows)))]
fn configure_exclusive_lock_file(_options: &mut OpenOptions) {}

#[cfg(windows)]
fn map_lock_open_error(error: io::Error) -> io::Error {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    let raw = error.raw_os_error();
    if raw == Some(ERROR_SHARING_VIOLATION) || raw == Some(ERROR_LOCK_VIOLATION) {
        io::Error::new(io::ErrorKind::WouldBlock, "instance lock is already held")
    } else {
        error
    }
}

#[cfg(not(windows))]
fn map_lock_open_error(error: io::Error) -> io::Error {
    error
}

#[cfg(unix)]
fn acquire_exclusive_lock(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: `file.as_raw_fd()` is a live borrowed descriptor, and flock does
    // not retain a pointer or take ownership of it.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    let raw = error.raw_os_error();
    if raw == Some(libc::EAGAIN) || raw == Some(libc::EWOULDBLOCK) {
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "instance lock is already held",
        ))
    } else {
        Err(error)
    }
}

#[cfg(windows)]
fn acquire_exclusive_lock(_file: &File) -> io::Result<()> {
    use std::mem::zeroed;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    // SAFETY: the handle is live for the call, `overlapped` is fully
    // initialized writable storage, and the lock is tied to the file handle.
    let mut overlapped = unsafe { zeroed::<OVERLAPPED>() };
    let locked = unsafe {
        LockFileEx(
            _file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            u32::MAX,
            u32::MAX,
            &mut overlapped,
        )
    };
    if locked != 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(33) {
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "instance lock is already held",
        ))
    } else {
        Err(error)
    }
}

#[cfg(not(any(unix, windows)))]
fn acquire_exclusive_lock(_file: &File) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "exclusive instance locks are unsupported",
    ))
}

#[cfg(unix)]
fn configure_file_no_follow(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    options.custom_flags(libc::O_NOFOLLOW);
}

#[cfg(windows)]
fn configure_file_no_follow(options: &mut OpenOptions) {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    options
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
}

#[cfg(not(any(unix, windows)))]
fn configure_file_no_follow(_options: &mut OpenOptions) {}

/// Open a directory without following a link or reparse point at the leaf.
///
/// On Windows the handle deliberately omits `FILE_SHARE_DELETE`. Holding this
/// handle therefore pins the directory identity while capability-relative
/// operations are in flight.
pub fn open_directory_no_follow(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    configure_directory_no_follow(&mut options);
    options.open(path)
}

#[cfg(unix)]
fn configure_directory_no_follow(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    options.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW);
}

#[cfg(windows)]
fn configure_directory_no_follow(options: &mut OpenOptions) {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    options
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
}

#[cfg(not(any(unix, windows)))]
fn configure_directory_no_follow(_options: &mut OpenOptions) {}

#[cfg(unix)]
pub fn file_identity(file: &File) -> io::Result<FileIdentity> {
    Ok(file_inspection(file)?.identity)
}

#[cfg(unix)]
pub fn file_inspection(file: &File) -> io::Result<FileInspection> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    Ok(FileInspection {
        identity: FileIdentity {
            device: metadata.dev(),
            file: metadata.ino(),
            links: metadata.nlink(),
            reparse_point: false,
        },
        bytes: metadata.len(),
        is_file: metadata.is_file(),
        is_directory: metadata.is_dir(),
    })
}

#[cfg(windows)]
pub fn file_identity(file: &File) -> io::Result<FileIdentity> {
    Ok(file_inspection(file)?.identity)
}

#[cfg(windows)]
pub fn file_inspection(file: &File) -> io::Result<FileInspection> {
    use std::mem::MaybeUninit;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        GetFileInformationByHandle,
    };

    let mut information = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: `file.as_raw_handle()` is a live, borrowed Windows file handle for the
    // duration of this call. `information` points to writable storage of exactly the
    // structure required by `GetFileInformationByHandle`; it is read only after the
    // API reports success and therefore full initialization.
    let succeeded =
        unsafe { GetFileInformationByHandle(file.as_raw_handle(), information.as_mut_ptr()) };
    if succeeded == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful Win32 call above initialized every field in the structure.
    let information = unsafe { information.assume_init() };
    let is_directory = information.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
    Ok(FileInspection {
        identity: FileIdentity {
            device: u64::from(information.dwVolumeSerialNumber),
            file: (u64::from(information.nFileIndexHigh) << 32)
                | u64::from(information.nFileIndexLow),
            links: u64::from(information.nNumberOfLinks),
            reparse_point: information.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0,
        },
        bytes: (u64::from(information.nFileSizeHigh) << 32) | u64::from(information.nFileSizeLow),
        is_file: !is_directory,
        is_directory,
    })
}

#[cfg(not(any(unix, windows)))]
pub fn file_identity(_file: &File) -> io::Result<FileIdentity> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "file identity is unsupported on this platform",
    ))
}

#[cfg(not(any(unix, windows)))]
pub fn file_inspection(_file: &File) -> io::Result<FileInspection> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "file inspection is unsupported",
    ))
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn one_handle_inspection_reports_identity_type_and_size() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("forgemcp-file-inspection-{unique}"));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("value.txt");
        std::fs::write(&path, b"value").unwrap();

        let file = open_read_no_follow(&path).unwrap();
        let inspection = file_inspection(&file).unwrap();
        assert!(inspection.is_file);
        assert!(!inspection.is_directory);
        assert_eq!(inspection.bytes, 5);
        assert_eq!(inspection.identity, file_identity(&file).unwrap());

        drop(file);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn exclusive_lock_file_recovers_after_owner_handle_closes() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("forgemcp-lock-{unique}"));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("instance.lock");

        let owner = open_exclusive_lock_file(&path).unwrap();
        let contention = open_exclusive_lock_file(&path).unwrap_err();
        assert_eq!(contention.kind(), io::ErrorKind::WouldBlock);

        drop(owner);
        let recovered = open_exclusive_lock_file(&path).unwrap();
        drop(recovered);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn atomic_replace_installs_complete_new_file() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("forgemcp-atomic-replace-{unique}"));
        std::fs::create_dir(&root).unwrap();
        let source = root.join("registry.tmp");
        let destination = root.join("registry.json");
        std::fs::write(&source, b"new registry").unwrap();
        std::fs::write(&destination, b"old registry").unwrap();

        atomic_replace_file(&source, &destination).unwrap();

        assert!(!source.exists());
        assert_eq!(std::fs::read(&destination).unwrap(), b"new registry");
        std::fs::remove_dir_all(root).unwrap();
    }
}
