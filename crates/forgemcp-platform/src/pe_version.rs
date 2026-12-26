//! Static Windows executable version metadata; candidate code is not run.
use std::path::Path;

#[cfg(not(windows))]
pub fn pe_file_versions(_path: &Path) -> Vec<String> {
    Vec::new()
}

/// Windows FileVersionInfo reads PE resources rather than running a candidate.
/// Match the panel's ProductVersion/FileVersion preference and restrict data
/// size before allocation. The caller has already checked the actual path.
#[cfg(windows)]
pub fn pe_file_versions(path: &Path) -> Vec<String> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "version")]
    unsafe extern "system" {
        fn GetFileVersionInfoSizeW(path: *const u16, handle: *mut u32) -> u32;
        fn GetFileVersionInfoW(path: *const u16, handle: u32, size: u32, data: *mut c_void) -> i32;
        fn VerQueryValueW(
            data: *const c_void,
            subblock: *const u16,
            value: *mut *mut c_void,
            length: *mut u32,
        ) -> i32;
    }
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut ignored = 0;
    // SAFETY: NUL-terminated path and a writable DWORD.
    let size = unsafe { GetFileVersionInfoSizeW(path.as_ptr(), &mut ignored) };
    if size == 0 || size > 1024 * 1024 {
        return Vec::new();
    }
    // Aligned resource storage; retain it until all returned pointers are consumed.
    let mut words = vec![0u32; (size as usize).div_ceil(4)];
    // SAFETY: path and suitably aligned writable buffer of at least size bytes.
    if unsafe { GetFileVersionInfoW(path.as_ptr(), 0, size, words.as_mut_ptr().cast()) } == 0 {
        return Vec::new();
    }
    let bytes_start = words.as_ptr() as usize;
    let bytes_end = bytes_start + size as usize;
    let query = |key: &str, element_size: usize| -> Option<(*mut c_void, usize)> {
        let key: Vec<u16> = key.encode_utf16().chain([0]).collect();
        let mut value = std::ptr::null_mut();
        let mut length = 0;
        // SAFETY: API receives valid read-only resource storage and output pointers.
        if unsafe { VerQueryValueW(words.as_ptr().cast(), key.as_ptr(), &mut value, &mut length) }
            == 0
        {
            return None;
        }
        let begin = value as usize;
        let len = length as usize;
        let end = begin.checked_add(len.checked_mul(element_size)?)?;
        if len == 0 || begin < bytes_start || end > bytes_end || !begin.is_multiple_of(element_size)
        {
            return None;
        }
        Some((value, len))
    };
    let mut translations = Vec::new();
    if let Some((value, len)) = query(r"\VarFileInfo\Translation", 1) {
        // SAFETY: query verified the byte range lies within retained storage.
        let bytes = unsafe { std::slice::from_raw_parts(value.cast::<u8>(), len) };
        for pair in bytes.chunks_exact(4) {
            translations.push(format!(
                "{:04x}{:04x}",
                u16::from_le_bytes([pair[0], pair[1]]),
                u16::from_le_bytes([pair[2], pair[3]])
            ));
        }
    }
    for fallback in ["040904b0", "040904e4", "04090000"] {
        translations.push(fallback.to_owned());
    }
    let mut candidates = Vec::new();
    for field in ["ProductVersion", "FileVersion"] {
        for translation in &translations {
            let key = format!(r"\StringFileInfo\{translation}\{field}");
            let Some((value, len)) = query(&key, 2) else {
                continue;
            };
            // SAFETY: query verified aligned readable storage.
            let chars = unsafe { std::slice::from_raw_parts(value.cast::<u16>(), len) };
            if len <= 256 {
                let candidate = String::from_utf16_lossy(chars);
                candidates.push(candidate.trim_end_matches('\0').trim().to_owned());
            }
        }
    }
    candidates
}
