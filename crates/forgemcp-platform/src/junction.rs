//! Test-only directory junction for the file-link boundary regression.
use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle};
use std::{ffi::OsStr, fs::OpenOptions, io, path::Path, ptr::null_mut};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
const GENERIC_WRITE_ACCESS: u32 = 0x4000_0000;
const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
fn put_u16(buffer: &mut [u8], offset: usize, value: u16) {
    buffer[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(buffer: &mut [u8], offset: usize, value: u32) {
    buffer[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn junction_substitute_name(target: &Path) -> io::Result<Vec<u16>> {
    let target = std::fs::canonicalize(target)?;
    if !target.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "junction target must be a directory",
        ));
    }
    let rendered = target.to_string_lossy();
    let substitute = if let Some(value) = rendered.strip_prefix(r"\\?\UNC\") {
        format!(r"\??\UNC\{value}")
    } else if let Some(value) = rendered.strip_prefix(r"\\?\") {
        format!(r"\??\{value}")
    } else if let Some(value) = rendered.strip_prefix(r"\\") {
        format!(r"\??\UNC\{value}")
    } else {
        format!(r"\??\{rendered}")
    };
    if substitute.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "junction target contains a null character",
        ));
    }
    Ok(OsStr::new(&substitute).encode_wide().collect())
}

pub(super) fn create_directory_junction(link: &Path, target: &Path) -> io::Result<()> {
    let substitute = junction_substitute_name(target)?;
    let substitute_bytes = substitute.len().checked_mul(2).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "junction target is too long")
    })?;
    let reparse_data_length = substitute_bytes.checked_add(12).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "junction target is too long")
    })?;
    let substitute_length = u16::try_from(substitute_bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "junction target is too long"))?;
    let data_length = u16::try_from(reparse_data_length)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "junction target is too long"))?;
    let print_offset = substitute_length.checked_add(2).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "junction target is too long")
    })?;
    let mut buffer = vec![0u8; substitute_bytes + 20];
    put_u32(&mut buffer, 0, IO_REPARSE_TAG_MOUNT_POINT);
    put_u16(&mut buffer, 4, data_length);
    put_u16(&mut buffer, 8, 0);
    put_u16(&mut buffer, 10, substitute_length);
    put_u16(&mut buffer, 12, print_offset);
    put_u16(&mut buffer, 14, 0);
    for (index, value) in substitute.into_iter().enumerate() {
        put_u16(&mut buffer, 16 + index * 2, value);
    }

    std::fs::create_dir(link)?;
    let result = (|| -> io::Result<()> {
        let file = OpenOptions::new()
            .access_mode(GENERIC_WRITE_ACCESS)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(link)?;
        let mut returned = 0u32;
        if unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                FSCTL_SET_REPARSE_POINT,
                buffer.as_ptr().cast(),
                buffer.len() as u32,
                null_mut(),
                0,
                &mut returned,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir(link);
    }
    result
}
