use super::*;

pub(super) struct ChangeWatch {
    directory: Handle,
    event: Handle,
    overlapped: Box<OVERLAPPED>,
    buffer: Vec<u32>,
    changes: BTreeMap<String, ChangeStatus>,
    rename_old: Option<String>,
    pending: bool,
    truncated: bool,
}

impl ChangeWatch {
    pub(super) fn start(root: &Path) -> Result<Self, String> {
        let root_wide = wide(root.as_os_str());
        let directory = unsafe {
            CreateFileW(
                root_wide.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                null_mut(),
            )
        };
        if directory == INVALID_HANDLE_VALUE {
            return Err(last_error(
                "sandbox change notification root could not be opened",
            ));
        }
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        if event.is_null() {
            unsafe { CloseHandle(directory) };
            return Err(last_error(
                "sandbox change notification event could not be created",
            ));
        }
        let mut value = Self {
            directory,
            event,
            overlapped: Box::new(OVERLAPPED::default()),
            buffer: vec![0; WATCH_BUFFER_BYTES.div_ceil(std::mem::size_of::<u32>())],
            changes: BTreeMap::new(),
            rename_old: None,
            pending: false,
            truncated: false,
        };
        value.issue()?;
        Ok(value)
    }

    fn issue(&mut self) -> Result<(), String> {
        if self.truncated {
            return Ok(());
        }
        if unsafe { ResetEvent(self.event) } == 0 {
            return Err(last_error(
                "sandbox change notification event could not be reset",
            ));
        }
        *self.overlapped = OVERLAPPED::default();
        self.overlapped.hEvent = self.event;
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_DIR_NAME
            | FILE_NOTIFY_CHANGE_ATTRIBUTES
            | FILE_NOTIFY_CHANGE_SIZE
            | FILE_NOTIFY_CHANGE_LAST_WRITE;
        let started = unsafe {
            ReadDirectoryChangesW(
                self.directory,
                self.buffer.as_mut_ptr().cast(),
                (self.buffer.len() * std::mem::size_of::<u32>()) as u32,
                1,
                filter,
                null_mut(),
                self.overlapped.as_mut(),
                None,
            )
        };
        if started == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
            return Err(last_error("sandbox change notification could not be armed"));
        }
        self.pending = true;
        Ok(())
    }

    pub(super) fn poll(&mut self, wait_ms: u32) -> Result<bool, String> {
        if self.truncated || !self.pending {
            return Ok(false);
        }
        match unsafe { WaitForSingleObject(self.event, wait_ms) } {
            WAIT_TIMEOUT => return Ok(false),
            WAIT_OBJECT_0 => {}
            _ => return Err(last_error("sandbox change notification wait failed")),
        }
        let mut bytes = 0u32;
        let completed =
            unsafe { GetOverlappedResult(self.directory, self.overlapped.as_ref(), &mut bytes, 0) };
        self.pending = false;
        if completed == 0 {
            let error = unsafe { GetLastError() };
            if error == ERROR_NOTIFY_ENUM_DIR {
                self.truncated = true;
                return Ok(false);
            }
            return Err(format!(
                "sandbox change notification read failed (Windows error {error})"
            ));
        }
        if bytes == 0 {
            self.truncated = true;
            return Ok(false);
        }
        self.apply(bytes as usize)?;
        if self.changes.len() > MAX_CHANGES {
            self.truncated = true;
            self.changes = std::mem::take(&mut self.changes)
                .into_iter()
                .take(MAX_CHANGES)
                .collect();
        }
        self.issue()?;
        Ok(true)
    }

    fn apply(&mut self, bytes: usize) -> Result<(), String> {
        let buffer = unsafe {
            std::slice::from_raw_parts(
                self.buffer.as_ptr().cast::<u8>(),
                self.buffer.len() * std::mem::size_of::<u32>(),
            )
        };
        if bytes > buffer.len() {
            return Err("sandbox change notification was malformed".into());
        }
        let mut offset = 0usize;
        loop {
            if offset + 12 > bytes {
                return Err("sandbox change notification was malformed".into());
            }
            let next = read_u32(buffer, offset)? as usize;
            let action = read_u32(buffer, offset + 4)?;
            let name_bytes = read_u32(buffer, offset + 8)? as usize;
            if name_bytes == 0 || !name_bytes.is_multiple_of(2) || offset + 12 + name_bytes > bytes
            {
                return Err("sandbox change notification was malformed".into());
            }
            let name = buffer[offset + 12..offset + 12 + name_bytes]
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect::<Vec<_>>();
            let path = normalize_change_path(&String::from_utf16(&name).map_err(|_| {
                "sandbox change notification path was not valid Unicode".to_string()
            })?)?;
            match action {
                1 => self.record(path, ChangeStatus::Created),
                2 => self.record(path, ChangeStatus::Deleted),
                3 => self.record(path, ChangeStatus::Modified),
                4 => {
                    if let Some(old) = self.rename_old.replace(path) {
                        self.record(old, ChangeStatus::Deleted);
                    }
                }
                5 => {
                    if let Some(old) = self.rename_old.take() {
                        self.record(old, ChangeStatus::Deleted);
                    }
                    self.record(path, ChangeStatus::Created);
                }
                _ => return Err("sandbox change notification action was invalid".into()),
            }
            if next == 0 {
                break;
            }
            if next < 12 || !next.is_multiple_of(4) || offset + next >= bytes {
                return Err("sandbox change notification was malformed".into());
            }
            offset += next;
        }
        Ok(())
    }

    fn record(&mut self, path: String, status: ChangeStatus) {
        use std::collections::btree_map::Entry;

        if self.changes.len() > MAX_CHANGES {
            return;
        }
        match self.changes.entry(path) {
            Entry::Vacant(entry) => {
                entry.insert(status);
            }
            Entry::Occupied(mut entry) => {
                let merged = match (entry.get(), status) {
                    (ChangeStatus::Created, ChangeStatus::Modified) => ChangeStatus::Created,
                    (ChangeStatus::Deleted, ChangeStatus::Modified) => ChangeStatus::Deleted,
                    (_, latest) => latest,
                };
                entry.insert(merged);
            }
        }
    }

    pub(super) fn finish(mut self, report_writes: bool) -> Result<(Vec<Change>, bool), String> {
        for _ in 0..64 {
            // A late first notification matters for the write report only.
            // Still drain queued notifications and close the watch for every role.
            let wait_ms = if report_writes && self.changes.is_empty() {
                100
            } else {
                0
            };
            if self.truncated || !self.poll(wait_ms)? {
                break;
            }
        }
        if let Some(old) = self.rename_old.take() {
            self.record(old, ChangeStatus::Deleted);
        }
        let truncated = self.truncated;
        let changes = std::mem::take(&mut self.changes)
            .into_iter()
            .take(MAX_CHANGES)
            .map(|(path, status)| Change { path, status })
            .collect();
        Ok((changes, truncated))
    }
}

impl Drop for ChangeWatch {
    fn drop(&mut self) {
        if self.pending {
            unsafe { CancelIoEx(self.directory, self.overlapped.as_ref()) };
            let mut ignored = 0u32;
            unsafe {
                GetOverlappedResult(self.directory, self.overlapped.as_ref(), &mut ignored, 1)
            };
            self.pending = false;
        }
        unsafe {
            CloseHandle(self.event);
            CloseHandle(self.directory);
        }
    }
}

fn read_u32(buffer: &[u8], offset: usize) -> Result<u32, String> {
    buffer
        .get(offset..offset + 4)
        .and_then(|bytes| bytes.try_into().ok())
        .map(u32::from_le_bytes)
        .ok_or_else(|| "sandbox change notification was malformed".to_string())
}

pub(super) fn normalize_change_path(value: &str) -> Result<String, String> {
    let path = value.replace('\\', "/");
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\0')
        || Path::new(&path)
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err("sandbox change notification escaped its project root".into());
    }
    Ok(path)
}
