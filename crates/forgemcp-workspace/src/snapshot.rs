use crate::model::{
    ExecutionSnapshot, MAX_EXECUTION_FILE_BYTES, MAX_EXECUTION_SNAPSHOT_BYTES,
    MAX_EXECUTION_SNAPSHOT_ENTRIES,
};
use crate::path::{ProjectPath, is_internal_reserved_segment};
use crate::safe_fs::{directory_identity, open_directory_entry, open_file_entry};
use crate::{SafeFs, WorkspaceError, WorkspaceResult};
use cap_std::fs::Dir;
use forgemcp_platform::{file_identity, open_directory_no_follow};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Component, Path};

const EXECUTION_IMAGE_REVISION_DOMAIN: &[u8] = b"forgemcp-execution-image-v2\0";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecutionSnapshotMetadata {
    pub entries: usize,
    pub bytes: usize,
    pub revision: String,
}

pub trait ExecutionSnapshotSink {
    fn add_directory(&mut self, relative: &str) -> WorkspaceResult<()>;

    fn add_file(
        &mut self,
        relative: &str,
        executable: bool,
        length: usize,
        contents: &mut dyn Read,
    ) -> WorkspaceResult<()>;
}

impl SafeFs {
    pub fn create_execution_snapshot(
        &self,
        destination: &Path,
        include_git: bool,
    ) -> WorkspaceResult<ExecutionSnapshot> {
        self.verify_root_identity()?;
        validate_destination(self.authorization_root(), destination)?;
        fs::create_dir(destination).map_err(|error| {
            WorkspaceError::io("Runner snapshot directory could not be created.", error)
        })?;
        set_directory_mode(destination)?;
        let destination_handle = open_directory_no_follow(destination).map_err(|error| {
            WorkspaceError::io("Runner snapshot directory could not be opened.", error)
        })?;
        let destination_identity = file_identity(&destination_handle).map_err(|error| {
            WorkspaceError::io("Runner snapshot identity is unavailable.", error)
        })?;
        if destination_identity.reparse_point {
            return Err(WorkspaceError::denied(
                "Runner snapshot directory must not be a link or junction.",
            ));
        }

        let metadata = self.stream_execution_snapshot(
            include_git,
            &mut DirectorySnapshotSink { root: destination },
        )?;

        let current = open_directory_no_follow(destination).map_err(|error| {
            WorkspaceError::io("Runner snapshot directory could not be re-opened.", error)
        })?;
        let current_identity = file_identity(&current).map_err(|error| {
            WorkspaceError::io("Runner snapshot identity is unavailable.", error)
        })?;
        if current_identity.reparse_point
            || current_identity.device != destination_identity.device
            || current_identity.file != destination_identity.file
        {
            return Err(WorkspaceError::denied(
                "Runner snapshot directory changed while it was created.",
            ));
        }

        Ok(ExecutionSnapshot {
            path: destination.to_path_buf(),
            entries: metadata.entries,
            bytes: metadata.bytes,
            revision: metadata.revision,
        })
    }

    pub fn stream_execution_snapshot(
        &self,
        include_git: bool,
        sink: &mut dyn ExecutionSnapshotSink,
    ) -> WorkspaceResult<ExecutionSnapshotMetadata> {
        self.verify_root_identity()?;
        let root = self.root.try_clone().map_err(|error| {
            WorkspaceError::io("Project root could not be opened for execution.", error)
        })?;
        let mut state = SnapshotState::default();
        stream_directory(root, "", include_git, sink, &mut state)?;
        self.verify_root_identity()?;
        Ok(ExecutionSnapshotMetadata {
            entries: state.entries,
            bytes: state.bytes,
            revision: hex::encode(state.revision.finalize()),
        })
    }
}

struct SnapshotState {
    entries: usize,
    bytes: usize,
    revision: Sha256,
}

impl Default for SnapshotState {
    fn default() -> Self {
        let mut revision = Sha256::new();
        revision.update(EXECUTION_IMAGE_REVISION_DOMAIN);
        Self {
            entries: 0,
            bytes: 0,
            revision,
        }
    }
}

fn stream_directory(
    source: Dir,
    base: &str,
    include_git: bool,
    sink: &mut dyn ExecutionSnapshotSink,
    state: &mut SnapshotState,
) -> WorkspaceResult<()> {
    let before = directory_identity(&source)?;
    let mut entries = source
        .entries()
        .map_err(|error| WorkspaceError::io("Project directory could not be listed.", error))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| WorkspaceError::io("Project directory could not be listed.", error))?;
    entries.sort_by_key(|entry| entry.file_name());

    for entry in entries {
        let name = entry.file_name().into_string().map_err(|_| {
            WorkspaceError::denied("Runner snapshots require Unicode project paths.")
        })?;
        let lower = name.to_ascii_lowercase();
        if lower == ".forgemcp"
            || lower == ".godot"
            || is_internal_reserved_segment(&name)
            || (lower == ".git" && !include_git)
        {
            continue;
        }
        let relative = if base.is_empty() {
            name.clone()
        } else {
            format!("{base}/{name}")
        };
        ProjectPath::parse_with_reserved(&relative)?;
        state.entries += 1;
        if state.entries > MAX_EXECUTION_SNAPSHOT_ENTRIES {
            return Err(WorkspaceError::denied(format!(
                "Runner snapshot exceeds {MAX_EXECUTION_SNAPSHOT_ENTRIES} entries."
            )));
        }
        let file_type = entry
            .file_type()
            .map_err(|error| WorkspaceError::io("Project entry could not be inspected.", error))?;
        if file_type.is_symlink() {
            return Err(WorkspaceError::denied(format!(
                "Runner snapshot refuses links: {relative}"
            )));
        }
        if file_type.is_dir() {
            let child = open_directory_entry(&entry)?;
            state
                .revision
                .update(format!("directory:{relative}\0").as_bytes());
            sink.add_directory(&relative)?;
            stream_directory(child, &relative, include_git, sink, state)?;
            continue;
        }
        if !file_type.is_file() {
            return Err(WorkspaceError::denied(format!(
                "Runner snapshot contains an unsupported entry: {relative}"
            )));
        }
        if lower == ".git" {
            return Err(WorkspaceError::denied(
                "Runner snapshots reject external or file-based Git metadata.",
            ));
        }
        let mut source_file = open_file_entry(&entry)?.into_std();
        let before_metadata = source_file.metadata().map_err(|error| {
            WorkspaceError::io("Runner snapshot file could not be inspected.", error)
        })?;
        let before_identity = file_identity(&source_file).map_err(|error| {
            WorkspaceError::io("Runner snapshot file identity is unavailable.", error)
        })?;
        if before_identity.reparse_point || before_identity.links > 1 || !before_metadata.is_file()
        {
            return Err(WorkspaceError::denied(format!(
                "Runner snapshot refuses linked files: {relative}"
            )));
        }
        let length = usize::try_from(before_metadata.len())
            .map_err(|_| WorkspaceError::denied("Runner snapshot file size is unsupported."))?;
        if length > MAX_EXECUTION_FILE_BYTES {
            return Err(WorkspaceError::denied(format!(
                "Runner snapshot file exceeds the per-file limit: {relative}"
            )));
        }
        state.bytes = state
            .bytes
            .checked_add(length)
            .ok_or_else(|| WorkspaceError::denied("Runner snapshot byte count overflowed."))?;
        if state.bytes > MAX_EXECUTION_SNAPSHOT_BYTES {
            return Err(WorkspaceError::denied(format!(
                "Runner snapshot exceeds {MAX_EXECUTION_SNAPSHOT_BYTES} bytes."
            )));
        }
        let executable = is_executable(&before_metadata);
        let (copied, digest) = {
            let mut contents = SnapshotFileReader::new(&mut source_file, length);
            sink.add_file(&relative, executable, length, &mut contents)?;
            (contents.copied, contents.digest.finalize())
        };
        if copied != length {
            return Err(WorkspaceError::denied(
                "Runner snapshot sink did not consume the complete source file.",
            ));
        }
        let after_metadata = source_file.metadata().map_err(|error| {
            WorkspaceError::io("Runner snapshot file could not be re-inspected.", error)
        })?;
        let after_identity = file_identity(&source_file).map_err(|error| {
            WorkspaceError::io("Runner snapshot file identity is unavailable.", error)
        })?;
        if before_identity.device != after_identity.device
            || before_identity.file != after_identity.file
            || before_metadata.len() != after_metadata.len()
            || before_metadata.modified().ok() != after_metadata.modified().ok()
        {
            return Err(WorkspaceError::denied(
                "Runner snapshot source changed while it was copied.",
            ));
        }
        update_file_revision(
            &mut state.revision,
            &relative,
            executable,
            length,
            digest.as_ref(),
        );
    }

    let after = directory_identity(&source)?;
    if before.device != after.device || before.file != after.file || after.reparse_point {
        return Err(WorkspaceError::denied(
            "Runner snapshot source changed while it was scanned.",
        ));
    }
    Ok(())
}

fn update_file_revision(
    revision: &mut Sha256,
    relative: &str,
    executable: bool,
    length: usize,
    digest: &[u8],
) {
    let executable_class = if executable { "exec" } else { "nonexec" };
    revision.update(
        format!(
            "file:{relative}:{executable_class}:{length}\0{}\0",
            hex::encode(digest)
        )
        .as_bytes(),
    );
}

struct SnapshotFileReader<'a> {
    source: &'a mut fs::File,
    remaining: usize,
    copied: usize,
    digest: Sha256,
}

impl<'a> SnapshotFileReader<'a> {
    fn new(source: &'a mut fs::File, length: usize) -> Self {
        Self {
            source,
            remaining: length,
            copied: 0,
            digest: Sha256::new(),
        }
    }
}

impl Read for SnapshotFileReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 || buffer.is_empty() {
            return Ok(0);
        }
        let amount = buffer.len().min(self.remaining);
        let read = self.source.read(&mut buffer[..amount])?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "execution snapshot source ended unexpectedly",
            ));
        }
        self.digest.update(&buffer[..read]);
        self.remaining -= read;
        self.copied += read;
        Ok(read)
    }
}

struct DirectorySnapshotSink<'a> {
    root: &'a Path,
}

impl ExecutionSnapshotSink for DirectorySnapshotSink<'_> {
    fn add_directory(&mut self, relative: &str) -> WorkspaceResult<()> {
        let target = self.root.join(relative);
        fs::create_dir(&target).map_err(|error| {
            WorkspaceError::io("Runner snapshot directory could not be created.", error)
        })?;
        set_directory_mode(&target)
    }

    fn add_file(
        &mut self,
        relative: &str,
        executable: bool,
        length: usize,
        contents: &mut dyn Read,
    ) -> WorkspaceResult<()> {
        let target = self.root.join(relative);
        let mut target_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|error| {
                WorkspaceError::io("Runner snapshot file could not be created.", error)
            })?;
        let copied = std::io::copy(contents, &mut target_file).map_err(|error| {
            WorkspaceError::io("Runner snapshot file could not be copied.", error)
        })?;
        if copied != length as u64 {
            return Err(WorkspaceError::denied(
                "Runner snapshot source ended unexpectedly.",
            ));
        }
        target_file.sync_all().map_err(|error| {
            WorkspaceError::io("Runner snapshot file could not be synchronized.", error)
        })?;
        set_file_mode(&target, executable)
    }
}

fn validate_destination(project_root: &Path, destination: &Path) -> WorkspaceResult<()> {
    if !destination.is_absolute()
        || destination
            .components()
            .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
        || destination.starts_with(project_root)
        || project_root.starts_with(destination)
        || destination.parent().is_none()
        || destination.exists()
    {
        return Err(WorkspaceError::denied(
            "Runner snapshots require a new absolute directory outside the project root.",
        ));
    }
    let parent = destination.parent().ok_or_else(|| {
        WorkspaceError::denied("Runner snapshot destination has no parent directory.")
    })?;
    let parent_handle = open_directory_no_follow(parent).map_err(|error| {
        WorkspaceError::io("Runner snapshot parent is not a trusted directory.", error)
    })?;
    let parent_identity = file_identity(&parent_handle).map_err(|error| {
        WorkspaceError::io("Runner snapshot parent identity is unavailable.", error)
    })?;
    if parent_identity.reparse_point {
        return Err(WorkspaceError::denied(
            "Runner snapshot parent must not be a link or junction.",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn is_executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_metadata: &std::fs::Metadata) -> bool {
    false
}

#[cfg(unix)]
fn set_directory_mode(path: &Path) -> WorkspaceResult<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o777)).map_err(|error| {
        WorkspaceError::io(
            "Runner snapshot directory permissions could not be set.",
            error,
        )
    })
}

#[cfg(not(unix))]
fn set_directory_mode(_path: &Path) -> WorkspaceResult<()> {
    Ok(())
}

#[cfg(unix)]
fn set_file_mode(path: &Path, executable: bool) -> WorkspaceResult<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if executable { 0o777 } else { 0o666 };
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|error| {
        WorkspaceError::io("Runner snapshot file permissions could not be set.", error)
    })
}

#[cfg(not(unix))]
fn set_file_mode(_path: &Path, _executable: bool) -> WorkspaceResult<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn revision_for(executable: bool) -> String {
        let mut revision = Sha256::new();
        revision.update(EXECUTION_IMAGE_REVISION_DOMAIN);
        update_file_revision(&mut revision, "bin/tool", executable, 3, b"abc");
        hex::encode(revision.finalize())
    }

    #[test]
    fn execution_image_revision_distinguishes_executable_files() {
        assert_ne!(revision_for(false), revision_for(true));
        assert_eq!(revision_for(true), revision_for(true));
    }
}
